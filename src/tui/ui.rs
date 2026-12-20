use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap,
};

use crate::model::{ChangeKind, DiffLineKind, HazardKind, ImpactCategory, RiskSeverity, SymbolKind};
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
const COLOR_ORANGE: Color = Color::Rgb(240, 152, 92);
const COLOR_PURPLE: Color = Color::Rgb(198, 130, 230);
const COLOR_CYAN: Color = Color::Rgb(95, 200, 210);

pub fn render(f: &mut Frame, state: &mut AppState) {
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(1),
        ])
        .split(f.area());

    render_header(f, state, outer[0]);

    if state.ai_drawer_open && state.zoom_ai_drawer {
        render_ai_drawer(f, state, outer[1]);
    } else {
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

        if state.zoom_code {
            render_code_pane(f, state, main_area);
        } else {
            let panes = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(36), Constraint::Percentage(64)])
                .split(main_area);

            render_map_pane(f, state, panes[0]);
            render_code_pane(f, state, panes[1]);
        }
    }

    render_footer(f, state, outer[2]);

    // Overlays / modals (take mutable access to persisted ListState inside modal)
    let area = f.area();
    let focused_sym_name = state
        .current_item_id()
        .and_then(|id| state.map.item(id).map(|i| i.qualified_name.clone()))
        .unwrap_or_else(|| "selection".to_string());
    match &mut state.modal {
        ModalState::None => {}
        ModalState::Help { scroll } => render_help_modal(f, scroll),
        ModalState::Links {
            choices,
            selected,
            list_state,
        } => {
            list_state.select(Some((*selected).min(choices.len().saturating_sub(1))));
            render_links_modal(f, &state.map, choices, list_state, area);
        }
        ModalState::HerdrSend {
            terminals,
            selected_terminal,
            list_state,
            note_input,
            loading,
            error,
        } => {
            if !terminals.is_empty() {
                list_state.select(Some((*selected_terminal).min(terminals.len() - 1)));
            }
            render_herdr_modal(
                f,
                &focused_sym_name,
                terminals,
                list_state,
                note_input,
                *loading,
                error.as_deref(),
                area,
            );
        }
    }
}

fn render_header(f: &mut Frame, state: &AppState, area: Rect) {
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
            format!(" AI({}): [C] cluster [?] ask ", state.ai_backend_name),
            Style::default().fg(COLOR_MUTED),
        )
    };

    // Per-category progress counters: e.g. `API 2/7 · Logic 5/20 · Tests 0/12`
    let mut cat_progress: Vec<String> = Vec::new();
    for cat in [
        ImpactCategory::ApiAndTypes,
        ImpactCategory::CoreLogic,
        ImpactCategory::Tests,
    ] {
        let total = state
            .map
            .items
            .iter()
            .filter(|i| i.category == cat)
            .count();
        if total > 0 {
            let done = state
                .map
                .items
                .iter()
                .filter(|i| i.category == cat && state.reviewed.contains(&i.id))
                .count();
            cat_progress.push(format!("{} {done}/{total}", cat.short_title()));
        }
    }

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
            truncate_str(&state.map.target.title, 48),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            format!("+{}", state.map.stats.git_additions),
            Style::default().fg(COLOR_GREEN),
        ),
        Span::raw("/"),
        Span::styled(
            format!("-{}", state.map.stats.git_deletions),
            Style::default().fg(COLOR_RED),
        ),
        Span::styled(
            format!("  │  {}  │  ", cat_progress.join(" · ")),
            Style::default().fg(COLOR_MUTED),
        ),
        ai_badge,
    ]);

    let mut tab_spans: Vec<Span> = Vec::new();
    for mode in GroupMode::all() {
        let active = state.group_mode == mode;
        let (text, style) = if active {
            (
                format!("[{}]", mode.label()),
                Style::default()
                    .fg(Color::Black)
                    .bg(COLOR_CYAN)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            (format!(" {} ", mode.label()), Style::default().fg(COLOR_MUTED))
        };
        tab_spans.push(Span::styled(text, style));
        tab_spans.push(Span::raw(" "));
    }

    tab_spans.push(Span::styled("│ ", Style::default().fg(COLOR_BORDER_DIM)));
    tab_spans.push(filter_chip("[n]Noise", !state.hide_noise, COLOR_ACCENT));
    tab_spans.push(Span::raw(" "));
    tab_spans.push(filter_chip("[t]Tests", !state.hide_tests, COLOR_ACCENT));
    tab_spans.push(Span::raw(" "));
    tab_spans.push(filter_chip("[u]Unrev", state.unreviewed_only, COLOR_GREEN));
    tab_spans.push(Span::raw(" "));
    tab_spans.push(filter_chip(
        &format!("[!]Hazards({})", state.map.stats.hazard_items),
        state.hazards_only,
        COLOR_ORANGE,
    ));

    if let Some(ci) = state.concept_focus {
        let total = state.ai.as_ref().map(|a| a.chapters.len()).unwrap_or(0);
        tab_spans.push(Span::raw(" "));
        tab_spans.push(Span::styled(
            format!(" [f]CONCEPT {}/{total} ", ci + 1),
            Style::default()
                .fg(Color::Black)
                .bg(COLOR_PURPLE)
                .add_modifier(Modifier::BOLD),
        ));
    }

    if state.subgraph_focus.is_some() {
        tab_spans.push(Span::raw(" "));
        tab_spans.push(Span::styled(
            " [f]SUBGRAPH ",
            Style::default()
                .fg(Color::Black)
                .bg(COLOR_PURPLE)
                .add_modifier(Modifier::BOLD),
        ));
    }

    if state.zoom_ai_drawer && state.ai_drawer_open {
        tab_spans.push(Span::raw(" "));
        tab_spans.push(Span::styled(
            " [Z]AI-FULL ",
            Style::default()
                .fg(Color::Black)
                .bg(COLOR_PURPLE)
                .add_modifier(Modifier::BOLD),
        ));
    } else if state.zoom_code {
        tab_spans.push(Span::raw(" "));
        tab_spans.push(Span::styled(
            " [z]ZOOM ",
            Style::default()
                .fg(Color::Black)
                .bg(COLOR_YELLOW)
                .add_modifier(Modifier::BOLD),
        ));
    }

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

    let block = Block::default()
        .borders(Borders::BOTTOM)
        .border_style(Style::default().fg(COLOR_BORDER_DIM));
    let header = Paragraph::new(vec![line1, Line::from(tab_spans)]).block(block);
    f.render_widget(header, area);
}

fn filter_chip(label: &str, active: bool, active_color: Color) -> Span<'static> {
    if active {
        Span::styled(
            format!("●{label}"),
            Style::default().fg(active_color).add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(format!("○{label}"), Style::default().fg(COLOR_BORDER_DIM))
    }
}

