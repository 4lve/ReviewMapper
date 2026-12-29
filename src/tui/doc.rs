//! The code pane's document: a whole story laid out as one scrollable piece of code.

use std::collections::{HashMap, HashSet};

use crate::graph::{is_type_kind, trait_in_container};
use crate::model::{
    ChangeKind, DiffLine, DiffLineKind, EdgeKind, FlowStep, ImpactCategory, ItemId, ReviewItem,
    KeyNote, ReviewMap, RiskFlag, RiskSeverity,
};
use crate::pr::{Draft, Side};

/// Deleted bodies longer than this start folded.
const DELETED_PREVIEW_LINES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteKind {
    Info,
    Added,
    Removed,
    Warning,
    Risk(RiskSeverity),
    Key,
}

#[derive(Debug, Clone)]
pub enum DocLine {
    Title(String),
    Subtitle(String),
    Divider(&'static str),
    Header,
    Note(NoteKind, String),
    /// Line `index` of the (compact or full) diff of `item`, which is the step or a constant of it.
    Code {
        item: ItemId,
        index: usize,
    },
    Folded(String),
    /// Part of the reviewer's own unsent comment, by its index.
    Draft(usize, String),
    Blank,
}

#[derive(Debug, Clone)]
pub struct DocRow {
    /// The step this row belongs to; `None` for the story's own heading.
    pub step: Option<ItemId>,
    pub depth: usize,
    pub line: DocLine,
}

#[derive(Debug, Default)]
pub struct Doc {
    pub rows: Vec<DocRow>,
    pub header_of: HashMap<ItemId, usize>,
}

pub struct DocOptions<'a> {
    pub title: &'a str,
    pub subtitle: Option<&'a str>,
    pub full: bool,
    pub reviewed: &'a HashSet<ItemId>,
    /// Folds the reader opened or closed by hand.
    pub folds: &'a HashMap<ItemId, bool>,
    /// Likely defects the AI pointed at.
    pub flags: &'a HashMap<ItemId, Vec<RiskFlag>>,
    /// Why the AI thinks a step matters.
    pub key: &'a HashMap<ItemId, KeyNote>,
    /// The reviewer's comments that fit this version of the code.
    pub drafts: &'a [(usize, Draft)],
}

/// Whether a comment ends at this line; like on GitHub, that's where it's shown.
pub fn ends_at(draft: &Draft, item: &ReviewItem, line: &DiffLine) -> bool {
    let number = match draft.side {
        Side::Left if line.kind == DiffLineKind::Removed => line.old_line,
        Side::Left => None,
        Side::Right => line.new_line,
    };
    item.file_path == draft.path && number == Some(draft.end)
}

pub fn diff_of(item: &ReviewItem, full: bool) -> &[DiffLine] {
    if full {
        &item.full_diff_lines
    } else {
        &item.diff_lines
    }
}

impl Doc {
    pub fn build(map: &ReviewMap, steps: &[FlowStep], opts: &DocOptions) -> Self {
        let mut doc = Doc::default();
        doc.push(None, 0, DocLine::Title(opts.title.to_string()));
        if let Some(subtitle) = opts.subtitle {
            doc.push(None, 0, DocLine::Subtitle(subtitle.to_string()));
        }
        doc.push(None, 0, DocLine::Blank);

        let mut first_with: HashMap<String, ItemId> = HashMap::new();
        let mut in_tests = false;
        for step in steps {
            let item = &map.items[step.item];
            let is_test = item.category == ImpactCategory::Tests;
            if is_test && !in_tests && !doc.header_of.is_empty() {
                doc.push(None, 0, DocLine::Divider("tests"));
                doc.push(None, 0, DocLine::Blank);
            }
            in_tests = is_test;

            let twin = match edit_fingerprint(item).filter(|_| step.attached.is_empty()) {
                Some(print) => {
                    let first = *first_with.entry(print).or_insert(item.id);
                    (first != item.id).then_some(first)
                }
                None => None,
            };
            doc.push_step(map, step, twin, opts);
        }
        doc
    }

    fn push(&mut self, step: Option<ItemId>, depth: usize, line: DocLine) {
        self.rows.push(DocRow { step, depth, line });
    }

    fn push_ai_note(&mut self, step: Option<ItemId>, depth: usize, note: &AiNote) {
        let mark = if note.kind == NoteKind::Key { "★" } else { "▲" };
        for (i, row) in wrap_words(note.text, NOTE_WIDTH).into_iter().enumerate() {
            let text = if i == 0 { format!("{mark} AI: {row}") } else { format!("      {row}") };
            self.push(step, depth, DocLine::Note(note.kind, text));
        }
    }

