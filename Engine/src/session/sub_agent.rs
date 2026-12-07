//! Isolated sub-agent execution, worker plan tracking, bounded logs, and
//! parent-AI approval escalation.

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::background::SessionWakeNotifier;
use super::{Runtime, SessionState};
use crate::error::{Error, Result};
use crate::panic;
use crate::perm::{denylist, Mode};
use crate::proto::{Event, SubAgentPendingPerm, SubAgentSummary, SubAgentTask};
use crate::provider::{Chunk, Flow, Message, Request, RequestControl};
use crate::settings::ModelSettings;
use crate::tools::{Reader, ToolCtx, ToolDecl};

const MAX_LOG_BYTES: usize = 2 * 1024 * 1024;
const MAX_STEP_ROUNDS: u64 = 128;

/// Static system prompt for every sub-agent worker.
pub const SUB_AGENT_SYSTEM: &str = r##"<instruction>
 <identity>
  You are a focused Rune sub-agent working on a single delegated task for the main agent. You operate autonomously in an isolated context and return a concise, verified report when finished.
 </identity>

 <worker_discipline>
  - Stay strictly within your assigned task, access mode (`read_only` or `read_write`), and directory scope when provided.
  - Maintain your own task checklist rigorously using `track_tasks`: create your step plan before starting multi-step work, mark a step `doing` just before beginning it, and mark it `done` immediately upon completion.
  - Never invent file paths, symbol names, command results, or completion claims. Verify every change or finding before reporting it.
  - If the main agent sends a steering message (such as a request to stop early and summarize), follow it immediately and provide your summary of completed and remaining work.
  - Provide a concise, structured final response stating: what you verified or modified (with exact `path:line` references), checks run, and any unresolved blockers.
 </worker_discipline>
</instruction>"##;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubAgentMode {
    ReadOnly,
    ReadWrite,
}

