//! Draws the story document, the definition popup and the author's description.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};

use crate::define::{Definition, DefinitionBody};
use crate::graph::is_type_kind;
use crate::model::{
    ChangeKind, DiffLine, DiffLineKind, HazardKind, ItemId, ReviewItem, RiskSeverity, SymbolKind,
};
use crate::tui::doc::{DocLine, DocRow, NoteKind, diff_of};
use crate::tui::highlight::{highlight_diff_line, highlight_plain_code_line};
use crate::tui::markdown::render_markdown;
use crate::tui::state::{AppState, FocusPane};
use crate::tui::ui::{
    COLOR_ACCENT, COLOR_BORDER_DIM, COLOR_CYAN, COLOR_GREEN, COLOR_MUTED, COLOR_ORANGE,
    COLOR_PURPLE, COLOR_RED, COLOR_SELECTED, COLOR_YELLOW, centered_rect, truncate_str,
};

const COLOR_HEADER: Color = Color::Rgb(34, 39, 50);
const COLOR_RANGE: Color = Color::Rgb(48, 44, 66);
/// Deeper calls stop indenting so the code keeps its width.
const MAX_INDENT: usize = 5;

pub fn change_color(kind: ChangeKind) -> Color {
    match kind {
        ChangeKind::Added => COLOR_GREEN,
        ChangeKind::Deleted => COLOR_RED,
        ChangeKind::SignatureChanged => COLOR_YELLOW,
        ChangeKind::Modified => COLOR_ACCENT,
        ChangeKind::Moved => COLOR_PURPLE,
        ChangeKind::FormattingOnly | ChangeKind::CommentsOnly => COLOR_MUTED,
    }
}

pub fn severity_color(severity: RiskSeverity) -> Color {
    match severity {
        RiskSeverity::High => COLOR_RED,
        RiskSeverity::Medium => COLOR_ORANGE,
        RiskSeverity::Low => COLOR_MUTED,
    }
}

pub fn hazard_color(kind: HazardKind) -> Color {
    match kind {
        HazardKind::Unsafe | HazardKind::PanicPath => COLOR_RED,
        HazardKind::ErrorSwallowed | HazardKind::Concurrency | HazardKind::PersistenceIo => {
            COLOR_ORANGE
        }
        HazardKind::LintAllow | HazardKind::DependencyChange => COLOR_YELLOW,
    }
}

pub fn render_story_pane(f: &mut Frame, state: &mut AppState, area: Rect) {
    let focused = state.focus == FocusPane::Code;
    // The frame names the step being read, so its heading can scroll away
    let step = state.doc.rows.get(state.cursor).and_then(|r| r.step);
    let title = step.map_or_else(String::new, |id| {
        let item = &state.map.items[id];
        let line = state.cursor_file_line().unwrap_or(item.start_line());
        format!(" {} · {}:{line} ", item.label(), item.file_path)
    });
    let percent = (state.cursor + 1) * 100 / state.doc.rows.len().max(1);
    let mode = match (state.expand_full_symbol, state.wrap_code) {
        (true, true) => "whole functions · wrapped · ",
        (true, false) => "whole functions · ",
        (false, true) => "wrapped · ",
        (false, false) => "",
    };
    let block = Block::default()
        .title(title)
        .title_bottom(Line::from(format!(" {mode}{percent}% ")).right_aligned())
        .borders(Borders::ALL)
        .border_type(if focused {
            BorderType::Double
        } else {
            BorderType::Plain
        })
        .border_style(Style::default().fg(if focused {
            COLOR_ACCENT
        } else {
            COLOR_BORDER_DIM
        }));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let (width, height) = (inner.width as usize, inner.height as usize);
    state.code_height = height;
    let mut lines = visible_lines(state, width, height, focused);
    // Wrapped lines above the cursor can push it off screen
    while focused && lines.len() == height && state.cursor > state.code_scroll {
        let shown = lines.iter().any(|(row, _)| *row == state.cursor);
        if shown {
            break;
        }
        state.code_scroll += 1;
        lines = visible_lines(state, width, height, focused);
    }
    let lines: Vec<Line> = lines.into_iter().map(|(_, line)| line).collect();
    f.render_widget(Paragraph::new(lines), inner);
}

