//! One turn: prompt in, tool calls executed, final answer out.
//!
//! The loop is deliberately boring, and every branch of it is a decision that
//! was made once and written down:
//!
//!  * the model is called, it may ask for tools, the results go back, repeat
//!  * a tool that fails returns its error **to the model**, not to the user —
//!    a wrong path or a failed compile is information the model can act on
//!  * a refusal is exactly the same shape as a failure, so a denied command
//!    cannot look to the model like a command that silently worked
//!  * cancellation is checked between every step, and inside the tools that take
//!    time
//!  * the loop is unbounded — a local agent works until the task is done, and
//!    cancellation is the user's hand on the only brake

use std::sync::atomic::Ordering;

use crate::error::{Error, Result};
use crate::panic;
use crate::perm::broker::Answer;
use crate::proto::{Event, StopReason};
use crate::provider::{CallRef, Chunk, Flow, Message, Request};
use crate::store::sessions::{NewMessage, Role};
use crate::tools::questions::{OptionItem, Question, Reply, Selection};

use super::call::{self, Finished};
use super::compact;
use super::degeneration::{self, Watch};
use super::{Runtime, SessionState};

pub fn persist_prompt(
    rt: &Runtime,
    st: &SessionState,
    text: &str,
    media: &[crate::media::Attachment],
    queued: bool,
    pending_id: Option<i64>,
) -> Result<i64> {
    persist_prompt_as(
        rt,
        st,
        text,
        media,
        queued,
        pending_id,
        pending_id.is_some(),
        false,
    )
}

/// Inject any `@skill` mentions in a user message as full skill context rows.
/// Used for first messages promoted from a draft, whose row was stored before
/// a session's capabilities were open. Errors warn and continue (matching
/// `persist_prompt_as`) so a broken skill never leaves a promoted draft stuck
/// after `started=1`.
pub fn inject_skill_mentions(rt: &Runtime, st: &SessionState, text: &str, turn: i64) {
    use crate::store::sessions::{ContextKind, ContextMeta};
    for name in crate::capabilities::skills::mentions(text) {
        let found = match st.capabilities.mentioned_skill(&name) {
            Ok(Some(found)) => found,
            Ok(None) => continue,
            Err(error) => {
                super::log::warn(
                    rt,
                    st.id,
                    "capability",
                    "skill_mention",
                    format!("Could not inject skill mention @{name}: {error}"),
                );
                continue;
            }
        };
        let (skill_id, content) = found;
        let body = crate::frame::block(
            "skill_activation",
            &[
                ("id", skill_id.as_str()),
                ("note", "the user selected this skill with @mention"),
            ],
            &content,
        );
        if let Err(error) = panic::lock(&rt.db).append_message(
            st.id,
            NewMessage::context(
                turn,
                &body,
                ContextMeta::named(ContextKind::Skill, skill_id),
            ),
        ) {
            super::log::warn(
                rt,
                st.id,
                "capability",
                "skill_mention",
                format!("Could not record skill mention @{name}: {error}"),
            );
        }
    }
}

