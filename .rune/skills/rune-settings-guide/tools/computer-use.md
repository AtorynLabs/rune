# Computer use (`computer_use`)

Scope: global (`rune.toml`). Purpose: desktop window, accessibility tree, background Chrome DevTools Protocol (CDP) browser control, and screen automation for the main agent (never available to sub-agents). Configured directly via `rune.toml` (or `-config set`); there is no group in `Settings -> Tools`.

| Key | Factory default | Use |
| --- | --- | --- |
| `computer_use.enabled` | `true` | Global toggle for `computer_use`. Enabled by default; set to `false` in `rune.toml` to disable desktop automation. |
| `computer_use.humanize_cursor` | `true` | Move the pointer along a smooth curved trajectory when clicking or hovering. |

## Action ladder & execution modes

1. **Browser via CDP (`launch_chrome`, `browser_tabs`, `browser_navigate`, `browser_snapshot`, `browser_action`, `browser_screenshot`)**: runs in the background over Chrome DevTools Protocol while the browser window stays visible on screen, without moving the user's cursor or changing focus.
2. **Semantic accessibility (`inspect_tree`, `click` / `type_text` with `window_handle` + `target_element`)**: invokes UI controls and sets text through OS accessibility interfaces (`AT-SPI` on Linux, `UI Automation` on Windows, `AXUIElement` on macOS) in the background when supported by the control.
3. **Live foreground input**: drives pointer and keyboard actions on the active display (`xdotool`, KWin / `xdg-desktop-portal` EIS, `Win32`, CoreGraphics) without switching virtual desktops. `list_apps` discovers installed software before `launch_app`.

## Vision requirement & troubleshooting

`computer_use` verifies that the active model supports image input by checking `image` in `Settings -> Models -> Alt+C -> Modalities` (no repeated probe images are sent per call).

- If `computer_use` refuses with a vision error: open `Settings -> Models`, highlight the active model, press `Alt+C`, open `Modalities`, and enable `image` (or switch to a vision-capable model).
- When `CLASSIFIER.md` exists and session mode is `auto`, the classifier reviews each proposed `computer_use` action alongside its target window, element/coordinates, and arguments.

## Default and input reference

| Global key | Factory value | Accepted value / note |
| --- | --- | --- |
| `computer_use.enabled` | `true` | `true` / `false` |
| `computer_use.humanize_cursor` | `true` | `true` / `false` |
