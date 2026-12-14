//! Shared minimalist CLI presentation layer for non-fullscreen commands.
//!
//! Keeps every `rune -<cmd>` output aligned with Rune's TUI design language
//! (`theme.rs`, `ansi.rs`, `pulse.rs`, `highlight.rs`) while remaining
//! dual-mode: rich themed typography on an interactive TTY, and clean plain
//! output when piped or run with `--no-color`.
//!
//! Uses only authentic Rune production glyphs (`❯`, `●`, `○`, `✓`, `×`, `!`,
//! `·`, `→`, `›`, `─`, `│`, `╭╮╰╯`, `…`, and `pulse::spinner`), with one
//! meaning per glyph across every CLI command:
//! - `✓` ok / present / reachable / enabled
//! - `×` failed / error
//! - `!` warning / missing / needs attention
//! - `●` active / selected / default
//! - `○` empty / inactive / disabled
//! - `·` neutral info / read-only

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use super::ansi::{self, ACCENT, BOLD, CODE, FAINT, MUTED, OK, REMOVED, RESET, RULE, TEXT, WARN};
use super::{highlight, pulse, term};

/// Status marker rendered with Rune's authentic production glyphs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Badge {
    Ok,
    Fail,
    Warn,
    Active,
    Inactive,
    Info,
}

impl Badge {
    pub fn glyph(self) -> &'static str {
        match self {
            Badge::Ok => "✓",
            Badge::Fail => "×",
            Badge::Warn => "!",
            Badge::Active => "●",
            Badge::Inactive => "○",
            Badge::Info => "·",
        }
    }

    pub fn styled(self, rich: bool) -> String {
        let g = self.glyph();
        if !rich {
            return g.to_string();
        }
        let ink = match self {
            Badge::Ok => OK,
            Badge::Active => ACCENT,
            Badge::Fail => REMOVED,
            Badge::Warn => WARN,
            Badge::Inactive => MUTED,
            Badge::Info => ACCENT,
        };
        format!("{ink}{g}{RESET}")
    }
}

/// True when stdout is an interactive terminal and color output is enabled.
pub fn is_rich() -> bool {
    term::is_tty() && ansi::depth() != ansi::Depth::None
}

/// Live terminal column width for CLI layouts (no artificial 80/108 cap).
pub fn cols() -> usize {
    term::query_size().1.max(40)
}

/// Live terminal row height (used for adaptive logo / pagination decisions).
pub fn rows() -> usize {
    term::query_size().0.max(12)
}

/// Inner content width between the 2-column left and right page margins.
/// Header rules, section rules, and tables all share this exact right edge.
pub fn inner_width(width: usize) -> usize {
    width.saturating_sub(4).max(20)
}

/// Subtle horizontal hairline rule.
pub fn rule(width: usize, rich: bool) -> String {
    let line = "─".repeat(width.max(8));
    if rich {
        format!("{RULE}{line}{RESET}")
    } else {
        line
    }
}

/// Minimalist top header for a CLI command view.
pub fn header(title: &str, subtitle: Option<&str>, width: usize, rich: bool) -> String {
    header_with_right(title, subtitle, None, width, rich)
}

/// Top header with an optional right-aligned summary or legend sharing the
/// exact right edge (`width - 4`) of the hairline beneath it.
pub fn header_with_right(
    title: &str,
    subtitle: Option<&str>,
    right: Option<&str>,
    width: usize,
    rich: bool,
) -> String {
    let w = inner_width(width);
    let left = match subtitle {
        Some(sub) if !sub.is_empty() => {
            if rich {
                format!("{ACCENT}{BOLD}❯{RESET} {BOLD}{TEXT}{title}{RESET}  {MUTED}{sub}{RESET}")
            } else {
                format!("{title} — {sub}")
            }
        }
        _ => {
            if rich {
                format!("{ACCENT}{BOLD}❯{RESET} {BOLD}{TEXT}{title}{RESET}")
            } else {
                title.to_string()
            }
        }
    };
    let top = match right.filter(|r| !r.is_empty()) {
        Some(r) => {
            let lw = ansi::width(&left);
            let rw = ansi::width(r);
            if lw + 2 + rw <= w {
                let gap = " ".repeat(w - lw - rw);
                format!("  {left}{gap}{r}")
            } else {
                format!("  {left}\n  {r}")
            }
        }
        None => format!("  {left}"),
    };
    format!("\n{top}\n  {}\n", rule(w, rich))
}

