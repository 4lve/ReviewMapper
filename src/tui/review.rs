//! The AI Review tab: what the AI found, why it got in, and fixes to look at before using them.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, List, ListItem, ListState, Paragraph};

use crate::ai::AsyncBridge;
use crate::ai::review::{Finding, Fix, Lessons, Review, Scope, Verdict, fix_prompt, pattern_entry};
use crate::fix::{Destination, apply, destination, files_in};
use crate::git::read_file_at_target;
use crate::model::{DiffLine, DiffLineKind, ItemId, RiskFlag, RiskSeverity};
use crate::state_store::{
    diff_fingerprint, load_patterns, patterns_file_path, save_pattern, save_review,
};
use crate::tui::chrome::{Keys, card, count, elapsed, hint};
use crate::tui::highlight::{highlight_diff_line, highlight_plain_code_line};
use crate::tui::markdown::render_markdown;
use crate::tui::state::{AppState, FocusPane, GroupMode};
use crate::tui::story::{severity_color, wrap};
use crate::tui::ui::{
    COLOR_ACCENT, COLOR_BORDER_DIM, COLOR_CYAN, COLOR_GREEN, COLOR_MUTED, COLOR_PURPLE, COLOR_RED,
    COLOR_SELECTED, COLOR_YELLOW,
};
use crate::tui::{ExternalAction, editor_root};

/// What the AI, or cargo, is doing for this tab. One thing at a time.
#[derive(Debug, Clone, Copy)]
pub enum Work {
    Idle,
    Reading(Instant),
    Checking(Instant, usize),
    Fixing(Instant, usize),
    Testing(Instant),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    Fix,
    Issue(usize),
}

pub struct ReviewPanel {
    pub found: Option<Review>,
    pub work: Work,
    /// Why the last review, fix or test run ended without a result.
    pub failed: Option<String>,
    pub selected: usize,
    pub scroll: usize,
    list: ListState,
    /// The code around the selected issue.
    excerpt: Option<(usize, Vec<(usize, String)>)>,
}

impl ReviewPanel {
    pub fn new(found: Option<Review>) -> Self {
        Self {
            found,
            work: Work::Idle,
            failed: None,
            selected: 0,
            scroll: 0,
            list: ListState::default(),
            excerpt: None,
        }
    }

    pub fn rows(&self) -> Vec<Row> {
        let Some(review) = &self.found else {
            return Vec::new();
        };
        let fix = review.fix.iter().map(|_| Row::Fix);
        fix.chain((0..review.findings.len()).map(Row::Issue)).collect()
    }

    pub fn row(&self) -> Option<Row> {
        self.rows().get(self.selected).copied()
    }

    pub fn issue(&self) -> Option<&Finding> {
        match self.row()? {
            Row::Issue(i) => self.found.as_ref()?.findings.get(i),
            Row::Fix => None,
        }
    }

    pub fn is_busy(&self) -> bool {
        !matches!(self.work, Work::Idle)
    }

    pub fn select(&mut self, row: Row) {
        self.selected = self.rows().iter().position(|r| *r == row).unwrap_or(0);
        self.scroll = 0;
    }

    fn step(&mut self, delta: isize) {
        let last = self.rows().len().saturating_sub(1);
        self.selected = self.selected.saturating_add_signed(delta).min(last);
        self.scroll = 0;
    }

    /// Open issues as notes at their line in the other tabs.
    pub fn flags(&self) -> Vec<(ItemId, RiskFlag)> {
        let Some(review) = &self.found else {
            return Vec::new();
        };
        let open = |&(i, _): &(usize, &Finding)| review.is_open(i);
        let flag = |(_, f): (usize, &Finding)| {
            let reason = format!("{} (6 has the details)", f.title);
            Some((f.item?, RiskFlag { line: f.line, severity: f.severity, reason }))
        };
        review.findings.iter().enumerate().filter(open).filter_map(flag).collect()
    }
}

/// The AI's risk flags and the review's issues together.
pub fn all_flags(state: &AppState) -> HashMap<ItemId, Vec<RiskFlag>> {
    let mut flags = state.ai.as_ref().map(|ai| ai.risk_flags.clone()).unwrap_or_default();
    for (id, flag) in state.review.flags() {
        flags.entry(id).or_default().push(flag);
    }
    flags
}

// --- Actions ---

pub fn start_review(app: &mut AppState, bridge: &AsyncBridge) {
    if app.review.is_busy() || app.ai_backend_name == "none" {
        return;
    }
    let dismissed = app.review.found.iter().flat_map(|r| {
        r.dismissed.iter().filter_map(|&i| r.findings.get(i)).map(|f| format!("{} ({})", f.title, f.place()))
    });
    let lessons = Lessons {
        dismissed: dismissed.collect(),
        patterns: load_patterns(&app.map.target.repo_root),
    };
    app.review.failed = None;
    app.review.work = Work::Reading(Instant::now());
    bridge.trigger_review(Arc::clone(&app.map), lessons);
}

pub fn review_done(app: &mut AppState, result: Result<Review, String>) {
    app.review.work = Work::Idle;
    let name = app.ai_backend_name.clone();
    match result {
        Ok(review) => {
            save_review(&app.map, &review);
            let found = match review.open_count() {
                0 => "no issues".to_string(),
                n => count(n, "issue"),
            };
            let elsewhere = app.group_mode != GroupMode::Review;
            let where_to = if elsewhere { ", 6 shows the review" } else { "" };
            app.status_toast = Some(format!("{name} found {found}{where_to}"));
            app.review = ReviewPanel::new(Some(review));
            app.refresh_flags();
        }
        Err(e) => {
            app.status_toast = Some(format!("{name} could not review this: {e}"));
            app.review.failed = Some(e);
        }
    }
}