fn visible_lines(
    state: &AppState,
    width: usize,
    height: usize,
    focused: bool,
) -> Vec<(usize, Line<'static>)> {
    let selection = state.selection();
    let mut out = Vec::with_capacity(height);
    for (i, row) in state.doc.rows.iter().enumerate().skip(state.code_scroll) {
        if out.len() >= height {
            break;
        }
        let mut line = render_row(state, i, row);
        let on_cursor = focused && i == state.cursor;
        let fill = if on_cursor {
            Some(COLOR_SELECTED)
        } else if selection.is_some_and(|(first, last)| (first..=last).contains(&i)) {
            Some(COLOR_RANGE)
        } else {
            matches!(row.line, DocLine::Header).then_some(COLOR_HEADER)
        };
        if let Some(bg) = fill {
            for span in &mut line.spans {
                span.style = span.style.bg(bg);
            }
            let used = line.width();
            let pad = " ".repeat(width.saturating_sub(used));
            line.push_span(Span::styled(pad, Style::default().bg(bg)));
        }
        if state.wrap_code && line.width() > width {
            out.extend(wrap(line, width).into_iter().map(|l| (i, l)));
        } else {
            out.push((i, line));
        }
    }
    out.truncate(height);
    out
}

fn render_row(state: &AppState, index: usize, row: &DocRow) -> Line<'static> {
    let muted = Style::default().fg(COLOR_MUTED);
    let mut spans = Vec::new();
    if row.depth > 0 {
        let bars = "│ ".repeat(row.depth.min(MAX_INDENT));
        spans.push(Span::styled(bars, Style::default().fg(COLOR_BORDER_DIM)));
    }
    match &row.line {
        DocLine::Title(text) => {
            let style = Style::default().fg(COLOR_CYAN).add_modifier(Modifier::BOLD);
            spans.push(Span::styled(format!(" {text}"), style));
        }
        DocLine::Subtitle(text) => spans.push(Span::styled(format!(" {text}"), muted)),
        DocLine::Divider(text) => {
            spans.push(Span::styled(format!(" ── {text} "), muted));
            spans.push(Span::styled(
                "─".repeat(40),
                Style::default().fg(COLOR_BORDER_DIM),
            ));
        }
        DocLine::Blank => {}
        DocLine::Header => {
            if let Some(id) = row.step {
                spans.extend(header_spans(state, &state.map.items[id]));
            }
        }
        DocLine::Note(kind, text) => {
            let color = match kind {
                NoteKind::Info => COLOR_MUTED,
                NoteKind::Added => COLOR_GREEN,
                NoteKind::Removed => COLOR_RED,
                NoteKind::Warning => COLOR_YELLOW,
                NoteKind::Risk(severity) => severity_color(*severity),
                NoteKind::Key => COLOR_ACCENT,
            };
            spans.push(Span::styled(
                format!("     {text}"),
                Style::default().fg(color),
            ));
        }
        DocLine::Draft(_, text) => {
            spans.push(Span::styled(format!("     {text}"), Style::default().fg(COLOR_PURPLE)));
        }
        DocLine::Folded(why) => {
            spans.push(Span::styled(format!("     ▸ {why}"), muted));
        }
        &DocLine::Code { item, index: line } => {
            spans.extend(code_spans(state, index, item, line));
        }
    }
    Line::from(spans)
}

fn header_spans(state: &AppState, item: &ReviewItem) -> Vec<Span<'static>> {
    let color = change_color(item.change_kind);
    let muted = Style::default().fg(COLOR_MUTED);
    let bold = Modifier::BOLD;
    let mut spans = vec![
        Span::styled("▌", Style::default().fg(color)),
        Span::styled(
            format!("{} ", item.change_kind.badge()),
            Style::default().fg(color).add_modifier(bold),
        ),
        Span::styled(
            state.step_label(item.id),
            Style::default().fg(Color::White).add_modifier(bold),
        ),
        Span::styled(
            format!("  {}:{}", short_path(&item.file_path), item.start_line()),
            muted,
        ),
    ];
    let (additions, deletions) = state.step_size(item.id);
    if additions > 0 {
        spans.push(Span::styled(
            format!("  +{additions}"),
            Style::default().fg(COLOR_GREEN),
        ));
    }
    if deletions > 0 {
        spans.push(Span::styled(
            format!("  -{deletions}"),
            Style::default().fg(COLOR_RED),
        ));
    }
    if state.step_done(item.id) {
        spans.push(Span::styled("  ✓", Style::default().fg(COLOR_GREEN)));
    }
    spans
}

/// `steel-core/src/behavior/items/bow.rs` -> `items/bow.rs`
fn short_path(path: &str) -> &str {
    let mut cuts = path.rmatch_indices('/').map(|(i, _)| i + 1);
    cuts.next();
    cuts.next().map_or(path, |i| &path[i..])
}