/// Section divider with a trailing hairline aligned to `inner_width(width)`.
pub fn section(title: &str, width: usize, rich: bool) -> String {
    let w = inner_width(width);
    let title_w = ansi::width(title);
    let rule_w = w.saturating_sub(title_w + 2).max(6);
    if rich {
        format!(
            "\n  {ACCENT}{BOLD}{title}{RESET}  {RULE}{}{RESET}",
            "─".repeat(rule_w)
        )
    } else {
        format!("\n  {title}")
    }
}

/// Section divider in danger ink (for destructive sub-commands in help).
pub fn section_danger(title: &str, width: usize, rich: bool) -> String {
    let w = inner_width(width);
    let title_w = ansi::width(title);
    let rule_w = w.saturating_sub(title_w + 2).max(6);
    if rich {
        format!(
            "\n  {REMOVED}{BOLD}{title}{RESET}  {RULE}{}{RESET}",
            "─".repeat(rule_w)
        )
    } else {
        format!("\n  {title}")
    }
}

/// Aligned key-value row.
pub fn kv(key: &str, value: &str, key_width: usize, rich: bool) -> String {
    let pad = key_width.saturating_sub(ansi::width(key));
    let spaces = " ".repeat(pad);
    if rich {
        format!("  {MUTED}{key}{spaces}{RESET}  {TEXT}{value}{RESET}")
    } else {
        format!("  {key}{spaces}  {value}")
    }
}

/// Aligned key-value row whose value wraps cleanly onto indented continuation lines.
pub fn kv_wrap(key: &str, value: &str, key_width: usize, width: usize, rich: bool) -> String {
    let inner = inner_width(width);
    let val_w = inner.saturating_sub(key_width + 2).max(16);
    let pad = " ".repeat(key_width.saturating_sub(ansi::width(key)));
    let indent = " ".repeat(2 + key_width + 2);
    let wrapped = ansi::wrap(value, val_w);
    let mut out = String::new();
    for (i, line) in wrapped.iter().enumerate() {
        let trimmed = line.trim_end();
        if i == 0 {
            if rich {
                out.push_str(&format!(
                    "  {MUTED}{key}{pad}{RESET}  {TEXT}{trimmed}{RESET}\n"
                ));
            } else {
                out.push_str(&format!("  {key}{pad}  {trimmed}\n"));
            }
        } else if rich {
            out.push_str(&format!("{indent}{TEXT}{trimmed}{RESET}\n"));
        } else {
            out.push_str(&format!("{indent}{trimmed}\n"));
        }
    }
    if wrapped.is_empty() {
        if rich {
            out.push_str(&format!("  {MUTED}{key}{pad}{RESET}\n"));
        } else {
            out.push_str(&format!("  {key}{pad}\n"));
        }
    }
    out
}

/// Aligned status row with a badge, label, and muted detail.
pub fn status_row(
    badge: Badge,
    label: &str,
    detail: &str,
    label_width: usize,
    rich: bool,
) -> String {
    let pad = label_width.saturating_sub(ansi::width(label));
    let spaces = " ".repeat(pad);
    let mark = badge.styled(rich);
    if rich {
        if detail.is_empty() {
            format!("  {mark} {TEXT}{label}{RESET}")
        } else {
            format!("  {mark} {TEXT}{label}{spaces}{RESET}  {MUTED}{detail}{RESET}")
        }
    } else if detail.is_empty() {
        format!("  {mark} {label}")
    } else {
        format!("  {mark} {label}{spaces}  {detail}")
    }
}

