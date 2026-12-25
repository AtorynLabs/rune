//! Sub-agent orchestration tools for the main agent:
//! - `spawn_sub_agent` (single or parallel worker batch)
//! - `sub_agent_status` (check state, token counts, plan progress, & bounded logs)
//! - `sub_agent_send` (steer an active worker mid-run)
//! - `sub_agent_approval` (approve or deny an escalated approval request)
//! - `sub_agent_control` (stop a worker, or continue/switch model on a stopped/errored worker)

use serde_json::{json, Value};

use super::{
    action_field, field_bool, field_opt_str, field_opt_u64, field_str, flat_schema, Outcome, Tool,
    ToolCtx, ToolDecl,
};
use crate::error::{Error, Result};
use crate::session::sub_agent::SpawnSpec;

pub struct SpawnSubAgent;

impl Tool for SpawnSubAgent {
    fn name(&self) -> &'static str {
        "spawn_sub_agent"
    }

    fn mutates(&self) -> bool {
        true
    }

    fn declaration(&self) -> ToolDecl {
        let mut agent_props = serde_json::Map::new();
        agent_props.insert(
            "name".into(),
            json!({
                "type": "string",
                "minLength": 1,
                "maxLength": 64,
                "description": "Short descriptive worker name chosen by you (e.g. `auth-auditor`, `ui-migrator`, `api-scanner`). Used in the UI and notifications."
            }),
        );
        agent_props.insert(
            "model".into(),
            json!({
                "type": "string",
                "minLength": 3,
                "description": "Explicit `provider:model_id` selected from the enabled `sub-agent models` list in <status> (e.g. `openrouter:anthropic/claude-sonnet-4.5`). Do not pass raw model IDs without the provider prefix."
            }),
        );
        agent_props.insert(
            "mode".into(),
            json!({
                "type": "string",
                "enum": ["read_only", "read_write"],
                "description": "Required worker access mode. `read_only`: inspect/search/web-fetch and worker plan only. `read_write`: full file creation/patching, terminal commands, background processes, and active MCP tools (never desktop GUI control)."
            }),
        );
        agent_props.insert(
            "path".into(),
            json!({
                "type": "string",
                "description": "Optional directory scope for this worker (e.g. `src/auth` or `tests/api`). Keep parallel `read_write` workers on disjoint directories to avoid overlapping edits. Any access outside this scope escalates to you for approval."
            }),
        );
        agent_props.insert(
            "task".into(),
            json!({
                "type": "string",
                "minLength": 1,
                "description": "Complete, self-contained task prompt for this worker. Include exact goals, constraints, target files or symbols already known, and what evidence/summary to return, since the sub-agent starts with a clean context and cannot see your earlier chat history."
            }),
        );
        agent_props.insert(
            "step_warning".into(),
            json!({
                "type": "integer",
                "minimum": 1,
                "description": "Optional step threshold after which Rune wakes you with a notice naming the worker and its log path so you can steer it to summarize or stop if it is taking too long."
            }),
        );

        let mut props = serde_json::Map::new();
        props.insert("action".into(), action_field());
        props.insert(
            "agents".into(),
            json!({
                "type": "array",
                "minItems": 1,
                "description": "One or more sub-agent specifications to launch in parallel (up to `sub_agent.max_concurrent` total active workers). Pass 1 item for a single worker or multiple items to fan out parallel work in one call.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["name", "model", "mode", "task"],
                    "properties": Value::Object(agent_props)
                }
            }),
        );

        ToolDecl {
            name: self.name().into(),
            description: "Spawn one or more autonomous sub-agents in parallel, each with an isolated context and its own task plan. Notifications wake you when a sub-agent finishes, hits `step_warning`, errors, or needs approval.".into(),
            parameters: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["action", "agents"],
                "properties": Value::Object(props)
            }),
        }
    }

    fn preview(&self, args: &Value) -> String {
        let count = args
            .get("agents")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        format!("spawn {count} sub-agent(s)")
    }

    fn run(&self, ctx: &mut ToolCtx<'_>, args: &Value) -> Result<Outcome> {
        let raw_agents = args
            .get("agents")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::invalid("`agents` must be a non-empty array"))?;
        let mut specs = Vec::with_capacity(raw_agents.len());
        for item in raw_agents {
            let spec: SpawnSpec = serde_json::from_value(item.clone())
                .map_err(|e| Error::invalid(format!("invalid sub-agent spec: {e}")))?;
            specs.push(spec);
        }
        let spawned = ctx.sub_agents.spawn(specs)?;
        let summary = format!("spawned {} sub-agent(s)", spawned.len());
        let lines: Vec<String> = spawned
            .iter()
            .map(|s| {
                format!(
                    "- {} (id={}, model={}, mode={}, scope={}, log={})",
                    s.name,
                    s.id,
                    s.model,
                    s.mode,
                    s.path.as_deref().unwrap_or("workspace"),
                    s.log_path
                )
            })
            .collect();
        Ok(Outcome::new(summary, lines.join("\n")).with_detail(json!({ "spawned": spawned })))
    }
}