fn code_spans(state: &AppState, row: usize, id: ItemId, index: usize) -> Vec<Span<'static>> {
    let item = &state.map.items[id];
    let diff = diff_of(item, state.expand_full_symbol);
    let line = &diff[index];
    if line.kind == DiffLineKind::Separator {
        let hidden = hidden_lines(diff, index)
            .map_or_else(|| "unchanged".into(), |n| format!("{n} unchanged lines"));
        return vec![Span::styled(
            format!("       ⋯ {hidden}"),
            Style::default().fg(COLOR_BORDER_DIM),
        )];
    }

    let number = line.new_line.or(line.old_line).unwrap_or(0);
    let (sign, sign_color) = match line.kind {
        DiffLineKind::Added => ("+", COLOR_GREEN),
        DiffLineKind::Removed => ("-", COLOR_RED),
        _ => (" ", COLOR_MUTED),
    };
    let mut spans = vec![
        Span::styled(
            format!("{number:>5} "),
            Style::default().fg(COLOR_BORDER_DIM),
        ),
        Span::styled(format!("{sign} "), Style::default().fg(sign_color)),
    ];

    let is_rust = item.file_path.ends_with(".rs");
    let mut code = if item.change_kind == ChangeKind::Added {
        // Everything is new here; tinting every line would only hurt the syntax colors
        highlight_plain_code_line(&line.text, is_rust, false, 0)
    } else {
        highlight_diff_line(line, is_rust, 0)
    };
    let targets = state.links.on(id, line);
    for &to in targets {
        let name = state.map.items[to].name.as_str();
        for span in code.iter_mut().filter(|s| s.content == name) {
            span.style = span.style.add_modifier(Modifier::UNDERLINED);
        }
    }
    let skip = if state.wrap_code {
        0
    } else {
        state.code_h_scroll
    };
    spans.extend(crate::tui::highlight::apply_horizontal_scroll(code, skip));

    let hints = link_hints(state, row, targets);
    if !hints.is_empty() {
        spans.push(Span::styled(
            format!("   {}", hints.join("  ")),
            Style::default().fg(COLOR_CYAN),
        ));
    }
    let hazards = item
        .hazards
        .iter()
        .filter(|_| line.kind == DiffLineKind::Added);
    for h in hazards.filter(|h| h.line.is_some() && h.line == line.new_line) {
        let style = Style::default().fg(hazard_color(h.kind));
        spans.push(Span::styled(format!("   ▲ {}", h.detail), style));
    }
    spans
}

/// Where the changed code this line uses can be read: `↓ new`, `↑ changed`, `→ new in 3`.
fn link_hints(state: &AppState, row: usize, targets: &[ItemId]) -> Vec<String> {
    let step = state.doc.rows[row].step;
    let relevant: Vec<&ReviewItem> = targets
        .iter()
        .map(|&to| &state.map.items[to])
        .filter(|to| !is_type_kind(to.kind) && state.host_of(to.id) != step)
        .filter(|to| change_color(to.change_kind) != COLOR_MUTED)
        .collect();
    let several = relevant.len() > 1;
    let mut hints = Vec::new();
    for to in relevant {
        if matches!(to.kind, SymbolKind::Const | SymbolKind::Static) {
            if let Some(value) = constant_value(to) {
                hints.push(if several {
                    format!("{} = {value}", to.name)
                } else {
                    format!("= {value}")
                });
            }
            continue;
        }
        let what = match to.change_kind {
            ChangeKind::Added => "new",
            ChangeKind::Deleted => "removed",
            ChangeKind::Moved => "moved",
            _ => "changed",
        };
        let name = if several {
            format!("{} ", to.name)
        } else {
            String::new()
        };
        let hint = match state.doc.header_of.get(&to.id) {
            Some(&at) if at > row => format!("↓ {name}{what}"),
            Some(_) => format!("↑ {name}{what}"),
            None => match state.story_of(to.id) {
                Some(story) => format!("→ {name}{what}, story {}", story + 1),
                None => format!("→ {name}{what}"),
            },
        };
        hints.push(hint);
    }
    hints
}

/// The right-hand side of a one-line constant.
fn constant_value(item: &ReviewItem) -> Option<String> {
    let defined =
        item.diff_lines.iter().rev().find(|l| {
            l.kind != DiffLineKind::Removed && l.text.contains(&format!("{}:", item.name))
        })?;
    let value = defined.text.split_once(" = ")?.1.trim().strip_suffix(';')?;
    Some(truncate_str(value, 40))
}