pub fn persist_manual_shell(
    rt: &Runtime,
    st: &SessionState,
    text: &str,
    queued: bool,
    pending_id: Option<i64>,
) -> Result<i64> {
    super::manual_shell::validate(text)?;
    persist_prompt_as(
        rt,
        st,
        text,
        &[],
        queued,
        pending_id,
        pending_id.is_some(),
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn persist_prompt_as(
    rt: &Runtime,
    st: &SessionState,
    text: &str,
    media: &[crate::media::Attachment],
    queued: bool,
    pending_id: Option<i64>,
    continuing: bool,
    manual_shell: bool,
) -> Result<i64> {
    let skill_blocks: Vec<(String, String)> = if !queued && !manual_shell {
        let mut blocks = Vec::new();
        for name in crate::capabilities::skills::mentions(text) {
            match st.capabilities.mentioned_skill(&name) {
                Ok(Some(found)) => blocks.push(found),
                Ok(None) => {}
                Err(error) => {
                    super::log::warn(
                        rt,
                        st.id,
                        "capability",
                        "skill_mention",
                        format!("Could not inject skill mention @{name}: {error}"),
                    );
                }
            }
        }
        blocks
    } else {
        Vec::new()
    };
    let db = panic::lock(&rt.db);
    let mut composer =
        db.jsonl
            .composer(st.id)?
            .unwrap_or_else(|| crate::store::composer::Composer {
                settings: st.settings(),
                mode: st.mode().as_str().into(),
                ..Default::default()
            });
    let turn = if queued {
        db.next_message_id()?
    } else {
        db.next_turn(st.id)?
    };
    db.set_title_if_unset(st.id, text)?;
    let mut media = media.to_vec();
    seal_media(rt, &mut media);
    let json = (!media.is_empty())
        .then(|| serde_json::to_string(&media))
        .transpose()?;
    if queued {
        composer
            .pending
            .push(crate::store::composer::PendingPrompt {
                manual_shell,
                id: turn,
                message_id: None,
                text: text.into(),
                media: media.to_vec(),
            });
    } else {
        let message_id = if let Some(id) = pending_id {
            let message_id = composer
                .pending
                .iter()
                .find(|pending| pending.id == id)
                .and_then(|pending| pending.message_id);
            let message_id = match message_id {
                Some(message_id) => message_id,
                None => db.next_message_id()?,
            };
            if let Some(pending) = composer.pending.iter_mut().find(|pending| pending.id == id) {
                pending.message_id = Some(message_id);
            }
            db.jsonl.write_composer(st.id, &composer)?;
            Some(message_id)
        } else {
            None
        };
        let message_id = match message_id {
            Some(id) => id,
            None => db.next_message_id()?,
        };
        let history = db.history_shared(st.id)?;
        let work = match pending_id.filter(|_| continuing) {
            Some(accepted) => super::work::for_queued(&history, message_id, accepted),
            None => super::work::for_user(&history, message_id),
        };
        use crate::store::sessions::{ContextKind, ContextMeta};
        for (skill_id, content) in &skill_blocks {
            let body = crate::frame::block(
                "skill_activation",
                &[
                    ("id", skill_id.as_str()),
                    ("note", "the user selected this skill with @mention"),
                ],
                content,
            );
            db.append_message(
                st.id,
                NewMessage::context(
                    turn,
                    &body,
                    ContextMeta::named(ContextKind::Skill, skill_id.clone()),
                ),
            )?;
        }
        db.append_message(
            st.id,
            NewMessage {
                manual_shell,
                work: Some(work),
                id: Some(message_id),
                media: json.as_deref(),
                ..NewMessage::plain(turn, Role::User, text)
            },
        )?;
        // A session starts when its first message is sent, in the same step
        // that stores the message: a window reading the session finds the two
        // together or neither.
        if turn == 1 {
            let now = crate::store::now_ms();
            let _ = db.conn().execute(
                "UPDATE sessions SET created_at = ?1, updated_at = ?1 WHERE id = ?2",
                rusqlite::params![now, st.id],
            );
        }
        // Said in the same critical section as the write (the database is held
        // from here to the end of this function): a window that asks for a view
        // finds the message either in neither place or in both — on disk and in
        // the account of the run — never on disk alone, which would draw it twice.
        emit(
            rt,
            Event::TurnStart {
                session: st.id,
                turn,
                text: Some(text.to_string()),
                notification: false,
                media: media.clone(),
                at: crate::store::now_ms(),
            },
        );
        if let Some(id) = pending_id {
            composer.pending.retain(|pending| pending.id != id);
        }
    }
    {
        // A user submit consumes only its matching composer, not another edit
        // accepted after that visible snapshot. Later edits remain unsent.
        let paths: Vec<_> = media.iter().map(|attachment| &attachment.path).collect();
        if composer.text.trim() == text.trim()
            && composer.attachments.iter().collect::<Vec<_>>() == paths
        {
            composer.text.clear();
            composer.attachments.clear();
            composer.cursor = 0;
        }
    }
    composer.revision = composer
        .revision
        .checked_add(1)
        .ok_or_else(|| Error::Internal("Composer revision exhausted".into()))?;
    db.jsonl.write_composer(st.id, &composer)?;
    emit(
        rt,
        Event::Composer {
            session: st.id,
            request: 0,
            composer: Box::new(composer),
        },
    );
    Ok(turn)
}

pub fn run(
    rt: &Runtime,
    st: &std::sync::Arc<SessionState>,
    text: &str,
    media: Vec<crate::media::Attachment>,
    committed_turn: Option<i64>,
) -> Result<StopReason> {
    let _ = rt.limits.config.reload_if_changed();
    let turn = match committed_turn {
        Some(turn) => turn,
        None => persist_prompt(rt, st, text, &media, false, None)?,
    };
    start(rt, st, turn, text, false, false)
}

pub fn run_manual_shell(
    rt: &Runtime,
    st: &std::sync::Arc<SessionState>,
    text: &str,
    committed: i64,
) -> Result<StopReason> {
    start(rt, st, committed, text, false, true)
}

/// A turn Rune opens itself: a background task ended while nothing was running.
/// The notification is stored as a context row, never as the user's words.
pub fn run_notification(
    rt: &Runtime,
    st: &std::sync::Arc<SessionState>,
    text: &str,
) -> Result<StopReason> {
    let _ = rt.limits.config.reload_if_changed();
    let turn = persist_notification(rt, st, text)?;
    start(rt, st, turn, text, true, false)
}

/// Store a notification of Rune's as the opening of its own turn (when the session was idle).
fn persist_notification(rt: &Runtime, st: &SessionState, text: &str) -> Result<i64> {
    let turn = {
        let db = panic::lock(&rt.db);
        db.next_turn(st.id)?
    };
    persist_notification_in_turn(rt, st, turn, text)?;
    Ok(turn)
}

/// Append a notification of Rune's inside an already-running turn so mid-turn
/// wakes (e.g. sub-agent or background task completions) never split the active
/// turn number, never emit premature `Worked for` dividers on replay, and never
/// truncate the turn's final answer on `/rewind`.
fn persist_notification_in_turn(
    rt: &Runtime,
    st: &SessionState,
    turn: i64,
    text: &str,
) -> Result<()> {
    use crate::store::sessions::{ContextKind, ContextMeta};
    let db = panic::lock(&rt.db);
    db.append_message(
        st.id,
        NewMessage::context(turn, text, ContextMeta::new(ContextKind::Notification)),
    )?;
    // In the critical section of the write, as for a prompt.
    emit(
        rt,
        Event::TurnStart {
            session: st.id,
            turn,
            text: Some(text.to_string()),
            notification: true,
            media: Vec::new(),
            at: crate::store::now_ms(),
        },
    );
    Ok(())
}

/// Announce a prompt a window stored before any host ran it: a promoted draft's
/// first message (`Command::PromptCommitted`). The write was the window's own
/// (`Db::promote`), so no `persist_prompt` is here to speak for it, and a turn
/// nobody announces is a turn no window draws. `_db` is the caller's hold on the
/// database across marking the promotion started and this announcement — the
/// same pairing `persist_prompt` keeps between its write and its word.
pub fn announce_committed(
    rt: &Runtime,
    _db: &crate::store::Db,
    st: &SessionState,
    message: &crate::store::sessions::Message,
) {
    emit(
        rt,
        Event::TurnStart {
            session: st.id,
            turn: message.turn,
            text: Some(message.content.clone()),
            notification: false,
            media: message.media.clone(),
            at: crate::store::now_ms(),
        },
    );
}

fn start(
    rt: &Runtime,
    st: &std::sync::Arc<SessionState>,
    mut turn: i64,
    text: &str,
    notification: bool,
    manual_shell: bool,
) -> Result<StopReason> {
    let mut manual = manual_shell.then(|| text.to_string());
    let began = crate::store::now_ms();
    // The turn was announced when its message was stored (`persist_prompt`,
    // `persist_notification`) or marked started (`announce_committed`): the
    // announcement and the write are one step.
    // A setting this build read wrongly (a key that is not one) is a bug of
    // ours, not of the user's file: said once in the session's log.
    for line in crate::settings::configuration::take_misuse() {
        super::log::warn(
            rt,
            st.id,
            "config",
            "config_key",
            format!("Rune read a configuration setting wrongly: {line}."),
        );
    }
    // What the session opens with, read now that its first request is stored.
    // A failure here costs the model its context, not the user their turn.
    if let Err(e) = super::context::open(rt, st, turn) {
        super::log::warn(
            rt,
            st.id,
            "context",
            e.code(),
            format!("Could not write the session's opening context: {e}"),
        );
    }
    if turn == 1 && !notification {
        let shield = crate::store::sessions::title_of(text);
        if !shield.is_empty() {
            emit(
                rt,
                Event::Title {
                    session: st.id,
                    title: shield,
                },
            );
        }
        // A one-shot run is one API call: a background title generation would
        // be a second one for a session nobody sits in.
        if rt.provider.name() == "live" && !st.registry.is_one_shot() {
            super::title::generate_background(rt.clone(), st.id, text.to_string(), st.settings());
        }
    }

    // A panic anywhere in the loop is a bug in this engine, and the frontend
    // still has to be told the turn is over: without this it simply stops
    // hearing events and waits forever for a `done` that unwound past its emit.
    // The loop keeps going while a steer is waiting, and the session is let go
    // only by `settle`, which decides under the same lock a newcomer is queued
    // by: a steer or a wake can no longer land between the last look at the
    // queue and the release, stored with nobody left to answer it.
    let (stop, _) = 'run: loop {
        let mut awaiting_manual = false;
        let (stop, last) = loop {
            // Undo history is never trimmed (owner, 2026-10-11): every turn's
            // snapshots stay for the session's life, and what a session that
            // is deleted held is collected then (`Checkpoints::collect`).
            let ran_manual_start = manual.is_some();
            if let Some(text) = manual.take() {
                let executing = std::time::Instant::now();
                if let Err(error) = super::manual_shell::execute(rt, st, turn, &text) {
                    report_turn_error(rt, st, turn, &error);
                    break (StopReason::Failed, turn);
                }
                // Steers typed while it ran join the model's answer to it
                // (owner, 2026-12-10): no call for the result exists yet, so
                // one request carries both instead of the message waiting a
                // whole turn behind the reply.
                match merge_pending_steers(rt, st, turn, executing) {
                    Ok(Some(merged)) => turn = merged,
                    Ok(None) => {}
                    Err(error) => {
                        report_turn_error(rt, st, turn, &error);
                        break (StopReason::Failed, turn);
                    }
                }
            }
            let (stop, last) = settle_turn(rt, st, turn, ran_manual_start || awaiting_manual);
            if !matches!(stop, StopReason::End | StopReason::Refused) {
                break (stop, last);
            }
            match take_steer_turn_ex(rt, st, turn) {
                Ok((Some(next), ran_manual)) => {
                    turn = next;
                    awaiting_manual = ran_manual;
                }
                Ok((None, _)) => break (stop, last),
                Err(e) => {
                    report_turn_error(rt, st, turn, &e);
                    break (StopReason::Failed, turn);
                }
            }
        };
        let answerable = matches!(stop, StopReason::End | StopReason::Refused);
        loop {
            match st.settle_with(answerable, |queued| {
                finish_run(rt, st, began, last, stop, queued)
            }) {
                // Asked for while the turn ran: it runs now, before the session
                // is let go, so a request racing `done` either belongs to this
                // run or starts an idle job.
                super::Settle::Compact => {
                    if st.cancel.load(Ordering::Relaxed) {
                        st.cancel_and_join_parallel_compact();
                        continue;
                    }
                    if let Err(e) = compact::maybe_compact(rt, st, &st.settings(), "", true) {
                        let raw = e.raw_log_payload();
                        super::log::record(
                            rt,
                            st.id,
                            crate::proto::LogLevel::Warn,
                            "compact",
                            "compact_failed",
                            format!("Could not compact history: {e}"),
                            (!raw.trim().is_empty()).then(|| serde_json::json!({ "raw": raw })),
                        );
                    }
                }
                // Arrived after the last decision point: this run answers it.
                super::Settle::Continue(queued) => {
                    let queued = speakable(st, queued);
                    if queued.is_empty() {
                        continue;
                    }
                    let (current, rest) = queued_batch(queued);
                    st.requeue_front(rest);
                    manual = current
                        .last()
                        .filter(|queued| queued.manual_shell)
                        .map(|queued| queued.text.clone());
                    match persist_all(rt, st, &current) {
                        Ok(next) => {
                            turn = next;
                            continue 'run;
                        }
                        Err(e) => {
                            report_turn_error(rt, st, turn, &e);
                            // Let go, keeping what is still waiting.
                            loop {
                                if matches!(
                                    st.settle_with(false, |rest| {
                                        finish_run(rt, st, began, last, StopReason::Failed, rest)
                                    }),
                                    super::Settle::Released(_)
                                ) {
                                    break;
                                }
                            }
                            break 'run (StopReason::Failed, last);
                        }
                    }
                }
                // Stopped or failed: what was waiting is stored as its own rows
                // so none is lost when the user continues — and history reads
                // back the way it was written.
                super::Settle::Released(queued) => {
                    st.cancel_and_join_parallel_compact();
                    store_unanswered(rt, st, queued);
                    break 'run (stop, last);
                }
            }
        }
    };

    Ok(stop)
}

/// Called with admission still held: history, accounting and the terminal
/// event are one ordered end, before another message can start its run.
fn finish_run(
    rt: &Runtime,
    st: &SessionState,
    began: i64,
    turn: i64,
    stop: StopReason,
    queued: Vec<super::Queued>,
) {
    if stop == StopReason::Cancelled {
        let why = st.cancel_reason();
        let why = if why.trim().is_empty() {
            "user or host cancel".to_string()
        } else {
            why
        };
        super::log::warn(
            rt,
            st.id,
            "turn",
            "cancelled",
            format!("Turn {turn} cancelled by {why}."),
        );
    }
    store_unanswered(rt, st, queued);
    let spent = (crate::store::now_ms().saturating_sub(began) + 500) / 1000;
    if let Ok(db) = rt.db.lock() {
        if let Ok(row) = db.get_session(st.id) {
            let _ = db.update_active_seconds(st.id, row.active_seconds + spent);
        }
    }
    emit(
        rt,
        Event::Done {
            session: st.id,
            turn,
            stop,
        },
    );
}

/// Drives one turn and settles every way it can end: a panic becomes a `done`
/// with a `Cancelled` stop, an error is reported and stored, and the stop the
/// frontend sees is decided here exactly once.
fn settle_turn(
    rt: &Runtime,
    st: &std::sync::Arc<SessionState>,
    turn: i64,
    awaiting_manual_reply: bool,
) -> (StopReason, i64) {
    match panic::catch("the turn", || drive(rt, st, turn, awaiting_manual_reply))
        .unwrap_or_else(Err)
    {
        Ok((stop, t)) => (stop, t),
        Err(Error::Cancelled) => (StopReason::Cancelled, turn),
        Err(e) => {
            report_turn_error(rt, st, turn, &e);
            (StopReason::Failed, turn)
        }
    }
}

fn report_turn_error(rt: &Runtime, st: &SessionState, turn: i64, e: &Error) {
    // The log keeps the failure as well: `Event::Error` ends the turn and its
    // words reach the conversation, and `/logs error` is the other place a
    // person looks — it used to hold nothing but the retry's category, so the
    // cause itself was nowhere in the log. One line, tags neutralized, because
    // a provider's body can run over several; raw upstream body sits in `detail.raw`.
    let raw = e.raw_log_payload();
    super::log::record(
        rt,
        st.id,
        crate::proto::LogLevel::Error,
        "turn",
        e.code(),
        crate::tools::notice::quote(&e.to_string()),
        (!raw.trim().is_empty()).then(|| serde_json::json!({ "raw": raw })),
    );
    emit(
        rt,
        Event::Error {
            session: Some(st.id),
            code: e.code().to_string(),
            message: e.to_string(),
        },
    );
    let db = panic::lock(&rt.db);
    let work = db
        .history_shared(st.id)
        .ok()
        .and_then(|history| super::work::source(&history))
        .map(|source| crate::store::sessions::Work {
            source,
            finished: false,
        });
    let _ = db.append_message(
        st.id,
        NewMessage {
            work,
            ..NewMessage::plain(turn, Role::Error, &e.to_string())
        },
    );
}

/// The label of the choice that keeps what the model wrote before the repeat,
/// and of the choice that throws it away. The recommended choice ends with
/// "(Recommended)", exactly as every form the model writes does.
pub const KEEP_LABEL: &str = "Keep up to the repeat (Recommended)";
pub const DISCARD_LABEL: &str = "Discard";

/// The model began repeating itself and the stream is already stopped: settle
/// the turn on what the person wants done with what it wrote before the repeat.
///
/// A turn cancelled while the form was open stays cancelled, and leaves the
/// screen exactly as a stop pressed during any other stream does.
fn settle_repetition(
    rt: &Runtime,
    st: &SessionState,
    turn: i64,
    hit: &degeneration::Hit,
    text: &mut String,
    thinking: &mut String,
    thought: Option<u64>,
) -> Result<(StopReason, i64)> {
    if st.cancel.load(Ordering::Relaxed) {
        store_answer(rt, st, turn, text, thinking, thought, false)?;
        return Ok((StopReason::Cancelled, turn));
    }
    super::log::warn(
        rt,
        st.id,
        "turn",
        "output_repetition",
        format!(
            "Stopped a repeating response: \"{}\" repeated {} times ({} bytes).",
            hit.unit, hit.repeats, hit.bytes
        ),
    );
    let keep = ask_about_repetition(rt, st, hit)?;
    if st.cancel.load(Ordering::Relaxed) {
        store_answer(rt, st, turn, text, thinking, thought, false)?;
        return Ok((StopReason::Cancelled, turn));
    }
    // What streamed is void — the repeat itself, and the copy of the kept text
    // the screen already drew — so the screen is cleared and then handed back
    // exactly what the stored row will hold. Live, view and replay agree.
    emit(rt, Event::StreamReset { session: st.id });
    if keep {
        let kept = hit
            .kept(match hit.part {
                degeneration::Part::Answer => text,
                degeneration::Part::Thinking => thinking,
            })
            .to_string();
        match hit.part {
            degeneration::Part::Answer => *text = kept,
            degeneration::Part::Thinking => *thinking = kept,
        }
        if !thinking.trim().is_empty() {
            emit(
                rt,
                Event::Thinking {
                    session: st.id,
                    delta: thinking.clone(),
                },
            );
        }
        if !text.is_empty() {
            emit(
                rt,
                Event::Text {
                    session: st.id,
                    delta: text.clone(),
                },
            );
        }
        store_answer(rt, st, turn, text, thinking, thought, true)?;
    }
    Ok((StopReason::End, turn))
}

/// One assistant row for what the model wrote, or nothing when it wrote
/// nothing. `finished` says whether this row completes the work the person's
/// prompt opened.
fn store_answer(
    rt: &Runtime,
    st: &SessionState,
    turn: i64,
    text: &str,
    thinking: &str,
    thought: Option<u64>,
    finished: bool,
) -> Result<()> {
    if text.trim().is_empty() && thinking.trim().is_empty() {
        return Ok(());
    }
    let db = panic::lock(&rt.db);
    let work = db
        .history_shared(st.id)
        .ok()
        .and_then(|history| super::work::source(&history))
        .map(|source| crate::store::sessions::Work { source, finished });
    db.append_message(
        st.id,
        NewMessage {
            work,
            tool_calls: None,
            reasoning: (!thinking.trim().is_empty()).then_some(thinking),
            thinking_tokens: thought,
            ..NewMessage::plain(turn, Role::Assistant, text)
        },
    )?;
    Ok(())
}

/// Ask, through the question form every frontend already draws, what should
/// become of the text written before the repeat. `true` means keep it.
///
/// Asked as a clarification form — the same one the model's own
/// `ask_user_questions` and a failed compaction use — rather than as a card of
/// its own (owner, 2026-11-02). Only an explicit choice of [`DISCARD_LABEL`]
/// throws the text away: a dismissed, blank, cancelled or timed-out form keeps
/// it, because discarding output the person paid for has to be their choice.
fn ask_about_repetition(rt: &Runtime, st: &SessionState, hit: &degeneration::Hit) -> Result<bool> {
    let mut questions = vec![Question {
        id: String::new(),
        title: "Repeating output".into(),
        question: format!(
            "The model began repeating the same text ({} times, {} bytes) and the stream was stopped. What should happen to what it wrote before the repeat?",
            hit.repeats, hit.bytes
        ),
        selection: Selection::Single,
        options: vec![
            OptionItem {
                id: String::new(),
                label: KEEP_LABEL.into(),
                description: "Store the text written before the repeat as the answer, as if the model had stopped there.".into(),
            },
            OptionItem {
                id: String::new(),
                label: DISCARD_LABEL.into(),
                description: "Store nothing: the message leaves the screen and the session keeps only your prompt.".into(),
            },
        ],
    }];
    crate::tools::questions::prepare(&mut questions);
    let discard = questions[0].options[1].id.clone();
    let req = st.questions.open(questions.clone());
    emit(
        rt,
        Event::QuestionsRequest {
            session: st.id,
            // No tool call owns this form: the engine stopped the stream itself.
            id: "repetition".into(),
            req: req.clone(),
            action: "Repeating output".into(),
            questions,
        },
    );
    let answer = st.questions.wait(
        &req,
        &st.cancel,
        rt.limits.config.duration("questions.timeout"),
    );
    emit(
        rt,
        Event::QuestionsResolved {
            session: st.id,
            req,
        },
    );
    Ok(!throws_away(&answer, &discard))
}

/// Whether this answer to the form throws the text away.
fn throws_away(answer: &Answer<Reply>, discard: &str) -> bool {
    match answer {
        Answer::Decided(Reply::Answered { answers }) => answers
            .iter()
            .any(|answer| answer.selected.iter().any(|choice| choice == discard)),
        // Nobody decided: the text that was written stays, as the person asked.
        _ => false,
    }
}

/// Queued messages that say something.
///
/// A wake used to be withdrawn from here when a `manage_process` report had
/// already told the model the same fact; the wake carries the report itself
/// now (owner, 2026-11-03), so nothing answers it and nothing is stripped. What
/// is left is the one rule that still holds: a message with no words and no
/// attachments is not a message.
fn speakable(_st: &SessionState, queued: Vec<super::Queued>) -> Vec<super::Queued> {
    queued
        .into_iter()
        .filter(|queued| !queued.text.trim().is_empty() || !queued.media.is_empty())
        .collect()
}

/// Every message waiting now, speakable ones only.
fn take_speakable_steers(st: &SessionState) -> Vec<super::Queued> {
    speakable(st, st.take_queued())
}

/// Store each message as a turn of its own, in order; the last turn allocated.
fn persist_all(rt: &Runtime, st: &SessionState, queued: &[super::Queued]) -> Result<i64> {
    let mut last = 0;
    for message in queued {
        // `persist_queued` announces the turn as it stores it.
        last = persist_queued(rt, st, message)?;
    }
    Ok(last)
}

/// Messages a stopped or failed run leaves behind, stored without an answer.
/// A row that cannot be written is said in the session's log: the run's `done`
/// must still be announced, or the frontend waits for it forever.
fn store_unanswered(rt: &Runtime, st: &SessionState, queued: Vec<super::Queued>) {
    for message in speakable(st, queued) {
        if let Err(e) = persist_queued(rt, st, &message) {
            super::log::warn(
                rt,
                st.id,
                "turn",
                e.code(),
                format!("Could not store a waiting message: {e}"),
            );
        }
    }
}

/// Answer what was waiting when the work that held the session ended without
/// taking it — a wake that arrived during a direct tool call or a manual
/// compaction. Called with the session held; nothing left to answer is not an
/// error, and the caller's guard lets the session go.
fn queued_batch(mut queued: Vec<super::Queued>) -> (Vec<super::Queued>, Vec<super::Queued>) {
    let end = match queued.iter().position(|queued| queued.manual_shell) {
        Some(0) => 1,
        Some(at) => at,
        None => queued.len(),
    };
    let rest = queued.split_off(end);
    (queued, rest)
}

pub fn run_queued(rt: &Runtime, st: &std::sync::Arc<SessionState>) -> Result<StopReason> {
    let _ = rt.limits.config.reload_if_changed();
    let (queued, rest) = queued_batch(take_speakable_steers(st));
    st.requeue_front(rest);
    let Some(last) = queued.last() else {
        return Ok(StopReason::End);
    };
    let (text, notification, manual) = (
        last.text.clone(),
        last.origin == super::Origin::Rune,
        last.manual_shell,
    );
    let turn = persist_all(rt, st, &queued)?;
    start(rt, st, turn, &text, notification, manual)
}

/// Store one queued message under the role its origin calls for, as a turn of
/// its own.
fn persist_queued(rt: &Runtime, st: &SessionState, queued: &super::Queued) -> Result<i64> {
    match queued.origin {
        super::Origin::User => persist_prompt_as(
            rt,
            st,
            &queued.text,
            &queued.media,
            false,
            queued.committed,
            true,
            queued.manual_shell,
        ),
        super::Origin::Rune => persist_notification(rt, st, &queued.text),
    }
}

/// Drain queued messages up through the first `!` manual shell (if any),
/// persisting each user message as a new turn in FIFO order while keeping
/// mid-turn Rune notifications attached to `active_turn` so they never split
/// the active turn or truncate it on `/rewind`. Also returns whether a manual
/// shell executed in this batch (so callers keep anything queued behind it
/// until the model has responded to the manual result).
fn take_steer_turn_ex(
    rt: &Runtime,
    st: &SessionState,
    active_turn: i64,
) -> Result<(Option<i64>, bool)> {
    let mut current = active_turn;
    let mut took_any = false;
    let mut ran_manual = false;
    for queued in speakable(st, st.take_queued_through_manual()) {
        took_any = true;
        match queued.origin {
            super::Origin::User => {
                let turn = persist_queued(rt, st, &queued)?;
                current = turn;
                if queued.manual_shell {
                    let executing = std::time::Instant::now();
                    super::manual_shell::execute(rt, st, turn, &queued.text)?;
                    ran_manual = true;
                    // Steers typed while it ran join the model's answer to it
                    // (owner, 2026-12-10); one queued before it started keeps
                    // its place, as the FIFO tests hold.
                    if let Some(merged) = merge_pending_steers(rt, st, current, executing)? {
                        current = merged;
                        took_any = true;
                    }
                }
            }
            super::Origin::Rune => {
                persist_notification_in_turn(rt, st, current, &queued.text)?;
            }
        }
    }
    Ok((took_any.then_some(current), ran_manual))
}

/// Steers that arrived while a manual shell was executing, stored before the
/// model answers it (owner, 2026-12-10): no API call for the result exists
/// yet, so one request carries the result and the message together instead
/// of the message waiting a whole turn behind the reply.
///
/// Stops before any queued `!` — a command behind another keeps the barrier —
/// and a message that queued BEFORE this one started keeps its place
/// (`arrived_at` is what tells the two apart). Rune's notifications stay
/// attached to the current turn, as everywhere else.
fn merge_pending_steers(
    rt: &Runtime,
    st: &SessionState,
    current: i64,
    since: std::time::Instant,
) -> Result<Option<i64>> {
    let taken = speakable(st, st.take_steers());
    let (fresh, waiting): (Vec<_>, Vec<_>) = taken
        .into_iter()
        .partition(|queued| queued.arrived_at >= since);
    if !waiting.is_empty() {
        st.requeue_front(waiting);
    }
    let mut current = current;
    let mut took = false;
    for queued in fresh {
        took = true;
        match queued.origin {
            super::Origin::User => current = persist_queued(rt, st, &queued)?,
            super::Origin::Rune => persist_notification_in_turn(rt, st, current, &queued.text)?,
        }
    }
    Ok(took.then_some(current))
}

/// Cadence B for loop warnings:
/// - 3, 6, 9, 12 (step +3, 3 intervals)
/// - 18, 24 (step +6, 2 intervals)
/// - 33, 42 (step +9, 2 intervals)
/// - 54, 66 (step +12, 2 intervals)
/// - 81, 96 (step +15, 2 intervals)
/// - ... (step increases by +3 every 2 intervals).
pub fn is_loop_warning_cadence(times: usize) -> bool {
    if times < 3 {
        return false;
    }
    if matches!(times, 3 | 6 | 9 | 12) {
        return true;
    }
    if times < 18 {
        return false;
    }
    let mut curr = 12usize;
    let mut step = 6usize;
    while curr < times {
        for _ in 0..2 {
            curr = curr.saturating_add(step);
            if curr == times {
                return true;
            }
            if curr > times {
                return false;
            }
        }
        step = step.saturating_add(3);
    }
    false
}

/// What makes two calls the same call: the tool and its arguments, without the
/// `action` sentence. The sentence is the model's words to the person, not part
/// of the request — a model that reworded it each time sent one request 54
/// times in a turn and was never told it was repeating itself (2026-10-10).
fn same_call(name: &str, args: &serde_json::Value) -> (String, String) {
    let mut args = args.clone();
    if let Some(fields) = args.as_object_mut() {
        fields.remove("action");
    }
    (name.to_string(), args.to_string())
}

fn drive(
    rt: &Runtime,
    st: &std::sync::Arc<SessionState>,
    mut turn: i64,
    mut awaiting_manual_reply: bool,
) -> Result<(StopReason, i64)> {
    panic::lock(&rt.settings).reload_providers();
    panic::lock(&rt.settings).reload_secrets();
    st.capabilities.refresh()?;
    st.rebuild_sandbox();
    // The session's classifier policy is the file as its first work found
    // it, whatever the mode (owner, 2026-10-13); later edits wait for a reload.
    crate::perm::classifier::pin(rt, st);
    report_unavailable(
        rt,
        st,
        &st.capabilities
            .connect_enabled(&st.registry, &st.cancel, &|server, roots| {
                super::call::authorize_mcp_roots(rt, st, server, roots)
            })?,
    );
    // The cached prefix: the same bytes for every request of every session —
    // a one-shot run's constant note rides after it (`prompt::system_text`).
    // Everything that moves is told through `super::context`.
    let system = super::prompt::system_text(&st.registry);
    // Validate the initial selection; each subsequent API request takes its own
    // complete session snapshot so switching models never interrupts a stream.
    if rt.provider.name() == "live" && st.settings().model.trim().is_empty() {
        return Err(Error::invalid(
            "No model selected — please select a model in settings (/settings) before sending prompts.",
        ));
    }

    // The provider/model and tool list of the previous request in this turn,
    // for the cache-miss check: only a request that extends that one should hit.
    let mut warm_route: Option<(String, String, usize)> = None;
    // Whether this turn already compacted because a provider said the request
    // was longer than the model's context.
    let mut overflow_compacted = false;
    let mut overflow_rejection = None;
    // Retry progress preserved across steer-only restarts on the same model so
    // backoff curves and global attempt limits are never reset to attempt 1.
    let mut retry_carry: Option<crate::retry::Progress> = None;
    let mut logged_retry_attempt: Option<u32> = None;
    // Only drain steers at the top of `drive()` when repeating after a
    // retry restart, ContextOverflow, Continuation, or completed tool batch —
    // never on iteration 0 before the first API request is sent.
    let mut drain_steer_before_request = false;
    // How often each exact call (`same_call`) has been made in this turn,
    // whether it worked or not.
    let mut made: std::collections::HashMap<(String, String), usize> =
        std::collections::HashMap::new();

    loop {
        if st.cancel.load(Ordering::Relaxed) {
            return Ok((StopReason::Cancelled, turn));
        }

        // Another Rune process wrote rune.toml: every knob this turn reads —
        // limits, policy, enabled skills and MCP servers — must honour it from
        // this round on, exactly as a change made in this window does. Gated on
        // the configuration actually changing — by its generation, so a change
        // a Settings read or a background monitor took in first is still acted
        // on here — because a capability refresh walks the skills tree and a
        // turn can run many rounds.
        let _ = rt.limits.config.reload_if_changed();
        let generation = rt.limits.config.generation();
        if st.configuration_seen.swap(generation, Ordering::AcqRel) != generation {
            super::log::info(
                rt,
                st.id,
                "config",
                "reloaded",
                "rune.toml changed; the new settings apply from this request on.",
            );
            crate::perm::classifier::invalidate(st);
            let _ = st.capabilities.refresh();
            report_unavailable(
                rt,
                st,
                &st.capabilities
                    .connect_enabled(&st.registry, &st.cancel, &|server, roots| {
                        super::call::authorize_mcp_roots(rt, st, server, roots)
                    })?,
            );
            panic::lock(&rt.settings).reload_providers();
            panic::lock(&rt.settings).reload_secrets();
        }
        // A path grant persisted by another Rune process — "always allow" in a
        // second window, or `rune -permission revoke`'s counterpart — belongs to
        // every session on this project, not only the one that asked.
        let standing = crate::engine::standing_reach(&rt.db, &st.project);
        st.reseed_reach(&standing);
        st.reseed_services(crate::engine::standing_services(&rt.db, &st.project));
        // After both: a refresh above may have changed the skill roots, and a
        // tool in the last round may have created the MCP media root.
        st.sync_sandbox();

        // Drain any steer / notification / `!` manual shell that arrived before
        // building this request (only after tools, retry restart,
        // ContextOverflow, or Continuation — never before the first API call
        // on iteration 0). Skip when a manual shell just ran and the model has
        // not yet responded to its result.
        if drain_steer_before_request && !awaiting_manual_reply {
            let (next, ran_manual) = take_steer_turn_ex(rt, st, turn)?;
            if let Some(next) = next {
                turn = next;
            }
            if ran_manual {
                awaiting_manual_reply = true;
            }
            if st.cancel.load(Ordering::Relaxed) {
                return Ok((StopReason::Cancelled, turn));
            }
        }

        // Model/parameter switch: if settings were updated in SQLite by another
        // process or concurrent command, sync into the session state so the NEXT
        // API request boundary reflects the new selection immediately mid-turn.
        if let Ok(Some(json)) = panic::lock(&rt.db).settings_json(st.id) {
            if let Ok(db_settings) = serde_json::from_str::<crate::settings::ModelSettings>(&json) {
                if db_settings != st.settings() {
                    st.set_settings(db_settings);
                }
            }
        }

        // Request-boundary switch: keep the in-flight stream untouched, then use
        // the newly selected provider/model AND its generation parameters together.
        // This snapshot also owns the accounting and tool-policy context for the
        // response, even if the user changes the selection again while it streams.
        let settings = st.settings();
        // Before the request is built, not after it fails: a transcript that has
        // outgrown the model's window is rejected outright, and the rejection
        // arrives after the call was already paid for. A summariser that fails
        // is said in the log and the person is asked whether to try again
        // (owner, 2026-10-13): yes retries and the turn goes on; no stops the
        // turn, which would otherwise send a request too long for its model.
        let force = st.take_compaction();
        // Read once per round and shared: compaction decides over these rows
        // and the request is built from them. Dropped with this round, so the
        // next append extends the store's copy in place.
        let mut transcript = panic::lock(&rt.db).history_shared(st.id)?;
        let mut compaction = compact::maybe_compact_with(
            rt,
            st,
            &settings,
            &system,
            force || overflow_rejection.is_some(),
            &transcript,
        );
        loop {
            match compaction {
                // A compaction is the sanctioned prefix reset: the next request
                // is cold by design.
                Ok(true) => {
                    warm_route = None;
                    overflow_rejection = None;
                    break;
                }
                Ok(false) => {
                    if let Some(error) = overflow_rejection.take() {
                        return Err(error);
                    }
                    break;
                }
                Err(Error::Cancelled) => return Ok((StopReason::Cancelled, turn)),
                Err(e) => {
                    let raw = e.raw_log_payload();
                    super::log::record(
                        rt,
                        st.id,
                        crate::proto::LogLevel::Warn,
                        "compact",
                        e.code(),
                        format!("Could not summarise history: {e}"),
                        (!raw.trim().is_empty()).then(|| serde_json::json!({ "raw": raw })),
                    );
                    match compact::ask_retry(rt, st, &e) {
                        // Asked for again on purpose: due or not by the
                        // estimate, it was due when it failed.
                        compact::Retry::Again => {
                            compaction = compact::maybe_compact_with(
                                rt,
                                st,
                                &settings,
                                &system,
                                true,
                                &transcript,
                            )
                        }
                        compact::Retry::Stop => return Err(e),
                        compact::Retry::Cancelled => return Ok((StopReason::Cancelled, turn)),
                    }
                }
            }
        }
        if st.cancel.load(Ordering::Relaxed) {
            return Ok((StopReason::Cancelled, turn));
        }

        // What changed since the model was last told — a status value, a memory
        // index this session's own write pushed over budget — is written now,
        // as rows of its own, before the request that carries them.
        let compaction = panic::lock(&rt.db).compaction(st.id)?;
        let updated = {
            let held = compact::apply(
                transcript.iter().collect::<Vec<_>>(),
                compaction.as_ref().map(|c| c.through_id),
            );
            super::context::before_request(rt, st, &settings, compaction.as_ref(), &held, turn)?
        };
        if updated {
            transcript = panic::lock(&rt.db).history_shared(st.id)?;
        }
        let messages = history(rt, st, &settings, compaction.as_ref(), &transcript)?;
        drop(transcript);
        let declared = st.registry.declared();
        // The provider owns tokenization and context admission. Rune has already
        // bounded its own tool/attachment bytes; do not turn character estimates
        // into a false provider-context rejection for text or any binary media.
        let request = Request {
            control: crate::provider::RequestControl {
                cancel: Some(st.cancel.clone()),
                attachment_text_chars: Some(
                    rt.limits.config.number("attachments.max_text_chars") as usize
                ),
                ..Default::default()
            },
            system: system.clone(),
            messages,
            tools: declared.list.clone(),
            settings: settings.clone(),
        };

        if st.cancel.load(Ordering::Relaxed) {
            return Ok((StopReason::Cancelled, turn));
        }
        let mut text = String::new();
        let mut thinking = String::new();
        // What Anthropic billed of this round's thinking, through a door that
        // asked it to count (`Chunk::ThinkingTokens`): the message's own fact.
        let mut thought: Option<u64> = None;
        let mut calls: Vec<(String, String, serde_json::Value)> = Vec::new();
        let mut terminal_preview_shell = None;
        let mut invalid_calls = std::collections::HashMap::new();
        let mut continuation = None;
        let mut completion = None;
        let mut accounting_error = None;
        let mut restart_request = false;
        let mut restart_for_steer = false;
        let mut checked_at = None;
        // The model repeating itself: something no legitimate output does, and
        // the one thing a runaway response costs before it can be stopped.
        let mut repetition = Watch::new();
        let cancel = st.cancel.clone();

        let stream_res = {
            let _retry_scope = crate::retry::CarryScope::enter(&mut retry_carry);
            rt.provider.stream(&request, &mut |chunk| {
                if cancel.load(Ordering::Relaxed) && !matches!(&chunk, Chunk::Usage { .. }) {
                    return Flow::Stop;
                }
                match chunk {
                    Chunk::Text(delta) => {
                        // Watched before it is stored or drawn: once the end of
                        // the answer has become a loop, what follows is nobody's
                        // answer, and a few kilobytes of it are already on
                        // screen.
                        if repetition
                            .push(degeneration::Part::Answer, &delta)
                            .is_some()
                        {
                            return Flow::Stop;
                        }
                        text.push_str(&delta);
                        emit(
                            rt,
                            Event::Text {
                                session: st.id,
                                delta,
                            },
                        );
                    }
                    Chunk::Thinking(delta) => {
                        if repetition
                            .push(degeneration::Part::Thinking, &delta)
                            .is_some()
                        {
                            return Flow::Stop;
                        }
                        thinking.push_str(&delta);
                        emit(
                            rt,
                            Event::Thinking {
                                session: st.id,
                                delta,
                            },
                        );
                    }
                    Chunk::ToolArgs {
                        id,
                        index,
                        name,
                        delta,
                    } => {
                        let shell = st
                            .registry
                            .get(&name)
                            .ok()
                            .filter(|tool| tool.name() == "terminal_use")
                            .map(|_| {
                                terminal_preview_shell
                                    .get_or_insert_with(|| {
                                        crate::shell::ShellInfo::new(
                                            &crate::tools::terminal::shell(
                                                &rt.limits.config.text("terminal.shell"),
                                            ),
                                        )
                                    })
                                    .clone()
                            });
                        emit(
                            rt,
                            Event::ToolArgs {
                                session: st.id,
                                id,
                                index,
                                name,
                                delta,
                                shell,
                            },
                        );
                    }
                    Chunk::ThinkingTokens { tokens, billed } => {
                        if billed {
                            thought = Some(tokens);
                        }
                        emit(
                            rt,
                            Event::ThinkingTokens {
                                session: st.id,
                                tokens,
                                billed,
                            },
                        );
                    }
                    Chunk::ToolCall { id, name, args } => calls.push((id, name, args)),
                    Chunk::InvalidToolCall { id, name, reason } => {
                        invalid_calls.insert(id.clone(), reason);
                        calls.push((id, name, serde_json::json!({})));
                        continuation = None;
                    }
                    Chunk::Continuation(native) => continuation = Some(native),
                    Chunk::Finished(end) => {
                        completion = Some(end.clone());
                        emit(
                            rt,
                            Event::Completion {
                                session: st.id,
                                completion: end,
                            },
                        );
                    }
                    Chunk::Usage {
                        input,
                        output,
                        cached,
                        details,
                    } => {
                        let cost = panic::lock(&rt.settings).price_of(
                            &settings.provider,
                            &settings.model,
                            input,
                            output,
                            cached,
                            &details,
                        );
                        if let Err(error) = panic::lock(&rt.db).record_usage_role(
                            st.id,
                            turn,
                            input,
                            output,
                            cached,
                            cost,
                            &settings.provider,
                            &settings.model,
                            "agent",
                            &details,
                        ) {
                            accounting_error = Some(error);
                        }
                        super::log::usage(
                            rt,
                            st.id,
                            "agent",
                            &settings.model,
                            input,
                            output,
                            cached,
                            cost,
                            &details,
                        );
                        let warm = warm_route.as_ref().is_some_and(|(provider, model, tools)| {
                            provider == &settings.provider
                                && model == &settings.model
                                && *tools == request.tools.len()
                        });
                        if let Some(message) = panic::lock(&st.cache_watch).observe(
                            &settings.provider,
                            &settings.model,
                            warm,
                            input,
                            cached,
                        ) {
                            super::log::warn(rt, st.id, "cache", "cache_miss", message);
                        }
                        emit(
                            rt,
                            Event::Usage {
                                session: st.id,
                                input,
                                output,
                                cached,
                                cost,
                                details: Box::new(details),
                            },
                        );
                        super::spend::publish(rt, st.id);
                    }
                    Chunk::Reset => {
                        text.clear();
                        thinking.clear();
                        thought = None;
                        calls.clear();
                        terminal_preview_shell = None;
                        invalid_calls.clear();
                        continuation = None;
                        completion = None;
                        // The failed attempt's text is void, so nothing watched
                        // of it belongs to the response that replaces it.
                        repetition.clear();
                        emit(rt, Event::StreamReset { session: st.id });
                    }
                    Chunk::Retrying {
                        attempt,
                        of,
                        wait_ms,
                        rotated,
                        reason,
                        error,
                        raw_error,
                        per_key,
                        key,
                        keys,
                        label,
                        total,
                    } => {
                        // Once per overall attempt: the countdown repeats this
                        // chunk ten times a second, and `attempt` resets to 1
                        // on key rotation while `total` is strictly monotonic.
                        if logged_retry_attempt != Some(total) {
                            logged_retry_attempt = Some(total);
                            // The message is the failure itself; the raw upstream
                            // payload is kept in `detail.raw` so `/logs` Enter
                            // shows the real response instead of a synthetic object.
                            let raw_body = raw_error
                                .as_deref()
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or(error.as_str());
                            super::log::record(
                                rt,
                                st.id,
                                crate::proto::LogLevel::Warn,
                                "retry",
                                "retrying",
                                format!(
                                    "The request failed: {error}; attempt {attempt} of {per_key} on {} ({total} of {of} overall) in {}s{}.",
                                    if label.is_empty() {
                                        format!("key {key} of {keys}")
                                    } else {
                                        format!("{label}, key {key} of {keys}")
                                    },
                                    wait_ms.div_ceil(1000),
                                    if rotated { " with the next API key" } else { "" }
                                ),
                                Some(serde_json::json!({
                                    "reason": reason,
                                    "raw": raw_body,
                                })),
                            );
                        }
                        // A countdown sends this ten times a second; the selection —
                        // which the user may change while waiting — is read at most
                        // twice a second, not on every tick (audit RT9). When new
                        // input is already waiting, also check settings at once so a
                        // concurrent model switch resets cleanly instead of carrying
                        // over the previous model's retry progress.
                        let pending_input = !awaiting_manual_reply && st.has_pending_input();
                        let due = pending_input
                            || checked_at.is_none_or(|at: std::time::Instant| {
                                at.elapsed() >= std::time::Duration::from_millis(500)
                            });
                        let latest = due
                            .then(|| {
                                checked_at = Some(std::time::Instant::now());
                                panic::lock(&rt.db).settings_json(st.id).ok().flatten()
                            })
                            .flatten();
                        if let Some(latest) = latest.and_then(|json| {
                            serde_json::from_str::<crate::settings::ModelSettings>(&json).ok()
                        }) {
                            // The failed attempt's output is void either way, so a
                            // new selection takes over at once.
                            if latest != settings {
                                if !(text.is_empty() && thinking.is_empty() && calls.is_empty()) {
                                    text.clear();
                                    thinking.clear();
                                    calls.clear();
                                    invalid_calls.clear();
                                    emit(rt, Event::StreamReset { session: st.id });
                                }
                                continuation = None;
                                completion = None;
                                restart_request = true;
                                restart_for_steer = false;
                                super::log::info(
                                    rt,
                                    st.id,
                                    "retry",
                                    "settings_changed",
                                    format!(
                                        "Restarting request with updated model selection: {}:{}.",
                                        latest.provider, latest.model
                                    ),
                                );
                                emit(
                                    rt,
                                    Event::Retrying {
                                        session: st.id,
                                        attempt,
                                        of,
                                        wait_ms: 0,
                                        rotated: false,
                                        reason: "Request settings changed".into(),
                                        per_key,
                                        key,
                                        keys,
                                        label: label.clone(),
                                        total,
                                    },
                                );
                                return Flow::Stop;
                            }
                        }
                        if pending_input {
                            if !(text.is_empty() && thinking.is_empty() && calls.is_empty()) {
                                text.clear();
                                thinking.clear();
                                calls.clear();
                                invalid_calls.clear();
                                emit(rt, Event::StreamReset { session: st.id });
                            }
                            continuation = None;
                            completion = None;
                            restart_request = true;
                            restart_for_steer = true;
                            emit(
                                rt,
                                Event::Retrying {
                                    session: st.id,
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
                                },
                            );
                            return Flow::Stop;
                        }
                        emit(
                            rt,
                            Event::Retrying {
                                session: st.id,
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
                            },
                        );
                    }
                }
                Flow::Continue
            })
        };

        // Token accounting records what a turn cost; it is not the turn. A database
        // that refused the write has already refused the work, so taking the turn
        // down over it would throw away a response the model had produced and the
        // user had paid for. Reported, and the turn carries on.
        if let Some(error) = accounting_error {
            super::log::warn(
                rt,
                st.id,
                "usage",
                error.code(),
                format!("could not record token usage: {error}"),
            );
        }
        if restart_request && !st.cancel.load(Ordering::Relaxed) {
            if !restart_for_steer {
                retry_carry = None;
                logged_retry_attempt = None;
            }
            drain_steer_before_request = true;
            // Retry has produced no committed response. Preserve the turn/tool
            // results, then rebuild route, generation settings, history, steers,
            // and compaction admission together rather than resending the stale body.
            continue;
        }
        retry_carry = None;
        logged_retry_attempt = None;
        warm_route = Some((
            settings.provider.clone(),
            settings.model.clone(),
            request.tools.len(),
        ));
        // The model repeated itself: the stream is already stopped, and the run
        // of repeated bytes is not an answer. What it wrote before the repeat is
        // the person's to keep or discard, so the turn settles on their answer
        // rather than on an error nobody can act on.
        if let Some(hit) = repetition.hit().cloned() {
            return settle_repetition(rt, st, turn, &hit, &mut text, &mut thinking, thought);
        }
        match stream_res {
            Ok(()) => {}
            Err(Error::Cancelled) if st.cancel.load(Ordering::Relaxed) => {}
            // Longer than the model's context: compact, once, and send again.
            // A second overflow after compacting is reported as it is.
            Err(error @ Error::ContextOverflow(_)) if !overflow_compacted => {
                let raw = error.raw_log_payload();
                super::log::record(
                    rt,
                    st.id,
                    crate::proto::LogLevel::Warn,
                    "context",
                    "context_overflow",
                    format!("Request exceeded model context limit; compacting history and retrying: {error}"),
                    (!raw.trim().is_empty()).then(|| serde_json::json!({ "raw": raw })),
                );
                overflow_compacted = true;
                overflow_rejection = Some(error);
                drain_steer_before_request = true;
                continue;
            }
            // Cut off at the output limit: the owner's contract keeps what
            // was written — on screen and in the transcript alike — and ends
            // the turn saying why, rather than repeating a request that would
            // stop at the same place.
            Err(e @ Error::Incomplete(_)) => {
                if !text.trim().is_empty() || !thinking.trim().is_empty() {
                    let db = panic::lock(&rt.db);
                    db.append_message(
                        st.id,
                        NewMessage {
                            tool_calls: None,
                            reasoning: (!thinking.trim().is_empty()).then_some(thinking.as_str()),
                            thinking_tokens: thought,
                            ..NewMessage::plain(turn, Role::Assistant, &text)
                        },
                    )?;
                }
                return Err(e);
            }
            Err(e) => return Err(e),
        }

        if st.cancel.load(Ordering::Relaxed) {
            if !text.trim().is_empty() || !thinking.trim().is_empty() {
                let db = panic::lock(&rt.db);
                let _ = db.append_message(
                    st.id,
                    NewMessage {
                        tool_calls: None,
                        reasoning: (!thinking.trim().is_empty()).then_some(thinking.as_str()),
                        thinking_tokens: thought,
                        ..NewMessage::plain(turn, Role::Assistant, &text)
                    },
                );
            }
            return Ok((StopReason::Cancelled, turn));
        }
        awaiting_manual_reply = false;

        let mut seen = std::collections::HashSet::new();
        if calls
            .iter()
            .any(|(id, _, _)| id.is_empty() || !seen.insert(id.clone()))
        {
            return Err(Error::Provider(
                "duplicate or empty tool call ID in response".into(),
            ));
        }
        let mut prior_ids: std::collections::HashSet<String> = request
            .messages
            .iter()
            .flat_map(|m| {
                m.tool_calls
                    .iter()
                    .map(|c| c.id.clone())
                    .chain(m.tool_call_id.clone())
            })
            .collect();
        for (id, _, _) in &mut calls {
            if let Some(unique_id) = unique_id(id, &mut prior_ids) {
                let old_id = std::mem::replace(id, unique_id.clone());
                if let Some(reason) = invalid_calls.remove(&old_id) {
                    invalid_calls.insert(unique_id.clone(), reason);
                }
                remap_continuation(continuation.as_mut(), &old_id, &unique_id);
            }
        }
        let mut calls = plan_calls(rt, calls);
        for call in &mut calls {
            if let Some(reason) = invalid_calls.remove(&call.id) {
                call.refusal = Some(Error::invalid(reason));
            }
            let resolved = st.registry.get(&call.name);
            if let Ok(tool) = &resolved {
                // Before anything reads the arguments: validation below, the
                // history row after it, and the tool itself all have to see the
                // same thing, and the sentence has to exist before any of them.
                crate::tools::canonical_args(tool.as_ref(), &mut call.args);
                crate::tools::ensure_action(&mut call.args, tool.as_ref());
            }
            // Keep the variant, not prose: Invalid/NotFound never mean that
            // the tool ran. The execution path also validates before the gate.
            if call.refusal.is_none() {
                match resolved {
                    Ok(tool) => {
                        if let Err(error) = tool.validate(&call.args) {
                            call.refusal = Some(error);
                        }
                    }
                    Err(error) => call.refusal = Some(error),
                }
            }
        }
        // Stored whenever the model produced *anything*, including a turn that
        // was only tool calls. Text-only storage was the bug: the calls vanished
        // from history, so the next request carried tool results answering
        // nothing — a transcript a real provider rejects.
        if !text.trim().is_empty() || !calls.is_empty() {
            let refs: Vec<CallRef> = calls
                .iter()
                .map(|call| CallRef {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    args: call.args.to_string(),
                })
                .collect();
            let native = continuation
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;
            let encoded = if refs.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&refs)?)
            };
            let db = panic::lock(&rt.db);
            let history = db.history_shared(st.id)?;
            let work = super::work::source(&history).map(|source| crate::store::sessions::Work {
                source,
                finished: calls.is_empty()
                    && !completion.as_ref().is_some_and(|c| {
                        c.category == crate::provider::FinishCategory::Continuation
                    }),
            });
            db.append_message(
                st.id,
                NewMessage {
                    work,
                    continuation: native.as_deref(),
                    tool_calls: encoded.as_deref(),
                    reasoning: (!thinking.trim().is_empty()).then_some(thinking.as_str()),
                    thinking_tokens: thought,
                    ..NewMessage::plain(turn, Role::Assistant, &text)
                },
            )?;
        }

        // The SSE request has ended and its assistant message is persisted.
        // Compaction may run NOW, even if returned tools wait for permission;
        // cut_point excludes unresolved tool groups from the summarized range.
        // A failure here is not asked about while this response's calls wait:
        // the compaction is asked for again, so the next request boundary —
        // after the calls — runs it and asks whether to retry if it fails.
        if st.take_compaction() {
            if !calls.is_empty() {
                // Start or keep Phase 1 running concurrently while this round's
                // tool calls classify and execute. `start_parallel_while_busy`
                // leaves `admission.compact = true`, so the request boundary at
                // the top of `drive()` still blocks the main model API call
                // until compaction finishes and commits.
                compact::start_parallel_while_busy(rt, st, &settings);
            } else if let Err(e) = compact::maybe_compact(rt, st, &settings, &system, true) {
                let raw = e.raw_log_payload();
                super::log::record(
                    rt,
                    st.id,
                    crate::proto::LogLevel::Warn,
                    "compact",
                    "compact_failed",
                    format!("Could not compact history: {e}"),
                    (!raw.trim().is_empty()).then(|| serde_json::json!({ "raw": raw })),
                );
                if !matches!(e, Error::Cancelled) {
                    st.ask_compaction();
                }
            }
        }
        let descriptors: Vec<_> = calls
            .iter()
            .filter(|c| c.refusal.is_none())
            .map(|c| crate::perm::classifier::Call {
                id: &c.id,
                name: &c.name,
                args: &c.args,
            })
            .collect();
        if !descriptors.is_empty() {
            if let Err(e) = crate::perm::classifier::prepare(rt, st, turn, &settings, &descriptors)
            {
                if !matches!(e, Error::Cancelled) {
                    let raw = e.raw_log_payload();
                    super::log::record(
                        rt,
                        st.id,
                        crate::proto::LogLevel::Warn,
                        "classifier",
                        e.code(),
                        format!("Classifier supervision unavailable: {e}"),
                        (!raw.trim().is_empty()).then(|| serde_json::json!({ "raw": raw })),
                    );
                }
                let config = crate::perm::classifier::configuration(rt);
                for c in &mut calls {
                    if c.refusal.is_none()
                        && matches!(call::asks_person(st, &c.name, &c.args), Ok(false))
                        && !config
                            .as_ref()
                            .is_ok_and(|cfg| crate::perm::classifier::excluded(cfg, &c.name))
                    {
                        c.refusal = Some(match &e {
                            Error::Classifier(supervision) => {
                                Error::Classifier(supervision.clone())
                            }
                            Error::Cancelled => Error::Cancelled,
                            other => Error::Classifier(crate::error::Supervision::undecided(
                                "classifier_unavailable",
                                other.to_string(),
                            )),
                        });
                    }
                }
            }
        }

        if calls.is_empty() {
            if completion
                .as_ref()
                .is_some_and(|c| c.category == crate::provider::FinishCategory::Continuation)
            {
                drain_steer_before_request = true;
                continue;
            }
            let (next, ran_manual) = take_steer_turn_ex(rt, st, turn)?;
            match next {
                Some(next) => {
                    turn = next;
                    awaiting_manual_reply = ran_manual;
                    drain_steer_before_request = false;
                    continue;
                }
                None => {
                    return Ok((
                        if completion
                            .as_ref()
                            .is_some_and(|c| c.category == crate::provider::FinishCategory::Refusal)
                        {
                            StopReason::Refused
                        } else {
                            StopReason::End
                        },
                        turn,
                    ));
                }
            }
        }

        // Consecutive calls that merely read run together (owner, 2026-10-06,
        // the split Claude Code makes); every other call runs on its own, in
        // the model's order. Each result is recorded in that order either way,
        // and a call on its own is recorded before the next one starts — the
        // history reads exactly as if every call had run one by one.
        let mut next = 0;
        let mut pending_loop_warnings = Vec::new();
        let mut pending_plan_reminder = None;
        while next < calls.len() {
            let end = together(rt, st, &calls, next);
            let batch = &mut calls[next..end];
            next += batch.len();
            // Pre-compute each call's repetition count in model order so parallel
            // workers can report `Event::ToolResult` immediately upon completion
            // without waiting for slower siblings while keeping deterministic counts.
            let mut batch_times = Vec::with_capacity(batch.len());
            for call in batch.iter() {
                let times = made
                    .entry(same_call(&call.name, &call.args))
                    .or_insert(0usize);
                *times += 1;
                batch_times.push(*times);
            }
            let settled_batch = match batch {
                [call] => {
                    let result = call::run(
                        rt,
                        st,
                        turn,
                        &call.id,
                        &call.name,
                        &call.args,
                        call.refusal.take(),
                    );
                    vec![settle_and_report_call(rt, st, call, batch_times[0], result)]
                }
                _ => run_together(rt, st, turn, batch, &batch_times),
            };
            for ((call, times), settled) in batch.iter().zip(batch_times).zip(settled_batch) {
                let SettledCall {
                    abandoned,
                    mut finished,
                    reported,
                } = settled;
                if is_loop_warning_cadence(times) {
                    let firm = times >= 6;
                    // A repeated process_control is not a report being polled:
                    // there is no report left to ask for, only a wake to await.
                    let is_bg_poll = call.name == "process_control";
                    pending_loop_warnings.push((call.name.clone(), times, firm, is_bg_poll));
                }
                if !finished.ok {
                    let code = finished
                        .detail
                        .as_ref()
                        .and_then(|d| d["code"].as_str())
                        .unwrap_or("");
                    if matches!(code, "denied" | "classifier_denied" | "jail" | "internal")
                        || code.starts_with("classifier_")
                    {
                        super::log::record(
                            rt,
                            st.id,
                            if code == "internal" {
                                crate::proto::LogLevel::Error
                            } else {
                                crate::proto::LogLevel::Warn
                            },
                            if code.starts_with("classifier") {
                                "classifier"
                            } else {
                                "perm"
                            },
                            code,
                            format!("{}: {}", call.name, finished.summary),
                            Some(serde_json::json!({ "text": finished.content })),
                        );
                    }
                }
                reported?;

                // Advance the plan reminder clock per completed tool call.
                // The notice itself is emitted at the round boundary after all
                // tool results are recorded to preserve wire protocol ordering.
                if let Some(plan) = st.tasks.reminder_due(st.id, crate::store::now_ms())? {
                    pending_plan_reminder = Some(plan);
                }

                // The memory index was written: the next request checks it against
                // its budget (`context::before_request`), whichever tool wrote it.
                // A part of the context the model wrote itself is not news to it.
                if let Some(path) = finished
                    .detail
                    .as_ref()
                    .and_then(|detail| detail["path"].as_str())
                    .filter(|_| finished.ok)
                {
                    if crate::memory::is_index(path) {
                        st.memory_written.store(true, Ordering::Release);
                    }
                    super::context::written(rt, st, path);
                }

                {
                    let db = panic::lock(&rt.db);
                    seal_media(rt, &mut finished.media);
                    let media = (!finished.media.is_empty())
                        .then(|| serde_json::to_string(&finished.media))
                        .transpose()?;
                    db.append_message(
                        st.id,
                        NewMessage {
                            media: media.as_deref(),
                            tool_call_id: Some(&call.id),
                            tool_name: Some(&call.name),
                            ..NewMessage::plain(turn, Role::Tool, &finished.content)
                        },
                    )?;
                }

                // New human answers invalidate decisions prepared before the form.
                // The history append above must precede the next classifier request.
                if call.name == "ask_user_questions" && finished.ok {
                    crate::perm::classifier::invalidate(st);
                }

                // The turn was abandoned. It unwinds only here, with the call closed
                // in the audit trail and answered in the history: a tool call left
                // without a result is a transcript no model can be asked to continue
                // from, and it was left exactly that way before.
                if abandoned {
                    crate::perm::classifier::invalidate(st);
                }
            }
        }

        // Loop warnings and plan reminders belong at the boundary between model rounds,
        // strictly after every tool call of the current turn has its Role::Tool row recorded.
        // Interleaving a context row between an assistant's tool_calls and their tool results
        // violates the wire protocol of OpenAI and other strict endpoints.
        for (tool_name, times, firm, is_bg_poll) in pending_loop_warnings {
            let _ = super::context::loop_warning(rt, st, turn, &tool_name, times, firm, is_bg_poll);
        }
        if let Some(plan) = pending_plan_reminder {
            super::context::plan_reminder(rt, st, turn, &plan)?;
        }
        drain_steer_before_request = true;
    }
}

