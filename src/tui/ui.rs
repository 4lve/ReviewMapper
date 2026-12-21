use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap,
};

use crate::model::{ChangeKind, ImpactCategory, RiskSeverity, StoryKind, SymbolKind};
use crate::tui::highlight::highlight_plain_code_line;
use crate::tui::markdown::render_markdown;
use crate::tui::story::{
    change_color, hazard_color, render_description, render_peek, render_story_pane,
};
use crate::tui::state::{
    AppState, CodeViewTarget, FocusPane, GroupMode, LinkChoice, MapRow, ModalState,
};

pub(super) const COLOR_ACCENT: Color = Color::Rgb(122, 182, 255);
pub(super) const COLOR_BORDER_DIM: Color = Color::Rgb(68, 76, 92);
pub(super) const COLOR_MUTED: Color = Color::Rgb(132, 142, 160);
pub(super) const COLOR_GREEN: Color = Color::Rgb(120, 210, 140);
pub(super) const COLOR_RED: Color = Color::Rgb(235, 110, 115);
pub(super) const COLOR_YELLOW: Color = Color::Rgb(235, 198, 110);
pub(super) const COLOR_ORANGE: Color = Color::Rgb(240, 152, 92);
pub(super) const COLOR_PURPLE: Color = Color::Rgb(198, 130, 230);
pub(super) const COLOR_CYAN: Color = Color::Rgb(95, 200, 210);

pub(super) const COLOR_SELECTED: Color = Color::Rgb(36, 48, 68);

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
                .constraints([Constraint::Percentage(34), Constraint::Percentage(66)])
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
        ModalState::Peek {
            definitions,
            index,
            scroll,
        } => render_peek(f, &state.map.items, definitions, *index, scroll),
        ModalState::Description { scroll } => {
            let target = &state.map.target;
            let text = target.description.as_deref().unwrap_or_default();
            render_description(f, &target.title, text, scroll);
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
            format!("AI: {}", state.ai_backend_name),
            Style::default().fg(COLOR_MUTED),
        )
    };

    let total = state.map.items.len();
    let progress = format!("{}/{total} reviewed", state.reviewed.len());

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
            truncate_str(&state.map.target.title, 70),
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
            format!("  │  {progress}  │  "),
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
        format!(" {focus_dot}{} ", &state.group_mode.label()[2..])
    };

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

    let list_items = map_rows(state, inner.width as usize);

    let list = List::new(list_items)
        .highlight_symbol("▸ ")
        .highlight_style(
            Style::default()
                .bg(COLOR_SELECTED)
                .add_modifier(Modifier::BOLD),
        );

    // Uses persisted `state.map_list_state` so scroll position is preserved across frames!
    f.render_stateful_widget(list, inner, &mut state.map_list_state);
}