fn start_fix(app: &mut AppState, bridge: &AsyncBridge) -> Result<(), String> {
    let Some(review) = &app.review.found else {
        return Ok(());
    };
    let broken = review.fix.as_ref().and_then(|f| f.checks.as_ref()).filter(|c| !c.passed);
    let retry = app.review.row() == Some(Row::Fix);
    let (issues, failed) = if retry {
        let fix = review.fix.as_ref().ok_or("There is no fix")?;
        let failed = broken.ok_or("F here repairs a fix whose tests failed (T runs them)")?;
        (fix.issues.clone(), Some(failed))
    } else {
        let handled = |i: &usize| review.is_handled(*i);
        let mut issues: BTreeMap<usize, Scope> = review
            .chosen
            .iter()
            .filter(|(i, _)| review.is_open(**i) && !handled(i))
            .map(|(i, scope)| (*i, *scope))
            .collect();
        if issues.is_empty()
            && let Some(Row::Issue(i)) = app.review.row()
        {
            if handled(&i) {
                return Err(already(review, i));
            }
            if !review.is_open(i) {
                return Err("Not an open issue. d brings back one you dismissed".into());
            }
            issues.insert(i, Scope::Bug);
        }
        // An earlier attempt that doesn't build shouldn't stay broken
        (issues, broken)
    };
    if issues.is_empty() {
        return Err("Choose issues to fix with Space first".into());
    }
    let patterns = load_patterns(&app.map.target.repo_root);
    let prompt = fix_prompt(review, &issues, &patterns, failed);
    let earlier = review.fix.clone();
    let n = issues.len();
    bridge.trigger_fix(Arc::clone(&app.map), prompt, issues, earlier);
    app.review.failed = None;
    app.review.work = Work::Fixing(Instant::now(), n);
    Ok(())
}

pub fn fix_done(app: &mut AppState, result: Result<Fix, String>) {
    app.review.work = Work::Idle;
    match result {
        Ok(fix) => {
            let Some(review) = &mut app.review.found else {
                return;
            };
            review.chosen.retain(|i, _| !fix.issues.contains_key(i));
            review.fix = Some(fix);
            save_review(&app.map, review);
            app.review.select(Row::Fix);
            let elsewhere = app.group_mode != GroupMode::Review;
            let where_to = if elsewhere { ", 6 shows it" } else { "" };
            app.status_toast =
                Some(format!("The fix is ready to read, nothing is applied yet{where_to}"));
        }
        Err(e) => {
            app.status_toast = Some(format!("No fix: {e}"));
            app.review.failed = Some(e);
        }
    }
}

pub fn checks_done(app: &mut AppState, result: Result<crate::ai::review::Checks, String>) {
    app.review.work = Work::Idle;
    match result {
        Ok(checks) => {
            app.status_toast = Some(if checks.passed {
                "The fixed code compiles, and the fix broke no tests".into()
            } else {
                format!("{} failed on the fixed code", checks.command)
            });
            let Some(review) = &mut app.review.found else {
                return;
            };
            if let Some(fix) = &mut review.fix {
                fix.checks = Some(checks);
            }
            save_review(&app.map, review);
            if app.review.row() == Some(Row::Fix) {
                app.review.scroll = 0;
            }
        }
        Err(e) => {
            app.status_toast = Some(format!("Tests didn't run: {e}"));
            app.review.failed = Some(e);
        }
    }
}

fn apply_fix(app: &mut AppState) -> String {
    let Some(review) = &mut app.review.found else {
        return String::new();
    };
    let Some(fix) = &mut review.fix else {
        return String::new();
    };
    if let Some(place) = &fix.applied {
        return format!("Already {place}");
    }
    let titles: Vec<String> = fix
        .issues
        .keys()
        .filter_map(|&i| review.findings.get(i))
        .map(|f| f.title.clone())
        .collect();
    let said = match apply(&app.map.target, fix, &titles) {
        Ok(()) => format!("The fix is {}", fix.applied.as_deref().unwrap_or_default()),
        Err(e) => return format!("{e:#}"),
    };
    review.fixed.extend(fix.issues.keys());
    save_review(&app.map, review);
    said
}

