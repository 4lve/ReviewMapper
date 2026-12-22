pub mod chrome;
pub mod doc;
pub mod highlight;
pub mod markdown;
pub mod state;
pub mod story;
pub mod ui;

use std::env;
use std::io;
use std::panic;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::widgets::ListState;

use crate::ai::{
    Question,
    AiBackendKind, AsyncBridge, WorkerEvent, build_interactive_handoff_prompt, create_backend,
};
use crate::define::DefinitionBody;
use crate::git::{head_is_checked_out, reviewed_checkout};
use crate::model::{DiffTarget, ReviewMap};
use crate::state_store::save_cached_concepts;
use crate::tui::state::{
    AiRun, AppState, CodeViewTarget, FocusPane, GroupMode, LinkChoice, MapRow, ModalState, QaEntry,
    ViewOption,
};

enum ExternalAction {
    /// Review another target instead
    Load(String),
    OpenEditor {
        path: PathBuf,
        line: usize,
    },
    LaunchInteractiveAi {
        backend: String,
        repo_root: PathBuf,
        prompt: String,
        resume_session_id: Option<String>,
        continue_last: bool,
        new_claude_session_id: Option<String>,
        symbol_label: String,
    },
}

/// `load` analyzes another target of the same repository.
pub fn run_tui(
    map: ReviewMap,
    ai_kind: AiBackendKind,
    key_only: bool,
    load: &dyn Fn(&str) -> Result<ReviewMap>,
) -> Result<()> {
    let backend = create_backend(ai_kind);
    let mut bridge = AsyncBridge::new(backend.clone());
    let mut app = AppState::new(map, bridge.backend_name());
    if key_only {
        app.toggle_key_only();
    }

    install_panic_hook();

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let term_backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(term_backend)?;

    let res = loop {
        match run_event_loop(&mut terminal, &mut app, &bridge) {
            Ok(Some(spec)) => match load(&spec) {
                Ok(map) => {
                    // A fresh channel, so late answers about the old diff go nowhere
                    bridge = AsyncBridge::new(backend.clone());
                    let key_only = app.key_only;
                    app = AppState::new(map, bridge.backend_name());
                    if key_only {
                        app.toggle_key_only();
                    }
                }
                Err(e) => {
                    app.status_toast = Some(format!("Could not load {spec}: {e:#}"));
                    app.dirty = true;
                }
            },
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        }
    };

    restore_terminal(&mut terminal);
    res
}

fn install_panic_hook() {
    let prev = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let mut out = io::stdout();
        let _ = execute!(out, LeaveAlternateScreen);
        prev(info);
    }));
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) {
    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();
}

fn run_event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut AppState,
    bridge: &AsyncBridge,
) -> Result<Option<String>> {
    let mut last_draw = Instant::now();
    while !app.should_quit {
        let tick = app.is_waiting() && last_draw.elapsed() >= Duration::from_secs(1);
        if drain_worker_events(app, bridge) || tick {
            app.dirty = true;
        }
        if app.dirty {
            terminal.draw(|f| ui::render(f, app))?;
            app.dirty = false;
            last_draw = Instant::now();
        }

        if event::poll(Duration::from_millis(80))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    if let Some(action) = handle_key(app, bridge, key) {
                        match action {
                            ExternalAction::Load(spec) => {
                                app.status_toast = Some(format!("Loading {spec}…"));
                                terminal.draw(|f| ui::render(f, app))?;
                                return Ok(Some(spec));
                            }
                            ExternalAction::OpenEditor { path, line } => {
                                open_in_editor(terminal, &path, line);
                            }
                            ExternalAction::LaunchInteractiveAi {
                                backend,
                                repo_root,
                                prompt,
                                resume_session_id,
                                continue_last,
                                new_claude_session_id,
                                symbol_label,
                            } => {
                                launch_interactive_ai(
                                    terminal,
                                    &backend,
                                    &repo_root,
                                    &prompt,
                                    resume_session_id.as_deref(),
                                    continue_last,
                                    new_claude_session_id.as_deref(),
                                    &symbol_label,
                                );
                            }
                        }
                    }
                    app.dirty = true;
                }
                Event::Resize(_, _) => {
                    app.dirty = true;
                }
                _ => {}
            }
        }
    }
    Ok(None)
}

