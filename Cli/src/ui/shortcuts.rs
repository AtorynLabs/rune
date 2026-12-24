//! Canonical registry, terminal-safe validation, and `rune.toml` persistence
//! for all customizable keyboard shortcuts in Rune.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use super::editing::Action as EditAction;
use super::input::{Direction, Key};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Global(&'static str),
    Editing(EditAction),
    Models(&'static str),
}

#[derive(Debug, Clone, Copy)]
pub struct ShortcutDef {
    pub id: &'static str,
    pub title: &'static str,
    pub default_chord: &'static str,
    pub description: &'static str,
    pub kind: Kind,
}

pub const ALL: &[ShortcutDef] = &[
    // Global / application shortcuts
    ShortcutDef {
        id: "toggle_sidebar",
        title: "Toggle side panel",
        default_chord: "Ctrl+O",
        description: "Show or hide conversation side panel",
        kind: Kind::Global("toggle_sidebar"),
    },
    ShortcutDef {
        id: "open_settings",
        title: "Open settings",
        default_chord: "Ctrl+G",
        description: "Open or close the settings screen",
        kind: Kind::Global("open_settings"),
    },
    ShortcutDef {
        id: "toggle_tasks",
        title: "Toggle plan panel",
        default_chord: "Ctrl+T",
        description: "Show or hide the agent task plan",
        kind: Kind::Global("toggle_tasks"),
    },
    ShortcutDef {
        id: "toggle_drafts",
        title: "Open draft viewer",
        default_chord: "Ctrl+D",
        description: "View full unsent draft and attachments",
        kind: Kind::Global("toggle_drafts"),
    },
    ShortcutDef {
        id: "toggle_steps",
        title: "Expand all steps",
        default_chord: "Ctrl+R",
        description: "Open every folded step and thought",
        kind: Kind::Global("toggle_steps"),
    },
    ShortcutDef {
        id: "redraw_screen",
        title: "Redraw screen",
        default_chord: "Ctrl+L",
        description: "Force a full terminal screen repaint",
        kind: Kind::Global("redraw_screen"),
    },
    ShortcutDef {
        id: "cycle_thinking",
        title: "Cycle thinking",
        default_chord: "Alt+T",
        description: "Cycle off and model effort levels",
        kind: Kind::Global("cycle_thinking"),
    },
    ShortcutDef {
        id: "cycle_mode",
        title: "Cycle mode",
        default_chord: "Tab",
        description: "Switch permission mode Ask, Auto, Full",
        kind: Kind::Global("cycle_mode"),
    },
    ShortcutDef {
        id: "jump_latest",
        title: "Jump to latest",
        default_chord: "Ctrl+Down",
        description: "Scroll to the newest conversation row",
        kind: Kind::Global("jump_latest"),
    },
    ShortcutDef {
        id: "toggle_fast_scroll",
        title: "Fast scroll",
        default_chord: "Ctrl+F",
        description: "Toggle faster mouse wheel scrolling",
        kind: Kind::Global("toggle_fast_scroll"),
    },
    ShortcutDef {
        id: "cycle_screen_mode",
        title: "Cycle screen mode",
        default_chord: "Shift+Tab",
        description: "Cycle a panel's scroll mode: auto, screen, entry",
        kind: Kind::Global("cycle_screen_mode"),
    },
    // Settings -> Models shortcuts (scoped to Models page)
    ShortcutDef {
        id: "refresh_model_catalog",
        title: "Refresh catalog",
        default_chord: "Alt+R",
        description: "Refresh the selected provider model catalog",
        kind: Kind::Models("refresh_model_catalog"),
    },
    ShortcutDef {
        id: "enter_model_id",
        title: "Enter model ID",
        default_chord: "Alt+I",
        description: "Open the custom model ID input",
        kind: Kind::Models("enter_model_id"),
    },
    // Text editing shortcuts
    ShortcutDef {
        id: "edit_line_start",
        title: "Line start",
        default_chord: "Ctrl+A",
        description: "Move caret to current line start",
        kind: Kind::Editing(EditAction::LineStart),
    },
    ShortcutDef {
        id: "edit_line_end",
        title: "Line end",
        default_chord: "Ctrl+E",
        description: "Move caret to current line end",
        kind: Kind::Editing(EditAction::LineEnd),
    },
    ShortcutDef {
        id: "edit_word_left",
        title: "Word left",
        default_chord: "Ctrl+Left",
        description: "Move caret to the previous word",
        kind: Kind::Editing(EditAction::WordLeft),
    },
    ShortcutDef {
        id: "edit_word_right",
        title: "Word right",
        default_chord: "Ctrl+Right",
        description: "Move caret to the next word end",
        kind: Kind::Editing(EditAction::WordRight),
    },
    ShortcutDef {
        id: "edit_kill_start",
        title: "Kill line start",
        default_chord: "Ctrl+U",
        description: "Delete from caret to line start",
        kind: Kind::Editing(EditAction::KillStart),
    },
    ShortcutDef {
        id: "edit_kill_end",
        title: "Kill line end",
        default_chord: "Ctrl+K",
        description: "Delete forward to line end or join",
        kind: Kind::Editing(EditAction::KillEnd),
    },
    ShortcutDef {
        id: "edit_kill_word_left",
        title: "Kill word left",
        default_chord: "Ctrl+W",
        description: "Delete word left of the caret",
        kind: Kind::Editing(EditAction::KillWordLeft),
    },
    ShortcutDef {
        id: "edit_kill_word_right",
        title: "Kill word right",
        default_chord: "Alt+D",
        description: "Delete word right of the caret",
        kind: Kind::Editing(EditAction::KillWordRight),
    },
    ShortcutDef {
        id: "edit_yank",
        title: "Yank text",
        default_chord: "Ctrl+Y",
        description: "Insert most recent killed text",
        kind: Kind::Editing(EditAction::Yank),
    },
    ShortcutDef {
        id: "edit_yank_prev",
        title: "Cycle yank",
        default_chord: "Alt+Y",
        description: "Cycle to preceding killed text",
        kind: Kind::Editing(EditAction::YankPrevious),
    },
    ShortcutDef {
        id: "edit_undo",
        title: "Undo edit",
        default_chord: "Ctrl+_",
        description: "Undo a text edit in the field",
        kind: Kind::Editing(EditAction::Undo),
    },
    ShortcutDef {
        id: "edit_redo",
        title: "Redo edit",
        default_chord: "Alt+R",
        description: "Redo an undone text edit",
        kind: Kind::Editing(EditAction::Redo),
    },
    ShortcutDef {
        id: "edit_transpose",
        title: "Transpose chars",
        default_chord: "Alt+X",
        description: "Swap adjacent visible characters",
        kind: Kind::Editing(EditAction::Transpose),
    },
    ShortcutDef {
        id: "edit_transpose_words",
        title: "Transpose words",
        default_chord: "Alt+W",
        description: "Swap adjacent words",
        kind: Kind::Editing(EditAction::TransposeWords),
    },
    ShortcutDef {
        id: "edit_upper",
        title: "Uppercase word",
        default_chord: "Alt+U",
        description: "Uppercase next word or selection",
        kind: Kind::Editing(EditAction::Upper),
    },
    ShortcutDef {
        id: "edit_lower",
        title: "Lowercase word",
        default_chord: "Alt+L",
        description: "Lowercase next word or selection",
        kind: Kind::Editing(EditAction::Lower),
    },
    ShortcutDef {
        id: "edit_capitalize",
        title: "Capitalize word",
        default_chord: "Alt+V",
        description: "Capitalize next word or selection",
        kind: Kind::Editing(EditAction::Capitalize),
    },
];

pub fn find(id: &str) -> Option<&'static ShortcutDef> {
    ALL.iter().find(|d| d.id == id)
}