/// Keys that act on this tab. `None` leaves the key to the shortcuts that work everywhere.
pub(super) fn handle_key(
    app: &mut AppState,
    bridge: &AsyncBridge,
    key: KeyEvent,
    confirmed: bool,
) -> Option<Option<ExternalAction>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let in_detail = app.focus == FocusPane::Code;
    let row = app.review.row();
    let mut toast = None;
    match key.code {
        KeyCode::Char('d') if ctrl => app.review.scroll += 12,
        KeyCode::Char('u') if ctrl => app.review.scroll = app.review.scroll.saturating_sub(12),
        KeyCode::PageDown => app.review.scroll += 15,
        KeyCode::PageUp => app.review.scroll = app.review.scroll.saturating_sub(15),
        KeyCode::Char('j') | KeyCode::Down if in_detail => app.review.scroll += 1,
        KeyCode::Char('k') | KeyCode::Up if in_detail => {
            app.review.scroll = app.review.scroll.saturating_sub(1);
        }
        KeyCode::Char('j' | 'J') | KeyCode::Down => app.review.step(1),
        KeyCode::Char('k' | 'K') | KeyCode::Up => app.review.step(-1),
        KeyCode::Home => app.review.step(isize::MIN / 2),
        KeyCode::End | KeyCode::Char('G') => app.review.step(isize::MAX / 2),
        KeyCode::Tab => {
            app.zoom_code = false;
            app.focus = match (app.focus, app.ai_drawer_open) {
                (FocusPane::Map, _) => FocusPane::Code,
                (_, true) => FocusPane::AiDrawer,
                _ => FocusPane::Map,
            };
        }
        KeyCode::Char('w') => app.wrap_code = !app.wrap_code,
        KeyCode::Char('C') => {
            if app.review.is_busy() {
                toast = Some(format!("{} is still at it", app.ai_backend_name));
            } else if app.review.found.is_none() || confirmed {
                start_review(app, bridge);
            } else {
                app.confirm = Some(key.code);
                let unused = app.review.found.as_ref().and_then(|r| r.fix.as_ref());
                let lost = match unused {
                    Some(fix) if fix.applied.is_none() => " and drops the fix you haven't applied",
                    _ => "",
                };
                toast = Some(format!("C again reviews anew. It replaces these issues{lost}."));
            }
        }
        KeyCode::Enter if app.review.found.is_none() => start_review(app, bridge),
        KeyCode::Enter if row == Some(Row::Fix) => app.focus = FocusPane::Code,
        KeyCode::Enter => {
            let place = app.review.issue().map(|f| (f.item, f.line));
            match place {
                Some((Some(id), line)) => {
                    app.group_mode = GroupMode::Flow;
                    app.rebuild_rows();
                    app.jump_to_item(id, false);
                    if let Some(line) = line {
                        app.cursor_to_line(id, line);
                    }
                    app.focus = FocusPane::Code;
                    toast = Some("6 goes back to the review".into());
                }
                Some((None, _)) => {
                    toast = Some("The diff doesn't touch this line. o opens it in your editor".into());
                }
                None => {}
            }
        }
        KeyCode::Char('o') => {
            let f = app.review.issue()?;
            return Some(Some(ExternalAction::OpenEditor {
                path: editor_root(&app.map.target).join(&f.file),
                line: f.line.unwrap_or(1),
            }));
        }
        KeyCode::Char(' ') => toast = choose(app),
        KeyCode::Char('d') => {
            if let (Some(Row::Issue(i)), Some(review)) = (row, &mut app.review.found) {
                if review.findings[i].verdict == Verdict::Wrong {
                    toast = Some("Already ruled out".into());
                } else {
                    if !review.dismissed.remove(&i) {
                        review.dismissed.insert(i);
                        review.chosen.remove(&i);
                        toast = Some("Not an issue. The next review will know. d brings it back".into());
                    }
                    save_review(&app.map, review);
                    app.refresh_flags();
                }
            }
        }
        KeyCode::Char('p') => toast = keep_pattern(app),
        KeyCode::Char('P') => {
            let path = patterns_file_path(&app.map.target.repo_root).filter(|p| p.is_file());
            match path {
                Some(path) => return Some(Some(ExternalAction::OpenEditor { path, line: 1 })),
                None => toast = Some("No patterns kept yet. p keeps the one of an issue".into()),
            }
        }
        KeyCode::Char('F') if app.review.found.is_some() => {
            if app.review.is_busy() {
                toast = Some("One thing at a time, something is still running".into());
            } else {
                toast = start_fix(app, bridge).err();
            }
        }
        KeyCode::Char('a' | 'T' | 'x') => {
            let fix = app.review.found.as_ref().and_then(|r| r.fix.clone());
            match fix {
                None => toast = Some("There is no fix yet. Space chooses issues, F fixes them".into()),
                Some(_) if app.review.is_busy() => {
                    toast = Some("One thing at a time, something is still running".into());
                }
                // Never act on a fix the reviewer isn't looking at
                Some(_) if row != Some(Row::Fix) => {
                    app.review.select(Row::Fix);
                    toast = Some("This is the fix. The same key again acts on it".into());
                }
                Some(_) if key.code == KeyCode::Char('a') => toast = Some(apply_fix(app)),
                Some(fix) if key.code == KeyCode::Char('T') => {
                    app.review.failed = None;
                    app.review.work = Work::Testing(Instant::now());
                    bridge.trigger_checks(Arc::clone(&app.map), diff_fingerprint(&app.map), fix);
                }
                Some(fix) if fix.applied.is_some() => {
                    toast = Some("Already applied, so git is the way to undo it".into());
                }
                Some(_) if !confirmed => {
                    app.confirm = Some(key.code);
                    toast = Some("x again throws this fix away".into());
                }
                Some(_) => {
                    if let Some(review) = &mut app.review.found {
                        review.fix = None;
                        save_review(&app.map, review);
                    }
                    app.review.selected = 0;
                    app.review.scroll = 0;
                }
            }
        }
        KeyCode::Char(
            'r' | 'R' | 'M' | 'g' | 'f' | 'c' | 's' | 'n' | 't' | 'u' | '!' | 'e' | 'h' | 'l' | '/'
            | '{' | '}' | '[' | ']',
        )
        | KeyCode::Backspace
        | KeyCode::Left
        | KeyCode::Right => {
            toast = Some("That key is for the code tabs. Enter opens this issue's code there".into());
        }
        _ => return None,
    }
    if toast.is_some() {
        app.status_toast = toast;
    }
    Some(None)
}

