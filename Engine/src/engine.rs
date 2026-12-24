//! The facade a frontend drives: commands in, events out.
//!
//! Everything below this file is the engine proper; everything above it is a
//! frontend. `Engine` owns the sessions, dispatches [`Command`]s, and hands out
//! one [`Event`] stream. It does not know or care whether the frontend on the
//! other end is a terminal, a GUI, or a test.
//!
//! Commands are answered immediately with an `ack`. A prompt does **not** block
//! the answer — it runs on its own thread, so a frontend can cancel it or reply
//! to a permission question while it is still going.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use serde_json::{json, Value};

use crate::checkpoint::Checkpoints;
use crate::error::{Error, Result};
use crate::jail::Jail;
use crate::memory::Memory;
use crate::panic;
use crate::perm::broker::Broker;
use crate::perm::Gate;
use crate::perm::Mode;
use crate::proto::{Command, Event};
use crate::provider::Provider;
use crate::sandbox::Sandbox;
use crate::session::{call, turn, NewSession, Runtime, Session, SessionState};
use crate::settings::{ModelSettings, Settings};
use crate::store::Db;
use crate::tools::Registry;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const CHANNEL: &str = "";
pub const DISPLAY_VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct Config {
    /// Where sessions, permissions and checkpoint manifests live. Its
    /// directory is the store's root: every project's folder
    /// (`crate::project`) and the `run/` locks sit beside it.
    pub db_path: PathBuf,
    /// Where the user's settings and keys live.
    pub data_dir: PathBuf,
    pub provider: Arc<dyn Provider>,
    /// Providers and keys the user configured. Shared with the live provider, so
    /// adding an endpoint at runtime takes effect on the next call rather than
    /// on the next launch.
    pub settings: Arc<Mutex<Settings>>,
    /// Offer only the tools that cannot change anything.
    pub read_only: bool,
    /// One prompt, one answer, no tools on the wire (`rune -p`).
    pub one_shot: bool,
}

impl Config {
    /// An engine rooted at an explicit pair of paths.
    ///
    /// The user's providers and keys are read from `data_dir`, so a test or a
    /// second install pointed at its own directory is genuinely isolated — it
    /// cannot pick up the real machine's credentials by accident.
    pub fn at(db_path: PathBuf, data_dir: PathBuf, provider: Arc<dyn Provider>) -> Result<Config> {
        let settings = Arc::new(Mutex::new(Settings::load(&data_dir, &db_path)?));
        Ok(Config {
            db_path,
            data_dir,
            provider,
            settings,
            read_only: false,
            one_shot: false,
        })
    }

    /// The standard local layout: `$RUNE_HOME`, else `~/.rune/`.
    pub fn local(provider: Arc<dyn Provider>) -> Result<Config> {
        let db_path = Db::default_path()?;
        let data_dir = db_path
            .parent()
            .map(|p| p.to_path_buf())
            .ok_or_else(|| Error::invalid("data directory has no parent"))?;
        Config::at(db_path, data_dir, provider)
    }
}

pub struct Engine {
    rt: Runtime,
    broker: Arc<Broker>,
    settings: Arc<Mutex<Settings>>,
    /// The store's root, where each project's folder lives: one root for the
    /// sessions the store files there and the memory, undo blobs and scratch
    /// the engine keeps beside them.
    home: PathBuf,
    sessions: HashMap<i64, Session>,
    running: HashMap<i64, JoinHandle<()>>,
    catalogues: Vec<JoinHandle<()>>,
    provider_work: Arc<Mutex<()>>,
    provider_models: HashMap<(i64, String), String>,
    /// This engine is a session host and took over what the build before it
    /// handed on: from here, a session it opens tells the model of the
    /// background tasks it was never told ended ([`Engine::settle_background`]).
    background_settled: bool,
    /// The configuration generation whose providers and keys this engine read
    /// ([`Engine::follow_configuration`]).
    configuration_seen: u64,
}

impl Engine {
    /// Build an engine and the event stream it writes to.
    pub fn start(cfg: Config) -> Result<(Engine, Receiver<Event>)> {
        // A home an older build wrote is upgraded by the frontend before any
        // engine opens it (`crate::upgrade`). Opened as it is, new sessions
        // would be filed beside old ones this build cannot see.
        if let Some(store) = cfg.db_path.parent() {
            if crate::upgrade::pending(store)? {
                return Err(Error::invalid(
                    "this Rune home is still in an older format; it is upgraded before an engine opens it",
                ));
            }
        }
        // One shared configuration for the whole engine. Limits is a view over the
        // same handle Settings holds, so a SettingsSet reload reaches both — no
        // frozen startup snapshot anywhere downstream.
        let shared_config = panic::lock(&cfg.settings).config.clone();
        let limits = Arc::new(crate::limits::Limits::over(shared_config));
        let configuration_seen = limits.config.generation();
        let db = Db::open(&cfg.db_path, limits.config.duration("storage.busy_timeout"))?;
        let (tx, rx) = channel();

        // Read before anything else is built: a config the user got wrong should
        // stop the engine here, with the reason, rather than take effect halfway.
        let registry = Arc::new(if cfg.read_only {
            Registry::read_only(Arc::clone(&limits), Arc::clone(&cfg.settings))
        } else if cfg.one_shot {
            Registry::one_shot(Arc::clone(&limits), Arc::clone(&cfg.settings))
        } else {
            Registry::new(Arc::clone(&limits), Arc::clone(&cfg.settings))
        });

        // Scratch directories outlive a crash. Sweep the old ones on the way up
        // rather than leaving a machine to fill with them.
        //
        // On a thread of its own, and this is the whole point: a machine
        // that has not opened Rune for a day can be holding a gigabyte of them
        // across a hundred thousand directories, and a launch that deletes
        // that much *before the first frame* is a launch that looks like a
        // hang. Nothing here is needed to answer the first request, so nothing
        // here may stand in front of it.
        let home = db.jsonl.root().to_path_buf();
        let sweep_home = home.clone();
        let sweep_after = limits.config.duration("storage.scratch_lifetime");
        let _ = std::thread::Builder::new()
            .name("rune-scratch-sweep".into())
            .spawn(move || sweep_stale_scratch(&sweep_home, sweep_after));
        // And `run/` of what no process can be using: a deleted session's
        // files, and what a host of an earlier boot left (`store::run_files`).
        let sessions: std::collections::HashSet<i64> = db.session_ids().unwrap_or_default();
        let run_home = home.clone();
        let _ = std::thread::Builder::new()
            .name("rune-run-sweep".into())
            .spawn(move || {
                crate::store::run_files::sweep(&run_home, &sessions, crate::platform::boot_time())
            });

        let engine = Engine {
            rt: Runtime {
                mcp: crate::capabilities::mcp::Runtime::new()?,
                db: Arc::new(Mutex::new(db)),
                registry,
                limits,
                provider: cfg.provider,
                settings: Arc::clone(&cfg.settings),
                events: crate::session::live::Bus::new(tx),
            },
            broker: Arc::new(Broker::new()),
            settings: cfg.settings,
            home,
            sessions: HashMap::new(),
            running: HashMap::new(),
            catalogues: Vec::new(),
            provider_work: Arc::new(Mutex::new(())),
            provider_models: HashMap::new(),
            background_settled: false,
            configuration_seen,
        };
        Ok((engine, rx))
    }

    /// The first line a frontend should see: what this engine is and what it can
    /// actually enforce on this machine.
    pub fn announce(&self, sandbox: &Sandbox) {
        self.emit(Event::Ready {
            version: VERSION.to_string(),
            protocol: crate::proto::PROTOCOL,
            sandbox: sandbox.report().clone(),
        });
    }

    /// Handle one command. Returns `false` when the frontend asked to shut down.
    pub fn handle(&mut self, cmd: Command) -> bool {
        self.follow_configuration();
        let id = cmd.request_id();
        if matches!(cmd, Command::Shutdown { .. }) {
            self.shutdown();
            Self::ack(&self.rt.events, id, Ok(None));
            return false;
        }
        if let Command::OpenUrl { url, .. } = &cmd {
            let url = match crate::platform::BrowserUrl::parse(url) {
                Ok(url) => url,
                Err(error) => {
                    Self::ack(&self.rt.events, id, Err(error));
                    return true;
                }
            };
            self.catalogues.retain(|worker| !worker.is_finished());
            if self.catalogues.len() >= 16 {
                Self::ack(
                    &self.rt.events,
                    id,
                    Err(Error::invalid(
                        "Desktop opening is busy; copy the destination instead.",
                    )),
                );
                return true;
            }
            let events = self.rt.events.clone();
            self.catalogues.push(std::thread::spawn(move || {
                Self::ack(
                    &events,
                    id,
                    crate::platform::open_browser(&url)
                        .map(|_| None)
                        .map_err(Error::from),
                );
            }));
            return true;
        }
        if let Command::CapabilityManage {
            session, request, ..
        } = &cmd
        {
            let state = match self.resume(*session) {
                Ok(s) => s.state,
                Err(e) => {
                    Self::ack(&self.rt.events, id, Err(e));
                    return true;
                }
            };
            if state.is_busy() {
                Self::ack(
                    &self.rt.events,
                    id,
                    Err(Error::invalid(
                        "Wait for the active operation before managing capabilities",
                    )),
                );
                return true;
            }
            let request = request.clone();
            let events = self.rt.events.clone();
            let database = self.rt.db.clone();
            let Some(guard) = state.begin_guarded() else {
                return true;
            };
            self.catalogues.retain(|h| !h.is_finished());
            if self.catalogues.len() >= 16 {
                drop(guard);
                Self::ack(
                    &self.rt.events,
                    id,
                    Err(Error::invalid("Capability operations are busy")),
                );
                return true;
            }
            self.catalogues.push(std::thread::spawn(move||{
                let result=panic::catch("capability management",||{
                    *panic::lock(&state.capabilities.input.operation)=Some(("host-capability".into(),state.cancel.clone()));
                    // A reload asks nobody: a server whose folders outside the
                    // workspace are not allowed yet is put to the person at the
                    // next turn (`call::authorize_mcp_roots`).
                    let result=crate::capabilities::manage::execute(&state.capabilities,&state.registry,&request,&state.cancel,&|_,roots|state.mcp_roots_held(roots));
                    *panic::lock(&state.capabilities.input.operation)=None;
                    let result=result?;
                    // MCP prompt content comes from outside; it is Rune's report
                    // of what the user ran, never the user's own words, so no
                    // classifier reads it as the user's authorization.
                    use crate::store::sessions::{ContextKind, ContextMeta, NewMessage};
                    if request.group=="mcp" && request.operation=="prompt" {
                        let source=request.arguments.first().cloned().unwrap_or_default();
                        let text=crate::frame::block("mcp_prompt",&[("server",&source),("note","the user ran this MCP server prompt; its content comes from the server")],&serde_json::to_string(&result["messages"])?);
                        let db=panic::lock(&database);
                        let turn=db.max_turn(state.id)?;
                        db.append_message(state.id,NewMessage::context(turn,&text,ContextMeta::named(ContextKind::McpPrompt,&source)))?;
                        let _=events.send(crate::proto::Event::Context{
                            session:state.id,
                            turn,
                            kind:"mcp_prompt".into(),
                            note:source,
                            at:crate::store::now_ms(),
                        });
                    }
                    Ok(result)
                }).and_then(|r|r);
                drop(guard);
                Self::ack(&events,id,result.map(Some));
            }));
            return true;
        }
        // Serialize registry mutations away from the UI thread. A probe may
        // take seconds; navigation and turn cancellation must remain available.
        if matches!(
            cmd,
            Command::ProviderModels { .. }
                | Command::ProviderAdd { .. }
                | Command::ProviderTest { .. }
                | Command::ProviderKey { .. }
                | Command::ProviderRemove { .. }
                | Command::ProviderTimeout { .. }
                | Command::ProviderDropKey { .. }
                | Command::ProviderRenameKey { .. }
                | Command::CredentialsNew { .. }
                | Command::ProviderDropModel { .. }
                | Command::ProviderDefault { .. }
                | Command::ProviderBaseUrl { .. }
                | Command::ServiceAccount { .. }
                | Command::ServiceSelect { .. }
                | Command::ServiceSave { .. }
                | Command::ServiceTest { .. }
                | Command::ServiceRemove { .. }
                | Command::ServiceOptions { .. }
        ) {
            self.catalogues.retain(|h| !h.is_finished());
            if self.catalogues.len() >= 16 {
                Self::ack(
                    &self.rt.events,
                    id,
                    Err(Error::invalid(
                        "Provider operations are busy. Try again shortly.",
                    )),
                );
                return true;
            }
            let settings = Arc::clone(&self.settings);
            let events = self.rt.events.clone();
            let serial = Arc::clone(&self.provider_work);
            // Every open window hears about the change, not only the one that
            // asked: a key added in one window is a key the other windows'
            // key rings must show, and the owner's rule is that this is live
            // without a relaunch (2026-11-07).
            let windows: Vec<(i64, crate::settings::ModelSettings)> = self
                .sessions
                .iter()
                .map(|(id, s)| (*id, s.state.settings()))
                .collect();
            self.catalogues.push(std::thread::spawn(move || {
                let _guard = panic::lock(&serial);
                let result = panic::catch("provider operation", || {
                    panic::lock(&settings).reload_providers();
                    panic::lock(&settings).reload_secrets();
                    crate::settings::manage::execute(&settings, cmd)
                })
                .and_then(|r| r);
                if result.is_ok() {
                    for (session, current) in windows {
                        let desc = crate::settings::manage::describe(&settings, &current, false);
                        let _ = events.send(crate::proto::Event::Settings {
                            session,
                            settings: desc,
                        });
                    }
                }
                Self::ack(&events, id, result.map(Some));
            }));
            return true;
        }
        // Answered in the stream, not after it: see `session::view`.
        if let Command::SessionView { session, .. } = &cmd {
            self.answer_view(id, *session);
            return true;
        }
        if let Command::SessionSubAgentView {
            session,
            sub_agent_id,
            ..
        } = &cmd
        {
            self.answer_sub_agent_view(id, *session, sub_agent_id.clone());
            return true;
        }
        let result = self.dispatch_local(cmd);
        Self::ack(&self.rt.events, id, result);
        true
    }

    /// Answer `session.view`: what needs the file system or a lock an emitter
    /// holds is worked out first, then the database is taken and the answer is
    /// built and sent in the one critical section of the event stream.
    fn answer_sub_agent_view(&mut self, id: u64, session: i64, sub_agent_id: String) {
        let s = match self.resume(session) {
            Ok(s) => s,
            Err(e) => {
                Self::ack(&self.rt.events, id, Err(e));
                return;
            }
        };
        let parent_settings =
            crate::settings::manage::describe(&self.settings, &s.state.settings(), true);
        let rt = self.rt.clone();
        let st = Arc::clone(&s.state);
        self.rt
            .events
            .answer_sub_agent(id, session, &sub_agent_id, |account| {
                st.sub_agents
                    .build_view(&rt, &st, &sub_agent_id, account, parent_settings)
            });
    }

    fn answer_view(&mut self, id: u64, session: i64) {
        let s = match self.resume(session) {
            Ok(s) => s,
            Err(e) => {
                Self::ack(&self.rt.events, id, Err(e));
                return;
            }
        };
        if self.background_settled {
            s.state.background.settle_unreported();
        }
        let mode = s.state.mode();
        // Its own statement: a guard taken inside the literal below would be
        // held to its end, and the classifier status takes the same lock.
        let prices = panic::lock(&self.settings).prices();
        let standing = crate::session::view::Standing {
            settings: crate::settings::manage::describe(&self.settings, &s.state.settings(), true),
            prices,
            file_changes: s
                .state
                .files
                .refresh(&self.rt, &s.state)
                .ok()
                .and_then(|changes| serde_json::to_value(changes).ok())
                .unwrap_or_else(|| json!([])),
            mode: mode.as_str().to_string(),
            classifier: crate::perm::classifier::session_status(&self.rt, &s.state)
                .unwrap_or(Value::Null),
        };
        let db = panic::lock(&self.rt.db);
        self.rt.events.answer(id, session, |account| {
            crate::session::view::build(&db, &s.state, account, standing)
        });
    }

    /// Every command meets the configuration as disk holds it now — whichever
    /// process saved it: a window still on its draft answers its Settings from
    /// this engine, a GUI's `-host` from its own (owner, 2026-10-14). Checked
    /// here, not left to the shared handle's own pace, so an answer is never
    /// older than the change that made the window ask; the provider list and
    /// keys, read apart from the fields, follow the same change.
    fn follow_configuration(&mut self) {
        let _ = self.rt.limits.config.reload_if_changed();
        let generation = self.rt.limits.config.generation();
        if generation == self.configuration_seen {
            return;
        }
        self.configuration_seen = generation;
        let mut settings = panic::lock(&self.settings);
        settings.reload_providers();
        settings.reload_secrets();
    }

