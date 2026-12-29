//! Turns the change graph into stories: each one starts at an entry point and follows the code
//! down through its callees in the order they run, so a PR reads like the program does.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::graph::is_type_kind;
use crate::model::{
    ChangeKind, EdgeKind, FlowStep, FlowStory, GraphEdge, ImpactCategory, ItemId, ReviewItem,
    StoryKind, SymbolKind,
};

/// Constants up to this many diff lines are shown inline with the code using them.
const MAX_ATTACHED_LINES: usize = 12;
/// Behavior stories at most this large are folded into a "small changes" story.
const SMALL_STORY_LINES: usize = 12;
/// A callee subtree this large that lives in another file becomes its own story.
const SPLIT_SUBTREE_STEPS: usize = 14;

pub fn build_stories(
    items: &[ReviewItem],
    edges: &[GraphEdge],
    owners: &[Option<String>],
) -> Vec<FlowStory> {
    Builder::new(items, edges, owners).build()
}

#[derive(Default)]
struct Draft {
    steps: Vec<FlowStep>,
    tests: Vec<FlowStep>,
}

struct Builder<'a> {
    items: &'a [ReviewItem],
    edges: &'a [GraphEdge],
    owners: &'a [Option<String>],
    /// Behavior callees per behavior item, in call order.
    calls: HashMap<ItemId, Vec<ItemId>>,
    placed: HashSet<ItemId>,
}

impl<'a> Builder<'a> {
    fn new(items: &'a [ReviewItem], edges: &'a [GraphEdge], owners: &'a [Option<String>]) -> Self {
        let mut ordered: HashMap<ItemId, Vec<(usize, ItemId)>> = HashMap::new();
        for e in edges {
            if e.from != e.to
                && e.kind != EdgeKind::Owner
                && is_behavior(&items[e.from])
                && is_behavior(&items[e.to])
            {
                let line = e.lines.iter().min().copied().unwrap_or(usize::MAX);
                ordered.entry(e.from).or_default().push((line, e.to));
            }
        }
        let calls = ordered
            .into_iter()
            .map(|(from, mut list)| {
                // Stable: edges come in reference order, which settles calls on the same line
                list.sort_by_key(|&(line, _)| line);
                let mut seen = HashSet::new();
                let ids = list.into_iter().map(|(_, to)| to);
                (from, ids.filter(|id| seen.insert(*id)).collect())
            })
            .collect();
        Self {
            items,
            edges,
            owners,
            calls,
            placed: HashSet::new(),
        }
    }

    fn build(mut self) -> Vec<FlowStory> {
        let mut drafts = self.behavior_drafts();
        self.place_types(&mut drafts);
        self.place_constants(&mut drafts);
        self.place_tests(&mut drafts);

        let mut stories: Vec<FlowStory> = Vec::new();
        let mut small: Vec<FlowStep> = Vec::new();
        for draft in drafts {
            let lines: usize = draft.steps.iter().map(|s| self.step_lines(s)).sum();
            if draft.steps.len() <= 1 && lines <= SMALL_STORY_LINES && draft.tests.is_empty() {
                small.extend(draft.steps);
            } else {
                stories.push(self.finish(draft));
            }
        }
        stories.sort_by_key(|s| std::cmp::Reverse(self.story_lines(s)));

        if small.len() == 1 {
            let steps = small;
            stories.push(self.finish(Draft {
                steps,
                tests: Vec::new(),
            }));
        } else if !small.is_empty() {
            small.sort_by_key(|s| self.home(s.item));
            stories.push(FlowStory {
                title: "Small independent edits".into(),
                subtitle: "one-off changes that aren't part of a larger flow".into(),
                kind: StoryKind::Small,
                steps: small,
            });
        }
        self.leftovers(&mut stories);
        for story in &mut stories {
            let steps = std::mem::take(&mut story.steps);
            story.steps = self.settle_constants(steps);
        }
        stories
    }

