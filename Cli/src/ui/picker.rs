//! Interactive terminal session picker.
//!
//! Provides an open, full-width terminal interface matching Foto 1 layout:
//! live search filter, 2-line session cards with rich metadata, Alt+R in-place
//! rename, and streamlined shortcut keys.

use std::io::Write;
use std::time::Duration;

use runeengine::Command;

use crate::driver::Driver;
use crate::ui::ansi::{
    at, pad, truncate, ACCENT, BOLD, CLEAR_LINE, CLEAR_SCREEN, FAINT, MUTED, RESET, RULE, TEXT,
    WARN,
};
use crate::ui::draw::format_duration;
#[cfg(test)]
use crate::ui::input::Mouse;
use crate::ui::input::{Click, Key};
use crate::ui::term::{self, epoch_ymd_hm};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchItem {
    pub branch_id: String,
    pub label: String,
    pub turns: i64,
    pub created_at: i64,
    pub active: bool,
}

impl BranchItem {
    pub fn from_json(v: &serde_json::Value) -> Self {
        let raw_label = v["label"].as_str().unwrap_or("current");
        let label = if raw_label == "primary session" {
            "current".to_string()
        } else {
            raw_label.to_string()
        };
        Self {
            branch_id: v["branch_id"].as_str().unwrap_or("main").to_string(),
            label,
            turns: v["turns"].as_i64().unwrap_or(0),
            created_at: v["created_at"].as_i64().unwrap_or(0),
            active: v["active"].as_bool().unwrap_or(false),
        }
    }
}

/// Representation of a stored session row in the picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionItem {
    pub id: i64,
    pub title: String,
    pub project: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub active_seconds: i64,
    pub model: Option<String>,
    pub size_bytes: u64,
    pub branches: Vec<BranchItem>,
}

pub fn format_session_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{} B", bytes)
    }
}

impl SessionItem {
    pub fn from_json(v: &serde_json::Value) -> Self {
        let active_branch = v["active_branch"].as_str().filter(|s| !s.is_empty());
        let mut branches: Vec<BranchItem> = v["branches"]
            .as_array()
            .into_iter()
            .flatten()
            .map(BranchItem::from_json)
            .collect();
        if branches.is_empty() {
            branches.push(BranchItem {
                branch_id: active_branch.unwrap_or("main").into(),
                label: "current".into(),
                turns: 0,
                created_at: v["created_at"].as_i64().unwrap_or(0),
                active: true,
            });
        } else if let Some(ab) = active_branch {
            if branches.iter().any(|b| b.branch_id == ab) {
                for b in &mut branches {
                    b.active = b.branch_id == ab;
                }
            }
        }
        branches.sort_by_key(|b| std::cmp::Reverse(b.active));
        Self {
            id: v["id"].as_i64().unwrap_or(0),
            title: v["title"].as_str().unwrap_or("(untitled)").to_string(),
            project: v["project"].as_str().unwrap_or("").to_string(),
            created_at: v["created_at"].as_i64().unwrap_or(0),
            updated_at: v["updated_at"].as_i64().unwrap_or(0),
            active_seconds: v["active_seconds"].as_i64().unwrap_or(0),
            model: v["model"].as_str().map(String::from),
            size_bytes: v["size_bytes"].as_u64().unwrap_or(0),
            branches,
        }
    }

    pub fn active_branch_item(&self) -> Option<&BranchItem> {
        self.branches
            .iter()
            .find(|b| b.active)
            .or_else(|| self.branches.first())
    }
}

/// Interactive picker state.
pub struct SessionPicker {
    pub sessions: Vec<SessionItem>,
    pub selected: usize,
    pub scroll_top: usize,
    pub project: Option<String>,
    pub done: bool,
    pub selected_id: Option<i64>,
    pub selected_branch: Option<String>,
    /// When `Some`, shows only the highlighted session and its branch_ids (`Alt+S`).
    pub branch_view: Option<i64>,
    pub branch_selected: usize,
    pub query: String,
    pub renaming: Option<String>,
    pub fast_scroll: bool,
    query_cursor: usize,
    query_editor: super::editing::State,
    rename_cursor: usize,
    rename_editor: super::editing::State,
    text_row: Option<(u16, super::editor::Row)>,
    /// The terminal cell of the text caret as (row, column), one-based like
    /// `text_row` and `App::cursor_terminal`: both painters send it unchanged,
    /// so a zero-based value here drew the bar on the box's top rule.
    pub(super) caret: Option<(u16, u16)>,
    pub rename_session_id: Option<i64>,
    pub pending_rename: Option<(i64, String)>,
    pub pending_branch_rename: Option<(i64, String, String)>,
    rename_branch_target: Option<(i64, String)>,
    /// Set when the branch view opens: the session list carries branch
    /// summaries without reading transcripts, so the full view loads the one
    /// selected session's live turn counts.
    pub branches_load: Option<i64>,
    /// Global confirmation status (for example `press ctrl+c again to leave`)
    /// shown on the picker footer while armed.
    pub confirmation: Option<String>,
    prev_frame: Vec<String>,
    /// Last drawn row → filtered item; never guess layout in the input path.
    hit_rows: Vec<Option<usize>>,
    selection: Option<super::selection::Selection>,
    selection_rows: Vec<super::selection::Row>,
    selection_size: Option<(u16, u16)>,
    selection_cancelled: bool,
}

impl SessionPicker {
    /// Margin from visible top/bottom boundary where auto-scrolling begins.
    #[cfg(test)]
    pub const SCROLL_MARGIN: usize = 3;

    /// Branches parsed from a `SessionBranches` reply, active first like the
    /// session-list summary.
    pub fn branches_from_json(v: &serde_json::Value) -> Vec<BranchItem> {
        let mut branches: Vec<BranchItem> = v
            .as_array()
            .into_iter()
            .flatten()
            .map(BranchItem::from_json)
            .collect();
        branches.sort_by_key(|b| std::cmp::Reverse(b.active));
        branches
    }

    /// Replace one session's branch summary with the full branch view data.
    pub fn apply_branches(&mut self, session_id: i64, mut branches: Vec<BranchItem>) {
        if branches.is_empty() {
            return;
        }
        branches.sort_by_key(|b| std::cmp::Reverse(b.active));
        if let Some(session) = self.sessions.iter_mut().find(|s| s.id == session_id) {
            session.branches = branches;
            if self.branch_view == Some(session_id) {
                self.branch_selected = self
                    .branch_selected
                    .min(session.branches.len().saturating_sub(1));
            }
        }
    }

    pub fn new(sessions: Vec<SessionItem>, project: Option<String>) -> Self {
        Self {
            sessions,
            selected: 0,
            scroll_top: 0,
            project,
            done: false,
            selected_id: None,
            selected_branch: None,
            branch_view: None,
            branch_selected: 0,
            query: String::new(),
            renaming: None,
            fast_scroll: false,
            query_cursor: 0,
            query_editor: super::editing::State::default(),
            rename_cursor: 0,
            rename_editor: super::editing::State::default(),
            text_row: None,
            caret: None,
            rename_session_id: None,
            pending_rename: None,
            pending_branch_rename: None,
            rename_branch_target: None,
            branches_load: None,
            confirmation: None,
            prev_frame: Vec::new(),
            hit_rows: Vec::new(),
            selection: None,
            selection_rows: Vec::new(),
            selection_size: None,
            selection_cancelled: false,
        }
    }

    /// Returns session indices that match the active search query.
    pub fn filtered_indices(&self) -> Vec<usize> {
        let q = self.query.trim().to_lowercase();
        if q.is_empty() {
            return (0..self.sessions.len()).collect();
        }
        self.sessions
            .iter()
            .enumerate()
            .filter_map(|(idx, s)| {
                let title_matches = s.title.to_lowercase().contains(&q);
                let id_matches = s.id.to_string().contains(&q) || format!("#{}", s.id).contains(&q);
                let model_matches = s
                    .model
                    .as_deref()
                    .map(|m| m.to_lowercase().contains(&q))
                    .unwrap_or(false);
                let date_matches = epoch_ymd_hm(s.updated_at).contains(&q);
                if title_matches || id_matches || model_matches || date_matches {
                    Some(idx)
                } else {
                    None
                }
            })
            .collect()
    }

    /// Calculates how many sessions fit in the available terminal height.
    pub fn visible_capacity(rows: u16) -> usize {
        let overhead = 10;
        let avail = rows.saturating_sub(overhead) as usize;
        let spacing = if rows >= 22 { 3 } else { 2 };
        (avail / spacing).max(1)
    }

    /// Moves cursor down by one item, auto-scrolling before reaching the bottom edge.
    pub fn move_down(&mut self, visible_capacity: usize) {
        let filtered = self.filtered_indices();
        if filtered.is_empty() {
            return;
        }
        if self.selected + 1 < filtered.len() {
            self.selected += 1;
            self.adjust_scroll(visible_capacity, filtered.len());
        }
    }

    /// Moves cursor up by one item, auto-scrolling before reaching the top edge.
    pub fn move_up(&mut self, visible_capacity: usize) {
        let filtered = self.filtered_indices();
        if filtered.is_empty() {
            return;
        }
        if self.selected > 0 {
            self.selected -= 1;
            self.adjust_scroll(visible_capacity, filtered.len());
        }
    }

    /// Advances by a page down.
    pub fn page_down(&mut self, visible_capacity: usize) {
        let filtered = self.filtered_indices();
        if filtered.is_empty() {
            return;
        }
        let step = visible_capacity.saturating_sub(2).max(1);
        self.selected = (self.selected + step).min(filtered.len().saturating_sub(1));
        self.adjust_scroll(visible_capacity, filtered.len());
    }

