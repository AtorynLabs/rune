//! Interactive terminal model picker (`rune -model` on a TTY).
//!
//! Matches the visual language of `picker.rs` (`rune -session`): live search
//! box, active model pinned at the top, `:free` rendered as a clean badge,
//! and optional `Tab` cycling across configured providers.

use std::io::Write;
use std::time::Duration;

use crate::ui::ansi::{
    at, pad, truncate, ACCENT, BOLD, CLEAR_LINE, CLEAR_SCREEN, FAINT, MUTED, OK, RESET, RULE, TEXT,
};
use crate::ui::input::Key;
use crate::ui::term;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPicker {
    pub provider: String,
    pub models: Vec<String>,
    pub active_model: Option<String>,
    pub query: String,
    pub selected: usize,
    pub scroll_top: usize,
    pub done: bool,
    pub chosen: Option<String>,
    prev_frame: Vec<String>,
}

impl ModelPicker {
    pub fn new(provider: String, mut models: Vec<String>, active_model: Option<String>) -> Self {
        // Pin the active model at the top when present so the user sees what is
        // currently selected before scrolling.
        if let Some(ref act) = active_model {
            if let Some(pos) = models.iter().position(|m| m == act) {
                let item = models.remove(pos);
                models.insert(0, item);
            }
        }
        Self {
            provider,
            models,
            active_model,
            query: String::new(),
            selected: 0,
            scroll_top: 0,
            done: false,
            chosen: None,
            prev_frame: Vec::new(),
        }
    }

    pub fn filtered_indices(&self) -> Vec<usize> {
        let q = self.query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return (0..self.models.len()).collect();
        }
        self.models
            .iter()
            .enumerate()
            .filter_map(|(i, id)| id.to_ascii_lowercase().contains(&q).then_some(i))
            .collect()
    }

    fn visible_capacity(rows: u16) -> usize {
        rows.saturating_sub(9).max(1) as usize
    }

    fn adjust_scroll(&mut self, cap: usize, total: usize) {
        if total <= cap {
            self.scroll_top = 0;
            return;
        }
        if self.selected < self.scroll_top {
            self.scroll_top = self.selected;
        } else if self.selected >= self.scroll_top + cap {
            self.scroll_top = self.selected + 1 - cap;
        }
        self.scroll_top = self.scroll_top.min(total.saturating_sub(cap));
    }

    pub fn on_key(&mut self, key: Key, rows: u16) {
        let cap = Self::visible_capacity(rows);
        let filtered = self.filtered_indices();
        let total = filtered.len();
        match key {
            Key::Up => {
                if self.selected > 0 {
                    self.selected -= 1;
                    self.adjust_scroll(cap, total);
                }
            }
            Key::Down => {
                if self.selected + 1 < total {
                    self.selected += 1;
                    self.adjust_scroll(cap, total);
                }
            }
            Key::PageUp => {
                let step = cap.saturating_sub(1).max(1);
                self.selected = self.selected.saturating_sub(step);
                self.adjust_scroll(cap, total);
            }
            Key::PageDown => {
                let step = cap.saturating_sub(1).max(1);
                if total > 0 {
                    self.selected = (self.selected + step).min(total - 1);
                    self.adjust_scroll(cap, total);
                }
            }
            Key::Home => {
                self.selected = 0;
                self.adjust_scroll(cap, total);
            }
            Key::End => {
                if total > 0 {
                    self.selected = total - 1;
                    self.adjust_scroll(cap, total);
                }
            }
            Key::Enter => {
                if let Some(&idx) = filtered.get(self.selected) {
                    self.chosen = Some(self.models[idx].clone());
                }
                self.done = true;
            }
            Key::Esc | Key::Ctrl('c') => {
                self.chosen = None;
                self.done = true;
            }
            Key::Backspace => {
                self.query.pop();
                self.selected = 0;
                self.scroll_top = 0;
            }
            Key::Ctrl('u') => {
                self.query.clear();
                self.selected = 0;
                self.scroll_top = 0;
            }
            Key::Char(c) if !c.is_control() => {
                self.query.push(c);
                self.selected = 0;
                self.scroll_top = 0;
            }
            _ => {}
        }
    }

    pub fn compose(&mut self, rows: u16, cols: u16) -> (Vec<String>, Option<(u16, u16)>) {
        let cols = cols.max(40) as usize;
        let filtered = self.filtered_indices();
        let total = filtered.len();
        if total == 0 {
            self.selected = 0;
        } else if self.selected >= total {
            self.selected = total - 1;
        }
        let current = if total == 0 { 0 } else { self.selected + 1 };
        let cap = Self::visible_capacity(rows);
        self.adjust_scroll(cap, total);

        let mut lines = Vec::new();
        let indent = "  ";
        let title_plain = format!("Models ({current} of {total}) · {}", self.provider);
        let rule_len = cols
            .saturating_sub(super::ansi::width(&title_plain) + 4)
            .max(4);
        lines.push(format!(
            "{indent}{ACCENT}{BOLD}Models{RESET} {MUTED}({current} of {total}) · {}{RESET} {RULE}{}{RESET}",
            self.provider,
            "─".repeat(rule_len)
        ));
        lines.push(String::new());

        let box_w = cols.saturating_sub(4).max(12);
        let inner_w = box_w.saturating_sub(4);
        lines.push(format!(
            "{indent}{RULE}╭{}╮{RESET}",
            "─".repeat(box_w.saturating_sub(2))
        ));
        let query_text = if self.query.is_empty() {
            format!("{FAINT}{}{RESET}", truncate("⌕ Search models...", inner_w))
        } else {
            format!(
                "{TEXT}⌕ {}{RESET}",
                truncate(&self.query, inner_w.saturating_sub(2))
            )
        };
        let caret_col = (indent.len() + 4 + super::ansi::width(&self.query))
            .min(indent.len() + 2 + inner_w)
            .max(1) as u16;
        let caret = Some((lines.len() as u16 + 1, caret_col + 1));
        lines.push(format!(
            "{indent}{RULE}│ {RESET}{}{RULE} │{RESET}",
            pad(&query_text, inner_w)
        ));
        lines.push(format!(
            "{indent}{RULE}╰{}╯{RESET}",
            "─".repeat(box_w.saturating_sub(2))
        ));
        lines.push(String::new());

        if filtered.is_empty() {
            lines.push(format!(
                "{indent}{MUTED}No models match {:?}.{RESET}",
                self.query
            ));
        } else {
            let end_idx = (self.scroll_top + cap).min(total);
            for (pos, &m_idx) in filtered
                .iter()
                .enumerate()
                .take(end_idx)
                .skip(self.scroll_top)
            {
                let id = &self.models[m_idx];
                let is_sel = pos == self.selected;
                let is_active = self.active_model.as_deref() == Some(id.as_str());
                let (display_id, is_free) = match id.strip_suffix(":free") {
                    Some(base) => (base, true),
                    None => (id.as_str(), false),
                };
                let prefix = if is_active {
                    format!("{ACCENT}●{RESET} ")
                } else if is_sel {
                    format!("{ACCENT}{BOLD}❯{RESET} ")
                } else {
                    "  ".to_string()
                };
                let mut tags = Vec::new();
                if is_active {
                    tags.push(format!("{ACCENT}active{RESET}"));
                }
                if is_free {
                    tags.push(format!("{OK}free{RESET}"));
                }
                let tag_str = if tags.is_empty() {
                    String::new()
                } else {
                    format!("  {}", tags.join(" "))
                };
                let tag_w = super::ansi::width(&tag_str);
                let name_budget = cols.saturating_sub(6 + tag_w).max(12);
                let name = truncate(display_id, name_budget);
                let styled_name = if is_sel || is_active {
                    format!("{BOLD}{TEXT}{name}{RESET}")
                } else {
                    format!("{TEXT}{name}{RESET}")
                };
                let gap = name_budget.saturating_sub(super::ansi::width(&name));
                lines.push(format!(
                    "{indent}{prefix}{styled_name}{}{tag_str}",
                    " ".repeat(gap)
                ));
            }
        }

        while lines.len() < rows.saturating_sub(2) as usize {
            lines.push(String::new());
        }
        lines.push(format!(
            "{indent}{MUTED}↑/↓{RESET} {FAINT}move{RESET} · {MUTED}Enter{RESET} {FAINT}set{RESET} · {MUTED}Type{RESET} {FAINT}filter{RESET} · {MUTED}Ctrl+U{RESET} {FAINT}clear{RESET} · {MUTED}Esc{RESET} {FAINT}cancel{RESET}"
        ));
        (lines, caret)
    }

    fn paint(&mut self, rows: u16, cols: u16, force: bool) {
        let (frame, caret) = self.compose(rows, cols);
        let mut out = String::new();
        if force || self.prev_frame.len() != frame.len() {
            out.push_str(CLEAR_SCREEN);
            self.prev_frame = vec![String::new(); frame.len()];
        }
        for (i, line) in frame.iter().enumerate() {
            if self.prev_frame.get(i) != Some(line) {
                out.push_str(&at(i as u16 + 1, 1));
                out.push_str(CLEAR_LINE);
                out.push_str(line);
            }
        }
        out.push_str(RESET);
        if let Some((r, c)) = caret {
            out.push_str(&at(r, c));
            out.push_str("\x1b[6 q\x1b[?25h");
        }
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
        self.prev_frame = frame;
    }
}

