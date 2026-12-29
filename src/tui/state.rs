use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use crossterm::event::KeyCode;
use ratatui::widgets::ListState;

use crate::ai::review::Finding;
use crate::define::{Definition, definitions_on_line};
use crate::git::read_file_at_target;
use crate::model::{
    AiConcept, AiEnrichment, BlastRadiusRef, DiffLineKind, FlowStep, ImpactCategory, ItemId, ReviewMap,
    RiskFlag, StoryKind,
};
use crate::flow::{group_constants, keep_steps};
use crate::outline::tree_prefixes_for;
use crate::state_store::{load_cached_concepts, load_review, load_reviewed_items, save_reviewed_items};
use crate::tui::chrome::count;
use crate::tui::pr::PullPanel;
use crate::tui::review::{ReviewPanel, all_flags};
use crate::tui::doc::{Doc, DocLine, DocOptions, DocRow, LinkIndex, diff_of};
use crate::tui::ui::truncate_str;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupMode {
    /// Call-ordered stories: read the change the way it runs.
    Flow,
    Impact,
    Concepts,
    Crate,
    Files,
    /// Not an order of the change but the AI's issues with it (`tui::review`).
    Review,
}

impl GroupMode {
    pub fn key(self) -> char {
        match self {
            GroupMode::Flow => '1',
            GroupMode::Impact => '2',
            GroupMode::Concepts => '3',
            GroupMode::Crate => '4',
            GroupMode::Files => '5',
            GroupMode::Review => '6',
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            GroupMode::Flow => "Flow",
            GroupMode::Impact => "Impact",
            GroupMode::Concepts => "AI Concepts",
            GroupMode::Crate => "Crate",
            GroupMode::Files => "Files",
            GroupMode::Review => "AI Review",
        }
    }

    /// How the view orders the change.
    pub fn order(self) -> &'static str {
        match self {
            GroupMode::Flow => "in the order it runs",
            GroupMode::Impact => "by kind of change",
            GroupMode::Concepts => "by idea",
            GroupMode::Crate => "by crate",
            GroupMode::Files => "by file",
            GroupMode::Review => "issues in it, their causes and fixes",
        }
    }

    pub fn all() -> [GroupMode; 6] {
        [
            GroupMode::Flow,
            GroupMode::Impact,
            GroupMode::Concepts,
            GroupMode::Crate,
            GroupMode::Files,
            GroupMode::Review,
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPane {
    Map,
    Code,
    AiDrawer,
}

/// The AI's pass over the whole change (`C`). What it found is in `AppState::ai`.
#[derive(Debug, Clone)]
pub enum AiRun {
    Idle,
    Running(Instant),
    Failed(String),
}

/// What Esc undoes, innermost first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscStep {
    Selection,
    AiFullScreen,
    AiDrawer,
    FullWidth,
    UnchangedCode,
    Search,
    Concept,
    Neighbors,
    Filters,
}

impl EscStep {
    pub fn label(self) -> &'static str {
        match self {
            EscStep::Selection => "stop selecting",
            EscStep::AiFullScreen => "leave full screen",
            EscStep::AiDrawer => "close answers",
            EscStep::FullWidth => "show outline",
            EscStep::UnchangedCode => "back to the change",
            EscStep::Search => "clear search",
            EscStep::Concept => "all concepts",
            EscStep::Neighbors => "leave neighbors",
            EscStep::Filters => "clear filters",
        }
    }
}

/// A line of the view options panel (`v`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewOption {
    Tab(GroupMode),
    Everything,
    KeyChanges,
    Unreviewed,
    Hazards,
    HideTests,
    HideNoise,
    WholeFunctions,
    Wrap,
    FullWidth,
    AskAi,
}

impl ViewOption {
    pub const ALL: [ViewOption; 16] = [
        ViewOption::Tab(GroupMode::Flow),
        ViewOption::Tab(GroupMode::Impact),
        ViewOption::Tab(GroupMode::Concepts),
        ViewOption::Tab(GroupMode::Crate),
        ViewOption::Tab(GroupMode::Files),
        ViewOption::Tab(GroupMode::Review),
        ViewOption::Everything,
        ViewOption::KeyChanges,
        ViewOption::Unreviewed,
        ViewOption::Hazards,
        ViewOption::HideTests,
        ViewOption::HideNoise,
        ViewOption::WholeFunctions,
        ViewOption::Wrap,
        ViewOption::FullWidth,
        ViewOption::AskAi,
    ];

    pub fn section(self) -> &'static str {
        match self {
            ViewOption::Tab(_) => "View: how the change is ordered",
            ViewOption::Everything | ViewOption::KeyChanges => "Show: how much of it",
            ViewOption::WholeFunctions | ViewOption::Wrap | ViewOption::FullWidth => "Code",
            ViewOption::AskAi => "AI",
            _ => "Filters",
        }
    }

    /// One of several, rather than on or off by itself.
    pub fn is_choice(self) -> bool {
        matches!(
            self,
            ViewOption::Tab(_) | ViewOption::Everything | ViewOption::KeyChanges
        )
    }

    pub fn key(self) -> char {
        match self {
            ViewOption::Tab(mode) => mode.key(),
            ViewOption::Everything | ViewOption::KeyChanges => 's',
            ViewOption::Unreviewed => 'u',
            ViewOption::Hazards => '!',
            ViewOption::HideTests => 't',
            ViewOption::HideNoise => 'n',
            ViewOption::WholeFunctions => 'e',
            ViewOption::Wrap => 'w',
            ViewOption::FullWidth => 'z',
            ViewOption::AskAi => 'C',
        }
    }

    pub fn is_on(self, state: &AppState) -> bool {
        match self {
            ViewOption::Tab(mode) => state.group_mode == mode,
            ViewOption::Everything => !state.key_only,
            ViewOption::KeyChanges => state.key_only,
            ViewOption::Unreviewed => state.unreviewed_only,
            ViewOption::Hazards => state.hazards_only,
            ViewOption::HideTests => state.hide_tests,
            ViewOption::HideNoise => state.hide_noise,
            ViewOption::WholeFunctions => state.expand_full_symbol,
            ViewOption::Wrap => state.wrap_code,
            ViewOption::FullWidth => state.zoom_code,
            ViewOption::AskAi => false,
        }
    }

    pub fn name(self, state: &AppState) -> String {
        match self {
            ViewOption::Tab(mode) => mode.name().into(),
            ViewOption::Everything => "Everything".into(),
            ViewOption::KeyChanges => "Key changes ★".into(),
            ViewOption::Unreviewed => "Unreviewed only".into(),
            ViewOption::Hazards => "Hazards only".into(),
            ViewOption::HideTests => "Hide tests".into(),
            ViewOption::HideNoise => "Hide noise".into(),
            ViewOption::WholeFunctions => "Whole functions".into(),
            ViewOption::Wrap => "Wrap long lines".into(),
            ViewOption::FullWidth => "Full width".into(),
            ViewOption::AskAi if state.group_mode == GroupMode::Review => {
                let again = if state.review.found.is_some() { " again" } else { "" };
                format!("Review{again}")
            }
            ViewOption::AskAi if state.ai.is_some() => "Ask again".into(),
            ViewOption::AskAi => format!("Ask {}", state.ai_backend_name),
        }
    }

    pub fn detail(self, state: &AppState) -> String {
        match self {
            ViewOption::Tab(GroupMode::Concepts) if state.ai.is_none() => {
                "by idea, after you ask the AI".into()
            }
            ViewOption::Tab(mode) => mode.order().into(),
            ViewOption::Everything => format!("all {} changes", state.map.items.len()),
            ViewOption::KeyChanges => state.no_key_changes().unwrap_or_else(|| {
                let picker = state.ai.as_ref().map_or("the AI", |ai| ai.backend.as_str());
                format!("the {} that matter most, picked by {picker}", state.key_set().len())
            }),
            ViewOption::Unreviewed => "leaves out what you marked with r".into(),
            ViewOption::Hazards => format!(
                "locking, disk writes, unsafe, panics ({})",
                state.map.stats.hazard_items
            ),
            ViewOption::HideTests => "tests and benchmarks".into(),
            ViewOption::HideNoise => "docs, config and repeated mechanical edits".into(),
            ViewOption::WholeFunctions => "with their unchanged lines".into(),
            ViewOption::Wrap => "instead of panning with h and l".into(),
            ViewOption::FullWidth => "hides the outline".into(),
            ViewOption::AskAi if state.ai_backend_name == "none" => "no AI available".into(),
            ViewOption::AskAi if state.group_mode == GroupMode::Review => {
                format!("{} looks for defects, their causes and fixes", state.ai_backend_name)
            }
            ViewOption::AskAi if matches!(state.ai_run, AiRun::Running(_)) => {
                "working on it".into()
            }
            ViewOption::AskAi => "names the concepts, picks key changes, flags defects".into(),
        }
    }
}

