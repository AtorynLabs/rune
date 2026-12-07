//! Linux desktop automation backend across X11 and Wayland (KDE Plasma, GNOME,
//! Hyprland, Sway/wlroots) and across distributions (Debian, Ubuntu, Arch,
//! Garuda, Fedora, Alpine).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{json, Value};

use super::{
    bezier_path, crop_png_to_window, find_matching_window, png_dimensions, run_cmd,
    run_cmd_with_stdin, A11yActionResult, CapabilitiesStatus, DisplayBackend, KeyChord, UiElement,
    WindowInfo, MOVE_SLEEP_MS, MOVE_STEPS,
};
use crate::error::{Error, Result};

/// Recover desktop session environment variables (`DISPLAY`, `WAYLAND_DISPLAY`,
/// `DBUS_SESSION_BUS_ADDRESS`, `XDG_RUNTIME_DIR`, `XDG_SESSION_TYPE`,
/// `XDG_CURRENT_DESKTOP`, `XAUTHORITY`) when the process was started from a
/// stripped environment, while always respecting variables explicitly set in
/// the current process environment.
pub fn desktop_env_vars() -> Vec<(String, String)> {
    let explicit_display = std::env::var("DISPLAY")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let explicit_wayland = std::env::var("WAYLAND_DISPLAY")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let explicit_dbus = std::env::var("DBUS_SESSION_BUS_ADDRESS")
        .ok()
        .filter(|s| !s.trim().is_empty());

    // Fast path: when display + session D-Bus are already present in process env,
    // skip spawning `systemctl --user show-environment` completely.
    let need_fallback =
        (explicit_display.is_none() && explicit_wayland.is_none()) || explicit_dbus.is_none();

    static SYSTEMD_ENV: OnceLock<Vec<(String, String)>> = OnceLock::new();
    let empty_vec: Vec<(String, String)> = Vec::new();
    let fallback: &[(String, String)] = if need_fallback {
        SYSTEMD_ENV.get_or_init(|| {
            #[cfg(not(target_os = "linux"))]
            let map = Vec::new();
            #[cfg(target_os = "linux")]
            let map = {
                use std::process::{Command, Stdio};
                let mut map = Vec::new();
                let uid = unsafe { libc::geteuid() };
                let runtime_dir = format!("/run/user/{uid}");
                let bus_path = format!("{runtime_dir}/bus");
                if Path::new(&bus_path).exists() {
                    map.push(("XDG_RUNTIME_DIR".into(), runtime_dir.clone()));
                    map.push((
                        "DBUS_SESSION_BUS_ADDRESS".into(),
                        format!("unix:path={bus_path}"),
                    ));
                }
                if let Ok(child) = Command::new("systemctl")
                    .args(["--user", "show-environment"])
                    .env("XDG_RUNTIME_DIR", &runtime_dir)
                    .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={bus_path}"))
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    if let Ok(out) = super::run_child(child, "systemctl", Duration::from_secs(2)) {
                        let text = String::from_utf8_lossy(&out.stdout);
                        for line in text.lines() {
                            if let Some((k, v)) = line.split_once('=') {
                                if matches!(
                                    k,
                                    "DISPLAY"
                                        | "WAYLAND_DISPLAY"
                                        | "XDG_SESSION_TYPE"
                                        | "XDG_CURRENT_DESKTOP"
                                        | "XAUTHORITY"
                                        | "DBUS_SESSION_BUS_ADDRESS"
                                        | "XDG_RUNTIME_DIR"
                                        | "SWAYSOCK"
                                        | "HYPRLAND_INSTANCE_SIGNATURE"
                                ) {
                                    map.retain(|(ek, _)| ek != k);
                                    map.push((k.to_string(), v.to_string()));
                                }
                            }
                        }
                    }
                }
                if !map.iter().any(|(k, _)| k == "WAYLAND_DISPLAY")
                    && Path::new(&format!("{runtime_dir}/wayland-0")).exists()
                {
                    map.push(("WAYLAND_DISPLAY".into(), "wayland-0".into()));
                }
                if !map.iter().any(|(k, _)| k == "DISPLAY")
                    && Path::new("/tmp/.X11-unix/X0").exists()
                {
                    map.push(("DISPLAY".into(), ":0".into()));
                }
                if !map.iter().any(|(k, _)| k == "XAUTHORITY") {
                    if let Ok(entries) = std::fs::read_dir(&runtime_dir) {
                        if let Some(xauth) = entries.flatten().map(|e| e.path()).find(|p| {
                            p.file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n.starts_with("xauth_"))
                        }) {
                            map.push(("XAUTHORITY".into(), xauth.display().to_string()));
                        }
                    }
                    if !map.iter().any(|(k, _)| k == "XAUTHORITY") {
                        if let Some(home) = crate::platform::home_dir() {
                            let xa = home.join(".Xauthority");
                            if xa.exists() {
                                map.push(("XAUTHORITY".into(), xa.display().to_string()));
                            }
                        }
                    }
                }
                map
            };
            map
        })
    } else {
        &empty_vec
    };

    let mut out = Vec::new();
    for key in [
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
        "XAUTHORITY",
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_RUNTIME_DIR",
        "SWAYSOCK",
        "HYPRLAND_INSTANCE_SIGNATURE",
    ] {
        if let Ok(val) = std::env::var(key) {
            if !val.trim().is_empty() {
                out.push((key.to_string(), val));
                continue;
            }
        }
        if explicit_display.is_some()
            && explicit_wayland.is_none()
            && matches!(
                key,
                "WAYLAND_DISPLAY" | "XDG_SESSION_TYPE" | "XDG_CURRENT_DESKTOP"
            )
        {
            continue;
        }
        if let Some((_, v)) = fallback.iter().find(|(k, _)| k == key) {
            out.push((key.to_string(), v.clone()));
        }
    }
    out.push(("QT_LINUX_ACCESSIBILITY_ALWAYS_ON".into(), "1".into()));
    if std::env::var("GTK_MODULES")
        .map(|v| v.trim().is_empty())
        .unwrap_or(true)
    {
        out.push(("GTK_MODULES".into(), "gail:atk-bridge".into()));
    }
    out
}

pub fn is_screen_locked() -> bool {
    for (svc, path, iface) in [
        (
            "org.freedesktop.ScreenSaver",
            "/ScreenSaver",
            "org.freedesktop.ScreenSaver",
        ),
        (
            "org.gnome.ScreenSaver",
            "/org/gnome/ScreenSaver",
            "org.gnome.ScreenSaver",
        ),
    ] {
        if let Ok(out) = run_cmd("busctl", &["--user", "call", svc, path, iface, "GetActive"]) {
            if out.trim() == "b true" {
                return true;
            }
        }
    }
    // wlroots/Hyprland/Sway (swaylock/hyprlock) and systemd-logind report lock state via LockedHint.
    let session_id = env_val("XDG_SESSION_ID");
    if !session_id.trim().is_empty() {
        if let Ok(out) = run_cmd(
            "loginctl",
            &[
                "show-session",
                session_id.trim(),
                "-p",
                "LockedHint",
                "--value",
            ],
        ) {
            if out.trim().eq_ignore_ascii_case("yes") {
                return true;
            }
        }
    }
    false
}

fn env_val(key: &str) -> String {
    if let Ok(v) = std::env::var(key) {
        if !v.trim().is_empty() {
            return v;
        }
    }
    desktop_env_vars()
        .into_iter()
        .find_map(|(k, v)| (k == key).then_some(v))
        .unwrap_or_default()
}

pub fn detect_linux_backend() -> DisplayBackend {
    if cfg!(target_os = "android")
        && std::env::var("DISPLAY")
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
        && std::env::var("WAYLAND_DISPLAY")
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
    {
        return DisplayBackend::Headless;
    }
    let explicit_display = std::env::var("DISPLAY")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let explicit_wayland = std::env::var("WAYLAND_DISPLAY")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let explicit_session = std::env::var("XDG_SESSION_TYPE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_ascii_lowercase());

    // If DISPLAY is explicitly set in process env and WAYLAND_DISPLAY is not,
    // honor X11 (e.g. Xvfb / Docker X11 / native Xorg session).
    if explicit_display.is_some()
        && explicit_wayland.is_none()
        && explicit_session.as_deref() != Some("wayland")
    {
        return DisplayBackend::LinuxX11;
    }

    let session_type = env_val("XDG_SESSION_TYPE").to_ascii_lowercase();
    let wayland = !env_val("WAYLAND_DISPLAY").is_empty() || session_type == "wayland";
    let display = !env_val("DISPLAY").is_empty();
    if wayland {
        let desktop = env_val("XDG_CURRENT_DESKTOP").to_ascii_lowercase();
        if desktop.contains("kde") || desktop.contains("plasma") {
            DisplayBackend::LinuxWaylandKde
        } else if desktop.contains("gnome") || desktop.contains("ubuntu") {
            DisplayBackend::LinuxWaylandGnome
        } else if desktop.contains("hyprland") {
            DisplayBackend::LinuxWaylandHyprland
        } else if desktop.contains("sway") || desktop.contains("wlroots") {
            DisplayBackend::LinuxWaylandSway
        } else {
            DisplayBackend::LinuxWaylandOther
        }
    } else if display || session_type == "x11" {
        DisplayBackend::LinuxX11
    } else {
        DisplayBackend::Headless
    }
}

pub fn status(
    backend: DisplayBackend,
    chrome_binary: Option<String>,
    active_cdp_port: Option<u16>,
) -> CapabilitiesStatus {
    let has_prog = |name: &str| crate::platform::find_program(name).is_some();
    let mut notes = Vec::new();
    let display_available = backend != DisplayBackend::Headless;

    let (window_listing, screenshot, raw_input, raw_input_driver) = match backend {
        DisplayBackend::LinuxX11 => {
            let win_ok = has_prog("wmctrl") || has_prog("xprop");
            let shot_ok = has_prog("import") || has_prog("scrot");
            let in_ok = has_prog("xdotool");
            if !in_ok {
                notes.push("Install `xdotool` for X11 pointer/keyboard input.".into());
            }
            if !shot_ok {
                notes.push("Install ImageMagick (`import`) or `scrot` for X11 screenshots.".into());
            }
            (
                win_ok,
                shot_ok,
                in_ok,
                if in_ok { "xdotool" } else { "unavailable" }.to_string(),
            )
        }
        DisplayBackend::LinuxWaylandKde => {
            let shot_ok = has_prog("spectacle") || has_prog("grim") || has_prog("python3");
            (true, shot_ok, true, "kwin_eis+xdg_portal".to_string())
        }
        DisplayBackend::LinuxWaylandHyprland => {
            let win_ok = has_prog("hyprctl");
            let shot_ok = has_prog("grim") || has_prog("python3");
            let in_ok = has_prog("wtype") || has_prog("ydotool") || has_prog("python3");
            (
                win_ok,
                shot_ok,
                in_ok,
                "xdg_portal+wtype+ydotool".to_string(),
            )
        }
        DisplayBackend::LinuxWaylandSway => {
            let win_ok = has_prog("swaymsg");
            let shot_ok = has_prog("grim") || has_prog("python3");
            let in_ok = has_prog("wtype") || has_prog("ydotool") || has_prog("python3");
            (
                win_ok,
                shot_ok,
                in_ok,
                "xdg_portal+wtype+ydotool".to_string(),
            )
        }
        DisplayBackend::LinuxWaylandGnome | DisplayBackend::LinuxWaylandOther => {
            let shot_ok = has_prog("gnome-screenshot") || has_prog("grim") || has_prog("python3");
            let in_ok = has_prog("python3") || has_prog("ydotool") || has_prog("xdotool");
            notes.push(
                "Wayland compositors isolate raw input to the active surface; browser automation uses CDP in the background without touching your cursor."
                    .into(),
            );
            (true, shot_ok, in_ok, "xdg_portal+atspi".to_string())
        }
        _ => (false, false, false, "unavailable".to_string()),
    };

    let accessibility = display_available && has_prog("python3");
    let browser_cdp = chrome_binary.is_some();
    if browser_cdp {
        notes.push(
            "Browser automation via `launch_chrome` + `browser_*` runs 100% in the background over CDP without moving your cursor or changing focus."
                .into(),
        );
    }

    CapabilitiesStatus {
        os: "linux".into(),
        backend: backend.as_str().into(),
        display_available,
        window_listing,
        screenshot,
        accessibility,
        raw_input,
        raw_input_driver,
        browser_cdp,
        chrome_binary,
        active_cdp_port,
        notes,
    }
}

pub fn list_windows(backend: DisplayBackend) -> Result<Vec<WindowInfo>> {
    match backend {
        DisplayBackend::LinuxX11 => list_windows_x11(),
        DisplayBackend::LinuxWaylandKde => list_windows_kde()
            .or_else(|_| list_windows_atspi())
            .or_else(|_| list_windows_x11()),
        DisplayBackend::LinuxWaylandHyprland | DisplayBackend::LinuxWaylandSway => {
            list_windows_wlroots()
                .or_else(|_| list_windows_atspi())
                .or_else(|_| list_windows_x11())
        }
        DisplayBackend::LinuxWaylandGnome | DisplayBackend::LinuxWaylandOther => {
            list_windows_gnome()
                .or_else(|_| list_windows_atspi())
                .or_else(|_| list_windows_x11())
        }
        _ => Err(Error::invalid("no Linux display available")),
    }
}

fn list_windows_x11() -> Result<Vec<WindowInfo>> {
    let active_id = run_cmd("xprop", &["-root", "_NET_ACTIVE_WINDOW"])
        .ok()
        .and_then(|s| {
            s.split_whitespace()
                .last()
                .map(|id| id.trim().to_ascii_lowercase())
        })
        .unwrap_or_default();

    if let Ok(raw) = run_cmd("wmctrl", &["-l", "-G", "-p", "-x"]) {
        let mut out = Vec::new();
        for line in raw.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 8 {
                let handle = parts[0].to_string();
                let pid = parts[2].parse::<u32>().ok().filter(|&p| p > 0);
                let x = parts[3].parse().unwrap_or(0);
                let y = parts[4].parse().unwrap_or(0);
                let width = parts[5].parse().unwrap_or(0);
                let height = parts[6].parse().unwrap_or(0);
                let app = parts[7].to_string();
                let title = if parts.len() > 9 {
                    parts[9..].join(" ")
                } else {
                    String::new()
                };
                if width <= 2 && height <= 2 && app.contains("xwaylandvideobridge") {
                    continue;
                }
                let active = !active_id.is_empty()
                    && handle.trim_start_matches("0x").trim_start_matches('0')
                        == active_id.trim_start_matches("0x").trim_start_matches('0');
                out.push(WindowInfo {
                    handle,
                    title,
                    app,
                    pid,
                    x,
                    y,
                    width,
                    height,
                    active,
                });
            }
        }
        if !out.is_empty() {
            return Ok(out);
        }
    }
    let root_out = run_cmd("xprop", &["-root", "_NET_CLIENT_LIST"])?;
    let mut windows = Vec::new();
    for token in root_out
        .split([' ', ',', '\n'])
        .filter(|t| t.starts_with("0x"))
    {
        let id = token.trim();
        if id == "0x0" {
            continue;
        }
        let props = run_cmd(
            "xprop",
            &[
                "-id",
                id,
                "_NET_WM_NAME",
                "WM_NAME",
                "WM_CLASS",
                "_NET_WM_PID",
            ],
        )
        .unwrap_or_default();
        let title = props
            .lines()
            .find(|l| l.starts_with("_NET_WM_NAME") || l.starts_with("WM_NAME"))
            .and_then(|l| l.split_once('='))
            .map(|(_, v)| v.trim().trim_matches('"').to_string())
            .unwrap_or_default();
        let app = props
            .lines()
            .find(|l| l.starts_with("WM_CLASS"))
            .and_then(|l| l.split_once('='))
            .map(|(_, v)| v.trim().trim_matches('"').to_string())
            .unwrap_or_default();
        let pid = props
            .lines()
            .find(|l| l.starts_with("_NET_WM_PID"))
            .and_then(|l| l.split_once('='))
            .and_then(|(_, v)| v.trim().parse::<u32>().ok());

        let (mut x, mut y, mut width, mut height) = (0i32, 0i32, 0u32, 0u32);
        if let Ok(geom) = run_cmd("xdotool", &["getwindowgeometry", "--shell", id]) {
            let val = |k: &str| -> i32 {
                geom.lines()
                    .find_map(|l| l.strip_prefix(k))
                    .and_then(|s| s.trim().parse().ok())
                    .unwrap_or(0)
            };
            x = val("X=");
            y = val("Y=");
            width = val("WIDTH=").max(0) as u32;
            height = val("HEIGHT=").max(0) as u32;
        } else if let Ok(info) = run_cmd("xwininfo", &["-id", id]) {
            for line in info.lines() {
                let t = line.trim();
                if let Some(v) = t.strip_prefix("Absolute upper-left X:") {
                    x = v.trim().parse().unwrap_or(0);
                } else if let Some(v) = t.strip_prefix("Absolute upper-left Y:") {
                    y = v.trim().parse().unwrap_or(0);
                } else if let Some(v) = t.strip_prefix("Width:") {
                    width = v.trim().parse().unwrap_or(0);
                } else if let Some(v) = t.strip_prefix("Height:") {
                    height = v.trim().parse().unwrap_or(0);
                }
            }
        }
        if width <= 2 && height <= 2 && app.contains("xwaylandvideobridge") {
            continue;
        }
        let active = !active_id.is_empty()
            && id
                .to_ascii_lowercase()
                .trim_start_matches("0x")
                .trim_start_matches('0')
                == active_id.trim_start_matches("0x").trim_start_matches('0');
        windows.push(WindowInfo {
            handle: id.to_string(),
            title,
            app,
            pid,
            x,
            y,
            width,
            height,
            active,
        });
    }
    Ok(windows)
}