/// Space goes from leaving an issue alone, to fixing it, to also bringing in its pattern.
fn choose(app: &mut AppState) -> Option<String> {
    let Some(Row::Issue(i)) = app.review.row() else {
        return None;
    };
    let review = app.review.found.as_mut()?;
    if !review.is_open(i) {
        return Some("Not an open issue. d brings back one you dismissed".into());
    }
    if review.is_handled(i) {
        return Some(already(review, i));
    }
    let has_pattern = review.findings[i].pattern.is_some();
    let next = match review.chosen.get(&i) {
        None => Some(Scope::Bug),
        Some(Scope::Bug) if has_pattern => Some(Scope::Pattern),
        _ => None,
    };
    let said = match next {
        Some(Scope::Bug) => "Fix the bug",
        Some(Scope::Pattern) => "Fix the bug and bring in the pattern that prevents it",
        None => "Leave it",
    };
    match next {
        Some(scope) => review.chosen.insert(i, scope),
        None => review.chosen.remove(&i),
    };
    let n = review.chosen.len();
    save_review(&app.map, review);
    Some(match n {
        0 => said.to_string(),
        n => format!("{said}. F starts on {n} chosen"),
    })
}

fn already(review: &Review, i: usize) -> String {
    let fixed = review.is_fixed(i);
    if fixed { "Already fixed" } else { "Already in the fix at the top of the list" }.into()
}

fn keep_pattern(app: &AppState) -> Option<String> {
    let finding = app.review.issue()?;
    let Some(entry) = pattern_entry(finding) else {
        return Some("This issue comes without a pattern".into());
    };
    let repo = &app.map.target.repo_root;
    if is_kept(&load_patterns(repo), finding) {
        return Some("Already kept. P opens the file".into());
    }
    Some(match save_pattern(repo, &entry) {
        Ok(()) => "Kept. Later reviews and fixes here go by it, P edits the list".into(),
        Err(e) => format!("{e:#}"),
    })
}

fn is_kept(patterns: &str, finding: &Finding) -> bool {
    let rule = finding.pattern.as_ref().map(|p| format!("## {}\n", p.rule.trim()));
    rule.is_some_and(|rule| patterns.contains(&rule))
}

// --- Drawing ---

fn fg(color: Color) -> Style {
    Style::default().fg(color)
}

/// What runs right now, for the header.
pub fn work_text(state: &AppState) -> Option<String> {
    let ai = &state.ai_backend_name;
    Some(match state.review.work {
        Work::Idle => return None,
        Work::Reading(at) => format!("{ai} is reviewing {}", elapsed(at)),
        Work::Checking(at, n) => format!("{ai} is checking {} {}", count(n, "issue"), elapsed(at)),
        Work::Fixing(at, n) => format!("{ai} is fixing {} {}", count(n, "issue"), elapsed(at)),
        Work::Testing(at) => format!("testing the fix {}", elapsed(at)),
    })
}

/// The tab's own line under the tabs, where the others say what is filtered out.
pub fn summary(state: &AppState) -> String {
    let Some(review) = &state.review.found else {
        return "Defects in this change, why they got in, and how to keep them out".into();
    };
    let mut parts = vec![match review.open_count() {
        0 => "No open issues".to_string(),
        n => count(n, "issue"),
    }];
    let mut add = |n: usize, what: &str| {
        if n > 0 {
            parts.push(format!("{n} {what}"));
        }
    };
    add(review.chosen.len(), "chosen to fix");
    add((0..review.findings.len()).filter(|&i| review.is_fixed(i)).count(), "fixed");
    add(review.dismissed.len(), "dismissed");
    add(review.findings.iter().filter(|f| f.verdict == Verdict::Wrong).count(), "ruled out");
    parts.join(", ")
}

pub fn keys(state: &AppState) -> (String, Color, Keys) {
    let mut keys: Keys = Vec::new();
    let mut add = |key: &'static str, what: &str| keys.push((key, what.to_string()));
    let panel = &state.review;
    let Some(review) = &panel.found else {
        match panel.is_busy() {
            true => add("1", "keep reading in Flow"),
            false if state.ai_backend_name == "none" => add("1", "back to Flow"),
            false => {
                add("Enter", if panel.failed.is_some() { "try again" } else { "start" });
                add("1", "back to Flow");
            }
        }
        return ("AI REVIEW".into(), COLOR_CYAN, keys);
    };
    let in_detail = state.focus == FocusPane::Code;
    add("j/k", if in_detail { "scroll" } else { "move" });
    match panel.row() {
        Some(Row::Fix) => {
            let fix = review.fix.as_ref();
            if fix.is_some_and(|f| f.applied.is_none()) {
                add("a", match destination(&state.map.target) {
                    Destination::WorkingTree => "apply to your files",
                    Destination::Branch => "put on a branch",
                });
            }
            if fix.and_then(|f| f.checks.as_ref()).is_some_and(|c| !c.passed) {
                add("F", "repair");
            }
            add("T", "compile and test");
            if fix.is_some_and(|f| f.applied.is_none()) {
                add("x", "throw away");
            }
            add("Tab", if in_detail { "to list" } else { "to diff" });
        }
        Some(Row::Issue(i)) => {
            if review.is_open(i) {
                add("Space", "choose fix");
                let n = review.chosen.len();
                add("F", &if n == 0 { "fix this".to_string() } else { format!("fix {n} chosen") });
            }
            add("Enter", "code");
            let dismissed = review.dismissed.contains(&i);
            add("d", if dismissed { "bring back" } else { "not an issue" });
            if review.findings[i].pattern.is_some() {
                add("p", "keep pattern");
            }
            add("?", "ask");
            add("Tab", if in_detail { "to list" } else { "to details" });
            add("o", "editor");
        }
        None => add("C", "review again"),
    }
    let (place, color) =
        if in_detail { ("DETAILS", COLOR_ACCENT) } else { ("ISSUES", COLOR_CYAN) };
    (place.into(), color, keys)
}