/// A visible row in the left Review Map tree.
#[derive(Debug, Clone)]
pub enum MapRow {
    GroupHeader {
        key: String,
        title: String,
        subtitle: Option<String>,
        steps: Vec<FlowStep>,
        kind: StoryKind,
        reviewed_count: usize,
        collapsed: bool,
        concept_index: Option<usize>,
    },
    Item {
        id: ItemId,
        /// Call-tree branches drawn before the name.
        prefix: String,
    },
}

/// What the right-hand Code pane is currently showing.
#[derive(Debug, Clone)]
pub enum CodeViewTarget {
    /// The selected group as one continuous document (`AppState::doc`).
    Story,
    /// Code-grounded overview card for an AI Concept header in `3:Concepts`.
    ConceptOverview(usize),
    /// Read-only revision-exact context view of an unchanged external blast-radius caller!
    ExternalCaller {
        from_item: ItemId,
        file_path: String,
        focus_line: usize,
        lines: Vec<(usize, String)>,
    },
}

/// A selectable jump target in the Graph / Links modal (`g`).
#[derive(Debug, Clone)]
pub enum LinkChoice {
    ChangedCaller(ItemId),
    ChangedCallee(ItemId),
    CoveringTest(ItemId),
    ExternalCaller(BlastRadiusRef),
}

#[derive(Debug, Clone)]
pub struct QaEntry {
    #[allow(dead_code)]
    pub item_id: Option<ItemId>,
    pub item_label: String,
    pub question: String,
    pub answer: String,
    pub pending: bool,
    pub failed: bool,
    /// The AI's conversation holding this question.
    pub session: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HerdrTerminal {
    pub id: String,
    pub name: String,
    pub command: String,
    pub status: String,
}

#[derive(Debug, Clone)]
pub enum ModalState {
    None,
    Help {
        scroll: usize,
    },
    /// Every view state and the key that changes it.
    Options {
        selected: usize,
    },
    Links {
        choices: Vec<LinkChoice>,
        selected: usize,
        list_state: ListState,
    },
    /// Definitions of the names on the cursor line.
    Peek {
        definitions: Vec<Definition>,
        index: usize,
        scroll: usize,
    },
    /// The author's PR or commit description.
    Description {
        scroll: usize,
    },
    /// The review to post, with the comment the keys act on.
    Submit {
        selected: usize,
    },
    HerdrSend {
        terminals: Vec<HerdrTerminal>,
        selected_terminal: usize,
        list_state: ListState,
        note_input: String,
        loading: bool,
        error: Option<String>,
    },
}

/// A line in the code pane, relative to its step so it survives re-layout.
#[derive(Debug, Clone, Copy)]
struct Place {
    item: ItemId,
    line: usize,
    screen_row: usize,
}

pub struct AppState {
    pub map: Arc<ReviewMap>,
    pub ai: Option<AiEnrichment>,
    pub ai_backend_name: String,
    pub ai_run: AiRun,
    /// A key that throws something away was pressed; pressing it again means it.
    pub confirm: Option<KeyCode>,
    pub review: ReviewPanel,
    /// The AI's flags and the review's open issues, as shown in the code.
    pub flags: HashMap<ItemId, Vec<RiskFlag>>,
    pub concept_focus: Option<usize>,

    pub group_mode: GroupMode,
    pub focus: FocusPane,
    pub hide_noise: bool,
    pub hide_tests: bool,
    pub unreviewed_only: bool,
    pub hazards_only: bool,
    /// Show only the changes that matter most.
    pub key_only: bool,
    /// Optional Subgraph Focus Mode (`f`): show only this symbol + its direct callers/callees/tests.
    pub subgraph_focus: Option<ItemId>,
    pub search_active: bool,
    pub search_query: String,

    /// Code & AI pane viewing toggles
    pub zoom_code: bool,
    pub zoom_ai_drawer: bool,
    pub pre_zoom_focus: FocusPane,
    pub wrap_code: bool,
    pub expand_full_symbol: bool,
    pub code_h_scroll: usize,

    pub collapsed_groups: HashSet<String>,
    pub reviewed: HashSet<ItemId>,

    pub rows: Vec<MapRow>,
    pub selected_row: usize,
    pub map_list_state: ListState,

    pub code_view: Option<CodeViewTarget>,
    pub code_scroll: usize,
    pub doc: Doc,
    /// Group the document was built from.
    doc_key: String,
    /// Row of `doc` the reader is on.
    pub cursor: usize,
    /// The other end of the selected lines, a row of `doc` as well.
    pub select_from: Option<usize>,
    /// The reviewer's comments on the pull request.
    pub pull: PullPanel,
    /// Visible height of the code pane, as of the last frame.
    pub code_height: usize,
    pub links: LinkIndex,
    folds: HashMap<ItemId, bool>,
    /// Constants shown inside another step of the current view, mapped to that step.
    attached_to: HashMap<ItemId, ItemId>,
    /// The current view's steps that hold constants.
    combined: HashMap<ItemId, FlowStep>,
    story_index: HashMap<ItemId, usize>,
    back_stack: Vec<Place>,
    forward_stack: Vec<Place>,

    pub ai_drawer_open: bool,
    pub ai_input_active: bool,
    pub ai_input: String,
    pub qa_history: Vec<QaEntry>,
    pub qa_scroll: usize,
    /// Keep the newest question at the top of the drawer until the reader scrolls.
    pub qa_show_latest: bool,
    /// The AI's conversation that `?` asks in and `A` opens.
    pub ai_session_id: Option<String>,

    pub modal: ModalState,
    pub status_toast: Option<String>,
    pub should_quit: bool,
    pub dirty: bool,
}

impl AppState {
    pub fn new(map: ReviewMap, ai_backend_name: String) -> Self {
        let reviewed = load_reviewed_items(&map);
        let cached_ai = load_cached_concepts(&map);
        let review = ReviewPanel::new(load_review(&map));
        let (pull, drafts_error) = PullPanel::new(&map.target);
        let mut collapsed_groups = HashSet::new();

        // Skimmable stories start closed; on big changes the outline starts as a list of stories
        let big = map.stories.iter().map(|s| s.steps.len()).sum::<usize>() > 120;
        for (idx, story) in map.stories.iter().enumerate() {
            let skim = matches!(story.kind, StoryKind::Mechanical | StoryKind::Tests);
            if idx > 0 && (skim || big) {
                collapsed_groups.insert(format!("flow:{idx}"));
            }
        }
        if map.items.len() > 25 && map.items.iter().any(|i| !i.category.is_noise()) {
            collapsed_groups.insert(format!("cat:{}", ImpactCategory::MechanicalRipple.title()));
            collapsed_groups.insert(format!("cat:{}", ImpactCategory::DocsAndConfig.title()));
        }

        let links = LinkIndex::new(&map);
        let story_index = map
            .stories
            .iter()
            .enumerate()
            .flat_map(|(i, story)| story.steps.iter().flat_map(FlowStep::parts).map(move |id| (id, i)))
            .collect();
        let restored_count = reviewed.len();
        let restored = match (restored_count, &cached_ai) {
            (0, None) => None,
            (r, None) => Some(format!("Restored {r} reviewed changes")),
            (0, Some(ai)) => Some(format!("Restored {}'s answer, 3 shows it", ai.backend)),
            (r, Some(ai)) => {
                Some(format!("Restored {r} reviewed changes and {}'s answer", ai.backend))
            }
        };
        let described = map.target.description.is_some();
        let unsent = pull.drafts.comments.len();
        let unsent = (unsent > 0).then(|| format!("{}, S shows them", count(unsent, "unsent comment")));
        let startup_msg = drafts_error
            .or(unsent)
            .or(restored)
            .or(described.then(|| "i shows the author's description".to_string()));

        let mut state = Self {
            map: Arc::new(map),
            ai: cached_ai,
            ai_backend_name,
            ai_run: AiRun::Idle,
            confirm: None,
            review,
            flags: HashMap::new(),
            concept_focus: None,
            group_mode: GroupMode::Flow,
            focus: FocusPane::Map,
            hide_noise: false,
            hide_tests: false,
            unreviewed_only: false,
            hazards_only: false,
            key_only: false,
            subgraph_focus: None,
            search_active: false,
            search_query: String::new(),
            zoom_code: false,
            zoom_ai_drawer: false,
            pre_zoom_focus: FocusPane::Map,
            wrap_code: false,
            expand_full_symbol: false,
            code_h_scroll: 0,
            collapsed_groups,
            reviewed,
            rows: Vec::new(),
            selected_row: 0,
            map_list_state: ListState::default(),
            code_view: None,
            code_scroll: 0,
            doc: Doc::default(),
            doc_key: String::new(),
            cursor: 0,
            select_from: None,
            pull,
            code_height: 40,
            links,
            folds: HashMap::new(),
            attached_to: HashMap::new(),
            combined: HashMap::new(),
            story_index,
            back_stack: Vec::new(),
            forward_stack: Vec::new(),
            ai_drawer_open: false,
            ai_input_active: false,
            ai_input: String::new(),
            qa_history: Vec::new(),
            qa_scroll: 0,
            qa_show_latest: true,
            ai_session_id: None,
            modal: ModalState::None,
            status_toast: startup_msg,
            should_quit: false,
            dirty: true,
        };

        state.flags = all_flags(&state);
        state.rebuild_rows();
        state.select_row(0);
        state
    }

