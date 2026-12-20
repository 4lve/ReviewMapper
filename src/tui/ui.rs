use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};

use crate::model::{ChangeKind, DiffLineKind, RiskSeverity};
use crate::tui::highlight::{highlight_diff_line, highlight_plain_code_line};
use crate::tui::state::{
    AppState, CodeViewTarget, FocusPane, GroupMode, LinkChoice, MapRow, ModalState,
};

const COLOR_ACCENT: Color = Color::Rgb(122, 182, 255);
const COLOR_BORDER_DIM: Color = Color::Rgb(68, 76, 92);
const COLOR_MUTED: Color = Color::Rgb(132, 142, 160);
const COLOR_GREEN: Color = Color::Rgb(120, 210, 140);
const COLOR_RED: Color = Color::Rgb(235, 110, 115);
const COLOR_YELLOW: Color = Color::Rgb(235, 198, 110);
const COLOR_PURPLE: Color = Color::Rgb(198, 130, 230);
const COLOR_CYAN: Color = Color::Rgb(95, 200, 210);

pub fn render(f: &mut Frame, state: &AppState) {
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(1),
        ])
        .split(f.area());

    render_header(f, state, outer[0]);

    // Split main area if AI drawer is open
    let main_area = if state.ai_drawer_open {
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(68), Constraint::Percentage(32)])
            .split(outer[1]);
        render_ai_drawer(f, state, split[1]);
        split[0]
    } else {
        outer[1]
    };

    let panes = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(36), Constraint::Percentage(64)])
        .split(main_area);

    render_map_pane(f, state, panes[0]);
    render_code_pane(f, state, panes[1]);
    render_footer(f, state, outer[2]);

    // Overlays / modals
    match &state.modal {
        ModalState::None => {}
        ModalState::Help => render_help_modal(f),
        ModalState::Links { choices, selected } => {
            render_links_modal(f, state, choices, *selected);
        }
        ModalState::HerdrSend {
            terminals,
            selected_terminal,
            note_input,
            loading,
            error,
        } => {
            render_herdr_modal(
                f,
                state,
                terminals,
                *selected_terminal,
                note_input,
                *loading,
                error.as_deref(),
            );
        }
    }
}