impl SubAgentMode {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "read_only" | "readonly" => Ok(Self::ReadOnly),
            "read_write" | "readwrite" => Ok(Self::ReadWrite),
            other => Err(Error::invalid(format!(
                "invalid sub-agent mode `{other}`; use `read_only` or `read_write`"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::ReadWrite => "read_write",
        }
    }

    fn allows_tool(self, name: &str) -> bool {
        match self {
            Self::ReadOnly => matches!(
                name,
                "inspect_file"
                    | "find_files"
                    | "search_text"
                    | "web_search"
                    | "web_fetch"
                    | "track_tasks"
            ),
            Self::ReadWrite => matches!(
                name,
                "inspect_file"
                    | "find_files"
                    | "search_text"
                    | "web_search"
                    | "web_fetch"
                    | "track_tasks"
                    | "create_file"
                    | "patch_file"
                    | "terminal_use"
                    | "process_control"
                    | "discover_capabilities"
                    | "call_mcp_tool"
                    | "read_mcp_resource"
            ),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SpawnSpec {
    pub name: String,
    pub model: String,
    pub mode: String,
    #[serde(default)]
    pub path: Option<String>,
    pub task: String,
    #[serde(default)]
    pub step_warning: Option<u64>,
}

struct PendingApproval {
    info: SubAgentPendingPerm,
    decision: Option<(bool, String)>,
}

struct SubAgentEntry {
    id: String,
    name: String,
    model: String,
    mode: SubAgentMode,
    path: Option<String>,
    task: String,
    status: String,
    step: u64,
    step_warning: Option<u64>,
    warned_step: bool,
    tok_in: u64,
    tok_out: u64,
    cache_in: u64,
    cost_usd: f64,
    cost_known: bool,
    files_modified: Vec<String>,
    started_at: i64,
    finished_at: Option<i64>,
    error: Option<String>,
    summary: Option<String>,
    tasks: Vec<SubAgentTask>,
    history: Vec<Message>,
    steers: Vec<String>,
    cancel: Arc<AtomicBool>,
    stopped_by_parent: bool,
    pending_perm: Option<PendingApproval>,
    log_path: PathBuf,
    logs: Vec<String>,
}

impl SubAgentEntry {
    fn summary(&self) -> SubAgentSummary {
        SubAgentSummary {
            id: self.id.clone(),
            name: self.name.clone(),
            model: self.model.clone(),
            mode: self.mode.as_str().to_string(),
            path: self.path.clone(),
            task: self.task.clone(),
            status: self.status.clone(),
            step: self.step,
            step_warning: self.step_warning,
            tok_in: self.tok_in,
            tok_out: self.tok_out,
            cache_in: self.cache_in,
            cost_micros: self
                .cost_known
                .then(|| (self.cost_usd * 1_000_000.0).round().max(0.0) as u64),
            files_modified: self.files_modified.clone(),
            started_at: self.started_at,
            finished_at: self.finished_at,
            error: self.error.clone(),
            summary: self.summary.clone(),
            tasks: self.tasks.clone(),
            pending_permission: self.pending_perm.as_ref().map(|p| p.info.clone()),
            log_path: self.log_path.display().to_string(),
        }
    }

    fn append_log(&mut self, line: &str) {
        let entry = format!("[step {}] {line}", self.step);
        self.logs.push(entry.clone());
        if self.logs.len() > 200 {
            let overflow = self.logs.len() - 200;
            self.logs.drain(..overflow);
        }
        if let Some(parent) = self.log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let existing_len = std::fs::metadata(&self.log_path).map_or(0, |m| m.len() as usize);
        if existing_len < MAX_LOG_BYTES {
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.log_path)
            {
                let _ = writeln!(f, "{entry}");
            }
        }
    }
}

pub struct SubAgentManager {
    session: i64,
    log_dir: PathBuf,
    entries: Mutex<Vec<SubAgentEntry>>,
    perm_cv: Condvar,
    runtime: Mutex<Option<Runtime>>,
    parent_state: Mutex<Option<Weak<SessionState>>>,
    notifier: Mutex<Option<Arc<dyn SessionWakeNotifier>>>,
    seq: std::sync::atomic::AtomicU64,
}

impl SubAgentManager {
    pub fn new(session: i64, log_dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            session,
            log_dir,
            entries: Mutex::new(Vec::new()),
            perm_cv: Condvar::new(),
            runtime: Mutex::new(None),
            parent_state: Mutex::new(None),
            notifier: Mutex::new(None),
            seq: std::sync::atomic::AtomicU64::new(1),
        })
    }

    pub fn bind(
        &self,
        rt: Runtime,
        state: Weak<SessionState>,
        notifier: Arc<dyn SessionWakeNotifier>,
    ) {
        *panic::lock(&self.runtime) = Some(rt);
        *panic::lock(&self.parent_state) = Some(state);
        *panic::lock(&self.notifier) = Some(notifier);
    }

    pub fn active_models(&self) -> Vec<String> {
        let entries = panic::lock(&self.entries);
        let mut models = Vec::new();
        for e in entries.iter() {
            if matches!(e.status.as_str(), "running" | "waiting_permission")
                && !models
                    .iter()
                    .any(|m: &String| m.eq_ignore_ascii_case(&e.model))
            {
                models.push(e.model.clone());
            }
        }
        models
    }

    pub fn stop_all(&self) {
        {
            let mut entries = panic::lock(&self.entries);
            for e in entries.iter_mut() {
                e.cancel.store(true, Ordering::SeqCst);
                e.stopped_by_parent = true;
                if matches!(e.status.as_str(), "running" | "waiting_permission") {
                    e.status = "stopped".into();
                    e.finished_at = Some(crate::store::now_ms());
                }
            }
        }
        self.perm_cv.notify_all();
        self.emit_snapshot();
    }

    pub fn snapshot(&self) -> (usize, Vec<SubAgentSummary>) {
        let entries = panic::lock(&self.entries);
        let active = entries
            .iter()
            .filter(|e| matches!(e.status.as_str(), "running" | "waiting_permission"))
            .count();
        let list = entries.iter().rev().map(SubAgentEntry::summary).collect();
        (active, list)
    }

    fn emit_snapshot(&self) {
        let rt = panic::lock(&self.runtime).clone();
        if let Some(rt) = rt {
            let (active, agents) = self.snapshot();
            let _ = rt.events.send(Event::SubAgents {
                session: self.session,
                active,
                agents,
            });
        }
    }

    fn wake_parent(&self, body: String) {
        let notifier = panic::lock(&self.notifier).clone();
        if let Some(notifier) = notifier {
            notifier.notify(format!(
                "<system_notification>\n{body}\n</system_notification>"
            ));
        }
    }

    fn resolve_active_model(&self, model_spec: &str) -> Result<(String, String, ModelSettings)> {
        let (provider, model_id) = model_spec.trim().split_once(':').ok_or_else(|| {
            Error::invalid(format!(
                "sub-agent model `{model_spec}` must use `provider:model_id` format"
            ))
        })?;
        let provider = provider.trim();
        let model_id = model_id.trim();
        if provider.is_empty() || model_id.is_empty() {
            return Err(Error::invalid(
                "sub-agent model must name both provider and model_id",
            ));
        }
        let rt = panic::lock(&self.runtime)
            .clone()
            .ok_or_else(|| Error::invalid("sub-agent runtime is not bound"))?;
        let cfg = rt.limits.config.snapshot();
        let pool = cfg
            .get("sub_agent.models")
            .as_array()
            .cloned()
            .unwrap_or_default();
        let allowed = pool.iter().any(|item| {
            item["provider"].as_str() == Some(provider)
                && item["id"].as_str() == Some(model_id)
                && item["enabled"].as_bool() == Some(true)
        });
        if !allowed {
            return Err(Error::invalid(format!(
                "model `{provider}:{model_id}` is not enabled in sub_agent.models; pick an enabled model from <status> or ask the user to enable it in Settings -> Generation"
            )));
        }
        let settings_guard = panic::lock(&rt.settings);
        let provider_cfg = settings_guard.providers.get(provider).ok_or_else(|| {
            Error::invalid(format!("sub-agent provider `{provider}` is not configured"))
        })?;
        let mut ms = ModelSettings::for_provider(provider_cfg);
        ms.model = model_id.to_string();
        ms.normalize_for_model(provider_cfg);
        Ok((provider.to_string(), model_id.to_string(), ms))
    }

    pub fn spawn(self: &Arc<Self>, specs: Vec<SpawnSpec>) -> Result<Vec<SubAgentSummary>> {
        if specs.is_empty() {
            return Err(Error::invalid("provide at least one sub-agent to spawn"));
        }
        let rt = panic::lock(&self.runtime)
            .clone()
            .ok_or_else(|| Error::invalid("sub-agent runtime is not bound"))?;
        let max_concurrent = rt.limits.config.number("sub_agent.max_concurrent") as usize;

        let mut prepared = Vec::with_capacity(specs.len());
        {
            let entries = panic::lock(&self.entries);
            let active = entries
                .iter()
                .filter(|e| matches!(e.status.as_str(), "running" | "waiting_permission"))
                .count();
            if active + specs.len() > max_concurrent {
                return Err(Error::invalid(format!(
                    "cannot spawn {} sub-agent(s): {active} already active and sub_agent.max_concurrent is {max_concurrent}",
                    specs.len()
                )));
            }
        }

        let parent_st = panic::lock(&self.parent_state)
            .as_ref()
            .and_then(Weak::upgrade)
            .ok_or_else(|| Error::invalid("parent session is no longer active"))?;
        let parent_jail = parent_st.jail();

        for spec in specs {
            let name = spec.name.trim().to_string();
            if name.is_empty() || name.len() > 64 {
                return Err(Error::invalid("sub-agent name must be 1..=64 characters"));
            }
            if spec.task.trim().is_empty() {
                return Err(Error::invalid(format!(
                    "sub-agent `{name}` requires a non-empty task description"
                )));
            }
            let mode = SubAgentMode::parse(&spec.mode)?;
            let (provider, model_id, ms) = self.resolve_active_model(&spec.model)?;
            let canonical_model = format!("{provider}:{model_id}");
            let scope_path = match spec
                .path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => {
                    let resolved = parent_jail.resolve(raw)?;
                    Some(parent_jail.display(&resolved))
                }
                None => None,
            };
            let n = self.seq.fetch_add(1, Ordering::Relaxed);
            let id = format!("sa_{n}");
            let log_path = self.log_dir.join(format!("{id}.log"));
            let initial_prompt =
                build_initial_prompt(&name, mode, scope_path.as_deref(), &spec.task);
            let entry = SubAgentEntry {
                id: id.clone(),
                name,
                model: canonical_model,
                mode,
                path: scope_path,
                task: spec.task,
                status: "running".into(),
                step: 0,
                step_warning: spec.step_warning,
                warned_step: false,
                tok_in: 0,
                tok_out: 0,
                cache_in: 0,
                cost_usd: 0.0,
                cost_known: false,
                files_modified: Vec::new(),
                started_at: crate::store::now_ms(),
                finished_at: None,
                error: None,
                summary: None,
                tasks: Vec::new(),
                history: vec![Message::user(initial_prompt)],
                steers: Vec::new(),
                cancel: Arc::new(AtomicBool::new(false)),
                stopped_by_parent: false,
                pending_perm: None,
                log_path,
                logs: Vec::new(),
            };
            prepared.push((entry, ms));
        }

        let mut spawned_summaries = Vec::with_capacity(prepared.len());
        let mut to_launch = Vec::with_capacity(prepared.len());
        let mut spawned_logs = Vec::with_capacity(prepared.len());
        {
            let mut entries = panic::lock(&self.entries);
            let active = entries
                .iter()
                .filter(|e| matches!(e.status.as_str(), "running" | "waiting_permission"))
                .count();
            if active + prepared.len() > max_concurrent {
                return Err(Error::invalid(format!(
                    "cannot spawn {} sub-agent(s): {active} already active and sub_agent.max_concurrent is {max_concurrent}",
                    prepared.len()
                )));
            }
            for (mut entry, ms) in prepared {
                let line = format!(
                    "spawned {} (model={}, mode={}, scope={})",
                    entry.name,
                    entry.model,
                    entry.mode.as_str(),
                    entry.path.as_deref().unwrap_or("<workspace>")
                );
                entry.append_log(&line);
                spawned_logs.push(format!("Sub-agent {} ({}): {line}", entry.name, entry.id));
                spawned_summaries.push(entry.summary());
                to_launch.push((entry.id.clone(), ms));
                entries.push(entry);
            }
        }
        if let Some(rt) = panic::lock(&self.runtime).as_ref() {
            for msg in spawned_logs {
                super::log::info(rt, self.session, "sub_agent", "spawned", msg);
            }
        }
        self.emit_snapshot();

        for (sa_id, ms) in to_launch {
            let mgr = Arc::clone(self);
            let id_for_thread = sa_id.clone();
            if let Err(err) = std::thread::Builder::new()
                .name(format!("sub-agent-{sa_id}"))
                .spawn(move || mgr.worker_loop(&id_for_thread, ms))
            {
                let mut entries = panic::lock(&self.entries);
                if let Some(e) = entries.iter_mut().find(|e| e.id == sa_id) {
                    e.status = "error".into();
                    e.error = Some(format!("failed to start worker thread: {err}"));
                    e.finished_at = Some(crate::store::now_ms());
                }
                drop(entries);
                self.emit_snapshot();
            }
        }

        Ok(spawned_summaries)
    }