    pub fn dispatch_local(&mut self, cmd: Command) -> Result<Option<Value>> {
        self.follow_configuration();
        let manual_shell = matches!(
            &cmd,
            Command::ShellSubmit { .. } | Command::DraftShellPromote { .. }
        );
        match cmd {
            Command::OpenUrl { url, .. } => {
                let url = crate::platform::BrowserUrl::parse(&url)?;
                crate::platform::open_browser(&url)?;
                Ok(None)
            }
            Command::DraftOpen { project, token, .. } => {
                let fresh_settings = self.settings_for_fresh(None)?;
                let defaults = crate::store::composer::Composer {
                    settings: fresh_settings.clone(),
                    ..Default::default()
                };
                let root = panic::lock(&self.rt.db).jsonl.root().to_path_buf();
                let mut draft = crate::store::drafts::Drafts::new(&root).open(
                    std::path::Path::new(&project),
                    defaults,
                    token,
                )?;
                let global_updated_at = panic::lock(&self.rt.db)
                    .get_global_settings_updated_at()
                    .unwrap_or(0);
                let draft_is_empty =
                    draft.composer.text.trim().is_empty() && draft.composer.attachments.is_empty();
                if draft_is_empty
                    && (!draft.composer.preference_changed || global_updated_at > draft.updated_at)
                {
                    draft.composer.settings = fresh_settings;
                }
                let settings = crate::settings::manage::describe(
                    &self.settings,
                    &draft.composer.settings,
                    false,
                );
                // The mentionable skill names the UI highlights before the
                // session opens: discovered for this project, as the model
                // would resolve them.
                let skills = crate::capabilities::Capabilities::open(
                    &self.rt.limits.config.snapshot(),
                    std::path::Path::new(&project),
                    0,
                    self.home.join("run").join("draft-skills.json"),
                    self.rt.mcp.clone(),
                    None,
                )
                .map(|cap| json!(cap.mentionable_skill_names()))
                .unwrap_or_else(|_| json!([]));
                Ok(Some(
                    json!({"draft": draft, "settings": settings, "skills": skills}),
                ))
            }
            Command::DraftCheck { draft, .. } => {
                let root = panic::lock(&self.rt.db).jsonl.root().to_path_buf();
                let signal = crate::store::drafts::Drafts::new(&root)
                    .read_signal(std::path::Path::new(&draft.project))?;
                Ok(Some(json!({
                    "generation": signal.generation,
                    "revision": signal.revision,
                    "session": signal.session,
                })))
            }
            Command::DraftSave {
                draft,
                base,
                composer,
                ..
            } => {
                let root = panic::lock(&self.rt.db).jsonl.root().to_path_buf();
                let saved =
                    crate::store::drafts::Drafts::new(&root).save(&draft, base, *composer)?;
                Ok(Some(json!({"draft": saved})))
            }
            Command::DraftSettings {
                draft,
                key,
                value,
                provider,
                custom,
                ..
            } => {
                draft.validate()?;
                let mut settings = if let Some(key) = key {
                    self.set_settings(
                        None,
                        Some(draft.composer.settings.clone()),
                        &key,
                        &value,
                        provider.as_deref().map(|provider| (provider, custom)),
                    )?
                    .unwrap_or(Value::Null)
                } else {
                    crate::settings::manage::describe(
                        &self.settings,
                        &draft.composer.settings,
                        false,
                    )
                };
                settings["classifier_status"] = crate::perm::classifier::status(
                    &self.rt,
                    &draft.project,
                    Mode::parse(&draft.composer.mode).unwrap_or_default(),
                )?;
                Ok(Some(settings))
            }
            Command::DraftPromote { draft, .. } | Command::DraftShellPromote { draft, .. } => {
                draft.validate()?;
                if manual_shell {
                    crate::session::manual_shell::validate(&draft.composer.text)?;
                    if !draft.composer.attachments.is_empty() {
                        return Err(Error::invalid(
                            "Remove attachments before submitting a manual shell command.",
                        ));
                    }
                }
                let submission = format!("{}:{}", draft.token, draft.generation);
                let saved = {
                    use rusqlite::OptionalExtension;
                    let db = panic::lock(&self.rt.db);
                    db.conn()
                        .query_row(
                            "SELECT journal FROM promotions WHERE token=?1",
                            rusqlite::params![submission],
                            |row| row.get::<_, String>(0),
                        )
                        .optional()?
                };
                if let Some(saved) = saved {
                    let promotion: crate::store::promotion::Promotion =
                        serde_json::from_str(&saved)?;
                    let committed = panic::lock(&self.rt.db).promote_as(
                        &draft,
                        promotion.message.media,
                        manual_shell,
                    )?;
                    return Ok(Some(
                        json!({"session": committed.meta.id, "promotion": committed.token}),
                    ));
                }
                let project = crate::platform::canonical(std::path::Path::new(&draft.project))?;
                if project.to_string_lossy() != draft.project
                    || crate::perm::Mode::parse(&draft.composer.mode).is_none()
                {
                    return Err(Error::invalid("Draft project or mode is invalid."));
                }
                if draft.composer.text.trim().is_empty() && draft.composer.attachments.is_empty() {
                    return Err(Error::invalid("prompt text is empty"));
                }
                let held = panic::lock(&self.settings);
                if held.providers.list.is_empty() && self.rt.provider.name() != "live" {
                    // Scripted fixtures do not need a configured remote model.
                } else if draft.composer.settings.model.is_empty()
                    || !held
                        .providers
                        .get(&draft.composer.settings.provider)
                        .is_some_and(|provider| {
                            provider.models.is_empty()
                                || provider.model(&draft.composer.settings.model).is_some()
                        })
                {
                    return Err(Error::invalid("Select a configured model before sending."));
                }
                drop(held);
                let media = draft
                    .composer
                    .attachments
                    .iter()
                    .map(|path| crate::media::Attachment::at(std::path::Path::new(path)))
                    .collect::<Result<Vec<_>>>()?;
                let committed = panic::lock(&self.rt.db).promote_as(&draft, media, manual_shell)?;
                Ok(Some(
                    json!({"session": committed.meta.id, "promotion": committed.token}),
                ))
            }
            Command::ComposerGet { session, .. } => {
                let state = self.resume(session)?;
                let db = panic::lock(&self.rt.db);
                let mut composer = db.jsonl.composer(session)?.unwrap_or_else(|| {
                    crate::store::composer::Composer {
                        settings: state.state.settings(),
                        mode: state.state.mode().as_str().into(),
                        ..Default::default()
                    }
                });
                if composer.restore(std::path::Path::new(&state.state.project)) {
                    composer.revision = composer
                        .revision
                        .checked_add(1)
                        .ok_or_else(|| Error::Internal("Composer revision exhausted".into()))?;
                    db.jsonl.write_composer(session, &composer)?;
                }
                self.emit(Event::Composer {
                    session,
                    request: 0,
                    composer: Box::new(composer.clone()),
                });
                Ok(Some(json!({"composer": composer})))
            }
            Command::ComposerEdit {
                id,
                session,
                base,
                changes,
                branch,
            } => {
                let state = self.resume(session)?;
                let db = panic::lock(&self.rt.db);
                if let Some(ref expected) = branch {
                    let actual = db
                        .jsonl
                        .read_meta(session)?
                        .and_then(|m| m.active_branch)
                        .unwrap_or_else(|| "main".into());
                    if *expected != actual {
                        let composer = db.jsonl.composer(session)?.unwrap_or_else(|| {
                            crate::store::composer::Composer {
                                settings: state.state.settings(),
                                mode: state.state.mode().as_str().into(),
                                ..Default::default()
                            }
                        });
                        return Ok(Some(json!({
                            "applied": false,
                            "branch": actual,
                            "composer": composer
                        })));
                    }
                }
                let composer = db.jsonl.composer(session)?.unwrap_or_else(|| {
                    crate::store::composer::Composer {
                        settings: state.state.settings(),
                        mode: state.state.mode().as_str().into(),
                        ..Default::default()
                    }
                });
                let client = (id >> 32).to_string();
                if composer
                    .operations
                    .get(&client)
                    .is_some_and(|accepted| *accepted >= id)
                {
                    return Ok(Some(json!({"applied": true, "composer": composer})));
                }
                if base != composer.revision {
                    return Ok(Some(json!({"applied": false, "composer": composer})));
                }
                let mut next =
                    composer.edit(base, &changes, std::path::Path::new(&state.state.project))?;
                next.operations.insert(client, id);
                db.jsonl.write_composer(session, &next)?;
                self.emit(Event::Composer {
                    session,
                    request: id,
                    composer: Box::new(next.clone()),
                });
                Ok(Some(json!({"applied": true, "composer": next})))
            }
            Command::PromptCommitted { session, token, .. } => {
                let db = panic::lock(&self.rt.db);
                let (journal, started): (String, bool) = db.conn().query_row("SELECT journal,started FROM promotions WHERE token=?1 AND session_id=?2 AND complete=1", rusqlite::params![token, session], |row| Ok((row.get(0)?, row.get(1)?)))?;
                let promotion: crate::store::promotion::Promotion = serde_json::from_str(&journal)?;
                let already_started = started
                    || db.max_turn(session)? > 1
                    || db.count_assistant_messages(session)? > 0;
                drop(db);
                let state = self.resume(session)?;
                if already_started || state.state.is_busy() {
                    return Ok(None);
                }
                let busy = state
                    .state
                    .begin_guarded()
                    .ok_or_else(|| Error::invalid("this session is already running a turn"))?;
                let state = state.state;
                {
                    // Marked started and announced in one hold of the database:
                    // a view finds the turn before both or after both.
                    let db = panic::lock(&self.rt.db);
                    if db.conn().execute(
                        "UPDATE promotions SET started=1 WHERE token=?1 AND started=0",
                        rusqlite::params![token],
                    )? == 0
                    {
                        return Ok(None);
                    }
                }
                // Injected after the started gate: a crash here loses the skill
                // context for this one turn but never duplicates it on retry.
                if !promotion.message.manual_shell {
                    turn::inject_skill_mentions(
                        &self.rt,
                        &state,
                        &promotion.message.content,
                        promotion.message.turn,
                    );
                }
                {
                    let db = panic::lock(&self.rt.db);
                    turn::announce_committed(&self.rt, &db, &state, &promotion.message);
                }
                let rt = self.rt.clone();
                let committed = promotion.message.turn;
                let handle = std::thread::spawn(move || {
                    let _busy = busy;
                    if promotion.message.manual_shell {
                        let _ = turn::run_manual_shell(
                            &rt,
                            &state,
                            &promotion.message.content,
                            committed,
                        );
                    } else {
                        let _ = turn::run(
                            &rt,
                            &state,
                            &promotion.message.content,
                            promotion.message.media,
                            Some(committed),
                        );
                    }
                });
                self.running.insert(session, handle);
                Ok(None)
            }
            Command::McpInputReply {
                session,
                req,
                reply,
                ..
            } => {
                let state = self.resume(session)?.state;
                if !state.capabilities.input.broker.reply(&req, reply) {
                    return Err(Error::invalid(
                        "MCP input reply does not match the pending form",
                    ));
                }
                Ok(None)
            }
            Command::CapabilityManage { .. } => unreachable!("handled asynchronously"),
            Command::SessionOpen { project, fresh, .. } => {
                let s = self.open_with(&project, fresh)?;
                self.announce_session(&s);
                let (title, created_at, active_seconds) = {
                    let db = panic::lock(&self.rt.db);
                    let row = db.get_session(s.id())?;
                    (row.title, row.created_at, row.active_seconds)
                };
                // `/new` starts a session, and a session's permission card
                // reads the classifier's answer about *this* session. Without
                // it here the composer kept showing the previous session's
                // status until something else refreshed it — a stale word on
                // screen, not a wrong decision.
                let classifier_status =
                    crate::perm::classifier::session_status(&self.rt, &s.state).ok();
                let settings =
                    crate::settings::manage::describe(&self.settings, &s.state.settings(), true);
                Ok(Some(json!({
                    "session": s.id(),
                    "version": crate::VERSION,
                    "protocol": crate::proto::PROTOCOL,
                    "mode": s.state.mode().as_str(),
                    "title": title,
                    "created_at": created_at,
                    "steps": 0,
                    "turns": 0,
                    "active_seconds": active_seconds,
                    "classifier_status": classifier_status,
                    "settings": settings,
                })))
            }

            Command::SessionList { project, .. } => {
                let path = panic::lock(&self.rt.db)
                    .jsonl
                    .root()
                    .join("run")
                    .join("SessionLifecycle.lock");
                let _lifecycle = crate::lock::exclusive(&path, crate::lock::Wait::Yes)?;
                let db = panic::lock(&self.rt.db);
                let active_ids: Vec<i64> = self.sessions.keys().copied().collect();
                db.prune_empty_sessions_except(&active_ids)?;
                let list = db.list_sessions(project.as_deref(), i64::MAX)?;
                let (drafts, list): (Vec<_>, Vec<_>) = list
                    .into_iter()
                    .partition(|row| !db.has_any_message(row.id));
                let sessions_json: Vec<Value> = list
                    .into_iter()
                    .map(|row| {
                        let branches = db.jsonl.list_branches_summary(row.id).unwrap_or_default();
                        let active_branch = branches
                            .iter()
                            .find(|b| b.active)
                            .map(|b| b.branch_id.clone())
                            .unwrap_or_else(|| "main".into());
                        let mut v = serde_json::to_value(&row).unwrap_or(Value::Null);
                        v["active_branch"] = json!(active_branch);
                        v["branch_count"] = json!(branches.len().max(1));
                        v["branches"] = serde_json::to_value(&branches).unwrap_or(Value::Null);
                        v
                    })
                    .collect();
                Ok(Some(json!({ "sessions": sessions_json, "drafts": drafts })))
            }

            Command::SessionCompact { session, .. } => {
                let s = self.resume(session)?;
                // Busy: try running parallel compaction without interrupting active tools;
                // fall back to queuing at the next request/idle boundary.
                let Some(guard) = s.state.compact_or_begin() else {
                    let started_parallel = crate::session::compact::start_parallel_while_busy(
                        &self.rt,
                        &s.state,
                        &s.state.settings(),
                    );
                    return Ok(Some(json!({
                        "status": if started_parallel { "parallel" } else { "queued" },
                        "session": session,
                    })));
                };
                self.reap(&[]);
                let rt = self.rt.clone();
                let state = s.state.clone();
                let handle = std::thread::spawn(move || {
                    let mut guard = Some(guard);
                    let result = panic::catch("manual compaction", || {
                        let settings = state.settings();
                        crate::session::compact::compact_then_release(
                            &rt,
                            &state,
                            &settings,
                            || drop(guard.take()),
                        )
                    })
                    .and_then(|r| r);
                    drop(guard);
                    use crate::session::log;
                    match result {
                        // The compaction itself reports what it did (`compacted`).
                        Ok(true) => {}
                        Ok(false) => log::info(
                            &rt,
                            session,
                            "compact",
                            "compact_skipped",
                            "Nothing to compact: no older complete part of the history can be summarised safely.",
                        ),
                        Err(e) => {
                            let is_user_cancel = matches!(e, Error::Cancelled)
                                && state.cancel_reason() == "the stop key";
                            let msg = format!("Could not compact history: {e}");
                            let raw = e.raw_log_payload();
                            log::record(
                                &rt,
                                session,
                                crate::proto::LogLevel::Warn,
                                "compact",
                                "compact_failed",
                                msg.clone(),
                                (!raw.trim().is_empty()).then(|| json!({ "raw": raw })),
                            );
                            if !is_user_cancel {
                                let _ = rt.events.send(Event::Error {
                                    session: Some(session),
                                    code: "compact_failed".into(),
                                    message: msg,
                                });
                            }
                        }
                    }
                });
                self.running.insert(session, handle);
                Ok(Some(json!({ "status": "started", "session": session })))
            }

            Command::SessionClients { session, .. } => {
                Ok(Some(json!({ "count": 1, "session": session })))
            }

            // What a frontend coming back means for the session's work is the
            // session host's to decide (`Cli/src/host.rs`); the engine only
            // acknowledges it, so the frontend knows it was heard.
            Command::SessionReturning { .. } => Ok(None),

            Command::SessionResume {
                session,
                ref project,
                ref branch,
                ..
            } => {
                let prices = panic::lock(&self.settings).prices();
                let requested_branch = branch.clone();
                let will_switch_branch = {
                    let db = panic::lock(&self.rt.db);
                    let prev = db
                        .jsonl
                        .read_meta(session)?
                        .and_then(|m| m.active_branch)
                        .unwrap_or_else(|| "main".into());
                    requested_branch.as_ref().is_some_and(|b| prev != *b)
                };
                if will_switch_branch {
                    if let Some(existing) = self.sessions.get(&session) {
                        existing.state.sub_agents.stop_all();
                        if existing.state.is_busy() {
                            existing
                                .state
                                .request_cancel_because("switching session branch");
                            if let Some(handle) = self.running.remove(&session) {
                                let _ = handle.join();
                            }
                        }
                    }
                    self.sessions.remove(&session);
                    self.rt.events.reset_session(session);
                }
                let (
                    usage,
                    title,
                    created_at,
                    steps,
                    turns,
                    active_seconds,
                    session_project,
                    active_branch,
                    switched_branch,
                    branch_composer,
                ) = {
                    let db = panic::lock(&self.rt.db);
                    let row = db.get_session(session)?;
                    if let Some(expected) = project {
                        let canon_expected =
                            crate::platform::canonical(std::path::Path::new(expected))
                                .map(|p| p.to_string_lossy().to_string())
                                .unwrap_or_else(|_| expected.clone());
                        let canon_session =
                            crate::platform::canonical(std::path::Path::new(&row.project))
                                .map(|p| p.to_string_lossy().to_string())
                                .unwrap_or_else(|_| row.project.clone());
                        if canon_expected != canon_session {
                            return Err(Error::invalid(format!(
                                "Cannot resume session #{session}: it belongs to project '{}', but current project is '{expected}'. A session can only be resumed within its own project workspace.",
                                row.project
                            )));
                        }
                    }
                    let switched_branch = if let Some(ref b) = requested_branch {
                        let prev = db
                            .jsonl
                            .read_meta(session)?
                            .and_then(|m| m.active_branch)
                            .unwrap_or_else(|| "main".into());
                        db.activate_branch(session, b.as_str())?;
                        prev != *b
                    } else {
                        false
                    };
                    let meta_branch = db
                        .jsonl
                        .read_meta(session)?
                        .and_then(|m| m.active_branch)
                        .unwrap_or_else(|| "main".into());
                    let branch_composer = switched_branch
                        .then(|| db.jsonl.composer(session).ok().flatten())
                        .flatten();
                    let row = if switched_branch {
                        db.get_session(session)?
                    } else {
                        row
                    };
                    let usage = db.session_usage(session, &prices).ok();
                    let toolcalls = db.count_toolcalls(session).unwrap_or(0);
                    let assistants = db.count_assistant_messages(session).unwrap_or(0);
                    let turns = db.max_turn(session).unwrap_or(0);
                    (
                        usage,
                        row.title,
                        row.created_at,
                        toolcalls + assistants,
                        turns,
                        row.active_seconds,
                        row.project,
                        meta_branch,
                        switched_branch,
                        branch_composer,
                    )
                };
                let _ = session_project;
                if switched_branch
                    && self
                        .sessions
                        .get(&session)
                        .is_some_and(|s| !s.state.is_busy())
                {
                    self.sessions.remove(&session);
                }

                let s = self.resume(session)?;
                s.state.background.resume();
                if self.background_settled {
                    s.state.background.settle_unreported();
                }
                // What ended while no window watched is told now.
                s.state.background.deliver_pending();
                self.announce_session(&s);
                let classifier_status =
                    crate::perm::classifier::session_status(&self.rt, &s.state).ok();
                if switched_branch {
                    s.state.checkpoints.clear_tallies(session);
                    crate::session::log::info(
                        &self.rt,
                        session,
                        "branch",
                        "branch_switched",
                        format!("Switched session to branch {active_branch}."),
                    );
                    let _ = self.rt.events.send(Event::SessionBranchChanged {
                        session,
                        branch: active_branch.clone(),
                        label: None,
                        active_branch: Some(active_branch.clone()),
                    });
                    if let Some(comp) = branch_composer {
                        self.emit(Event::Composer {
                            session,
                            request: 0,
                            composer: Box::new(comp),
                        });
                    }
                }
                let file_changes = if switched_branch {
                    s.state.files.force_refresh(&self.rt, &s.state)?
                } else {
                    s.state.files.refresh(&self.rt, &s.state)?
                };
                let settings =
                    crate::settings::manage::describe(&self.settings, &s.state.settings(), true);
                Ok(Some(json!({
                    "session": s.id(),
                    "branch": active_branch,
                    "version": crate::VERSION,
                    "protocol": crate::proto::PROTOCOL,
                    "mode": s.state.mode().as_str(),
                    "title": title,
                    "created_at": created_at,
                    "steps": steps,
                    "turns": turns,
                    "usage": usage,
                    "active_seconds": active_seconds,
                    "classifier_status": classifier_status,
                    "file_changes": file_changes,
                    "settings": settings,
                })))
            }

            Command::SessionBranches { session, .. } => {
                let db = panic::lock(&self.rt.db);
                let branches = db.list_branches(session)?;
                Ok(Some(json!({ "session": session, "branches": branches })))
            }

            Command::SessionBranchRename {
                session,
                branch,
                label,
                ..
            } => {
                let (clean_label, active_branch, branches) = {
                    let db = panic::lock(&self.rt.db);
                    db.rename_branch(session, &branch, &label)?;
                    let branches = db.list_branches(session)?;
                    let clean_label = branches
                        .iter()
                        .find(|b| b.branch_id == branch)
                        .map(|b| b.label.clone())
                        .unwrap_or_else(|| crate::store::sessions::title_of(&label));
                    let active_branch = branches
                        .iter()
                        .find(|b| b.active)
                        .map(|b| b.branch_id.clone())
                        .unwrap_or_else(|| "main".into());
                    (clean_label, active_branch, branches)
                };
                let _ = self.rt.events.send(Event::SessionBranchChanged {
                    session,
                    branch: branch.clone(),
                    label: Some(clean_label.clone()),
                    active_branch: Some(active_branch.clone()),
                });
                Ok(Some(json!({
                    "renamed": true,
                    "session": session,
                    "branch": branch,
                    "label": clean_label,
                    "active_branch": active_branch,
                    "branches": branches,
                })))
            }

            Command::SessionRewindPreview { session, .. } => {
                let db = panic::lock(&self.rt.db);
                let preview = db.rewind_preview(session)?;
                Ok(Some(serde_json::to_value(preview)?))
            }

            Command::SessionRewind {
                session,
                turn,
                branch,
                ..
            } => {
                if let Some(ref expected) = branch {
                    self.ensure_active_branch(session, expected)?;
                }
                let s = self.resume(session)?;
                s.state.sub_agents.stop_all();
                if s.state.is_busy() {
                    s.state.request_cancel_because("session rewind");
                    if let Some(handle) = self.running.remove(&session) {
                        let _ = handle.join();
                    }
                }
                let _busy = s.state.begin_guarded().ok_or_else(|| {
                    Error::invalid("Wait for the active turn to stop before rewinding")
                })?;
                let (branch_id, cutoff_turn, restored_tasks) = {
                    let db = panic::lock(&self.rt.db);
                    db.create_safe_branch_and_rewind(session, turn)?
                };
                let (active_branch, rewound_composer) = {
                    let db = panic::lock(&self.rt.db);
                    let active = db
                        .jsonl
                        .read_meta(session)?
                        .and_then(|m| m.active_branch)
                        .unwrap_or_else(|| "main".into());
                    let comp = db.jsonl.composer(session)?;
                    (active, comp)
                };
                let restored_files = {
                    let jail = s.state.jail();
                    s.state.checkpoints.rewind_to_turn(
                        session,
                        cutoff_turn,
                        &jail,
                        &s.state.memory,
                    )?
                };
                crate::session::log::info(
                    &self.rt,
                    session,
                    "rewind",
                    "rewound",
                    format!(
                        "Rewound session to turn {turn} (archived branch {branch_id}, restored {} file(s)).",
                        restored_files.len()
                    ),
                );
                let _ = self.rt.events.send(Event::SessionRewound {
                    session,
                    turn,
                    branch_id: branch_id.clone(),
                });
                if let Some(comp) = rewound_composer {
                    self.emit(Event::Composer {
                        session,
                        request: 0,
                        composer: Box::new(comp),
                    });
                }
                let file_changes = s.state.files.force_refresh(&self.rt, &s.state)?;
                let _ = self.rt.events.send(Event::Tasks {
                    session,
                    tasks: restored_tasks,
                });
                Ok(Some(json!({
                    "session": session,
                    "turn": turn,
                    "branch_id": branch_id,
                    "active_branch": active_branch,
                    "restored_files": restored_files,
                    "file_changes": file_changes,
                })))
            }

            Command::SessionHistory { session, .. } => {
                let db = panic::lock(&self.rt.db);
                Ok(Some(json!({ "messages": db.history(session)? })))
            }

            Command::SessionLogs { session, limit, .. } => {
                let db = panic::lock(&self.rt.db);
                Ok(Some(json!({
                    "entries": db.jsonl.read_logs(session, limit)?
                })))
            }

            Command::SessionContext { session, .. } => {
                let s = self.resume(session)?;
                let (rows, compaction) = {
                    let db = panic::lock(&self.rt.db);
                    (db.history_shared(session)?, db.compaction(session)?)
                };
                let injected: Vec<Value> = rows
                    .iter()
                    .filter(|m| m.role == crate::store::sessions::Role::Context)
                    .map(|m| {
                        json!({
                            "id": m.id,
                            "turn": m.turn,
                            "at": m.created_at,
                            "kind": m.context.as_ref().map(|c| c.kind),
                            "name": m.context.as_ref().and_then(|c| c.name.clone()),
                            "text": m.content,
                        })
                    })
                    .collect();
                let values =
                    crate::session::status::current(&self.rt, &s.state, &s.state.settings());
                Ok(Some(json!({
                    "system": crate::session::prompt::SYSTEM,
                    "tools": s.state.registry.declared().list,
                    "context": injected,
                    "summary": compaction.as_ref().map(|c| c.summary.clone()),
                    "summary_context": compaction.as_ref().map(|c| c.context.clone()),
                    "status": values.iter().map(|(name, value)| json!({"name": name, "value": value})).collect::<Vec<_>>(),
                })))
            }

            Command::SessionTasks { session, .. } => {
                let db = panic::lock(&self.rt.db);
                Ok(Some(json!({ "tasks": db.tasks(session)? })))
            }

            Command::SessionShells { session, .. } => {
                let s = self.resume(session)?;
                if self.background_settled {
                    s.state.background.settle_unreported();
                }
                let (running, shells) = s.state.background.shells_detail();
                Ok(Some(json!({
                    "running": running,
                    "shells": shells,
                })))
            }

            Command::SessionSubAgents { session, .. } => {
                let s = self.resume(session)?;
                let (active, agents) = s.state.sub_agents.snapshot();
                Ok(Some(json!({ "active": active, "agents": agents })))
            }

            Command::SessionSubAgentLogs {
                session,
                sub_agent_id,
                limit,
                ..
            } => {
                let s = self.resume(session)?;
                let entries = s.state.sub_agents.read_logs(&sub_agent_id, limit)?;
                Ok(Some(json!({ "entries": entries })))
            }

            Command::SessionSubAgentShells {
                session,
                sub_agent_id,
                ..
            } => {
                let s = self.resume(session)?;
                let (running, shells) = s.state.sub_agents.shells_detail(&sub_agent_id)?;
                Ok(Some(json!({ "running": running, "shells": shells })))
            }

            Command::SessionSubAgentContext {
                session,
                sub_agent_id,
                ..
            } => {
                let s = self.resume(session)?;
                let ctx = s.state.sub_agents.build_context(&s.state, &sub_agent_id)?;
                Ok(Some(ctx))
            }

            Command::SessionSubAgentView { .. } => {
                unreachable!("answered in the stream by `handle`")
            }

            Command::SessionRename { session, title, .. } => {
                let db = panic::lock(&self.rt.db);
                if !db.rename_session(session, &title)? {
                    return Err(Error::NotFound(format!("session {session}")));
                }
                Ok(Some(json!({ "renamed": true })))
            }

            // How long a session has been active is the engine's to count: it is
            // the only one that knows when a turn ran. A window used to keep
            // its own clock from the moment it opened and write it here, and
            // two windows on one session disagreed with each other and with the
            // truth. Still answered, so an older window is not left waiting.
            Command::SessionTouch { .. } => Ok(Some(json!({ "touched": false }))),

            Command::SessionToolcalls { session, limit, .. } => {
                let limit = limit
                    .unwrap_or(self.rt.limits.config.number("storage.session_limit") as usize)
                    .clamp(1, 10000);
                let db = panic::lock(&self.rt.db);
                Ok(Some(json!({
                    "toolcalls": db.toolcalls(session, limit)?,
                    "total": db.count_toolcalls(session)?
                })))
            }

            // One admission for every message, decided under the lock the
            // work in progress lets go by: it begins a turn, or waits for that
            // work. A frontend never chooses by what it believes about the
            // session — a window that had seen the turn's `Done` while the
            // turn had not let go yet was refused "already running a turn",
            // and put the message back into the composer though nothing was
            // wrong with it.
            Command::Prompt {
                session,
                text,
                attach,
                ..
            } => self.submit_frontend(session, text, attach, None, None),
            Command::PromptSteer {
                session,
                text,
                attach,
                branch,
                ..
            } => self.submit_frontend(session, text, attach, None, branch),
            Command::ShellSubmit {
                session,
                text,
                submission,
                branch,
                ..
            } => self.submit_frontend(session, text, Vec::new(), Some(submission), branch),

            Command::Cancel { session, call, .. } => {
                let s = self.session(session)?;
                let stopped = match call {
                    None => {
                        s.state.request_cancel();
                        "turn"
                    }
                    Some(id) if s.state.cancel_call(&id) => "call",
                    // The call finished a moment before the command arrived.
                    // Not an error: a frontend cannot be asked to win that race.
                    Some(_) => "nothing",
                };
                Ok(Some(json!({ "stopped": stopped })))
            }

            Command::QuestionsReply {
                session,
                req,
                reply,
                ..
            } => {
                let s = self.session(session)?;
                if s.state.questions.reply(&req, reply) {
                    Ok(None)
                } else {
                    Err(Error::invalid(
                        "Invalid, duplicate, or expired question reply",
                    ))
                }
            }

            Command::PermissionReply { req, decision, .. } => {
                if self.broker.reply(&req, decision) {
                    Ok(None)
                } else {
                    // A late answer to a question nobody is waiting for. Worth
                    // saying, not worth failing anything over.
                    Err(Error::NotFound(format!("permission request {req}")))
                }
            }

            Command::StorageList { .. } => Ok(Some(
                json!({ "folders": crate::store::storage::list(&self.home) }),
            )),

            Command::StoragePrune { folders, .. } => {
                // A session this engine holds open is kept by its lease, the
                // same as one held by any other process.
                let vault = panic::lock(&self.rt.settings).home.clone();
                let pruned = crate::store::storage::prune(&self.rt.db, &vault, &folders)?;
                panic::lock(&self.rt.settings).reload_secrets();
                Ok(Some(serde_json::to_value(pruned)?))
            }

            Command::SessionDelete { session, .. } => {
                let s = self.resume(session)?;
                // Held to the end: nothing may start in a session being
                // deleted, and its background work ends with it.
                let _busy = s
                    .state
                    .begin_guarded()
                    .ok_or_else(|| Error::invalid("cannot delete a session while it is running"))?;
                s.state.files.stop();
                s.state.background.stop_all();
                s.state.sub_agents.stop_all();
                let project = s.state.project.clone();
                let removed = {
                    let db = panic::lock(&self.rt.db);
                    db.delete_session(session)?
                };
                // The manifests are gone with the row, so anything they held is
                // now unreferenced — unless a sibling session of the same project
                // still names it.
                let swept = s.state.checkpoints.collect(&project)?;
                s.state.remove_scratch()?;
                // Its lease, its host's lock, socket, key and log go with it.
                let root = panic::lock(&self.rt.db).jsonl.root().to_path_buf();
                crate::store::run_files::forget(&root, session);
                self.sessions.remove(&session);
                self.running.remove(&session);
                Ok(Some(json!({
                    "deleted": removed,
                    "blobs_freed": swept.blobs,
                    "bytes_freed": swept.bytes
                })))
            }

            Command::CheckpointPrune { session, keep, .. } => {
                let s = self.session(session)?;
                if s.state.is_busy() {
                    return Err(Error::invalid("cannot prune while a turn is running"));
                }
                // Undo history has no limit of its own (owner, 2026-10-11):
                // only a `keep` the caller names trims it; without one, this
                // frees what no snapshot names any more and nothing else.
                let p = match keep {
                    Some(keep) => s.state.checkpoints.prune(session, &s.state.project, keep)?,
                    None => {
                        let swept = s.state.checkpoints.collect(&s.state.project)?;
                        crate::checkpoint::Pruned {
                            manifests: 0,
                            blobs: swept.blobs,
                            bytes: swept.bytes,
                        }
                    }
                };
                Ok(Some(json!({
                    "manifests_removed": p.manifests,
                    "blobs_freed": p.blobs,
                    "bytes_freed": p.bytes
                })))
            }

            Command::SessionMode { session, mode, .. } => {
                let s = self.session(session)?;
                // Live, not gated on `busy`: `set_mode` rebuilds the sandbox at
                // once, under the same lock a running turn builds it with, and
                // every permission gate asks the sandbox, so the next tool call
                // — and nothing before it — runs under the new mode. The old refusal made the composer's mode switcher lie
                // mid-turn, which is the one moment a user most wants to tighten
                // or open access for what the agent is doing right now.
                let mode = Mode::parse(&mode)
                    .ok_or_else(|| Error::invalid("mode must be ask, auto or full"))?;
                let prev_mode = s.state.mode();
                s.state.set_mode(mode)?;
                if prev_mode != mode {
                    crate::session::log::info(
                        &self.rt,
                        session,
                        "mode",
                        "mode_changed",
                        format!(
                            "Permission mode changed: {} -> {}.",
                            prev_mode.as_str(),
                            mode.as_str()
                        ),
                    );
                }
                {
                    let db = panic::lock(&self.rt.db);
                    let mut composer = db.jsonl.composer(session)?.unwrap_or_else(|| {
                        crate::store::composer::Composer {
                            settings: s.state.settings(),
                            ..Default::default()
                        }
                    });
                    composer.mode = mode.as_str().into();
                    composer.revision = composer
                        .revision
                        .checked_add(1)
                        .ok_or_else(|| Error::Internal("Composer revision exhausted".into()))?;
                    db.jsonl.write_composer(session, &composer)?;
                    self.emit(Event::Composer {
                        session,
                        request: 0,
                        composer: Box::new(composer),
                    });
                }
                self.announce_session(&s);
                let classifier_status =
                    crate::perm::classifier::session_status(&self.rt, &s.state).ok();
                Ok(Some(
                    json!({ "mode": mode.as_str(), "classifier_status": classifier_status }),
                ))
            }

            Command::PermissionList { session, .. } => {
                let s = self.session(session)?;
                let db = panic::lock(&self.rt.db);
                let grants: Vec<Value> = db
                    .grants(&s.state.project)?
                    .into_iter()
                    .map(|g| json!({ "tool": g.tool, "pattern": g.pattern, "granted_at": g.created_at }))
                    .collect();
                Ok(Some(json!({ "grants": grants })))
            }

            Command::PermissionRevoke {
                session,
                tool,
                pattern,
                ..
            } => {
                let s = self.session(session)?;
                let project = s.state.project.clone();
                let db = panic::lock(&self.rt.db);
                let removed = match (tool, pattern) {
                    (Some(t), Some(p)) => db.revoke(&project, &t, &p)? as usize,
                    (Some(t), None) => db.revoke_tool(&project, &t)?,
                    (None, _) => db.revoke_all(&project)?,
                };
                Ok(Some(json!({ "revoked": removed })))
            }

            Command::ToolInvoke {
                session,
                name,
                args,
                ..
            } => {
                self.rt.limits.config.reload_if_changed()?;
                let s = self.session(session)?;
                let busy = s
                    .state
                    .begin_guarded()
                    .ok_or_else(|| Error::invalid("this session is already running a turn"))?;
                self.reap(&[]);
                let rt = self.rt.clone();
                let state = Arc::clone(&s.state);
                let handle = std::thread::spawn(move || {
                    let _busy = busy;
                    run_tool_directly(&rt, &state, &name, &args);
                });
                self.running.insert(session, handle);
                Ok(None)
            }

            Command::ToolInput { session, data, .. } => {
                let s = self.session(session)?;
                let delivered = s.state.write_input(data.as_bytes())?;
                Ok(Some(json!({ "delivered": delivered })))
            }

            Command::ToolResize {
                session,
                rows,
                cols,
                ..
            } => {
                let s = self.session(session)?;
                let applied = s.state.resize_terminal(rows, cols)?;
                Ok(Some(json!({ "applied": applied })))
            }

            Command::ToolList { .. } => Ok(Some(json!({ "tools": self.rt.registry.listing() }))),

            Command::CheckpointFiles { session, .. } => {
                let s = self.session(session)?;
                let files = s
                    .state
                    .checkpoints
                    .session_changes(session, &s.state.jail())?;
                Ok(Some(json!({ "files": files })))
            }

            Command::CheckpointDiff { session, file, .. } => {
                let s = self.session(session)?;
                let diff = s
                    .state
                    .checkpoints
                    .file_diff(session, &file, &s.state.jail())?;
                Ok(Some(json!({ "file": file, "diff": diff })))
            }

            Command::CheckpointRestore { session, file, .. } => {
                self.put_back(session, &file, false)
            }

            Command::CheckpointRedos { session, .. } => {
                let s = self.session(session)?;
                let files = s.state.checkpoints.redo_changes(session, &s.state.jail())?;
                Ok(Some(json!({ "files": files })))
            }

            Command::CheckpointRedoDiff { session, file, .. } => {
                let s = self.session(session)?;
                let diff = s
                    .state
                    .checkpoints
                    .redo_diff(session, &file, &s.state.jail())?;
                Ok(Some(json!({ "file": file, "diff": diff })))
            }

            Command::CheckpointRedo { session, file, .. } => self.put_back(session, &file, true),

            Command::ProviderList { .. } => {
                panic::lock(&self.settings).reload_providers();
                panic::lock(&self.settings).reload_secrets();
                Ok(Some(crate::settings::manage::list(&self.settings)))
            }

            Command::ProviderDryRun { name, model, .. } => Ok(Some(
                crate::settings::manage::dryrun(&self.settings, &name, model.as_deref())?,
            )),
            Command::ProviderKeys { name, .. } => {
                Ok(Some(crate::settings::manage::keys(&self.settings, &name)?))
            }
            Command::ProviderConfigureModel {
                ref provider,
                ref model,
                ..
            } => {
                let mut out = crate::settings::manage::configure_model(
                    &self.settings,
                    provider,
                    (**model).clone(),
                )?;
                out["registry"] = crate::settings::manage::list(&self.settings);
                // Never hold the registry mutex across describe(): it reads the
                // same mutex. A recursive lock here also blocks Cancel and resume.
                let config = panic::lock(&self.settings).providers.get(provider).cloned();
                // The model as the provider settled it, not as the screen sent it.
                let api = config.as_ref().map_or("", |c| c.api_kind());
                let model = config
                    .as_ref()
                    .and_then(|c| c.model(&model.id))
                    .cloned()
                    .unwrap_or_else(|| (**model).clone());
                let mut active_updated: Option<ModelSettings> = None;
                for session in self.sessions.values() {
                    let prev = session.state.settings();
                    if prev.provider == *provider && prev.model == model.id {
                        let updated =
                            self.apply_alt_c_to_settings(prev, config.as_ref(), &model, api);
                        let updated_json = serde_json::to_string(&updated)?;
                        {
                            let db = panic::lock(&self.rt.db);
                            db.set_model_settings_json(provider, &model.id, &updated_json)?;
                            db.set_settings_json(session.id(), &updated_json)?;
                            session.state.set_settings(updated.clone());
                        }
                        active_updated = Some(updated.clone());
                        let desc =
                            crate::settings::manage::describe(&self.settings, &updated, false);
                        let _ = self.rt.events.send(crate::proto::Event::Settings {
                            session: session.id(),
                            settings: desc,
                        });
                    }
                }
                if let Some(updated) = active_updated {
                    let updated_json = serde_json::to_string(&updated)?;
                    panic::lock(&self.rt.db).set_global_settings_json(&updated_json)?;
                } else {
                    let existing_global = {
                        let db = panic::lock(&self.rt.db);
                        db.get_global_settings_json()?
                            .and_then(|j| serde_json::from_str::<ModelSettings>(&j).ok())
                    };
                    let matches_global = existing_global
                        .as_ref()
                        .is_some_and(|g| g.provider == *provider && g.model == model.id);
                    let existing_saved = {
                        let db = panic::lock(&self.rt.db);
                        db.get_model_settings_json(provider, &model.id)?
                            .and_then(|j| serde_json::from_str::<ModelSettings>(&j).ok())
                    }
                    .or_else(|| matches_global.then_some(existing_global).flatten());
                    let base = existing_saved.unwrap_or_else(|| {
                        let mut fresh = ModelSettings {
                            provider: provider.clone(),
                            model: model.id.clone(),
                            thinking: model.starts_thinking(api),
                            ..Default::default()
                        };
                        let generation = panic::lock(&self.settings).config.get("generation");
                        let _ = fresh.apply_values(&generation, Some(&model), api);
                        fresh
                    });
                    let updated = self.apply_alt_c_to_settings(base, config.as_ref(), &model, api);
                    let updated_json = serde_json::to_string(&updated)?;
                    let db = panic::lock(&self.rt.db);
                    db.set_model_settings_json(provider, &model.id, &updated_json)?;
                    if matches_global {
                        db.set_global_settings_json(&updated_json)?;
                    }
                }
                Ok(Some(out))
            }

            Command::ProviderModels { .. }
            | Command::ProviderAdd { .. }
            | Command::ProviderTest { .. }
            | Command::ProviderKey { .. }
            | Command::ProviderRemove { .. }
            | Command::ProviderTimeout { .. }
            | Command::ProviderDropKey { .. }
            | Command::ProviderRenameKey { .. }
            | Command::CredentialsNew { .. }
            | Command::ProviderDropModel { .. }
            | Command::ProviderDefault { .. }
            | Command::ProviderBaseUrl { .. }
            | Command::ServiceAccount { .. }
            | Command::ServiceSelect { .. }
            | Command::ServiceSave { .. }
            | Command::ServiceTest { .. }
            | Command::ServiceRemove { .. }
            | Command::ServiceOptions { .. } => {
                unreachable!("handled asynchronously")
            }

            Command::SettingsGet { session, .. } => {
                let _ = self.rt.limits.config.reload_if_changed();
                panic::lock(&self.settings).reload_providers();
                panic::lock(&self.settings).reload_secrets();
                let st = self.session(session)?;
                // A window asks again whenever the configuration moved — a
                // price filled in, in any process, included — so this is where
                // the session's cost is priced again and sent to every window.
                crate::session::spend::publish(&self.rt, session);
                let mut description =
                    crate::settings::manage::describe(&self.settings, &st.state.settings(), false);
                description["classifier_status"] =
                    crate::perm::classifier::session_status(&self.rt, &st.state)?;
                Ok(Some(description))
            }

            Command::SettingsSet {
                session,
                key,
                value,
                ..
            } => {
                let res = self.set_settings(Some(session), None, &key, &value, None)?;
                if let Some(ref val) = res {
                    self.emit(crate::proto::Event::Settings {
                        session,
                        settings: val.clone(),
                    });
                }
                // The classifier's status lives in the `Session` event, which is
                // what a joining window's view reads: tell it again, or a window
                // opened after a reload would show the policy from before it.
                if key.starts_with("classifier.") || key.starts_with("config.classifier.") {
                    if let Ok(open) = self.session(session) {
                        self.announce_session(&open);
                    }
                }
                Ok(res)
            }
            Command::SettingsSelect {
                session,
                provider,
                model,
                custom,
                ..
            } => {
                let res = self.set_settings(
                    Some(session),
                    None,
                    "model",
                    &model,
                    Some((&provider, custom)),
                )?;
                if let Some(ref val) = res {
                    self.emit(crate::proto::Event::Settings {
                        session,
                        settings: val.clone(),
                    });
                }
                Ok(res)
            }

            Command::SessionView { .. } => unreachable!("answered in the stream by `handle`"),

            Command::Shutdown { .. } => unreachable!("handled before dispatch"),
        }
    }