pub fn render(f: &mut Frame, state: &mut AppState, area: Rect) {
    if state.review.found.is_none() {
        return render_start(f, state, area);
    }
    let detail = if state.zoom_code {
        area
    } else {
        let [list, detail] =
            Layout::horizontal([Constraint::Percentage(36), Constraint::Percentage(64)]).areas(area);
        render_list(f, state, list);
        detail
    };
    render_detail(f, state, detail);
}

fn pane(title: String, focused: bool) -> Block<'static> {
    let dot = if focused { "● " } else { "" };
    let color = if focused { COLOR_ACCENT } else { COLOR_BORDER_DIM };
    Block::default()
        .title(format!(" {dot}{title} "))
        .borders(Borders::ALL)
        .border_type(if focused { BorderType::Double } else { BorderType::Plain })
        .border_style(fg(color))
}

fn render_list(f: &mut Frame, state: &mut AppState, area: Rect) {
    let focused = state.focus == FocusPane::Map;
    let block = pane("Issues, worst first".into(), focused);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let Some(review) = &state.review.found else {
        return;
    };
    let width = (inner.width as usize).saturating_sub(2);
    let mut items = Vec::new();
    for row in state.review.rows() {
        items.push(ListItem::new(match row {
            Row::Fix => fix_row(review, width),
            Row::Issue(i) => issue_row(review, i, width),
        }));
    }
    if items.is_empty() {
        let text = format!("{} found nothing wrong.", review.backend);
        f.render_widget(Paragraph::new(text).style(fg(COLOR_MUTED)), inner);
        return;
    }
    let background = if focused { Style::default().bg(COLOR_SELECTED) } else { Style::default() };
    let list = List::new(items).highlight_symbol("▸ ").highlight_style(background);
    state.review.list.select(Some(state.review.selected));
    f.render_stateful_widget(list, inner, &mut state.review.list);
}

fn fix_row(review: &Review, width: usize) -> Vec<Line<'static>> {
    let Some(fix) = &review.fix else {
        return Vec::new();
    };
    let title = format!("Fix for {}", count(fix.issues.len(), "issue"));
    let state = match (&fix.applied, &fix.checks) {
        (Some(place), _) => format!("✓ {place}"),
        (None, Some(c)) if c.passed => "tested, not applied yet".into(),
        (None, Some(_)) => "doesn't pass yet".into(),
        (None, None) => "not applied, not tested yet".into(),
    };
    let failed = fix.checks.as_ref().is_some_and(|c| !c.passed);
    let color = if failed { COLOR_RED } else { COLOR_GREEN };
    let mut lines = vec![Line::from(vec![
        Span::styled("◆ ", fg(COLOR_PURPLE)),
        Span::styled(title, fg(COLOR_PURPLE).bold()),
    ])];
    let state = Line::from(Span::styled(state, fg(color)));
    lines.extend(indented(state, width, "  "));
    lines.push(Line::default());
    lines
}

fn issue_row(review: &Review, i: usize, width: usize) -> Vec<Line<'static>> {
    let finding = &review.findings[i];
    let open = review.is_open(i);
    let fixed = review.is_fixed(i);
    let in_fix = review.is_handled(i);
    let (mark, mark_color) = match review.chosen.get(&i) {
        _ if fixed => ("✓", COLOR_GREEN),
        _ if in_fix => ("◆", COLOR_PURPLE),
        _ if !open => ("·", COLOR_MUTED),
        Some(_) => ("■", COLOR_YELLOW),
        None => ("▲", severity_color(finding.severity)),
    };
    let title_style = if open && !fixed { fg(Color::White) } else { fg(COLOR_MUTED) };
    let title = Line::from(Span::styled(finding.title.clone(), title_style));
    let mut lines = indented(title, width, "  ");
    if let Some(first) = lines.first_mut() {
        first.spans[0] = Span::styled(format!("{mark} "), fg(mark_color));
    }
    let file = finding.file.rsplit('/').next().unwrap_or_default();
    let line = finding.line.map(|l| format!(":{l}")).unwrap_or_default();
    let mut below = vec![Span::styled(format!("{file}{line}"), fg(COLOR_MUTED))];
    let note = match review.chosen.get(&i) {
        _ if fixed => "fixed",
        _ if in_fix => "in the fix",
        _ if finding.verdict == Verdict::Wrong => "ruled out",
        _ if !open => "dismissed",
        Some(Scope::Bug) => "fix",
        Some(Scope::Pattern) => "fix + pattern",
        None if finding.verdict == Verdict::Likely => "likely",
        None if finding.verdict == Verdict::Unchecked => "unchecked",
        None => "",
    };
    if !note.is_empty() {
        let color = if review.chosen.contains_key(&i) { COLOR_YELLOW } else { COLOR_MUTED };
        below.push(Span::styled(format!("  {note}"), fg(color)));
    }
    lines.extend(indented(Line::from(below), width, "  "));
    lines
}