fn map_rows(state: &AppState, width: usize) -> Vec<ListItem<'static>> {
    // The highlight symbol takes two columns
    let width = width.saturating_sub(2);
    let muted = Style::default().fg(COLOR_MUTED);
    let mut previous_owner = String::new();
    let mut out = Vec::with_capacity(state.rows.len());

    for row in &state.rows {
        let (mut left, right, right_style): (Vec<Span>, String, Style) = match row {
            MapRow::GroupHeader {
                title,
                steps,
                reviewed_count,
                collapsed,
                kind,
                ..
            } => {
                previous_owner.clear();
                let done = *reviewed_count == steps.len();
                let color = if done || *kind == StoryKind::Mechanical {
                    COLOR_MUTED
                } else {
                    COLOR_CYAN
                };
                let arrow = if *collapsed { "▶" } else { "▼" };
                let count = if done {
                    "✓".to_string()
                } else {
                    format!("{reviewed_count}/{}", steps.len())
                };
                let style = Style::default().fg(color).add_modifier(Modifier::BOLD);
                let left = vec![Span::styled(format!("{arrow} {title}"), style)];
                (left, count, muted)
            }
            MapRow::Item { id, prefix } => {
                let item = &state.map.items[*id];
                let reviewed = state.reviewed.contains(id);
                let mut left = vec![
                    Span::raw(if reviewed { "" } else { "  " }),
                    Span::styled(
                        if reviewed { "✓ " } else { "" },
                        Style::default().fg(COLOR_GREEN),
                    ),
                    Span::styled(prefix.clone(), Style::default().fg(COLOR_BORDER_DIM)),
                    Span::styled(
                        format!("{} ", item.change_kind.badge()),
                        Style::default()
                            .fg(change_color(item.change_kind))
                            .add_modifier(Modifier::BOLD),
                    ),
                ];
                let risky = state.ai.as_ref().and_then(|ai| ai.risk_flags.get(id));
                let mark = item.hazards.first().map(|h| hazard_color(h.kind));
                let mark = mark.or(risky.map(|r| match r.severity {
                    RiskSeverity::High => COLOR_RED,
                    RiskSeverity::Medium => COLOR_YELLOW,
                    RiskSeverity::Low => COLOR_MUTED,
                }));
                if let Some(color) = mark {
                    left.push(Span::styled("▲ ", Style::default().fg(color)));
                }

                // The type name is only worth its width when it differs from the row above
                let label = item.label();
                let name_style = if reviewed {
                    muted
                } else {
                    Style::default().fg(Color::White)
                };
                let test = item.category == ImpactCategory::Tests;
                match label.split_once("::") {
                    Some((owner, name)) if item.kind == SymbolKind::Method => {
                        let shown = if owner == previous_owner { "" } else { owner };
                        left.push(Span::styled(format!("{shown}::"), muted));
                        left.push(Span::styled(name.to_string(), name_style));
                        previous_owner = owner.to_string();
                    }
                    _ => {
                        let tag = if test { "✓test " } else { "" };
                        left.push(Span::styled(tag, Style::default().fg(COLOR_GREEN)));
                        left.push(Span::styled(label, name_style));
                        previous_owner.clear();
                    }
                }

                let mut right = String::new();
                if item.breaks_callers() && !item.unchanged_callers.is_empty() {
                    right.push_str(&format!("⚠{} ", item.unchanged_callers.len()));
                }
                if item.additions > 0 {
                    right.push_str(&format!("+{}", item.additions));
                }
                if item.deletions > 0 {
                    right.push_str(&format!("-{}", item.deletions));
                }
                (left, right, muted)
            }
        };

        let room = width.saturating_sub(right.chars().count() + 1);
        fit(&mut left, room);
        let used: usize = left.iter().map(Span::width).sum();
        left.push(Span::raw(" ".repeat(room.saturating_sub(used) + 1)));
        left.push(Span::styled(right, right_style));
        out.push(ListItem::new(Line::from(left)));
    }
    out
}

/// Shortens the last span that overflows, ending it with `…`.
fn fit(spans: &mut Vec<Span<'static>>, room: usize) {
    let mut used = 0;
    for i in 0..spans.len() {
        let w = spans[i].width();
        if used + w > room {
            let kept = truncate_str(&spans[i].content, room.saturating_sub(used));
            spans[i].content = kept.into();
            spans.truncate(i + 1);
            return;
        }
        used += w;
    }
}

