//! What the non-interactive commands print.
//!
//! Dual-mode by design: minimalist, theme-aware typography on an interactive
//! TTY via [`crate::ui::cli_ui`], and clean, greppable plain text (or raw JSON
//! for `-skills`/`-mcp`) when piped or run with `--no-color`. Every function
//! here formats the protocol's own JSON, so the terminal and a GUI are
//! formatting the same answer rather than two.

use runeengine::Command;
use serde_json::Value;

use crate::args::{SandboxCmd, Session, Storage};
use crate::driver::Driver;
use crate::ui::ansi::{self, ACCENT, BOLD, CODE, FAINT, MUTED, OK, REMOVED, RESET, TEXT, WARN};
use crate::ui::cli_ui::{self, Badge};
use crate::ui::{banner, markdown, theme};

/// Colour, unless this is a pipe or `--no-color`.
fn tint(colour: ansi::Ink, text: &str) -> String {
    if cli_ui::is_rich() {
        format!("{colour}{text}{RESET}")
    } else {
        text.to_string()
    }
}

fn dim(text: &str) -> String {
    tint(MUTED, text)
}

pub fn version() {
    if !cli_ui::is_rich() {
        println!("rune {}", runeengine::DISPLAY_VERSION);
        return;
    }
    theme::init();
    println!(
        "\n  {ACCENT}{BOLD}❯{RESET} {BOLD}{TEXT}rune{RESET}  {ACCENT}{}{RESET}\n  {MUTED}Atoryn Studio · local coding agent{RESET}\n",
        runeengine::DISPLAY_VERSION
    );
}

pub fn help() {
    if !cli_ui::is_rich() {
        print!("{}", crate::args::USAGE);
        return;
    }
    theme::init();
    print!("{}", render_help_rich(cli_ui::cols()));
}

fn render_help_rich(width: usize) -> String {
    let mut out = String::new();
    let ver = runeengine::DISPLAY_VERSION;

    if width >= 68 {
        let logo = banner::logo(theme::current_theme());
        let meta: [&str; 6] = [
            "",
            &format!("{BOLD}{TEXT}rune{RESET}  {ACCENT}{ver}{RESET}"),
            &format!("{MUTED}a local coding agent that runs on this machine{RESET}"),
            "",
            &format!("{FAINT}rune [dir]  ·  rune -p \"…\"  ·  rune -session{RESET}"),
            "",
        ];
        out.push('\n');
        for (idx, row) in logo.iter().enumerate() {
            let right = meta.get(idx).copied().unwrap_or("");
            if right.is_empty() {
                out.push_str(&format!("  {row}\n"));
            } else {
                out.push_str(&format!("  {row}   {right}\n"));
            }
        }
    } else {
        out.push_str(&cli_ui::header(
            "rune",
            Some(&format!("{ver} · local coding agent")),
            width,
            true,
        ));
    }

    let cmd_line = |cmd: &str, args_hint: &str, desc: &str| -> String {
        let left_plain_w = ansi::width(cmd)
            + if args_hint.is_empty() {
                0
            } else {
                1 + ansi::width(args_hint)
            };
        let col_w = 36usize;
        let pad = col_w.saturating_sub(left_plain_w).max(2);
        let styled_left = if args_hint.is_empty() {
            format!("{ACCENT}{cmd}{RESET}")
        } else {
            format!("{ACCENT}{cmd}{RESET} {CODE}{args_hint}{RESET}")
        };
        format!("  {styled_left}{}{MUTED}{desc}{RESET}\n", " ".repeat(pad))
    };

    out.push_str(&cli_ui::section("Usage", width, true));
    out.push('\n');
    out.push_str(&cmd_line(
        "rune",
        "[dir]",
        "open the workspace here (or in dir)",
    ));
    out.push_str(&cmd_line(
        "rune -p",
        "\"fix the login bug\"",
        "run one prompt and exit",
    ));

    out.push_str(&cli_ui::section("Sessions", width, true));
    out.push('\n');
    out.push_str(&cmd_line(
        "rune -session",
        "",
        "interactive session picker (or list in pipe)",
    ));
    out.push_str(&cmd_line("rune -resume", "<id>", "resume a session by id"));
    out.push_str(&cmd_line(
        "rune -session rename",
        "<id> <title>",
        "rename a session",
    ));
    out.push_str(&cmd_line(
        "rune -session delete",
        "<id>",
        "permanently delete a session",
    ));

    out.push_str(&cli_ui::section("Provider & Model", width, true));
    out.push('\n');
    out.push_str(&cmd_line(
        "rune -provider list",
        "",
        "list connections (models, search, fetch) and presets",
    ));
    out.push_str(&cmd_line(
        "rune -provider add",
        "<name> -key <k>",
        "add and verify a provider [-preset|-base|-model]",
    ));
    out.push_str(&cmd_line(
        "rune -provider key",
        "<name> <key>",
        "add an API key to a connection's ring",
    ));
    out.push_str(&cmd_line(
        "rune -provider keys",
        "<name>",
        "list that provider's keys, masked",
    ));
    out.push_str(&cmd_line(
        "rune -provider dropkey",
        "<name> <n>",
        "remove key number <n>",
    ));
    out.push_str(&cmd_line(
        "rune -provider default",
        "<name>",
        "set active default provider",
    ));
    out.push_str(&cmd_line(
        "rune -provider remove",
        "<name>",
        "remove provider configuration",
    ));
    out.push_str(&cmd_line(
        "rune -provider test",
        "<name>",
        "send a test request to verify it works",
    ));
    out.push_str(&cmd_line(
        "rune -provider models",
        "<name>",
        "query provider for available models",
    ));
    out.push_str(&cmd_line(
        "rune -provider dryrun",
        "<name> [m]",
        "show request payload without sending",
    ));
    out.push_str(&cmd_line(
        "rune -provider timeout",
        "<n> <secs>",
        "call timeout in seconds (`default` to clear)",
    ));
    out.push_str(&cmd_line(
        "rune -provider new-store",
        "--yes",
        "set an unreadable key store aside, start anew",
    ));
    out.push_str(&cmd_line(
        "rune -model list",
        "",
        "list available models for current provider",
    ));
    out.push_str(&cmd_line(
        "rune -model set",
        "<id>",
        "set active model for workspace",
    ));
    out.push_str(&cmd_line(
        "rune -settings",
        "",
        "what is in force for this workspace",
    ));
    out.push_str(&cmd_line(
        "rune -set",
        "<key>=<value>",
        "temperature, top_p, max_output, thinking, …",
    ));

    out.push_str(&cli_ui::section("Capabilities", width, true));
    out.push('\n');
    out.push_str(&cmd_line(
        "rune -skills",
        "[list|show|enable|…]",
        "manage skills (install, disable, reload)",
    ));
    out.push_str(&cmd_line(
        "rune -mcp",
        "[list|add|approve|…]",
        "manage MCP servers (validate, test, token)",
    ));
    out.push_str(&format!(
        "  {FAINT}Add --scope user|project|private-project to configuration changes; --json for raw JSON.{RESET}\n"
    ));

    out.push_str(&cli_ui::section("Storage & Sandbox", width, true));
    out.push('\n');
    out.push_str(&cmd_line(
        "rune -storage",
        "",
        "every project folder: path, size, sessions",
    ));
    out.push_str(&cmd_line(
        "rune -storage prune",
        "",
        "delete what belonged to projects that are gone",
    ));
    out.push_str(&cmd_line(
        "rune -sandbox",
        "[reset|setup]",
        "inspect or reset Windows sandbox entries",
    ));

    out.push_str(&cli_ui::section("Tools, Config & Diagnostics", width, true));
    out.push('\n');
    out.push_str(&cmd_line(
        "rune -tools",
        "",
        "the tools the agent is offered",
    ));
    out.push_str(&cmd_line(
        "rune -config",
        "[show|check|defaults]",
        "inspect, format, set, reset, or explain rune.toml",
    ));
    out.push_str(&cmd_line(
        "rune -doctor",
        "",
        "check keys, sandbox and connectivity",
    ));
    out.push_str(&cmd_line(
        "rune -host",
        "",
        "line-delimited JSON, for a GUI frontend",
    ));
    out.push_str(&cmd_line(
        "rune -version",
        "| -help",
        "show version or help screen",
    ));

    out.push_str(&cli_ui::section("Global Flags", width, true));
    out.push('\n');
    out.push_str(&cmd_line("-project", "<dir>", "act on this workspace"));
    out.push_str(&cmd_line("-db", "<path>", "use another engine database"));
    out.push_str(&cmd_line(
        "-read-only",
        "",
        "offer no tool that can change anything",
    ));
    out.push_str(&cmd_line(
        "--no-color",
        "",
        "print without colour (or set NO_COLOR)",
    ));
    out.push_str(&cmd_line(
        "--json",
        "",
        "print raw JSON for -skills and -mcp",
    ));
    out.push_str(&cmd_line(
        "-script",
        "<file>",
        "replay a recorded model script",
    ));

    out.push_str(&cli_ui::section("Keys (Interactive)", width, true));
    out.push('\n');
    out.push_str(&format!(
        "  {CODE}ctrl+o{RESET} {MUTED}session panel{RESET}   {CODE}ctrl+r{RESET} {MUTED}expand all{RESET}   {CODE}tab{RESET} {MUTED}permission mode{RESET}\n"
    ));
    out.push_str(&format!(
        "  {CODE}ctrl+g{RESET} {MUTED}settings{RESET}        {CODE}ctrl+t{RESET} {MUTED}plan{RESET}         {CODE}/undo{RESET} {MUTED}undo history{RESET}\n"
    ));
    out.push_str(&format!(
        "  {CODE}ctrl+c{RESET} {MUTED}stop / quit{RESET}     {CODE}esc{RESET} {MUTED}close{RESET}           {CODE}/help{RESET} {MUTED}commands{RESET}\n\n"
    ));
    out
}

