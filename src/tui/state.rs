use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use crate::model::{AiEnrichment, BlastRadiusRef, ImpactCategory, ItemId, ReviewMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupMode {
    Impact,
    AiChapters,
    Crate,
    Files,
}

impl GroupMode {
    pub fn label(self) -> &'static str {
        match self {
            GroupMode::Impact => "1:Impact",
            GroupMode::AiChapters => "2:Chapters",
            GroupMode::Crate => "3:Crate",
            GroupMode::Files => "4:Files",
        }
    }

    pub fn all() -> [GroupMode; 4] {
        [
            GroupMode::Impact,
            GroupMode::AiChapters,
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
        count: usize,
        reviewed_count: usize,
        collapsed: bool,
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
    /// Read-only context view of an unchanged external blast-radius caller!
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
    Help,
    Links {
        choices: Vec<LinkChoice>,
        selected: usize,
    },
    HerdrSend {
        terminals: Vec<HerdrTerminal>,
        selected_terminal: usize,
        note_input: String,
        loading: bool,
        error: Option<String>,
    },
}

pub struct AppState {
    pub map: ReviewMap,
    pub ai: Option<AiEnrichment>,
    pub ai_backend_name: String,
    pub ai_clustering: bool,
    pub ai_status_msg: Option<String>,

    pub group_mode: GroupMode,
    pub focus: FocusPane,
    pub hide_noise: bool,
    pub hide_tests: bool,
    pub unreviewed_only: bool,
    pub search_active: bool,
    pub search_query: String,

    pub collapsed_groups: HashSet<String>,
    pub reviewed: HashSet<ItemId>,

    pub rows: Vec<MapRow>,
    pub selected_row: usize,

    pub code_view: Option<CodeViewTarget>,
    pub code_scroll: usize,
    pub back_stack: Vec<ItemId>,
    pub forward_stack: Vec<ItemId>,

    pub ai_drawer_open: bool,
    pub ai_input_active: bool,
    pub ai_input: String,
    pub qa_history: Vec<QaEntry>,
    pub qa_scroll: usize,

    pub modal: ModalState,
    pub status_toast: Option<String>,
    pub should_quit: bool,
}

impl AppState {
    pub fn new(map: ReviewMap, ai_backend_name: String) -> Self {
        let mut collapsed_groups = HashSet::new();
        // Start with mechanical ripples collapsed on large diffs so signal pops immediately
        if map.items.len() > 25 {
            collapsed_groups.insert(format!("cat:{}", ImpactCategory::MechanicalRipple.title()));
            collapsed_groups.insert(format!("cat:{}", ImpactCategory::DocsAndConfig.title()));
        }

        let mut state = Self {
            map,
            ai: None,
            ai_backend_name,
            ai_clustering: false,
            ai_status_msg: None,
            group_mode: GroupMode::Impact,
            focus: FocusPane::Map,
            hide_noise: false,
            hide_tests: false,
            unreviewed_only: false,
            search_active: false,
            search_query: String::new(),
            collapsed_groups,
            reviewed: HashSet::new(),
            rows: Vec::new(),
            selected_row: 0,
            code_view: None,
            code_scroll: 0,
            back_stack: Vec::new(),
            forward_stack: Vec::new(),
            ai_drawer_open: false,
            ai_input_active: false,
            ai_input: String::new(),
            qa_history: Vec::new(),
            qa_scroll: 0,
            modal: ModalState::None,
            status_toast: None,
            should_quit: false,
        };

        state.rebuild_rows();
        state.select_first_item();
        state
    }

    pub fn current_item_id(&self) -> Option<ItemId> {
        match &self.code_view {
            Some(CodeViewTarget::Item(id)) => Some(*id),
            Some(CodeViewTarget::ExternalCaller { from_item, .. }) => Some(*from_item),
            None => self.selected_map_item_id(),
        }
    }

    pub fn selected_map_item_id(&self) -> Option<ItemId> {
        match self.rows.get(self.selected_row) {
            Some(MapRow::Item { id }) => Some(*id),
            _ => None,
        }
    }

    pub fn rebuild_rows(&mut self) {
        let prev_selected_id = self.selected_map_item_id();
        let query = self.search_query.trim().to_ascii_lowercase();

        let visible_ids: Vec<ItemId> = self
            .map
            .reading_order
            .iter()
            .copied()
            .filter(|&id| {
                let Some(item) = self.map.item(id) else {
                    return false;
                };
                if self.hide_noise && item.category.is_noise() {
                    return false;
                }
                if self.hide_tests && item.category == ImpactCategory::Tests {
                    return false;
                }
                if self.unreviewed_only && self.reviewed.contains(&id) {
                    return false;
                }
                if !query.is_empty() {
                    let hay = format!(
                        "{} {} {} {}",
                        item.qualified_name, item.file_path, item.crate_name, item.name
                    )
                    .to_ascii_lowercase();
                    if !hay.contains(&query) {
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
                    self.push_group(&mut rows, key, cat.title().to_string(), None, ids);
                }
            }
            GroupMode::AiChapters => {
                if let Some(ai) = &self.ai {
                    let visible_set: HashSet<ItemId> = visible_ids.iter().copied().collect();
                    let mut covered: HashSet<ItemId> = HashSet::new();
                    for (idx, chapter) in ai.chapters.iter().enumerate() {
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
                        let key = format!("chap:{idx}");
                        self.push_group(
                            &mut rows,
                            key,
                            chapter.title.clone(),
                            Some(chapter.intent.clone()),
                            ids,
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
                            "Other Changed Items".into(),
                            None,
                            ungrouped,
                        );
                    }
                } else {
                    // No AI chapters yet; show hint group or fall back cleanly
                    self.push_group(
                        &mut rows,
                        "chap:pending".into(),
                        "Press [C] to generate AI Intent Chapters".into(),
                        None,
                        visible_ids,
                    );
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
                    self.push_group(&mut rows, key, crate_name, None, ids);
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
                    self.push_group(&mut rows, key, path, None, ids);
                }
            }
        }

        self.rows = rows;

        if self.rows.is_empty() {
            self.selected_row = 0;
        } else if let Some(prev_id) = prev_selected_id {
            if let Some(pos) = self
                .rows
                .iter()
                .position(|r| matches!(r, MapRow::Item { id } if *id == prev_id))
            {
                self.selected_row = pos;
            } else {
                self.selected_row = self.selected_row.min(self.rows.len() - 1);
            }
        } else {
            self.selected_row = self.selected_row.min(self.rows.len() - 1);
        }
    }

    fn push_group(
        &self,
        rows: &mut Vec<MapRow>,
        key: String,
        title: String,
        subtitle: Option<String>,
        ids: Vec<ItemId>,
    ) {
        let collapsed = self.collapsed_groups.contains(&key);
        let reviewed_count = ids.iter().filter(|id| self.reviewed.contains(id)).count();
        rows.push(MapRow::GroupHeader {
            key,
            title,
            subtitle,
            count: ids.len(),
            reviewed_count,
            collapsed,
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
            if let MapRow::Item { id } = self.rows[pos] {
                self.code_view = Some(CodeViewTarget::Item(id));
                self.code_scroll = 0;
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
        if let Some(MapRow::Item { id }) = self.rows.get(next) {
            self.code_view = Some(CodeViewTarget::Item(*id));
            self.code_scroll = 0;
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

    pub fn toggle_reviewed(&mut self, advance_next: bool) {
        let Some(id) = self.current_item_id() else {
            return;
        };
        if !self.reviewed.remove(&id) {
            self.reviewed.insert(id);
        }
        self.rebuild_rows();

        if advance_next {
            self.jump_next_unreviewed();
        }
    }

    pub fn jump_next_unreviewed(&mut self) {
        if self.rows.is_empty() {
            return;
        }
        let len = self.rows.len();
        for offset in 1..=len {
            let idx = (self.selected_row + offset) % len;
            if let MapRow::Item { id } = self.rows[idx] {
                if !self.reviewed.contains(&id) {
                    self.selected_row = idx;
                    self.code_view = Some(CodeViewTarget::Item(id));
                    self.code_scroll = 0;
                    return;
                }
            }
        }
        self.status_toast = Some("All visible items marked reviewed!".into());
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

        // Ensure target item's group is expanded if hidden inside a collapsed group
        if let Some(item) = self.map.item(target_id) {
            let key = match self.group_mode {
                GroupMode::Impact => format!("cat:{}", item.category.title()),
                GroupMode::Crate => format!("crate:{}", item.crate_name),
                GroupMode::Files => format!("file:{}", item.file_path),
                GroupMode::AiChapters => String::new(),
            };
            if !key.is_empty() && self.collapsed_groups.remove(&key) {
                self.rebuild_rows();
            }
        }

        if let Some(pos) = self
            .rows
            .iter()
            .position(|r| matches!(r, MapRow::Item { id } if *id == target_id))
        {
            self.selected_row = pos;
        }
        self.code_view = Some(CodeViewTarget::Item(target_id));
        self.code_scroll = 0;
    }

    pub fn navigate_back(&mut self) {
        // If currently viewing an unchanged external caller, pop back to its originating item first
        if let Some(CodeViewTarget::ExternalCaller { from_item, .. }) = &self.code_view {
            let id = *from_item;
            self.code_view = Some(CodeViewTarget::Item(id));
            self.code_scroll = 0;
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

    pub fn open_external_caller(&mut self, from_item: ItemId, ext: &BlastRadiusRef) {
        let full_path = self.map.target.repo_root.join(&ext.file_path);
        let lines = read_context_lines(&full_path, ext.line, 25);
        self.code_view = Some(CodeViewTarget::ExternalCaller {
            from_item,
            file_path: ext.file_path.clone(),
            focus_line: ext.line,
            lines,
        });
        self.code_scroll = 0;
        self.focus = FocusPane::Code;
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
        for ext in &item.unchanged_callers {
            choices.push(LinkChoice::ExternalCaller(ext.clone()));
        }

        if choices.is_empty() {
            self.status_toast = Some("No caller/callee links for this item".into());
            return;
        }

        self.modal = ModalState::Links {
            choices,
            selected: 0,
        };
    }

    pub fn scroll_code(&mut self, delta: isize) {
        let max_lines = match &self.code_view {
            Some(CodeViewTarget::Item(id)) => self
                .map
                .item(*id)
                .map(|i| i.diff_lines.len())
                .unwrap_or(0),
            Some(CodeViewTarget::ExternalCaller { lines, .. }) => lines.len(),
            None => 0,
        };
        let max_scroll = max_lines.saturating_sub(5) as isize;
        self.code_scroll = (self.code_scroll as isize + delta).clamp(0, max_scroll) as usize;
    }
}

fn read_context_lines(path: &Path, focus_line: usize, radius: usize) -> Vec<(usize, String)> {
    let Ok(content) = fs::read_to_string(path) else {
        return vec![(focus_line, "<unable to read file>".to_string())];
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
