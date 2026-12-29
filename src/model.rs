use std::collections::{HashMap, HashSet, BTreeMap};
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
    /// `None` means working tree on disk; `Some(":INDEX")` means staged index;
    /// `Some(<sha>)` means a git commit/ref.
    pub head_ref: Option<String>,
    pub title: String,
    /// The author's own words: PR body or commit message body.
    pub description: Option<String>,
    /// Another useful base for the same head, such as the branch this one is stacked on.
    #[serde(default)]
    pub other_base: Option<OtherBase>,
    /// The GitHub pull request under review, if that's what was asked for.
    #[serde(default)]
    pub pull: Option<PullRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PullRef {
    pub host: String,
    /// `owner/name` of the repository it's in.
    pub slug: String,
    pub number: u64,
    pub url: String,
    /// The commits GitHub compares: the merge base and the head.
    pub base: String,
    pub head: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OtherBase {
    /// Branch name to show.
    pub branch: String,
    /// Target that reviews the same head against it.
    pub spec: String,
    /// The current diff repeats this branch's changes, rather than leaving them out.
    pub included: bool,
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
    Union,
    Trait,
    Impl,
    Function,
    Method,
    Const,
    Static,
    TypeAlias,
    Macro,
    Module,
    ReExport,
    Imports,
    Test,
    FileBlock,
}

impl SymbolKind {
    pub fn short_tag(self) -> &'static str {
        match self {
            SymbolKind::Struct => "struct",
            SymbolKind::Enum => "enum",
            SymbolKind::Union => "union",
            SymbolKind::Trait => "trait",
            SymbolKind::Impl => "impl",
            SymbolKind::Function => "fn",
            SymbolKind::Method => "method",
            SymbolKind::Const => "const",
            SymbolKind::Static => "static",
            SymbolKind::TypeAlias => "type",
            SymbolKind::Macro => "macro",
            SymbolKind::Module => "mod",
            SymbolKind::ReExport => "reexp",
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

/// How a reference is written in source; decides which changed symbols it can possibly mean.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RefQual {
    /// `foo()`, `Foo`, `MAX`
    Bare,
    /// `self.foo()`, `Self::foo`
    SelfType,
    /// `receiver.foo()`: the receiver's last identifier, a hint at its type (may be empty)
    Method(String),
    /// `receiver.foo()` where the receiver's type is written in the code
    On(String),
    /// `Foo::bar`, `module::bar` (last path segment before the name)
    Path(String),
}

/// One reference to a named symbol at an exact file line.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RefSite {
    pub name: String,
    pub qual: RefQual,
    pub is_call: bool,
    pub line: usize,
}

/// Extracted symbol from a single version (old or new) of a file.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ExtractedSymbol {
    /// Stable key within the file for matching before/after versions (includes normalized generics!).
    pub local_key: String,
    /// Display name (short), e.g. `save_chunk` or `impl From<u32> for X`.
    pub name: String,
    /// Enclosing container (e.g. `RegionStorage` or `From<u32> for X`).
    pub container: Option<String>,
    pub kind: SymbolKind,
    pub visibility: Visibility,
    /// 1-indexed half-open line range in the file (includes attached doc comments & attributes).
    pub line_range: Range<usize>,
    /// Additional structural lines owned by this container (e.g. closing `}` of impl/mod)
    /// so they never leak into `(top-level)` leftovers.
    pub extra_covered_lines: Vec<usize>,
    /// Byte span in the file (starts at line start to preserve indentation!).
    pub byte_range: Range<usize>,
    /// Normalized signature tokens (formatting-insensitive via AST tokens).
    pub signature: String,
    /// Raw source text of the item (with original indentation preserved on line 1).
    pub source: String,
    /// AST token stream excluding comments/whitespace (for exact FormattingOnly / CommentsOnly detection).
    pub code_tokens: String,
    /// Normalized body text with whitespace collapsed (including comments).
    pub normalized_body: String,
    /// Referenced symbols (calls, types, constants, paths) in source order.
    pub refs: Vec<RefSite>,
    /// Optional owning type name for impl methods (kept separate from caller-importance edges).
    pub impl_target_type: Option<String>,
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
    CommentsOnly,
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
            ChangeKind::CommentsOnly => "DOC",
        }
    }
}