fn list_windows_kde() -> Result<Vec<WindowInfo>> {
    if let Ok(wins) = list_windows_kwin_dbus() {
        if !wins.is_empty() {
            return Ok(wins);
        }
    }
    let active_id = run_cmd("kdotool", &["getactivewindow"])
        .unwrap_or_default()
        .trim()
        .to_string();
    let raw = run_cmd("kdotool", &["search", "--all", "."])?;
    let mut out = Vec::new();
    for handle in raw
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(50)
    {
        let title = run_cmd("kdotool", &["getwindowname", handle])
            .unwrap_or_default()
            .trim()
            .to_string();
        let app = run_cmd("kdotool", &["getwindowclassname", handle])
            .unwrap_or_default()
            .trim()
            .to_string();
        let pid = run_cmd("kdotool", &["getwindowpid", handle])
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok());
        let geom =
            run_cmd("kdotool", &["getwindowgeometry", "--shell", handle]).unwrap_or_default();
        let val = |k: &str| -> i32 {
            geom.lines()
                .find_map(|l| l.strip_prefix(k))
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0)
        };
        let width = val("WIDTH=").max(0) as u32;
        let height = val("HEIGHT=").max(0) as u32;
        if width <= 2 && height <= 2 {
            continue;
        }
        out.push(WindowInfo {
            handle: handle.to_string(),
            title,
            app,
            pid,
            x: val("X="),
            y: val("Y="),
            width,
            height,
            active: !active_id.is_empty() && active_id == handle,
        });
    }
    Ok(out)
}

fn list_windows_kwin_dbus() -> Result<Vec<WindowInfo>> {
    let script = r#"
import dbus, dbus.service, dbus.mainloop.glib, tempfile, os, json
from gi.repository import GLib

dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
result = []
loop = GLib.MainLoop()

class Receiver(dbus.service.Object):
    @dbus.service.method("org.rune.KWinHelper", in_signature="s", out_signature="")
    def Report(self, payload):
        result.append(payload)
        loop.quit()

svc = f"org.rune.KWinWin_{os.getpid()}"
bus_name = dbus.service.BusName(svc, bus=bus)
recv = Receiver(bus, "/Receiver")

js = f"""
var out = [];
var wins = workspace.windowList();
for (var i = 0; i < wins.length; i++) {{
    var w = wins[i];
    if (w.desktopWindow || w.dock) continue;
    var g = w.frameGeometry;
    var width = Math.round(g.width);
    var height = Math.round(g.height);
    if (width <= 2 || height <= 2) continue;
    var app = String(w.resourceClass || w.resourceName || "");
    if (app.indexOf("xwaylandvideobridge") !== -1) continue;
    out.push({{
        handle: String(w.internalId),
        title: String(w.caption || ""),
        app: app,
        pid: (typeof w.pid === "number" && w.pid > 0) ? w.pid : null,
        x: Math.round(g.x),
        y: Math.round(g.y),
        width: width,
        height: height,
        active: workspace.activeWindow === w && (w.onAllDesktops || !w.desktops || w.desktops.length === 0 || w.desktops.indexOf(workspace.currentDesktop) !== -1)
    }});
}}
callDBus("{svc}", "/Receiver", "org.rune.KWinHelper", "Report", JSON.stringify(out));
"""
fd, path = tempfile.mkstemp(suffix=".js")
os.write(fd, js.encode("utf-8"))
os.close(fd)
try:
    kwin = bus.get_object("org.kde.KWin", "/Scripting")
    scripting = dbus.Interface(kwin, "org.kde.kwin.Scripting")
    plugin = f"rune_list_{os.getpid()}"
    sid = scripting.loadScript(path, plugin, signature="ss")
    sobj = bus.get_object("org.kde.KWin", f"/Scripting/Script{sid}")
    dbus.Interface(sobj, "org.kde.kwin.Script").run()
    GLib.timeout_add(1500, lambda: (loop.quit(), False)[1])
    loop.run()
    try:
        scripting.unloadScript(plugin)
    except Exception:
        pass
finally:
    try:
        os.unlink(path)
    except Exception:
        pass

print(result[0] if result else "[]")
"#;
    let raw = run_cmd("python3", &["-c", script])?;
    let wins: Vec<WindowInfo> = serde_json::from_str(raw.trim()).unwrap_or_default();
    Ok(wins)
}

fn list_windows_atspi() -> Result<Vec<WindowInfo>> {
    let script = r#"
import json
out = []
try:
    import gi
    gi.require_version('Atspi', '2.0')
    from gi.repository import Atspi
    desk = Atspi.get_desktop(0)
    for i in range(desk.get_child_count()):
        app = desk.get_child_at_index(i)
        if not app: continue
        aname = (app.get_name() or "").strip()
        if "xwaylandvideobridge" in aname.lower(): continue
        pid = None
        try:
            p = app.get_process_id()
            if p and p > 0: pid = int(p)
        except Exception:
            pass
        for j in range(app.get_child_count()):
            win = app.get_child_at_index(j)
            if not win: continue
            title = (win.get_name() or "").strip()
            comp = win.get_component_iface()
            if not comp: continue
            ext = comp.get_extents(Atspi.CoordType.SCREEN)
            active = False
            try:
                st = win.get_state_set()
                if st and st.contains(Atspi.StateType.ACTIVE):
                    active = True
            except Exception:
                pass
            if ext.width > 2 and ext.height > 2 and (title or aname):
                out.append({
                    "handle": f"atspi:{i}:{j}",
                    "title": title or aname,
                    "app": aname,
                    "pid": pid,
                    "x": int(ext.x),
                    "y": int(ext.y),
                    "width": int(ext.width),
                    "height": int(ext.height),
                    "active": active,
                })
except Exception:
    pass
print(json.dumps(out))
"#;
    let raw = run_cmd("python3", &["-c", script])?;
    let wins: Vec<WindowInfo> = serde_json::from_str(raw.trim()).unwrap_or_default();
    if wins.is_empty() {
        return Err(Error::tool("no windows returned by AT-SPI2"));
    }
    Ok(wins)
}

fn list_windows_wlroots() -> Result<Vec<WindowInfo>> {
    if let Ok(raw) = run_cmd("hyprctl", &["clients", "-j"]) {
        if let Ok(arr) = serde_json::from_str::<Vec<Value>>(&raw) {
            let out = arr
                .into_iter()
                .filter_map(|v| {
                    let at = v["at"].as_array();
                    let size = v["size"].as_array();
                    let width = size
                        .and_then(|a| a.first())
                        .and_then(|n| n.as_u64())
                        .unwrap_or(0) as u32;
                    let height = size
                        .and_then(|a| a.get(1))
                        .and_then(|n| n.as_u64())
                        .unwrap_or(0) as u32;
                    if width <= 2 || height <= 2 {
                        return None;
                    }
                    Some(WindowInfo {
                        handle: v["address"].as_str().unwrap_or("").to_string(),
                        title: v["title"].as_str().unwrap_or("").to_string(),
                        app: v["class"].as_str().unwrap_or("").to_string(),
                        pid: v["pid"].as_u64().map(|p| p as u32).filter(|&p| p > 0),
                        x: at
                            .and_then(|a| a.first())
                            .and_then(|n| n.as_i64())
                            .unwrap_or(0) as i32,
                        y: at
                            .and_then(|a| a.get(1))
                            .and_then(|n| n.as_i64())
                            .unwrap_or(0) as i32,
                        width,
                        height,
                        active: v["focusHistoryID"].as_i64() == Some(0),
                    })
                })
                .collect();
            return Ok(out);
        }
    }
    let raw = run_cmd("swaymsg", &["-t", "get_tree"])?;
    let val: Value = serde_json::from_str(&raw)?;
    let mut out = Vec::new();
    fn walk_sway(node: &Value, out: &mut Vec<WindowInfo>) {
        if let Some(pid) = node["pid"].as_u64() {
            if node["name"].as_str().is_some() {
                let r = &node["rect"];
                let width = r["width"].as_u64().unwrap_or(0) as u32;
                let height = r["height"].as_u64().unwrap_or(0) as u32;
                if width > 2 && height > 2 {
                    out.push(WindowInfo {
                        handle: node["id"].as_i64().unwrap_or(0).to_string(),
                        title: node["name"].as_str().unwrap_or("").to_string(),
                        app: node["app_id"]
                            .as_str()
                            .or_else(|| node["window_properties"]["class"].as_str())
                            .unwrap_or("")
                            .to_string(),
                        pid: Some(pid as u32),
                        x: r["x"].as_i64().unwrap_or(0) as i32,
                        y: r["y"].as_i64().unwrap_or(0) as i32,
                        width,
                        height,
                        active: node["focused"].as_bool().unwrap_or(false),
                    });
                }
            }
        }
        for key in ["nodes", "floating_nodes"] {
            if let Some(arr) = node[key].as_array() {
                for child in arr {
                    walk_sway(child, out);
                }
            }
        }
    }
    walk_sway(&val, &mut out);
    Ok(out)
}