pub fn tools(out: &Value) {
    let items = out["tools"].as_array().map(|v| v.as_slice()).unwrap_or(&[]);
    let rich = cli_ui::is_rich();
    if !rich {
        for tool in items {
            let name = tool["name"].as_str().unwrap_or("?");
            let writes = tool["mutates"].as_bool().unwrap_or(false);
            println!(
                "{:<14} {}  {}",
                name,
                if writes { "changes" } else { "reads  " },
                tool["description"]
                    .as_str()
                    .unwrap_or("")
                    .lines()
                    .next()
                    .unwrap_or("")
            );
        }
        return;
    }

    let width = cli_ui::cols();
    let reads: Vec<&Value> = items
        .iter()
        .filter(|t| !t["mutates"].as_bool().unwrap_or(false))
        .collect();
    let writes: Vec<&Value> = items
        .iter()
        .filter(|t| t["mutates"].as_bool().unwrap_or(false))
        .collect();

    print!(
        "{}",
        cli_ui::header(
            "Tools",
            Some(&format!(
                "{} total · {} read-only · {} mutating",
                items.len(),
                reads.len(),
                writes.len()
            )),
            width,
            true
        )
    );

    let render_group = |title: &str, group: &[&Value], badge: Badge| {
        if group.is_empty() {
            return;
        }
        println!("{}", cli_ui::section(title, width, true));
        let name_w = group
            .iter()
            .map(|t| t["name"].as_str().unwrap_or("?").len())
            .max()
            .unwrap_or(10)
            .max(12);
        let desc_budget = width.saturating_sub(name_w + 8).max(20);
        for t in group {
            let name = t["name"].as_str().unwrap_or("?");
            let first = t["description"]
                .as_str()
                .unwrap_or("")
                .lines()
                .next()
                .unwrap_or("");
            let desc = ansi::truncate(first, desc_budget);
            println!("{}", cli_ui::status_row(badge, name, &desc, name_w, true));
        }
    };

    render_group("Read-only", &reads, Badge::Info);
    render_group("Modifies workspace", &writes, Badge::Warn);
    println!();
}