fn render_code_pane(f: &mut Frame, state: &mut AppState, area: Rect) {
    if matches!(state.code_view, Some(CodeViewTarget::Story)) {
        return render_story_pane(f, state, area);
    }
    let state = &*state;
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
        let text = if state.rows.is_empty() && !state.search_query.is_empty() {
            format!("Nothing matches /{}. Esc clears the search.", state.search_query)
        } else if state.rows.is_empty() {
            "Nothing to show with the current filters.".to_string()
        } else {
            "Select an item on the left to inspect its diff.".to_string()
        };
        let empty = Paragraph::new(text)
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
        CodeViewTarget::Story => {}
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
            "Tip: You can keep reviewing in [1]Flow or [2]Impact while this runs.",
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
            "Use [1]Flow for stories in call order, without AI.",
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
                lines.extend(render_markdown(&entry.answer, "  "));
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
        "[↑/↓ PgUp/Dn] scroll  [F2] full  [F3] interactive  [Esc] nav"
    } else if state.focus == FocusPane::AiDrawer {
        "[j/k Ctrl+u/d] scroll  [z] full  [A] interactive  [i] ask"
    } else {
        "[Tab] focus  [Z] full  [A] interactive  [?] close"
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
            match state.focus {
                FocusPane::Map => {
                    " j/k move  Enter read code  {} story  c fold all  R done+next  / search  g links  z zoom  F1 all keys  q quit"
                }
                FocusPane::Code => {
                    " j/k line  J/K step  Enter definition/fold  e full context  [ back  R done+next  o editor  z zoom  Tab outline  F1 all keys"
                }
                FocusPane::AiDrawer => {
                    " i type  j/k scroll  Z fullscreen  A open in terminal  Esc close  F1 all keys"
                }
            },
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
        .title(" Uses and users (1-9 / Enter: jump, Esc: close) ")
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
            let changed = |tag: &'static str, color: Color, id: usize| {
                let it = &map.items[id];
                vec![
                    num_span.clone(),
                    Span::styled(tag, Style::default().fg(color)),
                    Span::styled(it.label(), Style::default().fg(Color::White)),
                    Span::styled(
                        format!("  {}:{}", it.file_path, it.start_line()),
                        Style::default().fg(COLOR_MUTED),
                    ),
                ]
            };
            ListItem::new(Line::from(match choice {
                LinkChoice::ChangedCaller(id) => changed("← used by    ", COLOR_CYAN, *id),
                LinkChoice::ChangedCallee(id) => changed("→ uses       ", COLOR_ACCENT, *id),
                LinkChoice::CoveringTest(id) => changed("✓ tested by  ", COLOR_GREEN, *id),
                LinkChoice::ExternalCaller(ext) => vec![
                    num_span.clone(),
                    Span::styled("· unchanged  ", Style::default().fg(COLOR_YELLOW)),
                    Span::styled(
                        format!("{}:{}  ", ext.file_path, ext.line),
                        Style::default().fg(Color::White),
                    ),
                    Span::styled(
                        truncate_str(&ext.snippet, 55),
                        Style::default().fg(COLOR_MUTED),
                    ),
                ],
            }))
        })
        .collect();

    let list = List::new(items)
        .block(block)
        .highlight_symbol("▸ ")
        .highlight_style(
            Style::default()
                .bg(COLOR_SELECTED)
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

fn help_heading(text: &'static str) -> Line<'static> {
    let style = Style::default().fg(COLOR_CYAN).add_modifier(Modifier::BOLD);
    Line::from(Span::styled(text, style))
}

fn render_help_modal(f: &mut Frame, scroll: &mut usize) {
    let area = centered_rect(72, 86, f.area());
    f.render_widget(Clear, area);

    let help_lines = vec![
        help_heading("Reading"),
        Line::from("  1                   Flow: stories in call order, entry point first"),
        Line::from("  2 / 3 / 4 / 5       Impact / AI Concepts / Crate / Files"),
        Line::from("  Tab, Enter          Outline → code; Tab returns"),
        Line::from("  j / k, Space, PgUp  Move by line or page"),
        Line::from("  J / K               Next / previous step"),
        Line::from("  { / }               Previous / next story"),
        Line::from("  Home / End          Top / bottom"),
        Line::from("  i                   Author's PR or commit description"),
        Line::from(""),
        help_heading("On a line of code"),
        Line::from("  Enter               Show definitions of every name on the line,"),
        Line::from("                      changed or not (Tab cycles, Enter goes there)"),
        Line::from("  Enter on a heading  Fold / unfold that step"),
        Line::from("  g                   Callers, callees, tests and unchanged uses"),
        Line::from("  [ or Backspace / ]  Back / forward after a jump"),
        Line::from("  o                   Open this line in $EDITOR"),
        Line::from("  e / w / h l         Full context / wrap / pan"),
        Line::from("  z                   Zoom the code pane"),
        Line::from("  underlined ↓ ↑ →    Changed code: below, above, or in another story"),
        Line::from(""),
        help_heading("Reviewing"),
        Line::from("  r / R               Toggle reviewed / mark and go to next"),
        Line::from("  M                   Mark the whole story (on its heading)"),
        Line::from("  c                   Collapse / expand all stories"),
        Line::from("  n / t / u / !       Hide noise / hide tests / unreviewed / hazards only"),
        Line::from("  f                   Only this item and its neighbors"),
        Line::from("  /  (Esc clears)     Search names, paths and changed lines"),
        Line::from(""),
        Line::from(Span::styled(
            "AI & herdr-core",
            Style::default()
                .fg(COLOR_PURPLE)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("  C                   Run / re-run AI concept split & risk flags (cached)"),
        Line::from("  ?                   Toggle quick Markdown AI Q&A drawer"),
        Line::from("  A / F3              Drop into native interactive agy/claude (resumes!)"),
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

pub(super) fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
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

pub(super) fn truncate_str(s: &str, max_chars: usize) -> String {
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
                description: None,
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

        app.group_mode = GroupMode::Impact;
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
                description: None,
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
