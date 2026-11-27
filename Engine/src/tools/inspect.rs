//! `inspect_file` — read files.
//!
//! Text comes back with line numbers because every later tool call refers to
//! lines. Binary files (images, audio, video, documents) are attached for
//! multimodal models up to 8MB.

use serde_json::{json, Value};

use super::{field_opt_str, field_str, flat_schema, Outcome, Tool, ToolCtx, ToolDecl};
use crate::error::Result;

/// Reading more than this from one file is almost always a mistake; the caller
/// gets a clear cut and a line count rather than a silent half-file.
pub struct InspectFile;
pub type InspectFiles = InspectFile;

impl Tool for InspectFile {
    fn name(&self) -> &'static str {
        "inspect_file"
    }

    fn mutates(&self) -> bool {
        false
    }

    fn concurrent(&self) -> bool {
        true
    }

    fn declaration(&self) -> ToolDecl {
        ToolDecl {
            name: "inspect_file".into(),
            description: "Read one verified file. Text files come back with 1-based line numbers for follow-up edits; supported images, audio, video, or documents are attached when the active model accepts them."
                .into(),
            parameters: flat_schema(
                json!({
                    "path": {
                        "type": "string",
                        "description": "Exact, case-sensitive path to the file (workspace-relative like `src/main.rs`, absolute, `~/...`, or `@memory/...` for project memory notes; never a directory). This tool is path-sensitive and fails on any slight mismatch in spelling, casing, or folder nesting: if the user has not handed you this exact path or you have not already seen it verbatim in an earlier tool result during this session, locate the real path first with `find_files` or `search_text` instead of guessing from memory."
                    },
                    "view_range": {
                        "type": "array",
                        "minItems": 2,
                        "maxItems": 2,
                        "items": { "type": "integer" },
                        "description": "Optional `[first, last]` 1-based inclusive line range to read (e.g. `[1, 120]` or `[240, 360]`). Omit to read the whole file when small; for large files, read only the relevant slice."
                    }
                }),
                &["path"],
            ),
        }
    }

    fn reaches(&self, args: &Value) -> Vec<String> {
        super::outside_paths(args, &["path"])
    }

    fn preview(&self, args: &Value) -> String {
        let path = field_opt_str(args, "path").unwrap_or("");
        if path.is_empty() {
            "read file".into()
        } else {
            format!("read {path}")
        }
    }

    fn run(&self, ctx: &mut ToolCtx<'_>, args: &Value) -> Result<Outcome> {
        if ctx.cancelled() {
            return Err(crate::Error::Cancelled);
        }
        let raw = field_str(args, "path")?;
        let (content, maybe_att) = one(ctx, args, raw)?;
        let summary = format!("read {raw}");
        let mut outcome = Outcome::new(summary, content);
        if let Some(att) = maybe_att {
            outcome.media.push(att);
        }
        Ok(outcome)
    }
}