fn format_session_branch_info(s: &Value) -> String {
    let branches = s["branches"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let active_branch = s["active_branch"]
        .as_str()
        .filter(|b| !b.is_empty())
        .or_else(|| {
            branches
                .iter()
                .find(|b| b["active"].as_bool() == Some(true))
                .and_then(|b| b["branch_id"].as_str())
        })
        .unwrap_or("main");
    let active_label = branches
        .iter()
        .find(|b| {
            b["branch_id"].as_str() == Some(active_branch) || b["active"].as_bool() == Some(true)
        })
        .and_then(|b| b["label"].as_str())
        .map(|l| if l == "primary session" { "current" } else { l })
        .filter(|l| !l.is_empty() && *l != active_branch);
    let branch_count = s["branch_count"]
        .as_u64()
        .or_else(|| (!branches.is_empty()).then_some(branches.len() as u64))
        .unwrap_or(1)
        .max(1);
    let mut parts = match active_label {
        Some(label) => format!("branch {active_branch} ({label})"),
        None => format!("branch {active_branch}"),
    };
    if branch_count > 1 {
        parts.push_str(&format!(" · {branch_count} branches"));
    }
    parts
}

pub fn session(
    d: &mut Driver,
    what: Session,
    project: Option<std::path::PathBuf>,
) -> Result<(), String> {
    let rich = cli_ui::is_rich();
    match what {
        Session::List => {
            let here = crate::driver::workspace(project).ok();
            let out = d.call(|id| Command::SessionList {
                id,
                project: here.clone(),
            })?;
            let list = out["sessions"].as_array().cloned().unwrap_or_default();
            if list.is_empty() {
                if rich {
                    println!(
                        "{}",
                        cli_ui::empty_state(
                            "No sessions yet.",
                            "Run `rune` to start a new session.",
                            true
                        )
                    );
                } else {
                    println!("No sessions yet.");
                }
                return Ok(());
            }
            for s in list {
                let size_bytes = s["size_bytes"].as_u64().unwrap_or(0);
                let size_str = crate::ui::picker::format_session_size(size_bytes);
                let branch_info = format_session_branch_info(&s);
                println!(
                    "{:>5}  {:>8}  {:<35} {}  {}",
                    s["id"].as_i64().unwrap_or(0),
                    size_str,
                    s["title"].as_str().unwrap_or("(untitled)"),
                    dim(&branch_info),
                    dim(s["project"].as_str().unwrap_or(""))
                );
            }
        }
        Session::Rename { id: session, title } => {
            d.call(|id| Command::SessionRename {
                id,
                session,
                title: title.clone(),
            })?;
            if rich {
                println!(
                    "{}",
                    cli_ui::notice(
                        Badge::Ok,
                        &format!("Renamed session #{session} to {title:?}."),
                        true
                    )
                );
            } else {
                println!("Renamed session {session} to {title:?}.");
            }
        }
        Session::Delete { id: session } => {
            d.call(|id| Command::SessionDelete { id, session })?;
            if rich {
                println!(
                    "{}",
                    cli_ui::notice(
                        Badge::Ok,
                        &format!("Deleted session #{session}, its undo history, and its scratch."),
                        true
                    )
                );
            } else {
                println!("Deleted session {session}, its undo history and its scratch.");
            }
        }
    }
    Ok(())
}

/// What the sandbox left on disk, and taking it back (`rune -sandbox`).
pub fn sandbox(what: SandboxCmd) -> Result<(), String> {
    use runeengine::platform::{self, Os};
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();
    if let SandboxCmd::AccountSetup { ref path } = what {
        return platform::setup_sandbox_account(path);
    }
    let kernel = match platform::OS {
        Os::Linux => Some("Landlock"),
        Os::MacOs => Some("Seatbelt"),
        Os::Windows => None,
    };
    if let Some(kernel) = kernel {
        let verb = match what {
            SandboxCmd::List => "show",
            SandboxCmd::Reset | SandboxCmd::AccountSetup { .. } => "take back",
            SandboxCmd::Setup => "set up",
        };
        if rich {
            print!("{}", cli_ui::header("Sandbox", Some(kernel), width, true));
            println!(
                "{}",
                cli_ui::notice(
                    Badge::Ok,
                    &format!(
                        "Nothing to {verb}: {kernel} confines commands in the kernel and leaves nothing on disk."
                    ),
                    true
                )
            );
            println!();
        } else {
            println!(
                "Nothing to {verb}: {kernel} confines a command in the kernel and leaves nothing on disk."
            );
        }
        return Ok(());
    }
    let home = runeengine::store::Db::home_dir().map_err(|e| e.to_string())?;
    let ledger = runeengine::sandbox::grants_ledger(&home);
    let entries = |n: usize| if n == 1 { "entry" } else { "entries" };
    match what {
        SandboxCmd::AccountSetup { ref path } => {
            return platform::setup_sandbox_account(path);
        }
        SandboxCmd::Setup => {
            platform::set_up_sandbox_account()?;
            let msg = "Rune's sandbox account is set up: confined commands run under it from their next session.";
            if rich {
                println!("{}", cli_ui::notice(Badge::Ok, msg, true));
            } else {
                println!("{msg}");
            }
        }
        SandboxCmd::List => {
            let recorded = platform::recorded_grants(&ledger)
                .map_err(|e| format!("{}: {e}", ledger.display()))?;
            if recorded.is_empty() {
                if rich {
                    print!(
                        "{}",
                        cli_ui::header("Sandbox", Some("Windows"), width, true)
                    );
                    println!(
                        "{}",
                        cli_ui::empty_state(
                            "No access entry of Rune's sandbox is on disk.",
                            "",
                            true
                        )
                    );
                    println!();
                } else {
                    println!("No access entry of Rune's sandbox is on disk.");
                }
                return Ok(());
            }
            if rich {
                print!(
                    "{}",
                    cli_ui::header(
                        "Sandbox",
                        Some(&format!("{} {}", recorded.len(), entries(recorded.len()))),
                        width,
                        true
                    )
                );
                let rows: Vec<Vec<String>> = recorded
                    .iter()
                    .map(|e| {
                        let access = if e.write {
                            tint(WARN, "write")
                        } else {
                            dim("read")
                        };
                        vec![access, e.path.display().to_string()]
                    })
                    .collect();
                print!(
                    "{}",
                    cli_ui::table(&["Access", "Path"], &rows, &[false, false], width, true)
                );
                println!(
                    "\n{}\n",
                    cli_ui::hint("Take every access entry back: rune -sandbox reset", true)
                );
            } else {
                for entry in &recorded {
                    let access = if entry.write { "write" } else { "read" };
                    println!("{access:<5}  {}", entry.path.display());
                }
                println!(
                    "\n{} access {} let Rune's confined commands in. Take them back: rune -sandbox reset",
                    recorded.len(),
                    entries(recorded.len())
                );
            }
        }
        SandboxCmd::Reset => {
            let forgotten = platform::forget_grants(&ledger)
                .map_err(|e| format!("{}: {e}", ledger.display()))?;
            let taken = format!(
                "Took back {} access {}.",
                forgotten.removed,
                entries(forgotten.removed)
            );
            if rich {
                println!("{}", cli_ui::notice(Badge::Ok, &taken, true));
            } else {
                println!("{taken}");
            }
            if forgotten.absent > 0 {
                let msg = format!(
                    "{} more {} gone already.",
                    forgotten.absent,
                    if forgotten.absent == 1 { "was" } else { "were" }
                );
                if rich {
                    println!("{}", cli_ui::hint(&msg, true));
                } else {
                    println!("{msg}");
                }
            }
            for (entry, why) in &forgotten.kept {
                if rich {
                    println!(
                        "{}",
                        cli_ui::status_row(
                            Badge::Warn,
                            "kept",
                            &format!("{}: {why}", entry.path.display()),
                            6,
                            true
                        )
                    );
                } else {
                    println!("kept {}: {why}", entry.path.display());
                }
            }
            if !forgotten.kept.is_empty() {
                let msg = "What was kept stays recorded; run the reset again to retry.";
                if rich {
                    println!("{}", cli_ui::hint(msg, true));
                } else {
                    println!("{msg}");
                }
            }
            if let Err(err) = platform::remove_sandbox_account() {
                eprintln!("warning: sandbox account cleanup: {err}");
            }
            let tail = "A Rune still running lets its commands in again at their next start.";
            if rich {
                println!("{}", cli_ui::hint(tail, true));
            } else {
                println!("{tail}");
            }
        }
    }
    Ok(())
}

pub fn storage(d: &mut Driver, what: Storage) -> Result<(), String> {
    use runeengine::proto::{StorageFolder, StoragePruned};
    let out = d.call(|id| Command::StorageList { id })?;
    let folders: Vec<StorageFolder> =
        serde_json::from_value(out["folders"].clone()).map_err(|e| e.to_string())?;
    let size = runeengine::media::human;
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();

    let show_plain = |folder: &StorageFolder| {
        let state = if folder.present { "present" } else { "missing" };
        println!(
            "{:>9}  {:>3} {}  {}  {}",
            size(folder.bytes),
            folder.sessions,
            if folder.sessions == 1 {
                "session "
            } else {
                "sessions"
            },
            state,
            folder.project
        );
        println!("{:>34}projects/{}", "", folder.folder);
    };

    let render_table = |items: &[&StorageFolder], max_bytes: u64| {
        let show_bar = width >= 88;
        let rows: Vec<Vec<String>> = items
            .iter()
            .map(|f| {
                let status = if f.present {
                    format!("{} {}", Badge::Active.styled(true), dim("present"))
                } else {
                    format!("{} {}", Badge::Warn.styled(true), tint(WARN, "missing"))
                };
                let mut row = vec![size(f.bytes), f.sessions.to_string(), status];
                if show_bar {
                    let ratio = if max_bytes > 0 {
                        f.bytes as f64 / max_bytes as f64
                    } else {
                        0.0
                    };
                    row.push(cli_ui::bar(ratio, 10, true));
                }
                row.push(f.project.clone());
                row
            })
            .collect();
        if show_bar {
            print!(
                "{}",
                cli_ui::table(
                    &["Size", "Sess", "Status", "Share", "Project"],
                    &rows,
                    &[true, true, false, false, false],
                    width,
                    true
                )
            );
        } else {
            print!(
                "{}",
                cli_ui::table(
                    &["Size", "Sess", "Status", "Project"],
                    &rows,
                    &[true, true, false, false],
                    width,
                    true
                )
            );
        }
    };

    match what {
        Storage::List => {
            if folders.is_empty() {
                if rich {
                    print!("{}", cli_ui::header("Storage", None, width, true));
                    println!(
                        "{}",
                        cli_ui::empty_state(
                            "No project folders yet.",
                            "Open a workspace with `rune` to create one.",
                            true
                        )
                    );
                    println!();
                } else {
                    println!("No project folders yet.");
                }
                return Ok(());
            }
            let total: u64 = folders.iter().map(|f| f.bytes).sum();
            let missing = folders.iter().filter(|f| !f.present).count();
            if rich {
                let folder_word = if folders.len() == 1 {
                    "folder"
                } else {
                    "folders"
                };
                print!(
                    "{}",
                    cli_ui::header(
                        "Storage",
                        Some(&format!(
                            "{} · {} {folder_word}",
                            size(total),
                            folders.len()
                        )),
                        width,
                        true
                    )
                );
                let refs: Vec<&StorageFolder> = folders.iter().collect();
                let max_b = folders.iter().map(|f| f.bytes).max().unwrap_or(0);
                render_table(&refs, max_b);
                if missing > 0 {
                    let msg = if missing == 1 {
                        "1 folder belongs to a path that no longer exists — clean up with `rune -storage prune`".to_string()
                    } else {
                        format!("{missing} folders belong to paths that no longer exist — clean up with `rune -storage prune`")
                    };
                    println!("\n{}", cli_ui::notice(Badge::Warn, &msg, true));
                }
                println!();
            } else {
                for folder in &folders {
                    show_plain(folder);
                }
                println!(
                    "\n{} in {} project {}.",
                    size(total),
                    folders.len(),
                    if folders.len() == 1 {
                        "folder"
                    } else {
                        "folders"
                    }
                );
                match missing {
                    0 => {}
                    1 => println!("1 belongs to a path that no longer exists: rune -storage prune"),
                    n => println!("{n} belong to paths that no longer exist: rune -storage prune"),
                }
            }
        }
        Storage::Prune => {
            let gone: Vec<&StorageFolder> = folders.iter().filter(|f| !f.present).collect();
            if gone.is_empty() {
                let msg = "Nothing to prune: every project folder's path still exists.";
                if rich {
                    println!("{}", cli_ui::notice(Badge::Ok, msg, true));
                } else {
                    println!("{msg}");
                }
                return Ok(());
            }
            let sessions: usize = gone.iter().map(|f| f.sessions).sum();
            let bytes: u64 = gone.iter().map(|f| f.bytes).sum();
            if rich {
                print!(
                    "{}",
                    cli_ui::header(
                        "Prune Storage",
                        Some(&format!("{} missing · {}", gone.len(), size(bytes))),
                        width,
                        true
                    )
                );
                let max_b = gone.iter().map(|f| f.bytes).max().unwrap_or(0);
                render_table(&gone, max_b);
                println!();
                print!(
                    "  {} Delete {} ({}): {} {}, undo history, memory and grants? {} ",
                    Badge::Warn.styled(true),
                    if gone.len() == 1 {
                        "this folder".to_string()
                    } else {
                        format!("these {} folders", gone.len())
                    },
                    size(bytes),
                    sessions,
                    if sessions == 1 { "session" } else { "sessions" },
                    dim("[y/N]")
                );
            } else {
                for folder in &gone {
                    show_plain(folder);
                }
                print!(
                    "\nDelete {} ({}): {} {}, undo history, memory and grants? \
                     This cannot be undone. [y/N] ",
                    if gone.len() == 1 {
                        "this folder".to_string()
                    } else {
                        format!("these {} folders", gone.len())
                    },
                    size(bytes),
                    sessions,
                    if sessions == 1 { "session" } else { "sessions" }
                );
            }
            use std::io::Write;
            let _ = std::io::stdout().flush();
            let mut answer = String::new();
            let _ = std::io::stdin().read_line(&mut answer);
            if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                if rich {
                    println!("{}", cli_ui::hint("Nothing was deleted.", true));
                } else {
                    println!("Nothing was deleted.");
                }
                return Ok(());
            }
            let names: Vec<String> = gone.iter().map(|f| f.folder.clone()).collect();
            let out = d.call(|id| Command::StoragePrune {
                id,
                folders: names.clone(),
            })?;
            let pruned: StoragePruned = serde_json::from_value(out).map_err(|e| e.to_string())?;
            let done_msg = format!(
                "Deleted {} {}, {} freed.",
                pruned.removed.len(),
                if pruned.removed.len() == 1 {
                    "folder"
                } else {
                    "folders"
                },
                size(pruned.bytes_freed)
            );
            if rich {
                println!("{}", cli_ui::notice(Badge::Ok, &done_msg, true));
                for kept in &pruned.kept {
                    println!(
                        "{}",
                        cli_ui::notice(
                            Badge::Warn,
                            &format!("Kept projects/{}: {}", kept.folder, kept.reason),
                            true
                        )
                    );
                }
            } else {
                println!("{done_msg}");
                for kept in &pruned.kept {
                    println!("Kept projects/{}: {}", kept.folder, kept.reason);
                }
            }
        }
    }
    Ok(())
}

