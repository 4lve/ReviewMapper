use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

use ignore::WalkBuilder;
use similar::{ChangeTag, TextDiff};

use crate::lang::rust::is_noisy_ident;
use crate::lang::{LanguageRegistry, normalize_whitespace};
use crate::model::{
    BlastRadiusRef, ChangeKind, DiffLine, DiffLineKind, DiffTarget, ExtractedSymbol, GraphEdge,
    ImpactCategory, ItemId, MapStats, RawFileDiff, ReviewItem, ReviewMap, SymbolKind, Visibility,
};

#[derive(Debug, Clone)]
pub struct AnalyzeOptions {
    pub scan_blast_radius: bool,
    pub max_blast_refs_per_item: usize,
}

impl Default for AnalyzeOptions {
    fn default() -> Self {
        Self {
            scan_blast_radius: true,
            max_blast_refs_per_item: 15,
        }
    }
}

/// Converts raw git file diffs into a complete semantic `ReviewMap`.
pub fn analyze_diff(
    target: DiffTarget,
    files: &[RawFileDiff],
    opts: &AnalyzeOptions,
) -> ReviewMap {
    let registry = LanguageRegistry::default_registry();
    let mut draft_items: Vec<DraftItem> = Vec::new();
    let mut changed_paths: HashSet<String> = HashSet::new();

    for file in files {
        if let Some(p) = &file.new_path {
            changed_paths.insert(p.clone());
        }
        if let Some(p) = &file.old_path {
            changed_paths.insert(p.clone());
        }
        if file.is_binary {
            continue;
        }
        extract_file_items(&registry, file, &mut draft_items);
    }

    // Cross-file / cross-container move detection
    detect_moves(&mut draft_items);

    // Build initial ReviewItems while preserving AST-extracted references for graph resolution
    let mut item_ast_refs: Vec<Vec<String>> = Vec::with_capacity(draft_items.len());
    let mut items: Vec<ReviewItem> = draft_items
        .into_iter()
        .enumerate()
        .map(|(id, d)| {
            item_ast_refs.push(d.references.clone());
            d.into_review_item(id)
        })
        .collect();

    // Detect repetitive mechanical call-site ripples ("shape classes")
    detect_ripple_groups(&mut items);

    // Build semantic dependency graph between changed items
    let edges = build_dependency_graph(&mut items, &item_ast_refs);

    // Scan unchanged repo files for blast-radius callers of high-impact changed symbols
    if opts.scan_blast_radius {
        scan_unchanged_blast_radius(
            &target.repo_root,
            &changed_paths,
            &mut items,
            opts.max_blast_refs_per_item,
        );
    }

    // Compute guided reading order
    let reading_order = compute_reading_order(&mut items);

    // Compute stats
    let stats = compute_stats(files.len(), &items);

    ReviewMap {
        target,
        items,
        edges,
        reading_order,
        stats,
    }
}

struct DraftItem {
    file_path: String,
    old_file_path: Option<String>,
    crate_name: String,
    module_path: String,
    name: String,
    container: Option<String>,
    kind: SymbolKind,
    visibility: Visibility,
    change_kind: ChangeKind,
    category: ImpactCategory,
    old_line_range: Option<(usize, usize)>,
    new_line_range: Option<(usize, usize)>,
    old_signature: Option<String>,
    new_signature: Option<String>,
    old_source: String,
    new_source: String,
    normalized_body: String,
    references: Vec<String>,
    signals: Vec<String>,
    is_test: bool,
}

impl DraftItem {
    fn into_review_item(self, id: ItemId) -> ReviewItem {
        let (diff_lines, additions, deletions) = compute_symbol_diff(
            &self.old_source,
            &self.new_source,
            self.old_line_range.map(|(s, _)| s).unwrap_or(1),
            self.new_line_range.map(|(s, _)| s).unwrap_or(1),
        );

        let qualified_name = match &self.container {
            Some(c) if !c.is_empty() => format!("{}::{}::{}", self.crate_name, c, self.name),
            _ if !self.module_path.is_empty() && self.module_path != self.file_path => {
                format!("{}::{}::{}", self.crate_name, self.module_path, self.name)
            }
            _ => format!("{}::{}", self.crate_name, self.name),
        };

        ReviewItem {
            id,
            file_path: self.file_path,
            old_file_path: self.old_file_path,
            crate_name: self.crate_name,
            module_path: self.module_path,
            qualified_name,
            name: self.name,
            container: self.container,
            kind: self.kind,
            visibility: self.visibility,
            change_kind: self.change_kind,
            category: self.category,
            old_line_range: self.old_line_range,
            new_line_range: self.new_line_range,
            old_signature: self.old_signature,
            new_signature: self.new_signature,
            additions,
            deletions,
            diff_lines,
            ripple_group: None,
            signals: self.signals,
            callees: Vec::new(),
            callers: Vec::new(),
            unchanged_callers: Vec::new(),
            reading_rank: id,
        }
    }
}