/// An MCP server that could not be reached is the user's to know about; the
/// model learns it from the call that needs the server, which fails saying so.
fn report_unavailable(rt: &Runtime, st: &SessionState, errors: &[serde_json::Value]) {
    for error in errors {
        let server = error["server"].as_str().unwrap_or("?");
        let stderr = st.capabilities.mcp_stderr_tail(server);
        super::log::record(
            rt,
            st.id,
            crate::proto::LogLevel::Warn,
            "mcp",
            "mcp_unavailable",
            format!(
                "MCP server {server} is unavailable: {}",
                error["error"].as_str().unwrap_or("unknown error")
            ),
            stderr.map(|raw| serde_json::json!({ "raw": raw })),
        );
    }
}

struct PlannedCall {
    id: String,
    name: String,
    args: serde_json::Value,
    refusal: Option<Error>,
}

/// Where the batch starting at `from` ends: past every consecutive call that
/// may run alongside the others ([`call::concurrent`]), or just past `from`
/// when it may not. Asked as each batch is about to run, so a grant given to
/// an earlier call already counts.
fn together(rt: &Runtime, st: &SessionState, calls: &[PlannedCall], from: usize) -> usize {
    let may = |call: &PlannedCall| {
        call.refusal.is_none() && call::concurrent(rt, st, &call.name, &call.args)
    };
    if !may(&calls[from]) {
        return from + 1;
    }
    calls[from + 1..]
        .iter()
        .position(|call| !may(call))
        .map_or(calls.len(), |offset| from + 1 + offset)
}

