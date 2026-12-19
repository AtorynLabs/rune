//! Compaction keeps source identity before selecting excerpts. A raw JSON-array
//! cut could erase a whole middle action; a body cut could erase a user's rule.
use crate::{
    settings::configuration::Configuration,
    store::sessions::{Message, Role},
};
use serde_json::Value;

pub(crate) struct Document {
    pub label: String,
    pub body: String,
}

pub(crate) fn excerpt(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_owned();
    }
    let head = max / 2;
    let tail = max - head;
    let start: String = text.chars().take(head).collect();
    let end: String = text.chars().skip(count - tail).collect();
    format!("{start}\n… [{} characters omitted] …\n{end}", count - max)
}

pub(crate) fn documents(rows: &[&Message], config: &Configuration) -> Vec<Document> {
    let mut out = Vec::new();
    let message = config.number("compact.message_chars") as usize;
    let call = config.number("compact.tool_chars") as usize;
    let default_text_chars = config.number("attachments.max_text_chars") as usize;
    let owned: Vec<_> = rows.iter().map(|r| (*r).clone()).collect();
    let sources = super::user_instructions::sources(&owned);
    for row in rows {
        let clarification = sources
            .iter()
            .find(|s| s.id == row.id && row.role == Role::Tool);
        let who = if clarification.is_some() {
            "USER original clarification"
        } else {
            match row.role {
                Role::User if row.manual_shell => "USER manual shell script",
                Role::User => "USER original instruction",
                Role::Assistant => "ASSISTANT",
                Role::Tool => "TOOL RESULT",
                Role::Error => continue,
                Role::Context => {
                    use crate::store::sessions::ContextKind;
                    if row.context.as_ref().is_some_and(|meta| {
                        matches!(
                            meta.kind,
                            ContextKind::Session
                                | ContextKind::Status
                                | ContextKind::Memory
                                | ContextKind::ContextUpdate
                                | ContextKind::Skill
                        )
                    }) {
                        continue;
                    }
                    "RUNE"
                }
            }
        };
        let body = if let Some(source) = clarification {
            source.text.clone()
        } else if row.role == Role::User {
            row.content.clone()
        } else {
            excerpt(&row.content, message)
        };
        let mut label_parts = vec![format!("{who} (turn {})", row.turn)];
        if let Some(tool) = &row.tool_name {
            label_parts.push(format!("tool {tool}"));
        }
        if let Some(call_id) = &row.tool_call_id {
            label_parts.push(format!("call {call_id}"));
        }
        out.push(Document {
            label: label_parts.join(" · "),
            body,
        });
        let att_owner = if row.role == Role::Tool {
            "TOOL"
        } else {
            "USER"
        };
        for att in &row.media {
            if att.is_text() {
                let source_path = att
                    .source
                    .as_deref()
                    .unwrap_or_else(|| std::path::Path::new(&att.path));
                let raw = match std::fs::read(source_path) {
                    Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                    Err(_) => format!(
                        "[attached text file unavailable at compaction time: {}]",
                        att.path
                    ),
                };
                let limit = att.text_chars.unwrap_or(default_text_chars).max(1);
                out.push(Document {
                    label: format!(
                        "{att_owner} attached text file (turn {}) · {} ({})",
                        row.turn, att.name, att.path
                    ),
                    body: excerpt(&raw, limit),
                });
            } else {
                out.push(Document {
                    label: format!(
                        "{att_owner} attached media (turn {}) · {} ({})",
                        row.turn, att.name, att.mime
                    ),
                    body: format!(
                        "Path: {}\nSize: {} bytes\nPreserve any visual, layout, text, or document details from this attachment that remain relevant to the user's requirements.",
                        att.path, att.size
                    ),
                });
            }
        }
        for action in row
            .tool_calls
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let name = action["name"].as_str().unwrap_or("unknown");
            let id = action["id"].as_str().unwrap_or("unknown");
            let args = action["args"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| action["args"].to_string());
            let parsed = serde_json::from_str::<Value>(&args).ok();
            let mut selected = String::new();
            let mut left = call;
            if let Some(map) = parsed.as_ref().and_then(Value::as_object) {
                let mut keys = Vec::new();
                for key in ["path", "process_id", "server_id", "tool", "command"] {
                    if map.contains_key(key) {
                        keys.push(key);
                    }
                }
                keys.extend(map.keys().map(String::as_str).filter(|key| {
                    !["path", "process_id", "server_id", "tool", "command"].contains(key)
                }));
                let both_edits = map.contains_key("old_str") && map.contains_key("new_str");
                let (old_quota, new_quota) = if both_edits {
                    let old_c = map["old_str"].as_str().map_or_else(
                        || map["old_str"].to_string().chars().count(),
                        |s| s.chars().count(),
                    );
                    let new_c = map["new_str"].as_str().map_or_else(
                        || map["new_str"].to_string().chars().count(),
                        |s| s.chars().count(),
                    );
                    let total_edit_budget = left.saturating_sub(
                        keys.iter()
                            .filter(|&&k| !matches!(k, "old_str" | "new_str"))
                            .map(|&k| {
                                map[k].as_str().map_or_else(
                                    || map[k].to_string().chars().count(),
                                    |s| s.chars().count(),
                                )
                            })
                            .sum(),
                    );
                    let half = total_edit_budget / 2;
                    let (oq, nq) = if old_c <= half {
                        (old_c, total_edit_budget.saturating_sub(old_c).min(new_c))
                    } else if new_c <= half {
                        (total_edit_budget.saturating_sub(new_c).min(old_c), new_c)
                    } else {
                        (half, total_edit_budget - half)
                    };
                    (oq.max(100), nq.max(100))
                } else {
                    (left, left)
                };
                for key in keys {
                    let value = &map[key];
                    let text = value
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| value.to_string());
                    let count = text.chars().count();
                    let keep = if both_edits && key == "old_str" {
                        count.min(old_quota)
                    } else if both_edits && key == "new_str" {
                        count.min(new_quota)
                    } else {
                        count.min(left)
                    };
                    selected.push_str(&format!("{key}: {}\n", excerpt(&text, keep)));
                    left = left.saturating_sub(keep);
                }
            } else {
                selected = excerpt(&args, call);
            }
            out.push(Document {
                label: format!(
                    "ASSISTANT TOOL CALL {}; tool {}",
                    crate::perm::classifier_input::one_line(id),
                    crate::perm::classifier_input::one_line(name)
                ),
                body:format!("Argument fields (target first; total retained values <= {call} characters):\n{selected}"),
            });
        }
    }
    out
}