fn render_map_pane(f: &mut Frame, state: &mut AppState, area: Rect) {
    let focused = state.focus == FocusPane::Map;
    let border_color = if focused {
        COLOR_ACCENT
    } else {
        COLOR_BORDER_DIM
    };
    let border_type = if focused {
        BorderType::Double
    } else {
        BorderType::Plain
    };
    let focus_dot = if focused { "● " } else { "" };
    let title = if state.group_mode == GroupMode::Concepts {
        if state.concepts_enabled {
            if let Some(ai) = &state.ai {
                format!(" {focus_dot}Concepts ({})  [a]off [C]re-run ", ai.chapters.len())
            } else {
                format!(" {focus_dot}Concepts ")
            }
        } else {
            format!(" {focus_dot}Concepts (OFF) ")
        }
    } else {
        format!(" {focus_dot}Review Map ")
    };

    let chapter_banner = state.active_chapter_banner();

    let outer = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(Style::default().fg(border_color));
    let inner = outer.inner(area);
    f.render_widget(outer, area);

    // Dedicated activation / loading / paused state inside `3:Concepts`
    if state.group_mode == GroupMode::Concepts && (!state.concepts_enabled || state.ai.is_none()) {
        render_concepts_prompt_card(f, state, inner);
        return;
    }

    let list_area = if let Some((title, intent)) = chapter_banner {
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(2), Constraint::Min(3)])
            .split(inner);
        let banner = Paragraph::new(vec![Line::from(vec![
            Span::styled(
                format!("{title}: "),
                Style::default().fg(COLOR_CYAN).add_modifier(Modifier::BOLD),
            ),
            Span::styled(intent, Style::default().fg(Color::Rgb(205, 212, 224))),
        ])])
        .wrap(Wrap { trim: true })
        .block(
            Block::default()
                .borders(Borders::BOTTOM)
                .border_style(Style::default().fg(COLOR_BORDER_DIM)),
        );
        f.render_widget(banner, split[0]);
        split[1]
    } else {
        inner
    };

    let max_width = list_area.width as usize;

    let list_items: Vec<ListItem> = state
        .rows
        .iter()
        .map(|row| match row {
            MapRow::GroupHeader {
                title,
                item_ids,
                reviewed_count,
                collapsed,
                ..
            } => {
                let arrow = if *collapsed { "▶" } else { "▼" };
                let count = item_ids.len();
                let count_str = format!(" ({reviewed_count}/{count})");
                let title_budget = max_width
                    .saturating_sub(count_str.chars().count() + 5)
                    .max(10);
                let spans = vec![
                    Span::styled(
                        format!("{arrow} {}", truncate_str(title, title_budget)),
                        Style::default()
                            .fg(COLOR_CYAN)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(count_str, Style::default().fg(COLOR_MUTED)),
                ];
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
                    ChangeKind::FormattingOnly | ChangeKind::CommentsOnly => COLOR_MUTED,
                };
                let badge = Span::styled(
                    format!("{:>3} ", item.change_kind.badge()),
                    Style::default()
                        .fg(badge_color)
                        .add_modifier(Modifier::BOLD),
                );

                // Deterministic hazard chip or AI risk badge
                let hazard_span = if let Some(first_h) = item.hazards.first() {
                    let h_col = match first_h.kind {
                        HazardKind::Unsafe | HazardKind::PanicPath => COLOR_RED,
                        HazardKind::ErrorSwallowed
                        | HazardKind::Concurrency
                        | HazardKind::PersistenceIo => COLOR_ORANGE,
                        HazardKind::LintAllow | HazardKind::DependencyChange => COLOR_YELLOW,
                    };
                    Some(Span::styled(
                        "▲ ",
                        Style::default().fg(h_col).add_modifier(Modifier::BOLD),
                    ))
                } else {
                    state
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
                            RiskSeverity::Low => {
                                Span::styled("!L ", Style::default().fg(COLOR_MUTED))
                            }
                        })
                };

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
                let hazard_cols = hazard_span
                    .as_ref()
                    .map(|s| s.content.chars().count())
                    .unwrap_or(0);
                let reserved =
                    10 + hazard_cols + delta.chars().count() + suffix.chars().count();
                let name_budget = max_width.saturating_sub(reserved).max(8);
                let name_style = if is_rev {
                    Style::default().fg(COLOR_MUTED)
                } else {
                    Style::default().fg(Color::White)
                };

                let mut spans = vec![Span::raw(" "), mark, badge];
                if let Some(hs) = hazard_span {
                    spans.push(hs);
                }
                spans.push(Span::styled(
                    truncate_str(&label_core, name_budget),
                    name_style,
                ));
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
        .highlight_symbol("▸ ")
        .highlight_style(
            Style::default()
                .bg(Color::Rgb(36, 48, 68))
                .add_modifier(Modifier::BOLD),
        );

    // Uses persisted `state.map_list_state` so scroll position is preserved across frames!
    f.render_stateful_widget(list, list_area, &mut state.map_list_state);
}

fn render_code_pane(f: &mut Frame, state: &AppState, area: Rect) {
    let focused = state.focus == FocusPane::Code;
    let border_color = if focused {
        COLOR_ACCENT
    } else {
        COLOR_BORDER_DIM
    };
    let border_type = if focused {
        BorderType::Double
    } else {
        BorderType::Plain
    };

    let Some(view) = &state.code_view else {
        let empty = Paragraph::new("Select an item on the left to inspect its diff.")
            .style(Style::default().fg(COLOR_MUTED))
            .block(
                Block::default()
                    .title(if focused { " ● Code " } else { " Code " })
                    .borders(Borders::ALL)
                    .border_type(border_type)
                    .border_style(Style::default().fg(border_color)),
            );
        f.render_widget(empty, area);
        return;
    };

    match view {
        CodeViewTarget::Item(id) => {
            render_item_code_pane(f, state, *id, area, border_color, border_type, focused)
        }
        CodeViewTarget::ConceptOverview(ci) => {
            render_concept_overview_pane(f, state, *ci, area, border_color, border_type, focused)
        }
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
            border_type,
            focused,
        ),
    }
}