    /// Advances by a page up.
    pub fn page_up(&mut self, visible_capacity: usize) {
        let filtered = self.filtered_indices();
        if filtered.is_empty() {
            return;
        }
        let step = visible_capacity.saturating_sub(2).max(1);
        self.selected = self.selected.saturating_sub(step);
        self.adjust_scroll(visible_capacity, filtered.len());
    }

    /// Tests the shared scroll clamp independently of input editing.
    #[cfg(test)]
    pub fn move_home(&mut self, visible_capacity: usize) {
        self.selected = 0;
        let total = self.filtered_indices().len();
        self.adjust_scroll(visible_capacity, total);
    }

    /// Tests the shared scroll clamp independently of input editing.
    #[cfg(test)]
    pub fn move_end(&mut self, visible_capacity: usize) {
        let filtered = self.filtered_indices();
        if !filtered.is_empty() {
            self.selected = filtered.len() - 1;
            self.adjust_scroll(visible_capacity, filtered.len());
        }
    }

    /// Adjusts `scroll_top` maintaining `SCROLL_MARGIN` distance from edges.
    pub fn adjust_scroll(&mut self, visible_capacity: usize, total: usize) {
        if visible_capacity == 0 || total == 0 {
            self.scroll_top = 0;
            return;
        }
        if total <= visible_capacity {
            self.scroll_top = 0;
            return;
        }
        let max_scroll = total.saturating_sub(visible_capacity);
        let m = (super::runtime_configuration().number("ui.scroll_margin") as usize)
            .min(visible_capacity.saturating_sub(1) / 2);

        // Scrolling down: trigger when selection reaches visible_capacity - m
        if self.selected >= self.scroll_top + visible_capacity.saturating_sub(m) {
            let target = (self.selected + m + 1).saturating_sub(visible_capacity);
            self.scroll_top = target.min(max_scroll);
        }
        // Scrolling up: trigger when selection reaches scroll_top + m
        if self.selected < self.scroll_top + m {
            self.scroll_top = self.selected.saturating_sub(m);
        }
        self.scroll_top = self.scroll_top.min(max_scroll);
    }

    /// Handles a key event in the picker.
    pub fn on_key(&mut self, key: Key, rows: u16, _cols: u16) {
        let cap = Self::visible_capacity(rows);

        if let Key::Mouse(mouse) = &key {
            use super::selection::{Point, Selection};
            let point = Point {
                row: mouse.row,
                col: mouse.col,
            };
            match mouse.kind {
                Click::Press => {
                    self.selection_cancelled = false;
                    self.selection = Some(Selection {
                        anchor: point,
                        head: point,
                        moved: false,
                    });
                    return;
                }
                Click::Drag => {
                    if let Some(selection) = &mut self.selection {
                        selection.head = point;
                        selection.moved |= selection.anchor != point;
                    }
                    return;
                }
                Click::Release => {
                    if std::mem::take(&mut self.selection_cancelled) {
                        self.selection = None;
                        return;
                    }
                    if let Some(mut selection) = self.selection.take() {
                        selection.head = point;
                        let input = self
                            .text_row
                            .as_ref()
                            .is_some_and(|(row, _)| *row == selection.anchor.row);
                        let jitter = !selection.moved
                            && selection.anchor.row == point.row
                            && selection.anchor.col.abs_diff(point.col) <= 1;
                        if selection.moved || (selection.anchor != point && (input || !jitter)) {
                            selection.moved = true;
                            let text = self
                                .text_copy(selection.anchor, point)
                                .unwrap_or_else(|| selection.selected_text(&self.selection_rows));
                            term::copy(&text);
                            return;
                        }
                    }
                }
                Click::WheelUp | Click::WheelDown => {
                    self.selection_cancelled |= self.selection.take().is_some();
                }
            }
        } else {
            self.selection_cancelled |= self.selection.take().is_some();
        }
        // Rename mode handling (session title or branch label; Alt+R remains Redo inside editor)
        if self.renaming.is_some() {
            match key {
                Key::Enter => {
                    if let Some(new_text) = self.renaming.take() {
                        let trimmed = new_text.trim().to_string();
                        if !trimmed.is_empty() {
                            if let Some((sid, branch_id)) = self.rename_branch_target.take() {
                                if let Some(s) = self.sessions.iter_mut().find(|s| s.id == sid) {
                                    if let Some(b) =
                                        s.branches.iter_mut().find(|b| b.branch_id == branch_id)
                                    {
                                        b.label = trimmed.clone();
                                    }
                                }
                                self.pending_branch_rename = Some((sid, branch_id, trimmed));
                            } else if let Some(sid) = self.rename_session_id.take() {
                                if let Some(s) = self.sessions.iter_mut().find(|s| s.id == sid) {
                                    s.title = trimmed.clone();
                                }
                                self.pending_rename = Some((sid, trimmed));
                            }
                        }
                    }
                    self.renaming = None;
                    self.rename_session_id = None;
                    self.rename_branch_target = None;
                }
                Key::Esc => {
                    self.renaming = None;
                    self.rename_session_id = None;
                    self.rename_branch_target = None;
                }
                Key::Mouse(m) if m.kind == Click::Release => {
                    self.text_click(m.row, m.col);
                }
                _ => {
                    if let Some(text) = self.renaming.as_mut() {
                        self.rename_editor.key(
                            text,
                            &mut self.rename_cursor,
                            &key,
                            super::editing::Options::single(200, 4096),
                        );
                    }
                }
            }
            return;
        }

        // Branch view mode (Alt+S)
        if let Some(sid) = self.branch_view {
            let branches_len = self
                .sessions
                .iter()
                .find(|s| s.id == sid)
                .map(|s| s.branches.len())
                .unwrap_or(0);
            match key {
                Key::Alt('s') | Key::Esc => {
                    self.branch_view = None;
                    self.branch_selected = 0;
                    self.branches_load = None;
                }
                Key::Alt('r' | 'R') => {
                    if let Some(s) = self.sessions.iter().find(|s| s.id == sid) {
                        if let Some(b) = s.branches.get(self.branch_selected) {
                            self.rename_session_id = None;
                            self.rename_branch_target = Some((s.id, b.branch_id.clone()));
                            self.rename_cursor = b.label.len();
                            self.rename_editor.reset();
                            self.renaming = Some(b.label.clone());
                        }
                    }
                }
                Key::Ctrl('c') => {
                    self.selected_id = None;
                    self.selected_branch = None;
                    self.done = true;
                }
                Key::Up => {
                    self.branch_selected = self.branch_selected.saturating_sub(1);
                }
                Key::Down if branches_len > 0 => {
                    self.branch_selected = (self.branch_selected + 1).min(branches_len - 1);
                }
                Key::Enter => {
                    if let Some(s) = self.sessions.iter().find(|s| s.id == sid) {
                        if let Some(b) = s.branches.get(self.branch_selected) {
                            self.selected_id = Some(s.id);
                            self.selected_branch = Some(b.branch_id.clone());
                            self.done = true;
                        }
                    }
                }
                Key::Mouse(m) if matches!(m.kind, Click::WheelUp | Click::WheelDown) => {
                    let mult = if self.fast_scroll || m.modifiers.ctrl || m.modifiers.alt {
                        crate::ui::FAST_WHEEL
                    } else {
                        1
                    };
                    for _ in 0..mult {
                        if m.kind == Click::WheelUp {
                            self.branch_selected = self.branch_selected.saturating_sub(1);
                        } else if branches_len > 0 {
                            self.branch_selected = (self.branch_selected + 1).min(branches_len - 1);
                        }
                    }
                }
                Key::Mouse(m) if m.kind == Click::Release => {
                    if let Some(Some(item)) = self.hit_rows.get(m.row.saturating_sub(1) as usize) {
                        let item = *item;
                        if item == self.branch_selected {
                            if let Some(s) = self.sessions.iter().find(|s| s.id == sid) {
                                if let Some(b) = s.branches.get(item) {
                                    self.selected_id = Some(s.id);
                                    self.selected_branch = Some(b.branch_id.clone());
                                    self.done = true;
                                }
                            }
                        } else if item < branches_len {
                            self.branch_selected = item;
                        }
                    }
                }
                _ => {}
            }
            return;
        }

        // Normal browsing mode handling
        match key {
            Key::Alt('s') => {
                let filtered = self.filtered_indices();
                if let Some(&idx) = filtered.get(self.selected) {
                    let s = &self.sessions[idx];
                    self.branch_view = Some(s.id);
                    self.branch_selected = s.branches.iter().position(|b| b.active).unwrap_or(0);
                    self.branches_load = Some(s.id);
                }
            }
            Key::Alt('r' | 'R') => {
                let filtered = self.filtered_indices();
                if let Some(&idx) = filtered.get(self.selected) {
                    let s = &self.sessions[idx];
                    self.rename_branch_target = None;
                    self.rename_session_id = Some(s.id);
                    self.rename_cursor = s.title.len();
                    self.rename_editor.reset();
                    self.renaming = Some(s.title.clone());
                }
            }
            Key::Up => self.move_up(cap),
            Key::Down => self.move_down(cap),
            Key::PageUp => self.page_up(cap),
            Key::PageDown => self.page_down(cap),
            Key::Mouse(m) if matches!(m.kind, Click::WheelUp | Click::WheelDown) => {
                let mult = if self.fast_scroll || m.modifiers.ctrl || m.modifiers.alt {
                    crate::ui::FAST_WHEEL
                } else {
                    1
                };
                for _ in 0..mult {
                    if m.kind == Click::WheelUp {
                        self.move_up(cap);
                    } else {
                        self.move_down(cap);
                    }
                }
            }
            Key::Mouse(m) if m.kind == Click::Release => {
                if self.text_click(m.row, m.col) {
                    return;
                }
                if let Some(Some(item)) = self.hit_rows.get(m.row.saturating_sub(1) as usize) {
                    let item = *item;
                    if item == self.selected {
                        self.selected_id = self
                            .filtered_indices()
                            .get(item)
                            .map(|&idx| self.sessions[idx].id);
                        self.done = self.selected_id.is_some();
                    } else {
                        self.selected = item;
                    }
                }
            }
            Key::Enter => {
                let filtered = self.filtered_indices();
                if let Some(&idx) = filtered.get(self.selected) {
                    self.selected_id = Some(self.sessions[idx].id);
                }
                self.done = true;
            }
            Key::Esc => {
                if !self.query.is_empty() {
                    self.query.clear();
                    self.query_cursor = 0;
                    self.query_editor.reset();
                    self.selected = 0;
                    self.scroll_top = 0;
                } else {
                    self.selected_id = None;
                    self.done = true;
                }
            }
            Key::Ctrl('c') => {
                self.selected_id = None;
                self.done = true;
            }
            _ => {
                let before = self.query.clone();
                self.query_editor.key(
                    &mut self.query,
                    &mut self.query_cursor,
                    &key,
                    super::editing::Options::single(4096, 16_384),
                );
                if before != self.query {
                    self.selected = 0;
                    self.scroll_top = 0;
                }
            }
        }
    }