/// Status row whose detail wraps cleanly directly underneath the first detail
/// column (`2 + 2 + label_width + 2` spaces), never drifting off alignment.
pub fn status_row_wrap(
    badge: Badge,
    label: &str,
    detail: &str,
    label_width: usize,
    width: usize,
    rich: bool,
) -> String {
    if detail.is_empty() {
        return format!("{}\n", status_row(badge, label, "", label_width, rich));
    }
    let detail_col = 4 + label_width + 2;
    let avail = width.saturating_sub(detail_col + 2).max(20);
    let lines = ansi::wrap(detail, avail);
    let pad = " ".repeat(label_width.saturating_sub(ansi::width(label)));
    let cont = " ".repeat(detail_col);
    let mark = badge.styled(rich);
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim_end();
        if i == 0 {
            if rich {
                out.push_str(&format!(
                    "  {mark} {TEXT}{label}{pad}{RESET}  {MUTED}{trimmed}{RESET}\n"
                ));
            } else {
                out.push_str(&format!("  {mark} {label}{pad}  {trimmed}\n"));
            }
        } else if rich {
            out.push_str(&format!("{cont}{MUTED}{trimmed}{RESET}\n"));
        } else {
            out.push_str(&format!("{cont}{trimmed}\n"));
        }
    }
    out
}

/// Single-line confirmation, warning, or error notice.
pub fn notice(badge: Badge, message: &str, rich: bool) -> String {
    let mark = badge.styled(rich);
    if rich {
        let ink = match badge {
            Badge::Fail => REMOVED,
            Badge::Warn => WARN,
            _ => TEXT,
        };
        format!("  {mark} {ink}{message}{RESET}")
    } else {
        format!("  {mark} {message}")
    }
}

/// Subtle hint line beneath a section or command output.
pub fn hint(text: &str, rich: bool) -> String {
    if rich {
        format!("  {FAINT}{text}{RESET}")
    } else {
        format!("  {text}")
    }
}

/// Clean empty-state block when a list has zero items.
pub fn empty_state(title: &str, next_step: &str, rich: bool) -> String {
    let mark = Badge::Inactive.styled(rich);
    if rich {
        if next_step.is_empty() {
            format!("  {mark} {MUTED}{title}{RESET}")
        } else {
            format!("  {mark} {MUTED}{title}{RESET}\n  {FAINT}{next_step}{RESET}")
        }
    } else if next_step.is_empty() {
        format!("  {mark} {title}")
    } else {
        format!("  {mark} {title}\n  {next_step}")
    }
}

/// Style an inline command or identifier snippet.
pub fn code(text: &str, rich: bool) -> String {
    if rich {
        format!("{CODE}{text}{RESET}")
    } else {
        text.to_string()
    }
}

/// Truncate an identifier or hash-suffixed string in the middle so both the
/// human prefix and distinguishing suffix stay visible.
pub fn middle_truncate(text: &str, max_cols: usize) -> String {
    if ansi::width(text) <= max_cols {
        return text.to_string();
    }
    if max_cols <= 4 {
        return ansi::truncate(text, max_cols);
    }
    let plain = ansi::plain(text);
    let chars: Vec<char> = plain.chars().collect();
    let keep = max_cols - 1;
    let tail_target = (keep / 2).max(2);
    let head_target = keep - tail_target;

    let mut head = String::new();
    let mut used = 0;
    for &c in &chars {
        let w = ansi::char_width(c);
        if used + w > head_target {
            break;
        }
        head.push(c);
        used += w;
    }

    let mut tail_rev = String::new();
    let mut tused = 0;
    for &c in chars.iter().rev() {
        let w = ansi::char_width(c);
        if tused + w > tail_target {
            break;
        }
        tail_rev.push(c);
        tused += w;
    }
    let tail: String = tail_rev.chars().rev().collect();
    format!("{head}…{tail}")
}

