//! The command surface: `rune`, and `rune -<command> …`.
//!
//! Hand-rolled, keeping the single-dash command style (`rune -provider add`).
//! Modifiers (`-project`, `-db`, `-read-only`, `--no-color`, `--json`,
//! `-script`) may appear anywhere. Help is layered: `rune -h` fits one screen,
//! `rune -<command> -h` explains one command with examples, and `rune -h all`
//! renders the full reference (`USAGE`).

use std::path::PathBuf;

#[derive(Debug, PartialEq)]
pub struct Args {
    pub cmd: Cmd,
    /// Workspace to act in. Defaults to the current directory.
    pub project: Option<PathBuf>,
    pub db: Option<PathBuf>,
    pub read_only: bool,
    /// Print without colour, whatever the terminal claims.
    pub no_color: bool,
    /// Print raw JSON for inspection commands even on a TTY.
    pub json: bool,
    /// Replay a recorded script instead of calling a model.
    pub script: Option<PathBuf>,
}

#[derive(Debug, PartialEq)]
pub enum Cmd {
    /// The interactive terminal app. The default.
    Ui,
    /// One prompt, printed as it happens, then exit. For scripts and pipes.
    Once {
        text: String,
    },
    /// The line-delimited JSON host a GUI speaks to.
    Host,
    /// Private IPC host: its owning UI may close without cancelling its turns.
    Detached {
        session: i64,
    },
    Resume {
        session: i64,
        branch: Option<String>,
    },
    Session(Session),
    /// What Rune keeps for each project, and pruning what belonged to a
    /// project that no longer exists.
    Storage(Storage),
    /// What the sandbox left on disk, and taking it back.
    Sandbox(SandboxCmd),
    /// Internal Windows helper: persistent runner process for the local
    /// sandbox account.
    SandboxRunner {
        pipe: String,
    },
    Provider(Provider),
    Model(Model),
    Settings(SettingsCmd),
    Tools {
        name: Option<String>,
    },
    /// Where configuration lives, and what is in it.
    Config {
        words: Vec<String>,
    },
    Capabilities {
        group: String,
        words: Vec<String>,
    },
    /// Everything that could be wrong, checked and reported.
    Doctor {
        verbose: bool,
    },
    /// Internal handover probe: whether this build could take the home over
    /// without changing it.
    UpgradeCheck,
    Version {
        check_update: bool,
    },
    /// `None` = compact overview, `Some("all")` = full reference, else one command.
    Help {
        topic: Option<String>,
    },
}

#[derive(Debug, PartialEq)]
pub enum Session {
    List,
    Rename { id: i64, title: String },
    Delete { id: i64 },
}

#[derive(Debug, PartialEq)]
pub enum Storage {
    List,
    Prune { dry_run: bool, yes: bool },
}

#[derive(Debug, PartialEq)]
pub enum SandboxCmd {
    /// Kernel status (Linux/macOS) or recorded access entries (Windows).
    List,
    /// Take every access entry back (and remove the local sandbox account on Windows).
    Reset,
    /// Set up Rune's own sandbox account (Windows; nothing elsewhere).
    Setup,
    /// Internal elevated helper: provision the local sandbox account and write
    /// its private credential file at `path`.
    AccountSetup { path: PathBuf },
}

#[derive(Debug, PartialEq)]
pub enum Provider {
    List,
    Add {
        name: String,
        preset: Option<String>,
        base_url: Option<String>,
        key_name: Option<String>,
        key: Option<String>,
        model: Option<String>,
    },
    Remove {
        name: String,
    },
    Key {
        name: String,
        key: String,
    },
    Keys {
        name: String,
    },
    DryRun {
        name: String,
        model: Option<String>,
    },
    Timeout {
        name: String,
        seconds: Option<u64>,
    },
    DropKey {
        name: String,
        position: usize,
    },
    NewStore {
        confirmed: bool,
    },
    Default {
        name: String,
    },
    Test {
        name: String,
        model: Option<String>,
    },
    Models {
        name: String,
    },
}

#[derive(Debug, PartialEq)]
pub enum Model {
    List { filter: Option<String> },
    Set { id: String },
}

#[derive(Debug, PartialEq)]
pub enum SettingsCmd {
    Show,
    Set { key: String, value: String },
}

/// Structured CLI argument parse error so `main.rs` can render rich themed
/// errors on stderr (TTY) or crisp plain errors (pipe / `--no-color`), always
/// exiting with code 2.
#[derive(Debug, PartialEq)]
pub struct ParseError {
    pub title: String,
    pub subject: String,
    pub did_you_mean: Vec<&'static str>,
    pub valid: Option<String>,
    pub usage: Option<String>,
    pub extra: Option<(&'static str, String)>,
    pub more: Option<String>,
    pub no_color: bool,
}

impl ParseError {
    fn simple(
        title: impl Into<String>,
        subject: impl Into<String>,
        usage: Option<&str>,
        more: Option<&str>,
        no_color: bool,
    ) -> Self {
        Self {
            title: title.into(),
            subject: subject.into(),
            did_you_mean: Vec::new(),
            valid: None,
            usage: usage.map(String::from),
            extra: None,
            more: more.map(String::from),
            no_color,
        }
    }