fn open_in_editor(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    abs_path: &std::path::Path,
    line: usize,
) {
    let editor = env::var("VISUAL")
        .or_else(|_| env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".to_string());

    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();

    let mut parts = editor.split_whitespace();
    if let Some(bin) = parts.next() {
        let mut cmd = Command::new(bin);
        for arg in parts {
            cmd.arg(arg);
        }
        let base = std::path::Path::new(bin)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(bin);
        match base {
            "nvim" | "vim" | "vi" | "hx" | "nano" | "emacs" => {
                cmd.arg(format!("+{line}")).arg(abs_path);
            }
            "code" | "cursor" | "zed" => {
                cmd.arg("--goto")
                    .arg(format!("{}:{line}", abs_path.display()));
            }
            _ => {
                cmd.arg(abs_path);
            }
        }
        let _ = cmd.status();
    }

    let _ = enable_raw_mode();
    let _ = execute!(terminal.backend_mut(), EnterAlternateScreen);
    let _ = terminal.clear();
}

#[allow(clippy::too_many_arguments)]
fn launch_interactive_ai(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    backend: &str,
    repo_root: &std::path::Path,
    prompt: &str,
    resume_session_id: Option<&str>,
    continue_last: bool,
    new_claude_session_id: Option<&str>,
    symbol_label: &str,
) {
    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();

    let mode_label = if resume_session_id.is_some() || continue_last {
        "resuming"
    } else {
        "starting"
    };
    eprintln!(
        "\n[review-mapper] {mode_label} interactive `{backend}` anchored to `{symbol_label}` (exit to return)…\n"
    );

    let mut cmd = Command::new(backend);
    cmd.current_dir(repo_root);

    match backend {
        "agy" => {
            if let Some(cid) = resume_session_id {
                cmd.args(["--resume", cid]);
            } else if continue_last {
                cmd.arg("--continue");
            }
            cmd.args(["--prompt-interactive", prompt]);
        }
        "claude" => {
            if let Some(sid) = resume_session_id {
                cmd.args(["--resume", sid]);
            } else if let Some(new_sid) = new_claude_session_id {
                cmd.args(["--session-id", new_sid]);
            }
            cmd.arg(prompt);
        }
        _ => {
            cmd.arg(prompt);
        }
    }

    let _ = cmd.status();

    let _ = enable_raw_mode();
    let _ = execute!(terminal.backend_mut(), EnterAlternateScreen);
    let _ = terminal.clear();
}

fn generate_uuid_v4() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = u64::from(std::process::id());
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);

    let mut hi = (nanos as u64) ^ pid.rotate_left(17) ^ seq.wrapping_mul(0x9e3779b97f4a7c15);
    let mut lo = ((nanos >> 64) as u64) ^ (nanos as u64).rotate_left(31) ^ pid.wrapping_mul(0xbf58476d1ce4e5b9);
    // SplitMix64 mixing
    hi = (hi ^ (hi >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    hi = (hi ^ (hi >> 27)).wrapping_mul(0x94d049bb133111eb);
    lo = (lo ^ (lo >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    lo = (lo ^ (lo >> 27)).wrapping_mul(0x94d049bb133111eb);

    // Set RFC 4122 version 4 & variant bits
    hi = (hi & 0xffff_ffff_ffff_0fff) | 0x0000_0000_0000_4000;
    lo = (lo & 0x3fff_ffff_ffff_ffff) | 0x8000_0000_0000_0000;

    let bytes: [u8; 16] = {
        let mut b = [0u8; 16];
        b[..8].copy_from_slice(&hi.to_be_bytes());
        b[8..].copy_from_slice(&lo.to_be_bytes());
        b
    };
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

fn drain_worker_events(app: &mut AppState, bridge: &AsyncBridge) -> bool {
    let mut changed = false;
    while let Some(ev) = bridge.try_recv() {
        changed = true;
        match ev {
            WorkerEvent::ClusterDone(Ok(enrichment)) => {
                save_cached_concepts(&app.map, &enrichment);
                let concepts = chrome::count(enrichment.concepts.len(), "concept");
                let flags: usize = enrichment.risk_flags.values().map(Vec::len).sum();
                let defects = chrome::count(flags, "possible defect");
                let elsewhere = app.group_mode != GroupMode::Concepts;
                let where_to = if elsewhere { ", 3 shows them" } else { "" };
                app.status_toast = Some(format!(
                    "{} found {concepts} and {defects}{where_to}",
                    enrichment.backend
                ));
                app.ai_answered(enrichment);
            }
            WorkerEvent::ClusterDone(Err(err)) => {
                app.status_toast = Some(format!("{} failed: {err}", app.ai_backend_name));
                app.ai_run = AiRun::Failed(err);
            }
            WorkerEvent::QaDone { qa_index, result } => {
                if let Some(entry) = app.qa_history.get_mut(qa_index) {
                    entry.pending = false;
                    match result {
                        Ok(resp) => {
                            entry.answer = resp.text;
                            if let Some(sid) = resp.session_id {
                                app.ai_session_id = Some(sid);
                            }
                        }
                        Err(err) => entry.answer = format!("Error: {err}"),
                    }
                    app.qa_show_latest = true;
                }
            }
            WorkerEvent::HerdrTerminals(res) => {
                if let ModalState::HerdrSend {
                    terminals,
                    list_state,
                    loading,
                    error,
                    ..
                } = &mut app.modal
                {
                    *loading = false;
                    match res {
                        Ok(list) => {
                            if !list.is_empty() {
                                list_state.select(Some(0));
                            }
                            *terminals = list;
                        }
                        Err(e) => *error = Some(e),
                    }
                }
            }
            WorkerEvent::HerdrSent(res) => match res {
                Ok(msg) => app.status_toast = Some(msg),
                Err(err) => app.status_toast = Some(format!("hc send error: {err}")),
            },
        }
    }
    changed
}

/// Returns an external TUI action (`o` for `$EDITOR`, `A`/`F3` for interactive `agy`/`claude`).
fn handle_key(
    app: &mut AppState,
    bridge: &AsyncBridge,
    key: KeyEvent,
) -> Option<ExternalAction> {
    app.status_toast = None;
    let confirmed = std::mem::take(&mut app.confirm_rerun);

    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        app.should_quit = true;
        return None;
    }

    // 1. Active modal handling
    match &mut app.modal {
        ModalState::Help { scroll } => {
            match key.code {
                KeyCode::Esc | KeyCode::F(1) | KeyCode::Char('q') => {
                    app.modal = ModalState::None;
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    *scroll = scroll.saturating_add(1);
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    *scroll = scroll.saturating_sub(1);
                }
                KeyCode::PageDown => {
                    *scroll = scroll.saturating_add(8);
                }
                KeyCode::PageUp => {
                    *scroll = scroll.saturating_sub(8);
                }
                _ => {}
            }
            return None;
        }
        ModalState::Options { selected } => {
            let selected = *selected;
            return handle_options_key(app, bridge, key, selected);
        }
        ModalState::Links { .. } => {
            handle_links_modal_key(app, key);
            return None;
        }
        ModalState::Peek { .. } => return handle_peek_key(app, key),
        ModalState::Description { scroll } => {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q' | 'i') => app.modal = ModalState::None,
                other => scroll_modal(scroll, other),
            }
            return None;
        }
        ModalState::HerdrSend { .. } => {
            handle_herdr_modal_key(app, bridge, key);
            return None;
        }
        ModalState::None => {}
    }

    // 2. Search input mode
    if app.search_active {
        match key.code {
            KeyCode::Esc => {
                app.search_active = false;
                app.search_query.clear();
                app.rebuild_rows();
            }
            KeyCode::Enter => {
                app.search_active = false;
                app.select_best_match();
            }
            KeyCode::Backspace => {
                app.search_query.pop();
                app.rebuild_rows();
            }
            KeyCode::Char(c) => {
                app.search_query.push(c);
                app.rebuild_rows();
            }
            _ => {}
        }
        return None;
    }

    // 3. AI Q&A input mode
    if app.ai_drawer_open && app.ai_input_active {
        match key.code {
            KeyCode::Esc => {
                app.ai_input_active = false;
                app.focus = FocusPane::AiDrawer;
            }
            KeyCode::F(2) => {
                app.toggle_zoom_ai_drawer();
            }
            KeyCode::F(3) => {
                let draft = std::mem::take(&mut app.ai_input);
                return prepare_interactive_ai_action(app, Some(&draft));
            }
            KeyCode::Char('z') if key.modifiers.contains(KeyModifiers::ALT) => {
                app.toggle_zoom_ai_drawer();
            }
            KeyCode::Up => {
                app.scroll_ai_drawer(-1);
            }
            KeyCode::Down => {
                app.scroll_ai_drawer(1);
            }
            KeyCode::PageUp => {
                app.scroll_ai_drawer(-8);
            }
            KeyCode::PageDown => {
                app.scroll_ai_drawer(8);
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.scroll_ai_drawer(-10);
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.scroll_ai_drawer(10);
            }
            KeyCode::Enter => {
                let q = app.ai_input.trim().to_string();
                if !q.is_empty() {
                    if let Some(item_id) = app.current_item_id() {
                        let label = app
                            .map
                            .item(item_id)
                            .map(|i| i.name.clone())
                            .unwrap_or_else(|| "symbol".into());
                        let answered = app.qa_history.iter().filter(|e| !e.pending);
                        let mut earlier: Vec<(String, String)> = answered
                            .rev()
                            .take(3)
                            .map(|e| (e.question.clone(), e.answer.clone()))
                            .collect();
                        earlier.reverse();
                        let question = Question {
                            item_id,
                            text: q.clone(),
                            line: app.cursor_file_line(),
                            earlier,
                        };
                        let qa_index = app.qa_history.len();
                        app.qa_history.push(QaEntry {
                            item_id,
                            item_label: label,
                            question: q.clone(),
                            answer: String::new(),
                            pending: true,
                        });
                        app.qa_show_latest = true;
                        app.ai_input.clear();
                        bridge.trigger_qa(Arc::clone(&app.map), question, qa_index);
                    }
                }
            }
            KeyCode::Backspace => {
                app.ai_input.pop();
            }
            KeyCode::Char(c) => {
                app.ai_input.push(c);
            }
            _ => {}
        }
        return None;
    }

    // 4. Global & pane shortcuts
    match key.code {
        KeyCode::Char('q') => app.should_quit = true,
        KeyCode::F(1) => app.modal = ModalState::Help { scroll: 0 },
        KeyCode::Char('v') => {
            let tab = |o: &ViewOption| *o == ViewOption::Tab(app.group_mode);
            let selected = ViewOption::ALL.iter().position(tab).unwrap_or(0);
            app.modal = ModalState::Options { selected };
        }
        KeyCode::Esc => app.escape(),
        KeyCode::Enter | KeyCode::Char(' ')
            if app.concepts_pending() && app.focus != FocusPane::AiDrawer =>
        {
            start_ai_run(app, bridge);
        }
        KeyCode::Tab => {
            if app.zoom_ai_drawer {
                app.zoom_ai_drawer = false;
                app.focus = FocusPane::Map;
            } else if app.zoom_code {
                app.zoom_code = false;
                app.focus = FocusPane::Map;
            } else {
                app.focus = match app.focus {
                    FocusPane::Map => FocusPane::Code,
                    FocusPane::Code => {
                        if app.ai_drawer_open {
                            FocusPane::AiDrawer
                        } else {
                            FocusPane::Map
                        }
                    }
                    FocusPane::AiDrawer => FocusPane::Map,
                };
            }
        }
        KeyCode::Char('1') => {
            app.group_mode = GroupMode::Flow;
            app.rebuild_rows();
        }
        KeyCode::Char('2') => {
            app.group_mode = GroupMode::Impact;
            app.rebuild_rows();
        }
        KeyCode::Char('3') => {
            app.group_mode = GroupMode::Concepts;
            app.rebuild_rows();
            if app.ai.is_some() && !app.rows.is_empty() {
                app.leave_code();
                // Start cleanly on Concept #1 header so its Concept Overview appears
                if app.selected_concept_header().is_none()
                    && matches!(app.rows.first(), Some(MapRow::GroupHeader { concept_index: Some(_), .. }))
                {
                    app.selected_row = 0;
                    *app.map_list_state.offset_mut() = 0;
                    app.map_list_state.select(Some(0));
                    app.move_selection(0);
                }
            }
        }
        KeyCode::Char('4') => {
            app.group_mode = GroupMode::Crate;
            app.rebuild_rows();
        }
        KeyCode::Char('5') => {
            app.group_mode = GroupMode::Files;
            app.rebuild_rows();
        }
        KeyCode::Char('n') => {
            app.hide_noise = !app.hide_noise;
            app.rebuild_rows();
        }
        KeyCode::Char('t') => {
            app.hide_tests = !app.hide_tests;
            app.rebuild_rows();
        }
        KeyCode::Char('!') => {
            app.hazards_only = !app.hazards_only;
            app.rebuild_rows();
        }
        KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if app.focus == FocusPane::AiDrawer && app.ai_drawer_open {
                app.scroll_ai_drawer(12);
            } else {
                app.scroll_code(15);
            }
        }
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if app.focus == FocusPane::AiDrawer && app.ai_drawer_open {
                app.scroll_ai_drawer(-12);
            } else {
                app.scroll_code(-15);
            }
        }
        KeyCode::Char('u') => {
            app.unreviewed_only = !app.unreviewed_only;
            app.rebuild_rows();
        }
        KeyCode::Char('z') => {
            if app.focus == FocusPane::AiDrawer && app.ai_drawer_open {
                app.toggle_zoom_ai_drawer();
            } else if !app.zoom_code {
                app.pre_zoom_focus = app.focus;
                app.zoom_ai_drawer = false;
                app.zoom_code = true;
                app.focus = FocusPane::Code;
            } else {
                app.zoom_code = false;
                app.focus = app.pre_zoom_focus;
            }
        }
        KeyCode::Char('Z') | KeyCode::F(2) => {
            app.toggle_zoom_ai_drawer();
        }
        KeyCode::Char('c') => {
            app.toggle_collapse_all_groups();
        }
        KeyCode::Home => app.jump_to_top(),
        KeyCode::End | KeyCode::Char('G') => app.jump_to_bottom(),
        KeyCode::Char('w') => {
            app.wrap_code = !app.wrap_code;
            if app.wrap_code {
                app.code_h_scroll = 0;
            }
        }
        KeyCode::Char('e') => {
            app.toggle_full_context();
        }
        KeyCode::Char('h') | KeyCode::Left => {
            app.pan_code_horizontal(-8);
        }
        KeyCode::Char('l') | KeyCode::Right => {
            app.pan_code_horizontal(8);
        }
        KeyCode::Char('{') => app.jump_group_header(false),
        KeyCode::Char('}') => app.jump_group_header(true),
        KeyCode::Char('/') => {
            if !app.search_query.is_empty() {
                app.search_query.clear();
                app.rebuild_rows();
            }
            app.search_active = true;
        }
        KeyCode::Char('r') => app.toggle_reviewed(false),
        KeyCode::Char('R') => app.toggle_reviewed(true),
        KeyCode::Char('M') => app.bulk_toggle_group_reviewed(),
        KeyCode::Char('g') => app.open_links_modal(),
        KeyCode::Char('s') => app.toggle_key_only(),
        KeyCode::Char('f') => app.toggle_subgraph_focus(),
        KeyCode::Char('[') | KeyCode::Backspace => app.navigate_back(),
        KeyCode::Char(']') => app.navigate_forward(),
        KeyCode::Char('o') => {
            return match &app.code_view {
                Some(CodeViewTarget::Story) => {
                    app.current_item_id().and_then(|id| app.map.item(id)).map(|it| {
                        ExternalAction::OpenEditor {
                            path: editor_root(&app.map.target).join(&it.file_path),
                            line: app.cursor_file_line().unwrap_or(it.start_line()),
                        }
                    })
                }
                Some(CodeViewTarget::ConceptOverview(ci)) => app
                    .ai
                    .as_ref()
                    .and_then(|ai| ai.concepts.get(*ci))
                    .and_then(|ch| ch.item_ids.first().copied())
                    .and_then(|id| app.map.item(id))
                    .map(|it| {
                        let line = it.new_line_range.or(it.old_line_range).map(|(s, _)| s).unwrap_or(1);
                        ExternalAction::OpenEditor {
                            path: editor_root(&app.map.target).join(&it.file_path),
                            line,
                        }
                    }),
                Some(CodeViewTarget::ExternalCaller {
                    file_path,
                    focus_line,
                    ..
                }) => Some(ExternalAction::OpenEditor {
                    path: editor_root(&app.map.target).join(file_path),
                    line: *focus_line,
                }),
                None => None,
            };
        }
        KeyCode::Char('A') | KeyCode::F(3) => {
            return prepare_interactive_ai_action(app, None);
        }
        KeyCode::Char('C') => {
            // Show where the answer goes, and don't throw one away on a stray key
            app.group_mode = GroupMode::Concepts;
            app.rebuild_rows();
            if app.ai.is_none() || confirmed {
                start_ai_run(app, bridge);
            } else if !app.is_waiting() {
                app.leave_code();
                app.select_row(0);
                app.confirm_rerun = true;
                app.status_toast = Some(format!(
                    "{} already answered. C again asks {} anew and replaces this.",
                    app.ai.as_ref().map_or("The AI", |ai| ai.backend.as_str()),
                    app.ai_backend_name
                ));
            }
        }
        KeyCode::Char('?') => {
            if app.ai_drawer_open {
                app.ai_drawer_open = false;
                app.ai_input_active = false;
                app.zoom_ai_drawer = false;
                if app.focus == FocusPane::AiDrawer {
                    app.focus = FocusPane::Code;
                }
            } else {
                app.ai_drawer_open = true;
                app.ai_input_active = true;
                app.focus = FocusPane::AiDrawer;
            }
        }
        KeyCode::Char('H') => {
            app.modal = ModalState::HerdrSend {
                terminals: Vec::new(),
                selected_terminal: 0,
                list_state: ListState::default(),
                note_input: String::new(),
                loading: true,
                error: None,
            };
            bridge.trigger_herdr_list();
        }
        KeyCode::PageDown => {
            if app.focus == FocusPane::AiDrawer && app.ai_drawer_open {
                app.scroll_ai_drawer(12);
            } else {
                app.scroll_code(20);
            }
        }
        KeyCode::PageUp => {
            if app.focus == FocusPane::AiDrawer && app.ai_drawer_open {
                app.scroll_ai_drawer(-12);
            } else {
                app.scroll_code(-20);
            }
        }
        KeyCode::Char('j') | KeyCode::Down => match app.focus {
            FocusPane::Map => app.move_selection(1),
            FocusPane::Code => app.scroll_code(1),
            FocusPane::AiDrawer => app.scroll_ai_drawer(1),
        },
        KeyCode::Char('k') | KeyCode::Up => match app.focus {
            FocusPane::Map => app.move_selection(-1),
            FocusPane::Code => app.scroll_code(-1),
            FocusPane::AiDrawer => app.scroll_ai_drawer(-1),
        },
        KeyCode::Char(' ') => {
            if app.focus == FocusPane::Map {
                app.toggle_selected_group();
            } else if app.focus == FocusPane::AiDrawer && app.ai_drawer_open {
                app.scroll_ai_drawer(12);
            } else {
                app.scroll_code(15);
            }
        }
        KeyCode::Enter => match app.focus {
            FocusPane::Map => {
                if matches!(app.rows.get(app.selected_row), Some(MapRow::GroupHeader { .. }))
                {
                    app.toggle_selected_group();
                } else {
                    app.focus = FocusPane::Code;
                }
            }
            FocusPane::AiDrawer => {
                app.ai_input_active = true;
            }
            FocusPane::Code => app.activate_cursor(),
        },
        KeyCode::Char('b') => match &app.map.target.other_base {
            Some(other) => return Some(ExternalAction::Load(other.spec.clone())),
            None => app.status_toast = Some("This change isn't stacked on another branch".into()),
        },
        KeyCode::Char('J') => app.jump_step(true),
        KeyCode::Char('K') => app.jump_step(false),
        KeyCode::Char('i') if !app.ai_drawer_open => {
            if app.map.target.description.is_some() {
                app.modal = ModalState::Description { scroll: 0 };
            } else {
                app.status_toast = Some("This change has no description".into());
            }
        }
        KeyCode::Char('i') if app.ai_drawer_open => {
            app.ai_input_active = true;
            app.focus = FocusPane::AiDrawer;
        }
        _ => {}
    }

    None
}

