//! Everything around the code: which view is open, what it shows, where the keys go.
//!
//! Each kind of state has one fixed place. Tabs and the AI's status are on the second row, what is
//! shown and what is filtered out on the third, the active pane and its keys in the footer.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};

use crate::tui::review;
use crate::tui::state::{
    AiRun, AppState, CodeViewTarget, FocusPane, GroupMode, MapRow, ModalState, ViewOption,
};
use crate::tui::ui::{
    COLOR_ACCENT, COLOR_BORDER_DIM, COLOR_CYAN, COLOR_GREEN, COLOR_MUTED, COLOR_PURPLE, COLOR_RED,
    COLOR_SELECTED, COLOR_YELLOW, fit, truncate_str,
};

pub const HEADER_HEIGHT: u16 = 3;

fn fg(color: Color) -> Style {
    Style::default().fg(color)
}

fn pill(text: &str, color: Color) -> Span<'static> {
    let style = Style::default().fg(Color::Black).bg(color);
    Span::styled(format!(" {text} "), style.add_modifier(Modifier::BOLD))
}

/// A key and what it does, the same everywhere: the key bright, the rest muted.
pub fn hint(key: &str, what: &str) -> [Span<'static>; 2] {
    [
        Span::styled(key.to_string(), fg(COLOR_ACCENT).add_modifier(Modifier::BOLD)),
        Span::styled(format!(" {what}"), fg(COLOR_MUTED)),
    ]
}

fn width_of(spans: &[Span]) -> usize {
    spans.iter().map(Span::width).sum()
}

/// Puts `right` at the edge, or leaves it out when there is no room for both.
fn split_line(
    mut left: Vec<Span<'static>>,
    right: Vec<Span<'static>>,
    width: usize,
) -> Line<'static> {
    let needed = width_of(&right) + 2;
    if width_of(&left) + needed <= width {
        left.push(Span::raw(" ".repeat(width - width_of(&left) - needed + 1)));
        left.extend(right);
    } else {
        fit(&mut left, width);
    }
    Line::from(left)
}

pub fn render_header(f: &mut Frame, state: &AppState, area: Rect) {
    let width = area.width as usize;
    let lines = vec![
        title_line(state, width),
        tabs_line(state, width),
        shown_line(state, width),
    ];
    f.render_widget(Paragraph::new(lines), area);
}

fn title_line(state: &AppState, width: usize) -> Line<'static> {
    let (done, total, what) = if state.key_only {
        let key = state.key_set();
        let done = key.iter().filter(|id| state.reviewed.contains(id)).count();
        (done, key.len(), "key changes")
    } else {
        (state.reviewed.len(), state.map.items.len(), "changes")
    };
    const CELLS: usize = 10;
    // Any progress shows, and only a finished review fills the bar
    let filled = match done {
        0 => 0,
        _ => (done * CELLS / total.max(1)).max(1),
    };
    let progress = vec![
        Span::styled("━".repeat(filled), fg(COLOR_GREEN)),
        Span::styled("━".repeat(CELLS - filled.min(CELLS)), fg(COLOR_BORDER_DIM)),
        Span::styled(format!(" {done} of {total} {what} reviewed"), fg(COLOR_MUTED)),
    ];

    let stats = &state.map.stats;
    let mut rest = vec![
        Span::styled(format!("  +{}", stats.git_additions), fg(COLOR_GREEN)),
        Span::styled(format!(" -{}", stats.git_deletions), fg(COLOR_RED)),
    ];
    if let Some(other) = &state.map.target.other_base {
        rest.push(Span::raw("   "));
        let what = if other.included {
            rest.push(Span::styled(
                format!("includes {}  ", other.branch),
                fg(COLOR_YELLOW),
            ));
            "leave it out".to_string()
        } else {
            format!("compare with {}", other.branch)
        };
        rest.extend(hint("b", &what));
    }
    let room = width.saturating_sub(width_of(&rest) + width_of(&progress) + 3);
    let title = truncate_str(&state.map.target.title, room.max(20));
    let bold = fg(Color::White).add_modifier(Modifier::BOLD);
    let mut left = vec![Span::styled(format!(" {title}"), bold)];
    left.extend(rest);
    split_line(left, progress, width)
}

