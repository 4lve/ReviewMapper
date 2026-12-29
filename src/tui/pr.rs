//! Writing comments and suggestions on a pull request, and the panel that sends them.

use std::fs;
use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::Frame;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};

use crate::ai::AsyncBridge;
use crate::git::{pull_files, read_file_at, read_file_at_target};
use crate::model::{DiffLineKind, DiffTarget, PullRef};
use crate::pr::{
    Draft, Drafts, PullFiles, Side, Status, Verdict, catch_up, in_diff, lines_of, suggested,
    with_suggestion,
};
use crate::state_store::{load_drafts, save_drafts, writing_path};
use crate::tui::ExternalAction;
use crate::tui::chrome::{count, hint};
use crate::tui::doc::{DocLine, DocRow, diff_of, ends_at, wrap_words};
use crate::tui::state::{AppState, CodeViewTarget, FocusPane, GroupMode, ModalState};
use crate::tui::ui::{
    COLOR_ACCENT, COLOR_GREEN, COLOR_MUTED, COLOR_ORANGE, COLOR_RED, COLOR_SELECTED, COLOR_YELLOW,
    centered_rect,
};

/// Everything from here on is only there to help while writing.
const CUT: &str = "<!-- review-mapper: this line and everything below it is not part of the text -->";

/// What GitHub said about the PR when the panel was opened.
#[derive(Debug, Clone, Default)]
pub enum Check {
    #[default]
    Unknown,
    Asking,
    Known(Status),
    Failed(String),
}

#[derive(Debug, Default)]
pub struct PullPanel {
    pub drafts: Drafts,
    pub verdict: Verdict,
    pub check: Check,
    pub posting: bool,
    /// Why the last attempt to post failed.
    pub error: Option<String>,
    files: Option<PullFiles>,
}

impl PullPanel {
    /// Restores unsent comments. Also returns what went wrong with that, if anything did.
    pub fn new(target: &DiffTarget) -> (Self, Option<String>) {
        let mut panel = Self::default();
        let Some(pull) = &target.pull else {
            return (panel, None);
        };
        let loaded = load_drafts(&target.repo_root, &pull.url).and_then(|drafts| {
            panel.drafts = drafts;
            catch_up(target, pull, &mut panel.drafts.comments)
        });
        let error = loaded.err().map(|e| format!("Your unsent comments: {e:#}"));
        (panel, error)
    }

    /// Comments on lines that the code on screen has, with their index.
    pub fn visible(&self, target: &DiffTarget) -> Vec<(usize, Draft)> {
        let Some(pull) = &target.pull else {
            return Vec::new();
        };
        let fits = |d: &Draft| d.head == pull.head && (d.side == Side::Right || same_base(target, pull));
        let all = self.drafts.comments.iter().enumerate();
        all.filter(|(_, d)| fits(d)).map(|(i, d)| (i, d.clone())).collect()
    }

    /// Comments whose lines still exist; the others can't be sent.
    fn sendable<'a>(&'a self, pull: &'a PullRef) -> impl Iterator<Item = &'a Draft> {
        self.drafts.comments.iter().filter(|d| d.head == pull.head)
    }

    fn files(&mut self, target: &DiffTarget, pull: &PullRef) -> Result<&PullFiles, String> {
        if self.files.is_none() {
            let files = pull_files(&target.repo_root, pull).map_err(|e| format!("{e:#}"))?;
            self.files = Some(files);
        }
        Ok(self.files.as_ref().expect("just loaded"))
    }
}

/// With `b` the code can be compared with another branch, which numbers old lines differently.
fn same_base(target: &DiffTarget, pull: &PullRef) -> bool {
    target.base_ref.as_ref() == Some(&pull.base)
}

enum What {
    /// A comment, new or the one at this index
    Comment(Draft, Option<usize>),
    /// The code to start from, for the comment it becomes part of
    Suggestion(Draft, Option<usize>, String),
    Summary,
}

/// Something to write in the reviewer's editor.
pub struct Writing(What);