fn render_header(f: &mut Frame, state: &AppState, area: Rect) {
    let reviewed = state.reviewed.len();
    let total = state.map.stats.total_items;

    let ai_badge = if state.ai_clustering {
        Span::styled(
            format!(" AI({}): clustering… ", state.ai_backend_name),
            Style::default().fg(Color::Black).bg(COLOR_YELLOW),
        )
    } else if state.ai.is_some() {
        Span::styled(
            format!(" AI({}): enriched ", state.ai_backend_name),
            Style::default().fg(Color::Black).bg(COLOR_GREEN),
        )
    } else {
        Span::styled(
            format!(" AI({}): [C] cluster  [?] ask ", state.ai_backend_name),
            Style::default().fg(COLOR_MUTED),
        )
    };

    let line1 = Line::from(vec![
        Span::styled(
            " REVIEW-MAPPER ",
            Style::default()
                .fg(Color::Black)
                .bg(COLOR_ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            truncate_str(&state.map.target.title, 60),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("   "),
        Span::styled(
            format!("+{}", state.map.stats.total_additions),
            Style::default().fg(COLOR_GREEN),
        ),
        Span::raw("/"),
        Span::styled(
            format!("-{}", state.map.stats.total_deletions),
            Style::default().fg(COLOR_RED),
        ),
        Span::styled(
            format!(
                "  │  {}/{} reviewed  │  {} files  │  ",
                reviewed, total, state.map.stats.total_files
            ),
            Style::default().fg(COLOR_MUTED),
        ),
        ai_badge,
    ]);

    let mut tab_spans: Vec<Span> = Vec::new();
    for mode in GroupMode::all() {
        let active = state.group_mode == mode;
        let style = if active {
            Style::default()
                .fg(Color::Black)
                .bg(COLOR_CYAN)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(COLOR_MUTED)
        };
        tab_spans.push(Span::styled(format!(" {} ", mode.label()), style));
        tab_spans.push(Span::raw(" "));
    }

    tab_spans.push(Span::styled(" │ ", Style::default().fg(COLOR_BORDER_DIM)));
    tab_spans.push(filter_chip("[n] Noise", !state.hide_noise));
    tab_spans.push(Span::raw(" "));
    tab_spans.push(filter_chip("[t] Tests", !state.hide_tests));
    tab_spans.push(Span::raw(" "));
    tab_spans.push(filter_chip("[u] Unreviewed", state.unreviewed_only));

    if state.search_active || !state.search_query.is_empty() {
        tab_spans.push(Span::styled(" │ ", Style::default().fg(COLOR_BORDER_DIM)));
        let style = if state.search_active {
            Style::default()
                .fg(Color::Black)
                .bg(COLOR_YELLOW)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(COLOR_YELLOW)
        };
        tab_spans.push(Span::styled(format!(" /{} ", state.search_query), style));
    }

    let line2 = Line::from(tab_spans);

    let block = Block::default()
        .borders(Borders::BOTTOM)
        .border_style(Style::default().fg(COLOR_BORDER_DIM));
    let header = Paragraph::new(vec![line1, line2]).block(block);
    f.render_widget(header, area);
}

fn filter_chip(label: &str, active: bool) -> Span<'static> {
    if active {
        Span::styled(
            format!("{label}:ON"),
            Style::default().fg(COLOR_ACCENT),
        )
    } else {
        Span::styled(
            format!("{label}:OFF"),
            Style::default().fg(COLOR_MUTED),
        )
    }
}

fn render_map_pane(f: &mut Frame, state: &AppState, area: Rect) {
    let border_color = if state.focus == FocusPane::Map {
        COLOR_ACCENT
    } else {
        COLOR_BORDER_DIM
    };

    let block = Block::default()
        .title(" Review Map ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color));
    let inner = block.inner(area);
    let max_width = inner.width as usize;

    let list_items: Vec<ListItem> = state
        .rows
        .iter()
        .map(|row| match row {
            MapRow::GroupHeader {
                title,
                subtitle,
                count,
                reviewed_count,
                collapsed,
                ..
            } => {
                let arrow = if *collapsed { "▶" } else { "▼" };
                let mut spans = vec![
                    Span::styled(
                        format!("{arrow} {title}"),
                        Style::default()
                            .fg(COLOR_CYAN)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(" ({reviewed_count}/{count})"),
                        Style::default().fg(COLOR_MUTED),
                    ),
                ];
                if let Some(sub) = subtitle {
                    spans.push(Span::styled(
                        format!(" — {}", truncate_str(sub, 30)),
                        Style::default().fg(COLOR_MUTED),
                    ));
                }
                ListItem::new(Line::from(spans))
            }
            MapRow::Item { id } => {
                let item = &state.map.items[*id];
                let is_rev = state.reviewed.contains(id);
                let mark = if is_rev {
                    Span::styled("✓ ", Style::default().fg(COLOR_GREEN))
                } else {
                    Span::styled("· ", Style::default().fg(COLOR_BORDER_DIM))
                };

                let badge_color = match item.change_kind {
                    ChangeKind::Added => COLOR_GREEN,
                    ChangeKind::Deleted => COLOR_RED,
                    ChangeKind::SignatureChanged => COLOR_YELLOW,
                    ChangeKind::Modified => COLOR_ACCENT,
                    ChangeKind::Moved => COLOR_PURPLE,
                    ChangeKind::FormattingOnly => COLOR_MUTED,
                };
                let badge = Span::styled(
                    format!("{:>3} ", item.change_kind.badge()),
                    Style::default()
                        .fg(badge_color)
                        .add_modifier(Modifier::BOLD),
                );

                let risk_span = state
                    .ai
                    .as_ref()
                    .and_then(|ai| ai.risk_flags.get(id))
                    .map(|rf| match rf.severity {
                        RiskSeverity::High => Span::styled(
                            "!H ",
                            Style::default()
                                .fg(COLOR_RED)
                                .add_modifier(Modifier::BOLD),
                        ),
                        RiskSeverity::Medium => Span::styled(
                            "!M ",
                            Style::default()
                                .fg(COLOR_YELLOW)
                                .add_modifier(Modifier::BOLD),
                        ),
                        RiskSeverity::Low => Span::styled("!L ", Style::default().fg(COLOR_MUTED)),
                    });

                let label_core = match &item.container {
                    Some(c) if !c.is_empty() => format!("{c}::{}", item.name),
                    _ => item.name.clone(),
                };

                let suffix = if !item.unchanged_callers.is_empty() {
                    format!(" ⚠{}", item.unchanged_callers.len())
                } else if !item.callers.is_empty() {
                    format!(" ←{}", item.callers.len())
                } else {
                    String::new()
                };

                let delta = format!(" +{}/-{}", item.additions, item.deletions);
                let reserved = 9 + if risk_span.is_some() { 3 } else { 0 } + delta.len() + suffix.len();
                let name_budget = max_width.saturating_sub(reserved).max(10);
                let name_style = if is_rev {
                    Style::default().fg(COLOR_MUTED)
                } else {
                    Style::default().fg(Color::White)
                };

                let mut spans = vec![Span::raw("  "), mark, badge];
                if let Some(rs) = risk_span {
                    spans.push(rs);
                }
                spans.push(Span::styled(truncate_str(&label_core, name_budget), name_style));
                spans.push(Span::styled(delta, Style::default().fg(COLOR_MUTED)));
                if !suffix.is_empty() {
                    let s_color = if !item.unchanged_callers.is_empty() {
                        COLOR_YELLOW
                    } else {
                        COLOR_CYAN
                    };
                    spans.push(Span::styled(suffix, Style::default().fg(s_color)));
                }

                ListItem::new(Line::from(spans))
            }
        })
        .collect();

    let list = List::new(list_items)
        .block(block)
        .highlight_style(
            Style::default()
                .bg(Color::Rgb(36, 48, 68))
                .add_modifier(Modifier::BOLD),
        );

    let mut list_state = ListState::default();
    if !state.rows.is_empty() {
        list_state.select(Some(state.selected_row));
    }
    f.render_stateful_widget(list, area, &mut list_state);
}

fn render_code_pane(f: &mut Frame, state: &AppState, area: Rect) {
    let border_color = if state.focus == FocusPane::Code {
        COLOR_ACCENT
    } else {
        COLOR_BORDER_DIM
    };

    let Some(view) = &state.code_view else {
        let empty = Paragraph::new("Select an item on the left to inspect its diff.")
            .style(Style::default().fg(COLOR_MUTED))
            .block(
                Block::default()
                    .title(" Code ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(border_color)),
            );
        f.render_widget(empty, area);
        return;
    };

    match view {
        CodeViewTarget::Item(id) => render_item_code_pane(f, state, *id, area, border_color),
        CodeViewTarget::ExternalCaller {
            from_item,
            file_path,
            focus_line,
            lines,
        } => render_external_caller_pane(
            f,
            state,
            *from_item,
            file_path,
            *focus_line,
            lines,
            area,
            border_color,
        ),
    }
}

fn render_item_code_pane(
    f: &mut Frame,
    state: &AppState,
    id: usize,
    area: Rect,
    border_color: Color,
) {
    let item = &state.map.items[id];
    let is_rust = item.file_path.ends_with(".rs");

    let outer = Block::default()
        .title(format!(
            " {} [{}] ",
            item.qualified_name,
            item.kind.short_tag()
        ))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color));
    let inner = outer.inner(area);
    f.render_widget(outer, area);

    let has_risk = state
        .ai
        .as_ref()
        .and_then(|ai| ai.risk_flags.get(&id))
        .is_some();
    let meta_height = if !item.signals.is_empty() || has_risk { 3 } else { 2 };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(meta_height), Constraint::Min(3)])
        .split(inner);

    // Metadata + Graph bar
    let line_span = match item.new_line_range.or(item.old_line_range) {
        Some((s, e)) => format!(":{s}-{e}"),
        None => String::new(),
    };
    let vis_label = item.visibility.label();
    let mut meta_lines = vec![Line::from(vec![
        Span::styled(
            format!("{}{}", item.file_path, line_span),
            Style::default().fg(Color::White),
        ),
        Span::styled(
            if vis_label.is_empty() {
                String::new()
            } else {
                format!("  ({vis_label})")
            },
            Style::default().fg(COLOR_PURPLE),
        ),
        Span::styled(
            format!("  +{}/-{}", item.additions, item.deletions),
            Style::default().fg(COLOR_MUTED),
        ),
    ])];

    let mut graph_spans = vec![
        Span::styled("Graph [g]: ", Style::default().fg(COLOR_MUTED)),
        Span::styled(
            format!("← {} callers", item.callers.len()),
            Style::default().fg(if item.callers.is_empty() {
                COLOR_MUTED
            } else {
                COLOR_CYAN
            }),
        ),
        Span::raw("  "),
        Span::styled(
            format!("→ {} callees", item.callees.len()),
            Style::default().fg(if item.callees.is_empty() {
                COLOR_MUTED
            } else {
                COLOR_ACCENT
            }),
        ),
        Span::raw("  "),
        Span::styled(
            format!("⚠ {} unchanged callers", item.unchanged_callers.len()),
            Style::default().fg(if item.unchanged_callers.is_empty() {
                COLOR_MUTED
            } else {
                COLOR_YELLOW
            }),
        ),
    ];
    if !state.back_stack.is_empty() {
        graph_spans.push(Span::styled(
            format!("   [← {} back]", state.back_stack.len()),
            Style::default().fg(COLOR_MUTED),
        ));
    }
    meta_lines.push(Line::from(graph_spans));

    if meta_height == 3 {
        let mut sig_spans = Vec::new();
        if let Some(rf) = state.ai.as_ref().and_then(|ai| ai.risk_flags.get(&id)) {
            let col = match rf.severity {
                RiskSeverity::High => COLOR_RED,
                RiskSeverity::Medium => COLOR_YELLOW,
                RiskSeverity::Low => COLOR_CYAN,
            };
            sig_spans.push(Span::styled(
                format!("AI Risk: {} ", rf.reason),
                Style::default().fg(col).add_modifier(Modifier::BOLD),
            ));
        }
        if !item.signals.is_empty() {
            sig_spans.push(Span::styled(
                format!("Signals: {}", item.signals.join(" · ")),
                Style::default().fg(COLOR_YELLOW),
            ));
        }
        meta_lines.push(Line::from(sig_spans));
    }

    let meta_widget = Paragraph::new(meta_lines).block(
        Block::default()
            .borders(Borders::BOTTOM)
            .border_style(Style::default().fg(COLOR_BORDER_DIM)),
    );
    f.render_widget(meta_widget, chunks[0]);

    // Diff lines
    let viewport_h = chunks[1].height as usize;
    let start = state.code_scroll.min(item.diff_lines.len());
    let end = (start + viewport_h).min(item.diff_lines.len());

    let mut rendered_lines: Vec<Line> = Vec::with_capacity(end.saturating_sub(start));
    for dl in &item.diff_lines[start..end] {
        let old_ln = dl
            .old_line
            .map(|n| format!("{n:>4}"))
            .unwrap_or_else(|| "    ".to_string());
        let new_ln = dl
            .new_line
            .map(|n| format!("{n:>4}"))
            .unwrap_or_else(|| "    ".to_string());
        let (gutter, gutter_color) = match dl.kind {
            DiffLineKind::Added => (" + ", COLOR_GREEN),
            DiffLineKind::Removed => (" - ", COLOR_RED),
            DiffLineKind::Context => ("   ", COLOR_BORDER_DIM),
        };

        let mut spans = vec![
            Span::styled(format!("{old_ln} {new_ln}"), Style::default().fg(COLOR_MUTED)),
            Span::styled(gutter, Style::default().fg(gutter_color)),
        ];
        spans.extend(highlight_diff_line(dl, is_rust));
        rendered_lines.push(Line::from(spans));
    }

    if rendered_lines.is_empty() {
        rendered_lines.push(Line::from(Span::styled(
            "  (No line-level diff — item moved/renamed without textual changes)",
            Style::default().fg(COLOR_MUTED),
        )));
    }

    f.render_widget(Paragraph::new(rendered_lines), chunks[1]);
}

