use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Unique identifier for a changed symbol/item in a ReviewMap.
pub type ItemId = usize;

/// What kind of git target was analyzed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffTarget {
    pub repo_root: PathBuf,
    pub spec: String,
    pub base_ref: Option<String>,
    pub head_ref: Option<String>,
    pub title: String,
}

/// Raw file-level change loaded from git.
#[derive(Debug, Clone)]
pub struct RawFileDiff {
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub status: FileStatus,
    pub old_content: Option<String>,
    pub new_content: Option<String>,
    pub is_binary: bool,
    pub hunks: Vec<RawHunk>,
}

impl RawFileDiff {
    pub fn display_path(&self) -> &str {
        self.new_path
            .as_deref()
            .or(self.old_path.as_deref())
            .unwrap_or("<unknown>")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileStatus {
    Added,
    Deleted,
    Modified,
    Renamed,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct RawHunk {
    pub old_start: usize,
    pub old_count: usize,
    pub new_start: usize,
    pub new_count: usize,
    pub added_lines: Vec<usize>,
    pub removed_lines: Vec<usize>,
}

/// Semantic kind of an extracted AST symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SymbolKind {
    Struct,
    Enum,
    Trait,
    Impl,
    Function,
    Method,
    Const,
    Static,
    TypeAlias,
    Macro,
    Module,
    Imports,
    Test,
    FileBlock,
}

impl SymbolKind {
    pub fn short_tag(self) -> &'static str {
        match self {
            SymbolKind::Struct => "struct",
            SymbolKind::Enum => "enum",
            SymbolKind::Trait => "trait",
            SymbolKind::Impl => "impl",
            SymbolKind::Function => "fn",
            SymbolKind::Method => "method",
            SymbolKind::Const => "const",
            SymbolKind::Static => "static",
            SymbolKind::TypeAlias => "type",
            SymbolKind::Macro => "macro",
            SymbolKind::Module => "mod",
            SymbolKind::Imports => "use",
            SymbolKind::Test => "test",
            SymbolKind::FileBlock => "file",
        }
    }
}

/// Visibility of a symbol (primarily Rust `pub`, `pub(crate)`, private).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Visibility {
    Public,
    Crate,
    Private,
    Unknown,
}

impl Visibility {
    pub fn is_public(self) -> bool {
        matches!(self, Visibility::Public)
    }

    pub fn label(self) -> &'static str {
        match self {
            Visibility::Public => "pub",
            Visibility::Crate => "pub(crate)",
            Visibility::Private => "priv",
            Visibility::Unknown => "",
        }
    }
}

/// Extracted symbol from a single version (old or new) of a file.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ExtractedSymbol {
    /// Stable key within the file for matching before/after versions, e.g. `RegionStorage::save_chunk`.
    pub local_key: String,
    /// Display name (short), e.g. `save_chunk` or `impl RegionStorage`.
    pub name: String,
    /// Enclosing container (e.g. `RegionStorage` or `Display for RegionStorage`).
    pub container: Option<String>,
    pub kind: SymbolKind,
    pub visibility: Visibility,
    /// 1-indexed inclusive line range in the file.
    pub line_range: Range<usize>,
    /// Byte span in the file.
    pub byte_range: Range<usize>,
    /// Normalized signature text (for detecting API/signature changes vs body-only edits).
    pub signature: String,
    /// Raw source text of the item.
    pub source: String,
    /// Normalized body text with whitespace collapsed (for detecting formatting-only or moved items).
    pub normalized_body: String,
    /// Referenced identifiers (calls, types, paths) inside this symbol.
    pub references: Vec<String>,
    /// Whether this symbol lives inside a test module or has `#[test]` / `#[cfg(test)]`.
    pub is_test: bool,
}

/// How a symbol changed between base and head.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChangeKind {
    Added,
    Deleted,
    Modified,
    SignatureChanged,
    Moved,
    FormattingOnly,
}

impl ChangeKind {
    pub fn badge(self) -> &'static str {
        match self {
            ChangeKind::Added => "NEW",
            ChangeKind::Deleted => "DEL",
            ChangeKind::Modified => "MOD",
            ChangeKind::SignatureChanged => "SIG",
            ChangeKind::Moved => "MOV",
            ChangeKind::FormattingOnly => "FMT",
        }
    }
}