    /// Gives constants still on their own a place inside another step: the code using them, their
    /// type, or one shared step for all constants of the same owner.
    fn settle_constants(&self, mut steps: Vec<FlowStep>) -> Vec<FlowStep> {
        let lone = |s: &FlowStep| {
            s.depth == 0 && s.attached.is_empty() && self.items[s.item].is_constant()
        };
        let small = |id: ItemId| changed_lines(&self.items[id]) <= MAX_ATTACHED_LINES;
        while let Some((at, user)) = (0..steps.len()).find_map(|at| {
            let id = steps[at].item;
            if !lone(&steps[at]) || !small(id) {
                return None;
            }
            let uses = |s: &FlowStep| {
                !self.items[s.item].is_constant()
                    && s.parts()
                        .any(|part| self.edges.iter().any(|e| e.from == part && e.to == id))
            };
            Some((at, steps.iter().position(uses)?))
        }) {
            let id = steps[at].item;
            steps[user].attached.push(id);
            steps[user].attached.sort_by_key(|&a| {
                let it = &self.items[a];
                (it.file_path.clone(), start_line(it))
            });
            steps.remove(at);
        }

        let mut steps = group_constants(self.items, steps);
        while let Some((at, host)) = (0..steps.len()).find_map(|at| {
            let step = &steps[at];
            let item = &self.items[step.item];
            let fits = step.depth == 0 && self.step_lines(step) <= MAX_ATTACHED_LINES;
            let owner = self.owners[step.item].as_deref()?;
            if !item.is_constant() || !fits {
                return None;
            }
            let is_owner = |s: &FlowStep| {
                let ty = &self.items[s.item];
                is_type_kind(ty.kind) && ty.name == owner && ty.file_path == item.file_path
            };
            Some((at, steps.iter().position(is_owner)?))
        }) {
            let parts: Vec<ItemId> = steps[at].parts().collect();
            steps[host].attached.extend(parts);
            steps.remove(at);
        }
        steps
    }

    /// Entry points sharing a file and owner type start one story; callees nest beneath them.
    fn behavior_drafts(&mut self) -> Vec<Draft> {
        let behaviors: Vec<ItemId> = (0..self.items.len())
            .filter(|&id| is_behavior(&self.items[id]))
            .collect();
        let called: HashSet<ItemId> = self.calls.values().flatten().copied().collect();
        let mut groups: BTreeMap<(&str, &str), Vec<ItemId>> = BTreeMap::new();
        for &id in behaviors.iter().filter(|id| !called.contains(id)) {
            groups.entry(self.home(id)).or_default().push(id);
        }

        // Biggest first, so shared helpers are explained in the story that matters most
        let mut groups: Vec<Vec<ItemId>> = groups.into_values().collect();
        groups.sort_by_key(|roots| {
            let mut reach = HashSet::new();
            roots.iter().for_each(|&r| self.reach(r, &mut reach));
            std::cmp::Reverse(
                reach
                    .iter()
                    .map(|&id| changed_lines(&self.items[id]))
                    .sum::<usize>(),
            )
        });

        let mut drafts = Vec::new();
        let mut split = Vec::new();
        for mut roots in groups {
            roots.sort_by_key(|&id| start_line(&self.items[id]));
            drafts.extend(self.draft_from(&roots, &mut split));
        }
        // Mutually recursive items have no entry point; and big subtrees were set aside above
        loop {
            let next = split.pop().or_else(|| {
                behaviors
                    .iter()
                    .copied()
                    .find(|id| !self.placed.contains(id))
            });
            let Some(root) = next else { break };
            drafts.extend(self.draft_from(&[root], &mut split));
        }
        drafts
    }

    fn draft_from(&mut self, roots: &[ItemId], split: &mut Vec<ItemId>) -> Option<Draft> {
        let mut steps = Vec::new();
        for &root in roots {
            self.visit(root, None, 0, split, &mut steps);
        }
        (!steps.is_empty()).then(|| Draft {
            steps,
            tests: Vec::new(),
        })
    }