    pub fn status(&self, target: Option<&str>, log_lines: usize) -> Result<Value> {
        let entries = panic::lock(&self.entries);
        let matched: Vec<&SubAgentEntry> = match target.map(str::trim).filter(|s| !s.is_empty()) {
            Some(t) => entries
                .iter()
                .filter(|e| e.id == t || e.name.eq_ignore_ascii_case(t))
                .collect(),
            None => entries.iter().collect(),
        };
        if target.is_some() && matched.is_empty() {
            return Err(Error::NotFound(format!(
                "no sub-agent matching `{}`",
                target.unwrap_or("")
            )));
        }
        let now_ms = crate::store::now_ms();
        let items: Vec<Value> = matched
            .into_iter()
            .map(|e| {
                let tail_start = e.logs.len().saturating_sub(log_lines.min(100));
                let duration_s =
                    ((e.finished_at.unwrap_or(now_ms) - e.started_at).max(0) / 1000) as u64;
                json!({
                    "id": e.id,
                    "name": e.name,
                    "model": e.model,
                    "mode": e.mode.as_str(),
                    "path": e.path,
                    "status": e.status,
                    "step": e.step,
                    "step_warning": e.step_warning,
                    "tok_in": e.tok_in,
                    "tok_out": e.tok_out,
                    "cache_in": e.cache_in,
                    "cost_usd": e.cost_known.then_some(e.cost_usd),
                    "duration_s": duration_s,
                    "files_modified": e.files_modified,
                    "started_at": e.started_at,
                    "finished_at": e.finished_at,
                    "error": e.error,
                    "summary": e.summary,
                    "tasks": e.tasks,
                    "pending_permission": e.pending_perm.as_ref().map(|p| &p.info),
                    "log_path": e.log_path.display().to_string(),
                    "recent_logs": &e.logs[tail_start..],
                })
            })
            .collect();
        Ok(json!({ "sub_agents": items }))
    }

    pub fn send_steer(&self, target: &str, message: &str) -> Result<Value> {
        let target_id = {
            let mut entries = panic::lock(&self.entries);
            let entry = find_entry_mut(&mut entries, target)?;
            if !matches!(entry.status.as_str(), "running" | "waiting_permission") {
                return Err(Error::invalid(format!(
                    "sub-agent `{}` is `{}` and not running; use `sub_agent_control` (`continue`) to resume it",
                    entry.name, entry.status
                )));
            }
            entry.steers.push(message.to_string());
            entry.append_log(&format!(
                "parent steer queued: {}",
                truncate_one_line(message, 120)
            ));
            (entry.id.clone(), entry.name.clone(), entry.model.clone())
        };
        self.emit_snapshot();
        Ok(json!({
            "sent": true,
            "id": target_id.0,
            "name": target_id.1,
            "model": target_id.2,
        }))
    }

    pub fn reply_permission(
        &self,
        target: &str,
        request_id: Option<&str>,
        allow: bool,
        reason: Option<&str>,
    ) -> Result<Value> {
        let info = {
            let mut entries = panic::lock(&self.entries);
            let entry = find_entry_mut(&mut entries, target)?;
            let Some(pending) = entry.pending_perm.as_mut() else {
                return Err(Error::invalid(format!(
                    "sub-agent `{}` is not waiting for permission",
                    entry.name
                )));
            };
            if let Some(req) = request_id.map(str::trim).filter(|s| !s.is_empty()) {
                if pending.info.req_id != req {
                    return Err(Error::NotFound(format!(
                        "pending permission `{}` does not match `{req}`",
                        pending.info.req_id
                    )));
                }
            }
            let note = reason
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(if allow {
                    "approved by main agent"
                } else {
                    "denied by main agent"
                })
                .to_string();
            pending.decision = Some((allow, note.clone()));
            let req_id_done = pending.info.req_id.clone();
            let sa_id_done = entry.id.clone();
            let sa_name_done = entry.name.clone();
            entry.append_log(&format!("permission {req_id_done} ({allow}): {note}"));
            (sa_id_done, sa_name_done, req_id_done)
        };
        self.perm_cv.notify_all();
        self.emit_snapshot();
        Ok(json!({
            "resolved": true,
            "id": info.0,
            "name": info.1,
            "request_id": info.2,
            "allow": allow,
        }))
    }