struct SettledCall {
    abandoned: bool,
    finished: Finished,
    reported: Result<()>,
}

fn settle_and_report_call(
    rt: &Runtime,
    st: &SessionState,
    call: &PlannedCall,
    times: usize,
    result: Result<crate::tools::Outcome>,
) -> SettledCall {
    let abandoned = matches!(&result, Err(e) if call::turn_was_cancelled(st, e));
    let mut finished = match result {
        Err(Error::Cancelled) => Finished::stopped(),
        other => Finished::for_call(st, &call.name, other),
    };
    if !finished.ok && times >= 3 {
        let status = crate::tools::notice::status::REPEATED_FAILURE;
        finished.status = Some(status.to_string());
        if let Some(detail) = finished
            .detail
            .as_mut()
            .and_then(serde_json::Value::as_object_mut)
        {
            detail.insert("status".into(), serde_json::json!(status));
        }
    }
    finished.explain_terminal_recovery(st, &call.name);
    let reported = call::report(rt, st, &call.id, &finished);
    SettledCall {
        abandoned,
        finished,
        reported,
    }
}

/// Run `batch` — calls [`together`] let in — all at the same time. Each member
/// is announced in model order before threads begin and emits `Event::ToolResult`
/// immediately when its own execution finishes so the UI updates live without
/// blocking behind slower siblings, while the caller records `Role::Tool`
/// history rows in exact model order once the batch finishes.
fn run_together(
    rt: &Runtime,
    st: &SessionState,
    turn: i64,
    batch: &[PlannedCall],
    batch_times: &[usize],
) -> Vec<SettledCall> {
    let width = batch.len();
    let announced: Vec<std::sync::Mutex<Option<Result<call::PreAnnounced<'_>>>>> = batch
        .iter()
        .map(|call| {
            std::sync::Mutex::new(Some(call::announce_for_batch(
                rt, st, turn, &call.id, &call.name, &call.args,
            )))
        })
        .collect();
    let taken = std::sync::atomic::AtomicUsize::new(0);
    let slots: Vec<std::sync::Mutex<Option<SettledCall>>> =
        batch.iter().map(|_| std::sync::Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..width {
            scope.spawn(|| loop {
                let index = taken.fetch_add(1, Ordering::Relaxed);
                let Some(call) = batch.get(index) else {
                    break;
                };
                let pre = panic::lock(&announced[index]).take();
                let result = match pre {
                    Some(Ok(pre)) => panic::catch(&call.name, || {
                        call::run_announced_alongside(
                            rt, st, turn, &call.id, &call.name, &call.args, pre,
                        )
                    })
                    .unwrap_or_else(Err),
                    Some(Err(e)) => Err(e),
                    None => Err(Error::Internal("the call never started".into())),
                };
                let settled = settle_and_report_call(rt, st, call, batch_times[index], result);
                *panic::lock(&slots[index]) = Some(settled);
            });
        }
    });
    slots
        .into_iter()
        .enumerate()
        .map(|(index, slot)| {
            slot.into_inner()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .unwrap_or_else(|| {
                    settle_and_report_call(
                        rt,
                        st,
                        &batch[index],
                        batch_times[index],
                        Err(Error::Internal("the call never finished".into())),
                    )
                })
        })
        .collect()
}