/// Moves a modal's scroll offset; rendering clamps it to the content.
fn scroll_modal(scroll: &mut usize, key: KeyCode) {
    let delta = match key {
        KeyCode::Char('j') | KeyCode::Down => 1,
        KeyCode::Char('k') | KeyCode::Up => -1,
        KeyCode::PageDown | KeyCode::Char(' ') => 15,
        KeyCode::PageUp => -15,
        _ => 0,
    };
    *scroll = scroll.saturating_add_signed(delta);
}

fn handle_peek_key(app: &mut AppState, key: KeyEvent) -> Option<ExternalAction> {
    let ModalState::Peek {
        definitions,
        index,
        scroll,
    } = &mut app.modal
    else {
        return None;
    };
    let count = definitions.len();
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') | KeyCode::Backspace | KeyCode::Char('[') => {
            app.modal = ModalState::None;
        }
        KeyCode::Tab | KeyCode::Char('l') | KeyCode::Right => {
            *index = (*index + 1) % count;
            *scroll = 0;
        }
        KeyCode::BackTab | KeyCode::Char('h') | KeyCode::Left => {
            *index = (*index + count - 1) % count;
            *scroll = 0;
        }
        KeyCode::Enter => {
            if let DefinitionBody::Changed(id) = definitions[*index].body {
                app.modal = ModalState::None;
                app.jump_to_item(id, true);
            }
        }
        KeyCode::Char('o') => {
            let def = &definitions[*index];
            let line = match &def.body {
                DefinitionBody::Changed(id) => app.map.items[*id].start_line(),
                DefinitionBody::Unchanged(lines) => lines.first().map_or(1, |(n, _)| *n),
            };
            return Some(ExternalAction::OpenEditor {
                path: editor_root(&app.map.target).join(&def.file_path),
                line,
            });
        }
        other => scroll_modal(scroll, other),
    }
    None
}