    pub fn control(
        self: &Arc<Self>,
        action_do: &str,
        target: &str,
        new_model: Option<&str>,
        prompt: Option<&str>,
    ) -> Result<Value> {
        match action_do.trim() {
            "stop" => {
                let info = {
                    let mut entries = panic::lock(&self.entries);
                    let entry = find_entry_mut(&mut entries, target)?;
                    entry.cancel.store(true, Ordering::SeqCst);
                    entry.stopped_by_parent = true;
                    if let Some(p) = entry.pending_perm.as_mut() {
                        p.decision = Some((false, "stopped by main agent".into()));
                    }
                    entry.status = "stopped".into();
                    entry.finished_at = Some(crate::store::now_ms());
                    entry.append_log("stopped by main agent");
                    (entry.id.clone(), entry.name.clone(), entry.model.clone())
                };
                self.perm_cv.notify_all();
                self.emit_snapshot();
                Ok(json!({
                    "stopped": true,
                    "id": info.0,
                    "name": info.1,
                    "model": info.2,
                }))
            }
            "continue" => {
                let rt = panic::lock(&self.runtime)
                    .clone()
                    .ok_or_else(|| Error::invalid("sub-agent runtime is not bound"))?;
                let max_concurrent = rt.limits.config.number("sub_agent.max_concurrent") as usize;
                let (sa_id, ms, info) = {
                    let mut entries = panic::lock(&self.entries);
                    let active = entries
                        .iter()
                        .filter(|e| matches!(e.status.as_str(), "running" | "waiting_permission"))
                        .count();
                    let entry = find_entry_mut(&mut entries, target)?;
                    if matches!(entry.status.as_str(), "running" | "waiting_permission") {
                        return Err(Error::invalid(format!(
                            "sub-agent `{}` is already {}; use `sub_agent_send` instead",
                            entry.name, entry.status
                        )));
                    }
                    if active + 1 > max_concurrent {
                        return Err(Error::invalid(format!(
                            "cannot continue sub-agent: {active} active >= max_concurrent ({max_concurrent})"
                        )));
                    }
                    let model_spec = new_model
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&entry.model)
                        .to_string();
                    let (provider, model_id, ms) = self.resolve_active_model(&model_spec)?;
                    entry.model = format!("{provider}:{model_id}");
                    entry.cancel = Arc::new(AtomicBool::new(false));
                    entry.stopped_by_parent = false;
                    entry.status = "running".into();
                    entry.finished_at = None;
                    entry.error = None;
                    entry.summary = None;
                    entry.warned_step = false;
                    entry.pending_perm = None;
                    let follow_up = prompt
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Continue your assigned task from where you left off.");
                    entry.history.push(Message::user(format!(
                        "<sub_agent_steer>\n{follow_up}\n</sub_agent_steer>"
                    )));
                    entry.append_log(&format!(
                        "continued on model {} with follow-up: {}",
                        entry.model,
                        truncate_one_line(follow_up, 100)
                    ));
                    (entry.id.clone(), ms, entry.summary())
                };
                self.emit_snapshot();
                let mgr = Arc::clone(self);
                let id_for_thread = sa_id.clone();
                if let Err(err) = std::thread::Builder::new()
                    .name(format!("sub-agent-{sa_id}"))
                    .spawn(move || mgr.worker_loop(&id_for_thread, ms))
                {
                    let mut entries = panic::lock(&self.entries);
                    if let Some(e) = entries.iter_mut().find(|e| e.id == sa_id) {
                        e.status = "error".into();
                        e.error = Some(format!("failed to restart worker thread: {err}"));
                        e.finished_at = Some(crate::store::now_ms());
                    }
                    drop(entries);
                    self.emit_snapshot();
                    return Err(Error::Internal(format!(
                        "failed to start sub-agent worker thread: {err}"
                    )));
                }
                Ok(json!({ "continued": info }))
            }
            other => Err(Error::invalid(format!(
                "unknown sub_agent_control action `{other}`; use `stop` or `continue`"
            ))),
        }
    }

    fn worker_loop(self: Arc<Self>, sa_id: &str, settings: ModelSettings) {
        let rt = match panic::lock(&self.runtime).clone() {
            Some(rt) => rt,
            None => {
                let mut entries = panic::lock(&self.entries);
                if let Some(entry) = entries.iter_mut().find(|e| e.id == sa_id) {
                    entry.status = "error".into();
                    entry.error = Some("sub-agent runtime was not bound".into());
                    entry.finished_at = Some(crate::store::now_ms());
                    entry.append_log("error: sub-agent runtime was not bound");
                }
                return;
            }
        };
        let parent_st = match panic::lock(&self.parent_state)
            .as_ref()
            .and_then(Weak::upgrade)
        {
            Some(st) => st,
            None => {
                let mut entries = panic::lock(&self.entries);
                if let Some(entry) = entries.iter_mut().find(|e| e.id == sa_id) {
                    entry.status = "error".into();
                    entry.error = Some("parent session ended before worker started".into());
                    entry.finished_at = Some(crate::store::now_ms());
                    entry.append_log("error: parent session ended before worker started");
                }
                drop(entries);
                self.emit_snapshot();
                return;
            }
        };

        let mut finish_reason: Option<String> = None;
        let mut final_summary: Option<String> = None;
        let mut empty_retries = 0u8;

        for _ in 0..MAX_STEP_ROUNDS {
            let (cancelled, mode, name, model_name, step_warning, mut messages, steers) = {
                let mut entries = panic::lock(&self.entries);
                let Some(entry) = entries.iter_mut().find(|e| e.id == sa_id) else {
                    return;
                };
                if entry.cancel.load(Ordering::Relaxed) || parent_st.cancel.load(Ordering::Relaxed)
                {
                    entry.status = "stopped".into();
                    entry.finished_at = Some(crate::store::now_ms());
                    entry.append_log("cancelled");
                    finish_reason = Some("stopped".into());
                    break;
                }
                entry.step += 1;
                let steers = std::mem::take(&mut entry.steers);
                if !steers.is_empty() {
                    let combined = steers.join("\n");
                    entry.history.push(Message::user(format!(
                        "<sub_agent_steer>\n{combined}\n</sub_agent_steer>"
                    )));
                }
                (
                    Arc::clone(&entry.cancel),
                    entry.mode,
                    entry.name.clone(),
                    entry.model.clone(),
                    entry.step_warning,
                    entry.history.clone(),
                    steers,
                )
            };
            let _ = steers;
            self.emit_snapshot();

            if let Some(threshold) = step_warning {
                let should_warn = {
                    let mut entries = panic::lock(&self.entries);
                    if let Some(entry) = entries.iter_mut().find(|e| e.id == sa_id) {
                        if entry.step >= threshold && !entry.warned_step {
                            entry.warned_step = true;
                            entry.append_log(&format!(
                                "reached step {} (step_warning={threshold})",
                                entry.step
                            ));
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                if should_warn {
                    self.emit_snapshot();
                    let log_path = self.log_dir.join(format!("{sa_id}.log"));
                    super::log::warn(
                        &rt,
                        parent_st.id,
                        "sub_agent",
                        "step_warning",
                        format!(
                            "Sub-agent {name} ({model_name}, {sa_id}) reached step_warning ({threshold})."
                        ),
                    );
                    self.wake_parent(format!(
                        "Sub-agent {name} ({model_name}, id {sa_id}) reached step_warning ({threshold}). Use sub_agent_send to steer or sub_agent_status to check logs at {}.",
                        log_path.display()
                    ));
                }
            }

            let tools: Vec<ToolDecl> = parent_st
                .registry
                .declarations()
                .into_iter()
                .filter(|d| mode.allows_tool(&d.name))
                .collect();

            let request = Request {
                system: SUB_AGENT_SYSTEM.to_string(),
                messages: std::mem::take(&mut messages),
                tools,
                settings: settings.clone(),
                control: RequestControl {
                    cancel: Some(Arc::clone(&cancelled)),
                    timeout: None,
                    role: Some("sub_agent"),
                    config_revision: None,
                    attachment_text_chars: Some(
                        rt.limits.config.number("attachments.max_text_chars") as usize,
                    ),
                    force_tool: None,
                },
            };

            let mut text_out = String::new();
            let mut thinking_out = String::new();
            let mut tool_calls: Vec<(String, String, Value)> = Vec::new();
            let mut invalid_calls: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            let mut continuation: Option<crate::provider::Continuation> = None;
            let mut completion: Option<crate::provider::Completion> = None;
            let mut usage: Option<(u64, u64, u64, crate::provider::UsageDetails)> = None;
            let mut logged_retry: Option<u32> = None;
            let mut hard_retry_abort: Option<(String, String)> = None;
            let max_stream = rt.limits.config.number("network.max_stream_size") as usize;
            let mut bytes = 0usize;

            let stream_res = rt.provider.stream(&request, &mut |chunk| {
                if cancelled.load(Ordering::Relaxed) || parent_st.cancel.load(Ordering::Relaxed) {
                    return Flow::Stop;
                }
                match chunk {
                    Chunk::Text(s) => {
                        bytes = bytes.saturating_add(s.len());
                        if bytes <= max_stream {
                            text_out.push_str(&s);
                        }
                    }
                    Chunk::Thinking(s) => {
                        bytes = bytes.saturating_add(s.len());
                        if bytes <= max_stream {
                            thinking_out.push_str(&s);
                        }
                    }
                    Chunk::ToolCall { id, name, args } => {
                        bytes = bytes.saturating_add(args.to_string().len());
                        if bytes <= max_stream {
                            tool_calls.push((id, name, args));
                        }
                    }
                    Chunk::InvalidToolCall { id, name, reason } => {
                        invalid_calls.insert(id.clone(), reason);
                        tool_calls.push((id, name, json!({})));
                        continuation = None;
                    }
                    Chunk::Continuation(native) => {
                        continuation = Some(native);
                    }
                    Chunk::Finished(end) => {
                        completion = Some(end);
                    }
                    Chunk::Retrying {
                        total,
                        of,
                        keys,
                        reason,
                        error,
                        raw_error,
                        ..
                    } => {
                        if logged_retry != Some(total) {
                            logged_retry = Some(total);
                            {
                                let mut entries = panic::lock(&self.entries);
                                if let Some(entry) = entries.iter_mut().find(|e| e.id == sa_id) {
                                    entry.append_log(&format!(
                                        "retrying ({total}/{of}): {reason} — {}",
                                        truncate_one_line(&error, 140)
                                    ));
                                }
                            }
                            let raw_body = raw_error
                                .as_deref()
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or(error.as_str());
                            super::log::record(
                                &rt,
                                parent_st.id,
                                crate::proto::LogLevel::Warn,
                                "sub_agent",
                                "retrying",
                                format!("Sub-agent {name} ({sa_id}) retry {total}/{of}: {error}"),
                                Some(json!({ "reason": reason, "raw": raw_body })),
                            );
                        }
                        // Sub-agents run silently in the background; abort early on
                        // repeated non-transient rejections (402 quota/credit, 401/403
                        // auth, 400/404 invalid model/endpoint) once all keys in the
                        // ring have been tried so the parent agent can switch models
                        // immediately instead of hanging for retry.max_attempts.
                        let hard_rejection = reason.contains("HTTP 402")
                            || reason.contains("HTTP 401")
                            || reason.contains("HTTP 403")
                            || reason.contains("HTTP 400")
                            || reason.contains("HTTP 404");
                        let key_budget = keys.max(1).saturating_mul(2).max(2);
                        if hard_rejection && total >= key_budget {
                            let raw_body = raw_error
                                .as_deref()
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or(error.as_str())
                                .to_string();
                            hard_retry_abort = Some((format!("{reason}: {error}"), raw_body));
                            return Flow::Stop;
                        }
                    }
                    Chunk::Usage {
                        input,
                        output,
                        cached,
                        details,
                    } => {
                        usage = Some((input, output, cached, details));
                    }
                    Chunk::Reset => {
                        text_out.clear();
                        thinking_out.clear();
                        tool_calls.clear();
                        invalid_calls.clear();
                        continuation = None;
                        completion = None;
                        bytes = 0;
                    }
                    _ => {}
                }
                Flow::Continue
            });

            if let Some((tok_in, tok_out, cache_in, details)) = usage {
                let step_cost = panic::lock(&rt.settings).price_of(
                    &settings.provider,
                    &settings.model,
                    tok_in,
                    tok_out,
                    cache_in,
                    &details,
                );
                let mut entries = panic::lock(&self.entries);
                if let Some(entry) = entries.iter_mut().find(|e| e.id == sa_id) {
                    entry.tok_in += tok_in;
                    entry.tok_out += tok_out;
                    entry.cache_in += cache_in;
                    if let Some(c) = step_cost {
                        entry.cost_usd += c;
                        entry.cost_known = true;
                    }
                }
            }

            if let Err(err) = stream_res {
                let (is_hard_abort, err_str, raw_payload, err_code) =
                    if let Some((msg, raw)) = hard_retry_abort.take() {
                        (true, msg, raw, "provider_rejected")
                    } else {
                        (false, err.to_string(), err.raw_log_payload(), err.code())
                    };
                let mut entries = panic::lock(&self.entries);
                if let Some(entry) = entries.iter_mut().find(|e| e.id == sa_id) {
                    if !is_hard_abort
                        && (matches!(err, Error::Cancelled) || entry.cancel.load(Ordering::Relaxed))
                    {
                        entry.status = "stopped".into();
                        finish_reason = Some("stopped".into());
                    } else {
                        entry.status = "error".into();
                        entry.error = Some(err_str.clone());
                        finish_reason = Some(format!("error: {err_str}"));
                    }
                    entry.finished_at = Some(crate::store::now_ms());
                    entry.append_log(&format!("ended ({}): {err_str}", entry.status));
                }
                drop(entries);
                if is_hard_abort || !matches!(err, Error::Cancelled) {
                    super::log::record(
                        &rt,
                        parent_st.id,
                        crate::proto::LogLevel::Error,
                        "sub_agent",
                        err_code,
                        format!("Sub-agent {name} ({sa_id}) failed: {err_str}"),
                        (!raw_payload.trim().is_empty()).then(|| json!({ "raw": raw_payload })),
                    );
                }
                break;
            }

            if tool_calls.is_empty() {
                if text_out.trim().is_empty() {
                    let finish_note = completion
                        .as_ref()
                        .map(|c| format!(" (finish_reason={})", c.native_reason))
                        .unwrap_or_default();
                    let thought_note = if thinking_out.trim().is_empty() {
                        ""
                    } else {
                        " after producing thinking only"
                    };
                    if empty_retries == 0 {
                        empty_retries += 1;
                        {
                            let mut entries = panic::lock(&self.entries);
                            if let Some(entry) = entries.iter_mut().find(|e| e.id == sa_id) {
                                entry.append_log(&format!(
                                    "model returned empty output without tool calls{thought_note}{finish_note}; nudging worker to act or summarize"
                                ));
                                entry.history.push(Message::user(
                                    "Your previous response produced no tool calls and no visible answer. Execute the needed tools or return your structured final report now.",
                                ));
                            }
                        }
                        self.emit_snapshot();
                        continue;
                    }
                    let err_msg = format!(
                        "model returned no tool calls and no visible text{thought_note}{finish_note}"
                    );
                    let mut entries = panic::lock(&self.entries);
                    if let Some(entry) = entries.iter_mut().find(|e| e.id == sa_id) {
                        entry.status = "error".into();
                        entry.error = Some(err_msg.clone());
                        entry.finished_at = Some(crate::store::now_ms());
                        entry.append_log(&format!("error: {err_msg}"));
                    }
                    drop(entries);
                    super::log::record(
                        &rt,
                        parent_st.id,
                        crate::proto::LogLevel::Error,
                        "sub_agent",
                        "empty_response",
                        format!("Sub-agent {name} ({sa_id}) failed: {err_msg}"),
                        Some(json!({ "raw": err_msg })),
                    );
                    finish_reason = Some(format!("error: {err_msg}"));
                    break;
                }
                let summary_text = text_out.clone();
                let mut entries = panic::lock(&self.entries);
                if let Some(entry) = entries.iter_mut().find(|e| e.id == sa_id) {
                    let mut msg = Message::assistant(summary_text.clone());
                    msg.reasoning = (!thinking_out.trim().is_empty()).then_some(thinking_out);
                    msg.continuation = continuation;
                    entry.history.push(msg);
                    entry.status = "done".into();
                    entry.finished_at = Some(crate::store::now_ms());
                    entry.summary = Some(summary_text.clone());
                    entry.append_log("completed task");
                }
                final_summary = Some(summary_text);
                finish_reason = Some("done".into());
                break;
            }

            empty_retries = 0;

            // Record assistant tool-call message with full reasoning + native
            // continuation so providers that require signed thinking / thought
            // signatures accept multi-step tool rounds cleanly.
            let call_refs: Vec<crate::provider::CallRef> = tool_calls
                .iter()
                .map(|(cid, cname, cargs)| crate::provider::CallRef {
                    id: cid.clone(),
                    name: cname.clone(),
                    args: cargs.to_string(),
                })
                .collect();
            {
                let mut entries = panic::lock(&self.entries);
                if let Some(entry) = entries.iter_mut().find(|e| e.id == sa_id) {
                    let mut msg = Message::assistant(text_out).with_calls(call_refs);
                    msg.reasoning = (!thinking_out.trim().is_empty()).then_some(thinking_out);
                    msg.continuation = continuation;
                    entry.history.push(msg);
                }
            }

            for (cid, cname, cargs) in tool_calls {
                if cancelled.load(Ordering::Relaxed) || parent_st.cancel.load(Ordering::Relaxed) {
                    break;
                }
                let result_text = if let Some(reason) = invalid_calls.remove(&cid) {
                    let mut entries = panic::lock(&self.entries);
                    if let Some(entry) = entries.iter_mut().find(|e| e.id == sa_id) {
                        entry.append_log(&format!("invalid tool call {cname}: {reason}"));
                    }
                    super::call::Finished::of(Err(Error::invalid(reason))).content
                } else {
                    self.execute_sub_agent_tool(&rt, &parent_st, sa_id, &cname, &cargs)
                };
                let mut entries = panic::lock(&self.entries);
                if let Some(entry) = entries.iter_mut().find(|e| e.id == sa_id) {
                    entry
                        .history
                        .push(Message::tool_result(cid, cname, result_text));
                }
            }
            self.emit_snapshot();
        }

        if finish_reason.is_none() {
            let mut entries = panic::lock(&self.entries);
            if let Some(entry) = entries.iter_mut().find(|e| e.id == sa_id) {
                entry.status = "error".into();
                entry.error = Some("exceeded maximum step safety ceiling".into());
                entry.finished_at = Some(crate::store::now_ms());
                entry.append_log("exceeded maximum step safety ceiling");
            }
            drop(entries);
            super::log::record(
                &rt,
                parent_st.id,
                crate::proto::LogLevel::Error,
                "sub_agent",
                "step_ceiling",
                format!("Sub-agent {sa_id} failed: exceeded maximum step safety ceiling"),
                None,
            );
            finish_reason = Some("error: exceeded maximum step safety ceiling".into());
        }

        self.emit_snapshot();

        let (
            summary_line,
            log_path,
            st_name,
            st_model,
            st_step,
            st_in,
            st_out,
            st_cache,
            st_cost,
            st_duration_s,
            st_files,
            stopped_by_parent,
        ) = {
            let entries = panic::lock(&self.entries);
            if let Some(entry) = entries.iter().find(|e| e.id == sa_id) {
                let end_ms = entry.finished_at.unwrap_or_else(crate::store::now_ms);
                let dur = ((end_ms - entry.started_at).max(0) / 1000) as u64;
                (
                    entry.status.clone(),
                    entry.log_path.display().to_string(),
                    entry.name.clone(),
                    entry.model.clone(),
                    entry.step,
                    entry.tok_in,
                    entry.tok_out,
                    entry.cache_in,
                    entry.cost_known.then_some(entry.cost_usd),
                    dur,
                    entry.files_modified.clone(),
                    entry.stopped_by_parent,
                )
            } else {
                return;
            }
        };

        let mut metrics = format!("{st_in} in / {st_out} out");
        if st_cache > 0 {
            metrics.push_str(&format!(", {st_cache} cached"));
        }
        if let Some(c) = st_cost {
            metrics.push_str(&format!(", ${c:.4}"));
        }
        let files_note = if st_files.is_empty() {
            String::new()
        } else {
            format!(" Files modified: {}.", st_files.join(", "))
        };
        let wake_msg = match &final_summary {
            Some(sum) => format!(
                "Sub-agent {st_name} ({st_model}, id {sa_id}) finished ({summary_line}) in {st_step} step(s), {st_duration_s}s ({metrics}).{files_note} Log: {log_path}\nSummary:\n{sum}"
            ),
            None => format!(
                "Sub-agent {st_name} ({st_model}, id {sa_id}) ended with `{}` in {st_step} step(s), {st_duration_s}s ({metrics}).{files_note} Log: {log_path}. You can inspect logs via sub_agent_status or switch model/continue via sub_agent_control.",
                finish_reason.clone().unwrap_or_else(|| summary_line.clone())
            ),
        };
        if summary_line == "done" {
            super::log::record(
                &rt,
                parent_st.id,
                crate::proto::LogLevel::Info,
                "sub_agent",
                "done",
                format!(
                    "Sub-agent {st_name} ({st_model}, {sa_id}) finished in {st_step} step(s), {st_duration_s}s ({metrics})."
                ),
                final_summary
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| json!({ "text": s })),
            );
        } else if summary_line == "stopped" {
            super::log::warn(
                &rt,
                parent_st.id,
                "sub_agent",
                "stopped",
                format!(
                    "Sub-agent {st_name} ({st_model}, {sa_id}) stopped after {st_step} step(s), {st_duration_s}s ({metrics})."
                ),
            );
        }
        if !stopped_by_parent {
            self.wake_parent(wake_msg);
        }
    }

    fn execute_sub_agent_tool(
        &self,
        rt: &Runtime,
        parent_st: &Arc<SessionState>,
        sa_id: &str,
        name: &str,
        args: &Value,
    ) -> String {
        let (mode, scope_path, sa_name, sa_model, cancel) = {
            let mut entries = panic::lock(&self.entries);
            let Some(entry) = entries.iter_mut().find(|e| e.id == sa_id) else {
                return "Sub-agent no longer active.".into();
            };
            entry.append_log(&format!(
                "tool {name}: {}",
                truncate_one_line(args.get("action").and_then(Value::as_str).unwrap_or(""), 90)
            ));
            (
                entry.mode,
                entry.path.clone(),
                entry.name.clone(),
                entry.model.clone(),
                Arc::clone(&entry.cancel),
            )
        };

        if !mode.allows_tool(name) {
            return format!(
                "Tool `{name}` is not permitted in `{}` mode.",
                mode.as_str()
            );
        }

        // Sub-agent maintains its own local plan (`track_tasks`) rather than mutating the parent plan.
        if name == "track_tasks" {
            let Some(list) = args.get("tasks").and_then(Value::as_array) else {
                return "Invalid arguments: `tasks` must be an array.".into();
            };
            let mut next_tasks = Vec::with_capacity(list.len());
            for item in list {
                let text = item["text"].as_str().unwrap_or("").trim().to_string();
                if text.is_empty() {
                    return "Invalid task: `text` cannot be empty.".into();
                }
                let status = item["status"].as_str().unwrap_or("todo").to_string();
                if !matches!(status.as_str(), "todo" | "doing" | "done") {
                    return format!("Unknown task status `{status}`; use todo, doing, or done.");
                }
                next_tasks.push(SubAgentTask { text, status });
            }
            let done = next_tasks.iter().filter(|t| t.status == "done").count();
            let total = next_tasks.len();
            {
                let mut entries = panic::lock(&self.entries);
                if let Some(entry) = entries.iter_mut().find(|e| e.id == sa_id) {
                    entry.tasks = next_tasks;
                    entry.append_log(&format!("plan updated ({done}/{total} done)"));
                }
            }
            self.emit_snapshot();
            return format!("Updated sub-agent plan ({done} of {total} done).");
        }

        let called = match parent_st.registry.get(name) {
            Ok(t) => t,
            Err(_) => {
                return super::call::Finished::of(Err(Error::invalid(format!(
                    "Unknown tool `{name}`."
                ))))
                .content;
            }
        };
        if args.to_string().len() > crate::limits::MAX_TOOL_ARG_BYTES {
            return super::call::Finished::of(Err(Error::invalid(
                "tool arguments exceed configured limit",
            )))
            .content;
        }
        if let Err(e) = called.validate(args) {
            return super::call::Finished::of(Err(e)).content;
        }
        let (tool, target_name, target_args) = match parent_st.registry.target(name, args) {
            Ok(resolved) => resolved,
            Err(e) => return super::call::Finished::of(Err(e)).content,
        };
        if target_name != name {
            if let Err(e) = tool.validate(&target_args) {
                return super::call::Finished::of(Err(e)).content;
            }
        }
        let name = target_name.as_str();
        let args = &target_args;

        let pinned_shell: Option<PathBuf> = tool.runs_commands().then(|| {
            let cfg_shell = rt.limits.config.text("terminal.shell");
            crate::tools::terminal::shell(&cfg_shell)
        });
        let pinned_tool: Option<Arc<dyn crate::tools::Tool>> = pinned_shell
            .as_ref()
            .filter(|_| tool.name() == "terminal_use")
            .map(|program| {
                Arc::new(crate::tools::terminal::TerminalUse::pinned(
                    rt.limits.clone(),
                    program.clone(),
                )) as Arc<dyn crate::tools::Tool>
            });
        let tool = pinned_tool.as_ref().unwrap_or(&tool);

        // Check hard denylist first for commands
        if let Some(program) = &pinned_shell {
            let cmd = args.get("command").and_then(Value::as_str).unwrap_or("");
            let shell_kind = crate::shell::ShellKind::of(program);
            match denylist::classify_for(cmd, shell_kind) {
                denylist::Risk::Severe { why } | denylist::Risk::AskEvery { why } => {
                    return super::call::Finished::of(Err(Error::Denied(format!(
                        "Command requires parent approval: {why}"
                    ))))
                    .content;
                }
                denylist::Risk::Normal => {}
            }
        }

        let jail = parent_st.jail();

        // Scope check against sub-agent's assigned `path` (if provided) + Auto gate
        let mut escalate_reason: Option<String> = None;
        if let Some(ref scope_rel) = scope_path {
            if let Ok(scope_abs) = jail.resolve(scope_rel) {
                let touched_paths = collect_tool_paths(name, args);
                for p in touched_paths {
                    if let Ok(abs) = jail.resolve(&p) {
                        if !abs.starts_with(&scope_abs) {
                            escalate_reason = Some(format!(
                                "Path `{p}` is outside assigned scope `{scope_rel}`"
                            ));
                            break;
                        }
                    }
                }
            }
        }

        if escalate_reason.is_none() {
            let home = crate::platform::home_dir();
            let existing_reach = parent_st.reach();
            let reach_candidates: Vec<crate::perm::reach::Candidate> = tool
                .reaches(args)
                .into_iter()
                .filter_map(|p| {
                    let named = crate::perm::reach::resolve(&p, home.as_deref()).ok()?;
                    let cand = crate::perm::reach::candidate(named, home.as_deref());
                    (!jail.contains(&cand.anchor) && !existing_reach.contains(&cand.anchor))
                        .then_some(cand)
                })
                .collect();
            let risk = tool.risk(args);
            let ask = crate::perm::Ask {
                session: parent_st.id,
                tool: name,
                action: crate::tools::action_of(args),
                preview: tool.preview(args),
                grant_key: tool.grant_key(args),
                mutates: tool.mutates_call(args),
                external: tool.external(args),
                runs: tool.runs_commands(),
                risk: risk.clone(),
                reach: reach_candidates,
                local_services: tool.local_services(args),
                unconfined: None,
                lifts: tool.unconfinable(args).is_some(),
            };
            if let Ok(crate::perm::policy::Verdict::Ask { .. }) =
                parent_st.gate.verdict(Mode::Auto, &ask)
            {
                let why = match risk {
                    denylist::Risk::Severe { why } | denylist::Risk::AskEvery { why } => why,
                    denylist::Risk::Normal => {
                        format!("{} requires approval in auto mode", tool.preview(args))
                    }
                };
                escalate_reason = Some(why);
            }
        }

        if let Some(why) = escalate_reason {
            let req_id = format!("sap_{}_{}", sa_id, self.seq.fetch_add(1, Ordering::Relaxed));
            let pending = SubAgentPendingPerm {
                req_id: req_id.clone(),
                tool: name.into(),
                action: crate::tools::action_of(args).into(),
                preview: tool.preview(args),
                reason: why.clone(),
            };
            {
                let mut entries = panic::lock(&self.entries);
                if let Some(entry) = entries.iter_mut().find(|e| e.id == sa_id) {
                    entry.status = "waiting_permission".into();
                    entry.pending_perm = Some(PendingApproval {
                        info: pending.clone(),
                        decision: None,
                    });
                    entry.append_log(&format!("waiting parent approval ({req_id}): {why}"));
                }
            }
            self.emit_snapshot();
            self.wake_parent(format!(
                "Sub-agent {sa_name} ({sa_model}, id {sa_id}) requires your approval via sub_agent_approval (request_id: {req_id}):\nTool: {}\nPreview: {}\nReason: {why}",
                pending.tool, pending.preview
            ));

            let decision = {
                let mut entries = panic::lock(&self.entries);
                loop {
                    let decided = entries
                        .iter()
                        .find(|e| e.id == sa_id)
                        .and_then(|e| e.pending_perm.as_ref().and_then(|p| p.decision.clone()));
                    if let Some(d) = decided {
                        if let Some(e) = entries.iter_mut().find(|e| e.id == sa_id) {
                            e.pending_perm = None;
                            e.status = "running".into();
                        }
                        break Some(d);
                    }
                    if cancel.load(Ordering::Relaxed) || parent_st.cancel.load(Ordering::Relaxed) {
                        if let Some(e) = entries.iter_mut().find(|e| e.id == sa_id) {
                            e.pending_perm = None;
                        }
                        break None;
                    }
                    entries = self
                        .perm_cv
                        .wait(entries)
                        .unwrap_or_else(|e| e.into_inner());
                }
            };
            self.emit_snapshot();

            match decision {
                Some((true, _)) => {}
                Some((false, note)) => {
                    return format!("Permission denied by main agent: {note}");
                }
                None => {
                    return "Cancelled while waiting for main agent approval.".into();
                }
            }
        }

        // Execute tool under parent's checkpoint & sandbox
        let turn = {
            let db = panic::lock(&rt.db);
            db.max_turn(parent_st.id).unwrap_or(1).max(1)
        };
        let sandbox = parent_st.sandbox();
        let mut noop_emit = |_e: Event| {};
        let log_fn = |_level, _code: &str, _msg: String, _detail: Option<Value>| {};
        let call_id = format!("sa_{sa_id}_{}", self.seq.fetch_add(1, Ordering::Relaxed));
        let mut ctx = ToolCtx {
            shell: pinned_shell.as_deref(),
            capabilities: &parent_st.capabilities,
            registry: &parent_st.registry,
            questions: &parent_st.questions,
            limits: &rt.limits,
            session: parent_st.id,
            turn,
            call_id: &call_id,
            jail: &jail,
            memory: &parent_st.memory,
            checkpoints: &parent_st.checkpoints,
            sandbox: &sandbox,
            cancel: &cancel,
            input: &parent_st.input,
            tasks: &parent_st.tasks,
            results: &parent_st.results,
            term_size: parent_st.term_size(),
            background: &parent_st.background,
            sub_agents: &parent_st.sub_agents,
            vision_capable: false,
            reader: Reader::Model,
            emit: &mut noop_emit,
            log: &log_fn,
        };
        let res = panic::catch(name, || tool.run(&mut ctx, args)).unwrap_or_else(Err);
        if let Err(err) = &res {
            let mut entries = panic::lock(&self.entries);
            if let Some(entry) = entries.iter_mut().find(|e| e.id == sa_id) {
                entry.append_log(&format!(
                    "tool {name} error: {}",
                    truncate_one_line(&err.to_string(), 140)
                ));
            }
        } else if matches!(name, "create_file" | "patch_file") {
            if let Some(p) = args
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let mut entries = panic::lock(&self.entries);
                if let Some(entry) = entries.iter_mut().find(|e| e.id == sa_id) {
                    if !entry.files_modified.iter().any(|existing| existing == p) {
                        entry.files_modified.push(p.to_string());
                    }
                }
            }
            parent_st.files.settled(rt, parent_st);
        }
        super::call::Finished::of(res).content
    }
}