fn render_item_code_pane(
    f: &mut Frame,
    state: &AppState,
    id: usize,
    area: Rect,
    border_color: Color,
    border_type: BorderType,
    focused: bool,
) {
    let item = &state.map.items[id];
    let is_rust = item.file_path.ends_with(".rs");

    let active_lines = if state.expand_full_symbol {
        &item.full_diff_lines
    } else {
        &item.diff_lines
    };
    let total_lines = active_lines.len();
    let approx_view_h = area.height.saturating_sub(7) as usize;
    let scroll_tag = if total_lines > approx_view_h.max(1) {
        let top = (state.code_scroll + 1).min(total_lines);
        let bot = (state.code_scroll + approx_view_h.max(1)).min(total_lines);
        format!(" [{top}-{bot}/{total_lines}]")
    } else {
        String::new()
    };

    let mode_tag = format!(
        "{}{}{}{}",
        if state.expand_full_symbol { " [FULL]" } else { "" },
        if state.wrap_code { " [WRAP]" } else { "" },
        if state.code_h_scroll > 0 && !state.wrap_code {
            format!(" [→{}]", state.code_h_scroll)
        } else {
            String::new()
        },
        scroll_tag,
    );
    let focus_dot = if focused { "● " } else { "" };

    let outer = Block::default()
        .title(format!(
            " {focus_dot}{} [{}]{mode_tag} ",
            item.qualified_name,
            item.kind.short_tag()
        ))
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(Style::default().fg(border_color));
    let inner = outer.inner(area);
    f.render_widget(outer, area);

    // Build dynamic metadata lines: location + graph/tests + hazards/signals + pinned signature diff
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
            format!("⚠ {} ext", item.unchanged_callers.len()),
            Style::default().fg(if item.unchanged_callers.is_empty() {
                COLOR_MUTED
            } else {
                COLOR_YELLOW
            }),
        ),
        Span::raw("  "),
        Span::styled(
            format!("✓ {} tests", item.covering_tests.len()),
            Style::default().fg(if !item.covering_tests.is_empty() {
                COLOR_GREEN
            } else if item.visibility.is_public() && item.category == ImpactCategory::ApiAndTypes {
                COLOR_ORANGE
            } else {
                COLOR_MUTED
            }),
        ),
    ];
    if !state.back_stack.is_empty() {
        graph_spans.push(Span::styled(
            format!("   [←{} back]", state.back_stack.len()),
            Style::default().fg(COLOR_MUTED),
        ));
    }
    meta_lines.push(Line::from(graph_spans));

    // Pinned old -> new signature banner (smart field/variant delta for structs/enums,
    // common-prefix-trimmed diff for functions/methods so we never show `foo… → foo…`)!
    if item.change_kind == ChangeKind::SignatureChanged {
        if matches!(item.kind, SymbolKind::Struct | SymbolKind::Enum | SymbolKind::Union) {
            if let Some(delta_line) = summarize_type_member_delta(item) {
                meta_lines.push(delta_line);
            }
        } else if let (Some(old_s), Some(new_s)) = (&item.old_signature, &item.new_signature) {
            if old_s != new_s {
                let (old_view, new_view) = trim_common_sig_prefix(old_s, new_s, 50);
                meta_lines.push(Line::from(vec![
                    Span::styled("Sig: ", Style::default().fg(COLOR_YELLOW).add_modifier(Modifier::BOLD)),
                    Span::styled(old_view, Style::default().fg(COLOR_RED)),
                    Span::styled("  →  ", Style::default().fg(COLOR_MUTED)),
                    Span::styled(new_view, Style::default().fg(COLOR_GREEN)),
                ]));
            }
        }
    }

    // Static Rust hazards + AI risk + deterministic signals
    let ai_risk = state.ai.as_ref().and_then(|ai| ai.risk_flags.get(&id));
    if !item.hazards.is_empty() || ai_risk.is_some() || !item.signals.is_empty() {
        let mut sig_spans: Vec<Span> = Vec::new();
        for h in &item.hazards {
            let col = match h.kind {
                HazardKind::Unsafe | HazardKind::PanicPath => COLOR_RED,
                HazardKind::ErrorSwallowed
                | HazardKind::Concurrency
                | HazardKind::PersistenceIo => COLOR_ORANGE,
                HazardKind::LintAllow | HazardKind::DependencyChange => COLOR_YELLOW,
            };
            let loc = h.line.map(|l| format!(":L{l}")).unwrap_or_default();
            sig_spans.push(Span::styled(
                format!(" {} ", h.kind.badge()),
                Style::default()
                    .fg(Color::Black)
                    .bg(col)
                    .add_modifier(Modifier::BOLD),
            ));
            sig_spans.push(Span::styled(
                format!(" {}{loc}  ", h.detail),
                Style::default().fg(col),
            ));
        }
        if let Some(rf) = ai_risk {
            let col = match rf.severity {
                RiskSeverity::High => COLOR_RED,
                RiskSeverity::Medium => COLOR_YELLOW,
                RiskSeverity::Low => COLOR_CYAN,
            };
            sig_spans.push(Span::styled(
                format!("AI: {}  ", rf.reason),
                Style::default().fg(col).add_modifier(Modifier::BOLD),
            ));
        }
        if !item.signals.is_empty() {
            sig_spans.push(Span::styled(
                item.signals.join(" · "),
                Style::default().fg(COLOR_MUTED),
            ));
        }
        meta_lines.push(Line::from(sig_spans));
    }

    let meta_height = (meta_lines.len() as u16) + 1;
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(meta_height), Constraint::Min(3)])
        .split(inner);

    let meta_widget = Paragraph::new(meta_lines).block(
        Block::default()
            .borders(Borders::BOTTOM)
            .border_style(Style::default().fg(COLOR_BORDER_DIM)),
    );
    f.render_widget(meta_widget, chunks[0]);

    let h_scroll = if state.wrap_code { 0 } else { state.code_h_scroll };
    let viewport_h = chunks[1].height as usize;

    let (start, end) = if state.wrap_code {
        // When wrapping is enabled, render from scroll offset forward and let Paragraph wrap
        let s = state.code_scroll.min(active_lines.len());
        let e = (s + viewport_h + 20).min(active_lines.len());
        (s, e)
    } else {
        let s = state.code_scroll.min(active_lines.len());
        let e = (s + viewport_h).min(active_lines.len());
        (s, e)
    };

    let mut rendered_lines: Vec<Line> = Vec::with_capacity(end.saturating_sub(start));
    for dl in &active_lines[start..end] {
        if dl.kind == DiffLineKind::Separator {
            rendered_lines.push(Line::from(highlight_diff_line(dl, is_rust, 0)));
            continue;
        }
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
            DiffLineKind::Context | DiffLineKind::Separator => ("   ", COLOR_BORDER_DIM),
        };

        let mut spans = vec![
            Span::styled(
                format!("{old_ln} {new_ln}"),
                Style::default().fg(COLOR_MUTED),
            ),
            Span::styled(gutter, Style::default().fg(gutter_color)),
        ];
        spans.extend(highlight_diff_line(dl, is_rust, h_scroll));
        rendered_lines.push(Line::from(spans));
    }

    if rendered_lines.is_empty() {
        rendered_lines.push(Line::from(Span::styled(
            "  (No line-level diff — item moved/renamed without textual changes)",
            Style::default().fg(COLOR_MUTED),
        )));
    }

    let mut code_para = Paragraph::new(rendered_lines);
    if state.wrap_code {
        code_para = code_para.wrap(Wrap { trim: false });
    }
    f.render_widget(code_para, chunks[1]);
}