    fn text_copy(
        &self,
        first: super::selection::Point,
        last: super::selection::Point,
    ) -> Option<String> {
        let (row, geometry) = self.text_row.as_ref()?;
        if first.row != *row || last.row != *row {
            return None;
        }
        Some(super::selection::source(
            self.renaming.as_ref().unwrap_or(&self.query),
            geometry.caret_at(first.col),
            geometry.caret_at(last.col),
        ))
    }

    fn text_click(&mut self, row: u16, col: u16) -> bool {
        let Some((line, geometry)) = self.text_row.as_ref() else {
            return false;
        };
        if row != *line {
            return false;
        }
        let at = geometry.caret_at(col);
        if let Some(text) = self.renaming.as_ref() {
            self.rename_editor.place(text, &mut self.rename_cursor, at);
        } else {
            self.query_editor
                .place(&self.query, &mut self.query_cursor, at);
        }
        true
    }

    /// Composes the terminal output lines matching Foto 1 aesthetic.
    pub fn compose(&mut self, rows: u16, cols: u16) -> Vec<String> {
        if self.selection_size.is_some_and(|size| size != (rows, cols)) {
            self.selection_cancelled |= self.selection.take().is_some();
        }
        self.selection_size = Some((rows, cols));
        let cols = cols.max(20) as usize;
        let filtered = self.filtered_indices();
        let total_filtered = filtered.len();
        if self.selected >= total_filtered && total_filtered > 0 {
            self.selected = total_filtered - 1;
        }
        let current_num = if total_filtered == 0 {
            0
        } else {
            self.selected + 1
        };

        let cap = Self::visible_capacity(rows);
        let spacing = if rows >= 22 { 3 } else { 2 };
        self.adjust_scroll(cap, total_filtered);

        let mut lines = Vec::new();
        self.hit_rows.clear();
        self.text_row = None;
        self.caret = None;
        let indent = "  ";

        // 1. Top header line: Resume session (1 of 50) [Fast scroll] ─────────────────
        let title_prefix = format!("{ACCENT}{BOLD}Resume session{RESET}");
        let count_str = format!("{MUTED}({} of {}){RESET}", current_num, total_filtered);
        let fast_tag = if self.fast_scroll {
            format!(" {ACCENT}[Fast scroll]{RESET}")
        } else {
            String::new()
        };
        let fast_w = if self.fast_scroll {
            " [Fast scroll]".len()
        } else {
            0
        };
        let visible_prefix_w =
            14 + 1 + format!("({} of {})", current_num, total_filtered).len() + fast_w + 1;
        let rule_len = cols.saturating_sub(visible_prefix_w + 1);
        lines.push(format!(
            "{title_prefix} {count_str}{fast_tag} {RULE}{}{RESET}",
            "─".repeat(rule_len)
        ));

        // 2. Blank line
        lines.push(String::new());

        // 3. Search / Rename box container
        let box_w = cols.saturating_sub(4).max(8);
        let inner_w = box_w.saturating_sub(4);

        if self.renaming.is_some() {
            let (tag, label) = if let Some((_, ref bid)) = self.rename_branch_target {
                let t = if cols < 40 {
                    " Rename branch ".to_owned()
                } else {
                    format!(" Rename branch {bid} ")
                };
                let l = if cols < 40 { "Label: " } else { "New label: " };
                (t, l)
            } else {
                let t = if cols < 40 {
                    " Rename ".to_owned()
                } else {
                    format!(" Rename session #{} ", self.rename_session_id.unwrap_or(0))
                };
                let l = if cols < 40 { "Title: " } else { "New title: " };
                (t, l)
            };
            let top_rule_len = box_w.saturating_sub(2 + tag.len() + 1);
            lines.push(format!(
                "{indent}{RULE}╭─{RESET}{ACCENT}{BOLD}{tag}{RESET}{RULE}{}╮{RESET}",
                "─".repeat(top_rule_len)
            ));
            let cur_val = self.renaming.as_deref().unwrap_or("");
            let projection = super::editor::Projection::single_line(cur_val);
            let label_width = super::ansi::width(label);
            let (geometry, col) = projection.window(
                self.rename_cursor,
                inner_w.saturating_sub(label_width),
                5 + label_width,
            );
            let value = geometry.styled(self.rename_editor.selected(cur_val, self.rename_cursor));
            let disp = format!("{label}{value}");
            self.caret = Some((lines.len() as u16 + 1, col as u16));
            self.text_row = Some((lines.len() as u16 + 1, geometry));
            let padded = pad(&format!("{TEXT}{BOLD}{disp}{RESET}"), inner_w);
            lines.push(format!("{indent}{RULE}│ {RESET}{padded}{RULE} │{RESET}"));
            lines.push(format!(
                "{indent}{RULE}╰{}╯{RESET}",
                "─".repeat(box_w.saturating_sub(2))
            ));
        } else {
            lines.push(format!(
                "{indent}{RULE}╭{}╮{RESET}",
                "─".repeat(box_w.saturating_sub(2))
            ));
            let projection = super::editor::Projection::single_line(&self.query);
            let (geometry, col) =
                projection.window(self.query_cursor, inner_w.saturating_sub(3), 7);
            let search_content = if self.query.is_empty() {
                format!("{FAINT}{}{RESET}", truncate("⌕ Search...", inner_w))
            } else {
                format!(
                    "{TEXT}⌕ {}{RESET}",
                    geometry.styled(self.query_editor.selected(&self.query, self.query_cursor))
                )
            };
            self.caret = Some((lines.len() as u16 + 1, col as u16));
            self.text_row = Some((lines.len() as u16 + 1, geometry));
            let padded = pad(&search_content, inner_w);
            lines.push(format!("{indent}{RULE}│ {RESET}{padded}{RULE} │{RESET}"));
            lines.push(format!(
                "{indent}{RULE}╰{}╯{RESET}",
                "─".repeat(box_w.saturating_sub(2))
            ));
        }

        // 4. Blank line
        lines.push(String::new());

        // 5. Workspace label
        let ws_label = match self.project.as_deref() {
            Some(p) => std::path::Path::new(p)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(p),
            None => "Rune",
        };
        lines.push(format!("{indent}{MUTED}{ws_label}{RESET}"));
        lines.push(String::new());

        if let Some(sid) = self.branch_view {
            if let Some(s) = self.sessions.iter().find(|s| s.id == sid) {
                let active_info = s
                    .active_branch_item()
                    .map(|b| format!(" · active: {} ({})", b.branch_id, b.label))
                    .unwrap_or_default();
                lines.push(format!(
                    "{indent}{ACCENT}{BOLD}Session #{}{RESET} {TEXT}{}{RESET}{MUTED}{active_info}{RESET}",
                    s.id,
                    truncate(
                        &s.title,
                        cols.saturating_sub(14 + super::ansi::width(&s.id.to_string()) + super::ansi::width(&active_info))
                    )
                ));
                lines.push(String::new());
                for (bi, b) in s.branches.iter().enumerate() {
                    let is_sel = bi == self.branch_selected;
                    let arrow = if is_sel {
                        format!("{ACCENT}{BOLD}❯ {RESET}")
                    } else {
                        "  ".to_string()
                    };
                    let cmd_hint = if b.branch_id == "main" {
                        format!("rune -resume {}", s.id)
                    } else {
                        format!("rune -resume {} -branch {}", s.id, b.branch_id)
                    };
                    let dt = if b.created_at > 0 {
                        epoch_ymd_hm(b.created_at)
                    } else {
                        "-".into()
                    };
                    let active_tag = if b.active { " · active" } else { "" };
                    self.hit_rows.resize(lines.len(), None);
                    self.hit_rows.extend([Some(bi), Some(bi)]);
                    let title_ink = if is_sel {
                        format!("{TEXT}{BOLD}")
                    } else {
                        TEXT.to_string()
                    };
                    lines.push(format!(
                        "{indent}{arrow}{title_ink}{}{RESET} {MUTED}({}){active_tag}{RESET}",
                        b.branch_id, b.label
                    ));
                    lines.push(format!(
                        "{indent}  {FAINT}{cmd_hint} · {} turn(s) · {dt}{RESET}",
                        b.turns
                    ));
                    if spacing == 3 && bi + 1 < s.branches.len() {
                        lines.push(String::new());
                    }
                }
            }
        } else if filtered.is_empty() {
            lines.push(format!("{indent}{MUTED}No matching sessions found.{RESET}"));
            if !self.query.is_empty() {
                lines.push(format!(
                    "{indent}{FAINT}Press Esc to clear search query.{RESET}"
                ));
            } else {
                lines.push(format!(
                    "{indent}{FAINT}Start a new conversation with: rune{RESET}"
                ));
            }
        } else {
            let end_idx = (self.scroll_top + cap).min(total_filtered);
            for (idx, &item_idx) in filtered
                .iter()
                .enumerate()
                .take(end_idx)
                .skip(self.scroll_top)
            {
                let s = &self.sessions[item_idx];
                let is_selected = idx == self.selected;

                // Line 1: Title Row
                let arrow_prefix = if idx == self.scroll_top && self.scroll_top > 0 {
                    format!("{FAINT}↑ {RESET}")
                } else if idx == end_idx - 1 && end_idx < total_filtered {
                    format!("{FAINT}↓ {RESET}")
                } else if is_selected {
                    format!("{ACCENT}{BOLD}❯ {RESET}")
                } else {
                    "  ".to_string()
                };

                let max_title_w = cols.saturating_sub(8);
                let title_text = truncate(&s.title, max_title_w);
                let title_fmt = if is_selected {
                    format!("{TEXT}{BOLD}{title_text}{RESET}")
                } else {
                    format!("{TEXT}{title_text}{RESET}")
                };
                self.hit_rows.resize(lines.len(), None);
                self.hit_rows.extend([Some(idx), Some(idx)]);
                lines.push(format!("{indent}{arrow_prefix}{title_fmt}"));

                // Line 2: Metadata Row (Indented 2 spaces, separated by ' · ')
                // Attributes: ID · Date-time (YYYY-MM-DD HH:MM) · Model · Active
                let dt = if s.updated_at > 0 {
                    epoch_ymd_hm(s.updated_at)
                } else {
                    "-".to_string()
                };
                let model_str = s.model.as_deref().unwrap_or("-");
                let act_str = if s.active_seconds > 0 {
                    format!("active {}", format_duration(s.active_seconds as u64))
                } else {
                    "active -".to_string()
                };
                let size_str = format_session_size(s.size_bytes);

                let branch_note = match s.active_branch_item() {
                    Some(b) => {
                        let count_tag = if s.branches.len() > 1 {
                            format!(" ({} branches)", s.branches.len())
                        } else {
                            String::new()
                        };
                        if b.label.is_empty() || b.label == b.branch_id {
                            format!(" · branch {}{count_tag}", b.branch_id)
                        } else {
                            format!(" · branch {} ({}){count_tag}", b.branch_id, b.label)
                        }
                    }
                    None => String::new(),
                };
                let meta_content = truncate(
                    &format!(
                        "#{id} · {size} · {dt} · {model} · {act}{branch_note}",
                        id = s.id,
                        size = size_str,
                        dt = dt,
                        model = model_str,
                        act = act_str
                    ),
                    cols.saturating_sub(6).max(12),
                );
                let meta_line = if is_selected {
                    format!("{indent}  {MUTED}{meta_content}{RESET}")
                } else {
                    format!("{indent}  {FAINT}{meta_content}{RESET}")
                };
                lines.push(meta_line);

                // Breathing room between cards if space allows
                if spacing == 3 && idx + 1 < end_idx {
                    lines.push(String::new());
                }
            }
        }

        // 7. Footer bar anchored towards bottom
        while lines.len() < rows.saturating_sub(2) as usize {
            lines.push(String::new());
        }

        if let Some(msg) = self.confirmation.as_deref() {
            lines.push(format!("{indent}{WARN}{msg}{RESET}"));
        } else if self.renaming.is_some() {
            let save_what = if self.rename_branch_target.is_some() {
                "Save label"
            } else {
                "Save title"
            };
            lines.push(format!(
                "{indent}{MUTED}[Enter]{RESET} {FAINT}{save_what}{RESET}   {MUTED}[Esc]{RESET} {FAINT}Cancel rename{RESET}"
            ));
        } else if self.branch_view.is_some() {
            lines.push(format!(
                "{indent}{MUTED}↑/↓{RESET} {FAINT}to navigate{RESET} · {MUTED}Enter{RESET} {FAINT}to resume branch{RESET} · {MUTED}Alt+R{RESET} {FAINT}rename branch{RESET} · {MUTED}Alt+S/Esc{RESET} {FAINT}back to sessions{RESET}"
            ));
        } else {
            lines.push(format!(
                "{indent}{MUTED}↑/↓{RESET} {FAINT}to navigate{RESET} · {MUTED}Enter{RESET} {FAINT}to resume{RESET} · {MUTED}Alt+R{RESET} {FAINT}to rename{RESET} · {MUTED}Alt+S{RESET} {FAINT}to show branch{RESET} · {MUTED}Type{RESET} {FAINT}to search{RESET} · {MUTED}Esc{RESET} {FAINT}to cancel{RESET}"
            ));
        }

        self.selection_rows = lines
            .iter()
            .map(|line| super::selection::Row::from(super::ansi::plain(line)))
            .collect();
        if let Some(row) = self.selection_rows.first_mut() {
            row.spans.clear();
        }
        if let Some((row, geometry)) = &self.text_row {
            let at = usize::from(row.saturating_sub(1));
            let first = geometry.first_col.saturating_sub(1);
            if let Some(row) = self.selection_rows.get_mut(at) {
                row.spans = vec![super::selection::Span {
                    columns: first..first + super::ansi::width(&geometry.text).max(1),
                    region: super::selection::Region::Input,
                    source: None,
                }];
            }
            for edge in [at.saturating_sub(1), at + 1] {
                if let Some(row) = self.selection_rows.get_mut(edge) {
                    row.spans.clear();
                }
            }
        }
        if let Some(selection) = self.selection.filter(|s| s.moved) {
            for (at, line) in lines.iter_mut().enumerate() {
                for range in selection.columns(&self.selection_rows, at) {
                    *line = super::ansi::select(line, range.start, range.end);
                }
            }
        }
        lines
    }

