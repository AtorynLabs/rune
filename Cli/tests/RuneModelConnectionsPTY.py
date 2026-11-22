"""Model connection setup asks for what the account needs, never calls vendor APIs:
a preset with its own address asks for the key alone and its Enter connects;
one whose address is the account's asks for that first (owner, 2026-10-22).

python3 -I Cli/tests/RuneModelConnectionsPTY.py [path/to/rune]
Isolated home, existing terminal fixture, local catalogue, no model inference.
"""
import importlib.util
from pathlib import Path
import shutil
import tomllib

spec = importlib.util.spec_from_file_location("live", Path(__file__).with_name("RuneLiveProviderPTY.py"))
live = importlib.util.module_from_spec(spec)
spec.loader.exec_module(live)


def click_text(window, text):
    row = live.row_with(window, text)
    assert row is not None, (text, window.screen.text())
    live.click(window, row + 1, live.column_of(window, row, text) + 1)


def select(window, text):
    for _ in range(80):
        window.drain()
        lines = window.screen.text().splitlines()
        target = next((i for i, line in enumerate(lines) if text in line), None)
        mark = next((i for i, line in enumerate(lines) if "❯" in line), None)
        if target is not None and mark == target:
            return
        before = window.screen.text()
        window.send(b"\x1b[B" if target is None or mark is None or mark < target else b"\x1b[A")
        live.until(lambda: window.screen.text() != before, "selection move", window)
        window.drain()
    raise AssertionError((text, window.screen.text()))


def activate_text(window, text):
    click_text(window, text)
    live.until(
        lambda: live.row_with(window, text) is None
        or "❯" in window.screen.text().splitlines()[live.row_with(window, text)],
        f"{text} focused",
        window,
        5,
    )
    row = live.row_with(window, text)
    if row is not None and "❯" in window.screen.text().splitlines()[row]:
        click_text(window, text)


def edit(window, label, text, title):
    activate_text(window, label)
    live.until(lambda: window.shows(title) and window.shows("Apply"), title, window)
    window.send(b"\x15")
    window.type(text)
    window.send(b"\r")
    live.until(lambda: window.shows("Connect →") and not window.shows("Apply"), "field retained", window)