    /// One commit path for configuration fields and the provider/model chooser.
    fn set_settings(
        &mut self,
        session: Option<i64>,
        draft_settings: Option<ModelSettings>,
        key: &str,
        value: &str,
        selection: Option<(&str, bool)>,
    ) -> Result<Option<Value>> {
        let st = session.map(|id| self.session(id)).transpose()?;
        let previous = st
            .as_ref()
            .map(|session| session.state.settings())
            .or(draft_settings)
            .ok_or_else(|| Error::invalid("Settings scope is missing."))?;
        if key == "classifier.reload" {
            let Some(st) = &st else {
                return Err(Error::invalid(
                    "Open a session before reloading classifier policy",
                ));
            };
            let _guard = st.state.begin_guarded().ok_or_else(|| {
                Error::invalid("Stop the active work before reloading classifier policy")
            })?;
            crate::perm::classifier::reload(&self.rt, &st.state)?;
            let mut description =
                crate::settings::manage::describe(&self.settings, &previous, false);
            description["classifier_status"] =
                crate::perm::classifier::session_status(&self.rt, &st.state)?;
            return Ok(Some(description));
        }
        let is_config = key.starts_with("config.")
            || key.starts_with("classifier.")
            || crate::settings::configuration::FIELDS
                .iter()
                .any(|field| field.key == key);
        if is_config {
            let canonical = key.strip_prefix("config.").unwrap_or(key);
            let home = panic::lock(&self.settings).home.clone();
            let parsed = if value.is_empty() {
                None
            } else {
                Some(crate::settings::configuration::Configuration::parse_value(
                    canonical, value,
                )?)
            };
            if canonical == "sub_agent.models" {
                let mut active_models = Vec::new();
                for sess in self.sessions.values() {
                    for m in sess.state.sub_agents.active_models() {
                        if !active_models.contains(&m) {
                            active_models.push(m);
                        }
                    }
                }
                if !active_models.is_empty() {
                    let enabled_after: Vec<String> = parsed
                        .as_ref()
                        .and_then(Value::as_array)
                        .map(|entries| {
                            entries
                                .iter()
                                .filter(|e| e.get("enabled").and_then(Value::as_bool) == Some(true))
                                .filter_map(|e| {
                                    let p = e.get("provider").and_then(Value::as_str)?.trim();
                                    let id = e.get("id").and_then(Value::as_str)?.trim();
                                    (!p.is_empty() && !id.is_empty()).then(|| format!("{p}:{id}"))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    for active in &active_models {
                        if !enabled_after.iter().any(|m| m == active) {
                            return Err(Error::invalid(format!(
                                "Cannot disable or remove `{active}` while an active sub-agent is using it."
                            )));
                        }
                    }
                }
            }
            crate::settings::configuration::Configuration::edit(
                &home,
                Some(canonical),
                parsed,
                false,
                None,
            )?;
            panic::lock(&self.settings).config.reload()?;
            if canonical == "storage.busy_timeout" {
                panic::lock(&self.rt.db)
                    .conn()
                    .busy_timeout(self.rt.limits.config.duration(canonical))?;
            }
            if canonical.starts_with("classifier.") {
                if let Some(st) = &st {
                    crate::perm::classifier::invalidate(&st.state);
                }
            }
            let mut description =
                crate::settings::manage::describe(&self.settings, &previous, false);
            if let Some(st) = &st {
                description["classifier_status"] =
                    crate::perm::classifier::session_status(&self.rt, &st.state)?;
            }
            return Ok(Some(description));
        }
        let mut current = previous.clone();
        if matches!(key, "provider" | "model")
            && (value.trim().is_empty() || value.len() > 256 || value.chars().any(char::is_control))
        {
            return Err(Error::invalid(
                "Choose a valid provider or model ID (1–256 characters).",
            ));
        }
        let target = selection
            .map(|(name, _)| name.to_string())
            .or_else(|| (key == "provider").then(|| value.trim().to_string()))
            .or_else(|| {
                (key == "model" && selection.is_none() && value.contains(':'))
                    .then(|| value.split_once(':').unwrap().0.trim().to_string())
            });

        if let Some(ref name) = target {
            if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
                return Err(Error::invalid("Choose a valid provider name."));
            }
            let config = {
                let s = panic::lock(&self.settings);
                let p = s.providers.get(name).cloned().ok_or_else(|| {
                    Error::invalid(format!("Provider '{name}' is not configured."))
                })?;
                if let Some(n) = p.secret.as_deref().filter(|_| selection.is_some()) {
                    if s.secrets.get(n).is_none() {
                        return Err(Error::invalid(format!(
                            "{}. Add a key in Settings › Connections before selecting a model.",
                            s.secrets.key_state(n).note(n)
                        )));
                    }
                }
                p
            };
            if current.provider != *name {
                current = ModelSettings::for_provider(&config);
                if selection.is_none() && key != "model" {
                    let remembered = session
                        .and_then(|session| self.provider_models.get(&(session, name.clone())))
                        .and_then(|id| config.model(id))
                        .cloned();
                    let info = match remembered {
                        Some(info) => Some(info),
                        None => panic::lock(&self.rt.db)
                            .recent_settings_json(50)?
                            .into_iter()
                            .find_map(|j| {
                                let old = serde_json::from_str::<ModelSettings>(&j).ok()?;
                                (old.provider == *name)
                                    .then(|| config.model(&old.model).cloned())
                                    .flatten()
                            }),
                    };
                    if let Some(info) = info {
                        current.model = info.id;
                    }
                }
                // A model switch below starts its model; a provider switch
                // starts the one it lands on here, by the same reading.
                if key == "provider" {
                    let info = config.model(&current.model).cloned();
                    self.start_on_model(&mut current, Some(&config), info.as_ref());
                }
            }
        }

        let target_model: String = if key == "model" {
            if selection.is_none() && value.contains(':') {
                value.split_once(':').unwrap().1.trim().to_string()
            } else {
                value.trim().to_string()
            }
        } else {
            current.model.clone()
        };

        if key == "model" {
            let (config_opt, info, has_configured_providers) = {
                let s = panic::lock(&self.settings);
                let config_opt = s.providers.get(&current.provider).cloned();
                let info = config_opt
                    .as_ref()
                    .and_then(|c| c.model(&target_model))
                    .cloned();
                let has_configured_providers = !s.providers.list.is_empty();
                (config_opt, info, has_configured_providers)
            };

            if let Some(c) = &config_opt {
                if !c.models.is_empty() && info.is_none() {
                    if selection.is_none() {
                        return Err(Error::invalid(format!(
                            "Model '{target_model}' not found in provider '{}'.",
                            current.provider
                        )));
                    }
                    if selection.is_some_and(|(_, custom)| !custom) {
                        return Err(Error::invalid("Model is no longer in this provider's catalog. Refresh the model list."));
                    }
                }
            } else if has_configured_providers {
                return Err(Error::invalid(format!(
                    "Provider '{}' is not configured.",
                    current.provider
                )));
            }

            current.model = target_model;
            self.start_on_model(&mut current, config_opt.as_ref(), info.as_ref());
            if selection.is_some_and(|(_, custom)| custom) {
                panic::lock(&self.settings)
                    .providers
                    .remember_model(&current.provider, &current.model)?;
            }
        } else if key != "provider" {
            let key = key
                .strip_prefix("sampling.")
                .or_else(|| key.strip_prefix("generation."))
                .unwrap_or(key);
            let (unavailable, info, api) = {
                let s = panic::lock(&self.settings);
                let unavailable = if !value.trim().is_empty() {
                    s.providers
                        .get(&current.provider)
                        .map(|p| current.suppressed(p))
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                let config = s.providers.get(&current.provider);
                let info = config.and_then(|c| c.model(&current.model)).cloned();
                let api = config.map_or("", |c| c.api_kind()).to_string();
                (unavailable, info, api)
            };
            if unavailable.iter().any(|why| {
                why.permanent
                    && (why.key == key
                        || key == "effort"
                            && value.eq_ignore_ascii_case("off")
                            && why.key == "thinking")
            }) {
                return Err(Error::invalid(
                    "This model does not expose that generation control",
                ));
            }
            current.set(key, value, info.as_ref(), &api)?;
            if !current.model.is_empty() {
                panic::lock(&self.rt.db).set_model_settings_json(
                    &current.provider,
                    &current.model,
                    &serde_json::to_string(&current)?,
                )?;
            }
        }
        if !current.model.is_empty() {
            panic::lock(&self.rt.db).set_global_settings_json(&serde_json::to_string(&current)?)?;
        }
        if let (Some(session), Some(st)) = (session, st.as_ref()) {
            // Publish durable settings and revisioned composer together before
            // fanout; the next API boundary reads this same authoritative state.
            let composer = {
                let db = panic::lock(&self.rt.db);
                db.set_settings_json(session, &serde_json::to_string(&current)?)?;
                let mut composer = db.jsonl.composer(session)?.unwrap_or_default();
                composer.settings = current.clone();
                composer.preference_changed = true;
                composer.revision = composer
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| Error::Internal("Composer revision exhausted".into()))?;
                db.jsonl.write_composer(session, &composer)?;
                composer
            };
            st.state.set_settings(current.clone());
            if previous.provider != current.provider
                || previous.model != current.model
                || previous.thinking != current.thinking
                || previous.effort != current.effort
            {
                let eff = current.effort.as_deref().unwrap_or("off");
                crate::session::log::info(
                    &self.rt,
                    session,
                    "settings",
                    "settings_changed",
                    format!(
                        "Session model settings: {}:{} (thinking={}, effort={eff}).",
                        current.provider, current.model, current.thinking
                    ),
                );
            }
            self.emit(Event::Composer {
                session,
                request: 0,
                composer: Box::new(composer),
            });
            if !previous.provider.is_empty() && !previous.model.is_empty() {
                self.provider_models
                    .insert((session, previous.provider), previous.model);
            }
            self.provider_models
                .insert((session, current.provider.clone()), current.model.clone());
        }
        let mut out = crate::settings::manage::describe(&self.settings, &current, false);
        if let Some(st) = st {
            if let Ok(cs) = crate::perm::classifier::session_status(&self.rt, &st.state) {
                out["classifier_status"] = cs;
            }
        }
        Ok(Some(out))
    }

    /// Open a project and start a new session in it.
    /// Open a session in `project` — the empty one it already has, or a new one.
    ///
    /// Reusing an empty session is what keeps `/new` from being a counter. It is
    /// safe precisely because there is nothing to reuse: a session with no
    /// messages has no history, no plan and no cost, so handing it back is
    /// indistinguishable from handing back a fresh one — except that it does not
    /// leave a row behind. See [`crate::store::Db::empty_session`].
    pub fn open(&mut self, project: &str) -> Result<Session> {
        self.open_with(project, false)
    }

    /// Open a session, optionally insisting on a new identity for an interactive
    /// window. Never attach an unqualified `rune` launch to somebody else's
    /// empty (possibly streaming) session in the same project.
    fn open_with(&mut self, project: &str, fresh: bool) -> Result<Session> {
        let _ = self.rt.limits.config.reload_if_changed();
        // A key stored by another process since this engine started is only on
        // disk. Re-read it here so `/new` — and the first launch, which opens
        // its session the same way — can actually reach the provider.
        panic::lock(&self.settings).reload_secrets();
        let jail = Jail::new(project)?;
        let canonical = jail.root().to_string_lossy().to_string();
        let path = panic::lock(&self.rt.db)
            .jsonl
            .root()
            .join("run")
            .join("SessionLifecycle.lock");
        let _lifecycle = crate::lock::exclusive(&path, crate::lock::Wait::Yes)?;
        let empty = if fresh {
            None
        } else {
            panic::lock(&self.rt.db).empty_session(&canonical)?
        };
        if let Some(id) = empty {
            let s = self.resume(id)?;
            let current_valid = !s.state.settings().model.is_empty() && {
                let p = panic::lock(&self.settings);
                match p.providers.get(&s.state.settings().provider) {
                    Some(pr) => {
                        pr.models.is_empty() || pr.model(&s.state.settings().model).is_some()
                    }
                    None => p.providers.list.is_empty(),
                }
            };
            if !current_valid {
                let fresh = self.settings_for_fresh(Some(id))?;
                if s.state.settings() != fresh {
                    let _ = panic::lock(&self.rt.db)
                        .set_settings_json(id, &serde_json::to_string(&fresh)?);
                    s.state.set_settings(fresh);
                }
            }
            return Ok(s);
        }
        let row = {
            let db = panic::lock(&self.rt.db);
            let row = db.create_session(&canonical)?;
            db.lease_session(row.id)?;
            row
        };
        let session = self.build(row.id, canonical, jail, Mode::default())?;
        self.sessions.insert(row.id, session.clone());
        Ok(session)
    }

    fn resume(&mut self, id: i64) -> Result<Session> {
        if let Some(s) = self.sessions.get(&id) {
            s.state.files.watch(&self.rt, &s.state);
            return Ok(s.clone());
        }
        let row = {
            let db = panic::lock(&self.rt.db);
            db.lease_session(id)?;
            db.get_session(id)?
        };
        let jail = Jail::new(&row.project)?;
        let mode = Mode::parse(&row.mode).unwrap_or_default();
        let session = self.build(id, row.project, jail, mode)?;
        self.sessions.insert(id, session.clone());
        Ok(session)
    }

    fn build(&self, id: i64, project: String, jail: Jail, mode: Mode) -> Result<Session> {
        // Everything this project keeps lives in its one folder (see
        // `crate::project`): its memory, its undo blobs, its sessions, and the
        // scratch each session works in.
        let folder = crate::project::open(&self.home, std::path::Path::new(&project))?;
        let (session_dir, results) = {
            let db = panic::lock(&self.rt.db);
            (
                db.jsonl.register(id, &project)?,
                db.jsonl.tools_result_dir(id),
            )
        };
        // Each session gets its own scratch directory, granted to the sandbox and
        // exported as TMPDIR. Sharing the machine's /tmp would hand a command
        // everything else the user has left lying there.
        let scratch = folder.join("scratch").join(id.to_string());
        // A new session is an operation boundary: take the *current* configuration
        // snapshot (post any SettingsSet), not a value frozen at engine startup.
        let config_now = self.rt.limits.config.snapshot();
        let checkpoints = Arc::new(Checkpoints::new(
            Arc::clone(&self.rt.db),
            folder.join("objects"),
            &self.rt.limits.config,
        ));

        // Sessions in one project share their notes; unrelated projects never
        // do. The directory has to exist before the jail can canonicalise it, and
        // if it cannot be created the session fails loudly rather than opening
        // with a memory the agent would silently write into nowhere.
        let memory = Memory::new(folder.join("memory"));
        let jail = jail.with_annex(memory.ensure()?);
        let gate = Arc::new(
            Gate::new(
                Arc::clone(&self.rt.db),
                project.clone(),
                Arc::clone(&self.broker),
            )
            .with_timeout(self.rt.limits.config.duration("permissions.timeout")),
        );

        let reach = standing_reach(&self.rt.db, &project);
        let local_services = standing_services(&self.rt.db, &project);

        let capabilities = crate::capabilities::Capabilities::open(
            &config_now,
            std::path::Path::new(&project),
            id,
            session_dir.join("capabilities.json"),
            self.rt.mcp.clone(),
            Some(self.rt.events.clone()),
        )?;
        let session = Session::new(SessionState::new(NewSession {
            registry: Arc::new(self.rt.registry.fork()),
            capabilities,
            config: self.rt.limits.config.clone(),
            id,
            project,
            jail,
            reach,
            local_services,
            checkpoints,
            gate,
            memory,
            scratch,
            results,
            mode,
            settings: self.settings_for(id)?,
            db: Arc::clone(&self.rt.db),
        }));
        let notifier = Arc::new(EngineNotifier {
            rt: self.rt.clone(),
            state: Arc::downgrade(&session.state),
        });
        session.state.background.set_notifier(
            Arc::clone(&notifier) as Arc<dyn crate::session::background::SessionWakeNotifier>
        );
        session
            .state
            .sub_agents
            .bind(self.rt.clone(), Arc::downgrade(&session.state), notifier);
        session
            .state
            .background
            .set_journal(Arc::new(BackgroundJournal {
                store: panic::lock(&self.rt.db).jsonl.clone(),
                session: id,
            }));
        session.state.files.watch(&self.rt, &session.state);
        Ok(session)
    }

    /// The model settings this session should open with.
    ///
    /// A session that has chosen keeps its choice, whatever the install-wide
    /// default has become since. A session that has not is given the current
    /// default **and it is written down**, so tomorrow's change of default does
    /// not silently move an old conversation to a different model.
    fn settings_for(&self, id: i64) -> Result<ModelSettings> {
        let stored = {
            let db = panic::lock(&self.rt.db);
            db.settings_json(id)?
        };
        if let Some(json) = stored {
            if let Ok(mut current) = serde_json::from_str::<ModelSettings>(&json) {
                let previous = current.clone();
                {
                    let providers = panic::lock(&self.settings);
                    let valid = if !providers.providers.list.is_empty() {
                        !current.model.is_empty()
                            && match providers.providers.get(&current.provider) {
                                Some(provider) => {
                                    provider.models.is_empty()
                                        || provider.model(&current.model).is_some()
                                }
                                None => false,
                            }
                    } else {
                        !current.model.is_empty()
                    };
                    if !valid {
                        // Per Cipher architecture: if a session's model was deleted or is no longer
                        // selectable, do NOT silently substitute another model. Clear the model so
                        // it renders as "Select Models" and prevents AI calls until chosen.
                        current.model.clear();
                        current.thinking = false;
                        current.effort = None;
                    } else if let Some(provider) = providers.providers.get(&current.provider) {
                        current.normalize_for_model(provider);
                    }
                }
                if current != previous {
                    panic::lock(&self.rt.db)
                        .set_settings_json(id, &serde_json::to_string(&current)?)?;
                }
                return Ok(current);
            }
        }
        self.settings_for_fresh(Some(id))
    }

    /// The settings `current` starts with on its model (`current.model`): the
    /// person's saved choices for that model, else the model's own start
    /// ([`ModelInfo::starts_thinking`]) under the person's global
    /// `[generation]`. One reading for a model switch and a provider switch.
    fn start_on_model(
        &self,
        current: &mut ModelSettings,
        config: Option<&crate::settings::providers::ProviderConfig>,
        info: Option<&crate::settings::providers::ModelInfo>,
    ) {
        let api = config.map_or("", |c| c.api_kind());
        let saved = {
            let db = panic::lock(&self.rt.db);
            db.get_model_settings_json(&current.provider, &current.model)
                .ok()
                .flatten()
                .or_else(|| {
                    (!current.provider.is_empty())
                        .then(|| {
                            db.get_model_settings_json("", &current.model)
                                .ok()
                                .flatten()
                        })
                        .flatten()
                })
                .and_then(|j| serde_json::from_str::<ModelSettings>(&j).ok())
        };
        if let Some(saved) = saved {
            current.temperature = saved.temperature;
            current.top_p = saved.top_p;
            current.max_output = saved.max_output;
            current.frequency_penalty = saved.frequency_penalty;
            current.presence_penalty = saved.presence_penalty;
            current.thinking = saved.thinking;
            current.effort = saved.effort;
            current.stop = saved.stop;
        } else {
            current.temperature = None;
            current.top_p = None;
            current.max_output = None;
            current.frequency_penalty = None;
            current.presence_penalty = None;
            current.thinking = info.is_some_and(|m| m.starts_thinking(api));
            current.effort = info
                .filter(|_| current.thinking)
                .and_then(|m| m.starting_effort(api));
            current.stop = Vec::new();
            let generation = panic::lock(&self.settings).config.get("generation");
            let _ = current.apply_values(&generation, info, api);
        }
        if let Some(provider) = config {
            current.normalize_for_model(provider);
        }
    }

    fn apply_alt_c_to_settings(
        &self,
        prev: ModelSettings,
        config: Option<&crate::settings::providers::ProviderConfig>,
        model: &crate::settings::providers::ModelInfo,
        api: &str,
    ) -> ModelSettings {
        // The saved row for THIS model wins over whatever `prev` carries — the
        // active session's model, the global last-used baseline, another
        // model's knobs. It is the only record of what was set on this model.
        let saved = config.and_then(|c| {
            let db = panic::lock(&self.rt.db);
            db.get_model_settings_json(&c.name, &model.id)
                .ok()
                .flatten()
                .and_then(|j| serde_json::from_str::<ModelSettings>(&j).ok())
        });
        let base = saved.unwrap_or_else(|| prev.clone());
        let mut updated = base.clone();
        updated.thinking = model.reasoning_enabled.unwrap_or(base.thinking);
        if model.thinking_required {
            updated.thinking = true;
        }
        let valid_efforts = model.effort_choices(api);
        if !updated.thinking {
            updated.effort = None;
        } else if updated
            .effort
            .as_ref()
            .is_some_and(|e| valid_efforts.iter().any(|v| v.eq_ignore_ascii_case(e)))
        {
            // Keep the active session's current effort when still allowed.
        } else if let Some(ref def) = model.default_effort {
            if valid_efforts.is_empty() || valid_efforts.iter().any(|v| v.eq_ignore_ascii_case(def))
            {
                updated.effort = Some(def.clone());
            } else {
                updated.effort = valid_efforts.first().cloned();
            }
        } else if !valid_efforts.is_empty() {
            updated.effort = model
                .starting_effort(api)
                .filter(|e| valid_efforts.iter().any(|v| v.eq_ignore_ascii_case(e)))
                .or_else(|| valid_efforts.first().cloned());
        } else {
            updated.effort = None;
        }
        if let Some(mo) = model.max_output {
            updated.max_output = Some(mo);
        }
        if let Some(p) = config {
            updated.normalize_for_model(p);
        }
        updated
    }

    /// Compute fresh inherited model settings from the global last-used settings
    /// (any session, draft, or active Alt+C change across projects), falling back
    /// to the most recently used selectable session and then provider defaults.
    fn settings_for_fresh(&self, id: Option<i64>) -> Result<ModelSettings> {
        let is_selectable = |s: &ModelSettings, providers: &Settings| -> bool {
            if s.model.is_empty() {
                return false;
            }
            match providers.providers.get(&s.provider) {
                Some(p) => p.models.is_empty() || p.model(&s.model).is_some(),
                None => providers.providers.list.is_empty(),
            }
        };

        let (global_json, recent_jsons) = {
            let db = panic::lock(&self.rt.db);
            (
                db.get_global_settings_json().ok().flatten(),
                db.recent_settings_json(50).unwrap_or_default(),
            )
        };

        let (inherited, _from_global) = {
            let providers = panic::lock(&self.settings);
            let global = global_json
                .as_deref()
                .and_then(|j| serde_json::from_str::<ModelSettings>(j).ok())
                .filter(|s| is_selectable(s, &providers));
            if let Some(g) = global {
                (Some(g), true)
            } else {
                let recent = recent_jsons.into_iter().find_map(|j| {
                    let s = serde_json::from_str::<ModelSettings>(&j).ok()?;
                    is_selectable(&s, &providers).then_some(s)
                });
                (recent, false)
            }
        };

        let mut fresh = if let Some(inherited) = inherited {
            inherited
        } else {
            panic::lock(&self.settings).defaults().unwrap_or_default()
        };

        let saved_for_model = if !fresh.model.is_empty() {
            let db = panic::lock(&self.rt.db);
            db.get_model_settings_json(&fresh.provider, &fresh.model)
                .ok()
                .flatten()
                .or_else(|| {
                    (!fresh.provider.is_empty())
                        .then(|| db.get_model_settings_json("", &fresh.model).ok().flatten())
                        .flatten()
                })
                .and_then(|j| serde_json::from_str::<ModelSettings>(&j).ok())
        } else {
            None
        };

        if let Some(saved) = saved_for_model {
            // This model's saved row wins over every baseline: the global
            // last-used settings and a recent session's settings are only
            // what some model carried, and they must never survive where this
            // model has its own choices — whether or not the baseline passed
            // `is_selectable`, and whether or not it came from the global row.
            fresh.temperature = saved.temperature;
            fresh.top_p = saved.top_p;
            fresh.max_output = saved.max_output;
            fresh.frequency_penalty = saved.frequency_penalty;
            fresh.presence_penalty = saved.presence_penalty;
            fresh.thinking = saved.thinking;
            fresh.effort = saved.effort;
            fresh.stop = saved.stop;
        } else {
            // No saved row for this model: the baseline's knobs are not this
            // model's choices (they belong to whichever model last wrote the
            // global/recent settings). Start from this model's own beginning
            // under the person's global `[generation]` — the same reading a
            // model switch gives — instead of inheriting foreign values.
            fresh.temperature = None;
            fresh.top_p = None;
            fresh.max_output = None;
            fresh.frequency_penalty = None;
            fresh.presence_penalty = None;
            fresh.stop = Vec::new();
            let held = panic::lock(&self.settings);
            let generation = held.config.get("generation");
            let config = held.providers.get(&fresh.provider);
            let info = config.and_then(|c| c.model(&fresh.model));
            let api = config.map_or("", |c| c.api_kind());
            fresh.thinking = info.is_some_and(|m| m.starts_thinking(api));
            fresh.effort = info
                .filter(|_| fresh.thinking)
                .and_then(|m| m.starting_effort(api));
            let _ = fresh.apply_values(&generation, info, api);
        }

        if !fresh.provider.is_empty() {
            if let Some(provider) = panic::lock(&self.settings).providers.get(&fresh.provider) {
                fresh.normalize_for_model(provider);
            }
        }
        if !fresh.provider.is_empty() || !fresh.model.is_empty() {
            if let Some(id) = id {
                let db = panic::lock(&self.rt.db);
                db.set_settings_json(id, &serde_json::to_string(&fresh)?)?;
            }
        }
        Ok(fresh)
    }

    /// Undo `file` (put it back the way it was before the session) or redo
    /// it (put back what its last undo replaced): one piece of work held
    /// through the session's admission, so no turn writes files halfway
    /// through it; a turn of its own, where what it overwrites is captured and
    /// the model is told.
    fn put_back(&self, session: i64, file: &str, redo: bool) -> Result<Option<Value>> {
        let s = self.session(session)?;
        let _busy = s
            .state
            .begin_guarded()
            .ok_or_else(|| Error::invalid("cannot restore while a turn is running"))?;
        let at = panic::lock(&self.rt.db).next_turn(session)?;
        let jail = s.state.jail();
        let checkpoints = &s.state.checkpoints;
        let write_barrier = s.state.files.write();
        let wrote = if redo {
            checkpoints.redo_file(session, file, &jail, &s.state.memory, at)?
        } else {
            checkpoints.restore_file(session, file, &jail, &s.state.memory, at)?
        };
        if wrote {
            // The model read or wrote it since; what it remembers of it is no
            // longer on disk. A restored AGENTS.md or memory index is told
            // here, not a second time as a context update.
            crate::session::context::written(&self.rt, &s.state, file);
            crate::session::context::restored(&self.rt, &s.state, at, file, redo)?;
        }
        drop(write_barrier);
        let file_changes = s.state.files.refresh(&self.rt, &s.state)?;
        Ok(Some(json!({
            "file": file,
            "restored": wrote,
            "file_changes": file_changes,
            "redos": checkpoints.redo_changes(session, &jail)?,
        })))
    }

    fn ensure_active_branch(&self, session: i64, expected: &str) -> Result<()> {
        let actual = panic::lock(&self.rt.db)
            .jsonl
            .read_meta(session)?
            .and_then(|m| m.active_branch)
            .unwrap_or_else(|| "main".into());
        if actual != expected {
            return Err(Error::invalid(format!(
                "Session #{session} is currently on branch `{actual}`, not `{expected}`. Switch branches or wait for this window to sync before sending."
            )));
        }
        Ok(())
    }

    fn submit_frontend(
        &mut self,
        session: i64,
        text: String,
        attach: Vec<String>,
        manual_request: Option<String>,
        expected_branch: Option<String>,
    ) -> Result<Option<Value>> {
        if let Some(ref expected) = expected_branch {
            self.ensure_active_branch(session, expected)?;
        }
        let s = self.session(session)?;
        let manual_shell = manual_request.is_some();
        if manual_shell {
            crate::session::manual_shell::validate(&text)?;
        }
        if let Some(request) = manual_request {
            if !(16..=128).contains(&request.len())
                || !request
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
            {
                return Err(Error::invalid(
                    "A manual submission needs a stable unique token, not an empty or invalid id.",
                ));
            }
            let db = panic::lock(&self.rt.db);
            let mut composer = db.jsonl.composer(session)?.unwrap_or_default();
            let hash = crate::checkpoint::objects::hash_of(text.as_bytes());
            if let Some(accepted) = composer.shell_receipts.get(&request) {
                if accepted != &hash {
                    return Err(Error::invalid(
                        "This manual submission id already belongs to a different script.",
                    ));
                }
                return Ok(Some(json!({"composer":composer,"already_accepted":true})));
            }
            composer.shell_receipts.insert(request, hash);
            db.jsonl.write_composer(session, &composer)?;
        }
        if text.trim().is_empty() && attach.is_empty() {
            return Err(Error::invalid("prompt text is empty"));
        }
        let media: Vec<crate::media::Attachment> = attach
            .iter()
            .map(|path| crate::media::Attachment::at(std::path::Path::new(path)))
            .collect::<Result<_>>()?;
        let persist = |queued, pending| {
            if manual_shell {
                turn::persist_manual_shell(&self.rt, &s.state, &text, queued, pending)
            } else {
                turn::persist_prompt(&self.rt, &s.state, &text, &media, queued, pending)
            }
        };
        let admitted = s.state.admit(|| {
            let committed = persist(true, None)?;
            Ok(crate::session::Queued {
                manual_shell,
                text: text.clone(),
                media: media.clone(),
                committed: Some(committed),
                origin: crate::session::Origin::User,
                arrived_at: std::time::Instant::now(),
            })
        })?;
        let (busy, backlog) = match admitted {
            crate::session::Admitted::Queued => {
                let composer = panic::lock(&self.rt.db).jsonl.composer(session)?;
                return Ok(Some(json!({"composer":composer})));
            }
            crate::session::Admitted::Began(busy) => (busy, false),
            crate::session::Admitted::Backlog(busy) => (busy, true),
        };
        let committed = if backlog {
            None
        } else {
            Some(persist(false, None)?)
        };
        self.reap(&[]);
        let rt = self.rt.clone();
        let state = Arc::clone(&s.state);
        let handle = std::thread::spawn(move || {
            let _busy = busy;
            if backlog {
                let _ = turn::run_queued(&rt, &state);
            } else if manual_shell {
                let _ = turn::run_manual_shell(
                    &rt,
                    &state,
                    &text,
                    committed.expect("a new submission is committed"),
                );
            } else {
                let _ = turn::run(&rt, &state, &text, media, committed);
            }
        });
        self.running.insert(session, handle);
        let composer = panic::lock(&self.rt.db).jsonl.composer(session)?;
        Ok(Some(json!({"composer":composer})))
    }

    pub fn session(&self, id: i64) -> Result<Session> {
        self.sessions
            .get(&id)
            .cloned()
            .ok_or_else(|| Error::NotFound(format!("open session {id}")))
    }

    /// Called only by a host holding its exclusive socket ownership. Messages
    /// acknowledged before a crash are reconciled into history once; no tools
    /// or inference are replayed by restoring a pending journal.
    pub fn recover_session(&mut self, id: i64) -> Result<()> {
        let state = self.resume(id)?;
        let pending = panic::lock(&self.rt.db)
            .jsonl
            .composer(id)?
            .map(|composer| composer.pending)
            .unwrap_or_default();
        for pending in pending {
            if pending.manual_shell {
                turn::persist_manual_shell(
                    &self.rt,
                    &state.state,
                    &pending.text,
                    false,
                    Some(pending.id),
                )?;
            } else {
                turn::persist_prompt(
                    &self.rt,
                    &state.state,
                    &pending.text,
                    &pending.media,
                    false,
                    Some(pending.id),
                )?;
            }
        }
        Ok(())
    }

    pub fn sandbox_of(&self, id: i64) -> Result<Arc<Sandbox>> {
        Ok(self.session(id)?.state.sandbox())
    }

    /// Post `event` on the engine's own event channel, behind everything the
    /// engine already emitted. A frontend that must say something *after* the
    /// last ack of the commands it handled (a host announcing its upgrade) needs
    /// that order; a side channel could overtake them.
    pub fn notify(&self, event: Event) {
        let _ = self.rt.events.send(event);
    }

    /// No provider/catalogue worker is still running. A host may only hand over
    /// when this holds, or it would join a slow network call after its clients
    /// were already told to reconnect.
    /// Nothing in flight: no turn running in any session, no provider or
    /// catalogue worker outstanding — the moment a live upgrade may take this
    /// engine's place. Background tasks do not count: they are handed over.
    pub fn idle(&mut self) -> bool {
        self.sessions.values().all(|s| !s.state.is_busy())
            && self.running.values().all(|turn| turn.is_finished())
            && self.catalogues_idle()
    }

    /// The sessions this engine holds open, in id order.
    pub fn open_sessions(&self) -> Vec<i64> {
        let mut ids: Vec<i64> = self.sessions.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    pub fn catalogues_idle(&mut self) -> bool {
        self.catalogues.retain(|handle| !handle.is_finished());
        self.catalogues.is_empty()
    }

    /// Stop every running turn and wait for the threads to unwind.
    pub fn shutdown(&mut self) {
        for s in self.sessions.values() {
            s.state.files.stop();
            s.state.request_cancel_because("Rune shutting down");
        }
        self.broker.clear();
        for (_, handle) in self.running.drain() {
            let _ = handle.join();
        }
        for handle in self.catalogues.drain(..) {
            let _ = handle.join();
        }
        for session in self.sessions.values() {
            session.state.capabilities.close(&session.state.registry);
        }
        // The sessions close here: this process lets go of them, and a
        // session nobody else holds takes its scratch with it.
        let ids: Vec<i64> = self.sessions.keys().copied().collect();
        panic::lock(&self.rt.db)
            .session_leases
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.release_scratch(&ids);
    }

    /// Clear the scratch of every session in `ids` that nobody has open any
    /// more (owner, 2026-10-09: a session's temporary files go when the
    /// session closes). Called where a process lets go of a session — its
    /// engine shutting down, a host releasing one it served — so whichever
    /// process is the last to let go is the one that clears it.
    pub fn release_scratch(&self, ids: &[i64]) {
        for &id in ids {
            let project = panic::lock(&self.rt.db).get_session(id).map(|s| s.project);
            let Ok(project) = project else {
                continue;
            };
            let Some(folder) = crate::project::find(&self.home, std::path::Path::new(&project))
            else {
                continue;
            };
            remove_scratch_if_closed(&self.home, &folder.join("scratch").join(id.to_string()), id);
        }
    }

    /// Let go of every open session's background tasks for the build this
    /// process is about to `exec` into, still running (see
    /// [`crate::session::background`]). All or nothing across the sessions as
    /// well: when one session's cannot be handed over, what was already let go
    /// is taken back, and every task runs on here.
    pub fn release_tasks(&self) -> Result<Vec<crate::session::background::SessionTasks>> {
        let mut handed: Vec<crate::session::background::SessionTasks> = Vec::new();
        for (id, session) in &self.sessions {
            match session.state.background.release() {
                Ok(tasks) if tasks.is_empty() => {}
                Ok(tasks) => handed.push(crate::session::background::SessionTasks {
                    session: *id,
                    tasks,
                }),
                Err(error) => {
                    self.adopt_tasks(handed);
                    return Err(error);
                }
            }
        }
        Ok(handed)
    }

    /// Take over the background tasks the previous build handed on, each in
    /// its session — which must be open by now. What belongs to a session
    /// this engine does not hold is stopped rather than left running unseen.
    /// Returns what could not be taken over, for the log.
    pub fn adopt_tasks(
        &self,
        handed: Vec<crate::session::background::SessionTasks>,
    ) -> Vec<String> {
        let watch = crate::session::background::Watch::of(&self.rt.limits.config);
        let mut errors = Vec::new();
        for crate::session::background::SessionTasks { session, tasks } in handed {
            match self.sessions.get(&session) {
                Some(open) => {
                    // Answered as the session confines now.
                    let sandbox = open.state.sandbox();
                    let answers = match sandbox.confinement() {
                        Some(confinement) => crate::platform::SupervisedAs::Confined(confinement),
                        None => crate::platform::SupervisedAs::Unconfined,
                    };
                    errors.extend(open.state.background.adopt(tasks, watch.clone(), answers))
                }
                None => {
                    let orphans = std::sync::Arc::new(
                        crate::session::background::BackgroundTaskManager::new(),
                    );
                    orphans.stop_all();
                    let answers = crate::platform::SupervisedAs::Orphaned;
                    for error in orphans.adopt(tasks, watch.clone(), answers) {
                        errors.push(error);
                    }
                    orphans.stop_all();
                    errors.push(format!(
                        "session #{session} was not reopened; its background tasks were stopped"
                    ));
                }
            }
        }
        errors
    }

    /// Called by a session host once it holds its sessions and has taken over
    /// the background tasks the build before it handed on: every session open
    /// now, and every one it opens later, tells the model of each background
    /// task it started and never heard the end of — one that ended while no
    /// window was open, or one lost to a crash or a power cut. Only a host
    /// does this: a window's own engine never runs a session's tasks, and
    /// must not speak for them.
    pub fn settle_background(&mut self) {
        self.background_settled = true;
        for session in self.sessions.values() {
            session.state.background.settle_unreported();
        }
    }

    /// Drop the handles of turns that have already finished, so a long-lived
    /// engine does not accumulate them.
    pub fn reap(&mut self, detached: &[i64]) -> Vec<i64> {
        self.running.retain(|_, handle| !handle.is_finished());
        let mut released = Vec::new();
        for id in detached {
            if self
                .sessions
                .get(id)
                .is_some_and(|session| !session.state.is_busy() && !self.running.contains_key(id))
            {
                if let Some(session) = self.sessions.remove(id) {
                    session.state.files.stop();
                    session.state.background.stop_all();
                    session.state.capabilities.close(&session.state.registry);
                    panic::lock(&self.rt.db)
                        .session_leases
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .remove(id);
                    self.provider_models.retain(|(session, _), _| session != id);
                    released.push(*id);
                }
            }
        }
        released
    }

    /// A line the host could not parse. Reported and then forgotten: one bad
    /// line from a frontend must not take the engine down with it.
    pub fn report_protocol_error(&self, message: &str) {
        self.emit(Event::Error {
            session: None,
            code: "protocol".into(),
            message: message.to_string(),
        });
    }

    /// Tell the frontend everything it needs to render the session's safety
    /// state: which mode, whether tools are confined, and what the kernel is
    /// actually enforcing.
    fn announce_session(&self, s: &Session) {
        let sandbox = s.state.sandbox();
        self.emit(Event::Session {
            session: s.id(),
            project: s.state.project.clone(),
            mode: s.state.mode().as_str().to_string(),
            confined: s.state.mode().confines(),
            sandbox: sandbox.report().clone(),
            classifier: crate::perm::classifier::session_status(&self.rt, &s.state)
                .unwrap_or(Value::Null),
        });
        let db = panic::lock(&self.rt.db);
        if let Ok(tasks) = db.tasks(s.id()) {
            if !tasks.is_empty() {
                self.emit(Event::Tasks {
                    session: s.id(),
                    tasks,
                });
            }
        }
        let (running, bg_tasks) = s.state.background.snapshot();
        if !bg_tasks.is_empty() {
            self.emit(Event::BackgroundTasks {
                session: s.id(),
                running,
                tasks: bg_tasks,
            });
        }
        let (sa_active, sa_agents) = s.state.sub_agents.snapshot();
        if !sa_agents.is_empty() {
            self.emit(Event::SubAgents {
                session: s.id(),
                active: sa_active,
                agents: sa_agents,
            });
        }
    }

    fn ack(events: &crate::session::live::Bus, id: u64, result: Result<Option<Value>>) {
        let event = match result {
            Ok(data) => Event::Ack {
                id,
                ok: true,
                error: None,
                data,
            },
            Err(e) => Event::Ack {
                id,
                ok: false,
                error: Some(e.to_string()),
                data: None,
            },
        };
        let _ = events.send(event);
    }

    fn emit(&self, event: Event) {
        let _ = self.rt.events.send(event);
    }
}

/// Remove scratch directories nothing has touched for a day. A running session
/// keeps writing into its own, so age is a safe proxy for "abandoned".
/// The project's standing path grants, re-validated.
///
/// Re-validated rather than trusted: a grant is stored as the path the user read
/// on the prompt, and between then and now that path may have become a symlink,
/// been replaced by the home directory, or stopped existing. Anything that no
/// longer resolves is silently left out — a session that opens with one fewer
/// grant asks again, which is the safe end of that mistake.
pub fn standing_reach(db: &Arc<Mutex<Db>>, project: &str) -> Vec<PathBuf> {
    use crate::perm::reach;
    let home = crate::platform::home_dir();
    let rows = {
        let guard = panic::lock(db);
        guard.grants(project).unwrap_or_default()
    };
    rows.into_iter()
        .filter(|g| g.tool == reach::GRANT_TOOL)
        .filter_map(|g| {
            reach::resolve(&g.pattern, home.as_deref())
                .ok()
                .map(|named| reach::candidate(named, home.as_deref()).anchor)
        })
        .collect()
}

/// Whether this project's commands may reach local services: the person
/// answered "always" for it ([`crate::perm::SERVICES_GRANT_TOOL`]). Read at
/// every turn as [`standing_reach`] is, so an answer given in another window
/// holds here without a restart, and a withdrawn one at the next turn.
pub fn standing_services(db: &Arc<Mutex<Db>>, project: &str) -> bool {
    panic::lock(db)
        .is_granted(
            project,
            crate::perm::SERVICES_GRANT_TOOL,
            crate::perm::SERVICES_GRANT_PATTERN,
        )
        .unwrap_or(false)
}

/// What a crash left: the scratch of a session nobody has open, older than
/// `storage.scratch_lifetime`. A session closed in an orderly way cleared its
/// own ([`Engine::release_scratch`]); this is for one whose last process died
/// without doing it.
fn sweep_stale_scratch(home: &std::path::Path, stale_after: std::time::Duration) {
    for folder in crate::project::all(home) {
        let Ok(sessions) = std::fs::read_dir(folder.path.join("scratch")) else {
            continue;
        };
        for entry in sessions.flatten() {
            // A folder a process took out of a session's way and died before
            // deleting: nothing will ever use it.
            if entry.file_name().to_string_lossy().starts_with(LEAVING) {
                remove_leaving(&entry.path());
                continue;
            }
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<i64>().ok())
                .filter(|id| *id > 0)
            else {
                continue;
            };
            let stale = entry
                .metadata()
                .and_then(|m| m.modified())
                .map(|t| t.elapsed().map(|age| age > stale_after).unwrap_or(false))
                .unwrap_or(false);
            if stale {
                remove_scratch_if_closed(home, &entry.path(), id);
            }
        }
    }
}

/// Remove `dir` — session `id`'s scratch, exactly that folder and nothing
/// beside it — when nobody has the session open. Whether it was removed.
///
/// "Nobody" is both of the session's locks free: its lease, held by every
/// process with the session open, and its host's ownership lock, which a host
/// keeps across the `exec` of an upgrade — when its lease is let go and its
/// background tasks, which write their temporary files here, run on. Both are
/// held while the folder is taken out of the session's way — renamed, which
/// is instant however much it holds — so a process opening the session
/// meanwhile waits only for that, and its sandbox makes the folder again,
/// empty. The renamed folder is then deleted with no lock held (a crash
/// part way leaves it to the next start's sweep). A folder already gone is
/// nothing to do.
fn remove_scratch_if_closed(home: &std::path::Path, dir: &std::path::Path, id: i64) -> bool {
    let free = |path: PathBuf| crate::lock::exclusive(&path, crate::lock::Wait::No).ok();
    let leaving = {
        let Some(_lease) = free(crate::store::run_files::lease(home, id)) else {
            return false;
        };
        let Some(_host) = free(crate::store::run_files::host_lock(home, id)) else {
            return false;
        };
        let leaving = dir.with_file_name(format!(
            "{LEAVING}{id}-{}-{}",
            std::process::id(),
            crate::store::now_ms()
        ));
        // A link in the folder's place is renamed, never followed.
        if std::fs::rename(dir, &leaving).is_err() {
            return false;
        }
        leaving
    };
    remove_leaving(&leaving);
    true
}

/// The prefix of a scratch folder on its way out ([`remove_scratch_if_closed`]).
/// Never a number, so no session's scratch can be named like one.
const LEAVING: &str = ".leaving-";

/// Delete a folder taken out of a session's way. A link is removed as a link.
fn remove_leaving(path: &std::path::Path) {
    let _ = crate::platform::remove_entry(path);
}

/// Run one tool with no model involved — same jail, same gate, same checkpoint.
///
/// This is what makes a frontend able to offer "run this command" as a button
/// without a second execution path growing next to the agent's one.
/// Identify one direct tool call, uniquely, for the audit trail.
///
/// A millisecond timestamp alone is not unique: two `tool.invoke` commands
/// arriving in the same millisecond produced the same id, the second insert hit
/// the primary key on `toolcalls`, and the *whole call* failed with a database
/// error — a frontend's "run this" button losing to nothing but timing. The
/// counter makes it unique in this process and the pid across processes sharing
/// one database; the timestamp is kept because a sortable, readable id is worth
/// the bytes.
fn next_direct_call_id() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!(
        "direct-{}-{}-{n}",
        crate::store::now_ms(),
        std::process::id()
    )
}

fn run_tool_directly(rt: &Runtime, st: &SessionState, name: &str, args: &Value) {
    let call_id = next_direct_call_id();

    let result = panic::catch("tool.invoke", || -> Result<crate::tools::Outcome> {
        // A tool run without a model is still a tool run: it gets its own turn
        // number so the audit trail, and any checkpoint it captures, sit
        // somewhere a `checkpoint.restore` can name.
        let turn = {
            let db = panic::lock(&rt.db);
            db.next_turn(st.id)?
        };
        call::run_direct(rt, st, turn, &call_id, name, args)
    })
    .unwrap_or_else(Err);

    let finished = match result {
        Err(Error::Cancelled) => call::Finished::stopped(),
        other => call::Finished::for_call(st, name, other),
    };

    // Release the session before announcing the result, for the same reason the
    // turn loop does: a frontend acts the moment it sees the result, and being
    // told "already running" by a flag that is about to clear is a race, not a
    // state. (Caught by the escape battery, which fires calls back to back.)
    st.end();

    if let Err(e) = call::report(rt, st, &call_id, &finished) {
        let _ = rt.events.send(Event::Error {
            session: Some(st.id),
            code: e.code().to_string(),
            message: e.to_string(),
        });
    }
}

/// A session's `background.jsonl`, in the store beside its transcript.
///
/// Its own handle on the files, never the database's lock: a record is
/// written when a task ends, and that can be a session's last owner letting
/// go of it (`SessionState` stops its tasks on drop) wherever that happens.
struct BackgroundJournal {
    store: crate::store::jsonl::JsonlStore,
    session: i64,
}

impl crate::session::background::BackgroundJournal for BackgroundJournal {
    fn append(&self, record: &crate::session::background::BackgroundRecord) {
        let _ = self.store.append_background(self.session, record);
    }

    fn read(&self) -> Vec<crate::session::background::BackgroundRecord> {
        self.store.read_background(self.session).unwrap_or_default()
    }
}

struct EngineNotifier {
    rt: Runtime,
    state: std::sync::Weak<SessionState>,
}

impl crate::session::background::SessionWakeNotifier for EngineNotifier {
    fn notify(&self, text: String) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        if state.background.is_stopped() {
            return;
        }
        if !text.starts_with("<system_notification>\nSub-agent ") {
            let summary = text
                .strip_prefix("<system_notification>")
                .and_then(|rest| rest.split("</system_notification>").next())
                .unwrap_or_else(|| text.lines().next().unwrap_or(""))
                .trim();
            let is_warn = summary.contains("Failed")
                || summary.contains("Lost;")
                || summary.contains("Waiting;");
            crate::session::log::record(
                &self.rt,
                state.id,
                if is_warn {
                    crate::proto::LogLevel::Warn
                } else {
                    crate::proto::LogLevel::Info
                },
                "background",
                if summary.contains("Lost;") {
                    "task_lost"
                } else if summary.contains("Waiting;") {
                    "task_waiting"
                } else {
                    "task_ended"
                },
                if summary.is_empty() {
                    "Background task notification raised.".to_string()
                } else {
                    summary.to_string()
                },
                Some(json!({ "text": text })),
            );
        }
        let admitted = state.admit(|| {
            Ok(crate::session::Queued {
                manual_shell: false,
                text: text.clone(),
                media: Vec::new(),
                committed: None,
                origin: crate::session::Origin::Rune,
                arrived_at: std::time::Instant::now(),
            })
        });
        match admitted {
            Ok(crate::session::Admitted::Began(busy)) => {
                let rt = self.rt.clone();
                std::thread::spawn(move || {
                    let _busy = busy;
                    let _ = crate::session::turn::run_notification(&rt, &state, &text);
                });
            }
            Ok(crate::session::Admitted::Backlog(busy)) => {
                let rt = self.rt.clone();
                std::thread::spawn(move || {
                    let _busy = busy;
                    let _ = crate::session::turn::run_queued(&rt, &state);
                });
            }
            // The work in progress hands it to the model with its next
            // request; the person sees it now.
            Ok(crate::session::Admitted::Queued) => {
                let _ = self.rt.events.send(Event::Notification {
                    session: state.id,
                    text,
                    at: crate::store::now_ms(),
                });
            }
            Err(_) => {}
        }
    }

    fn withdraw(&self, text: &str) -> bool {
        let Some(state) = self.state.upgrade() else {
            return false;
        };
        if state.withdraw_queued(text) {
            let _ = self.rt.events.send(Event::NotificationWithdrawn {
                session: state.id,
                text: text.to_string(),
            });
            true
        } else {
            false
        }
    }

    fn queued(&self) -> usize {
        self.state
            .upgrade()
            .map_or(0, |state| state.queued_from_rune())
    }

    fn waiting(&self) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let rt = self.rt.clone();
        std::thread::spawn(move || {
            // Whoever holds the session now takes the queue at its own next
            // decision point; only a free session is taken here.
            if let Some(busy) = state.begin_guarded() {
                let _busy = busy;
                let _ = crate::session::turn::run_queued(&rt, &state);
            }
        });
    }