pub struct SubAgentStatus;

impl Tool for SubAgentStatus {
    fn name(&self) -> &'static str {
        "sub_agent_status"
    }

    fn mutates(&self) -> bool {
        false
    }

    fn concurrent(&self) -> bool {
        true
    }

    fn declaration(&self) -> ToolDecl {
        ToolDecl {
            name: self.name().into(),
            description: "Inspect status, step count, token usage, plan items, and bounded worker logs for one or all sub-agents. Does not expose internal sub-agent reasoning or full message history.".into(),
            parameters: flat_schema(
                json!({
                    "target": {
                        "type": "string",
                        "description": "Optional sub-agent ID (`sa_1`) or worker name. Omit to list all sub-agents in this session."
                    },
                    "log_lines": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "description": "Number of recent worker log lines to include per sub-agent (default 20, max 100)."
                    },
                    "include_tool_details": {
                        "type": "boolean",
                        "description": "When true, include full tool call metadata (id, turn, status, code, summary, timestamps). Defaults to false (compact tool name + action only)."
                    }
                }),
                &[],
            ),
        }
    }

    fn preview(&self, args: &Value) -> String {
        match field_opt_str(args, "target") {
            Some(t) if !t.is_empty() => format!("check sub-agent {t}"),
            _ => "check sub-agents".into(),
        }
    }

    fn run(&self, ctx: &mut ToolCtx<'_>, args: &Value) -> Result<Outcome> {
        let target = field_opt_str(args, "target");
        let log_lines = field_opt_u64(args, "log_lines").unwrap_or(20) as usize;
        let include_tool_details = field_bool(args, "include_tool_details", false);
        let data = ctx
            .sub_agents
            .status(target, log_lines, include_tool_details)?;
        let content = format_status_markdown(&data);
        let count = data["sub_agents"].as_array().map_or(0, Vec::len);
        Ok(Outcome::new(format!("{count} sub-agent(s)"), content).with_detail(data))
    }
}

