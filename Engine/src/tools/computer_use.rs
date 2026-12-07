//! `computer_use` — desktop GUI & browser automation exclusive to the main agent.
//!
//! Follows the Option 1 Action Ladder:
//! 1. **Browser via CDP (`launch_chrome`, `browser_*`)**: runs 100% in the
//!    background over Chrome DevTools Protocol while the browser window stays
//!    visible on screen — never moves the user's cursor or steals focus.
//! 2. **Semantic Accessibility (`click` / `type_text` with `target_element`)**:
//!    invokes controls and sets text via OS accessibility APIs (`AT-SPI2` on
//!    Linux, `UI Automation` on Windows, `AXUIElement` on macOS) in the
//!    background when supported by the target control.
//! 3. **Live Foreground Input**: drives the active screen honestly via OS input
//!    APIs (`xdotool`, KWin/`xdg-desktop-portal` EIS, Win32, CoreGraphics FFI)
//!    without switching or mutating the user's virtual desktops.

use serde_json::{json, Value};

use super::{
    field_bool, field_opt_str, field_opt_u64, field_str, flat_schema, Outcome, Tool, ToolCtx,
    ToolDecl,
};
use crate::error::{Error, Result};
use crate::perm::denylist::Risk;
use crate::platform::computer_use as cu;

pub struct ComputerUse(pub std::sync::Arc<crate::limits::Limits>);

/// Operations a `batch` may run.
const BATCH_OPS: &[&str] = &[
    "focus_window",
    "click",
    "double_click",
    "right_click",
    "middle_click",
    "drag",
    "move",
    "scroll",
    "type_text",
    "key_press",
    "wait",
    "screenshot",
    "browser_navigate",
    "browser_snapshot",
    "browser_action",
    "browser_screenshot",
];

const BATCH_LIMIT: usize = 40;

fn needs_vision(operation: &str, args: &Value) -> bool {
    match operation {
        "screenshot" | "browser_screenshot" => true,
        "batch" => {
            field_bool(args, "capture_after", false)
                || args
                    .get("actions")
                    .and_then(Value::as_array)
                    .is_some_and(|actions| {
                        actions.iter().any(|a| {
                            matches!(
                                a.get("operation").and_then(Value::as_str),
                                Some("screenshot" | "browser_screenshot")
                            )
                        })
                    })
        }
        _ => field_bool(args, "capture_after", false),
    }
}

fn is_browser_op(op: &str) -> bool {
    matches!(
        op,
        "launch_chrome"
            | "browser_tabs"
            | "browser_navigate"
            | "browser_snapshot"
            | "browser_action"
            | "browser_screenshot"
    )
}

fn is_read_only_op(op: &str) -> bool {
    matches!(
        op,
        "status"
            | "list_apps"
            | "list_windows"
            | "list_chrome_profiles"
            | "inspect_tree"
            | "browser_tabs"
            | "browser_snapshot"
            | "browser_screenshot"
            | "screenshot"
    )
}

fn call_is_read_only(args: &Value) -> bool {
    let Some(raw) = args.get("operation").and_then(Value::as_str) else {
        return false;
    };
    let op = raw.trim().to_ascii_lowercase();
    if is_read_only_op(&op) {
        return true;
    }
    if op == "batch" {
        if let Some(actions) = args.get("actions").and_then(Value::as_array) {
            return !actions.is_empty()
                && actions.iter().all(|step| {
                    step.get("operation")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_ascii_lowercase())
                        .is_some_and(|s| is_read_only_op(&s))
                });
        }
    }
    false
}

fn preview_text(text: &str, max: usize) -> String {
    let flat = text.replace(['\n', '\r', '\t'], " ");
    let count = flat.chars().count();
    if count <= max {
        return flat;
    }
    let kept: String = flat.chars().take(max).collect();
    format!("{kept}... ({count} chars)")
}

fn coords_of(args: &Value) -> Option<(i64, i64)> {
    Some((
        args.get("x").and_then(Value::as_i64)?,
        args.get("y").and_then(Value::as_i64)?,
    ))
}