/// Enforce the server's response budget before any call can reach a tool:
/// each tool call consumes 1 operation towards the configured allowance.
/// Rejected descriptors stay in history and receive a failed tool result,
/// because silently dropping one leaves an invalid provider transcript.
fn plan_calls(rt: &Runtime, calls: Vec<(String, String, serde_json::Value)>) -> Vec<PlannedCall> {
    if calls.is_empty() {
        return Vec::new();
    }
    let max = rt.limits.max_tool_requests_per_response();
    let mut accepted = 0usize;

    calls
        .into_iter()
        .map(|(id, name, args)| {
            let requested = accepted.saturating_add(1);
            let refusal = if requested > max {
                Some(Error::invalid(format!(
                    "Not executed. This response requested {requested} tool operations; the Rune configuration allows at most {max}. Ask for the remaining work in the next response."
                )))
            } else {
                accepted = requested;
                None
            };
            PlannedCall { id, name, args, refusal }
        })
        .collect()
}

/// The conversation as the model will see it: the summary and the context a
/// compaction handed back, then every stored row after it in reading order.
///
/// Rebuilt every round, but out of immutable parts: stored rows and the
/// compaction record replay byte for byte, so each request extends the
/// previous one.
fn history(
    rt: &Runtime,
    st: &SessionState,
    settings: &crate::settings::ModelSettings,
    compaction: Option<&crate::store::jsonl::CompactionRecord>,
    transcript: &[crate::store::sessions::Message],
) -> Result<Vec<Message>> {
    let kept = compact::apply(
        transcript.iter().collect(),
        compaction.map(|c| c.through_id),
    );

    let mut out = Vec::new();
    if let Some(compaction) = compaction {
        let (session_dir, attachments_dir) = {
            let db = panic::lock(&rt.db);
            (db.jsonl.session_dir(st.id), db.jsonl.attachments_dir(st.id))
        };
        let compacted_rows: Vec<&crate::store::sessions::Message> = transcript
            .iter()
            .filter(|m| m.id <= compaction.through_id)
            .collect();
        let mut provenance = format!(
            "Original transcript: {}\nCompaction history: {}",
            session_dir.join("session.jsonl").display(),
            session_dir.join("compactions.jsonl").display()
        );
        let mut seen_paths = std::collections::HashSet::new();
        let mut att_lines = Vec::new();
        for row in &compacted_rows {
            for att in &row.media {
                if seen_paths.insert(att.path.clone()) {
                    att_lines.push(format!("- {} ({}): {}", att.name, att.mime, att.path));
                }
            }
        }
        if !att_lines.is_empty() {
            provenance.push_str("\nCompacted attachments:\n");
            provenance.push_str(&att_lines.join("\n"));
        }
        let body = if compaction.summary.trim().is_empty() {
            provenance
        } else {
            format!("{provenance}\n\n{}", compaction.summary)
        };
        let mut opening = crate::frame::block(
            "session_summary",
            &[("note", "the earlier conversation, compressed by Rune")],
            &body,
        );
        if !compaction.context.is_empty() {
            opening.push_str("\n\n");
            opening.push_str(&compaction.context);
        }
        let mut carried_media = super::compact_input::collect_media(&compacted_rows);
        if !carried_media.is_empty() {
            let original = |sha: &str| st.checkpoints.original(sha);
            for att in &mut carried_media {
                att.settle(&attachments_dir, &st.attachment_prints, &original);
            }
        }
        out.push(Message::user(opening).with_media(carried_media));
    }
    // The one copy a round makes: of the rows that are sent, nothing else.
    let rows = super::context::reading_order(
        kept.into_iter()
            .filter(|m| m.role != Role::Error)
            .cloned()
            .collect(),
    );
    let executed_manual_turns: std::collections::HashSet<i64> = transcript
        .iter()
        .filter(|row| {
            row.role == Role::Context
                && row.context.as_ref().is_some_and(|meta| {
                    meta.kind == crate::store::sessions::ContextKind::ManualShell
                })
        })
        .map(|row| row.turn)
        .collect();
    let first_row = out.len();
    let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
    out.extend(rows.into_iter().map(|m| {
        Message {
            role: m.role,
            content: if m.manual_shell {
                let body = if executed_manual_turns.contains(&m.turn) {
                    format!(
                        "User-submitted `!` shell script (initiated by the person, not a `terminal_use` call made by you); its execution result follows separately.\nscript: {}",
                        serde_json::to_string(&m.content).unwrap_or_default()
                    )
                } else {
                    format!(
                        "User-submitted `!` shell script (initiated by the person, not a `terminal_use` call made by you) was cancelled or not executed; no execution occurred and no output exists.\nscript: {}",
                        serde_json::to_string(&m.content).unwrap_or_default()
                    )
                };
                crate::frame::block(
                    "manual_shell",
                    &[("origin", "user"), ("kind", "user_submission")],
                    &body,
                )
            } else {
                m.content
            },
            tool_call_id: m.tool_call_id,
            tool_name: m.tool_name,
            // A row written before this column existed simply has no calls; an
            // unreadable one is treated the same way rather than failing the turn,
            // because a corrupt old row must not make a session unusable forever.
            tool_calls: m
                .tool_calls
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default(),
            continuation: m
                .continuation
                .filter(|c| c.provider == settings.provider && c.model == settings.model),
            reasoning: m.reasoning,
            media: m.media,
        }
    }));
    settle_media(rt, st, settings, &mut out, first_row, &ids)?;
    ensure_unique_tool_call_ids(&mut out);
    close_unanswered_tool_calls(&mut out);
    Ok(out)
}

