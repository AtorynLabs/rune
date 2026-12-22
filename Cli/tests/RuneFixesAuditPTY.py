"""End-to-end cross-platform PTY verification for the 2026-11-27 audit fixes.

    python3 -I -B Cli/tests/RuneFixesAuditPTY.py [path/to/rune]

Runs a real Rune binary inside a real terminal (PTY on Linux/macOS, ConPTY on
Windows) against a real local HTTP SSE provider and verifies:
  1. Sidebar `Not Priced` lists unpriced models in the shared value column.
  2. Boundary-safe `<think>` / `<thought>` parser: leading `<think>` becomes
     Thought while literal `<thought>...</thought>` inside answer prose never
     splits the response.
  3. `/ option` slash palette renders in-flow without overwriting the newest
     chat line (and preserves scroll anchor mid-chat), and `Esc` dismisses the
     palette without erasing typed composer text.
  4. `/logs` defaults to 1-line compact summaries and opens to raw upstream HTTP
     error bodies on Enter without synthetic `{"reason": ...}` JSON wrappers.
  5. `inspect_file` missing file renders cleanly with red bullet (no raw
     `<tool_notice>` box) while delivering accurate fuzzy matches (filtering
     synthetic `$$Lambda$` noise) to the AI.
  6. `!` manual shell submitted while AI is active queues in strict FIFO order
     behind the in-flight response, labels `Command from user`, and tags
     `<manual_shell origin="user">` for the next AI call.
  7. Compaction carries unique `cmp_N` IDs and its divider survives `-resume`.
  8. Sub-agent UI renders compact `•` bullets (no chevrons), toggles workers on
     mouse click even with 1-column jitter, and hides noisy internal sub-agent
     `System_Notification` boxes from the main chat transcript.
"""
import importlib.util
import json
import os
from pathlib import Path
import shutil
import sys
import threading
import time

sys.dont_write_bytecode = True
SPEC = importlib.util.spec_from_file_location(
    "live", Path(__file__).with_name("RuneLiveProviderPTY.py")
)
live = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(live)

BINARY = live.ROOT / ("rune-audit-e2e.exe" if live.WINDOWS else "rune-audit-e2e")
shutil.copy2(live.BIN, BINARY)
live.BIN = str(BINARY)
os.environ["HOME"] = str(live.HOME)
os.environ.pop("RUNE_PROCESS_TREE", None)

HOME_KEY, DELETE_KEY = b"\x1b[H", b"\x1b[3~"


def paste(window, text):
    window.send(b"\x1b[200~" + text.encode() + b"\x1b[201~")


def composer_state(session_id=1):
    folder = live.session_dir(session_id)
    path = folder / "composer.json" if folder else None
    return json.loads(live.RuneTerminal.read_document(path)) if path and path.exists() else {}


def clear_input(window):
    text = composer_state().get("text", "")
    if text:
        window.send(HOME_KEY + DELETE_KEY * (len(text) + 4))
        live.until(lambda: composer_state().get("text", "") == "", "clear composer", window)