fn render_concepts_prompt_card(f: &mut Frame, state: &AppState, area: Rect) {
    let mut lines: Vec<Line> = vec![Line::from("")];

    if state.ai_clustering {
        lines.push(Line::from(vec![
            Span::styled(
                " ⟳ AI CONCEPT SPLIT RUNNING ",
                Style::default()
                    .fg(Color::Black)
                    .bg(COLOR_YELLOW)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(
                "Analyzing {} items across {} files with `{}`…",
                state.map.stats.total_items,
                state.map.stats.total_files,
                state.ai_backend_name
            ),
            Style::default().fg(Color::White),
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Related changes will be grouped into ordered concepts (foundations → logic → wiring → tests) and cached automatically.",
            Style::default().fg(COLOR_MUTED),
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Tip: You can keep reviewing in [1]Impact, [2]Chapters, or [5]Files while this runs.",
            Style::default().fg(COLOR_CYAN),
        )));
    } else if let Some(ai) = &state.ai {
        lines.push(Line::from(Span::styled(
            " AI CONCEPT SPLIT — PAUSED ",
            Style::default()
                .fg(Color::Black)
                .bg(COLOR_MUTED)
                .add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(
                "{} cached concepts ready (generated by `{}`).",
                ai.chapters.len(),
                ai.backend
            ),
            Style::default().fg(Color::White),
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled("[Enter]", Style::default().fg(COLOR_GREEN).add_modifier(Modifier::BOLD)),
            Span::raw(" or "),
            Span::styled("[a]", Style::default().fg(COLOR_GREEN).add_modifier(Modifier::BOLD)),
            Span::raw("  Enable AI Concepts"),
        ]));
        lines.push(Line::from(vec![
            Span::styled("[C]", Style::default().fg(COLOR_YELLOW).add_modifier(Modifier::BOLD)),
            Span::raw("           Re-run & refresh concepts"),
        ]));
    } else if state.ai_backend_name == "none" {
        lines.push(Line::from(Span::styled(
            " AI CONCEPT SPLIT — NO BACKEND ",
            Style::default()
                .fg(Color::Black)
                .bg(COLOR_RED)
                .add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "No local AI CLI found (`agy` or `claude`). Install one or omit `--ai none`.",
            Style::default().fg(COLOR_MUTED),
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Use [2]Chapters for zero-AI deterministic subsystem clustering.",
            Style::default().fg(COLOR_CYAN),
        )));
    } else {
        lines.push(Line::from(vec![
            Span::styled(
                format!(" AI CONCEPT SPLIT ({}) — OFF ", state.ai_backend_name),
                Style::default()
                    .fg(Color::Black)
                    .bg(COLOR_PURPLE)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(
                "Split {} changed items across {} files into distinct concepts ordered for review.",
                state.map.stats.total_items, state.map.stats.total_files
            ),
            Style::default().fg(Color::White),
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "• Groups related types, impls, wiring & covering tests together",
            Style::default().fg(COLOR_MUTED),
        )));
        lines.push(Line::from(Span::styled(
            "• Orders concepts from foundations to orchestration",
            Style::default().fg(COLOR_MUTED),
        )));
        lines.push(Line::from(Span::styled(
            "• Cached automatically per diff fingerprint",
            Style::default().fg(COLOR_MUTED),
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled("[Enter]", Style::default().fg(COLOR_GREEN).add_modifier(Modifier::BOLD)),
            Span::raw(" / "),
            Span::styled("[a]", Style::default().fg(COLOR_GREEN).add_modifier(Modifier::BOLD)),
            Span::raw(" / "),
            Span::styled("[C]", Style::default().fg(COLOR_GREEN).add_modifier(Modifier::BOLD)),
            Span::raw("  Enable & cluster concepts"),
        ]));
    }

    let p = Paragraph::new(lines).wrap(Wrap { trim: false });
    f.render_widget(p, area);
}

fn render_concept_overview_pane(
    f: &mut Frame,
    state: &AppState,
    concept_idx: usize,
    area: Rect,
    border_color: Color,
    border_type: BorderType,
    focused: bool,
) {
    let Some(ai) = &state.ai else {
        return;
    };
    let Some(concept) = ai.chapters.get(concept_idx) else {
        return;
    };
    let total_concepts = ai.chapters.len();
    let focus_dot = if focused { "● " } else { "" };

    let outer = Block::default()
        .title(format!(
            " {focus_dot}Concept {}/{total_concepts}: {} ",
            concept_idx + 1,
            concept.title
        ))
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(Style::default().fg(if focused { COLOR_PURPLE } else { border_color }));
    let inner = outer.inner(area);
    f.render_widget(outer, area);

    let mut reviewed = 0usize;
    let mut adds = 0usize;
    let mut dels = 0usize;
    let mut hazard_items = 0usize;
    let mut test_items = 0usize;
    let mut files = std::collections::BTreeSet::new();

    for &id in &concept.item_ids {
        if state.reviewed.contains(&id) {
            reviewed += 1;
        }
        if let Some(it) = state.map.item(id) {
            adds += it.additions;
            dels += it.deletions;
            if !it.hazards.is_empty() {
                hazard_items += 1;
            }
            if it.category == ImpactCategory::Tests {
                test_items += 1;
            }
            files.insert(it.file_path.as_str());
        }
    }

    let mut meta_lines = vec![Line::from(vec![
        Span::styled(
            format!(" CONCEPT {}/{total_concepts} ", concept_idx + 1),
            Style::default()
                .fg(Color::Black)
                .bg(COLOR_PURPLE)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            concept.intent.clone(),
            Style::default().fg(Color::White),
        ),
    ])];

    let mut stats_spans = vec![
        Span::styled(
            format!("Reviewed {reviewed}/{}", concept.item_ids.len()),
            Style::default().fg(if reviewed == concept.item_ids.len() {
                COLOR_GREEN
            } else {
                COLOR_CYAN
            }),
        ),
        Span::styled("  ·  ", Style::default().fg(COLOR_BORDER_DIM)),
        Span::styled(format!("+{adds}"), Style::default().fg(COLOR_GREEN)),
        Span::raw("/"),
        Span::styled(format!("-{dels}"), Style::default().fg(COLOR_RED)),
        Span::styled(
            format!("  ·  {} files  ·  {test_items} tests", files.len()),
            Style::default().fg(COLOR_MUTED),
        ),
    ];
    if hazard_items > 0 {
        stats_spans.push(Span::styled(
            format!("  ·  ▲ {hazard_items} hazards"),
            Style::default().fg(COLOR_ORANGE).add_modifier(Modifier::BOLD),
        ));
    }
    if !concept.depends_on.is_empty() {
        let dep_labels: Vec<String> = concept
            .depends_on
            .iter()
            .filter_map(|&d| ai.chapters.get(d).map(|c| format!("#{} {}", d + 1, truncate_str(&c.title, 26))))
            .collect();
        if !dep_labels.is_empty() {
            stats_spans.push(Span::styled(
                format!("  ·  Builds on: {}", dep_labels.join(", ")),
                Style::default().fg(COLOR_YELLOW),
            ));
        }
    }
    meta_lines.push(Line::from(stats_spans));

    meta_lines.push(Line::from(vec![
        Span::styled("[j]", Style::default().fg(COLOR_GREEN).add_modifier(Modifier::BOLD)),
        Span::styled(" start reading  ·  ", Style::default().fg(COLOR_MUTED)),
        Span::styled("[f]", Style::default().fg(COLOR_PURPLE).add_modifier(Modifier::BOLD)),
        Span::styled(" isolate only this concept  ·  ", Style::default().fg(COLOR_MUTED)),
        Span::styled("[M]", Style::default().fg(COLOR_CYAN).add_modifier(Modifier::BOLD)),
        Span::styled(" mark concept reviewed", Style::default().fg(COLOR_MUTED)),
    ]));

    let meta_h = (count_wrapped_lines(&meta_lines, inner.width as usize) as u16 + 1)
        .min(inner.height.saturating_sub(4).max(3));
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(meta_h), Constraint::Min(3)])
        .split(inner);

    f.render_widget(
        Paragraph::new(meta_lines)
            .wrap(Wrap { trim: true })
            .block(
                Block::default()
                    .borders(Borders::BOTTOM)
                    .border_style(Style::default().fg(COLOR_BORDER_DIM)),
            ),
        chunks[0],
    );

    let mut body: Vec<Line> = Vec::new();

    // 1. Risk flags & static hazards inside this concept
    let mut flagged: Vec<(usize, String, Color)> = Vec::new();
    for &id in &concept.item_ids {
        if let Some(rf) = ai.risk_flags.get(&id) {
            let col = match rf.severity {
                RiskSeverity::High => COLOR_RED,
                RiskSeverity::Medium => COLOR_YELLOW,
                RiskSeverity::Low => COLOR_CYAN,
            };
            flagged.push((id, format!("AI: {}", rf.reason), col));
        } else if let Some(it) = state.map.item(id) {
            if let Some(h) = it.hazards.first() {
                let loc = h.line.map(|l| format!(":L{l}")).unwrap_or_default();
                flagged.push((
                    id,
                    format!("{} {}{loc}", h.kind.badge(), h.detail),
                    COLOR_ORANGE,
                ));
            }
        }
    }
    if !flagged.is_empty() {
        body.push(Line::from(Span::styled(
            "Hazards & AI Risk Flags in This Concept",
            Style::default()
                .fg(COLOR_ORANGE)
                .add_modifier(Modifier::BOLD),
        )));
        for (id, note, col) in flagged.iter().take(8) {
            if let Some(it) = state.map.item(*id) {
                let short_sym = match &it.container {
                    Some(c) if !c.is_empty() => format!("{c}::{}", it.name),
                    _ => it.name.clone(),
                };
                body.push(Line::from(vec![
                    Span::styled("  ▲ ", Style::default().fg(*col).add_modifier(Modifier::BOLD)),
                    Span::styled(
                        format!("{:<40} ", truncate_str(&short_sym, 40)),
                        Style::default().fg(Color::White),
                    ),
                    Span::styled(note.clone(), Style::default().fg(*col)),
                ]));
            }
        }
        if flagged.len() > 8 {
            body.push(Line::from(Span::styled(
                format!("  … +{} more hazards (press [!] to filter)", flagged.len() - 8),
                Style::default().fg(COLOR_MUTED),
            )));
        }
        body.push(Line::from(""));
    }

    // 2. Ordered Code Walkthrough
    let core_count = concept.item_ids.len().saturating_sub(concept.attached_count);
    body.push(Line::from(Span::styled(
        format!(
            "Ordered Code Walkthrough ({core_count} AI-ordered core · {} attached helpers/tests)",
            concept.attached_count
        ),
        Style::default()
            .fg(COLOR_CYAN)
            .add_modifier(Modifier::BOLD),
    )));

    for (step, &id) in concept.item_ids.iter().enumerate() {
        let Some(it) = state.map.item(id) else { continue };
        let rev = if state.reviewed.contains(&id) { "✓" } else { "·" };
        let rev_col = if state.reviewed.contains(&id) {
            COLOR_GREEN
        } else {
            COLOR_BORDER_DIM
        };
        let badge_col = match it.change_kind {
            ChangeKind::Added => COLOR_GREEN,
            ChangeKind::Deleted => COLOR_RED,
            ChangeKind::SignatureChanged => COLOR_YELLOW,
            ChangeKind::Modified => COLOR_ACCENT,
            ChangeKind::Moved => COLOR_PURPLE,
            ChangeKind::FormattingOnly | ChangeKind::CommentsOnly => COLOR_MUTED,
        };
        let label = match &it.container {
            Some(c) if !c.is_empty() => format!("{c}::{}", it.name),
            _ => it.name.clone(),
        };
        let tag = if it.category == ImpactCategory::Tests {
            " [test]"
        } else if it.category.is_noise() {
            " [noise]"
        } else {
            ""
        };
        body.push(Line::from(vec![
            Span::styled(format!(" {:>2}. ", step + 1), Style::default().fg(COLOR_MUTED)),
            Span::styled(format!("{rev} "), Style::default().fg(rev_col)),
            Span::styled(
                format!("{:>3} ", it.change_kind.badge()),
                Style::default().fg(badge_col).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{:<42} ", truncate_str(&format!("{label}{tag}"), 42)),
                Style::default().fg(if state.reviewed.contains(&id) {
                    COLOR_MUTED
                } else {
                    Color::White
                }),
            ),
            Span::styled(
                format!("+{}/-{}  ", it.additions, it.deletions),
                Style::default().fg(COLOR_MUTED),
            ),
            Span::styled(it.file_path.clone(), Style::default().fg(COLOR_BORDER_DIM)),
        ]));
    }

    let max_scroll = body.len().saturating_sub(chunks[1].height as usize);
    let scroll = state.code_scroll.min(max_scroll);
    f.render_widget(
        Paragraph::new(body).scroll((scroll as u16, 0)),
        chunks[1],
    );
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
    border_type: BorderType,
    focused: bool,
) {
    let origin_name = state
        .map
        .item(from_item)
        .map(|i| i.name.as_str())
        .unwrap_or("symbol");
    let is_rust = file_path.ends_with(".rs");
    let focus_dot = if focused { "● " } else { "" };

    let outer = Block::default()
        .title(format!(
            " {focus_dot}Unchanged Blast-Radius Caller: {file_path}:{focus_line} "
        ))
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(Style::default().fg(COLOR_YELLOW));
    let inner = outer.inner(area);
    f.render_widget(outer, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Min(3)])
        .split(inner);

    let rev_label = state
        .map
        .target
        .head_ref
        .as_deref()
        .unwrap_or("worktree");
    let banner = Paragraph::new(Line::from(vec![
        Span::styled(
            " BLAST RADIUS (UNCHANGED FILE) ",
            Style::default()
                .fg(Color::Black)
                .bg(COLOR_YELLOW)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "  @{rev_label} references `{origin_name}`  │  [ or Backspace to return"
            ),
            Style::default().fg(Color::White),
        ),
    ]))
    .block(
        Block::default()
            .borders(Borders::BOTTOM)
            .border_style(Style::default().fg(COLOR_BORDER_DIM)),
    );
    f.render_widget(banner, chunks[0]);

    let h_scroll = if state.wrap_code { 0 } else { state.code_h_scroll };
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
        spans.extend(highlight_plain_code_line(text, is_rust, is_focus, h_scroll));
        rendered.push(Line::from(spans));
    }

    let mut para = Paragraph::new(rendered);
    if state.wrap_code {
        para = para.wrap(Wrap { trim: false });
    }
    f.render_widget(para, chunks[1]);
}

