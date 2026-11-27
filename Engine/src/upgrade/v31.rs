//! Populate deterministic compaction identity and exact turn/message boundary
//! metadata (`id`, `through_turn`, `created_turn`, `after_message_id`) on
//! stored `compactions.jsonl` records across sessions and rewind branches.
//!
//! No runtime legacy fallback is kept in `CompactionRecord`; older homes are
//! upgraded once here so rewind filtering, multi-attempt cancellation tracking,
//! and resumed UI compaction markers read a single canonical shape.
use super::Plan;
use crate::{Error, Result};
use serde_json::{json, Value};
use std::path::Path;

pub(super) fn apply(store: &Path, backup: &Path, plan: &mut Plan) -> Result<()> {
    let projects = store.join("projects");
    if !projects.is_dir() {
        return Ok(());
    }
    for project in super::folders(&projects, plan) {
        let sessions = project.join("sessions");
        if !sessions.is_dir() {
            continue;
        }
        for session in super::folders(&sessions, plan) {
            upgrade_dir(store, backup, plan, &session)?;
            let branches = session.join("branches");
            if branches.is_dir() {
                for branch in super::folders(&branches, plan) {
                    upgrade_dir(store, backup, plan, &branch)?;
                }
            }
        }
    }
    Ok(())
}

fn upgrade_dir(store: &Path, backup: &Path, plan: &mut Plan, dir: &Path) -> Result<()> {
    let path = dir.join("compactions.jsonl");
    if !path.is_file() {
        return Ok(());
    }
    let old = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            plan.skip(&path, error);
            return Ok(());
        }
    };
    let msgs = read_msg_index(&dir.join("session.jsonl"));
    let next = upgrade_compactions(&old, &msgs);
    if next == old {
        return Ok(());
    }
    let saved = backup
        .join("history")
        .join(path.strip_prefix(store).expect("found under the home"));
    if let Some(parent) = saved.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::settings::secrets::atomic_write(&saved, &old)?;
    plan.files.push((path.clone(), saved));
    plan.save(backup)?;
    match crate::settings::secrets::atomic_write(&path, &next) {
        Ok(()) => {}
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            plan.files.pop();
            plan.skip(&path, error);
            plan.save(backup)?;
        }
        Err(error) => return Err(error),
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct MsgMeta {
    id: i64,
    turn: i64,
    created_at: i64,
}

fn read_msg_index(session_jsonl: &Path) -> Vec<MsgMeta> {
    let Ok(bytes) = std::fs::read(session_jsonl) else {
        return Vec::new();
    };
    bytes
        .split(|b| *b == b'\n')
        .filter_map(|line| {
            let v: Value = serde_json::from_slice(line).ok()?;
            Some(MsgMeta {
                id: v.get("id")?.as_i64()?,
                turn: v.get("turn").and_then(Value::as_i64).unwrap_or(0),
                created_at: v.get("created_at").and_then(Value::as_i64).unwrap_or(0),
            })
        })
        .collect()
}

fn upgrade_compactions(bytes: &[u8], msgs: &[MsgMeta]) -> Vec<u8> {
    let mut seq = 0u64;
    super::rewrite_lines(bytes, |row| {
        seq += 1;
        let Some(obj) = row.as_object_mut() else {
            return false;
        };
        let through_id = obj.get("through_id").and_then(Value::as_i64).unwrap_or(0);
        let created_at = obj.get("created_at").and_then(Value::as_i64).unwrap_or(0);
        let mut changed = false;

        let needs_id = obj
            .get("id")
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty());
        if needs_id {
            obj.insert("id".into(), json!(format!("cmp_{seq}")));
            changed = true;
        }

        let inferred_through_turn = msgs
            .iter()
            .filter(|m| m.id <= through_id)
            .map(|m| m.turn)
            .max()
            .unwrap_or(0);
        if !obj.get("through_turn").is_some_and(Value::is_i64) {
            obj.insert("through_turn".into(), json!(inferred_through_turn));
            changed = true;
        }
        let through_turn = obj
            .get("through_turn")
            .and_then(Value::as_i64)
            .unwrap_or(inferred_through_turn);

        let anchor = msgs
            .iter()
            .filter(|m| {
                m.id <= through_id
                    || (created_at > 0 && m.created_at > 0 && m.created_at <= created_at)
            })
            .max_by_key(|m| m.id);
        let inferred_created_turn = anchor.map_or(through_turn, |m| m.turn.max(through_turn));
        let inferred_after_id = anchor.map_or(through_id, |m| m.id.max(through_id));

        if !obj.get("created_turn").is_some_and(Value::is_i64) {
            obj.insert("created_turn".into(), json!(inferred_created_turn));
            changed = true;
        }
        if !obj.get("after_message_id").is_some_and(Value::is_i64) {
            obj.insert("after_message_id".into(), json!(inferred_after_id));
            changed = true;
        }
        changed
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrades_legacy_compactions_idempotently_and_keeps_damaged_lines() {
        let msgs = vec![
            MsgMeta {
                id: 10,
                turn: 2,
                created_at: 100,
            },
            MsgMeta {
                id: 25,
                turn: 7,
                created_at: 500,
            },
        ];
        let old = b"{\"through_id\":10,\"summary\":\"sum\",\"created_at\":550}\n{damaged\n";
        let upgraded = upgrade_compactions(old, &msgs);
        let first_line = upgraded.split(|b| *b == b'\n').next().unwrap();
        let parsed: Value = serde_json::from_slice(first_line).unwrap();
        assert_eq!(parsed["id"], "cmp_1");
        assert_eq!(parsed["through_turn"], 2);
        assert_eq!(parsed["created_turn"], 7);
        assert_eq!(parsed["after_message_id"], 25);
        assert!(upgraded.ends_with(b"{damaged\n"));
        assert_eq!(upgrade_compactions(&upgraded, &msgs), upgraded);
    }
}