fn list_windows_gnome() -> Result<Vec<WindowInfo>> {
    let raw = run_cmd(
        "gdbus",
        &[
            "call",
            "--session",
            "--dest",
            "org.gnome.Shell",
            "--object-path",
            "/org/gnome/Shell/Extensions/Windows",
            "--method",
            "org.gnome.Shell.Extensions.Windows.List",
        ],
    )?;
    if let Some(start) = raw.find('[') {
        if let Some(end) = raw.rfind(']') {
            let slice = &raw[start..=end].replace("\\\"", "\"");
            if let Ok(arr) = serde_json::from_str::<Vec<Value>>(slice) {
                return Ok(arr
                    .into_iter()
                    .map(|v| WindowInfo {
                        handle: v["id"].to_string(),
                        title: v["title"].as_str().unwrap_or("").to_string(),
                        app: v["wm_class"].as_str().unwrap_or("").to_string(),
                        pid: v["pid"].as_u64().map(|p| p as u32),
                        x: v["x"].as_i64().unwrap_or(0) as i32,
                        y: v["y"].as_i64().unwrap_or(0) as i32,
                        width: v["width"].as_u64().unwrap_or(0) as u32,
                        height: v["height"].as_u64().unwrap_or(0) as u32,
                        active: v["focus"].as_bool().unwrap_or(false),
                    })
                    .collect());
            }
        }
    }
    Err(Error::tool(
        "GNOME window listing unavailable without Window Calls extension; falling back to AT-SPI2",
    ))
}

pub fn focus_window(backend: DisplayBackend, win: &WindowInfo) -> Result<()> {
    let id = &win.handle;
    match backend {
        DisplayBackend::LinuxWaylandKde => {
            if focus_window_kde(id).is_err() {
                run_cmd("kdotool", &["windowactivate", id]).map_err(|e| {
                    Error::tool(format!("could not focus `{id}` on KDE Wayland: {e}"))
                })?;
            }
            Ok(())
        }
        DisplayBackend::LinuxWaylandHyprland => run_cmd(
            "hyprctl",
            &["dispatch", "focuswindow", &format!("address:{id}")],
        )
        .map(|_| ())
        .map_err(|e| Error::tool(format!("could not focus `{id}` on Hyprland: {e}"))),
        DisplayBackend::LinuxWaylandSway => run_cmd("swaymsg", &[&format!("[con_id={id}] focus")])
            .map(|_| ())
            .map_err(|e| Error::tool(format!("could not focus `{id}` on Sway: {e}"))),
        DisplayBackend::LinuxWaylandGnome | DisplayBackend::LinuxWaylandOther => {
            let _ = run_cmd(
                "gdbus",
                &[
                    "call",
                    "--session",
                    "--dest",
                    "org.gnome.Shell",
                    "--object-path",
                    "/org/gnome/Shell/Extensions/Windows",
                    "--method",
                    "org.gnome.Shell.Extensions.Windows.Activate",
                    id,
                ],
            );
            let _ = run_cmd("wmctrl", &["-i", "-a", id]);
            Ok(())
        }
        DisplayBackend::LinuxX11 => {
            if run_cmd("xdotool", &["windowactivate", "--sync", id]).is_err()
                && run_cmd("wmctrl", &["-i", "-a", id]).is_err()
            {
                let _ = run_cmd("xdotool", &["windowraise", id]);
            }
            let _ = run_cmd("xdotool", &["windowfocus", "--sync", id]);
            Ok(())
        }
        _ => Err(Error::invalid("no Linux display available")),
    }
}

static KWIN_SCRIPT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static AI_DESKTOP_ID: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Collect `root_pid`, all descendant PIDs in `/proc`, and any user-owned PIDs
/// whose `/proc/<pid>/cmdline` contains `cmdline_needle` (e.g. `--user-data-dir=...`).
pub fn descendant_and_matching_pids(root_pid: u32, cmdline_needle: Option<&str>) -> Vec<u32> {
    let mut set = Vec::new();
    if root_pid > 0 {
        set.push(root_pid);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let my_uid = unsafe { libc::geteuid() };
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return set;
        };
        let mut pairs = Vec::new();
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            let proc_dir = entry.path();
            if let Ok(meta) = std::fs::metadata(&proc_dir) {
                if meta.uid() != my_uid {
                    continue;
                }
            }
            if let Ok(stat) = std::fs::read_to_string(proc_dir.join("stat")) {
                if let Some(rparen) = stat.rfind(')') {
                    let mut fields = stat[rparen + 1..].split_whitespace();
                    let _state = fields.next();
                    if let Some(ppid) = fields.next().and_then(|s| s.parse::<u32>().ok()) {
                        pairs.push((pid, ppid));
                    }
                }
            }
            if let Some(needle) = cmdline_needle.filter(|s| !s.is_empty()) {
                if let Ok(raw) = std::fs::read(proc_dir.join("cmdline")) {
                    let cmd_str = String::from_utf8_lossy(&raw);
                    if cmd_str.contains(needle) && !set.contains(&pid) {
                        set.push(pid);
                    }
                }
            }
        }
        let mut changed = true;
        while changed {
            changed = false;
            for &(pid, ppid) in &pairs {
                if pid > 0 && set.contains(&ppid) && !set.contains(&pid) {
                    set.push(pid);
                    changed = true;
                }
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cmdline_needle;
    }
    set
}

/// Pre-arm a short-lived KWin Scripting `windowAdded` listener right BEFORE
/// spawning a new GUI process on KDE Wayland so the window is moved to an empty
/// virtual desktop on frame 0 (before tiling scripts like Polonium can split the
/// user's active screen and before focus leaves the user's window).
pub fn arm_kde_pre_spawn_catcher() {
    if detect_linux_backend() != DisplayBackend::LinuxWaylandKde {
        return;
    }
    let seq = KWIN_SCRIPT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let plugin = format!("rune_catch_{}_{}", std::process::id(), seq);
    let preferred_id = {
        crate::panic::lock(&AI_DESKTOP_ID)
            .clone()
            .unwrap_or_default()
    };
    let pref_lit = serde_json::to_string(&preferred_id).unwrap_or_else(|_| "\"\"".into());
    let js = format!(
        r#"
var prefId = {pref_lit};
var userDesk = workspace.currentDesktop;
var prevActive = workspace.activeWindow;
var existing = {{}};
var initWins = workspace.windowList();
for (var i = 0; i < initWins.length; i++) {{
    existing[String(initWins[i].internalId)] = true;
}}
var desktops = workspace.desktops || [];
var chosen = null;
if (desktops.length > 1) {{
    if (prefId) {{
        for (var d = 0; d < desktops.length; d++) {{
            if (String(desktops[d].id) === prefId && desktops[d] !== userDesk) {{
                chosen = desktops[d];
                break;
            }}
        }}
    }}
    if (!chosen) {{
        for (var d = 0; d < desktops.length; d++) {{
            var desk = desktops[d];
            if (desk === userDesk) continue;
            var busy = false;
            for (var i = 0; i < initWins.length; i++) {{
                var w = initWins[i];
                if (w.desktopWindow || w.dock || w.onAllDesktops) continue;
                var wds = w.desktops || [];
                for (var j = 0; j < wds.length; j++) {{
                    if (wds[j] === desk) {{ busy = true; break; }}
                }}
                if (busy) break;
            }}
            if (!busy) {{ chosen = desk; break; }}
        }}
    }}
}}
if (chosen) {{
    var handled = false;
    workspace.windowAdded.connect(function(w) {{
        if (handled || !w || w.desktopWindow || w.dock || w.specialWindow) return;
        var wid = String(w.internalId);
        if (existing[wid]) return;
        handled = true;
        w.desktops = [chosen];
        if (typeof w.setMaximize === "function") {{
            w.setMaximize(true, true);
        }}
        if (prevActive && workspace.currentDesktop === userDesk) {{
            workspace.activeWindow = prevActive;
        }}
    }});
}}
"#
    );
    let py = r#"
import sys, os, tempfile, time, dbus
js_code = sys.stdin.read()
plugin = sys.argv[1]
bus = dbus.SessionBus()
fd, path = tempfile.mkstemp(prefix="rune-catch-", suffix=".js")
os.write(fd, js_code.encode("utf-8"))
os.close(fd)
try:
    kwin = bus.get_object("org.kde.KWin", "/Scripting")
    sc = dbus.Interface(kwin, "org.kde.kwin.Scripting")
    sid = sc.loadScript(path, plugin, signature="ss")
    sobj = bus.get_object("org.kde.KWin", "/Scripting/Script" + str(sid))
    dbus.Interface(sobj, "org.kde.kwin.Script").run()
finally:
    try:
        os.unlink(path)
    except Exception:
        pass
"#;
    // Load synchronously in ~15ms so the KWin hook is guaranteed active BEFORE `spawn()`,
    // then unload in a detached background thread after 8 seconds.
    if run_cmd_with_stdin("python3", &["-c", py, &plugin], &js).is_ok() {
        let unload_plugin = plugin;
        let _ = std::thread::Builder::new()
            .name("cu-kwin-unload".into())
            .spawn(move || {
                std::thread::sleep(Duration::from_secs(8));
                let un_py = "import sys, dbus; dbus.Interface(dbus.SessionBus().get_object('org.kde.KWin', '/Scripting'), 'org.kde.kwin.Scripting').unloadScript(sys.argv[1])";
                let _ = run_cmd("python3", &["-c", un_py, &unload_plugin]);
            });
    }
}

pub fn restore_active_window_linux(backend: DisplayBackend, prev_handle: Option<&str>) {
    let Some(prev) = prev_handle.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    match backend {
        DisplayBackend::LinuxX11 => {
            let _ = run_cmd("xdotool", &["windowactivate", prev]);
        }
        DisplayBackend::LinuxWaylandSway => {
            let _ = run_cmd("swaymsg", &[&format!("[con_id={prev}] focus")]);
        }
        DisplayBackend::LinuxWaylandHyprland => {
            let _ = run_cmd(
                "hyprctl",
                &["dispatch", "focuswindow", &format!("address:{prev}")],
            );
        }
        DisplayBackend::LinuxWaylandKde => {
            kde_restore_desktop_and_window(None, Some(prev));
        }
        _ => {}
    }
}

fn window_looks_like_browser(handle: &str) -> bool {
    find_matching_window(Some(handle)).is_some_and(|w| {
        let a = w.app.to_ascii_lowercase();
        let t = w.title.to_ascii_lowercase();
        a.contains("chrome")
            || a.contains("chromium")
            || a.contains("brave")
            || a.contains("edge")
            || a.contains("vivaldi")
            || t.contains("chrome")
            || t.contains("chromium")
    })
}

/// Silently move a window onto an empty virtual desktop (and maximize it there)
/// WITHOUT switching the user's currently displayed virtual desktop, while
/// restoring focus to `prev_active` if startup stole it.
pub fn move_window_to_empty_desktop_silent(
    backend: DisplayBackend,
    handle: &str,
    prev_active: Option<&str>,
) -> Option<String> {
    let target = handle.trim();
    if target.is_empty() {
        restore_active_window_linux(backend, prev_active);
        return None;
    }
    let placed = match backend {
        DisplayBackend::LinuxWaylandKde => move_window_to_empty_desktop_kde(target, prev_active),
        DisplayBackend::LinuxX11 => move_window_to_empty_desktop_x11(target, prev_active),
        DisplayBackend::LinuxWaylandSway => move_window_to_empty_desktop_sway(target, prev_active),
        DisplayBackend::LinuxWaylandHyprland => {
            move_window_to_empty_desktop_hyprland(target, prev_active)
        }
        _ => None,
    };
    if placed.is_none() {
        restore_active_window_linux(backend, prev_active);
    }
    placed
}

fn move_window_to_empty_desktop_sway(handle: &str, prev_active: Option<&str>) -> Option<String> {
    // On Sway, browser windows use CDP `Page.captureScreenshot` (independent of
    // active output), so moving them to workspace 9 keeps the user's tiling layout
    // untouched. For native apps on single-workspace headless Sway, only move if
    // multiple workspaces already exist so `grim` region capture still sees them.
    let ws_raw = run_cmd("swaymsg", &["-t", "get_workspaces"]).ok()?;
    let ws_arr: Vec<Value> = serde_json::from_str(&ws_raw).ok()?;
    let multi_ws = ws_arr.len() > 1;
    if !window_looks_like_browser(handle) && !multi_ws {
        restore_active_window_linux(DisplayBackend::LinuxWaylandSway, prev_active);
        return None;
    }
    let active_name = ws_arr
        .iter()
        .find(|w| w["focused"].as_bool() == Some(true))
        .and_then(|w| w["name"].as_str())
        .unwrap_or("1");
    let target_ws = if active_name == "9" { "8" } else { "9" };
    run_cmd(
        "swaymsg",
        &[&format!(
            "[con_id={handle}] move container to workspace number {target_ws}"
        )],
    )
    .ok()?;
    restore_active_window_linux(DisplayBackend::LinuxWaylandSway, prev_active);
    super::invalidate_window_cache();
    Some(format!("Workspace {target_ws}"))
}

fn move_window_to_empty_desktop_hyprland(
    handle: &str,
    prev_active: Option<&str>,
) -> Option<String> {
    if !window_looks_like_browser(handle) {
        restore_active_window_linux(DisplayBackend::LinuxWaylandHyprland, prev_active);
        return None;
    }
    run_cmd(
        "hyprctl",
        &[
            "dispatch",
            "movetoworkspacesilent",
            &format!("9,address:{handle}"),
        ],
    )
    .ok()?;
    restore_active_window_linux(DisplayBackend::LinuxWaylandHyprland, prev_active);
    super::invalidate_window_cache();
    Some("Workspace 9".into())
}