/// The lines the reviewer is on, as an empty comment.
fn spot(app: &mut AppState) -> Result<Draft, String> {
    let target = &app.map.target;
    let Some(pull) = &target.pull else {
        return Err("Comments need a pull request. Open one with its number or URL".into());
    };
    let in_code = matches!(app.code_view, Some(CodeViewTarget::Story)) && !app.concepts_pending();
    if app.group_mode == GroupMode::Review {
        return Err("Comments go on lines of code. Enter opens this issue's code".into());
    }
    if !in_code {
        return Err("Comments go on changed code, which isn't what's open here".into());
    }

    let (first, last) = app.selection().unwrap_or((app.cursor, app.cursor));
    let mut item = None;
    let (mut old, mut new) = (Vec::new(), Vec::new());
    for row in &app.doc.rows[first..=last.min(app.doc.rows.len().saturating_sub(1))] {
        let DocLine::Code { item: id, index } = row.line else {
            continue;
        };
        if item.is_some_and(|other| other != id) {
            return Err("Those lines span several steps. Select within one".into());
        }
        item = Some(id);
        let line = &diff_of(&app.map.items[id], app.expand_full_symbol)[index];
        new.extend(line.new_line);
        old.extend(line.old_line.filter(|_| line.kind == DiffLineKind::Removed));
    }
    let Some(item) = item.map(|id| &app.map.items[id]) else {
        return Err("Put the cursor on a line of code to comment on it".into());
    };
    // Lines that were removed can only be meant when no others are selected
    let (side, lines) = if new.is_empty() { (Side::Left, old) } else { (Side::Right, new) };
    let (Some(&start), Some(&end)) = (lines.iter().min(), lines.iter().max()) else {
        return Err("Put the cursor on a line of code to comment on it".into());
    };
    if side == Side::Left && !same_base(target, pull) {
        return Err("This removed line isn't from the PR's own base. b goes back to that".into());
    }

    let mut draft = Draft {
        path: item.file_path.clone(),
        side,
        start,
        end,
        on_file: false,
        code: String::new(),
        body: String::new(),
        head: pull.head.clone(),
    };
    let files = app.pull.files(target, pull)?;
    let Some(file) = files.get(&draft.path) else {
        return Err(format!("{} isn't changed in the PR itself", draft.path));
    };
    let text = match side {
        Side::Right => read_file_at_target(target, &draft.path),
        Side::Left => {
            let path = file.old_path.as_ref().unwrap_or(&draft.path);
            read_file_at(&target.repo_root, &pull.base, path)
        }
    };
    let code = text.and_then(|t| lines_of(&t, start, end));
    draft.code = code.ok_or_else(|| format!("Can't read {}", draft.path))?;
    draft.on_file = !in_diff(files, &draft);
    Ok(draft)
}

/// The comment the cursor is on.
fn draft_at_cursor(app: &AppState) -> Option<usize> {
    let in_code = matches!(app.code_view, Some(CodeViewTarget::Story));
    match app.doc.rows.get(app.cursor)?.line {
        DocLine::Draft(index, _) if in_code && app.group_mode != GroupMode::Review => Some(index),
        _ => None,
    }
}

fn edit_comment(app: &AppState, index: usize) -> ExternalAction {
    let draft = app.pull.drafts.comments[index].clone();
    ExternalAction::Write(Writing(What::Comment(draft, Some(index))))
}

/// The keys that work on code: write, suggest, delete, select, and open the panel.
pub(super) fn handle_key(
    app: &mut AppState,
    bridge: &AsyncBridge,
    key: char,
    confirmed: bool,
) -> Option<ExternalAction> {
    let result = match key {
        'V' => start_selection(app),
        'S' => return open_panel(app, bridge),
        'D' => match draft_at_cursor(app) {
            Some(index) => {
                delete(app, index, confirmed);
                Ok(None)
            }
            None => Err("Put the cursor on one of your comments (✎) to delete it".into()),
        },
        'm' if app.selection().is_none() && draft_at_cursor(app).is_some() => {
            Ok(draft_at_cursor(app).map(|index| edit_comment(app, index)))
        }
        _ => spot(app).and_then(|draft| {
            let same = app.pull.drafts.comments.iter().position(|d| {
                d.head == draft.head && d.same_lines(&draft)
            });
            let draft = same.map_or(draft, |i| app.pull.drafts.comments[i].clone());
            if key == 'm' {
                return Ok(Some(ExternalAction::Write(Writing(What::Comment(draft, same)))));
            }
            if draft.side == Side::Left {
                return Err("Removed lines can't be changed. Suggest on the lines around".into());
            }
            if draft.on_file {
                let why = "GitHub only takes suggestions within three lines of a change. m comments";
                return Err(why.into());
            }
            let code = suggested(&draft.body).unwrap_or_else(|| draft.code.clone());
            Ok(Some(ExternalAction::Write(Writing(What::Suggestion(draft, same, code)))))
        }),
    };
    result.unwrap_or_else(|why| {
        app.status_toast = Some(why);
        None
    })
}