fn handle_links_modal_key(app: &mut AppState, key: KeyEvent) {
    let mut jump_action: Option<LinkChoice> = None;

    if let ModalState::Links {
        choices,
        selected,
        list_state,
    } = &mut app.modal
    {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('g') => {
                app.modal = ModalState::None;
                return;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if !choices.is_empty() {
                    *selected = (*selected + 1).min(choices.len() - 1);
                    list_state.select(Some(*selected));
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                *selected = selected.saturating_sub(1);
                list_state.select(Some(*selected));
            }
            KeyCode::Char(d) if ('1'..='9').contains(&d) => {
                let idx = (d as u8 - b'1') as usize;
                if let Some(choice) = choices.get(idx).cloned() {
                    *selected = idx;
                    list_state.select(Some(idx));
                    jump_action = Some(choice);
                }
            }
            KeyCode::Enter => {
                if let Some(choice) = choices.get(*selected).cloned() {
                    jump_action = Some(choice);
                }
            }
            _ => {}
        }
    }

    if let Some(choice) = jump_action {
        let origin = app.current_item_id();
        app.modal = ModalState::None;
        match choice {
            LinkChoice::ChangedCaller(id)
            | LinkChoice::ChangedCallee(id)
            | LinkChoice::CoveringTest(id) => {
                app.jump_to_item(id, true);
            }
            LinkChoice::ExternalCaller(ext) => {
                if let Some(from_id) = origin {
                    app.open_external_caller(from_id, &ext);
                }
            }
        }
    }
}