    fn push_draft(&mut self, step: Option<ItemId>, depth: usize, index: usize, draft: &Draft) {
        let mut rows = Vec::new();
        let mut in_code = false;
        for line in draft.body.lines() {
            if line.starts_with("```") {
                in_code = !in_code;
                rows.extend(line.ends_with("suggestion").then(|| "suggestion:".to_string()));
            } else if in_code {
                rows.push(format!("  {line}"));
            } else {
                rows.extend(wrap_words(line, NOTE_WIDTH));
            }
        }
        for (i, row) in rows.into_iter().enumerate() {
            let text = if i == 0 { format!("✎ You: {row}") } else { format!("       {row}") };
            self.push(step, depth, DocLine::Draft(index, text));
        }
    }

    fn push_step(
        &mut self,
        map: &ReviewMap,
        step: &FlowStep,
        twin: Option<ItemId>,
        opts: &DocOptions,
    ) {
        let item = &map.items[step.item];
        let id = Some(item.id);
        self.header_of.insert(item.id, self.rows.len());
        self.push(id, step.depth, DocLine::Header);

        let lines: usize = step.parts().map(|p| diff_of(&map.items[p], opts.full).len()).sum();
        let done = step.parts().all(|p| opts.reviewed.contains(&p));
        let auto_fold = if done {
            Some(format!("reviewed, {lines} lines"))
        } else if let Some(twin) = twin {
            let twin = map.items[twin].label();
            Some(format!("same edit as {twin}, {lines} lines"))
        } else if item.change_kind == ChangeKind::Deleted && lines > DELETED_PREVIEW_LINES {
            Some(format!("{lines} lines deleted"))
        } else if item.category == ImpactCategory::Tests && lines > DELETED_PREVIEW_LINES {
            Some(format!("{lines} lines"))
        } else {
            None
        };
        let folded = match opts.folds.get(&item.id) {
            Some(false) => None,
            Some(true) => Some(auto_fold.unwrap_or_else(|| format!("{lines} lines"))),
            None => auto_fold,
        };

        if !done {
            for (kind, text) in notes(map, step) {
                self.push(id, step.depth, DocLine::Note(kind, text));
            }
        }
        // A flag sits under the line it's about; without a visible line, at the top
        let ai_notes: Vec<AiNote> = step.parts().flat_map(|p| AiNote::about(p, opts)).collect();
        for note in ai_notes.iter().filter(|n| folded.is_some() || n.line.is_none()) {
            self.push_ai_note(id, step.depth, note);
        }
        // The same goes for the reviewer's comments
        for part in step.parts().map(|p| &map.items[p]) {
            let shown = |d: &Draft| {
                folded.is_none() && diff_of(part, opts.full).iter().any(|l| ends_at(d, part, l))
            };
            let hidden = |d: &Draft| {
                part.full_diff_lines.iter().any(|l| ends_at(d, part, l)) && !shown(d)
            };
            for (index, draft) in opts.drafts.iter().filter(|(_, d)| hidden(d)) {
                self.push_draft(id, step.depth, *index, draft);
            }
        }
        if let Some(why) = folded {
            self.push(id, step.depth, DocLine::Folded(why));
        } else {
            for part in step.parts() {
                for (index, line) in diff_of(&map.items[part], opts.full).iter().enumerate() {
                    self.push(id, step.depth, DocLine::Code { item: part, index });
                    let here = |n: &&AiNote| {
                        n.item == part && n.line.is_some() && n.line == line.new_line
                    };
                    for note in ai_notes.iter().filter(here) {
                        self.push_ai_note(id, step.depth, note);
                    }
                    let here = |d: &Draft| ends_at(d, &map.items[part], line);
                    for (index, draft) in opts.drafts.iter().filter(|(_, d)| here(d)) {
                        self.push_draft(id, step.depth, *index, draft);
                    }
                }
            }
            if lines == 0 {
                let why = "moved or renamed without textual changes".to_string();
                self.push(id, step.depth, DocLine::Note(NoteKind::Info, why));
            }
        }
        self.push(id, step.depth, DocLine::Blank);
    }
}

struct AiNote<'a> {
    item: ItemId,
    line: Option<usize>,
    kind: NoteKind,
    text: &'a str,
}

impl<'a> AiNote<'a> {
    fn about(item: ItemId, opts: &DocOptions<'a>) -> Vec<Self> {
        let key = opts.key.get(&item).map(|k| Self {
            item,
            line: k.line,
            kind: NoteKind::Key,
            text: &k.why,
        });
        let flags = opts.flags.get(&item).into_iter().flatten().map(|f| Self {
            item,
            line: f.line,
            kind: NoteKind::Risk(f.severity),
            text: &f.reason,
        });
        key.into_iter().chain(flags).collect()
    }
}

/// Fits beside the outline on a 120 column terminal, a few calls deep.
const NOTE_WIDTH: usize = 62;