/// Truncate a filesystem path in the middle so the leaf project name and
/// parent folder remain readable (`…/Atoryn/Studio` or `/home/…/target/release`).
pub fn middle_truncate_path(path: &str, max_cols: usize) -> String {
    if ansi::width(path) <= max_cols {
        return path.to_string();
    }
    if max_cols <= 6 {
        return ansi::truncate(path, max_cols);
    }
    let sep = if path.contains('\\') && !path.contains('/') {
        '\\'
    } else {
        '/'
    };
    let parts: Vec<&str> = path.split(sep).filter(|p| !p.is_empty()).collect();
    if parts.len() <= 2 {
        return middle_truncate(path, max_cols);
    }
    // Prefer keeping the last two segments (parent/leaf) first, then adding more
    // trailing segments or the leading root if room permits.
    let mut tail = parts[parts.len() - 1].to_string();
    let mut idx = parts.len() - 1;
    while idx > 0 {
        let candidate = format!("{}{sep}{tail}", parts[idx - 1]);
        if ansi::width(&candidate) + 2 <= max_cols {
            tail = candidate;
            idx -= 1;
        } else {
            break;
        }
    }
    let lead = format!("…{sep}{tail}");
    if ansi::width(&lead) <= max_cols {
        // See if we can also keep the first component (e.g. drive or top dir).
        let first = if path.starts_with('/') {
            format!("/{}", parts[0])
        } else {
            parts[0].to_string()
        };
        let with_first = format!("{first}{sep}…{sep}{tail}");
        if idx > 1 && ansi::width(&with_first) <= max_cols {
            return with_first;
        }
        return lead;
    }
    middle_truncate(path, max_cols)
}

/// Subtle inline proportional bar using Rune's hairline character.
pub fn bar(ratio: f64, width: usize, rich: bool) -> String {
    let w = width.max(4);
    let clamped = ratio.clamp(0.0, 1.0);
    let filled = ((clamped * w as f64).round() as usize).min(w);
    let empty = w.saturating_sub(filled);
    if rich {
        format!(
            "{ACCENT}{BOLD}{}{RESET}{RULE}{}{RESET}",
            "─".repeat(filled),
            "─".repeat(empty)
        )
    } else {
        format!("{}{}", "#".repeat(filled), ".".repeat(empty))
    }
}

/// How a flexible table column behaves when space is tight or abundant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColMode {
    /// Never truncate (counts, sizes, scopes, short status labels).
    Fixed,
    /// Prefer keeping full; middle-truncate only if the terminal is too narrow.
    Id,
    /// Prefer keeping full; middle-truncate paths to preserve parent/leaf.
    Path,
    /// Expand to fill all remaining width and wrap cleanly on word boundaries.
    Wrap,
}

#[derive(Debug, Clone, Copy)]
pub struct TableCol<'a> {
    pub header: &'a str,
    pub right: bool,
    pub mode: ColMode,
}

impl<'a> TableCol<'a> {
    pub const fn fixed(header: &'a str, right: bool) -> Self {
        Self {
            header,
            right,
            mode: ColMode::Fixed,
        }
    }
    pub const fn id(header: &'a str) -> Self {
        Self {
            header,
            right: false,
            mode: ColMode::Id,
        }
    }
    pub const fn path(header: &'a str) -> Self {
        Self {
            header,
            right: false,
            mode: ColMode::Path,
        }
    }
    pub const fn wrap(header: &'a str) -> Self {
        Self {
            header,
            right: false,
            mode: ColMode::Wrap,
        }
    }
}