fn extract_file_items(
    registry: &LanguageRegistry,
    file: &RawFileDiff,
    out: &mut Vec<DraftItem>,
) {
    let display_path = file.display_path().to_string();
    let adapter = registry.adapter_for(&display_path);
    let (crate_name, module_path) = adapter.infer_crate_and_module(&display_path);
    let is_doc_config = adapter.is_doc_or_config_path(&display_path);

    let old_lines_changed: HashSet<usize> = file
        .hunks
        .iter()
        .flat_map(|h| h.removed_lines.iter().copied())
        .collect();
    let new_lines_changed: HashSet<usize> = file
        .hunks
        .iter()
        .flat_map(|h| h.added_lines.iter().copied())
        .collect();

    // Pure file rename with zero content hunks
    if old_lines_changed.is_empty() && new_lines_changed.is_empty() {
        if file.old_path != file.new_path {
            let name = display_path
                .rsplit('/')
                .next()
                .unwrap_or(&display_path)
                .to_string();
            out.push(DraftItem {
                file_path: display_path,
                old_file_path: file.old_path.clone(),
                crate_name,
                module_path,
                name,
                container: None,
                kind: SymbolKind::FileBlock,
                visibility: Visibility::Unknown,
                change_kind: ChangeKind::Moved,
                category: if is_doc_config {
                    ImpactCategory::DocsAndConfig
                } else {
                    ImpactCategory::MechanicalRipple
                },
                old_line_range: None,
                new_line_range: None,
                old_signature: file.old_path.clone(),
                new_signature: file.new_path.clone(),
                old_source: String::new(),
                new_source: String::new(),
                normalized_body: String::new(),
                references: Vec::new(),
                signals: vec!["renamed file without content changes".into()],
                is_test: false,
            });
        }
        return;
    }

    let old_syms = file
        .old_content
        .as_deref()
        .map(|src| adapter.extract_symbols(file.old_path.as_deref().unwrap_or(&display_path), src))
        .unwrap_or_default();
    let new_syms = file
        .new_content
        .as_deref()
        .map(|src| adapter.extract_symbols(file.new_path.as_deref().unwrap_or(&display_path), src))
        .unwrap_or_default();

    // Fallback when a file has no extracted symbols (e.g. empty/unparseable)
    if old_syms.is_empty() && new_syms.is_empty() {
        let old_src = file.old_content.clone().unwrap_or_default();
        let new_src = file.new_content.clone().unwrap_or_default();
        let name = display_path
            .rsplit('/')
            .next()
            .unwrap_or(&display_path)
            .to_string();
        let old_count = old_src.lines().count();
        let new_count = new_src.lines().count();
        let change_kind = if file.old_content.is_none() {
            ChangeKind::Added
        } else if file.new_content.is_none() {
            ChangeKind::Deleted
        } else {
            ChangeKind::Modified
        };
        out.push(DraftItem {
            file_path: display_path,
            old_file_path: file.old_path.clone(),
            crate_name,
            module_path,
            name,
            container: None,
            kind: SymbolKind::FileBlock,
            visibility: Visibility::Unknown,
            change_kind,
            category: if is_doc_config {
                ImpactCategory::DocsAndConfig
            } else {
                ImpactCategory::CoreLogic
            },
            old_line_range: (old_count > 0).then_some((1, old_count)),
            new_line_range: (new_count > 0).then_some((1, new_count)),
            old_signature: None,
            new_signature: None,
            old_source: old_src,
            new_source: new_src.clone(),
            normalized_body: normalize_whitespace(&new_src),
            references: Vec::new(),
            signals: Vec::new(),
            is_test: false,
        });
        return;
    }

    let mut old_by_key: HashMap<&str, &ExtractedSymbol> = HashMap::new();
    for s in &old_syms {
        old_by_key.insert(s.local_key.as_str(), s);
    }

    let mut matched_old_keys: HashSet<&str> = HashSet::new();
    let mut covered_old_lines: HashSet<usize> = HashSet::new();
    let mut covered_new_lines: HashSet<usize> = HashSet::new();

    for new_sym in &new_syms {
        let old_sym = old_by_key.get(new_sym.local_key.as_str()).copied();
        let new_touched = overlaps_lines(&new_sym.line_range, &new_lines_changed);
        let old_touched = old_sym
            .map(|o| overlaps_lines(&o.line_range, &old_lines_changed))
            .unwrap_or(false);

        if let Some(o) = old_sym {
            matched_old_keys.insert(o.local_key.as_str());
        }

        if !new_touched && !old_touched {
            continue;
        }

        // Skip identical items whose lines only shifted due to surrounding edits
        if let Some(o) = old_sym {
            if o.source == new_sym.source {
                continue;
            }
        }

        for line in new_sym.line_range.clone() {
            covered_new_lines.insert(line);
        }
        if let Some(o) = old_sym {
            for line in o.line_range.clone() {
                covered_old_lines.insert(line);
            }
        }

        let (change_kind, signals) = classify_change(old_sym, Some(new_sym));
        let category = classify_category(
            new_sym.kind,
            new_sym.visibility,
            change_kind,
            new_sym.is_test,
            is_doc_config,
        );

        out.push(DraftItem {
            file_path: display_path.clone(),
            old_file_path: file.old_path.clone(),
            crate_name: crate_name.clone(),
            module_path: module_path.clone(),
            name: new_sym.name.clone(),
            container: new_sym.container.clone(),
            kind: new_sym.kind,
            visibility: new_sym.visibility,
            change_kind,
            category,
            old_line_range: old_sym.map(|o| (o.line_range.start, o.line_range.end.saturating_sub(1))),
            new_line_range: Some((
                new_sym.line_range.start,
                new_sym.line_range.end.saturating_sub(1),
            )),
            old_signature: old_sym.map(|o| o.signature.clone()),
            new_signature: Some(new_sym.signature.clone()),
            old_source: old_sym.map(|o| o.source.clone()).unwrap_or_default(),
            new_source: new_sym.source.clone(),
            normalized_body: new_sym.normalized_body.clone(),
            references: new_sym.references.clone(),
            signals,
            is_test: new_sym.is_test,
        });
    }

    // Deleted symbols present only in old version
    for old_sym in &old_syms {
        if matched_old_keys.contains(old_sym.local_key.as_str()) {
            continue;
        }
        if !overlaps_lines(&old_sym.line_range, &old_lines_changed) {
            continue;
        }

        for line in old_sym.line_range.clone() {
            covered_old_lines.insert(line);
        }

        let (change_kind, signals) = classify_change(Some(old_sym), None);
        let category = classify_category(
            old_sym.kind,
            old_sym.visibility,
            change_kind,
            old_sym.is_test,
            is_doc_config,
        );

        out.push(DraftItem {
            file_path: display_path.clone(),
            old_file_path: file.old_path.clone(),
            crate_name: crate_name.clone(),
            module_path: module_path.clone(),
            name: old_sym.name.clone(),
            container: old_sym.container.clone(),
            kind: old_sym.kind,
            visibility: old_sym.visibility,
            change_kind,
            category,
            old_line_range: Some((
                old_sym.line_range.start,
                old_sym.line_range.end.saturating_sub(1),
            )),
            new_line_range: None,
            old_signature: Some(old_sym.signature.clone()),
            new_signature: None,
            old_source: old_sym.source.clone(),
            new_source: String::new(),
            normalized_body: old_sym.normalized_body.clone(),
            references: old_sym.references.clone(),
            signals,
            is_test: old_sym.is_test,
        });
    }

    // Check for any uncovered top-level changed lines (e.g., `#![allow(...)]`, module doc comments)
    let leftover_old: Vec<usize> = old_lines_changed
        .iter()
        .copied()
        .filter(|l| !covered_old_lines.contains(l))
        .collect();
    let leftover_new: Vec<usize> = new_lines_changed
        .iter()
        .copied()
        .filter(|l| !covered_new_lines.contains(l))
        .collect();

    if !leftover_old.is_empty() || !leftover_new.is_empty() {
        let old_excerpt = extract_line_window(file.old_content.as_deref(), &leftover_old, 2);
        let new_excerpt = extract_line_window(file.new_content.as_deref(), &leftover_new, 2);
        let old_min = leftover_old.iter().min().copied();
        let old_max = leftover_old.iter().max().copied();
        let new_min = leftover_new.iter().min().copied();
        let new_max = leftover_new.iter().max().copied();

        if !old_excerpt.is_empty() || !new_excerpt.is_empty() {
            let file_name = display_path
                .rsplit('/')
                .next()
                .unwrap_or(&display_path)
                .to_string();
            out.push(DraftItem {
                file_path: display_path,
                old_file_path: file.old_path.clone(),
                crate_name,
                module_path,
                name: format!("{file_name} (top-level)"),
                container: None,
                kind: SymbolKind::FileBlock,
                visibility: Visibility::Unknown,
                change_kind: ChangeKind::Modified,
                category: if is_doc_config {
                    ImpactCategory::DocsAndConfig
                } else {
                    ImpactCategory::MechanicalRipple
                },
                old_line_range: old_min.zip(old_max),
                new_line_range: new_min.zip(new_max),
                old_signature: None,
                new_signature: None,
                old_source: old_excerpt,
                new_source: new_excerpt.clone(),
                normalized_body: normalize_whitespace(&new_excerpt),
                references: Vec::new(),
                signals: vec!["top-level attributes/comments outside items".into()],
                is_test: false,
            });
        }
    }
}