/// Breaks at spaces so notes stay readable without wrapping the code pane.
pub fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let mut rows = vec![String::new()];
    for word in text.split_whitespace() {
        let row = rows.last_mut().expect("starts with one row");
        if !row.is_empty() && row.chars().count() + 1 + word.chars().count() > width {
            rows.push(word.to_string());
        } else {
            if !row.is_empty() {
                row.push(' ');
            }
            row.push_str(word);
        }
    }
    rows
}

/// What the code itself doesn't show: how it's reached and what it stopped or started doing.
fn notes(map: &ReviewMap, step: &FlowStep) -> Vec<(NoteKind, String)> {
    let item = &map.items[step.item];
    let mut out = Vec::new();
    let mut note = |kind, text: String| out.push((kind, text));

    let implements = item.container.as_deref().and_then(trait_in_container);
    if let Some(tr) = implements {
        note(NoteKind::Info, format!("implements {tr}"));
    }
    if let Some(parent) = step.parent {
        let line = map
            .edges
            .iter()
            .find(|e| e.from == parent && e.to == item.id && e.kind != EdgeKind::Implements)
            .and_then(|e| e.lines.first().map(|l| (e.kind, *l)));
        let parent = map.items[parent].label();
        match line {
            Some((EdgeKind::Removed, _)) => {
                note(NoteKind::Info, format!("was called by {parent}"));
            }
            Some((_, l)) => note(NoteKind::Info, format!("called by {parent}, line {l}")),
            None => {}
        }
    }
    for signal in &item.signals {
        let told_by_badge = matches!(
            signal.as_str(),
            "new public item" | "removed public item" | "signature/definition changed"
        );
        if !told_by_badge {
            note(NoteKind::Info, signal.clone());
        }
    }
    if !item.calls_added.is_empty() {
        let calls = short_list(&item.calls_added, 6);
        note(NoteKind::Added, format!("now calls {calls}"));
    }
    if !item.calls_removed.is_empty() {
        let calls = short_list(&item.calls_removed, 6);
        note(NoteKind::Removed, format!("no longer calls {calls}"));
    }

    let uses = &item.unchanged_callers;
    if !uses.is_empty() && item.category != ImpactCategory::Tests {
        let breaking = item.breaks_callers();
        if breaking {
            let n = uses.len();
            let what = if item.change_kind == ChangeKind::Deleted {
                "still mentioned"
            } else {
                "used"
            };
            let s = if n == 1 { "" } else { "s" };
            let text = format!("{what} in {n} place{s} this change doesn't touch ([g] to list)");
            note(NoteKind::Warning, text);
        }
        // Where a story begins, show what runs it
        if step.parent.is_none() && !is_type_kind(item.kind) || breaking {
            for r in uses.iter().take(if breaking { 3 } else { 2 }) {
                let file = r.file_path.rsplit('/').next().unwrap_or(&r.file_path);
                let text = format!("from {file}:{}  {}", r.line, r.snippet);
                note(NoteKind::Info, text);
            }
        }
    }
    if !item.covering_tests.is_empty() {
        let names: Vec<String> = item
            .covering_tests
            .iter()
            .map(|&t| map.items[t].name.clone())
            .collect();
        note(
            NoteKind::Info,
            format!("tested by {}", short_list(&names, 2)),
        );
    }
    out
}

fn short_list(names: &[String], max: usize) -> String {
    let mut text = names
        .iter()
        .take(max)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > max {
        text.push_str(&format!(" +{} more", names.len() - max));
    }
    text
}

/// Identical edits applied to many items only need reading once.
fn edit_fingerprint(item: &ReviewItem) -> Option<String> {
    let changed: Vec<&str> = item
        .diff_lines
        .iter()
        .filter(|l| matches!(l.kind, DiffLineKind::Added | DiffLineKind::Removed))
        .map(|l| l.text.trim())
        .collect();
    (changed.len() >= 3).then(|| changed.join("\n"))
}

/// Which changed items each diff line refers to, by exact line.
#[derive(Debug, Default)]
pub struct LinkIndex {
    by_line: HashMap<(ItemId, bool, usize), Vec<ItemId>>,
}

impl LinkIndex {
    pub fn new(map: &ReviewMap) -> Self {
        let mut by_line: HashMap<(ItemId, bool, usize), Vec<ItemId>> = HashMap::new();
        for e in &map.edges {
            let old_side =
                e.kind == EdgeKind::Removed || map.items[e.from].change_kind == ChangeKind::Deleted;
            for &line in &e.lines {
                by_line
                    .entry((e.from, old_side, line))
                    .or_default()
                    .push(e.to);
            }
        }
        Self { by_line }
    }