/// Seal every attachment a message is about to store (see `Attachment::seal`):
/// its hash and the text budget, nothing copied.
fn seal_media(rt: &Runtime, media: &mut [crate::media::Attachment]) {
    let text_chars = rt.limits.config.number("attachments.max_text_chars") as usize;
    for attachment in media {
        attachment.seal(text_chars);
    }
}

/// Point every history attachment at what was sent — its file while it still
/// is, a copy once it is not (`Attachment::settle`) — and apply the session's
/// media evictions, recording any new one this request needs to fit the
/// provider's payload budget. Evictions are permanent, so a message's
/// rendering changes at most once (see `media::evictions`).
fn settle_media(
    rt: &Runtime,
    st: &SessionState,
    settings: &crate::settings::ModelSettings,
    out: &mut [Message],
    first_row: usize,
    ids: &[i64],
) -> Result<()> {
    use crate::store::jsonl::MediaEviction;
    let (dir, evicted) = {
        let db = panic::lock(&rt.db);
        (
            db.jsonl.attachments_dir(st.id),
            db.jsonl.read_evictions(st.id)?,
        )
    };
    let evicted: std::collections::HashSet<MediaEviction> = evicted.into_iter().collect();
    let original = |sha: &str| st.checkpoints.original(sha);
    for (k, &message) in ids.iter().enumerate() {
        for (index, attachment) in out[first_row + k].media.iter_mut().enumerate() {
            attachment.settle(&dir, &st.attachment_prints, &original);
            attachment.evicted = evicted.contains(&MediaEviction { message, index });
        }
    }
    let Some(payload) = panic::lock(&rt.settings)
        .providers
        .get(&settings.provider)
        .map(|cfg| cfg.max_payload_bytes())
    else {
        return Ok(());
    };
    let budget = crate::media::provider_payload_budget(&crate::media::MediaLimits {
        max_payload_bytes: payload,
        ..Default::default()
    });
    let current = out
        .iter()
        .rposition(|m| m.role == Role::User || !m.media.is_empty());
    let max_files = rt.limits.config.number("attachments.max_history_files") as usize;
    let mut evicted_names = Vec::new();
    for (i, index) in crate::media::evictions(out, current, budget, max_files) {
        if let Some(&message) = i.checked_sub(first_row).and_then(|k| ids.get(k)) {
            panic::lock(&rt.db)
                .jsonl
                .append_eviction(st.id, &MediaEviction { message, index })?;
        }
        if let Some(att) = out.get_mut(i).and_then(|m| m.media.get_mut(index)) {
            att.evicted = true;
            evicted_names.push(att.name.clone());
        }
    }
    if !evicted_names.is_empty() {
        super::log::info(
            rt,
            st.id,
            "context",
            "media_evicted",
            format!(
                "Omitted {} older attachment(s) from request payload to stay within limits: {}.",
                evicted_names.len(),
                evicted_names.join(", ")
            ),
        );
    }
    Ok(())
}

