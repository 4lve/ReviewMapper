pub mod highlight;
pub mod state;
pub mod ui;

use std::io;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::ai::{AiBackendKind, AsyncBridge, WorkerEvent, create_backend};
use crate::model::ReviewMap;
use crate::tui::state::{AppState, FocusPane, GroupMode, LinkChoice, MapRow, ModalState, QaEntry};

pub fn run_tui(map: ReviewMap, ai_kind: AiBackendKind) -> Result<()> {
    let backend = create_backend(ai_kind);
    let bridge = AsyncBridge::new(backend);
    let mut app = AppState::new(map, bridge.backend_name());

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let term_backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(term_backend)?;

    let res = run_event_loop(&mut terminal, &mut app, &bridge);

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    res
}

fn run_event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut AppState,
    bridge: &AsyncBridge,
) -> Result<()> {
    while !app.should_quit {
        drain_worker_events(app, bridge);
        terminal.draw(|f| ui::render(f, app))?;

        if event::poll(Duration::from_millis(80))? {
            if let Event::Key(key) = event::read()? {
                handle_key(app, bridge, key);
            }
        }
    }
    Ok(())
}

fn drain_worker_events(app: &mut AppState, bridge: &AsyncBridge) {
    while let Some(ev) = bridge.try_recv() {
        match ev {
            WorkerEvent::ClusterDone(Ok(enrichment)) => {
                let chap_count = enrichment.chapters.len();
                let risk_count = enrichment.risk_flags.len();
                app.ai = Some(enrichment);
                app.ai_clustering = false;
                app.ai_status_msg = Some(format!(
                    "AI enriched: {chap_count} intent chapters, {risk_count} risk flags (press [2] for Chapters)"
                ));
                app.group_mode = GroupMode::AiChapters;
                app.rebuild_rows();
            }
            WorkerEvent::ClusterDone(Err(err)) => {
                app.ai_clustering = false;
                app.status_toast = Some(format!("AI cluster failed: {err}"));
            }
            WorkerEvent::QaDone { qa_index, result } => {
                if let Some(entry) = app.qa_history.get_mut(qa_index) {
                    entry.pending = false;
                    match result {
                        Ok(ans) => entry.answer = ans,
                        Err(err) => entry.answer = format!("Error: {err}"),
                    }
                }
            }
            WorkerEvent::HerdrTerminals(res) => {
                if let ModalState::HerdrSend {
                    terminals,
                    loading,
                    error,
                    ..
                } = &mut app.modal
                {
                    *loading = false;
                    match res {
                        Ok(list) => *terminals = list,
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
}

fn handle_key(app: &mut AppState, bridge: &AsyncBridge, key: KeyEvent) {
    // Always clear transient toast on next keypress
    app.status_toast = None;

    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        app.should_quit = true;
        return;
    }

    // 1. Active modal handling
    match &app.modal {
        ModalState::Help => {
            if matches!(key.code, KeyCode::Esc | KeyCode::F(1) | KeyCode::Char('q')) {
                app.modal = ModalState::None;
            }
            return;
        }
        ModalState::Links { .. } => {
            handle_links_modal_key(app, key);
            return;
        }
        ModalState::HerdrSend { .. } => {
            handle_herdr_modal_key(app, bridge, key);
            return;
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
        return;
    }

    // 3. AI Q&A input mode
    if app.ai_drawer_open && app.ai_input_active {
        match key.code {
            KeyCode::Esc => {
                app.ai_input_active = false;
                app.focus = FocusPane::Code;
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
                        app.ai_input.clear();
                        bridge.trigger_qa(app.map.clone(), item_id, q, qa_index);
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
        return;
    }

    // 4. Global & pane shortcuts
    match key.code {
        KeyCode::Char('q') => app.should_quit = true,
        KeyCode::F(1) => app.modal = ModalState::Help,
        KeyCode::Tab => {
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
        KeyCode::Char('1') => {
            app.group_mode = GroupMode::Impact;
            app.rebuild_rows();
        }
        KeyCode::Char('2') => {
            app.group_mode = GroupMode::AiChapters;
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
        KeyCode::Char('/') => {
            app.search_active = true;
        }
        KeyCode::Char('r') => app.toggle_reviewed(false),
        KeyCode::Char('R') => app.toggle_reviewed(true),
        KeyCode::Char('g') => app.open_links_modal(),
        KeyCode::Char('[') | KeyCode::Backspace => app.navigate_back(),
        KeyCode::Char(']') => app.navigate_forward(),
        KeyCode::Char('C') => {
            if !app.ai_clustering {
                app.ai_clustering = true;
                app.ai_status_msg = Some(format!(
                    "Running {} intent clustering & risk analysis in background…",
                    app.ai_backend_name
                ));
                bridge.trigger_cluster(app.map.clone());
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
            FocusPane::AiDrawer => app.qa_scroll = app.qa_scroll.saturating_add(1),
        },
        KeyCode::Char('k') | KeyCode::Up => match app.focus {
            FocusPane::Map => app.move_selection(-1),
            FocusPane::Code => app.scroll_code(-1),
            FocusPane::AiDrawer => app.qa_scroll = app.qa_scroll.saturating_sub(1),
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
}

fn handle_links_modal_key(app: &mut AppState, key: KeyEvent) {
    let mut jump_action: Option<LinkChoice> = None;

    if let ModalState::Links { choices, selected } = &mut app.modal {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('g') => {
                app.modal = ModalState::None;
                return;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if !choices.is_empty() {
                    *selected = (*selected + 1).min(choices.len() - 1);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                *selected = selected.saturating_sub(1);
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
            LinkChoice::ChangedCaller(id) | LinkChoice::ChangedCallee(id) => {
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
                }
            }
            KeyCode::Up => {
                *selected_terminal = selected_terminal.saturating_sub(1);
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
            bridge.trigger_herdr_send(term_id, app.map.clone(), item_id, note);
        }
    }
}