    /// Shows what the AI flags now in the code.
    pub fn refresh_flags(&mut self) {
        self.flags = all_flags(self);
        self.refresh_code();
    }

    /// Lays the code out again after something shown in it changed.
    pub fn refresh_code(&mut self) {
        if self.group_mode != GroupMode::Review
            && matches!(self.code_view, Some(CodeViewTarget::Story))
        {
            // The line itself, since an old and a new one can have the same number
            let code = |row: &DocRow| match row.line {
                DocLine::Code { item, index } => Some((row.step, item, index)),
                _ => None,
            };
            let above = self.doc.rows.iter().take(self.cursor + 1).rev();
            let on_text = matches!(
                self.doc.rows.get(self.cursor).map(|r| &r.line),
                Some(DocLine::Code { .. } | DocLine::Draft(..))
            );
            let line = above.take_while(|r| !matches!(r.line, DocLine::Header)).find_map(code);
            let offset = self.cursor.saturating_sub(self.code_scroll);
            self.rebuild_doc();
            let same = |row: &DocRow| code(row).is_some_and(|c| Some(c) == line);
            if let Some(row) = self.doc.rows.iter().position(same).filter(|_| on_text) {
                self.cursor = row;
                self.code_scroll = row.saturating_sub(offset);
            }
        } else if !self.rows.is_empty() {
            // Something else is open, but going back must not show what is gone
            self.doc_key.clear();
            self.refresh_doc();
            self.cursor = self.cursor.min(self.doc.rows.len().saturating_sub(1));
        }
        self.dirty = true;
    }

    pub fn current_item_id(&self) -> Option<ItemId> {
        if self.group_mode == GroupMode::Review {
            return self.review.issue().and_then(|f| f.item);
        }
        if self.focus == FocusPane::Map {
            if let Some(id) = self.selected_map_item_id() {
                return Some(id);
            }
        }
        match &self.code_view {
            Some(CodeViewTarget::Story) => self.step_at_cursor(),
            Some(CodeViewTarget::ExternalCaller { from_item, .. }) => Some(*from_item),
            Some(CodeViewTarget::ConceptOverview(ci)) => self
                .ai
                .as_ref()
                .and_then(|ai| ai.concepts.get(*ci))
                .and_then(|ch| ch.item_ids.first().copied()),
            None => self.selected_map_item_id(),
        }
    }

    /// The step an item is shown in: itself, or the step a constant is attached to.
    pub fn host_of(&self, id: ItemId) -> Option<ItemId> {
        Some(self.attached_to.get(&id).copied().unwrap_or(id))
    }

    fn parts_of(&self, step: ItemId) -> Vec<ItemId> {
        self.combined
            .get(&step)
            .map_or_else(|| vec![step], |s| s.parts().collect())
    }

    /// A step is done once everything shown in it is.
    pub fn step_done(&self, step: ItemId) -> bool {
        self.parts_of(step).iter().all(|id| self.reviewed.contains(id))
    }

    pub fn step_label(&self, step: ItemId) -> String {
        match self.combined.get(&step) {
            Some(s) => s.label(&self.map.items),
            None => self.map.items[step].label(),
        }
    }

    /// Added and removed lines, including the constants shown with the step.
    pub fn step_size(&self, step: ItemId) -> (usize, usize) {
        let parts = self.parts_of(step);
        let items = parts.iter().map(|&id| &self.map.items[id]);
        items.fold((0, 0), |(a, d), i| (a + i.additions, d + i.deletions))
    }

    /// The key changes, which only the AI picks; empty until it has.
    pub fn key_set(&self) -> HashSet<ItemId> {
        self.ai.as_ref().map(AiEnrichment::key_set).unwrap_or_default()
    }

    /// Why there are no key changes to show, if there aren't.
    pub fn no_key_changes(&self) -> Option<String> {
        let name = &self.ai_backend_name;
        match &self.ai {
            Some(ai) if ai.key_steps.is_empty() => Some(format!("{} picked none", ai.backend)),
            Some(_) => None,
            None if self.is_waiting() => Some(format!("{name} is still picking them")),
            None if name == "none" => Some("need the AI, which is off".into()),
            None => Some(format!("only after {name} has run, C starts it")),
        }
    }

    /// The Concepts tab is open but the AI hasn't answered.
    pub fn concepts_pending(&self) -> bool {
        self.group_mode == GroupMode::Concepts && self.ai.is_none()
    }

    /// Letters go into a text field instead of being shortcuts.
    pub fn is_typing(&self) -> bool {
        self.search_active || (self.ai_drawer_open && self.ai_input_active)
    }

    /// Answered questions that `session` doesn't hold, oldest first.
    pub fn questions_outside(&self, session: Option<&str>) -> Vec<(String, String)> {
        self.qa_history
            .iter()
            .filter(|e| !e.pending && !e.failed)
            .filter(|e| session.is_none() || e.session.as_deref() != session)
            .map(|e| (format!("(about {}) {}", e.item_label, e.question), e.answer.clone()))
            .collect()
    }

    /// Something is on screen that changes by itself.
    pub fn is_waiting(&self) -> bool {
        matches!(self.ai_run, AiRun::Running(_))
    }

    /// The issue the reviewer is reading, if the review tab is open.
    pub fn review_issue(&self) -> Option<&Finding> {
        self.review.issue().filter(|_| self.group_mode == GroupMode::Review)
    }

    /// Something shows how long it has been running.
    pub fn is_ticking(&self) -> bool {
        self.is_waiting() || self.review.is_busy()
    }

    /// What narrows the view besides `s`: the key that turns it off, and what it does.
    pub fn active_filters(&self) -> Vec<(&'static str, String)> {
        let mut filters = Vec::new();
        if self.unreviewed_only {
            filters.push(("u", "unreviewed only".to_string()));
        }
        if self.hazards_only {
            filters.push(("!", "hazards only".to_string()));
        }
        if self.hide_tests {
            filters.push(("t", "no tests".to_string()));
        }
        if self.hide_noise {
            filters.push(("n", "no noise".to_string()));
        }
        if let Some(index) = self.concept_focus {
            filters.push(("f", format!("concept {} only", index + 1)));
        }
        if let Some(item) = self.subgraph_focus.and_then(|id| self.map.item(id)) {
            filters.push(("f", format!("{} and neighbors", truncate_str(&item.name, 20))));
        }
        if !self.search_query.is_empty() && !self.search_active {
            filters.push(("Esc", format!("matches {}", self.search_query)));
        }
        filters
    }

    pub fn esc_step(&self) -> Option<EscStep> {
        let filtered =
            self.unreviewed_only || self.hazards_only || self.hide_tests || self.hide_noise;
        let external = matches!(self.code_view, Some(CodeViewTarget::ExternalCaller { .. }));
        // The review tab doesn't show what filters hide
        let code = self.group_mode != GroupMode::Review;
        let steps = [
            (self.selection().is_some(), EscStep::Selection),
            (self.ai_drawer_open && self.zoom_ai_drawer, EscStep::AiFullScreen),
            (self.ai_drawer_open, EscStep::AiDrawer),
            (!code && self.zoom_code, EscStep::FullWidth),
            // Before the zoom, which was there when this code was opened
            (external, EscStep::UnchangedCode),
            (self.zoom_code, EscStep::FullWidth),
            (!self.search_query.is_empty(), EscStep::Search),
            (self.concept_focus.is_some(), EscStep::Concept),
            (self.subgraph_focus.is_some(), EscStep::Neighbors),
            (filtered, EscStep::Filters),
        ];
        let undoable = |step| code || matches!(step, EscStep::AiFullScreen | EscStep::AiDrawer | EscStep::FullWidth);
        steps.into_iter().find(|(applies, step)| *applies && undoable(*step)).map(|(_, step)| step)
    }