    /// Paints the current picker state to the terminal using differential row updates.
    pub fn paint(&mut self, rows: u16, cols: u16, force: bool) {
        let frame = self.compose(rows, cols);
        let mut out = String::new();
        if force || self.prev_frame.len() != frame.len() {
            out.push_str(CLEAR_SCREEN);
            self.prev_frame = vec![String::new(); frame.len()];
        }
        for (i, line) in frame.iter().enumerate() {
            if self.prev_frame.get(i).map(|p| p != line).unwrap_or(true) {
                out.push_str(&at(i as u16 + 1, 1));
                out.push_str(CLEAR_LINE);
                out.push_str(line);
            }
        }
        out.push_str(RESET);
        if let Some((row, col)) = self.caret {
            out.push_str(&at(row, col));
            out.push_str("\x1b[6 q\x1b[?25h");
        }
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
        self.prev_frame = frame;
    }
}

/// Runs the interactive terminal picker. Returns `Some((id, branch, term))` if a session/branch was chosen.
pub fn pick(
    d: &mut Driver,
    project: Option<&str>,
) -> Result<Option<(i64, Option<String>, term::Term)>, String> {
    super::theme::init();
    term::guard_panics();
    let mut term = term::enter_or_report(true)?;

    let out = super::draw::run_with_loading_transition(
        Some(&term),
        "Loading sessions…",
        Duration::ZERO,
        Duration::from_millis(220),
        || {
            d.call(|id| Command::SessionList {
                id,
                project: project.map(String::from),
            })
        },
    );
    let out = match out {
        Ok(val) => val,
        Err(e) => {
            drop(term);
            return Err(e);
        }
    };
    let raw_list = out["sessions"].as_array().cloned().unwrap_or_default();
    let sessions: Vec<SessionItem> = raw_list.iter().map(SessionItem::from_json).collect();

    if sessions.is_empty() {
        drop(term);
        println!(
            "{}",
            super::cli_ui::empty_state(
                "No sessions yet in this workspace.",
                "Run `rune` to start a new session.",
                super::cli_ui::is_rich()
            )
        );
        return Ok(None);
    }

    let (tx, rx) = std::sync::mpsc::channel();
    crate::ui::input::spawn(tx);

    let mut picker = SessionPicker::new(sessions, project.map(String::from));
    let (mut rows, mut cols) = term.size();
    picker.paint(rows, cols, true);

    let mut ticks: usize = 0;
    let mut activation_failed = false;
    // Keys taken from the reader, counted as it counts them (`input::sent`).
    let mut applied: u64 = 0;
    let mut last_key_at: Option<std::time::Instant> = None;
    while !picker.done {
        ticks = ticks.wrapping_add(1);
        let key_opt = match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(k) => Some(k),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };

        let (r, c) = term.size();
        let resized = r != rows || c != cols;
        if resized {
            rows = r;
            cols = c;
        }

        if key_opt.is_some() {
            last_key_at = Some(std::time::Instant::now());
            let mut first = true;
            let mut burst = 0usize;
            // A held arrow arrives as a stream of events: apply the queued
            // burst and paint once, instead of composing and writing the whole
            // list for every repeated key.
            while burst < 128 {
                let key = if first {
                    first = false;
                    key_opt.clone().expect("key_opt checked above")
                } else {
                    match rx.try_recv() {
                        Ok(key) => key,
                        Err(_) => break,
                    }
                };
                burst += 1;
                if crate::ui::input::is_typed(&key) {
                    applied += 1;
                }
                picker.on_key(key, rows, cols);
                if let Some((sid, new_title)) = picker.pending_rename.take() {
                    let _ = d.call(|id| Command::SessionRename {
                        id,
                        session: sid,
                        title: new_title,
                    });
                }
                if let Some((sid, branch, label)) = picker.pending_branch_rename.take() {
                    let _ = d.call(|id| Command::SessionBranchRename {
                        id,
                        session: sid,
                        branch,
                        label,
                    });
                }
                if let Some(sid) = picker.branches_load.take() {
                    if let Ok(out) = d.call(|id| Command::SessionBranches { id, session: sid }) {
                        let branches = SessionPicker::branches_from_json(
                            out.get("branches").unwrap_or(&serde_json::Value::Null),
                        );
                        picker.apply_branches(sid, branches);
                    }
                }
                if picker.done {
                    break;
                }
            }
            if picker.done {
                break;
            }
            picker.paint(rows, cols, false);
        } else {
            let input_waiting = crate::ui::input::sent() != applied;
            let idle = last_key_at.is_none_or(|at| at.elapsed() >= Duration::from_millis(900));
            // A release came while the list was up: the picker activates it as
            // a window does, when nothing typed here would be lost — and comes
            // back as the same list on the new build.
            if !activation_failed
                && !input_waiting
                && idle
                && ticks.is_multiple_of(20)
                && picker.renaming.is_none()
                && picker.query.is_empty()
            {
                // The reader stopped, and every key it read applied here: a
                // key typed from now on waits in the terminal for the new
                // build.
                let parked = || {
                    if crate::ui::input::sent() != applied {
                        return None;
                    }
                    crate::ui::input::park(Duration::from_millis(250))
                        .filter(|_| crate::ui::input::sent() == applied)
                };
                if let Some((exe, parked)) =
                    release_to_activate(d).and_then(|exe| Some((exe, parked()?)))
                {
                    // Back here only when the `exec` failed: not tried again
                    // every second, this build goes on serving the list.
                    term = activate(term, &exe)?;
                    drop(parked);
                    activation_failed = true;
                    picker.paint(rows, cols, true);
                    continue;
                }
            }
            if !input_waiting
                && crate::ui::input::sent() == applied
                && idle
                && ticks.is_multiple_of(40)
                && picker.renaming.is_none()
                && picker.query.is_empty()
            {
                if let Ok(out) = d.call(|id| Command::SessionList {
                    id,
                    project: project.map(String::from),
                }) {
                    let raw_list = out["sessions"].as_array().cloned().unwrap_or_default();
                    let fresh: Vec<SessionItem> =
                        raw_list.iter().map(SessionItem::from_json).collect();
                    if !fresh.is_empty() && fresh != picker.sessions {
                        picker.sessions = fresh;
                        picker.selected =
                            picker.selected.min(picker.sessions.len().saturating_sub(1));
                        if let Some(sid) = picker.branch_view {
                            if let Some(s) = picker.sessions.iter().find(|s| s.id == sid) {
                                picker.branch_selected = picker
                                    .branch_selected
                                    .min(s.branches.len().saturating_sub(1));
                            }
                        }
                        if crate::ui::input::sent() == applied {
                            picker.paint(rows, cols, false);
                        }
                    }
                }
            }
            if resized && crate::ui::input::sent() == applied {
                picker.paint(rows, cols, true);
            }
        }
    }

    // What was typed after the choice belongs to the window it opens, which
    // takes the reader only once its session is reached: kept for it.
    crate::ui::input::release(&rx);
    match picker.selected_id {
        Some(id) => Ok(Some((id, picker.selected_branch.take(), term))),
        None => {
            drop(term);
            Ok(None)
        }
    }
}