fn move_window_to_empty_desktop_x11(handle: &str, prev_active: Option<&str>) -> Option<String> {
    // Non-composited X11 WMs (such as Openbox) unmap windows on inactive desktops,
    // which prevents `import -window` from reading native window pixels; CDP browsers
    // render independently via Blink, so browsers always move to an empty desktop,
    // while native X11 windows keep focus on `prev_active` and lower behind it.
    if !window_looks_like_browser(handle) {
        restore_active_window_linux(DisplayBackend::LinuxX11, prev_active);
        return None;
    }
    if let Ok(desktops_raw) = run_cmd("wmctrl", &["-d"]) {
        let mut active_idx: Option<usize> = None;
        let mut all_desktops: Vec<(usize, String)> = Vec::new();
        for line in desktops_raw.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 2 {
                continue;
            }
            let Ok(idx) = parts[0].parse::<usize>() else {
                continue;
            };
            let is_active = parts[1] == "*";
            let name = parts
                .last()
                .copied()
                .filter(|s| !s.is_empty() && *s != "N/A")
                .map(String::from)
                .unwrap_or_else(|| format!("Desktop {}", idx + 1));
            if is_active {
                active_idx = Some(idx);
            }
            all_desktops.push((idx, name));
        }
        if all_desktops.len() >= 2 {
            let occupied_raw = run_cmd("wmctrl", &["-l"]).unwrap_or_default();
            let mut occupied = std::collections::BTreeSet::new();
            for line in occupied_raw.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2 && parts[0] != handle {
                    if let Ok(d) = parts[1].parse::<i32>() {
                        if d >= 0 {
                            occupied.insert(d as usize);
                        }
                    }
                }
            }
            if let Some(chosen) = all_desktops
                .iter()
                .find(|(idx, _)| Some(*idx) != active_idx && !occupied.contains(idx))
            {
                let idx_str = chosen.0.to_string();
                if run_cmd("wmctrl", &["-i", "-r", handle, "-t", &idx_str]).is_ok() {
                    let _ = run_cmd(
                        "wmctrl",
                        &[
                            "-i",
                            "-r",
                            handle,
                            "-b",
                            "add,maximized_vert,maximized_horz",
                        ],
                    );
                    restore_active_window_linux(DisplayBackend::LinuxX11, prev_active);
                    super::invalidate_window_cache();
                    return Some(chosen.1.clone());
                }
            }
        }
    }
    // Fallback via xdotool when `wmctrl` is not installed
    if let (Ok(num_s), Ok(cur_s)) = (
        run_cmd("xdotool", &["get_num_desktops"]),
        run_cmd("xdotool", &["get_desktop"]),
    ) {
        let total = num_s.trim().parse::<usize>().unwrap_or(1);
        let cur = cur_s.trim().parse::<usize>().unwrap_or(0);
        if total >= 2 {
            let target_idx = if cur == total - 1 { 0 } else { total - 1 };
            let idx_str = target_idx.to_string();
            if run_cmd("xdotool", &["set_desktop_for_window", handle, &idx_str]).is_ok() {
                restore_active_window_linux(DisplayBackend::LinuxX11, prev_active);
                super::invalidate_window_cache();
                return Some(format!("Desktop {}", target_idx + 1));
            }
        }
    }
    restore_active_window_linux(DisplayBackend::LinuxX11, prev_active);
    None
}