fn render_detail(f: &mut Frame, state: &mut AppState, area: Rect) {
    let focused = state.focus == FocusPane::Code;
    let row = state.review.row();
    if let Some(Row::Issue(i)) = row
        && state.review.excerpt.as_ref().is_none_or(|(at, _)| *at != i)
    {
        state.review.excerpt = Some((i, excerpt(state, i)));
    }
    let Some(review) = &state.review.found else {
        return;
    };
    let width = area.width.saturating_sub(4) as usize;
    let (title, mut lines) = match row {
        Some(Row::Issue(i)) => (review.findings[i].place(), issue_lines(state, review, i, width)),
        Some(Row::Fix) => ("Fix, in a copy of the code".into(), fix_lines(state, review, width)),
        None => {
            let text = "Nothing that holds up. That covers what the AI thought to look for, so it \
                        doesn't replace your own reading. C reviews again.";
            ("No issues".into(), prose(text, width))
        }
    };
    let mut top = Vec::new();
    if let Some(error) = &state.review.failed {
        top.extend(note(&format!("Last attempt failed: {error}"), COLOR_RED, width));
    }
    if let Some(error) = &review.unchecked {
        let text = format!("These issues weren't checked a second time, so expect mistakes: {error}");
        top.extend(note(&text, COLOR_YELLOW, width));
    }
    if !top.is_empty() {
        top.push(Line::default());
        lines.splice(0..0, top);
    }

    let block = pane(title, focused);
    let inner = block.inner(area);
    let height = inner.height as usize;
    let last = lines.len().saturating_sub(height);
    state.review.scroll = state.review.scroll.min(last);
    let block = if last > 0 {
        let end = (state.review.scroll + height).min(lines.len());
        block.title_bottom(Line::from(format!(" {end}/{} ", lines.len())).right_aligned())
    } else {
        block
    };
    let shown: Vec<Line> = lines
        .into_iter()
        .skip(state.review.scroll)
        .take(height)
        .map(|mut line| {
            line.spans.insert(0, Span::raw(" "));
            line
        })
        .collect();
    f.render_widget(Paragraph::new(shown).block(block), area);
}

/// Lines around an issue in the reviewed version.
fn excerpt(state: &AppState, index: usize) -> Vec<(usize, String)> {
    const AROUND: usize = 5;
    let finding = state.review.found.as_ref().and_then(|r| r.findings.get(index));
    let Some((finding, line)) = finding.and_then(|f| Some((f, f.line?))) else {
        return Vec::new();
    };
    let text = read_file_at_target(&state.map.target, &finding.file).unwrap_or_default();
    let numbered = text.lines().enumerate().map(|(i, l)| (i + 1, l.replace('\t', "    ")));
    numbered.filter(|(n, _)| n.abs_diff(line) <= AROUND).collect()
}

fn issue_lines(state: &AppState, review: &Review, i: usize, width: usize) -> Vec<Line<'static>> {
    let finding = &review.findings[i];
    let bold = fg(Color::White).add_modifier(Modifier::BOLD);
    let mut out = indented(Line::from(Span::styled(finding.title.clone(), bold)), width, "");
    let severity = match finding.severity {
        RiskSeverity::High => "high",
        RiskSeverity::Medium => "medium",
        RiskSeverity::Low => "low",
    };
    let (verdict, color) = match finding.verdict {
        Verdict::Confirmed => ("confirmed on a second look", COLOR_GREEN),
        Verdict::Likely => ("likely, but the code doesn't settle it", COLOR_YELLOW),
        Verdict::Unchecked => ("not checked a second time", COLOR_YELLOW),
        Verdict::Wrong => ("ruled out on a second look", COLOR_MUTED),
    };
    out.push(Line::from(vec![
        Span::styled(format!("▲ {severity}"), fg(severity_color(finding.severity))),
        Span::styled(format!("  {verdict}"), fg(color)),
        Span::styled(
            if finding.item.is_none() { "  in code the diff doesn't touch" } else { "" },
            fg(COLOR_MUTED),
        ),
    ]));

    let code = state.review.excerpt.as_ref().filter(|(at, _)| *at == i);
    if let Some((_, code)) = code.filter(|(_, code)| !code.is_empty()) {
        out.push(Line::default());
        let is_rust = finding.file.ends_with(".rs");
        for (n, text) in code {
            let here = Some(*n) == finding.line;
            let gutter = fg(if here { COLOR_YELLOW } else { COLOR_MUTED });
            let mut spans =
                vec![Span::styled(format!("{n:>5} {} ", if here { "▶" } else { " " }), gutter)];
            spans.extend(highlight_plain_code_line(text, is_rust, here, 0));
            out.extend(code_line(state, Line::from(spans), width));
        }
    }

    let mut section = |title: &str, body: Vec<Line<'static>>| {
        if !body.is_empty() {
            out.push(Line::default());
            out.push(Line::from(Span::styled(title.to_string(), fg(COLOR_CYAN).bold())));
            out.extend(body);
        }
    };
    let ruled_out = finding.verdict == Verdict::Wrong;
    let problem = if ruled_out { "Why it's not an issue" } else { "What goes wrong" };
    section(problem, prose(&finding.problem, width));
    if ruled_out {
        return out;
    }

    let mut cause = prose(&finding.cause, width);
    if let Some(origin) = &finding.origin {
        let text = match (origin.commit.is_empty(), origin.in_change) {
            (true, _) => "This line isn't committed yet".to_string(),
            (_, true) => format!("Line from {} \"{}\", in this change", origin.commit, origin.subject),
            (_, false) => format!("Line from {} \"{}\"", origin.commit, origin.subject),
        };
        cause.extend(note(&text, COLOR_MUTED, width));
    }
    section("Why it got in", cause);

    if let Some(pattern) = &finding.pattern {
        let mut body = prose(&pattern.rule, width);
        let example = pattern.example.trim();
        if !example.is_empty() {
            let is_rust = finding.file.ends_with(".rs");
            body.push(Line::default());
            for text in example.lines().filter(|l| !l.trim_start().starts_with("```")) {
                let mut spans = vec![Span::styled("  │ ", fg(COLOR_BORDER_DIM))];
                let text = text.replace('\t', "    ");
                spans.extend(highlight_plain_code_line(&text, is_rust, false, 0));
                body.extend(code_line(state, Line::from(spans), width));
            }
        }
        section("Pattern that prevents it", body);
    }
    let mut similar = Vec::new();
    for place in &finding.similar {
        let line = place.line.map(|l| format!(":{l}")).unwrap_or_default();
        let at = Line::from(Span::styled(format!("{}{line}", place.file), fg(COLOR_YELLOW)));
        similar.extend(indented(at, width, ""));
        similar.extend(prose(&place.why, width.saturating_sub(2)).into_iter().map(|mut l| {
            l.spans.insert(0, Span::raw("  "));
            l
        }));
    }
    section("Same trap elsewhere", similar);
    section("Suggested fix", prose(&finding.fix, width));
    out
}