pub fn parse_chord(chord: &str) -> Option<Key> {
    let trimmed = chord.trim();
    if trimmed.eq_ignore_ascii_case("tab") {
        return Some(Key::Tab);
    }
    if trimmed.eq_ignore_ascii_case("shift+tab") {
        return Some(Key::ShiftTab);
    }
    if trimmed.eq_ignore_ascii_case("ctrl+down") || trimmed.eq_ignore_ascii_case("ctrl+↓") {
        return Some(Key::CtrlDown);
    }
    if trimmed.eq_ignore_ascii_case("alt+left") || trimmed.eq_ignore_ascii_case("alt+←") {
        return Some(Key::AltLeft);
    }
    if trimmed.eq_ignore_ascii_case("alt+right") || trimmed.eq_ignore_ascii_case("alt+→") {
        return Some(Key::AltRight);
    }

    let parts: Vec<&str> = trimmed.split('+').map(str::trim).collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let last = *parts.last()?;
    let mods = &parts[..parts.len() - 1];
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    for m in mods {
        if m.eq_ignore_ascii_case("ctrl") || m.eq_ignore_ascii_case("control") {
            ctrl = true;
        } else if m.eq_ignore_ascii_case("alt") || m.eq_ignore_ascii_case("meta") {
            alt = true;
        } else if m.eq_ignore_ascii_case("shift") {
            shift = true;
        } else {
            return None;
        }
    }

    if !ctrl && !alt && !shift {
        return None;
    }

    let dir = match last.to_ascii_lowercase().as_str() {
        "left" | "←" => Some(Direction::Left),
        "right" | "→" => Some(Direction::Right),
        "up" | "↑" => Some(Direction::Up),
        "down" | "↓" => Some(Direction::Down),
        "home" => Some(Direction::Home),
        "end" => Some(Direction::End),
        _ => None,
    };
    if let Some(direction) = dir {
        if alt {
            return match direction {
                Direction::Left if !ctrl && !shift => Some(Key::AltLeft),
                Direction::Right if !ctrl && !shift => Some(Key::AltRight),
                _ => None,
            };
        }
        if direction == Direction::Down && ctrl && !shift {
            return Some(Key::CtrlDown);
        }
        return Some(Key::Motion {
            direction,
            ctrl,
            shift,
        });
    }

    if shift || (ctrl && alt) {
        return None;
    }
    let mut chars = last.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    if ctrl {
        if ch == '_' {
            return Some(Key::Ctrl('_'));
        }
        if ch.is_ascii_alphabetic() {
            return Some(Key::Ctrl(ch.to_ascii_lowercase()));
        }
        return None;
    }
    if alt && ch.is_ascii_alphabetic() {
        return Some(Key::Alt(ch.to_ascii_lowercase()));
    }
    None
}

