//! The interactive screen.
//!
//! # Shape
//!
//! One thread owns the engine and the screen. Everything that can arrive —
//! keystrokes, engine events, and the animation tick — is funnelled into a
//! single channel, so there is exactly one place where state changes and
//! exactly one place where the screen is drawn. No locks, no shared mutable
//! state between threads, and no possibility of a half-applied frame.
//!
//! ```text
//!   stdin ──► input thread ──┐
//!   engine ─► forwarder  ────┼──► Msg ──► App::handle ──► draw
//!   10 Hz  ─► ticker     ────┘
//! ```
//!
//! # Why a full screen rather than inline
//!
//! The session panel is drawn **beside the transcript**, and a panel cannot be
//! drawn next to scrollback the program no longer owns. So Rune takes the
//! alternate screen, keeps its own scrollback, and hands the terminal back
//! untouched on the way out — printing the tail of the conversation as it goes,
//! so a session still leaves something behind.

pub mod ansi;
pub mod banner;
pub mod blocks;
pub mod cli_ui;
#[path = "Composer.rs"]
pub mod composer;
pub mod draw;
mod editing;
mod editor;
mod footer;
#[path = "Highlight.rs"]
pub mod highlight;
pub mod input;
mod keys;
mod links;
pub mod markdown;
pub mod model_picker;
mod multiplexer;
mod panel_view;
pub mod panels;
#[cfg(test)]
mod source_style_tests;
use panel_view::PanelView;
mod permission;
pub mod picker;
pub mod pulse;
#[path = "Questions.rs"]
mod questions;
pub mod rewind;
mod selection;
#[cfg(test)]
mod selection_tests;
pub mod settings;
mod sgr;
pub mod shortcuts;
pub mod steps;
pub mod term;
mod terminal_preview;
pub mod theme;
mod thinking_count;
mod undo;
pub(crate) mod viewport;

use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

use runeengine::{Command, Event};
use serde_json::Value;

use crate::driver::Driver;
use blocks::{Block, Tool, ToolState};
use input::Key;

/// Counter animation cadence, matching a browser's requestAnimationFrame. The
/// event loop skips paint when no visible value changed, so idle Rune does not
/// compose sixty identical frames per second.
#[cfg(test)]
const TICK: Duration = Duration::from_millis(16);

/// How long the hands rest on the keyboard before a window being typed into
/// hands itself over to a newer build (owner, 2026-10-09).
pub const HANDOVER_IDLE: Duration = Duration::from_secs(3);

/// Transient status lines disappear after 8 seconds so the screen reverts to
/// showing the idle state / mode explanation.
/// A single ctrl+c arm expires after 4 seconds if not confirmed.
pub(crate) enum Msg {
    Key(Key),
    Event(Event),
    Tick,
    RemoteCommand(runeengine::proto::Command),
    SessionDetached(i64),
    HostUpgrade(i64),
    /// The event stream of a session ended without its host saying it was
    /// upgrading: the host went away, or the connection never reached the
    /// host that serves the session now. The stream's number tells the
    /// current one from one this window let go of on purpose.
    HostGone(i64, u64),
    /// The worker found the session's next host.
    Reconnected(
        i64,
        crate::session_ipc::SessionClient,
        std::sync::mpsc::Receiver<Event>,
    ),
    /// The worker could neither reach a host nor start one.
    ReconnectFailed(i64, String),
    /// Latest available release label from `api.atoryn.com/Studio/version.json`,
    /// or `None` when up to date or unavailable.
    #[cfg_attr(test, allow(dead_code))]
    LatestRelease(Option<String>),
}

/// Which overlay is open, if any.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Panel {
    None,
    Link,
    Settings,
    Tasks,
    Undo,
    /// Put back what an undo replaced (`/redo`).
    Redo,
    Help,
    Capabilities,
    /// What happened behind the conversation (`/logs`).
    Logs,
    /// What the model holds that the conversation does not show (`/context`).
    Context,
    /// Live and recent background shell processes (`/shells`).
    Shells,
    /// Full unsent draft viewer and cross-process workspace drafts (`/draft`).
    Drafts,
    /// Rewind conversation & files to an earlier user turn (`/rewind`).
    Rewind,
    /// Active and recent delegated sub-agents (`/sub-agent`).
    SubAgents,
}

/// How many lines of a session's log the panel holds — the newest ones.
const LOG_LINES: usize = 2000;

/// Stable identity of one `/logs` row so multiple rows stay open across
/// live appends, buffer trimming, and `/logs all|warn|error` filter changes.
pub type LogEntryKey = (i64, String, String, String);

/// What an outstanding request was for, so its answer can be put somewhere.
///
/// The screen never blocks on the engine, so every question it asks is a row in
/// this table until the matching ack arrives.
/// Smooth, anti-glitch loading transition shown centered in the content area
/// during session/branch switches, rewind reloads, reconnects, and slow async panels.
#[derive(Debug, Clone)]
pub struct Transition {
    pub label: String,
    pub started: Instant,
    pub show_after: Duration,
    pub min_until: Option<Instant>,
    pub ready_view: Option<Value>,
    pub done: bool,
    pub is_panel: bool,
    pub was_drawn: bool,
}

impl Transition {
    pub fn visible_at(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) >= self.show_after
    }
}

#[derive(Clone, PartialEq)]
pub enum Awaiting {
    /// Settings, in the shape the panel draws, read when the preference
    /// requests numbered up to `serial` had been asked. An answer read before a
    /// later change is older than that change's own answer and never replaces
    /// it (a draft's model snapped back to the one before, owner 2026-10-15).
    Settings {
        serial: u64,
    },
    DraftOpened,
    LinkOpened,
    DraftSaved,
    ComposerEdit,
    Promoted,
    Providers,
    Capabilities,
    SkillCatalog,
    Catalogue(String),
    Prompt {
        text: String,
        media: Vec<runeengine::media::Attachment>,
    },
    /// A mode switch, shown before the engine agreed: `previous` is what the
    /// footer goes back to if it refuses, so the screen never claims a mode the
    /// engine does not enforce.
    Mode {
        previous: String,
        next: String,
    },
    /// The resume that re-registers this window with a new host.
    Resumed,
    /// Undoing or redoing one file (`checkpoint.restore` / `checkpoint.redo`).
    Restored {
        file: String,
        side: undo::Side,
    },
    /// The files `/undo` or `/redo` lists, asked for as the panel opens.
    UndoFiles {
        side: undo::Side,
    },
    /// What undoing or redoing one file would change (Alt+S).
    UndoDiff {
        file: String,
        side: undo::Side,
    },
    RewindPreview,
    Rewound {
        turn: i64,
    },
    NewSession,
    Compact,
    Sessions,
    /// The session's log, read from disk when the panel opens.
    Logs,
    /// What the model holds beyond the conversation, asked of the engine when
    /// the panel opens.
    Context,
    /// Live background shell processes and their output tails (`/shells`).
    Shells,
    /// Branch rows (including live turn counts) for the session picker's
    /// branch view, loaded when that view opens.
    SessionBranches(i64),
    /// Delegated sub-agents spawned in this session (`/sub-agent`).
    SubAgents,
    /// The session's view, asked for after a reconnect.
    View,
    Preferences(settings::Request),
    ModelConfig {
        provider: String,
        model: String,
        select_session: Option<i64>,
        previous: Option<Box<runeengine::settings::providers::ModelInfo>>,
    },
}

#[path = "McpInput.rs"]
mod mcp_input;
mod navigation;
#[cfg(test)]
mod navigation_tests;

/// What the wheel does in the Shells panel, for one session.
///
/// `Auto` is the default and reads the screen tick by tick: while the
/// selected open entry's content still reaches below the 70% line of the
/// screen the wheel scrolls the screen — a long output has to be readable —
/// and once it does not, the wheel chooses entries. `Screen` and `Entry`
/// pin either half of that, cycled by the panel's mode shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShellScroll {
    #[default]
    Auto,
    Screen,
    Entry,
}

impl ShellScroll {
    /// The next mode in the cycle: auto → screen → entry → auto.
    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::Screen,
            Self::Screen => Self::Entry,
            Self::Entry => Self::Auto,
        }
    }

    /// What the footer and the panel hint call it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "AUTO",
            Self::Screen => "SCREEN",
            Self::Entry => "ENTRY",
        }
    }
}

/// One message the engine has not yet said it took: sent from this window, or
/// queued from another window of the session. Drawn where it was typed until
/// the engine's `TurnStart` for it, which only recognises it; never sent again
/// from here — the engine holds the queue.
#[derive(Clone, Debug)]
pub struct QueuedSteer {
    pub text: String,
    /// Typed in another window of the session: drawn here so every window shows
    /// the same, never sent from here.
    pub remote: bool,
    /// The composer entry the engine filed this message under, once it has: the
    /// message is one thing, and the engine's word on it must not draw it twice.
    pub pending_id: Option<i64>,
    /// A `!` command submitted while the session was busy: drawn as its own
    /// queued `Block::Tool`, never as a `Block::User` box (Poin 3).
    pub manual_shell: bool,
}

/// The messages waiting for the engine, in the order they were typed.
#[derive(Clone, Debug)]
pub struct QueuedPrompt {
    pub steers: Vec<QueuedSteer>,
    pub first_user_block: usize,
}

/// A background notification shown pinned at the tail while a turn is in flight,
/// awaiting adoption when the engine drains it into `Event::TurnStart`.
#[derive(Clone, Debug)]
pub struct QueuedNotification {
    pub text: String,
    pub block_idx: usize,
}

/// Which plan item the side panel was cut at, and how far into it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlanAnchor {
    pub item: usize,
    pub row: usize,
}

/// Where the reader is in the conversation, held by what they are reading
/// rather than by a row number.
///
/// # Why the text is not enough
///
/// The first non-blank row on screen, as text, survives rows changing above
/// it while the width holds. It does not survive a new width: the side panel
/// opening, or the terminal resized, wraps every paragraph again, the row's
/// text is gone, and the old fallback kept the *row number* — which after a
/// reflow is a different part of the conversation (the reader at paragraph 130
/// landed on 65 when the side panel opened). [`Place`] names the drawn group
/// the row belongs to and how far into it the row sat, so a new layout finds
/// the same part of the same group.
#[derive(Clone, Debug, PartialEq)]
pub struct Anchor {
    /// The row's text, colour taken out.
    pub text: String,
    /// The row's distance from the top of the screen.
    pub offset: usize,
    /// The group the row was drawn in, when it was in one (the wordmark is
    /// not).
    pub place: Option<Place>,
}

/// A row as a position inside its drawn group.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    pub group: usize,
    pub row: usize,
    /// The group's height when the row was taken, so a reflowed group can be
    /// entered at the same fraction of its height.
    pub rows: usize,
    /// The width the group was laid out at.
    pub width: usize,
}

/// How many times further a notch goes with Ctrl or Alt held (owner,
/// 2026-10-09: two rows a notch, six with the modifier).
pub const FAST_WHEEL: usize = 3;

/// What a wheel gesture still owes the transcript, in rows: positive toward
/// the top, negative toward the live end. Paid in shares by
/// [`App::glide_step`].
#[derive(Debug, Clone, Copy)]
pub struct Glide {
    pub owed: isize,
}

/// Orchestrator composer state stashed while inspecting a read-only sub-agent view.
#[derive(Clone)]
pub(super) struct SavedComposer {
    pub input: String,
    pub cursor: usize,
    pub attached: Vec<runeengine::media::Attachment>,
    pub history_draft: String,
    pub history_index: Option<usize>,
    pub history_saved: Option<runeengine::store::composer::Composer>,
    pub palette_dismissed: Option<(String, usize)>,
    pub dirty_since: Option<Instant>,
}

pub struct App {
    /// The release the session's host runs, as it reported it — what the
    /// window follows when the host is later (`is_cli_outdated`). Never what
    /// the screen calls this window's version: that is the build this process
    /// runs, `runeengine::VERSION` (owner, 2026-10-10 — a window still on
    /// 0.3.7 showed its host's 0.3.8 and looked updated when it was not).
    pub host_version: String,
    /// The attached host announced `HostUpgrading` for this handover. Until
    /// then the window leaves the upgrade to its host, so the `Updating Rune`
    /// transition is shown instead of racing ahead with a silent exec.
    pub host_upgraded: bool,
    /// Whether this window said a newer build is installed where it cannot
    /// become that build in place (`platform::REPLACES_IN_PLACE`): said once.
    pub told_newer_build: bool,
    pub queued_prompt: Option<QueuedPrompt>,
    pub queued_notifications: Vec<QueuedNotification>,
    /// A summary can be working while no inference turn runs.
    pub compacting: Option<Instant>,
    /// Active compaction attempt identifier (`cmp_N`), so an earlier cancelled
    /// attempt finishing late cannot clear a newer attempt's indicator.
    pub compacting_id: Option<String>,
    pending_model_selection: Option<(Option<i64>, String, String)>,
    pub mcp_input: Option<mcp_input::Form>,
    pub capability_view: Value,
    /// The skill names an `@mention` resolves to, from the engine's own
    /// catalogue. The composer and transcript paint a mention blue only when
    /// its name is here; everything else stays the user's normal ink.
    pub skill_names: std::collections::HashSet<String>,
    /// The engine said the skill list changed (`Event::Context`); ask for the
    /// fresh catalogue once the driver is reachable again.
    pub skill_catalog_refresh_due: bool,
    pub blocks: Vec<Block>,
    pub input: String,
    pub(super) input_editor: editing::State,
    /// Files going with the next question.
    ///
    /// Held here rather than written into the text, because a path in a sentence
    /// is a path the model reads and an attachment is a file the model *sees* —
    /// and only one of those two can be taken back with a keystroke.
    pub attached: Vec<runeengine::media::Attachment>,
    pub attachment_catalogues: std::collections::HashSet<String>,
    pub cursor: usize,
    /// The composer's text column width as of the last frame — the width its
    /// soft wrap happened at.
    ///
    /// `↑` and `↓` have to move the caret by **what the reader sees**, one
    /// wrapped row at a time, and only the renderer knows where the wrap fell.
    /// The composer publishes it here so the keyboard and the eye agree about
    /// what "the line above" means.
    pub composer_width: usize,
    /// First visible wrapped row in a long composer. Kept separately from the
    /// transcript scroll so caret navigation can reveal input without moving chat.
    pub composer_first_row: usize,
    /// Rendered input rows with their exact display-to-source byte map.
    composer_hit_rows: Vec<draw::ComposerRow>,
    /// Sent prompt history for replay via PageUp / PageDown. It belongs to
    /// the session: nothing from the workspace's other sessions is ever
    /// merged in, and `/new` empties it with the rest of the transcript.
    pub prompt_history: Vec<String>,
    pub history_index: Option<usize>,
    pub history_draft: String,
    /// Lines scrolled up from the bottom. Zero means following the newest.
    pub scroll: usize,
    /// Geometry of the previous content frame. Together with `scroll`, this
    /// identifies the top row the user is reading so streaming can add lines
    /// beneath it without dragging the viewport down.
    pub drawn_rows: usize,
    pub drawn_viewport: usize,
    /// A non-empty line from the visible viewport and its offset from the top.
    /// This survives activity rows changing above it, where row-count
    /// arithmetic alone would still move the reader.
    pub scroll_anchor: Option<Anchor>,
    /// The overlay's own scroll; see [`PanelView`].
    pub panel_view: PanelView,
    /// The distance a wheel gesture still has to cover; see
    /// [`App::wheel_scroll`].
    pub glide: Option<Glide>,
    /// The drawn conversation, kept between frames so a frame only redraws the
    /// blocks whose own content moved. See [`draw::Transcript`].
    pub transcript_cache: Option<draw::Transcript>,
    /// Marked true whenever blocks, events, verbose mode, or folding change.
    pub transcript_dirty: bool,
    /// The information panel beside the transcript. Session, context, plan —
    /// see [`draw::sidebar`]. It used to hold one step's raw arguments, which
    /// is what the transcript itself now shows properly.
    pub sidebar: bool,
    /// Rows of the panel's list hidden above the scroll window — plan items
    /// first, then the FILE CHANGE rows below them — so the panel starts
    /// partway down the list. Zero means the very first row is at the top.
    ///
    /// Separate from [`App::scroll`] on purpose, and measured from the opposite
    /// end: the transcript counts rows raised from the bottom, because it grows
    /// downwards as a turn streams; the panel's list is read in order, so
    /// counting from the top is what "scrolled past the first screen" means.
    ///
    /// One number for two panes would lose the reader's place in each one on
    /// every move, and a wheel over the panel is not a gesture about the chat
    /// beside it.
    pub plan_scroll: usize,
    /// Where the panel's list was cut, so the next frame can find the same row
    /// again.
    ///
    /// `None` while the panel is following the live end, which is its state
    /// before the reader has touched it and again after they scroll back to the
    /// newest row. A deliberate scroll sets the anchor to `None` — see
    /// [`plan_scroll_by`] — and that is the signal to the renderer that the
    /// number in `plan_scroll` is the reader's own and must not be second
    /// guessed.
    ///
    /// When it *is* `Some`, it is an **item number over the combined list**,
    /// not the text of the row: plan items count `0..n`, and the FILE CHANGE
    /// rows continue `n..n+m` in first-touch order (section headings are
    /// chrome, not list items). A row's text changes under the reader while they are
    /// looking at it — `○` becomes `◐` becomes `●`, and the heading's count
    /// moves with it — so a text anchor loses its own line and the panel
    /// jumps. An item's number never moves: both sections are append-only and
    /// their order is fixed, so "the reader was looking at item 20" stays true
    /// while item 3 finishes and the list grows.
    pub plan_anchor: Option<PlanAnchor>,
    /// The rows of the ask-user card on the last frame, as one-based **screen**
    /// rows, published for the wheel: a card that overflows owns the wheel
    /// only where the card actually is, and the transcript above it stays the
    /// reader's — the row-scoped rule the side panel lives by. `None` whenever
    /// no card is up.
    pub questions_card: Option<(u16, u16)>,
    /// Where the side panel sits on screen, as a one-based column range, or
    /// `None` when the split is off or the terminal is too narrow to have one.
    ///
    /// The wheel reads this to answer "what is under the pointer". Recomputing
    /// the split here instead would be a second layout calculation that agrees
    /// with the renderer's until the day one of the two is edited — see the
    /// note on [`draw::Hit`], which is the same argument for the same reason.
    pub sidebar_cols: Option<(u16, u16)>,
    pub sidebar_last_row: u16,
    /// Where the last frame drew the jump-to-latest hint: its one-based screen
    /// row and first and last column. The renderer's geometry, published for
    /// the click — the same argument as `sidebar_cols`.
    pub jump_hint: Option<(u16, u16, u16)>,
    /// How far the panel's list — plan items and FILE CHANGE rows together —
    /// can be scrolled, in rows, as of the last frame.
    ///
    /// Published by the renderer because the renderer is what knows: the height
    /// of the panel depends on the footer, and the height of the list depends on
    /// how each row wraps. The wheel asks this to decide whether the panel can
    /// move before it takes the gesture, and a list that fits entirely must not
    /// be able to steal it.
    pub plan_max: usize,
    pub verbose: bool,
    pub panel: Panel,
    pub panel_row: usize,
    pub preferences: settings::State,
    /// What each row of the last frame was, so a click can be answered from the
    /// layout that produced it rather than from a second guess at it.
    pub hits: Vec<draw::Hit>,
    pub links: Vec<links::Link>,
    pub link_target: Option<String>,
    /// Terminal screen coordinate (row, col) for the hardware cursor (1-indexed).
    /// When `Some`, the terminal displays a steady bar cursor at that cell.
    /// When `None` (e.g. during permission question or idle), hardware cursor is hidden.
    pub cursor_terminal: Option<(u16, u16)>,
    /// Drag selection and the unstyled rows it selects from. Keeping the rows
    /// from the exact frame prevents a second renderer from guessing what was
    /// under a coordinate.
    pub selection: Option<draw::Selection>,
    pub selection_rows: Vec<selection::Row>,
    pub selection_size: Option<(u16, u16)>,
    pub selection_cancelled: bool,
    /// True once a mouse drag moved beyond 1 cell of its press anchor, so a
    /// tiny 1-cell hand jitter over clickable controls still registers as click.
    pub selection_far: bool,
    /// Which command the `/` palette has under its cursor. Reset by every
    /// keystroke that changes what is being searched for.
    pub palette_row: usize,
    /// Whether the user explicitly moved/cycled the palette cursor (`↑`, `↓`, `Tab`, wheel).
    /// When false and the query only matched command descriptions (weak match),
    /// no item is pre-selected so `Enter` sends prose rather than hijacking it.
    pub palette_picked: bool,
    /// The top visible item index in the `/` palette, maintaining scroll margin.
    pub palette_scroll: usize,
    /// Snapshot `(input, cursor)` at which the user dismissed the slash palette
    /// with `Esc` without erasing their typed message.
    pub palette_dismissed: Option<(String, usize)>,
    palette_cache: std::sync::Mutex<Option<keys::PaletteCache>>,
    /// Which answer the permission card has under its cursor.
    pub ask_choice: usize,
    permission: permission::State,
    pub session: Option<i64>,
    pub composition: composer::State,
    pub project: String,
    pub mode: String,
    pub settings: Value,
    pub providers: Value,
    pub pending_provider_refresh: bool,
    /// The configuration generation this window last followed
    /// ([`App::reload_configuration`]).
    pub config_generation: u64,
    /// `ui.mouse` changed: the terminal is told at the next frame.
    pub mouse_dirty: bool,
    pub busy: bool,
    /// The model's context window, for the meter in the sidebar. Zero until the
    /// settings arrive, and the meter simply does not draw until then rather
    /// than inventing a denominator.
    pub context: u64,
    /// The strongest thing happening right now. Never regresses to "Thinking"
    /// once real work has started — a label that goes backwards reads as the
    /// work being undone.
    pub label: String,
    pub frame: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// The part of the newest prompt the provider served from its cache.
    pub cached_tokens: u64,
    /// Context window tokens used in the latest request.
    pub context_used: u64,
    /// Cumulative input tokens consumed in this session.
    pub tok_in: u64,
    /// Cumulative output tokens produced in this session.
    pub tok_out: u64,
    /// Cumulative cache tokens consumed in this session.
    pub cache_in: u64,
    /// What this session has cost so far, in US dollars — accumulated per call.
    pub cost: f64,
    pub unpriced_calls: u64,
    /// Distinct `provider:model` names that still lack pricing in this session.
    pub unpriced_models: Vec<String>,
    /// Distinct `provider:model` pairs paired with their unpriced request count.
    pub unpriced_model_counts: Vec<(String, u64)>,
    /// Requests with a price, from the engine's [`Event::Spend`].
    pub priced_calls: u64,
    /// The model's request now streaming, counted in this window: one more
    /// after each request's usage. A thinking keeps the one it came with
    /// (`Block::Thinking::round`), so its count finds it by that and never by
    /// a position — blocks come and go around it (a session switched, another
    /// window's message drawn, a waiting message inserted after it).
    pub round: u64,
    /// Whether the terminal is reporting the pointer to us. Read from
    /// `~/.rune/rune.toml` at start-up and switchable from the settings
    /// screen. When on, Rune owns selection and copies it on release; when off,
    /// the terminal owns selection and alternate scrolling.
    pub mouse: bool,
    /// The active visual color theme.
    pub theme: theme::ThemeMode,
    /// Spend, in dollars, at which to say something once. Zero is off, which is
    /// the default — see `Limits::warn_spend_usd`.
    pub warn_spend: f64,
    /// Whether that has already been said. A guardrail that repeats every turn
    /// is one the reader learns to skip past.
    warned_spend: bool,
    pub turn_started: Option<Instant>,
    pub turn_start_block: usize,
    pub active_turn: i64,
    pub turn_tok_in: u64,
    pub turn_tok_out: u64,
    pub turn_steps: usize,
    pub pending: Option<blocks::Ask>,
    pub questions: Option<questions::State>,
    pub tasks: Vec<Value>,
    /// The session's log: read when the panel opens, extended live.
    pub logs: Vec<runeengine::proto::LogEntry>,
    /// What the model holds that the conversation does not show: system prompt,
    /// tools, injected messages, summary and status.
    pub context_view: Value,
    /// Live background shell summaries pushed by `Event::BackgroundTasks`.
    pub background_tasks: Vec<runeengine::proto::BackgroundShell>,
    /// Number of background shells currently running or waiting for input.
    pub running_shells: usize,
    /// Detailed background shell entries (including live output tail) for `/shells`.
    pub shells_detail: Vec<Value>,
    /// Task IDs whose live output boxes are expanded inside `/shells` (multiple open).
    pub shell_open: std::collections::HashSet<String>,
    /// The Shells panel's wheel mode per session: the mode is the session's
    /// own, remembered for as long as the session is used and shown in the
    /// footer only while that panel is open.
    pub shell_scrolls: std::collections::HashMap<i64, ShellScroll>,
    /// Live and recent sub-agents in this session (`/sub-agent`).
    pub sub_agents: Vec<runeengine::proto::SubAgentSummary>,
    /// Sub-agent ID currently opened in `/sub-agent` detail view.
    pub sub_agent_open: Option<String>,
    /// Sub-agent ID currently viewed in full read-only session UI mode.
    pub viewing_sub_agent: Option<String>,
    /// Live metadata of the sub-agent currently being viewed.
    pub viewing_sub_agent_meta: Option<runeengine::proto::SubAgentSummary>,
    /// Alert shown in sub-agent view when the main orchestrator needs user input.
    pub parent_needs_input: Option<String>,
    /// When returning from sub-agent view via Esc, reopen `/sub-agent` after parent view loads.
    pub reopen_sub_agents_after_view: bool,
    /// Orchestrator draft stashed while viewing a read-only sub-agent session.
    pub(super) saved_orchestrator_composer: Option<SavedComposer>,
    /// Set by `Event::SessionBranchChanged` so the subsequent `SessionView`
    /// restores the target branch's composer even though `active_branch` was
    /// already updated before the view arrived.
    pub(super) restore_composer_on_view: bool,
    /// Set by `tick()` or `Event::BackgroundTasks` while `/shells` is open.
    pub shells_refresh_due: bool,
    /// Set by `tick()` while `/draft` is open to refresh cross-process drafts.
    pub drafts_refresh_due: bool,
    /// A view of the session has been asked for and has not come: whatever the
    /// stream says until it does is inside it, so none of it is applied.
    pub awaiting_view: bool,
    /// The composer entries (messages waiting for the running turn) that are
    /// already on screen, so none is drawn twice.
    pub shown_pending: std::collections::HashSet<i64>,
    /// This window drew the message it just sent before the engine stored it;
    /// the engine's word on the turn is that block's echo, not a new message.
    /// The last turn the stored conversation drew on this screen. A session's
    /// first message is stored by the window that wrote it before its host
    /// announces it, so a view taken between the two holds it as history and
    /// the announcement that follows is not a message to draw again.
    pub stored_turn: i64,
    /// The terminal draws a glide as motion (`draw::Screen::keeps_up`: it
    /// shows frames whole and takes them fast). Where it does not, a wheel
    /// notch jumps: on Konsole a glide was 445 ms of stutter after the hand
    /// stopped. Until the terminal has answered, as before it was asked.
    pub terminal_keeps_up: bool,
    /// When enabled (`Ctrl+F`), plain mouse wheel scrolling moves `FAST_WHEEL`×
    /// faster without needing `Ctrl` or `Alt` held (works on terminals that
    /// capture `Ctrl+Scroll` for font zoom).
    pub fast_scroll: bool,
    /// Timestamp of the latest mouse wheel notch, used to prioritize scroll
    /// repaints over non-critical ticks on software-rendered terminals.
    pub last_wheel_at: Option<Instant>,
    /// Cached sidebar render to avoid rebuilding stats/plan/files on every scroll frame.
    sidebar_cache: Option<(u64, draw::SidebarSnapshot)>,
    /// Active loading transition overlay for session/branch switches, rewind
    /// reloads, host reconnects, and slow async panels.
    pub transition: Option<Transition>,
    /// Newer release label reported by `api.atoryn.com/Studio/version.json`, if any.
    pub available_update: Option<String>,
    /// The least severe line the panel shows (`/logs warn`, `/logs error`).
    pub log_floor: runeengine::proto::LogLevel,
    /// Entries whose detail view is open in `/logs` (supports multiple open).
    pub log_open: std::collections::HashSet<LogEntryKey>,
    pub session_picker: Option<picker::SessionPicker>,
    pub pending_session_switch: Option<(i64, Option<String>)>,
    pub active_branch: String,
    pub rewind_turns: Vec<rewind::TurnEntry>,
    pub rewind_armed: Option<rewind::Arm>,
    pub pending_rewind_reload: bool,
    /// Notifications shown when they were raised and not yet read by the
    /// model: the `turn_start` that hands each one over draws nothing new.
    pub notified: Vec<String>,
    /// The undo panel's file diff (Alt+S), shown in place of its list. The
    /// list itself is `file_changes`: the side panel's rows. See [`undo`].
    pub undo_diff: Option<undo::Shown>,
    /// The restore a first Enter armed; a second one within
    /// [`undo::CONFIRM`] does it.
    pub undo_armed: Option<undo::Arm>,
    /// Why the engine refused the last diff or restore, said in the undo
    /// panel until the choice changes. The status line is the turn's, and the
    /// turn's next word replaced it within a second.
    pub undo_refused: Option<String>,
    /// The files there is a redo for, as `checkpoint.redos` (or the last
    /// undo or redo) answered: what `/redo` lists.
    pub redo_files: Vec<Value>,
    /// What this session has done to every file it touched — the engine's
    /// session tally, one row per path with its session-long `+N −N`. Delivered
    /// on resume, re-sent by every round that changed it, and refreshed after a
    /// restore. The side panel's FILE CHANGE section renders it.
    pub file_changes: Vec<Value>,
    pub status: Option<String>,
    pub status_at: Option<Instant>,
    footer: footer::State,
    /// Latest live backoff value; confirmations and readable notices may cover it.
    pub retry_status: Option<String>,
    pub sandbox: String,
    pub sandbox_ok: bool,
    pub escapes: Vec<String>,
    pub awaiting: std::collections::HashMap<u64, Awaiting>,
    pub title: Option<String>,
    pub started_at: i64,
    pub run_started_at: i64,
    pub accumulated_seconds: u64,
    pub steps: usize,
    pub turns: usize,
    /// Set after the first ctrl+c; another within the deadline leaves Rune.
    pub quit_armed: bool,
    pub quit_armed_at: Option<Instant>,
    /// Set after the first Esc while AI is running; a second Esc stops it.
    pub stop_armed: bool,
    pub stop_armed_at: Option<Instant>,
    /// Set by `ctrl+l`: the next paint must redraw every row, not only the ones
    /// whose frame text moved. The one way back from a screen the differential
    /// painter can no longer trust — see [`draw::Screen::render`].
    pub resync: bool,
    /// A reconnect finished: try handing this window over to the installed
    /// build at the next chance.
    pub handover_due: bool,
    /// The host speaks another protocol version. Handover then no longer
    /// waits for an empty composer — the input travels with it.
    pub protocol_skew: bool,
    /// Keys read from the terminal and applied here, counted as the reader
    /// counts the ones it sent ([`input::sent`]).
    pub keys_applied: u64,
    /// When the last of them came.
    pub last_key: Option<Instant>,
    /// Handovers in a row that led to this window, and when the last was —
    /// carried into the next one, so a build that keeps handing over to
    /// itself is stopped.
    pub handover_chain: crate::handover::Chain,
    pub quit: bool,
}

pub(crate) fn runtime_configuration() -> &'static runeengine::settings::configuration::Shared {
    static CONFIG: std::sync::OnceLock<runeengine::settings::configuration::Shared> =
        std::sync::OnceLock::new();
    CONFIG.get_or_init(|| {
        settings_home()
            .and_then(|home| runeengine::settings::configuration::Shared::load(&home))
            .unwrap_or_default()
    })
}

/// The home whose `rune.toml` a window reads. A test reads none and runs on
/// the defaults in `FIELDS`: reading the owner's live file made a test's
/// result depend on how the owner had set Rune up (found 2026-10-09, when the
/// owner's `ui.scroll_lines = 3` failed a test of the default).
fn settings_home() -> runeengine::Result<std::path::PathBuf> {
    #[cfg(test)]
    {
        Err(runeengine::Error::NotFound(
            "a test reads no configuration".into(),
        ))
    }
    #[cfg(not(test))]
    {
        runeengine::store::Db::home_dir()
    }
}

impl App {
    pub fn current_active_seconds(&self) -> u64 {
        if self.run_started_at > 0 {
            let elapsed = (runeengine::store::now_ms() - self.run_started_at).max(0) / 1000;
            self.accumulated_seconds.saturating_add(elapsed as u64)
        } else {
            self.accumulated_seconds
        }
    }

    pub fn set_theme_optimistic(&mut self, next: theme::ThemeMode) {
        self.theme = next;
        theme::set_theme(next);
        self.transcript_cache = None;
        self.transcript_dirty = true;
        self.resync = true;
    }

    pub fn set_theme(&mut self, next: theme::ThemeMode) {
        #[cfg(not(test))]
        {
            let saved = runeengine::store::Db::home_dir().and_then(|home| {
                runeengine::settings::configuration::Configuration::edit(
                    &home,
                    Some("ui.theme"),
                    Some(serde_json::Value::String(next.name().to_string())),
                    false,
                    None,
                )
            });
            if saved.is_err() {
                self.note("Could not save the theme. Check configuration access and try again.");
                return;
            }
        }
        self.set_theme_optimistic(next);
        self.note(format!("Theme: {}", next.label()));
    }

    pub fn set_sidebar_optimistic(&mut self, enabled: bool) {
        self.sidebar = enabled;
        self.transcript_dirty = true;
        self.resync = true;
    }

    pub fn set_sidebar(&mut self, enabled: bool) {
        #[cfg(not(test))]
        {
            let _ = runeengine::store::Db::home_dir().and_then(|home| {
                runeengine::settings::configuration::Configuration::edit(
                    &home,
                    Some("ui.sidebar"),
                    Some(serde_json::Value::Bool(enabled)),
                    false,
                    None,
                )
            });
        }
        self.set_sidebar_optimistic(enabled);
    }
}

/// A real engine on a throwaway database, for the tests that need one.
///
/// The keyboard cannot be tested without one: every key that does anything sends
/// a command, and a fake would be testing the fake. One helper, shared, because
/// two ways of starting an engine for a test is two ways for a test to be
/// starting a different engine from the one it means to.
#[cfg(test)]
pub fn test_driver(name: &str) -> Driver {
    let base = std::env::temp_dir()
        .join("rune-test")
        .join(format!("rune-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    Driver::start(crate::driver::Options {
        db: Some(base.join("rune.db")),
        read_only: false,
        one_shot: false,
        script: None,
        request_next: None,
    })
    .expect("the engine should start")
}

#[cfg(test)]
impl App {
    /// A screen with nothing in it, for the rendering tests. Not a shortcut past
    /// the real constructor: it goes through it.
    pub fn for_test() -> App {
        let mut app = App::new(
            Some(1),
            "/tmp/project".into(),
            &runeengine::proto::SandboxReport {
                kind: "landlock".into(),
                abi: 6,
                enforced: true,
                reason: None,
                escapes: Vec::new(),
            },
        );
        // App::new reads the developer's real ~/.rune for theme/sidebar/mouse/spend,
        // which makes any UI test that asserts an initial value host-dependent (a
        // `sidebar = true` in the owner's rune.toml fails `!app.sidebar`). Pin every
        // environment-read field to the engine default so a test means the same thing
        // on every machine.
        let defaults = runeengine::limits::Limits::default();
        app.theme = theme::ThemeMode::Violet;
        app.sidebar = defaults.sidebar();
        app.mouse = defaults.mouse();
        app.warn_spend = defaults.warn_spend_usd();
        app.composer_width = 80;
        app
    }

    /// The same screen, with a settings payload already in place.
    pub fn for_test_with(settings: Value) -> App {
        let mut app = App::for_test();
        app.take_settings(settings);
        app
    }
}

type StartupLoad = (
    Option<i64>,
    Option<Value>,
    runeengine::proto::SandboxReport,
    Value,
    Option<Value>,
    Option<runeengine::store::composer::Composer>,
    Option<Result<Value, String>>,
    Option<Value>,
);

/// The old connection and what switching a session/branch read: the resume, the
/// view, and the branch's own composer.
type SwitchLoad = (
    Option<crate::session_ipc::SessionClient>,
    i64,
    Value,
    Result<Value, String>,
    Option<runeengine::store::composer::Composer>,
);

/// Open the window. `handed` is what a previous window handed over when it
/// activated this build (`crate::handover`); `refused` says why a handover
/// could not be read, when one could not.
pub fn run(
    d: Driver,
    project: String,
    resume: Option<i64>,
    branch: Option<String>,
    handed: Option<crate::handover::Window>,
    refused: Option<String>,
) -> Result<(), String> {
    run_with_term(d, project, resume, branch, handed, refused, None)
}

/// Start the engine beneath the update transition for a live handover.
///
/// `Driver::start` opens the home, database and settings; on a real home that
/// takes long enough that leaving it before the first handover frame showed
/// the old screen frozen. Entering the terminal and painting `Finishing
/// update` first keeps the spinner animating through startup; the returned
/// terminal continues into [`run_with_term`] without being taken twice.
pub fn start_driver_with_loading(
    options: crate::driver::Options,
    background: Option<[u8; 3]>,
) -> Result<(Driver, Option<term::Term>), String> {
    if !term::is_tty() {
        return Ok((crate::driver::Driver::start(options)?, None));
    }
    let initial_limits = settings_home()
        .and_then(|home| runeengine::limits::Limits::load(&home))
        .unwrap_or_default();
    if let Some(tm) = theme::ThemeMode::parse(&initial_limits.theme()) {
        theme::set_theme(tm);
    }
    // The previous window already resolved the terminal background (or an
    // older record left it to the environment/default). Install it before
    // `Term::enter` so the successor paints `Finishing update` immediately
    // instead of waiting up to 120 ms for a colour probe it does not need.
    theme::install_handover_background(background);
    term::guard_panics();
    let term = term::enter_or_report(initial_limits.mouse())?;
    let d = draw::run_with_loading_transition(
        Some(&term),
        HANDOVER_LOADING_LABEL,
        Duration::ZERO,
        Duration::ZERO,
        move || crate::driver::Driver::start(options),
    )?;
    Ok((d, Some(term)))
}

pub fn run_with_term(
    mut d: Driver,
    project: String,
    resume: Option<i64>,
    branch: Option<String>,
    handed: Option<crate::handover::Window>,
    refused: Option<String>,
    existing_term: Option<term::Term>,
) -> Result<(), String> {
    if existing_term.is_none() && !term::is_tty() {
        return Err(
            "rune's screen needs a terminal. Use `rune -p \"…\"` in a pipe, or `rune -host`."
                .into(),
        );
    }

    let initial_limits = settings_home()
        .and_then(|home| runeengine::limits::Limits::load(&home))
        .unwrap_or_default();
    if let Some(tm) = theme::ThemeMode::parse(&initial_limits.theme()) {
        theme::set_theme(tm);
    }
    term::guard_panics();
    let mut terminal = match existing_term {
        Some(t) => {
            term::set_mouse(initial_limits.mouse());
            Some(t)
        }
        None => Some(term::enter_or_report(initial_limits.mouse())?),
    };

    let (startup_label, show_after, min_dwell) = startup_loading_spec(
        resume,
        branch.as_deref(),
        handed.is_some() || refused.is_some(),
    );
    let handed_token = handed.as_ref().and_then(|w| w.draft.clone());
    #[cfg(not(test))]
    let is_handover = handed.is_some();
    let project_for_load = project.clone();
    let branch_for_load = branch.clone();

    let loaded = draw::run_with_loading_transition(
        terminal.as_ref(),
        &startup_label,
        show_after,
        min_dwell,
        || -> Result<StartupLoad, String> {
            let (session, resume_res) = match resume {
                Some(id) => {
                    #[cfg(not(test))]
                    {
                        let found = if is_handover {
                            crate::driver::find_host(id, crate::driver::RESUME_DEADLINE)
                        } else {
                            crate::session_ipc::SessionClient::connect(id).ok()
                        };
                        if let Some((client, rx)) = found {
                            d.client = Some(client);
                            let local = std::mem::replace(&mut d.events, rx);
                            d.local_events = Some(local);
                        } else {
                            d.attach_detached(id, &project_for_load)?;
                        }
                    }
                    let (id, res) = match d.resume_branch(
                        id,
                        Some(project_for_load.clone()),
                        branch_for_load.clone(),
                    ) {
                        Ok(pair) => pair,
                        #[cfg(not(test))]
                        Err(e)
                            if d.client.is_some()
                                && !e.starts_with("not found:")
                                && !e.starts_with("invalid:") =>
                        {
                            if let Some(old) = d.client.take() {
                                old.disconnect();
                            }
                            return Err(format!(
                                "Session #{id} host did not complete resume: {e}. The existing host and session data were left untouched."
                            ));
                        }
                        Err(e) => return Err(e),
                    };
                    (Some(id), Some(res))
                }
                None => {
                    let data = d.call(|id| Command::DraftOpen {
                        id,
                        project: project_for_load.clone(),
                        token: handed_token,
                    })?;
                    (None, Some(data))
                }
            };
            #[cfg(not(test))]
            if let Some(session) = session.filter(|_| d.client.is_none()) {
                d.attach_detached(session, &project_for_load)?;
            }
            let report = session
                .and_then(|session| d.engine.sandbox_of(session).ok())
                .map(|s| s.report().clone())
                .unwrap_or_else(|| runeengine::proto::SandboxReport {
                    kind: "none".into(),
                    abi: 0,
                    enforced: false,
                    reason: None,
                    escapes: Vec::new(),
                });
            let providers = d
                .call(|id| Command::ProviderList { id })
                .unwrap_or(Value::Null);
            let (session_settings, session_composer, session_view, session_hist) =
                if let Some(sid) = session {
                    let st = Some(
                        d.call(|id| Command::SettingsGet { id, session: sid })
                            .unwrap_or(Value::Null),
                    );
                    let comp = d
                        .call(|id| Command::ComposerGet { id, session: sid })
                        .ok()
                        .and_then(|saved| {
                            saved
                                .get("composer")
                                .and_then(|state| serde_json::from_value(state.clone()).ok())
                        });
                    let vw = Some(d.view(sid));
                    let hist = d
                        .call(|id| Command::SessionHistory { id, session: sid })
                        .ok();
                    (st, comp, vw, hist)
                } else {
                    (None, None, None, None)
                };
            Ok((
                session,
                resume_res,
                report,
                providers,
                session_settings,
                session_composer,
                session_view,
                session_hist,
            ))
        },
    );

    let (
        session,
        resume_res,
        report,
        providers,
        session_settings,
        session_composer,
        session_view,
        session_hist,
    ) = match loaded {
        Ok(tuple) => tuple,
        Err(e) => {
            drop(terminal);
            return Err(e);
        }
    };

    let mut app = App::new(session, project, &report);
    if handed.is_some() {
        app.note_transition(format!(
            "Rune CLI updated to v{} (live).",
            runeengine::DISPLAY_VERSION
        ));
    }
    if let Some(why) = refused {
        app.note_transition(format!(
            "Rune was updated, but what the previous window handed over could not be read ({why}); it starts fresh."
        ));
    }
    theme::set_theme(app.theme);
    app.providers = providers;
    // The mentionable skill names from the engine's own catalogue: from the
    // session view (a resumed session) or the draft-open response (a fresh
    // draft), so the composer paints mentions accurately before any turn runs.
    if let Some(Ok(view)) = session_view.as_ref() {
        if let Some(skills) = view["skills"].as_array() {
            app.skill_names = skills
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect();
        }
    } else if let Some(skills) = resume_res.as_ref().and_then(|v| v["skills"].as_array()) {
        app.skill_names = skills
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
    }
    if session.is_some() {
        if let Some(st) = session_settings {
            app.take_settings(st);
        }
        if let Some(composer) = session_composer {
            app.restore_composer(composer, true);
        }
    } else if let Some(saved) = resume_res.as_ref() {
        let draft = match serde_json::from_value(saved["draft"].clone()) {
            Ok(d) => d,
            Err(error) => {
                drop(terminal);
                return Err(error.to_string());
            }
        };
        app.take_draft(draft, saved.get("settings").cloned());
    }
    if let Some(window) = handed {
        app.restore_handover(window);
    }
    app.sync_active_models();
    app.mode = resume_res
        .as_ref()
        .and_then(|v| v["mode"].as_str().map(String::from))
        .unwrap_or_else(|| app.mode.clone());
    if let Some(res) = &resume_res {
        if let Some(v) = res.get("version").and_then(|v| v.as_str()) {
            app.host_version = v.to_string();
        }
        if let Some(b) = res.get("branch").and_then(|v| v.as_str()) {
            app.active_branch = b.to_string();
        }
    }
    if let Some(vw) = session_view {
        match vw {
            Ok(view) => app.apply_view(&view),
            Err(e) => app.note(format!("Could not read the session: {e}")),
        }
    }
    if session.is_some() && app.prompt_history.is_empty() {
        if let Some(hist) = session_hist {
            if let Some(msgs) = hist["messages"].as_array() {
                for m in msgs {
                    if m["role"].as_str() == Some("user") {
                        let text = m["content"].as_str().unwrap_or("").trim();
                        if !text.is_empty()
                            && !text.starts_with('/')
                            && !app.prompt_history.contains(&text.to_string())
                        {
                            app.prompt_history.push(text.to_string());
                        }
                    }
                }
            }
        }
    }

    let (tx, rx) = channel::<Msg>();
    for ev in std::mem::take(&mut d.pending_events) {
        let _ = tx.send(Msg::Event(ev));
    }
    spawn_sources(&tx, std::mem::replace(&mut d.events, channel().1), session);

    let mut screen = draw::Screen::default();
    let (mut rows, mut cols) = match terminal.as_ref() {
        Some(t) => t.size(),
        None => (24, 80),
    };
    screen.paint(&mut app, rows, cols, true);
    screen.ask();
    // A frame the terminal was not ready for (see `Screen::paint`): sent as soon
    // as it is, composed from the state as it is then.
    let mut owed = false;
    let mut sized_terminal: Option<(i64, u16, u16)> = None;

    while !app.quit {
        let previous_session = app.session;
        let msg = match rx.recv() {
            Ok(m) => m,
            Err(_) => break,
        };
        let is_wheel_burst = matches!(
            &msg,
            Msg::Key(Key::Mouse(input::Mouse {
                kind: input::Click::WheelUp | input::Click::WheelDown,
                ..
            }))
        );
        let is_nav_burst = matches!(
            &msg,
            Msg::Key(Key::Up | Key::Down | Key::PageUp | Key::PageDown | Key::Home | Key::End)
        );
        let mut tick_handover_due = false;
        let mut repaint = match msg {
            Msg::Key(Key::Terminal(report)) => {
                screen.heard(report);
                app.terminal_keeps_up = screen.keeps_up();
                owed
            }
            Msg::Key(key) => {
                app.typed();
                app.on_key(key, &mut d);
                true
            }
            Msg::Event(event) => {
                if d.observe(&event) {
                    app.on_event(event);
                }
                true
            }
            Msg::Tick => {
                let mut changed = app.tick();
                changed |= settings::flush_deferred(&mut app, &mut d, false);
                if app.frame.is_multiple_of(60) {
                    tick_handover_due = true;
                }
                changed
            }
            Msg::RemoteCommand(cmd) => {
                d.engine.handle(cmd);
                false
            }
            Msg::SessionDetached(_) => false,
            Msg::HostUpgrade(id) => {
                start_reconnect(&mut app, &mut d, &tx, id, true);
                true
            }
            Msg::HostGone(id, stream) => {
                if stream == EVENT_STREAM.load(std::sync::atomic::Ordering::Relaxed) && !app.quit {
                    start_reconnect(&mut app, &mut d, &tx, id, false);
                }
                true
            }
            Msg::Reconnected(id, client, events) => {
                finish_reconnect(&mut app, &mut d, &tx, id, client, events);
                true
            }
            Msg::ReconnectFailed(id, error) => {
                if Some(id) == app.session && d.reconnecting {
                    app.note(format!(
                        "The updated session host could not be reached ({error}); session data was preserved."
                    ));
                    d.reconnecting = false;
                    app.quit = true;
                }
                true
            }
            Msg::LatestRelease(avail) => {
                if app.available_update != avail {
                    app.available_update = avail;
                    true
                } else {
                    false
                }
            }
        };
        // Continuous model deltas, remote IPC commands, and fast wheel events
        // can keep `try_recv()` nonempty indefinitely. Draining until empty
        // then postpones paint indefinitely, so some rows lag or vanish for a
        // few frames despite fast rendering. Bound each burst: preserve every
        // event in the queue, give the terminal a frame, then resume reading.
        // For mouse wheel bursts under high CPU / slow non-GPU terminals, drain
        // a larger batch of queued wheel notches so we paint the newest scroll
        // position instead of lagging behind stale intermediate frames.
        let mut drained = 0usize;
        let max_drain = if is_wheel_burst {
            128
        } else if is_nav_burst {
            64
        } else {
            16
        };
        while drained < max_drain {
            if app.session != previous_session || app.pending_session_switch.is_some() {
                // `/new` must switch sockets before accepting the next key:
                // forwarding a new-session prompt to the old socket can lose
                // its first streamed deltas before this window reconnects.
                break;
            }
            let Ok(next) = rx.try_recv() else { break };
            drained += 1;
            match next {
                Msg::Key(Key::Terminal(report)) => {
                    screen.heard(report);
                    app.terminal_keeps_up = screen.keeps_up();
                    repaint |= owed;
                }
                Msg::Key(key) => {
                    app.typed();
                    app.on_key(key, &mut d);
                    repaint = true;
                }
                Msg::Event(event) => {
                    if d.observe(&event) {
                        app.on_event(event);
                    }
                    repaint = true;
                }
                Msg::Tick => {
                    repaint |= app.tick();
                    repaint |= settings::flush_deferred(&mut app, &mut d, false);
                    if app.frame.is_multiple_of(60) {
                        tick_handover_due = true;
                    }
                }
                Msg::RemoteCommand(cmd) => {
                    d.engine.handle(cmd);
                }
                Msg::SessionDetached(_) => {}
                Msg::HostUpgrade(id) => {
                    start_reconnect(&mut app, &mut d, &tx, id, true);
                    repaint = true;
                }
                Msg::HostGone(id, stream) => {
                    if stream == EVENT_STREAM.load(std::sync::atomic::Ordering::Relaxed)
                        && !app.quit
                    {
                        start_reconnect(&mut app, &mut d, &tx, id, false);
                    }
                    repaint = true;
                }
                Msg::Reconnected(id, client, events) => {
                    finish_reconnect(&mut app, &mut d, &tx, id, client, events);
                    repaint = true;
                }
                Msg::ReconnectFailed(id, error) => {
                    if Some(id) == app.session && d.reconnecting {
                        app.note(format!(
                            "The updated session host could not be reached ({error}); session data was preserved."
                        ));
                        d.reconnecting = false;
                        app.quit = true;
                    }
                    repaint = true;
                }
                Msg::LatestRelease(avail) => {
                    if app.available_update != avail {
                        app.available_update = avail;
                        repaint = true;
                    }
                }
            }
        }
        if app.transition.is_none()
            && (std::mem::take(&mut app.handover_due)
                || (tick_handover_due
                    && !app.quit
                    && !app.quit_armed
                    && !app.working()
                    && app.queued_prompt.is_none()
                    && !d.reconnecting))
            && perform_cli_handover(&mut app, &mut d, &mut terminal)
        {
            return Ok(());
        }
        let switched = if let Some((target, branch)) = app.pending_session_switch.take() {
            app.session_picker = None;
            // A panel's own loading overlay has no place across a session
            // switch; a transition frame set by the picker or the draft
            // follow is handed to the switch itself (Poin 4).
            if app.transition.as_ref().is_some_and(|t| t.is_panel) {
                app.transition = None;
            }
            if app.switch_session_branch_animated(target, branch, &mut d, terminal.as_ref()) {
                for event in std::mem::take(&mut d.pending_events) {
                    app.on_event(event);
                }
                spawn_event_source(
                    &tx,
                    std::mem::replace(&mut d.events, channel().1),
                    Some(target),
                );
                app.resync = true;
                repaint = true;
                true
            } else {
                app.resync = true;
                repaint = true;
                false
            }
        } else {
            false
        };
        if std::mem::take(&mut app.pending_rewind_reload) {
            if let Some(sid) = app.session {
                app.awaiting_view = true;
                app.request(&mut d, Awaiting::View, |id| Command::SessionView {
                    id,
                    session: sid,
                });
            }
        }
        if app.session != previous_session && !switched {
            // `/new` changed this window's *session identity*, not merely its
            // content. Switch command routing and the event source together.
            // The old host keeps streaming to other windows still attached to
            // the old session; this window drops its client and reads only the
            // new session's socket from here on. Do not spawn a second keyboard
            // or ticker thread — only the event receiver changes.
            if let Some(next) = app.session {
                let connection = crate::session_ipc::SessionClient::connect(next);
                #[cfg(not(test))]
                let connection = connection.or_else(|_| {
                    d.attach_detached(next, &app.project).map(|_| {
                        (
                            d.client.take().expect("detached host attaches its client"),
                            std::mem::replace(&mut d.events, channel().1),
                        )
                    })
                });
                match connection {
                    Ok((client, events)) => {
                        if let Some(old) = d.client.replace(client) {
                            old.disconnect();
                        }
                        spawn_event_source(&tx, events, Some(next));
                        if let Some(token) = app.composition.promotion.take() {
                            d.handle(Command::PromptCommitted {
                                id: 0,
                                session: next,
                                token,
                            });
                        }
                    }
                    Err(error) => {
                        app.note(format!("Committed session #{next} connection failed: {error}; its first message was preserved."));
                    }
                }
            } else if let Some(old) = d.client.take() {
                old.disconnect();
            }
        }
        if let Some((session, provider, model)) = app.pending_model_selection.take() {
            if session == app.session {
                settings::select_model(&mut app, provider, model, false, &mut d);
            }
        }
        if app.pending_provider_refresh && app.preferences.pending.is_none() {
            app.pending_provider_refresh = false;
            app.refresh(&mut d);
        }
        if std::mem::take(&mut app.shells_refresh_due) && app.panel == Panel::Shells {
            app.refresh_shells(&mut d);
        }
        if std::mem::take(&mut app.drafts_refresh_due)
            && app.panel == Panel::Drafts
            && app.session.is_none()
            && !app.project.is_empty()
            && !app
                .awaiting
                .values()
                .any(|pending| matches!(pending, Awaiting::DraftOpened))
        {
            let project = app.project.clone();
            let token = app.composition.draft.as_ref().map(|dr| dr.token.clone());
            app.request(&mut d, Awaiting::DraftOpened, |id| Command::DraftOpen {
                id,
                project,
                token,
            });
        }
        // The engine said the skill list changed; ask for the fresh catalogue
        // once this turn is over (the engine refuses capability work while one
        // runs) so mentions keep matching what actually resolves.
        if app.skill_catalog_refresh_due && !app.busy {
            if let Some(session) = app.session {
                if !app.awaiting.values().any(|pending| {
                    matches!(pending, Awaiting::Capabilities | Awaiting::SkillCatalog)
                }) {
                    app.skill_catalog_refresh_due = false;
                    app.request(&mut d, Awaiting::SkillCatalog, |id| {
                        Command::CapabilityManage {
                            id,
                            session,
                            request: runeengine::capabilities::manage::Request {
                                group: "skills".into(),
                                operation: "list".into(),
                                arguments: Vec::new(),
                            },
                        }
                    });
                }
            } else {
                app.skill_catalog_refresh_due = false;
            }
        }
        if terminal.is_some() && std::mem::take(&mut app.mouse_dirty) {
            term::set_mouse(app.mouse);
        }
        app.sync_composer(&mut d, false);
        // Idle-time shared-draft poll (throttled to ~300ms inside): follow a
        // promotion into its session or pull a peer's edit while this window
        // is only being looked at (Poin 6).
        app.poll_draft_signal(&mut d);
        if !app.composition.submits.is_empty() && app.composition.flight.is_none() {
            app.send_submits(&mut d);
        }
        for event in std::mem::take(&mut d.pending_events) {
            app.on_event(event);
        }
        if let Some(events) = d.local_events.take() {
            spawn_event_source(&tx, events, None);
        }
        let (resized, (r, c)) = match terminal.as_ref() {
            Some(t) => (t.resized(), t.size()),
            None => (false, (rows, cols)),
        };
        if (r, c) != (rows, cols) {
            rows = r;
            cols = c;
        }
        let (tool_rows, tool_cols) = draw::terminal_size(&app, rows, cols);
        let geometry = app.session.map(|session| (session, tool_rows, tool_cols));
        if geometry != sized_terminal {
            if let Some((session, rows, cols)) = geometry {
                d.handle(Command::ToolResize {
                    id: 0,
                    session,
                    rows,
                    cols,
                });
            }
            sized_terminal = geometry;
        }
        if app.quit && !app.sync_composer(&mut d, true) {
            app.quit = false;
            app.quit_armed = false;
            app.quit_armed_at = None;
            app.note("Exit paused: composition is not saved yet. The input was retained; retry after the save completes.");
            repaint = true;
        }
        if repaint || resized || owed {
            owed = !screen.paint(&mut app, rows, cols, resized);
        }
    }

    // The status answers still on their way — one for each frame the terminal
    // has not finished reading — are read here rather than typed into the
    // shell the terminal goes back to.
    while let Some(left) = screen.awaiting_answer() {
        match rx.recv_timeout(left) {
            Ok(Msg::Key(Key::Terminal(report))) => screen.heard(report),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    settings::flush_deferred(&mut app, &mut d, true);
    app.sync_composer(&mut d, true);
    drop(terminal.take());
    app.farewell();
    d.shutdown();
    Ok(())
}

/// Whether this window should hand itself over to the build installed at
/// `exe`: another file is installed there, or its host runs a later release
/// (one installed in place, under the same file). A host on an *earlier*
/// release is not this window's cue — that host takes the installed build over
/// itself when idle; a window that treated it as one exec'd itself over and
/// over meanwhile (measured: 6 times in 25 s, each one a redraw and a
/// reconnect), as every window does that moves before its host.
fn is_cli_outdated(exe: &std::path::Path, host_version: &str) -> bool {
    crate::build::replaced(exe) || crate::build::later(host_version, runeengine::VERSION)
}

/// Whether the window should leave this handover to its attached host: the
/// host sees the replaced binary on its next idle look, announces
/// `HostUpgrading`, and the window shows `Updating Rune` before reconnecting
/// and following it. A host on a later release has already moved, so the
/// window follows directly then.
fn host_will_upgrade(attached: bool, host_upgraded: bool, host_version: &str) -> bool {
    attached && !host_upgraded && !crate::build::later(host_version, runeengine::VERSION)
}

pub(crate) fn perform_cli_handover(
    app: &mut App,
    d: &mut Driver,
    terminal: &mut Option<term::Term>,
) -> bool {
    #[cfg(test)]
    {
        let _ = (app, d, terminal);
        false
    }
    #[cfg(not(test))]
    {
        if app.handover_waits() {
            return false;
        }

        let Ok(exe) = crate::build::installed() else {
            return false;
        };

        if !is_cli_outdated(&exe, &app.host_version) {
            return false;
        }
        // Where a process cannot become another program (Windows), a newer
        // build takes over when Rune is opened again (owner, 2026-10-17): the
        // window says so once, and keeps working on this one.
        if !runeengine::platform::REPLACES_IN_PLACE {
            app.tell_newer_build();
            return false;
        }
        if host_will_upgrade(d.client.is_some(), app.host_upgraded, &app.host_version) {
            return false;
        }

        let now_sec = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let Some(chain) = app.next_handover(now_sec) else {
            return false;
        };

        let readiness = crate::build::readiness(&exe, Some(&d.db_path));
        if !readiness.ok {
            static LAST_REFUSED: std::sync::Mutex<Option<runeengine::platform::FileIdentity>> =
                std::sync::Mutex::new(None);
            let identity = runeengine::platform::FileIdentity::of_path(&exe).ok();
            let mut last = LAST_REFUSED.lock().unwrap_or_else(|e| e.into_inner());
            if identity.is_none() || *last != identity {
                *last = identity;
                let reason = readiness
                    .reason
                    .as_deref()
                    .unwrap_or("readiness probe failed");
                app.log(runeengine::proto::LogEntry {
                    at: runeengine::store::now_ms(),
                    level: runeengine::proto::LogLevel::Warn,
                    source: "update".into(),
                    code: "handover_not_ready".into(),
                    message: format!(
                        "Installed build at {} is not ready for live handover: {reason}",
                        exe.display()
                    ),
                    turn: None,
                    detail: None,
                });
            }
            return false;
        }

        // From here to the `exec` the reader reads nothing: a key typed now
        // waits in the terminal for the next build. One it read before
        // stopping and this window has not applied yet would be lost with
        // this process, so the handover waits for the next look instead.
        let Some(parked) = input::park(std::time::Duration::from_millis(250)) else {
            return false;
        };
        if input::sent() != app.keys_applied {
            return false;
        }

        settings::flush_deferred(app, d, true);
        let _ = app.sync_composer(d, true);
        // The host is told this window comes back, so going away for the exec
        // does not stop the session's work (`session.returning`).
        if let Some(session) = app.session {
            let _ = d.call(|id| Command::SessionReturning { id, session });
        }
        if let Some(old) = d.client.take() {
            old.disconnect();
        }
        if let Some(term) = terminal.take() {
            term.hand_over();
        }

        let mut cmd = runeengine::platform::program_command(&exe);
        cmd.arg("-project").arg(&app.project);
        if let Some(session) = app.session {
            cmd.arg("-resume").arg(session.to_string());
        }
        cmd.arg("-db").arg(&d.db_path);
        if d.read_only {
            cmd.arg("-read-only");
        }
        if let Some(ref script) = d.script {
            cmd.arg("-script").arg(script);
        }
        let mut window = app.handover_window(d.next, chain);
        window.children = d.children();
        let err = crate::handover::exec(
            crate::handover::Handover {
                window: Some(window),
                ..Default::default()
            },
            &mut cmd,
        );
        drop(parked);
        *terminal = term::enter_or_report(app.mouse).ok();
        app.note(format!("CLI handover could not exec new binary: {err}"));
        false
    }
}

impl App {
    /// A key was read from the terminal and is being applied.
    pub(crate) fn typed(&mut self) {
        self.keys_applied += 1;
        self.last_key = Some(std::time::Instant::now());
    }

    /// Whether this window must stay on its build for now: something it is in
    /// the middle of would not survive the `exec`.
    ///
    /// What is typed is not one of them (owner, 2026-10-09): the input, its
    /// cursor and its attachments travel with the handover, and a window that
    /// waited for an empty composer stayed on the old build for as long as a
    /// draft sat in it — hours, on a build whose bugs the release had fixed.
    /// A window that is being typed into waits until the hands stop
    /// ([`HANDOVER_IDLE`]) — unless its host no longer speaks its protocol,
    /// when it cannot send what is typed anyway; the keys themselves are kept
    /// either way ([`input::park`]).
    pub(crate) fn handover_waits(&self) -> bool {
        self.quit
            || self.quit_armed
            || self.transition.is_some()
            || self.working()
            || self.queued_prompt.is_some()
            || self.pending.is_some()
            || self.questions.is_some()
            || self.preferences.editor.is_some()
            || !self.protocol_skew
                && self
                    .last_key
                    .is_some_and(|at| at.elapsed() < HANDOVER_IDLE)
            || self.composition.flight.is_some()
            || !self.composition.submits.is_empty()
            || self.composition.dirty_since.is_some()
            || self.composition.promote_pending
            // A draft's first message is stored (`DraftPromote`) but not yet
            // handed to its session's host (`PromptCommitted`), which is what
            // starts the turn that answers it. The token is this window's
            // alone and does not travel with the handover, so no `exec` may
            // fall between the two. (The failure measured 2026-10-09 — a draft
            // sent while a release was installed, stored and never answered —
            // was the host launch from a replaced file, `Driver::launcher`;
            // this keeps the other way to lose the token closed.)
            || self.composition.promotion.is_some()
    }

    /// What this window hands the build it activates.
    pub(crate) fn handover_window(
        &self,
        request_next: u64,
        chain: crate::handover::Chain,
    ) -> crate::handover::Window {
        use crate::handover::Panel as Handed;
        crate::handover::Window {
            draft: self
                .session
                .is_none()
                .then(|| self.composition.draft.as_ref().map(|d| d.token.clone()))
                .flatten(),
            request_next,
            input: self.input.clone(),
            cursor: self.cursor,
            attached: self.attached.iter().map(|a| a.path.clone()).collect(),
            scroll: self.scroll,
            panel: match self.panel {
                Panel::Settings => Some(Handed::Settings {
                    page: serde_json::to_value(&self.preferences.location.page).unwrap_or_default(),
                    row: self.preferences.location.row,
                }),
                Panel::Tasks => Some(Handed::Tasks),
                Panel::Help => Some(Handed::Help),
                _ => None,
            },
            chain,
            // Filled by the handover itself: only the driver knows them.
            children: Vec::new(),
            background: theme::resolved_background(),
        }
    }

    /// Take over what the previous window handed this one.
    pub(crate) fn restore_handover(&mut self, window: crate::handover::Window) {
        use crate::handover::Panel as Handed;
        self.input = window.input;
        self.cursor = window.cursor.min(self.input.len());
        while !self.input.is_char_boundary(self.cursor) {
            self.cursor -= 1;
        }
        for path in &window.attached {
            if let Ok(attachment) = runeengine::media::Attachment::at(std::path::Path::new(path)) {
                if !self.attached.iter().any(|a| a.path == attachment.path) {
                    self.attached.push(attachment);
                }
            }
        }
        self.scroll = window.scroll;
        match window.panel {
            Some(Handed::Settings { page, row }) => {
                self.panel = Panel::Settings;
                // The previous release handed over a connection's Service
                // page; its one-time destination is now the Tools provider page.
                let page = page
                    .get("Service")
                    .and_then(|s| s.get("service"))
                    .and_then(|s| {
                        serde_json::from_value::<runeengine::settings::services::Service>(s.clone())
                            .ok()
                    })
                    .map(|service| settings::Page::WebProviders { service })
                    .or_else(|| serde_json::from_value::<settings::Page>(page).ok());
                if let Some(page) = page {
                    self.preferences.navigate(page);
                }
                self.preferences.location.row = row;
            }
            Some(Handed::Tasks) => self.panel = Panel::Tasks,
            Some(Handed::Help) => self.panel = Panel::Help,
            None => {}
        }
        self.handover_chain = window.chain;
    }

    /// The chain the next handover carries, or `None` when this window was
    /// already handed over three times within ten seconds — a build that keeps
    /// handing over to itself is stopped rather than left to loop.
    pub(crate) fn next_handover(&self, now: u64) -> Option<crate::handover::Chain> {
        let chain = self.handover_chain;
        let count = if now.saturating_sub(chain.at) > 10 {
            0
        } else {
            chain.count
        };
        (count < 3).then_some(crate::handover::Chain {
            count: count + 1,
            at: now,
        })
    }
}

const HANDOVER_LOADING_LABEL: &str = "Finishing update";

/// The host announced its upgrade. Stop talking to it, keep every unacked
/// command for its successor, and find that successor on a worker thread — the
/// screen keeps painting and taking keys meanwhile, and nothing typed is routed
/// anywhere but the next host.
fn startup_loading_spec(
    resume: Option<i64>,
    branch: Option<&str>,
    is_handover: bool,
) -> (String, Duration, Duration) {
    if is_handover {
        // Post-upgrade exec handover reattaches to the session the user is
        // already in. Avoid flashing "Loading session #id..." by keeping an
        // update-consistent label; the spinner is the progress mark and the
        // label carries no trailing ellipsis. Startup already painted this
        // frame before opening the engine, so it continues at once.
        return (
            HANDOVER_LOADING_LABEL.to_string(),
            Duration::ZERO,
            Duration::ZERO,
        );
    }
    let label = match (resume, branch) {
        (Some(id), Some(b)) if b != "main" => format!("Loading session #{id} (branch {b})…"),
        (Some(id), _) => format!("Loading session #{id}…"),
        (None, _) => "Starting Rune…".to_string(),
    };
    let min_dwell = if resume.is_some() {
        Duration::from_millis(80)
    } else {
        Duration::ZERO
    };
    (label, Duration::ZERO, min_dwell)
}

/// The old window's label while it hands over to the installed build. The new
/// build comes from its own `-version --json`; different versions name the
/// release pair, while the same version names both short commits so a locally
/// replaced `0.13.1` is still distinguishable. Without a readable build the
/// generic label is kept. The spinner is the progress mark, so no label ends
/// in an ellipsis.
fn updating_rune_label(
    old: &str,
    old_commit: &str,
    new: Option<&crate::build::BuildInfo>,
) -> String {
    let Some(new) = new else {
        return "Updating Rune".to_string();
    };
    if new.version != old {
        return format!("Updating Rune {old} > {}", new.version);
    }
    let old_commit = crate::build::short_commit(old_commit);
    match new.commit.as_deref() {
        Some(new_commit) if !old_commit.is_empty() && !new_commit.is_empty() => format!(
            "Updating Rune {old} ({old_commit}) > {} ({new_commit})",
            new.version
        ),
        _ => "Updating Rune".to_string(),
    }
}

#[cfg(not(test))]
fn installed_rune_build(_d: &Driver) -> Option<crate::build::BuildInfo> {
    let exe = crate::build::installed().ok()?;
    crate::build::version_of(&exe)
}

#[cfg(test)]
fn installed_rune_build(_d: &Driver) -> Option<crate::build::BuildInfo> {
    None
}

fn start_reconnect(app: &mut App, d: &mut Driver, tx: &Sender<Msg>, session: i64, upgrading: bool) {
    if Some(session) != app.session || d.reconnecting {
        return;
    }
    d.begin_reconnect();
    if upgrading {
        app.host_upgraded = true;
    }
    let label = if upgrading {
        updating_rune_label(
            runeengine::DISPLAY_VERSION,
            env!("RUNE_GIT_COMMIT"),
            installed_rune_build(d).as_ref(),
        )
    } else {
        "Reconnecting session".to_string()
    };
    app.begin_transition(label, Duration::from_millis(260));
    app.note("Activating the installed Rune release; reconnecting");
    #[cfg(not(test))]
    let launcher = d.launcher(session, &app.project).ok();
    #[cfg(not(test))]
    let store = d.db_path.parent().map(std::path::Path::to_path_buf);
    #[cfg(test)]
    let store: Option<std::path::PathBuf> = None;
    let tx = tx.clone();
    std::thread::Builder::new()
        .name(format!("rune-reconnect-{session}"))
        .spawn(move || {
            if let Some((client, events)) = crate::driver::find_host_through_upgrade(
                session,
                store.as_deref(),
                crate::driver::RESUME_DEADLINE,
            ) {
                let _ = tx.send(Msg::Reconnected(session, client, events));
                return;
            }
            // Nobody brought the host back: start one, as `/new` would.
            #[cfg(not(test))]
            let outcome = launcher
                .ok_or_else(|| "no way to start a session host".to_string())
                .and_then(|launcher| launcher.start());
            #[cfg(test)]
            let outcome: Result<
                (crate::session_ipc::SessionClient, Receiver<Event>),
                String,
            > = Err("no session host".into());
            let _ = tx.send(match outcome {
                Ok((client, events)) => Msg::Reconnected(session, client, events),
                Err(error) => Msg::ReconnectFailed(session, error),
            });
        })
        .ok();
}

/// A new host answers. The resume goes first, then everything that waited.
fn finish_reconnect(
    app: &mut App,
    d: &mut Driver,
    tx: &Sender<Msg>,
    session: i64,
    client: crate::session_ipc::SessionClient,
    events: Receiver<Event>,
) {
    if Some(session) != app.session || !d.reconnecting {
        return;
    }
    spawn_event_source(tx, events, Some(session));
    let id = d.next;
    d.next += 1;
    app.awaiting.insert(id, Awaiting::Resumed);
    d.finish_reconnect(
        client,
        Command::SessionResume {
            id,
            session,
            project: Some(app.project.clone()),
            branch: None,
        },
    );
    // The window was away: what the stream said meanwhile it never heard. Its
    // screen is rebuilt from the engine's view, asked for after everything this
    // window resent, so the answer already holds their effects.
    app.awaiting_view = true;
    app.request(d, Awaiting::View, |id| Command::SessionView { id, session });
}

/// How a replayed tool call ended, read from the label kept beside it in the
/// audit trail — never from the text the model read, which says it in words.
fn state_of(status: &str) -> Option<ToolState> {
    match status {
        "cancelled" => Some(ToolState::Stopped),
        "denied"
        | "failed"
        | "not_executed"
        | "service_unavailable"
        | "timed_out"
        | "repeated_failure" => Some(ToolState::Failed),
        "backgrounded" => Some(ToolState::Backgrounded),
        _ => None,
    }
}

/// The number of the event stream this window listens to now. Written by the
/// UI thread when it starts one, read by the UI thread when a stream ends.
static EVENT_STREAM: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn spawn_event_source(tx: &Sender<Msg>, events: Receiver<Event>, session: Option<i64>) {
    // Only a session's stream is one this window can lose its host on; the
    // private engine's stream ends only with the window.
    let stream = if session.is_some() {
        EVENT_STREAM.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
    } else {
        0
    };
    let engine = tx.clone();
    std::thread::spawn(move || {
        for event in events {
            if let Event::HostUpgrading { session: from } = event {
                if session == Some(from) {
                    let _ = engine.send(Msg::HostUpgrade(from));
                    return;
                }
                continue;
            }
            if engine.send(Msg::Event(event)).is_err() {
                return;
            }
        }
        // The host's side closed without saying it was upgrading. A window
        // that kept a dead connection would talk to nobody while its session
        // ran on without it — find the session's host again.
        if let Some(session) = session {
            let _ = engine.send(Msg::HostGone(session, stream));
        }
    });
}

fn spawn_sources(tx: &Sender<Msg>, events: Receiver<Event>, session: Option<i64>) {
    let (ktx, krx) = channel::<Key>();
    input::spawn(ktx);
    let keys = tx.clone();
    std::thread::spawn(move || {
        for key in krx {
            if keys.send(Msg::Key(key)).is_err() {
                return;
            }
        }
    });

    spawn_event_source(tx, events, session);

    let ticker = tx.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(runtime_configuration().duration("ui.frame_interval"));
        if ticker.send(Msg::Tick).is_err() {
            return;
        }
    });

    #[cfg(not(test))]
    spawn_version_heartbeat(tx.clone());
}

#[cfg(not(test))]
fn spawn_version_heartbeat(tx: Sender<Msg>) {
    if std::env::var_os("RUNE_NO_UPDATE_CHECK").is_some() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("rune-version-check".into())
        .spawn(move || {
            use runeengine::net::version_check::{
                available_update_label, check_latest, CheckOutcome,
            };
            // Deterministic per-process jitter (1..=3s initial delay, ±30s heartbeat)
            // prevents synchronized client spikes while keeping startup instant.
            let seed = u64::from(std::process::id())
                ^ (runeengine::store::now_ms().unsigned_abs() & 0xffff);
            let initial_ms = 1200 + (seed % 1800);
            std::thread::sleep(Duration::from_millis(initial_ms));

            let mut etag: Option<String> = None;
            let mut last_avail: Option<String> = None;
            let mut backoff_failures = 0u32;

            loop {
                if !runtime_configuration().flag("updates.check") {
                    if last_avail.is_some() {
                        last_avail = None;
                        if tx.send(Msg::LatestRelease(None)).is_err() {
                            return;
                        }
                    }
                    std::thread::sleep(Duration::from_secs(300));
                    continue;
                }

                match check_latest(etag.as_deref()) {
                    CheckOutcome::Updated(rel) => {
                        backoff_failures = 0;
                        etag = rel.etag.clone();
                        let avail =
                            available_update_label(&rel, runeengine::VERSION, runeengine::CHANNEL);
                        last_avail = avail.clone();
                        if tx.send(Msg::LatestRelease(avail)).is_err() {
                            return;
                        }
                    }
                    CheckOutcome::NotModified => {
                        backoff_failures = 0;
                        // Keep previously reported availability intact; check if channel closed.
                        if tx.send(Msg::LatestRelease(last_avail.clone())).is_err() {
                            return;
                        }
                    }
                    CheckOutcome::Unavailable => {
                        backoff_failures = backoff_failures.saturating_add(1).min(3);
                        // Silently fall back to showing local version only on persistent failure.
                        if backoff_failures >= 2 && last_avail.is_some() {
                            last_avail = None;
                            if tx.send(Msg::LatestRelease(None)).is_err() {
                                return;
                            }
                        }
                    }
                }

                // 5-minute heartbeat (+ ±30s jitter), backing off to 15m/30m on network errors.
                let base_secs: u64 = match backoff_failures {
                    0 => 300,
                    1 => 600,
                    _ => 900,
                };
                let jitter = (seed.wrapping_add(u64::from(backoff_failures) * 17)) % 61;
                let sleep_secs = base_secs.saturating_sub(30).saturating_add(jitter);
                for _ in 0..(sleep_secs / 5).max(1) {
                    std::thread::sleep(Duration::from_secs(5));
                    // Exit promptly if UI closed by checking channel liveness on tick?
                    // Only sleep in 5s slices so thread drops cleanly on process exit.
                }
            }
        });
}

impl App {
    fn new(
        session: Option<i64>,
        project: String,
        report: &runeengine::proto::SandboxReport,
    ) -> App {
        // Read from `~/.rune/rune.toml`, which the sandbox does not grant —
        // so nothing the agent runs can raise its own ceiling or turn the user's
        // pointer back on.
        let limits = settings_home()
            .and_then(|home| runeengine::limits::Limits::load(&home))
            .unwrap_or_default();
        let theme_mode =
            theme::ThemeMode::parse(&limits.theme()).unwrap_or_else(theme::current_theme);
        App {
            host_version: runeengine::VERSION.to_string(),
            host_upgraded: false,
            told_newer_build: false,
            queued_prompt: None,
            queued_notifications: Vec::new(),
            compacting: None,
            compacting_id: None,
            pending_model_selection: None,
            blocks: Vec::new(),
            input: String::new(),
            input_editor: editing::State::default(),
            attached: Vec::new(),
            attachment_catalogues: std::collections::HashSet::new(),
            cursor: 0,
            composer_width: 80,
            composer_first_row: 0,
            composer_hit_rows: Vec::new(),
            scroll: 0,
            drawn_rows: 0,
            drawn_viewport: 0,
            scroll_anchor: None,
            panel_view: PanelView::default(),
            glide: None,
            transcript_cache: None,
            transcript_dirty: true,
            sidebar: limits.sidebar(),
            plan_scroll: usize::MAX,
            plan_anchor: None,
            questions_card: None,
            sidebar_cols: None,
            sidebar_last_row: 0,
            jump_hint: None,
            plan_max: 0,
            verbose: false,
            panel: Panel::None,
            capability_view: Value::Null,
            skill_names: std::collections::HashSet::new(),
            skill_catalog_refresh_due: false,
            mcp_input: None,
            panel_row: 0,
            preferences: settings::State::default(),
            hits: Vec::new(),
            links: Vec::new(),
            link_target: None,
            cursor_terminal: None,
            selection: None,
            selection_rows: Vec::new(),
            selection_size: None,
            selection_cancelled: false,
            selection_far: false,
            palette_row: 0,
            palette_picked: false,
            palette_scroll: 0,
            palette_dismissed: None,
            palette_cache: std::sync::Mutex::new(None),
            ask_choice: 0,
            permission: permission::State::default(),
            session,
            composition: composer::State::default(),
            project,
            mode: "ask".into(),
            settings: Value::Null,
            providers: Value::Null,
            pending_provider_refresh: false,
            config_generation: runtime_configuration().generation(),
            mouse_dirty: false,
            busy: false,
            context: 0,
            label: String::new(),
            frame: 0,
            prompt_history: Vec::new(),
            history_index: None,
            history_draft: String::new(),
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            context_used: 0,
            tok_in: 0,
            tok_out: 0,
            cache_in: 0,
            cost: 0.0,
            unpriced_calls: 0,
            unpriced_models: Vec::new(),
            unpriced_model_counts: Vec::new(),
            priced_calls: 0,
            round: 0,
            // Read from `~/.rune/rune.toml`, which the sandbox does not grant
            // — so nothing the agent runs can raise its own ceiling.
            warn_spend: limits.warn_spend_usd(),
            mouse: limits.mouse(),
            theme: theme_mode,
            warned_spend: false,
            turn_started: None,
            turn_start_block: 0,
            active_turn: 0,
            turn_tok_in: 0,
            turn_tok_out: 0,
            turn_steps: 0,
            pending: None,
            questions: None,
            tasks: Vec::new(),
            logs: Vec::new(),
            context_view: Value::Null,
            background_tasks: Vec::new(),
            running_shells: 0,
            shells_detail: Vec::new(),
            shell_open: std::collections::HashSet::new(),
            shell_scrolls: std::collections::HashMap::new(),
            sub_agents: Vec::new(),
            sub_agent_open: None,
            viewing_sub_agent: None,
            viewing_sub_agent_meta: None,
            parent_needs_input: None,
            reopen_sub_agents_after_view: false,
            saved_orchestrator_composer: None,
            restore_composer_on_view: false,
            shells_refresh_due: false,
            drafts_refresh_due: false,
            awaiting_view: false,
            shown_pending: std::collections::HashSet::new(),
            stored_turn: 0,
            terminal_keeps_up: true,
            fast_scroll: false,
            last_wheel_at: None,
            sidebar_cache: None,
            transition: None,
            available_update: None,
            log_floor: runeengine::proto::LogLevel::Info,
            log_open: std::collections::HashSet::new(),
            session_picker: None,
            pending_session_switch: None,
            active_branch: "main".into(),
            rewind_turns: Vec::new(),
            rewind_armed: None,
            pending_rewind_reload: false,
            undo_diff: None,
            undo_armed: None,
            undo_refused: None,
            redo_files: Vec::new(),
            notified: Vec::new(),
            file_changes: Vec::new(),
            status: None,
            status_at: None,
            footer: footer::State::default(),
            retry_status: None,
            sandbox: if report.enforced {
                format!("landlock abi {}", report.abi)
            } else {
                report
                    .reason
                    .clone()
                    .unwrap_or_else(|| "not enforced".into())
            },
            sandbox_ok: report.enforced,
            escapes: report.escapes.iter().map(|e| e.detail.clone()).collect(),
            awaiting: std::collections::HashMap::new(),
            title: None,
            started_at: 0,
            run_started_at: 0,
            accumulated_seconds: 0,
            steps: 0,
            turns: 0,
            quit_armed: false,
            quit_armed_at: None,
            stop_armed: false,
            stop_armed_at: None,
            resync: false,
            handover_due: false,
            protocol_skew: false,
            keys_applied: 0,
            last_key: None,
            handover_chain: crate::handover::Chain::default(),
            quit: false,
        }
    }

    pub fn model(&self) -> &str {
        self.settings["settings"]["model"].as_str().unwrap_or("")
    }

    pub fn provider(&self) -> &str {
        self.settings["settings"]["provider"].as_str().unwrap_or("")
    }

    /// What one call cost, from the prices the engine published for this model.
    ///
    /// Three rates, not two: a cached prompt token is charged at a fraction of a
    /// fresh one — for MiMo, under one percent of it — so a long session that
    /// reuses its prompt is priced several times too high without the
    /// distinction. Nothing is charged for a model nobody has priced.
    /// Say once, when the session's spend passes the mark the user set.
    ///
    /// Deliberately not a stop. A turn cut off partway has already been paid for
    /// and leaves a half-applied edit behind, which is worse than the spending;
    /// what a runaway loop actually needs is for a person to notice it, and a
    /// line in the transcript is how they do.
    fn check_spend(&mut self) {
        if self.warned_spend || self.warn_spend <= 0.0 || self.cost < self.warn_spend {
            return;
        }
        self.warned_spend = true;
        self.blocks.push(Block::Notice {
            text: format!(
                "This session has now spent ${:.2}, past the ${:.2} you asked to be told about.                  Nothing has been stopped — `esc` twice stops the turn; `ctrl+c` twice leaves Rune.",
                self.cost, self.warn_spend
            ),
            bad: false,
        });
    }

    pub fn lookup_model_info(
        &self,
        provider: &str,
        model_id: &str,
    ) -> Option<runeengine::settings::providers::ModelInfo> {
        let direct = (self.providers["provider"].as_str() == Some(provider))
            .then(|| self.providers["configured"].as_array())
            .flatten();
        let registry = self.providers["providers"]
            .as_array()
            .and_then(|ps| ps.iter().find(|p| p["name"].as_str() == Some(provider)))
            .and_then(|p| p["models"].as_array());
        let active = (self.provider() == provider)
            .then(|| self.settings["models"].as_array())
            .flatten();
        [direct, registry, active]
            .into_iter()
            .flatten()
            .flat_map(|a| a.iter())
            .find(|m| m["id"].as_str() == Some(model_id))
            .and_then(|m| serde_json::from_value(m.clone()).ok())
    }

    /// Re-read the active provider's model list from the registry into the
    /// session's settings snapshot.
    ///
    /// The model picker draws the *active* provider from `settings["models"]` and
    /// every other provider from the registry. A model add, delete, edit, or a
    /// catalogue refresh mutates the registry, but only a refresh of the active
    /// provider used to copy the result back into the snapshot — so an add or a
    /// delete on the provider the user is actually working in stayed invisible
    /// until the engine re-read its settings on the next launch. One function,
    /// called after any registry mutation, so the two sources cannot drift.
    pub fn sync_active_models(&mut self) {
        let active = self.provider().to_string();
        let models = self.providers["providers"]
            .as_array()
            .and_then(|ps| {
                ps.iter()
                    .find(|p| p["name"].as_str() == Some(active.as_str()))
            })
            .and_then(|p| p["models"].as_array().cloned());
        if let Some(models) = models {
            self.settings["models"] = serde_json::Value::Array(models);
        }
    }

    pub fn update_cached_model(
        &mut self,
        provider: &str,
        model: &runeengine::settings::providers::ModelInfo,
    ) {
        let val = serde_json::to_value(model).unwrap_or(serde_json::Value::Null);
        if self.providers["provider"].as_str() == Some(provider) {
            if let Some(configured) = self.providers["configured"].as_array_mut() {
                if let Some(m) = configured
                    .iter_mut()
                    .find(|m| m["id"].as_str() == Some(&model.id))
                {
                    *m = val.clone();
                } else {
                    configured.push(val.clone());
                }
            }
        }
        if let Some(providers) = self.providers["providers"].as_array_mut() {
            if let Some(p) = providers
                .iter_mut()
                .find(|p| p["name"].as_str() == Some(provider))
            {
                if let Some(models) = p["models"].as_array_mut() {
                    if let Some(m) = models
                        .iter_mut()
                        .find(|m| m["id"].as_str() == Some(&model.id))
                    {
                        *m = val.clone();
                    } else {
                        models.push(val.clone());
                    }
                }
            }
        }
        if self.provider() == provider {
            if let Some(arr) = self.settings["models"].as_array_mut() {
                if let Some(m) = arr.iter_mut().find(|m| m["id"].as_str() == Some(&model.id)) {
                    *m = val;
                }
            }
        }
    }

    #[cfg(test)]
    pub fn switch_session(&mut self, target_session: i64, d: &mut Driver) {
        self.switch_session_branch(target_session, None, d);
    }

    #[cfg(test)]
    pub fn switch_session_branch(
        &mut self,
        target_session: i64,
        target_branch: Option<String>,
        d: &mut Driver,
    ) -> bool {
        self.switch_session_branch_animated(target_session, target_branch, d, None)
    }

    pub fn switch_session_branch_animated(
        &mut self,
        target_session: i64,
        target_branch: Option<String>,
        d: &mut Driver,
        term: Option<&term::Term>,
    ) -> bool {
        if Some(target_session) == self.session
            && target_branch
                .as_deref()
                .is_none_or(|b| b == self.active_branch.as_str())
        {
            self.note(format!("Already in session #{target_session}"));
            self.transition = None;
            return false;
        }
        let label = match &target_branch {
            Some(b) if b != "main" => format!("Loading session #{target_session} (branch {b})…"),
            Some(b) if Some(target_session) == self.session => {
                format!("Loading session #{target_session} (branch {b})…")
            }
            _ => format!("Loading session #{target_session}…"),
        };
        let project = self.project.clone();
        let target_branch_clone = target_branch.clone();
        // The composer flush and the deferred preference writes are IPC: they
        // run inside the worker so the loading frame is on screen before any
        // of it can block (Poin 4). Keep the old socket alive until target
        // validation/replay succeeds.
        const COMPOSITION_NOT_SAVED: &str = "\u{1}composition-not-saved";
        let outcome = draw::run_with_loading_transition(
            term,
            &label,
            Duration::ZERO,
            Duration::from_millis(280),
            || -> Result<SwitchLoad, String> {
                settings::flush_deferred(self, d, true);
                if !self.sync_composer(d, true) {
                    return Err(COMPOSITION_NOT_SAVED.to_string());
                }
                let previous = d.client.take();
                #[cfg(not(test))]
                {
                    if let Ok((client, events)) =
                        crate::session_ipc::SessionClient::connect(target_session)
                    {
                        d.client = Some(client);
                        d.events = events;
                    } else {
                        let target = Driver::start(crate::driver::Options {
                            db: Some(d.db_path.clone()),
                            script: d.script.clone(),
                            read_only: d.read_only,
                            one_shot: false,
                            request_next: None,
                        })
                        .and_then(|mut staged| {
                            staged.attach_detached(target_session, &project)?;
                            Ok(staged)
                        });
                        match target {
                            Ok(mut staged) => {
                                d.client = staged.client.take();
                                d.events = std::mem::replace(&mut staged.events, channel().1);
                            }
                            Err(e) => {
                                d.client = previous;
                                return Err(e);
                            }
                        }
                    }
                }
                let (id, res) =
                    match d.resume_branch(target_session, Some(project), target_branch_clone) {
                        Ok(pair) => pair,
                        Err(e) => {
                            d.client = previous;
                            d.pending_events.clear();
                            return Err(e);
                        }
                    };
                let view_res = d.view(id);
                let comp = d
                    .call(|request| Command::ComposerGet {
                        id: request,
                        session: id,
                    })
                    .ok()
                    .and_then(|saved| {
                        saved
                            .get("composer")
                            .and_then(|value| serde_json::from_value(value.clone()).ok())
                    });
                Ok((previous, id, res, view_res, comp))
            },
        );
        let (previous, id, res, view_res, saved_composer) = match outcome {
            Ok(ok) => ok,
            Err(e) if e == COMPOSITION_NOT_SAVED => {
                // The submitted message is still on its way; the switch simply
                // does not start, exactly as before (Poin 4 keeps the spinner
                // out of this path).
                self.transition = None;
                return false;
            }
            Err(e) => {
                self.transition = None;
                self.note(e);
                return false;
            }
        };
        let same_session = self.session == Some(target_session);
        self.active_branch = res["branch"]
            .as_str()
            .unwrap_or_else(|| target_branch.as_deref().unwrap_or("main"))
            .to_string();
        if same_session {
            // Clear session id momentarily so Awaiting::NewSession does not short-circuit
            // with "Already in this session" when switching branches on the same session.
            self.session = None;
        }
        // Reuse the existing reset path, then restore the target's metadata.
        self.awaiting.insert(u64::MAX, Awaiting::NewSession);
        self.on_ack(u64::MAX, true, None, Some(res.clone()));
        self.session_picker = None;
        self.attached.clear();
        match view_res {
            Ok(view) => {
                if let Some(t) = self.transition.as_mut().filter(|t| !t.is_panel) {
                    t.ready_view = Some(view);
                    t.done = true;
                } else {
                    self.apply_view(&view);
                }
            }
            Err(e) => {
                self.transition = None;
                self.note(format!("Could not read the session: {e}"));
            }
        }
        if let Some(composer) = saved_composer {
            self.restore_composer(composer, true);
        }
        self.composition.promote_pending = false;
        self.composition.promote_started = None;
        self.composition.flight = None;
        self.composition.flight_started = None;
        self.composition.submits.clear();
        // Dropping the final old client triggers host-side cancellation; peers
        // keep ownership. No count-then-cancel race and no guessed fallback.
        drop(previous);
        if same_session {
            self.note(format!(
                "Switched session #{id} to branch {}",
                self.active_branch
            ));
        } else {
            self.note(format!("Resumed session #{id}"));
        }
        self.resync = true;
        true
    }

    /// What the session has cost, or nothing at all when no request of it
    /// has a price yet. A zero would be a claim, and the wrong one. Requests
    /// that still have none are said beside the total
    /// ([`Self::unpriced_requests`]), never counted as free in silence.
    pub fn spend(&self) -> Option<f64> {
        let priced = if self.unpriced_calls == 0 {
            self.settings["price"].is_object() || self.cost > 0.0 || self.input_tokens > 0
        } else {
            self.priced_calls > 0
        };
        priced.then_some(self.cost)
    }

    /// Where the in-flight stream's blocks end: before any queued user steers
    /// or pinned background notifications waiting at the tail.
    pub(crate) fn live_tail_limit(&self) -> usize {
        let mut limit = self.blocks.len();
        if let Some(queued) = &self.queued_prompt {
            limit = limit.min(queued.first_user_block);
        }
        if let Some(first_notif) = self.queued_notifications.iter().map(|n| n.block_idx).min() {
            limit = limit.min(first_notif);
        }
        limit.min(self.blocks.len())
    }

    fn stream_end(&self) -> usize {
        self.live_tail_limit()
    }

    /// The thinking of the request now streaming, if it has one.
    fn round_thinking(&self) -> Option<usize> {
        let round = Some(self.round);
        self.blocks
            .iter()
            .position(|b| matches!(b, Block::Thinking { round: r, .. } if *r == round))
    }

    /// Anthropic's count of the round's thinking, as it reported it: the sum
    /// so far, then the billed one (owner, 2026-10-23: only what the provider
    /// reported, never an estimate). It belongs to the thinking the round
    /// began with; a thinking the stream never opened is begun here.
    fn count_thinking(&mut self, tokens: u64) {
        let at = self.round_thinking();
        // The number on screen climbs to each report from where it stands,
        // from nothing at the first.
        let now = Instant::now();
        match at {
            Some(at) => {
                if let Block::Thinking {
                    tokens: counted,
                    chase,
                    ..
                } = &mut self.blocks[at]
                {
                    *counted = Some(tokens);
                    chase.get_or_insert_with(|| thinking_count::Chase::start(now));
                }
                self.transcript_dirty = true;
            }
            None => self.push_block(Block::Thinking {
                text: String::new(),
                open: false,
                tokens: Some(tokens),
                chase: Some(thinking_count::Chase::start(now)),
                round: Some(self.round),
            }),
        }
    }

    /// The round's thinking ended — it goes on to write its answer or a
    /// tool's arguments: its count stops climbing at its own pace and reaches
    /// what is reported within a moment ([`thinking_count::Chase::settle`]).
    fn thinking_ended(&mut self) {
        if let Some(at) = self.round_thinking() {
            if let Block::Thinking {
                chase: Some(chase), ..
            } = &mut self.blocks[at]
            {
                chase.settle();
            }
        }
    }

    /// The round's request ended with its usage: a thinking it opened that
    /// said nothing and was counted by nobody goes, rather than stand empty,
    /// and what streams next is the next round's.
    fn close_round(&mut self) {
        self.thinking_ended();
        let round = Some(self.round);
        let end = self.stream_end();
        let before = self.blocks.len();
        let mut at = 0;
        let mut removed_before_end = 0;
        let mut removed_before_turn = 0;
        let turn_start = self.turn_start_block;
        self.blocks.retain(|b| {
            let i = at;
            at += 1;
            let empty = matches!(b, Block::Thinking { text, tokens: None, round: r, .. }
                if *r == round && text.trim().is_empty());
            if empty && i < end {
                removed_before_end += 1;
            }
            if empty && i < turn_start {
                removed_before_turn += 1;
            }
            !empty
        });
        if self.blocks.len() != before {
            if let Some(queued) = self.queued_prompt.as_mut() {
                queued.first_user_block =
                    queued.first_user_block.saturating_sub(removed_before_end);
            }
            for qn in &mut self.queued_notifications {
                qn.block_idx = qn.block_idx.saturating_sub(removed_before_end);
            }
            self.turn_start_block = self.turn_start_block.saturating_sub(removed_before_turn);
            self.transcript_dirty = true;
        }
        self.round += 1;
    }

    /// One frame of every thinking count still climbing to Anthropic's
    /// report ([`thinking_count::Chase`]). Whether a number on screen moved.
    fn chase_thinking(&mut self, now: Instant) -> bool {
        let mut moved = false;
        for block in &mut self.blocks {
            if let Block::Thinking {
                tokens: Some(target),
                chase: Some(chase),
                ..
            } = block
            {
                moved |= chase.advance(*target, now);
            }
        }
        moved
    }

    /// A window that opened while a thinking was counted shows each count as
    /// it stands, as Claude Code's counter starts at what it finds.
    fn settle_thinking(&mut self) {
        let now = Instant::now();
        for block in &mut self.blocks {
            if let Block::Thinking {
                tokens: Some(target),
                chase: chase @ Some(_),
                ..
            } = block
            {
                *chase = Some(thinking_count::Chase::at(*target, now));
            }
        }
    }

    /// Requests of this session left out of the shown spend: their model had
    /// no price when they ran and has none now. Said only beside a total.
    pub fn unpriced_requests(&self) -> Option<u64> {
        (self.unpriced_calls > 0 && self.spend().is_some()).then_some(self.unpriced_calls)
    }

    pub fn is_suppressed(&self, key: &str) -> bool {
        self.settings["suppressed"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|s| s["key"].as_str() == Some(key) && s["permanent"].as_bool() == Some(true))
    }

    pub fn thinking(&self) -> bool {
        if self.settings["thinking_required"].as_bool() == Some(true) {
            return true;
        }
        if self.is_suppressed("thinking") {
            return false;
        }
        self.settings["settings"]["thinking"]
            .as_bool()
            .unwrap_or(false)
    }

    /// The effort choice the screen holds: `off` or a concrete level. One
    /// reading for the settings row, its arrows, Enter and Alt+T.
    pub fn effort_choice(&self, choices: &[String]) -> String {
        if !self.thinking() {
            return "off".into();
        }
        if let Some(level) = self.effort() {
            return level.to_string();
        }
        choices
            .iter()
            .find(|c| *c != "off")
            .cloned()
            .unwrap_or_else(|| "on".into())
    }

    pub fn effort(&self) -> Option<&str> {
        if !self.thinking() || self.is_suppressed("effort") {
            return None;
        }
        self.settings["settings"]["effort"]
            .as_str()
            .filter(|s| !s.is_empty() && *s != "off")
    }

    /// Whether the classifier is switched on, as the engine says it.
    pub fn classifier_enabled(&self) -> bool {
        self.settings["classifier_status"]["enabled"]
            .as_bool()
            .unwrap_or(true)
    }

    /// Whether a policy file exists, as the engine says it — a fact about the
    /// installation and the project, the same in every mode. This screen never
    /// looks at the file system or reads a reason written for another mode.
    pub fn has_classifier_policy(&self) -> bool {
        self.settings["classifier_status"]["policy"]
            .as_bool()
            .unwrap_or(false)
    }

    pub fn classifier_active(&self) -> bool {
        if self.mode == "ask" {
            return false;
        }
        self.settings["classifier_status"]["active"]
            .as_bool()
            .unwrap_or(false)
    }

    pub fn show_classifier_status(&mut self) {
        let enabled = self.classifier_enabled();
        let has_policy = self.has_classifier_policy();
        let cfg = &self.settings["configuration"];
        let model_info = match cfg
            .get("classifier")
            .and_then(|c| c.get("model"))
            .and_then(Value::as_object)
            .or_else(|| cfg.get("classifier.model").and_then(Value::as_object))
        {
            Some(m) => format!(
                "{}/{}",
                m.get("provider").and_then(Value::as_str).unwrap_or(""),
                m.get("id").and_then(Value::as_str).unwrap_or("")
            ),
            None => format!("{}/{}", self.provider(), self.model()),
        };
        let status_reason = self.settings["classifier_status"]["reason"]
            .as_str()
            .unwrap_or(if !enabled {
                "Disabled by configuration"
            } else if !has_policy {
                "Inactive: no CLASSIFIER.md file found"
            } else if self.mode == "ask" {
                "Inactive in Ask mode"
            } else {
                "Active for proposed tool actions"
            });

        self.note(format!(
            "Classifier: {status_reason} · Model: {model_info} · /classifier [on|off|model|reload]"
        ));
    }

    /// Restore previous session token usage and spend into live state.
    pub fn restore_usage(&mut self, usage: &Value) {
        if let Some(u) = usage.get("used").and_then(|v| v.as_u64()) {
            self.context_used = u;
        }
        if let Some(i) = usage.get("tok_in").and_then(|v| v.as_u64()) {
            self.tok_in = i;
            self.input_tokens = i;
            if self.context_used == 0 {
                self.context_used = i;
            }
        }
        if let Some(o) = usage.get("tok_out").and_then(|v| v.as_u64()) {
            self.tok_out = o;
            self.output_tokens = o;
        }
        if let Some(c) = usage.get("cache_in").and_then(|v| v.as_u64()) {
            self.cache_in = c;
            self.cached_tokens = c;
        }
        self.unpriced_calls = usage
            .get("unpriced_calls")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        self.unpriced_models = usage
            .get("unpriced_models")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        self.unpriced_model_counts = usage
            .get("unpriced_model_counts")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| {
                        let model = v.get("model").and_then(Value::as_str)?.to_string();
                        let requests = v.get("requests").and_then(Value::as_u64)?;
                        Some((model, requests))
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.priced_calls = usage
            .get("priced_calls")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if let Some(s) = usage.get("spend").and_then(|v| v.as_f64()) {
            self.cost = s;
        }
    }

    /// A message brought back from the draft's history is its words and files
    /// only: the model and mode are the ones on the screen now. Bringing back
    /// the model it was once sent with changed the model with no word of it —
    /// a model since deleted included (owner, 2026-10-15).
    fn recalled(
        &self,
        mut entry: runeengine::store::composer::Composer,
    ) -> runeengine::store::composer::Composer {
        let now = self.composer_snapshot();
        entry.settings = now.settings;
        entry.mode = now.mode;
        entry
    }

    /// Recall previous user prompt from history.
    pub fn history_prev(&mut self) {
        if let Some(draft) = self.composition.draft.as_ref() {
            let history: Vec<_> = draft
                .history
                .iter()
                .filter(|entry| entry.composer.has_user_state())
                .map(|entry| entry.composer.clone())
                .collect();
            if history.is_empty() {
                return;
            }
            let current = self.history_index;
            let index = match current {
                Some(0) => return,
                Some(index) => index - 1,
                None => history.len() - 1,
            };
            if self.history_index.is_none() {
                self.composition.history_saved = Some(self.composer_snapshot());
            }
            self.history_index = Some(index);
            let authoritative = self.composition.authoritative.clone();
            let recalled = self.recalled(history[index].clone());
            self.input_editor.reset();
            self.restore_composer(recalled, false);
            self.composition.authoritative = authoritative;
            self.cursor = 0;
            return;
        }
        if self.prompt_history.is_empty() {
            return;
        }
        let current_idx = self.history_index;
        if current_idx == Some(0) {
            return;
        }
        self.input_editor.reset();
        match current_idx {
            None => {
                self.history_draft = self.input.clone();
                let idx = self.prompt_history.len().saturating_sub(1);
                self.history_index = Some(idx);
                self.input = self.prompt_history[idx].clone();
                self.cursor = 0;
            }
            Some(idx) => {
                if idx > 0 {
                    let next_idx = idx - 1;
                    self.history_index = Some(next_idx);
                    self.input = self.prompt_history[next_idx].clone();
                    self.cursor = 0;
                }
            }
        }
    }

    /// Recall next user prompt from history or restore draft.
    pub fn history_next(&mut self) {
        if let Some(draft) = self.composition.draft.as_ref() {
            let history: Vec<_> = draft
                .history
                .iter()
                .filter(|entry| entry.composer.has_user_state())
                .map(|entry| entry.composer.clone())
                .collect();
            if let Some(index) = self.history_index {
                let next = if index + 1 < history.len() {
                    self.history_index = Some(index + 1);
                    Some(history[index + 1].clone())
                } else {
                    self.history_index = None;
                    self.composition.history_saved.take()
                };
                if let Some(next) = next {
                    let authoritative = self.composition.authoritative.clone();
                    let recalled = self.recalled(next);
                    self.input_editor.reset();
                    self.restore_composer(recalled, true);
                    self.composition.authoritative = authoritative;
                    self.cursor = self.input.len();
                }
            }
            return;
        }
        let current_idx = self.history_index;
        if let Some(idx) = current_idx {
            self.input_editor.reset();
            if idx + 1 < self.prompt_history.len() {
                let next_idx = idx + 1;
                self.history_index = Some(next_idx);
                self.input = self.prompt_history[next_idx].clone();
                self.cursor = self.input.len();
            } else {
                self.history_index = None;
                self.input = std::mem::take(&mut self.history_draft);
                self.cursor = self.input.len();
            }
        }
    }

    /// Make this screen show what the engine says the session shows: the state
    /// as it stands, the conversation up to the turn in flight, and that turn's
    /// events — through the same handlers a live stream goes through, so a
    /// window that joins now looks exactly like one that watched from the start.
    pub fn apply_view(&mut self, view: &Value) {
        let prev_branch = self.active_branch.clone();
        if let Some(branch) = view["branch"].as_str() {
            self.active_branch = branch.to_string();
        }
        let branch_switched = self.active_branch != prev_branch;
        if let Some(mode) = view["mode"].as_str() {
            self.mode = mode.to_string();
        }
        if let Some(skills) = view["skills"].as_array() {
            self.skill_names = skills
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect();
        }
        if !view["classifier"].is_null() {
            self.settings["classifier_status"] = view["classifier"].clone();
        }
        if !view["settings"].is_null() {
            self.take_settings(view["settings"].clone());
        }
        self.title = view["title"].as_str().map(String::from);
        self.started_at = view["created_at"].as_i64().unwrap_or(0);
        self.accumulated_seconds = view["active_seconds"].as_i64().unwrap_or(0).max(0) as u64;
        self.run_started_at = 0;
        // Counters are the view's, as of before the turn in flight; that turn's
        // own requests arrive in its events.
        self.tok_in = 0;
        self.tok_out = 0;
        self.cache_in = 0;
        self.input_tokens = 0;
        self.output_tokens = 0;
        self.cached_tokens = 0;
        self.context_used = 0;
        self.cost = 0.0;
        self.unpriced_calls = 0;
        self.unpriced_models.clear();
        self.unpriced_model_counts.clear();
        self.priced_calls = 0;
        if !view["usage"].is_null() {
            self.restore_usage(&view["usage"]);
        }
        self.file_changes = view["file_changes"].as_array().cloned().unwrap_or_default();
        self.background_tasks =
            serde_json::from_value(view["background_tasks"].clone()).unwrap_or_default();
        self.running_shells = self
            .background_tasks
            .iter()
            .filter(|t| matches!(t.status.as_str(), "running" | "waiting"))
            .count();
        self.shells_detail.clear();
        self.shell_open.clear();
        self.sub_agents = serde_json::from_value(view["sub_agents"].clone()).unwrap_or_default();
        self.sub_agent_open = None;
        let was_sub_agent = self.viewing_sub_agent.is_some();
        if let Some(sa_val) = view.get("sub_agent").filter(|v| !v.is_null()) {
            if let Ok(meta) =
                serde_json::from_value::<runeengine::proto::SubAgentSummary>(sa_val.clone())
            {
                self.viewing_sub_agent = Some(meta.id.clone());
                self.viewing_sub_agent_meta = Some(meta);
            }
        } else {
            self.viewing_sub_agent = None;
            self.viewing_sub_agent_meta = None;
            self.parent_needs_input = None;
            if was_sub_agent && !branch_switched && !self.restore_composer_on_view {
                self.restore_orchestrator_composer();
            } else if branch_switched || self.restore_composer_on_view {
                self.saved_orchestrator_composer = None;
            }
            if self.reopen_sub_agents_after_view {
                self.reopen_sub_agents_after_view = false;
                self.show_panel(Panel::SubAgents);
            }
        }
        self.logs.clear();
        self.log_open.clear();
        self.redo_files.clear();
        self.undo_diff = None;
        self.undo_armed = None;
        self.undo_refused = None;
        self.context_view = Value::Null;
        self.rewind_turns.clear();
        self.rewind_armed = None;
        self.reset_plan_scroll();

        // The transcript is rebuilt: nothing from before is kept.
        self.blocks.clear();
        self.stored_turn = 0;
        self.prompt_history.clear();
        self.input_editor.reset();
        self.history_index = None;
        self.queued_prompt = None;
        self.queued_notifications.clear();
        self.notified.clear();
        self.compacting = None;
        self.compacting_id = None;
        self.busy = false;
        self.turn_started = None;
        self.label.clear();
        self.pending = None;
        self.questions = None;
        self.mcp_input = None;
        self.retry_status = None;
        self.reset_footer_for_view();
        self.tasks.clear();
        let empty = Vec::new();
        self.load_history_with_compactions(
            view["history"].as_array().unwrap_or(&empty),
            view["toolcalls"].as_array().unwrap_or(&empty),
            &view["tasks"],
            view["turn_usage"].as_array().unwrap_or(&empty),
            view["compactions"].as_array().unwrap_or(&empty),
        );
        let replay_sub_agent = self.viewing_sub_agent.clone();
        for event in view["live"]["events"].as_array().unwrap_or(&empty) {
            if let Ok(event) = serde_json::from_value::<Event>(event.clone()) {
                let event = match (&replay_sub_agent, event) {
                    (Some(sa_id), ev) if !matches!(ev, Event::SubAgentEvent { .. }) => {
                        Event::SubAgentEvent {
                            session: self.session.unwrap_or(0),
                            sub_agent_id: sa_id.clone(),
                            event: Box::new(ev),
                        }
                    }
                    (_, ev) => ev,
                };
                self.on_event(event);
            }
        }
        if let Ok(event) = serde_json::from_value::<Event>(view["compacting"].clone()) {
            self.on_event(event);
        }
        self.settle_thinking();
        // Messages waiting for the running turn, as the window that sent them
        // shows them. One the turn has already taken — its start is among the
        // events above, the composer not yet told — is a message on screen
        // already, and is not drawn a second time.
        self.shown_pending.clear();
        let must_restore_composer =
            branch_switched || std::mem::take(&mut self.restore_composer_on_view);
        if let Ok(composer) = serde_json::from_value::<runeengine::store::composer::Composer>(
            view["composer"].clone(),
        ) {
            if must_restore_composer {
                self.restore_composer(composer.clone(), true);
            }
            let mut taken: Vec<String> = view["live"]["events"]
                .as_array()
                .unwrap_or(&empty)
                .iter()
                .skip(1)
                .filter(|e| e["t"] == "turn_start" && e["notification"] != true)
                .filter_map(|e| e["text"].as_str().map(|t| t.trim().to_string()))
                .collect();
            let waiting: Vec<_> = composer
                .pending
                .into_iter()
                .filter(
                    |entry| match taken.iter().position(|t| *t == entry.text.trim()) {
                        Some(at) => {
                            taken.remove(at);
                            false
                        }
                        None => true,
                    },
                )
                .collect();
            self.sync_pending(&waiting);
        }
        self.recount();
        self.transcript_cache = None;
        self.transcript_dirty = true;
        self.resync = true;
    }

    /// Put the messages a session already holds back on screen.
    ///
    /// Enough to read, not a re-simulation: tool calls come back as one line
    /// each with what the model was given, because replaying their streaming is
    /// a lie about when things happened. What is still being said — the turn in
    /// flight — is not here: it arrives as the view's events and goes through
    /// the same handlers a live stream does.
    fn extract_bg_task_id(tool: &Tool) -> String {
        if let Some((_, rest)) = tool.summary.split_once("task: ") {
            let id = rest.split([',', ')']).next().unwrap_or("").trim();
            if !id.is_empty() {
                return id.to_string();
            }
        }
        if tool.id.starts_with("bg_") {
            tool.id.clone()
        } else {
            "background task".to_string()
        }
    }

    fn compaction_divider_text(id: &str, through_turn: i64) -> String {
        if id.trim().is_empty() {
            format!("history summarised through turn {through_turn}")
        } else {
            format!("history summarised through turn {through_turn} ({id})")
        }
    }

    #[cfg(test)]
    fn load_history(
        &mut self,
        messages: &[Value],
        toolcalls: &[Value],
        tasks: &Value,
        turn_usage: &[Value],
    ) {
        self.load_history_with_compactions(messages, toolcalls, tasks, turn_usage, &[]);
    }

    fn load_history_with_compactions(
        &mut self,
        messages: &[Value],
        toolcalls: &[Value],
        tasks: &Value,
        turn_usage: &[Value],
        compactions: &[Value],
    ) {
        let mut usage_by_turn = std::collections::HashMap::<i64, (u64, u64, i64)>::new();
        for item in turn_usage {
            if let Some(turn) = item["turn"].as_i64() {
                let tok_in = item["tok_in"].as_u64().unwrap_or(0);
                let tok_out = item["tok_out"].as_u64().unwrap_or(0);
                let completed_at = item["completed_at"].as_i64().unwrap_or(0);
                usage_by_turn.insert(turn, (tok_in, tok_out, completed_at));
            }
        }
        let mut tool_durations =
            std::collections::HashMap::<_, std::collections::VecDeque<_>>::new();
        let mut unfinished_calls = std::collections::HashSet::<(String, i64)>::new();
        for item in toolcalls {
            let Some(id) = item["id"].as_str() else {
                continue;
            };
            let turn = item["turn"].as_i64().unwrap_or(0);
            if let (Some(start), Some(end)) =
                (item["started_at"].as_i64(), item["ended_at"].as_i64())
            {
                let diff_ms = end.saturating_sub(start).max(0) as u64;
                let summary = item["summary"].as_str().map(String::from);
                let status = item["status"].as_str().map(String::from);
                tool_durations
                    .entry((id.to_string(), turn))
                    .or_default()
                    .push_front((
                        std::time::Duration::from_millis(diff_ms),
                        item["ok"].as_bool(),
                        summary,
                        status,
                        item["code"].as_str().map(String::from),
                    ));
            } else {
                // Write-ahead entry left unfinished by an abrupt crash / power cut.
                unfinished_calls.insert((id.to_string(), turn));
            }
        }
        let answered_tool_ids: std::collections::HashSet<&str> = messages
            .iter()
            .filter(|m| m["role"].as_str() == Some("tool"))
            .filter_map(|m| m["tool_call_id"].as_str())
            .collect();
        // Turns whose `!` command actually ran carry a `context` row of kind
        // `manual_shell`. A `user` row with `manual_shell` on any other turn
        // was cancelled (or stored unanswered) before running — it still gets
        // its own `Block::Tool`, reconstructed as stopped, so replay matches
        // the live queue (Poin 3).
        let executed_manual_turns: std::collections::HashSet<i64> = messages
            .iter()
            .filter(|m| {
                m["role"].as_str() == Some("context")
                    && m["context"]["kind"].as_str() == Some("manual_shell")
            })
            .map(|m| m["turn"].as_i64().unwrap_or(0))
            .collect();

        // Anchor each stored compaction at its actual cut (`through_id` /
        // `through_turn`) so replay matches the engine's wire order: the summary
        // divider precedes the newer kept turns instead of appearing after them.
        let mut compactions_after_msg: std::collections::HashMap<i64, Vec<(String, i64)>> =
            std::collections::HashMap::new();
        let mut compactions_after_turn: std::collections::HashMap<i64, Vec<(String, i64)>> =
            std::collections::HashMap::new();
        let known_msg_ids: std::collections::HashSet<i64> =
            messages.iter().filter_map(|m| m["id"].as_i64()).collect();
        let mut last_msg_id_by_turn: std::collections::HashMap<i64, i64> =
            std::collections::HashMap::new();
        for m in messages {
            if let (Some(t), Some(id)) = (m["turn"].as_i64(), m["id"].as_i64()) {
                last_msg_id_by_turn
                    .entry(t)
                    .and_modify(|max_id| *max_id = (*max_id).max(id))
                    .or_insert(id);
            }
        }
        let mut ordered_comp: Vec<&Value> = compactions.iter().collect();
        ordered_comp.sort_by_key(|c| {
            (
                c["created_at"].as_i64().unwrap_or(0),
                c["through_id"].as_i64().unwrap_or(0),
            )
        });
        for c in ordered_comp {
            let cid = c["id"].as_str().unwrap_or("").to_string();
            let through_id = c["through_id"].as_i64().unwrap_or(0);
            let through_turn = c["through_turn"]
                .as_i64()
                .filter(|&t| t > 0)
                .unwrap_or_else(|| {
                    messages
                        .iter()
                        .filter(|m| m["id"].as_i64().unwrap_or(0) <= through_id)
                        .filter_map(|m| m["turn"].as_i64())
                        .max()
                        .unwrap_or(0)
                });
            if through_turn <= 0 {
                continue;
            }
            let is_whole_turn_cut = through_id <= 0
                || !known_msg_ids.contains(&through_id)
                || last_msg_id_by_turn.get(&through_turn) == Some(&through_id);
            if is_whole_turn_cut {
                compactions_after_turn
                    .entry(through_turn)
                    .or_default()
                    .push((cid, through_turn));
            } else {
                compactions_after_msg
                    .entry(through_id)
                    .or_default()
                    .push((cid, through_turn));
            }
        }

        self.stored_turn = messages
            .iter()
            .filter_map(|m| m["turn"].as_i64())
            .max()
            .unwrap_or(0);
        let mut current_turn: Option<i64> = None;
        let mut turn_start_block = 0usize;
        let mut turn_started_at = 0i64;
        let mut turn_unfinished_work = false;
        let mut turn_had_error = false;
        // A steer continues the run its prompt opened: the metrics of that run
        // are carried across the steer's turn boundary and pushed only when
        // the run really ends (Poin 14).
        let mut carry_from_unfinished_run = false;
        let mut turn_work_source: Option<i64> = None;
        let mut acc_has_usage = false;
        let mut acc_tok_in = 0u64;
        let mut acc_tok_out = 0u64;
        let mut acc_usage_at = 0i64;
        for (idx, m) in messages.iter().enumerate() {
            let turn = m["turn"].as_i64().unwrap_or(0);
            if current_turn != Some(turn) {
                current_turn = Some(turn);
                if !carry_from_unfinished_run {
                    turn_start_block = self.blocks.len();
                    turn_started_at = m["created_at"].as_i64().unwrap_or(0);
                    turn_unfinished_work = false;
                    turn_had_error = false;
                    acc_has_usage = false;
                    acc_tok_in = 0;
                    acc_tok_out = 0;
                    acc_usage_at = 0;
                }
                carry_from_unfinished_run = false;
            }
            if let Some(source) = m["work"]["source"].as_i64() {
                turn_work_source = Some(source);
            }
            if m["role"].as_str() == Some("assistant") {
                if m["work"]["finished"] == Value::Bool(true) {
                    turn_unfinished_work = false;
                } else if m["work"]["finished"] == Value::Bool(false) {
                    turn_unfinished_work = true;
                }
            }
            if m["role"].as_str() == Some("error") {
                turn_had_error = true;
            }
            let text = m["content"].as_str().unwrap_or("").to_string();
            match m["role"].as_str().unwrap_or("") {
                "user" => {
                    if m["manual_shell"] == Value::Bool(true) {
                        // A `!` command whose turn never produced a
                        // `manual_shell` context row was cancelled before it
                        // ran: reconstruct its stopped step so replay shows
                        // exactly what the live queue showed (Poin 3).
                        if !executed_manual_turns.contains(&turn) {
                            if let Some(cmd) = runeengine::session::manual_shell::command(&text) {
                                let program = runeengine::tools::terminal::shell(
                                    &runtime_configuration().text("terminal.shell"),
                                );
                                let shell = runeengine::shell::ShellInfo::new(&program);
                                let mut tool = Tool::queued_manual(cmd, Some(shell));
                                tool.id = format!("manual-{}-{turn}", self.session.unwrap_or(0));
                                tool.state = ToolState::Stopped;
                                tool.summary = "cancelled before running".into();
                                tool.detail = Some(serde_json::json!({
                                    "manual_shell": true,
                                    "status": "cancelled",
                                }));
                                tool.ended = Some(Instant::now());
                                self.blocks.push(Block::of(tool));
                            }
                        }
                        if !text.is_empty() && !text.starts_with('/') {
                            self.prompt_history.push(text);
                        }
                    } else {
                        let time = m["created_at"]
                            .as_i64()
                            .map(term::epoch_hm)
                            .filter(|t| !t.is_empty());
                        let media = serde_json::from_value(m["media"].clone()).unwrap_or_default();
                        self.blocks
                            .push(Block::user_timed(text.clone(), time, media));
                        if !text.is_empty() && !text.starts_with('/') {
                            self.prompt_history.push(text);
                        }
                    }
                }
                // Rune's own rows, drawn by what the engine says they are. What
                // Rune told the model behind the conversation — the opening
                // context, a status update, a changed AGENTS.md or memory
                // index, a memory notice, a restore — is not drawn (owner,
                // 2026-10-09): it is still sent, and `/context` and `/logs`
                // show it. A background task's or sub-agent's notification is
                // drawn: it is why the model speaks unasked; sub-agent wakes
                // draw as borderless timeline rows.
                "context" => {
                    let name = m["context"]["name"].as_str().unwrap_or("");
                    let kind = m["context"]["kind"].as_str().unwrap_or("");
                    match kind {
                        "manual_shell" => {
                            if let Some(note) = m["context"]["note"]
                                .as_str()
                                .and_then(|note| serde_json::from_str::<Value>(note).ok())
                            {
                                let id = note["id"].as_str().unwrap_or_default().to_string();
                                let mut tool = Tool::new(
                                    id.clone(),
                                    "terminal_use".into(),
                                    runeengine::session::manual_shell::USER_COMMAND_ACTION.into(),
                                );
                                let mut args = note["args"].clone();
                                if let Some(obj) = args.as_object_mut() {
                                    obj.insert(
                                        "action".into(),
                                        Value::String(
                                            runeengine::session::manual_shell::USER_COMMAND_ACTION
                                                .into(),
                                        ),
                                    );
                                }
                                tool.settle(&args);
                                tool.shell = serde_json::from_value(note["shell"].clone()).ok();
                                tool.state = if note["detail"]["status"] == "backgrounded" {
                                    ToolState::Backgrounded
                                } else if note["ok"] == true {
                                    ToolState::Ok
                                } else {
                                    ToolState::Failed
                                };
                                tool.summary = note["summary"].as_str().unwrap_or_default().into();
                                tool.content = note["content"].as_str().unwrap_or_default().into();
                                tool.detail = Some(note["detail"].clone());
                                tool.ended = Some(Instant::now());
                                if let Some((dur, _, _, _, _)) = tool_durations
                                    .get_mut(&(id, turn))
                                    .and_then(|list| list.pop_front())
                                {
                                    tool.duration = Some(dur);
                                } else {
                                    tool.duration = Some(Duration::ZERO);
                                }
                                self.blocks.push(Block::of(tool));
                            }
                        }
                        "notification" => {
                            // Drawn from the stored conversation: recorded so a
                            // replayed `turn_start` or `notification` event
                            // consumes this entry instead of drawing it twice.
                            self.notified.push(text.clone());
                            self.blocks.push(Block::Notification {
                                text,
                                time: m["created_at"]
                                    .as_i64()
                                    .map(term::epoch_hm)
                                    .filter(|t| !t.is_empty()),
                                open: false,
                            });
                        }
                        "skill" => {}
                        "mcp_prompt" => self.blocks.push(Block::Notice {
                            text: format!(
                                "Prompt from MCP server {name} added to the conversation."
                            ),
                            bad: false,
                        }),
                        _ => {}
                    }
                }
                "assistant" => {
                    let reasoning = m["reasoning"].as_str().filter(|r| !r.trim().is_empty());
                    // Anthropic's billed count, where it counted (Claude Code's
                    // models leave no text): the same line the live one drew.
                    let tokens = m["thinking_tokens"].as_u64().filter(|n| *n > 0);
                    if reasoning.is_some() || tokens.is_some() {
                        self.blocks.push(Block::Thinking {
                            text: reasoning.unwrap_or_default().to_string(),
                            open: false,
                            tokens,
                            chase: None,
                            round: None,
                        });
                    }
                    if !text.trim().is_empty() {
                        self.blocks.push(Block::Text { text });
                    }
                    for call in m["tool_calls"]
                        .as_array()
                        .map(|v| v.as_slice())
                        .unwrap_or(&[])
                    {
                        let id = call["id"].as_str().unwrap_or_default().to_string();
                        let name = call["name"].as_str().unwrap_or_default().to_string();
                        let mut tool = Tool::new(id.clone(), name, String::new());
                        tool.shell = toolcalls
                            .iter()
                            .rev()
                            .find(|item| {
                                item["id"].as_str() == Some(&id)
                                    && item["turn"] == m["turn"]
                                    && !item["shell"].is_null()
                            })
                            .and_then(|item| serde_json::from_value(item["shell"].clone()).ok());
                        if let Some(raw) = call["args"].as_str() {
                            tool.absorb(raw);
                            if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
                                tool.settle(&parsed);
                            }
                        } else if let Some(obj) = call["args"].as_object() {
                            let val = Value::Object(obj.clone());
                            tool.absorb(&val.to_string());
                            tool.settle(&val);
                        }
                        let call_turn = m["turn"].as_i64().unwrap_or(0);
                        tool.ended = Some(Instant::now());
                        if let Some((dur, ok, summary, status, code)) = tool_durations
                            .get_mut(&(id.clone(), call_turn))
                            .and_then(|list| list.pop_front())
                        {
                            tool.state = ToolState::Ok;
                            tool.duration = Some(dur);
                            if ok == Some(false) {
                                tool.state = ToolState::Failed;
                            }
                            if let Some(s) = summary {
                                tool.summary = s;
                            }
                            // The kind of ending, as the live event told it.
                            if let Some(status) = status.as_deref() {
                                if let Some(state) = state_of(status) {
                                    tool.state = state;
                                }
                            }
                            if status.is_some() || code.is_some() {
                                tool.detail =
                                    Some(serde_json::json!({ "status": status, "code": code }));
                            }
                        } else if unfinished_calls.contains(&(id.clone(), call_turn))
                            || !answered_tool_ids.contains(id.as_str())
                        {
                            // Interrupted mid-execution (e.g. abrupt power loss):
                            // never falsely show a green completed bullet, while
                            // preserving the write-ahead pinned shell (`$`, `PS>`, `>`).
                            tool.state = ToolState::Stopped;
                            if tool.summary.is_empty() {
                                tool.summary = "interrupted before completion".into();
                            }
                        } else {
                            tool.state = ToolState::Ok;
                        }
                        tool.snap_counters();
                        self.blocks.push(Block::of(tool));
                    }
                }
                "tool" => {
                    let id = m["tool_call_id"].as_str().unwrap_or_default();
                    if let Some(tool) = self.tool_by_id(id) {
                        tool.content = text;
                        if tool.summary.is_empty() {
                            let parsed = runeengine::tools::notice::split(&tool.content);
                            let first_line = parsed
                                .notices
                                .first()
                                .copied()
                                .or_else(|| tool.content.lines().next())
                                .unwrap_or("");
                            tool.summary = if first_line.trim_start().starts_with('{')
                                || first_line.trim_start().starts_with('[')
                            {
                                String::new()
                            } else {
                                first_line.lines().next().unwrap_or("").to_string()
                            };
                        }
                    }
                }
                "error" => {
                    self.blocks.push(Block::Notice { text, bad: true });
                }
                _ => {}
            }
            if let Some(msg_id) = m["id"].as_i64() {
                if let Some(items) = compactions_after_msg.remove(&msg_id) {
                    for (cid, through_turn) in items {
                        self.blocks.push(Block::Divider {
                            text: Self::compaction_divider_text(&cid, through_turn),
                        });
                    }
                }
            }
            let next_msg = messages.get(idx + 1);
            let next_turn = next_msg.and_then(|next| next["turn"].as_i64());
            if turn > 0 && next_turn != Some(turn) {
                if let Some((ti, to, ua)) = usage_by_turn.get(&turn).copied() {
                    acc_has_usage = true;
                    acc_tok_in = acc_tok_in.saturating_add(ti);
                    acc_tok_out = acc_tok_out.saturating_add(to);
                    acc_usage_at = acc_usage_at.max(ua);
                }
                // The run is still going: the next row is a steer stored
                // under the same work source, so this turn boundary is not
                // the end of the run. Carry the accumulators and the start
                // block across it — the metrics row is pushed only when the
                // run truly ends (Poin 14).
                let run_continues = turn_unfinished_work
                    && next_msg.is_some_and(|next| {
                        next["role"].as_str() == Some("user")
                            && next["work"]["source"].as_i64() == turn_work_source
                    });
                if run_continues {
                    if let Some(items) = compactions_after_turn.remove(&turn) {
                        for (cid, through_turn) in items {
                            self.blocks.push(Block::Divider {
                                text: Self::compaction_divider_text(&cid, through_turn),
                            });
                        }
                    }
                    carry_from_unfinished_run = true;
                    continue;
                }
                let start_idx = turn_start_block.min(self.blocks.len());
                let steps = self.blocks[start_idx..]
                    .iter()
                    .filter(|b| matches!(b, Block::Tool(_)))
                    .count();
                let has_agentic_work = acc_has_usage && (acc_tok_in > 0 || acc_tok_out > 0);
                if has_agentic_work {
                    let msg_at = m["created_at"].as_i64().unwrap_or(0);
                    let completed_at_ms = if acc_usage_at > 0 {
                        acc_usage_at.max(msg_at)
                    } else if msg_at > 0 {
                        msg_at
                    } else {
                        runeengine::store::now_ms()
                    };
                    let duration_ms = if turn_started_at > 0 && completed_at_ms >= turn_started_at {
                        (completed_at_ms - turn_started_at) as u64
                    } else {
                        1000
                    };
                    let bg_task = self.blocks[start_idx..].iter().rev().find_map(|b| match b {
                        Block::Tool(t) if t.state == ToolState::Backgrounded => {
                            Some(Self::extract_bg_task_id(t))
                        }
                        _ => None,
                    });
                    let status = if turn_had_error {
                        "failed".to_string()
                    } else if let Some(id) = bg_task {
                        format!("waiting for {id}")
                    } else if turn_unfinished_work {
                        "stopped by user".to_string()
                    } else {
                        "done".to_string()
                    };
                    self.blocks.push(Block::TurnMetrics {
                        turn,
                        duration_ms,
                        tok_in: acc_tok_in,
                        tok_out: acc_tok_out,
                        steps,
                        status,
                        completed_at_ms,
                    });
                }
                if let Some(items) = compactions_after_turn.remove(&turn) {
                    for (cid, through_turn) in items {
                        self.blocks.push(Block::Divider {
                            text: Self::compaction_divider_text(&cid, through_turn),
                        });
                    }
                }
            }
        }

        if let Some(list) = tasks.as_array() {
            self.tasks = list.clone();
        }
        if self.tasks.is_empty() {
            for b in self.blocks.iter().rev() {
                if let Block::Tool(t) = b {
                    if t.name == "track_tasks" {
                        let parsed = steps::tasks(t);
                        if !parsed.is_empty() {
                            self.tasks = parsed;
                            break;
                        }
                    }
                }
            }
        }
        self.transcript_dirty = true;
    }

    /// Keep one log line: for the panel, and said once in the status line when
    /// it is a warning or an error.
    pub fn log(&mut self, entry: runeengine::proto::LogEntry) {
        // The same line can arrive live and in the read that opened the panel.
        if self.logs.last() == Some(&entry) {
            return;
        }
        if entry.level >= runeengine::proto::LogLevel::Warn && self.panel != Panel::Logs {
            let preview: String = if entry.message.chars().count() > 50 {
                format!("{}…", entry.message.chars().take(49).collect::<String>())
            } else {
                entry.message.clone()
            };
            let note = match entry.level {
                runeengine::proto::LogLevel::Error => {
                    format!(
                        "Error ({}): {} · view in /logs error",
                        entry.source, preview
                    )
                }
                _ => {
                    format!("Warning ({}): {} · view in /logs", entry.source, preview)
                }
            };
            self.note(note);
        }
        self.logs.push(entry);
        let overflow = self.logs.len().saturating_sub(LOG_LINES);
        self.logs.drain(..overflow);
    }

    /// Open the context panel, asking the engine what the model holds.
    pub fn open_context(&mut self, d: &mut Driver) {
        let Some(session) = self.session else {
            self.note("An unsent draft has no context yet: the model is given one with the first message.");
            return;
        };
        self.show_panel(Panel::Context);
        self.begin_panel_loading("Loading context…");
        self.context_view = Value::Null;
        self.panel_view.reset();
        if let Some(sa_id) = self.viewing_sub_agent.clone() {
            self.request(d, Awaiting::Context, |id| Command::SessionSubAgentContext {
                id,
                session,
                sub_agent_id: sa_id,
            });
        } else {
            self.request(d, Awaiting::Context, |id| Command::SessionContext {
                id,
                session,
            });
        }
    }

    /// Open the undo list: every file the session changed, asked of the
    /// engine so it reads as the files stand now.
    pub fn open_undo(&mut self, d: &mut Driver) {
        undo::open(self, d, undo::Side::Undo);
    }

    /// Open the redo list: every file undone and not put back since.
    pub fn open_redo(&mut self, d: &mut Driver) {
        undo::open(self, d, undo::Side::Redo);
    }

    /// Open the background shells panel, asking the engine for current tasks and output tails.
    pub fn open_shells(&mut self, d: &mut Driver) {
        let Some(session) = self.session else {
            self.note("An unsent draft has no background shells yet.");
            return;
        };
        self.show_panel(Panel::Shells);
        self.begin_panel_loading("Loading shells…");
        self.shells_detail.clear();
        self.shell_open.clear();
        self.panel_row = 0;
        self.shells_refresh_due = false;
        if let Some(sa_id) = self.viewing_sub_agent.clone() {
            self.request(d, Awaiting::Shells, |id| Command::SessionSubAgentShells {
                id,
                session,
                sub_agent_id: sa_id,
            });
        } else {
            self.request(d, Awaiting::Shells, |id| Command::SessionShells {
                id,
                session,
            });
        }
    }

    /// The wheel mode in force for this session's Shells panel. The mode is
    /// the session's own: remembered while the session is used, and never
    /// carried into another one.
    pub fn shell_scroll(&self) -> ShellScroll {
        let session = self.session.unwrap_or(0);
        self.shell_scrolls
            .get(&session)
            .copied()
            .unwrap_or_default()
    }

    /// The next mode in the cycle, for the panel's mode shortcut.
    pub fn cycle_shell_scroll(&mut self) -> ShellScroll {
        let session = self.session.unwrap_or(0);
        let slot = self.shell_scrolls.entry(session).or_default();
        *slot = slot.next();
        *slot
    }

    pub fn refresh_shells(&mut self, d: &mut Driver) {
        let Some(session) = self.session else {
            return;
        };
        if self
            .awaiting
            .values()
            .any(|req| matches!(req, Awaiting::Shells))
        {
            return;
        }
        if let Some(sa_id) = self.viewing_sub_agent.clone() {
            self.request(d, Awaiting::Shells, |id| Command::SessionSubAgentShells {
                id,
                session,
                sub_agent_id: sa_id,
            });
        } else {
            self.request(d, Awaiting::Shells, |id| Command::SessionShells {
                id,
                session,
            });
        }
    }

    pub fn log_key(entry: &runeengine::proto::LogEntry) -> LogEntryKey {
        (
            entry.at,
            entry.source.clone(),
            entry.code.clone(),
            entry.message.clone(),
        )
    }

    pub fn is_log_open(&self, entry: &runeengine::proto::LogEntry) -> bool {
        self.log_open.contains(&Self::log_key(entry))
    }

    pub fn toggle_log_entry(&mut self, entry: &runeengine::proto::LogEntry) -> bool {
        let key = Self::log_key(entry);
        if !self.log_open.remove(&key) {
            self.log_open.insert(key);
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub fn open_log_at(&mut self, index: usize) {
        let shown: Vec<&runeengine::proto::LogEntry> = self
            .logs
            .iter()
            .filter(|entry| entry.level >= self.log_floor)
            .collect();
        if let Some(entry) = shown.get(index) {
            self.log_open.insert(Self::log_key(entry));
        }
    }

    /// Toggle the live `/draft` inspector while keeping the bottom composer active.
    pub fn toggle_drafts(&mut self, d: &mut Driver) {
        if self.panel == Panel::Drafts {
            self.show_panel(Panel::None);
            return;
        }
        self.show_panel(Panel::Drafts);
        self.panel_view.reset();
        // Only an unsent draft window (`session.is_none()`) loads/mirrors the
        // project's shared draft. A session window must never replace its own
        // composer with a draft or trigger `DraftPromote` on Enter (owner,
        // 2026-12-01).
        if self.session.is_none() && !self.project.is_empty() {
            // The read goes to the engine: show the spinner from millisecond
            // zero so a real wait is visible at once (Poin 4).
            self.begin_panel_loading("Loading draft…");
            let project = self.project.clone();
            let token = self.composition.draft.as_ref().map(|dr| dr.token.clone());
            self.request(d, Awaiting::DraftOpened, |id| Command::DraftOpen {
                id,
                project,
                token,
            });
        }
    }

    /// Tell the reader why the sub-agent view refused what they just tried.
    pub fn sub_agent_readonly_note(&mut self, action: &str) {
        self.note(format!(
            "Sub-agent view is read-only ({action} belongs to the orchestrator) · press Esc for /sub-agent"
        ));
    }

    /// What a submit would do that the read-only sub-agent view forbids, or
    /// `None` when the input may run: whitelisted commands, `/back`, `?` and
    /// `help` all belong to the reader, chat, a manual `!` shell, attachments
    /// and every other command belong to the orchestrator.
    pub fn sub_agent_readonly_refusal(&self, text: &str) -> Option<String> {
        self.viewing_sub_agent.as_ref()?;
        if let Some(command) = text.strip_prefix('/') {
            let verb = command.split_whitespace().next().unwrap_or("");
            if verb == "?" || verb.is_empty() || keys::SUB_AGENT_ALLOWED_COMMANDS.contains(&verb) {
                return None;
            }
            return Some(format!("/{verb}"));
        }
        if text == "?" || text == "help" {
            return None;
        }
        Some("chat input".to_string())
    }

    fn stash_orchestrator_composer(&mut self) {
        if self.saved_orchestrator_composer.is_some() {
            return;
        }
        self.saved_orchestrator_composer = Some(SavedComposer {
            input: std::mem::take(&mut self.input),
            cursor: std::mem::take(&mut self.cursor),
            attached: std::mem::take(&mut self.attached),
            history_draft: std::mem::take(&mut self.history_draft),
            history_index: self.history_index.take(),
            history_saved: self.composition.history_saved.take(),
            palette_dismissed: self.palette_dismissed.take(),
            dirty_since: self.composition.dirty_since.take(),
        });
    }

    pub(super) fn restore_orchestrator_composer(&mut self) {
        let Some(saved) = self.saved_orchestrator_composer.take() else {
            return;
        };
        self.input = saved.input;
        self.cursor = saved.cursor.min(self.input.len());
        while !self.input.is_char_boundary(self.cursor) {
            self.cursor = self.cursor.saturating_sub(1);
        }
        self.attached = saved.attached;
        self.history_draft = saved.history_draft;
        self.history_index = saved.history_index;
        self.composition.history_saved = saved.history_saved;
        self.palette_dismissed = saved.palette_dismissed;
        self.composition.dirty_since = saved.dirty_since;
        self.input_editor.reset();
        self.input_editor.observe(&self.input, self.cursor);
        if let Ok(mut guard) = self.palette_cache.lock() {
            *guard = None;
        }
    }

    pub fn open_sub_agent_view(&mut self, sa_id: String, d: &mut Driver) {
        let Some(session) = self.session else {
            return;
        };
        if self.viewing_sub_agent.is_none() {
            self.stash_orchestrator_composer();
        }
        let meta = self.sub_agents.iter().find(|a| a.id == sa_id).cloned();
        let label = meta
            .as_ref()
            .map(|m| m.name.clone())
            .unwrap_or_else(|| sa_id.clone());
        self.viewing_sub_agent = Some(sa_id.clone());
        self.viewing_sub_agent_meta = meta;
        self.parent_needs_input = None;
        self.reopen_sub_agents_after_view = false;
        self.sub_agent_open = None;
        self.show_panel(Panel::None);
        self.input.clear();
        self.attached.clear();
        self.history_draft.clear();
        self.history_index = None;
        self.palette_dismissed = None;
        self.input_editor.reset();
        self.cursor = 0;
        if let Ok(mut guard) = self.palette_cache.lock() {
            *guard = None;
        }
        self.awaiting_view = true;
        self.begin_transition(
            format!("Opening sub-agent {label}…"),
            std::time::Duration::from_millis(60),
        );
        self.request(d, Awaiting::View, |id| Command::SessionSubAgentView {
            id,
            session,
            sub_agent_id: sa_id,
        });
    }

    pub fn exit_sub_agent_view(&mut self, open_list: bool, d: &mut Driver) {
        let Some(session) = self.session else {
            self.viewing_sub_agent = None;
            self.viewing_sub_agent_meta = None;
            self.parent_needs_input = None;
            self.restore_orchestrator_composer();
            return;
        };
        self.viewing_sub_agent = None;
        self.viewing_sub_agent_meta = None;
        self.parent_needs_input = None;
        self.reopen_sub_agents_after_view = open_list;
        self.show_panel(Panel::None);
        if self.saved_orchestrator_composer.is_some() {
            self.restore_orchestrator_composer();
        } else {
            self.input.clear();
            self.input_editor.reset();
            self.cursor = 0;
            if let Ok(mut guard) = self.palette_cache.lock() {
                *guard = None;
            }
        }
        self.awaiting_view = true;
        self.begin_transition(
            "Returning to orchestrator…".to_string(),
            std::time::Duration::from_millis(60),
        );
        self.request(d, Awaiting::View, |id| Command::SessionView { id, session });
    }

    /// Toggle or open the `/sub-agent` panel, fetching the latest worker list.
    pub fn open_sub_agents(&mut self, d: &mut Driver) {
        let Some(session) = self.session else {
            self.note("An unsent draft has no sub-agents yet.");
            return;
        };
        self.show_panel(Panel::SubAgents);
        self.begin_panel_loading("Loading sub-agents…");
        self.sub_agent_open = None;
        self.panel_row = 0;
        self.panel_view.reset();
        self.request(d, Awaiting::SubAgents, |id| Command::SessionSubAgents {
            id,
            session,
        });
    }

    /// Clear per-session transcript, sidebar, logs, and transient state when
    /// switching to a fresh session (both `/new` and `DraftPromote`).
    fn reset_session_display(&mut self) {
        self.retry_status = None;
        self.clear_status();
        self.footer = footer::State::default();
        self.busy = false;
        self.compacting = None;
        self.compacting_id = None;
        self.label.clear();
        self.queued_prompt = None;
        self.queued_notifications.clear();
        self.pending_model_selection = None;
        self.mcp_input = None;
        self.questions = None;
        self.stop_armed = false;
        self.stop_armed_at = None;
        self.warned_spend = false;
        self.scroll = 0;
        self.scroll_anchor = None;
        self.glide = None;
        self.drawn_rows = 0;
        self.drawn_viewport = 0;
        self.transcript_cache = None;
        self.transcript_dirty = true;
        self.reset_plan_scroll();
        self.plan_max = 0;
        self.blocks.clear();
        self.stored_turn = 0;
        self.active_turn = 0;
        self.round = 0;
        self.shown_pending.clear();
        self.notified.clear();
        self.tasks.clear();
        self.background_tasks.clear();
        self.running_shells = 0;
        self.shells_detail.clear();
        self.shell_open.clear();
        self.sub_agents.clear();
        self.sub_agent_open = None;
        self.viewing_sub_agent = None;
        self.viewing_sub_agent_meta = None;
        self.parent_needs_input = None;
        self.reopen_sub_agents_after_view = false;
        self.saved_orchestrator_composer = None;
        self.restore_composer_on_view = false;
        self.logs.clear();
        self.log_open.clear();
        self.undo_diff = None;
        self.undo_armed = None;
        self.undo_refused = None;
        self.redo_files.clear();
        self.file_changes.clear();
        self.prompt_history.clear();
        self.history_index = None;
        self.history_draft.clear();
        self.turn_started = None;
        self.turn_start_block = 0;
        self.turn_tok_in = 0;
        self.turn_tok_out = 0;
        self.turn_steps = 0;
        self.pending = None;
        self.input_tokens = 0;
        self.output_tokens = 0;
        self.cached_tokens = 0;
        self.context_used = 0;
        self.tok_in = 0;
        self.tok_out = 0;
        self.cache_in = 0;
        self.cost = 0.0;
        self.unpriced_calls = 0;
        self.unpriced_models.clear();
        self.unpriced_model_counts.clear();
        self.priced_calls = 0;
        self.title = None;
        self.started_at = 0;
        self.run_started_at = 0;
        self.accumulated_seconds = 0;
        self.steps = 0;
        self.turns = 0;
        self.active_branch = "main".into();
        self.resync = true;
    }

    /// Open the log panel, reading the session's whole log from disk.
    pub fn open_logs(&mut self, d: &mut Driver, floor: runeengine::proto::LogLevel) {
        self.show_panel(Panel::Logs);
        self.log_floor = floor;
        self.log_open.clear();
        self.panel_row = usize::MAX;
        self.panel_view.reset();
        self.panel_view.reveal();
        if let Some(session) = self.session {
            self.begin_panel_loading("Loading logs…");
            if let Some(sa_id) = self.viewing_sub_agent.clone() {
                self.request(d, Awaiting::Logs, |id| Command::SessionSubAgentLogs {
                    id,
                    session,
                    sub_agent_id: sa_id,
                    limit: LOG_LINES,
                });
            } else {
                self.request(d, Awaiting::Logs, |id| Command::SessionLogs {
                    id,
                    session,
                    limit: LOG_LINES,
                });
            }
        }
    }

    /// Say that a newer build is installed which this process cannot become
    /// in place (`platform::REPLACES_IN_PLACE`) — once per window, as it
    /// stays true until Rune is opened again.
    fn tell_newer_build(&mut self) {
        if !self.told_newer_build {
            self.told_newer_build = true;
            self.note("A newer Rune is installed; it is used when Rune is opened again.");
        }
    }

    pub fn working(&self) -> bool {
        self.busy || self.compacting.is_some()
    }

    /// Adjusts `palette_scroll` maintaining a 1-item scroll margin:
    /// stopping at the 2nd row from bottom when moving down, and the 2nd row from top
    /// when moving up.
    pub fn adjust_palette_scroll(&mut self, total: usize) {
        self.palette_scroll = draw::compute_palette_first(
            self.palette_row,
            self.palette_scroll,
            draw::PALETTE_ROWS,
            total,
        );
    }

    /// A question was answered — by this window or another — and the step that
    /// asked it goes on: it is running again, not still asking. Without this a
    /// window that did not give the answer kept showing the step as waiting.
    fn resume_asking_tools(&mut self) {
        let mut label = None;
        for tool in self.blocks.iter_mut().filter_map(Block::tool_mut) {
            if tool.state == ToolState::Asking {
                tool.state = ToolState::Running;
                tool.ask = None;
                label = Some(steps::label(&tool.name).to_string());
            }
        }
        if let Some(label) = label {
            self.label = label;
        } else if self.label == "Waiting on you" {
            self.label.clear();
        }
    }

    /// `Instant` for a moment of the engine's clock (Unix ms), so a timer that
    /// started before this window did still reads the time it has really run.
    pub fn instant_at(at_ms: i64) -> Instant {
        let now_ms = runeengine::store::now_ms();
        let ago = if at_ms > 0 {
            now_ms.saturating_sub(at_ms).max(0) as u64
        } else {
            0
        };
        Instant::now()
            .checked_sub(Duration::from_millis(ago))
            .unwrap_or_else(Instant::now)
    }

    /// Take a message this window queued back off the screen: its block and
    /// its place among the messages waiting for the engine.
    fn withdraw_steer(&mut self, text: &str) {
        let Some(queued) = &mut self.queued_prompt else {
            return;
        };
        let Some(k) = queued
            .steers
            .iter()
            .position(|steer| !steer.remote && steer.pending_id.is_none() && steer.text == text)
        else {
            return;
        };
        let at = queued.first_user_block + k;
        let manual = queued.steers[k].manual_shell;
        queued.steers.remove(k);
        // A normal steer was drawn as a `Block::User`; a manual shell was
        // drawn as its queued `Block::Tool` (Poin 3) — either way the block
        // that stands in for the message leaves with it.
        let removed = match self.blocks.get_mut(at) {
            Some(Block::User { text: shown, .. }) if !manual && shown == text => {
                self.blocks.remove(at);
                true
            }
            Some(Block::Tool(tool))
                if manual && tool.is_manual_shell() && tool.state == ToolState::Queued =>
            {
                self.blocks.remove(at);
                true
            }
            _ => false,
        };
        if removed {
            for qn in &mut self.queued_notifications {
                if qn.block_idx > at {
                    qn.block_idx -= 1;
                }
            }
        }
        if queued.steers.is_empty() {
            self.queued_prompt = None;
        }
        self.transcript_dirty = true;
    }

    /// The engine has stored a message and says so: if this window already drew
    /// it — as its own steer, as a message it sent, or as another window's
    /// message waiting for the running turn — that block is the message, and it
    /// is kept where it is; otherwise it is drawn now, with its files.
    fn adopt_or_draw_user(
        &mut self,
        session: i64,
        turn: i64,
        text: String,
        media: Vec<runeengine::media::Attachment>,
        time: String,
    ) {
        self.transcript_dirty = true;
        if !text.is_empty() && !text.starts_with('/') && self.prompt_history.last() != Some(&text) {
            self.prompt_history.push(text.clone());
        }
        // 1. A message waiting for the running turn, drawn before the engine
        //    stored it — including a queued manual shell, whose `Block::Tool`
        //    is adopted in place and given the id `ToolCall` will look up
        //    (Poin 3). Its state is kept: a cancel already stopped it, a live
        //    one stays `Queued` until `ToolCall` settles it.
        if let Some(queued) = &mut self.queued_prompt {
            if let Some(k) = queued
                .steers
                .iter()
                .position(|steer| steer.text.trim() == text.trim())
            {
                let at = queued.first_user_block + k;
                let manual = queued.steers[k].manual_shell;
                if manual {
                    if let Some(Block::Tool(tool)) = self.blocks.get_mut(at) {
                        if tool.is_manual_shell() {
                            tool.id = format!("manual-{session}-{turn}");
                        }
                    }
                } else if let Some(Block::User { media: shown, .. }) = self.blocks.get_mut(at) {
                    if shown.is_empty() {
                        *shown = media;
                    }
                }
                let steer = queued.steers.remove(k);
                if let Some(id) = steer.pending_id {
                    self.shown_pending.remove(&id);
                }
                if k == 0 {
                    queued.first_user_block += 1;
                }
                if queued.steers.is_empty() {
                    self.queued_prompt = None;
                }
                return;
            }
        }
        // A manual command this window never queued: its step is drawn from
        // `ToolCall`/`ToolResult`, never as a user chat box.
        if runeengine::session::manual_shell::command(&text).is_some() {
            return;
        }
        // 2. Another window's message: drawn before any queued tail items.
        self.push_block(Block::user_timed(text, Some(time), media));
    }

    /// Push a queued user steer block, keeping all queued steers contiguous even
    /// when background notifications are also pinned at the tail.
    pub(crate) fn push_queued_steer(&mut self, block: Block, steer: QueuedSteer) {
        if let Some(queued) = &mut self.queued_prompt {
            let insert_at = (queued.first_user_block + queued.steers.len()).min(self.blocks.len());
            self.blocks.insert(insert_at, block);
            for qn in &mut self.queued_notifications {
                if qn.block_idx >= insert_at {
                    qn.block_idx += 1;
                }
            }
            queued.steers.push(steer);
        } else {
            let index = self.blocks.len();
            self.blocks.push(block);
            self.queued_prompt = Some(QueuedPrompt {
                steers: vec![steer],
                first_user_block: index,
            });
        }
        self.transcript_dirty = true;
    }

    /// Adopt a pinned background notification when the engine drains it into
    /// `Event::TurnStart { notification: true }`, relocating it to `live_tail_limit()`
    /// if queued user steers sit ahead of it, or drawing it if not yet shown.
    fn adopt_or_draw_notification(&mut self, text: String, time: String) {
        if let Some(pos) = self
            .queued_notifications
            .iter()
            .position(|qn| qn.text == text)
        {
            let qn = self.queued_notifications.remove(pos);
            if let Some(n_pos) = self.notified.iter().position(|shown| shown == &text) {
                self.notified.remove(n_pos);
            }
            let dest = self.live_tail_limit();
            if qn.block_idx > dest && qn.block_idx < self.blocks.len() {
                let block = self.blocks.remove(qn.block_idx);
                if let Some(queued) = &mut self.queued_prompt {
                    if queued.first_user_block > qn.block_idx {
                        queued.first_user_block -= 1;
                    }
                }
                for other in &mut self.queued_notifications {
                    if other.block_idx > qn.block_idx {
                        other.block_idx -= 1;
                    }
                }
                let insert_at = dest.min(self.blocks.len());
                self.blocks.insert(insert_at, block);
                if let Some(queued) = &mut self.queued_prompt {
                    if queued.first_user_block >= insert_at {
                        queued.first_user_block += 1;
                    }
                }
                for other in &mut self.queued_notifications {
                    if other.block_idx >= insert_at {
                        other.block_idx += 1;
                    }
                }
                self.transcript_dirty = true;
            }
            return;
        }
        if let Some(at) = self.notified.iter().position(|shown| shown == &text) {
            self.notified.remove(at);
            return;
        }
        // Drawn means shown for this run, recorded exactly as the live
        // event's own draw records it (owner, 2026-12-09): a wake that
        // reaches the view twice — the engine's tail replayed after a
        // reconnect — then consumes this record instead of drawing a second
        // identical box. The drain that follows still consumes it, so the
        // record never outlives the run (`Event::Done` clears it).
        self.notified.push(text.clone());
        self.push_block(Block::Notification {
            text,
            time: Some(time).filter(|t| !t.is_empty()),
            open: false,
        });
    }

    /// The composer's messages waiting for the running turn, drawn on every
    /// window of the session — as the window that sent them drew them — so all
    /// show the same. A message this window sent is already there and is only
    /// recognised; another window's is drawn where queued messages go.
    pub fn sync_pending(&mut self, pending: &[runeengine::store::composer::PendingPrompt]) {
        let live: std::collections::HashSet<i64> = pending.iter().map(|p| p.id).collect();
        self.shown_pending.retain(|id| live.contains(id));
        for entry in pending {
            if self.shown_pending.contains(&entry.id) {
                continue;
            }
            let own = self.queued_prompt.as_mut().and_then(|queued| {
                queued.steers.iter_mut().find(|steer| {
                    !steer.remote
                        && steer.pending_id.is_none()
                        && steer.manual_shell == entry.manual_shell
                        && steer.text.trim() == entry.text.trim()
                })
            });
            if let Some(steer) = own {
                steer.pending_id = Some(entry.id);
                self.shown_pending.insert(entry.id);
                continue;
            }
            let block = if entry.manual_shell {
                // Another window's queued `!` command: drawn as its own queued
                // step here too, so every window shows the same block (Poin 3).
                let program = runeengine::tools::terminal::shell(
                    &runtime_configuration().text("terminal.shell"),
                );
                let shell = runeengine::shell::ShellInfo::new(&program);
                Block::of(Tool::queued_manual(&entry.text, Some(shell)))
            } else {
                Block::user_timed(
                    entry.text.clone(),
                    Some(term::now_hm()),
                    entry.media.clone(),
                )
            };
            let steer = QueuedSteer {
                text: entry.text.clone(),
                remote: true,
                pending_id: Some(entry.id),
                manual_shell: entry.manual_shell,
            };
            self.push_queued_steer(block, steer);
            self.shown_pending.insert(entry.id);
        }
    }

    pub fn push_block(&mut self, block: Block) {
        // A `!` waiting in the queue runs after this turn's work, so anything
        // new lands in front of it and the transcript reads in the engine's
        // order (owner, 2026-12-10): the queued command trails the steps that
        // precede it instead of freezing at the position it was typed at. A
        // user message is not this turn's work and keeps its place.
        let manual = (!matches!(block, Block::User { .. }))
            .then(|| self.queued_manual_index())
            .flatten();
        let limit = self.live_tail_limit();
        let at = manual.unwrap_or_else(|| limit.min(self.blocks.len()));
        let shifted = at < self.blocks.len();
        self.blocks.insert(at, block);
        if shifted {
            if let Some(queued) = &mut self.queued_prompt {
                if queued.first_user_block >= at {
                    queued.first_user_block += 1;
                }
            }
            for qn in &mut self.queued_notifications {
                if qn.block_idx >= at {
                    qn.block_idx += 1;
                }
            }
        }
        self.transcript_dirty = true;
    }

    /// Where a queued `!` sits: the block its steer entry names, so new work
    /// can be inserted in front of it (owner, 2026-12-10).
    fn queued_manual_index(&self) -> Option<usize> {
        let queued = self.queued_prompt.as_ref()?;
        let k = queued.steers.iter().position(|steer| steer.manual_shell)?;
        Some((queued.first_user_block + k).min(self.blocks.len()))
    }

    fn tool_by_id(&mut self, id: &str) -> Option<&mut Tool> {
        self.blocks
            .iter_mut()
            .rev()
            .find_map(|b| b.tool_mut().filter(|t| t.id == id))
    }

    /// Follow `rune.toml` when it changed on disk — by this window, another
    /// one, or the owner's editor. Takes the handle it reads from, so a test can
    /// give it a home of its own; `true` when the screen has to be redrawn.
    ///
    /// A window that dies here dies with every other window of the session
    /// (they all see the same file change at once), so nothing in this function
    /// may panic: a key it reads is checked against the schema by a test
    /// (`every_literal_key_the_code_reads_is_a_field_of_the_right_kind`).
    pub(crate) fn reload_configuration(
        &mut self,
        config: &runeengine::settings::configuration::Shared,
    ) -> bool {
        let mut changed = false;
        // By generation, not by this call's own reload: the shared handle also
        // follows the file on its own, and a change one read took in first is
        // still this window's to show (owner, 2026-10-14).
        let _ = config.reload_if_changed();
        let generation = config.generation();
        if generation != self.config_generation {
            self.config_generation = generation;
            self.pending_provider_refresh = true;
            // `ui.color`: the depth is resolved once and cached; a choice saved
            // anywhere is a new depth here, and every cached ink with it.
            let depth = ansi::depth();
            ansi::invalidate_depth();
            if ansi::depth() != depth {
                changed = true;
                self.transcript_cache = None;
                self.transcript_dirty = true;
                self.resync = true;
            }
            let mouse = config.flag("ui.mouse");
            if self.mouse != mouse {
                self.mouse = mouse;
                self.mouse_dirty = true;
                changed = true;
            }
            if !self.preferences.has_deferred_config("ui.theme") {
                if let Some(mode) = theme::ThemeMode::parse(&config.text("ui.theme")) {
                    if self.theme != mode {
                        self.theme = mode;
                        theme::set_theme(mode);
                        changed = true;
                        self.transcript_cache = None;
                        self.transcript_dirty = true;
                        self.resync = true;
                    }
                }
            }
            if !self.preferences.has_deferred_config("ui.sidebar") {
                let sidebar = config.flag("ui.sidebar");
                if self.sidebar != sidebar {
                    self.sidebar = sidebar;
                    changed = true;
                    self.transcript_dirty = true;
                    self.resync = true;
                }
            }
        }
        // What the configuration was misread as, if anything: a bug in this
        // build, said once in /logs rather than guessed at silently.
        for line in runeengine::settings::configuration::take_misuse() {
            self.log(runeengine::proto::LogEntry {
                at: runeengine::store::now_ms(),
                level: runeengine::proto::LogLevel::Warn,
                source: "config".into(),
                code: "config_key".into(),
                message: format!("Rune read a configuration setting wrongly: {line}."),
                turn: None,
                detail: None,
            });
            changed = true;
        }
        changed
    }

    fn tick(&mut self) -> bool {
        let now = Instant::now();
        let active_slow_scroll = !self.terminal_keeps_up
            && self.panel == Panel::None
            && self
                .last_wheel_at
                .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_millis(120));
        let glided = self.glide_step();
        let before = self.frame;
        self.frame = self.frame.wrapping_add(1);
        let mut changed = glided
            || self.tick_transition(now)
            || (!active_slow_scroll
                && (self.working()
                    || self.transition.is_some()
                    || (self.panel == Panel::Settings && self.preferences.pending.is_some()))
                && (before / 6 != self.frame / 6 || before / 38 != self.frame / 38));
        if self.sidebar && !active_slow_scroll && (before / 60 != self.frame / 60) {
            changed = true;
        }
        if self.panel == Panel::Shells {
            if self.running_shells > 0 && (before / 10 != self.frame / 10) {
                changed = true;
            }
            if self.frame.is_multiple_of(3) {
                self.shells_refresh_due = true;
            }
        }
        if self.panel == Panel::SubAgents
            && self
                .sub_agents
                .iter()
                .any(|sa| matches!(sa.status.as_str(), "running" | "waiting_permission"))
            && (before / 10 != self.frame / 10)
        {
            changed = true;
        }
        if self.panel == Panel::Drafts && self.frame.is_multiple_of(5) {
            self.drafts_refresh_due = true;
        }
        if self.panel == Panel::None
            && !active_slow_scroll
            && self
                .transcript_cache
                .as_ref()
                .is_some_and(draw::Transcript::head_pending)
        {
            changed = true;
        }
        if !active_slow_scroll && self.frame.is_multiple_of(6) {
            changed |= self.reload_configuration(runtime_configuration());
        }
        if !active_slow_scroll
            && self.frame.is_multiple_of(3)
            && self.composer_visible()
            && self.palette_cache_stale()
        {
            changed = true;
        }
        changed |= self.preferences.expire_notice(now);
        changed |= undo::tick(self, now);
        changed |= rewind::tick(self, now);
        if !active_slow_scroll {
            for tool in self.blocks.iter_mut().filter_map(Block::tool_mut) {
                changed |= tool.advance_counters(now);
            }
            if self.busy && changed {
                self.transcript_dirty = true;
            }
            // A thinking's count climbing to Anthropic's report goes on climbing
            // after the turn ended, until it is there.
            if self.chase_thinking(now) {
                changed = true;
                self.transcript_dirty = true;
            }
        }

        changed |= self.tick_footer(now);

        if let Some(at) = self.quit_armed_at {
            if now.duration_since(at) >= runtime_configuration().duration("ui.quit_lifetime") {
                self.quit_armed = false;
                self.quit_armed_at = None;
                changed = true;
            }
        }

        if let Some(at) = self.stop_armed_at {
            if now.duration_since(at) >= runtime_configuration().duration("ui.stop_lifetime") {
                self.stop_armed = false;
                self.stop_armed_at = None;
                changed = true;
            }
        }

        if let Some(q) = &mut self.questions {
            if let Some(at) = q.esc_armed_at {
                if now.duration_since(at) >= runtime_configuration().duration("ui.stop_lifetime") {
                    q.esc_armed = false;
                    q.esc_armed_at = None;
                    changed = true;
                }
            }
        }

        if self.panel == Panel::Settings {
            if let Some(e) = self.preferences.editor.as_mut() {
                if let Some(at) = e.confirm_apply_at {
                    if now.duration_since(at) >= std::time::Duration::from_secs(3) {
                        e.confirm_apply_at = None;
                        changed = true;
                    } else if before / 15 != self.frame / 15 {
                        changed = true;
                    }
                }
            }
        }

        changed
    }

    pub fn begin_transition(&mut self, label: impl Into<String>, min_dwell: Duration) {
        let now = Instant::now();
        self.transition = Some(Transition {
            label: label.into(),
            started: now,
            show_after: Duration::ZERO,
            min_until: Some(now + min_dwell),
            ready_view: None,
            done: false,
            is_panel: false,
            was_drawn: false,
        });
        self.transcript_dirty = true;
    }

    /// The label of the session-list load (`/session`). The guards around it
    /// never mistake a full-screen transition begun elsewhere — an update, a
    /// reconnect — for this one, and never end one by mistake.
    const SESSIONS_LOADING: &str = "Loading sessions…";

    /// End the session-list load's own indicator if that is what is on
    /// screen. A transition begun elsewhere is left alone.
    fn end_sessions_loading(&mut self) {
        if self
            .transition
            .as_ref()
            .is_some_and(|t| t.label == Self::SESSIONS_LOADING)
        {
            self.transition = None;
            self.transcript_dirty = true;
        }
    }

    pub fn begin_panel_loading(&mut self, label: impl Into<String>) {
        let now = Instant::now();
        self.transition = Some(Transition {
            label: label.into(),
            started: now,
            // The spinner is on from millisecond zero: a real wait shows it
            // immediately, and a response that beats it never draws one
            // (Poin 4).
            show_after: Duration::ZERO,
            min_until: None,
            ready_view: None,
            done: false,
            is_panel: true,
            was_drawn: false,
        });
    }

    pub fn finish_panel_loading(&mut self) {
        let now = Instant::now();
        let clear_now = match self.transition.as_mut() {
            Some(t) if t.is_panel => {
                if !t.visible_at(now) {
                    true
                } else {
                    t.done = true;
                    // Short dwell: an instant response must not feel held back
                    // by the spinner it beat (Poin 4).
                    t.min_until.get_or_insert_with(|| {
                        t.started + t.show_after + Duration::from_millis(80)
                    });
                    t.min_until.is_none_or(|u| now >= u)
                }
            }
            _ => false,
        };
        if clear_now {
            self.transition = None;
            self.transcript_dirty = true;
        }
    }

    pub fn active_loading_label(&self) -> Option<&str> {
        let t = self.transition.as_ref()?;
        t.visible_at(Instant::now()).then_some(t.label.as_str())
    }

    fn tick_transition(&mut self, now: Instant) -> bool {
        let Some(t) = self.transition.as_mut() else {
            return false;
        };
        let now_visible = t.visible_at(now);
        if t.is_panel && now_visible && t.min_until.is_none() {
            t.min_until = Some(now + Duration::from_millis(80));
        }
        if t.done && t.min_until.is_none_or(|until| now >= until) {
            let ready = t.ready_view.take();
            self.transition = None;
            if let Some(view) = ready {
                self.apply_view(&view);
            }
            self.transcript_dirty = true;
            return true;
        }
        if now_visible && !t.was_drawn {
            t.was_drawn = true;
            return true;
        }
        false
    }

    pub fn effective_wheel_multiplier(&self, mods: input::Modifiers) -> usize {
        if self.fast_scroll {
            FAST_WHEEL
        } else {
            mods.wheel_multiplier()
        }
    }

    pub fn toggle_fast_scroll(&mut self) {
        self.fast_scroll = !self.fast_scroll;
        if let Some(picker) = self.session_picker.as_mut() {
            picker.fast_scroll = self.fast_scroll;
        }
        let cfg = runtime_configuration().snapshot();
        let chord = shortcuts::active_chord("toggle_fast_scroll", &cfg);
        if self.fast_scroll {
            self.note(format!(
                "Fast scroll on ({FAST_WHEEL}x wheel speed) · {chord} to disable"
            ));
        } else {
            self.note("Fast scroll off (normal wheel speed)");
        }
    }

    /// One notch of the wheel over the transcript.
    ///
    /// A notch moves `ui.scroll_lines` rows, however fast the notches come:
    /// the owner asked for a fixed distance (2026-10-09), and a spin that
    /// grew on its own read as the page running away. With
    /// `ui.scroll_smooth` the rows are not jumped but owed: [`Glide`] holds the
    /// distance and every tick pays a share of it, so the page eases to where
    /// the wheel pointed — the first share is paid at once, so the reply to the
    /// hand is not a frame late. On a terminal too slow to show the glide as
    /// motion ([`App::terminal_keeps_up`]) the rows are jumped all the same.
    #[cfg(test)]
    pub fn wheel_scroll(&mut self, up: bool) {
        self.wheel_scroll_at(up, false);
    }

    /// A notch with Ctrl or Alt held: the same notch, [`FAST_WHEEL`] times as
    /// far.
    ///
    /// Only the distance changes, through the same door a plain notch uses:
    /// the glide still pays a third of what is owed a frame and the frames
    /// still wait for the terminal (`Screen::AHEAD`), so a fast notch is a
    /// longer glide, never a new kind of motion — and a terminal that cannot
    /// show a glide still jumps.
    pub fn wheel_scroll_at(&mut self, up: bool, fast: bool) {
        let config = runtime_configuration();
        let base = config.number("ui.scroll_lines") as usize;
        let rows = if fast { base * FAST_WHEEL } else { base };
        if !config.flag("ui.scroll_smooth") || !self.terminal_keeps_up {
            self.glide = None;
            self.scroll_by(up, rows);
            return;
        }
        let max = self.scroll_limit() as isize;
        let owed = self.glide.map_or(0, |g| g.owed);
        // Toward the top the page owes `+`, toward the live end `-`.
        let wanted = owed + if up { rows as isize } else { -(rows as isize) };
        // Never owe a place past either end: the rest would be a glide that
        // runs into the wall and shows nothing.
        let wanted = wanted.clamp(-(self.scroll as isize), (max - self.scroll as isize).max(0));
        self.glide = Some(Glide { owed: wanted });
        self.glide_step();
    }

    /// How far up the transcript goes, as the last frame measured it. Before
    /// any frame there is no measure, and the renderer is left to clamp.
    fn scroll_limit(&self) -> usize {
        if self.drawn_viewport == 0 {
            usize::MAX / 4
        } else {
            self.drawn_rows.saturating_sub(self.drawn_viewport)
        }
    }

    /// Pay one share of what the wheel owes the page. Returns whether the page
    /// moved. The share is a third of the distance (at least a row), which is
    /// what makes the end of a long gesture ease out rather than stop dead.
    pub fn glide_step(&mut self) -> bool {
        let max = self.scroll_limit();
        let Some(glide) = self.glide.as_mut() else {
            return false;
        };
        if glide.owed == 0 {
            self.glide = None;
            return false;
        }
        let step = (glide.owed.abs() / 3).max(1) * glide.owed.signum();
        glide.owed -= step;
        let moved = (self.scroll as isize + step).clamp(0, max as isize) as usize;
        let changed = moved != self.scroll;
        if moved == 0 || moved == max {
            // At an end the rest is not owed to anyone.
            glide.owed = 0;
        }
        if glide.owed == 0 {
            self.glide = None;
        }
        self.scroll = moved;
        self.scroll_anchor = None;
        changed
    }

    /// Back to the newest row of the conversation, followed from there on:
    /// Ctrl+↓, or a click on the hint that names it.
    pub fn jump_to_latest(&mut self) {
        self.glide = None;
        self.scroll = 0;
        self.scroll_anchor = None;
    }

    /// Jump the active reader/draft panel to its latest/bottom row without
    /// touching the hidden transcript scroll.
    pub fn jump_panel_to_latest(&mut self) {
        self.glide = None;
        self.panel_view.jump_to_latest();
    }

    /// Move through transcript history and invalidate the content anchor so the
    /// next frame treats this as an intentional user move. Zero means follow.
    pub fn scroll_by(&mut self, up: bool, rows: usize) {
        self.glide = None;
        self.scroll = if up {
            self.scroll.saturating_add(rows)
        } else {
            self.scroll.saturating_sub(rows)
        };
        self.scroll_anchor = None;
    }

    /// Move through the plan inside the side panel.
    ///
    /// `max` is how far the plan can be scrolled at all, which the renderer
    /// knows and this does not: whether the plan is taller than the panel
    /// depends on the terminal and on how the items wrap. Clamping here means
    /// a plan that shortens — an item removed — cannot leave the panel showing
    /// empty rows below the last one.
    ///
    /// # `up` moves the window toward the top
    ///
    /// [`plan_scroll`](App::plan_scroll) counts rows dropped from the **top**,
    /// unlike [`scroll`](App::scroll), which counts rows raised from the
    /// bottom. So scrolling up *subtracts* here, and a reader pressing up at
    /// the live end lands on the newest rows first — which is the row they
    /// were already on. Getting this backwards is not a small slip: the panel
    /// refuses to reach its own first item.
    ///
    /// The anchor is dropped on a deliberate move, exactly as the transcript's
    /// is: the reader has chosen a new place, and the next frame should honour
    /// that rather than pull them back to the one they just left.
    pub fn plan_scroll_by(&mut self, up: bool, rows: usize, max: usize) {
        // Clamp the starting position first: `plan()` parks a following panel
        // at `usize::MAX`, and `MAX - rows` would still be past the end — one
        // wheel up from the live end has to land on `max - rows`, not stay at
        // the tail (Poin 12).
        let cur = self.plan_scroll.min(max);
        self.plan_scroll = if up {
            cur.saturating_sub(rows)
        } else {
            cur.saturating_add(rows)
        }
        .min(max);
        self.plan_anchor = None;
    }
    /// Put the plan back at its live end, and follow it there.
    ///
    /// Called wherever the plan is replaced rather than merely worked on: a new
    /// turn, a restored session, `/new`. `usize::MAX` parks the window past the
    /// end of any list, which the renderer reads as "follow the newest rows" —
    /// so a fresh plan opens at the work in progress rather than at the top of
    /// a list that has not been started.
    pub fn reset_plan_scroll(&mut self) {
        self.plan_scroll = usize::MAX;
        self.plan_anchor = None;
    }

    // ─── Events ──────────────────────────────────────────────────────────────

    pub fn on_event(&mut self, event: Event) {
        self.apply_event(event);
        self.recount();
    }

    /// The two counts the side panel shows, taken from what is on the screen —
    /// one definition for a window that watched and one that joined: a step is
    /// a tool call, a turn is a message that opened one.
    fn recount(&mut self) {
        self.steps = self
            .blocks
            .iter()
            .filter(|b| matches!(b, Block::Tool(_)))
            .count();
        // A message waiting for the running turn has not opened one yet. A
        // queued manual shell is drawn as its own `Block::Tool` (Poin 3) and
        // its steer cancels it out here, so the pair counts as neither a turn
        // nor a minus one while the tool sits in `ToolState::Queued`.
        let waiting = self.queued_prompt.as_ref().map_or(0, |q| q.steers.len());
        self.turns = self
            .blocks
            .iter()
            .filter(|b| match b {
                Block::User { .. } | Block::Notification { .. } => true,
                Block::Tool(t) => t.is_manual_shell(),
                _ => false,
            })
            .count()
            .saturating_sub(waiting);
    }

    fn apply_event(&mut self, event: Event) {
        // One gate for the whole stream. The engine's event channel is global —
        // one engine serves many sessions, and the session IPC host forwards the
        // stream to every connected window — so an event naming another session
        // is that session's state arriving here: its mode, its plan, its file
        // tallies, its counters, its status line. Applying any of it made this
        // screen show a mixture of two conversations, which is what a `/new` (or
        // a second window) made visible the moment any other session moved.
        // The mcp_input/questions branches above are ack-correlated state of
        // *this* screen's own request and answer nothing about another session.
        if let Some(owner) = event.session() {
            if Some(owner) != self.session {
                return;
            }
        }
        // Unwrap SubAgentEvent when viewing that sub-agent; ignore otherwise.
        let event = match event {
            Event::SubAgentEvent {
                sub_agent_id,
                event: inner,
                ..
            } => {
                if self.viewing_sub_agent.as_deref() == Some(sub_agent_id.as_str()) {
                    *inner
                } else {
                    return;
                }
            }
            other => {
                if let Some(sa_id) = self.viewing_sub_agent.clone() {
                    match &other {
                        Event::Ack { .. }
                        | Event::Ready { .. }
                        | Event::HostUpgrading { .. }
                        | Event::Upgrading => other,
                        Event::SubAgents { agents, .. } => {
                            if let Some(meta) = agents.iter().find(|a| a.id == sa_id).cloned() {
                                self.mode = meta.mode.clone();
                                if let Some((prov, mdl)) = meta.model.split_once(':') {
                                    self.settings["provider"] = serde_json::json!(prov);
                                    self.settings["model"] = serde_json::json!(mdl);
                                }
                                self.viewing_sub_agent_meta = Some(meta);
                            }
                            self.sub_agents = agents.clone();
                            self.transcript_dirty = true;
                            return;
                        }
                        Event::PermissionRequest { .. } => {
                            self.parent_needs_input = Some(
                                "Orchestrator needs permission approval — press Esc to return"
                                    .into(),
                            );
                            self.transcript_dirty = true;
                            return;
                        }
                        Event::QuestionsRequest { .. } => {
                            self.parent_needs_input =
                                Some("Orchestrator asked a question — press Esc to return".into());
                            self.transcript_dirty = true;
                            return;
                        }
                        Event::PermissionResolved { .. } | Event::QuestionsResolved { .. } => {
                            self.parent_needs_input = None;
                            self.transcript_dirty = true;
                            return;
                        }
                        _ => return,
                    }
                } else {
                    other
                }
            }
        };
        // Asked for the session's view and not given it yet: this event is
        // before the answer in the stream, so it is inside the answer.
        if self.awaiting_view
            && !matches!(
                event,
                Event::Ack { .. }
                    | Event::HostUpgrading { .. }
                    | Event::Upgrading
                    | Event::Ready { .. }
            )
        {
            return;
        }
        self.transcript_dirty = true;
        if let Event::Ack { id, ok, error, .. } = &event {
            if let Some(form) = self.mcp_input.as_mut().filter(|f| f.sending == Some(*id)) {
                if !ok {
                    form.sending = None;
                    form.error = error.clone();
                }
                return;
            }
            if let Some(state) = self
                .questions
                .as_mut()
                .filter(|state| state.sending == Some(*id))
            {
                if !ok {
                    state.sending = None;
                    state.error = Some(
                        error
                            .clone()
                            .unwrap_or_else(|| "Could not submit answers".into()),
                    );
                }
                return;
            }
        }
        match event {
            Event::Composer {
                request, composer, ..
            } => {
                self.sync_pending(&composer.pending);
                self.composer_event(request, *composer);
            }
            Event::McpInputRequest {
                req,
                server_id,
                request,
                ..
            } => {
                self.mcp_input = Some(mcp_input::Form::new(req, server_id, request));
                self.label = "Waiting on you".into();
            }
            Event::McpInputResolved { req, .. } => {
                if self.mcp_input.as_ref().is_some_and(|f| f.req == req) {
                    self.mcp_input = None;
                    self.resume_asking_tools();
                }
            }
            Event::QuestionsRequest {
                req, id, questions, ..
            } => {
                self.questions = Some(questions::State::new(req, questions));
                self.label = "Waiting on you".into();
                if let Some(tool) = self
                    .blocks
                    .iter_mut()
                    .rev()
                    .filter_map(Block::tool_mut)
                    .find(|tool| tool.id == id)
                {
                    tool.state = ToolState::Asking;
                }
            }
            Event::QuestionsResolved { req, .. } => {
                if self
                    .questions
                    .as_ref()
                    .is_some_and(|state| state.req == req)
                {
                    self.questions = None;
                }
                self.resume_asking_tools();
            }
            // A background task ended while the session was busy: shown now,
            // where it happened; the model reads it with its next request, and
            // that `turn_start` draws nothing new (`notified`).
            Event::Notification { text, at, .. } => {
                if self.notified.iter().any(|shown| shown == &text) {
                    // Already shown — drawn from the stored conversation when
                    // the view was rebuilt, or by an earlier delivery. The
                    // `turn_start` that drains it consumes the same `notified`
                    // entry, so drawing here would duplicate the block.
                } else {
                    let time = if at > 0 {
                        term::epoch_hm(at)
                    } else {
                        term::now_hm()
                    };
                    self.notified.push(text.clone());
                    let block_idx = self.blocks.len();
                    self.blocks.push(Block::Notification {
                        text: text.clone(),
                        time: Some(time).filter(|t| !t.is_empty()),
                        open: false,
                    });
                    self.queued_notifications
                        .push(QueuedNotification { text, block_idx });
                    self.transcript_dirty = true;
                }
            }
            // A queued notification was withdrawn before the model read it
            // (`sub_agent_status` reported the worker directly): remove its
            // pinned block so it neither lingers below later steps nor keeps
            // `live_tail_limit()` above it.
            Event::NotificationWithdrawn { text, .. } => {
                if let Some(pos) = self
                    .queued_notifications
                    .iter()
                    .position(|qn| qn.text == text)
                {
                    let qn = self.queued_notifications.remove(pos);
                    let idx = qn.block_idx;
                    if idx < self.blocks.len()
                        && matches!(&self.blocks[idx], Block::Notification { text: shown, .. } if shown == &text)
                    {
                        self.blocks.remove(idx);
                        if let Some(queued) = &mut self.queued_prompt {
                            if queued.first_user_block > idx {
                                queued.first_user_block -= 1;
                            }
                        }
                        for other in &mut self.queued_notifications {
                            if other.block_idx > idx {
                                other.block_idx -= 1;
                            }
                        }
                        self.transcript_dirty = true;
                    }
                }
                if let Some(at) = self.notified.iter().position(|shown| shown == &text) {
                    self.notified.remove(at);
                }
            }
            // What Rune told the model behind the conversation draws nothing,
            // except user-triggered skill activations and MCP prompts (matching
            // replay above).
            Event::Context { kind, note, .. } => {
                if kind == "mcp_prompt" {
                    self.push_block(Block::Notice {
                        text: format!("Prompt from MCP server {note} added to the conversation."),
                        bad: false,
                    });
                }
                // The engine told the model the skill list changed: pull the
                // fresh catalogue so mentions paint blue only for names that
                // still resolve.
                if kind == "context_update" && note.to_lowercase().contains("skill list") {
                    self.skill_catalog_refresh_due = true;
                }
            }
            Event::TurnStart {
                session,
                turn,
                text,
                notification,
                media,
                at,
                ..
            } => {
                self.set_retry_status(None);
                self.busy = true;
                self.active_turn = turn;
                let now = runeengine::store::now_ms();
                let was_idle = self.turn_started.is_none();
                if was_idle {
                    self.turn_tok_in = 0;
                    self.turn_tok_out = 0;
                    self.turn_steps = 0;
                }
                // The engine's clock, so a window that joins late counts from
                // the same moment as the one that was here.
                self.turn_started
                    .get_or_insert_with(|| Self::instant_at(at));
                if self.started_at == 0 {
                    self.started_at = if at > 0 { at } else { now };
                }
                if self.run_started_at == 0 {
                    self.run_started_at = if at > 0 { at } else { now };
                }
                self.label.clear();
                let time = if at > 0 {
                    term::epoch_hm(at)
                } else {
                    term::now_hm()
                };

                let matches_queued = !notification
                    && text.as_ref().is_some_and(|t| {
                        self.queued_prompt.as_ref().is_some_and(|q| {
                            q.steers.iter().any(|steer| steer.text.trim() == t.trim())
                        })
                    });
                if matches_queued {
                    if let Some(t) = text {
                        self.adopt_or_draw_user(session, turn, t, media, time);
                    }
                } else if let (Some(t), true) = (&text, notification) {
                    // Process notification adoption before the `turn <= stored_turn`
                    // guard because in-turn notifications share the active turn number.
                    self.adopt_or_draw_notification(t.clone(), time);
                } else if turn <= self.stored_turn {
                    // Already drawn from the stored conversation (see
                    // `stored_turn`): the turn starts, its message is on screen.
                } else if let Some(t) = text {
                    self.adopt_or_draw_user(session, turn, t, media, time);
                }
                if was_idle {
                    self.turn_start_block = self.blocks.len();
                }
            }
            Event::Text { delta, .. } => {
                self.set_retry_status(None);
                self.thinking_ended();
                self.append_text(&delta);
                self.label = "Writing".into();
            }
            Event::ThinkingTokens { tokens, .. } => self.count_thinking(tokens),
            Event::Thinking { delta, .. } => {
                self.set_retry_status(None);
                // A second thinking the stream opens without text in the same
                // round is the one already shown: Anthropic counts the
                // message's thinking whole.
                if delta.is_empty() && self.round_thinking().is_some() {
                    return;
                }
                let round = Some(self.round);
                if self.label.is_empty() {
                    self.label = "Thinking".into();
                }
                let limit = self.live_tail_limit();
                if limit < self.blocks.len() {
                    if let Some(at) = self.blocks[..limit]
                        .iter()
                        .position(|b| matches!(b, Block::Thinking { round: r, .. } if *r == round))
                    {
                        if let Block::Thinking { text, .. } = &mut self.blocks[at] {
                            text.push_str(&delta);
                            self.transcript_dirty = true;
                            return;
                        }
                    }
                    self.push_block(Block::Thinking {
                        text: delta,
                        open: false,
                        tokens: None,
                        chase: None,
                        round,
                    });
                    return;
                }
                // A delta is new text, always: appended verbatim, never compared
                // with what is shown — one that happens to equal the tail ("\n",
                // ".", a repeated word) is real. All thinking within one round
                // coalesces into this round's thinking block, even if a micro text
                // delta arrived interleaved before reasoning fully settled.
                if let Some(at) = self.round_thinking() {
                    if let Block::Thinking { text, .. } = &mut self.blocks[at] {
                        text.push_str(&delta);
                        self.transcript_dirty = true;
                        return;
                    }
                }
                self.push_block(Block::Thinking {
                    text: delta,
                    open: false,
                    tokens: None,
                    chase: None,
                    round,
                });
            }
            Event::ToolArgs {
                id,
                name,
                delta,
                shell,
                ..
            } => {
                self.set_retry_status(None);
                self.thinking_ended();
                self.label = steps::label(&name).to_string();
                let ready_to_show = |tool: &Tool| -> bool {
                    if steps::is_terminal(tool) {
                        !steps::commands(tool).is_empty()
                    } else if matches!(
                        tool.name.as_str(),
                        "create_file" | "patch_file" | "inspect_file"
                    ) {
                        tool.progress.path.is_some()
                            || tool.progress.added > 0
                            || tool.progress.removed > 0
                    } else {
                        !tool.action.trim().is_empty() || !tool.raw.trim().is_empty()
                    }
                };
                match self.tool_by_id(&id) {
                    Some(tool) => {
                        if shell.is_some() {
                            tool.shell = shell;
                        }
                        tool.absorb(&delta);
                        if ready_to_show(tool) {
                            tool.hidden = false;
                        }
                    }
                    None => {
                        let mut tool = Tool::new(id, name, String::new());
                        tool.shell = shell;
                        tool.absorb(&delta);
                        tool.hidden = !ready_to_show(&tool);
                        self.push_block(Block::of(tool));
                    }
                }
            }
            Event::ToolCall {
                id,
                name,
                action,
                args,
                at,
                ..
            } => {
                self.set_retry_status(None);
                self.thinking_ended();
                self.label = steps::label(&name).to_string();
                match self.tool_by_id(&id) {
                    Some(tool) => {
                        tool.hidden = false;
                        tool.action = action;
                        tool.settle(&args);
                        // The engine's clock: the timer reads the same in every window.
                        if !tool.state.finished() {
                            tool.started = Some(Self::instant_at(at));
                        }
                    }
                    None => {
                        let mut tool = Tool::new(id, name, action);
                        tool.settle(&args);
                        tool.started = Some(Self::instant_at(at));
                        self.push_block(Block::of(tool));
                    }
                }
            }
            Event::ToolShell { id, shell, .. } => {
                if let Some(tool) = self.tool_by_id(&id) {
                    tool.shell = Some(shell);
                }
                self.transcript_dirty = true;
            }
            Event::ToolOutput {
                id,
                chunk,
                rows,
                cols,
                ..
            } => {
                if let Some(tool) = self.tool_by_id(&id) {
                    tool.absorb_output(&chunk, rows, cols);
                }
            }
            Event::ToolResult {
                id,
                ok,
                summary,
                content,
                detail,
                at,
                ..
            } => {
                if let Some(tool) = self.tool_by_id(&id) {
                    // The engine's own word, not a phrase in the summary: the
                    // phrase this once matched was never produced, so a
                    // background launch never said it was one (audit D10).
                    tool.state = if detail.as_ref().and_then(|d| d["status"].as_str())
                        == Some("backgrounded")
                    {
                        ToolState::Backgrounded
                    } else if ok {
                        ToolState::Ok
                    } else if detail.as_ref().and_then(|d| d["status"].as_str())
                        == Some("cancelled")
                        || summary.contains("stopped by the user")
                    {
                        ToolState::Stopped
                    } else {
                        ToolState::Failed
                    };
                    tool.summary = summary;
                    tool.content = content;
                    if let Some(shell) = detail
                        .as_ref()
                        .and_then(|detail| serde_json::from_value(detail["shell"].clone()).ok())
                    {
                        tool.shell = Some(shell);
                    }
                    tool.detail = detail;
                    tool.ended = Some(Self::instant_at(at));
                    tool.ask = None;
                    tool.trimmed_lines = 0;
                    tool.terminal = None;
                }
                // The tool is over: the footer must not go on saying what it was.
                self.label.clear();
            }
            Event::PermissionRequest {
                req,
                preview,
                remember_as,
                reach,
                local_services,
                full_access,
                action,
                reason,
                ..
            } => {
                let ask = blocks::Ask {
                    req,
                    preview,
                    remember_as,
                    reach,
                    local_services,
                    full_access,
                    action,
                    reason,
                };
                // Every question starts on its first answer. Carrying the last
                // one over would mean a card that opens on "Always allow"
                // because the previous card happened to end there.
                self.ask_choice = 0;
                self.pending = Some(ask.clone());
                // Not the tool's name. The card below says what is being asked
                // in the model's own words, and naming the registry entry here
                // was the one place an identifier still reached the screen.
                self.label = "Waiting on you".into();
                if let Some(t) = self.blocks.iter_mut().rev().find_map(|b| b.tool_mut()) {
                    t.state = ToolState::Asking;
                    t.ask = Some(ask);
                }
            }
            Event::PermissionResolved { .. } => {
                self.pending = None;
                self.resume_asking_tools();
            }
            Event::Tasks { tasks, .. } => {
                self.tasks = tasks
                    .iter()
                    .map(|t| serde_json::to_value(t).unwrap_or(Value::Null))
                    .collect();
            }
            Event::AuxiliaryUsage {
                input,
                output,
                cached,
                ..
            } => {
                self.tok_in += input;
                self.tok_out += output;
                self.cache_in += cached;
                self.input_tokens += input;
                self.output_tokens += output;
                self.cached_tokens += cached;
            }
            // What it cost is the engine's [`Event::Spend`], sent right after:
            // a request priced later, when its model's price is filled in,
            // is a total only the store can work out.
            Event::Usage {
                input,
                output,
                cached,
                details,
                ..
            } => {
                self.close_round();
                if details.input_known || details.native.is_null() && input > 0 {
                    self.context_used = input;
                }
                self.tok_in += input;
                self.tok_out += output;
                self.cache_in += cached;
                self.turn_tok_in += input;
                self.turn_tok_out += output;
                self.input_tokens += input;
                self.output_tokens += output;
                self.cached_tokens += cached;
            }
            Event::Spend {
                spend,
                priced,
                unpriced,
                unpriced_models,
                unpriced_model_counts,
                ..
            } => {
                self.cost = spend;
                self.priced_calls = priced;
                self.unpriced_calls = unpriced;
                self.unpriced_models = unpriced_models;
                self.unpriced_model_counts = unpriced_model_counts;
                self.check_spend();
            }
            Event::Completion { .. } => {}
            Event::Retrying {
                attempt,
                of,
                wait_ms,
                rotated,
                reason,
                per_key,
                key,
                keys,
                label,
                total,
                ..
            } => {
                // One line, every number labelled. The old one put the wait's
                // seconds and the attempt count in the same sentence with no
                // labels, so 3/6/9 and 2/4/5 read as one jumping series
                // (owner, 2026-11-07).
                let text = retry_line(
                    &reason,
                    RetryCounts {
                        attempt,
                        per_key,
                        key,
                        keys,
                        label: &label,
                        total,
                        of,
                        wait_ms,
                    },
                );
                // A wait and a key change are both said where the person is
                // already looking; a key change also leaves a line in the
                // transcript, because it explains why the same request is
                // suddenly served by another account.
                self.set_retry_status(Some(text.clone()));
                if rotated {
                    self.note(text);
                }
            }
            // Capturing an edit is not a status message or an undo shortcut.
            // The person opens /undo when they want the checkpoint history.
            Event::Checkpoint { .. } => {}
            Event::FileChanges { changes, .. } => {
                // The engine only sends what a round actually settled — every
                // capture was pre-write and every call closed — so this is the
                // session's tally as it stands now, not a forecast.
                self.file_changes = changes
                    .iter()
                    .map(|c| serde_json::to_value(c).unwrap_or(Value::Null))
                    .collect();
            }
            Event::Compacting {
                id,
                active,
                at,
                batch,
                remaining,
                ..
            } => {
                if active {
                    self.compacting = Some(Self::instant_at(at));
                    self.compacting_id = (!id.is_empty()).then_some(id.clone());
                    if batch > 0 {
                        // A batched summary can run for minutes; the count is the
                        // difference between "working" and "hung" (owner,
                        // 2026-11-07).
                        let tag = if id.is_empty() {
                            String::new()
                        } else {
                            format!(" ({id})")
                        };
                        self.set_retry_status(Some(format!(
                            "Compacting{tag} · batch {batch} · {remaining} source{} left",
                            if remaining == 1 { "" } else { "s" }
                        )));
                    }
                } else if id.is_empty()
                    || self.compacting_id.is_none()
                    || self.compacting_id.as_deref() == Some(id.as_str())
                {
                    self.compacting = None;
                    self.compacting_id = None;
                    self.retry_status = None;
                }
            }
            // One thin line where the summary took over; placed at the
            // summarised turn cut so live view matches the engine's wire order
            // (summary before the active turn's prompt and parallel tool calls).
            Event::Compacted {
                id, through_turn, ..
            } => {
                let divider = Block::Divider {
                    text: Self::compaction_divider_text(&id, through_turn),
                };
                let insert_at = if self.busy && through_turn > 0 && through_turn < self.active_turn
                {
                    let mut at = self.turn_start_block.min(self.blocks.len());
                    while at > 0
                        && matches!(
                            self.blocks[at - 1],
                            Block::User { .. } | Block::Notification { .. }
                        )
                    {
                        at -= 1;
                    }
                    at
                } else if let Some(after) = self.blocks.iter().rposition(
                    |b| matches!(b, Block::TurnMetrics { turn, .. } if *turn == through_turn),
                ) {
                    // Idle /compact (or a cut within a finished turn): land right
                    // after that summarised turn's metrics, before every kept turn.
                    after + 1
                } else if self.busy {
                    self.live_tail_limit()
                } else {
                    self.blocks.len()
                };
                if insert_at >= self.blocks.len() {
                    self.push_block(divider);
                } else {
                    self.blocks.insert(insert_at, divider);
                    if insert_at <= self.turn_start_block {
                        self.turn_start_block += 1;
                    }
                    if let Some(queued) = &mut self.queued_prompt {
                        if queued.first_user_block >= insert_at {
                            queued.first_user_block += 1;
                        }
                    }
                    for qn in &mut self.queued_notifications {
                        if qn.block_idx >= insert_at {
                            qn.block_idx += 1;
                        }
                    }
                    self.transcript_dirty = true;
                }
            }
            Event::Done { stop, .. } => {
                // Every notification shown during the run was handed over (or
                // withdrawn, the model having read the whole report) before its
                // `done`.
                self.notified.clear();
                self.retry_status = None;
                self.busy = false;
                let now = Instant::now();
                let now_epoch_ms = runeengine::store::now_ms();
                let duration_ms = self
                    .turn_started
                    .map(|start| now.saturating_duration_since(start).as_millis() as u64)
                    .unwrap_or(0);
                let start_idx = self.turn_start_block.min(self.blocks.len());
                let steps = self.blocks[start_idx..]
                    .iter()
                    .filter(|b| matches!(b, Block::Tool(_)))
                    .count();

                let bg_task = self.blocks[start_idx..].iter().rev().find_map(|b| match b {
                    Block::Tool(t) if t.state == ToolState::Backgrounded => {
                        Some(Self::extract_bg_task_id(t))
                    }
                    _ => None,
                });
                let had_error = self.blocks[start_idx..]
                    .iter()
                    .any(|b| matches!(b, Block::Notice { bad: true, .. }));
                let status = match stop {
                    runeengine::proto::StopReason::End => {
                        if had_error {
                            "failed".to_string()
                        } else if let Some(id) = bg_task {
                            format!("waiting for {id}")
                        } else {
                            "done".to_string()
                        }
                    }
                    runeengine::proto::StopReason::Cancelled => "stopped by user".to_string(),
                    runeengine::proto::StopReason::Refused => "refused".to_string(),
                    runeengine::proto::StopReason::Failed => "failed".to_string(),
                };

                let has_agentic_work = self.turn_tok_in > 0 || self.turn_tok_out > 0;
                if has_agentic_work {
                    let metrics = Block::TurnMetrics {
                        turn: self.active_turn,
                        duration_ms,
                        tok_in: self.turn_tok_in,
                        tok_out: self.turn_tok_out,
                        steps,
                        status,
                        completed_at_ms: now_epoch_ms,
                    };
                    if !matches!(stop, runeengine::proto::StopReason::End)
                        && self.queued_prompt.is_none()
                    {
                        let rel_insert = self.blocks[start_idx..]
                            .iter()
                            .rposition(|b| !matches!(b, Block::User { .. }))
                            .map_or(0, |i| i + 1);
                        let insert_at = start_idx + rel_insert;
                        if insert_at < self.blocks.len() {
                            self.blocks.insert(insert_at, metrics);
                            self.transcript_dirty = true;
                        } else {
                            self.push_block(metrics);
                        }
                    } else {
                        self.push_block(metrics);
                    }
                }
                self.turn_tok_in = 0;
                self.turn_tok_out = 0;
                self.turn_steps = 0;
                self.turn_started = None;
                self.pending = None;
                self.questions = None;
                self.label.clear();
                let now = Instant::now();
                for tool in self.blocks.iter_mut().filter_map(Block::tool_mut) {
                    if !tool.state.finished() {
                        tool.state = if stop == runeengine::proto::StopReason::Cancelled {
                            ToolState::Stopped
                        } else {
                            ToolState::Failed
                        };
                        if tool.ended.is_none() {
                            tool.ended = Some(now);
                        }
                        tool.ask = None;
                        tool.snap_counters();
                    }
                }
                self.stop_armed = false;
                self.stop_armed_at = None;
                match stop {
                    runeengine::proto::StopReason::Refused => {
                        self.note_control("The model declined the request.");
                    }
                    runeengine::proto::StopReason::Cancelled if self.queued_prompt.is_none() => {
                        self.note_control("stopped");
                    }
                    _ => self.clear_status(),
                }
                // How long the session worked is counted by the engine, which adds
                // this run's time to the session before it says `done`: this
                // window adds the same, rounded the same way, and stops its clock.
                if self.run_started_at > 0 {
                    let spent = (runeengine::store::now_ms().saturating_sub(self.run_started_at)
                        + 500)
                        / 1000;
                    self.accumulated_seconds =
                        self.accumulated_seconds.saturating_add(spent.max(0) as u64);
                    self.run_started_at = 0;
                }
            }
            // The attempt that streamed these failed and is being repeated: its
            // partial output goes, so the screen matches what the model will
            // be shown — the repeat streams it again from the start.
            Event::StreamReset { .. } => {
                // What the failed attempt said sits where the stream's blocks
                // go — before any message waiting for the turn, which is drawn
                // after them — so that is where it is taken away from.
                let mut end = self.live_tail_limit();
                while end > 0
                    && match &self.blocks[end - 1] {
                        Block::Text { .. } | Block::Thinking { .. } => true,
                        Block::Tool(tool) => tool.state == ToolState::Writing,
                        _ => false,
                    }
                {
                    self.blocks.remove(end - 1);
                    end -= 1;
                    if let Some(queued) = &mut self.queued_prompt {
                        queued.first_user_block = queued.first_user_block.saturating_sub(1);
                    }
                    for qn in &mut self.queued_notifications {
                        qn.block_idx = qn.block_idx.saturating_sub(1);
                    }
                }
                self.label.clear();
                self.transcript_dirty = true;
            }
            // Consumed by the event source, which starts the reconnect.
            // A window talks to a session host over its socket; `upgrading`
            // belongs to the stdio host (`rune -host`) and never reaches it.
            Event::HostUpgrading { .. } | Event::Upgrading => {}
            // Behind the conversation: kept for the log panel, never drawn into
            // the transcript. A warning or an error is counted in the footer
            // until the panel has been looked at.
            Event::Log { entry, .. } => self.log(entry),
            Event::Error { message, .. } => {
                self.retry_status = None;
                self.clear_status();
                self.push_block(Block::Notice {
                    text: message,
                    bad: true,
                });
                self.busy = false;
                self.pending = None;
                self.questions = None;
                self.label.clear();
                let now = Instant::now();
                for tool in self.blocks.iter_mut().filter_map(Block::tool_mut) {
                    if !tool.state.finished() {
                        tool.state = ToolState::Failed;
                        if tool.ended.is_none() {
                            tool.ended = Some(now);
                        }
                        tool.ask = None;
                        tool.snap_counters();
                    }
                }
            }
            Event::Title { title, .. } => {
                self.title = Some(title);
            }
            Event::Session {
                mode, classifier, ..
            } => {
                self.mode = mode;
                // The engine's own answer about the classifier, whichever
                // window changed the mode.
                if !classifier.is_null() {
                    self.settings["classifier_status"] = classifier;
                }
            }
            Event::Settings { settings, .. } => {
                if self.preferences.pending.is_none()
                    && !self.preferences.has_deferred_apply()
                    && !self.preferences.has_in_flight_apply()
                {
                    self.take_settings(settings);
                    settings::reapply_deferred(self);
                    self.transcript_dirty = true;
                }
            }
            Event::Ack {
                id,
                ok,
                error,
                data,
            } => self.on_ack(id, ok, error, data),
            Event::Ready { version, .. } => {
                self.host_version = version;
            }
            Event::BackgroundTasks { running, tasks, .. } => {
                if self.running_shells != running || self.background_tasks != tasks {
                    self.running_shells = running;
                    self.background_tasks = tasks;
                    self.transcript_dirty = true;
                    if self.panel == Panel::Shells {
                        self.shells_refresh_due = true;
                    }
                }
            }
            Event::SubAgents { agents, .. } => {
                if self.sub_agents != agents {
                    self.sub_agents = agents;
                    self.transcript_dirty = true;
                }
            }
            Event::SubAgentEvent { .. } => {}
            Event::SessionRewound {
                turn, branch_id, ..
            } => {
                self.busy = false;
                self.rewind_armed = None;
                self.stored_turn = self.stored_turn.min(turn);
                self.queued_prompt = None;
                self.queued_notifications.clear();
                self.rewind_turns.retain(|t| t.turn <= turn);
                if self.panel == Panel::Rewind {
                    self.show_panel(Panel::None);
                }
                self.scroll = 0;
                self.scroll_anchor = None;
                self.glide = None;
                // Draw the loading frame before the view reload runs (Poin 4).
                self.begin_transition(format!("Loading Turn {turn}…"), Duration::from_millis(80));
                self.pending_rewind_reload = true;
                self.note(format!(
                    "Rewound to Turn {turn} (pre-rewind state saved in branch {branch_id})."
                ));
                self.transcript_dirty = true;
            }
            Event::SessionBranchChanged {
                branch,
                label,
                active_branch,
                ..
            } => {
                // A rename of a branch while this window stays where it is:
                // refresh the screen without tearing the session down. A real
                // branch switch carries `active_branch` naming the new branch
                // (Poin 5).
                let active = active_branch.as_deref().unwrap_or(branch.as_str());
                if label.is_some() && active == self.active_branch.as_str() {
                    if let Some(label) = label {
                        self.note(format!("Branch {branch} renamed to {label}."));
                    }
                    self.sidebar_cache = None;
                    self.resync = true;
                    self.transcript_dirty = true;
                } else if active != self.active_branch.as_str() {
                    self.active_branch = active.to_string();
                    self.busy = false;
                    self.stored_turn = 0;
                    self.queued_prompt = None;
                    self.queued_notifications.clear();
                    self.composition = composer::State::default();
                    self.saved_orchestrator_composer = None;
                    self.restore_composer_on_view = true;
                    self.input_editor.reset();
                    self.input.clear();
                    self.attached.clear();
                    self.cursor = 0;
                    if matches!(self.panel, Panel::Rewind | Panel::Logs | Panel::Context) {
                        self.show_panel(Panel::None);
                    }
                    self.scroll = 0;
                    self.scroll_anchor = None;
                    self.glide = None;
                    // Frame first: the view reload the event triggers is drawn
                    // under a loading transition (Poin 4).
                    self.begin_transition(
                        format!("Loading session branch {active}…"),
                        Duration::from_millis(80),
                    );
                    self.pending_rewind_reload = true;
                    self.note(format!("Session switched to branch {active}."));
                    self.transcript_dirty = true;
                }
            }
        }
    }

    /// The answer to something the screen asked for.
    fn on_ack(&mut self, id: u64, ok: bool, error: Option<String>, data: Option<Value>) {
        let Some(what) = self.awaiting.remove(&id) else {
            return;
        };
        if matches!(what, Awaiting::DraftSaved | Awaiting::ComposerEdit) {
            self.composer_ack(id, ok, &data.clone().unwrap_or(Value::Null));
            if !ok {
                if let Some(error) = error {
                    self.note(error);
                }
            }
            return;
        }
        if let Awaiting::Preferences(request) = what {
            settings::ack(self, request, ok, error, data);
            return;
        }
        if !ok {
            if matches!(what, Awaiting::Sessions) {
                // Only the session list's own indicator ends here.
                self.end_sessions_loading();
            } else if matches!(what, Awaiting::View) {
                // A View flow owns the non-panel transition on screen; its
                // failure ends that flow's indicator.
                self.transition = None;
            } else if matches!(
                what,
                Awaiting::Logs
                    | Awaiting::Context
                    | Awaiting::Shells
                    | Awaiting::SubAgents
                    | Awaiting::RewindPreview
                    | Awaiting::UndoFiles { .. }
                    | Awaiting::UndoDiff { .. }
                    | Awaiting::Capabilities
                    | Awaiting::DraftOpened
            ) && self.transition.as_ref().is_some_and(|t| t.is_panel)
            {
                // Panel loads own a panel indicator only; a full-screen
                // transition (an update, a reconnect) is never theirs to clear.
                self.transition = None;
            }
            if matches!(what, Awaiting::Promoted) {
                self.composition.promote_pending = false;
                self.composition.promote_started = None;
                // The promotion was refused, so the message never became the
                // engine's. What was sent leaves `submitted` and goes back to
                // the composer — before anything typed since, never instead of
                // it, the words of a refused prompt the same way
                // (`Awaiting::Prompt` below). The composer is emptied as the
                // message goes out, so without this the words would be lost.
                if let Some(sent) = self.composition.submitted.take() {
                    if !sent.text.is_empty() {
                        if self.input.trim().is_empty() {
                            self.input = sent.text;
                        } else {
                            self.input = format!("{}\n{}", sent.text, self.input);
                        }
                        self.cursor = self.input.len();
                    }
                    for path in &sent.attachments {
                        if self.attached.iter().any(|file| &file.path == path) {
                            continue;
                        }
                        if let Ok(file) =
                            runeengine::media::Attachment::at(std::path::Path::new(path))
                        {
                            self.attached.push(file);
                        }
                    }
                }
            }
            if let Awaiting::Mode { previous, .. } = &what {
                self.mode = previous.clone();
                self.clear_matching_status("Switching mode");
            }
            // The capabilities panel is open and waiting for this answer: a
            // failure (a server that would not connect) is said there, where
            // the person looks, not only on the status row that fades.
            if matches!(what, Awaiting::Capabilities) {
                self.capability_view = serde_json::json!({ "status": error.clone() });
            }
            // A refused restore or diff is said in the undo panel.
            if matches!(what, Awaiting::Restored { .. } | Awaiting::UndoDiff { .. }) {
                if matches!(what, Awaiting::Restored { .. }) {
                    self.clear_status();
                }
                undo::refused(self, error.as_deref());
            }
            if let Awaiting::ModelConfig {
                provider, previous, ..
            } = &what
            {
                if let Some(prev) = previous {
                    self.update_cached_model(provider, prev);
                    self.sync_active_models();
                }
                self.pending_provider_refresh = true;
            }
            if let Awaiting::Prompt { text, media } = what {
                // Refused (an attachment gone, the session closed): the message
                // was never the engine's. It leaves the queue and the screen, and
                // its words go back to the composer — before anything typed
                // since, never instead of it.
                self.withdraw_steer(&text);
                if self.input.trim().is_empty() {
                    self.input = text;
                } else {
                    self.input = format!("{text}\n{}", self.input);
                }
                self.cursor = self.input.len();
                for file in media {
                    if !self.attached.iter().any(|a| a.path == file.path) {
                        self.attached.push(file);
                    }
                }
            }
            if let Some(error) = error {
                self.note(error);
            }
            return;
        }
        let data = data.unwrap_or(Value::Null);
        match what {
            Awaiting::DraftOpened => {
                self.finish_panel_loading();
                if self.session.is_none() {
                    if let Some(draft) = data
                        .get("draft")
                        .and_then(|value| serde_json::from_value(value.clone()).ok())
                    {
                        self.take_draft(draft, None);
                    }
                }
            }
            Awaiting::Promoted => {
                self.composition.promote_pending = false;
                self.composition.promote_started = None;
                if let (Some(session), Some(token)) =
                    (data["session"].as_i64(), data["promotion"].as_str())
                {
                    let submitted = self.composition.submitted.take();
                    let submits = std::mem::take(&mut self.composition.submits);
                    let visible = self.composer_snapshot();
                    let committed = runeengine::store::composer::Composer {
                        settings: serde_json::from_value(self.settings["settings"].clone())
                            .unwrap_or_default(),
                        mode: self.mode.clone(),
                        ..Default::default()
                    };
                    let first_prompt = submitted.as_ref().map(|sent| sent.text.clone());
                    let next = submitted.map_or_else(
                        || committed.clone(),
                        |sent| composer::rebase(&sent, &visible, &committed),
                    );
                    self.reset_session_display();
                    self.session = Some(session);
                    self.composition.draft = None;
                    self.composition.flight = None;
                    self.composition.promotion = Some(token.to_string());
                    self.composition.submits = submits;
                    self.restore_composer(next, false);
                    self.composition.authoritative = committed;
                    self.composition.ready = true;
                    self.prompt_history = first_prompt
                        .filter(|text| !text.is_empty())
                        .into_iter()
                        .collect();
                    self.history_index = None;
                    self.history_draft.clear();
                }
            }
            Awaiting::DraftSaved | Awaiting::ComposerEdit => {
                unreachable!("handled before general acknowledgements")
            }
            Awaiting::Settings { serial } => {
                if serial == self.preferences.serial {
                    self.take_settings(data);
                } else {
                    // Asked before a preference changed: read again once the
                    // change has its answer.
                    self.pending_provider_refresh = true;
                }
            }
            Awaiting::Providers => {
                self.providers = data;
                if !self.providers["web"].is_null() {
                    self.settings["web"] = self.providers["web"].clone();
                }
                self.sync_active_models();
            }
            Awaiting::Capabilities => {
                self.finish_panel_loading();
                self.capability_view = data;
                // A skill install/reload just changed the catalog: refresh the
                // mention names the composer highlights. Shadowed duplicates
                // never resolve, so they never paint blue.
                if let Some(skills) = self.capability_view["skills"].as_array() {
                    self.skill_names = skills
                        .iter()
                        .filter(|v| v["kind"] == "skill" && v["shadowed"] != true)
                        .filter_map(|v| v["name"].as_str().map(String::from))
                        .collect();
                }
                self.note("Capabilities updated");
            }
            Awaiting::SkillCatalog => {
                // Silent background refresh of mentionable skill names: do not
                // disturb the capabilities panel or flash "Capabilities updated".
                if let Some(skills) = data["skills"].as_array() {
                    self.skill_names = skills
                        .iter()
                        .filter(|v| v["kind"] == "skill" && v["shadowed"] != true)
                        .filter_map(|v| v["name"].as_str().map(String::from))
                        .collect();
                }
            }
            Awaiting::Prompt { .. } => {
                if let Some(saved) = data.get("composer").and_then(|value| {
                    serde_json::from_value::<runeengine::store::composer::Composer>(value.clone())
                        .ok()
                }) {
                    // A boundary flush on another subscribed connection can
                    // observe a newer revision before this prompt's queued ACK
                    // is applied. An ACK confirms that submit; it cannot rewind
                    // the editor's authoritative state.
                    if saved.revision >= self.composition.authoritative.revision {
                        self.composition.authoritative = saved;
                    }
                    self.composition.submitted = None;
                }
            }
            Awaiting::Catalogue(provider) => {
                if provider == self.provider() {
                    self.settings["models"] = data["configured"].clone();
                    self.note("Attachment support checked");
                }
            }
            Awaiting::Resumed => {
                if let Some(version) = data.get("version").and_then(Value::as_str) {
                    self.host_version = version.to_string();
                }
                if let Some(settings) = data.get("settings").filter(|s| !s.is_null()) {
                    self.take_settings(settings.clone());
                }
                // The engine's mode is the truth; a switch the old host never
                // acknowledged must not survive on screen.
                if let Some(mode) = data.get("mode").and_then(Value::as_str) {
                    self.mode = mode.to_string();
                }
                self.protocol_skew = data.get("protocol").and_then(Value::as_u64)
                    != Some(u64::from(runeengine::proto::PROTOCOL));
                self.preferences.pending = None;
                self.pending_provider_refresh = true;
                self.transcript_dirty = true;
                self.resync = true;
                self.handover_due = true;
                self.note_transition("Updated Rune engine is active; session reconnected.");
            }
            Awaiting::Mode { next, .. } => {
                self.mode = next.clone();
                if let Some(cs) = data.get("classifier_status") {
                    if !cs.is_null() {
                        self.settings["classifier_status"] = cs.clone();
                    }
                }
                self.clear_matching_status("Switching mode");
            }
            Awaiting::Restored { file, side } => undo::restored(self, side, &file, &data),
            Awaiting::UndoFiles { side } => {
                self.finish_panel_loading();
                undo::listed(self, side, &data);
            }
            Awaiting::UndoDiff { file, side } => {
                self.finish_panel_loading();
                undo::diffed(self, side, file, data);
            }
            Awaiting::RewindPreview => {
                self.finish_panel_loading();
                self.rewind_turns = data
                    .get("turns")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                if let Some(b) = data.get("branch_id").and_then(|v| v.as_str()) {
                    self.active_branch = b.to_string();
                }
                if !self.rewind_turns.is_empty() {
                    self.panel_row = self.rewind_turns.len().saturating_sub(1);
                    self.panel_view.reveal();
                }
                self.transcript_dirty = true;
            }
            Awaiting::Rewound { turn } => {
                self.busy = false;
                self.rewind_armed = None;
                self.stored_turn = self.stored_turn.min(turn);
                self.queued_prompt = None;
                self.queued_notifications.clear();
                if let Some(fc) = data.get("file_changes").and_then(|v| v.as_array()) {
                    self.file_changes = fc.clone();
                }
                if let Some(branch) = data.get("active_branch").and_then(|v| v.as_str()) {
                    self.active_branch = branch.to_string();
                }
                self.rewind_turns.retain(|t| t.turn <= turn);
                if self.panel == Panel::Rewind {
                    self.show_panel(Panel::None);
                }
                self.scroll = 0;
                self.scroll_anchor = None;
                self.glide = None;
                self.begin_transition(format!("Loading Turn {turn}…"), Duration::from_millis(280));
                self.pending_rewind_reload = true;
                let branch_id = data["branch_id"].as_str().unwrap_or("branch");
                self.note(format!(
                    "Rewound to Turn {turn} (previous state archived in branch {branch_id})."
                ));
                self.transcript_dirty = true;
            }
            Awaiting::NewSession => {
                if data["session"].is_i64() || data["draft"].is_object() {
                    let session = data["session"].as_i64();
                    if session.is_some() && session == self.session {
                        self.note("Already in this session");
                        return;
                    }
                    self.session = session;
                    self.composition = composer::State::default();
                    self.input_editor.reset();
                    self.input.clear();
                    self.attached.clear();
                    self.cursor = 0;
                    self.mode = data["mode"].as_str().unwrap_or("ask").to_string();
                    self.awaiting.clear();
                    // The prompt history belongs to a session, like the blocks
                    // above: pgup after `/new` must not recall the previous
                    // session's prompts into the new one, and the draft held
                    // for the history walk is that session's draft too.
                    self.reset_session_display();
                    self.title = data.get("title").and_then(|v| v.as_str()).map(String::from);
                    if let Some(settings) = data.get("settings").cloned() {
                        if !settings.is_null() {
                            self.take_settings(settings);
                        }
                    }
                    if let Some(status) = data.get("classifier_status").filter(|v| !v.is_null()) {
                        self.settings["classifier_status"] = status.clone();
                    }
                    if let Some(draft) = data
                        .get("draft")
                        .and_then(|value| serde_json::from_value(value.clone()).ok())
                    {
                        self.take_draft(draft, data.get("settings").cloned());
                    }
                    if let Some(skills) = data.get("skills").and_then(|v| v.as_array()) {
                        self.skill_names = skills
                            .iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect();
                    }
                    self.note(
                        session.map_or_else(
                            || "Project draft".into(),
                            |id| format!("New session #{id}"),
                        ),
                    );
                }
            }
            Awaiting::Sessions => {
                self.end_sessions_loading();
                let sessions = data["sessions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(picker::SessionItem::from_json)
                    .collect();
                let mut picker = picker::SessionPicker::new(sessions, Some(self.project.clone()));
                picker.fast_scroll = self.fast_scroll;
                self.session_picker = Some(picker);
                self.resync = true;
            }
            Awaiting::SessionBranches(session) => {
                let branches = picker::SessionPicker::branches_from_json(
                    data.get("branches").unwrap_or(&Value::Null),
                );
                if let Some(active) = self.session_picker.as_mut() {
                    active.apply_branches(session, branches);
                }
            }
            Awaiting::Logs => {
                self.finish_panel_loading();
                self.logs = data
                    .get("entries")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                if self.panel == Panel::Logs && self.panel_view.scroll == 0 {
                    // Only a reader at the live end follows the reload; one who
                    // scrolled up from the bottom keeps their place (Poin 12).
                    self.panel_view.reset();
                    self.panel_view.reveal();
                }
                self.transcript_dirty = true;
            }
            Awaiting::View => {
                self.awaiting_view = false;
                if let Some(t) = self.transition.as_mut().filter(|t| !t.is_panel) {
                    let now = Instant::now();
                    if t.min_until.is_none_or(|u| now >= u) {
                        self.transition = None;
                        self.apply_view(&data);
                    } else {
                        t.ready_view = Some(data);
                        t.done = true;
                    }
                } else {
                    self.apply_view(&data);
                }
            }
            Awaiting::Context => {
                self.finish_panel_loading();
                if self.panel != Panel::Context {
                    return;
                }
                self.context_view = data;
                self.panel_view.reset();
                self.transcript_dirty = true;
            }
            Awaiting::Shells => {
                self.finish_panel_loading();
                if self.panel != Panel::Shells {
                    return;
                }
                let first_load = self.shells_detail.is_empty();
                self.shells_detail = data["shells"].as_array().cloned().unwrap_or_default();
                if let Some(running) = data["running"].as_u64() {
                    self.running_shells = running as usize;
                }
                if first_load && self.shell_open.is_empty() {
                    if let Some(first_live) = self
                        .shells_detail
                        .iter()
                        .find(|s| matches!(s["status"].as_str(), Some("running" | "waiting")))
                    {
                        if let Some(id) = first_live["task_id"].as_str() {
                            self.shell_open.insert(id.to_string());
                        }
                    }
                }
                self.transcript_dirty = true;
            }
            Awaiting::SubAgents => {
                self.finish_panel_loading();
                if self.panel != Panel::SubAgents {
                    return;
                }
                self.sub_agents =
                    serde_json::from_value(data["agents"].clone()).unwrap_or_default();
                self.transcript_dirty = true;
            }
            Awaiting::LinkOpened => self.note("The URL is handed to your system browser."),
            Awaiting::Compact => {
                let status = data.get("status").and_then(|v| v.as_str()).unwrap_or("");
                match status {
                    "compacted" => {
                        self.note("Session history compacted");
                        self.transcript_dirty = true;
                    }
                    // The engine started it alongside the running step (Poin 13).
                    "parallel" => {
                        self.note("Compaction is running in parallel with the current step");
                    }
                    "queued" => {
                        self.note("Compaction queued — it completes at the current step boundary");
                    }
                    "started" => {
                        self.note("Compacting session history…");
                    }
                    "nothing_to_compact" => {
                        self.note("History is already compacted or minimal");
                    }
                    _ => {}
                }
            }
            Awaiting::ModelConfig {
                provider,
                model,
                select_session,
                ..
            } => {
                let configured_opt = data
                    .get("configured")
                    .and_then(|v| serde_json::from_value(v.clone()).ok());
                if let Some(ref configured) = configured_opt {
                    self.update_cached_model(&provider, configured);
                }
                if let Some(registry) = data.get("registry") {
                    self.providers = registry.clone();
                }
                if let Some(settings) = data.get("settings").filter(|v| !v.is_null()) {
                    self.take_settings(settings.clone());
                } else if self.provider() == provider && self.model() == model {
                    let m_opt =
                        configured_opt.or_else(|| self.lookup_model_info(&provider, &model));
                    if let Some(m) = m_opt {
                        if let Some(ctx) = m.context {
                            let max_out = m.max_output.unwrap_or(0);
                            let reserve = if max_out > 0 && max_out < ctx {
                                max_out
                            } else {
                                0
                            };
                            self.context = ctx - reserve;
                        } else {
                            self.context = 0;
                        }
                    }
                }
                self.sync_active_models();
                self.preferences.pending = None;
                self.pending_provider_refresh = true;
                self.note(format!("Model '{provider}:{model}' configured and saved"));
                if select_session == self.session {
                    self.pending_model_selection = Some((self.session, provider, model));
                }
            }
            Awaiting::Preferences(_) => unreachable!("handled before general acknowledgements"),
        }
    }

    /// Ask the engine for something and remember what the answer is for.
    ///
    /// A settings change is always followed by re-reading the settings: the
    /// engine is the authority on what is now in force — it clamps, it drops
    /// what a provider ignores — and echoing back what was typed would show a
    /// value that is not the one being used.
    pub fn request(&mut self, d: &mut Driver, what: Awaiting, make: impl FnOnce(u64) -> Command) {
        let id = d.ask(make);
        self.awaiting.insert(id, what);
    }

    /// Re-read everything the panels draw.
    pub fn refresh(&mut self, d: &mut Driver) {
        if self.composition.draft.is_some()
            && self
                .awaiting
                .values()
                .any(|pending| matches!(pending, Awaiting::Preferences(_)))
        {
            // A draft's settings are what the screen holds, and the screen
            // takes a change in flight only from its answer: read them once
            // it has come (the main loop asks again).
            self.pending_provider_refresh = true;
            return;
        }
        let serial = self.preferences.serial;
        if let Some(session) = self.session {
            self.request(d, Awaiting::Settings { serial }, |id| {
                Command::SettingsGet { id, session }
            });
        } else if let Some(mut draft) = self.composition.draft.clone() {
            // What the screen holds, as every other draft request sends it:
            // the stored draft lags the screen until its save is answered, and
            // describing that copy put the model chosen before back.
            draft.composer = self.composer_snapshot();
            self.request(d, Awaiting::Settings { serial }, |id| {
                Command::DraftSettings {
                    id,
                    draft: Box::new(draft),
                    key: None,
                    value: String::new(),
                    provider: None,
                    custom: false,
                }
            });
        }
        self.request(d, Awaiting::Providers, |id| Command::ProviderList { id });
    }

    fn append_text(&mut self, delta: &str) {
        let limit = self.live_tail_limit();
        if limit < self.blocks.len() {
            if limit > 0 && matches!(self.blocks[limit - 1], Block::Text { .. }) {
                if let Block::Text { text } = &mut self.blocks[limit - 1] {
                    text.push_str(delta);
                    self.transcript_dirty = true;
                    return;
                }
            }
            self.push_block(Block::Text {
                text: delta.to_string(),
            });
            return;
        }
        match self.blocks.last_mut() {
            Some(Block::Text { text, .. }) => text.push_str(delta),
            _ => self.push_block(Block::Text {
                text: delta.to_string(),
            }),
        }
    }

    /// Accept a settings payload, wherever it came from.
    ///
    /// One place, because the two doors — the synchronous load at startup and
    /// the ack after a change — must agree about what a payload means.
    pub fn take_settings(&mut self, mut data: Value) {
        // A settings event may carry only model/knob facts. Absence is not an
        // engine announcement that the policy stopped supervising this session.
        if data.get("classifier_status").is_none() {
            if let Some(status) = self.settings.get("classifier_status") {
                data["classifier_status"] = status.clone();
            }
        }
        if data["catalogue_complete"].as_bool() == Some(false) {
            let provider = data["provider"].as_str().unwrap_or("");
            let cached = self.providers["providers"]
                .as_array()
                .and_then(|providers| {
                    providers
                        .iter()
                        .find(|p| p["name"].as_str() == Some(provider))
                })
                .and_then(|p| p["models"].as_array())
                .or_else(|| {
                    (self.provider() == provider)
                        .then(|| self.settings["models"].as_array())
                        .flatten()
                });
            if let Some(cached) = cached {
                let mut models = cached.clone();
                for active in data["models"].as_array().into_iter().flatten() {
                    if let Some(existing) = models.iter_mut().find(|m| m["id"] == active["id"]) {
                        *existing = active.clone();
                    } else {
                        models.push(active.clone());
                    }
                }
                data["models"] = Value::Array(models);
            }
        }
        // Aligned 100% with Cipher ContextWindowGuard: usable = context_window - max_output
        self.context = data["context_usable"]
            .as_u64()
            .or_else(|| {
                let ctx = data["context"].as_u64()?;
                let max_out = data["settings"]["max_output"]
                    .as_u64()
                    .or_else(|| data["max_output_ceiling"].as_u64());
                let reserve = match max_out {
                    Some(m) if m > 0 && m < ctx => m,
                    _ => 0,
                };
                Some(ctx - reserve)
            })
            .unwrap_or(0);
        if let Some(registry) = data.get("registry") {
            self.providers = registry.clone();
        }
        self.settings = data;
    }

    /// What is left in the real terminal after the screen is given back.
    fn farewell(&self) {
        if self.turns == 0 && self.input_tokens == 0 && self.blocks.is_empty() {
            return;
        }
        let done = self
            .blocks
            .iter()
            .filter(|b| matches!(b, Block::Tool(_)))
            .count();
        let Some(session) = self.session else {
            return;
        };
        println!(
            "rune · session #{} · {} tool call(s) · {} tokens in, {} out",
            session, done, self.input_tokens, self.output_tokens
        );
        println!("resume it with: rune -resume {}", session);
    }
}

/// Returns the label to display for reasoning mode, or None if thinking is off
/// or already mandatory without a distinct effort level.
///
/// Only explicit effort is shown; binary reasoning has no extra badge.
pub use runeengine::settings::providers::ROUTE_DEFAULT;

/// An effort choice as the settings screen words it.
pub fn effort_label(choice: &str) -> &str {
    choice
}

pub fn thinking_label(thinking: bool, effort: Option<&str>) -> Option<&str> {
    if thinking {
        effort.filter(|s| !s.is_empty() && *s != "off")
    } else {
        None
    }
}

#[cfg(test)]
mod overlay_tests {
    use super::*;
    use serde_json::json;

    /// The session-list load never replaces or ends a full-screen transition
    /// begun elsewhere, its own indicator never sticks when another screen
    /// replaces the load, and a panel load never steals the screen's owner
    /// (owner, 2026-12-20).
    #[test]
    fn the_session_list_flow_never_touches_another_full_screen_transition() {
        let mut app = App::for_test();
        let mut d = test_driver("sessions-vs-update");

        // A running update owns the screen: /session must not replace its
        // indicator, and the list's ack must not end it either.
        app.begin_transition("Updating Rune", std::time::Duration::ZERO);
        app.slash("session", &mut d);
        assert_eq!(
            app.transition.as_ref().map(|t| t.label.as_str()),
            Some("Updating Rune"),
            "the session list's indicator never replaces a running update"
        );
        let id = app
            .awaiting
            .iter()
            .find(|(_, what)| matches!(what, Awaiting::Sessions))
            .map(|(id, _)| *id)
            .expect("the session list was requested");
        app.on_event(Event::Ack {
            id,
            ok: true,
            error: None,
            data: Some(json!({"sessions": [], "drafts": []})),
        });
        assert_eq!(
            app.transition.as_ref().map(|t| t.label.as_str()),
            Some("Updating Rune"),
            "the sessions ack never ends another transition"
        );
        assert!(app.session_picker.is_some(), "the picker still opens");

        // Esc cancelling the load ends only that load's own indicator.
        let mut app = App::for_test();
        app.begin_transition("Updating Rune", std::time::Duration::ZERO);
        app.awaiting.insert(91, Awaiting::Sessions);
        app.on_key(Key::Esc, &mut d);
        assert_eq!(
            app.transition.as_ref().map(|t| t.label.as_str()),
            Some("Updating Rune"),
            "Esc never ends another transition"
        );

        // Replacing the screen while the list is loading drops the request;
        // its indicator must go with it instead of sticking forever.
        let mut app = App::for_test();
        app.begin_transition("Loading sessions…", std::time::Duration::ZERO);
        app.awaiting.insert(92, Awaiting::Sessions);
        app.show_panel(Panel::Settings);
        assert!(
            app.transition.is_none(),
            "the session list's own indicator never outlives its request"
        );

        d.engine.shutdown();
    }
}
#[cfg(test)]
mod animation_tests {
    use super::*;

    #[test]
    fn new_session_while_old_turn_streams_is_idle_and_rejects_old_events() {
        let mut app = App::for_test();
        let old = app.session.unwrap();
        app.busy = true;
        app.label = "Writing".into();
        app.turn_started = Some(Instant::now());
        app.blocks.push(Block::Text {
            text: "old answer".into(),
        });
        app.awaiting.insert(811, Awaiting::NewSession);
        app.on_ack(
            811,
            true,
            None,
            Some(serde_json::json!({
                "session": old + 1,
                "title": "new",
                "settings": {"settings":{"provider":"p","model":"m"}}
            })),
        );
        assert_eq!(app.session, Some(old + 1));
        assert!(!app.busy, "the old turn's spinner must not follow /new");
        assert!(app.label.is_empty());
        assert!(app.turn_started.is_none());
        assert!(app.blocks.is_empty());
        assert_eq!(app.scroll, 0);
        app.on_event(Event::Text {
            session: old,
            delta: "old stream".into(),
        });
        app.on_event(Event::Done {
            session: old,
            turn: 1,
            stop: runeengine::proto::StopReason::End,
        });
        assert!(app.blocks.is_empty());
        assert!(!app.busy);
        app.on_event(Event::TurnStart {
            session: old + 1,
            turn: 1,
            text: None,
            notification: false,
            media: Vec::new(),
            at: 0,
        });
        assert!(app.busy, "new session still receives its own live stream");
    }

    /// A repeated attempt starts over: the failed one's text, thinking and
    /// streaming arguments leave the screen, and committed blocks stay.
    #[test]
    fn a_stream_reset_drops_only_the_failed_attempts_output() {
        let mut app = App::for_test();
        let session = app.session.unwrap();
        app.blocks.push(Block::user_timed(
            "go".to_string(),
            None::<String>,
            Vec::new(),
        ));
        let mut done = blocks::Tool::new("t0".into(), "terminal_use".into(), "ran".into());
        done.state = ToolState::Ok;
        app.blocks.push(Block::Tool(Box::new(done)));
        app.blocks.push(Block::Thinking {
            text: "half a thought".into(),
            open: false,
            tokens: None,
            chase: None,
            round: None,
        });
        app.blocks.push(Block::Text {
            text: "half an ans".into(),
        });
        app.blocks.push(Block::Tool(Box::new(blocks::Tool::new(
            "t1".into(),
            "create_file".into(),
            "writing".into(),
        ))));
        app.on_event(Event::StreamReset { session });
        assert_eq!(app.blocks.len(), 2);
        assert!(matches!(app.blocks.last(), Some(Block::Tool(t)) if t.id == "t0"));
    }

    /// Audit R17: a replayed result keeps how it ended — from the label beside
    /// the call, not from the words the model read — instead of turning green.
    #[test]
    fn replayed_results_keep_how_they_ended() {
        assert_eq!(state_of("cancelled"), Some(ToolState::Stopped));
        for failed in [
            "denied",
            "failed",
            "not_executed",
            "service_unavailable",
            "timed_out",
            "repeated_failure",
        ] {
            assert_eq!(state_of(failed), Some(ToolState::Failed), "{failed}");
        }
        assert_eq!(state_of("backgrounded"), Some(ToolState::Backgrounded));
        // A command that ran to its end is told by its exit code alone, and a
        // call with no label ran normally.
        assert_eq!(state_of(""), None);
        assert_eq!(state_of("anything else"), None);
    }

    #[test]
    fn checkpoints_do_not_advertise_undo_or_replace_the_composer_status() {
        let mut app = App::for_test();
        app.clear_status();
        app.on_event(Event::Checkpoint {
            session: app.session.unwrap(),
            turn: 3,
            files: 2,
        });
        assert!(app.status.is_none());
        assert_eq!(app.panel, Panel::None);
        app.note("existing status");
        app.on_event(Event::Checkpoint {
            session: app.session.unwrap(),
            turn: 4,
            files: 1,
        });
        assert_eq!(app.status.as_deref(), Some("existing status"));
    }

    /// Owner, 2026-10-09: what Rune tells the model behind the conversation
    /// — a status update, a changed AGENTS.md or memory index, a memory
    /// notice, a restore — is not drawn, live or replayed; `/context` and
    /// `/logs` keep it. A background task's notification still is.
    #[test]
    fn a_context_update_is_told_to_the_model_but_not_drawn() {
        let mut app = App::for_test();
        let session = app.session.unwrap();
        let before = app.blocks.len();
        for kind in ["status", "context_update", "memory", "restore"] {
            app.on_event(Event::Context {
                session,
                turn: 2,
                kind: kind.into(),
                note: "model other (was test)".into(),
                at: 1,
            });
        }
        assert_eq!(app.blocks.len(), before, "a context row drew a box");
        app.on_event(Event::Context {
            session,
            turn: 2,
            kind: "skill".into(),
            note: "rune-sub-agents:67298328b8c06745".into(),
            at: 2,
        });
        assert_eq!(
            app.blocks.len(),
            before,
            "a skill mention draws no notice box in the chat"
        );
        app.on_event(Event::Context {
            session,
            turn: 2,
            kind: "mcp_prompt".into(),
            note: "docs".into(),
            at: 3,
        });
        assert!(matches!(
            app.blocks.last(),
            Some(Block::Notice { text, bad: false })
                if text == "Prompt from MCP server docs added to the conversation."
        ));
        app.on_event(Event::Notification {
            session,
            text: "<system_notification>Background task bg_1 finished.</system_notification>"
                .into(),
            at: 1,
        });
        assert!(matches!(
            app.blocks.last(),
            Some(Block::Notification { .. })
        ));
    }

    /// The engine telling the model the skill list changed also asks the UI
    /// for the fresh catalogue, so mention blue never goes stale; every other
    /// context row still draws nothing.
    #[test]
    fn a_skill_list_context_update_requests_a_fresh_mention_catalogue() {
        let mut app = App::for_test();
        let session = app.session.unwrap();
        let before = app.blocks.len();

        // A skill-list change sets the refresh flag and draws no box.
        app.on_event(Event::Context {
            session,
            turn: 2,
            kind: "context_update".into(),
            note: "skill list changed; the model was told to read it again.".into(),
            at: 1,
        });
        assert!(app.skill_catalog_refresh_due);
        assert_eq!(app.blocks.len(), before, "a context row drew a box");

        // Other context updates do not ask for the skill catalogue.
        app.skill_catalog_refresh_due = false;
        app.on_event(Event::Context {
            session,
            turn: 2,
            kind: "context_update".into(),
            note: "AGENTS.md changed; the model was told to read it again.".into(),
            at: 2,
        });
        assert!(!app.skill_catalog_refresh_due);

        // A user skill activation is not a catalogue change either.
        app.on_event(Event::Context {
            session,
            turn: 2,
            kind: "skill".into(),
            note: "rune-sub-agents:67298328b8c06745".into(),
            at: 3,
        });
        assert!(!app.skill_catalog_refresh_due);

        // Background skill refresh updates mention names silently: no footer
        // flash and no overwrite of capability_view.
        app.capability_view = serde_json::json!({"existing": true});
        app.clear_status();
        app.awaiting.insert(77, Awaiting::SkillCatalog);
        app.on_event(Event::Ack {
            id: 77,
            ok: true,
            error: None,
            data: Some(serde_json::json!({
                "skills": [
                    {"kind": "skill", "name": "real", "shadowed": false},
                    {"kind": "skill", "name": "hidden", "shadowed": true}
                ]
            })),
        });
        assert!(app.skill_names.contains("real"));
        assert!(!app.skill_names.contains("hidden"));
        assert_eq!(app.capability_view, serde_json::json!({"existing": true}));
        assert_eq!(app.footer_text(), None);
    }
    #[test]
    fn a_late_panel_answer_never_reopens_a_closed_overlay() {
        let mut app = App::for_test();
        for request in [
            Awaiting::Context,
            Awaiting::UndoFiles {
                side: undo::Side::Undo,
            },
            Awaiting::UndoFiles {
                side: undo::Side::Redo,
            },
            Awaiting::UndoDiff {
                file: "a.rs".into(),
                side: undo::Side::Redo,
            },
        ] {
            app.panel = Panel::None;
            app.awaiting.insert(999, request);
            app.on_ack(
                999,
                true,
                None,
                Some(serde_json::json!({"files":[],"diff":{"change":"unchanged","hunks":[]}})),
            );
            assert_eq!(app.panel, Panel::None);
            assert!(app.undo_diff.is_none());
        }
    }

    /// A warning logged while the panel is closed is counted in the footer
    /// until the panel is opened; the conversation itself never shows it.
    #[test]
    fn a_logged_warning_waits_in_the_footer_not_in_the_transcript() {
        use runeengine::proto::{LogEntry, LogLevel};
        let mut app = App::for_test();
        let session = app.session;
        let blocks = app.blocks.len();
        for level in [LogLevel::Info, LogLevel::Warn] {
            app.on_event(Event::Log {
                session,
                entry: LogEntry {
                    at: 0,
                    level,
                    source: "title".into(),
                    code: "title_failed".into(),
                    message: format!("{level:?} line"),
                    turn: None,
                    detail: None,
                },
            });
        }
        assert_eq!(
            app.blocks.len(),
            blocks,
            "a log line is not a transcript block"
        );
        assert_eq!(app.logs.len(), 2);
        assert_eq!(
            app.status.as_deref(),
            Some("Warning (title): Warn line · view in /logs")
        );
        let mut d = test_driver("logsopen");
        app.open_logs(&mut d, LogLevel::Info);
        assert_eq!(app.panel, Panel::Logs);
    }

    /// A turn the engine opens on Rune's own notification is drawn as one, by
    /// the flag the engine sets — and a compaction divider sits BEFORE the
    /// active turn it did not summarise, matching the engine's wire order.
    #[test]
    fn a_notification_turn_and_a_compaction_are_drawn_as_what_they_are() {
        let mut app = App::for_test();
        let session = app.session.unwrap();
        app.on_event(Event::TurnStart {
            session,
            turn: 3,
            text: Some("<system_notification>Background task bg_1 finished: Completed.</system_notification>".into()),
            notification: true, media: Vec::new(), at: 0,
        });
        assert!(matches!(
            app.blocks.last(),
            Some(Block::Notification { .. })
        ));
        app.on_event(Event::Compacted {
            session,
            id: "cmp_1".into(),
            through_turn: 2,
            kept_turns: 1,
            summary: "s".into(),
        });
        assert!(matches!(
            app.blocks.first(),
            Some(Block::Divider { text }) if text.contains("turn 2") && text.contains("cmp_1")
        ));
        assert!(matches!(
            app.blocks.last(),
            Some(Block::Notification { .. })
        ));
        assert_eq!(app.turn_start_block, 2);

        // Replay must also place the divider between turn 19 and turn 20 even
        // when `after_message_id` points at turn 20's tool result.
        let mut replay = App::for_test();
        let history = vec![
            serde_json::json!({"id": 10, "turn": 19, "role": "user", "content": "old req", "created_at": 1000}),
            serde_json::json!({"id": 11, "turn": 19, "role": "assistant", "content": "old ans", "created_at": 2000}),
            serde_json::json!({"id": 20, "turn": 20, "role": "user", "content": "new req", "created_at": 3000}),
            serde_json::json!({
                "id": 21,
                "turn": 20,
                "role": "assistant",
                "content": "",
                "tool_calls": [{"id": "c1", "name": "inspect_file", "args": "{\"path\":\"a.rs\"}"}],
                "created_at": 4000
            }),
            serde_json::json!({"id": 22, "turn": 20, "role": "tool", "tool_call_id": "c1", "content": "ok", "created_at": 5000}),
        ];
        let compactions = vec![serde_json::json!({
            "id": "cmp_1",
            "through_id": 11,
            "through_turn": 19,
            "created_turn": 20,
            "after_message_id": 22,
            "created_at": 6000
        })];
        replay.load_history_with_compactions(
            &history,
            &[],
            &serde_json::json!([]),
            &[],
            &compactions,
        );
        let div_pos = replay
            .blocks
            .iter()
            .position(|b| matches!(b, Block::Divider { text } if text.contains("turn 19") && text.contains("cmp_1")))
            .expect("compaction divider");
        let new_user_pos = replay
            .blocks
            .iter()
            .position(|b| matches!(b, Block::User { text, .. } if text == "new req"))
            .expect("new req user block");
        let tool_pos = replay
            .blocks
            .iter()
            .position(|b| matches!(b, Block::Tool(_)))
            .expect("turn 20 tool block");
        assert!(
            div_pos < new_user_pos && new_user_pos < tool_pos,
            "replay order must be cmp_1 divider ({div_pos}) -> new req ({new_user_pos}) -> tool ({tool_pos})"
        );
    }

    /// A new session's first message is stored by the window that wrote it and
    /// announced by its host afterwards. The sender draws it from that
    /// announcement; a window whose view was taken between the two already
    /// shows it and does not draw it twice. Either way the turn runs.
    #[test]
    fn a_new_sessions_first_message_is_drawn_once_wherever_the_view_was_taken() {
        let start = |app: &mut App| {
            let session = app.session.unwrap();
            app.on_event(Event::TurnStart {
                session,
                turn: 1,
                text: Some("first words".into()),
                notification: false,
                media: Vec::new(),
                at: 1_791_000_000_000,
            });
        };
        let users = |app: &App| {
            app.blocks
                .iter()
                .filter(|b| matches!(b, Block::User { .. }))
                .count()
        };
        let mut sender = App::for_test();
        start(&mut sender);
        assert_eq!(users(&sender), 1, "the sender sees what it sent");
        assert!(sender.busy);

        let mut joiner = App::for_test();
        let session = joiner.session.unwrap();
        joiner.apply_view(&serde_json::json!({
            "session": session,
            "history": [{"id": 1, "turn": 1, "role": "user", "content": "first words",
                         "media": [], "created_at": 1_791_000_000_000i64}],
            "toolcalls": [],
            "live": {"first_turn": null, "events": []},
        }));
        assert_eq!(users(&joiner), 1);
        start(&mut joiner);
        assert_eq!(users(&joiner), 1, "drawn once");
        assert!(joiner.busy, "and the turn runs");
    }

    /// A server that would not connect left the capabilities panel blank:
    /// the reason was only on the status row, gone after a few seconds.
    #[test]
    fn a_refused_capability_request_is_said_in_the_open_panel() {
        let mut app = App::for_test();
        app.capability_view = serde_json::json!({ "servers": [] });
        app.awaiting.insert(1, Awaiting::Capabilities);
        app.on_ack(
            1,
            false,
            Some("MCP connection failed (connection closed)".into()),
            None,
        );
        app.panel = Panel::Capabilities;
        let drawn = panels::render(&app, 80)
            .lines
            .iter()
            .map(|line| ansi::plain(line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            drawn.contains("MCP connection failed (connection closed)"),
            "{drawn}"
        );
    }

    /// Audit R14: the footer showed Ask while the engine still enforced Full
    /// (or the reverse) after a refused switch. A refusal puts the old mode back.
    #[test]
    fn a_refused_mode_switch_restores_the_mode_the_engine_enforces() {
        let mut app = App::for_test();
        app.mode = "full".into();
        app.awaiting.insert(
            1,
            Awaiting::Mode {
                previous: "ask".into(),
                next: "full".into(),
            },
        );
        app.on_ack(1, false, Some("refused".into()), None);
        assert_eq!(app.mode, "ask");
    }

    #[test]
    fn mode_switch_ack_does_not_wipe_unrelated_active_status_notice() {
        let mut app = App::for_test();
        app.note("Theme: Violet");
        assert_eq!(app.footer_text(), Some("Theme: Violet"));

        app.awaiting.insert(
            1,
            Awaiting::Mode {
                previous: "ask".into(),
                next: "auto".into(),
            },
        );
        app.on_ack(1, true, None, Some(serde_json::json!({ "mode": "auto" })));
        assert_eq!(app.mode, "auto");
        assert_eq!(
            app.footer_text(),
            Some("Theme: Violet"),
            "mode switch ack must preserve active notice"
        );
    }

    /// Audit U3: an optimistic knob the engine refused is put back.
    #[test]
    fn a_refused_setting_puts_the_knob_back() {
        let mut app = App::for_test();
        app.settings["settings"] = serde_json::json!({ "thinking": false });
        let before = app.settings["settings"].clone();
        app.preferences.serial = 4;
        app.settings["settings"]["thinking"] = serde_json::json!(true);
        let session = app.session;
        settings::ack(
            &mut app,
            settings::Request {
                token: 4,
                session,
                origin: settings::Page::Overview,
                editor: None,
                operation: settings::Operation::Setting(Some("thinking".into())),
                before: Some(before),
            },
            false,
            Some("not accepted".into()),
            None,
        );
        assert_eq!(
            app.settings["settings"]["thinking"],
            serde_json::json!(false)
        );
    }

    #[test]
    fn model_selection_waits_for_successful_configuration_ack() {
        let mut app = App::for_test();
        app.awaiting.insert(
            1,
            Awaiting::ModelConfig {
                provider: "p".into(),
                model: "m".into(),
                select_session: app.session,
                previous: None,
            },
        );
        assert!(app.pending_model_selection.is_none());
        app.on_ack(1, false, Some("rejected".into()), None);
        assert!(app.pending_model_selection.is_none());
        app.awaiting.insert(
            2,
            Awaiting::ModelConfig {
                provider: "p".into(),
                model: "m".into(),
                select_session: app.session,
                previous: None,
            },
        );
        app.on_ack(2,true,None,Some(serde_json::json!({"configured":{"id":"m","context":1000,"price":{"input":0,"cached":0,"output":0}}})));
        assert_eq!(
            app.pending_model_selection,
            Some((app.session, "p".into(), "m".into()))
        );
        app.providers = serde_json::json!({"providers":[{"name":"p","models":[
            {"id":"m","context":1000}, {"id":"other","context":2000}
        ]}]});
        app.take_settings(serde_json::json!({
            "catalogue_complete":false,"provider":"p",
            "settings":{"provider":"p","model":"m"},
            "models":[{"id":"m","context":3000}],"context_usable":2500
        }));
        assert_eq!(app.settings["models"].as_array().unwrap().len(), 2);
        assert_eq!(
            app.settings["models"][0]["context"],
            serde_json::json!(3000)
        );
        assert_eq!(app.settings["models"][1]["id"], serde_json::json!("other"));
        assert_eq!(app.context, 2500);
    }

    #[test]
    fn counter_clock_matches_browser_cadence_without_idle_repaints() {
        assert!(TICK <= Duration::from_millis(17));
        let mut app = App::for_test();
        assert!(!app.tick(), "an idle frame should not repaint");
        app.busy = true;
        for _ in 0..4 {
            assert!(
                !app.tick(),
                "the slow activity pulse repainted at counter cadence"
            );
        }
        assert!(
            app.tick(),
            "the activity pulse never reached its own slower cadence"
        );
    }

    /// What a window hands over is what the next window shows: the input and
    /// its cursor (on a character boundary), the panel with its page and row,
    /// the scroll, and the chain of handovers so far.
    #[test]
    fn a_window_hands_over_what_it_shows_and_the_next_one_shows_it() {
        let mut before = App::for_test();
        before.input = "draft ✓ prompt".into();
        before.cursor = 9;
        before.scroll = 4;
        before.panel = Panel::Settings;
        before.preferences.location.page = settings::Page::Connections;
        before.preferences.location.row = 3;
        let chain = before.next_handover(1_000).unwrap();
        let window = before.handover_window(77, chain);
        assert_eq!(window.request_next, 77);

        let mut after = App::for_test();
        after.restore_handover(window.clone());
        assert_eq!(after.input, "draft ✓ prompt");
        assert_eq!(after.cursor, 9);
        assert_eq!(after.scroll, 4);
        assert_eq!(after.panel, Panel::Settings);
        assert_eq!(after.preferences.location.page, settings::Page::Connections);
        assert_eq!(after.preferences.location.row, 3);
        assert_eq!(after.handover_chain, chain);

        // A nested page arrives with its ancestry: Esc goes back through it.
        let mut nested = App::for_test();
        nested.panel = Panel::Settings;
        nested.preferences.navigate(settings::Page::WebProviders {
            service: runeengine::settings::services::Service::Search,
        });
        let handed = nested.handover_window(78, nested.next_handover(1_000).unwrap());
        let mut resumed = App::for_test();
        resumed.restore_handover(handed);
        assert!(resumed.preferences.back());
        assert_eq!(resumed.preferences.location.page, settings::Page::Tools);
        assert!(resumed.preferences.back());
        assert_eq!(resumed.preferences.location.page, settings::Page::Overview);

        // A cursor inside a character lands on the boundary before it.
        let mut inside = window;
        inside.cursor = 7;
        after.restore_handover(inside);
        assert_eq!(after.cursor, 6);
    }

    #[test]
    fn a_previous_releases_service_page_hands_over_to_tools_with_its_new_ancestry() {
        let before = App::for_test();
        let mut handed = before.handover_window(77, before.next_handover(1_000).unwrap());
        handed.panel = Some(crate::handover::Panel::Settings {
            page: serde_json::json!({"Service":{"name":"9router","service":"search"}}),
            row: 2,
        });
        let mut resumed = App::for_test();
        resumed.restore_handover(handed);
        assert_eq!(
            resumed.preferences.location.page,
            settings::Page::WebProviders {
                service: runeengine::settings::services::Service::Search
            }
        );
        assert!(resumed.preferences.back());
        assert_eq!(resumed.preferences.location.page, settings::Page::Tools);
    }

    /// The loop guard holds across handovers: three in ten seconds stop the
    /// fourth, and a pause resets it. (0.1.5 cleared the count on arrival, so
    /// the guard never fired.)
    #[test]
    fn a_window_handing_over_in_a_loop_is_stopped() {
        let mut app = App::for_test();
        let mut now = 5_000;
        for _ in 0..3 {
            let chain = app.next_handover(now).expect("allowed");
            let window = app.handover_window(1, chain);
            app = App::for_test();
            app.restore_handover(window);
            now += 2;
        }
        assert_eq!(app.next_handover(now), None, "a fourth within ten seconds");
        assert!(app.next_handover(now + 11).is_some(), "a pause resets it");

        let exe = std::env::current_exe().unwrap();
        assert!(!is_cli_outdated(&exe, runeengine::VERSION));
        assert!(is_cli_outdated(&exe, "99.0.0"), "a host on a later release");
        assert!(
            !is_cli_outdated(&exe, "0.0.1"),
            "a host on an earlier release moves itself; the window waits"
        );
    }

    #[test]
    fn retry_status_names_the_attempt_and_a_key_change_stays_visible() {
        let mut app = App::for_test();
        for attempt in 1..=5u32 {
            app.on_event(Event::Retrying {
                session: app.session.unwrap(),
                attempt,
                of: 5,
                wait_ms: attempt as u64 * 3000,
                rotated: false,
                reason: "Rate limited".into(),
                per_key: 10,
                key: 1,
                keys: 1,
                label: String::new(),
                total: attempt,
            });
            let line = app.retry_status.clone().unwrap();
            // One key: the global count alone, with the wait labelled.
            assert!(line.contains(&format!("attempt {attempt} of 5")), "{line}");
            assert!(line.contains("retrying in"), "{line}");
        }
        // A key change is said on the same line, with both counts labelled,
        // and it leaves a line in the transcript as well.
        app.on_event(Event::Retrying {
            session: app.session.unwrap(),
            attempt: 1,
            of: 5,
            wait_ms: 0,
            rotated: true,
            reason: "Rate limited".into(),
            per_key: 10,
            key: 2,
            keys: 2,
            label: "Backup".into(),
            total: 5,
        });
        let line = app.retry_status.clone().unwrap();
        assert!(line.contains("Backup"), "{line}");
        assert!(line.contains("attempt 1 of 10"), "{line}");
        assert!(line.contains("5/5"), "{line}");
        assert!(
            !line.contains("retry in"),
            "a fresh key has no wait: {line}"
        );

        app.on_event(Event::Done {
            session: app.session.unwrap(),
            turn: 1,
            stop: runeengine::proto::StopReason::Cancelled,
        });
        assert!(app.retry_status.is_none());
    }

    #[test]
    fn status_expires_after_ttl_and_reverts_to_idle_state() {
        let mut app = App::for_test();
        app.note("temporary notification");
        assert!(app.status.is_some());
        assert!(app.status_at.is_some());

        // Fast forward status_at to 9 seconds ago
        app.status_at = Some(Instant::now() - Duration::from_secs(9));
        let repainted = app.tick();
        assert!(repainted, "expiring status must trigger repaint");
        assert!(app.status.is_none(), "status must be cleared after TTL");
        assert!(app.status_at.is_none());
    }

    #[test]
    fn quit_armed_expires_after_ttl() {
        let mut app = App::for_test();
        app.quit_armed = true;
        app.quit_armed_at = Some(Instant::now() - Duration::from_secs(5));
        let _ = app.tick();
        assert!(!app.quit_armed, "quit_armed must disarm after TTL");
        assert!(app.quit_armed_at.is_none());
    }

    #[test]
    fn questions_esc_armed_expires_after_ttl_and_clears_status() {
        let mut app = App::for_test();
        let question_json = serde_json::json!([
            {
                "id": "q1",
                "title": "Title One",
                "question": "Choose an option.",
                "type": "single",
                "options": [
                    {"id": "a", "label": "Opt A", "description": "Desc A."},
                    {"id": "b", "label": "Opt B", "description": "Desc B."}
                ]
            }
        ]);
        let questions = serde_json::from_value(question_json).unwrap();
        let mut state = crate::ui::questions::State::new("r1".into(), questions);
        state.esc_armed = true;
        state.esc_armed_at = Some(Instant::now() - Duration::from_secs(4));
        app.questions = Some(state);
        app.note("ordinary notice remains available");

        let repainted = app.tick();
        assert!(repainted, "expiring esc_armed must trigger repaint");
        assert!(
            !app.questions.as_ref().unwrap().esc_armed,
            "esc_armed must be false after 3s"
        );
        assert!(app.questions.as_ref().unwrap().esc_armed_at.is_none());
        assert!(app.confirmation_status(Instant::now()).is_none());
        assert_eq!(
            app.status.as_deref(),
            Some("ordinary notice remains available")
        );
    }
}

#[cfg(test)]
mod spend_tests {
    use super::*;

    /// The guardrail warns and never blocks, and it says so once.
    #[test]
    fn spend_is_flagged_once_and_nothing_is_stopped() {
        let mut app = App::for_test();
        app.warn_spend = 1.00;

        app.cost = 0.40;
        app.check_spend();
        assert!(app.blocks.is_empty(), "under the mark, nothing is said");

        app.cost = 1.20;
        app.check_spend();
        let said = app.blocks.len();
        assert_eq!(said, 1, "the mark must be reported");
        match app.blocks.last() {
            Some(Block::Notice { text, bad }) => {
                assert!(!bad, "passing a spending mark is not an error");
                assert!(text.contains("1.20") && text.contains("1.00"), "{text}");
                assert!(text.contains("Nothing has been stopped"), "{text}");
            }
            _ => panic!("the mark must be reported as a notice, not as anything else"),
        }

        app.cost = 9.00;
        app.check_spend();
        assert_eq!(
            app.blocks.len(),
            said,
            "a guardrail that repeats is one nobody reads"
        );
    }

    /// Zero is off, and off must stay silent however much is spent.
    #[test]
    fn a_session_with_no_mark_set_is_never_interrupted_about_money() {
        let mut app = App::for_test();
        app.warn_spend = 0.0;
        app.cost = 500.0;
        app.check_spend();
        assert!(app.blocks.is_empty());
    }

    #[test]
    fn replayed_session_with_track_tasks_restores_tasks_for_split_pane() {
        let mut app = App::for_test();
        let mut tool = Tool::new("t1".into(), "track_tasks".into(), "set plan".into());
        tool.settle(&serde_json::json!({
            "tasks": [
                { "text": "Task A", "status": "done" },
                { "text": "Task B", "status": "doing" }
            ]
        }));
        app.blocks.push(Block::of(tool));
        assert!(app.tasks.is_empty());
        for b in app.blocks.iter().rev() {
            if let Block::Tool(t) = b {
                if t.name == "track_tasks" {
                    let parsed = steps::tasks(t);
                    if !parsed.is_empty() {
                        app.tasks = parsed;
                        break;
                    }
                }
            }
        }
        assert_eq!(app.tasks.len(), 2);
        assert_eq!(app.tasks[0]["text"], "Task A");
    }

    #[test]
    fn replayed_session_with_error_role_restores_notice_block() {
        let mut app = App::for_test();
        let history = serde_json::json!({
            "messages": [
                { "role": "user", "content": "tes", "created_at": 1000 },
                { "role": "error", "content": "provider: HTTP 400: invalid model ID" }
            ]
        });
        for m in history["messages"].as_array().unwrap() {
            let text = m["content"].as_str().unwrap().to_string();
            match m["role"].as_str().unwrap() {
                "user" => app.blocks.push(Block::user_timed(text, None, Vec::new())),
                "error" => app.blocks.push(Block::Notice { text, bad: true }),
                _ => {}
            }
        }
        assert_eq!(app.blocks.len(), 2);
        match &app.blocks[1] {
            Block::Notice { text, bad } => {
                assert!(bad);
                assert!(text.contains("HTTP 400"));
            }
            _ => panic!("expected notice block"),
        }
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;

    /// `/new` starts a fresh session, and the composer's history walk belongs
    /// to a session exactly as the transcript does: pgup after it must offer
    /// nothing from the session that was just left.
    #[test]
    fn a_new_session_empties_the_prompt_history_with_the_transcript() {
        let mut app = App::for_test();
        app.prompt_history.push("pesan 1".into());
        app.prompt_history.push("pesan 2".into());
        app.history_index = Some(0);
        app.history_draft = "draft yang belum terkirim".into();
        app.awaiting.insert(7, Awaiting::NewSession);
        app.on_event(Event::Ack {
            id: 7,
            ok: true,
            error: None,
            data: Some(serde_json::json!({ "session": 42 })),
        });
        assert_eq!(app.session, Some(42), "the ack names the new session");
        assert!(
            app.prompt_history.is_empty(),
            "the old session's prompts must not be recallable in the new one"
        );
        assert!(
            app.history_index.is_none(),
            "the walk position belongs to the old session"
        );
        assert!(
            app.history_draft.is_empty(),
            "and so does the draft saved for that walk"
        );
    }

    /// The engine hands back the session the workspace already has when nobody
    /// has said anything in it — and that answer must not wipe a history when
    /// there was nothing to replace it with.
    #[test]
    fn an_already_empty_session_keeps_its_history() {
        let mut app = App::for_test();
        app.session = Some(1);
        app.prompt_history.push("pesan 1".into());
        app.awaiting.insert(7, Awaiting::NewSession);
        app.on_event(Event::Ack {
            id: 7,
            ok: true,
            error: None,
            data: Some(serde_json::json!({ "session": 1 })),
        });
        assert_eq!(
            app.prompt_history.len(),
            1,
            "the same session was handed back"
        );
    }

    #[test]
    fn usage_accumulates_tok_in_and_tok_out_across_turns() {
        let mut app = App::for_test();
        // Turn 1: 4,000 in, 500 out, 100 cached
        app.on_event(Event::Usage {
            cost: None,
            details: Default::default(),
            session: 1,
            input: 4000,
            output: 500,
            cached: 100,
        });
        assert_eq!(app.context_used, 4000);
        assert_eq!(app.tok_in, 4000);
        assert_eq!(app.tok_out, 500);
        assert_eq!(app.cache_in, 100);

        // Turn 2: 4,500 in, 300 out, 200 cached
        app.on_event(Event::Usage {
            cost: None,
            details: Default::default(),
            session: 1,
            input: 4500,
            output: 300,
            cached: 200,
        });
        assert_eq!(
            app.context_used, 4500,
            "context_used reflects latest turn input"
        );
        assert_eq!(
            app.tok_in, 8500,
            "tok_in accumulates all inputs across turns"
        );
        assert_eq!(
            app.tok_out, 800,
            "tok_out accumulates all outputs across turns"
        );
        assert_eq!(
            app.cache_in, 300,
            "cache_in accumulates all cached tokens across turns"
        );
    }

    #[test]
    fn new_session_resets_split_screen_token_metrics_and_applies_settings() {
        let mut app = App::for_test();
        app.session = Some(1);
        app.tok_in = 50_000;
        app.tok_out = 5_000;
        app.cache_in = 2_000;
        app.context_used = 45_000;
        app.cost = 1.25;
        app.tasks
            .push(serde_json::json!({ "text": "task 1", "status": "done" }));
        app.file_changes
            .push(serde_json::json!({ "path": "a.rs", "added": 1, "removed": 0 }));
        app.prompt_history.push("prompt 1".into());

        app.awaiting.insert(8, Awaiting::NewSession);
        app.on_event(Event::Ack {
            id: 8,
            ok: true,
            error: None,
            data: Some(serde_json::json!({
                "session": 2,
                "settings": {
                    "settings": { "provider": "test_prov", "model": "test_model" },
                    "context": 128_000,
                    "context_usable": 120_000
                }
            })),
        });

        assert_eq!(app.session, Some(2));
        assert_eq!(app.tok_in, 0, "tok_in must be cleared for new session");
        assert_eq!(app.tok_out, 0, "tok_out must be cleared for new session");
        assert_eq!(app.cache_in, 0, "cache_in must be cleared for new session");
        assert_eq!(
            app.context_used, 0,
            "context_used must be cleared for new session"
        );
        assert_eq!(app.cost, 0.0, "cost must be cleared for new session");
        assert!(
            app.tasks.is_empty(),
            "tasks must be cleared for new session"
        );
        assert!(
            app.file_changes.is_empty(),
            "the undo list must be cleared for new session"
        );
        assert!(
            app.prompt_history.is_empty(),
            "prompt history must be cleared for new session"
        );
        assert_eq!(
            app.model(),
            "test_model",
            "settings must be updated for new session"
        );
        assert_eq!(
            app.context, 120_000,
            "context usable must be updated for new session"
        );
    }

    #[test]
    fn thinking_label_behavior() {
        // 1. Thinking on without effort -> returns None (no bare "thinking" word)
        assert_eq!(thinking_label(true, None), None);

        // 2. Thinking on with explicit effort level -> shows effort level
        assert_eq!(thinking_label(true, Some("low")), Some("low"));
        assert_eq!(thinking_label(true, Some("high")), Some("high"));
        assert_eq!(thinking_label(true, Some("high")), Some("high"));

        // 3. Thinking off -> returns None
        assert_eq!(thinking_label(false, None), None);
        assert_eq!(thinking_label(false, Some("medium")), None);
        assert_eq!(thinking_label(false, None), None);

        // 4. thinking_required=true without effort -> None
        assert_eq!(thinking_label(true, None), None);
    }

    /// A delta is new text and is appended verbatim — even one that equals the
    /// tail, which an old heuristic silently dropped.
    #[test]
    fn thinking_deltas_are_never_dropped() {
        let mut app = App::for_test();
        let session = app.session.unwrap();
        app.blocks.push(Block::user_timed(
            "Plan something".to_string(),
            None::<String>,
            Vec::new(),
        ));
        for delta in ["Thinking part one", ".", ".", " and three"] {
            app.on_event(Event::Thinking {
                session,
                delta: delta.into(),
            });
        }
        let thinking: Vec<String> = app
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Thinking { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(thinking, vec!["Thinking part one.. and three"]);
    }
}

/// The numbers one retry line carries, already separated by meaning.
struct RetryCounts<'a> {
    attempt: u32,
    per_key: u32,
    key: u32,
    keys: u32,
    label: &'a str,
    total: u32,
    of: u32,
    wait_ms: u64,
}

/// The one line a retry is shown with.
///
/// Two budgets are said apart because they answer different questions, and a
/// single-key ring says only the one that exists for it: `attempt 21 of
/// 100000`. A ring of several keys names the key in use, its own attempts and
/// the global count: `Key B · attempt 3 of 10 · 21/100000`. The wait, when
/// there is one, is seconds and is labelled as such — the old sentence put it
/// beside the attempt count with no label, and 3/6/9 read as a jumping attempt
/// number (owner, 2026-11-07).
fn retry_line(reason: &str, c: RetryCounts<'_>) -> String {
    let mut out = String::from(reason);
    if c.keys > 1 {
        let who = if c.label.is_empty() {
            format!("Key {}", c.key)
        } else {
            c.label.to_string()
        };
        out.push_str(&format!(
            " — {who} · attempt {} of {} · {}/{}",
            c.attempt, c.per_key, c.total, c.of
        ));
    } else {
        out.push_str(&format!(" — attempt {} of {}", c.total, c.of));
    }
    if c.wait_ms > 0 {
        out.push_str(&format!(
            " · retrying in {}s",
            c.wait_ms.div_ceil(1_000).max(1)
        ));
    }
    out
}

#[cfg(test)]
mod retry_line_tests {
    use super::*;

    #[test]
    fn a_single_key_says_the_global_count_alone() {
        let line = retry_line(
            "Rate limited (HTTP 429)",
            RetryCounts {
                attempt: 4,
                per_key: 10,
                key: 1,
                keys: 1,
                label: "Primary",
                total: 21,
                of: 100000,
                wait_ms: 6000,
            },
        );
        assert_eq!(
            line,
            "Rate limited (HTTP 429) — attempt 21 of 100000 · retrying in 6s"
        );
    }

    #[test]
    fn a_ring_names_the_key_and_both_counts() {
        let line = retry_line(
            "Rate limited (HTTP 429)",
            RetryCounts {
                attempt: 3,
                per_key: 10,
                key: 2,
                keys: 2,
                label: "Backup",
                total: 21,
                of: 100000,
                wait_ms: 0,
            },
        );
        assert_eq!(
            line,
            "Rate limited (HTTP 429) — Backup · attempt 3 of 10 · 21/100000"
        );
    }

    #[test]
    fn an_unnamed_key_is_named_by_its_place() {
        let line = retry_line(
            "Server error (HTTP 503)",
            RetryCounts {
                attempt: 1,
                per_key: 10,
                key: 2,
                keys: 3,
                label: "",
                total: 11,
                of: 100000,
                wait_ms: 0,
            },
        );
        assert_eq!(
            line,
            "Server error (HTTP 503) — Key 2 · attempt 1 of 10 · 11/100000"
        );
    }
}

#[cfg(test)]
mod parity;

#[cfg(test)]
mod reload_tests {
    use super::*;
    use runeengine::settings::configuration::{Configuration, Shared};
    use serde_json::json;

    /// Where a newer build cannot be taken in place, the window says so
    /// once and not at every check after.
    #[test]
    fn a_newer_build_that_waits_for_the_next_start_is_told_once() {
        let mut app = App::for_test();
        app.tell_newer_build();
        assert_eq!(
            app.status.as_deref(),
            Some("A newer Rune is installed; it is used when Rune is opened again.")
        );
        app.clear_status();
        app.tell_newer_build();
        assert_eq!(app.status, None);
    }

    #[test]
    fn partial_settings_do_not_erase_the_engines_classifier_state() {
        let mut app = App::for_test();
        app.mode = "full".into();
        app.settings["classifier_status"] = json!({"enabled":true,"policy":true,"active":true});
        let mut partial = app.settings.clone();
        partial.as_object_mut().unwrap().remove("classifier_status");
        app.take_settings(partial);
        assert!(app.classifier_active());
        let mut next = app.settings.clone();
        next["classifier_status"] =
            json!({"enabled":true,"policy":true,"active":false,"reason":"invalid policy"});
        app.take_settings(next);
        assert!(
            !app.classifier_active(),
            "active is an engine fact, not inferred from policy existence"
        );
    }

    /// The crash that ended every window on a Ctrl+O: the toggle writes
    /// `ui.sidebar`, every window sees `rune.toml` change at once, and the one
    /// reading the file asked for settings by names that do not exist. A window
    /// has to follow the file, not die of it.
    #[test]
    fn a_window_follows_a_changed_rune_toml_instead_of_dying() {
        let home = std::env::temp_dir().join(format!("rune-reload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let mut app = App::for_test();
        app.sidebar = true;
        std::fs::write(
            home.join("rune.toml"),
            format!("[ui]\nsidebar = true\ntheme = \"{}\"\n", app.theme.name()),
        )
        .unwrap();
        let config = Shared::load(&home).unwrap();
        // This window follows the handle it is given, from where it stands.
        app.config_generation = config.generation();
        assert!(
            !app.reload_configuration(&config),
            "an unchanged file changes nothing"
        );

        // What Ctrl+O writes.
        Configuration::edit(&home, Some("ui.sidebar"), Some(json!(false)), false, None).unwrap();
        assert!(app.reload_configuration(&config));
        assert!(!app.sidebar, "the window follows the file");

        // And back: another window, or the owner's editor, switches it on.
        Configuration::edit(&home, Some("ui.sidebar"), Some(json!(true)), false, None).unwrap();
        assert!(app.reload_configuration(&config));
        assert!(app.sidebar);

        // Mouse reporting saved elsewhere reaches this terminal at the next
        // frame — `-config explain` calls it live (owner, 2026-10-14).
        let mouse = app.mouse;
        Configuration::edit(&home, Some("ui.mouse"), Some(json!(!mouse)), false, None).unwrap();
        assert!(app.reload_configuration(&config));
        assert_eq!(app.mouse, !mouse);
        assert!(app.mouse_dirty, "the terminal is told");

        // A change another reader of the same handle took in first is still
        // this window's to follow: it goes by generation.
        Configuration::edit(&home, Some("ui.sidebar"), Some(json!(false)), false, None).unwrap();
        config.reload_if_changed().unwrap();
        assert!(app.reload_configuration(&config));
        assert!(!app.sidebar);
        let _ = std::fs::remove_dir_all(&home);
    }
}

#[cfg(test)]
mod wheel_tests {
    use super::*;

    fn long_transcript() -> App {
        let mut app = App::for_test();
        app.drawn_rows = 400;
        app.drawn_viewport = 20;
        app
    }

    /// A window holding a draft's first message, stored but not yet handed to
    /// its host, does not hand itself over: the token would not travel.
    #[test]
    fn a_window_does_not_hand_over_with_a_first_message_not_yet_handed_on() {
        let mut app = App::for_test();
        assert!(!app.handover_waits(), "an idle window may hand over");
        app.composition.promotion = Some("token".into());
        assert!(app.handover_waits());
    }

    /// A visible update transition must keep the UI thread free to animate the
    /// spinner: the synchronous handover probe/exec waits until the transition
    /// has finished instead of freezing its frame.
    #[test]
    fn a_visible_transition_defers_window_handover_and_keeps_the_spinner_ticking() {
        let mut app = App::for_test();
        app.begin_transition("Updating Rune", Duration::from_millis(260));
        assert!(
            app.handover_waits(),
            "handover must not block the transition"
        );
        let before_spin = crate::ui::pulse::spinner(app.frame);
        let mut changed = false;
        for _ in 0..6 {
            changed |= app.tick();
        }
        assert!(
            changed && crate::ui::pulse::spinner(app.frame) != before_spin,
            "the transition spinner must advance on its ticks"
        );
        app.transition = None;
        assert!(
            !app.handover_waits(),
            "the idle window hands over afterwards"
        );
    }

    /// Typed text and attachments no longer hold a window on its build
    /// (owner, 2026-10-09): they travel with it. Only hands still typing hold
    /// it — until they rest for [`HANDOVER_IDLE`] — and not when its host no
    /// longer speaks its protocol.
    #[test]
    fn typed_text_waits_only_for_the_hands_to_rest() {
        let mut app = App::for_test();
        app.input = "a draft half written".into();
        app.attached.push(runeengine::media::Attachment {
            name: "notes.txt".into(),
            path: "/tmp/notes.txt".into(),
            ..Default::default()
        });
        assert!(!app.handover_waits(), "text and attachments travel with it");

        app.typed();
        assert!(app.handover_waits(), "a key just typed: the hands are busy");
        app.protocol_skew = true;
        assert!(
            !app.handover_waits(),
            "a host it cannot talk to does not wait"
        );
        app.protocol_skew = false;

        app.last_key = Some(std::time::Instant::now() - HANDOVER_IDLE);
        assert!(!app.handover_waits(), "rested for the idle gap");

        let handed = app.handover_window(7, crate::handover::Chain::default());
        assert_eq!(handed.input, "a draft half written");
        assert_eq!(handed.attached, vec!["/tmp/notes.txt".to_string()]);
    }

    /// A tap is `ui.scroll_lines` rows in all, but they are not jumped: the
    /// first share is paid at once and the ticks pay the rest, easing out.
    #[test]
    fn a_tap_glides_to_where_the_wheel_pointed() {
        let mut app = long_transcript();
        app.wheel_scroll(true);
        assert!(app.scroll > 0, "the answer to the hand is not a frame late");
        let base = runtime_configuration().number("ui.scroll_lines") as usize;
        assert_eq!(base, 2, "a notch is two rows (owner, 2026-10-09)");
        assert!(
            app.scroll < base,
            "the first share is not the whole distance"
        );
        let mut seen = vec![app.scroll];
        while app.glide_step() {
            seen.push(app.scroll);
        }
        assert_eq!(app.scroll, base, "one notch is two rows: {seen:?}");
        assert!(app.glide.is_none());
        assert!(seen.windows(2).all(|w| w[0] < w[1]), "{seen:?}");
    }

    /// A spun wheel goes no further a notch than a tap (owner, 2026-10-09:
    /// no acceleration): twelve quick notches are twelve notches.
    #[test]
    fn a_spun_wheel_goes_as_far_a_notch_as_a_tap() {
        let base = runtime_configuration().number("ui.scroll_lines") as usize;
        let mut app = long_transcript();
        app.terminal_keeps_up = false;
        for _ in 0..12 {
            app.wheel_scroll(true);
        }
        assert_eq!(app.scroll, 12 * base);
        let mut fast = long_transcript();
        fast.terminal_keeps_up = false;
        for _ in 0..12 {
            fast.wheel_scroll_at(true, true);
        }
        assert_eq!(fast.scroll, 12 * base * FAST_WHEEL);
    }

    /// Ctrl or Alt held makes a notch go three times as far (six rows) —
    /// jumped on a terminal that cannot show a glide, glided on one that can,
    /// and stopped at the top like any other notch.
    #[test]
    fn a_notch_with_ctrl_or_alt_goes_three_times_as_far() {
        let base = runtime_configuration().number("ui.scroll_lines") as usize;
        let fast = base * FAST_WHEEL;
        assert_eq!(fast, 6);
        let mut jumped = long_transcript();
        jumped.terminal_keeps_up = false;
        jumped.wheel_scroll_at(true, true);
        assert_eq!(
            jumped.scroll, fast,
            "a slow terminal jumps the whole fast notch"
        );
        let mut glided = long_transcript();
        glided.terminal_keeps_up = true;
        glided.wheel_scroll_at(true, true);
        assert!(glided.glide.is_some(), "a fast notch still glides");
        while glided.glide_step() {}
        assert_eq!(glided.scroll, fast);
        let mut plain = long_transcript();
        plain.terminal_keeps_up = false;
        plain.wheel_scroll_at(true, false);
        assert_eq!(plain.scroll, base, "without the modifier nothing changes");
        let mut top = long_transcript();
        top.terminal_keeps_up = true;
        top.scroll = 378;
        top.wheel_scroll_at(true, true);
        while top.glide_step() {}
        assert_eq!(top.scroll, 380, "never past the top");
    }

    /// The glide never owes a place beyond either end of the transcript.
    #[test]
    fn a_glide_stops_at_the_ends() {
        let mut app = long_transcript();
        app.scroll = 378; // the top is 400 - 20 = 380
        for _ in 0..5 {
            app.wheel_scroll(true);
        }
        while app.glide_step() {}
        assert_eq!(app.scroll, 380);
        let mut app = long_transcript();
        app.scroll = 2;
        for _ in 0..5 {
            app.wheel_scroll(false);
        }
        while app.glide_step() {}
        assert_eq!(app.scroll, 0, "the live end");
    }

    /// Any other move of the page — a key, a jump to the end — cancels what
    /// the wheel still owed; the page must not drift on after the hand left.
    #[test]
    fn another_move_cancels_the_glide() {
        let mut app = long_transcript();
        app.wheel_scroll(true);
        assert!(app.glide.is_some());
        app.scroll_by(true, 10);
        assert!(app.glide.is_none());
        let at = app.scroll;
        assert!(!app.glide_step());
        assert_eq!(app.scroll, at);
    }

    /// A terminal that shows a page frame slower than a glide needs (Konsole,
    /// about 80 ms a frame beside the panel) gets the notch's rows at once: the
    /// glide it could only show at a dozen frames a second was the lag felt
    /// after the hand stopped. One that keeps up still glides.
    #[test]
    fn a_slow_terminal_jumps_where_a_fast_one_glides() {
        let mut slow = long_transcript();
        slow.terminal_keeps_up = false;
        let before = slow.scroll;
        slow.wheel_scroll(true);
        assert!(slow.glide.is_none(), "no glide owed on a slow terminal");
        assert_eq!(
            slow.scroll - before,
            runtime_configuration().number("ui.scroll_lines") as usize,
            "the whole notch, at once"
        );

        let mut fast = long_transcript();
        fast.wheel_scroll(true);
        assert!(fast.glide.is_some(), "a terminal that keeps up glides");
    }

    #[test]
    fn manual_shell_history_and_cross_process_events_never_draw_user_box_or_tick_timer() {
        let mut app = App::for_test();
        let session = app.session.unwrap();
        let note = serde_json::json!({
            "id": "manual-1-1",
            "name": "terminal_use",
            "args": { "action": "Running your manual shell command", "command": "/et" },
            "ok": true,
            "summary": "Exit code 127",
            "detail": { "manual_shell": true },
            "content": "<tool_notice>Exit code 127</tool_notice>\n\n/usr/bin/bash: line 1: /et: No such file or directory"
        })
        .to_string();
        let history = vec![
            serde_json::json!({
                "turn": 1,
                "role": "user",
                "manual_shell": true,
                "content": "!/et",
                "created_at": 1_700_000_000_000i64,
                "media": []
            }),
            serde_json::json!({
                "turn": 1,
                "role": "context",
                "content": "/et",
                "created_at": 1_700_000_000_100i64,
                "context": { "kind": "manual_shell", "name": "manual-1-1", "note": note }
            }),
        ];
        let toolcalls = vec![serde_json::json!({
            "id": "manual-1-1",
            "turn": 1,
            "started_at": 1_700_000_000_000i64,
            "ended_at": 1_700_000_000_050i64,
            "ok": true,
            "summary": "Exit code 127"
        })];
        app.load_history(&history, &toolcalls, &serde_json::json!([]), &[]);

        assert!(
            !app.blocks.iter().any(|b| matches!(b, Block::User { .. })),
            "manual_shell must not draw a user chat box on resume"
        );
        assert_eq!(app.blocks.len(), 1);
        let tool = app.blocks[0].tool().expect("manual_shell tool block");
        assert!(tool.state.finished());
        assert!(tool.ended.is_some());
        assert_eq!(tool.duration, Some(Duration::from_millis(50)));
        assert_eq!(tool.elapsed(), Duration::from_millis(50));

        // Even if a replayed ToolCall arrives for the already-finished tool, timer stays frozen
        app.on_event(Event::ToolCall {
            session: 1,
            id: "manual-1-1".into(),
            name: "terminal_use".into(),
            action: "Running your manual shell command".into(),
            args: serde_json::json!({"command": "/et"}),
            at: 1_700_000_000_000i64,
        });
        let tool_after = app.blocks[0].tool().unwrap();
        assert_eq!(tool_after.elapsed(), Duration::from_millis(50));

        // Remote TurnStart and queued pending for manual_shell also never push Block::User
        app.adopt_or_draw_user(session, 1, "!/etc".into(), Vec::new(), "22:15".into());
        app.sync_pending(&[runeengine::store::composer::PendingPrompt {
            id: 99,
            manual_shell: true,
            text: "!ls".into(),
            media: Vec::new(),
            message_id: None,
        }]);
        assert!(!app.blocks.iter().any(|b| matches!(b, Block::User { .. })));

        app.recount();
        assert_eq!(app.turns, 1, "manual_shell tool counts as 1 turn");
    }

    #[test]
    fn sub_agent_wakes_and_background_notifications_both_render_in_their_own_forms() {
        let mut app = App::for_test();
        let session = app.session.unwrap();
        app.on_event(Event::Notification {
            session,
            text: "<system_notification>\nSub-agent auditor (p:m, id sa_1) requires your approval via sub_agent_approval (request_id: sap_sa_1_1):\nTool: search_text\nPreview: search for \"missing anchor\"\nReason: outside scope\n</system_notification>".into(),
            at: 1000,
        });
        assert_eq!(app.blocks.len(), 1);
        assert!(matches!(app.blocks[0], Block::Notification { .. }));
        let wake = super::blocks::sub_agent_wake_parts(match &app.blocks[0] {
            Block::Notification { text, .. } => text,
            _ => unreachable!(),
        })
        .expect("sub-agent wake is always parseable");
        assert_eq!(wake.worker, "auditor");
        assert_eq!(wake.phrase, "search for \"missing anchor\"");
        app.on_event(Event::Notification {
            session,
            text: "<system_notification>\nBackground task bg_1 (PID 10) exited with code 0.\n</system_notification>".into(),
            at: 2000,
        });
        assert_eq!(app.blocks.len(), 2);
        assert!(matches!(app.blocks[1], Block::Notification { .. }));
    }

    #[test]
    fn sub_agent_wake_turns_replay_with_wake_rows_and_their_own_metrics() {
        let mut app = App::for_test();
        let history = vec![
            serde_json::json!({"id":1,"turn":1,"role":"user","content":"hi","created_at":1000,"media":[]}),
            serde_json::json!({"id":2,"turn":1,"role":"assistant","content":"final biasa","created_at":1500}),
            serde_json::json!({"id":3,"turn":2,"role":"context","created_at":2000,"context":{"kind":"notification"},"content":"<system_notification>\nSub-agent web-a (m, id sa_1) requires your approval via sub_agent_approval (request_id: sap_1):\nTool: search_text\nPreview: search for \"anchor\"\nReason: outside scope\n</system_notification>"}),
            serde_json::json!({"id":4,"turn":2,"role":"assistant","content":"izinkan","created_at":2500}),
            serde_json::json!({"id":5,"turn":3,"role":"context","created_at":3000,"context":{"kind":"notification"},"content":"<system_notification>\nSub-agent web-b (m, id sa_2) finished (done) in 2 step(s). Log: /tmp/x.log\nSummary:\nAll files updated and verified.\n</system_notification>"}),
            serde_json::json!({"id":6,"turn":3,"role":"assistant","content":"selesai","created_at":3500}),
        ];
        let usage = vec![
            serde_json::json!({"turn":1,"tok_in":10,"tok_out":5,"completed_at":1500}),
            serde_json::json!({"turn":2,"tok_in":20,"tok_out":6,"completed_at":2500}),
            serde_json::json!({"turn":3,"tok_in":30,"tok_out":7,"completed_at":3500}),
        ];
        app.load_history(&history, &[], &serde_json::json!([]), &usage);
        assert_eq!(
            app.blocks
                .iter()
                .filter(|b| matches!(b, Block::Notification { .. }))
                .count(),
            2,
            "both sub-agent wakes are kept in replay"
        );
        assert_eq!(
            app.blocks
                .iter()
                .filter(|b| matches!(b, Block::TurnMetrics { .. }))
                .count(),
            3,
            "each wake turn keeps its own metrics row"
        );
        let lines: Vec<String> = crate::ui::draw::transcript_into(None, &app, 96, true, true)
            .sink
            .lines
            .iter()
            .map(|line| crate::ui::ansi::plain(line))
            .collect();
        let joined = lines.join("\n");
        assert!(
            joined.contains("● web-a  search for \"anchor\""),
            "{joined}"
        );
        assert!(
            joined.contains("● web-b  All files updated and verified."),
            "{joined}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.trim_start().starts_with("● Response"))
                .count(),
            2,
            "responses before each wake notification are step Responses: {joined}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("  │   final biasa")),
            "previous final answer becomes a step response: {joined}"
        );
        assert!(
            lines.iter().any(|line| line.starts_with("  │   izinkan")),
            "intermediate wake answer becomes a step response: {joined}"
        );
        assert!(
            lines.iter().any(|line| line.starts_with("selesai")),
            "last wake answer stays the plain final response: {joined}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.starts_with("  ✾ Worked for 1s"))
                .count(),
            1,
            "only the final response metrics stay at the left margin: {joined}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.starts_with("  │   ✾ Worked for 1s"))
                .count(),
            2,
            "pre-final wake chain metrics indent inside the spine: {joined}"
        );
    }

    #[test]
    fn live_sub_agent_wake_draws_once_with_plain_final_response_and_left_metrics() {
        let mut app = App::for_test();
        let session = app.session.unwrap();
        let wake = "<system_notification>\nSub-agent web-a (m, id sa_1) requires your approval via sub_agent_approval (request_id: sap_1):\nTool: search_text\nPreview: search for \"anchor\"\nReason: outside scope\n</system_notification>";
        app.on_event(Event::Notification {
            session,
            text: wake.into(),
            at: 1000,
        });
        app.on_event(Event::TurnStart {
            session,
            turn: 2,
            text: Some(wake.into()),
            notification: true,
            media: Vec::new(),
            at: 1000,
        });
        app.on_event(Event::Text {
            session,
            delta: "Saya izinkan.".into(),
        });
        app.on_event(Event::Usage {
            cost: None,
            details: Default::default(),
            session,
            input: 20,
            output: 6,
            cached: 0,
        });
        app.on_event(Event::Done {
            session,
            turn: 2,
            stop: runeengine::proto::StopReason::End,
        });
        let notifications = app
            .blocks
            .iter()
            .filter(|b| matches!(b, Block::Notification { .. }))
            .count();
        assert_eq!(notifications, 1, "wake is drawn once (no duplicate box)");
        assert!(
            app.blocks
                .iter()
                .any(|b| matches!(b, Block::TurnMetrics { .. })),
            "Done pushes the wake turn metrics"
        );
        let lines: Vec<String> = crate::ui::draw::transcript_into(None, &app, 96, true, true)
            .sink
            .lines
            .iter()
            .map(|line| crate::ui::ansi::plain(line))
            .collect();
        let joined = lines.join("\n");
        assert!(
            joined.contains("● web-a  search for \"anchor\""),
            "{joined}"
        );
        assert!(
            lines.iter().any(|line| line.starts_with("Saya izinkan.")),
            "the wake turn's final response is plain: {joined}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("● Response")),
            "no Response step when the wake turn ends in its final answer: {joined}"
        );
        assert!(
            lines.iter().any(|line| line.starts_with("  ✾ Worked for ")),
            "wake final metrics stay at the left margin: {joined}"
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with("  │   ✾ Worked for ")),
            "no indented metrics for a final plain response: {joined}"
        );
    }

    #[test]
    fn load_history_reconstructs_compaction_dividers_and_preserves_crashed_terminal_shell() {
        let mut app = App::for_test();
        let history = vec![
            serde_json::json!({ "id": 1, "turn": 1, "role": "user", "content": "hi", "created_at": 1000, "media": [] }),
            serde_json::json!({
                "id": 2,
                "turn": 1,
                "role": "assistant",
                "content": "",
                "created_at": 1010,
                "tool_calls": [{
                    "id": "call_crash",
                    "name": "terminal_use",
                    "args": r#"{"action":"Run test","command":"sleep 60"}"#
                }]
            }),
        ];
        // Write-ahead entry recorded pinned `/usr/bin/bash` before power cut (ended_at = null).
        let toolcalls = vec![serde_json::json!({
            "id": "call_crash",
            "turn": 1,
            "name": "terminal_use",
            "action": "Run test",
            "shell": { "program": "/usr/bin/bash" },
            "started_at": 1011,
            "ended_at": null
        })];
        let compactions = vec![serde_json::json!({
            "id": "cmp_3",
            "through_id": 2,
            "through_turn": 1,
            "created_turn": 1,
            "after_message_id": 2,
            "summary": "summary",
            "created_at": 1020
        })];
        app.load_history_with_compactions(
            &history,
            &toolcalls,
            &serde_json::json!([]),
            &[],
            &compactions,
        );
        let crashed_tool = app
            .blocks
            .iter()
            .find_map(Block::tool)
            .expect("terminal tool block");
        assert_eq!(
            crashed_tool.shell.as_ref().map(|s| s.prompt()),
            Some("$"),
            "abruptly interrupted Linux command must keep `$` prompt instead of degrading to `>`"
        );
        assert_eq!(
            crashed_tool.state,
            ToolState::Stopped,
            "interrupted tool call must not render as succeeded"
        );
        assert!(
            app.blocks.iter().any(|b| matches!(
                b,
                Block::Divider { text } if text.contains("turn 1") && text.contains("cmp_3")
            )),
            "compaction divider with compaction_id must survive rewind/resume reload"
        );
    }
}

/// Wave 3: the manual-shell queue (Poin 3), shared-draft signal (Poin 6) and
/// the steer-aware TurnMetrics replay (Poin 14).
#[cfg(test)]
mod wave3_tests {
    use super::*;
    use serde_json::json;

    /// Poin 14: a steer that continues an unfinished run must not split its
    /// metrics — the accumulators cross the steer's turn boundary and exactly
    /// one `TurnMetrics` row is pushed when the run really ends.
    #[test]
    fn replay_carries_metrics_across_a_steer_and_pushes_one_row_at_the_end() {
        let mut app = App::for_test();
        let work = |source: i64, finished: bool| json!({ "source": source, "finished": finished });
        let history = vec![
            json!({"id":1,"turn":1,"role":"user","content":"go","created_at":1000,
                   "media":[],"work":work(1,false)}),
            json!({"id":2,"turn":1,"role":"assistant","content":"part one","created_at":1100,
                   "work":work(1,false),
                   "tool_calls":[{"id":"t1","name":"terminal_use",
                                  "args":r#"{"action":"run","command":"x"}"#}]}),
            // The steer continues the same run — no finished answer yet.
            json!({"id":3,"turn":2,"role":"user","content":"continue","created_at":1200,
                   "media":[],"work":work(1,false)}),
            json!({"id":4,"turn":2,"role":"assistant","content":"part two","created_at":1300,
                   "work":work(1,true)}),
        ];
        let usage = vec![
            json!({"turn":1,"tok_in":100,"tok_out":50,"completed_at":1100}),
            json!({"turn":2,"tok_in":120,"tok_out":60,"completed_at":1300}),
        ];
        app.load_history(&history, &[], &json!([]), &usage);
        let rows = app
            .blocks
            .iter()
            .filter(|b| matches!(b, Block::TurnMetrics { .. }))
            .count();
        assert_eq!(rows, 1, "one metrics row for the whole run");
        match app.blocks.last().expect("metrics close the run") {
            Block::TurnMetrics {
                tok_in,
                tok_out,
                status,
                ..
            } => {
                assert_eq!(*tok_in, 220, "tokens accumulate across the steer");
                assert_eq!(*tok_out, 110, "tokens accumulate across the steer");
                assert_eq!(status.as_str(), "done");
            }
            _ => panic!("the run's metrics must be its last row"),
        }
    }

    /// Poin 3: `!` typed while the session is busy becomes a queued
    /// `Block::Tool`, is adopted in place by `TurnStart` + `ToolCall` without
    /// a duplicate box, and cancels to a stopped step whose replay matches.
    #[test]
    fn a_manual_command_queued_while_busy_is_adopted_in_place_and_replays_cancelled() {
        let mut d = test_driver("manual-queued-adopt");
        let mut app = App::for_test_with(json!({
            "settings": { "provider": "mimo", "model": "mimo-v2.5-pro" }
        }));
        app.busy = true;
        app.input = "! echo hi".into();
        app.cursor = app.input.len();
        app.submit(&mut d);

        // 1. It is on screen as its own queued step, not a chat box.
        assert_eq!(app.composition.submits.len(), 0, "the submit was sent");
        let queued_tool = app
            .blocks
            .iter()
            .find_map(Block::tool)
            .expect("the queued manual step");
        assert_eq!(queued_tool.state, ToolState::Queued);
        assert!(queued_tool.is_manual_shell());
        assert!(!app.blocks.iter().any(|b| matches!(b, Block::User { .. })));
        let queued = app
            .queued_prompt
            .as_ref()
            .expect("the command waits its turn");
        assert_eq!(queued.steers.len(), 1);
        assert!(queued.steers[0].manual_shell);
        app.recount();
        assert_eq!(app.turns, 0, "a queued command has not opened a turn");

        // 2. `TurnStart` adopts that very block and `ToolCall` settles it.
        let session = app.session.unwrap();
        app.on_event(Event::TurnStart {
            session,
            turn: 7,
            text: Some("! echo hi".into()),
            notification: false,
            media: Vec::new(),
            at: 1,
        });
        assert_eq!(app.blocks.len(), 1, "adopted in place, no duplicate box");
        assert!(!app.blocks.iter().any(|b| matches!(b, Block::User { .. })));
        assert!(app.queued_prompt.is_none(), "the steer was recognised");
        assert_eq!(app.blocks[0].tool().unwrap().id, "manual-1-7");
        assert_eq!(app.blocks[0].tool().unwrap().state, ToolState::Queued);
        app.recount();
        assert_eq!(app.turns, 1, "the adopted step is its own turn");

        app.on_event(Event::ToolCall {
            session,
            id: "manual-1-7".into(),
            name: "terminal_use".into(),
            action: runeengine::session::manual_shell::USER_COMMAND_ACTION.into(),
            args: json!({
                "action": runeengine::session::manual_shell::USER_COMMAND_ACTION,
                "command": "echo hi",
            }),
            at: 1_000,
        });
        assert_eq!(app.blocks.len(), 1, "ToolCall settles the adopted step");
        let tool = app.blocks[0].tool().unwrap();
        assert_eq!(tool.state, ToolState::Running);
        assert!(tool.started.is_some());

        // 3. Esc stops the running step.
        app.on_key(input::Key::Esc, &mut d);
        assert!(app.stop_armed, "first Esc arms the stop");
        app.on_key(input::Key::Esc, &mut d);
        assert_eq!(app.blocks[0].tool().unwrap().state, ToolState::Stopped);

        // 4. A second command cancelled while still queued says so, and the
        //    replay reconstructs both exactly.
        app.input = "! echo two".into();
        app.cursor = app.input.len();
        app.submit(&mut d);
        app.on_event(Event::TurnStart {
            session,
            turn: 8,
            text: Some("! echo two".into()),
            notification: false,
            media: Vec::new(),
            at: 2,
        });
        assert_eq!(app.blocks.len(), 2, "the second step joined in place");
        app.on_key(input::Key::Esc, &mut d);
        app.on_key(input::Key::Esc, &mut d);
        let second = app.blocks[1].tool().unwrap();
        assert_eq!(second.state, ToolState::Stopped);
        assert_eq!(second.summary, "cancelled before running");
        assert_eq!(
            second.detail.as_ref().unwrap()["status"].as_str(),
            Some("cancelled")
        );

        let history = vec![
            json!({"id":11,"turn":7,"role":"user","content":"! echo hi","manual_shell":true,
                   "created_at":1000,"media":[],"work":{"source":11,"finished":false}}),
            json!({"id":12,"turn":8,"role":"user","content":"! echo two","manual_shell":true,
                   "created_at":2000,"media":[],"work":{"source":12,"finished":false}}),
        ];
        let mut replay = App::for_test();
        replay.load_history(&history, &[], &json!([]), &[]);
        let tools: Vec<&Tool> = replay.blocks.iter().filter_map(Block::tool).collect();
        assert_eq!(tools.len(), 2, "each cancelled command replays as a step");
        for (tool, turn) in tools.into_iter().zip([7, 8]) {
            assert_eq!(tool.id, format!("manual-1-{turn}"));
            assert_eq!(tool.state, ToolState::Stopped);
            assert_eq!(tool.summary, "cancelled before running");
            assert_eq!(
                tool.detail.as_ref().unwrap()["status"].as_str(),
                Some("cancelled")
            );
        }
        assert!(!replay
            .blocks
            .iter()
            .any(|b| matches!(b, Block::User { .. })));
        replay.recount();
        assert_eq!(replay.turns, 2);
        d.shutdown();
    }

    /// The queued `!` trails the work that precedes it (owner, 2026-12-10):
    /// steps that arrive while it waits are inserted in front of it, so the
    /// transcript reads in the engine's order — the command runs after this
    /// turn's steps — instead of freezing at the position it was typed at.
    #[test]
    fn a_queued_manual_shell_trails_the_steps_that_follow_it() {
        let mut d = test_driver("manual-queued-trails");
        let mut app = App::for_test_with(json!({
            "settings": { "provider": "mimo", "model": "mimo-v2.5-pro" }
        }));
        app.busy = true;
        app.input = "! echo hi".into();
        app.cursor = app.input.len();
        app.submit(&mut d);
        let session = app.session.unwrap();

        // Steps of the still-running turn arrive after the command was typed
        // and land in front of it, not after it.
        for id in ["call-1", "call-2"] {
            app.on_event(Event::ToolCall {
                session,
                id: id.into(),
                name: "inspect_file".into(),
                action: "read a file".into(),
                args: json!({"action": "read a file", "path": "a.txt"}),
                at: 10,
            });
        }
        let order: Vec<&str> = app
            .blocks
            .iter()
            .map(|block| match block {
                Block::Tool(tool) if tool.is_manual_shell() => "manual",
                Block::Tool(tool) => tool.name.as_str(),
                _ => "other",
            })
            .collect();
        assert_eq!(order, ["inspect_file", "inspect_file", "manual"]);
        let queued = app.queued_prompt.as_ref().expect("the command still waits");
        assert_eq!(queued.first_user_block, 2, "the section moved with it");

        // Adoption still finds it where it now sits, with no duplicate box.
        app.on_event(Event::TurnStart {
            session,
            turn: 7,
            text: Some("! echo hi".into()),
            notification: false,
            media: Vec::new(),
            at: 1,
        });
        assert!(app.queued_prompt.is_none(), "the steer was recognised");
        assert_eq!(app.blocks.len(), 3, "adopted in place, no duplicate box");
        let adopted = app.blocks[2].tool().expect("the command's step");
        assert!(adopted.is_manual_shell());
        assert_eq!(adopted.id, "manual-1-7");
        d.shutdown();
    }

    /// Poin 6: the shared-draft signal pulls a peer's edit without erasing
    /// local typing, follows a promotion into its session, and adopts a
    /// generation bump that is not a promotion while keeping every keystroke.
    #[test]
    fn draft_signal_keeps_local_typing_and_follows_a_promotion() {
        let name = "draft-signal-follow";
        let mut d = test_driver(name);
        let project = runeengine::platform::canonical(&std::env::temp_dir()).unwrap();
        let opened = d
            .local(Command::DraftOpen {
                id: 0,
                project: project.to_string_lossy().into_owned(),
                token: None,
            })
            .expect("the draft opens");
        let mut app = App::for_test();
        app.session = None;
        app.project = project.to_string_lossy().into_owned();
        app.take_draft(
            serde_json::from_value(opened["draft"].clone()).expect("a draft"),
            opened.get("settings").cloned(),
        );
        app.composition.ready = true;
        app.input = "typing in B".into();
        app.cursor = app.input.len();
        assert!(app.sync_composer(&mut d, true), "the seed draft saves");

        let root = std::env::temp_dir()
            .join("rune-test")
            .join(format!("rune-{name}-{}", std::process::id()));
        let registry: Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("drafts.json")).expect("registry"),
        )
        .expect("valid registry");
        let key = registry["projects"]
            .as_object()
            .and_then(|projects| projects.keys().next())
            .cloned()
            .expect("the draft was saved under its project key");
        std::fs::create_dir_all(root.join("run")).unwrap();
        let write_signal = |generation: u64, revision: u64, session: Option<i64>| {
            std::fs::write(
                root.join("run").join(format!("{key}.gen")),
                serde_json::to_vec(&json!({
                    "generation": generation,
                    "revision": revision,
                    "session": session,
                }))
                .unwrap(),
            )
            .unwrap();
        };

        // 1. A newer revision pulls the shared draft; local typing survives.
        let draft = app.composition.draft.clone().expect("the draft");
        write_signal(draft.generation, draft.composer.revision + 1, None);
        app.composition.generation_checked = None;
        app.poll_draft_signal(&mut d);
        assert!(
            app.awaiting
                .values()
                .any(|w| matches!(w, Awaiting::DraftOpened)),
            "a newer revision pulls the shared draft"
        );
        while !app.awaiting.is_empty() {
            let event = d
                .events
                .recv_timeout(Duration::from_secs(10))
                .expect("the engine answers");
            app.on_event(event);
        }
        assert_eq!(app.input, "typing in B", "peer sync must not erase typing");

        // 2. A generation bump carrying a promoted session attaches this
        //    window to that session (auto-follow).
        let draft = app.composition.draft.clone().expect("the draft");
        write_signal(draft.generation + 1, 0, Some(77));
        app.composition.generation_checked = None;
        app.poll_draft_signal(&mut d);
        assert_eq!(
            app.pending_session_switch,
            Some((77, None)),
            "DraftCheck with a promoted session attaches this window to it"
        );
        assert!(app.transition.as_ref().is_some_and(|t| !t.is_panel));
        assert_eq!(app.input, "typing in B", "the switch has not run yet");

        // 3. A generation bump without a promotion adopts the generation and
        //    keeps every keystroke.
        app.pending_session_switch = None;
        app.transition = None;
        let draft = app.composition.draft.clone().expect("the draft");
        write_signal(draft.generation + 2, 0, None);
        app.composition.generation_checked = None;
        app.poll_draft_signal(&mut d);
        assert_eq!(
            app.composition
                .draft
                .as_ref()
                .expect("the draft")
                .generation,
            draft.generation + 2
        );
        assert_eq!(app.input, "typing in B", "local typing survives the bump");
        assert!(app.pending_session_switch.is_none());
        d.shutdown();
    }

    /// Poin 6: a peer's draft edit in the same generation merges with what is
    /// typed here instead of replacing either side.
    #[test]
    fn a_peer_draft_edit_merges_with_local_typing() {
        let mut app = App::for_test();
        app.session = None;
        app.project = "/tmp".into();
        let base = runeengine::store::composer::Composer {
            revision: 3,
            ..Default::default()
        };
        app.restore_composer(base.clone(), true);
        let mut incoming = runeengine::store::drafts::Draft {
            token: "tok".into(),
            project: "/tmp".into(),
            generation: 1,
            updated_at: 0,
            promoted_session: None,
            composer: base.clone(),
            history: Vec::new(),
        };
        app.composition.draft = Some(incoming.clone());
        app.input = "local".into();
        app.cursor = app.input.len();

        incoming.composer.revision = 4;
        incoming.composer.text = "peer".into();
        app.take_draft(incoming, None);

        let merged = app.input.clone();
        assert!(merged.contains("local"), "local typing survived: {merged}");
        assert!(merged.contains("peer"), "the peer's edit arrived: {merged}");
        assert_eq!(app.composition.authoritative.revision, 4);
    }

    #[test]
    fn sub_agent_view_replays_live_events_including_orchestrator_prompt() {
        let mut app = App::for_test();
        app.session = Some(7);
        app.viewing_sub_agent = Some("sa_1".into());
        let ev1 = serde_json::to_value(Event::TurnStart {
            session: 7,
            turn: 1,
            text: Some("Audit module X thoroughly".into()),
            notification: false,
            media: Vec::new(),
            at: 1_700_000_000_000,
        })
        .unwrap();
        let ev2 = serde_json::to_value(Event::Text {
            session: 7,
            delta: "Inspecting module X...".into(),
        })
        .unwrap();
        let view = serde_json::json!({
            "history": [],
            "toolcalls": [],
            "tasks": [],
            "turn_usage": [],
            "compactions": [],
            "live": {
                "events": [ev1, ev2]
            }
        });
        app.apply_view(&view);
        assert!(
            app.blocks.iter().any(
                |b| matches!(b, Block::User { text, .. } if text == "Audit module X thoroughly")
            ),
            "sub-agent live view must replay orchestrator prompt from live.events (blocks={})",
            app.blocks.len()
        );
        assert!(
            app.blocks.iter().any(
                |b| matches!(b, Block::Text { text } if text.contains("Inspecting module X..."))
            ),
            "sub-agent live view must replay active streaming text (blocks={})",
            app.blocks.len()
        );
    }

    #[test]
    fn queued_notification_stays_pinned_below_inflight_stream_and_adopts_at_turn_start() {
        let mut app = App::for_test();
        app.session = Some(1);
        app.stored_turn = 1;
        app.on_event(Event::TurnStart {
            session: 1,
            turn: 1,
            text: Some("Run build".into()),
            notification: false,
            media: Vec::new(),
            at: 1000,
        });
        app.on_event(Event::Text {
            session: 1,
            delta: "Working part 1".into(),
        });
        // Background notification arrives while turn 1 is still in flight.
        app.on_event(Event::Notification {
            session: 1,
            text: "<system_notification>\nShell bg_1 exited 0\n</system_notification>".into(),
            at: 2000,
        });
        // More in-flight streaming arrives after the notification.
        app.on_event(Event::Text {
            session: 1,
            delta: " and part 2".into(),
        });
        assert_eq!(app.queued_notifications.len(), 1);
        assert!(
            matches!(app.blocks.last(), Some(Block::Notification { text, .. }) if text.contains("bg_1")),
            "notification must stay pinned below in-flight stream (blocks={})",
            app.blocks.len()
        );
        assert!(
            matches!(&app.blocks[app.blocks.len() - 2], Block::Text { text } if text == "Working part 1 and part 2"),
            "in-flight text must stay above pinned notification (blocks={})",
            app.blocks.len()
        );

        // Engine drains the notification sharing the active turn number (`turn == stored_turn`).
        app.on_event(Event::TurnStart {
            session: 1,
            turn: 1,
            text: Some("<system_notification>\nShell bg_1 exited 0\n</system_notification>".into()),
            notification: true,
            media: Vec::new(),
            at: 3000,
        });
        assert!(
            app.queued_notifications.is_empty(),
            "notification must be adopted even when turn <= stored_turn"
        );
        // Subsequent model response goes AFTER the adopted notification.
        app.on_event(Event::Text {
            session: 1,
            delta: "Noted bg_1 finished.".into(),
        });
        let kinds: Vec<&str> = app
            .blocks
            .iter()
            .map(|b| match b {
                Block::Text { .. } => "text",
                Block::Notification { .. } => "notif",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, vec!["text", "notif", "text"]);
    }

    #[test]
    fn withdrawn_notification_removes_ghost_block_and_later_tools_follow_the_stream() {
        let mut app = App::for_test();
        app.session = Some(1);
        app.stored_turn = 0;
        let wake = "<system_notification>\nSub-agent web-es finished\n</system_notification>";
        app.on_event(Event::TurnStart {
            session: 1,
            turn: 1,
            text: Some("Run workers".into()),
            notification: false,
            media: Vec::new(),
            at: 1000,
        });
        app.on_event(Event::Text {
            session: 1,
            delta: "Working part 1".into(),
        });
        app.on_event(Event::Notification {
            session: 1,
            text: wake.into(),
            at: 2000,
        });
        app.on_event(Event::Text {
            session: 1,
            delta: " and part 2".into(),
        });
        assert_eq!(app.queued_notifications.len(), 1);
        assert!(matches!(
            app.blocks.last(),
            Some(Block::Notification { .. })
        ));

        // Engine withdraws the queued wake because sub_agent_status reported it directly.
        app.on_event(Event::NotificationWithdrawn {
            session: 1,
            text: wake.into(),
        });
        assert!(app.queued_notifications.is_empty());
        assert!(!app.notified.iter().any(|shown| shown == wake));
        assert!(
            app.blocks
                .iter()
                .all(|b| !matches!(b, Block::Notification { .. })),
            "withdrawn notification must leave no ghost block: {:?}",
            app.blocks.len()
        );

        // A later tool call is appended after the stream, never pinned above a ghost wake.
        app.on_event(Event::ToolCall {
            session: 1,
            id: "t_after".into(),
            name: "terminal_use".into(),
            action: "run tests".into(),
            args: serde_json::json!({"action": "run tests", "command": "cargo test"}),
            at: 3000,
        });
        let kinds: Vec<&str> = app
            .blocks
            .iter()
            .map(|b| match b {
                Block::User { .. } => "user",
                Block::Text { .. } => "text",
                Block::Tool(_) => "tool",
                Block::Notification { .. } => "notif",
                _ => "other",
            })
            .collect();
        assert_eq!(
            kinds,
            vec!["user", "text", "tool"],
            "tool call must come after the streamed text once the notification is withdrawn"
        );
    }

    #[test]
    fn withdrawn_notification_shifts_queued_steer_and_remaining_notification_indices() {
        let mut app = App::for_test();
        app.session = Some(3);
        let wake_a = "<system_notification>A</system_notification>";
        let wake_b = "<system_notification>B</system_notification>";
        app.on_event(Event::Text {
            session: 3,
            delta: "Working".into(),
        });
        app.push_queued_steer(
            Block::user_timed("Steer", Some("10:00".into()), Vec::new()),
            QueuedSteer {
                text: "Steer".into(),
                manual_shell: false,
                remote: false,
                pending_id: None,
            },
        );
        app.on_event(Event::Notification {
            session: 3,
            text: wake_a.into(),
            at: 10,
        });
        app.on_event(Event::Notification {
            session: 3,
            text: wake_b.into(),
            at: 11,
        });
        assert_eq!(app.queued_prompt.as_ref().unwrap().first_user_block, 1);
        assert_eq!(app.queued_notifications[0].block_idx, 2);
        assert_eq!(app.queued_notifications[1].block_idx, 3);

        app.on_event(Event::NotificationWithdrawn {
            session: 3,
            text: wake_a.into(),
        });
        assert_eq!(app.queued_notifications.len(), 1);
        assert_eq!(app.queued_notifications[0].text, wake_b);
        assert_eq!(
            app.queued_notifications[0].block_idx, 2,
            "remaining notification index must shift left after removal"
        );
        assert_eq!(app.queued_prompt.as_ref().unwrap().first_user_block, 1);
        assert!(matches!(&app.blocks[2], Block::Notification { text, .. } if text == wake_b));
    }

    #[test]
    fn queued_prompt_and_queued_notifications_preserve_exact_indices_in_both_orders() {
        // Order 1: user steer queued first, then background notification arrives;
        // engine drains notification first, then user steer.
        let mut app = App::for_test();
        app.session = Some(1);
        app.stored_turn = 1;
        app.on_event(Event::Text {
            session: 1,
            delta: "Stream A".into(),
        });
        app.push_queued_steer(
            Block::user_timed("Follow-up steer", Some("10:00".into()), Vec::new()),
            QueuedSteer {
                text: "Follow-up steer".into(),
                manual_shell: false,
                remote: false,
                pending_id: None,
            },
        );
        app.on_event(Event::Notification {
            session: 1,
            text: "<system_notification>\nJob 1 done\n</system_notification>".into(),
            at: 2000,
        });
        // Stream continues in flight: must insert above both steer and notification.
        app.on_event(Event::Text {
            session: 1,
            delta: " + more".into(),
        });
        assert_eq!(app.queued_prompt.as_ref().unwrap().first_user_block, 1);
        assert_eq!(app.queued_notifications[0].block_idx, 2);

        // Engine drains notification first -> relocates above queued steer.
        app.on_event(Event::TurnStart {
            session: 1,
            turn: 1,
            text: Some("<system_notification>\nJob 1 done\n</system_notification>".into()),
            notification: true,
            media: Vec::new(),
            at: 2500,
        });
        assert!(app.queued_notifications.is_empty());
        assert_eq!(
            app.queued_prompt.as_ref().unwrap().first_user_block,
            2,
            "first_user_block must shift right after notification adoption"
        );
        // Response to notification inserts above queued steer.
        app.on_event(Event::Text {
            session: 1,
            delta: "Ack job 1".into(),
        });
        assert_eq!(app.queued_prompt.as_ref().unwrap().first_user_block, 3);
        // Engine drains steer -> adopts at exact index 3.
        app.on_event(Event::TurnStart {
            session: 1,
            turn: 2,
            text: Some("Follow-up steer".into()),
            notification: false,
            media: Vec::new(),
            at: 3000,
        });
        assert!(app.queued_prompt.is_none());
        let order1: Vec<&str> = app
            .blocks
            .iter()
            .map(|b| match b {
                Block::Text { text } if text.starts_with("Stream A") => "stream1",
                Block::Notification { .. } => "notif",
                Block::Text { text } if text == "Ack job 1" => "stream2",
                Block::User { text, .. } if text == "Follow-up steer" => "steer",
                _ => "other",
            })
            .collect();
        assert_eq!(order1, vec!["stream1", "notif", "stream2", "steer"]);

        // Order 2: background notification arrives first, then user steer is queued;
        // stream emits more text, then engine drains notification, then steer.
        let mut app2 = App::for_test();
        app2.session = Some(2);
        app2.stored_turn = 1;
        app2.on_event(Event::Text {
            session: 2,
            delta: "Stream B".into(),
        });
        app2.on_event(Event::Notification {
            session: 2,
            text: "<system_notification>\nJob 2 done\n</system_notification>".into(),
            at: 2000,
        });
        app2.push_queued_steer(
            Block::user_timed("Second steer", Some("10:01".into()), Vec::new()),
            QueuedSteer {
                text: "Second steer".into(),
                manual_shell: false,
                remote: false,
                pending_id: None,
            },
        );
        app2.on_event(Event::Text {
            session: 2,
            delta: " + tail".into(),
        });
        assert_eq!(app2.queued_notifications[0].block_idx, 1);
        assert_eq!(app2.queued_prompt.as_ref().unwrap().first_user_block, 2);

        app2.on_event(Event::TurnStart {
            session: 2,
            turn: 1,
            text: Some("<system_notification>\nJob 2 done\n</system_notification>".into()),
            notification: true,
            media: Vec::new(),
            at: 2500,
        });
        assert!(app2.queued_notifications.is_empty());
        assert_eq!(app2.queued_prompt.as_ref().unwrap().first_user_block, 2);
        app2.on_event(Event::Text {
            session: 2,
            delta: "Ack job 2".into(),
        });
        assert_eq!(app2.queued_prompt.as_ref().unwrap().first_user_block, 3);
        app2.on_event(Event::TurnStart {
            session: 2,
            turn: 2,
            text: Some("Second steer".into()),
            notification: false,
            media: Vec::new(),
            at: 3000,
        });
        assert!(app2.queued_prompt.is_none());
        let order2: Vec<&str> = app2
            .blocks
            .iter()
            .map(|b| match b {
                Block::Text { text } if text.starts_with("Stream B") => "stream1",
                Block::Notification { .. } => "notif",
                Block::Text { text } if text == "Ack job 2" => "stream2",
                Block::User { text, .. } if text == "Second steer" => "steer",
                _ => "other",
            })
            .collect();
        assert_eq!(order2, vec!["stream1", "notif", "stream2", "steer"]);
    }

    /// The stored conversation already draws a background notification. A view
    /// reload that replays the engine's `turn_start` — and, for a wake raised
    /// mid-run, the `notification` that carried it — must consume the entry
    /// recorded from history instead of drawing the block a second time.
    #[test]
    fn replayed_notification_events_draw_the_stored_block_only_once() {
        let framed = "<system_notification>\nShell bg_1 exited 0\n</system_notification>";
        let count = |app: &App| {
            app.blocks
                .iter()
                .filter(|b| matches!(b, Block::Notification { text, .. } if text.contains("bg_1")))
                .count()
        };

        // Idle path: the notification opens its own turn, so only the drain's
        // `turn_start { notification: true }` is replayed after the row was
        // stored — drawing it again would duplicate the stored block.
        let mut idle = App::for_test();
        let session = idle.session.unwrap();
        idle.apply_view(&serde_json::json!({
            "session": session,
            "history": [
                {"id": 1, "turn": 1, "role": "user", "content": "start the task",
                 "media": [], "created_at": 1_791_000_000_000i64},
                {"id": 2, "turn": 1, "role": "context", "content": framed,
                 "context": {"kind": "notification", "name": "background"},
                 "media": [], "created_at": 1_791_000_100_000i64}
            ],
            "toolcalls": [],
            "live": {"first_turn": null, "events": [
                serde_json::to_value(Event::TurnStart {
                    session,
                    turn: 1,
                    text: Some(framed.to_string()),
                    notification: true,
                    media: Vec::new(),
                    at: 1_791_000_100_000,
                })
                .unwrap()
            ]},
        }));
        assert_eq!(
            count(&idle),
            1,
            "stored block plus replayed turn_start draws once (blocks={})",
            idle.blocks.len()
        );

        // Busy path: the wake was raised (`notification` event, pinned for the
        // UI) and drained into the active turn; both replay after the row was
        // stored, in the order the engine emitted them.
        let mut busy = App::for_test();
        let session = busy.session.unwrap();
        busy.apply_view(&serde_json::json!({
            "session": session,
            "history": [
                {"id": 1, "turn": 1, "role": "user", "content": "start the task",
                 "media": [], "created_at": 1_791_000_000_000i64},
                {"id": 2, "turn": 1, "role": "context", "content": framed,
                 "context": {"kind": "notification", "name": "background"},
                 "media": [], "created_at": 1_791_000_200_000i64}
            ],
            "toolcalls": [],
            "live": {"first_turn": null, "events": [
                serde_json::to_value(Event::Notification {
                    session,
                    text: framed.to_string(),
                    at: 1_791_000_100_000,
                })
                .unwrap(),
                serde_json::to_value(Event::TurnStart {
                    session,
                    turn: 1,
                    text: Some(framed.to_string()),
                    notification: true,
                    media: Vec::new(),
                    at: 1_791_000_200_000,
                })
                .unwrap()
            ]},
        }));
        assert_eq!(
            count(&busy),
            1,
            "stored block plus replayed notification and turn_start draws once (blocks={})",
            busy.blocks.len()
        );
        assert!(
            busy.queued_notifications.is_empty(),
            "the replayed wake must not re-queue an already stored block"
        );
        assert!(
            !busy.notified.iter().any(|t| t.contains("bg_1")),
            "the replayed turn_start must consume the entry recorded from history"
        );
    }

    /// One wake, one box — even when the view hears it twice: the engine's
    /// tail replayed after a reconnect delivered the same wake as a second
    /// delivery, and the adoption that draws without a prior record used to
    /// leave nothing for the second one to consume (owner, 2026-12-09).
    #[test]
    fn a_notification_that_reaches_the_view_twice_draws_one_box() {
        let text = "<system_notification>\nShell bg_1 exited 0\n</system_notification>";
        let mut app = App::for_test();
        app.session = Some(1);
        app.stored_turn = 1;
        let count = |app: &App| {
            app.blocks
                .iter()
                .filter(|b| matches!(b, Block::Notification { .. }))
                .count()
        };
        // The wake opening its own turn draws through adoption, with nothing
        // recorded yet.
        app.on_event(Event::TurnStart {
            session: 1,
            turn: 1,
            text: Some(text.into()),
            notification: true,
            media: Vec::new(),
            at: 1000,
        });
        assert_eq!(count(&app), 1, "the wake draws its one box");
        // The same wake heard again as a live event...
        app.on_event(Event::Notification {
            session: 1,
            text: text.into(),
            at: 1001,
        });
        // ...and again as the drain that follows.
        app.on_event(Event::TurnStart {
            session: 1,
            turn: 1,
            text: Some(text.into()),
            notification: true,
            media: Vec::new(),
            at: 1002,
        });
        assert_eq!(count(&app), 1, "one wake, one box");
        // The record lives exactly as long as the run: after `done` a later
        // identical wake is new again.
        app.on_event(Event::Done {
            session: 1,
            turn: 1,
            stop: runeengine::proto::StopReason::End,
        });
        assert!(
            !app.notified.iter().any(|t| t.contains("bg_1")),
            "done ends the run's records"
        );
    }

    #[test]
    fn window_leaves_the_upgrade_to_its_attached_host_until_the_host_moves() {
        assert!(
            host_will_upgrade(true, false, runeengine::VERSION),
            "an attached host that has not moved yet shows Updating Rune first"
        );
        assert!(
            !host_will_upgrade(false, false, runeengine::VERSION),
            "without a host the window follows the installed build itself"
        );
        assert!(
            !host_will_upgrade(true, true, runeengine::VERSION),
            "after HostUpgrading the window follows its host"
        );
        assert!(
            !host_will_upgrade(true, false, "99.0.0"),
            "a host already on a later release is followed directly"
        );
    }

    #[test]
    fn startup_loading_spec_uses_handover_label_and_grace_delay_during_auto_update() {
        let (label, show_after, min_dwell) = startup_loading_spec(Some(42), None, true);
        assert_eq!(label, "Finishing update");
        assert!(
            !label.contains("Loading session"),
            "handover must not flash 'Loading session': {label}"
        );
        assert_eq!(
            show_after,
            Duration::ZERO,
            "the startup handover already painted Finishing update before opening the engine"
        );
        assert_eq!(min_dwell, Duration::ZERO);
        let newer = crate::build::BuildInfo {
            version: "0.13.2".to_string(),
            commit: Some("aaaaaaa".to_string()),
        };
        assert_eq!(
            updating_rune_label("0.13.1", "57800f1", Some(&newer)),
            "Updating Rune 0.13.1 > 0.13.2"
        );
        assert_eq!(
            updating_rune_label("0.13.1", "57800f1", None),
            "Updating Rune"
        );
        let same = crate::build::BuildInfo {
            version: "0.13.1".to_string(),
            commit: Some("1c97e26".to_string()),
        };
        assert_eq!(
            updating_rune_label("0.13.1", "57800f1", Some(&same)),
            "Updating Rune 0.13.1 (57800f1) > 0.13.1 (1c97e26)"
        );
        let no_commit = crate::build::BuildInfo {
            version: "0.13.1".to_string(),
            commit: None,
        };
        assert_eq!(
            updating_rune_label("0.13.1", "57800f1", Some(&no_commit)),
            "Updating Rune"
        );
        assert!(
            !updating_rune_label("0.13.1", "57800f1", Some(&newer)).ends_with('…')
                && !updating_rune_label("0.13.1", "57800f1", Some(&same)).ends_with('…'),
            "the spinner is the progress mark; update labels carry no ellipsis"
        );

        let (label_resume, show_resume, dwell_resume) = startup_loading_spec(Some(42), None, false);
        assert_eq!(label_resume, "Loading session #42…");
        assert_eq!(show_resume, Duration::ZERO);
        assert_eq!(dwell_resume, Duration::from_millis(80));

        let (label_branch, _, _) = startup_loading_spec(Some(42), Some("exp"), false);
        assert_eq!(label_branch, "Loading session #42 (branch exp)…");

        let (label_fresh, show_fresh, dwell_fresh) = startup_loading_spec(None, None, false);
        assert_eq!(label_fresh, "Starting Rune…");
        assert_eq!(show_fresh, Duration::ZERO);
        assert_eq!(dwell_fresh, Duration::ZERO);
    }
}