    fn changed(&self) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let (running, tasks) = state.background.snapshot();
        let _ = self.rt.events.send(Event::BackgroundTasks {
            session: state.id,
            running,
            tasks,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sweep finds scratch inside each project's folder and reads each
    /// session's lease under the same root the store keeps it: an open
    /// session's scratch survives however old it looks, an abandoned one goes.
    #[test]
    fn the_sweep_spares_an_open_sessions_scratch_and_clears_an_abandoned_one() {
        let home = std::env::temp_dir()
            .join("rune-test")
            .join(format!("scratch-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let project = home.join("work/p");
        std::fs::create_dir_all(&project).unwrap();
        let folder = crate::project::open(&home, &project).unwrap();
        let open = folder.join("scratch/7");
        let abandoned = folder.join("scratch/8");
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for dir in [&open, &abandoned] {
            std::fs::create_dir_all(dir).unwrap();
            crate::platform::fixture::set_modified(dir, hour_ago).unwrap();
        }
        let _lease =
            crate::lock::shared(&home.join("run/session_7.lock"), crate::lock::Wait::Yes).unwrap();
        sweep_stale_scratch(&home, std::time::Duration::from_secs(60));
        assert!(open.is_dir(), "an open session's scratch is in use");
        assert!(
            !abandoned.exists(),
            "an abandoned session's scratch is cleared"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    fn scratch_home(name: &str) -> (PathBuf, PathBuf) {
        let home = std::env::temp_dir()
            .join("rune-test")
            .join(format!("scratch-close-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let project = home.join("work/p");
        std::fs::create_dir_all(&project).unwrap();
        let folder = crate::project::open(&home, &project).unwrap();
        (home, folder.join("scratch"))
    }

    /// Owner 2026-10-09: a closed session's scratch goes — exactly its own
    /// folder: the parent and every other session's stay.
    #[test]
    fn a_closed_sessions_scratch_goes_and_nothing_beside_it() {
        let (home, scratch) = scratch_home("closed");
        std::fs::create_dir_all(scratch.join("7/deep/er")).unwrap();
        std::fs::write(scratch.join("7/deep/er/file"), "x").unwrap();
        std::fs::create_dir_all(scratch.join("8")).unwrap();
        std::fs::write(scratch.join("8/other"), "y").unwrap();
        assert!(remove_scratch_if_closed(&home, &scratch.join("7"), 7));
        assert!(!scratch.join("7").exists());
        assert_eq!(
            std::fs::read_to_string(scratch.join("8/other")).unwrap(),
            "y"
        );
        let left: Vec<_> = std::fs::read_dir(&scratch)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left, ["8"], "nothing left on its way out");
        // Gone already: nothing to do, and nothing else is touched.
        assert!(!remove_scratch_if_closed(&home, &scratch.join("7"), 7));
        assert!(scratch.join("8/other").is_file());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A session still open anywhere keeps its scratch: its lease held by
    /// another process, or its host's lock held — as a host holds it across
    /// the `exec` of an upgrade while its background tasks run on.
    #[test]
    fn a_session_held_anywhere_keeps_its_scratch() {
        let (home, scratch) = scratch_home("held");
        std::fs::create_dir_all(scratch.join("7")).unwrap();
        {
            let _lease = crate::lock::shared(
                &crate::store::run_files::lease(&home, 7),
                crate::lock::Wait::Yes,
            )
            .unwrap();
            assert!(!remove_scratch_if_closed(&home, &scratch.join("7"), 7));
            assert!(scratch.join("7").is_dir());
        }
        {
            let _host = crate::lock::exclusive(
                &crate::store::run_files::host_lock(&home, 7),
                crate::lock::Wait::Yes,
            )
            .unwrap();
            assert!(!remove_scratch_if_closed(&home, &scratch.join("7"), 7));
            assert!(scratch.join("7").is_dir());
        }
        assert!(remove_scratch_if_closed(&home, &scratch.join("7"), 7));
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A link in a scratch folder's place is removed as a link: what it points
    /// at is not Rune's to delete.
    #[test]
    fn a_link_in_a_scratch_folders_place_is_never_followed() {
        let (home, scratch) = scratch_home("link");
        let outside = home.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("precious"), "keep").unwrap();
        std::fs::create_dir_all(&scratch).unwrap();
        crate::platform::fixture::symlink(&outside, scratch.join("7")).unwrap();
        assert!(remove_scratch_if_closed(&home, &scratch.join("7"), 7));
        assert!(std::fs::symlink_metadata(scratch.join("7")).is_err());
        assert_eq!(
            std::fs::read_to_string(outside.join("precious")).unwrap(),
            "keep"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A folder left on its way out by a process that died is cleared at the
    /// next start, whatever its age.
    #[test]
    fn the_sweep_clears_a_folder_left_on_its_way_out() {
        let (home, scratch) = scratch_home("leaving");
        let leaving = scratch.join(format!("{LEAVING}7-1-2"));
        std::fs::create_dir_all(leaving.join("a")).unwrap();
        std::fs::create_dir_all(scratch.join("8")).unwrap();
        sweep_stale_scratch(&home, std::time::Duration::from_secs(3600));
        assert!(!leaving.exists());
        assert!(scratch.join("8").is_dir(), "a young scratch stays");
        let _ = std::fs::remove_dir_all(&home);
    }

    struct TestEngine {
        root: PathBuf,
        engine: Engine,
        events: Receiver<Event>,
        next_id: u64,
    }

    impl TestEngine {
        fn new(tag: &str, providers: Vec<crate::settings::ProviderConfig>) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let root = std::env::temp_dir()
                .join("rune-test")
                .join(format!("engine-{tag}-{}-{seq}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let data_dir = root.join("data");
            std::fs::create_dir_all(&data_dir).unwrap();
            let db_path = root.join("home/rune.db");
            let provider = Arc::new(crate::provider::scripted::Scripted::new(Vec::new()));
            let cfg = Config::at(db_path, data_dir, provider).unwrap();
            if !providers.is_empty() {
                let mut s = panic::lock(&cfg.settings);
                for p in providers {
                    s.providers.add(p).unwrap();
                }
            }
            let (engine, events) = Engine::start(cfg).unwrap();
            Self {
                root,
                engine,
                events,
                next_id: 1,
            }
        }

        fn project(&self, name: &str) -> String {
            let dir = self.root.join("work").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            crate::platform::canonical(&dir)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        }

        fn send(&mut self, build: impl FnOnce(u64) -> Command) -> (Value, Vec<Event>) {
            let id = self.next_id;
            self.next_id += 1;
            self.engine.handle(build(id));
            let mut seen = Vec::new();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let remaining = deadline
                    .checked_duration_since(std::time::Instant::now())
                    .expect("timed out waiting for engine ack");
                let ev = self.events.recv_timeout(remaining).unwrap();
                match &ev {
                    Event::Ack {
                        id: got,
                        ok,
                        error,
                        data,
                    } if *got == id => {
                        assert!(
                            *ok,
                            "command {id} failed: {}",
                            error.as_deref().unwrap_or("unknown")
                        );
                        return (data.clone().unwrap_or(Value::Null), seen);
                    }
                    _ => seen.push(ev),
                }
            }
        }
    }

    impl Drop for TestEngine {
        fn drop(&mut self) {
            self.engine.shutdown();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn model_with_efforts(id: &str) -> crate::settings::providers::ModelInfo {
        crate::settings::providers::ModelInfo {
            id: id.into(),
            thinking: true,
            efforts: vec!["low".into(), "medium".into(), "high".into()],
            known: vec!["thinking".into(), "efforts".into()],
            max_output: Some(32_768),
            ..Default::default()
        }
    }

    fn openai_provider(
        name: &str,
        models: Vec<crate::settings::providers::ModelInfo>,
    ) -> crate::settings::ProviderConfig {
        let mut p = crate::settings::providers::preset("openai")
            .unwrap()
            .build("");
        p.name = name.into();
        p.secret = None;
        p.models = models;
        p
    }

    /// A prompt a promotion commits is consumed from the session's composer,
    /// and the project's draft does not hand the same words back. Whatever
    /// survives either store is painted back in front of Enter, and the next
    /// Enter sends the message a second time (the owner's duplicate turn,
    /// 2026-12-24).
    #[test]
    fn a_promoted_prompt_is_consumed_and_not_handed_back() {
        let provider = openai_provider("p1", vec![model_with_efforts("model-x")]);
        let mut t = TestEngine::new("prompt-consume", vec![provider]);
        let project = t.project("app");

        let file = std::env::temp_dir().join(format!("rune-consume-{}.jpg", std::process::id()));
        std::fs::write(&file, [0xFFu8, 0xD8, 0xFF, 0xD9]).unwrap();
        let attachment = crate::media::Attachment::at(&file).expect("attachment reads");

        let (opened, _) = t.send(|id| Command::DraftOpen {
            id,
            project: project.clone(),
            token: None,
        });
        let mut draft: crate::store::drafts::Draft =
            serde_json::from_value(opened["draft"].clone()).unwrap();
        draft.composer.settings.provider = "p1".into();
        draft.composer.settings.model = "model-x".into();
        draft.composer.text = "promote this prompt".into();
        draft.composer.attachments = vec![attachment.path.clone()];

        let (saved, _) = t.send(|id| Command::DraftSave {
            id,
            draft: Box::new(draft.clone()),
            base: draft.composer.revision,
            composer: Box::new(draft.composer.clone()),
        });
        let draft: crate::store::drafts::Draft =
            serde_json::from_value(saved["draft"].clone()).unwrap();

        let (promo, _) = t.send(|id| Command::DraftPromote {
            id,
            draft: Box::new(draft.clone()),
        });
        let session = promo["session"]
            .as_i64()
            .expect("promotion names its session");
        let token = promo["promotion"]
            .as_str()
            .expect("promotion carries its token")
            .to_string();
        t.send(|id| Command::PromptCommitted { id, session, token });

        // The turn stores the message and consumes the composer on its own
        // thread; wait for it instead of assuming the order.
        let mut stored = String::from("never read");
        for _ in 0..300 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            let (value, _) = t.send(|id| Command::ComposerGet { id, session });
            stored = value["composer"]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            if stored.is_empty() {
                break;
            }
        }
        assert!(
            stored.is_empty(),
            "the session composer kept the sent prompt: {stored:?}"
        );

        let (after, _) = t.send(|id| Command::DraftOpen {
            id,
            project: project.clone(),
            token: None,
        });
        let after: crate::store::drafts::Draft =
            serde_json::from_value(after["draft"].clone()).unwrap();
        assert!(
            after.composer.text.trim().is_empty(),
            "the project draft handed the sent prompt back: {:?}",
            after.composer.text
        );
        assert!(
            after.composer.attachments.is_empty(),
            "the project draft handed the sent attachment back: {:?}",
            after.composer.attachments
        );

        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn session_branch_rename_emits_event_and_session_list_orders_active_first() {
        let mut t = TestEngine::new("branch-rename", Vec::new());
        let project = t.project("app");
        let (opened, _) = t.send(|id| Command::SessionOpen {
            id,
            project: project.clone(),
            fresh: true,
        });
        let session = opened["session"].as_i64().unwrap();
        {
            use crate::store::sessions::{NewMessage, Role};
            let db = panic::lock(&t.engine.rt.db);
            db.append_message(session, NewMessage::plain(1, Role::User, "turn 1"))
                .unwrap();
            db.append_message(session, NewMessage::plain(1, Role::Assistant, "ans 1"))
                .unwrap();
            db.append_message(session, NewMessage::plain(2, Role::User, "turn 2"))
                .unwrap();
            db.append_message(session, NewMessage::plain(2, Role::Assistant, "ans 2"))
                .unwrap();
            db.create_safe_branch_and_rewind(session, 1).unwrap();
        }

        let (list1, _) = t.send(|id| Command::SessionList {
            id,
            project: Some(project.clone()),
        });
        let s1 = &list1["sessions"][0];
        assert_eq!(s1["active_branch"], json!("main"));
        assert_eq!(s1["branches"][0]["branch_id"], json!("main"));
        assert_eq!(s1["branches"][0]["label"], json!("current"));
        assert_eq!(s1["branches"][0]["active"], json!(true));
        assert_eq!(s1["branches"][1]["branch_id"], json!("b1"));

        let (renamed, seen) = t.send(|id| Command::SessionBranchRename {
            id,
            session,
            branch: "b1".into(),
            label: "  fix auth\nignored  ".into(),
        });
        assert_eq!(renamed["renamed"], json!(true));
        assert_eq!(renamed["branch"], json!("b1"));
        assert_eq!(renamed["label"], json!("fix auth"));
        assert_eq!(renamed["active_branch"], json!("main"));
        assert!(seen.iter().any(|ev| matches!(
            ev,
            Event::SessionBranchChanged {
                session: s,
                branch,
                label: Some(lbl),
                active_branch: Some(active),
            } if *s == session && branch == "b1" && lbl == "fix auth" && active == "main"
        )));

        t.send(|id| Command::SessionResume {
            id,
            session,
            project: None,
            branch: Some("b1".into()),
        });
        let (list2, _) = t.send(|id| Command::SessionList {
            id,
            project: Some(project),
        });
        let s2 = &list2["sessions"][0];
        assert_eq!(s2["active_branch"], json!("b1"));
        assert_eq!(s2["branches"][0]["branch_id"], json!("b1"));
        assert_eq!(s2["branches"][0]["label"], json!("fix auth"));
        assert_eq!(s2["branches"][0]["active"], json!(true));
        assert_eq!(s2["branches"][1]["branch_id"], json!("main"));
        assert_eq!(s2["branches"][1]["label"], json!("current"));
    }

    #[test]
    fn draft_check_reports_generation_revision_and_promoted_session() {
        let mut t = TestEngine::new("draft-check", Vec::new());
        let project = t.project("app");

        let (open_a, _) = t.send(|id| Command::DraftOpen {
            id,
            project: project.clone(),
            token: None,
        });
        let draft_a: crate::store::drafts::Draft =
            serde_json::from_value(open_a["draft"].clone()).unwrap();
        let (open_b, _) = t.send(|id| Command::DraftOpen {
            id,
            project: project.clone(),
            token: None,
        });
        let draft_b: crate::store::drafts::Draft =
            serde_json::from_value(open_b["draft"].clone()).unwrap();

        let (chk0, _) = t.send(|id| Command::DraftCheck {
            id,
            draft: Box::new(draft_b.clone()),
        });
        assert_eq!(chk0["generation"], json!(0));
        assert_eq!(chk0["revision"], json!(0));
        assert!(chk0["session"].is_null());

        let mut comp_a = draft_a.composer.clone();
        comp_a.text = "shared draft words".into();
        let (saved_a, _) = t.send(|id| Command::DraftSave {
            id,
            draft: Box::new(draft_a.clone()),
            base: 0,
            composer: Box::new(comp_a),
        });
        assert_eq!(saved_a["draft"]["composer"]["revision"], json!(1));

        let (chk1, _) = t.send(|id| Command::DraftCheck {
            id,
            draft: Box::new(draft_b.clone()),
        });
        assert_eq!(chk1["generation"], json!(0));
        assert_eq!(chk1["revision"], json!(1));
        assert!(chk1["session"].is_null());

        let (resync_b, _) = t.send(|id| Command::DraftOpen {
            id,
            project: project.clone(),
            token: Some(draft_b.token.clone()),
        });
        let synced_b: crate::store::drafts::Draft =
            serde_json::from_value(resync_b["draft"].clone()).unwrap();
        assert_eq!(synced_b.composer.text, "shared draft words");
        assert_eq!(synced_b.composer.revision, 1);

        let (promoted, _) = t.send(|id| Command::DraftPromote {
            id,
            draft: Box::new(synced_b),
        });
        let promoted_id = promoted["session"].as_i64().unwrap();

        let (chk2, _) = t.send(|id| Command::DraftCheck {
            id,
            draft: Box::new(draft_a),
        });
        assert_eq!(chk2["generation"], json!(1));
        assert_eq!(chk2["revision"], json!(0));
        assert_eq!(chk2["session"], json!(promoted_id));
    }

    #[test]
    fn draft_and_session_views_carry_the_mentionable_skill_names() {
        let mut t = TestEngine::new("skill-names-view", Vec::new());
        let project = t.project("skill-names");

        // A draft answers with the names an @mention can resolve to before any
        // session exists: the composer needs them to paint mentions truthfully.
        let (draft, _) = t.send(|id| Command::DraftOpen {
            id,
            project: project.clone(),
            token: None,
        });
        let draft_skills = draft["skills"]
            .as_array()
            .expect("DraftOpen carries a skills array");
        assert!(
            draft_skills.iter().all(|v| v.is_string()),
            "skill names are plain strings: {draft_skills:?}"
        );

        // A session's view carries the same catalogue the engine resolves
        // against, so both screens agree on what is blue.
        let (opened, _) = t.send(|id| Command::SessionOpen {
            id,
            project: project.clone(),
            fresh: true,
        });
        let session = opened["session"].as_i64().expect("session id");
        let (view, _) = t.send(|id| Command::SessionView { id, session });
        let view_skills = view["skills"]
            .as_array()
            .expect("SessionView carries a skills array");
        assert_eq!(
            view_skills, draft_skills,
            "draft and session answer with the same catalogue"
        );
    }
    #[test]
    fn settings_for_fresh_inherits_global_last_settings_across_sessions_drafts_and_projects() {
        let p = openai_provider(
            "p1",
            vec![model_with_efforts("model-x"), model_with_efforts("model-a")],
        );
        let mut t = TestEngine::new("fresh-global", vec![p]);
        let p1 = t.project("proj1");
        let p2 = t.project("proj2");
        let p3 = t.project("proj3");

        // 1. Session in proj1 selects model-a and sets temperature=0.25.
        let (opened1, _) = t.send(|id| Command::SessionOpen {
            id,
            project: p1.clone(),
            fresh: true,
        });
        let s1 = opened1["session"].as_i64().unwrap();
        t.send(|id| Command::SettingsSelect {
            id,
            session: s1,
            provider: "p1".into(),
            model: "model-a".into(),
            custom: false,
        });
        t.send(|id| Command::SettingsSet {
            id,
            session: s1,
            key: "temperature".into(),
            value: "0.25".into(),
        });

        // 2. DraftOpen in proj2 (cross-project) inherits model-a + temperature=0.25.
        let (d_open2, _) = t.send(|id| Command::DraftOpen {
            id,
            project: p2.clone(),
            token: None,
        });
        assert_eq!(d_open2["settings"]["settings"]["model"], json!("model-a"));
        assert_eq!(d_open2["settings"]["settings"]["temperature"], json!(0.25));

        // 3. DraftSettings in proj2 switches to model-x and sets temperature=0.6 & thinking=false.
        let mut draft2: crate::store::drafts::Draft =
            serde_json::from_value(d_open2["draft"].clone()).unwrap();
        let (ds1, _) = t.send(|id| Command::DraftSettings {
            id,
            draft: Box::new(draft2.clone()),
            key: Some("model".into()),
            value: "model-x".into(),
            provider: Some("p1".into()),
            custom: false,
        });
        draft2.composer.settings = serde_json::from_value(ds1["settings"].clone()).unwrap();
        let (ds2, _) = t.send(|id| Command::DraftSettings {
            id,
            draft: Box::new(draft2.clone()),
            key: Some("temperature".into()),
            value: "0.6".into(),
            provider: None,
            custom: false,
        });
        draft2.composer.settings = serde_json::from_value(ds2["settings"].clone()).unwrap();
        t.send(|id| Command::DraftSettings {
            id,
            draft: Box::new(draft2),
            key: Some("thinking".into()),
            value: "false".into(),
            provider: None,
            custom: false,
        });

        // 4. Fresh SessionOpen in proj3 inherits the draft's global_last_settings.
        let (opened3, _) = t.send(|id| Command::SessionOpen {
            id,
            project: p3,
            fresh: true,
        });
        assert_eq!(opened3["settings"]["settings"]["model"], json!("model-x"));
        assert_eq!(opened3["settings"]["settings"]["temperature"], json!(0.6));
        assert_eq!(opened3["settings"]["settings"]["thinking"], json!(false));

        // 5. Alt+C on active model-x updates global_last_settings cross-project for DraftOpen in proj1.
        let mut updated_x = model_with_efforts("model-x");
        updated_x.max_output = Some(8192);
        updated_x.reasoning_enabled = Some(true);
        updated_x.default_effort = Some("high".into());
        t.send(|id| Command::ProviderConfigureModel {
            id,
            provider: "p1".into(),
            model: Box::new(updated_x),
        });

        let (d_open1, _) = t.send(|id| Command::DraftOpen {
            id,
            project: p1,
            token: None,
        });
        assert_eq!(d_open1["settings"]["settings"]["model"], json!("model-x"));
        assert_eq!(d_open1["settings"]["settings"]["max_output"], json!(8192));
        assert_eq!(d_open1["settings"]["settings"]["thinking"], json!(true));
        assert_eq!(d_open1["settings"]["settings"]["effort"], json!("high"));
    }

    #[test]
    fn alt_c_updates_model_settings_even_when_model_is_inactive() {
        let p = openai_provider(
            "p1",
            vec![
                model_with_efforts("model-active"),
                model_with_efforts("model-inactive"),
            ],
        );
        let mut t = TestEngine::new("altc-inactive", vec![p]);
        let proj = t.project("app");

        let (opened, _) = t.send(|id| Command::SessionOpen {
            id,
            project: proj.clone(),
            fresh: true,
        });
        let session = opened["session"].as_i64().unwrap();
        assert_eq!(
            opened["settings"]["settings"]["model"],
            json!("model-active")
        );

        let mut inactive_cfg = model_with_efforts("model-inactive");
        inactive_cfg.reasoning_enabled = Some(true);
        inactive_cfg.default_effort = Some("high".into());
        inactive_cfg.max_output = Some(12_345);
        t.send(|id| Command::ProviderConfigureModel {
            id,
            provider: "p1".into(),
            model: Box::new(inactive_cfg),
        });

        // Persisted in model_settings even though no open session had it active.
        let stored_json = panic::lock(&t.engine.rt.db)
            .get_model_settings_json("p1", "model-inactive")
            .unwrap()
            .expect("inactive model settings must be persisted");
        let stored: ModelSettings = serde_json::from_str(&stored_json).unwrap();
        assert!(stored.thinking);
        assert_eq!(stored.effort.as_deref(), Some("high"));
        assert_eq!(stored.max_output, Some(12_345));

        // Active session and fresh sessions are NOT hijacked to the inactive model.
        let (fresh_open, _) = t.send(|id| Command::SessionOpen {
            id,
            project: proj,
            fresh: true,
        });
        assert_eq!(
            fresh_open["settings"]["settings"]["model"],
            json!("model-active")
        );

        // Switching to model-inactive later picks up the Alt+C model_settings.
        let (switched, _) = t.send(|id| Command::SettingsSelect {
            id,
            session,
            provider: "p1".into(),
            model: "model-inactive".into(),
            custom: false,
        });
        assert_eq!(switched["settings"]["thinking"], json!(true));
        assert_eq!(switched["settings"]["effort"], json!("high"));
        assert_eq!(switched["settings"]["max_output"], json!(12_345));
    }

    #[test]
    fn model_switch_round_trip_x_set_y_to_a_back_to_x_preserves_y_exactly() {
        let p = openai_provider(
            "p1",
            vec![model_with_efforts("model-x"), model_with_efforts("model-a")],
        );
        let mut t = TestEngine::new("round-trip-xyax", vec![p]);
        let proj = t.project("app");

        let (opened, _) = t.send(|id| Command::SessionOpen {
            id,
            project: proj,
            fresh: true,
        });
        let session = opened["session"].as_i64().unwrap();

        // Pin the starting model: a fresh session defaults to whichever model
        // the reloaded catalogue lists first, not necessarily model-x.
        let (pinned, _) = t.send(|id| Command::SettingsSelect {
            id,
            session,
            provider: "p1".into(),
            model: "model-x".into(),
            custom: false,
        });
        assert_eq!(pinned["settings"]["model"], json!("model-x"));

        for (key, value) in [
            ("effort", "high"),
            ("temperature", "0.33"),
            ("top_p", "0.85"),
            ("max_output", "4096"),
            ("stop", "END,HALT"),
        ] {
            t.send(|id| Command::SettingsSet {
                id,
                session,
                key: key.into(),
                value: value.into(),
            });
        }

        // Switch to model-a: must use A's settings, not X's Y.
        let (on_a, _) = t.send(|id| Command::SettingsSelect {
            id,
            session,
            provider: "p1".into(),
            model: "model-a".into(),
            custom: false,
        });
        assert_eq!(on_a["settings"]["model"], json!("model-a"));
        assert_eq!(on_a["settings"]["effort"], json!("low"));
        assert!(on_a["settings"]["temperature"].is_null());
        assert!(on_a["settings"]["top_p"].is_null());
        assert!(on_a["settings"]["max_output"].is_null());

        // Switch back to model-x: Y must be preserved identically.
        let (back_x, _) = t.send(|id| Command::SettingsSelect {
            id,
            session,
            provider: "p1".into(),
            model: "model-x".into(),
            custom: false,
        });
        let xs = &back_x["settings"];
        assert_eq!(xs["model"], json!("model-x"));
        assert_eq!(xs["thinking"], json!(true));
        assert_eq!(xs["effort"], json!("high"));
        assert_eq!(xs["temperature"], json!(0.33));
        assert_eq!(xs["top_p"], json!(0.85));
        assert_eq!(xs["max_output"], json!(4096));
        assert_eq!(xs["stop"], json!(["END", "HALT"]));
    }

    #[test]
    fn withdrawing_a_queued_notification_emits_withdrawn_once() {
        let mut t = TestEngine::new("notification-withdrawn", Vec::new());
        let project = t.project("app");
        let opened = t.engine.open(&project).unwrap();
        let state = opened.state;
        let session = state.id;
        let text = "<system_notification>\nSub-agent web-es finished\n</system_notification>";
        state.requeue_front(vec![crate::session::Queued {
            manual_shell: false,
            text: text.into(),
            media: Vec::new(),
            committed: None,
            origin: crate::session::Origin::Rune,
            arrived_at: std::time::Instant::now(),
        }]);
        while t.events.try_recv().is_ok() {}

        let notifier = EngineNotifier {
            rt: t.engine.rt.clone(),
            state: Arc::downgrade(&state),
        };
        use crate::session::background::SessionWakeNotifier as _;
        assert!(
            notifier.withdraw(text),
            "the queued notification must be taken back"
        );
        let ev = t
            .events
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("withdrawn event must reach the stream");
        assert!(
            matches!(&ev, Event::NotificationWithdrawn { session: s, text: held } if *s == session && held == text),
            "unexpected event: {ev:?}"
        );
        // Nothing is left in the queue: a second withdraw is a no-op with no event.
        assert!(!notifier.withdraw(text));
        assert!(t.events.try_recv().is_err());
    }

    #[test]
    fn provider_selection_and_model_specs_match_exact_case() {
        let p = openai_provider("Abc", vec![model_with_efforts("m1")]);
        let mut t = TestEngine::new("provider-case-exact", vec![p]);
        let project = t.project("app");
        let opened = t.engine.open(&project).unwrap();
        let session = opened.state.id;

        t.engine.handle(Command::SettingsSelect {
            id: 700,
            session,
            provider: "abc".into(),
            model: "m1".into(),
            custom: false,
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let error = loop {
            let remaining = deadline
                .checked_duration_since(std::time::Instant::now())
                .expect("timed out waiting for settings ack");
            match t.events.recv_timeout(remaining).unwrap() {
                Event::Ack {
                    id: 700,
                    ok: false,
                    error,
                    ..
                } => break error.unwrap_or_default(),
                Event::Ack {
                    id: 700, ok: true, ..
                } => panic!("wrong-case provider was accepted"),
                _ => {}
            }
        };
        assert!(error.contains("not configured"), "{error}");

        // Exact case works, and a model spec with wrong-case provider fails.
        t.send(|id| Command::SettingsSelect {
            id,
            session,
            provider: "Abc".into(),
            model: "m1".into(),
            custom: false,
        });
        let wrong_spec = t.engine.handle(Command::SettingsSet {
            id: 701,
            session,
            key: "model".into(),
            value: "abc:m1".into(),
        });
        // SettingsSet is acknowledged asynchronously; wait for its refusal.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut refused = false;
        while std::time::Instant::now() < deadline {
            let Ok(ev) = t.events.recv_timeout(std::time::Duration::from_millis(200)) else {
                continue;
            };
            if let Event::Ack {
                id: 701, ok, error, ..
            } = ev
            {
                assert!(!ok);
                assert!(
                    error.unwrap_or_default().contains("not configured"),
                    "wrong-case provider spec must fail"
                );
                refused = true;
                break;
            }
        }
        assert!(
            refused,
            "model spec with wrong-case provider must be refused"
        );
        let _ = wrong_spec;
    }

    #[test]
    fn skill_mention_injects_full_prompt_at_send_without_a_notice_box() {
        use crate::store::sessions::{ContextKind, Role};
        let mut t = TestEngine::new("skill-mention-send", Vec::new());
        let project = t.project("app");
        let skill_dir = std::path::Path::new(&project).join(".rune/skills/demo");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo\ndescription: Demo skill\n---\nFollow the demo steps.\n",
        )
        .unwrap();
        let opened = t.engine.open(&project).unwrap();
        let session = opened.state.id;
        let skill_id = opened.state.capabilities.select_skill("demo").unwrap().id;
        crate::session::turn::persist_prompt(
            &t.engine.rt,
            &opened.state,
            "please use @demo now",
            &[],
            false,
            None,
        )
        .unwrap();
        let rows = panic::lock(&t.engine.rt.db)
            .history_shared(session)
            .unwrap();
        let skill_idx = rows
            .iter()
            .position(|row| {
                row.context
                    .as_ref()
                    .is_some_and(|meta| meta.kind == ContextKind::Skill)
            })
            .expect("the @demo mention must inject a skill context row");
        let skill_row = &rows[skill_idx];
        assert_eq!(
            skill_row.context.as_ref().unwrap().name.as_deref(),
            Some(skill_id.as_str())
        );
        assert!(skill_row.content.contains("Follow the demo steps."));
        let user_idx = rows
            .iter()
            .position(|row| row.role == Role::User && row.content == "please use @demo now")
            .unwrap();
        assert!(
            skill_idx < user_idx,
            "skill context must be stored before the user message"
        );

        // Removing the mention (or leaving an incomplete token) injects nothing.
        crate::session::turn::persist_prompt(
            &t.engine.rt,
            &opened.state,
            "please use @dem now",
            &[],
            false,
            None,
        )
        .unwrap();
        let rows = panic::lock(&t.engine.rt.db)
            .history_shared(session)
            .unwrap();
        assert_eq!(
            rows.iter()
                .filter(|row| row
                    .context
                    .as_ref()
                    .is_some_and(|meta| meta.kind == ContextKind::Skill))
                .count(),
            1,
            "only the complete @demo mention injects"
        );
        assert!(
            t.events.try_recv().is_err()
                || !std::iter::from_fn(|| t.events.try_recv().ok()).any(|ev| matches!(
                    ev,
                    Event::Context { kind, .. } if kind == "skill"
                )),
            "skill injection must not emit the removed notice-box event"
        );
    }

    #[test]
    fn inject_skill_mentions_warns_and_continues_when_a_skill_file_cannot_be_read() {
        let mut t = TestEngine::new("skill-mention-broken", Vec::new());
        let project = t.project("app");
        let broken_dir = std::path::Path::new(&project).join(".rune/skills/broken");
        let ok_dir = std::path::Path::new(&project).join(".rune/skills/good");
        std::fs::create_dir_all(&broken_dir).unwrap();
        std::fs::create_dir_all(&ok_dir).unwrap();
        std::fs::write(
            broken_dir.join("SKILL.md"),
            "---\nname: broken\ndescription: Broken skill\n---\nOld body.\n",
        )
        .unwrap();
        std::fs::write(
            ok_dir.join("SKILL.md"),
            "---\nname: good\ndescription: Good skill\n---\nGood body.\n",
        )
        .unwrap();
        let opened = t.engine.open(&project).unwrap();
        let session = opened.state.id;
        // Remove the discovered skill's SKILL.md so mentioned_skill fails at send time.
        std::fs::remove_file(broken_dir.join("SKILL.md")).unwrap();

        // Must not panic or return Err; @good after @broken still injects.
        crate::session::turn::inject_skill_mentions(
            &t.engine.rt,
            &opened.state,
            "use @broken and @good",
            1,
        );
        let rows = panic::lock(&t.engine.rt.db)
            .history_shared(session)
            .unwrap();
        assert!(
            rows.iter().any(|r| r.content.contains("Good body.")),
            "subsequent valid skill must still inject when an earlier mention fails"
        );
    }
}
