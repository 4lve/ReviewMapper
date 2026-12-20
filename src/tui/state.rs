use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use ratatui::widgets::ListState;

use crate::git::read_file_at_target;
use crate::model::{AiEnrichment, BlastRadiusRef, DiffLineKind, ImpactCategory, ItemId, ReviewMap};
use crate::state_store::{load_cached_concepts, load_reviewed_items, save_reviewed_items};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupMode {
    Impact,
    Chapters,
    Concepts,
    Crate,
    Files,
}

impl GroupMode {
    pub fn label(self) -> &'static str {
        match self {
            GroupMode::Impact => "1:Impact",
            GroupMode::Chapters => "2:Chapters",
            GroupMode::Concepts => "3:Concepts",
            GroupMode::Crate => "4:Crate",
            GroupMode::Files => "5:Files",
        }
    }

    pub fn all() -> [GroupMode; 5] {
        [
            GroupMode::Impact,
            GroupMode::Chapters,
            GroupMode::Concepts,
            GroupMode::Crate,
            GroupMode::Files,
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPane {
    Map,
    Code,
    AiDrawer,
}

/// A visible row in the left Review Map tree.
#[derive(Debug, Clone)]
pub enum MapRow {
    GroupHeader {
        key: String,
        title: String,
        subtitle: Option<String>,
        item_ids: Vec<ItemId>,
        reviewed_count: usize,
        collapsed: bool,
        concept_index: Option<usize>,
    },
    Item {
        id: ItemId,
    },
}

/// What the right-hand Code pane is currently showing.
#[derive(Debug, Clone)]
pub enum CodeViewTarget {
    /// Focused symbol diff from the ReviewMap.
    Item(ItemId),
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
    pub item_id: ItemId,
    pub item_label: String,
    pub question: String,
    pub answer: String,
    pub pending: bool,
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
    Links {
        choices: Vec<LinkChoice>,
        selected: usize,
        list_state: ListState,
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

pub struct AppState {
    pub map: Arc<ReviewMap>,
    pub ai: Option<AiEnrichment>,
    pub ai_backend_name: String,
    pub ai_clustering: bool,
    pub concepts_enabled: bool,
    pub concept_focus: Option<usize>,
    pub ai_status_msg: Option<String>,

    pub group_mode: GroupMode,
    pub focus: FocusPane,
    pub hide_noise: bool,
    pub hide_tests: bool,
    pub unreviewed_only: bool,
    pub hazards_only: bool,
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
    pub back_stack: Vec<ItemId>,
    pub forward_stack: Vec<ItemId>,

    pub ai_drawer_open: bool,
    pub ai_input_active: bool,
    pub ai_input: String,
    pub qa_history: Vec<QaEntry>,
    pub qa_scroll: usize,
    pub qa_follow_tail: bool,
    /// Captured `agy` conversation_id / `claude` session_id for seamless interactive resume (`A`).
    pub ai_session_id: Option<String>,
    /// Tracks whether we've already launched an interactive `agy` session in this review.
    pub ai_interactive_started: bool,

    pub modal: ModalState,
    pub status_toast: Option<String>,
    pub should_quit: bool,
    pub dirty: bool,
}

impl AppState {
    pub fn new(map: ReviewMap, ai_backend_name: String) -> Self {
        let reviewed = load_reviewed_items(&map);
        let cached_ai = load_cached_concepts(&map);
        let has_cached_ai = cached_ai.is_some();
        let mut collapsed_groups = HashSet::new();

        // Auto-collapse noise groups on large diffs ONLY when non-noise items exist!
        let has_non_noise = map.items.iter().any(|i| !i.category.is_noise());
        if map.items.len() > 25 && has_non_noise {
            collapsed_groups.insert(format!("cat:{}", ImpactCategory::MechanicalRipple.title()));
            collapsed_groups.insert(format!("cat:{}", ImpactCategory::DocsAndConfig.title()));
        }

        let restored_count = reviewed.len();
        let startup_msg = match (restored_count, &cached_ai) {
            (r, Some(ai)) if r > 0 => Some(format!(
                "Restored {r} reviewed items & {} cached concepts ([3] Concepts)",
                ai.chapters.len()
            )),
            (_, Some(ai)) => Some(format!(
                "Loaded {} cached AI concepts for this diff — press [3] for Concepts",
                ai.chapters.len()
            )),
            (r, None) if r > 0 => Some(format!("Restored {r} reviewed items from cache")),
            _ => None,
        };

        let mut state = Self {
            map: Arc::new(map),
            ai: cached_ai,
            ai_backend_name,
            ai_clustering: false,
            concepts_enabled: has_cached_ai,
            concept_focus: None,
            ai_status_msg: startup_msg,
            group_mode: GroupMode::Impact,
            focus: FocusPane::Map,
            hide_noise: false,
            hide_tests: false,
            unreviewed_only: false,
            hazards_only: false,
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
            back_stack: Vec::new(),
            forward_stack: Vec::new(),
            ai_drawer_open: false,
            ai_input_active: false,
            ai_input: String::new(),
            qa_history: Vec::new(),
            qa_scroll: 0,
            qa_follow_tail: true,
            ai_session_id: None,
            ai_interactive_started: false,
            modal: ModalState::None,
            status_toast: None,
            should_quit: false,
            dirty: true,
        };

        state.rebuild_rows();
        state.select_first_item();
        state
    }

    pub fn current_item_id(&self) -> Option<ItemId> {
        if self.focus == FocusPane::Map {
            if let Some(id) = self.selected_map_item_id() {
                return Some(id);
            }
        }
        match &self.code_view {
            Some(CodeViewTarget::Item(id)) => Some(*id),
            Some(CodeViewTarget::ExternalCaller { from_item, .. }) => Some(*from_item),
            Some(CodeViewTarget::ConceptOverview(ci)) => self
                .ai
                .as_ref()
                .and_then(|ai| ai.chapters.get(*ci))
                .and_then(|ch| ch.item_ids.first().copied()),
            None => self.selected_map_item_id(),
        }
    }

    pub fn selected_concept_header(&self) -> Option<usize> {
        match self.rows.get(self.selected_row) {
            Some(MapRow::GroupHeader { concept_index, .. }) => *concept_index,
            _ => None,
        }
    }

    pub fn selected_map_item_id(&self) -> Option<ItemId> {
        match self.rows.get(self.selected_row) {
            Some(MapRow::Item { id }) => Some(*id),
            _ => None,
        }
    }

    /// Returns the subtitle/intent of the currently selected chapter or concept.
    pub fn active_chapter_banner(&self) -> Option<(String, String)> {
        if !matches!(self.group_mode, GroupMode::Chapters | GroupMode::Concepts) {
            return None;
        }
        for idx in (0..=self.selected_row.min(self.rows.len().saturating_sub(1))).rev() {
            if let Some(MapRow::GroupHeader {
                title,
                subtitle: Some(sub),
                ..
            }) = self.rows.get(idx)
            {
                return Some((title.clone(), sub.clone()));
            }
        }
        None
    }

    pub fn rebuild_rows(&mut self) {
        let prev_selected_id = self.selected_map_item_id();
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
                .and_then(|ai| ai.chapters.get(ci))
                .map(|ch| ch.item_ids.iter().copied().collect())
        });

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
                    let has_ai = self
                        .ai
                        .as_ref()
                        .map(|a| a.risk_flags.contains_key(&id))
                        .unwrap_or(false);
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
                    self.push_group(&mut rows, key, cat.title().to_string(), None, ids, None);
                }
            }
            GroupMode::Chapters => {
                // Deterministic AST/module chapters — always instant, zero AI required!
                let visible_set: HashSet<ItemId> = visible_ids.iter().copied().collect();
                let mut covered: HashSet<ItemId> = HashSet::new();

                for (idx, chapter) in self.map.deterministic_chapters.iter().enumerate() {
                    let ids: Vec<ItemId> = chapter
                        .item_ids
                        .iter()
                        .copied()
                        .filter(|id| visible_set.contains(id))
                        .collect();
                    if ids.is_empty() {
                        continue;
                    }
                    for &id in &ids {
                        covered.insert(id);
                    }
                    let key = format!("chap:det:{idx}");
                    self.push_group(
                        &mut rows,
                        key,
                        chapter.title.clone(),
                        Some(chapter.subtitle.clone()),
                        ids,
                        None,
                    );
                }

                let ungrouped: Vec<ItemId> = visible_ids
                    .iter()
                    .copied()
                    .filter(|id| !covered.contains(id))
                    .collect();
                if !ungrouped.is_empty() {
                    self.push_group(
                        &mut rows,
                        "chap:other".into(),
                        "Tests, Ripples & Other".into(),
                        None,
                        ungrouped,
                        None,
                    );
                }
            }
            GroupMode::Concepts => {
                // Dedicated AI Concept Split tab: only populated when enabled & clustered.
                if self.concepts_enabled {
                    if let Some(ai) = &self.ai {
                        let visible_set: HashSet<ItemId> = visible_ids.iter().copied().collect();
                        let mut covered: HashSet<ItemId> = HashSet::new();

                        for (idx, chapter) in ai.chapters.iter().enumerate() {
                            if self.concept_focus.is_some_and(|fc| fc != idx) {
                                continue;
                            }
                            let ids: Vec<ItemId> = chapter
                                .item_ids
                                .iter()
                                .copied()
                                .filter(|id| visible_set.contains(id))
                                .collect();
                            if ids.is_empty() {
                                continue;
                            }
                            for &id in &ids {
                                covered.insert(id);
                            }
                            let key = format!("concept:{idx}");
                            let dep_note = if chapter.depends_on.is_empty() {
                                String::new()
                            } else {
                                let deps: Vec<String> = chapter
                                    .depends_on
                                    .iter()
                                    .map(|d| format!("#{}", d + 1))
                                    .collect();
                                format!(" [builds on {}]", deps.join(", "))
                            };
                            self.push_group(
                                &mut rows,
                                key,
                                format!("{}. {}", idx + 1, chapter.title),
                                Some(format!("{}{dep_note}", chapter.intent)),
                                ids,
                                Some(idx),
                            );
                        }

                        if self.concept_focus.is_none() {
                            let ungrouped: Vec<ItemId> = visible_ids
                                .iter()
                                .copied()
                                .filter(|id| !covered.contains(id))
                                .collect();
                            if !ungrouped.is_empty() {
                                self.push_group(
                                    &mut rows,
                                    "concept:other".into(),
                                    "Other / Uncategorized".into(),
                                    Some("Standalone config/docs or unclustered items".into()),
                                    ungrouped,
                                    None,
                                );
                            }
                        }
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
                    self.push_group(&mut rows, key, crate_name, None, ids, None);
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
                for (path, ids) in by_file {
                    let key = format!("file:{path}");
                    self.push_group(&mut rows, key, path, None, ids, None);
                }
            }
        }

        self.rows = rows;

        if self.rows.is_empty() {
            self.selected_row = 0;
            self.map_list_state.select(None);
            *self.map_list_state.offset_mut() = 0;
        } else if let Some(prev_id) = prev_selected_id {
            if let Some(pos) = self
                .rows
                .iter()
                .position(|r| matches!(r, MapRow::Item { id } if *id == prev_id))
            {
                self.selected_row = pos;
                if self.map_list_state.offset() >= self.rows.len() {
                    *self.map_list_state.offset_mut() = 0;
                }
            } else {
                // Previous item was filtered out: jump to the first visible Item so Code pane syncs immediately!
                let first_item = self
                    .rows
                    .iter()
                    .position(|r| matches!(r, MapRow::Item { .. }))
                    .unwrap_or(0);
                self.selected_row = first_item;
                *self.map_list_state.offset_mut() = 0;
            }
            self.map_list_state.select(Some(self.selected_row));
        } else {
            let first_item = self
                .rows
                .iter()
                .position(|r| matches!(r, MapRow::Item { .. }))
                .unwrap_or(0);
            self.selected_row = first_item;
            *self.map_list_state.offset_mut() = 0;
            self.map_list_state.select(Some(self.selected_row));
        }

        self.sync_code_view_to_selection();
        self.dirty = true;
    }

    fn sync_code_view_to_selection(&mut self) {
        match self.rows.get(self.selected_row) {
            Some(MapRow::Item { id }) => {
                let needs_update = match &self.code_view {
                    Some(CodeViewTarget::Item(cur)) => *cur != *id,
                    Some(CodeViewTarget::ExternalCaller { .. }) => false,
                    Some(CodeViewTarget::ConceptOverview(_)) | None => true,
                };
                if needs_update {
                    self.code_view = Some(CodeViewTarget::Item(*id));
                    self.code_scroll = 0;
                    self.code_h_scroll = 0;
                }
            }
            Some(MapRow::GroupHeader {
                concept_index: Some(ci),
                ..
            }) => {
                let needs_update = !matches!(self.code_view, Some(CodeViewTarget::ConceptOverview(cur)) if cur == *ci);
                if needs_update {
                    self.code_view = Some(CodeViewTarget::ConceptOverview(*ci));
                    self.code_scroll = 0;
                    self.code_h_scroll = 0;
                }
            }
            _ => {}
        }
    }

    fn push_group(
        &self,
        rows: &mut Vec<MapRow>,
        key: String,
        title: String,
        subtitle: Option<String>,
        ids: Vec<ItemId>,
        concept_index: Option<usize>,
    ) {
        let collapsed = self.collapsed_groups.contains(&key);
        let reviewed_count = ids.iter().filter(|id| self.reviewed.contains(id)).count();
        rows.push(MapRow::GroupHeader {
            key,
            title,
            subtitle,
            item_ids: ids.clone(),
            reviewed_count,
            collapsed,
            concept_index,
        });
        if !collapsed {
            for id in ids {
                rows.push(MapRow::Item { id });
            }
        }
    }

    pub fn select_first_item(&mut self) {
        if let Some(pos) = self
            .rows
            .iter()
            .position(|r| matches!(r, MapRow::Item { .. }))
        {
            self.selected_row = pos;
            self.map_list_state.select(Some(pos));
            if let MapRow::Item { id } = self.rows[pos] {
                self.code_view = Some(CodeViewTarget::Item(id));
                self.code_scroll = 0;
                self.code_h_scroll = 0;
            }
        }
    }

    pub fn move_selection(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let max_idx = self.rows.len().saturating_sub(1) as isize;
        let next = (self.selected_row as isize + delta).clamp(0, max_idx) as usize;
        self.selected_row = next;
        self.map_list_state.select(Some(next));
        self.sync_code_view_to_selection();
        self.dirty = true;
    }

    /// Jumps to the previous (`delta < 0`) or next (`delta > 0`) group header (`{` / `}`).
    pub fn jump_group_header(&mut self, forward: bool) {
        if self.rows.is_empty() {
            return;
        }
        if forward {
            for idx in (self.selected_row + 1)..self.rows.len() {
                if matches!(self.rows[idx], MapRow::GroupHeader { .. }) {
                    self.selected_row = idx;
                    self.map_list_state.select(Some(idx));
                    self.sync_code_view_to_selection();
                    self.dirty = true;
                    return;
                }
            }
        } else {
            for idx in (0..self.selected_row).rev() {
                if matches!(self.rows[idx], MapRow::GroupHeader { .. }) {
                    self.selected_row = idx;
                    self.map_list_state.select(Some(idx));
                    self.sync_code_view_to_selection();
                    self.dirty = true;
                    return;
                }
            }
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
            self.status_toast = Some("Collapsed all groups (press [c] again to expand)".into());
        } else {
            for (k, _) in keys {
                self.collapsed_groups.remove(&k);
            }
            self.status_toast = Some("Expanded all groups".into());
        }
        self.rebuild_rows();
    }

    pub fn jump_to_top(&mut self) {
        match self.focus {
            FocusPane::Map => {
                if !self.rows.is_empty() {
                    self.selected_row = 0;
                    *self.map_list_state.offset_mut() = 0;
                    self.map_list_state.select(Some(0));
                    self.sync_code_view_to_selection();
                }
            }
            FocusPane::Code => {
                self.code_scroll = 0;
            }
            FocusPane::AiDrawer => {
                self.qa_follow_tail = false;
                self.qa_scroll = 0;
            }
        }
        self.dirty = true;
    }

    pub fn jump_to_bottom(&mut self) {
        match self.focus {
            FocusPane::Map => {
                if !self.rows.is_empty() {
                    let last = self.rows.len() - 1;
                    self.selected_row = last;
                    self.map_list_state.select(Some(last));
                    self.sync_code_view_to_selection();
                }
            }
            FocusPane::Code => {
                self.scroll_code(1_000_000);
            }
            FocusPane::AiDrawer => {
                self.qa_follow_tail = true;
            }
        }
        self.dirty = true;
    }

    /// Bulk-marks an entire group header as reviewed (or unreviewed if all are already reviewed).
    pub fn bulk_toggle_group_reviewed(&mut self) {
        let Some(MapRow::GroupHeader {
            title, item_ids, ..
        }) = self.rows.get(self.selected_row).cloned()
        else {
            self.status_toast = Some("Move cursor onto a group header to bulk-mark with [M]".into());
            return;
        };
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
        let now_reviewed = if self.reviewed.contains(&id) {
            self.reviewed.remove(&id);
            false
        } else {
            self.reviewed.insert(id);
            true
        };
        save_reviewed_items(&self.map, &self.reviewed);

        let disappeared = self.unreviewed_only && now_reviewed;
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

    fn select_item_at_or_after(&mut self, start_idx: usize) {
        if self.rows.is_empty() {
            self.status_toast = Some("All visible items marked reviewed!".into());
            return;
        }
        let len = self.rows.len();
        for offset in 0..len {
            let idx = (start_idx + offset) % len;
            if let MapRow::Item { id } = self.rows[idx] {
                if !self.reviewed.contains(&id) {
                    self.selected_row = idx;
                    self.map_list_state.select(Some(idx));
                    self.code_view = Some(CodeViewTarget::Item(id));
                    self.code_scroll = 0;
                    self.code_h_scroll = 0;
                    return;
                }
            }
        }
        self.status_toast = Some("All visible items marked reviewed!".into());
    }

    pub fn jump_next_unreviewed(&mut self) {
        if self.rows.is_empty() {
            return;
        }
        let start = (self.selected_row + 1) % self.rows.len();
        self.select_item_at_or_after(start);
    }

    pub fn jump_to_item(&mut self, target_id: ItemId, record_history: bool) {
        if record_history {
            if let Some(cur) = self.current_item_id() {
                if cur != target_id {
                    self.back_stack.push(cur);
                    self.forward_stack.clear();
                }
            }
        }

        // If target is hidden by a filter or collapsed group (in ANY mode, including Chapters!),
        // clear the blocking constraint so Map & Code stay 100% synchronized.
        let mut need_rebuild = false;
        if let Some(item) = self.map.item(target_id) {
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
                    .any(|r| matches!(r, MapRow::Item { id } if *id == target_id))
            {
                self.concept_focus = None;
                need_rebuild = true;
            }
            if self.subgraph_focus.is_some()
                && !self
                    .rows
                    .iter()
                    .any(|r| matches!(r, MapRow::Item { id } if *id == target_id))
            {
                self.subgraph_focus = None;
                need_rebuild = true;
            }
            // Expand all collapsed groups if target isn't currently visible
            if !self
                .rows
                .iter()
                .any(|r| matches!(r, MapRow::Item { id } if *id == target_id))
                && !self.collapsed_groups.is_empty()
            {
                self.collapsed_groups.clear();
                need_rebuild = true;
            }
        }

        if need_rebuild {
            self.rebuild_rows();
        }

        if let Some(pos) = self
            .rows
            .iter()
            .position(|r| matches!(r, MapRow::Item { id } if *id == target_id))
        {
            self.selected_row = pos;
            self.map_list_state.select(Some(pos));
        }
        self.code_view = Some(CodeViewTarget::Item(target_id));
        self.code_scroll = 0;
        self.code_h_scroll = 0;
        self.dirty = true;
    }

    pub fn navigate_back(&mut self) {
        if let Some(CodeViewTarget::ExternalCaller { from_item, .. }) = &self.code_view {
            let id = *from_item;
            self.code_view = Some(CodeViewTarget::Item(id));
            self.code_scroll = 0;
            self.code_h_scroll = 0;
            self.dirty = true;
            return;
        }
        if let Some(prev_id) = self.back_stack.pop() {
            if let Some(cur) = self.current_item_id() {
                self.forward_stack.push(cur);
            }
            self.jump_to_item(prev_id, false);
        }
    }

    pub fn navigate_forward(&mut self) {
        if let Some(next_id) = self.forward_stack.pop() {
            if let Some(cur) = self.current_item_id() {
                self.back_stack.push(cur);
            }
            self.jump_to_item(next_id, false);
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
            self.status_toast = Some("Exited concept focus mode".into());
            self.rebuild_rows();
            return;
        }
        // In `3:Concepts`, pressing `f` on a Concept header isolates JUST that concept!
        if self.group_mode == GroupMode::Concepts {
            if let Some(ci) = self.selected_concept_header() {
                let title = self
                    .ai
                    .as_ref()
                    .and_then(|ai| ai.chapters.get(ci))
                    .map(|c| c.title.clone())
                    .unwrap_or_default();
                self.concept_focus = Some(ci);
                self.collapsed_groups.remove(&format!("concept:{ci}"));
                self.status_toast = Some(format!(
                    "Focused Concept #{}: `{title}` (press [f] or [Esc] to show all concepts)",
                    ci + 1
                ));
                self.rebuild_rows();
                return;
            }
        }

        if self.subgraph_focus.is_some() {
            self.subgraph_focus = None;
            self.status_toast = Some("Exited subgraph focus mode".into());
        } else if let Some(id) = self.current_item_id() {
            let name = self
                .map
                .item(id)
                .map(|i| i.name.clone())
                .unwrap_or_default();
            self.subgraph_focus = Some(id);
            self.status_toast = Some(format!(
                "Subgraph focus: `{name}` + callers/callees/tests (press [f] or [Esc] to exit)"
            ));
        }
        self.rebuild_rows();
    }

    pub fn scroll_code(&mut self, delta: isize) {
        let max_lines = match &self.code_view {
            Some(CodeViewTarget::Item(id)) => self
                .map
                .item(*id)
                .map(|i| {
                    if self.expand_full_symbol {
                        i.full_diff_lines.len()
                    } else {
                        i.diff_lines.len()
                    }
                })
                .unwrap_or(0),
            Some(CodeViewTarget::ConceptOverview(ci)) => self
                .ai
                .as_ref()
                .and_then(|ai| ai.chapters.get(*ci))
                .map(|ch| ch.item_ids.len() + 20)
                .unwrap_or(0),
            Some(CodeViewTarget::ExternalCaller { lines, .. }) => lines.len(),
            None => 0,
        };
        let max_scroll = max_lines.saturating_sub(3) as isize;
        self.code_scroll = (self.code_scroll as isize + delta).clamp(0, max_scroll) as usize;
        self.dirty = true;
    }

    pub fn pan_code_horizontal(&mut self, delta: isize) {
        self.code_h_scroll = (self.code_h_scroll as isize + delta).clamp(0, 300) as usize;
        self.dirty = true;
    }

    pub fn scroll_ai_drawer(&mut self, delta: isize) {
        if delta < 0 {
            self.qa_follow_tail = false;
            self.qa_scroll = self.qa_scroll.saturating_sub(delta.unsigned_abs());
        } else if delta > 0 {
            self.qa_follow_tail = false;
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