/// Render a borderless table aligned to the exact `inner_width(max_width)` right
/// edge shared by `header()` and `section()`. `ColMode::Wrap` columns fill the
/// remaining width and wrap cleanly onto indented continuation lines.
pub fn table_flex(
    cols: &[TableCol<'_>],
    rows: &[Vec<String>],
    max_width: usize,
    rich: bool,
) -> String {
    table_flex_inner(cols, rows, max_width, rich, true)
}

/// Like [`table_flex`], but never truncates cells when stdout is a pipe so
/// paths and IDs stay intact for scripts and grep.
pub fn table_flex_uncut(
    cols: &[TableCol<'_>],
    rows: &[Vec<String>],
    max_width: usize,
    rich: bool,
) -> String {
    table_flex_inner(cols, rows, max_width, rich, false)
}

fn table_flex_inner(
    cols: &[TableCol<'_>],
    rows: &[Vec<String>],
    max_width: usize,
    rich: bool,
    fit_width: bool,
) -> String {
    let ncols = cols.len();
    if ncols == 0 {
        return String::new();
    }
    let gap = 2usize;
    let total_gaps = gap * ncols.saturating_sub(1);
    let inner = inner_width(max_width);
    let budget = inner.saturating_sub(total_gaps).max(ncols * 4);

    // Measure natural widths.
    let mut widths: Vec<usize> = cols.iter().map(|c| ansi::width(c.header)).collect();
    for row in rows {
        for (i, cell) in row.iter().take(ncols).enumerate() {
            let max_line = cell.lines().map(ansi::width).max().unwrap_or(0);
            widths[i] = widths[i].max(max_line);
        }
    }

    if fit_width {
        let shrink_order = [ColMode::Wrap, ColMode::Path, ColMode::Id, ColMode::Fixed];
        let mut sum: usize = widths.iter().sum();
        for mode in shrink_order {
            let floor = match mode {
                ColMode::Wrap => 18,
                ColMode::Path => 16,
                ColMode::Id => 10,
                ColMode::Fixed => 6,
            };
            while sum > budget {
                let Some((idx, _)) = widths
                    .iter()
                    .enumerate()
                    .filter(|(i, w)| cols[*i].mode == mode && **w > floor)
                    .max_by_key(|(_, w)| **w)
                else {
                    break;
                };
                widths[idx] -= 1;
                sum -= 1;
            }
        }
        if sum < budget {
            let extra = budget - sum;
            if let Some(idx) = cols.iter().rposition(|c| c.mode == ColMode::Wrap) {
                widths[idx] += extra;
            } else if let Some(idx) = cols.iter().rposition(|c| c.mode == ColMode::Path) {
                widths[idx] += extra;
            }
        }
    }

    let content_span = widths.iter().sum::<usize>() + total_gaps;
    let has_flex = cols
        .iter()
        .any(|c| matches!(c.mode, ColMode::Wrap | ColMode::Path));
    let rule_w = if !fit_width {
        inner.max(content_span).min(inner.max(120))
    } else if has_flex {
        content_span.max(inner)
    } else {
        content_span.min(inner)
    };

    let format_single = |text: &str, w: usize, right: bool, mode: ColMode| -> String {
        let cut = if !fit_width {
            text.to_string()
        } else {
            match mode {
                ColMode::Path => middle_truncate_path(text, w),
                ColMode::Id => middle_truncate(text, w),
                _ => ansi::truncate(text, w),
            }
        };
        let vis = ansi::width(&cut);
        let pad = w.saturating_sub(vis);
        if right {
            format!("{}{cut}", " ".repeat(pad))
        } else {
            format!("{cut}{}", " ".repeat(pad))
        }
    };

    let mut out = String::new();
    // Header line
    out.push_str("  ");
    for (i, col) in cols.iter().enumerate() {
        if i > 0 {
            out.push_str("  ");
        }
        let cell = format_single(col.header, widths[i], col.right, ColMode::Fixed);
        if rich {
            out.push_str(&format!("{MUTED}{BOLD}{cell}{RESET}"));
        } else {
            out.push_str(&cell);
        }
    }
    out.push('\n');

    // Hairline separator aligned with header() / section().
    out.push_str(&format!("  {}\n", rule(rule_w, rich)));

    // Data rows (with clean multi-line wrapping for Wrap columns).
    for row in rows {
        let mut cell_lines: Vec<Vec<String>> = Vec::with_capacity(ncols);
        let mut height = 1usize;
        for (i, col) in cols.iter().enumerate() {
            let raw = row.get(i).map(String::as_str).unwrap_or("");
            let lines = if col.mode == ColMode::Wrap {
                let mut wrapped = Vec::new();
                for para in raw.split('\n') {
                    let parts = ansi::wrap(para, widths[i]);
                    if parts.is_empty() {
                        wrapped.push(String::new());
                    } else {
                        for p in parts {
                            wrapped.push(p.trim_end().to_string());
                        }
                    }
                }
                if wrapped.is_empty() {
                    wrapped.push(String::new());
                }
                wrapped
            } else {
                vec![format_single(raw, widths[i], col.right, col.mode)]
            };
            height = height.max(lines.len());
            cell_lines.push(lines);
        }
        for line_idx in 0..height {
            out.push_str("  ");
            for (i, col) in cols.iter().enumerate() {
                if i > 0 {
                    out.push_str("  ");
                }
                let text = cell_lines[i]
                    .get(line_idx)
                    .map(String::as_str)
                    .unwrap_or("");
                let vis = ansi::width(text);
                let pad = widths[i].saturating_sub(vis);
                let cell = if col.right {
                    format!("{}{text}", " ".repeat(pad))
                } else if line_idx + 1 == height && i + 1 == ncols && col.mode == ColMode::Wrap {
                    // No trailing spaces at end of wrapped line so copying stays clean.
                    text.to_string()
                } else if i + 1 == ncols && col.mode == ColMode::Wrap {
                    text.to_string()
                } else {
                    format!("{text}{}", " ".repeat(pad))
                };
                if rich {
                    out.push_str(&format!("{TEXT}{cell}{RESET}"));
                } else {
                    out.push_str(&cell);
                }
            }
            out.push('\n');
        }
    }
    out
}

/// Clean borderless table aligned to `inner_width(max_width)` (compat wrapper
/// around [`table_flex`]).
#[cfg(test)]
pub fn table(
    headers: &[&str],
    rows: &[Vec<String>],
    right_align: &[bool],
    max_width: usize,
    rich: bool,
) -> String {
    let cols: Vec<TableCol<'_>> = headers
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let right = right_align.get(i).copied().unwrap_or(false);
            let mode = if right {
                ColMode::Fixed
            } else if i + 1 == headers.len() && headers.len() >= 2 {
                // Treat the trailing prose column gently so long paths/descriptions
                // never squeeze fixed columns.
                if *h == "Path" || *h == "Project" {
                    ColMode::Path
                } else {
                    ColMode::Id
                }
            } else {
                ColMode::Id
            };
            TableCol {
                header: h,
                right,
                mode,
            }
        })
        .collect();
    table_flex(&cols, rows, max_width, rich)
}

/// Compute Levenshtein edit distance (small CLI command/key strings).
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

/// Return up to `max` close matches for "Did you mean" hints.
pub fn suggest<'a>(needle: &str, candidates: &[&'a str], max: usize) -> Vec<&'a str> {
    let q = needle.trim_start_matches('-').to_ascii_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(usize, &'a str)> = candidates
        .iter()
        .filter_map(|&cand| {
            let c = cand.trim_start_matches('-').to_ascii_lowercase();
            let d = edit_distance(&q, &c);
            let limit = match q.len() {
                0..=2 => 1,
                3..=5 => 2,
                _ => (q.len() / 2).min(4),
            };
            let prefix_bonus = if c.starts_with(&q) || q.starts_with(&c) {
                0
            } else {
                1
            };
            if d <= limit || (q.len() >= 3 && (c.contains(&q) || q.contains(&c))) {
                Some((d * 2 + prefix_bonus, cand))
            } else {
                None
            }
        })
        .collect();
    scored.sort_by_key(|(score, cand)| (*score, *cand));
    scored.dedup_by_key(|(_, cand)| *cand);
    scored.into_iter().take(max).map(|(_, cand)| cand).collect()
}

