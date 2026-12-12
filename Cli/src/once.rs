//! `rune -p "…"` — one prompt, one answer, then out.
//!
//! For scripts, pipes, and the times a person wants one answer rather than a
//! session. It is the same engine and the same protocol as the screen; when
//! piped or run with `--no-color`, output stays completely plain so nothing
//! corrupts a pipe. On an interactive terminal the prompt, the thinking and
//! the answer draw exactly as the main screen draws them — the same `you` box,
//! the same `●` row, the same metrics line — the answer streams as it happens
//! (its block redraws in place, the way the main screen's newest block does),
//! and the screen holds for `q` or `esc` before the shell comes back.
//!
//! The engine serves this run one-shot (owner, 2026-12-11): the request
//! carries no tool declarations and nothing can run, so the model answers
//! directly — one API call, two at most when a stray call has to be refused.
//!
//! # Why a pipe still buffers
//!
//! A pipe cannot take bytes back: an attempt that fails and is repeated, or a
//! response the repetition guard stops, would otherwise be printed twice —
//! once as it should not have been, once as it is. So the pipe prints a
//! segment only where it can be trusted. A terminal redraws: the streaming
//! block is erased whole on `StreamReset`, so it may stream the moment the
//! first delta lands.
//!
//! # Permission in a pipe
//!
//! There is nobody to ask — and in a one-shot run there is nothing to ask
//! about: with no tools offered, no call reaches the gate. The handler stays
//! for the engine's sake; it refuses and names the full interface.

use std::io::Write;
use std::time::{Duration, Instant};

use runeengine::proto::{Decision, StopReason};
use runeengine::{Command, Event};

use crate::driver::Driver;
use crate::ui::ansi;
use crate::ui::ansi::{
    ACCENT, BOLD, FAINT, MUTED, OK, REMOVED, RESET, RULE, TEXT, THINK, USER, WARN,
};
use crate::ui::cli_ui;
use crate::ui::draw::{box_bottom, box_top, boxed, render_turn_metrics, thousands};
use crate::ui::markdown;
use crate::ui::term;
use crate::ui::viewport::MAIN_PREVIEW_ROWS;

/// The live answer redraws at most this often; deltas in between only mark it
/// dirty, as the main screen's frame cadence does.
const REDRAW_MIN_INTERVAL: Duration = Duration::from_millis(40);