fn overlaps_lines(range: &std::ops::Range<usize>, changed: &HashSet<usize>) -> bool {
    changed.iter().any(|l| range.contains(l))
}

fn extract_line_window(content: Option<&str>, lines: &[usize], context: usize) -> String {
    let Some(content) = content else {
        return String::new();
    };
    if lines.is_empty() {
        return String::new();
    }
    let all_lines: Vec<&str> = content.lines().collect();
    if all_lines.is_empty() {
        return String::new();
    }

    // Filter out pure blank lines so spacing edits between items don't produce noisy blocks
    let mut sorted: Vec<usize> = lines
        .iter()
        .copied()
        .filter(|&l| {
            l >= 1
                && l <= all_lines.len()
                && !all_lines[l - 1].trim().is_empty()
        })
        .collect();
    if sorted.is_empty() {
        return String::new();
    }
    sorted.sort_unstable();
    sorted.dedup();

    // Cluster nearby lines instead of spanning min..max across the entire file
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for line in sorted {
        let start = line.saturating_sub(context).max(1);
        let end = (line + context).min(all_lines.len());
        if let Some(last) = ranges.last_mut() {
            if start <= last.1 + 2 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        ranges.push((start, end));
    }

    let mut chunks = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        chunks.push(all_lines[s - 1..e].join("\n"));
    }
    chunks.join("\n// ...\n")
}

