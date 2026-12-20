pub mod highlight;
pub mod state;
pub mod ui;

use std::env;
use std::io;
use std::panic;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::widgets::ListState;

use crate::ai::{AiBackendKind, AsyncBridge, WorkerEvent, create_backend};
use crate::model::ReviewMap;
use crate::tui::state::{
    AppState, CodeViewTarget, FocusPane, GroupMode, LinkChoice, MapRow, ModalState, QaEntry,
};

pub fn run_tui(map: ReviewMap, ai_kind: AiBackendKind) -> Result<()> {
    let backend = create_backend(ai_kind);
    let bridge = AsyncBridge::new(backend);
    let mut app = AppState::new(map, bridge.backend_name());

    install_panic_hook();

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let term_backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(term_backend)?;

    let res = run_event_loop(&mut terminal, &mut app, &bridge);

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
) -> Result<()> {
    while !app.should_quit {
        if drain_worker_events(app, bridge) {
            app.dirty = true;
        }
        if app.dirty {
            terminal.draw(|f| ui::render(f, app))?;
            app.dirty = false;
        }

        if event::poll(Duration::from_millis(80))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    if let Some(open_req) = handle_key(app, bridge, key) {
                        open_in_editor(terminal, &open_req.0, open_req.1);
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
    Ok(())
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

fn drain_worker_events(app: &mut AppState, bridge: &AsyncBridge) -> bool {
    let mut changed = false;
    while let Some(ev) = bridge.try_recv() {
        changed = true;
        match ev {
            WorkerEvent::ClusterDone(Ok(enrichment)) => {
                let chap_count = enrichment.chapters.len();
                let risk_count = enrichment.risk_flags.len();
                app.ai = Some(enrichment);
                app.ai_clustering = false;
                // Do NOT yank the user out of their current view mode mid-review!
                app.ai_status_msg = Some(format!(
                    "AI enriched: {chap_count} intent chapters, {risk_count} risk flags — press [2] for Chapters"
                ));
                if app.group_mode == GroupMode::Chapters {
                    app.rebuild_rows();
                }
            }
            WorkerEvent::ClusterDone(Err(err)) => {
                app.ai_clustering = false;
                let msg = format!("AI cluster failed: {err}");
                app.ai_status_msg = Some(msg.clone());
                app.status_toast = Some(msg);
            }
            WorkerEvent::QaDone { qa_index, result } => {
                if let Some(entry) = app.qa_history.get_mut(qa_index) {
                    entry.pending = false;
                    match result {
                        Ok(ans) => entry.answer = ans,
                        Err(err) => entry.answer = format!("Error: {err}"),
                    }
                    app.qa_follow_tail = true;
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

/// Returns `Some((abs_path, line))` when the user presses `o` to open in `$EDITOR`.
fn handle_key(
    app: &mut AppState,
    bridge: &AsyncBridge,
    key: KeyEvent,
) -> Option<(std::path::PathBuf, usize)> {
    app.status_toast = None;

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
        ModalState::Links { .. } => {
            handle_links_modal_key(app, key);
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
            KeyCode::PageUp => {
                app.qa_follow_tail = false;
                app.qa_scroll = app.qa_scroll.saturating_sub(5);
            }
            KeyCode::PageDown => {
                app.qa_follow_tail = false;
                app.qa_scroll = app.qa_scroll.saturating_add(5);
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
                        let qa_index = app.qa_history.len();
                        app.qa_history.push(QaEntry {
                            item_id,
                            item_label: label,
                            question: q.clone(),
                            answer: String::new(),
                            pending: true,
                        });
                        app.qa_follow_tail = true;
                        app.ai_input.clear();
                        bridge.trigger_qa(Arc::clone(&app.map), item_id, q, qa_index);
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
        KeyCode::Esc => {
            // Clear active search, subgraph focus, zoom, or AI drawer cleanly in normal mode
            if !app.search_query.is_empty() {
                app.search_query.clear();
                app.rebuild_rows();
                app.status_toast = Some("Cleared search filter".into());
            } else if app.subgraph_focus.is_some() {
                app.subgraph_focus = None;
                app.rebuild_rows();
                app.status_toast = Some("Exited subgraph focus mode".into());
            } else if app.zoom_code {
                app.zoom_code = false;
                app.focus = app.pre_zoom_focus;
            } else if app.ai_drawer_open {
                app.ai_drawer_open = false;
                app.ai_input_active = false;
                if app.focus == FocusPane::AiDrawer {
                    app.focus = FocusPane::Map;
                }
            }
        }
        KeyCode::Tab => {
            if app.zoom_code {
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
            app.group_mode = GroupMode::Impact;
            app.rebuild_rows();
        }
        KeyCode::Char('2') => {
            app.group_mode = GroupMode::Chapters;
            app.rebuild_rows();
        }
        KeyCode::Char('3') => {
            app.group_mode = GroupMode::Crate;
            app.rebuild_rows();
        }
        KeyCode::Char('4') => {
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
            app.scroll_code(15);
        }
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.scroll_code(-15);
        }
        KeyCode::Char('u') => {
            app.unreviewed_only = !app.unreviewed_only;
            app.rebuild_rows();
        }
        KeyCode::Char('z') => {
            if !app.zoom_code {
                app.pre_zoom_focus = app.focus;
                app.zoom_code = true;
                app.focus = FocusPane::Code;
            } else {
                app.zoom_code = false;
                app.focus = app.pre_zoom_focus;
            }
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
            app.expand_full_symbol = !app.expand_full_symbol;
            app.code_scroll = 0;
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
        KeyCode::Char('f') => app.toggle_subgraph_focus(),
        KeyCode::Char('[') | KeyCode::Backspace => app.navigate_back(),
        KeyCode::Char(']') => app.navigate_forward(),
        KeyCode::Char('o') => {
            return match &app.code_view {
                Some(CodeViewTarget::Item(id)) => app.map.item(*id).map(|it| {
                    let line = it.new_line_range.or(it.old_line_range).map(|(s, _)| s).unwrap_or(1);
                    (app.map.target.repo_root.join(&it.file_path), line)
                }),
                Some(CodeViewTarget::ExternalCaller {
                    file_path,
                    focus_line,
                    ..
                }) => Some((app.map.target.repo_root.join(file_path), *focus_line)),
                None => None,
            };
        }
        KeyCode::Char('C') => {
            if !app.ai_clustering {
                app.ai_clustering = true;
                app.ai_status_msg = Some(format!(
                    "Running {} intent clustering & risk analysis in background…",
                    app.ai_backend_name
                ));
                bridge.trigger_cluster(Arc::clone(&app.map));
            }
        }
        KeyCode::Char('?') => {
            if app.ai_drawer_open {
                app.ai_drawer_open = false;
                app.ai_input_active = false;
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
        KeyCode::PageDown => app.scroll_code(20),
        KeyCode::PageUp => app.scroll_code(-20),
        KeyCode::Char('j') | KeyCode::Down => match app.focus {
            FocusPane::Map => app.move_selection(1),
            FocusPane::Code => app.scroll_code(1),
            FocusPane::AiDrawer => {
                app.qa_follow_tail = false;
                app.qa_scroll = app.qa_scroll.saturating_add(1);
            }
        },
        KeyCode::Char('k') | KeyCode::Up => match app.focus {
            FocusPane::Map => app.move_selection(-1),
            FocusPane::Code => app.scroll_code(-1),
            FocusPane::AiDrawer => {
                app.qa_follow_tail = false;
                app.qa_scroll = app.qa_scroll.saturating_sub(1);
            }
        },
        KeyCode::Char(' ') => {
            if app.focus == FocusPane::Map {
                app.toggle_selected_group();
            } else {
                app.scroll_code(15);
            }
        }
        KeyCode::Enter => match app.focus {
            FocusPane::Map => {
                if matches!(app.rows.get(app.selected_row), Some(MapRow::GroupHeader { .. })) {
                    app.toggle_selected_group();
                } else {
                    app.focus = FocusPane::Code;
                }
            }
            FocusPane::AiDrawer => {
                app.ai_input_active = true;
            }
            FocusPane::Code => {}
        },
        KeyCode::Char('i') if app.ai_drawer_open => {
            app.ai_input_active = true;
            app.focus = FocusPane::AiDrawer;
        }
        _ => {}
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