    pub fn on(&self, item: ItemId, line: &DiffLine) -> &[ItemId] {
        let key = match (line.kind, line.old_line, line.new_line) {
            (DiffLineKind::Removed, Some(old), _) => (item, true, old),
            (_, _, Some(new)) => (item, false, new),
            _ => return &[],
        };
        self.by_line.get(&key).map_or(&[], Vec::as_slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyze::{AnalyzeOptions, analyze_diff};
    use crate::model::{DiffTarget, FileStatus, RawFileDiff, RawHunk};
    use std::path::PathBuf;

    const SRC: &str = "\
fn helper() -> u32 {
    LIMIT
}
const LIMIT: u32 = 3;
struct Other;
impl Other {
    fn run(&self) {}
}
struct Job;
impl Job {
    fn run(&self) -> u32 {
        first() + helper()
    }
}
fn first() -> u32 {
    1
}
pub fn entry(job: &Job) -> u32 {
    job.run()
}
";

    fn map() -> ReviewMap {
        let count = SRC.lines().count();
        let file = RawFileDiff {
            old_path: None,
            new_path: Some("src/lib.rs".into()),
            status: FileStatus::Added,
            old_content: None,
            new_content: Some(SRC.into()),
            is_binary: false,
            hunks: vec![RawHunk {
                old_start: 0,
                old_count: 0,
                new_start: 1,
                new_count: count,
                added_lines: (1..=count).collect(),
                removed_lines: vec![],
            }],
        };
        let target = DiffTarget {
            repo_root: PathBuf::from("/nonexistent-no-persist"),
            spec: "HEAD".into(),
            base_ref: None,
            head_ref: None,
            title: "test".into(),
            description: None,
            other_base: None,
            pull: None,
        };
        let options = AnalyzeOptions {
            scan_blast_radius: false,
            max_blast_refs_per_item: 5,
        };
        analyze_diff(target, &[file], &options)
    }

    fn id_of(map: &ReviewMap, label: &str) -> ItemId {
        map.items.iter().find(|i| i.label() == label).unwrap().id
    }

    #[test]
    fn stories_follow_calls_from_the_entry_point_with_constants_inline() {
        let map = map();
        let entry = id_of(&map, "entry");
        let story = map
            .stories
            .iter()
            .find(|s| s.steps.iter().any(|step| step.item == entry))
            .unwrap();
        let from_entry: Vec<(String, usize)> = story
            .steps
            .iter()
            .skip_while(|s| s.item != entry)
            .take(4)
            .map(|s| (map.items[s.item].label(), s.depth))
            .collect();
        // Call order, not source order; `job.run()` is Job's method, not Other's
        let expected = [("entry", 0), ("Job::run", 1), ("first", 2), ("helper", 2)];
        assert_eq!(from_entry, expected.map(|(n, d)| (n.to_string(), d)));

        let limit = id_of(&map, "LIMIT");
        let helper = id_of(&map, "helper");
        let host = story.steps.iter().find(|s| s.item == helper).unwrap();
        assert_eq!(host.attached, [limit]);
    }

    #[test]
    fn reviewed_steps_fold_until_opened_by_hand() {
        let map = map();
        let entry = id_of(&map, "entry");
        let step = FlowStep {
            item: entry,
            depth: 0,
            parent: None,
            attached: vec![],
        };
        let flag = RiskFlag {
            line: Some(18),
            severity: RiskSeverity::High,
            reason: "breaks".into(),
        };
        let flags = HashMap::from([(entry, vec![flag])]);
        let code_rows = |reviewed: &HashSet<ItemId>, folds: &HashMap<ItemId, bool>| {
            let options = DocOptions {
                title: "t",
                subtitle: None,
                full: false,
                reviewed,
                folds,
                flags: &flags,
                key: &HashMap::new(),
                drafts: &[],
            };
            let doc = Doc::build(&map, std::slice::from_ref(&step), &options);
            // Under line 18 when it's visible, and never lost to a fold
            let risk = |r: &DocRow| matches!(r.line, DocLine::Note(NoteKind::Risk(_), _));
            let at = doc.rows.iter().position(risk).unwrap();
            if let DocLine::Code { index, .. } = doc.rows[at - 1].line {
                assert_eq!(map.items[entry].diff_lines[index].new_line, Some(18));
            }
            let code = |r: &&DocRow| matches!(r.line, DocLine::Code { .. });
            doc.rows.iter().filter(code).count()
        };
        let reviewed = HashSet::from([entry]);
        assert_eq!(code_rows(&HashSet::new(), &HashMap::new()), 3);
        assert_eq!(code_rows(&reviewed, &HashMap::new()), 0);
        assert_eq!(code_rows(&reviewed, &HashMap::from([(entry, false)])), 3);
    }
}