    /// Undoes one thing, the one the footer names.
    pub fn escape(&mut self) {
        let Some(step) = self.esc_step() else {
            return;
        };
        match step {
            EscStep::Selection => self.select_from = None,
            EscStep::AiFullScreen => self.zoom_ai_drawer = false,
            EscStep::AiDrawer => {
                self.ai_drawer_open = false;
                self.ai_input_active = false;
                if self.focus == FocusPane::AiDrawer {
                    self.focus = FocusPane::Code;
                }
            }
            EscStep::UnchangedCode => self.navigate_back(),
            EscStep::FullWidth => {
                self.zoom_code = false;
                self.focus = self.pre_zoom_focus;
            }
            EscStep::Search => self.search_query.clear(),
            EscStep::Concept => self.concept_focus = None,
            EscStep::Neighbors => self.subgraph_focus = None,
            EscStep::Filters => {
                self.unreviewed_only = false;
                self.hazards_only = false;
                self.hide_tests = false;
                self.hide_noise = false;
            }
        }
        if matches!(
            step,
            EscStep::Search | EscStep::Concept | EscStep::Neighbors | EscStep::Filters
        ) {
            self.rebuild_rows();
        }
        self.dirty = true;
    }

    /// Takes in the AI's answer without moving the reader.
    pub fn ai_answered(&mut self, answer: AiEnrichment) {
        self.ai = Some(answer);
        self.flags = all_flags(self);
        self.ai_run = AiRun::Idle;
        self.concept_focus = None;
        let was_key_only = self.key_only;
        self.key_only &= !self.key_set().is_empty();
        if self.group_mode == GroupMode::Concepts {
            self.rebuild_rows();
            // Start at the first concept's overview
            self.leave_code();
            self.select_row(0);
        } else if was_key_only {
            // The AI's picks replace the ones shown
            self.rebuild_rows();
        } else if matches!(self.code_view, Some(CodeViewTarget::Story)) {
            self.rebuild_doc();
        }
        self.dirty = true;
    }

    pub fn toggle_key_only(&mut self) {
        if let Some(why) = self.no_key_changes() {
            self.status_toast = Some(format!("Key changes: {why}"));
            return;
        }
        self.key_only = !self.key_only;
        if self.key_only {
            self.collapsed_groups.clear();
            let key = self.key_set();
            let size = |id: &ItemId| self.map.items[*id].additions + self.map.items[*id].deletions;
            let total = self.map.stats.git_additions + self.map.stats.git_deletions;
            self.status_toast = Some(format!(
                "Only the {} changes that matter most, {} of {total} changed lines",
                key.len(),
                key.iter().map(size).sum::<usize>()
            ));
        }
        self.rebuild_rows();
    }

    /// Index of the story holding an item.
    pub fn story_of(&self, id: ItemId) -> Option<usize> {
        self.story_index.get(&id).copied()
    }

    /// The step the cursor is in, or the next one when it's on a heading.
    fn step_at_cursor(&self) -> Option<ItemId> {
        self.doc.rows.get(self.cursor..)?.iter().find_map(|r| r.step)
    }

    pub fn selected_concept_header(&self) -> Option<usize> {
        match self.rows.get(self.selected_row) {
            Some(MapRow::GroupHeader { concept_index, .. }) => *concept_index,
            _ => None,
        }
    }

    pub fn selected_map_item_id(&self) -> Option<ItemId> {
        match self.rows.get(self.selected_row) {
            Some(MapRow::Item { id, .. }) => Some(*id),
            _ => None,
        }
    }

    pub fn rebuild_rows(&mut self) {
        let previous = self.rows.get(self.selected_row).cloned();
        let query = self.search_query.trim().to_ascii_lowercase();

        let subgraph_set: Option<HashSet<ItemId>> = self.subgraph_focus.map(|center| {
            let mut s = HashSet::new();
            s.insert(center);
            if let Some(it) = self.map.item(center) {
                for &c in &it.callers {
                    s.insert(c);
                }
                for &c in &it.callees {
                    s.insert(c);
                }
                for &t in &it.covering_tests {
                    s.insert(t);
                }
            }
            s
        });

        let concept_set: Option<HashSet<ItemId>> = self.concept_focus.and_then(|ci| {
            self.ai
                .as_ref()
                .and_then(|ai| ai.concepts.get(ci))
                .map(|ch| ch.item_ids.iter().copied().collect())
        });

        let key_set = self.key_only.then(|| self.key_set());
        let visible_ids: Vec<ItemId> = self
            .map
            .reading_order
            .iter()
            .copied()
            .filter(|&id| {
                let Some(item) = self.map.item(id) else {
                    return false;
                };
                if let Some(sub) = &subgraph_set {
                    if !sub.contains(&id) {
                        return false;
                    }
                }
                if let Some(cset) = &concept_set {
                    if !cset.contains(&id) {
                        return false;
                    }
                }
                if key_set.as_ref().is_some_and(|key| !key.contains(&id)) {
                    return false;
                }
                if self.hide_noise && item.category.is_noise() {
                    return false;
                }
                if self.hide_tests && item.category == ImpactCategory::Tests {
                    return false;
                }
                if self.unreviewed_only && self.reviewed.contains(&id) {
                    return false;
                }
                if self.hazards_only {
                    let has_static = !item.hazards.is_empty();
                    let has_ai = self.flags.contains_key(&id);
                    if !has_static && !has_ai {
                        return false;
                    }
                }
                if !query.is_empty() {
                    let meta_hit = item.qualified_name.to_ascii_lowercase().contains(&query)
                        || item.file_path.to_ascii_lowercase().contains(&query)
                        || item.crate_name.to_ascii_lowercase().contains(&query)
                        || item.name.to_ascii_lowercase().contains(&query);
                    let body_hit = !meta_hit
                        && item.diff_lines.iter().any(|dl| {
                            matches!(dl.kind, DiffLineKind::Added | DiffLineKind::Removed)
                                && dl.text.to_ascii_lowercase().contains(&query)
                        });
                    if !meta_hit && !body_hit {
                        return false;
                    }
                }
                true
            })
            .collect();

        let mut rows = Vec::new();

        match self.group_mode {
            // Has its own list
            GroupMode::Review => {}
            GroupMode::Impact => {
                for cat in ImpactCategory::all() {
                    let ids: Vec<ItemId> = visible_ids
                        .iter()
                        .copied()
                        .filter(|&id| self.map.items[id].category == cat)
                        .collect();
                    if ids.is_empty() {
                        continue;
                    }
                    let key = format!("cat:{}", cat.title());
                    rows.extend(self.plain_group(key, cat.title().to_string(), None, ids));
                }
            }
            GroupMode::Flow => {
                let visible: HashSet<ItemId> = visible_ids.iter().copied().collect();
                for idx in 0..self.map.stories.len() {
                    rows.extend(self.story_rows(idx, "", &visible));
                }
            }
            GroupMode::Concepts => {
                if let Some(ai) = self.ai.as_ref() {
                    let visible: HashSet<ItemId> = visible_ids.iter().copied().collect();
                    for (idx, concept) in ai.concepts.iter().enumerate() {
                        if self.concept_focus.is_none_or(|focus| focus == idx) {
                            rows.extend(self.concept_rows(
                                Some(idx),
                                format!("{}. {}", idx + 1, concept.title),
                                Some(concept.intent.clone()),
                                &concept.stories,
                                &visible,
                            ));
                        }
                    }
                    if self.concept_focus.is_none() {
                        let placed: HashSet<usize> =
                            ai.concepts.iter().flat_map(|c| &c.stories).copied().collect();
                        let rest: Vec<usize> = (0..self.map.stories.len())
                            .filter(|s| !placed.contains(s))
                            .collect();
                        let title = "Everything else".to_string();
                        rows.extend(self.concept_rows(None, title, None, &rest, &visible));
                    }
                }
            }
            GroupMode::Crate => {
                let mut by_crate: BTreeMap<String, Vec<ItemId>> = BTreeMap::new();
                for id in visible_ids {
                    by_crate
                        .entry(self.map.items[id].crate_name.clone())
                        .or_default()
                        .push(id);
                }
                for (crate_name, ids) in by_crate {
                    let key = format!("crate:{crate_name}");
                    rows.extend(self.plain_group(key, crate_name, None, ids));
                }
            }
            GroupMode::Files => {
                let mut by_file: BTreeMap<String, Vec<ItemId>> = BTreeMap::new();
                for id in visible_ids {
                    by_file
                        .entry(self.map.items[id].file_path.clone())
                        .or_default()
                        .push(id);
                }
                for (path, mut ids) in by_file {
                    ids.sort_by_key(|&id| self.map.items[id].start_line());
                    let key = format!("file:{path}");
                    rows.extend(self.plain_group(key, path, None, ids));
                }
            }
        }

        self.attached_to.clear();
        self.combined.clear();
        for row in &rows {
            let MapRow::GroupHeader { steps, .. } = row else {
                continue;
            };
            for step in steps.iter().filter(|s| !s.attached.is_empty()) {
                for &part in &step.attached {
                    self.attached_to.insert(part, step.item);
                }
                self.combined.insert(step.item, step.clone());
            }
        }
        // Counted here because it takes the combined steps above
        for row in &mut rows {
            if let MapRow::GroupHeader { steps, reviewed_count, .. } = row {
                *reviewed_count = steps.iter().filter(|s| self.step_done(s.item)).count();
            }
        }
        self.rows = rows;
        self.doc_key.clear();

        if self.rows.is_empty() {
            self.selected_row = 0;
            self.map_list_state.select(None);
            *self.map_list_state.offset_mut() = 0;
            self.code_view = None;
            self.dirty = true;
            return;
        }
        let same_row = previous.and_then(|prev| {
            self.rows.iter().position(|r| match (r, &prev) {
                (MapRow::Item { id: a, .. }, MapRow::Item { id: b, .. }) => a == b,
                (MapRow::GroupHeader { key: a, .. }, MapRow::GroupHeader { key: b, .. }) => a == b,
                _ => false,
            })
        });
        let kept = same_row.is_some();
        let row = same_row.unwrap_or_else(|| {
            let first_item = |r: &MapRow| matches!(r, MapRow::Item { .. });
            self.rows.iter().position(first_item).unwrap_or(0)
        });
        if !kept || self.map_list_state.offset() >= self.rows.len() {
            *self.map_list_state.offset_mut() = 0;
        }
        self.selected_row = row;
        self.map_list_state.select(Some(row));
        if kept && matches!(self.code_view, Some(CodeViewTarget::ExternalCaller { .. })) {
            self.dirty = true;
            return;
        }
        self.sync_code_view_to_selection();
    }