fn move_window_to_empty_desktop_kde(handle: &str, prev_active: Option<&str>) -> Option<String> {
    let seq = KWIN_SCRIPT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let svc = format!("org.rune.KWinPlace_{}_{}", std::process::id(), seq);
    let preferred_id = {
        crate::panic::lock(&AI_DESKTOP_ID)
            .clone()
            .unwrap_or_default()
    };
    let target_lit = serde_json::to_string(handle).ok()?;
    let pref_lit = serde_json::to_string(&preferred_id).ok()?;
    let prev_lit = serde_json::to_string(prev_active.unwrap_or("")).ok()?;
    let js = format!(
        r#"
var target = {target_lit};
var prefId = {pref_lit};
var prevId = {prev_lit};
var wins = workspace.windowList();
var desktops = workspace.desktops || [];
var cur = workspace.currentDesktop;
var targetWin = null;
var prevWin = null;
for (var i = 0; i < wins.length; i++) {{
    var wid = String(wins[i].internalId);
    if (wid === target) targetWin = wins[i];
    if (prevId && wid === prevId) prevWin = wins[i];
}}
var out = {{ ok: false }};
if (targetWin && desktops.length > 1) {{
    var chosen = null;
    if (prefId) {{
        for (var d = 0; d < desktops.length; d++) {{
            if (String(desktops[d].id) === prefId && desktops[d] !== cur) {{
                chosen = desktops[d];
                break;
            }}
        }}
    }}
    if (!chosen) {{
        for (var d = 0; d < desktops.length; d++) {{
            var desk = desktops[d];
            if (desk === cur) continue;
            var busy = false;
            for (var i = 0; i < wins.length; i++) {{
                var w = wins[i];
                if (w === targetWin || w.desktopWindow || w.dock || w.onAllDesktops) continue;
                var wds = w.desktops || [];
                for (var j = 0; j < wds.length; j++) {{
                    if (wds[j] === desk) {{ busy = true; break; }}
                }}
                if (busy) break;
            }}
            if (!busy) {{
                chosen = desk;
                break;
            }}
        }}
    }}
    if (chosen) {{
        targetWin.desktops = [chosen];
        if (typeof targetWin.setMaximize === "function") {{
            targetWin.setMaximize(true, true);
        }}
        if (prevWin && prevWin !== targetWin) {{
            workspace.activeWindow = prevWin;
        }}
        out = {{
            ok: true,
            id: String(chosen.id || ""),
            name: String(chosen.name || ("Desktop " + (desktops.indexOf(chosen) + 1)))
        }};
    }}
}} else if (prevWin && prevWin !== targetWin) {{
    workspace.activeWindow = prevWin;
}}
callDBus("{svc}", "/Receiver", "org.rune.KWinPlace", "Report", JSON.stringify(out));
"#
    );
    let py = r#"
import sys, os, tempfile
import dbus, dbus.service, dbus.mainloop.glib
from gi.repository import GLib

js_code = sys.stdin.read()
svc = sys.argv[1]
dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
result = []
loop = GLib.MainLoop()

class Receiver(dbus.service.Object):
    @dbus.service.method("org.rune.KWinPlace", in_signature="s", out_signature="")
    def Report(self, payload):
        result.append(payload)
        loop.quit()

bus_name = dbus.service.BusName(svc, bus=bus)
recv = Receiver(bus, "/Receiver")

fd, path = tempfile.mkstemp(prefix="rune-place-", suffix=".js")
os.write(fd, js_code.encode("utf-8"))
os.close(fd)
try:
    kwin = bus.get_object("org.kde.KWin", "/Scripting")
    scripting = dbus.Interface(kwin, "org.kde.kwin.Scripting")
    plugin = "rune_place_" + str(os.getpid()) + "_" + svc.rsplit("_", 1)[-1]
    sid = scripting.loadScript(path, plugin, signature="ss")
    sobj = bus.get_object("org.kde.KWin", "/Scripting/Script" + str(sid))
    dbus.Interface(sobj, "org.kde.kwin.Script").run()
    GLib.timeout_add(1500, lambda: (loop.quit(), False)[1])
    loop.run()
    try:
        scripting.unloadScript(plugin)
    except Exception:
        pass
finally:
    try:
        os.unlink(path)
    except Exception:
        pass
print(result[0] if result else "{}")
"#;
    let raw = run_cmd_with_stdin("python3", &["-c", py, &svc], &js).ok()?;
    let val: Value = serde_json::from_str(raw.trim()).ok()?;
    if val["ok"].as_bool().unwrap_or(false) {
        if let Some(id) = val["id"].as_str().filter(|s| !s.is_empty()) {
            *crate::panic::lock(&AI_DESKTOP_ID) = Some(id.to_string());
        }
        super::invalidate_window_cache();
        return val["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from);
    }
    None
}

fn focus_window_kde(handle: &str) -> Result<()> {
    let target = handle.trim();
    let seq = KWIN_SCRIPT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let svc = format!("org.rune.KWinFocus_{}_{}", std::process::id(), seq);
    let js = format!(
        r#"
var target = {target_literal};
var lower = target.toLowerCase();
var wins = workspace.windowList();
var done = "not found";
for (var i = 0; i < wins.length; i++) {{
    var w = wins[i];
    var id = String(w.internalId);
    var cap = String(w.caption || "");
    if (id === target || cap.toLowerCase().indexOf(lower) >= 0) {{
        if (typeof w.minimized !== "undefined") w.minimized = false;
        if (!w.onAllDesktops && w.desktops && w.desktops.length > 0 && w.desktops.indexOf(workspace.currentDesktop) === -1) {{
            workspace.currentDesktop = w.desktops[0];
        }}
        workspace.activeWindow = w;
        done = (workspace.activeWindow && String(workspace.activeWindow.internalId) === id) ? "focused" : "raised only";
        break;
    }}
}}
callDBus("{svc}", "/Receiver", "org.rune.KWinFocus", "Report", done);
"#,
        target_literal = serde_json::to_string(target).unwrap_or_else(|_| "\"\"".into()),
        svc = svc
    );
    let py = r#"
import sys, os, tempfile
import dbus, dbus.service, dbus.mainloop.glib
from gi.repository import GLib

js_code = sys.stdin.read()
svc = sys.argv[1]
dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
result = []
loop = GLib.MainLoop()

class Receiver(dbus.service.Object):
    @dbus.service.method("org.rune.KWinFocus", in_signature="s", out_signature="")
    def Report(self, payload):
        result.append(payload)
        loop.quit()

bus_name = dbus.service.BusName(svc, bus=bus)
recv = Receiver(bus, "/Receiver")

fd, path = tempfile.mkstemp(prefix="rune-focus-", suffix=".js")
os.write(fd, js_code.encode("utf-8"))
os.close(fd)
try:
    kwin = bus.get_object("org.kde.KWin", "/Scripting")
    scripting = dbus.Interface(kwin, "org.kde.kwin.Scripting")
    plugin = "rune_focus_" + str(os.getpid()) + "_" + svc.rsplit("_", 1)[-1]
    sid = scripting.loadScript(path, plugin, signature="ss")
    sobj = bus.get_object("org.kde.KWin", "/Scripting/Script" + str(sid))
    dbus.Interface(sobj, "org.kde.kwin.Script").run()
    GLib.timeout_add(1500, lambda: (loop.quit(), False)[1])
    loop.run()
    try:
        scripting.unloadScript(plugin)
    except Exception:
        pass
finally:
    try:
        os.unlink(path)
    except Exception:
        pass
print(result[0] if result else "not found")
"#;
    let verdict = run_cmd_with_stdin("python3", &["-c", py, &svc], &js);
    match verdict?.trim() {
        "focused" | "raised only" => Ok(()),
        other if other.contains("not found") => Err(Error::NotFound(format!(
            "KWin has no window matching `{handle}`"
        ))),
        other => Err(Error::tool(format!(
            "KWin focus returned an unexpected verdict: {other}"
        ))),
    }
}

fn atspi_window_filter_terms(handle: Option<&str>) -> (Vec<String>, Option<u32>) {
    let mut terms = Vec::new();
    let mut pid = None;
    if let Some(h) = handle.map(str::trim).filter(|s| !s.is_empty()) {
        terms.push(h.to_ascii_lowercase());
        if let Some(win) = find_matching_window(Some(h)) {
            pid = win.pid;
            if !win.title.trim().is_empty() {
                terms.push(win.title.to_ascii_lowercase());
            }
            if !win.app.trim().is_empty() {
                terms.push(win.app.to_ascii_lowercase());
            }
        }
    }
    (terms, pid)
}

pub fn inspect_tree(handle: Option<&str>) -> Result<Vec<UiElement>> {
    let (filter_terms, pid) = atspi_window_filter_terms(handle);
    let filter_json = serde_json::to_string(&filter_terms).unwrap_or_else(|_| "[]".into());
    let pid_str = pid.map(|p| p.to_string()).unwrap_or_default();
    let script = r#"
import sys, json

targets = [t for t in json.loads(sys.argv[1]) if t]
target_pid = int(sys.argv[2]) if sys.argv[2] else None

def matches(wname, aname, app_pid):
    if target_pid and app_pid and int(app_pid) == target_pid:
        return True
    if not targets:
        return True
    wl = (wname or "").lower()
    al = (aname or "").lower()
    return any(t in wl or t in al or (wl and wl in t) or (al and al in t) for t in targets)

try:
    import gi
    gi.require_version('Atspi', '2.0')
    from gi.repository import Atspi
    desk = Atspi.get_desktop(0)
    out = []
    roles_keep = {
        "push button", "toggle button", "check box", "radio button",
        "text", "entry", "password text", "link", "menu item", "menu",
        "tab", "page tab", "combo box", "list item", "tree item",
        "spin button", "slider", "tool bar", "heading", "label", "document web"
    }
    def walk_gi(node, depth):
        if depth > 11 or len(out) >= 160 or node is None:
            return
        try:
            name = (node.get_name() or "").strip()
            role = (node.get_role_name() or "").strip()
            comp = node.get_component_iface()
            actions = []
            try:
                act = node.get_action_iface()
                if act is not None:
                    for k in range(Atspi.Action.get_n_actions(act)):
                        an = (Atspi.Action.get_action_name(act, k) or "").strip()
                        if an:
                            actions.append(an)
            except Exception:
                pass
            editable = False
            try:
                editable = node.get_editable_text_iface() is not None
            except Exception:
                pass
            val = None
            if editable or role in ("text", "entry", "spin button", "combo box", "editbar", "label"):
                try:
                    ti = node.get_text_iface()
                    if ti is not None:
                        cnt = Atspi.Text.get_character_count(ti)
                        if cnt > 0:
                            val = Atspi.Text.get_text(ti, 0, min(cnt, 120))
                except Exception:
                    pass
            if comp is not None:
                ext = comp.get_extents(Atspi.CoordType.SCREEN)
                valid_coords = -10000 <= ext.x <= 100000 and -10000 <= ext.y <= 100000
                has_identity = bool(name) or editable or bool(val)
                if (valid_coords and ext.width > 0 and ext.height > 0 and has_identity) or (actions and has_identity):
                    out.append({
                        "role": role,
                        "name": name,
                        "x": int(ext.x),
                        "y": int(ext.y),
                        "width": int(max(ext.width, 0)),
                        "height": int(max(ext.height, 0)),
                        "actions": actions,
                        "editable": editable,
                        "value": val,
                    })
        except Exception:
            pass
        try:
            count = node.get_child_count()
            for idx in range(min(count, 120)):
                if len(out) >= 160:
                    break
                walk_gi(node.get_child_at_index(idx), depth + 1)
        except Exception:
            pass

    for i in range(desk.get_child_count()):
        if len(out) >= 160:
            break
        app = desk.get_child_at_index(i)
        if not app:
            continue
        aname = app.get_name() or ""
        app_pid = None
        try:
            app_pid = app.get_process_id()
        except Exception:
            pass
        for j in range(app.get_child_count()):
            if len(out) >= 160:
                break
            win = app.get_child_at_index(j)
            if not win:
                continue
            wname = win.get_name() or ""
            if matches(wname, aname, app_pid):
                walk_gi(win, 0)
    print(json.dumps(out))
except Exception:
    print("[]")
"#;
    let raw = run_cmd("python3", &["-c", script, &filter_json, &pid_str])?;
    Ok(serde_json::from_str(raw.trim()).unwrap_or_default())
}

/// Invoke an accessibility action (`click`, `press`, `activate`, `toggle`) in
/// the background via AT-SPI2 without moving the user's cursor or raising the
/// window.
pub fn a11y_click(handle: &str, target_element: &str) -> Result<A11yActionResult> {
    let (filter_terms, pid) = atspi_window_filter_terms(Some(handle));
    let filter_json = serde_json::to_string(&filter_terms).unwrap_or_else(|_| "[]".into());
    let pid_str = pid.map(|p| p.to_string()).unwrap_or_default();
    let script = r#"
import sys, json

targets = [t for t in json.loads(sys.argv[1]) if t]
target_pid = int(sys.argv[2]) if sys.argv[2] else None
wanted = sys.argv[3].strip().lower()

def matches_win(wname, aname, app_pid):
    if target_pid and app_pid and int(app_pid) == target_pid:
        return True
    if not targets:
        return True
    wl = (wname or "").lower()
    al = (aname or "").lower()
    return any(t in wl or t in al or (wl and wl in t) or (al and al in t) for t in targets)

try:
    import gi
    gi.require_version('Atspi', '2.0')
    from gi.repository import Atspi
    desk = Atspi.get_desktop(0)
    candidates = []

    def walk(node, depth):
        if depth > 12 or len(candidates) >= 200 or node is None:
            return
        try:
            name = (node.get_name() or "").strip()
            role = (node.get_role_name() or "").strip()
            nl = name.lower()
            if name and (nl == wanted or wanted in nl):
                exact = (nl == wanted)
                act = node.get_action_iface()
                actions = []
                if act is not None:
                    for k in range(Atspi.Action.get_n_actions(act)):
                        actions.append((k, (Atspi.Action.get_action_name(act, k) or "").strip()))
                comp = node.get_component_iface()
                ext = comp.get_extents(Atspi.CoordType.SCREEN) if comp else None
                invokable = any(an.lower() in ("click", "press", "activate", "toggle", "jump") for _, an in actions)
                candidates.append((exact, invokable, len(actions) > 0, node, role, name, actions, ext))
        except Exception:
            pass
        try:
            for idx in range(min(node.get_child_count(), 120)):
                walk(node.get_child_at_index(idx), depth + 1)
        except Exception:
            pass

    for i in range(desk.get_child_count()):
        app = desk.get_child_at_index(i)
        if not app: continue
        aname = app.get_name() or ""
        app_pid = None
        try: app_pid = app.get_process_id()
        except Exception: pass
        for j in range(app.get_child_count()):
            win = app.get_child_at_index(j)
            if not win: continue
            if matches_win(win.get_name() or "", aname, app_pid):
                walk(win, 0)

    if not candidates:
        print(json.dumps({"status": "not_found"}))
        sys.exit(0)

    # Sort: exact match + invokable action + has any action first
    candidates.sort(key=lambda item: (item[0], item[1], item[2]), reverse=True)
    exact, invokable, has_act, node, role, name, actions, ext = candidates[0]
    el_info = {
        "role": role,
        "name": name,
        "x": int(ext.x) if ext else 0,
        "y": int(ext.y) if ext else 0,
        "width": int(max(ext.width, 0)) if ext else 0,
        "height": int(max(ext.height, 0)) if ext else 0,
        "actions": [a[1] for a in actions if a[1]],
        "editable": False,
    }
    if actions:
        act = node.get_action_iface()
        chosen = None
        for idx, an in actions:
            if an.lower() in ("click", "press", "activate", "toggle", "select", "jump", "open", "push", "check"):
                chosen = (idx, an)
                break
        if chosen is None:
            for idx, an in actions:
                if an.lower() not in ("setfocus", "focus", "showmenu"):
                    chosen = (idx, an)
                    break
        if chosen is not None:
            chosen_idx, chosen_name = chosen
            ok = bool(Atspi.Action.do_action(act, chosen_idx))
            if ok:
                print(json.dumps({"status": "confirmed", "action": chosen_name or "do_action", "element": el_info}))
                sys.exit(0)
    print(json.dumps({"status": "fallback", "reason": "element has no invokable click/press AT-SPI action", "element": el_info}))
except Exception as e:
    print(json.dumps({"status": "error", "reason": str(e)}))
"#;
    let raw = run_cmd(
        "python3",
        &["-c", script, &filter_json, &pid_str, target_element],
    )?;
    let val: Value = serde_json::from_str(raw.trim()).unwrap_or_default();
    match val["status"].as_str().unwrap_or("") {
        "confirmed" => {
            let element: UiElement = serde_json::from_value(val["element"].clone())
                .map_err(|e| Error::tool(format!("invalid AT-SPI element payload: {e}")))?;
            let action = val["action"].as_str().unwrap_or("click").to_string();
            Ok(A11yActionResult::Confirmed {
                element,
                action,
                verified: true,
            })
        }
        "fallback" => {
            let element: Option<UiElement> = serde_json::from_value(val["element"].clone()).ok();
            let reason = val["reason"]
                .as_str()
                .unwrap_or("AT-SPI action unavailable")
                .to_string();
            Ok(A11yActionResult::FallbackNeeded { element, reason })
        }
        _ => Ok(A11yActionResult::FallbackNeeded {
            element: None,
            reason: format!("element `{target_element}` not found in AT-SPI tree"),
        }),
    }
}

/// Set text on an editable accessibility node in the background via AT-SPI2
/// `EditableText.set_text_contents` and verify by reading back `Text.get_text`.
pub fn a11y_set_text(handle: &str, target_element: &str, text: &str) -> Result<A11yActionResult> {
    let (filter_terms, pid) = atspi_window_filter_terms(Some(handle));
    let filter_json = serde_json::to_string(&filter_terms).unwrap_or_else(|_| "[]".into());
    let pid_str = pid.map(|p| p.to_string()).unwrap_or_default();
    let script = r#"
import sys, json

targets = [t for t in json.loads(sys.argv[1]) if t]
target_pid = int(sys.argv[2]) if sys.argv[2] else None
wanted = sys.argv[3].strip().lower()
new_text = sys.argv[4]

def matches_win(wname, aname, app_pid):
    if target_pid and app_pid and int(app_pid) == target_pid:
        return True
    if not targets:
        return True
    wl = (wname or "").lower()
    al = (aname or "").lower()
    return any(t in wl or t in al or (wl and wl in t) or (al and al in t) for t in targets)

try:
    import gi
    gi.require_version('Atspi', '2.0')
    from gi.repository import Atspi
    desk = Atspi.get_desktop(0)
    candidates = []

    def walk(node, depth):
        if depth > 12 or len(candidates) >= 150 or node is None:
            return
        try:
            name = (node.get_name() or "").strip()
            role = (node.get_role_name() or "").strip()
            ed = node.get_editable_text_iface()
            nl = name.lower()
            rl = role.lower()
            if ed is not None and (not wanted or nl == wanted or wanted in nl or wanted in rl):
                exact = (nl == wanted)
                comp = node.get_component_iface()
                ext = comp.get_extents(Atspi.CoordType.SCREEN) if comp else None
                candidates.append((exact, node, ed, role, name, ext))
        except Exception:
            pass
        try:
            for idx in range(min(node.get_child_count(), 120)):
                walk(node.get_child_at_index(idx), depth + 1)
        except Exception:
            pass

    for i in range(desk.get_child_count()):
        app = desk.get_child_at_index(i)
        if not app: continue
        aname = app.get_name() or ""
        app_pid = None
        try: app_pid = app.get_process_id()
        except Exception: pass
        for j in range(app.get_child_count()):
            win = app.get_child_at_index(j)
            if not win: continue
            if matches_win(win.get_name() or "", aname, app_pid):
                walk(win, 0)

    if not candidates:
        print(json.dumps({"status": "not_found"}))
        sys.exit(0)

    candidates.sort(key=lambda item: item[0], reverse=True)
    exact, node, ed, role, name, ext = candidates[0]
    ok = bool(Atspi.EditableText.set_text_contents(ed, new_text))
    readback = None
    try:
        ti = node.get_text_iface()
        if ti is not None:
            cnt = Atspi.Text.get_character_count(ti)
            readback = Atspi.Text.get_text(ti, 0, cnt) if cnt > 0 else ""
    except Exception:
        pass
    el_info = {
        "role": role,
        "name": name,
        "x": int(ext.x) if ext else 0,
        "y": int(ext.y) if ext else 0,
        "width": int(max(ext.width, 0)) if ext else 0,
        "height": int(max(ext.height, 0)) if ext else 0,
        "actions": ["set_text_contents"],
        "editable": True,
        "value": readback,
    }
    if ok:
        print(json.dumps({"status": "confirmed", "verified": readback == new_text, "element": el_info}))
    else:
        print(json.dumps({"status": "fallback", "reason": "AT-SPI set_text_contents returned false", "element": el_info}))
except Exception as e:
    print(json.dumps({"status": "error", "reason": str(e)}))
"#;
    let raw = run_cmd(
        "python3",
        &["-c", script, &filter_json, &pid_str, target_element, text],
    )?;
    let val: Value = serde_json::from_str(raw.trim()).unwrap_or_default();
    match val["status"].as_str().unwrap_or("") {
        "confirmed" => {
            let element: UiElement = serde_json::from_value(val["element"].clone())
                .map_err(|e| Error::tool(format!("invalid AT-SPI element payload: {e}")))?;
            let verified = val["verified"].as_bool().unwrap_or(false);
            Ok(A11yActionResult::Confirmed {
                element,
                action: "set_text_contents".into(),
                verified,
            })
        }
        "fallback" => {
            let element: Option<UiElement> = serde_json::from_value(val["element"].clone()).ok();
            let reason = val["reason"]
                .as_str()
                .unwrap_or("AT-SPI editable text unavailable")
                .to_string();
            Ok(A11yActionResult::FallbackNeeded { element, reason })
        }
        _ => Ok(A11yActionResult::FallbackNeeded {
            element: None,
            reason: format!("editable element `{target_element}` not found in AT-SPI tree"),
        }),
    }
}

/// Capture screenshot via standard cross-distro `org.freedesktop.portal.Screenshot`
/// (`interactive: false`) without stealing focus.
fn capture_portal_screenshot(out_path: &Path) -> Result<(u32, u32)> {
    let out_str = out_path
        .to_str()
        .ok_or_else(|| Error::invalid("screenshot path must be UTF-8"))?;
    let py = r#"
import sys, os, shutil, urllib.parse
import dbus, dbus.mainloop.glib
from gi.repository import GLib

out_path = sys.argv[1]
dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
loop = GLib.MainLoop()
res = {}

def on_resp(code, results):
    res["code"] = int(code)
    res["results"] = dict(results)
    loop.quit()

import time as _time
token = f"rune_shot_{os.getpid()}_{_time.time_ns() % 1000000000}"
sender = bus.get_unique_name().lstrip(":").replace(".", "_")
req_path = f"/org/freedesktop/portal/desktop/request/{sender}/{token}"
bus.add_signal_receiver(on_resp, signal_name="Response", dbus_interface="org.freedesktop.portal.Request", path=req_path)

portal = dbus.Interface(bus.get_object("org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop"), "org.freedesktop.portal.Screenshot")
portal.Screenshot("", {"handle_token": token, "modal": dbus.Boolean(False), "interactive": dbus.Boolean(False)})
GLib.timeout_add(3000, lambda: (loop.quit(), False)[1])
loop.run()

if res.get("code") == 0 and "results" in res and "uri" in res["results"]:
    src = urllib.parse.unquote(urllib.parse.urlparse(str(res["results"]["uri"])).path)
    if os.path.exists(src):
        shutil.move(src, out_path)
        print("OK")
        sys.exit(0)
sys.exit(1)
"#;
    run_cmd("python3", &["-c", py, out_str])?;
    png_dimensions(out_path)
        .filter(|&(w, h)| w > 0 && h > 0)
        .ok_or_else(|| Error::tool("XDG Desktop Portal Screenshot returned empty PNG"))
}

fn kde_current_desktop_id() -> Option<String> {
    let py = r#"
import dbus
bus = dbus.SessionBus()
p = dbus.Interface(bus.get_object("org.kde.KWin", "/VirtualDesktopManager"), "org.freedesktop.DBus.Properties")
print(str(p.Get("org.kde.KWin.VirtualDesktopManager", "current")))
"#;
    run_cmd("python3", &["-c", py])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn kde_restore_desktop_and_window(desktop_id: Option<&str>, prev_handle: Option<&str>) {
    let desk_lit =
        serde_json::to_string(desktop_id.unwrap_or("")).unwrap_or_else(|_| "\"\"".into());
    let win_lit =
        serde_json::to_string(prev_handle.unwrap_or("")).unwrap_or_else(|_| "\"\"".into());
    let seq = KWIN_SCRIPT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let svc = format!("org.rune.KWinRest_{}_{}", std::process::id(), seq);
    let js = format!(
        r#"
var deskId = {desk_lit};
var winId = {win_lit};
var desktops = workspace.desktops || [];
if (deskId) {{
    for (var d = 0; d < desktops.length; d++) {{
        if (String(desktops[d].id) === deskId) {{
            workspace.currentDesktop = desktops[d];
            break;
        }}
    }}
}}
if (winId) {{
    var wins = workspace.windowList();
    for (var i = 0; i < wins.length; i++) {{
        if (String(wins[i].internalId) === winId) {{
            workspace.activeWindow = wins[i];
            break;
        }}
    }}
}}
callDBus("{svc}", "/Receiver", "org.rune.KWinRest", "Report", "ok");
"#
    );
    let py = r#"
import sys, os, tempfile
import dbus, dbus.service, dbus.mainloop.glib
from gi.repository import GLib

js_code = sys.stdin.read()
svc = sys.argv[1]
dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
loop = GLib.MainLoop()

class Receiver(dbus.service.Object):
    @dbus.service.method("org.rune.KWinRest", in_signature="s", out_signature="")
    def Report(self, payload):
        loop.quit()

bus_name = dbus.service.BusName(svc, bus=bus)
recv = Receiver(bus, "/Receiver")

fd, path = tempfile.mkstemp(prefix="rune-rest-", suffix=".js")
os.write(fd, js_code.encode("utf-8"))
os.close(fd)
try:
    kwin = bus.get_object("org.kde.KWin", "/Scripting")
    scripting = dbus.Interface(kwin, "org.kde.kwin.Scripting")
    plugin = "rune_rest_" + str(os.getpid()) + "_" + svc.rsplit("_", 1)[-1]
    sid = scripting.loadScript(path, plugin, signature="ss")
    sobj = bus.get_object("org.kde.KWin", "/Scripting/Script" + str(sid))
    dbus.Interface(sobj, "org.kde.kwin.Script").run()
    GLib.timeout_add(1000, lambda: (loop.quit(), False)[1])
    loop.run()
    try:
        scripting.unloadScript(plugin)
    except Exception:
        pass
finally:
    try:
        os.unlink(path)
    except Exception:
        pass
"#;
    let _ = run_cmd_with_stdin("python3", &["-c", py, &svc], &js);
    super::invalidate_window_cache();
}

pub fn capture_png(
    backend: DisplayBackend,
    win: Option<&WindowInfo>,
    out_path: &Path,
) -> Result<((u32, u32), bool, &'static str)> {
    let out_str = out_path
        .to_str()
        .ok_or_else(|| Error::invalid("screenshot path must be UTF-8"))?;
    match backend {
        DisplayBackend::LinuxX11 => {
            if let Some(w) = win {
                // Background window capture on X11 via ImageMagick `import -window <id>`
                if run_cmd("import", &["-window", &w.handle, out_str]).is_ok() {
                    if let Some(dims) =
                        png_dimensions(out_path).filter(|&(pw, ph)| pw > 0 && ph > 0)
                    {
                        return Ok((dims, false, "x11_window_background"));
                    }
                }
            }
            let full = run_cmd("import", &["-window", "root", out_str]).is_ok()
                || run_cmd("scrot", &[out_str]).is_ok();
            if !full {
                return Err(Error::tool(
                    "X11 screenshot failed: neither ImageMagick `import` nor `scrot` wrote a PNG",
                ));
            }
            let mut dims = png_dimensions(out_path)
                .ok_or_else(|| Error::tool("X11 screenshot PNG dimensions unreadable"))?;
            if let Some(w) = win {
                if w.width > 0 && w.height > 0 {
                    if let Ok((cw, ch)) = crop_png_to_window(out_path, w) {
                        if cw > 0 && ch > 0 {
                            dims = (cw, ch);
                        }
                    }
                }
            }
            Ok((dims, false, "x11_root"))
        }
        DisplayBackend::LinuxWaylandKde => {
            if let Some(w) = win {
                let (prev_desk, prev_active) = if !w.active {
                    let desk = kde_current_desktop_id();
                    let active = list_windows(backend).ok().and_then(|wins| {
                        wins.into_iter().find(|x| x.active && x.handle != w.handle)
                    });
                    (desk, active)
                } else {
                    (None, None)
                };
                let mut focused = false;
                if !w.active {
                    let _ = focus_window(backend, w);
                    std::thread::sleep(Duration::from_millis(120));
                    focused = true;
                }
                // `-S` (`--no-shadow`) excludes KWin's window drop shadow so image
                // coordinates map 1:1 to `w.x, w.y, w.width, w.height`.
                let cap_ok = run_cmd("spectacle", &["-a", "-b", "-n", "-S", "-o", out_str]).is_ok();
                if focused && (prev_desk.is_some() || prev_active.is_some()) {
                    kde_restore_desktop_and_window(
                        prev_desk.as_deref(),
                        prev_active.as_ref().map(|p| p.handle.as_str()),
                    );
                }
                if cap_ok {
                    if let Some(dims) =
                        png_dimensions(out_path).filter(|&(pw, ph)| pw > 0 && ph > 0)
                    {
                        return Ok((
                            dims,
                            focused && prev_desk.is_none() && prev_active.is_none(),
                            "kde_spectacle_window",
                        ));
                    }
                }
            }
            // Full desktop capture without changing focus
            if run_cmd("spectacle", &["-f", "-b", "-n", "-o", out_str]).is_ok() {
                if let Some(mut dims) =
                    png_dimensions(out_path).filter(|&(pw, ph)| pw > 0 && ph > 0)
                {
                    let mut cropped = false;
                    if let Some(w) = win {
                        if w.width > 0 && w.height > 0 {
                            if let Ok((cw, ch)) = crop_png_to_window(out_path, w) {
                                if cw > 0 && ch > 0 {
                                    dims = (cw, ch);
                                    cropped = true;
                                }
                            }
                        }
                    }
                    let delivery = if win.is_some() && !cropped {
                        "kde_spectacle_fullscreen_uncropped"
                    } else {
                        "kde_spectacle_fullscreen"
                    };
                    return Ok((dims, false, delivery));
                }
            }
            if is_screen_locked() {
                return Err(Error::Denied(
                    "desktop screenshot refused by compositor because the screen is currently locked (`org.freedesktop.ScreenSaver.GetActive == true`). Unlock the screen, or use `browser_screenshot` (CDP) which captures browser tabs even while the screen is locked."
                        .into(),
                ));
            }
            let mut dims = capture_portal_screenshot(out_path)?;
            let mut cropped = false;
            if let Some(w) = win {
                if w.width > 0 && w.height > 0 {
                    if let Ok((cw, ch)) = crop_png_to_window(out_path, w) {
                        if cw > 0 && ch > 0 {
                            dims = (cw, ch);
                            cropped = true;
                        }
                    }
                }
            }
            let delivery = if win.is_some() && !cropped {
                "portal_screenshot_uncropped"
            } else {
                "xdg_portal_screenshot"
            };
            Ok((dims, false, delivery))
        }
        _ => {
            if let Some(w) = win {
                if w.width > 0 && w.height > 0 {
                    let geom = format!("{},{} {}x{}", w.x, w.y, w.width, w.height);
                    if run_cmd("grim", &["-g", &geom, out_str]).is_ok() {
                        if let Some(dims) =
                            png_dimensions(out_path).filter(|&(pw, ph)| pw > 0 && ph > 0)
                        {
                            return Ok((dims, false, "wayland_grim_region"));
                        }
                    }
                }
            }
            let _ = std::fs::remove_file(out_path);
            let mut delivery = "wayland_grim";
            let mut ok = run_cmd("grim", &[out_str]).is_ok()
                && png_dimensions(out_path).is_some_and(|(w, h)| w > 0 && h > 0);
            if !ok && capture_portal_screenshot(out_path).is_ok() {
                ok = true;
                delivery = "xdg_portal_screenshot";
            }
            if !ok
                && run_cmd("gnome-screenshot", &["-f", out_str]).is_ok()
                && png_dimensions(out_path).is_some_and(|(w, h)| w > 0 && h > 0)
            {
                ok = true;
                delivery = "gnome_screenshot";
            }
            if !ok {
                return Err(Error::tool(
                    "Wayland desktop screenshot failed: neither `grim`, `org.freedesktop.portal.Screenshot`, nor `gnome-screenshot` succeeded",
                ));
            }
            let mut dims = png_dimensions(out_path)
                .ok_or_else(|| Error::tool("Wayland screenshot PNG dimensions unreadable"))?;
            let mut cropped = false;
            if let Some(w) = win {
                if w.width > 0 && w.height > 0 {
                    if let Ok((cw, ch)) = crop_png_to_window(out_path, w) {
                        if cw > 0 && ch > 0 {
                            dims = (cw, ch);
                            cropped = true;
                        }
                    }
                }
            }
            if win.is_some() && !cropped {
                delivery = "portal_screenshot_uncropped";
            }
            Ok((dims, false, delivery))
        }
    }
}

/// Shared EIS protocol driver used for both KWin's direct `org.kde.KWin.EIS.RemoteDesktop`
/// and the cross-distro `org.freedesktop.portal.RemoteDesktop` (`ConnectToEIS`).
fn eis_python_driver(use_portal: bool) -> &'static str {
    if use_portal {
        r#"
import sys, json, time, socket, struct, os, dbus, dbus.mainloop.glib
from gi.repository import GLib

ops = json.loads(sys.stdin.read())
dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()

cache_dir = os.path.join(os.environ.get("XDG_CACHE_HOME", os.path.expanduser("~/.cache")), "rune")
os.makedirs(cache_dir, exist_ok=True)
token_file = os.path.join(cache_dir, "portal_restore_token")
restore_token = ""
if os.path.exists(token_file):
    try:
        restore_token = open(token_file, "r").read().strip()
    except Exception:
        pass

rd = dbus.Interface(bus.get_object("org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop"), "org.freedesktop.portal.RemoteDesktop")
sender = bus.get_unique_name().lstrip(":").replace(".", "_")

def portal_call(method, *args):
    res = {}
    loop = GLib.MainLoop()
    tok = f"rune_rd_{os.getpid()}_{int(time.monotonic_ns() % 1000000)}"
    req_path = f"/org/freedesktop/portal/desktop/request/{sender}/{tok}"
    def on_resp(code, results):
        res["code"] = int(code)
        res["results"] = dict(results)
        loop.quit()
    sig = bus.add_signal_receiver(on_resp, signal_name="Response", dbus_interface="org.freedesktop.portal.Request", path=req_path)
    opts = dict(args[-1])
    opts["handle_token"] = tok
    method(*(list(args[:-1]) + [opts]))
    GLib.timeout_add(10000, lambda: (loop.quit(), False)[1])
    loop.run()
    try:
        sig.remove()
    except Exception:
        pass
    if res.get("code", 1) != 0:
        sys.stderr.write("XDG RemoteDesktop portal request was denied or timed out\n")
        sys.exit(1)
    return res.get("results", {})

sess_tok = f"rune_sess_{os.getpid()}_{time.time_ns() % 1000000000}"
r1 = portal_call(rd.CreateSession, {"session_handle_token": sess_tok})
sess_path = str(r1.get("session_handle", f"/org/freedesktop/portal/desktop/session/{sender}/{sess_tok}"))

sel_opts = {"types": dbus.UInt32(3), "persist_mode": dbus.UInt32(2)}
if restore_token:
    sel_opts["restore_token"] = restore_token
portal_call(rd.SelectDevices, dbus.ObjectPath(sess_path), sel_opts)
r3 = portal_call(rd.Start, dbus.ObjectPath(sess_path), "", {})
if "restore_token" in r3:
    try:
        open(token_file, "w").write(str(r3["restore_token"]))
    except Exception:
        pass

fd_obj = rd.ConnectToEIS(dbus.ObjectPath(sess_path), dbus.Dictionary({}, signature="sv"))
fd = fd_obj.take()
sock = socket.fromfd(fd, socket.AF_UNIX, socket.SOCK_STREAM)
os.close(fd)
"#
    } else {
        r#"
import sys, json, time, socket, struct, os, dbus

ops = json.loads(sys.stdin.read())
bus = dbus.SessionBus()
obj = bus.get_object("org.kde.KWin", "/org/kde/KWin/EIS/RemoteDesktop")
iface = dbus.Interface(obj, "org.kde.KWin.EIS.RemoteDesktop")
fd_obj, cookie = iface.connectToEIS(7)
fd = fd_obj.take()
sock = socket.fromfd(fd, socket.AF_UNIX, socket.SOCK_STREAM)
os.close(fd)
"#
    }
}

const EIS_BODY: &str = r#"
def pack_str(s):
    b = s.encode("utf-8") + b"\x00"
    pad = (4 - (len(b) % 4)) % 4
    return struct.pack("<I", len(b)) + b + (b"\x00" * pad)

def ei_msg(obj_id, opcode, payload=b""):
    return struct.pack("<QII", obj_id, 16 + len(payload), opcode) + payload

def read_str(b, off):
    n = struct.unpack_from("<I", b, off)[0]
    s = b[off + 4 : off + 4 + n].rstrip(b"\x00").decode("utf-8", "replace")
    pad = (4 - (n % 4)) % 4
    return s, off + 4 + n + pad

sock.settimeout(0.06)

def recv_msgs():
    buf = b""
    while True:
        try:
            chunk = sock.recv(8192)
            if not chunk:
                break
            buf += chunk
        except socket.timeout:
            break
    msgs = []
    off = 0
    while off + 16 <= len(buf):
        oid, sz, op = struct.unpack_from("<QII", buf, off)
        if sz < 16 or off + sz > len(buf):
            break
        msgs.append((oid, op, buf[off + 16 : off + sz]))
        off += sz
    return msgs

try:
    recv_msgs()
    pkts = bytearray()
    pkts += ei_msg(0, 0, struct.pack("<I", 1))
    pkts += ei_msg(0, 2, struct.pack("<I", 2))
    pkts += ei_msg(0, 3, pack_str("rune-computer-use"))
    for name, ver in [
        ("ei_connection", 1), ("ei_callback", 1), ("ei_pingpong", 1),
        ("ei_seat", 1), ("ei_device", 2),
        ("ei_pointer", 1), ("ei_pointer_absolute", 1),
        ("ei_scroll", 1), ("ei_button", 1), ("ei_keyboard", 1),
    ]:
        pkts += ei_msg(0, 4, pack_str(name) + struct.pack("<I", ver))
    pkts += ei_msg(0, 1)
    sock.sendall(bytes(pkts))

    conn_id = 0xff00000000000000
    seat_id = None
    caps = {}
    devices = {}

    def handle_msgs(msgs):
        global seat_id
        for oid, op, body in msgs:
            if oid == conn_id:
                if op == 3:
                    ping_id = struct.unpack_from("<Q", body, 0)[0]
                    sock.sendall(ei_msg(ping_id, 0, struct.pack("<Q", 0)))
                elif op == 1:
                    seat_id = struct.unpack_from("<Q", body, 0)[0]
            elif seat_id and oid == seat_id:
                if op == 2:
                    mask = struct.unpack_from("<Q", body, 0)[0]
                    iname, _ = read_str(body, 8)
                    caps[iname] = mask
                elif op == 4:
                    dev_id = struct.unpack_from("<Q", body, 0)[0]
                    devices[dev_id] = {"ifaces": {}, "serial": 0, "resumed": False}
            elif oid in devices:
                if op == 5:
                    sub_id = struct.unpack_from("<Q", body, 0)[0]
                    iname, _ = read_str(body, 8)
                    devices[oid]["ifaces"][iname] = sub_id
                elif op == 7:
                    devices[oid]["serial"] = struct.unpack_from("<I", body, 0)[0]
                    devices[oid]["resumed"] = True

    def pump(rounds, until=lambda: False):
        for _ in range(rounds):
            msgs = recv_msgs()
            if not msgs:
                continue
            handle_msgs(msgs)
            if until():
                return

    pump(6, lambda: seat_id is not None and bool(caps))
    if seat_id and caps:
        mask = 0
        for m in caps.values():
            mask |= m
        sock.sendall(ei_msg(seat_id, 1, struct.pack("<Q", mask)))
        pump(4, lambda: any(d["resumed"] for d in devices.values()))

    abs_dev = next((d for d in devices.values() if "ei_pointer_absolute" in d["ifaces"]), None)
    kbd_dev = next((d for d in devices.values() if "ei_keyboard" in d["ifaces"]), None)

    needs_ptr = any(s["kind"] in ("move", "button", "scroll") for s in ops)
    needs_kbd = any(s["kind"] == "key" for s in ops)
    if (needs_ptr and abs_dev is None) or (needs_kbd and kbd_dev is None):
        sys.stderr.write("EIS did not provide required virtual input device\n")
        sys.exit(1)

    started = set()
    seq = 1
    def ensure_started(dev):
        global seq
        if dev is None:
            return
        did = id(dev)
        if did not in started:
            dev_obj_id = next(k for k, v in devices.items() if v is dev)
            sock.sendall(ei_msg(dev_obj_id, 1, struct.pack("<II", dev["serial"], seq)))
            seq += 1
            started.add(did)

    def send_frame(dev):
        dev_obj_id = next(k for k, v in devices.items() if v is dev)
        ts = time.monotonic_ns() // 1000
        sock.sendall(ei_msg(dev_obj_id, 3, struct.pack("<IQ", dev["serial"], ts)))

    for step in ops:
        kind = step["kind"]
        if kind == "move" and abs_dev:
            ensure_started(abs_dev)
            ptr_abs = abs_dev["ifaces"]["ei_pointer_absolute"]
            sock.sendall(ei_msg(ptr_abs, 1, struct.pack("<ff", float(step["x"]), float(step["y"]))))
            send_frame(abs_dev)
        elif kind == "button" and abs_dev:
            ensure_started(abs_dev)
            btn_id = abs_dev["ifaces"]["ei_button"]
            sock.sendall(ei_msg(btn_id, 1, struct.pack("<II", int(step["code"]), int(step["state"]))))
            send_frame(abs_dev)
        elif kind == "scroll" and abs_dev and "ei_scroll" in abs_dev["ifaces"]:
            ensure_started(abs_dev)
            scr_id = abs_dev["ifaces"]["ei_scroll"]
            sock.sendall(ei_msg(scr_id, 2, struct.pack("<ii", 0, int(step["dy"]))))
            send_frame(abs_dev)
        elif kind == "key" and kbd_dev:
            ensure_started(kbd_dev)
            k_id = kbd_dev["ifaces"]["ei_keyboard"]
            sock.sendall(ei_msg(k_id, 1, struct.pack("<II", int(step["code"]), int(step["state"]))))
            send_frame(kbd_dev)
        elif kind == "sleep":
            time.sleep(float(step["sec"]))

    for k, dev in devices.items():
        if id(dev) in started:
            sock.sendall(ei_msg(k, 2, struct.pack("<I", dev["serial"])))
    sock.sendall(ei_msg(conn_id, 0, struct.pack("<QI", 1, 1)))
    pump(3, lambda: False)
finally:
    try:
        sock.close()
    except Exception:
        pass
    try:
        if "iface" in globals() and "cookie" in globals():
            iface.disconnect(cookie)
    except Exception:
        pass
    try:
        if "bus" in globals() and "sess_path" in globals():
            sobj = bus.get_object("org.freedesktop.portal.Desktop", sess_path)
            dbus.Interface(sobj, "org.freedesktop.portal.Session").Close()
    except Exception:
        pass
"#;

fn wayland_eis_exec(backend: DisplayBackend, ops: &[Value]) -> Result<()> {
    let payload = serde_json::to_string(ops)?;
    if backend == DisplayBackend::LinuxWaylandKde {
        let script = format!("{}\n{}", eis_python_driver(false), EIS_BODY);
        if run_cmd_with_stdin("python3", &["-c", &script], &payload).is_ok() {
            return Ok(());
        }
    }
    let portal_script = format!("{}\n{}", eis_python_driver(true), EIS_BODY);
    run_cmd_with_stdin("python3", &["-c", &portal_script], &payload).map(|_| ())
}

fn delay_secs() -> f64 {
    MOVE_SLEEP_MS as f64 / 1000.0
}

pub fn pointer_move(
    backend: DisplayBackend,
    from: (i32, i32),
    to: (i32, i32),
    humanize: bool,
) -> Result<()> {
    let points = if humanize {
        bezier_path(from, to, MOVE_STEPS)
    } else {
        vec![to]
    };
    let pause = Duration::from_millis(MOVE_SLEEP_MS);
    if backend == DisplayBackend::LinuxX11 {
        let mut args: Vec<String> = Vec::with_capacity(points.len() * 3);
        for (x, y) in &points {
            args.push("mousemove".into());
            args.push(x.to_string());
            args.push(y.to_string());
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        run_cmd("xdotool", &refs)?;
        if humanize {
            std::thread::sleep(pause);
        }
        return Ok(());
    }
    let mut ops = Vec::new();
    for (x, y) in &points {
        ops.push(json!({"kind": "move", "x": x, "y": y}));
        if humanize {
            ops.push(json!({"kind": "sleep", "sec": delay_secs()}));
        }
    }
    if wayland_eis_exec(backend, &ops).is_ok() {
        return Ok(());
    }
    for (x, y) in points {
        if run_cmd(
            "ydotool",
            &[
                "mousemove",
                "--absolute",
                "-x",
                &x.to_string(),
                "-y",
                &y.to_string(),
            ],
        )
        .is_err()
        {
            run_cmd("xdotool", &["mousemove", &x.to_string(), &y.to_string()])?;
        }
        if humanize {
            std::thread::sleep(pause);
        }
    }
    Ok(())
}

pub fn pointer_click(
    backend: DisplayBackend,
    x: i32,
    y: i32,
    button: &str,
    double_click: bool,
    humanize: bool,
) -> Result<()> {
    if backend.is_wayland() {
        let points = if humanize {
            bezier_path(
                (x.saturating_sub(40), y.saturating_sub(24)),
                (x, y),
                MOVE_STEPS,
            )
        } else {
            vec![(x, y)]
        };
        let ev_btn = match button {
            "right" => 0x111u32,
            "middle" => 0x112u32,
            _ => 0x110u32,
        };
        let mut ops = Vec::new();
        for (px, py) in &points {
            ops.push(json!({"kind": "move", "x": px, "y": py}));
            if humanize {
                ops.push(json!({"kind": "sleep", "sec": delay_secs()}));
            }
        }
        let clicks = if double_click { 2 } else { 1 };
        for i in 0..clicks {
            ops.push(json!({"kind": "button", "code": ev_btn, "state": 1}));
            ops.push(json!({"kind": "sleep", "sec": 0.025}));
            ops.push(json!({"kind": "button", "code": ev_btn, "state": 0}));
            if i + 1 < clicks {
                ops.push(json!({"kind": "sleep", "sec": 0.05}));
            }
        }
        if wayland_eis_exec(backend, &ops).is_ok() {
            return Ok(());
        }
    }

    pointer_move(
        backend,
        (x.saturating_sub(40), y.saturating_sub(24)),
        (x, y),
        humanize,
    )?;
    let btn_num = match button {
        "right" => "3",
        "middle" => "2",
        _ => "1",
    };
    let clicks = if double_click { 2 } else { 1 };
    if backend == DisplayBackend::LinuxX11 {
        if double_click {
            run_cmd(
                "xdotool",
                &["click", "--repeat", "2", "--delay", "40", btn_num],
            )?;
        } else {
            run_cmd("xdotool", &["click", btn_num])?;
        }
        return Ok(());
    }
    let code = match button {
        "right" => "0xC1",
        "middle" => "0xC2",
        _ => "0xC0",
    };
    if run_cmd("ydotool", &["click", "--repeat", &clicks.to_string(), code]).is_err() {
        if double_click {
            run_cmd(
                "xdotool",
                &["click", "--repeat", "2", "--delay", "40", btn_num],
            )?;
        } else {
            run_cmd("xdotool", &["click", btn_num])?;
        }
    }
    Ok(())
}

pub fn pointer_drag(
    backend: DisplayBackend,
    from: (i32, i32),
    to: (i32, i32),
    button: &str,
    humanize: bool,
) -> Result<()> {
    let points = bezier_path(from, to, if humanize { 10 } else { 4 });
    let btn_num = match button {
        "right" => "3",
        "middle" => "2",
        _ => "1",
    };
    if backend == DisplayBackend::LinuxX11 {
        let mut args: Vec<String> = vec![
            "mousemove".into(),
            from.0.to_string(),
            from.1.to_string(),
            "mousedown".into(),
            btn_num.into(),
        ];
        for (px, py) in points.iter().skip(1) {
            args.push("sleep".into());
            args.push("0.015".into());
            args.push("mousemove".into());
            args.push(px.to_string());
            args.push(py.to_string());
        }
        args.push("mouseup".into());
        args.push(btn_num.into());
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        run_cmd("xdotool", &refs)?;
        return Ok(());
    }
    let ev_btn = match button {
        "right" => 0x111u32,
        "middle" => 0x112u32,
        _ => 0x110u32,
    };
    let mut ops = vec![
        json!({"kind": "move", "x": from.0, "y": from.1}),
        json!({"kind": "sleep", "sec": 0.02}),
        json!({"kind": "button", "code": ev_btn, "state": 1}),
    ];
    for (px, py) in points.iter().skip(1) {
        ops.push(json!({"kind": "sleep", "sec": 0.015}));
        ops.push(json!({"kind": "move", "x": px, "y": py}));
    }
    ops.push(json!({"kind": "sleep", "sec": 0.02}));
    ops.push(json!({"kind": "button", "code": ev_btn, "state": 0}));
    if wayland_eis_exec(backend, &ops).is_ok() {
        return Ok(());
    }
    run_cmd(
        "xdotool",
        &[
            "mousemove",
            &from.0.to_string(),
            &from.1.to_string(),
            "mousedown",
            btn_num,
            "mousemove",
            &to.0.to_string(),
            &to.1.to_string(),
            "mouseup",
            btn_num,
        ],
    )?;
    Ok(())
}

pub fn pointer_scroll(backend: DisplayBackend, delta: i32) -> Result<()> {
    let notches = delta.unsigned_abs().max(1);
    let btn = if delta >= 0 { "5" } else { "4" };
    let reps = notches.to_string();
    if backend == DisplayBackend::LinuxX11 {
        run_cmd("xdotool", &["click", "--repeat", &reps, btn])?;
        return Ok(());
    }
    let dy = delta.saturating_mul(120);
    let ops = vec![json!({"kind": "scroll", "dy": if dy == 0 { 120 } else { dy }})];
    if wayland_eis_exec(backend, &ops).is_ok() {
        return Ok(());
    }
    if run_cmd(
        "ydotool",
        &["scroll", &format!("0,{}", delta.signum() * 120)],
    )
    .is_err()
    {
        run_cmd("xdotool", &["click", "--repeat", &reps, btn])?;
    }
    Ok(())
}

pub fn type_text(backend: DisplayBackend, text: &str) -> Result<()> {
    if backend == DisplayBackend::LinuxX11 {
        run_cmd(
            "xdotool",
            &["type", "--delay", "6", "--clearmodifiers", "--", text],
        )?;
        return Ok(());
    }
    if matches!(
        backend,
        DisplayBackend::LinuxWaylandHyprland | DisplayBackend::LinuxWaylandSway
    ) && run_cmd("wtype", &["--", text]).is_ok()
    {
        return Ok(());
    }
    let mut ops = Vec::new();
    for ch in text.chars() {
        if let Some((code, shift)) = char_to_evdev(ch) {
            if shift {
                ops.push(json!({"kind": "key", "code": 42, "state": 1}));
            }
            ops.push(json!({"kind": "key", "code": code, "state": 1}));
            ops.push(json!({"kind": "key", "code": code, "state": 0}));
            if shift {
                ops.push(json!({"kind": "key", "code": 42, "state": 0}));
            }
            ops.push(json!({"kind": "sleep", "sec": 0.004}));
        } else {
            // Ctrl+Shift+U <hex> Enter for non-ASCII Unicode on GTK/Qt/Chrome Wayland
            ops.push(json!({"kind": "key", "code": 29, "state": 1}));
            ops.push(json!({"kind": "key", "code": 42, "state": 1}));
            ops.push(json!({"kind": "key", "code": 22, "state": 1}));
            ops.push(json!({"kind": "key", "code": 22, "state": 0}));
            ops.push(json!({"kind": "key", "code": 42, "state": 0}));
            ops.push(json!({"kind": "key", "code": 29, "state": 0}));
            for hex_ch in format!("{:x}", ch as u32).chars() {
                if let Some((hc, _)) = char_to_evdev(hex_ch) {
                    ops.push(json!({"kind": "key", "code": hc, "state": 1}));
                    ops.push(json!({"kind": "key", "code": hc, "state": 0}));
                }
            }
            ops.push(json!({"kind": "key", "code": 28, "state": 1}));
            ops.push(json!({"kind": "key", "code": 28, "state": 0}));
        }
    }
    if !ops.is_empty() && wayland_eis_exec(backend, &ops).is_ok() {
        return Ok(());
    }
    if run_cmd("wtype", &["--", text]).is_err() {
        run_cmd(
            "xdotool",
            &["type", "--delay", "6", "--clearmodifiers", "--", text],
        )?;
    }
    Ok(())
}

pub fn key_press(backend: DisplayBackend, chord: &KeyChord) -> Result<()> {
    if backend == DisplayBackend::LinuxX11 {
        run_cmd("xdotool", &["key", "--clearmodifiers", &chord.xdotool()])?;
        return Ok(());
    }
    if matches!(
        backend,
        DisplayBackend::LinuxWaylandHyprland | DisplayBackend::LinuxWaylandSway
    ) {
        let args = chord.wtype_args();
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        if run_cmd("wtype", &refs).is_ok() {
            return Ok(());
        }
    }
    let mut codes = Vec::new();
    if chord.ctrl {
        codes.push(29u32);
    }
    if chord.shift {
        codes.push(42u32);
    }
    if chord.alt {
        codes.push(56u32);
    }
    if chord.meta {
        codes.push(125u32);
    }
    if let Some(base) = key_name_to_evdev(&chord.key) {
        let mut ops = Vec::new();
        let mut all = codes;
        all.push(base);
        for c in &all {
            ops.push(json!({"kind": "key", "code": c, "state": 1}));
        }
        ops.push(json!({"kind": "sleep", "sec": 0.012}));
        for c in all.iter().rev() {
            ops.push(json!({"kind": "key", "code": c, "state": 0}));
        }
        if wayland_eis_exec(backend, &ops).is_ok() {
            return Ok(());
        }
    }
    let args = chord.wtype_args();
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    if run_cmd("wtype", &refs).is_err() {
        run_cmd("xdotool", &["key", "--clearmodifiers", &chord.xdotool()])?;
    }
    Ok(())
}

/// Linux evdev keycodes (`linux/input-event-codes.h`) for US ASCII + navigation keys.
pub fn char_to_evdev(ch: char) -> Option<(u32, bool)> {
    Some(match ch {
        'a'..='z' => (evdev_letter(ch), false),
        'A'..='Z' => (evdev_letter(ch.to_ascii_lowercase()), true),
        '1' => (2, false),
        '!' => (2, true),
        '2' => (3, false),
        '@' => (3, true),
        '3' => (4, false),
        '#' => (4, true),
        '4' => (5, false),
        '$' => (5, true),
        '5' => (6, false),
        '%' => (6, true),
        '6' => (7, false),
        '^' => (7, true),
        '7' => (8, false),
        '&' => (8, true),
        '8' => (9, false),
        '*' => (9, true),
        '9' => (10, false),
        '(' => (10, true),
        '0' => (11, false),
        ')' => (11, true),
        '-' => (12, false),
        '_' => (12, true),
        '=' => (13, false),
        '+' => (13, true),
        '\t' => (15, false),
        '[' => (26, false),
        '{' => (26, true),
        ']' => (27, false),
        '}' => (27, true),
        '\n' | '\r' => (28, false),
        ';' => (39, false),
        ':' => (39, true),
        '\'' => (40, false),
        '"' => (40, true),
        '`' => (41, false),
        '~' => (41, true),
        '\\' => (43, false),
        '|' => (43, true),
        ',' => (51, false),
        '<' => (51, true),
        '.' => (52, false),
        '>' => (52, true),
        '/' => (53, false),
        '?' => (53, true),
        ' ' => (57, false),
        _ => return None,
    })
}

fn evdev_letter(ch: char) -> u32 {
    match ch {
        'q' => 16,
        'w' => 17,
        'e' => 18,
        'r' => 19,
        't' => 20,
        'y' => 21,
        'u' => 22,
        'i' => 23,
        'o' => 24,
        'p' => 25,
        'a' => 30,
        's' => 31,
        'd' => 32,
        'f' => 33,
        'g' => 34,
        'h' => 35,
        'j' => 36,
        'k' => 37,
        'l' => 38,
        'z' => 44,
        'x' => 45,
        'c' => 46,
        'v' => 47,
        'b' => 48,
        'n' => 49,
        'm' => 50,
        _ => 0,
    }
}

pub fn key_name_to_evdev(name: &str) -> Option<u32> {
    let lower = name.trim().to_ascii_lowercase();
    if lower.chars().count() == 1 {
        let ch = lower.chars().next()?;
        return char_to_evdev(ch).map(|(c, _)| c);
    }
    Some(match lower.as_str() {
        "esc" | "escape" => 1,
        "backspace" => 14,
        "tab" => 15,
        "return" | "enter" => 28,
        "ctrl" | "control" | "ctrl_l" | "control_l" => 29,
        "shift" | "shift_l" => 42,
        "alt" | "alt_l" => 56,
        "space" => 57,
        "capslock" | "caps_lock" => 58,
        "f1" => 59,
        "f2" => 60,
        "f3" => 61,
        "f4" => 62,
        "f5" => 63,
        "f6" => 64,
        "f7" => 65,
        "f8" => 66,
        "f9" => 67,
        "f10" => 68,
        "f11" => 87,
        "f12" => 88,
        "home" => 102,
        "up" => 103,
        "page_up" | "pageup" | "prior" => 104,
        "left" => 105,
        "right" => 106,
        "end" => 107,
        "down" => 108,
        "page_down" | "pagedown" | "next" => 109,
        "insert" => 110,
        "delete" | "del" => 111,
        "super" | "super_l" | "meta" | "win" => 125,
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningBrowserProcess {
    pub pid: u32,
    pub executable: String,
    pub user_data_dir: Option<PathBuf>,
    pub profile_directory: Option<String>,
}

/// Parse a Chromium-family command line (`argv[0..]` from `/proc/<pid>/cmdline`)
/// into a [`RunningBrowserProcess`] if it is a main browser process (not a
/// `--type=...` helper) carrying `--user-data-dir` or `--profile-directory`.
pub fn parse_browser_cmdline_args(pid: u32, args: &[String]) -> Option<RunningBrowserProcess> {
    let exe = args.first()?;
    let bin_name = Path::new(exe)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(exe)
        .to_ascii_lowercase();
    let is_browser = bin_name.contains("chrome")
        || bin_name.contains("chromium")
        || bin_name.contains("brave")
        || bin_name.contains("msedge")
        || bin_name.contains("microsoft-edge")
        || bin_name == "edge"
        || bin_name.contains("vivaldi");
    if !is_browser {
        return None;
    }
    if args.iter().skip(1).any(|a| a.starts_with("--type=")) {
        return None;
    }
    let mut user_data_dir: Option<PathBuf> = None;
    let mut profile_directory: Option<String> = None;
    let mut i = 1usize;
    while i < args.len() {
        let a = &args[i];
        if let Some(val) = a.strip_prefix("--user-data-dir=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                user_data_dir = Some(PathBuf::from(trimmed));
            }
        } else if a == "--user-data-dir" {
            if let Some(val) = args.get(i + 1) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    user_data_dir = Some(PathBuf::from(trimmed));
                }
                i += 1;
            }
        } else if let Some(val) = a.strip_prefix("--profile-directory=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                profile_directory = Some(trimmed.to_string());
            }
        } else if a == "--profile-directory" {
            if let Some(val) = args.get(i + 1) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    profile_directory = Some(trimmed.to_string());
                }
                i += 1;
            }
        }
        i += 1;
    }
    if user_data_dir.is_none() && profile_directory.is_none() {
        return None;
    }
    Some(RunningBrowserProcess {
        pid,
        executable: exe.clone(),
        user_data_dir,
        profile_directory,
    })
}