fn render_ai_drawer(f: &mut Frame, state: &mut AppState, area: Rect) {
    let focused = state.focus == FocusPane::AiDrawer || state.ai_input_active;
    let border_color = if focused {
        COLOR_PURPLE
    } else {
        COLOR_BORDER_DIM
    };
    let border_type = if focused {
        BorderType::Double
    } else {
        BorderType::Plain
    };
    let focus_dot = if focused { "● " } else { "" };

    let focused_sym = state
        .current_item_id()
        .and_then(|id| state.map.item(id))
        .map(|i| i.name.as_str())
        .unwrap_or("none");

    let mut lines: Vec<Line> = Vec::new();
    if state.qa_history.is_empty() {
        lines.push(Line::from(Span::styled(
            "Ask a concise question about the selected symbol (diff + hazards + callers + read-only repo access).",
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

    let inner_w = area.width.saturating_sub(2) as usize;
    let history_h = area.height.saturating_sub(4) as usize;
    let total_visual_lines = count_wrapped_lines(&lines, inner_w);
    let max_scroll = total_visual_lines.saturating_sub(history_h);
    if state.qa_follow_tail {
        state.qa_scroll = max_scroll;
    } else if state.qa_scroll >= max_scroll {
        state.qa_scroll = max_scroll;
        state.qa_follow_tail = true;
    }

    let scroll_tag = if max_scroll > 0 {
        let top = (state.qa_scroll + 1).min(total_visual_lines);
        let bot = (state.qa_scroll + history_h.max(1)).min(total_visual_lines);
        format!(" [{top}-{bot}/{total_visual_lines}]")
    } else {
        String::new()
    };
    let full_tag = if state.zoom_ai_drawer { " [FULL]" } else { "" };
    let hint = if state.ai_input_active {
        "[↑/↓ PgUp/Dn Ctrl+u/d] scroll  [F2] fullscreen  [Esc] nav"
    } else if state.focus == FocusPane::AiDrawer {
        "[j/k Ctrl+u/d G] scroll  [z] fullscreen  [i] ask  [Esc] back"
    } else {
        "[Tab] focus  [Z] fullscreen  [?] close"
    };

    let block = Block::default()
        .title(format!(
            " {focus_dot}AI Context Drawer ({}) — `{focused_sym}`{full_tag}{scroll_tag}  {hint} ",
            state.ai_backend_name
        ))
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(Style::default().fg(border_color));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(2), Constraint::Length(2)])
        .split(inner);

    let history_widget = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((state.qa_scroll as u16, 0));
    f.render_widget(history_widget, chunks[0]);

    let prompt_style = if state.ai_input_active {
        Style::default()
            .fg(COLOR_YELLOW)
            .add_modifier(Modifier::BOLD)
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
            " j/k:move  c:fold  z:zoom  w:wrap  e:expand  o:$EDITOR  r/R:review  M:bulk  g:graph  f:subgraph  !:hazards  C:AI  ?:ask  H:hc  F1:help  q:quit",
            Style::default().fg(COLOR_MUTED),
        )
    };
    f.render_widget(Paragraph::new(Line::from(text)), area);
}

fn render_links_modal(
    f: &mut Frame,
    map: &crate::model::ReviewMap,
    choices: &[LinkChoice],
    list_state: &mut ListState,
    full_area: Rect,
) {
    let area = centered_rect(74, 65, full_area);
    f.render_widget(Clear, area);

    let block = Block::default()
        .title(" Graph Jump — Callers, Callees, Tests & Blast Radius (1-9 / Enter: jump, Esc: close) ")
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(COLOR_CYAN));

    let items: Vec<ListItem> = choices
        .iter()
        .enumerate()
        .map(|(idx, choice)| {
            let num = if idx < 9 {
                format!("{} ", idx + 1)
            } else {
                "  ".to_string()
            };
            let num_span = Span::styled(num, Style::default().fg(COLOR_MUTED));
            match choice {
                LinkChoice::ChangedCaller(id) => {
                    let it = &map.items[*id];
                    ListItem::new(Line::from(vec![
                        num_span,
                        Span::styled("← CALLER   ", Style::default().fg(COLOR_CYAN)),
                        Span::styled(it.qualified_name.clone(), Style::default().fg(Color::White)),
                        Span::styled(
                            format!("  ({})", it.file_path),
                            Style::default().fg(COLOR_MUTED),
                        ),
                    ]))
                }
                LinkChoice::ChangedCallee(id) => {
                    let it = &map.items[*id];
                    ListItem::new(Line::from(vec![
                        num_span,
                        Span::styled("→ CALLEE   ", Style::default().fg(COLOR_ACCENT)),
                        Span::styled(it.qualified_name.clone(), Style::default().fg(Color::White)),
                        Span::styled(
                            format!("  ({})", it.file_path),
                            Style::default().fg(COLOR_MUTED),
                        ),
                    ]))
                }
                LinkChoice::CoveringTest(id) => {
                    let it = &map.items[*id];
                    ListItem::new(Line::from(vec![
                        num_span,
                        Span::styled("✓ TEST     ", Style::default().fg(COLOR_GREEN)),
                        Span::styled(it.qualified_name.clone(), Style::default().fg(Color::White)),
                        Span::styled(
                            format!("  ({})", it.file_path),
                            Style::default().fg(COLOR_MUTED),
                        ),
                    ]))
                }
                LinkChoice::ExternalCaller(ext) => ListItem::new(Line::from(vec![
                    num_span,
                    Span::styled(
                        "⚠ EXTERNAL ",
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
            }
        })
        .collect();

    let list = List::new(items)
        .block(block)
        .highlight_symbol("▸ ")
        .highlight_style(
            Style::default()
                .bg(Color::Rgb(36, 48, 68))
                .add_modifier(Modifier::BOLD),
        );
    f.render_stateful_widget(list, area, list_state);
}

#[allow(clippy::too_many_arguments)]
fn render_herdr_modal(
    f: &mut Frame,
    sym: &str,
    terminals: &[crate::tui::state::HerdrTerminal],
    list_state: &mut ListState,
    note_input: &str,
    loading: bool,
    error: Option<&str>,
    full_area: Rect,
) {
    let area = centered_rect(74, 60, full_area);
    f.render_widget(Clear, area);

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
            Paragraph::new(format!("hc error: {err}"))
                .wrap(Wrap { trim: false })
                .style(Style::default().fg(COLOR_RED)),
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
                    Span::styled(format!("{:<20} ", t.name), Style::default().fg(Color::White)),
                    Span::styled(format!("[{}] ", t.status), Style::default().fg(COLOR_YELLOW)),
                    Span::styled(t.command.clone(), Style::default().fg(COLOR_MUTED)),
                ]))
            })
            .collect();
        let list = List::new(items)
            .highlight_symbol("▸ ")
            .highlight_style(
                Style::default()
                    .bg(Color::Rgb(48, 36, 68))
                    .add_modifier(Modifier::BOLD),
            );
        f.render_stateful_widget(list, chunks[0], list_state);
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