impl Tool for ComputerUse {
    fn name(&self) -> &'static str {
        "computer_use"
    }

    fn mutates(&self) -> bool {
        true
    }

    fn mutates_call(&self, args: &Value) -> bool {
        !call_is_read_only(args)
    }

    fn external(&self, _args: &Value) -> bool {
        true
    }

    fn unconfinable(&self, _: &Value) -> Option<String> {
        Some("Desktop GUI automation reaches applications outside the project workspace.".into())
    }

    fn risk(&self, _: &Value) -> Risk {
        Risk::Normal
    }

    fn grant_key(&self, args: &Value) -> String {
        if call_is_read_only(args) {
            "computer_use:read".into()
        } else {
            "computer_use:action".into()
        }
    }

    fn declaration(&self) -> ToolDecl {
        ToolDecl {
            name: self.name().into(),
            description: "Automate browsers and desktop GUI apps. For web/canvas tasks, prefer `launch_chrome` + `browser_*` (CDP background, 0% cursor/focus interruption; supports `drag`, `move`, `double_click`, `right_click`, `click`, `fill`, `type`, `press`, `scroll`, `eval`). For native apps, check `list_apps` before `launch_app`, prefer `target_element` + `window_handle` (background accessibility) over raw `x`/`y`, and use `batch` with `capture_after: true` for multi-step sequences.".into(),
            parameters: flat_schema(
                json!({
                    "operation": {
                        "type": "string",
                        "enum": [
                            "status",
                            "list_apps",
                            "list_windows",
                            "inspect_tree",
                            "screenshot",
                            "focus_window",
                            "click",
                            "double_click",
                            "right_click",
                            "middle_click",
                            "drag",
                            "move",
                            "scroll",
                            "type_text",
                            "key_press",
                            "wait",
                            "batch",
                            "launch_app",
                            "list_chrome_profiles",
                            "launch_chrome",
                            "browser_tabs",
                            "browser_navigate",
                            "browser_snapshot",
                            "browser_action",
                            "browser_screenshot"
                        ],
                        "description": "Discovery: `status`, `list_apps` (filter via `app`), `list_windows`, `inspect_tree`. Browser CDP (background): `list_chrome_profiles`, `launch_chrome`, `browser_tabs`, `browser_navigate`, `browser_snapshot`, `browser_action`, `browser_screenshot`. Desktop GUI: `launch_app`, `screenshot`, `focus_window`, `click`/`double_click`/`right_click`/`middle_click`/`drag`/`move`/`scroll`/`type_text`/`key_press`, `wait`, `batch`."
                    },
                    "window_handle": {
                        "type": "string",
                        "description": "Window handle, title/app substring, or `pid:<N>` from `launch_app`/`list_windows`."
                    },
                    "target_element": {
                        "type": "string",
                        "description": "Accessibility element label inside `window_handle` (from `inspect_tree`)."
                    },
                    "x": {
                        "type": "integer",
                        "description": "Start/target X pixel from the latest screenshot (auto-mapped to OS/CSS coords)."
                    },
                    "y": {
                        "type": "integer",
                        "description": "Start/target Y pixel from the latest screenshot (auto-mapped to OS/CSS coords)."
                    },
                    "end_x": {
                        "type": "integer",
                        "description": "Drag end X pixel (desktop `drag` or `browser_action` `drag`)."
                    },
                    "end_y": {
                        "type": "integer",
                        "description": "Drag end Y pixel (desktop `drag` or `browser_action` `drag`)."
                    },
                    "scroll_delta": {
                        "type": "integer",
                        "description": "Vertical scroll notches (+ down, - up)."
                    },
                    "text": {
                        "type": "string",
                        "description": "Text for `type_text` or `browser_action` (`fill`/`type`/`select`/`eval`)."
                    },
                    "key": {
                        "type": "string",
                        "description": "Key or chord (`Return`, `Escape`, `Tab`, `Up`, `ctrl+l`, `alt+F4`)."
                    },
                    "wait_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 60000,
                        "description": "Pause duration in ms."
                    },
                    "capture_after": {
                        "type": "boolean",
                        "description": "Attach a screenshot after the action (requires vision modality)."
                    },
                    "actions": {
                        "type": "array",
                        "maxItems": 40,
                        "description": "Ordered steps for `batch` (stops on first error).",
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["operation"],
                            "properties": {
                                "operation": {
                                    "type": "string",
                                    "enum": [
                                        "focus_window",
                                        "click",
                                        "double_click",
                                        "right_click",
                                        "middle_click",
                                        "drag",
                                        "move",
                                        "scroll",
                                        "type_text",
                                        "key_press",
                                        "wait",
                                        "screenshot",
                                        "browser_navigate",
                                        "browser_snapshot",
                                        "browser_action",
                                        "browser_screenshot"
                                    ]
                                },
                                "window_handle": {"type": "string"},
                                "target_element": {"type": "string"},
                                "x": {"type": "integer"},
                                "y": {"type": "integer"},
                                "end_x": {"type": "integer"},
                                "end_y": {"type": "integer"},
                                "scroll_delta": {"type": "integer"},
                                "text": {"type": "string"},
                                "key": {"type": "string"},
                                "wait_ms": {"type": "integer", "minimum": 0, "maximum": 60000},
                                "url": {"type": "string"},
                                "tab_id": {"type": "string"},
                                "chrome_profile": {"type": "string"},
                                "browser_do": {"type": "string"},
                                "element_index": {"type": "integer", "minimum": 1},
                                "selector": {"type": "string"}
                            }
                        }
                    },
                    "app": {
                        "type": "string",
                        "description": "App name/command for `launch_app`, filter for `list_apps`, or browser (`chrome`/`brave`/`edge`/`chromium`/`vivaldi`) for `launch_chrome`."
                    },
                    "args": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Extra CLI arguments for `launch_app`."
                    },
                    "chrome_profile": {
                        "type": "string",
                        "description": "Browser profile dir/name/email (or `rune-<name>`) for `launch_chrome` and routing `browser_*` operations separately."
                    },
                    "guest": {
                        "type": "boolean",
                        "description": "Open Guest mode in `launch_chrome`."
                    },
                    "headless": {
                        "type": "boolean",
                        "description": "Run `launch_chrome` off-screen (default false so window is visible)."
                    },
                    "url": {
                        "type": "string",
                        "description": "URL for `launch_chrome`/`browser_navigate` (or `back`/`forward`/`reload`)."
                    },
                    "debug_port": {
                        "type": "integer",
                        "minimum": 1024,
                        "maximum": 65535,
                        "description": "Optional CDP port (auto-chosen and remembered when omitted)."
                    },
                    "tab_id": {
                        "type": "string",
                        "description": "CDP tab ID or title/URL substring (defaults to active tab)."
                    },
                    "browser_do": {
                        "type": "string",
                        "enum": [
                            "click",
                            "double_click",
                            "right_click",
                            "move",
                            "drag",
                            "fill",
                            "type",
                            "press",
                            "select",
                            "scroll",
                            "eval",
                            "new_tab",
                            "close_tab",
                            "activate_tab",
                            "close_browser"
                        ],
                        "description": "CDP tab sub-action: pointer (`click`/`double_click`/`right_click`/`move`/`drag` via `element_index`/`selector`/`x`,`y`+`end_x`,`end_y`), input (`fill`/`type`/`press`/`select`/`scroll`), `eval` (JS in `text`), or tab/browser lifecycle."
                    },
                    "element_index": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based index from `browser_snapshot`."
                    },
                    "selector": {
                        "type": "string",
                        "description": "CSS selector or visible label for `browser_action`."
                    }
                }),
                &["operation"],
            ),
        }
    }

    fn preview(&self, args: &Value) -> String {
        let op = field_opt_str(args, "operation").unwrap_or("desktop");
        let handle = field_opt_str(args, "window_handle")
            .map(str::trim)
            .filter(|h| !h.is_empty());
        let scope = |line: String| match handle {
            Some(h) => format!("{line} in {h}"),
            None => line,
        };
        let target = || {
            field_opt_str(args, "target_element")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|el| format!("`{el}`"))
                .or_else(|| coords_of(args).map(|(x, y)| format!("{x},{y}")))
                .unwrap_or_else(|| "cursor".to_string())
        };
        match op {
            "status" => "computer_use status".to_string(),
            "list_apps" => match field_opt_str(args, "app")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(q) => format!("computer_use list_apps ({q})"),
                None => "computer_use list_apps".to_string(),
            },
            "batch" => {
                let actions = args
                    .get("actions")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let names: Vec<String> = actions
                    .iter()
                    .map(|a| {
                        a.get("operation")
                            .and_then(Value::as_str)
                            .unwrap_or("?")
                            .to_string()
                    })
                    .take(4)
                    .collect();
                let mut line = format!("computer_use batch ({} actions)", actions.len());
                if !names.is_empty() {
                    line.push_str(&format!(": {}", names.join(", ")));
                    if actions.len() > names.len() {
                        line.push_str(", ...");
                    }
                }
                scope(line)
            }
            "click" | "double_click" | "right_click" | "middle_click" | "move" => {
                scope(format!("computer_use {op} {}", target()))
            }
            "drag" => {
                let to = match (
                    args.get("end_x").and_then(Value::as_i64),
                    args.get("end_y").and_then(Value::as_i64),
                ) {
                    (Some(ex), Some(ey)) => format!("{ex},{ey}"),
                    _ => "?".into(),
                };
                scope(format!("computer_use drag {} -> {to}", target()))
            }
            "type_text" => {
                let text = field_opt_str(args, "text").unwrap_or_default();
                scope(format!(
                    "computer_use type_text \"{}\"",
                    preview_text(text, 48)
                ))
            }
            "key_press" => scope(format!(
                "computer_use key_press {}",
                field_opt_str(args, "key").unwrap_or("?").trim()
            )),
            "scroll" => {
                let delta = args
                    .get("scroll_delta")
                    .and_then(Value::as_i64)
                    .unwrap_or(3);
                let dir = if delta >= 0 {
                    format!("down {delta}")
                } else {
                    format!("up {}", -delta)
                };
                scope(format!("computer_use scroll {dir}"))
            }
            "wait" => format!(
                "computer_use wait {} ms",
                args.get("wait_ms").and_then(Value::as_u64).unwrap_or(500)
            ),
            "focus_window" => format!(
                "computer_use focus_window {}",
                handle.unwrap_or("(no handle)")
            ),
            "screenshot" => scope("computer_use screenshot".to_string()),
            "inspect_tree" => scope("computer_use inspect_tree".to_string()),
            "launch_app" => {
                let app = field_opt_str(args, "app").unwrap_or("application");
                format!("computer_use launch_app {app}")
            }
            "launch_chrome" => {
                let guest = field_bool(args, "guest", false);
                let who = if guest {
                    "Guest".to_string()
                } else {
                    field_opt_str(args, "chrome_profile")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Default")
                        .to_string()
                };
                match field_opt_str(args, "url").map(str::trim) {
                    Some(url) if !url.is_empty() => {
                        format!("computer_use launch_chrome {who} -> {url}")
                    }
                    _ => format!("computer_use launch_chrome {who}"),
                }
            }
            "list_chrome_profiles" => "computer_use list_chrome_profiles".to_string(),
            "list_windows" => "computer_use list_windows".to_string(),
            "browser_tabs" => "computer_use browser_tabs".to_string(),
            "browser_navigate" => format!(
                "computer_use browser_navigate {}",
                field_opt_str(args, "url").unwrap_or("?")
            ),
            "browser_snapshot" => "computer_use browser_snapshot".to_string(),
            "browser_screenshot" => "computer_use browser_screenshot".to_string(),
            "browser_action" => {
                let sub = field_opt_str(args, "browser_do").unwrap_or("click");
                let tgt = if sub == "drag" {
                    let from = coords_of(args)
                        .map(|(x, y)| format!("{x},{y}"))
                        .unwrap_or_else(|| "?".into());
                    let to = match (
                        args.get("end_x").and_then(Value::as_i64),
                        args.get("end_y").and_then(Value::as_i64),
                    ) {
                        (Some(ex), Some(ey)) => format!("{ex},{ey}"),
                        _ => "?".into(),
                    };
                    format!("{from} -> {to}")
                } else if sub == "press" {
                    field_opt_str(args, "key")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .unwrap_or_default()
                } else if sub == "eval" {
                    field_opt_str(args, "text")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| format!("`{}`", preview_text(s, 40)))
                        .unwrap_or_default()
                } else {
                    args.get("element_index")
                        .and_then(Value::as_u64)
                        .map(|i| format!("#{i}"))
                        .or_else(|| {
                            field_opt_str(args, "selector")
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(|s| format!("`{}`", preview_text(s, 32)))
                        })
                        .or_else(|| coords_of(args).map(|(x, y)| format!("{x},{y}")))
                        .unwrap_or_default()
                };
                if tgt.is_empty() {
                    format!("computer_use browser_action {sub}")
                } else {
                    format!("computer_use browser_action {sub} {tgt}")
                }
            }
            other => format!("computer_use {other}"),
        }
    }

    fn run(&self, ctx: &mut ToolCtx<'_>, args: &Value) -> Result<Outcome> {
        let cfg = self.0.config.snapshot();
        if !cfg.flag("computer_use.enabled") {
            return Err(Error::Denied(
                "computer_use is disabled in rune.toml (`computer_use.enabled = false`). Set `computer_use.enabled = true` or remove the override to allow desktop automation.".into(),
            ));
        }
        let op = field_str(args, "operation")?.trim().to_ascii_lowercase();
        if needs_vision(&op, args) && !ctx.vision_capable {
            return Err(Error::invalid(
                "this computer_use call shows a screenshot, which needs a vision-capable model with `image` enabled in Settings -> Models -> Alt+C -> Modalities. Enable `image` modality, switch to a vision model, or drop `capture_after`.",
            ));
        }
        let humanize = cfg.flag("computer_use.humanize_cursor");
        if op == "batch" {
            return self.run_batch(&cfg, ctx, args, humanize);
        }
        let mut outcome = self.execute(&cfg, ctx, &op, args, humanize)?;
        if field_bool(args, "capture_after", false)
            && !matches!(op.as_str(), "screenshot" | "browser_screenshot")
        {
            outcome = self.attach_after(ctx, outcome, &op, args)?;
        }
        Ok(outcome)
    }
}