fn start_selection(app: &mut AppState) -> Result<Option<ExternalAction>, String> {
    if app.select_from.take().is_some() {
        return Ok(None);
    }
    if app.map.target.pull.is_none() {
        return Err("Selecting lines is for comments, which need a pull request".into());
    }
    if app.group_mode == GroupMode::Review
        || app.concepts_pending()
        || !matches!(app.code_view, Some(CodeViewTarget::Story))
    {
        return Err("There is no code to select here".into());
    }
    app.focus = FocusPane::Code;
    app.select_from = Some(app.cursor);
    Ok(None)
}

fn delete(app: &mut AppState, index: usize, confirmed: bool) {
    if !confirmed {
        app.confirm = Some(KeyCode::Char('D'));
        app.status_toast = Some("D again deletes this comment".into());
        return;
    }
    app.pull.drafts.comments.remove(index);
    changed(app, "Comment deleted".into());
}

/// Saves the drafts and shows them in the code.
fn changed(app: &mut AppState, toast: String) {
    app.select_from = None;
    let target = &app.map.target;
    let saved = target.pull.as_ref().map_or(Ok(()), |pull| {
        save_drafts(&target.repo_root, &pull.url, &app.pull.drafts)
    });
    app.status_toast = Some(match saved {
        Ok(()) => toast,
        Err(e) => format!("{toast}, but it's only kept until you quit: {e:#}"),
    });
    app.refresh_code();
}

fn open_panel(app: &mut AppState, bridge: &AsyncBridge) -> Option<ExternalAction> {
    if app.map.target.pull.is_none() {
        app.status_toast = Some("Only a pull request can get a review".into());
        return None;
    }
    app.pull.error = None;
    ask_github(app, bridge);
    app.modal = ModalState::Submit { selected: 0 };
    None
}

fn ask_github(app: &mut AppState, bridge: &AsyncBridge) {
    if let (Some(pull), false) = (&app.map.target.pull, matches!(app.pull.check, Check::Asking)) {
        bridge.trigger_pull_status(pull.clone());
        app.pull.check = Check::Asking;
    }
}

pub(super) fn handle_panel_key(
    app: &mut AppState,
    bridge: &AsyncBridge,
    key: KeyEvent,
    confirmed: bool,
) -> Option<ExternalAction> {
    let ModalState::Submit { selected } = app.modal else {
        return None;
    };
    if app.pull.posting {
        return None;
    }
    let last = app.pull.drafts.comments.len().saturating_sub(1);
    let has_comment = selected < app.pull.drafts.comments.len();
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => app.modal = ModalState::None,
        KeyCode::Char('j') | KeyCode::Down => {
            app.modal = ModalState::Submit { selected: (selected + 1).min(last) };
        }
        KeyCode::Char('k') | KeyCode::Up => {
            app.modal = ModalState::Submit { selected: selected.saturating_sub(1) };
        }
        KeyCode::Tab => {
            let at = Verdict::ALL.iter().position(|v| *v == app.pull.verdict).unwrap_or(0);
            app.pull.verdict = Verdict::ALL[(at + 1) % Verdict::ALL.len()];
        }
        KeyCode::Char('s') => return Some(ExternalAction::Write(Writing(What::Summary))),
        KeyCode::Char('m') if has_comment => return Some(edit_comment(app, selected)),
        KeyCode::Char('D') if has_comment => {
            delete(app, selected, confirmed);
            let last = app.pull.drafts.comments.len().saturating_sub(1);
            app.modal = ModalState::Submit { selected: selected.min(last) };
        }
        KeyCode::Enter if has_comment => show(app, selected),
        KeyCode::Char('P') => {
            if let Err(why) = post(app, bridge, confirmed) {
                app.status_toast = Some(why);
            }
        }
        _ => {}
    }
    None
}