/// High-level review bucket determining guided reading order and noise filtering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ImpactCategory {
    /// Public types, traits, struct/enum definitions, public signature changes, Cargo deps.
    ApiAndTypes,
    /// New or modified behavioral logic in functions/methods/impls.
    CoreLogic,
    /// Mechanical ripples: imports, formatting-only, pure moves, repetitive call-site updates.
    MechanicalRipple,
    /// Unit/integration tests and test helpers.
    Tests,
    /// Docs, config, non-code files.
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

/// Deterministic Rust hazard signal detected statically from added code lines.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HazardChip {
    pub kind: HazardKind,
    pub line: Option<usize>,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HazardKind {
    Unsafe,
    PanicPath,
    ErrorSwallowed,
    Concurrency,
    PersistenceIo,
    LintAllow,
    DependencyChange,
}

impl HazardKind {
    pub fn badge(self) -> &'static str {
        match self {
            HazardKind::Unsafe => "UNSAFE",
            HazardKind::PanicPath => "PANIC",
            HazardKind::ErrorSwallowed => "ERR-DROP",
            HazardKind::Concurrency => "SYNC",
            HazardKind::PersistenceIo => "FS/IO",
            HazardKind::LintAllow => "ALLOW",
            HazardKind::DependencyChange => "DEPS",
        }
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
    Separator,
}

/// A reference from an unchanged file in the repo to a changed symbol (blast radius).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlastRadiusRef {
    pub file_path: String,
    pub line: usize,
    pub snippet: String,
    pub crate_name: Option<String>,
}

/// What a story in the Flow view is made of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StoryKind {
    /// Behavior read top-down from an entry point through its callees.
    Behavior,
    /// Several unrelated small edits folded together.
    Small,
    /// Tests that don't exercise any changed item directly.
    Tests,
    /// Imports, moves, renames, formatting, docs: safe to skim.
    Mechanical,
}

/// One item placed in a story, indented by how deep in the call tree it is.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowStep {
    pub item: ItemId,
    pub depth: usize,
    /// The step that calls (or declares, for trait impls) this one.
    pub parent: Option<ItemId>,
    /// Small constants shown directly above the code that uses them. When `item` is a constant
    /// itself, the constants before it in the same group.
    pub attached: Vec<ItemId>,
}

impl FlowStep {
    /// Everything shown in this step, in display order.
    pub fn parts(&self) -> impl Iterator<Item = ItemId> + '_ {
        self.attached.iter().copied().chain([self.item])
    }

    /// "9 constants: A, B, C…" when the step is a run of constants, else the item's own name.
    pub fn label(&self, items: &[ReviewItem]) -> String {
        let last = &items[self.item];
        if self.attached.is_empty() || !last.is_constant() {
            return last.label();
        }
        let label = last.label();
        let owner = label.rsplit_once("::").map(|(owner, _)| format!("{owner} · "));
        let names: Vec<&str> = self.parts().map(|id| items[id].name.as_str()).collect();
        format!(
            "{}{} constants: {}",
            owner.unwrap_or_default(),
            names.len(),
            names.join(", ")
        )
    }
}

/// A slice of the change that reads as one continuous piece of code, in execution order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowStory {
    pub title: String,
    pub subtitle: String,
    pub kind: StoryKind,
    pub steps: Vec<FlowStep>,
}

/// A changed semantic item in the review map.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewItem {
    pub id: ItemId,
    /// Stable hash of `(file_path, qualified_name, old_source, new_source)` for persistent review tracking.
    pub review_key: String,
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
    /// Compact hunk-scoped diff lines with exact file line numbers and `⋯` separators.
    pub diff_lines: Vec<DiffLine>,
    /// Full symbol diff (all context lines) toggled with `e` in the TUI.
    #[serde(skip)]
    pub full_diff_lines: Vec<DiffLine>,
    /// Optional ripple shape tag if many items share the same mechanical call-site update.
    pub ripple_group: Option<String>,
    /// Short deterministic reasons explaining why this item is in its category/rank.
    pub signals: Vec<String>,
    /// Deterministic static Rust hazard chips with exact evidence lines.
    pub hazards: Vec<HazardChip>,
    /// Other changed items that this item calls/references.
    pub callees: Vec<ItemId>,
    /// Other changed items that call/reference this item.
    pub callers: Vec<ItemId>,
    /// Changed test items that reference this item.
    pub covering_tests: Vec<ItemId>,
    /// Unchanged call sites elsewhere in the repo referencing this symbol (at `head_ref`).
    pub unchanged_callers: Vec<BlastRadiusRef>,
    /// Calls this function makes now but didn't before (modified functions only).
    pub calls_added: Vec<String>,
    /// Calls this function made before but no longer does.
    pub calls_removed: Vec<String>,
    /// Rank in the guided reading order (0 = read first).
    pub reading_rank: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EdgeKind {
    /// `from` calls or mentions `to`.
    Uses,
    /// `from` is a method of the type `to`.
    Owner,
    /// `from` used `to` before this change; `to` is now deleted.
    Removed,
    /// `from` is a trait method, `to` implements it.
    Implements,
}

