//! Shared minimalist CLI presentation layer for non-fullscreen commands.
//!
//! Keeps every `rune -<cmd>` output aligned with Rune's TUI design language
//! (`theme.rs`, `ansi.rs`, `pulse.rs`, `highlight.rs`) while remaining
//! dual-mode: rich themed typography on an interactive TTY, and clean plain
//! output when piped or run with `--no-color`.
//!
//! Uses only authentic Rune production glyphs (`❯`, `●`, `○`, `✓`, `×`, `!`,
//! `·`, `→`, `›`, `─`, `│`, `╭╮╰╯`, and `pulse::spinner`).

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
            Badge::Ok | Badge::Active => OK,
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

/// Effective content width for CLI layouts, bounded for comfortable reading.
pub fn cols() -> usize {
    term::cols().clamp(48, 108)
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
    let w = width.saturating_sub(4).max(20);
    let top = match subtitle {
        Some(sub) if !sub.is_empty() => {
            if rich {
                format!("  {ACCENT}{BOLD}❯{RESET} {BOLD}{TEXT}{title}{RESET}  {MUTED}{sub}{RESET}")
            } else {
                format!("  {title} — {sub}")
            }
        }
        _ => {
            if rich {
                format!("  {ACCENT}{BOLD}❯{RESET} {BOLD}{TEXT}{title}{RESET}")
            } else {
                format!("  {title}")
            }
        }
    };
    format!("\n{top}\n  {}\n", rule(w, rich))
}

/// Section divider with a subtle trailing hairline.
pub fn section(title: &str, width: usize, rich: bool) -> String {
    let title_w = ansi::width(title);
    let rule_w = width.saturating_sub(title_w + 6).max(6);
    if rich {
        format!(
            "\n  {ACCENT}{BOLD}{title}{RESET}  {RULE}{}{RESET}",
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

/// Clean borderless modern table with a single hairline under the header.
pub fn table(
    headers: &[&str],
    rows: &[Vec<String>],
    right_align: &[bool],
    max_width: usize,
    rich: bool,
) -> String {
    let ncols = headers.len();
    if ncols == 0 {
        return String::new();
    }
    let mut widths: Vec<usize> = headers.iter().map(|h| ansi::width(h)).collect();
    for row in rows {
        for (i, cell) in row.iter().take(ncols).enumerate() {
            widths[i] = widths[i].max(ansi::width(cell));
        }
    }

    // Shrink the widest column(s) gracefully if the table exceeds max_width.
    let gap = 2usize;
    let overhead = 2 + gap * ncols.saturating_sub(1);
    let budget = max_width.saturating_sub(overhead).max(ncols * 4);
    let mut total: usize = widths.iter().sum();
    while total > budget {
        let Some((idx, _)) = widths
            .iter()
            .enumerate()
            .filter(|(_, w)| **w > 8)
            .max_by_key(|(_, w)| **w)
        else {
            break;
        };
        widths[idx] -= 1;
        total -= 1;
    }

    let format_cell = |text: &str, w: usize, right: bool| -> String {
        let truncated = ansi::truncate(text, w);
        let vis = ansi::width(&truncated);
        let pad = w.saturating_sub(vis);
        if right {
            format!("{}{truncated}", " ".repeat(pad))
        } else {
            format!("{truncated}{}", " ".repeat(pad))
        }
    };

    let mut out = String::new();
    // Header line
    out.push_str("  ");
    for (i, h) in headers.iter().enumerate() {
        if i > 0 {
            out.push_str("  ");
        }
        let right = right_align.get(i).copied().unwrap_or(false);
        let cell = format_cell(h, widths[i], right);
        if rich {
            out.push_str(&format!("{MUTED}{BOLD}{cell}{RESET}"));
        } else {
            out.push_str(&cell);
        }
    }
    out.push('\n');

    // Hairline separator
    let rule_w: usize = widths.iter().sum::<usize>() + gap * ncols.saturating_sub(1);
    out.push_str(&format!("  {}\n", rule(rule_w, rich)));

    // Data rows
    for row in rows {
        out.push_str("  ");
        for (i, w) in widths.iter().enumerate() {
            if i > 0 {
                out.push_str("  ");
            }
            let raw = row.get(i).map(|s| s.as_str()).unwrap_or("");
            let right = right_align.get(i).copied().unwrap_or(false);
            let cell = format_cell(raw, *w, right);
            if rich {
                out.push_str(&format!("{TEXT}{cell}{RESET}"));
            } else {
                out.push_str(&cell);
            }
        }
        out.push('\n');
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

/// RAII inline spinner on stderr (or stdout) that clears its line cleanly on stop/drop.
pub struct InlineSpinner {
    stop: Arc<AtomicBool>,
    label: Arc<Mutex<String>>,
    handle: Option<JoinHandle<()>>,
}

impl InlineSpinner {
    pub fn start(label: &str) -> Self {
        let label = Arc::new(Mutex::new(label.to_string()));
        if !is_rich() {
            return Self {
                stop: Arc::new(AtomicBool::new(true)),
                label,
                handle: None,
            };
        }
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let text = Arc::clone(&label);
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
            label,
            handle,
        }
    }

    /// Replace what the spinner says from its next frame on. `-p` uses it to
    /// carry the thinking's word or token count, as the main screen does.
    pub fn set_label(&self, label: &str) {
        if let Ok(mut slot) = self.label.lock() {
            *slot = label.to_string();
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