fn handle_herdr_modal_key(app: &mut AppState, bridge: &AsyncBridge, key: KeyEvent) {
    let mut send_req: Option<(String, String)> = None;

    if let ModalState::HerdrSend {
        terminals,
        selected_terminal,
        list_state,
        note_input,
        ..
    } = &mut app.modal
    {
        match key.code {
            KeyCode::Esc => {
                app.modal = ModalState::None;
                return;
            }
            KeyCode::Down => {
                if !terminals.is_empty() {
                    *selected_terminal = (*selected_terminal + 1).min(terminals.len() - 1);
                    list_state.select(Some(*selected_terminal));
                }
            }
            KeyCode::Up => {
                *selected_terminal = selected_terminal.saturating_sub(1);
                list_state.select(Some(*selected_terminal));
            }
            KeyCode::Backspace => {
                note_input.pop();
            }
            KeyCode::Enter => {
                if let Some(term) = terminals.get(*selected_terminal) {
                    send_req = Some((term.id.clone(), note_input.clone()));
                }
            }
            KeyCode::Char(c) => {
                note_input.push(c);
            }
            _ => {}
        }
    }

    if let Some((term_id, note)) = send_req {
        if let Some(item_id) = app.current_item_id() {
            app.modal = ModalState::None;
            app.status_toast = Some(format!("Sending symbol context to hc terminal `{term_id}`…"));
            bridge.trigger_herdr_send(term_id, Arc::clone(&app.map), item_id, note);
        }
    }
}

