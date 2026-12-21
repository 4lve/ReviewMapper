//! Picks the changes worth reading when there isn't time for all of them.

use std::collections::{HashMap, HashSet};

use crate::model::{
    ChangeKind, DiffLineKind, FlowStory, HazardKind, ItemId, ReviewItem, StoryKind, SymbolKind,
};

/// Share of the changed logic the key items should add up to.
const SHARE: f64 = 0.2;
const MIN_ITEMS: usize = 3;
const MAX_ITEMS: usize = 40;

/// Key items in story order. Each pick makes the next one from the same story less likely, so the
/// selection covers the change instead of its biggest function's helpers.
pub fn key_items(items: &[ReviewItem], stories: &[FlowStory]) -> Vec<ItemId> {
    let mut candidates: Vec<(usize, ItemId, f64)> = Vec::new();
    let mut total = 0;
    for (s, story) in stories.iter().enumerate() {
        if matches!(story.kind, StoryKind::Tests | StoryKind::Mechanical) {
            continue;
        }
        for step in &story.steps {
            let item = &items[step.item];
            total += cost(item);
            if let Some(score) = score(item, step.depth) {
                candidates.push((s, item.id, score));
            }
        }
    }

    let budget = total as f64 * SHARE;
    let mut spent = 0.0;
    let mut taken: HashMap<usize, i32> = HashMap::new();
    let mut picked: HashSet<ItemId> = HashSet::new();
    while picked.len() < MAX_ITEMS && (picked.len() < MIN_ITEMS || spent < budget) {
        let worth = |&(story, _, score): &(usize, ItemId, f64)| {
            score * 0.75_f64.powi(taken.get(&story).copied().unwrap_or(0))
        };
        let best = candidates
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| worth(a).total_cmp(&worth(b)));
        let Some((index, &(story, id, _))) = best else {
            break;
        };
        candidates.swap_remove(index);
        *taken.entry(story).or_default() += 1;
        spent += cost(&items[id]) as f64;
        picked.insert(id);
    }
    let mut ordered: Vec<ItemId> = Vec::new();
    for step in stories.iter().flat_map(|s| &s.steps) {
        if picked.remove(&step.item) {
            ordered.push(step.item);
        }
    }
    ordered
}

/// How much there is to get wrong or to understand; `None` for what can always be skipped.
fn score(item: &ReviewItem, depth: usize) -> Option<f64> {
    let skippable = item.category.is_noise()
        || item.category == crate::model::ImpactCategory::Tests
        || item.ripple_group.is_some()
        || item.is_constant()
        || matches!(
            item.change_kind,
            ChangeKind::Deleted
                | ChangeKind::Moved
                | ChangeKind::FormattingOnly
                | ChangeKind::CommentsOnly
        );
    let breaks = item.breaks_callers() && !item.unchanged_callers.is_empty();
    let is_fn = matches!(item.kind, SymbolKind::Function | SymbolKind::Method);
    let lines = logic_lines(item);
    // Few lines are worth it only when callers must follow, and never for a type gaining a field
    if skippable || (lines < 4 && !(is_fn && breaks)) || (!is_fn && !breaks) {
        return None;
    }

    let mut score = cost(item) as f64 + 1.5 * branches(item).min(15) as f64;
    let kinds: HashSet<HazardKind> = item.hazards.iter().map(|h| h.kind).collect();
    for kind in kinds {
        score += match kind {
            HazardKind::Unsafe => 30.0,
            HazardKind::Concurrency | HazardKind::PersistenceIo => 20.0,
            HazardKind::ErrorSwallowed => 10.0,
            HazardKind::PanicPath => 5.0,
            HazardKind::LintAllow | HazardKind::DependencyChange => 0.0,
        };
    }
    if breaks {
        score += 20.0;
    }
    // Existing behavior that changes surprises people more than new code nobody relies on yet,
    // unless it's mostly gone
    if is_fn && item.additions >= 4 && item.change_kind != ChangeKind::Added {
        score += 15.0;
    }
    if depth == 0 {
        score += 8.0;
    }
    Some(score + 4.0 * item.callers.len().min(5) as f64)
}

/// Added lines; for understanding what the code does now, removed ones hardly matter.
fn changed(item: &ReviewItem) -> impl Iterator<Item = &str> {
    let lines = item.diff_lines.iter();
    let added = lines.filter(|l| l.kind == DiffLineKind::Added);
    added.map(|l| l.text.trim())
}

/// Added lines without comments, blanks and closing brackets.
fn logic_lines(item: &ReviewItem) -> usize {
    changed(item)
        .filter(|t| !t.starts_with("//") && t.chars().any(char::is_alphanumeric))
        .count()
}

/// One huge function shouldn't use up everyone else's share.
fn cost(item: &ReviewItem) -> usize {
    logic_lines(item).min(60)
}

fn branches(item: &ReviewItem) -> usize {
    const WORDS: [&str; 8] = [
        "if ", "match ", "while ", "for ", "loop ", "return", "break", "?;",
    ];
    changed(item)
        .filter(|t| !t.starts_with("//") && WORDS.iter().any(|w| t.contains(w)))
        .count()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::analyze::{AnalyzeOptions, analyze_diff};
    use crate::model::{DiffTarget, FileStatus, RawFileDiff, RawHunk};

    #[test]
    fn constants_share_a_step_and_key_items_are_the_logic() {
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

        let key: Vec<&str> = map.key_items.iter().map(|&i| map.items[i].name.as_str()).collect();
        assert_eq!(key, ["store"]);
    }
}