fn fix_lines(state: &AppState, review: &Review, width: usize) -> Vec<Line<'static>> {
    let Some(fix) = &review.fix else {
        return Vec::new();
    };
    let heading = |text: &str| Line::from(Span::styled(text.to_string(), fg(COLOR_CYAN).bold()));
    let changed = |sign: char, header: &str| {
        fix.patch.lines().filter(|l| l.starts_with(sign) && !l.starts_with(header)).count()
    };
    let mut out = vec![Line::from(vec![
        Span::styled(count(files_in(&fix.patch).len(), "file"), fg(Color::White).bold()),
        Span::styled(format!("  +{}", changed('+', "+++ ")), fg(COLOR_GREEN)),
        Span::styled(format!(" -{}", changed('-', "--- ")), fg(COLOR_RED)),
    ])];
    let (text, color) = match &fix.applied {
        Some(place) => (format!("✓ This fix is {place}."), COLOR_GREEN),
        None => {
            let what = match destination(&state.map.target) {
                Destination::WorkingTree => "a puts it in your files, uncommitted.",
                Destination::Branch => {
                    "a commits it to a separate branch, since this change isn't checked out."
                }
            };
            (format!("Only in a copy so far. {what}"), COLOR_YELLOW)
        }
    };
    out.extend(note(&text, color, width));
    match &fix.checks {
        None if !matches!(state.review.work, Work::Testing(_)) => {
            let text = "Not compiled or tested. T does that; it runs the reviewed code's build \
                        scripts and tests on your machine.";
            out.extend(note(text, COLOR_MUTED, width));
        }
        None => {}
        Some(c) if c.passed => {
            let but = if c.note.is_empty() { "passes" } else { "found nothing the fix broke" };
            out.extend(note(&format!("✓ It compiles, and {} {but}.", c.command), COLOR_GREEN, width));
        }
        Some(c) => {
            out.extend(note(&format!("✗ {} failed. F has the AI repair it.", c.command), COLOR_RED, width));
        }
    }

    for text in fix.checks.iter().flat_map(|c| c.note.lines()) {
        out.extend(note(text, COLOR_MUTED, width));
    }
    if let Some(checks) = fix.checks.as_ref().filter(|c| !c.passed) {
        out.push(Line::default());
        out.push(heading("What failed"));
        for line in checks.output.lines() {
            out.extend(wrap(Line::from(Span::styled(line.to_string(), fg(COLOR_MUTED))), width));
        }
    }

    out.push(Line::default());
    out.push(heading("Fixes"));
    for (&i, scope) in &fix.issues {
        let Some(finding) = review.findings.get(i) else {
            continue;
        };
        let with = if *scope == Scope::Pattern { ", with its pattern" } else { "" };
        let line = Line::from(vec![
            Span::styled(finding.title.clone(), fg(Color::White)),
            Span::styled(with, fg(COLOR_MUTED)),
        ]);
        out.extend(indented(line, width, "  "));
    }
    out.push(Line::default());
    out.push(heading(&format!("What {} did", review.backend)));
    out.extend(prose(&fix.summary, width));

    out.extend(patch_lines(state, &fix.patch, width));
    out
}

fn patch_lines(state: &AppState, patch: &str, width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut is_rust = false;
    let mut in_hunk = false;
    let (mut old, mut new) = (0, 0);
    for line in patch.lines() {
        if let Some(rest) = line.strip_prefix("diff --git a/") {
            let file = rest.split_once(" b/").map_or(rest, |(file, _)| file);
            is_rust = file.ends_with(".rs");
            in_hunk = false;
            out.push(Line::default());
            out.push(Line::from(Span::styled(file.to_string(), fg(COLOR_CYAN).bold())));
            continue;
        }
        if let Some(rest) = line.strip_prefix("@@ -") {
            let start = |text: &str| -> usize {
                text.split([',', ' ']).next().and_then(|n| n.parse().ok()).unwrap_or(0)
            };
            old = start(rest);
            new = rest.split_once(" +").map_or(0, |(_, after)| start(after));
            if in_hunk {
                out.push(Line::from(Span::styled("      …", fg(COLOR_MUTED))));
            }
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            if line.starts_with("new file") || line.starts_with("deleted file") {
                let what = line.split(" mode").next().unwrap_or(line).to_string();
                out.push(Line::from(Span::styled(what, fg(COLOR_MUTED))));
            } else if line.starts_with("GIT binary patch") {
                out.push(Line::from(Span::styled("binary file", fg(COLOR_MUTED))));
            }
            continue;
        }
        let kind = match line.chars().next() {
            Some('+') => DiffLineKind::Added,
            Some('-') => DiffLineKind::Removed,
            Some(' ') => DiffLineKind::Context,
            // "\ No newline at end of file"
            _ => continue,
        };
        let number = if kind == DiffLineKind::Removed { old } else { new };
        old += usize::from(kind != DiffLineKind::Added);
        new += usize::from(kind != DiffLineKind::Removed);
        let (sign, color) = match kind {
            DiffLineKind::Added => ('+', COLOR_GREEN),
            DiffLineKind::Removed => ('-', COLOR_RED),
            _ => (' ', COLOR_MUTED),
        };
        let mut spans = vec![Span::styled(format!("{number:>5} {sign} "), fg(color))];
        let line = DiffLine {
            kind,
            old_line: None,
            new_line: None,
            text: line[1..].replace('\t', "    "),
            emphasized_spans: Vec::new(),
        };
        spans.extend(highlight_diff_line(&line, is_rust, 0));
        out.extend(code_line(state, Line::from(spans), width));
    }
    out
}