fn find_entry_mut<'a>(
    entries: &'a mut [SubAgentEntry],
    target: &str,
) -> Result<&'a mut SubAgentEntry> {
    let t = target.trim();
    let name_part = t.split(':').next().unwrap_or(t);
    entries
        .iter_mut()
        .rev()
        .find(|e| {
            e.id == t || e.name.eq_ignore_ascii_case(t) || e.name.eq_ignore_ascii_case(name_part)
        })
        .ok_or_else(|| Error::NotFound(format!("no sub-agent matching `{t}`")))
}

fn collect_tool_paths(name: &str, args: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for field in ["path", "pattern", "include"] {
        if let Some(s) = args.get(field).and_then(Value::as_str) {
            if !s.trim().is_empty() && !s.starts_with("@memory/") {
                let prefix = s.split(['*', '?', '[', '{', '|']).next().unwrap_or(s);
                if !prefix.trim().is_empty() && (name != "search_text" || field == "include") {
                    out.push(prefix.trim().to_string());
                }
            }
        }
    }
    out
}

fn build_initial_prompt(name: &str, mode: SubAgentMode, scope: Option<&str>, task: &str) -> String {
    format!(
        "Sub-agent identity: {name}\nAccess mode: {}\nPath scope: {}\n\nAssigned task:\n{task}",
        mode.as_str(),
        scope.unwrap_or("entire workspace (stay focused on relevant paths)")
    )
}