    fn visit(
        &mut self,
        id: ItemId,
        parent: Option<ItemId>,
        depth: usize,
        split: &mut Vec<ItemId>,
        steps: &mut Vec<FlowStep>,
    ) {
        if self.placed.contains(&id) || split.contains(&id) {
            return;
        }
        if let Some(p) = parent {
            if self.items[p].file_path != self.items[id].file_path {
                let mut reach = HashSet::new();
                self.reach(id, &mut reach);
                if reach.len() >= SPLIT_SUBTREE_STEPS {
                    split.push(id);
                    return;
                }
            }
        }
        self.placed.insert(id);
        steps.push(FlowStep {
            item: id,
            depth,
            parent,
            attached: Vec::new(),
        });
        for callee in self.calls.get(&id).cloned().unwrap_or_default() {
            self.visit(callee, Some(id), depth + 1, split, steps);
        }
    }

    fn reach(&self, id: ItemId, seen: &mut HashSet<ItemId>) {
        if self.placed.contains(&id) || !seen.insert(id) {
            return;
        }
        for &callee in self.calls.get(&id).into_iter().flatten() {
            self.reach(callee, seen);
        }
    }

    /// Data shapes open the story that touches them most.
    fn place_types(&mut self, drafts: &mut Vec<Draft>) {
        let mut opening: Vec<Vec<ItemId>> = vec![Vec::new(); drafts.len()];
        let mut homeless: BTreeMap<&str, Vec<ItemId>> = BTreeMap::new();
        for item in self.items {
            if !is_type_kind(item.kind) || is_aside(item) {
                continue;
            }
            let host = self
                .most_linked(item.id, drafts)
                .or_else(|| self.neighbor(item.id, drafts));
            match host {
                Some(d) => opening[d].push(item.id),
                None => homeless.entry(&item.file_path).or_default().push(item.id),
            }
            self.placed.insert(item.id);
        }
        for (draft, mut ids) in drafts.iter_mut().zip(opening) {
            ids.sort_by_key(|&id| self.items[id].change_kind == ChangeKind::Deleted);
            draft.steps.splice(0..0, ids.into_iter().map(plain_step));
        }
        for ids in homeless.into_values() {
            drafts.push(Draft {
                steps: ids.into_iter().map(plain_step).collect(),
                tests: Vec::new(),
            });
        }
    }

    /// Constants sit with their first user instead of being items to click through.
    fn place_constants(&mut self, drafts: &mut Vec<Draft>) {
        let mut users: HashMap<ItemId, HashSet<ItemId>> = HashMap::new();
        for e in self.edges {
            users.entry(e.to).or_default().insert(e.from);
        }
        let mut homeless: BTreeMap<&str, Vec<ItemId>> = BTreeMap::new();
        for item in self.items {
            if !item.is_constant() || is_aside(item) {
                continue;
            }
            self.placed.insert(item.id);
            let host = users.get(&item.id).and_then(|used_by| {
                drafts.iter().enumerate().find_map(|(d, draft)| {
                    let s = draft.steps.iter().position(|s| used_by.contains(&s.item))?;
                    Some((d, s))
                })
            });
            match host {
                Some((d, s)) if changed_lines(item) <= MAX_ATTACHED_LINES => {
                    drafts[d].steps[s].attached.push(item.id);
                }
                Some((d, s)) => {
                    let depth = drafts[d].steps[s].depth;
                    let step = FlowStep {
                        depth,
                        ..plain_step(item.id)
                    };
                    drafts[d].steps.insert(s, step);
                }
                None => homeless.entry(&item.file_path).or_default().push(item.id),
            }
        }
        for ids in homeless.into_values() {
            let host = self.neighbor(ids[0], drafts);
            let steps = ids.into_iter().map(plain_step);
            match host {
                Some(d) => drafts[d].steps.extend(steps),
                None => drafts.push(Draft {
                    steps: steps.collect(),
                    tests: Vec::new(),
                }),
            }
        }
    }