/// The credential store, when it cannot be opened: said first, with what to
/// do, on every screen that lists keys.
fn credentials(out: &Value) {
    if out["credentials"]["state"] == "unavailable" {
        let note = out["credentials"]["note"].as_str().unwrap_or("");
        if cli_ui::is_rich() {
            println!(
                "{}\n",
                cli_ui::notice(
                    Badge::Fail,
                    &format!("Credentials unavailable — {note}"),
                    true
                )
            );
        } else {
            println!("CREDENTIALS UNAVAILABLE {note}\n");
        }
    }
}

/// What a connection's key is, as the engine said it.
fn key_word(entry: &Value) -> (&'static str, ansi::Ink, Option<String>) {
    let note = entry["key_note"].as_str().map(String::from);
    match entry["key_state"].as_str() {
        Some("present") => ("key set", OK, None),
        Some("missing") => ("key missing", REMOVED, note),
        Some("unavailable") => ("key unavailable", REMOVED, note),
        _ => ("no key needed", MUTED, None),
    }
}

pub fn providers(out: &Value) {
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();
    if rich {
        print!("{}", cli_ui::header("Providers", None, width, true));
    }
    credentials(out);
    let configured = out["providers"].as_array().cloned().unwrap_or_default();
    if configured.is_empty() {
        if rich {
            println!(
                "{}",
                cli_ui::empty_state(
                    "No providers configured yet.",
                    "Add one with `rune -provider add <name> -key <key>`.",
                    true
                )
            );
        } else {
            println!("Nothing configured yet.\n");
        }
    } else {
        if rich {
            println!("{}", cli_ui::section("Configured", width, true));
        } else {
            println!("CONFIGURED");
        }
        for p in &configured {
            let name = p["name"].as_str().unwrap_or("?");
            let is_default = p["default"].as_bool().unwrap_or(false);
            let (key_str, key_tint, key_note) = key_word(p);
            let base_url = p["base_url"].as_str().unwrap_or("");
            if rich {
                let badge = if is_default {
                    Badge::Active
                } else if key_tint == REMOVED {
                    Badge::Fail
                } else {
                    Badge::Ok
                };
                let default_tag = if is_default {
                    format!(" {ACCENT}(default){RESET}")
                } else {
                    String::new()
                };
                let status = format!("{key_tint}{key_str}{RESET}{default_tag}");
                println!(
                    "  {} {BOLD}{TEXT}{name:<14}{RESET} {status}  {MUTED}{base_url}{RESET}",
                    badge.styled(true)
                );
                if let Some(note) = key_note {
                    println!("    {:<14} {MUTED}{note}{RESET}", "");
                }
                let models: Vec<&str> = p["models"]
                    .as_array()
                    .map(|m| m.iter().filter_map(|m| m["id"].as_str()).collect())
                    .unwrap_or_default();
                if !models.is_empty() {
                    if models.len() <= 4 {
                        println!("    {:<14} {FAINT}{}{RESET}", "", models.join(", "));
                    } else {
                        let sample = models
                            .iter()
                            .take(3)
                            .copied()
                            .collect::<Vec<_>>()
                            .join(", ");
                        println!(
                            "    {:<14} {FAINT}{} models ({sample}, …) · rune -provider models {name}{RESET}",
                            "",
                            models.len()
                        );
                    }
                }
            } else {
                let plain_status_len = key_str.len() + if is_default { 10 } else { 0 };
                let pad = 22usize.saturating_sub(plain_status_len);
                let default_tag = if is_default { " (default)" } else { "" };
                println!(
                    "  {name:<12} {key_str}{default_tag}{} {base_url}",
                    " ".repeat(pad)
                );
                if let Some(note) = key_note {
                    println!("  {:<12} {note}", "");
                }
                let models: Vec<&str> = p["models"]
                    .as_array()
                    .map(|m| m.iter().filter_map(|m| m["id"].as_str()).collect())
                    .unwrap_or_default();
                if !models.is_empty() {
                    if models.len() <= 4 {
                        println!("               models: {}", models.join(", "));
                    } else {
                        let sample = models
                            .iter()
                            .take(3)
                            .copied()
                            .collect::<Vec<_>>()
                            .join(", ");
                        println!(
                            "               {} models ({sample}, …) · rune -provider models {name}",
                            models.len()
                        );
                    }
                }
            }
        }
        if !rich {
            println!();
        }
    }

    let presets = out["presets"]
        .as_array()
        .map(|v| v.as_slice())
        .unwrap_or(&[]);
    if rich {
        println!("{}", cli_ui::section("Available Presets", width, true));
        for p in presets {
            println!(
                "{}",
                cli_ui::kv(
                    p["name"].as_str().unwrap_or("?"),
                    p["key_hint"].as_str().unwrap_or(""),
                    14,
                    true
                )
            );
        }
        println!(
            "\n{}",
            cli_ui::hint("Add a provider: rune -provider add <name> -key <key>", true)
        );
    } else {
        println!("AVAILABLE");
        for p in presets {
            println!(
                "  {:<12} {}",
                p["name"].as_str().unwrap_or("?"),
                p["key_hint"].as_str().unwrap_or("")
            );
        }
        println!("\n  rune -provider add <name> -key <key>");
    }
    services(out);
    if rich {
        println!();
    }
}

/// What one connection serves: each service on with its route, and a
/// gateway's other kept routes — kept whether the service is on or off.
fn serves(s: &Value) -> String {
    let mut serves = Vec::new();
    for service in ["search", "fetch"] {
        let kept: Vec<&str> = s["routes"][service]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let route = s[service]["route"].as_str();
        let others: Vec<&str> = kept.iter().copied().filter(|r| Some(*r) != route).collect();
        let also = if others.is_empty() {
            String::new()
        } else {
            format!(", also kept: {}", others.join(", "))
        };
        match (s[service].is_null(), route) {
            (false, Some(route)) => serves.push(format!("{service} ({route}{also})")),
            (false, None) => serves.push(service.to_string()),
            (true, _) if !kept.is_empty() => {
                serves.push(format!("{service} off (kept: {})", kept.join(", ")))
            }
            (true, _) => {}
        }
    }
    serves.join(", ")
}

/// The connections that serve the web tools, and who serves each now.
fn services(out: &Value) {
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();
    if rich {
        println!("{}", cli_ui::section("Search & Fetch", width, true));
    } else {
        println!("\nSEARCH & FETCH");
    }
    let list = out["services"].as_array().cloned().unwrap_or_default();
    for s in &list {
        let keys = match key_word(s) {
            (_, _, Some(note)) => note,
            ("no key needed", ..) => "no key needed".into(),
            _ => format!("{} key(s)", s["keys"].as_u64().unwrap_or(0)),
        };
        if rich {
            println!(
                "  {} {TEXT}{:<14}{RESET} {}  {MUTED}{keys}{RESET}",
                Badge::Info.styled(true),
                s["name"].as_str().unwrap_or("?"),
                serves(s)
            );
        } else {
            println!(
                "  {:<12} {}  {keys}",
                s["name"].as_str().unwrap_or("?"),
                serves(s)
            );
        }
    }
    for (label, service) in [("web search", "search"), ("web fetch", "fetch")] {
        let now = out["web"][service].as_str().unwrap_or("");
        if rich {
            let badge = if now.starts_with("unavailable") || now.is_empty() {
                Badge::Inactive
            } else {
                Badge::Active
            };
            println!("{}", cli_ui::status_row(badge, label, now, 12, true));
        } else {
            println!("  {label}: {now}");
        }
    }
    if list.is_empty() {
        let hint = "Add one in Settings › Connections (Add connection → Search & Fetch)";
        if rich {
            println!("{}", cli_ui::hint(hint, true));
        } else {
            println!("  {hint}");
        }
    }
}

pub fn provider_added(out: &Value) {
    let name = out["added"].as_str().unwrap_or("?");
    let base = out["base_url"].as_str().unwrap_or("?");
    let model = out["model"]
        .as_str()
        .map(|m| format!(" · tested with {m}"))
        .unwrap_or_default();
    let msg = format!("Added {name} at {base}{model}.");
    if cli_ui::is_rich() {
        println!("{}", cli_ui::notice(Badge::Ok, &msg, true));
        if out["default"].as_bool().unwrap_or(false) {
            println!("{}", cli_ui::hint("New sessions will use it.", true));
        }
    } else {
        println!("{msg}");
        if out["default"].as_bool().unwrap_or(false) {
            println!("New sessions will use it.");
        }
    }
}