fn classify_change(
    old_sym: Option<&ExtractedSymbol>,
    new_sym: Option<&ExtractedSymbol>,
) -> (ChangeKind, Vec<String>) {
    match (old_sym, new_sym) {
        (None, Some(n)) => {
            let mut sigs = Vec::new();
            if n.visibility.is_public() {
                sigs.push("new public item".into());
            }
            (ChangeKind::Added, sigs)
        }
        (Some(o), None) => {
            let mut sigs = Vec::new();
            if o.visibility.is_public() {
                sigs.push("removed public item".into());
            }
            (ChangeKind::Deleted, sigs)
        }
        (Some(o), Some(n)) => {
            if o.normalized_body == n.normalized_body {
                return (
                    ChangeKind::FormattingOnly,
                    vec!["whitespace/formatting only".into()],
                );
            }
            let mut sigs = Vec::new();
            if o.visibility != n.visibility {
                sigs.push(format!(
                    "visibility {} -> {}",
                    o.visibility.label(),
                    n.visibility.label()
                ));
            }
            if o.signature != n.signature {
                sigs.push("signature/definition changed".into());
                return (ChangeKind::SignatureChanged, sigs);
            }
            (ChangeKind::Modified, sigs)
        }
        (None, None) => (ChangeKind::Modified, Vec::new()),
    }
}

fn classify_category(
    kind: SymbolKind,
    visibility: Visibility,
    change_kind: ChangeKind,
    is_test: bool,
    is_doc_config: bool,
) -> ImpactCategory {
    if is_doc_config {
        return ImpactCategory::DocsAndConfig;
    }
    if is_test || kind == SymbolKind::Test {
        return ImpactCategory::Tests;
    }
    if kind == SymbolKind::Imports || kind == SymbolKind::Module {
        return ImpactCategory::MechanicalRipple;
    }
    if matches!(change_kind, ChangeKind::FormattingOnly | ChangeKind::Moved) {
        return ImpactCategory::MechanicalRipple;
    }
    if matches!(
        kind,
        SymbolKind::Struct | SymbolKind::Enum | SymbolKind::Trait | SymbolKind::TypeAlias
    ) {
        return ImpactCategory::ApiAndTypes;
    }
    if change_kind == ChangeKind::SignatureChanged {
        return ImpactCategory::ApiAndTypes;
    }
    if visibility.is_public()
        && matches!(change_kind, ChangeKind::Added | ChangeKind::Deleted)
        && matches!(
            kind,
            SymbolKind::Function | SymbolKind::Method | SymbolKind::Const | SymbolKind::Static
        )
    {
        return ImpactCategory::ApiAndTypes;
    }
    ImpactCategory::CoreLogic
}

/// Detects symbols moved across files or containers (same name + high body similarity).
fn detect_moves(items: &mut Vec<DraftItem>) {
    let mut deleted_indices: Vec<usize> = Vec::new();
    let mut added_indices: Vec<usize> = Vec::new();

    for (idx, item) in items.iter().enumerate() {
        if item.kind == SymbolKind::Imports || item.kind == SymbolKind::FileBlock {
            continue;
        }
        match item.change_kind {
            ChangeKind::Deleted if item.normalized_body.len() >= 25 => deleted_indices.push(idx),
            ChangeKind::Added if item.normalized_body.len() >= 25 => added_indices.push(idx),
            _ => {}
        }
    }

    let mut matched_deleted: HashSet<usize> = HashSet::new();
    let mut move_pairs: Vec<(usize, usize, bool)> = Vec::new(); // (added_idx, deleted_idx, exact)

    for &add_idx in &added_indices {
        let add = &items[add_idx];
        let mut best: Option<(usize, f32, bool)> = None;
        for &del_idx in &deleted_indices {
            if matched_deleted.contains(&del_idx) {
                continue;
            }
            let del = &items[del_idx];
            if del.kind != add.kind || del.name != add.name {
                continue;
            }
            if del.normalized_body == add.normalized_body {
                best = Some((del_idx, 1.0, true));
                break;
            }
            let sim = token_jaccard(&del.normalized_body, &add.normalized_body);
            if sim >= 0.80 && best.map(|b| sim > b.1).unwrap_or(true) {
                best = Some((del_idx, sim, false));
            }
        }
        if let Some((del_idx, _sim, exact)) = best {
            matched_deleted.insert(del_idx);
            move_pairs.push((add_idx, del_idx, exact));
        }
    }

    for (add_idx, del_idx, exact) in move_pairs {
        let old_path = items[del_idx].file_path.clone();
        let old_src = items[del_idx].old_source.clone();
        let old_range = items[del_idx].old_line_range;
        let old_sig = items[del_idx].old_signature.clone();

        let add = &mut items[add_idx];
        add.old_file_path = Some(old_path.clone());
        add.old_source = old_src;
        add.old_line_range = old_range;
        add.old_signature = old_sig;
        if exact {
            add.change_kind = ChangeKind::Moved;
            if !add.is_test {
                add.category = ImpactCategory::MechanicalRipple;
            }
            add.signals.push(format!("moved unchanged from {old_path}"));
        } else {
            add.change_kind = ChangeKind::Modified;
            add.signals.push(format!("moved & edited from {old_path}"));
        }
    }

    // Remove matched deleted ghosts so moved items appear once with their real before/after diff!
    let mut idx = 0;
    items.retain(|_| {
        let keep = !matched_deleted.contains(&idx);
        idx += 1;
        keep
    });
}