#[allow(clippy::too_many_arguments)]
fn render_external_caller_pane(
    f: &mut Frame,
    state: &AppState,
    from_item: usize,
    file_path: &str,
    focus_line: usize,
    lines: &[(usize, String)],
    area: Rect,
    border_color: Color,
) {
    let origin_name = state
        .map
        .item(from_item)
        .map(|i| i.name.as_str())
        .unwrap_or("symbol");
    let is_rust = file_path.ends_with(".rs");

    let outer = Block::default()
        .title(format!(
            " Unchanged Blast-Radius Caller: {file_path}:{focus_line} "
        ))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(COLOR_YELLOW.max_or(border_color)));
    let inner = outer.inner(area);
    f.render_widget(outer, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Min(3)])
        .split(inner);

    let banner = Paragraph::new(Line::from(vec![
        Span::styled(
            " BLAST RADIUS (UNCHANGED FILE) ",
            Style::default()
                .fg(Color::Black)
                .bg(COLOR_YELLOW)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("  references `{origin_name}`  │  Press [ or Backspace to return"),
            Style::default().fg(Color::White),
        ),
    ]))
    .block(
        Block::default()
            .borders(Borders::BOTTOM)
            .border_style(Style::default().fg(COLOR_BORDER_DIM)),
    );
    f.render_widget(banner, chunks[0]);

    let viewport_h = chunks[1].height as usize;
    let start = state.code_scroll.min(lines.len());
    let end = (start + viewport_h).min(lines.len());

    let mut rendered = Vec::with_capacity(end.saturating_sub(start));
    for (ln, text) in &lines[start..end] {
        let is_focus = *ln == focus_line;
        let marker = if is_focus { " ▶ " } else { "   " };
        let mut spans = vec![
            Span::styled(
                format!("{ln:>5}"),
                Style::default().fg(if is_focus { COLOR_YELLOW } else { COLOR_MUTED }),
            ),
            Span::styled(marker, Style::default().fg(COLOR_YELLOW)),
        ];
        spans.extend(highlight_plain_code_line(text, is_rust, is_focus));
        rendered.push(Line::from(spans));
    }

    f.render_widget(Paragraph::new(rendered), chunks[1]);
}

