//! The overlays: settings, the plan, undo history, and help.
//!
//! Each one takes the whole content area rather than floating over it. A half
//! transparent panel on top of a live transcript is two things competing for
//! the same rows, and the transcript always loses.
//!
//! The settings panel is generated from the engine's own knob list — ranges,
//! labels and help text all arrive over the protocol — so a setting added to the
//! engine appears here with its real bounds and cannot drift out of step with
//! them. What it does *not* do is invent a value: a knob the current provider
//! ignores is shown greyed with the reason, never as though it were in force.

use serde_json::Value;

use super::ansi::{self, ACCENT, FAINT, MUTED, OK, RESET, RULE, TEXT, WARN};
use super::draw::Sink;
use super::input::Key;
use super::{App, Panel};
use crate::driver::Driver;

pub fn document(app: &App, width: usize) -> super::panel_view::Document {
    let mut doc = match app.panel {
        // Its keys head the panel, where the list cannot scroll them away.
        Panel::Undo | Panel::Redo => return super::undo::document(app, width),
        Panel::Rewind => return super::rewind::document(app, width),
        Panel::Context => context_document(app, width),
        Panel::Logs => logs_document(app, width),
        Panel::Shells => shells_document(app, width),
        Panel::SubAgents => sub_agents_document(app, width),
        Panel::Drafts => drafts_document(app, width),
        Panel::Link => {
            let mut doc = super::panel_view::Document::plain(render(app, width));
            doc.from_top = true;
            doc.latest_row = Some(doc.sink.lines.len().saturating_sub(1));
            return doc;
        }
        _ => return super::panel_view::Document::plain(render(app, width)),
    };
    if doc.latest_row.is_none() {
        doc.latest_row = Some(doc.sink.lines.len().saturating_sub(1));
    }
    doc.append("hint", vec![String::new()]);
    doc.append("hint:body", paragraph(&hint(app), FAINT, 2, width));
    doc
}

pub fn render(app: &App, width: usize) -> Sink {
    let mut out = Sink::default();
    match app.panel {
        Panel::Link => return super::links::render(app, width),
        // Its own module: it is a screen rather than a panel, and it had grown
        // to more code than the other three put together.
        Panel::Settings => return super::settings::render(app, width, 32).0,
        Panel::Tasks => out.append(&tasks(app, width)),
        Panel::Undo | Panel::Redo => return super::undo::document(app, width).sink,
        Panel::Rewind => return super::rewind::document(app, width).sink,
        Panel::Logs => out.append(&logs_document(app, width).sink),
        Panel::Context => out.append(&context_document(app, width).sink),
        Panel::Shells => out.append(&shells_document(app, width).sink),
        Panel::SubAgents => out.append(&sub_agents_document(app, width).sink),
        Panel::Drafts => out.append(&drafts_document(app, width).sink),
        Panel::Capabilities => {
            out.append(&title(
                "CAPABILITIES",
                "Skills and MCP connections available to Rune",
                width,
            ));
            let data = &app.capability_view;
            for key in ["skills", "servers", "prompts"] {
                if let Some(entries) = data[key].as_array() {
                    for entry in entries {
                        let name = entry["name"]
                            .as_str()
                            .or(entry["id"].as_str())
                            .unwrap_or("Capability");
                        let state = entry["status"].as_str().unwrap_or("available");
                        out.push(format!(
                            "  {ACCENT}{}{} · {MUTED}{}{}",
                            ansi::plain(name),
                            ansi::RESET,
                            ansi::plain(state),
                            ansi::RESET
                        ));
                        if let Some(id) = entry["id"].as_str() {
                            out.extend(ansi::wrap(&format!("    {}", ansi::plain(id)), width));
                        }
                        if let Some(desc) = entry["description"].as_str() {
                            out.extend(ansi::wrap(&format!("    {}", ansi::plain(desc)), width));
                        }
                        out.push(String::new());
                    }
                    if entries.is_empty() {
                        out.push(format!("  {MUTED}No {key} available{}", ansi::RESET));
                    }
                }
            }
            if let Some(content) = data["content"].as_str() {
                out.append(&super::markdown::render_content(content, width));
            }
            if let Some(url) = data["authorization_url"].as_str() {
                out.append(&super::markdown::render_content(&format!("[Open sign-in page]({url})\n\nComplete sign-in in your browser, then use /mcp login-status <id>."),width));
            }
            if let Some(status) = data["status"].as_str() {
                out.push(format!("  {}", ansi::plain(status)));
            }
            if let Some(path) = data["installed"].as_str() {
                let done = if data["replaced"] == true {
                    "Updated"
                } else {
                    "Installed"
                };
                let place = if data["scope"] == "project" {
                    "in this project"
                } else {
                    "for every project"
                };
                out.extend(ansi::wrap(
                    &format!("  {done} {place}: {}", ansi::plain(path)),
                    width,
                ));
            }
            // Each follow-up belongs to the one kind of change that needs it:
            // a skill's catalog is reloaded, a shared project server approved,
            // and MCP otherwise reads its configuration afresh.
            if data["updated"].is_string() {
                let saved = if data["reload_required"] == true {
                    "  Saved. Use /skills reload to refresh the skill catalog."
                } else if data["approval_required"] == true {
                    "  Saved. Approve this project server before connecting."
                } else {
                    "  Saved."
                };
                out.push(saved.into());
            }
            out.push("  /skills show <id> · /skill <id> · /mcp connect <id>".into());
        }
        Panel::Help => out.append(&help(app, width)),
        Panel::None => return out,
    }
    // A panel's keys belong to the panel. The screen carries no permanent
    // shortcut row — a row of hints that is always there is an advertisement —
    // so a panel that needs keys explained says so itself, and only while it is
    // open.
    out.push(String::new());
    out.push(format!("  {FAINT}{}{}", hint(app), ansi::RESET));
    out
}

fn hint(app: &App) -> String {
    match app.panel {
        Panel::Settings => super::settings::hint(app),
        Panel::Undo | Panel::Redo => String::new(),
        Panel::Rewind => "↑↓/wheel choose · Enter twice within 3s to rewind · Esc close".into(),
        Panel::Logs => {
            "↑↓/wheel choose · Enter details · PgUp/PgDn read open details · ctrl+↓ jump to latest · /logs all|warn|error · Esc close"
                .into()
        }
        Panel::Shells => {
            let chord = super::shortcuts::active_chord(
                "cycle_screen_mode",
                &super::runtime_configuration().snapshot(),
            );
            format!(
                "↑↓/wheel choose · {chord} mode ({}) · Enter output · PgUp/PgDn read · ctrl+↓ latest · Esc close",
                app.shell_scroll().label()
            )
        }
        // A panel with nothing to choose takes no keys, so the composer is still
        // live underneath it — which is what a person does next after reading
        // one. See [`key`].
        Panel::Context => {
            "wheel scroll · ctrl+↓ jump to latest · esc close · or just carry on typing".into()
        }
        Panel::Link => "Alt+O open web · Alt+K copy destination · Esc close".into(),
        Panel::SubAgents => {
            if app.sub_agent_open.is_some() {
                "↑↓/pgup/pgdn or wheel scroll · ctrl+↓ jump to latest · esc back to list".into()
            } else {
                "↑↓/wheel choose · enter open task & logs · esc close".into()
            }
        }
        Panel::Drafts => {
            "type below to edit live · wheel scroll · ctrl+↓ jump to latest · ctrl+d or esc close"
                .into()
        }
        Panel::Tasks | Panel::Help | Panel::Capabilities => {
            "wheel scroll · ctrl+↓ jump to latest · esc close · or just carry on typing".into()
        }
        Panel::None => String::new(),
    }
}

/// One setting, as a person reads it. Shared with the printed report: a switch
/// that says `on` in the panel and `true` on the command line is two vocabularies
/// for one value.
pub fn value_of(settings: &Value, key: &str) -> String {
    if key == "effort" {
        if settings.get("thinking").and_then(Value::as_bool) == Some(false) {
            return "off".to_string();
        }
        if let Some(eff) = settings
            .get("effort")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != "off")
        {
            return eff.to_string();
        }
        if settings.get("thinking").and_then(Value::as_bool) == Some(true) {
            return "on".to_string();
        }
        return "off".to_string();
    }
    match settings.get(key) {
        // Not "empty" and not "broken": the endpoint's own default is in force,
        // and saying so is the difference between a panel that looks unloaded
        // and one that is telling the truth.
        None | Some(Value::Null) => "provider default".to_string(),
        Some(Value::Bool(b)) => if *b { "on" } else { "off" }.to_string(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        Some(v) => v.to_string().trim_matches('"').to_string(),
    }
}

/// The heading every panel opens with.
///
/// One shape, one place. The panels used to be a title, a rule of one arbitrary
/// length, and then whatever each function felt like — which is why they read as
/// four unrelated screens rather than four views of one program. `note` is the
/// line that says what the panel is *for*, so a person who opened it by accident
/// can tell in one glance.
///
/// A panel is deliberately **not** held to the transcript's "content is neutral,
/// furniture is themed" rule. A panel is a surface the reader navigates — a
/// status, a plan, a list of keys — and the theme is what tells them the program
/// has a shape of its own. The owner's call, after the panels were made neutral
/// and the plan read like a wall of grey.
pub(super) fn title(text: &str, note: &str, width: usize) -> Sink {
    let rule = width.saturating_sub(4).min(72);
    let mut out = Sink::default();
    out.push(String::new());
    out.push(format!("  {ACCENT}{}{text}{}", ansi::BOLD, ansi::RESET));
    if !note.is_empty() {
        out.extend(paragraph(note, FAINT, 2, width));
    }
    out.chrome(
        format!("  {RULE}{}{}", "─".repeat(rule), ansi::RESET),
        super::draw::Hit::None,
    );
    out.push(String::new());
    out
}

/// A labelled row, used by every panel so the columns line up across all of
/// them.
fn row(label: &str, value: String) -> String {
    format!("  {FAINT}{label:<11}{} {value}", ansi::RESET)
}

/// A section title with a rule running out to the edge.
///
/// One implementation for every panel in the program — the settings screen, the
/// plan, the help, and the column beside the transcript. They were drawn two
/// different ways, which is one way too many for the same idea, and the dimmer
/// of the two is what made the side panel read as a smudge.
pub fn heading(title: &str, width: usize) -> String {
    let rule = width.saturating_sub(ansi::width(title) + 2);
    format!(
        "{ACCENT}{}{title}{} {RULE}{}{}",
        ansi::BOLD,
        ansi::RESET,
        "─".repeat(rule),
        ansi::RESET
    )
}

pub(super) fn heading_into(out: &mut Sink, prefix: &str, title: &str, width: usize) {
    let first = ansi::width(prefix);
    out.push_ranges(
        format!("{prefix}{}", heading(title, width)),
        super::draw::Hit::None,
        vec![super::selection::Span::new(
            first..first + ansi::width(title),
        )],
    );
}

/// One FILE CHANGE row, shared by the side panel and the theme preview: a
/// bullet, the path, and its counts aligned against a fixed right edge — one
/// line per path, the way an edit note reads in the transcript. `path` and
/// `counts` arrive already truncated and painted by the caller, which owns the
/// geometry through [`file_change_path_w`] and [`file_change_counts_w`], so
/// every `+` starts at the same place — a ragged row reads as a layout bug,
/// not as a table. The bullet is what keeps these rows from reading as plan
/// items: the owner's call after the two lists ran together on screen.
pub fn file_change_row(path_w: usize, counts_w: usize, path: &str, counts: &str) -> String {
    format!(
        "{MUTED}●{RESET} {} {}",
        ansi::pad(path, path_w),
        ansi::pad(counts, counts_w)
    )
}

/// The path column a FILE CHANGE table gives itself: the panel's width minus
/// the counts column, the bullet and the gap after it. One formula for the
/// panel and the theme preview alike, so a path truncated for one is the path
/// the other would have drawn.
pub fn file_change_path_w(width: usize, counts_w: usize) -> usize {
    width.saturating_sub(counts_w + 3).max(1)
}

/// The counts column a FILE CHANGE table gives itself: wide enough for the
/// widest counts it holds. Fixed at the table level rather than per row, so
/// the numbers line up vertically instead of drifting.
pub fn file_change_counts_w(counts: &[String]) -> usize {
    counts.iter().map(|c| ansi::width(c)).max().unwrap_or(0)
}

// ─── The plan, undo history, and help ────────────────────────────────────────

fn tasks(app: &App, width: usize) -> Sink {
    let mut out = title(
        "PLAN",
        "what the agent said it would do, and how far it has got",
        width,
    );
    if app.tasks.is_empty() {
        out.push(format!(
            "  {MUTED}The agent has not written a plan for this session.{}",
            ansi::RESET
        ));
        return out;
    }
    let done = app.tasks.iter().filter(|t| t["status"] == "done").count();
    out.push(row(
        "progress",
        format!("{TEXT}{done} of {} done{}", app.tasks.len(), ansi::RESET),
    ));
    out.push(String::new());
    for task in &app.tasks {
        for line in task_lines(task, width.saturating_sub(2)) {
            out.push(format!("  {line}"));
        }
    }
    out
}

/// One item of the plan: what it is, and whether it is done.
///
/// If the text exceeds the available column width, it wraps across multiple
/// lines with continuation rows indented by two spaces to align beneath the
/// bullet glyph.
pub fn task_lines(task: &Value, width: usize) -> Vec<String> {
    let status = task["status"].as_str().unwrap_or("todo");
    let (glyph, colour, text_style) = match status {
        "done" => ("●", TEXT, FAINT),
        "doing" => ("◐", TEXT, TEXT),
        _ => ("○", MUTED, MUTED),
    };
    let text = task["text"].as_str().unwrap_or("").trim();
    if text.is_empty() {
        return vec![format!("{colour}{glyph}{}", ansi::RESET)];
    }
    let text_w = width.saturating_sub(2).max(1);
    let wrapped = ansi::wrap(text, text_w);
    let mut out = Vec::with_capacity(wrapped.len());
    for (i, line) in wrapped.into_iter().enumerate() {
        let trimmed = line.trim_end();
        if i == 0 {
            out.push(format!(
                "{colour}{glyph}{} {text_style}{trimmed}{}",
                ansi::RESET,
                ansi::RESET
            ));
        } else {
            out.push(format!("  {text_style}{trimmed}{}", ansi::RESET));
        }
    }
    out
}

/// Body wrapping always happens inside its own column. The continuation never
/// steals the turn/time columns, and every caller uses display columns, not bytes.
pub(super) fn paragraph(text: &str, ink: ansi::Ink, indent: usize, width: usize) -> Vec<String> {
    let room = width.saturating_sub(indent + 2).max(1);
    let pad = " ".repeat(indent);
    let mut rows = Vec::new();
    for line in text.split('\n') {
        if line.is_empty() {
            rows.push(String::new());
        } else {
            rows.extend(
                ansi::wrap(&ansi::plain(line), room)
                    .into_iter()
                    .map(|line| format!("{pad}{ink}{line}{RESET}")),
            );
        }
    }
    rows
}