fn token_jaccard(a: &str, b: &str) -> f32 {
    let set_a: HashSet<&str> = a.split_whitespace().collect();
    let set_b: HashSet<&str> = b.split_whitespace().collect();
    if set_a.is_empty() && set_b.is_empty() {
        return 1.0;
    }
    let inter = set_a.intersection(&set_b).count() as f32;
    let union = set_a.union(&set_b).count() as f32;
    if union == 0.0 {
        0.0
    } else {
        inter / union
    }
}

/// Groups small repetitive call-site edits ("shape classes") across 3+ items into ripples.
fn detect_ripple_groups(items: &mut [ReviewItem]) {
    let mut shape_buckets: HashMap<String, Vec<ItemId>> = HashMap::new();

    for item in items.iter() {
        if item.category != ImpactCategory::CoreLogic {
            continue;
        }
        if item.change_kind != ChangeKind::Modified {
            continue;
        }
        // Only consider compact edits that look like mechanical call-site updates
        if item.additions == 0 || item.deletions == 0 || item.additions + item.deletions > 8 {
            continue;
        }
        if let Some(shape) = extract_ripple_shape(&item.diff_lines) {
            shape_buckets.entry(shape).or_default().push(item.id);
        }
    }

    for (shape, ids) in shape_buckets {
        if ids.len() >= 3 {
            let label = format!("ripple: {shape} ({} sites)", ids.len());
            for id in ids {
                if let Some(item) = items.get_mut(id) {
                    item.ripple_group = Some(label.clone());
                    item.category = ImpactCategory::MechanicalRipple;
                    item.signals.push(label.clone());
                }
            }
        }
    }
}

fn extract_ripple_shape(diff_lines: &[DiffLine]) -> Option<String> {
    let mut added_tokens: HashSet<String> = HashSet::new();
    let mut removed_tokens: HashSet<String> = HashSet::new();

    for line in diff_lines {
        match line.kind {
            DiffLineKind::Added => {
                for tok in tokenize_idents(&line.text) {
                    if tok.len() >= 4 && !is_noisy_ident(&tok) {
                        added_tokens.insert(tok);
                    }
                }
            }
            DiffLineKind::Removed => {
                for tok in tokenize_idents(&line.text) {
                    if tok.len() >= 4 && !is_noisy_ident(&tok) {
                        removed_tokens.insert(tok);
                    }
                }
            }
            DiffLineKind::Context => {}
        }
    }

    // Look for a dominant changed identifier shared across multiple call sites:
    // either a renamed call (`old -> new`) or a shared modified call (`foo(...)`)
    let mut only_added: Vec<String> = added_tokens.difference(&removed_tokens).cloned().collect();
    let mut only_removed: Vec<String> = removed_tokens.difference(&added_tokens).cloned().collect();
    only_added.sort();
    only_removed.sort();

    if only_added.len() == 1 && only_removed.len() == 1 {
        return Some(format!("{} -> {}", only_removed[0], only_added[0]));
    }

    let mut common: Vec<String> = added_tokens.intersection(&removed_tokens).cloned().collect();
    common.sort();
    if common.len() == 1 && only_added.len() <= 2 && only_removed.len() <= 2 {
        return Some(format!("call-site update around `{}`", common[0]));
    }

    None
}

/// Computes line-level + word-level inline diff for a single symbol.
fn compute_symbol_diff(
    old_source: &str,
    new_source: &str,
    old_start_line: usize,
    new_start_line: usize,
) -> (Vec<DiffLine>, usize, usize) {
    let mut lines = Vec::new();
    let mut additions = 0usize;
    let mut deletions = 0usize;

    if old_source.is_empty() && !new_source.is_empty() {
        for (i, text) in new_source.lines().enumerate() {
            additions += 1;
            lines.push(DiffLine {
                kind: DiffLineKind::Added,
                old_line: None,
                new_line: Some(new_start_line + i),
                text: text.to_string(),
                emphasized_spans: Vec::new(),
            });
        }
        return (lines, additions, deletions);
    }

    if new_source.is_empty() && !old_source.is_empty() {
        for (i, text) in old_source.lines().enumerate() {
            deletions += 1;
            lines.push(DiffLine {
                kind: DiffLineKind::Removed,
                old_line: Some(old_start_line + i),
                new_line: None,
                text: text.to_string(),
                emphasized_spans: Vec::new(),
            });
        }
        return (lines, additions, deletions);
    }

    let diff = TextDiff::from_lines(old_source, new_source);
    let mut old_ln = old_start_line;
    let mut new_ln = new_start_line;

    for group in diff.grouped_ops(4) {
        for op in group {
            for change in diff.iter_inline_changes(&op) {
                let mut text = String::new();
                let mut spans = Vec::new();
                for (emphasized, value) in change.iter_strings_lossy() {
                    let clean = value.trim_end_matches(&['\n', '\r'][..]);
                    let start = text.len();
                    text.push_str(clean);
                    let end = text.len();
                    if emphasized && end > start {
                        spans.push((start, end));
                    }
                }
                match change.tag() {
                    ChangeTag::Equal => {
                        lines.push(DiffLine {
                            kind: DiffLineKind::Context,
                            old_line: Some(old_ln),
                            new_line: Some(new_ln),
                            text,
                            emphasized_spans: Vec::new(),
                        });
                        old_ln += 1;
                        new_ln += 1;
                    }
                    ChangeTag::Delete => {
                        deletions += 1;
                        lines.push(DiffLine {
                            kind: DiffLineKind::Removed,
                            old_line: Some(old_ln),
                            new_line: None,
                            text,
                            emphasized_spans: spans,
                        });
                        old_ln += 1;
                    }
                    ChangeTag::Insert => {
                        additions += 1;
                        lines.push(DiffLine {
                            kind: DiffLineKind::Added,
                            old_line: None,
                            new_line: Some(new_ln),
                            text,
                            emphasized_spans: spans,
                        });
                        new_ln += 1;
                    }
                }
            }
        }
    }

    (lines, additions, deletions)
}