fn format_status_markdown(data: &Value) -> String {
    let Some(agents) = data["sub_agents"].as_array() else {
        return "No sub-agents in this session.".into();
    };
    if agents.is_empty() {
        return "No sub-agents in this session.".into();
    }
    let mut blocks = Vec::with_capacity(agents.len());
    for a in agents {
        let name = a["name"].as_str().unwrap_or("sub-agent");
        let id = a["id"].as_str().unwrap_or("");
        let status = a["status"].as_str().unwrap_or("unknown");
        let model = a["model"].as_str().unwrap_or("");
        let mode = a["mode"].as_str().unwrap_or("");
        let step = a["step"].as_u64().unwrap_or(0);
        let tok_in = a["tok_in"].as_u64().unwrap_or(0);
        let tok_out = a["tok_out"].as_u64().unwrap_or(0);
        let cache_in = a["cache_in"].as_u64().unwrap_or(0);
        let duration_s = a["duration_s"].as_u64().unwrap_or(0);
        let cost_part = a["cost_usd"]
            .as_f64()
            .map(|c| format!(" · Cost: ${c:.4}"))
            .unwrap_or_default();
        let cache_part = if cache_in > 0 {
            format!(" ({cache_in} cached)")
        } else {
            String::new()
        };
        let mut lines = vec![format!(
            "### {name} (`{id}`) — {status}\n- Model: `{model}` · Mode: `{mode}` · Step: {step} · Duration: {duration_s}s · Tokens: {tok_in} in / {tok_out} out{cache_part}{cost_part}"
        )];
        if let Some(scope) = a["path"].as_str().filter(|s| !s.is_empty()) {
            lines.push(format!("- Scope: `{scope}`"));
        }
        if let Some(files) = a["files_modified"].as_array().filter(|f| !f.is_empty()) {
            let names: Vec<&str> = files.iter().filter_map(Value::as_str).collect();
            if !names.is_empty() {
                lines.push(format!("- Files modified: {}", names.join(", ")));
            }
        }
        if let Some(err) = a["error"].as_str().filter(|s| !s.is_empty()) {
            lines.push(format!("- Error: {err}"));
        }
        if let Some(perm) = a["pending_permission"].as_object() {
            let req_id = perm.get("request_id").and_then(Value::as_str).unwrap_or("");
            let tool = perm.get("tool").and_then(Value::as_str).unwrap_or("");
            let preview = perm.get("preview").and_then(Value::as_str).unwrap_or("");
            let reason = perm.get("reason").and_then(Value::as_str).unwrap_or("");
            lines.push(format!(
                "- Pending approval (`{req_id}`): `{tool}` {preview} — {reason}"
            ));
        }
        if let Some(tasks) = a["tasks"].as_array().filter(|t| !t.is_empty()) {
            let done = tasks
                .iter()
                .filter(|t| t["status"].as_str() == Some("done"))
                .count();
            lines.push(format!("- Plan ({done}/{} done):", tasks.len()));
            for t in tasks {
                let mark = match t["status"].as_str() {
                    Some("done") => "●",
                    Some("doing") => "◐",
                    _ => "○",
                };
                let text = t["text"].as_str().unwrap_or("");
                lines.push(format!("  - {mark} {text}"));
            }
        }
        if let Some(shells) = a["shells"].as_array().filter(|s| !s.is_empty()) {
            let running = a["running_shells"].as_u64().unwrap_or(0);
            lines.push(format!(
                "- Background shells ({running} running / {} total):",
                shells.len()
            ));
            for sh in shells {
                let tid = sh["task_id"].as_str().unwrap_or("");
                let st = sh["status"].as_str().unwrap_or("unknown");
                let cmd = sh["command"].as_str().unwrap_or("");
                lines.push(format!("  - `{tid}` [{st}] `{cmd}`"));
            }
        }
        if let Some(calls) = a["tool_calls"].as_array().filter(|c| !c.is_empty()) {
            lines.push(format!("- Tool calls ({}):", calls.len()));
            for c in calls {
                let tname = c["name"].as_str().unwrap_or("");
                let act = c["action"].as_str().unwrap_or("");
                let ok_tag = match c["ok"].as_bool() {
                    Some(true) => "ok",
                    Some(false) => "err",
                    None => "running",
                };
                if let Some(sum) = c
                    .get("summary")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    lines.push(format!("  - `{tname}` [{ok_tag}] {act} — {sum}"));
                } else if !act.is_empty() {
                    lines.push(format!("  - `{tname}` [{ok_tag}] {act}"));
                } else {
                    lines.push(format!("  - `{tname}` [{ok_tag}]"));
                }
            }
        }
        if let Some(sum) = a["summary"].as_str().filter(|s| !s.trim().is_empty()) {
            let trimmed = sum.trim();
            let shown = if trimmed.len() > 8_000 {
                let end = trimmed.floor_char_boundary(8_000);
                format!(
                    "{}\n  … (truncated from {} bytes; full report is in the worker log/session)",
                    &trimmed[..end],
                    trimmed.len()
                )
            } else {
                trimmed.to_string()
            };
            lines.push(format!("- Summary: {shown}"));
        }
        if let Some(logs) = a["recent_logs"].as_array().filter(|l| !l.is_empty()) {
            let log_items: Vec<String> = logs
                .iter()
                .filter_map(Value::as_str)
                .map(|s| {
                    if s.len() > 400 {
                        let end = s.floor_char_boundary(400);
                        format!("{}…", &s[..end])
                    } else {
                        s.to_string()
                    }
                })
                .collect();
            if !log_items.is_empty() {
                let joined = log_items.join(" | ");
                let capped = if joined.len() > 6_000 {
                    let end = joined.floor_char_boundary(6_000);
                    format!("{}… [truncated]", &joined[..end])
                } else {
                    joined
                };
                lines.push(format!("- Recent logs: {capped}"));
            }
        }
        blocks.push(lines.join("\n"));
    }
    blocks.join("\n\n")
}

pub struct SubAgentSend;

impl Tool for SubAgentSend {
    fn name(&self) -> &'static str {
        "sub_agent_send"
    }

    fn mutates(&self) -> bool {
        true
    }

    fn declaration(&self) -> ToolDecl {
        ToolDecl {
            name: self.name().into(),
            description: "Send a steering instruction to a currently running sub-agent (for example, instructing it to stop exploring and return its summary immediately after a step warning).".into(),
            parameters: flat_schema(
                json!({
                    "target": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Sub-agent ID (`sa_1`), worker name (`auth-auditor`), or `name:provider:model_id` identifier."
                    },
                    "message": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Clear instruction delivered at the sub-agent's next step boundary."
                    }
                }),
                &["target", "message"],
            ),
        }
    }

    fn preview(&self, args: &Value) -> String {
        let target = field_opt_str(args, "target").unwrap_or("sub-agent");
        format!("steer {target}")
    }

    fn run(&self, ctx: &mut ToolCtx<'_>, args: &Value) -> Result<Outcome> {
        let target = field_str(args, "target")?;
        let message = field_str(args, "message")?;
        let res = ctx.sub_agents.send_steer(target, message)?;
        let name = res["name"].as_str().unwrap_or(target);
        let id = res["id"].as_str().unwrap_or("");
        let model = res["model"].as_str().unwrap_or("");
        let content =
            format!("Queued steering instruction for {name} (`{id}`, `{model}`): {message}");
        Ok(Outcome::new(format!("steered {name}"), content).with_detail(res))
    }
}