fn one(
    ctx: &ToolCtx<'_>,
    item: &Value,
    raw: &str,
) -> Result<(String, Option<crate::media::Attachment>)> {
    // A registered SKILL.md reads like any other file; only its bytes come from
    // the integrity check, so the instructions shown are the ones Rune vetted.
    let skill = ctx
        .capabilities
        .read_skill(raw, item.get("view_range").is_none())?;
    let package = ctx.capabilities.package_root(raw);
    let path = if let Some(root) = &package {
        crate::jail::Jail::new(root)?.resolve(raw)?
    } else {
        ctx.jail.resolve(raw)?
    };
    let rel = ctx.jail.display(&path);
    let max = ctx.limits.config.number("inspect_file.max_file_size");
    let too_large = |len: u64| {
        crate::Error::invalid(format!(
            "file size ({len} bytes) exceeds inspect_file.max_file_size ({max} bytes)"
        ))
    };
    // Official help is read from the build itself, never from its copy on
    // disk, so a damaged copy cannot fail or alter a reading.
    let bytes = if let Some(text) = ctx.capabilities.official_text(&path)? {
        if text.len() as u64 > max {
            return Err(too_large(text.len() as u64));
        }
        text.as_bytes().to_vec()
    } else {
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(crate::Error::NotFound(format!(
                    "{rel} — check the path or search with find_files.{}",
                    nearby(ctx, &path)
                )));
            }
            Err(e) => return Err(e.into()),
        };
        if meta.is_dir() {
            return Err(crate::Error::invalid(format!(
                "{rel} is a directory; list its files with find_files"
            )));
        }
        if meta.len() > max {
            return Err(too_large(meta.len()));
        }
        if let Some(bytes) = skill {
            bytes
        } else if let Some(root) = &package {
            crate::capabilities::skills::read_package_file(root, &path, max as usize)?
        } else {
            crate::settings::configuration::read_bounded(&path, max)?
        }
    };
    // What the file is comes from `media`, the one decision every reader of a
    // file asks: a text file is read here, line-numbered, whatever stray bytes
    // it holds; only what is not text is attached.
    if !crate::media::is_text_mime(crate::media::kind_of(&bytes, &path)) {
        let file_len = bytes.len() as u64;
        match crate::media::Attachment::at(&path) {
            Ok(att) => {
                let notice = super::notice::inline(&format!(
                    "Attached {} ({}, {}).",
                    super::notice::quote(&rel),
                    att.mime,
                    crate::media::human(file_len)
                ));
                return Ok((notice, Some(att)));
            }
            Err(e) => {
                return Err(crate::Error::tool(format!(
                    "Binary file could not be attached: {e}"
                )));
            }
        }
    }

    // A NUL is shown as the symbol for one: it is in the file, and a raw NUL
    // is a byte some providers refuse in a request.
    let text = String::from_utf8_lossy(&bytes).replace('\0', "\u{2400}");
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();

    let (start, end) = match item.get("view_range").and_then(|v| v.as_array()) {
        Some(r) if r.len() == 2 => {
            let s = r[0].as_i64().unwrap_or(1).max(1) as usize;
            let e = r[1].as_i64().unwrap_or(total as i64);
            let e = if e < 0 {
                total
            } else {
                (e as usize).min(total)
            };
            (s, e.max(s))
        }
        _ => (1, total),
    };

    let max_text_chars = ctx.limits.config.number("inspect_file.max_output_chars") as usize;
    let mut body = String::new();
    // Counted as it grows: counting the whole body again for every line made a
    // long read quadratic.
    let mut body_chars = 0usize;
    let mut notice = String::new();
    for (i, line) in lines.iter().enumerate().skip(start.saturating_sub(1)) {
        let n = i + 1;
        if n > end {
            break;
        }
        let prefix = format!("{n:>6}| ");
        let prefix_chars = prefix.chars().count();
        let line_chars = prefix_chars + line.chars().count() + 1;
        if body_chars + line_chars > max_text_chars {
            let available = max_text_chars.saturating_sub(body_chars + prefix_chars + 1);
            let truncated_line: String = line.chars().take(available).collect();
            body.push_str(&format!("{prefix}{truncated_line}\n"));
            let remaining = total.saturating_sub(n);
            let next_start = n;
            notice.push_str(&format!(
                "{}\n",
                super::notice::inline(&format!(
                    "Line {n} is cut and {remaining} later lines are not shown (output limit {max_text_chars} characters). Continue with view_range [{next_start}, {end}]; a single line longer than the limit is easier to read with terminal_use."
                ))
            ));
            break;
        } else {
            body.push_str(&format!("{prefix}{line}\n"));
            body_chars += line_chars;
        }
    }

    let header = if start == 1 && end == total {
        format!("=== {rel} ({total} lines) ===")
    } else {
        format!("=== {rel} (lines {start}-{end} of {total}) ===")
    };
    Ok((format!("{notice}{header}\n{body}\n"), None))
}