/// Scan running Chromium-family browser processes owned by the current user on
/// Linux (`/proc/<pid>/cmdline`), returning `--user-data-dir` and
/// `--profile-directory` arguments so separate multi-account instances can be
/// discovered and routed independently. Returns empty on non-Linux targets.
pub fn scan_running_browser_processes() -> Vec<RunningBrowserProcess> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let my_uid = unsafe { libc::geteuid() };
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            let proc_dir = entry.path();
            if let Ok(meta) = std::fs::metadata(&proc_dir) {
                if meta.uid() != my_uid {
                    continue;
                }
            }
            let Ok(raw) = std::fs::read(proc_dir.join("cmdline")) else {
                continue;
            };
            if raw.is_empty() {
                continue;
            }
            let args: Vec<String> = raw
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect();
            if let Some(proc_info) = parse_browser_cmdline_args(pid, &args) {
                out.push(proc_info);
            }
        }
        out
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_browser_cmdline_args_extracts_user_data_dir_and_profile_dir() {
        let args = vec![
            "/opt/google/chrome/chrome".to_string(),
            "--user-data-dir=/tmp/chrome-acct-a".to_string(),
            "--profile-directory=Profile 2".to_string(),
        ];
        let parsed = parse_browser_cmdline_args(1234, &args).expect("main browser process");
        assert_eq!(parsed.pid, 1234);
        assert_eq!(
            parsed.user_data_dir,
            Some(PathBuf::from("/tmp/chrome-acct-a"))
        );
        assert_eq!(parsed.profile_directory.as_deref(), Some("Profile 2"));

        let split_args = vec![
            "brave-browser".to_string(),
            "--user-data-dir".to_string(),
            "/tmp/brave-b".to_string(),
            "--profile-directory".to_string(),
            "Work".to_string(),
        ];
        let parsed_split = parse_browser_cmdline_args(5678, &split_args).expect("split flags");
        assert_eq!(
            parsed_split.user_data_dir,
            Some(PathBuf::from("/tmp/brave-b"))
        );
        assert_eq!(parsed_split.profile_directory.as_deref(), Some("Work"));

        let helper = vec![
            "/opt/google/chrome/chrome".to_string(),
            "--type=renderer".to_string(),
            "--user-data-dir=/tmp/chrome-acct-a".to_string(),
        ];
        assert!(parse_browser_cmdline_args(999, &helper).is_none());
    }
}