pub struct SubAgentApproval;

impl Tool for SubAgentApproval {
    fn name(&self) -> &'static str {
        "sub_agent_approval"
    }

    fn mutates(&self) -> bool {
        true
    }

    fn declaration(&self) -> ToolDecl {
        ToolDecl {
            name: self.name().into(),
            description: "Respond to an approval request escalated by a sub-agent (such as accessing a path outside its assigned scope or running a sensitive action).".into(),
            parameters: flat_schema(
                json!({
                    "target": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Sub-agent ID (`sa_1`) or worker name waiting for approval."
                    },
                    "request_id": {
                        "type": "string",
                        "description": "Optional pending request ID (`sap_...`) from the notification or status check."
                    },
                    "allow": {
                        "type": "boolean",
                        "description": "True to approve the sub-agent's proposed action, false to deny it."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Optional brief explanation given to the sub-agent when approving or denying."
                    }
                }),
                &["target", "allow"],
            ),
        }
    }

    fn preview(&self, args: &Value) -> String {
        let target = field_opt_str(args, "target").unwrap_or("sub-agent");
        let allow = field_bool(args, "allow", false);
        format!("{} {target}", if allow { "approve" } else { "deny" })
    }

    fn run(&self, ctx: &mut ToolCtx<'_>, args: &Value) -> Result<Outcome> {
        let target = field_str(args, "target")?;
        let request_id = field_opt_str(args, "request_id");
        let allow = args
            .get("allow")
            .and_then(Value::as_bool)
            .ok_or_else(|| Error::invalid("`allow` boolean is required"))?;
        let reason = field_opt_str(args, "reason");
        let res = ctx
            .sub_agents
            .reply_permission(target, request_id, allow, reason)?;
        let name = res["name"].as_str().unwrap_or(target);
        let req = res["request_id"].as_str().unwrap_or("");
        let decision = if allow { "Approved" } else { "Denied" };
        let content = match reason.filter(|r| !r.trim().is_empty()) {
            Some(r) => format!("{decision} request `{req}` for {name}: {r}"),
            None => format!("{decision} request `{req}` for {name}."),
        };
        Ok(Outcome::new(
            if allow {
                format!("approved {name}")
            } else {
                format!("denied {name}")
            },
            content,
        )
        .with_detail(res))
    }
}

pub struct SubAgentControl;

impl Tool for SubAgentControl {
    fn name(&self) -> &'static str {
        "sub_agent_control"
    }

    fn mutates(&self) -> bool {
        true
    }

    fn declaration(&self) -> ToolDecl {
        ToolDecl {
            name: self.name().into(),
            description: "Stop a running sub-agent, or continue a stopped/errored sub-agent (optionally switching to another active `provider:model_id` to recover from provider errors).".into(),
            parameters: flat_schema(
                json!({
                    "do": {
                        "type": "string",
                        "enum": ["stop", "continue"],
                        "description": "`stop`: cancel the sub-agent immediately. `continue`: resume a stopped, errored, or completed sub-agent with its existing isolated history."
                    },
                    "target": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Sub-agent ID (`sa_1`) or worker name."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional `provider:model_id` from active `sub-agent models` in <status> when `do` is `continue` (defaults to the worker's previous model)."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Optional follow-up instruction delivered when continuing the sub-agent."
                    }
                }),
                &["do", "target"],
            ),
        }
    }

    fn preview(&self, args: &Value) -> String {
        let act = field_opt_str(args, "do").unwrap_or("control");
        let target = field_opt_str(args, "target").unwrap_or("sub-agent");
        format!("{act} sub-agent {target}")
    }

    fn run(&self, ctx: &mut ToolCtx<'_>, args: &Value) -> Result<Outcome> {
        let action_do = field_str(args, "do")?;
        let target = field_str(args, "target")?;
        let model = field_opt_str(args, "model");
        let prompt = field_opt_str(args, "prompt");
        let res = ctx.sub_agents.control(action_do, target, model, prompt)?;
        let content = if action_do == "stop" {
            let name = res["name"].as_str().unwrap_or(target);
            let id = res["id"].as_str().unwrap_or("");
            format!("Stopped sub-agent {name} (`{id}`).")
        } else {
            let info = &res["continued"];
            let name = info["name"].as_str().unwrap_or(target);
            let id = info["id"].as_str().unwrap_or("");
            let mdl = info["model"].as_str().unwrap_or("");
            format!("Continued sub-agent {name} (`{id}`) on `{mdl}`.")
        };
        Ok(Outcome::new(format!("{action_do} {target}"), content).with_detail(res))
    }
}