/// Goes to the code a comment is about.
fn show(app: &mut AppState, index: usize) {
    let visible = app.pull.visible(&app.map.target);
    let draft = visible.into_iter().find(|(i, _)| *i == index).map(|(_, d)| d);
    let item = draft.as_ref().and_then(|d| {
        let has = |i: &&crate::model::ReviewItem| i.full_diff_lines.iter().any(|l| ends_at(d, i, l));
        app.map.items.iter().find(has).map(|i| i.id)
    });
    let (Some(draft), Some(item)) = (draft, item) else {
        app.status_toast = Some("Its lines aren't in the code that's open now".into());
        return;
    };
    app.modal = ModalState::None;
    if app.group_mode == GroupMode::Review {
        app.group_mode = GroupMode::Flow;
        app.rebuild_rows();
    }
    app.jump_to_item(item, true);
    app.cursor_to_line(item, draft.end);
    let is_it = |r: &DocRow| matches!(r.line, DocLine::Draft(i, _) if i == index);
    if let Some(row) = app.doc.rows.iter().position(is_it) {
        app.cursor = row;
    }
    app.focus = FocusPane::Code;
}

fn post(app: &mut AppState, bridge: &AsyncBridge, confirmed: bool) -> Result<(), String> {
    let pull = app.map.target.pull.clone().ok_or("Only a pull request can get a review")?;
    let panel = &app.pull;
    let status = match &panel.check {
        Check::Known(status) => status,
        Check::Asking => return Err("Still asking GitHub about the PR, one moment".into()),
        Check::Unknown | Check::Failed(_) => {
            ask_github(app, bridge);
            return Err("Asking GitHub about the PR again, P after that".into());
        }
    };
    let (verdict, summary) = (panel.verdict, panel.drafts.summary.clone());
    if status.has_pending {
        // Finished there in the meantime, maybe
        ask_github(app, bridge);
        return Err("You have an unfinished review on GitHub. Submit or discard it there first".into());
    }
    if status.viewer_did_author && verdict != Verdict::Comment {
        return Err("It's your own PR, GitHub only lets you comment. Tab changes that".into());
    }
    let drafts: Vec<Draft> = panel.sendable(&pull).cloned().collect();
    if drafts.is_empty() && summary.is_empty() && verdict == Verdict::Comment {
        return Err("Nothing to post yet. m on a line of code comments, s writes a summary".into());
    }
    if summary.is_empty() && verdict == Verdict::RequestChanges {
        return Err("GitHub wants a summary with requested changes. s writes one".into());
    }
    if !confirmed {
        let what = match verdict {
            Verdict::Comment => "posts",
            Verdict::Approve => "approves with",
            Verdict::RequestChanges => "requests changes with",
        };
        app.status_toast = Some(format!(
            "P again {what} {} on {}#{} as {}",
            count(drafts.len(), "comment"),
            pull.slug,
            pull.number,
            status.login
        ));
        app.confirm = Some(KeyCode::Char('P'));
        return Ok(());
    }
    app.pull.posting = true;
    app.pull.error = None;
    bridge.trigger_pull_review(pull, summary, verdict, drafts);
    Ok(())
}

pub(super) fn posted(app: &mut AppState, result: Result<String, String>) {
    app.pull.posting = false;
    match result {
        Ok(url) => {
            let head = app.map.target.pull.as_ref().map(|p| p.head.clone()).unwrap_or_default();
            app.pull.drafts.comments.retain(|d| d.head != head);
            app.pull.drafts.summary.clear();
            app.pull.verdict = Verdict::Comment;
            app.modal = ModalState::None;
            changed(app, format!("Posted: {url}"));
        }
        Err(why) => app.pull.error = Some(why),
    }
}

/// Lets the reviewer write in their editor. `open` returns whether the editor ended well.
pub(super) fn write(
    app: &mut AppState,
    Writing(what): Writing,
    open: impl FnOnce(&Path) -> Result<(), String>,
) {
    if let Err(why) = try_write(app, what, open) {
        app.status_toast = Some(why);
    }
}