pub fn provider_removed(name: &str) {
    let msg =
        format!("Removed {name}. Its key is still stored — `rune -provider key` replaces it.");
    if cli_ui::is_rich() {
        println!("{}", cli_ui::notice(Badge::Ok, &msg, true));
    } else {
        println!("{msg}");
    }
}

pub fn provider_key_stored(name: &str, held: u64) {
    let msg = format!("Stored the key for {name} encrypted in ~/.rune/secrets.vault (0600, key in ~/.rune/master.key).");
    if cli_ui::is_rich() {
        println!("{}", cli_ui::notice(Badge::Ok, &msg, true));
        if held > 1 {
            println!(
                "{}",
                cli_ui::hint(
                    &format!(
                        "{name} now holds {held} keys. A rate-limited one rotates automatically."
                    ),
                    true
                )
            );
        }
    } else {
        println!("{msg}");
        if held > 1 {
            println!(
                "{name} now holds {held} keys. A rate-limited one moves to the back \
                 and the next is used automatically."
            );
        }
    }
}

pub fn provider_keys(name: &str, out: &Value) {
    let total = out["total"].as_u64().unwrap_or(0);
    let ready = out["ready"].as_u64().unwrap_or(0);
    let keys = out["keys"].as_array().cloned().unwrap_or_default();
    if !cli_ui::is_rich() {
        println!("{name} — {total} key(s), {ready} usable now");
        for k in &keys {
            println!(
                "  {}. {}",
                k["position"].as_u64().unwrap_or(0),
                k["masked"].as_str().unwrap_or("?")
            );
        }
        return;
    }
    let width = cli_ui::cols();
    print!(
        "{}",
        cli_ui::header(
            &format!("Keys · {name}"),
            Some(&format!("{total} key(s) · {ready} usable now")),
            width,
            true
        )
    );
    if keys.is_empty() {
        println!(
            "{}",
            cli_ui::empty_state(
                "No keys stored for this provider.",
                &format!("Add one with `rune -provider key {name} <key>`."),
                true
            )
        );
    } else {
        let rows: Vec<Vec<String>> = keys
            .iter()
            .map(|k| {
                vec![
                    format!("#{}", k["position"].as_u64().unwrap_or(0)),
                    k["name"].as_str().unwrap_or("default").to_string(),
                    cli_ui::code(k["masked"].as_str().unwrap_or("?"), true),
                ]
            })
            .collect();
        print!(
            "{}",
            cli_ui::table(
                &["Pos", "Name", "Key"],
                &rows,
                &[true, false, false],
                width,
                true
            )
        );
    }
    println!();
}

pub fn provider_key_dropped(name: &str, position: usize, remaining: u64) {
    let msg = format!("Removed key {position}. {name} now holds {remaining} key(s).");
    if cli_ui::is_rich() {
        println!("{}", cli_ui::notice(Badge::Ok, &msg, true));
    } else {
        println!("{msg}");
    }
}

pub fn provider_default(name: &str) {
    let msg = format!("New sessions will use {name}.");
    if cli_ui::is_rich() {
        println!("{}", cli_ui::notice(Badge::Ok, &msg, true));
    } else {
        println!("{msg}");
    }
}

pub fn provider_timeout(name: &str, seconds: Option<u64>) {
    let msg = match seconds {
        Some(s) => format!("{name} calls may now take up to {s}s."),
        None => format!("{name} is back to the default timeout."),
    };
    if cli_ui::is_rich() {
        println!("{}", cli_ui::notice(Badge::Ok, &msg, true));
    } else {
        println!("{msg}");
    }
}

pub fn provider_test(out: &Value) {
    let provider = out["provider"].as_str().unwrap_or("?");
    let msg = if let Some(m) = out["model"].as_str() {
        format!("{provider} · {m} — works.")
    } else {
        let count = out["models_count"].as_u64().unwrap_or(0);
        format!("{provider} — connection verified ({count} models available).")
    };
    if cli_ui::is_rich() {
        println!("{}", cli_ui::notice(Badge::Ok, &msg, true));
    } else {
        println!("{msg}");
    }
}

pub fn provider_new_store(set_aside: &str) {
    let msg = format!(
        "The old credential store was set aside in {set_aside}. Add keys again in Settings › Connections or with rune -provider key <name> <key>."
    );
    if cli_ui::is_rich() {
        println!("{}", cli_ui::notice(Badge::Ok, &msg, true));
    } else {
        println!("{msg}");
    }
}

pub fn provider_dryrun(out: &Value) {
    let rich = cli_ui::is_rich();
    let url = out["url"].as_str().unwrap_or("?");
    let body = serde_json::to_string_pretty(&out["body"]).unwrap_or_default();
    let timeout_line = match out["timeout"].as_u64() {
        Some(s) => format!("Time allowed: {s}s. Nothing was sent."),
        None => "Time allowed: the default. Nothing was sent.".to_string(),
    };
    if !rich {
        println!("POST {url}");
        for h in out["headers"].as_array().into_iter().flatten() {
            println!(
                "  {}: {}",
                h["header"].as_str().unwrap_or("?"),
                h["value"].as_str().unwrap_or("?")
            );
        }
        println!("\n{body}\n\n{timeout_line}");
        return;
    }
    let width = cli_ui::cols();
    print!(
        "{}",
        cli_ui::header("Provider Dry Run", Some("nothing sent"), width, true)
    );
    println!("  {ACCENT}{BOLD}POST{RESET} {TEXT}{url}{RESET}");
    println!("{}", cli_ui::section("Headers", width, true));
    for h in out["headers"].as_array().into_iter().flatten() {
        println!(
            "{}",
            cli_ui::kv(
                h["header"].as_str().unwrap_or("?"),
                h["value"].as_str().unwrap_or("?"),
                18,
                true
            )
        );
    }
    println!("{}", cli_ui::section("Payload", width, true));
    for line in cli_ui::highlight_code("json", &body, true).lines() {
        println!("  {line}");
    }
    println!("\n{}\n", cli_ui::hint(&timeout_line, true));
}

pub fn models(out: &Value, active_model: Option<&str>) {
    let available = out["available"].as_array().cloned().unwrap_or_default();
    let rich = cli_ui::is_rich();
    if available.is_empty() {
        if rich {
            println!(
                "{}",
                cli_ui::empty_state("That provider lists no models.", "", true)
            );
        } else {
            println!("That provider lists no models.");
        }
        return;
    }
    if !rich {
        for m in available {
            println!("  {}", m.as_str().unwrap_or_default());
        }
        return;
    }
    let width = cli_ui::cols();
    let provider = out["provider"].as_str().unwrap_or("");
    let sub = if provider.is_empty() {
        format!("{} available", available.len())
    } else {
        format!("{provider} · {} available", available.len())
    };
    print!("{}", cli_ui::header("Models", Some(&sub), width, true));
    for m in &available {
        let id = m.as_str().unwrap_or_default();
        let is_active = active_model == Some(id);
        if is_active {
            println!(
                "  {} {BOLD}{TEXT}{id}{RESET}  {ACCENT}active{RESET}",
                Badge::Active.styled(true)
            );
        } else {
            println!("  {} {TEXT}{id}{RESET}", Badge::Inactive.styled(true));
        }
    }
    println!(
        "\n{}\n",
        cli_ui::hint("Switch model: rune -model set <id>", true)
    );
}

pub fn settings(out: &Value) {
    let s = &out["settings"];
    let model = s["model"].as_str().unwrap_or("(none chosen)");
    let provider = s["provider"].as_str().unwrap_or("(no provider)");
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();

    if rich {
        print!(
            "{}",
            cli_ui::header(
                "Settings",
                Some(&format!("{model} · {provider}")),
                width,
                true
            )
        );
    } else {
        println!("MODEL {model} · {provider}");
    }

    let mut missing: Vec<(&str, &str)> = Vec::new();
    for knob in out["knobs"].as_array().map(|v| v.as_slice()).unwrap_or(&[]) {
        let key = knob["key"].as_str().unwrap_or("");
        let label = knob["label"].as_str().unwrap_or(key);
        let entry = out["suppressed"]
            .as_array()
            .and_then(|l| l.iter().find(|x| x["key"].as_str() == Some(key)));
        let reason = entry.and_then(|x| x["reason"].as_str()).unwrap_or("");
        match entry.map(|x| x["permanent"].as_bool().unwrap_or(false)) {
            Some(true) => missing.push((label, reason)),
            Some(false) => {
                if rich {
                    println!(
                        "  {MUTED}{label:<20}{RESET} {FAINT}—{RESET}  {FAINT}({reason}){RESET}"
                    );
                } else {
                    println!("  {label:<20} {:<10}  ({reason})", "—");
                }
            }
            None => {
                let val = crate::ui::panels::value_of(s, key);
                if rich {
                    println!("  {MUTED}{label:<20}{RESET} {ACCENT}{val}{RESET}");
                } else {
                    println!("  {label:<20} {val:<10}");
                }
            }
        }
    }
    if !missing.is_empty() {
        if rich {
            println!("{}", cli_ui::section("Not on this provider", width, true));
            for (label, reason) in missing {
                println!("  {FAINT}{label:<20} {reason}{RESET}");
            }
        } else {
            println!("\nNOT ON THIS PROVIDER");
            for (label, reason) in missing {
                println!("  {label:<20} {reason}");
            }
        }
    }
    if let Some(ceiling) = out["max_output_ceiling"].as_u64() {
        let msg = format!("max_output ceiling for this model: {ceiling}");
        if rich {
            println!("\n{}", cli_ui::hint(&msg, true));
        } else {
            println!("\n{msg}");
        }
    }
    if rich {
        println!(
            "{}\n",
            cli_ui::hint("Change a setting: rune -set <key>=<value>", true)
        );
    } else {
        println!("change one with: rune -set <key>=<value>");
    }
}