/// Builds a directed dependency graph (`from` calls/uses `to`) among changed items.
fn build_dependency_graph(
    items: &mut [ReviewItem],
    item_ast_refs: &[Vec<String>],
) -> Vec<GraphEdge> {
    // Map symbol names -> candidate target ItemIds
    let mut by_name: HashMap<String, Vec<ItemId>> = HashMap::new();
    for item in items.iter() {
        if matches!(item.kind, SymbolKind::Imports | SymbolKind::FileBlock | SymbolKind::Impl) {
            continue;
        }
        if item.name.len() >= 3 && !is_noisy_ident(&item.name) {
            by_name.entry(item.name.clone()).or_default().push(item.id);
        }
    }

    // Combine full AST-extracted references with identifiers appearing in the diff
    let item_refs: Vec<(ItemId, String, Option<String>, Vec<String>)> = items
        .iter()
        .map(|item| {
            let mut refs = item_ast_refs.get(item.id).cloned().unwrap_or_default();
            if let Some(c) = &item.container {
                for tok in tokenize_idents(c) {
                    if tok.len() >= 3 && !is_noisy_ident(&tok) {
                        refs.push(tok);
                    }
                }
            }
            for dl in &item.diff_lines {
                if dl.kind != DiffLineKind::Removed {
                    for tok in tokenize_idents(&dl.text) {
                        if tok.len() >= 3 && !is_noisy_ident(&tok) {
                            refs.push(tok);
                        }
                    }
                }
            }
            let mut seen = HashSet::new();
            refs.retain(|r| r != &item.name && seen.insert(r.clone()));
            (
                item.id,
                item.crate_name.clone(),
                item.container.clone(),
                refs,
            )
        })
        .collect();

    let mut edges: Vec<GraphEdge> = Vec::new();
    let mut edge_set: HashSet<(ItemId, ItemId)> = HashSet::new();

    for (from_id, from_crate, from_container, refs) in item_refs {
        for sym_ref in refs {
            let Some(candidates) = by_name.get(&sym_ref) else {
                continue;
            };
            // Skip overly ambiguous names that appear in >4 unrelated places unless same container/crate narrows it
            let resolved: Vec<ItemId> = if candidates.len() == 1 {
                candidates.clone()
            } else {
                let same_container: Vec<ItemId> = candidates
                    .iter()
                    .copied()
                    .filter(|&cid| cid != from_id && items[cid].container == from_container)
                    .collect();
                if !same_container.is_empty() && same_container.len() <= 2 {
                    same_container
                } else {
                    let same_crate: Vec<ItemId> = candidates
                        .iter()
                        .copied()
                        .filter(|&cid| cid != from_id && items[cid].crate_name == from_crate)
                        .collect();
                    if !same_crate.is_empty() && same_crate.len() <= 2 {
                        same_crate
                    } else {
                        Vec::new()
                    }
                }
            };

            for to_id in resolved {
                if to_id == from_id {
                    continue;
                }
                if edge_set.insert((from_id, to_id)) {
                    edges.push(GraphEdge {
                        from: from_id,
                        to: to_id,
                        via_symbol: sym_ref.clone(),
                    });
                }
            }
        }
    }

    for e in &edges {
        items[e.from].callees.push(e.to);
        items[e.to].callers.push(e.from);
    }

    for item in items.iter_mut() {
        item.callees.sort_unstable();
        item.callees.dedup();
        item.callers.sort_unstable();
        item.callers.dedup();
    }

    edges
}