fn clamp_chars(s: &str, max: usize) -> String {
    let flat = s.replace(['\r', '\n'], " ");
    if flat.chars().count() <= max {
        flat
    } else {
        format!("{}...", flat.chars().take(max).collect::<String>())
    }
}

impl ComputerUse {
    fn bounded_outcome(
        &self,
        cfg: &crate::settings::configuration::Configuration,
        ctx: &ToolCtx<'_>,
        summary: String,
        content: String,
        detail: Value,
    ) -> Outcome {
        Outcome::process_output(
            summary,
            std::iter::once(Ok(content)),
            detail,
            cfg,
            "computer_use",
            "computer_use",
            ctx.results,
        )
    }

    fn run_batch(
        &self,
        cfg: &crate::settings::configuration::Configuration,
        ctx: &mut ToolCtx<'_>,
        args: &Value,
        humanize: bool,
    ) -> Result<Outcome> {
        let actions = args
            .get("actions")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::invalid("`batch` requires an `actions` array of steps"))?;
        if actions.is_empty() {
            return Err(Error::invalid("`batch` requires at least one action"));
        }
        if actions.len() > BATCH_LIMIT {
            return Err(Error::invalid(format!(
                "`batch` takes at most {BATCH_LIMIT} actions (got {})",
                actions.len()
            )));
        }
        let fallback_handle = field_opt_str(args, "window_handle");
        let fallback_tab = field_opt_str(args, "tab_id");
        let fallback_profile = field_opt_str(args, "chrome_profile");
        let mut steps: Vec<(String, Value)> = Vec::with_capacity(actions.len());
        let mut running_handle: Option<String> = fallback_handle
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let mut running_profile: Option<String> = fallback_profile
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let mut running_tab: Option<String> = fallback_tab
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        for action in actions {
            let step = batch_step_args(
                action,
                running_handle.as_deref(),
                running_tab.as_deref(),
                running_profile.as_deref(),
            )?;
            if let Some(h) = step
                .get("window_handle")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                running_handle = Some(h.to_string());
            }
            if let Some(p) = step
                .get("chrome_profile")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                running_profile = Some(p.to_string());
            }
            if let Some(t) = step
                .get("tab_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                running_tab = Some(t.to_string());
            }
            let op = step["operation"].as_str().unwrap_or_default().to_string();
            steps.push((op, step));
        }

        let mut done: Vec<String> = Vec::new();
        let mut step_records: Vec<Value> = Vec::with_capacity(steps.len());
        let mut failure: Option<(usize, String, String)> = None;
        let mut last_shot: Option<Outcome> = None;
        for (index, (op, step)) in steps.iter().enumerate() {
            match self.execute(cfg, ctx, op, step, humanize) {
                Ok(outcome) => {
                    let label = format!("{}. {}: {}", index + 1, op, outcome.summary);
                    done.push(label);
                    step_records.push(json!({
                        "operation": op,
                        "ok": true,
                        "summary": outcome.summary,
                    }));
                    if matches!(op.as_str(), "screenshot" | "browser_screenshot") {
                        last_shot = Some(outcome);
                    } else if !matches!(op.as_str(), "wait") {
                        // A mutating step ran after an earlier screenshot, so if
                        // `capture_after` is true we should capture fresh state at the end.
                        last_shot = None;
                    }
                }
                Err(error) => {
                    let err_msg = crate::net::redact::scrub(&error.to_string()).into_owned();
                    step_records.push(json!({
                        "operation": op,
                        "ok": false,
                        "error": err_msg,
                    }));
                    failure = Some((index, op.clone(), err_msg));
                    break;
                }
            }
        }

        let last_op = steps.last().map(|(op, _)| op.as_str()).unwrap_or("");
        let capture_wanted = field_bool(args, "capture_after", false)
            || matches!(last_op, "screenshot" | "browser_screenshot");
        let handle = running_handle;

        let detail = json!({
            "operation": "batch",
            "completed": done.len(),
            "steps": step_records,
            "failed_step": failure.as_ref().map(|(index, op, _)| json!({
                "index": index + 1,
                "operation": op,
            })),
            "window_handle": handle,
        });
        let mut outcome = match &failure {
            None => self.bounded_outcome(
                cfg,
                ctx,
                format!("batch: {} action(s) completed", done.len()),
                format!(
                    "Completed {} action(s) in order:\n{}",
                    done.len(),
                    done.join("\n")
                ),
                detail,
            ),
            Some((index, op, error)) => {
                let mut out = self.bounded_outcome(
                    cfg,
                    ctx,
                    format!("batch stopped at step {} ({op})", index + 1),
                    format!(
                        "Stopped at step {} (`{op}`): {error}\n\nCompleted before the failure ({}):\n{}",
                        index + 1,
                        done.len(),
                        if done.is_empty() {
                            "(none)".to_string()
                        } else {
                            done.join("\n")
                        }
                    ),
                    detail,
                );
                out.ok = false;
                out
            }
        };
        if outcome.ok {
            if let Some(shot) = last_shot {
                // Reuse the screenshot already captured by the trailing step instead
                // of snapping a redundant second screenshot.
                outcome = merge_shot_into_outcome(outcome, shot);
            } else if capture_wanted {
                let prefer_browser = steps.iter().any(|(op, _)| is_browser_op(op));
                let synth_op = if prefer_browser {
                    "browser_action"
                } else {
                    "click"
                };
                let mut synth_args = args.clone();
                if let Some(ref h) = handle {
                    synth_args["window_handle"] = json!(h);
                }
                if let Some(ref p) = running_profile {
                    synth_args["chrome_profile"] = json!(p);
                }
                if let Some(ref t) = running_tab {
                    synth_args["tab_id"] = json!(t);
                }
                outcome = self.attach_after(ctx, outcome, synth_op, &synth_args)?;
            }
        }
        Ok(outcome)
    }

    fn attach_after(
        &self,
        ctx: &mut ToolCtx<'_>,
        outcome: Outcome,
        op: &str,
        args: &Value,
    ) -> Result<Outcome> {
        let shot = if is_browser_op(op) {
            let port = match field_opt_u64(args, "debug_port") {
                Some(p) => Some(cu::validate_debug_port(p)?),
                None => None,
            };
            let tab_id = field_opt_str(args, "tab_id");
            let chrome_profile = field_opt_str(args, "chrome_profile");
            self.capture_browser(ctx, port, tab_id, chrome_profile)?
        } else {
            let handle = outcome
                .detail
                .as_ref()
                .and_then(|d| d.get("window_handle"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| field_opt_str(args, "window_handle").map(str::to_string));
            self.screenshot(ctx, handle.as_deref())?
        };
        Ok(merge_shot_into_outcome(outcome, shot))
    }

    fn screenshot(&self, ctx: &mut ToolCtx<'_>, handle: Option<&str>) -> Result<Outcome> {
        let dir = ctx.results.join("computer_use");
        std::fs::create_dir_all(&dir)?;
        let filename = format!("shot_{}.png", crate::store::now_ms());
        let path = dir.join(&filename);
        let capture = cu::capture_window_png(handle, &path)?;
        self.format_capture_outcome("screenshot", filename, path, capture)
    }

    fn capture_browser(
        &self,
        ctx: &mut ToolCtx<'_>,
        port: Option<u16>,
        tab_id: Option<&str>,
        chrome_profile: Option<&str>,
    ) -> Result<Outcome> {
        let dir = ctx.results.join("computer_use");
        std::fs::create_dir_all(&dir)?;
        let filename = format!("shot_{}.png", crate::store::now_ms());
        let path = dir.join(&filename);
        let capture = cu::cdp::browser_screenshot_for_profile(port, tab_id, chrome_profile, &path)?;
        self.format_capture_outcome("browser_screenshot", filename, path, capture)
    }

    fn format_capture_outcome(
        &self,
        op_name: &str,
        filename: String,
        path: std::path::PathBuf,
        capture: cu::Capture,
    ) -> Result<Outcome> {
        let bytes = std::fs::metadata(&path).map_or(0, |m| m.len());
        let attachment = crate::media::Attachment {
            name: filename,
            mime: "image/png".into(),
            path: path.display().to_string(),
            size: bytes,
            ..Default::default()
        };
        let mapping = format!(
            " Use pixel coordinates directly from this {}x{} image (Rune maps them automatically).",
            capture.width, capture.height
        );
        let target = capture
            .window_title
            .clone()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| "the desktop".to_string());
        let resolved_handle = capture.window_handle.clone();
        let mut outcome = Outcome::new(
            format!("captured {}x{} of {target}", capture.width, capture.height),
            format!(
                "Saved screenshot of {target} to {} ({}x{}, {bytes} bytes, handle `{}`, delivery `{}`).{mapping}",
                path.display(),
                capture.width,
                capture.height,
                resolved_handle.as_deref().unwrap_or("desktop"),
                capture.delivery,
            ),
        )
        .with_detail(json!({
            "operation": op_name,
            "width": capture.width,
            "height": capture.height,
            "original_width": capture.orig_width,
            "original_height": capture.orig_height,
            "scale": capture.scale,
            "window_title": capture.window_title,
            "window_handle": resolved_handle,
            "focus_changed": capture.focus_changed,
            "delivery": capture.delivery,
            "bytes": bytes,
            "path": path.display().to_string(),
        }));
        outcome.media.push(attachment);
        Ok(outcome)
    }

    fn execute(
        &self,
        cfg: &crate::settings::configuration::Configuration,
        ctx: &mut ToolCtx<'_>,
        op: &str,
        args: &Value,
        humanize: bool,
    ) -> Result<Outcome> {
        let wh = field_opt_str(args, "window_handle")
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let cdp_port = match field_opt_u64(args, "debug_port") {
            Some(p) => Some(cu::validate_debug_port(p)?),
            None => None,
        };
        let tab_id = field_opt_str(args, "tab_id")
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let chrome_profile = field_opt_str(args, "chrome_profile")
            .map(str::trim)
            .filter(|s| !s.is_empty());

        match op {
            "status" => {
                let mut status = cu::capabilities_status();
                if !ctx.vision_capable {
                    status.notes.push(
                        "Active model does NOT have `image` modality enabled: use `browser_snapshot`, `browser_action`, `inspect_tree`, and `target_element` without `screenshot`, `browser_screenshot`, or `capture_after`."
                            .into(),
                    );
                }
                let mut payload = serde_json::to_value(&status)?;
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("vision_modality_enabled".into(), json!(ctx.vision_capable));
                }
                let mut lines = vec![
                    format!("os: {} | backend: {}", status.os, status.backend),
                    format!(
                        "display_available: {} | window_listing: {} | screenshot: {} | vision_modality_enabled: {}",
                        status.display_available,
                        status.window_listing,
                        status.screenshot,
                        ctx.vision_capable
                    ),
                    format!(
                        "accessibility: {} | raw_input: {} ({}) | browser_cdp: {}",
                        status.accessibility,
                        status.raw_input,
                        status.raw_input_driver,
                        status.browser_cdp
                    ),
                ];
                if let Some(ref cb) = status.chrome_binary {
                    lines.push(format!("primary_browser: {cb}"));
                }
                if let Some(p) = status.active_cdp_port {
                    lines.push(format!("active_cdp_port: {p}"));
                }
                for n in &status.notes {
                    lines.push(format!("- {n}"));
                }
                Ok(self.bounded_outcome(
                    cfg,
                    ctx,
                    format!(
                        "{} on {} (CDP={}, a11y={}, raw={})",
                        status.backend,
                        status.os,
                        status.browser_cdp,
                        status.accessibility,
                        status.raw_input_driver
                    ),
                    lines.join("\n"),
                    payload,
                ))
            }
            "list_apps" => {
                let query = field_opt_str(args, "app")
                    .or_else(|| field_opt_str(args, "text"))
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let apps = cu::list_installed_apps(query);
                let mut lines = Vec::with_capacity(apps.len() + 1);
                lines.push(format!(
                    "Installed applications ({}{}):",
                    apps.len(),
                    query.map(|q| format!(", filter `{q}`")).unwrap_or_default()
                ));
                for a in &apps {
                    if a.categories.is_empty() {
                        lines.push(format!("- {} | cmd `{}`", a.name, a.command));
                    } else {
                        let cats: Vec<&str> =
                            a.categories.iter().map(String::as_str).take(3).collect();
                        lines.push(format!(
                            "- {} | cmd `{}` [{}]",
                            a.name,
                            a.command,
                            cats.join(", ")
                        ));
                    }
                }
                let payload = json!({
                    "query": query,
                    "count": apps.len(),
                    "apps": apps,
                });
                Ok(self.bounded_outcome(
                    cfg,
                    ctx,
                    format!("{} installed app(s)", apps.len()),
                    lines.join("\n"),
                    payload,
                ))
            }
            "list_windows" => {
                let backend = cu::display_backend();
                let mut windows = cu::list_windows()?;
                let total_windows = windows.len();
                const MAX_WINDOWS_LISTED: usize = 80;
                windows.truncate(MAX_WINDOWS_LISTED);
                let mut lines = Vec::with_capacity(windows.len() + 2);
                lines.push(format!(
                    "Open windows on {} (showing {} of {}):",
                    backend.as_str(),
                    windows.len(),
                    total_windows
                ));
                for w in &windows {
                    let act = if w.active { " [active]" } else { "" };
                    let pid_part = w.pid.map(|p| format!(" pid:{p}")).unwrap_or_default();
                    lines.push(format!(
                        "- handle `{}`{} | app `{}` | title `{}` | {}x{} @ ({},{}){}",
                        w.handle,
                        act,
                        clamp_chars(&w.app, 48),
                        clamp_chars(&w.title, 96),
                        w.width,
                        w.height,
                        w.x,
                        w.y,
                        pid_part
                    ));
                }
                let payload = json!({
                    "backend": backend.as_str(),
                    "total": total_windows,
                    "windows": windows,
                });
                Ok(self.bounded_outcome(
                    cfg,
                    ctx,
                    format!("{} window(s) on {}", windows.len(), backend.as_str()),
                    lines.join("\n"),
                    payload,
                ))
            }
            "inspect_tree" => {
                let mut elements = cu::inspect_tree(wh)?;
                for el in &mut elements {
                    el.name = clamp_chars(&el.name, 120);
                    if let Some(ref v) = el.value {
                        el.value = Some(clamp_chars(v, 120));
                    }
                }
                let mut lines = Vec::with_capacity(elements.len() + 1);
                lines.push(format!(
                    "Accessibility elements in `{}` ({}):",
                    wh.unwrap_or("active window"),
                    elements.len()
                ));
                for el in &elements {
                    let val_part = el
                        .value
                        .as_deref()
                        .map(|v| format!(" val=\"{v}\""))
                        .unwrap_or_default();
                    let act_part = if el.actions.is_empty() {
                        String::new()
                    } else {
                        format!(" actions=[{}]", el.actions.join(","))
                    };
                    let ed_part = if el.editable { " editable" } else { "" };
                    lines.push(format!(
                        "- [{}] \"{}\" @({},{} {}x{}){}{}{}",
                        el.role,
                        el.name,
                        el.x,
                        el.y,
                        el.width,
                        el.height,
                        ed_part,
                        val_part,
                        act_part
                    ));
                }
                let payload = json!({
                    "window_handle": wh,
                    "elements": elements,
                });
                Ok(self.bounded_outcome(
                    cfg,
                    ctx,
                    format!("{} UI element(s)", elements.len()),
                    lines.join("\n"),
                    payload,
                ))
            }
            "screenshot" => self.screenshot(ctx, wh),
            "focus_window" => {
                let handle = wh.ok_or_else(|| {
                    Error::invalid("`focus_window` needs the `window_handle` to bring forward")
                })?;
                let win = cu::focus_window(handle)?;
                Ok(Outcome::new(
                    format!("focused {}", win.title),
                    format!(
                        "Focused window `{}` ({}), {}x{} at {},{}.",
                        win.title, win.handle, win.width, win.height, win.x, win.y
                    ),
                )
                .with_detail(json!({
                    "operation": "focus_window",
                    "window_handle": win.handle,
                    "title": win.title,
                    "app": win.app,
                    "delivery": "live_foreground",
                })))
            }
            "wait" => {
                let ms = args
                    .get("wait_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(500)
                    .min(60000);
                std::thread::sleep(std::time::Duration::from_millis(ms));
                Ok(Outcome::new(
                    format!("waited {ms} ms"),
                    format!("Waited {ms} ms."),
                ))
            }
            "click" | "double_click" | "right_click" | "middle_click" | "move" => {
                // Action Ladder Rung 1: True background accessibility invoke when
                // `operation == "click"` and `target_element` + `window_handle` are provided.
                if op == "click" && coords_of(args).is_none() {
                    if let Some(target) = field_opt_str(args, "target_element")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let handle = wh.ok_or_else(|| {
                            Error::invalid(format!(
                                "`target_element` needs a `window_handle` so `{target}` is looked for in the right window; pass it from `list_windows` or use `x`/`y`"
                            ))
                        })?;
                        if let Ok(cu::A11yActionResult::Confirmed {
                            element,
                            action,
                            verified,
                        }) = cu::a11y_click(handle, target)
                        {
                            let (cx, cy) = element.center();
                            return Ok(Outcome::new(
                                format!("clicked `{}` via accessibility ({action})", element.name),
                                format!(
                                    "Invoked `{}` ({}) in window `{handle}` via background accessibility (`{action}`, center ({cx}, {cy}), 0% cursor/focus interruption).",
                                    element.name, element.role
                                ),
                            )
                            .with_detail(json!({
                                "operation": "click",
                                "target_element": element.name,
                                "role": element.role,
                                "action": action,
                                "x": cx,
                                "y": cy,
                                "window_handle": handle,
                                "delivery": "accessibility_background",
                                "verified": verified,
                            })));
                        }
                    }
                }

                // Action Ladder Rung 2: Live foreground pointer action.
                let (tx, ty) = resolve_coords(wh, args)?;
                if op == "move" {
                    cu::pointer_move_in(
                        wh,
                        (tx.saturating_sub(30), ty.saturating_sub(20)),
                        (tx, ty),
                        humanize,
                    )?;
                    Ok(Outcome::new(
                        format!("moved cursor to ({tx}, {ty})"),
                        format!("Moved cursor to ({tx}, {ty})."),
                    )
                    .with_detail(json!({
                        "operation": "move",
                        "x": tx,
                        "y": ty,
                        "window_handle": wh,
                        "delivery": "live_foreground",
                    })))
                } else {
                    let button = match op {
                        "right_click" => "right",
                        "middle_click" => "middle",
                        _ => "left",
                    };
                    let dbl = op == "double_click";
                    cu::pointer_click_in(wh, tx, ty, button, dbl, humanize)?;
                    Ok(Outcome::new(
                        format!("{op} at ({tx}, {ty})"),
                        format!("Performed {op} at ({tx}, {ty}) (delivery `live_foreground`)."),
                    )
                    .with_detail(json!({
                        "operation": op,
                        "x": tx,
                        "y": ty,
                        "window_handle": wh,
                        "delivery": "live_foreground",
                    })))
                }
            }
            "drag" => {
                let (sx, sy) = resolve_coords(wh, args)?;
                let ex_raw = args
                    .get("end_x")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| Error::invalid("`drag` requires `end_x` and `end_y`"))?;
                let ey_raw = args
                    .get("end_y")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| Error::invalid("`drag` requires `end_x` and `end_y`"))?;
                let (ex, ey) = cu::map_image_point(wh, ex_raw as i32, ey_raw as i32);
                cu::pointer_drag_in(wh, (sx, sy), (ex, ey), "left", humanize)?;
                Ok(Outcome::new(
                    format!("dragged ({sx}, {sy}) -> ({ex}, {ey})"),
                    format!("Dragged pointer from ({sx}, {sy}) to ({ex}, {ey})."),
                )
                .with_detail(json!({
                    "operation": "drag",
                    "x": sx,
                    "y": sy,
                    "end_x": ex,
                    "end_y": ey,
                    "window_handle": wh,
                    "delivery": "live_foreground",
                })))
            }
            "scroll" => {
                let delta = args
                    .get("scroll_delta")
                    .and_then(Value::as_i64)
                    .unwrap_or(3) as i32;
                cu::pointer_scroll_in(wh, delta)?;
                Ok(Outcome::new(
                    format!("scrolled {delta}"),
                    format!("Scrolled by {delta} notch(es)."),
                )
                .with_detail(json!({
                    "operation": "scroll",
                    "scroll_delta": delta,
                    "window_handle": wh,
                    "delivery": "live_foreground",
                })))
            }
            "type_text" => {
                let text = field_str(args, "text")?;
                // Action Ladder Rung 1: Background accessibility text write when
                // `target_element` and `window_handle` are provided.
                if let (Some(handle), Some(target)) = (
                    wh,
                    field_opt_str(args, "target_element")
                        .map(str::trim)
                        .filter(|s| !s.is_empty()),
                ) {
                    match cu::a11y_set_text(handle, target, text) {
                        Ok(cu::A11yActionResult::Confirmed {
                            element,
                            action,
                            verified,
                        }) => {
                            return Ok(Outcome::new(
                                format!("set text on `{}` via accessibility", element.name),
                                format!(
                                    "Set {} character(s) on `{}` in `{handle}` via background accessibility (`{action}`, verified={verified}, 0% cursor/focus interruption).",
                                    text.chars().count(),
                                    element.name
                                ),
                            )
                            .with_detail(json!({
                                "operation": "type_text",
                                "characters": text.chars().count(),
                                "target_element": element.name,
                                "window_handle": handle,
                                "delivery": "accessibility_background",
                                "verified": verified,
                            })));
                        }
                        Ok(cu::A11yActionResult::FallbackNeeded {
                            element: Some(el), ..
                        }) if el.width > 0 && el.height > 0 => {
                            let (cx, cy) = el.center();
                            let _ =
                                cu::pointer_click_in(Some(handle), cx, cy, "left", false, humanize);
                        }
                        _ => {}
                    }
                } else if let Some((x, y)) = coords_of(args) {
                    let (tx, ty) = cu::map_image_point(wh, x as i32, y as i32);
                    let _ = cu::pointer_click_in(wh, tx, ty, "left", false, humanize);
                }

                // Action Ladder Rung 2: Live foreground typing.
                cu::type_text_in(wh, text)?;
                Ok(Outcome::new(
                    "typed text",
                    format!(
                        "Typed {} character(s) (delivery `live_foreground`).",
                        text.chars().count()
                    ),
                )
                .with_detail(json!({
                    "operation": "type_text",
                    "characters": text.chars().count(),
                    "window_handle": wh,
                    "delivery": "live_foreground",
                })))
            }
            "key_press" => {
                let key = field_str(args, "key")?;
                cu::key_press_in(wh, key)?;
                Ok(
                    Outcome::new(format!("pressed {key}"), format!("Sent key `{key}`."))
                        .with_detail(json!({
                            "operation": "key_press",
                            "key": key,
                            "window_handle": wh,
                            "delivery": "live_foreground",
                        })),
                )
            }
            "launch_app" => {
                let app = field_str(args, "app")?;
                let extra_args: Vec<String> = args
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
                let mut report = cu::launch_app(app, &extra_args)?;
                if !ctx.vision_capable {
                    report.message.push_str(
                        " (Image modality is off on this model; use `inspect_tree` + `target_element` instead of `screenshot`.)",
                    );
                }
                Ok(self.bounded_outcome(
                    cfg,
                    ctx,
                    format!("launched {app}"),
                    report.message,
                    json!({
                        "operation": "launch_app",
                        "app": app,
                        "resolved": report.resolved,
                        "pid": report.pid,
                        "window_handle": report.window_handle,
                        "window_title": report.window_title,
                        "workspace": report.workspace,
                    }),
                ))
            }
            "list_chrome_profiles" => {
                let profiles = cu::list_chrome_profiles();
                let mut lines = Vec::with_capacity(profiles.len() + 1);
                lines.push(format!("Browser profiles ({}):", profiles.len()));
                for p in &profiles {
                    let email_str = p
                        .email
                        .as_deref()
                        .map(|e| format!(" <{e}>"))
                        .unwrap_or_default();
                    lines.push(format!(
                        "- [{} | {}] \"{}\"{} (live_attach_ready={})",
                        p.browser, p.directory, p.name, email_str, p.live_attach_ready
                    ));
                }
                let payload = json!({ "profiles": profiles });
                Ok(self.bounded_outcome(
                    cfg,
                    ctx,
                    format!("{} browser profile(s)", profiles.len()),
                    lines.join("\n"),
                    payload,
                ))
            }
            "launch_chrome" => {
                let browser_hint = field_opt_str(args, "app");
                let profile = field_opt_str(args, "chrome_profile");
                let guest = field_bool(args, "guest", false);
                let url = field_opt_str(args, "url");
                let headless = field_bool(args, "headless", false);
                let mut report = cu::launch_chrome_with_browser(
                    browser_hint,
                    profile,
                    guest,
                    url,
                    cdp_port,
                    headless,
                )?;
                if !ctx.vision_capable {
                    report.message.push_str(
                        " (Image modality is off on this model; use `browser_snapshot` + `browser_action` instead of `browser_screenshot`.)",
                    );
                }
                Ok(self.bounded_outcome(
                    cfg,
                    ctx,
                    "launched browser (CDP)".into(),
                    report.message,
                    json!({
                        "operation": "launch_chrome",
                        "app": browser_hint,
                        "guest": guest,
                        "headless": headless,
                        "chrome_profile": profile,
                        "url": url,
                        "debug_port": report.cdp_port,
                        "tab_id": report.tab_id,
                        "pid": report.pid,
                        "window_handle": report.window_handle,
                        "window_title": report.window_title,
                        "workspace": report.workspace,
                        "delivery": "cdp_background",
                    }),
                ))
            }
            "browser_tabs" => {
                let mut tabs = cu::cdp::browser_tabs_for_profile(cdp_port, chrome_profile)?;
                for t in &mut tabs {
                    t.title = clamp_chars(&t.title, 140);
                    t.url = clamp_chars(&t.url, 260);
                }
                let active_port =
                    cdp_port.or_else(|| cu::cdp::active_cdp_port_for_profile(chrome_profile));
                let mut lines = Vec::with_capacity(tabs.len() + 1);
                lines.push(format!(
                    "Open browser tabs on CDP port {:?} ({}):",
                    active_port,
                    tabs.len()
                ));
                for t in &tabs {
                    lines.push(format!("- tab `{}` | \"{}\" | {}", t.id, t.title, t.url));
                }
                let payload = json!({
                    "cdp_port": active_port,
                    "chrome_profile": chrome_profile,
                    "tabs": tabs,
                });
                Ok(self.bounded_outcome(
                    cfg,
                    ctx,
                    format!("{} browser tab(s)", tabs.len()),
                    lines.join("\n"),
                    payload,
                ))
            }
            "browser_navigate" => {
                let url = field_str(args, "url")?;
                let report =
                    cu::cdp::browser_navigate_for_profile(cdp_port, tab_id, chrome_profile, url)?;
                let payload = serde_json::to_value(&report)?;
                Ok(self.bounded_outcome(
                    cfg,
                    ctx,
                    format!("navigated to {}", clamp_chars(&report.url, 80)),
                    report.summary,
                    payload,
                ))
            }
            "browser_snapshot" => {
                let snap = cu::cdp::browser_snapshot_for_profile(cdp_port, tab_id, chrome_profile)?;
                let mut lines = Vec::with_capacity(snap.elements.len() + 6);
                lines.push(format!(
                    "Page: \"{}\" ({}) | tab `{}` | viewport {}x{} | scroll ({},{})/{}",
                    clamp_chars(&snap.title, 120),
                    clamp_chars(&snap.url, 240),
                    snap.tab_id,
                    snap.viewport_width,
                    snap.viewport_height,
                    snap.scroll_x,
                    snap.scroll_y,
                    snap.scroll_height
                ));
                lines.push(format!("Interactive elements ({}):", snap.elements.len()));
                for el in &snap.elements {
                    let mut tags = el.tag.clone();
                    if !el.input_type.is_empty() {
                        tags.push_str(&format!(" type=\"{}\"", el.input_type));
                    }
                    if !el.role.is_empty() {
                        tags.push_str(&format!(" role=\"{}\"", el.role));
                    }
                    let val_part = if el.value.is_empty() {
                        String::new()
                    } else {
                        format!(" val=\"{}\"", clamp_chars(&el.value, 80))
                    };
                    let state_part = match (el.disabled, el.checked) {
                        (true, true) => " [disabled,checked]",
                        (true, false) => " [disabled]",
                        (false, true) => " [checked]",
                        (false, false) => "",
                    };
                    lines.push(format!(
                        "  #{} <{}> \"{}\"{}{} sel=`{}` @({},{} {}x{})",
                        el.index,
                        tags,
                        clamp_chars(&el.name, 100),
                        val_part,
                        state_part,
                        clamp_chars(&el.selector, 64),
                        el.x,
                        el.y,
                        el.width,
                        el.height
                    ));
                }
                if !snap.text_excerpt.trim().is_empty() {
                    lines.push(format!("Visible text excerpt:\n{}", snap.text_excerpt));
                }
                let summary_label = format!(
                    "{} interactive element(s) on `{}`",
                    snap.elements.len(),
                    if snap.title.is_empty() {
                        clamp_chars(&snap.url, 60)
                    } else {
                        clamp_chars(&snap.title, 60)
                    }
                );
                let payload = serde_json::to_value(&snap)?;
                Ok(self.bounded_outcome(cfg, ctx, summary_label, lines.join("\n"), payload))
            }
            "browser_action" => {
                let sub = field_opt_str(args, "browser_do").unwrap_or("click");
                let element_index = args
                    .get("element_index")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                let selector = field_opt_str(args, "selector")
                    .or_else(|| field_opt_str(args, "target_element"));
                let text = field_opt_str(args, "text");
                let key = field_opt_str(args, "key");
                let coords = coords_of(args).map(|(x, y)| (x as i32, y as i32));
                let end_coords = match (
                    args.get("end_x").and_then(Value::as_i64),
                    args.get("end_y").and_then(Value::as_i64),
                ) {
                    (Some(ex), Some(ey)) => Some((ex as i32, ey as i32)),
                    _ => None,
                };
                let scroll_delta = args
                    .get("scroll_delta")
                    .and_then(Value::as_i64)
                    .map(|d| d as i32);
                let report = cu::cdp::browser_action_for_profile(
                    cdp_port,
                    tab_id,
                    chrome_profile,
                    sub,
                    element_index,
                    selector,
                    text,
                    key,
                    coords,
                    end_coords,
                    scroll_delta,
                )?;
                let payload = serde_json::to_value(&report)?;
                let concise = match report.action.as_str() {
                    "drag" => match (coords, end_coords) {
                        (Some((sx, sy)), Some((ex, ey))) => {
                            format!("drag ({sx},{sy}) -> ({ex},{ey})")
                        }
                        _ => "drag".into(),
                    },
                    "click" | "double_click" | "right_click" | "move" => {
                        if let Some(i) = element_index {
                            format!("{} #{i}", report.action)
                        } else if let Some(s) = selector.map(str::trim).filter(|s| !s.is_empty()) {
                            format!("{} `{}`", report.action, preview_text(s, 24))
                        } else if let Some((x, y)) = coords {
                            format!("{} ({x},{y})", report.action)
                        } else {
                            report.action.clone()
                        }
                    }
                    "press" => format!("press {}", key.or(text).unwrap_or("")),
                    "fill" | "type" => {
                        let chars = text.map_or(0, |t| t.chars().count());
                        format!("{} ({chars} chars)", report.action)
                    }
                    "scroll" => format!("scroll {}", scroll_delta.unwrap_or(3)),
                    _ => format!("browser {}", report.action),
                };
                Ok(self.bounded_outcome(cfg, ctx, concise, report.summary, payload))
            }
            "browser_screenshot" => self.capture_browser(ctx, cdp_port, tab_id, chrome_profile),
            other => Err(Error::invalid(format!(
                "unknown computer_use operation `{other}`"
            ))),
        }
    }
}