/// Run the interactive model picker on the terminal. Returns `Some(model_id)`
/// when the user pressed Enter on a model, or `None` when cancelled.
pub fn pick(
    provider: &str,
    models: Vec<String>,
    active_model: Option<String>,
) -> Result<Option<String>, String> {
    if models.is_empty() {
        return Ok(None);
    }
    super::theme::init();
    term::guard_panics();
    let term = term::enter_or_report(true)?;
    let (tx, rx) = std::sync::mpsc::channel();
    super::input::spawn(tx);

    let mut picker = ModelPicker::new(provider.to_string(), models, active_model);
    let (mut rows, mut cols) = term.size();
    picker.paint(rows, cols, true);

    while !picker.done {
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
        if let Some(key) = key_opt {
            picker.on_key(key, rows);
            if picker.done {
                break;
            }
            picker.paint(rows, cols, false);
        } else if resized {
            picker.paint(rows, cols, true);
        }
    }
    super::input::release(&rx);
    drop(term);
    Ok(picker.chosen)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_model_is_pinned_first_and_filter_narrows_selection() {
        let mut p = ModelPicker::new(
            "TokenHarbor".into(),
            vec![
                "alpha".into(),
                "deepseek-v4.1-flash:free".into(),
                "muse-ember-1.1:free".into(),
            ],
            Some("muse-ember-1.1:free".into()),
        );
        assert_eq!(p.models[0], "muse-ember-1.1:free");
        let (frame, _) = p.compose(24, 90);
        let plain: String = frame
            .iter()
            .map(|l| super::super::ansi::plain(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            plain.contains("muse-ember-1.1") && plain.contains("active") && plain.contains("free")
        );

        for c in "flash".chars() {
            p.on_key(Key::Char(c), 24);
        }
        assert_eq!(p.filtered_indices().len(), 1);
        p.on_key(Key::Enter, 24);
        assert_eq!(p.chosen.as_deref(), Some("deepseek-v4.1-flash:free"));
    }
}