fn emit(rt: &Runtime, event: Event) {
    // A frontend that has gone away is not an error worth failing a turn over.
    let _ = rt.events.send(event);
}

/// Ensure every tool call ID in the conversation history is globally unique.
///
/// Third-party gateways (such as 9Router, Google Antigravity, or other proxies)
/// often generate pseudo-random 6-digit IDs or reuse sequence counters. In long
/// sessions with hundreds of tool calls, collisions occur with high mathematical
/// probability (Birthday Paradox). When multiple turns use identical call IDs,
/// strict providers (like Google Gemini / Antigravity) reject the request with HTTP 400.
///
/// This universal pass runs on `messages` across ALL providers, guaranteeing 0% collision
/// by disambiguating repeated call IDs and updating the corresponding `Role::Tool` messages.
pub fn ensure_unique_tool_call_ids(messages: &mut [Message]) {
    let mut seen_ids = std::collections::HashSet::new();
    let mut active_remaps = std::collections::HashMap::new();

    for msg in messages {
        match msg.role {
            Role::Assistant => {
                active_remaps.clear();
                for call in &mut msg.tool_calls {
                    if let Some(unique_id) = unique_id(&call.id, &mut seen_ids) {
                        let old_id = std::mem::replace(&mut call.id, unique_id.clone());
                        remap_continuation(msg.continuation.as_mut(), &old_id, &unique_id);
                        active_remaps.insert(old_id, unique_id);
                    }
                }
            }
            Role::Tool => {
                if let Some(tool_call_id) = &mut msg.tool_call_id {
                    if let Some(new_id) = active_remaps.get(tool_call_id) {
                        *tool_call_id = new_id.clone();
                    }
                }
            }
            _ => {}
        }
    }
}

/// Claim `id` in `taken`. `None` when it was free; otherwise the first free
/// spelling of it (`id_2`, `id_3`, …), which is then claimed instead. One rule
/// for the newest response and for the whole history alike (audit D2).
fn unique_id(id: &str, taken: &mut std::collections::HashSet<String>) -> Option<String> {
    if taken.insert(id.to_string()) {
        return None;
    }
    let unique = (2..)
        .map(|n| format!("{id}_{n}"))
        .find(|candidate| !taken.contains(candidate))?;
    taken.insert(unique.clone());
    Some(unique)
}

/// Point a provider continuation at a call's new id.
fn remap_continuation(
    continuation: Option<&mut crate::provider::Continuation>,
    old: &str,
    new: &str,
) {
    let Some(tool_ids) = continuation
        .and_then(|c| c.data.get_mut("tool_ids"))
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    for value in tool_ids.values_mut() {
        if value.as_str() == Some(old) {
            *value = serde_json::json!(new);
        }
    }
}