pub fn run(mut d: Driver, project: String, text: String) -> Result<(), String> {
    let session = d.open(&project)?;
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();
    let started = Instant::now();
    let inner = width.saturating_sub(2).max(10);

    // A screen redrawn in place cannot survive the person's typing landing
    // inside it: the echo is off for the whole run, and whatever was never
    // read is discarded when the run ends — keys typed at a batch answer are
    // not the shell's to run (owner, 2026-12-12).
    let _quiet = if rich {
        term::Quiet::enter_discarding().ok()
    } else {
        None
    };

    let mut screen = Screen::new(rich, width);
    if rich {
        for row in user_box_rows(&text, inner, &term::now_hm()) {
            let _ = writeln!(screen.out, "{row}");
        }
        let _ = screen.out.flush();
    }

    d.engine.handle(Command::Prompt {
        id: 0,
        session,
        text,
        attach: Vec::new(),
    });

    let mut stop = StopReason::End;
    let mut tok_in = 0u64;
    let mut tok_out = 0u64;

    while let Ok(event) = d.events.recv() {
        match event {
            Event::Text { delta, .. } => screen.on_text(&delta),
            Event::Thinking { delta, .. } => screen.thinking(&delta),
            Event::ThinkingTokens { tokens, .. } => screen.thinking_tokens(tokens),
            // Everything streamed by the attempt that just failed, or that the
            // repetition guard stopped, is void — on a terminal the drawn block
            // is erased whole; a pipe can only drop what it never printed.
            Event::StreamReset { .. } => screen.reset_answer(),
            Event::Usage { input, output, .. } => {
                tok_in += input;
                tok_out += output;
            }
            Event::ToolCall { name, action, .. } => {
                screen.answer_boundary();
                // The thinking ended when its round went on to call a tool; the
                // next round's thinking starts from nothing again.
                screen.words = 0;
                screen.tokens = None;
                if rich {
                    let _ = writeln!(
                        screen.out,
                        "  {RULE}│{RESET} {ACCENT}{name}{RESET} {MUTED}{action}{RESET}"
                    );
                } else {
                    let _ = writeln!(screen.out, "\n· {name}: {action}");
                }
                let _ = screen.out.flush();
                screen.printed_any = true;
            }
            Event::ToolResult { ok, summary, .. } => {
                screen.answer_boundary();
                if rich {
                    let mark = if ok {
                        format!("{OK}✓{RESET}")
                    } else {
                        format!("{REMOVED}×{RESET}")
                    };
                    let _ = writeln!(
                        screen.out,
                        "  {RULE}│{RESET} {mark} {MUTED}{summary}{RESET}"
                    );
                } else {
                    let _ = writeln!(screen.out, "  {summary}");
                }
                let _ = screen.out.flush();
                screen.printed_any = true;
                // The model thinks again after a tool answers, as the main
                // screen's newest block does; the answer that follows settles
                // the row again.
                screen.words = 0;
                screen.tokens = None;
            }
            Event::McpInputRequest { session, req, .. } => {
                d.engine.handle(Command::McpInputReply {
                    id: 0,
                    session,
                    req,
                    reply: runeengine::capabilities::input::Reply {
                        action: "decline".into(),
                        content: None,
                    },
                });
            }
            Event::QuestionsRequest { session, req, .. } => {
                d.engine.handle(Command::QuestionsReply {
                    id: 0,
                    session,
                    req,
                    reply: runeengine::tools::questions::Reply::Unavailable,
                });
            }
            Event::PermissionRequest { req, preview, .. } => {
                screen.answer_boundary();
                if rich {
                    let _ = writeln!(
                        screen.out,
                        "  {WARN}!{RESET} {WARN}refused{RESET} {MUTED}(one-shot): {preview}{RESET}"
                    );
                    let _ = writeln!(screen.out, "    {FAINT}run in `rune` to answer{RESET}");
                } else {
                    let _ = writeln!(
                        screen.out,
                        "  refused (nobody to ask in a one-shot run): {preview}\n  \
                         run it in `rune` to answer"
                    );
                }
                let _ = screen.out.flush();
                screen.printed_any = true;
                d.engine.handle(Command::PermissionReply {
                    id: 0,
                    req,
                    decision: Decision::Deny,
                });
            }
            Event::Error { message, .. } => {
                screen.answer_boundary();
                if rich {
                    let _ = writeln!(screen.out, "  {REMOVED}×{RESET} {REMOVED}{message}{RESET}");
                } else {
                    let _ = writeln!(screen.out, "error: {message}");
                }
                let _ = screen.out.flush();
                screen.printed_any = true;
            }
            Event::Done { stop: reason, .. } => {
                stop = reason;
                break;
            }
            _ => {}
        }
    }
    // Whatever the last segment holds is the answer the session keeps.
    screen.finish_answer();

    if rich {
        // The main screen's own metrics row, under its own verb: a one-shot run
        // is one response, not a turn of steps.
        let metrics = render_turn_metrics(
            started.elapsed().as_millis() as u64,
            tok_in,
            tok_out,
            0,
            "",
            runeengine::store::now_ms(),
            0,
            "Response for",
        );
        let _ = writeln!(
            screen.out,
            "\n{metrics} {FAINT}· press q/esc to close{RESET}"
        );
        let _ = screen.out.flush();
        term::wait_close_key();
    } else {
        let _ = writeln!(screen.out);
    }
    let _ = screen.out.flush();
    d.engine.shutdown();
    match stop {
        StopReason::Failed => Err("the turn ended on an error".into()),
        _ => Ok(()),
    }
}

/// What the one-shot screen keeps between events: the thinking row, the
/// streaming answer block, and whether anything has been printed yet.
struct Screen {
    out: std::io::Stdout,
    rich: bool,
    width: usize,
    /// A `●` row is on screen and has not settled yet.
    row_open: bool,
    /// The thinking's own count, as the main screen measures it: the words the
    /// model sent, or — where the provider counted — the tokens it reported,
    /// never one estimated from the other (owner, 2026-10-23).
    words: usize,
    tokens: Option<u64>,
    printed_any: bool,
    /// The answer text being streamed, as the segment the session keeps. On a
    /// pipe it prints only where it can be trusted; on a terminal it redraws
    /// in place, so it streams from the first delta.
    segment: String,
    /// The answer block is open on the terminal, `text_rows` rows tall.
    text_open: bool,
    text_rows: usize,
    last_draw: Option<Instant>,
}