/// Scans unchanged `.rs` files in the repository for references to high-impact changed symbols.
fn scan_unchanged_blast_radius(
    repo_root: &Path,
    changed_paths: &HashSet<String>,
    items: &mut [ReviewItem],
    max_refs_per_item: usize,
) {
    // Select candidate symbols worth blast-radius lookup:
    // ONLY public or pub(crate) symbols (private symbols cannot be referenced across files in Rust!)
    let mut name_to_items: HashMap<String, Vec<ItemId>> = HashMap::new();
    for item in items.iter() {
        if !matches!(item.visibility, Visibility::Public | Visibility::Crate) {
            continue;
        }
        if item.category == ImpactCategory::Tests {
            continue;
        }
        let interesting = matches!(
            item.change_kind,
            ChangeKind::SignatureChanged | ChangeKind::Deleted
        ) || (item.category == ImpactCategory::ApiAndTypes
            && matches!(
                item.kind,
                SymbolKind::Struct | SymbolKind::Enum | SymbolKind::Trait
            )
            && item.change_kind != ChangeKind::Added);

        if !interesting {
            continue;
        }
        if item.name.len() < 4 || is_noisy_ident(&item.name) {
            continue;
        }
        name_to_items
            .entry(item.name.clone())
            .or_default()
            .push(item.id);
    }

    if name_to_items.is_empty() {
        return;
    }

    let registry = LanguageRegistry::default_registry();
    let mut files_scanned = 0usize;
    let max_files_to_scan = 2500usize;

    let walker = WalkBuilder::new(repo_root)
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .build();

    for entry in walker.flatten() {
        if files_scanned >= max_files_to_scan {
            break;
        }
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let Ok(rel) = path.strip_prefix(repo_root) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if changed_paths.contains(&rel_str) {
            continue;
        }

        files_scanned += 1;
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };

        let (crate_name, _) = registry.adapter_for(&rel_str).infer_crate_and_module(&rel_str);
        for (idx, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            let code_only = strip_comments_and_strings(line);
            for tok in tokenize_idents(&code_only) {
                let Some(target_ids) = name_to_items.get(&tok) else {
                    continue;
                };
                for &id in target_ids {
                    // pub(crate) items can only be called from within the same crate
                    if items[id].visibility == Visibility::Crate
                        && items[id].crate_name != crate_name
                    {
                        continue;
                    }
                    if items[id].unchanged_callers.len() >= max_refs_per_item {
                        continue;
                    }
                    if items[id]
                        .unchanged_callers
                        .last()
                        .map(|r| r.file_path == rel_str && r.line == idx + 1)
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    items[id].unchanged_callers.push(BlastRadiusRef {
                        file_path: rel_str.clone(),
                        line: idx + 1,
                        snippet: truncate_snippet(trimmed, 120),
                        crate_name: Some(crate_name.clone()),
                    });
                }
            }
        }
    }
}

/// Strips inline `//` comments and double-quoted string literals from a single Rust line
/// so blast-radius identifier scanning doesn't match prose inside strings or comments.
fn strip_comments_and_strings(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    let mut in_string = false;

    while i < chars.len() {
        let ch = chars[i];
        if in_string {
            if ch == '\\' {
                i += 2;
                continue;
            }
            if ch == '"' {
                in_string = false;
            }
            out.push(' ');
            i += 1;
            continue;
        }
        if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            break;
        }
        if ch == '"' {
            in_string = true;
            out.push(' ');
            i += 1;
            continue;
        }
        out.push(ch);
        i += 1;
    }

    out
}