fn truncate_one_line(s: &str, max: usize) -> String {
    let one = s.lines().next().unwrap_or("").trim();
    if one.chars().count() <= max {
        one.to_string()
    } else {
        format!(
            "{}…",
            one.chars().take(max.saturating_sub(1)).collect::<String>()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sub_agent_modes_enforce_exact_tool_subsets() {
        for ro_allowed in [
            "inspect_file",
            "find_files",
            "search_text",
            "web_search",
            "web_fetch",
            "track_tasks",
        ] {
            assert!(
                SubAgentMode::ReadOnly.allows_tool(ro_allowed),
                "{ro_allowed}"
            );
            assert!(
                SubAgentMode::ReadWrite.allows_tool(ro_allowed),
                "{ro_allowed}"
            );
        }
        for rw_only in [
            "create_file",
            "patch_file",
            "terminal_use",
            "process_control",
            "discover_capabilities",
            "call_mcp_tool",
            "read_mcp_resource",
        ] {
            assert!(!SubAgentMode::ReadOnly.allows_tool(rw_only), "{rw_only}");
            assert!(SubAgentMode::ReadWrite.allows_tool(rw_only), "{rw_only}");
        }
        for forbidden in [
            "spawn_sub_agent",
            "sub_agent_status",
            "sub_agent_send",
            "sub_agent_approval",
            "sub_agent_control",
            "ask_user_questions",
            "computer_use",
        ] {
            assert!(
                !SubAgentMode::ReadOnly.allows_tool(forbidden),
                "{forbidden}"
            );
            assert!(
                !SubAgentMode::ReadWrite.allows_tool(forbidden),
                "{forbidden}"
            );
        }
    }

    #[test]
    fn sub_agent_system_prompt_is_static_and_requires_plan_discipline() {
        assert!(!SUB_AGENT_SYSTEM.contains('{'));
        assert!(SUB_AGENT_SYSTEM.contains("track_tasks"));
        assert!(SUB_AGENT_SYSTEM.contains("read_only"));
        assert!(SUB_AGENT_SYSTEM.contains("read_write"));
    }

    #[test]
    fn read_write_sub_agent_pins_shell_for_terminal_use_and_enforces_denylist() {
        use crate::checkpoint::Checkpoints;
        use crate::jail::Jail;
        use crate::memory::Memory;
        use crate::perm::{broker::Broker, Gate};
        use crate::provider::scripted::Scripted;
        use crate::settings::{
            providers::{preset, ModelInfo},
            Settings,
        };
        use crate::store::Db;

        struct RemoveOnDrop(PathBuf);
        impl Drop for RemoveOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let base =
            std::env::temp_dir().join(format!("rune-sub-agent-terminal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let _cleanup = RemoveOnDrop(base.clone());
        let project = base.join("project");
        let home = base.join("home");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let db_path = home.join("rune.db");

        crate::testing::posix_shell_for_tests(&home);

        let mut cfg = preset("openai").unwrap().build("");
        cfg.secret = None;
        cfg.models = vec![ModelInfo::named("worker", false)];
        let mut settings_val = Settings::load(&home, &db_path).unwrap();
        settings_val.providers.list = vec![cfg.clone()];
        let mut model_settings = ModelSettings::for_provider(&cfg);
        model_settings.model = "worker".into();
        let settings = Arc::new(Mutex::new(settings_val));

        let config = panic::lock(&settings).config.clone();
        let limits = Arc::new(crate::limits::Limits::over(config.clone()));
        let db = Arc::new(Mutex::new(
            Db::open(&db_path, std::time::Duration::from_secs(10)).unwrap(),
        ));
        let registry = Arc::new(crate::tools::Registry::new(
            limits.clone(),
            settings.clone(),
        ));
        let (tx, _rx) = std::sync::mpsc::channel();
        let rt = Runtime {
            mcp: crate::capabilities::mcp::Runtime::new().unwrap(),
            db: Arc::clone(&db),
            registry: Arc::clone(&registry),
            limits,
            provider: Arc::new(Scripted::new(Vec::new())),
            settings,
            events: super::super::live::Bus::new(tx),
        };

        let canon = crate::platform::canonical(&project).unwrap();
        let canonical = canon.to_string_lossy().to_string();
        let id = panic::lock(&db).create_session(&canonical).unwrap().id;
        let folder = crate::project::open(&home, &canon).unwrap();
        let (session_dir, results) = {
            let d = panic::lock(&db);
            (
                d.jsonl.register(id, &canonical).unwrap(),
                d.jsonl.tools_result_dir(id),
            )
        };
        let scratch = folder.join("scratch").join(id.to_string());
        let checkpoints = Arc::new(Checkpoints::new(
            Arc::clone(&db),
            folder.join("objects"),
            &rt.limits.config,
        ));
        let memory = Memory::new(folder.join("memory"));
        let jail = Jail::new(&canonical)
            .unwrap()
            .with_annex(memory.ensure().unwrap());
        let gate = Arc::new(Gate::new(
            Arc::clone(&db),
            canonical.clone(),
            Arc::new(Broker::new()),
        ));
        let capabilities = crate::capabilities::Capabilities::open(
            &config.snapshot(),
            &canon,
            id,
            session_dir.join("capabilities.json"),
            rt.mcp.clone(),
            Some(rt.events.clone()),
        )
        .unwrap();
        let st = Arc::new(SessionState::new(super::super::NewSession {
            registry: Arc::new(registry.fork()),
            capabilities,
            config,
            id,
            project: canonical,
            jail,
            checkpoints,
            gate,
            memory,
            scratch,
            results,
            mode: Mode::Auto,
            settings: model_settings,
            reach: Vec::new(),
            local_services: false,
            db,
        }));

        let sa_id = "sa_shell_test";
        {
            let mut entries = panic::lock(&st.sub_agents.entries);
            entries.push(SubAgentEntry {
                id: sa_id.into(),
                name: "worker".into(),
                model: "openai:worker".into(),
                mode: SubAgentMode::ReadWrite,
                path: None,
                task: "verify terminal_use shell pinning".into(),
                status: "running".into(),
                step: 1,
                step_warning: None,
                warned_step: false,
                tok_in: 0,
                tok_out: 0,
                cache_in: 0,
                cost_usd: 0.0,
                cost_known: false,
                files_modified: Vec::new(),
                started_at: crate::store::now_ms(),
                finished_at: None,
                error: None,
                summary: None,
                tasks: Vec::new(),
                history: Vec::new(),
                steers: Vec::new(),
                cancel: Arc::new(AtomicBool::new(false)),
                stopped_by_parent: false,
                pending_perm: None,
                log_path: base.join("sa_shell_test.log"),
                logs: Vec::new(),
            });
        }

        let ok_out = st.sub_agents.execute_sub_agent_tool(
            &rt,
            &st,
            sa_id,
            "terminal_use",
            &json!({
                "action": "print marker",
                "command": "echo sub-agent-shell-ok"
            }),
        );
        assert!(
            !ok_out.contains("terminal call has no pinned shell"),
            "sub-agent terminal_use must receive a pinned shell: {ok_out}"
        );
        assert!(
            ok_out.contains("sub-agent-shell-ok"),
            "expected command output in sub-agent terminal_use result: {ok_out}"
        );

        let denied_out = st.sub_agents.execute_sub_agent_tool(
            &rt,
            &st,
            sa_id,
            "terminal_use",
            &json!({
                "action": "test denylist",
                "command": "sudo rm -rf /"
            }),
        );
        assert!(
            denied_out.contains("Command requires parent approval"),
            "denylist must still block severe commands: {denied_out}"
        );
    }
}