/// What the nearest existing folder holds, for a path that is not there.
///
/// Most missing reads name a root the project does not have (`Application/
/// Studio/...` inside the folder itself, measured 2026-11-01). One listing of
/// the closest folder that does exist answers that in the same step, with the
/// person's own project files — the same names `find_files` would show — so the
/// model can correct the path instead of guessing again.
fn nearby(ctx: &ToolCtx<'_>, path: &std::path::Path) -> String {
    let Some((dir, shown, more, direct_parent)) = nearest_folder(path) else {
        return String::new();
    };
    if direct_parent {
        format!(
            "\nClosest matches in {}: {shown}{}",
            ctx.jail.display(&dir),
            if more { ", and more" } else { "" }
        )
    } else {
        format!(
            "\nThe nearest folder that exists, {}, holds: {shown}{}",
            ctx.jail.display(&dir),
            if more { ", and more" } else { "" }
        )
    }
}

/// Similarity score between a requested file/segment name and an actual entry
/// in the folder (higher is better). Case-insensitive exact match, prefix,
/// substring, and token overlap rank ahead of unrelated synthetic names (such
/// as JADX `$$Lambda$...` classes) so the model receives accurate auto-correct
/// candidates instead of alphabetical compiler noise.
fn entry_relevance(target: &str, candidate: &str) -> u32 {
    let t = target.trim_end_matches('/').to_ascii_lowercase();
    let c = candidate.trim_end_matches('/').to_ascii_lowercase();
    if t.is_empty() || c.is_empty() {
        return 0;
    }
    let synthetic = c.starts_with("$$") || c.contains("$$lambda$");
    if synthetic && !t.contains('$') {
        return 0;
    }
    if t == c {
        return 10_000;
    }
    let t_stem = t.rsplit_once('.').map_or(t.as_str(), |(s, _)| s);
    let c_stem = c.rsplit_once('.').map_or(c.as_str(), |(s, _)| s);
    let mut score = 0u32;
    if t_stem == c_stem {
        score += 5_000;
    }
    if c.starts_with(&t) || t.starts_with(&c) {
        score += 2_000;
    } else if c_stem.starts_with(t_stem) || t_stem.starts_with(c_stem) {
        score += 1_500;
    } else if c.contains(&t) || t.contains(&c) {
        score += 1_000;
    }
    let split_tokens = |s: &str| -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = String::new();
        for ch in s.chars() {
            if !ch.is_ascii_alphanumeric() {
                if cur.len() >= 2 {
                    out.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
            } else {
                cur.push(ch.to_ascii_lowercase());
            }
        }
        if cur.len() >= 2 {
            out.push(cur);
        }
        out
    };
    let split_camel = |s: &str| -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = String::new();
        for ch in s.chars() {
            if !ch.is_ascii_alphanumeric() {
                if cur.len() >= 2 {
                    out.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
            } else if ch.is_ascii_uppercase() && !cur.is_empty() {
                if cur.len() >= 2 {
                    out.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
                cur.push(ch.to_ascii_lowercase());
            } else {
                cur.push(ch.to_ascii_lowercase());
            }
        }
        if cur.len() >= 2 {
            out.push(cur);
        }
        out
    };
    let mut t_tokens = split_camel(target);
    t_tokens.extend(split_tokens(&t));
    t_tokens.sort();
    t_tokens.dedup();
    let c_lower = candidate.to_ascii_lowercase();
    for tok in &t_tokens {
        if tok.len() >= 3 && c_lower.contains(tok.as_str()) {
            score += 250 + (tok.len() as u32 * 10);
        }
    }
    // Bounded Levenshtein bonus for small typos (e.g. `ColorLockTaskControler.java`).
    if t_stem.len() <= 64 && c_stem.len() <= 64 {
        let dist = levenshtein_bounded(t_stem, c_stem, 4);
        if dist <= 3 {
            score += (4 - dist as u32) * 400;
        }
    }
    score
}

fn levenshtein_bounded(a: &str, b: &str, limit: usize) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len().abs_diff(b.len()) > limit {
        return limit + 1;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        let mut row_min = curr[0];
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
            row_min = row_min.min(curr[j + 1]);
        }
        if row_min > limit {
            return limit + 1;
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

/// The closest ancestor of `path` that exists, with its entries ranked by
/// similarity to the missing target (falling back to non-synthetic folders and
/// files), hidden entries left out, at most [`SHOWN`].
fn nearest_folder(path: &std::path::Path) -> Option<(std::path::PathBuf, String, bool, bool)> {
    /// Enough to correct a mistyped path without turning an error into a dump.
    const SHOWN: usize = 6;
    let direct_parent_path = path.parent();
    let target_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut dir = direct_parent_path;
    let mut child_segment = target_name.clone();
    while let Some(current) = dir {
        if current.is_dir() {
            let is_direct = direct_parent_path.is_some_and(|p| p == current);
            let entries = std::fs::read_dir(current).ok()?;
            let mut names: Vec<String> = entries
                .flatten()
                .filter_map(|entry| {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name.starts_with('.') {
                        return None;
                    }
                    Some(if entry.path().is_dir() {
                        format!("{name}/")
                    } else {
                        name
                    })
                })
                .collect();
            if names.is_empty() {
                return None;
            }
            let query = if is_direct {
                target_name.as_str()
            } else {
                child_segment.as_str()
            };
            let target_wants_dollar = query.contains('$');
            let is_synthetic = |name: &str| {
                !target_wants_dollar && (name.starts_with("$$") || name.contains("$$Lambda$"))
            };
            let total = names.len();
            if names.iter().any(|n| !is_synthetic(n)) {
                names.retain(|n| !is_synthetic(n));
            }
            names.sort_by(|a, b| {
                let sa = entry_relevance(query, a);
                let sb = entry_relevance(query, b);
                sb.cmp(&sa)
                    .then_with(|| b.ends_with('/').cmp(&a.ends_with('/')))
                    .then_with(|| a.cmp(b))
            });
            let limit = if is_direct { SHOWN } else { 12 };
            let more = total > names.len().min(limit);
            names.truncate(limit);
            return Some((current.to_path_buf(), names.join(", "), more, is_direct));
        }
        if let Some(seg) = current.file_name() {
            child_segment = seg.to_string_lossy().into_owned();
        }
        dir = current.parent();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A missing path is answered with what the closest real folder holds, so a
    /// wrong root (`Application/Studio/...`) is corrected in the same step.
    #[test]
    fn a_missing_path_is_answered_with_the_nearest_folder_that_exists() {
        let base = std::env::temp_dir().join(format!("rune-nearby-{}", std::process::id()));
        let project = base.join("project");
        std::fs::create_dir_all(project.join("Engine/src")).unwrap();
        std::fs::write(project.join("Cargo.toml"), "").unwrap();
        std::fs::write(project.join(".hidden"), "").unwrap();
        let (dir, shown, _, direct) =
            nearest_folder(&project.join("Application/Studio/x.rs")).unwrap();
        assert_eq!(dir, project);
        assert!(!direct);
        assert!(shown.contains("Engine/"), "{shown}");
        assert!(shown.contains("Cargo.toml"), "{shown}");
        assert!(!shown.contains(".hidden"), "{shown}");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn missing_file_in_existing_folder_prefers_fuzzy_matches_over_synthetic_lambda_noise() {
        let base = std::env::temp_dir().join(format!("rune-fuzzy-{}", std::process::id()));
        let wm = base.join("wm");
        std::fs::create_dir_all(&wm).unwrap();
        for i in 0..10 {
            std::fs::write(wm.join(format!("$$Lambda$Noise{i}Generated.java")), "").unwrap();
        }
        std::fs::write(wm.join("ActivityDisplay.java"), "").unwrap();
        std::fs::write(wm.join("ColorLockController.java"), "").unwrap();
        std::fs::write(wm.join("TaskLockController.java"), "").unwrap();

        let (dir, shown, more, direct) =
            nearest_folder(&wm.join("ColorLockTaskController.java")).unwrap();
        assert_eq!(dir, wm);
        assert!(direct);
        assert!(more);
        assert!(
            shown.starts_with("ColorLockController.java"),
            "closest fuzzy match must rank first: {shown}"
        );
        assert!(shown.contains("TaskLockController.java"), "{shown}");
        assert!(
            !shown.contains("$$Lambda$"),
            "synthetic $$Lambda$ noise must not crowd out relevant matches: {shown}"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }
}