pub fn capabilities(
    group: &str,
    operation: &str,
    result: &Value,
    force_json: bool,
) -> Result<(), String> {
    let rich = cli_ui::is_rich();
    let pretty = serde_json::to_string_pretty(result).map_err(|e| e.to_string())?;
    if force_json || !rich {
        if force_json && rich {
            println!("{}", cli_ui::highlight_code("json", &pretty, true));
        } else {
            println!("{pretty}");
        }
        return Ok(());
    }
    print!(
        "{}",
        render_capabilities_rich(group, operation, result, cli_ui::cols())
    );
    Ok(())
}

fn render_capabilities_rich(group: &str, operation: &str, result: &Value, width: usize) -> String {
    let mut out = String::new();
    match (group, operation) {
        ("skills", "list" | "reload") => {
            let skills = result["skills"]
                .as_array()
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            out.push_str(&cli_ui::header(
                "Skills",
                Some(&format!("{} available", skills.len())),
                width,
                true,
            ));
            if skills.is_empty() {
                out.push_str(&cli_ui::empty_state(
                    "No skills installed.",
                    "Install one with `rune -skills install <source>`.",
                    true,
                ));
                out.push('\n');
            } else {
                let rows: Vec<Vec<String>> = skills
                    .iter()
                    .map(|s| {
                        let id = s["id"]
                            .as_str()
                            .or_else(|| s["name"].as_str())
                            .unwrap_or("?");
                        let scope = s["scope"].as_str().unwrap_or("user");
                        // The engine says `disabled` on the entry and keeps
                        // the loaded ids in the inventory's `active` list
                        // (`Skill::entry`, `Capabilities::inventory`).
                        let disabled = s["disabled"]
                            .as_bool()
                            .unwrap_or_else(|| s["enabled"].as_bool().is_some_and(|e| !e));
                        let active = result["active"]
                            .as_array()
                            .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(id)));
                        let status = if active {
                            format!("{} {}", Badge::Active.styled(true), tint(OK, "active"))
                        } else if disabled {
                            format!("{} {}", Badge::Inactive.styled(true), dim("disabled"))
                        } else {
                            format!("{} {}", Badge::Ok.styled(true), dim("enabled"))
                        };
                        let desc = s["description"]
                            .as_str()
                            .unwrap_or("")
                            .lines()
                            .next()
                            .unwrap_or("");
                        vec![id.to_string(), dim(scope), status, dim(desc)]
                    })
                    .collect();
                out.push_str(&cli_ui::table(
                    &["Skill", "Scope", "Status", "Description"],
                    &rows,
                    &[false, false, false, false],
                    width,
                    true,
                ));
            }
            out.push('\n');
            out.push_str(&cli_ui::hint(
                "Inspect a skill: rune -skills show <id>  ·  Raw JSON: --json",
                true,
            ));
            out.push_str("\n\n");
        }
        ("skills", "show" | "activate") => {
            let title = result["skill"]["id"]
                .as_str()
                .or_else(|| result["skill"]["name"].as_str())
                .or_else(|| result["skill"].as_str())
                .unwrap_or("Skill");
            let scope = result["skill"]["scope"].as_str();
            out.push_str(&cli_ui::header(title, scope, width, true));
            if let Some(content) = result["content"].as_str() {
                for line in markdown::render(content.trim(), width.saturating_sub(4).max(32)) {
                    out.push_str(&format!("  {line}\n"));
                }
            }
            out.push('\n');
        }
        ("skills", "deactivate") => {
            let id = result["deactivated"].as_str().unwrap_or("skill");
            out.push_str(&cli_ui::notice(
                Badge::Ok,
                &format!("Deactivated skill {id}."),
                true,
            ));
            out.push('\n');
        }
        ("mcp", "list" | "status" | "reload") => {
            let servers = result["servers"]
                .as_array()
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            out.push_str(&cli_ui::header(
                "MCP Servers",
                Some(&format!("{} configured", servers.len())),
                width,
                true,
            ));
            if servers.is_empty() {
                out.push_str(&cli_ui::empty_state(
                    "No MCP servers configured.",
                    "Add one with `rune -mcp add <id> <command>`.",
                    true,
                ));
                out.push('\n');
            } else {
                let rows: Vec<Vec<String>> = servers
                    .iter()
                    .map(|s| {
                        let id = s["id"]
                            .as_str()
                            .or_else(|| s["server_id"].as_str())
                            .unwrap_or("?");
                        let state = s["status"]
                            .as_str()
                            .or_else(|| s["state"].as_str())
                            .unwrap_or("idle");
                        let status = match state {
                            "connected" | "ready" | "authenticated" => {
                                format!("{} {}", Badge::Active.styled(true), tint(OK, state))
                            }
                            // Waiting on the person: not yet approved, or
                            // mid-authentication. Neither is a failure.
                            "untrusted" | "auth-pending" | "pending" => {
                                format!("{} {}", Badge::Warn.styled(true), tint(WARN, state))
                            }
                            "error" | "failed" | "invalid-config" => {
                                format!("{} {}", Badge::Fail.styled(true), tint(REMOVED, state))
                            }
                            _ => format!("{} {}", Badge::Inactive.styled(true), dim(state)),
                        };
                        // `server_status` reports where a server came from
                        // (user, project, private-project); transport and tool
                        // counts are its own to publish when it learns them.
                        let source = s["source"].as_str().unwrap_or("user");
                        vec![id.to_string(), status, dim(source)]
                    })
                    .collect();
                out.push_str(&cli_ui::table(
                    &["Server", "Status", "Source"],
                    &rows,
                    &[false, false, false],
                    width,
                    true,
                ));
            }
            if let Some(errors) = result["errors"].as_array() {
                for err in errors {
                    let msg = err
                        .as_str()
                        .map(String::from)
                        .unwrap_or_else(|| err.to_string());
                    out.push_str(&cli_ui::notice(Badge::Fail, &msg, true));
                    out.push('\n');
                }
            }
            out.push('\n');
            out.push_str(&cli_ui::hint(
                "Validate config: rune -mcp validate  ·  Raw JSON: --json",
                true,
            ));
            out.push_str("\n\n");
        }
        ("mcp", "validate") => {
            let valid = result["valid"].as_bool().unwrap_or(false);
            if valid {
                out.push_str(&cli_ui::notice(
                    Badge::Ok,
                    "MCP configuration is valid.",
                    true,
                ));
            } else {
                out.push_str(&cli_ui::notice(
                    Badge::Fail,
                    "MCP configuration is invalid.",
                    true,
                ));
            }
            out.push('\n');
        }
        ("mcp", "disconnect") => {
            let id = result["server_id"].as_str().unwrap_or("server");
            out.push_str(&cli_ui::notice(
                Badge::Ok,
                &format!("Disconnected MCP server {id}."),
                true,
            ));
            out.push('\n');
        }
        ("mcp", "token" | "secret") => {
            let id = result["server_id"].as_str().unwrap_or("server");
            out.push_str(&cli_ui::notice(
                Badge::Ok,
                &format!("Stored credential for MCP server {id}."),
                true,
            ));
            out.push('\n');
        }
        ("mcp", "prompts") => {
            let id = result["server_id"].as_str().unwrap_or("server");
            let prompts = result["prompts"]
                .as_array()
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            out.push_str(&cli_ui::header("MCP Prompts", Some(id), width, true));
            if prompts.is_empty() {
                out.push_str(&cli_ui::empty_state(
                    "No prompts exposed by this server.",
                    "",
                    true,
                ));
                out.push('\n');
            } else {
                let rows: Vec<Vec<String>> = prompts
                    .iter()
                    .map(|p| {
                        vec![
                            p["name"].as_str().unwrap_or("?").to_string(),
                            dim(p["description"].as_str().unwrap_or("")),
                        ]
                    })
                    .collect();
                out.push_str(&cli_ui::table(
                    &["Prompt", "Description"],
                    &rows,
                    &[false, false],
                    width,
                    true,
                ));
            }
            out.push('\n');
        }
        _ => {
            if let Some(updated) = result["updated"].as_str() {
                let scope = result["scope"].as_str().unwrap_or("user");
                out.push_str(&cli_ui::notice(
                    Badge::Ok,
                    &format!("Updated {updated} ({scope} scope)."),
                    true,
                ));
                out.push('\n');
                if result["approval_required"].as_bool() == Some(true) {
                    out.push_str(&cli_ui::hint(
                        &format!("Approve before connecting: rune -mcp approve {updated}"),
                        true,
                    ));
                    out.push('\n');
                }
                if result["reload_required"].as_bool() == Some(true) {
                    out.push_str(&cli_ui::hint("Reload to apply changes.", true));
                    out.push('\n');
                }
            } else if result["imported"].as_bool() == Some(true) {
                let scope = result["scope"].as_str().unwrap_or("user");
                out.push_str(&cli_ui::notice(
                    Badge::Ok,
                    &format!("Imported configuration into {scope} scope."),
                    true,
                ));
                out.push('\n');
            } else {
                let pretty = serde_json::to_string_pretty(result).unwrap_or_default();
                out.push_str(&cli_ui::highlight_code("json", &pretty, true));
                out.push('\n');
            }
        }
    }
    out
}

