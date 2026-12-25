//! What every key does.
//!
//! # The keymap is shaped by what terminals can actually send
//!
//! Control letters, `Alt`+letter, `Shift-Tab`, arrows and function keys. That is
//! the whole alphabet (see [`super::input`]), so every shortcut here is one of
//! those — and `Ctrl-S` is deliberately unused, because it is XOFF everywhere
//! this program is not running.
//!
//! # Separate stopping from leaving
//!
//! `Esc` twice stops an active turn. `Ctrl-C` twice leaves the CLI, including
//! while a turn is streaming: its first press never cancels the model. The two
//! gestures are separate so a user never stops work by trying to leave.

use std::time::Instant;

use runeengine::Command;

#[cfg(test)]
use super::ansi;
use super::blocks::{Block, Tool, ToolState};
use super::input::Key;
use super::{panels, settings, App, Awaiting, Panel};
use crate::driver::Driver;

/// Every slash command: its verb, the argument it takes, and what it does.
///
/// One table, three readers — [`App::slash`] dispatches from it, `/help` lists
/// it, and the palette that opens on `/` searches it. A command that exists in
/// only one of those is either unfindable or a lie, and the way to make that
/// impossible is to have one list.
pub const COMMANDS: [(&str, &str, &str); 29] = [
    (
        "skills",
        "[list|show|install|update|reload]",
        "manage project, personal and Rune product skills",
    ),
    ("skill", "<id>", "insert an @skill mention in the composer"),
    (
        "mcp",
        "[list|add|connect|status]",
        "manage MCP connections in Rune",
    ),
    ("new", "", "start a fresh session in this workspace"),
    ("set", "key=value", "change one setting"),
    ("settings", "", "all workspace preferences (alias /*)"),
    (
        "model",
        "[<provider>:<id>|<id>]",
        "select active model — no argument opens list",
    ),
    (
        "provider",
        "[name]",
        "choose which provider answers — no name opens the list",
    ),
    (
        "thinking",
        "[off|<effort>]",
        "switch reasoning off or set effort level (Alt+T cycles)",
    ),
    (
        "classifier",
        "[on|off|model|reload]",
        "inspect or configure security classifier",
    ),
    ("theme", "[name]", "switch color theme: violet, cyan, amber"),
    ("panel", "", "toggle the session panel"),
    (
        "draft",
        "",
        "view full unsent draft, attachments, and synced drafts",
    ),
    ("attach", "path", "add a file to the next message"),
    ("detach", "number|all", "remove an attachment explicitly"),
    ("verbose", "", "toggle every folded step and thought open"),
    (
        "mode",
        "[ask|auto|full]",
        "cycle or set permission mode: ask, auto, full",
    ),
    (
        "session",
        "",
        "browse and switch sessions in this workspace",
    ),
    ("resume", "<id>", "switch directly to a session by its id"),
    (
        "compact",
        "",
        "summarise older history to free context space",
    ),
    (
        "logs",
        "[all|warn|error]",
        "what happened behind the conversation: context sent, retries, costs, failures",
    ),
    (
        "shells",
        "",
        "inspect running and recent background shell processes in real time",
    ),
    (
        "sub-agent",
        "",
        "inspect spawned sub-agents, checklists, token usage, and worker logs",
    ),
    (
        "context",
        "",
        "what the model holds besides the conversation: system prompt, tools, messages Rune wrote",
    ),
    (
        "undo",
        "",
        "put a file back the way it was before this session",
    ),
    ("redo", "", "put back what an undo of a file replaced"),
    (
        "rewind",
        "",
        "rewind conversation and file writes to an earlier user turn",
    ),
    ("help", "", "every key and every command"),
    ("quit", "", "leave"),
];

/// Read-only slash commands permitted while inspecting a sub-agent's live UI.
pub const SUB_AGENT_ALLOWED_COMMANDS: &[&str] = &[
    "logs", "shells", "context", "panel", "verbose", "theme", "help", "back", "quit",
];

type SlashEntry = &'static (&'static str, &'static str, &'static str);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteItem {
    pub verb: &'static str,
    pub args_hint: &'static str,
    pub description: &'static str,
    pub subcommand: Option<&'static str>,
    pub strong: bool,
    pub custom_label: Option<String>,
    pub custom_desc: Option<&'static str>,
    pub custom_replacement: Option<(usize, usize, String)>,
    pub is_dir: bool,
    pub is_shell: bool,
}

impl PaletteItem {
    fn from_entry(entry: SlashEntry, strong: bool) -> Self {
        Self {
            verb: entry.0,
            args_hint: entry.1,
            description: entry.2,
            subcommand: None,
            strong,
            custom_label: None,
            custom_desc: None,
            custom_replacement: None,
            is_dir: false,
            is_shell: false,
        }
    }

    pub fn display_name(&self) -> String {
        if let Some(lbl) = &self.custom_label {
            return lbl.clone();
        }
        match self.subcommand {
            Some(sub) if self.args_hint.is_empty() => format!("/{} {sub}", self.verb),
            Some(sub) => format!("/{} {sub} {}", self.verb, self.args_hint),
            None if self.args_hint.is_empty() => format!("/{}", self.verb),
            None => format!("/{} {}", self.verb, self.args_hint),
        }
    }

    pub fn description_text(&self) -> &'static str {
        self.custom_desc.unwrap_or(self.description)
    }
}

struct SubcommandSpec {
    name: &'static str,
    args_hint: &'static str,
    description: &'static str,
    max_args: usize,
}

const fn sub_spec(
    name: &'static str,
    args_hint: &'static str,
    description: &'static str,
    max_args: usize,
) -> SubcommandSpec {
    SubcommandSpec {
        name,
        args_hint,
        description,
        max_args,
    }
}

fn subcommands_of(verb: &str) -> &'static [SubcommandSpec] {
    const MODE: &[SubcommandSpec] = &[
        sub_spec("ask", "", "ask before anything runs", 0),
        sub_spec("auto", "", "work inside workspace with classifier", 0),
        sub_spec("full", "", "unconfined system access", 0),
    ];
    const THEME: &[SubcommandSpec] = &[
        sub_spec("violet", "", "Cyber Violet theme", 0),
        sub_spec("cyan", "", "Arcane Cyan theme", 0),
        sub_spec("amber", "", "Solar Amber theme", 0),
        sub_spec("prev", "", "previous theme", 0),
    ];
    const LOGS: &[SubcommandSpec] = &[
        sub_spec("all", "", "show info, warnings and errors", 0),
        sub_spec("warn", "", "show warnings and errors", 0),
        sub_spec("error", "", "show errors only", 0),
    ];
    const THINKING: &[SubcommandSpec] = &[
        sub_spec("off", "", "disable reasoning override", 0),
        sub_spec("on", "", "enable reasoning", 0),
        sub_spec("minimal", "", "minimal reasoning effort", 0),
        sub_spec("low", "", "low reasoning effort", 0),
        sub_spec("medium", "", "medium reasoning effort", 0),
        sub_spec("high", "", "high reasoning effort", 0),
        sub_spec("max", "", "maximum reasoning effort", 0),
        sub_spec("xhigh", "", "extra-high reasoning effort", 0),
    ];
    const CLASSIFIER: &[SubcommandSpec] = &[
        sub_spec("status", "", "show active classifier status", 0),
        sub_spec("on", "", "enable security classifier", 0),
        sub_spec("off", "", "disable security classifier", 0),
        sub_spec(
            "model",
            "<id|inherit>",
            "set classifier model (or inherit active model)",
            1,
        ),
        sub_spec("reload", "", "reload CLASSIFIER.md policy", 0),
    ];
    const SKILLS: &[SubcommandSpec] = &[
        sub_spec("list", "", "list available skills", 0),
        sub_spec("show", "<id>", "inspect one skill by id", 1),
        sub_spec("reload", "", "reload skill catalog from disk", 0),
        sub_spec("install", "<path>", "install a skill package", 3),
        sub_spec("update", "<path>", "update an installed skill", 3),
    ];
    const MCP: &[SubcommandSpec] = &[
        sub_spec("list", "", "list configured MCP servers", 0),
        sub_spec("status", "", "show connection status of MCP servers", 0),
        sub_spec("connect", "<id>", "connect an MCP server by id", 1),
        sub_spec("disconnect", "<id>", "disconnect an MCP server by id", 1),
        sub_spec(
            "add",
            "<id> <url|command|json>",
            "add an MCP server configuration",
            130,
        ),
        sub_spec("reload", "", "reload and connect enabled MCP servers", 0),
        sub_spec("validate", "", "validate MCP server configuration", 0),
        sub_spec("test", "<id>", "test an MCP server connection", 1),
        sub_spec("login", "<id>", "authenticate an MCP server", 1),
        sub_spec(
            "login-status",
            "<id>",
            "check MCP server authentication status",
            1,
        ),
        sub_spec("prompts", "<id>", "list prompts on an MCP server", 1),
        sub_spec(
            "prompt",
            "<id> <name> [json]",
            "invoke an MCP server prompt",
            3,
        ),
        sub_spec(
            "import",
            "<path>",
            "import MCP servers from a configuration file",
            3,
        ),
        sub_spec("approve", "<id>", "approve a shared project MCP server", 1),
        sub_spec("remove", "<id>", "remove an MCP server configuration", 3),
        sub_spec("enable", "<id>", "enable an MCP server", 3),
        sub_spec("disable", "<id>", "disable an MCP server", 3),
    ];
    const DETACH: &[SubcommandSpec] = &[sub_spec("all", "", "remove all attached files", 0)];
    match verb {
        "mode" => MODE,
        "theme" => THEME,
        "logs" => LOGS,
        "thinking" => THINKING,
        "classifier" => CLASSIFIER,
        "skills" => SKILLS,
        "mcp" => MCP,
        "detach" => DETACH,
        _ => &[],
    }
}

/// The commands that match what has been typed, best first.
#[cfg(test)]
pub fn matches(input: &str) -> Vec<SlashEntry> {
    matches_at(input, input.len())
}

#[cfg(test)]
pub fn matches_at(input: &str, cursor: usize) -> Vec<SlashEntry> {
    let Some((_, _, items)) = active_slash_query_in(input, cursor, None) else {
        return Vec::new();
    };
    let mut seen: Vec<SlashEntry> = Vec::new();
    for item in items.into_vec() {
        if let Some(entry) = COMMANDS.iter().find(|c| c.0 == item.verb) {
            if !seen.iter().any(|existing| existing.0 == entry.0) {
                seen.push(entry);
            }
        }
    }
    seen
}

#[derive(Clone, Debug)]
struct CachedDirEntry {
    name: String,
    is_dir: bool,
    is_hidden: bool,
}

#[inline]
fn cmp_ascii_ci(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ai = a.as_bytes().iter().map(u8::to_ascii_lowercase);
    let mut bi = b.as_bytes().iter().map(u8::to_ascii_lowercase);
    loop {
        match (ai.next(), bi.next()) {
            (Some(ac), Some(bc)) => match ac.cmp(&bc) {
                std::cmp::Ordering::Equal => continue,
                ord => return ord,
            },
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (None, None) => return std::cmp::Ordering::Equal,
        }
    }
}

#[inline]
fn starts_with_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle_lower.as_bytes();
    hb.len() >= nb.len() && hb[..nb.len()].eq_ignore_ascii_case(nb)
}

#[inline]
fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle_lower.as_bytes();
    if nb.is_empty() {
        return true;
    }
    hb.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb))
}

#[derive(Clone, Debug)]
enum PathSelection {
    Range(std::ops::Range<usize>),
    Indices(Vec<u32>),
}

#[derive(Clone, Debug)]
pub struct PathMatchSet {
    entries: std::sync::Arc<Vec<CachedDirEntry>>,
    selection: PathSelection,
    tok_start: usize,
    tok_end: usize,
    display_prefix: String,
    display_dir_prefix: String,
    verb: &'static str,
    subcommand: Option<&'static str>,
    is_shell: bool,
    strong: bool,
    sep: char,
    quote_char: Option<char>,
    windows: bool,
}

impl PathMatchSet {
    pub fn len(&self) -> usize {
        match &self.selection {
            PathSelection::Range(r) => r.len(),
            PathSelection::Indices(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, idx: usize) -> Option<PaletteItem> {
        let entry_idx = match &self.selection {
            PathSelection::Range(r) => {
                if idx >= r.len() {
                    return None;
                }
                r.start + idx
            }
            PathSelection::Indices(v) => *v.get(idx)? as usize,
        };
        let entry = self.entries.get(entry_idx)?;
        let mut raw_path = String::with_capacity(
            self.display_dir_prefix.len() + entry.name.len() + usize::from(entry.is_dir),
        );
        raw_path.push_str(&self.display_dir_prefix);
        raw_path.push_str(&entry.name);
        if entry.is_dir {
            raw_path.push(self.sep);
        }
        let mut completed_token = if let Some(q) = self.quote_char {
            if entry.is_dir {
                format!("{q}{raw_path}")
            } else {
                format!("{q}{raw_path}{q}")
            }
        } else if raw_path.contains(' ') {
            if self.windows {
                format!("\"{raw_path}\"")
            } else {
                raw_path.replace(' ', "\\ ")
            }
        } else {
            raw_path.clone()
        };
        if self.is_shell && !entry.is_dir {
            completed_token.push(' ');
        }
        let label = if self.display_prefix.is_empty() {
            raw_path
        } else {
            format!("{}{raw_path}", self.display_prefix)
        };
        Some(PaletteItem {
            verb: self.verb,
            args_hint: "",
            description: if entry.is_dir { "folder" } else { "file" },
            subcommand: self.subcommand,
            strong: self.strong,
            custom_label: Some(label),
            custom_desc: Some(if entry.is_dir { "folder" } else { "file" }),
            custom_replacement: Some((self.tok_start, self.tok_end, completed_token)),
            is_dir: entry.is_dir,
            is_shell: self.is_shell,
        })
    }
}

#[derive(Clone, Debug)]
pub enum PaletteList {
    Items(Vec<PaletteItem>),
    Paths(PathMatchSet),
}

impl PaletteList {
    pub fn empty() -> Self {
        Self::Items(Vec::new())
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Items(v) => v.len(),
            Self::Paths(p) => p.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn first_strong(&self) -> bool {
        match self {
            Self::Items(v) => v.first().is_some_and(|i| i.strong),
            Self::Paths(p) => !p.is_empty() && p.strong,
        }
    }

    pub fn get(&self, idx: usize) -> Option<PaletteItem> {
        match self {
            Self::Items(v) => v.get(idx).cloned(),
            Self::Paths(p) => p.get(idx),
        }
    }

    #[cfg(test)]
    pub fn iter(&self) -> PaletteListIter<'_> {
        PaletteListIter {
            list: self,
            pos: 0,
            len: self.len(),
        }
    }

    #[cfg(test)]
    pub fn into_vec(self) -> Vec<PaletteItem> {
        match self {
            Self::Items(v) => v,
            Self::Paths(p) => (0..p.len()).filter_map(|i| p.get(i)).collect(),
        }
    }
}

#[cfg(test)]
pub struct PaletteListIter<'a> {
    list: &'a PaletteList,
    pos: usize,
    len: usize,
}

#[cfg(test)]
impl Iterator for PaletteListIter<'_> {
    type Item = PaletteItem;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.len {
            return None;
        }
        let item = self.list.get(self.pos);
        self.pos += 1;
        item
    }
}

pub trait PaletteItems {
    fn palette_len(&self) -> usize;
    fn first_is_strong(&self) -> bool;
}

impl PaletteItems for [PaletteItem] {
    fn palette_len(&self) -> usize {
        self.len()
    }
    fn first_is_strong(&self) -> bool {
        self.first().is_some_and(|i| i.strong)
    }
}

impl PaletteItems for Vec<PaletteItem> {
    fn palette_len(&self) -> usize {
        self.len()
    }
    fn first_is_strong(&self) -> bool {
        self.first().is_some_and(|i| i.strong)
    }
}

impl PaletteItems for PaletteList {
    fn palette_len(&self) -> usize {
        self.len()
    }
    fn first_is_strong(&self) -> bool {
        self.first_strong()
    }
}

struct PaletteEval {
    items: PaletteList,
    watched_dir: Option<(std::path::PathBuf, Option<std::time::SystemTime>)>,
    check_shell_cmds: bool,
    cmd_stamp: u64,
}

#[cfg(test)]
pub fn palette_items(input: &str, cursor: usize) -> Vec<PaletteItem> {
    palette_items_in(input, cursor, None)
}

#[cfg(test)]
pub fn palette_items_in(input: &str, cursor: usize, cwd: Option<&str>) -> Vec<PaletteItem> {
    palette_eval_in(input, cursor, cwd).items.into_vec()
}

fn palette_eval_in(input: &str, cursor: usize, cwd: Option<&str>) -> PaletteEval {
    let base_dir = resolve_base_dir(cwd);
    if runeengine::session::manual_shell::command(input).is_some() {
        return evaluate_shell_input(input, cursor, &base_dir).unwrap_or(PaletteEval {
            items: PaletteList::empty(),
            watched_dir: None,
            check_shell_cmds: false,
            cmd_stamp: 0,
        });
    }
    let mut watched_dir = None;
    let items = active_slash_query_watched(input, cursor, Some(&base_dir), &mut watched_dir)
        .map_or_else(PaletteList::empty, |(_, _, items)| items);
    PaletteEval {
        items,
        watched_dir,
        check_shell_cmds: false,
        cmd_stamp: 0,
    }
}

fn resolve_base_dir(cwd: Option<&str>) -> std::path::PathBuf {
    if let Some(dir) = cwd.filter(|s| !s.is_empty()) {
        let p = std::path::Path::new(dir);
        if p.is_dir() {
            return p.to_path_buf();
        }
    }
    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
}

pub fn palette_selected<T: PaletteItems + ?Sized>(
    items: &T,
    picked: bool,
    row: usize,
) -> Option<usize> {
    let len = items.palette_len();
    if len == 0 || (!items.first_is_strong() && !picked) {
        return None;
    }
    Some(row.min(len - 1))
}

#[derive(Clone, Debug)]
pub(super) struct PaletteCache {
    pub input: String,
    pub cursor: usize,
    pub project: String,
    pub watched_dir: Option<(std::path::PathBuf, Option<std::time::SystemTime>)>,
    pub check_shell_cmds: bool,
    pub cmd_stamp: u64,
    pub items: std::sync::Arc<PaletteList>,
}

fn dir_mtime(dir: &std::path::Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(dir).and_then(|m| m.modified()).ok()
}

fn mtime_fresh(
    cached: Option<std::time::SystemTime>,
    current: Option<std::time::SystemTime>,
) -> bool {
    let Some(cur) = current else {
        return false;
    };
    if Some(cur) != cached {
        return false;
    }
    // Linux ext4/xfs uses coarse kernel jiffies (1-4ms) for mtime; avoid freezing
    // a snapshot taken in the exact same coarse tick right after a directory write.
    std::time::SystemTime::now()
        .duration_since(cur)
        .is_ok_and(|age| age >= std::time::Duration::from_millis(50))
}

#[derive(Clone, Debug)]
struct CachedShellCmd {
    cmd: String,
    cmd_lower: String,
    desc: &'static str,
}

struct PathCmdCache {
    path_var: std::ffi::OsString,
    pathext_var: std::ffi::OsString,
    dir_mtimes: Vec<(std::path::PathBuf, Option<std::time::SystemTime>)>,
    stamp: u64,
    list: std::sync::Arc<Vec<CachedShellCmd>>,
}

static SHELL_CMDS_CACHE: std::sync::Mutex<Option<PathCmdCache>> = std::sync::Mutex::new(None);
static SHELL_CMDS_STAMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn shell_cmds_current_stamp() -> u64 {
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let pathext_var = std::env::var_os("PATHEXT").unwrap_or_default();
    if let Ok(guard) = SHELL_CMDS_CACHE.lock() {
        if let Some(ref c) = *guard {
            if c.path_var == path_var
                && c.pathext_var == pathext_var
                && c.dir_mtimes
                    .iter()
                    .all(|(d, mt)| mtime_fresh(*mt, dir_mtime(d)))
            {
                return c.stamp;
            }
        }
    }
    0
}

fn cached_shell_commands() -> (u64, std::sync::Arc<Vec<CachedShellCmd>>) {
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let pathext_var = std::env::var_os("PATHEXT").unwrap_or_default();
    if let Ok(guard) = SHELL_CMDS_CACHE.lock() {
        if let Some(ref c) = *guard {
            if c.path_var == path_var
                && c.pathext_var == pathext_var
                && c.dir_mtimes
                    .iter()
                    .all(|(d, mt)| mtime_fresh(*mt, dir_mtime(d)))
            {
                return (c.stamp, std::sync::Arc::clone(&c.list));
            }
        }
    }

    let windows = runeengine::platform::OS == runeengine::platform::Os::Windows;
    let builtins: &[&str] = if windows {
        &[
            "cd",
            "chdir",
            "cls",
            "copy",
            "del",
            "dir",
            "echo",
            "erase",
            "exit",
            "findstr",
            "md",
            "mkdir",
            "mklink",
            "move",
            "path",
            "pause",
            "popd",
            "pushd",
            "pwd",
            "rd",
            "ren",
            "rename",
            "rmdir",
            "set",
            "setlocal",
            "start",
            "time",
            "title",
            "type",
            "ver",
            "vol",
            "where",
            "ls",
            "cat",
            "grep",
            "which",
            "export",
            "source",
            "Get-ChildItem",
            "Get-Content",
            "Set-Location",
            "Select-String",
            "Invoke-WebRequest",
            "Remove-Item",
            "Copy-Item",
            "Move-Item",
            "New-Item",
        ]
    } else {
        &[
            "alias",
            "bg",
            "bind",
            "break",
            "builtin",
            "cd",
            "command",
            "compgen",
            "complete",
            "continue",
            "declare",
            "dirs",
            "disown",
            "echo",
            "enable",
            "eval",
            "exec",
            "exit",
            "export",
            "false",
            "fc",
            "fg",
            "getopts",
            "hash",
            "help",
            "history",
            "jobs",
            "kill",
            "let",
            "local",
            "logout",
            "mapfile",
            "popd",
            "printf",
            "pushd",
            "pwd",
            "read",
            "readarray",
            "readonly",
            "return",
            "set",
            "shift",
            "shopt",
            "source",
            "suspend",
            "test",
            "times",
            "trap",
            "true",
            "type",
            "typeset",
            "ulimit",
            "umask",
            "unalias",
            "unset",
            "wait",
            "which",
        ]
    };

    let mut seen = std::collections::HashSet::new();
    let mut list: Vec<CachedShellCmd> = Vec::new();
    for &b in builtins {
        let lower = b.to_ascii_lowercase();
        let key = if windows {
            lower.clone()
        } else {
            b.to_string()
        };
        if seen.insert(key) {
            list.push(CachedShellCmd {
                cmd: b.to_string(),
                cmd_lower: lower,
                desc: "shell builtin",
            });
        }
    }

    let exts: Vec<String> = if windows {
        let raw = pathext_var.to_string_lossy();
        let source = if raw.is_empty() {
            ".COM;.EXE;.BAT;.CMD;.PS1"
        } else {
            raw.as_ref()
        };
        source
            .split(';')
            .filter(|s| s.starts_with('.'))
            .map(|s| s.to_ascii_lowercase())
            .collect()
    } else {
        Vec::new()
    };

    let mut dir_mtimes = Vec::new();
    for dir in std::env::split_paths(&path_var) {
        let mt = dir_mtime(&dir);
        dir_mtimes.push((dir.clone(), mt));
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(name_os) = entry.file_name().into_string() else {
                continue;
            };
            if name_os.starts_with('.') || name_os.is_empty() {
                continue;
            }
            let is_file = entry
                .file_type()
                .map(|ft| ft.is_file() || ft.is_symlink())
                .unwrap_or(false);
            if !is_file {
                continue;
            }
            let candidate = if windows {
                let lower = name_os.to_ascii_lowercase();
                let Some(ext) = exts.iter().find(|ext| lower.ends_with(ext.as_str())) else {
                    continue;
                };
                name_os[..name_os.len() - ext.len()].to_string()
            } else {
                name_os
            };
            if candidate.is_empty() {
                continue;
            }
            let lower = candidate.to_ascii_lowercase();
            let key = if windows {
                lower.clone()
            } else {
                candidate.clone()
            };
            if seen.insert(key) {
                list.push(CachedShellCmd {
                    cmd: candidate,
                    cmd_lower: lower,
                    desc: "command in PATH",
                });
            }
        }
    }

    list.sort_by(|a, b| {
        a.cmd_lower
            .cmp(&b.cmd_lower)
            .then_with(|| a.cmd.cmp(&b.cmd))
    });

    let stamp = SHELL_CMDS_STAMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    let arc = std::sync::Arc::new(list);
    if let Ok(mut guard) = SHELL_CMDS_CACHE.lock() {
        *guard = Some(PathCmdCache {
            path_var,
            pathext_var,
            dir_mtimes,
            stamp,
            list: std::sync::Arc::clone(&arc),
        });
    }
    (stamp, arc)
}

struct DirCacheSlot {
    path: std::path::PathBuf,
    modified: Option<std::time::SystemTime>,
    non_hidden_end: usize,
    entries: std::sync::Arc<Vec<CachedDirEntry>>,
}

static DIR_CACHE: std::sync::Mutex<Vec<DirCacheSlot>> = std::sync::Mutex::new(Vec::new());

fn cached_dir_entries(
    dir: &std::path::Path,
) -> Option<(
    Option<std::time::SystemTime>,
    usize,
    std::sync::Arc<Vec<CachedDirEntry>>,
)> {
    const MAX_SLOTS: usize = 16;

    let current_mtime = dir_mtime(dir);
    if let Ok(mut guard) = DIR_CACHE.lock() {
        if let Some(pos) = guard.iter().position(|s| s.path == dir) {
            if mtime_fresh(guard[pos].modified, current_mtime) {
                let non_hidden_end = guard[pos].non_hidden_end;
                let arc = std::sync::Arc::clone(&guard[pos].entries);
                let slot = guard.remove(pos);
                guard.push(slot);
                return Some((current_mtime, non_hidden_end, arc));
            }
            guard.remove(pos);
        }
    }

    let read_dir = std::fs::read_dir(dir).ok()?;
    let mut entries = Vec::new();
    for entry in read_dir.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let is_hidden = name.starts_with('.');
        let is_dir = match entry.file_type() {
            Ok(ft) if ft.is_dir() => true,
            Ok(ft) if ft.is_symlink() => entry.path().is_dir(),
            Ok(_) => false,
            Err(_) => entry.path().is_dir(),
        };
        entries.push(CachedDirEntry {
            name,
            is_dir,
            is_hidden,
        });
    }
    entries.sort_unstable_by(|a, b| {
        a.is_hidden
            .cmp(&b.is_hidden)
            .then_with(|| (!a.is_dir).cmp(&(!b.is_dir)))
            .then_with(|| cmp_ascii_ci(&a.name, &b.name))
            .then_with(|| a.name.cmp(&b.name))
    });
    let non_hidden_end = entries.partition_point(|e| !e.is_hidden);

    let arc = std::sync::Arc::new(entries);
    if let Ok(mut guard) = DIR_CACHE.lock() {
        if let Some(pos) = guard.iter().position(|s| s.path == dir) {
            guard.remove(pos);
        }
        if guard.len() >= MAX_SLOTS {
            guard.remove(0);
        }
        guard.push(DirCacheSlot {
            path: dir.to_path_buf(),
            modified: current_mtime,
            non_hidden_end,
            entries: std::sync::Arc::clone(&arc),
        });
    }
    Some((current_mtime, non_hidden_end, arc))
}

fn unescape_path_arg(raw_token: &str) -> String {
    let windows = runeengine::platform::OS == runeengine::platform::Os::Windows;
    let trimmed = raw_token.trim();
    let quote_char = trimmed.chars().next().filter(|&c| c == '"' || c == '\'');
    let inner = if let Some(q) = quote_char {
        let rest = &trimmed[q.len_utf8()..];
        rest.strip_suffix(q).unwrap_or(rest)
    } else {
        trimmed
    };
    let unescaped = if quote_char.is_none() && !windows {
        inner.replace("\\ ", " ")
    } else {
        inner.to_string()
    };
    shellexpand(&unescaped)
}

fn resolve_path_arg(raw_token: &str, base_dir: &std::path::Path) -> std::path::PathBuf {
    let expanded = unescape_path_arg(raw_token);
    let p = std::path::Path::new(&expanded);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    }
}

fn resolve_dir_path(dir_slice: &str, base_dir: &std::path::Path) -> std::path::PathBuf {
    let trimmed = dir_slice.trim_end_matches(['/', '\\']);
    if trimmed == "~" {
        return runeengine::platform::home_dir().unwrap_or_else(|| base_dir.to_path_buf());
    }
    if let Some(rest) = dir_slice
        .strip_prefix("~/")
        .or_else(|| dir_slice.strip_prefix("~\\"))
    {
        if let Some(home) = runeengine::platform::home_dir() {
            return home.join(rest);
        }
    }
    let p = std::path::Path::new(dir_slice);
    if p.is_absolute() || dir_slice.starts_with('/') || dir_slice.starts_with('\\') {
        p.to_path_buf()
    } else {
        base_dir.join(dir_slice)
    }
}

#[allow(clippy::too_many_arguments)]
fn complete_path_items(
    raw_token: &str,
    tok_start: usize,
    tok_end: usize,
    base_dir: &std::path::Path,
    display_prefix: &str,
    verb: &'static str,
    subcommand: Option<&'static str>,
    is_shell: bool,
    watched_dir: &mut Option<(std::path::PathBuf, Option<std::time::SystemTime>)>,
) -> Option<PathMatchSet> {
    let windows = runeengine::platform::OS == runeengine::platform::Os::Windows;
    let quote_char = raw_token.chars().next().filter(|&c| c == '"' || c == '\'');
    let inner_raw = if let Some(q) = quote_char {
        let rest = &raw_token[q.len_utf8()..];
        rest.strip_suffix(q).unwrap_or(rest)
    } else {
        raw_token
    };
    let clean = if quote_char.is_none() && !windows {
        inner_raw.replace("\\ ", " ")
    } else {
        inner_raw.to_string()
    };

    let sep = if inner_raw.contains('\\') || (windows && !inner_raw.contains('/')) {
        '\\'
    } else {
        '/'
    };

    let (dir_to_read, display_dir_prefix, name_prefix) = if clean == "~" {
        (
            runeengine::platform::home_dir().unwrap_or_else(|| base_dir.to_path_buf()),
            format!("~{sep}"),
            "",
        )
    } else if clean == ".."
        || clean.ends_with("/..")
        || clean.ends_with("\\..")
        || clean == "."
        || clean.ends_with("/.")
        || clean.ends_with("\\.")
    {
        let disp = format!("{clean}{sep}");
        let dir = resolve_dir_path(&disp, base_dir);
        (dir, disp, "")
    } else if let Some(idx) = clean.rfind(['/', '\\']) {
        let sep_len = clean[idx..].chars().next().map_or(1, char::len_utf8);
        let dir_slice = &clean[..idx + sep_len];
        let name_part = &clean[idx + sep_len..];
        let dir = resolve_dir_path(dir_slice, base_dir);
        (dir, dir_slice.to_string(), name_part)
    } else {
        (base_dir.to_path_buf(), String::new(), clean.as_str())
    };

    let Some((mt, non_hidden_end, dir_entries)) = cached_dir_entries(&dir_to_read) else {
        *watched_dir = Some((dir_to_read, None));
        return None;
    };
    *watched_dir = Some((dir_to_read, mt));

    let prefix_lower = name_prefix.to_ascii_lowercase();
    let wants_hidden = name_prefix.starts_with('.');

    let (selection, exact_match) = if prefix_lower.is_empty() {
        let end = if wants_hidden {
            dir_entries.len()
        } else {
            non_hidden_end
        };
        if end == 0 {
            return None;
        }
        (PathSelection::Range(0..end), false)
    } else {
        let slice_end = if wants_hidden {
            dir_entries.len()
        } else {
            non_hidden_end
        };
        let mut rank0: Vec<u32> = Vec::new();
        let mut rank1: Vec<u32> = Vec::new();
        let mut rank2: Vec<u32> = Vec::new();
        for (i, entry) in dir_entries[..slice_end].iter().enumerate() {
            if entry.name.len() == prefix_lower.len()
                && entry.name.eq_ignore_ascii_case(&prefix_lower)
            {
                rank0.push(i as u32);
            } else if starts_with_ascii_ci(&entry.name, &prefix_lower) {
                rank1.push(i as u32);
            } else if contains_ascii_ci(&entry.name, &prefix_lower) {
                rank2.push(i as u32);
            }
        }
        let exact = !rank0.is_empty();
        rank0.reserve(rank1.len() + rank2.len());
        rank0.extend(rank1);
        rank0.extend(rank2);
        if rank0.is_empty() {
            return None;
        }
        (PathSelection::Indices(rank0), exact)
    };

    let strong = if is_shell {
        !name_prefix.is_empty() && !exact_match
    } else {
        !name_prefix.is_empty()
    };

    Some(PathMatchSet {
        entries: dir_entries,
        selection,
        tok_start,
        tok_end,
        display_prefix: display_prefix.to_string(),
        display_dir_prefix,
        verb,
        subcommand,
        is_shell,
        strong,
        sep,
        quote_char,
        windows,
    })
}

fn evaluate_shell_input(
    input: &str,
    cursor: usize,
    base_dir: &std::path::Path,
) -> Option<PaletteEval> {
    let mut watched_dir = None;
    let mut cursor = cursor.min(input.len());
    while cursor > 0 && !input.is_char_boundary(cursor) {
        cursor -= 1;
    }
    if !input.starts_with('!') || cursor == 0 {
        return None;
    }
    let after_bang = if input.starts_with("! ") {
        2.min(cursor)
    } else {
        1
    };
    if cursor <= after_bang {
        return None;
    }

    let windows = runeengine::platform::OS == runeengine::platform::Os::Windows;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut seg_start = after_bang;
    let mut after_redirect = false;
    let mut chars = input[after_bang..cursor].char_indices().peekable();

    while let Some((rel_idx, ch)) = chars.next() {
        let abs_idx = after_bang + rel_idx;
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && !windows && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            continue;
        }
        if matches!(ch, ';' | '\n' | '(' | '`') {
            seg_start = abs_idx + ch.len_utf8();
            after_redirect = false;
            continue;
        }
        if ch == '|' {
            let mut next_end = abs_idx + 1;
            if chars.peek().is_some_and(|&(_, next_ch)| next_ch == '|') {
                chars.next();
                next_end += 1;
            }
            seg_start = next_end;
            after_redirect = false;
            continue;
        }
        if ch == '&' {
            let mut next_end = abs_idx + 1;
            if chars.peek().is_some_and(|&(_, next_ch)| next_ch == '&') {
                chars.next();
                next_end += 1;
                seg_start = next_end;
                after_redirect = false;
                continue;
            } else if chars.peek().is_some_and(|&(_, next_ch)| next_ch == '>') {
                chars.next();
                after_redirect = true;
                continue;
            }
            seg_start = next_end;
            after_redirect = false;
            continue;
        }
        if ch == '>' || ch == '<' {
            if chars
                .peek()
                .is_some_and(|&(_, next_ch)| next_ch == '>' || next_ch == '&')
            {
                chars.next();
            }
            after_redirect = true;
            continue;
        }
        if !ch.is_whitespace() && after_redirect {
            // Keep `after_redirect = true` while inside the redirect target token;
            // if whitespace follows that token, we'll reset it during token scanning below.
        }
    }

    // Tokenize `&input[seg_start..cursor]` preserving byte offsets in `input`.
    let mut tokens: Vec<(usize, usize)> = Vec::new();
    let mut tok_start: Option<usize> = None;
    let mut t_quote: Option<char> = None;
    let mut t_escaped = false;
    let mut redirect_token_seen = false;
    for (rel_idx, ch) in input[seg_start..cursor].char_indices() {
        let abs_idx = seg_start + rel_idx;
        if t_escaped {
            t_escaped = false;
            tok_start.get_or_insert(abs_idx);
            continue;
        }
        if ch == '\\' && !windows && t_quote != Some('\'') {
            t_escaped = true;
            tok_start.get_or_insert(abs_idx);
            continue;
        }
        if let Some(q) = t_quote {
            if ch == q {
                t_quote = None;
            }
            tok_start.get_or_insert(abs_idx);
            continue;
        }
        if ch == '\'' || ch == '"' {
            t_quote = Some(ch);
            tok_start.get_or_insert(abs_idx);
            continue;
        }
        if matches!(ch, '>' | '<') {
            if let Some(s) = tok_start.take() {
                tokens.push((s, abs_idx));
            }
            redirect_token_seen = true;
            continue;
        }
        if ch.is_whitespace() {
            if let Some(s) = tok_start.take() {
                tokens.push((s, abs_idx));
                if redirect_token_seen {
                    redirect_token_seen = false;
                    after_redirect = false;
                }
            }
        } else {
            tok_start.get_or_insert(abs_idx);
        }
    }

    let (cur_start, cur_end) = match tok_start {
        Some(s) => (s, cursor),
        None => (cursor, cursor),
    };
    let raw_tok = &input[cur_start..cur_end];

    if after_redirect || redirect_token_seen {
        let paths = complete_path_items(
            raw_tok,
            cur_start,
            cur_end,
            base_dir,
            "",
            "",
            None,
            true,
            &mut watched_dir,
        )?;
        return Some(PaletteEval {
            items: PaletteList::Paths(paths),
            watched_dir,
            check_shell_cmds: false,
            cmd_stamp: 0,
        });
    }

    // Filter out leading `VAR=val` assignments and transparent command wrappers
    // from the completed tokens preceding `cur_start`.
    let is_env_assign = |s: &str| -> Option<usize> {
        let eq = s.find('=')?;
        let name = &s[..eq];
        (!name.is_empty()
            && name.chars().enumerate().all(|(i, c)| {
                c == '_'
                    || (i == 0 && c.is_ascii_alphabetic())
                    || (i > 0 && c.is_ascii_alphanumeric())
            }))
        .then_some(eq)
    };
    const WRAPPERS: &[&str] = &[
        "sudo", "env", "nohup", "time", "nice", "command", "builtin", "exec", "xargs", "doas",
        "strace",
    ];
    let mut idx = 0;
    while idx < tokens.len() {
        let word = &input[tokens[idx].0..tokens[idx].1];
        if is_env_assign(word).is_some() {
            idx += 1;
            continue;
        }
        if WRAPPERS.contains(&word) {
            idx += 1;
            while idx < tokens.len() && input[tokens[idx].0..tokens[idx].1].starts_with('-') {
                idx += 1;
            }
            continue;
        }
        break;
    }

    let in_command_pos = idx >= tokens.len();
    if in_command_pos {
        if raw_tok.is_empty() {
            return None;
        }
        if let Some(eq_idx) = is_env_assign(raw_tok) {
            let val_start = cur_start + eq_idx + 1;
            let val_tok = &input[val_start..cur_end];
            let paths = complete_path_items(
                val_tok,
                val_start,
                cur_end,
                base_dir,
                "",
                "",
                None,
                true,
                &mut watched_dir,
            )?;
            return Some(PaletteEval {
                items: PaletteList::Paths(paths),
                watched_dir,
                check_shell_cmds: false,
                cmd_stamp: 0,
            });
        }
        let looks_like_path = raw_tok.starts_with('.')
            || raw_tok.starts_with('~')
            || raw_tok.starts_with('/')
            || raw_tok.starts_with('\\')
            || raw_tok.contains('/')
            || raw_tok.contains('\\');
        if looks_like_path {
            let paths = complete_path_items(
                raw_tok,
                cur_start,
                cur_end,
                base_dir,
                "",
                "",
                None,
                true,
                &mut watched_dir,
            )?;
            return Some(PaletteEval {
                items: PaletteList::Paths(paths),
                watched_dir,
                check_shell_cmds: false,
                cmd_stamp: 0,
            });
        }

        // Match command names (builtins + PATH executables) + local directory entries
        let needle_lower = raw_tok.to_ascii_lowercase();
        let (cmd_stamp, all_cmds) = cached_shell_commands();
        let mut rank0: Vec<&CachedShellCmd> = Vec::new();
        let mut rank1: Vec<&CachedShellCmd> = Vec::new();
        let mut rank2: Vec<(usize, &CachedShellCmd)> = Vec::new();
        for entry in all_cmds.iter() {
            if entry.cmd_lower == needle_lower {
                rank0.push(entry);
            } else if entry.cmd_lower.starts_with(&needle_lower) {
                rank1.push(entry);
            } else if let Some(p) = entry.cmd_lower.find(&needle_lower) {
                rank2.push((p, entry));
            }
        }
        if rank2.len() > 1 {
            rank2.sort_unstable_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| a.1.cmd.len().cmp(&b.1.cmd.len()))
                    .then_with(|| a.1.cmd_lower.cmp(&b.1.cmd_lower))
                    .then_with(|| a.1.cmd.cmp(&b.1.cmd))
            });
        }

        let total = rank0.len() + rank1.len() + rank2.len();
        let mut items: Vec<PaletteItem> = Vec::with_capacity(total);
        let mut seen_labels = std::collections::HashSet::with_capacity(total);
        for entry in rank0
            .into_iter()
            .chain(rank1)
            .chain(rank2.into_iter().map(|(_, e)| e))
        {
            seen_labels.insert(entry.cmd.clone());
            items.push(PaletteItem {
                verb: "",
                args_hint: "",
                description: entry.desc,
                subcommand: None,
                strong: false,
                custom_label: Some(entry.cmd.clone()),
                custom_desc: Some(entry.desc),
                custom_replacement: Some((cur_start, cur_end, format!("{} ", entry.cmd))),
                is_dir: false,
                is_shell: true,
            });
        }

        // Also append matching local folders/files in `base_dir`
        if let Some(local_paths) = complete_path_items(
            raw_tok,
            cur_start,
            cur_end,
            base_dir,
            "",
            "",
            None,
            true,
            &mut watched_dir,
        ) {
            let cap = local_paths.len().min(200);
            for i in 0..cap {
                if let Some(p_item) = local_paths.get(i) {
                    if let Some(ref lbl) = p_item.custom_label {
                        if !seen_labels.contains(lbl) {
                            items.push(p_item);
                        }
                    }
                }
            }
        }
        return (!items.is_empty()).then_some(PaletteEval {
            items: PaletteList::Items(items),
            watched_dir,
            check_shell_cmds: true,
            cmd_stamp,
        });
    }

    // Argument position (after the command name):
    if raw_tok.starts_with('-') {
        if let Some(eq_idx) = raw_tok.find('=') {
            let val_start = cur_start + eq_idx + 1;
            let val_tok = &input[val_start..cur_end];
            let paths = complete_path_items(
                val_tok,
                val_start,
                cur_end,
                base_dir,
                "",
                "",
                None,
                true,
                &mut watched_dir,
            )?;
            return Some(PaletteEval {
                items: PaletteList::Paths(paths),
                watched_dir,
                check_shell_cmds: false,
                cmd_stamp: 0,
            });
        }
        return None;
    }

    let paths = complete_path_items(
        raw_tok,
        cur_start,
        cur_end,
        base_dir,
        "",
        "",
        None,
        true,
        &mut watched_dir,
    )?;
    Some(PaletteEval {
        items: PaletteList::Paths(paths),
        watched_dir,
        check_shell_cmds: false,
        cmd_stamp: 0,
    })
}

fn find_slash_span(input: &str, cursor: usize) -> Option<(usize, usize)> {
    if input == "?" {
        return Some((0, 1));
    }
    if input.starts_with('/') && !input.contains('\n') {
        return Some((0, input.len()));
    }
    let mut cursor = cursor.min(input.len());
    while cursor > 0 && !input.is_char_boundary(cursor) {
        cursor -= 1;
    }
    let line_start = input[..cursor].rfind('\n').map_or(0, |i| i + 1);
    let line_end = input[cursor..]
        .find('\n')
        .map_or(input.len(), |i| cursor + i);
    let line = &input[line_start..line_end];
    let cur_in_line = cursor - line_start;

    let takes_path_arg = |s: &str| -> bool {
        let verb = s.split_whitespace().next().unwrap_or("");
        matches!(
            verb.to_ascii_lowercase().as_str(),
            "attach" | "skills" | "mcp"
        ) && s.contains(char::is_whitespace)
    };

    let mut rel_start = None;
    for (idx, ch) in line[..cur_in_line].char_indices() {
        if ch == '/' {
            let preceded_by_space = idx == 0
                || line[..idx]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace);
            if preceded_by_space
                && !rel_start.is_some_and(|prev| takes_path_arg(&line[prev + 1..idx]))
            {
                rel_start = Some(idx);
            }
        }
    }
    let rel_start = rel_start?;
    let mut rel_end = line.len();
    for (idx, ch) in line[rel_start + 1..].char_indices() {
        let abs_idx = rel_start + 1 + idx;
        if ch == '/'
            && line[..abs_idx]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace)
            && !takes_path_arg(&line[rel_start + 1..abs_idx])
        {
            rel_end = abs_idx;
            while rel_end > rel_start + 1
                && line[..rel_end]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace)
            {
                rel_end -= line[..rel_end]
                    .chars()
                    .next_back()
                    .map_or(0, char::len_utf8);
            }
            break;
        }
    }
    Some((line_start + rel_start, line_start + rel_end))
}

fn evaluate_slash_slice(
    slice: &str,
    span_start: usize,
    base_dir: &std::path::Path,
    watched_dir: &mut Option<(std::path::PathBuf, Option<std::time::SystemTime>)>,
) -> Option<PaletteList> {
    if slice == "?" {
        return COMMANDS
            .iter()
            .find(|c| c.0 == "help")
            .map(|c| PaletteList::Items(vec![PaletteItem::from_entry(c, true)]));
    }
    let rest = slice.strip_prefix('/')?;
    if rest.starts_with('/') || rest.starts_with(char::is_whitespace) {
        return None;
    }
    let Some((raw_verb, raw_after)) = rest.split_once(char::is_whitespace) else {
        if rest.contains('/') {
            return None;
        }
        let hits = rank_commands(&rest.to_ascii_lowercase());
        if hits.is_empty() {
            return None;
        }
        return Some(PaletteList::Items(
            hits.into_iter()
                .map(|(r, c)| PaletteItem::from_entry(c, r <= 2))
                .collect(),
        ));
    };

    let verb_lower = raw_verb.to_ascii_lowercase();
    if verb_lower.is_empty() || verb_lower.contains('/') {
        return None;
    }
    let matched: Vec<SlashEntry> = if let Some(exact) = COMMANDS.iter().find(|c| c.0 == verb_lower)
    {
        vec![exact]
    } else if verb_lower.len() >= 2 {
        // A unique/short prefix may complete when followed by valid arguments
        // (`/se thinking=true` -> `/set thinking=true`); the argument checks
        // below reject every candidate whose subcommand/argument shape is wrong.
        COMMANDS
            .iter()
            .filter(|c| c.0.starts_with(&verb_lower))
            .collect()
    } else {
        Vec::new()
    };
    if matched.is_empty() {
        return None;
    }

    let after_trimmed = raw_after.trim();
    if matched.len() == 1 && matched[0].0 == "attach" && !slice.contains('\n') {
        let after_verb_offset = 1 + raw_verb.len();
        let ws_len: usize = slice[after_verb_offset..]
            .chars()
            .take_while(|c| c.is_whitespace())
            .map(char::len_utf8)
            .sum();
        let arg_start = after_verb_offset + ws_len;
        let raw_path_arg = &slice[arg_start..];
        let resolved_target = resolve_path_arg(raw_path_arg, base_dir);
        let path_exists = (!raw_path_arg.is_empty()) && resolved_target.is_file();
        if !path_exists {
            if let Some(path_items) = complete_path_items(
                raw_path_arg,
                span_start + arg_start,
                span_start + slice.len(),
                base_dir,
                "/attach ",
                "attach",
                None,
                false,
                watched_dir,
            ) {
                return Some(PaletteList::Paths(path_items));
            }
        }
    }

    if after_trimmed.is_empty() {
        // Trailing space after a command (`/settings `, `abc /settings `, `/mode `, `abc /mode `):
        // keep the option list visible! When one command has known subcommands, list them too.
        if matched.len() == 1 {
            let cmd = matched[0];
            let subs = subcommands_of(cmd.0);
            let mut items = vec![PaletteItem::from_entry(cmd, true)];
            for spec in subs {
                items.push(PaletteItem {
                    verb: cmd.0,
                    args_hint: spec.args_hint,
                    description: spec.description,
                    subcommand: Some(spec.name),
                    strong: true,
                    custom_label: None,
                    custom_desc: None,
                    custom_replacement: None,
                    is_dir: false,
                    is_shell: false,
                });
            }
            return Some(PaletteList::Items(items));
        }
        return Some(PaletteList::Items(
            matched
                .into_iter()
                .map(|c| PaletteItem::from_entry(c, true))
                .collect(),
        ));
    }

    // Non-empty arguments after the command: reject no-argument commands (`/help foo`, `abc /settings xyz`)
    // and validate subcommands/argument shapes so prose like `abc /mode invalid` is sent cleanly.
    let mut items = Vec::new();
    for cmd in matched {
        if cmd.1.is_empty() {
            continue;
        }
        let subs = subcommands_of(cmd.0);
        if !subs.is_empty() {
            let mut words = after_trimmed.split_whitespace();
            let first = words.next().unwrap_or("");
            let first_lower = first.to_ascii_lowercase();
            let has_more = words.next().is_some();
            let args_after_sub = {
                let parsed = runeengine::perm::denylist::tokens(after_trimmed);
                if parsed.is_empty() {
                    after_trimmed.split_whitespace().count().saturating_sub(1)
                } else {
                    parsed.len().saturating_sub(1)
                }
            };

            if cmd.0 == "detach" {
                let is_num = !has_more
                    && !first.is_empty()
                    && first.chars().all(|c| c.is_ascii_digit())
                    && first.parse::<usize>().is_ok_and(|n| n > 0);
                if is_num {
                    items.push(PaletteItem::from_entry(cmd, true));
                    continue;
                }
            }

            // Path completion for subcommands that expect a filesystem path:
            // `/skills install <path>`, `/skills update <path>`, `/mcp import <path>`, `/mcp add <id> <path>`
            let is_path_sub = (cmd.0 == "skills"
                && matches!(first_lower.as_str(), "install" | "update"))
                || (cmd.0 == "mcp" && matches!(first_lower.as_str(), "import" | "add"));
            if is_path_sub {
                let sub_static = subs.iter().find(|s| s.name == first_lower).map(|s| s.name);
                if let Some(sub_name) = sub_static {
                    let after_verb_offset = 1 + raw_verb.len();
                    let ws1: usize = slice[after_verb_offset..]
                        .chars()
                        .take_while(|c| c.is_whitespace())
                        .map(char::len_utf8)
                        .sum();
                    let sub_end = after_verb_offset + ws1 + first.len();
                    if sub_end < slice.len()
                        && slice[sub_end..]
                            .chars()
                            .next()
                            .is_some_and(char::is_whitespace)
                    {
                        let ws2: usize = slice[sub_end..]
                            .chars()
                            .take_while(|c| c.is_whitespace())
                            .map(char::len_utf8)
                            .sum();
                        let mut arg_pos = sub_end + ws2;
                        // Skip optional `--scope <val>`
                        while slice[arg_pos..].starts_with("--scope ") {
                            let rest_s = &slice[arg_pos + "--scope ".len()..];
                            let ws_a: usize = rest_s
                                .chars()
                                .take_while(|c| c.is_whitespace())
                                .map(char::len_utf8)
                                .sum();
                            let scope_word_len: usize = rest_s[ws_a..]
                                .chars()
                                .take_while(|c| !c.is_whitespace())
                                .map(char::len_utf8)
                                .sum();
                            let after_scope = arg_pos + "--scope ".len() + ws_a + scope_word_len;
                            if after_scope < slice.len()
                                && slice[after_scope..]
                                    .chars()
                                    .next()
                                    .is_some_and(char::is_whitespace)
                            {
                                let ws_b: usize = slice[after_scope..]
                                    .chars()
                                    .take_while(|c| c.is_whitespace())
                                    .map(char::len_utf8)
                                    .sum();
                                arg_pos = after_scope + ws_b;
                            } else {
                                break;
                            }
                        }
                        if cmd.0 == "mcp" && sub_name == "add" {
                            // `/mcp add <id> <path>` — path is the second argument after `<id>`
                            let rest_id = &slice[arg_pos..];
                            let id_len: usize = rest_id
                                .chars()
                                .take_while(|c| !c.is_whitespace())
                                .map(char::len_utf8)
                                .sum();
                            let after_id = arg_pos + id_len;
                            if id_len > 0
                                && after_id < slice.len()
                                && slice[after_id..]
                                    .chars()
                                    .next()
                                    .is_some_and(char::is_whitespace)
                            {
                                let id_str = &slice[arg_pos..after_id];
                                let ws_id: usize = slice[after_id..]
                                    .chars()
                                    .take_while(|c| c.is_whitespace())
                                    .map(char::len_utf8)
                                    .sum();
                                let path_pos = after_id + ws_id;
                                let raw_path_arg = &slice[path_pos..];
                                if !raw_path_arg.starts_with("http://")
                                    && !raw_path_arg.starts_with("https://")
                                    && !raw_path_arg.starts_with('{')
                                {
                                    let resolved_target = resolve_path_arg(raw_path_arg, base_dir);
                                    let already_file =
                                        !raw_path_arg.is_empty() && resolved_target.is_file();
                                    if !already_file {
                                        if let Some(path_items) = complete_path_items(
                                            raw_path_arg,
                                            span_start + path_pos,
                                            span_start + slice.len(),
                                            base_dir,
                                            &format!("/mcp add {id_str} "),
                                            "mcp",
                                            Some("add"),
                                            false,
                                            watched_dir,
                                        ) {
                                            return Some(PaletteList::Paths(path_items));
                                        }
                                    }
                                }
                            }
                        } else if !slice[arg_pos..].starts_with('-') {
                            let raw_path_arg = &slice[arg_pos..];
                            let resolved_target = resolve_path_arg(raw_path_arg, base_dir);
                            let ready_target = !raw_path_arg.is_empty()
                                && if cmd.0 == "skills" {
                                    resolved_target.is_file()
                                        || resolved_target.join("SKILL.md").is_file()
                                } else {
                                    resolved_target.is_file()
                                };
                            if !ready_target {
                                if let Some(path_items) = complete_path_items(
                                    raw_path_arg,
                                    span_start + arg_pos,
                                    span_start + slice.len(),
                                    base_dir,
                                    &format!("/{} {sub_name} ", cmd.0),
                                    cmd.0,
                                    Some(sub_name),
                                    false,
                                    watched_dir,
                                ) {
                                    return Some(PaletteList::Paths(path_items));
                                }
                            }
                        }
                    }
                }
            }

            for spec in subs {
                let exact_sub = spec.name == first_lower;
                let prefix_sub = !has_more && spec.name.starts_with(&first_lower);
                if (exact_sub && args_after_sub <= spec.max_args) || prefix_sub {
                    items.push(PaletteItem {
                        verb: cmd.0,
                        args_hint: spec.args_hint,
                        description: spec.description,
                        subcommand: Some(spec.name),
                        strong: true,
                        custom_label: None,
                        custom_desc: None,
                        custom_replacement: None,
                        is_dir: false,
                        is_shell: false,
                    });
                }
            }
            continue;
        }
        if freeform_args_valid(cmd.0, after_trimmed) {
            items.push(PaletteItem::from_entry(cmd, true));
        }
    }
    (!items.is_empty()).then_some(PaletteList::Items(items))
}

fn freeform_args_valid(verb: &str, after: &str) -> bool {
    match verb {
        "resume" => {
            !after.contains(char::is_whitespace)
                && after
                    .strip_prefix('#')
                    .unwrap_or(after)
                    .chars()
                    .all(|c| c.is_ascii_digit())
                && !after.trim_start_matches('#').is_empty()
        }
        "skill" => {
            !after.contains(char::is_whitespace)
                && after
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | ':'))
        }
        "provider" => !after.contains(char::is_whitespace),
        "set" => {
            if after.contains('\n') {
                return false;
            }
            let (key, has_eq) = match after.split_once('=') {
                Some((k, _)) => (k, true),
                None => (after, false),
            };
            if key.is_empty()
                || (!has_eq && after.contains(char::is_whitespace))
                || !key
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            {
                return false;
            }
            let key_lower = key.to_ascii_lowercase();
            let session_keys = [
                "model",
                "thinking",
                "effort",
                "temperature",
                "top_p",
                "frequency_penalty",
                "presence_penalty",
                "max_output",
                "stop",
            ];
            let base = key_lower
                .strip_prefix("sampling.")
                .or_else(|| key_lower.strip_prefix("generation."))
                .unwrap_or(&key_lower);
            if session_keys.iter().any(|k| {
                if has_eq {
                    *k == base
                } else {
                    k.starts_with(base)
                }
            }) {
                return true;
            }
            let stripped = key_lower.strip_prefix("config.").unwrap_or(&key_lower);
            if has_eq {
                stripped == "model"
                    || stripped == "classifier.reload"
                    || runeengine::settings::configuration::FIELDS
                        .iter()
                        .any(|f| f.key == stripped)
            } else {
                "classifier.reload".starts_with(&key_lower)
                    || stripped == "model"
                    || runeengine::settings::configuration::FIELDS
                        .iter()
                        .any(|f| f.key.starts_with(stripped))
            }
        }
        "model" => {
            let mut words = after.split_whitespace();
            let first = words.next().unwrap_or("");
            let second = words.next();
            let third = words.next();
            match (second, third) {
                (None, _) => {
                    !first.is_empty()
                        && first.chars().all(|c| {
                            c.is_ascii_alphanumeric() || matches!(c, ':' | '/' | '-' | '_' | '.')
                        })
                }
                (Some(_), None) => matches!(
                    first.to_ascii_lowercase().as_str(),
                    "config" | "configure" | "setup"
                ),
                (Some(_), Some(_)) => false,
            }
        }
        "attach" => {
            !after.contains('\n')
                && (!after.contains(char::is_whitespace)
                    || after.starts_with('"')
                    || after.starts_with('\'')
                    || after.contains("\\ ")
                    || std::path::Path::new(&shellexpand(after)).exists())
        }
        _ => false,
    }
}

fn active_slash_query_in(
    input: &str,
    cursor: usize,
    base_dir: Option<&std::path::Path>,
) -> Option<(usize, usize, PaletteList)> {
    let mut watched_dir = None;
    active_slash_query_watched(input, cursor, base_dir, &mut watched_dir)
}

fn active_slash_query_watched(
    input: &str,
    cursor: usize,
    base_dir: Option<&std::path::Path>,
    watched_dir: &mut Option<(std::path::PathBuf, Option<std::time::SystemTime>)>,
) -> Option<(usize, usize, PaletteList)> {
    let (start, end) = find_slash_span(input, cursor)?;
    let fallback;
    let dir = match base_dir {
        Some(d) => d,
        None => {
            fallback = resolve_base_dir(None);
            &fallback
        }
    };
    let items = evaluate_slash_slice(&input[start..end], start, dir, watched_dir)?;
    Some((start, end, items))
}

fn rank_commands(needle: &str) -> Vec<(u8, SlashEntry)> {
    let mut hits: Vec<(u8, SlashEntry)> = COMMANDS
        .iter()
        .filter_map(|c| rank(c, needle).map(|r| (r, c)))
        .collect();
    if needle.is_empty() {
        hits.sort_by_key(|(rank, command)| (*rank, command.0));
    } else {
        hits.sort_by_key(|(rank, command)| (*rank, command.0.len(), command.0));
    }
    hits
}

fn rank(command: &(&str, &str, &str), needle: &str) -> Option<u8> {
    if needle.is_empty() {
        return Some(1);
    }
    if command.0 == needle {
        return Some(0); // Exact match ranks first
    }
    if command.0.starts_with(needle) {
        return Some(1); // Prefix match
    }
    if command.0.contains(needle) {
        return Some(2); // Substring in command name
    }
    command.2.to_ascii_lowercase().contains(needle).then_some(3)
}

/// Every line of `text` as a path to a file that exists, or `None`.
///
/// All or nothing on purpose. A paste that is half paths and half prose is
/// prose — guessing which half was meant would put a file in front of the model
/// that nobody chose, and there is no keystroke that takes that back once it has
/// been sent.
///
/// The unwrapping is what a terminal actually delivers on a drop: a `file://`
/// URI on some desktops, single quotes on others, and a backslash before every
/// space on most.
fn paths_in(text: &str) -> Option<Vec<std::path::PathBuf>> {
    paths_in_in(text, None)
}

fn paths_in_in(text: &str, base_dir: Option<&std::path::Path>) -> Option<Vec<std::path::PathBuf>> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    if lines.is_empty() {
        return None;
    }
    let windows = runeengine::platform::OS == runeengine::platform::Os::Windows;
    let mut out = Vec::new();
    for line in lines {
        // A generic terminal can hand us one path per line, a quoted path, or
        // a single line holding many paths. On Unix the Engine's one
        // shell-style lexer reads it; a Windows path is never read as one —
        // its backslashes are separators, not escapes (`windows_words`). No
        // sender/application identity is involved.
        let tokens = if windows {
            windows_words(line)
        } else {
            runeengine::perm::denylist::tokens(line)
        };
        for token in tokens {
            let bare = token
                .strip_prefix("file://")
                .map(|uri| {
                    let path = uri
                        .strip_prefix("localhost/")
                        .map(|path| format!("/{path}"))
                        .unwrap_or_else(|| uri.to_string());
                    // `file:///C:/x` names `C:/x`.
                    match path.as_bytes() {
                        [b'/', drive, b':', ..] if windows && drive.is_ascii_alphabetic() => {
                            path[1..].to_string()
                        }
                        _ => path,
                    }
                })
                .unwrap_or(token)
                .replace("%20", " ");
            let mut path = std::path::PathBuf::from(shellexpand(&bare));
            if !path.is_file() {
                let base = base_dir.filter(|_| !path.is_absolute())?;
                let joined = base.join(&path);
                if joined.is_file() {
                    path = joined;
                } else {
                    return None;
                }
            }
            out.push(path);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The words of a line pasted on Windows: split at blanks outside quotes,
/// the quotes dropped — how Explorer and Windows Terminal hand over a
/// dropped path (`"C:\\My Files\\shot.png"`) — and single quotes taken as
/// quotes only where a word begins, so `O'Brien` stays a name. No escape
/// character: a backslash is a path's.
fn windows_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    for c in line.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => word.push(c),
            (None, '"') => {
                quote = Some('"');
                started = true;
            }
            (None, '\'') if !started => {
                quote = Some('\'');
                started = true;
            }
            (None, c) if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            (None, c) => {
                word.push(c);
                started = true;
            }
        }
    }
    if started {
        words.push(word);
    }
    words.retain(|word| !word.is_empty());
    words
}

/// `~/x` → `/home/you/x`. Only the leading tilde: everything else a shell would
/// expand is a shell's business, and this is not one.
fn shellexpand(path: &str) -> String {
    let path_owned;
    let path = match path.strip_prefix("~\\") {
        // Windows spells the same `~\x`.
        Some(rest) if runeengine::platform::OS == runeengine::platform::Os::Windows => {
            path_owned = format!("~/{rest}");
            path_owned.as_str()
        }
        _ => path,
    };
    match path.strip_prefix("~/") {
        Some(rest) => match runeengine::platform::home_dir()
            .as_deref()
            .and_then(std::path::Path::to_str)
        {
            Some(home) => format!("{home}/{rest}"),
            None => path.to_string(),
        },
        None => path.to_string(),
    }
}

/// Tests and renderer-facing motion use the same projection as the editor.
#[cfg(test)]
pub(super) fn cursor_up(input: &str, cursor: usize, width: usize) -> Option<usize> {
    super::editing::vertical(input, cursor, width, true, None).0
}
#[cfg(test)]
pub(super) fn cursor_down(input: &str, cursor: usize, width: usize) -> Option<usize> {
    super::editing::vertical(input, cursor, width, false, None).0
}

impl App {
    pub(super) fn cancel_selection(&mut self) {
        self.selection_cancelled |= self.selection.take().is_some();
    }

    pub fn on_key(&mut self, key: Key, d: &mut Driver) {
        if !matches!(key, Key::Mouse(_)) {
            self.cancel_selection();
        }
        // Lightweight shared-draft poll (250–350ms): follow a promotion into
        // its session or pull a peer's edit without ever clearing what is
        // being typed here (Poin 6).
        self.poll_draft_signal(d);
        // Anything but a second Ctrl-C disarms the quit.
        if !matches!(key, Key::Ctrl('c')) {
            self.quit_armed = false;
            self.quit_armed_at = None;
        }
        if key != Key::Esc {
            self.stop_armed = false;
            self.stop_armed_at = None;
        }

        if key == Key::Ctrl('c') {
            if self.working() {
                let now = Instant::now();
                let armed = self.quit_armed
                    && self.quit_armed_at.is_some_and(|at| {
                        now.duration_since(at)
                            < super::runtime_configuration().duration("ui.quit_lifetime")
                    });
                if armed {
                    self.quit = true;
                    self.quit_armed = false;
                    self.quit_armed_at = None;
                } else {
                    self.quit_armed = true;
                    self.quit_armed_at = Some(now);
                    self.tick_footer(now);
                }
            } else {
                self.stop_or_quit(d);
            }
            return;
        }

        // Global shortcuts resolve once, before the session picker and the
        // Settings hierarchy intercept the key, so Ctrl+F / Ctrl+R / Ctrl+O /
        // Ctrl+T / Ctrl+D / Ctrl+L / Ctrl+Down / Alt+T run from both screens
        // (Poin 1). `cycle_mode` (Tab by default) stays navigation on those
        // surfaces and the palette's Tab completion owns it in the composer.
        let cfg = super::runtime_configuration().snapshot();
        let global = super::shortcuts::resolve_global(&key, &cfg);
        let navigation_global = global == Some("cycle_mode");

        // A visible Settings hierarchy owns every key while it captures a
        // chord or while Tab moves between its sections; every other key —
        // text editing and the search field included — belongs to it too.
        // Non-navigation global chords run on top of it instead of being eaten.
        if self.panel == Panel::Settings && !matches!(key, Key::Ctrl('c')) {
            let settings_owns = self.preferences.shortcut_capture.is_some()
                || matches!(key, Key::Tab | Key::ShiftTab)
                || global.is_none()
                || navigation_global;
            if settings_owns {
                if key == Key::Esc {
                    self.stop_armed = false;
                    self.stop_armed_at = None;
                }
                if let Key::Mouse(m) = key {
                    self.on_mouse(m, d);
                } else {
                    settings::key(self, &key, d);
                }
                return;
            }
        }

        // The session picker keeps Tab/Shift+Tab, its rename and search
        // editing, and every non-global key; the global chords run through the
        // shared handler below with the picker still open behind them.
        if self.session_picker.is_some() {
            let picker_owns =
                matches!(key, Key::Tab | Key::ShiftTab) || global.is_none() || navigation_global;
            if picker_owns {
                let picker = self
                    .session_picker
                    .as_mut()
                    .expect("session picker checked above");
                picker.on_key(
                    key,
                    self.preferences.height.max(8) as u16,
                    super::term::cols() as u16,
                );
                let branches_load = picker.branches_load.take();
                if let Some((session, title)) = picker.pending_rename.take() {
                    d.ask(|id| Command::SessionRename { id, session, title });
                }
                if let Some((session, branch, label)) = picker.pending_branch_rename.take() {
                    d.ask(|id| Command::SessionBranchRename {
                        id,
                        session,
                        branch,
                        label,
                    });
                }
                if picker.done {
                    self.pending_session_switch = picker
                        .selected_id
                        .map(|id| (id, picker.selected_branch.take()));
                    self.session_picker = None;
                    self.resync = true;
                    if let Some(id) = self.pending_session_switch.as_ref().map(|(id, _)| *id) {
                        // Draw the transition frame now, so the switch the event
                        // loop is about to run has a loading frame to show
                        // alongside it (Poin 4).
                        self.begin_transition(
                            format!("Loading session #{id}…"),
                            std::time::Duration::from_millis(80),
                        );
                    }
                    return;
                }
                if let Some(session) = branches_load {
                    let id = d.ask(|id| Command::SessionBranches { id, session });
                    self.awaiting.insert(id, Awaiting::SessionBranches(session));
                }
                return;
            }
        }

        // Global shortcuts are available from any screen, including modals and prompts.
        match global {
            // The Shells panel's mode cycle. It acts only while that panel is
            // open, so Shift+Tab stays focus, form and Settings navigation
            // everywhere else; the footer shows the mode in force.
            Some("cycle_screen_mode") if self.panel == Panel::Shells && !self.searching() => {
                self.cycle_shell_scroll();
                return;
            }
            Some("cycle_thinking") => {
                if self.viewing_sub_agent.is_some() {
                    self.sub_agent_readonly_note("thinking");
                    return;
                }
                self.cycle_thinking(d);
                return;
            }
            Some("open_settings") => {
                if self.viewing_sub_agent.is_some() {
                    self.sub_agent_readonly_note("settings / Ctrl+G");
                    return;
                }
                if self.panel == Panel::Settings {
                    settings::flush_deferred(self, d, true);
                }
                self.toggle(Panel::Settings);
                return;
            }
            Some("toggle_tasks") => {
                self.toggle(Panel::Tasks);
                return;
            }
            Some("toggle_drafts") => {
                if self.viewing_sub_agent.is_some() {
                    self.sub_agent_readonly_note("drafts");
                    return;
                }
                self.toggle_drafts(d);
                return;
            }
            Some("toggle_sidebar") => {
                let next = !self.sidebar;
                self.set_sidebar_optimistic(next);
                settings::schedule_config(self, "ui.sidebar", serde_json::Value::Bool(next));
                return;
            }
            Some("redraw_screen") => {
                self.resync = true;
                return;
            }
            Some("toggle_steps") => {
                self.toggle_all_steps();
                return;
            }
            Some("jump_latest") => {
                if self.panel == Panel::None {
                    self.jump_to_latest();
                } else if super::draw::jumps_to_latest(self) {
                    self.jump_panel_to_latest();
                }
                return;
            }
            Some("toggle_fast_scroll") => {
                self.toggle_fast_scroll();
                return;
            }
            _ => {}
        }

        if self.searching()
            && (super::editing::action(&key).is_some()
                || matches!(
                    key,
                    Key::Tab
                        | Key::ShiftTab
                        | Key::Enter
                        | Key::Esc
                        | Key::Char(_)
                        | Key::Paste(_)
                        | Key::NewLine
                ))
        {
            if key == Key::Esc {
                self.palette_dismissed = Some((self.input.clone(), self.cursor));
                self.palette_row = 0;
                self.palette_picked = false;
                self.palette_scroll = 0;
            } else {
                self.compose(key, d);
            }
            return;
        }

        // Any open panel (Logs, Tasks/Plan, Undo, Help) closes on Esc before
        // turn-level cancellation runs, so reading logs or plan never stops the AI.
        if self.panel != Panel::None && key == Key::Esc {
            self.stop_armed = false;
            self.stop_armed_at = None;
            if matches!(self.panel, Panel::Undo | Panel::Redo) && super::undo::esc(self) {
                // The diff went back to the list, or a countdown stopped.
            } else {
                self.show_panel(Panel::None);
            }
            self.transcript_dirty = true;
            return;
        }

        if key == Key::Esc
            && self
                .awaiting
                .values()
                .any(|request| matches!(request, Awaiting::Sessions))
        {
            self.show_panel(Panel::None);
            self.end_sessions_loading();
            self.clear_status();
            return;
        }
        if key == Key::Esc
            && self.viewing_sub_agent.is_none()
            && self.working()
            && self.questions.is_none()
            && self.mcp_input.is_none()
        {
            let now = Instant::now();
            let armed = self.stop_armed
                && self.stop_armed_at.is_some_and(|at| {
                    now.duration_since(at)
                        < super::runtime_configuration().duration("ui.stop_lifetime")
                });
            if armed {
                self.stop_armed = false;
                self.stop_armed_at = None;
                self.stop_or_quit(d);
            } else {
                self.stop_armed = true;
                self.stop_armed_at = Some(now);
                self.tick_footer(now);
            }
            return;
        }

        // Back to the newest row from anywhere: a form or a card being
        // answered is answered about the conversation, and reading its end is
        // never in their way.
        if key == Key::CtrlDown {
            if self.panel == Panel::None {
                self.jump_to_latest();
            } else if super::draw::jumps_to_latest(self) {
                self.jump_panel_to_latest();
            }
            return;
        }
        if self.panel != Panel::None {
            if let Key::Mouse(mouse) = key {
                self.on_mouse(mouse, d);
                return;
            }
            if panels::key(self, &key, d) {
                return;
            }
        }
        if self.mcp_input.is_some() {
            if let Key::Mouse(m) = key {
                self.on_mouse(m, d);
            } else {
                super::mcp_input::key(self, &key, d);
            }
            return;
        }
        if self.questions.is_some() {
            let collapsed = self.questions.as_ref().is_some_and(|q| q.collapsed);
            if let Key::Mouse(m) = key {
                self.on_mouse(m, d);
            } else if collapsed && matches!(key, Key::Up | Key::Down | Key::PageUp | Key::PageDown)
            {
                let up = matches!(key, Key::Up | Key::PageUp);
                let step = if matches!(key, Key::PageUp | Key::PageDown) {
                    self.drawn_viewport.max(1) / 2 + 1
                } else {
                    1
                };
                self.scroll_by(up, step);
            } else if matches!(key, Key::PageUp | Key::PageDown)
                && !self.questions.as_ref().is_some_and(|q| q.overflows())
            {
                // The modal fits, so nothing in it wants these keys. The user is
                // being asked a question *about the conversation above*, and the
                // old dispatch gave this screen every key and returned — so the
                // very chat they needed to re-read to answer was unreachable.
                self.scroll_by(key == Key::PageUp, self.drawn_viewport.max(1) / 2 + 1);
            } else {
                super::questions::key(self, &key, d);
            }
            return;
        }

        // Approval stays on Left/Right/Enter. An overflowing permission document
        // owns Up/Down and PageUp/PageDown; a card that fits leaves them to the
        // transcript. The wheel remains row-scoped, so the conversation above
        // the card can always be reread without answering the pending request.
        if self.pending.is_some()
            && matches!(key, Key::PageUp | Key::PageDown | Key::Up | Key::Down)
        {
            let up = matches!(key, Key::PageUp | Key::Up);
            if self.permission.max > 0 {
                let rows = if matches!(key, Key::PageUp | Key::PageDown) {
                    self.permission.visible.max(1)
                } else {
                    1
                };
                self.permission.scroll_by(up, rows);
            } else {
                let rows = if matches!(key, Key::PageUp | Key::PageDown) {
                    self.drawn_viewport.max(1) / 2 + 1
                } else {
                    1
                };
                self.scroll_by(up, rows);
            }
            return;
        }
        if self.pending.is_some() && self.answer_permission(&key, d) {
            return;
        }

        match key {
            Key::Mouse(m) => self.on_mouse(m, d),
            k if super::shortcuts::resolve_global(&k, &cfg) == Some("cycle_thinking") => {
                self.cycle_thinking(d)
            }
            Key::Esc => {
                if self.panel == Panel::SubAgents && self.sub_agent_open.take().is_some() {
                    self.panel_view.reset();
                    self.transcript_dirty = true;
                } else if self.panel != Panel::None {
                    self.show_panel(Panel::None);
                } else if self.viewing_sub_agent.is_some() {
                    self.exit_sub_agent_view(true, d);
                } else {
                    self.clear_status();
                }
            }
            Key::PageUp => self.history_prev(),
            Key::PageDown => self.history_next(),
            key => self.compose(key, d),
        }
    }

    /// Is the pointer over the side panel, and does the panel's list own the
    /// wheel?
    ///
    /// The column test decides the panel; `plan_max` decides the list. **Once
    /// the panel's list has triggered scrolling — a plan or a FILE CHANGE
    /// section longer than the panel, the state whose mark is `N rows above` —
    /// every wheel over the panel belongs to it, spent directions included.**
    /// A wheel the panel cannot answer does nothing: the chat beside it must
    /// not move because the reader's hand was on the panel.
    ///
    /// A panel whose list fits entirely takes nothing: the reader is looking
    /// at the chat beside it, the panel is showing everything it has, and a
    /// wheel that scrolled an empty margin would look like a broken mouse.
    fn pointer_in_sidebar(&self, row: u16, col: u16) -> bool {
        row > 0
            && row <= self.sidebar_last_row
            && self
                .sidebar_cols
                .is_some_and(|(first, last)| col >= first && col <= last)
    }

    fn wheel_over_the_panel(&self, row: u16, col: u16) -> bool {
        self.pointer_in_sidebar(row, col) && self.plan_max_scroll() > 0
    }

    /// How far the panel's list — plan items and FILE CHANGE rows together —
    /// can be scrolled, in rows.
    ///
    /// The renderer owns this number — it is the one that knows how tall the
    /// panel is and how many rows the items wrap to — so it is published there
    /// and read here, rather than computed a second time from a second guess at
    /// the same geometry. See [`super::draw::Hit`] for why a second layout
    /// calculation is a bug waiting for the day one of the two is edited.
    fn plan_max_scroll(&self) -> usize {
        self.plan_max
    }

    /// Is the pointer over the ask-user card's rows, as the last frame placed
    /// them? The range is a renderer's answer, not a second layout — see
    /// [`App::questions_card`] for why that distinction is the whole argument.
    fn wheel_over_the_card(&self, row: u16) -> bool {
        self.questions_card
            .is_some_and(|(first, last)| row >= first && row <= last)
    }

    /// What the pointer did, answered from the map the last frame left behind.
    ///
    /// A press starts a possible selection. Motion turns it into one; release
    /// copies it. With no motion, release remains the ordinary click that opens
    /// a step. This is the guard that lets selection and click targets coexist.
    fn on_mouse(&mut self, m: super::input::Mouse, d: &mut Driver) {
        use super::input::Click;
        match m.kind {
            // The wheel scrolls whatever is under it. In a list that is the
            // cursor, because a list that scrolls away from its own selection is
            // a list that has to be scrolled back.
            Click::WheelUp | Click::WheelDown => {
                self.cancel_selection();
                self.last_wheel_at = Some(std::time::Instant::now());
                let up = m.kind == Click::WheelUp;
                let multiplier = self.effective_wheel_multiplier(m.modifiers);
                // The modal's list scrolls only if it has somewhere of its own
                // to go, and — row-scoped, the owner's call after the global
                // kind locked the chat for the length of a long form — only
                // when the pointer is actually over the card's rows. A wheel
                // on the transcript above the card is the reader's hand on the
                // transcript, whatever the card wants; a card that fits takes
                // nothing at all. The settings screen keeps its own wheel.
                if self.panel == Panel::Settings {
                    settings::key(self, &Key::Mouse(m), d);
                } else if self.searching()
                    && !self.pointer_in_sidebar(m.row, m.col)
                    && matches!(
                        super::draw::hit_at(self, m.row),
                        super::draw::Hit::Palette(_)
                    )
                {
                    for _ in 0..multiplier {
                        self.compose(if up { Key::Up } else { Key::Down }, d);
                    }
                } else if self.wheel_over_the_panel(m.row, m.col) {
                    // The wheel is over the side panel of a plan that
                    // triggered scrolling, so the plan moves — and when it has
                    // run out in this direction, the gesture is swallowed. It
                    // must not drag the chat: the reader's hand is on the
                    // panel, and a panel that scrolls the transcript from
                    // under itself is a stray hand on the reader's place.
                    //
                    // # The fallthrough that used to live here is gone
                    //
                    // The old rule passed a spent wheel on to the transcript
                    // — "what a reader pressing up at the end of a list
                    // means". The owner overruled it on 27 Sep: once the plan
                    // scrolls, the two panes are two documents, and a wheel
                    // addressed to one must never move the other, ends
                    // included. A plan that fits (no overflow at all) still
                    // leaves the wheel to the transcript below.
                    let max = self.plan_max_scroll();
                    let step =
                        (super::runtime_configuration().number("ui.scroll_lines") as usize).max(1);
                    self.plan_scroll_by(up, step.saturating_mul(multiplier), max);
                } else if self.questions.as_ref().is_some_and(|q| q.overflows())
                    && self.wheel_over_the_card(m.row)
                {
                    super::questions::wheel(self, up, multiplier);
                } else if self.pending.is_some()
                    && self.permission.contains(m.row)
                    && self.permission.max > 0
                {
                    self.permission.wheel(up, multiplier);
                } else if self.panel != Panel::None {
                    panels::wheel(self, up, multiplier, d);
                } else {
                    let fast = self.fast_scroll || m.modifiers.ctrl || m.modifiers.alt;
                    self.wheel_scroll_at(up, fast);
                }
            }
            Click::Press => {
                self.selection_cancelled = false;
                self.selection_far = false;
                let point = super::draw::Point {
                    row: m.row,
                    col: m.col,
                };
                self.selection = Some(super::draw::Selection {
                    anchor: point,
                    head: point,
                    moved: false,
                });
            }
            Click::Drag => {
                if let Some(selection) = &mut self.selection {
                    selection.head = super::draw::Point {
                        row: m.row,
                        col: m.col,
                    };
                    selection.moved |= selection.head != selection.anchor;
                    if selection.head.row != selection.anchor.row
                        || selection.head.col.abs_diff(selection.anchor.col) > 1
                    {
                        self.selection_far = true;
                    }
                }
            }
            Click::Release => {
                let dragged_far = std::mem::take(&mut self.selection_far);
                if std::mem::take(&mut self.selection_cancelled) {
                    self.selection = None;
                    return;
                }
                let Some(mut selection) = self.selection.take() else {
                    self.press(m.row, m.col, d);
                    return;
                };
                selection.head = super::draw::Point {
                    row: m.row,
                    col: m.col,
                };
                let hit_anchor = super::draw::hit_at(self, selection.anchor.row);

                // Clicking on an attachment chip or interactive button is never a text selection.
                let is_control = matches!(
                    hit_anchor,
                    super::draw::Hit::Attachments { .. } | super::draw::Hit::Answer(_)
                );

                if is_control && selection.anchor.row == m.row {
                    self.selection = None;
                    let attached_before = self.attached.len();
                    self.press(m.row, m.col, d);
                    // If release col didn't trigger detachment (e.g. slight jitter on release),
                    // try anchor col where the mouse press started.
                    if matches!(hit_anchor, super::draw::Hit::Attachments { .. })
                        && self.attached.len() == attached_before
                        && selection.anchor.col != m.col
                    {
                        self.press(selection.anchor.row, selection.anchor.col, d);
                    }
                    return;
                }

                // A one-cell hand jitter over clickable controls or navigation
                // rows is still a click, not a clipboard selection. Real drags
                // (moving > 1 column or across rows) keep selecting text.
                let navigation = matches!(
                    hit_anchor,
                    super::draw::Hit::Settings(
                        super::settings::Target::Back
                            | super::settings::Target::Tabs { .. }
                            | super::settings::Target::Row(_)
                            | super::settings::Target::Cards { .. }
                            | super::settings::Target::Apply
                            | super::settings::Target::Cancel
                            | super::settings::Target::Reset
                            | super::settings::Target::Choice(_)
                    ) | super::draw::Hit::Log(_)
                        | super::draw::Hit::Shell(_)
                        | super::draw::Hit::SubAgent(_)
                        | super::draw::Hit::SubAgentStep(_, _)
                        | super::draw::Hit::Rewind(_)
                        | super::draw::Hit::Questions(_)
                        | super::draw::Hit::Palette(_)
                        | super::draw::Hit::UndoFile { .. }
                        | super::draw::Hit::McpSubmit { .. }
                );
                if navigation
                    && !dragged_far
                    && selection.anchor.row == m.row
                    && selection.anchor.col.abs_diff(m.col) <= 1
                {
                    self.press(selection.anchor.row, selection.anchor.col, d);
                    return;
                }
                selection.moved |= selection.head != selection.anchor;
                if selection.moved {
                    let selected = self
                        .copy_input(selection.anchor, selection.head)
                        .unwrap_or_else(|| selection.selected_text(&self.selection_rows));
                    if !selected.is_empty() {
                        super::term::copy(&selected);
                        self.note(format!(
                            "copied {} character(s) from the selection",
                            selected.chars().count()
                        ));
                    }
                } else {
                    self.press(m.row, m.col, d);
                }
            }
        }
    }

    fn copy_input(&self, first: super::draw::Point, last: super::draw::Point) -> Option<String> {
        use super::draw::Hit;
        let (from, to) = (
            super::draw::hit_at(self, first.row),
            super::draw::hit_at(self, last.row),
        );
        match (from, to) {
            (Hit::ComposerText(a), Hit::ComposerText(b)) => {
                let start = self.composer_hit_rows.get(a)?.caret_at(first.col);
                let end = self.composer_hit_rows.get(b)?.caret_at(last.col);
                Some(super::selection::source(&self.input, start, end))
            }
            (Hit::Settings(a), Hit::Settings(b)) => {
                settings::copy_input(self, a, first.col, b, last.col)
            }
            (Hit::Questions(a), Hit::Questions(b)) => {
                super::questions::copy_input(self, (a, first.col), (b, last.col))
            }
            (Hit::McpText(a), Hit::McpText(b)) if a == b => {
                super::mcp_input::copy_input(self, a, first.col, last.col)
            }
            _ => None,
        }
    }

    fn press(&mut self, row: u16, col: u16, d: &mut Driver) {
        if self
            .jump_hint
            .is_some_and(|(at, first, last)| row == at && (first..=last).contains(&col))
        {
            if self.panel == Panel::None {
                self.jump_to_latest();
            } else {
                self.jump_panel_to_latest();
            }
            return;
        }
        if self.pointer_in_sidebar(row, col) {
            return;
        }
        if let Some(link) = self.links.iter().find(|link| {
            link.row == row && link.columns.contains(&usize::from(col.saturating_sub(1)))
        }) {
            super::links::show(self, link.url.clone());
            return;
        }
        self.act(super::draw::hit_at(self, row), col, d)
    }

    /// Do what this hit means. Split from [`App::press`] so that the map lookup
    /// and the answer to it can be read — and tested — apart.
    fn act(&mut self, hit: super::draw::Hit, col: u16, d: &mut Driver) {
        match hit {
            super::draw::Hit::None => {}
            super::draw::Hit::LinkOpen => super::links::open(self, d),
            super::draw::Hit::LinkCopy => super::links::copy(self),
            super::draw::Hit::Questions(r) => super::questions::click(self, r, col, d),
            super::draw::Hit::McpText(field) => super::mcp_input::click(self, field, col),
            super::draw::Hit::McpSubmit { first, last } => {
                if (first..=last).contains(&(col as usize)) {
                    super::mcp_input::submit(self, d);
                }
            }
            super::draw::Hit::Settings(target) => settings::click(self, target, col, d),
            super::draw::Hit::Log(index) => panels::click_log(self, index),
            super::draw::Hit::Shell(index) => panels::click_shell(self, index, d),
            super::draw::Hit::SubAgent(index) => panels::click_sub_agent(self, index, d),
            super::draw::Hit::Rewind(index) => super::rewind::click(self, index, d),
            // A thought or tool step opens and closes where it was pressed.
            super::draw::Hit::Block(at) => self.open_block(at),
            super::draw::Hit::SubAgentStep(at, _worker) => self.open_block(at),
            super::draw::Hit::Answer(row) => {
                if self.pending.is_some() {
                    if let Some(at) = self.permission.answer_at(row, col) {
                        self.ask_choice = at;
                        self.answer_permission(&Key::Enter, d);
                    }
                }
            }
            super::draw::Hit::Palette(n) => {
                self.palette_row = n;
                self.palette_picked = true;
                let items = self.current_palette_items();
                if let Some(item) = items.get(n) {
                    if let Some((tok_start, tok_end, ref replacement)) = item.custom_replacement {
                        let mut out = String::with_capacity(self.input.len() + replacement.len());
                        out.push_str(&self.input[..tok_start]);
                        out.push_str(replacement);
                        out.push_str(&self.input[tok_end..]);
                        let new_cursor = tok_start + replacement.len();
                        self.input = out;
                        self.cursor = new_cursor;
                        self.input_editor.observe(&self.input, self.cursor);
                        self.palette_row = 0;
                        self.palette_picked = false;
                        self.palette_scroll = 0;
                        return;
                    }
                }
                if let Some((completed, new_cursor)) = self.chosen_completion(true) {
                    self.input = completed;
                    self.cursor = new_cursor;
                    self.input_editor.observe(&self.input, self.cursor);
                    self.palette_row = 0;
                    self.palette_picked = false;
                    self.palette_scroll = 0;
                }
            }
            super::draw::Hit::Attachments {
                start,
                visible,
                width,
            } => {
                let item_w = width.max(4);
                let slot_w = item_w + 1;
                if let Some(box_area_col) = (col as usize).checked_sub(start + 1) {
                    let index = box_area_col / slot_w;
                    let pos = box_area_col % slot_w;
                    // The close target on an attachment chip (` ×]`) spans the space before
                    // the cross, the cross itself, and the closing bracket.
                    if index < visible
                        && pos >= item_w.saturating_sub(3)
                        && pos < item_w
                        && index < self.attached.len()
                    {
                        let file = self.attached.remove(index);
                        self.note(format!("{} is no longer attached", file.name));
                    }
                }
            }
            super::draw::Hit::UndoFile { index, button } => {
                super::undo::click(self, index, button, col, d)
            }
            super::draw::Hit::ComposerText(index) => {
                if let Some(row) = self.composer_hit_rows.get(index) {
                    let at = row.caret_at(col);
                    if self.input.is_char_boundary(at) {
                        self.input_editor.place_in_row(
                            &self.input,
                            &mut self.cursor,
                            row,
                            col,
                            self.composer_width,
                        );
                        self.selection = None;
                    }
                }
            }
            super::draw::Hit::Composer => {}
        }
    }

    /// Open or close one thought or one step.
    fn open_block(&mut self, at: usize) {
        match self.blocks.get_mut(at) {
            Some(
                Block::User { open, .. }
                | Block::Thinking { open, .. }
                | Block::Notification { open, .. },
            ) => *open = !*open,
            // Every step toggles, `track_tasks` included.
            //
            // It used to be excluded on purpose — the plan has a home in the
            // side panel, so the step was left folded. But that left the row the
            // transcript *does* draw, `… 4 tasks cut. Click to open all`, saying
            // "click" and answering nothing: a control that names a gesture and
            // then ignores it is worse than no control at all.
            // `spawn_sub_agent` is one global fold row now (`Hit::Block` on
            // its bottom line): a click toggles it and clears the per-worker
            // overrides, so the block is either wholly open or wholly closed
            // (Poin 2).
            Some(Block::Tool(tool)) if tool.state.finished() || (tool.name != "patch_file") => {
                tool.open = !tool.open;
                tool.open_items.clear();
            }
            _ => {}
        }
        self.transcript_dirty = true;
    }

    fn toggle(&mut self, panel: Panel) {
        let target = if self.panel == panel {
            Panel::None
        } else {
            panel
        };
        self.show_panel(target);
    }

    /// `ctrl+r`: open every folded step and every thought, or close them again.
    ///
    /// Opening is the useful direction — the transcript folds long runs to keep
    /// the newest thing on screen — but an open-everything key with no way back
    /// is a key that changes the screen and makes the user hunt for the undo.
    /// So it is one toggle: if anything is closed it opens everything, and if
    /// everything is already open it folds everything back.
    fn toggle_all_steps(&mut self) {
        let any_closed = self.blocks.iter().any(|block| match block {
            Block::Thinking { open, .. } => !*open,
            Block::Tool(tool) => !tool.open,
            _ => false,
        });
        for block in self.blocks.iter_mut() {
            match block {
                Block::Thinking { open, .. } => *open = any_closed,
                // Only steps that can be opened take part: a step still
                // streaming has nothing folded to reveal, and forcing it open
                // would show a half-written diff. Folding everything closes
                // the per-worker overrides too (Poin 2).
                Block::Tool(tool) if tool.state.finished() => {
                    tool.open = any_closed;
                    if !any_closed {
                        tool.open_items.clear();
                    }
                }
                _ => {}
            }
        }
        self.transcript_dirty = true;
    }

    /// Left and right choose an answer; enter gives it.
    ///
    /// It was three single letters — `y`, `a`, `n` — printed as a row of hints.
    /// Two things were wrong with that. A letter is a *guess* about what is on
    /// offer, so the card had to explain its own keyboard every time; and the
    /// one key that stands under a finger already resting on it, `y`, was the
    /// one that granted access. Moving along a row and pressing enter is slower
    /// by one keystroke and is the same gesture whatever is being asked.
    ///
    /// The card owns approval keys while it is up; Ctrl+C always handles
    /// leaving, and Esc twice cancels the whole turn before the card sees it.
    fn answer_permission(&mut self, key: &Key, d: &mut Driver) -> bool {
        let Some(ask) = self.pending.clone() else {
            return false;
        };
        let answers = ask.answers();
        let decision = match key {
            Key::Left => {
                self.ask_choice = self.ask_choice.saturating_sub(1);
                return true;
            }
            Key::Right => {
                self.ask_choice = (self.ask_choice + 1).min(answers.len() - 1);
                return true;
            }
            Key::Tab => {
                self.ask_choice = (self.ask_choice + 1) % answers.len();
                return true;
            }
            Key::Enter => answers[self.ask_choice.min(answers.len() - 1)].1,
            // A busy Escape is handled above this card: only the second one
            // cancels the turn. Never turn one Esc into an implicit Deny.
            Key::Esc => return false,
            // A pointer event is not an answer. Answering happens on a click
            // that lands on one of the answers — `press` reads the hit map — and
            // the wheel belongs to the reader. Claiming the whole `Key::Mouse`
            // family here is what made the card's own hint ("click an answer")
            // and its wheel both dead.
            Key::Mouse(_) => return false,
            Key::Ctrl(_) => return true,
            _ => return true,
        };
        d.handle(Command::PermissionReply {
            id: 0,
            req: ask.req,
            decision,
        });
        self.pending = None;
        true
    }

    /// `Esc` while busy stops the turn; idle `Ctrl-C` asks before leaving.
    ///
    /// The composer is never touched here. The keymap says *"stop the turn;
    /// twice on an empty line to leave"*, and the question form promises that
    /// ordinary chat input is restored after a cancel — so a key that silently
    /// wiped a half-written sentence was violating both. A non-empty line is
    /// therefore not an empty line: the first press only says what the second
    /// would do, and what has already been typed stays on screen.
    fn stop_or_quit(&mut self, d: &mut Driver) {
        if self.working() {
            let Some(session) = self.session else {
                return;
            };
            // Keep `self.queued_prompt` until the engine either announces
            // the queued message via `TurnStart` (`store_unanswered` or a
            // raced turn) or rejects it via `Ack { ok: false }`. Wiping it
            // here left its `Block::User` orphaned in `self.blocks`, so the
            // engine's `TurnStart` drew the same message a second time.
            d.handle(Command::Cancel {
                id: 0,
                session,
                call: None,
            });
            self.set_retry_status(None);
            self.note_control("stopping…");
            let now = Instant::now();
            for tool in self.blocks.iter_mut().filter_map(Block::tool_mut) {
                if !tool.state.finished() {
                    let was_queued = tool.state == ToolState::Queued;
                    tool.state = ToolState::Stopped;
                    if was_queued {
                        // A queued step never ran: say so, matching what the
                        // replay reconstructs for a cancelled `!` command
                        // (Poin 3).
                        if tool.summary.is_empty() {
                            tool.summary = "cancelled before running".into();
                        }
                        if tool.is_manual_shell() {
                            let detail = tool.detail.get_or_insert_with(|| serde_json::json!({}));
                            detail["manual_shell"] = serde_json::json!(true);
                            detail["status"] = serde_json::json!("cancelled");
                        }
                    }
                    if tool.ended.is_none() {
                        tool.ended = Some(now);
                    }
                    tool.ask = None;
                    tool.snap_counters();
                }
            }
            self.transcript_dirty = true;
            return;
        }
        // The draft is untouched on the first press. A reader may need to
        // leave from a form or a half-written message; requiring an empty
        // composer made Ctrl+C twice silently do nothing in that case.
        let now = Instant::now();
        let armed = self.quit_armed
            && self.quit_armed_at.is_some_and(|at| {
                now.duration_since(at) < super::runtime_configuration().duration("ui.quit_lifetime")
            });
        if armed {
            self.quit = true;
            self.quit_armed = false;
            self.quit_armed_at = None;
        } else {
            self.quit_armed = true;
            self.quit_armed_at = Some(now);
            self.tick_footer(now);
        }
    }

    pub fn set_mode(&mut self, next: &str, d: &mut Driver) {
        if self.composition.draft.is_some() {
            self.mode = next.to_string();
            self.composition.authoritative.preference_changed = true;
            self.composition
                .dirty_since
                .get_or_insert_with(Instant::now);
            self.sync_composer(d, true);
            self.clear_matching_status("Switching mode");
            return;
        }
        let Some(session) = self.session else {
            return;
        };
        let previous = std::mem::replace(&mut self.mode, next.to_string());
        self.note(format!("Switching mode to {next}…"));
        let awaiting = Awaiting::Mode {
            previous,
            next: next.to_string(),
        };
        self.request(d, awaiting, |id| Command::SessionMode {
            id,
            session,
            mode: next.to_string(),
        });
    }

    pub fn cycle_mode(&mut self, d: &mut Driver) {
        if self.viewing_sub_agent.is_some() {
            self.sub_agent_readonly_note("permission mode");
            return;
        }
        let next = match self.mode.as_str() {
            "ask" => "auto",
            "auto" => "full",
            _ => "ask",
        };
        self.set_mode(next, d);
    }

    /// Product navigation stays outside the shared editor. A text field uses
    /// one canonical chord per edit, with no Readline aliases stealing a panel.
    fn compose(&mut self, key: Key, d: &mut Driver) {
        let editing = super::editing::action(&key);
        if editing.is_some_and(|a| {
            !matches!(
                a,
                super::editing::Action::Left
                    | super::editing::Action::Right
                    | super::editing::Action::WordLeft
                    | super::editing::Action::WordRight
                    | super::editing::Action::Up
                    | super::editing::Action::Down
                    | super::editing::Action::LineStart
                    | super::editing::Action::LineEnd
                    | super::editing::Action::Start
                    | super::editing::Action::End
                    | super::editing::Action::SelectLeft
                    | super::editing::Action::SelectRight
                    | super::editing::Action::SelectWordLeft
                    | super::editing::Action::SelectWordRight
                    | super::editing::Action::SelectUp
                    | super::editing::Action::SelectDown
            )
        }) || matches!(key, Key::Char(_) | Key::Paste(_) | Key::NewLine)
        {
            self.history_index = None;
        }
        // Whether this keystroke was moving through the command list. Everything
        // else changes what has been typed, and therefore what the list holds.
        let choosing = matches!(key, Key::Up | Key::Down);
        let shell_start = |s: &str| -> usize {
            if runeengine::session::manual_shell::command(s).is_some() {
                if s.starts_with("! ") && s.len() > 2 {
                    2
                } else {
                    1
                }
            } else {
                0
            }
        };
        let initial_shell_start = shell_start(&self.input);
        match key {
            Key::Backspace
                if initial_shell_start > 0
                    && self.cursor <= initial_shell_start
                    && self
                        .input_editor
                        .selected(&self.input, self.cursor)
                        .is_none() =>
            {
                self.input.drain(..initial_shell_start);
                self.cursor = 0;
                self.input_editor.observe(&self.input, self.cursor);
            }
            Key::Char(' ')
                if initial_shell_start > 0
                    && (self.input == "!" || self.input == "! ")
                    && self.cursor <= initial_shell_start => {}
            Key::Paste(text) => {
                // A paste that is nothing but paths to real files is a file
                // being handed over, not text being typed. That is what dropping
                // a file on a terminal window *is* — the terminal types its path
                // — and it is what pasting a copied file does in every file
                // manager that puts a path or a `file://` URI on the clipboard.
                match paths_in(&text) {
                    Some(paths) => self.attach(&paths, d),
                    None => {
                        self.input_editor.key(
                            &mut self.input,
                            &mut self.cursor,
                            &Key::Paste(text),
                            super::editing::Options::multiline(self.composer_width),
                        );
                    }
                }
            }
            key if !matches!(key, Key::Up | Key::Down)
                && self.input_editor.key(
                    &mut self.input,
                    &mut self.cursor,
                    &key,
                    super::editing::Options::multiline(self.composer_width),
                ) =>
            {
                let start = shell_start(&self.input);
                if start > 0
                    && self.cursor < start
                    && self
                        .input_editor
                        .selected(&self.input, self.cursor)
                        .is_none()
                {
                    self.input_editor
                        .place(&self.input, &mut self.cursor, start);
                }
            }
            // While a command is being searched for, the arrows belong to the
            // list. There is nothing to scroll to that matters more than the
            // thing being chosen two rows below.
            Key::Up if self.searching() => {
                let count = self.current_palette_items().len();
                self.palette_picked = true;
                self.palette_row = self.palette_row.saturating_sub(1);
                self.adjust_palette_scroll(count);
            }
            Key::Down if self.searching() => {
                let items = self.current_palette_items();
                let count = items.len();
                if count > 0 {
                    if !items.first_strong() && !self.palette_picked {
                        self.palette_row = 0;
                    } else {
                        self.palette_row = (self.palette_row + 1).min(count - 1);
                    }
                    self.palette_picked = true;
                    self.adjust_palette_scroll(count);
                }
            }
            Key::Up => {
                let start = shell_start(&self.input);
                if self
                    .input_editor
                    .vertical_step(&self.input, &mut self.cursor, self.composer_width, true)
                    .is_some()
                {
                    // Moved up one row in multiline text, keeping desired column.
                    if start > 0 && self.cursor < start {
                        self.input_editor
                            .place(&self.input, &mut self.cursor, start);
                    }
                } else if self.cursor > start {
                    // On top row: move to beginning of text.
                    self.input_editor
                        .place(&self.input, &mut self.cursor, start);
                } else if !self.prompt_history.is_empty() || self.composition.draft.is_some() {
                    // Already at start on top row: recall previous history prompt.
                    self.history_prev();
                    self.input_editor.observe(&self.input, self.cursor);
                }
            }
            Key::Down => {
                if let Some(_down) = self.input_editor.vertical_step(
                    &self.input,
                    &mut self.cursor,
                    self.composer_width,
                    false,
                ) {
                    // Moved down one row in multiline text, keeping desired column.
                } else if self.cursor < self.input.len() {
                    // On bottom row: move to end of text.
                    let len = self.input.len();
                    self.input_editor.place(&self.input, &mut self.cursor, len);
                } else if self.history_index.is_some() {
                    // Already at end on bottom row: recall next history prompt.
                    self.history_next();
                    self.input_editor.observe(&self.input, self.cursor);
                }
            }
            k if super::shortcuts::resolve_global(
                &k,
                &super::runtime_configuration().snapshot(),
            ) == Some("cycle_mode") =>
            {
                if k == Key::Tab && self.searching() {
                    self.palette_picked = true;
                    if let Some((chosen, new_cursor)) = self.chosen_completion(false) {
                        if self.input == chosen {
                            let count = self.current_palette_items().len();
                            if count > 1 {
                                self.palette_row = (self.palette_row + 1) % count;
                                self.adjust_palette_scroll(count);
                                if let Some((next, next_cursor)) = self.chosen_completion(false) {
                                    self.input = next;
                                    self.cursor = next_cursor;
                                    self.input_editor.observe(&self.input, self.cursor);
                                }
                            }
                        } else {
                            self.input = chosen;
                            self.cursor = new_cursor;
                            self.input_editor.observe(&self.input, self.cursor);
                        }
                    }
                } else {
                    self.cycle_mode(d);
                }
            }
            Key::Tab => {
                if self.searching() {
                    self.palette_picked = true;
                    if let Some((chosen, new_cursor)) = self.chosen_completion(false) {
                        if self.input == chosen {
                            let count = self.current_palette_items().len();
                            if count > 1 {
                                self.palette_row = (self.palette_row + 1) % count;
                                self.adjust_palette_scroll(count);
                                if let Some((next, next_cursor)) = self.chosen_completion(false) {
                                    self.input = next;
                                    self.cursor = next_cursor;
                                    self.input_editor.observe(&self.input, self.cursor);
                                }
                            }
                        } else {
                            self.input = chosen;
                            self.cursor = new_cursor;
                            self.input_editor.observe(&self.input, self.cursor);
                        }
                    }
                }
            }
            Key::Enter => {
                let items = self.current_palette_items();
                if let Some(sel) = palette_selected(&*items, self.palette_picked, self.palette_row)
                {
                    let item = items.get(sel).expect("selected palette item in bounds");
                    if let Some((tok_start, tok_end, ref replacement)) = item.custom_replacement {
                        let mut out = String::with_capacity(self.input.len() + replacement.len());
                        out.push_str(&self.input[..tok_start]);
                        out.push_str(replacement);
                        out.push_str(&self.input[tok_end..]);
                        let new_cursor = tok_start + replacement.len();
                        self.input = out;
                        self.cursor = new_cursor;
                        self.input_editor.observe(&self.input, self.cursor);
                        self.palette_row = 0;
                        self.palette_picked = false;
                        self.palette_scroll = 0;
                        if item.is_dir {
                            return;
                        }
                        if item.is_shell {
                            return;
                        }
                        return;
                    }

                    if let Some((start, end, _)) = active_slash_query_in(
                        &self.input,
                        self.cursor,
                        Some(std::path::Path::new(&self.project)),
                    ) {
                        let slice = &self.input[start..end];
                        let typed = slice
                            .strip_prefix('/')
                            .or_else(|| slice.strip_prefix('?'))
                            .unwrap_or("");
                        let (typed_verb, typed_args) = typed
                            .split_once(char::is_whitespace)
                            .map(|(v, r)| (v.trim(), r.trim()))
                            .unwrap_or((typed.trim(), ""));

                        if let Some(sub) = item.subcommand {
                            let rest_after_sub = typed_args
                                .split_once(char::is_whitespace)
                                .map(|(_, r)| r.trim())
                                .unwrap_or("");
                            let sub_spec = subcommands_of(item.verb).iter().find(|s| s.name == sub);
                            let takes_more = sub_spec.is_some_and(|s| s.max_args > 0);
                            if takes_more && rest_after_sub.is_empty() {
                                let completed = format!("/{} {sub} ", item.verb);
                                self.replace_slash_span(start, end, &completed);
                                if let Some(hint) =
                                    sub_spec.map(|s| s.args_hint).filter(|h| !h.is_empty())
                                {
                                    self.note(format!("Usage: /{} {sub} {hint}", item.verb));
                                } else {
                                    let tip = self.usage_tip(item.verb);
                                    if !tip.is_empty() {
                                        self.note(tip);
                                    }
                                }
                                return;
                            }
                            let cmd = if rest_after_sub.is_empty() {
                                format!("{} {sub}", item.verb)
                            } else {
                                format!("{} {sub} {rest_after_sub}", item.verb)
                            };
                            self.consume_slash_span(start, end);
                            self.show_panel(Panel::None);
                            self.slash(&cmd, d);
                            return;
                        }

                        let opens_without_arguments = matches!(
                            item.verb,
                            "logs" | "context" | "skills" | "mcp" | "model" | "provider"
                        );
                        if !item.args_hint.is_empty()
                            && typed_args.is_empty()
                            && !(opens_without_arguments
                                && typed_verb.eq_ignore_ascii_case(item.verb))
                        {
                            let cmd_prefix = format!("/{} ", item.verb);
                            let already_prefixed = slice == cmd_prefix;
                            if !already_prefixed {
                                self.replace_slash_span(start, end, &cmd_prefix);
                            } else {
                                self.palette_row = 0;
                                self.palette_picked = false;
                                self.palette_scroll = 0;
                            }
                            let tip = self.usage_tip(item.verb);
                            match item.verb {
                                "model" | "provider" if already_prefixed => {
                                    self.consume_slash_span(start, end);
                                    self.show_panel(Panel::None);
                                    self.slash(item.verb, d);
                                }
                                _ => {
                                    if !tip.is_empty() {
                                        self.note(tip);
                                    }
                                }
                            }
                            return;
                        }

                        if self.input == "?" {
                            self.submit(d);
                            return;
                        }
                        let cmd = if typed_args.is_empty() {
                            item.verb.to_string()
                        } else {
                            format!("{} {typed_args}", item.verb)
                        };
                        self.consume_slash_span(start, end);
                        self.show_panel(Panel::None);
                        self.slash(&cmd, d);
                        return;
                    }
                }
                self.submit(d)
            }
            _ => {}
        }
        // The list is rebuilt on every keystroke, so a row number from the old
        // one points at the wrong command — or at nothing.
        if !choosing {
            self.palette_row = 0;
            self.palette_picked = false;
            self.palette_scroll = 0;
        }
    }

    fn replace_slash_span(&mut self, start: usize, end: usize, replacement: &str) {
        let mut out = String::with_capacity(self.input.len() + replacement.len());
        out.push_str(&self.input[..start]);
        out.push_str(replacement);
        out.push_str(&self.input[end..]);
        self.input = out;
        self.cursor = start + replacement.len();
        self.input_editor.observe(&self.input, self.cursor);
        self.palette_row = 0;
        self.palette_picked = false;
        self.palette_scroll = 0;
    }

    fn consume_slash_span(&mut self, start: usize, end: usize) {
        if start == 0 && end >= self.input.len() {
            self.input.clear();
            self.cursor = 0;
        } else {
            let mut out = String::with_capacity(self.input.len());
            out.push_str(&self.input[..start]);
            let after = self.input[end..].trim_start_matches(' ');
            out.push_str(after);
            if out.trim().is_empty() {
                out.clear();
                self.cursor = 0;
            } else {
                self.cursor = start.min(out.len());
            }
            self.input = out;
        }
        self.input_editor.reset();
        self.palette_row = 0;
        self.palette_picked = false;
        self.palette_scroll = 0;
    }

    pub fn palette_cache_stale(&self) -> bool {
        let Ok(guard) = self.palette_cache.lock() else {
            return false;
        };
        let Some(ref cached) = *guard else {
            return false;
        };
        if cached.cursor != self.cursor
            || cached.input != self.input
            || cached.project != self.project
        {
            return true;
        }
        if let Some((ref dir, mt)) = cached.watched_dir {
            if !mtime_fresh(mt, dir_mtime(dir)) {
                return true;
            }
        }
        if cached.check_shell_cmds && shell_cmds_current_stamp() != cached.cmd_stamp {
            return true;
        }
        false
    }

    pub fn current_palette_items(&self) -> std::sync::Arc<PaletteList> {
        if let Ok(guard) = self.palette_cache.lock() {
            if let Some(ref cached) = *guard {
                if cached.cursor == self.cursor
                    && cached.input == self.input
                    && cached.project == self.project
                {
                    let dir_ok = cached
                        .watched_dir
                        .as_ref()
                        .is_none_or(|(dir, mt)| mtime_fresh(*mt, dir_mtime(dir)));
                    let cmds_ok =
                        !cached.check_shell_cmds || shell_cmds_current_stamp() == cached.cmd_stamp;
                    if dir_ok && cmds_ok {
                        return std::sync::Arc::clone(&cached.items);
                    }
                }
            }
        }
        let base = if self.project.is_empty() {
            None
        } else {
            Some(self.project.as_str())
        };
        let mut eval = palette_eval_in(&self.input, self.cursor, base);
        if self.viewing_sub_agent.is_some() {
            match &mut eval.items {
                PaletteList::Items(list) => {
                    list.retain(|item| {
                        !item.is_shell && SUB_AGENT_ALLOWED_COMMANDS.contains(&item.verb)
                    });
                    let trimmed = self.input.trim();
                    if let Some(after) = trimmed.strip_prefix('/') {
                        let q = after.trim().to_ascii_lowercase();
                        if ("back".starts_with(&q) || q.is_empty())
                            && !list.iter().any(|i| i.verb == "back")
                        {
                            list.push(PaletteItem {
                                verb: "back",
                                args_hint: "",
                                description: "return to orchestrator session",
                                subcommand: None,
                                strong: "back".starts_with(&q),
                                custom_label: None,
                                custom_desc: None,
                                custom_replacement: None,
                                is_dir: false,
                                is_shell: false,
                            });
                        }
                    }
                }
                PaletteList::Paths(_) => {
                    eval.items = PaletteList::empty();
                }
            }
        }
        let items = std::sync::Arc::new(eval.items);
        if let Ok(mut guard) = self.palette_cache.lock() {
            *guard = Some(PaletteCache {
                input: self.input.clone(),
                cursor: self.cursor,
                project: self.project.clone(),
                watched_dir: eval.watched_dir,
                check_shell_cmds: eval.check_shell_cmds,
                cmd_stamp: eval.cmd_stamp,
                items: std::sync::Arc::clone(&items),
            });
        }
        items
    }

    /// Whether the composer is searching for a command right now.
    pub fn searching(&self) -> bool {
        if !self.composer_visible() {
            return false;
        }
        if self
            .palette_dismissed
            .as_ref()
            .is_some_and(|(text, cursor)| text == &self.input && *cursor == self.cursor)
        {
            return false;
        }
        !self.current_palette_items().is_empty()
    }

    /// The command the palette has under its cursor, written out in full.
    #[cfg(test)]
    fn chosen_command(&self) -> Option<String> {
        self.chosen_completion(false).map(|(text, _)| text)
    }

    fn chosen_completion(&self, trailing_space: bool) -> Option<(String, usize)> {
        let items = self.current_palette_items();
        let item = items.get(self.palette_row.min(items.len().saturating_sub(1)))?;
        if let Some((tok_start, tok_end, ref replacement)) = item.custom_replacement {
            let mut out = String::with_capacity(self.input.len() + replacement.len());
            out.push_str(&self.input[..tok_start]);
            out.push_str(replacement);
            out.push_str(&self.input[tok_end..]);
            let new_cursor = tok_start + replacement.len();
            return Some((out, new_cursor));
        }

        let base = if self.project.is_empty() {
            None
        } else {
            Some(std::path::Path::new(&self.project))
        };
        let (start, end, items) = active_slash_query_in(&self.input, self.cursor, base)?;
        let item = items.get(self.palette_row.min(items.len().saturating_sub(1)))?;
        let slice = &self.input[start..end];
        let replacement = if let Some(sub) = item.subcommand {
            let takes_more = subcommands_of(item.verb)
                .iter()
                .find(|s| s.name == sub)
                .is_some_and(|s| s.max_args > 0);
            if trailing_space || takes_more {
                format!("/{} {sub} ", item.verb)
            } else {
                format!("/{} {sub}", item.verb)
            }
        } else {
            let typed = slice
                .strip_prefix('/')
                .or_else(|| slice.strip_prefix('?'))?;
            let args = typed
                .split_once(char::is_whitespace)
                .map(|(_, rest)| rest.trim())
                .unwrap_or("");
            if args.is_empty() {
                if trailing_space {
                    format!("/{} ", item.verb)
                } else {
                    format!("/{}", item.verb)
                }
            } else {
                format!("/{} {args}", item.verb)
            }
        };
        let mut out = String::with_capacity(self.input.len() + replacement.len());
        out.push_str(&self.input[..start]);
        out.push_str(&replacement);
        out.push_str(&self.input[end..]);
        let new_cursor = start + replacement.len();
        Some((out, new_cursor))
    }

    /// Take these files along with the next question.
    ///
    /// The engine decides what each one *is* — from its bytes, never its name —
    /// so a file that cannot be read is refused here, while the user is still
    /// looking at the composer rather than at a turn that has already started.
    pub fn attach(&mut self, paths: &[std::path::PathBuf], d: &mut Driver) {
        let mut added = 0;
        for path in paths {
            match runeengine::media::Attachment::at(path) {
                Ok(file) => {
                    if self.attached.iter().any(|a| a.path == file.path) {
                        continue;
                    }
                    self.attached.push(file);
                    added += 1;
                }
                Err(e) => {
                    self.note(e.to_string());
                    return;
                }
            }
        }
        match (added, self.attached.last()) {
            (0, _) => self.note("already attached"),
            (1, _) => self.note("File attached · /detach <number> removes it"),
            (n, _) => self.note(format!("{n} files attached")),
        };
        self.refresh_attachment_model(d);
    }

    pub fn refresh_attachment_model(&mut self, d: &mut Driver) {
        let provider = self.provider().to_string();
        if !self.attached.iter().any(|a| !a.is_text())
            || provider.is_empty()
            || self
                .lookup_model_info(&provider, self.model())
                .is_some_and(|model| !model.modalities.is_empty())
            || !self.attachment_catalogues.insert(provider.clone())
        {
            return;
        }
        self.note("Checking attachment support…");
        self.request(d, Awaiting::Catalogue(provider.clone()), |id| {
            Command::ProviderModels { id, name: provider }
        });
    }

    pub(super) fn submit(&mut self, d: &mut Driver) {
        settings::flush_deferred(self, d, true);
        let manual_shell = runeengine::session::manual_shell::command(&self.input).is_some();
        if manual_shell {
            if let Err(error) = runeengine::session::manual_shell::validate(&self.input) {
                self.note(error.to_string());
                return;
            }
            if !self.attached.is_empty() {
                self.note("Remove attachments before submitting a manual shell command.");
                return;
            }
        }
        let bang_after_whitespace =
            runeengine::session::manual_shell::command(self.input.trim_start()).is_some();
        let text = if manual_shell || bang_after_whitespace {
            self.input.clone()
        } else {
            self.input.trim().to_string()
        };
        if text.is_empty() && self.attached.is_empty() {
            return;
        }
        // Read-only sub-agent view: chat, a manual `!` shell, attachments and
        // any command outside the whitelist belong to the orchestrator. The gate
        // runs before the panel is dismissed, so an input this view refuses
        // leaves the reader exactly where they were.
        if let Some(action) = self.sub_agent_readonly_refusal(&text) {
            // Keep the shared orchestrator draft untouched so returning to the
            // orchestrator preserves everything the user composed.
            self.sub_agent_readonly_note(&action);
            return;
        }
        // Whatever was being read is done being read: the answer is about to
        // arrive underneath it. A command that opens a panel opens it again
        // below, so `/settings` from inside `/help` still lands.
        self.show_panel(Panel::None);
        if text == "?" || text == "help" {
            self.input.clear();
            self.input_editor.reset();
            self.cursor = 0;
            self.show_panel(Panel::Help);
            return;
        }
        if let Some(command) = text.strip_prefix('/') {
            let trimmed = command.trim();
            if trimmed.is_empty() {
                self.note("Type / followed by a command or use ↑↓ to choose");
                self.input = "/".into();
                self.cursor = 1;
                return;
            }
            self.input.clear();
            self.input_editor.reset();
            self.cursor = 0;
            self.slash(command, d);
            return;
        }
        // Some terminal/file-manager combinations paste or drop paths as ordinary
        // key events instead of bracketed paste. Re-run the canonical batch parser
        // at send time so these paths cannot leak into a chat message.
        if let Some(paths) = paths_in(&text) {
            self.input.clear();
            self.input_editor.reset();
            self.cursor = 0;
            self.attach(&paths, d);
            return;
        }
        if self.pending.is_some() || self.questions.is_some() {
            self.note("Answer the active dialog before sending a new prompt");
            return;
        }
        if self.model().is_empty() {
            self.note("Select Models — please choose a model in settings (/settings)");
            return;
        }
        self.refresh_attachment_model(d);
        if self.session.is_none() && self.composition.draft.is_some() {
            if self.composition.promote_pending {
                if self
                    .composition
                    .promote_started
                    .is_some_and(|t| t.elapsed() > std::time::Duration::from_secs(4))
                {
                    self.composition.promote_pending = false;
                    self.composition.promote_started = None;
                } else {
                    // User already sent a second message before the first
                    // promotion ACK returned: queue it cleanly so it ships
                    // as a steer immediately once the new session attaches.
                    if text.is_empty() && self.attached.is_empty() {
                        // The first message already left the composer; there
                        // is nothing here to send. Queueing it anyway would
                        // ship an empty prompt the moment the session
                        // attaches.
                        return;
                    }
                    let composer = self.composer_snapshot();
                    let media = std::mem::take(&mut self.attached);
                    if !text.is_empty()
                        && !text.starts_with('/')
                        && self.prompt_history.last().map(|s| s.as_str()) != Some(&text)
                    {
                        self.prompt_history.push(text.clone());
                    }
                    self.history_index = None;
                    self.history_draft.clear();
                    self.input.clear();
                    self.input_editor.reset();
                    self.cursor = 0;
                    self.scroll = 0;
                    self.scroll_anchor = None;
                    self.glide = None;
                    self.composition.submits.push_back(super::composer::Submit {
                        manual_shell,
                        text,
                        media,
                        composer,
                    });
                    return;
                }
            }
            if !self.sync_composer(d, true) {
                return;
            }
            if let Some(mut draft) = self.composition.draft.clone() {
                draft.composer = self.composer_snapshot();
                draft.composer.text = text;
                self.composition.submitted = Some(draft.composer.clone());
                // The message leaves the composer now, exactly as it does when
                // the session already exists: what was sent lives in
                // `submitted`, so a second Enter finds nothing to send and the
                // same message cannot go out twice (the owner's duplicate
                // turn, 2026-12-24 — a second Enter inside the promotion
                // window queued the very same words and attachments again).
                // The words come back only if the promotion is refused.
                self.history_index = None;
                self.history_draft.clear();
                self.input.clear();
                self.input_editor.reset();
                self.cursor = 0;
                self.scroll = 0;
                self.scroll_anchor = None;
                self.glide = None;
                std::mem::take(&mut self.attached);
                self.composition.promote_pending = true;
                self.composition.promote_started = Some(std::time::Instant::now());
                self.request(d, Awaiting::Promoted, |id| {
                    if manual_shell {
                        Command::DraftShellPromote {
                            id,
                            draft: Box::new(draft),
                        }
                    } else {
                        Command::DraftPromote {
                            id,
                            draft: Box::new(draft),
                        }
                    }
                });
                return;
            }
        }
        if self.session.is_none() {
            return;
        }
        // The message leaves the composer now, whatever the host is still
        // confirming: what is typed next is the next message's. A submit that
        // waited for an edit in flight once kept the composer and sent it
        // whole when the edit landed — the words typed meanwhile glued on.
        let composer = self.composer_snapshot();
        let media = std::mem::take(&mut self.attached);
        if !text.is_empty()
            && !text.starts_with('/')
            && self.prompt_history.last().map(|s| s.as_str()) != Some(&text)
        {
            self.prompt_history.push(text.clone());
        }
        self.history_index = None;
        self.history_draft.clear();
        self.input.clear();
        self.input_editor.reset();
        self.cursor = 0;
        self.scroll = 0;
        self.scroll_anchor = None;
        self.glide = None;
        self.composition.submits.push_back(super::composer::Submit {
            manual_shell,
            text,
            media,
            composer,
        });
        self.send_submits(d);
    }

    /// Send the oldest message once the host holds it. Either the edit ACK
    /// or the host's operation receipt settles the edit; elapsed time alone
    /// never proves that the composer is ready.
    pub(super) fn send_submits(&mut self, d: &mut Driver) {
        if self.composition.submits.is_empty() {
            return;
        }
        let Some(session) = self.session else {
            return;
        };
        if self.composition.ready {
            self.composition.urgent = true;
            self.sync_composer(d, false);
            self.composition.urgent = false;
            if self.composition.flight.is_some() {
                return;
            }
        }
        let Some(super::composer::Submit {
            manual_shell,
            text,
            media,
            composer,
        }) = self.composition.submits.pop_front()
        else {
            return;
        };
        self.composition.submitted = Some(composer);
        let attach: Vec<String> = media.iter().map(|a| a.path.clone()).collect();
        if manual_shell && self.working() {
            self.note("Queued manual command — runs after current step.");
        }
        if manual_shell {
            // A `!` command typed while a turn runs is queued as its own step
            // (Poin 3): `TurnStart` adopts this very block in place and
            // `ToolCall` settles it — no `Block::User`, no duplicate box.
            if self.working() {
                let shell_program = runeengine::tools::terminal::shell(
                    &super::runtime_configuration().text("terminal.shell"),
                );
                let shell = runeengine::shell::ShellInfo::new(&shell_program);
                let block = Block::of(Tool::queued_manual(&text, Some(shell)));
                let steer = super::QueuedSteer {
                    text: text.clone(),
                    manual_shell: true,
                    remote: false,
                    pending_id: None,
                };
                self.push_queued_steer(block, steer);
            }
        } else {
            let block = Block::user_timed(text.clone(), Some(super::term::now_hm()), media.clone());
            // Every message goes the one way: the engine admits it — a turn of its
            // own, or a wait for the work in progress — so it is drawn as waiting
            // until the engine says it has taken it, whatever this window believes
            // about the session being busy.
            let steer = super::QueuedSteer {
                text: text.clone(),
                manual_shell: false,
                remote: false,
                pending_id: None,
            };
            self.push_queued_steer(block, steer);
        }
        let active_branch = self.active_branch.clone();
        self.request(
            d,
            Awaiting::Prompt {
                text: text.clone(),
                media,
            },
            |id| {
                if manual_shell {
                    Command::ShellSubmit {
                        id,
                        session,
                        text,
                        submission: runeengine::platform::new_tree_mark(),
                        branch: Some(active_branch.clone()),
                    }
                } else {
                    Command::PromptSteer {
                        id,
                        session,
                        text,
                        attach,
                        branch: Some(active_branch.clone()),
                    }
                }
            },
        );
    }

    /// How a slash command is used — one table for every place that says so
    /// (audit D8: it was written out three times and had already drifted).
    fn usage_tip(&self, verb: &str) -> &'static str {
        match verb {
            "attach" => "Usage: /attach <path> · specify a file path or drop files",
            "skills" => "Usage: /skills [list|show <id>|install <path>|update <path>|reload]",
            "skill" => "Usage: /skill <id> · inserts @<name> in the composer",
            "mcp" => "Usage: /mcp [list|status|connect <id>|disconnect <id>|add <id> <url|command|json>|import <path>|prompt <id> <name> [json]|…]",
            "detach" if self.attached.is_empty() => "No files currently attached",
            "detach" => "Usage: /detach <number> or /detach all",
            "set" => "Usage: /set key=value (e.g. /set sampling.temperature=0.7)",
            "mode" => "Usage: /mode [ask|auto|full] (e.g. /mode auto)",
            "theme" => "Usage: /theme [violet|cyan|amber] (e.g. /theme cyan)",
            "classifier" => "Usage: /classifier [on|off|model <id|inherit>|reload|status]",
            "session" => "Usage: /session · browse and switch sessions in this workspace",
            "resume" => "Usage: /resume <session_id> (e.g. /resume 426)",
            "compact" => "Usage: /compact · trigger session history compaction",
            "logs" => "Usage: /logs [all|warn|error] · what happened behind the conversation",
            "model" => "Usage: /model [<provider>:<id>|<id>] · select model, or press Enter again to browse list",
            "provider" => "Usage: /provider <name> · specify provider name, or press Enter again to browse list",
            "thinking" => "Usage: /thinking [off|<effort>] · set reasoning effort (or press Alt+T to cycle)",
            _ => "",
        }
    }

    /// Slash commands: the same operations as the shortcuts, for people who
    /// would rather type than remember a keymap.
    pub(crate) fn slash(&mut self, command: &str, d: &mut Driver) {
        let mut words = command.split_whitespace();
        let verb = words.next().unwrap_or("");
        let rest: Vec<&str> = words.collect();
        if self.viewing_sub_agent.is_some() {
            if verb == "back" {
                self.exit_sub_agent_view(false, d);
                return;
            }
            if !SUB_AGENT_ALLOWED_COMMANDS.contains(&verb) && verb != "?" {
                self.sub_agent_readonly_note(&format!("/{verb}"));
                return;
            }
        }
        match verb {
            "skill" => {
                let raw = command.split_whitespace().nth(1).unwrap_or("").trim();
                if raw.is_empty() {
                    self.note("Usage: /skill <id> · inserts @<name> in the composer");
                    return;
                }
                // Skill IDs are `name:<hash>` (or `name:builtin`); the mention
                // shows only the readable name, never the hash suffix.
                let display = raw.split_once(':').map(|(name, _)| name).unwrap_or(raw);
                if display.is_empty()
                    || !display
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                {
                    self.note("Skill id must start with its lowercase skill name.");
                    return;
                }
                // Only a real skill paints blue and injects: when the
                // catalogue is known, refuse a name it does not hold instead
                // of leaving ordinary text in the composer.
                if !self.skill_names.is_empty() && !self.skill_names.contains(display) {
                    self.note(format!(
                        "No skill named '{display}' is available. Run /skills list to see the ones that are."
                    ));
                    return;
                }
                self.input = format!("@{display} ");
                self.cursor = self.input.len();
                self.input_editor.reset();
                self.input_editor.observe(&self.input, self.cursor);
                self.show_panel(Panel::None);
            }
            "skills" | "mcp" => {
                if self.busy {
                    self.note("Wait for the active turn before managing capabilities");
                    return;
                }
                let Some(session) = self.session else {
                    self.note(
                        "Project capabilities are available after the first accepted message.",
                    );
                    return;
                };
                let parsed = runeengine::perm::denylist::tokens(command);
                let rest: Vec<_> = parsed.iter().skip(1).map(String::as_str).collect();
                let request = runeengine::capabilities::manage::Request {
                    group: verb.into(),
                    operation: rest.first().copied().unwrap_or("list").into(),
                    arguments: rest.iter().skip(1).map(|s| s.to_string()).collect(),
                };
                // Running an MCP prompt is an action, not an inspection: issue
                // it directly and let the resulting notice say it was added.
                let direct = request.group == "mcp" && request.operation == "prompt";
                if direct {
                    self.show_panel(Panel::None);
                } else {
                    self.show_panel(Panel::Capabilities);
                    // The read goes to the engine: the spinner is on from
                    // millisecond zero (Poin 4).
                    self.begin_panel_loading("Loading capabilities…");
                }
                self.request(d, Awaiting::Capabilities, |id| Command::CapabilityManage {
                    id,
                    session,
                    request,
                });
            }
            "help" | "?" => self.show_panel(Panel::Help),
            "settings" | "*" => settings::enter(self, settings::Page::Overview, d),
            // With an argument these set; without one they show. Naming the
            // thing you want is faster than cycling to it, and the engine is
            // still the authority on whether it exists.
            "model" => match rest.first().copied() {
                None => settings::enter(self, settings::Page::Models, d),
                Some("config" | "configure" | "setup") => {
                    let target = if rest.len() > 1 {
                        rest[1..].join(" ")
                    } else {
                        self.model().to_string()
                    };
                    let (provider, model) = target
                        .split_once(':')
                        .map(|(p, m)| (p.to_string(), m.to_string()))
                        .unwrap_or_else(|| (self.provider().to_string(), target));
                    settings::enter(self, settings::Page::ModelConfig { provider, model }, d);
                }
                Some(_) => settings::apply(self, "model", &rest.join(" "), d),
            },
            "provider" => match rest.is_empty() {
                true => settings::enter(self, settings::Page::Connections, d),
                false => settings::apply(self, "provider", &rest.join(" "), d),
            },
            "thinking" => match rest.first().copied() {
                None => self.cycle_thinking(d),
                Some("off") => {
                    let mandatory = self.settings["thinking_required"].as_bool() == Some(true);
                    if mandatory {
                        self.note("Thinking is mandatory for this model and cannot be turned off");
                    } else if self.is_suppressed("thinking") && self.is_suppressed("effort") {
                        self.note("Reasoning is not supported by this model or provider");
                    } else {
                        settings::apply(self, "thinking", "false", d);
                        self.settings["settings"]["thinking"] = serde_json::json!(false);
                        self.settings["settings"]["effort"] = serde_json::Value::Null;
                    }
                }
                Some("on") => {
                    let disabled = self.settings["thinking_disabled"].as_bool() == Some(true)
                        || self
                            .lookup_model_info(self.provider(), self.model())
                            .is_some_and(|m| {
                                m.reasoning_support() == Some(false)
                                    || m.reasoning_options
                                        .as_ref()
                                        .is_some_and(|v| !v.iter().any(|e| e != "off"))
                            });
                    if disabled {
                        self.note("Thinking is disabled for this model in Alt+C");
                    } else if self.is_suppressed("thinking") && self.is_suppressed("effort") {
                        self.note("Reasoning is not supported by this model or provider");
                    } else if self.is_suppressed("effort") {
                        settings::apply(self, "thinking", "true", d);
                        self.settings["settings"]["thinking"] = serde_json::json!(true);
                    } else {
                        let choices: Vec<String> = self.settings["knobs"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .find(|k| k["key"] == "effort")
                            .and_then(|k| k["choices"].as_array())
                            .into_iter()
                            .flatten()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect();
                        let levels = choices
                            .iter()
                            .filter(|v| *v != "off")
                            .map(String::as_str)
                            .collect::<Vec<_>>()
                            .join("|");
                        if let Some(first) = (!self.thinking() || self.effort().is_none())
                            .then(|| choices.iter().find(|v| *v != "off").cloned())
                            .flatten()
                        {
                            settings::apply(self, "effort", &first, d);
                        } else {
                            settings::apply(self, "thinking", "true", d);
                            self.settings["settings"]["thinking"] = serde_json::json!(true);
                        }
                        self.note(format!(
                            "Specify an effort level (e.g. /thinking {levels}) or /thinking off; press Alt+T to cycle"
                        ));
                    }
                }
                _ => {
                    let disabled = self.settings["thinking_disabled"].as_bool() == Some(true)
                        || self
                            .lookup_model_info(self.provider(), self.model())
                            .is_some_and(|m| {
                                m.reasoning_support() == Some(false)
                                    || m.reasoning_options
                                        .as_ref()
                                        .is_some_and(|v| !v.iter().any(|e| e != "off"))
                            });
                    if disabled {
                        self.note("Thinking is disabled for this model in Alt+C");
                    } else if self.is_suppressed("effort") {
                        self.note(
                            "Reasoning effort levels are not supported by this model or provider",
                        );
                    } else {
                        let eff = rest.join(" ");
                        settings::apply(self, "effort", &eff, d);
                        self.settings["settings"]["thinking"] = serde_json::json!(true);
                        self.settings["settings"]["effort"] = serde_json::json!(&eff);
                    }
                }
            },
            "classifier" => match rest.first().copied() {
                None | Some("status") => {
                    self.show_classifier_status();
                }
                Some("on" | "enable") => {
                    settings::apply(self, "classifier.enabled", "true", d);
                }
                Some("off" | "disable") => {
                    settings::apply(self, "classifier.enabled", "false", d);
                }
                Some("reload") => {
                    settings::apply(self, "classifier.reload", "true", d);
                }
                Some("model") => {
                    let arg = rest[1..].join(" ").trim().to_string();
                    if arg.is_empty()
                        || matches!(arg.as_str(), "inherit" | "reset" | "default" | "none")
                    {
                        settings::apply(self, "classifier.model", "", d);
                    } else if arg.starts_with('{') {
                        settings::apply(self, "classifier.model", &arg, d);
                    } else if let Some((p, m)) = arg.split_once('/') {
                        let formatted =
                            format!("{{ provider = \"{}\", id = \"{}\" }}", p.trim(), m.trim());
                        settings::apply(self, "classifier.model", &formatted, d);
                    } else {
                        let provider = self.provider();
                        let provider = if provider.is_empty() {
                            "anthropic"
                        } else {
                            provider
                        };
                        let formatted =
                            format!("{{ provider = \"{}\", id = \"{}\" }}", provider, arg);
                        settings::apply(self, "classifier.model", &formatted, d);
                    }
                }
                _ => {
                    self.note(self.usage_tip("classifier"));
                }
            },
            "panel" | "detail" => {
                self.set_sidebar(!self.sidebar);
                let min_cols =
                    super::runtime_configuration().number("ui.split_min_columns") as usize;
                let cols = super::term::cols();
                if self.sidebar {
                    if cols < min_cols {
                        self.note(format!(
                            "Session panel is on, but hidden (terminal is {cols} cols, needs {min_cols}+)"
                        ));
                    } else {
                        self.note("Session panel shown");
                    }
                } else {
                    self.note("Session panel hidden");
                }
            }
            "attach" => match rest.is_empty() {
                true => {
                    self.note(self.usage_tip("attach"));
                    self.input = "/attach ".into();
                    self.cursor = self.input.len();
                }
                false => {
                    let raw = command
                        .split_once(char::is_whitespace)
                        .map(|(_, p)| p.trim())
                        .unwrap_or("");
                    let base_dir = resolve_base_dir(
                        (!self.project.is_empty()).then_some(self.project.as_str()),
                    );
                    let paths = paths_in_in(raw, Some(&base_dir))
                        .unwrap_or_else(|| vec![resolve_path_arg(raw, &base_dir)]);
                    self.attach(&paths, d);
                }
            },
            "detach" => match rest.as_slice() {
                ["all"] => {
                    self.attached.clear();
                    self.note("All attachments removed");
                }
                [number]
                    if number
                        .parse::<usize>()
                        .ok()
                        .is_some_and(|n| n > 0 && n <= self.attached.len()) =>
                {
                    let file = self.attached.remove(number.parse::<usize>().unwrap() - 1);
                    self.note(format!("{} detached", file.name));
                }
                _ => {
                    if self.attached.is_empty() {
                        self.note("No files currently attached");
                    } else {
                        self.note(format!(
                            "Attached: {} file(s) · Use /detach <number> or /detach all",
                            self.attached.len()
                        ));
                    }
                    self.input = "/detach ".into();
                    self.cursor = self.input.len();
                }
            },
            "verbose" => {
                self.verbose = !self.verbose;
                self.transcript_dirty = true;
                let state = if self.verbose { "expanded" } else { "folded" };
                self.note(format!(
                    "Verbose mode {}: tool steps stay {state}",
                    if self.verbose { "on" } else { "off" }
                ));
            }
            "mode" => match rest.first().copied() {
                Some("ask") => self.set_mode("ask", d),
                Some("auto") => self.set_mode("auto", d),
                Some("full") => self.set_mode("full", d),
                Some(other) => {
                    self.note(format!(
                        "Unknown mode '{other}'. Choose: ask, auto, or full"
                    ));
                }
                None => self.cycle_mode(d),
            },
            "session" => {
                let project = self.project.clone();
                self.show_panel(Panel::None);
                // Never replace a running full-screen transition (an update, a
                // reconnect) with the session list's own indicator; the list
                // still loads and opens underneath it.
                if !self.transition.as_ref().is_some_and(|t| !t.is_panel) {
                    self.begin_transition(Self::SESSIONS_LOADING, std::time::Duration::ZERO);
                }
                self.request(d, Awaiting::Sessions, |id| Command::SessionList {
                    id,
                    project: Some(project),
                });
            }
            "resume" => {
                let target = rest
                    .first()
                    .and_then(|s| s.trim_start_matches('#').parse::<i64>().ok());
                let Some(target_session) = target else {
                    self.note(self.usage_tip("resume"));
                    self.input = "/resume ".into();
                    self.cursor = self.input.len();
                    return;
                };
                if target_session <= 0 {
                    self.note("Usage: /resume <positive session_id> [-branch <branch_id>]");
                    return;
                }
                let branch = match rest.get(1..) {
                    None | Some([]) => None,
                    Some([flag, id])
                        if matches!(*flag, "-branch" | "--branch") && !id.trim().is_empty() =>
                    {
                        Some((*id).trim().to_string())
                    }
                    _ => {
                        self.note("Usage: /resume <session_id> [-branch <branch_id>]");
                        return;
                    }
                };
                if Some(target_session) == self.session
                    && branch
                        .as_deref()
                        .is_none_or(|b| b == self.active_branch.as_str())
                {
                    self.note(format!("Already in session #{target_session}"));
                    return;
                }
                self.pending_session_switch = Some((target_session, branch));
            }
            "rewind" => {
                if self.panel == Panel::Rewind {
                    self.show_panel(Panel::None);
                    return;
                }
                super::rewind::open(self, d);
            }
            "logs" => {
                use runeengine::proto::LogLevel;
                let floor = match rest.first().copied() {
                    None | Some("all") => LogLevel::Info,
                    Some("warn" | "warnings") => LogLevel::Warn,
                    Some("error" | "errors") => LogLevel::Error,
                    Some(_) => {
                        self.note(self.usage_tip("logs"));
                        return;
                    }
                };
                // Like ctrl+t: the same command closes what it opened.
                if self.panel == Panel::Logs && rest.is_empty() {
                    self.show_panel(Panel::None);
                    return;
                }
                self.open_logs(d, floor);
            }
            "shells" => {
                if self.panel == Panel::Shells {
                    self.show_panel(Panel::None);
                    return;
                }
                self.open_shells(d);
            }
            "sub-agent" | "subagent" | "sub-agents" => {
                if self.panel == Panel::SubAgents {
                    self.show_panel(Panel::None);
                    return;
                }
                self.open_sub_agents(d);
            }
            "draft" | "drafts" => {
                self.toggle_drafts(d);
            }
            "context" => {
                // Like /logs: the same command closes what it opened.
                if self.panel == Panel::Context {
                    self.show_panel(Panel::None);
                    return;
                }
                self.open_context(d);
            }
            "undo" => {
                if self.panel == Panel::Undo {
                    self.show_panel(Panel::None);
                    return;
                }
                self.open_undo(d);
            }
            "redo" => {
                if self.panel == Panel::Redo {
                    self.show_panel(Panel::None);
                    return;
                }
                self.open_redo(d);
            }
            "compact" => {
                let Some(session) = self.session else {
                    self.note("An unsent draft has no conversation history to compact.");
                    return;
                };
                self.note(if self.busy {
                    // The engine starts it alongside the running step when it
                    // can, and otherwise completes it at the step boundary —
                    // say both, so the line matches either answer (Poin 13).
                    "Compaction requested: it runs in parallel with the current step, or completes at its boundary…"
                } else {
                    "Compacting session history…"
                });
                self.request(d, Awaiting::Compact, |id| Command::SessionCompact {
                    id,
                    session,
                });
            }
            "new" => {
                if self.session.is_none() {
                    self.note("Already in a project draft");
                    return;
                }
                if !self.sync_composer(d, true) {
                    return;
                }
                self.note("Starting project draft…");
                let project = self.project.clone();
                self.request(d, Awaiting::NewSession, |id| Command::DraftOpen {
                    id,
                    project,
                    token: None,
                });
            }
            "set" => {
                let pair = rest.join(" ");
                match pair.split_once('=') {
                    Some((k, v)) => {
                        let k = k.trim();
                        let v = v.trim();
                        settings::apply(self, k, v, d)
                    }
                    None => {
                        self.note(self.usage_tip("set"));
                        self.input = "/set ".into();
                        self.cursor = self.input.len();
                    }
                }
            }
            "theme" => match rest.first().copied() {
                None => {
                    let next = self.theme.next();
                    self.set_theme(next);
                    self.note(format!(
                        "Theme: {} (options: violet, cyan, amber)",
                        next.label()
                    ));
                }
                Some("prev" | "previous" | "back") => {
                    let prev = self.theme.prev();
                    self.set_theme(prev);
                    self.note(format!(
                        "Theme: {} (options: violet, cyan, amber)",
                        prev.label()
                    ));
                }
                Some(name) => match super::theme::ThemeMode::parse(name) {
                    Some(m) => {
                        self.set_theme(m);
                        self.note(format!("Theme: {}", m.label()));
                    }
                    None => {
                        self.note("unknown theme: choose violet, cyan, or amber");
                    }
                },
            },
            "quit" | "exit" => self.quit = true,
            other => self.note(format!("Unknown command: /{other} — try /help")),
        }
    }

    /// Cycle thinking state across all supported effort levels or toggle if effort not supported.
    pub fn cycle_thinking(&mut self, _d: &mut Driver) {
        if self.is_suppressed("thinking") && self.is_suppressed("effort") {
            self.note("Thinking is not supported by the active model or provider.");
            return;
        }
        let thinking_disabled = self.settings["thinking_disabled"].as_bool() == Some(true)
            || self
                .lookup_model_info(self.provider(), self.model())
                .is_some_and(|m| {
                    m.reasoning_support() == Some(false)
                        || m.reasoning_options
                            .as_ref()
                            .is_some_and(|v| !v.iter().any(|e| e != "off"))
                });
        if thinking_disabled {
            self.note("Thinking is disabled for this model in Alt+C.");
            return;
        }
        let effort_suppressed = self.is_suppressed("effort");
        let thinking_required = self.settings["thinking_required"].as_bool() == Some(true);
        let raw_choices: Vec<String> = self.settings["knobs"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|k| k["key"].as_str() == Some("effort"))
            .and_then(|k| k["choices"].as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        let real_effort_count = raw_choices
            .iter()
            .filter(|s| *s != "off" && *s != "none" && *s != "disabled")
            .count();
        if effort_suppressed || raw_choices.is_empty() || real_effort_count == 0 {
            if self.thinking() {
                if thinking_required {
                    self.note("Thinking is mandatory for this model and cannot be turned off.");
                    return;
                }
                settings::schedule_apply(self, "thinking", "false");
            } else {
                settings::schedule_apply(self, "thinking", "true");
            }
            return;
        }

        let choices = raw_choices;

        let curr = self.effort_choice(&choices);

        let at = choices
            .iter()
            .position(|c| c.eq_ignore_ascii_case(&curr))
            .unwrap_or(0);
        let next_idx = (at + 1) % choices.len();
        let next_val = &choices[next_idx];

        let val = if next_val.eq_ignore_ascii_case("off") {
            "off"
        } else {
            next_val.as_str()
        };
        settings::schedule_apply(self, "effort", val);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::test_driver;
    use std::time::Instant;

    /// The owner reports a 30-50ms per-keystroke delay. This probe types 20
    /// characters through the real engine and asserts the whole batch stays
    /// well under interactive latency: any single keystroke above ~15ms means
    /// something on the path is touching disk or the lock.
    #[test]
    fn typing_twenty_characters_stays_under_interactive_latency() {
        let mut d = test_driver("typing-latency");
        let mut app = App::for_test();
        app.composition.ready = true;
        let started = Instant::now();
        for _ in 0..20 {
            app.on_key(Key::Char('a'), &mut d);
        }
        let per_key = started.elapsed().as_secs_f64() * 1000.0 / 20.0;
        eprintln!("per-keystroke: {per_key:.3}ms");
        assert_eq!(app.input, "a".repeat(20));
        assert!(
            per_key < 15.0,
            "typing took {per_key:.2}ms per key — above interactive latency"
        );
    }

    /// Build the real ask-user modal the way the engine sends it — not a
    /// hand-made fixture, so the test drives the screen the user actually gets.
    fn ask(app: &mut App, questions: serde_json::Value) {
        app.on_event(runeengine::Event::QuestionsRequest {
            session: app.session.unwrap(),
            id: "tool1".into(),
            req: "p1".into(),
            action: "Preferences".into(),
            questions: serde_json::from_value(questions).unwrap(),
        });
    }

    /// While the ask-user modal is up, the conversation behind it must stay
    /// reachable: the question is *about* that conversation.
    ///
    /// The old dispatch handed the modal **every** key and returned, so a
    /// question that needed the chat re-read could not be answered without
    /// cancelling it first.
    #[test]
    fn the_transcript_scrolls_while_the_question_modal_is_up() {
        let mut d = test_driver("questions-scroll");
        let mut app = App::for_test();
        for i in 0..60 {
            app.blocks.push(Block::Text {
                text: format!("line {i} of the conversation"),
            });
        }
        ask(
            &mut app,
            serde_json::json!([{
                "id": "q", "title": "Pick one", "question": "Which one?", "type": "single",
                "options": [
                    { "id": "a", "label": "Alpha", "description": "the first one" },
                    { "id": "b", "label": "Beta", "description": "the second one" },
                ]
            }]),
        );
        // One real frame, so the modal learns its own geometry and the
        // transcript has scrolled rows to move through.
        let _ = crate::ui::draw::compose_for_test(&mut app, 32, 100);
        assert!(
            app.questions.as_ref().is_some_and(|q| !q.overflows()),
            "this fixture must fit, or the test is about the other branch"
        );

        let before = app.scroll;
        app.on_key(Key::PageUp, &mut d);
        assert!(
            app.scroll > before,
            "PageUp did not scroll the transcript: {before} -> {}",
            app.scroll
        );
        let up = app.scroll;

        app.on_key(Key::PageDown, &mut d);
        assert!(
            app.scroll < up,
            "PageDown did not scroll back: {up} -> {}",
            app.scroll
        );

        // Scrolling is not a way out of the question.
        assert!(app.questions.is_some());
        d.engine.shutdown();
    }

    #[test]
    fn ctrl_g_toggles_settings_from_questions_modal_and_restores_it() {
        let mut d = test_driver("questions-ctrl-g");
        let mut app = App::for_test();
        ask(
            &mut app,
            serde_json::json!([{
                "id": "q", "title": "Pick one", "question": "Which one?", "type": "single",
                "options": [
                    { "id": "a", "label": "Alpha", "description": "the first one" },
                    { "id": "b", "label": "Beta", "description": "the second one" },
                ]
            }]),
        );
        assert!(app.questions.is_some());
        assert_eq!(app.panel, Panel::None);

        // Press Ctrl+G while questions modal is up: opens Settings
        app.on_key(Key::Ctrl('g'), &mut d);
        assert_eq!(app.panel, Panel::Settings);
        assert!(app.questions.is_some());

        // Press Esc in Settings: closes Settings, restores view without losing questions modal
        app.on_key(Key::Esc, &mut d);
        assert_eq!(app.panel, Panel::None);
        assert!(app.questions.is_some());

        d.engine.shutdown();
    }

    #[test]
    fn ctrl_g_toggles_settings_from_permission_card_and_restores_it() {
        let mut d = test_driver("permission-ctrl-g");
        let mut app = App::for_test();
        app.on_event(runeengine::Event::PermissionRequest {
            session: app.session.unwrap(),
            tool: "delete_file".into(),
            req: "req-1".into(),
            preview: "delete file".into(),
            remember_as: None,
            reach: vec![],
            local_services: false,
            full_access: false,
            reason: None,
            action: "delete".into(),
        });
        assert!(app.pending.is_some());
        assert_eq!(app.panel, Panel::None);

        // Press Ctrl+G while permission card is up: opens Settings
        app.on_key(Key::Ctrl('g'), &mut d);
        assert_eq!(app.panel, Panel::Settings);
        assert!(app.pending.is_some());

        // Press Esc in Settings: closes Settings, restores view with permission card intact
        app.on_key(Key::Esc, &mut d);
        assert_eq!(app.panel, Panel::None);
        assert!(app.pending.is_some());

        d.engine.shutdown();
    }

    #[test]
    fn new_session_while_busy_cancels_active_turn() {
        let mut d = test_driver("new-cancels-busy");
        let mut app = App::for_test();
        app.busy = true;
        app.input = "/new".into();
        app.on_key(Key::Enter, &mut d);
        assert!(app
            .awaiting
            .values()
            .any(|a| matches!(a, Awaiting::NewSession)));
        d.engine.shutdown();
    }

    /// The wheel behaves the same way: it moves the transcript when the modal
    /// has nothing of its own to scroll.
    #[test]
    fn the_wheel_scrolls_the_transcript_behind_a_short_modal() {
        use crate::ui::input::{Click, Mouse};
        let mut d = test_driver("questions-wheel");
        let mut app = App::for_test();
        for i in 0..60 {
            app.blocks.push(Block::Text {
                text: format!("line {i}"),
            });
        }
        ask(
            &mut app,
            serde_json::json!([{
                "id": "q", "title": "Pick one", "question": "Which one?", "type": "single",
                "options": [
                    { "id": "a", "label": "Alpha", "description": "the first one" },
                    { "id": "b", "label": "Beta", "description": "the second one" },
                ]
            }]),
        );
        let _ = crate::ui::draw::compose_for_test(&mut app, 24, 100);
        let before = app.scroll;
        app.on_key(
            Key::Mouse(Mouse {
                kind: Click::WheelUp,
                row: 5,
                col: 5,
                modifiers: crate::ui::input::Modifiers::NONE,
            }),
            &mut d,
        );
        assert!(
            app.scroll > before,
            "the wheel did not reach the transcript"
        );
        app.on_key(
            Key::Mouse(Mouse {
                kind: Click::WheelDown,
                row: 5,
                col: 5,
                modifiers: crate::ui::input::Modifiers::NONE,
            }),
            &mut d,
        );
        assert_eq!(
            app.scroll, before,
            "the wheel came back to where it started"
        );
        d.engine.shutdown();
    }

    /// The rule the whole side-panel scroll hangs on: **the wheel acts on
    /// the thing under the pointer; a thing that scrolls owns the whole
    /// gesture, spent ends included.**
    ///
    /// Three cases, and the third is the one that is easy to get wrong.
    #[test]
    fn the_wheel_follows_the_pointer_and_a_spent_plan_swallows_the_wheel() {
        use crate::ui::input::{Click, Mouse};
        let mut d = test_driver("wheel-routing");
        let mut app = App::for_test();
        app.sidebar = true;
        app.tasks = (0..30)
            .map(|n| serde_json::json!({ "text": format!("step {n}"), "status": "todo" }))
            .collect();
        // One real frame, so the panel publishes its column and its range.
        let _ = crate::ui::draw::compose_for_test(&mut app, 24, 120);
        // The routing is under test, not the length of the transcript: give it
        // a long one to scroll.
        app.drawn_rows = 400;
        let (first, last) = app.sidebar_cols.expect("the split is on at 120 columns");
        let inside = first + 1;
        let outside = first - 1;
        assert!(inside <= last);
        let max = app.plan_max;
        assert!(max > 0, "a 30-item plan in 24 rows must be scrollable");

        // 1. Over the plan, and the plan can go up: the plan moves, the chat does not.
        app.plan_scroll = max;
        let chat = app.scroll;
        app.on_key(
            Key::Mouse(Mouse {
                kind: Click::WheelUp,
                row: 5,
                col: inside,
                modifiers: crate::ui::input::Modifiers::NONE,
            }),
            &mut d,
        );
        assert!(
            app.plan_scroll < max,
            "the wheel over the plan did not scroll it"
        );
        assert_eq!(app.scroll, chat, "the transcript moved as well");

        // 2. Over the transcript: the chat moves and the plan does not.
        let plan = app.plan_scroll;
        app.on_key(
            Key::Mouse(Mouse {
                kind: Click::WheelUp,
                row: 5,
                col: outside,
                modifiers: crate::ui::input::Modifiers::NONE,
            }),
            &mut d,
        );
        assert_eq!(
            app.plan_scroll, plan,
            "the wheel over the chat scrolled the plan"
        );
        assert!(app.scroll > chat, "the wheel over the chat did nothing");

        // 3. Over the plan at the very top: the plan cannot move, and the
        // wheel dies there. The chat beside it must not stir — the owner's
        // rule of 27 Sep: once the plan scrolls, a wheel addressed to the
        // panel never reaches the transcript, ends included. A spent wheel is
        // a silent wheel, not a stray hand on the reader's chat.
        app.plan_scroll = 0;
        let chat = app.scroll;
        app.on_key(
            Key::Mouse(Mouse {
                kind: Click::WheelUp,
                row: 5,
                col: inside,
                modifiers: crate::ui::input::Modifiers::NONE,
            }),
            &mut d,
        );
        assert_eq!(app.plan_scroll, 0, "the plan scrolled past its own top");
        assert_eq!(
            app.scroll, chat,
            "a spent plan dragged the transcript along"
        );

        // 4. The same rule at the bottom: spent downward, the wheel dies
        // there too. "Mentok" is not a direction the panel can hand off.
        app.plan_scroll = max;
        let chat = app.scroll;
        app.on_key(
            Key::Mouse(Mouse {
                kind: Click::WheelDown,
                row: 5,
                col: inside,
                modifiers: crate::ui::input::Modifiers::NONE,
            }),
            &mut d,
        );
        assert_eq!(app.plan_scroll, max, "the plan scrolled past its own end");
        assert_eq!(
            app.scroll, chat,
            "a spent plan dragged the transcript along"
        );
        d.engine.shutdown();
    }

    #[test]
    fn submit_preserves_side_panel_scroll_position() {
        let mut d = test_driver("submit-plan-scroll");
        let mut app = App::for_test();
        app.session = Some(1);
        app.sidebar = true;
        app.tasks = (1..=30)
            .map(|i| serde_json::json!({"position": i, "text": format!("task {i}"), "status": "todo"}))
            .collect();
        let _ = crate::ui::draw::compose_for_test(&mut app, 24, 120);

        // User scrolled the side panel to view task at scroll position 5
        app.plan_scroll = 5;
        app.input = "analyze this".into();
        app.cursor = app.input.len();

        // Submitting prompt must NOT yank the side panel to the end
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(
            app.plan_scroll, 5,
            "submitting a prompt must preserve the user's side panel scroll position"
        );
        d.engine.shutdown();
    }

    /// A plan that fits entirely must leave the wheel to the transcript: a panel
    /// with nothing to hide has nothing to do with the gesture.
    #[test]
    fn a_plan_that_fits_never_takes_the_wheel() {
        use crate::ui::input::{Click, Mouse};
        let mut d = test_driver("wheel-fits");
        let mut app = App::for_test();
        app.sidebar = true;
        app.tasks = vec![serde_json::json!({ "text": "one", "status": "todo" })];
        let _ = crate::ui::draw::compose_for_test(&mut app, 24, 120);
        // The routing is under test, not the length of the transcript: give it
        // a long one to scroll.
        app.drawn_rows = 400;
        let (first, _) = app.sidebar_cols.expect("the split is on at 120 columns");
        assert_eq!(app.plan_max, 0);
        let chat = app.scroll;
        app.on_key(
            Key::Mouse(Mouse {
                kind: Click::WheelUp,
                row: 5,
                col: first + 1,
                modifiers: crate::ui::input::Modifiers::NONE,
            }),
            &mut d,
        );
        assert_eq!(app.plan_scroll, 0);
        assert!(
            app.scroll > chat,
            "a plan that fits stole the transcript's wheel"
        );
        // Both directions: the chat the pointer stands over — beside a panel
        // with nothing to hide — scrolls up and down alike.
        let after_up = app.scroll;
        app.on_key(
            Key::Mouse(Mouse {
                kind: Click::WheelDown,
                row: 5,
                col: first + 1,
                modifiers: crate::ui::input::Modifiers::NONE,
            }),
            &mut d,
        );
        assert_eq!(app.plan_scroll, 0);
        assert!(
            app.scroll < after_up,
            "a fitting plan blocked the transcript's wheel on the way down"
        );
        d.engine.shutdown();
    }

    /// Esc does not close the side panel; toggling the side panel on and off is
    /// handled exclusively via Ctrl+O (or /panel).
    #[test]
    fn escape_preserves_side_panel_and_ctrl_o_toggles_it() {
        let mut d = test_driver("esc-sidebar");
        let mut app = App::for_test();
        app.sidebar = true;
        app.resync = false;
        app.on_key(Key::Esc, &mut d);
        assert!(app.sidebar, "Esc must not close the side panel");
        assert!(
            !app.resync,
            "Esc does not repaint/hide sidebar when panel is Panel::None"
        );

        // Ctrl+O toggles the side panel off:
        app.on_key(Key::Ctrl('o'), &mut d);
        assert!(!app.sidebar, "Ctrl+O toggles the side panel off");
        assert!(app.resync, "set_sidebar repaints the whole screen");

        // Ctrl+O toggles the side panel on:
        app.resync = false;
        app.on_key(Key::Ctrl('o'), &mut d);
        assert!(app.sidebar, "Ctrl+O toggles the side panel on");
        assert!(app.resync, "set_sidebar repaints the whole screen");
        d.engine.shutdown();
    }

    /// With the split off there is no panel on screen, so the wheel is the
    /// transcript's and a hidden plan is not scrolled.
    #[test]
    fn no_split_means_no_panel_to_scroll() {
        use crate::ui::input::{Click, Mouse};
        let mut d = test_driver("wheel-nosplit");
        let mut app = App::for_test();
        app.sidebar = false;
        app.tasks = (0..30)
            .map(|n| serde_json::json!({ "text": format!("step {n}"), "status": "todo" }))
            .collect();
        let _ = crate::ui::draw::compose_for_test(&mut app, 24, 120);
        // The routing is under test, not the length of the transcript: give it
        // a long one to scroll.
        app.drawn_rows = 400;
        assert!(app.sidebar_cols.is_none());
        let chat = app.scroll;
        app.on_key(
            Key::Mouse(Mouse {
                kind: Click::WheelUp,
                row: 5,
                col: 5,
                modifiers: crate::ui::input::Modifiers::NONE,
            }),
            &mut d,
        );
        assert!(
            app.scroll > chat,
            "with no split the wheel must still scroll the transcript"
        );
        d.engine.shutdown();
    }

    /// A modal whose list is taller than the room it was given keeps the page
    /// keys and the wheel for itself — a list that scrolls away from its own
    /// cursor is a list the user has to chase.
    #[test]
    fn a_modal_that_does_not_fit_keeps_its_own_scrolling() {
        let mut app = App::for_test();
        ask(
            &mut app,
            serde_json::json!([
                { "id": "q0", "title": "Q0", "question": "Which?", "type": "single",
                  "options": (0..4).map(|o| serde_json::json!({ "id": format!("o{o}"), "label": format!("Option {o}"), "description": "a description long enough to take a row" })).collect::<Vec<_>>() },
                { "id": "q1", "title": "Q1", "question": "Which?", "type": "single",
                  "options": (0..4).map(|o| serde_json::json!({ "id": format!("o{o}"), "label": format!("Option {o}"), "description": "a description long enough to take a row" })).collect::<Vec<_>>() },
            ]),
        );
        // A short terminal: the body cannot fit.
        let _ = crate::ui::draw::compose_for_test(&mut app, 12, 100);
        assert!(
            app.questions.as_ref().is_some_and(|q| q.overflows()),
            "the fixture must actually overflow, or it tests the wrong branch"
        );
    }

    /// The composer speaks one newline, and a paste arrives speaking whichever
    /// convention its source used. `\r\n` is one break — not two — and a bare
    /// `\r` is a break rather than noise. Before this the renderer dropped `\r`
    /// with nothing put in its place, which is exactly how a copied multi-line
    /// block collapsed onto one line with its whole structure gone.
    #[test]
    fn a_paste_keeps_its_line_structure_whatever_it_arrived_as() {
        for (name, pasted, expected) in [
            ("unix", "a\nb\nc", "a\nb\nc"),
            ("windows", "a\r\nb\r\nc", "a\nb\nc"),
            ("classic mac", "a\rb\rc", "a\nb\nc"),
            ("trailing break", "a\n\nb\n", "a\n\nb\n"),
            ("no break at all", "one long line", "one long line"),
        ] {
            let mut d = test_driver("paste-lines");
            let mut app = App::for_test();
            app.on_key(Key::Paste(pasted.into()), &mut d);
            assert_eq!(
                app.input, expected,
                "{name}: the paste was normalised wrong"
            );
            assert_eq!(
                app.cursor,
                expected.len(),
                "{name}: the caret lost the text"
            );
            d.engine.shutdown();
        }
    }

    /// A paste of a real multi-line block arrives in the composer as that block,
    /// and the model is sent the same bytes the user saw — not a flattened line.
    #[test]
    fn a_multiline_paste_reaches_the_model_with_its_formatting_intact() {
        let mut d = test_driver("paste-format");
        let mut app = App::for_test();
        app.on_key(
            Key::Paste("## Title\n\n- one\n- two\n\n```rs\nfn main() {}\n```\n".into()),
            &mut d,
        );
        let sent = app.input.clone();
        assert!(
            sent.contains("\n\n- one\n- two\n"),
            "structure was lost: {sent:?}"
        );
        assert!(
            sent.contains("```rs\nfn main() {}\n```"),
            "a fenced block was flattened: {sent:?}"
        );
        assert!(!sent.contains('\r'), "a carriage return reached the prompt");
        d.engine.shutdown();
    }

    /// `↑` walks the composer by **what is drawn**, one wrapped row at a time.
    ///
    /// The old version moved by `\n` alone, so a long line that the composer had
    /// wrapped across several rows was one row to the keyboard: `↑` skipped the
    /// rows the reader was looking at. The rows here are the renderer's own.
    #[test]
    fn up_and_down_walk_the_rows_the_composer_actually_drew() {
        let mut app = App::for_test();
        // A single logical line, wrapped by the composer at ten columns. Only
        // the renderer knows where those breaks fell.
        app.composer_width = 10;
        app.input = "aaaa bbbb cccc dddd".into();
        let rows = super::super::draw::compose_rows(&app.input, app.composer_width);
        assert!(rows.len() > 1, "the fixture must actually wrap: {rows:?}");

        // Start at the end of the last drawn row and walk up one row at a time.
        app.cursor = app.input.len();
        let last = rows.len() - 1;
        app.cursor = cursor_up(&app.input, app.cursor, app.composer_width).expect("a row above");
        let landed = rows
            .iter()
            .rposition(|(start, _)| *start <= app.cursor)
            .expect("the caret is on a row");
        assert_eq!(landed, last - 1, "↑ moved by more than one drawn row");

        // And back down returns to the row it came from.
        app.cursor = cursor_down(&app.input, app.cursor, app.composer_width).expect("a row below");
        let landed = rows
            .iter()
            .rposition(|(start, _)| *start <= app.cursor)
            .expect("the caret is on a row");
        assert_eq!(landed, last, "↓ did not come back to the row it left");
    }

    /// On the top drawn row `↑` reports "no row above", which is the caller's
    /// cue to fall through to prompt history instead — the same contract the
    /// old, newline-only version had for a one-line draft.
    #[test]
    fn a_long_composer_keeps_its_viewport_until_the_caret_crosses_an_edge() {
        let mut app = App::for_test();
        app.input = (0..20)
            .map(|n| format!("row {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.cursor = app.input.len();
        let _ = super::super::draw::compose_for_test(&mut app, 14, 80);
        let bottom = app.composer_first_row;
        app.on_key(Key::Up, &mut test_driver("composer-viewport"));
        let _ = super::super::draw::compose_for_test(&mut app, 14, 80);
        assert_eq!(
            app.composer_first_row, bottom,
            "caret still visible must not scroll composer"
        );
        for _ in 0..8 {
            app.on_key(Key::Up, &mut test_driver("composer-viewport"));
        }
        let _ = super::super::draw::compose_for_test(&mut app, 14, 80);
        assert!(
            app.composer_first_row < bottom,
            "composer must scroll only once caret crosses its top edge"
        );
    }

    #[test]
    fn caret_keyboard_motion_uses_source_offsets_and_the_current_visual_column() {
        let text = "a\tb\n123456";
        assert_eq!(cursor_down(text, 3, 80), Some(text.len()));
        assert_eq!(cursor_up(text, text.len(), 80), Some(3));
        let text = "abcdefghijklmno";
        // The third wrapped row's column 2 is the second row's column 2,
        // not the logical line's column 12 clamped to its end.
        assert_eq!(cursor_up(text, 12, 5), Some(7));
        assert_eq!(cursor_down(text, 7, 5), Some(12));
    }

    #[test]
    fn up_leaves_the_top_row_to_prompt_history() {
        assert_eq!(cursor_up("one line only", 5, 80), None);
        assert_eq!(cursor_up("a\nb", 0, 80), None);
        assert_eq!(cursor_down("a\nb", 3, 80), None);
    }

    /// Type a run of keys into a screen, the way a person would.
    fn press(app: &mut App, d: &mut Driver, keys: &[Key]) {
        for key in keys {
            app.on_key(key.clone(), d);
        }
    }

    fn typed(text: &str) -> Vec<Key> {
        text.chars().map(Key::Char).collect()
    }

    fn mouse_click(app: &mut App, d: &mut Driver, row: u16, col: u16) {
        use crate::ui::input::{Click, Modifiers, Mouse};
        for kind in [Click::Press, Click::Release] {
            app.on_key(
                Key::Mouse(Mouse {
                    kind,
                    row,
                    col,
                    modifiers: Modifiers::NONE,
                }),
                d,
            );
        }
    }

    #[test]
    fn settings_mouse_routes_clicks_to_cards_tabs_back_and_editor_buttons() {
        use crate::ui::{
            draw::{self, Hit},
            settings::{Page, Target},
        };
        let mut app = App::for_test();
        let mut d = test_driver("settings-click-routing");
        app.panel = Panel::Settings;
        let frame = draw::compose_for_test(&mut app, 34, 120);
        let card = app
            .hits
            .iter()
            .position(|hit| matches!(hit, Hit::Settings(Target::Cards { .. } | Target::Row(_))))
            .unwrap();
        assert!(!ansi::plain(&frame[card]).is_empty());
        mouse_click(&mut app, &mut d, card as u16 + 1, 8);
        assert_ne!(app.preferences.location.page, Page::Overview);
        let _ = draw::compose_for_test(&mut app, 34, 120);
        let back = app
            .hits
            .iter()
            .position(|hit| *hit == Hit::Settings(Target::Back))
            .unwrap();
        mouse_click(&mut app, &mut d, back as u16 + 1, 4);
        assert_eq!(app.preferences.location.page, Page::Overview);
        let frame = draw::compose_for_test(&mut app, 34, 120);
        let tab = app
            .hits
            .iter()
            .position(|hit| matches!(hit, Hit::Settings(Target::Tabs { .. })))
            .unwrap();
        let col = ansi::plain(&frame[tab]).find("Tools").unwrap() as u16 + 1;
        mouse_click(&mut app, &mut d, tab as u16 + 1, col);
        assert_eq!(app.preferences.location.page, Page::Tools);
        let rows = settings::rows(&app);
        let edit = rows
            .iter()
            .position(|row| matches!(row.kind, settings::Kind::Edit(_)))
            .unwrap();
        settings::open(&mut app, &rows[edit], &mut d);
        assert!(app.preferences.editor.is_some());
        let _ = draw::compose_for_test(&mut app, 34, 120);
        let cancel = app
            .hits
            .iter()
            .position(|hit| *hit == Hit::Settings(Target::Cancel))
            .unwrap();
        mouse_click(&mut app, &mut d, cancel as u16 + 1, 8);
        assert!(app.preferences.editor.is_none());
        let _ = draw::compose_for_test(&mut app, 34, 120);
        let back = app
            .hits
            .iter()
            .position(|hit| *hit == Hit::Settings(Target::Back))
            .unwrap();
        mouse_click(&mut app, &mut d, back as u16 + 1, 4);
        assert_eq!(app.preferences.location.page, Page::Overview);
        // A real drag over content selects rather than opening a control.
        let _ = draw::compose_for_test(&mut app, 34, 120);
        let card = app
            .hits
            .iter()
            .enumerate()
            .position(|(index, hit)| {
                matches!(hit, Hit::Settings(Target::Cards { .. } | Target::Row(_)))
                    && !app.selection_rows[index].spans.is_empty()
                    && !app.selection_rows[index]
                        .text
                        .trim_matches(['│', ' '])
                        .is_empty()
            })
            .unwrap();
        use crate::ui::input::{Click, Modifiers, Mouse};
        for (kind, col) in [(Click::Press, 8), (Click::Drag, 30), (Click::Release, 30)] {
            app.on_key(
                Key::Mouse(Mouse {
                    kind,
                    row: card as u16 + 1,
                    col,
                    modifiers: Modifiers::NONE,
                }),
                &mut d,
            );
        }
        assert_eq!(app.preferences.location.page, Page::Overview);
        assert!(app
            .status
            .as_deref()
            .is_some_and(|s| s.starts_with("copied ")));
        d.engine.shutdown();
    }

    #[test]
    fn composer_mouse_places_caret_between_characters_and_at_clicked_line_end() {
        use crate::ui::draw::{self, Hit};
        let mut app = App::for_test();
        let mut d = test_driver("composer-click-caret");
        for (input, col, expected) in [
            ("1234", 7, 2),
            ("1\n2\n3\n", 60, 1),
            ("a界b", 8, 4),
            ("e\u{301}x", 6, 3),
            ("a\tb", 10, 2),
        ] {
            app.input = input.into();
            app.cursor = input.len();
            let _ = draw::compose_for_test(&mut app, 34, 120);
            let row = app.hits.iter().position(|hit| matches!(hit, Hit::ComposerText(index) if app.composer_hit_rows[*index].start == 0)).unwrap();
            mouse_click(&mut app, &mut d, row as u16 + 1, col);
            assert_eq!(app.cursor, expected, "{input:?}, col {col}");
            assert!(app.input.is_char_boundary(app.cursor));
            assert!(app.selection.is_none());
        }
        app.input = "1234".into();
        app.cursor = 4;
        let _ = draw::compose_for_test(&mut app, 34, 120);
        let row = app
            .hits
            .iter()
            .position(|hit| matches!(hit, Hit::ComposerText(_)))
            .unwrap();
        mouse_click(&mut app, &mut d, row as u16 + 1, 7);
        app.on_key(Key::Char('X'), &mut d);
        assert_eq!(app.input, "12X34");
        // A scrolled and wrapped row uses the published source offset, not its
        // screen row or an independently recomputed width.
        app.input = "z".repeat(600);
        app.cursor = app.input.len();
        let _ = draw::compose_for_test(&mut app, 12, 40);
        let (row, start) = app
            .hits
            .iter()
            .enumerate()
            .find_map(|(row, hit)| match hit {
                Hit::ComposerText(index) => Some((row, app.composer_hit_rows[*index].start)),
                _ => None,
            })
            .unwrap();
        assert!(start > 0);
        mouse_click(&mut app, &mut d, row as u16 + 1, 7);
        assert_eq!(app.cursor, start + 2);
        // A soft wrap can drop one of a tab's displayed spaces. Clicking its
        // continuation must use the full row projection, not re-project a
        // source substring (which would insert four fresh spaces).
        app.input = format!("{}\tb", "a".repeat(12));
        app.cursor = app.input.len();
        let _ = draw::compose_for_test(&mut app, 34, 20);
        let index = app.composer_hit_rows.len() - 1;
        let expected = app.composer_hit_rows[index].caret_at(5);
        let row = app
            .hits
            .iter()
            .position(|hit| *hit == Hit::ComposerText(index))
            .unwrap();
        mouse_click(&mut app, &mut d, row as u16 + 1, 5);
        assert_eq!(app.cursor, expected);
        assert!(app.input.is_char_boundary(app.cursor));
        d.engine.shutdown();
    }

    #[test]
    fn mcp_mouse_submit_uses_the_same_validation_as_enter() {
        use crate::ui::{
            draw::{self, Hit},
            mcp_input::Form,
        };
        let mut app = App::for_test();
        let mut d = test_driver("mcp-click-submit");
        app.mcp_input = Some(Form::new(
            "req".into(),
            "server".into(),
            serde_json::json!({"mode":"form","requestedSchema":{"type":"object","properties":{"name":{"type":"string","minLength":2}},"required":["name"]}}),
        ));
        let _ = draw::compose_for_test(&mut app, 34, 120);
        let row = app
            .hits
            .iter()
            .position(|hit| matches!(hit, Hit::McpSubmit { .. }))
            .unwrap();
        mouse_click(&mut app, &mut d, row as u16 + 1, 40);
        assert!(app.mcp_input.as_ref().unwrap().error.is_none());
        mouse_click(&mut app, &mut d, row as u16 + 1, 5);
        assert!(app.mcp_input.as_ref().unwrap().error.is_some());
        assert!(app.mcp_input.as_ref().unwrap().sending.is_none());
        d.engine.shutdown();
    }

    #[test]
    fn a_sent_user_message_click_opens_and_refolds_without_changing_its_text() {
        use crate::ui::draw;
        let mut app = App::for_test();
        let mut d = test_driver("user-click-fold");
        let text = (1..=12)
            .map(|n| format!("message row {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.blocks.push(Block::user(&text));
        let frame = draw::compose_for_test(&mut app, 40, 120);
        let row = frame
            .iter()
            .position(|line| ansi::plain(line).contains("8 lines cut"))
            .unwrap();
        mouse_click(&mut app, &mut d, row as u16 + 1, 20);
        assert!(
            matches!(&app.blocks[0], Block::User { open:true, text:stored,.. } if stored==&text)
        );
        let frame = draw::compose_for_test(&mut app, 40, 120);
        assert!(frame
            .iter()
            .any(|line| ansi::plain(line).contains("message row 12")));
        assert!(frame
            .iter()
            .all(|line| !ansi::plain(line).contains("lines cut")));
        let row = frame
            .iter()
            .position(|line| ansi::plain(line).contains("you"))
            .unwrap();
        mouse_click(&mut app, &mut d, row as u16 + 1, 20);
        assert!(matches!(&app.blocks[0], Block::User { open: false, .. }));
        d.engine.shutdown();
    }

    /// `/help` used to swallow every keystroke, so the composer went dead and
    /// the only way back to it was `esc`.
    #[test]
    fn a_question_can_be_typed_while_the_help_screen_is_still_open() {
        let mut d = test_driver("keys-help");
        let mut app = App::for_test();
        press(&mut app, &mut d, &typed("/help"));
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(app.panel, Panel::Help);
        assert!(app.input.is_empty());

        press(&mut app, &mut d, &typed("what does this do"));
        assert_eq!(
            app.input, "what does this do",
            "the keyboard was still locked"
        );
        assert_eq!(
            app.panel,
            Panel::Help,
            "typing must not close what is being read"
        );

        // …and sending it puts the answer where the reading was.
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(app.panel, Panel::None);
    }

    /// The list answers to what is typed, and enter takes the row it is on
    /// without losing the arguments already written after it.
    #[test]
    fn the_command_list_completes_what_was_typed_and_keeps_its_arguments() {
        let mut d = test_driver("keys-palette");
        let mut app = App::for_test();
        press(&mut app, &mut d, &typed("/verb"));
        assert!(app.searching());
        press(&mut app, &mut d, &[Key::Enter]);
        assert!(app.verbose, "/verbose did not run from four letters of it");

        // An argument survives the completion.
        let mut app = App::for_test();
        press(&mut app, &mut d, &typed("/se thinking=true"));
        assert_eq!(app.chosen_command().as_deref(), Some("/set thinking=true"));

        // A row number from the old list cannot survive a keystroke that
        // rebuilds it — it would point at a different command, or at nothing.
        let mut app = App::for_test();
        press(&mut app, &mut d, &typed("/s"));
        press(&mut app, &mut d, &[Key::Down]);
        assert_eq!(app.palette_row, 1);
        press(&mut app, &mut d, &typed("e"));
        assert_eq!(
            app.palette_row, 0,
            "the cursor stayed on a row that had moved"
        );

        // Prose is prose: Up at top row moves cursor to 0, never scrolls.
        let mut app = App::for_test();
        press(&mut app, &mut d, &typed("hello"));
        assert!(!app.searching());
        assert_eq!(app.cursor, 5);
        press(&mut app, &mut d, &[Key::Up]);
        assert_eq!(app.cursor, 0);
        assert_eq!(app.scroll, 0, "arrows in prose never scroll");
    }

    #[test]
    fn tab_completes_the_command_under_the_cursor() {
        let mut d = test_driver("keys-tab");
        let mut app = App::for_test();
        press(&mut app, &mut d, &typed("/verb"));
        press(&mut app, &mut d, &[Key::Tab]);
        assert_eq!(app.input, "/verbose");
    }

    #[test]
    fn question_mark_matches_help_and_submits_to_help_panel() {
        let mut d = test_driver("keys-question");
        let mut app = App::for_test();
        press(&mut app, &mut d, &typed("?"));
        assert!(
            app.searching(),
            "typing '?' must search and show help in command palette"
        );
        assert_eq!(matches(&app.input)[0].0, "help");

        // Submitting '?' directly opens Panel::Help
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(app.panel, Panel::Help);
        assert!(app.input.is_empty());
    }

    #[test]
    fn ctrl_c_leaves_instead_of_cancelling_an_active_turn_and_esc_stops_it() {
        let mut d = test_driver("ctrl-c-live-quit");
        let mut app = App::for_test();
        app.busy = true;
        app.panel = Panel::Settings;
        app.queued_prompt = Some(super::super::QueuedPrompt {
            steers: Vec::new(),
            first_user_block: 0,
        });
        app.on_key(Key::Ctrl('c'), &mut d);
        assert!(app.quit_armed && !app.quit);
        assert!(app.busy);
        assert!(!app.stop_armed);
        assert!(app.queued_prompt.is_some());
        assert_eq!(
            app.confirmation_status(Instant::now()),
            Some("press ctrl+c again to leave Rune · esc twice to stop AI")
        );
        app.on_key(Key::Ctrl('c'), &mut d);
        assert!(app.quit);
        assert!(
            app.queued_prompt.is_some(),
            "Ctrl+C must not cancel the turn"
        );

        let mut other = App::for_test();
        other.busy = true;
        other.on_key(Key::Esc, &mut d);
        assert!(other.stop_armed && !other.quit);
        other.on_key(Key::Esc, &mut d);
        assert_eq!(other.status.as_deref(), Some("stopping…"));
        assert!(!other.quit);
        d.engine.shutdown();
    }

    #[test]
    fn esc_closes_settings_without_arming_stop() {
        let mut d = test_driver("keys-esc-settings-busy");
        let mut app = App::for_test();
        app.busy = true;
        app.panel = Panel::Settings;
        app.on_key(Key::Esc, &mut d);
        assert_eq!(app.panel, Panel::None);
        assert!(!app.stop_armed);
        app.on_key(Key::Esc, &mut d);
        assert!(app.stop_armed);
        assert_ne!(app.status.as_deref(), Some("stopping…"));
        app.on_key(Key::Esc, &mut d);
        assert_eq!(app.status.as_deref(), Some("stopping…"));
        assert!(!app.stop_armed);
        d.engine.shutdown();
    }

    /// Esc, during a turn, requires double-press with 3s timeout to stop.
    #[test]
    fn esc_closes_open_panel_without_stopping_a_running_turn() {
        let mut d = test_driver("keys-esc");
        let mut app = App::for_test();
        app.busy = true;
        app.panel = Panel::Logs;
        press(&mut app, &mut d, &[Key::Esc]);
        assert_eq!(app.panel, Panel::None);
        assert!(!app.stop_armed);
        assert_ne!(app.status.as_deref(), Some("press esc again to stop"));

        // Same for Panel::Tasks (Plan screen)
        app.panel = Panel::Tasks;
        press(&mut app, &mut d, &[Key::Esc]);
        assert_eq!(app.panel, Panel::None);
        assert!(!app.stop_armed);

        // When in main screen without panel: Esc arms stop as expected
        press(&mut app, &mut d, &[Key::Esc]);
        assert_eq!(
            app.confirmation_status(Instant::now()),
            Some("press esc again to stop")
        );
        assert!(app.stop_armed);
        press(&mut app, &mut d, &[Key::Esc]);
        assert_eq!(app.status.as_deref(), Some("stopping…"));
    }

    #[test]
    fn escape_confirmation_during_retry_uses_stop_not_quit_lifetime() {
        let mut app = App::for_test();
        let mut driver = test_driver("esc-retry-footer");
        app.busy = true;
        app.on_event(runeengine::proto::Event::Retrying {
            session: app.session.unwrap(),
            attempt: 1,
            of: 3,
            wait_ms: 9000,
            rotated: false,
            reason: "Rate limited".into(),
            per_key: 10,
            key: 1,
            keys: 1,
            label: String::new(),
            total: 1,
        });
        app.on_key(Key::Esc, &mut driver);
        assert_eq!(
            app.confirmation_status(Instant::now()),
            Some("press esc again to stop")
        );
        assert!(
            app.status.is_none(),
            "control hint must not become a stale 8s notice"
        );
        let now = Instant::now();
        app.stop_armed_at = Some(now - std::time::Duration::from_millis(3100));
        assert!(app.confirmation_status(now).is_none());
        app.tick();
        assert!(!app.stop_armed, "stop expires after 3s, not quit's 4s");
        app.on_key(Key::Esc, &mut driver);
        assert!(app.stop_armed);
        assert_ne!(app.status.as_deref(), Some("stopping…"));
        app.on_key(Key::Esc, &mut driver);
        assert_eq!(app.status.as_deref(), Some("stopping…"));
        assert!(app.retry_status.is_none());
        assert!(app.confirmation_status(Instant::now()).is_none());
        driver.engine.shutdown();
    }

    #[test]
    fn esc_during_in_flight_tool_stops_it_and_ends_timing() {
        let mut d = test_driver("keys-esc-tool");
        let mut app = App::for_test();
        app.busy = true;
        let mut tool =
            super::super::blocks::Tool::new("c1".into(), "create_file".into(), "create it".into());
        tool.state = super::super::blocks::ToolState::Writing;
        app.blocks.push(super::super::blocks::Block::of(tool));

        press(&mut app, &mut d, &[Key::Esc]);
        assert_eq!(
            app.confirmation_status(Instant::now()),
            Some("press esc again to stop")
        );
        press(&mut app, &mut d, &[Key::Esc]);
        assert_eq!(app.status.as_deref(), Some("stopping…"));
        let tool = app.blocks[0].tool_mut().unwrap();
        assert_eq!(tool.state, super::super::blocks::ToolState::Stopped);
        assert!(tool.ended.is_some());
    }

    #[test]
    fn esc_on_permission_card_replies_deny_and_stops_turn() {
        let mut d = test_driver("keys-esc-perm");
        let mut app = App::for_test();
        app.busy = true;
        app.pending = Some(super::super::blocks::Ask {
            req: "r1".into(),
            action: "write".into(),
            preview: "create_file".into(),
            remember_as: None,
            reach: Vec::new(),
            local_services: false,
            full_access: false,
            reason: None,
        });
        let mut tool =
            super::super::blocks::Tool::new("c1".into(), "create_file".into(), "write".into());
        tool.state = super::super::blocks::ToolState::Asking;
        app.blocks.push(super::super::blocks::Block::of(tool));

        press(&mut app, &mut d, &[Key::Esc]);
        assert!(
            app.pending.is_some(),
            "first Esc does not answer or cancel the question"
        );
        assert_eq!(
            app.confirmation_status(Instant::now()),
            Some("press esc again to stop")
        );
        press(&mut app, &mut d, &[Key::Esc]);
        assert_eq!(app.status.as_deref(), Some("stopping…"));
        let tool = app.blocks[0].tool_mut().unwrap();
        assert_eq!(tool.state, super::super::blocks::ToolState::Stopped);
        assert!(tool.ended.is_some());
    }

    /// The permission card owns the keyboard, answers to the arrows, and lets
    /// `Ctrl` past so the turn can still be stopped outright.
    #[test]
    fn page_keys_scroll_the_transcript_behind_a_permission_card() {
        let mut d = test_driver("permission-scroll");
        let mut app = App::for_test();
        app.busy = true;
        for n in 0..60 {
            app.blocks.push(super::super::blocks::Block::Text {
                text: format!("conversation row {n}"),
            });
        }
        app.pending = Some(super::super::blocks::Ask {
            req: "r1".into(),
            action: "run".into(),
            preview: "$ cargo test".into(),
            remember_as: None,
            reach: Vec::new(),
            local_services: false,
            full_access: false,
            reason: None,
        });
        let _ = super::super::draw::compose_for_test(&mut app, 24, 100);
        let before = app.scroll;
        app.on_key(Key::PageUp, &mut d);
        assert!(
            app.scroll > before,
            "permission card trapped transcript PageUp"
        );
        let up = app.scroll;
        app.on_key(Key::PageDown, &mut d);
        assert!(
            app.scroll < up,
            "permission card trapped transcript PageDown"
        );
        assert!(
            app.pending.is_some(),
            "scrolling must not answer permission"
        );
        d.engine.shutdown();
    }

    /// The permission card used to claim the whole `Key::Mouse` family, so the
    /// wheel and the click its own hint advertises ("click an answer") were both
    /// dead exactly when a person most needs to re-read what they are allowing.
    #[test]
    fn the_wheel_and_the_arrows_reach_the_transcript_behind_a_permission_card() {
        use crate::ui::input::{Click, Mouse};
        let mut d = test_driver("permission-wheel");
        let mut app = App::for_test();
        app.busy = true;
        for n in 0..60 {
            app.blocks.push(super::super::blocks::Block::Text {
                text: format!("conversation row {n}"),
            });
        }
        app.pending = Some(super::super::blocks::Ask {
            req: "r1".into(),
            action: "run".into(),
            preview: "$ cargo test".into(),
            remember_as: None,
            reach: Vec::new(),
            local_services: false,
            full_access: false,
            reason: None,
        });
        let _ = super::super::draw::compose_for_test(&mut app, 24, 100);

        let before = app.scroll;
        app.on_key(Key::Up, &mut d);
        assert!(
            app.scroll > before,
            "the arrows did not reach the transcript behind a permission card"
        );
        let up = app.scroll;
        app.on_key(Key::Down, &mut d);
        assert!(app.scroll < up, "the arrows did not come back");

        app.on_key(
            Key::Mouse(Mouse {
                kind: Click::WheelUp,
                row: 5,
                col: 5,
                modifiers: crate::ui::input::Modifiers::NONE,
            }),
            &mut d,
        );
        assert!(
            app.scroll > up.saturating_sub(1),
            "the wheel did not reach the transcript behind a permission card: {}",
            app.scroll
        );
        assert!(
            app.pending.is_some(),
            "scrolling behind a permission card must not answer it"
        );
        d.engine.shutdown();
    }

    #[test]
    fn an_overflowing_permission_owns_only_the_wheel_over_its_own_rows() {
        use crate::ui::input::{Click, Mouse};
        let mut d = test_driver("permission-viewport-wheel");
        let mut app = App::for_test();
        app.busy = true;
        app.sidebar = true;
        for n in 0..60 {
            app.blocks.push(Block::Text {
                text: format!("conversation row {n}"),
            });
        }
        app.pending = Some(super::super::blocks::Ask {
            req: "r".into(),
            action: "run".into(),
            preview: "command row\n".repeat(200),
            remember_as: Some("shell".into()),
            reach: Vec::new(),
            local_services: false,
            full_access: false,
            reason: None,
        });
        super::super::draw::compose_for_test(&mut app, 24, 150);
        let (first, _) = app.permission.card.unwrap();
        let chat = app.scroll;
        let panel = app.plan_scroll;
        app.on_key(
            Key::Mouse(Mouse {
                kind: Click::WheelDown,
                row: first + 1,
                col: 145,
                modifiers: crate::ui::input::Modifiers::NONE,
            }),
            &mut d,
        );
        // One notch moves `ui.scroll_lines` rows like every reader — the live
        // path used to hard-code three (owner, 2026-12-08).
        let step =
            (super::super::runtime_configuration().number("ui.scroll_lines") as usize).max(1);
        assert_eq!(app.permission.scroll, step);
        assert_eq!(app.scroll, chat);
        assert_eq!(app.plan_scroll, panel);
        app.permission.scroll = app.permission.max;
        app.on_key(
            Key::Mouse(Mouse {
                kind: Click::WheelDown,
                row: first + 1,
                col: 5,
                modifiers: crate::ui::input::Modifiers::NONE,
            }),
            &mut d,
        );
        assert_eq!(app.scroll, chat, "a spent card wheel leaked to the chat");
        app.on_key(Key::PageUp, &mut d);
        assert!(app.permission.scroll < app.permission.max);
        assert_eq!(app.scroll, chat);
        app.on_key(
            Key::Mouse(Mouse {
                kind: Click::WheelUp,
                row: 2,
                col: 5,
                modifiers: crate::ui::input::Modifiers::NONE,
            }),
            &mut d,
        );
        assert!(app.scroll > chat, "the transcript's wheel was trapped");
        assert!(app.pending.is_some());
        d.engine.shutdown();
    }

    /// And the click the hint promises actually lands on an answer.
    #[test]
    fn clicking_an_answer_on_the_permission_card_answers_it() {
        let mut d = test_driver("permission-click");
        let mut app = App::for_test();
        app.busy = true;
        app.pending = Some(super::super::blocks::Ask {
            req: "r2".into(),
            action: "run the tests".into(),
            preview: "npm test".into(),
            remember_as: None,
            reach: Vec::new(),
            local_services: false,
            full_access: false,
            reason: None,
        });
        let frame = super::super::draw::compose_for_test(&mut app, 24, 100);
        let row = frame
            .iter()
            .position(|line| ansi::plain(line).contains("Allow"))
            .expect("the permission card must offer an answer");
        let col = ansi::plain(&frame[row]).find("Allow").unwrap() as u16;

        app.on_key(
            Key::Mouse(crate::ui::input::Mouse {
                kind: crate::ui::input::Click::Press,
                row: row as u16 + 1,
                col,
                modifiers: crate::ui::input::Modifiers::NONE,
            }),
            &mut d,
        );
        app.on_key(
            Key::Mouse(crate::ui::input::Mouse {
                kind: crate::ui::input::Click::Release,
                row: row as u16 + 1,
                col,
                modifiers: crate::ui::input::Modifiers::NONE,
            }),
            &mut d,
        );
        assert!(
            app.pending.is_none(),
            "a click on an answer did not answer the permission"
        );
        d.engine.shutdown();
    }

    #[test]
    fn a_permission_question_is_answered_by_walking_the_row() {
        let mut d = test_driver("keys-ask");
        let mut app = App::for_test();
        app.busy = true;
        app.pending = Some(super::super::blocks::Ask {
            req: "r1".into(),
            action: "run the tests".into(),
            preview: "npm test".into(),
            remember_as: Some("npm".into()),
            reach: Vec::new(),
            local_services: false,
            full_access: false,
            reason: None,
        });

        // Letters no longer answer it, and nothing they do reaches the composer.
        press(&mut app, &mut d, &typed("yan"));
        assert!(
            app.pending.is_some(),
            "a letter answered a permission question"
        );
        assert!(
            app.input.is_empty(),
            "the card let a keystroke through to the composer"
        );

        app.input = "keep this draft".into();
        app.cursor = 4;
        for (_, key, _) in super::super::editing::BINDINGS {
            app.on_key(key.clone(), &mut d);
            assert_eq!(app.input, "keep this draft", "permission leaked {key:?}");
            assert_eq!(app.cursor, 4, "permission moved hidden caret {key:?}");
            assert!(app.pending.is_some());
        }
        app.ask_choice = 0;
        press(&mut app, &mut d, &[Key::Right, Key::Right, Key::Right]);
        assert_eq!(app.ask_choice, 2, "the cursor ran off the end of the row");
        press(&mut app, &mut d, &[Key::Left]);
        assert_eq!(app.ask_choice, 1);

        press(&mut app, &mut d, &[Key::Enter]);
        assert!(app.pending.is_none(), "enter did not answer it");
    }
    /// Enter sends; every modified Enter breaks the line. Both halves matter:
    /// a composer that sent on `alt+enter` would send half a thought.
    #[test]
    fn alt_enter_breaks_the_line_and_enter_sends_it() {
        let mut d = crate::ui::test_driver("newline");
        // With a model, because a composer with none refuses to send at all and
        // the refusal would be what this test was measuring.
        let mut app = App::for_test_with(serde_json::json!({
            "settings": { "provider": "mimo", "model": "mimo-v2.5-pro" }
        }));
        for c in "one".chars() {
            app.on_key(Key::Char(c), &mut d);
        }
        app.on_key(Key::NewLine, &mut d);
        for c in "two".chars() {
            app.on_key(Key::Char(c), &mut d);
        }
        assert_eq!(app.input, "one\ntwo");
        app.on_key(Key::Enter, &mut d);
        assert!(app.input.is_empty(), "enter did not send the question");
        d.engine.shutdown();
    }

    /// The readline keys every other prompt in a terminal already answers to.
    #[test]
    fn the_composer_answers_to_the_keys_a_shell_does() {
        let mut d = crate::ui::test_driver("readline");
        let mut app = App::for_test();
        for c in "one two three".chars() {
            app.on_key(Key::Char(c), &mut d);
        }
        app.on_key(Key::Ctrl('w'), &mut d);
        assert_eq!(app.input, "one two ");
        app.on_key(Key::Ctrl('u'), &mut d);
        assert_eq!(app.input, "");
        for c in "keep this".chars() {
            app.on_key(Key::Char(c), &mut d);
        }
        app.on_key(Key::Ctrl('a'), &mut d);
        assert_eq!(app.cursor, 0);
        app.on_key(Key::Ctrl('k'), &mut d);
        assert_eq!(app.input, "", "ctrl+k did not kill the line");

        // Forward kill preserves the prefix and logical newline. A second
        // kill at that newline joins exactly the following line.
        app.input = "line 1\nhello world\nline 3".into();
        app.cursor = 13;
        app.on_key(Key::Ctrl('k'), &mut d);
        assert_eq!(app.input, "line 1\nhello \nline 3");
        assert_eq!(app.cursor, 13);
        app.on_key(Key::Ctrl('k'), &mut d);
        assert_eq!(app.input, "line 1\nhello line 3");
        assert_eq!(app.cursor, 13);
        app.input = "aaa\nbbb".into();
        app.cursor = 5;
        app.on_key(Key::Ctrl('k'), &mut d);
        assert_eq!(app.input, "aaa\nb");
        assert_eq!(app.cursor, 5);
        app.on_key(Key::Ctrl('k'), &mut d);
        assert_eq!(app.input, "aaa\nb");

        d.engine.shutdown();
    }

    /// `Ctrl+C` asks to leave without editing the draft; `Esc` alone stops a turn.
    #[test]
    fn ctrl_c_never_touches_the_composer_and_leaves_with_a_draft() {
        let mut d = crate::ui::test_driver("ctrl-c");
        let mut app = App::for_test();
        app.input = "keep me\nsecond line".into();
        app.cursor = 3;

        // The first press on a line that holds text keeps every byte of it.
        app.on_key(Key::Ctrl('c'), &mut d);
        assert_eq!(app.input, "keep me\nsecond line", "ctrl+c erased the input");
        assert_eq!(app.cursor, 3, "ctrl+c moved the caret");
        assert!(
            app.quit_armed && !app.quit,
            "first press only arms the leave"
        );
        app.on_key(Key::Ctrl('c'), &mut d);
        assert!(app.quit, "the second press leaves even with a draft");
        assert_eq!(app.input, "keep me\nsecond line");
        assert_eq!(app.cursor, 3);

        d.engine.shutdown();
    }

    /// A thought opens where it was pressed, and only that one.
    #[test]
    fn a_thought_opens_and_closes_under_the_pointer() {
        let mut app = App::for_test();
        app.blocks.push(Block::Thinking {
            text: "a b c".into(),
            open: false,
            tokens: None,
            chase: None,
            round: None,
        });
        app.blocks.push(Block::Thinking {
            text: "d e f".into(),
            open: false,
            tokens: None,
            chase: None,
            round: None,
        });
        app.open_block(0);
        assert!(matches!(app.blocks[0], Block::Thinking { open: true, .. }));
        assert!(
            matches!(app.blocks[1], Block::Thinking { open: false, .. }),
            "both opened at once"
        );
        app.open_block(0);
        assert!(matches!(app.blocks[0], Block::Thinking { open: false, .. }));
    }

    /// The notification's cut row says "Click to open all", so a click there
    /// must open it — the same promise a message keeps (owner, 2026-11-03) —
    /// and the next frame must show it open. The click once changed the state
    /// while the transcript kept the folded drawing: whether a notification is
    /// open was not part of what the drawing cache compared, so the person
    /// clicked and nothing on screen moved.
    #[test]
    fn the_promised_click_opens_a_folded_notification() {
        use crate::ui::input::{Click, Mouse};
        let mut d = test_driver("notification-open-all");
        let mut app = App::for_test();
        app.blocks.push(Block::Notification {
            text: format!(
                "<system_notification>bg_1: Completed; PID 42; finished in 3s; /work/bg_1.txt</system_notification>\n<process_output>\n{}</process_output>",
                (0..12)
                    .map(|i| format!("row {i}\n"))
                    .collect::<String>()
            ),
            time: Some("15:30".into()),
            open: false,
        });
        let frame = crate::ui::draw::compose_for_test(&mut app, 30, 100);
        let row = frame
            .iter()
            .position(|line| crate::ui::ansi::plain(line).contains("Click to open all"))
            .expect("the cut row must be on screen") as u16
            + 1;
        for kind in [Click::Press, Click::Release] {
            app.on_key(
                Key::Mouse(Mouse {
                    kind,
                    row,
                    col: 10,
                    modifiers: crate::ui::input::Modifiers::NONE,
                }),
                &mut d,
            );
        }
        assert!(
            matches!(&app.blocks[0], Block::Notification { open: true, .. }),
            "the row says 'Click to open all' and clicking it opened nothing"
        );
        // The same transcript drawn again, as the next frame is: open now.
        let after = crate::ui::draw::compose_for_test(&mut app, 30, 100);
        let plain: Vec<String> = after.iter().map(|l| crate::ui::ansi::plain(l)).collect();
        assert!(
            !plain.iter().any(|line| line.contains("Click to open all")),
            "opened, yet the frame still draws it folded: {plain:#?}"
        );
        assert!(
            plain.iter().any(|line| line.contains("row 11")),
            "the last row of the opened notification is not on screen: {plain:#?}"
        );
        assert!(
            !plain.iter().any(|line| line.contains("process_output")),
            "the output's envelope is the model's, never drawn: {plain:#?}"
        );
        d.engine.shutdown();
    }

    /// The plan's own row says `… 4 tasks cut. Click to open all`. It used to say
    /// "click" while `open_block` deliberately skipped `track_tasks`, so the
    /// gesture the screen named did nothing at all.
    ///
    /// This drives the whole path: a real composed frame, the hit map it left
    /// behind, and a click on the row the text is actually on.
    #[test]
    fn the_promised_click_opens_the_plan() {
        use crate::ui::input::{Click, Mouse};
        let mut d = test_driver("plan-open-all");
        let mut app = App::for_test();
        let mut plan =
            crate::ui::blocks::Tool::new("t1".into(), "track_tasks".into(), "plan".into());
        plan.settle(&serde_json::json!({
            "tasks": (0..12).map(|i| serde_json::json!({ "text": format!("task {i}"), "status": "todo" })).collect::<Vec<_>>()
        }));
        plan.state = crate::ui::blocks::ToolState::Ok;
        app.blocks.push(Block::of(plan));
        assert!(!matches!(&app.blocks[0], Block::Tool(t) if t.open));

        // A real frame, so the hit map is the one the user is clicking on.
        let frame = crate::ui::draw::compose_for_test(&mut app, 24, 100);
        let row = frame
            .iter()
            .position(|line| crate::ui::ansi::plain(line).contains("Click to open all"))
            .expect("the cut row must be on screen") as u16
            + 1;

        app.on_key(
            Key::Mouse(Mouse {
                kind: Click::Press,
                row,
                col: 10,
                modifiers: crate::ui::input::Modifiers::NONE,
            }),
            &mut d,
        );
        app.on_key(
            Key::Mouse(Mouse {
                kind: Click::Release,
                row,
                col: 10,
                modifiers: crate::ui::input::Modifiers::NONE,
            }),
            &mut d,
        );

        assert!(
            matches!(&app.blocks[0], Block::Tool(t) if t.open),
            "the row says 'Click to open all' and clicking it opened nothing"
        );
        d.engine.shutdown();
    }

    /// The plan's own row says `… 4 tasks cut. Click to open all`. It used to say
    /// "click" while `open_block` deliberately skipped `track_tasks`, so the
    /// gesture the screen named did nothing at all.
    #[test]
    fn the_plan_opens_and_closes_where_it_was_clicked() {
        let mut app = App::for_test();
        let mut plan =
            crate::ui::blocks::Tool::new("t1".into(), "track_tasks".into(), "plan".into());
        plan.settle(&serde_json::json!({
            "tasks": (0..12).map(|i| serde_json::json!({ "text": format!("task {i}"), "status": "todo" })).collect::<Vec<_>>()
        }));
        plan.state = crate::ui::blocks::ToolState::Ok;
        assert!(!plan.open, "a plan step starts folded");
        app.blocks.push(Block::of(plan));

        app.open_block(0);
        assert!(
            matches!(&app.blocks[0], Block::Tool(tool) if tool.open),
            "'Click to open all' clicked and nothing opened"
        );
        app.open_block(0);
        assert!(
            matches!(&app.blocks[0], Block::Tool(tool) if !tool.open),
            "a second click must fold it back"
        );
    }

    /// `ctrl+r` was printed in `/help` — "open every folded step and every
    /// thought" — and answered by nothing. A shortcut written in the one place a
    /// person goes to learn the shortcuts, doing nothing.
    #[test]
    fn ctrl_r_opens_every_step_and_thought_and_closes_them_again() {
        let mut d = test_driver("ctrl-r");
        let mut app = App::for_test();
        app.blocks.push(Block::Thinking {
            text: "thinking".into(),
            open: false,
            tokens: None,
            chase: None,
            round: None,
        });
        for (name, state) in [
            ("inspect_file", crate::ui::blocks::ToolState::Ok),
            ("create_file", crate::ui::blocks::ToolState::Ok),
        ] {
            let mut tool = crate::ui::blocks::Tool::new(name.into(), name.into(), "work".into());
            tool.state = state;
            app.blocks.push(Block::of(tool));
        }

        app.on_key(Key::Ctrl('r'), &mut d);
        assert!(
            matches!(&app.blocks[0], Block::Thinking { open: true, .. }),
            "the thought stayed folded"
        );
        assert!(
            app.blocks[1..]
                .iter()
                .all(|b| matches!(b, Block::Tool(t) if t.open)),
            "a step stayed folded"
        );

        app.on_key(Key::Ctrl('r'), &mut d);
        assert!(
            matches!(&app.blocks[0], Block::Thinking { open: false, .. }),
            "the second press did not fold it back"
        );
        assert!(
            app.blocks[1..]
                .iter()
                .all(|b| matches!(b, Block::Tool(t) if !t.open)),
            "a step stayed open on the second press"
        );
        d.engine.shutdown();
    }

    /// A step still streaming has nothing folded to reveal, and forcing it open
    /// would show a half-written diff. `ctrl+r` leaves it alone.
    #[test]
    fn ctrl_r_does_not_force_open_a_step_still_running() {
        let mut d = test_driver("ctrl-r-running");
        let mut app = App::for_test();
        let mut running =
            crate::ui::blocks::Tool::new("c1".into(), "create_file".into(), "writing".into());
        running.state = crate::ui::blocks::ToolState::Running;
        app.blocks.push(Block::of(running));

        app.on_key(Key::Ctrl('r'), &mut d);
        assert!(
            matches!(&app.blocks[0], Block::Tool(t) if !t.open),
            "a running step was forced open"
        );
        d.engine.shutdown();
    }

    #[test]
    fn a_drag_selects_without_firing_the_click_target_under_it() {
        use crate::ui::input::{Click, Mouse};

        let mut d = crate::ui::test_driver("select-click");
        let mut app = App::for_test();
        app.blocks.push(Block::of(crate::ui::blocks::Tool::new(
            "c1".into(),
            "inspect_file".into(),
            "read it".into(),
        )));
        app.hits = vec![crate::ui::draw::Hit::Block(0)];
        app.selection_rows = vec!["select this text".into()];

        app.on_mouse(
            Mouse {
                kind: Click::Press,
                row: 1,
                col: 1,
                modifiers: crate::ui::input::Modifiers::NONE,
            },
            &mut d,
        );
        app.on_mouse(
            Mouse {
                kind: Click::Release,
                row: 1,
                col: 1,
                modifiers: crate::ui::input::Modifiers::NONE,
            },
            &mut d,
        );
        assert!(matches!(&app.blocks[0], Block::Tool(tool) if tool.open));

        app.on_mouse(
            Mouse {
                kind: Click::Press,
                row: 1,
                col: 1,
                modifiers: crate::ui::input::Modifiers::NONE,
            },
            &mut d,
        );
        app.on_mouse(
            Mouse {
                kind: Click::Drag,
                row: 1,
                col: 6,
                modifiers: crate::ui::input::Modifiers::NONE,
            },
            &mut d,
        );
        app.on_mouse(
            Mouse {
                kind: Click::Release,
                row: 1,
                col: 6,
                modifiers: crate::ui::input::Modifiers::NONE,
            },
            &mut d,
        );
        assert!(
            matches!(&app.blocks[0], Block::Tool(tool) if tool.open),
            "selection also fired the click handler"
        );
        assert!(app
            .status
            .as_deref()
            .is_some_and(|status| status.starts_with("copied ")));
        assert_eq!(crate::ui::term::take_copies(), vec!["select"]);
        assert!(
            app.selection.is_none(),
            "release must remove the drag highlight"
        );
        d.engine.shutdown();
    }

    /// A drop is a paste of a path, so a paste of nothing but real paths is a
    /// file being handed over. A paste with a word in it is a paste.
    #[test]
    fn a_paste_of_real_paths_attaches_and_a_paste_of_prose_does_not() {
        let dir = std::env::temp_dir().join(format!("rune-drop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let one = dir.join("shot.png");
        std::fs::write(&one, b"\x89PNG\r\n\x1a\n\x00").unwrap();

        assert_eq!(
            paths_in(&one.display().to_string()),
            Some(vec![one.clone()])
        );
        // The three wrappings a terminal actually delivers on a drop.
        assert_eq!(
            paths_in(&format!("'{}'", one.display())),
            Some(vec![one.clone()])
        );
        // A file URI as each OS writes one: `file:///home/x`, `file:///C:/x`.
        let uri = |host: &str, path: &std::path::Path| {
            let text = path.display().to_string().replace(' ', "%20");
            match runeengine::platform::OS {
                runeengine::platform::Os::Windows => {
                    format!("file://{host}/{}", text.replace('\\', "/"))
                }
                _ => format!("file://{host}{text}"),
            }
        };
        assert_eq!(paths_in(&uri("", &one)), Some(vec![one.clone()]));
        let two = dir.join("two shots.png");
        std::fs::write(&two, b"second").unwrap();
        let canonical = |found: Option<Vec<std::path::PathBuf>>| {
            found.map(|paths| {
                paths
                    .iter()
                    .map(|p| runeengine::platform::canonical(p).unwrap())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(
            canonical(paths_in(&format!(
                "# copied from file manager\n{}\n{}",
                uri("", &one),
                uri("localhost", &two)
            ))),
            canonical(Some(vec![one.clone(), two.clone()])),
            "a URI-list drop must attach every file atomically"
        );
        let three = dir.join("third.png");
        let four = dir.join("fourth.png");
        std::fs::write(&three, b"third").unwrap();
        std::fs::write(&four, b"fourth").unwrap();
        assert_eq!(
            paths_in(&format!(
                "{} {} {}",
                one.display(),
                three.display(),
                four.display()
            )),
            Some(vec![one.clone(), three.clone(), four.clone()]),
            "a one-line terminal path list must attach every path, not become chat text"
        );
        // Half prose is prose: guessing would put a file in front of the model
        // that nobody chose.
        assert_eq!(paths_in(&format!("look at {}", one.display())), None);
        assert_eq!(paths_in("what is wrong with this?"), None);
        assert_eq!(
            paths_in(&dir.display().to_string()),
            None,
            "a directory is not a file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Windows drop is read with its backslashes whole: quoted or not, one
    /// path or several, and a file URI naming a drive.
    #[test]
    fn a_pasted_windows_path_keeps_its_backslashes() {
        assert_eq!(
            windows_words(r#""C:\My Files\shot.png" D:\a\b.png 'E:\x y.txt'"#),
            [r"C:\My Files\shot.png", r"D:\a\b.png", r"E:\x y.txt"]
        );
        assert_eq!(
            windows_words(r"C:\Users\O'Brien\x.png"),
            [r"C:\Users\O'Brien\x.png"],
            "an apostrophe inside a name is no quote"
        );
        assert_eq!(windows_words("  "), Vec::<String>::new());
    }

    #[test]
    fn an_unbracketed_file_manager_path_is_attached_when_sent() {
        let mut d = crate::ui::test_driver("unbracketed-drop");
        let dir = std::env::temp_dir().join(format!("rune-unbracketed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("copied screenshot.png");
        std::fs::write(&file, b"\x89PNG\r\n\x1a\n\0").unwrap();
        let mut app = App::for_test();
        let text = file.display().to_string().replace(' ', "%20");
        app.input = match runeengine::platform::OS {
            runeengine::platform::Os::Windows => {
                format!("file://localhost/{}", text.replace('\\', "/"))
            }
            _ => format!("file://localhost{text}"),
        };
        app.cursor = app.input.len();
        app.submit(&mut d);
        assert!(app.input.is_empty(), "path must not remain as chat text");
        assert_eq!(app.attached.len(), 1);
        assert_eq!(
            app.attached[0].path,
            runeengine::platform::canonical(&file)
                .unwrap()
                .display()
                .to_string()
        );
        d.engine.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The chip can be taken back before it is sent — with the pointer, and with
    /// the key a person already presses to undo the last thing they added.
    #[test]
    fn an_attachment_can_be_taken_back_before_it_is_sent() {
        let mut d = crate::ui::test_driver("attach");
        let dir = std::env::temp_dir().join(format!("rune-attach-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("notes.md");
        std::fs::write(&f, b"# hi\n").unwrap();

        let mut app = App::for_test();
        let image = dir.join("Image.png");
        std::fs::write(&image, b"\x89PNG\r\n\x1a\n").unwrap();
        app.settings = serde_json::json!({
            "provider": "cached-provider",
            "settings": {"provider": "cached-provider", "model": "cached-model"},
            "models": [{"id": "cached-model", "modalities": ["text", "image"]}]
        });
        app.busy = true;
        app.attach(std::slice::from_ref(&image), &mut d);
        assert!(
            app.awaiting
                .values()
                .all(|a| !matches!(a, Awaiting::Catalogue(_))),
            "known media capabilities must not wait for provider I/O during streaming"
        );
        assert!(
            app.attachment_catalogues.is_empty(),
            "using cached metadata must not consume the unknown-metadata refresh"
        );
        app.attached.clear();
        app.busy = false;
        app.attach(std::slice::from_ref(&f), &mut d);
        assert_eq!(app.attached.len(), 1);
        // The same file twice is one file.
        app.attach(std::slice::from_ref(&f), &mut d);
        assert_eq!(app.attached.len(), 1);

        app.on_key(Key::Backspace, &mut d);
        assert_eq!(app.attached.len(), 1, "backspace must not delete a file");

        app.on_key(Key::Char('/'), &mut d);
        app.on_key(Key::Enter, &mut d);
        assert_eq!(
            app.attached.len(),
            1,
            "the first slash command must preserve attachments"
        );
        app.input = "/settings".into();
        app.cursor = 0;
        app.on_key(Key::Backspace, &mut d);
        assert_eq!(
            app.attached.len(),
            1,
            "editing at the start of a command must not delete files"
        );
        app.input.clear();
        app.act(
            crate::ui::draw::Hit::Attachments {
                start: 60,
                visible: 1,
                width: 22,
            },
            2,
            &mut d,
        );
        assert_eq!(
            app.attached.len(),
            1,
            "clicking the prefix must not delete a file"
        );
        assert_eq!(
            app.mode, "ask",
            "clicking the prefix must not change permission mode"
        );
        app.act(
            crate::ui::draw::Hit::Attachments {
                start: 60,
                visible: 1,
                width: 22,
            },
            75,
            &mut d,
        );
        assert_eq!(
            app.attached.len(),
            1,
            "clicking the name must not delete a file"
        );
        app.act(
            crate::ui::draw::Hit::Attachments {
                start: 60,
                visible: 1,
                width: 22,
            },
            83,
            &mut d,
        );
        assert_eq!(
            app.attached.len(),
            1,
            "clicking the separator must not delete a file"
        );

        // Space before cross
        app.act(
            crate::ui::draw::Hit::Attachments {
                start: 60,
                visible: 1,
                width: 22,
            },
            80,
            &mut d,
        );
        assert!(
            app.attached.is_empty(),
            "the space before cross must remove the attachment"
        );

        // Cross glyph itself
        app.attach(std::slice::from_ref(&f), &mut d);
        app.act(
            crate::ui::draw::Hit::Attachments {
                start: 60,
                visible: 1,
                width: 22,
            },
            81,
            &mut d,
        );
        assert!(
            app.attached.is_empty(),
            "clicking the cross directly must remove the attachment"
        );

        // Closing bracket
        app.attach(std::slice::from_ref(&f), &mut d);
        app.act(
            crate::ui::draw::Hit::Attachments {
                start: 60,
                visible: 1,
                width: 22,
            },
            82,
            &mut d,
        );
        assert!(
            app.attached.is_empty(),
            "clicking the closing bracket must remove the attachment"
        );

        // Mouse click with slight drag/jitter on the cross must still remove attachment
        use crate::ui::input::{Click, Mouse};
        app.attach(std::slice::from_ref(&f), &mut d);
        app.hits = vec![crate::ui::draw::Hit::Attachments {
            start: 60,
            visible: 1,
            width: 22,
        }];
        app.selection_rows = vec!["attachment row text".into()];
        app.on_mouse(
            Mouse {
                kind: Click::Press,
                row: 1,
                col: 81,
                modifiers: crate::ui::input::Modifiers::NONE,
            },
            &mut d,
        );
        app.on_mouse(
            Mouse {
                kind: Click::Drag,
                row: 1,
                col: 82,
                modifiers: crate::ui::input::Modifiers::NONE,
            },
            &mut d,
        );
        app.on_mouse(
            Mouse {
                kind: Click::Release,
                row: 1,
                col: 82,
                modifiers: crate::ui::input::Modifiers::NONE,
            },
            &mut d,
        );
        assert!(
            app.attached.is_empty(),
            "mouse jitter on close button must remove the attachment"
        );

        // When releasing on name but anchor was on cross, it still removes the attachment
        app.attach(std::slice::from_ref(&f), &mut d);
        app.on_mouse(
            Mouse {
                kind: Click::Press,
                row: 1,
                col: 81,
                modifiers: crate::ui::input::Modifiers::NONE,
            },
            &mut d,
        );
        app.on_mouse(
            Mouse {
                kind: Click::Drag,
                row: 1,
                col: 75,
                modifiers: crate::ui::input::Modifiers::NONE,
            },
            &mut d,
        );
        app.on_mouse(
            Mouse {
                kind: Click::Release,
                row: 1,
                col: 75,
                modifiers: crate::ui::input::Modifiers::NONE,
            },
            &mut d,
        );
        assert!(
            app.attached.is_empty(),
            "mouse jitter drifting off close button must still remove attachment"
        );

        // Multi-attachment targeting: removing the second attachment preserves the first
        let f2 = dir.join("other.txt");
        std::fs::write(&f2, b"second\n").unwrap();
        app.attach(std::slice::from_ref(&f), &mut d);
        app.attach(std::slice::from_ref(&f2), &mut d);
        assert_eq!(app.attached.len(), 2);
        // Second attachment cross is at 60 + 1 + 23 + 20 = 104
        app.act(
            crate::ui::draw::Hit::Attachments {
                start: 60,
                visible: 2,
                width: 22,
            },
            104,
            &mut d,
        );
        assert_eq!(app.attached.len(), 1);
        assert_eq!(
            app.attached[0].name, "notes.md",
            "first attachment must be preserved when second is removed"
        );
        let _ = std::fs::remove_file(&f2);

        app.slash("detach 0", &mut d);
        assert_eq!(app.attached.len(), 1);
        app.slash("detach 1", &mut d);
        assert!(app.attached.is_empty());

        // A stale session or other engine rejection returns the whole draft.
        app.attach(std::slice::from_ref(&f), &mut d);
        app.settings = serde_json::json!({"settings": {"model": "test"}});
        app.input = "Read my attachment".into();
        app.cursor = app.input.len();
        app.on_key(Key::Enter, &mut d);
        assert!(app.attached.is_empty());
        for event in d.events.try_iter() {
            app.on_event(event);
        }
        assert_eq!(
            app.attached.len(),
            1,
            "a rejected prompt must restore its files"
        );
        assert_eq!(app.input, "Read my attachment");
        assert!(!app.blocks.iter().any(|b| matches!(b, Block::User { .. })));
        app.slash("detach all", &mut d);

        // A path that is not a file is refused where the user can still see it.
        app.attach(&[dir.join("nothing-here")], &mut d);
        assert!(app.attached.is_empty());
        assert!(app.status.is_some(), "a bad path said nothing at all");
        let _ = std::fs::remove_dir_all(&dir);
        d.engine.shutdown();
    }

    #[test]
    fn canonical_editing_matrix_passes_through_composer_dispatch_without_product_conflicts() {
        let mut driver = crate::ui::test_driver("composer-editing-matrix");
        for case in super::super::editing::cases() {
            let mut app = App::for_test();
            app.input = case.text.into();
            app.cursor = case.at;
            for key in case.keys {
                app.on_key(key, &mut driver);
            }
            assert_eq!(app.input, case.expected, "{}", case.name);
            assert_eq!(
                app.panel,
                Panel::None,
                "{} opened a product panel",
                case.name
            );
        }
        driver.engine.shutdown();
    }

    #[test]
    fn arrows_and_page_keys_navigate_lines_and_fall_back_to_history_at_ends() {
        let mut d = crate::ui::test_driver("arrows-and-pgup-history");
        let mut app = App::for_test();
        app.prompt_history = vec!["pesan 1".into(), "pesan 2".into()];

        // The user's exact case:
        // das|das
        // fdsfds
        app.input = "dasdas\nfdsfds".into();
        app.cursor = 3; // at das|das
        app.on_key(Key::Up, &mut d);
        assert_eq!(
            (app.input.as_str(), app.cursor),
            ("dasdas\nfdsfds", 0),
            "Up at top row moves to 0"
        );
        app.on_key(Key::Up, &mut d);
        assert_eq!(
            (app.input.as_str(), app.cursor),
            ("pesan 2", 0),
            "Up at 0 recalls previous prompt"
        );

        // Now move down to end of pesan 2, then restore multiline draft:
        app.on_key(Key::Down, &mut d);
        assert_eq!(
            (app.input.as_str(), app.cursor),
            ("pesan 2", 7),
            "Down moves to end of recalled prompt"
        );
        app.on_key(Key::Down, &mut d);
        assert_eq!(
            (app.input.as_str(), app.cursor),
            ("dasdas\nfdsfds", 13),
            "Down again restores draft at end"
        );

        // The user's exact downward case:
        // dasdas
        // fds|fds
        app.cursor = 10; // at fds|fds
        app.on_key(Key::Down, &mut d);
        assert_eq!(
            (app.input.as_str(), app.cursor),
            ("dasdas\nfdsfds", 13),
            "Down at bottom row moves to end"
        );
        app.on_key(Key::Down, &mut d);
        // At the end with no newer history, it remains at the end
        assert_eq!((app.input.as_str(), app.cursor), ("dasdas\nfdsfds", 13));

        // When moving between lines in multiline text, vertical line motion works:
        app.cursor = 10; // line 1 col 3
        app.on_key(Key::Up, &mut d);
        assert_eq!(app.cursor, 3, "Up moves to line 0 keeping column 3");
        app.on_key(Key::Down, &mut d);
        assert_eq!(app.cursor, 10, "Down moves to line 1 keeping column 3");

        // Page keys navigate history directly, without repeating cursor-row motion:
        app.input = "draft typing".into();
        app.cursor = 5;
        app.on_key(Key::PageUp, &mut d);
        assert_eq!((app.input.as_str(), app.cursor), ("pesan 2", 0));
        app.on_key(Key::PageUp, &mut d);
        assert_eq!(app.input, "pesan 1");
        app.on_key(Key::PageDown, &mut d);
        assert_eq!((app.input.as_str(), app.cursor), ("pesan 2", 7));
        app.on_key(Key::PageDown, &mut d);
        assert_eq!((app.input.as_str(), app.cursor), ("draft typing", 12));

        // 4 lines navigation:
        app.input = "baris 1\nbaris 2\nbaris 3\nbaris 4".into();
        app.cursor = 31;
        for cursor in [23, 15, 7, 0] {
            app.on_key(Key::Up, &mut d);
            assert_eq!(app.cursor, cursor);
        }
        app.on_key(Key::Up, &mut d);
        assert_eq!(app.input, "pesan 2");

        // When in a recalled prompt, moving right and pressing Up or Down must NOT immediately jump history:
        app.history_index = None;
        app.prompt_history = vec!["prompt 0".into(), "pwqeoiqw\nwiqoeuw\newq".into()];
        app.input = "current".into();
        app.cursor = 0;
        app.on_key(Key::Up, &mut d); // recalls "pwqeoiqw\nwiqoeuw\newq"
        assert_eq!(
            (app.input.as_str(), app.cursor),
            ("pwqeoiqw\nwiqoeuw\newq", 0)
        );
        app.on_key(Key::Down, &mut d); // moves to line 1: wiqoeuw
        assert_eq!(app.cursor, 9);
        app.on_key(Key::Right, &mut d); // moves right into text: w|iqoeuw
        assert_eq!(app.cursor, 10);
        // Pressing Up moves up to row 0 col 1, NOT jumping to prompt 0:
        app.on_key(Key::Up, &mut d);
        assert_eq!(
            (app.input.as_str(), app.cursor),
            ("pwqeoiqw\nwiqoeuw\newq", 1),
            "Up from line 1 moves to line 0 col 1"
        );
        // Pressing Up again moves to 0 (start of text), NOT jumping to prompt 0:
        app.on_key(Key::Up, &mut d);
        assert_eq!(
            (app.input.as_str(), app.cursor),
            ("pwqeoiqw\nwiqoeuw\newq", 0),
            "Up at line 0 moves to 0"
        );
        // Pressing Up again while already at 0 recalls prompt 0:
        app.on_key(Key::Up, &mut d);
        assert_eq!(app.input, "prompt 0", "Up while at 0 recalls prompt 0");

        d.engine.shutdown();
    }

    #[test]
    fn theme_slash_command_cycles_and_sets_theme() {
        use crate::ui::theme::ThemeMode;

        let mut app = App::for_test();
        let mut d = test_driver("theme-slash");
        assert_eq!(app.theme, ThemeMode::Violet);

        // /theme with no arguments cycles to next
        app.slash("theme", &mut d);
        assert_eq!(app.theme, ThemeMode::Cyan);
        assert!(app.transcript_cache.is_none());
        assert!(app.resync);
        assert!(app.transcript_dirty);

        app.slash("theme", &mut d);
        assert_eq!(app.theme, ThemeMode::Amber);

        app.slash("theme", &mut d);
        assert_eq!(app.theme, ThemeMode::Violet);

        // /theme with specific name
        app.slash("theme cyan", &mut d);
        assert_eq!(app.theme, ThemeMode::Cyan);

        app.slash("theme amber", &mut d);
        assert_eq!(app.theme, ThemeMode::Amber);

        app.slash("theme violet", &mut d);
        assert_eq!(app.theme, ThemeMode::Violet);

        // unknown theme
        app.slash("theme neon", &mut d);
        app.show_waiting_status_for_test();
        assert_eq!(app.theme, ThemeMode::Violet);
        assert!(app.status.as_ref().unwrap().contains("unknown theme"));

        d.engine.shutdown();
    }

    #[test]
    fn tab_cycles_permission_mode_in_composer_without_leaking_from_menus() {
        let dir = std::env::temp_dir().join(format!("rune-tab-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut d = crate::ui::test_driver("tab-mode");
        let mut app = App::for_test();
        app.project = dir.display().to_string();
        let session = d.open(&app.project).unwrap();
        app.session = Some(session);
        assert_eq!(app.mode, "ask");

        let pump = |app: &mut App, d: &mut Driver| {
            for event in d.events.try_iter() {
                app.on_event(event);
            }
        };

        // 1. In composer: Tab cycles ask -> auto -> full -> ask
        app.on_key(Key::Tab, &mut d);
        pump(&mut app, &mut d);
        assert_eq!(app.mode, "auto");
        app.on_key(Key::Tab, &mut d);
        pump(&mut app, &mut d);
        assert_eq!(app.mode, "full");
        app.on_key(Key::Tab, &mut d);
        pump(&mut app, &mut d);
        assert_eq!(app.mode, "ask");

        // 2. ShiftTab must NOT cycle mode
        app.on_key(Key::ShiftTab, &mut d);
        pump(&mut app, &mut d);
        assert_eq!(app.mode, "ask", "ShiftTab must not cycle mode");

        // 3. While typing a slash command, Tab autocompletes and must NOT cycle mode
        app.input = "/sett".into();
        app.cursor = 5;
        app.on_key(Key::Tab, &mut d);
        assert_eq!(app.input, "/settings");
        assert_eq!(
            app.mode, "ask",
            "tab completing command must not change permission mode"
        );
        app.input.clear();
        app.cursor = 0;

        // 4. In settings screen (menu), Tab navigates sections and must NOT cycle mode
        app.panel = Panel::Settings;
        app.preferences.tabs = true;
        app.on_key(Key::Tab, &mut d);
        assert!(
            !app.preferences.tabs,
            "tab should switch away from in_sections in settings"
        );
        assert_eq!(
            app.mode, "ask",
            "tab in settings must not leak to permission mode"
        );
        app.on_key(Key::Tab, &mut d);
        assert!(
            app.preferences.tabs,
            "tab should switch back to in_sections in settings"
        );
        assert_eq!(
            app.mode, "ask",
            "tab in settings must not leak to permission mode"
        );

        // 5. Tab is a global shortcut: every panel that does not use Tab for
        // its own navigation must still switch the permission mode. Settings
        // is the one exception, and it was covered above.
        for panel in [
            Panel::Tasks,
            Panel::Logs,
            Panel::Drafts,
            Panel::Help,
            Panel::Context,
            Panel::Shells,
        ] {
            app.mode = "ask".into();
            app.panel = panel;
            app.on_key(Key::Tab, &mut d);
            pump(&mut app, &mut d);
            assert_eq!(
                app.mode, "auto",
                "tab in {panel:?} must cycle the permission mode"
            );
        }

        app.mode = "ask".into();
        app.panel = Panel::None;

        // 6. Clicking composer top border line (Hit::Composer) must NOT cycle mode
        app.hits = vec![crate::ui::draw::Hit::Composer];
        app.press(1, 50, &mut d);
        assert_eq!(
            app.mode, "ask",
            "clicking composer top border line must not change permission mode"
        );

        d.engine.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classifier_slash_command_autocomplete_and_execution() {
        let dir = std::env::temp_dir().join(format!("rune-classifier-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut d = crate::ui::test_driver("classifier-slash");
        let mut app = App::for_test();
        app.project = dir.display().to_string();
        let session = d.open(&app.project).unwrap();
        app.session = Some(session);

        // 1. Autocomplete /class -> /classifier
        let hits = matches("/class");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "classifier");

        // 2. /classifier (status) sets note in footer status bar and does NOT pollute chat
        let blocks_before = app.blocks.len();
        app.slash("classifier", &mut d);
        assert_eq!(
            app.blocks.len(),
            blocks_before,
            "slash command must not add blocks to transcript"
        );
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("Classifier:")));
        assert!(
            app.status_at.is_some(),
            "note must set status_at timestamp for 8s timeout"
        );

        // 3. /classifier unknown subcommand shows usage
        app.slash("classifier foobar", &mut d);
        app.show_waiting_status_for_test();
        assert_eq!(
            app.blocks.len(),
            blocks_before,
            "unknown subcommand must not add blocks to transcript"
        );
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("Usage: /classifier")));

        // 4. Clicking a palette item fills the input line and does NOT submit or add blocks
        app.input = "/class".into();
        app.act(crate::ui::draw::Hit::Palette(0), 10, &mut d);
        assert_eq!(
            app.input, "/classifier ",
            "palette click must autocomplete into input field"
        );
        assert_eq!(
            app.blocks.len(),
            blocks_before,
            "palette click must not submit or add blocks to transcript"
        );

        d.engine.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn slash_palette_enter_autocompletes_argument_commands_without_submitting() {
        let mut d = test_driver("palette-enter-arg");
        let mut app = App::for_test();

        // 1. Type /se -> matches /set
        press(&mut app, &mut d, &typed("/se"));
        assert!(app.searching());
        assert_eq!(matches(&app.input)[0].0, "set");

        // Press Enter on /se -> must autocomplete to "/set " and show usage in footer status bar
        let blocks_before = app.blocks.len();
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(
            app.input, "/set ",
            "Enter on argument-taking command must autocomplete with trailing space"
        );
        assert_eq!(app.cursor, 5);
        assert_eq!(
            app.blocks.len(),
            blocks_before,
            "autocomplete must not add blocks to transcript"
        );
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("Usage: /set")));
        assert!(
            app.status_at.is_some(),
            "must set status_at timestamp for 8s timeout"
        );

        // Press Enter AGAIN while still "/set " without args -> must NOT submit, keep "/set ", and refresh note
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(
            app.input, "/set ",
            "Enter again without args must retain '/set '"
        );
        assert_eq!(
            app.blocks.len(),
            blocks_before,
            "Enter again must not add blocks to transcript"
        );
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("Usage: /set")));

        // Now user types argument and presses Enter -> should submit
        press(&mut app, &mut d, &typed("sampling.temperature=0.7"));
        assert_eq!(app.input, "/set sampling.temperature=0.7");
        press(&mut app, &mut d, &[Key::Enter]);
        assert!(
            app.input.is_empty(),
            "command with arguments must submit and clear input"
        );

        // 2. Type /att -> matches /attach
        let mut app = App::for_test();
        press(&mut app, &mut d, &typed("/att"));
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(
            app.input, "/attach ",
            "Enter on /att must autocomplete to '/attach '"
        );
        assert_eq!(app.cursor, 8);
        assert_eq!(app.blocks.len(), 0, "must not add blocks to transcript");
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("Usage: /attach")));

        // Press Enter AGAIN on "/attach " without path -> must NOT clear and must refresh note
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(
            app.input, "/attach ",
            "Enter again on '/attach ' must retain input"
        );
        assert_eq!(
            app.blocks.len(),
            0,
            "repeated Enter must never pollute chat transcript"
        );
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("Usage: /attach")));

        // 3. Type /det -> matches /detach
        let mut app = App::for_test();
        press(&mut app, &mut d, &typed("/det"));
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(
            app.input, "/detach ",
            "Enter on /det must autocomplete to '/detach '"
        );
        assert_eq!(app.cursor, 8);
        assert_eq!(app.blocks.len(), 0, "must not add blocks to transcript");
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("No files currently attached")));

        // Press Enter AGAIN on "/detach " without target -> must retain input and refresh note
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(
            app.input, "/detach ",
            "Enter again on '/detach ' must retain input"
        );
        assert_eq!(
            app.blocks.len(),
            0,
            "repeated Enter must never pollute chat transcript"
        );

        // 4. Type / on row 0 (> /attach) -> press Enter -> autocompletes to "/attach "
        let mut app = App::for_test();
        press(&mut app, &mut d, &typed("/"));
        assert_eq!(app.palette_row, 0);
        assert_eq!(matches(&app.input)[0].0, "attach");
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(
            app.input, "/attach ",
            "Enter on row 0 (> /attach) must autocomplete to '/attach '"
        );
        assert_eq!(app.blocks.len(), 0, "must not add blocks to transcript");
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("Usage: /attach")));

        // Press Enter again on "/attach "
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(
            app.input, "/attach ",
            "Enter again must keep '/attach ' in input"
        );
        assert_eq!(app.blocks.len(), 0, "repeated Enter must not push to chat");

        // 5. Type /mod -> matches /mode
        let mut app = App::for_test();
        press(&mut app, &mut d, &typed("/mod"));
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(
            app.input, "/mode ",
            "Enter on /mod must autocomplete to '/mode ' without switching mode"
        );
        assert_eq!(app.cursor, 6);
        assert_eq!(
            app.mode, "ask",
            "mode must not switch when autocompleting command"
        );
        // Press Enter again on "/mode "
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(app.input, "/mode ", "Enter again must keep '/mode '");
        assert_eq!(app.mode, "ask", "mode must still not switch on empty Enter");
        // Now type 'auto' and Enter; the existing usage note keeps its read interval.
        press(&mut app, &mut d, &typed("auto"));
        press(&mut app, &mut d, &[Key::Enter]);
        app.show_waiting_status_for_test();
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("Switching mode to auto")));

        // 6. Type /the -> matches /theme
        let mut app = App::for_test();
        let theme_before = app.theme;
        press(&mut app, &mut d, &typed("/the"));
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(
            app.input, "/theme ",
            "Enter on /the must autocomplete to '/theme ' without switching theme"
        );
        assert_eq!(app.cursor, 7);
        assert_eq!(
            app.theme, theme_before,
            "theme must not switch when autocompleting command"
        );
        // Press Enter again on "/theme "
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(app.input, "/theme ", "Enter again must keep '/theme '");
        assert_eq!(
            app.theme, theme_before,
            "theme must still not switch on empty Enter"
        );
        // Now type 'cyan' and Enter
        press(&mut app, &mut d, &typed("cyan"));
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(app.theme, super::super::theme::ThemeMode::Cyan);

        // 7. Type /class -> matches /classifier
        let mut app = App::for_test();
        press(&mut app, &mut d, &typed("/class"));
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(
            app.input, "/classifier ",
            "Enter on /class must autocomplete to '/classifier ' without disappearing"
        );
        assert_eq!(app.cursor, 12);
        // Press Enter again on "/classifier "
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(
            app.input, "/classifier ",
            "Enter again must keep '/classifier ' in input field"
        );

        // 8. /tasks is gone from COMMANDS (ctrl+t opens the plan); /undo is
        // the one door to the undo history (owner, 2026-10-08).
        assert!(
            matches("/tasks").is_empty(),
            "/tasks must be removed from slash commands"
        );
        assert!(
            matches("/plan").is_empty(),
            "/plan must be removed from slash commands"
        );
        assert!(
            matches("/undo").iter().any(|c| c.0 == "undo"),
            "/undo opens the undo history"
        );
    }

    #[test]
    fn exact_match_precedence_over_prefix_and_chevron_stability() {
        let mut d = test_driver("exact-match-chevron");

        // 1. /mode vs /model:
        // When typing "/mod", both match prefix: mode (alphabetically first) at 0, model at 1
        let hits_mod = matches("/mod");
        assert_eq!(hits_mod[0].0, "mode");
        assert_eq!(hits_mod[1].0, "model");

        // When typing "/mode", exact match for "mode" has rank 0, while "model" (description match) has rank 3.
        let hits_mode = matches("/mode");
        assert_eq!(hits_mode[0].0, "mode");

        // When space is typed "/mode ", ONLY "mode" matches — "model" is excluded completely!
        let hits_mode_space = matches("/mode ");
        assert_eq!(hits_mode_space.len(), 1);
        assert_eq!(hits_mode_space[0].0, "mode");

        // 2. /set vs /session vs /settings:
        // When typing "/se", set is at 0 (len 3), session is at 1 (len 7), settings is at 2 (len 8)
        let hits_se = matches("/se");
        assert_eq!(hits_se[0].0, "set");
        assert_eq!(hits_se[1].0, "session");
        assert_eq!(hits_se[2].0, "settings");

        // When typing "/set", exact match "set" is at 0, "settings" is at 1
        let hits_set = matches("/set");
        assert_eq!(hits_set[0].0, "set");
        assert_eq!(hits_set[1].0, "settings");

        // When space is typed "/set ", ONLY "set" matches — "settings" is excluded completely!
        let hits_set_space = matches("/set ");
        assert_eq!(hits_set_space.len(), 1);
        assert_eq!(hits_set_space[0].0, "set");

        // 3. User interaction: type "/mode" and press Enter twice
        let mut app = App::for_test();
        press(&mut app, &mut d, &typed("/mode"));
        assert_eq!(app.palette_row, 0, "chevron should point at row 0 (mode)");
        assert_eq!(matches(&app.input)[0].0, "mode");

        // First Enter -> autocompletes to "/mode " and resets palette_row to 0
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(app.input, "/mode ");
        assert_eq!(app.palette_row, 0);
        assert_eq!(app.panel, Panel::None, "must NOT open model picker");

        // Second Enter -> retains "/mode " and refreshes tip, palette_row stays 0, must NOT open model picker
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(app.input, "/mode ");
        assert_eq!(app.palette_row, 0);
        assert_eq!(
            app.panel,
            Panel::None,
            "second Enter must NOT trigger /model"
        );

        // 4. User interaction: navigate with Down arrow, then autocomplete /mode
        let mut app = App::for_test();
        press(&mut app, &mut d, &typed("/"));
        // Move down several rows
        press(&mut app, &mut d, &[Key::Down, Key::Down, Key::Down]);
        assert_eq!(app.palette_row, 3);
        // Type "mode"
        press(&mut app, &mut d, &typed("mode"));
        assert_eq!(
            app.palette_row, 0,
            "palette_row must reset to 0 upon typing"
        );
        assert_eq!(matches(&app.input)[0].0, "mode");
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(app.input, "/mode ");
        assert_eq!(app.palette_row, 0);
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(app.input, "/mode ");
        assert_eq!(app.palette_row, 0);
        assert_eq!(
            app.panel,
            Panel::None,
            "must not open settings/model picker"
        );

        // 5. User interaction: type "/set" and press Enter twice
        let mut app = App::for_test();
        press(&mut app, &mut d, &typed("/set"));
        assert_eq!(app.palette_row, 0, "chevron points at 'set'");
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(app.input, "/set ");
        assert_eq!(app.palette_row, 0);
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(app.input, "/set ");
        assert_eq!(app.palette_row, 0);
        assert_eq!(app.panel, Panel::None, "must NOT open /settings");
    }

    #[test]
    fn large_directory_autocomplete_keeps_all_options_scrolls_fast_and_updates_live() {
        let dir = std::env::temp_dir().join(format!("rune-perf-palette-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("skill_pkg")).unwrap();
        std::fs::write(
            dir.join("skill_pkg/SKILL.md"),
            "---\nname: skill_pkg\ndescription: test\n---\nhi\n",
        )
        .unwrap();
        std::fs::write(dir.join("my spaced file.txt"), "spaced").unwrap();
        for i in 0..1500 {
            std::fs::write(dir.join(format!("item_{i:04}.txt")), "x").unwrap();
        }

        let mut d = test_driver("perf-palette");
        let mut app = App::for_test();
        app.project = dir.display().to_string();

        // 1. All 1500+ options remain present (no 200-item truncation)
        app.input = "/attach ".into();
        app.cursor = app.input.len();
        let items = app.current_palette_items();
        assert!(
            items.len() >= 1502,
            "expected all options (>=1502), got {}",
            items.len()
        );

        // 2. Spamming 250 Key::Down scroll events hits cache cleanly with minimal latency
        let started = Instant::now();
        for _ in 0..250 {
            press(&mut app, &mut d, &[Key::Down]);
        }
        let elapsed = started.elapsed();
        assert_eq!(app.palette_row, 249);
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "scrolling 250 steps over 1500+ options took too long: {elapsed:?}"
        );

        // 3. Also verify `! ls ` mode keeps all options and scrolls cleanly
        app.input = "! ls ".into();
        app.cursor = app.input.len();
        app.palette_row = 0;
        app.palette_picked = false;
        let shell_items = app.current_palette_items();
        assert!(shell_items.len() >= 1502);
        let shell_started = Instant::now();
        for _ in 0..250 {
            press(&mut app, &mut d, &[Key::Down]);
        }
        assert_eq!(app.palette_row, 249);
        assert!(
            shell_started.elapsed() < std::time::Duration::from_millis(500),
            "! ls scrolling took too long"
        );

        // 4. Creating a new file while palette is open updates options immediately
        app.input = "/attach ".into();
        app.cursor = app.input.len();
        app.palette_row = 0;
        let _ = app.current_palette_items();
        std::fs::write(dir.join("zzz_created_live.txt"), "new").unwrap();
        let refreshed = app.current_palette_items();
        assert!(
            refreshed
                .iter()
                .any(|i| i.custom_label.as_deref() == Some("/attach zzz_created_live.txt")),
            "newly created file must appear immediately"
        );

        // 5. `/attach` with spaces executes on Enter relative to app.project
        //    (backslash-escaped on Unix, quoted on Windows where `\` is a path separator)
        app.input = if runeengine::platform::OS == runeengine::platform::Os::Windows {
            "/attach \"my spaced file.txt\""
        } else {
            "/attach my\\ spaced\\ file.txt"
        }
        .into();
        app.cursor = app.input.len();
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(
            app.attached.len(),
            1,
            "spaced /attach must attach the file on Enter (input={:?}, status={:?})",
            app.input,
            app.status
        );
        assert_eq!(app.attached[0].name, "my spaced file.txt");

        // 6. `/skills install skill_pkg/` lets Enter execute instead of trapping inside SKILL.md
        app.input = "/skills install skill_pkg/".into();
        app.cursor = app.input.len();
        let skill_items = app.current_palette_items();
        assert!(
            !skill_items
                .iter()
                .any(|i| i.custom_label.as_deref() == Some("/skills install skill_pkg/SKILL.md")),
            "valid skill folder must not trap Enter inside SKILL.md: {:?}",
            skill_items
                .iter()
                .map(|i| i.custom_label.clone())
                .collect::<Vec<_>>()
        );

        let _ = std::fs::remove_dir_all(&dir);
        d.engine.shutdown();
    }

    #[test]
    fn command_palette_trigger_requires_valid_command_intent() {
        // 1. Valid command prefix: matches command
        assert!(!matches("/attach").is_empty());
        assert_eq!(matches("/attach")[0].0, "attach");

        // 2. Command with argument requirement followed by space: matches command
        assert!(!matches("/attach ").is_empty());
        assert_eq!(matches("/attach ")[0].0, "attach");
        assert!(!matches("/attach src").is_empty());

        // 3. Command without argument requirement followed by space: no match (no command intent)
        assert!(matches("/help foo").is_empty());
        assert!(matches("/panel bar").is_empty());
        assert!(matches("/quit now").is_empty());

        // 4. Slash followed by whitespace or duplicate slashes: no match
        assert!(matches("/ ").is_empty());
        assert!(matches("/   ").is_empty());
        assert!(matches("//").is_empty());
        assert!(matches("///").is_empty());

        // 5. Prose or filesystem paths containing slash: attached slashes never match,
        // while standalone slash tokens preceded by whitespace do match.
        assert!(matches("a/").is_empty());
        assert!(matches("test /").len() == COMMANDS.len());
        assert!(matches("fdafadasdasda / ").is_empty());
        assert!(matches("fdafadasdasda / dasdasdas").is_empty());
        assert_eq!(matches("fdafadasdasda / dasdasdas /sk")[0].0, "skill");
        assert!(matches("fdafadasdasda / dasdasdas/").is_empty());
        assert!(matches("fdafadasdasda / dasdasdas/sk").is_empty());
        assert!(matches("/usr/bin/env").is_empty());
        assert!(matches("/home/user/model").is_empty());
        assert!(matches("/var/log/syslog").is_empty());
        assert!(matches("/m bar").is_empty());

        // 6. Question mark prefix: ? alone matches help, ? with space or question text does not
        assert_eq!(matches("?")[0].0, "help");
        assert!(matches("? ").is_empty());
        assert!(matches("??").is_empty());
        assert!(matches("?help").is_empty());
        assert!(matches("? why did this fail").is_empty());
    }

    #[test]
    fn mid_text_slash_palette_completes_only_the_slash_token_without_erasing_prefix() {
        let mut d = test_driver("mid-text-slash");
        let mut app = App::for_test_with(serde_json::json!({
            "settings": { "provider": "mimo", "model": "mimo-v2.5-pro" }
        }));

        // Scenario 1: "fdafadasdasda /" opens palette
        press(&mut app, &mut d, &typed("fdafadasdasda /"));
        assert!(app.searching());

        // Scenario 2: adding a space hides palette
        press(&mut app, &mut d, &typed(" "));
        assert!(!app.searching());

        // Scenario 3: typing word after space keeps palette hidden
        press(&mut app, &mut d, &typed("dasdasdas"));
        assert!(!app.searching());

        // Scenario 4: typing " /sk" reopens palette matching /skill then /skills
        press(&mut app, &mut d, &typed(" /sk"));
        assert!(app.searching());
        assert_eq!(matches_at(&app.input, app.cursor)[0].0, "skill");

        // Tab completes only "/sk" -> "/skill", preserving everything before it
        press(&mut app, &mut d, &[Key::Tab]);
        assert_eq!(app.input, "fdafadasdasda / dasdasdas /skill");
        assert_eq!(app.cursor, app.input.len());

        // Second Tab cycles to "/skills"
        press(&mut app, &mut d, &[Key::Tab]);
        assert_eq!(app.input, "fdafadasdasda / dasdasdas /skills");

        // Enter executes `/skills` (preserving the prose prefix) rather than sending
        // an unfinished `/command` as chat when the option pointer is active.
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(app.panel, Panel::Capabilities);
        assert_eq!(app.input, "fdafadasdasda / dasdasdas ");
        assert!(
            app.blocks.is_empty(),
            "command execution must not send chat"
        );
        app.show_panel(Panel::None);
        app.input.clear();
        app.cursor = 0;
        app.input_editor.reset();

        // Invalid subcommand after a mid-text command closes palette and sends as chat
        press(&mut app, &mut d, &typed("abc /mode invalidsub"));
        assert!(!app.searching());
        press(&mut app, &mut d, &[Key::Enter]);
        assert!(app.blocks.iter().any(
            |b| matches!(b, super::super::blocks::Block::User { text, .. }
                if text == "abc /mode invalidsub")
        ));

        // Scenario 5 & 6: attached slash "dasdasdas/" or "dasdasdas/sk" does not open palette
        press(&mut app, &mut d, &typed("dasdasdas/"));
        assert!(!app.searching());
        press(&mut app, &mut d, &typed("sk"));
        assert!(!app.searching());
    }

    #[test]
    fn mid_text_slash_subcommands_trailing_spaces_and_description_matches() {
        let mut d = test_driver("slash-subcommands-and-spaces");
        let mut app = App::for_test_with(serde_json::json!({
            "settings": { "provider": "mimo", "model": "mimo-v2.5-pro" }
        }));

        // 1. Trailing space on no-arg command at start or mid-text keeps option open and Enter runs it
        press(&mut app, &mut d, &typed("abc /settings "));
        assert!(
            app.searching(),
            "trailing space after /settings must keep option visible"
        );
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(app.panel, Panel::Settings);
        assert_eq!(app.input, "abc ");
        assert!(app.blocks.is_empty());
        app.show_panel(Panel::None);
        app.input.clear();
        app.cursor = 0;

        // 2. Mid-text prefix `abc /sett` + Enter executes `/settings`
        press(&mut app, &mut d, &typed("abc /sett"));
        assert!(app.searching());
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(app.panel, Panel::Settings);
        assert_eq!(app.input, "abc ");
        assert!(app.blocks.is_empty());
        app.show_panel(Panel::None);
        app.input.clear();
        app.cursor = 0;

        // 3. Mid-text command requiring/accepting subcommand: `abc /mode ` keeps subcommand options open
        press(&mut app, &mut d, &typed("abc /mode "));
        assert!(app.searching());
        let items = palette_items(&app.input, app.cursor);
        assert!(items.iter().any(|i| i.subcommand == Some("auto")));
        press(&mut app, &mut d, &[Key::Enter]);
        // Does NOT send chat and keeps option visible
        assert!(app.blocks.is_empty());
        assert!(app.searching());
        assert_eq!(app.input, "abc /mode ");

        // Typing valid subcommand `auto` and Enter executes `/mode auto` and preserves `abc `
        press(&mut app, &mut d, &typed("auto"));
        assert!(app.searching());
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(app.mode, "auto");
        assert_eq!(app.input, "abc ");
        assert!(app.blocks.is_empty());
        app.input.clear();
        app.cursor = 0;

        // 4. Description-only match (`abc /file`) opens palette with NO pre-selected pointer,
        // so Enter sends prose unless the user arrows down to pick a command.
        press(&mut app, &mut d, &typed("abc /file"));
        assert!(app.searching());
        let desc_items = palette_items(&app.input, app.cursor);
        assert!(!desc_items.is_empty());
        assert!(palette_selected(&desc_items, app.palette_picked, app.palette_row).is_none());
        press(&mut app, &mut d, &[Key::Enter]);
        assert!(app.blocks.iter().any(
            |b| matches!(b, super::super::blocks::Block::User { text, .. } if text == "abc /file")
        ));

        // 5. Same description-only match when user explicitly presses Down -> pointer active -> Enter executes
        press(&mut app, &mut d, &typed("abc /every"));
        assert!(app.searching());
        press(&mut app, &mut d, &[Key::Down]);
        let picked_items = palette_items(&app.input, app.cursor);
        assert_eq!(
            palette_selected(&picked_items, app.palette_picked, app.palette_row),
            Some(0)
        );
        let _expected_verb = picked_items[0].verb;
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(app.panel, Panel::Help);
        assert_eq!(app.input, "abc ");
    }

    #[test]
    fn shell_and_slash_path_autocomplete_scenarios() {
        let dir = std::env::temp_dir().join(format!("rune-autocomplete-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("subfolder/inner")).unwrap();
        std::fs::write(dir.join("subfolder/file1.txt"), "hello").unwrap();
        std::fs::write(dir.join("root_file.rs"), "fn main() {}").unwrap();
        std::fs::write(dir.join(".hidden_file"), "secret").unwrap();

        let mut d = test_driver("shell-slash-autocomplete");
        let mut app = App::for_test();
        app.project = dir.display().to_string();

        let sep = std::path::MAIN_SEPARATOR;
        let expected_sub = format!("subfolder{sep}");
        let expected_inner = format!("subfolder{sep}inner{sep}");
        let expected_file = format!("subfolder{sep}file1.txt");

        // 1. In shell mode (! ), typing "! " or "! ls " opens path autocomplete for current dir
        app.input = "! ls ".into();
        app.cursor = app.input.len();
        assert!(app.searching());
        let items = app.current_palette_items();
        assert!(items
            .iter()
            .any(|i| i.custom_label.as_deref() == Some(expected_sub.as_str())));
        assert!(items
            .iter()
            .any(|i| i.custom_label.as_deref() == Some("root_file.rs")));
        assert!(
            !items
                .iter()
                .any(|i| i.custom_label.as_deref() == Some(".hidden_file")),
            "hidden excluded unless prefix has dot"
        );

        // 2. Typing subfolder/ navigates into directory
        app.input = format!("! ls {expected_sub}");
        app.cursor = app.input.len();
        assert!(app.searching());
        let sub_items = app.current_palette_items();
        assert!(sub_items
            .iter()
            .any(|i| i.custom_label.as_deref() == Some(expected_inner.as_str())));
        assert!(sub_items
            .iter()
            .any(|i| i.custom_label.as_deref() == Some(expected_file.as_str())));

        // 3. Tab on folder completes with trailing separator so next level is immediately browsable
        app.input = "! ls sub".into();
        app.cursor = app.input.len();
        press(&mut app, &mut d, &[Key::Tab]);
        assert_eq!(app.input, format!("! ls {expected_sub}"));
        assert!(app.searching());

        // 4. In shell mode, typing command name prefix (! ech or ! c) matches shell commands
        app.input = "! ech".into();
        app.cursor = app.input.len();
        assert!(app.searching());
        let cmd_items = app.current_palette_items();
        assert!(cmd_items
            .iter()
            .any(|i| i.custom_label.as_deref() == Some("echo")));

        // Tab on command completes the command name with a trailing space
        press(&mut app, &mut d, &[Key::Tab]);
        assert_eq!(app.input, "! echo ");

        // Native Enter behavior on partial path: selects folder instead of submitting `!/...`
        app.input = "! sub".into();
        app.cursor = app.input.len();
        // Command position without path stays non-strong (Enter executes); with path prefix (`! ls sub`) Enter selects!
        app.input = "! ls sub".into();
        app.cursor = app.input.len();
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(app.input, format!("! ls {expected_sub}"));

        // Manual shell submission does NOT push a duplicate Block::User chat box
        app.input = "! echo hello".into();
        app.cursor = app.input.len();
        let blocks_before = app.blocks.len();
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(
            app.blocks.len(),
            blocks_before,
            "manual shell must not draw a duplicate user chat box"
        );

        // 5. Slash command /attach with path autocomplete
        app.input = "/attach ".into();
        app.cursor = app.input.len();
        assert!(app.searching());
        let attach_items = app.current_palette_items();
        let expected_attach_sub = format!("/attach {expected_sub}");
        assert!(attach_items
            .iter()
            .any(|i| i.custom_label.as_deref() == Some(expected_attach_sub.as_str())));
        assert!(attach_items
            .iter()
            .any(|i| i.custom_label.as_deref() == Some("/attach root_file.rs")));

        // 6. Subcommands expecting path (/skills install, /mcp import)
        app.input = "/skills install ".into();
        app.cursor = app.input.len();
        assert!(app.searching());
        let skill_items = app.current_palette_items();
        let expected_skill_sub = format!("/skills install {expected_sub}");
        assert!(skill_items
            .iter()
            .any(|i| i.custom_label.as_deref() == Some(expected_skill_sub.as_str())));

        let _ = std::fs::remove_dir_all(&dir);
        d.engine.shutdown();
    }

    #[test]
    fn slash_commands_feedback_and_zero_chat_pollution() {
        let mut d = test_driver("cmd-feedback");
        let mut app = App::for_test();

        // 1. /verbose toggles and updates status in footer with 8s timeout, ZERO chat blocks
        assert!(!app.verbose);
        app.slash("verbose", &mut d);
        assert!(app.verbose);
        assert_eq!(
            app.blocks.len(),
            0,
            "verbose toggle must not add blocks to transcript"
        );
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("Verbose mode on")));
        assert!(app.status_at.is_some(), "must set status_at for 8s timeout");

        app.slash("verbose", &mut d);
        assert!(
            app.status
                .as_ref()
                .is_some_and(|s| s.contains("Verbose mode on")),
            "first message must remain readable"
        );
        app.show_waiting_status_for_test();
        assert!(!app.verbose);
        assert_eq!(
            app.blocks.len(),
            0,
            "verbose toggle must not add blocks to transcript"
        );
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("Verbose mode off")));

        // 2. /panel toggles and updates status in footer, ZERO chat blocks
        app.sidebar = false;
        assert!(!app.sidebar);
        app.slash("panel", &mut d);
        app.show_waiting_status_for_test();
        assert!(app.sidebar);
        assert_eq!(
            app.blocks.len(),
            0,
            "panel toggle must not add blocks to transcript"
        );
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("Session panel")));

        // 3. /set without args keeps input and shows usage in footer, ZERO chat blocks
        app.slash("set", &mut d);
        app.show_waiting_status_for_test();
        assert_eq!(app.input, "/set ");
        assert_eq!(
            app.blocks.len(),
            0,
            "set without args must not add blocks to transcript"
        );
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("Usage: /set key=value")));

        // 4. /attach without args keeps input and shows usage in footer, ZERO chat blocks
        app.slash("attach", &mut d);
        app.show_waiting_status_for_test();
        assert_eq!(app.input, "/attach ");
        assert_eq!(
            app.blocks.len(),
            0,
            "attach without args must not add blocks to transcript"
        );
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("Usage: /attach <path>")));

        // 5. /detach without args keeps input and shows footer note, ZERO chat blocks
        app.slash("detach", &mut d);
        app.show_waiting_status_for_test();
        assert_eq!(app.input, "/detach ");
        assert_eq!(
            app.blocks.len(),
            0,
            "detach without args must not add blocks to transcript"
        );
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("No files currently attached")));

        // 6. /mode with explicit mode name
        app.slash("mode auto", &mut d);
        app.show_waiting_status_for_test();
        assert_eq!(
            app.blocks.len(),
            0,
            "mode switch must not add blocks to transcript"
        );
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("Switching mode to auto")));

        app.slash("mode full", &mut d);
        app.show_waiting_status_for_test();
        assert_eq!(
            app.blocks.len(),
            0,
            "mode switch must not add blocks to transcript"
        );
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("Switching mode to full")));

        app.slash("mode invalid", &mut d);
        app.show_waiting_status_for_test();
        assert_eq!(
            app.blocks.len(),
            0,
            "invalid mode must not add blocks to transcript"
        );
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("Unknown mode 'invalid'")));

        // 7. /theme cycles or sets theme, ZERO chat blocks
        app.slash("theme", &mut d);
        app.show_waiting_status_for_test();
        assert_eq!(
            app.blocks.len(),
            0,
            "theme change must not add blocks to transcript"
        );
        assert!(app.status.as_ref().is_some_and(|s| s.contains("Theme:")));

        // 8. Unknown command shows footer note, ZERO chat blocks
        app.slash("invalid_command", &mut d);
        app.show_waiting_status_for_test();
        assert_eq!(
            app.blocks.len(),
            0,
            "unknown command must not add blocks to transcript"
        );
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("Unknown command: /invalid_command")));
    }

    /// Owner, 2026-10-15: the levels `/thinking on` names are the model's
    /// own, as the engine lists them — never three written into the text.
    #[test]
    fn thinking_on_names_the_levels_the_model_offers() {
        let mut d = test_driver("thinking-on-levels");
        let mut app = App::for_test_with(serde_json::json!({
            "settings": { "provider": "9router", "model": "ag/gemini-3.8-flash-high", "thinking": false },
            "knobs": [
                { "key": "thinking", "label": "Thinking", "kind": "bool" },
                { "key": "effort", "label": "Effort", "kind": "choice", "choices":
                    ["off", "minimal", "low", "medium", "high", "xhigh", "max"] }
            ]
        }));
        app.slash("thinking on", &mut d);
        let status = app.status.clone().unwrap_or_default();
        assert!(
            status.contains("/thinking minimal|low|medium|high|xhigh|max"),
            "what to type comes first: {status}"
        );
        assert!(status.contains("/thinking off"), "{status}");
        assert!(app.thinking());
        assert_eq!(app.effort(), Some("minimal"));
        d.engine.shutdown();
    }

    #[test]
    fn thinking_command_and_alt_t_cycling() {
        let mut d = test_driver("thinking-test");
        let mut app = App::for_test_with(serde_json::json!({
            "settings": { "provider": "openrouter", "model": "test-effort-model", "thinking": false },
            "knobs": [
                { "key": "thinking", "label": "Thinking", "kind": "bool" },
                { "key": "effort", "label": "Effort", "kind": "choice", "choices": ["off", "low", "medium", "high"] }
            ]
        }));

        // 1. Initial test state has thinking=false, effort=None
        assert!(!app.thinking());
        assert_eq!(app.effort(), None);

        // 2. Alt+T cycles thinking from off -> low for model with effort choices
        //    No status note — the composer header indicator is the visual feedback
        app.on_key(Key::Alt('t'), &mut d);
        assert!(app.thinking());
        assert_eq!(app.effort(), Some("low"));

        // 3. /thinking on directs user to effort levels / Alt+T
        app.slash("thinking on", &mut d);
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("Specify an effort level")));

        // 4. /thinking high applies effort high
        app.slash("thinking high", &mut d);
        assert_eq!(app.effort(), Some("high"));

        // 5. /thinking off applies thinking off
        app.slash("thinking off", &mut d);
        assert!(!app.thinking());

        // 6. Binary reasoning model (e.g. 9router kr/claude-opus-5-thinking) toggles on,
        //    but cannot be turned off because thinking is mandatory for intrinsic models
        let mut binary_app = App::for_test_with(serde_json::json!({
            "settings": { "provider": "9router", "model": "kr/claude-opus-5-thinking", "thinking": false },
            "thinking_required": true,
            "knobs": [
                { "key": "thinking", "label": "Thinking", "kind": "bool" }
            ],
            "suppressed": [
                { "key": "effort", "reason": "this model has no effort levels", "permanent": true }
            ]
        }));
        binary_app.on_key(Key::Alt('t'), &mut d);
        assert!(binary_app.thinking());
        binary_app.on_key(Key::Alt('t'), &mut d);
        // Thinking cannot be turned off for intrinsic thinking models
        assert!(binary_app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("mandatory")));
        assert!(
            binary_app.thinking(),
            "intrinsic thinking model must stay on"
        );

        // 7. /model tips
        let mut empty_app = App::for_test();
        empty_app.slash("model", &mut d);
        assert_eq!(empty_app.panel, Panel::Settings);
    }

    #[test]
    fn rapid_thinking_effort_cycling_does_not_glitch_or_bounce_back_on_stale_ack() {
        let mut d = test_driver("rapid-effort-cycling");
        let mut app = App::for_test_with(serde_json::json!({
            "settings": { "provider": "openrouter", "model": "test-effort-model", "thinking": true, "effort": "low" },
            "knobs": [
                { "key": "thinking", "label": "Thinking", "kind": "bool" },
                { "key": "effort", "label": "Effort", "kind": "choice", "choices": ["off", "low", "medium", "high"] }
            ]
        }));

        assert_eq!(app.effort(), Some("low"));

        // Alt+T once -> medium (debounced, 0 IPC yet)
        app.on_key(Key::Alt('t'), &mut d);
        assert_eq!(app.effort(), Some("medium"));
        assert!(app.preferences.has_deferred_apply());
        assert!(settings::flush_deferred(&mut app, &mut d, true));
        let first_token = app.preferences.serial;

        // Alt+T immediately again -> high (optimistic while request 1 is in flight)
        app.on_key(Key::Alt('t'), &mut d);
        assert_eq!(app.effort(), Some("high"));
        assert!(app.preferences.has_deferred_apply());

        // Stale Ack from request 1 arrives carrying older "medium" state -> must NOT revert optimistic "high"
        let session = app.session.unwrap();
        let stale_ack_data = serde_json::json!({
            "settings": { "provider": "openrouter", "model": "test-effort-model", "thinking": true, "effort": "medium" }
        });
        crate::ui::settings::ack(
            &mut app,
            crate::ui::settings::Request {
                token: first_token,
                session: Some(session),
                origin: crate::ui::settings::Page::Overview,
                editor: None,
                operation: crate::ui::settings::Operation::Setting(Some("effort".into())),
                before: None,
            },
            true,
            None,
            Some(stale_ack_data),
        );
        assert_eq!(
            app.effort(),
            Some("high"),
            "stale Ack from earlier request must not overwrite pending optimistic effort"
        );
        assert!(settings::flush_deferred(&mut app, &mut d, true));
        let second_token = app.preferences.serial;
        assert!(second_token > first_token);

        // Effort MUST remain "high", never bouncing back to "medium"
        assert_eq!(app.effort(), Some("high"));
    }

    #[test]
    fn submit_while_tool_active_queues_without_cancelling_tool() {
        let mut d = test_driver("submit-tool-active");
        let mut app = App::for_test_with(serde_json::json!({
            "settings": { "provider": "mimo", "model": "mimo-v2.5-pro" }
        }));
        app.busy = true;
        let mut tool =
            super::super::blocks::Tool::new("t1".into(), "inspect_file".into(), "reading".into());
        tool.state = super::super::blocks::ToolState::Running;
        app.blocks.push(super::super::blocks::Block::of(tool));

        press(&mut app, &mut d, &typed("new request during tool"));
        press(&mut app, &mut d, &[Key::Enter]);

        assert_eq!(app.blocks.len(), 2);
        assert!(matches!(
            app.blocks[0],
            super::super::blocks::Block::Tool(_)
        ));
        assert_eq!(
            app.blocks[0].tool().unwrap().state,
            super::super::blocks::ToolState::Running
        );
        assert!(matches!(
            app.blocks[1],
            super::super::blocks::Block::User { .. }
        ));
        assert!(app.queued_prompt.is_some());
        assert_eq!(
            app.queued_prompt.as_ref().unwrap().steers[0].text,
            "new request during tool"
        );

        // Tool completes normally and reports result into app.blocks[0]
        app.on_event(runeengine::proto::Event::ToolResult {
            session: app.session.unwrap(),
            id: "t1".into(),
            ok: true,
            summary: "read 50 lines".into(),
            content: "file content".into(),
            detail: None,
            at: 0,
        });
        assert_eq!(
            app.blocks[0].tool().unwrap().state,
            super::super::blocks::ToolState::Ok
        );
        assert_eq!(app.blocks[0].tool().unwrap().summary, "read 50 lines");

        // The turn ends: nothing is sent again (the engine holds the message,
        // and starts it itself); it waits on screen until the engine says it
        // took it.
        let sent = app.awaiting.len();
        app.busy = false;
        app.on_event(runeengine::proto::Event::TurnStart {
            session: app.session.unwrap(),
            turn: 2,
            text: Some("new request during tool".into()),
            notification: false,
            media: Vec::new(),
            at: 0,
        });
        assert_eq!(app.awaiting.len(), sent, "the message was not sent twice");
        assert!(app.queued_prompt.is_none());
        assert_eq!(
            app.blocks
                .iter()
                .filter(|b| matches!(b, super::super::blocks::Block::User { .. }))
                .count(),
            1,
            "and it is drawn once"
        );
    }

    #[test]
    fn submit_while_text_streaming_queues_and_preserves_order() {
        let mut d = test_driver("submit-text-streaming");
        let mut app = App::for_test_with(serde_json::json!({
            "settings": { "provider": "mimo", "model": "mimo-v2.5-pro" }
        }));
        app.busy = true;
        app.blocks.push(super::super::blocks::Block::Text {
            text: "partial response".into(),
        });

        press(&mut app, &mut d, &typed("steer request"));
        press(&mut app, &mut d, &[Key::Enter]);

        assert_eq!(app.blocks.len(), 2);
        assert!(matches!(
            app.blocks[0],
            super::super::blocks::Block::Text { .. }
        ));
        assert!(matches!(
            app.blocks[1],
            super::super::blocks::Block::User { .. }
        ));
        assert_eq!(
            app.queued_prompt.as_ref().unwrap().steers[0].text,
            "steer request"
        );

        // Further text delta appends to the Block::Text before the user block
        app.append_text(" continued");
        if let super::super::blocks::Block::Text { text } = &app.blocks[0] {
            assert_eq!(text, "partial response continued");
        } else {
            panic!("expected Block::Text at index 0");
        }
        assert!(matches!(
            app.blocks[1],
            super::super::blocks::Block::User { .. }
        ));

        // The engine starts the waiting message itself; the window only
        // recognises it.
        app.busy = false;
        app.on_event(runeengine::proto::Event::TurnStart {
            session: app.session.unwrap(),
            turn: 2,
            text: Some("steer request".into()),
            notification: false,
            media: Vec::new(),
            at: 0,
        });
        assert!(app.queued_prompt.is_none());
    }

    /// A message the engine refuses (an attachment gone, the session closed)
    /// was never sent: it leaves the queue and the screen, and its words come
    /// back to the composer ahead of whatever was typed since — never lost.
    #[test]
    fn a_refused_message_leaves_the_screen_and_its_words_come_back_first() {
        let mut d = test_driver("refused-message");
        let mut app = App::for_test_with(serde_json::json!({
            "settings": { "provider": "mimo", "model": "mimo-v2.5-pro" }
        }));
        press(&mut app, &mut d, &typed("first message"));
        press(&mut app, &mut d, &[Key::Enter]);
        let id = app
            .awaiting
            .iter()
            .find(|(_, what)| matches!(what, crate::ui::Awaiting::Prompt { .. }))
            .map(|(id, _)| *id)
            .expect("the message was sent");
        assert!(app.queued_prompt.is_some());
        press(&mut app, &mut d, &typed("typed since"));
        app.on_event(runeengine::proto::Event::Ack {
            id,
            ok: false,
            error: Some("invalid: an attachment is gone".into()),
            data: None,
        });
        assert!(app.queued_prompt.is_none());
        assert!(!app
            .blocks
            .iter()
            .any(|b| matches!(b, super::super::blocks::Block::User { .. })));
        assert_eq!(app.input, "first message\ntyped since");
    }

    /// The promotion's ack hands the session over: what was already sent
    /// leaves the composer, its text and its attachments alike. Anything left
    /// behind stands in front of Enter and is sent a second time (the owner's
    /// duplicate turn, 2026-12-24).
    /// Shift+Tab is the Shells panel's mode cycle — auto → screen → entry →
    /// auto — and acts only while that panel is open, so it stays focus, form
    /// and Settings navigation everywhere else (owner, 2026-12-24).
    #[test]
    fn shift_tab_cycles_the_shells_scroll_mode_only_in_that_panel() {
        let mut d = test_driver("shells-mode-cycle");
        let mut app = App::for_test();
        app.panel = Panel::Shells;

        app.on_key(Key::ShiftTab, &mut d);
        assert_eq!(app.shell_scroll(), super::super::ShellScroll::Screen);
        app.on_key(Key::ShiftTab, &mut d);
        assert_eq!(app.shell_scroll(), super::super::ShellScroll::Entry);
        app.on_key(Key::ShiftTab, &mut d);
        assert_eq!(app.shell_scroll(), super::super::ShellScroll::Auto);

        app.panel = Panel::None;
        app.on_key(Key::ShiftTab, &mut d);
        assert_eq!(
            app.shell_scroll(),
            super::super::ShellScroll::Auto,
            "Shift+Tab must not cycle outside the Shells panel"
        );
    }

    #[test]
    fn the_promotion_ack_clears_what_was_sent() {
        let mut d = test_driver("promotion-ack-clears");
        let mut app = App::for_test();
        app.session = None;

        let dir = std::env::temp_dir().join(format!("rune-promote-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("attach.jpg");
        std::fs::write(&file, [0xFFu8, 0xD8, 0xFF, 0xD9]).unwrap();
        app.attach(std::slice::from_ref(&file), &mut d);

        app.input = "promote this prompt".into();
        app.cursor = app.input.len();
        app.composition.submitted = Some(runeengine::store::composer::Composer {
            text: app.input.clone(),
            attachments: vec![
                runeengine::media::Attachment::at(&file)
                    .expect("attachment reads")
                    .path,
            ],
            ..Default::default()
        });
        app.awaiting.insert(17, Awaiting::Promoted);
        app.on_event(runeengine::proto::Event::Ack {
            id: 17,
            ok: true,
            error: None,
            data: Some(serde_json::json!({"session": 953, "promotion": "token"})),
        });

        assert_eq!(app.session, Some(953));
        assert!(
            app.input.is_empty(),
            "the sent text stayed in the composer: {:?}",
            app.input
        );
        assert!(
            app.attached.is_empty(),
            "the sent attachment stayed in the composer"
        );

        d.engine.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The first message of a new session leaves the composer in place until
    /// the promotion is acknowledged. A second Enter inside that window — the
    /// owner pressing Enter again because nothing appeared to happen — must not
    /// queue the very same words and attachments again: the queue ships them as
    /// another prompt, and the session runs the same message twice (owner's
    /// duplicate turn, 2026-12-24).
    #[test]
    fn a_second_enter_before_the_promotion_ack_does_not_queue_the_same_message() {
        let mut d = test_driver("double-enter-promotion");
        let mut app = App::for_test_with(serde_json::json!({
            "settings": { "provider": "mimo", "model": "mimo-v2.5-pro" }
        }));
        app.session = None;

        let dir = std::env::temp_dir().join(format!("rune-double-enter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        app.project = dir.display().to_string();

        let open = d
            .call(|id| Command::DraftOpen {
                id,
                project: app.project.clone(),
                token: None,
            })
            .expect("a draft opens");
        let mut draft: runeengine::store::drafts::Draft =
            serde_json::from_value(open["draft"].clone()).unwrap();
        // Adopting a draft brings its settings with it; give it the model this
        // window is configured to send with.
        draft.composer.settings.provider = "mimo".into();
        draft.composer.settings.model = "mimo-v2.5-pro".into();
        app.take_draft(draft, None);
        assert!(app.composition.draft.is_some());

        let file = dir.join("attach.jpg");
        std::fs::write(&file, [0xFFu8, 0xD8, 0xFF, 0xD9]).unwrap();
        app.attach(std::slice::from_ref(&file), &mut d);
        app.input = "same prompt".into();
        app.cursor = app.input.len();

        // First Enter: the prompt is on its way, the promotion is pending, and
        // the message has left the composer — what was sent lives in
        // `submitted`, so nothing is here for a second Enter to send.
        let flushed = app.sync_composer(&mut d, true);
        assert!(
            flushed,
            "the flush before submitting failed; status={:?}",
            app.status
        );
        assert!(
            app.composition.draft.is_some(),
            "the draft is gone after the flush"
        );
        assert_eq!(app.input, "same prompt", "the flush changed the input");
        app.status = None;
        press(&mut app, &mut d, &[Key::Enter]);
        assert!(
            app.composition.promote_pending,
            "the promotion is pending; status={:?}",
            app.status
        );
        assert_eq!(
            app.input, "",
            "the sent text is still in the composer, ready to be sent again"
        );
        assert!(
            app.attached.is_empty(),
            "the sent attachment is still in the composer"
        );
        assert!(
            app.composition
                .submitted
                .as_ref()
                .is_some_and(|sent| sent.text == "same prompt"),
            "the sent message was not kept for a refusal to return"
        );
        assert!(app.composition.submits.is_empty(), "nothing queued yet");

        // Second Enter before that ack arrives.
        press(&mut app, &mut d, &[Key::Enter]);
        let queued: Vec<String> = app
            .composition
            .submits
            .iter()
            .map(|submit| submit.text.clone())
            .collect();
        assert!(
            queued.is_empty(),
            "the same message was queued again and would be sent twice: {queued:?}"
        );

        d.engine.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A refused promotion gives the words back: the composer is emptied as
    /// the message goes out, so the refusal must return them — before
    /// anything typed since, never instead of it, and the attachment with
    /// them.
    #[test]
    fn a_refused_promotion_returns_its_words_to_the_composer() {
        let mut d = test_driver("refused-promotion");
        let mut app = App::for_test_with(serde_json::json!({
            "settings": { "provider": "mimo", "model": "mimo-v2.5-pro" }
        }));
        app.session = None;

        let dir = std::env::temp_dir().join(format!("rune-refused-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("attach.jpg");
        std::fs::write(&file, [0xFFu8, 0xD8, 0xFF, 0xD9]).unwrap();

        // The message went out and left the composer behind it.
        app.composition.submitted = Some(runeengine::store::composer::Composer {
            text: "sent words".into(),
            attachments: vec![
                runeengine::media::Attachment::at(&file)
                    .expect("attachment reads")
                    .path,
            ],
            ..Default::default()
        });
        app.composition.promote_pending = true;
        app.composition.promote_started = Some(std::time::Instant::now());
        app.awaiting.insert(7, Awaiting::Promoted);
        // Typed while the promotion was on its way.
        app.input = "typed since".into();
        app.cursor = app.input.len();

        app.on_event(runeengine::Event::Ack {
            id: 7,
            ok: false,
            error: Some("invalid: Select a configured model before sending.".into()),
            data: None,
        });

        assert!(
            !app.composition.promote_pending,
            "the promotion is still pending"
        );
        assert!(
            app.composition.submitted.is_none(),
            "the refused words were kept out of reach"
        );
        assert_eq!(
            app.input, "sent words\ntyped since",
            "the refused words did not come back ahead of what was typed since"
        );
        assert_eq!(
            app.attached.len(),
            1,
            "the refused attachment did not come back"
        );

        d.engine.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn submit_blocked_by_active_dialogs() {
        let mut d = test_driver("submit-dialog-blocked");
        let mut app = App::for_test_with(serde_json::json!({
            "settings": { "provider": "mimo", "model": "mimo-v2.5-pro" }
        }));
        app.busy = true;
        app.input = "blocked message".into();
        app.pending = Some(super::super::blocks::Ask {
            req: "r1".into(),
            action: "read".into(),
            preview: "".into(),
            remember_as: None,
            reach: Vec::new(),
            local_services: false,
            full_access: false,
            reason: None,
        });

        app.submit(&mut d);

        assert!(app.queued_prompt.is_none());
        assert_eq!(app.input, "blocked message");
        assert!(app
            .status
            .as_ref()
            .is_some_and(|s| s.contains("Answer the active dialog")));
    }

    #[test]
    fn explicit_stop_does_not_duplicate_queued_prompt_across_agentic_phases() {
        use runeengine::proto::{Event, StopReason};

        for phase in [
            "tool_running",
            "streaming_text",
            "streaming_thinking",
            "pending_confirm",
        ] {
            let mut d = test_driver(&format!("stop-no-dup-{phase}"));
            let mut app = App::for_test_with(serde_json::json!({
                "settings": { "provider": "mimo", "model": "mimo-v2.5-pro" }
            }));
            let session = app.session.unwrap();
            app.busy = true;
            app.turn_started = Some(std::time::Instant::now());
            match phase {
                "tool_running" => {
                    app.blocks.push(super::super::blocks::Block::Tool(Box::new(
                        super::super::blocks::Tool::new(
                            "call-1".into(),
                            "terminal_use".into(),
                            "Running".into(),
                        ),
                    )));
                }
                "streaming_text" => {
                    app.blocks.push(super::super::blocks::Block::Text {
                        text: "partial answer".into(),
                    });
                }
                "streaming_thinking" => {
                    app.blocks.push(super::super::blocks::Block::Thinking {
                        text: "thinking...".into(),
                        open: true,
                        tokens: None,
                        chase: None,
                        round: Some(0),
                    });
                }
                "pending_confirm" => {
                    app.blocks.push(super::super::blocks::Block::Tool(Box::new(
                        super::super::blocks::Tool::new(
                            "call-1".into(),
                            "terminal_use".into(),
                            "Asking".into(),
                        ),
                    )));
                }
                _ => unreachable!(),
            }

            // 1. User sends a steer message while the agent is busy
            press(&mut app, &mut d, &typed("queued message"));
            press(&mut app, &mut d, &[Key::Enter]);
            assert!(app.queued_prompt.is_some(), "{phase}");
            assert_eq!(
                app.blocks
                    .iter()
                    .filter(|b| matches!(b, super::super::blocks::Block::User { text, .. } if text == "queued message"))
                    .count(),
                1,
                "{phase}: user block drawn once on submit"
            );

            if phase == "pending_confirm" {
                app.pending = Some(super::super::blocks::Ask {
                    req: "r1".into(),
                    action: "terminal".into(),
                    preview: "ls".into(),
                    remember_as: None,
                    reach: Vec::new(),
                    local_services: false,
                    full_access: false,
                    reason: None,
                });
            }

            // 2. User presses Esc twice to stop
            press(&mut app, &mut d, &[Key::Esc]);
            press(&mut app, &mut d, &[Key::Esc]);
            assert!(
                app.queued_prompt.is_some(),
                "{phase}: queued_prompt stays until TurnStart adopts or Ack withdraws"
            );

            // 3. Simulate Engine `finish_run`: `store_unanswered` emits Composer/TurnStart, then Done(Cancelled)
            app.on_event(Event::Composer {
                session,
                request: 0,
                composer: Box::new(runeengine::store::composer::Composer {
                    pending: vec![runeengine::store::composer::PendingPrompt {
                        manual_shell: false,
                        id: 99,
                        message_id: None,
                        text: "queued message".into(),
                        media: Vec::new(),
                    }],
                    ..Default::default()
                }),
            });
            app.on_event(Event::TurnStart {
                session,
                turn: 2,
                text: Some("queued message".into()),
                notification: false,
                media: Vec::new(),
                at: 0,
            });
            app.on_event(Event::Done {
                session,
                turn: 1,
                stop: StopReason::Cancelled,
            });

            assert!(app.queued_prompt.is_none(), "{phase}");
            assert!(!app.busy, "{phase}");
            let user_count = app
                .blocks
                .iter()
                .filter(|b| matches!(b, super::super::blocks::Block::User { text, .. } if text == "queued message"))
                .count();
            assert_eq!(
                user_count, 1,
                "{phase}: queued message must appear exactly once after Esc 2x, got {user_count}"
            );
        }
    }

    #[test]
    fn tool_events_after_submit_stay_locked_in_their_original_box() {
        let mut d = test_driver("tool-stay-locked");
        let mut app = App::for_test_with(serde_json::json!({
            "settings": { "provider": "mimo", "model": "mimo-v2.5-pro" }
        }));
        app.busy = true;
        let mut tool = super::super::blocks::Tool::new(
            "t1".into(),
            "search_text".into(),
            "Searching code".into(),
        );
        tool.state = super::super::blocks::ToolState::Running;
        app.blocks.push(super::super::blocks::Block::of(tool));

        press(&mut app, &mut d, &typed("new response"));
        press(&mut app, &mut d, &[Key::Enter]);

        assert_eq!(app.blocks.len(), 2);
        assert!(matches!(
            app.blocks[0],
            super::super::blocks::Block::Tool(_)
        ));
        assert!(matches!(
            app.blocks[1],
            super::super::blocks::Block::User { .. }
        ));

        // Incoming ToolCall for t1 settles args into app.blocks[0], does NOT create duplicate block!
        app.on_event(runeengine::proto::Event::ToolCall {
            session: app.session.unwrap(),
            id: "t1".into(),
            name: "search_text".into(),
            action: "Searching code".into(),
            args: serde_json::json!({"query": "Rune"}),
            at: 0,
        });
        assert_eq!(
            app.blocks.len(),
            2,
            "ToolCall must not create a duplicate block"
        );

        // Incoming ToolResult for t1 with error updates app.blocks[0], does NOT create duplicate block!
        app.on_event(runeengine::proto::Event::ToolResult {
            session: app.session.unwrap(),
            id: "t1".into(),
            ok: false,
            summary: "Not executed. One response may use only one tool kind".into(),
            content: "error".into(),
            detail: None,
            at: 0,
        });
        assert_eq!(
            app.blocks.len(),
            2,
            "ToolResult must not create a duplicate block"
        );
        let tool = app.blocks[0].tool().unwrap();
        assert_eq!(tool.state, super::super::blocks::ToolState::Failed);
        assert_eq!(
            tool.summary,
            "Not executed. One response may use only one tool kind"
        );
        assert!(matches!(
            app.blocks[1],
            super::super::blocks::Block::User { .. }
        ));
    }

    #[test]
    fn many_rapid_steers_stay_separate_and_are_never_drawn_twice() {
        let mut d = test_driver("rapid-steers");
        let mut app = App::for_test_with(serde_json::json!({
            "settings": { "provider": "mimo", "model": "mimo-v2.5-pro" }
        }));
        app.busy = true;
        app.blocks.push(super::super::blocks::Block::Text {
            text: "working...".into(),
        });

        let typed_messages = ["satu", "dua", "tiga", "empat", "lima", "enam"];
        for message in typed_messages {
            press(&mut app, &mut d, &typed(message));
            press(&mut app, &mut d, &[Key::Enter]);
        }

        // One block per Enter, and the queue holds six separate steers — not one
        // blob of six lines.
        assert_eq!(app.blocks.len(), 7);
        let queued = app.queued_prompt.as_ref().unwrap();
        assert_eq!(queued.steers.len(), 6);
        let queued_text: Vec<&str> = queued.steers.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(queued_text, typed_messages);

        // The engine answers with one TurnStart per steer, each carrying its own
        // text and turn. Every echo must land on the block already on screen: the
        // bug this pins is a tenth block holding all six lines joined by \n.
        for (i, message) in typed_messages.iter().enumerate() {
            app.on_event(runeengine::proto::Event::TurnStart {
                session: app.session.unwrap(),
                turn: 100 + i as i64,
                text: Some((*message).into()),
                notification: false,
                media: Vec::new(),
                at: 0,
            });
            assert_eq!(
                app.blocks.len(),
                7,
                "TurnStart for {message:?} drew a duplicate block"
            );
        }
        assert!(app.queued_prompt.is_none());

        let drawn: Vec<&str> = app
            .blocks
            .iter()
            .filter_map(|b| match b {
                super::super::blocks::Block::User { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(drawn, typed_messages);
    }

    /// A window that reopens a long branch keeps a high `stored_turn`; a new
    /// message drawn while it is still high must still sit above the steps of
    /// its own turn (owner, 2026-12-02: the message appeared under the steps).
    #[test]
    fn a_queued_message_stays_above_its_steps_when_the_stored_turn_is_higher() {
        let mut d = test_driver("queued-turn-start-above-steps");
        let mut app = App::for_test_with(serde_json::json!({
            "settings": { "provider": "mimo", "model": "mimo-v2.5-pro" }
        }));
        let session = app.session.expect("a test session");
        app.busy = true;
        app.stored_turn = 16;
        press(&mut app, &mut d, &typed("pesan baru"));
        press(&mut app, &mut d, &[Key::Enter]);
        let user_at = app
            .blocks
            .iter()
            .position(|b| matches!(b, super::super::blocks::Block::User { .. }))
            .expect("the queued message is on screen");

        app.on_event(runeengine::proto::Event::TurnStart {
            session,
            turn: 2,
            text: Some("pesan baru".into()),
            notification: false,
            media: Vec::new(),
            at: 0,
        });
        app.on_event(runeengine::proto::Event::Text {
            session,
            delta: "jawaban".into(),
        });

        assert!(
            app.queued_prompt.is_none(),
            "the engine took the message, so the window must let it go"
        );
        let text_at = app
            .blocks
            .iter()
            .position(|b| matches!(b, super::super::blocks::Block::Text { .. }))
            .expect("the answer is on screen");
        assert!(
            text_at > user_at,
            "the answer was drawn above the message that asked for it"
        );
    }

    #[test]
    fn post_tool_text_creates_new_block_after_tools_when_queued_prompt_present() {
        let mut d = test_driver("post-tool-text-queued");
        let mut app = App::for_test_with(serde_json::json!({
            "settings": { "provider": "mimo", "model": "mimo-v2.5-pro" }
        }));
        app.busy = true;
        app.blocks.push(super::super::blocks::Block::Text {
            text: "Starting tools...".into(),
        });
        let mut tool = super::super::blocks::Tool::new(
            "t1".into(),
            "inspect_file".into(),
            "Reading file".into(),
        );
        tool.state = super::super::blocks::ToolState::Ok;
        app.blocks.push(super::super::blocks::Block::of(tool));

        press(&mut app, &mut d, &typed("tambah 2"));
        press(&mut app, &mut d, &[Key::Enter]);

        assert_eq!(app.blocks.len(), 3);
        assert!(matches!(
            app.blocks[0],
            super::super::blocks::Block::Text { .. }
        ));
        assert!(matches!(
            app.blocks[1],
            super::super::blocks::Block::Tool(_)
        ));
        assert!(matches!(
            app.blocks[2],
            super::super::blocks::Block::User { .. }
        ));

        // Assistant final response delta arrives
        app.on_event(runeengine::proto::Event::Text {
            session: app.session.unwrap(),
            delta: "Results: 3 tools done.".into(),
        });

        // Must have created a new Block::Text at index 2 (between Tool and User prompt)
        assert_eq!(app.blocks.len(), 4);
        match &app.blocks[0] {
            super::super::blocks::Block::Text { text } => {
                assert_eq!(
                    text, "Starting tools...",
                    "Pre-tool text must NOT be contaminated"
                );
            }
            _ => panic!("Expected Block::Text at 0"),
        }
        assert!(matches!(
            app.blocks[1],
            super::super::blocks::Block::Tool(_)
        ));
        match &app.blocks[2] {
            super::super::blocks::Block::Text { text } => {
                assert_eq!(text, "Results: 3 tools done.");
            }
            _ => panic!("Expected Block::Text at 2"),
        }
        assert!(matches!(
            app.blocks[3],
            super::super::blocks::Block::User { .. }
        ));

        // Second delta appends to the new Block::Text at index 2
        app.on_event(runeengine::proto::Event::Text {
            session: app.session.unwrap(),
            delta: " All good!".into(),
        });
        assert_eq!(app.blocks.len(), 4);
        match &app.blocks[2] {
            super::super::blocks::Block::Text { text } => {
                assert_eq!(text, "Results: 3 tools done. All good!");
            }
            _ => panic!("Expected Block::Text at 2"),
        }
    }

    #[test]
    fn mid_turn_steer_preserves_turn_started_timer() {
        let mut app = App::for_test();
        assert!(app.turn_started.is_none());

        // First prompt starts Turn 1 from idle
        app.on_event(runeengine::proto::Event::TurnStart {
            session: app.session.unwrap(),
            turn: 1,
            text: Some("Initial task".into()),
            notification: false,
            media: Vec::new(),
            at: 0,
        });
        assert!(app.busy);
        let first_start = app
            .turn_started
            .expect("turn_started should be initialized");

        // Simulate some elapsed time on turn 1
        std::thread::sleep(std::time::Duration::from_millis(50));
        let elapsed_before = first_start.elapsed();

        // While busy, a mid-turn steer turn arrives via TurnStart
        app.on_event(runeengine::proto::Event::TurnStart {
            session: app.session.unwrap(),
            turn: 2,
            text: Some("Steer response".into()),
            notification: false,
            media: Vec::new(),
            at: 0,
        });
        assert!(app.busy);
        let second_start = app
            .turn_started
            .expect("turn_started should still be present");
        assert_eq!(
            first_start, second_start,
            "mid-turn steer must preserve turn_started and NOT reset the timer"
        );
        assert!(second_start.elapsed() >= elapsed_before);

        // Turn ends via Done
        app.on_event(runeengine::proto::Event::Done {
            session: app.session.unwrap(),
            turn: 2,
            stop: runeengine::proto::StopReason::End,
        });
        assert!(!app.busy);
        assert!(
            app.turn_started.is_none(),
            "turn_started should reset to None when turn genuinely finishes"
        );

        // Next prompt starts a fresh timer from idle
        app.on_event(runeengine::proto::Event::TurnStart {
            session: app.session.unwrap(),
            turn: 3,
            text: Some("Next prompt".into()),
            notification: false,
            media: Vec::new(),
            at: 0,
        });
        assert!(app.busy);
        let third_start = app.turn_started.expect("new prompt gets new turn_started");
        assert_ne!(first_start, third_start);
    }

    #[test]
    fn session_active_seconds_clock_runs_when_resumed_or_new() {
        let mut app = App::for_test();
        app.accumulated_seconds = 10;
        app.run_started_at = runeengine::store::now_ms() - 2500;
        let active = app.current_active_seconds();
        assert!(
            active >= 12,
            "accumulated seconds should include live elapsed seconds: got {active}"
        );
    }

    fn wheel_at(up: bool, row: u16, col: u16, ctrl: bool, alt: bool) -> Key {
        use crate::ui::input::{Click, Modifiers, Mouse};
        Key::Mouse(Mouse {
            kind: if up { Click::WheelUp } else { Click::WheelDown },
            row,
            col,
            modifiers: Modifiers { ctrl, alt },
        })
    }

    /// 2C: with an overlay up, the wheel moves the overlay in its own place;
    /// the conversation under it stays exactly where it was.
    #[test]
    fn the_wheel_over_an_overlay_moves_the_overlay_and_not_the_chat() {
        let mut d = test_driver("wheel-overlay");
        let mut app = App::for_test();
        app.sidebar = false;
        for n in 0..200 {
            app.blocks.push(Block::Notice {
                text: format!("history {n}"),
                bad: false,
            });
        }
        let _ = crate::ui::draw::compose_for_test(&mut app, 24, 100);
        app.scroll_by(true, 40);
        let _ = crate::ui::draw::compose_for_test(&mut app, 24, 100);
        let chat = app.scroll;
        app.panel = Panel::Help;
        let _ = crate::ui::draw::compose_for_test(&mut app, 24, 100);
        app.on_key(wheel_at(true, 5, 5, false, false), &mut d);
        assert!(app.panel_view.scroll > 0, "the overlay did not scroll");
        assert_eq!(app.scroll, chat, "the chat moved under the overlay");
        d.engine.shutdown();
    }

    /// 2B: Ctrl or Alt held on the wheel over the chat goes three times as
    /// far; the same notch without them goes the ordinary distance.
    #[test]
    fn a_ctrl_or_alt_wheel_over_the_chat_goes_further() {
        let mut d = test_driver("wheel-fast");
        let base = crate::ui::runtime_configuration().number("ui.scroll_lines") as usize;
        let notch = |ctrl: bool, alt: bool, d: &mut Driver| {
            let mut app = App::for_test();
            app.sidebar = false;
            app.terminal_keeps_up = false;
            app.drawn_rows = 400;
            app.drawn_viewport = 20;
            app.on_key(wheel_at(true, 5, 5, ctrl, alt), d);
            app.scroll
        };
        assert_eq!(notch(false, false, &mut d), base);
        assert_eq!(notch(true, false, &mut d), base * crate::ui::FAST_WHEEL);
        assert_eq!(notch(false, true, &mut d), base * crate::ui::FAST_WHEEL);
        d.engine.shutdown();
    }

    /// 2A: Ctrl+↓ is back to the newest row from anywhere — the composer
    /// holding text, a question card up — and leaves the composer alone.
    #[test]
    fn shell_submission_is_explicit_and_paste_never_executes_before_enter() {
        for (index, input) in [
            "! echo first\necho second",
            "hello ! echo text",
            "hello\n! echo text",
            " ! echo text",
            "\n! echo text",
        ]
        .into_iter()
        .enumerate()
        {
            let mut d = test_driver(&format!("manual-submit-{index}"));
            d.reconnecting = true;
            let mut app = App::for_test_with(
                serde_json::json!({"settings":{"model":"test-model","provider":"test"}}),
            );
            app.input = input.into();
            app.cursor = input.len();
            let frame = super::super::draw::compose_for_test(&mut app, 28, 90);
            let manual = input.starts_with('!');
            assert_eq!(
                frame
                    .iter()
                    .any(|row| ansi::plain(row).contains("Shell · full access once")),
                manual
            );
            assert!(d.outbox.is_empty());
            app.submit(&mut d);
            if manual {
                assert!(d
                    .outbox
                    .iter()
                    .any(|cmd| matches!(cmd,Command::ShellSubmit{text,..} if text==input)));
            } else {
                assert!(d
                    .outbox
                    .iter()
                    .any(|cmd| matches!(cmd,Command::PromptSteer{text,..} if text==input)));
            }
            assert!(!d
                .outbox
                .iter()
                .any(|cmd| matches!(cmd, Command::ToolInvoke { .. })));
            d.engine.shutdown();
        }
    }

    #[test]
    fn ctrl_down_jumps_to_the_latest_row_from_anywhere() {
        let mut d = test_driver("ctrl-down");
        let mut app = App::for_test();
        app.input = "half a question".into();
        app.cursor = 4;
        app.scroll_by(true, 30);
        app.on_key(Key::CtrlDown, &mut d);
        assert_eq!(app.scroll, 0);
        assert!(app.scroll_anchor.is_none() && app.glide.is_none());
        assert_eq!((app.input.as_str(), app.cursor), ("half a question", 4));
        d.engine.shutdown();
    }

    #[test]
    fn draft_panel_keeps_composer_keys_and_jump_to_latest_goes_to_bottom() {
        let mut d = test_driver("draft-follow");
        let mut app = App::for_test();
        app.panel = Panel::Drafts;
        app.input = (0..50)
            .map(|i| format!("draft line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.cursor = app.input.len();
        app.input_editor.observe(&app.input, app.cursor);
        let _ = super::super::draw::compose_for_test(&mut app, 20, 80);
        assert!(
            app.panel_view.focus_visible(),
            "opening draft shows the caret row"
        );
        assert!(app.panel_view.at_latest());

        // Move the caret to the start: the panel follows it, is no longer at
        // the latest/bottom row, and shows the shared main-chat hint.
        app.on_key(Key::Home, &mut d);
        assert_eq!(app.cursor, 0);
        let frame = super::super::draw::compose_for_test(&mut app, 20, 80);
        assert!(!app.panel_view.at_latest());
        assert!(
            frame
                .iter()
                .any(|line| ansi::plain(line).contains(super::super::draw::JUMP_HINT)),
            "away from latest must show Jump to latest: {frame:?}"
        );
        assert!(!frame
            .iter()
            .any(|line| ansi::plain(line).contains("Jump to cursor")));

        // Clicking the hint jumps to the bottom/latest row, not back to the
        // caret at the beginning.
        let (row, first, last) = app.jump_hint.expect("latest hint is visible");
        for kind in [
            super::super::input::Click::Press,
            super::super::input::Click::Release,
        ] {
            app.on_key(
                Key::Mouse(super::super::input::Mouse {
                    kind,
                    row,
                    col: (first + last) / 2,
                    modifiers: super::super::input::Modifiers::NONE,
                }),
                &mut d,
            );
        }
        let _ = super::super::draw::compose_for_test(&mut app, 20, 80);
        assert!(app.panel_view.at_latest());
        assert_eq!(app.panel_view.scroll, 0);
        assert!(
            !app.panel_view.focus_visible(),
            "jump to latest must not pull the view back to the top caret"
        );
        assert!(app.jump_hint.is_none());

        // Wheel away from bottom brings the hint back once the latest row is
        // no longer in the viewport.
        for _ in 0..10 {
            app.on_key(wheel_at(true, 5, 5, false, false), &mut d);
            let _ = super::super::draw::compose_for_test(&mut app, 20, 80);
            if !app.panel_view.at_latest() {
                break;
            }
        }
        assert!(!app.panel_view.at_latest());
        assert!(app.jump_hint.is_some());

        // Typing while manually scrolled does not pull the panel back.
        let before_type = app.input.len();
        app.on_key(Key::Char('x'), &mut d);
        let _ = super::super::draw::compose_for_test(&mut app, 20, 80);
        assert_eq!(app.input.len(), before_type + 1);
        assert!(!app.panel_view.at_latest());

        // Ctrl+↓ jumps panel bottom/latest and never moves the hidden chat.
        app.scroll = 17;
        app.scroll_anchor = None;
        app.on_key(Key::CtrlDown, &mut d);
        let frame = super::super::draw::compose_for_test(&mut app, 20, 80);
        assert_eq!(app.scroll, 17, "hidden chat must not move");
        assert!(app.panel_view.at_latest());
        assert_eq!(app.panel_view.scroll, 0);
        assert!(app.jump_hint.is_none());
        assert!(!frame
            .iter()
            .any(|line| ansi::plain(line).contains(super::super::draw::JUMP_HINT)));

        // Scrolling back until the top caret is visible re-arms caret follow.
        for _ in 0..30 {
            app.on_key(wheel_at(true, 5, 5, false, false), &mut d);
            let _ = super::super::draw::compose_for_test(&mut app, 20, 80);
            if app.panel_view.focus_visible() {
                break;
            }
        }
        assert!(app.panel_view.focus_visible());

        // PageUp/PageDown belong to composer history, not the panel scroll.
        app.input.clear();
        app.cursor = 0;
        app.prompt_history.push("earlier prompt".into());
        app.on_key(Key::PageUp, &mut d);
        assert_eq!(app.input, "earlier prompt");

        // Enter sends and closes /draft.
        app.input = "send me".into();
        app.cursor = app.input.len();
        app.on_key(Key::Enter, &mut d);
        assert_eq!(app.panel, Panel::None, "Enter closes the draft overlay");
        d.engine.shutdown();
    }

    #[test]
    fn reader_panels_share_jump_to_latest_hint_and_ctrl_down() {
        let mut d = test_driver("reader-no-hidden-chat");
        for panel in [Panel::Help, Panel::Context] {
            let mut app = App::for_test();
            app.panel = panel;
            if panel == Panel::Context {
                app.context_view = serde_json::json!({
                    "system": "line\n".repeat(120),
                    "tools": [],
                    "messages": []
                });
            }
            app.input = "alpha\nbeta".into();
            app.cursor = app.input.len();
            app.scroll = 30;
            app.scroll_anchor = None;
            let frame = super::super::draw::compose_for_test(&mut app, 20, 80);
            assert!(
                !app.panel_view.at_latest(),
                "{panel:?} opens away from its latest row"
            );
            assert!(
                frame
                    .iter()
                    .any(|line| ansi::plain(line).contains(super::super::draw::JUMP_HINT)),
                "{panel:?} must show the same Jump to latest hint: {frame:?}"
            );
            app.on_key(Key::CtrlDown, &mut d);
            let _ = super::super::draw::compose_for_test(&mut app, 20, 80);
            assert_eq!(app.scroll, 30, "Ctrl+↓ must not scroll the hidden chat");
            assert!(
                app.panel_view.at_latest(),
                "{panel:?} Ctrl+↓ jumps to the panel's latest/bottom"
            );
            assert_eq!(app.panel_view.scroll, 0);
            assert!(app.jump_hint.is_none());
            let before = app.cursor;
            app.on_key(Key::Up, &mut d);
            assert!(app.cursor < before, "Up belongs to the live composer caret");
            let _ = super::super::draw::compose_for_test(&mut app, 20, 80);
            assert_eq!(app.panel_view.scroll, 0);
        }
        d.engine.shutdown();
    }

    #[test]
    fn shells_hold_arrows_and_enter_while_keeping_multi_open_and_jump_latest() {
        use super::super::draw::{Hit, JUMP_HINT};
        use super::super::input::{Click, Modifiers, Mouse};
        let mut d = test_driver("shells-actions-jump");
        let mut app = App::for_test();
        app.panel = Panel::Shells;
        app.input = "draft".into();
        app.cursor = 3;
        app.scroll = 17;
        app.shells_detail = (0..2)
            .map(|i| {
                serde_json::json!({
                    "task_id": format!("bg_{i}"),
                    "pid": 1000 + i,
                    "command": format!("echo {i}"),
                    "out_file": format!("/tmp/bg_{i}.txt"),
                    "started_at": 1000 + i,
                    "finished_at": null,
                    "status": "running",
                    "exit_code": null,
                    "tail": (0..60).map(|n| format!("bg{i} line {n}")).collect::<Vec<_>>().join("\n"),
                    "shell": "Bash",
                    "prompt": "$"
                })
            })
            .collect();
        app.shell_open.insert("bg_0".into());
        let frame = super::super::draw::compose_for_test(&mut app, 18, 80);
        assert!(
            frame
                .iter()
                .any(|line| ansi::plain(line).contains(JUMP_HINT)),
            "open shell output away from its tail shows Jump to latest: {frame:?}"
        );

        // ↑↓ and Enter belong to the shell panel and never move the composer caret.
        app.on_key(Key::Down, &mut d);
        assert_eq!(app.panel_row, 1);
        assert_eq!((app.input.as_str(), app.cursor), ("draft", 3));
        app.on_key(Key::Enter, &mut d);
        assert_eq!(
            app.shell_open.len(),
            2,
            "second shell opens without closing first"
        );
        // The wheel walks the list in entry mode — auto would be reading the
        // two details that are open instead (owner, 2026-12-24).
        app.cycle_shell_scroll();
        app.cycle_shell_scroll();
        assert_eq!(app.shell_scroll(), super::super::ShellScroll::Entry);
        let wheel = Key::Mouse(Mouse {
            kind: Click::WheelUp,
            row: 5,
            col: 5,
            modifiers: Modifiers::NONE,
        });
        app.on_key(wheel, &mut d);
        assert_eq!(app.panel_row, 0, "wheel walks the shell list");
        let frame = super::super::draw::compose_for_test(&mut app, 18, 80);
        assert!(
            frame
                .iter()
                .any(|line| ansi::plain(line).contains(JUMP_HINT)),
            "still away from tail: {frame:?}"
        );

        // Ctrl+↓ jumps the panel document to its latest/bottom row without
        // touching the hidden transcript scroll.
        app.on_key(Key::CtrlDown, &mut d);
        let _ = super::super::draw::compose_for_test(&mut app, 18, 80);
        assert_eq!(app.scroll, 17, "hidden chat scroll must not move");
        assert!(app.panel_view.at_latest(), "Ctrl+↓ reached the bottom");
        assert!(app.jump_hint.is_none(), "hint hides at latest");
        assert!(app.input == "draft" && app.cursor == 3);
        // Clicking a row still works through the panel's own hit map.
        assert!(app.hits.iter().any(|hit| matches!(hit, Hit::Shell(_))));
        d.engine.shutdown();
    }

    #[test]
    fn logs_show_jump_to_latest_and_keep_selection_wheel_while_detail_is_open() {
        use super::super::draw::JUMP_HINT;
        use runeengine::proto::{LogEntry, LogLevel};
        let mut d = test_driver("logs-jump-latest");
        let mut app = App::for_test();
        app.panel = Panel::Logs;
        app.logs = (0..60)
            .map(|i| LogEntry {
                at: 1_700_000_000_000 + i * 1000,
                level: LogLevel::Info,
                source: "turn".into(),
                code: "c".into(),
                message: format!("log line {i}"),
                turn: None,
                detail: Some(serde_json::json!({"raw": format!("detail {i}")})),
            })
            .collect();
        app.panel_row = 59;
        app.log_open.insert(App::log_key(&app.logs[59]));
        let _ = super::super::draw::compose_for_test(&mut app, 18, 80);
        assert!(app.panel_view.at_latest());
        for _ in 0..15 {
            let wheel = Key::Mouse(super::super::input::Mouse {
                kind: super::super::input::Click::WheelUp,
                row: 5,
                col: 5,
                modifiers: super::super::input::Modifiers::NONE,
            });
            app.on_key(wheel, &mut d);
        }
        let frame = super::super::draw::compose_for_test(&mut app, 18, 80);
        assert_eq!(
            app.panel_row, 44,
            "wheel selects the log list, even with detail open"
        );
        assert!(
            frame
                .iter()
                .any(|line| ansi::plain(line).contains(JUMP_HINT)),
            "logs scrolled away from latest show Jump to latest: {frame:?}"
        );
        app.on_key(Key::CtrlDown, &mut d);
        let _ = super::super::draw::compose_for_test(&mut app, 18, 80);
        assert!(
            app.panel_view.at_latest(),
            "Ctrl+↓ reaches the newest log row"
        );
        assert!(app.jump_hint.is_none());
        d.engine.shutdown();
    }

    /// 2A: a click on the hint jumps; a click beside it on the same row does
    /// not.
    #[test]
    fn a_click_on_the_hint_jumps_and_one_beside_it_does_not() {
        use crate::ui::input::{Click, Modifiers, Mouse};
        let mut d = test_driver("hint-click");
        let mut app = App::for_test();
        app.sidebar = false;
        for n in 0..100 {
            app.blocks.push(Block::Notice {
                text: format!("history {n}"),
                bad: false,
            });
        }
        let _ = crate::ui::draw::compose_for_test(&mut app, 24, 120);
        app.scroll_by(true, 10);
        let _ = crate::ui::draw::compose_for_test(&mut app, 24, 120);
        let (row, first, last) = app.jump_hint.expect("the hint is up");
        let click = |col: u16| {
            [Click::Press, Click::Release].map(|kind| {
                Key::Mouse(Mouse {
                    kind,
                    row,
                    col,
                    modifiers: Modifiers::NONE,
                })
            })
        };
        for key in click(first.saturating_sub(3).max(1)) {
            app.on_key(key, &mut d);
        }
        assert!(app.scroll > 0, "a click beside the hint jumped");
        for key in click((first + last) / 2) {
            app.on_key(key, &mut d);
        }
        assert_eq!(app.scroll, 0, "a click on the hint did not jump");
        d.engine.shutdown();
    }

    #[test]
    fn esc_dismisses_slash_palette_without_erasing_user_input() {
        let mut d = test_driver("esc-palette-keep");
        let mut app = App::for_test();
        app.input = "tolong cek /com".into();
        app.cursor = app.input.len();
        assert!(app.searching(), "mid-sentence slash query opens palette");
        app.on_key(Key::Esc, &mut d);
        assert_eq!(
            app.input, "tolong cek /com",
            "Esc must never wipe user input text"
        );
        assert!(!app.searching(), "Esc must close the slash palette");
        // Typing another character clears the dismissal and resumes normal editing.
        app.on_key(Key::Char('p'), &mut d);
        assert_eq!(app.input, "tolong cek /comp");
        assert!(app.searching(), "typing re-enables slash palette");
        d.engine.shutdown();
    }

    #[test]
    fn clicking_sub_agent_worker_toggles_even_after_block_open_or_one_cell_jitter() {
        use crate::ui::input::{Click, Modifiers, Mouse};
        let mut d = test_driver("subagent-click-jitter");
        let mut app = App::for_test();
        app.sidebar = false;
        let mut tool = crate::ui::Tool::new(
            "sa_call".into(),
            "spawn_sub_agent".into(),
            "Spawn 2 auditors".into(),
        );
        tool.settle(&serde_json::json!({
            "action": "Spawn 2 auditors",
            "agents": [
                {"name": "auditor-a", "model": "p:m1", "mode": "read_only", "task": "A1\nA2\nA3\nA4\nA5"},
                {"name": "auditor-b", "model": "p:m2", "mode": "read_only", "task": "B1\nB2\nB3\nB4\nB5"}
            ]
        }));
        tool.state = crate::ui::ToolState::Ok;
        // Simulate accidental click on parent header that previously locked all workers open.
        tool.open = true;
        app.blocks.push(Block::of(tool));
        let _ = crate::ui::draw::compose_for_test(&mut app, 30, 100);
        let worker0_row = app
            .hits
            .iter()
            .position(|h| *h == crate::ui::draw::Hit::SubAgentStep(0, 0))
            .expect("worker 0 hit row") as u16
            + 1;
        // Simulate click with 1-column hand jitter drag.
        app.on_key(
            Key::Mouse(Mouse {
                kind: Click::Press,
                row: worker0_row,
                col: 10,
                modifiers: Modifiers::NONE,
            }),
            &mut d,
        );
        app.on_key(
            Key::Mouse(Mouse {
                kind: Click::Drag,
                row: worker0_row,
                col: 11,
                modifiers: Modifiers::NONE,
            }),
            &mut d,
        );
        app.on_key(
            Key::Mouse(Mouse {
                kind: Click::Release,
                row: worker0_row,
                col: 11,
                modifiers: Modifiers::NONE,
            }),
            &mut d,
        );
        let Block::Tool(t) = &app.blocks[0] else {
            panic!("expected tool");
        };
        assert!(
            !t.open,
            "worker click toggles entire spawn_sub_agent block closed"
        );
        assert!(
            t.open_items.is_empty(),
            "uniform spawn_sub_agent toggle does not keep per-worker open_items overrides"
        );
        d.engine.shutdown();
    }

    #[test]
    fn opening_draft_panel_in_active_session_never_hijacks_composer_or_promotes_new_session() {
        let dir = std::env::temp_dir().join(format!("rune-draft-hijack-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut d = test_driver("draft-hijack-guard");
        let mut app = App::for_test_with(serde_json::json!({
            "settings": { "provider": "mimo", "model": "mimo-v2.5-pro" }
        }));
        app.project = dir.display().to_string();
        let session = d.open(&app.project).unwrap();
        app.session = Some(session);
        app.stored_turn = 14;
        app.blocks.push(Block::user("existing message"));
        app.input = "reply for existing session".into();
        app.cursor = app.input.len();

        // Opening `/draft` (`Ctrl+D`) in an active session must NOT issue DraftOpen
        // or populate `composition.draft`.
        app.toggle_drafts(&mut d);
        assert_eq!(app.panel, Panel::Drafts);
        assert!(
            !app.awaiting
                .values()
                .any(|w| matches!(w, Awaiting::DraftOpened)),
            "active session must not fetch project draft into composition"
        );

        // Even if a stale `DraftOpened` ACK arrives late, it must be ignored.
        app.awaiting.insert(999, Awaiting::DraftOpened);
        app.on_ack(
            999,
            true,
            None,
            Some(serde_json::json!({
                "draft": {
                    "project": app.project,
                    "token": "tok_stale",
                    "generation": 1,
                    "composer": { "text": "stale draft text", "mode": "ask" },
                    "history": []
                }
            })),
        );
        assert!(app.composition.draft.is_none());
        assert_eq!(app.input, "reply for existing session");

        // Pressing Enter submits to the active session (`Awaiting::Prompt`), never `Promoted`.
        app.on_key(Key::Enter, &mut d);
        assert_eq!(app.session, Some(session));
        assert!(
            !app.awaiting
                .values()
                .any(|w| matches!(w, Awaiting::Promoted)),
            "active session submit must never call DraftPromote"
        );
        assert!(
            app.awaiting
                .values()
                .any(|w| matches!(w, Awaiting::Prompt { .. })),
            "active session submit must route via PromptSteer"
        );

        // Separately, when an unsent draft genuinely promotes to a session, any stale
        // transcript/stored_turn is wiped so `TurnStart` turn 1 draws cleanly.
        let mut promoted_app = App::for_test();
        promoted_app.session = None;
        promoted_app.stored_turn = 14;
        promoted_app.blocks.push(Block::user("orphan"));
        promoted_app.title = Some("Old Title".into());
        promoted_app.awaiting.insert(1000, Awaiting::Promoted);
        promoted_app.on_ack(
            1000,
            true,
            None,
            Some(serde_json::json!({ "session": session + 1, "promotion": "p_tok" })),
        );
        assert_eq!(promoted_app.session, Some(session + 1));
        assert_eq!(promoted_app.stored_turn, 0);
        assert!(promoted_app.blocks.is_empty());
        assert!(promoted_app.title.is_none());

        d.engine.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sub_agent_readonly_view_blocks_mutations_filters_palette_routes_events_and_esc_returns() {
        let mut d = super::super::test_driver("sub-agent-readonly");
        let mut app = App::for_test();
        app.session = Some(7);
        app.sub_agents.push(runeengine::proto::SubAgentSummary {
            id: "sa_1".into(),
            name: "auditor".into(),
            model: "openai:worker".into(),
            mode: "read_only".into(),
            path: Some("Engine/src".into()),
            task: "Audit".into(),
            status: "running".into(),
            step: 1,
            step_warning: None,
            tok_in: 100,
            tok_out: 20,
            cache_in: 0,
            cost_micros: None,
            files_modified: Vec::new(),
            started_at: 1000,
            finished_at: None,
            error: None,
            summary: None,
            tasks: Vec::new(),
            pending_permission: None,
            log_path: String::new(),
        });

        app.open_sub_agent_view("sa_1".into(), &mut d);
        app.awaiting_view = false;
        assert_eq!(app.viewing_sub_agent.as_deref(), Some("sa_1"));

        // Palette in sub-agent view must only expose read-only whitelist + /back
        app.input = "/".into();
        app.cursor = 1;
        let items = app.current_palette_items();
        let verbs: Vec<&str> = (0..items.len())
            .filter_map(|i| items.get(i).map(|it| it.verb))
            .collect();
        assert!(verbs.contains(&"logs"));
        assert!(verbs.contains(&"shells"));
        assert!(verbs.contains(&"context"));
        assert!(verbs.contains(&"back"));
        assert!(!verbs.contains(&"compact"));
        assert!(!verbs.contains(&"session"));
        assert!(!verbs.contains(&"sub-agent"));

        // Blocked slash command shows read-only notice below input
        app.slash("compact", &mut d);
        assert!(
            app.status
                .as_deref()
                .unwrap_or("")
                .contains("Sub-agent view is read-only"),
            "expected read-only notice, got {:?}",
            app.status
        );

        // Blocked free-text chat shows read-only notice and preserves shared draft
        app.clear_status();
        app.input = "hello worker".into();
        app.cursor = app.input.len();
        app.submit(&mut d);
        assert_eq!(app.input, "hello worker");
        assert!(app.status.as_deref().unwrap_or("").contains("chat input"));

        // Blocked shortcut (cycle_mode / cycle_thinking) shows read-only notice
        app.clear_status();
        app.cycle_mode(&mut d);
        assert!(app
            .status
            .as_deref()
            .unwrap_or("")
            .contains("permission mode"));

        // SubAgentEvent routes live text for sa_1, ignores sa_2 and parent text
        app.on_event(runeengine::proto::Event::SubAgentEvent {
            session: 7,
            sub_agent_id: "sa_1".into(),
            event: Box::new(runeengine::proto::Event::Text {
                session: 7,
                delta: "live worker text".into(),
            }),
        });
        app.on_event(runeengine::proto::Event::Text {
            session: 7,
            delta: "parent leak".into(),
        });
        let joined: String = app
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(joined.contains("live worker text"));
        assert!(!joined.contains("parent leak"));

        // Parent permission request raises alert banner without breaking sub-agent view
        app.on_event(runeengine::proto::Event::PermissionRequest {
            session: 7,
            req: "p1".into(),
            tool: "terminal_use".into(),
            action: "run".into(),
            preview: "ls".into(),
            remember_as: None,
            reach: Vec::new(),
            local_services: false,
            full_access: false,
            reason: None,
        });
        assert!(app.parent_needs_input.is_some());

        // Esc exits sub-agent view and flags reopening /sub-agent list
        app.on_key(Key::Esc, &mut d);
        assert!(app.viewing_sub_agent.is_none());
        assert!(app.reopen_sub_agents_after_view);
    }

    #[test]
    fn sub_agent_readonly_refusal_leaves_the_open_panel_and_whitelisted_commands_run() {
        let mut d = super::super::test_driver("sub-agent-readonly-panel");
        let mut app = App::for_test();
        app.session = Some(7);
        app.open_sub_agent_view("sa_1".into(), &mut d);
        app.awaiting_view = false;
        assert_eq!(app.viewing_sub_agent.as_deref(), Some("sa_1"));

        // Chat is refused with the panel the reader was using still open.
        app.show_panel(Panel::Logs);
        app.input = "hello worker".into();
        app.cursor = app.input.len();
        app.submit(&mut d);
        assert_eq!(app.panel, Panel::Logs, "refused chat closed the panel");
        assert_eq!(
            app.input, "hello worker",
            "refused chat must preserve the shared composer draft"
        );
        assert!(app.status.as_deref().unwrap_or("").contains("chat input"));

        // So is a command outside the whitelist, naming itself in the notice.
        app.clear_status();
        app.input = "/compact".into();
        app.cursor = app.input.len();
        app.submit(&mut d);
        assert_eq!(app.panel, Panel::Logs, "refused command closed the panel");
        assert!(app.status.as_deref().unwrap_or("").contains("/compact"));

        // A whitelisted command still runs: `/back` leaves the view.
        app.clear_status();
        app.input = "/back".into();
        app.cursor = app.input.len();
        app.submit(&mut d);
        assert!(app.viewing_sub_agent.is_none());
    }

    #[test]
    fn skill_command_inserts_mention_without_panel_and_deleting_it_cancels() {
        let mut d = super::super::test_driver("skill-mention-slash");
        let mut app = App::for_test();
        app.input = "/skill rune-sub-agents:67298328b8c06745".into();
        app.cursor = app.input.len();
        app.submit(&mut d);
        assert_eq!(app.input, "@rune-sub-agents ");
        assert_eq!(app.cursor, app.input.len());
        assert_eq!(app.panel, Panel::None);
        assert_eq!(super::super::ansi::mention_ranges(&app.input).len(), 1);
        assert_eq!(
            runeengine::capabilities::skills::mentions(&app.input),
            vec!["rune-sub-agents".to_string()]
        );
        // Backspacing the whole token cancels it; a partial suffix does not parse.
        for _ in 0..app.input.len() {
            app.on_key(Key::Backspace, &mut d);
        }
        assert!(app.input.is_empty());
        assert!(super::super::ansi::mention_ranges(&app.input).is_empty());
        assert_ne!(
            runeengine::capabilities::skills::mentions("@rune-sub-agent"),
            vec!["rune-sub-agents".to_string()],
            "a partial name no longer resolves the original skill"
        );
        d.engine.shutdown();
    }

    /// When the catalogue is known, `/skill` refuses a name it does not hold:
    /// only real skills are inserted (and painted blue).
    #[test]
    fn skill_command_refuses_a_name_the_catalogue_does_not_hold() {
        let mut d = super::super::test_driver("skill-mention-unknown");
        let mut app = App::for_test();
        app.skill_names.insert("rune-sub-agents".into());
        app.input = "/skill not-a-real-skill".into();
        app.cursor = app.input.len();
        app.submit(&mut d);
        assert_eq!(
            app.input, "",
            "a refused slash command is consumed, as every other one"
        );
        assert!(
            app.footer_text()
                .is_some_and(|t| t.contains("No skill named 'not-a-real-skill'")),
            "the refusal is said: {:?}",
            app.footer_text()
        );

        // A real name still inserts.
        app.input = "/skill rune-sub-agents".into();
        app.cursor = app.input.len();
        app.submit(&mut d);
        assert_eq!(app.input, "@rune-sub-agents ");

        // With no catalogue known the command cannot verify: it inserts and
        // lets the engine resolve at send, as before.
        app.skill_names.clear();
        app.input = "/skill whatever".into();
        app.cursor = app.input.len();
        app.submit(&mut d);
        assert_eq!(app.input, "@whatever ");

        d.engine.shutdown();
    }
    #[test]
    fn mcp_prompt_runs_directly_without_opening_the_capabilities_panel() {
        let mut d = super::super::test_driver("mcp-prompt-direct");
        let mut app = App::for_test();
        app.input = "/mcp prompt docs summarize".into();
        app.cursor = app.input.len();
        app.submit(&mut d);
        assert_eq!(app.panel, Panel::None);
        d.engine.shutdown();
    }

    #[test]
    fn sub_agent_view_shares_orchestrator_draft_and_keeps_refused_submit_text() {
        let mut d = super::super::test_driver("sub-agent-draft-keep");
        let mut app = App::for_test();
        app.session = Some(7);
        app.composition.ready = true;
        app.composition.authoritative.text = "keep this orchestrator draft".into();
        app.input = "keep this orchestrator draft".into();
        app.cursor = 9;
        app.history_draft = "older history draft".into();
        app.attached.push(runeengine::media::Attachment {
            name: "spec.md".into(),
            path: "/tmp/spec.md".into(),
            ..Default::default()
        });

        app.open_sub_agent_view("sa_1".into(), &mut d);
        assert_eq!(
            app.input, "keep this orchestrator draft",
            "sub-agent view shares the live orchestrator draft"
        );
        assert_eq!(app.cursor, 9);
        assert_eq!(
            app.attached.len(),
            1,
            "orchestrator attachments stay visible in the shared composer"
        );
        // Switching to another sub-agent keeps the shared draft intact.
        app.open_sub_agent_view("sa_2".into(), &mut d);
        assert_eq!(app.input, "keep this orchestrator draft");
        // Typing while inside sub-agent view stays linked to the shared draft,
        // and submitting chat is refused without clearing the user's words.
        app.input.push_str(" + note");
        app.cursor = app.input.len();
        app.submit(&mut d);
        assert_eq!(app.input, "keep this orchestrator draft + note");
        app.composition.urgent = true;
        app.sync_composer(&mut d, false);
        assert!(
            app.awaiting
                .values()
                .any(|what| matches!(what, Awaiting::ComposerEdit)),
            "edits in the shared composer sync to the orchestrator draft"
        );

        app.exit_sub_agent_view(true, &mut d);
        assert_eq!(app.input, "keep this orchestrator draft + note");
        assert_eq!(app.history_draft, "older history draft");
        assert_eq!(app.attached.len(), 1);
        assert_eq!(app.attached[0].name, "spec.md");
        d.engine.shutdown();
    }

    #[test]
    fn remote_branch_change_restores_target_branch_composer_on_view() {
        let mut app = App::for_test();
        app.session = Some(7);
        app.active_branch = "main".into();
        app.input = "draft on main".into();
        app.cursor = app.input.len();

        app.on_event(runeengine::proto::Event::SessionBranchChanged {
            session: 7,
            branch: "alt".into(),
            label: None,
            active_branch: Some("alt".into()),
        });
        assert_eq!(app.active_branch, "alt");
        assert!(app.restore_composer_on_view);

        let view = serde_json::json!({
            "session": 7,
            "branch": "alt",
            "mode": "ask",
            "composer": {
                "text": "draft on alt",
                "cursor": 5,
                "attachments": [],
                "settings": {},
                "mode": "ask",
                "revision": 3
            },
            "history": [],
            "toolcalls": [],
            "tasks": [],
            "turn_usage": [],
            "compactions": [],
            "live": {"events": []}
        });
        app.apply_view(&view);
        assert_eq!(app.input, "draft on alt");
        assert_eq!(app.cursor, 5);
        assert!(!app.restore_composer_on_view);
    }

    #[test]
    fn idle_ctrl_c_rearms_instead_of_quitting_when_quit_armed_expired() {
        let mut d = test_driver("ctrl-c-idle-ttl");
        let mut app = App::for_test();
        app.busy = false;
        app.quit_armed = true;
        app.quit_armed_at = Some(Instant::now() - std::time::Duration::from_secs(10));
        app.on_key(Key::Ctrl('c'), &mut d);
        assert!(
            !app.quit,
            "expired quit_armed must re-arm rather than quit on one Ctrl+C"
        );
        assert!(app.quit_armed);
        app.on_key(Key::Ctrl('c'), &mut d);
        assert!(app.quit);
        d.engine.shutdown();
    }

    #[test]
    fn subcommand_arg_hints_and_strict_slash_matching() {
        let mut app = App::for_test();
        let mut d = test_driver("slash-strict-and-hints");

        // Report 1: `/skills ` shows `<id>` / `<path>` inline in display_name().
        let skills_items = palette_items("/skills ", 8);
        let labels: Vec<String> = skills_items.iter().map(PaletteItem::display_name).collect();
        assert!(
            labels.iter().any(|l| l == "/skills show <id>"),
            "expected /skills show <id>, got {labels:?}"
        );
        assert!(labels.iter().any(|l| l == "/skills install <path>"));
        assert!(labels.iter().any(|l| l == "/skills update <path>"));

        let mcp_labels: Vec<String> = palette_items("/mcp ", 5)
            .iter()
            .map(PaletteItem::display_name)
            .collect();
        assert!(mcp_labels.iter().any(|l| l == "/mcp connect <id>"));
        assert!(mcp_labels
            .iter()
            .any(|l| l == "/mcp add <id> <url|command|json>"));
        assert!(mcp_labels
            .iter()
            .any(|l| l == "/mcp prompt <id> <name> [json]"));

        let cls_labels: Vec<String> = palette_items("/classifier ", 12)
            .iter()
            .map(PaletteItem::display_name)
            .collect();
        assert!(cls_labels
            .iter()
            .any(|l| l == "/classifier model <id|inherit>"));

        assert!(app.usage_tip("skills").contains("show <id>"));
        assert!(app.usage_tip("mcp").contains("connect <id>"));

        // Selecting `/skills show` inserts space and displays per-subcommand Usage.
        app.input = "/skills show".into();
        app.cursor = app.input.len();
        press(&mut app, &mut d, &[Key::Enter]);
        assert_eq!(app.input, "/skills show ");
        assert_eq!(app.status.as_deref(), Some("Usage: /skills show <id>"));

        // Report 2: invalid subcommand/argument shapes must NOT keep palette open.
        for bogus in [
            "/skills akw",
            "/skills 1d3",
            "/thinking akw",
            "/mode akw",
            "/theme 1d3",
            "/skills show a b",
            "/mcp connect a b",
            "/skills show 1 2 3",
            "/model config a b",
            "/model a b",
            "/set akw",
            "/set foo=bar",
            "/set a=b c d",
            "/detach +1",
            "/skill akw!",
            "/provider two words",
        ] {
            assert!(
                palette_items(bogus, bogus.len()).is_empty(),
                "palette must stay closed for invalid command shape `{bogus}`"
            );
        }

        // Valid shapes (including prefix completion with valid args) remain open.
        for valid in [
            "/skills show my-skill",
            "/skills install --scope user ./my-skill",
            "/mcp connect docs",
            "/mcp prompt docs greet {}",
            "/model config anthropic:claude-sonnet-4.5",
            "/model claude-sonnet-4.5",
            "/set ui.sidebar=true",
            "/set thinking=true",
            "/set generation.temperature=0.5",
            "/set sampling.temperature=0.5",
            "/set classifier.reload=true",
            "/se thinking=true",
            "/detach 1",
            "/detach all",
        ] {
            assert!(
                !palette_items(valid, valid.len()).is_empty(),
                "palette must remain open for valid command shape `{valid}`"
            );
        }
        let prefixed = palette_items("/se thinking=true", "/se thinking=true".len());
        assert_eq!(prefixed[0].verb, "set");
        assert!(prefixed[0].strong);

        d.engine.shutdown();
    }
}