fn try_write(
    app: &mut AppState,
    what: What,
    open: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let (name, start) = match &what {
        What::Comment(draft, _) => {
            let place = draft.place();
            let note = if draft.on_file {
                "GitHub's diff doesn't show these lines, so this goes on the file and names them.\n"
            } else {
                ""
            };
            let code = &draft.code;
            let text = format!("{}\n\n{CUT}\n{place}\n{note}\n{code}\n", draft.body);
            ("COMMENT.md".to_string(), text)
        }
        What::Suggestion(draft, _, code) => {
            // The file's own extension, for its colors and indentation
            let ext = Path::new(&draft.path).extension().and_then(|e| e.to_str()).unwrap_or("txt");
            (format!("SUGGESTION.{ext}"), format!("{code}\n"))
        }
        What::Summary => {
            let comments = count(app.pull.drafts.comments.len(), "comment");
            let text = format!("{}\n\n{CUT}\nThe review's summary, above its {comments}\n", app.pull.drafts.summary);
            ("SUMMARY.md".to_string(), text)
        }
    };
    let path = writing_path(&app.map.target.repo_root, &name).map_err(|e| format!("{e:#}"))?;
    fs::write(&path, &start).map_err(|e| format!("Can't write {}: {e}", path.display()))?;
    let text = open(&path).and_then(|()| {
        fs::read_to_string(&path).map_err(|e| format!("Can't read {}: {e}", path.display()))
    });
    let text = text?.replace("\r\n", "\n");
    let _ = fs::remove_file(&path);
    let words = text.split(CUT).next().unwrap_or_default().trim().to_string();

    let (mut draft, index, body) = match what {
        What::Summary => {
            app.pull.drafts.summary = words;
            changed(app, "Summary saved".into());
            return Ok(());
        }
        What::Comment(draft, index) => (draft, index, words),
        What::Suggestion(draft, index, code) => {
            let new = text.strip_suffix('\n').unwrap_or(&text);
            if new == code {
                return Err("You didn't change the code, so there is no suggestion".into());
            }
            let body = with_suggestion(&draft.body, new);
            (draft, index, body)
        }
    };
    let comments = &mut app.pull.drafts.comments;
    let toast = match (index, body.is_empty()) {
        (None, true) => return Err("Left empty, so there is no comment".into()),
        (Some(i), true) => {
            comments.remove(i);
            "Left empty, so the comment is deleted"
        }
        (at, false) => {
            draft.body = body;
            match at {
                Some(i) => comments[i] = draft,
                None => comments.push(draft),
            }
            "Kept here until you post it. S shows the review"
        }
    };
    changed(app, toast.into());
    Ok(())
}