impl Screen {
    fn new(rich: bool, width: usize) -> Screen {
        Screen {
            out: std::io::stdout(),
            rich,
            width,
            row_open: false,
            words: 0,
            tokens: None,
            printed_any: false,
            segment: String::new(),
            text_open: false,
            text_rows: 0,
            last_draw: None,
        }
    }

    /// The model is reasoning: the open row's count moves with it, as the main
    /// screen's newest block does.
    fn thinking(&mut self, delta: &str) {
        self.words += delta.split_whitespace().count();
        self.row_open = true;
        self.draw_row(false);
    }

    fn thinking_tokens(&mut self, tokens: u64) {
        self.tokens = Some(self.tokens.map_or(tokens, |seen| seen.max(tokens)));
        if self.row_open {
            self.draw_row(false);
        }
    }

    /// The row settles to `Thought`, exactly as the main screen's does, and
    /// stays: nothing after it prints above it, and nothing takes it back.
    fn settle(&mut self) {
        if self.row_open {
            self.draw_row(true);
            let _ = writeln!(self.out);
            self.row_open = false;
        }
    }

    fn draw_row(&mut self, settled: bool) {
        if !self.rich {
            return;
        }
        let _ = write!(
            self.out,
            "\r\x1b[2K{}",
            think_row(self.words, self.tokens, settled)
        );
        let _ = self.out.flush();
    }

    /// One delta of answer text arrived. On a pipe it is only buffered; on a
    /// terminal the block streams — redrawn in place, throttled to the main
    /// screen's redraw cadence.
    fn on_text(&mut self, delta: &str) {
        self.settle();
        let beginning = self.segment.is_empty();
        self.segment.push_str(delta);
        if !self.rich {
            return;
        }
        if beginning && self.printed_any {
            // A new segment after tool rows or a previous answer: one blank
            // row between them, as the printed flow always had.
            let _ = writeln!(self.out);
        }
        self.text_open = true;
        let now = Instant::now();
        if self
            .last_draw
            .is_none_or(|t| now.duration_since(t) >= REDRAW_MIN_INTERVAL)
        {
            self.draw_answer();
        }
    }

    /// Redraw the open answer block in place from the segment so far.
    fn draw_answer(&mut self) {
        let lines = markdown::render(self.segment.trim_end_matches('\n'), self.width);
        let seq = block_redraw(self.text_rows, &lines);
        let _ = write!(self.out, "{seq}");
        self.text_rows = lines.len();
        self.printed_any = true;
        self.last_draw = Some(Instant::now());
        let _ = self.out.flush();
    }

    /// Erase the drawn answer block whole (a failed attempt's text is void)
    /// and start the segment over; the cursor waits where the block began.
    /// A thinking that is still running restarts from nothing, exactly as the
    /// main screen's newest block does on a reset.
    fn reset_answer(&mut self) {
        self.segment.clear();
        self.words = 0;
        self.tokens = None;
        if !self.rich {
            return;
        }
        if self.row_open {
            self.draw_row(false);
            return;
        }
        if !self.text_open {
            return;
        }
        let seq = block_erase(self.text_rows);
        let _ = write!(self.out, "{seq}");
        self.text_rows = 0;
        self.last_draw = None;
        let _ = self.out.flush();
    }

    /// Close the answer before something else prints under it: one final
    /// redraw, then the newline that ends the block. A pipe prints its
    /// buffered segment here — the point where it can be trusted.
    fn answer_boundary(&mut self) {
        if self.rich {
            if !self.segment.is_empty() {
                self.draw_answer();
            }
            if self.text_open {
                let _ = writeln!(self.out);
                self.text_open = false;
                self.text_rows = 0;
            }
            self.segment.clear();
            self.last_draw = None;
        } else {
            self.flush_pipe_segment();
        }
    }

    /// The run is over: close the answer for good.
    fn finish_answer(&mut self) {
        self.answer_boundary();
    }

    /// The pipe path's trusted print: the segment goes out once, in order
    /// against the tool lines around it.
    fn flush_pipe_segment(&mut self) {
        if self.segment.is_empty() {
            return;
        }
        if self.rich {
            return;
        }
        if self.printed_any {
            let _ = writeln!(self.out);
        }
        for line in markdown::render(self.segment.trim_end_matches('\n'), self.width) {
            let _ = writeln!(self.out, "{line}");
        }
        let _ = self.out.flush();
        self.segment.clear();
        self.printed_any = true;
    }
}