/// Collect unique non-text attachments (images, PDFs, etc.) across compacted rows
/// so they can be forwarded to the compaction model and carried over to the main model.
pub(crate) fn collect_media(rows: &[&Message]) -> Vec<crate::media::Attachment> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for row in rows {
        for att in &row.media {
            if att.is_text() {
                continue;
            }
            let key = (att.path.clone(), att.sha.clone());
            if seen.insert(key) {
                out.push(att.clone());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(id: i64, role: Role, text: &str) -> Message {
        Message {
            manual_shell: false,
            id,
            turn: 1,
            role,
            content: text.into(),
            work: None,
            continuation: None,
            tool_call_id: None,
            tool_name: None,
            tool_calls: None,
            reasoning: None,
            thinking_tokens: None,
            media: Vec::new(),
            created_at: 0,
            context: None,
        }
    }
    #[test]
    fn unicode_counts_characters_and_middle_calls_never_disappear() {
        let config = Configuration::default();
        assert_eq!(excerpt(&"🦀".repeat(2000), 2000), "🦀".repeat(2000));
        let mut assistant = row(2, Role::Assistant, "explain");
        assistant.tool_calls = Some(serde_json::json!([
            {"id":"a","name":"create_file","args":serde_json::json!({"path":"a.rs","text":"x".repeat(10000)}).to_string()},
            {"id":"b","name":"patch_file","args":"{\"path\":\"middle.rs\"}"},
            {"id":"c","name":"terminal_use","args":"{\"command\":\"cargo test\"}"}
        ]));
        let user = row(
            1,
            Role::User,
            &format!(
                "{}\nDo not change public API\n{}",
                "u".repeat(40000),
                "v".repeat(40000)
            ),
        );
        let result = row(3, Role::Tool, &"r".repeat(50000));
        let docs = documents(&[&user, &assistant, &result], &config);
        assert_eq!(docs.len(), 6);
        assert_eq!(docs[0].body, user.content);
        assert!(docs
            .iter()
            .any(|d| d.label.contains("patch_file") && d.body.contains("middle.rs")));
        assert!(docs
            .last()
            .unwrap()
            .body
            .contains("18000 characters omitted"));
    }

    #[test]
    fn clean_labels_and_balanced_patch_excerpts() {
        let config = Configuration::default();
        let user = row(1, Role::User, "Please update");
        let mut assistant = row(2, Role::Assistant, "Updating");
        assistant.tool_calls = Some(serde_json::json!([{
            "id": "call_1",
            "name": "patch_file",
            "args": serde_json::json!({
                "path": "src/lib.rs",
                "old_str": "fn old() {}",
                "new_str": "y".repeat(3000)
            }).to_string()
        }]));
        let docs = documents(&[&user, &assistant], &config);
        assert_eq!(docs[0].label, "USER original instruction (turn 1)");
        assert!(!docs[0].label.contains("None"));
        assert!(!docs[0].label.contains("Some("));
        // Short old_str + long new_str must give the remaining budget to new_str
        // instead of wasting half of `compact.tool_chars` (2000).
        let patch_doc = docs
            .iter()
            .find(|d| d.label.contains("patch_file"))
            .unwrap();
        assert!(patch_doc.body.contains("fn old() {}"));
        assert!(patch_doc.body.contains("1900") || patch_doc.body.chars().count() > 1500);
    }

    #[test]
    fn documents_include_attached_text_content_and_collect_media_deduplicates_binary() {
        let config = Configuration::default();
        let tmp = std::env::temp_dir().join(format!(
            "rune-compact-input-att-{}.md",
            crate::store::now_ms()
        ));
        std::fs::write(
            &tmp,
            "Point 1: Keep API stable\nPoint 2: Preserve edge cases",
        )
        .unwrap();
        let txt_att = crate::media::Attachment {
            name: "spec.md".into(),
            mime: "text/markdown".into(),
            path: tmp.display().to_string(),
            size: 56,
            sha: Some("sha_txt".into()),
            text_chars: Some(200),
            ..Default::default()
        };
        let img_att = crate::media::Attachment {
            name: "screen.png".into(),
            mime: "image/png".into(),
            path: "/tmp/screen.png".into(),
            size: 1024,
            sha: Some("sha_img_1".into()),
            ..Default::default()
        };
        let mut u1 = row(1, Role::User, "Follow the attached spec and screenshot");
        u1.media = vec![txt_att, img_att.clone()];
        let mut u2 = row(2, Role::User, "Same screenshot again");
        u2.media = vec![img_att];

        let docs = documents(&[&u1, &u2], &config);
        assert!(
            docs.iter().any(|d| d
                .label
                .contains("USER attached text file (turn 1) · spec.md")
                && d.body.contains("Point 1: Keep API stable")
                && d.body.contains("Point 2: Preserve edge cases")),
            "text attachment content must be included for compaction"
        );
        assert!(
            docs.iter().any(|d| d
                .label
                .contains("USER attached media (turn 1) · screen.png (image/png)")
                && d.body.contains("/tmp/screen.png")),
            "binary media metadata must be included in compaction documents"
        );
        let collected = collect_media(&[&u1, &u2]);
        assert_eq!(
            collected.len(),
            1,
            "binary media must be deduplicated by (path, sha)"
        );
        assert_eq!(collected[0].name, "screen.png");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn skill_activation_rows_are_not_fed_to_the_compaction_model() {
        let config = Configuration::default();
        let user = row(1, Role::User, "use @demo");
        let mut skill = row(
            2,
            Role::Context,
            "<skill_activation id=\"demo:123\">FULL SKILL PROMPT</skill_activation>",
        );
        skill.context = Some(crate::store::sessions::ContextMeta::named(
            crate::store::sessions::ContextKind::Skill,
            "demo:123",
        ));
        let assistant = row(3, Role::Assistant, "done");
        let docs = documents(&[&user, &skill, &assistant], &config);
        assert!(
            !docs
                .iter()
                .any(|d| d.label.starts_with("RUNE") || d.body.contains("FULL SKILL PROMPT")),
            "skill prompt must stay out of the compaction model: {:?}",
            docs.iter().map(|d| (&d.label, &d.body)).collect::<Vec<_>>()
        );
        assert!(docs.iter().any(|d| d.body.contains("use @demo")));
    }
}