pub fn config(words: &[String]) -> Result<(), String> {
    use runeengine::settings::configuration::{Configuration, FILE};
    let home = runeengine::store::Db::home_dir().map_err(|e| e.to_string())?;
    let args: Vec<_> = words.iter().map(String::as_str).collect();
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();

    match args.as_slice() {
        [] => {
            if rich {
                print!("{}", cli_ui::header("Configuration", None, width, true));
                println!(
                    "{}",
                    cli_ui::kv("Home", &home.display().to_string(), 14, true)
                );
                println!(
                    "{}",
                    cli_ui::kv(
                        "Config file",
                        &home.join(FILE).display().to_string(),
                        14,
                        true
                    )
                );
                println!(
                    "{}",
                    cli_ui::kv(
                        "Credentials",
                        "secrets.vault (encrypted, key in ~/.rune/master.key)",
                        14,
                        true
                    )
                );
                println!(
                    "\n{}\n",
                    cli_ui::hint(
                        "Inspect: rune -config show  ·  Validate: rune -config check",
                        true
                    )
                );
            } else {
                println!(
                    "{}\nGlobal settings and providers: {FILE}\nCredentials: secrets.vault (encrypted, key in ~/.rune/master.key)",
                    home.display()
                );
            }
            Ok(())
        }
        ["check"] => {
            Configuration::load(&home).map_err(|e| e.to_string())?;
            let carried = Configuration::carried_fixed(&home).map_err(|e| e.to_string())?;
            if carried.is_empty() {
                if rich {
                    println!(
                        "{}",
                        cli_ui::notice(Badge::Ok, "Configuration is valid.", true)
                    );
                } else {
                    println!("Configuration is valid.");
                }
            } else {
                let msg = format!(
                    "Configuration is valid. Rune's own constants were ignored and cannot be changed: {}",
                    carried.join(", ")
                );
                if rich {
                    println!("{}", cli_ui::notice(Badge::Warn, &msg, true));
                } else {
                    println!("{msg}");
                }
            }
            Ok(())
        }
        ["show"] => {
            let text = Configuration::load(&home)
                .and_then(|c| c.display_toml())
                .map_err(|e| e.to_string())?;
            println!("{}", cli_ui::highlight_code("toml", &text, rich));
            Ok(())
        }
        ["defaults"] => {
            let text = Configuration::reference();
            println!("{}", cli_ui::highlight_code("toml", &text, rich));
            Ok(())
        }
        ["explain", key] => {
            let text = Configuration::load(&home)
                .and_then(|c| c.explain(key))
                .map_err(|e| e.to_string())?;
            if rich {
                print!(
                    "{}",
                    cli_ui::header("Config Explain", Some(key), width, true)
                );
                for line in text.lines() {
                    println!("  {TEXT}{line}{RESET}");
                }
                println!();
            } else {
                println!("{text}");
            }
            Ok(())
        }
        ["set", key, value] => {
            let parsed = Configuration::parse_value(key, value).map_err(|e| e.to_string())?;
            Configuration::edit(&home, Some(key), Some(parsed), false, None)
                .map_err(|e| e.to_string())?;
            let msg = format!("Saved {key} to {}.", home.join(FILE).display());
            if rich {
                println!("{}", cli_ui::notice(Badge::Ok, &msg, true));
            } else {
                println!("{msg}");
            }
            Ok(())
        }
        ["reset", key] => {
            Configuration::edit(&home, Some(key), None, false, None).map_err(|e| e.to_string())?;
            let msg = format!("Reset {key} to its default or inheritance.");
            if rich {
                println!("{}", cli_ui::notice(Badge::Ok, &msg, true));
            } else {
                println!("{msg}");
            }
            Ok(())
        }
        ["format"] => {
            Configuration::edit(&home, None, None, false, None).map_err(|e| e.to_string())?;
            let msg = format!(
                "Formatted {} with grouped settings. Existing values were preserved.",
                home.join(FILE).display()
            );
            if rich {
                println!("{}", cli_ui::notice(Badge::Ok, &msg, true));
            } else {
                println!("{msg}");
            }
            Ok(())
        }
        _ => Err(
            "use -config show|check|defaults|format|explain <key>|set <key> <value>|reset <key>"
                .into(),
        ),
    }
}

/// A reachable container-daemon socket is a conditional warning: nothing is
/// wrong while no command of this run reaches it, and the note says exactly
/// what would change that (owner, 2026-12-12). Every other escape — a sandbox
/// that did not engage, a run as root, a confinement gap — is a problem
/// wherever it appears, and is never softened.
fn escape_is_problem(escape: &runeengine::proto::Escape) -> bool {
    escape.id != "container_daemon"
}

#[cfg(test)]
mod doctor_escapes {
    use super::*;

    fn escape(id: &str) -> runeengine::proto::Escape {
        runeengine::proto::Escape {
            id: id.into(),
            detail: "detail".into(),
            fix: "fix".into(),
        }
    }

    /// The daemon socket is the one conditional finding — a warning that stays
    /// on screen in full, never counted as a fault while its note holds.
    #[test]
    fn a_reachable_daemon_socket_is_a_warning_and_never_a_problem() {
        assert!(!escape_is_problem(&escape("container_daemon")));
        assert!(escape_is_problem(&escape("elevated")));
        assert!(escape_is_problem(&escape("confinement-gap")));
    }
}