trait ColorExt {
    fn max_or(self, other: Color) -> Color;
}
impl ColorExt for Color {
    fn max_or(self, _other: Color) -> Color {
        self
    }
}

fn render_ai_drawer(f: &mut Frame, state: &AppState, area: Rect) {
    let border_color = if state.focus == FocusPane::AiDrawer || state.ai_input_active {
        COLOR_PURPLE
    } else {
        COLOR_BORDER_DIM
    };

    let focused_sym = state
        .current_item_id()
        .and_then(|id| state.map.item(id))
        .map(|i| i.name.as_str())
        .unwrap_or("none");

    let block = Block::default()
        .title(format!(
            " AI Context Drawer ({}) — anchored to `{focused_sym}`  [?] close ",
            state.ai_backend_name
        ))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(2), Constraint::Length(2)])
        .split(inner);

    let mut lines: Vec<Line> = Vec::new();
    if state.qa_history.is_empty() {
        lines.push(Line::from(Span::styled(
            "Ask a concise question about the selected symbol (its diff + callers/callees are sent automatically).",
            Style::default().fg(COLOR_MUTED),
        )));
    } else {
        for entry in &state.qa_history {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("[{}] Q: ", entry.item_label),
                    Style::default()
                        .fg(COLOR_CYAN)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(entry.question.clone(), Style::default().fg(Color::White)),
            ]));
            if entry.pending {
                lines.push(Line::from(Span::styled(
                    "  … thinking …",
                    Style::default().fg(COLOR_YELLOW),
                )));
            } else {
                for ans_line in entry.answer.lines() {
                    lines.push(Line::from(Span::styled(
                        format!("  {ans_line}"),
                        Style::default().fg(Color::Rgb(215, 222, 232)),
                    )));
                }
            }
            lines.push(Line::from(""));
        }
    }

    let history_widget = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((state.qa_scroll as u16, 0));
    f.render_widget(history_widget, chunks[0]);

    let prompt_style = if state.ai_input_active {
        Style::default().fg(COLOR_YELLOW).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(COLOR_MUTED)
    };
    let cursor = if state.ai_input_active { "█" } else { "" };
    let input_widget = Paragraph::new(Line::from(vec![
        Span::styled("Ask> ", prompt_style),
        Span::styled(
            format!("{}{}", state.ai_input, cursor),
            Style::default().fg(Color::White),
        ),
    ]))
    .block(
        Block::default()
            .borders(Borders::TOP)
            .border_style(Style::default().fg(COLOR_BORDER_DIM)),
    );
    f.render_widget(input_widget, chunks[1]);
}