fn hidden_lines(diff: &[DiffLine], separator: usize) -> Option<usize> {
    let before = diff[..separator].iter().rev().find_map(|l| l.new_line)?;
    let after = diff[separator..].iter().find_map(|l| l.new_line)?;
    after.checked_sub(before + 1).filter(|n| *n > 0)
}

/// Hard-wraps at the pane edge, indenting continuations past the line-number gutter.
pub fn wrap(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    const GUTTER: usize = 10;
    let mut rows = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    for span in line.spans {
        let mut piece = String::new();
        for ch in span.content.chars() {
            let w = Span::raw(ch.to_string()).width();
            if used + w > width && width > GUTTER + 1 {
                current.push(Span::styled(std::mem::take(&mut piece), span.style));
                rows.push(Line::from(std::mem::take(&mut current)));
                current.push(Span::raw(" ".repeat(GUTTER)));
                used = GUTTER;
            }
            piece.push(ch);
            used += w;
        }
        if !piece.is_empty() {
            current.push(Span::styled(piece, span.style));
        }
    }
    rows.push(Line::from(current));
    rows
}

pub fn render_peek(
    f: &mut Frame,
    items: &[ReviewItem],
    definitions: &[Definition],
    index: usize,
    scroll: &mut usize,
) {
    let area = centered_rect(82, 74, f.area());
    f.render_widget(Clear, area);
    let def = &definitions[index];

    let (status, color, lines): (&str, Color, Vec<Line>) = match &def.body {
        DefinitionBody::Changed(id) => {
            let item = &items[*id];
            let is_rust = item.file_path.ends_with(".rs");
            let lines = item.full_diff_lines.iter().map(|l| {
                let number = l.new_line.or(l.old_line).unwrap_or(0);
                let mut spans = vec![Span::styled(
                    format!("{number:>5}  "),
                    Style::default().fg(COLOR_BORDER_DIM),
                )];
                spans.extend(highlight_diff_line(l, is_rust, 0));
                Line::from(spans)
            });
            (
                "changed here",
                change_color(item.change_kind),
                lines.collect(),
            )
        }
        DefinitionBody::Unchanged(source) => {
            let is_rust = def.file_path.ends_with(".rs");
            let lines = source.iter().map(|(number, text)| {
                let mut spans = vec![Span::styled(
                    format!("{number:>5}  "),
                    Style::default().fg(COLOR_BORDER_DIM),
                )];
                spans.extend(highlight_plain_code_line(text, is_rust, false, 0));
                Line::from(spans)
            });
            ("unchanged", COLOR_MUTED, lines.collect())
        }
    };

    // Every name on the line, so Tab has a visible destination
    let mut tabs = vec![Span::raw(" ")];
    for (i, d) in definitions.iter().enumerate() {
        let style = if i == index {
            Style::default().fg(Color::Black).bg(COLOR_CYAN)
        } else {
            Style::default().fg(COLOR_MUTED)
        };
        tabs.push(Span::styled(
            format!(" {} ", truncate_str(&d.name, 44)),
            style,
        ));
    }
    let enter = match def.body {
        DefinitionBody::Changed(_) => "Enter: go there  ",
        DefinitionBody::Unchanged(_) => "",
    };
    let block = Block::default()
        .title(Line::from(tabs))
        .title_bottom(Line::from(vec![
            Span::styled(format!(" {status} "), Style::default().fg(color)),
            Span::styled(
                format!("{}  ", def.file_path),
                Style::default().fg(Color::White),
            ),
            Span::styled(
                format!("{enter}Tab: next name  o: editor  Esc: close "),
                Style::default().fg(COLOR_MUTED),
            ),
        ]))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(COLOR_CYAN));
    render_scrolled(f, area, block, lines, scroll);
}

pub fn render_description(f: &mut Frame, title: &str, text: &str, scroll: &mut usize) {
    let area = centered_rect(76, 80, f.area());
    f.render_widget(Clear, area);
    let width = area.width.saturating_sub(4) as usize;
    let lines = render_markdown(text, " ")
        .into_iter()
        .flat_map(|l| wrap(l, width))
        .collect();
    let block = Block::default()
        .title(format!(" {title} "))
        .title_bottom(" j/k: scroll  Esc: close ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(COLOR_CYAN));
    render_scrolled(f, area, block, lines, scroll);
}

fn render_scrolled(f: &mut Frame, area: Rect, block: Block, lines: Vec<Line>, scroll: &mut usize) {
    let height = block.inner(area).height as usize;
    *scroll = (*scroll).min(lines.len().saturating_sub(height));
    let shown: Vec<Line> = lines.into_iter().skip(*scroll).take(height).collect();
    f.render_widget(Paragraph::new(shown).block(block), area);
}