fn render_help_modal(f: &mut Frame, scroll: &mut usize) {
    let area = centered_rect(72, 86, f.area());
    f.render_widget(Clear, area);

    let help_lines = vec![
        Line::from(Span::styled(
            "Navigation & Views",
            Style::default().fg(COLOR_CYAN).add_modifier(Modifier::BOLD),
        )),
        Line::from("  j / k or ↑ / ↓      Move selection (Map) or scroll (Code / AI)"),
        Line::from("  Home / End / G      Jump to top / bottom of focused pane"),
        Line::from("  { / }               Jump to previous / next group header"),
        Line::from("  c                   Collapse / expand all visible groups"),
        Line::from("  Ctrl+d / Ctrl+u     Half-page scroll Code pane"),
        Line::from("  Tab                 Switch focus (Map → Code → AI Drawer)"),
        Line::from("  Space / Enter       Fold/unfold group header or focus Code"),
        Line::from("  1 / 2 / 3 / 4 / 5   Impact / Chapters / Concepts / Crate / Files"),
        Line::from("  a (in 3:Concepts)   Enable / pause AI Concept Split"),
        Line::from("  n / t / u / !       Toggle Noise / Tests / Unreviewed / Hazards-only"),
        Line::from("  /  (Esc clears)     Live search (names, paths, AND diff text)"),
        Line::from(""),
        Line::from(Span::styled(
            "Code Reading & Graph Flow",
            Style::default().fg(COLOR_CYAN).add_modifier(Modifier::BOLD),
        )),
        Line::from("  z                   Zoom Code pane (restores focus on exit)"),
        Line::from("  w                   Toggle line wrap in Code pane"),
        Line::from("  h / l               Pan Code pane horizontally"),
        Line::from("  e                   Toggle compact hunks vs. full symbol diff"),
        Line::from("  o                   Open focused file:line in $EDITOR"),
        Line::from("  g (1-9 / Enter)     Jump to Caller, Callee, Test, or Blast-Radius"),
        Line::from("  f                   Subgraph focus (on item) or Concept focus (on header)"),
        Line::from("  [ / Backspace / ]   Jump history back / forward"),
        Line::from("  r / R / M           Toggle reviewed / mark & advance / bulk-mark group"),
        Line::from(""),
        Line::from(Span::styled(
            "AI & herdr-core Integration",
            Style::default()
                .fg(COLOR_PURPLE)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("  C                   Run / re-run AI concept split & risk flags (cached)"),
        Line::from("  ?                   Toggle anchored AI Q&A drawer (read-only repo)"),
        Line::from("  Z / F2 (or z in AI) Fullscreen AI Context Drawer (Esc/z exits)"),
        Line::from("  ↑/↓ Ctrl+u/d PgUp/Dn Scroll AI drawer (works while typing too!)"),
        Line::from("  H                   Send symbol anchor + note to live `hc` terminal"),
        Line::from("  q / Ctrl+c          Quit (reviewed state persists automatically)"),
    ];

    let inner_h = area.height.saturating_sub(2) as usize;
    let max_scroll = help_lines.len().saturating_sub(inner_h);
    *scroll = (*scroll).min(max_scroll);

    let title = if max_scroll > 0 {
        format!(
            " Keybindings (j/k scroll {}/{}, Esc or F1 to close) ",
            *scroll + 1,
            max_scroll + 1
        )
    } else {
        " Keybindings (Esc or F1 to close) ".to_string()
    };

    let widget = Paragraph::new(help_lines)
        .scroll((*scroll as u16, 0))
        .block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_type(BorderType::Double)
                .border_style(Style::default().fg(COLOR_ACCENT)),
        )
        .wrap(Wrap { trim: false });
    f.render_widget(widget, area);
}

/// Summarizes added/removed struct fields or enum variants from diff lines instead of showing
/// identical truncated `pub struct Foo { ... → pub struct Foo { ...` banners.
fn summarize_type_member_delta(item: &crate::model::ReviewItem) -> Option<Line<'static>> {
    let mut added: Vec<String> = Vec::new();
    let mut removed: Vec<String> = Vec::new();

    for dl in &item.diff_lines {
        let target = match dl.kind {
            DiffLineKind::Added => &mut added,
            DiffLineKind::Removed => &mut removed,
            _ => continue,
        };
        let t = dl.text.trim();
        if t.is_empty()
            || t.starts_with("//")
            || t.starts_with("#[")
            || t.starts_with("pub struct ")
            || t.starts_with("struct ")
            || t.starts_with("pub enum ")
            || t.starts_with("enum ")
            || t.starts_with("pub union ")
            || t.starts_with("union ")
            || t == "{"
            || t == "}"
        {
            continue;
        }
        // Strip leading `pub(...)` visibility if present
        let rest = strip_leading_vis(t);
        let ident = if item.kind == SymbolKind::Enum {
            // Enum variant: `VariantName` before `(`, `{`, `=`, `,`
            rest.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .next()
                .unwrap_or("")
        } else if let Some((lhs, rhs)) = rest.split_once(':') {
            // Struct field: `field_name: Type` (ignore path `::` like `clippy::disallowed_types`)
            if rhs.starts_with(':') { "" } else { lhs.trim() }
        } else {
            ""
        };
        if !ident.is_empty()
            && ident
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !target.iter().any(|s| s == ident)
        {
            target.push(ident.to_string());
        }
    }

    // Filter out names that were merely edited (present in both added and removed) -> show as `~name`
    let mut only_added = Vec::new();
    let mut only_removed = Vec::new();
    let mut modified = Vec::new();
    for a in &added {
        if removed.contains(a) {
            modified.push(a.clone());
        } else {
            only_added.push(a.clone());
        }
    }
    for r in &removed {
        if !added.contains(r) {
            only_removed.push(r.clone());
        }
    }

    if only_added.is_empty() && only_removed.is_empty() && modified.is_empty() {
        return None;
    }

    let label = if item.kind == SymbolKind::Enum {
        "Variants: "
    } else {
        "Fields: "
    };
    let mut spans = vec![Span::styled(
        label,
        Style::default()
            .fg(COLOR_YELLOW)
            .add_modifier(Modifier::BOLD),
    )];
    let mut first = true;
    for name in only_added.iter().take(6) {
        if !first {
            spans.push(Span::styled(", ", Style::default().fg(COLOR_MUTED)));
        }
        first = false;
        spans.push(Span::styled(format!("+{name}"), Style::default().fg(COLOR_GREEN)));
    }
    for name in only_removed.iter().take(6) {
        if !first {
            spans.push(Span::styled(", ", Style::default().fg(COLOR_MUTED)));
        }
        first = false;
        spans.push(Span::styled(format!("-{name}"), Style::default().fg(COLOR_RED)));
    }
    for name in modified.iter().take(4) {
        if !first {
            spans.push(Span::styled(", ", Style::default().fg(COLOR_MUTED)));
        }
        first = false;
        spans.push(Span::styled(format!("~{name}"), Style::default().fg(COLOR_YELLOW)));
    }
    let extra = only_added
        .len()
        .saturating_sub(6)
        + only_removed.len().saturating_sub(6)
        + modified.len().saturating_sub(4);
    if extra > 0 {
        spans.push(Span::styled(
            format!(" (+{extra} more)"),
            Style::default().fg(COLOR_MUTED),
        ));
    }
    Some(Line::from(spans))
}