pub fn render_panel(f: &mut Frame, state: &AppState, selected: usize) {
    let Some(pull) = &state.map.target.pull else {
        return;
    };
    let area = centered_rect(80, 80, f.area());
    f.render_widget(Clear, area);
    let width = area.width.saturating_sub(4) as usize;
    let fg = |color: Color| Style::default().fg(color);
    let say = |text: String, color: Color| -> Vec<Line> {
        // Only what doesn't fit is laid out anew, so code keeps its indentation
        let fits = text.chars().count() < width;
        let rows = if fits { vec![text] } else { wrap_words(&text, width.saturating_sub(1)) };
        rows.into_iter().map(|row| Line::from(Span::styled(format!(" {row}"), fg(color)))).collect()
    };
    let panel = &state.pull;

    let mut lines = Vec::new();
    match &panel.check {
        _ if panel.posting => lines.extend(say("Posting…".into(), COLOR_YELLOW)),
        Check::Unknown | Check::Asking => {
            lines.extend(say("Asking GitHub how the PR is now…".into(), COLOR_MUTED));
        }
        Check::Failed(why) => {
            lines.extend(say(format!("Couldn't ask GitHub about the PR: {why}"), COLOR_RED));
        }
        Check::Known(status) => {
            lines.extend(say(format!("As {}", status.login), COLOR_MUTED));
            if status.state != "OPEN" {
                let state = status.state.to_lowercase();
                lines.extend(say(format!("This PR is {state}"), COLOR_ORANGE));
            }
            if status.head_ref_oid != pull.head {
                let text = "The PR got new commits since you opened it. Comments go on the version \
                    you read; opening it again moves them to the new one.";
                lines.extend(say(text.into(), COLOR_ORANGE));
            }
            if status.has_pending {
                let text = "You have an unfinished review on GitHub. Submit or discard it there first.";
                lines.extend(say(text.into(), COLOR_ORANGE));
            }
        }
    }
    if let Some(why) = &panel.error {
        lines.extend(say(format!("Not posted, everything is still here: {why}"), COLOR_RED));
    }
    lines.push(Line::default());

    let mut verdicts = vec![Span::raw(" ")];
    for verdict in Verdict::ALL {
        let on = verdict == panel.verdict;
        let color = match verdict {
            _ if !on => COLOR_MUTED,
            Verdict::Comment => COLOR_ACCENT,
            Verdict::Approve => COLOR_GREEN,
            Verdict::RequestChanges => COLOR_RED,
        };
        let mark = if on { "●" } else { "○" };
        verdicts.push(Span::styled(format!("{mark} {}   ", verdict.name()), fg(color)));
    }
    verdicts.extend(hint("Tab", "changes it"));
    lines.push(Line::from(verdicts));
    lines.push(Line::default());

    if panel.drafts.summary.is_empty() {
        lines.push(Line::from([vec![Span::raw(" No summary  ")], hint("s", "writes one").to_vec()].concat()));
    } else {
        for line in panel.drafts.summary.lines() {
            lines.extend(say(line.into(), Color::White));
        }
    }
    lines.push(Line::default());

    if panel.drafts.comments.is_empty() {
        lines.extend(say("No comments yet. m on a line of code writes one.".into(), COLOR_MUTED));
    }
    let mut top = 0;
    for (i, draft) in panel.drafts.comments.iter().enumerate() {
        if i == selected {
            top = lines.len();
        }
        let mut heading = vec![Span::styled(
            format!(" {} {}", if i == selected { "▸" } else { " " }, draft.place()),
            fg(COLOR_ACCENT).add_modifier(Modifier::BOLD),
        )];
        if draft.head != pull.head {
            let text = "  its lines are gone, so it won't be posted";
            heading.push(Span::styled(text, fg(COLOR_ORANGE)));
        } else if draft.on_file {
            heading.push(Span::styled("  on the whole file", fg(COLOR_MUTED)));
        }
        let mut heading = Line::from(heading);
        if i == selected {
            heading = heading.style(Style::default().bg(COLOR_SELECTED));
        }
        lines.push(heading);
        for line in draft.body.lines() {
            lines.extend(say(format!("  {line}"), Color::White));
        }
        lines.push(Line::default());
    }

    let block = Block::default()
        .title(format!(" Review of {}#{} ", pull.slug, pull.number))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(fg(COLOR_ACCENT));
    let height = block.inner(area).height as usize;
    // The selected comment stays in view, and the verdict too as long as there's room
    let scroll = if top + 3 < height { 0 } else { top.saturating_sub(height / 3) };
    let shown: Vec<Line> = lines.into_iter().skip(scroll).take(height).collect();
    f.render_widget(Paragraph::new(shown).block(block), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyze::{AnalyzeOptions, analyze_diff};
    use crate::git::{GitLoadOptions, load_git_diff};
    use std::path::PathBuf;
    use std::process::Command;

    fn git(repo: &Path, args: &[&str]) -> String {
        let id = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        let out = Command::new("git").current_dir(repo).args(id).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// The last commit of a repository, opened as if it were a pull request.
    fn open(repo: &Path) -> AppState {
        let options =
            GitLoadOptions { repo_path: repo.into(), target: Some("HEAD~1..HEAD".into()), staged: false };
        let (mut target, files) = load_git_diff(&options).unwrap();
        target.base_ref = Some(git(repo, &["rev-parse", "HEAD~1"]));
        target.head_ref = Some(git(repo, &["rev-parse", "HEAD"]));
        target.pull = Some(PullRef {
            host: "github.com".into(),
            slug: "o/r".into(),
            number: 1,
            url: "https://github.com/o/r/pull/1".into(),
            base: target.base_ref.clone().unwrap(),
            head: target.head_ref.clone().unwrap(),
        });
        let options = AnalyzeOptions { scan_blast_radius: false, max_blast_refs_per_item: 5 };
        AppState::new(analyze_diff(target, &files, &options), "none".into())
    }

    fn row_of(app: &AppState, text: &str) -> usize {
        let is = |row: &crate::tui::doc::DocRow| match row.line {
            DocLine::Code { item, index } => {
                let line = &diff_of(&app.map.items[item], app.expand_full_symbol)[index];
                line.text.trim() == text && line.kind != DiffLineKind::Removed
            }
            _ => false,
        };
        app.doc.rows.iter().position(is).unwrap()
    }

    fn press(app: &mut AppState, key: char, text: &str) {
        let bridge = AsyncBridge::new(None);
        if let Some(ExternalAction::Write(writing)) = handle_key(app, &bridge, key, false) {
            write(app, writing, |path| fs::write(path, text).map_err(|e| e.to_string()));
        }
    }

    #[test]
    fn comments_are_written_kept_and_follow_their_lines() {
        let repo: PathBuf = std::env::temp_dir().join(format!("rm-pr-{}", std::process::id()));
        let _ = fs::remove_dir_all(&repo);
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        let code = |a: &str, b: &str| {
            format!("fn first() -> u32 {{\n    {a}\n}}\n\nfn second() -> u32 {{\n    {b}\n}}\n")
        };
        let commit = |text: &str| {
            fs::write(repo.join("lib.rs"), text).unwrap();
            git(&repo, &["add", "."]);
            git(&repo, &["commit", "-qm", "x"]);
        };
        commit(&code("1", "2"));
        commit(&code("10", "20"));

        let mut app = open(&repo);
        app.cursor = row_of(&app, "10");
        press(&mut app, 'E', "    11\n");
        press(&mut app, 'E', "    12\n");
        let suggestion = "```suggestion\n    12\n```";
        assert_eq!(app.pull.drafts.comments[0].body, suggestion);
        assert_eq!(app.cursor, row_of(&app, "10"), "still on the new line, not the old one");
        assert_eq!(app.pull.drafts.comments.len(), 1, "a second one replaces the first");
        assert!(app.doc.rows.iter().any(|r| matches!(r.line, DocLine::Draft(0, _))));

        // One comment is about one step
        app.cursor = row_of(&app, "10");
        press(&mut app, 'V', "");
        app.cursor = row_of(&app, "20");
        press(&mut app, 'm', "both");
        assert!(app.status_toast.take().unwrap().contains("several steps"));
        app.escape();
        assert_eq!(app.selection(), None);
        press(&mut app, 'm', "why?\n");
        assert_eq!(app.pull.drafts.comments[1].place(), "lib.rs:6");

        // A push moves the second function down and rewrites the first
        git(&repo, &["reset", "-q", "--soft", "HEAD~1"]);
        commit(&format!("// new\n{}", code("100", "20")));
        let mut app = open(&repo);
        let head = app.map.target.pull.as_ref().unwrap().head.clone();
        let comments = &app.pull.drafts.comments;
        assert_eq!((comments[1].start, &comments[1].head), (7, &head));
        assert_ne!(comments[0].head, head, "its line is gone");
        let pull = app.map.target.pull.clone().unwrap();
        assert_eq!(app.pull.sendable(&pull).count(), 1);

        // Deleting it while other code is open leaves nothing behind in the document
        let kept = app.pull.drafts.clone();
        app.code_view = Some(CodeViewTarget::ConceptOverview(0));
        delete(&mut app, 1, true);
        assert!(!app.doc.rows.iter().any(|r| matches!(r.line, DocLine::Draft(..))));
        app.code_view = Some(CodeViewTarget::Story);
        app.pull.drafts = kept;
        changed(&mut app, String::new());

        // Emptying a comment deletes it, from the file as well
        app.cursor = row_of(&app, "20");
        press(&mut app, 'm', "\n");
        assert_eq!(open(&repo).pull.drafts.comments.len(), 1);
        fs::remove_dir_all(&repo).unwrap();
    }
}
