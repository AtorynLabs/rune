//! `rune -p "…"` — one prompt, printed as it happens, then out.
//!
//! For scripts, pipes, and the times a person wants one answer rather than a
//! session. It is the same engine and the same protocol as the screen; when
//! piped or run with `--no-color`, output stays completely plain so nothing
//! corrupts a pipe. On an interactive terminal, answers render cleanly with
//! Rune's Markdown renderer, a quiet thinking spinner, and a minimal tool rail.
//!
//! Each segment of answer text is printed once it is the text the session keeps:
//! a pipe cannot take bytes back, so an attempt that is retried, or a response
//! the repetition guard stops, is never printed twice.
//!
//! # Permission in a pipe
//!
//! There is nobody to ask. Rather than hang on a question no one will answer, a
//! permission request is **refused**, and the refusal says which mode would have
//! allowed it. Defaulting to "yes" here would mean a script that runs `rm` the
//! first time a model decides to.

use std::io::Write;
use std::time::{Duration, Instant};

use runeengine::proto::{Decision, StopReason};
use runeengine::{Command, Event};

use crate::driver::Driver;
use crate::ui::ansi::{ACCENT, FAINT, MUTED, OK, REMOVED, RESET, RULE, WARN};
use crate::ui::cli_ui::{self, InlineSpinner};
use crate::ui::markdown;

pub fn run(mut d: Driver, project: String, text: String) -> Result<(), String> {
    let session = d.open(&project)?;
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();
    let started = Instant::now();

    d.engine.handle(Command::Prompt {
        id: 0,
        session,
        text,
        attach: Vec::new(),
    });

    let mut out = std::io::stdout();
    let mut stop = StopReason::End;
    let mut tool_count = 0usize;
    let mut printed_any = false;
    // The thinking's own count, as the main screen measures it: the words the
    // model sent, or — where the provider counted — the tokens it reported,
    // never one estimated from the other (owner, 2026-10-23).
    let mut think_words = 0usize;
    let mut think_tokens: Option<u64> = None;
    let mut spinner = if rich {
        Some(InlineSpinner::start(&thinking_label(
            think_words,
            think_tokens,
        )))
    } else {
        None
    };

    // The answer text of the segment being streamed, held until the segment can
    // be trusted. A pipe cannot take bytes back: an attempt that fails and is
    // repeated, or a model that starts repeating itself and is stopped, would
    // otherwise be printed twice — once as it should not have been, once as it
    // is. `StreamReset` says the attempt's text is void, which only a buffer can
    // honour. Tool lines flush it first, so what is printed keeps its order.
    let mut segment = String::new();
    let flush = |out: &mut std::io::Stdout,
                 segment: &mut String,
                 spinner: &mut Option<InlineSpinner>,
                 printed_any: &mut bool| {
        if !segment.is_empty() {
            if let Some(sp) = spinner.take() {
                sp.stop();
            }
            if rich {
                if *printed_any {
                    let _ = writeln!(out);
                }
                for line in markdown::render(segment.trim_end_matches('\n'), width) {
                    let _ = writeln!(out, "{line}");
                }
            } else {
                let _ = write!(out, "{segment}");
            }
            let _ = out.flush();
            segment.clear();
            *printed_any = true;
        }
    };

    while let Ok(event) = d.events.recv() {
        match event {
            Event::Text { delta, .. } => segment.push_str(&delta),
            // A thinking is shown by what there is of it, exactly as the main
            // screen collapses it: a live count on the one label, which is
            // "Thinking" until the first word or report arrives.
            Event::Thinking { delta, .. } => {
                think_words += delta.split_whitespace().count();
                if let Some(sp) = &spinner {
                    sp.set_label(&thinking_label(think_words, think_tokens));
                }
            }
            Event::ThinkingTokens { tokens, .. } => {
                think_tokens = Some(think_tokens.map_or(tokens, |seen| seen.max(tokens)));
                if let Some(sp) = &spinner {
                    sp.set_label(&thinking_label(think_words, think_tokens));
                }
            }
            // Everything streamed by the attempt that just failed, or that the
            // repetition guard stopped, is void.
            Event::StreamReset { .. } => segment.clear(),
            Event::ToolCall { name, action, .. } => {
                flush(&mut out, &mut segment, &mut spinner, &mut printed_any);
                if let Some(sp) = spinner.take() {
                    sp.stop();
                }
                // The thinking ended when its round went on to call a tool; the
                // next round's thinking starts from nothing again.
                think_words = 0;
                think_tokens = None;
                tool_count += 1;
                if rich {
                    let _ = writeln!(
                        out,
                        "  {RULE}│{RESET} {ACCENT}{name}{RESET} {MUTED}{action}{RESET}"
                    );
                } else {
                    let _ = writeln!(out, "\n· {name}: {action}");
                }
                let _ = out.flush();
                printed_any = true;
            }
            Event::ToolResult { ok, summary, .. } => {
                flush(&mut out, &mut segment, &mut spinner, &mut printed_any);
                if let Some(sp) = spinner.take() {
                    sp.stop();
                }
                if rich {
                    let mark = if ok {
                        format!("{OK}✓{RESET}")
                    } else {
                        format!("{REMOVED}×{RESET}")
                    };
                    let _ = writeln!(out, "  {RULE}│{RESET} {mark} {MUTED}{summary}{RESET}");
                } else {
                    let _ = writeln!(out, "  {summary}");
                }
                let _ = out.flush();
                printed_any = true;
                // The model thinks again after a tool answers, as the main
                // screen's newest block does; the answer that follows stops
                // this on its first flush.
                if rich {
                    spinner = Some(InlineSpinner::start(&thinking_label(0, None)));
                }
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
                if let Some(sp) = spinner.take() {
                    sp.stop();
                }
                if rich {
                    let _ = writeln!(
                        out,
                        "  {WARN}!{RESET} {WARN}refused{RESET} {MUTED}(one-shot): {preview}{RESET}"
                    );
                    let _ = writeln!(
                        out,
                        "    {FAINT}run in `rune` to answer, or use -read-only to avoid the question{RESET}"
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "  refused (nobody to ask in a one-shot run): {preview}\n  \
                         run it in `rune` to answer, or use -read-only to avoid the question"
                    );
                }
                let _ = out.flush();
                printed_any = true;
                d.engine.handle(Command::PermissionReply {
                    id: 0,
                    req,
                    decision: Decision::Deny,
                });
            }
            Event::Error { message, .. } => {
                if let Some(sp) = spinner.take() {
                    sp.stop();
                }
                if rich {
                    let _ = writeln!(out, "  {REMOVED}×{RESET} {REMOVED}{message}{RESET}");
                } else {
                    let _ = writeln!(out, "error: {message}");
                }
                let _ = out.flush();
                printed_any = true;
            }
            Event::Done { stop: reason, .. } => {
                stop = reason;
                break;
            }
            _ => {}
        }
    }
    if let Some(sp) = spinner.take() {
        sp.stop();
    }
    // Whatever the last segment holds is the answer the session keeps.
    flush(&mut out, &mut segment, &mut spinner, &mut printed_any);

    if rich {
        let footer = format_footer(tool_count, started.elapsed());
        let _ = writeln!(out, "\n{FAINT}{footer}{RESET}");
    } else {
        let _ = writeln!(out);
    }
    let _ = out.flush();
    d.engine.shutdown();
    match stop {
        StopReason::Failed => Err("the turn ended on an error".into()),
        _ => Ok(()),
    }
}