fn render_footer(f: &mut Frame, state: &AppState, area: Rect) {
    let text = if let Some(toast) = &state.status_toast {
        Span::styled(format!(" {toast}"), Style::default().fg(COLOR_YELLOW))
    } else if let Some(msg) = &state.ai_status_msg {
        Span::styled(format!(" {msg}"), Style::default().fg(COLOR_CYAN))
    } else {
        Span::styled(
            " j/k:move  Tab:pane  Space:fold  r/R:review  g:graph-jump  [/]:history  n:noise  /:search  C:AI-cluster  ?:AI-ask  H:herdr-send  F1:help  q:quit",
            Style::default().fg(COLOR_MUTED),
        )
    };
    f.render_widget(Paragraph::new(Line::from(text)), area);
}

fn render_links_modal(
    f: &mut Frame,
    state: &AppState,
    choices: &[LinkChoice],
    selected: usize,
) {
    let area = centered_rect(72, 65, f.area());
    f.render_widget(Clear, area);

    let block = Block::default()
        .title(" Graph Jump — Callers, Callees & Blast Radius (Enter to jump, Esc to close) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(COLOR_CYAN));

    let items: Vec<ListItem> = choices
        .iter()
        .map(|choice| match choice {
            LinkChoice::ChangedCaller(id) => {
                let it = &state.map.items[*id];
                ListItem::new(Line::from(vec![
                    Span::styled(" ← CALLER   ", Style::default().fg(COLOR_CYAN)),
                    Span::styled(it.qualified_name.clone(), Style::default().fg(Color::White)),
                    Span::styled(
                        format!("  ({})", it.file_path),
                        Style::default().fg(COLOR_MUTED),
                    ),
                ]))
            }
            LinkChoice::ChangedCallee(id) => {
                let it = &state.map.items[*id];
                ListItem::new(Line::from(vec![
                    Span::styled(" → CALLEE   ", Style::default().fg(COLOR_ACCENT)),
                    Span::styled(it.qualified_name.clone(), Style::default().fg(Color::White)),
                    Span::styled(
                        format!("  ({})", it.file_path),
                        Style::default().fg(COLOR_MUTED),
                    ),
                ]))
            }
            LinkChoice::ExternalCaller(ext) => ListItem::new(Line::from(vec![
                Span::styled(
                    " ⚠ EXTERNAL ",
                    Style::default()
                        .fg(COLOR_YELLOW)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{}:{}  ", ext.file_path, ext.line),
                    Style::default().fg(Color::White),
                ),
                Span::styled(
                    truncate_str(&ext.snippet, 55),
                    Style::default().fg(COLOR_MUTED),
                ),
            ])),
        })
        .collect();

    let list = List::new(items).block(block).highlight_style(
        Style::default()
            .bg(Color::Rgb(36, 48, 68))
            .add_modifier(Modifier::BOLD),
    );
    let mut ls = ListState::default();
    ls.select(Some(selected.min(choices.len().saturating_sub(1))));
    f.render_stateful_widget(list, area, &mut ls);
}

#[allow(clippy::too_many_arguments)]
fn render_herdr_modal(
    f: &mut Frame,
    state: &AppState,
    terminals: &[crate::tui::state::HerdrTerminal],
    selected_terminal: usize,
    note_input: &str,
    loading: bool,
    error: Option<&str>,
) {
    let area = centered_rect(72, 60, f.area());
    f.render_widget(Clear, area);

    let sym = state
        .current_item_id()
        .and_then(|id| state.map.item(id))
        .map(|i| i.qualified_name.as_str())
        .unwrap_or("selection");

    let block = Block::default()
        .title(format!(
            " Send to herdr-core (hc) — `{sym}` (↑/↓ select, Enter send, Esc cancel) "
        ))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(COLOR_PURPLE));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(4), Constraint::Length(3)])
        .split(inner);

    if loading {
        f.render_widget(
            Paragraph::new("Querying `hc ls --json`…").style(Style::default().fg(COLOR_YELLOW)),
            chunks[0],
        );
    } else if let Some(err) = error {
        f.render_widget(
            Paragraph::new(format!("hc error: {err}")).style(Style::default().fg(COLOR_RED)),
            chunks[0],
        );
    } else if terminals.is_empty() {
        f.render_widget(
            Paragraph::new(
                "No live `hc` terminals found. Start one with `hc run --bg claude` or `hc run --bg agy`.",
            )
            .wrap(Wrap { trim: false })
            .style(Style::default().fg(COLOR_MUTED)),
            chunks[0],
        );
    } else {
        let items: Vec<ListItem> = terminals
            .iter()
            .map(|t| {
                ListItem::new(Line::from(vec![
                    Span::styled(
                        format!(" {:<6} ", t.id),
                        Style::default()
                            .fg(COLOR_CYAN)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("{:<16} ", t.name), Style::default().fg(Color::White)),
                    Span::styled(format!("[{}] ", t.status), Style::default().fg(COLOR_YELLOW)),
                    Span::styled(t.command.clone(), Style::default().fg(COLOR_MUTED)),
                ]))
            })
            .collect();
        let list = List::new(items).highlight_style(
            Style::default()
                .bg(Color::Rgb(48, 36, 68))
                .add_modifier(Modifier::BOLD),
        );
        let mut ls = ListState::default();
        ls.select(Some(
            selected_terminal.min(terminals.len().saturating_sub(1)),
        ));
        f.render_stateful_widget(list, chunks[0], &mut ls);
    }

    let note_widget = Paragraph::new(Line::from(vec![
        Span::styled(
            "Note/Prompt> ",
            Style::default()
                .fg(COLOR_YELLOW)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("{note_input}█"), Style::default().fg(Color::White)),
    ]))
    .block(
        Block::default()
            .borders(Borders::TOP)
            .border_style(Style::default().fg(COLOR_BORDER_DIM)),
    );
    f.render_widget(note_widget, chunks[1]);
}