fn tabs_line(state: &AppState, width: usize) -> Line<'static> {
    let mut left = Vec::new();
    for mode in GroupMode::all() {
        let (key, name) = (mode.key(), mode.name());
        if state.group_mode == mode {
            left.push(pill(&format!("{key} {name}"), COLOR_CYAN));
        } else {
            left.push(Span::raw(" "));
            left.extend(hint(&key.to_string(), name));
            left.push(Span::raw(" "));
        }
    }
    let mut status = ai_status(state);
    if let (AiRun::Idle, Some(ai)) = (&state.ai_run, &state.ai)
        && width_of(&left) + width_of(&status) + 2 > width
    {
        status = vec![Span::styled(format!("✓ {}", ai.backend), fg(COLOR_GREEN))];
    }
    split_line(left, status, width)
}

pub fn elapsed(started: std::time::Instant) -> String {
    let secs = started.elapsed().as_secs();
    format!("{}:{:02}", secs / 60, secs % 60)
}

fn ai_status(state: &AppState) -> Vec<Span<'static>> {
    let name = &state.ai_backend_name;
    if let Some(work) = review::work_text(state) {
        return vec![pill(&work, COLOR_YELLOW)];
    }
    if state.group_mode == GroupMode::Review {
        return match &state.review.found {
            _ if name == "none" => vec![Span::styled("AI off", fg(COLOR_MUTED))],
            Some(found) => {
                let text = format!("✓ {}: {}", found.backend, count(found.open_count(), "issue"));
                vec![Span::styled(text, fg(COLOR_GREEN))]
            }
            None => {
                let mut spans = vec![Span::styled("not reviewed  ", fg(COLOR_MUTED))];
                spans.extend(hint("C", &format!("ask {name}")));
                spans
            }
        };
    }
    match (&state.ai_run, &state.ai) {
        (AiRun::Running(started), _) => {
            vec![pill(&format!("{name} is working {}", elapsed(*started)), COLOR_YELLOW)]
        }
        (AiRun::Failed(_), _) => {
            let mut spans = vec![Span::styled(format!("{name} failed  "), fg(COLOR_RED))];
            spans.extend(hint("C", "retry"));
            spans
        }
        (AiRun::Idle, Some(ai)) => {
            let flags: usize = ai.risk_flags.values().map(Vec::len).sum();
            let text = format!(
                "✓ {}: {}, {}",
                ai.backend,
                count(ai.concepts.len(), "concept"),
                count(flags, "flag")
            );
            vec![Span::styled(text, fg(COLOR_GREEN))]
        }
        (AiRun::Idle, None) if name == "none" => vec![Span::styled("AI off", fg(COLOR_MUTED))],
        (AiRun::Idle, None) => {
            let mut spans = vec![Span::styled("AI not run  ", fg(COLOR_MUTED))];
            spans.extend(hint("C", &format!("ask {name}")));
            spans
        }
    }
}

pub fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// Whether everything or only the key changes are shown, then what is filtered out of that.
fn shown_line(state: &AppState, width: usize) -> Line<'static> {
    let right = hint("v", "all view options").to_vec();
    if state.group_mode == GroupMode::Review {
        let mut left = vec![Span::styled(format!(" {}", review::summary(state)), fg(COLOR_MUTED))];
        fit(&mut left, width.saturating_sub(width_of(&right) + 2));
        return split_line(left, right, width);
    }
    let fits = |left: &Vec<Span>| width_of(left) + width_of(&right) + 2 <= width;
    let left = [shown_spans(state, true), shown_spans(state, false)].into_iter().find(fits);
    let left = left.unwrap_or_else(|| {
        // No room to name them all, so say how many there are rather than cut one off
        let mut spans = scope_spans(state, false);
        let filters = count(state.active_filters().len(), "filter");
        spans.push(Span::raw(" "));
        spans.push(pill(&format!("{filters} on"), COLOR_PURPLE));
        spans
    });
    split_line(left, right, width)
}

/// Without `explain`, keys stand alone to save room.
fn shown_spans(state: &AppState, explain: bool) -> Vec<Span<'static>> {
    let mut left = scope_spans(state, explain);
    for (key, text) in state.active_filters() {
        left.push(Span::raw(if explain { "  " } else { "" }));
        left.push(pill(&text, COLOR_PURPLE));
        left.push(Span::raw(" "));
        left.extend(hint(key, if explain { "off" } else { "" }));
    }
    left
}

