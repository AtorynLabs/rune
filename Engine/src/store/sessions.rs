//! Conversation rows: sessions, messages, and the record of every tool call.
//!
//! History is stored in the shape the loop needs to rebuild a request — role,
//! content, and the tool-call identity that ties a result back to its call.

use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{now_ms, Db};
use crate::error::{Error, Result};

#[derive(Debug, Clone, Serialize)]
pub struct Session {
    pub id: i64,
    pub project: String,
    pub title: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    /// Permission mode, as stored. `ask` unless the user chose otherwise.
    pub mode: String,
    pub active_seconds: i64,
    pub model: Option<String>,
    #[serde(default)]
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
    Tool,
    Error,
    /// Written by Rune, never by the user: the context a session opens with,
    /// a status update, a background notification. Sent to the model in the
    /// user's turn — no provider has another place for it mid-conversation —
    /// but never read as the user's words: the permission classifier and the
    /// history a frontend draws both tell it apart by this role.
    Context,
}

impl Role {
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
            Role::Error => "error",
            Role::Context => "context",
        }
    }

    pub fn parse(s: &str) -> Role {
        match s {
            "user" => Role::User,
            "tool" => Role::Tool,
            "error" => Role::Error,
            "context" => Role::Context,
            _ => Role::Assistant,
        }
    }
}

/// What a [`Role::Context`] row is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextKind {
    /// The observed input/result of one user-authorized shell submission.
    ManualShell,
    /// What the session opens with: the memory index, `AGENTS.md`, the skill
    /// catalogue and the status. Sent before the first request it was taken for.
    Session,
    /// Status values that changed since the model was last told them.
    Status,
    /// The memory index outgrew its recall budget, or fits it again.
    Memory,
    /// A background task ended.
    Notification,
    /// The user activated a skill through Rune.
    Skill,
    /// The user ran a prompt an MCP server offers.
    McpPrompt,
    /// What the session was handed from a file — `AGENTS.md`, the memory
    /// index, the skill list — changed since the model read it.
    ContextUpdate,
    /// The user put files back the way they were before a turn (undo).
    Restore,
    /// The agent's own plan, handed back between calls so it does not drift
    /// from it. Ephemeral guidance, like a loop warning: dropped on
    /// compaction, never drawn.
    Plan,
}

/// The data a context row carries beside its text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextMeta {
    pub kind: ContextKind,
    /// The status values this row told the model, by name. The newest value of
    /// each name, folded over the rows the model still holds, is what it knows.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub status: std::collections::BTreeMap<String, String>,
    /// What the row is about, for a frontend that names it: a skill's id, an
    /// MCP server's id. Never read back by the engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The fingerprint of each file-born part of the context this row handed
    /// the model (`AGENTS.md`, the memory index, the skill list), by name —
    /// folded over the rows the model holds exactly like `status`
    /// (`session::context::sources_held`).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub sources: std::collections::BTreeMap<String, String>,
    /// The row in a person's words, for the frontend that shows it in the
    /// conversation (a status or context update, a restore). Never sent to
    /// the model, never read back by the engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl ContextMeta {
    pub fn new(kind: ContextKind) -> ContextMeta {
        ContextMeta {
            kind,
            status: Default::default(),
            name: None,
            sources: Default::default(),
            note: None,
        }
    }

    pub fn named(kind: ContextKind, name: impl Into<String>) -> ContextMeta {
        ContextMeta {
            name: Some(name.into()),
            ..ContextMeta::new(kind)
        }
    }
}

/// The request that owns this work, not an authorization inferred from prose.
/// A final response closes it; failures and restarts keep its source available.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Work {
    pub source: i64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub finished: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub manual_shell: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<Work>,
    pub continuation: Option<crate::provider::Continuation>,
    pub id: i64,
    pub turn: i64,
    pub role: Role,
    pub content: String,
    pub tool_call_id: Option<String>,
    pub tool_name: Option<String>,
    /// Calls this assistant message asked for. Present only on assistant rows,
    /// and only when the model asked for a tool.
    ///
    /// Parsed on the way out rather than handed over as text: a frontend
    /// rendering a transcript needs the fields, and making every reader parse
    /// the same string is how two readers end up disagreeing about it.
    pub tool_calls: Option<Value>,
    /// The model's reasoning for this message, where the provider exposed it.
    pub reasoning: Option<String>,
    /// How many tokens the model spent thinking for this message, as its
    /// provider counted them: also where it returned no thinking text
    /// (Claude Code's subscription route; owner, 2026-10-23). Absent where
    /// nobody counted, rows written before it included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_tokens: Option<u64>,
    /// Files the user attached to this turn. Empty on every other row.
    pub media: Vec<crate::media::Attachment>,
    pub created_at: i64,
    /// Present exactly on [`Role::Context`] rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextMeta>,
}

/// One entry in the audit trail: a tool the engine ran, and how it went.
///
/// `action` is the model's own one-line description, lifted from the pending
/// arguments. Full model calls live in the assistant's session.jsonl row, not
/// this bounded list; only result status/code and timing are duplicated here.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<crate::shell::ShellInfo>,
    pub id: String,
    pub turn: i64,
    pub name: String,
    pub action: String,
    /// `None` while the call is still running.
    pub ok: Option<bool>,
    /// How it ended when that is more than ok or not — `denied`, `cancelled`,
    /// `timed_out`, `backgrounded`, … — as a label for a frontend. It is not
    /// part of what the model reads, and absent on rows written before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// The Error variant's stable code, shared with the live result. Older
    /// rows did not record it: unknown stays unknown, never inferred from prose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub summary: Option<String>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
}

/// A tool call being recorded as it happens.
#[derive(Debug, Clone)]
pub struct NewToolCall<'a> {
    pub id: &'a str,
    pub turn: i64,
    pub name: &'a str,
    pub args: &'a str,
    pub started_at: i64,
}

/// What to write for one message. Separate from [`Message`] because the id and
/// timestamp are the store's to assign, not the caller's.
#[derive(Debug, Clone)]
pub struct NewMessage<'a> {
    pub manual_shell: bool,
    pub work: Option<Work>,
    pub id: Option<i64>,
    pub continuation: Option<&'a str>,
    pub turn: i64,
    pub role: Role,
    pub content: &'a str,
    pub tool_call_id: Option<&'a str>,
    pub tool_name: Option<&'a str>,
    pub tool_calls: Option<&'a str>,
    pub reasoning: Option<&'a str>,
    /// What the provider counted of the model's thinking ([`Message::thinking_tokens`]).
    pub thinking_tokens: Option<u64>,
    /// Files the user attached, as JSON — see the `media` column.
    pub media: Option<&'a str>,
    /// Required on a [`Role::Context`] row, absent on every other.
    pub context: Option<ContextMeta>,
}