fn render_help_modal(f: &mut Frame) {
    let area = centered_rect(64, 70, f.area());
    f.render_widget(Clear, area);

    let help_lines = vec![
        Line::from(Span::styled(
            "Navigation & Structure",
            Style::default().fg(COLOR_CYAN).add_modifier(Modifier::BOLD),
        )),
        Line::from("  j / k or ↑ / ↓      Move selection (Map) or scroll (Code)"),
        Line::from("  Ctrl+d / Ctrl+u     Half-page scroll Code pane"),
        Line::from("  Tab                 Switch focus between Map and Code"),
        Line::from("  Space / Enter       Collapse or expand group header"),
        Line::from("  1 / 2 / 3 / 4       Group by Impact / AI Chapters / Crate / Files"),
        Line::from("  n / t / u           Toggle Noise / Tests / Unreviewed-only"),
        Line::from("  /                   Live search filter (Esc clears)"),
        Line::from(""),
        Line::from(Span::styled(
            "Graph & Review Flow",
            Style::default().fg(COLOR_CYAN).add_modifier(Modifier::BOLD),
        )),
        Line::from("  g                   Jump to Caller, Callee, or Unchanged Blast-Radius Caller"),
        Line::from("  [ / Backspace       Navigate back in jump history"),
        Line::from("  ]                   Navigate forward in jump history"),
        Line::from("  r                   Toggle [✓] reviewed on current item"),
        Line::from("  R                   Mark reviewed & jump to next unreviewed item"),
        Line::from(""),
        Line::from(Span::styled(
            "AI & herdr-core Integration",
            Style::default().fg(COLOR_PURPLE).add_modifier(Modifier::BOLD),
        )),
        Line::from("  C                   Run AI intent clustering & 1-line risk flags"),
        Line::from("  ?                   Toggle anchored AI Q&A drawer"),
        Line::from("  H                   Send symbol context + note to a live `hc` agent terminal"),
        Line::from("  q / Ctrl+c          Quit"),
    ];

    let widget = Paragraph::new(help_lines)
        .block(
            Block::default()
                .title(" Keybindings (Esc or F1 to close) ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(COLOR_ACCENT)),
        )
        .wrap(Wrap { trim: false });
    f.render_widget(widget, area);
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyze::{AnalyzeOptions, analyze_diff};
    use crate::model::{DiffTarget, FileStatus, RawFileDiff, RawHunk};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::path::PathBuf;

    #[test]
    fn renders_main_layout_and_modals_without_panicking() {
        let old_src = "pub struct Foo { pub a: u32 }\npub fn bar(f: &Foo) -> u32 { f.a }\n";
        let new_src = "pub struct Foo { pub a: u32, pub b: bool }\npub fn bar(f: &Foo) -> u32 { if f.b { f.a } else { 0 } }\n";

        let file = RawFileDiff {
            old_path: Some("crate-a/src/lib.rs".into()),
            new_path: Some("crate-a/src/lib.rs".into()),
            status: FileStatus::Modified,
            old_content: Some(old_src.into()),
            new_content: Some(new_src.into()),
            is_binary: false,
            hunks: vec![RawHunk {
                old_start: 1,
                old_count: 2,
                new_start: 1,
                new_count: 2,
                added_lines: vec![1, 2],
                removed_lines: vec![1, 2],
            }],
        };

        let map = analyze_diff(
            DiffTarget {
                repo_root: PathBuf::from("."),
                spec: "HEAD".into(),
                base_ref: None,
                head_ref: None,
                title: "feat: test render".into(),
            },
            &[file],
            &AnalyzeOptions {
                scan_blast_radius: false,
                max_blast_refs_per_item: 5,
            },
        );

        let mut app = AppState::new(map, "agy".into());
        let backend = TestBackend::new(120, 36);
        let mut terminal = Terminal::new(backend).unwrap();

        // Base split layout
        terminal.draw(|f| render(f, &app)).unwrap();

        // With AI drawer open
        app.ai_drawer_open = true;
        terminal.draw(|f| render(f, &app)).unwrap();

        // With Links modal open
        app.open_links_modal();
        terminal.draw(|f| render(f, &app)).unwrap();

        // With Help modal open
        app.modal = ModalState::Help;
        terminal.draw(|f| render(f, &app)).unwrap();

        // With Herdr modal open
        app.modal = ModalState::HerdrSend {
            terminals: vec![crate::tui::state::HerdrTerminal {
                id: "t1".into(),
                name: "claude".into(),
                command: "claude".into(),
                status: "idle".into(),
            }],
            selected_terminal: 0,
            note_input: "check lock ordering".into(),
            loading: false,
            error: None,
        };
        terminal.draw(|f| render(f, &app)).unwrap();
    }
}