fn code_line(state: &AppState, line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    if state.wrap_code { wrap(line, width) } else { vec![line] }
}

/// AI text, wrapped at words.
fn prose(text: &str, width: usize) -> Vec<Line<'static>> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let lines = render_markdown(text.trim(), "");
    lines.into_iter().flat_map(|l| indented(l, width, "")).collect()
}

fn note(text: &str, color: Color, width: usize) -> Vec<Line<'static>> {
    indented(Line::from(Span::styled(text.to_string(), fg(color))), width, "")
}

/// Wraps at words, starting every row with `indent`.
fn indented(line: Line<'static>, width: usize, indent: &str) -> Vec<Line<'static>> {
    let first = || if indent.is_empty() { Vec::new() } else { vec![Span::raw(indent.to_string())] };
    let mut rows = Vec::new();
    let mut row = first();
    let mut used = indent.len();
    for span in line.spans {
        for word in span.content.split_inclusive(' ') {
            // Paths and test names can be longer than a row
            let mut word = word;
            while Span::raw(word.trim_end()).width() > width.saturating_sub(indent.len()).max(1) {
                let room = width.saturating_sub(indent.len()).max(1);
                let cut = word.char_indices().nth(room).map_or(word.len(), |(at, _)| at);
                if used > indent.len() {
                    rows.push(Line::from(std::mem::replace(&mut row, first())));
                }
                row.push(Span::styled(word[..cut].to_string(), span.style));
                rows.push(Line::from(std::mem::replace(&mut row, first())));
                used = indent.len();
                word = &word[cut..];
            }
            let size = Span::raw(word.trim_end()).width();
            if used + size > width && used > indent.len() {
                rows.push(Line::from(std::mem::replace(&mut row, first())));
                used = indent.len();
            }
            used += Span::raw(word).width();
            row.push(Span::styled(word.to_string(), span.style));
        }
    }
    rows.push(Line::from(row));
    rows
}

/// The tab before there is a review.
fn render_start(f: &mut Frame, state: &AppState, area: Rect) {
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
    let mut lines = Vec::new();
    match state.review.work {
        Work::Reading(at) | Work::Checking(at, _) => {
            let (now, next) = match state.review.work {
                Work::Checking(_, n) => (
                    format!("{name} is checking {} again… {}", count(n, "possible issue"), elapsed(at)),
                    "It tries to rule each one out, then looks into why it got in.",
                ),
                _ => (
                    format!("{name} is reading the change and the code around it… {}", elapsed(at)),
                    "What it finds gets checked a second time before you see it.",
                ),
            };
            lines.push(heading(now, COLOR_YELLOW));
            lines.push(Line::default());
            lines.push(text(next));
            lines.push(text("This takes several minutes on a large change. You can keep reading meanwhile."));
            lines.push(Line::default());
            lines.push(keys(&[("1", "keep reading in Flow")]));
        }
        _ if name == "none" => {
            lines.push(heading("The AI is off".into(), COLOR_MUTED));
            lines.push(Line::default());
            lines.push(text("This tab needs the claude or agy command, and no --ai none."));
            lines.push(Line::default());
            lines.push(keys(&[("1", "back to Flow")]));
        }
        _ => {
            if let Some(error) = &state.review.failed {
                lines.push(heading(format!("{name} failed"), COLOR_RED));
                lines.push(text(error));
            } else {
                lines.push(heading(format!("{name} hasn't reviewed this change yet"), COLOR_CYAN));
            }
            lines.push(Line::default());
            lines.push(text(&format!("If you start it, {name}")));
            lines.push(text("  • looks for defects, reading the code around the change too"));
            lines.push(text("  • checks each one again and drops what doesn't hold up"));
            lines.push(text("  • explains why the bug got in, and a pattern that keeps it out"));
            lines.push(Line::default());
            lines.push(text("Then you choose which issues it fixes. Fixes are made in a copy, and"));
            lines.push(text("nothing changes in your files until you've read the diff and apply it."));
            lines.push(Line::default());
            let start = if state.review.failed.is_some() {
                "try again"
            } else {
                "start, takes a few minutes"
            };
            lines.push(keys(&[("Enter", start), ("1", "back to Flow")]));
            lines.push(Line::default());
            lines.push(muted("The review is kept until the code changes."));
        }
    }
    card(f, " AI Review: defects, causes and fixes ", lines, area);
}