impl<'a> NewMessage<'a> {
    /// An ordinary message: a role and its text.
    pub fn plain(turn: i64, role: Role, content: &'a str) -> NewMessage<'a> {
        NewMessage {
            manual_shell: false,
            work: None,
            id: None,
            continuation: None,
            turn,
            role,
            content,
            tool_call_id: None,
            tool_name: None,
            tool_calls: None,
            reasoning: None,
            thinking_tokens: None,
            media: None,
            context: None,
        }
    }

    /// A row Rune writes for the model, of `kind`.
    pub fn context(turn: i64, content: &'a str, meta: ContextMeta) -> NewMessage<'a> {
        NewMessage {
            context: Some(meta),
            ..NewMessage::plain(turn, Role::Context, content)
        }
    }
}

impl Db {
    /// A shared OS lease protects sessions owned by any engine process.
    /// Lock files stay outside session directories so deletion cannot replace
    /// the inode another process has locked.
    pub fn lease_session(&self, id: i64) -> Result<()> {
        let mut held = crate::panic::lock(&self.session_leases);
        if let std::collections::hash_map::Entry::Vacant(entry) = held.entry(id) {
            let file = crate::lock::shared(
                &self
                    .jsonl
                    .root()
                    .join("run")
                    .join(format!("session_{id}.lock")),
                crate::lock::Wait::Yes,
            )?;
            entry.insert(file);
        }
        Ok(())
    }

    pub fn create_session(&self, project: &str) -> Result<Session> {
        let ts = now_ms();
        self.conn().execute(
            "INSERT INTO sessions (project, title, created_at, updated_at, active_seconds) VALUES (?1, NULL, ?2, ?2, 0)",
            params![project, ts],
        )?;
        let id = self.conn().last_insert_rowid();
        let session = Session {
            id,
            project: project.to_string(),
            title: None,
            created_at: ts,
            updated_at: ts,
            mode: "ask".into(),
            active_seconds: 0,
            model: None,
            size_bytes: 0,
        };
        let meta = super::jsonl::SessionMeta::from(&session);
        self.jsonl.write_meta(&meta)?;
        Ok(session)
    }

    /// The newest session in `project` that nobody has ever said anything in.
    ///
    /// # Why this exists
    ///
    /// Opening a workspace inserted a row every single time, and `/new` inserted
    /// another — so a day of starting the program, changing one's mind, and
    /// starting it again left a trail of sessions with nothing in them, and the
    /// resume list was mostly empty rows. An empty session is *indistinguishable*
    /// from a fresh one: there is no state in it to carry over and nothing in it
    /// to lose. So the fresh one is the empty one, and a session row is only ever
    /// spent on a conversation somebody actually had.
    ///
    /// Emptiness is measured in messages rather than in age or title, because a
    /// message is the only thing that makes a session worth keeping apart.
    pub fn empty_session(&self, project: &str) -> Result<Option<i64>> {
        // Emptiness is judged against each session's own transcript
        // (has_any_message); the rows only say which sessions exist.
        let mut st = self
            .conn()
            .prepare("SELECT s.id FROM sessions s WHERE s.project = ?1 ORDER BY s.id DESC")?;
        let ids: Vec<i64> = st
            .query_map(params![project], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in ids {
            if !self.has_any_message(id) {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    /// Persist the session's permission mode so re-opening it does not silently
    /// drop back to a different level of trust than the user last chose.
    pub fn set_mode(&self, session: i64, mode: &str) -> Result<()> {
        let ts = now_ms();
        self.conn().execute(
            "UPDATE sessions SET mode = ?2, updated_at = ?3 WHERE id = ?1",
            params![session, mode, ts],
        )?;
        if let Some(mut meta) = self.jsonl.read_meta(session)? {
            meta.mode = mode.to_string();
            meta.updated_at = ts;
            self.jsonl.write_meta(&meta)?;
        }
        Ok(())
    }

    pub fn update_active_seconds(&self, session: i64, seconds: i64) -> Result<()> {
        let ts = now_ms();
        self.conn().execute(
            "UPDATE sessions SET active_seconds = ?2, updated_at = ?3 WHERE id = ?1",
            params![session, seconds, ts],
        )?;
        if let Some(mut meta) = self.jsonl.read_meta(session)? {
            meta.active_seconds = seconds;
            meta.updated_at = ts;
            self.jsonl.write_meta(&meta)?;
        }
        Ok(())
    }

    pub fn get_session(&self, id: i64) -> Result<Session> {
        if let Ok(Some(meta)) = self.jsonl.read_meta(id) {
            return Ok(Session::from(meta));
        }
        self.conn()
            .query_row(
                "SELECT s.id, s.project, s.title, s.created_at, s.updated_at, s.mode, s.active_seconds, s.settings,
                        (SELECT tu.model FROM token_usage tu WHERE tu.session_id = s.id AND tu.model IS NOT NULL AND tu.model != '' ORDER BY tu.id DESC LIMIT 1) AS last_model
                 FROM sessions s WHERE s.id = ?1",
                params![id],
                |r| {
                    let settings_str: Option<String> = r.get(7)?;
                    let last_model: Option<String> = r.get(8)?;
                    let model = settings_str
                        .as_deref()
                        .and_then(|raw| {
                            serde_json::from_str::<serde_json::Value>(raw)
                                .ok()
                                .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(String::from))
                        })
                        .or(last_model);
                    Ok(Session {
                        id: r.get(0)?,
                        project: r.get(1)?,
                        title: r.get(2)?,
                        created_at: r.get(3)?,
                        updated_at: r.get(4)?,
                        mode: r.get(5)?,
                        active_seconds: r.get(6)?,
                        model,
                        size_bytes: 0,
                    })
                },
            )
            .optional()?
            .ok_or_else(|| Error::NotFound(format!("session {id}")))
    }

    /// Newest first. `project` narrows to one workspace. Each session's own
    /// `meta.json` is the index; there is no other list to consult.
    pub fn list_sessions(&self, project: Option<&str>, limit: i64) -> Result<Vec<Session>> {
        self.jsonl.list_sessions(project, limit as usize)
    }

    /// First line of the first user message, used as a session label. Set once.
    pub fn set_title_if_unset(&self, session: i64, title: &str) -> Result<()> {
        let trimmed = title_of(title);
        if trimmed.is_empty() {
            return Ok(());
        }
        self.conn().execute(
            "UPDATE sessions SET title = ?2 WHERE id = ?1 AND (title IS NULL OR title = '')",
            params![session, trimmed],
        )?;
        if let Some(mut meta) = self.jsonl.read_meta(session)? {
            if meta.title.as_deref().unwrap_or("").is_empty() {
                meta.title = Some(trimmed.to_string());
                self.jsonl.write_meta(&meta)?;
            }
        }
        Ok(())
    }

    /// Replace a session's label, whatever it was.
    ///
    /// The counterpart to [`Db::set_title_if_unset`]: that one names a session
    /// from its first prompt and then never touches it again, which leaves a
    /// long conversation stuck with a label from its opening line. Returns
    /// whether a session was actually renamed.
    pub fn rename_session(&self, session: i64, title: &str) -> Result<bool> {
        let trimmed = title_of(title);
        if trimmed.is_empty() {
            return Err(Error::invalid("a session title cannot be empty"));
        }
        let ts = now_ms();
        let n = self.conn().execute(
            "UPDATE sessions SET title = ?2, updated_at = ?3 WHERE id = ?1",
            params![session, trimmed, ts],
        )?;
        if let Some(mut meta) = self.jsonl.read_meta(session)? {
            meta.title = Some(trimmed.to_string());
            meta.updated_at = ts;
            self.jsonl.write_meta(&meta)?;
        }
        Ok(n > 0)
    }

    /// The session's model settings, as stored JSON. `None` for a session that
    /// predates them, or one whose provider was never configured.
    pub fn settings_json(&self, session: i64) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT settings FROM sessions WHERE id = ?1",
                params![session],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
    }

    pub fn set_settings_json(&self, session: i64, json: &str) -> Result<()> {
        let ts = now_ms();
        self.conn().execute(
            "UPDATE sessions SET settings = ?2, updated_at = ?3 WHERE id = ?1",
            params![session, json, ts],
        )?;
        if let Some(mut meta) = self.jsonl.read_meta(session)? {
            meta.settings = Some(json.to_string());
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(json) {
                if let Some(m) = val.get("model").and_then(|m| m.as_str()) {
                    meta.model = Some(m.to_string());
                }
            }
            meta.updated_at = ts;
            self.jsonl.write_meta(&meta)?;
        }
        Ok(())
    }

    /// Retrieve persistent per-model settings JSON.
    pub fn get_model_settings_json(&self, provider: &str, model: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT settings FROM model_settings WHERE provider = ?1 AND model = ?2",
                params![provider, model],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Save persistent per-model settings JSON.
    pub fn set_model_settings_json(&self, provider: &str, model: &str, json: &str) -> Result<()> {
        let ts = now_ms();
        self.conn().execute(
            "INSERT INTO model_settings (provider, model, settings, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (provider, model) DO UPDATE SET settings = excluded.settings, updated_at = excluded.updated_at",
            params![provider, model, json, ts],
        )?;
        Ok(())
    }

    /// Read the global last-used `ModelSettings` JSON and its monotonic stamp, if set.
    pub fn get_global_settings(&self) -> Result<Option<(String, i64)>> {
        let exists: bool = self.conn().query_row(
            "SELECT count(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = 'global_settings'",
            [],
            |r| r.get(0),
        )?;
        if !exists {
            return Ok(None);
        }
        Ok(self
            .conn()
            .query_row(
                "SELECT value, updated_at FROM global_settings WHERE key = 'last_model_settings'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// Read the global last-used `ModelSettings` JSON, if any.
    pub fn get_global_settings_json(&self) -> Result<Option<String>> {
        Ok(self.get_global_settings()?.map(|(json, _)| json))
    }

    /// Read the monotonic stamp of the global last-used `ModelSettings`, or 0.
    pub fn get_global_settings_updated_at(&self) -> Result<i64> {
        Ok(self.get_global_settings()?.map_or(0, |(_, ts)| ts))
    }

    /// Persist the global last-used `ModelSettings` JSON across sessions, drafts, and projects.
    pub fn set_global_settings_json(&self, json: &str) -> Result<()> {
        let ts = monotonic_stamp();
        super::while_busy(|| {
            self.conn().execute_batch(
                "CREATE TABLE IF NOT EXISTS global_settings (
                    key         TEXT PRIMARY KEY,
                    value       TEXT NOT NULL,
                    updated_at  INTEGER NOT NULL
                );",
            )?;
            self.conn().execute(
                "INSERT INTO global_settings (key, value, updated_at)
                 VALUES ('last_model_settings', ?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![json, ts],
            )?;
            Ok(())
        })
    }

    /// Return the stored settings JSON of recent sessions, ordered newest first.
    pub fn recent_settings_json(&self, limit: usize) -> Result<Vec<String>> {
        let mut stmt = self.conn().prepare(
            "SELECT settings FROM sessions WHERE settings IS NOT NULL AND trim(settings) != '' ORDER BY updated_at DESC, id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Record a summary standing in for every message up to and including its
    /// `through_id`. Written once and read back verbatim: a summary that is
    /// recomputed produces a different conversation on every reload.
    pub fn add_compaction(
        &self,
        session: i64,
        record: &crate::store::jsonl::CompactionRecord,
    ) -> Result<()> {
        self.jsonl.append_compaction(session, record)
    }

    /// The newest compaction of a session.
    pub fn compaction(
        &self,
        session: i64,
    ) -> Result<Option<crate::store::jsonl::CompactionRecord>> {
        Ok(self.jsonl.read_compactions(session)?.into_iter().next())
    }

    /// The turn number a new prompt should use: one past the highest stored.
    pub fn next_turn(&self, session: i64) -> Result<i64> {
        let messages = self.jsonl.read_messages_shared(session)?;
        Ok(messages.iter().map(|m| m.turn).max().unwrap_or(0) + 1)
    }

    /// True when the session has any recorded message. Used by the empty-session
    /// cleanup, so an unreadable transcript counts as a conversation: it is not
    /// evidence of an empty session.
    pub fn has_any_message(&self, session: i64) -> bool {
        let history = self.jsonl.session_dir(session).join("session.jsonl");
        if std::fs::metadata(&history).is_ok_and(|meta| meta.len() > 0) {
            return true;
        }
        !matches!(self.jsonl.read_messages(session), Ok(messages) if messages.is_empty())
    }

    pub fn append_message(&self, session: i64, msg: NewMessage<'_>) -> Result<i64> {
        let ts = now_ms();
        // JSONL-only: the transcript lives in the per-session session.jsonl. The id
        // still must be global and monotonic (compaction's through_id depends on it),
        // so it comes from the `counters` ledger, not a `messages` AUTOINCREMENT that
        // no longer exists as the store of record.
        let inserted_id = match msg.id {
            Some(id) => {
                if self
                    .jsonl
                    .read_messages(session)?
                    .iter()
                    .any(|message| message.id == id)
                {
                    return Ok(id);
                }
                id
            }
            None => self.next_message_id()?,
        };
        super::while_busy(|| {
            self.conn().execute(
                "UPDATE sessions SET updated_at = ?2 WHERE id = ?1",
                params![session, ts],
            )?;
            Ok(())
        })?;

        let msg_obj = Message {
            manual_shell: msg.manual_shell,
            work: msg.work,
            continuation: msg.continuation.and_then(|j| serde_json::from_str(j).ok()),
            id: inserted_id,
            turn: msg.turn,
            role: msg.role,
            content: msg.content.to_string(),
            tool_call_id: msg.tool_call_id.map(String::from),
            tool_name: msg.tool_name.map(String::from),
            tool_calls: msg.tool_calls.and_then(|j| serde_json::from_str(j).ok()),
            reasoning: msg.reasoning.map(String::from),
            thinking_tokens: msg.thinking_tokens,
            media: msg
                .media
                .and_then(|j| serde_json::from_str(j).ok())
                .unwrap_or_default(),
            created_at: ts,
            context: msg.context,
        };
        self.jsonl.append_message(session, &msg_obj)?;
        if let Some(mut meta) = self.jsonl.read_meta(session)? {
            meta.updated_at = ts;
            self.jsonl.write_meta(&meta)?;
        }

        Ok(inserted_id)
    }

    /// Oldest first — the order the loop replays them in.
    pub fn history(&self, session: i64) -> Result<Vec<Message>> {
        Ok(std::sync::Arc::unwrap_or_clone(
            self.history_shared(session)?,
        ))
    }

    /// [`Self::history`] without a copy, for the turn that reads it every round.
    pub fn history_shared(&self, session: i64) -> Result<std::sync::Arc<Vec<Message>>> {
        let exists: bool = self
            .conn()
            .query_row(
                "SELECT 1 FROM sessions WHERE id = ?1",
                params![session],
                |_| Ok(true),
            )
            .unwrap_or(false);
        if !exists {
            return Ok(std::sync::Arc::default());
        }

        // An unreadable transcript is an error, never an empty conversation.
        self.jsonl.read_messages_shared(session)
    }

    /// Remove a session and everything hanging off it. The foreign keys carry
    /// messages, tool calls and checkpoint manifests with it; the blobs those
    /// manifests referenced are collected separately, because another session of
    /// the same project may still need them.
    pub fn delete_session(&self, id: i64) -> Result<bool> {
        let _ = self.jsonl.delete_session(id);
        let n = self
            .conn()
            .execute("DELETE FROM sessions WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    /// Delete a session only if no messages have ever been posted to it.
    /// Returns true if the empty session was deleted.
    ///
    /// Text somebody typed into it and never sent moves to the project's
    /// drafts first: cleaning up an empty session never loses what a person
    /// wrote.
    pub fn delete_if_empty(&self, id: i64) -> Result<bool> {
        // The overwhelming majority of sessions hold a transcript: a metadata
        // check answers that without taking run locks or probing a socket for
        // every row on every SessionList refresh.
        if self.has_any_message(id) {
            return Ok(false);
        }
        let lease = super::run_files::lease(self.jsonl.root(), id);
        let _lease = match crate::lock::exclusive(&lease, crate::lock::Wait::No) {
            Ok(file) => file,
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
            Err(e) => return Err(e),
        };
        let socket = self.jsonl.session_socket_path(id);
        let _host = match crate::lock::exclusive(
            &super::run_files::host_lock(self.jsonl.root(), id),
            crate::lock::Wait::No,
        ) {
            Ok(file) => file,
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {
                return Ok(false)
            }
            Err(error) => return Err(error),
        };
        if crate::platform::LocalStream::connect(&socket).is_ok()
            || self.has_any_message(id)
            || self
                .jsonl
                .composer(id)?
                .is_some_and(|composer| !composer.pending.is_empty())
        {
            return Ok(false);
        }
        if let Some(composer) = self
            .jsonl
            .composer(id)?
            .filter(|composer| composer.has_user_state())
        {
            let row = self.get_session(id)?;
            if let Ok(project) = crate::platform::canonical(std::path::Path::new(&row.project)) {
                let settings = self
                    .settings_json(id)?
                    .and_then(|json| serde_json::from_str(&json).ok())
                    .unwrap_or_default();
                let drafts = super::drafts::Drafts::new(self.jsonl.root());
                let draft = drafts.open(
                    &project,
                    super::composer::Composer {
                        settings,
                        mode: row.mode,
                        ..Default::default()
                    },
                    Some(format!("session-{id}")),
                )?;
                drafts.save(&draft, draft.composer.revision, composer)?;
            }
        }
        let n = self
            .conn()
            .execute("DELETE FROM sessions WHERE id = ?1", params![id])?;
        if n > 0 {
            self.jsonl.delete_session(id)?;
            // Both its locks are held here: nothing will open them again.
            super::run_files::forget_held(self.jsonl.root(), id);
        }
        Ok(n > 0)
    }

    /// Every session the store files, by id — what `run/` may still hold
    /// files for (`run_files::sweep`).
    pub fn session_ids(&self) -> Result<std::collections::HashSet<i64>> {
        let mut st = self.conn().prepare("SELECT id FROM sessions")?;
        let ids = st
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ids)
    }

    /// Sweep every empty session across all projects, except the ones named
    /// (the sessions this engine has open).
    pub fn prune_empty_sessions_except(&self, exclude: &[i64]) -> Result<usize> {
        let mut st = self.conn().prepare("SELECT id FROM sessions")?;
        let ids: Vec<i64> = st
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut removed = 0;
        for id in ids {
            if !exclude.contains(&id) && self.delete_if_empty(id)? {
                removed += 1;
            }
        }
        Ok(removed)
    }

    pub fn begin_toolcall(
        &self,
        id: &str,
        session: i64,
        turn: i64,
        name: &str,
        args: &str,
    ) -> Result<()> {
        let started_at = now_ms();
        let action = action_of(args);
        let pending = crate::store::PendingCall {
            shell: None,
            turn,
            name: name.to_string(),
            args: args.to_string(),
            started_at,
        };
        self.pending_toolcalls
            .lock()
            .map_err(|_| Error::invalid("toolcall pending lock poisoned"))?
            .insert((session, id.to_string()), pending);
        // Write-ahead durability: record the started call on disk immediately so
        // an abrupt power loss or host crash before `end_toolcall` preserves its
        // identity and started state across restarts.
        let started = ToolCall {
            shell: None,
            id: id.to_string(),
            turn,
            name: name.to_string(),
            action,
            ok: None,
            status: None,
            code: None,
            summary: None,
            started_at,
            ended_at: None,
        };
        let _ = self.jsonl.append_toolcall(session, &started);
        Ok(())
    }

    pub fn set_toolcall_shell(
        &self,
        session: i64,
        id: &str,
        shell: crate::shell::ShellInfo,
    ) -> Result<()> {
        let started = {
            let mut pending = self
                .pending_toolcalls
                .lock()
                .map_err(|_| Error::invalid("toolcall pending lock poisoned"))?;
            let call = pending
                .get_mut(&(session, id.into()))
                .ok_or_else(|| Error::invalid("terminal call is not registered"))?;
            call.shell = Some(shell.clone());
            ToolCall {
                shell: Some(shell),
                id: id.to_string(),
                turn: call.turn,
                name: call.name.clone(),
                action: action_of(&call.args),
                ok: None,
                status: None,
                code: None,
                summary: None,
                started_at: call.started_at,
                ended_at: None,
            }
        };
        // Persist the pinned shell (`$`, `PS>`, `>`) before spawning the child
        // process so a power cut mid-command never degrades `$ cmd` to `> cmd`.
        let _ = self.jsonl.append_toolcall(session, &started);
        Ok(())
    }

    pub fn end_toolcall(
        &self,
        session: i64,
        id: &str,
        ok: bool,
        status: Option<&str>,
        code: Option<&str>,
        summary: &str,
    ) -> Result<()> {
        let ended = now_ms();
        // Complete the pending call from memory and append the finished record to the
        // per-session JSONL audit trail. A missing pending entry (e.g. a call begun
        // before this refactor, or after a restart) is tolerated: the call is still
        // recorded with the data end_toolcall has, rather than dropped.
        let pending = self
            .pending_toolcalls
            .lock()
            .map_err(|_| Error::invalid("toolcall pending lock poisoned"))?
            .remove(&(session, id.to_string()));
        let (turn, name, action, started_at, shell) = match pending {
            Some(p) => (p.turn, p.name, action_of(&p.args), p.started_at, p.shell),
            None => (0, String::new(), String::new(), ended, None),
        };
        let call = ToolCall {
            shell,
            id: id.to_string(),
            turn,
            name,
            action,
            ok: Some(ok),
            status: status.map(str::to_string),
            code: code.map(str::to_string),
            summary: Some(summary.to_string()),
            started_at,
            ended_at: Some(ended),
        };
        self.jsonl.append_toolcall(session, &call)
    }

    /// The newest `limit` tool calls of a session, newest first.
    ///
    /// Newest first because the question this answers is "what did it just do";
    /// bounded because a long session's trail is unbounded and a frontend asking
    /// for it should not be handed a hundred megabytes. Callers pair it with
    /// [`Db::count_toolcalls`] to say "showing 200 of 3,412".
    pub fn toolcalls(&self, session: i64, limit: usize) -> Result<Vec<ToolCall>> {
        // Newest first, bounded, from the session's own audit file. started_at
        // can tie within one millisecond and a wire id can repeat, so the append
        // order (the sequence the calls were recorded) is the final tie-breaker —
        // the most recently recorded call wins. That keeps the listing
        // deterministic no matter how fast the calls land.
        let calls = self.jsonl.read_toolcalls(session)?;
        let mut v: Vec<(usize, ToolCall)> = calls
            .into_iter()
            .filter(|c| c.ended_at.is_some())
            .enumerate()
            .collect();
        v.sort_by(|(ai, a), (bi, b)| {
            b.started_at
                .cmp(&a.started_at)
                .then(b.id.cmp(&a.id))
                .then(bi.cmp(ai))
        });
        let mut v: Vec<ToolCall> = v.into_iter().map(|(_, c)| c).collect();
        v.truncate(limit);
        Ok(v)
    }

    pub fn count_toolcalls(&self, session: i64) -> Result<i64> {
        Ok(self
            .jsonl
            .read_toolcalls(session)?
            .into_iter()
            .filter(|c| c.ended_at.is_some())
            .count() as i64)
    }

    /// Highest turn number reached in this session, or 0 if no messages exist.
    pub fn max_turn(&self, session: i64) -> Result<i64> {
        Ok(self.next_turn(session)? - 1)
    }

    /// Total assistant messages posted in this session.
    pub fn count_assistant_messages(&self, session: i64) -> Result<i64> {
        Ok(self
            .jsonl
            .read_messages_shared(session)?
            .iter()
            .filter(|m| matches!(m.role, Role::Assistant))
            .count() as i64)
    }
}

/// One line, bounded, printable, single-spaced — what a session label may be.
///
/// One home for the rule, because a title set from a prompt, by a model, or by
/// hand must obey the same one: a list that mixes 80-character labels with
/// multi-line ones is a list that cannot be rendered.
///
/// Printable because a title is text every frontend prints as it is, and one
/// written by a model that read untrusted text can be steered by that text. No
/// prompt makes a model immune to that, so the label is what is held: no
/// control character (an escape sequence would move the cursor or recolour the
/// screen) and no invisible or direction-reversing character (which would make
/// the label read as something it is not). What remains is plain words.
pub fn title_of(raw: &str) -> String {
    let line = raw.lines().next().unwrap_or("");
    let printable: String = line
        .chars()
        .map(|c| {
            if c.is_control() || is_invisible(c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    printable
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(80)
        .collect()
}

/// Zero-width and bidirectional-override characters: they occupy no column or
/// reorder the ones around them, so a label holding one does not read as what
/// it contains.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}'
    )
}

/// Pull the `action` line out of stored arguments.
///
/// Stored arguments are whatever the model sent. A model that skipped `action`,
/// or sent something that is not an object, is not an error worth failing a
/// listing over — the row still says which tool ran and how it ended.
pub(crate) fn action_of(args: &str) -> String {
    serde_json::from_str::<serde_json::Value>(args)
        .ok()
        .and_then(|v| v.get("action").and_then(|a| a.as_str()).map(str::to_string))
        .unwrap_or_default()
}

/// Strictly increasing stamp within this process so same-millisecond updates
/// between SQLite `global_settings` and `drafts.json` preserve exact recency order.
pub(crate) fn monotonic_stamp() -> i64 {
    use std::sync::atomic::{AtomicI64, Ordering};
    static LAST: AtomicI64 = AtomicI64::new(0);
    let now = now_ms();
    let mut prev = LAST.load(Ordering::Relaxed);
    loop {
        let next = now.max(prev.saturating_add(1));
        match LAST.compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(observed) => prev = observed,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewindTurnPreview {
    pub turn: i64,
    pub prompt: String,
    pub created_at: i64,
    pub files_written_after: Vec<String>,
    pub terminal_calls_after: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewindPreview {
    pub branch_id: String,
    pub turns: Vec<RewindTurnPreview>,
}

impl Db {
    pub fn list_branches(&self, session: i64) -> Result<Vec<super::jsonl::BranchInfo>> {
        self.jsonl.list_branches(session)
    }

    pub fn rename_branch(&self, session: i64, branch_id: &str, label: &str) -> Result<()> {
        self.jsonl.rename_branch(session, branch_id, label)?;
        let ts = now_ms();
        self.conn().execute(
            "UPDATE sessions SET updated_at = ?2 WHERE id = ?1",
            params![session, ts],
        )?;
        if let Some(mut meta) = self.jsonl.read_meta(session)? {
            meta.updated_at = ts;
            self.jsonl.write_meta(&meta)?;
        }
        Ok(())
    }

    fn sync_meta_from_db(&self, session: i64) -> Result<()> {
        if let (Ok(row), Some(mut meta)) =
            (self.get_session(session), self.jsonl.read_meta(session)?)
        {
            meta.title = row.title;
            meta.active_seconds = row.active_seconds;
            meta.updated_at = row.updated_at;
            self.jsonl.write_meta(&meta)?;
        }
        Ok(())
    }

    fn save_branch_sqlite_state(&self, session: i64, branch_id: &str) -> Result<()> {
        let usage_rows = self.export_usage_rows(session)?;
        self.jsonl
            .write_branch_json(session, branch_id, "usage.json", &usage_rows)?;
        let cp_snap = self.export_branch_checkpoints(session)?;
        self.jsonl
            .write_branch_json(session, branch_id, "checkpoints.json", &cp_snap)?;
        Ok(())
    }

    pub fn activate_branch(&self, session: i64, target: &str) -> Result<()> {
        self.sync_meta_from_db(session)?;
        let Some((previous_branch, target_meta)) = self.jsonl.activate_branch(session, target)?
        else {
            return Ok(());
        };
        // Persist SQLite usage & checkpoint tables belonging to the branch we
        // just left, then restore those belonging to the target branch.
        self.save_branch_sqlite_state(session, &previous_branch)?;
        if let Some(usage_rows) = self
            .jsonl
            .read_branch_json::<Vec<super::usage::BranchUsageRow>>(session, target, "usage.json")?
        {
            self.replace_usage_rows(session, &usage_rows)?;
        }
        if let Some(cp_snap) = self
            .jsonl
            .read_branch_json::<super::checkpoints::BranchCheckpointsSnapshot>(
                session,
                target,
                "checkpoints.json",
            )?
        {
            self.replace_branch_checkpoints(session, &cp_snap)?;
        }
        if let Some(tm) = target_meta {
            self.conn().execute(
                "UPDATE sessions SET title = ?2, active_seconds = ?3, updated_at = ?4 WHERE id = ?1",
                params![session, tm.title, tm.active_seconds, now_ms()],
            )?;
        }
        Ok(())
    }

    /// Compute the effective cutoff turn when rewinding to `target_turn`:
    /// includes any contiguous non-user autonomous continuation turns (such as
    /// background/sub-agent notifications that previously bumped turn numbers)
    /// belonging to `target_turn` up to just before the next `Role::User` turn.
    pub fn effective_rewind_cutoff(messages: &[Message], target_turn: i64) -> i64 {
        let max_turn = messages.iter().map(|m| m.turn).max().unwrap_or(0);
        let target_is_user = messages
            .iter()
            .any(|m| m.turn == target_turn && m.role == Role::User);
        if !target_is_user {
            return target_turn;
        }
        match messages
            .iter()
            .filter(|m| m.role == Role::User && m.turn > target_turn)
            .map(|m| m.turn)
            .min()
        {
            Some(next_user_turn) => (next_user_turn - 1).max(target_turn),
            None => max_turn.max(target_turn),
        }
    }

    /// Reconstruct the active plan (`tasks.json`) as of `<= cutoff_turn` from the
    /// last successful `track_tasks` call in the kept history.
    fn restore_tasks_as_of(
        toolcalls: &[ToolCall],
        messages: &[Message],
    ) -> Vec<super::tasks::Task> {
        let failed_ids: std::collections::HashSet<&str> = toolcalls
            .iter()
            .filter(|tc| tc.name == "track_tasks" && tc.ok == Some(false))
            .map(|tc| tc.id.as_str())
            .collect();
        for msg in messages.iter().rev() {
            if msg.role == Role::Assistant {
                if let Some(calls) = msg.tool_calls.as_ref().and_then(|v| v.as_array()) {
                    for call in calls.iter().rev() {
                        if call["name"].as_str() == Some("track_tasks") {
                            let cid = call["id"].as_str().unwrap_or("");
                            if !cid.is_empty() && failed_ids.contains(cid) {
                                continue;
                            }
                            let args_val = match &call["args"] {
                                serde_json::Value::String(s) => {
                                    serde_json::from_str::<serde_json::Value>(s).ok()
                                }
                                other => Some(other.clone()),
                            };
                            if let Some(val) = args_val {
                                if let Some(tasks) = Self::parse_tasks_from_args(&val) {
                                    return tasks;
                                }
                            }
                        }
                    }
                }
            }
        }
        Vec::new()
    }

    fn parse_tasks_from_args(val: &serde_json::Value) -> Option<Vec<super::tasks::Task>> {
        let arr = val.get("tasks")?.as_array()?;
        let mut out = Vec::with_capacity(arr.len());
        for (i, item) in arr.iter().enumerate() {
            let text = item.get("text")?.as_str()?.trim().to_string();
            if text.is_empty() {
                continue;
            }
            let status = match item
                .get("status")
                .and_then(|s| s.as_str())
                .unwrap_or("todo")
            {
                "doing" => super::tasks::Status::Doing,
                "done" => super::tasks::Status::Done,
                _ => super::tasks::Status::Todo,
            };
            out.push(super::tasks::Task {
                position: i as i64,
                text,
                status,
            });
        }
        Some(out)
    }

    pub fn rewind_preview(&self, session: i64) -> Result<RewindPreview> {
        let meta = self.jsonl.read_meta(session)?;
        let branch_id = meta
            .and_then(|m| m.active_branch)
            .unwrap_or_else(|| "main".into());
        let messages = self.jsonl.read_messages_shared(session)?;
        let toolcalls = self.jsonl.read_toolcalls(session)?;
        let checkpoints = self.checkpoints(session)?;

        let mut user_turns = Vec::new();
        for msg in messages.iter() {
            if msg.role == Role::User {
                user_turns.push((msg.turn, msg.content.clone(), msg.created_at));
            }
        }
        user_turns.sort_by_key(|(turn, _, _)| *turn);
        user_turns.dedup_by_key(|(turn, _, _)| *turn);

        let mut turns = Vec::with_capacity(user_turns.len());
        for (turn, prompt, created_at) in user_turns {
            let cutoff = Self::effective_rewind_cutoff(&messages, turn);
            let mut files_after = std::collections::BTreeSet::new();
            for cp in checkpoints.iter().filter(|c| c.turn > cutoff) {
                for f in &cp.files {
                    files_after.insert(f.path.clone());
                }
            }
            let terminal_after: Vec<String> = toolcalls
                .iter()
                .filter(|tc| tc.turn > cutoff && tc.name == "terminal_use")
                .map(|tc| tc.action.lines().next().unwrap_or("").trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            turns.push(RewindTurnPreview {
                turn,
                prompt,
                created_at,
                files_written_after: files_after.into_iter().collect(),
                terminal_calls_after: terminal_after,
            });
        }
        Ok(RewindPreview { branch_id, turns })
    }

    pub fn create_safe_branch_and_rewind(
        &self,
        session: i64,
        target_turn: i64,
    ) -> Result<(String, i64, Vec<super::tasks::Task>)> {
        let messages = self.jsonl.read_messages_shared(session)?;
        let max_turn = messages.iter().map(|m| m.turn).max().unwrap_or(0);
        if target_turn < 1 || target_turn > max_turn {
            return Err(Error::invalid(format!(
                "invalid rewind target turn {target_turn}"
            )));
        }
        let cutoff = Self::effective_rewind_cutoff(&messages, target_turn);
        self.sync_meta_from_db(session)?;
        let branch_id = self.jsonl.next_branch_id(session);
        let branch_info = super::jsonl::BranchInfo {
            branch_id: branch_id.clone(),
            label: format!("before rewind to turn {target_turn}"),
            parent_turn: Some(target_turn),
            turns: max_turn,
            created_at: now_ms(),
            active: false,
        };
        self.jsonl
            .save_branch_snapshot(session, &branch_id, &branch_info)?;
        self.save_branch_sqlite_state(session, &branch_id)?;

        let kept_msgs: Vec<Message> = messages
            .iter()
            .filter(|m| m.turn <= cutoff)
            .cloned()
            .collect();
        let first_removed_ts: Option<i64> = messages
            .iter()
            .filter(|m| m.turn > cutoff && m.created_at > 0)
            .map(|m| m.created_at)
            .min();
        let max_kept_id = kept_msgs.iter().map(|m| m.id).max().unwrap_or(0);
        self.jsonl.write_messages(session, &kept_msgs)?;

        let toolcalls = self.jsonl.read_toolcalls(session)?;
        let kept_tc: Vec<ToolCall> = toolcalls
            .into_iter()
            .filter(|tc| tc.turn <= cutoff)
            .collect();
        self.jsonl.write_toolcalls(session, &kept_tc)?;

        let compactions = self.jsonl.read_compactions(session)?;
        let kept_comp: Vec<super::jsonl::CompactionRecord> = compactions
            .into_iter()
            .filter(|c| {
                c.through_id <= max_kept_id
                    && c.created_turn <= cutoff
                    && c.after_message_id <= max_kept_id
            })
            .collect();
        self.jsonl.write_compactions(session, &kept_comp)?;

        // Restore plan tasks to the last track_tasks call at or before `cutoff`.
        let restored_tasks = Self::restore_tasks_as_of(&kept_tc, &kept_msgs);
        self.jsonl.write_tasks(session, &restored_tasks)?;

        // Clear any queued pending prompts on the rewound branch (the pre-rewind
        // composer snapshot is already preserved in `branches/<branch_id>/composer.json`).
        if let Some(mut comp) = self.jsonl.composer(session)? {
            comp.pending.clear();
            comp.operations.clear();
            comp.revision = comp.revision.saturating_add(1);
            self.jsonl.write_composer(session, &comp)?;
        }

        // Trim logs strictly from the start of the first removed turn (`turn > cutoff`)
        // onward so every log recorded during or after `cutoff` (before `turn > cutoff`
        // started) remains intact in `/logs`.
        let logs = self.jsonl.read_logs(session, usize::MAX)?;
        if !logs.is_empty() {
            let kept_logs: Vec<crate::proto::LogEntry> = logs
                .into_iter()
                .filter(|entry| {
                    if let Some(t) = entry.turn {
                        t <= cutoff
                    } else if let Some(removed_start) = first_removed_ts {
                        entry.at < removed_start
                    } else {
                        true
                    }
                })
                .collect();
            self.jsonl.write_logs(session, &kept_logs)?;
        }

        self.conn().execute(
            "DELETE FROM token_usage WHERE session_id = ?1 AND turn > ?2",
            params![session, cutoff],
        )?;
        let ts = now_ms();
        self.conn().execute(
            "UPDATE sessions SET updated_at = ?2 WHERE id = ?1",
            params![session, ts],
        )?;
        if let Some(mut meta) = self.jsonl.read_meta(session)? {
            meta.updated_at = ts;
            self.jsonl.write_meta(&meta)?;
        }
        Ok((branch_id, cutoff, restored_tasks))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_lifecycle() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/proj").unwrap();
        assert_eq!(db.get_session(s.id).unwrap().project, "/tmp/proj");
        assert!(db.get_session(999).is_err());
        assert_eq!(db.list_sessions(Some("/tmp/proj"), 10).unwrap().len(), 1);
        assert_eq!(db.list_sessions(Some("/tmp/other"), 10).unwrap().len(), 0);
        assert_eq!(db.list_sessions(None, 10).unwrap().len(), 1);
    }

    #[test]
    fn turns_increment_and_history_keeps_order() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/p").unwrap();
        assert_eq!(db.next_turn(s.id).unwrap(), 1);

        db.append_message(s.id, NewMessage::plain(1, Role::User, "hi"))
            .unwrap();
        db.append_message(
            s.id,
            NewMessage {
                tool_call_id: Some("t1"),
                tool_name: Some("inspect_file"),
                ..NewMessage::plain(1, Role::Tool, "{}")
            },
        )
        .unwrap();

        assert_eq!(db.next_turn(s.id).unwrap(), 2);
        let h = db.history(s.id).unwrap();
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].role, Role::User);
        assert_eq!(h[1].tool_call_id.as_deref(), Some("t1"));
    }

    #[test]
    fn an_assistant_turn_keeps_its_tool_calls_and_reasoning() {
        // The regression this guards: history that stored only the text, so the
        // next request carried a tool result answering nothing.
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/p").unwrap();
        db.append_message(
            s.id,
            NewMessage {
                tool_calls: Some(r#"[{"id":"c1","name":"create_file","args":"{}"}]"#),
                reasoning: Some("thought about it"),
                ..NewMessage::plain(1, Role::Assistant, "")
            },
        )
        .unwrap();
        let h = db.history(s.id).unwrap();
        assert_eq!(h[0].tool_calls.as_ref().unwrap()[0]["name"], "create_file");
        assert_eq!(h[0].reasoning.as_deref(), Some("thought about it"));
    }

    #[test]
    fn an_error_message_is_stored_and_retrieved_with_role_error() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/p").unwrap();
        db.append_message(s.id, NewMessage::plain(1, Role::User, "tes"))
            .unwrap();
        db.append_message(
            s.id,
            NewMessage::plain(1, Role::Error, "provider: HTTP 400: invalid model ID"),
        )
        .unwrap();

        let h = db.history(s.id).unwrap();
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].role, Role::User);
        assert_eq!(h[0].content, "tes");
        assert_eq!(h[1].role, Role::Error);
        assert_eq!(h[1].content, "provider: HTTP 400: invalid model ID");
    }

    #[test]
    fn settings_and_compactions_round_trip_per_session() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/p").unwrap();
        assert!(
            db.settings_json(s.id).unwrap().is_none(),
            "a new session has chosen nothing"
        );
        db.set_settings_json(s.id, r#"{"model":"m"}"#).unwrap();
        assert_eq!(
            db.settings_json(s.id).unwrap().as_deref(),
            Some(r#"{"model":"m"}"#)
        );

        assert!(db.compaction(s.id).unwrap().is_none());
        let record = |through_id, summary: &str| crate::store::jsonl::CompactionRecord {
            id: format!("cmp_{through_id}"),
            through_id,
            through_turn: 1,
            created_turn: 1,
            after_message_id: through_id,
            summary: summary.into(),
            created_at: 0,
            context: String::new(),
            status: Default::default(),
            sources: Default::default(),
        };
        db.add_compaction(s.id, &record(10, "older summary"))
            .unwrap();
        db.add_compaction(s.id, &record(42, "newer summary"))
            .unwrap();
        let newest = db.compaction(s.id).unwrap().unwrap();
        assert_eq!(
            (newest.through_id, newest.summary.as_str()),
            (42, "newer summary")
        );

        let s2 = db.create_session("/tmp/p").unwrap();
        db.set_settings_json(s2.id, r#"{"model":"m2"}"#).unwrap();
        let recents = db.recent_settings_json(10).unwrap();
        assert_eq!(recents.len(), 2);
        assert_eq!(
            recents[0], r#"{"model":"m2"}"#,
            "newest session settings first"
        );
        assert_eq!(recents[1], r#"{"model":"m"}"#);
    }

    #[test]
    fn a_new_session_starts_in_the_safe_mode_and_remembers_a_change() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/p").unwrap();
        assert_eq!(s.mode, "ask");
        db.set_mode(s.id, "auto").unwrap();
        assert_eq!(db.get_session(s.id).unwrap().mode, "auto");
        assert_eq!(db.list_sessions(None, 5).unwrap()[0].mode, "auto");
    }

    /// A title can come from a model that read untrusted text. Whatever it
    /// carries, what is stored is plain words a frontend can print as they are:
    /// no escape sequence, no control character, no invisible or
    /// direction-reversing character.
    #[test]
    fn a_stored_title_is_plain_printable_text() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/p").unwrap();
        db.rename_session(
            s.id,
            "\x1b[2J\x1b[31mClear\tthe\u{202E}screen\u{200B}now\x07  ",
        )
        .unwrap();
        let title = db.get_session(s.id).unwrap().title.unwrap();
        assert_eq!(title, "[2J [31mClear the screen now");
        assert!(!title
            .chars()
            .any(|c| c.is_control() || super::is_invisible(c)));
        assert!(
            db.rename_session(s.id, "\x1b\u{202E}\t").is_err(),
            "nothing printable left"
        );
    }

    #[test]
    fn title_is_set_once() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/p").unwrap();
        db.set_title_if_unset(s.id, "first prompt\nsecond line")
            .unwrap();
        db.set_title_if_unset(s.id, "later prompt").unwrap();
        assert_eq!(
            db.get_session(s.id).unwrap().title.as_deref(),
            Some("first prompt")
        );
    }

    #[test]
    fn a_session_can_be_renamed_after_it_was_named_by_its_first_prompt() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/proj").unwrap();
        db.set_title_if_unset(s.id, "fix the login bug").unwrap();

        assert!(db
            .rename_session(s.id, "  auth rewrite\nignored second line  ")
            .unwrap());
        assert_eq!(
            db.get_session(s.id).unwrap().title.as_deref(),
            Some("auth rewrite")
        );

        // The automatic namer stays hands-off afterwards.
        db.set_title_if_unset(s.id, "some later prompt").unwrap();
        assert_eq!(
            db.get_session(s.id).unwrap().title.as_deref(),
            Some("auth rewrite")
        );

        assert!(
            db.rename_session(s.id, "   ").is_err(),
            "an empty title is not a title"
        );
        assert!(
            !db.rename_session(9999, "ghost").unwrap(),
            "an unknown session renames nothing"
        );
    }

    #[test]
    fn a_title_is_one_line_of_at_most_eighty_characters_however_it_was_set() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/proj").unwrap();
        let long = "x".repeat(200);
        db.rename_session(s.id, &long).unwrap();
        assert_eq!(
            db.get_session(s.id).unwrap().title.unwrap().chars().count(),
            80
        );
    }

    #[test]
    fn toolcalls_come_back_newest_first_bounded_and_counted() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/proj").unwrap();
        for n in 1..=5 {
            db.begin_toolcall(
                &format!("t{n}"),
                s.id,
                n,
                "find_files",
                &format!("{{\"action\":\"step {n}\",\"queries\":[]}}"),
            )
            .unwrap();
            db.end_toolcall(
                s.id,
                &format!("t{n}"),
                n % 2 == 1,
                None,
                None,
                &format!("did {n}"),
            )
            .unwrap();
        }

        let all = db.toolcalls(s.id, 100).unwrap();
        assert_eq!(all.len(), 5);
        assert_eq!(all[0].turn, 5, "newest first");
        assert_eq!(all[0].action, "step 5");
        assert_eq!(all[0].ok, Some(true));
        assert_eq!(all[1].ok, Some(false));
        assert_eq!(all[0].summary.as_deref(), Some("did 5"));
        assert!(all[0].ended_at.is_some());

        assert_eq!(
            db.toolcalls(s.id, 2).unwrap().len(),
            2,
            "the limit is honoured"
        );
        assert_eq!(db.count_toolcalls(s.id).unwrap(), 5);
        assert_eq!(
            db.toolcalls(999, 10).unwrap().len(),
            0,
            "an unknown session is empty"
        );
    }

    #[test]
    fn a_call_still_running_reports_no_outcome_yet() {
        // With the audit trail in JSONL, a pending call is runtime state, not history:
        // it does not appear in the listing until it ends. This is the correct
        // semantics — a call with no outcome yet is not a record of anything.
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/proj").unwrap();
        db.begin_toolcall("t1", s.id, 1, "terminal_use", "{\"action\":\"build\"}")
            .unwrap();
        assert!(
            db.toolcalls(s.id, 10).unwrap().is_empty(),
            "a call still running is not yet in the historical audit trail"
        );
        // Once it ends, it is recorded with its outcome and parsed action.
        db.end_toolcall(s.id, "t1", true, None, None, "built")
            .unwrap();
        let row = &db.toolcalls(s.id, 10).unwrap()[0];
        assert_eq!(row.ok, Some(true));
        assert!(row.ended_at.is_some());
        assert_eq!(row.action, "build");
    }

    #[test]
    fn arguments_the_engine_cannot_parse_do_not_break_the_listing() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/proj").unwrap();
        db.begin_toolcall("t1", s.id, 1, "find_files", "not json at all")
            .unwrap();
        db.begin_toolcall("t2", s.id, 1, "find_files", "{\"queries\":[]}")
            .unwrap();
        db.end_toolcall(s.id, "t1", true, None, None, "done")
            .unwrap();
        db.end_toolcall(s.id, "t2", true, None, None, "done")
            .unwrap();
        let rows = db.toolcalls(s.id, 10).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.action.is_empty()));
    }

    #[test]
    fn toolcall_records_outcome() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/p").unwrap();
        db.begin_toolcall("t1", s.id, 1, "terminal_use", "{}")
            .unwrap();
        db.end_toolcall(s.id, "t1", false, Some("failed"), Some("io"), "exit 1")
            .unwrap();
        // The audit trail is the per-session JSONL, not the SQL table.
        let row = db
            .toolcalls(s.id, 10)
            .unwrap()
            .into_iter()
            .find(|c| c.id == "t1")
            .expect("the finished call is in the JSONL audit trail");
        assert_eq!(row.ok, Some(false));
        assert_eq!(row.summary.as_deref(), Some("exit 1"));
    }

    #[test]
    fn a_tool_audit_write_failure_is_not_reported_as_success() {
        let db = Db::memory().unwrap();
        let session = db.create_session("/tmp/audit-failure-fixture").unwrap();
        let path = db.jsonl.session_dir(session.id).join("toolcalls.jsonl");
        std::fs::create_dir_all(&path).unwrap();
        db.begin_toolcall("p", session.id, 1, "patch_file", "{}")
            .unwrap();
        assert!(db
            .end_toolcall(
                session.id,
                "p",
                false,
                Some("failed"),
                Some("tool"),
                "failed"
            )
            .is_err());
    }

    #[test]
    fn delete_session_reports_whether_it_removed_anything() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/p").unwrap();
        assert!(db.delete_session(s.id).unwrap());
        assert!(!db.delete_session(s.id).unwrap());
        assert!(db.get_session(s.id).is_err());
    }

    #[test]
    fn deleting_a_session_takes_its_messages() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/p").unwrap();
        db.append_message(s.id, NewMessage::plain(1, Role::User, "x"))
            .unwrap();
        db.conn()
            .execute("DELETE FROM sessions WHERE id = ?1", params![s.id])
            .unwrap();
        assert_eq!(db.history(s.id).unwrap().len(), 0);
    }

    #[test]
    fn delete_if_empty_only_deletes_unmessaged_sessions() {
        let db = Db::memory().unwrap();
        let empty = db.create_session("/tmp/p").unwrap();
        let filled = db.create_session("/tmp/p").unwrap();
        db.append_message(filled.id, NewMessage::plain(1, Role::User, "hi"))
            .unwrap();

        assert!(
            db.delete_if_empty(empty.id).unwrap(),
            "empty session is deleted"
        );
        assert!(
            !db.delete_if_empty(filled.id).unwrap(),
            "non-empty session is not deleted"
        );
        assert!(db.get_session(empty.id).is_err());
        assert!(db.get_session(filled.id).is_ok());
    }

    /// Unsent text in an empty session moves to the project's drafts when the
    /// session goes; a session open anywhere is never touched.
    #[test]
    fn an_empty_sessions_unsent_text_moves_to_the_drafts() {
        let db = Db::memory().unwrap();
        let project = db.jsonl.root().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let row = db.create_session(project.to_str().unwrap()).unwrap();
        db.jsonl
            .write_composer(
                row.id,
                &super::super::composer::Composer {
                    text: "unsent text".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        db.lease_session(row.id).unwrap();
        assert!(!db.delete_if_empty(row.id).unwrap());
        db.session_leases.lock().unwrap().remove(&row.id);
        let dir = db.jsonl.session_dir(row.id);
        assert!(db.delete_if_empty(row.id).unwrap());
        assert!(db.get_session(row.id).is_err());
        assert!(!dir.exists(), "nothing of the session is kept but its text");
        let draft = super::super::drafts::Drafts::new(db.jsonl.root())
            .open(&project, Default::default(), None)
            .unwrap();
        assert_eq!(draft.composer.text, "unsent text");
    }

    #[test]
    fn prune_empty_sessions_cleans_only_zero_message_rows() {
        let db = Db::memory().unwrap();
        let e1 = db.create_session("/tmp/p1").unwrap();
        let e2 = db.create_session("/tmp/p1").unwrap();
        let f1 = db.create_session("/tmp/p1").unwrap();
        db.append_message(f1.id, NewMessage::plain(1, Role::User, "work"))
            .unwrap();

        let pruned = db.prune_empty_sessions_except(&[e2.id]).unwrap();
        assert_eq!(pruned, 1);
        assert!(db.get_session(e1.id).is_err());
        assert!(db.get_session(e2.id).is_ok(), "an open session is excluded");
        assert!(db.get_session(f1.id).is_ok());
    }
    #[test]
    fn foreign_engine_lease_survives_list_pruning_and_resume() {
        let root = std::env::temp_dir().join(format!("RuneLease{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("rune.db");
        let owner = Db::open(&path, std::time::Duration::from_secs(5)).unwrap();
        let first = owner.create_session("/fixture").unwrap();
        owner.lease_session(first.id).unwrap();
        let newest = owner.create_session("/fixture").unwrap();
        let reader = Db::open(&path, std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(reader.prune_empty_sessions_except(&[]).unwrap(), 1);
        assert!(reader.get_session(first.id).is_ok(), "its lease keeps it");
        assert!(reader.get_session(newest.id).is_err());
        drop(owner);
        assert_eq!(reader.prune_empty_sessions_except(&[]).unwrap(), 1);
        assert!(reader.get_session(first.id).is_err());
        drop(reader);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rewind_creates_safe_branch_and_truncates_active_history() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/proj").unwrap();
        db.append_message(s.id, NewMessage::plain(1, Role::User, "first"))
            .unwrap();
        db.append_message(s.id, NewMessage::plain(1, Role::Assistant, "r1"))
            .unwrap();
        db.append_message(s.id, NewMessage::plain(2, Role::User, "second"))
            .unwrap();
        db.append_message(s.id, NewMessage::plain(2, Role::Assistant, "r2"))
            .unwrap();
        db.append_message(s.id, NewMessage::plain(3, Role::User, "third"))
            .unwrap();
        db.append_message(s.id, NewMessage::plain(3, Role::Assistant, "r3"))
            .unwrap();

        let preview = db.rewind_preview(s.id).unwrap();
        assert_eq!(preview.turns.len(), 3);

        let (branch_id, cutoff, _) = db.create_safe_branch_and_rewind(s.id, 1).unwrap();
        assert_eq!(branch_id, "b1");
        assert_eq!(cutoff, 1);

        let active_msgs = db.history(s.id).unwrap();
        assert_eq!(active_msgs.len(), 2);
        assert!(active_msgs.iter().all(|m| m.turn == 1));

        let branches = db.list_branches(s.id).unwrap();
        assert_eq!(branches.len(), 2);
        assert_eq!(branches[0].branch_id, "main");
        assert_eq!(branches[1].branch_id, "b1");
        assert_eq!(branches[1].turns, 3);

        db.activate_branch(s.id, "b1").unwrap();
        assert_eq!(db.history(s.id).unwrap().len(), 6);
        db.activate_branch(s.id, "main").unwrap();
        assert_eq!(db.history(s.id).unwrap().len(), 2);
    }

    #[test]
    fn write_ahead_toolcall_preserves_pinned_shell_across_crash_and_collapses_on_end() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/proj").unwrap();
        db.begin_toolcall(
            "tc-1",
            s.id,
            1,
            "terminal_use",
            r#"{"action":"run","command":"ls"}"#,
        )
        .unwrap();
        let bash = crate::shell::ShellInfo::new(std::path::Path::new("/usr/bin/bash"));
        db.set_toolcall_shell(s.id, "tc-1", bash.clone()).unwrap();

        // Simulate abrupt power cut before end_toolcall: read_toolcalls still sees
        // one collapsed entry holding the pinned shell and ended_at == None.
        let mid_crash = db.jsonl.read_toolcalls(s.id).unwrap();
        assert_eq!(mid_crash.len(), 1);
        assert_eq!(mid_crash[0].shell.as_ref(), Some(&bash));
        assert!(mid_crash[0].ended_at.is_none());

        // Normal completion collapses cleanly onto the same single entry.
        db.end_toolcall(s.id, "tc-1", true, None, None, "ok")
            .unwrap();
        let settled = db.jsonl.read_toolcalls(s.id).unwrap();
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].shell.as_ref(), Some(&bash));
        assert!(settled[0].ended_at.is_some());
        assert_eq!(settled[0].ok, Some(true));
    }

    #[test]
    fn rewind_filters_compactions_by_created_turn_and_keeps_earlier_compactions() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/proj").unwrap();
        let id1 = db
            .append_message(s.id, NewMessage::plain(1, Role::User, "t1"))
            .unwrap();
        let id2 = db
            .append_message(s.id, NewMessage::plain(2, Role::User, "t2"))
            .unwrap();
        let id3 = db
            .append_message(s.id, NewMessage::plain(3, Role::User, "t3"))
            .unwrap();
        // Compaction cmp_1 created during turn 2 (summarised turn 1)
        db.add_compaction(
            s.id,
            &crate::store::jsonl::CompactionRecord {
                id: "cmp_1".into(),
                through_id: id1,
                through_turn: 1,
                created_turn: 2,
                after_message_id: id2,
                summary: "sum 1".into(),
                created_at: 100,
                context: String::new(),
                status: Default::default(),
                sources: Default::default(),
            },
        )
        .unwrap();
        // Compaction cmp_2 created later during turn 3 (even though through_id is id2)
        db.add_compaction(
            s.id,
            &crate::store::jsonl::CompactionRecord {
                id: "cmp_2".into(),
                through_id: id2,
                through_turn: 2,
                created_turn: 3,
                after_message_id: id3,
                summary: "sum 2".into(),
                created_at: 200,
                context: String::new(),
                status: Default::default(),
                sources: Default::default(),
            },
        )
        .unwrap();
        db.create_safe_branch_and_rewind(s.id, 2).unwrap();
        let remaining = db.jsonl.read_compactions(s.id).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, "cmp_1");
    }

    #[test]
    fn branch_switching_isolates_usage_checkpoints_tasks_logs_and_meta() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/proj-branch").unwrap();
        db.rename_session(s.id, "Original Title").unwrap();
        db.update_active_seconds(s.id, 45).unwrap();

        db.append_message(s.id, NewMessage::plain(1, Role::User, "first"))
            .unwrap();
        db.append_message(
            s.id,
            NewMessage {
                tool_calls: Some(
                    r#"[{"id":"tc_plan1","name":"track_tasks","args":"{\"action\":\"plan\",\"tasks\":[{\"text\":\"Step 1\",\"status\":\"done\"}]}"}]"#,
                ),
                ..NewMessage::plain(1, Role::Assistant, "")
            },
        )
        .unwrap();
        db.begin_toolcall(
            "tc_plan1",
            s.id,
            1,
            "track_tasks",
            r#"{"action":"plan","tasks":[{"text":"Step 1","status":"done"}]}"#,
        )
        .unwrap();
        db.end_toolcall(s.id, "tc_plan1", true, None, None, "ok")
            .unwrap();
        db.set_tasks(
            s.id,
            &[("Step 1".into(), super::super::tasks::Status::Done)],
        )
        .unwrap();
        db.record_usage_role(
            s.id,
            1,
            1000,
            200,
            0,
            Some(0.01),
            "p",
            "m1",
            "agent",
            &crate::provider::UsageDetails::default(),
        )
        .unwrap();
        db.record_snapshot(
            s.id,
            1,
            super::super::checkpoints::Snapshot {
                path: "a.rs".into(),
                blob: Some("blob_a".into()),
                mode: Some(0o644),
            },
        )
        .unwrap();
        db.record_session_file(s.id, "a.rs", Some("blob_a"), Some(0o644), 1)
            .unwrap();

        // Turn 2 adds more usage, a second file, and a new plan.
        db.append_message(s.id, NewMessage::plain(2, Role::User, "second"))
            .unwrap();
        db.begin_toolcall(
            "tc_plan2",
            s.id,
            2,
            "track_tasks",
            r#"{"action":"plan","tasks":[{"text":"Step 1","status":"done"},{"text":"Step 2","status":"doing"}]}"#,
        )
        .unwrap();
        db.end_toolcall(s.id, "tc_plan2", true, None, None, "ok")
            .unwrap();
        db.set_tasks(
            s.id,
            &[
                ("Step 1".into(), super::super::tasks::Status::Done),
                ("Step 2".into(), super::super::tasks::Status::Doing),
            ],
        )
        .unwrap();
        db.record_usage_role(
            s.id,
            2,
            5000,
            800,
            0,
            Some(0.05),
            "p",
            "m1",
            "agent",
            &crate::provider::UsageDetails::default(),
        )
        .unwrap();
        db.record_snapshot(
            s.id,
            2,
            super::super::checkpoints::Snapshot {
                path: "b.rs".into(),
                blob: Some("blob_b".into()),
                mode: Some(0o644),
            },
        )
        .unwrap();
        db.record_session_file(s.id, "b.rs", Some("blob_b"), Some(0o644), 2)
            .unwrap();
        db.update_active_seconds(s.id, 120).unwrap();

        let (branch_id, cutoff, restored_tasks) =
            db.create_safe_branch_and_rewind(s.id, 1).unwrap();
        assert_eq!(branch_id, "b1");
        assert_eq!(cutoff, 1);
        assert_eq!(restored_tasks.len(), 1);
        assert_eq!(restored_tasks[0].text, "Step 1");
        db.delete_checkpoints_after(s.id, cutoff).unwrap();

        let prices = crate::settings::Prices::default();
        // After rewind to turn 1 on `main`, only turn 1 usage & a.rs remain.
        let main_usage = db.session_usage(s.id, &prices).unwrap();
        assert_eq!(main_usage.tok_in, 1000);
        assert_eq!(db.session_files(s.id).unwrap().len(), 1);
        assert_eq!(db.tasks(s.id).unwrap().len(), 1);

        // Switching to archived branch `b1` restores full turn 1+2 usage, files, and plan!
        db.activate_branch(s.id, "b1").unwrap();
        let b1_usage = db.session_usage(s.id, &prices).unwrap();
        assert_eq!(b1_usage.tok_in, 6000);
        assert_eq!(db.session_files(s.id).unwrap().len(), 2);
        assert_eq!(db.tasks(s.id).unwrap().len(), 2);

        // Switching back to `main` restores exact turn 1 usage, files, and plan with zero leakage!
        db.activate_branch(s.id, "main").unwrap();
        let back_usage = db.session_usage(s.id, &prices).unwrap();
        assert_eq!(back_usage.tok_in, 1000);
        assert_eq!(db.session_files(s.id).unwrap().len(), 1);
        assert_eq!(db.tasks(s.id).unwrap().len(), 1);
    }

    #[test]
    fn rewind_keeps_logs_written_during_the_cutoff_turn_and_drops_later_ones() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/proj-logs-rewind").unwrap();
        db.append_message(s.id, NewMessage::plain(1, Role::User, "first"))
            .unwrap();
        db.append_message(s.id, NewMessage::plain(2, Role::User, "second"))
            .unwrap();
        let removed_at = db
            .history(s.id)
            .unwrap()
            .into_iter()
            .find(|m| m.turn == 2)
            .map(|m| m.created_at)
            .expect("second turn");
        let entry = |at: i64, message: &str| crate::proto::LogEntry {
            at,
            level: crate::proto::LogLevel::Info,
            source: "test".into(),
            code: "line".into(),
            message: message.into(),
            turn: None,
            detail: None,
        };
        // One line belongs to the turn we keep; the other was written after the
        // first removed turn had already started.
        db.jsonl
            .append_log(s.id, &entry(removed_at - 1_000, "kept"))
            .unwrap();
        db.jsonl
            .append_log(s.id, &entry(removed_at + 1_000, "trimmed"))
            .unwrap();

        db.create_safe_branch_and_rewind(s.id, 1).unwrap();

        let logs = db.jsonl.read_logs(s.id, usize::MAX).unwrap();
        let messages: Vec<&str> = logs.iter().map(|l| l.message.as_str()).collect();
        assert_eq!(messages, vec!["kept"], "the cutoff turn's log was trimmed");
    }