fn strip_leading_vis(s: &str) -> &str {
    let s = s.trim_start();
    if let Some(rest) = s.strip_prefix("pub") {
        let rest = rest.trim_start();
        if rest.starts_with('(') {
            if let Some(end) = rest.find(')') {
                return rest[end + 1..].trim_start();
            }
        }
        if s.len() > 3 && !s.as_bytes()[3].is_ascii_alphanumeric() && s.as_bytes()[3] != b'_' {
            return rest;
        }
    }
    s
}

/// Trims a long shared prefix from `old_s` and `new_s` so the changed portion is always shown.
fn trim_common_sig_prefix(old_s: &str, new_s: &str, max_chars: usize) -> (String, String) {
    let old_chars: Vec<char> = old_s.chars().collect();
    let new_chars: Vec<char> = new_s.chars().collect();
    let common = old_chars
        .iter()
        .zip(new_chars.iter())
        .take_while(|(a, b)| a == b)
        .count();

    if common > max_chars.saturating_sub(14) && old_chars.len().max(new_chars.len()) > max_chars {
        let skip = common.saturating_sub(12);
        let o_tail: String = old_chars[skip..].iter().collect();
        let n_tail: String = new_chars[skip..].iter().collect();
        (
            format!("…{}", truncate_str(&o_tail, max_chars.saturating_sub(1))),
            format!("…{}", truncate_str(&n_tail, max_chars.saturating_sub(1))),
        )
    } else {
        (truncate_str(old_s, max_chars), truncate_str(new_s, max_chars))
    }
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

/// Counts visual rows after word-wrapping `lines` to `width` columns.
fn count_wrapped_lines(lines: &[Line<'_>], width: usize) -> usize {
    let w = width.max(1);
    let mut total = 0usize;
    for line in lines {
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        if text.is_empty() {
            total += 1;
            continue;
        }
        let mut cur_w = 0usize;
        let mut rows = 1usize;
        for part in text.split_inclusive(' ') {
            let pw = part.chars().count();
            if cur_w > 0 && cur_w + pw > w {
                rows += 1;
                cur_w = pw % w;
                if pw > w {
                    rows += (pw - 1) / w;
                }
            } else {
                cur_w += pw;
                if cur_w > w {
                    rows += (cur_w - 1) / w;
                    cur_w %= w;
                }
            }
        }
        total += rows;
    }
    total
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
    fn renders_main_layout_zoom_wrap_chapters_and_modals_without_panicking() {
        let old_src = "pub struct Foo { pub a: u32 }\npub fn bar(f: &Foo) -> u32 { f.a }\n";
        let new_src = "pub struct Foo { pub a: u32, pub b: bool }\npub fn bar(f: &Foo) -> u32 { if f.b { f.a } else { panic!(\"bad\") } }\n";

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

        terminal.draw(|f| render(f, &mut app)).unwrap();

        app.group_mode = GroupMode::Chapters;
        app.rebuild_rows();
        terminal.draw(|f| render(f, &mut app)).unwrap();

        // Exercise dedicated `3:Concepts` tab both OFF and ON with Concept Overview + Focus
        app.group_mode = GroupMode::Concepts;
        app.concepts_enabled = false;
        app.rebuild_rows();
        terminal.draw(|f| render(f, &mut app)).unwrap();

        app.ai = Some(crate::model::AiEnrichment {
            backend: "test".into(),
            chapters: vec![crate::model::AiChapter {
                title: "Core API".into(),
                intent: "Adds Foo::b and updates bar".into(),
                depends_on: vec![],
                item_ids: vec![0, 1],
                attached_count: 0,
            }],
            risk_flags: std::collections::HashMap::new(),
        });
        app.concepts_enabled = true;
        app.rebuild_rows();
        app.selected_row = 0;
        app.move_selection(0);
        terminal.draw(|f| render(f, &mut app)).unwrap();

        app.toggle_subgraph_focus(); // isolates Concept #1
        assert_eq!(app.concept_focus, Some(0));
        terminal.draw(|f| render(f, &mut app)).unwrap();
        app.toggle_subgraph_focus(); // exits Concept focus
        assert_eq!(app.concept_focus, None);

        app.zoom_code = true;
        app.wrap_code = true;
        app.expand_full_symbol = true;
        terminal.draw(|f| render(f, &mut app)).unwrap();

        app.zoom_code = false;
        app.ai_drawer_open = true;
        terminal.draw(|f| render(f, &mut app)).unwrap();

        app.open_links_modal();
        terminal.draw(|f| render(f, &mut app)).unwrap();

        app.modal = ModalState::Help { scroll: 0 };
        terminal.draw(|f| render(f, &mut app)).unwrap();

        let mut ls = ListState::default();
        ls.select(Some(0));
        app.modal = ModalState::HerdrSend {
            terminals: vec![crate::tui::state::HerdrTerminal {
                id: "t1".into(),
                name: "claude".into(),
                command: "claude".into(),
                status: "idle:claude-code".into(),
            }],
            selected_terminal: 0,
            list_state: ls,
            note_input: "check lock ordering".into(),
            loading: false,
            error: None,
        };
        terminal.draw(|f| render(f, &mut app)).unwrap();
    }

    #[test]
    fn ai_drawer_follow_tail_shows_end_of_long_wrapped_answer() {
        let map = analyze_diff(
            DiffTarget {
                repo_root: PathBuf::from("."),
                spec: "HEAD".into(),
                base_ref: None,
                head_ref: None,
                title: "test".into(),
            },
            &[],
            &AnalyzeOptions {
                scan_blast_radius: false,
                max_blast_refs_per_item: 5,
            },
        );
        let mut app = AppState::new(map, "claude".into());
        app.ai_drawer_open = true;
        app.qa_follow_tail = true;
        let mut answer = String::new();
        for i in 0..14 {
            answer.push_str(&format!(
                "- Bullet {i}: this is a long wrapped explanation line with plenty of words so ratatui wraps across multiple visual rows cleanly.\n"
            ));
        }
        answer.push_str("- Final bullet: END_SENTINEL");
        app.qa_history.push(crate::tui::state::QaEntry {
            item_id: 0,
            item_label: "World".into(),
            question: "How does it work?".into(),
            answer,
            pending: false,
        });

        let backend = TestBackend::new(130, 36);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();

        let buf = terminal.backend().buffer();
        let screen: String = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            screen.contains("END_SENTINEL"),
            "Expected END_SENTINEL to be visible in AI drawer tail, got:\n{screen}"
        );

        // Scroll up to top and toggle fullscreen AI drawer
        app.scroll_ai_drawer(-100);
        app.toggle_zoom_ai_drawer();
        assert!(app.zoom_ai_drawer);
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let buf2 = terminal.backend().buffer();
        let screen2: String = (0..buf2.area.height)
            .map(|y| {
                (0..buf2.area.width)
                    .map(|x| buf2[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(screen2.contains("[Z]AI-FULL"));
        assert!(screen2.contains("[FULL]"));
        assert!(screen2.contains("Bullet 0:"));
    }
}