/// The build to activate, when a release installed another one where this one
/// runs from and it says it could take this home over (`-upgrade-check`).
///
/// The picker used to have no such check (found 2026-10-09: a `rune -session`
/// list stayed on 0.3.0 after 0.3.1 was installed, reading a home the new
/// build had upgraded), so a release reached it only once a session was
/// picked and the window that opened handed itself over.
#[cfg(not(test))]
fn release_to_activate(d: &Driver) -> Option<std::path::PathBuf> {
    // Where a process cannot become another program (Windows), the list is
    // the next start's to show in the newer build.
    if !runeengine::platform::REPLACES_IN_PLACE {
        return None;
    }
    let exe = crate::build::installed().ok()?;
    (crate::build::replaced(&exe) && crate::build::ready(&exe, Some(&d.db_path))).then_some(exe)
}

/// A unit test runs from a test binary, never an installed build.
#[cfg(test)]
fn release_to_activate(_: &Driver) -> Option<std::path::PathBuf> {
    None
}

// ---------------------------------------------------------------------------
// Resuming a session that belongs to another workspace.
//
// A session may only be resumed inside its own project (the engine holds that
// line). Asking the host to resume one from another folder used to surface
// only "session host exited during startup (exit code 1)" and a log path
// (owner, 2026-12-11): the person was left to find the folder themselves.
// The workspace is now asked of the engine before any host starts, and a
// mismatch is a choice in the app's own vocabulary, not an error.
// ---------------------------------------------------------------------------

/// The workspace a session belongs to, asked of the engine without starting
/// the session's host. `None` when no such session exists anywhere.
pub fn session_project(d: &mut Driver, session: i64) -> Result<Option<String>, String> {
    let out = d.call(|id| Command::SessionList { id, project: None })?;
    Ok(out["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["id"].as_i64() == Some(session))
        .and_then(|row| row["project"].as_str())
        .map(String::from))
}

/// Two folders name the same workspace when their canonical paths agree; a
/// path that cannot be canonicalized (it is gone) only equals itself.
fn same_workspace(a: &str, b: &str) -> bool {
    let canon = |p: &str| {
        runeengine::platform::canonical(std::path::Path::new(p))
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| p.to_string())
    };
    canon(a) == canon(b)
}

/// Why a cross-workspace resume cannot simply proceed, and the command that
/// does resume it where it lives.
fn workspace_mismatch(session: i64, current: &str, belongs: &str) -> String {
    format!(
        "Session #{session} belongs to {belongs}, not {current}. Run `rune -project \"{belongs}\" -resume {session}` there, or open it with `rune -session` inside that folder."
    )
}

/// What the workspace choice resolves to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkspaceChoice {
    Switch,
    Quit,
}

/// The keyboard of the workspace choice: arrows move between the two rows,
/// Enter confirms the row under `❯`, Esc — and the person's plain words `y`
/// and `n` — answer without moving.
fn workspace_key(selected: &mut usize, key: &Key) -> Option<WorkspaceChoice> {
    match key {
        Key::Up => {
            *selected = selected.saturating_sub(1);
            None
        }
        Key::Down => {
            *selected = (*selected + 1).min(1);
            None
        }
        Key::Enter => Some(if *selected == 0 {
            WorkspaceChoice::Switch
        } else {
            WorkspaceChoice::Quit
        }),
        Key::Esc | Key::Ctrl('c') => Some(WorkspaceChoice::Quit),
        Key::Char('y') => Some(WorkspaceChoice::Switch),
        Key::Char('n') | Key::Char('q') => Some(WorkspaceChoice::Quit),
        _ => None,
    }
}

/// One radio row of the choice, drawn with the app's own marks: `❯` is the
/// keyboard's row, `●` is the answer that would be given, `○` the other.
fn workspace_row(row: usize, selected: usize, label: &str) -> String {
    let caret = if row == selected {
        format!("{ACCENT}❯{RESET}")
    } else {
        " ".to_string()
    };
    let radio = if row == selected { "●" } else { "○" };
    if row == selected {
        format!("  {caret} {ACCENT}{BOLD}{radio} {label}{RESET}")
    } else {
        format!("  {caret} {MUTED}{radio} {label}{RESET}")
    }
}

/// The choice, as lines: which session, both folders, the two answers, and
/// the keys — the same header, radio rows and hint line the rest of the app
/// draws.
fn workspace_prompt_frame(
    session: i64,
    current: &str,
    wanted: &str,
    selected: usize,
    cols: u16,
) -> Vec<String> {
    let cols = cols.max(20) as usize;
    let title = format!("{ACCENT}{BOLD}Another workspace{RESET}");
    let sub = format!("{MUTED}session #{session}{RESET}");
    let head_w = "Another workspace".len() + 1 + format!("session #{session}").len();
    let rule = "─".repeat(cols.saturating_sub(head_w + 2).max(4));
    let path_w = cols.saturating_sub(15).max(8);
    vec![
        format!("{title} {sub} {RULE}{rule}{RESET}"),
        String::new(),
        format!(
            "  {MUTED}Workspace{RESET}  {TEXT}{}{RESET}",
            truncate(wanted, path_w)
        ),
        format!(
            "  {MUTED}Current{RESET}    {FAINT}{}{RESET}",
            truncate(current, path_w)
        ),
        String::new(),
        workspace_row(0, selected, "Switch to that workspace and resume"),
        workspace_row(1, selected, "Stay here and quit"),
        String::new(),
        format!("  {FAINT}↑↓ to choose · Enter to confirm · Esc to quit{RESET}"),
    ]
}

/// Repaint only the lines that changed, as the picker does, so an arrow key
/// moves the caret without the screen blinking.
fn paint_prompt(prev: &mut Vec<String>, frame: &[String]) {
    let mut out = String::new();
    if prev.len() != frame.len() {
        out.push_str(CLEAR_SCREEN);
        *prev = vec![String::new(); frame.len()];
    }
    for (i, line) in frame.iter().enumerate() {
        if prev.get(i) != Some(line) {
            out.push_str(&at(i as u16 + 1, 1));
            out.push_str(CLEAR_LINE);
            out.push_str(line);
        }
    }
    out.push_str(RESET);
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(out.as_bytes());
    let _ = stdout.flush();
    *prev = frame.to_vec();
}

/// The loading frame for `-resume <session>`: none during a live-update
/// handover, whose own `Finishing update` frame owns that transition.
pub(super) fn resume_loading_label(session: i64, during_update: bool) -> Option<String> {
    (!during_update).then(|| format!("Loading session #{session}…"))
}

/// The update handover trusts the workspace its previous window launched it
/// for; no blocking `SessionList` lookup while the `Finishing update` frame
/// must keep animating.
fn handover_workspace(current: &str, during_update: bool) -> Option<String> {
    during_update.then(|| current.to_string())
}