def main():
    provider = live.Provider()
    (live.HOME / "rune.toml").write_text(
        '[ui]\nmouse = true\nsidebar = true\n'
        '[host]\nidle_lifetime = "1s"\n'
        '[classifier]\nenabled = false\n'
        '[retry]\ninitial_delay = "100ms"\nmax_delay = "200ms"\nmax_attempts = 3\n'
        '[providers]\ndefault = "fake"\n'
        '[[providers.list]]\nname = "fake"\n'
        f'base_url = "http://127.0.0.1:{provider.port}/v1"\n'
        'auth = { header = "Authorization", prefix = "Bearer " }\n'
        '[[providers.list.models]]\nid = "fake-model"\nthinking = true\ncontext = 65536\n'
        '[sub_agent]\nmodels = [{ provider = "fake", id = "fake-model", enabled = true }]\n'
    )

    wm_dir = live.PROJECT / "wm"
    wm_dir.mkdir(parents=True, exist_ok=True)
    for i in range(6):
        (wm_dir / f"$$Lambda$Noise{i}.java").write_text("// generated\n")
    (wm_dir / "ColorLockController.java").write_text("class ColorLockController {}\n")

    windows = []
    window = live.Window(["-project", str(live.PROJECT)], rows=34, cols=130)
    windows.append(window)
    try:
        live.until(lambda: window.shows("fake-model"), "initial paint", window)

        # 1 & 2. Boundary-safe <think> + literal <thought> in prose + Sidebar Not Priced
        def think_and_literal(handler, stream):
            live.open_stream(handler)
            live.say(handler, live.delta(role="assistant", content="<think>internal plan</think>\n"))
            live.say(
                handler,
                live.delta(
                    content="LITERAL-PROSE `<thought>...</thought>` stays intact."
                ),
            )
            live.say(handler, live.finish("stop"))
            live.close_stream(handler)

        live.ask(
            window,
            provider,
            "check thinking boundary",
            think_and_literal,
            expect="LITERAL-PROSE",
        )
        live.settled(window)
        screen = window.screen.text()
        assert "LITERAL-PROSE" in screen and "<thought>...</thought>" in screen and "stays intact." in screen, screen
        assert "Thought" in screen, screen
        assert "Not Priced" in screen and "fake:fake-m" in screen, f"missing sidebar Not Priced:\n{screen}"
        assert "• 2 Requests" in screen, f"missing per-model request count:\n{screen}"
        print("PASS 1&2: boundary-safe <think>/<thought> and sidebar Not Priced", flush=True)

        # 3. Seed enough chat lines to fill viewport, test in-flow `/` palette & non-destructive Esc
        for n in range(10):
            live.ask(
                window,
                provider,
                f"seed-{n}",
                live.text(f"SEED_REPLY_{n:02}"),
                expect=f"SEED_REPLY_{n:02}",
            )
            live.settled(window)

        paste(window, "keep this /com")
        live.until(
            lambda: window.shows("/compact") and window.shows("SEED_REPLY_09"),
            "in-flow palette keeps newest chat row visible",
            window,
        )
        live.press_escape(window)
        live.until(
            lambda: not window.shows("/compact")
            and composer_state().get("text") == "keep this /com",
            "Esc dismisses palette without erasing user input",
            window,
        )
        clear_input(window)

        # Scroll mid-chat, open `/`, ensure chat stays anchored (does not jump to bottom)
        for _ in range(8):
            live.wheel(window, True, 8, 12)
        live.until(lambda: not window.shows("SEED_REPLY_09"), "scrolled mid-chat", window)
        paste(window, "/")
        live.until(lambda: window.shows("/compact"), "palette open mid-chat", window)
        assert not window.shows("SEED_REPLY_09"), "opening `/` mid-chat must not jump to bottom"
        window.send(b"\x1b[1;5B")  # Ctrl+Down jump to latest
        live.until(
            lambda: window.shows("SEED_REPLY_09") and window.shows("/compact"),
            "scrolling down reveals latest chat row above palette",
            window,
        )
        live.press_escape(window)
        live.until(lambda: not window.shows("/compact"), "palette dismissed before clear", window)
        clear_input(window)
        live.until(lambda: window.shows("ask, or / for commands"), "composer clean", window)
        print("PASS 3: in-flow `/` palette + scroll preservation + non-destructive Esc", flush=True)

        # 4. Raw HTTP error in /logs (1-line collapsed, raw body on Enter without {"reason":...})
        raw_err = {"error": {"type": "not_found_error", "message": "RAW-UPSTREAM-404-DETAIL"}}
        live.ask(
            window,
            provider,
            "trigger 404 retry",
            live.status(404, {}, raw_err),
            live.text("RECOVERED_AFTER_404"),
            expect="RECOVERED_AFTER_404",
        )
        live.settled(window)
        paste(window, "/logs warn")
        window.send(b"\r")
        live.until(
            lambda: window.shows("LOGS") and window.shows("RAW-UPSTREA"),
            "/logs warn opened",
            window,
        )
        assert not window.shows("not_found_error"), "collapsed log should stay 1-line summary"
        window.send(b"\r")
        live.until(
            lambda: window.shows("HTTP 404")
            and window.shows("not_found_error")
            and window.shows("RAW-UPSTREAM-404-DETAIL"),
            "Enter opens raw upstream error body",
            window,
        )
        assert '"reason":' not in window.screen.text(), window.screen.text()
        live.press_escape(window)
        live.until(lambda: not window.shows("LOGS\n"), "close /logs", window)
        print("PASS 4: /logs 1-line default + raw upstream error body on Enter", flush=True)

        # 5. inspect_file missing file -> clean UI (no <tool_notice> box) + fuzzy hint to AI
        calls_before = len(provider.main_calls())
        live.ask(
            window,
            provider,
            "read missing java file",
            live.tool(
                "inspect_file",
                {"action": "Read missing controller", "path": "wm/ColorLockTaskController.java"},
            ),
            live.text("INSPECT_RECOVERED"),
            expect="INSPECT_RECOVERED",
        )
        live.settled(window)
        screen = window.screen.text()
        assert "ColorLockTaskController.java" in screen, screen
        assert "<tool_notice>" not in screen and "Closest matches" not in screen, screen
        followup = json.dumps(provider.main_calls()[calls_before + 1]["body"])
        assert "ColorLockController.java" in followup, followup
        assert "$$Lambda$Noise0.java" not in followup, followup
        print("PASS 5: inspect_file not_found clean UI + accurate fuzzy hint to AI", flush=True)

        # 6. Queued `!` manual shell during active AI stream -> strict FIFO + Command from user
        entered = threading.Event()
        release = threading.Event()

        def held_reply(handler, stream):
            live.open_stream(handler)
            entered.set()
            assert release.wait(30), "held reply never released"
            live.say(handler, live.delta(role="assistant", content="HELD_TURN_DONE"))
            live.say(handler, live.finish("stop"))
            live.close_stream(handler)

        marker = live.PROJECT / "fifo-bang.txt"
        provider.queue(held_reply, live.text("AI_SAW_QUEUED_BANG"))
        paste(window, "start held turn")
        window.send(b"\r")
        live.until(entered.is_set, "held turn entered provider", window)
        paste(window, f"! echo QUEUED_BANG_PAYLOAD\necho ran > '{marker}'")
        window.send(b"\r")
        time.sleep(0.25)
        assert not marker.exists(), "queued `!` must not run ahead of in-flight AI step"
        release.set()
        live.until(lambda: window.shows("AI_SAW_QUEUED_BANG"), "AI answered queued `!`", window)
        live.settled(window)
        assert marker.read_text().strip() == "ran"
        screen = window.screen.text()
        assert "Command from user" in screen, screen
        assert screen.index("HELD_TURN_DONE") < screen.index("Command from user") < screen.index("AI_SAW_QUEUED_BANG"), screen
        last_msgs = "\n".join(live.messages_of(provider.main_calls()[-1]))
        assert "QUEUED_BANG_PAYLOAD" in last_msgs and 'origin="user"' in last_msgs, last_msgs
        print("PASS 6: queued `!` FIFO ordering + Command from user + origin=user", flush=True)

        # 7. Compaction ID survives resume and sits before the kept newer turns
        provider.queue(
            live.text("## User requests\n- Audit fixes.\n## Next step\n- Done.")
        )
        paste(window, "/compact")
        window.send(b"\r")
        live.settled(window)
        # The divider is anchored at the summarised cut (before the 5 kept
        # recent turns), which sits above the bottom viewport: scroll up to it.
        for _ in range(40):
            if window.shows("history summarised through turn") and window.shows("(cmp_1)"):
                break
            live.wheel(window, True, 8, 12)
            window.drain()
            time.sleep(0.03)
        live.until(
            lambda: window.shows("history summarised through turn") and window.shows("(cmp_1)"),
            "compaction divider with cmp_1 live",
            window,
        )
        live_screen = window.screen.text()
        assert live_screen.index("history summarised through turn") < live_screen.index("seed-9"), live_screen
        window.close()
        resumed = live.Window(["-project", str(live.PROJECT), "-resume", "1"], rows=34, cols=130)
        windows.append(resumed)
        for _ in range(40):
            if resumed.shows("history summarised through turn") and resumed.shows("(cmp_1)"):
                break
            live.wheel(resumed, True, 8, 12)
            resumed.drain()
            time.sleep(0.03)
        live.until(
            lambda: resumed.shows("history summarised through turn") and resumed.shows("(cmp_1)"),
            "compaction divider survives resume",
            resumed,
        )
        resumed_screen = resumed.screen.text()
        assert resumed_screen.index("history summarised through turn") < resumed_screen.index("seed-9"), resumed_screen
        print("PASS 7: compaction_id divider persists across resume before kept turns", flush=True)

        # 8. Sub-agent bullet `•`, click toggle with 1-col jitter, and hidden sub-agent notification
        def sub_agent_route(handler, stream):
            live.open_stream(handler)
            live.say(handler, live.delta(role="assistant", content="Sub-agent audit done."))
            live.say(handler, live.finish("stop"))
            live.close_stream(handler)

        provider.queue(
            live.tool(
                "spawn_sub_agent",
                {
                    "action": "Spawn two workers",
                    "agents": [
                        {
                            "name": "worker-alpha",
                            "model": "fake:fake-model",
                            "mode": "read_only",
                            "task": "A1\nA2\nA3\nA4\nA5\nA6\nA7",
                        },
                        {
                            "name": "worker-beta",
                            "model": "fake:fake-model",
                            "mode": "read_only",
                            "task": "B1\nB2\nB3\nB4\nB5\nB6\nB7",
                        },
                    ],
                },
            ),
            sub_agent_route,
            sub_agent_route,
            live.text("MAIN_SPAWN_ACK"),
            live.text("MAIN_WAKE_ACK"),
            live.text("MAIN_WAKE_ACK_2"),
        )
        paste(resumed, "spawn sub-agents")
        resumed.send(b"\r")
        live.until(lambda: resumed.shows("Allow once"), "permission card for spawn_sub_agent", resumed)
        resumed.send(b"\r")
        live.until(
            lambda: resumed.shows("• worker-alpha") and resumed.shows("MAIN_SPAWN_ACK"),
            "sub-agent bullet rendered",
            resumed,
        )
        live.settled(resumed)
        screen = resumed.screen.text()
        assert "▾" not in screen and "▸" not in screen, screen
        assert "Sub_Agent_Report" not in screen and "System_Notification" not in screen, (
            f"sub-agent internal notification must not clutter main chat:\n{screen}"
        )
        row = live.row_with(resumed, "• worker-alpha")
        assert row is not None, screen
        col = live.column_of(resumed, row, "worker-alpha") + 1
        # Click with 1-cell drag jitter
        resumed.send(
            f"\x1b[<0;{col};{row + 1}M\x1b[<32;{col + 1};{row + 1}M\x1b[<0;{col + 1};{row + 1}m".encode()
        )
        live.until(lambda: resumed.shows("A7"), "worker-alpha expanded on click with 1-col jitter", resumed)
        print("PASS 8: sub-agent compact bullet, jitter-tolerant click, and clean chat", flush=True)

        # 9. /draft in an active session: Tab still switches mode, and Enter stays in session #1
        with provider.lock:
            provider.plan.clear()
        paste(resumed, "/draft")
        resumed.send(b"\r")
        live.until(lambda: resumed.shows("DRAFT"), "/draft panel opened", resumed)
        resumed.send(b"\t")
        live.until(lambda: resumed.shows("Auto"), "Tab cycles mode while /draft is open", resumed)
        live.ask(
            resumed,
            provider,
            "after draft panel message",
            live.text("STAYED_IN_SAME_SESSION"),
            expect="STAYED_IN_SAME_SESSION",
        )
        live.settled(resumed)
        assert resumed.shows("MAIN_WAKE_ACK"), "active session transcript must remain intact"
        print("PASS 9: /draft allows Tab mode switch and never hijacks session submit", flush=True)
        print("PASS ALL RuneFixesAuditPTY E2E checks", flush=True)
    finally:
        for w in reversed(windows):
            try:
                w.close()
            except Exception:
                pass
        provider.server.shutdown()
        for pid in live.RuneTerminal.holding(live.HOME, live.PROJECT):
            live.RuneTerminal.stop(pid)
        for _ in range(50):
            try:
                BINARY.unlink(missing_ok=True)
                break
            except PermissionError:
                time.sleep(0.1)
    print("Artifacts:", live.ROOT, flush=True)


if __name__ == "__main__":
    main()