/// The one working label, worded exactly as the main screen draws it: the
/// bullet's label is `Thinking`, and the count rides beside it — words of the
/// text the model sent, or the tokens the provider reported, never one
/// estimated from the other — absent until there is something to count.
fn thinking_label(words: usize, tokens: Option<u64>) -> String {
    match tokens {
        Some(0) => "Thinking".to_string(),
        Some(n) => format!("Thinking · {} tokens", crate::ui::draw::thousands(n)),
        None if words > 0 => format!(
            "Thinking · {} words",
            crate::ui::draw::thousands(words as u64)
        ),
        None => "Thinking".to_string(),
    }
}

fn format_footer(tools: usize, elapsed: Duration) -> String {
    let secs = elapsed.as_secs_f64();
    let time = if secs < 10.0 {
        format!("{secs:.1}s")
    } else {
        format!("{:.0}s", secs)
    };
    match tools {
        0 => format!("· {time}"),
        1 => format!("· 1 tool · {time}"),
        n => format!("· {n} tools · {time}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn footer_is_minimal_and_readable() {
        assert_eq!(format_footer(0, Duration::from_millis(420)), "· 0.4s");
        assert_eq!(
            format_footer(1, Duration::from_millis(1850)),
            "· 1.9s".replace("· ", "· 1 tool · ")
        );
        assert_eq!(format_footer(3, Duration::from_secs(12)), "· 3 tools · 12s");
    }

    #[test]
    fn thinking_label_matches_the_main_screen() {
        // The main chat's newest block: `● Thinking` with no count until
        // there is one, then `· N words` — or the reported tokens, which take
        // precedence — never an estimate from the other.
        assert_eq!(thinking_label(0, None), "Thinking");
        assert_eq!(thinking_label(4, None), "Thinking · 4 words");
        assert_eq!(thinking_label(1500, None), "Thinking · 1,500 words");
        assert_eq!(thinking_label(4, Some(0)), "Thinking");
        assert_eq!(thinking_label(4, Some(1234)), "Thinking · 1,234 tokens");
        assert_eq!(thinking_label(0, Some(1234)), "Thinking · 1,234 tokens");
    }
}