fn merge_shot_into_outcome(mut outcome: Outcome, shot: Outcome) -> Outcome {
    outcome.media.extend(shot.media);
    if let Some(detail) = shot.detail {
        let mut merged = match outcome.detail.take() {
            Some(Value::Object(existing)) => existing,
            _ => serde_json::Map::new(),
        };
        if let Value::Object(shot_map) = detail {
            for (key, value) in shot_map {
                merged.insert(format!("screenshot_{key}"), value);
            }
        }
        outcome.detail = Some(Value::Object(merged));
    }
    outcome.content = format!("{}\n\n{}", outcome.content, shot.content);
    outcome
}

fn batch_step_args(
    action: &Value,
    fallback_handle: Option<&str>,
    fallback_tab: Option<&str>,
    fallback_profile: Option<&str>,
) -> Result<Value> {
    let object = action.as_object().ok_or_else(|| {
        Error::invalid("each `actions` entry must be an object with an `operation`")
    })?;
    let raw = object
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if raw.is_empty() {
        return Err(Error::invalid(
            "each `actions` entry needs an `operation` such as `click`, `type_text`, or `browser_action`",
        ));
    }
    if !BATCH_OPS.contains(&raw.as_str()) {
        return Err(Error::invalid(format!(
            "`batch` cannot run `{raw}`; a batch may run {}",
            BATCH_OPS.join(", ")
        )));
    }
    let mut step = object.clone();
    let inherited_handle = step
        .get("window_handle")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none();
    if inherited_handle {
        if let Some(handle) = fallback_handle.map(str::trim).filter(|s| !s.is_empty()) {
            step.insert("window_handle".into(), json!(handle));
        }
    }
    let inherited_tab = step
        .get("tab_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none();
    if inherited_tab {
        if let Some(tab) = fallback_tab.map(str::trim).filter(|s| !s.is_empty()) {
            step.insert("tab_id".into(), json!(tab));
        }
    }
    let inherited_profile = step
        .get("chrome_profile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none();
    if inherited_profile {
        if let Some(prof) = fallback_profile.map(str::trim).filter(|s| !s.is_empty()) {
            step.insert("chrome_profile".into(), json!(prof));
        }
    }
    step.insert("operation".into(), json!(raw));
    Ok(Value::Object(step))
}

fn resolve_coords(wh: Option<&str>, args: &Value) -> Result<(i32, i32)> {
    if let Some(target) = field_opt_str(args, "target_element")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let handle = wh.ok_or_else(|| {
            Error::invalid(format!(
                "`target_element` needs a `window_handle` so `{target}` is looked for in the right window; pass it from `list_windows` or use `x`/`y`"
            ))
        })?;
        let elements: Vec<_> = cu::inspect_tree(Some(handle))?
            .into_iter()
            .filter(|e| {
                e.x > -10_000
                    && e.y > -10_000
                    && e.x < 100_000
                    && e.y < 100_000
                    && e.width > 0
                    && e.height > 0
            })
            .collect();
        let q = target.to_ascii_lowercase();
        if let Some(el) = elements
            .iter()
            .find(|e| e.name.to_ascii_lowercase() == q)
            .or_else(|| {
                elements
                    .iter()
                    .find(|e| e.name.to_ascii_lowercase().contains(&q))
            })
        {
            return Ok(el.center());
        }
        let names: Vec<String> = elements
            .iter()
            .filter(|e| !e.name.trim().is_empty())
            .map(|e| e.name.clone())
            .take(12)
            .collect();
        return Err(Error::NotFound(format!(
            "accessibility element `{target}` not found in `{handle}`. Visible elements: {}. Take a screenshot or use x/y coordinates.",
            if names.is_empty() {
                "(none reported)".to_string()
            } else {
                names.join(", ")
            }
        )));
    }
    let (x, y) = coords_of(args).ok_or_else(|| {
        Error::invalid(
            "provide either `target_element` (with `window_handle`) or `x` and `y` coordinates",
        )
    })?;
    Ok(cu::map_image_point(wh, x as i32, y as i32))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool() -> ComputerUse {
        ComputerUse(std::sync::Arc::new(crate::limits::Limits::default()))
    }

    #[test]
    fn computer_use_declaration_is_os_neutral_and_starts_enabled_in_config() {
        let cfg = crate::settings::configuration::Configuration::default();
        assert!(cfg.flag("computer_use.enabled"));
        assert!(cfg.flag("computer_use.humanize_cursor"));

        let decl = tool().declaration();
        let schema_str = serde_json::to_string(&decl).unwrap();
        for forbidden in [
            "Linux",
            "Windows",
            "macOS",
            "root ",
            "sudo",
            "isolated_workspace",
        ] {
            assert!(!schema_str.contains(forbidden), "{forbidden}");
        }
        assert!(
            schema_str.len() < 8500,
            "computer_use schema must stay lean to minimize per-turn token tax (got {} bytes)",
            schema_str.len()
        );
        for bdo in [
            "drag",
            "move",
            "double_click",
            "right_click",
            "close_browser",
        ] {
            tool()
                .validate(&json!({
                    "action": "test browser op",
                    "operation": "browser_action",
                    "browser_do": bdo
                }))
                .unwrap_or_else(|e| panic!("browser_do `{bdo}` failed validation: {e}"));
        }
    }

    #[test]
    fn action_stays_the_first_declared_field() {
        let decl = tool().declaration();
        let keys: Vec<String> = decl.parameters["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(keys.first().map(String::as_str), Some("action"));
    }

    #[test]
    fn every_declared_operation_validates_and_batches_carry_their_steps() {
        let tool = tool();
        for op in [
            "status",
            "list_apps",
            "list_windows",
            "inspect_tree",
            "screenshot",
            "focus_window",
            "click",
            "double_click",
            "right_click",
            "middle_click",
            "drag",
            "move",
            "scroll",
            "type_text",
            "key_press",
            "wait",
            "batch",
            "launch_app",
            "list_chrome_profiles",
            "launch_chrome",
            "browser_tabs",
            "browser_navigate",
            "browser_snapshot",
            "browser_action",
            "browser_screenshot",
        ] {
            tool.validate(&json!({"action": "run", "operation": op}))
                .unwrap_or_else(|e| panic!("{op}: {e}"));
        }
        tool.validate(&json!({
            "action": "run",
            "operation": "batch",
            "window_handle": "123",
            "capture_after": true,
            "actions": [
                {"operation": "click", "x": 10, "y": 20},
                {"operation": "type_text", "text": "hello"},
                {"operation": "browser_action", "browser_do": "fill", "element_index": 1, "text": "search"},
                {"operation": "wait", "wait_ms": 100},
                {"operation": "screenshot"}
            ]
        }))
        .unwrap();
        assert!(tool
            .validate(&json!({
                "action": "run",
                "operation": "batch",
                "actions": [{"operation": "click", "colour": "red"}]
            }))
            .is_err());
    }

    #[test]
    fn vision_is_required_only_where_a_screenshot_is_returned() {
        for op in [
            "status",
            "list_apps",
            "list_windows",
            "launch_app",
            "launch_chrome",
            "list_chrome_profiles",
            "browser_tabs",
            "browser_navigate",
            "browser_snapshot",
            "browser_action",
            "focus_window",
            "type_text",
            "key_press",
            "scroll",
            "click",
            "wait",
        ] {
            assert!(
                !needs_vision(op, &json!({"operation": op})),
                "{op} must not need a vision model"
            );
        }
        assert!(needs_vision(
            "screenshot",
            &json!({"operation": "screenshot"})
        ));
        assert!(needs_vision(
            "browser_screenshot",
            &json!({"operation": "browser_screenshot"})
        ));
        assert!(needs_vision(
            "click",
            &json!({"operation": "click", "capture_after": true})
        ));
        assert!(needs_vision(
            "batch",
            &json!({"operation": "batch", "capture_after": true})
        ));
        assert!(!needs_vision(
            "batch",
            &json!({"operation": "batch", "actions": [{"operation": "click"}]})
        ));
        assert!(needs_vision(
            "batch",
            &json!({"operation": "batch", "actions": [{"operation": "screenshot"}]})
        ));
        assert!(needs_vision(
            "batch",
            &json!({"operation": "batch", "actions": [{"operation": "browser_screenshot"}]})
        ));
    }

    #[test]
    fn batch_steps_inherit_the_call_handle_and_refuse_foreign_operations() {
        let step = batch_step_args(
            &json!({"operation": " Click ", "x": 4, "y": 5}),
            Some("0x400001"),
            Some("tab-9"),
            Some("rune-acct-a"),
        )
        .unwrap();
        assert_eq!(step["operation"], json!("click"));
        assert_eq!(step["window_handle"], json!("0x400001"));
        assert_eq!(step["tab_id"], json!("tab-9"));
        assert_eq!(step["chrome_profile"], json!("rune-acct-a"));

        let own = batch_step_args(
            &json!({"operation": "type_text", "text": "hi", "window_handle": "own", "chrome_profile": "rune-acct-b"}),
            Some("0x400001"),
            None,
            Some("rune-acct-a"),
        )
        .unwrap();
        assert_eq!(own["window_handle"], json!("own"));
        assert_eq!(own["chrome_profile"], json!("rune-acct-b"));

        assert!(batch_step_args(&json!({"operation": "launch_app"}), None, None, None).is_err());
        assert!(batch_step_args(&json!({"x": 1}), None, None, None).is_err());
        assert!(batch_step_args(&json!("click"), None, None, None).is_err());
    }

    #[test]
    fn permission_metadata_distinguishes_read_only_and_mutating_calls() {
        let tool = tool();
        assert!(
            tool.mutates(),
            "trait mutates stays true for read_only registry exclusion"
        );
        for op in [
            "status",
            "list_apps",
            "list_windows",
            "list_chrome_profiles",
            "inspect_tree",
            "browser_tabs",
            "browser_snapshot",
            "browser_screenshot",
            "screenshot",
        ] {
            let args = json!({"action": "read", "operation": op});
            assert!(!tool.mutates_call(&args), "{op} must be read-only");
            assert!(tool.external(&args), "{op} must be external");
            assert_eq!(tool.risk(&args), Risk::Normal);
            assert_eq!(tool.grant_key(&args), "computer_use:read");
        }
        for op in [
            "click",
            "double_click",
            "right_click",
            "middle_click",
            "drag",
            "move",
            "scroll",
            "type_text",
            "key_press",
            "wait",
            "launch_app",
            "launch_chrome",
            "focus_window",
            "browser_navigate",
            "browser_action",
        ] {
            let args = json!({"action": "act", "operation": op});
            assert!(tool.mutates_call(&args), "{op} must mutate");
            assert!(tool.external(&args), "{op} must be external");
            assert_eq!(tool.risk(&args), Risk::Normal);
            assert_eq!(tool.grant_key(&args), "computer_use:action");
        }
        let ro_batch = json!({
            "action": "ro batch",
            "operation": "batch",
            "actions": [{"operation": "browser_snapshot"}, {"operation": "browser_screenshot"}]
        });
        assert!(!tool.mutates_call(&ro_batch));
        assert_eq!(tool.grant_key(&ro_batch), "computer_use:read");

        let mixed_batch = json!({
            "action": "mixed batch",
            "operation": "batch",
            "actions": [{"operation": "browser_snapshot"}, {"operation": "click"}]
        });
        assert!(tool.mutates_call(&mixed_batch));
        assert_eq!(tool.grant_key(&mixed_batch), "computer_use:action");
    }

    #[test]
    fn debug_port_outside_the_bindable_range_is_refused_not_truncated() {
        assert_eq!(cu::validate_debug_port(9222).unwrap(), 9222);
        assert_eq!(cu::validate_debug_port(1024).unwrap(), 1024);
        assert_eq!(cu::validate_debug_port(65535).unwrap(), 65535);
        for bad in [0, 80, 1023, 65536, 70000, u64::MAX] {
            assert!(
                cu::validate_debug_port(bad).is_err(),
                "{bad} must not become a u16"
            );
        }
    }

    #[test]
    fn preview_names_what_the_action_will_do() {
        let tool = tool();
        let click = tool.preview(&json!({
            "operation": "click",
            "window_handle": "42",
            "target_element": "Sign in"
        }));
        assert!(click.contains("click"), "{click}");
        assert!(click.contains("Sign in"), "{click}");
        assert!(click.contains("42"), "{click}");

        let coords = tool.preview(&json!({"operation": "double_click", "x": 12, "y": 340}));
        assert!(coords.contains("12,340"), "{coords}");

        let typed = tool.preview(&json!({"operation": "type_text", "text": "hello world"}));
        assert!(typed.contains("hello world"), "{typed}");

        let long = tool.preview(&json!({
            "operation": "type_text",
            "text": "x".repeat(400)
        }));
        assert!(long.contains("400 chars"), "{long}");
        assert!(long.len() < 160, "permission cards stay one line: {long}");

        let keys = tool.preview(&json!({"operation": "key_press", "key": "ctrl+l"}));
        assert!(keys.contains("ctrl+l"), "{keys}");

        let scroll = tool.preview(&json!({"operation": "scroll", "scroll_delta": -4}));
        assert!(scroll.contains("up 4"), "{scroll}");

        let batch = tool.preview(&json!({
            "operation": "batch",
            "actions": [
                {"operation": "click"},
                {"operation": "type_text"},
                {"operation": "key_press"},
                {"operation": "wait"}
            ]
        }));
        assert!(batch.contains("batch (4 actions)"), "{batch}");
        assert!(batch.contains("click"), "{batch}");

        let chrome = tool.preview(&json!({
            "operation": "launch_chrome",
            "url": "https://example.com"
        }));
        assert!(chrome.contains("https://example.com"), "{chrome}");

        let app = tool.preview(&json!({"operation": "launch_app", "app": "gimp"}));
        assert!(app.contains("gimp"), "{app}");

        let b_act = tool.preview(&json!({
            "operation": "browser_action",
            "browser_do": "fill",
            "element_index": 3
        }));
        assert!(b_act.contains("browser_action fill #3"), "{b_act}");
    }

    #[test]
    fn typed_text_preview_is_flattened_and_truncated_on_a_character_boundary() {
        let flat = preview_text("line one\nline two\ttabbed", 100);
        assert!(!flat.contains('\n'));
        let cut = preview_text("ok then a very long tail here", 8);
        assert!(cut.starts_with("ok then"), "{cut}");
        assert!(cut.contains("... ("), "{cut}");
        let unicode = preview_text("abcdefghijkl", 3);
        assert!(unicode.starts_with("abc"), "{unicode}");
    }

    #[test]
    fn a_target_element_without_a_window_is_refused_with_the_reason() {
        let error = resolve_coords(None, &json!({"target_element": "OK"}))
            .unwrap_err()
            .to_string();
        assert!(error.contains("window_handle"), "{error}");
        assert!(error.contains("OK"), "{error}");
    }

    #[test]
    fn split_app_command_handles_flags_and_quotes_cleanly() {
        assert_eq!(
            cu::split_app_command("libreoffice --draw"),
            ("libreoffice".into(), vec!["--draw".into()])
        );
        assert_eq!(
            cu::split_app_command("gimp \"/tmp/my file.png\""),
            ("gimp".into(), vec!["/tmp/my file.png".into()])
        );
        let drag_preview = tool().preview(&json!({
            "operation": "drag",
            "x": 10,
            "y": 20,
            "end_x": 300,
            "end_y": 240
        }));
        assert!(drag_preview.contains("10,20 -> 300,240"), "{drag_preview}");
    }
}