    /// Tests close the story they exercise.
    fn place_tests(&mut self, drafts: &mut [Draft]) {
        for item in self.items {
            if item.category != ImpactCategory::Tests || !is_code(item) {
                continue;
            }
            if let Some(d) = self.most_linked(item.id, drafts) {
                self.placed.insert(item.id);
                drafts[d].tests.push(plain_step(item.id));
            }
        }
    }

    /// Draft with the most code around `id`: same type if possible, else same file.
    fn neighbor(&self, id: ItemId, drafts: &[Draft]) -> Option<usize> {
        let (file, owner) = self.home(id);
        let score = |d: &Draft| -> usize {
            let near = |s: &FlowStep| {
                let (f, o) = self.home(s.item);
                usize::from(f == file) * (1 + usize::from(!owner.is_empty() && o == owner) * 100)
            };
            d.steps.iter().map(near).sum()
        };
        let (best, near) = drafts
            .iter()
            .enumerate()
            .map(|(i, d)| (i, score(d)))
            .max_by_key(|&(i, near)| (near, std::cmp::Reverse(i)))?;
        (near > 0).then_some(best)
    }

    /// Draft with the most graph edges to `id`, in either direction.
    fn most_linked(&self, id: ItemId, drafts: &[Draft]) -> Option<usize> {
        let linked: Vec<ItemId> = self
            .edges
            .iter()
            .filter_map(|e| match (e.from == id, e.to == id) {
                (true, false) => Some(e.to),
                (false, true) => Some(e.from),
                _ => None,
            })
            .collect();
        let score = |d: &Draft| {
            d.steps
                .iter()
                .filter(|s| {
                    linked.contains(&s.item) || s.attached.iter().any(|a| linked.contains(a))
                })
                .count()
        };
        let (best, hits) = drafts
            .iter()
            .enumerate()
            .map(|(i, d)| (i, score(d)))
            .max_by_key(|&(i, hits)| (hits, std::cmp::Reverse(i)))?;
        (hits > 0).then_some(best)
    }

    fn finish(&self, mut draft: Draft) -> FlowStory {
        let roots: Vec<&ReviewItem> = draft
            .steps
            .iter()
            .filter(|s| s.depth == 0)
            .map(|s| &self.items[s.item])
            .collect();
        let entries: Vec<&ReviewItem> = roots.iter().copied().filter(|i| is_behavior(i)).collect();
        let lead = entries.first().or(roots.first()).copied();
        let mut title = lead.map(|i| self.title(i, &entries)).unwrap_or_default();
        if entries.len() == 1 {
            title.push_str(&self.main_path(&draft.steps, entries[0].id));
        }

        let mut files: Vec<&str> = Vec::new();
        for s in &draft.steps {
            let path = self.items[s.item].file_path.as_str();
            if !files.contains(&path) {
                files.push(path);
            }
        }
        let mut subtitle = files.first().map(|f| f.to_string()).unwrap_or_default();
        if files.len() > 1 {
            subtitle.push_str(&format!(" and {} more", files.len() - 1));
        }
        draft.steps.append(&mut draft.tests);
        FlowStory {
            title,
            subtitle,
            kind: StoryKind::Behavior,
            steps: draft.steps,
        }
    }

    fn title(&self, lead: &ReviewItem, entries: &[&ReviewItem]) -> String {
        if entries.is_empty() {
            return lead.label();
        }
        let place = match self.owners[lead.id].as_deref() {
            Some(owner) => owner.to_string(),
            None => lead
                .module_path
                .rsplit("::")
                .next()
                .unwrap_or_default()
                .to_string(),
        };
        let shown: Vec<&str> = entries.iter().take(3).map(|i| i.name.as_str()).collect();
        let more = match entries.len().saturating_sub(shown.len()) {
            0 => String::new(),
            n => format!(" +{n}"),
        };
        format!("{place} · {}{more}", shown.join(", "))
    }