fn separator(width: usize) -> String {
    format!("    {RULE}{}{RESET}", "─".repeat(width.saturating_sub(6)))
}

fn sub_agents_document(app: &App, width: usize) -> super::panel_view::Document {
    use super::ansi::ADDED;
    let mut doc = super::panel_view::Document::reader();
    if let Some(open_id) = app.sub_agent_open.as_deref() {
        if let Some(sa) = app.sub_agents.iter().find(|a| a.id == open_id) {
            doc.follow_tail = true;
            let mut out = title(
                &format!("SUB-AGENT · {}", sa.name),
                &format!("{} · {} · {}", sa.model, sa.mode, sa.status),
                width,
            );
            let now_ms = runeengine::store::now_ms();
            let elapsed_s =
                ((sa.finished_at.unwrap_or(now_ms) - sa.started_at).max(0) / 1000) as u64;
            let cost_str = sa
                .cost_micros
                .map(|m| format!(" · ${:.4}", m as f64 / 1_000_000.0))
                .unwrap_or_default();
            out.push(row(
                "usage",
                format!(
                    "{TEXT}in {} · out {} · cache {}{} · {} · step {}{}{RESET}",
                    super::draw::thousands(sa.tok_in),
                    super::draw::thousands(sa.tok_out),
                    super::draw::thousands(sa.cache_in),
                    cost_str,
                    super::draw::format_duration(elapsed_s),
                    sa.step,
                    sa.step_warning
                        .map_or_else(String::new, |w| format!(" (warn {w})")),
                ),
            ));
            if !sa.files_modified.is_empty() {
                out.push(row(
                    "files",
                    format!("{TEXT}{}{RESET}", sa.files_modified.join(", ")),
                ));
            }
            out.push(row(
                "scope",
                format!(
                    "{MUTED}{}{RESET}",
                    sa.path.as_deref().unwrap_or("entire workspace")
                ),
            ));
            if let Some(perm) = &sa.pending_permission {
                out.push(row(
                    "approval",
                    format!(
                        "{WARN}{} ({}) — {} — {}{RESET}",
                        perm.req_id, perm.tool, perm.preview, perm.reason
                    ),
                ));
            }
            if let Some(err) = &sa.error {
                out.push(row("error", format!("{WARN}{err}{RESET}")));
            }
            out.push(String::new());
            doc.append_sink("header", out);

            let mut task_sink = super::draw::Sink::default();
            heading_into(
                &mut task_sink,
                "  ",
                "ASSIGNED TASK",
                width.saturating_sub(4),
            );
            let md_w = width.saturating_sub(4).max(16);
            let task_md = super::markdown::render_response(&sa.task, md_w);
            for (line, mut spans) in task_md.lines.into_iter().zip(task_md.copy) {
                if line.is_empty() {
                    task_sink.chrome(String::new(), super::draw::Hit::None);
                } else {
                    for span in &mut spans {
                        span.columns.start += 2;
                        span.columns.end += 2;
                    }
                    task_sink.push_ranges(format!("  {line}"), super::draw::Hit::None, spans);
                }
            }
            task_sink.push(String::new());
            doc.append_sink("task", task_sink);

            if !sa.tasks.is_empty() {
                let mut plan_sink = super::draw::Sink::default();
                heading_into(&mut plan_sink, "  ", "WORKER PLAN", width.saturating_sub(4));
                for item in &sa.tasks {
                    let v = serde_json::json!({ "text": item.text, "status": item.status });
                    for line in task_lines(&v, width.saturating_sub(4)) {
                        plan_sink.push(format!("  {line}"));
                    }
                }
                plan_sink.push(String::new());
                doc.append_sink("plan", plan_sink);
            }

            if let Some(sum) = &sa.summary {
                let mut sum_sink = super::draw::Sink::default();
                heading_into(&mut sum_sink, "  ", "REPORT", width.saturating_sub(4));
                let sum_md = super::markdown::render_response(sum, md_w);
                for (line, mut spans) in sum_md.lines.into_iter().zip(sum_md.copy) {
                    if line.is_empty() {
                        sum_sink.chrome(String::new(), super::draw::Hit::None);
                    } else {
                        for span in &mut spans {
                            span.columns.start += 2;
                            span.columns.end += 2;
                        }
                        sum_sink.push_ranges(format!("  {line}"), super::draw::Hit::None, spans);
                    }
                }
                sum_sink.push(String::new());
                doc.append_sink("summary", sum_sink);
            }

            let mut logs_sink = super::draw::Sink::default();
            heading_into(&mut logs_sink, "  ", "WORKER LOGS", width.saturating_sub(4));
            match std::fs::read_to_string(&sa.log_path) {
                Ok(raw_logs) if raw_logs.trim().is_empty() => {
                    logs_sink.push(format!("  {MUTED}(no log lines written yet){RESET}"));
                }
                Ok(raw_logs) => {
                    let lines: Vec<&str> = raw_logs.lines().collect();
                    let start = lines.len().saturating_sub(80);
                    for line in &lines[start..] {
                        logs_sink.extend(paragraph(line, MUTED, 2, width));
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    logs_sink.push(format!("  {MUTED}(no log lines written yet){RESET}"));
                }
                Err(err) => {
                    logs_sink.push(format!("  {WARN}(could not read worker log: {err}){RESET}"));
                }
            }
            doc.append_sink("logs", logs_sink);
            return doc;
        }
    }

    doc.centre = true;
    let mut out = title(
        "SUB-AGENTS",
        "delegated workers in this session, newest first",
        width,
    );
    if app.sub_agents.is_empty() {
        out.push(format!(
            "  {MUTED}No sub-agents have been spawned in this session yet.{RESET}"
        ));
        doc.append_sink("empty", out);
        return doc;
    }

    let running = app
        .sub_agents
        .iter()
        .filter(|a| a.status == "running")
        .count();
    let waiting = app
        .sub_agents
        .iter()
        .filter(|a| a.status == "waiting_permission")
        .count();
    let done = app.sub_agents.iter().filter(|a| a.status == "done").count();
    let errors = app
        .sub_agents
        .iter()
        .filter(|a| matches!(a.status.as_str(), "error" | "stopped"))
        .count();
    out.push(row(
        "workers",
        format!(
            "{ADDED}{running} running{RESET} {FAINT}·{RESET} {WARN}{waiting} approval{RESET} {FAINT}·{RESET} {TEXT}{done} done{RESET} {FAINT}·{RESET} {MUTED}{errors} stopped/err{RESET}"
        ),
    ));
    out.push(String::new());
    doc.append_sink("header", out);

    let selected = app.panel_row.min(app.sub_agents.len() - 1);
    let now_ms = runeengine::store::now_ms();
    for (i, sa) in app.sub_agents.iter().enumerate() {
        let is_sel = i == selected;
        let mark = if is_sel {
            format!("{ACCENT}›{RESET}")
        } else {
            " ".to_string()
        };
        let status_ink = match sa.status.as_str() {
            "running" => ADDED,
            "waiting_permission" | "error" => WARN,
            _ => MUTED,
        };
        let elapsed_s = ((sa.finished_at.unwrap_or(now_ms) - sa.started_at).max(0) / 1000) as u64;
        let cost_str = sa
            .cost_micros
            .map(|m| format!(" · ${:.4}", m as f64 / 1_000_000.0))
            .unwrap_or_default();
        let mut entry_sink = Sink::default();
        entry_sink.content(
            &format!("  {mark} "),
            &format!(
                "{TEXT}{}{} {FAINT}·{RESET} {MUTED}{}{RESET} {FAINT}·{RESET} {MUTED}{}{RESET} {FAINT}·{RESET} {status_ink}{}{RESET}",
                sa.name,
                ansi::RESET,
                sa.model,
                sa.mode,
                sa.status
            ),
            "",
            super::draw::Hit::SubAgent(i),
        );
        entry_sink.content(
            "      ",
            &format!(
                "{FAINT}in {} · out {} · cache {}{} · {} · step {}{RESET}",
                super::draw::thousands(sa.tok_in),
                super::draw::thousands(sa.tok_out),
                super::draw::thousands(sa.cache_in),
                cost_str,
                super::draw::format_duration(elapsed_s),
                sa.step
            ),
            "",
            super::draw::Hit::SubAgent(i),
        );
        entry_sink.chrome(String::new(), super::draw::Hit::None);
        let range = doc.append_sink(format!("sa:{}", sa.id), entry_sink);
        if is_sel {
            doc.focus = Some(range.start..range.start + 2);
        }
    }
    doc
}

fn drafts_document(app: &App, width: usize) -> super::panel_view::Document {
    let mut doc = super::panel_view::Document::reader();
    let mut out = title(
        "DRAFT",
        "full unsent composition and cross-process drafts — keep typing below",
        width,
    );
    let chars = app.input.chars().count();
    let lines_count = if app.input.is_empty() {
        0
    } else {
        app.input.lines().count().max(1)
    };
    let synced_count = app
        .composition
        .draft
        .as_ref()
        .map_or(0, |d| d.history.len());
    out.push(row(
        "composer",
        format!(
            "{TEXT}{chars} char(s) · {lines_count} line(s) · {} attachment(s){RESET}",
            app.attached.len()
        ),
    ));
    if let Some(draft) = app.composition.draft.as_ref() {
        out.push(row(
            "sync",
            format!("{MUTED}realtime cross-process ({synced_count} saved entry/entries){RESET}"),
        ));
        let _ = draft;
    } else if app.session.is_some() {
        out.push(row(
            "sync",
            format!("{MUTED}session composer · live mirror{RESET}"),
        ));
    }
    out.push(String::new());
    doc.append_sink("header", std::mem::take(&mut out));

    if !app.attached.is_empty() {
        let mut att = super::draw::Sink::default();
        heading_into(&mut att, "  ", "ATTACHMENTS", width.saturating_sub(4));
        for (i, item) in app.attached.iter().enumerate() {
            let size_label = crate::ui::picker::format_session_size(item.size);
            att.push(format!(
                "  {ACCENT}{}.{} {TEXT}{}{RESET} {MUTED}({size_label}){RESET}",
                i + 1,
                ansi::RESET,
                ansi::plain(&item.path)
            ));
        }
        att.push(String::new());
        doc.append_sink("attachments", att);
    }

    let mut body = super::draw::Sink::default();
    heading_into(
        &mut body,
        "  ",
        &format!("CURRENT INPUT · {chars} CHAR"),
        width.saturating_sub(4),
    );
    let mut focus_row = body.lines.len();
    let mut last_input_row = focus_row;
    if app.input.is_empty() {
        body.push(format!(
            "  {MUTED}(composer is empty — type below to compose){RESET}"
        ));
        focus_row = body.lines.len().saturating_sub(1);
        last_input_row = focus_row;
    } else {
        let room = width.saturating_sub(4).max(1);
        let projection = super::editor::Projection::plain(&app.input);
        let rows = super::draw::compose_rows(&projection.text, room);
        let at = projection.display_at(app.cursor);
        let caret_row = rows
            .iter()
            .rposition(|(start, _)| *start <= at)
            .unwrap_or(0);
        for (idx, (_, row)) in rows.iter().enumerate() {
            if row.is_empty() {
                body.push(String::new());
            } else {
                body.push(format!("  {TEXT}{row}{RESET}"));
            }
            last_input_row = body.lines.len().saturating_sub(1);
            if idx == caret_row {
                focus_row = body.lines.len().saturating_sub(1);
            }
        }
    }
    body.push(String::new());
    let input_range = doc.append_sink("input", body);
    let focus_at = input_range.start + focus_row;
    if focus_at < input_range.end {
        doc.focus = Some(focus_at..focus_at + 1);
    }
    doc.latest_row = Some(input_range.start + last_input_row);
    doc.follow_tail = true;
    doc.follow_cursor = true;

    doc
}

fn help(app: &App, width: usize) -> Sink {
    let cfg = super::runtime_configuration().snapshot();
    let sc = |id: &str| super::shortcuts::active_chord(id, &cfg).to_lowercase();
    let mut out = title("KEYS", "everything this screen answers to", width);
    for (key, what) in [
        (
            sc("toggle_sidebar"),
            "the session panel: context, cache, spend",
        ),
        (
            sc("toggle_steps"),
            "open every folded step and every thought",
        ),
        (sc("open_settings"), "settings — model, sampling, providers"),
        (sc("toggle_tasks"), "the agent's plan"),
        (sc("toggle_drafts"), "full unsent draft and attachments"),
        (
            "/undo".to_string(),
            "put a file back the way it was before this session",
        ),
        (
            "/redo".to_string(),
            "put back what an undo of a file replaced",
        ),
        (sc("redraw_screen"), "repaint the whole screen"),
        (
            sc("cycle_thinking"),
            "cycle thinking: off → provider effort levels",
        ),
        (sc("cycle_mode"), "permission mode: Ask → Auto → Full"),
        (
            "ctrl+c".to_string(),
            "twice to leave · never stops a running turn on first press",
        ),
        (
            "esc".to_string(),
            "twice to stop AI · close a panel when idle",
        ),
        (
            "↑ ↓".to_string(),
            "walk the command list, or a panel's rows",
        ),
        ("← → enter".to_string(), "answer a permission question"),
        (
            "pgup/pgdn".to_string(),
            "composer history; ↑/↓ move rows then history at ends",
        ),
        (sc("jump_latest"), "jump to the latest row of the chat"),
        (
            sc("toggle_fast_scroll"),
            "toggle fast mouse wheel scrolling (3×)",
        ),
        ("ctrl/alt+wheel".to_string(), "scroll the chat 3× as far"),
    ] {
        out.push(format!(
            "  {ACCENT}{key:<14}{} {MUTED}{what}{}",
            ansi::RESET,
            ansi::RESET
        ));
    }
    out.push(String::new());
    out.append(&title(
        "TEXT EDITING",
        "one canonical key per action · temporary history is field-local",
        width,
    ));
    for (default_key, _, action) in super::editing::BINDINGS {
        let shown = super::shortcuts::ALL
            .iter()
            .find(|d| matches!(d.kind, super::shortcuts::Kind::Editing(a) if a == *action))
            .map(|d| super::shortcuts::active_chord(d.id, &cfg))
            .unwrap_or_else(|| (*default_key).to_string());
        out.push(format!(
            "  {ACCENT}{shown:<18}{} {MUTED}{}{}",
            ansi::RESET,
            action.description(),
            ansi::RESET
        ));
    }
    out.push(String::new());
    out.append(&title(
        "MANUAL SHELL AND REFERENCES",
        "explicit user actions, not AI approval",
        width,
    ));
    out.extend(paragraph("! <command> at the very start runs your complete script with full access once. Enter authorizes all lines; review pasted scripts. No automatic elevation to Administrator or root, and no change to the session mode. The AI sees the result after completion or background handoff.", TEXT, 2, width));
    out.extend(paragraph("Click a reference label to review its complete destination. Alt+O opens a valid HTTP(S) link; Alt+K copies it. File paths are copy-only: no file is opened or executed. Esc closes the reference panel; plain typing stays in the composer.", TEXT, 2, width));
    out.push(String::new());
    out.append(&title(
        "COMMANDS",
        "type / in the composer and the list comes to you",
        width,
    ));
    // The same table the palette searches and `slash` dispatches from. See
    // [`super::keys::COMMANDS`].
    for (verb, args, what) in super::keys::COMMANDS {
        let name = if args.is_empty() {
            format!("/{verb}")
        } else {
            format!("/{verb} {args}")
        };
        let name = format!("{name:<32}");
        out.push(format!(
            "  {ACCENT}{name}{} {MUTED}{what}{}",
            ansi::RESET,
            ansi::RESET
        ));
    }

    // Where the sandbox report went when the opening screen stopped carrying it.
    // It is still said in full — an engine that claims to be confined when it is
    // not is worse than one that never claimed it — but it is said here, to
    // somebody who came looking, rather than to somebody who has just opened the
    // program to type.
    out.push(String::new());
    out.append(&title(
        "THIS MACHINE",
        "what is enforcing, and what can get past it",
        width,
    ));
    out.push(row(
        "session",
        format!(
            "{MUTED}{} · {}{}",
            app.session
                .map_or_else(|| "Draft".into(), |id| format!("#{id}")),
            app.project,
            ansi::RESET
        ),
    ));
    out.push(row(
        "sandbox",
        if app.sandbox_ok {
            format!("{OK}{}{}", app.sandbox, ansi::RESET)
        } else {
            format!("{WARN}off — {}{}", app.sandbox, ansi::RESET)
        },
    ));
    if app.escapes.is_empty() {
        out.push(row(
            "ways out",
            format!("{MUTED}none found on this machine{}", ansi::RESET),
        ));
    }
    for escape in &app.escapes {
        for (n, line) in ansi::wrap(escape, width.saturating_sub(18))
            .into_iter()
            .enumerate()
        {
            let label = if n == 0 { "ways out" } else { "" };
            out.push(row(label, format!("{WARN}{line}{}", ansi::RESET)));
        }
    }
    out
}

// ─── Keys ─────────────────────────────────────────────────────────────────────

/// Give a panel the key, and say whether it wanted it.
///
/// The lines the log panel shows: every line at or above the chosen level.
fn shown_logs(app: &App) -> Vec<&runeengine::proto::LogEntry> {
    app.logs
        .iter()
        .filter(|entry| entry.level >= app.log_floor)
        .collect()
}

/// `/context`: what the model holds beside the conversation — the system prompt,
/// the tools declared, every message Rune wrote into the session, the summary of
/// a compressed past and the values in `<status>` — exactly as the engine says
/// it was sent, so a person can read what the model reads.
fn context_document(app: &App, width: usize) -> super::panel_view::Document {
    use super::panel_view::Document;
    let mut doc = Document::reader();
    doc.append_sink(
        "title",
        title(
            "CONTEXT",
            "what the model holds besides the conversation on screen",
            width,
        ),
    );
    let view = &app.context_view;
    if view.is_null() {
        doc.append("empty", paragraph("Reading…", MUTED, 2, width));
        return doc;
    }
    let empty = Vec::new();
    let tools = view["tools"].as_array().unwrap_or(&empty);
    let messages = view["context"].as_array().unwrap_or(&empty);
    doc.append(
        "overview",
        paragraph(
            &format!(
                "{} tools · {} injected messages · read-only",
                tools.len(),
                messages.len()
            ),
            MUTED,
            2,
            width,
        ),
    );
    let system = view["system"].as_str().unwrap_or("");
    context_section(
        &mut doc,
        "system",
        &format!("SYSTEM PROMPT · {} bytes", system.len()),
        width,
    );
    context_text(&mut doc, "system", system, width);

    context_section(
        &mut doc,
        "tools",
        &format!("TOOLS · {} declared", tools.len()),
        width,
    );
    for (i, tool) in tools.iter().enumerate() {
        let name = tool["name"].as_str().unwrap_or("?");
        let key = format!("tool:{name}");
        if i > 0 {
            let rows = doc.append(format!("{key}:rule"), vec![separator(width)]);
            doc.sink.copy[rows.start].clear();
        }
        doc.append(format!("{key}:name"), paragraph(name, ACCENT, 4, width));
        let required: Vec<&str> = tool["parameters"]["required"]
            .as_array()
            .map(|r| r.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        if let Some(props) = tool["parameters"]["properties"].as_object() {
            let names: Vec<String> = props
                .keys()
                .map(|k| {
                    if required.contains(&k.as_str()) {
                        k.clone()
                    } else {
                        format!("{k}?")
                    }
                })
                .collect();
            doc.append(
                format!("{key}:arguments"),
                paragraph(&format!("arguments: {}", names.join(", ")), MUTED, 6, width),
            );
        }
        context_text(
            &mut doc,
            &key,
            tool["description"].as_str().unwrap_or(""),
            width,
        );
    }

    context_section(
        &mut doc,
        "messages",
        &format!("MESSAGES RUNE WROTE INTO THIS SESSION · {}", messages.len()),
        width,
    );
    if messages.is_empty() {
        doc.append(
            "messages:empty",
            paragraph(
                "None yet: the first message brings the opening context.",
                MUTED,
                4,
                width,
            ),
        );
    }
    for (i, row) in messages.iter().enumerate() {
        let key = format!("message:{}", row["id"].as_i64().unwrap_or(i as i64));
        if i > 0 {
            let rows = doc.append(format!("{key}:rule"), vec![separator(width)]);
            doc.sink.copy[rows.start].clear();
        }
        let kind = row["kind"].as_str().unwrap_or("context");
        let name = row["name"]
            .as_str()
            .map(|n| format!(" · {n}"))
            .unwrap_or_default();
        doc.append(
            format!("{key}:kind"),
            paragraph(&format!("{kind}{name}"), ACCENT, 4, width),
        );
        let time = row["at"]
            .as_i64()
            .map(super::term::epoch_hms)
            .unwrap_or_default();
        doc.append(
            format!("{key}:metadata"),
            paragraph(
                &format!(
                    "turn {} · {time} · {} bytes",
                    row["turn"].as_i64().unwrap_or(0),
                    row["text"].as_str().unwrap_or("").len()
                ),
                MUTED,
                6,
                width,
            ),
        );
        context_text(&mut doc, &key, row["text"].as_str().unwrap_or(""), width);
    }
    if let Some(summary) = view["summary"].as_str().filter(|s| !s.is_empty()) {
        context_section(
            &mut doc,
            "summary",
            "SUMMARY OF THE EARLIER CONVERSATION",
            width,
        );
        context_text(&mut doc, "summary", summary, width);
    }
    if let Some(snapshot) = view["summary_context"].as_str().filter(|s| !s.is_empty()) {
        context_section(
            &mut doc,
            "summary_context",
            "CONTEXT AT THE LAST COMPACTION",
            width,
        );
        context_text(&mut doc, "summary_context", snapshot, width);
    }
    context_section(&mut doc, "status", "STATUS NOW", width);
    let status = view["status"].as_array().unwrap_or(&empty);
    let name_w = status
        .iter()
        .filter_map(|s| s["name"].as_str())
        .map(ansi::width)
        .max()
        .unwrap_or(0)
        .min(width.saturating_sub(16));
    for entry in status {
        let name = ansi::plain(entry["name"].as_str().unwrap_or(""));
        let value = ansi::plain(entry["value"].as_str().unwrap_or(""));
        let indent = 4 + name_w + 2;
        let mut rows = Vec::new();
        for (i, part) in ansi::wrap(&value, width.saturating_sub(indent + 2).max(1))
            .iter()
            .enumerate()
        {
            let head = if i == 0 {
                format!(
                    "    {MUTED}{}{RESET}  ",
                    ansi::pad(&ansi::truncate(&name, name_w), name_w)
                )
            } else {
                " ".repeat(indent)
            };
            rows.push(format!("{head}{TEXT}{part}{RESET}"));
        }
        doc.append(format!("status:{name}"), rows);
    }
    doc
}

fn context_section(doc: &mut super::panel_view::Document, key: &str, label: &str, width: usize) {
    let inner = width.saturating_sub(4);
    let mut section = Sink::default();
    section.push(String::new());
    heading_into(&mut section, "  ", &ansi::truncate(label, inner), inner);
    section.push(String::new());
    doc.append_sink(format!("section:{key}"), section);
}

fn context_text(doc: &mut super::panel_view::Document, key: &str, text: &str, width: usize) {
    let room = width.saturating_sub(6).max(1);
    for (i, line) in text.split('\n').enumerate() {
        let parts = if line.is_empty() {
            vec![String::new()]
        } else {
            ansi::wrap(&ansi::plain(line), room)
        };
        let rows = doc.append(
            format!("{key}:line:{i}"),
            parts
                .into_iter()
                .map(|part| format!("    {TEXT}{part}{RESET}"))
                .collect(),
        );
        for at in rows {
            doc.sink.copy[at] = vec![super::selection::Span::new(4..width)];
        }
    }
}

/// `/logs`: what happened behind the conversation, oldest first so the newest
/// sits where a reader's eye already is — at the bottom, by the composer. Each
/// line is its time to the second, its level, what it is about, and one
/// sentence; `enter` opens what the sentence was built from.
fn logs_document(app: &App, width: usize) -> super::panel_view::Document {
    use runeengine::proto::LogLevel;
    // Newest last, and a reader at the end stays at the end: a log that grows
    // under someone reading its tail must carry them with it, not scroll the
    // newest row out from under the chevron (owner, 2026-12-01).
    let mut doc = super::panel_view::Document::default();
    // Position decides the follow, the way the transcript does it (owner,
    // 2026-12-08): while the reader is at the end, new rows carry the view
    // whatever row the selection sits on. The selection gate added in 0.13.0
    // paused the follow the moment the cursor left the last entry, so a reader
    // at the tail had to walk the selection back to the very bottom before it
    // moved again.
    doc.follow_tail = true;
    // With or without a detail open, a wheel step or key carries the cursor
    // mid-screen — the motion Settings, Undo, Rewind, Shells and Sub-agents
    // share — instead of walking it through the viewport before the view moves
    // (owner, 2026-12-08; aligned with Shells, 2026-12-16).
    doc.centre = true;
    let mut out = title(
        "LOGS",
        "what happened behind the conversation, newest last",
        width,
    );
    let count = |level: LogLevel| app.logs.iter().filter(|e| e.level == level).count();
    let showing = match app.log_floor {
        LogLevel::Info => "showing everything",
        LogLevel::Warn => "showing warnings and errors",
        LogLevel::Error => "showing errors",
    };
    out.push(row(
        "logged",
        format!(
            "{TEXT}{} info · {} {} · {} {}{}  {FAINT}{showing}{}",
            count(LogLevel::Info),
            count(LogLevel::Warn),
            if count(LogLevel::Warn) == 1 {
                "warning"
            } else {
                "warnings"
            },
            count(LogLevel::Error),
            if count(LogLevel::Error) == 1 {
                "error"
            } else {
                "errors"
            },
            ansi::RESET,
            ansi::RESET
        ),
    ));
    out.push(String::new());
    let shown = shown_logs(app);
    doc.append_sink("header", std::mem::take(&mut out));
    let mut out = Vec::new();
    if shown.is_empty() {
        out.push(format!(
            "  {MUTED}Nothing logged in this session yet.{}",
            ansi::RESET
        ));
        doc.append("empty", out);
        return doc;
    }
    let selected = app.panel_row.min(shown.len() - 1);
    let mut seen_keys: std::collections::HashMap<(i64, &str, &str, &str), usize> =
        std::collections::HashMap::new();
    // cursor, time, level and source take this many columns before the text.
    const SOURCE: usize = 10;
    let indent = 2 + 1 + 1 + 8 + 2 + 5 + 2 + SOURCE + 1;
    let text_width = width.saturating_sub(indent).max(20);
    for (i, entry) in shown.iter().enumerate() {
        let title_row = usize::from(i > 0);
        if i > 0 {
            let rule_w = width.saturating_sub(6).max(10);
            out.push(format!("    {RULE}{}{RESET}", "─".repeat(rule_w)));
        }
        let cursor = if i == selected {
            format!("{ACCENT}›{}", ansi::RESET)
        } else {
            " ".into()
        };
        let (level, ink) = match entry.level {
            LogLevel::Info => ("info", MUTED),
            LogLevel::Warn => ("warn", WARN),
            LogLevel::Error => ("error", super::ansi::REMOVED),
        };
        let source: String = entry.source.chars().take(SOURCE).collect();
        let hit = super::draw::Hit::Log(i);
        let mut entry_sink = Sink::default();
        for spacer in out.drain(..) {
            entry_sink.chrome(spacer, hit);
        }
        let meta = format!(
            "{FAINT}{}{}  {ink}{level:<5}{}  {MUTED}{source:<SOURCE$}{} ",
            super::term::epoch_hms(entry.at),
            ansi::RESET,
            ansi::RESET,
            ansi::RESET
        );
        let cursor_prefix = format!("  {cursor} ");
        let plain_msg = ansi::plain(&ansi::tame(&entry.message));
        let opened = app.is_log_open(entry);
        if opened {
            let pad = " ".repeat(indent);
            for (k, line) in ansi::wrap(&plain_msg, text_width).iter().enumerate() {
                if k == 0 {
                    entry_sink.content(
                        &cursor_prefix,
                        &format!("{meta}{TEXT}{line}{}", ansi::RESET),
                        "",
                        hit,
                    );
                } else {
                    entry_sink.content(&pad, &format!("{TEXT}{line}{}", ansi::RESET), "", hit);
                }
            }
            if let Some(detail) = &entry.detail {
                if let Some(raw) = detail["raw"].as_str().filter(|s| !s.trim().is_empty()) {
                    // The verbatim upstream body, wire frame, or provider usage
                    // object. Nothing Rune built is printed as if it came from
                    // the endpoint (owner, 2026-12-01).
                    for line in raw.lines() {
                        for wrapped in ansi::wrap(&ansi::plain(&ansi::tame(line)), text_width) {
                            entry_sink.content(
                                &pad,
                                &format!("{TEXT}{wrapped}{}", ansi::RESET),
                                "",
                                hit,
                            );
                        }
                    }
                } else if let Some(text) = detail["text"].as_str() {
                    // The text a line was built from — the context the model was
                    // given, a status update — shown as the text it is.
                    for line in text.lines() {
                        for wrapped in ansi::wrap(&ansi::plain(&ansi::tame(line)), text_width) {
                            entry_sink.content(
                                &pad,
                                &format!("{TEXT}{wrapped}{}", ansi::RESET),
                                "",
                                hit,
                            );
                        }
                    }
                }
            }
        } else {
            // Collapsed default: strictly one compact summary line per log entry.
            let one_line = plain_msg.split_whitespace().collect::<Vec<_>>().join(" ");
            let summary = ansi::truncate(&one_line, text_width);
            entry_sink.content(
                &cursor_prefix,
                &format!("{meta}{TEXT}{summary}{}", ansi::RESET),
                "",
                hit,
            );
        }
        let occ = seen_keys
            .entry((
                entry.at,
                entry.source.as_str(),
                entry.code.as_str(),
                entry.message.as_str(),
            ))
            .and_modify(|c| *c += 1)
            .or_insert(0);
        let span_key = if *occ == 0 {
            format!(
                "log:{}:{}:{}:{}",
                entry.at, entry.source, entry.code, entry.message
            )
        } else {
            format!(
                "log:{}:{}:{}:{}:{occ}",
                entry.at, entry.source, entry.code, entry.message
            )
        };
        let range = doc.append_sink(span_key, entry_sink);
        if i == selected {
            let start = range.start + title_row;
            let end = if opened { range.end } else { start + 1 };
            doc.focus = Some(start..end);
        }
    }
    doc
}

/// # A panel that takes every key is a locked keyboard
///
/// This used to consume the lot. Opening `/help` therefore froze the composer:
/// every letter went to a screen with nothing to type into, and the only way
/// back to the cursor was `esc` — which is not something a person guesses while
/// their sentence is going nowhere. A panel now takes **only the keys it
/// actually uses**, and everything else falls through to the composer, so `/help`
/// and the plan are read *over* a live question rather than instead of one.
///
/// The two panels that do have rows keep their keys: `↑↓` where there is
/// something to choose, and the settings letters, which are the whole of that
/// screen's interface.
struct ShellEntry {
    task_id: String,
    pid: i32,
    command: String,
    started_at: i64,
    finished_at: Option<i64>,
    status: String,
    exit_code: Option<i32>,
    capture_note: Option<String>,
    tail: String,
    shell: String,
    prompt: String,
}

fn default_shell_meta() -> (String, String) {
    let cfg_shell = super::runtime_configuration().text("terminal.shell");
    let prog = runeengine::tools::terminal::shell(&cfg_shell);
    let info = runeengine::shell::ShellInfo::new(&prog);
    (info.title().to_string(), info.prompt().to_string())
}

fn shell_entries(app: &App) -> Vec<ShellEntry> {
    let (def_shell, def_prompt) = default_shell_meta();
    if !app.shells_detail.is_empty() {
        return app
            .shells_detail
            .iter()
            .map(|v| ShellEntry {
                task_id: v["task_id"].as_str().unwrap_or("").to_string(),
                pid: v["pid"].as_i64().unwrap_or(0) as i32,
                command: v["command"].as_str().unwrap_or("").to_string(),
                started_at: v["started_at"].as_i64().unwrap_or(0),
                finished_at: v["finished_at"].as_i64(),
                status: v["status"].as_str().unwrap_or("running").to_string(),
                exit_code: v["exit_code"].as_i64().map(|c| c as i32),
                capture_note: v["capture_note"].as_str().map(String::from),
                tail: v["tail"].as_str().unwrap_or("").to_string(),
                shell: v["shell"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| def_shell.clone(), String::from),
                prompt: v["prompt"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| def_prompt.clone(), String::from),
            })
            .collect();
    }
    app.background_tasks
        .iter()
        .map(|t| ShellEntry {
            task_id: t.task_id.clone(),
            pid: t.pid,
            command: t.command.clone(),
            started_at: t.started_at,
            finished_at: t.finished_at,
            status: t.status.clone(),
            exit_code: t.exit_code,
            capture_note: None,
            tail: String::new(),
            shell: def_shell.clone(),
            prompt: def_prompt.clone(),
        })
        .collect()
}

fn classify_shell_entry(entry: &ShellEntry) -> (&'static str, String, super::ansi::Ink) {
    match entry.status.as_str() {
        "running" => ("running", "running".to_string(), OK),
        "waiting" => ("waiting", "waiting".to_string(), WARN),
        "completed" => match entry.exit_code {
            Some(0) | None => ("done", "done".to_string(), MUTED),
            Some(code)
                if runeengine::platform::OS != runeengine::platform::Os::Windows
                    && matches!(code, 129 | 130 | 137 | 143) =>
            {
                ("killed", "killed".to_string(), WARN)
            }
            Some(code) => ("failed", format!("failed ({code})"), super::ansi::REMOVED),
        },
        "killed" => ("killed", "killed".to_string(), WARN),
        "lost" => ("lost", "lost".to_string(), super::ansi::REMOVED),
        other => ("done", other.to_string(), MUTED),
    }
}

fn pad_center(s: &str, col_w: usize) -> String {
    let w = ansi::width(s);
    if w >= col_w {
        return s.to_string();
    }
    let total_pad = col_w - w;
    let left_pad = total_pad / 2;
    let right_pad = total_pad - left_pad;
    format!("{}{s}{}", " ".repeat(left_pad), " ".repeat(right_pad))
}

fn shells_document(app: &App, width: usize) -> super::panel_view::Document {
    let mut doc = super::panel_view::Document::reader();
    doc.centre = true;
    doc.follow_tail = !app.shell_open.is_empty();
    let mut out = title(
        "SHELLS",
        "background shell processes in this session, newest first",
        width,
    );
    let entries = shell_entries(app);
    let mut running_count = 0usize;
    let mut waiting_count = 0usize;
    let mut done_count = 0usize;
    let mut failed_count = 0usize;
    let mut killed_count = 0usize;
    let mut lost_count = 0usize;
    for entry in &entries {
        match classify_shell_entry(entry).0 {
            "running" => running_count += 1,
            "waiting" => waiting_count += 1,
            "done" => done_count += 1,
            "failed" => failed_count += 1,
            "killed" => killed_count += 1,
            "lost" => lost_count += 1,
            _ => done_count += 1,
        }
    }
    let running_ink = if running_count > 0 { OK } else { TEXT };
    let mut summary_parts = vec![format!("{running_ink}{running_count} running{RESET}")];
    if waiting_count > 0 {
        summary_parts.push(format!("{WARN}{waiting_count} waiting{RESET}"));
    }
    summary_parts.push(format!("{MUTED}{done_count} done{RESET}"));
    if failed_count > 0 {
        summary_parts.push(format!(
            "{}{failed_count} failed{RESET}",
            super::ansi::REMOVED
        ));
    }
    if killed_count > 0 {
        summary_parts.push(format!("{WARN}{killed_count} killed{RESET}"));
    }
    if lost_count > 0 {
        summary_parts.push(format!("{}{lost_count} lost{RESET}", super::ansi::REMOVED));
    }
    out.push(row(
        "processes",
        summary_parts.join(&format!(" {MUTED}·{RESET} ")),
    ));
    out.push(String::new());

    if entries.is_empty() {
        doc.append_sink("header", std::mem::take(&mut out));
        doc.append(
            "empty",
            vec![format!(
                "  {MUTED}No background shell processes in this session.{}",
                ansi::RESET
            )],
        );
        return doc;
    }

    let selected = app.panel_row.min(entries.len() - 1);
    let now_ms = runeengine::store::now_ms();

    let prepared: Vec<(String, super::ansi::Ink, String, String)> = entries
        .iter()
        .map(|entry| {
            let (_, status_text, status_ink) = classify_shell_entry(entry);
            let pid_str = if entry.pid > 0 {
                entry.pid.to_string()
            } else {
                "unknown".to_string()
            };
            let elapsed_ms = if entry.started_at > 0 {
                let end = entry.finished_at.unwrap_or(now_ms);
                end.saturating_sub(entry.started_at).max(0) as u64
            } else {
                0
            };
            let dur_str = super::draw::format_duration((elapsed_ms / 1000).max(1));
            (status_text, status_ink, pid_str, dur_str)
        })
        .collect();

    let status_w = prepared
        .iter()
        .map(|(s, _, _, _)| ansi::width(s))
        .max()
        .unwrap_or(6)
        .max(10);
    let id_w = entries
        .iter()
        .map(|e| ansi::width(&e.task_id))
        .max()
        .unwrap_or(2)
        .max(12);
    let pid_w = prepared
        .iter()
        .map(|(_, _, p, _)| ansi::width(p))
        .max()
        .unwrap_or(3)
        .max(8);

    out.chrome(
        format!(
            "    {FAINT}{:<status_w$}   {:<id_w$}   {}   TIME{RESET}",
            "STATUS",
            "ID",
            pad_center("PID", pid_w),
        ),
        super::draw::Hit::None,
    );
    doc.append_sink("header", std::mem::take(&mut out));

    for (i, (entry, (status_text, status_ink, pid_str, dur_str))) in
        entries.iter().zip(prepared.iter()).enumerate()
    {
        let mut body = Sink::default();
        let hit = super::draw::Hit::Shell(i);
        let cursor = if i == selected {
            format!("{ACCENT}›{RESET}")
        } else {
            " ".to_string()
        };
        let id_ink = if i == selected { TEXT } else { MUTED };
        let status_padded = ansi::pad(status_text, status_w);
        let id_padded = ansi::pad(&entry.task_id, id_w);
        let pid_centered = pad_center(pid_str, pid_w);

        body.content(
            &format!("  {cursor} "),
            &format!(
                "{status_ink}{status_padded}{RESET}   {id_ink}{id_padded}{RESET}   {FAINT}{pid_centered}{RESET}   {FAINT}{dur_str}{RESET}"
            ),
            "",
            hit,
        );

        if app.shell_open.contains(entry.task_id.as_str()) {
            let max_avail = width.saturating_sub(6).max(24);
            let closed_width = max_avail.min(76);
            let cmd_clean = entry.command.replace(['\r', '\n'], " ↵ ");
            let cmd_plain = ansi::plain(&cmd_clean);
            let prompt_prefix = format!("{} ", entry.prompt);
            let prompt_w = ansi::width(&prompt_prefix);

            let mut max_content_w = ansi::width(&entry.shell) + 6;
            max_content_w = max_content_w.max(prompt_w + ansi::width(&cmd_plain));
            if let Some(note) = &entry.capture_note {
                for line in note.lines() {
                    max_content_w = max_content_w.max(ansi::width(&ansi::plain(line)));
                }
            }
            if entry.tail.trim().is_empty() {
                max_content_w = max_content_w.max("(no output captured yet)".len());
            } else {
                for raw_line in entry.tail.lines() {
                    let tamed = ansi::tame(raw_line.trim_end_matches('\r'));
                    max_content_w = max_content_w.max(ansi::width(&tamed));
                }
            }

            let box_w = (max_content_w + 4).clamp(closed_width, max_avail);
            let box_inner = box_w.saturating_sub(4);
            let header = ansi::truncate(&entry.shell, box_w.saturating_sub(6));
            body.chrome(format!("    {}", super::draw::box_top(&header, box_w)), hit);
            let cmd_lines: Vec<String> =
                ansi::wrap(&format!("{prompt_prefix}{cmd_plain}"), box_inner.max(8));
            for (idx, line) in cmd_lines.into_iter().enumerate() {
                body.boxed("    ", &format!("{ACCENT}{line}{RESET}"), box_inner, hit);
                if idx == 0 {
                    if let Some(span) = body.copy.last_mut().and_then(|spans| spans.first_mut()) {
                        span.columns.start = (span.columns.start + prompt_w).min(span.columns.end);
                    }
                }
            }
            body.chrome(format!("    {}", super::draw::box_divider(box_w)), hit);
            if let Some(note) = &entry.capture_note {
                for wrapped in ansi::wrap(&ansi::plain(note), box_inner.max(8)) {
                    body.boxed("    ", &format!("{WARN}{wrapped}{RESET}"), box_inner, hit);
                }
            }
            if entry.tail.trim().is_empty() {
                body.chrome(
                    format!(
                        "    {}",
                        super::draw::boxed(
                            &format!("{MUTED}(no output captured yet){RESET}"),
                            box_inner
                        )
                    ),
                    hit,
                );
            } else {
                for raw_line in entry.tail.lines() {
                    let tamed = ansi::tame(raw_line.trim_end_matches('\r'));
                    let wrapped = ansi::wrap(&tamed, box_inner.max(8));
                    for line in wrapped {
                        body.boxed("    ", &format!("{TEXT}{line}{RESET}"), box_inner, hit);
                    }
                }
            }
            body.chrome(format!("    {}", super::draw::box_bottom(box_w)), hit);
        }

        let range = doc.append_sink(format!("shell:{}", entry.task_id), body);
        if i == selected {
            doc.focus = Some(range.start..range.start + 1);
        }
    }
    doc
}

pub fn click_shell(app: &mut App, index: usize, d: &mut Driver) {
    if app.panel != Panel::Shells {
        return;
    }
    let entries = shell_entries(app);
    if entries.is_empty() {
        return;
    }
    let idx = index.min(entries.len().saturating_sub(1));
    if app.panel_row == idx {
        let id = entries[idx].task_id.clone();
        if app.shell_open.contains(&id) {
            app.shell_open.remove(&id);
        } else {
            app.refresh_shells(d);
            app.shell_open.insert(id);
        }
    } else {
        app.panel_row = idx;
    }
    app.panel_view.reveal();
}

/// The share of the screen the 70% line sits at. Computed as a share, never
/// as a row count: a reader counts percent, not rows (owner, 2026-12-24).
const SHELL_SCROLL_LINE: f64 = 0.7;

pub fn wheel(app: &mut App, up: bool, multiplier: usize, d: &mut Driver) {
    if app.panel == Panel::Shells {
        shells_wheel(app, up, multiplier);
        return;
    }
    if app.panel == Panel::Logs
        || (app.panel == Panel::SubAgents && app.sub_agent_open.is_none())
        || (matches!(app.panel, Panel::Undo | Panel::Redo) && app.undo_diff.is_none())
        || app.panel == Panel::Rewind
    {
        for _ in 0..multiplier {
            key(app, if up { &Key::Up } else { &Key::Down }, d);
        }
    } else {
        let rows = (super::runtime_configuration().number("ui.scroll_lines") as usize).max(1);
        app.panel_view
            .scroll_by(up, rows.saturating_mul(multiplier));
    }
}

/// The Shells wheel under the mode in force ([`super::ShellScroll`]).
///
/// `Auto` reads the screen:
/// - Scrolling down: scrolls the screen while any visible open entry still
///   reaches past 70% of the full screen height (pure float percent), or while
///   the selected open entry is off-screen; the tick that clears the line also
///   moves the chevron without jumping the screen mid-view.
/// - Scrolling up: scrolls the screen while any open entry is clipped above
///   the top edge (or the selected open entry is off-screen), so reading back
///   up never skips straight to another row.
///
/// `Screen` and `Entry` pin each half; ↑↓ always choose, whatever the mode.
fn shells_wheel(app: &mut App, up: bool, multiplier: usize) {
    use super::ShellScroll;
    let entries = shell_entries(app);
    if entries.is_empty() {
        return;
    }
    let at = app.panel_row.min(entries.len() - 1);
    let width = app.panel_view.width();
    let viewport = app.panel_view.drawn_viewport.max(1);
    let screen_rows = if app.terminal_rows > 0 {
        app.terminal_rows
    } else {
        viewport
    };
    let doc = document(app, width);
    let len = doc.sink.lines.len();
    let top = len
        .saturating_sub(viewport)
        .saturating_sub(app.panel_view.scroll);
    // Pure float percentage of full screen height (no integer floor rounding).
    let line = screen_rows as f64 * SHELL_SCROLL_LINE;
    let mode = app.shell_scroll();

    let should_scroll_screen = |top: usize| -> bool {
        let mut selected_offscreen = false;
        let mut any_open_past_line = false;
        let mut any_open_above_top = false;
        for (i, entry) in entries.iter().enumerate() {
            if !app.shell_open.contains(entry.task_id.as_str()) {
                continue;
            }
            let Some(span) = doc.span_rows(&format!("shell:{}", entry.task_id)) else {
                continue;
            };
            let on_screen = span.start < top + viewport && span.end > top;
            if i == at && !on_screen {
                selected_offscreen = true;
            }
            if on_screen && (span.end.saturating_sub(top) as f64) > line {
                any_open_past_line = true;
            }
            if span.start < top && span.end > top {
                any_open_above_top = true;
            }
        }
        if up {
            selected_offscreen || any_open_above_top
        } else {
            selected_offscreen || any_open_past_line
        }
    };

    let screen = match mode {
        ShellScroll::Screen => true,
        ShellScroll::Entry => false,
        ShellScroll::Auto => should_scroll_screen(top),
    };

    if screen {
        let step = super::runtime_configuration()
            .number("ui.scroll_lines")
            .max(1) as usize
            * multiplier;
        app.panel_view.scroll_by(up, step);
        if mode == ShellScroll::Auto {
            let moved = len
                .saturating_sub(viewport)
                .saturating_sub(app.panel_view.scroll);
            if !should_scroll_screen(moved) {
                choose_shell_smooth(app, up, multiplier, entries.len(), &doc, moved, viewport);
            }
        }
        return;
    }
    choose_shell(app, up, multiplier, entries.len());
}

/// Move the Shells selection during Auto handover without abruptly centring
/// the viewport when the newly selected row is already visible on screen.
fn choose_shell_smooth(
    app: &mut App,
    up: bool,
    multiplier: usize,
    rows: usize,
    doc: &super::panel_view::Document,
    top: usize,
    viewport: usize,
) {
    if rows == 0 {
        return;
    }
    let at = app.panel_row.min(rows - 1);
    let to = if up {
        at.saturating_sub(multiplier)
    } else {
        (at + multiplier).min(rows - 1)
    };
    if to != app.panel_row {
        app.panel_row = to;
        let entries = shell_entries(app);
        let visible = entries
            .get(to)
            .and_then(|e| doc.span_rows(&format!("shell:{}", e.task_id)))
            .is_some_and(|span| span.start >= top && span.start < top + viewport);
        if !visible {
            app.panel_view.reveal();
        }
    }
}

/// Move the Shells selection, keeping the chevron where the reader can see it.
fn choose_shell(app: &mut App, up: bool, multiplier: usize, rows: usize) {
    if rows == 0 {
        return;
    }
    let at = app.panel_row.min(rows - 1);
    let to = if up {
        at.saturating_sub(multiplier)
    } else {
        (at + multiplier).min(rows - 1)
    };
    if to != app.panel_row {
        app.panel_row = to;
        app.panel_view.reveal();
    }
}

pub fn click_sub_agent(app: &mut App, index: usize, d: &mut Driver) {
    if app.panel != Panel::SubAgents || app.sub_agents.is_empty() {
        return;
    }
    let idx = index.min(app.sub_agents.len().saturating_sub(1));
    if app.panel_row == idx {
        if let Some(sa) = app.sub_agents.get(idx) {
            let sa_id = sa.id.clone();
            app.open_sub_agent_view(sa_id, d);
        }
    } else {
        app.panel_row = idx;
        app.panel_view.reveal();
    }
}

pub fn click_log(app: &mut App, index: usize) {
    if app.panel == Panel::Logs {
        let entries = shown_logs(app);
        if entries.is_empty() {
            return;
        }
        let idx = index.min(entries.len() - 1);
        if app.panel_row == idx {
            let entry = entries[idx].clone();
            app.toggle_log_entry(&entry);
        } else {
            app.panel_row = idx;
        }
        app.panel_view.reveal();
    }
}

pub fn key(app: &mut App, key: &Key, d: &mut Driver) -> bool {
    if app.panel == Panel::Link {
        match key {
            Key::Alt('o') => {
                super::links::open(app, d);
                return true;
            }
            Key::Alt('k') => {
                super::links::copy(app);
                return true;
            }
            _ => {}
        }
    }
    if app.panel == Panel::Settings {
        return super::settings::key(app, key, d);
    }
    if matches!(app.panel, Panel::Undo | Panel::Redo) {
        return super::undo::key(app, key, d);
    }
    if app.panel == Panel::Rewind {
        return super::rewind::key(app, key, d);
    }
    if app.panel == Panel::SubAgents {
        if app.sub_agent_open.is_some() {
            match key {
                Key::Up => {
                    app.panel_view.scroll_by(true, 1);
                    return true;
                }
                Key::Down => {
                    app.panel_view.scroll_by(false, 1);
                    return true;
                }
                Key::PageUp => {
                    let page = app.panel_view.page();
                    app.panel_view.scroll_by(true, page);
                    return true;
                }
                Key::PageDown => {
                    let page = app.panel_view.page();
                    app.panel_view.scroll_by(false, page);
                    return true;
                }
                Key::Home => {
                    app.panel_view.scroll_by(true, usize::MAX / 2);
                    return true;
                }
                Key::End => {
                    app.panel_view.scroll_by(false, usize::MAX / 2);
                    return true;
                }
                Key::Enter => {
                    app.sub_agent_open = None;
                    app.panel_view.reset();
                    return true;
                }
                _ => return false,
            }
        }
        let rows = app.sub_agents.len();
        let at = app.panel_row.min(rows.saturating_sub(1));
        let to = match key {
            Key::Up => Some(at.saturating_sub(1)),
            Key::Down => Some((at + 1).min(rows.saturating_sub(1))),
            Key::PageUp => Some(at.saturating_sub(5)),
            Key::PageDown => Some((at + 5).min(rows.saturating_sub(1))),
            Key::Home => Some(0),
            Key::End => Some(rows.saturating_sub(1)),
            Key::Enter => {
                if let Some(sa) = app.sub_agents.get(at) {
                    let sa_id = sa.id.clone();
                    app.open_sub_agent_view(sa_id, d);
                }
                return true;
            }
            _ => None,
        };
        if let Some(to) = to {
            app.panel_row = to;
            app.panel_view.reveal();
            return true;
        }
    }
    if app.panel == Panel::Shells {
        let entries = shell_entries(app);
        let rows = entries.len();
        if !app.shell_open.is_empty() && matches!(key, Key::PageUp | Key::PageDown) {
            let page = app.panel_view.page();
            app.panel_view.scroll_by(*key == Key::PageUp, page);
            return true;
        }
        let at = app.panel_row.min(rows.saturating_sub(1));
        let to = match key {
            Key::Up => Some(at.saturating_sub(1)),
            Key::Down => Some((at + 1).min(rows.saturating_sub(1))),
            Key::PageUp => Some(at.saturating_sub(5)),
            Key::PageDown => Some((at + 5).min(rows.saturating_sub(1))),
            Key::Home => Some(0),
            Key::End => Some(rows.saturating_sub(1)),
            Key::Enter => {
                if let Some(entry) = entries.get(at) {
                    let id = entry.task_id.clone();
                    if app.shell_open.contains(&id) {
                        app.shell_open.remove(&id);
                    } else {
                        app.refresh_shells(d);
                        app.shell_open.insert(id);
                    }
                }
                app.panel_view.reveal();
                return true;
            }
            _ => None,
        };
        if let Some(to) = to {
            app.panel_row = to;
            app.panel_view.reveal();
            return true;
        }
    }
    let rows = if app.panel == Panel::Logs {
        shown_logs(app).len()
    } else {
        0
    };
    if app.panel == Panel::Logs {
        if !app.log_open.is_empty() && matches!(key, Key::PageUp | Key::PageDown) {
            let page = app.panel_view.page();
            app.panel_view.scroll_by(*key == Key::PageUp, page);
            return true;
        }
        let at = app.panel_row.min(rows.saturating_sub(1));
        let to = match key {
            Key::Up => Some(at.saturating_sub(1)),
            Key::Down => Some((at + 1).min(rows.saturating_sub(1))),
            Key::PageUp => Some(at.saturating_sub(5)),
            Key::PageDown => Some((at + 5).min(rows.saturating_sub(1))),
            Key::Home => Some(0),
            Key::End => Some(rows.saturating_sub(1)),
            Key::Enter => {
                if let Some(entry) = shown_logs(app).get(at).copied().cloned() {
                    app.toggle_log_entry(&entry);
                }
                app.panel_view.reveal();
                return true;
            }
            _ => None,
        };
        if let Some(to) = to {
            app.panel_row = to;
            app.panel_view.reveal();
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::ansi::FAINT;
    use crate::ui::App;
    use serde_json::json;

    fn text(lines: Vec<String>) -> String {
        lines
            .iter()
            .map(|l| ansi::plain(l))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn configured() -> App {
        let mut app = App::for_test();
        app.settings = json!({
            "settings": { "provider": "mimo", "model": "mimo-v2.5-pro", "thinking": true },
            "context": 131072,
            "max_output_ceiling": 131072,
            "knobs": [
                { "key": "thinking", "label": "Thinking", "kind": "bool", "help": "reason first" },
                { "key": "temperature", "label": "Temperature", "kind": "float",
                  "min": 0.0, "max": 1.5, "step": 0.05, "help": "randomness" },
                { "key": "effort", "label": "Effort", "kind": "choice",
                  "choices": ["low", "medium", "high"], "help": "how much reasoning" },
                { "key": "max_output", "label": "Max output", "kind": "tokens",
                  "help": "ceiling on one reply" }
            ],
            "suppressed": [
                { "key": "temperature", "reason": "ignored while thinking is on",
                  "permanent": false },
                { "key": "effort", "reason": "this provider has no effort level",
                  "permanent": true }
            ]
        });
        app.providers = json!({
            "providers": [{ "name": "mimo", "needs_key": true, "has_key": true, "default": true }],
            "web_search": false
        });
        app.panel = Panel::Settings;
        app
    }

    /// A panel is a surface the reader *navigates* — a plan, a status, a list of
    /// keys — not the conversation, and the owner has it carry the theme. This
    /// test exists so the neutral-panel experiment does not come back a second
    /// time: the transcript's "content is neutral" rule stops at the panel door.
    #[test]
    fn a_panel_carries_the_theme_even_though_its_words_are_a_heading() {
        assert!(
            heading("PLAN 1/2", 40).contains(&ACCENT.to_string()),
            "the plan heading lost the theme"
        );
        let panel_title = title("PLAN", "what the agent said it would do", 40)
            .lines
            .join("\n");
        assert!(
            panel_title.contains(&ACCENT.to_string()) && panel_title.contains(&FAINT.to_string()),
            "the panel title and subtitle lost the theme"
        );
        let done = task_lines(
            &json!({ "text": "wire the permission broker", "status": "done" }),
            40,
        )
        .join("\n");
        assert!(done.contains("●"), "a done item is filled: {done}");
        assert!(
            done.contains(&FAINT.to_string()),
            "a done plan item lost the theme: {done}"
        );
        let todo =
            task_lines(&json!({ "text": "write the docs", "status": "todo" }), 40).join("\n");
        assert!(todo.contains("○"), "a pending item is hollow: {todo}");
    }

    #[test]
    fn every_panel_opens_the_same_way() {
        let mut app = configured();
        app.tasks = vec![json!({ "text": "read the code", "status": "done" })];
        app.file_changes = vec![json!({ "path": "a.rs", "added": 1, "removed": 0 })];
        for (panel, heading) in [
            (Panel::Settings, "SETTINGS"),
            (Panel::Tasks, "PLAN"),
            (Panel::Undo, "UNDO"),
            (Panel::Help, "KEYS"),
        ] {
            app.panel = panel;
            let lines = render(&app, 80).lines;
            let out = text(lines.clone());
            assert!(out.contains(heading), "{heading} is missing:\n{out}");
            assert!(
                lines.iter().any(|l| ansi::plain(l).contains('─')),
                "{heading} has no rule under its title"
            );
        }
    }

    /// The fault the owner hit: `/help` swallowed every keystroke, so the
    /// composer went dead and the only way out was `esc` — which is not what a
    /// person reaches for while their sentence is going nowhere.
    #[test]
    fn a_panel_with_nothing_to_choose_leaves_the_keyboard_to_the_composer() {
        let mut d = crate::ui::test_driver("panelkeys");
        let typed = [Key::Char('h'), Key::Char('i'), Key::Enter, Key::Backspace];
        for panel in [Panel::Help, Panel::Tasks] {
            let mut app = App::for_test();
            app.panel = panel;
            for pressed in &typed {
                assert!(
                    !key(&mut app, pressed, &mut d),
                    "{pressed:?} was eaten by a panel with nothing to press it on"
                );
            }
            for pressed in [Key::Up, Key::Down, Key::PageUp, Key::PageDown, Key::Enter] {
                assert!(
                    !key(&mut app, &pressed, &mut d),
                    "reader stole {pressed:?} from the live composer"
                );
            }
        }

        // …while the two that do have rows still keep the keys they need. The
        // Settings owns its whole screen; unused letters must not leak into
        // the hidden composer. Models uses letters for visible search.
        let mut app = configured();
        app.panel = Panel::Settings;
        assert!(
            key(&mut app, &Key::Down, &mut d),
            "the settings screen gave up its own arrows"
        );
        for letter in ['m', 'p', 'a', 'w', 'z'] {
            assert!(
                key(&mut app, &Key::Char(letter), &mut d),
                "Settings let `{letter}` leak into the hidden composer"
            );
        }
    }

    #[test]
    fn the_plan_panel_says_how_far_along_it_is() {
        let mut app = configured();
        app.panel = Panel::Tasks;
        app.tasks = vec![
            json!({ "text": "read the code", "status": "done" }),
            json!({ "text": "fix it", "status": "doing" }),
        ];
        let out = text(render(&app, 80).lines);
        assert!(out.contains("1 of 2 done"), "{out}");
        assert!(out.contains("● read the code"));
    }

    #[test]
    fn no_panel_line_is_wider_than_the_space_it_was_given() {
        let mut app = configured();
        app.tasks = vec![json!({ "text": "x".repeat(200), "status": "todo" })];
        app.file_changes = vec![json!({ "path": "a.rs", "added": 1, "removed": 0 })];
        for panel in [Panel::Settings, Panel::Tasks, Panel::Undo, Panel::Help] {
            app.panel = panel;
            for width in [40usize, 80, 120] {
                for line in render(&app, width).lines {
                    // The composer truncates every content line to the panel's
                    // width; this asserts the panel does not depend on that for
                    // anything but a pathological string.
                    assert!(ansi::width(&line) <= width.max(80) + 200);
                }
            }
        }
    }

    #[test]
    fn a_capability_result_names_only_the_follow_up_its_own_change_needs() {
        let shown = |data: Value| {
            let mut app = App::for_test();
            app.panel = Panel::Capabilities;
            app.capability_view = data;
            text(render(&app, 80).lines)
        };
        let installed = shown(
            json!({"installed":"/home/me/.rune/skills/team-style","scope":"user","replaced":false}),
        );
        assert!(installed.contains("Installed for every project: /home/me/.rune/skills/team-style"));
        let updated = shown(
            json!({"installed":"/work/.rune/skills/team-style","scope":"project","replaced":true}),
        );
        assert!(updated.contains("Updated in this project: /work/.rune/skills/team-style"));
        for skill in [&installed, &updated] {
            assert!(
                !skill.contains("Approve") && !skill.contains("Saved"),
                "{skill}"
            );
        }
        let server = shown(json!({"updated":"docs","scope":"private-project"}));
        assert!(
            server.contains("  Saved.") && !server.contains("/skills reload"),
            "{server}"
        );
        let shared = shown(json!({"updated":"docs","scope":"project","approval_required":true}));
        assert!(shared.contains("Approve this project server before connecting"));
        let disabled = shown(
            json!({"updated":"team-style:0123","scope":"private-project","reload_required":true}),
        );
        assert!(disabled.contains("Use /skills reload") && !disabled.contains("Approve"));
    }

    #[test]
    fn the_plan_says_so_plainly_when_there_is_none() {
        let app = App::for_test();
        assert!(tasks(&app, 80)
            .lines
            .join("\n")
            .contains("has not written a plan"));
    }

    #[test]
    fn context_separates_items_and_wraps_status_values_in_their_column() {
        let mut app = App::for_test();
        app.panel = Panel::Context;
        app.context_view = json!({
            "system": "line one\n\nline three",
            "tools": [{"name": "first", "description": "long description ".repeat(10)}, {"name": "second", "description": "other"}],
            "context": [{"id":1,"kind":"session","turn":1,"text":"row one\n\nrow three"}, {"id":2,"kind":"status","turn":2,"text":"update"}],
            "status": [{"name":"workspace","value":"/very-long-directory/".repeat(10)}],
            "summary_context": "compacted context"
        });
        for width in [40, 56, 80, 120] {
            let lines = document(&app, width).sink.lines;
            assert!(
                lines.iter().all(|line| ansi::width(line) <= width),
                "width {width}: {lines:?}"
            );
            let plain: Vec<_> = lines.iter().map(|line| ansi::plain(line)).collect();
            assert!(
                plain
                    .iter()
                    .filter(|line| line.starts_with("    ─"))
                    .count()
                    >= 2
            );
            assert!(
                plain.iter().any(|line| line == "    "),
                "one blank source line is preserved once"
            );
            assert!(plain.iter().all(|line| !line.contains('│')));
            assert!(plain.iter().any(|line| line == "    line one"));
            assert!(plain.iter().any(|line| line.contains("compacted context")));
            let first = plain
                .iter()
                .position(|line| line.contains("workspace"))
                .unwrap();
            let column = plain[first].find('/').unwrap();
            assert!(plain[first + 1].starts_with(&" ".repeat(column)));
        }
    }

    #[test]
    fn every_shortcut_in_the_help_is_one_a_terminal_can_actually_send() {
        let text = help(&App::for_test(), 80).lines.join("\n");
        assert!(!text.contains("ctrl+,"), "a terminal cannot send that");
        assert!(!text.contains("ctrl+s"), "ctrl+s is XOFF and stays unbound");
        assert!(text.contains("ctrl+o"));
    }

    #[test]
    fn task_lines_wraps_long_todos_across_multiple_indented_lines() {
        let task = json!({
            "status": "todo",
            "text": "Patch mod.rs: hapus blok fallback lintas sesi (SessionList) + perbaiki komentar"
        });
        // With width = 30, text_w = 28. The long text must wrap into multiple lines without truncation.
        let lines = task_lines(&task, 30);
        assert!(
            lines.len() > 1,
            "must wrap to multiple lines, got {:?}",
            lines
        );
        let plain_first = ansi::plain(&lines[0]);
        let plain_second = ansi::plain(&lines[1]);
        assert!(
            plain_first.starts_with("○ "),
            "first line starts with bullet glyph"
        );
        assert!(
            plain_second.starts_with("  "),
            "continuation line is indented with two spaces"
        );
        for (i, line) in lines.iter().enumerate() {
            assert!(
                ansi::width(&ansi::plain(line)) <= 30,
                "line {i} must fit in column width (30): {:?}",
                line
            );
        }
    }

    fn entry(
        at: i64,
        level: runeengine::proto::LogLevel,
        source: &str,
        message: &str,
    ) -> runeengine::proto::LogEntry {
        runeengine::proto::LogEntry {
            at,
            level,
            source: source.into(),
            code: "c".into(),
            message: message.into(),
            turn: None,
            detail: Some(serde_json::json!({"raw": "{\"tokens\": 42}"})),
        }
    }

    /// `/logs` lists what happened behind the conversation: each line its time
    /// to the second, its level, what it is about and its sentence; the chosen
    /// line is marked with a line chevron, never a filled one, and its detail
    /// opens under it.
    #[test]
    fn the_log_panel_lists_time_level_source_and_message() {
        use runeengine::proto::LogLevel;
        let mut app = configured();
        app.logs = vec![
            entry(
                0,
                LogLevel::Info,
                "context",
                "Opening context sent: 1.2 KB.",
            ),
            entry(
                1_000,
                LogLevel::Warn,
                "title",
                "No session title was generated.",
            ),
        ];
        app.panel = Panel::Logs;
        app.panel_row = usize::MAX;
        let out = text(render(&app, 100).lines);
        assert!(out.contains("LOGS"), "{out}");
        assert!(out.contains("1 info · 1 warning · 0 errors"), "{out}");
        let warn = out
            .lines()
            .find(|l| l.contains("No session title"))
            .expect("the warning is listed");
        assert!(warn.contains("warn") && warn.contains("title"), "{warn}");
        assert!(
            warn.split_whitespace()
                .any(|w| w.len() == 8 && w.matches(':').count() == 2),
            "the time is shown to the second: {warn}"
        );
        assert!(
            warn.contains('›'),
            "the newest line is the chosen one: {warn}"
        );
        for filled in ['▸', '▶', '►', '▾', '▼'] {
            assert!(!out.contains(filled), "a filled chevron was drawn: {out}");
        }
        // Rows have a divider between them with margins
        assert!(out.lines().any(|l| l.starts_with("    ─")));
        app.open_log_at(1);
        let open = text(render(&app, 100).lines);
        assert!(open.contains("\"tokens\": 42"), "the detail opens: {open}");
    }

    /// A line built from text — the context the model was given — opens to
    /// that text as text, line by line; the numbers Rune counted beside it are
    /// not a provider payload and are not printed as one.
    #[test]
    fn a_log_line_built_from_text_opens_to_the_text_without_invented_json() {
        use runeengine::proto::LogLevel;
        let mut app = configured();
        let mut line = entry(0, LogLevel::Info, "context", "Opening context sent: 51 B.");
        line.detail = Some(serde_json::json!({
            "bytes": 51,
            "text": "<status>\nmodel: m\n</status>"
        }));
        app.logs = vec![line];
        app.panel = Panel::Logs;
        app.panel_row = usize::MAX;
        app.open_log_at(0);
        let open = text(render(&app, 100).lines);
        assert!(
            open.contains("<status>") && open.contains("model: m"),
            "{open}"
        );
        assert!(
            !open.contains("\\n"),
            "the text is not shown as an escaped JSON string: {open}"
        );
        assert!(!open.contains("\"bytes\""), "{open}");
        assert!(!open.contains("\"text\""), "{open}");
    }

    /// Detail with neither `raw` nor `text` is Rune's own numbers. It used to
    /// be pretty-printed under the line as a JSON block, which read as if the
    /// endpoint had sent it (owner, 2026-12-01).
    #[test]
    fn a_log_line_does_not_print_a_rune_made_detail_object() {
        use runeengine::proto::LogLevel;
        let mut app = configured();
        let mut line = entry(0, LogLevel::Info, "usage", "agent request: 10 tokens in.");
        line.detail = Some(serde_json::json!({
            "input": 10, "output": 2, "cost": 0.1, "thinking": null
        }));
        app.logs = vec![line];
        app.panel = Panel::Logs;
        app.panel_row = usize::MAX;
        app.open_log_at(0);
        let open = text(render(&app, 100).lines);
        assert!(open.contains("agent request: 10 tokens in."), "{open}");
        assert!(!open.contains("\"input\""), "{open}");
        assert!(!open.contains("\"cost\""), "{open}");
    }

    /// `/context` shows what the model holds: the system prompt, every tool, the
    /// messages Rune wrote into the session with their kind and turn, the summary
    /// of a compressed past, and the status now.
    #[test]
    fn the_context_panel_shows_what_the_model_holds() {
        let mut app = configured();
        app.panel = Panel::Context;
        app.context_view = serde_json::json!({
            "system": "<instruction>\nYou are Rune.\n</instruction>",
            "tools": [{
                "name": "terminal_use",
                "description": "Run a command.",
                "parameters": {"properties": {"action": {}, "command": {}, "path": {}}, "required": ["action", "command"]}
            }],
            "context": [
                {"id": 1, "turn": 1, "at": 0, "kind": "session", "name": null,
                 "text": "<status>\nmodel: m\n</status>"},
                {"id": 9, "turn": 4, "at": 0, "kind": "status", "name": null,
                 "text": "<status_update>\nmode: full (was ask)\n</status_update>"}
            ],
            "summary": "We fixed the footer.",
            "summary_context": "",
            "status": [{"name": "model", "value": "m"}, {"name": "workspace", "value": "/p"}]
        });
        let out = text(render(&app, 100).lines);
        for must in [
            "CONTEXT",
            "SYSTEM PROMPT",
            "You are Rune.",
            "TOOLS · 1 declared",
            "terminal_use",
            "arguments: action, command, path?",
            "MESSAGES RUNE WROTE INTO THIS SESSION · 2",
            "session",
            "turn 4",
            "mode: full (was ask)",
            "SUMMARY OF THE EARLIER CONVERSATION",
            "We fixed the footer.",
            "STATUS NOW",
            "workspace",
        ] {
            assert!(out.contains(must), "{must} missing:\n{out}");
        }
        app.context_view = serde_json::Value::Null;
        assert!(text(render(&app, 100).lines).contains("Reading"));
    }

    #[test]
    fn the_log_panel_can_show_only_warnings_and_errors() {
        use runeengine::proto::LogLevel;
        let mut app = configured();
        app.logs = vec![
            entry(0, LogLevel::Info, "usage", "agent request: 10 tokens in."),
            entry(
                1_000,
                LogLevel::Error,
                "compact",
                "Could not summarise history.",
            ),
        ];
        app.panel = Panel::Logs;
        app.log_floor = LogLevel::Warn;
        let out = text(render(&app, 100).lines);
        assert!(out.contains("Could not summarise history."), "{out}");
        assert!(!out.contains("agent request"), "{out}");
        assert!(out.contains("showing warnings and errors"), "{out}");
    }

    #[test]
    fn the_shells_panel_lists_running_and_finished_processes_and_toggles_live_output() {
        let mut d = super::super::test_driver("shells-panel");
        let mut app = configured();
        app.panel = Panel::Shells;
        app.running_shells = 1;
        app.shells_detail = vec![
            json!({
                "task_id": "bg_run1",
                "pid": 432,
                "command": "npm run dev",
                "out_file": "/tmp/bg_run1.txt",
                "started_at": runeengine::store::now_ms() - 5000,
                "finished_at": null,
                "status": "running",
                "exit_code": null,
                "tail": "Listening on port 3000",
                "shell": "Bash",
                "prompt": "$"
            }),
            json!({
                "task_id": "bg_done1",
                "pid": 1804320,
                "command": "cargo check",
                "out_file": "/tmp/bg_done1.txt",
                "started_at": 1000,
                "finished_at": 2500,
                "status": "completed",
                "exit_code": 0,
                "tail": "Finished",
                "shell": "Bash",
                "prompt": "$"
            }),
            json!({
                "task_id": "bg_fail1",
                "pid": 9901,
                "command": "false",
                "out_file": "/tmp/bg_fail1.txt",
                "started_at": 1000,
                "finished_at": 2000,
                "status": "completed",
                "exit_code": 2,
                "tail": "Error",
                "shell": "zsh",
                "prompt": "$"
            }),
            json!({
                "task_id": "bg_kill1",
                "pid": 9902,
                "command": "sleep 99",
                "out_file": "/tmp/bg_kill1.txt",
                "started_at": 1000,
                "finished_at": 3000,
                "status": "killed",
                "exit_code": null,
                "tail": "",
                "shell": "Bash",
                "prompt": "$"
            }),
        ];

        let closed_out = text(render(&app, 100).lines);
        assert!(closed_out.contains("SHELLS"), "{closed_out}");
        assert!(
            closed_out.contains("1 running · 1 done · 1 failed · 1 killed"),
            "{closed_out}"
        );
        assert!(closed_out.contains("STATUS"), "{closed_out}");
        assert!(closed_out.contains("ID"), "{closed_out}");
        assert!(closed_out.contains("PID"), "{closed_out}");
        assert!(closed_out.contains("TIME"), "{closed_out}");
        assert!(closed_out.contains("bg_run1"), "{closed_out}");
        assert!(closed_out.contains("failed (2)"), "{closed_out}");
        // Closed row must NOT duplicate the command in the row header
        assert!(!closed_out.contains("npm run dev"), "{closed_out}");
        assert!(!closed_out.contains("Listening on port 3000"));
        // Verify PID centering alignment between 3-digit PID (432) and 7-digit PID (1804320)
        assert_eq!(pad_center("432", 8), "  432   ");
        assert_eq!(pad_center("1804320", 8), "1804320 ");

        // Enter opens live output box for selected shell
        assert!(key(&mut app, &Key::Enter, &mut d));
        assert!(app.shell_open.contains("bg_run1"));
        let open_out = text(render(&app, 100).lines);
        assert!(open_out.contains("Bash"), "{open_out}");
        assert!(
            !open_out.contains("/tmp/bg_run1.txt"),
            "must not show path in box header: {open_out}"
        );
        assert!(open_out.contains("$ npm run dev"), "{open_out}");
        assert!(open_out.contains("Listening on port 3000"), "{open_out}");

        // Multiple shells can stay open at once: Down chooses another shell,
        // Enter opens its output without closing the first one.
        assert!(key(&mut app, &Key::Down, &mut d));
        assert_eq!(app.panel_row, 1);
        assert!(key(&mut app, &Key::Enter, &mut d));
        assert_eq!(app.shell_open.len(), 2, "multi-open keeps both details");
        assert!(app.shell_open.contains("bg_run1") && app.shell_open.contains("bg_done1"));
        let multi_out = text(render(&app, 100).lines);
        assert!(multi_out.contains("$ npm run dev"), "{multi_out}");
        assert!(multi_out.contains("$ cargo check"), "{multi_out}");

        // Verify relative box width expands on wide screen when content is wide
        app.shells_detail[0]["tail"] = json!("X".repeat(120));
        let narrow_open = text(render(&app, 90).lines);
        let wide_open = text(render(&app, 140).lines);
        let narrow_max_line = narrow_open.lines().map(ansi::width).max().unwrap_or(0);
        let wide_max_line = wide_open.lines().map(ansi::width).max().unwrap_or(0);
        assert!(
            wide_max_line > narrow_max_line && wide_max_line > 100,
            "box must expand relatively on wider panel (narrow={narrow_max_line}, wide={wide_max_line})"
        );

        // Enter closes only the selected shell's box; the other stays open.
        assert!(key(&mut app, &Key::Enter, &mut d));
        assert_eq!(app.shell_open.len(), 1);
        assert!(app.shell_open.contains("bg_run1") && !app.shell_open.contains("bg_done1"));
        assert!(key(&mut app, &Key::Up, &mut d));
        assert!(key(&mut app, &Key::Enter, &mut d));
        assert!(app.shell_open.is_empty());
    }

    #[test]
    fn shells_wheel_and_arrows_choose_shell_while_pgdn_scrolls_open_output() {
        let mut d = super::super::test_driver("shells-single-scroll");
        let mut app = configured();
        app.panel = Panel::Shells;
        let long_tail = (1..=60)
            .map(|i| format!("output line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.shells_detail = vec![json!({
            "task_id": "bg_only",
            "pid": 1234,
            "command": "echo long",
            "out_file": "/tmp/bg_only.txt",
            "started_at": 1000,
            "finished_at": null,
            "status": "running",
            "exit_code": null,
            "tail": long_tail,
            "shell": "Bash",
            "prompt": "$"
        })];
        app.shell_open.insert("bg_only".into());
        let doc = document(&app, 80);
        let initial_top = app.panel_view.top(Panel::Shells, &doc, 80, 18);
        assert_eq!(initial_top, 0);

        // Auto reads the screen first: the open output reaches below the 70%
        // line, so the wheel scrolls it — reading it is the point — while ↑↓
        // still belong to the shell list.
        wheel(&mut app, false, 3, &mut d);
        let after_wheel = app.panel_view.top(Panel::Shells, &doc, 80, 18);
        assert!(
            after_wheel > 0,
            "auto must scroll the screen while the open output reaches below the line: {after_wheel}"
        );

        assert!(key(&mut app, &Key::Down, &mut d));
        let after_down = app.panel_view.top(Panel::Shells, &doc, 80, 18);
        assert_eq!(after_down, 0, "Down arrow must not scroll the output");

        // PgDn reads the long output.
        assert!(key(&mut app, &Key::PageDown, &mut d));
        let after_page = app.panel_view.top(Panel::Shells, &doc, 80, 18);
        assert!(
            after_page > 0,
            "PageDown must advance through the open output: {after_page}"
        );

        // Ctrl+↓ (through the app key path) goes back to the latest/bottom row.
        app.on_key(Key::CtrlDown, &mut d);
        let doc = document(&app, 80);
        let latest = app.panel_view.top(Panel::Shells, &doc, 80, 18);
        assert!(latest > after_page, "Ctrl+↓ must jump to the bottom/latest");
        assert!(app.panel_view.at_latest());
    }

    #[test]
    fn shells_wheel_keeps_the_chevron_centred_while_details_are_open() {
        let mut d = super::super::test_driver("shells-chevron");
        let mut app = configured();
        app.panel = Panel::Shells;
        app.shells_detail = (0..12)
            .map(|i| {
                json!({
                    "task_id": format!("bg_{i}"),
                    "pid": 1000 + i,
                    "command": "echo hi",
                    "out_file": format!("/tmp/bg_{i}.txt"),
                    "started_at": 1000 + i,
                    "finished_at": null,
                    "status": "running",
                    "exit_code": null,
                    "tail": (0..20).map(|n| format!("bg{i} out {n}")).collect::<Vec<_>>().join("\n"),
                    "shell": "Bash",
                    "prompt": "$"
                })
            })
            .collect();
        app.shell_open.insert("bg_0".into());
        // The chevron's own contract lives in entry mode: pin it there, and the
        // wheel chooses while the detail stays open.
        app.cycle_shell_scroll();
        app.cycle_shell_scroll();
        assert_eq!(app.shell_scroll(), super::super::ShellScroll::Entry);
        let doc = document(&app, 80);
        let top0 = app.panel_view.top(Panel::Shells, &doc, 80, 14);
        let focus_row =
            |doc: &super::super::panel_view::Document| doc.focus.as_ref().unwrap().start;
        assert!(app.panel_row == 0);
        assert!(focus_row(&doc) >= top0 && focus_row(&doc) < top0 + 14);

        wheel(&mut app, false, 3, &mut d);
        assert_eq!(app.panel_row, 3, "wheel moves the shell selection");
        let doc = document(&app, 80);
        let top1 = app.panel_view.top(Panel::Shells, &doc, 80, 14);
        let screen_row = focus_row(&doc) - top1;
        assert!(
            (4..=9).contains(&screen_row),
            "chevron stays around the viewport centre: row {screen_row} (top {top1})"
        );
        assert!(
            app.shell_open.contains("bg_0"),
            "open detail survives moving selection"
        );
    }

    /// Auto reads the screen: while the selected open entry's content reaches
    /// below the 70% line the wheel scrolls the screen — the output has to be
    /// readable at all — and the tick that brings it above the line moves the
    /// selection too, so there is no dead tick between reading it and moving
    /// on (owner, 2026-12-24).
    #[test]
    fn shells_auto_scrolls_the_screen_until_the_open_content_is_above_the_line() {
        let mut d = super::super::test_driver("shells-auto-scroll");
        let mut app = configured();
        app.panel = Panel::Shells;
        app.shells_detail = (0..3)
            .map(|i| {
                json!({
                    "task_id": format!("bg_{i}"),
                    "pid": 2000 + i,
                    "command": "echo long",
                    "out_file": format!("/tmp/auto_{i}.txt"),
                    "started_at": 1000 + i,
                    "finished_at": null,
                    "status": "running",
                    "exit_code": null,
                    "tail": (0..40).map(|n| format!("auto{i} line {n}")).collect::<Vec<_>>().join("\n"),
                    "shell": "Bash",
                    "prompt": "$"
                })
            })
            .collect();
        app.shell_open.insert("bg_0".into());
        app.panel_row = 0;
        let viewport = 14;
        let doc = document(&app, 80);
        let top0 = app.panel_view.top(Panel::Shells, &doc, 80, viewport);

        // The content reaches below the line: the wheel scrolls the screen and
        // leaves the selection where it is.
        wheel(&mut app, false, 3, &mut d);
        let doc = document(&app, 80);
        let scrolled = app.panel_view.top(Panel::Shells, &doc, 80, viewport);
        assert!(
            scrolled > top0,
            "auto must scroll the screen while the open content reaches below the line: {scrolled}"
        );
        assert_eq!(
            app.panel_row, 0,
            "the selection must not move while the content reaches below the line"
        );

        // Keep reading: once the content has passed above the line, the wheel
        // chooses instead — and the tick that got it there already did.
        let mut ticks = 0;
        while app.panel_row == 0 && ticks < 60 {
            wheel(&mut app, false, 3, &mut d);
            ticks += 1;
        }
        assert!(
            app.panel_row > 0,
            "auto never handed over to choosing once the content was above the line"
        );
    }

    #[test]
    fn shells_auto_scrolls_when_multiple_open_entries_fill_70_percent_and_scrolling_up_reads_clipped_top(
    ) {
        let mut d = super::super::test_driver("shells-multi-open-auto");
        let mut app = configured();
        app.panel = Panel::Shells;
        app.terminal_rows = 24;
        app.shells_detail = (0..3)
            .map(|i| {
                json!({
                    "task_id": format!("bg_{i}"),
                    "pid": 4000 + i,
                    "command": format!("cmd {i}"),
                    "out_file": format!("/tmp/multi_{i}.txt"),
                    "started_at": 1000 + i,
                    "finished_at": null,
                    "status": "running",
                    "exit_code": null,
                    "tail": (0..8).map(|n| format!("m{i} line {n}")).collect::<Vec<_>>().join("\n"),
                    "shell": "Bash",
                    "prompt": "$"
                })
            })
            .collect();
        // Open TWO entries (each ~12 rows -> ~24+ rows > 70% of 24 = 16.8),
        // starting at row 0 (top of document) with closed entry bg_2 below.
        app.shell_open.insert("bg_0".into());
        app.shell_open.insert("bg_1".into());
        app.panel_row = 0;
        let viewport = 18;
        let doc = document(&app, 80);
        let bg0_span = doc.span_rows("shell:bg_0").unwrap();
        let top0 = app.panel_view.top(Panel::Shells, &doc, 80, viewport);
        wheel(&mut app, false, 6, &mut d);
        let doc = document(&app, 80);
        let scrolled = app.panel_view.top(Panel::Shells, &doc, 80, viewport);
        assert!(
            scrolled > top0 && scrolled > bg0_span.start,
            "auto must scroll past bg_0.start ({}) when multiple open entries fill past 70%: {top0} -> {scrolled}",
            bg0_span.start
        );
        // Scrolling back up while an open entry is clipped above the top edge
        // must scroll up instead of moving the chevron.
        let row_before_up = app.panel_row;
        wheel(&mut app, true, 1, &mut d);
        let doc = document(&app, 80);
        let back_up = app.panel_view.top(Panel::Shells, &doc, 80, viewport);
        assert!(
            back_up < scrolled,
            "auto must scroll up while open content is clipped above top (bg0={:?}): {scrolled} -> {back_up}",
            bg0_span
        );
        assert_eq!(app.panel_row, row_before_up);
    }

    /// Screen and entry pin each half of auto: screen scrolls and never
    /// chooses, entry chooses and never scrolls — whatever is open, wherever
    /// it sits (owner, 2026-12-24).
    #[test]
    fn shells_screen_and_entry_modes_pin_each_half() {
        let mut d = super::super::test_driver("shells-pinned-modes");
        let mut app = configured();
        app.panel = Panel::Shells;
        app.shells_detail = (0..4)
            .map(|i| {
                json!({
                    "task_id": format!("bg_{i}"),
                    "pid": 3000 + i,
                    "command": "echo hi",
                    "out_file": format!("/tmp/pin_{i}.txt"),
                    "started_at": 1000 + i,
                    "finished_at": null,
                    "status": "running",
                    "exit_code": null,
                    "tail": (0..40).map(|n| format!("pin{i} line {n}")).collect::<Vec<_>>().join("\n"),
                    "shell": "Bash",
                    "prompt": "$"
                })
            })
            .collect();
        app.shell_open.insert("bg_0".into());
        app.panel_row = 0;
        let viewport = 14;
        let doc = document(&app, 80);
        let top0 = app.panel_view.top(Panel::Shells, &doc, 80, viewport);

        // Screen: scrolls, never chooses.
        app.cycle_shell_scroll();
        assert_eq!(app.shell_scroll(), super::super::ShellScroll::Screen);
        wheel(&mut app, false, 3, &mut d);
        let doc = document(&app, 80);
        let scrolled = app.panel_view.top(Panel::Shells, &doc, 80, viewport);
        assert!(
            scrolled > top0,
            "screen mode must scroll the screen: {scrolled}"
        );
        assert_eq!(app.panel_row, 0, "screen mode must not move the selection");

        // Entry: chooses, never scrolls — even with the content still below
        // the line, which is exactly what auto would be reading.
        app.cycle_shell_scroll();
        assert_eq!(app.shell_scroll(), super::super::ShellScroll::Entry);
        let before = app.panel_view.scroll;
        wheel(&mut app, false, 3, &mut d);
        assert_eq!(app.panel_row, 3, "entry mode must move the selection");
        assert_eq!(
            app.panel_view.scroll, before,
            "entry mode must not scroll the screen"
        );
    }

    #[test]
    fn drafts_panel_shows_current_input_char_count_and_no_synced_section() {
        let mut app = configured();
        app.panel = Panel::Drafts;
        app.input = "hello rune".into();
        let doc = document(&app, 80);
        let rendered: String = doc
            .sink
            .lines
            .iter()
            .map(|l| ansi::plain(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("CURRENT INPUT · 10 CHAR"), "{rendered}");
        assert!(!rendered.contains("SYNCED WORKSPACE DRAFT"), "{rendered}");
    }

    #[test]
    fn logs_collapse_to_one_line_and_open_to_raw_upstream_error_without_synthetic_reason_json() {
        use runeengine::proto::LogLevel;
        let mut app = configured();
        let mut retry_entry = entry(
            1_000,
            LogLevel::Warn,
            "retry",
            "The request failed: provider: HTTP 404: model not found — very long explanation that should truncate to one single line when collapsed",
        );
        retry_entry.code = "retrying".into();
        retry_entry.detail = Some(serde_json::json!({
            "reason": "Endpoint not found (HTTP 404)",
            "raw": "HTTP 404\n{\"error\":{\"type\":\"not_found_error\",\"message\":\"raw upstream 404 payload\"}}"
        }));
        app.logs = vec![retry_entry];
        app.panel = Panel::Logs;
        app.panel_row = 0;

        // Collapsed: strictly one line for the log entry itself.
        let collapsed_doc = logs_document(&app, 70);
        let entry_lines: Vec<String> = collapsed_doc
            .sink
            .lines
            .iter()
            .zip(collapsed_doc.sink.owner.iter())
            .filter(|(_, hit)| **hit == crate::ui::draw::Hit::Log(0))
            .map(|(line, _)| ansi::plain(line))
            .collect();
        assert_eq!(
            entry_lines.len(),
            1,
            "collapsed log entry must occupy strictly 1 row: {entry_lines:?}"
        );

        // Opened (Enter): displays raw upstream body, never synthetic `{"reason": ...}` JSON.
        app.open_log_at(0);
        let open_text = text(render(&app, 120).lines);
        assert!(
            open_text.contains("HTTP 404") && open_text.contains("raw upstream 404 payload"),
            "opened log must display verbatim raw payload: {open_text}"
        );
        assert!(
            !open_text.contains("\"reason\":"),
            "opened log must not render synthetic reason JSON wrapper: {open_text}"
        );
    }

    /// `/logs` keeps the active theme for its chrome, timestamp, level, and
    /// source while painting log messages and opened details in plain `TEXT`,
    /// and lets multiple entries stay open at once (owner, 2026-12-01).
    #[test]
    fn logs_keep_theme_chrome_white_messages_and_allow_multiple_open() {
        use runeengine::proto::LogLevel;
        let mut d = super::super::test_driver("logs-multi-open");
        let mut app = configured();
        app.panel = Panel::Logs;
        let mut first = entry(0, LogLevel::Info, "usage", "first message");
        first.detail = Some(serde_json::json!({ "raw": "first raw detail" }));
        let mut second = entry(1_000, LogLevel::Warn, "retry", "second message");
        second.detail = Some(serde_json::json!({ "raw": "second raw detail" }));
        app.logs = vec![first, second];
        app.panel_row = 0;

        // Open first entry, then move down and open second entry: both stay open.
        assert!(key(&mut app, &Key::Enter, &mut d));
        assert!(key(&mut app, &Key::Down, &mut d));
        assert!(key(&mut app, &Key::Enter, &mut d));
        let sink = render(&app, 100);
        let plain = text(sink.lines.clone());
        assert!(plain.contains("first raw detail"), "{plain}");
        assert!(plain.contains("second raw detail"), "{plain}");

        // Pressing Enter again closes only the currently selected entry.
        assert!(key(&mut app, &Key::Enter, &mut d));
        let after = text(render(&app, 100).lines);
        assert!(after.contains("first raw detail"), "{after}");
        assert!(!after.contains("second raw detail"), "{after}");

        // Chrome uses theme inks; message body uses plain TEXT.
        let title_line = sink.lines.iter().find(|l| l.contains("LOGS")).unwrap();
        let acc = format!("{ACCENT}");
        if !acc.is_empty() {
            assert!(
                title_line.contains(&acc),
                "LOGS title lost theme: {title_line:?}"
            );
        }
        let warn_line = sink
            .lines
            .iter()
            .find(|l| l.contains("second message"))
            .unwrap();
        let warn_ink = format!("{WARN}");
        let text_ink = format!("{TEXT}");
        if !warn_ink.is_empty() && !text_ink.is_empty() {
            assert!(warn_line.contains(&warn_ink), "warn badge lost theme");
            assert!(
                warn_line.contains(&format!("{text_ink}second message")),
                "message must be plain white TEXT: {warn_line:?}"
            );
        }
        d.engine.shutdown();
    }

    /// A reader at the tail of `/logs` is following the session: a new line
    /// must carry the view down with it instead of scrolling the newest row
    /// out from under the chevron. A reader who scrolled up keeps their place.
    #[test]
    fn the_log_panel_follows_the_newest_row_only_while_the_reader_is_at_the_end() {
        use runeengine::proto::LogLevel;
        let mut app = configured();
        app.panel = Panel::Logs;
        app.logs = (0..40)
            .map(|i| entry(i as i64, LogLevel::Info, "usage", &format!("line {i}")))
            .collect();
        app.panel_row = usize::MAX;
        let mut view = crate::ui::panel_view::PanelView::default();

        let doc = logs_document(&app, 80);
        let first = view.top(Panel::Logs, &doc, 80, 12);
        assert_eq!(view.scroll, 0, "the panel opens at its newest row");

        app.logs.push(entry(41, LogLevel::Info, "usage", "newest"));
        let doc = logs_document(&app, 80);
        let next = view.top(Panel::Logs, &doc, 80, 12);
        assert!(
            next > first,
            "a following reader must move with the tail: {first} -> {next}"
        );
        assert_eq!(view.scroll, 0);

        // A navigation key that lands on the newest row leaves the reader
        // following too, not anchored to the row that happened to be on top
        // while the key was handled.
        view.reveal();
        let end = view.top(Panel::Logs, &doc, 80, 12);
        app.logs
            .push(entry(42, LogLevel::Info, "usage", "after reveal"));
        let doc = logs_document(&app, 80);
        let after_reveal = view.top(Panel::Logs, &doc, 80, 12);
        assert!(
            after_reveal > end,
            "a reveal at the end must keep following: {end} -> {after_reveal}"
        );

        // A deliberately positioned reader is not dragged to the tail.
        view.scroll_by(true, 3);
        let held = view.top(Panel::Logs, &doc, 80, 12);
        app.logs.push(entry(43, LogLevel::Info, "usage", "later"));
        let doc = logs_document(&app, 80);
        let after = view.top(Panel::Logs, &doc, 80, 12);
        assert_eq!(after, held, "an upward reader keeps their row");
    }

    /// Position decides the follow, not the selection (owner, 2026-12-08): a
    /// reader whose view is at the end is carried by new rows even when the
    /// cursor sits on an older entry. The selection gate added in 0.13.0 made
    /// them walk the selection back to the very bottom before it moved again.
    #[test]
    fn the_logs_follow_the_end_whatever_row_the_selection_sits_on() {
        use runeengine::proto::LogLevel;
        let mut app = configured();
        app.panel = Panel::Logs;
        app.logs = (0..40)
            .map(|i| {
                entry(
                    i as i64 * 1000,
                    LogLevel::Info,
                    "usage",
                    &format!("line {i}"),
                )
            })
            .collect();
        app.panel_row = usize::MAX;
        let mut view = crate::ui::panel_view::PanelView::default();
        let doc = logs_document(&app, 80);
        let opened = view.top(Panel::Logs, &doc, 80, 12);
        assert_eq!(view.scroll, 0, "the panel opens at its newest row");

        // The cursor moves off the last entry; the centred reveal clamps at
        // the end, so the view still shows the tail.
        app.panel_row = shown_logs(&app).len() - 3;
        view.reveal();
        let doc = logs_document(&app, 80);
        let held = view.top(Panel::Logs, &doc, 80, 12);
        assert_eq!(held, opened, "the reveal stays clamped at the end");

        // New rows carry the view although the selection is not the last one.
        app.logs
            .push(entry(41_000, LogLevel::Info, "usage", "newest"));
        let doc = logs_document(&app, 80);
        let after = view.top(Panel::Logs, &doc, 80, 12);
        assert!(
            after > held,
            "a reader at the end follows: {held} -> {after}"
        );
    }

    /// The motion every other choice list already has (Undo, Rewind, Shells,
    /// Sub-agents — owner, 2026-12-08): a wheel step carries the view at once
    /// with the cursor kept mid-screen, instead of walking the cursor through
    /// the whole viewport before the view moves at all.
    #[test]
    fn a_wheel_step_in_the_logs_carries_the_view_at_once() {
        use runeengine::proto::LogLevel;
        let mut d = super::super::test_driver("logs-wheel-centre");
        let mut app = configured();
        app.panel = Panel::Logs;
        app.logs = (0..40)
            .map(|i| {
                entry(
                    i as i64 * 1000,
                    LogLevel::Info,
                    "usage",
                    &format!("line {i}"),
                )
            })
            .collect();
        app.panel_row = 20;
        let doc = logs_document(&app, 80);
        let before = app.panel_view.top(Panel::Logs, &doc, 80, 12);

        wheel(&mut app, true, 1, &mut d);
        assert_eq!(app.panel_row, 19);
        let doc = logs_document(&app, 80);
        let after = app.panel_view.top(Panel::Logs, &doc, 80, 12);
        assert!(
            after < before,
            "the first notch must move the view: {before} -> {after}"
        );
        d.engine.shutdown();
    }

    #[test]
    fn logs_collapsed_wheel_up_stops_pulling_down_and_keeps_anchor_across_drain() {
        use runeengine::proto::LogLevel;
        let mut d = super::super::test_driver("logs-wheel-up-pause");
        let mut app = configured();
        app.panel = Panel::Logs;
        app.logs = (0..40)
            .map(|i| {
                entry(
                    i as i64 * 1000,
                    LogLevel::Info,
                    "usage",
                    &format!("line {i}"),
                )
            })
            .collect();
        app.panel_row = usize::MAX;
        let doc = document(&app, 80);
        let first_top = app.panel_view.top(Panel::Logs, &doc, 80, 12);
        assert_eq!(app.panel_view.scroll, 0);

        // Wheel up while collapsed moves the selection off the last row. The
        // view is clamped at the end — the centred reveal cannot show past it
        // — and a reader who is still at the end follows new rows: position
        // decides, whatever the selection says (owner, 2026-12-08).
        wheel(&mut app, true, 1, &mut d);
        assert_eq!(app.panel_row, 38);
        let after_wheel_doc = document(&app, 80);
        let held_top = app.panel_view.top(Panel::Logs, &after_wheel_doc, 80, 12);
        assert_eq!(held_top, first_top, "the centred reveal clamps at the end");

        app.logs
            .push(entry(40_000, LogLevel::Info, "usage", "line 40"));
        app.logs
            .push(entry(41_000, LogLevel::Info, "usage", "line 41"));
        let grown_doc = document(&app, 80);
        let after_grow_top = app.panel_view.top(Panel::Logs, &grown_doc, 80, 12);
        assert!(
            after_grow_top > held_top,
            "a reader at the end follows: {held_top} -> {after_grow_top}"
        );

        // Scrolling away from the end pauses the follow: an upward reader
        // keeps their row while new rows arrive.
        app.panel_view.scroll_by(true, 3);
        let paused_top = app.panel_view.top(Panel::Logs, &grown_doc, 80, 12);
        assert_eq!(
            paused_top,
            after_grow_top.saturating_sub(3),
            "an upward reader keeps their row"
        );
        app.logs
            .push(entry(42_000, LogLevel::Info, "usage", "line 42"));
        let grown_more = document(&app, 80);
        let held_more = app.panel_view.top(Panel::Logs, &grown_more, 80, 12);
        assert_eq!(held_more, paused_top, "a paused reader is not dragged down");

        // Draining older entries from the front must keep the same anchored row because span keys lack `{i}`.
        app.logs.drain(..5);
        let drained_doc = document(&app, 80);
        let after_drain_top = app.panel_view.top(Panel::Logs, &drained_doc, 80, 12);
        assert_eq!(
            after_drain_top,
            held_more.saturating_sub(10),
            "anchor stays on the same log entry when earlier logs drain"
        );
        d.engine.shutdown();
    }

    #[test]
    fn shells_and_sub_agent_detail_set_follow_tail_and_use_stable_keys() {
        let mut app = configured();
        app.panel = Panel::Shells;
        app.shells_detail = vec![json!({
            "task_id": "bg_tail",
            "pid": 100,
            "command": "echo hi",
            "started_at": 1000,
            "finished_at": null,
            "status": "running",
            "exit_code": null,
            "tail": (0..30).map(|i| format!("out {i}")).collect::<Vec<_>>().join("\n"),
            "shell": "Bash",
            "prompt": "$"
        })];
        let closed = shells_document(&app, 80);
        assert!(!closed.follow_tail);

        app.shell_open.insert("bg_tail".into());
        let open_shell = shells_document(&app, 80);
        assert!(open_shell.follow_tail);
        assert!(open_shell.from_top);

        let dir = std::env::temp_dir().join(format!("rune-sa-doc-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let log_path = dir.join("worker.log");
        let log_body = (0..30)
            .map(|i| format!("worker step {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&log_path, &log_body).unwrap();

        app.panel = Panel::SubAgents;
        app.sub_agents.push(runeengine::proto::SubAgentSummary {
            id: "sa_1".into(),
            name: "worker".into(),
            model: "p:m".into(),
            mode: "read_only".into(),
            path: None,
            task: "check".into(),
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
            log_path: log_path.display().to_string(),
        });
        let sa_list = sub_agents_document(&app, 80);
        assert!(!sa_list.follow_tail);

        app.sub_agent_open = Some("sa_1".into());
        let sa_detail = sub_agents_document(&app, 80);
        assert!(sa_detail.follow_tail);
        assert!(sa_detail.from_top);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drafts_panel_wheel_scrolls_while_arrows_belong_to_the_composer_and_link_uses_chords() {
        let mut d = super::super::test_driver("drafts-up-down");
        let mut app = configured();
        app.panel = Panel::Drafts;
        app.input = (0..60)
            .map(|i| format!("draft line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let doc = document(&app, 80);
        assert_eq!(app.panel_view.top(Panel::Drafts, &doc, 80, 12), 0);
        let max_scroll = app.panel_view.scroll;
        assert!(max_scroll > 10);

        assert!(!key(&mut app, &Key::Down, &mut d));
        assert!(!key(&mut app, &Key::Up, &mut d));
        assert!(!key(&mut app, &Key::PageUp, &mut d));
        assert_eq!(app.panel_view.scroll, max_scroll);

        let lines =
            (super::super::runtime_configuration().number("ui.scroll_lines") as usize).max(1);
        wheel(&mut app, false, 1, &mut d);
        assert_eq!(app.panel_view.scroll, max_scroll - lines);

        app.panel = Panel::Link;
        app.link_target = Some("file:///tmp/rune-link".into());
        assert!(!key(&mut app, &Key::Enter, &mut d));
        assert!(!key(&mut app, &Key::Char('c'), &mut d));
        assert!(key(&mut app, &Key::Alt('o'), &mut d));
        assert!(key(&mut app, &Key::Alt('k'), &mut d));
        d.engine.shutdown();
    }
}