    #[test]
    fn switching_branches_keeps_each_branch_composer_draft() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/proj-branch-draft").unwrap();
        db.append_message(s.id, NewMessage::plain(1, Role::User, "first"))
            .unwrap();
        db.append_message(s.id, NewMessage::plain(2, Role::User, "second"))
            .unwrap();
        let mut main_draft = db.jsonl.composer(s.id).unwrap().unwrap_or_default();
        main_draft.text = "draft on main".into();
        db.jsonl.write_composer(s.id, &main_draft).unwrap();

        db.create_safe_branch_and_rewind(s.id, 1).unwrap();
        db.activate_branch(s.id, "b1").unwrap();
        let mut b1_draft = db.jsonl.composer(s.id).unwrap().unwrap_or_default();
        assert_eq!(
            b1_draft.text, "draft on main",
            "the archived branch keeps the draft that existed at rewind time"
        );
        b1_draft.text = "draft on b1".into();
        db.jsonl.write_composer(s.id, &b1_draft).unwrap();

        db.activate_branch(s.id, "main").unwrap();
        assert_eq!(
            db.jsonl.composer(s.id).unwrap().unwrap().text,
            "draft on main"
        );
        db.activate_branch(s.id, "b1").unwrap();
        assert_eq!(
            db.jsonl.composer(s.id).unwrap().unwrap().text,
            "draft on b1"
        );
    }

    #[test]
    fn rewind_preserves_autonomous_notification_turns_belonging_to_target_user_turn() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/tmp/proj-notif-rewind").unwrap();
        db.append_message(s.id, NewMessage::plain(1, Role::User, "initial prompt"))
            .unwrap();
        db.append_message(s.id, NewMessage::plain(1, Role::Assistant, "part 1"))
            .unwrap();
        // Legacy transcript where mid-turn notifications bumped turn numbers 2 & 3
        db.append_message(
            s.id,
            NewMessage::context(
                2,
                "<system_notification>Sub-agent done</system_notification>",
                ContextMeta::new(ContextKind::Notification),
            ),
        )
        .unwrap();
        db.append_message(
            s.id,
            NewMessage::plain(2, Role::Assistant, "final answer 1"),
        )
        .unwrap();
        db.append_message(s.id, NewMessage::plain(3, Role::User, "second prompt"))
            .unwrap();
        db.append_message(s.id, NewMessage::plain(3, Role::Assistant, "answer 2"))
            .unwrap();

        let (_branch, cutoff, _) = db.create_safe_branch_and_rewind(s.id, 1).unwrap();
        assert_eq!(cutoff, 2, "must include turn 2 continuation of user turn 1");
        let kept = db.history(s.id).unwrap();
        assert!(kept.iter().any(|m| m.content == "final answer 1"));
        assert!(!kept.iter().any(|m| m.content == "second prompt"));
    }
}