/// The escape sequence that redraws an open answer block in place: move up to
/// its first row, rewrite every row of the span (each cleared first), and end
/// the cursor on the last row of the new content, so a shrink leaves no stale
/// rows and a growth extends the block. A single-row block needs no movement:
/// `CUU 0` would mean "up one row" and overwrite the row above it.
fn block_redraw(rows_before: usize, lines: &[String]) -> String {
    let rows_after = lines.len();
    let span = rows_before.max(rows_after);
    let mut rows: Vec<&str> = lines.iter().map(String::as_str).collect();
    rows.resize(span, "");
    let mut out = String::new();
    if rows_before > 1 {
        out.push_str(&format!("\x1b[{}A", rows_before - 1));
    }
    let drawn: Vec<String> = rows.iter().map(|row| format!("\r\x1b[2K{row}")).collect();
    out.push_str(&drawn.join("\n"));
    if rows_before > rows_after {
        out.push_str(&format!("\x1b[{}A", rows_before - rows_after));
    }
    out
}

/// Erase an open answer block completely (a failed attempt's text is void):
/// the cursor ends on the row the block began on, ready for the next attempt.
fn block_erase(rows: usize) -> String {
    if rows == 0 {
        return String::new();
    }
    let cleared: Vec<&str> = vec!["\r\x1b[2K"; rows];
    let mut out = String::new();
    if rows > 1 {
        out.push_str(&format!("\x1b[{}A", rows - 1));
    }
    out.push_str(&cleared.join("\n"));
    if rows > 1 {
        out.push_str(&format!("\x1b[{}A", rows - 1));
    }
    out
}

/// The `●` row, worded and inked exactly as the main screen draws thinking
/// (draw.rs `draw_work_text`): a neutral bullet, `Thinking` while it runs and
/// `Thought` once settled, the count beside it — words of the text the model
/// sent, or the tokens the provider reported, never one estimated from the
/// other — absent until there is something to count.
fn think_row(words: usize, tokens: Option<u64>, settled: bool) -> String {
    let label = if settled { "Thought" } else { "Thinking" };
    let word_count = match tokens {
        Some(0) => String::new(),
        Some(n) => format!(" {MUTED}· {} tokens{RESET}", thousands(n)),
        None if words > 0 => format!(" {MUTED}· {} words{RESET}", thousands(words as u64)),
        None => String::new(),
    };
    format!("  {MUTED}●{RESET} {THINK}{label}{RESET}{word_count}")
}