/// The panel's keys are the normal shortcuts, so they do the same with and without it.
fn handle_options_key(
    app: &mut AppState,
    bridge: &AsyncBridge,
    key: KeyEvent,
    selected: usize,
) -> Option<ExternalAction> {
    let last = ViewOption::ALL.len() - 1;
    let shortcut = match key.code {
        KeyCode::Esc | KeyCode::Char('q' | 'v') => {
            app.modal = ModalState::None;
            return None;
        }
        KeyCode::Char('j') | KeyCode::Down => {
            let selected = (selected + 1).min(last);
            app.modal = ModalState::Options { selected };
            return None;
        }
        KeyCode::Char('k') | KeyCode::Up => {
            let selected = selected.saturating_sub(1);
            app.modal = ModalState::Options { selected };
            return None;
        }
        KeyCode::Enter | KeyCode::Char(' ') => {
            let option = ViewOption::ALL[selected];
            if option.is_choice() && option.is_on(app) {
                return None;
            }
            option.key()
        }
        KeyCode::Char(c) if ViewOption::ALL.iter().any(|o| o.key() == c) => c,
        _ => return None,
    };
    app.modal = ModalState::None;
    let press = KeyEvent::new(KeyCode::Char(shortcut), KeyModifiers::NONE);
    let action = handle_key(app, bridge, press);
    // Asking the AI is an action to watch, the rest are switches to flip more of
    if shortcut != ViewOption::AskAi.key() {
        let flipped = |o: &ViewOption| o.key() == shortcut && (!o.is_choice() || o.is_on(app));
        let selected = ViewOption::ALL.iter().position(flipped).unwrap_or(selected);
        app.modal = ModalState::Options { selected };
    }
    action
}