    #[cfg(test)]
    pub fn plain(&self) -> String {
        self.render(false)
    }

    pub fn render(&self, rich: bool) -> String {
        let dym: Vec<&str> = self.did_you_mean.clone();
        let extra = self.extra.as_ref().map(|(k, v)| (*k, v.as_str()));
        crate::ui::cli_ui::error_block(
            &self.title,
            &self.subject,
            &dym,
            self.valid.as_deref(),
            self.usage.as_deref(),
            extra,
            self.more.as_deref(),
            rich,
        )
    }
}

/// Top-level command names for "Did you mean" suggestions.
pub const TOP_COMMANDS: &[&str] = &[
    "-p",
    "-session",
    "-resume",
    "-provider",
    "-model",
    "-settings",
    "-set",
    "-config",
    "-skills",
    "-mcp",
    "-tools",
    "-storage",
    "-sandbox",
    "-doctor",
    "-version",
    "-host",
    "-help",
];

pub const PROVIDER_SUBS: &[&str] = &[
    "list",
    "models",
    "test",
    "dryrun",
    "add",
    "default",
    "timeout",
    "key",
    "keys",
    "dropkey",
    "remove",
    "rm",
    "delete",
    "new-store",
];

pub const SESSION_SUBS: &[&str] = &["list", "rename", "remove", "rm", "delete"];
pub const STORAGE_SUBS: &[&str] = &["list", "prune"];
pub const SANDBOX_SUBS: &[&str] = &["list", "reset", "setup"];
pub const MODEL_SUBS: &[&str] = &["list", "set"];
pub const CONFIG_SUBS: &[&str] = &[
    "show", "check", "defaults", "format", "explain", "set", "reset",
];

/// Full plain-text CLI reference (`rune -h all` when piped / `--no-color`, and
/// the single source parsed by `Website/Server/DocsFacts_test.go`).
pub const USAGE: &str = "\
rune — a local coding agent that runs on this machine

USAGE
    rune [dir]                         open the workspace here (or in dir)
    rune -p \"fix the login bug\"        run one prompt and exit

SESSIONS
    rune -session [list]               interactive session picker (or list in pipe)
    rune -resume <id> [-branch <id>]   resume a session by id
    rune -session rename <id> <title>  rename a session
    rune -session delete <id>          permanently delete a session (alias: remove, rm)

PROVIDER & MODEL
    rune -provider list                list connections (models, search, fetch) and presets
    rune -provider add <name> -key <key> [-preset <p>] [-base <url>] [-model <m>]
    rune -provider key add <name> <key>   add an API key (alias: key <name> <key>)
    rune -provider key list <name>     list that provider's keys, masked (alias: keys)
    rune -provider key rm <name> <n>   remove key number <n> (alias: dropkey)
    rune -provider new-store --yes     set an unreadable key store aside, start anew
    rune -provider default <name>      set active default provider
    rune -provider remove <name>       remove provider configuration (alias: rm, delete)
    rune -provider test <name>         send a test request to verify it works
    rune -provider models <name>       query provider for available models
    rune -provider dryrun <name> [m]   show request payload without sending
    rune -provider timeout <n> <secs>  call timeout in seconds (`default` to clear)
    rune -model [list [filter]]        interactive model picker (or list in pipe)
    rune -model set <id>               set active model for workspace
    rune -settings                     what is in force for this workspace
    rune -set <key>=<value>            temperature, top_p, max_output, thinking, …

CAPABILITIES
    rune -skills [list|show|enable|disable|install|update|activate|deactivate|reload] [args]
    rune -mcp [list|status|add|import|approve|remove|enable|disable|validate|connect|test|disconnect|login|login-status|prompts|prompt|token|secret|reload] [args]
    Add --scope user|project|private-project to configuration changes

STORAGE & SANDBOX
    rune -storage [list]               every project folder: path, size, sessions
    rune -storage prune [--dry-run] [--yes]   delete what belonged to projects that are gone
    rune -sandbox [list]               sandbox status (or Windows access entries)
    rune -sandbox reset                take every Windows sandbox entry back
    rune -sandbox setup                set up Rune's own sandbox account (Windows only)

TOOLS, CONFIG & DIAGNOSTICS
    rune -tools [<name>]               tools the agent is offered (or full text of one)
    rune -config [show|check|defaults]   inspect or validate rune.toml
    rune -config set <key> <value>     edit one global setting
    rune -config reset <key>           restore default/inheritance
    rune -config explain <key>         explain an effective setting
    rune -config format                expand grouped settings without losing values
    rune -doctor [-v]                  check keys, sandbox and connectivity (-v for all)
    rune -host                         line-delimited JSON, for a GUI frontend
    rune -version [--check-update]     show version, platform, commit (and update status)
    rune -help [all]                   compact help, -<command> -h, or full reference

GLOBAL FLAGS (ANYWHERE)
    -project <dir>                     act on this workspace
    -db <path>                         use another engine database
    -read-only                         offer no tool that can change anything
    --no-color                         print without colour (or set NO_COLOR)
    --json                             print raw JSON for inspection commands
    -script <file>                     replay a recorded model script

KEYS, once running
    ctrl+o  session panel     ctrl+r  everything expanded    tab        permission mode
    ctrl+g  settings          ctrl+t  plan                   /undo      undo history
    ctrl+c  stop / quit       esc     close                  /help      commands
";

fn canonical_topic(raw: &str) -> String {
    match raw.trim_start_matches('-') {
        "p" | "prompt" => "p",
        "session" | "sessions" => "session",
        "resume" => "resume",
        "provider" | "providers" => "provider",
        "model" | "models" => "model",
        "settings" | "set" => "settings",
        "config" => "config",
        "skills" => "skills",
        "mcp" => "mcp",
        "tools" => "tools",
        "storage" => "storage",
        "sandbox" => "sandbox",
        "doctor" => "doctor",
        "version" | "v" => "version",
        "host" => "host",
        "all" => "all",
        other => other,
    }
    .to_string()
}

pub fn parse(argv: &[String]) -> Result<Args, Box<ParseError>> {
    let mut out = Args {
        cmd: Cmd::Ui,
        project: None,
        db: None,
        read_only: false,
        no_color: false,
        json: false,
        script: None,
    };
    let mut words: Vec<&str> = Vec::new();
    let mut cmd: Option<&str> = None;
    let mut verbose = false;
    let mut yes = false;
    let mut dry_run = false;
    let mut check_update = false;
    let mut i = 0;

    // Pre-scan `--no-color` so even early parse errors respect it.
    let no_color_hint = argv
        .iter()
        .any(|a| matches!(a.as_str(), "-no-color" | "--no-color"));

    while i < argv.len() {
        let a = argv[i].as_str();
        let value = |name: &str, i: &mut usize| -> Result<String, Box<ParseError>> {
            *i += 1;
            argv.get(*i).cloned().ok_or_else(|| {
                Box::new(ParseError::simple(
                    "missing value",
                    name,
                    Some(&format!("{name} <value>")),
                    Some("rune -h"),
                    no_color_hint,
                ))
            })
        };
        if cmd == Some("mcp") && a == "--" {
            words.extend(argv[i..].iter().map(String::as_str));
            break;
        }
        match a {
            "-project" | "--project" => {
                out.project = Some(PathBuf::from(value("-project", &mut i)?))
            }
            "-db" | "--db" => out.db = Some(PathBuf::from(value("-db", &mut i)?)),
            "-read-only" | "--read-only" => out.read_only = true,
            "-no-color" | "--no-color" => out.no_color = true,
            "-json" | "--json" => out.json = true,
            "-script" | "--script" => out.script = Some(PathBuf::from(value("-script", &mut i)?)),
            "-yes" | "--yes" | "-y" => {
                if matches!(cmd, Some("provider" | "providers" | "storage")) {
                    yes = true;
                    if matches!(cmd, Some("provider" | "providers")) {
                        words.push("--yes");
                    }
                } else {
                    words.push(a);
                }
            }
            "-dry-run" | "--dry-run" => {
                if cmd == Some("storage") {
                    dry_run = true;
                } else {
                    words.push(a);
                }
            }
            "-check-update" | "--check-update" => {
                if matches!(cmd, Some("version" | "v")) {
                    check_update = true;
                } else {
                    words.push(a);
                }
            }
            "-v" | "--verbose" | "-verbose" if cmd == Some("doctor") => {
                verbose = true;
            }
            "-h" | "-help" | "--help"
                if !matches!(cmd, Some("p" | "prompt")) || words.is_empty() =>
            {
                // Keep reading only when `-h` precedes `all` (e.g. `rune -h all`).
                if cmd.is_none() {
                    let topic = argv
                        .get(i + 1)
                        .filter(|next| next.eq_ignore_ascii_case("all"))
                        .map(|_| "all".to_string());
                    return Ok(Args {
                        cmd: Cmd::Help { topic },
                        ..out
                    });
                }
                // `rune -<cmd> -h` shows help for that command.
                return Ok(Args {
                    cmd: Cmd::Help {
                        topic: cmd.map(canonical_topic),
                    },
                    ..out
                });
            }
            "-v" | "-version" | "--version" if cmd.is_none() => {
                cmd = Some("version");
            }
            "-version" | "--version" => {
                return Ok(Args {
                    cmd: Cmd::Version { check_update },
                    ..out
                });
            }
            _ if a.starts_with('-') && cmd.is_none() => cmd = Some(a.trim_start_matches('-')),
            _ if cmd.is_none() && out.project.is_none() && !a.starts_with('-') => {
                out.project = Some(PathBuf::from(a))
            }
            _ => words.push(a),
        }
        i += 1;
    }

    let nc = out.no_color;
    out.cmd = match cmd {
        None => Cmd::Ui,
        Some("version" | "v") => Cmd::Version { check_update },
        Some("p" | "prompt") => {
            let text = words.join(" ");
            if text.trim().is_empty() {
                return Err(Box::new(ParseError::simple(
                    "missing",
                    "prompt",
                    Some("rune -p \"what to do\""),
                    Some("rune -p -h"),
                    nc,
                )));
            }
            Cmd::Once { text }
        }
        Some("host") => Cmd::Host,
        Some("detached-host") => Cmd::Detached {
            session: id(
                need(
                    &words,
                    0,
                    "session ID",
                    "rune -detached-host <session>",
                    None,
                    nc,
                )?,
                "rune -detached-host <session>",
                None,
                nc,
            )?,
        },
        Some("resume") => {
            let raw = need_with_extra(
                &words,
                0,
                "<id>",
                "rune -resume <id> [-branch <id>]",
                ("Find an id", "rune -session"),
                nc,
            )?;
            let mut branch = None;
            let mut wi = 1;
            while wi < words.len() {
                if matches!(words[wi], "-branch" | "--branch") {
                    let b = words.get(wi + 1).ok_or_else(|| {
                        ParseError::simple(
                            "missing",
                            "<branch_id>",
                            Some("rune -resume <id> -branch <branch_id>"),
                            Some("rune -resume -h"),
                            nc,
                        )
                    })?;
                    if b.trim().is_empty() {
                        return Err(Box::new(ParseError::simple(
                            "missing",
                            "<branch_id>",
                            Some("rune -resume <id> -branch <branch_id>"),
                            Some("rune -resume -h"),
                            nc,
                        )));
                    }
                    branch = Some(b.trim().to_string());
                    wi += 2;
                } else {
                    return Err(Box::new(ParseError::simple(
                        "unexpected argument",
                        words[wi],
                        Some("rune -resume <id> [-branch <id>]"),
                        Some("rune -resume -h"),
                        nc,
                    )));
                }
            }
            Cmd::Resume {
                session: id(
                    raw,
                    "rune -resume <id> [-branch <id>]",
                    Some(("Find an id", "rune -session")),
                    nc,
                )?,
                branch,
            }
        }
        Some("session" | "sessions") => Cmd::Session(session(&words, nc)?),
        Some("storage") => Cmd::Storage(storage(&words, dry_run, yes, nc)?),
        Some("sandbox") => Cmd::Sandbox(sandbox(&words, nc)?),
        Some("sandbox-runner") => Cmd::SandboxRunner {
            pipe: need(&words, 0, "<pipe>", "rune -sandbox-runner <pipe>", None, nc)?.to_string(),
        },
        Some("provider" | "providers") => Cmd::Provider(provider(&words, argv, yes, nc)?),
        Some("model" | "models") => Cmd::Model(model(&words, nc)?),
        Some("set") => {
            let pair = words.join(" ");
            let (k, v) = pair.split_once('=').ok_or_else(|| {
                ParseError::simple(
                    "expected key=value",
                    if pair.is_empty() { "(empty)" } else { &pair },
                    Some("rune -set temperature=0.2"),
                    Some("rune -settings"),
                    nc,
                )
            })?;
            Cmd::Settings(SettingsCmd::Set {
                key: k.trim().to_string(),
                value: v.trim().to_string(),
            })
        }
        Some("settings") => Cmd::Settings(SettingsCmd::Show),
        Some("tools") => Cmd::Tools {
            name: words.first().map(|s| (*s).to_string()),
        },
        Some(group @ ("skills" | "mcp")) => Cmd::Capabilities {
            group: group.into(),
            words: words.iter().map(|s| s.to_string()).collect(),
        },
        Some("config") => Cmd::Config {
            words: words.iter().map(|w| w.to_string()).collect(),
        },
        Some("doctor") => Cmd::Doctor { verbose },
        Some("upgrade-check") => Cmd::UpgradeCheck,
        Some(other) => {
            let subject = format!("-{other}");
            let dym = crate::ui::cli_ui::suggest(&subject, TOP_COMMANDS, 3);
            return Err(Box::new(ParseError {
                title: "unknown command".into(),
                subject,
                did_you_mean: dym,
                valid: None,
                usage: None,
                extra: None,
                more: Some("rune -h".into()),
                no_color: nc,
            }));
        }
    };
    Ok(out)
}

fn unknown_sub(
    cmd_label: &str,
    sub: &str,
    valid: &[&'static str],
    more: &str,
    no_color: bool,
) -> Box<ParseError> {
    Box::new(ParseError {
        title: "unknown sub-command".into(),
        subject: format!("{cmd_label} {sub}"),
        did_you_mean: crate::ui::cli_ui::suggest(sub, valid, 3),
        valid: Some(valid.join(" ")),
        usage: None,
        extra: None,
        more: Some(more.into()),
        no_color,
    })
}

fn session(words: &[&str], nc: bool) -> Result<Session, Box<ParseError>> {
    match words.first().copied() {
        None | Some("list") => Ok(Session::List),
        Some("delete" | "rm" | "remove") => {
            let raw = need_with_extra(
                words,
                1,
                "<id>",
                "rune -session remove <id>",
                ("Find an id", "rune -session"),
                nc,
            )?;
            Ok(Session::Delete {
                id: id(
                    raw,
                    "rune -session remove <id>",
                    Some(("Find an id", "rune -session")),
                    nc,
                )?,
            })
        }
        Some("rename") => {
            let raw = need_with_extra(
                words,
                1,
                "<id>",
                "rune -session rename <id> <title>",
                ("Find an id", "rune -session"),
                nc,
            )?;
            let sid = id(
                raw,
                "rune -session rename <id> <title>",
                Some(("Find an id", "rune -session")),
                nc,
            )?;
            let title = words[2..].join(" ");
            if title.trim().is_empty() {
                return Err(Box::new(ParseError::simple(
                    "missing",
                    "<title>",
                    Some("rune -session rename <id> <title>"),
                    Some("rune -session -h"),
                    nc,
                )));
            }
            Ok(Session::Rename { id: sid, title })
        }
        Some(other) => Err(unknown_sub(
            "-session",
            other,
            SESSION_SUBS,
            "rune -session -h",
            nc,
        )),
    }
}

fn provider(
    words: &[&str],
    argv: &[String],
    yes: bool,
    nc: bool,
) -> Result<Provider, Box<ParseError>> {
    match words.first().copied() {
        None | Some("list") => Ok(Provider::List),
        Some("add") => {
            let name = need(
                words,
                1,
                "<name>",
                "rune -provider add <name> -key <key> [-preset <p>] [-base <url>] [-model <m>]",
                Some("rune -provider -h"),
                nc,
            )?
            .to_string();
            Ok(Provider::Add {
                preset: opt(argv, "-preset"),
                base_url: opt(argv, "-base").or_else(|| opt(argv, "-base-url")),
                key_name: opt(argv, "-key-name"),
                key: opt(argv, "-key"),
                model: opt(argv, "-model"),
                name,
            })
        }
        Some("remove" | "rm" | "delete") => Ok(Provider::Remove {
            name: need(
                words,
                1,
                "<name>",
                "rune -provider remove <name>",
                Some("rune -provider -h"),
                nc,
            )?
            .to_string(),
        }),
        Some("timeout") => {
            let name = need(
                words,
                1,
                "<name>",
                "rune -provider timeout <name> <seconds|default>",
                Some("rune -provider -h"),
                nc,
            )?
            .to_string();
            let raw = need(
                words,
                2,
                "<seconds|default>",
                "rune -provider timeout <name> <seconds|default>",
                Some("rune -provider -h"),
                nc,
            )?;
            let seconds = match raw {
                "default" | "none" => None,
                n => Some(n.parse().map_err(|_| {
                    Box::new(ParseError::simple(
                        "not a whole number of seconds",
                        raw,
                        Some("rune -provider timeout <name> <seconds|default>"),
                        Some("rune -provider -h"),
                        nc,
                    ))
                })?),
            };
            Ok(Provider::Timeout { name, seconds })
        }
        Some("dryrun") => Ok(Provider::DryRun {
            name: need(
                words,
                1,
                "<name>",
                "rune -provider dryrun <name> [model]",
                Some("rune -provider -h"),
                nc,
            )?
            .to_string(),
            model: words.get(2).map(|s| s.to_string()),
        }),
        Some("keys") => Ok(Provider::Keys {
            name: need(
                words,
                1,
                "<name>",
                "rune -provider key list <name>",
                Some("rune -provider -h"),
                nc,
            )?
            .to_string(),
        }),
        Some("new-store") => Ok(Provider::NewStore {
            confirmed: yes || words.get(1).is_some_and(|w| *w == "--yes"),
        }),
        Some("dropkey") => {
            let name = need(
                words,
                1,
                "<name>",
                "rune -provider key rm <name> <n>",
                Some("rune -provider -h"),
                nc,
            )?
            .to_string();
            let pos = need(
                words,
                2,
                "<n>",
                "rune -provider key rm <name> <n>",
                Some("rune -provider -h"),
                nc,
            )?;
            Ok(Provider::DropKey {
                name,
                position: pos.parse().map_err(|_| {
                    Box::new(ParseError::simple(
                        "not a key position",
                        pos,
                        Some("rune -provider key rm <name> <n>"),
                        Some("rune -provider key list <name>"),
                        nc,
                    ))
                })?,
            })
        }
        Some("key") => match words.get(1).copied() {
            Some("add") => Ok(Provider::Key {
                name: need(
                    words,
                    2,
                    "<name>",
                    "rune -provider key add <name> <key>",
                    Some("rune -provider -h"),
                    nc,
                )?
                .to_string(),
                key: need(
                    words,
                    3,
                    "<key>",
                    "rune -provider key add <name> <key>",
                    Some("rune -provider -h"),
                    nc,
                )?
                .to_string(),
            }),
            Some("list") => Ok(Provider::Keys {
                name: need(
                    words,
                    2,
                    "<name>",
                    "rune -provider key list <name>",
                    Some("rune -provider -h"),
                    nc,
                )?
                .to_string(),
            }),
            Some("rm" | "remove" | "delete") => {
                let name = need(
                    words,
                    2,
                    "<name>",
                    "rune -provider key rm <name> <n>",
                    Some("rune -provider -h"),
                    nc,
                )?
                .to_string();
                let pos = need(
                    words,
                    3,
                    "<n>",
                    "rune -provider key rm <name> <n>",
                    Some("rune -provider -h"),
                    nc,
                )?;
                Ok(Provider::DropKey {
                    name,
                    position: pos.parse().map_err(|_| {
                        Box::new(ParseError::simple(
                            "not a key position",
                            pos,
                            Some("rune -provider key rm <name> <n>"),
                            Some("rune -provider key list <name>"),
                            nc,
                        ))
                    })?,
                })
            }
            _ => Ok(Provider::Key {
                name: need(
                    words,
                    1,
                    "<name>",
                    "rune -provider key add <name> <key>",
                    Some("rune -provider -h"),
                    nc,
                )?
                .to_string(),
                key: need(
                    words,
                    2,
                    "<key>",
                    "rune -provider key add <name> <key>",
                    Some("rune -provider -h"),
                    nc,
                )?
                .to_string(),
            }),
        },
        Some("default") => Ok(Provider::Default {
            name: need(
                words,
                1,
                "<name>",
                "rune -provider default <name>",
                Some("rune -provider -h"),
                nc,
            )?
            .to_string(),
        }),
        Some("test") => Ok(Provider::Test {
            name: need(
                words,
                1,
                "<name>",
                "rune -provider test <name> [-model <m>]",
                Some("rune -provider -h"),
                nc,
            )?
            .to_string(),
            model: opt(argv, "-model"),
        }),
        Some("models") => Ok(Provider::Models {
            name: need(
                words,
                1,
                "<name>",
                "rune -provider models <name>",
                Some("rune -provider -h"),
                nc,
            )?
            .to_string(),
        }),
        Some(other) => Err(unknown_sub(
            "-provider",
            other,
            PROVIDER_SUBS,
            "rune -provider -h",
            nc,
        )),
    }
}

fn storage(words: &[&str], dry_run: bool, yes: bool, nc: bool) -> Result<Storage, Box<ParseError>> {
    match words.first().copied() {
        None | Some("list") => Ok(Storage::List),
        Some("prune") => Ok(Storage::Prune { dry_run, yes }),
        Some(other) => Err(unknown_sub(
            "-storage",
            other,
            STORAGE_SUBS,
            "rune -storage -h",
            nc,
        )),
    }
}

fn sandbox(words: &[&str], nc: bool) -> Result<SandboxCmd, Box<ParseError>> {
    match words {
        [] | ["list"] => Ok(SandboxCmd::List),
        ["reset"] => Ok(SandboxCmd::Reset),
        ["setup"] => Ok(SandboxCmd::Setup),
        ["account-setup", path] if !path.is_empty() => Ok(SandboxCmd::AccountSetup {
            path: PathBuf::from(path),
        }),
        ["account-setup"] => Err(Box::new(ParseError::simple(
            "missing",
            "<path>",
            Some("rune -sandbox account-setup <path>"),
            Some("rune -sandbox -h"),
            nc,
        ))),
        _ => Err(unknown_sub(
            "-sandbox",
            &words.join(" "),
            SANDBOX_SUBS,
            "rune -sandbox -h",
            nc,
        )),
    }
}

fn model(words: &[&str], nc: bool) -> Result<Model, Box<ParseError>> {
    match words.first().copied() {
        None => Ok(Model::List { filter: None }),
        Some("list") => Ok(Model::List {
            filter: (words.len() > 1).then(|| words[1..].join(" ")),
        }),
        Some("set") => Ok(Model::Set {
            id: need(
                words,
                1,
                "<id>",
                "rune -model set <id>",
                Some("rune -model -h"),
                nc,
            )?
            .to_string(),
        }),
        Some(other) => Err(unknown_sub(
            "-model",
            other,
            MODEL_SUBS,
            "rune -model -h",
            nc,
        )),
    }
}

fn opt(argv: &[String], flag: &str) -> Option<String> {
    argv.iter()
        .position(|a| a == flag)
        .and_then(|i| argv.get(i + 1))
        .cloned()
}

fn need<'a>(
    words: &'a [&'a str],
    at: usize,
    what: &str,
    usage: &str,
    more: Option<&str>,
    nc: bool,
) -> Result<&'a str, Box<ParseError>> {
    words
        .get(at)
        .copied()
        .filter(|w| !w.is_empty())
        .ok_or_else(|| Box::new(ParseError::simple("missing", what, Some(usage), more, nc)))
}