/// The prompt as the main screen draws it (draw.rs `Block::User`): the
/// `╭─ you · HH:MM` rule, wrapped rows, four rows at most, and a plain cut
/// note — a run that is already over has nothing to click.
fn user_box_rows(text: &str, inner: usize, time: &str) -> Vec<String> {
    let text_wrap = inner.saturating_sub(4).max(8);
    let stamp = if time.is_empty() {
        String::new()
    } else {
        format!("{RULE} · {MUTED}{time}{RESET}")
    };
    let mut rows = vec![box_top(&format!("{TEXT}{BOLD}you{RESET}{stamp}"), inner)];
    let lines = ansi::wrap(text, text_wrap);
    let shown = lines.len().min(MAIN_PREVIEW_ROWS);
    for line in &lines[..shown] {
        rows.push(boxed(&format!("{USER}{line}{RESET}"), text_wrap));
    }
    let omitted = lines.len() - shown;
    if omitted > 0 {
        rows.push(boxed(
            &format!("{RULE}… {omitted} lines cut{RESET}"),
            text_wrap,
        ));
    }
    rows.push(box_bottom(inner));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_thinking_row_says_what_the_main_screen_says() {
        // The main chat's row: `● Thinking` with no count until there is one,
        // then `· N words` — or the reported tokens, which take precedence,
        // never an estimate from the other — and `Thought` once it settles.
        let plain = |words: usize, tokens: Option<u64>, settled: bool| {
            ansi::plain(&think_row(words, tokens, settled))
        };
        assert!(plain(0, None, false).ends_with("Thinking"));
        assert!(plain(4, None, false).ends_with("Thinking · 4 words"));
        assert!(plain(1500, None, false).ends_with("Thinking · 1,500 words"));
        assert!(plain(4, Some(1234), false).ends_with("Thinking · 1,234 tokens"));
        assert!(plain(4, Some(0), false).ends_with("Thinking"));
        assert!(plain(0, None, true).ends_with("Thought"));
        assert!(plain(4, None, true).ends_with("Thought · 4 words"));
        assert!(plain(4, Some(1234), true).ends_with("Thought · 1,234 tokens"));
        for row in [think_row(0, None, false), think_row(4, Some(1234), true)] {
            assert!(row.contains("●"), "the bullet is the main screen's: {row}");
        }
    }

    #[test]
    fn the_prompt_box_folds_like_the_main_screen_but_promises_no_click() {
        let rows = user_box_rows("one\ntwo\nthree\nfour\nfive\nsix", 60, "22:26");
        let plain: Vec<String> = rows.iter().map(|r| ansi::plain(r)).collect();
        assert!(plain[0].starts_with("╭─ you · 22:26"), "{plain:?}");
        assert_eq!(plain[0].chars().next_back(), Some('╮'));
        assert_eq!(plain.last().unwrap().chars().next_back(), Some('╯'));
        let body = plain.len() - 2;
        assert_eq!(body, MAIN_PREVIEW_ROWS + 1, "four rows and the cut note");
        let cut = &plain[plain.len() - 2];
        assert!(cut.contains("… 2 lines cut"), "{cut}");
        assert!(
            !cut.contains("Click to open all"),
            "nothing is clickable here"
        );
    }

    #[test]
    fn a_short_prompt_needs_no_cut_note() {
        let rows = user_box_rows("just this", 60, "22:26");
        let plain: Vec<String> = rows.iter().map(|r| ansi::plain(r)).collect();
        assert_eq!(plain.len(), 3, "rule, one row, bottom: {plain:?}");
        assert!(plain[1].contains("just this"));
    }

    #[test]
    fn the_first_draw_writes_the_whole_block_without_cursor_moves() {
        let seq = block_redraw(0, &["alpha".into(), "beta".into()]);
        assert_eq!(ansi::plain(&seq), "\ralpha\n\rbeta");
        assert!(
            seq.starts_with("\r\x1b[2K"),
            "every row is cleared before it is written"
        );
        assert_eq!(seq.matches("\r\x1b[2K").count(), 2);
        assert_eq!(
            seq.matches('\x1b').count(),
            2,
            "clears only — no cursor movement"
        );
        assert!(
            seq.ends_with("beta"),
            "the cursor stays on the block's last row"
        );
    }

    #[test]
    fn a_redraw_moves_up_and_rewrites_the_whole_span() {
        let seq = block_redraw(2, &["alpha two".into(), "beta two".into(), "gamma".into()]);
        assert_eq!(ansi::plain(&seq), "\ralpha two\n\rbeta two\n\rgamma");
        assert!(
            seq.starts_with("\x1b[1A\r\x1b[2K"),
            "up one row, then clear: {seq:?}"
        );
        assert_eq!(
            seq.matches("\r\x1b[2K").count(),
            3,
            "every span row is cleared"
        );
        assert!(seq.ends_with("gamma"), "a growth ends on its own last row");
    }

    #[test]
    fn a_shrink_clears_the_stale_rows_and_ends_on_the_new_last_row() {
        let seq = block_redraw(4, &["alpha".into()]);
        assert_eq!(ansi::plain(&seq), "\ralpha\n\r\n\r\n\r");
        assert!(seq.starts_with("\x1b[3A\r\x1b[2K"), "{seq:?}");
        assert_eq!(
            seq.matches("\r\x1b[2K").count(),
            4,
            "all four old rows cleared"
        );
        assert!(
            seq.ends_with("\x1b[3A"),
            "the cursor climbs back to the block's end"
        );
    }

    #[test]
    fn a_single_row_block_needs_no_cursor_movement() {
        let seq = block_redraw(1, &["alpha two".into()]);
        assert_eq!(ansi::plain(&seq), "\ralpha two");
        assert_eq!(
            seq.matches('\x1b').count(),
            1,
            "the clear only — CUU 0 means up one row"
        );
        assert_eq!(block_erase(1), "\r\x1b[2K");
    }

    #[test]
    fn erasing_a_block_clears_every_row_and_returns_to_its_first() {
        assert_eq!(block_erase(0), "");
        let seq = block_erase(3);
        assert_eq!(ansi::plain(&seq), "\r\n\r\n\r");
        assert!(seq.starts_with("\x1b[2A\r\x1b[2K"));
        assert_eq!(seq.matches("\r\x1b[2K").count(), 3);
        assert!(
            seq.ends_with("\x1b[2A"),
            "the cursor waits where the block began"
        );
    }
}