/// Structured, actionable error block:
/// `× <title>  <subject>`
/// `  Did you mean   ...`
/// `  Valid          ...`
/// `  Usage          ...`
/// `  More           ...`
#[allow(clippy::too_many_arguments)]
pub fn error_block(
    title: &str,
    subject: &str,
    did_you_mean: &[&str],
    valid: Option<&str>,
    usage: Option<&str>,
    extra: Option<(&str, &str)>,
    more: Option<&str>,
    rich: bool,
) -> String {
    let mut out = String::new();
    let mark = Badge::Fail.styled(rich);
    if rich {
        if subject.is_empty() {
            out.push_str(&format!("  {mark} {REMOVED}{title}{RESET}\n"));
        } else {
            out.push_str(&format!(
                "  {mark} {REMOVED}{title}{RESET}  {BOLD}{TEXT}{subject}{RESET}\n"
            ));
        }
    } else if subject.is_empty() {
        out.push_str(&format!("  {mark} {title}\n"));
    } else {
        out.push_str(&format!("  {mark} {title}  {subject}\n"));
    }
    let label_w = 13usize;
    let push_meta = |out: &mut String, label: &str, value: &str| {
        let pad = " ".repeat(label_w.saturating_sub(label.len()));
        if rich {
            out.push_str(&format!(
                "    {FAINT}{label}{pad}{RESET} {MUTED}{value}{RESET}\n"
            ));
        } else {
            out.push_str(&format!("    {label}{pad} {value}\n"));
        }
    };
    if !did_you_mean.is_empty() {
        push_meta(&mut out, "Did you mean", &did_you_mean.join(" · "));
    }
    if let Some(v) = valid.filter(|s| !s.is_empty()) {
        push_meta(&mut out, "Valid", v);
    }
    if let Some(u) = usage.filter(|s| !s.is_empty()) {
        push_meta(&mut out, "Usage", u);
    }
    if let Some((k, v)) = extra.filter(|(_, v)| !v.is_empty()) {
        push_meta(&mut out, k, v);
    }
    if let Some(m) = more.filter(|s| !s.is_empty()) {
        push_meta(&mut out, "More", m);
    }
    out
}