fn scope_spans(state: &AppState, explain: bool) -> Vec<Span<'static>> {
    let mut left = vec![Span::styled(" Show ", fg(COLOR_MUTED))];
    let key_count = state.key_set().len();
    let key_label = format!("★ {key_count} key changes");
    let off = |text: &str| Span::styled(format!(" {text} "), fg(COLOR_MUTED));
    if state.key_only {
        let picker = match &state.ai {
            Some(ai) if explain && !ai.key_steps.is_empty() => format!(", picked by {}", ai.backend),
            _ => String::new(),
        };
        left.push(off("Everything"));
        left.push(pill(&format!("{key_label}{picker}"), COLOR_YELLOW));
    } else {
        left.push(pill("Everything", COLOR_CYAN));
        if key_count > 0 {
            left.push(off(&key_label));
        } else if explain && state.ai.is_none() && state.ai_backend_name != "none" {
            left.push(off("★ key changes once the AI has run"));
        }
    }
    if key_count > 0 || state.key_only {
        left.push(Span::raw(" "));
        left.extend(hint("s", if explain { "switch" } else { "" }));
    }
    left
}

pub fn render_footer(f: &mut Frame, state: &AppState, area: Rect) {
    let width = area.width as usize;
    let (place, color, keys) = place_and_keys(state);
    let mut left = vec![pill(&place, color), Span::raw(" ")];

    let mut right = Vec::new();
    if matches!(state.modal, ModalState::None) && !state.is_typing() {
        if let Some(step) = state.esc_step() {
            right.extend(hint("Esc", step.label()));
            right.push(Span::raw("   "));
        }
        right.extend(hint("F1", "all keys"));
        right.push(Span::raw("  "));
        right.extend(hint("q", "quit"));
    }
    let room = width.saturating_sub(width_of(&right) + 2);

    if let Some(toast) = &state.status_toast {
        left.push(Span::styled(toast.clone(), fg(COLOR_YELLOW)));
        fit(&mut left, room);
    } else {
        for (key, what) in keys {
            let next = hint(key, &what);
            if width_of(&left) + width_of(&next) + 2 > room {
                break;
            }
            left.extend(next);
            left.push(Span::raw("  "));
        }
    }
    f.render_widget(Paragraph::new(split_line(left, right, width)), area);
}