    /// Shows the selected row's group in the code pane, scrolled to the selected step.
    fn sync_code_view_to_selection(&mut self) {
        self.dirty = true;
        if let Some(MapRow::GroupHeader {
            concept_index: Some(ci),
            ..
        }) = self.rows.get(self.selected_row)
        {
            let shown = Some(*ci);
            let current = match self.code_view {
                Some(CodeViewTarget::ConceptOverview(c)) => Some(c),
                _ => None,
            };
            if current != shown {
                self.code_view = shown.map(CodeViewTarget::ConceptOverview);
                self.code_scroll = 0;
                self.code_h_scroll = 0;
            }
            return;
        }
        self.refresh_doc();
        self.code_view = Some(CodeViewTarget::Story);
        let target = self
            .selected_map_item_id()
            .and_then(|id| self.doc.header_of.get(&id).copied());
        self.cursor = target.unwrap_or(0);
        // The first step keeps the story's heading in view
        let first = self.doc.rows.iter().position(|r| r.step.is_some());
        self.code_scroll = if target == first { 0 } else { self.cursor };
        self.code_h_scroll = 0;
    }

    /// Rebuilds the document when the selected group (or anything shown in it) changed.
    fn refresh_doc(&mut self) {
        let header = self.rows[..=self.selected_row]
            .iter()
            .rev()
            .find(|r| matches!(r, MapRow::GroupHeader { .. }));
        let Some(MapRow::GroupHeader {
            key,
            title,
            subtitle,
            steps,
            ..
        }) = header
        else {
            return;
        };
        if *key == self.doc_key {
            return;
        }
        let no_key = HashMap::new();
        let drafts = self.pull.visible(&self.map.target);
        self.select_from = None;
        self.doc = Doc::build(
            &self.map,
            steps,
            &DocOptions {
                title,
                subtitle: subtitle.as_deref(),
                full: self.expand_full_symbol,
                reviewed: &self.reviewed,
                folds: &self.folds,
                flags: &self.flags,
                key: self.ai.as_ref().map_or(&no_key, |ai| &ai.key_steps),
                drafts: &drafts,
            },
        );
        self.doc_key = key.clone();
    }

    /// Rebuilds the document in place, keeping the cursor on the same code.
    fn rebuild_doc(&mut self) {
        let step = self.doc.rows.get(self.cursor).and_then(|r| r.step);
        let line = self.cursor_file_line();
        let offset = self.cursor.saturating_sub(self.code_scroll);
        self.doc_key.clear();
        self.refresh_doc();
        let header = step.and_then(|id| self.doc.header_of.get(&id).copied());
        let same_line = line.and_then(|target| {
            (0..self.doc.rows.len()).find(|&i| {
                self.doc.rows[i].step == step && self.file_line_of(i).is_some_and(|l| l >= target)
            })
        });
        self.cursor = same_line
            .or(header)
            .unwrap_or(0)
            .min(self.doc.rows.len().saturating_sub(1));
        self.code_scroll = self.cursor.saturating_sub(offset);
        self.dirty = true;
    }

    fn plain_group(
        &self,
        key: String,
        title: String,
        subtitle: Option<String>,
        ids: Vec<ItemId>,
    ) -> Vec<MapRow> {
        let steps = ids.into_iter().map(|item| FlowStep {
            item,
            depth: 0,
            parent: None,
            attached: Vec::new(),
        });
        self.group_rows(Group {
            key,
            title,
            subtitle,
            steps: group_constants(&self.map.items, steps.collect()),
            kind: StoryKind::Behavior,
            concept_index: None,
        })
    }

    fn visible_steps(&self, story: usize, visible: &HashSet<ItemId>) -> Vec<FlowStep> {
        let steps = &self.map.stories[story].steps;
        keep_steps(steps, |s| s.parts().any(|id| visible.contains(&id)))
    }

    /// A story as a group; empty when filters hide all of it.
    fn story_rows(&self, index: usize, indent: &str, visible: &HashSet<ItemId>) -> Vec<MapRow> {
        let story = &self.map.stories[index];
        let steps = self.visible_steps(index, visible);
        if steps.is_empty() {
            return Vec::new();
        }
        self.group_rows(Group {
            key: format!("flow:{index}"),
            title: format!("{indent}{}. {}", index + 1, story.title),
            subtitle: Some(if self.key_only && steps.len() < story.steps.len() {
                let (shown, all) = (steps.len(), story.steps.len());
                format!("{shown} of {all} steps, s shows the rest  ({})", story.subtitle)
            } else {
                story.subtitle.clone()
            }),
            steps,
            kind: story.kind,
            concept_index: None,
        })
    }

    /// A heading for the whole concept, then its stories as in the Flow view.
    fn concept_rows(
        &self,
        index: Option<usize>,
        title: String,
        subtitle: Option<String>,
        stories: &[usize],
        visible: &HashSet<ItemId>,
    ) -> Vec<MapRow> {
        let steps: Vec<FlowStep> = stories
            .iter()
            .flat_map(|&s| self.visible_steps(s, visible))
            .collect();
        if steps.is_empty() {
            return Vec::new();
        }
        let key = index.map_or("concept:other".to_string(), |i| format!("concept:{i}"));
        let collapsed = self.collapsed_groups.contains(&key);
        let mut rows = vec![MapRow::GroupHeader {
            key,
            title,
            subtitle,
            reviewed_count: 0,
            steps,
            kind: StoryKind::Behavior,
            collapsed,
            concept_index: index,
        }];
        if !collapsed {
            for &s in stories {
                rows.extend(self.story_rows(s, "  ", visible));
            }
        }
        rows
    }

    fn group_rows(&self, group: Group) -> Vec<MapRow> {
        let collapsed = self.collapsed_groups.contains(&group.key);
        let depths: Vec<usize> = group.steps.iter().map(|s| s.depth).collect();
        let items: Vec<MapRow> = if collapsed {
            Vec::new()
        } else {
            tree_prefixes_for(&depths)
                .into_iter()
                .zip(&group.steps)
                .map(|(prefix, s)| MapRow::Item { id: s.item, prefix })
                .collect()
        };
        let mut rows = vec![MapRow::GroupHeader {
            key: group.key,
            title: group.title,
            subtitle: group.subtitle,
            reviewed_count: 0,
            steps: group.steps,
            kind: group.kind,
            collapsed,
            concept_index: group.concept_index,
        }];
        rows.extend(items);
        rows
    }

    pub fn select_row(&mut self, row: usize) {
        if self.rows.is_empty() {
            return;
        }
        self.selected_row = row.min(self.rows.len() - 1);
        self.map_list_state.select(Some(self.selected_row));
        self.sync_code_view_to_selection();
    }

    pub fn move_selection(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let next = self.selected_row.saturating_add_signed(delta);
        self.select_row(next);
    }