/// Everything that could be wrong with an install, checked in order.
pub fn doctor(d: &mut Driver, project: &str) -> Result<(), String> {
    // A batch report that redraws its own lines: the person's typing must not
    // land inside them from the first section to the last — echo off for the
    // whole run, and what was never read is discarded when it returns, so the
    // shell does not inherit it (owner, 2026-12-12). There is no prompt to
    // answer here, so nothing needs the echo back.
    let _quiet = crate::ui::term::Quiet::enter_discarding().ok();
    let mut problems = 0;
    let mut warnings = 0;
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();

    if rich {
        print!(
            "{}",
            cli_ui::header(
                "Diagnostics",
                Some(runeengine::DISPLAY_VERSION),
                width,
                true
            )
        );
        println!("{}", cli_ui::section("Workspace", width, true));
        println!("{}", cli_ui::kv("Path", project, 12, true));
    } else {
        println!("WORKSPACE");
        println!("  {project}");
    }

    if rich {
        println!("{}", cli_ui::section("Sandbox", width, true));
    } else {
        println!("\nSANDBOX");
    }
    let session = d.open(project)?;
    let sandbox = d.engine.sandbox_of(session).map_err(|e| e.to_string())?;
    let report = sandbox.report();
    if report.enforced {
        if rich {
            println!(
                "{}",
                cli_ui::status_row(
                    Badge::Ok,
                    "enforced",
                    &format!("landlock abi {}", report.abi),
                    14,
                    true
                )
            );
        } else {
            println!("  enforced landlock abi {}", report.abi);
        }
    } else {
        problems += 1;
        let reason = report.reason.clone().unwrap_or_default();
        if rich {
            println!(
                "{}",
                cli_ui::status_row(Badge::Warn, "not enforced", &reason, 14, true)
            );
        } else {
            println!("  not enforced {reason}");
        }
    }
    for escape in &report.escapes {
        // A reachable daemon socket is a conditional warning, not a fault:
        // nothing is wrong while no command reaches it, and the note says so
        // in full (owner, 2026-12-12). A sandbox that did not engage, or a run
        // as root, is a problem wherever it appears — never softened.
        let problem = escape_is_problem(escape);
        if problem {
            problems += 1;
        } else {
            warnings += 1;
        }
        let badge = if problem { Badge::Fail } else { Badge::Warn };
        if rich {
            println!(
                "{}",
                cli_ui::status_row(badge, "way out", &escape.detail, 14, true)
            );
            println!("    {:<14} {FAINT}{}{RESET}", "", escape.fix);
        } else {
            println!("  way out: {}", escape.detail);
            println!("            {}", escape.fix);
        }
    }

    if rich {
        println!("{}", cli_ui::section("Providers", width, true));
    } else {
        println!("\nPROVIDERS");
    }
    let list = d.call(|id| Command::ProviderList { id })?;
    let configured = list["providers"].as_array().cloned().unwrap_or_default();
    if configured.is_empty() {
        problems += 1;
        if rich {
            println!(
                "{}",
                cli_ui::status_row(
                    Badge::Fail,
                    "none configured",
                    "rune -provider add mimo -key <key>",
                    16,
                    true
                )
            );
        } else {
            println!("  none configured — rune -provider add mimo -key <key>");
        }
    }
    for p in configured {
        let name = p["name"].as_str().unwrap_or("?").to_string();
        if let (_, _, Some(note)) = key_word(&p) {
            problems += 1;
            if rich {
                println!(
                    "{}",
                    cli_ui::status_row(Badge::Fail, &name, &note, 14, true)
                );
            } else {
                println!("  {name:<12} {note}");
            }
            continue;
        }
        let sp = cli_ui::InlineSpinner::start(&format!("Checking {name}…"));
        let res = d.call(|id| Command::ProviderTest {
            id,
            name: name.clone(),
            model: None,
        });
        sp.stop();
        match res {
            Ok(out) => {
                let info = if let Some(m) = out["model"].as_str().filter(|s| !s.is_empty()) {
                    m.to_string()
                } else if let Some(c) = out["models_count"].as_u64() {
                    format!("{c} models")
                } else {
                    String::new()
                };
                if rich {
                    let detail = if info.is_empty() {
                        "reachable".to_string()
                    } else {
                        format!("reachable · {info}")
                    };
                    println!(
                        "{}",
                        cli_ui::status_row(Badge::Ok, &name, &detail, 14, true)
                    );
                } else {
                    println!("  {name:<12} reachable {info}");
                }
            }
            Err(e) => {
                problems += 1;
                if rich {
                    println!(
                        "{}",
                        cli_ui::status_row(Badge::Fail, &name, &format!("failed · {e}"), 14, true)
                    );
                } else {
                    println!("  {name:<12} failed {e}");
                }
            }
        }
    }

    if rich {
        println!("{}", cli_ui::section("Search & Fetch", width, true));
    } else {
        println!("\nSEARCH & FETCH");
    }
    for s in list["services"].as_array().cloned().unwrap_or_default() {
        let name = s["name"].as_str().unwrap_or("?").to_string();
        for service in ["search", "fetch"] {
            if s[service].is_null() {
                continue;
            }
            let sp = cli_ui::InlineSpinner::start(&format!("Checking {name} ({service})…"));
            let res = d.call(|id| Command::ServiceTest {
                id,
                name: name.clone(),
                service: service.into(),
            });
            sp.stop();
            match res {
                Ok(_) => {
                    if rich {
                        println!(
                            "{}",
                            cli_ui::status_row(
                                Badge::Ok,
                                &name,
                                &format!("works · {service}"),
                                14,
                                true
                            )
                        );
                    } else {
                        println!("  {name:<12} works {service}");
                    }
                }
                Err(e) => {
                    problems += 1;
                    if rich {
                        println!(
                            "{}",
                            cli_ui::status_row(
                                Badge::Fail,
                                &name,
                                &format!("failed · {e}"),
                                14,
                                true
                            )
                        );
                    } else {
                        println!("  {name:<12} failed {e}");
                    }
                }
            }
        }
    }
    for (label, service) in [("web search", "search"), ("web fetch", "fetch")] {
        let now = list["web"][service].as_str().unwrap_or("");
        if rich {
            let badge = if now.starts_with("unavailable") || now.is_empty() {
                Badge::Inactive
            } else {
                Badge::Active
            };
            println!("{}", cli_ui::status_row(badge, label, now, 14, true));
        } else {
            println!("  {label}: {now}");
        }
    }

    println!();
    if problems == 0 && warnings == 0 {
        if rich {
            println!(
                "{}",
                cli_ui::notice(Badge::Ok, "Everything checks out.", true)
            );
            println!();
        } else {
            println!("Everything checks out.");
        }
    } else if problems == 0 {
        // The conditional notes are on screen above in full; the line here
        // only keeps the summary from claiming nothing was found.
        let msg = format!("{warnings} conditional warning(s) below — fine while their note holds.");
        if rich {
            println!("{}", cli_ui::notice(Badge::Warn, &msg, true));
            println!();
        } else {
            println!("{msg}");
        }
    } else {
        let msg = if warnings == 0 {
            format!("{problems} thing(s) to look at.")
        } else {
            format!("{problems} thing(s) to look at, plus {warnings} conditional warning(s).")
        };
        if rich {
            println!("{}", cli_ui::notice(Badge::Warn, &msg, true));
            println!();
        } else {
            println!("{msg}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FORBIDDEN_GLYPHS: &[char] = &['◆', '◇', '✗', '⚠'];

    fn assert_no_forbidden(s: &str) {
        let plain = ansi::plain(s);
        for &g in FORBIDDEN_GLYPHS {
            assert!(
                !plain.contains(g),
                "output must not contain forbidden glyph '{g}': {plain:?}"
            );
        }
    }

    #[test]
    fn a_connection_says_what_it_serves_and_the_routes_it_keeps() {
        let router = json!({"search":{"added":1,"route":"ag"},"fetch":null,
            "routes":{"search":["ag","glm"],"fetch":["exa"]}});
        assert_eq!(
            serves(&router),
            "search (ag, also kept: glm), fetch off (kept: exa)"
        );
        let tavily = json!({"search":{"added":1,"route":null},"fetch":{"added":2,"route":null},
            "routes":{"search":[],"fetch":[]}});
        assert_eq!(serves(&tavily), "search, fetch");
    }

    #[test]
    fn session_branch_info_formats_active_branch_label_and_count() {
        let single = json!({
            "id": 1,
            "active_branch": "main",
            "branch_count": 1,
            "branches": [{"branch_id": "main", "label": "current", "active": true}]
        });
        assert_eq!(format_session_branch_info(&single), "branch main (current)");

        let multi = json!({
            "id": 2,
            "active_branch": "b1",
            "branch_count": 3,
            "branches": [
                {"branch_id": "main", "label": "primary session", "active": false},
                {"branch_id": "b1", "label": "fix auth", "active": true},
                {"branch_id": "b2", "label": "alt", "active": false}
            ]
        });
        assert_eq!(
            format_session_branch_info(&multi),
            "branch b1 (fix auth) · 3 branches"
        );
    }

    #[test]
    fn rich_help_and_capabilities_render_cleanly_without_forbidden_glyphs() {
        let help_wide = render_help_rich(96);
        let help_narrow = render_help_rich(56);
        assert_no_forbidden(&help_wide);
        assert_no_forbidden(&help_narrow);
        assert!(ansi::plain(&help_wide).contains("rune -doctor"));
        assert!(ansi::plain(&help_wide).contains("--json"));

        // The engine's own shape: `Skill::entry` says `disabled`, and the ids
        // loaded this session live in the inventory's top-level `active`.
        let skills_out = render_capabilities_rich(
            "skills",
            "list",
            &json!({
                "skills": [
                    {"id": "rust-refactor", "scope": "user", "disabled": false, "description": "Refactor Rust safely"},
                    {"id": "spelling", "scope": "user", "disabled": true, "description": "Quiet one"}
                ],
                "active": ["rust-refactor"]
            }),
            88,
        );
        assert_no_forbidden(&skills_out);
        let skills_plain = ansi::plain(&skills_out);
        assert!(skills_plain.contains("rust-refactor"));
        assert!(
            skills_plain.contains("active") && skills_plain.contains("disabled"),
            "a disabled skill must read disabled and a loaded one active: {skills_plain:?}"
        );
        assert!(
            !skills_plain.contains("enabled"),
            "the engine has no per-skill enabled flag to show: {skills_plain:?}"
        );

        let mcp_out = render_capabilities_rich(
            "mcp",
            "list",
            &json!({
                "servers": [
                    {"id": "github", "source": "user", "status": "ready"},
                    {"id": "linear", "source": "project", "status": "untrusted"}
                ]
            }),
            88,
        );
        assert_no_forbidden(&mcp_out);
        let mcp_plain = ansi::plain(&mcp_out);
        assert!(mcp_plain.contains("github"));
        assert!(
            mcp_plain.contains("Source"),
            "the table names the column it fills: {mcp_plain:?}"
        );
        assert!(
            mcp_plain.contains("untrusted"),
            "an unapproved server is shown as such: {mcp_plain:?}"
        );
        assert!(
            !mcp_plain.contains("Transport") && !mcp_plain.contains("stdio"),
            "the engine reports no transport, so none is invented: {mcp_plain:?}"
        );
    }
}