pub fn format_key(key: &Key) -> Option<String> {
    match key {
        Key::Ctrl('_') => Some("Ctrl+_".into()),
        Key::Ctrl(c) if c.is_ascii_alphabetic() => Some(format!("Ctrl+{}", c.to_ascii_uppercase())),
        Key::Alt(c) if c.is_ascii_alphabetic() => Some(format!("Alt+{}", c.to_ascii_uppercase())),
        Key::Tab => Some("Tab".into()),
        Key::ShiftTab => Some("Shift+Tab".into()),
        Key::CtrlDown => Some("Ctrl+Down".into()),
        Key::AltLeft => Some("Alt+Left".into()),
        Key::AltRight => Some("Alt+Right".into()),
        Key::Motion {
            direction,
            ctrl,
            shift,
        } if *ctrl || *shift => {
            let mut parts = Vec::new();
            if *ctrl {
                parts.push("Ctrl");
            }
            if *shift {
                parts.push("Shift");
            }
            parts.push(match direction {
                Direction::Left => "Left",
                Direction::Right => "Right",
                Direction::Up => "Up",
                Direction::Down => "Down",
                Direction::Home => "Home",
                Direction::End => "End",
            });
            Some(parts.join("+"))
        }
        _ => None,
    }
}

pub fn overrides_map(
    config: &runeengine::settings::configuration::Configuration,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(obj) = config.get("shortcuts").as_object() {
        for (id, val) in obj {
            if let Some(chord) = val.as_str() {
                if let Some(def) = find(id) {
                    if let Some(parsed) = parse_chord(chord) {
                        if let Some(canon) = format_key(&parsed) {
                            if !canon.eq_ignore_ascii_case(def.default_chord) {
                                out.insert(id.clone(), canon);
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

pub fn active_chord(
    id: &str,
    config: &runeengine::settings::configuration::Configuration,
) -> String {
    if let Some(custom) = config
        .get("shortcuts")
        .as_object()
        .and_then(|o| o.get(id))
        .and_then(Value::as_str)
        .and_then(parse_chord)
        .and_then(|k| format_key(&k))
    {
        return custom;
    }
    find(id)
        .map(|d| d.default_chord.to_string())
        .unwrap_or_default()
}

pub fn active_key(
    id: &str,
    config: &runeengine::settings::configuration::Configuration,
) -> Option<Key> {
    parse_chord(&active_chord(id, config))
}

pub fn is_custom(id: &str, config: &runeengine::settings::configuration::Configuration) -> bool {
    let Some(def) = find(id) else {
        return false;
    };
    !active_chord(id, config).eq_ignore_ascii_case(def.default_chord)
}

pub fn resolve_global(
    key: &Key,
    config: &runeengine::settings::configuration::Configuration,
) -> Option<&'static str> {
    for def in ALL {
        if let Kind::Global(action_id) = def.kind {
            if active_key(def.id, config).as_ref() == Some(key) {
                return Some(action_id);
            }
        }
    }
    None
}

pub fn resolve_editing(
    key: &Key,
    config: &runeengine::settings::configuration::Configuration,
) -> Option<EditAction> {
    for def in ALL {
        if let Kind::Editing(action) = def.kind {
            if active_key(def.id, config).as_ref() == Some(key) {
                return Some(action);
            }
        }
    }
    None
}

pub fn resolve_models(
    key: &Key,
    config: &runeengine::settings::configuration::Configuration,
) -> Option<&'static str> {
    for def in ALL {
        if let Kind::Models(action_id) = def.kind {
            if active_key(def.id, config).as_ref() == Some(key) {
                return Some(action_id);
            }
        }
    }
    None
}

fn scope_of(kind: Kind) -> u8 {
    match kind {
        Kind::Global(_) | Kind::Editing(_) => 0,
        Kind::Models(_) => 1,
    }
}

fn surface_conflict(id: &str, key: &Key, chord: &str) -> Option<String> {
    match key {
        Key::Alt(c) => match c.to_ascii_lowercase() {
            'f' => Some("Alt+F is used for Search in Settings.".into()),
            'r' if !matches!(id, "edit_redo" | "refresh_model_catalog") => {
                Some("Alt+R is used for Rename in SessionPicker.".into())
            }
            's' => Some(
                "Alt+S is used for Branches in SessionPicker and Diff toggle in Undo/Redo.".into(),
            ),
            'h' => Some("Alt+H is used to collapse or expand the Questions wizard.".into()),
            'n' => Some("Alt+N is used for Notice pagination in Settings.".into()),
            'c' => Some("Alt+C is used for Model configuration in Settings.".into()),
            _ => None,
        },
        Key::AltLeft | Key::AltRight => {
            Some(format!("{chord} is used to switch questions in Questions."))
        }
        Key::Ctrl(c) if c.eq_ignore_ascii_case(&'g') && id != "open_settings" => {
            Some("Ctrl+G is used to open or close Settings.".into())
        }
        // Shift+Tab belongs to focus, form and Settings tab navigation
        // everywhere — except as the Shells panel's mode cycle, which is where
        // the owner wants it and only acts while that panel is open.
        Key::ShiftTab if id == "cycle_screen_mode" => None,
        Key::ShiftTab => {
            Some("Shift+Tab is used for focus, form, and Settings tab navigation.".into())
        }
        _ => None,
    }
}

/// Validates a newly captured key for shortcut `id`, enforcing >= 2 key
/// combinations, blocking terminal-unsafe/reserved chords, and rejecting
/// conflicts with any hardcoded UI surface chord, Rune shortcut, or fixed editing chord.
pub fn validate_rebind(
    id: &str,
    key: &Key,
    config: &runeengine::settings::configuration::Configuration,
) -> Result<String, String> {
    let Some(chord) = format_key(key) else {
        return Err("Requires a 2-3 key combination (e.g. Ctrl+K, Alt+D, Alt+M).".into());
    };
    let canonical = parse_chord(&chord).unwrap_or_else(|| key.clone());
    // Enforce >= 2 keys when rebinding (bare Tab is only a legacy default and is also
    // reserved for focus/form/Settings tab navigation).
    if matches!(canonical, Key::Tab) {
        return Err(
            "Tab is a single key and is reserved for focus, form, and Settings tab navigation; use at least 2 keys (e.g. Ctrl+K, Alt+M)."
                .into(),
        );
    }
    if matches!(
        canonical,
        Key::Ctrl('c' | 's' | 'h' | 'i' | 'j' | 'm') | Key::Esc
    ) {
        return Err(format!(
            "{chord} is reserved by the terminal or quit control."
        ));
    }
    if let Some(reason) = surface_conflict(id, &canonical, &chord) {
        return Err(reason);
    }
    // Also guard fixed Shift-arrow selection bindings in editing::BINDINGS.
    if super::editing::BINDINGS.iter().any(|(_, k, act)| {
        k == &canonical
            && matches!(
                act,
                EditAction::Left
                    | EditAction::Right
                    | EditAction::Up
                    | EditAction::Down
                    | EditAction::LineStart
                    | EditAction::LineEnd
                    | EditAction::Start
                    | EditAction::End
                    | EditAction::SelectLeft
                    | EditAction::SelectRight
                    | EditAction::SelectWordLeft
                    | EditAction::SelectWordRight
                    | EditAction::SelectUp
                    | EditAction::SelectDown
                    | EditAction::Backspace
                    | EditAction::Delete
            )
            && !ALL
                .iter()
                .any(|d| d.id == id && matches!(d.kind, Kind::Editing(a) if a == *act))
    }) {
        // Check if it's a fixed non-rebindable navigation/selection binding:
        let is_rebindable_editing = ALL.iter().any(|d| {
            matches!(d.kind, Kind::Editing(_))
                && active_key(d.id, config).as_ref() == Some(&canonical)
        });
        if !is_rebindable_editing {
            return Err(format!(
                "{chord} is reserved for text selection or cursor motion."
            ));
        }
    }
    let target_scope = find(id).map(|d| scope_of(d.kind)).unwrap_or(0);
    for def in ALL {
        if def.id == id || scope_of(def.kind) != target_scope {
            continue;
        }
        if active_key(def.id, config).as_ref() == Some(&canonical) {
            return Err(format!(
                "Conflict: {chord} is already assigned to \"{}\".",
                def.title
            ));
        }
    }
    Ok(chord)
}

pub fn save_override(id: &str, new_chord: Option<&str>) -> Result<(), String> {
    let Some(def) = find(id) else {
        return Err(format!("Unknown shortcut `{id}`."));
    };
    let home = runeengine::store::Db::home_dir().map_err(|e| e.to_string())?;
    let val = match new_chord {
        Some(c) if !c.eq_ignore_ascii_case(def.default_chord) => Some(json!(c)),
        _ => None,
    };
    let key = format!("shortcuts.{id}");
    runeengine::settings::configuration::Configuration::edit(&home, Some(&key), val, false, None)
        .map_err(|e| e.to_string())?;
    let _ = super::runtime_configuration().reload_if_changed();
    Ok(())
}

pub fn reset_all() -> Result<(), String> {
    let home = runeengine::store::Db::home_dir().map_err(|e| e.to_string())?;
    runeengine::settings::configuration::Configuration::edit(
        &home,
        Some("shortcuts"),
        Some(Value::Null),
        false,
        None,
    )
    .map_err(|e| e.to_string())?;
    let _ = super::runtime_configuration().reload_if_changed();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_default_shortcuts_parse_and_have_unique_chords() {
        let cfg = runeengine::settings::configuration::Configuration::default();
        let mut seen = std::collections::HashSet::new();
        for def in ALL {
            let parsed = parse_chord(def.default_chord).unwrap_or_else(|| {
                panic!(
                    "invalid default chord for {}: {}",
                    def.id, def.default_chord
                )
            });
            assert!(
                seen.insert((scope_of(def.kind), format!("{parsed:?}"))),
                "duplicate default chord for {}",
                def.id
            );
            assert_eq!(active_chord(def.id, &cfg), def.default_chord);
        }
    }

    #[test]
    fn rebind_rejects_single_keys_reserved_and_conflicts() {
        let cfg = runeengine::settings::configuration::Configuration::default();
        assert!(validate_rebind("toggle_drafts", &Key::Char('d'), &cfg).is_err());
        assert!(validate_rebind("toggle_drafts", &Key::Tab, &cfg).is_err());
        assert!(validate_rebind("toggle_drafts", &Key::Ctrl('c'), &cfg).is_err());
        assert!(validate_rebind("toggle_drafts", &Key::Ctrl('s'), &cfg).is_err());
        assert!(validate_rebind("toggle_drafts", &Key::Ctrl('t'), &cfg).is_err());
        assert_eq!(
            validate_rebind("toggle_drafts", &Key::Alt('b'), &cfg).unwrap(),
            "Alt+B"
        );
    }

    #[test]
    fn rebind_rejects_all_hardcoded_ui_surface_conflicts() {
        let cfg = runeengine::settings::configuration::Configuration::default();

        for (key, expected_terms) in [
            (Key::Alt('f'), &["Search", "Settings"][..]),
            (Key::Alt('F'), &["Search", "Settings"][..]),
            (Key::Alt('r'), &["Rename", "SessionPicker"][..]),
            (Key::Alt('s'), &["SessionPicker", "Undo/Redo"][..]),
            (Key::Alt('h'), &["Questions"][..]),
            (Key::Alt('n'), &["Notice", "Settings"][..]),
            (Key::Alt('c'), &["Model", "Settings"][..]),
            (Key::AltLeft, &["Questions"][..]),
            (Key::AltRight, &["Questions"][..]),
            (Key::Ctrl('g'), &["Settings"][..]),
            (Key::Tab, &["Settings", "tab"][..]),
            (Key::ShiftTab, &["focus", "Settings", "tab"][..]),
        ] {
            for target in ["toggle_drafts", "edit_yank"] {
                let err = validate_rebind(target, &key, &cfg).unwrap_err();
                for term in expected_terms {
                    assert!(
                        err.contains(term),
                        "expected {term:?} in error for {target} -> {key:?}, got: {err}"
                    );
                }
            }
        }

        // Shift+Tab and Tab are also rejected when rebinding cycle_mode itself.
        assert!(validate_rebind("cycle_mode", &Key::Tab, &cfg).is_err());
        assert!(validate_rebind("cycle_mode", &Key::ShiftTab, &cfg).is_err());

        // Built-in owning bindings keep their own chords.
        assert_eq!(
            validate_rebind("open_settings", &Key::Ctrl('g'), &cfg).unwrap(),
            "Ctrl+G"
        );
        assert_eq!(
            validate_rebind("edit_redo", &Key::Alt('r'), &cfg).unwrap(),
            "Alt+R"
        );
        assert_eq!(
            validate_rebind("refresh_model_catalog", &Key::Alt('r'), &cfg).unwrap(),
            "Alt+R"
        );
        assert_eq!(
            validate_rebind("enter_model_id", &Key::Alt('i'), &cfg).unwrap(),
            "Alt+I"
        );
        assert_eq!(
            resolve_models(&Key::Alt('r'), &cfg),
            Some("refresh_model_catalog")
        );
        assert_eq!(resolve_models(&Key::Alt('i'), &cfg), Some("enter_model_id"));
        assert!(validate_rebind("enter_model_id", &Key::Alt('r'), &cfg).is_err());
    }

    #[test]
    fn rebind_still_blocks_ctrl_g_and_alt_r_even_when_defaults_are_overridden() {
        let home = std::env::temp_dir().join(format!("rune-shortcuts-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("rune.toml"),
            "[shortcuts]\nopen_settings = \"Alt+G\"\nedit_redo = \"Alt+Z\"\nrefresh_model_catalog = \"Alt+B\"\nenter_model_id = \"Alt+M\"\n",
        )
        .unwrap();
        let cfg = runeengine::settings::configuration::Shared::load(&home)
            .unwrap()
            .snapshot();

        // Scoped Models shortcuts resolve from their saved overrides.
        assert_eq!(active_chord("refresh_model_catalog", &cfg), "Alt+B");
        assert_eq!(active_chord("enter_model_id", &cfg), "Alt+M");
        assert_eq!(
            resolve_models(&Key::Alt('b'), &cfg),
            Some("refresh_model_catalog")
        );
        assert_eq!(resolve_models(&Key::Alt('m'), &cfg), Some("enter_model_id"));
        assert_eq!(resolve_models(&Key::Alt('r'), &cfg), None);

        // Even after open_settings moves to Alt+G, Ctrl+G remains reserved by Settings
        // and Alt+G is blocked as a conflict with open_settings.
        let ctrl_g_err = validate_rebind("toggle_drafts", &Key::Ctrl('g'), &cfg).unwrap_err();
        assert!(ctrl_g_err.contains("Settings"), "{ctrl_g_err}");
        let alt_g_err = validate_rebind("toggle_drafts", &Key::Alt('g'), &cfg).unwrap_err();
        assert!(alt_g_err.contains("Open settings"), "{alt_g_err}");
        assert_eq!(
            validate_rebind("open_settings", &Key::Ctrl('g'), &cfg).unwrap(),
            "Ctrl+G"
        );

        // Even after edit_redo moves to Alt+Z, Alt+R remains blocked for SessionPicker Rename.
        let alt_r_err = validate_rebind("toggle_drafts", &Key::Alt('r'), &cfg).unwrap_err();
        assert!(alt_r_err.contains("SessionPicker"), "{alt_r_err}");
        assert!(validate_rebind("toggle_drafts", &Key::Alt('z'), &cfg).is_err());
        assert_eq!(
            validate_rebind("edit_redo", &Key::Alt('r'), &cfg).unwrap(),
            "Alt+R"
        );

        let _ = std::fs::remove_dir_all(&home);
    }
}
