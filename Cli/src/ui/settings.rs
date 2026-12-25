//! Full-screen preferences: hierarchical navigation, one editor, acknowledged writes.
//! Page ancestry is explicit. Esc cancels an editor, then returns to its parent;
//! it never shortcuts a provider detail page directly to Overview.

use super::ansi::{self, ACCENT, BOLD, MUTED, OK, REMOVED, RESET, RULE, TEXT, WARN};
use super::draw::{thousands, Hit, Sink};
use super::input::Key;
use super::{panels, theme, App, Awaiting, Panel};
use crate::driver::Driver;
use runeengine::settings::services::Service;
use runeengine::Command;
use serde_json::Value;
use std::collections::HashMap;
use std::time::Instant;

#[path = "settings_web.rs"]
mod web_ui;
use web_ui::{
    access_rows as service_access_rows, add_rows as web_add_rows,
    provider_rows as web_provider_rows,
};

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Page {
    #[default]
    Overview,
    Models,
    Generation,
    SubAgentModels,
    Connections,
    Provider(String),
    AddProvider,
    Setup(String),
    Appearance,
    Runtime,
    Themes,
    Tools,
    WebProviders {
        service: Service,
    },
    AddWebProvider {
        service: Service,
    },
    ModelConfig {
        provider: String,
        model: String,
    },
    ModelTierPricing {
        provider: String,
        model: String,
    },
    ModelBusyPricing {
        provider: String,
        model: String,
    },
}

pub const SECTIONS: &[(&str, Page)] = &[
    ("Overview", Page::Overview),
    ("Models", Page::Models),
    ("Generation", Page::Generation),
    ("Connections", Page::Connections),
    ("Runtime", Page::Runtime),
    ("Tools", Page::Tools),
    ("Appearance", Page::Appearance),
];

impl Page {
    fn parent(&self) -> Option<Page> {
        match self {
            Self::Overview => None,
            Self::SubAgentModels => Some(Self::Generation),
            Self::Provider(_) | Self::AddProvider => Some(Self::Connections),
            Self::Setup(_) => Some(Self::AddProvider),
            Self::Themes => Some(Self::Appearance),
            Self::Tools | Self::Runtime | Self::Appearance => Some(Self::Overview),
            Self::ModelConfig { .. } => Some(Self::Models),
            Self::ModelTierPricing { provider, model } => Some(Self::ModelConfig {
                provider: provider.clone(),
                model: model.clone(),
            }),
            Self::ModelBusyPricing { provider, model } => Some(Self::ModelConfig {
                provider: provider.clone(),
                model: model.clone(),
            }),
            Self::WebProviders { .. } => Some(Self::Tools),
            Self::AddWebProvider { service } => Some(Self::WebProviders { service: *service }),
            _ => Some(Self::Overview),
        }
    }

    fn title(&self) -> &str {
        match self {
            Self::Overview => "Overview",
            Self::Models => "Models",
            Self::Generation => "Generation",
            Self::SubAgentModels => "Sub-agent models",
            Self::Connections => "Connections",
            Self::Runtime => "Runtime",
            Self::Provider(name) | Self::Setup(name) => name,
            Self::AddProvider => "Add connection",
            Self::Appearance => "Appearance",
            Self::Themes => "Color theme",
            Self::Tools => "Tools",
            Self::WebProviders { service } => service_title(*service),
            Self::AddWebProvider { .. } => "Add provider",
            Self::ModelConfig { model, .. } => model.as_str(),
            Self::ModelTierPricing { .. } => "Context tiered pricing",
            Self::ModelBusyPricing { .. } => "Peak hours pricing",
        }
    }

    fn tab(&self) -> usize {
        match self {
            Self::Overview => 0,
            Self::Models
            | Self::ModelConfig { .. }
            | Self::ModelTierPricing { .. }
            | Self::ModelBusyPricing { .. } => 1,
            Self::Generation => 2,
            Self::Connections | Self::Provider(_) | Self::AddProvider | Self::Setup(_) => 3,
            Self::Runtime => 4,
            Self::Tools | Self::WebProviders { .. } | Self::AddWebProvider { .. } => 5,
            Self::Appearance | Self::Themes => 6,
            Self::SubAgentModels => 2,
        }
    }
}

#[derive(Default, Clone)]
pub struct Location {
    pub page: Page,
    pub row: usize,
    pub query: String,
    pub cursor: usize,
    pub(super) editing: super::editing::State,
    pub provider: String,
    pub focus: ModelFocus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ModelFocus {
    Providers,
    #[default]
    Search,
    List,
}

const INLINE_SAVE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(350);

#[derive(Clone, Debug)]
pub(crate) struct DeferredApply {
    pub key: String,
    pub value: String,
    pub due: Instant,
}

#[derive(Clone, Debug)]
pub(crate) struct DeferredConfig {
    pub key: String,
    pub value: Value,
    pub due: Instant,
}

#[derive(Clone, Debug)]
pub struct ShortcutCapture {
    pub id: String,
    pub title: String,
    pub default_chord: String,
    pub detected: Option<String>,
    pub error: Option<String>,
}

#[derive(Default)]
pub struct State {
    /// What a vendor offered when last asked (`service.options`): routes, zones.
    offered: Value,
    pub location: Location,
    parents: Vec<Location>,
    pub tabs: bool,
    pub editor: Option<Editor>,
    pub shortcut_capture: Option<ShortcutCapture>,
    pub width: usize,
    pub height: usize,
    text_rows: Vec<super::editor::Row>,
    notice: Option<Notice>,
    health: HashMap<String, Notice>,
    pub(super) pending: Option<u64>,
    pub(super) catalogue_pending: Option<(u64, String)>,
    pub(super) sub_agent_draft: Option<Vec<(String, String, bool)>>,
    pub(crate) serial: u64,
    pub(crate) deferred_apply: Vec<DeferredApply>,
    pub(crate) deferred_config: Vec<DeferredConfig>,
    pub(crate) in_flight_apply: HashMap<String, (u64, String)>,
    setup: Option<ProviderDraft>,
}

impl State {
    pub(crate) fn has_deferred_apply(&self) -> bool {
        !self.deferred_apply.is_empty()
    }

    pub(crate) fn has_in_flight_apply(&self) -> bool {
        !self.in_flight_apply.is_empty()
    }

    pub(crate) fn has_deferred_config(&self, key: &str) -> bool {
        self.deferred_config.iter().any(|item| item.key == key)
    }

    pub(super) fn expire_notice(&mut self, now: Instant) -> bool {
        if self.notice.as_ref().is_some_and(|n| {
            n.tone != Tone::Busy
                && now.saturating_duration_since(n.created)
                    >= super::runtime_configuration().duration("ui.status_lifetime")
        }) {
            self.notice = None;
            return true;
        }
        false
    }

    /// Keep the shared ancestry, including the cursor/query in every ancestor.
    pub fn navigate(&mut self, page: Page) {
        if self.editor.is_some() || self.shortcut_capture.is_some() {
            return;
        }
        let mut path = vec![page.clone()];
        while let Some(parent) = path.last().and_then(Page::parent) {
            path.push(parent);
        }
        path.reverse();
        let mut old = std::mem::take(&mut self.parents);
        old.push(std::mem::take(&mut self.location));
        let common = path
            .iter()
            .zip(&old)
            .take_while(|(page, loc)| **page == loc.page)
            .count();
        let mut next: Vec<Location> = old.into_iter().take(common).collect();
        next.extend(path.into_iter().skip(common).map(|page| Location {
            page,
            ..Location::default()
        }));
        self.location = next.pop().unwrap_or_default();
        self.parents = next;
        self.tabs = false;
        if !matches!(page, Page::Setup(_)) {
            self.setup = None;
        }
        if !matches!(page, Page::SubAgentModels) {
            self.sub_agent_draft = None;
        }
    }

    /// False only at the root: the caller then closes Settings.
    pub fn back(&mut self) -> bool {
        if self.shortcut_capture.take().is_some() {
            return true;
        }
        // Closing an open field editor always steps back one level to its form/page
        // (including Add Provider Setup), never discarding the whole form draft.
        if self.editor.take().is_some() {
            return true;
        }
        // Stepping out of the top section tab bar returns focus to the current page.
        if self.tabs {
            self.tabs = false;
            return true;
        }
        // On searchable model pages, Esc first clears/leaves search focus before
        // navigating up to the parent page.
        if matches!(self.location.page, Page::Models | Page::SubAgentModels)
            && self.location.focus == ModelFocus::Search
            && !self.location.query.is_empty()
        {
            self.location.query.clear();
            self.location.cursor = 0;
            self.location.editing.reset();
            self.location.row = 0;
            return true;
        }
        if let Some(parent) = self.parents.pop() {
            let left_sub_agents =
                self.location.page == Page::SubAgentModels && parent.page != Page::SubAgentModels;
            self.location = parent;
            self.tabs = false;
            self.setup = None;
            if left_sub_agents {
                self.sub_agent_draft = None;
            }
            true
        } else {
            false
        }
    }
}

#[derive(Clone, PartialEq)]
pub enum Operation {
    Setting(Option<String>),
    Registry(String),
    Catalogue(String),
    Probe(String),
    Added(String),
    /// What a vendor offers was asked; the editor for `then` opens with it.
    Options(Field),
    /// A service connection changed; the message says how.
    Service(String),
    /// A service connection set up from Settings was checked and saved.
    Connected(String),
}

#[derive(Clone, PartialEq)]
pub struct Request {
    pub(crate) token: u64,
    pub(crate) session: Option<i64>,
    pub(crate) origin: Page,
    pub(crate) editor: Option<u64>,
    pub(crate) operation: Operation,
    /// The session settings as they were before an optimistic edit, put back
    /// if the engine refuses it — the screen must never show a knob the engine
    /// does not hold.
    pub(crate) before: Option<Value>,
}

#[derive(Clone, Debug)]
struct Notice {
    page: Page,
    text: String,
    tone: Tone,
    created: Instant,
    page_offset: usize,
}
#[derive(Clone, Copy, PartialEq, Debug)]
enum Tone {
    Good,
    Error,
    Busy,
    /// Information the person can act on — a refused key, a missing selection,
    /// a model held by a worker. Yellow, never the red of a failed operation.
    Warning,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Field {
    Knob(String),
    Global(String),
    Model,
    Key(String),
    KeyValue {
        name: String,
        key_name: String,
    },
    Timeout(String),
    SetupKeyName,
    SetupKey,
    SetupName,
    /// Which wire a custom endpoint speaks: OpenAI-shaped or Anthropic.
    SetupFormat,
    RemoveKey(String, usize),
    /// Give one key of a connection a new label.
    #[allow(dead_code)]
    RenameKey(String, usize),
    /// Set the unreadable credential store aside and start a new one.
    NewCredentialStore,
    ModelContext {
        provider: String,
        model: String,
    },
    ModelMaxOutput {
        provider: String,
        model: String,
    },
    ModelInputPrice {
        provider: String,
        model: String,
    },
    ModelOutputPrice {
        provider: String,
        model: String,
    },
    ModelCachedPrice {
        provider: String,
        model: String,
    },
    ModelExtraRate {
        provider: String,
        model: String,
        key: &'static str,
    },
    ModelTierThreshold {
        provider: String,
        model: String,
    },
    ModelTierInput {
        provider: String,
        model: String,
    },
    ModelTierOutput {
        provider: String,
        model: String,
    },
    ModelBusyInput {
        provider: String,
        model: String,
    },
    ModelBusyOutput {
        provider: String,
        model: String,
    },
    ModelReasoning {
        provider: String,
        model: String,
    },
    ModelCustomReasoning {
        provider: String,
        model: String,
    },
    ModelCustomReasoningNew {
        provider: String,
        model: String,
    },
    /// The inputs the person vouches this model may be shown, published or
    /// not: a gateway whose /models says nothing about its models is the
    /// person's to settle (owner, 2026-11-09).
    ModelModalities {
        provider: String,
        model: String,
    },
    /// Where a model connection is reached.
    BaseUrl(String),
    /// Where a service connection is reached for one service (search's
    /// address is its base URL; fetch's, for a vendor that splits them).
    ServiceUrl(String, Service),
    /// A gateway route to keep, typed by hand: what a gateway does not list
    /// may still serve (9router 0.5.99 left routes that work out of its list).
    ServiceRouteText(String, Service),
    /// Bright Data's SERP zone, picked from the account's zones.
    ServiceZone(String),
    /// Remove a service connection (its keys stay).
    RemoveService(String),
    /// A service setup: the address of the person's own server.
    SetupUrl,
}

impl Field {
    /// A field that only asks to confirm something that cannot be taken back
    /// from the screen; it opens on the answer that keeps things as they are.
    fn confirms(&self) -> bool {
        matches!(
            self,
            Field::RemoveKey(..) | Field::RemoveService(_) | Field::NewCredentialStore
        )
    }

    pub fn is_aux(&self) -> bool {
        match self {
            Field::Global(key) => ["classifier.", "compact.", "title.", "sanitizer."]
                .iter()
                .any(|p| key.starts_with(p)),
            _ => false,
        }
    }
}

/// The editor's choice list is a focus target, not an Apply button.
/// `button` is only 0..3 when the reader explicitly tabs to an action.
const CHOICES_FOCUS: usize = usize::MAX;

pub struct Editor {
    id: u64,
    field: Field,
    title: String,
    help: String,
    pub text: String,
    pub cursor: usize,
    editing: super::editing::State,
    choices: Vec<String>,
    clearable: bool,
    button: usize,
    pub confirm_apply_at: Option<std::time::Instant>,
}

impl Editor {
    fn secret(&self) -> bool {
        matches!(self.field, Field::KeyValue { .. } | Field::SetupKey)
    }
    fn confirmation(&self) -> bool {
        self.field.confirms()
    }
    pub fn is_aux(&self) -> bool {
        self.field.is_aux()
    }
    pub fn is_multi_choice(&self) -> bool {
        match &self.field {
            Field::Global(k) => k.ends_with(".excluded_tools") || k.ends_with(".context_tools"),
            Field::ModelReasoning { .. } => self.choices.iter().any(|c| c != "off" && c != "on"),
            Field::ModelCustomReasoning { .. } => true,
            Field::ModelModalities { .. } => true,
            _ => false,
        }
    }
    pub fn is_duration(&self) -> bool {
        match &self.field {
            Field::Timeout(_) => true,
            Field::Global(k) => runeengine::settings::configuration::FIELDS.iter().any(|f| {
                f.key == k && matches!(f.kind, runeengine::settings::configuration::Kind::Duration)
            }),
            _ => false,
        }
    }
    pub fn is_size(&self) -> bool {
        match &self.field {
            Field::Global(k) => runeengine::settings::configuration::FIELDS.iter().any(|f| {
                f.key == k && matches!(f.kind, runeengine::settings::configuration::Kind::Size)
            }),
            _ => false,
        }
    }
    pub fn allows_char(&self, c: char) -> bool {
        if c.is_control() {
            return false;
        }
        match &self.field {
            Field::Global(key) => {
                if let Some(field_def) = runeengine::settings::configuration::FIELDS
                    .iter()
                    .find(|f| f.key == key)
                {
                    match field_def.kind {
                        runeengine::settings::configuration::Kind::Count(..) => c.is_ascii_digit(),
                        runeengine::settings::configuration::Kind::Duration => {
                            c.is_ascii_digit()
                                || matches!(
                                    c,
                                    ' ' | 's'
                                        | 'S'
                                        | 'm'
                                        | 'M'
                                        | 'h'
                                        | 'H'
                                        | 'd'
                                        | 'D'
                                        | 'u'
                                        | 'U'
                                        | 'n'
                                        | 'N'
                                        | 'l'
                                        | 'L'
                                        | 'i'
                                        | 'I'
                                        | 't'
                                        | 'T'
                                        | 'e'
                                        | 'E'
                                        | 'a'
                                        | 'A'
                                        | 'o'
                                        | 'O'
                                        | 'r'
                                        | 'R'
                                        | 'k'
                                        | 'K'
                                )
                        }
                        runeengine::settings::configuration::Kind::Size => {
                            c.is_ascii_digit()
                                || matches!(
                                    c,
                                    ' ' | 'b'
                                        | 'B'
                                        | 'k'
                                        | 'K'
                                        | 'm'
                                        | 'M'
                                        | 'g'
                                        | 'G'
                                        | 'i'
                                        | 'I'
                                        | 'a'
                                        | 'A'
                                        | 'u'
                                        | 'U'
                                        | 't'
                                        | 'T'
                                        | 'o'
                                        | 'O'
                                        | 'n'
                                        | 'N'
                                        | 'l'
                                        | 'L'
                                )
                        }
                        runeengine::settings::configuration::Kind::Money => {
                            c.is_ascii_digit() || matches!(c, '.' | '$')
                        }
                        runeengine::settings::configuration::Kind::Bool => false,
                        _ => true,
                    }
                } else if key.ends_with("_chars")
                    || key.ends_with("_limit")
                    || key.ends_with("_turns")
                    || key.ends_with("_messages")
                {
                    c.is_ascii_digit()
                } else {
                    true
                }
            }
            Field::Timeout(_) => {
                c.is_ascii_digit()
                    || matches!(
                        c,
                        ' ' | 's'
                            | 'S'
                            | 'm'
                            | 'M'
                            | 'h'
                            | 'H'
                            | 'd'
                            | 'D'
                            | 'u'
                            | 'U'
                            | 'n'
                            | 'N'
                            | 'l'
                            | 'L'
                            | 'i'
                            | 'I'
                            | 't'
                            | 'T'
                            | 'e'
                            | 'E'
                            | 'a'
                            | 'A'
                            | 'o'
                            | 'O'
                            | 'r'
                            | 'R'
                    )
            }
            Field::Knob(key) => {
                if key == "temperature" || key == "top_p" {
                    c.is_ascii_digit() || c == '.'
                } else if key == "max_output" {
                    c.is_ascii_digit() || matches!(c, 'a' | 'A' | 'u' | 'U' | 't' | 'T' | 'o' | 'O')
                } else {
                    true
                }
            }
            Field::ModelContext { .. }
            | Field::ModelMaxOutput { .. }
            | Field::ModelTierThreshold { .. } => c.is_ascii_digit(),
            Field::ModelInputPrice { .. }
            | Field::ModelOutputPrice { .. }
            | Field::ModelCachedPrice { .. }
            | Field::ModelTierInput { .. }
            | Field::ModelTierOutput { .. }
            | Field::ModelBusyInput { .. }
            | Field::ModelBusyOutput { .. }
            | Field::ModelExtraRate { .. } => c.is_ascii_digit() || c == '.',
            _ => true,
        }
    }
    pub fn is_confirming_apply(&self) -> bool {
        if let Some(t) = self.confirm_apply_at {
            t.elapsed() < std::time::Duration::from_secs(3)
        } else {
            false
        }
    }
    pub fn remaining_confirm_secs(&self) -> u64 {
        if let Some(t) = self.confirm_apply_at {
            let elapsed = t.elapsed();
            if elapsed < std::time::Duration::from_secs(3) {
                3_u64.saturating_sub(elapsed.as_secs())
            } else {
                0
            }
        } else {
            0
        }
    }
}

fn aux_model_spec(app: &App, role: &str) -> (String, String, Option<u64>, Option<u64>) {
    let key = format!("{role}.model");
    let val = key
        .split('.')
        .fold(&app.settings["configuration"], |v, k| &v[k]);
    let (p_name, m_id) = if val.is_null() {
        (
            app.provider().to_string(),
            app.settings["settings"]["model"]
                .as_str()
                .unwrap_or_else(|| app.model())
                .to_string(),
        )
    } else if val.is_object() {
        let p = val
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or(app.provider())
            .to_string();
        let m = val
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_else(|| app.model())
            .to_string();
        (p, m)
    } else if let Some(s) = val.as_str() {
        let s = s.trim();
        if s.is_empty() || s == "null" || s == "inherit" || s == "default" {
            (
                app.provider().to_string(),
                app.settings["settings"]["model"]
                    .as_str()
                    .unwrap_or_else(|| app.model())
                    .to_string(),
            )
        } else if let Some((p, m)) = s.split_once(':').or_else(|| s.split_once('/')) {
            (p.trim().to_string(), m.trim().to_string())
        } else {
            (app.provider().to_string(), s.to_string())
        }
    } else {
        (
            app.provider().to_string(),
            app.settings["settings"]["model"]
                .as_str()
                .unwrap_or_else(|| app.model())
                .to_string(),
        )
    };

    let providers = provider_list(app);
    let catalog = if p_name == app.provider() {
        app.settings["models"].as_array().or_else(|| {
            providers
                .iter()
                .find(|p| p["name"].as_str() == Some(&p_name))
                .and_then(|p| p["models"].as_array())
        })
    } else {
        providers
            .iter()
            .find(|p| p["name"].as_str() == Some(&p_name))
            .and_then(|p| p["models"].as_array())
    };

    let (max_output, context) = catalog
        .into_iter()
        .flatten()
        .find(|m| m["id"].as_str() == Some(&m_id))
        .map(|m| (m["max_output"].as_u64(), m["context"].as_u64()))
        .unwrap_or((None, None));

    (p_name, m_id, max_output, context)
}

fn aux_thinking_choices(app: &App, role: &str) -> Vec<String> {
    let (p_name, m_id, _, _) = aux_model_spec(app, role);
    let info = app.lookup_model_info(&p_name, &m_id);
    let api = provider_api(app, &p_name);
    let Some(m) = info else {
        // Custom/unlisted model ID with no published catalog: allow binary on/off.
        return vec!["off".into(), "on".into()];
    };
    if m.has_custom_reasoning() {
        let custom = m.custom_reasoning.as_ref().unwrap();
        let mut levels = m.effort_choices(api);
        if !levels.is_empty() {
            if custom.iter().any(|x| x.eq_ignore_ascii_case("off")) {
                levels.insert(0, "off".to_string());
            }
            return levels;
        }
        let mut binary = Vec::new();
        if custom.iter().any(|x| x.eq_ignore_ascii_case("off")) {
            binary.push("off".to_string());
        }
        if custom.iter().any(|x| x.eq_ignore_ascii_case("on")) {
            binary.push("on".to_string());
        }
        return binary;
    }
    if m.reasoning_support().is_none() && api != "9router" {
        return vec!["off".into(), "on".into()];
    }
    let raw_choices = m.reasoning_choices(api);
    if raw_choices.is_empty() {
        return Vec::new();
    }
    let options: Vec<String> = m
        .reasoning_options
        .as_ref()
        .unwrap_or(&raw_choices)
        .iter()
        .filter(|opt| raw_choices.contains(opt))
        .cloned()
        .collect();
    if options.is_empty() {
        return Vec::new();
    }

    let mut levels: Vec<String> = options
        .iter()
        .filter(|s| {
            !matches!(
                s.as_str(),
                "off" | "on" | "none" | "disabled" | super::ROUTE_DEFAULT
            )
        })
        .cloned()
        .collect();
    if !levels.is_empty() {
        runeengine::settings::providers::sort_efforts(&mut levels);
        if !m.thinking_required && options.iter().any(|x| x == "off") {
            levels.insert(0, "off".to_string());
        }
        return levels;
    }

    let mut binary = Vec::new();
    if !m.thinking_required && options.iter().any(|x| x == "off") {
        binary.push("off".to_string());
    }
    if options.iter().any(|x| x == "on") {
        binary.push("on".to_string());
    }
    if binary.is_empty() && m.thinking_required {
        binary.push("on".to_string());
    }
    binary
}

fn aux_thinking_default(app: &App, role: &str, choices: &[String]) -> String {
    if choices.is_empty() {
        return "Unavailable".to_string();
    }
    if choices.iter().any(|c| c == "off") {
        return "off".to_string();
    }
    let (p_name, m_id, _, _) = aux_model_spec(app, role);
    let info = app.lookup_model_info(&p_name, &m_id);
    let api = provider_api(app, &p_name);
    if role == "title" {
        return choices[0].clone();
    }
    if let Some(m) = info {
        if let Some(found) = m
            .starting_effort(api)
            .and_then(|eff| choices.iter().find(|c| c.eq_ignore_ascii_case(&eff)))
        {
            return found.clone();
        }
    }
    choices[0].clone()
}

fn aux_thinking_current(app: &App, role: &str, value: &Value, choices: &[String]) -> String {
    if value.is_null()
        || value.as_str() == Some("null")
        || value.as_str() == Some("auto")
        || value.as_str() == Some("default")
        || value.as_str() == Some("")
    {
        return aux_thinking_default(app, role, choices);
    }
    if let Some(s) = value.as_str() {
        if let Some(found) = choices.iter().find(|c| c.eq_ignore_ascii_case(s)) {
            return found.clone();
        }
        return s.to_string();
    }
    value.to_string()
}

fn aux_thinking_storage_value(choice: &str) -> String {
    choice.trim().to_ascii_lowercase()
}

fn fixed_pill(curr: &str, labels: &[&str]) -> String {
    let cur_w = curr.chars().count();
    let max_w = labels
        .iter()
        .map(|c| c.chars().count())
        .max()
        .unwrap_or(0)
        .max(cur_w);
    let diff = max_w.saturating_sub(cur_w);
    let left = diff / 2;
    let right = diff - left;
    format!("‹ {}{curr}{} ›", " ".repeat(left), " ".repeat(right))
}

fn cycle_aux_thinking(app: &mut App, key: &str, delta: isize) -> bool {
    let role = key.split('.').next().unwrap_or("");
    let choices = aux_thinking_choices(app, role);
    if choices.len() <= 1 {
        return false;
    }
    let value = key
        .split('.')
        .fold(&app.settings["configuration"], |v, k| &v[k]);
    let curr = aux_thinking_current(app, role, value, &choices);
    let at = choices
        .iter()
        .position(|c| c.eq_ignore_ascii_case(&curr))
        .unwrap_or(0);
    let len = choices.len();
    let next = if delta > 0 {
        (at + 1) % len
    } else if delta < 0 {
        (at + len - 1) % len
    } else {
        at
    };
    if next != at {
        let storage = aux_thinking_storage_value(&choices[next]);
        schedule_apply(app, &format!("config.{key}"), &storage);
    }
    true
}

impl Editor {
    pub fn max_len(&self, app: &App) -> usize {
        match &self.field {
            Field::Global(k) => {
                if k.ends_with(".max_output_tokens") {
                    let role = k.split('.').next().unwrap_or("");
                    let (_, _, max_out, _) = aux_model_spec(app, role);
                    if let Some(c) = max_out {
                        (c.to_string().len() + 1).max(5)
                    } else {
                        7
                    }
                } else if k == "compact.fallback_context_tokens" {
                    let (_, _, _, ctx) = aux_model_spec(app, "compact");
                    if let Some(w) = ctx {
                        (w.to_string().len() + 1).max(5)
                    } else {
                        8
                    }
                } else if let Some(f) = runeengine::settings::configuration::FIELDS
                    .iter()
                    .find(|f| f.key == k)
                {
                    match f.kind {
                        runeengine::settings::configuration::Kind::Count(_, hi) => {
                            hi.to_string().len() + 1
                        }
                        runeengine::settings::configuration::Kind::Duration => 24,
                        runeengine::settings::configuration::Kind::Size => 16,
                        runeengine::settings::configuration::Kind::Model => 64,
                        runeengine::settings::configuration::Kind::Bool => 5,
                        _ => 128,
                    }
                } else {
                    128
                }
            }
            Field::Knob(k) if k == "max_output" => {
                let ceiling = app.settings["models"]
                    .as_array()
                    .and_then(|arr| {
                        arr.iter()
                            .find(|m| m["id"].as_str() == Some(app.model()))
                            .and_then(|m| m["max_output"].as_u64())
                    })
                    .or_else(|| app.settings["max_output_ceiling"].as_u64());
                if let Some(c) = ceiling {
                    (c.to_string().len() + 1).max(5)
                } else {
                    7
                }
            }
            Field::Key(_) => 64,
            Field::KeyValue { .. } => 512,
            Field::Timeout(_) => 24,
            Field::Model => 64,
            Field::BaseUrl(_) | Field::ServiceUrl(..) | Field::SetupUrl => 512,
            Field::ServiceRouteText(..) => 256,
            _ => 128,
        }
    }
}

struct ProviderDraft {
    preset: String,
    name: String,
    url: String,
    key_name: String,
    key: String,
    model: String,
    /// A search/fetch connection rather than a model one.
    service: bool,
    /// The wire a custom endpoint speaks: `openai` or `anthropic`. Only the
    /// custom preset asks; every other preset knows its own.
    format: String,
}

impl ProviderDraft {
    fn model(name: &str) -> ProviderDraft {
        ProviderDraft {
            preset: name.into(),
            name: name.into(),
            url: String::new(),
            key_name: String::new(),
            key: String::new(),
            model: String::new(),
            service: false,
            format: "openai".into(),
        }
    }
}

/// The two wires a custom endpoint may speak, in the words the screen uses.
const FORMAT_CHOICES: [&str; 2] = ["OpenAI-compatible", "Anthropic-compatible"];

/// The stored key of one choice above.
fn format_key(choice: &str) -> &'static str {
    if choice.starts_with("Anthropic") {
        "anthropic"
    } else {
        "openai"
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum Kind {
    Fact,
    Navigate(Page),
    Model {
        provider: String,
        id: String,
    },
    Edit(Field),
    Refresh(String),
    Default(String),
    AddPreset(String),
    ConnectModel,
    /// Start a search/fetch connection with this vendor.
    AddService(String),
    /// A route a connection keeps for one service: the one in use, or one to
    /// switch to (Delete takes it off the list).
    RouteUse(String, Service, String),
    WebSelect(Service, Option<String>),
    /// Keep another route for one service: what the gateway lists, or typed.
    RouteAdd(String, Service),
    /// Switch on a service that takes no route (after its check).
    ServiceOn(String, Service),
    /// A service setup: save it (after its check).
    Connect,
    Sidebar,
    UiScrollLines,
    UiBool(&'static str),
    ReloadClassifier,
    Theme(theme::ThemeMode),
    Shortcut(String),
    ResetShortcuts,
    SubAgentToggle {
        provider: String,
        id: String,
    },
    SubAgentAdd {
        provider: String,
        id: String,
    },
    SubAgentApply,
    SubAgentCancel,
}

pub struct Row {
    pub kind: Kind,
    pub label: String,
    pub value: String,
    pub note: String,
    pub help: String,
    pub background: ansi::Rgb,
    pub color_depth: ansi::Depth,
}

impl Row {
    fn new(kind: Kind, label: &str, value: String) -> Self {
        Self {
            background: theme::palette().bg,
            color_depth: ansi::depth(),
            kind,
            label: label.into(),
            value,
            note: String::new(),
            help: String::new(),
        }
    }
    fn note(mut self, note: impl Into<String>) -> Self {
        self.note = note.into();
        self
    }
    fn help(mut self, help: &str) -> Self {
        self.help = help.into();
        self
    }
    pub fn pickable(&self) -> bool {
        self.kind != Kind::Fact
    }
    pub fn is_section_header(&self) -> bool {
        self.value.is_empty() && self.kind == Kind::Fact
    }
    pub fn navigable(&self) -> bool {
        !self.is_section_header()
    }
}

pub fn rows(app: &App) -> Vec<Row> {
    match &app.preferences.location.page {
        Page::Overview => vec![
            Row::new(
                Kind::Navigate(Page::Models),
                "01 / MODELS",
                "Manage active models and catalog parameters.".into(),
            )
            .note("Configure context windows, token limits, and pricing tiers.")
            .help("Browse models →"),
            Row::new(
                Kind::Navigate(Page::Generation),
                "02 / GENERATION",
                "Control model reasoning and sampling behavior.".into(),
            )
            .note("Tune reasoning effort, temperature, penalties, and ceilings.")
            .help("Tune responses →"),
            Row::new(
                Kind::Navigate(Page::Connections),
                "03 / CONNECTIONS",
                "Manage external providers and service endpoints.".into(),
            )
            .note("Manage account credentials and endpoint addresses; requests are configured elsewhere.")
            .help("Manage connections →"),
            Row::new(
                Kind::Navigate(Page::Runtime),
                "04 / RUNTIME",
                "Execution harness, retry policies, and network timeouts.".into(),
            )
            .note("Tune request retries, backoff curve, stream stall limit, and cooldowns.")
            .help("Configure runtime →"),
            Row::new(
                Kind::Navigate(Page::Tools),
                "05 / TOOLS",
                "Tool execution policies, timeouts, and sandboxing.".into(),
            )
            .note("Control command deadlines, background tasks, and permissions.")
            .help("Customize tools →"),
            Row::new(
                Kind::Navigate(Page::Appearance),
                "06 / APPEARANCE",
                "Personalize visual aesthetics and interface layout.".into(),
            )
            .note("Customize color themes, workspace display, and side panel.")
            .help("Customize appearance →"),
        ],
        Page::Models => model_rows(app),
        Page::ModelConfig { provider, model } => model_config_rows(app, provider, model),
        Page::ModelTierPricing { provider, model } => model_tier_rows(app, provider, model),
        Page::ModelBusyPricing { provider, model } => model_busy_rows(app, provider, model),
        Page::Generation => sampling_rows(app),
        Page::SubAgentModels => sub_agent_model_rows(app),
        Page::Connections | Page::Provider(_) => provider_rows(app),
        Page::WebProviders { service } => web_provider_rows(app, *service),
        Page::AddWebProvider { service } => web_add_rows(app, *service),
        Page::Runtime => runtime_rows(app),
        Page::Appearance | Page::Themes => screen_rows(app),
        Page::Tools => tools_rows(app),
        Page::AddProvider => {
            let mut out = vec![Row::new(Kind::Fact, "MODEL PROVIDERS", String::new())];
            out.extend(
                app.providers["presets"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| {
                        let name = p["name"].as_str()?;
                        (!provider_list(app)
                            .into_iter()
                            .any(|p| p["name"].as_str() == Some(name)))
                        .then(|| {
                            Row::new(
                                Kind::AddPreset(name.into()),
                                p["title"].as_str().unwrap_or(name),
                                if p["needs_key"].as_bool().unwrap_or(true) {
                                    "API key required"
                                } else {
                                    "Key optional"
                                }
                                .into(),
                            )
                            .help(if name == "compatible" {
                                "Any endpoint of your own. The next step asks which wire it speaks: OpenAI-compatible (/chat/completions, Bearer token) or Anthropic-compatible (/v1/messages, x-api-key header)."
                            } else {
                                p["key_hint"].as_str().unwrap_or("Configure this endpoint.")
                            })
                        })
                    }),
            );
            out.push(Row::new(Kind::Fact, "SEARCH & FETCH", String::new()));
            for a in app.providers["adapters"].as_array().into_iter().flatten() {
                let Some(id) = a["id"].as_str() else { continue };
                if service_of(app, id).is_some() {
                    continue;
                }
                let mut serves = Vec::new();
                if a["search"].as_bool().unwrap_or(false) {
                    serves.push("Search");
                }
                if a["fetch"].as_bool().unwrap_or(false) {
                    serves.push("Fetch");
                }
                let key = format!(
                    "{} — key from {}.",
                    a["key_hint"].as_str().unwrap_or("API key"),
                    a["site"].as_str().unwrap_or("the vendor")
                );
                // A vendor already connected for models gains its services
                // on that connection's page: one connection, one key ring.
                // Its row reads like every other, so the columns stay one.
                let connected = provider_list(app)
                    .into_iter()
                    .any(|p| p["name"].as_str() == Some(id));
                let (value, help) = if connected {
                    (
                        "Already connected",
                        format!(
                            "{id} is already a connection: its endpoint and keys are managed here; Tools chooses providers \
                             with the same key ring. {key}"
                        ),
                    )
                } else {
                    (
                        match a["key"].as_str() {
                            Some("none") => "Your own server",
                            Some("optional") => "Key optional",
                            _ => "API key required",
                        },
                        key,
                    )
                };
                out.push(
                    Row::new(Kind::AddService(id.into()), id, value.into())
                        .note(format!(
                            "{} · {}",
                            a["title"].as_str().unwrap_or(id),
                            serves.join(" · ")
                        ))
                        .help(&help),
                );
            }
            out
        }
        Page::Setup(_) => {
            let Some(d) = &app.preferences.setup else {
                return Vec::new();
            };
            if d.service {
                return service_setup_rows(app, d);
            }
            model_setup_rows(app, d)
        }
    }
}

fn model_setup_rows(app: &App, draft: &ProviderDraft) -> Vec<Row> {
    let preset = app.providers["presets"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["name"].as_str() == Some(&draft.preset));
    // A preset with no address of its own is one whose address is the account's.
    let required = preset.is_some_and(|p| p["base_url"].as_str() == Some(""));
    let url = if draft.url.is_empty() {
        preset.and_then(|p| p["base_url"].as_str()).unwrap_or("")
    } else {
        &draft.url
    };
    let hint = preset
        .and_then(|p| p["key_hint"].as_str())
        .unwrap_or("API key for this endpoint");
    let endpoint_help = preset
        .and_then(|p| p["url_hint"].as_str())
        .filter(|hint| !hint.is_empty())
        .unwrap_or("Use this account's API base URL without /chat/completions. HTTPS is required outside this machine. Saving access does not change generation settings.");
    let mut rows = vec![
        Row::new(Kind::Fact, "NOT CONNECTED YET", String::new()),
        Row::new(
            Kind::Edit(Field::SetupName),
            "Connection name",
            format!("[ {} ↵ ]", draft.name),
        )
        .help("Local account name saved in rune.toml. It does not change the adapter identity."),
    ];
    // Only the custom preset has to be told which wire it speaks; every other
    // preset knows its own (owner, 2026-11-07: "compatible" was a word nobody
    // could act on).
    if draft.preset == "compatible" {
        rows.push(
            Row::new(
                Kind::Edit(Field::SetupFormat),
                "API format",
                format!(
                    "[ {} ↵ ]",
                    FORMAT_CHOICES
                        .iter()
                        .find(|c| format_key(c) == draft.format)
                        .copied()
                        .unwrap_or(FORMAT_CHOICES[0])
                ),
            )
            .help("Which wire this endpoint speaks. OpenAI-compatible: POST /chat/completions with an Authorization: Bearer token. Anthropic-compatible: POST /v1/messages with an x-api-key header. The base URL stays the endpoint's own; Rune does not guess the format from the address."),
        );
    }
    let base_url_conflict = (!url.trim().is_empty())
        .then(|| {
            let target = url.trim().trim_end_matches('/');
            provider_list(app).into_iter().find_map(|p| {
                let existing = p["base_url"].as_str()?.trim().trim_end_matches('/');
                if existing.eq_ignore_ascii_case(target) {
                    p["name"].as_str().map(String::from)
                } else {
                    None
                }
            })
        })
        .flatten();
    let url_note = if let Some(ref existing_name) = base_url_conflict {
        format!("Endpoint URL matches existing connection `{existing_name}`.")
    } else if required {
        "This provider needs an account-specific endpoint.".to_string()
    } else {
        "Empty uses the provider's preset endpoint.".to_string()
    };
    rows.extend([
        Row::new(Kind::Edit(Field::SetupUrl), "API base URL", if url.is_empty() { "[ Required ↵ ]".into() } else { format!("[ {url} ↵ ]") }).help(endpoint_help).note(url_note),
        Row::new(Kind::Edit(Field::SetupKeyName), "Key name", if draft.key_name.trim().is_empty() { "[ Name this key ↵ ]".to_string() } else { format!("[ {} ↵ ]", draft.key_name) }).help("Every key carries its own label, so a ring can be told apart at a glance. Rune does not invent one."),
        Row::new(Kind::Edit(Field::SetupKey), "API key", if draft.key.is_empty() { "[ Set API key ↵ ]".into() } else { "••••••••  [ edit ↵ ]".into() }).help(hint),
        Row::new(Kind::ConnectModel, "Connect", "Connect →".into()).help("Check account access and save the connection. This contacts your endpoint; it does not prove every model or capability. Non-secret choices go to rune.toml; credentials stay in the vault."),
    ]);
    rows
}

/// Whether this model preset has no address of its own, so the account's
/// must be entered before anything is sent.
fn model_url_missing(app: &App, draft: &ProviderDraft) -> bool {
    draft.url.trim().is_empty()
        && app.providers["presets"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|p| {
                p["name"].as_str() == Some(&draft.preset) && p["base_url"].as_str() == Some("")
            })
}

/// Open the one field a model connection still lacks — its address where it
/// has none, else its key — so a preset with an address of its own asks for
/// the key alone. Returns false when nothing is missing.
/// Put the cursor on `field`'s row of the page shown, or the first row that
/// can be chosen when it has none.
fn focus(app: &mut App, field: Field) {
    match rows(app)
        .iter()
        .position(|r| r.kind == Kind::Edit(field.clone()))
    {
        Some(row) => app.preferences.location.row = row,
        None => {
            app.preferences.location.row = 0;
            settle(app);
        }
    }
}

/// A new model connection's form, on what it still needs: the address an
/// account must give, else the key — the form is the step, an editor opens
/// only on Enter (owner, 2026-10-23).
fn focus_model_field(app: &mut App) {
    let missing = app
        .preferences
        .setup
        .as_ref()
        .is_some_and(|draft| model_url_missing(app, draft));
    focus(
        app,
        if missing {
            Field::SetupUrl
        } else {
            Field::SetupKey
        },
    );
}

fn connect_model(app: &mut App, driver: &mut Driver) {
    let Some(draft) = app.preferences.setup.as_ref() else {
        return;
    };
    if draft.service {
        return;
    }
    let preset = app.providers["presets"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["name"].as_str() == Some(&draft.preset));
    if draft.name.trim().is_empty()
        || (preset.is_some_and(|p| p["base_url"].as_str() == Some(""))
            && draft.url.trim().is_empty())
    {
        notice(
            app,
            "Enter a connection name and the required API base URL.",
            Tone::Warning,
        );
        return;
    }
    if preset.is_none_or(|p| p["needs_key"] != false) && draft.key.trim().is_empty() {
        notice(
            app,
            "API key cannot be empty for this provider.",
            Tone::Warning,
        );
        return;
    }
    // Provider names are case-sensitive (Linux-like): `abc` and `Abc` are
    // distinct connections, while the exact same name is still a duplicate.
    if let Some(existing) = provider_list(app)
        .into_iter()
        .find_map(|p| p["name"].as_str().filter(|n| *n == draft.name.trim()))
    {
        notice(
            app,
            &format!(
                "A connection named `{existing}` already exists. Choose another connection name."
            ),
            Tone::Warning,
        );
        return;
    }
    let (name, preset, base_url, key_name, key, model) = (
        draft.name.trim().to_string(),
        Some(draft.preset.clone()),
        (!draft.url.trim().is_empty()).then(|| draft.url.trim().to_string()),
        Some(draft.key_name.clone()),
        Some(draft.key.trim().to_string()),
        (!draft.model.is_empty()).then(|| draft.model.clone()),
    );
    // Only the custom preset carries an answer: every other preset's wire is
    // part of what that preset is.
    let dialect = (draft.preset == "compatible").then(|| {
        if draft.format == "anthropic" {
            "anthropic".to_string()
        } else {
            "openai".to_string()
        }
    });
    send(
        app,
        driver,
        Operation::Added(name.clone()),
        "Checking provider account access…",
        |id| Command::ProviderAdd {
            id,
            name,
            preset,
            base_url,
            key_name,
            key,
            model,
            dialect,
        },
    );
}

fn provider_list(app: &App) -> Vec<&Value> {
    let mut list: Vec<&Value> = app.providers["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    list.sort_by_key(|p| p["name"].as_str().unwrap_or("").to_lowercase());
    list
}

/// The adapter `provider` speaks through, as the engine's registry names it
/// (`api`, always published): what a reasoning choice means is the adapter's.
fn provider_api<'a>(app: &'a App, provider: &str) -> &'a str {
    provider_list(app)
        .into_iter()
        .find(|p| p["name"].as_str() == Some(provider))
        .and_then(|p| p["api"].as_str())
        .unwrap_or("compatible")
}

/// The switch describes Rune's request, never a promise about the router's
/// executor or upstream. Both settings surfaces show the same qualification.
fn router_off_hint(
    api: &str,
    model: Option<&runeengine::settings::providers::ModelInfo>,
) -> Option<(&'static str, &'static str)> {
    if api != "9router" {
        return None;
    }
    Some(if model.is_some_and(|m| m.thinking_off_requests_low()) {
        ("Off: route default", "This route reports that thinking cannot be disabled: Off omits reasoning_effort so the route uses its default. Minimal is not offered.")
    } else if model.is_some_and(|m| m.thinking_off_between_tools_only()) {
        ("Off: between tools only", "On this route Off sends no reasoning_effort override, and the model still thinks before it answers; the route's own between-tools policy applies.")
    } else {
        ("Off: route default", "Off sends no reasoning_effort override, leaving the route's default. Turn Thinking on and choose an effort level to override it.")
    })
}

fn model_provider(app: &App) -> &str {
    let chosen = &app.preferences.location.provider;
    if chosen == "all" {
        return "all";
    }
    let list = provider_list(app);
    list.iter()
        .find(|p| p["name"].as_str() == Some(chosen.as_str()))
        .or_else(|| {
            list.iter()
                .find(|p| p["name"].as_str() == Some(app.provider()))
        })
        .or_else(|| list.first())
        .and_then(|p| p["name"].as_str())
        .unwrap_or("")
}

fn model_config_rows(app: &App, provider: &str, model: &str) -> Vec<Row> {
    let info = app.lookup_model_info(provider, model);
    let ctx_val = info
        .as_ref()
        .and_then(|m| m.context)
        .map(|n| format!("{} tokens", thousands(n)))
        .unwrap_or_else(|| "Not set".into());
    // The number a request carries, not the vendor's ceiling. The screen used
    // to show the ceiling alone, so a 393k ceiling sat beside a 128k request
    // and a 128k context reservation (owner, 2026-11-07). For the model in use
    // the engine's own effective value is shown; for any other model the
    // stored one stands in, with the ceiling named beside it.
    let ceiling = info.as_ref().and_then(|m| m.max_output);
    let sent = (provider == app.provider() && model == app.model())
        .then(|| app.settings["max_output"].as_u64())
        .flatten()
        .or(ceiling);
    let max_val = match sent {
        Some(n) => match ceiling.filter(|c| *c > n) {
            Some(c) => format!("{} tokens (ceiling {})", thousands(n), thousands(c)),
            None => format!("{} tokens", thousands(n)),
        },
        None => "Rune default (20% of context, max 128k)".into(),
    };

    let (in_val, out_val, cached_val, tier_summary, busy_summary) =
        if let Some(p) = info.as_ref().and_then(|m| m.price.as_ref()) {
            let in_str = format!("${:.4} / 1M", p.input);
            let out_str = format!("${:.4} / 1M", p.output);
            let cached_str = format!("${:.4} / 1M", p.cached);
            let tier_str = if let Some(th) = p.tier_context_threshold {
                format!(
                    ">{} tok (${:.2}/${:.2})",
                    thousands(th),
                    p.tier_input.unwrap_or(p.input),
                    p.tier_output.unwrap_or(p.output)
                )
            } else if !p.overrides.is_empty() {
                format!("{} provider tiers", p.overrides.len())
            } else {
                "Not configured".into()
            };
            let busy_str = if let Some(bi) = p.busy_input {
                format!("${:.2} / ${:.2}", bi, p.busy_output.unwrap_or(p.output))
            } else {
                "Not configured".into()
            };
            (in_str, out_str, cached_str, tier_str, busy_str)
        } else {
            (
                "Not set".into(),
                "Not set".into(),
                "Not set".into(),
                "Not configured".into(),
                "Not configured".into(),
            )
        };

    let mut rows=vec![
        Row::new(
            Kind::Edit(Field::ModelContext {
                provider: provider.into(),
                model: model.into(),
            }),
            "Context window limit",
            ctx_val,
        )
        .help("Total tokens the model accepts (e.g. 1000000 for 1M, 200000 for 200k, 128000 for 128k)"),
        Row::new(
            Kind::Edit(Field::ModelMaxOutput {
                provider: provider.into(),
                model: model.into(),
            }),
            "Max output tokens",
            max_val,
        )
        .help("The ceiling a request sends, and the room the context budget reserves for the answer: context window minus this number is what the history may use. Empty means Rune's default, 20% of the context window and never more than 128k. A provider that refuses the value makes Rune lower it to the limit the provider names."),
        Row::new(
            Kind::Edit(Field::ModelInputPrice {
                provider: provider.into(),
                model: model.into(),
            }),
            "Input price ($/M tokens)",
            in_val,
        )
        .help("Price per million input tokens in USD (e.g. 0.15, 3.00, 0 for free)"),
        Row::new(
            Kind::Edit(Field::ModelOutputPrice {
                provider: provider.into(),
                model: model.into(),
            }),
            "Output price ($/M tokens)",
            out_val,
        )
        .help("Price per million output tokens in USD (e.g. 0.60, 15.00, 0 for free)"),
        Row::new(
            Kind::Edit(Field::ModelCachedPrice {
                provider: provider.into(),
                model: model.into(),
            }),
            "Cached read price ($/M tokens)",
            cached_val,
        )
        .help("Price per million cached tokens (optional, defaults to input price)"),
        Row::new(
            Kind::Navigate(Page::ModelTierPricing {
                provider: provider.into(),
                model: model.into(),
            }),
            "Context tiered pricing",
            format!("{tier_summary} →"),
        )
        .help("Press Enter to open tiered pricing screen for large context windows"),
        Row::new(
            Kind::Navigate(Page::ModelBusyPricing {
                provider: provider.into(),
                model: model.into(),
            }),
            "Peak hours pricing",
            format!("{busy_summary} →"),
        )
        .help("Press Enter to open peak/busy hours pricing screen"),
        Row::new(
            Kind::Edit(Field::ModelReasoning {
                provider: provider.into(),
                model: model.into(),
            }),
            "Reasoning",
            info.as_ref().map(|m| {
                if m.has_custom_reasoning() {
                    return "Overridden by Custom Reasoning".into();
                }
                let api = provider_api(app, provider);
                let choices = m.provider_reasoning_choices(api);
                if choices.is_empty() { "Not reported by provider".into() }
                else if m.thinking_required && m.efforts.is_empty() && api != "9router" { "On (Mandatory)".into() }
                else {
                    let options: Vec<_> = m.reasoning_options.as_ref().unwrap_or(&choices)
                        .iter().filter(|option| choices.contains(option)).cloned().collect();
                    let active = if app.provider() == provider && app.model() == model {
                        app.effort_choice(&options)
                    } else if !m.starts_thinking(api) {
                        "off".to_string()
                    } else if let Some(eff) = m.starting_effort(api) {
                        eff
                    } else {
                        options
                            .iter()
                            .find(|c| *c != "off")
                            .cloned()
                            .unwrap_or_else(|| "on".to_string())
                    };
                    format!("{active} · {}", options.join(", "))
                }
            }).unwrap_or_else(|| "Not reported by provider".into()),
        )
        .help(&router_off_hint(provider_api(app, provider), info.as_ref())
            .map(|(_, help)| format!("Provider-reported reasoning options (disable Custom Reasoning to use). {help}"))
            .unwrap_or_else(|| "Provider-reported reasoning options (disable Custom Reasoning to use)".into())),
        Row::new(
            Kind::Edit(Field::ModelCustomReasoning {
                provider: provider.into(),
                model: model.into(),
            }),
            "Custom Reasoning",
            info.as_ref()
                .and_then(|m| m.custom_reasoning.as_ref())
                .filter(|v| !v.is_empty())
                .map(|v| format!("Active · {}", v.join(", ")))
                .unwrap_or_else(|| "Disabled".into()),
        )
        .help("User-defined reasoning override (minimal, low, medium, high, xhigh, max, ultra, etc.) sent verbatim. Clear to disable and use provider Reasoning."),
        Row::new(
            Kind::Edit(Field::ModelModalities {
                provider: provider.into(),
                model: model.into(),
            }),
            "Modalities",
            info.as_ref().map(|m| {
                let manual = m.manual_fields.iter().any(|f| f == "modalities");
                let shown = if m.modalities.is_empty() {
                    "unknown".to_string()
                } else {
                    m.modalities.join(", ")
                };
                if manual { format!("{shown} · set by you") } else { shown }
            }).unwrap_or_else(|| "Unknown".into()),
        )
        .help("Inputs this model may be shown: text, image, audio, video, file. What the endpoint publishes fills it; a gateway that says nothing is yours to declare."),
    ];
    for (key, label) in [
        ("cache_write", "Cache write price"),
        ("cache_write_5m", "5-minute cache write price"),
        ("cache_write_1h", "1-hour cache write price"),
        ("busy_start_utc_hour", "Peak start hour (UTC)"),
        ("busy_end_utc_hour", "Peak end hour (UTC)"),
    ] {
        let value = info
            .as_ref()
            .and_then(|m| m.price.as_ref())
            .and_then(|p| serde_json::to_value(p).ok())
            .and_then(|v| v.get(key).and_then(Value::as_f64))
            .map(|n| {
                if key.ends_with("utc_hour") {
                    format!("{n:02.0}:00 UTC")
                } else {
                    format!("${n:.4} / 1M")
                }
            })
            .unwrap_or_else(|| "Unknown / not applicable".into());
        rows.insert(5,Row::new(Kind::Edit(Field::ModelExtraRate{provider:provider.into(),model:model.into(),key}),label,value).help(if key.ends_with("utc_hour"){ "UTC hour from 0 to 23; start is inclusive and end is exclusive. Equal hours cover all day." }else{"Zero is free; empty is unknown. Rates are per million cache-creation tokens."}));
    }
    // What the numbers on this page mean, in the order the engine applies
    // them. Every line here is read off `settings::charge` and `Price::cost`:
    // the provider's own figure first, then these rates, then the two
    // overrides, then cache writes (owner, 2026-11-07).
    rows.push(
        Row::new(Kind::Fact, "HOW A REQUEST IS PRICED", String::new()).help(
            "The first line that applies decides the number. A cost the provider reports is used as it stands, 0 included — which is what a request a plan covers is really billed. Otherwise the rates above are applied to the usage the provider reported, in the order listed below. A request that was priced once is never re-priced.",
        ),
    );
    for (step, value) in [
        ("1. Provider's own cost", "used exactly as reported"),
        (
            "2. Input · cached · output",
            "the three rates above, per million",
        ),
        ("3. Peak hours", "only when both UTC hours are set"),
        ("4. Context tier", "only above its threshold"),
        ("5. Cache writes", "5m / 1h / other, when set"),
        ("Already priced", "kept, never recalculated"),
    ] {
        rows.push(Row::new(Kind::Fact, step, value.into()));
    }
    rows
}

fn model_tier_rows(app: &App, provider: &str, model: &str) -> Vec<Row> {
    let info = app.lookup_model_info(provider, model);
    let (th_val, in_val, out_val) = if let Some(p) = info.as_ref().and_then(|m| m.price.as_ref()) {
        (
            p.tier_context_threshold
                .map(|n| format!("{} tokens", thousands(n)))
                .unwrap_or_else(|| "Not set".into()),
            p.tier_input
                .map(|n| format!("${:.4} / 1M", n))
                .unwrap_or_else(|| "Not set".into()),
            p.tier_output
                .map(|n| format!("${:.4} / 1M", n))
                .unwrap_or_else(|| "Not set".into()),
        )
    } else {
        ("Not set".into(), "Not set".into(), "Not set".into())
    };

    let mut rows = vec![
        Row::new(
            Kind::Edit(Field::ModelTierThreshold {
                provider: provider.into(),
                model: model.into(),
            }),
            "Context tier threshold",
            th_val,
        )
        .help("Token count above which tiered pricing activates (e.g. 200000, empty to disable)"),
        Row::new(
            Kind::Edit(Field::ModelTierInput {
                provider: provider.into(),
                model: model.into(),
            }),
            "Tier input price ($/M tokens)",
            in_val,
        )
        .help("Price per million input tokens when prompt length exceeds threshold"),
        Row::new(
            Kind::Edit(Field::ModelTierOutput {
                provider: provider.into(),
                model: model.into(),
            }),
            "Tier output price ($/M tokens)",
            out_val,
        )
        .help("Price per million output tokens when prompt length exceeds threshold"),
    ];
    if let Some(price) = info.as_ref().and_then(|m| m.price.as_ref()) {
        for tier in &price.overrides {
            rows.push(Row::new(
                Kind::Fact,
                &format!(
                    "Provider tier {} {} tokens",
                    if tier.inclusive { "≥" } else { ">" },
                    thousands(tier.min_prompt_tokens)
                ),
                "Fetched from provider".into(),
            ));
            for (key, rate) in &tier.rates {
                let label = match key.as_str() {
                    "input" => "Input",
                    "output" => "Output",
                    "cached" => "Cache read",
                    "cache_write" => "Cache write",
                    "cache_write_5m" => "5-minute cache write",
                    _ => "1-hour cache write",
                };
                rows.push(Row::new(Kind::Fact, label, format!("${rate:.4} / 1M")));
            }
        }
    }
    rows
}

fn model_busy_rows(app: &App, provider: &str, model: &str) -> Vec<Row> {
    let info = app.lookup_model_info(provider, model);
    let (in_val, out_val) = if let Some(p) = info.as_ref().and_then(|m| m.price.as_ref()) {
        (
            p.busy_input
                .map(|n| format!("${:.4} / 1M", n))
                .unwrap_or_else(|| "Not set".into()),
            p.busy_output
                .map(|n| format!("${:.4} / 1M", n))
                .unwrap_or_else(|| "Not set".into()),
        )
    } else {
        ("Not set".into(), "Not set".into())
    };

    vec![
        Row::new(
            Kind::Edit(Field::ModelBusyInput {
                provider: provider.into(),
                model: model.into(),
            }),
            "Peak hours input price ($/M tokens)",
            in_val,
        )
        .help("Price per million input tokens during busy hours (leave empty to disable)"),
        Row::new(
            Kind::Edit(Field::ModelBusyOutput {
                provider: provider.into(),
                model: model.into(),
            }),
            "Peak hours output price ($/M tokens)",
            out_val,
        )
        .help("Price per million output tokens during busy hours"),
    ]
}

fn model_rows(app: &App) -> Vec<Row> {
    let mut out = Vec::new();
    let query = app.preferences.location.query.trim().to_lowercase();
    let name = model_provider(app);
    let providers = provider_list(app);
    if name == "all" {
        for p in &providers {
            let p_name = p["name"].as_str().unwrap_or("");
            let catalog = if p_name == app.provider() {
                let active_models = app.settings["models"].as_array();
                let provider_models = p["models"].as_array();
                match (active_models, provider_models) {
                    (Some(a), Some(p)) if a.len() >= p.len() => Some(a),
                    (_, Some(p)) => Some(p),
                    (Some(a), None) => Some(a),
                    (None, None) => None,
                }
            } else {
                p["models"].as_array()
            };
            let mut models: Vec<&Value> = catalog
                .into_iter()
                .flatten()
                .filter(|m| {
                    m["id"]
                        .as_str()
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(&query)
                })
                .collect();
            models.sort_by_key(|m| m["id"].as_str().unwrap_or("").to_lowercase());
            if !models.is_empty() {
                out.push(Row::new(Kind::Fact, p_name, String::new()));
                for m in models {
                    let Some(id) = m["id"].as_str() else { continue };
                    let active = p_name == app.provider() && id == app.model();
                    let mut meta = Vec::new();
                    if active {
                        meta.push("Active in this session".into());
                    }
                    if let Some(n) = m["context"].as_u64() {
                        meta.push(format!("{} context", thousands(n)));
                    }
                    if m["thinking"].as_bool().unwrap_or(false) {
                        meta.push("Thinking".into());
                    }
                    if meta.is_empty() {
                        meta.push("Context not published".into());
                    }
                    out.push(
                        Row::new(
                            Kind::Model {
                                provider: p_name.into(),
                                id: id.into(),
                            },
                            id,
                            meta.join(" · "),
                        )
                        .help(if p_name == app.provider() {
                            "Enter applies the selected model to this session."
                        } else {
                            "Enter selects this provider and model together, using this provider's generation defaults."
                        }),
                    );
                }
            }
        }
        if out.is_empty() {
            out.push(Row::new(
                Kind::Fact,
                "No models found",
                "Try another search or check configured providers.".into(),
            ));
        }
        return out;
    }
    if let Some(p) = providers
        .into_iter()
        .find(|p| p["name"].as_str() == Some(name))
    {
        let catalog = if name == app.provider() {
            let active_models = app.settings["models"].as_array();
            let provider_models = p["models"].as_array();
            match (active_models, provider_models) {
                (Some(a), Some(p)) if a.len() >= p.len() => Some(a),
                (_, Some(p)) => Some(p),
                (Some(a), None) => Some(a),
                (None, None) => None,
            }
        } else {
            p["models"].as_array()
        };
        let mut models: Vec<&Value> = catalog
            .into_iter()
            .flatten()
            .filter(|m| {
                m["id"]
                    .as_str()
                    .unwrap_or("")
                    .to_lowercase()
                    .contains(&query)
            })
            .collect();
        models.sort_by_key(|m| m["id"].as_str().unwrap_or("").to_lowercase());
        for m in models {
            let Some(id) = m["id"].as_str() else { continue };
            let active = name == app.provider() && id == app.model();
            let mut meta = Vec::new();
            if active {
                meta.push("Active in this session".into());
            }
            if let Some(n) = m["context"].as_u64() {
                meta.push(format!("{} context", thousands(n)));
            }
            if m["thinking"].as_bool().unwrap_or(false) {
                meta.push("Thinking".into());
            }
            if meta.is_empty() {
                meta.push("Context not published".into());
            }
            out.push(Row::new(Kind::Model{provider:name.into(),id:id.into()},id,meta.join(" · ")).help(
                if name==app.provider(){"Enter applies the selected model to this session."}else{"Enter selects this provider and model together, using this provider's generation defaults."}));
        }
        if out.is_empty() {
            out.push(Row::new(
                Kind::Fact,
                "No models found",
                "Try another search or refresh this provider's catalog.".into(),
            ));
        }
        let cfg = super::runtime_configuration().snapshot();
        let enter_chord = super::shortcuts::active_chord("enter_model_id", &cfg);
        let refresh_chord = super::shortcuts::active_chord("refresh_model_catalog", &cfg);
        let refreshing_this = app
            .preferences
            .catalogue_pending
            .as_ref()
            .is_some_and(|(_, p)| p == name);
        out.push(
            Row::new(
                Kind::Edit(Field::Model),
                "Enter model ID…",
                format!("via {name} ({enter_chord})"),
            )
            .help("Enter an exact custom model ID for this provider. Customizable shortcut in Appearance -> Shortcuts."),
        );
        out.push(
            Row::new(
                Kind::Default(name.into()),
                "New-session fallback",
                if p["default"].as_bool().unwrap_or(false) {
                    "Active fallback"
                } else {
                    "Set as fallback ↵"
                }
                .into(),
            )
            .help(
                "Used only when no valid last-used model exists (starts with this provider's default model). Never switches open sessions or fails over errors.",
            ),
        );
        out.push(
            Row::new(
                Kind::Refresh(name.into()),
                "Refresh catalog",
                if refreshing_this {
                    format!("{} Refreshing…", super::pulse::spinner(app.frame))
                } else {
                    format!("Update models ({refresh_chord})")
                },
            )
            .help(if refreshing_this {
                "• Refreshing catalog — repeat presses are ignored until this completes."
            } else {
                "Fetch the model list without changing the active session. Customizable shortcut in Appearance -> Shortcuts."
            }),
        );
    } else {
        out.push(Row::new(
            Kind::Navigate(Page::Connections),
            "Set up a provider",
            "Open Connections →".into(),
        ));
    }
    out
}

fn knob_choices(app: &App, key: &str) -> Option<Vec<String>> {
    let k = app.settings["knobs"]
        .as_array()?
        .iter()
        .find(|k| k["key"].as_str() == Some(key))?;
    let thinking_required = app.settings["thinking_required"].as_bool() == Some(true);
    let thinking_disabled = app.settings["thinking_disabled"].as_bool() == Some(true)
        || app
            .lookup_model_info(app.provider(), app.model())
            .is_some_and(|m| {
                m.reasoning_support() == Some(false)
                    || m.reasoning_options
                        .as_ref()
                        .is_some_and(|v| !v.iter().any(|e| e != "off"))
            });
    if key == "thinking" || k["kind"] == "bool" {
        if key == "thinking" && thinking_required {
            return Some(vec!["on".into()]);
        }
        if key == "thinking" && thinking_disabled {
            return Some(vec!["off".into()]);
        }
        return Some(vec!["off".into(), "on".into()]);
    }
    if key == "effort" {
        if thinking_disabled {
            return None;
        }
        let mut list = Vec::new();
        if let Some(arr) = k["choices"].as_array() {
            for v in arr {
                if let Some(s) = v.as_str() {
                    if s != "off"
                        && s != "none"
                        && s != "disabled"
                        && s != super::ROUTE_DEFAULT
                        && !list.iter().any(|x| x == s)
                    {
                        list.push(s.to_string());
                    }
                }
            }
        }
        runeengine::settings::providers::sort_efforts(&mut list);
        if list.is_empty() {
            return None;
        }
        if !thinking_required {
            list.insert(0, "off".to_string());
        }
        return Some(list);
    }
    let list: Vec<String> = k["choices"]
        .as_array()?
        .iter()
        .filter_map(|v| v.as_str().map(String::from))
        .collect();
    if list.is_empty() {
        None
    } else {
        Some(list)
    }
}

fn cycle_knob(app: &mut App, key: &str, delta: isize) -> bool {
    let Some(choices) = knob_choices(app, key) else {
        return false;
    };
    if choices.is_empty() {
        return false;
    }
    let curr = if key == "effort" {
        app.effort_choice(&choices)
    } else if key == "thinking" {
        if app.thinking() {
            "on".to_string()
        } else {
            "off".to_string()
        }
    } else {
        panels::value_of(&app.settings["settings"], key)
    };
    let at = choices
        .iter()
        .position(|c| c.eq_ignore_ascii_case(&curr))
        .unwrap_or(0);
    let len = choices.len();
    let next = if delta > 0 {
        (at + 1) % len
    } else if delta < 0 {
        (at + len - 1) % len
    } else {
        at
    };
    if next != at {
        let new_val = if key == "thinking" {
            if choices[next].eq_ignore_ascii_case("on") {
                "true"
            } else {
                "false"
            }
        } else {
            choices[next].as_str()
        };
        schedule_apply(app, key, new_val);
    }
    true
}

fn sampling_rows(app: &App) -> Vec<Row> {
    let mut out: Vec<Row> = Vec::new();
    let order = [
        "thinking",
        "effort",
        "temperature",
        "top_p",
        "frequency_penalty",
        "presence_penalty",
        "max_output",
        "stop",
    ];
    let mut knobs: Vec<&Value> = app.settings["knobs"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    knobs.sort_by_key(|k| {
        order
            .iter()
            .position(|n| Some(*n) == k["key"].as_str())
            .unwrap_or(order.len())
    });

    let effort_suppressed = app.settings["suppressed"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|s| s["key"].as_str() == Some("effort") && s["permanent"].as_bool() == Some(true));
    let thinking_suppressed = app.settings["suppressed"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|s| s["key"].as_str() == Some("thinking") && s["permanent"].as_bool() == Some(true));
    let effort_choices_count = app.settings["knobs"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|k| k["key"].as_str() == Some("effort"))
        .and_then(|k| k["choices"].as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .filter(|s| *s != "off" && *s != "none" && *s != "disabled")
                .count()
        })
        .unwrap_or(0);

    let has_effort_levels = !effort_suppressed && effort_choices_count > 0;

    for knob in knobs {
        let Some(key) = knob["key"].as_str() else {
            continue;
        };

        if app.settings["suppressed"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|s| s["key"].as_str() == Some(key) && s["permanent"].as_bool() == Some(true))
        {
            continue;
        }
        // Deduplicate reasoning settings:
        // 1. If provider/model supports effort levels, omit redundant "thinking" row.
        // 2. If provider/model only supports binary thinking (or effort suppressed / no effort choices), omit "effort" row and show "thinking".
        // 3. If model does not reason at all, omit "effort" and let "thinking" show Unavailable.
        if key == "thinking" && has_effort_levels {
            continue;
        }
        if key == "effort" && (!has_effort_levels || (effort_suppressed && thinking_suppressed)) {
            continue;
        }

        if let Some(group) = match key {
            "thinking" | "effort" => Some("REASONING"),
            "temperature" => Some("SAMPLING"),
            "max_output" => Some("OUTPUT"),
            _ => None,
        } {
            if group != "REASONING" || !out.iter().any(|r| r.label == "REASONING") {
                out.push(Row::new(Kind::Fact, group, String::new()));
            }
        }
        let suppression = app.settings["suppressed"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|s| s["key"].as_str() == Some(key) && s["permanent"].as_bool() == Some(true));
        let label = knob["label"].as_str().unwrap_or(key);
        out.push(match suppression {
            Some(s) => Row::new(Kind::Fact, label, "Unavailable".into()).note(
                s["reason"]
                    .as_str()
                    .unwrap_or("Not supported by this endpoint."),
            ),
            None => {
                let choices = knob_choices(app, key);
                let raw_val = if key == "effort" {
                    super::effort_label(&app.effort_choice(choices.as_deref().unwrap_or(&[])))
                        .to_string()
                } else if key == "thinking" {
                    if app.thinking() {
                        "on".to_string()
                    } else {
                        "off".to_string()
                    }
                } else {
                    panels::value_of(&app.settings["settings"], key)
                };
                let disp_val = if let Some(ref opts) = choices {
                    let labels: Vec<&str> = opts
                        .iter()
                        .map(|c| {
                            if key == "effort" {
                                super::effort_label(c)
                            } else {
                                c.as_str()
                            }
                        })
                        .collect();
                    fixed_pill(&raw_val, &labels)
                } else {
                    raw_val
                };
                let off_reads = matches!(key, "thinking" | "effort")
                    .then(|| app.lookup_model_info(app.provider(), app.model()))
                    .flatten();
                let off_hint = matches!(key, "thinking" | "effort")
                    .then(|| router_off_hint(provider_api(app, app.provider()), off_reads.as_ref()))
                    .flatten();
                let mut help = knob["help"].as_str().unwrap_or("").to_string();
                if let Some((_, explanation)) = off_hint {
                    help.push(' ');
                    help.push_str(explanation);
                }
                let mut row =
                    Row::new(Kind::Edit(Field::Knob(key.into())), label, disp_val).help(&help);
                if let Some((note, _)) = off_hint {
                    row = row.note(format!("←→ switches and saves · {note}"));
                } else if choices.is_some() {
                    row = row.note("←→ switches and saves");
                }
                row
            }
        });
    }
    out.push(Row::new(
        Kind::Fact,
        "AUXILIARY MODELS — SENSITIVE AREA",
        "Every session (rune.toml) · Injudicious changes impact performance, safety, and memory"
            .into(),
    ));
    out.push(Row::new(
        Kind::Fact,
        "Classifier status",
        app.settings["classifier_status"]["reason"]
            .as_str()
            .unwrap_or("Requires CLASSIFIER.md and Auto/Full mode")
            .into(),
    ));
    for prefix in [
        "classifier.",
        "compact.",
        "sub_agent.",
        "title.",
        "sanitizer.",
    ] {
        for field in runeengine::settings::configuration::FIELDS
            .iter()
            .filter(|f| f.key.starts_with(prefix))
        {
            if field.key == "sub_agent.models" {
                let pool = sub_agent_pool(app);
                let active = pool.iter().filter(|(_, _, en)| *en).count();
                let added = pool.len();
                out.push(
                    Row::new(
                        Kind::Navigate(Page::SubAgentModels),
                        field.key,
                        format!("[ {active} active · {added} added, default disabled ↵ ]"),
                    )
                    .help(field.help)
                    .note("Enter opens search + horizontal model pool"),
                );
                continue;
            }
            let value = field
                .key
                .split('.')
                .fold(&app.settings["configuration"], |v, k| &v[k]);
            let role = field.key.split('.').next().unwrap_or("");
            if field.key.ends_with(".thinking") {
                let (p_name, m_id, _, _) = aux_model_spec(app, role);
                let info = app.lookup_model_info(&p_name, &m_id);
                let api = provider_api(app, &p_name);
                let choices = aux_thinking_choices(app, role);
                if choices.is_empty() {
                    out.push(
                        Row::new(Kind::Fact, field.key, "Unavailable".into())
                            .help(field.help)
                            .note("Not supported by this model or disabled in Alt+C."),
                    );
                } else if choices.len() == 1
                    && info.as_ref().is_some_and(|m| {
                        m.thinking_required && m.efforts.is_empty() && api != "9router"
                    })
                {
                    out.push(
                        Row::new(Kind::Fact, field.key, "On (Mandatory)".into())
                            .help(field.help)
                            .note("Mandatory for this model."),
                    );
                } else {
                    let curr = aux_thinking_current(app, role, value, &choices);
                    let disp = if choices.len() > 1 {
                        let labels: Vec<&str> = choices.iter().map(String::as_str).collect();
                        format!("{} · {}", fixed_pill(&curr, &labels), choices.join(", "))
                    } else {
                        curr
                    };
                    out.push(
                        Row::new(Kind::Edit(Field::Global(field.key.into())), field.key, disp)
                            .help(field.help),
                    );
                }
                continue;
            }
            let shown = if value.is_null()
                || value.as_str() == Some("auto")
                || value.as_str() == Some("null")
            {
                if field.key.ends_with(".model") {
                    format!(
                        "Inherited · {} / {}",
                        app.provider(),
                        app.settings["settings"]["model"]
                            .as_str()
                            .unwrap_or("selected model")
                    )
                } else if field.key.ends_with(".timeout") {
                    field.default.trim_matches('"').to_string()
                } else if field.key.ends_with(".max_output_tokens") {
                    let (_, m_id, max_out, _) = aux_model_spec(app, role);
                    let role_def = serde_json::from_str::<Value>(field.default)
                        .expect("FIELDS default is valid JSON")
                        .as_u64()
                        .expect("output token field has an integer default");
                    let effective = max_out.map(|m| role_def.min(m)).unwrap_or(role_def);
                    match max_out {
                        Some(m) => format!("Auto · {effective} tokens ({m_id} max: {m})"),
                        None => format!("Auto · {effective} tokens ({m_id})"),
                    }
                } else if field.key == "compact.fallback_context_tokens" {
                    let (_, m_id, _, ctx) = aux_model_spec(app, "compact");
                    match ctx {
                        Some(w) => format!("Auto · {} tokens ({m_id})", thousands(w)),
                        None => format!(
                            "Auto · {} tokens (Default · {m_id})",
                            thousands(
                                serde_json::from_str::<u64>(field.default)
                                    .expect("FIELDS count default")
                            )
                        ),
                    }
                } else if field.key == "sub_agent.max_concurrent" {
                    field.default.to_string()
                } else {
                    "Auto".to_string()
                }
            } else if field.key.ends_with(".excluded_tools")
                || field.key.ends_with(".context_tools")
            {
                if let Some(arr) = value.as_array() {
                    if arr.is_empty() {
                        if field.key.ends_with(".context_tools") {
                            "None (no historical tools)"
                        } else {
                            "None (reviews all tools)"
                        }
                        .to_string()
                    } else {
                        format!(
                            "{} tools {}",
                            arr.iter().filter(|v| v.is_string()).count(),
                            if field.key.ends_with(".context_tools") {
                                "included in context"
                            } else {
                                "excluded"
                            }
                        )
                    }
                } else {
                    value.to_string()
                }
            } else if field.key.ends_with(".model") && value.is_object() {
                if let (Some(p), Some(id)) = (
                    value.get("provider").and_then(Value::as_str),
                    value.get("id").and_then(Value::as_str),
                ) {
                    format!("{p}:{id}")
                } else {
                    value.to_string()
                }
            } else if let Some(s) = value.as_str() {
                s.into()
            } else {
                value.to_string()
            };
            out.push(
                Row::new(
                    Kind::Edit(Field::Global(field.key.into())),
                    field.key,
                    shown,
                )
                .help(field.help),
            );
        }
    }
    out.push(
        Row::new(
            Kind::ReloadClassifier,
            "Reload classifier policy",
            "[ Reload policy ↵ ]".into(),
        )
        .help("Available when no turn is running. Missing rules never activate the classifier."),
    );
    out
}

fn sub_agent_pool(app: &App) -> Vec<(String, String, bool)> {
    let val = &app.settings["configuration"]["sub_agent"]["models"];
    val.as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let p = item["provider"].as_str()?.to_string();
            let id = item["id"].as_str()?.to_string();
            let en = item["enabled"].as_bool().unwrap_or(false);
            Some((p, id, en))
        })
        .collect()
}

fn save_sub_agent_pool(app: &mut App, entries: &[(String, String, bool)], d: &mut Driver) {
    let arr: Vec<Value> = entries
        .iter()
        .map(|(p, id, en)| serde_json::json!({ "provider": p, "id": id, "enabled": en }))
        .collect();
    if !app.settings["configuration"].is_object() {
        app.settings["configuration"] = serde_json::json!({});
    }
    if !app.settings["configuration"]["sub_agent"].is_object() {
        app.settings["configuration"]["sub_agent"] = serde_json::json!({});
    }
    app.settings["configuration"]["sub_agent"]["models"] = Value::Array(arr.clone());
    let payload = serde_json::to_string(&arr).unwrap_or_else(|_| "[]".into());
    apply(app, "sub_agent.models", &payload, d);
}

fn active_sub_agent_using<'a>(app: &'a App, provider: &str, id: &str) -> Option<&'a str> {
    let target = format!("{provider}:{id}");
    app.sub_agents
        .iter()
        .find(|sa| {
            matches!(sa.status.as_str(), "running" | "waiting_permission") && sa.model == target
        })
        .map(|sa| sa.name.as_str())
}

/// The pool as the screen currently shows it: the staged draft when one is
/// open, else the saved pool.
fn sub_agent_view_pool(app: &App) -> Vec<(String, String, bool)> {
    app.preferences
        .sub_agent_draft
        .clone()
        .unwrap_or_else(|| sub_agent_pool(app))
}

fn sub_agent_draft_dirty(app: &App) -> bool {
    app.preferences
        .sub_agent_draft
        .as_ref()
        .is_some_and(|draft| draft != &sub_agent_pool(app))
}

/// Stage a pool edit on the page itself; it lands only when Apply is pressed.
fn stage_sub_agent_pool(app: &mut App, entries: Vec<(String, String, bool)>) {
    if entries == sub_agent_pool(app) {
        app.preferences.sub_agent_draft = None;
    } else {
        app.preferences.sub_agent_draft = Some(entries);
    }
}

/// Add or remove a disabled sub-agent model immediately, across processes.
/// Only membership of disabled entries is safe to persist now: the enabled
/// list sent to the AI does not change. Pending enable/disable toggles already
/// on screen are kept intact.
fn change_sub_agent_membership(app: &mut App, d: &mut Driver, provider: &str, id: &str, add: bool) {
    let mut saved = sub_agent_pool(app);
    if add {
        if !saved.iter().any(|(p, m, _)| p == provider && m == id) {
            saved.push((provider.to_string(), id.to_string(), false));
        }
    } else {
        saved.retain(|(p, m, _)| !(p == provider && m == id));
    }
    let mut clear = false;
    if let Some(draft) = app.preferences.sub_agent_draft.as_mut() {
        if add {
            if !draft.iter().any(|(p, m, _)| p == provider && m == id) {
                draft.push((provider.to_string(), id.to_string(), false));
            }
        } else {
            draft.retain(|(p, m, _)| !(p == provider && m == id));
        }
        if *draft == saved {
            clear = true;
        }
    }
    if clear {
        app.preferences.sub_agent_draft = None;
    }
    save_sub_agent_pool(app, &saved, d);
    settle(app);
}

/// Apply the staged pool in one write, re-checking every active worker first.
/// Leaves `SubAgentModels` only when the change is accepted and valid; when
/// refused (e.g. active worker using the model), stays on the page.
fn apply_sub_agent_draft(app: &mut App, d: &mut Driver) {
    let Some(draft) = app.preferences.sub_agent_draft.clone() else {
        app.preferences.back();
        settle(app);
        notice(app, "No pending sub-agent model changes.", Tone::Good);
        return;
    };
    let saved = sub_agent_pool(app);
    if draft == saved {
        app.preferences.sub_agent_draft = None;
        app.preferences.back();
        settle(app);
        notice(app, "No pending sub-agent model changes.", Tone::Good);
        return;
    }
    // Re-check active sub-agents against the full draft before persisting anything.
    for (p, id, was_on) in &saved {
        if *was_on {
            let next_on = draft
                .iter()
                .find(|(dp, did, _)| dp == p && did == id)
                .map(|(_, _, en)| *en);
            if next_on != Some(true) {
                if let Some(worker) = active_sub_agent_using(app, p, id) {
                    let action = if next_on.is_none() {
                        "remove"
                    } else {
                        "disable"
                    };
                    notice(
                        app,
                        &format!("Cannot {action} {p}:{id} while sub-agent `{worker}` is active."),
                        Tone::Warning,
                    );
                    return;
                }
            }
        }
    }
    let count = draft.len();
    app.preferences.sub_agent_draft = None;
    save_sub_agent_pool(app, &draft, d);
    app.preferences.back();
    settle(app);
    notice(
        app,
        &format!("Saved sub-agent model pool ({count} entries)."),
        Tone::Good,
    );
}

fn sub_agent_model_rows(app: &App) -> Vec<Row> {
    let pool = sub_agent_view_pool(app);
    let mut out = vec![Row::new(Kind::Fact, "ADDED MODELS", String::new())];
    if pool.is_empty() {
        out.push(Row::new(
            Kind::Fact,
            "(none added yet)",
            "Select a model below to add disabled immediately".into(),
        ));
    } else {
        for (idx, (p, id, on)) in pool.iter().enumerate() {
            let mark = if *on { "[✓]" } else { "[ ]" };
            let in_use = active_sub_agent_using(app, p, id).is_some();
            let state = match (*on, in_use) {
                (true, true) => "enabled · in use",
                (true, false) => "enabled",
                (false, _) => "disabled",
            };
            out.push(
                Row::new(
                    Kind::SubAgentToggle {
                        provider: p.clone(),
                        id: id.clone(),
                    },
                    &format!("{}. {mark} {p}:{id}", idx + 1),
                    state.into(),
                )
                .help("Space/Enter stages enable/disable · Del removes (staged while enabled)"),
            );
        }
    }
    // Apply and Cancel live on the page itself, between the two sections —
    // rendered exactly like the standard editor's Apply/Cancel/Use default
    // buttons (minus Use default: the pool has no default), just without
    // opening a new screen.
    out.push(
        Row::new(Kind::SubAgentApply, "Apply", String::new())
            .help("Saves enable/disable and enabled-model removals in one update; disabled adds/removes are immediate."),
    );
    out.push(
        Row::new(Kind::SubAgentCancel, "Cancel", String::new()).help(
            "Reverts pending enable/disable and enabled-model removals back to the saved pool.",
        ),
    );
    out.push(Row::new(Kind::Fact, "ALL MODELS", String::new()));
    let q = app.preferences.location.query.trim().to_ascii_lowercase();
    for p in provider_list(app) {
        let Some(pname) = p["name"].as_str() else {
            continue;
        };
        for m in p["models"].as_array().into_iter().flatten() {
            let Some(id) = m["id"].as_str() else {
                continue;
            };
            let full = format!("{pname}:{id}");
            if !q.is_empty() && !full.to_ascii_lowercase().contains(&q) {
                continue;
            }
            let in_use = active_sub_agent_using(app, pname, id).is_some();
            let status = pool
                .iter()
                .find(|(pp, mid, _)| pp == pname && mid == id)
                .map(|(_, _, en)| match (*en, in_use) {
                    (true, true) => "[added · active]",
                    (true, false) => "[added · enabled]",
                    (false, _) => "[added · disabled]",
                })
                .unwrap_or("");
            out.push(
                Row::new(
                    Kind::SubAgentAdd {
                        provider: pname.to_string(),
                        id: id.to_string(),
                    },
                    &full,
                    status.to_string(),
                )
                .help("Enter adds disabled immediately or removes disabled immediately · enabled changes need Apply"),
            );
        }
    }
    out
}

fn sub_agent_models_body(app: &App, rows: &[Row], width: usize) -> (Sink, usize) {
    let inner = width.saturating_sub(4).max(16);
    let selected = app
        .preferences
        .location
        .row
        .min(rows.len().saturating_sub(1));
    let list_focused = !app.preferences.tabs && app.preferences.location.focus == ModelFocus::List;
    let mut body = Sink::default();
    let mut selection_line = 0usize;
    let mut has_all_models = false;

    for (i, row) in rows.iter().enumerate() {
        if i == selected {
            selection_line = body.lines.len();
        }
        if row.is_section_header() {
            if !body.lines.is_empty() {
                body.push(String::new());
                if i == selected {
                    selection_line = body.lines.len();
                }
            }
            body.push(format!("  {ACCENT}{BOLD}{}{RESET}", safe(&row.label)));
            continue;
        }
        match &row.kind {
            Kind::Fact => {
                body.push(format!(
                    "  {MUTED}{}  {}{RESET}",
                    safe(&row.label),
                    safe(&row.value)
                ));
            }
            Kind::SubAgentToggle { .. } => {
                let is_sel = list_focused && i == selected;
                let chev = if is_sel {
                    format!("{ACCENT}›{RESET}")
                } else {
                    " ".to_string()
                };
                let enabled = row.value == "enabled";
                let status_ink = if enabled { OK } else { MUTED };
                let label_ink = if is_sel {
                    format!("{ACCENT}{BOLD}")
                } else {
                    TEXT.to_string()
                };
                let right = ansi::truncate(&row.value, 12);
                let left_room = inner.saturating_sub(ansi::width(&right) + 4).max(12);
                let left = ansi::truncate(&safe(&row.label), left_room);
                let styled_left = if enabled {
                    left.replacen("[✓]", &format!("{OK}[✓]{label_ink}"), 1)
                } else {
                    left.replacen("[ ]", &format!("{MUTED}[ ]{label_ink}"), 1)
                };
                let pad = inner.saturating_sub(2 + ansi::width(&left) + ansi::width(&right));
                body.push_at(
                    format!(
                        "  {chev} {label_ink}{styled_left}{RESET}{}{status_ink}{right}{RESET}",
                        " ".repeat(pad.max(1))
                    ),
                    Hit::Settings(Target::Row(i)),
                );
            }
            Kind::SubAgentApply | Kind::SubAgentCancel => {
                // One clear line separates the action pair from the list
                // above it, matching the page's section rhythm.
                if matches!(row.kind, Kind::SubAgentApply) && !body.lines.is_empty() {
                    body.push(String::new());
                    if i == selected {
                        selection_line = body.lines.len();
                    }
                }
                // The standard editor's button rendering: cursor field, one
                // space, neutral ink — focused is TEXT and bold, otherwise
                // MUTED. No value text, no brackets.
                let is_sel = list_focused && i == selected;
                body.push_at(
                    format!(
                        "  {ACCENT}{} {}{}{}{RESET}",
                        if is_sel { "❯" } else { " " },
                        if is_sel { TEXT } else { MUTED },
                        if is_sel { BOLD } else { "" },
                        safe(&row.label),
                    ),
                    Hit::Settings(Target::Row(i)),
                );
            }
            Kind::SubAgentAdd { .. } => {
                has_all_models = true;
                let is_sel = list_focused && i == selected;
                let chev = if is_sel {
                    format!("{ACCENT}›{RESET}")
                } else {
                    format!("{MUTED}›{RESET}")
                };
                let label_ink = if is_sel {
                    format!("{ACCENT}{BOLD}")
                } else {
                    TEXT.to_string()
                };
                let right = if row.value.is_empty() {
                    String::new()
                } else {
                    format!("  {ACCENT}{}{RESET}", safe(&row.value))
                };
                let left_room = inner.saturating_sub(ansi::width(&right) + 4).max(12);
                let left = ansi::truncate(&safe(&row.label), left_room);
                body.push_at(
                    format!("  {chev} {label_ink}{left}{RESET}{right}"),
                    Hit::Settings(Target::Row(i)),
                );
            }
            _ => {}
        }
    }
    if !has_all_models {
        body.push(format!(
            "  {MUTED}No matching models across active connections.{RESET}"
        ));
    }
    (body, selection_line)
}

fn provider_rows(app: &App) -> Vec<Row> {
    if let Page::Provider(name) = &app.preferences.location.page {
        let Some(p) = provider_list(app)
            .into_iter()
            .find(|p| p["name"].as_str() == Some(name))
        else {
            if service_of(app, name).is_some() {
                return service_page(app, name);
            }
            return vec![Row::new(
                Kind::Fact,
                "Provider unavailable",
                "Return to Connections and refresh.".into(),
            )];
        };
        let is_active = name == app.provider();
        let is_default = p["default"].as_bool().unwrap_or(false);
        let endpoint_url = p["base_url"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| {
                runeengine::settings::providers::preset(name).map(|pr| pr.build("").base_url)
            })
            .unwrap_or_else(|| "Standard API".to_string());
        let models_cnt = p["models"].as_array().map(|a| a.len()).unwrap_or(0);
        let status_desc = match (is_active, is_default) {
            (true, true) => "Active session · Fallback (if no history)",
            (true, false) => "Active session",
            (false, true) => "Configured · Fallback (if no history)",
            (false, false) => "Configured on this device",
        };
        let mut out = vec![
            Row::new(Kind::Fact, "ENDPOINT", String::new()),
            Row::new(
                Kind::Edit(Field::BaseUrl(name.clone())),
                "Base URL",
                endpoint_url,
            )
            .help("Where this connection is reached. Saved only after a request there succeeds; Use default puts back the preset's address."),
            Row::new(Kind::Fact, "Status", format!("{status_desc} · {models_cnt} models")),
            credential_row(app, p),
            Row::new(Kind::Edit(Field::Key(name.clone())), "Add API key", "Add key ↵".into())
                .help("Adds a named key to this provider's ring without replacing existing keys."),
        ];
        if let Some(keys) = p["keys_list"].as_array() {
            for k in keys {
                let pos = k["position"].as_u64().unwrap_or(1) as usize;
                let k_name = k["name"]
                    .as_str()
                    .map(String::from)
                    .unwrap_or_else(|| format!("Key {pos}"));
                let preview = k["preview"].as_str().unwrap_or("••••••••");
                out.push(
                    Row::new(
                        Kind::Edit(Field::RemoveKey(name.clone(), pos)),
                        &k_name,
                        format!("{preview}   remove ↵"),
                    )
                    .help("Removal requires confirmation. Press Enter to review."),
                );
            }
        } else {
            for n in 1..=p["keys"].as_u64().unwrap_or(0) {
                out.push(
                    Row::new(
                        Kind::Edit(Field::RemoveKey(name.clone(), n as usize)),
                        &format!("Key {n}"),
                        "••••••••   remove ↵".into(),
                    )
                    .help("Removal requires confirmation. Press Enter to review."),
                );
            }
        }
        out.extend(service_access_rows(app, name, true));
        return out;
    }
    let names = connection_names(app);
    let mut out = Vec::new();
    if let Some(note) = credentials_unavailable(app) {
        out.push(Row::new(
            Kind::Fact,
            "CREDENTIALS",
            format!("Unavailable · {}", store_trouble(app)),
        ));
        out.push(
            Row::new(
                Kind::Edit(Field::NewCredentialStore),
                "Start a new credential store",
                "set the old one aside ↵".into(),
            )
            .help(note),
        );
    }
    out.push(Row::new(
        Kind::Fact,
        "CONNECTIONS",
        format!("{} configured", names.len()),
    ));
    out.push(
        Row::new(
            Kind::Fact,
            "Provider",
            format!("{:^4}    {:^16}", "Keys", "State"),
        )
        .note("Serves"),
    );
    for name in &names {
        let model = provider_list(app)
            .into_iter()
            .find(|p| p["name"].as_str() == Some(name));
        let service = service_of(app, name);
        let (keys, ready, keyless) = match (model, service) {
            (Some(p), _) => (
                p["keys"].as_u64().unwrap_or(0),
                p["ready"].as_u64().unwrap_or(0),
                !p["needs_key"].as_bool().unwrap_or(false),
            ),
            (None, Some(s)) => (
                s["keys"].as_u64().unwrap_or(0),
                s["ready"].as_u64().unwrap_or(0),
                adapter_of(app, s["api"].as_str().unwrap_or(""))
                    .is_some_and(|a| a["key"] != "required"),
            ),
            (None, None) => (0, 0, false),
        };
        let held = model
            .map(|p| &p["key_state"])
            .or(service.map(|s| &s["key_state"]))
            .and_then(Value::as_str);
        let state = match (keys, ready) {
            _ if held == Some("unavailable") => "Unavailable",
            _ if held == Some("missing") => "Key missing",
            (0, _) if keyless => "Keyless",
            (0, _) => "Not configured",
            (_, 0) => "Resting",
            _ => "Configured",
        };
        // Credentials being available is not a successful API health check.
        let badge = format!("{:^4}    {:^16}", keys, state);
        let mut serves = Vec::new();
        if let Some(p) = model {
            serves.push(if name == app.provider() {
                "Models (active)"
            } else {
                "Models"
            });
            if p["default"].as_bool().unwrap_or(false) {
                serves.push("Fallback");
            }
        }
        if let Some(s) = service {
            if !s["search"].is_null() {
                serves.push("Search");
            }
            if !s["fetch"].is_null() {
                serves.push("Fetch");
            }
        }
        out.push(
            Row::new(Kind::Navigate(Page::Provider(name.clone())), name, badge)
                .note(serves.join(" · "))
                .help("Manage account credentials and endpoint addresses. Tool providers are managed in Tools."),
        );
    }
    out.push(
        Row::new(
            Kind::Navigate(Page::AddProvider),
            "Add connection",
            format!(
                "{}    {ACCENT}{:^16}{RESET}",
                " ".repeat(4),
                "+ new connection"
            ),
        )
        .note("Models · Search · Fetch")
        .help("Add a model provider, or a service that searches the web or reads pages for the tools."),
    );
    out
}

/// Every connection, model and service alike, once each, by name.
fn connection_names(app: &App) -> Vec<String> {
    let mut names: Vec<String> = provider_list(app)
        .into_iter()
        .chain(service_list(app))
        .filter_map(|c| c["name"].as_str().map(String::from))
        .collect();
    names.sort_by_key(|n| n.to_lowercase());
    names.dedup();
    names
}

fn service_list(app: &App) -> Vec<&Value> {
    app.providers["services"]
        .as_array()
        .into_iter()
        .flatten()
        .collect()
}

fn service_of<'a>(app: &'a App, name: &str) -> Option<&'a Value> {
    app.providers["services"]
        .as_array()?
        .iter()
        .find(|s| s["name"].as_str() == Some(name))
}

fn adapter_of<'a>(app: &'a App, id: &str) -> Option<&'a Value> {
    app.providers["adapters"]
        .as_array()?
        .iter()
        .find(|a| a["id"].as_str() == Some(id))
}

fn service_name(service: Service) -> &'static str {
    match service {
        Service::Search => "search",
        Service::Fetch => "fetch",
    }
}

fn service_title(service: Service) -> &'static str {
    match service {
        Service::Search => "Web search",
        Service::Fetch => "Web fetch",
    }
}

/// The connection serving `service` now, as the engine names it — from the
/// settings description, re-read after every settings change, else from the
/// connection list, re-read after every connection change.
fn serving(app: &App, service: Service) -> String {
    app.settings["web"][service_name(service)]
        .as_str()
        .or_else(|| app.providers["web"][service_name(service)].as_str())
        .unwrap_or("")
        .to_string()
}

/// Take `route` off the routes `name` keeps for `svc`. The route in use stays
/// until another is used or the service is switched off — a service is
/// never left on with no route.
fn forget_route(app: &mut App, d: &mut Driver, name: &str, svc: Service, route: &str) {
    let mut state = ServiceState::of(app, name);
    if state.uses(svc).as_ref().and_then(|u| u.route.as_deref()) == Some(route) {
        *state.uses(svc) = None;
    }
    state.kept(svc).retain(|r| r != route);
    state.send(
        app,
        d,
        &format!(
            "{route} removed from {name}'s {} routes.",
            service_name(svc)
        ),
        "Saving…",
    );
}

/// The routes `name` keeps for `svc`, in the order they were added.
fn kept_routes(app: &App, name: &str, svc: Service) -> Vec<String> {
    service_of(app, name)
        .map(|s| &s["routes"][service_name(svc)])
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| r.as_str().map(String::from))
        .collect()
}

/// The page of a connection that serves only the tools.
fn service_page(app: &App, name: &str) -> Vec<Row> {
    let Some(s) = service_of(app, name) else {
        return Vec::new();
    };
    let api = s["api"].as_str().unwrap_or(name);
    let adapter = adapter_of(app, api);
    let title = adapter.and_then(|a| a["title"].as_str()).unwrap_or(api);
    let split = adapter.is_some_and(|a| a["split"].as_bool().unwrap_or(false));
    let mut out = vec![
        Row::new(Kind::Fact, "ENDPOINT", String::new()),
        Row::new(Kind::Fact, "Service", title.to_string()),
        Row::new(
            Kind::Edit(Field::ServiceUrl(name.into(), Service::Search)),
            if split { "Search URL" } else { "Base URL" },
            s["base_url"].as_str().unwrap_or("").to_string(),
        )
        .help("Where this account is reached. Provider requests are added and checked in Tools; Use default restores the vendor address."),
    ];
    if split {
        out.push(
            Row::new(
                Kind::Edit(Field::ServiceUrl(name.into(), Service::Fetch)),
                "Fetch URL",
                s["fetch_url"].as_str().unwrap_or("").to_string(),
            )
            .help("Where page reading is reached; this vendor serves it on a host of its own."),
        );
    }

    let needs_key = adapter.is_some_and(|a| a["key"] != "none");
    if needs_key {
        out.push(credential_row(app, s));
        out.push(
            Row::new(
                Kind::Edit(Field::Key(name.into())),
                "Add API key",
                "Add key ↵".into(),
            )
            .help("Adds a named key to this connection's ring; a refused key rotates to the next."),
        );
        for k in s["keys_list"].as_array().into_iter().flatten() {
            let pos = k["position"].as_u64().unwrap_or(1) as usize;
            let k_name = k["name"]
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| format!("Key {pos}"));
            let preview = k["preview"].as_str().unwrap_or("••••••••");
            out.push(
                Row::new(
                    Kind::Edit(Field::RemoveKey(name.into(), pos)),
                    &k_name,
                    format!("{preview}   remove ↵"),
                )
                .help("Removal requires confirmation. Press Enter to review."),
            );
        }
    }
    out.push(Row::new(Kind::Fact, "REMOVE", String::new()));
    out.push(
        Row::new(
            Kind::Edit(Field::RemoveService(name.into())),
            "Remove connection",
            "Remove ↵".into(),
        )
        .help("Removes this connection; its keys stay in the vault. Esc keeps it."),
    );
    out
}

/// The rows of a search/fetch connection being set up.
fn service_setup_rows(app: &App, d: &ProviderDraft) -> Vec<Row> {
    let adapter = adapter_of(app, &d.preset);
    let key = adapter
        .and_then(|a| a["key"].as_str())
        .unwrap_or("required");
    let own_server = adapter.is_some_and(|a| a["base_url"].is_null());
    let mut out = vec![Row::new(Kind::Fact, "NOT SAVED YET", String::new())];
    out.push(
        Row::new(
            Kind::Edit(Field::SetupUrl),
            "Base URL",
            if !d.url.is_empty() {
                format!("[ {} ↵ ]", d.url)
            } else if own_server {
                "[ Set your server's address ↵ ]".into()
            } else {
                format!(
                    "{} (default)",
                    adapter.and_then(|a| a["base_url"].as_str()).unwrap_or("")
                )
            },
        )
        .help(if own_server {
            "The address of your own server, e.g. http://localhost:8888."
        } else {
            "Leave as is for the vendor's address; set one only for a proxy of your own."
        }),
    );
    let vault_keys = adapter.and_then(|a| a["keys"].as_u64()).unwrap_or(0);
    if key != "none" {
        out.push(
            Row::new(
                Kind::Edit(Field::SetupKeyName),
                "Key name",
                format!(
                    "[ {} ↵ ]",
                    if d.key_name.is_empty() {
                        "Primary"
                    } else {
                        &d.key_name
                    }
                ),
            )
            .help("Label to distinguish this key in the connection's key ring."),
        );
        out.push(
            Row::new(
                Kind::Edit(Field::SetupKey),
                "API key",
                if !d.key.is_empty() {
                    "••••••••  [ edit ↵ ]".into()
                } else if vault_keys > 0 {
                    format!(
                        "[ {vault_keys} key{} in the vault ↵ ]",
                        if vault_keys == 1 { "" } else { "s" }
                    )
                } else if key == "optional" {
                    "[ Optional ↵ ]".into()
                } else {
                    "[ Set API key ↵ ]".into()
                },
            )
            .help(&if vault_keys > 0 {
                format!(
                    "The vault still holds the key{} {} had: it is used unless you give a new one, which replaces {}.",
                    if vault_keys == 1 { "" } else { "s" },
                    d.name,
                    if vault_keys == 1 { "it" } else { "them" }
                )
            } else {
                adapter
                    .and_then(|a| a["key_hint"].as_str())
                    .unwrap_or("API key for this service")
                    .to_string()
            }),
        );
    }
    out.push(
        Row::new(Kind::Connect, "Save account", "Save ↵".into()).help(
            "Stores endpoint and credentials only. Add and prove search/fetch providers in Tools.",
        ),
    );
    out
}

/// A connection's services as the screen holds them, to change one thing and
/// send the whole wanted state (`service.save`).
struct ServiceState {
    name: String,
    api: String,
    base_url: Option<String>,
    fetch_url: Option<String>,
    search: Option<runeengine::proto::ServiceUse>,
    fetch: Option<runeengine::proto::ServiceUse>,
    routes: runeengine::proto::ServiceRoutes,
    zone: Option<String>,
}

impl ServiceState {
    fn of(app: &App, name: &str) -> ServiceState {
        let s = service_of(app, name);
        let text = |key: &str| {
            s.and_then(|s| s[key].as_str())
                .filter(|t| !t.is_empty())
                .map(String::from)
        };
        let used = |svc: Service| {
            s.map(|s| &s[service_name(svc)])
                .filter(|u| !u.is_null())
                .map(|u| runeengine::proto::ServiceUse {
                    route: u["route"].as_str().map(String::from),
                })
        };
        ServiceState {
            name: name.to_string(),
            api: text("api")
                .or_else(|| web_ui::account_api(app, name).map(String::from))
                .unwrap_or_else(|| name.to_string()),
            base_url: text("base_url_set"),
            fetch_url: text("fetch_url_set"),
            search: used(Service::Search),
            fetch: used(Service::Fetch),
            routes: runeengine::proto::ServiceRoutes {
                search: kept_routes(app, name, Service::Search),
                fetch: kept_routes(app, name, Service::Fetch),
            },
            zone: text("zone"),
        }
    }

    fn uses(&mut self, service: Service) -> &mut Option<runeengine::proto::ServiceUse> {
        match service {
            Service::Search => &mut self.search,
            Service::Fetch => &mut self.fetch,
        }
    }

    fn kept(&mut self, service: Service) -> &mut Vec<String> {
        match service {
            Service::Search => &mut self.routes.search,
            Service::Fetch => &mut self.routes.fetch,
        }
    }

    fn send(self, app: &mut App, d: &mut Driver, done: &str, busy: &str) {
        send(app, d, Operation::Service(done.into()), busy, |id| {
            Command::ServiceSave {
                id,
                name: self.name,
                api: Some(self.api),
                base_url: self.base_url,
                fetch_url: self.fetch_url,
                search: self.search,
                fetch: self.fetch,
                routes: Some(self.routes),
                zone: self.zone,
                key_name: None,
                key: None,
            }
        });
    }
}

/// Ask a vendor what it offers (`service.options`), then open `then` with it.
fn ask_options(
    app: &mut App,
    d: &mut Driver,
    name: &str,
    api: &str,
    base_url: Option<String>,
    key: Option<String>,
    then: Field,
) {
    let (name, api) = (name.to_string(), api.to_string());
    send(
        app,
        d,
        Operation::Options(then),
        "Asking what it offers…",
        |id| Command::ServiceOptions {
            id,
            name,
            api: Some(api),
            base_url,
            key,
        },
    );
}

/// Open the editor for `field`, from its row when the page shows one.
fn edit_now(app: &mut App, field: Field, label: &str, help: &str) {
    let row = rows(app)
        .into_iter()
        .find(|r| r.kind == Kind::Edit(field.clone()))
        .unwrap_or_else(|| Row::new(Kind::Edit(field.clone()), label, String::new()).help(help));
    open_editor(app, field, &row);
}

/// Take the service setup one step further: ask for what is still missing,
/// or check and save it.
fn connect_service(app: &mut App, d: &mut Driver) {
    let Some(draft) = app.preferences.setup.as_ref() else {
        return;
    };
    let adapter = adapter_of(app, &draft.preset)
        .cloned()
        .unwrap_or(Value::Null);
    let key = adapter["key"].as_str().unwrap_or("required").to_string();
    let title = adapter["title"]
        .as_str()
        .unwrap_or(&draft.preset)
        .to_string();
    let (name, preset) = (draft.name.clone(), draft.preset.clone());
    let url = (!draft.url.trim().is_empty()).then(|| draft.url.trim().to_string());
    let secret = (!draft.key.trim().is_empty()).then(|| draft.key.trim().to_string());
    if adapter["base_url"].is_null() && url.is_none() {
        edit_now(
            app,
            Field::SetupUrl,
            "Base URL",
            "The address of your own server.",
        );
        return;
    }
    let vault_keys = adapter["keys"].as_u64().unwrap_or(0);
    if key == "required" && secret.is_none() && vault_keys == 0 {
        edit_now(app, Field::SetupKey, "API key", "");
        return;
    }
    let key_name = (!draft.key_name.trim().is_empty()).then(|| draft.key_name.trim().to_string());
    send(
        app,
        d,
        Operation::Connected(name.clone()),
        &format!("Saving {title} account…"),
        |id| Command::ServiceAccount {
            id,
            name,
            api: Some(preset),
            base_url: url,
            fetch_url: None,
            key_name,
            key: secret,
        },
    );
}

/// What a route/zone editor offers: what the vendor listed, and for routes a
/// way to type one it did not.
fn offered(app: &App, field: &Field) -> Vec<String> {
    if !matches!(field, Field::ServiceZone(_)) {
        return Vec::new();
    }
    app.preferences.offered["zones"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|z| z.as_str().map(String::from))
        .collect()
}

fn runtime_rows(app: &App) -> Vec<Row> {
    let mut out = Vec::new();
    out.push(Row::new(
        Kind::Fact,
        "MODEL REQUEST TIMEOUTS",
        String::new(),
    ));
    for provider in provider_list(app) {
        if let Some(name) = provider["name"].as_str() {
            out.push(
                Row::new(
                    Kind::Edit(Field::Timeout(name.into())),
                    name,
                    provider["timeout"]
                        .as_u64()
                        .map(|n| format!("{n}s"))
                        .unwrap_or_else(|| "Engine default".into()),
                )
                .help(
                    "Request timeout for this model connection. Empty restores the engine default.",
                ),
            );
        }
    }
    out.push(Row::new(Kind::Fact, "RETRY & RESILIENCE", String::new()));
    for (key, label, note) in [
        (
            "retry.max_attempts",
            "Retries",
            "Attempts after a failed request",
        ),
        (
            "retry.initial_delay",
            "Initial step",
            "Retry k waits step × k",
        ),
        (
            "retry.max_delay",
            "Max delay",
            "Past it the series restarts",
        ),
        (
            "retry.attempts_per_key",
            "Attempts per key",
            "How many tries one key gets before the ring moves on",
        ),
    ] {
        if let Some(row) = tool_config_row(app, key, label, note) {
            out.push(row);
        }
    }
    out.push(Row::new(
        Kind::Fact,
        "NETWORK & STREAM TIMEOUTS",
        String::new(),
    ));
    for (key, label, note) in [
        (
            "network.stream_idle_timeout",
            "Stall limit",
            "No data this long → retry",
        ),
        (
            "network.connect_timeout",
            "Connect timeout",
            "Connection establishment timeout",
        ),
        (
            "network.probe_timeout",
            "Probe timeout",
            "Explicit provider test timeout",
        ),
    ] {
        if let Some(row) = tool_config_row(app, key, label, note) {
            out.push(row);
        }
    }
    out
}

fn ui_scroll_lines_value(app: &App) -> u64 {
    if let Some(item) = app
        .preferences
        .deferred_config
        .iter()
        .find(|d| d.key == "ui.scroll_lines")
    {
        if let Some(n) = item.value.as_u64() {
            return n.clamp(1, 30);
        }
    }
    if let Some(n) = app.settings["configuration"]["ui"]["scroll_lines"].as_u64() {
        return n.clamp(1, 30);
    }
    super::runtime_configuration()
        .number("ui.scroll_lines")
        .clamp(1, 30)
}

fn ui_bool_value(app: &App, key: &str) -> bool {
    if let Some(item) = app
        .preferences
        .deferred_config
        .iter()
        .find(|d| d.key == key)
    {
        if let Some(b) = item.value.as_bool() {
            return b;
        }
    }
    if key == "ui.mouse" {
        return app.mouse;
    }
    if let Some(sub) = key.strip_prefix("ui.") {
        if let Some(b) = app.settings["configuration"]["ui"][sub].as_bool() {
            return b;
        }
    }
    super::runtime_configuration().flag(key)
}

fn set_ui_config_optimistic(app: &mut App, key: &str, value: Value) {
    if let Some(sub) = key.strip_prefix("ui.") {
        if !app.settings["configuration"].is_object() {
            app.settings["configuration"] = serde_json::json!({});
        }
        if !app.settings["configuration"]["ui"].is_object() {
            app.settings["configuration"]["ui"] = serde_json::json!({});
        }
        app.settings["configuration"]["ui"][sub] = value.clone();
    }
    if key == "ui.mouse" {
        if let Some(enabled) = value.as_bool() {
            if app.mouse != enabled {
                app.mouse = enabled;
                app.mouse_dirty = true;
            }
        }
    }
    schedule_config(app, key, value);
}

fn screen_rows(app: &App) -> Vec<Row> {
    if app.preferences.location.page == Page::Themes {
        return [
            theme::ThemeMode::Violet,
            theme::ThemeMode::Cyan,
            theme::ThemeMode::Amber,
        ]
        .into_iter()
        .map(|t| {
            Row::new(
                Kind::Theme(t),
                t.label(),
                if app.theme == t {
                    "Active"
                } else {
                    "Enter to apply"
                }
                .into(),
            )
            .help("Saved on this device. Arrows browse; Enter applies the selected theme.")
        })
        .collect();
    }
    let cfg = super::runtime_configuration().snapshot();
    let custom_count = super::shortcuts::overrides_map(&cfg).len();
    let mut out = vec![
        Row::new(Kind::Fact, "THEMES", String::new()),
        Row::new(
            Kind::Navigate(Page::Themes),
            "Color theme",
            format!("‹ {} ›", app.theme.label()),
        )
        .note("←→ switches and saves")
        .help("Left/Right changes theme immediately. Enter opens the theme list."),
        Row::new(
            Kind::Sidebar,
            "Conversation side panel",
            on_off(app.sidebar),
        )
        .note("Saved workspace setting")
        .help(
            "Show context, output, cache and spend beside the conversation. Saved across sessions.",
        ),
        Row::new(Kind::Fact, "SHORTCUTS", String::new()),
    ];
    for def in super::shortcuts::ALL {
        let chord = super::shortcuts::active_chord(def.id, &cfg);
        let customized = super::shortcuts::is_custom(def.id, &cfg);
        let desc = if customized {
            format!(
                "Custom (default: {}) · {}",
                def.default_chord, def.description
            )
        } else {
            def.description.to_string()
        };
        out.push(
            Row::new(Kind::Shortcut(def.id.into()), def.title, chord)
                .note(desc)
                .help("Press Enter to rebind via key capture (min 2 keys, conflict-checked). Overrides save to [shortcuts] in rune.toml."),
        );
    }
    if custom_count > 0 {
        out.push(
            Row::new(
                Kind::ResetShortcuts,
                "Reset all shortcuts",
                format!("[ Reset {custom_count} custom ↵ ]"),
            )
            .help("Restore all shortcuts to Rune defaults and remove [shortcuts] overrides from rune.toml."),
        );
    }
    let scroll_lines = ui_scroll_lines_value(app);
    let scroll_smooth = ui_bool_value(app, "ui.scroll_smooth");
    let auto_scroll = ui_bool_value(app, "ui.auto_scroll");
    let mouse = ui_bool_value(app, "ui.mouse");
    out.push(Row::new(Kind::Fact, "SCROLLING & POINTER", String::new()));
    out.push(
        Row::new(
            Kind::UiScrollLines,
            "Wheel scroll lines",
            format!("‹ {scroll_lines} ›"),
        )
        .note("←→ adjusts (1–30) · Enter steps")
        .help("Rows one wheel notch scrolls the transcript and readers (ui.scroll_lines, 1–30)."),
    );
    out.push(
        Row::new(
            Kind::UiBool("ui.scroll_smooth"),
            "Smooth wheel glide",
            on_off(scroll_smooth),
        )
        .note("←→ or Enter toggles")
        .help("Glide smoothly to where the wheel pointed instead of jumping per notch (ui.scroll_smooth)."),
    );
    out.push(
        Row::new(
            Kind::UiBool("ui.auto_scroll"),
            "Auto-follow tail",
            on_off(auto_scroll),
        )
        .note("←→ or Enter toggles")
        .help("Automatically follow new output when at the bottom of the transcript or live panels (ui.auto_scroll)."),
    );
    out.push(
        Row::new(
            Kind::UiBool("ui.mouse"),
            "Pointer reporting",
            on_off(mouse),
        )
        .note("←→ or Enter toggles")
        .help("Enable in-app clicks, wheel scrolling, and drag-to-copy (ui.mouse). Off leaves pointer selection to the terminal."),
    );
    out
}

fn tool_config_row(app: &App, key: &str, label: &str, note: &str) -> Option<Row> {
    let field = runeengine::settings::configuration::FIELDS
        .iter()
        .find(|f| f.key == key)?;
    let value = field
        .key
        .split('.')
        .fold(&app.settings["configuration"], |v, k| &v[k]);
    let shown =
        if value.is_null() || value.as_str() == Some("auto") || value.as_str() == Some("null") {
            field.default.trim_matches('"').to_string()
        } else if let Some(b) = value.as_bool() {
            on_off(b)
        } else if let Some(s) = value.as_str() {
            if s.eq_ignore_ascii_case("unlimited") {
                "UNLIMITED".into()
            } else {
                s.to_string()
            }
        } else {
            value.to_string()
        };
    let shown = if shown.eq_ignore_ascii_case("unlimited") {
        "UNLIMITED".into()
    } else {
        shown
    };
    Some(
        Row::new(Kind::Edit(Field::Global(field.key.into())), label, shown)
            .note(note)
            .help(field.help),
    )
}

/// The choice that leaves a web tool unpinned, in the words of what then
/// serves it.
fn pin_default(service: Service) -> &'static str {
    match service {
        Service::Search => "Default — the first switched on",
        Service::Fetch => "Default — Rune's built-in reader",
    }
}

/// Who serves a web tool: the connection pinned in `web_*.provider`, or the
/// default — the first search connection added, the built-in page reader.
fn web_provider_row(app: &App, service: Service) -> Row {
    let key = match service {
        Service::Search => "web_search.provider",
        Service::Fetch => "web_fetch.provider",
    };
    let pinned = key
        .split('.')
        .fold(&app.settings["configuration"], |v, k| &v[k])
        .as_str()
        .map(String::from);
    let now = serving(app, service);
    let unavailable = now.starts_with("unavailable");
    let shown = match (pinned, service) {
        (Some(name), _) if unavailable => format!("{name} (unavailable)"),
        (Some(name), _) => name,
        (None, Service::Search) if unavailable => "First added · none yet".into(),
        (None, Service::Search) => format!("First added · {now}"),
        (None, Service::Fetch) => "Built-in reader".into(),
    };
    let help = runeengine::settings::configuration::FIELDS
        .iter()
        .find(|f| f.key == key)
        .map(|f| f.help)
        .unwrap_or("");
    // No note: a connection's name does not fit the narrow value column the
    // numeric rows beside it use, and it is the whole point of the row.
    Row::new(
        Kind::Navigate(Page::WebProviders { service }),
        "Provider",
        shown,
    )
    .help(help)
}

fn tools_rows(app: &App) -> Vec<Row> {
    let mut out = Vec::new();

    // Group 1: Terminal Use
    out.push(Row::new(
        Kind::Fact,
        "TERMINAL (terminal_use)",
        String::new(),
    ));
    if let Some(r) = tool_config_row(
        app,
        "terminal.command_timeout",
        "Command timeout",
        "Foreground wait → background",
    ) {
        out.push(r);
    }
    if let Some(r) = tool_config_row(
        app,
        "terminal.max_output_chars",
        "Max output characters",
        "Model output ceiling",
    ) {
        out.push(r);
    }

    for (key, label) in [
        ("terminal.truncate_head_bytes", "Truncate head bytes"),
        ("terminal.truncate_tail_bytes", "Truncate tail bytes"),
    ] {
        if let Some(r) = tool_config_row(app, key, label, "Oversized output preview") {
            out.push(r);
        }
    }
    if let Some(r) = tool_config_row(
        app,
        "terminal.max_background_log_size",
        "Background log size",
        "Disk limit per background task",
    ) {
        out.push(r);
    }

    // Group 2: Process control (directly under terminal_use)
    out.push(Row::new(
        Kind::Fact,
        "PROCESS CONTROL (process_control)",
        String::new(),
    ));
    if let Some(r) = tool_config_row(
        app,
        "process_control.max_output_chars",
        "Max output characters",
        "Notification output budget",
    ) {
        out.push(r);
    }

    for (key, label, note) in [
        (
            "process_control.truncate_head_bytes",
            "Truncate head bytes",
            "Oversized output preview",
        ),
        (
            "process_control.truncate_tail_bytes",
            "Truncate tail bytes",
            "Oversized output preview",
        ),
    ] {
        if let Some(r) = tool_config_row(app, key, label, note) {
            out.push(r);
        }
    }

    // Group 3: Inspect Files
    out.push(Row::new(
        Kind::Fact,
        "INSPECT FILES (inspect_file)",
        String::new(),
    ));
    if let Some(r) = tool_config_row(
        app,
        "inspect_file.max_file_size",
        "Max file size",
        "Disk read limit",
    ) {
        out.push(r);
    }
    if let Some(r) = tool_config_row(
        app,
        "inspect_file.max_output_chars",
        "Max output characters",
        "Text content ceiling",
    ) {
        out.push(r);
    }

    // Group 4: Find Files
    out.push(Row::new(
        Kind::Fact,
        "FIND FILES (find_files)",
        String::new(),
    ));
    if let Some(r) = tool_config_row(app, "find_files.matches", "Matches", "Search match ceiling") {
        out.push(r);
    }
    if let Some(r) = tool_config_row(
        app,
        "find_files.max_output_chars",
        "Max output characters",
        "Output text budget",
    ) {
        out.push(r);
    }

    // Group 5: Search Text
    out.push(Row::new(
        Kind::Fact,
        "SEARCH TEXT (search_text)",
        String::new(),
    ));
    if let Some(r) = tool_config_row(
        app,
        "search_text.matches",
        "Matches",
        "Search match ceiling",
    ) {
        out.push(r);
    }
    if let Some(r) = tool_config_row(
        app,
        "search_text.max_line_chars",
        "Max line characters",
        "Long line truncation",
    ) {
        out.push(r);
    }
    if let Some(r) = tool_config_row(
        app,
        "search_text.max_output_chars",
        "Max output characters",
        "Search text output budget",
    ) {
        out.push(r);
    }

    // The walk both searches share: how far it goes, and the fuse on a
    // pattern that costs more than a line is worth.
    out.push(Row::new(
        Kind::Fact,
        "FILE SCAN (find_files, search_text)",
        String::new(),
    ));
    for (key, label, note) in [
        (
            "scan.max_entries",
            "Files per search",
            "Work limit per search",
        ),
        ("scan.max_depth", "Folder depth", "Deepest folder searched"),
        (
            "scan.regex_steps",
            "Pattern step fuse",
            "Regex steps per line",
        ),
    ] {
        if let Some(r) = tool_config_row(app, key, label, note) {
            out.push(r);
        }
    }

    // Group 6: Web Search
    out.push(Row::new(
        Kind::Fact,
        "WEB SEARCH (web_search)",
        String::new(),
    ));
    out.push(web_provider_row(app, Service::Search));
    if let Some(r) = tool_config_row(
        app,
        "web_search.max_output_chars",
        "Max output characters",
        "Search output budget",
    ) {
        out.push(r);
    }
    if let Some(r) = tool_config_row(app, "web_search.timeout", "Search timeout", "API request") {
        out.push(r);
    }
    if let Some(r) = tool_config_row(
        app,
        "web_search.results",
        "Search results",
        "Returned links ceiling",
    ) {
        out.push(r);
    }

    // Web Fetch owns its page limits, separately from search results.
    out.push(Row::new(Kind::Fact, "WEB FETCH (web_fetch)", String::new()));
    out.push(web_provider_row(app, Service::Fetch));
    for (key, label, note) in [
        (
            "web_fetch.max_output_chars",
            "Max output characters",
            "Page content ceiling",
        ),
        ("web_fetch.timeout", "Fetch timeout", "Public page request"),
    ] {
        if let Some(r) = tool_config_row(app, key, label, note) {
            out.push(r);
        }
    }

    // Group 7: Discover Capabilities
    out.push(Row::new(
        Kind::Fact,
        "DISCOVER CAPABILITIES (discover_capabilities)",
        String::new(),
    ));
    if let Some(r) = tool_config_row(
        app,
        "discover_capabilities.max_output_chars",
        "Max output characters",
        "Discovery output budget",
    ) {
        out.push(r);
    }

    // Group 8: Read MCP Resource
    out.push(Row::new(
        Kind::Fact,
        "READ MCP RESOURCE (read_mcp_resource)",
        String::new(),
    ));
    if let Some(r) = tool_config_row(
        app,
        "read_mcp_resource.max_output_chars",
        "Max output characters",
        "Resource output budget",
    ) {
        out.push(r);
    }

    // Group 9: Track Tasks
    out.push(Row::new(
        Kind::Fact,
        "TRACK TASKS (track_tasks)",
        String::new(),
    ));
    if let Some(r) = tool_config_row(app, "tasks.max_tasks", "Max tasks", "Tasks ceiling") {
        out.push(r);
    }
    if let Some(r) = tool_config_row(
        app,
        "tasks.max_chars_per_task",
        "Max chars per task",
        "Task description limit",
    ) {
        out.push(r);
    }

    // Group 10: Execution & Orchestration
    out.push(Row::new(
        Kind::Fact,
        "EXECUTION & ORCHESTRATION",
        String::new(),
    ));
    if let Some(r) = tool_config_row(
        app,
        "tools.max_actions_per_response",
        "Max actions per turn",
        "Calls & batch items",
    ) {
        out.push(r);
    }

    // Group 11: User Questions
    out.push(Row::new(
        Kind::Fact,
        "USER QUESTIONS (ask_user_questions)",
        String::new(),
    ));
    if let Some(r) = tool_config_row(
        app,
        "questions.timeout",
        "Questions wait timeout",
        "UNLIMITED = no timeout",
    ) {
        out.push(r);
    }

    // Group 12: Permissions
    out.push(Row::new(Kind::Fact, "PERMISSIONS", String::new()));
    if let Some(r) = tool_config_row(
        app,
        "permissions.timeout",
        "Permission wait timeout",
        "UNLIMITED = no timeout",
    ) {
        out.push(r);
    }

    // Group 13: Project Instructions
    out.push(Row::new(
        Kind::Fact,
        "PROJECT INSTRUCTIONS (AGENTS.md)",
        String::new(),
    ));
    if let Some(r) = tool_config_row(
        app,
        "instructions.max_chars",
        "Instruction budget",
        "Character cap per turn",
    ) {
        out.push(r);
    }

    out
}

fn on_off(value: bool) -> String {
    if value { "On" } else { "Off" }.into()
}
/// The credential store's trouble, when it has one — what every key screen
/// says, and why no key can be added or removed now (owner, 2026-10-16: what
/// is shown is what is on disk).
fn credentials_unavailable(app: &App) -> Option<&str> {
    (app.providers["credentials"]["state"] == "unavailable").then(|| {
        app.providers["credentials"]["note"]
            .as_str()
            .unwrap_or("Rune's credential store cannot be opened")
    })
}

/// A few words for why the store cannot be opened, for a value column.
fn store_trouble(app: &App) -> &'static str {
    match app.providers["credentials"]["cause"].as_str() {
        Some("key_missing") => "master.key missing",
        Some("key_damaged") => "master.key damaged",
        Some("mismatch") => "store does not match master.key",
        Some("truncated") => "store cut off",
        Some("content") => "store does not read",
        _ => "store cannot be read",
    }
}

/// The API CREDENTIALS row of a connection: its ring when the key is there,
/// and plainly missing or unavailable — with why — when it is not.
fn credential_row(app: &App, entry: &Value) -> Row {
    let value = match entry["key_state"].as_str() {
        Some("missing") if app.providers["credentials"]["state"] == "absent" => {
            "Key missing · secrets.vault not found".to_string()
        }
        Some("missing") => "Key missing · not in the credential store".to_string(),
        Some("unavailable") => format!("Unavailable · {}", store_trouble(app)),
        _ => ring(
            entry["keys"].as_u64().unwrap_or(0),
            entry["ready"].as_u64().unwrap_or(0),
        ),
    };
    let row = Row::new(Kind::Fact, "API CREDENTIALS", value);
    match entry["key_note"].as_str() {
        Some(note) if entry["key_state"] != "present" => row.help(note),
        _ => row,
    }
}

fn ring(keys: u64, ready: u64) -> String {
    match (keys, keys.saturating_sub(ready)) {
        (0, _) => "No key configured".into(),
        (n, 0) => format!(
            "{n} key{} configured · not checked",
            if n == 1 { "" } else { "s" }
        ),
        (n, resting) => format!("{n} keys · {resting} resting"),
    }
}

// Targets are generated with the frame, then clipped with the same viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Provider(usize),
    ModelLine {
        row: Option<usize>,
        provider: Option<usize>,
        split: usize,
    },
    Tabs {
        first: usize,
        last: usize,
    },
    Row(usize),
    Cards {
        left: usize,
        right: Option<usize>,
        split: usize,
    },
    Search,
    Text {
        row: usize,
        editor: Option<u64>,
    },
    Back,
    Apply,
    Cancel,
    Reset,
    Choice(usize),
}

fn tab_label(index: usize) -> String {
    format!(" {} ", SECTIONS[index].0)
}

/// Plain external text cannot inject terminal controls into trusted ANSI markup.
fn safe(text: &str) -> String {
    ansi::plain(text)
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

fn field_guidance(app: &App, field: &Field) -> Option<String> {
    match field {
        Field::Global(key) => {
            let field_kind = runeengine::settings::configuration::FIELDS
                .iter()
                .find(|f| f.key == key)
                .map(|f| f.kind);

            if let Some(kind) = field_kind {
                match kind {
                    runeengine::settings::configuration::Kind::Bool => {
                        Some("Space / ← → to toggle · Enter to apply.".into())
                    }
                    runeengine::settings::configuration::Kind::Duration => {
                        Some("Units: m, s, ms (or menit, detik) · Supports mixed e.g. '3m 24s 99ms' · Empty or 'auto' inherits default.".into())
                    }
                    runeengine::settings::configuration::Kind::Size => {
                        Some("Units: KiB, MiB, B · Supports mixed e.g. '1MiB 512KiB' · Plain number defaults to KiB.".into())
                    }
                    runeengine::settings::configuration::Kind::Count(min, max) => {
                        Some(format!("Range: {min} – {max} (raw integer count)."))
                    }
                    _ => {
                        if key.ends_with(".model") {
                            Some("Format: {provider}:{modelID} (e.g. mimo:mimo-v2.5-pro) · Empty or 'auto' inherits active model.".into())
                        } else if key.ends_with(".excluded_tools") || key.ends_with(".context_tools") {
                            Some(if key.ends_with(".context_tools") { "Press Space to toggle tools · Checked tools may supply the last three historical inputs, independently of review exclusions." } else { "Press Space to toggle tools · Checked [✓] tools are excluded from model classifier review." }.into())
                        } else {
                            None
                        }
                    }
                }
            } else if key.ends_with(".model") {
                Some("Format: {provider}:{modelID} (e.g. mimo:mimo-v2.5-pro) · Empty or 'auto' inherits active model.".into())
            } else if key.ends_with(".timeout") {
                Some("Units: m, s, ms (or menit, detik) · Supports mixed e.g. '3m 24s 99ms' · Empty or 'auto' inherits default.".into())
            } else if key.ends_with("_size") {
                Some("Units: KiB, MiB, B · Supports mixed e.g. '1MiB 512KiB' · Plain number defaults to KiB.".into())
            } else if key.ends_with(".excluded_tools") || key.ends_with(".context_tools") {
                Some(if key.ends_with(".context_tools") { "Press Space to toggle tools · Checked tools may supply the last three historical inputs, independently of review exclusions." } else { "Press Space to toggle tools · Checked [✓] tools are excluded from model classifier review." }.into())
            } else if key.ends_with("_chars") {
                Some("Character count limit.".into())
            } else {
                None
            }
        }
        Field::Knob(key) if key == "max_output" => {
            let ceiling = app.settings["models"]
                .as_array()
                .and_then(|arr| arr.iter().find(|m| m["id"].as_str() == Some(app.model())).and_then(|m| m["max_output"].as_u64()))
                .or_else(|| app.settings["max_output_ceiling"].as_u64());
            if let Some(c) = ceiling {
                Some(format!("Active model: {} · API max output: {c} tokens · Enter 'auto' or 1–{c}.", app.model()))
            } else {
                Some(format!("Active model: {} · Enter token limit or 'auto' for provider default.", app.model()))
            }
        }
        Field::Key(_) => Some("Give this key a label to distinguish its quota, project, or role (e.g. Work, Testing, Personal).".into()),
        Field::KeyValue { .. } => Some("The raw API secret key is stored encrypted in ~/.rune/secrets.vault (mode 0600); the master key lives in ~/.rune/master.key.".into()),
        Field::Timeout(_) => Some("Timeout in seconds (e.g. 30, 60, 120) or mixed (e.g. 3m 20s) · 'auto' inherits default.".into()),
        Field::BaseUrl(_) | Field::ServiceUrl(..) | Field::SetupUrl => Some("https:// for any host; plain http:// only for this machine (or a keyless server of your own). Saved only after a request there succeeds.".into()),
        Field::ServiceRouteText(..) => Some("Type the provider route. The field starts empty; a real request must succeed before it is kept.".into()),
        _ => None,
    }
}

fn field_placeholder(app: &App, field: &Field) -> Option<String> {
    match field {
        Field::Global(key) => {
            if key.ends_with(".model") {
                Some("e.g. mimo:mimo-v2.5-pro or 'auto'".into())
            } else if key.ends_with(".timeout") || key.ends_with("_timeout") {
                Some("e.g. 3m 24s 99ms, 180s, or 'auto'".into())
            } else if key.ends_with("_size") {
                Some("e.g. 128KiB, 1MiB (digits default to KiB)".into())
            } else if key.ends_with(".excluded_tools") || key.ends_with(".context_tools") {
                Some("Space to toggle items".into())
            } else if key == "tools.max_actions_per_response" {
                Some("e.g. 8 (1 – 100 actions)".into())
            } else if key.ends_with(".max_output_tokens") {
                let role = key.split('.').next().unwrap_or("");
                let (_, _, max_out, _) = aux_model_spec(app, role);
                if let Some(c) = max_out {
                    Some(format!("'auto' or 1–{c} tokens"))
                } else {
                    Some("'auto' or tokens".into())
                }
            } else if key == "compact.keep_recent_turns" {
                Some("e.g. 4 turns".into())
            } else if key == "compact.fallback_context_tokens" {
                let (_, _, _, ctx) = aux_model_spec(app, "compact");
                if let Some(w) = ctx {
                    Some(format!("'auto' ({} tokens) or manual", thousands(w)))
                } else {
                    Some("'auto' or tokens".into())
                }
            } else if key.ends_with("_chars") {
                Some("e.g. 60, 4000 characters".into())
            } else {
                None
            }
        }
        Field::Knob(key) if key == "max_output" => Some("auto (provider default) or tokens".into()),
        Field::Key(_) => Some("e.g. Work Account, Testing Key, Personal".into()),
        Field::KeyValue { .. } => Some("e.g. sk-..., AIzaSy..., or provider key string".into()),
        Field::BaseUrl(_) | Field::ServiceUrl(..) => Some("empty: the default address".into()),
        Field::SetupUrl => Some("e.g. http://localhost:8888".into()),
        Field::ServiceRouteText(..) => None,
        Field::ModelCustomReasoningNew { .. } => Some("e.g. extreme or 16384".into()),
        _ => None,
    }
}

fn format_duration_summary(total_ms: u64) -> (String, String) {
    let ms = total_ms % 1000;
    let total_secs = total_ms / 1000;
    let secs = total_secs % 60;
    let total_mins = total_secs / 60;
    let mins = total_mins % 60;
    let hours = total_mins / 60;

    let mut parts = Vec::new();
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if mins > 0 {
        parts.push(format!("{mins}m"));
    }
    if secs > 0 {
        parts.push(format!("{secs}s"));
    }
    if ms > 0 {
        parts.push(format!("{ms}ms"));
    }
    if parts.is_empty() {
        parts.push("0s".to_string());
    }
    let main_str = parts.join(" ");

    let sec_str = if ms > 0 && total_secs > 0 {
        let frac = format!("{ms:03}").trim_end_matches('0').to_string();
        format!("{total_secs}.{frac}s")
    } else if total_secs > 0 {
        format!("{total_secs}s")
    } else {
        format!("{ms}ms")
    };

    (main_str, sec_str)
}

fn duration_breakdown_line(text: &str, is_inherited: bool, default_val: Option<&str>) -> String {
    let trimmed = text.trim();
    let total_line = if trimmed.eq_ignore_ascii_case("unlimited") {
        format!("{TEXT}{BOLD}UNLIMITED{RESET} {MUTED}(No timeout){RESET}")
    } else if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("null")
        || trimmed.eq_ignore_ascii_case("auto")
        || trimmed.eq_ignore_ascii_case("inherit")
    {
        if is_inherited {
            format!("{MUTED}Inherited · Provider request timeout{RESET}")
        } else if default_val.is_some_and(|value| value.eq_ignore_ascii_case("unlimited")) {
            format!("{TEXT}{BOLD}UNLIMITED{RESET} {MUTED}(Default · No timeout){RESET}")
        } else if let Some(def) =
            default_val.and_then(runeengine::settings::configuration::parse_duration_sum)
        {
            let (main_str, sec_str) = format_duration_summary(def);
            format!("{TEXT}{BOLD}{main_str}{RESET} {MUTED}(Default · {sec_str}){RESET}")
        } else {
            format!("{MUTED}0s{RESET}")
        }
    } else if let Some(total_ms) = runeengine::settings::configuration::parse_duration_sum(trimmed)
    {
        let (main_str, sec_str) = format_duration_summary(total_ms);
        format!("{TEXT}{BOLD}{main_str}{RESET} {MUTED}({sec_str}){RESET}")
    } else {
        format!("{MUTED}Waiting for valid duration (e.g. 3m 24s 99ms, 180s){RESET}")
    };

    format!("  {ACCENT}{BOLD}Segmented breakdown:{RESET} {total_line}")
}

fn format_size_summary(total_bytes: u64) -> (String, String) {
    let b = total_bytes % 1024;
    let total_kib = total_bytes / 1024;
    let kib = total_kib % 1024;
    let total_mib = total_kib / 1024;
    let mib = total_mib % 1024;
    let gib = total_mib / 1024;

    let mut parts = Vec::new();
    if gib > 0 {
        parts.push(format!("{gib}GiB"));
    }
    if mib > 0 {
        parts.push(format!("{mib}MiB"));
    }
    if kib > 0 {
        parts.push(format!("{kib}KiB"));
    }
    if b > 0 {
        parts.push(format!("{b}B"));
    }
    if parts.is_empty() {
        parts.push("0B".to_string());
    }
    let main_str = parts.join(" ");
    let bytes_str = format!("{total_bytes} bytes");
    (main_str, bytes_str)
}

fn size_breakdown_line(text: &str, default_val: Option<&str>, max_bytes: Option<u64>) -> String {
    let trimmed = text.trim();
    let total_line = if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("null")
        || trimmed.eq_ignore_ascii_case("auto")
        || trimmed.eq_ignore_ascii_case("inherit")
    {
        if let Some(def) = default_val.and_then(runeengine::settings::configuration::parse_size_sum)
        {
            let (main_str, bytes_str) = format_size_summary(def);
            format!("{TEXT}{BOLD}{main_str}{RESET} {MUTED}(Default · {bytes_str}){RESET}")
        } else {
            format!("{MUTED}0B{RESET}")
        }
    } else if let Some(total_bytes) = runeengine::settings::configuration::parse_size_sum(trimmed) {
        if let Some(max) = max_bytes {
            if total_bytes > max {
                let max_mib = max / (1024 * 1024);
                format!("{REMOVED}{BOLD}Exceeds maximum size limit of {max_mib}MiB{RESET}")
            } else {
                let (main_str, bytes_str) = format_size_summary(total_bytes);
                format!("{TEXT}{BOLD}{main_str}{RESET} {MUTED}({bytes_str}){RESET}")
            }
        } else {
            let (main_str, bytes_str) = format_size_summary(total_bytes);
            format!("{TEXT}{BOLD}{main_str}{RESET} {MUTED}({bytes_str}){RESET}")
        }
    } else {
        format!("{MUTED}Waiting for valid size (e.g. 128KiB, 16MiB){RESET}")
    };

    format!("  {ACCENT}{BOLD}Segmented breakdown:{RESET} {total_line}")
}

fn toggle_tool(text: &mut String, tool: &str) {
    let mut current: Vec<String> = text
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if let Some(pos) = current.iter().position(|s| s == tool) {
        current.remove(pos);
    } else {
        current.push(tool.to_string());
    }
    *text = current.join(", ");
}

/// Responsive geometry is shared by the renderer and keyboard navigation.
fn overview_columns(width: usize, height: usize) -> usize {
    if width >= 72 && height >= 32 {
        2
    } else {
        1
    }
}

/// A single boxed text field for both search and editing. Cursor coordinates
/// refer to the returned lines; masking is done before measuring or slicing.
fn input_box(
    label: &str,
    text: &str,
    cursor: usize,
    secret: bool,
    selected: Option<std::ops::Range<usize>>,
    placeholder: &str,
    width: usize,
) -> (Vec<String>, (usize, usize), super::editor::Row) {
    let projection = if secret {
        super::editor::Projection::masked(text)
    } else {
        super::editor::Projection::single_line(text)
    };
    let available = width.saturating_sub(7).max(1);
    // Two columns outside the box and four inside it: text begins at column 7.
    let (geometry, col) = projection.window(cursor, available, 7);
    let value = if text.is_empty() {
        format!("{MUTED}{}{RESET}", ansi::truncate(placeholder, available))
    } else {
        format!("{TEXT}{}{RESET}", geometry.styled(selected))
    };
    let line = format!("{ACCENT}› {value}{RESET}");
    (
        vec![
            super::draw::box_top(&ansi::truncate(label, width.saturating_sub(6)), width),
            super::draw::boxed(&line, width.saturating_sub(4)),
            super::draw::box_bottom(width),
        ],
        (1, col - 3),
        geometry,
    )
}

/// The screen owns its viewport. Conversation scroll is never used by Settings.
pub fn render(app: &App, width: usize, height: usize) -> (Sink, Option<(usize, usize)>) {
    let (sink, cursor, _) = layout(app, width, height);
    (sink, cursor)
}

pub fn render_interactive(
    app: &mut App,
    width: usize,
    height: usize,
) -> (Sink, Option<(usize, usize)>) {
    let (mut sink, cursor, geometry) = layout(app, width, height);
    for (index, hit) in sink.owner.iter().enumerate() {
        if let Hit::Settings(Target::Text { row, .. }) = hit {
            let first = geometry[*row].first_col.saturating_sub(1);
            sink.copy[index] = vec![super::selection::Span {
                columns: first..first + ansi::width(&geometry[*row].text).max(1),
                region: super::selection::Region::Input,
                source: None,
            }];
        }
    }
    app.preferences.text_rows = geometry;
    (sink, cursor)
}

fn layout(
    app: &App,
    width: usize,
    height: usize,
) -> (Sink, Option<(usize, usize)>, Vec<super::editor::Row>) {
    let mut text_rows = Vec::new();
    let width = width.max(20);
    let height = height.max(8);
    let inner = width.saturating_sub(4);
    let state = &app.preferences;
    let page = &state.location.page;
    let mut head = Sink::default();
    let mut cursor = None;
    if width >= 48 && ((page == &Page::Overview && height >= 32) || height >= 40) {
        for (i, pixels) in super::banner::logo(app.theme).into_iter().enumerate() {
            let text = match i {
                2 => format!("{ACCENT}{BOLD}Rune CLI{RESET}  {MUTED}/ SETTINGS{RESET}"),
                3 => format!("{TEXT}Workspace preferences{RESET}"),
                4 => format!("{MUTED}Your session. Your connections. Your terminal.{RESET}"),
                _ => String::new(),
            };
            head.push(format!("  {pixels}    {text}"));
        }
    } else {
        head.push(format!(
            "  {ACCENT}{BOLD}Rune CLI{RESET} {MUTED}/ SETTINGS{RESET}"
        ));
    }
    if width < 54 || height < 16 {
        let at = page.tab();
        head.push_at(
            format!("  {ACCENT}{} {MUTED}· Tab{RESET}", SECTIONS[at].0),
            Hit::Settings(Target::Tabs {
                first: at,
                last: at + 1,
            }),
        );
    } else {
        let mut nav = String::from("  ");
        let mut first = 0;
        for (i, _) in SECTIONS.iter().enumerate() {
            let label = tab_label(i);
            if ansi::width(&nav) + ansi::width(&label) + 1 > width && i > first {
                head.push_at(nav, Hit::Settings(Target::Tabs { first, last: i }));
                nav = "  ".into();
                first = i;
            }
            let ink = if page.tab() == i { ACCENT } else { MUTED };
            let weight = if page.tab() == i { BOLD } else { "" };
            nav.push_str(&format!("{ink}{weight}{label}{RESET} "));
        }
        head.push_at(
            nav,
            Hit::Settings(Target::Tabs {
                first,
                last: SECTIONS.len(),
            }),
        );
    }
    head.chrome(format!("  {RULE}{}{RESET}", "─".repeat(inner)), Hit::None);
    let mut crumbs: Vec<String> = state.parents.iter().map(|l| safe(l.page.title())).collect();
    crumbs.push(safe(page.title()));
    if let Some(e) = &state.editor {
        crumbs.push(e.title.clone());
    }
    if height >= 16 {
        head.push(format!("  {MUTED}{}{RESET}", crumbs.join(" / ")));
    }
    if state.editor.is_none() {
        match page {
            Page::Models => {
                if height >= 20 {
                    head.push(format!(
                        "  {MUTED}Active session  ·  {ACCENT}{}{RESET}  {MUTED}/{RESET}  {TEXT}{BOLD}{}{RESET}",
                        safe(app.provider()),
                        safe(app.model())
                    ));
                }
                let search_target = if model_provider(app) == "all" {
                    "all models".to_string()
                } else {
                    safe(model_provider(app))
                };
                let (lines, (r, c), geometry) = input_box(
                    &format!("Search {search_target}"),
                    &state.location.query,
                    state.location.cursor,
                    false,
                    state.location.editing.selected(&state.location.query, state.location.cursor),
                    "Type to filter models…",
                    inner,
                );
                if state.location.focus == ModelFocus::Search && !state.tabs {
                    cursor = Some((head.lines.len() + r + 1, c + 3));
                }
                if height >= 16 {
                    let row = text_rows.len();
                    text_rows.push(geometry);
                    for (index, l) in lines.into_iter().enumerate() {
                        let target = if index == r {
                            Target::Text { row, editor: None }
                        } else {
                            Target::Search
                        };
                        if index == r { head.push_at(format!("  {l}"), Hit::Settings(target)); }
                        else { head.chrome(format!("  {l}"), Hit::Settings(target)); }
                    }
                } else {
                    let projection = super::editor::Projection::plain(&state.location.query);
                    let (geometry, col) =
                        projection.window(state.location.cursor, width.saturating_sub(11), 11);
                    if state.location.focus == ModelFocus::Search && !state.tabs {
                        cursor = Some((head.lines.len() + 1, col));
                    }
                    let row = text_rows.len();
                    head.push_at(
                        format!("  {TEXT}Search: {}{RESET}", geometry.styled(state.location.editing.selected(&state.location.query, state.location.cursor))),
                        Hit::Settings(Target::Text { row, editor: None }),
                    );
                    text_rows.push(geometry);
                }
            }
            Page::SubAgentModels => {
                let (lines, (r, c), geometry) = input_box(
                    "Search sub-agent models",
                    &state.location.query,
                    state.location.cursor,
                    false,
                    state.location.editing.selected(&state.location.query, state.location.cursor),
                    "Type to filter provider:model_id across all connections…",
                    inner,
                );
                if state.location.focus == ModelFocus::Search && !state.tabs {
                    cursor = Some((head.lines.len() + r + 1, c + 3));
                }
                if height >= 16 {
                    let row = text_rows.len();
                    text_rows.push(geometry);
                    for (index, l) in lines.into_iter().enumerate() {
                        let target = if index == r {
                            Target::Text { row, editor: None }
                        } else {
                            Target::Search
                        };
                        if index == r {
                            head.push_at(format!("  {l}"), Hit::Settings(target));
                        } else {
                            head.chrome(format!("  {l}"), Hit::Settings(target));
                        }
                    }
                } else {
                    let projection = super::editor::Projection::plain(&state.location.query);
                    let (geometry, col) =
                        projection.window(state.location.cursor, width.saturating_sub(11), 11);
                    if state.location.focus == ModelFocus::Search && !state.tabs {
                        cursor = Some((head.lines.len() + 1, col));
                    }
                    let row = text_rows.len();
                    head.push_at(
                        format!("  {TEXT}Search: {}{RESET}", geometry.styled(state.location.editing.selected(&state.location.query, state.location.cursor))),
                        Hit::Settings(Target::Text { row, editor: None }),
                    );
                    text_rows.push(geometry);
                }
            }
            // The knobs are this session's; the AUXILIARY rows below them are
            // `rune.toml`'s and hold for every session — the header says which.
            Page::Generation if height >= 20 => head.push(format!(
                "  {MUTED}Knobs: this session  ·  {TEXT}{}{RESET}{MUTED}  ·  Auxiliary rows: every session{RESET}",
                safe(app.model())
            )),
            _ => {}
        }
    }
    let rs = rows(app);
    let selected = state.location.row.min(rs.len().saturating_sub(1));
    let mut foot = Sink::default();
    foot.chrome(format!("  {RULE}{}{RESET}", "─".repeat(inner)), Hit::None);
    let confirmation = app.confirmation_status(Instant::now());
    let active_notice = state.notice.as_ref().filter(|n| {
        n.page == *page
            && (n.tone == Tone::Busy
                || n.created.elapsed()
                    < super::runtime_configuration().duration("ui.status_lifetime"))
    });
    if let Some(msg) = confirmation {
        foot.push(format!("  {WARN}{}{RESET}", safe(msg)));
    } else if let Some(n) = active_notice {
        let ink = match n.tone {
            Tone::Good => TEXT,
            Tone::Error => REMOVED,
            Tone::Busy => ACCENT,
            Tone::Warning => WARN,
        };
        let message = match n.tone {
            Tone::Error => format!("Error: {}", safe(&n.text)),
            Tone::Busy => format!("{} {}", super::pulse::spinner(app.frame), safe(&n.text)),
            Tone::Warning => safe(&n.text),
            Tone::Good => safe(&n.text),
        };
        let wrapped = ansi::wrap(&message, inner);
        let limit = if height >= 26 { 2 } else { 1 };
        let pages = wrapped.len().div_ceil(limit).max(1);
        let start = (n.page_offset / limit % pages) * limit;
        for (i, line) in wrapped.iter().skip(start).take(limit).enumerate() {
            let line = if i + 1 == limit && pages > 1 {
                let hint = format!(" … Alt+N {}/{}", start / limit + 1, pages);
                format!(
                    "{}{hint}",
                    ansi::truncate(line, inner.saturating_sub(ansi::width(&hint)))
                )
            } else {
                line.clone()
            };
            foot.push(format!("  {ink}{line}{RESET}"));
        }
    } else if state.pending.is_some() {
        foot.push(format!(
            "  {ACCENT}Working… You can return while this finishes.{RESET}"
        ));
    }
    let hint_text = if width < 54 {
        if state.editor.is_some() {
            "↵ apply · Esc back".to_string()
        } else {
            "↑↓ · ↵ · Tab · Esc".to_string()
        }
    } else {
        hint(app)
    };

    let parent = if state.editor.is_some() {
        page.title().to_string()
    } else {
        page.parent()
            .map(|p| p.title().to_string())
            .unwrap_or("conversation".into())
    };
    let esc_text = format!("{ACCENT}Esc{RESET} {MUTED}← {}{RESET}", safe(&parent));

    let help_raw = if confirmation.is_none()
        && active_notice.is_none()
        && state.pending.is_none()
        && state.editor.is_none()
        && page != &Page::Overview
    {
        rs.get(selected)
            .filter(|r| !state.tabs && !r.help.is_empty())
            .map(|r| r.help.as_str())
            .unwrap_or("")
    } else {
        ""
    };

    let status_rows = if height >= 26 { 2 } else { 1 };
    if confirmation.is_none() && active_notice.is_none() && state.pending.is_none() {
        let wrapped = ansi::wrap(help_raw, inner);
        for (i, line) in wrapped.iter().take(status_rows).enumerate() {
            let more = i + 1 == status_rows && wrapped.len() > status_rows;
            let line = if more {
                format!("{} …", ansi::truncate(line, inner.saturating_sub(2)))
            } else {
                line.clone()
            };
            foot.push(format!("  {MUTED}{line}{RESET}"));
        }
    }
    // Fixed status reservation: notices never move the config body's bottom.
    while foot.lines.len() < status_rows + 1 {
        foot.push(String::new());
    }
    foot.push(format!("  {MUTED}{hint_text}{RESET}"));
    if height >= 18 {
        foot.push_at(format!("  {esc_text}"), Hit::Settings(Target::Back));
    }
    let capacity = height
        .saturating_sub(head.lines.len() + foot.lines.len())
        .max(1);
    let mut body = Sink::default();
    let mut body_cursor = None;
    let mut selection_line = 0;
    if let Some(cap) = &state.shortcut_capture {
        let center_line = |raw: &str| -> String {
            let w = ansi::width(raw);
            let pad = width.saturating_sub(w) / 2;
            format!("{}{raw}", " ".repeat(pad))
        };
        let shown = cap
            .detected
            .as_deref()
            .unwrap_or("Waiting for key combination…");
        let badge_ink = if cap.error.is_some() {
            REMOVED
        } else if cap.detected.is_some() {
            OK
        } else {
            ACCENT
        };
        let badge_line = center_line(&format!(
            "{ACCENT}[ {badge_ink}{BOLD}{}{ACCENT} ]{RESET}",
            safe(shown)
        ));
        let mut msg_lines: Vec<String> = Vec::new();
        if let Some(err) = &cap.error {
            for l in ansi::wrap(err, inner) {
                msg_lines.push(center_line(&format!("{REMOVED}{l}{RESET}")));
            }
        } else if let Some(valid) = &cap.detected {
            msg_lines.push(center_line(&format!(
                "{OK}Valid combination ({}). Press Enter to save to rune.toml.{RESET}",
                safe(valid)
            )));
        } else {
            msg_lines.push(center_line(&format!(
                "{MUTED}Press a 2-3 key combination (e.g. Ctrl+K, Alt+D, Shift+Tab).{RESET}"
            )));
        }
        let actions_line = center_line(&format!(
            "{MUTED}[Enter] Apply   ·   [Backspace] Reset default   ·   [Esc] Cancel{RESET}"
        ));
        let block_height = 1 + 1 + msg_lines.len() + 1 + 1;
        let top_pad = capacity.saturating_sub(block_height) / 2;
        for _ in 0..top_pad {
            body.push(String::new());
        }
        body.push(badge_line);
        body.push(String::new());
        for line in msg_lines {
            body.push(line);
        }
        body.push(String::new());
        body.push(actions_line);
    } else if let Some(e) = &state.editor {
        if e.is_aux() {
            body.push(format!(
                "  {REMOVED}{BOLD}SENSITIVE PARAMETER{RESET}  {REMOVED}— Requires double confirmation to apply.{RESET}"
            ));
            if capacity >= 11 {
                body.push(format!(
                    "  {REMOVED}Incorrect values may degrade performance, disrupt context budgeting, or weaken policy enforcement.{RESET}"
                ));
            }
            body.push(String::new());
        }
        if capacity >= 9 {
            for line in ansi::wrap(&e.help, inner).into_iter().take(2) {
                body.push(format!("  {MUTED}{line}{RESET}"));
            }
            if let Some(guide) = field_guidance(app, &e.field) {
                body.push(format!("  {ACCENT}{guide}{RESET}"));
            }
            body.push(String::new());
        }
        if !e.confirmation() {
            if !e.choices.is_empty() {
                body.push(format!("  {TEXT}{BOLD}{}{RESET}", safe(&e.title)));
                body.push(String::new());
                for (ci, choice) in e.choices.iter().enumerate() {
                    let is_add_new = choice == "+ Add new...";
                    if is_add_new {
                        let is_focused_choice = e.button == CHOICES_FOCUS && e.cursor == ci;
                        let (cursor_mark, text_style) = if is_focused_choice {
                            (format!("{ACCENT}❯{RESET} "), format!("{ACCENT}{BOLD}"))
                        } else {
                            ("  ".to_string(), format!("{ACCENT}"))
                        };
                        body.push_at(
                            format!("  {cursor_mark}[+] {text_style}Add new…{RESET}"),
                            Hit::Settings(Target::Choice(ci)),
                        );
                        continue;
                    }
                    let is_checked = if e.is_multi_choice() {
                        e.text.split(',').any(|s| s.trim() == choice)
                    } else {
                        choice == &e.text || (e.text.is_empty() && ci == 0)
                    };
                    let check = if is_checked {
                        format!("{ACCENT}[✓]{RESET}")
                    } else {
                        format!("{MUTED}[ ]{RESET}")
                    };
                    let label = match choice.as_str() {
                        "true" => "true  (Enabled)",
                        "false" => "false (Disabled)",
                        "on" => "on   (Enabled)",
                        "off" => "off  (Disabled)",
                        other => other,
                    };
                    let is_focused_choice = e.button == CHOICES_FOCUS && e.cursor == ci;
                    let (cursor_mark, text_style) = if is_focused_choice {
                        (format!("{ACCENT}❯{RESET} "), format!("{TEXT}{BOLD}"))
                    } else if is_checked {
                        (
                            "  ".to_string(),
                            format!("{TEXT}{}", if e.is_multi_choice() { "" } else { BOLD }),
                        )
                    } else {
                        ("  ".to_string(), format!("{MUTED}"))
                    };
                    body.push_at(
                        format!("  {cursor_mark}{check} {text_style}{label}{RESET}"),
                        Hit::Settings(Target::Choice(ci)),
                    );
                }
                body.push(String::new());
            } else {
                let placeholder_dyn = field_placeholder(app, &e.field);
                let placeholder = placeholder_dyn.as_deref().unwrap_or(if e.clearable {
                    "Provider default"
                } else {
                    "Enter a value…"
                });
                let (lines, (r, c), geometry) = input_box(
                    &safe(&e.title),
                    &e.text,
                    e.cursor,
                    e.secret(),
                    e.editing.selected(&e.text, e.cursor),
                    placeholder,
                    inner,
                );
                let target = Target::Text {
                    row: text_rows.len(),
                    editor: Some(e.id),
                };
                text_rows.push(geometry);
                if capacity >= 6 {
                    body_cursor = Some((body.lines.len() + r, c + 2));
                    for (index, l) in lines.into_iter().enumerate() {
                        if index == r {
                            body.push_at(format!("  {l}"), Hit::Settings(target));
                        } else {
                            body.chrome(format!("  {l}"), Hit::None);
                        }
                    }
                } else {
                    body_cursor = Some((body.lines.len(), c + 2));
                    body.push_at(format!("  {}", lines[1]), Hit::Settings(target));
                }
                if e.is_duration() {
                    let is_inherited = match &e.field {
                        Field::Timeout(_) => true,
                        Field::Global(key) => runeengine::settings::configuration::FIELDS
                            .iter()
                            .find(|f| f.key == key)
                            .map(|f| f.default.trim_matches('"') == "null")
                            .unwrap_or(false),
                        _ => false,
                    };
                    let default_val = match &e.field {
                        Field::Global(key) => runeengine::settings::configuration::FIELDS
                            .iter()
                            .find(|f| f.key == key)
                            .map(|f| f.default.trim_matches('"'))
                            .filter(|d| *d != "null"),
                        _ => None,
                    };
                    body.push(duration_breakdown_line(&e.text, is_inherited, default_val));
                } else if e.is_size() {
                    let default_val = match &e.field {
                        Field::Global(key) => runeengine::settings::configuration::FIELDS
                            .iter()
                            .find(|f| f.key == key)
                            .map(|f| f.default.trim_matches('"'))
                            .filter(|d| *d != "null"),
                        _ => None,
                    };
                    let max_bytes = match &e.field {
                        Field::Global(k) if k == "classifier.max_evidence_size" => {
                            Some(64 * 1024 * 1024)
                        }
                        Field::Global(k) if k == "classifier.max_policy_size" => {
                            Some(16 * 1024 * 1024)
                        }
                        _ => None,
                    };
                    body.push(size_breakdown_line(&e.text, default_val, max_bytes));
                }
            }
        } else {
            body.push(format!("  {TEXT}{BOLD}{}{RESET}", safe(&e.title)));
        }
        let mut labels = if e.confirmation() {
            let (yes, no) = match &e.field {
                Field::RemoveService(_) => ("Remove connection", "Keep it"),
                _ => ("Remove key", "Keep key"),
            };
            vec![
                (yes.to_string(), Target::Apply),
                (no.to_string(), Target::Cancel),
            ]
        } else {
            let apply_label = if e.is_aux() && e.is_confirming_apply() {
                format!(
                    "Apply [Press again to confirm ({}s)]",
                    e.remaining_confirm_secs()
                )
            } else {
                "Apply".to_string()
            };
            vec![
                (apply_label, Target::Apply),
                ("Cancel".to_string(), Target::Cancel),
            ]
        };
        if e.clearable {
            let default_label = if e.is_aux() && e.is_confirming_apply() && e.button == 2 {
                format!(
                    "Use default [Press again to confirm ({}s)]",
                    e.remaining_confirm_secs()
                )
            } else {
                "Use default".to_string()
            };
            labels.push((default_label, Target::Reset));
        }
        for (i, (label, target)) in labels.into_iter().enumerate() {
            let active = e.button == i;
            let ink = if active && e.is_aux() && e.is_confirming_apply() && (i == 0 || i == 2) {
                REMOVED
            } else if active {
                TEXT
            } else {
                MUTED
            };
            body.push_at(
                format!(
                    "  {ACCENT}{} {ink}{}{label}{RESET}",
                    if active { "❯" } else { " " },
                    if active { BOLD } else { "" }
                ),
                Hit::Settings(target),
            );
        }
    } else if page == &Page::Overview && overview_columns(width, height) == 2 && capacity >= 15 {
        for pair in (0..rs.len()).step_by(2) {
            let card_w = inner.saturating_sub(3) / 2;
            let left_card = card(&rs[pair], pair == selected && !state.tabs, card_w);
            let right_card = if pair + 1 < rs.len() {
                Some(card(
                    &rs[pair + 1],
                    pair + 1 == selected && !state.tabs,
                    card_w,
                ))
            } else {
                None
            };
            if let Some(right) = right_card {
                for (index, (left, r)) in left_card.iter().zip(&right).enumerate() {
                    let spans = if index > 0 && index + 1 < left_card.len() {
                        vec![
                            super::selection::Span {
                                columns: 4..card_w,
                                region: super::selection::Region::Card(pair),
                                source: None,
                            },
                            super::selection::Span {
                                columns: card_w + 7..2 * card_w + 3,
                                region: super::selection::Region::Card(pair + 1),
                                source: None,
                            },
                        ]
                    } else {
                        Vec::new()
                    };
                    body.push_ranges(
                        format!("  {left}   {r}"),
                        Hit::Settings(Target::Cards {
                            left: pair,
                            right: Some(pair + 1),
                            split: 2 + card_w + 3,
                        }),
                        spans,
                    );
                }
            } else {
                for (index, left) in left_card.iter().enumerate() {
                    let spans = if index > 0 && index + 1 < left_card.len() {
                        vec![super::selection::Span {
                            columns: 4..card_w,
                            region: super::selection::Region::Card(pair),
                            source: None,
                        }]
                    } else {
                        Vec::new()
                    };
                    body.push_ranges(
                        format!("  {left}"),
                        Hit::Settings(Target::Cards {
                            left: pair,
                            right: None,
                            split: 2 + card_w + 3,
                        }),
                        spans,
                    );
                }
            }
            if pair + 2 < rs.len() {
                body.push(String::new());
            }
        }
    } else if page == &Page::Models {
        body = model_body(app, &rs, width, capacity);
    } else if page == &Page::SubAgentModels {
        let (s, sel_line) = sub_agent_models_body(app, &rs, width);
        body = s;
        selection_line = sel_line;
    } else {
        for (i, row) in rs.iter().enumerate() {
            if i == selected {
                selection_line = body.lines.len();
            }
            let hit = Hit::Settings(Target::Row(i));
            for line in draw_row(row, i == selected && !state.tabs, inner, None) {
                body.push_at(format!("  {line}"), hit);
            }
        }
        if rs.is_empty() {
            body.push(format!(
                "  {MUTED}Nothing configured here yet. Open Connections to get started.{RESET}"
            ));
        }
    }
    let max_top = body.lines.len().saturating_sub(capacity);
    let top = if let Some(editor) = &state.editor {
        let target = if editor.button == CHOICES_FOCUS {
            Target::Choice(editor.cursor)
        } else {
            match editor.button {
                1 => Target::Cancel,
                2 => Target::Reset,
                _ => Target::Apply,
            }
        };
        body.owner
            .iter()
            .position(|hit| *hit == Hit::Settings(target))
            .unwrap_or(0)
            .saturating_sub(capacity.saturating_sub(1))
            .min(max_top)
    } else if page == &Page::Models {
        0
    } else {
        selection_line.saturating_sub(capacity / 2).min(max_top)
    };
    if top + capacity < body.lines.len() || top > 0 {
        if let Some(rule) = foot
            .lines
            .iter_mut()
            .find(|l| ansi::plain(l).trim().chars().all(|c| c == '─'))
        {
            *rule = format!(
                "  {}",
                panels::heading(
                    if top + capacity < body.lines.len() {
                        "↓ More below"
                    } else {
                        "↑ More above"
                    },
                    inner
                )
            );
        }
    }
    if let Some((r, c)) = body_cursor.filter(|(r, _)| *r >= top && *r < top + capacity) {
        cursor = Some((head.lines.len() + r - top + 1, c + 1));
    }
    for ((line, hit), spans) in body
        .lines
        .into_iter()
        .zip(body.owner)
        .zip(body.copy)
        .skip(top)
        .take(capacity)
    {
        head.push_ranges(line, hit, spans);
    }
    while head.lines.len() + foot.lines.len() < height {
        head.push(String::new());
    }
    head.append(&foot);
    head.lines.truncate(height);
    head.owner.truncate(height);
    head.copy.truncate(height);
    for line in &mut head.lines {
        *line = ansi::truncate(line, width);
    }
    (
        head,
        cursor.filter(|(r, c)| *r <= height && *c <= width),
        text_rows,
    )
}

/// The width of the first column of the Add connection vendor list: its
/// longest value, "Already connected".
const ADD_SERVICE_VALUE: usize = 17;

fn draw_row(row: &Row, selected: bool, width: usize, split_override: Option<usize>) -> Vec<String> {
    let label = safe(&row.label);
    // `value` is our own trusted markup on tabular rows (status dots carry
    // inks); `safe()` here would strip those colours and flatten the badge to
    // plain text. Untrusted text still cannot reach this path raw: labels and
    // notes are sanitised, and value content that comes from data is passed
    // through `safe()` at its call sites.
    let value = if matches!(
        row.kind,
        Kind::Navigate(Page::Provider(_)) | Kind::Navigate(Page::AddProvider)
    ) {
        row.value.clone()
    } else {
        safe(&row.value)
    };
    if !row.pickable()
        && row.note.is_empty()
        && (label == label.to_uppercase() || (row.help.is_empty() && value.is_empty()))
    {
        let header_ink = if selected { TEXT } else { ACCENT };
        let mut lines = vec![format!("{header_ink}{BOLD}{label}{RESET}")];
        if !value.is_empty() {
            lines.push(format!("{MUTED}{value}{RESET}"));
            lines.push(String::new());
        } else if label == label.to_uppercase() {
            lines.push(String::new());
        }
        return lines;
    }
    if matches!(row.kind, Kind::Fact) && label == "Provider" && row.note == "Serves" {
        return vec![
            format!(
                "  {MUTED}{}  {}  Serves{RESET}",
                ansi::pad(&label, 22),
                ansi::pad(&value, 28)
            ),
            String::new(),
        ];
    }
    if !row.pickable() && label != label.to_uppercase() && !value.is_empty() {
        let base_split = if width >= 100 {
            32
        } else if width >= 70 {
            28
        } else {
            24
        };
        let split_name = if selected {
            base_split.max(ansi::width(&label))
        } else {
            base_split
        };
        let name_col = if selected {
            ansi::pad(&label, split_name)
        } else {
            ansi::pad(&ansi::truncate(&label, split_name), split_name)
        };
        let label_ink = if selected { ACCENT } else { MUTED };
        let value_ink = if selected { ACCENT } else { TEXT };
        let weight = if selected { BOLD } else { "" };
        let line1 =
            format!("  {label_ink}{weight}{name_col}{RESET}  {value_ink}{weight}{value}{RESET}");
        return vec![line1, String::new()];
    }
    let ink = if selected { TEXT } else { MUTED };
    let weight = if selected { BOLD } else { "" };
    let mark = if selected { "❯" } else { " " };
    let is_key_row = matches!(row.kind, Kind::Edit(Field::RemoveKey(..)));
    let is_tabular = (value.starts_with('[') && value.ends_with(']'))
        || matches!(
            row.kind,
            Kind::Navigate(Page::Provider(_)) | Kind::Navigate(Page::AddProvider)
        );

    let mut lines = if is_tabular && width >= 48 {
        let base_split_name = if width >= 100 {
            32
        } else if width >= 70 {
            26
        } else {
            22
        };
        let split_name = if selected {
            base_split_name.max(ansi::width(&label))
        } else {
            base_split_name
        };
        let split_badge = if selected {
            28.max(ansi::width(&value))
        } else {
            28
        };
        let name_col = if selected {
            ansi::pad(&label, split_name)
        } else {
            ansi::pad(&ansi::truncate(&label, split_name), split_name)
        };
        let badge_col = if selected {
            ansi::pad(&value, split_badge)
        } else {
            ansi::pad(&ansi::truncate(&value, split_badge), split_badge)
        };
        let arrow = if matches!(row.kind, Kind::Navigate(_))
            && !value.ends_with('→')
            && !value.contains('→')
        {
            "→"
        } else {
            ""
        };
        let note_text = if !row.note.is_empty() {
            format!("{MUTED}{}{RESET}  ", safe(&row.note))
        } else {
            String::new()
        };
        let line1 = format!(
            "{ACCENT}{mark} {ink}{weight}{name_col}{RESET}  {badge_col}{RESET}  {note_text}{MUTED}{arrow}{RESET}"
        );
        vec![line1]
    } else if let Kind::Theme(mode) = row.kind {
        // A theme row is not a settings row: what it has to say is *what the
        // theme looks like*, so it carries two live chips — the accent and the
        // rule — drawn in the theme's own palette, plus an explicit active mark.
        // The chip is the whole point: a list of three names in the same grey
        // tells the reader nothing about which one they are choosing.
        let palette = theme::build_with(row.background, mode);
        let accent = ansi::encode(palette.of(ansi::Role::Accent), row.color_depth, false);
        let rule = ansi::encode(palette.of(ansi::Role::Rule), row.color_depth, false);
        let good = ansi::encode(palette.of(ansi::Role::Good), row.color_depth, false);
        let active = value == "Active";
        let status = if active {
            format!("{good}{BOLD}● active{RESET}")
        } else {
            format!("{MUTED}○ apply{RESET}")
        };
        let chip = format!("{accent}▐▌{rule}▐▌{RESET}");
        let name_w = 20.min(width.saturating_sub(22));
        let name_col = ansi::pad(&ansi::truncate(&label, name_w), name_w);
        vec![format!(
            "{ACCENT}{mark} {chip} {ink}{weight}{name_col}{RESET} {status}{RESET}"
        )]
    } else if is_key_row && width >= 48 {
        let split_name = 24;
        let name_col = ansi::pad(&ansi::truncate(&label, split_name), split_name);
        let line1 = format!("{ACCENT}{mark} {ink}{weight}{name_col}{RESET}  {TEXT}{value}{RESET}");
        vec![line1]
    } else if matches!(
        row.kind,
        Kind::Edit(
            Field::Knob(_)
                | Field::Timeout(_)
                | Field::ModelContext { .. }
                | Field::ModelMaxOutput { .. }
                | Field::ModelInputPrice { .. }
                | Field::ModelOutputPrice { .. }
                | Field::ModelCachedPrice { .. }
                | Field::ModelExtraRate { .. }
                | Field::ModelTierThreshold { .. }
                | Field::ModelTierInput { .. }
                | Field::ModelTierOutput { .. }
                | Field::ModelBusyInput { .. }
                | Field::ModelBusyOutput { .. }
                | Field::ModelReasoning { .. }
                | Field::ModelCustomReasoning { .. }
                | Field::ModelCustomReasoningNew { .. }
                | Field::ModelModalities { .. }
        ) | Kind::Sidebar
            | Kind::UiScrollLines
            | Kind::UiBool(_)
    ) && width >= 54
    {
        let base_split = if width >= 100 {
            32
        } else if width >= 70 {
            28
        } else {
            24
        };
        let split = if selected {
            base_split.max(ansi::width(&label))
        } else {
            base_split
        };
        let label_text = if selected {
            ansi::pad(&label, split)
        } else {
            ansi::pad(&ansi::truncate(&label, split), split)
        };
        vec![format!(
            "{ACCENT}{mark} {ink}{weight}{label_text}{RESET} {ACCENT}[ {TEXT}{value}{ACCENT} ]{RESET}",
        )]
    } else {
        let detail = if row.note.is_empty() {
            value
        } else if matches!(row.kind, Kind::Shortcut(_)) {
            format!("{}  {}", ansi::pad(&value, 16), safe(&row.note))
        } else if matches!(row.kind, Kind::AddService(_)) {
            // The vendor list is a table: what a vendor needs, then what it
            // is, each in its own column whatever the first one says.
            format!(
                "{}  {}",
                ansi::pad(&value, ADD_SERVICE_VALUE),
                safe(&row.note)
            )
        } else {
            let val_str = if matches!(row.kind, Kind::Edit(Field::Global(_))) {
                ansi::pad(&value, 8)
            } else {
                value
            };
            format!("{val_str} · {}", safe(&row.note))
        };
        let split_name = split_override.unwrap_or_else(|| {
            if matches!(
                row.kind,
                Kind::Model { .. } | Kind::RouteUse(..) | Kind::WebSelect(..)
            ) {
                width.saturating_sub(32).clamp(24, 72)
            } else if width >= 100 {
                32
            } else if width >= 70 {
                28
            } else {
                24
            }
        });
        let split = if selected {
            split_name.max(ansi::width(&label))
        } else {
            split_name
        };
        let name_col = if selected {
            ansi::pad(&label, split)
        } else {
            ansi::pad(&ansi::truncate(&label, split), split)
        };
        if detail.is_empty() {
            vec![format!("{ACCENT}{mark} {ink}{weight}{label}{RESET}")]
        } else if matches!(&row.kind, Kind::Edit(Field::Global(k)) if k.ends_with(".thinking")) {
            let avail = width.saturating_sub(ansi::width(&name_col) + 4).max(16);
            let wrapped = ansi::wrap(&detail, avail);
            let mut out = Vec::with_capacity(wrapped.len());
            for (idx, part) in wrapped.into_iter().enumerate() {
                if idx == 0 {
                    out.push(format!(
                        "{ACCENT}{mark} {ink}{weight}{name_col}{RESET}  {ink}{part}{RESET}"
                    ));
                } else {
                    let indent = " ".repeat(ansi::width(&name_col) + 4);
                    out.push(format!("{indent}{ink}{part}{RESET}"));
                }
            }
            out
        } else {
            vec![format!(
                "{ACCENT}{mark} {ink}{weight}{name_col}{RESET}  {ink}{}{RESET}",
                ansi::truncate(&detail, width.saturating_sub(split_name + 6))
            )]
        }
    };
    lines.push(String::new());
    lines
}

fn model_body(app: &App, rs: &[Row], width: usize, capacity: usize) -> Sink {
    let state = &app.preferences;
    let providers = provider_list(app);
    let name = model_provider(app);
    let at = if name == "all" {
        0
    } else {
        1 + providers
            .iter()
            .position(|p| p["name"].as_str() == Some(name))
            .unwrap_or(0)
    };
    let total_providers = 1 + providers.len();
    let wide = width >= 64;
    let rail = if wide { (width / 4).clamp(18, 28) } else { 0 };
    let right_w = width.saturating_sub(rail + if wide { 7 } else { 4 });
    let ideal_model_w = rs
        .iter()
        .filter(|r| matches!(r.kind, Kind::Model { .. }))
        .map(|r| r.label.chars().count())
        .max()
        .map(|len| (len + 3).clamp(26, right_w.saturating_sub(30).max(26)))
        .unwrap_or(28);
    let selected = state.location.row.min(rs.len().saturating_sub(1));
    let mut right = Sink::default();
    let mut selected_line = 0;
    for (i, row) in rs.iter().enumerate() {
        if i == selected {
            selected_line = right.lines.len();
        }
        for line in draw_row(
            row,
            i == selected && state.location.focus == ModelFocus::List && !state.tabs,
            right_w,
            Some(ideal_model_w),
        ) {
            right.push_at(
                line,
                if row.pickable() {
                    Hit::Settings(Target::Row(i))
                } else {
                    Hit::None
                },
            );
        }
    }
    let count = rs
        .iter()
        .filter(|r| matches!(r.kind, Kind::Model { .. }))
        .count();
    let visible = capacity.saturating_sub(1);
    let top = selected_line
        .saturating_sub(visible / 2)
        .min(right.lines.len().saturating_sub(visible));

    let (header_name, header_count) = if name == "all" {
        let active_p = (top..top + visible)
            .find_map(|line_idx| {
                right.owner.get(line_idx).and_then(|h| match h {
                    Hit::Settings(Target::Row(r)) => match rs.get(*r) {
                        Some(row) => match &row.kind {
                            Kind::Model { provider, .. } => Some(provider.clone()),
                            _ => None,
                        },
                        None => None,
                    },
                    _ => None,
                })
            })
            .or_else(|| match rs.get(selected) {
                Some(row) => match &row.kind {
                    Kind::Model { provider, .. } => Some(provider.clone()),
                    _ => None,
                },
                None => None,
            })
            .unwrap_or_else(|| "all".to_string());

        let p_models = rs
            .iter()
            .filter(|r| match &r.kind {
                Kind::Model { provider, .. } => provider == &active_p,
                _ => false,
            })
            .count();

        if active_p == "all" {
            ("All providers".to_string(), count)
        } else {
            (active_p, p_models)
        }
    } else {
        (safe(name).to_string(), count)
    };

    let mut out = Sink::default();
    if wide {
        out.push_ranges(format!(
            "  {MUTED}{}{RULE}│{RESET}  {TEXT}{BOLD}{}{RESET} {MUTED}· {header_count} models{RESET}",
            ansi::pad("PROVIDERS", rail), safe(&header_name)
        ), Hit::None, vec![super::selection::Span { columns: 2..rail + 2, region: super::selection::Region::Card(0), source: None }, super::selection::Span { columns: rail + 5..width, region: super::selection::Region::Card(1), source: None }]);
    } else {
        out.push_at(
            format!(
                "  {ACCENT}{} {TEXT}{BOLD}{}{RESET} {MUTED}· {header_count} models{RESET}",
                if state.location.focus == ModelFocus::Providers {
                    "❯"
                } else {
                    "‹"
                },
                safe(&header_name)
            ),
            Hit::Settings(Target::Provider(at)),
        );
    }
    let rail_top = at.saturating_sub(visible.saturating_sub(1) / 2);
    for line in 0..visible {
        let idx = line + rail_top;
        let p_item = if wide && idx < total_providers {
            if idx == 0 {
                Some((0, "All providers", name == "all"))
            } else {
                let p_idx = idx - 1;
                providers.get(p_idx).map(|p| {
                    let n = p["name"].as_str().unwrap_or("");
                    (idx, n, name == n)
                })
            }
        } else {
            None
        };
        let left = p_item
            .map(|(_, label, here)| {
                format!(
                    "{}{} {}{}{RESET}",
                    if here { ACCENT } else { MUTED },
                    if here && state.location.focus == ModelFocus::Providers {
                        "❯"
                    } else {
                        " "
                    },
                    if here { BOLD } else { "" },
                    safe(label)
                )
            })
            .unwrap_or_default();
        let row = right.owner.get(top + line).and_then(|h| match h {
            Hit::Settings(Target::Row(i)) => Some(*i),
            _ => None,
        });
        let text = right.lines.get(top + line).cloned().unwrap_or_default();
        let hit = Target::ModelLine {
            row,
            provider: p_item.map(|(idx, _, _)| idx),
            split: if wide { rail + 3 } else { 0 },
        };
        let spans = if wide {
            vec![
                super::selection::Span {
                    columns: 2..rail + 2,
                    region: super::selection::Region::Card(0),
                    source: None,
                },
                super::selection::Span {
                    columns: rail + 5..width,
                    region: super::selection::Region::Card(1),
                    source: None,
                },
            ]
        } else {
            vec![super::selection::Span::new(2..width)]
        };
        out.push_ranges(
            if wide {
                format!(
                    "  {}{RULE}│{RESET}  {text}",
                    ansi::pad(&ansi::truncate(&left, rail), rail)
                )
            } else {
                format!("  {text}")
            },
            Hit::Settings(hit),
            spans,
        );
    }
    out
}

fn card(row: &Row, selected: bool, width: usize) -> Vec<String> {
    let label = safe(&row.label);
    let mut out = vec![super::draw::box_top(&label, width)];
    for content in [
        String::new(),
        format!("{TEXT}{}{RESET}", safe(&row.value)),
        format!("{MUTED}{}{RESET}", safe(&row.note)),
        String::new(),
        format!(
            "{ACCENT}{}{}{RESET}",
            if selected { "❯ " } else { "" },
            row.help
        ),
    ] {
        out.push(super::draw::boxed(
            &ansi::truncate(&content, width.saturating_sub(4)),
            width.saturating_sub(4),
        ));
    }
    out.push(super::draw::box_bottom(width));
    let rule = RULE.to_string();
    if !rule.is_empty() {
        let ink = if selected {
            format!("{ACCENT}{BOLD}")
        } else {
            MUTED.to_string()
        };
        for l in &mut out {
            *l = l.replace(&rule, &ink);
        }
    }
    out
}

pub fn hint(app: &App) -> String {
    if let Some(editor) = &app.preferences.editor {
        if app.preferences.pending.is_some() {
            return "Saving… · Esc returns (operation continues)".into();
        }
        if editor.confirmation() {
            "↑↓ choose · Enter confirm · Esc cancel".into()
        } else if editor.is_multi_choice() {
            "Space toggle · Enter toggles · ↑↓ select tool · Tab Apply · Esc cancel".into()
        } else if !editor.choices.is_empty() {
            "Space / ←→ switch option · Enter select · Tab Apply · Esc cancel".into()
        } else {
            "Enter apply · Tab actions · Esc cancel".into()
        }
    } else if app.preferences.tabs {
        "←→ section · ↓ content · Enter open · Esc back".into()
    } else if app.preferences.location.page == Page::Models {
        match app.preferences.location.focus {
            ModelFocus::Providers => "↑↓ provider · → models · Tab sections · Esc back".into(),
            ModelFocus::Search => {
                let cfg = super::runtime_configuration().snapshot();
                let r = super::shortcuts::active_chord("refresh_model_catalog", &cfg);
                let m = super::shortcuts::active_chord("enter_model_id", &cfg);
                format!("←→ cursor · ↑↓ results · Enter apply · {r} refresh · {m} ID · Esc back")
            }
            ModelFocus::List => {
                if model_provider(app) != "all" {
                    let cfg = super::runtime_configuration().snapshot();
                    let r = super::shortcuts::active_chord("refresh_model_catalog", &cfg);
                    let m = super::shortcuts::active_chord("enter_model_id", &cfg);
                    format!(
                        "↑↓ model · ↵ apply · Alt+C cfg · 't' test · Del · {r} refresh · {m} ID"
                    )
                } else {
                    "↑↓ model · ← providers · Enter apply · Alt+C configure · 't' test · Del delete"
                        .into()
                }
            }
        }
    } else if app.preferences.location.page == Page::SubAgentModels {
        if sub_agent_draft_dirty(app) {
            "pending changes staged · Apply saves them · Cancel discards · Del removes · Esc ← Generation"
                .into()
        } else {
            "Space/Enter stages toggle · Apply/Cancel below the list · Del removes · Esc ← Generation"
                .into()
        }
    } else if app.preferences.location.page == Page::Appearance
        && rows(app)
            .get(app.preferences.location.row)
            .is_some_and(|r| r.kind == Kind::Navigate(Page::Themes))
    {
        "←→ switch theme · Enter palette · ↑↓ navigate · Esc back".into()
    } else if app.preferences.location.page == Page::Appearance
        && rows(app)
            .get(app.preferences.location.row)
            .is_some_and(|r| matches!(r.kind, Kind::UiScrollLines | Kind::UiBool(_)))
    {
        "←→ adjust/toggle · Enter step/toggle · ↑↓ navigate · Esc back".into()
    } else if app.preferences.location.page == Page::Overview {
        "↑↓←→ choose · Enter open · Tab sections · Esc back".into()
    } else if rows(app)
        .get(app.preferences.location.row)
        .is_some_and(|r| matches!(r.kind, Kind::RouteUse(..)))
    {
        "↑↓ navigate · Enter use · Del remove route · Esc back".into()
    } else {
        "↑↓ navigate · Enter open · Tab sections · Esc back".into()
    }
}

pub fn enter(app: &mut App, page: Page, d: &mut Driver) {
    if app.preferences.editor.is_some() {
        return;
    }
    app.show_panel(Panel::Settings);
    app.preferences.navigate(page);
    settle(app);
    app.refresh(d);
}

fn settle(app: &mut App) {
    let rs = rows(app);
    if rs.is_empty() {
        app.preferences.location.row = 0;
        return;
    }
    if !rs
        .get(app.preferences.location.row)
        .is_some_and(Row::navigable)
    {
        app.preferences.location.row = rs.iter().position(Row::navigable).unwrap_or(0);
    }
}

fn move_row(app: &mut App, by: i32) {
    let rs = rows(app);
    let at = app.preferences.location.row;
    let next = if by < 0 {
        rs.iter()
            .enumerate()
            .take(at)
            .rev()
            .find(|(_, r)| r.navigable())
            .map(|(i, _)| i)
    } else {
        rs.iter()
            .enumerate()
            .skip(at + 1)
            .find(|(_, r)| r.navigable())
            .map(|(i, _)| i)
    };
    if let Some(next) = next {
        app.preferences.location.row = next;
    }
}

fn browse_provider(app: &mut App, index: usize) {
    let name = if index == 0 {
        Some("all".to_string())
    } else {
        provider_list(app)
            .get(index - 1)
            .and_then(|p| p["name"].as_str())
            .map(String::from)
    };
    if let Some(name) = name {
        if name != model_provider(app) {
            app.preferences.location.provider = name;
            app.preferences.location.row = 0;
            app.preferences.location.query.clear();
            app.preferences.location.cursor = 0;
        }
        app.preferences.location.focus = ModelFocus::Providers;
        settle(app);
    }
}

pub fn key(app: &mut App, key: &Key, d: &mut Driver) -> bool {
    if matches!(key, Key::Alt('n')) {
        if let Some(n) = &mut app.preferences.notice {
            n.page_offset = n
                .page_offset
                .saturating_add(if app.preferences.height >= 26 { 2 } else { 1 });
            n.created = Instant::now();
        }
        return true;
    }
    if let Key::Mouse(mouse) = key {
        if matches!(
            mouse.kind,
            super::input::Click::WheelUp | super::input::Click::WheelDown
        ) {
            if app.preferences.editor.is_some() || app.preferences.tabs {
                return true;
            }
            // A settings row is an item, not a text line: one notch moves one
            // row (owner, 2026-12-08). Stepping the selection by
            // `ui.scroll_lines` (default 2) landed on every other item and made
            // the ones in between unreachable by wheel; that measure belongs to
            // the transcript's readers. Fast scroll still triples the step.
            let steps = app.effective_wheel_multiplier(mouse.modifiers);
            let dir_key = if mouse.kind == super::input::Click::WheelUp {
                Key::Up
            } else {
                Key::Down
            };
            for _ in 0..steps {
                key_inner(app, &dir_key, false, d);
            }
            return true;
        }
    }
    key_inner(app, key, true, d)
}

fn key_inner(app: &mut App, key: &Key, keyboard: bool, d: &mut Driver) -> bool {
    if matches!(key, Key::Esc | Key::Ctrl('c') | Key::Ctrl('g')) {
        app.preferences.pending = None;
        if !app.preferences.back() {
            flush_deferred(app, d, true);
            app.show_panel(Panel::None);
            if matches!(key, Key::Ctrl('c')) {
                app.quit_armed = true;
                let now = std::time::Instant::now();
                app.quit_armed_at = Some(now);
                app.tick_footer(now);
            }
        }
        return true;
    }
    if let Some(mut cap) = app.preferences.shortcut_capture.take() {
        match key {
            Key::Enter => {
                if let Some(ref chord) = cap.detected {
                    if cap.error.is_none() {
                        match super::shortcuts::save_override(&cap.id, Some(chord)) {
                            Ok(()) => notice(
                                app,
                                &format!("{} bound to {chord} (saved to rune.toml).", cap.title),
                                Tone::Good,
                            ),
                            Err(err) => {
                                notice(app, &format!("Could not save shortcut: {err}"), Tone::Error)
                            }
                        }
                        return true;
                    }
                }
                cap.error =
                    Some("Press a valid 2-3 key combination first, or Esc to cancel.".into());
                app.preferences.shortcut_capture = Some(cap);
            }
            Key::Backspace | Key::Delete => match super::shortcuts::save_override(&cap.id, None) {
                Ok(()) => notice(
                    app,
                    &format!("{} reset to default ({}).", cap.title, cap.default_chord),
                    Tone::Good,
                ),
                Err(err) => notice(
                    app,
                    &format!("Could not reset shortcut: {err}"),
                    Tone::Error,
                ),
            },
            Key::Mouse(_) => {
                app.preferences.shortcut_capture = Some(cap);
            }
            other => {
                let cfg = super::runtime_configuration().snapshot();
                match super::shortcuts::validate_rebind(&cap.id, other, &cfg) {
                    Ok(chord) => {
                        cap.detected = Some(chord);
                        cap.error = None;
                    }
                    Err(msg) => {
                        cap.detected = super::shortcuts::format_key(other);
                        cap.error = Some(msg);
                    }
                }
                app.preferences.shortcut_capture = Some(cap);
            }
        }
        return true;
    }
    if let Some(ref e) = app.preferences.editor {
        let is_model_cfg = matches!(
            e.field,
            Field::ModelContext { .. }
                | Field::ModelMaxOutput { .. }
                | Field::ModelInputPrice { .. }
                | Field::ModelOutputPrice { .. }
                | Field::ModelCachedPrice { .. }
                | Field::ModelExtraRate { .. }
                | Field::ModelTierThreshold { .. }
                | Field::ModelTierInput { .. }
                | Field::ModelTierOutput { .. }
                | Field::ModelBusyInput { .. }
                | Field::ModelBusyOutput { .. }
                | Field::ModelReasoning { .. }
                | Field::ModelCustomReasoning { .. }
                | Field::ModelCustomReasoningNew { .. }
                | Field::ModelModalities { .. }
        );
        if !is_model_cfg && app.preferences.pending.is_some() {
            return true;
        }
        match key {
            Key::Enter => {
                let action = app
                    .preferences
                    .editor
                    .as_ref()
                    .map(|e| e.button)
                    .unwrap_or(0);
                if action == CHOICES_FOCUS {
                    let e = app.preferences.editor.as_mut().unwrap();
                    if e.is_multi_choice() {
                        e.confirm_apply_at = None;
                        if let Some(choice) = e.choices.get(e.cursor).cloned() {
                            if choice == "+ Add new..." {
                                if let Field::ModelCustomReasoning { provider, model } =
                                    e.field.clone()
                                {
                                    let row = Row::new(
                                        Kind::Edit(Field::ModelCustomReasoningNew {
                                            provider: provider.clone(),
                                            model: model.clone(),
                                        }),
                                        "Add custom reasoning",
                                        String::new(),
                                    )
                                    .help("Enter a custom reasoning level name or token budget (e.g. extreme, 16384). Press Apply to add it.");
                                    open_editor(
                                        app,
                                        Field::ModelCustomReasoningNew { provider, model },
                                        &row,
                                    );
                                    return true;
                                }
                            }
                            toggle_tool(&mut e.text, &choice);
                        }
                        return true;
                    }
                    if let Some(choice) = e.choices.get(e.cursor).cloned() {
                        e.text = choice;
                    }
                    if e.is_aux() {
                        e.button = 0;
                    }
                    if check_aux_confirmation(app) {
                        save_editor(app, d);
                    }
                    return true;
                }
                match action {
                    1 => {
                        app.preferences.back();
                    }
                    2 => {
                        if check_aux_confirmation(app) {
                            if let Some(e) = app.preferences.editor.as_mut() {
                                e.text.clear();
                                e.cursor = 0;
                            }
                            save_editor(app, d);
                        }
                    }
                    _ => {
                        if check_aux_confirmation(app) {
                            save_editor(app, d);
                        }
                    }
                }
            }
            Key::Tab | Key::ShiftTab => {
                let e = app.preferences.editor.as_mut().unwrap();
                e.confirm_apply_at = None;
                let count = if e.clearable { 3 } else { 2 };
                let back = matches!(key, Key::ShiftTab);
                e.button = if e.choices.is_empty() {
                    if back {
                        (e.button + count - 1) % count
                    } else {
                        (e.button + 1) % count
                    }
                } else if e.button == CHOICES_FOCUS {
                    if back {
                        count - 1
                    } else {
                        0
                    }
                } else if (back && e.button == 0) || (!back && e.button + 1 == count) {
                    CHOICES_FOCUS
                } else if back {
                    e.button - 1
                } else {
                    e.button + 1
                };
            }
            Key::Down | Key::Up | Key::PageUp | Key::PageDown => {
                let e = app.preferences.editor.as_mut().unwrap();
                let choices = e.choices.len();
                let buttons = if e.clearable { 3 } else { 2 };
                let total = choices + buttons;
                let at = if e.button == CHOICES_FOCUS {
                    e.cursor.min(choices.saturating_sub(1))
                } else {
                    choices + e.button.min(buttons - 1)
                };
                let next = match *key {
                    Key::Down => (at + 1) % total,
                    Key::Up => (at + total - 1) % total,
                    Key::PageUp => 0,
                    Key::PageDown if at < choices.saturating_sub(1) => choices - 1,
                    Key::PageDown if at < choices => choices,
                    Key::PageDown => total - 1,
                    _ => unreachable!(),
                };
                if next < choices {
                    e.button = CHOICES_FOCUS;
                    e.cursor = next;
                } else {
                    // Moving focus to Apply/Cancel/Use default never rewrites the
                    // chosen value (owner, 2026-12-02: it always landed on the
                    // last item, so a lower effort could not be applied).
                    e.button = next - choices;
                }
            }
            Key::Char(' ')
                if app
                    .preferences
                    .editor
                    .as_ref()
                    .is_some_and(|e| e.is_multi_choice()) =>
            {
                let e = app.preferences.editor.as_mut().unwrap();
                e.confirm_apply_at = None;
                if let Some(tool) = e.choices.get(e.cursor).cloned() {
                    if tool == "+ Add new..." {
                        if let Field::ModelCustomReasoning { provider, model } = e.field.clone() {
                            let row = Row::new(
                                Kind::Edit(Field::ModelCustomReasoningNew {
                                    provider: provider.clone(),
                                    model: model.clone(),
                                }),
                                "Add custom reasoning",
                                String::new(),
                            )
                            .help("Enter a custom reasoning level name or token budget (e.g. extreme, 16384). Press Apply to add it.");
                            open_editor(
                                app,
                                Field::ModelCustomReasoningNew { provider, model },
                                &row,
                            );
                            return true;
                        }
                    }
                    toggle_tool(&mut e.text, &tool);
                    e.button = CHOICES_FOCUS;
                }
            }
            // Space checks the focused item (or cycles when already checked);
            // Left and Right cycle the checked choice across the list.
            Key::Left | Key::Right | Key::Char(' ')
                if app
                    .preferences
                    .editor
                    .as_ref()
                    .is_some_and(|e| !e.choices.is_empty() && !e.is_multi_choice()) =>
            {
                let e = app.preferences.editor.as_mut().unwrap();
                e.confirm_apply_at = None;
                if *key == Key::Char(' ') && e.button == CHOICES_FOCUS {
                    if let Some(focused) = e.choices.get(e.cursor).cloned() {
                        if e.text != focused {
                            e.text = focused;
                            return true;
                        }
                    }
                }
                let at = e.choices.iter().position(|v| v == &e.text).unwrap_or(0);
                let next = if *key == Key::Left {
                    (at + e.choices.len() - 1) % e.choices.len()
                } else {
                    (at + 1) % e.choices.len()
                };
                e.text = e.choices[next].clone();
                e.cursor = next;
                e.button = CHOICES_FOCUS;
            }
            _ => {
                let max_len = app
                    .preferences
                    .editor
                    .as_ref()
                    .map(|e| e.max_len(app))
                    .unwrap_or(128);
                let e = app.preferences.editor.as_mut().unwrap();
                if !e.confirmation() && e.choices.is_empty() {
                    e.confirm_apply_at = None;
                    let allowed = match key {
                        Key::Char(c) => e.allows_char(*c),
                        _ => true,
                    };
                    if allowed {
                        e.editing.key(
                            &mut e.text,
                            &mut e.cursor,
                            key,
                            super::editing::Options::single(max_len, 16_384),
                        );
                    }
                    e.button = 0;
                }
            }
        }
        return true;
    }
    if app.preferences.tabs {
        match key {
            Key::Left | Key::Right => {
                let at = app.preferences.location.page.tab();
                let n = SECTIONS.len();
                let next = if *key == Key::Right {
                    (at + 1) % n
                } else {
                    (at + n - 1) % n
                };
                app.preferences.navigate(SECTIONS[next].1.clone());
                settle(app);
                app.preferences.tabs = true;
            }
            Key::Tab | Key::ShiftTab | Key::Enter | Key::Down => {
                app.preferences.tabs = false;
                if *key == Key::Down && app.preferences.location.page == Page::Models {
                    app.preferences.location.focus = ModelFocus::Search;
                }
            }
            _ => {}
        }
        return true;
    }
    if keyboard && *key == Key::Up {
        let page = &app.preferences.location.page;
        let top = if *page == Page::Overview {
            app.preferences.location.row
                < overview_columns(app.preferences.width.max(20), app.preferences.height.max(8))
        } else {
            rows(app)
                .iter()
                .position(Row::navigable)
                .is_none_or(|first| app.preferences.location.row <= first)
        };
        if !matches!(*page, Page::Models | Page::SubAgentModels) && top {
            app.preferences.tabs = true;
            return true;
        }
        if *page == Page::Models {
            match app.preferences.location.focus {
                ModelFocus::Search => {
                    app.preferences.tabs = true;
                    return true;
                }
                ModelFocus::List if top => {
                    app.preferences.location.focus = ModelFocus::Search;
                    return true;
                }
                ModelFocus::Providers if model_provider(app) == "all" => {
                    app.preferences.location.focus = ModelFocus::Search;
                    return true;
                }
                _ => {}
            }
        }
        if *page == Page::SubAgentModels {
            match app.preferences.location.focus {
                ModelFocus::Search => {
                    app.preferences.tabs = true;
                    return true;
                }
                ModelFocus::List | ModelFocus::Providers if top => {
                    app.preferences.location.focus = ModelFocus::Search;
                    return true;
                }
                _ => {}
            }
        }
    }
    if app.preferences.location.page == Page::SubAgentModels {
        let rs = rows(app);
        let focus = app.preferences.location.focus;
        let first_nav = rs.iter().position(Row::navigable).unwrap_or(0);
        match key {
            Key::Tab | Key::ShiftTab => app.preferences.tabs = true,
            Key::Up => {
                if keyboard && focus == ModelFocus::Search {
                    app.preferences.tabs = true;
                } else {
                    move_row(app, -1);
                }
            }
            Key::Down => {
                if focus == ModelFocus::Search {
                    app.preferences.location.focus = ModelFocus::List;
                    app.preferences.location.row = first_nav;
                } else {
                    move_row(app, 1);
                }
            }
            Key::Alt('f' | 'F') => app.preferences.location.focus = ModelFocus::Search,
            Key::PageUp | Key::PageDown => {
                app.preferences.location.focus = ModelFocus::List;
                let step = (app.preferences.height / 2).max(4) as isize;
                for _ in 0..step {
                    move_row(app, if *key == Key::PageUp { -1 } else { 1 });
                }
            }
            Key::Home if focus == ModelFocus::List => {
                app.preferences.location.row = first_nav;
            }
            Key::End if focus == ModelFocus::List => {
                if let Some(last_nav) = rs.iter().rposition(Row::navigable) {
                    app.preferences.location.row = last_nav;
                }
            }
            Key::Char(' ') if focus == ModelFocus::List => {
                if let Some(row) = rs.get(app.preferences.location.row) {
                    if matches!(row.kind, Kind::SubAgentToggle { .. }) {
                        open(app, row, d);
                    }
                }
            }
            Key::Backspace if focus == ModelFocus::List => {
                // Only Delete removes an entry from ADDED MODELS, never Backspace.
                return true;
            }
            Key::Delete if focus == ModelFocus::List => {
                if let Some(row) = rs.get(app.preferences.location.row) {
                    let target = match &row.kind {
                        Kind::SubAgentToggle { provider, id } => {
                            Some((provider.clone(), id.clone()))
                        }
                        _ => None,
                    };
                    if let Some((provider, id)) = target {
                        let pool = sub_agent_view_pool(app);
                        if let Some((_, _, enabled)) = pool
                            .iter()
                            .find(|(p, m, _)| p == &provider && m == &id)
                            .cloned()
                        {
                            if let Some(worker) = active_sub_agent_using(app, &provider, &id) {
                                notice(
                                    app,
                                    &format!(
                                        "Cannot remove {provider}:{id} while sub-agent `{worker}` is active."
                                    ),
                                    Tone::Warning,
                                );
                                return true;
                            }
                            if enabled {
                                let mut next = pool;
                                next.retain(|(p, m, _)| !(p == &provider && m == &id));
                                stage_sub_agent_pool(app, next);
                                settle(app);
                                notice(
                                    app,
                                    &format!(
                                        "Pending removal of {provider}:{id}. Select Apply to save."
                                    ),
                                    Tone::Good,
                                );
                            } else {
                                change_sub_agent_membership(app, d, &provider, &id, false);
                                notice(
                                    app,
                                    &format!("Removed {provider}:{id} (updated immediately)."),
                                    Tone::Good,
                                );
                            }
                        }
                        return true;
                    }
                }
                return true;
            }
            Key::Enter => {
                if focus == ModelFocus::Search {
                    app.preferences.location.focus = ModelFocus::List;
                    app.preferences.location.row = first_nav;
                } else if let Some(row) = rs.get(app.preferences.location.row) {
                    open(app, row, d);
                }
            }
            _ => {
                let loc = &mut app.preferences.location;
                let before = loc.query.clone();
                if loc.editing.key(
                    &mut loc.query,
                    &mut loc.cursor,
                    key,
                    super::editing::Options::single(16_384, 16_384),
                ) {
                    loc.focus = ModelFocus::Search;
                }
                if loc.query != before {
                    loc.row = 0;
                    settle(app);
                }
            }
        }
        return true;
    }
    if app.preferences.location.page == Page::Models {
        let focus = app.preferences.location.focus;
        let cfg = super::runtime_configuration().snapshot();
        if let Some(action) = super::shortcuts::resolve_models(key, &cfg) {
            let provider = if model_provider(app) == "all" {
                app.provider().to_string()
            } else {
                model_provider(app).to_string()
            };
            let known = !provider.is_empty()
                && provider_list(app)
                    .iter()
                    .any(|p| p["name"].as_str() == Some(provider.as_str()));
            match action {
                "refresh_model_catalog" => {
                    if !known {
                        notice(
                            app,
                            "No selected or active provider is available to refresh.",
                            Tone::Warning,
                        );
                    } else {
                        trigger_refresh_catalog(app, d, &provider);
                    }
                    return true;
                }
                "enter_model_id" => {
                    if !known {
                        notice(
                            app,
                            "Select or activate a provider before entering a model ID.",
                            Tone::Warning,
                        );
                    } else {
                        trigger_enter_model_id(app, &provider);
                    }
                    return true;
                }
                _ => {}
            }
        }
        match key {
            Key::Tab | Key::ShiftTab => app.preferences.tabs = true,
            Key::Left | Key::Right if focus != ModelFocus::Search => {
                app.preferences.location.focus = if *key == Key::Left {
                    ModelFocus::Providers
                } else {
                    ModelFocus::List
                };
            }
            Key::Up | Key::Down if focus == ModelFocus::Providers => {
                let list = provider_list(app);
                let at = if model_provider(app) == "all" {
                    0
                } else {
                    1 + list
                        .iter()
                        .position(|p| p["name"].as_str() == Some(model_provider(app)))
                        .unwrap_or(0)
                };
                let next = if *key == Key::Up {
                    at.saturating_sub(1)
                } else {
                    (at + 1).min(list.len())
                };
                browse_provider(app, next);
            }
            Key::Home | Key::End if focus == ModelFocus::Providers => browse_provider(
                app,
                if *key == Key::Home {
                    0
                } else {
                    provider_list(app).len()
                },
            ),
            Key::Up | Key::Down => {
                if focus == ModelFocus::Search {
                    app.preferences.location.focus = ModelFocus::List;
                } else {
                    move_row(app, if *key == Key::Up { -1 } else { 1 });
                }
            }
            Key::Home | Key::End if focus == ModelFocus::List => {
                let rs = rows(app);
                app.preferences.location.row = if *key == Key::Home {
                    rs.iter().position(Row::navigable).unwrap_or(0)
                } else {
                    rs.iter().rposition(Row::navigable).unwrap_or(0)
                };
            }
            Key::PageUp | Key::PageDown => {
                app.preferences.location.focus = ModelFocus::List;
                for _ in 0..5 {
                    move_row(app, if *key == Key::PageUp { -1 } else { 1 });
                }
            }
            Key::Enter if focus == ModelFocus::Providers => {
                app.preferences.location.focus = ModelFocus::List
            }
            Key::Enter => {
                if let Some(row) = rows(app).get(app.preferences.location.row) {
                    open(app, row, d);
                }
            }
            Key::Alt('f' | 'F') => app.preferences.location.focus = ModelFocus::Search,
            Key::Char('t' | 'T') if focus == ModelFocus::List => {
                let to_test =
                    rows(app)
                        .get(app.preferences.location.row)
                        .and_then(|r| match &r.kind {
                            Kind::Model { provider, id } => Some((provider.clone(), id.clone())),
                            _ => None,
                        });
                if let Some((provider, id)) = to_test {
                    send(
                        app,
                        d,
                        Operation::Probe(provider.clone()),
                        &format!("Testing model '{id}' on {provider}…"),
                        |req_id| Command::ProviderTest {
                            id: req_id,
                            name: provider,
                            model: Some(id),
                        },
                    );
                    return true;
                }
            }
            Key::Alt('c' | 'C') => {
                // Only a focused model row may be configured: from the search
                // bar or the provider rail the key is refused and says why
                // instead of silently opening whatever row happens to sit at
                // `location.row`.
                let to_config = (focus == ModelFocus::List)
                    .then(|| {
                        rows(app)
                            .get(app.preferences.location.row)
                            .and_then(|r| match &r.kind {
                                Kind::Model { provider, id } => {
                                    Some((provider.clone(), id.clone()))
                                }
                                _ => None,
                            })
                    })
                    .flatten();
                if let Some((provider, id)) = to_config {
                    app.preferences.navigate(Page::ModelConfig {
                        provider,
                        model: id,
                    });
                    settle(app);
                    return true;
                }
                notice(
                    app,
                    "Select a model row before opening model configuration.",
                    Tone::Warning,
                );
            }
            Key::Delete if focus == ModelFocus::List => {
                let to_drop =
                    rows(app)
                        .get(app.preferences.location.row)
                        .and_then(|r| match &r.kind {
                            Kind::Model { provider, id } => Some((provider.clone(), id.clone())),
                            _ => None,
                        });
                if let Some((provider, id)) = to_drop {
                    send(
                        app,
                        d,
                        Operation::Registry(format!("Model '{id}' removed from {provider}.")),
                        "Removing model…",
                        |req_id| Command::ProviderDropModel {
                            id: req_id,
                            provider,
                            model: id,
                        },
                    );
                } else {
                    notice(app, "Select a model row to delete.", Tone::Warning);
                }
            }
            _ => {
                let loc = &mut app.preferences.location;
                let before = loc.query.clone();
                if loc.editing.key(
                    &mut loc.query,
                    &mut loc.cursor,
                    key,
                    super::editing::Options::single(16_384, 16_384),
                ) {
                    loc.focus = ModelFocus::Search;
                }
                if loc.query != before {
                    loc.row = 0;
                    settle(app);
                }
            }
        }
        return true;
    }
    match key {
        Key::Left | Key::Right
            if app.preferences.location.page == Page::Appearance && {
                let rs = rows(app);
                let row = rs.get(app.preferences.location.row);
                row.is_some_and(|r| r.kind == Kind::Navigate(Page::Themes))
                    || (app.preferences.location.row == 0
                        && row.is_some_and(|r| !r.navigable())
                        && rs
                            .get(1)
                            .is_some_and(|r| r.kind == Kind::Navigate(Page::Themes)))
            } =>
        {
            if app.preferences.location.row == 0 {
                app.preferences.location.row = 1;
            }
            let next = if *key == Key::Right {
                app.theme.next()
            } else {
                app.theme.prev()
            };
            app.set_theme_optimistic(next);
            schedule_config(app, "ui.theme", Value::String(next.name().to_string()));
            notice(
                app,
                &format!("{} (pending save…)", next.label()),
                Tone::Good,
            );
        }
        Key::Left | Key::Right
            if rows(app)
                .get(app.preferences.location.row)
                .is_some_and(|r| matches!(r.kind, Kind::Sidebar)) =>
        {
            let next = *key == Key::Right;
            app.set_sidebar_optimistic(next);
            schedule_config(app, "ui.sidebar", Value::Bool(next));
        }
        Key::Left | Key::Right
            if rows(app)
                .get(app.preferences.location.row)
                .is_some_and(|r| matches!(r.kind, Kind::UiScrollLines)) =>
        {
            let curr = ui_scroll_lines_value(app);
            let next = if *key == Key::Right {
                (curr + 1).min(30)
            } else {
                curr.saturating_sub(1).max(1)
            };
            set_ui_config_optimistic(app, "ui.scroll_lines", serde_json::json!(next));
            notice(
                app,
                &format!("Wheel scroll lines: {next} (pending save…)"),
                Tone::Good,
            );
        }
        Key::Left | Key::Right
            if rows(app)
                .get(app.preferences.location.row)
                .is_some_and(|r| matches!(r.kind, Kind::UiBool(_))) =>
        {
            if let Some(row) = rows(app).get(app.preferences.location.row) {
                if let Kind::UiBool(cfg_key) = row.kind {
                    let next = *key == Key::Right;
                    set_ui_config_optimistic(app, cfg_key, Value::Bool(next));
                    notice(
                        app,
                        &format!("{}: {} (pending save…)", row.label, on_off(next)),
                        Tone::Good,
                    );
                }
            }
        }
        Key::Left | Key::Right
            if rows(app)
                .get(app.preferences.location.row)
                .is_some_and(|r| matches!(r.kind, Kind::Edit(Field::Knob(_)))) =>
        {
            if let Some(row) = rows(app).get(app.preferences.location.row) {
                if let Kind::Edit(Field::Knob(ref k)) = row.kind {
                    let delta = if *key == Key::Right { 1 } else { -1 };
                    cycle_knob(app, k, delta);
                }
            }
        }
        Key::Left | Key::Right
            if rows(app).get(app.preferences.location.row).is_some_and(
                |r| matches!(&r.kind, Kind::Edit(Field::Global(k)) if k.ends_with(".thinking")),
            ) =>
        {
            if let Some(row) = rows(app).get(app.preferences.location.row) {
                if let Kind::Edit(Field::Global(ref k)) = row.kind {
                    let delta = if *key == Key::Right { 1 } else { -1 };
                    cycle_aux_thinking(app, k, delta);
                }
            }
        }
        Key::Delete
            if rows(app)
                .get(app.preferences.location.row)
                .is_some_and(|r| {
                    matches!(r.kind, Kind::RouteUse(..) | Kind::WebSelect(_, Some(_)))
                }) =>
        {
            match rows(app)
                .get(app.preferences.location.row)
                .map(|r| r.kind.clone())
            {
                Some(Kind::RouteUse(name, svc, route)) => {
                    web_ui::delete(app, d, svc, &format!("{name}:{route}"))
                }
                Some(Kind::WebSelect(svc, Some(target))) => web_ui::delete(app, d, svc, &target),
                _ => {}
            }
        }
        Key::Up | Key::Down | Key::Left | Key::Right
            if app.preferences.location.page == Page::Overview =>
        {
            let columns =
                overview_columns(app.preferences.width.max(20), app.preferences.height.max(8));
            let total = rows(app).len();
            let at = app.preferences.location.row.min(total.saturating_sub(1));
            app.preferences.location.row = match key {
                Key::Up if at >= columns => at - columns,
                Key::Down if at + columns < total => at + columns,
                Key::Left if columns == 2 && !at.is_multiple_of(2) => at - 1,
                Key::Right if columns == 2 && at.is_multiple_of(2) && at + 1 < total => at + 1,
                _ => at,
            };
        }
        Key::Up => move_row(app, -1),
        Key::Down => move_row(app, 1),
        Key::Home => {
            app.preferences.location.row = 0;
            settle(app);
        }
        Key::End => {
            let rs = rows(app);
            app.preferences.location.row = rs.iter().rposition(Row::navigable).unwrap_or(0);
        }
        Key::PageUp | Key::PageDown => {
            for _ in 0..5 {
                move_row(app, if *key == Key::PageUp { -1 } else { 1 });
            }
        }
        Key::Tab | Key::ShiftTab => app.preferences.tabs = true,
        Key::Enter => {
            if let Some(row) = rows(app).get(app.preferences.location.row) {
                open(app, row, d);
            }
        }
        _ => {}
    }
    // No Settings keystroke is allowed to modify the hidden conversation draft.
    true
}

#[cfg(test)]
#[test]
fn mouse_copy_uses_field_source_and_secret_never_enters_clipboard() {
    let mut driver = super::test_driver("settings-mouse-copy");
    for (field, secret) in [(Field::Knob("stop".into()), false), (Field::SetupKey, true)] {
        let mut app = App::for_test();
        app.panel = Panel::Settings;
        app.preferences.editor = Some(Editor {
            id: 1,
            field,
            title: "Fixture".into(),
            help: String::new(),
            text: "aé界tail".into(),
            cursor: "aé界tail".len(),
            editing: super::editing::State::default(),
            choices: Vec::new(),
            clearable: false,
            button: 0,
            confirm_apply_at: None,
        });
        let (sink, _) = render_interactive(&mut app, 120, 34);
        let target = sink
            .owner
            .iter()
            .find_map(|hit| match hit {
                Hit::Settings(target @ Target::Text { .. }) => Some(*target),
                _ => None,
            })
            .unwrap();
        let Target::Text { row, .. } = target else {
            unreachable!()
        };
        let first = app.preferences.text_rows[row].first_col as u16;
        assert_eq!(
            copy_input(&app, target, first, target, first + 4).as_deref(),
            Some(if secret { "" } else { "aé界" })
        );
        let editor = app.preferences.editor.as_ref().unwrap();
        assert!(editor
            .editing
            .selected(&editor.text, editor.cursor)
            .is_none());
        assert_eq!(editor.cursor, "aé界tail".len());
        key(&mut app, &Key::Char('X'), &mut driver);
        assert_eq!(app.preferences.editor.as_ref().unwrap().text, "aé界tailX");
    }
    driver.engine.shutdown();
}

pub(super) fn copy_input(
    app: &App,
    from: Target,
    first: u16,
    to: Target,
    last: u16,
) -> Option<String> {
    let (
        Target::Text { row: a, editor: id },
        Target::Text {
            row: b,
            editor: other,
        },
    ) = (from, to)
    else {
        return None;
    };
    if id != other {
        return Some(String::new());
    }
    let start = app.preferences.text_rows.get(a)?.caret_at(first);
    let end = app.preferences.text_rows.get(b)?.caret_at(last);
    match (id, app.preferences.editor.as_ref()) {
        (Some(id), Some(e)) if e.id == id => Some(if e.secret() {
            String::new()
        } else {
            super::selection::source(&e.text, start, end)
        }),
        (None, None) => Some(super::selection::source(
            &app.preferences.location.query,
            start,
            end,
        )),
        _ => Some(String::new()),
    }
}

pub fn click(app: &mut App, target: Target, col: u16, d: &mut Driver) {
    if app.panel != Panel::Settings {
        return;
    }
    if target == Target::Back {
        key(app, &Key::Esc, d);
        return;
    }
    if let Target::Text { row, editor } = target {
        let Some(geometry) = app.preferences.text_rows.get(row) else {
            return;
        };
        let at = geometry.caret_at(col);
        match (editor, app.preferences.editor.as_mut()) {
            (Some(id), Some(e)) if e.id == id && e.text.is_char_boundary(at) => {
                e.editing.place(&e.text, &mut e.cursor, at);
                e.button = 0;
                e.confirm_apply_at = None;
            }
            (None, None)
                if matches!(
                    app.preferences.location.page,
                    Page::Models | Page::SubAgentModels
                ) && app.preferences.location.query.is_char_boundary(at) =>
            {
                app.preferences.tabs = false;
                app.preferences.location.focus = ModelFocus::Search;
                let loc = &mut app.preferences.location;
                loc.editing.place(&loc.query, &mut loc.cursor, at);
            }
            _ => {}
        }
        return;
    }
    if app.preferences.editor.is_some() {
        match target {
            Target::Cancel => {
                app.preferences.back();
            }
            Target::Apply => {
                if check_aux_confirmation(app) {
                    save_editor(app, d);
                }
            }
            Target::Reset => {
                if check_aux_confirmation(app) {
                    if let Some(e) = app.preferences.editor.as_mut() {
                        if e.clearable {
                            e.text.clear();
                            e.cursor = 0;
                        }
                    }
                    save_editor(app, d);
                }
            }
            Target::Choice(ci) => {
                if let Some(e) = app.preferences.editor.as_mut() {
                    if let Some(c) = e.choices.get(ci).cloned() {
                        if c == "+ Add new..." {
                            if let Field::ModelCustomReasoning { provider, model } = e.field.clone()
                            {
                                let row = Row::new(
                                    Kind::Edit(Field::ModelCustomReasoningNew {
                                        provider: provider.clone(),
                                        model: model.clone(),
                                    }),
                                    "Add custom reasoning",
                                    String::new(),
                                )
                                .help("Enter a custom reasoning level name or token budget (e.g. extreme, 16384). Press Apply to add it.");
                                open_editor(
                                    app,
                                    Field::ModelCustomReasoningNew { provider, model },
                                    &row,
                                );
                                return;
                            }
                        }
                        let already_focused = e.button == CHOICES_FOCUS && e.cursor == ci;
                        e.cursor = ci;
                        e.button = CHOICES_FOCUS;
                        e.confirm_apply_at = None;
                        if already_focused {
                            if e.is_multi_choice() {
                                toggle_tool(&mut e.text, &c);
                            } else {
                                e.text = c;
                            }
                        }
                    }
                }
            }
            Target::Tabs { first, last } => {
                app.preferences.editor = None;
                let mut left = 3;
                for (i, section) in SECTIONS.iter().enumerate().take(last).skip(first) {
                    let len = ansi::width(&tab_label(i));
                    if (col as usize) >= left && (col as usize) < left + len {
                        app.preferences.navigate(section.1.clone());
                        settle(app);
                        break;
                    }
                    left += len + 1;
                }
            }
            _ => {}
        }
        return;
    }
    let prev_tabs = app.preferences.tabs;
    let prev_focus = app.preferences.location.focus;
    let row = match target {
        Target::Tabs { first, last } => {
            let mut left = 3;
            for (i, section) in SECTIONS.iter().enumerate().take(last).skip(first) {
                let len = ansi::width(&tab_label(i));
                if (col as usize) >= left && (col as usize) < left + len {
                    app.preferences.navigate(section.1.clone());
                    settle(app);
                    break;
                }
                left += len + 1;
            }
            return;
        }
        Target::Cards { left, right, split } => {
            if col as usize > split {
                right.unwrap_or(left)
            } else {
                left
            }
        }
        Target::Row(n) => n,
        Target::Provider(i) => {
            browse_provider(app, i);
            return;
        }
        Target::ModelLine {
            row,
            provider,
            split,
        } => {
            if (col as usize) <= split {
                if let Some(i) = provider {
                    browse_provider(app, i);
                }
                return;
            }
            let Some(row) = row else { return };
            app.preferences.location.focus = ModelFocus::List;
            row
        }
        Target::Search => {
            app.preferences.tabs = false;
            app.preferences.location.focus = ModelFocus::Search;
            return;
        }
        _ => return,
    };
    app.preferences.tabs = false;
    if app.preferences.location.page == Page::SubAgentModels {
        app.preferences.location.focus = ModelFocus::List;
    }
    if let Some(r) = rows(app).get(row) {
        // Consistent two-step mouse contract across every Settings screen:
        // first click moves focus (chevron `›`) to the row; clicking an already
        // focused row activates it just like pressing Enter.
        let list_was_focused = !matches!(
            app.preferences.location.page,
            Page::Models | Page::SubAgentModels
        ) || prev_focus == ModelFocus::List;
        let already_focused = !prev_tabs && list_was_focused && app.preferences.location.row == row;
        app.preferences.location.row = row;
        if already_focused {
            open(app, r, d);
        }
    }
}

pub fn open(app: &mut App, row: &Row, d: &mut Driver) {
    match &row.kind {
        Kind::Fact => {}
        Kind::Navigate(page) => {
            let provider = if *page == Page::Models {
                match &app.preferences.location.page {
                    Page::Provider(n) => Some(n.clone()),
                    _ => None,
                }
            } else {
                None
            };
            app.preferences.navigate(page.clone());
            if let Some(name) = provider {
                app.preferences.location.provider = name;
            }
            settle(app);
        }
        Kind::Model { provider, id } => {
            if provider == app.provider() && id == app.model() {
                notice(
                    app,
                    "This model is already active. Press Alt+C to configure capabilities.",
                    Tone::Good,
                );
                return;
            }
            select_model(app, provider.clone(), id.clone(), false, d);
        }
        Kind::Edit(Field::ServiceZone(name)) => {
            // The zones are the account's, asked now — never a list left
            // over from another screen, or none at all.
            let api = ServiceState::of(app, name).api;
            let name = name.clone();
            ask_options(
                app,
                d,
                &name,
                &api,
                None,
                None,
                Field::ServiceZone(name.clone()),
            );
        }
        Kind::Edit(field) => {
            if let Field::Knob(ref k) = field {
                if let Some(choices) = knob_choices(app, k) {
                    if !choices.is_empty() {
                        let curr = if k == "effort" {
                            app.effort_choice(&choices)
                        } else if k == "thinking" {
                            if app.thinking() {
                                "on".to_string()
                            } else {
                                "off".to_string()
                            }
                        } else {
                            panels::value_of(&app.settings["settings"], k)
                        };
                        let at = choices
                            .iter()
                            .position(|c| c.eq_ignore_ascii_case(&curr))
                            .unwrap_or(0);
                        let next = (at + 1) % choices.len();
                        let val = if k == "thinking" {
                            if choices[next].eq_ignore_ascii_case("on") {
                                "true"
                            } else {
                                "false"
                            }
                        } else {
                            choices[next].as_str()
                        };
                        set_local_setting(app, k, val);
                        apply(app, k, val, d);
                        return;
                    }
                }
            }
            open_editor(app, field.clone(), row);
        }
        Kind::Refresh(name) => {
            let name = name.clone();
            trigger_refresh_catalog(app, d, &name);
        }
        Kind::Default(name) => {
            let is_already = provider_list(app)
                .iter()
                .find(|p| p["name"].as_str() == Some(name))
                .and_then(|p| p["default"].as_bool())
                .unwrap_or(false);
            if is_already {
                notice(
                    app,
                    &format!(
                        "{name} is already the fallback (used only when no valid last-used model exists)."
                    ),
                    Tone::Good,
                );
                return;
            }
            let name = name.clone();
            send(
                app,
                d,
                Operation::Registry(format!(
                    "{name} set as fallback for new sessions with no valid last-used model."
                )),
                "Saving fallback…",
                |id| Command::ProviderDefault { id, name },
            );
        }
        Kind::ConnectModel => connect_model(app, d),
        Kind::AddPreset(name) => {
            app.preferences.navigate(Page::Setup(name.clone()));
            let mut draft = ProviderDraft::model(name);
            let existing: Vec<String> = provider_list(app)
                .into_iter()
                .filter_map(|p| p["name"].as_str().map(String::from))
                .collect();
            if existing.iter().any(|n| n == &draft.name) {
                let mut n = 2usize;
                loop {
                    let candidate = format!("{name}-{n}");
                    if !existing.iter().any(|e| e == &candidate) {
                        draft.name = candidate;
                        break;
                    }
                    n += 1;
                }
            }
            app.preferences.setup = Some(draft);
            // The form is shown, never an editor over it (owner, 2026-10-23).
            focus_model_field(app);
        }
        Kind::AddService(id)
            if provider_list(app)
                .into_iter()
                .any(|p| p["name"].as_str() == Some(id)) =>
        {
            // Already a connection (for models): its page switches the
            // services on, with the key ring it already has.
            app.preferences.navigate(Page::Provider(id.clone()));
            settle(app);
        }
        Kind::AddService(id) => {
            let adapter = adapter_of(app, id).cloned().unwrap_or(Value::Null);
            app.preferences.navigate(Page::Setup(id.clone()));
            app.preferences.setup = Some(ProviderDraft {
                service: true,
                ..ProviderDraft::model(id)
            });
            // The form first, on what it still needs (owner, 2026-10-23).
            if adapter["base_url"].is_null() {
                focus(app, Field::SetupUrl);
            } else if adapter["key"] != "none" && adapter["keys"].as_u64().unwrap_or(0) == 0 {
                focus(app, Field::SetupKey);
            } else {
                settle(app);
            }
        }
        Kind::Connect => connect_service(app, d),
        Kind::RouteUse(name, svc, route) => {
            web_ui::select(app, d, *svc, Some(format!("{name}:{route}")));
        }
        Kind::WebSelect(svc, target) => {
            web_ui::select(app, d, *svc, target.clone());
        }
        Kind::RouteAdd(name, svc) => {
            if kept_routes(app, name, *svc).len() >= runeengine::settings::services::MAX_ROUTES {
                notice(
                    app,
                    &format!(
                        "{name} keeps at most {} routes for {}. Remove one first (Delete on its row).",
                        runeengine::settings::services::MAX_ROUTES,
                        service_name(*svc)
                    ),
                    Tone::Warning,
                );
                return;
            }
            app.preferences
                .navigate(Page::WebProviders { service: *svc });
            edit_now(
                app,
                Field::ServiceRouteText(name.clone(), *svc),
                "Route",
                "Type the provider route. Kept only after a real request succeeds.",
            );
        }
        Kind::ServiceOn(name, svc) => {
            let mut state = ServiceState::of(app, name);
            app.preferences
                .navigate(Page::WebProviders { service: *svc });
            if adapter_of(app, &state.api).is_some_and(|a| a["zone"].as_bool().unwrap_or(false))
                && state.zone.is_none()
            {
                let field = Field::ServiceZone(name.clone());
                ask_options(app, d, name, &state.api, None, None, field);
                return;
            }
            *state.uses(*svc) = Some(runeengine::proto::ServiceUse::default());
            let (name, svc) = (name.clone(), *svc);
            state.send(
                app,
                d,
                &format!("{} is on for {name}: its check passed.", service_title(svc)),
                "Checking with a real request…",
            );
        }
        Kind::ReloadClassifier => apply(app, "classifier.reload", "true", d),
        Kind::Sidebar => {
            let next = !app.sidebar;
            app.set_sidebar(next);
            notice(
                app,
                &format!("Conversation side panel {} (saved).", on_off(app.sidebar)),
                Tone::Good,
            );
        }
        Kind::UiScrollLines => {
            let curr = ui_scroll_lines_value(app);
            let next = if curr >= 30 { 1 } else { curr + 1 };
            set_ui_config_optimistic(app, "ui.scroll_lines", serde_json::json!(next));
            flush_deferred(app, d, true);
            notice(
                app,
                &format!("Wheel scroll lines: {next} (saved)."),
                Tone::Good,
            );
        }
        Kind::UiBool(cfg_key) => {
            let next = !ui_bool_value(app, cfg_key);
            set_ui_config_optimistic(app, cfg_key, Value::Bool(next));
            flush_deferred(app, d, true);
            notice(
                app,
                &format!("{} {} (saved).", row.label, on_off(next)),
                Tone::Good,
            );
        }
        Kind::Theme(next) => {
            if app.theme == *next {
                notice(app, "This theme is already active.", Tone::Good);
                return;
            }
            app.set_theme(*next);
            if app.theme == *next {
                notice(
                    app,
                    &format!("{} saved on this device.", next.label()),
                    Tone::Good,
                );
            } else {
                notice(
                    app,
                    "Could not save the theme. Check configuration access and try again.",
                    Tone::Error,
                );
            }
        }
        Kind::Shortcut(id) => {
            if let Some(def) = super::shortcuts::find(id) {
                app.preferences.shortcut_capture = Some(ShortcutCapture {
                    id: def.id.into(),
                    title: def.title.into(),
                    default_chord: def.default_chord.into(),
                    detected: None,
                    error: None,
                });
            }
        }
        Kind::ResetShortcuts => match super::shortcuts::reset_all() {
            Ok(()) => notice(app, "All shortcuts restored to defaults.", Tone::Good),
            Err(err) => notice(
                app,
                &format!("Could not reset shortcuts: {err}"),
                Tone::Error,
            ),
        },
        Kind::SubAgentToggle { provider, id } => {
            // Toggle stages on the page itself; Apply below the list commits.
            let mut pool = sub_agent_view_pool(app);
            if let Some(entry) = pool.iter_mut().find(|(p, m, _)| p == provider && m == id) {
                if entry.2 {
                    if let Some(worker) = active_sub_agent_using(app, provider, id) {
                        notice(
                            app,
                            &format!(
                                "Cannot disable {provider}:{id} while sub-agent `{worker}` is active."
                            ),
                            Tone::Warning,
                        );
                        return;
                    }
                }
                entry.2 = !entry.2;
                let now_on = entry.2;
                let (p, m) = (provider.clone(), id.clone());
                stage_sub_agent_pool(app, pool);
                notice(
                    app,
                    &format!(
                        "Pending {p}:{m} as {}. Select Apply to save.",
                        if now_on { "enabled" } else { "disabled" }
                    ),
                    Tone::Good,
                );
            }
        }
        Kind::SubAgentAdd { provider, id } => {
            let pool = sub_agent_view_pool(app);
            if let Some((_, _, enabled)) = pool
                .iter()
                .find(|(p, m, _)| p == provider && m == id)
                .cloned()
            {
                if let Some(worker) = active_sub_agent_using(app, provider, id) {
                    notice(
                        app,
                        &format!(
                            "Cannot remove {provider}:{id} while sub-agent `{worker}` is active."
                        ),
                        Tone::Warning,
                    );
                    return;
                }
                if enabled {
                    let mut next = pool;
                    next.retain(|(p, m, _)| !(p == provider && m == id));
                    stage_sub_agent_pool(app, next);
                    settle(app);
                    notice(
                        app,
                        &format!("Pending removal of {provider}:{id}. Select Apply to save."),
                        Tone::Good,
                    );
                } else {
                    change_sub_agent_membership(app, d, provider, id, false);
                    notice(
                        app,
                        &format!("Removed {provider}:{id} (updated immediately)."),
                        Tone::Good,
                    );
                }
            } else {
                change_sub_agent_membership(app, d, provider, id, true);
                notice(
                    app,
                    &format!(
                        "Added {provider}:{id} (disabled, available immediately). Enable it in ADDED MODELS and select Apply to save."
                    ),
                    Tone::Good,
                );
            }
        }
        Kind::SubAgentApply => apply_sub_agent_draft(app, d),
        Kind::SubAgentCancel => {
            let discarded = app.preferences.sub_agent_draft.take().is_some();
            app.preferences.back();
            settle(app);
            if discarded {
                notice(
                    app,
                    "Discarded pending sub-agent model changes.",
                    Tone::Good,
                );
            } else {
                notice(app, "No pending sub-agent model changes.", Tone::Good);
            }
        }
    }
}

fn trigger_refresh_catalog(app: &mut App, d: &mut Driver, name: &str) {
    if let Some((_, active)) = &app.preferences.catalogue_pending {
        let active = active.clone();
        notice(
            app,
            &format!("• Catalog refresh for {active} is already running. Wait until it finishes."),
            Tone::Busy,
        );
        return;
    }
    if app.preferences.pending.is_some() {
        notice(
            app,
            "• Another operation is still running. Wait until it finishes.",
            Tone::Busy,
        );
        return;
    }
    let name_owned = name.to_string();
    let msg = format!("Refreshing {name_owned} model catalog…");
    send(
        app,
        d,
        Operation::Catalogue(name_owned.clone()),
        &msg,
        |id| Command::ProviderModels {
            id,
            name: name_owned,
        },
    );
    if let Some(tok) = app.preferences.pending {
        app.preferences.catalogue_pending = Some((tok, name.to_string()));
    }
}

fn trigger_enter_model_id(app: &mut App, name: &str) {
    if app.preferences.editor.is_some() || app.preferences.shortcut_capture.is_some() {
        notice(
            app,
            "• Close the active input before entering another model ID.",
            Tone::Busy,
        );
        return;
    }
    if app.preferences.pending.is_some() {
        notice(
            app,
            "• Wait for the current operation to finish before entering a model ID.",
            Tone::Busy,
        );
        return;
    }
    let row = Row::new(
        Kind::Edit(Field::Model),
        "Enter model ID…",
        format!("via {name}"),
    )
    .help("Enter an exact custom model ID for this provider.");
    open_editor(app, Field::Model, &row);
}

fn next_editor_id() -> u64 {
    static NEXT_EDITOR_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT_EDITOR_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The value the model reasoning editor opens on: what the person set, else
/// what the evidence says — the levels the catalogue publishes, or what a new
/// session would start with when only On/Off is offered. The save path reads
/// the same function, so "submitted exactly as the evidence showed it" can be
/// told apart from a real choice (owner, 2026-11-09: an untouched Enter never
/// writes an Off the catalogue never stated).
fn model_reasoning_default(
    info: &runeengine::settings::providers::ModelInfo,
    api: &str,
) -> Option<String> {
    let choices = info.reasoning_choices(api);
    if choices.is_empty() {
        return None;
    }
    Some(if choices.iter().any(|c| c != "off" && c != "on") {
        info.reasoning_options
            .clone()
            .unwrap_or_else(|| {
                if info.thinking_required {
                    choices.clone()
                } else {
                    // The published levels fill the checklist; Off stays
                    // available but is not pre-ticked, exactly as the
                    // catalogue said it.
                    choices
                        .iter()
                        .filter(|c| c.as_str() != "off")
                        .cloned()
                        .collect()
                }
            })
            .into_iter()
            .filter(|c| choices.contains(c))
            .collect::<Vec<_>>()
            .join(", ")
    } else if info.reasoning_options.is_none() {
        if info.starts_thinking(api) {
            "on".into()
        } else {
            "off".into()
        }
    } else if info.thinking_required || info.reasoning_enabled.unwrap_or(false) {
        "on".into()
    } else {
        "off".into()
    })
}

/// The value the model modalities editor opens on: what the endpoint
/// published, else the text default. What the person stored is what the model
/// carries — the editor shows it back.
fn model_modalities_default(info: &runeengine::settings::providers::ModelInfo) -> String {
    if info.modalities.is_empty() {
        "text".into()
    } else {
        info.modalities.join(", ")
    }
}

fn open_editor(app: &mut App, field: Field, row: &Row) {
    // No key can be added or removed while the store cannot be opened: say
    // why before anything is typed (owner, 2026-10-16).
    if matches!(
        field,
        Field::Key(_)
            | Field::KeyValue { .. }
            | Field::RemoveKey(..)
            | Field::SetupKey
            | Field::SetupKeyName
    ) {
        if let Some(note) = credentials_unavailable(app).map(String::from) {
            notice(app, &note, Tone::Error);
            return;
        }
    }
    let is_model_cfg = matches!(
        field,
        Field::ModelContext { .. }
            | Field::ModelMaxOutput { .. }
            | Field::ModelInputPrice { .. }
            | Field::ModelOutputPrice { .. }
            | Field::ModelCachedPrice { .. }
            | Field::ModelExtraRate { .. }
            | Field::ModelTierThreshold { .. }
            | Field::ModelTierInput { .. }
            | Field::ModelTierOutput { .. }
            | Field::ModelBusyInput { .. }
            | Field::ModelBusyOutput { .. }
            | Field::ModelReasoning { .. }
            | Field::ModelCustomReasoning { .. }
            | Field::ModelCustomReasoningNew { .. }
            | Field::ModelModalities { .. }
    );
    if !is_model_cfg && app.preferences.pending.is_some() {
        notice(
            app,
            "Wait for the current operation to finish before editing.",
            Tone::Busy,
        );
        return;
    }
    let mut choices = Vec::new();
    let mut clearable = false;
    let text = match &field {
        Field::Global(key) => {
            clearable = true;
            let value = key
                .split('.')
                .fold(&app.settings["configuration"], |v, k| &v[k]);
            let is_bool_field = runeengine::settings::configuration::FIELDS.iter().any(|f| {
                f.key == key && matches!(f.kind, runeengine::settings::configuration::Kind::Bool)
            });
            if key.ends_with(".thinking") {
                let role = key.split('.').next().unwrap_or("");
                choices = aux_thinking_choices(app, role);
                if choices.is_empty() {
                    notice(
                        app,
                        "Reasoning is not supported by this auxiliary model.",
                        Tone::Good,
                    );
                    return;
                }
            } else if value.is_boolean() || is_bool_field {
                choices = vec!["true".into(), "false".into()];
            } else if key.ends_with(".excluded_tools") || key.ends_with(".context_tools") {
                choices = runeengine::tools::Registry::default()
                    .names()
                    .into_iter()
                    .map(String::from)
                    .collect();
            }
            if key.ends_with(".thinking") {
                let role = key.split('.').next().unwrap_or("");
                aux_thinking_current(app, role, value, &choices)
            } else if value.is_null() {
                if is_bool_field {
                    runeengine::settings::configuration::FIELDS
                        .iter()
                        .find(|f| f.key == key)
                        .map(|f| f.default.trim_matches('"'))
                        .unwrap_or("true")
                        .to_string()
                } else {
                    String::new()
                }
            } else if key.ends_with(".excluded_tools") || key.ends_with(".context_tools") {
                if let Some(arr) = value.as_array() {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                } else {
                    value.to_string()
                }
            } else if key.ends_with(".model") && value.is_object() {
                if let (Some(p), Some(id)) = (
                    value.get("provider").and_then(Value::as_str),
                    value.get("id").and_then(Value::as_str),
                ) {
                    format!("{p}:{id}")
                } else {
                    format!(
                        "{{ provider = {}, id = {} }}",
                        value["provider"], value["id"]
                    )
                }
            } else if let Some(s) = value.as_str() {
                s.into()
            } else if value.is_object() {
                format!(
                    "{{ provider = {}, id = {} }}",
                    value["provider"], value["id"]
                )
            } else {
                value.to_string()
            }
        }
        Field::Knob(key) => {
            clearable = runeengine::settings::ModelSettings::clearable(key);
            if let Some(k) = app.settings["knobs"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|k| k["key"].as_str() == Some(key))
            {
                choices = if k["kind"] == "bool" {
                    vec!["on".into(), "off".into()]
                } else {
                    k["choices"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                };
            }
            if app.settings["settings"][key].is_null() {
                String::new()
            } else {
                panels::value_of(&app.settings["settings"], key)
            }
        }
        Field::Model => String::new(),
        Field::Timeout(name) => {
            clearable = true;
            provider_list(app)
                .into_iter()
                .find(|p| p["name"].as_str() == Some(name))
                .and_then(|p| p["timeout"].as_u64())
                .map(|n| n.to_string())
                .unwrap_or_default()
        }
        Field::SetupName => app
            .preferences
            .setup
            .as_ref()
            .map(|p| p.name.clone())
            .unwrap_or_default(),
        Field::SetupKeyName => app
            .preferences
            .setup
            .as_ref()
            .map(|p| p.key_name.clone())
            .unwrap_or_else(|| "Primary".into()),
        Field::SetupFormat => {
            choices = FORMAT_CHOICES.iter().map(|c| (*c).to_string()).collect();
            let current = app
                .preferences
                .setup
                .as_ref()
                .map(|p| p.format.clone())
                .unwrap_or_else(|| "openai".into());
            FORMAT_CHOICES
                .iter()
                .find(|c| format_key(c) == current)
                .map(|c| (*c).to_string())
                .unwrap_or_else(|| FORMAT_CHOICES[0].to_string())
        }
        Field::SetupKey => app
            .preferences
            .setup
            .as_ref()
            .map(|p| p.key.clone())
            .unwrap_or_default(),
        Field::RemoveKey(..) => String::new(),
        Field::RenameKey(name, position) => app.providers["providers"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|p| p["name"].as_str() == Some(name))
            .and_then(|p| p["keys_list"].as_array())
            .and_then(|list| {
                list.iter()
                    .find(|k| k["position"].as_u64() == Some(*position as u64))
                    .and_then(|k| k["name"].as_str())
                    .map(String::from)
            })
            .unwrap_or_default(),
        Field::Key(_) | Field::KeyValue { .. } => String::new(),
        Field::NewCredentialStore => String::new(),
        Field::RemoveService(_) => String::new(),
        Field::BaseUrl(name) => {
            clearable = true;
            provider_list(app)
                .into_iter()
                .find(|p| p["name"].as_str() == Some(name))
                .and_then(|p| p["base_url"].as_str())
                .unwrap_or("")
                .to_string()
        }
        Field::ServiceUrl(name, svc) => {
            clearable = true;
            service_of(app, name)
                .and_then(|s| {
                    s[match svc {
                        Service::Search => "base_url",
                        Service::Fetch => "fetch_url",
                    }]
                    .as_str()
                })
                .unwrap_or("")
                .to_string()
        }
        Field::ServiceZone(name) => {
            choices = offered(app, &field);
            if choices.is_empty() {
                notice(app, "This account lists no SERP zone. Create one in the vendor's dashboard, then try again.", Tone::Warning);
                return;
            }
            service_of(app, name)
                .and_then(|s| s["zone"].as_str())
                .unwrap_or("")
                .into()
        }
        Field::ServiceRouteText(..) => String::new(),
        Field::SetupUrl => app
            .preferences
            .setup
            .as_ref()
            .map(|d| d.url.clone())
            .unwrap_or_default(),
        Field::ModelContext { provider, model } => {
            clearable = true;
            let info = app.lookup_model_info(provider, model);
            info.and_then(|m| m.context)
                .map(|n| n.to_string())
                .unwrap_or_default()
        }
        Field::ModelMaxOutput { provider, model } => {
            clearable = true;
            let info = app.lookup_model_info(provider, model);
            info.and_then(|m| m.max_output)
                .map(|n| n.to_string())
                .unwrap_or_default()
        }
        Field::ModelInputPrice { provider, model } => {
            clearable = false;
            let info = app.lookup_model_info(provider, model);
            info.and_then(|m| m.price)
                .map(|p| p.input.to_string())
                .unwrap_or_default()
        }
        Field::ModelOutputPrice { provider, model } => {
            clearable = false;
            let info = app.lookup_model_info(provider, model);
            info.and_then(|m| m.price)
                .map(|p| p.output.to_string())
                .unwrap_or_default()
        }
        Field::ModelExtraRate {
            provider,
            model,
            key,
        } => app
            .lookup_model_info(provider, model)
            .and_then(|m| m.price)
            .and_then(|p| serde_json::to_value(p).ok())
            .and_then(|v| v.get(*key).and_then(Value::as_f64))
            .map(|n| n.to_string())
            .unwrap_or_default(),
        Field::ModelCachedPrice { provider, model } => {
            clearable = true;
            let info = app.lookup_model_info(provider, model);
            info.and_then(|m| m.price)
                .map(|p| p.cached.to_string())
                .unwrap_or_default()
        }
        Field::ModelTierThreshold { provider, model } => {
            clearable = true;
            let info = app.lookup_model_info(provider, model);
            info.and_then(|m| m.price)
                .and_then(|p| p.tier_context_threshold)
                .map(|n| n.to_string())
                .unwrap_or_default()
        }
        Field::ModelTierInput { provider, model } => {
            clearable = true;
            let info = app.lookup_model_info(provider, model);
            info.and_then(|m| m.price)
                .and_then(|p| p.tier_input)
                .map(|n| n.to_string())
                .unwrap_or_default()
        }
        Field::ModelTierOutput { provider, model } => {
            clearable = true;
            let info = app.lookup_model_info(provider, model);
            info.and_then(|m| m.price)
                .and_then(|p| p.tier_output)
                .map(|n| n.to_string())
                .unwrap_or_default()
        }
        Field::ModelBusyInput { provider, model } => {
            clearable = true;
            let info = app.lookup_model_info(provider, model);
            info.and_then(|m| m.price)
                .and_then(|p| p.busy_input)
                .map(|n| n.to_string())
                .unwrap_or_default()
        }
        Field::ModelBusyOutput { provider, model } => {
            clearable = true;
            let info = app.lookup_model_info(provider, model);
            info.and_then(|m| m.price)
                .and_then(|p| p.busy_output)
                .map(|n| n.to_string())
                .unwrap_or_default()
        }
        Field::ModelReasoning { provider, model } => {
            clearable = false;
            let Some(m) = app.lookup_model_info(provider, model) else {
                notice(app, "Model metadata unavailable.", Tone::Warning);
                return;
            };
            if m.has_custom_reasoning() {
                notice(
                    app,
                    "Custom Reasoning is active. Clear Custom Reasoning first to use provider Reasoning.",
                    Tone::Good,
                );
                return;
            }
            let api = provider_api(app, provider);
            choices = m.provider_reasoning_choices(api);
            if choices.is_empty() {
                notice(
                    app,
                    "Provider did not report reasoning controls for this model. Use Custom Reasoning below to override.",
                    Tone::Good,
                );
                return;
            }
            model_reasoning_default(&m, api).unwrap_or_default()
        }
        Field::ModelCustomReasoning { provider, model } => {
            clearable = true;
            let Some(m) = app.lookup_model_info(provider, model) else {
                notice(app, "Model metadata unavailable.", Tone::Warning);
                return;
            };
            choices = runeengine::settings::providers::CUSTOM_REASONING_PRESETS
                .iter()
                .map(|s| s.to_string())
                .collect();
            let mut checked_items = Vec::new();
            if let Some(existing) = m.custom_reasoning.as_ref() {
                for item in existing {
                    if !choices.iter().any(|c| c.eq_ignore_ascii_case(item)) {
                        choices.push(item.clone());
                    }
                    checked_items.push(item.clone());
                }
            }
            choices.push("+ Add new...".to_string());
            checked_items.join(", ")
        }
        Field::ModelCustomReasoningNew { .. } => {
            clearable = true;
            String::new()
        }
        Field::ModelModalities { provider, model } => {
            clearable = false;
            let Some(m) = app.lookup_model_info(provider, model) else {
                notice(app, "Model metadata unavailable.", Tone::Warning);
                return;
            };
            choices = runeengine::settings::providers::INPUT_MODALITIES
                .iter()
                .map(|s| s.to_string())
                .collect();
            model_modalities_default(&m)
        }
    };
    let editor_id = next_editor_id();
    let confirmation = field.confirms();
    let help = match &field {
        Field::Key(_) => {
            "Enter a memorable name for this key (e.g. Personal, Work, Testing) ↵".into()
        }
        Field::KeyValue { .. } => {
            "Enter the API secret key (stored encrypted in ~/.rune/secrets.vault) ↵".into()
        }
        Field::RemoveKey(..) => {
            "Select 'Remove key' and press Enter to confirm. Esc keeps this key.".into()
        }
        _ => row.help.clone(),
    };
    let is_multi = matches!(&field, Field::Global(k) if (k.ends_with(".excluded_tools") || k.ends_with(".context_tools")))
        || matches!(
            &field,
            Field::ModelModalities { .. } | Field::ModelCustomReasoning { .. }
        )
        || matches!(&field, Field::ModelReasoning { .. })
            && choices.iter().any(|c| c != "off" && c != "on");
    let has_choices = !choices.is_empty();
    let initial_cursor = if has_choices {
        if is_multi {
            choices
                .iter()
                .position(|c| text.split(',').any(|s| s.trim() == c))
                .unwrap_or(0)
        } else {
            choices.iter().position(|c| c == &text).unwrap_or(0)
        }
    } else {
        text.len()
    };
    app.preferences.editor = Some(Editor {
        id: editor_id,
        title: match &field {
            Field::SetupName => "Connection name".into(),
            Field::SetupFormat => "API format / Custom provider".into(),
            Field::SetupKeyName => format!(
                "Key name / {}",
                app.preferences
                    .setup
                    .as_ref()
                    .map(|p| p.preset.as_str())
                    .unwrap_or("provider")
            ),
            Field::SetupKey => {
                let (preset, key_name) = app
                    .preferences
                    .setup
                    .as_ref()
                    .map(|p| (p.preset.clone(), p.key_name.clone()))
                    .unwrap_or_else(|| ("provider".into(), String::new()));
                if key_name.is_empty() {
                    format!("API key / {preset}")
                } else {
                    format!("API key / {preset} ({key_name})")
                }
            }
            Field::Key(name) => format!("Key name / {name}"),
            Field::KeyValue { name, key_name } => format!("API key / {name} ({key_name})"),
            Field::Timeout(name) => format!("Request timeout / {name}"),
            Field::RemoveKey(name, _) => format!("Remove {} from {name}?", row.label),
            Field::RenameKey(name, _) => format!("Rename key / {name}"),
            Field::RemoveService(name) => format!("Remove {name}? Its keys stay."),
            Field::NewCredentialStore => {
                "Set the old credential store aside and start a new one? Every key is added again."
                    .into()
            }
            Field::BaseUrl(name) => format!("Base URL / {name}"),
            Field::ServiceUrl(name, Service::Search) => format!("Address / {name}"),
            Field::ServiceUrl(name, Service::Fetch) => format!("Fetch URL / {name}"),
            // Opened only from the service's own page, whose path names the
            // connection already.
            Field::ServiceRouteText(_, svc) => {
                format!("Add a {} route", service_name(*svc))
            }
            Field::ServiceZone(name) => format!("SERP zone / {name}"),
            Field::SetupUrl => format!(
                "Base URL / {}",
                app.preferences
                    .setup
                    .as_ref()
                    .map(|p| p.preset.as_str())
                    .unwrap_or("account")
            ),
            Field::ModelContext { model, .. } => format!("{model} / Context window limit"),
            Field::ModelMaxOutput { model, .. } => format!("{model} / Max output tokens"),
            Field::ModelInputPrice { model, .. } => format!("{model} / Input price"),
            Field::ModelOutputPrice { model, .. } => format!("{model} / Output price"),
            Field::ModelExtraRate { model, key, .. } => format!(
                "{model} / {}",
                match *key {
                    "cache_write" => "Cache write price ($/M tokens)",
                    "cache_write_5m" => "5-minute cache write price ($/M tokens)",
                    "cache_write_1h" => "1-hour cache write price ($/M tokens)",
                    "busy_start_utc_hour" => "Peak start hour (UTC)",
                    _ => "Peak end hour (UTC)",
                }
            ),
            Field::ModelCachedPrice { model, .. } => format!("{model} / Cached read price"),
            Field::ModelTierThreshold { model, .. } => format!("{model} / Context tier threshold"),
            Field::ModelTierInput { model, .. } => format!("{model} / Tier input price"),
            Field::ModelTierOutput { model, .. } => format!("{model} / Tier output price"),
            Field::ModelBusyInput { model, .. } => format!("{model} / Peak hours input price"),
            Field::ModelBusyOutput { model, .. } => format!("{model} / Peak hours output price"),
            Field::ModelReasoning { model, .. } => format!("{model} / Reasoning"),
            Field::ModelCustomReasoning { model, .. } => format!("{model} / Custom Reasoning"),
            Field::ModelCustomReasoningNew { model, .. } => {
                format!("{model} / Add custom reasoning")
            }
            Field::ModelModalities { model, .. } => format!("{model} / Modalities"),
            _ => row.label.clone(),
        },
        field,
        help,
        cursor: initial_cursor,
        editing: super::editing::State::default(),
        text,
        choices,
        clearable,
        button: if confirmation {
            1
        } else if has_choices {
            CHOICES_FOCUS
        } else {
            0
        },
        confirm_apply_at: None,
    });
    app.preferences.notice = None;
}

fn check_aux_confirmation(app: &mut App) -> bool {
    let Some(e) = app.preferences.editor.as_mut() else {
        return false;
    };
    if !e.is_aux() {
        return true;
    }
    if e.is_confirming_apply() {
        e.confirm_apply_at = None;
        true
    } else {
        e.confirm_apply_at = Some(std::time::Instant::now());
        false
    }
}

fn save_editor(app: &mut App, d: &mut Driver) {
    let Some(e) = &app.preferences.editor else {
        return;
    };
    let field = e.field.clone();
    let text = e.text.trim().to_string();

    let is_model_cfg = matches!(
        field,
        Field::ModelContext { .. }
            | Field::ModelMaxOutput { .. }
            | Field::ModelInputPrice { .. }
            | Field::ModelOutputPrice { .. }
            | Field::ModelCachedPrice { .. }
            | Field::ModelExtraRate { .. }
            | Field::ModelTierThreshold { .. }
            | Field::ModelTierInput { .. }
            | Field::ModelTierOutput { .. }
            | Field::ModelBusyInput { .. }
            | Field::ModelBusyOutput { .. }
            | Field::ModelReasoning { .. }
            | Field::ModelCustomReasoning { .. }
            | Field::ModelCustomReasoningNew { .. }
            | Field::ModelModalities { .. }
    );
    if !is_model_cfg && app.preferences.pending.is_some() {
        return;
    }

    if e.is_aux() {
        if let Field::Global(ref key) = field {
            if key.ends_with(".max_output_tokens") {
                let trimmed = text.trim();
                if !trimmed.is_empty()
                    && !trimmed.eq_ignore_ascii_case("null")
                    && !trimmed.eq_ignore_ascii_case("auto")
                    && !trimmed.eq_ignore_ascii_case("inherit")
                {
                    let role = key.split('.').next().unwrap_or("");
                    let (_, m_id, max_out, _) = aux_model_spec(app, role);
                    match trimmed.parse::<u64>() {
                        Ok(v) if v >= 1 => {
                            if let Some(ceiling) = max_out {
                                if v > ceiling {
                                    notice(
                                        app,
                                        &format!("{key} cannot exceed {m_id} max output of {ceiling} tokens (from API catalog)."),
                                        Tone::Warning,
                                    );
                                    return;
                                }
                            }
                        }
                        _ => {
                            notice(
                                app,
                                &format!("{key} must be an integer >= 1 or 'auto'."),
                                Tone::Warning,
                            );
                            return;
                        }
                    }
                }
            } else if key == "compact.fallback_context_tokens" {
                let trimmed = text.trim();
                if !trimmed.is_empty()
                    && !trimmed.eq_ignore_ascii_case("null")
                    && !trimmed.eq_ignore_ascii_case("auto")
                    && !trimmed.eq_ignore_ascii_case("inherit")
                {
                    let (_, m_id, _, ctx) = aux_model_spec(app, "compact");
                    match trimmed.parse::<u64>() {
                        Ok(v) if v >= 100 => {
                            if let Some(window) = ctx {
                                if v > window {
                                    notice(
                                        app,
                                        &format!("{key} cannot exceed {m_id} context window of {} tokens (from API catalog).", thousands(window)),
                                        Tone::Warning,
                                    );
                                    return;
                                }
                            }
                        }
                        _ => {
                            notice(
                                app,
                                &format!("{key} must be an integer >= 100 or 'auto'."),
                                Tone::Warning,
                            );
                            return;
                        }
                    }
                }
            } else if let Some(f) = runeengine::settings::configuration::FIELDS
                .iter()
                .find(|f| f.key == key)
            {
                match f.kind {
                    runeengine::settings::configuration::Kind::Count(lo, hi) => {
                        let trimmed = text.trim();
                        if !trimmed.is_empty()
                            && !trimmed.eq_ignore_ascii_case("null")
                            && !trimmed.eq_ignore_ascii_case("auto")
                            && !trimmed.eq_ignore_ascii_case("inherit")
                        {
                            let parsed: std::result::Result<u64, _> = trimmed.parse();
                            match parsed {
                                Ok(v) if v >= lo && v <= hi => {}
                                _ => {
                                    notice(
                                        app,
                                        &format!("{key} must be an integer between {lo} and {hi} or 'auto'."),
                                        Tone::Warning,
                                    );
                                    return;
                                }
                            }
                        }
                    }
                    runeengine::settings::configuration::Kind::Duration => {
                        let trimmed = text.trim();
                        if !trimmed.is_empty()
                            && !trimmed.eq_ignore_ascii_case("null")
                            && !trimmed.eq_ignore_ascii_case("auto")
                            && !trimmed.eq_ignore_ascii_case("inherit")
                        {
                            if let Err(error) =
                                runeengine::settings::configuration::Configuration::parse_value(
                                    key, trimmed,
                                )
                            {
                                notice(app, &error.to_string(), Tone::Warning);
                                return;
                            }
                        }
                    }
                    runeengine::settings::configuration::Kind::Size => {
                        let trimmed = text.trim();
                        if !trimmed.is_empty()
                            && !trimmed.eq_ignore_ascii_case("null")
                            && !trimmed.eq_ignore_ascii_case("auto")
                            && !trimmed.eq_ignore_ascii_case("inherit")
                        {
                            let max = if key == "classifier.max_evidence_size" {
                                64 * 1024 * 1024
                            } else if key == "classifier.max_policy_size" {
                                16 * 1024 * 1024
                            } else {
                                1024 * 1024 * 1024
                            };
                            match runeengine::settings::configuration::parse_size_sum(trimmed) {
                                Some(b) if b > 0 && b <= max => {}
                                Some(_) => {
                                    notice(
                                        app,
                                        &format!("{key} cannot exceed {}MiB.", max / (1024 * 1024)),
                                        Tone::Warning,
                                    );
                                    return;
                                }
                                None => {
                                    notice(
                                        app,
                                        &format!(
                                            "{key} must be a valid size (e.g. 128KiB, 16MiB)."
                                        ),
                                        Tone::Warning,
                                    );
                                    return;
                                }
                            }
                        }
                    }
                    runeengine::settings::configuration::Kind::Model => {
                        let trimmed = text.trim();
                        if !trimmed.is_empty()
                            && !trimmed.eq_ignore_ascii_case("null")
                            && !trimmed.eq_ignore_ascii_case("inherit")
                            && !trimmed.eq_ignore_ascii_case("default")
                            && !trimmed.eq_ignore_ascii_case("auto")
                            && !trimmed.eq_ignore_ascii_case("none")
                            && !trimmed.starts_with('{')
                        {
                            if let Some((p, m)) =
                                trimmed.split_once(':').or_else(|| trimmed.split_once('/'))
                            {
                                if p.trim().is_empty() || m.trim().is_empty() {
                                    notice(
                                        app,
                                        "Model must specify both provider and model ID (e.g. openai:gpt-4o).",
                                        Tone::Warning,
                                    );
                                    return;
                                }
                            } else {
                                notice(
                                    app,
                                    "Model must be in '{provider}:{modelID}' format.",
                                    Tone::Warning,
                                );
                                return;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    match field {
        Field::Knob(ref key) if key == "max_output" => {
            let trimmed = text.trim();
            if trimmed.is_empty()
                || trimmed.eq_ignore_ascii_case("auto")
                || trimmed.eq_ignore_ascii_case("null")
                || trimmed.eq_ignore_ascii_case("default")
            {
                apply(app, key, "", d);
            } else {
                let ceiling = app.settings["models"]
                    .as_array()
                    .and_then(|arr| {
                        arr.iter()
                            .find(|m| m["id"].as_str() == Some(app.model()))
                            .and_then(|m| m["max_output"].as_u64())
                    })
                    .or_else(|| app.settings["max_output_ceiling"].as_u64());
                match trimmed.parse::<u64>() {
                    Ok(v) if v >= 1 => {
                        if let Some(c) = ceiling {
                            if v > c {
                                notice(
                                    app,
                                    &format!("max_output cannot exceed {} max output of {c} tokens (from API catalog).", app.model()),
                                    Tone::Warning,
                                );
                                return;
                            }
                        }
                        apply(app, key, &v.to_string(), d);
                    }
                    _ => {
                        notice(
                            app,
                            "max_output must be an integer >= 1 or 'auto'.",
                            Tone::Warning,
                        );
                    }
                }
            }
        }
        Field::Knob(key) => apply(app, &key, &text, d),
        Field::Global(key) => {
            let trimmed = text.trim();
            let field_def = runeengine::settings::configuration::FIELDS
                .iter()
                .find(|f| f.key == key);
            let field_kind = field_def.map(|f| f.kind);

            if key.ends_with(".thinking") {
                let val = if trimmed.is_empty()
                    || trimmed.eq_ignore_ascii_case("null")
                    || trimmed.eq_ignore_ascii_case("auto")
                    || trimmed.eq_ignore_ascii_case("inherit")
                {
                    String::new()
                } else {
                    aux_thinking_storage_value(trimmed)
                };
                apply(app, &format!("config.{key}"), &val, d);
                return;
            }

            let val = if trimmed.eq_ignore_ascii_case("auto")
                || trimmed.eq_ignore_ascii_case("null")
                || trimmed.eq_ignore_ascii_case("inherit")
                || trimmed.is_empty()
            {
                "null".to_string()
            } else if matches!(
                field_kind,
                Some(runeengine::settings::configuration::Kind::Bool)
            ) || trimmed == "true"
                || trimmed == "false"
            {
                if trimmed == "true" || trimmed == "false" {
                    trimmed.to_string()
                } else if trimmed == "on" {
                    "true".to_string()
                } else if trimmed == "off" {
                    "false".to_string()
                } else {
                    notice(app, &format!("{key} must be true or false."), Tone::Warning);
                    return;
                }
            } else if key.ends_with(".excluded_tools") || key.ends_with(".context_tools") {
                if trimmed == "[]" {
                    "[]".to_string()
                } else if trimmed.starts_with('[') {
                    trimmed.to_string()
                } else {
                    let items: Vec<String> = trimmed
                        .split(',')
                        .map(|s| s.trim().trim_matches('"').trim_matches('\''))
                        .filter(|s| !s.is_empty())
                        .map(|s| format!("\"{s}\""))
                        .collect();
                    format!("[{}]", items.join(", "))
                }
            } else if matches!(
                field_kind,
                Some(runeengine::settings::configuration::Kind::Duration)
            ) || (field_kind.is_none() && key.ends_with(".timeout"))
            {
                match runeengine::settings::configuration::Configuration::parse_value(&key, trimmed)
                {
                    Ok(value) => value.to_string(),
                    Err(error) => {
                        notice(app, &error.to_string(), Tone::Warning);
                        return;
                    }
                }
            } else if let Some(runeengine::settings::configuration::Kind::Count(min, max)) =
                field_kind
            {
                match trimmed.parse::<u64>() {
                    Ok(n) if (min..=max).contains(&n) => n.to_string(),
                    _ => {
                        notice(
                            app,
                            &format!("{key} must be an integer between {min} and {max}."),
                            Tone::Warning,
                        );
                        return;
                    }
                }
            } else if matches!(
                field_kind,
                Some(runeengine::settings::configuration::Kind::Size)
            ) || key.ends_with("_size")
            {
                if let Some(bytes) = runeengine::settings::configuration::parse_size_sum(trimmed) {
                    if bytes % (1024 * 1024) == 0 && bytes > 0 {
                        format!("\"{}MiB\"", bytes / (1024 * 1024))
                    } else if bytes % 1024 == 0 && bytes > 0 {
                        format!("\"{}KiB\"", bytes / 1024)
                    } else {
                        format!("\"{}B\"", bytes)
                    }
                } else {
                    "null".to_string()
                }
            } else {
                trimmed.to_string()
            };
            apply(app, &format!("config.{key}"), &val, d)
        }
        Field::Model => {
            let provider = if model_provider(app) == "all" {
                app.provider().to_string()
            } else {
                model_provider(app).to_string()
            };
            select_model(app, provider, text, true, d);
        }
        Field::Key(name) => {
            let key_name = text.trim().to_string();
            if key_name.is_empty() {
                notice(app, "Key name cannot be empty.", Tone::Warning);
                return;
            }
            let key_id = next_editor_id();
            app.preferences.editor = Some(Editor {
                id: key_id,
                title: format!("API key / {name} ({key_name})"),
                field: Field::KeyValue { name, key_name },
                help:
                    "Enter the API key secret string (stored encrypted in ~/.rune/secrets.vault) ↵"
                        .into(),
                cursor: 0,
                editing: super::editing::State::default(),
                text: String::new(),
                choices: Vec::new(),
                clearable: false,
                button: 0,
                confirm_apply_at: None,
            });
            app.preferences.notice = None;
        }
        Field::KeyValue { name, key_name } => {
            let key = text.trim().to_string();
            if key.is_empty() {
                notice(app, "API key secret cannot be empty.", Tone::Warning);
                return;
            }
            send(
                app,
                d,
                Operation::Registry("API key added. Test the connection to verify it.".into()),
                "Saving API key…",
                |id| Command::ProviderKey {
                    id,
                    name,
                    key_name: Some(key_name),
                    key,
                },
            );
        }
        Field::Timeout(name) => {
            let seconds = if text.is_empty() {
                None
            } else if let Some(ms) = runeengine::settings::configuration::parse_duration_sum(&text)
            {
                let secs = (ms / 1000).max(1);
                if !(5..=3600).contains(&secs) {
                    notice(
                        app,
                        "Request timeout must be from 5 to 3600 seconds.",
                        Tone::Warning,
                    );
                    return;
                }
                Some(secs)
            } else {
                notice(
                    app,
                    "Request timeout must be a valid duration (e.g. 30s, 3m).",
                    Tone::Warning,
                );
                return;
            };
            send(
                app,
                d,
                Operation::Registry("Request timeout updated.".into()),
                "Saving timeout…",
                |id| Command::ProviderTimeout { id, name, seconds },
            );
        }
        Field::RemoveKey(name, position) => {
            app.preferences.editor = None;
            send(
                app,
                d,
                Operation::Registry("API key removed.".into()),
                "Removing API key…",
                |id| Command::ProviderDropKey { id, name, position },
            );
        }
        Field::RenameKey(name, position) => {
            let key_name = text.trim().to_string();
            if key_name.is_empty() {
                notice(app, "A key name cannot be empty.", Tone::Warning);
                return;
            }
            app.preferences.editor = None;
            send(
                app,
                d,
                Operation::Registry("Key renamed.".into()),
                "Renaming key...",
                |id| Command::ProviderRenameKey {
                    id,
                    name,
                    position,
                    key_name,
                },
            );
        }
        Field::NewCredentialStore => {
            send(
                app,
                d,
                Operation::Registry(
                    "New credential store started; the old one is kept in the backups folder. Add keys again.".into(),
                ),
                "Setting the old credential store aside…",
                |id| Command::CredentialsNew { id },
            );
        }
        Field::BaseUrl(name) => {
            let base_url = (!text.is_empty()).then(|| text.clone());
            send(
                app,
                d,
                Operation::Service(format!(
                    "{name}: address saved after a request there succeeded."
                )),
                "Checking the new address…",
                |id| Command::ProviderBaseUrl { id, name, base_url },
            );
        }
        Field::ServiceUrl(name, svc) => {
            let mut state = ServiceState::of(app, &name);
            let chosen = (!text.is_empty()).then(|| text.clone());
            match svc {
                Service::Search => state.base_url = chosen,
                Service::Fetch => state.fetch_url = chosen,
            }
            send(
                app,
                d,
                Operation::Service(format!("{name}: account address saved.")),
                "Saving account address…",
                |id| Command::ServiceAccount {
                    id,
                    name,
                    api: Some(state.api),
                    base_url: state.base_url,
                    fetch_url: state.fetch_url,
                    key_name: None,
                    key: None,
                },
            );
        }
        Field::ServiceRouteText(name, svc) => {
            let mut state = ServiceState::of(app, &name);
            // Kept in the spelling the gateway's doors take, as the engine
            // keeps it: `exa/search` copied from its list is `exa`.
            let Some(route) =
                runeengine::web::adapter(&state.api).and_then(|a| a.route(svc, &text))
            else {
                notice(app, "A route cannot be empty.", Tone::Warning);
                return;
            };
            if state.kept(svc).contains(&route) {
                notice(
                    app,
                    &format!("{route} is already kept for {}.", service_name(svc)),
                    Tone::Good,
                );
                app.preferences.editor = None;
                return;
            }
            state.kept(svc).push(route.clone());
            state.send(
                app,
                d,
                &format!(
                    "{name}: {route} checked and kept. Choose it in the list to use it for {}.",
                    service_name(svc)
                ),
                &format!("Checking {route} with a real request…"),
            );
        }
        Field::ServiceZone(name) => {
            let mut state = ServiceState::of(app, &name);
            state.zone = Some(text.clone());
            if state.search.is_none() {
                state.search = Some(runeengine::proto::ServiceUse::default());
            }
            state.send(
                app,
                d,
                &format!("{name}: zone {text} saved after its check passed."),
                "Checking the zone with a real search…",
            );
        }
        Field::RemoveService(name) => {
            send(
                app,
                d,
                Operation::Service(format!("{name} removed. Its keys stay in the vault.")),
                "Removing…",
                |id| Command::ServiceRemove { id, name },
            );
        }
        Field::SetupName => {
            if let Some(p) = app.preferences.setup.as_mut() {
                p.name = text.trim().to_string();
            }
            app.preferences.editor = None;
        }
        Field::SetupUrl => {
            if let Some(p) = app.preferences.setup.as_mut() {
                p.url = text.trim().to_string();
            }
            app.preferences.editor = None;
            // Stay on the setup form so the user can review/edit Name, Key name,
            // API key, and explicitly press Connect to validate and submit.
            if app.preferences.setup.as_ref().is_some_and(|p| !p.service) {
                focus(app, Field::SetupKeyName);
                return;
            }
            focus(app, Field::SetupKeyName);
        }
        Field::SetupFormat => {
            if let Some(p) = app.preferences.setup.as_mut() {
                p.format = format_key(&text).to_string();
            }
            app.preferences.editor = None;
        }
        Field::SetupKeyName => {
            let name = text.trim();
            if name.is_empty() {
                notice(
                    app,
                    "Give this key a name — it is how you tell the keys apart.",
                    Tone::Warning,
                );
                return;
            }
            let key_name = name.to_string();
            if let Some(p) = app.preferences.setup.as_mut() {
                p.key_name = key_name;
            }
            app.preferences.editor = None;
            focus(app, Field::SetupKey);
        }
        Field::SetupKey => {
            if let Some(p) = app.preferences.setup.as_mut() {
                p.key = text.clone();
            }
            app.preferences.editor = None;
            // Do not auto-validate or auto-submit after editing API key; return
            // to the setup form focused on Connect so validation happens only
            // when the user explicitly activates Connect.
            if let Some(idx) = rows(app)
                .iter()
                .position(|r| matches!(r.kind, Kind::ConnectModel | Kind::Connect))
            {
                app.preferences.location.row = idx;
            }
        }
        Field::ModelContext {
            ref provider,
            ref model,
        }
        | Field::ModelMaxOutput {
            ref provider,
            ref model,
        }
        | Field::ModelInputPrice {
            ref provider,
            ref model,
        }
        | Field::ModelOutputPrice {
            ref provider,
            ref model,
        }
        | Field::ModelCachedPrice {
            ref provider,
            ref model,
        }
        | Field::ModelExtraRate {
            ref provider,
            ref model,
            ..
        }
        | Field::ModelTierThreshold {
            ref provider,
            ref model,
        }
        | Field::ModelTierInput {
            ref provider,
            ref model,
        }
        | Field::ModelTierOutput {
            ref provider,
            ref model,
        }
        | Field::ModelBusyInput {
            ref provider,
            ref model,
        }
        | Field::ModelBusyOutput {
            ref provider,
            ref model,
        }
        | Field::ModelReasoning {
            ref provider,
            ref model,
        }
        | Field::ModelCustomReasoning {
            ref provider,
            ref model,
        }
        | Field::ModelCustomReasoningNew {
            ref provider,
            ref model,
        }
        | Field::ModelModalities {
            ref provider,
            ref model,
        } => {
            let previous = app.lookup_model_info(provider, model);
            let mut info =
                previous
                    .clone()
                    .unwrap_or_else(|| runeengine::settings::providers::ModelInfo {
                        id: model.clone(),
                        ..Default::default()
                    });
            match &field {
                Field::ModelContext { .. } => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
                        info.context = None;
                    } else {
                        match trimmed.replace(['_', ','], "").parse::<u64>() {
                            Ok(n) if n > 0 => info.context = Some(n),
                            _ => {
                                notice(
                                    app,
                                    "Context window limit must be a positive integer or empty.",
                                    Tone::Warning,
                                );
                                return;
                            }
                        }
                    }
                }
                Field::ModelMaxOutput { .. } => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
                        info.max_output = None;
                    } else {
                        match trimmed.replace(['_', ','], "").parse::<u64>() {
                            Ok(n) if n > 0 => info.max_output = Some(n),
                            _ => {
                                notice(
                                    app,
                                    "Max output tokens must be a positive integer or empty.",
                                    Tone::Warning,
                                );
                                return;
                            }
                        }
                    }
                }
                Field::ModelInputPrice { .. } => {
                    let trimmed = text.trim();
                    match trimmed.parse::<f64>() {
                        Ok(n) if n.is_finite() && n >= 0.0 => {
                            let mut price = info.price.unwrap_or_default();
                            price.input = n;
                            info.price = Some(price);
                        }
                        _ => {
                            notice(
                                app,
                                "Input price must be a non-negative number in USD.",
                                Tone::Warning,
                            );
                            return;
                        }
                    }
                }
                Field::ModelOutputPrice { .. } => {
                    let trimmed = text.trim();
                    match trimmed.parse::<f64>() {
                        Ok(n) if n.is_finite() && n >= 0.0 => {
                            let mut price = info.price.unwrap_or_default();
                            price.output = n;
                            info.price = Some(price);
                        }
                        _ => {
                            notice(
                                app,
                                "Output price must be a non-negative number in USD.",
                                Tone::Warning,
                            );
                            return;
                        }
                    }
                }
                Field::ModelExtraRate { key, .. } => {
                    let value = if text.trim().is_empty() {
                        Value::Null
                    } else {
                        match text.trim().parse::<f64>() {
                            Ok(n) if n.is_finite() && n >= 0.0 => serde_json::json!(n),
                            _ => {
                                notice(
                                    app,
                                    "Price must be finite and nonnegative, or empty when unknown.",
                                    Tone::Warning,
                                );
                                return;
                            }
                        }
                    };
                    let mut encoded =
                        serde_json::to_value(info.price.take().unwrap_or_default()).unwrap();
                    encoded[*key] = if key.ends_with("utc_hour") && !value.is_null() {
                        let hour = value.as_f64().unwrap();
                        if hour.fract() != 0.0 || hour > 23.0 {
                            notice(
                                app,
                                "UTC hour must be a whole number from 0 to 23.",
                                Tone::Warning,
                            );
                            return;
                        }
                        serde_json::json!(hour as u8)
                    } else {
                        value
                    };
                    info.price = Some(serde_json::from_value(encoded).unwrap());
                }
                Field::ModelCachedPrice { .. } => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
                        if let Some(price) = info.price.as_mut() {
                            price.cached = price.input;
                        }
                    } else {
                        match trimmed.parse::<f64>() {
                            Ok(n) if n.is_finite() && n >= 0.0 => {
                                let mut price = info.price.unwrap_or_default();
                                price.cached = n;
                                info.price = Some(price);
                            }
                            _ => {
                                notice(
                                    app,
                                    "Cached price must be a non-negative number in USD or empty.",
                                    Tone::Warning,
                                );
                                return;
                            }
                        }
                    }
                }
                Field::ModelTierThreshold { .. } => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
                        if let Some(price) = info.price.as_mut() {
                            price.tier_context_threshold = None;
                            price.tier_input = price.tier_context_threshold.map(|_| price.input);
                            price.tier_output = price.tier_context_threshold.map(|_| price.output);
                        }
                    } else {
                        match trimmed.replace(['_', ','], "").parse::<u64>() {
                            Ok(n) if n > 0 => {
                                let mut price = info.price.unwrap_or_default();
                                price.tier_context_threshold = Some(n);
                                price.tier_input.get_or_insert(price.input);
                                price.tier_output.get_or_insert(price.output);
                                info.price = Some(price);
                            }
                            _ => {
                                notice(
                                    app,
                                    "Tier threshold must be a number of tokens or empty.",
                                    Tone::Warning,
                                );
                                return;
                            }
                        }
                    }
                }
                Field::ModelTierInput { .. } => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
                        if let Some(price) = info.price.as_mut() {
                            price.tier_input = price.tier_context_threshold.map(|_| price.input);
                        }
                    } else {
                        match trimmed.parse::<f64>() {
                            Ok(n) if n.is_finite() && n >= 0.0 => {
                                let mut price = info.price.unwrap_or_default();
                                price.tier_input = Some(n);
                                info.price = Some(price);
                            }
                            _ => {
                                notice(app, "Tier input price must be a non-negative number in USD or empty.", Tone::Warning);
                                return;
                            }
                        }
                    }
                }
                Field::ModelTierOutput { .. } => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
                        if let Some(price) = info.price.as_mut() {
                            price.tier_output = price.tier_context_threshold.map(|_| price.output);
                        }
                    } else {
                        match trimmed.parse::<f64>() {
                            Ok(n) if n.is_finite() && n >= 0.0 => {
                                let mut price = info.price.unwrap_or_default();
                                price.tier_output = Some(n);
                                info.price = Some(price);
                            }
                            _ => {
                                notice(app, "Tier output price must be a non-negative number in USD or empty.", Tone::Warning);
                                return;
                            }
                        }
                    }
                }
                Field::ModelBusyInput { .. } => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
                        if let Some(price) = info.price.as_mut() {
                            price.busy_input = None;
                            price.busy_output = None;
                            price.busy_input = None;
                        }
                    } else {
                        match trimmed.parse::<f64>() {
                            Ok(n) if n.is_finite() && n >= 0.0 => {
                                let mut price = info.price.unwrap_or_default();
                                price.busy_input = Some(n);
                                price.busy_output.get_or_insert(price.output);
                                info.price = Some(price);
                            }
                            _ => {
                                notice(app, "Peak hours input price must be a non-negative number in USD or empty.", Tone::Warning);
                                return;
                            }
                        }
                    }
                }
                Field::ModelBusyOutput { .. } => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
                        if let Some(price) = info.price.as_mut() {
                            price.busy_output = None;
                            price.busy_input = None;
                        }
                    } else {
                        match trimmed.parse::<f64>() {
                            Ok(n) if n.is_finite() && n >= 0.0 => {
                                let mut price = info.price.unwrap_or_default();
                                price.busy_output = Some(n);
                                price.busy_input.get_or_insert(price.input);
                                info.price = Some(price);
                            }
                            _ => {
                                notice(app, "Peak hours output price must be a non-negative number in USD or empty.", Tone::Warning);
                                return;
                            }
                        }
                    }
                }
                Field::ModelReasoning { provider, .. } => {
                    let api = provider_api(app, provider);
                    let choices = info.reasoning_choices(api);
                    let selected: Vec<String> = text
                        .split(',')
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(String::from)
                        .collect();
                    if selected.is_empty() || selected.iter().any(|v| !choices.contains(v)) {
                        notice(
                            app,
                            "Choose at least one advertised reasoning option.",
                            Tone::Warning,
                        );
                        return;
                    }
                    // Nothing the person stored, submitted exactly as the
                    // evidence showed it: the evidence stays the default —
                    // an untouched Enter never writes an Off the catalogue
                    // never stated (owner, 2026-11-09).
                    if info.reasoning_options.is_none()
                        && text == model_reasoning_default(&info, api).unwrap_or_default()
                    {
                        app.preferences.editor = None;
                        app.note("Kept as published.");
                        return;
                    }
                    // Never overwrite capability, mandatory vendor policy, or
                    // API effort list with the user's current On/Off selection.
                    info.reasoning_enabled = Some(selected.iter().any(|v| v != "off"));
                    info.reasoning_options = Some(selected.clone());
                    info.default_effort =
                        selected.iter().find(|v| *v != "off" && *v != "on").cloned();
                }
                Field::ModelCustomReasoning { .. } => {
                    let selected: Vec<String> = text
                        .split(',')
                        .map(str::trim)
                        .filter(|v| !v.is_empty() && *v != "+ Add new...")
                        .map(String::from)
                        .collect();
                    if selected.is_empty() {
                        // Empty / Clear disables Custom Reasoning feature cleanly.
                        info.custom_reasoning = None;
                        info.manual_fields.retain(|f| f != "custom_reasoning");
                    } else {
                        info.custom_reasoning = Some(selected.clone());
                        info.reasoning_enabled =
                            Some(selected.iter().any(|v| !v.eq_ignore_ascii_case("off")));
                        info.default_effort = selected
                            .iter()
                            .find(|v| {
                                !matches!(v.to_ascii_lowercase().as_str(), "off" | "on" | "auto")
                            })
                            .cloned();
                        if !info.manual_fields.iter().any(|f| f == "custom_reasoning") {
                            info.manual_fields.push("custom_reasoning".into());
                        }
                    }
                }
                Field::ModelCustomReasoningNew { .. } => {
                    let new_val = text.trim();
                    if !new_val.is_empty() && new_val != "+ Add new..." {
                        let mut list = info.custom_reasoning.clone().unwrap_or_else(|| {
                            runeengine::settings::providers::CUSTOM_REASONING_PRESETS
                                .iter()
                                .map(|s| s.to_string())
                                .collect()
                        });
                        if !list.iter().any(|c| c.eq_ignore_ascii_case(new_val)) {
                            list.push(new_val.to_string());
                        }
                        info.custom_reasoning = Some(list);
                        info.reasoning_enabled = Some(true);
                        if !info.manual_fields.iter().any(|f| f == "custom_reasoning") {
                            info.manual_fields.push("custom_reasoning".into());
                        }
                    }
                }
                Field::ModelModalities { .. } => {
                    let selected: Vec<String> = text
                        .split(',')
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(String::from)
                        .collect();
                    let unknown: Vec<&String> = selected
                        .iter()
                        .filter(|v| {
                            !runeengine::settings::providers::INPUT_MODALITIES.contains(&v.as_str())
                        })
                        .collect();
                    if selected.is_empty() || !unknown.is_empty() {
                        notice(
                            app,
                            &format!(
                                "Choose at least one input kind: {}.",
                                runeengine::settings::providers::INPUT_MODALITIES.join(", ")
                            ),
                            Tone::Warning,
                        );
                        return;
                    }
                    // The person vouched for these inputs: they are marked
                    // theirs, so a catalogue refresh never takes them back
                    // (merge_catalogue keeps every manual_fields override).
                    info.modalities = selected;
                    if !info.manual_fields.iter().any(|f| f == "modalities") {
                        info.manual_fields.push("modalities".into());
                    }
                }
                _ => {}
            }
            let p_clone = provider.clone();
            let m_clone = model.clone();
            let mut info_clone = info.clone();
            if info_clone.price.is_some()
                && !info_clone.manual_fields.contains(&"price".to_string())
            {
                info_clone.manual_fields.push("price".into());
            }
            if info_clone.context.is_some()
                && !info_clone.manual_fields.contains(&"context".to_string())
            {
                info_clone.manual_fields.push("context".into());
            }
            if info_clone.max_output.is_some()
                && !info_clone.manual_fields.contains(&"max_output".to_string())
            {
                info_clone.manual_fields.push("max_output".into());
            }
            // Optimistically update local cache and context immediately so the screen updates with zero delay!
            app.update_cached_model(&p_clone, &info_clone);
            app.sync_active_models();
            if app.provider() == p_clone && app.model() == m_clone {
                if let Some(ctx) = info_clone.context {
                    let max_out = info_clone.max_output.unwrap_or(0);
                    let reserve = if max_out > 0 && max_out < ctx {
                        max_out
                    } else {
                        0
                    };
                    app.context = ctx - reserve;
                } else {
                    app.context = 0;
                }
            }
            app.request(
                d,
                super::Awaiting::ModelConfig {
                    provider: p_clone.clone(),
                    model: m_clone.clone(),
                    select_session: None,
                    previous: previous.map(Box::new),
                },
                |id| Command::ProviderConfigureModel {
                    id,
                    provider: p_clone.clone(),
                    model: Box::new(info_clone),
                },
            );
            let is_add_new_reasoning = matches!(field, Field::ModelCustomReasoningNew { .. });
            if is_add_new_reasoning {
                let row = Row::new(
                    Kind::Edit(Field::ModelCustomReasoning {
                        provider: p_clone.clone(),
                        model: m_clone.clone(),
                    }),
                    "Custom Reasoning",
                    String::new(),
                )
                .help("User-defined reasoning override (minimal, low, medium, high, xhigh, max, ultra, etc.) sent verbatim. Clear to disable and use provider Reasoning.");
                open_editor(
                    app,
                    Field::ModelCustomReasoning {
                        provider: p_clone,
                        model: m_clone,
                    },
                    &row,
                );
            } else {
                app.preferences.editor = None;
            }
            app.note("Saving model configuration…");
        }
    }
}

fn notice(app: &mut App, text: &str, tone: Tone) {
    app.preferences.notice = Some(Notice {
        page: app.preferences.location.page.clone(),
        text: text.into(),
        tone,
        created: Instant::now(),
        page_offset: 0,
    });
}

/// A status from the footer, carried into this page: Settings renders a full
/// frame with no footer, so a footer notice there would be invisible and
/// expire unseen. The settings module puts its own notice on the page before
/// fanning the same text out to the footer — carrying that again would cost
/// it its tone.
pub(super) fn carry(app: &mut App, text: &str) {
    if app
        .preferences
        .notice
        .as_ref()
        .is_some_and(|n| n.text == text)
    {
        return;
    }
    notice(app, text, Tone::Good);
}

/// Re-read the active provider's model list from the registry into the session's
/// settings snapshot.
///
/// The model picker draws the *active* provider from `settings["models"]` and
/// every other provider from the registry. A model add, delete, edit, or a
/// catalogue refresh mutates the registry, but only a refresh of the active
/// provider used to copy the result back into the snapshot — so adds and deletes
/// on the provider the user is actually working in stayed invisible until the
/// engine re-read its settings on the next launch. One function, called after any
/// registry mutation, so the two sources cannot drift.
fn send(
    app: &mut App,
    d: &mut Driver,
    operation: Operation,
    message: &str,
    make: impl FnOnce(u64) -> Command,
) {
    if !matches!(operation, Operation::Setting(_)) && app.preferences.pending.is_some() {
        notice(app, "Wait for the current operation to finish.", Tone::Busy);
        return;
    }
    app.preferences.serial += 1;
    let token = app.preferences.serial;
    let request = Request {
        token,
        session: app.session,
        origin: app.preferences.location.page.clone(),
        editor: app.preferences.editor.as_ref().map(|e| e.id),
        before: matches!(operation, Operation::Setting(_))
            .then(|| app.settings["settings"].clone()),
        operation,
    };
    app.preferences.pending = Some(token);
    notice(app, message, Tone::Busy);
    app.request(d, Awaiting::Preferences(request), make);
}

pub(crate) fn set_local_setting(app: &mut App, key: &str, value: &str) {
    if let Some(cfg_key) = key.strip_prefix("config.") {
        if let Some((section, sub)) = cfg_key.split_once('.') {
            if !app.settings["configuration"].is_object() {
                app.settings["configuration"] = serde_json::json!({});
            }
            if !app.settings["configuration"][section].is_object() {
                app.settings["configuration"][section] = serde_json::json!({});
            }
            app.settings["configuration"][section][sub] = if value.is_empty() {
                Value::Null
            } else {
                Value::String(value.to_string())
            };
        }
        return;
    }
    if !app.settings["settings"].is_object() {
        app.settings["settings"] = serde_json::json!({});
    }
    if key == "effort" {
        if value.eq_ignore_ascii_case("off") {
            app.settings["settings"]["thinking"] = serde_json::json!(false);
            app.settings["settings"]["effort"] = Value::Null;
        } else if value == super::ROUTE_DEFAULT || value.eq_ignore_ascii_case("default") {
            app.settings["settings"]["thinking"] = serde_json::json!(true);
            app.settings["settings"]["effort"] = Value::Null;
        } else {
            app.settings["settings"]["thinking"] = serde_json::json!(true);
            app.settings["settings"]["effort"] = Value::String(value.to_string());
        }
    } else if key == "thinking" {
        let on = matches!(value, "true" | "on" | "1");
        app.settings["settings"]["thinking"] = serde_json::json!(on);
        if !on {
            app.settings["settings"]["effort"] = Value::Null;
        }
    } else {
        app.settings["settings"][key] = Value::String(value.to_string());
    }
}

pub(crate) fn reapply_deferred(app: &mut App) {
    let mut in_flight: Vec<(u64, String, String)> = app
        .preferences
        .in_flight_apply
        .iter()
        .map(|(k, (tok, v))| (*tok, k.clone(), v.clone()))
        .collect();
    in_flight.sort_by_key(|(tok, _, _)| *tok);
    for (_, k, v) in in_flight {
        set_local_setting(app, &k, &v);
    }
    let pending: Vec<(String, String)> = app
        .preferences
        .deferred_apply
        .iter()
        .map(|item| (item.key.clone(), item.value.clone()))
        .collect();
    for (k, v) in pending {
        set_local_setting(app, &k, &v);
    }
}

pub(crate) fn schedule_apply(app: &mut App, key: &str, value: &str) {
    set_local_setting(app, key, value);
    let due = Instant::now() + INLINE_SAVE_DEBOUNCE;
    if let Some(existing) = app
        .preferences
        .deferred_apply
        .iter_mut()
        .find(|item| item.key == key)
    {
        existing.value = value.to_string();
        existing.due = due;
    } else {
        app.preferences.deferred_apply.push(DeferredApply {
            key: key.to_string(),
            value: value.to_string(),
            due,
        });
    }
}

pub(crate) fn schedule_config(app: &mut App, key: &str, value: Value) {
    let due = Instant::now() + INLINE_SAVE_DEBOUNCE;
    if let Some(existing) = app
        .preferences
        .deferred_config
        .iter_mut()
        .find(|item| item.key == key)
    {
        existing.value = value;
        existing.due = due;
    } else {
        app.preferences.deferred_config.push(DeferredConfig {
            key: key.to_string(),
            value,
            due,
        });
    }
}

pub(crate) fn flush_deferred(app: &mut App, d: &mut Driver, force: bool) -> bool {
    let now = Instant::now();
    let mut flushed = false;

    let mut ready_apply = Vec::new();
    let mut keep_apply = Vec::new();
    for item in app.preferences.deferred_apply.drain(..) {
        if force || now >= item.due {
            ready_apply.push(item);
        } else {
            keep_apply.push(item);
        }
    }
    app.preferences.deferred_apply = keep_apply;
    for item in ready_apply {
        apply(app, &item.key, &item.value, d);
        flushed = true;
    }

    let mut ready_config = Vec::new();
    let mut keep_config = Vec::new();
    for item in app.preferences.deferred_config.drain(..) {
        if force || now >= item.due {
            ready_config.push(item);
        } else {
            keep_config.push(item);
        }
    }
    app.preferences.deferred_config = keep_config;
    for item in ready_config {
        flushed = true;
        #[cfg(not(test))]
        {
            let saved = runeengine::store::Db::home_dir().and_then(|home| {
                runeengine::settings::configuration::Configuration::edit(
                    &home,
                    Some(&item.key),
                    Some(item.value.clone()),
                    false,
                    None,
                )
            });
            if saved.is_ok() {
                let _ = super::runtime_configuration().reload_if_changed();
            }
            if saved.is_err() && item.key == "ui.theme" {
                app.note("Could not save the theme. Check configuration access and try again.");
            } else if item.key == "ui.theme" && app.panel == Panel::Settings {
                notice(
                    app,
                    &format!("{} saved on this device.", app.theme.label()),
                    Tone::Good,
                );
            }
        }
        #[cfg(test)]
        let _ = item;
    }
    flushed
}

pub fn apply(app: &mut App, key: &str, value: &str, d: &mut Driver) {
    app.preferences
        .deferred_apply
        .retain(|item| item.key != key);
    set_local_setting(app, key, value);
    if let Some(mut draft) = app.composition.draft.clone() {
        draft.composer = app.composer_snapshot();
        let key_owned = key.to_string();
        let value_owned = value.to_string();
        let key_cmd = key_owned.clone();
        let value_cmd = value_owned.clone();
        send(
            app,
            d,
            Operation::Setting(Some(key_owned.clone())),
            "Saving draft settings…",
            |id| Command::DraftSettings {
                id,
                draft: Box::new(draft),
                key: Some(key_cmd),
                value: value_cmd,
                provider: None,
                custom: false,
            },
        );
        app.preferences
            .in_flight_apply
            .insert(key_owned, (app.preferences.serial, value_owned));
        return;
    }
    let Some(session) = app.session else {
        return;
    };
    let (key_str, value_str) = (key.to_string(), value.to_string());
    let key_cmd = key_str.clone();
    let value_cmd = value_str.clone();
    send(
        app,
        d,
        Operation::Setting(Some(key_str.clone())),
        "Saving session settings…",
        |id| Command::SettingsSet {
            id,
            session,
            key: key_cmd,
            value: value_cmd,
        },
    );
    app.preferences
        .in_flight_apply
        .insert(key_str, (app.preferences.serial, value_str));
}

pub fn select_model(app: &mut App, provider: String, model: String, custom: bool, d: &mut Driver) {
    if let Some(mut draft) = app.composition.draft.clone() {
        draft.composer = app.composer_snapshot();
        send(
            app,
            d,
            Operation::Setting(Some("model".into())),
            "Applying draft model…",
            |id| Command::DraftSettings {
                id,
                draft: Box::new(draft),
                key: Some("model".into()),
                value: model,
                provider: Some(provider),
                custom,
            },
        );
        return;
    }
    let Some(session) = app.session else {
        return;
    };
    send(
        app,
        d,
        Operation::Setting(Some("model".into())),
        if custom {
            "Applying custom model…"
        } else {
            "Applying provider and model…"
        },
        |id| Command::SettingsSelect {
            id,
            session,
            provider,
            model,
            custom,
        },
    );
}

pub fn ack(app: &mut App, request: Request, ok: bool, error: Option<String>, data: Option<Value>) {
    if let Operation::Setting(Some(ref k)) = request.operation {
        if let Some((tok, _)) = app.preferences.in_flight_apply.get(k) {
            if request.token < *tok {
                return;
            }
            if *tok == request.token {
                app.preferences.in_flight_apply.remove(k);
            }
        } else if request.token < app.preferences.serial {
            return;
        }
    } else if request.token < app.preferences.serial {
        return;
    }
    if app.preferences.pending == Some(request.token) {
        app.preferences.pending = None;
    }
    if app
        .preferences
        .catalogue_pending
        .as_ref()
        .is_some_and(|(tok, _)| *tok == request.token)
    {
        app.preferences.catalogue_pending = None;
    }
    let data = data.unwrap_or(Value::Null);
    if let Some(registry) = data.get("registry") {
        app.providers = registry.clone();
        // Who serves the web tools moved with the connections.
        if !registry["web"].is_null() {
            app.settings["web"] = registry["web"].clone();
        }
    }
    if ok && data["web_pins"].is_object() {
        for svc in [Service::Search, Service::Fetch] {
            let section = match svc {
                Service::Search => "web_search",
                Service::Fetch => "web_fetch",
            };
            if !app.settings["configuration"][section].is_object() {
                app.settings["configuration"][section] = serde_json::json!({});
            }
            app.settings["configuration"][section]["provider"] =
                data["web_pins"][service_name(svc)].clone();
        }
    }
    let text = if ok {
        // Take in what the engine wrote, if it wrote anything: a forced
        // reload counted as a change and made every window read its settings
        // again for nothing.
        let _ = super::runtime_configuration().reload_if_changed();
        super::ansi::invalidate_depth();
        if !app.preferences.has_deferred_config("ui.theme") {
            super::theme::reload();
        }
        if request.editor.is_some()
            && app.preferences.editor.as_ref().map(|e| e.id) == request.editor
        {
            app.preferences.editor = None;
        }
        match &request.operation {
            Operation::Setting(key) => {
                if request.session == app.session {
                    app.take_settings(data.clone());
                    reapply_deferred(app);
                    if app.composition.draft.is_some() {
                        app.composition.authoritative.preference_changed = true;
                        if let Some(draft) = app.composition.draft.as_mut() {
                            draft.composer.preference_changed = true;
                        }
                        app.composition.dirty_since.get_or_insert_with(Instant::now);
                    }
                }
                if let Some(k) = key.as_deref() {
                    if k == "classifier.reload" {
                        let reason = data["classifier_status"]["reason"]
                            .as_str()
                            .unwrap_or("")
                            .trim();
                        if reason.is_empty() {
                            "Classifier policy reloaded successfully.".to_string()
                        } else {
                            format!("Classifier policy reloaded: {reason}.")
                        }
                    } else if k.ends_with("classifier.enabled") {
                        let on = data["configuration"]["classifier.enabled"]
                            .as_bool()
                            .unwrap_or(true);
                        let reason = data["classifier_status"]["reason"]
                            .as_str()
                            .unwrap_or("")
                            .trim();
                        if on {
                            if reason.is_empty() {
                                "Classifier enabled for autonomous mode.".to_string()
                            } else {
                                format!("Classifier enabled: {reason}.")
                            }
                        } else {
                            if reason.is_empty() {
                                "Classifier disabled by configuration.".to_string()
                            } else {
                                format!("Classifier disabled: {reason}.")
                            }
                        }
                    } else if k.contains("classifier.model") {
                        let cfg = &data["configuration"];
                        let m = cfg
                            .get("classifier")
                            .and_then(|c| c.get("model"))
                            .and_then(Value::as_object)
                            .or_else(|| cfg.get("classifier.model").and_then(Value::as_object));
                        let desc = match m {
                            Some(obj) => format!(
                                "{}/{}",
                                obj.get("provider").and_then(Value::as_str).unwrap_or(""),
                                obj.get("id").and_then(Value::as_str).unwrap_or("")
                            ),
                            None => "inherited from active session".to_string(),
                        };
                        format!("Classifier model set to {desc}.")
                    } else if k.contains("classifier.") {
                        let reason = data["classifier_status"]["reason"]
                            .as_str()
                            .unwrap_or("")
                            .trim();
                        if reason.is_empty() {
                            "Classifier settings saved successfully.".to_string()
                        } else {
                            format!("Classifier settings saved: {reason}.")
                        }
                    } else {
                        format!(
                            "Settings saved. Active: {} via {}.",
                            data["settings"]["model"].as_str().unwrap_or("model"),
                            data["settings"]["provider"].as_str().unwrap_or("provider")
                        )
                    }
                } else {
                    format!(
                        "Settings saved. Active: {} via {}.",
                        data["settings"]["model"].as_str().unwrap_or("model"),
                        data["settings"]["provider"].as_str().unwrap_or("provider")
                    )
                }
            }
            Operation::Registry(message) => {
                if let Some(name) = data["stored"].as_str().or(data["name"].as_str()) {
                    app.preferences.health.remove(name);
                }
                // A model was added, removed, or edited: the registry above already
                // reflects it, so the active provider's snapshot must follow suit
                // now, not on the next launch.
                app.sync_active_models();
                message.clone()
            }
            Operation::Catalogue(name) => {
                // The refresh mutated the registry for `name`; mirror it into the
                // session snapshot when `name` is the active provider, so a model
                // the endpoint just published appears without a restart.
                app.sync_active_models();
                let count = data["configured"].as_array().map(Vec::len).unwrap_or(0);
                let skipped = data["skipped_rows"].as_u64().unwrap_or(0);
                if data["cached"].as_bool().unwrap_or(false) {
                    format!(
                        "{name}: showing {count} configured models; endpoint returned no catalog."
                    )
                } else if skipped > 0 {
                    format!(
                        "{name}: {count} models refreshed ({skipped} unreadable row(s) skipped)."
                    )
                } else {
                    format!("{name}: {count} models refreshed.")
                }
            }
            Operation::Probe(name) => {
                if let Some(m) = data.get("model").and_then(Value::as_str) {
                    format!("{name}: connection check passed for {m}.")
                } else {
                    let count = data
                        .get("models_count")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    format!("{name}: connection verified successfully ({count} models available).")
                }
            }
            Operation::Added(name) => {
                if app.preferences.location.page == request.origin
                    && app.preferences.editor.is_none()
                {
                    app.preferences.navigate(Page::Provider(name.clone()));
                }
                format!("{name} connected and saved. Setup check passed.")
            }
            Operation::Connected(name) => {
                if app.preferences.location.page == request.origin
                    && app.preferences.editor.is_none()
                {
                    app.preferences.navigate(Page::Provider(name.clone()));
                }
                format!("{name} account saved. Add and check providers in Tools.")
            }
            Operation::Service(message) => {
                if let Some(gone) = data["removed"].as_str() {
                    // Out of every page of the connection that went.
                    while match &app.preferences.location.page {
                        Page::Provider(name) => name == gone,
                        _ => false,
                    } && app.preferences.editor.is_none()
                    {
                        if !app.preferences.back() {
                            break;
                        }
                    }
                }
                message.clone()
            }
            Operation::Options(_) => {
                app.preferences.offered = data.clone();
                "Choose from what it offers.".into()
            }
        }
    } else if matches!(
        request.operation,
        Operation::Options(_) | Operation::Service(_) | Operation::Connected(_)
    ) {
        // The engine's sentence names the next step for this vendor (a
        // SearXNG that serves no JSON, a key over plain http); a generic
        // reading of its status would lose it.
        let raw = error.as_deref().unwrap_or("");
        let message = ["provider: ", "invalid: ", "not found: "]
            .iter()
            .find_map(|p| raw.strip_prefix(p))
            .unwrap_or(raw)
            .trim();
        if message.is_empty() {
            "The request failed. Check the address and the key, then retry.".into()
        } else {
            safe(message)
        }
    } else {
        if let Some(before) = &request.before {
            app.settings["settings"] = before.clone();
        }
        let raw = error.as_deref().unwrap_or("");
        if raw.contains("HTTP 401") {
            "API key rejected (HTTP 401). Update the key in Connections, then retry.".into()
        } else if raw.contains("HTTP 403") {
            "Access denied (HTTP 403). Check this key's permissions and model access.".into()
        } else if raw.contains("HTTP 429") {
            "Provider rate limit reached (HTTP 429). Wait and retry, or add another key.".into()
        } else if raw.starts_with("could not reach") {
            format!("Connection failed: {raw}")
        } else if let Some(message) = raw.strip_prefix("invalid: ") {
            if message.contains("TOML parse error")
                || message.contains("syntax error")
                || message.contains("expected literal string")
                || message.contains("string values must be quoted")
            {
                "Invalid syntax or format. Please check the input value.".into()
            } else {
                safe(message)
            }
        } else if let Some(message) = raw.strip_prefix("provider: ") {
            let msg = message.trim();
            if msg.is_empty() {
                "Provider request failed. Check the endpoint, API key and model ID, then retry."
                    .into()
            } else {
                safe(msg)
            }
        } else if let Some(message) = raw.strip_prefix("provider:") {
            let msg = message.trim();
            if msg.is_empty() {
                "Provider request failed. Check the endpoint, API key and model ID, then retry."
                    .into()
            } else {
                safe(msg)
            }
        } else if !raw.is_empty() {
            safe(raw)
        } else {
            "Operation failed. Check configuration access and try again.".into()
        }
    };
    let page = if ok
        && matches!(
            request.operation,
            Operation::Added(_) | Operation::Connected(_) | Operation::Options(_)
        )
        || (ok && data["removed"].is_string())
    {
        app.preferences.location.page.clone()
    } else {
        request.origin.clone()
    };
    let n = Notice {
        page,
        text: text.clone(),
        tone: if ok { Tone::Good } else { Tone::Error },
        created: Instant::now(),
        page_offset: 0,
    };
    match &request.operation {
        Operation::Probe(name) | Operation::Added(name) | Operation::Connected(name) => {
            app.preferences.health.insert(name.clone(), n.clone());
        }
        Operation::Catalogue(name) if !ok => {
            app.preferences.health.insert(name.clone(), n.clone());
        }
        _ => {}
    }
    if request.session == app.session {
        app.preferences.notice = Some(n);
        let is_reasoning_setting = matches!(&request.operation, Operation::Setting(Some(k)) if k == "thinking" || k == "effort");
        if app.panel == super::Panel::Settings || !is_reasoning_setting {
            app.note(text);
        }
    }
    // What the vendor offered opens as a choice, on the page it was asked from.
    if let (true, Operation::Options(field)) = (ok, &request.operation) {
        if app.preferences.location.page == request.origin {
            let (label, help) = (
                "SERP zone",
                "The account's SERP zones; searches run through the one chosen.",
            );
            edit_now(app, field.clone(), label, help);
        }
    }
    settle(app);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn product_help_covers_every_settings_page_and_rendered_global_control() {
        use runeengine::capabilities::product::document;
        let matrix: Value = serde_json::from_str(include_str!(
            "../../../Engine/src/Capabilities/product_coverage.json"
        ))
        .unwrap();
        let mut app = app();
        for (name, page) in SECTIONS {
            app.preferences.navigate(page.clone());
            let help_path = matrix["pages"][*name].as_str().unwrap();
            let help = document(help_path).unwrap();
            assert!(help.contains(name), "menu {name}");
            for row in rows(&app) {
                if let Kind::Edit(Field::Global(key)) = row.kind {
                    let path = matrix["fields"][&key]["document"]
                        .as_str()
                        .expect("document each new key");
                    assert!(
                        document(path).unwrap().contains(&key),
                        "undocumented visible key {key}"
                    );
                }
            }
        }
        for name in [
            "ModelConfig",
            "ModelTierPricing",
            "ModelBusyPricing",
            "Provider",
            "AddProvider",
            "Setup",
            "Themes",
            "WebProviders",
            "AddWebProvider",
        ] {
            assert!(
                document(matrix["pages"][name].as_str().unwrap()).is_some(),
                "nested menu {name}"
            );
        }
    }

    /// Owner, 2026-10-16: a key whose file is gone is never shown as there,
    /// and a store that cannot be opened says why on every key screen, offers
    /// a new store, and lets no key be typed meanwhile.
    #[test]
    fn connections_say_a_missing_or_unavailable_key_and_offer_a_new_store() {
        let mut app = app();
        app.providers["providers"] = json!([{
            "name": "mimo", "needs_key": true, "has_key": false, "keys": 0, "ready": 0,
            "models": [], "key_state": "missing",
            "key_note": "Key missing: Rune's credential store (secrets.vault) is not in its home, so `mimo` has no key"
        }]);
        app.providers["credentials"] = json!({ "state": "absent" });
        app.preferences.navigate(Page::Connections);
        let list = rows(&app);
        let mimo = list.iter().find(|r| r.label == "mimo").unwrap();
        assert!(mimo.value.contains("Key missing"), "{}", mimo.value);
        assert!(!list
            .iter()
            .any(|r| r.kind == Kind::Edit(Field::NewCredentialStore)));
        app.preferences.navigate(Page::Provider("mimo".into()));
        let credential = |app: &App| {
            rows(app)
                .into_iter()
                .find(|r| r.label == "API CREDENTIALS")
                .unwrap()
        };
        assert_eq!(
            credential(&app).value,
            "Key missing · secrets.vault not found"
        );
        assert!(credential(&app).help.contains("secrets.vault"));
        app.providers["credentials"]["state"] = json!("ready");
        assert_eq!(
            credential(&app).value,
            "Key missing · not in the credential store"
        );

        let note = "Rune's credential store is there but its master.key is missing — restore master.key from a backup, or start a new credential store";
        app.providers["credentials"] =
            json!({ "state": "unavailable", "cause": "key_missing", "note": note });
        app.providers["providers"][0]["key_state"] = json!("unavailable");
        app.providers["providers"][0]["key_note"] = json!(format!("Key unavailable: {note}"));
        assert_eq!(credential(&app).value, "Unavailable · master.key missing");
        assert!(credential(&app).help.contains("master.key"));
        let add = rows(&app)
            .into_iter()
            .find(|r| r.kind == Kind::Edit(Field::Key("mimo".into())))
            .unwrap();
        open_editor(&mut app, Field::Key("mimo".into()), &add);
        assert!(
            app.preferences.editor.is_none(),
            "no key is typed into a store that cannot take it"
        );
        assert!(app
            .preferences
            .notice
            .as_ref()
            .unwrap()
            .text
            .contains("master.key"));

        app.preferences.navigate(Page::Connections);
        let list = rows(&app);
        assert_eq!(list[0].label, "CREDENTIALS");
        assert_eq!(list[0].value, "Unavailable · master.key missing");
        assert_eq!(list[1].kind, Kind::Edit(Field::NewCredentialStore));
        assert_eq!(list[1].help, note);
        assert!(Field::NewCredentialStore.confirms());
        let mimo = list.iter().find(|r| r.label == "mimo").unwrap();
        assert!(mimo.value.contains("Unavailable"), "{}", mimo.value);
    }

    #[test]
    fn sanitizer_has_one_generation_home_and_retired_count_is_absent() {
        let app = app();
        let rows = sampling_rows(&app);
        for key in [
            "sanitizer.enabled",
            "sanitizer.model",
            "sanitizer.thinking",
            "sanitizer.timeout",
            "sanitizer.max_output_tokens",
        ] {
            assert_eq!(
                rows.iter()
                    .filter(|r| matches!(&r.kind,Kind::Edit(Field::Global(k)) if k==key))
                    .count(),
                1,
                "{key}"
            );
        }
        assert!(!rows.iter().any(
            |r| matches!(&r.kind,Kind::Edit(Field::Global(k)) if k=="classifier.max_user_messages")
        ));
    }

    #[test]
    fn runtime_offers_the_retry_curve() {
        let mut app = app();
        app.preferences.navigate(Page::Runtime);
        let rows = rows(&app);
        let header = rows
            .iter()
            .position(|row| matches!(row.kind, Kind::Fact) && row.label == "RETRY & RESILIENCE")
            .expect("a RETRY group on the Runtime page");
        let shown: Vec<(String, String)> = rows[header + 1..header + 5]
            .iter()
            .filter_map(|row| match &row.kind {
                Kind::Edit(Field::Global(key)) => Some((key.clone(), row.value.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            shown,
            [
                ("retry.max_attempts", "5"),
                ("retry.initial_delay", "3s"),
                ("retry.max_delay", "1m"),
                ("retry.attempts_per_key", "10"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()))
        );
    }

    #[test]
    fn web_fetch_has_its_own_tools_group_and_independent_editable_limits() {
        let mut app = app();
        app.preferences.navigate(Page::Tools);
        app.settings["configuration"] = json!({
            "web_search": {"max_output_chars": 1234, "timeout": "11s", "results": 3},
            "web_fetch": {"max_output_chars": 5678, "timeout": "22s"}
        });
        let rows = tools_rows(&app);
        let group = |heading: &str| {
            rows.iter()
                .position(|r| matches!(r.kind, Kind::Fact) && r.label == heading)
                .unwrap()
        };
        let search = group("WEB SEARCH (web_search)");
        let fetch = group("WEB FETCH (web_fetch)");
        let next = group("DISCOVER CAPABILITIES (discover_capabilities)");
        assert!(search < fetch && fetch < next);
        let fields = |start, end| {
            rows[start..end]
                .iter()
                .filter_map(|row| match &row.kind {
                    Kind::Edit(Field::Global(key)) => Some((key.as_str(), row.value.as_str())),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            fields(search, fetch),
            [
                ("web_search.max_output_chars", "1234"),
                ("web_search.timeout", "11s"),
                ("web_search.results", "3"),
            ]
        );
        assert_eq!(
            fields(fetch, next),
            [
                ("web_fetch.max_output_chars", "5678"),
                ("web_fetch.timeout", "22s"),
            ]
        );
    }

    fn tavily() -> Value {
        json!({"name":"tavily","api":"tavily","title":"Tavily","base_url":"https://api.tavily.com",
            "fetch_url":null,"base_url_set":null,"fetch_url_set":null,
            "search":{"added":1,"route":null},"fetch":null,"zone":null,
            "keys":1,"ready":1,"keys_list":[{"position":1,"name":"Primary","preview":"tvly…1234"}]})
    }

    /// Owner, 2026-10-14: one list of connections, each once, with what it
    /// serves — a vendor that serves models and search is one row.
    #[test]
    fn connections_are_one_list_and_a_shared_vendor_is_one_row() {
        let mut app = app();
        app.providers["providers"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"9router","needs_key":true,"keys":1,"ready":1,"models":[]}));
        let mut router = tavily();
        router["name"] = json!("9router");
        router["api"] = json!("9router");
        router["search"] = json!({"added":2,"route":"exa"});
        router["routes"] = json!({"search":["exa"],"fetch":[]});
        with_services(&mut app, json!([tavily(), router]));
        app.preferences.navigate(Page::Connections);
        let rows = rows(&app);
        assert_eq!(rows[0].label, "CONNECTIONS");
        assert!(!rows
            .iter()
            .any(|r| r.label == "WEB SEARCH" || r.label == "MODEL PROVIDERS"));
        let named: Vec<(&str, &str)> = rows
            .iter()
            .filter(|r| matches!(r.kind, Kind::Navigate(Page::Provider(_))))
            .map(|r| (r.label.as_str(), r.note.as_str()))
            .collect();
        assert_eq!(
            named,
            [
                ("9router", "Models · Search"),
                ("alpha", "Models (active)"),
                ("tavily", "Search"),
                ("zeta", "Models"),
            ]
        );
        assert!(rows.iter().any(|r| r.label == "Add connection"));
    }

    #[test]
    fn a_service_connection_has_only_account_access_and_removal() {
        let mut app = app();
        with_services(&mut app, json!([tavily()]));
        app.preferences.navigate(Page::Provider("tavily".into()));
        let page = rows(&app);
        assert!(page
            .iter()
            .any(|r| r.kind == Kind::Edit(Field::ServiceUrl("tavily".into(), Service::Search))));
        assert!(page
            .iter()
            .any(|r| r.kind == Kind::Edit(Field::RemoveKey("tavily".into(), 1))));
        assert!(page
            .iter()
            .any(|r| r.kind == Kind::Edit(Field::RemoveService("tavily".into()))));
        for label in [
            "SERVICES",
            "Web search",
            "Web fetch",
            "QUICK ACTIONS",
            "CONFIGURATION",
        ] {
            assert!(!page.iter().any(|r| r.label == label), "{label}");
        }
        app.preferences.navigate(Page::WebProviders {
            service: Service::Search,
        });
        assert!(rows(&app).iter().any(|r| r.label == "tavily"));
        app.preferences.navigate(Page::AddWebProvider {
            service: Service::Fetch,
        });
        assert!(rows(&app)
            .iter()
            .any(|r| r.kind == Kind::ServiceOn("tavily".into(), Service::Fetch)));
    }

    /// Label and value of every row of the page shown.
    fn rows_of(app: &App) -> Vec<(String, String)> {
        rows(app).into_iter().map(|r| (r.label, r.value)).collect()
    }

    #[test]
    fn a_model_connection_is_access_only_and_request_controls_have_other_homes() {
        let mut app = app();
        with_router(&mut app);
        app.preferences.navigate(Page::Provider("9router".into()));
        let page = rows(&app);
        assert!(page
            .iter()
            .any(|r| r.kind == Kind::Edit(Field::BaseUrl("9router".into()))));
        for label in [
            "QUICK ACTIONS",
            "CONFIGURATION",
            "SERVICES",
            "Request timeout",
            "New-session fallback",
            "Browse models",
        ] {
            assert!(!page.iter().any(|r| r.label == label), "{label}");
        }
        app.preferences.navigate(Page::Runtime);
        assert!(rows(&app)
            .iter()
            .any(|r| r.kind == Kind::Edit(Field::Timeout("9router".into()))));
        app.preferences.navigate(Page::Models);
        app.preferences.location.provider = "9router".into();
        assert!(rows(&app)
            .iter()
            .any(|r| r.kind == Kind::Default("9router".into())));
    }

    #[test]
    fn add_connection_offers_search_and_fetch_vendors_and_routes_a_known_one_to_its_page() {
        let mut app = app();
        let mut d = super::super::test_driver("add-connection");
        app.providers["presets"] = json!([{"name":"openai","key_hint":"sk-…","needs_key":true}]);
        app.providers["providers"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"ollama","needs_key":false,"keys":0,"ready":0,"models":[]}));
        with_services(&mut app, json!([tavily()]));
        app.preferences.navigate(Page::AddProvider);
        let rows = rows(&app);
        let at = |label: &str| rows.iter().position(|r| r.label == label);
        assert!(at("MODEL PROVIDERS").unwrap() < at("SEARCH & FETCH").unwrap());
        assert!(at("tavily").is_none(), "already connected");
        let exa = &rows[at("exa").unwrap()];
        assert_eq!(exa.kind, Kind::AddService("exa".into()));
        assert_eq!(exa.note, "Exa · Search · Fetch");
        assert_eq!(rows[at("searxng").unwrap()].value, "Your own server");
        let ollama = &rows[at("ollama").unwrap()];
        assert_eq!(
            (ollama.kind.clone(), ollama.value.as_str()),
            (Kind::AddService("ollama".into()), "Already connected")
        );
        assert!(at("serpdive").is_none(), "owner, 2026-10-14: left out");

        // Photo 1 (owner, 2026-10-15): every vendor row is one table — the
        // name, what it needs, what it is — whatever the row says.
        let shown = ansi::plain(&render(&app, 140, 60).0.lines.join("\n"));
        let column = |name: &str, text: &str| {
            let line = shown
                .lines()
                .find(|l| {
                    l.trim_start_matches(['❯', ' '])
                        .starts_with(&format!("{name} "))
                })
                .unwrap_or_else(|| panic!("{name}: {shown}"));
            ansi::width(&line[..line.find(text).unwrap_or_else(|| panic!("{text}: {line}"))])
        };
        let note = column("exa", "Exa · Search");
        for (name, what) in [
            ("ollama", "Ollama Web Search"),
            ("searxng", "SearXNG · Search"),
            ("jina", "Jina AI"),
            ("brave", "Brave Search"),
        ] {
            assert_eq!(column(name, what), note, "{name}");
        }
        assert_eq!(
            column("ollama", "Already connected"),
            column("exa", "API key required")
        );

        // One connection, one key ring: a vendor connected for models gains
        // its services on that connection's page.
        open(&mut app, ollama, &mut d);
        assert_eq!(
            app.preferences.location.page,
            Page::Provider("ollama".into())
        );
        d.engine.shutdown();
    }

    #[test]
    fn the_provider_rows_say_who_serves_pinned_or_by_default() {
        let mut app = app();
        let value = |app: &App, svc| web_provider_row(app, svc).value;
        assert_eq!(value(&app, Service::Search), "First added · none yet");
        app.settings["web"] = json!({"search":"exa","fetch":"built-in reader"});
        assert_eq!(value(&app, Service::Search), "First added · exa");
        app.settings["configuration"]["web_search"]["provider"] = json!("tavily");
        app.settings["web"]["search"] = json!("unavailable — web_search.provider names tavily");
        assert_eq!(value(&app, Service::Search), "tavily (unavailable)");
        app.settings["configuration"]["web_fetch"]["provider"] = json!("jina");
        app.settings["web"]["fetch"] = json!("jina");
        assert_eq!(value(&app, Service::Fetch), "jina");
    }

    /// The 9router connection of these tests: search through `ag`, `glm` kept
    /// beside it, fetch off with `exa` kept.
    fn router() -> Value {
        json!({"name":"9router","api":"9router","title":"9router",
            "base_url":"http://localhost:20128/v1","fetch_url":null,
            "base_url_set":null,"fetch_url_set":null,
            "search":{"added":2,"route":"ag"},"fetch":null,
            "routes":{"search":["ag","glm"],"fetch":["exa"]},"zone":null,
            "keys":1,"ready":1,"keys_list":[]})
    }

    fn with_router(app: &mut App) {
        app.providers["providers"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"9router","needs_key":true,"keys":1,"ready":1,"models":[]}));
        with_services(app, json!([router()]));
        app.settings["web"] = json!({"search":"9router (ag)","fetch":"built-in reader"});
    }

    /// The message a sent request will show once the engine says it worked.
    fn sent(app: &App) -> Vec<String> {
        app.awaiting
            .values()
            .filter_map(|r| match r {
                Awaiting::Preferences(Request {
                    operation: Operation::Service(message),
                    ..
                }) => Some(message.clone()),
                _ => None,
            })
            .collect()
    }

    /// Owner, 2026-10-15: a route added is kept, to switch back to; the one in
    /// use is marked On in the list itself — no separate status row.
    #[test]
    fn tools_lists_exact_gateway_providers_and_marks_the_selection() {
        let mut app = app();
        with_router(&mut app);
        app.preferences.navigate(Page::WebProviders {
            service: Service::Search,
        });
        assert_eq!(app.preferences.location.page.tab(), 5);
        assert_eq!(app.preferences.location.page.parent(), Some(Page::Tools));
        let page = rows_of(&app);
        assert!(page.contains(&("9router:ag".into(), "In use · default".into())));
        assert!(page.contains(&("9router:glm".into(), "Use ↵ · Del removes".into())));
        assert!(page.iter().any(|(label, _)| label == "Add provider"));
        app.preferences.navigate(Page::WebProviders {
            service: Service::Fetch,
        });
        assert!(rows_of(&app).contains(&("9router:exa".into(), "Use ↵ · Del removes".into())));
        assert!(rows_of(&app).contains(&(pin_default(Service::Fetch).into(), "Chosen".into())));
    }

    #[test]
    fn choosing_a_kept_route_sends_an_exact_checked_selection() {
        let mut app = app();
        let mut d = super::super::test_driver("route-use");
        with_router(&mut app);
        app.preferences.navigate(Page::WebProviders {
            service: Service::Search,
        });
        let row = rows(&app)
            .into_iter()
            .find(|r| r.label == "9router:glm")
            .unwrap();
        open(&mut app, &row, &mut d);
        assert_eq!(sent(&app), ["Web search: 9router:glm chosen."]);
        assert_eq!(
            app.settings["web"]["search"], "9router (ag)",
            "not optimistic before ACK"
        );
        d.engine.shutdown();
    }

    #[test]
    fn delete_takes_a_kept_route_off_the_list_but_never_the_one_in_use() {
        let mut app = app();
        let mut d = super::super::test_driver("route-forget");
        with_router(&mut app);
        app.preferences.navigate(Page::WebProviders {
            service: Service::Search,
        });
        let at = |app: &App, label: &str| rows(app).iter().position(|r| r.label == label).unwrap();
        app.preferences.location.row = at(&app, "9router:ag");
        assert!(hint(&app).contains("Del remove route"));
        app.on_key(Key::Delete, &mut d);
        assert!(sent(&app).is_empty(), "the route in use stays");
        app.preferences.location.row = at(&app, "9router:glm");
        app.on_key(Key::Delete, &mut d);
        assert_eq!(sent(&app), ["glm removed from 9router's search routes."]);
        d.engine.shutdown();
    }

    /// Adding a route offers what the gateway lists that is not kept yet, and
    /// a way to type one it serves unlisted (9router 0.5.99 lists no chat
    /// model's search, `ag` among them).
    #[test]
    fn adding_a_route_in_tools_is_empty_without_catalog_or_examples_and_only_keeps() {
        let mut app = app();
        let mut d = super::super::test_driver("service-route");
        with_router(&mut app);
        app.preferences.offered = json!({"routes":{"search":["exa","glm"]}});
        app.preferences.navigate(Page::AddWebProvider {
            service: Service::Search,
        });
        let row = rows(&app)
            .into_iter()
            .find(|r| r.label == "9router")
            .unwrap();
        open(&mut app, &row, &mut d);
        assert!(
            app.awaiting.is_empty(),
            "opening Add sends no catalog request"
        );
        assert_eq!(
            app.preferences.location.page,
            Page::WebProviders {
                service: Service::Search
            }
        );
        let editor = app.preferences.editor.as_ref().unwrap();
        assert_eq!(editor.title, "Add a search route");
        assert!(editor.text.is_empty() && editor.choices.is_empty());
        let shown = ansi::plain(&render(&app, 120, 40).0.lines.join("\n"));
        assert!(
            !shown.contains("exa") && !shown.contains("glm") && !shown.contains("e.g."),
            "{shown}"
        );
        app.preferences.editor.as_mut().unwrap().text = "exa".into();
        save_editor(&mut app, &mut d);
        assert_eq!(
            sent(&app),
            ["9router: exa checked and kept. Choose it in the list to use it for search."]
        );
        d.engine.shutdown();
    }

    /// A check says which route it went through, passed or failed alike.
    #[test]
    fn a_selection_ack_updates_the_exact_pin_without_reopening_a_superseded_page() {
        let mut app = app();
        with_router(&mut app);
        let page = Page::WebProviders {
            service: Service::Search,
        };
        let session = app.session;
        app.preferences.navigate(Page::Connections);
        ack(
            &mut app,
            Request {
                token: 1,
                session,
                origin: page,
                editor: None,
                operation: Operation::Service("Web search: 9router:ag chosen.".into()),
                before: None,
            },
            true,
            None,
            Some(json!({"web_pins":{"search":"9router:ag","fetch":null}})),
        );
        assert_eq!(
            app.settings["configuration"]["web_search"]["provider"],
            "9router:ag"
        );
        assert_eq!(app.preferences.location.page, Page::Connections);
    }

    /// Switching a service off asks first and opens on keeping it on; the
    /// removal of a connection does the same (it opened on Remove, labelled
    /// "Remove key", until 2026-10-15).
    #[test]
    fn removing_an_account_asks_first_and_opens_on_keeping_it() {
        let mut app = app();
        let mut d = super::super::test_driver("service-off");
        with_services(&mut app, json!([tavily()]));
        app.preferences.navigate(Page::Provider("tavily".into()));
        let remove = rows(&app)
            .into_iter()
            .find(|r| r.label == "Remove connection")
            .unwrap();
        open(&mut app, &remove, &mut d);
        assert_eq!(app.preferences.editor.as_ref().unwrap().button, 1);
        let shown = ansi::plain(&render(&app, 120, 40).0.lines.join("\n"));
        assert!(
            shown.contains("Remove connection")
                && shown.contains("Keep it")
                && !shown.contains("Remove key"),
            "{shown}"
        );
        d.engine.shutdown();
    }

    #[test]
    fn removing_the_last_tool_provider_keeps_its_account() {
        let mut app = app();
        let mut d = super::super::test_driver("service-last");
        with_services(&mut app, json!([tavily()]));
        app.settings["web"]["search"] = json!("other");
        app.preferences.navigate(Page::WebProviders {
            service: Service::Search,
        });
        app.preferences.location.row = rows(&app).iter().position(|r| r.label == "tavily").unwrap();
        app.on_key(Key::Delete, &mut d);
        assert_eq!(
            sent(&app),
            ["tavily removed from this tool. Its account stays."]
        );
        assert!(service_of(&app, "tavily").is_some());
        d.engine.shutdown();
    }

    #[test]
    fn model_connection_form_keeps_endpoint_and_credentials_local_until_explicit_connect() {
        let mut app = app();
        let mut driver = super::super::test_driver("model-account-form");
        app.providers["presets"] = json!([{"name":"cloudflare","needs_key":true,"base_url":"","url_hint":"Your account's Workers AI URL","key_hint":"Workers AI token"}]);
        app.preferences.navigate(Page::Setup("cloudflare".into()));
        app.preferences.setup = Some(ProviderDraft::model("cloudflare"));
        let labels: Vec<_> = rows(&app).into_iter().map(|r| r.label).collect();
        assert_eq!(
            labels,
            [
                "NOT CONNECTED YET",
                "Connection name",
                "API base URL",
                "Key name",
                "API key",
                "Connect"
            ]
        );
        let key = rows(&app)
            .into_iter()
            .find(|r| matches!(r.kind, Kind::Edit(Field::SetupKey)))
            .unwrap();
        open_editor(&mut app, Field::SetupKey, &key);
        app.preferences.editor.as_mut().unwrap().text = "private-test-token".into();
        save_editor(&mut app, &mut driver);
        assert!(app.preferences.pending.is_none());
        assert_eq!(
            app.preferences.setup.as_ref().unwrap().key,
            "private-test-token"
        );
        // After editing API key, return to the setup form without auto-opening
        // another editor or auto-submitting; validation runs only on Connect.
        assert!(app.preferences.editor.is_none());
        let connect = rows(&app)
            .into_iter()
            .find(|r| r.kind == Kind::ConnectModel)
            .unwrap();
        open(&mut app, &connect, &mut driver);
        assert!(
            app.preferences.pending.is_none(),
            "a missing account URL must not send credentials"
        );
        let shown = ansi::plain(&render(&app, 120, 40).0.lines.join("\n"));
        assert!(!shown.contains("private-test-token"));
        driver.engine.shutdown();
    }

    /// A preset with an address of its own opens on its key; editing fields
    /// keeps the user on the setup form until explicit Connect, and Esc inside
    /// a field editor closes only that editor (1-step back) without discarding
    /// the draft.
    #[test]
    fn a_preset_with_its_own_address_asks_only_for_the_key() {
        let mut app = app();
        let mut driver = super::super::test_driver("model-key-only");
        app.providers["presets"] = json!([
            {"name":"moonshot","needs_key":true,"base_url":"https://api.moonshot.ai/v1","url_hint":"","key_hint":"key"},
            {"name":"cloudflare","needs_key":true,"base_url":"","url_hint":"Your account's URL","key_hint":"token"}
        ]);
        // Chosen from the list, shown on the field it needs, opened by Enter.
        let open_preset = |app: &mut App, driver: &mut Driver, name: &str| {
            app.preferences.navigate(Page::AddProvider);
            let row = Row::new(Kind::AddPreset(name.into()), name, String::new());
            open(app, &row, driver);
            assert!(app.preferences.editor.is_none(), "the form is shown first");
            let at = rows(app)
                .into_iter()
                .nth(app.preferences.location.row)
                .unwrap();
            open(app, &at, driver);
            app.preferences.editor.as_ref().map(|e| e.field.clone())
        };
        assert_eq!(
            open_preset(&mut app, &mut driver, "moonshot"),
            Some(Field::SetupKey)
        );
        // Pressing Esc while editing a Setup field closes only the editor and stays on Setup.
        assert!(key(&mut app, &Key::Esc, &mut driver));
        assert!(app.preferences.editor.is_none());
        assert_eq!(
            app.preferences.location.page,
            Page::Setup("moonshot".into())
        );
        // Re-open key editor and save: stays on form focused on Connect (no premature auto-submit).
        let key_row = rows(&app)
            .into_iter()
            .find(|r| matches!(r.kind, Kind::Edit(Field::SetupKey)))
            .unwrap();
        open(&mut app, &key_row, &mut driver);
        app.preferences.editor.as_mut().unwrap().text = "test-key".into();
        save_editor(&mut app, &mut driver);
        assert!(
            app.preferences.pending.is_none(),
            "key save must stay on form until Connect is explicitly pressed"
        );
        let connect_row = rows(&app)
            .into_iter()
            .nth(app.preferences.location.row)
            .unwrap();
        assert_eq!(connect_row.kind, Kind::ConnectModel);
        open(&mut app, &connect_row, &mut driver);
        assert!(
            app.preferences.pending.is_some(),
            "explicit Connect submits the connection"
        );
        app.preferences.pending = None;
        assert_eq!(
            open_preset(&mut app, &mut driver, "cloudflare"),
            Some(Field::SetupUrl)
        );
        app.preferences.editor.as_mut().unwrap().text =
            "https://api.cloudflare.com/client/v4/accounts/a/ai/v1".into();
        save_editor(&mut app, &mut driver);
        assert!(
            app.preferences.pending.is_none(),
            "nothing sent before Connect"
        );
        assert!(
            app.preferences.editor.is_none(),
            "URL save returns to setup form instead of forcing API key editor"
        );
        let cf_key = rows(&app)
            .into_iter()
            .find(|r| matches!(r.kind, Kind::Edit(Field::SetupKey)))
            .unwrap();
        open(&mut app, &cf_key, &mut driver);
        app.preferences.editor.as_mut().unwrap().text = "test-token".into();
        save_editor(&mut app, &mut driver);
        assert!(app.preferences.pending.is_none());
        let cf_connect = rows(&app)
            .into_iter()
            .find(|r| r.kind == Kind::ConnectModel)
            .unwrap();
        open(&mut app, &cf_connect, &mut driver);
        assert!(app.preferences.pending.is_some());
        driver.engine.shutdown();
    }

    #[test]
    fn a_service_setup_asks_for_what_is_missing_before_it_checks_anything() {
        let mut app = app();
        let mut d = super::super::test_driver("service-setup");
        app.preferences.navigate(Page::AddProvider);
        let exa = rows(&app).into_iter().find(|r| r.label == "exa").unwrap();
        open(&mut app, &exa, &mut d);
        assert_eq!(app.preferences.location.page, Page::Setup("exa".into()));
        assert!(app.preferences.editor.is_none(), "the form is shown first");
        assert_eq!(
            rows(&app)[app.preferences.location.row].kind,
            Kind::Edit(Field::SetupKey),
            "a keyed vendor starts on its key"
        );
        let labels: Vec<String> = rows(&app).into_iter().map(|r| r.label).collect();
        assert_eq!(
            labels,
            [
                "NOT SAVED YET",
                "Base URL",
                "Key name",
                "API key",
                "Save account"
            ]
        );
        // Connect with no key goes back to the key, sends nothing.
        connect_service(&mut app, &mut d);
        assert_eq!(app.preferences.pending, None);
        assert_eq!(
            app.preferences.editor.as_ref().map(|e| e.field.clone()),
            Some(Field::SetupKey)
        );
        // SearXNG starts with the address of the person's own server.
        app.preferences.editor = None;
        app.preferences.navigate(Page::AddProvider);
        let searxng = rows(&app)
            .into_iter()
            .find(|r| r.label == "searxng")
            .unwrap();
        open(&mut app, &searxng, &mut d);
        assert_eq!(
            rows(&app)[app.preferences.location.row].kind,
            Kind::Edit(Field::SetupUrl)
        );
        app.preferences.editor = None;
        assert!(
            !rows(&app).iter().any(|r| r.label == "API key"),
            "SearXNG takes no key"
        );
        d.engine.shutdown();
    }

    /// Unpinned is a choice of its own in Tools › Web search/fetch › Provider —
    /// the first connection is never shown chosen while nothing is pinned.
    #[test]
    fn a_web_tools_provider_has_an_explicit_default_and_no_connection_editor() {
        let mut app = app();
        let mut fetching = tavily();
        fetching["fetch"] = json!({"added":3,"route":null});
        with_services(&mut app, json!([fetching]));
        app.preferences.navigate(Page::Tools);
        assert_eq!(
            web_provider_row(&app, Service::Fetch).kind,
            Kind::Navigate(Page::WebProviders {
                service: Service::Fetch
            })
        );
        app.preferences.navigate(Page::WebProviders {
            service: Service::Fetch,
        });
        assert!(rows_of(&app).contains(&(pin_default(Service::Fetch).into(), "Chosen".into())));
        assert!(rows_of(&app).contains(&("tavily".into(), "Use ↵ · Del removes".into())));
        app.settings["configuration"]["web_fetch"]["provider"] = json!("tavily");
        assert!(rows_of(&app).contains(&("tavily".into(), "Chosen".into())));
    }

    /// The SERP zones are the account's, asked when the row opens.
    #[test]
    fn the_serp_zone_is_chosen_from_what_the_account_lists_now() {
        let mut app = app();
        let mut d = super::super::test_driver("service-zone");
        let mut bright = tavily();
        bright["name"] = json!("brightdata");
        bright["api"] = json!("brightdata");
        bright["zone"] = json!("serp_api1");
        with_services(&mut app, json!([bright]));
        app.preferences.navigate(Page::WebProviders {
            service: Service::Search,
        });
        let zone = rows(&app)
            .into_iter()
            .find(|r| r.label == "brightdata SERP zone")
            .unwrap();
        assert_eq!(zone.value, "serp_api1");
        open(&mut app, &zone, &mut d);
        assert!(
            app.preferences.editor.is_none(),
            "nothing offered before the account answers"
        );
        assert!(app.awaiting.values().any(|a| matches!(
            a,
            Awaiting::Preferences(Request {
                operation: Operation::Options(Field::ServiceZone(_)),
                ..
            })
        )));
        d.engine.shutdown();
    }

    /// A connection removed keeps its keys ("Its keys stay in the vault"), so
    /// setting it up again neither demands nor replaces them unless a new one
    /// is given.
    #[test]
    fn setting_up_a_vendor_whose_keys_stayed_in_the_vault_needs_no_key() {
        let mut app = app();
        let mut d = super::super::test_driver("service-setup-kept-key");
        for a in app.providers["adapters"].as_array_mut().unwrap() {
            if a["id"] == "exa" {
                a["keys"] = json!(1);
            }
        }
        app.preferences.navigate(Page::AddProvider);
        let exa = rows(&app).into_iter().find(|r| r.label == "exa").unwrap();
        open(&mut app, &exa, &mut d);
        assert_eq!(app.preferences.location.page, Page::Setup("exa".into()));
        assert!(app.preferences.editor.is_none(), "no key asked for");
        let key = rows(&app)
            .into_iter()
            .find(|r| r.label == "API key")
            .unwrap();
        assert_eq!(key.value, "[ 1 key in the vault ↵ ]");
        assert!(
            key.help.contains("used unless you give a new one"),
            "{}",
            key.help
        );
        connect_service(&mut app, &mut d);
        assert!(
            app.preferences.pending.is_some(),
            "checked and saved with the key the vault holds"
        );
        d.engine.shutdown();
    }

    /// Owner, 2026-10-11: the background log's disk limit sits with the
    /// terminal's, and the walk both searches share has a group of its own —
    /// each row its default and the help that says what it does; the five
    /// retired limits are nowhere.
    #[test]
    fn the_scan_limits_and_the_background_log_are_on_the_tools_page() {
        let mut app = app();
        app.preferences.navigate(Page::Tools);
        let rows = tools_rows(&app);
        let group = |heading: &str| {
            rows.iter()
                .position(|r| matches!(r.kind, Kind::Fact) && r.label == heading)
                .unwrap_or_else(|| panic!("no {heading} group"))
        };
        let row = |key: &str| {
            rows.iter()
                .position(|r| matches!(&r.kind, Kind::Edit(Field::Global(k)) if k == key))
                .unwrap_or_else(|| panic!("no {key} row"))
        };
        let terminal = group("TERMINAL (terminal_use)");
        let process_ctrl = group("PROCESS CONTROL (process_control)");
        let inspect = group("INSPECT FILES (inspect_file)");
        let log = row("terminal.max_background_log_size");
        assert!(terminal < log && log < process_ctrl && process_ctrl < inspect);
        assert_eq!(rows[log].value, "100MiB");
        let scan = group("FILE SCAN (find_files, search_text)");
        assert!(group("SEARCH TEXT (search_text)") < scan);
        for (key, value) in [
            ("scan.max_entries", "200000"),
            ("scan.max_depth", "32"),
            ("scan.regex_steps", "200000"),
        ] {
            let at = row(key);
            assert!(scan < at, "{key} sits in FILE SCAN");
            assert_eq!(rows[at].value, value, "{key}");
        }
        assert!(rows[row("scan.regex_steps")].help.contains("Safety fuse"));
        for page in [
            Page::Tools,
            Page::Generation,
            Page::Appearance,
            Page::Runtime,
            Page::Connections,
        ] {
            app.preferences.navigate(page.clone());
            for row in super::rows(&app) {
                if let Kind::Edit(Field::Global(key)) = &row.kind {
                    for retired in [
                        "tools.max_parallel",
                        "scan.respect_ignore",
                        "scan.hidden",
                        "checkpoint.keep_turns",
                        "attachments.snapshot_max_size",
                    ] {
                        assert_ne!(key, retired, "{page:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn tools_truncation_and_unlimited_are_visible_and_footer_is_isolated() {
        let mut app = app();
        app.preferences.navigate(Page::Tools);
        let rows = tools_rows(&app);
        for key in [
            "terminal.truncate_head_bytes",
            "terminal.truncate_tail_bytes",
            "process_control.truncate_head_bytes",
            "process_control.truncate_tail_bytes",
        ] {
            assert!(rows
                .iter()
                .any(|row| matches!(&row.kind, Kind::Edit(Field::Global(k)) if k == key)));
        }
        assert!(!rows.iter().any(|row| matches!(&row.kind, Kind::Edit(Field::Global(k)) if k.ends_with(".persisted_output"))));
        assert_eq!(rows.iter().find(|row| matches!(&row.kind, Kind::Edit(Field::Global(k)) if k == "questions.timeout")).unwrap().value, "UNLIMITED");
        for width in [40, 80, 160] {
            for height in [18, 30, 50] {
                let before = render(&app, width, height).0;
                notice(&mut app, &"Long error detail ".repeat(30), Tone::Error);
                let after = render(&app, width, height).0;
                let rule = |sink: &Sink| {
                    sink.lines.iter().rposition(|line| {
                        ansi::plain(line).contains("More below") || {
                            let plain = ansi::plain(line);
                            !plain.trim().is_empty() && plain.trim().chars().all(|c| c == '─')
                        }
                    })
                };
                assert_eq!(
                    rule(&before),
                    rule(&after),
                    "footer must not move with notice"
                );
                let error_row = after
                    .lines
                    .iter()
                    .position(|line| ansi::plain(line).contains("Error:"))
                    .unwrap();
                assert!(error_row > rule(&after).unwrap());
                assert!(after.lines.iter().all(|line| ansi::width(line) <= width));
                app.preferences.notice = None;
            }
        }
        notice(&mut app, "Working", Tone::Busy);
        app.preferences.notice.as_mut().unwrap().created -= std::time::Duration::from_secs(60);
        assert!(!app.preferences.expire_notice(Instant::now()));
        notice(&mut app, "Saved", Tone::Good);
        app.preferences.notice.as_mut().unwrap().created -= std::time::Duration::from_secs(60);
        assert!(app.preferences.expire_notice(Instant::now()));
    }

    fn app() -> App {
        let mut app = App::for_test_with(json!({
            "settings":{"provider":"alpha","model":"z-model","thinking":true},
            "models":[{"id":"z-model","thinking":true},{"id":"a-model"}],
            "knobs":[{"key":"thinking","label":"Thinking","kind":"bool","help":"Reason first"},
                {"key":"stop","label":"Stop sequences","kind":"text","help":"Up to four strings"},
                {"key":"temperature","label":"Temperature","kind":"float","help":"Randomness"}],
            "suppressed":[{"key":"temperature","reason":"Turn thinking off first","permanent":false}]
        }));
        app.providers = json!({"providers":[
            {"name":"zeta","needs_key":true,"keys":1,"ready":1,"models":[{"id":"zeta-b"},{"id":"zeta-a"}]},
            {"name":"alpha","needs_key":false,"keys":0,"ready":0,"models":[{"id":"z-model"},{"id":"a-model"}]}
        ]});
        with_services(&mut app, json!([]));
        app.panel = Panel::Settings;
        app
    }

    #[test]
    fn canonical_editing_matrix_covers_settings_secret_and_model_search_without_aliases() {
        let mut driver = super::super::test_driver("settings-editing-matrix");
        for secret in [false, true] {
            for case in super::super::editing::cases() {
                let mut app = app();
                app.preferences.editor = Some(Editor {
                    id: 1,
                    field: if secret {
                        Field::SetupKey
                    } else {
                        Field::Knob("stop".into())
                    },
                    title: "Edit".into(),
                    help: String::new(),
                    text: case.text.into(),
                    cursor: case.at,
                    editing: super::super::editing::State::default(),
                    choices: Vec::new(),
                    clearable: false,
                    button: 0,
                    confirm_apply_at: None,
                });
                for key in case.keys {
                    app.on_key(key, &mut driver);
                }
                let editor = app.preferences.editor.as_ref().unwrap();
                assert_eq!(editor.text, case.expected, "{} secret={secret}", case.name);
                let (sink, _) = render(&app, 100, 40);
                if secret && case.expected.len() > 2 {
                    assert!(
                        !sink.lines.join("\n").contains(case.expected),
                        "secret rendered"
                    );
                }
                app.preferences.back();
                assert!(app.preferences.editor.is_none());
            }
        }
        for case in super::super::editing::cases() {
            // On Settings › Models, Alt+R is the refresh-catalog shortcut even
            // while search has focus; redo is covered on other text fields.
            if case.keys.contains(&Key::Alt('r')) {
                continue;
            }
            let mut app = app();
            app.preferences.navigate(Page::Models);
            app.preferences.tabs = false;
            let loc = &mut app.preferences.location;
            loc.focus = ModelFocus::Search;
            loc.query = case.text.into();
            loc.cursor = case.at;
            for key in case.keys {
                app.on_key(key, &mut driver);
            }
            assert_eq!(
                app.preferences.location.query, case.expected,
                "search {}",
                case.name
            );
        }
        driver.engine.shutdown();
    }

    /// The engine's own vendor catalogue and status, with `services` listed.
    fn with_services(app: &mut App, services: Value) {
        let web = runeengine::settings::connections::list(&runeengine::settings::Settings::empty());
        app.providers["adapters"] = web["adapters"].clone();
        app.providers["web"] = web["web"].clone();
        app.providers["services"] = services;
    }

    /// A route that stops thinking only between tool calls says so where the
    /// person switches it off (measured 2026-10-14: Antigravity's Claude Sonnet
    /// 5.5 still thinks before answering with `reasoning_effort: none`).
    #[test]
    fn an_off_that_only_stops_thinking_between_tools_is_said_where_it_is_chosen() {
        let mut app = app();
        let row_note = |app: &App| {
            sampling_rows(app)
                .into_iter()
                .find(|row| row.label == "Thinking")
                .map(|row| (row.note, row.help))
                .unwrap()
        };
        let (note, help) = row_note(&app);
        assert!(!note.contains("between tools") && !help.contains("between tool"));
        // Where the engine's provider list carries each model's catalogue row.
        app.providers["providers"][1]["api"] = json!("9router");
        app.providers["providers"][1]["models"][0]["metadata"] =
            json!({"capabilities":{"reasoning":true,"thinkingOffType":"between_tools"}});
        let (note, help) = row_note(&app);
        assert!(note.contains("Off: between tools only"), "{note}");
        assert!(help.contains("still thinks before it answers"), "{help}");
    }

    #[test]
    fn router_off_is_described_as_a_request_and_cannot_disable_requests_low() {
        let mut app = app();
        let row_note = |app: &App| {
            sampling_rows(app)
                .into_iter()
                .find(|row| row.label == "Thinking")
                .map(|row| (row.note, row.help))
                .unwrap()
        };
        // Identical metadata on a different adapter never claims our policy.
        app.providers["providers"][1]["models"][0]["metadata"] =
            json!({"capabilities":{"reasoning":true,"thinkingCanDisable":false}});
        let (note, _) = row_note(&app);
        assert!(!note.contains("route default"), "{note}");
        app.providers["providers"][1]["api"] = json!("9router");
        let (note, help) = row_note(&app);
        assert!(note.contains("Off: route default"), "{note}");
        assert!(
            help.contains("cannot be disabled") && help.contains("Minimal is not offered"),
            "{help}"
        );
        // Cannot-disable decides the request even if an off-type is also given.
        app.providers["providers"][1]["models"][0]["metadata"] = json!({"capabilities":{
            "reasoning":true,"thinkingCanDisable":false,"thinkingOffType":"between_tools"}});
        assert!(row_note(&app).0.contains("route default"));
        for capability in [json!(true), Value::Null] {
            app.providers["providers"][1]["models"][0]["metadata"] = json!({"capabilities":{
                "reasoning":true,"thinkingCanDisable":capability}});
            let (note, help) = row_note(&app);
            assert!(note.contains("Off: route default"), "{note}");
            assert!(help.contains("leaving the route's default"), "{help}");
        }
    }

    #[test]
    fn router_alt_c_filters_minimal_by_capability_in_the_actual_editor() {
        for capability in [json!(false), json!(true), Value::Null] {
            let mut app = app();
            app.providers["providers"][1]["api"] = json!("9router");
            app.providers["providers"][1]["models"][0] = json!({
                "id":"z-model", "thinking":true,
                "reasoning_options":["off","minimal","high"],
                "metadata":{"capabilities":{"reasoning":true,"thinkingCanDisable":capability}}
            });
            let rows = model_config_rows(&app, "alpha", "z-model");
            let row = rows.iter().find(|row| row.label == "Reasoning").unwrap();
            let offers_minimal = capability != json!(false);
            assert_eq!(
                row.value.contains("minimal"),
                offers_minimal,
                "{}",
                row.value
            );
            assert!(
                row.help.contains(if offers_minimal {
                    "leaving the route's default"
                } else {
                    "omits reasoning_effort"
                }),
                "{}",
                row.help
            );
            let field = Field::ModelReasoning {
                provider: "alpha".into(),
                model: "z-model".into(),
            };
            open_editor(&mut app, field, row);
            let editor = app.preferences.editor.as_ref().unwrap();
            assert_eq!(
                editor.choices.iter().any(|level| level == "minimal"),
                offers_minimal
            );
            assert_eq!(editor.text.contains("minimal"), offers_minimal);
        }
    }

    /// A model added to or removed from the registry must show in the picker at
    /// once for the provider the user is working in, which reads the session's
    /// `models` snapshot rather than the registry. Before this, an add or a delete
    /// on the active provider stayed invisible until the next launch.
    #[test]
    fn a_registry_change_reaches_the_active_provider_snapshot_without_a_restart() {
        let mut app = app(); // active provider is "alpha", snapshot has 2 models
        assert_eq!(app.settings["models"].as_array().unwrap().len(), 2);

        // The engine answers a delete with the registry as it now stands.
        app.providers = json!({"providers":[
            {"name":"zeta","needs_key":true,"keys":1,"ready":1,"models":[{"id":"zeta-b"},{"id":"zeta-a"}]},
            {"name":"alpha","needs_key":false,"keys":0,"ready":0,"models":[{"id":"a-model"}]}
        ]});
        app.sync_active_models();
        let ids: Vec<&str> = app.settings["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["id"].as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["a-model"],
            "the deleted model must be gone from the active snapshot at once"
        );

        // And an add reaches it the same way.
        app.providers = json!({"providers":[
            {"name":"zeta","needs_key":true,"keys":1,"ready":1,"models":[{"id":"zeta-b"}]},
            {"name":"alpha","needs_key":false,"keys":0,"ready":0,"models":[{"id":"a-model"},{"id":"new-model"}]}
        ]});
        app.sync_active_models();
        let ids: Vec<&str> = app.settings["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["id"].as_str())
            .collect();
        assert!(
            ids.contains(&"new-model"),
            "an added model must appear without a restart"
        );
    }

    #[test]
    fn ack_reloads_runtime_configuration_live() {
        let mut app = app();
        let request = Request {
            token: 1234,
            session: app.session,
            origin: Page::Tools,
            editor: None,
            operation: Operation::Setting(Some("config.tools.max_actions_per_response".into())),
            before: None,
        };
        ack(
            &mut app,
            request,
            true,
            None,
            Some(json!({"settings": {"model": "m", "provider": "p"}})),
        );
        assert_eq!(app.preferences.pending, None);
        app.preferences.serial = 2000;
        app.preferences.pending = Some(2000);
        notice(&mut app, "Newest operation", Tone::Busy);
        ack(
            &mut app,
            Request {
                token: 1999,
                session: Some(1),
                origin: Page::Tools,
                editor: None,
                operation: Operation::Setting(Some("permissions.timeout".into())),
                before: None,
            },
            false,
            Some("Old failure".into()),
            None,
        );
        assert_eq!(app.preferences.pending, Some(2000));
        assert_eq!(
            app.preferences.notice.as_ref().unwrap().text,
            "Newest operation"
        );
    }

    #[test]
    fn escape_returns_one_level_and_restores_the_parent_selection() {
        let mut app = app();
        let mut d = super::super::test_driver("preferences-back");
        app.preferences.location.row = 2;
        app.preferences.navigate(Page::Connections);
        app.preferences.location.row = 2;
        app.preferences.navigate(Page::Provider("zeta".into()));
        let row = rows(&app)
            .into_iter()
            .find(|r| matches!(r.kind, Kind::Edit(Field::Key(_))))
            .unwrap();
        open(&mut app, &row, &mut d);
        for expected in [
            Page::Provider("zeta".into()),
            Page::Connections,
            Page::Overview,
        ] {
            app.on_key(Key::Esc, &mut d);
            assert_eq!(app.preferences.location.page, expected);
            assert_eq!(app.panel, Panel::Settings);
        }
        assert_eq!(app.preferences.location.row, 2);
        app.on_key(Key::Esc, &mut d);
        assert_eq!(app.panel, Panel::None);
        d.engine.shutdown();
    }

    #[test]
    fn every_nested_route_has_its_actual_parent_even_when_opened_directly() {
        for (page, parent) in [
            (Page::Provider("openai".into()), Page::Connections),
            (Page::Setup("openai".into()), Page::AddProvider),
            (Page::Themes, Page::Appearance),
        ] {
            let mut state = State::default();
            state.navigate(page);
            assert!(state.back());
            assert_eq!(state.location.page, parent);
        }
    }

    #[test]
    fn models_are_sorted_inside_contiguous_provider_groups_even_after_search() {
        let mut app = app();
        app.preferences.navigate(Page::Models);
        let providers = provider_list(&app)
            .into_iter()
            .map(|p| p["name"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(providers, ["alpha", "zeta"]);
        for (provider, ids) in [
            ("alpha", vec!["a-model", "z-model"]),
            ("zeta", vec!["zeta-a", "zeta-b"]),
        ] {
            app.preferences.location.provider = provider.into();
            let pairs = rows(&app)
                .into_iter()
                .filter_map(|r| match r.kind {
                    Kind::Model { provider, id } => Some((provider, id)),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                pairs,
                ids.into_iter()
                    .map(|id| (provider.into(), id.into()))
                    .collect::<Vec<_>>()
            );
        }
        app.preferences.location.query = "zeta-b".into();
        let rs = rows(&app);
        assert_eq!(
            rs.iter()
                .filter(|r| matches!(r.kind, Kind::Model { .. }))
                .count(),
            1
        );
        assert!(rs
            .iter()
            .filter_map(|r| match &r.kind {
                Kind::Model { provider, .. } => Some(provider),
                _ => None,
            })
            .all(|p| p == "zeta"));
    }

    #[test]
    fn all_providers_option_groups_models_by_provider_and_updates_header_dynamically() {
        let mut app = app();
        app.preferences.navigate(Page::Models);
        app.preferences.location.provider = "all".into();
        let rs = rows(&app);
        let facts: Vec<&str> = rs
            .iter()
            .filter(|r| matches!(r.kind, Kind::Fact))
            .map(|r| r.label.as_str())
            .collect();
        assert_eq!(facts, ["alpha", "zeta"]);

        let models: Vec<(&str, &str)> = rs
            .iter()
            .filter_map(|r| match &r.kind {
                Kind::Model { provider, id } => Some((provider.as_str(), id.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            models,
            [
                ("alpha", "a-model"),
                ("alpha", "z-model"),
                ("zeta", "zeta-a"),
                ("zeta", "zeta-b")
            ]
        );

        // Global search filters across all providers
        app.preferences.location.query = "zeta-a".into();
        let rs_search = rows(&app);
        let found: Vec<&str> = rs_search
            .iter()
            .filter_map(|r| match &r.kind {
                Kind::Model { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(found, ["zeta-a"]);
        assert!(rs_search.iter().any(|r| r.label == "zeta"));
        assert!(!rs_search.iter().any(|r| r.label == "alpha"));

        // Render check: No underline (\x1b[4m) on tabs, active session sub-title present, no duplicate box
        let (sink, _) = render(&app, 100, 32);
        let full_rendered = sink.lines.join("\n");
        assert!(!full_rendered.contains("\x1b[4m"));
        assert!(full_rendered.contains("Active session"));
        assert!(!full_rendered.contains("ACTIVE MODEL / THIS SESSION"));

        // Section headings (e.g. in Connections) do not have "─" trailing rule
        app.preferences.navigate(Page::Connections);
        let (conn_sink, _) = render(&app, 100, 32);
        for line in &conn_sink.lines {
            if line.contains("CONNECTIONS") {
                assert!(!line.contains('─'));
            }
        }
        let header = conn_sink
            .lines
            .iter()
            .find(|l| l.contains("Provider") && l.contains("Keys"))
            .expect("header row");
        let plain_header = ansi::plain(header);
        assert!(plain_header.contains("Keys"));
        let prov_row = conn_sink
            .lines
            .iter()
            .find(|l| l.contains("alpha"))
            .expect("provider row");
        let plain_row = ansi::plain(prov_row);
        // Keys count is centered under "Keys"
        assert!(plain_row.contains(" 1  ") || plain_row.contains(" 0  "));
    }

    #[test]
    fn print_connections_visual() {
        let mut app = app();
        app.preferences.navigate(Page::Connections);
        let (sink, _) = render(&app, 120, 30);
        println!("\n=== VISUAL CONNECTIONS RENDER ===");
        for line in &sink.lines {
            let plain = ansi::plain(line);
            if plain.contains("Provider")
                || plain.contains("alpha")
                || plain.contains("zeta")
                || plain.contains("Add connection")
            {
                println!("{}", plain);
            }
        }
        println!("=== END VISUAL RENDER ===\n");
    }

    #[test]
    fn settings_never_consumes_or_modifies_the_conversation_draft_or_mode() {
        let mut app = app();
        let mut d = super::super::test_driver("preferences-draft");
        app.input = "keep my conversation draft".into();
        app.cursor = 5;
        for key in [
            Key::Char('x'),
            Key::Paste("file.txt".into()),
            Key::Backspace,
            Key::Delete,
            Key::Tab,
            Key::Right,
            Key::Tab,
        ] {
            app.on_key(key, &mut d);
        }
        assert_eq!(app.input, "keep my conversation draft");
        assert_eq!(app.cursor, 5);
        assert_eq!(app.mode, "ask");
        d.engine.shutdown();
    }

    #[test]
    fn all_pages_fit_small_and_large_terminals_with_a_matching_hit_map() {
        let mut app = app();
        with_router(&mut app);
        for page in [
            Page::Overview,
            Page::Models,
            Page::Generation,
            Page::Connections,
            Page::Provider("zeta".into()),
            Page::Provider("tavily".into()),
            Page::AddProvider,
            Page::WebProviders {
                service: Service::Search,
            },
            Page::WebProviders {
                service: Service::Fetch,
            },
            Page::AddWebProvider {
                service: Service::Search,
            },
            Page::AddWebProvider {
                service: Service::Fetch,
            },
            Page::Runtime,
            Page::Appearance,
            Page::Themes,
            Page::Tools,
        ] {
            app.preferences.navigate(page);
            for width in [20, 40, 72, 100, 140] {
                for height in [8, 12, 24, 40] {
                    let (sink, cursor) = render(&app, width, height);
                    assert_eq!(sink.lines.len(), height);
                    assert_eq!(sink.owner.len(), height);
                    assert!(sink.lines.iter().all(|l| ansi::width(l) <= width));
                    assert!(cursor.is_none_or(|(r, c)| r <= height && c <= width));
                }
            }
        }
    }

    #[test]
    fn editor_masks_credentials_and_is_cancelled_before_its_page() {
        let mut app = app();
        let mut d = super::super::test_driver("preferences-secret");
        app.preferences.navigate(Page::Provider("zeta".into()));
        let row = rows(&app)
            .into_iter()
            .find(|r| matches!(r.kind, Kind::Edit(Field::Key(_))))
            .unwrap();
        open(&mut app, &row, &mut d);
        // Step 1: Input humanist key name
        app.on_key(Key::Paste("Work Key".into()), &mut d);
        app.on_key(Key::Enter, &mut d);
        // Step 2: Input secret key value
        app.on_key(Key::Paste("sk-test-secret-never-render".into()), &mut d);
        for (width, height) in [(20, 8), (40, 12), (100, 32)] {
            let (sink, cursor) = render(&app, width, height);
            let text = ansi::plain(&sink.lines.join("\n"));
            assert!(!text.contains("sk-test-secret"));
            assert!(text.contains('•'));
            assert!(cursor.is_some());
        }
        app.on_key(Key::Esc, &mut d);
        assert!(app.preferences.editor.is_none());
        assert_eq!(app.preferences.location.page, Page::Provider("zeta".into()));
        app.preferences.navigate(Page::Generation);
        let row = rows(&app)
            .into_iter()
            .find(|r| r.kind == Kind::Edit(Field::Knob("stop".into())))
            .unwrap();
        open(&mut app, &row, &mut d);
        app.on_key(Key::Ctrl('y'), &mut d);
        app.on_key(Key::Ctrl('_'), &mut d);
        assert!(
            app.preferences.editor.as_ref().unwrap().text.is_empty(),
            "secret editor history crossed a field boundary"
        );
        d.engine.shutdown();
    }

    #[test]
    fn failed_save_retains_the_field_and_late_ack_cannot_close_a_new_editor() {
        let mut app = app();
        let mut d = super::super::test_driver("preferences-ack");
        app.preferences.navigate(Page::Generation);
        let row = rows(&app)
            .into_iter()
            .find(|r| r.kind == Kind::Edit(Field::Knob("stop".into())))
            .unwrap();
        open(&mut app, &row, &mut d);
        let e = app.preferences.editor.as_mut().unwrap();
        e.text = "a,b,c,d,e".into();
        e.cursor = e.text.len();
        let id = e.id;
        let request = Request {
            token: 100,
            session: app.session,
            origin: Page::Generation,
            editor: Some(id),
            operation: Operation::Setting(None),
            before: None,
        };
        ack(
            &mut app,
            request.clone(),
            false,
            Some("invalid: at most four stop sequences".into()),
            None,
        );
        assert_eq!(app.preferences.editor.as_ref().unwrap().text, "a,b,c,d,e");
        assert_eq!(
            app.preferences.notice.as_ref().unwrap().tone as u8,
            Tone::Error as u8
        );
        app.preferences.back();
        open(&mut app, &row, &mut d);
        let new = app.preferences.editor.as_ref().unwrap().id;
        let data = app.settings.clone();
        ack(&mut app, request, true, None, Some(data));
        assert_eq!(app.preferences.editor.as_ref().unwrap().id, new);
        d.engine.shutdown();
    }

    #[test]
    fn key_removal_defaults_to_keep_and_requires_an_explicit_confirmation() {
        let mut app = app();
        let mut d = super::super::test_driver("preferences-remove");
        app.preferences.navigate(Page::Provider("zeta".into()));
        let row = rows(&app)
            .into_iter()
            .find(|r| matches!(r.kind, Kind::Edit(Field::RemoveKey(..))))
            .unwrap();
        open(&mut app, &row, &mut d);
        assert_eq!(app.preferences.editor.as_ref().unwrap().button, 1);
        app.on_key(Key::Enter, &mut d);
        assert!(app.preferences.editor.is_none());
        assert!(app.awaiting.is_empty());
        d.engine.shutdown();
    }

    #[test]
    fn key_removal_when_confirmed_sends_drop_key() {
        let mut app = app();
        let mut d = super::super::test_driver("preferences-remove-confirm");
        app.preferences.navigate(Page::Provider("zeta".into()));
        let row = rows(&app)
            .into_iter()
            .find(|r| matches!(r.kind, Kind::Edit(Field::RemoveKey(..))))
            .unwrap();
        open(&mut app, &row, &mut d);
        assert_eq!(app.preferences.editor.as_ref().unwrap().button, 1);
        // Move focus to Button 0 ("Remove key")
        app.on_key(Key::Up, &mut d);
        assert_eq!(app.preferences.editor.as_ref().unwrap().button, 0);
        // Press Enter to confirm removal
        app.on_key(Key::Enter, &mut d);
        assert!(app.preferences.editor.is_none());
        assert_eq!(
            app.awaiting.len(),
            1,
            "Must have dispatched ProviderDropKey"
        );
        assert!(app.awaiting.values().any(|a| matches!(
            a,
            Awaiting::Preferences(Request {
                operation: Operation::Registry(ref msg),
                ..
            }) if msg == "API key removed."
        )));
        d.engine.shutdown();
    }

    #[test]
    fn errors_are_actionable_without_exposing_provider_response_bodies() {
        let mut app = app();
        let origin = Page::Provider("zeta".into());
        app.preferences.navigate(origin.clone());
        ack(
            &mut app,
            Request {
                token: 1,
                session: Some(1),
                origin,
                editor: None,
                operation: Operation::Probe("zeta".into()),
                before: None,
            },
            false,
            Some("provider: HTTP 401: secret-server-message".into()),
            None,
        );
        let shown = ansi::plain(&render(&app, 100, 32).0.lines.join("\n"));
        assert!(shown.contains("HTTP 401"));
        assert!(shown.contains("Update the key"));
        assert!(!shown.contains("secret-server-message"));
    }
    #[test]
    fn overview_arrows_follow_the_visible_grid_and_do_not_wrap_edges() {
        let mut app = app();
        let mut d = super::super::test_driver("preferences-grid");
        app.preferences.width = 100;
        app.preferences.height = 40;
        for (key, row) in [
            (Key::Down, 2),
            (Key::Right, 3),
            (Key::Up, 1),
            (Key::Left, 0),
            (Key::Left, 0),
        ] {
            app.on_key(key, &mut d);
            assert_eq!(app.preferences.location.row, row);
        }
        app.preferences.width = 40;
        app.on_key(Key::Down, &mut d);
        assert_eq!(app.preferences.location.row, 1);
        app.on_key(Key::Right, &mut d);
        assert_eq!(app.preferences.location.row, 1);
        d.engine.shutdown();
    }

    #[test]
    fn model_focus_and_search_cursor_do_not_reset_selection_on_horizontal_keys() {
        let mut app = app();
        let mut d = super::super::test_driver("preferences-model-focus");
        app.preferences.navigate(Page::Models);
        app.on_key(Key::Down, &mut d);
        let selected = app.preferences.location.row;
        app.on_key(Key::Right, &mut d);
        assert_eq!(app.preferences.location.row, selected);
        app.on_key(Key::Left, &mut d);
        assert_eq!(app.preferences.location.focus, ModelFocus::Providers);
        app.on_key(Key::Down, &mut d);
        assert_eq!(model_provider(&app), "zeta");
        app.on_key(Key::Right, &mut d);
        app.on_key(Key::Char('z'), &mut d);
        app.on_key(Key::Down, &mut d);
        app.on_key(Key::Down, &mut d);
        let selected = app.preferences.location.row;
        app.on_key(Key::Alt('f'), &mut d);
        app.on_key(Key::Left, &mut d);
        assert_eq!(app.preferences.location.row, selected);
        assert_eq!(app.preferences.location.cursor, 0);
        d.engine.shutdown();
    }

    #[test]
    fn selection_uses_chevrons_and_transparent_cards_and_terminal_has_no_mouse_toggle() {
        let mut app = app();
        let rs = rows(&app);
        let line = card(&rs[0], true, 44).join("");
        assert!(!line.contains("\x1b[48;"));
        assert!(!line.contains('▌'));
        assert!(line.contains('❯'));
        app.preferences.navigate(Page::Appearance);
        assert!(rows(&app)
            .iter()
            .all(|r| !r.label.to_lowercase().contains("mouse")));
        let view = ansi::plain(&render(&app, 100, 32).0.lines.join("\n"));
        assert!(!view.contains('✓'));
    }
    #[test]
    fn up_enters_navigation_and_down_returns_without_tab_but_wheel_does_not() {
        let mut app = app();
        let mut d = super::super::test_driver("preferences-navigation-boundary");
        app.preferences.width = 100;
        app.preferences.height = 40;
        app.on_key(Key::Up, &mut d);
        assert!(app.preferences.tabs);
        app.on_key(Key::Down, &mut d);
        assert!(!app.preferences.tabs);
        assert_eq!(app.preferences.location.row, 0);
        key(
            &mut app,
            &Key::Mouse(super::super::input::Mouse {
                kind: super::super::input::Click::WheelUp,
                row: 15,
                col: 10,
                modifiers: crate::ui::input::Modifiers::NONE,
            }),
            &mut d,
        );
        assert!(!app.preferences.tabs);
        app.preferences.navigate(Page::Generation);
        settle(&mut app);
        let selected = app.preferences.location.row;
        app.on_key(Key::Up, &mut d);
        assert!(app.preferences.tabs);
        app.on_key(Key::Down, &mut d);
        assert!(!app.preferences.tabs);
        assert_eq!(app.preferences.location.row, selected);
        app.preferences.navigate(Page::Models);
        settle(&mut app);
        app.on_key(Key::Up, &mut d);
        assert_eq!(app.preferences.location.focus, ModelFocus::Search);
        app.on_key(Key::Up, &mut d);
        assert!(app.preferences.tabs);
        app.on_key(Key::Down, &mut d);
        assert_eq!(app.preferences.location.focus, ModelFocus::Search);
        assert!(!app.preferences.tabs);
        app.on_key(Key::Down, &mut d);
        assert_eq!(app.preferences.location.focus, ModelFocus::List);
        d.engine.shutdown();
    }

    #[test]
    fn terminal_arrows_switch_theme_in_place_and_provider_identity_stays_visible() {
        let mut app = app();
        let mut d = super::super::test_driver("preferences-theme-arrows");
        app.preferences.navigate(Page::Appearance);
        let old = app.theme;
        app.on_key(Key::Right, &mut d);
        assert_eq!(app.theme, old.next());
        assert_eq!(app.preferences.location.page, Page::Appearance);
        app.on_key(Key::Left, &mut d);
        assert_eq!(app.theme, old);
        app.preferences.navigate(Page::Provider("zeta".into()));
        let top_text = ansi::plain(&render(&app, 100, 32).0.lines.join("\n"));
        assert!(top_text.contains("ENDPOINT"));
        assert!(top_text.contains("zeta"));
        app.preferences.location.row = rows(&app).len() - 1;
        let bottom_text = ansi::plain(&render(&app, 100, 32).0.lines.join("\n"));
        assert!(bottom_text.contains("zeta"));
        d.engine.shutdown();
    }

    #[test]
    fn delete_model_in_settings_models_list() {
        let mut app = app();
        let mut d = super::super::test_driver("delete-model-settings");
        app.preferences.navigate(Page::Models);
        app.preferences.location.focus = ModelFocus::List;
        app.preferences.location.provider = "alpha".into();
        settle(&mut app);

        let r = rows(&app);
        assert!(r
            .get(app.preferences.location.row)
            .is_some_and(|row| matches!(row.kind, Kind::Model { .. })));

        app.on_key(Key::Delete, &mut d);
        assert!(app.preferences.pending.is_some());
        assert!(app
            .preferences
            .notice
            .as_ref()
            .is_some_and(|n| n.text.contains("Removing model")));
        d.engine.shutdown();
    }

    #[test]
    fn effort_deduplication_and_arrow_cycling_in_settings() {
        let mut app = app();
        let mut d = super::super::test_driver("test-effort-cycling");
        app.settings = json!({
            "settings": { "provider": "openrouter", "model": "google/gemini-2.5-flash", "thinking": true, "effort": "medium" },
            "knobs": [
                { "key": "thinking", "label": "Thinking", "kind": "bool" },
                { "key": "effort", "label": "Effort", "kind": "choice", "choices": ["off", "minimal", "low", "medium", "high", "max"] },
                { "key": "temperature", "label": "Temperature", "kind": "float" }
            ],
            "suppressed": []
        });
        app.preferences.navigate(Page::Generation);
        let s_rows = rows(&app);

        // 1. Thinking row is omitted when effort is available (deduplicated!)
        assert!(!s_rows
            .iter()
            .any(|r| r.kind == Kind::Edit(Field::Knob("thinking".into()))));
        let effort_row_idx = s_rows
            .iter()
            .position(|r| r.kind == Kind::Edit(Field::Knob("effort".into())))
            .unwrap();
        assert_eq!(s_rows[effort_row_idx].value, "‹ medium  ›");
        assert_eq!(s_rows[effort_row_idx].note, "←→ switches and saves");

        // 2. Right arrow cycles to next choice ("high") in place optimistically without IPC storm
        app.preferences.location.row = effort_row_idx;
        app.on_key(Key::Right, &mut d);
        assert!(app.preferences.editor.is_none());
        assert_eq!(app.effort(), Some("high"));
        assert!(app.preferences.has_deferred_apply());
        assert!(
            app.awaiting.is_empty(),
            "must debounce instead of saving every keypress"
        );
        assert!(flush_deferred(&mut app, &mut d, true));
        assert!(!app.awaiting.is_empty());

        // 3. Left arrow cycles back optimistically
        app.on_key(Key::Left, &mut d);
        assert!(app.preferences.editor.is_none());
        assert_eq!(app.effort(), Some("medium"));

        // 4. When effort is off, value_of returns off
        app.settings["settings"]["thinking"] = json!(false);
        app.settings["settings"]["effort"] = json!("off");
        assert!(!app.thinking());
        assert_eq!(app.effort(), None);

        d.engine.shutdown();
    }

    /// Owner, 2026-10-15: a 9router route whose name carries its level showed
    /// "…-high medium". With no level chosen the row says "route default",
    /// it sits between Off and the levels, and every way of choosing (arrows,
    /// Enter, Alt+T) starts from it and can come back to it.
    #[test]
    fn a_gateway_routes_own_level_is_excluded_so_only_off_and_concrete_efforts_cycle() {
        let mut app = app();
        let mut d = super::super::test_driver("route-default-effort");
        app.settings = json!({
            "settings": { "provider": "9router", "model": "ag/gemini-3.8-flash-high", "thinking": false },
            "knobs": [
                { "key": "thinking", "label": "Thinking", "kind": "bool" },
                { "key": "effort", "label": "Effort", "kind": "choice",
                  "choices": ["off", "low", "medium", "high"] }
            ],
            "suppressed": []
        });
        assert_eq!(
            knob_choices(&app, "effort").unwrap(),
            ["off", "low", "medium", "high"]
        );
        let choices = knob_choices(&app, "effort").unwrap();
        assert_eq!(app.effort_choice(&choices), "off");
        assert_eq!(
            super::super::thinking_label(app.thinking(), app.effort()),
            None
        );

        app.preferences.navigate(Page::Generation);
        let rows = rows(&app);
        let row = rows
            .iter()
            .find(|r| r.kind == Kind::Edit(Field::Knob("effort".into())))
            .unwrap();
        assert!(
            row.value.contains("‹") && row.value.contains("off"),
            "{}",
            row.value
        );
        assert!(
            !row.help.contains("Route default asks for no level"),
            "{}",
            row.help
        );

        // Alt+T cycles off -> low -> ... -> high -> off cleanly.
        app.cycle_thinking(&mut d);
        assert_eq!(app.effort(), Some("low"));
        app.settings["settings"]["effort"] = json!("high");
        app.cycle_thinking(&mut d);
        assert!(!app.thinking());
        app.cycle_thinking(&mut d);
        assert!(app.thinking());
        assert_eq!(app.effort(), Some("low"));

        // A route that must think offers no Off; starts directly at concrete efforts.
        app.settings["thinking_required"] = json!(true);
        assert_eq!(
            knob_choices(&app, "effort").unwrap(),
            ["low", "medium", "high"]
        );
        d.engine.shutdown();
    }

    #[test]
    fn alt_t_and_slash_commands_refuse_to_enable_thinking_when_disabled_in_alt_c() {
        let mut app = app();
        let mut d = super::super::test_driver("test-disabled-alt-t");
        app.providers["providers"][1]["models"][0]["reasoning_options"] = json!(["off"]);
        app.providers["providers"][1]["models"][0]["thinking"] = json!(false);
        app.settings["settings"]["provider"] = json!("alpha");
        app.settings["settings"]["model"] = json!("z-model");
        app.settings["settings"]["thinking"] = json!(false);
        app.settings["settings"]["effort"] = json!(null);
        app.settings["thinking_disabled"] = json!(true);
        app.settings["knobs"] = json!([
            { "key": "thinking", "label": "Thinking", "kind": "bool", "choices": ["off"] }
        ]);

        assert!(!app.thinking());
        app.cycle_thinking(&mut d);
        assert!(!app.thinking());
        assert_eq!(
            app.status.as_deref(),
            Some("Thinking is disabled for this model in Alt+C.")
        );

        app.slash("thinking on", &mut d);
        app.show_waiting_status_for_test();
        assert!(!app.thinking());
        assert_eq!(
            app.status.as_deref(),
            Some("Thinking is disabled for this model in Alt+C")
        );

        app.slash("thinking low", &mut d);
        assert!(!app.thinking());
        assert_eq!(
            app.status.as_deref(),
            Some("Thinking is disabled for this model in Alt+C")
        );

        d.engine.shutdown();
    }

    #[test]
    fn google_provider_renders_effort_row_when_efforts_available() {
        let mut app = app();
        let mut d = super::super::test_driver("test-google-thinking-ui");
        app.settings = json!({
            "settings": { "provider": "google", "model": "gemini-3.8-flash", "thinking": true, "effort": "medium" },
            "knobs": [
                { "key": "thinking", "label": "Thinking", "kind": "bool" },
                { "key": "effort", "label": "Effort", "kind": "choice", "choices": ["off", "minimal", "low", "medium", "high"] },
                { "key": "temperature", "label": "Temperature", "kind": "float" }
            ],
            "suppressed": [
                { "key": "frequency_penalty", "reason": "this endpoint has no such parameter", "permanent": true },
                { "key": "presence_penalty", "reason": "this endpoint has no such parameter", "permanent": true }
            ]
        });
        app.preferences.navigate(Page::Generation);
        let s_rows = rows(&app);

        // Effort row MUST be present and show active choice
        let effort_row = s_rows
            .iter()
            .find(|r| r.kind == Kind::Edit(Field::Knob("effort".into())));
        assert!(
            effort_row.is_some(),
            "Effort row must be displayed for Google thinking model"
        );
        let row = effort_row.unwrap();
        assert_eq!(row.label, "Effort");
        assert_eq!(row.value, "‹ medium  ›");
        assert_eq!(row.note, "←→ switches and saves");

        // Redundant boolean thinking row is deduplicated when effort choices exist
        assert!(!s_rows
            .iter()
            .any(|r| r.kind == Kind::Edit(Field::Knob("thinking".into()))));

        d.engine.shutdown();
    }

    #[test]
    fn openai_and_effort_providers_render_effort_row_when_efforts_available() {
        let mut app = app();
        let mut d = super::super::test_driver("test-openai-effort-ui");
        app.settings = json!({
            "settings": { "provider": "openai", "model": "o3-mini", "thinking": true, "effort": "medium" },
            "knobs": [
                { "key": "thinking", "label": "Thinking", "kind": "bool" },
                { "key": "effort", "label": "Effort", "kind": "choice", "choices": ["off", "low", "medium", "high"] },
                { "key": "temperature", "label": "Temperature", "kind": "float" }
            ],
            "suppressed": []
        });
        app.preferences.navigate(Page::Generation);
        let s_rows = rows(&app);

        let effort_row = s_rows
            .iter()
            .find(|r| r.kind == Kind::Edit(Field::Knob("effort".into())));
        assert!(
            effort_row.is_some(),
            "Effort row must be displayed for OpenAI thinking model"
        );
        let row = effort_row.unwrap();
        assert_eq!(row.label, "Effort");
        assert_eq!(row.value, "‹ medium ›");
        assert_eq!(row.note, "←→ switches and saves");
        assert!(!s_rows
            .iter()
            .any(|r| r.kind == Kind::Edit(Field::Knob("thinking".into()))));

        d.engine.shutdown();
    }

    #[test]
    fn model_alt_c_opens_optional_model_config_and_tab_click_navigates() {
        let mut app = app();
        let mut d = super::super::test_driver("test-configured-model-screens");
        app.preferences.navigate(Page::Models);
        app.preferences.location.provider = "alpha".into();
        settle(&mut app);

        // c opens the same editor even when the API list has no limits or prices.
        let r = rows(&app);
        let model_idx = r
            .iter()
            .position(|row| matches!(row.kind, Kind::Model { .. }))
            .unwrap();
        let Kind::Model {
            provider: initial_provider,
            id: initial_id,
        } = &r[model_idx].kind
        else {
            unreachable!()
        };
        app.preferences.location.row = model_idx;
        app.preferences.location.focus = ModelFocus::List;
        app.on_key(Key::Alt('c'), &mut d);
        assert_eq!(
            app.preferences.location.page,
            Page::ModelConfig {
                provider: initial_provider.clone(),
                model: initial_id.clone()
            }
        );
        assert!(rows(&app).iter().any(|r| r.value == "Not set"));

        click(&mut app, Target::Tabs { first: 0, last: 5 }, 5, &mut d);
        assert_eq!(
            app.preferences.location.page,
            Page::Overview,
            "Should switch to Overview"
        );

        // 3. Mark model as configured and verify 'c' navigates to Page::ModelConfig
        app.preferences.navigate(Page::Models);
        app.preferences.location.provider = "alpha".into();
        settle(&mut app);
        let Kind::Model {
            ref provider,
            ref id,
        } = rows(&app)[model_idx].kind.clone()
        else {
            panic!()
        };
        let model_info = runeengine::settings::providers::ModelInfo {
            id: id.clone(),
            context: Some(1_000_000),
            max_output: Some(8192),
            price: Some(runeengine::settings::providers::Price {
                input: 0.15,
                cached: 0.075,
                output: 0.60,
                tier_context_threshold: Some(200_000),
                tier_input: Some(0.30),
                tier_output: Some(1.20),
                busy_input: Some(0.20),
                busy_output: Some(0.80),
                ..Default::default()
            }),
            ..Default::default()
        };
        app.update_cached_model(provider, &model_info);

        // The same c editor is available after the model is configured.
        app.preferences.location.row = model_idx;
        app.preferences.location.focus = ModelFocus::List;
        app.on_key(Key::Alt('c'), &mut d);
        assert_eq!(
            app.preferences.location.page,
            Page::ModelConfig {
                provider: provider.clone(),
                model: id.clone()
            }
        );

        // 4. On Page::ModelConfig, verify sub-screens for tiered pricing and busy pricing
        let cfg_rows = rows(&app);
        let tier_idx = cfg_rows
            .iter()
            .position(|r| matches!(r.kind, Kind::Navigate(Page::ModelTierPricing { .. })))
            .unwrap();
        app.preferences.location.row = tier_idx;
        app.on_key(Key::Enter, &mut d);
        assert_eq!(
            app.preferences.location.page,
            Page::ModelTierPricing {
                provider: provider.clone(),
                model: id.clone()
            }
        );

        // Esc goes back to Page::ModelConfig
        app.on_key(Key::Esc, &mut d);
        assert_eq!(
            app.preferences.location.page,
            Page::ModelConfig {
                provider: provider.clone(),
                model: id.clone()
            }
        );

        d.engine.shutdown();
    }

    /// Settings renders a full frame with no footer: a footer status fired
    /// while it is open is carried into the page's own notice area instead
    /// of expiring unseen (owner, 2026-12-20).
    #[test]
    fn a_footer_status_is_carried_into_the_settings_page() {
        let mut app = App::for_test();
        app.panel = Panel::Settings;
        app.preferences.navigate(Page::Overview);
        app.note("Updated Rune engine is active; session reconnected.");
        let (sink, _) = render_interactive(&mut app, 100, 30);
        let text = sink
            .lines
            .iter()
            .map(|l| ansi::plain(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("Updated Rune engine is active; session reconnected."),
            "the carried status is visible on the page: {text}"
        );
    }
    #[test]
    fn alt_c_requires_a_focused_model_row_and_says_so_otherwise() {
        // A model row must be focused: from the search bar or the provider
        // rail, Alt+C is refused with an explicit notice and never opens the
        // first model in the list.
        let mut app = app();
        let mut d = super::super::test_driver("alt-c-focus-guard");
        app.preferences.navigate(Page::Models);
        app.preferences.location.provider = "alpha".into();
        settle(&mut app);
        let model_idx = rows(&app)
            .iter()
            .position(|row| matches!(row.kind, Kind::Model { .. }))
            .unwrap();

        // Search focus: refused, page unchanged, notice names the fix.
        app.preferences.location.row = model_idx;
        app.preferences.location.focus = ModelFocus::Search;
        app.on_key(Key::Alt('c'), &mut d);
        assert_eq!(
            app.preferences.location.page,
            Page::Models,
            "Alt+C from the search bar must not open the top model"
        );
        assert!(app
            .preferences
            .notice
            .as_ref()
            .is_some_and(|n| n.text.contains("Select a model row")));
        assert!(
            app.preferences
                .notice
                .as_ref()
                .is_some_and(|n| n.tone == Tone::Warning),
            "a selection hint is a yellow warning, never a red Error"
        );

        // Provider focus: refused too.
        app.preferences.location.focus = ModelFocus::Providers;
        app.on_key(Key::Alt('c'), &mut d);
        assert_eq!(app.preferences.location.page, Page::Models);

        // Focus back on a real model row: it opens.
        app.preferences.location.focus = ModelFocus::List;
        app.preferences.location.row = model_idx;
        let Kind::Model { provider, id } = rows(&app)[model_idx].kind.clone() else {
            unreachable!()
        };
        app.on_key(Key::Alt('c'), &mut d);
        assert_eq!(
            app.preferences.location.page,
            Page::ModelConfig {
                provider,
                model: id
            }
        );

        d.engine.shutdown();
    }
    #[test]
    fn saving_model_context_updates_app_context_immediately_and_is_not_blocked_by_pending() {
        let mut app = app();
        let mut d = super::super::test_driver("test-model-context-immediate");
        app.preferences.navigate(Page::ModelConfig {
            provider: "alpha".into(),
            model: "z-model".into(),
        });
        settle(&mut app);
        // Simulate a pending background operation from previous action:
        app.preferences.pending = Some(999);
        assert_eq!(app.context, 0);

        // Open context window editor:
        let r = rows(&app);
        let ctx_idx = r
            .iter()
            .position(|r| matches!(r.kind, Kind::Edit(Field::ModelContext { .. })))
            .unwrap();
        app.preferences.location.row = ctx_idx;
        app.on_key(Key::Enter, &mut d);
        assert!(
            app.preferences.editor.is_some(),
            "ModelConfig editor must open even if pending is some"
        );

        // Type 1,000,000 and press Enter:
        if let Some(e) = app.preferences.editor.as_mut() {
            e.text = "1000000".into();
        }
        app.on_key(Key::Enter, &mut d);
        assert!(
            app.preferences.editor.is_none(),
            "Editor must apply and close"
        );
        assert_eq!(
            app.context, 1_000_000,
            "Context must be immediately updated without delay"
        );
        assert!(
            rows(&app).iter().any(|r| r.value == "1,000,000 tokens"),
            "ModelConfig page must immediately reflect the new value"
        );

        d.engine.shutdown();
    }

    #[test]
    fn model_config_reasoning_toggle_enter_saves_off_immediately() {
        let mut app = app();
        let mut d = super::super::test_driver("model-config-reasoning-toggle");
        app.providers = serde_json::json!({
            "providers": [
                {
                    "name": "openrouter",
                    "models": [
                        {
                            "id": "test-thinking-model",
                            "thinking": true, "reasoning_enabled": true,
                            "thinking_format": "enable_thinking",
                            "context": 128000
                        }
                    ]
                }
            ]
        });
        app.preferences.navigate(Page::ModelConfig {
            provider: "openrouter".into(),
            model: "test-thinking-model".into(),
        });
        settle(&mut app);

        let r = rows(&app);
        let thinking_row_idx = r
            .iter()
            .position(|r| matches!(r.kind, Kind::Edit(Field::ModelReasoning { .. })))
            .expect("Reasoning row");
        assert!(
            r[thinking_row_idx].value.starts_with("on · "),
            "got: {}",
            r[thinking_row_idx].value
        );

        // Open editor
        app.preferences.location.row = thinking_row_idx;
        app.on_key(Key::Enter, &mut d);
        assert!(app.preferences.editor.is_some());
        let ed = app.preferences.editor.as_ref().unwrap();
        assert_eq!(ed.choices, vec!["off", "on"]);
        assert_eq!(ed.cursor, 1);

        // Move the highlight to "off": the value itself is untouched until Enter.
        app.on_key(Key::Up, &mut d);
        assert_eq!(app.preferences.editor.as_ref().unwrap().cursor, 0);
        assert_eq!(
            app.preferences.editor.as_ref().unwrap().text,
            "on",
            "the arrows move the highlight, not the chosen value"
        );

        // Press Enter on "off" -> MUST SAVE AND CLOSE IMMEDIATELY!
        app.on_key(Key::Enter, &mut d);
        assert!(
            app.preferences.editor.is_none(),
            "Editor must immediately save and close on Enter over single-choice option"
        );

        // Verify row now shows off while keeping options
        let r_after = rows(&app);
        assert!(
            r_after[thinking_row_idx].value.starts_with("off · "),
            "got: {}",
            r_after[thinking_row_idx].value
        );
        assert!(
            app.lookup_model_info("openrouter", "test-thinking-model")
                .unwrap()
                .thinking,
            "Off must not erase the capability"
        );
        app.preferences.location.row = thinking_row_idx;
        app.on_key(Key::Enter, &mut d);
        assert!(
            app.preferences.editor.is_some(),
            "Off must remain reversible"
        );

        d.engine.shutdown();
    }

    #[test]
    fn model_config_default_effort_enter_saves_effort_immediately() {
        let mut app = app();
        let mut d = super::super::test_driver("model-config-effort-toggle");
        app.providers = serde_json::json!({
            "providers": [
                {
                    "name": "openrouter",
                    "models": [
                        {
                            "id": "test-effort-model",
                            "thinking": true,
                            "context": 128000,
                            "efforts": ["low", "medium", "high"],
                            "default_effort": "low"
                        }
                    ]
                }
            ]
        });
        app.preferences.navigate(Page::ModelConfig {
            provider: "openrouter".into(),
            model: "test-effort-model".into(),
        });
        settle(&mut app);

        let r = rows(&app);
        let effort_row_idx = r
            .iter()
            .position(|r| matches!(r.kind, Kind::Edit(Field::ModelReasoning { .. })))
            .expect("Reasoning row");
        assert!(
            r[effort_row_idx].value.starts_with("low · "),
            "Model with default_effort=low must show active effort first, got: {}",
            r[effort_row_idx].value
        );
        assert!(r[effort_row_idx].value.contains("low"));

        // Open editor
        app.preferences.location.row = effort_row_idx;
        app.on_key(Key::Enter, &mut d);
        assert!(app.preferences.editor.is_some());
        let ed = app.preferences.editor.as_ref().unwrap();
        assert_eq!(ed.choices, vec!["off", "low", "medium", "high"]);
        // Published evidence fills the checklist: the catalogue's levels are
        // pre-ticked, Off available but not ticked, and the cursor opens on the
        // first published level (owner, 2026-11-09).
        assert_eq!(ed.text, "low, medium, high");
        assert_eq!(ed.cursor, 1);
        assert!(ed.is_multi_choice());

        // Untick low and medium: what remains is the person's choice.
        app.on_key(Key::Enter, &mut d);
        app.on_key(Key::Down, &mut d);
        app.on_key(Key::Enter, &mut d);
        assert_eq!(app.preferences.editor.as_ref().unwrap().text, "high");
        assert!(
            app.preferences.editor.is_some(),
            "checklist Enter toggles, not save"
        );
        app.on_key(Key::Tab, &mut d);
        app.on_key(Key::Enter, &mut d);
        assert!(
            app.preferences.editor.is_none(),
            "Editor must immediately save and close on Enter over effort choice"
        );

        // Verify row now shows "high"
        let r_after = rows(&app);
        assert!(r_after[effort_row_idx].value.contains("high"));

        d.engine.shutdown();
    }

    /// Owner, 2026-11-09: an untouched Enter must not write an Off the
    /// catalogue never stated. The editor opens on the published evidence and
    /// confirming it unchanged keeps that evidence as the default — nothing is
    /// sent, nothing is stored as the person's choice.
    #[test]
    fn an_untouched_reasoning_editor_keeps_the_evidence_instead_of_writing_off() {
        let mut app = app();
        let mut d = super::super::test_driver("model-config-effort-untouched");
        app.providers = serde_json::json!({
            "providers": [
                {
                    "name": "openrouter",
                    "models": [
                        {
                            "id": "evidence-model",
                            "thinking": true,
                            "efforts": ["low", "high"],
                            "default_effort": "low"
                        }
                    ]
                }
            ]
        });
        app.preferences.navigate(Page::ModelConfig {
            provider: "openrouter".into(),
            model: "evidence-model".into(),
        });
        settle(&mut app);

        let r = rows(&app);
        let row_idx = r
            .iter()
            .position(|r| matches!(r.kind, Kind::Edit(Field::ModelReasoning { .. })))
            .expect("Reasoning row");
        app.preferences.location.row = row_idx;
        app.on_key(Key::Enter, &mut d);
        assert!(app.preferences.editor.is_some());
        // Confirm without touching anything.
        app.on_key(Key::Tab, &mut d);
        app.on_key(Key::Enter, &mut d);
        assert!(app.preferences.editor.is_none(), "the editor closes");
        assert!(
            app.preferences.pending.is_none(),
            "nothing is sent for an unchanged confirmation"
        );
        let after = app
            .lookup_model_info("openrouter", "evidence-model")
            .expect("model stays in the cache");
        assert!(
            after.reasoning_options.is_none(),
            "no reasoning_options were written: {:?}",
            after.reasoning_options
        );
        assert!(
            !after.manual_fields.iter().any(|f| f == "efforts"),
            "nothing was marked as the person's: {:?}",
            after.manual_fields
        );

        d.engine.shutdown();
    }

    /// Owner, 2026-11-09: a gateway whose /models says nothing about its
    /// models is the person's to settle. Alt+C › Modalities opens on the text
    /// default, takes the person's declaration, marks it theirs, and the row
    /// says so; a model the catalogue does describe opens on what it published.
    #[test]
    fn the_modalities_editor_declares_inputs_a_catalogue_never_published() {
        let mut app = app();
        let mut d = super::super::test_driver("model-config-modalities");
        app.providers = serde_json::json!({
            "providers": [
                { "name": "TokenHarbor", "models": [ { "id": "glm-5.3-flash" } ] }
            ]
        });
        app.preferences.navigate(Page::ModelConfig {
            provider: "TokenHarbor".into(),
            model: "glm-5.3-flash".into(),
        });
        settle(&mut app);

        let r = rows(&app);
        let row_idx = r
            .iter()
            .position(|r| matches!(r.kind, Kind::Edit(Field::ModelModalities { .. })))
            .expect("Modalities row");
        assert!(r[row_idx].value.contains("unknown"), "{}", r[row_idx].value);
        app.preferences.location.row = row_idx;
        app.on_key(Key::Enter, &mut d);
        let ed = app.preferences.editor.as_ref().expect("the editor opens");
        assert_eq!(ed.choices, vec!["text", "image", "audio", "video", "file"]);
        assert_eq!(ed.text, "text");

        // Tick image beside text and confirm.
        app.on_key(Key::Down, &mut d);
        app.on_key(Key::Enter, &mut d);
        assert_eq!(app.preferences.editor.as_ref().unwrap().text, "text, image");
        app.on_key(Key::Tab, &mut d);
        app.on_key(Key::Enter, &mut d);
        assert!(app.preferences.editor.is_none(), "saved and closed");
        let after = app
            .lookup_model_info("TokenHarbor", "glm-5.3-flash")
            .expect("model stays in the cache");
        assert_eq!(after.modalities, ["text", "image"]);
        assert!(
            after.manual_fields.iter().any(|f| f == "modalities"),
            "the declaration is marked theirs: {:?}",
            after.manual_fields
        );
        let r_after = rows(&app);
        assert!(
            r_after[row_idx].value.contains("set by you"),
            "{}",
            r_after[row_idx].value
        );

        d.engine.shutdown();
    }

    /// Owner, 2026-10-15: a model added by hand (or deleted and added again
    /// before its catalogue came back) said "Unsupported / unknown" in Alt+C ›
    /// Reasoning and opened nothing. Unknown is configurable.
    #[test]
    fn model_config_reasoning_of_a_bare_model_is_configurable() {
        let mut app = app();
        let mut d = super::super::test_driver("model-config-bare-reasoning");
        app.providers = serde_json::json!({
            "providers": [
                { "name": "9router", "api": "9router", "models": [ { "id": "hand/new" } ] }
            ]
        });
        app.preferences.navigate(Page::ModelConfig {
            provider: "9router".into(),
            model: "hand/new".into(),
        });
        settle(&mut app);
        let r = rows(&app);
        let row_idx = r
            .iter()
            .position(|r| matches!(r.kind, Kind::Edit(Field::ModelReasoning { .. })))
            .expect("Reasoning row");
        assert!(
            !r[row_idx].value.contains("Unsupported"),
            "{}",
            r[row_idx].value
        );
        app.preferences.location.row = row_idx;
        app.on_key(Key::Enter, &mut d);
        let ed = app.preferences.editor.as_ref().expect("the editor opens");
        assert!(ed.is_multi_choice());
        assert_eq!(
            ed.choices,
            vec!["off", "minimal", "low", "medium", "high", "xhigh", "max"]
        );
        d.engine.shutdown();
    }

    #[test]
    fn model_config_9router_reasoning_checklist_multi_choice() {
        let mut app = app();
        let mut d = super::super::test_driver("model-config-9router-checklist");
        app.providers = serde_json::json!({
            "providers": [
                {
                    "name": "9router",
                    "api": "9router",
                    "models": [
                        {
                            "id": "bzl/claude-opus-4.7",
                            "thinking": true,
                            "capabilities": {
                                "reasoning": true,
                                "thinkingFormat": "claude-adaptive"
                            }
                        }
                    ]
                }
            ]
        });
        app.preferences.navigate(Page::ModelConfig {
            provider: "9router".into(),
            model: "bzl/claude-opus-4.7".into(),
        });
        settle(&mut app);

        let r = rows(&app);
        let row_idx = r
            .iter()
            .position(|r| matches!(r.kind, Kind::Edit(Field::ModelReasoning { .. })))
            .expect("Reasoning row for 9router");

        // Open editor
        app.preferences.location.row = row_idx;
        app.on_key(Key::Enter, &mut d);
        assert!(app.preferences.editor.is_some());
        let ed = app.preferences.editor.as_ref().unwrap();
        assert!(ed.is_multi_choice());
        assert_eq!(
            ed.choices,
            vec!["off", "minimal", "low", "medium", "high", "xhigh", "max"]
        );

        d.engine.shutdown();
    }

    #[test]
    fn aux_settings_require_double_confirmation_and_render_sensitive_warnings() {
        let mut app = app();
        let mut d = super::super::test_driver("preferences-aux-double-confirm");
        app.preferences.navigate(Page::Generation);
        settle(&mut app);

        // 1. Verify section header has SENSITIVE AREA banner
        let rs = rows(&app);
        let header_row = rs
            .iter()
            .find(|r| r.label.contains("AUXILIARY MODELS"))
            .expect("auxiliary models header row");
        assert!(header_row.label.contains("SENSITIVE AREA"));
        let (sink, _) = render(&app, 100, 40);
        let rendered = sink.lines.join("\n");
        assert!(rendered.contains("AUXILIARY MODELS"));
        assert!(rendered.contains("SENSITIVE AREA"));

        // 2. Find an aux setting row (e.g. compact.message_chars or compact.keep_recent_turns)
        let aux_row = rs
            .iter()
            .find(|r| {
                matches!(&r.kind, Kind::Edit(Field::Global(k)) if k == "compact.keep_recent_turns")
            })
            .unwrap();
        open(&mut app, aux_row, &mut d);
        assert!(app.preferences.editor.is_some());
        let e = app.preferences.editor.as_ref().unwrap();
        assert!(e.is_aux());

        // 3. Render editor and check for red sensitive warning
        let (sink, _) = render(&app, 100, 40);
        let editor_render = sink.lines.join("\n");
        assert!(editor_render.contains("SENSITIVE PARAMETER"));

        // 4. First Enter: does NOT save, sets confirm_apply_at and updates button countdown
        app.on_key(Key::Enter, &mut d);
        assert!(
            app.preferences.editor.is_some(),
            "Editor should stay open on first Enter"
        );
        assert!(app
            .preferences
            .editor
            .as_ref()
            .unwrap()
            .is_confirming_apply());
        assert!(
            app.preferences.notice.is_none(),
            "No duplicate notice should be displayed"
        );

        // 5. Check button reflects confirmation countdown, while hint remains clean
        let (sink, _) = render(&app, 100, 40);
        let editor_render = sink.lines.join("\n");
        assert!(editor_render.contains("Apply [Press again to confirm ("));
        let current_hint = hint(&app);
        assert!(
            !current_hint.contains("confirm"),
            "Hint should not duplicate the 3s countdown"
        );

        // 6. Simulate timeout expiration (> 3s)
        app.preferences.editor.as_mut().unwrap().confirm_apply_at =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(4));
        assert!(!app
            .preferences
            .editor
            .as_ref()
            .unwrap()
            .is_confirming_apply());

        // Next Enter resets the confirmation window instead of applying
        app.on_key(Key::Enter, &mut d);
        assert!(
            app.preferences.editor.is_some(),
            "Editor should stay open after expired confirmation"
        );
        assert!(
            app.preferences
                .editor
                .as_ref()
                .unwrap()
                .is_confirming_apply(),
            "Timer should reset to active 3s window"
        );

        // 7. Second Enter within 3s: confirmation succeeds, triggers save!
        app.on_key(Key::Enter, &mut d);
        assert!(!app.awaiting.is_empty() || app.preferences.editor.is_none());

        // 8. Test checklist on boolean aux setting (classifier.enabled)
        app.preferences.pending = None;
        app.preferences.editor = None;
        let bool_row = rs
            .iter()
            .find(|r| matches!(&r.kind, Kind::Edit(Field::Global(k)) if k == "classifier.enabled"))
            .unwrap();
        open(&mut app, bool_row, &mut d);
        let (sink, _) = render(&app, 100, 40);
        let bool_render = ansi::plain(&sink.lines.join("\n"));
        assert!(bool_render.contains("[✓] true") || bool_render.contains("[✓] false"));
        // The cursor field is the text caret until normalised; aim it at the
        // checked item the way the movement keys do, then Space takes it.
        {
            let e = app.preferences.editor.as_mut().unwrap();
            e.cursor = e.choices.iter().position(|c| c == &e.text).unwrap_or(0);
        }
        let prev_val = app.preferences.editor.as_ref().unwrap().text.clone();
        app.on_key(Key::Char(' '), &mut d);
        assert_ne!(prev_val, app.preferences.editor.as_ref().unwrap().text);

        d.engine.shutdown();
    }

    #[test]
    fn context_tools_has_one_independent_checklist_home_and_six_defaults() {
        let mut app = app();
        let mut d = super::super::test_driver("preferences-classifier-context-tools");
        app.settings["configuration"] =
            runeengine::settings::configuration::Configuration::default().redacted();
        app.preferences.navigate(Page::Generation);
        settle(&mut app);
        let rs = rows(&app);
        let context: Vec<_> = rs.iter().filter(|r| matches!(&r.kind, Kind::Edit(Field::Global(k)) if k == "classifier.context_tools")).collect();
        assert_eq!(context.len(), 1);
        assert!(context[0].value.contains("included in context"));
        open(&mut app, context[0], &mut d);
        let e = app.preferences.editor.as_ref().unwrap();
        assert!(e.is_multi_choice());
        assert_eq!(
            e.text.split(',').filter(|v| !v.trim().is_empty()).count(),
            6
        );
        let guidance =
            field_guidance(&app, &Field::Global("classifier.context_tools".into())).unwrap();
        assert!(guidance.contains("historical inputs") && !guidance.contains("excluded from"));
        d.engine.shutdown();
    }

    #[test]
    fn excluded_tools_checklist_and_duration_breakdown() {
        let mut app = app();
        let mut d = super::super::test_driver("preferences-excluded-tools-checklist");
        app.preferences.navigate(Page::Generation);
        settle(&mut app);

        // 1. Verify title.timeout and compact.timeout are removed, classifier.timeout remains
        let rs = rows(&app);
        assert!(
            !rs.iter()
                .any(|r| matches!(&r.kind, Kind::Edit(Field::Global(k)) if k == "title.timeout")),
            "title.timeout must NOT be present (model timeouts removed)"
        );
        assert!(
            !rs.iter()
                .any(|r| matches!(&r.kind, Kind::Edit(Field::Global(k)) if k == "compact.timeout")),
            "compact.timeout must NOT be present (model timeouts removed)"
        );
        let classifier_timeout_row = rs
            .iter()
            .find(|r| matches!(&r.kind, Kind::Edit(Field::Global(k)) if k == "classifier.timeout"))
            .expect("classifier.timeout row");
        assert_eq!(classifier_timeout_row.value, "120s");

        // 2. Open classifier.excluded_tools editor
        let tools_row = rs
            .iter()
            .find(|r| matches!(&r.kind, Kind::Edit(Field::Global(k)) if k == "classifier.excluded_tools"))
            .expect("classifier.excluded_tools row");
        open(&mut app, tools_row, &mut d);
        assert!(app.preferences.editor.is_some());
        let e = app.preferences.editor.as_ref().unwrap();
        assert!(
            e.is_multi_choice(),
            "excluded_tools must be a multi_choice editor"
        );
        assert!(e.choices.contains(&"ask_user_questions".to_string()));
        assert!(e.choices.contains(&"web_search".to_string()));
        assert!(e.choices.contains(&"web_fetch".to_string()));

        // 3. Render editor and check for checklist display
        let (sink, _) = render(&app, 100, 40);
        let rendered = ansi::plain(&sink.lines.join("\n"));
        assert!(rendered.contains("ask_user_questions"));
        assert!(rendered.contains("[ ]") || rendered.contains("[✓]"));
        let current_hint = hint(&app);
        assert!(
            current_hint.contains("Space toggle"),
            "Hint must indicate Space to toggle checklist"
        );

        // 4. Toggle tool with Space
        let tool_name = app.preferences.editor.as_ref().unwrap().choices[0].clone();
        app.on_key(Key::Char(' '), &mut d);
        assert!(app
            .preferences
            .editor
            .as_ref()
            .unwrap()
            .text
            .contains(&tool_name));

        // 5. Navigate with Down arrow and toggle second tool
        app.on_key(Key::Down, &mut d);
        assert_eq!(app.preferences.editor.as_ref().unwrap().cursor, 1);
        let second_tool = app.preferences.editor.as_ref().unwrap().choices[1].clone();
        app.on_key(Key::Char(' '), &mut d);
        assert!(app
            .preferences
            .editor
            .as_ref()
            .unwrap()
            .text
            .contains(&second_tool));

        // 6. Test duration breakdown line and rollover calculations (no duplicate 3 boxes!)
        let d_line_3m = ansi::plain(&duration_breakdown_line("3m", false, None));
        assert!(
            !d_line_3m.contains("Min") && !d_line_3m.contains("Sec") && !d_line_3m.contains("Ms")
        );
        assert!(d_line_3m.contains("Segmented breakdown: 3m (180s)"));

        // Rollover: 1500ms -> 1s 500ms (1.5s)
        let d_line_1500ms = ansi::plain(&duration_breakdown_line("1500ms", false, None));
        assert!(d_line_1500ms.contains("Segmented breakdown: 1s 500ms (1.5s)"));

        // Rollover: 65400ms -> 1m 5s 400ms (65.4s)
        let d_line_65400ms = ansi::plain(&duration_breakdown_line("65400ms", false, None));
        assert!(d_line_65400ms.contains("Segmented breakdown: 1m 5s 400ms (65.4s)"));

        // Rollover: 90s -> 1m 30s (90s)
        let d_line_90s = ansi::plain(&duration_breakdown_line("90s", false, None));
        assert!(d_line_90s.contains("Segmented breakdown: 1m 30s (90s)"));

        // Empty inherited (like title.timeout): MUST display Inherited
        let d_line_empty_inherited = ansi::plain(&duration_breakdown_line("", true, None));
        assert!(d_line_empty_inherited
            .contains("Segmented breakdown: Inherited · Provider request timeout"));

        // Aux model timeout limit (> 60m rejected)
        let d_line_exceeded = ansi::plain(&duration_breakdown_line("25h", false, None));
        assert!(d_line_exceeded.contains("Waiting for valid duration"));

        // Size breakdown line
        let s_line = ansi::plain(&size_breakdown_line("128KiB", None, Some(64 * 1024 * 1024)));
        assert!(s_line.contains("Segmented breakdown: 128KiB (131072 bytes)"));

        // 7. Verify classifier.timeout UI render displays the single breakdown line (NO 3 boxes)
        app.preferences.editor = None;
        let classifier_timeout_row = rs
            .iter()
            .find(|r| matches!(&r.kind, Kind::Edit(Field::Global(k)) if k == "classifier.timeout"))
            .expect("classifier.timeout row");
        open(&mut app, classifier_timeout_row, &mut d);
        assert!(app.preferences.editor.is_some());
        let e = app.preferences.editor.as_ref().unwrap();
        assert!(e.is_duration(), "classifier.timeout must be duration");
        assert_eq!(e.text, "");
        let (classifier_sink, _) = render(&app, 100, 40);
        let classifier_render = ansi::plain(&classifier_sink.lines.join("\n"));
        assert!(
            !classifier_render.contains("╭─ Min")
                && !classifier_render.contains("╭─ Sec")
                && !classifier_render.contains("╭─ MiB")
        );
        assert!(classifier_render.contains("Segmented breakdown: 2m (Default · 120s)"));

        // 8. Verify count fields (e.g. compact.message_chars) NEVER render duration breakdown
        app.preferences.editor = None;
        let count_row = rs
            .iter()
            .find(
                |r| matches!(&r.kind, Kind::Edit(Field::Global(k)) if k == "compact.message_chars"),
            )
            .expect("compact.message_chars row");
        open(&mut app, count_row, &mut d);
        assert!(app.preferences.editor.is_some());
        let e = app.preferences.editor.as_ref().unwrap();
        assert!(!e.is_duration(), "message_chars must NOT be duration");
        assert!(!e.is_size(), "message_chars must NOT be size");
        assert_eq!(
            e.max_len(&app),
            8,
            "compact.message_chars editor must fit its configured count range"
        );
        let (count_sink, _) = render(&app, 100, 40);
        let count_render = ansi::plain(&count_sink.lines.join("\n"));
        assert!(
            !count_render.contains("Segmented breakdown:"),
            "Pure integer count must NEVER show segmented duration breakdown!"
        );

        // 9. Verify dynamic AUX models (max_output_tokens, fallback_context_tokens) resolution
        app.preferences.editor = None;
        let gen_rows = sampling_rows(&app);
        let classifier_tok_row = gen_rows
            .iter()
            .find(|r| matches!(&r.kind, Kind::Edit(Field::Global(k)) if k == "classifier.max_output_tokens"))
            .expect("classifier.max_output_tokens row");
        assert!(classifier_tok_row.value.starts_with("Auto · 1024 tokens"));

        let compact_ctx_row = gen_rows
            .iter()
            .find(|r| matches!(&r.kind, Kind::Edit(Field::Global(k)) if k == "compact.fallback_context_tokens"))
            .expect("compact.fallback_context_tokens row");
        assert!(compact_ctx_row.value.starts_with("Auto ·"));

        // 10. Verify Photo 1 input filtering & Photo 2 boolean validation & single timeout architecture
        app.preferences.editor = None;
        let t_rows = tools_rows(&app);
        assert!(
            !t_rows.iter().any(|r| matches!(&r.kind, Kind::Edit(Field::Global(k)) if k == "terminal.max_command_timeout")),
            "terminal.max_command_timeout must NOT be present in tools rows (single timeout architecture)"
        );

        // Photo 1: Find files max limit (Count) only allows digits
        let find_limit_row = t_rows
            .iter()
            .find(
                |r| matches!(&r.kind, Kind::Edit(Field::Global(k)) if k == "find_files.matches" || k == "find_files.max_matches" || k == "find_files.max_limit"),
            )
            .expect("find_files.matches row");
        open(&mut app, find_limit_row, &mut d);
        let e = app.preferences.editor.as_ref().unwrap();
        assert!(e.allows_char('2'));
        assert!(e.allows_char('0'));
        assert!(
            !e.allows_char('e'),
            "Count field must NOT allow letter 'e' (Photo 1 fix)"
        );
        assert!(
            !e.allows_char('w'),
            "Count field must NOT allow letter 'w' (Photo 1 fix)"
        );

        // Duration field allows digits and duration units
        app.preferences.editor = None;
        let timeout_row = t_rows
            .iter()
            .find(|r| matches!(&r.kind, Kind::Edit(Field::Global(k)) if k == "terminal.command_timeout"))
            .expect("terminal.command_timeout row");
        open(&mut app, timeout_row, &mut d);
        let e = app.preferences.editor.as_ref().unwrap();
        assert!(e.allows_char('5'));
        assert!(e.allows_char('m'));
        assert!(e.allows_char('s'));
        assert!(e.allows_char(' '));
        assert!(
            !e.allows_char('x'),
            "Duration field must not allow arbitrary letters like 'x'"
        );

        // Photo 2: Boolean field guidance and validation
        app.preferences.editor = None;
        let preference = Row::new(
            Kind::Edit(Field::Global("ui.sidebar".into())),
            "Session panel",
            "true".into(),
        );
        open(&mut app, &preference, &mut d);
        let guidance = field_guidance(&app, &Field::Global("ui.sidebar".into())).unwrap();
        assert!(
            guidance.contains("Space"),
            "Boolean field guidance must explain toggle, not duration units"
        );
        assert!(
            !guidance.contains("Units: m, s"),
            "Boolean field must NEVER show duration units guidance (Photo 2 fix)"
        );

        // Apply boolean value "true" cleanly without duration error
        app.preferences.editor.as_mut().unwrap().text = "true".into();
        save_editor(&mut app, &mut d);
        assert!(
            app.preferences
                .notice
                .as_ref()
                .map(|n| n.tone != Tone::Error)
                .unwrap_or(true),
            "Applying boolean true must NOT produce duration error: {:?}",
            app.preferences.notice
        );

        d.engine.shutdown();
    }

    /// Every choice-bearing editor answers the same movement keys — and the
    /// page keys reach the item list instead of falling into the fallback arm
    /// and dying. The old split sent Up/Down to the buttons on a
    /// single-choice editor, so the checklist and the on/off pair disagreed,
    /// and the caret "jumped to the middle" (the button row).
    #[test]
    fn choice_editors_navigate_items_with_arrows_and_page_keys() {
        let mut app = app();
        let mut d = super::super::test_driver("preferences-choice-nav");
        app.preferences.navigate(Page::Generation);
        settle(&mut app);

        // A single-choice editor: classifier.enabled is a boolean → [true,
        // false]. Up/Down must move the item cursor, PageUp/PageDown must pin
        // it to the ends, and the buttons must stay where Tab left them.
        let rs = rows(&app);
        let bool_row = rs
            .iter()
            .find(|r| matches!(&r.kind, Kind::Edit(Field::Global(k)) if k == "classifier.enabled"))
            .expect("classifier.enabled row");
        open(&mut app, bool_row, &mut d);
        let e = app.preferences.editor.as_ref().unwrap();
        assert!(!e.choices.is_empty(), "a boolean editor lists its choices");
        // The editor's cursor field is a caret into the *text* for input
        // fields and an item index for choice lists; open() seeds it from the
        // caret, so normalise the list cursor to the shown value first.
        {
            let e = app.preferences.editor.as_mut().unwrap();
            e.cursor = e.choices.iter().position(|c| c == &e.text).unwrap_or(0);
        }
        assert_eq!(app.preferences.editor.as_ref().unwrap().cursor, 0);

        app.on_key(Key::Down, &mut d);
        assert_eq!(
            app.preferences.editor.as_ref().unwrap().cursor,
            1,
            "Down moves the item cursor on a single-choice editor"
        );
        app.on_key(Key::PageDown, &mut d);
        assert_eq!(
            app.preferences.editor.as_ref().unwrap().cursor,
            1,
            "PageDown pins to the last item"
        );
        app.on_key(Key::PageUp, &mut d);
        assert_eq!(
            app.preferences.editor.as_ref().unwrap().cursor,
            0,
            "PageUp pins to the first item"
        );
        app.on_key(Key::Up, &mut d);
        assert_eq!(
            app.preferences.editor.as_ref().unwrap().cursor,
            0,
            "Wrapping to actions retains the last choice cursor"
        );
        assert_eq!(app.preferences.editor.as_ref().unwrap().button, 2);
        app.on_key(Key::Down, &mut d);
        assert_eq!(
            app.preferences.editor.as_ref().unwrap().button,
            CHOICES_FOCUS
        );
        assert_eq!(app.preferences.editor.as_ref().unwrap().cursor, 0);
        app.preferences.editor = None;

        // The multi-choice checklist keeps its own consistent language, and
        // the page keys now reach it too.
        let rs = rows(&app);
        let tools_row = rs
            .iter()
            .find(|r| {
                matches!(&r.kind, Kind::Edit(Field::Global(k)) if k == "classifier.excluded_tools")
            })
            .expect("classifier.excluded_tools row");
        open(&mut app, tools_row, &mut d);
        let count = app.preferences.editor.as_ref().unwrap().choices.len();
        assert!(count > 2, "the checklist has real content: {count}");

        app.on_key(Key::PageDown, &mut d);
        assert_eq!(
            app.preferences.editor.as_ref().unwrap().cursor,
            count - 1,
            "PageDown reaches the last tool in the checklist"
        );
        app.on_key(Key::Down, &mut d);
        assert_eq!(
            app.preferences.editor.as_ref().unwrap().button,
            0,
            "Down at the end of the checklist moves to Apply instead of wrapping to top"
        );
        app.on_key(Key::Up, &mut d);
        assert_eq!(
            app.preferences.editor.as_ref().unwrap().button,
            CHOICES_FOCUS,
            "Up returns focus to the checklist"
        );
        assert_eq!(
            app.preferences.editor.as_ref().unwrap().cursor,
            count - 1,
            "Up lands on the last tool in the checklist"
        );
        app.on_key(Key::PageUp, &mut d);
        assert_eq!(
            app.preferences.editor.as_ref().unwrap().cursor,
            0,
            "PageUp returns to the first tool"
        );
        d.engine.shutdown();
    }

    /// Walking the arrow keys down to Apply must not silently replace the
    /// choice with the last item; Enter on a focused item selects it, Apply
    /// commits it (owner, 2026-12-02: thinking effort always landed on `max`).
    #[test]
    fn arrows_to_apply_never_overwrite_a_single_choice() {
        let mut app = app();
        let mut d = super::super::test_driver("preferences-choice-apply");
        app.preferences.navigate(Page::Generation);
        settle(&mut app);
        let row = rows(&app)
            .into_iter()
            .find(|r| matches!(&r.kind, Kind::Edit(Field::Global(k)) if k == "classifier.enabled"))
            .expect("classifier.enabled row");
        open(&mut app, &row, &mut d);

        let first = app.preferences.editor.as_ref().unwrap().choices[0].clone();
        let last = app.preferences.editor.as_ref().unwrap().choices[1].clone();
        {
            let e = app.preferences.editor.as_mut().unwrap();
            e.text = first.clone();
            e.cursor = 0;
            e.button = CHOICES_FOCUS;
        }

        // One Down reaches the last item, the next reaches Apply.
        app.on_key(Key::Down, &mut d);
        app.on_key(Key::Down, &mut d);
        let e = app.preferences.editor.as_ref().unwrap();
        assert_eq!(e.button, 0, "focus reached Apply");
        assert_eq!(e.text, first, "moving to Apply must keep the chosen value");
        assert_ne!(e.text, last, "the last item was written over the choice");

        // Enter on Apply commits the choice that was actually chosen.
        app.on_key(Key::Enter, &mut d);
        d.engine.shutdown();
    }

    #[test]
    fn checklist_enter_toggles_selection_without_starting_apply_confirmation() {
        let mut app = app();
        let mut d = super::super::test_driver("preferences-enter-checklist");
        app.preferences.navigate(Page::Generation);
        settle(&mut app);
        let row = rows(&app)
            .into_iter()
            .find(|r| matches!(&r.kind, Kind::Edit(Field::Global(k)) if k == "classifier.excluded_tools"))
            .expect("checklist row");
        open(&mut app, &row, &mut d);
        let editor = app.preferences.editor.as_ref().unwrap();
        assert_eq!(editor.button, CHOICES_FOCUS);
        let first = editor.choices[editor.cursor].clone();
        let initially_checked = editor.text.split(',').any(|s| s.trim() == first);
        app.on_key(Key::Enter, &mut d);
        let editor = app.preferences.editor.as_ref().unwrap();
        assert_eq!(editor.button, CHOICES_FOCUS);
        assert!(editor.confirm_apply_at.is_none());
        assert_eq!(
            editor.text.split(',').any(|s| s.trim() == first),
            !initially_checked,
            "Enter toggles just the selected tool"
        );
        assert!(app.preferences.pending.is_none());
        app.on_key(Key::Enter, &mut d);
        assert_eq!(
            app.preferences.editor.as_ref().unwrap().confirm_apply_at,
            None
        );
        app.on_key(Key::Tab, &mut d);
        assert_eq!(app.preferences.editor.as_ref().unwrap().button, 0);
        app.on_key(Key::Enter, &mut d);
        assert!(app
            .preferences
            .editor
            .as_ref()
            .unwrap()
            .is_confirming_apply());
        assert!(app.preferences.pending.is_none());
        app.on_key(Key::ShiftTab, &mut d);
        assert_eq!(
            app.preferences.editor.as_ref().unwrap().button,
            CHOICES_FOCUS
        );
        assert!(!app
            .preferences
            .editor
            .as_ref()
            .unwrap()
            .is_confirming_apply());
        d.engine.shutdown();
    }

    /// PgUp/PgDn on the settings *page* (no editor open) still walk the rows,
    /// so the page keys answer everywhere on the screen.
    #[test]
    fn page_keys_walk_the_settings_page_when_no_editor_is_open() {
        let mut app = app();
        let mut d = super::super::test_driver("preferences-page-walk");
        app.preferences.navigate(Page::Generation);
        settle(&mut app);
        // Park somewhere with rows above, then check the page keys move the
        // selection both ways. `start` is wherever the last pickable row is.
        let rs = rows(&app);
        let last = rs.iter().rposition(Row::pickable).unwrap_or(0);
        app.preferences.location.row = last;
        app.on_key(Key::PageUp, &mut d);
        assert!(
            app.preferences.location.row < last,
            "PageUp moves the selection up"
        );
        let after_up = app.preferences.location.row;
        app.on_key(Key::PageDown, &mut d);
        assert!(
            app.preferences.location.row > after_up,
            "PageDown moves the selection down"
        );
        d.engine.shutdown();
    }
    #[test]
    fn mouse_caret_edits_settings_and_search_from_the_rendered_projection() {
        use super::super::input::{Click, Modifiers, Mouse};
        let mut app = app();
        let mut driver = super::super::test_driver("settings-text-geometry");
        for secret in [false, true] {
            app.preferences.navigate(Page::Tools);
            let row = Row::new(
                Kind::Edit(if secret {
                    Field::SetupKey
                } else {
                    Field::Global("terminal.shell".into())
                }),
                "Input",
                String::new(),
            );
            open_editor(
                &mut app,
                match &row.kind {
                    Kind::Edit(field) => field.clone(),
                    _ => unreachable!(),
                },
                &row,
            );
            let text = "abcé界e\u{301}👨\u{200d}💻abcdefghijklmnopqrstuvwxyz";
            {
                let e = app.preferences.editor.as_mut().unwrap();
                e.text = text.into();
                e.cursor = text.len();
            }
            for (width, height) in [(100, 40), (20, 8), (32, 16)] {
                let frame = super::super::draw::compose_for_test(&mut app, height, width);
                let (screen, geometry) = app
                    .hits
                    .iter()
                    .enumerate()
                    .find_map(|(screen, hit)| match hit {
                        Hit::Settings(Target::Text {
                            row,
                            editor: Some(_),
                        }) => Some((screen, *row)),
                        _ => None,
                    })
                    .expect("visible editor text row");
                if secret {
                    assert!(!ansi::plain(&frame.join("\n")).contains(text));
                }
                let expected = app.preferences.text_rows[geometry].caret_at(9);
                for kind in [Click::Press, Click::Release] {
                    app.on_key(
                        Key::Mouse(Mouse {
                            kind,
                            row: screen as u16 + 1,
                            col: 9,
                            modifiers: Modifiers::NONE,
                        }),
                        &mut driver,
                    );
                }
                let editor = app.preferences.editor.as_ref().unwrap();
                assert_eq!(editor.cursor, expected);
                assert_eq!(editor.text, text);
                assert!(editor.confirm_apply_at.is_none());
            }
            app.preferences.back();
        }
        app.preferences.navigate(Page::Models);
        app.preferences.location.query = "helloé界 world".into();
        app.preferences.location.cursor = 0;
        for height in [8, 16, 40] {
            super::super::draw::compose_for_test(&mut app, height, 60);
            let (screen, index) = app
                .hits
                .iter()
                .enumerate()
                .find_map(|(screen, hit)| match hit {
                    Hit::Settings(Target::Text { row, editor: None }) => Some((screen, *row)),
                    _ => None,
                })
                .unwrap();
            let col = app.preferences.text_rows[index].first_col as u16 + 2;
            let expected = app.preferences.text_rows[index].caret_at(col);
            for kind in [Click::Press, Click::Release] {
                app.on_key(
                    Key::Mouse(Mouse {
                        kind,
                        row: screen as u16 + 1,
                        col,
                        modifiers: Modifiers::NONE,
                    }),
                    &mut driver,
                );
            }
            assert_eq!(app.preferences.location.cursor, expected);
            assert_eq!(app.preferences.location.focus, ModelFocus::Search);
        }
        driver.engine.shutdown();
    }

    #[test]
    fn global_fields_have_one_editable_home_and_tool_timeouts_stay_in_tools() {
        let mut app = app();
        let mut owners: std::collections::BTreeMap<String, Vec<Page>> =
            std::collections::BTreeMap::new();
        for (_, page) in SECTIONS {
            app.preferences.navigate(page.clone());
            for row in rows(&app) {
                if let Kind::Edit(Field::Global(key)) = row.kind {
                    owners.entry(key).or_default().push(page.clone());
                }
            }
        }
        for (key, pages) in &owners {
            assert_eq!(pages.len(), 1, "duplicate {key}: {pages:?}");
        }
        for key in [
            "terminal.command_timeout",
            "permissions.timeout",
            "questions.timeout",
        ] {
            assert_eq!(owners.get(key), Some(&vec![Page::Tools]), "{key}");
        }
        for key in [
            "retry.max_attempts",
            "retry.initial_delay",
            "retry.max_delay",
            "retry.attempts_per_key",
            "network.stream_idle_timeout",
            "network.connect_timeout",
            "network.probe_timeout",
        ] {
            assert_eq!(owners.get(key), Some(&vec![Page::Runtime]), "{key}");
        }
        assert!(SECTIONS.iter().all(|(name, page)| *name == page.title()));
        assert!(SECTIONS
            .iter()
            .enumerate()
            .all(|(index, (_, page))| index == page.tab()));
    }

    #[test]
    fn appearance_page_has_no_preview_and_contains_themes_and_shortcuts() {
        let mut app = app();
        app.preferences.navigate(Page::Appearance);
        settle(&mut app);
        let rs = rows(&app);
        assert_eq!(rs[0].label, "THEMES");
        assert_eq!(rs[1].label, "Color theme");
        assert_eq!(rs[2].label, "Conversation side panel");
        assert_eq!(rs[3].label, "SHORTCUTS");
        assert!(rs
            .iter()
            .any(|r| matches!(&r.kind, Kind::Shortcut(id) if id == "toggle_drafts")));

        let (sink, _) = render(&app, 100, 32);
        let rendered = sink.lines.join("\n");
        assert!(rendered.contains("THEMES"));
        assert!(rendered.contains("SHORTCUTS"));
        assert!(!rendered.contains("Preview Start"));
        assert!(!rendered.contains("Preview End"));
        assert!(!rendered.contains("Add an LRU cache"));
    }

    #[test]
    fn runtime_page_contains_only_resilience_and_network_timeouts() {
        let mut app = app();
        app.preferences.navigate(Page::Runtime);
        let rs = rows(&app);
        assert!(rs.iter().any(|r| r.label == "RETRY & RESILIENCE"));
        assert!(rs.iter().any(|r| r.label == "NETWORK & STREAM TIMEOUTS"));
        assert!(rs.iter().all(|r| r.label != "SYSTEM TIMEOUTS"));

        let keys: Vec<_> = rs
            .iter()
            .filter_map(|r| match &r.kind {
                Kind::Edit(Field::Global(k)) => Some(k.as_str()),
                _ => None,
            })
            .collect();
        assert!(keys.contains(&"retry.max_attempts"));
        assert!(keys.contains(&"retry.initial_delay"));
        assert!(keys.contains(&"retry.max_delay"));
        assert!(keys.contains(&"retry.attempts_per_key"));
        assert!(keys.contains(&"network.stream_idle_timeout"));
        for key in [
            "terminal.command_timeout",
            "permissions.timeout",
            "questions.timeout",
        ] {
            assert!(!keys.contains(&key), "{key} belongs only to Tools");
        }
    }

    #[test]
    fn connections_page_does_not_contain_retry_group() {
        let mut app = app();
        app.preferences.navigate(Page::Connections);
        let rs = rows(&app);
        assert!(rs.iter().all(|r| r.label != "RETRY"));
        assert!(rs.iter().all(|r| match &r.kind {
            Kind::Edit(Field::Global(k)) => !k.starts_with("retry."),
            _ => true,
        }));
    }

    /// A theme row says what it looks like: two chips in the theme's own colours,
    /// and an explicit active marker rather than the same grey for all three.
    #[test]
    fn a_theme_row_carries_its_own_colour_chip() {
        let mut app = app();
        app.preferences.location.page = Page::Themes;
        app.theme = theme::ThemeMode::Cyan;
        let rs = rows(&app);
        let amber = rs
            .iter()
            .find(|r| matches!(r.kind, Kind::Theme(theme::ThemeMode::Amber)))
            .expect("the amber row");
        let rendered = draw_row(amber, false, 100, None).join("\n");
        let accent = ansi::encode(
            theme::build_with(amber.background, theme::ThemeMode::Amber).of(ansi::Role::Accent),
            amber.color_depth,
            false,
        );
        assert!(
            rendered.contains(&accent),
            "the amber row must chip the amber accent: {:?}",
            ansi::plain(&rendered)
        );

        let active = rs
            .iter()
            .find(|r| matches!(r.kind, Kind::Theme(theme::ThemeMode::Cyan)))
            .expect("the active row");
        let rendered = draw_row(active, false, 100, None).join("\n");
        assert!(
            ansi::plain(&rendered).contains("active"),
            "the active theme must be marked: {:?}",
            ansi::plain(&rendered)
        );
    }

    #[test]
    fn model_rows_displays_catalog_when_settings_has_only_active_model() {
        let mut app = app();
        app.providers = serde_json::json!({
            "providers": [
                {
                    "name": "test-prov",
                    "models": [
                        { "id": "model-1", "context": 128000 },
                        { "id": "model-2", "context": 200000 },
                        { "id": "model-3", "context": 64000 }
                    ]
                }
            ]
        });
        app.settings = serde_json::json!({
            "provider": "test-prov",
            "models": [
                { "id": "model-1", "context": 128000 }
            ],
            "settings": {
                "provider": "test-prov",
                "model": "model-1"
            }
        });
        app.preferences.location.provider = "test-prov".into();
        let rows = model_rows(&app);
        let ids: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
        assert!(ids.contains(&"model-1"));
        assert!(ids.contains(&"model-2"));
        assert!(ids.contains(&"model-3"));
    }

    #[test]
    fn model_config_navigates_to_read_only_pricing_facts_and_scrolls_to_bottom() {
        let mut app = app();
        let mut d = super::super::test_driver("model-config-walk-facts");
        app.providers = serde_json::json!({
            "providers": [
                {
                    "name": "prov",
                    "models": [
                        { "id": "m1", "context": 128000 }
                    ]
                }
            ]
        });
        app.preferences.navigate(Page::ModelConfig {
            provider: "prov".into(),
            model: "m1".into(),
        });
        settle(&mut app);
        let rs = rows(&app);
        assert!(rs.len() > 15);
        // Key::End moves to the last navigable row, which is the last Kind::Fact row
        app.on_key(Key::End, &mut d);
        let last_nav = rs.iter().rposition(Row::navigable).unwrap();
        assert_eq!(app.preferences.location.row, last_nav);
        assert_eq!(last_nav, rs.len() - 1);
        assert!(matches!(rs[app.preferences.location.row].kind, Kind::Fact));

        // When drawing this selected read-only row:
        let lines = draw_row(&rs[app.preferences.location.row], true, 80, None);
        let joined = lines.join("\n");
        // Must NOT have chevron ❯
        assert!(
            !joined.contains('❯'),
            "Read-only row must not draw chevron: {joined}"
        );
        // Must contain ACCENT styling
        assert!(
            joined.contains(&ACCENT.to_string()),
            "Read-only focused row must use theme accent: {joined}"
        );

        d.engine.shutdown();
    }

    #[test]
    fn row_labels_and_values_expand_without_truncation_when_focused() {
        let row = Row::new(
            Kind::Edit(Field::ModelCachedPrice {
                provider: "prov".into(),
                model: "m1".into(),
            }),
            "Cached read price ($/M tokens)",
            "[ Unknown / not applicable ]".to_string(),
        );
        // Unselected at 54 width: truncated
        let unselected = draw_row(&row, false, 54, None).join("\n");
        assert!(
            unselected.contains('…'),
            "unfocused must be truncated: {unselected}"
        );

        // Selected at 54 width: fully expanded!
        let selected = draw_row(&row, true, 54, None).join("\n");
        assert!(
            !selected.contains('…'),
            "focused must NOT be truncated: {selected}"
        );
        assert!(selected.contains("Cached read price ($/M tokens)"));
    }

    #[test]
    fn tools_rows_places_process_control_directly_under_terminal() {
        let mut app = app();
        app.preferences.navigate(Page::Tools);
        let list = rows(&app);
        let headers: Vec<&str> = list
            .iter()
            .filter(|r| matches!(r.kind, Kind::Fact))
            .map(|r| r.label.as_str())
            .collect();
        let term_pos = headers
            .iter()
            .position(|&h| h == "TERMINAL (terminal_use)")
            .unwrap();
        let proc_pos = headers
            .iter()
            .position(|&h| h == "PROCESS CONTROL (process_control)")
            .unwrap();
        let inspect_pos = headers
            .iter()
            .position(|&h| h == "INSPECT FILES (inspect_file)")
            .unwrap();
        assert_eq!(proc_pos, term_pos + 1);
        assert_eq!(inspect_pos, proc_pos + 1);
    }

    #[test]
    fn auxiliary_thinking_matches_model_options_without_auto_and_cycles_inline() {
        let mut app = app();
        let mut d = super::super::test_driver("aux-thinking-parity");
        app.providers = serde_json::json!({
            "providers": [
                {
                    "name": "9router",
                    "api": "9router",
                    "models": [
                        {
                            "id": "router-model",
                            "thinking": true,
                            "metadata": { "capabilities": { "reasoning": true } },
                            "reasoning_options": ["off", "low", "high"]
                        },
                        {
                            "id": "no-reason",
                            "thinking": false,
                            "known": ["thinking"],
                            "metadata": { "capabilities": { "reasoning": false } }
                        }
                    ]
                }
            ]
        });
        app.settings = serde_json::json!({
            "provider": "9router",
            "models": [
                {
                    "id": "router-model",
                    "thinking": true,
                    "metadata": { "capabilities": { "reasoning": true } },
                    "reasoning_options": ["off", "low", "high"]
                },
                {
                    "id": "no-reason",
                    "thinking": false,
                    "known": ["thinking"],
                    "metadata": { "capabilities": { "reasoning": false } }
                }
            ],
            "settings": {
                "provider": "9router",
                "model": "router-model"
            },
            "configuration": {
                "classifier": { "thinking": null },
                "title": { "thinking": null },
                "compact": { "model": { "provider": "9router", "id": "no-reason" }, "thinking": null }
            }
        });

        let choices = aux_thinking_choices(&app, "classifier");
        assert!(
            !choices
                .iter()
                .any(|c| c.eq_ignore_ascii_case("auto") || c.eq_ignore_ascii_case("default")),
            "aux thinking must NOT invent auto or default choices: {choices:?}"
        );
        assert_eq!(
            choices,
            vec!["off", "low", "high"],
            "must respect Alt+C reasoning_options without default"
        );

        let gen_rows = sampling_rows(&app);
        let cls_row = gen_rows
            .iter()
            .find(|r| r.label == "classifier.thinking")
            .unwrap();
        assert_eq!(cls_row.value, "‹ off  › · off, low, high");
        assert!(cls_row.note.is_empty(), "must not append nav/default note");
        let rendered = draw_row(cls_row, false, 60, None).join("\n");
        assert!(
            !rendered.contains('…') && rendered.contains("‹ off  › · off, low, high"),
            "aux thinking row must not truncate options: {rendered}"
        );

        // Fixed pill alignment: all choices share identical inner width (no jumping ‹ ›)
        let labels = ["off", "low", "high"];
        let pills: Vec<String> = labels.iter().map(|c| fixed_pill(c, &labels)).collect();
        assert_eq!(pills[0], "‹ off  ›");
        assert_eq!(pills[1], "‹ low  ›");
        assert_eq!(pills[2], "‹ high ›");
        assert!(pills
            .iter()
            .all(|p| p.chars().count() == pills[2].chars().count()));
        let odd_even = ["x", "xxxx"];
        assert_eq!(fixed_pill("x", &odd_even), "‹  x   ›");
        assert_eq!(fixed_pill("xxxx", &odd_even), "‹ xxxx ›");

        let cmp_row = gen_rows
            .iter()
            .find(|r| r.label == "compact.thinking")
            .unwrap();
        assert!(matches!(cmp_row.kind, Kind::Fact));
        assert_eq!(cmp_row.value, "Unavailable");

        // Pressing Enter on Unavailable row must not open editor
        open_editor(&mut app, Field::Global("compact.thinking".into()), cmp_row);
        assert!(app.preferences.editor.is_none());

        // Pressing Enter on supported row opens choices matching main model (no "auto" / "default")
        open_editor(
            &mut app,
            Field::Global("classifier.thinking".into()),
            cls_row,
        );
        let ed = app.preferences.editor.as_ref().unwrap();
        assert_eq!(ed.choices, choices);
        app.preferences.editor = None;

        // Wrap-around cycling: Left from first ("off") wraps to last ("high"), Right from last wraps to first
        app.panel = Panel::Settings;
        app.session = Some(d.engine.open(".").unwrap().id());
        app.preferences.navigate(Page::Generation);
        let cls_idx = rows(&app)
            .iter()
            .position(|r| r.label == "classifier.thinking")
            .unwrap();
        app.preferences.location.row = cls_idx;
        let models_backup = app.settings["models"].clone();
        let settings_backup = app.settings["settings"].clone();
        let flush = |app: &mut App, d: &mut Driver| {
            assert!(flush_deferred(app, d, true));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while app.preferences.pending.is_some() && std::time::Instant::now() < deadline {
                if let Ok(ev) = d.events.recv_timeout(std::time::Duration::from_millis(50)) {
                    app.on_event(ev);
                }
            }
            app.settings["models"] = models_backup.clone();
            app.settings["settings"] = settings_backup.clone();
        };

        // Spamming Left/Right 25 times updates UI optimistically with ZERO IPC until debounce expires
        let serial_before = app.preferences.serial;
        for _ in 0..25 {
            app.on_key(Key::Right, &mut d);
        }
        assert_eq!(
            app.preferences.serial, serial_before,
            "spamming arrows must NOT write/IPC on every keypress"
        );
        assert_eq!(app.preferences.deferred_apply.len(), 1);
        // 25 steps mod 3 choices = index 1 ("low")
        assert_eq!(
            app.settings["configuration"]["classifier"]["thinking"],
            json!("low")
        );
        flush(&mut app, &mut d);
        assert_eq!(
            app.preferences.serial,
            serial_before + 1,
            "must coalesce spam burst into exactly 1 save"
        );
        assert_eq!(
            app.settings["configuration"]["classifier"]["thinking"],
            json!("low")
        );

        // Reset back to "off", then verify Left wraps to "high" and Right wraps to "off"
        app.preferences.location.row = rows(&app)
            .iter()
            .position(|r| r.label == "classifier.thinking")
            .unwrap();
        app.on_key(Key::Left, &mut d);
        flush(&mut app, &mut d);
        assert_eq!(
            app.settings["configuration"]["classifier"]["thinking"],
            json!("off")
        );
        app.preferences.location.row = rows(&app)
            .iter()
            .position(|r| r.label == "classifier.thinking")
            .unwrap();
        app.on_key(Key::Left, &mut d);
        flush(&mut app, &mut d);
        assert_eq!(
            app.settings["configuration"]["classifier"]["thinking"],
            json!("high")
        );
        app.preferences.location.row = rows(&app)
            .iter()
            .position(|r| r.label == "classifier.thinking")
            .unwrap();
        app.on_key(Key::Right, &mut d);
        flush(&mut app, &mut d);
        assert_eq!(
            app.settings["configuration"]["classifier"]["thinking"],
            json!("off")
        );

        // Theme/Sidebar spam cycling also debounces config writes
        app.preferences.navigate(Page::Appearance);
        let theme_row = rows(&app)
            .iter()
            .position(|r| r.kind == Kind::Navigate(Page::Themes))
            .unwrap();
        app.preferences.location.row = theme_row;
        let start_theme = app.theme;
        app.on_key(Key::Right, &mut d);
        app.on_key(Key::Right, &mut d);
        assert_eq!(app.theme, start_theme.next().next());
        assert_eq!(app.preferences.deferred_config.len(), 1);
        assert!(flush_deferred(&mut app, &mut d, true));
        assert!(app.preferences.deferred_config.is_empty());

        d.engine.shutdown();
    }

    #[test]
    fn sub_agent_models_inline_ui_maps_exact_rows_and_never_switches_main_model() {
        let mut d = super::super::test_driver("sub-agent-ui");
        let mut app = App::for_test();
        app.panel = Panel::Settings;
        app.providers = json!({
            "providers": [
                {
                    "name": "9router",
                    "models": [
                        {"id": "ag/claude-opus-4-6-thinking"},
                        {"id": "bzl/gpt-5.4"},
                        {"id": "cbai/glm-5.3"}
                    ]
                }
            ]
        });
        app.settings = json!({
            "provider": "9router",
            "model": "ag/claude-opus-4-6-thinking",
            "configuration": {
                "sub_agent": {
                    "models": []
                }
            }
        });
        app.preferences.navigate(Page::SubAgentModels);
        let rs = rows(&app);
        assert!(rs.iter().any(|r| r.label == "ADDED MODELS"));
        assert!(rs.iter().any(|r| r.label == "ALL MODELS"));
        assert!(
            !rs.iter().any(|r| matches!(r.kind, Kind::Model { .. })),
            "SubAgentModels must never emit Kind::Model which switches the main AI"
        );
        // Apply and Cancel are on the page itself, between the two sections,
        // and present even with nothing staged: no new screen ever opens.
        let labels: Vec<&str> = rs.iter().map(|r| r.label.as_str()).collect();
        let apply_at = labels
            .iter()
            .position(|l| *l == "Apply")
            .expect("Apply on page");
        let cancel_at = labels
            .iter()
            .position(|l| *l == "Cancel")
            .expect("Cancel on page");
        let all_at = labels.iter().position(|l| *l == "ALL MODELS").unwrap();
        assert!(
            apply_at < cancel_at && cancel_at < all_at,
            "layout: added, Apply, Cancel, all"
        );
        // The buttons render like the standard editor's: label only, no value
        // text, no brackets.
        assert!(
            rs.iter()
                .any(|r| r.kind == Kind::SubAgentApply && r.label == "Apply" && r.value.is_empty()),
            "Apply is a plain standard button"
        );

        let before_model = app.model().to_string();
        let (sink, _) = render_interactive(&mut app, 100, 30);
        let plain: Vec<String> = sink.lines.iter().map(|l| ansi::plain(l)).collect();
        let line_idx = plain
            .iter()
            .position(|l| l.contains("9router:bzl/gpt-5.4"))
            .unwrap();
        let all_rs = rows(&app);
        let target_idx = all_rs
            .iter()
            .position(|r| r.label == "9router:bzl/gpt-5.4")
            .unwrap();
        assert_eq!(sink.owner[line_idx], Hit::Settings(Target::Row(target_idx)));

        // First click moves focus only; second click adds disabled immediately.
        click(&mut app, Target::Row(target_idx), 10, &mut d);
        assert_eq!(app.preferences.location.row, target_idx);
        assert_eq!(app.model(), before_model);
        assert_eq!(
            app.settings["configuration"]["sub_agent"]["models"],
            json!([]),
            "first click on an unfocused row must only move focus, never immediately add"
        );
        click(&mut app, Target::Row(target_idx), 10, &mut d);
        assert_eq!(app.model(), before_model);
        assert_eq!(
            app.settings["configuration"]["sub_agent"]["models"],
            json!([{"provider": "9router", "id": "bzl/gpt-5.4", "enabled": false}]),
            "a disabled add is realtime"
        );

        // Enter on the added row stages the toggle on the page: the row shows
        // the staged value, nothing is written yet, Apply is what writes.
        let toggle_idx = rows(&app)
            .iter()
            .position(|r| matches!(r.kind, Kind::SubAgentToggle { .. }))
            .unwrap();
        app.preferences.location.row = toggle_idx;
        app.preferences.location.focus = ModelFocus::List;
        key(&mut app, &Key::Enter, &mut d);
        assert_eq!(
            app.settings["configuration"]["sub_agent"]["models"],
            json!([{"provider": "9router", "id": "bzl/gpt-5.4", "enabled": false}]),
            "toggling must not save before Apply"
        );
        assert!(
            rows(&app)
                .get(toggle_idx)
                .is_some_and(|r| r.value == "enabled"),
            "the staged state shows on the row itself"
        );
        assert!(app
            .preferences
            .notice
            .as_ref()
            .is_some_and(|n| n.text.contains("Pending 9router:bzl/gpt-5.4 as enabled")));
        assert!(
            app.preferences.sub_agent_draft.is_some(),
            "staged on the page"
        );

        // Apply (always on the page) commits the staged pool in one write and
        // returns to Generation once valid.
        let apply_idx = rows(&app)
            .iter()
            .position(|r| r.kind == Kind::SubAgentApply)
            .unwrap();
        app.preferences.location.row = apply_idx;
        key(&mut app, &Key::Enter, &mut d);
        assert_eq!(
            app.settings["configuration"]["sub_agent"]["models"],
            json!([{"provider": "9router", "id": "bzl/gpt-5.4", "enabled": true}])
        );
        assert!(app.preferences.sub_agent_draft.is_none());
        assert_eq!(
            app.preferences.location.page,
            Page::Generation,
            "valid Apply must return to Generation"
        );

        // Re-enter SubAgentModels; Cancel with nothing staged says so and returns to Generation.
        app.preferences.navigate(Page::SubAgentModels);
        app.preferences.location.focus = ModelFocus::List;
        let cancel_idx = rows(&app)
            .iter()
            .position(|r| r.kind == Kind::SubAgentCancel)
            .unwrap();
        app.preferences.location.row = cancel_idx;
        key(&mut app, &Key::Enter, &mut d);
        assert!(app
            .preferences
            .notice
            .as_ref()
            .is_some_and(|n| n.text.contains("No pending sub-agent model changes")));
        assert_eq!(
            app.preferences.location.page,
            Page::Generation,
            "Cancel must return to Generation"
        );

        // Re-enter, stage a disable, then Cancel discards it and returns to Generation.
        app.preferences.navigate(Page::SubAgentModels);
        app.preferences.location.focus = ModelFocus::List;
        let toggle_idx = rows(&app)
            .iter()
            .position(|r| matches!(r.kind, Kind::SubAgentToggle { .. }))
            .unwrap();
        app.preferences.location.row = toggle_idx;
        key(&mut app, &Key::Enter, &mut d);
        assert!(app.preferences.sub_agent_draft.is_some());
        let cancel_idx = rows(&app)
            .iter()
            .position(|r| r.kind == Kind::SubAgentCancel)
            .unwrap();
        app.preferences.location.row = cancel_idx;
        key(&mut app, &Key::Enter, &mut d);
        assert!(app.preferences.sub_agent_draft.is_none());
        assert_eq!(
            app.settings["configuration"]["sub_agent"]["models"],
            json!([{"provider": "9router", "id": "bzl/gpt-5.4", "enabled": true}]),
            "Cancel discards the staged change"
        );
        assert_eq!(
            app.preferences.location.page,
            Page::Generation,
            "Cancel after staging must return to Generation"
        );
        app.preferences.navigate(Page::SubAgentModels);
        app.preferences.location.focus = ModelFocus::List;

        // Active sub-agent guard: while a worker runs on bzl/gpt-5.4, neither
        // disabling nor removing is allowed — and it is a warning, not a red
        // error: the state blocks the action, nothing failed.
        app.sub_agents.push(runeengine::proto::SubAgentSummary {
            id: "sa_1".into(),
            name: "auditor".into(),
            model: "9router:bzl/gpt-5.4".into(),
            mode: "read_only".into(),
            path: None,
            task: "audit".into(),
            status: "running".into(),
            step: 1,
            step_warning: None,
            tok_in: 0,
            tok_out: 0,
            cache_in: 0,
            cost_micros: None,
            files_modified: Vec::new(),
            started_at: 1,
            finished_at: None,
            error: None,
            summary: None,
            tasks: Vec::new(),
            pending_permission: None,
            log_path: String::new(),
        });
        let toggle_idx = rows(&app)
            .iter()
            .position(|r| matches!(r.kind, Kind::SubAgentToggle { .. }))
            .unwrap();
        app.preferences.location.row = toggle_idx;
        app.preferences.location.focus = ModelFocus::List;
        key(&mut app, &Key::Enter, &mut d);
        assert_eq!(
            app.settings["configuration"]["sub_agent"]["models"],
            json!([{"provider": "9router", "id": "bzl/gpt-5.4", "enabled": true}]),
            "an active sub-agent's model must not be disabled"
        );
        assert!(app
            .preferences
            .notice
            .as_ref()
            .is_some_and(|n| n.text.contains("Cannot disable")));
        assert!(
            app.preferences
                .notice
                .as_ref()
                .is_some_and(|n| n.tone == Tone::Warning),
            "a blocked-by-state notice is a warning, not a red error"
        );
        let all_target_idx = rows(&app)
            .iter()
            .position(|r| matches!(r.kind, Kind::SubAgentAdd { ref id, .. } if id == "bzl/gpt-5.4"))
            .unwrap();
        app.preferences.location.row = all_target_idx;
        app.preferences.location.focus = ModelFocus::List;
        key(&mut app, &Key::Enter, &mut d);
        assert_eq!(
            app.settings["configuration"]["sub_agent"]["models"],
            json!([{"provider": "9router", "id": "bzl/gpt-5.4", "enabled": true}]),
            "an active sub-agent's model must not be removed"
        );

        // Stage the disable while idle; then a worker starts: Apply refuses
        // the write but keeps the staged change for later.
        app.sub_agents[0].status = "done".into();
        let toggle_idx = rows(&app)
            .iter()
            .position(|r| matches!(r.kind, Kind::SubAgentToggle { .. }))
            .unwrap();
        app.preferences.location.row = toggle_idx;
        app.preferences.location.focus = ModelFocus::List;
        key(&mut app, &Key::Enter, &mut d);
        assert!(
            app.preferences.sub_agent_draft.is_some(),
            "staged while no worker runs"
        );
        app.sub_agents[0].status = "running".into();
        let apply_idx = rows(&app)
            .iter()
            .position(|r| r.kind == Kind::SubAgentApply)
            .unwrap();
        app.preferences.location.row = apply_idx;
        key(&mut app, &Key::Enter, &mut d);
        assert_eq!(
            app.settings["configuration"]["sub_agent"]["models"],
            json!([{"provider": "9router", "id": "bzl/gpt-5.4", "enabled": true}]),
            "Apply must not disable a model an active worker uses"
        );
        assert!(
            app.preferences.sub_agent_draft.is_some(),
            "the refused stage survives for later"
        );
        assert_eq!(
            app.preferences.location.page,
            Page::SubAgentModels,
            "refused Apply must stay on SubAgentModels"
        );
        // The worker finishes; Apply now commits the staged disable and returns to Generation.
        app.sub_agents[0].status = "done".into();
        app.preferences.location.row = apply_idx;
        key(&mut app, &Key::Enter, &mut d);
        assert_eq!(
            app.settings["configuration"]["sub_agent"]["models"],
            json!([{"provider": "9router", "id": "bzl/gpt-5.4", "enabled": false}])
        );
        assert_eq!(
            app.preferences.location.page,
            Page::Generation,
            "valid Apply after worker finishes must return to Generation"
        );
        app.preferences.navigate(Page::SubAgentModels);
        app.preferences.location.focus = ModelFocus::List;
        app.preferences.pending = None;

        // Backspace must NOT delete anything in ADDED MODELS or ALL MODELS;
        // Delete on ALL MODELS must also do nothing — only Delete on ADDED MODELS removes.
        let toggle_idx = rows(&app)
            .iter()
            .position(|r| matches!(r.kind, Kind::SubAgentToggle { .. }))
            .unwrap();
        app.preferences.location.row = toggle_idx;
        app.preferences.location.focus = ModelFocus::List;
        key(&mut app, &Key::Backspace, &mut d);
        assert_eq!(
            app.settings["configuration"]["sub_agent"]["models"],
            json!([{"provider": "9router", "id": "bzl/gpt-5.4", "enabled": false}]),
            "Backspace must never remove a sub-agent model"
        );
        let all_idx = rows(&app)
            .iter()
            .position(|r| matches!(r.kind, Kind::SubAgentAdd { ref id, .. } if id == "bzl/gpt-5.4"))
            .unwrap();
        app.preferences.location.row = all_idx;
        key(&mut app, &Key::Delete, &mut d);
        assert_eq!(
            app.settings["configuration"]["sub_agent"]["models"],
            json!([{"provider": "9router", "id": "bzl/gpt-5.4", "enabled": false}]),
            "Delete on ALL MODELS must not remove entries from the pool"
        );
        app.preferences.location.row = toggle_idx;
        key(&mut app, &Key::Delete, &mut d);
        assert_eq!(
            app.settings["configuration"]["sub_agent"]["models"],
            json!([]),
            "removing a disabled entry from ADDED MODELS with Delete is immediate"
        );
        // Add again, enable it, then Del on ADDED MODELS stages the removal.
        let all_idx = rows(&app)
            .iter()
            .position(|r| matches!(r.kind, Kind::SubAgentAdd { ref id, .. } if id == "bzl/gpt-5.4"))
            .unwrap();
        app.preferences.location.row = all_idx;
        key(&mut app, &Key::Enter, &mut d);
        app.preferences.pending = None;
        let toggle_idx = rows(&app)
            .iter()
            .position(|r| matches!(r.kind, Kind::SubAgentToggle { .. }))
            .unwrap();
        app.preferences.location.row = toggle_idx;
        key(&mut app, &Key::Enter, &mut d);
        let apply_idx = rows(&app)
            .iter()
            .position(|r| r.kind == Kind::SubAgentApply)
            .unwrap();
        app.preferences.location.row = apply_idx;
        key(&mut app, &Key::Enter, &mut d);
        assert_eq!(
            app.settings["configuration"]["sub_agent"]["models"],
            json!([{"provider": "9router", "id": "bzl/gpt-5.4", "enabled": true}])
        );
        assert_eq!(app.preferences.location.page, Page::Generation);
        app.preferences.navigate(Page::SubAgentModels);
        app.preferences.location.focus = ModelFocus::List;
        app.preferences.pending = None;
        let toggle_idx = rows(&app)
            .iter()
            .position(|r| matches!(r.kind, Kind::SubAgentToggle { .. }))
            .unwrap();
        app.preferences.location.row = toggle_idx;
        key(&mut app, &Key::Delete, &mut d);
        assert_eq!(
            app.settings["configuration"]["sub_agent"]["models"],
            json!([{"provider": "9router", "id": "bzl/gpt-5.4", "enabled": true}]),
            "Del stages an enabled removal"
        );
        assert!(app.preferences.sub_agent_draft.is_some());
        let apply_idx = rows(&app)
            .iter()
            .position(|r| r.kind == Kind::SubAgentApply)
            .unwrap();
        app.preferences.location.row = apply_idx;
        key(&mut app, &Key::Enter, &mut d);
        assert_eq!(
            app.settings["configuration"]["sub_agent"]["models"],
            json!([])
        );
        assert_eq!(app.preferences.location.page, Page::Generation);

        d.engine.shutdown();
    }

    #[test]
    fn model_page_shortcuts_trigger_refresh_and_model_id_with_anti_spam() {
        let mut app = app();
        let mut d = super::super::test_driver("model-shortcuts-antispam");
        app.preferences.navigate(Page::Models);
        app.preferences.location.provider = "alpha".into();
        app.preferences.location.focus = ModelFocus::List;
        settle(&mut app);

        // Alt+I opens the custom model ID editor and repeated Alt+I does not replace it.
        assert!(key(&mut app, &Key::Alt('i'), &mut d));
        let editor_id = app.preferences.editor.as_ref().unwrap().id;
        assert!(matches!(
            app.preferences.editor.as_ref().unwrap().field,
            Field::Model
        ));
        assert!(key(&mut app, &Key::Alt('i'), &mut d));
        assert_eq!(app.preferences.editor.as_ref().unwrap().id, editor_id);
        app.preferences.editor = None;

        // Alt+R starts catalog refresh; repeat Alt+R and Alt+I are ignored with bullet feedback.
        assert!(key(&mut app, &Key::Alt('r'), &mut d));
        let (tok, who) = app.preferences.catalogue_pending.clone().unwrap();
        assert_eq!(who, "alpha");
        let serial_after_first = app.preferences.serial;
        let refresh_row = rows(&app)
            .into_iter()
            .find(|r| matches!(r.kind, Kind::Refresh(_)))
            .unwrap();
        assert!(refresh_row.value.contains("Refreshing"));
        assert!(refresh_row.help.contains("• "));

        assert!(key(&mut app, &Key::Alt('r'), &mut d));
        assert_eq!(app.preferences.serial, serial_after_first);
        assert_eq!(app.preferences.catalogue_pending.as_ref().unwrap().0, tok);
        assert!(app
            .preferences
            .notice
            .as_ref()
            .is_some_and(|n| n.text.contains("• ") && n.text.contains("already running")));
        assert!(key(&mut app, &Key::Alt('i'), &mut d));
        assert!(app.preferences.editor.is_none());
        assert!(app.preferences.notice.as_ref().is_some_and(
            |n| n.text.contains("• ") && n.text.contains("Wait for the current operation")
        ));

        // Fallback help clarifies actual precedence (last-used valid model wins).
        let fallback_row = rows(&app)
            .into_iter()
            .find(|r| matches!(r.kind, Kind::Default(_)))
            .unwrap();
        assert!(fallback_row.help.contains("no valid last-used model"));

        d.engine.shutdown();
    }

    #[test]
    fn model_shortcuts_work_in_search_and_all_provider_views_but_not_in_editor() {
        let mut app = app();
        let mut d = super::super::test_driver("model-shortcut-flex");
        app.preferences.navigate(Page::Models);
        app.preferences.location.provider = "all".into();
        app.preferences.location.focus = ModelFocus::Search;
        app.preferences.location.query = "z-model".into();
        app.preferences.location.cursor = 7;

        // Alt+I works even from search focus and `All models`, targeting the
        // active session provider instead of demanding a chevron selection.
        assert!(key(&mut app, &Key::Alt('i'), &mut d));
        assert!(matches!(
            app.preferences.editor.as_ref().unwrap().field,
            Field::Model
        ));
        assert_eq!(app.preferences.location.query, "z-model");
        let editor_id = app.preferences.editor.as_ref().unwrap().id;

        // While the modal editor is open, Alt+I/Alt+R do not trigger Models actions.
        assert!(key(&mut app, &Key::Alt('i'), &mut d));
        assert_eq!(app.preferences.editor.as_ref().unwrap().id, editor_id);
        assert!(key(&mut app, &Key::Alt('r'), &mut d));
        assert!(app.preferences.catalogue_pending.is_none());
        app.preferences.editor = None;

        // Alt+R from search with `All models` refreshes the active provider.
        assert!(key(&mut app, &Key::Alt('r'), &mut d));
        let (_, who) = app.preferences.catalogue_pending.clone().unwrap();
        assert_eq!(who, "alpha");
        assert_eq!(app.preferences.location.query, "z-model");
        d.engine.shutdown();
    }

    #[test]
    fn connection_add_allows_case_distinct_names_and_rejects_exact_duplicate() {
        let mut app = app();
        let mut d = super::super::test_driver("provider-case-ui");
        app.preferences.navigate(Page::Setup("compatible".into()));
        app.preferences.setup = Some(ProviderDraft {
            preset: "compatible".into(),
            name: "ALPHA".into(),
            url: "https://example.com/v1".into(),
            key_name: "Primary".into(),
            key: "sk-test".into(),
            model: String::new(),
            service: false,
            format: "openai".into(),
        });
        connect_model(&mut app, &mut d);
        assert!(
            app.preferences
                .notice
                .as_ref()
                .is_none_or(|n| !n.text.contains("already exists")),
            "ALPHA must be distinct from alpha"
        );
        // Drain the driver's pending add result.
        while let Ok(event) = d.events.try_recv() {
            app.on_event(event);
        }
        app.preferences.setup = Some(ProviderDraft {
            preset: "compatible".into(),
            name: "alpha".into(),
            url: "https://example.com/v1".into(),
            key_name: "Primary".into(),
            key: "sk-test".into(),
            model: String::new(),
            service: false,
            format: "openai".into(),
        });
        connect_model(&mut app, &mut d);
        assert!(app
            .preferences
            .notice
            .as_ref()
            .is_some_and(|n| n.text.contains("already exists") && n.tone == Tone::Warning));
        let rendered = render(&app, 100, 30)
            .0
            .lines
            .iter()
            .map(|l| ansi::plain(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !rendered.contains("Error: A connection named"),
            "duplicate-name validation must render as plain yellow warning without Error: prefix: {rendered}"
        );
        d.engine.shutdown();
    }

    #[test]
    fn add_preset_uses_exact_case_when_suggesting_connection_name() {
        let mut app = app();
        let mut d = super::super::test_driver("preset-case-exact");
        let row = Row::new(Kind::AddPreset("ALPHA".into()), "ALPHA", String::new());
        open(&mut app, &row, &mut d);
        assert_eq!(
            app.preferences.setup.as_ref().unwrap().name,
            "ALPHA",
            "existing lowercase `alpha` must not rename preset `ALPHA` to `ALPHA-2`"
        );
        let row_exact = Row::new(Kind::AddPreset("alpha".into()), "alpha", String::new());
        open(&mut app, &row_exact, &mut d);
        assert_eq!(
            app.preferences.setup.as_ref().unwrap().name,
            "alpha-2",
            "an exact-case match still appends -2"
        );
        d.engine.shutdown();
    }

    #[test]
    fn shortcut_capture_modal_is_centered_and_minimal() {
        let mut app = App::for_test();
        app.panel = Panel::Settings;
        app.preferences.navigate(Page::Appearance);
        app.preferences.shortcut_capture = Some(ShortcutCapture {
            id: "toggle_sidebar".into(),
            title: "Toggle side panel".into(),
            default_chord: "Ctrl+O".into(),
            detected: None,
            error: None,
        });
        let (sink, _) = render(&app, 100, 34);
        let plain_lines: Vec<String> = sink.lines.iter().map(|l| ansi::plain(l)).collect();
        let full = plain_lines.join("\n");
        assert!(!full.contains("REBIND ·"));
        assert!(!full.contains("Current:"));
        assert!(!full.contains("Enter your key"));
        let waiting_idx = plain_lines
            .iter()
            .position(|l| l.contains("Waiting for key combination…"))
            .unwrap();
        let line = &plain_lines[waiting_idx];
        let leading = line.chars().take_while(|c| *c == ' ').count();
        assert!(
            leading > 20,
            "waiting badge must be horizontally centered: {line:?}"
        );
        assert!(
            waiting_idx > 10 && waiting_idx < 24,
            "waiting badge must be vertically centered: row {waiting_idx}"
        );
    }

    #[test]
    fn tools_page_omits_computer_use_section() {
        let mut app = App::for_test();
        app.preferences.navigate(Page::Tools);
        let rs = rows(&app);
        assert!(
            !rs.iter()
                .any(|r| r.label.contains("COMPUTER USE") || r.label.contains("computer_use")),
            "Settings -> Tools must not include COMPUTER USE controls"
        );
    }

    #[test]
    fn custom_reasoning_add_new_flow_preserves_verbatim_tokens_and_reopens_checklist() {
        let mut app = app();
        let field = Field::ModelCustomReasoning {
            provider: "alpha".into(),
            model: "z-model".into(),
        };
        let row = Row::new(Kind::Edit(field.clone()), "Custom Reasoning", String::new());
        open_editor(&mut app, field, &row);
        let ed = app.preferences.editor.as_ref().unwrap();
        assert!(ed.choices.contains(&"+ Add new...".to_string()));
        assert_eq!(ed.choices.last().unwrap(), "+ Add new...");

        // Save a new level through ModelCustomReasoningNew
        let mut d = super::super::test_driver("custom-reasoning-add-new");
        app.preferences.editor = Some(Editor {
            id: 2,
            field: Field::ModelCustomReasoningNew {
                provider: "alpha".into(),
                model: "z-model".into(),
            },
            title: "Add".into(),
            help: String::new(),
            text: "extreme".into(),
            cursor: 7,
            editing: super::super::editing::State::default(),
            choices: Vec::new(),
            clearable: true,
            button: 0,
            confirm_apply_at: None,
        });
        save_editor(&mut app, &mut d);

        // It must have saved into cached model info and reopened ModelCustomReasoning
        let info = app.lookup_model_info("alpha", "z-model").unwrap();
        let list = info.custom_reasoning.as_ref().unwrap();
        assert!(list.contains(&"extreme".to_string()));

        let reopened = app.preferences.editor.as_ref().unwrap();
        assert!(matches!(reopened.field, Field::ModelCustomReasoning { .. }));
        assert!(reopened.choices.contains(&"extreme".to_string()));
        assert!(reopened.choices.contains(&"+ Add new...".to_string()));
    }

    #[test]
    fn alt_f_focuses_search_on_models_and_sub_agent_models() {
        let mut d = super::super::test_driver("alt-f-search");
        let mut app = app();

        app.preferences.navigate(Page::Models);
        app.preferences.location.focus = ModelFocus::List;
        assert!(key(&mut app, &Key::Alt('f'), &mut d));
        assert_eq!(app.preferences.location.focus, ModelFocus::Search);

        app.preferences.navigate(Page::SubAgentModels);
        app.preferences.location.focus = ModelFocus::List;
        assert!(key(&mut app, &Key::Alt('f'), &mut d));
        assert_eq!(app.preferences.location.focus, ModelFocus::Search);

        // WheelUp when focused on SubAgentModels search must not trap focus in tabs.
        key(
            &mut app,
            &Key::Mouse(super::super::input::Mouse {
                kind: super::super::input::Click::WheelUp,
                row: 8,
                col: 10,
                modifiers: super::super::input::Modifiers::NONE,
            }),
            &mut d,
        );
        assert!(!app.preferences.tabs);
        d.engine.shutdown();
    }

    #[test]
    fn appearance_exposes_interactive_scroll_and_pointer_controls() {
        let mut d = super::super::test_driver("appearance-scroll-controls");
        let mut app = app();
        app.preferences.navigate(Page::Appearance);
        let rs = rows(&app);

        let lines_idx = rs
            .iter()
            .position(|r| matches!(r.kind, Kind::UiScrollLines))
            .expect("Wheel scroll lines row");
        let smooth_idx = rs
            .iter()
            .position(|r| matches!(r.kind, Kind::UiBool("ui.scroll_smooth")))
            .expect("Smooth wheel glide row");
        let auto_idx = rs
            .iter()
            .position(|r| matches!(r.kind, Kind::UiBool("ui.auto_scroll")))
            .expect("Auto-follow tail row");
        let mouse_idx = rs
            .iter()
            .position(|r| matches!(r.kind, Kind::UiBool("ui.mouse")))
            .expect("Pointer reporting row");

        // Adjust ui.scroll_lines via Right / Left / Enter
        let initial_lines = ui_scroll_lines_value(&app);
        app.preferences.location.row = lines_idx;
        key(&mut app, &Key::Right, &mut d);
        assert_eq!(ui_scroll_lines_value(&app), (initial_lines + 1).min(30));
        key(&mut app, &Key::Left, &mut d);
        assert_eq!(ui_scroll_lines_value(&app), initial_lines);
        key(&mut app, &Key::Enter, &mut d);
        assert_eq!(
            ui_scroll_lines_value(&app),
            if initial_lines >= 30 {
                1
            } else {
                initial_lines + 1
            }
        );

        // Toggle ui.scroll_smooth
        app.preferences.location.row = smooth_idx;
        key(&mut app, &Key::Left, &mut d);
        assert!(!ui_bool_value(&app, "ui.scroll_smooth"));
        key(&mut app, &Key::Right, &mut d);
        assert!(ui_bool_value(&app, "ui.scroll_smooth"));
        key(&mut app, &Key::Enter, &mut d);
        assert!(!ui_bool_value(&app, "ui.scroll_smooth"));

        // Toggle ui.auto_scroll
        app.preferences.location.row = auto_idx;
        key(&mut app, &Key::Left, &mut d);
        assert!(!ui_bool_value(&app, "ui.auto_scroll"));
        key(&mut app, &Key::Enter, &mut d);
        assert!(ui_bool_value(&app, "ui.auto_scroll"));

        // Toggle ui.mouse and verify app.mouse + app.mouse_dirty mirror
        app.preferences.location.row = mouse_idx;
        app.mouse_dirty = false;
        key(&mut app, &Key::Left, &mut d);
        assert!(!app.mouse);
        assert!(app.mouse_dirty);
        assert!(!ui_bool_value(&app, "ui.mouse"));
        key(&mut app, &Key::Enter, &mut d);
        assert!(app.mouse);
        assert!(ui_bool_value(&app, "ui.mouse"));

        d.engine.shutdown();
    }

    #[test]
    fn settings_wheel_steps_one_row_per_notch_and_triples_with_fast_scroll() {
        let mut d = super::super::test_driver("settings-wheel-scroll-lines");
        let mut app = app();
        app.preferences.navigate(Page::Tools);
        settle(&mut app);

        let rs = rows(&app);
        let nav_positions: Vec<usize> = rs
            .iter()
            .enumerate()
            .filter_map(|(i, r)| r.navigable().then_some(i))
            .collect();
        assert!(nav_positions.len() > 6);
        let start_pos = nav_positions
            .iter()
            .position(|&idx| idx == app.preferences.location.row)
            .unwrap();

        let mut wheel = |app: &mut App, modifiers: super::super::input::Modifiers| {
            key(
                app,
                &Key::Mouse(super::super::input::Mouse {
                    kind: super::super::input::Click::WheelDown,
                    row: 10,
                    col: 10,
                    modifiers,
                }),
                &mut d,
            );
        };

        // One notch, one item: every row stays reachable by wheel (owner,
        // 2026-12-08 — `ui.scroll_lines` (default 2) used to skip each second
        // item, so an even-numbered row could never be selected by wheel).
        wheel(&mut app, super::super::input::Modifiers::NONE);
        assert_eq!(
            app.preferences.location.row,
            nav_positions[(start_pos + 1).min(nav_positions.len() - 1)],
            "a plain notch must move exactly one row"
        );

        // Fast scroll (Ctrl/Alt held, or the Ctrl+F toggle) triples the step —
        // and never changes the plain one-row step itself.
        wheel(
            &mut app,
            super::super::input::Modifiers {
                ctrl: true,
                alt: false,
            },
        );
        assert_eq!(
            app.preferences.location.row,
            nav_positions[(start_pos + 4).min(nav_positions.len() - 1)],
            "a fast notch must move three rows"
        );
        d.engine.shutdown();
    }
}