    /// Jumps to the previous (`delta < 0`) or next (`delta > 0`) group header (`{` / `}`).
    pub fn jump_group_header(&mut self, forward: bool) {
        if self.rows.is_empty() {
            return;
        }
        let is_header = |i: &usize| matches!(self.rows[*i], MapRow::GroupHeader { .. });
        let target = if forward {
            (self.selected_row + 1..self.rows.len()).find(is_header)
        } else {
            (0..self.selected_row).rev().find(is_header)
        };
        if let Some(row) = target {
            self.select_row(row);
        }
    }

    /// Moves to the next or previous step of the story, from either pane.
    pub fn jump_step(&mut self, forward: bool) {
        if self.focus != FocusPane::Code {
            self.move_selection(if forward { 1 } else { -1 });
            return;
        }
        let is_header = |i: &usize| matches!(self.doc.rows[*i].line, DocLine::Header);
        let target = if forward {
            (self.cursor + 1..self.doc.rows.len()).find(is_header)
        } else {
            (0..self.cursor.min(self.doc.rows.len())).rev().find(is_header)
        };
        if let Some(row) = target {
            self.cursor = row;
            self.code_scroll = row;
            self.select_cursor_step();
        }
    }

    pub fn toggle_selected_group(&mut self) {
        if let Some(MapRow::GroupHeader { key, .. }) = self.rows.get(self.selected_row).cloned() {
            if !self.collapsed_groups.remove(&key) {
                self.collapsed_groups.insert(key);
            }
            self.rebuild_rows();
        }
    }

    /// Toggles collapsing/expanding all visible groups (`c`) — great for getting a quick
    /// file-level or chapter-level overview in `4:Files`, `3:Crate`, and `2:Chapters`.
    pub fn toggle_collapse_all_groups(&mut self) {
        let keys: Vec<(String, bool)> = self
            .rows
            .iter()
            .filter_map(|r| match r {
                MapRow::GroupHeader { key, collapsed, .. } => Some((key.clone(), *collapsed)),
                _ => None,
            })
            .collect();
        if keys.is_empty() {
            return;
        }
        let any_expanded = keys.iter().any(|(_, collapsed)| !collapsed);
        if any_expanded {
            for (k, _) in keys {
                self.collapsed_groups.insert(k);
            }
            // Stay on the group being read rather than losing the place
            let header = (0..=self.selected_row)
                .rev()
                .find(|&i| matches!(self.rows[i], MapRow::GroupHeader { .. }));
            self.selected_row = header.unwrap_or(0);
            self.status_toast = Some("Folded all, c opens them again".into());
        } else {
            for (k, _) in keys {
                self.collapsed_groups.remove(&k);
            }
        }
        self.rebuild_rows();
    }

    pub fn jump_to_top(&mut self) {
        match self.focus {
            FocusPane::Map => {
                *self.map_list_state.offset_mut() = 0;
                self.select_row(0);
            }
            FocusPane::Code => self.scroll_code(-1_000_000),
            FocusPane::AiDrawer => {
                self.qa_show_latest = false;
                self.qa_scroll = 0;
            }
        }
        self.dirty = true;
    }

    pub fn jump_to_bottom(&mut self) {
        match self.focus {
            FocusPane::Map => {
                self.select_row(usize::MAX);
            }
            FocusPane::Code => {
                self.scroll_code(1_000_000);
            }
            FocusPane::AiDrawer => {
                self.qa_show_latest = false;
                self.qa_scroll = usize::MAX;
            }
        }
        self.dirty = true;
    }

    /// Bulk-marks an entire group header as reviewed (or unreviewed if all are already reviewed).
    pub fn bulk_toggle_group_reviewed(&mut self) {
        let Some(MapRow::GroupHeader {
            title, steps, ..
        }) = self.rows.get(self.selected_row).cloned()
        else {
            self.status_toast = Some("Move cursor onto a group header to bulk-mark with [M]".into());
            return;
        };
        let item_ids: Vec<ItemId> = steps
            .iter()
            .flat_map(FlowStep::parts)
            .collect();
        let all_done = item_ids.iter().all(|id| self.reviewed.contains(id));
        if all_done {
            for id in &item_ids {
                self.reviewed.remove(id);
            }
            self.status_toast = Some(format!("Unmarked {} items in `{title}`", item_ids.len()));
        } else {
            for id in &item_ids {
                self.reviewed.insert(*id);
            }
            self.status_toast = Some(format!("Marked {} items reviewed in `{title}`", item_ids.len()));
        }
        save_reviewed_items(&self.map, &self.reviewed);
        self.rebuild_rows();
    }

    /// Fixes the `r`/`R` bug with `[u]` (`unreviewed_only`):
    /// captures whether the current item disappeared from `rows` so we never skip the next item!
    pub fn toggle_reviewed(&mut self, advance_next: bool) {
        let Some(id) = self.current_item_id() else {
            return;
        };
        let now_reviewed = !self.step_done(id);
        for part in self.parts_of(id) {
            if now_reviewed {
                self.reviewed.insert(part);
            } else {
                self.reviewed.remove(&part);
            }
        }
        self.folds.remove(&id);
        save_reviewed_items(&self.map, &self.reviewed);

        let disappeared = self.unreviewed_only && now_reviewed;
        self.select_item_row(id);
        self.rebuild_rows();

        if advance_next {
            if disappeared {
                // Under `[u]`, the reviewed item was removed and `selected_row` already shifted onto
                // the next row (which may be a group header or the next unreviewed item!).
                self.select_item_at_or_after(self.selected_row);
            } else {
                self.jump_next_unreviewed();
            }
        }
    }

    fn all_done_message(&self) -> String {
        if self.key_only {
            "All key changes reviewed. s shows the rest.".into()
        } else {
            "All visible items marked reviewed!".into()
        }
    }

    fn select_item_at_or_after(&mut self, start_idx: usize) {
        if self.rows.is_empty() {
            self.status_toast = Some(self.all_done_message());
            return;
        }
        let len = self.rows.len();
        for offset in 0..len {
            let idx = (start_idx + offset) % len;
            if let MapRow::Item { id, .. } = self.rows[idx] {
                if !self.step_done(id) {
                    self.select_row(idx);
                    return;
                }
            }
        }
        self.status_toast = Some(self.all_done_message());
    }

    pub fn jump_next_unreviewed(&mut self) {
        if self.rows.is_empty() {
            return;
        }
        let start = (self.selected_row + 1) % self.rows.len();
        self.select_item_at_or_after(start);
    }

    /// Selects the search hit whose name fits best; without one, the first hit stays selected.
    pub fn select_best_match(&mut self) {
        let query = self.search_query.trim().to_ascii_lowercase();
        if query.is_empty() {
            return;
        }
        let mut best: Option<(u8, String, ItemId, ItemId)> = None;
        for row in &self.rows {
            let MapRow::GroupHeader { key, steps, .. } = row else {
                continue;
            };
            for (host, part) in steps.iter().flat_map(|s| s.parts().map(|p| (s.item, p))) {
                let item = &self.map.items[part];
                let name = item.name.to_ascii_lowercase();
                let rank = if name == query || item.label().to_ascii_lowercase() == query {
                    0
                } else if name.starts_with(&query) {
                    1
                } else if name.contains(&query) {
                    2
                } else {
                    continue;
                };
                // Later groups win ties: a concept's own heading comes before its stories
                if best.as_ref().is_none_or(|(r, _, _, id)| rank < *r || *id == part) {
                    best = Some((rank, key.clone(), host, part));
                }
            }
        }
        let Some((_, key, target, part)) = best else {
            return;
        };
        if self.collapsed_groups.remove(&key) {
            self.rebuild_rows();
        }
        let is_target = |r: &MapRow| matches!(r, MapRow::Item { id, .. } if *id == target);
        if let Some(row) = self.rows.iter().position(is_target) {
            self.select_row(row);
            self.show_part(part);
        }
    }

    /// Puts the cursor on a constant shown inside the selected step.
    fn show_part(&mut self, part: ItemId) {
        if !self.attached_to.contains_key(&part) {
            return;
        }
        let is_part = |r: &DocRow| matches!(r.line, DocLine::Code { item, .. } if item == part);
        if let Some(row) = self.doc.rows.iter().position(is_part) {
            self.cursor = row;
        }
    }