fn need_with_extra<'a>(
    words: &'a [&'a str],
    at: usize,
    what: &str,
    usage: &str,
    extra: (&'static str, &'static str),
    nc: bool,
) -> Result<&'a str, Box<ParseError>> {
    words
        .get(at)
        .copied()
        .filter(|w| !w.is_empty())
        .ok_or_else(|| {
            Box::new(ParseError {
                title: "missing".into(),
                subject: what.into(),
                did_you_mean: Vec::new(),
                valid: None,
                usage: Some(usage.into()),
                extra: Some((extra.0, extra.1.into())),
                more: None,
                no_color: nc,
            })
        })
}

fn id(
    text: &str,
    usage: &str,
    extra: Option<(&'static str, &'static str)>,
    nc: bool,
) -> Result<i64, Box<ParseError>> {
    text.parse().map_err(|_| {
        Box::new(ParseError {
            title: "not a session id".into(),
            subject: format!("{text} (expected a number)"),
            did_you_mean: Vec::new(),
            valid: None,
            usage: Some(usage.into()),
            extra: extra.map(|(k, v)| (k, v.into())),
            more: None,
            no_color: nc,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_of(line: &str) -> Args {
        let argv: Vec<String> = line.split_whitespace().map(String::from).collect();
        parse(&argv).unwrap()
    }

    #[test]
    fn bare_rune_opens_the_ui_here() {
        let a = parse_of("");
        assert_eq!(a.cmd, Cmd::Ui);
        assert!(a.project.is_none());
    }

    #[test]
    fn a_bare_word_is_the_workspace() {
        assert_eq!(
            parse_of("/home/dev/app").project,
            Some(PathBuf::from("/home/dev/app"))
        );
    }

    #[test]
    fn a_prompt_keeps_all_of_its_words() {
        assert_eq!(
            parse_of("-p fix the login bug").cmd,
            Cmd::Once {
                text: "fix the login bug".into()
            }
        );
    }

    #[test]
    fn layered_help_topics_and_all_parse_cleanly() {
        assert_eq!(parse_of("-h").cmd, Cmd::Help { topic: None });
        assert_eq!(parse_of("-help").cmd, Cmd::Help { topic: None });
        assert_eq!(parse_of("--help").cmd, Cmd::Help { topic: None });
        assert_eq!(
            parse_of("-h all").cmd,
            Cmd::Help {
                topic: Some("all".into())
            }
        );
        assert_eq!(
            parse_of("-provider -h").cmd,
            Cmd::Help {
                topic: Some("provider".into())
            }
        );
        assert_eq!(
            parse_of("-skills --help").cmd,
            Cmd::Help {
                topic: Some("skills".into())
            }
        );
        assert_eq!(
            parse_of("-providers -h").cmd,
            Cmd::Help {
                topic: Some("provider".into())
            }
        );
    }

    #[test]
    fn new_aliases_and_flags_parse_alongside_old_spellings() {
        assert_eq!(parse_of("-session list").cmd, Cmd::Session(Session::List));
        assert_eq!(
            parse_of("-session remove 12").cmd,
            Cmd::Session(Session::Delete { id: 12 })
        );
        assert_eq!(
            parse_of("-session rm 12").cmd,
            Cmd::Session(Session::Delete { id: 12 })
        );
        assert_eq!(
            parse_of("-session delete 12").cmd,
            Cmd::Session(Session::Delete { id: 12 })
        );
        assert_eq!(
            parse_of("-provider key add mimo sk-123").cmd,
            Cmd::Provider(Provider::Key {
                name: "mimo".into(),
                key: "sk-123".into()
            })
        );
        assert_eq!(
            parse_of("-provider key list mimo").cmd,
            Cmd::Provider(Provider::Keys {
                name: "mimo".into()
            })
        );
        assert_eq!(
            parse_of("-provider key rm mimo 2").cmd,
            Cmd::Provider(Provider::DropKey {
                name: "mimo".into(),
                position: 2
            })
        );
        assert_eq!(
            parse_of("-provider key mimo sk-123").cmd,
            Cmd::Provider(Provider::Key {
                name: "mimo".into(),
                key: "sk-123".into()
            })
        );
        assert_eq!(
            parse_of("-provider delete mimo").cmd,
            Cmd::Provider(Provider::Remove {
                name: "mimo".into()
            })
        );
        assert_eq!(
            parse_of("-storage prune --dry-run").cmd,
            Cmd::Storage(Storage::Prune {
                dry_run: true,
                yes: false
            })
        );
        assert_eq!(
            parse_of("-storage prune --yes").cmd,
            Cmd::Storage(Storage::Prune {
                dry_run: false,
                yes: true
            })
        );
        assert_eq!(parse_of("-doctor -v").cmd, Cmd::Doctor { verbose: true });
        assert_eq!(
            parse_of("-version --check-update").cmd,
            Cmd::Version { check_update: true }
        );
        assert_eq!(
            parse_of("-tools inspect_file").cmd,
            Cmd::Tools {
                name: Some("inspect_file".into())
            }
        );
        assert_eq!(
            parse_of("-model list flash").cmd,
            Cmd::Model(Model::List {
                filter: Some("flash".into())
            })
        );
    }

    #[test]
    fn the_key_may_appear_anywhere_on_the_line() {
        let before = parse_of("-provider add mimo -key sk-abc -model mimo-v2.5-pro");
        let expected = Provider::Add {
            name: "mimo".into(),
            preset: None,
            base_url: None,
            key_name: None,
            key: Some("sk-abc".into()),
            model: Some("mimo-v2.5-pro".into()),
        };
        assert_eq!(before.cmd, Cmd::Provider(expected));
    }

    #[test]
    fn modifiers_work_with_any_command() {
        let a = parse_of("-session -project /tmp/x -read-only");
        assert_eq!(a.cmd, Cmd::Session(Session::List));
        assert_eq!(a.project, Some(PathBuf::from("/tmp/x")));
        assert!(a.read_only);
    }

    #[test]
    fn storage_lists_by_default_and_prunes_on_request() {
        assert_eq!(parse_of("-storage").cmd, Cmd::Storage(Storage::List));
        assert_eq!(parse_of("-storage list").cmd, Cmd::Storage(Storage::List));
        assert_eq!(
            parse_of("-storage prune").cmd,
            Cmd::Storage(Storage::Prune {
                dry_run: false,
                yes: false
            })
        );
        let argv: Vec<String> = vec!["-storage".into(), "wipe".into()];
        let err = parse(&argv).unwrap_err();
        assert_eq!(err.title, "unknown sub-command");
        assert!(err.plain().contains("-storage wipe"));
    }

    #[test]
    fn sandbox_lists_by_default_and_resets_on_request() {
        assert_eq!(parse_of("-sandbox").cmd, Cmd::Sandbox(SandboxCmd::List));
        assert_eq!(
            parse_of("-sandbox list").cmd,
            Cmd::Sandbox(SandboxCmd::List)
        );
        assert_eq!(
            parse_of("-sandbox reset").cmd,
            Cmd::Sandbox(SandboxCmd::Reset)
        );
        assert_eq!(
            parse_of("-sandbox setup").cmd,
            Cmd::Sandbox(SandboxCmd::Setup)
        );
        for wrong in [vec!["-sandbox", "wipe"], vec!["-sandbox", "reset", "now"]] {
            let argv: Vec<String> = wrong.iter().map(|w| w.to_string()).collect();
            assert!(parse(&argv).unwrap_err().plain().contains("-sandbox"));
        }
    }

    #[test]
    fn plural_and_singular_names_both_work() {
        assert_eq!(parse_of("-providers").cmd, Cmd::Provider(Provider::List));
        assert_eq!(
            parse_of("-provider new-store").cmd,
            Cmd::Provider(Provider::NewStore { confirmed: false })
        );
        assert_eq!(
            parse_of("-provider new-store --yes").cmd,
            Cmd::Provider(Provider::NewStore { confirmed: true })
        );
        assert_eq!(parse_of("-sessions").cmd, Cmd::Session(Session::List));
    }

    #[test]
    fn set_takes_a_pair_and_says_so_when_it_does_not() {
        assert_eq!(
            parse_of("-set temperature=0.2").cmd,
            Cmd::Settings(SettingsCmd::Set {
                key: "temperature".into(),
                value: "0.2".into()
            })
        );
        let argv: Vec<String> = vec!["-set".into(), "temperature".into()];
        assert!(parse(&argv).unwrap_err().plain().contains("key=value"));
    }

    #[test]
    fn a_missing_argument_answers_with_the_usage_for_that_command() {
        let argv: Vec<String> = vec!["-session".into(), "delete".into()];
        let err = parse(&argv).unwrap_err().plain();
        assert!(err.contains("missing") && err.contains("rune -session remove <id>"));
    }

    #[test]
    fn an_unknown_command_is_compact_and_points_to_help() {
        let argv: Vec<String> = vec!["-tols".into()];
        let e = parse(&argv).unwrap_err();
        let plain = e.plain();
        assert!(plain.contains("unknown command"));
        assert!(plain.contains("-tools"));
        assert!(plain.contains("rune -h"));
        assert!(!plain.contains("USAGE\n"));
    }

    #[test]
    fn rename_keeps_a_title_made_of_several_words() {
        assert_eq!(
            parse_of("-session rename 12 the login work").cmd,
            Cmd::Session(Session::Rename {
                id: 12,
                title: "the login work".into()
            })
        );
    }

    #[test]
    fn ids_that_are_not_numbers_are_refused_by_name() {
        let argv: Vec<String> = vec!["-resume".into(), "latest".into()];
        assert!(parse(&argv).unwrap_err().plain().contains("latest"));
    }

    #[test]
    fn undo_is_only_an_interactive_slash_command() {
        for flag in ["-undo", "-checkpoint"] {
            for words in [
                vec![flag],
                vec![flag, "list"],
                vec![flag, "diff", "1"],
                vec![flag, "restore", "1"],
            ] {
                let argv = words.into_iter().map(String::from).collect::<Vec<_>>();
                assert!(parse(&argv).is_err(), "retired command accepted: {argv:?}");
            }
        }
        assert!(USAGE.contains("/undo"));
        assert!(!USAGE.contains("ctrl+u") && !USAGE.contains("rune -undo"));
    }

    #[test]
    fn resume_requires_session_id() {
        let argv: Vec<String> = vec!["-resume".into()];
        let err = parse(&argv).unwrap_err().plain();
        assert!(err.contains("rune -resume <id>"));

        let ok = parse_of("-resume 67");
        assert_eq!(
            ok.cmd,
            Cmd::Resume {
                session: 67,
                branch: None,
            }
        );

        let with_branch = parse_of("-resume 67 -branch b1");
        assert_eq!(
            with_branch.cmd,
            Cmd::Resume {
                session: 67,
                branch: Some("b1".into()),
            }
        );
    }

    #[test]
    fn json_flag_works_with_skills_and_mcp() {
        let a = parse(&["-skills", "list", "--json"].map(String::from)).unwrap();
        assert!(a.json);
        assert_eq!(
            a.cmd,
            Cmd::Capabilities {
                group: "skills".into(),
                words: vec!["list".into()],
            }
        );

        let b = parse(&["--json", "-mcp", "status"].map(String::from)).unwrap();
        assert!(b.json);
        assert_eq!(
            b.cmd,
            Cmd::Capabilities {
                group: "mcp".into(),
                words: vec!["status".into()],
            }
        );
    }
}
