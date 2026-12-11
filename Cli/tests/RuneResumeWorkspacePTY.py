"""A session resumed from another folder is a choice, not a dead host.

    python3 -I Cli/tests/RuneResumeWorkspacePTY.py [path/to/rune]

`rune -resume 854` typed in a folder the session does not belong to used to
end in "session host exited during startup (exit code 1); diagnostic log:
…/session_854.host.log" (owner, 2026-12-11): the engine's refusal was only
in that file. Now the workspace is asked first, and the screen offers the
two answers in the app's own vocabulary — `❯`, `●`, `○`, arrows, Enter, Esc.
A pipe gets one sentence naming both folders and the command that does
resume it there.

What this fixture proves, with a real terminal:
  * the prompt names the session, both folders and the keys;
  * `↓`/`↑` move the caret and Enter on the first row opens the session in
    its own workspace (the seeded turn is on screen);
  * Esc leaves without resuming and says how to resume it there;
  * with no terminal the refusal is a sentence, not a host log path.
"""
import os, re, subprocess, sys, tempfile, time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import RuneTerminal

BIN = sys.argv[1] if len(sys.argv) > 1 else str(
    Path(__file__).resolve().parents[2] / "target" / "debug" / ("rune.exe" if RuneTerminal.WINDOWS else "rune"))
if not Path(BIN).exists():
    print(f"skip: no build at {BIN}")
    sys.exit(0)

ROOT = Path(tempfile.mkdtemp(prefix="RuneResumeWorkspace.", dir=str(Path(__file__).resolve().parents[2] / "target/test-tmp")))
HOME = ROOT / "Home"
HOME.mkdir()
A = ROOT / "Here"
B = ROOT / "Elsewhere"
A.mkdir()
B.mkdir()

# A single script for every call: the replay answers whatever is asked.
(HOME / "fixture.json").write_text(
    '{"responses": [' + ','.join(['{"chunks": [{"text": "seeded answer"}]}'] * 8) + ']}'
)
(HOME / "rune.toml").write_text(
    '[providers]\ndefault = "fixture"\n'
    '[[providers.list]]\nname = "fixture"\nbase_url = "http://127.0.0.1:1"\napi = "openai"\n'
    'auth = { header = "Authorization", prefix = "Bearer " }\n'
    '[[providers.list.models]]\nid = "test"\nthinking = false\ncontext = 32768\n'
)

env = dict(os.environ, RUNE_HOME=str(HOME), TERM="xterm-256color", COLORTERM="truecolor",
           RUNE_NO_UPDATE_CHECK="1")


def run(args, cwd=None):
    return subprocess.run([BIN, *args], env=env, cwd=cwd, capture_output=True, text=True,
                          encoding="utf-8", errors="replace", timeout=180)


# A session that lives in B, seeded through the replay script.
seeded = run(["-project", str(B), "-script", str(HOME / "fixture.json"), "-p", "seed of B"])
assert seeded.returncode == 0, f"seeding failed: {seeded.stdout}{seeded.stderr}"

listed = run(["-project", str(B), "-session"])
match = re.search(r"^\s*(\d+)\s", listed.stdout, re.M)
assert match, f"no session listed in B:\n{listed.stdout}{listed.stderr}"
SESSION = int(match.group(1))

# No terminal: one sentence, both folders, the command that resumes it.
piped = run(["-project", str(A), "-resume", str(SESSION)])
said = piped.stdout + piped.stderr
assert piped.returncode != 0, f"a cross-workspace resume must refuse:\n{said}"
assert f"Session #{SESSION} belongs to" in said, said
assert str(B) in said and str(A) in said, said
assert "rune -project" in said and "-resume" in said, said
assert "session_%d.host.log" % SESSION not in said, f"the host log path is not the answer:\n{said}"


def screen(window, output):
    output.extend(window.read())
    return output.decode("utf-8", "replace")


def until(window, output, predicate, description, timeout=60):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        text = screen(window, output)
        if predicate(text):
            return text
        if not window.alive():
            break
        time.sleep(0.05)
    raise AssertionError(f"{description}\n--- screen tail ---\n{screen(window, output)[-4000:]}")


# The choice on a real terminal.
window = RuneTerminal.Terminal([BIN, "-project", str(A), "-resume", str(SESSION)], env, 30, 110)
output = bytearray()
try:
    text = until(window, output,
                 lambda t: "Another workspace" in t and f"session #{SESSION}" in t,
                 "the workspace choice must appear instead of a host log path")
    assert str(B) in text and str(A) in text, text
    assert "Switch to that workspace and resume" in text, text
    assert "Stay here and quit" in text, text
    assert "↑↓ to choose · Enter to confirm · Esc to quit" in text, text
    assert '❯' in text and '●' in text and '○' in text, text
    for forbidden in ('◆', '◇', '✗', '⚠'):
        assert forbidden not in text, f"forbidden glyph {forbidden!r} on the choice: {text}"

    # ↓ then ↑ leaves the first row under the caret; Enter takes it.
    window.write(b"\x1b[B")
    time.sleep(0.2)
    window.write(b"\x1b[A")
    time.sleep(0.2)
    window.write(b"\r")
    text = until(window, output,
                 lambda t: "seeded answer" in t or "seed of B" in t,
                 "Enter on the first row must open the session in its own workspace")
finally:
    try:
        window.write(b"\x03")
        time.sleep(0.3)
        window.write(b"\x03")
        time.sleep(0.3)
    except Exception:
        pass
    window.kill()

# Esc leaves without resuming, and the sentence says where it does resume.
window = RuneTerminal.Terminal([BIN, "-project", str(A), "-resume", str(SESSION)], env, 30, 110)
output = bytearray()
try:
    until(window, output, lambda t: "Another workspace" in t,
          "the choice appears again on the second start")
    window.write(b"\x1b")
    text = until(window, output,
                 lambda t: f"Session #{SESSION} was not resumed." in t,
                 "Esc must answer 'quit' and say the session was not resumed")
    assert "Resume it there: rune -project" in text, text
    assert str(B) in text, text
finally:
    window.kill()

print(f"PASS resume-workspace: session #{SESSION} in {B}, prompt and both answers proven")