    pub fn jump_to_item(&mut self, target_id: ItemId, record_history: bool) {
        if record_history {
            if let Some(place) = self.current_place().filter(|p| p.item != target_id) {
                self.back_stack.push(place);
                self.forward_stack.clear();
            }
        }

        // Constants live inside another step
        let wanted = target_id;
        let target_id = self.host_of(target_id).unwrap_or(target_id);

        // If target is hidden by a filter or collapsed group (in ANY mode, including Chapters!),
        // clear the blocking constraint so Map & Code stay 100% synchronized.
        let mut need_rebuild = false;
        if let Some(item) = self.map.item(target_id) {
            let shown = |s: &FlowStep| s.item == target_id;
            let listed = self.rows.iter().any(
                |r| matches!(r, MapRow::GroupHeader { steps, .. } if steps.iter().any(shown)),
            );
            if self.key_only && !listed {
                self.key_only = false;
                self.status_toast = Some("Showing everything again. s: key changes only".into());
                need_rebuild = true;
            }
            if self.hide_noise && item.category.is_noise() {
                self.hide_noise = false;
                need_rebuild = true;
            }
            if self.hide_tests && item.category == ImpactCategory::Tests {
                self.hide_tests = false;
                need_rebuild = true;
            }
            if self.unreviewed_only && self.reviewed.contains(&target_id) {
                self.unreviewed_only = false;
                need_rebuild = true;
            }
            if self.hazards_only && item.hazards.is_empty() {
                self.hazards_only = false;
                need_rebuild = true;
            }
            if !self.search_query.is_empty() {
                self.search_query.clear();
                need_rebuild = true;
            }
            if self.concept_focus.is_some()
                && !self
                    .rows
                    .iter()
                    .any(|r| matches!(r, MapRow::Item { id, .. } if *id == target_id))
            {
                self.concept_focus = None;
                need_rebuild = true;
            }
            if self.subgraph_focus.is_some()
                && !self
                    .rows
                    .iter()
                    .any(|r| matches!(r, MapRow::Item { id, .. } if *id == target_id))
            {
                self.subgraph_focus = None;
                need_rebuild = true;
            }
            // Open just the group holding the target
            // (in Concepts, a story inside a concept)
            if let Some(story) = self.story_of(target_id) {
                need_rebuild |= self.collapsed_groups.remove(&format!("flow:{story}"));
            }
            let holder = self.rows.iter().find_map(|r| match r {
                MapRow::GroupHeader {
                    key,
                    steps,
                    collapsed: true,
                    ..
                } if steps.iter().any(|s| s.item == target_id) => Some(key.clone()),
                _ => None,
            });
            if let Some(key) = holder {
                self.collapsed_groups.remove(&key);
                need_rebuild = true;
            } else if need_rebuild {
                self.collapsed_groups.clear();
            }
        }

        if need_rebuild {
            self.rebuild_rows();
        }
        let target_id = self.host_of(wanted).unwrap_or(wanted);

        if let Some(pos) = self
            .rows
            .iter()
            .position(|r| matches!(r, MapRow::Item { id, .. } if *id == target_id))
        {
            self.select_row(pos);
            self.show_part(wanted);
        }
        self.dirty = true;
    }

    pub fn navigate_back(&mut self) {
        if let Some(CodeViewTarget::ExternalCaller { from_item, .. }) = &self.code_view {
            let id = *from_item;
            self.jump_to_item(id, false);
            return;
        }
        if let Some(place) = self.back_stack.pop() {
            self.forward_stack.extend(self.current_place());
            self.return_to(place);
        }
    }

    pub fn navigate_forward(&mut self) {
        if let Some(place) = self.forward_stack.pop() {
            self.back_stack.extend(self.current_place());
            self.return_to(place);
        }
    }

    fn current_place(&self) -> Option<Place> {
        let item = self.current_item_id()?;
        let header = self.doc.header_of.get(&item).copied();
        Some(Place {
            item,
            line: self.cursor.saturating_sub(header.unwrap_or(self.cursor)),
            screen_row: self.cursor.saturating_sub(self.code_scroll),
        })
    }

    /// Puts the cursor back on the line that was left, at the same height on screen.
    fn return_to(&mut self, place: Place) {
        self.jump_to_item(place.item, false);
        let Some(&header) = self.doc.header_of.get(&place.item) else {
            return;
        };
        let row = header + place.line;
        // Folding or a different view may have shortened the step since
        if self.doc.rows.get(row).is_some_and(|r| r.step == Some(place.item)) {
            self.cursor = row;
            self.code_scroll = row.saturating_sub(place.screen_row);
        }
    }

    /// Opens an unchanged external blast-radius caller at the EXACT `head_ref` revision
    /// and centers the highlighted `▶` target line in the viewport!
    pub fn open_external_caller(&mut self, from_item: ItemId, ext: &BlastRadiusRef) {
        let lines = read_context_lines_at_target(&self.map.target, &ext.file_path, ext.line, 25);
        let focus_idx = lines
            .iter()
            .position(|(ln, _)| *ln == ext.line)
            .unwrap_or(0);
        self.code_view = Some(CodeViewTarget::ExternalCaller {
            from_item,
            file_path: ext.file_path.clone(),
            focus_line: ext.line,
            lines,
        });
        // Position focus line comfortably near the top third of the viewport (never off-screen!)
        self.code_scroll = focus_idx.saturating_sub(8);
        self.code_h_scroll = 0;
        self.focus = FocusPane::Code;
        self.dirty = true;
    }

    pub fn open_links_modal(&mut self) {
        let Some(id) = self.current_item_id() else {
            return;
        };
        let Some(item) = self.map.item(id) else {
            return;
        };

        let mut choices = Vec::new();
        for &caller in &item.callers {
            choices.push(LinkChoice::ChangedCaller(caller));
        }
        for &callee in &item.callees {
            choices.push(LinkChoice::ChangedCallee(callee));
        }
        for &test_id in &item.covering_tests {
            choices.push(LinkChoice::CoveringTest(test_id));
        }
        for ext in &item.unchanged_callers {
            choices.push(LinkChoice::ExternalCaller(ext.clone()));
        }

        if choices.is_empty() {
            self.status_toast = Some("No caller/callee/test links for this item".into());
            return;
        }

        let mut ls = ListState::default();
        ls.select(Some(0));
        self.modal = ModalState::Links {
            choices,
            selected: 0,
            list_state: ls,
        };
        self.dirty = true;
    }

    pub fn toggle_subgraph_focus(&mut self) {
        if self.concept_focus.is_some() {
            self.concept_focus = None;
            self.rebuild_rows();
            return;
        }
        // In `3:Concepts`, pressing `f` on a Concept header isolates JUST that concept!
        if self.group_mode == GroupMode::Concepts {
            if let Some(ci) = self.selected_concept_header() {
                self.concept_focus = Some(ci);
                self.collapsed_groups.remove(&format!("concept:{ci}"));
                self.rebuild_rows();
                return;
            }
        }

        if self.subgraph_focus.is_some() {
            self.subgraph_focus = None;
        } else if let Some(id) = self.current_item_id() {
            self.subgraph_focus = Some(id);
        }
        self.rebuild_rows();
    }

    /// Roughly how many rows a concept's overview takes; drawing it clamps to the real number.
    fn overview_lines(&self, concept: &AiConcept) -> usize {
        let rows = |text: &str| text.len() / 40 + 2;
        let notes: usize = concept
            .item_ids
            .iter()
            .map(|id| {
                let Some(ai) = &self.ai else { return 0 };
                let flags = ai.risk_flags.get(id).into_iter().flatten();
                let key = ai.key_steps.get(id).map_or(0, |k| rows(&k.why));
                flags.map(|f| rows(&f.reason)).sum::<usize>() + key
            })
            .sum();
        rows(&concept.intent) + notes + 2 * concept.stories.len() + 12
    }

    /// Moves the cursor in a story, or scrolls the other code views.
    pub fn scroll_code(&mut self, delta: isize) {
        self.dirty = true;
        let max_lines = match &self.code_view {
            Some(CodeViewTarget::Story) => {
                let last = self.doc.rows.len().saturating_sub(1);
                self.cursor = self.cursor.saturating_add_signed(delta).min(last);
                self.keep_cursor_visible(delta < 0);
                self.select_cursor_step();
                return;
            }
            Some(CodeViewTarget::ConceptOverview(ci)) => self
                .ai
                .as_ref()
                .and_then(|ai| ai.concepts.get(*ci))
                .map(|ch| self.overview_lines(ch))
                .unwrap_or(0),
            Some(CodeViewTarget::ExternalCaller { lines, .. }) => lines.len(),
            None => 0,
        };
        let max_scroll = max_lines.saturating_sub(3);
        self.code_scroll = self.code_scroll.saturating_add_signed(delta).min(max_scroll);
    }

    fn keep_cursor_visible(&mut self, moving_up: bool) {
        let margin = 4.min(self.code_height / 4);
        let lowest_top = (self.cursor + margin + 1).saturating_sub(self.code_height);
        // A step just jumped to sits at the very top; don't pull it down until moving up
        let above = if moving_up { margin } else { 0 };
        let highest_top = self.cursor.saturating_sub(above);
        self.code_scroll = self
            .code_scroll
            .clamp(lowest_top.min(highest_top), highest_top);
    }

    /// Highlights the outline row of the step under the cursor, without moving the document.
    fn select_cursor_step(&mut self) {
        if let Some(id) = self.step_at_cursor() {
            self.select_item_row(id);
        }
    }