pub type Keys = Vec<(&'static str, String)>;

/// The pane or popup that gets the keys, and the ones worth knowing there, best first.
fn place_and_keys(state: &AppState) -> (String, Color, Keys) {
    let keys = |list: &[(&'static str, &str)]| -> Keys {
        list.iter().map(|(k, what)| (*k, what.to_string())).collect()
    };
    let popup = |name: &str, list| (name.to_string(), COLOR_YELLOW, keys(list));
    match &state.modal {
        ModalState::None => {}
        ModalState::Options { .. } => {
            return popup(
                "VIEW OPTIONS",
                &[("j/k", "move"), ("Enter", "switch"), ("Esc", "close")],
            );
        }
        ModalState::Help { .. } => return popup("ALL KEYS", &[("j/k", "scroll"), ("Esc", "close")]),
        ModalState::Description { .. } => {
            return popup("DESCRIPTION", &[("j/k", "scroll"), ("Esc", "close")]);
        }
        ModalState::Links { .. } => {
            return popup(
                "USES",
                &[("j/k", "move"), ("Enter", "go there"), ("Esc", "close")],
            );
        }
        ModalState::Peek { .. } => {
            return popup(
                "DEFINITION",
                &[
                    ("Tab", "next name"),
                    ("Enter", "go there"),
                    ("o", "editor"),
                    ("Esc", "close"),
                ],
            );
        }
        ModalState::Submit { .. } if state.pull.posting => return popup("POSTING", &[]),
        ModalState::Submit { .. } => {
            return popup(
                "REVIEW",
                &[
                    ("P", "post"),
                    ("Tab", "verdict"),
                    ("s", "summary"),
                    ("j/k", "move"),
                    ("Enter", "go there"),
                    ("m", "edit"),
                    ("D", "delete"),
                    ("Esc", "close"),
                ],
            );
        }
        ModalState::HerdrSend { .. } => {
            return popup(
                "SEND",
                &[("↑/↓", "terminal"), ("Enter", "send"), ("Esc", "cancel")],
            );
        }
    }
    if state.search_active {
        let place = format!("SEARCH /{}█", state.search_query);
        let list = [("Enter", "go to the best match"), ("Esc", "cancel")];
        return (place, COLOR_YELLOW, keys(&list));
    }
    let ai = &state.ai_backend_name;
    if state.ai_drawer_open && state.ai_input_active {
        let list = [
            ("Enter", "send"),
            ("↑/↓", "scroll"),
            ("F2", "full screen"),
            ("F3", "open in terminal"),
            ("Esc", "stop typing"),
        ];
        return (format!("ASKING {ai}"), COLOR_YELLOW, keys(&list));
    }
    if state.focus == FocusPane::AiDrawer {
        let list = [
            ("i", "type a question"),
            ("j/k", "scroll"),
            ("z", "full screen"),
            ("A", "open in terminal"),
            ("Tab", "to outline"),
        ];
        return (format!("ANSWERS from {ai}"), COLOR_PURPLE, keys(&list));
    }
    if state.group_mode == GroupMode::Review {
        return review::keys(state);
    }
    if state.concepts_pending() {
        let list: &[(&str, &str)] = match state.ai_run {
            AiRun::Running(_) => &[("1", "keep reading in Flow")],
            AiRun::Failed(_) => &[("Enter", "try again"), ("1", "back to Flow")],
            AiRun::Idle if ai == "none" => &[("1", "back to Flow")],
            AiRun::Idle => &[("Enter", "start"), ("1", "back to Flow")],
        };
        return ("AI CONCEPTS".into(), COLOR_CYAN, keys(list));
    }
    if state.focus == FocusPane::Map {
        let mut list = vec![("j/k", "move")];
        match state.rows.get(state.selected_row) {
            Some(MapRow::GroupHeader {
                collapsed,
                concept_index,
                ..
            }) => {
                list.push(("Enter", if *collapsed { "open" } else { "close" }));
                list.push(("Tab", "to code"));
                list.push(("M", "mark all reviewed"));
                if concept_index.is_some() && state.concept_focus.is_none() {
                    list.push(("f", "only this concept"));
                }
            }
            _ => {
                list.push(("Enter", "read code"));
                list.push(("R", "reviewed, next"));
                list.push(("g", "uses"));
            }
        }
        list.extend([("/", "search"), ("{ }", "story"), ("c", "fold all")]);
        return ("OUTLINE".into(), COLOR_CYAN, keys(&list));
    }
    if matches!(state.code_view, Some(CodeViewTarget::ExternalCaller { .. })) {
        let list = [("j/k", "scroll"), ("[", "back"), ("o", "editor")];
        return ("UNCHANGED CODE".into(), COLOR_ACCENT, keys(&list));
    }
    if matches!(state.code_view, Some(CodeViewTarget::ConceptOverview(_))) {
        let list = [("j/k", "scroll"), ("Tab", "to outline"), ("}", "first story")];
        return ("OVERVIEW".into(), COLOR_ACCENT, keys(&list));
    }
    if let Some((first, last)) = state.selection() {
        let place = format!("SELECTED {}", count(last - first + 1, "row"));
        let list = [("j/k", "more or less"), ("m", "comment"), ("E", "suggest other code")];
        return (place, COLOR_YELLOW, keys(&list));
    }
    let mut list = vec![("j/k", "line"), ("J/K", "step")];
    if let Some(what) = state.enter_action() {
        list.push(("Enter", what));
    }
    list.push(("R", "reviewed, next"));
    if state.map.target.pull.is_some() {
        list.push(("m", "comment"));
        list.push(("S", "post review"));
    }
    if ai != "none" {
        list.push(("?", "ask"));
    }
    if !state.zoom_code {
        list.extend([("Tab", "to outline"), ("z", "full width")]);
    }
    list.extend([("g", "uses"), ("o", "editor")]);
    ("CODE".into(), COLOR_ACCENT, keys(&list))
}

/// The Concepts tab before the AI has answered.
pub fn render_concepts_card(f: &mut Frame, state: &AppState, area: Rect) {
    let name = &state.ai_backend_name;
    let heading = |text: String, color| Line::from(Span::styled(text, fg(color).bold()));
    let text = |text: &str| Line::from(Span::styled(text.to_string(), fg(Color::White)));
    let muted = |text: &str| Line::from(Span::styled(text.to_string(), fg(COLOR_MUTED)));
    let keys = |list: &[(&str, &str)]| {
        let spans = list.iter().flat_map(|(key, what)| {
            let [key, what] = hint(key, what);
            [key, what, Span::raw("    ")]
        });
        Line::from(spans.collect::<Vec<_>>())
    };
    let blank = Line::default;

    let mut lines = Vec::new();
    match &state.ai_run {
        AiRun::Running(started) => {
            lines.push(heading(
                format!("{name} is reading the change… {}", elapsed(*started)),
                COLOR_YELLOW,
            ));
            lines.push(blank());
            lines.push(text("Usually takes about a minute, longer on large changes."));
            lines.push(text("You can keep reading meanwhile. The concepts will show up here."));
            lines.push(blank());
            lines.push(keys(&[("1", "keep reading in Flow")]));
        }
        AiRun::Idle if name == "none" => {
            lines.push(heading("The AI is off".into(), COLOR_MUTED));
            lines.push(blank());
            lines.push(text(
                "This tab needs the claude or agy command, and no --ai none. \
                 Flow shows the same code in call order without it.",
            ));
            lines.push(blank());
            lines.push(keys(&[("1", "back to Flow")]));
        }
        run => {
            if let AiRun::Failed(error) = run {
                lines.push(heading(format!("{name} failed"), COLOR_RED));
                lines.push(text(error));
            } else {
                lines.push(heading(format!("{name} hasn't looked at this change yet"), COLOR_CYAN));
            }
            lines.push(blank());
            lines.push(text(&format!("If you start it, {name} reads the diff and")));
            lines.push(text("  • groups the stories into a few named concepts, in this tab"));
            lines.push(text("  • picks the key changes (★) and says at the line why they matter"));
            lines.push(text("  • marks possible defects (▲) at the line they're about"));
            lines.push(blank());
            let start = if matches!(run, AiRun::Failed(_)) {
                "try again"
            } else {
                "start, takes about a minute"
            };
            lines.push(keys(&[("Enter", start), ("1", "back to Flow")]));
            lines.push(blank());
            lines.push(muted("The answer is kept until the code changes."));
        }
    }

    card(f, " AI Concepts: the change grouped by idea ", lines, area);
}

/// A tab with nothing to show yet, saying what it's for and how to start it.
pub fn card(f: &mut Frame, title: &'static str, lines: Vec<Line<'static>>, area: Rect) {
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(fg(COLOR_ACCENT));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let width = inner.width.saturating_sub(4).min(78);
    let [_, card, _] = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(width),
        Constraint::Fill(1),
    ])
    .areas(inner);
    let top = (inner.height / 5).min(6);
    let [_, card] = Layout::vertical([Constraint::Length(top), Constraint::Min(0)]).areas(card);
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), card);
}