fn start_ai_run(app: &mut AppState, bridge: &AsyncBridge) {
    if app.is_waiting() || app.ai_backend_name == "none" {
        return;
    }
    app.ai_run = AiRun::Running(Instant::now());
    bridge.trigger_cluster(Arc::clone(&app.map));
}

/// Line numbers only fit the reviewed version, so another branch opens from an exported copy.
fn editor_root(target: &DiffTarget) -> PathBuf {
    if head_is_checked_out(target) {
        return target.repo_root.clone();
    }
    reviewed_checkout(target).unwrap_or_else(|_| target.repo_root.clone())
}

fn prepare_interactive_ai_action(
    app: &mut AppState,
    draft_question: Option<&str>,
) -> Option<ExternalAction> {
    if app.ai_backend_name == "none" {
        app.status_toast = Some("No AI backend available (install `agy` or `claude`)".into());
        return None;
    }

    let checkout = match reviewed_checkout(&app.map.target) {
        Ok(dir) => dir,
        Err(e) => {
            app.status_toast = Some(format!("{e:#}"));
            return None;
        }
    };
    let item_id = app.current_item_id();
    let symbol_label = item_id
        .and_then(|id| app.map.item(id))
        .map(|i| i.qualified_name.clone())
        .unwrap_or_else(|| app.map.target.title.clone());

    let is_resume = app.ai_session_id.is_some()
        || (app.ai_backend_name == "agy" && app.ai_interactive_started);
    let prompt = build_interactive_handoff_prompt(&app.map, item_id, draft_question, is_resume);

    let (resume_session_id, continue_last, new_claude_session_id) =
        if let Some(sid) = app.ai_session_id.clone() {
            (Some(sid), false, None)
        } else if app.ai_backend_name == "claude" {
            let new_sid = generate_uuid_v4();
            app.ai_session_id = Some(new_sid.clone());
            (None, false, Some(new_sid))
        } else {
            let cont = app.ai_interactive_started;
            app.ai_interactive_started = true;
            (None, cont, None)
        };

    Some(ExternalAction::LaunchInteractiveAi {
        backend: app.ai_backend_name.clone(),
        repo_root: checkout,
        prompt,
        resume_session_id,
        continue_last,
        new_claude_session_id,
        symbol_label,
    })
}
