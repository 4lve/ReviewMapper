use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use similar::{ChangeTag, TextDiff};

use crate::git::git_grep_rust_symbols;
use crate::lang::rust::is_noisy_ident;
use crate::lang::{LanguageRegistry, normalize_whitespace};
use crate::model::{
    BlastRadiusRef, ChangeKind, DeterministicChapter, DiffLine, DiffLineKind, DiffTarget,
    ExtractedSymbol, FileStatus, GraphEdge, HazardChip, HazardKind, ImpactCategory, ItemId,
    MapStats, RawFileDiff, ReviewItem, ReviewMap, SymbolKind, Visibility,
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
    let mut git_additions = 0usize;
    let mut git_deletions = 0usize;

    for file in files {
        if let Some(p) = &file.new_path {
            changed_paths.insert(p.clone());
        }
        if let Some(p) = &file.old_path {
            changed_paths.insert(p.clone());
        }
        for h in &file.hunks {
            git_additions += h.added_lines.len();
            git_deletions += h.removed_lines.len();
        }
        if file.is_binary {
            continue;
        }
        extract_file_items(&registry, file, &mut draft_items);
    }

    // Cross-file / cross-container move & same-body rename detection
    detect_moves(&mut draft_items);

    // Build ReviewItems while preserving clean AST-extracted references & impl target metadata
    let mut item_meta: Vec<GraphInputMeta> = Vec::with_capacity(draft_items.len());
    let mut items: Vec<ReviewItem> = draft_items
        .into_iter()
        .enumerate()
        .map(|(id, d)| {
            item_meta.push(GraphInputMeta {
                references: d.references.clone(),
                impl_target_type: d.impl_target_type.clone(),
            });
            d.into_review_item(id)
        })
        .collect();

    // Detect exact repetitive mechanical call-site ripples
    detect_ripple_groups(&mut items);

    // Build clean AST-based dependency graph + test coverage links
    let edges = build_dependency_graph(&mut items, &item_meta);

    // Revision-exact blast-radius scan at `head_ref` via `git grep`
    if opts.scan_blast_radius {
        scan_unchanged_blast_radius(&target, &changed_paths, &mut items, opts.max_blast_refs_per_item);
    }

    // Compute guided reading order (container-aware + dependency-aware)
    let reading_order = compute_reading_order(&mut items);

    // Build deterministic connected-component chapters (work with zero AI!)
    let deterministic_chapters = build_deterministic_chapters(&items, &edges);

    // Compute stats (including true git numstat totals)
    let stats = compute_stats(files.len(), git_additions, git_deletions, &items);

    ReviewMap {
        target,
        items,
        edges,
        deterministic_chapters,
        reading_order,
        stats,
    }
}

struct GraphInputMeta {
    references: Vec<String>,
    impl_target_type: Option<String>,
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
    code_tokens: String,
    references: Vec<String>,
    impl_target_type: Option<String>,
    signals: Vec<String>,
    is_test: bool,
    is_doc_config: bool,
    is_dep_manifest: bool,
}

impl DraftItem {
    fn into_review_item(self, id: ItemId) -> ReviewItem {
        let old_start = self.old_line_range.map(|(s, _)| s).unwrap_or(1);
        let new_start = self.new_line_range.map(|(s, _)| s).unwrap_or(1);

        let (diff_lines, full_diff_lines, additions, deletions) =
            compute_symbol_diff(&self.old_source, &self.new_source, old_start, new_start);

        let qualified_name = match &self.container {
            Some(c) if !c.is_empty() => {
                if !self.module_path.is_empty() && self.module_path != self.file_path {
                    format!("{}::{}::{}::{}", self.crate_name, self.module_path, c, self.name)
                } else {
                    format!("{}::{}::{}", self.crate_name, c, self.name)
                }
            }
            _ if !self.module_path.is_empty() && self.module_path != self.file_path => {
                format!("{}::{}::{}", self.crate_name, self.module_path, self.name)
            }
            _ => format!("{}::{}", self.crate_name, self.name),
        };

        let review_key = compute_review_key(
            &self.file_path,
            &qualified_name,
            &self.old_source,
            &self.new_source,
        );

        let hazards = detect_hazards(
            &self.file_path,
            self.is_test,
            self.is_dep_manifest,
            &diff_lines,
        );

        ReviewItem {
            id,
            review_key,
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
            full_diff_lines,
            ripple_group: None,
            signals: self.signals,
            hazards,
            callees: Vec::new(),
            callers: Vec::new(),
            covering_tests: Vec::new(),
            unchanged_callers: Vec::new(),
            reading_rank: id,
        }
    }
}