    /// When one callee holds most of a story, the entry point alone says little about it.
    fn main_path(&self, steps: &[FlowStep], entry: ItemId) -> String {
        let mut out = String::new();
        let mut at = steps.iter().position(|s| s.item == entry).unwrap_or(0);
        let total = steps.len() - at;
        for _ in 0..2 {
            let depth = steps[at].depth;
            let below = &steps[at + 1..];
            let end = below.iter().position(|s| s.depth <= depth);
            let below = &below[..end.unwrap_or(below.len())];
            let starts: Vec<usize> = (0..below.len())
                .filter(|&i| below[i].depth == depth + 1)
                .collect();
            let size = |k: usize| starts.get(k + 1).copied().unwrap_or(below.len()) - starts[k];
            let Some(k) = (0..starts.len()).max_by_key(|&k| size(k)) else {
                break;
            };
            if size(k) < 3 || size(k) * 3 < total * 2 {
                break;
            }
            at += 1 + starts[k];
            out.push_str(&format!(" → {}", self.items[steps[at].item].name));
        }
        out
    }

    /// Everything a reader can skim, grouped by why it is skimmable.
    fn leftovers(&self, stories: &mut Vec<FlowStory>) {
        const SECTIONS: [(&str, &str); 6] = [
            (
                "Other tests",
                "tests that don't touch a changed item directly",
            ),
            (
                "Repeated edits",
                "the same identifier swap at many call sites",
            ),
            ("Moved unchanged", "identical code in a new place"),
            ("Formatting & comments", "no code tokens changed"),
            ("Imports & wiring", "use, mod, re-export and impl headers"),
            ("Config & docs", "manifests, configuration, prose"),
        ];
        let mut buckets: [Vec<ItemId>; 6] = Default::default();
        for item in self.items {
            if self.placed.contains(&item.id) {
                continue;
            }
            let bucket = if item.file_path.ends_with("Cargo.toml")
                || item.category == ImpactCategory::DocsAndConfig
                || !item.file_path.ends_with(".rs")
            {
                5
            } else if item.category == ImpactCategory::Tests && is_code(item) {
                0
            } else if item.ripple_group.is_some() {
                1
            } else if item.change_kind == ChangeKind::Moved {
                2
            } else if matches!(
                item.change_kind,
                ChangeKind::FormattingOnly | ChangeKind::CommentsOnly
            ) {
                3
            } else {
                4
            };
            buckets[bucket].push(item.id);
        }
        for (i, mut ids) in buckets.into_iter().enumerate() {
            if ids.is_empty() {
                continue;
            }
            ids.sort_by_key(|&id| {
                let it = &self.items[id];
                (
                    it.ripple_group.clone(),
                    it.file_path.clone(),
                    start_line(it),
                )
            });
            stories.push(FlowStory {
                title: SECTIONS[i].0.to_string(),
                subtitle: SECTIONS[i].1.to_string(),
                kind: if i == 0 {
                    StoryKind::Tests
                } else {
                    StoryKind::Mechanical
                },
                steps: ids.into_iter().map(plain_step).collect(),
            });
        }
    }

    fn home(&self, id: ItemId) -> (&'a str, &'a str) {
        let owner = self.owners[id].as_deref().unwrap_or("");
        (self.items[id].file_path.as_str(), owner)
    }

    fn step_lines(&self, step: &FlowStep) -> usize {
        std::iter::once(&step.item)
            .chain(&step.attached)
            .map(|&id| changed_lines(&self.items[id]))
            .sum()
    }

    fn story_lines(&self, story: &FlowStory) -> usize {
        story
            .steps
            .iter()
            .filter(|s| self.items[s.item].category != ImpactCategory::Tests)
            .map(|s| self.step_lines(s))
            .sum()
    }
}

/// The steps to show, each nested under its nearest shown caller.
pub fn keep_steps(steps: &[FlowStep], keep: impl Fn(&FlowStep) -> bool) -> Vec<FlowStep> {
    let mut above: Vec<usize> = Vec::new();
    let mut out = Vec::new();
    for step in steps {
        above.retain(|&depth| depth < step.depth);
        if keep(step) {
            out.push(FlowStep {
                depth: above.len(),
                ..step.clone()
            });
            above.push(step.depth);
        }
    }
    out
}

