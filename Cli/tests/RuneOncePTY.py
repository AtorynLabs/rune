"""Regression: `rune -p` draws the main screen's own pieces and holds for q.

python3 -I Cli/tests/RuneOncePTY.py [path/to/rune]
One-shot (owner, 2026-12-11/12): the prompt in its `you` box, the thinking row
settling `Thinking` -> `Thought` and staying, the ANSWER STREAMING as it
happens (a prefix is on screen while the provider is still sending), the
`✾ Response for` metrics row with the close hint, and `q` ends the process.
The request carries no tool schemas and the one-shot note rides with the
system prompt.
"""
import importlib.util
import time
from pathlib import Path

spec = importlib.util.spec_from_file_location("live", Path(__file__).with_name("RuneLiveProviderPTY.py"))
live = importlib.util.module_from_spec(spec)
spec.loader.exec_module(live)

CHUNKS = ["The one-shot answer, ", "printed as it happens, ", "word by word."]
ANSWER = "".join(CHUNKS)


def stream_thinking_then_answer(chunks, think_seconds=1.0, think_every=0.3, every=0.8):
    """OpenAI stream: reasoning deltas for a moment, then the answer in chunks
    with a pause between them, so the terminal has a real window in which the
    answer must already be visible while the provider is still sending."""
    def run(h, stream):
        live.open_stream(h)
        end = time.monotonic() + think_seconds
        while time.monotonic() < end:
            live.say(h, live.delta(role="assistant", reasoning_content="still weighing it. "))
            time.sleep(think_every)
        for chunk in chunks:
            live.say(h, live.delta(role="assistant", content=chunk))
            time.sleep(every)
        live.say(h, live.finish("stop"))
        live.close_stream(h)
    return run


def main():
    provider = live.Provider()
    (live.HOME / "rune.toml").write_text(
        '[providers]\ndefault = "fake"\n[[providers.list]]\nname = "fake"\n'
        f'base_url = "http://127.0.0.1:{provider.port}/v1"\n'
        'auth = { header = "Authorization", prefix = "Bearer " }\n'
        '[[providers.list.models]]\nid = "fake-model"\nthinking = false\ncontext = 65536\n'
    )
    provider.queue(stream_thinking_then_answer(CHUNKS, 0.8))
    w = live.Window(["-p", "Explain the fix in one line", "-project", str(live.PROJECT)],
                    rows=40, cols=120)
    try:
        live.until(lambda: w.shows("╭─ you"), "the prompt's box", w)
        live.until(lambda: w.shows("Explain the fix in one line"), "the prompt in its box", w)
        live.until(lambda: w.shows("● Thought"), "the settled thinking row", w)
        # The answer STREAMS: the first chunk is on screen while the provider
        # is still holding the last two back, before the metrics row exists.
        live.until(lambda: w.shows(CHUNKS[0]), "the first streamed chunk", w)
        seen_early = False
        end = time.monotonic() + 1.0
        while time.monotonic() < end:
            w.drain()
            if w.shows(CHUNKS[0]) and not w.shows("✾ Response for"):
                seen_early = True
                break
        assert seen_early, (
            "the answer never streamed before the metrics row:\n" + w.screen.text())
        # The person's Enter mid-stream must not land inside a screen that
        # redraws in place: the echo is off for the whole run (owner, 2026-12-12).
        w.send(b"\r")
        live.until(lambda: w.shows("✾ Response for"), "the metrics row", w)
        live.until(lambda: w.shows(ANSWER), "the full streamed answer", w)
        live.until(lambda: w.shows("press q/esc to close"), "the close hint", w)
        text = w.screen.text()
        assert "● Thinking" not in text, "the row settled in place:\n" + text
        assert " words" in text, "the count rides beside the row:\n" + text
        assert "· 0.0s" not in text and "· 1 tool" not in text, "no legacy footer:\n" + text
        assert text.count("word by word.") == 1, "no duplicated answer:\n" + text
        assert text.count("● Thought") == 1, "exactly one settled thinking row:\n" + text
        assert text.count(CHUNKS[0]) == 1, "Enter echoed into the stream:\n" + text
        # One API call, no schemas on the wire, the note in the system text.
        calls = provider.main_calls()
        assert len(calls) == 1, f"{len(calls)} main calls: {calls}"
        body = calls[0]["body"]
        assert body.get("tools") in (None, [],), "no tool schemas offered: " + str(body.get("tools"))
        system = " ".join((m.get("content") or "") for m in body.get("messages", [])
                          if m.get("role") == "system")
        assert "<one_shot>" in system, "the one-shot note rides with the system prompt"
        assert "inspect_file" in system, "the note names what a full session could do"
        # `q` lets the shell back; the screen stays until it does.
        w.send(b"q")
        live.until(lambda: not w.alive(), "q closes the held screen", w)
        print("PASS rune -p: streaming answer, Thought row kept, metrics, q closes")
    finally:
        w.close()


main()