    fn select_item_row(&mut self, target: ItemId) {
        let row = self
            .rows
            .iter()
            .position(|r| matches!(r, MapRow::Item { id, .. } if *id == target));
        if let Some(row) = row {
            self.selected_row = row;
            self.map_list_state.select(Some(row));
        }
        self.dirty = true;
    }

    /// Opens or closes the step under the cursor.
    pub fn toggle_fold(&mut self) {
        let Some(id) = self.doc.rows.get(self.cursor).and_then(|r| r.step) else {
            return;
        };
        let folded = self
            .doc
            .rows
            .iter()
            .any(|r| r.step == Some(id) && matches!(r.line, DocLine::Folded(_)));
        self.folds.insert(id, !folded);
        if let Some(&header) = self.doc.header_of.get(&id) {
            self.cursor = header;
            self.code_scroll = self.code_scroll.min(header);
        }
        self.rebuild_doc();
    }

    pub fn toggle_full_context(&mut self) {
        self.expand_full_symbol = !self.expand_full_symbol;
        if matches!(self.code_view, Some(CodeViewTarget::Story)) {
            self.rebuild_doc();
        }
    }

    /// Hands the keys to the outline, showing it if the code had the full width.
    pub fn leave_code(&mut self) {
        self.zoom_code = false;
        if self.focus == FocusPane::Code {
            self.focus = FocusPane::Map;
        }
    }

    /// What Enter does on the cursor line, if anything.
    pub fn enter_action(&self) -> Option<&'static str> {
        if !matches!(self.code_view, Some(CodeViewTarget::Story)) {
            return None;
        }
        match self.doc.rows.get(self.cursor)?.line {
            DocLine::Header => Some("fold"),
            DocLine::Folded(_) => Some("unfold"),
            DocLine::Code { .. } => Some("definitions"),
            _ => None,
        }
    }

    /// Enter in the code pane: folds on headings, otherwise looks up what the line refers to.
    pub fn activate_cursor(&mut self) {
        if !matches!(self.code_view, Some(CodeViewTarget::Story)) {
            return;
        }
        match self.doc.rows.get(self.cursor).map(|r| &r.line) {
            Some(DocLine::Header | DocLine::Folded(_)) => self.toggle_fold(),
            Some(&DocLine::Code { item, index }) => self.peek(item, index),
            _ => {}
        }
    }

    fn peek(&mut self, item: ItemId, index: usize) {
        let context = &self.map.items[item];
        let line = &diff_of(context, self.expand_full_symbol)[index];
        let linked = self.links.on(item, line);
        let definitions = definitions_on_line(&self.map, context, &line.text, linked);
        if definitions.is_empty() {
            self.status_toast = Some("Nothing on this line is defined in this repository".into());
        } else {
            self.modal = ModalState::Peek {
                definitions,
                index: 0,
                scroll: 0,
            };
        }
        self.dirty = true;
    }

    /// First and last selected row of the document.
    pub fn selection(&self) -> Option<(usize, usize)> {
        let from = self.select_from?;
        let shown = matches!(self.code_view, Some(CodeViewTarget::Story));
        shown.then(|| (from.min(self.cursor), from.max(self.cursor)))
    }

    /// File line under the cursor in the new version (old version for removed lines).
    pub fn cursor_file_line(&self) -> Option<usize> {
        if self.group_mode == GroupMode::Review {
            return self.review.issue().and_then(|f| f.line);
        }
        self.file_line_of(self.cursor)
    }

    /// Puts the cursor on a line of an item shown in the document, opening it if it's folded.
    pub fn cursor_to_line(&mut self, item: ItemId, line: usize) {
        let host = self.host_of(item).unwrap_or(item);
        let folded = |r: &DocRow| r.step == Some(host) && matches!(r.line, DocLine::Folded(_));
        if self.doc.rows.iter().any(folded) {
            self.folds.insert(host, false);
            self.rebuild_doc();
        }
        let shown = |i: &usize| {
            self.doc.rows[*i].step == Some(host) && self.file_line_of(*i).is_some_and(|n| n >= line)
        };
        if let Some(row) = (0..self.doc.rows.len()).find(shown) {
            self.cursor = row;
            self.code_scroll = row.saturating_sub(self.code_height / 3);
            self.dirty = true;
        }
    }

    fn file_line_of(&self, row: usize) -> Option<usize> {
        match self.doc.rows.get(row)?.line {
            DocLine::Code { item, index } => {
                let item = &self.map.items[item];
                let line = diff_of(item, self.expand_full_symbol).get(index)?;
                line.new_line.or(line.old_line)
            }
            _ => None,
        }
    }

    pub fn pan_code_horizontal(&mut self, delta: isize) {
        self.code_h_scroll = (self.code_h_scroll as isize + delta).clamp(0, 300) as usize;
        self.dirty = true;
    }

    pub fn scroll_ai_drawer(&mut self, delta: isize) {
        if delta < 0 {
            self.qa_show_latest = false;
            self.qa_scroll = self.qa_scroll.saturating_sub(delta.unsigned_abs());
        } else if delta > 0 {
            self.qa_show_latest = false;
            self.qa_scroll = self.qa_scroll.saturating_add(delta as usize);
        }
        self.dirty = true;
    }

    pub fn toggle_zoom_ai_drawer(&mut self) {
        if !self.ai_drawer_open {
            self.ai_drawer_open = true;
            self.ai_input_active = true;
        }
        if !self.zoom_ai_drawer {
            self.pre_zoom_focus = self.focus;
            self.zoom_code = false;
            self.zoom_ai_drawer = true;
            self.focus = FocusPane::AiDrawer;
        } else {
            self.zoom_ai_drawer = false;
            self.focus = if self.ai_input_active {
                FocusPane::AiDrawer
            } else {
                self.pre_zoom_focus
            };
        }
        self.dirty = true;
    }
}

struct Group {
    key: String,
    title: String,
    subtitle: Option<String>,
    steps: Vec<FlowStep>,
    kind: StoryKind,
    concept_index: Option<usize>,
}

fn read_context_lines_at_target(
    target: &crate::model::DiffTarget,
    rel_path: &str,
    focus_line: usize,
    radius: usize,
) -> Vec<(usize, String)> {
    let Some(content) = read_file_at_target(target, rel_path) else {
        return vec![(focus_line, "<unable to read file at target revision>".to_string())];
    };
    let all: Vec<&str> = content.lines().collect();
    if all.is_empty() {
        return Vec::new();
    }
    let start = focus_line.saturating_sub(radius).max(1);
    let end = (focus_line + radius).min(all.len());
    (start..=end)
        .map(|ln| (ln, all[ln - 1].to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyze::{AnalyzeOptions, analyze_diff};
    use crate::model::{DiffTarget, FileStatus, RawFileDiff, RawHunk};
    use std::path::PathBuf;

    #[test]
    fn toggle_reviewed_with_unreviewed_only_never_skips_next_item() {
        let new_src = r#"
pub fn alpha() -> u32 { 1 }
pub fn beta() -> u32 { 2 }
pub fn gamma() -> u32 { 3 }
"#;
        let file = RawFileDiff {
            old_path: None,
            new_path: Some("src/lib.rs".into()),
            status: FileStatus::Added,
            old_content: None,
            new_content: Some(new_src.into()),
            is_binary: false,
            hunks: vec![RawHunk {
                old_start: 0,
                old_count: 0,
                new_start: 1,
                new_count: 4,
                added_lines: vec![1, 2, 3, 4],
                removed_lines: vec![],
            }],
        };

        let map = analyze_diff(
            DiffTarget {
                repo_root: PathBuf::from("/nonexistent-no-persist"),
                spec: "HEAD".into(),
                base_ref: None,
                head_ref: None,
                title: "test".into(),
                description: None,
                other_base: None,
                pull: None,
            },
            &[file],
            &AnalyzeOptions {
                scan_blast_radius: false,
                max_blast_refs_per_item: 5,
            },
        );

        let mut app = AppState::new(map, "none".into());
        app.unreviewed_only = true;
        app.rebuild_rows();

        let mut visited = Vec::new();
        app.move_selection(1); // from the story heading onto its first step
        for _ in 0..3 {
            let cur = app.current_item_id().expect("expected unreviewed item");
            // Map selection and Code pane must stay in sync
            assert_eq!(app.selected_map_item_id(), Some(cur));
            visited.push(app.map.items[cur].name.clone());
            app.toggle_reviewed(true);
        }

        // All 3 functions must be visited in sequence — none skipped!
        assert_eq!(visited.len(), 3);
        let unique: HashSet<_> = visited.iter().collect();
        assert_eq!(unique.len(), 3);
    }
}