/// Merges top-level constants of the same file and owner into one step, where the first one was.
pub fn group_constants(items: &[ReviewItem], steps: Vec<FlowStep>) -> Vec<FlowStep> {
    let mut out: Vec<FlowStep> = Vec::new();
    let mut group_of: HashMap<(&str, Option<&str>), usize> = HashMap::new();
    for step in steps {
        let item = &items[step.item];
        if step.depth > 0 || !item.is_constant() {
            out.push(step);
            continue;
        }
        let key = (item.file_path.as_str(), item.container.as_deref());
        match group_of.get(&key) {
            Some(&at) => {
                let mut parts: Vec<ItemId> = out[at].parts().chain(step.parts()).collect();
                parts.sort_by_key(|&id| start_line(&items[id]));
                out[at].item = parts.pop().expect("has both steps");
                out[at].attached = parts;
            }
            None => {
                group_of.insert(key, out.len());
                out.push(step);
            }
        }
    }
    out
}

fn plain_step(item: ItemId) -> FlowStep {
    FlowStep {
        item,
        depth: 0,
        parent: None,
        attached: Vec::new(),
    }
}

fn changed_lines(item: &ReviewItem) -> usize {
    item.additions + item.deletions
}

fn start_line(item: &ReviewItem) -> usize {
    item.new_line_range
        .or(item.old_line_range)
        .map_or(0, |(s, _)| s)
}

fn is_code(item: &ReviewItem) -> bool {
    !matches!(
        item.kind,
        SymbolKind::Imports
            | SymbolKind::Impl
            | SymbolKind::Module
            | SymbolKind::ReExport
            | SymbolKind::FileBlock
    )
}

/// Items read separately from the stories: tests and mechanical noise.
fn is_aside(item: &ReviewItem) -> bool {
    item.category.is_noise() || item.category == ImpactCategory::Tests
}

fn is_behavior(item: &ReviewItem) -> bool {
    is_code(item) && !is_aside(item) && !is_type_kind(item.kind) && !item.is_constant()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::analyze::{AnalyzeOptions, analyze_diff};
    use crate::model::{DiffTarget, FileStatus, RawFileDiff, RawHunk};

    #[test]
    fn constants_share_a_step() {
        let src = "\
pub struct Kind;
impl Kind {
    pub const A: u8 = 1;
    pub const B: u8 = 2;
}
const LOOSE_ONE: u8 = 1;
const LOOSE_TWO: u8 = 2;
pub fn name() -> u8 {
    1
}
pub fn store(path: &str, retries: u32) -> bool {
    for attempt in 0..retries {
        if std::fs::write(path, b\"x\").is_ok() {
            return true;
        }
        if attempt == 3 {
            return false;
        }
    }
    false
}
";
        let lines = src.lines().count();
        let map = analyze_diff(
            DiffTarget {
                repo_root: PathBuf::from("."),
                spec: "HEAD".into(),
                base_ref: None,
                head_ref: None,
                title: "t".into(),
                description: None,
                other_base: None,
                pull: None,
            },
            &[RawFileDiff {
                old_path: None,
                new_path: Some("src/kind.rs".into()),
                status: FileStatus::Added,
                old_content: None,
                new_content: Some(src.into()),
                is_binary: false,
                hunks: vec![RawHunk {
                    old_start: 0,
                    old_count: 0,
                    new_start: 1,
                    new_count: lines,
                    added_lines: (1..=lines).collect(),
                    removed_lines: vec![],
                }],
            }],
            &AnalyzeOptions {
                scan_blast_radius: false,
                max_blast_refs_per_item: 5,
            },
        );

        let steps: Vec<_> = map.stories.iter().flat_map(|s| &s.steps).collect();
        let labels: Vec<String> = steps.iter().map(|s| s.label(&map.items)).collect();
        assert!(labels.contains(&"2 constants: LOOSE_ONE, LOOSE_TWO".to_string()), "{labels:?}");
        let kind = steps.iter().find(|s| map.items[s.item].name == "Kind").unwrap();
        assert_eq!(kind.attached.len(), 2, "{labels:?}");
    }
}