/// Every state the view can be in, which one it is in, and the key that changes it.
pub fn render_options(f: &mut Frame, state: &AppState, selected: usize) {
    let mut lines = Vec::new();
    let mut selected_line = 0;
    let mut section = "";
    for (i, option) in ViewOption::ALL.into_iter().enumerate() {
        if option.section() != section {
            section = option.section();
            if i > 0 {
                lines.push(Line::default());
            }
            let style = fg(COLOR_CYAN).add_modifier(Modifier::BOLD);
            lines.push(Line::from(Span::styled(format!("  {section}"), style)));
        }
        let on = option.is_on(state);
        let mark = match (option.is_choice(), on) {
            _ if option == ViewOption::AskAi => "   ",
            (true, true) => "(•)",
            (true, false) => "( )",
            (false, true) => "[x]",
            (false, false) => "[ ]",
        };
        let name_style = if on {
            fg(Color::White).add_modifier(Modifier::BOLD)
        } else {
            fg(Color::White)
        };
        let mut line = Line::from(vec![
            Span::raw(if i == selected { "▸ " } else { "  " }),
            Span::styled(format!("{mark} "), fg(if on { COLOR_GREEN } else { COLOR_MUTED })),
            Span::styled(format!("{}  ", option.key()), fg(COLOR_ACCENT).bold()),
            Span::styled(format!("{:<19}", option.name(state)), name_style),
            Span::styled(option.detail(state), fg(COLOR_MUTED)),
        ]);
        if i == selected {
            selected_line = lines.len();
            line = line.style(Style::default().bg(COLOR_SELECTED));
        }
        lines.push(line);
    }

    let full = f.area();
    let width = full.width.saturating_sub(4).min(84);
    let height = full.height.saturating_sub(4).min(lines.len() as u16 + 2);
    let area = Rect {
        x: (full.width - width) / 2,
        y: (full.height - height) / 2,
        width,
        height,
    };
    f.render_widget(Clear, area);
    let block = Block::default()
        .title(" View options ")
        .title_bottom(Line::from(" the keys on the left also work without this panel ").centered())
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(fg(COLOR_ACCENT));
    let scroll = (selected_line + 2).saturating_sub(block.inner(area).height as usize);
    f.render_widget(Paragraph::new(lines).scroll((scroll as u16, 0)).block(block), area);
}
