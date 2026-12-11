//! `/rewind`: step back to an earlier user turn, archiving later turns in a
//! safe branch and restoring Rune-written files via Checkpoints.
//!
//! Uses the same double-Enter within [`CONFIRM`] (3s) safety gate as `/undo`:
//! the first Enter arms a confirmation line right under the composer; the
//! second Enter applies the rewind, stops any active turn, archives turns > N
//! into a safe branch, deletes them from active history, and restores file
//! writes. `<system_notification>` / `<system_notice>` rows never appear as user
//! turns here.

use std::time::{Duration, Instant};

use runeengine::Command;
use serde::{Deserialize, Serialize};

use super::ansi::{ACCENT, FAINT, MUTED, OK, RESET, TEXT, WARN};
use super::draw::Hit;
use super::input::Key;
use super::panel_view::Document;
use super::panels::paragraph;
use super::{App, Awaiting, Panel};
use crate::driver::Driver;

pub const CONFIRM: Duration = Duration::from_secs(3);
const PAGE: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnEntry {
    pub turn: i64,
    pub prompt: String,
    pub created_at: i64,
    #[serde(default)]
    pub files_written_after: Vec<String>,
    #[serde(default)]
    pub terminal_calls_after: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arm {
    pub turn: i64,
    pub at: Instant,
    pub left: u64,
}

pub fn open(app: &mut App, d: &mut Driver) {
    let Some(session) = app.session else {
        app.note("An unsent draft has no turns to rewind yet.");
        return;
    };
    app.show_panel(Panel::Rewind);
    app.begin_panel_loading("Loading rewind history…");
    app.panel_row = 0;
    app.rewind_armed = None;
    app.rewind_turns.clear();
    app.panel_view.reset();
    app.request(d, Awaiting::RewindPreview, |id| {
        Command::SessionRewindPreview { id, session }
    });
}

pub fn tick(app: &mut App, now: Instant) -> bool {
    let Some(arm) = app.rewind_armed.as_mut() else {
        return false;
    };
    let elapsed = now.saturating_duration_since(arm.at);
    if elapsed >= CONFIRM {
        app.rewind_armed = None;
        app.transcript_dirty = true;
        return true;
    }
    let left = CONFIRM.saturating_sub(elapsed).as_secs().max(1);
    if left != arm.left {
        arm.left = left;
        app.transcript_dirty = true;
        return true;
    }
    false
}

pub fn document(app: &App, width: usize) -> Document {
    let mut doc = Document::reader();
    doc.centre = true;
    let mut title = super::draw::Sink::default();
    title.push(String::new());
    super::panels::heading_into(&mut title, "", "REWIND", width);
    doc.append_sink("title", title);
    doc.append(
        "hint",
        paragraph(
            "↑↓/wheel choose · Enter twice within 3s to rewind · Esc close",
            FAINT,
            0,
            width,
        ),
    );
    doc.append(
        "warning",
        paragraph(
            "Rewinding archives turns > N into a safe branch, deletes them from active chat history, and restores file writes. Shell commands run via terminal_use are not automatically undone.",
            WARN,
            0,
            width,
        ),
    );

    if app.rewind_turns.is_empty() {
        doc.append(
            "empty",
            vec![
                String::new(),
                format!("  {MUTED}No user turns recorded in this session yet.{RESET}"),
            ],
        );
        return doc;
    }

    let selected = app.panel_row.min(app.rewind_turns.len() - 1);
    let max_turn = app.rewind_turns.last().map(|t| t.turn).unwrap_or(0);

    let mut sep = super::draw::Sink::default();
    sep.push(String::new());
    doc.append_sink("sep", sep);

    for (i, entry) in app.rewind_turns.iter().enumerate() {
        let is_sel = i == selected;
        let mark = if is_sel {
            format!("{ACCENT}›{RESET}")
        } else {
            " ".to_string()
        };
        let dt = super::term::epoch_ymd_hm(entry.created_at);
        let fw = entry.files_written_after.len();
        let tc = entry.terminal_calls_after.len();
        let tag = if entry.turn == max_turn {
            format!(" {OK}latest{RESET}")
        } else {
            String::new()
        };
        let later_note = if entry.turn == max_turn {
            "no later turns".to_string()
        } else {
            let mut parts = vec![format!("{} file write(s) after", fw)];
            if tc > 0 {
                parts.push(format!("{tc} terminal_use after"));
            }
            parts.join(" · ")
        };
        let prompt_clean = super::ansi::plain(&entry.prompt).replace('\n', " ↵ ");
        let prompt_trim = super::ansi::truncate(&prompt_clean, width.saturating_sub(10).max(16));
        let mut turn_sink = super::draw::Sink::default();
        turn_sink.content(
            &format!("  {mark} "),
            &format!(
                "{TEXT}Turn {}{RESET}  {MUTED}{dt} · {later_note}{RESET}{tag}",
                entry.turn
            ),
            "",
            Hit::Rewind(i),
        );
        let prompt_ink = if is_sel { TEXT } else { MUTED };
        turn_sink.content(
            "      ",
            &format!("{prompt_ink}{prompt_trim}{RESET}"),
            "",
            Hit::Rewind(i),
        );
        turn_sink.chrome(String::new(), Hit::None);
        let range = doc.append_sink(format!("turn:{}", entry.turn), turn_sink);
        if is_sel {
            doc.focus = Some(range.start..range.start + 2);
        }
    }

    if let Some(sel) = app.rewind_turns.get(selected) {
        if sel.turn < max_turn {
            let mut impact = super::draw::Sink::default();
            super::panels::heading_into(
                &mut impact,
                "  ",
                &format!("IMPACT OF REWINDING TO TURN {}", sel.turn),
                width.saturating_sub(4),
            );
            impact.push(format!(
                "  {MUTED}• Turns > {} will be archived in a safe branch and removed from active history.{RESET}",
                sel.turn
            ));
            if sel.files_written_after.is_empty() {
                impact.push(format!(
                    "  {MUTED}• No Rune file writes to restore after Turn {}.{RESET}",
                    sel.turn
                ));
            } else {
                impact.push(format!(
                    "  {OK}• Files restored via Checkpoints ({}): {}{RESET}",
                    sel.files_written_after.len(),
                    super::ansi::truncate(
                        &sel.files_written_after.join(", "),
                        width.saturating_sub(40).max(16)
                    )
                ));
            }
            if !sel.terminal_calls_after.is_empty() {
                impact.push(format!(
                    "  {WARN}• Warning: {} terminal_use call(s) ran after Turn {} and will NOT be rolled back: {}{RESET}",
                    sel.terminal_calls_after.len(),
                    sel.turn,
                    super::ansi::truncate(
                        &sel.terminal_calls_after.join("; "),
                        width.saturating_sub(50).max(16)
                    )
                ));
            }
            doc.append_sink("impact", impact);
        }
    }

    doc
}

pub fn click(app: &mut App, index: usize, d: &mut Driver) {
    if app.panel != Panel::Rewind || app.rewind_turns.is_empty() {
        return;
    }
    let idx = index.min(app.rewind_turns.len().saturating_sub(1));
    if app.panel_row == idx {
        key(app, &Key::Enter, d);
    } else {
        app.panel_row = idx;
        app.rewind_armed = None;
        app.panel_view.reveal();
    }
}

pub fn key(app: &mut App, key: &Key, d: &mut Driver) -> bool {
    if app.panel != Panel::Rewind {
        return false;
    }
    let rows = app.rewind_turns.len();
    let at = app.panel_row.min(rows.saturating_sub(1));
    match key {
        Key::Up => {
            app.panel_row = at.saturating_sub(1);
            app.rewind_armed = None;
            app.panel_view.reveal();
            true
        }
        Key::Down => {
            app.panel_row = (at + 1).min(rows.saturating_sub(1));
            app.rewind_armed = None;
            app.panel_view.reveal();
            true
        }
        Key::PageUp => {
            app.panel_row = at.saturating_sub(PAGE);
            app.rewind_armed = None;
            app.panel_view.reveal();
            true
        }
        Key::PageDown => {
            app.panel_row = (at + PAGE).min(rows.saturating_sub(1));
            app.rewind_armed = None;
            app.panel_view.reveal();
            true
        }
        Key::Home => {
            app.panel_row = 0;
            app.rewind_armed = None;
            app.panel_view.reveal();
            true
        }
        Key::End => {
            app.panel_row = rows.saturating_sub(1);
            app.rewind_armed = None;
            app.panel_view.reveal();
            true
        }
        Key::Enter => {
            let Some(entry) = app.rewind_turns.get(at) else {
                return true;
            };
            let turn = entry.turn;
            let max_turn = app.rewind_turns.last().map(|t| t.turn).unwrap_or(0);
            if turn >= max_turn {
                app.note(format!("Turn {turn} is already the latest turn."));
                return true;
            }
            let now = Instant::now();
            let confirmed = app.rewind_armed.as_ref().is_some_and(|arm| {
                arm.turn == turn && now.saturating_duration_since(arm.at) < CONFIRM
            });
            if confirmed {
                app.rewind_armed = None;
                let Some(session) = app.session else {
                    return true;
                };
                let active_branch = app.active_branch.clone();
                app.note(format!("Rewinding to Turn {turn}…"));
                app.request(d, Awaiting::Rewound { turn }, |id| Command::SessionRewind {
                    id,
                    session,
                    turn,
                    branch: Some(active_branch),
                });
            } else {
                app.rewind_armed = Some(Arm {
                    turn,
                    at: now,
                    left: CONFIRM.as_secs(),
                });
                app.note(format!(
                    "Rewind to Turn {turn}? Press Enter again within 3s to confirm (turns > {turn} archived to safe branch)."
                ));
            }
            true
        }
        _ => false,
    }
}