def main():
    provider = live.Provider()
    (live.HOME / "rune.toml").write_text(
        '[ui]\nmouse = true\nsidebar = false\n[host]\nidle_lifetime = "1s"\n'
        '[providers]\ndefault = "fake"\n[[providers.list]]\nname = "fake"\n'
        f'base_url = "http://127.0.0.1:{provider.port}/v1"\n'
        'auth = { header = "Authorization", prefix = "Bearer " }\n'
        '[[providers.list.models]]\nid = "fake-model"\nthinking = false\n'
    )
    window = live.Window(["-project", str(live.PROJECT)], rows=48, cols=170)
    try:
        live.until(lambda: window.shows("fake-model"), "first paint", window)
        window.send(b"\x07")
        live.until(lambda: window.shows("01 / MODELS"), "Settings", window)
        click_text(window, "Connections")
        live.until(lambda: window.shows("Add connection"), "Connections", window)
        activate_text(window, "Add connection")
        live.until(lambda: window.shows("MODEL PROVIDERS"), "model providers", window)
        select(window, "moonshot")
        window.send(b"\r")
        # The form is the step (owner, 2026-10-23): shown at once, the
        # preset's address in it, no editor over it; Esc leaves the whole
        # addition with nothing saved.
        live.until(lambda: window.shows("NOT CONNECTED YET") and window.shows("Connect →")
                   and window.shows("https://api.moonshot.ai"), "access form", window)
        assert not window.shows("API key / moonshot"), "no editor opens by itself"
        window.send(b"\x1b")
        live.until(lambda: window.shows("API key required") and not window.shows("NOT CONNECTED YET"), "Esc leaves it", window)
        assert "moonshot" not in (live.HOME / "rune.toml").read_text(), "nothing saved"
        select(window, "moonshot")
        window.send(b"\r")
        live.until(lambda: window.shows("NOT CONNECTED YET") and window.shows("https://api.moonshot.ai"), "access form again", window)
        before = tomllib.loads((live.HOME / "rune.toml").read_text())
        assert not any(p["name"] == "local-moonshot" for p in before["providers"]["list"])
        edit(window, "Connection name", "local-moonshot", "Connection name")
        # A test points the preset at the loopback stand-in; giving the
        # address leads straight on to the key, whose Enter connects.
        activate_text(window, "API base URL")
        live.until(lambda: window.shows("Base URL / moonshot") and window.shows("Apply"), "address editor", window)
        window.send(b"\x15")
        window.type(f"http://127.0.0.1:{provider.port}/v1")
        window.send(b"\r")
        live.until(lambda: window.shows("NOT CONNECTED YET") and window.shows("Connect →"), "back on form after URL", window)
        select(window, "API key")
        window.send(b"\r")
        live.until(lambda: window.shows("API key / moonshot"), "key editor", window)
        window.type("fixture-key-not-for-a-vendor")
        assert not provider.calls, "field editing must never run inference"
        window.send(b"\r")
        live.until(lambda: window.shows("NOT CONNECTED YET") and window.shows("Connect →"), "focused on Connect after key", window)
        assert not provider.calls, "key save must wait for explicit Connect"
        select(window, "Connect →")
        window.send(b"\r")
        live.until(lambda: "local-moonshot" in (live.HOME / "rune.toml").read_text(), "saved on explicit Connect", window)
        saved = (live.HOME / "rune.toml").read_text()
        account = next(p for p in tomllib.loads(saved)["providers"]["list"] if p["name"] == "local-moonshot")
        assert account["api"] == "moonshot"
        assert account["base_url"] == f"http://127.0.0.1:{provider.port}/v1"
        assert "fixture-key-not-for-a-vendor" not in saved
        assert "fixture-key-not-for-a-vendor" not in window.screen.text()

        # Custom has no address of its own: it is asked for first, and its
        # key may stay empty.
        live.until(lambda: window.shows("connected and saved"), "connected", window)
        window.send(b"\x1b")
        live.until(lambda: window.shows("Add connection"), "Connections again", window)
        activate_text(window, "Add connection")
        live.until(lambda: window.shows("MODEL PROVIDERS"), "model providers again", window)
        select(window, "Custom provider")
        window.send(b"\r")
        # Shown on the address it needs; Enter opens it.
        live.until(lambda: window.shows("NOT CONNECTED YET"), "custom form", window)
        window.send(b"\r")
        live.until(lambda: window.shows("Base URL / compatible"), "address asked first", window)
        window.type(f"http://127.0.0.1:{provider.port}/v1")
        window.send(b"\r")
        live.until(lambda: window.shows("NOT CONNECTED YET") and window.shows("Connect →"), "back on custom form after URL", window)
        select(window, "Connect →")
        window.send(b"\r")
        live.until(lambda: "\"compatible\"" in (live.HOME / "rune.toml").read_text(), "custom saved", window)
        custom = next(p for p in tomllib.loads((live.HOME / "rune.toml").read_text())["providers"]["list"]
                      if p["name"] == "compatible")
        assert custom["api"] == "compatible" and "secret" not in custom
        assert not provider.calls, "Connect checks catalogue, never model generation"
        print("PASS form first, Esc leaves it whole; key-only preset connects on the key's Enter; account address first; TOML choices, masked vault key, no inference")
    except BaseException:
        (live.ROOT / "FailedScreen.txt").write_text(window.screen.text())
        print("FAILED fixture:", live.ROOT)
        raise
    finally:
        window.close()


if __name__ == "__main__":
    passed = False
    try:
        main()
        passed = True
    finally:
        for pid in live.RuneTerminal.holding(live.HOME, live.PROJECT):
            live.RuneTerminal.stop(pid)
        if passed:
            shutil.rmtree(live.ROOT, ignore_errors=True)