fn truncate_snippet(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Computes a deterministic guided reading order:
/// 1. Category priority (API & Types -> Core Logic -> Mechanical -> Tests -> Docs/Config)
/// 2. Within API & Types: foundational types/traits first, then higher blast-radius / fan-in
/// 3. Within Core Logic: entry-points & high-connectivity items first, keeping same container grouped
fn compute_reading_order(items: &mut [ReviewItem]) -> Vec<ItemId> {
    let mut order: Vec<ItemId> = (0..items.len()).collect();

    order.sort_by(|&a_id, &b_id| {
        let a = &items[a_id];
        let b = &items[b_id];

        a.category
            .cmp(&b.category)
            .then_with(|| kind_priority(a.kind).cmp(&kind_priority(b.kind)))
            .then_with(|| {
                let score_a = importance_score(a);
                let score_b = importance_score(b);
                score_b.cmp(&score_a)
            })
            .then_with(|| a.crate_name.cmp(&b.crate_name))
            .then_with(|| a.file_path.cmp(&b.file_path))
            .then_with(|| a.new_line_range.cmp(&b.new_line_range))
    });

    for (rank, &id) in order.iter().enumerate() {
        items[id].reading_rank = rank;
    }

    order
}

fn kind_priority(kind: SymbolKind) -> u8 {
    match kind {
        SymbolKind::Trait => 0,
        SymbolKind::Struct | SymbolKind::Enum => 1,
        SymbolKind::TypeAlias => 2,
        SymbolKind::Function | SymbolKind::Method => 3,
        SymbolKind::Impl => 4,
        SymbolKind::Const | SymbolKind::Static | SymbolKind::Macro => 5,
        SymbolKind::Test => 6,
        SymbolKind::Module | SymbolKind::Imports | SymbolKind::FileBlock => 7,
    }
}

fn importance_score(item: &ReviewItem) -> usize {
    let mut score = 0usize;
    if item.visibility.is_public() {
        score += 30;
    }
    if item.change_kind == ChangeKind::SignatureChanged {
        score += 25;
    }
    score += item.callers.len() * 12;
    score += item.unchanged_callers.len() * 8;
    score += item.callees.len() * 4;
    score += (item.additions + item.deletions).min(80) / 4;
    score
}

fn compute_stats(total_files: usize, items: &[ReviewItem]) -> MapStats {
    let mut by_category: BTreeMap<String, usize> = BTreeMap::new();
    let mut crates: BTreeSet<String> = BTreeSet::new();
    let mut total_additions = 0;
    let mut total_deletions = 0;
    let mut unchanged_caller_hits = 0;

    for item in items {
        *by_category
            .entry(item.category.title().to_string())
            .or_insert(0) += 1;
        crates.insert(item.crate_name.clone());
        total_additions += item.additions;
        total_deletions += item.deletions;
        unchanged_caller_hits += item.unchanged_callers.len();
    }

    MapStats {
        total_files,
        total_items: items.len(),
        total_additions,
        total_deletions,
        by_category,
        crates_touched: crates.into_iter().collect(),
        unchanged_caller_hits,
    }
}

/// Fast ASCII Rust identifier tokenizer (avoids regex overhead).
pub fn tokenize_idents(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(text[start..i].to_string());
        } else {
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FileStatus, RawHunk};
    use std::path::PathBuf;

    #[test]
    fn classifies_signature_change_vs_body_change_and_links_graph() {
        let old_src = r#"
pub struct ChunkData {
    pub id: u64,
}

pub fn write_chunk(data: &ChunkData) -> bool {
    encode_chunk(data)
}

fn encode_chunk(data: &ChunkData) -> bool {
    data.id > 0
}
"#;
        let new_src = r#"
pub struct ChunkData {
    pub id: u64,
    pub revision: u32,
}

pub fn write_chunk(data: &ChunkData, force: bool) -> bool {
    if force {
        return encode_chunk(data);
    }
    false
}

fn encode_chunk(data: &ChunkData) -> bool {
    data.id > 0 && data.revision > 0
}
"#;
        let file = RawFileDiff {
            old_path: Some("steel-core/src/storage.rs".into()),
            new_path: Some("steel-core/src/storage.rs".into()),
            status: FileStatus::Modified,
            old_content: Some(old_src.into()),
            new_content: Some(new_src.into()),
            is_binary: false,
            hunks: vec![RawHunk {
                old_start: 1,
                old_count: 12,
                new_start: 1,
                new_count: 16,
                added_lines: vec![4, 7, 8, 9, 10, 11, 15],
                removed_lines: vec![6, 7, 11],
            }],
        };

        let target = DiffTarget {
            repo_root: PathBuf::from("."),
            spec: "test".into(),
            base_ref: None,
            head_ref: None,
            title: "test".into(),
        };

        let map = analyze_diff(
            target,
            &[file],
            &AnalyzeOptions {
                scan_blast_radius: false,
                max_blast_refs_per_item: 5,
            },
        );

        let chunk = map.items.iter().find(|i| i.name == "ChunkData").unwrap();
        let write = map.items.iter().find(|i| i.name == "write_chunk").unwrap();
        let encode = map.items.iter().find(|i| i.name == "encode_chunk").unwrap();

        assert_eq!(chunk.category, ImpactCategory::ApiAndTypes);
        assert_eq!(write.change_kind, ChangeKind::SignatureChanged);
        assert_eq!(write.category, ImpactCategory::ApiAndTypes);
        assert_eq!(encode.change_kind, ChangeKind::Modified);
        assert_eq!(encode.category, ImpactCategory::CoreLogic);

        // write_chunk calls encode_chunk and references ChunkData
        assert!(write.callees.contains(&encode.id));
        assert!(write.callees.contains(&chunk.id));
        assert!(encode.callers.contains(&write.id));
        assert!(chunk.reading_rank < encode.reading_rank);
    }

    #[test]
    fn detects_moved_symbol_across_files() {
        let fn_src = r#"pub fn serialize_entity(id: u64, x: f64, y: f64) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&id.to_le_bytes());
    buf.extend_from_slice(&x.to_le_bytes());
    buf.extend_from_slice(&y.to_le_bytes());
    buf
}
"#;
        let files = vec![
            RawFileDiff {
                old_path: Some("steel-core/src/old_mod.rs".into()),
                new_path: Some("steel-core/src/old_mod.rs".into()),
                status: FileStatus::Modified,
                old_content: Some(fn_src.into()),
                new_content: Some(String::new()),
                is_binary: false,
                hunks: vec![RawHunk {
                    old_start: 1,
                    old_count: 7,
                    new_start: 0,
                    new_count: 0,
                    added_lines: vec![],
                    removed_lines: (1..=7).collect(),
                }],
            },
            RawFileDiff {
                old_path: None,
                new_path: Some("steel-core/src/new_mod.rs".into()),
                status: FileStatus::Added,
                old_content: None,
                new_content: Some(fn_src.into()),
                is_binary: false,
                hunks: vec![RawHunk {
                    old_start: 0,
                    old_count: 0,
                    new_start: 1,
                    new_count: 7,
                    added_lines: (1..=7).collect(),
                    removed_lines: vec![],
                }],
            },
        ];

        let target = DiffTarget {
            repo_root: PathBuf::from("."),
            spec: "move-test".into(),
            base_ref: None,
            head_ref: None,
            title: "move-test".into(),
        };

        let map = analyze_diff(
            target,
            &files,
            &AnalyzeOptions {
                scan_blast_radius: false,
                max_blast_refs_per_item: 5,
            },
        );

        assert_eq!(map.items.len(), 1);
        assert_eq!(map.items[0].change_kind, ChangeKind::Moved);
        assert_eq!(map.items[0].category, ImpactCategory::MechanicalRipple);
        assert_eq!(
            map.items[0].old_file_path.as_deref(),
            Some("steel-core/src/old_mod.rs")
        );
    }
}