impl ReviewItem {
    /// `Type::name` without generics or trait noise; what a programmer would call it in chat.
    pub fn is_constant(&self) -> bool {
        matches!(self.kind, SymbolKind::Const | SymbolKind::Static)
    }

    pub fn label(&self) -> String {
        match self.kind {
            SymbolKind::Method | SymbolKind::Const | SymbolKind::Static
                if self.container.is_some() =>
            {
                let container = self.container.as_deref().unwrap_or("");
                let ty = container.split_once(" for ").map_or(container, |(_, ty)| ty);
                let ty = ty.split('<').next().unwrap_or(ty);
                let ty = ty.rsplit("::").next().unwrap_or(ty).trim();
                format!("{ty}::{}", self.name)
            }
            _ => self.name.clone(),
        }
    }

    /// Whether code that uses this item, but wasn't touched, may need attention.
    pub fn breaks_callers(&self) -> bool {
        // A trait implementation can't break callers on its own; the trait's declaration does
        let implements = self
            .container
            .as_deref()
            .is_some_and(|c| c.contains(" for "));
        !implements
            && matches!(
                self.change_kind,
                ChangeKind::SignatureChanged | ChangeKind::Deleted
            )
    }

    pub fn start_line(&self) -> usize {
        self.new_line_range
            .or(self.old_line_range)
            .map_or(1, |(s, _)| s)
    }
}

/// Edge in the change graph (`from` references/calls `to`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GraphEdge {
    pub from: ItemId,
    pub to: ItemId,
    pub via_symbol: String,
    pub kind: EdgeKind,
    /// Lines in `from`'s file where the reference occurs (old file for `Removed` edges).
    pub lines: Vec<usize>,
}

/// Structured AI enrichment attached on top of the deterministic ReviewMap.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AiEnrichment {
    pub backend: String,
    pub concepts: Vec<AiConcept>,
    pub risk_flags: HashMap<ItemId, Vec<RiskFlag>>,
    /// The code to read first, with what there is to understand about it.
    #[serde(default)]
    pub key_steps: HashMap<ItemId, KeyNote>,
}

impl AiEnrichment {
    /// The key changes: what the AI picked and what it flagged. Empty when it picked nothing.
    pub fn key_set(&self) -> HashSet<ItemId> {
        if self.key_steps.is_empty() {
            return HashSet::new();
        }
        self.key_steps.keys().chain(self.risk_flags.keys()).copied().collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyNote {
    pub line: Option<usize>,
    pub why: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiConcept {
    pub title: String,
    pub intent: String,
    /// Earlier concepts this one builds on.
    pub depends_on: Vec<usize>,
    /// Indices into `ReviewMap::stories`, in reading order.
    pub stories: Vec<usize>,
    /// Every item in those stories.
    pub item_ids: Vec<ItemId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskFlag {
    /// Line in the item's file the flag is about, when it points at a shown line.
    #[serde(default)]
    pub line: Option<usize>,
    pub severity: RiskSeverity,
    pub reason: String,
}

/// Most severe first, so the minimum is the worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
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
    /// Exact git diff line counts for cross-checking against symbol totals.
    pub git_additions: usize,
    pub git_deletions: usize,
    pub hazard_items: usize,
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
    /// Entry points with the changed code they run, in call order.
    pub stories: Vec<FlowStory>,
    /// Item IDs sorted in guided reading order.
    pub reading_order: Vec<ItemId>,
    pub stats: MapStats,
}

impl ReviewMap {
    pub fn item(&self, id: ItemId) -> Option<&ReviewItem> {
        self.items.get(id)
    }
}