fn compute_review_key(path: &str, qualified: &str, old_src: &str, new_src: &str) -> String {
    // Stable FNV-1a 64-bit hash (zero extra crate deps, deterministic across runs)
    let mut h: u64 = 0xcbf29ce484222325;
    for chunk in [path.as_bytes(), b"\0", qualified.as_bytes(), b"\0", old_src.as_bytes(), b"\0", new_src.as_bytes()] {
        for &b in chunk {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    format!("{path}::{qualified}::{h:016x}")
}

fn extract_file_items(
    registry: &LanguageRegistry,
    file: &RawFileDiff,
    out: &mut Vec<DraftItem>,
) {
    let display_path = file.display_path().to_string();
    let adapter = registry.adapter_for(&display_path);
    let (crate_name, module_path) = adapter.infer_crate_and_module(&display_path);
    let is_dep_manifest = adapter.is_dependency_manifest(&display_path);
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

    // Pure file rename or empty added/deleted file with zero diff hunks
    if old_lines_changed.is_empty() && new_lines_changed.is_empty() {
        let name = display_path
            .rsplit('/')
            .next()
            .unwrap_or(&display_path)
            .to_string();
        let (change_kind, signal) = match file.status {
            FileStatus::Added => (ChangeKind::Added, "empty new file"),
            FileStatus::Deleted => (ChangeKind::Deleted, "empty deleted file"),
            FileStatus::Renamed if file.old_path != file.new_path => {
                (ChangeKind::Moved, "renamed file without content changes")
            }
            _ => return,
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
            category: if is_dep_manifest {
                ImpactCategory::ApiAndTypes
            } else if is_doc_config {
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
            code_tokens: String::new(),
            references: Vec::new(),
            impl_target_type: None,
            signals: vec![signal.into()],
            is_test: false,
            is_doc_config,
            is_dep_manifest,
        });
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
        let change_kind = match file.status {
            FileStatus::Added => ChangeKind::Added,
            FileStatus::Deleted => ChangeKind::Deleted,
            _ => ChangeKind::Modified,
        };
        let norm = normalize_whitespace(&new_src);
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
            category: if is_dep_manifest {
                ImpactCategory::ApiAndTypes
            } else if is_doc_config {
                ImpactCategory::DocsAndConfig
            } else {
                ImpactCategory::CoreLogic
            },
            old_line_range: (old_count > 0).then_some((1, old_count)),
            new_line_range: (new_count > 0).then_some((1, new_count)),
            old_signature: None,
            new_signature: None,
            old_source: old_src,
            new_source: new_src,
            code_tokens: norm,
            references: Vec::new(),
            impl_target_type: None,
            signals: Vec::new(),
            is_test: false,
            is_doc_config,
            is_dep_manifest,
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

    // Pre-mark ALL symbol line ranges & structural closing braces as covered even if untouched,
    // so unchanged sibling closing braces never trigger false `(top-level)` leftovers.
    for s in &old_syms {
        for &l in &s.extra_covered_lines {
            covered_old_lines.insert(l);
        }
    }
    for s in &new_syms {
        for &l in &s.extra_covered_lines {
            covered_new_lines.insert(l);
        }
    }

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

        if let Some(o) = old_sym {
            if o.source == new_sym.source {
                for line in new_sym.line_range.clone() {
                    covered_new_lines.insert(line);
                }
                for line in o.line_range.clone() {
                    covered_old_lines.insert(line);
                }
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
            is_dep_manifest,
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
            code_tokens: new_sym.code_tokens.clone(),
            references: new_sym.references.clone(),
            impl_target_type: new_sym.impl_target_type.clone(),
            signals,
            is_test: new_sym.is_test,
            is_doc_config,
            is_dep_manifest,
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
            is_dep_manifest,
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
            code_tokens: old_sym.code_tokens.clone(),
            references: old_sym.references.clone(),
            impl_target_type: old_sym.impl_target_type.clone(),
            signals,
            is_test: old_sym.is_test,
            is_doc_config,
            is_dep_manifest,
        });
    }

    // Capture genuinely uncovered non-trivial top-level lines (like `#![allow(...)]` or `//!` module docs)
    // as tight per-region items with EXACT line numbers (never spanning across the file!).
    let leftover_old = filter_meaningful_leftover(file.old_content.as_deref(), &old_lines_changed, &covered_old_lines);
    let leftover_new = filter_meaningful_leftover(file.new_content.as_deref(), &new_lines_changed, &covered_new_lines);

    if !leftover_old.is_empty() || !leftover_new.is_empty() {
        let old_clusters = cluster_lines(&leftover_old, 4);
        let new_clusters = cluster_lines(&leftover_new, 4);
        let max_regions = old_clusters.len().max(new_clusters.len());
        let file_name = display_path
            .rsplit('/')
            .next()
            .unwrap_or(&display_path)
            .to_string();

        for idx in 0..max_regions {
            let oc = old_clusters.get(idx).copied();
            let nc = new_clusters.get(idx).copied();
            let old_excerpt = oc
                .and_then(|(s, e)| slice_lines(file.old_content.as_deref(), s, e))
                .unwrap_or_default();
            let new_excerpt = nc
                .and_then(|(s, e)| slice_lines(file.new_content.as_deref(), s, e))
                .unwrap_or_default();

            if old_excerpt.is_empty() && new_excerpt.is_empty() {
                continue;
            }
            let norm = normalize_whitespace(&new_excerpt);
            let region_name = if max_regions == 1 {
                format!("{file_name} (top-level)")
            } else {
                let ln = nc.or(oc).map(|(s, _)| s).unwrap_or(1);
                format!("{file_name} (top-level L{ln})")
            };

            out.push(DraftItem {
                file_path: display_path.clone(),
                old_file_path: file.old_path.clone(),
                crate_name: crate_name.clone(),
                module_path: module_path.clone(),
                name: region_name,
                container: None,
                kind: SymbolKind::FileBlock,
                visibility: Visibility::Unknown,
                change_kind: if old_excerpt.is_empty() {
                    ChangeKind::Added
                } else if new_excerpt.is_empty() {
                    ChangeKind::Deleted
                } else {
                    ChangeKind::Modified
                },
                category: if is_dep_manifest {
                    ImpactCategory::ApiAndTypes
                } else if is_doc_config {
                    ImpactCategory::DocsAndConfig
                } else {
                    ImpactCategory::MechanicalRipple
                },
                old_line_range: oc,
                new_line_range: nc,
                old_signature: None,
                new_signature: None,
                old_source: old_excerpt,
                new_source: new_excerpt,
                code_tokens: norm,
                references: Vec::new(),
                impl_target_type: None,
                signals: vec!["top-level attributes/comments".into()],
                is_test: false,
                is_doc_config,
                is_dep_manifest,
            });
        }
    }
}

fn filter_meaningful_leftover(
    content: Option<&str>,
    changed: &HashSet<usize>,
    covered: &HashSet<usize>,
) -> Vec<usize> {
    let Some(content) = content else {
        return Vec::new();
    };
    let all: Vec<&str> = content.lines().collect();
    let mut lines: Vec<usize> = changed
        .iter()
        .copied()
        .filter(|&l| {
            if covered.contains(&l) || l == 0 || l > all.len() {
                return false;
            }
            let t = all[l - 1].trim();
            // Skip pure blank lines and lone punctuation braces
            !t.is_empty() && t != "}" && t != "{" && t != ";"
        })
        .collect();
    lines.sort_unstable();
    lines
}

fn cluster_lines(sorted_lines: &[usize], gap: usize) -> Vec<(usize, usize)> {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for &ln in sorted_lines {
        if let Some(last) = ranges.last_mut() {
            if ln <= last.1 + gap {
                last.1 = last.1.max(ln);
                continue;
            }
        }
        ranges.push((ln, ln));
    }
    ranges
}

fn slice_lines(content: Option<&str>, start: usize, end: usize) -> Option<String> {
    let all: Vec<&str> = content?.lines().collect();
    if all.is_empty() || start == 0 || start > all.len() {
        return None;
    }
    let e = end.min(all.len());
    Some(all[start - 1..e].join("\n"))
}

fn overlaps_lines(range: &std::ops::Range<usize>, changed: &HashSet<usize>) -> bool {
    changed.iter().any(|l| range.contains(l))
}

fn classify_change(
    old_sym: Option<&ExtractedSymbol>,
    new_sym: Option<&ExtractedSymbol>,
) -> (ChangeKind, Vec<String>) {
    match (old_sym, new_sym) {
        (None, Some(n)) => {
            let mut sigs = Vec::new();
            if n.visibility.is_public() && !n.is_test {
                sigs.push("new public item".into());
            }
            (ChangeKind::Added, sigs)
        }
        (Some(o), None) => {
            let mut sigs = Vec::new();
            if o.visibility.is_public() && !o.is_test {
                sigs.push("removed public item".into());
            }
            (ChangeKind::Deleted, sigs)
        }
        (Some(o), Some(n)) => {
            // AST token-level comparison accurately catches rustfmt reflows AND doc/comment-only edits!
            if !o.code_tokens.is_empty() && o.code_tokens == n.code_tokens {
                if o.normalized_body == n.normalized_body {
                    return (
                        ChangeKind::FormattingOnly,
                        vec!["formatting/whitespace only".into()],
                    );
                }
                return (
                    ChangeKind::CommentsOnly,
                    vec!["comments/docs only".into()],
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
    is_dep_manifest: bool,
) -> ImpactCategory {
    if is_dep_manifest {
        return ImpactCategory::ApiAndTypes;
    }
    if is_doc_config {
        return ImpactCategory::DocsAndConfig;
    }
    if is_test || kind == SymbolKind::Test {
        return ImpactCategory::Tests;
    }
    if kind == SymbolKind::ReExport {
        return ImpactCategory::ApiAndTypes;
    }
    if kind == SymbolKind::Module {
        return if visibility.is_public() {
            ImpactCategory::ApiAndTypes
        } else {
            ImpactCategory::MechanicalRipple
        };
    }
    if kind == SymbolKind::Imports || kind == SymbolKind::Impl {
        return ImpactCategory::MechanicalRipple;
    }
    if matches!(
        change_kind,
        ChangeKind::FormattingOnly | ChangeKind::Moved | ChangeKind::CommentsOnly
    ) {
        return ImpactCategory::MechanicalRipple;
    }
    if matches!(
        kind,
        SymbolKind::Struct
            | SymbolKind::Enum
            | SymbolKind::Union
            | SymbolKind::Trait
            | SymbolKind::TypeAlias
    ) {
        return ImpactCategory::ApiAndTypes;
    }
    // Only public / pub(crate) signature changes belong in API & Types; private fn signature edits are CoreLogic
    if change_kind == ChangeKind::SignatureChanged
        && matches!(visibility, Visibility::Public | Visibility::Crate)
    {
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

/// Detects symbols moved across files/containers (same name + high similarity) OR renamed with identical body.
fn detect_moves(items: &mut Vec<DraftItem>) {
    let mut deleted_indices: Vec<usize> = Vec::new();
    let mut added_indices: Vec<usize> = Vec::new();

    for (idx, item) in items.iter().enumerate() {
        if item.kind == SymbolKind::Imports || item.kind == SymbolKind::FileBlock {
            continue;
        }
        match item.change_kind {
            ChangeKind::Deleted if item.code_tokens.len() >= 25 => deleted_indices.push(idx),
            ChangeKind::Added if item.code_tokens.len() >= 25 => added_indices.push(idx),
            _ => {}
        }
    }

    let mut matched_deleted: HashSet<usize> = HashSet::new();
    let mut move_pairs: Vec<(usize, usize, bool, bool)> = Vec::new(); // (add, del, exact, renamed)

    for &add_idx in &added_indices {
        let add = &items[add_idx];
        let mut best: Option<(usize, f32, bool, bool)> = None;
        for &del_idx in &deleted_indices {
            if matched_deleted.contains(&del_idx) {
                continue;
            }
            let del = &items[del_idx];
            if !kinds_move_compatible(del.kind, add.kind) {
                continue;
            }
            if del.name == add.name {
                if del.code_tokens == add.code_tokens {
                    best = Some((del_idx, 1.0, true, false));
                    break;
                }
                let sim = token_jaccard(&del.code_tokens, &add.code_tokens);
                if sim >= 0.78 && best.map(|b| sim > b.1).unwrap_or(true) {
                    best = Some((del_idx, sim, false, false));
                }
            } else if del.code_tokens.len() >= 45 {
                // Detect identical-body renames (strip first signature line when comparing body)
                let del_body = body_after_brace(&del.code_tokens);
                let add_body = body_after_brace(&add.code_tokens);
                if del_body.len() >= 40 && del_body == add_body {
                    best = Some((del_idx, 0.99, true, true));
                }
            }
        }
        if let Some((del_idx, _sim, exact, renamed)) = best {
            matched_deleted.insert(del_idx);
            move_pairs.push((add_idx, del_idx, exact, renamed));
        }
    }

    for (add_idx, del_idx, exact, renamed) in move_pairs {
        let old_path = items[del_idx].file_path.clone();
        let old_name = items[del_idx].name.clone();
        let old_src = items[del_idx].old_source.clone();
        let old_range = items[del_idx].old_line_range;
        let old_sig = items[del_idx].old_signature.clone();

        let add = &mut items[add_idx];
        add.old_file_path = Some(old_path.clone());
        add.old_source = old_src;
        add.old_line_range = old_range;
        add.old_signature = old_sig.clone();

        // Clear stale "new public item" signal before re-evaluating
        add.signals.retain(|s| s != "new public item");

        if exact && !renamed {
            add.change_kind = ChangeKind::Moved;
            add.signals.push(format!("moved unchanged from {old_path}"));
        } else if renamed {
            add.change_kind = ChangeKind::Moved;
            add.signals
                .push(format!("renamed from `{old_name}` ({old_path}) with identical body"));
        } else {
            let sig_changed = old_sig.as_deref() != add.new_signature.as_deref();
            add.change_kind = if sig_changed {
                ChangeKind::SignatureChanged
            } else {
                ChangeKind::Modified
            };
            add.signals.push(format!("moved & edited from {old_path}"));
        }

        // Reclassify category cleanly after move pairing
        add.category = classify_category(
            add.kind,
            add.visibility,
            add.change_kind,
            add.is_test,
            add.is_doc_config,
            add.is_dep_manifest,
        );
    }

    let mut idx = 0;
    items.retain(|_| {
        let keep = !matched_deleted.contains(&idx);
        idx += 1;
        keep
    });
}

fn kinds_move_compatible(a: SymbolKind, b: SymbolKind) -> bool {
    a == b
        || matches!(
            (a, b),
            (SymbolKind::Function, SymbolKind::Method) | (SymbolKind::Method, SymbolKind::Function)
        )
}

fn body_after_brace(code_tokens: &str) -> &str {
    code_tokens
        .find('{')
        .map(|i| &code_tokens[i..])
        .unwrap_or("")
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

/// Groups strictly identical mechanical rename/call-site ripples (`old_ident -> new_ident`)
/// across 3+ small modified items so unrelated logic edits are NEVER falsely demoted.
fn detect_ripple_groups(items: &mut [ReviewItem]) {
    let mut shape_buckets: HashMap<String, Vec<ItemId>> = HashMap::new();

    for item in items.iter() {
        if item.category != ImpactCategory::CoreLogic || item.change_kind != ChangeKind::Modified {
            continue;
        }
        if item.additions == 0 || item.deletions == 0 || item.additions + item.deletions > 6 {
            continue;
        }
        if !item.hazards.is_empty() {
            continue;
        }
        if let Some(shape) = extract_exact_ripple_shape(&item.diff_lines) {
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

fn extract_exact_ripple_shape(diff_lines: &[DiffLine]) -> Option<String> {
    let mut added_tokens: HashSet<String> = HashSet::new();
    let mut removed_tokens: HashSet<String> = HashSet::new();

    for line in diff_lines {
        match line.kind {
            DiffLineKind::Added => {
                let code = strip_comments_and_strings(&line.text);
                for tok in tokenize_idents(&code) {
                    if tok.len() >= 3 && !is_noisy_ident(&tok) {
                        added_tokens.insert(tok);
                    }
                }
            }
            DiffLineKind::Removed => {
                let code = strip_comments_and_strings(&line.text);
                for tok in tokenize_idents(&code) {
                    if tok.len() >= 3 && !is_noisy_ident(&tok) {
                        removed_tokens.insert(tok);
                    }
                }
            }
            DiffLineKind::Context | DiffLineKind::Separator => {}
        }
    }

    let mut only_added: Vec<String> = added_tokens.difference(&removed_tokens).cloned().collect();
    let mut only_removed: Vec<String> = removed_tokens.difference(&added_tokens).cloned().collect();
    only_added.sort();
    only_removed.sort();

    // Only group exact 1-to-1 identifier replacement ripples (e.g. `inner -> core`)
    if only_added.len() == 1 && only_removed.len() == 1 {
        return Some(format!("{} -> {}", only_removed[0], only_added[0]));
    }

    None
}

/// Detects deterministic Rust hazard signals directly from added lines (zero AI, exact evidence lines).
fn detect_hazards(
    file_path: &str,
    is_test: bool,
    is_dep_manifest: bool,
    diff_lines: &[DiffLine],
) -> Vec<HazardChip> {
    let mut chips: Vec<HazardChip> = Vec::new();
    let mut seen_kinds: HashSet<HazardKind> = HashSet::new();

    if is_dep_manifest {
        for dl in diff_lines {
            if dl.kind == DiffLineKind::Added {
                let t = dl.text.trim();
                if !t.is_empty() && !t.starts_with('#') && t.contains('=') {
                    chips.push(HazardChip {
                        kind: HazardKind::DependencyChange,
                        line: dl.new_line,
                        detail: truncate_snippet(t, 60),
                    });
                    break;
                }
            }
        }
        return chips;
    }

    if is_test || !file_path.ends_with(".rs") {
        return chips;
    }

    let mut record = |kind: HazardKind, line: Option<usize>, detail: &str| {
        if seen_kinds.insert(kind) {
            chips.push(HazardChip {
                kind,
                line,
                detail: detail.to_string(),
            });
        }
    };

    for dl in diff_lines {
        if dl.kind != DiffLineKind::Added {
            continue;
        }
        let trimmed = dl.text.trim();
        if trimmed.starts_with("//")
            || trimmed.starts_with("use ")
            || trimmed.starts_with("pub use ")
            || trimmed.starts_with("pub(") && trimmed.contains(" use ")
        {
            continue;
        }

        if trimmed.contains("#[allow(") || trimmed.contains("#![allow(") {
            record(HazardKind::LintAllow, dl.new_line, "added #[allow(...)]");
        }

        let code = strip_comments_and_strings(&dl.text);

        if contains_word(&code, "unsafe") {
            record(HazardKind::Unsafe, dl.new_line, "added `unsafe`");
        }

        for pat in [".unwrap()", ".expect(", "panic!(", "todo!(", "unimplemented!("] {
            if code.contains(pat) {
                record(HazardKind::PanicPath, dl.new_line, &format!("added `{pat}`"));
                break;
            }
        }

        if code.contains(".ok();")
            || (code.contains("let _ =") && code.contains('('))
        {
            record(
                HazardKind::ErrorSwallowed,
                dl.new_line,
                "discarded Result/return value",
            );
        }

        for pat in [
            "Ordering::Relaxed",
            "spawn_blocking",
            "block_on",
            ".lock()",
            ".write()",
            ".read()",
        ] {
            if code.contains(pat) {
                record(
                    HazardKind::Concurrency,
                    dl.new_line,
                    &format!("concurrency `{pat}`"),
                );
                break;
            }
        }

        for pat in [
            "remove_file",
            "remove_dir",
            "sync_all",
            "sync_data",
            "fs::rename",
            "set_len(",
        ] {
            if code.contains(pat) {
                record(
                    HazardKind::PersistenceIo,
                    dl.new_line,
                    &format!("fs/io `{pat}`"),
                );
                break;
            }
        }
    }

    chips
}

fn contains_word(haystack: &str, word: &str) -> bool {
    tokenize_idents(haystack).iter().any(|t| t == word)
}

/// Computes BOTH compact hunk-scoped diff (`diff_lines`, with exact file line numbers + `⋯` separators)
/// AND full-symbol diff (`full_diff_lines`) for expanding context with `e` in the TUI.
fn compute_symbol_diff(
    old_source: &str,
    new_source: &str,
    old_start_line: usize,
    new_start_line: usize,
) -> (Vec<DiffLine>, Vec<DiffLine>, usize, usize) {
    let mut additions = 0usize;
    let mut deletions = 0usize;

    if old_source.is_empty() && !new_source.is_empty() {
        let mut lines = Vec::new();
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
        return (lines.clone(), lines, additions, deletions);
    }

    if new_source.is_empty() && !old_source.is_empty() {
        let mut lines = Vec::new();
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
        return (lines.clone(), lines, additions, deletions);
    }

    let diff = TextDiff::from_lines(old_source, new_source);

    // 1. Compact hunk-scoped diff (exact line numbers from `old_index()` / `new_index()` + `⋯` separators!)
    let mut compact_lines = Vec::new();
    let groups = diff.grouped_ops(4);
    for (g_idx, group) in groups.iter().enumerate() {
        if g_idx > 0 {
            compact_lines.push(DiffLine {
                kind: DiffLineKind::Separator,
                old_line: None,
                new_line: None,
                text: "⋯".to_string(),
                emphasized_spans: Vec::new(),
            });
        }
        for op in group {
            for change in diff.iter_inline_changes(op) {
                let dl = build_inline_diff_line(&change, old_start_line, new_start_line);
                match dl.kind {
                    DiffLineKind::Added => additions += 1,
                    DiffLineKind::Removed => deletions += 1,
                    DiffLineKind::Context | DiffLineKind::Separator => {}
                }
                compact_lines.push(dl);
            }
        }
    }

    // 2. Full-symbol diff (all context lines, exact line numbers)
    let mut full_lines = Vec::new();
    for op in diff.ops() {
        for change in diff.iter_inline_changes(op) {
            full_lines.push(build_inline_diff_line(&change, old_start_line, new_start_line));
        }
    }

    (compact_lines, full_lines, additions, deletions)
}

fn build_inline_diff_line(
    change: &similar::InlineChange<'_, str>,
    old_start_line: usize,
    new_start_line: usize,
) -> DiffLine {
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

    let old_line = change.old_index().map(|idx| old_start_line + idx);
    let new_line = change.new_index().map(|idx| new_start_line + idx);

    match change.tag() {
        ChangeTag::Equal => DiffLine {
            kind: DiffLineKind::Context,
            old_line,
            new_line,
            text,
            emphasized_spans: Vec::new(),
        },
        ChangeTag::Delete => DiffLine {
            kind: DiffLineKind::Removed,
            old_line,
            new_line: None,
            text,
            emphasized_spans: spans,
        },
        ChangeTag::Insert => DiffLine {
            kind: DiffLineKind::Added,
            old_line: None,
            new_line,
            text,
            emphasized_spans: spans,
        },
    }
}

/// Builds a clean AST-based dependency graph (`from` calls/uses `to`), respecting visibility,
/// separating test-coverage edges (`covering_tests`), and marking impl-container links cleanly
/// so a struct's own methods don't inflate its caller importance score.
fn build_dependency_graph(
    items: &mut [ReviewItem],
    meta: &[GraphInputMeta],
) -> Vec<GraphEdge> {
    let mut by_name: HashMap<String, Vec<ItemId>> = HashMap::new();
    for item in items.iter() {
        if matches!(
            item.kind,
            SymbolKind::Imports | SymbolKind::FileBlock | SymbolKind::Impl | SymbolKind::Module
        ) {
            continue;
        }
        if item.name.len() >= 3 && !is_noisy_ident(&item.name) {
            by_name.entry(item.name.clone()).or_default().push(item.id);
        }
    }

    let mut edges: Vec<GraphEdge> = Vec::new();
    let mut edge_set: HashSet<(ItemId, ItemId)> = HashSet::new();

    for from_id in 0..items.len() {
        let from_file = items[from_id].file_path.clone();
        let from_crate = items[from_id].crate_name.clone();
        let from_container = items[from_id].container.clone();
        let from_is_test = items[from_id].category == ImpactCategory::Tests;

        let Some(m) = meta.get(from_id) else {
            continue;
        };

        // Optional structural link from method -> its owning struct/enum/trait (marked `is_container_link`)
        if let Some(target_ty) = &m.impl_target_type {
            if let Some(cands) = by_name.get(target_ty) {
                if let Some(&to_id) = cands
                    .iter()
                    .find(|&&cid| cid != from_id && items[cid].file_path == from_file)
                    .or_else(|| {
                        cands
                            .iter()
                            .find(|&&cid| cid != from_id && items[cid].crate_name == from_crate)
                    })
                {
                    if edge_set.insert((from_id, to_id)) {
                        edges.push(GraphEdge {
                            from: from_id,
                            to: to_id,
                            via_symbol: target_ty.clone(),
                            is_container_link: true,
                        });
                    }
                }
            }
        }

        // Semantic AST references (calls, types, associated fn receivers)
        for sym_ref in &m.references {
            let Some(candidates) = by_name.get(sym_ref) else {
                continue;
            };

            // Filter by Rust visibility rules!
            let visible: Vec<ItemId> = candidates
                .iter()
                .copied()
                .filter(|&cid| {
                    if cid == from_id {
                        return false;
                    }
                    match items[cid].visibility {
                        Visibility::Private => items[cid].file_path == from_file,
                        Visibility::Crate => items[cid].crate_name == from_crate,
                        Visibility::Public | Visibility::Unknown => true,
                    }
                })
                .collect();

            if visible.is_empty() {
                continue;
            }

            // Pick a single best match when unambiguous (never fan out to multiple unrelated targets!)
            let chosen: Option<ItemId> = if visible.len() == 1 {
                Some(visible[0])
            } else {
                let same_container: Vec<ItemId> = visible
                    .iter()
                    .copied()
                    .filter(|&cid| items[cid].container == from_container)
                    .collect();
                if same_container.len() == 1 {
                    Some(same_container[0])
                } else {
                    let same_file: Vec<ItemId> = visible
                        .iter()
                        .copied()
                        .filter(|&cid| items[cid].file_path == from_file)
                        .collect();
                    if same_file.len() == 1 {
                        Some(same_file[0])
                    } else {
                        let same_crate: Vec<ItemId> = visible
                            .iter()
                            .copied()
                            .filter(|&cid| items[cid].crate_name == from_crate)
                            .collect();
                        if same_crate.len() == 1 {
                            Some(same_crate[0])
                        } else {
                            None
                        }
                    }
                }
            };

            if let Some(to_id) = chosen {
                if edge_set.insert((from_id, to_id)) {
                    let is_container = m.impl_target_type.as_deref() == Some(sym_ref.as_str());
                    edges.push(GraphEdge {
                        from: from_id,
                        to: to_id,
                        via_symbol: sym_ref.clone(),
                        is_container_link: is_container,
                    });
                }
            }
        }

        let _ = from_is_test;
    }

    for e in &edges {
        let from_is_test = items[e.from].category == ImpactCategory::Tests;
        let to_is_test = items[e.to].category == ImpactCategory::Tests;

        items[e.from].callees.push(e.to);

        if from_is_test && !to_is_test {
            items[e.to].covering_tests.push(e.from);
        } else if !e.is_container_link {
            items[e.to].callers.push(e.from);
        }
    }

    for item in items.iter_mut() {
        item.callees.sort_unstable();
        item.callees.dedup();
        item.callers.sort_unstable();
        item.callers.dedup();
        item.covering_tests.sort_unstable();
        item.covering_tests.dedup();
    }

    edges
}

/// Revision-exact blast-radius scan using `git grep -n -w -F` at `target.head_ref`.
fn scan_unchanged_blast_radius(
    target: &DiffTarget,
    changed_paths: &HashSet<String>,
    items: &mut [ReviewItem],
    max_refs_per_item: usize,
) {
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
                SymbolKind::Struct | SymbolKind::Enum | SymbolKind::Union | SymbolKind::Trait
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

    let symbols: Vec<String> = name_to_items.keys().cloned().collect();
    let Ok(matches) = git_grep_rust_symbols(target, &symbols) else {
        return;
    };

    let registry = LanguageRegistry::default_registry();

    // Separate non-`use` call/usage sites from `use` import lines so real usages fill the cap first!
    let mut non_use_hits: HashMap<ItemId, Vec<BlastRadiusRef>> = HashMap::new();
    let mut use_hits: HashMap<ItemId, Vec<BlastRadiusRef>> = HashMap::new();

    for (rel_str, line_no, raw_line) in matches {
        if changed_paths.contains(&rel_str) {
            continue;
        }
        let trimmed = raw_line.trim();
        if trimmed.starts_with("//") {
            continue;
        }
        let code_only = strip_comments_and_strings(&raw_line);
        let (crate_name, _) = registry.adapter_for(&rel_str).infer_crate_and_module(&rel_str);
        let is_use_line = trimmed.starts_with("use ") || trimmed.starts_with("pub use ");

        for tok in tokenize_idents(&code_only) {
            let Some(target_ids) = name_to_items.get(&tok) else {
                continue;
            };
            for &id in target_ids {
                if items[id].visibility == Visibility::Crate
                    && items[id].crate_name != crate_name
                {
                    continue;
                }
                let bucket = if is_use_line {
                    use_hits.entry(id).or_default()
                } else {
                    non_use_hits.entry(id).or_default()
                };
                if bucket.len() >= max_refs_per_item {
                    continue;
                }
                if bucket
                    .last()
                    .map(|r| r.file_path == rel_str && r.line == line_no)
                    .unwrap_or(false)
                {
                    continue;
                }
                bucket.push(BlastRadiusRef {
                    file_path: rel_str.clone(),
                    line: line_no,
                    snippet: truncate_snippet(trimmed, 120),
                    crate_name: Some(crate_name.clone()),
                });
            }
        }
    }

    for item in items.iter_mut() {
        let mut combined = non_use_hits.remove(&item.id).unwrap_or_default();
        if combined.len() < max_refs_per_item {
            if let Some(uses) = use_hits.remove(&item.id) {
                let remaining = max_refs_per_item - combined.len();
                combined.extend(uses.into_iter().take(remaining));
            }
        }
        item.unchanged_callers = combined;
    }
}

/// Builds deterministic chapters from connected components of non-noise changed items
/// (ordered topologically inside each component: types -> callees -> callers).
/// Uses hub-node damping + module-level splitting for oversized components so large multi-subsystem
/// branches never collapse into a single 500-item mega-chapter.
fn build_deterministic_chapters(
    items: &[ReviewItem],
    edges: &[GraphEdge],
) -> Vec<DeterministicChapter> {
    let active: HashSet<ItemId> = items
        .iter()
        .filter(|i| !i.category.is_noise() && i.category != ImpactCategory::Tests)
        .map(|i| i.id)
        .collect();

    if active.is_empty() {
        return Vec::new();
    }

    // Full undirected adjacency (semantic edges + shared container)
    let mut full_adj: HashMap<ItemId, Vec<ItemId>> = HashMap::new();
    for &id in &active {
        full_adj.entry(id).or_default();
    }
    for e in edges {
        if active.contains(&e.from) && active.contains(&e.to) {
            full_adj.entry(e.from).or_default().push(e.to);
            full_adj.entry(e.to).or_default().push(e.from);
        }
    }

    // Link methods sharing the same `(file_path, container)` into the same component
    let mut by_container: HashMap<(&str, &str), Vec<ItemId>> = HashMap::new();
    for &id in &active {
        if let Some(c) = items[id].container.as_deref() {
            by_container
                .entry((items[id].file_path.as_str(), c))
                .or_default()
                .push(id);
        }
    }
    for group in by_container.values() {
        for win in group.windows(2) {
            full_adj.entry(win[0]).or_default().push(win[1]);
            full_adj.entry(win[1]).or_default().push(win[0]);
        }
    }

    // Identify high-degree cross-cutting hubs (like `World`, `SaveDurability`, `write`) so they
    // don't transitively glue unrelated subsystems into one giant hairball.
    let hubs: HashSet<ItemId> = full_adj
        .iter()
        .filter_map(|(&id, nbrs)| {
            let unique_nbrs: HashSet<ItemId> = nbrs.iter().copied().collect();
            (unique_nbrs.len() >= 12).then_some(id)
        })
        .collect();

    let mut visited: HashSet<ItemId> = HashSet::new();
    let mut components: Vec<Vec<ItemId>> = Vec::new();
    let mut sorted_active: Vec<ItemId> = active.iter().copied().collect();
    sorted_active.sort_unstable();

    // Pass 1: Connected components among non-hub items
    for &start in &sorted_active {
        if hubs.contains(&start) || !visited.insert(start) {
            continue;
        }
        let mut comp = Vec::new();
        let mut queue = VecDeque::new();
        queue.push_back(start);
        while let Some(cur) = queue.pop_front() {
            comp.push(cur);
            if let Some(nbrs) = full_adj.get(&cur) {
                for &n in nbrs {
                    if !hubs.contains(&n) && visited.insert(n) {
                        queue.push_back(n);
                    }
                }
            }
        }
        components.push(comp);
    }

    // Pass 2: Attach each hub to the component where it shares the most edges (preferring same module)
    let mut item_to_comp: HashMap<ItemId, usize> = HashMap::new();
    for (ci, comp) in components.iter().enumerate() {
        for &id in comp {
            item_to_comp.insert(id, ci);
        }
    }
    for &hub_id in &sorted_active {
        if !hubs.contains(&hub_id) {
            continue;
        }
        let hub_mod = top_module_key(&items[hub_id]);
        let mut comp_scores: HashMap<usize, usize> = HashMap::new();
        if let Some(nbrs) = full_adj.get(&hub_id) {
            for &n in nbrs {
                if let Some(&ci) = item_to_comp.get(&n) {
                    let bonus = if top_module_key(&items[n]) == hub_mod { 3 } else { 1 };
                    *comp_scores.entry(ci).or_default() += bonus;
                }
            }
        }
        if let Some((&best_ci, _)) = comp_scores.iter().max_by_key(|&(_, score)| score) {
            components[best_ci].push(hub_id);
            item_to_comp.insert(hub_id, best_ci);
        } else {
            let ci = components.len();
            components.push(vec![hub_id]);
            item_to_comp.insert(hub_id, ci);
        }
    }

    // Pass 3: Split any oversized component (>40 items) cleanly by `(crate, subsystem_module)`
    let mut refined_comps: Vec<Vec<ItemId>> = Vec::new();
    for comp in components {
        if comp.len() <= 40 {
            refined_comps.push(comp);
        } else {
            let mut by_submod: BTreeMap<(String, String), Vec<ItemId>> = BTreeMap::new();
            for id in comp {
                let it = &items[id];
                let submod = subsystem_module_key(&it.module_path);
                by_submod
                    .entry((it.crate_name.clone(), submod))
                    .or_default()
                    .push(id);
            }
            for (_, sub) in by_submod {
                refined_comps.push(sub);
            }
        }
    }

    // Fold tiny 1-2 item singletons by `(crate, top_module)`
    let mut big_comps: Vec<Vec<ItemId>> = Vec::new();
    let mut singletons_by_mod: BTreeMap<(String, String), Vec<ItemId>> = BTreeMap::new();

    for comp in refined_comps {
        if comp.len() >= 3 {
            big_comps.push(comp);
        } else {
            let lead = &items[comp[0]];
            let top_mod = top_module_key(lead);
            singletons_by_mod
                .entry((lead.crate_name.clone(), top_mod))
                .or_default()
                .extend(comp);
        }
    }

    let mut chapters: Vec<(usize, DeterministicChapter)> = Vec::new();

    for mut comp in big_comps {
        order_component_topologically(&mut comp, items);
        let title = choose_chapter_title(&comp, items);
        let total_score: usize = comp.iter().map(|&id| importance_score(&items[id])).sum();
        let files: BTreeSet<&str> = comp.iter().map(|&id| items[id].file_path.as_str()).collect();
        let hazards: usize = comp.iter().filter(|&&id| !items[id].hazards.is_empty()).count();
        let subtitle = if hazards > 0 {
            format!("{} items across {} files · {} hazards", comp.len(), files.len(), hazards)
        } else {
            format!("{} items across {} files", comp.len(), files.len())
        };
        chapters.push((
            total_score,
            DeterministicChapter {
                title,
                subtitle,
                item_ids: comp,
            },
        ));
    }

    for ((crate_name, top_mod), mut group) in singletons_by_mod {
        order_component_topologically(&mut group, items);
        let total_score: usize = group.iter().map(|&id| importance_score(&items[id])).sum();
        chapters.push((
            total_score,
            DeterministicChapter {
                title: format!("{crate_name}::{top_mod}"),
                subtitle: format!("{} standalone items", group.len()),
                item_ids: group,
            },
        ));
    }

    chapters.sort_by(|a, b| b.0.cmp(&a.0));
    chapters.into_iter().map(|(_, c)| c).collect()
}

fn top_module_key(item: &ReviewItem) -> String {
    item.module_path
        .split("::")
        .next()
        .unwrap_or(&item.module_path)
        .to_string()
}

fn subsystem_module_key(module_path: &str) -> String {
    let parts: Vec<&str> = module_path.split("::").filter(|s| !s.is_empty()).collect();
    if parts.len() >= 2 {
        format!("{}::{}", parts[0], parts[1])
    } else {
        parts.first().copied().unwrap_or("root").to_string()
    }
}

fn choose_chapter_title(comp: &[ItemId], items: &[ReviewItem]) -> String {
    // Dominant subsystem module in this component
    let mut mod_counts: HashMap<String, usize> = HashMap::new();
    for &id in comp {
        let key = subsystem_module_key(&items[id].module_path);
        *mod_counts.entry(key).or_default() += 1;
    }
    let dominant_mod = mod_counts
        .into_iter()
        .max_by_key(|&(_, cnt)| cnt)
        .map(|(m, _)| m)
        .unwrap_or_else(|| "misc".into());

    // Prefer a prominent non-generic type/trait/container name over generic method verbs like `write`
    let best_anchor = comp
        .iter()
        .filter(|&&id| {
            let it = &items[id];
            !is_generic_chapter_name(&it.name)
        })
        .max_by_key(|&&id| {
            let it = &items[id];
            let type_bonus = match it.kind {
                SymbolKind::Struct | SymbolKind::Enum | SymbolKind::Trait => 60,
                _ => 0,
            };
            importance_score(it) + type_bonus
        })
        .copied();

    match best_anchor {
        Some(id) => {
            let it = &items[id];
            let anchor = it.container.as_deref().unwrap_or(&it.name);
            let short_anchor = anchor.split('<').next().unwrap_or(anchor).trim();
            if short_anchor.eq_ignore_ascii_case(&dominant_mod) || dominant_mod == "lib" || dominant_mod == "root" {
                format!("{short_anchor} ({})", it.crate_name)
            } else {
                format!("{dominant_mod} · {short_anchor}")
            }
        }
        None => format!("{}::{dominant_mod}", items[comp[0]].crate_name),
    }
}

fn is_generic_chapter_name(name: &str) -> bool {
    matches!(
        name,
        "new" | "default" | "write" | "read" | "load" | "save" | "flush" | "drop" | "fmt" | "from"
            | "into" | "clone" | "run" | "tick" | "get" | "set" | "update" | "clear" | "reset"
            | "imports"
    )
}

/// Orders items within a chapter foundation-first: types/traits -> callees -> callers.
fn order_component_topologically(comp: &mut Vec<ItemId>, items: &[ReviewItem]) {
    let comp_set: HashSet<ItemId> = comp.iter().copied().collect();
    // Foundation-first: if A calls B (`B` is in `A.callees`), read `B` before `A`
    let mut in_deg: HashMap<ItemId, usize> = comp.iter().map(|&id| (id, 0)).collect();
    let mut dependents: HashMap<ItemId, Vec<ItemId>> = HashMap::new();

    for &id in comp.iter() {
        for &callee in &items[id].callees {
            if comp_set.contains(&callee) && callee != id {
                *in_deg.entry(id).or_default() += 1;
                dependents.entry(callee).or_default().push(id);
            }
        }
    }

    let mut ready: Vec<ItemId> = in_deg
        .iter()
        .filter(|&(_, &deg)| deg == 0)
        .map(|(&id, _)| id)
        .collect();
    let sort_key = |id: ItemId| {
        let it = &items[id];
        (
            kind_priority(it.kind),
            std::cmp::Reverse(importance_score(it)),
            it.qualified_name.as_str(),
        )
    };
    ready.sort_by_key(|&id| sort_key(id));

    let mut result = Vec::with_capacity(comp.len());
    let mut placed: HashSet<ItemId> = HashSet::new();

    while !ready.is_empty() {
        let cur = ready.remove(0);
        if !placed.insert(cur) {
            continue;
        }
        result.push(cur);
        if let Some(deps) = dependents.get(&cur) {
            let mut added = false;
            for &d in deps {
                if let Some(deg) = in_deg.get_mut(&d) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 && !placed.contains(&d) {
                        ready.push(d);
                        added = true;
                    }
                }
            }
            if added {
                ready.sort_by_key(|&id| sort_key(id));
            }
        }
    }

    // Append any cycle participants in deterministic priority order
    let mut remaining: Vec<ItemId> = comp
        .iter()
        .copied()
        .filter(|id| !placed.contains(id))
        .collect();
    remaining.sort_by_key(|&id| sort_key(id));
    result.extend(remaining);

    *comp = result;
}

/// Strips inline `//` comments, char literals (`'"'`), and string literals from a single Rust line.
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
        // Skip char literals like `'"'` or `'\''` so they don't start string mode!
        if ch == '\'' {
            if i + 2 < chars.len() && chars[i + 2] == '\'' && chars[i + 1] != '\\' {
                out.push(' ');
                i += 3;
                continue;
            }
            if i + 3 < chars.len() && chars[i + 1] == '\\' && chars[i + 3] == '\'' {
                out.push(' ');
                i += 4;
                continue;
            }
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
/// 1. Category priority (`API & Types -> Core Logic -> Mechanical -> Tests -> Docs/Config`)
/// 2. Within `API & Types`: foundational traits/structs/enums first, then higher impact/fan-in
/// 3. Within `CoreLogic`: keeps methods of the same container grouped under their highest-impact container!
fn compute_reading_order(items: &mut [ReviewItem]) -> Vec<ItemId> {
    // Precompute max importance score per (category, file, container) so sibling methods stay grouped
    let mut container_peak: HashMap<(ImpactCategory, &str, Option<&str>), usize> = HashMap::new();
    for item in items.iter() {
        let key = (
            item.category,
            item.file_path.as_str(),
            item.container.as_deref(),
        );
        let sc = importance_score(item);
        let entry = container_peak.entry(key).or_insert(0);
        if sc > *entry {
            *entry = sc;
        }
    }

    let mut order: Vec<ItemId> = (0..items.len()).collect();
    order.sort_by(|&a_id, &b_id| {
        let a = &items[a_id];
        let b = &items[b_id];

        let cat_ord = a.category.cmp(&b.category);
        if cat_ord != std::cmp::Ordering::Equal {
            return cat_ord;
        }

        if a.category == ImpactCategory::CoreLogic {
            let peak_a = container_peak
                .get(&(a.category, a.file_path.as_str(), a.container.as_deref()))
                .copied()
                .unwrap_or(0);
            let peak_b = container_peak
                .get(&(b.category, b.file_path.as_str(), b.container.as_deref()))
                .copied()
                .unwrap_or(0);
            return peak_b
                .cmp(&peak_a)
                .then_with(|| a.file_path.cmp(&b.file_path))
                .then_with(|| a.container.cmp(&b.container))
                .then_with(|| importance_score(b).cmp(&importance_score(a)))
                .then_with(|| a.new_line_range.cmp(&b.new_line_range));
        }

        kind_priority(a.kind)
            .cmp(&kind_priority(b.kind))
            .then_with(|| importance_score(b).cmp(&importance_score(a)))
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
        SymbolKind::Struct | SymbolKind::Enum | SymbolKind::Union => 1,
        SymbolKind::TypeAlias | SymbolKind::ReExport => 2,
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
    score += item.hazards.len() * 18;
    score += item.callers.len() * 12;
    score += item.unchanged_callers.len() * 8;
    score += item.callees.len() * 3;
    score += (item.additions + item.deletions).min(80) / 4;
    score
}

fn compute_stats(
    total_files: usize,
    git_additions: usize,
    git_deletions: usize,
    items: &[ReviewItem],
) -> MapStats {
    let mut by_category: BTreeMap<String, usize> = BTreeMap::new();
    let mut crates: BTreeSet<String> = BTreeSet::new();
    let mut total_additions = 0;
    let mut total_deletions = 0;
    let mut unchanged_caller_hits = 0;
    let mut hazard_items = 0;

    for item in items {
        *by_category
            .entry(item.category.title().to_string())
            .or_insert(0) += 1;
        crates.insert(item.crate_name.clone());
        total_additions += item.additions;
        total_deletions += item.deletions;
        unchanged_caller_hits += item.unchanged_callers.len();
        if !item.hazards.is_empty() {
            hazard_items += 1;
        }
    }

    MapStats {
        total_files,
        total_items: items.len(),
        total_additions,
        total_deletions,
        git_additions,
        git_deletions,
        hazard_items,
        by_category,
        crates_touched: crates.into_iter().collect(),
        unchanged_caller_hits,
    }
}

/// Fast ASCII Rust identifier tokenizer.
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
    fn multi_hunk_symbol_diff_preserves_exact_line_numbers_and_separator() {
        let mut old_lines = vec!["pub fn big(x: u32) -> u32 {".to_string()];
        for i in 1..=20 {
            old_lines.push(format!("    let v{i} = x + {i};"));
        }
        old_lines.push("    v20".to_string());
        old_lines.push("}".to_string());

        let mut new_lines = old_lines.clone();
        new_lines[2] = "    let v2 = x + 200;".to_string(); // line 12 (start=10)
        new_lines[18] = "    let v18 = x + 1800;".to_string(); // line 28 (start=10)

        let (compact, full, adds, dels) =
            compute_symbol_diff(&old_lines.join("\n"), &new_lines.join("\n"), 10, 10);

        assert_eq!(adds, 2);
        assert_eq!(dels, 2);
        assert!(compact.iter().any(|l| l.kind == DiffLineKind::Separator));
        let second_add = compact
            .iter()
            .find(|l| l.kind == DiffLineKind::Added && l.text.contains("1800"))
            .unwrap();
        assert_eq!(second_add.new_line, Some(28));
        assert!(full.len() > compact.len());
    }

    #[test]
    fn detects_rust_hazards_on_added_lines_only() {
        let diff = vec![
            DiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(1),
                new_line: Some(1),
                text: "unsafe { existing(); }".into(),
                emphasized_spans: vec![],
            },
            DiffLine {
                kind: DiffLineKind::Added,
                old_line: None,
                new_line: Some(2),
                text: "let val = foo().unwrap();".into(),
                emphasized_spans: vec![],
            },
            DiffLine {
                kind: DiffLineKind::Added,
                old_line: None,
                new_line: Some(3),
                text: "let _ = file.sync_all();".into(),
                emphasized_spans: vec![],
            },
        ];
        let chips = detect_hazards("steel-core/src/store.rs", false, false, &diff);
        let kinds: Vec<HazardKind> = chips.iter().map(|c| c.kind).collect();
        assert!(!kinds.contains(&HazardKind::Unsafe)); // context line, not added!
        assert!(kinds.contains(&HazardKind::PanicPath));
        assert!(kinds.contains(&HazardKind::ErrorSwallowed));
        assert!(kinds.contains(&HazardKind::PersistenceIo));
    }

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

        assert!(write.callees.contains(&encode.id));
        assert!(write.callees.contains(&chunk.id));
        assert!(encode.callers.contains(&write.id));
        assert!(chunk.reading_rank < encode.reading_rank);
        assert!(!map.deterministic_chapters.is_empty());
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
        // Stale "new public item" signal must be stripped after move detection
        assert!(!map.items[0].signals.iter().any(|s| s == "new public item"));
    }
}