/// High-level review bucket determining guided reading order and noise filtering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ImpactCategory {
    /// Public types, traits, struct/enum definitions, or function/method signature changes.
    ApiAndTypes,
    /// New or modified behavioral logic in functions/methods/impls.
    CoreLogic,
    /// Mechanical ripples: imports, formatting-only, pure moves, repetitive call-site updates.
    MechanicalRipple,
    /// Unit/integration tests and test helpers.
    Tests,
    /// Docs, config, Cargo.toml, non-code files.
    DocsAndConfig,
}

impl ImpactCategory {
    pub fn title(self) -> &'static str {
        match self {
            ImpactCategory::ApiAndTypes => "API & Types",
            ImpactCategory::CoreLogic => "Core Logic",
            ImpactCategory::MechanicalRipple => "Mechanical & Ripples",
            ImpactCategory::Tests => "Tests",
            ImpactCategory::DocsAndConfig => "Docs & Config",
        }
    }

    pub fn is_noise(self) -> bool {
        matches!(
            self,
            ImpactCategory::MechanicalRipple | ImpactCategory::DocsAndConfig
        )
    }

    pub fn all() -> [ImpactCategory; 5] {
        [
            ImpactCategory::ApiAndTypes,
            ImpactCategory::CoreLogic,
            ImpactCategory::MechanicalRipple,
            ImpactCategory::Tests,
            ImpactCategory::DocsAndConfig,
        ]
    }
}

/// One line in a symbol-scoped diff.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub text: String,
    /// Inline changed byte ranges within `text` for word-level highlighting.
    pub emphasized_spans: Vec<(usize, usize)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
}

/// A reference from an unchanged file in the repo to a changed symbol (blast radius).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlastRadiusRef {
    pub file_path: String,
    pub line: usize,
    pub snippet: String,
    pub crate_name: Option<String>,
}

/// A changed semantic item in the review map.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewItem {
    pub id: ItemId,
    pub file_path: String,
    pub old_file_path: Option<String>,
    pub crate_name: String,
    pub module_path: String,
    pub qualified_name: String,
    pub name: String,
    pub container: Option<String>,
    pub kind: SymbolKind,
    pub visibility: Visibility,
    pub change_kind: ChangeKind,
    pub category: ImpactCategory,
    pub old_line_range: Option<(usize, usize)>,
    pub new_line_range: Option<(usize, usize)>,
    pub old_signature: Option<String>,
    pub new_signature: Option<String>,
    pub additions: usize,
    pub deletions: usize,
    pub diff_lines: Vec<DiffLine>,
    /// Optional ripple shape tag if many items share the same mechanical call-site update.
    pub ripple_group: Option<String>,
    /// Short deterministic reasons explaining why this item is in its category/rank.
    pub signals: Vec<String>,
    /// Other changed items that this item calls/references.
    pub callees: Vec<ItemId>,
    /// Other changed items that call/reference this item.
    pub callers: Vec<ItemId>,
    /// Unchanged call sites elsewhere in the repo referencing this symbol.
    pub unchanged_callers: Vec<BlastRadiusRef>,
    /// Rank in the guided reading order (0 = read first).
    pub reading_rank: usize,
}

/// Edge in the change graph (`from` references/calls `to`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GraphEdge {
    pub from: ItemId,
    pub to: ItemId,
    pub via_symbol: String,
}

/// Structured AI enrichment attached on top of the deterministic ReviewMap.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AiEnrichment {
    pub backend: String,
    pub chapters: Vec<AiChapter>,
    pub risk_flags: HashMap<ItemId, RiskFlag>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiChapter {
    pub title: String,
    pub intent: String,
    pub item_ids: Vec<ItemId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskFlag {
    pub severity: RiskSeverity,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RiskSeverity {
    High,
    Medium,
    Low,
}

/// Summary stats for the entire diff.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MapStats {
    pub total_files: usize,
    pub total_items: usize,
    pub total_additions: usize,
    pub total_deletions: usize,
    pub by_category: BTreeMap<String, usize>,
    pub crates_touched: Vec<String>,
    pub unchanged_caller_hits: usize,
}

/// Complete analyzed review map for a git target.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewMap {
    pub target: DiffTarget,
    pub items: Vec<ReviewItem>,
    pub edges: Vec<GraphEdge>,
    /// Item IDs sorted in guided reading order.
    pub reading_order: Vec<ItemId>,
    pub stats: MapStats,
}

impl ReviewMap {
    pub fn item(&self, id: ItemId) -> Option<&ReviewItem> {
        self.items.get(id)
    }
}