/// Give every tool call a result, so the transcript is one a provider will accept.
///
/// A turn can end with an assistant message that asked for tools and no
/// `Role::Tool` row answering them: the process died mid-call, or a session was
/// resumed from a transcript written before the call was settled. Every
/// OpenAI-compatible provider rejects that shape outright, and because the
/// gateway has already sent `200 OK` and opened the stream by then, the refusal
/// cannot be reported as a status code — it arrives as an error frame inside the
/// SSE body, mid-stream, where the retry gate never sees it. Every later turn
/// replays the same broken history and fails identically, so one unanswered
/// call costs the whole session.
///
/// Closing them here is what makes a damaged session usable again without
/// editing anyone's transcript. The wording is deliberately explicit that no
/// result is being invented: the model is told the call never ran, which is the
/// truth, and is free to ask again. Dropping the `tool_calls` instead would
/// hide a gap in the record and leave the reasoning that produced it unanchored.
fn close_unanswered_tool_calls(messages: &mut Vec<Message>) {
    let mut answered = std::collections::HashSet::new();
    for m in messages.iter() {
        if m.role == Role::Tool {
            if let Some(id) = &m.tool_call_id {
                answered.insert(id.clone());
            }
        }
    }

    // A synthetic result has to land where the provider expects it: directly
    // after the assistant message that asked, and in the order the calls were
    // made. Appending it at the end of the vector would put it ahead of results
    // already recorded for the same turn, and a `tool` message that precedes
    // the `tool_calls` it answers is as invalid as one that is missing.
    let mut out: Vec<Message> = Vec::with_capacity(messages.len());
    let mut deferred: Vec<Message> = Vec::new();
    for m in std::mem::take(messages) {
        if !deferred.is_empty() && m.role != Role::Tool {
            out.append(&mut deferred);
        }
        let missing: Vec<CallRef> = m
            .tool_calls
            .iter()
            .filter(|c| !answered.contains(&c.id))
            .cloned()
            .collect();
        if missing.is_empty() || m.role != Role::Assistant {
            out.push(m);
            continue;
        }
        // The reply's own text is kept: the model reasoned its way to these
        // calls, and that reasoning is still the truth about what it wanted.
        out.push(m);
        for call in missing {
            deferred.push(Message::tool_result(
                call.id.clone(),
                call.name.clone(),
                format!(
                    "This tool call has no result. Rune ended the turn before the tool \
                     reported one, so its outcome is unknown and nothing above this line \
                     should be read as its output. Call {} again if you still need it.",
                    call.name
                ),
            ));
        }
    }
    out.append(&mut deferred);
    *messages = out;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_call_ids_without_collisions_remain_unchanged() {
        let mut msgs = vec![
            Message::user("do something"),
            Message {
                role: Role::Assistant,
                content: String::new(),
                tool_call_id: None,
                tool_name: None,
                tool_calls: vec![CallRef {
                    id: "call_123".into(),
                    name: "terminal_use".into(),
                    args: "{}".into(),
                }],
                continuation: None,
                reasoning: None,
                media: Vec::new(),
            },
            Message {
                role: Role::Tool,
                content: "output 1".into(),
                tool_call_id: Some("call_123".into()),
                tool_name: Some("terminal_use".into()),
                tool_calls: Vec::new(),
                continuation: None,
                reasoning: None,
                media: Vec::new(),
            },
            Message::user("do step 2"),
            Message {
                role: Role::Assistant,
                content: String::new(),
                tool_call_id: None,
                tool_name: None,
                tool_calls: vec![CallRef {
                    id: "call_456".into(),
                    name: "inspect_file".into(),
                    args: "{}".into(),
                }],
                continuation: None,
                reasoning: None,
                media: Vec::new(),
            },
            Message {
                role: Role::Tool,
                content: "output 2".into(),
                tool_call_id: Some("call_456".into()),
                tool_name: Some("inspect_file".into()),
                tool_calls: Vec::new(),
                continuation: None,
                reasoning: None,
                media: Vec::new(),
            },
        ];

        ensure_unique_tool_call_ids(&mut msgs);

        assert_eq!(msgs[1].tool_calls[0].id, "call_123");
        assert_eq!(msgs[2].tool_call_id.as_deref(), Some("call_123"));
        assert_eq!(msgs[4].tool_calls[0].id, "call_456");
        assert_eq!(msgs[5].tool_call_id.as_deref(), Some("call_456"));
    }

    #[test]
    fn tool_call_ids_with_collision_across_turns_are_disambiguated() {
        let cont_turn35 = crate::provider::Continuation {
            provider: "9router".into(),
            model: "ag/gemini-3.8-flash-high".into(),
            data: serde_json::json!({
                "tool_ids": { "0": "call_175868" }
            }),
        };

        let mut msgs = vec![
            Message::user("turn 3 request"),
            Message {
                role: Role::Assistant,
                content: String::new(),
                tool_call_id: None,
                tool_name: None,
                tool_calls: vec![CallRef {
                    id: "call_175868".into(),
                    name: "track_tasks".into(),
                    args: "{}".into(),
                }],
                continuation: None,
                reasoning: None,
                media: Vec::new(),
            },
            Message {
                role: Role::Tool,
                content: "task recorded".into(),
                tool_call_id: Some("call_175868".into()),
                tool_name: Some("track_tasks".into()),
                tool_calls: Vec::new(),
                continuation: None,
                reasoning: None,
                media: Vec::new(),
            },
            Message::user("turn 35 request"),
            Message {
                role: Role::Assistant,
                content: String::new(),
                tool_call_id: None,
                tool_name: None,
                tool_calls: vec![CallRef {
                    id: "call_175868".into(),
                    name: "patch_file".into(),
                    args: "{}".into(),
                }],
                continuation: Some(cont_turn35),
                reasoning: None,
                media: Vec::new(),
            },
            Message {
                role: Role::Tool,
                content: "patched file".into(),
                tool_call_id: Some("call_175868".into()),
                tool_name: Some("patch_file".into()),
                tool_calls: Vec::new(),
                continuation: None,
                reasoning: None,
                media: Vec::new(),
            },
        ];

        ensure_unique_tool_call_ids(&mut msgs);

        // Turn 3 retains original ID
        assert_eq!(msgs[1].tool_calls[0].id, "call_175868");
        assert_eq!(msgs[2].tool_call_id.as_deref(), Some("call_175868"));

        // Turn 35 has disambiguated ID matching between assistant and tool
        assert_eq!(msgs[4].tool_calls[0].id, "call_175868_2");
        assert_eq!(msgs[5].tool_call_id.as_deref(), Some("call_175868_2"));

        // Continuation tool_ids was also updated
        let updated_cont = msgs[4].continuation.as_ref().unwrap();
        assert_eq!(
            updated_cont.data["tool_ids"]["0"],
            serde_json::json!("call_175868_2")
        );
    }

    #[test]
    fn tool_call_ids_triple_collision_and_multiple_calls_per_turn() {
        let mut msgs = vec![
            Message {
                role: Role::Assistant,
                content: String::new(),
                tool_call_id: None,
                tool_name: None,
                tool_calls: vec![
                    CallRef {
                        id: "dup_call".into(),
                        name: "a".into(),
                        args: "{}".into(),
                    },
                    CallRef {
                        id: "other_call".into(),
                        name: "b".into(),
                        args: "{}".into(),
                    },
                ],
                continuation: None,
                reasoning: None,
                media: Vec::new(),
            },
            Message {
                role: Role::Tool,
                content: "res1".into(),
                tool_call_id: Some("dup_call".into()),
                tool_name: Some("a".into()),
                tool_calls: Vec::new(),
                continuation: None,
                reasoning: None,
                media: Vec::new(),
            },
            Message {
                role: Role::Tool,
                content: "res2".into(),
                tool_call_id: Some("other_call".into()),
                tool_name: Some("b".into()),
                tool_calls: Vec::new(),
                continuation: None,
                reasoning: None,
                media: Vec::new(),
            },
            Message {
                role: Role::Assistant,
                content: String::new(),
                tool_call_id: None,
                tool_name: None,
                tool_calls: vec![CallRef {
                    id: "dup_call".into(),
                    name: "a".into(),
                    args: "{}".into(),
                }],
                continuation: None,
                reasoning: None,
                media: Vec::new(),
            },
            Message {
                role: Role::Tool,
                content: "res3".into(),
                tool_call_id: Some("dup_call".into()),
                tool_name: Some("a".into()),
                tool_calls: Vec::new(),
                continuation: None,
                reasoning: None,
                media: Vec::new(),
            },
            Message {
                role: Role::Assistant,
                content: String::new(),
                tool_call_id: None,
                tool_name: None,
                tool_calls: vec![CallRef {
                    id: "dup_call".into(),
                    name: "a".into(),
                    args: "{}".into(),
                }],
                continuation: None,
                reasoning: None,
                media: Vec::new(),
            },
            Message {
                role: Role::Tool,
                content: "res4".into(),
                tool_call_id: Some("dup_call".into()),
                tool_name: Some("a".into()),
                tool_calls: Vec::new(),
                continuation: None,
                reasoning: None,
                media: Vec::new(),
            },
        ];

        ensure_unique_tool_call_ids(&mut msgs);

        // Turn 1
        assert_eq!(msgs[0].tool_calls[0].id, "dup_call");
        assert_eq!(msgs[0].tool_calls[1].id, "other_call");
        assert_eq!(msgs[1].tool_call_id.as_deref(), Some("dup_call"));
        assert_eq!(msgs[2].tool_call_id.as_deref(), Some("other_call"));

        // Turn 2
        assert_eq!(msgs[3].tool_calls[0].id, "dup_call_2");
        assert_eq!(msgs[4].tool_call_id.as_deref(), Some("dup_call_2"));

        // Turn 3
        assert_eq!(msgs[5].tool_calls[0].id, "dup_call_3");
        assert_eq!(msgs[6].tool_call_id.as_deref(), Some("dup_call_3"));
    }

    fn assistant_with_call(id: &str, name: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: String::new(),
            tool_call_id: None,
            tool_name: None,
            tool_calls: vec![CallRef {
                id: id.into(),
                name: name.into(),
                args: "{}".into(),
            }],
            continuation: None,
            reasoning: None,
            media: Vec::new(),
        }
    }

    /// The shape that killed session 362: an assistant message holding a tool
    /// call, and then a user turn with no `Role::Tool` row in between. Every
    /// provider rejects it, and the rejection lands mid-stream where it cannot
    /// be retried — so the guard has to fire before the request is built.
    #[test]
    fn an_unanswered_tool_call_is_given_a_result_before_the_request_is_built() {
        let mut msgs = vec![
            Message::user("run it"),
            assistant_with_call("ca82dd28", "manage_process"),
            Message::user("Continue."),
        ];

        close_unanswered_tool_calls(&mut msgs);

        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[1].tool_calls[0].id, "ca82dd28");
        let answer = &msgs[2];
        assert_eq!(answer.role, Role::Tool);
        assert_eq!(answer.tool_call_id.as_deref(), Some("ca82dd28"));
        assert_eq!(answer.tool_name.as_deref(), Some("manage_process"));
        assert!(
            answer.content.contains("no result"),
            "the model must be told the outcome is unknown, not handed a fake one: {}",
            answer.content
        );
    }

    /// A call that was answered is left exactly as it was — the guard repairs
    /// gaps, it does not rewrite history the engine already settled.
    #[test]
    fn an_answered_tool_call_is_left_alone() {
        let mut msgs = vec![
            Message::user("run it"),
            assistant_with_call("call_1", "terminal_use"),
            Message::tool_result("call_1", "terminal_use", "done"),
        ];

        close_unanswered_tool_calls(&mut msgs);

        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[2].content, "done");
    }

    /// One answered and one not: only the unanswered one is closed, so a
    /// partial turn is repaired without touching the result already recorded.
    #[test]
    fn only_the_unanswered_call_of_several_is_closed() {
        let mut assistant = assistant_with_call("call_1", "terminal_use");
        assistant.tool_calls.push(CallRef {
            id: "call_2".into(),
            name: "manage_process".into(),
            args: "{}".into(),
        });
        let mut msgs = vec![
            Message::user("run both"),
            assistant,
            Message::tool_result("call_1", "terminal_use", "first done"),
        ];

        close_unanswered_tool_calls(&mut msgs);

        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[2].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(msgs[2].content, "first done");
        assert_eq!(msgs[3].tool_call_id.as_deref(), Some("call_2"));
    }

    #[test]
    fn cadence_b_matches_exact_progression() {
        let expected = [
            3, 6, 9, 12, 18, 24, 33, 42, 54, 66, 81, 96, 114, 132, 153, 174,
        ];
        for &num in &expected {
            assert!(is_loop_warning_cadence(num), "{num} should be in Cadence B");
        }
        let not_expected = [
            0, 1, 2, 4, 5, 7, 8, 10, 11, 13, 14, 15, 16, 17, 19, 20, 25, 30, 32, 34, 40,
        ];
        for &num in &not_expected {
            assert!(
                !is_loop_warning_cadence(num),
                "{num} should NOT be in Cadence B"
            );
        }
    }

    #[test]
    fn history_marks_cancelled_manual_shell_without_context_as_not_executed() {
        use crate::checkpoint::Checkpoints;
        use crate::jail::Jail;
        use crate::memory::Memory;
        use crate::perm::{broker::Broker, Gate, Mode};
        use crate::settings::{providers::preset, ModelSettings, Settings};
        use crate::store::sessions::{ContextKind, ContextMeta, Message as Row};
        use crate::store::Db;
        use std::sync::{Arc, Mutex};

        let base =
            std::env::temp_dir().join(format!("rune-turn-manual-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let project = base.join("project");
        let home = base.join("home");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let db_path = home.join("rune.db");

        let mut cfg = preset("openai").unwrap().build("");
        cfg.secret = None;
        let mut settings_val = Settings::load(&home, &db_path).unwrap();
        settings_val.providers.list = vec![cfg.clone()];
        let model_settings = ModelSettings::for_provider(&cfg);
        let settings = Arc::new(Mutex::new(settings_val));

        let config = panic::lock(&settings).config.clone();
        let limits = Arc::new(crate::limits::Limits::over(config.clone()));
        let db = Arc::new(Mutex::new(
            Db::open(&db_path, std::time::Duration::from_secs(10)).unwrap(),
        ));
        let registry = Arc::new(crate::tools::Registry::read_only(
            limits.clone(),
            settings.clone(),
        ));
        let provider = Arc::new(crate::provider::scripted::Scripted::new(Vec::new()));
        let rt = Runtime {
            mcp: crate::capabilities::mcp::Runtime::new().unwrap(),
            db: Arc::clone(&db),
            registry: Arc::clone(&registry),
            limits,
            provider,
            settings,
            events: super::super::live::Bus::detached(),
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
            None,
        )
        .unwrap();
        let st = SessionState::new(super::super::NewSession {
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
            mode: Mode::Ask,
            settings: model_settings.clone(),
            reach: Vec::new(),
            local_services: false,
            db,
        });

        let row = |id, turn, role, manual_shell, content: &str, context| Row {
            manual_shell,
            work: None,
            continuation: None,
            id,
            turn,
            role,
            content: content.to_string(),
            tool_call_id: None,
            tool_name: None,
            tool_calls: None,
            reasoning: None,
            thinking_tokens: None,
            media: Vec::new(),
            created_at: 0,
            context,
        };

        let transcript = vec![
            // Turn 1: executed manual shell (has ContextKind::ManualShell)
            row(1, 1, Role::User, true, "!echo ran", None),
            row(
                2,
                1,
                Role::Context,
                false,
                "<manual_shell>ran</manual_shell>",
                Some(ContextMeta::named(ContextKind::ManualShell, "manual-1-1")),
            ),
            // Turn 2: cancelled/recovered manual shell (NO ContextKind::ManualShell)
            row(3, 2, Role::User, true, "!echo cancelled", None),
        ];

        let out = history(&rt, &st, &model_settings, None, &transcript).unwrap();
        assert_eq!(out.len(), 3);
        assert!(
            out[0]
                .content
                .contains("its execution result follows separately"),
            "{}",
            out[0].content
        );
        assert!(
            out[2].content.contains("cancelled or not executed"),
            "{}",
            out[2].content
        );
        assert!(
            !out[2]
                .content
                .contains("its execution result follows separately"),
            "{}",
            out[2].content
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn compacted_history_prepends_os_aware_transcript_paths_and_carries_over_media() {
        use crate::checkpoint::Checkpoints;
        use crate::jail::Jail;
        use crate::memory::Memory;
        use crate::perm::{broker::Broker, Gate, Mode};
        use crate::settings::{providers::preset, ModelSettings, Settings};
        use crate::store::Db;
        use std::sync::{Arc, Mutex};

        let base = std::env::temp_dir().join(format!(
            "rune-turn-compact-provenance-{}",
            crate::store::now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let home = base.join("home");
        let project = base.join("project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let db_path = home.join("rune.db");

        let mut cfg = preset("openai").unwrap().build("");
        cfg.secret = None;
        let mut tiny_cfg = preset("openai").unwrap().build("");
        tiny_cfg.name = "tiny".into();
        tiny_cfg.secret = None;
        tiny_cfg.max_payload_size = "1B".into();
        let mut settings_val = Settings::load(&home, &db_path).unwrap();
        settings_val.providers.list = vec![cfg.clone(), tiny_cfg.clone()];
        let model_settings = ModelSettings::for_provider(&cfg);
        let tiny_settings = ModelSettings::for_provider(&tiny_cfg);
        let settings = Arc::new(Mutex::new(settings_val));

        let config = panic::lock(&settings).config.clone();
        let limits = Arc::new(crate::limits::Limits::over(config.clone()));
        let db = Arc::new(Mutex::new(
            Db::open(&db_path, std::time::Duration::from_secs(10)).unwrap(),
        ));
        let registry = Arc::new(crate::tools::Registry::read_only(
            limits.clone(),
            settings.clone(),
        ));
        let provider = Arc::new(crate::provider::scripted::Scripted::new(Vec::new()));
        let rt = Runtime {
            mcp: crate::capabilities::mcp::Runtime::new().unwrap(),
            db: Arc::clone(&db),
            registry: Arc::clone(&registry),
            limits,
            provider,
            settings,
            events: super::super::live::Bus::detached(),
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
            None,
        )
        .unwrap();
        let st = SessionState::new(super::super::NewSession {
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
            mode: Mode::Ask,
            settings: model_settings.clone(),
            reach: Vec::new(),
            local_services: false,
            db: Arc::clone(&db),
        });

        let txt_path = project.join("requirements.md");
        std::fs::write(&txt_path, "1. Keep strict provenance").unwrap();
        let img_path = project.join("mockup.png");
        std::fs::write(&img_path, vec![0x89, b'P', b'N', b'G', 0, 1, 2, 3]).unwrap();

        let txt_att = crate::media::Attachment {
            name: "requirements.md".into(),
            mime: "text/markdown".into(),
            path: txt_path.display().to_string(),
            size: 23,
            ..Default::default()
        };
        let img_att = crate::media::Attachment {
            name: "mockup.png".into(),
            mime: "image/png".into(),
            path: img_path.display().to_string(),
            size: 8,
            ..Default::default()
        };

        let transcript = vec![
            crate::store::sessions::Message {
                manual_shell: false,
                work: None,
                continuation: None,
                id: 1,
                turn: 1,
                role: Role::User,
                content: "See attached requirements and mockup".into(),
                tool_call_id: None,
                tool_name: None,
                tool_calls: None,
                reasoning: None,
                thinking_tokens: None,
                media: vec![txt_att, img_att],
                created_at: 1000,
                context: None,
            },
            crate::store::sessions::Message {
                manual_shell: false,
                work: None,
                continuation: None,
                id: 2,
                turn: 2,
                role: Role::User,
                content: "Continue after compaction".into(),
                tool_call_id: None,
                tool_name: None,
                tool_calls: None,
                reasoning: None,
                thinking_tokens: None,
                media: Vec::new(),
                created_at: 2000,
                context: None,
            },
        ];

        let compaction = crate::store::jsonl::CompactionRecord {
            id: "cmp_1".into(),
            through_id: 1,
            through_turn: 1,
            created_turn: 1,
            after_message_id: 1,
            summary: "User requests:\n- Keep strict provenance".into(),
            context: String::new(),
            created_at: 1500,
            status: Default::default(),
            sources: Default::default(),
        };
        let out = history(&rt, &st, &model_settings, Some(&compaction), &transcript).unwrap();
        assert_eq!(out.len(), 2);

        let expected_session_jsonl = session_dir.join("session.jsonl").display().to_string();
        let expected_compactions_jsonl =
            session_dir.join("compactions.jsonl").display().to_string();
        let summary_idx = out[0].content.find("User requests:").expect("summary body");
        let transcript_idx = out[0]
            .content
            .find(&expected_session_jsonl)
            .expect("OS-aware session.jsonl path");
        let compactions_idx = out[0]
            .content
            .find(&expected_compactions_jsonl)
            .expect("OS-aware compactions.jsonl path");
        assert!(
            transcript_idx < summary_idx && compactions_idx < summary_idx,
            "provenance header must precede summary body: {}",
            out[0].content
        );
        assert!(
            out[0].content.contains(&txt_path.display().to_string())
                && out[0].content.contains(&img_path.display().to_string()),
            "provenance header must list compacted attachment paths: {}",
            out[0].content
        );
        assert_eq!(out[0].media.len(), 1);
        assert_eq!(out[0].media[0].name, "mockup.png");
        assert!(!out[0].media[0].evicted);

        // Edge case (Note #1): when out[0] carried media exceeds provider payload budget,
        // settle_media marks out[0].media[0].evicted = true in memory without writing
        // a fake MediaEviction record to JSONL.
        let mut out_evicted = out.clone();
        settle_media(&rt, &st, &tiny_settings, &mut out_evicted, 1, &[2]).unwrap();
        assert!(
            out_evicted[0].media[0].evicted,
            "carried media on out[0] must be marked evicted in memory when over payload budget"
        );
        let persisted_evictions = panic::lock(&rt.db).jsonl.read_evictions(id).unwrap();
        assert!(
            persisted_evictions.is_empty(),
            "out[0] eviction must not persist a fake message_id into JSONL: {persisted_evictions:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