/// Resolve which workspace `-resume <session>` opens.
///
/// Returns `Some((project, term))` when the resume may proceed — the caller
/// keeps the already-entered terminal, so no second transition flashes — and
/// `None` when the person chose to stay where they are. A pipe (no terminal)
/// gets a sentence naming both folders instead of a host that cannot start.
///
/// During a live-update handover the window is still in the session it was
/// already in: a separate `Loading session #…` frame here would only flash
/// before the update's own `Finishing update` state, so the lookup runs
/// without its own transition.
pub fn resume_workspace(
    d: &mut Driver,
    session: i64,
    current: String,
    during_update: bool,
    existing_term: Option<term::Term>,
) -> Result<Option<(String, Option<term::Term>)>, String> {
    if existing_term.is_none() && !term::is_tty() {
        let Some(belongs) = session_project(d, session)? else {
            return Err(format!("No session #{session} exists in any workspace."));
        };
        if same_workspace(&belongs, &current) {
            return Ok(Some((current, None)));
        }
        return Err(workspace_mismatch(session, &current, &belongs));
    }

    let term = match existing_term {
        Some(term) => term,
        None => {
            super::theme::init();
            term::guard_panics();
            term::enter_or_report(true)?
        }
    };
    // The update handover already carries the session and the workspace the
    // window was in. Resolving it through SessionList here ran a blocking
    // full-session scan on the UI thread after the early Finishing frame was
    // painted; the field and lock wait could hold that frame still for
    // seconds. Trust the handed workspace and let the animated startup
    // transition reattach to the session.
    if let Some(project) = handover_workspace(&current, during_update) {
        return Ok(Some((project, Some(term))));
    }
    let looked = if let Some(label) = resume_loading_label(session, during_update) {
        super::draw::run_with_loading_transition(
            Some(&term),
            &label,
            Duration::ZERO,
            Duration::from_millis(80),
            || session_project(d, session),
        )
    } else {
        session_project(d, session)
    };
    let belongs = match looked {
        Ok(found) => found,
        Err(e) => {
            drop(term);
            return Err(e);
        }
    };
    let Some(belongs) = belongs else {
        drop(term);
        return Err(format!("No session #{session} exists in any workspace."));
    };
    if same_workspace(&belongs, &current) {
        return Ok(Some((current, Some(term))));
    }
    let wanted = match crate::driver::workspace(Some(std::path::PathBuf::from(&belongs))) {
        Ok(path) => path,
        Err(e) => {
            drop(term);
            return Err(format!(
                "Session #{session} belongs to {belongs}, which cannot be opened: {e}"
            ));
        }
    };

    let (tx, rx) = std::sync::mpsc::channel();
    super::input::spawn(tx);
    let mut selected = 0usize;
    let mut shown: Vec<String> = Vec::new();
    loop {
        let (_, cols) = term.size();
        let frame = workspace_prompt_frame(session, &current, &wanted, selected, cols);
        paint_prompt(&mut shown, &frame);
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(key) => match workspace_key(&mut selected, &key) {
                Some(WorkspaceChoice::Switch) => return Ok(Some((wanted, Some(term)))),
                Some(WorkspaceChoice::Quit) => {
                    drop(term);
                    let rich = super::cli_ui::is_rich();
                    println!(
                        "{}",
                        super::cli_ui::notice(
                            super::cli_ui::Badge::Inactive,
                            &format!("Session #{session} was not resumed."),
                            rich
                        )
                    );
                    println!(
                        "{}",
                        super::cli_ui::hint(
                            &format!(
                                "Resume it there: rune -project \"{wanted}\" -resume {session}"
                            ),
                            rich
                        )
                    );
                    return Ok(None);
                }
                None => {}
            },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    drop(term);
    Ok(None)
}

/// `exec` the build at `exe` with this process's own arguments, the terminal
/// handed over with the alternate screen kept up, so the list is simply drawn
/// again by the new build. Only an `exec` that failed comes back — a file that
/// had just answered `-upgrade-check` and then would not start — and the list
/// has no line to say so on: the terminal is taken again and this build goes
/// on serving it.
fn activate(term: term::Term, exe: &std::path::Path) -> Result<term::Term, String> {
    #[cfg(not(test))]
    {
        term.hand_over();
        let mut command = runeengine::platform::program_command(exe);
        command.args(std::env::args_os().skip(1));
        let _ = crate::handover::exec(crate::handover::Handover::default(), &mut command);
        term::enter_or_report(true)
    }
    #[cfg(test)]
    {
        let _ = exe;
        Ok(term)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_sessions(count: usize) -> Vec<SessionItem> {
        (0..count)
            .map(|i| SessionItem {
                id: (i + 1) as i64,
                title: format!("Session {}", i + 1),
                project: "/workspace".to_string(),
                created_at: 1000,
                updated_at: 1756994400000, // known epoch ms
                active_seconds: (i * 60) as i64,
                model: Some("glm-5.3".to_string()),
                size_bytes: (i * 1024) as u64,
                branches: vec![BranchItem {
                    branch_id: "main".into(),
                    label: "current".into(),
                    turns: 1,
                    created_at: 1000,
                    active: true,
                }],
            })
            .collect()
    }

    #[test]
    fn canonical_editing_matrix_covers_picker_search_and_rename_without_page_aliases() {
        for rename in [false, true] {
            for case in super::super::editing::cases() {
                // Alt+R is the browse-mode rename chord (Poin 1): while
                // searching the canonical Redo chord is consumed as rename
                // (or a no-op when nothing matches) and never reaches the
                // query editor. It stays Redo only inside the rename editor
                // (renaming.is_some()), so that run below feeds the same
                // chord and still asserts the canonical "one ".
                if !rename && case.keys.iter().any(|k| matches!(k, Key::Alt('r' | 'R'))) {
                    continue;
                }
                let mut picker = SessionPicker::new(dummy_sessions(1), None);
                if rename {
                    picker.renaming = Some(case.text.into());
                    picker.rename_cursor = case.at;
                    picker.rename_session_id = Some(1);
                } else {
                    picker.query = case.text.into();
                    picker.query_cursor = case.at;
                }
                for key in case.keys {
                    picker.on_key(key, 34, 120);
                }
                let got = if rename {
                    picker.renaming.as_deref().unwrap()
                } else {
                    &picker.query
                };
                assert_eq!(got, case.expected, "{} rename={rename}", case.name);
                picker.compose(34, 120);
                assert!(picker.caret.is_some());
                assert!(!picker.done);
                assert!(picker.pending_rename.is_none());
            }
        }
        let mut picker = SessionPicker::new(dummy_sessions(20), None);
        picker.query = "Session".into();
        picker.query_cursor = 7;
        picker.on_key(Key::Ctrl('u'), 34, 120);
        assert_eq!(picker.query, "");
        assert_eq!(picker.selected, 0);
        picker.on_key(Key::PageDown, 34, 120);
        assert!(picker.selected > 0);
    }

    #[test]
    fn picker_text_geometry_and_drag_selection_survive_narrow_and_wide_fields() {
        use super::super::input::Modifiers;
        for cols in [20, 32, 60, 120] {
            for rename in [false, true] {
                let mut picker = SessionPicker::new(dummy_sessions(1), None);
                if rename {
                    picker.renaming = Some("abcdef".into());
                    picker.rename_cursor = 6;
                } else {
                    picker.query = "abcdef".into();
                    picker.query_cursor = 6;
                }
                let frame = picker.compose(24, cols);
                let (row, geometry) = picker.text_row.as_ref().unwrap();
                assert!(super::super::ansi::width(&frame[*row as usize - 1]) <= cols as usize);
                let (caret_row, caret_col) = picker.caret.unwrap();
                assert!(caret_row <= 24 && caret_col <= cols);
                assert_eq!(caret_row, *row, "the caret is on the text row");
                if cols >= 32 {
                    let line = *row;
                    let first = geometry.first_col as u16;
                    for (kind, col) in [
                        (Click::Press, first + 1),
                        (Click::Drag, first + 3),
                        (Click::Release, first + 3),
                    ] {
                        picker.on_key(
                            Key::Mouse(Mouse {
                                kind,
                                row: line,
                                col,
                                modifiers: Modifiers::NONE,
                            }),
                            24,
                            cols,
                        );
                    }
                    assert_eq!(super::super::term::take_copies(), vec!["bc"]);
                    assert!(picker.selection.is_none());
                    let released = picker.compose(24, cols);
                    assert!(!released
                        .iter()
                        .any(|line| line.contains(super::super::ansi::REVERSE)));
                    picker.on_key(Key::Char('X'), 24, cols);
                    let value = picker.renaming.as_deref().unwrap_or(&picker.query);
                    assert_eq!(value, "abcdefX", "cols={cols} rename={rename}");
                    for kind in [Click::Press, Click::Release] {
                        picker.on_key(
                            Key::Mouse(Mouse {
                                kind,
                                row: line,
                                col: first + 1,
                                modifiers: Modifiers::NONE,
                            }),
                            24,
                            cols,
                        );
                    }
                    picker.on_key(Key::Char('Y'), 24, cols);
                    assert_eq!(
                        picker.renaming.as_deref().unwrap_or(&picker.query),
                        "aYbcdefX"
                    );
                    assert!(!picker.done);
                    assert!(picker.pending_rename.is_none());
                }
            }
        }
    }

    /// The caret the app sends to the terminal sits on the box's text row,
    /// one cell after the character it follows, never on the top rule above.
    #[test]
    fn app_caret_follows_the_text_inside_the_box_in_search_and_rename() {
        use super::super::ansi;
        for cols in [20u16, 32, 60, 120] {
            for rename in [false, true] {
                for (text, cursor) in [("abcdef", 6), ("abcdef", 3), ("é界x", "é界x".len())] {
                    let mut app = crate::ui::App::for_test();
                    let mut picker = SessionPicker::new(dummy_sessions(3), None);
                    if rename {
                        picker.renaming = Some(text.into());
                        picker.rename_cursor = cursor;
                    } else {
                        picker.query = text.into();
                        picker.query_cursor = cursor;
                    }
                    app.session_picker = Some(picker);
                    let frame = crate::ui::draw::compose_for_test(&mut app, 24, cols);
                    let (row, col) = app.cursor_terminal.expect("the picker shows a caret");
                    let line = ansi::plain(&frame[row as usize - 1]);
                    let ctx = format!("cols={cols} rename={rename} text={text:?} line={line:?}");
                    assert!(line.contains('│'), "caret is on a box text row: {ctx}");
                    assert!(
                        !ansi::plain(&frame[row as usize - 2]).contains('│'),
                        "the row above the caret row is the top rule: {ctx}"
                    );
                    let before = ansi::slice(&line, 0, col as usize - 1);
                    let typed = &text[..cursor];
                    let tail: String = typed
                        .chars()
                        .rev()
                        .take(3)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    assert!(
                        before.ends_with(&tail),
                        "caret follows the typed text: {ctx}"
                    );
                    assert!(
                        ansi::width(&before) < col as usize,
                        "caret column is one past the last character before it: {ctx}"
                    );
                }
            }
        }
        // Empty search: the placeholder row still holds the caret.
        let mut app = crate::ui::App::for_test();
        app.session_picker = Some(SessionPicker::new(dummy_sessions(3), None));
        let frame = crate::ui::draw::compose_for_test(&mut app, 24, 80);
        let (row, _) = app.cursor_terminal.unwrap();
        assert!(ansi::plain(&frame[row as usize - 1]).contains("Search..."));
    }

    #[test]
    fn picker_clicks_follow_drawn_filtered_cards_and_never_resume_a_drag() {
        use crate::ui::input::Modifiers;
        let mut picker = SessionPicker::new(dummy_sessions(30), None);
        picker.query = "Session 2".into();
        let _ = picker.compose(34, 120);
        let row = picker
            .hit_rows
            .iter()
            .position(|hit| *hit == Some(1))
            .unwrap() as u16
            + 1;
        let send = |picker: &mut SessionPicker, kind, row, col| {
            picker.on_key(
                Key::Mouse(Mouse {
                    kind,
                    row,
                    col,
                    modifiers: Modifiers::NONE,
                }),
                34,
                120,
            )
        };
        send(&mut picker, Click::Press, row, 8);
        send(&mut picker, Click::Release, row, 8);
        assert_eq!(picker.selected, 1);
        assert!(!picker.done);
        let _ = picker.compose(34, 120);
        send(&mut picker, Click::Press, row, 8);
        send(&mut picker, Click::Drag, row, 30);
        send(&mut picker, Click::Release, row, 30);
        assert!(!picker.done);
        // Clicking the metadata of the already-selected card resumes it.
        send(&mut picker, Click::Press, row + 1, 8);
        send(&mut picker, Click::Release, row + 1, 8);
        assert!(picker.done);
        assert_eq!(picker.selected_id, Some(20));
    }

    #[test]
    fn picker_navigation_and_selection() {
        let sessions = dummy_sessions(5);
        let mut picker = SessionPicker::new(sessions, Some("/workspace".into()));

        assert_eq!(picker.selected, 0);
        picker.move_down(10);
        assert_eq!(picker.selected, 1);
        picker.move_up(10);
        assert_eq!(picker.selected, 0);
        picker.move_up(10);
        assert_eq!(picker.selected, 0); // clamp at 0

        picker.move_end(10);
        assert_eq!(picker.selected, 4);
        picker.move_home(10);
        assert_eq!(picker.selected, 0);
    }

    #[test]
    fn auto_scroll_triggers_at_margin_distance() {
        let sessions = dummy_sessions(20);
        let mut picker = SessionPicker::new(sessions, None);
        let cap = 10;
        let m = SessionPicker::SCROLL_MARGIN; // 3

        assert_eq!(picker.scroll_top, 0);

        // Move cursor down to index 6 (distance from bottom 9 is 3 rows)
        for _ in 0..6 {
            picker.move_down(cap);
        }
        assert_eq!(picker.selected, 6);
        assert_eq!(picker.scroll_top, 0);

        // Reaching index 7 triggers scroll margin (cap - m = 10 - 3 = 7)
        picker.move_down(cap);
        assert_eq!(picker.selected, cap - m);
        assert_eq!(picker.scroll_top, 1); // Auto-scrolled ahead!

        picker.move_down(cap);
        assert_eq!(picker.selected, 8);
        assert_eq!(picker.scroll_top, 2);

        // Now move up: moving up triggers auto-scroll when reaching scroll_top + m = 2 + 3 = 5
        picker.move_up(cap);
        assert_eq!(picker.selected, 7);
        assert_eq!(picker.scroll_top, 2);

        picker.move_up(cap);
        assert_eq!(picker.selected, 6);
        assert_eq!(picker.scroll_top, 2);

        picker.move_up(cap);
        assert_eq!(picker.selected, 5);
        assert_eq!(picker.scroll_top, 2);

        // At index 4 (< scroll_top + m = 5), auto-scrolling upward triggers!
        picker.move_up(cap);
        assert_eq!(picker.selected, 4);
        assert_eq!(picker.scroll_top, 1);

        picker.move_up(cap);
        assert_eq!(picker.selected, 3);
        assert_eq!(picker.scroll_top, 0);
    }

    #[test]
    fn page_navigation_and_clamping() {
        let sessions = dummy_sessions(30);
        let mut picker = SessionPicker::new(sessions, None);
        let cap = 10;

        picker.page_down(cap);
        assert_eq!(picker.selected, 8);
        assert!(picker.scroll_top > 0);

        picker.page_up(cap);
        assert_eq!(picker.selected, 0);
        assert_eq!(picker.scroll_top, 0);
    }

    #[test]
    fn search_filtering_and_clamping() {
        let mut sessions = dummy_sessions(5);
        sessions[2].title = "Fix premature compaction".to_string();
        sessions[2].model = Some("claude-3-7-sonnet".to_string());

        let mut picker = SessionPicker::new(sessions, None);
        assert_eq!(picker.filtered_indices().len(), 5);

        // Search by title keyword
        picker.on_key(Key::Char('p'), 24, 80);
        picker.on_key(Key::Char('r'), 24, 80);
        picker.on_key(Key::Char('e'), 24, 80);
        assert_eq!(picker.query, "pre");
        let filtered = picker.filtered_indices();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0], 2);

        // Clear query with Backspace
        picker.on_key(Key::Backspace, 24, 80);
        picker.on_key(Key::Backspace, 24, 80);
        picker.on_key(Key::Backspace, 24, 80);
        assert_eq!(picker.filtered_indices().len(), 5);

        // Search by model name
        picker.on_key(Key::Char('s'), 24, 80);
        picker.on_key(Key::Char('o'), 24, 80);
        picker.on_key(Key::Char('n'), 24, 80);
        let filtered = picker.filtered_indices();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0], 2);

        // Esc clears search query
        picker.on_key(Key::Esc, 24, 80);
        assert!(picker.query.is_empty());
        assert_eq!(picker.filtered_indices().len(), 5);
        assert!(!picker.done);
    }

    #[test]
    fn rename_mode_lifecycle() {
        let sessions = dummy_sessions(3);
        let mut picker = SessionPicker::new(sessions, None);

        // Select item 1
        picker.move_down(10);
        assert_eq!(picker.selected, 1);

        // Press Alt+R to start renaming
        picker.on_key(Key::Alt('r'), 24, 80);
        assert_eq!(picker.rename_session_id, Some(2));
        assert_eq!(picker.renaming.as_deref(), Some("Session 2"));

        // Type characters
        picker.on_key(Key::Backspace, 24, 80); // removes '2'
        picker.on_key(Key::Char('X'), 24, 80); // adds 'X'
        assert_eq!(picker.renaming.as_deref(), Some("Session X"));

        // While renaming, Alt+R performs Redo inside the text editor (not restarting rename)
        picker.on_key(Key::Ctrl('_'), 24, 80); // undo 'X'
        assert_eq!(picker.renaming.as_deref(), Some("Session "));
        picker.on_key(Key::Alt('r'), 24, 80); // redo 'X'
        assert_eq!(picker.renaming.as_deref(), Some("Session X"));

        // Commit with Enter
        picker.on_key(Key::Enter, 24, 80);
        assert!(picker.renaming.is_none());
        assert_eq!(picker.pending_rename, Some((2, "Session X".to_string())));
        assert_eq!(picker.sessions[1].title, "Session X");

        // Esc cancels without committing
        picker.on_key(Key::Alt('r'), 24, 80);
        picker.on_key(Key::Char('!'), 24, 80);
        picker.on_key(Key::Esc, 24, 80);
        assert!(picker.renaming.is_none());
        assert_eq!(picker.sessions[1].title, "Session X");
    }

    #[test]
    fn compose_renders_foto1_layout() {
        let sessions = dummy_sessions(3);
        let mut picker = SessionPicker::new(sessions, Some("/home/user/Clode".into()));
        let lines = picker.compose(24, 80);

        assert!(!lines.is_empty());
        let full = lines.join("\n");

        // Header line matching Foto 1
        assert!(full.contains("Resume session"));
        assert!(full.contains("(1 of 3)"));

        // Search container
        assert!(full.contains("⌕ Search..."));

        // Workspace label
        assert!(full.contains("Clode"));

        // Session list content
        assert!(full.contains("Session 1"));
        assert!(full.contains("#1"));
        assert!(full.contains("glm-5.3"));
        assert!(full.contains("active"));

        // Footer shortcuts matching Foto 1 requested subset
        assert!(full.contains("to navigate"));
        assert!(full.contains("to resume"));
        assert!(full.contains("to rename"));
        assert!(full.contains("to search"));
        assert!(full.contains("to cancel"));

        // Verify mode is NOT displayed
        assert!(!full.contains("[ask]"));
        assert!(!full.contains("[auto]"));
        assert!(!full.contains("[full]"));
    }

    #[test]
    fn compose_reflects_active_theme() {
        use crate::ui::ansi::{set_depth, Depth, ACCENT};
        use crate::ui::theme::{self, ThemeMode};

        set_depth(Depth::True);
        let sessions = dummy_sessions(1);
        let mut picker = SessionPicker::new(sessions, Some("/workspace".into()));

        // Amber theme
        theme::set_theme(ThemeMode::Amber);
        let lines_amber = picker.compose(24, 80).join("\n");
        let amber_code = format!("{ACCENT}");
        assert!(lines_amber.contains(&amber_code));

        // Cyan theme
        theme::set_theme(ThemeMode::Cyan);
        let lines_cyan = picker.compose(24, 80).join("\n");
        let cyan_code = format!("{ACCENT}");
        assert!(lines_cyan.contains(&cyan_code));
        assert_ne!(amber_code, cyan_code);

        // Reset to Violet
        theme::set_theme(ThemeMode::Violet);
    }

    #[test]
    fn alt_s_toggles_single_session_branch_view_and_selects_branch() {
        let mut sessions = dummy_sessions(3);
        sessions[0].branches.push(BranchItem {
            branch_id: "b1".into(),
            label: "before rewind to turn 2".into(),
            turns: 4,
            created_at: 2000,
            active: false,
        });
        let mut picker = SessionPicker::new(sessions, Some("/workspace".into()));
        let hint_frame = picker.compose(24, 120).join("\n");
        assert!(hint_frame.contains("Alt+S") && hint_frame.contains("show branch"));

        picker.on_key(Key::Alt('s'), 24, 120);
        assert_eq!(picker.branch_view, Some(1));
        assert_eq!(picker.branches_load, Some(1));
        let loaded = SessionPicker::branches_from_json(&serde_json::json!([
            {"branch_id": "main", "label": "current", "turns": 9, "created_at": 1000, "active": true},
            {"branch_id": "b1", "label": "before rewind to turn 2", "turns": 7, "created_at": 2000, "active": false}
        ]));
        picker.apply_branches(1, loaded);
        assert_eq!(picker.sessions[0].branches[0].turns, 9);
        assert_eq!(picker.sessions[0].branches[1].turns, 7);
        let branch_frame = picker.compose(24, 120).join("\n");
        assert!(branch_frame.contains("Session #1"));
        assert!(branch_frame.contains("b1"));
        assert!(!branch_frame.contains("Session 2"));

        picker.on_key(Key::Down, 24, 120);
        picker.on_key(Key::Enter, 24, 120);
        assert!(picker.done);
        assert_eq!(picker.selected_id, Some(1));
        assert_eq!(picker.selected_branch.as_deref(), Some("b1"));
    }

    #[test]
    fn session_item_from_json_normalizes_current_and_sorts_active_branch_first() {
        let item = SessionItem::from_json(&serde_json::json!({
            "id": 7,
            "title": "Fix branches",
            "project": "/work",
            "created_at": 100,
            "updated_at": 200,
            "active_seconds": 60,
            "size_bytes": 512,
            "active_branch": "b1",
            "branches": [
                {"branch_id": "main", "label": "primary session", "turns": 5, "created_at": 100, "active": true},
                {"branch_id": "b1", "label": "feature work", "turns": 2, "created_at": 150, "active": false}
            ]
        }));
        assert_eq!(item.branches[0].branch_id, "b1");
        assert!(item.branches[0].active);
        assert_eq!(item.branches[0].label, "feature work");
        assert_eq!(item.branches[1].branch_id, "main");
        assert!(!item.branches[1].active);
        assert_eq!(item.branches[1].label, "current");

        let fallback = SessionItem::from_json(&serde_json::json!({
            "id": 8,
            "title": "Empty branches",
            "created_at": 100
        }));
        assert_eq!(fallback.branches[0].branch_id, "main");
        assert_eq!(fallback.branches[0].label, "current");
        assert!(fallback.branches[0].active);
    }

    #[test]
    fn branch_view_alt_r_renames_branch_and_fast_scroll_badge_renders() {
        let mut sessions = dummy_sessions(2);
        sessions[0].branches.push(BranchItem {
            branch_id: "b1".into(),
            label: "before rewind".into(),
            turns: 3,
            created_at: 2000,
            active: false,
        });
        let mut picker = SessionPicker::new(sessions, Some("/workspace".into()));
        picker.fast_scroll = true;

        let main_frame = picker.compose(24, 140).join("\n");
        let plain_main = super::super::ansi::plain(&main_frame);
        assert!(plain_main.contains("[Fast scroll]"), "{plain_main}");
        assert!(plain_main.contains("Alt+R to rename"), "{plain_main}");
        assert!(
            plain_main.contains("branch main (current) (2 branches)"),
            "{plain_main}"
        );

        // Open Alt+S branch view and rename b1 with Alt+R
        picker.on_key(Key::Alt('s'), 24, 140);
        assert_eq!(picker.branch_view, Some(1));
        picker.on_key(Key::Down, 24, 140);
        assert_eq!(picker.branch_selected, 1);

        let branch_view_frame = super::super::ansi::plain(&picker.compose(24, 140).join("\n"));
        assert!(
            branch_view_frame.contains("active: main (current)"),
            "{branch_view_frame}"
        );
        assert!(
            branch_view_frame.contains("Alt+R rename branch"),
            "{branch_view_frame}"
        );

        picker.on_key(Key::Alt('r'), 24, 140);
        assert_eq!(picker.renaming.as_deref(), Some("before rewind"));
        picker.on_key(Key::Ctrl('u'), 24, 140);
        for ch in "new label".chars() {
            picker.on_key(Key::Char(ch), 24, 140);
        }
        picker.on_key(Key::Enter, 24, 140);
        assert!(picker.renaming.is_none());
        assert_eq!(
            picker.pending_branch_rename,
            Some((1, "b1".to_string(), "new label".to_string()))
        );
        assert_eq!(picker.sessions[0].branches[1].label, "new label");
        assert_eq!(picker.branch_view, Some(1));
        assert!(!picker.done);
    }

    #[test]
    fn the_workspace_choice_is_arrows_enter_and_escape() {
        let mut selected = 0usize;
        assert_eq!(workspace_key(&mut selected, &Key::Up), None);
        assert_eq!(selected, 0, "the first row is already the edge");
        assert_eq!(workspace_key(&mut selected, &Key::Down), None);
        assert_eq!(selected, 1);
        assert_eq!(workspace_key(&mut selected, &Key::Down), None);
        assert_eq!(selected, 1, "two rows, and the second is the edge");
        assert_eq!(
            workspace_key(&mut selected, &Key::Enter),
            Some(WorkspaceChoice::Quit)
        );

        let mut selected = 1usize;
        assert_eq!(workspace_key(&mut selected, &Key::Up), None);
        assert_eq!(
            workspace_key(&mut selected, &Key::Enter),
            Some(WorkspaceChoice::Switch)
        );
        assert_eq!(
            workspace_key(&mut selected, &Key::Esc),
            Some(WorkspaceChoice::Quit)
        );
        // The person's plain answer, without moving the caret.
        assert_eq!(
            workspace_key(&mut selected, &Key::Char('y')),
            Some(WorkspaceChoice::Switch)
        );
        assert_eq!(
            workspace_key(&mut selected, &Key::Char('n')),
            Some(WorkspaceChoice::Quit)
        );
    }

    #[test]
    fn the_workspace_choice_names_the_session_both_folders_and_the_keys() {
        let frame = workspace_prompt_frame(
            854,
            "/home/noire/Project/Atoryn/Studio",
            "/home/noire/Project/Atoryn",
            0,
            100,
        );
        let full = frame.join("\n");
        assert!(full.contains("Another workspace"));
        assert!(full.contains("session #854"));
        assert!(full.contains("Workspace"));
        assert!(full.contains("/home/noire/Project/Atoryn"));
        assert!(full.contains("Current"));
        assert!(full.contains("/home/noire/Project/Atoryn/Studio"));
        assert!(full.contains('❯'), "the keyboard's row keeps the app caret");
        assert!(
            full.contains('●'),
            "the answer that would be given is filled"
        );
        assert!(full.contains('○'), "the other answer is hollow");
        assert!(full.contains("↑↓ to choose · Enter to confirm · Esc to quit"));
        assert!(
            !full.contains('◆')
                && !full.contains('◇')
                && !full.contains('✗')
                && !full.contains('⚠')
        );

        let moved = workspace_prompt_frame(854, "/a", "/b", 1, 100).join("\n");
        assert!(
            moved.matches('❯').count() == 1 && moved.contains("Stay here and quit"),
            "one caret, and it names the quit row when moved: {moved}"
        );
    }

    #[test]
    fn a_mismatch_says_both_folders_and_the_command_that_resumes_it() {
        let said = workspace_mismatch(854, "/a/b/c", "/a/b");
        assert!(said.contains("/a/b"));
        assert!(said.contains("/a/b/c"));
        assert!(said.contains("rune -project \"/a/b\" -resume 854"));
        assert!(same_workspace("/a/b", "/a/b"));
        assert!(!same_workspace("/a/b", "/a/b/c"));
        // A path that is gone cannot be canonicalized, so it equals itself.
        assert!(same_workspace("/definitely/gone", "/definitely/gone"));
    }

    #[test]
    fn live_update_resume_skips_the_loading_session_frame() {
        assert_eq!(
            resume_loading_label(42, false).as_deref(),
            Some("Loading session #42…")
        );
        assert_eq!(
            resume_loading_label(42, true),
            None,
            "an update handover must go straight to the Finishing update label"
        );
        assert_eq!(
            handover_workspace("/work/project", true).as_deref(),
            Some("/work/project"),
            "the handover keeps the handed workspace and skips blocking SessionList"
        );
        assert_eq!(handover_workspace("/work/project", false), None);
    }
}