/// Syntax-highlight a multi-line TOML or JSON snippet using Rune's highlighter.
pub fn highlight_code(lang: &str, text: &str, rich: bool) -> String {
    if !rich {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + 128);
    for (i, line) in text.lines().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let pieces = highlight::pieces(lang, line, TEXT);
        out.push_str(&highlight::paint(line, &pieces, 0..line.len()));
    }
    if text.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// RAII inline spinner on stderr that clears its line cleanly on stop/drop.
pub struct InlineSpinner {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    _quiet: Option<crate::ui::term::Quiet>,
}

impl InlineSpinner {
    pub fn start(label: &str) -> Self {
        let text = Arc::new(Mutex::new(label.to_string()));
        if !is_rich() {
            return Self {
                stop: Arc::new(AtomicBool::new(true)),
                handle: None,
                _quiet: None,
            };
        }
        let _quiet = crate::ui::term::Quiet::enter().ok();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("rune-cli-spinner".into())
            .spawn(move || {
                let mut frame = 0usize;
                let mut out = std::io::stderr();
                // Brief grace period so instantaneous operations never flash.
                for _ in 0..8 {
                    if flag.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(12));
                }
                while !flag.load(Ordering::Relaxed) {
                    let spin = pulse::spinner(frame);
                    frame = frame.wrapping_add(1);
                    let label = text.lock().map(|s| s.clone()).unwrap_or_default();
                    let _ = write!(
                        out,
                        "\r\x1b[2K  {ACCENT}{spin}{RESET} {MUTED}{label}{RESET}"
                    );
                    let _ = out.flush();
                    for _ in 0..8 {
                        if flag.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                let _ = write!(out, "\r\x1b[2K");
                let _ = out.flush();
            })
            .ok();
        Self {
            stop,
            handle,
            _quiet,
        }
    }

    pub fn stop(mut self) {
        self.finish();
    }

    fn finish(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for InlineSpinner {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORBIDDEN_GLYPHS: &[char] = &['◆', '◇', '✗', '⚠'];

    fn assert_no_forbidden_glyphs(s: &str) {
        let plain = ansi::plain(s);
        for &g in FORBIDDEN_GLYPHS {
            assert!(
                !plain.contains(g),
                "output must not contain forbidden glyph '{g}': {plain:?}"
            );
        }
    }

    #[test]
    fn badges_use_only_authentic_rune_glyphs() {
        for badge in [
            Badge::Ok,
            Badge::Fail,
            Badge::Warn,
            Badge::Active,
            Badge::Inactive,
            Badge::Info,
        ] {
            let styled = badge.styled(true);
            assert_no_forbidden_glyphs(&styled);
            assert_eq!(ansi::plain(&styled), badge.glyph());
        }
    }

    #[test]
    fn header_and_table_share_exact_right_edge_at_wide_and_narrow_widths() {
        for width in [60, 80, 108, 160] {
            let h = ansi::plain(&header("Skills", Some("3 available"), width, false));
            let h_rule = h.lines().nth(2).unwrap().trim_start();
            assert_eq!(ansi::width(h_rule), inner_width(width), "width={width}");

            let tbl = ansi::plain(&table_flex(
                &[
                    TableCol::id("Skill"),
                    TableCol::fixed("Scope", false),
                    TableCol::fixed("Status", false),
                    TableCol::wrap("Description"),
                ],
                &[vec![
                    "rune-settings-guide:60fa746c66078b5c".into(),
                    "project".into(),
                    "✓ enabled".into(),
                    "Help users understand and configure Rune: Settings menus, rune.toml options, models, connections, and permissions.".into(),
                ]],
                width,
                false,
            ));
            let t_rule = tbl.lines().nth(1).unwrap().trim_start();
            assert_eq!(
                ansi::width(t_rule),
                ansi::width(h_rule),
                "table rule must match header rule at width={width}"
            );
            for line in tbl.lines() {
                assert!(
                    ansi::width(line) <= width - 2,
                    "table row overflowed at width={width}: {line:?}"
                );
            }
            if width >= 140 {
                assert!(
                    tbl.contains("rune-settings-guide:60fa746c66078b5c"),
                    "wide terminal must not truncate skill ID"
                );
                assert!(
                    tbl.contains("and permissions."),
                    "wide terminal must show full wrapped description"
                );
            }
        }
    }

    #[test]
    fn middle_truncate_path_keeps_leaf_and_parent() {
        let p = "/home/noire/Project/Atoryn/Cloud/SeaDrive/UI/Public";
        let cut = middle_truncate_path(p, 30);
        assert!(ansi::width(&cut) <= 30, "{cut}");
        assert!(cut.ends_with("UI/Public"), "{cut}");
        assert!(cut.contains('…'), "{cut}");
    }

    #[test]
    fn suggest_finds_close_commands_and_keys() {
        let cmds = &["-tools", "-doctor", "-provider", "-storage", "-sandbox"];
        assert!(suggest("-tols", cmds, 2).contains(&"-tools"));
        assert!(suggest("-doktor", cmds, 2).contains(&"-doctor"));
        assert!(suggest("-provder", cmds, 2).contains(&"-provider"));
        assert!(
            suggest("temperature", &["generation.temperature", "ui.theme"], 2)
                .contains(&"generation.temperature")
        );
    }

    #[test]
    fn table_aligns_and_truncates_cleanly() {
        let out = table(
            &["Name", "Status", "Size"],
            &[
                vec!["alpha".into(), "ok".into(), "1.2 MB".into()],
                vec![
                    "very-long-workspace-name-for-truncation".into(),
                    "idle".into(),
                    "42 KB".into(),
                ],
            ],
            &[false, false, true],
            44,
            false,
        );
        assert_no_forbidden_glyphs(&out);
        for line in out.lines() {
            assert!(
                ansi::width(line) <= 44,
                "table row exceeded width budget: {line:?}"
            );
        }
    }

    #[test]
    fn header_section_and_empty_state_contain_no_forbidden_glyphs() {
        let h = header("Diagnostics", Some("v0.13.1"), 80, true);
        let s = section("Workspace", 80, true);
        let e = empty_state("No sessions yet.", "Run `rune` to start one.", true);
        assert_no_forbidden_glyphs(&h);
        assert_no_forbidden_glyphs(&s);
        assert_no_forbidden_glyphs(&e);
        assert!(ansi::plain(&h).contains("Diagnostics"));
        assert!(ansi::plain(&e).contains("No sessions yet."));
    }
}
