//! Pure-Rust Chrome DevTools Protocol (CDP) driver for 100% background browser
//! automation across Linux (all distros, X11 and Wayland), Windows, and macOS.
//!
//! Zero external crates: uses `std::net::TcpStream`, an in-tree RFC 3174 SHA-1
//! + RFC 6455 WebSocket client, and `base64` / `serde_json`.
//!
//! Every browser action (`browser_tabs`, `browser_navigate`, `browser_snapshot`,
//! `browser_action`, `browser_screenshot`) runs over WebSocket directly inside
//! the target tab — the user sees the browser window on screen, while their
//! physical cursor and keyboard focus are never touched.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    capture_focus_guard, downscale_png, invalidate_window_cache, isolate_and_restore_after_launch,
    list_windows, map_browser_point, png_dimensions, record_browser_capture_transform,
    spawn_gui_background, Capture, LaunchReport, MAX_SCREENSHOT_EDGE,
};
use crate::error::{Error, Result};

fn default_browser_label() -> String {
    "Google Chrome".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChromeProfile {
    #[serde(default = "default_browser_label")]
    pub browser: String,
    pub directory: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default)]
    pub live_attach_ready: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserTab {
    pub id: String,
    pub title: String,
    pub url: String,
    #[serde(default, skip_serializing)]
    pub ws_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserElement {
    pub index: usize,
    pub tag: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub role: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub input_type: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub value: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub href: String,
    pub selector: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub checked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserSnapshot {
    pub cdp_port: u16,
    pub tab_id: String,
    pub url: String,
    pub title: String,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub scroll_x: i32,
    pub scroll_y: i32,
    pub scroll_height: u32,
    pub elements: Vec<BrowserElement>,
    pub text_excerpt: String,
    pub delivery: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserActionReport {
    pub cdp_port: u16,
    pub tab_id: String,
    pub action: String,
    pub url: String,
    pub title: String,
    pub verified: bool,
    pub delivery: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
}

#[derive(Debug, Clone, Default)]
struct ActiveCdpState {
    port: Option<u16>,
    browser_ws_url: Option<String>,
    is_user_attached: bool,
    last_tab_id: Option<String>,
    pid: Option<u32>,
    owned_port: Option<u16>,
    owned_data_dir: Option<PathBuf>,
    cleanup_data_dir: bool,
}

static ACTIVE_CDP: Mutex<ActiveCdpState> = Mutex::new(ActiveCdpState {
    port: None,
    browser_ws_url: None,
    is_user_attached: false,
    last_tab_id: None,
    pid: None,
    owned_port: None,
    owned_data_dir: None,
    cleanup_data_dir: false,
});

fn tcp_alive(port: u16, timeout_ms: u64) -> bool {
    let Ok(addr) = format!("127.0.0.1:{port}").parse::<SocketAddr>() else {
        return false;
    };
    TcpStream::connect_timeout(&addr, Duration::from_millis(timeout_ms)).is_ok()
}

pub fn active_cdp_port() -> Option<u16> {
    let (port, has_bws) = {
        let g = crate::panic::lock(&ACTIVE_CDP);
        (g.port?, g.browser_ws_url.is_some())
    };
    if has_bws {
        tcp_alive(port, 350).then_some(port)
    } else if cdp_http_get(port, "/json/version").is_ok() {
        Some(port)
    } else {
        None
    }
}

pub fn set_active_cdp(port: u16, tab_id: Option<String>, pid: Option<u32>) {
    let mut guard = crate::panic::lock(&ACTIVE_CDP);
    if guard.port != Some(port) {
        guard.browser_ws_url = None;
        guard.is_user_attached = false;
    }
    guard.port = Some(port);
    if tab_id.is_some() {
        guard.last_tab_id = tab_id;
    }
    if pid.is_some() {
        guard.pid = pid;
    }
}

fn set_attached_browser_ws(port: u16, ws_url: String, tab_id: Option<String>, user_attached: bool) {
    let mut guard = crate::panic::lock(&ACTIVE_CDP);
    guard.port = Some(port);
    guard.browser_ws_url = Some(ws_url);
    guard.is_user_attached = user_attached;
    guard.last_tab_id = tab_id;
    guard.pid = None;
    guard.owned_port = None;
    guard.owned_data_dir = None;
    guard.cleanup_data_dir = false;
}

fn set_owned_cdp(
    port: u16,
    tab_id: Option<String>,
    pid: u32,
    data_dir: PathBuf,
    cleanup_data_dir: bool,
) {
    let mut guard = crate::panic::lock(&ACTIVE_CDP);
    guard.port = Some(port);
    guard.browser_ws_url = None;
    guard.is_user_attached = false;
    guard.last_tab_id = tab_id;
    guard.pid = Some(pid);
    guard.owned_port = Some(port);
    guard.owned_data_dir = Some(data_dir);
    guard.cleanup_data_dir = cleanup_data_dir;
}

fn browser_ws_for_port(port: u16) -> Option<(String, bool)> {
    let g = crate::panic::lock(&ACTIVE_CDP);
    if g.port == Some(port) {
        g.browser_ws_url.clone().map(|u| (u, g.is_user_attached))
    } else {
        None
    }
}

fn clear_active_tab(closed_id: &str) {
    let mut guard = crate::panic::lock(&ACTIVE_CDP);
    if guard.last_tab_id.as_deref() == Some(closed_id) {
        guard.last_tab_id = None;
    }
}

fn take_owned_cdp_for_port(port: u16) -> (Option<u32>, Option<PathBuf>, bool) {
    let mut guard = crate::panic::lock(&ACTIVE_CDP);
    let is_user = guard.port == Some(port) && guard.is_user_attached;
    let pid = if guard.owned_port == Some(port) && !is_user {
        guard.pid.take()
    } else {
        None
    };
    let dir = if guard.owned_port == Some(port) {
        guard.owned_port = None;
        let d = guard.owned_data_dir.take();
        if guard.cleanup_data_dir {
            guard.cleanup_data_dir = false;
            d
        } else {
            None
        }
    } else {
        None
    };
    if guard.port == Some(port) {
        guard.port = None;
        guard.browser_ws_url = None;
        guard.is_user_attached = false;
        guard.last_tab_id = None;
    }
    (pid, dir, is_user)
}

fn kill_pid(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(unix)]
    unsafe {
        let _ = libc::kill(pid as libc::pid_t, libc::SIGTERM);
        std::thread::sleep(Duration::from_millis(80));
        let _ = libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
    #[cfg(windows)]
    {
        use std::process::Stdio;
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn url_encode_query_value(raw: &str) -> String {
    let clean: String = raw.chars().filter(|&c| c != '\r' && c != '\n').collect();
    let mut out = String::with_capacity(clean.len() + 16);
    for b in clean.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b':' | b'/' => {
                out.push(*b as char);
            }
            _ => {
                out.push_str(&format!("%{:02X}", b));
            }
        }
    }
    out
}

fn resolve_cdp_port(explicit: Option<u16>) -> Result<u16> {
    if let Some(p) = explicit {
        if browser_ws_for_port(p).is_some() && tcp_alive(p, 400) {
            return Ok(p);
        }
        if cdp_http_get(p, "/json/version").is_ok() {
            set_active_cdp(p, None, None);
            return Ok(p);
        }
        return Err(Error::NotFound(format!(
            "no browser DevTools endpoint is listening on 127.0.0.1:{p}. Call `launch_chrome` first."
        )));
    }
    let (active, has_bws) = {
        let g = crate::panic::lock(&ACTIVE_CDP);
        (g.port, g.browser_ws_url.is_some())
    };
    if let Some(p) = active {
        if has_bws && tcp_alive(p, 400) {
            return Ok(p);
        }
        if !has_bws && cdp_http_get(p, "/json/version").is_ok() {
            return Ok(p);
        }
    }
    Err(Error::NotFound(
        "no active browser CDP session found. Launch or attach a browser first with `launch_chrome`."
            .into(),
    ))
}

/// Reject a debugging port the kernel cannot bind, instead of truncating it.
pub fn validate_debug_port(port: u64) -> Result<u16> {
    if !(1024..=65535).contains(&port) {
        return Err(Error::invalid(format!(
            "`debug_port` must be between 1024 and 65535 (got {port})"
        )));
    }
    Ok(port as u16)
}

fn pick_free_port() -> u16 {
    if let Ok(listener) = TcpListener::bind("127.0.0.1:0") {
        if let Ok(addr) = listener.local_addr() {
            return addr.port();
        }
    }
    9222
}

#[derive(Debug, Clone)]
pub struct BrowserInstall {
    pub kind: &'static str,
    pub display_name: &'static str,
    pub inspect_url: &'static str,
    pub executable: String,
    pub user_data_dir: Option<PathBuf>,
}

/// Discover all installed Chromium-family browsers (`Google Chrome`, `Brave`,
/// `Microsoft Edge`, `Chromium`, `Vivaldi`) across Linux, macOS, and Windows.
pub fn discover_browsers() -> Vec<BrowserInstall> {
    let home = crate::platform::home_dir();
    let mut out = Vec::new();

    if cfg!(target_os = "macos") {
        let mut roots = vec![PathBuf::from("/Applications")];
        if let Some(ref h) = home {
            roots.push(h.join("Applications"));
        }
        let specs: [(&str, &str, &str, &str, &str); 5] = [
            (
                "chrome",
                "Google Chrome",
                "chrome://inspect/#remote-debugging",
                "Google Chrome.app/Contents/MacOS/Google Chrome",
                "Library/Application Support/Google/Chrome",
            ),
            (
                "brave",
                "Brave",
                "brave://inspect/#remote-debugging",
                "Brave Browser.app/Contents/MacOS/Brave Browser",
                "Library/Application Support/BraveSoftware/Brave-Browser",
            ),
            (
                "edge",
                "Microsoft Edge",
                "edge://inspect/#remote-debugging",
                "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
                "Library/Application Support/Microsoft Edge",
            ),
            (
                "chromium",
                "Chromium",
                "chrome://inspect/#remote-debugging",
                "Chromium.app/Contents/MacOS/Chromium",
                "Library/Application Support/Chromium",
            ),
            (
                "vivaldi",
                "Vivaldi",
                "vivaldi://inspect/#remote-debugging",
                "Vivaldi.app/Contents/MacOS/Vivaldi",
                "Library/Application Support/Vivaldi",
            ),
        ];
        for (kind, display_name, inspect_url, rel_bin, rel_data) in specs {
            if let Some(found_bin) = roots.iter().map(|r| r.join(rel_bin)).find(|p| p.is_file()) {
                out.push(BrowserInstall {
                    kind,
                    display_name,
                    inspect_url,
                    executable: found_bin.display().to_string(),
                    user_data_dir: home.as_ref().map(|h| h.join(rel_data)),
                });
            }
        }
        if out.is_empty() {
            for (kind, display_name, inspect_url, bin) in [
                (
                    "chrome",
                    "Google Chrome",
                    "chrome://inspect/#remote-debugging",
                    "google-chrome",
                ),
                (
                    "brave",
                    "Brave",
                    "brave://inspect/#remote-debugging",
                    "brave",
                ),
                (
                    "chromium",
                    "Chromium",
                    "chrome://inspect/#remote-debugging",
                    "chromium",
                ),
            ] {
                if let Some(p) = crate::platform::find_program(bin) {
                    out.push(BrowserInstall {
                        kind,
                        display_name,
                        inspect_url,
                        executable: p.display().to_string(),
                        user_data_dir: None,
                    });
                }
            }
        }
    } else if cfg!(target_os = "windows") {
        let local_app = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(r"AppData\Local")));
        let mut prog_roots = Vec::new();
        for env_k in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Some(v) = std::env::var_os(env_k) {
                let pb = PathBuf::from(v);
                if !prog_roots.contains(&pb) {
                    prog_roots.push(pb);
                }
            }
        }
        for std_root in [r"C:\Program Files", r"C:\Program Files (x86)"] {
            let pb = PathBuf::from(std_root);
            if !prog_roots.contains(&pb) {
                prog_roots.push(pb);
            }
        }
        let specs: [(&str, &str, &str, &str, &str, &str); 5] = [
            (
                "chrome",
                "Google Chrome",
                "chrome://inspect/#remote-debugging",
                "chrome",
                r"Google\Chrome\Application\chrome.exe",
                r"Google\Chrome\User Data",
            ),
            (
                "brave",
                "Brave",
                "brave://inspect/#remote-debugging",
                "brave",
                r"BraveSoftware\Brave-Browser\Application\brave.exe",
                r"BraveSoftware\Brave-Browser\User Data",
            ),
            (
                "edge",
                "Microsoft Edge",
                "edge://inspect/#remote-debugging",
                "msedge",
                r"Microsoft\Edge\Application\msedge.exe",
                r"Microsoft\Edge\User Data",
            ),
            (
                "chromium",
                "Chromium",
                "chrome://inspect/#remote-debugging",
                "chromium",
                r"Chromium\Application\chrome.exe",
                r"Chromium\User Data",
            ),
            (
                "vivaldi",
                "Vivaldi",
                "vivaldi://inspect/#remote-debugging",
                "vivaldi",
                r"Vivaldi\Application\vivaldi.exe",
                r"Vivaldi\User Data",
            ),
        ];
        for (kind, display_name, inspect_url, path_cmd, rel_exe, rel_data) in specs {
            let exe = crate::platform::find_program(path_cmd).or_else(|| {
                prog_roots
                    .iter()
                    .map(|r| r.join(rel_exe))
                    .find(|p| p.is_file())
            });
            if let Some(exe_path) = exe {
                out.push(BrowserInstall {
                    kind,
                    display_name,
                    inspect_url,
                    executable: exe_path.display().to_string(),
                    user_data_dir: local_app.as_ref().map(|l| l.join(rel_data)),
                });
            }
        }
    } else {
        let specs: [(&str, &str, &str, &[&str], &str); 5] = [
            (
                "chrome",
                "Google Chrome",
                "chrome://inspect/#remote-debugging",
                &["google-chrome", "google-chrome-stable"],
                ".config/google-chrome",
            ),
            (
                "brave",
                "Brave",
                "brave://inspect/#remote-debugging",
                &["brave-browser", "brave-browser-stable", "brave"],
                ".config/BraveSoftware/Brave-Browser",
            ),
            (
                "edge",
                "Microsoft Edge",
                "edge://inspect/#remote-debugging",
                &["microsoft-edge", "microsoft-edge-stable"],
                ".config/microsoft-edge",
            ),
            (
                "chromium",
                "Chromium",
                "chrome://inspect/#remote-debugging",
                &["chromium", "chromium-browser"],
                ".config/chromium",
            ),
            (
                "vivaldi",
                "Vivaldi",
                "vivaldi://inspect/#remote-debugging",
                &["vivaldi", "vivaldi-stable"],
                ".config/vivaldi",
            ),
        ];
        for (kind, display_name, inspect_url, cmds, rel_data) in specs {
            if let Some(exe_path) = cmds.iter().find_map(|c| crate::platform::find_program(c)) {
                let exe_str = exe_path.display().to_string();
                let data_dir = if kind == "chromium" && exe_str.contains("/snap/") {
                    home.as_ref()
                        .map(|h| h.join("snap/chromium/common/chromium"))
                } else {
                    home.as_ref().map(|h| h.join(rel_data))
                };
                out.push(BrowserInstall {
                    kind,
                    display_name,
                    inspect_url,
                    executable: exe_str,
                    user_data_dir: data_dir,
                });
            }
        }
    }
    out
}

/// Locate the primary installed Chromium-family browser executable across Linux,
/// macOS, and Windows.
pub fn find_chrome_binary() -> Option<String> {
    discover_browsers().into_iter().next().map(|b| b.executable)
}

/// Read and verify a live `DevToolsActivePort` file (`<port>\n/devtools/browser/<uuid>`)
/// inside a browser user-data directory (used by Chrome 144+ `chrome://inspect/#remote-debugging`
/// as well as `--remote-debugging-port=0`).
pub fn probe_devtools_active_port(user_data_dir: &Path) -> Option<(u16, String)> {
    let raw = std::fs::read_to_string(user_data_dir.join("DevToolsActivePort")).ok()?;
    let mut lines = raw.lines().map(str::trim).filter(|s| !s.is_empty());
    let port: u16 = lines.next()?.parse().ok()?;
    if port < 1024 || !tcp_alive(port, 350) {
        return None;
    }
    let path = lines.next().unwrap_or("/devtools/browser");
    let norm_path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    Some((port, format!("ws://127.0.0.1:{port}{norm_path}")))
}

fn rune_persistent_profiles_root() -> Option<PathBuf> {
    if let Ok(rh) = std::env::var("RUNE_HOME") {
        let t = rh.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t).join("browser-profiles"));
        }
    }
    crate::platform::home_dir().map(|h| h.join(".rune/browser-profiles"))
}

/// Enumerate local Chromium-family profiles (`Google Chrome`, `Brave`, `Microsoft Edge`,
/// `Chromium`, `Vivaldi`) with live remote-debugging readiness, plus persistent
/// Rune profiles (`rune-*`).
pub fn list_chrome_profiles() -> Vec<ChromeProfile> {
    let mut all = Vec::new();
    for browser in discover_browsers() {
        let Some(ref data_dir) = browser.user_data_dir else {
            continue;
        };
        let live_ready = probe_devtools_active_port(data_dir).is_some();
        let state_path = data_dir.join("Local State");
        if let Ok(raw) = std::fs::read_to_string(&state_path) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Some(cache) = val
                    .pointer("/profile/info_cache")
                    .and_then(|v| v.as_object())
                {
                    let mut b_profiles: Vec<ChromeProfile> = cache
                        .iter()
                        .map(|(dir, info)| ChromeProfile {
                            browser: browser.display_name.to_string(),
                            directory: dir.clone(),
                            name: info["name"].as_str().unwrap_or(dir).to_string(),
                            email: info["user_name"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .map(str::to_string),
                            live_attach_ready: live_ready,
                        })
                        .collect();
                    b_profiles.sort_by(|a, b| a.directory.cmp(&b.directory));
                    all.extend(b_profiles);
                }
            }
        }
    }

    if let Some(root) = rune_persistent_profiles_root() {
        if let Ok(entries) = std::fs::read_dir(&root) {
            let mut rune_profs = Vec::new();
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    if let Some(stem) = p.file_name().and_then(|n| n.to_str()) {
                        let dir_label = if stem.starts_with("rune-") {
                            stem.to_string()
                        } else {
                            format!("rune-{stem}")
                        };
                        rune_profs.push(ChromeProfile {
                            browser: "Rune Isolated".to_string(),
                            directory: dir_label.clone(),
                            name: format!("Persistent AI profile ({dir_label})"),
                            email: None,
                            live_attach_ready: true,
                        });
                    }
                }
            }
            rune_profs.sort_by(|a, b| a.directory.cmp(&b.directory));
            all.extend(rune_profs);
        }
    }
    all
}

/// Short directory path for Chrome's `--user-data-dir` so `SingletonSocket`
/// never exceeds Unix's 108-byte `sun_path` limit even when `TMPDIR` points to
/// a deep session scratch folder. Uses `~/snap/chromium/common` when launching
/// Snap-packaged Chromium on Linux (which has a private `/tmp` mount namespace).
fn short_cdp_profile_dir_for(executable: &str, port: u16) -> PathBuf {
    let pid = std::process::id();
    let p = if !cfg!(target_os = "windows") && executable.contains("/snap/") {
        crate::platform::home_dir()
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join(format!("snap/chromium/common/rcdp-{pid}-{port}"))
    } else if !cfg!(target_os = "windows") {
        PathBuf::from(format!("/tmp/rcdp-{pid}-{port}"))
    } else {
        std::env::temp_dir().join(format!("rcdp-{pid}-{port}"))
    };
    let _ = std::fs::create_dir_all(&p);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700));
    }
    p
}

#[cfg(test)]
fn short_cdp_profile_dir(port: u16) -> PathBuf {
    short_cdp_profile_dir_for("google-chrome", port)
}

fn sanitize_profile_slug(raw: &str) -> String {
    let stripped = raw
        .trim()
        .trim_start_matches("rune:")
        .trim_start_matches("rune-");
    let slug: String = stripped
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(36)
        .collect();
    let clean = slug.trim_matches('-');
    if clean.is_empty() {
        "default".to_string()
    } else {
        clean.to_string()
    }
}

/// Attach directly to a live browser instance via its `DevToolsActivePort` file
/// (`ws://127.0.0.1:<port>/devtools/browser/<uuid>`) using multiplexed flat
/// CDP sessions (`Target.attachToTarget` with `flatten: true`), preserving the
/// user's logged-in accounts and open tabs with zero window creation or focus steal.
pub fn attach_devtools_active_port_dir(
    user_data_dir: &Path,
    browser_label: &str,
    url: Option<&str>,
    user_owned: bool,
) -> Result<LaunchReport> {
    let (port, ws_url) = probe_devtools_active_port(user_data_dir).ok_or_else(|| {
        Error::NotFound(format!(
            "no live `DevToolsActivePort` endpoint found in `{}`",
            user_data_dir.display()
        ))
    })?;

    set_attached_browser_ws(port, ws_url.clone(), None, user_owned);
    let tabs = list_tabs_on_port(port).map_err(|e| {
        let _ = take_owned_cdp_for_port(port);
        Error::tool(format!(
            "connected to {browser_label} on 127.0.0.1:{port} (`DevToolsActivePort`), but CDP session handshake was refused or timed out ({e}). If {browser_label} showed an 'Allow remote debugging' prompt, click Allow and retry."
        ))
    })?;

    let target_url = url
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "about:blank");
    let mut active_tab_id = tabs.first().map(|t| t.id.clone());

    if let Some(u) = target_url {
        // When attaching to the user's live browser, open requested URL in a new tab
        // rather than overwriting the user's currently open tab unless no tabs exist.
        if let Ok(rep) = browser_action(
            Some(port),
            None,
            "new_tab",
            None,
            None,
            Some(u),
            None,
            None,
            None,
            None,
        ) {
            if !rep.tab_id.is_empty() {
                active_tab_id = Some(rep.tab_id);
            }
        }
    } else if let Some(ref tid) = active_tab_id {
        set_active_cdp(port, Some(tid.clone()), None);
    }

    Ok(LaunchReport {
        message: format!(
            "Attached directly to live {browser_label} session on 127.0.0.1:{port} ({} open tab(s), active tab `{}`). Logged-in accounts and open tabs are ready via background CDP (0% cursor/focus interruption).",
            tabs.len().max(usize::from(active_tab_id.is_some())),
            active_tab_id.as_deref().unwrap_or("none"),
        ),
        pid: None,
        resolved: browser_label.to_string(),
        window_handle: None,
        window_title: tabs.first().map(|t| t.title.clone()),
        cdp_port: Some(port),
        tab_id: active_tab_id,
        workspace: None,
    })
}

fn select_browser(hint: Option<&str>, browsers: &[BrowserInstall]) -> Option<BrowserInstall> {
    if let Some(h) = hint.map(str::trim).filter(|s| !s.is_empty()) {
        let q = h.to_ascii_lowercase();
        if let Some(found) = browsers.iter().find(|b| {
            b.kind == q
                || b.display_name.to_ascii_lowercase().contains(&q)
                || b.executable.to_ascii_lowercase().contains(&q)
        }) {
            return Some(found.clone());
        }
        if Path::new(h).is_file() || crate::platform::find_program(h).is_some() {
            let resolved = crate::platform::find_program(h)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| h.to_string());
            return Some(BrowserInstall {
                kind: "custom",
                display_name: "Chromium Browser",
                inspect_url: "chrome://inspect/#remote-debugging",
                executable: resolved,
                user_data_dir: None,
            });
        }
    }
    browsers.first().cloned()
}

/// Launch or attach a Chromium-family browser (`Google Chrome`, `Brave`,
/// `Microsoft Edge`, `Chromium`, `Vivaldi`) with background CDP control.
pub fn launch_chrome(
    profile: Option<&str>,
    guest: bool,
    url: Option<&str>,
    debug_port: Option<u16>,
    headless: bool,
) -> Result<LaunchReport> {
    launch_chrome_with_browser(None, profile, guest, url, debug_port, headless)
}

pub fn launch_chrome_with_browser(
    browser_hint: Option<&str>,
    profile: Option<&str>,
    guest: bool,
    url: Option<&str>,
    debug_port: Option<u16>,
    headless: bool,
) -> Result<LaunchReport> {
    let browsers = discover_browsers();
    if browsers.is_empty() && browser_hint.is_none() {
        return Err(Error::NotFound(
            "no Chromium-based browser (`google-chrome`, `brave`, `msedge`, `chromium`, or `vivaldi`) was found on this machine"
                .into(),
        ));
    }

    // 1. Explicit `debug_port` attach if already listening.
    if let Some(port) = debug_port {
        if cdp_http_get(port, "/json/version").is_ok() {
            let target_url = url
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("about:blank");
            let tabs = browser_tabs(Some(port)).unwrap_or_default();
            let tab_id = if let Some(first) = tabs.first() {
                if target_url != "about:blank" {
                    let _ = browser_navigate(Some(port), Some(&first.id), target_url);
                }
                Some(first.id.clone())
            } else {
                None
            };
            set_active_cdp(port, tab_id.clone(), None);
            let resolved_name = select_browser(browser_hint, &browsers)
                .map(|b| b.executable)
                .unwrap_or_else(|| "browser".to_string());
            return Ok(LaunchReport {
                message: format!(
                    "Connected to active browser CDP session on 127.0.0.1:{port} (tab `{}`). All browser operations run in the background without moving your cursor.",
                    tab_id.as_deref().unwrap_or("default")
                ),
                pid: None,
                resolved: resolved_name,
                window_handle: None,
                window_title: tabs.first().map(|t| t.title.clone()),
                cdp_port: Some(port),
                tab_id,
                workspace: None,
            });
        }
    }

    // 2. Profile handling: distinguish `rune-*` persistent isolated profiles vs
    //    the user's main logged-in browser profiles (`Default`, `Profile 100`, email/name).
    let mut persistent_rune_dir: Option<PathBuf> = None;
    let mut effective_browser_hint = browser_hint.map(str::to_string);

    if !guest {
        if let Some(raw_prof) = profile.map(str::trim).filter(|s| !s.is_empty()) {
            let (prof_browser_prefix, prof_query) = match raw_prof.split_once(':') {
                Some((b, rest)) if !b.eq_ignore_ascii_case("rune") && !rest.trim().is_empty() => {
                    (Some(b.trim()), rest.trim())
                }
                _ => (None, raw_prof),
            };
            if let Some(bp) = prof_browser_prefix {
                effective_browser_hint = Some(bp.to_string());
            }

            if raw_prof.starts_with("rune-") || raw_prof.starts_with("rune:") {
                let slug = sanitize_profile_slug(raw_prof);
                if let Some(root) = rune_persistent_profiles_root() {
                    let dir = root.join(&slug);
                    let _ = std::fs::create_dir_all(&dir);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ =
                            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
                    }
                    persistent_rune_dir = Some(dir);
                }
            } else {
                // User requested one of their real browser profiles (`Default`, `Profile 100`, `Buya`, email, or `"live"`/`"active"`).
                let candidate_browsers: Vec<&BrowserInstall> =
                    if let Some(ref bh) = effective_browser_hint {
                        let q = bh.to_ascii_lowercase();
                        browsers
                            .iter()
                            .filter(|b| {
                                b.kind == q
                                    || b.display_name.to_ascii_lowercase().contains(&q)
                                    || b.executable.to_ascii_lowercase().contains(&q)
                            })
                            .collect()
                    } else {
                        browsers.iter().collect()
                    };

                // First check if any matching browser already has `DevToolsActivePort` live!
                for b in &candidate_browsers {
                    if let Some(ref udir) = b.user_data_dir {
                        if probe_devtools_active_port(udir).is_some() {
                            return attach_devtools_active_port_dir(
                                udir,
                                b.display_name,
                                url,
                                true,
                            );
                        }
                    }
                }

                // Not live yet: locate which browser owns this profile to give exact 1-step guidance
                // instead of opening a deceptive blank `/tmp/rcdp-...` window.
                let all_profs = list_chrome_profiles();
                let matched_prof = all_profs.iter().find(|cp| {
                    cp.browser != "Rune Isolated"
                        && (cp.directory.eq_ignore_ascii_case(prof_query)
                            || cp.name.eq_ignore_ascii_case(prof_query)
                            || cp
                                .email
                                .as_deref()
                                .is_some_and(|e| e.eq_ignore_ascii_case(prof_query)))
                });
                let owner_browser = matched_prof
                    .and_then(|mp| browsers.iter().find(|b| b.display_name == mp.browser))
                    .or_else(|| candidate_browsers.first().copied())
                    .or_else(|| browsers.first());
                let b_name = owner_browser
                    .map(|b| b.display_name)
                    .unwrap_or("Google Chrome");
                let inspect_url = owner_browser
                    .map(|b| b.inspect_url)
                    .unwrap_or("chrome://inspect/#remote-debugging");
                let prof_desc = match matched_prof {
                    Some(mp) => format!("`{}` (\"{}\")", mp.directory, mp.name),
                    None => format!("`{prof_query}`"),
                };
                return Err(Error::Denied(format!(
                    "cannot attach to {b_name} user profile {prof_desc} yet because modern Chromium (136+) blocks external attachment to main user profiles unless remote debugging is enabled inside the browser. To let Rune control your logged-in {b_name} account and open tabs without opening a blank profile: in your {b_name} window, open `{inspect_url}`, enable 'Allow remote debugging for this browser instance', then retry `launch_chrome` (and click Allow on the browser banner). For a separate clean or persistent automation browser that needs no toggle, omit `chrome_profile` or pass `chrome_profile: \"rune-default\"`."
                )));
            }
        }
    }

    let chosen = select_browser(effective_browser_hint.as_deref(), &browsers).ok_or_else(|| {
        Error::NotFound("no matching Chromium-family browser executable found".into())
    })?;
    let bin = chosen.executable.clone();
    let port = debug_port.unwrap_or_else(pick_free_port);
    let (data_dir, cleanup_dir) = match persistent_rune_dir {
        Some(dir) => (dir, false),
        None => (short_cdp_profile_dir_for(&bin, port), true),
    };
    let data_dir_arg = format!("--user-data-dir={}", data_dir.display());
    let mut args = vec![
        format!("--remote-debugging-port={port}"),
        "--remote-allow-origins=*".to_string(),
        data_dir_arg.clone(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-background-timer-throttling".to_string(),
        "--disable-backgrounding-occluded-windows".to_string(),
        "--disable-renderer-backgrounding".to_string(),
        "--window-size=1280,800".to_string(),
    ];
    let backend = super::display_backend();
    let display_missing = backend == super::DisplayBackend::Headless;
    let use_headless = headless || display_missing;
    if use_headless {
        args.push("--headless=new".to_string());
        args.push("--disable-gpu".to_string());
    } else if backend.is_wayland() {
        args.push("--ozone-platform-hint=auto".to_string());
    }
    #[cfg(unix)]
    if unsafe { libc::geteuid() } == 0 {
        args.push("--no-sandbox".to_string());
        args.push("--disable-dev-shm-usage".to_string());
    }
    if guest {
        args.push("--guest".to_string());
    }
    let initial_url = url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("about:blank");
    args.push("about:blank".to_string());

    let screen_locked = !use_headless && super::is_screen_locked();
    let focus_guard = (!use_headless && !screen_locked).then(capture_focus_guard);
    let before_handles: Option<Vec<String>> = (!use_headless && !screen_locked)
        .then(|| list_windows().ok())
        .flatten()
        .map(|wins| wins.into_iter().map(|w| w.handle).collect());

    let err_log_path = data_dir.join("chrome-stderr.log");
    let pid = spawn_gui_background(&bin, &args, Some(&err_log_path))
        .map_err(|e| Error::tool(format!("could not launch `{bin}`: {e}")))?;

    // Wait up to 20 seconds for the CDP HTTP endpoint and a real page target.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut first_tab: Option<BrowserTab> = None;
    while Instant::now() < deadline {
        if let Ok(tabs) = list_tabs_on_port(port) {
            if let Some(tab) = tabs.into_iter().next() {
                first_tab = Some(tab);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    if first_tab.is_none() && cdp_http_get(port, "/json/version").is_err() {
        let stderr_tail = std::fs::read_to_string(&err_log_path)
            .unwrap_or_default()
            .lines()
            .rev()
            .take(6)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" | ");
        kill_pid(pid);
        if cleanup_dir {
            let _ = std::fs::remove_dir_all(&data_dir);
        }
        return Err(Error::tool(format!(
            "launched `{bin}` (PID {pid}) but its CDP endpoint on 127.0.0.1:{port} did not become ready within 20s ({stderr_tail})"
        )));
    }
    invalidate_window_cache();
    let tab_id = first_tab.as_ref().map(|t| t.id.clone());
    set_owned_cdp(port, tab_id.clone(), pid, data_dir.clone(), cleanup_dir);

    // Poll for the newly spawned browser window (matching exact `--user-data-dir`
    // process tree on Linux, spawned PID, or newly appeared browser window) and
    // place it into an empty workspace BEFORE navigating so user focus is restored immediately.
    let data_dir_needle = data_dir.display().to_string();
    let new_win = if !use_headless && !screen_locked {
        let win_deadline = Instant::now() + Duration::from_millis(6000);
        let mut matched = None;
        while Instant::now() < win_deadline {
            invalidate_window_cache();
            let matching_pids = super::pids_for_launched_process(pid, Some(&data_dir_needle));
            if let Ok(wins) = list_windows() {
                let is_browser = |w: &super::WindowInfo| {
                    let a = w.app.to_ascii_lowercase();
                    let t = w.title.to_ascii_lowercase();
                    a.contains("chrome")
                        || a.contains("chromium")
                        || a.contains("edge")
                        || a.contains("brave")
                        || a.contains("vivaldi")
                        || t.contains("chrome")
                        || t.contains("chromium")
                        || t.contains("brave")
                        || t.contains("edge")
                };
                if let Some(w) = wins
                    .iter()
                    .find(|w| w.pid.is_some_and(|wp| matching_pids.contains(&wp)))
                {
                    matched = Some(w.clone());
                    break;
                }
                if let Some(ref prev) = before_handles {
                    if let Some(w) = wins
                        .iter()
                        .find(|w| !prev.contains(&w.handle) && is_browser(w))
                    {
                        matched = Some(w.clone());
                        break;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(120));
        }
        matched
    } else {
        None
    };

    let workspace = if let Some(ref guard) = focus_guard {
        isolate_and_restore_after_launch(guard, new_win.as_ref().map(|w| w.handle.as_str()))
    } else {
        None
    };

    // Perform deterministic CDP Page.navigate if an initial URL was given.
    if initial_url != "about:blank" {
        if let Some(ref tid) = tab_id {
            let _ = browser_navigate(Some(port), Some(tid), initial_url);
        }
    }

    let mode_note = if use_headless {
        "headless CDP mode".to_string()
    } else if screen_locked {
        "background CDP mode while screen is locked (DOM/navigation/actions work; pass `headless: true` if visual screenshots pause under lock screen)".to_string()
    } else if let Some(ref ws_name) = workspace {
        format!(
            "visible full window on {ws_name} + background CDP mode (0% cursor/focus interruption)"
        )
    } else {
        "visible background window + CDP mode (0% cursor/focus interruption)".to_string()
    };
    let mut message = format!(
        "Launched {} (PID {pid}, CDP 127.0.0.1:{port}, {mode_note}).",
        chosen.display_name
    );
    if let Some(ref tid) = tab_id {
        message.push_str(&format!(" Active tab `{tid}` -> `{initial_url}`."));
    }
    if let Some(ref w) = new_win {
        message.push_str(&format!(" Window handle `{}`.", w.handle));
    }
    Ok(LaunchReport {
        message,
        pid: Some(pid),
        resolved: bin,
        window_handle: new_win.as_ref().map(|w| w.handle.clone()),
        window_title: new_win.as_ref().map(|w| w.title.clone()),
        cdp_port: Some(port),
        tab_id,
        workspace,
    })
}

fn connect_tab_ws(port: u16, tab: &BrowserTab) -> Result<WsClient> {
    if let Some((bws_url, _)) = browser_ws_for_port(port) {
        let mut ws = WsClient::connect_with_timeout(&bws_url, Duration::from_secs(30))?;
        let attach = ws.call(
            "Target.attachToTarget",
            json!({
                "targetId": tab.id,
                "flatten": true
            }),
        )?;
        let sid = attach["sessionId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::tool("CDP Target.attachToTarget returned no sessionId"))?
            .to_string();
        ws.session_id = Some(sid);
        return Ok(ws);
    }
    WsClient::connect(&tab.ws_url)
}

fn list_tabs_on_port(port: u16) -> Result<Vec<BrowserTab>> {
    if let Some((bws_url, _)) = browser_ws_for_port(port) {
        let mut ws = WsClient::connect_with_timeout(&bws_url, Duration::from_secs(30))?;
        let res = ws.call("Target.getTargets", json!({}))?;
        let arr = res["targetInfos"].as_array().cloned().unwrap_or_default();
        let mut tabs = Vec::new();
        for item in arr {
            let kind = item["type"].as_str().unwrap_or("");
            let url = item["url"].as_str().unwrap_or("");
            if kind != "page"
                || url.starts_with("devtools://")
                || url.starts_with("chrome-extension://")
            {
                continue;
            }
            let id = item["targetId"].as_str().unwrap_or("").to_string();
            if id.is_empty() {
                continue;
            }
            tabs.push(BrowserTab {
                id,
                title: item["title"].as_str().unwrap_or("").to_string(),
                url: url.to_string(),
                ws_url: String::new(),
            });
        }
        return Ok(tabs);
    }

    let body = cdp_http_get(port, "/json/list")?;
    let arr: Vec<Value> = serde_json::from_str(&body)
        .map_err(|e| Error::tool(format!("invalid CDP /json/list JSON: {e}")))?;
    let mut tabs = Vec::new();
    for item in arr {
        let kind = item["type"].as_str().unwrap_or("");
        let url = item["url"].as_str().unwrap_or("");
        if kind != "page"
            || url.starts_with("devtools://")
            || url.starts_with("chrome-extension://")
        {
            continue;
        }
        let id = item["id"].as_str().unwrap_or("").to_string();
        let ws_url = item["webSocketDebuggerUrl"]
            .as_str()
            .unwrap_or("")
            .to_string();
        if id.is_empty() || ws_url.is_empty() {
            continue;
        }
        tabs.push(BrowserTab {
            id,
            title: item["title"].as_str().unwrap_or("").to_string(),
            url: url.to_string(),
            ws_url,
        });
    }
    Ok(tabs)
}

pub fn browser_tabs(cdp_port: Option<u16>) -> Result<Vec<BrowserTab>> {
    let port = resolve_cdp_port(cdp_port)?;
    list_tabs_on_port(port)
}

fn resolve_tab(port: u16, tab_id: Option<&str>) -> Result<BrowserTab> {
    let tabs = list_tabs_on_port(port)?;
    if tabs.is_empty() {
        return Err(Error::NotFound(format!(
            "browser on 127.0.0.1:{port} has no open page tabs"
        )));
    }
    let wanted = tab_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| crate::panic::lock(&ACTIVE_CDP).last_tab_id.clone());
    if let Some(ref w) = wanted {
        let q = w.to_ascii_lowercase();
        if let Some(found) = tabs
            .iter()
            .find(|t| t.id.eq_ignore_ascii_case(w))
            .or_else(|| {
                tabs.iter()
                    .find(|t| t.url.to_ascii_lowercase().contains(&q))
            })
            .or_else(|| {
                tabs.iter()
                    .find(|t| t.title.to_ascii_lowercase().contains(&q))
            })
        {
            set_active_cdp(port, Some(found.id.clone()), None);
            return Ok(found.clone());
        }
    }
    let first = tabs[0].clone();
    set_active_cdp(port, Some(first.id.clone()), None);
    Ok(first)
}

fn wait_for_ready_state(
    port: u16,
    tab_id: &str,
    prev_marker: Option<&str>,
    timeout: Duration,
) -> Result<(String, String, bool)> {
    let tab = resolve_tab(port, Some(tab_id))?;
    let mut ws = connect_tab_ws(port, &tab)?;
    let deadline = Instant::now() + timeout;
    loop {
        let res = ws.call(
            "Runtime.evaluate",
            json!({
                "expression": "({ready: document.readyState, url: String(location.href || ''), title: String(document.title || ''), marker: String(window.__runeNavGen || ''), hasBody: Boolean(document.body && document.body.children && document.body.children.length > 0)})",
                "returnByValue": true
            }),
        )?;
        let val = &res["result"]["value"];
        let ready = val["ready"].as_str().unwrap_or("");
        let url = val["url"].as_str().unwrap_or(&tab.url).to_string();
        let title = val["title"].as_str().unwrap_or(&tab.title).to_string();
        let marker = val["marker"].as_str().unwrap_or("");
        let has_body = val["hasBody"].as_bool().unwrap_or(false);
        let transitioned = match prev_marker {
            Some(old) if !old.is_empty() => marker != old,
            _ => true,
        };
        if transitioned
            && url != "about:blank"
            && !url.is_empty()
            && ready == "complete"
            && has_body
        {
            return Ok((url, title, true));
        }
        if Instant::now() >= deadline {
            return Ok((url, title, false));
        }
        std::thread::sleep(Duration::from_millis(60));
    }
}

/// Navigate a browser tab via CDP (`url`, `"back"`, `"forward"`, or `"reload"`).
pub fn browser_navigate(
    cdp_port: Option<u16>,
    tab_id: Option<&str>,
    url: &str,
) -> Result<BrowserActionReport> {
    let port = resolve_cdp_port(cdp_port)?;
    let tab = resolve_tab(port, tab_id)?;
    let target = url.trim();
    if target.is_empty() {
        return Err(Error::invalid(
            "`url` cannot be empty for `browser_navigate`",
        ));
    }
    let mut ws = connect_tab_ws(port, &tab)?;
    let _ = ws.call("Page.enable", json!({}));
    let nav_marker = format!("gen_{}", crate::store::now_ms());
    let _ = ws.call(
        "Runtime.evaluate",
        json!({
            "expression": format!("window.__runeNavGen = {}; true", serde_json::to_string(&nav_marker).unwrap_or_else(|_| "\"\"".into())),
            "returnByValue": true
        }),
    );
    let action_name = match target.to_ascii_lowercase().as_str() {
        "back" => {
            let _ = ws.call(
                "Runtime.evaluate",
                json!({"expression": "history.back(); true", "returnByValue": true}),
            )?;
            "back"
        }
        "forward" => {
            let _ = ws.call(
                "Runtime.evaluate",
                json!({"expression": "history.forward(); true", "returnByValue": true}),
            )?;
            "forward"
        }
        "reload" => {
            let _ = ws.call("Page.reload", json!({}))?;
            "reload"
        }
        _ => {
            let nav = ws.call("Page.navigate", json!({ "url": target }))?;
            if let Some(err) = nav["errorText"].as_str().filter(|s| !s.is_empty()) {
                return Err(Error::tool(format!(
                    "CDP navigation to `{target}` failed: {err}"
                )));
            }
            "navigate"
        }
    };
    drop(ws);
    std::thread::sleep(Duration::from_millis(80));
    let expect_new_doc = matches!(action_name, "reload" | "back" | "forward")
        || target.eq_ignore_ascii_case(&tab.url);
    let (final_url, final_title, verified) = wait_for_ready_state(
        port,
        &tab.id,
        if expect_new_doc {
            Some(nav_marker.as_str())
        } else {
            None
        },
        Duration::from_secs(6),
    )
    .unwrap_or((tab.url.clone(), tab.title.clone(), false));
    Ok(BrowserActionReport {
        cdp_port: port,
        tab_id: tab.id.clone(),
        action: action_name.into(),
        url: final_url.clone(),
        title: final_title.clone(),
        verified,
        delivery: "cdp_background".into(),
        summary: format!(
            "Navigated ({action_name}) tab `{}` -> `{final_url}` (title: `{final_title}`, verified={verified}).",
            tab.id
        ),
        value: None,
    })
}

/// Inspect the active DOM and interactive elements of a tab in the background
/// via CDP, stamping each element with a 1-based `index` (`data-rune-idx`) so
/// `browser_action` can target it deterministically.
pub fn browser_snapshot(cdp_port: Option<u16>, tab_id: Option<&str>) -> Result<BrowserSnapshot> {
    let port = resolve_cdp_port(cdp_port)?;
    let tab = resolve_tab(port, tab_id)?;
    let mut ws = connect_tab_ws(port, &tab)?;
    let js = r#"
(() => {
    for (const stale of document.querySelectorAll('[data-rune-idx]')) {
        stale.removeAttribute('data-rune-idx');
    }
    const query = 'a, button, input, textarea, select, summary, [role="button"], [role="link"], [role="textbox"], [role="searchbox"], [role="checkbox"], [role="radio"], [role="combobox"], [role="tab"], [role="menuitem"], [role="switch"], [role="option"], [contenteditable="true"], [onclick]';
    const nodes = Array.from(document.querySelectorAll(query));
    const elements = [];
    let idx = 1;
    for (const el of nodes) {
        if (elements.length >= 150) break;
        const style = window.getComputedStyle(el);
        if (!style || style.display === 'none' || style.visibility === 'hidden' || parseFloat(style.opacity || '1') === 0) continue;
        const r = el.getBoundingClientRect();
        if (r.width < 2 || r.height < 2) continue;
        if (r.bottom < 0 || r.right < 0 || r.top > window.innerHeight * 2 || r.left > window.innerWidth * 2) continue;
        el.setAttribute('data-rune-idx', String(idx));
        const tag = (el.tagName || '').toLowerCase();
        const role = el.getAttribute('role') || '';
        const inputType = (el.getAttribute('type') || '').toLowerCase();
        let labelText = '';
        if (el.id) {
            const lbl = document.querySelector(`label[for="${CSS.escape(el.id)}"]`);
            if (lbl) labelText = (lbl.innerText || '').trim();
        }
        if (!labelText && el.closest('label')) {
            labelText = (el.closest('label').innerText || '').trim();
        }
        const name = (
            el.getAttribute('aria-label') ||
            labelText ||
            el.innerText ||
            el.getAttribute('placeholder') ||
            el.getAttribute('title') ||
            el.getAttribute('alt') ||
            el.getAttribute('name') ||
            el.value ||
            ''
        ).replace(/\s+/g, ' ').trim().slice(0, 120);
        let selector = `[data-rune-idx="${idx}"]`;
        if (el.id && document.querySelectorAll(`#${CSS.escape(el.id)}`).length === 1) {
            selector = `#${CSS.escape(el.id)}`;
        }
        const val = typeof el.value === 'string' ? el.value.slice(0, 120) : '';
        const href = typeof el.href === 'string' ? el.href.slice(0, 200) : '';
        elements.push({
            index: idx,
            tag,
            role,
            input_type: inputType,
            name,
            value: val,
            href,
            selector,
            x: Math.round(r.left),
            y: Math.round(r.top),
            width: Math.round(r.width),
            height: Math.round(r.height),
            disabled: Boolean(el.disabled),
            checked: Boolean(el.checked)
        });
        idx++;
    }
    const bodyText = (document.body ? (document.body.innerText || '') : '').replace(/\n{3,}/g, '\n\n').trim().slice(0, 2400);
    return {
        url: String(location.href || ''),
        title: String(document.title || ''),
        vw: Math.round(window.innerWidth || 0),
        vh: Math.round(window.innerHeight || 0),
        sx: Math.round(window.scrollX || 0),
        sy: Math.round(window.scrollY || 0),
        sh: Math.round(document.documentElement ? document.documentElement.scrollHeight : 0),
        elements,
        text_excerpt: bodyText
    };
})()
"#;
    let res = ws.call(
        "Runtime.evaluate",
        json!({
            "expression": js,
            "returnByValue": true,
            "awaitPromise": true
        }),
    )?;
    let val = &res["result"]["value"];
    let elements: Vec<BrowserElement> =
        serde_json::from_value(val["elements"].clone()).unwrap_or_default();
    Ok(BrowserSnapshot {
        cdp_port: port,
        tab_id: tab.id,
        url: val["url"].as_str().unwrap_or(&tab.url).to_string(),
        title: val["title"].as_str().unwrap_or(&tab.title).to_string(),
        viewport_width: val["vw"].as_u64().unwrap_or(0) as u32,
        viewport_height: val["vh"].as_u64().unwrap_or(0) as u32,
        scroll_x: val["sx"].as_i64().unwrap_or(0) as i32,
        scroll_y: val["sy"].as_i64().unwrap_or(0) as i32,
        scroll_height: val["sh"].as_u64().unwrap_or(0) as u32,
        elements,
        text_excerpt: val["text_excerpt"].as_str().unwrap_or("").to_string(),
        delivery: "cdp_background".into(),
    })
}

fn target_js_expr(element_index: Option<usize>, selector: Option<&str>) -> Result<String> {
    if let Some(idx) = element_index {
        return Ok(format!(
            "document.querySelector('[data-rune-idx=\"{idx}\"]')"
        ));
    }
    if let Some(sel) = selector.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(idx) = sel.parse::<usize>() {
            return Ok(format!(
                "document.querySelector('[data-rune-idx=\"{idx}\"]')"
            ));
        }
        let lit = serde_json::to_string(sel).unwrap_or_else(|_| "\"\"".into());
        return Ok(format!(
            "(document.querySelector({lit}) || Array.from(document.querySelectorAll('a,button,input,textarea,select,[role]')).find(e => ((e.innerText||e.value||e.getAttribute('aria-label')||e.getAttribute('placeholder')||'').trim().toLowerCase() === {lit}.toLowerCase()) || ((e.innerText||e.value||e.getAttribute('aria-label')||e.getAttribute('placeholder')||'').trim().toLowerCase().includes({lit}.toLowerCase()))))"
        ));
    }
    Err(Error::invalid(
        "provide `element_index` (from `browser_snapshot`), `selector`, or `x`/`y` coordinates",
    ))
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... ({} bytes total)", &s[..end], s.len())
}

fn check_js_exception(res: &Value) -> Result<()> {
    if let Some(exc) = res.get("exceptionDetails") {
        let msg = exc["exception"]["description"]
            .as_str()
            .or_else(|| exc["text"].as_str())
            .unwrap_or("JavaScript exception");
        return Err(Error::tool(format!(
            "JavaScript evaluation threw an exception: {}",
            truncate_utf8(msg, 400)
        )));
    }
    Ok(())
}

fn resolve_element_center_in_tab(
    ws: &mut WsClient,
    element_index: Option<usize>,
    selector: Option<&str>,
) -> Result<(i32, i32, String, String)> {
    let expr = target_js_expr(element_index, selector)?;
    let js = format!(
        r#"(() => {{
            const el = {expr};
            if (!el) return {{ ok: false, error: 'element not found in DOM' }};
            el.scrollIntoView({{ block: 'center', inline: 'center' }});
            const r = el.getBoundingClientRect();
            return {{
                ok: true,
                x: Math.round(r.left + r.width / 2),
                y: Math.round(r.top + r.height / 2),
                tag: (el.tagName || '').toLowerCase(),
                name: (el.innerText || el.value || el.getAttribute('aria-label') || '').replace(/\s+/g, ' ').trim().slice(0, 80)
            }};
        }})()"#
    );
    let res = ws.call(
        "Runtime.evaluate",
        json!({ "expression": js, "returnByValue": true, "awaitPromise": true }),
    )?;
    check_js_exception(&res)?;
    let v = &res["result"]["value"];
    if !v["ok"].as_bool().unwrap_or(false) {
        return Err(Error::NotFound(format!(
            "browser element not found in DOM ({}). Run `browser_snapshot` first.",
            v["error"].as_str().unwrap_or("no match")
        )));
    }
    let cx = v["x"].as_i64().unwrap_or(0) as i32;
    let cy = v["y"].as_i64().unwrap_or(0) as i32;
    let tag = v["tag"].as_str().unwrap_or("element").to_string();
    let name = v["name"].as_str().unwrap_or("").to_string();
    Ok((cx, cy, tag, name))
}

/// Perform a DOM / input action inside a browser tab over CDP without moving
/// the user's physical mouse or changing desktop window focus.
#[allow(clippy::too_many_arguments)]
pub fn browser_action(
    cdp_port: Option<u16>,
    tab_id: Option<&str>,
    action: &str,
    element_index: Option<usize>,
    selector: Option<&str>,
    text: Option<&str>,
    key: Option<&str>,
    coords: Option<(i32, i32)>,
    end_coords: Option<(i32, i32)>,
    scroll_delta: Option<i32>,
) -> Result<BrowserActionReport> {
    let kind = action.trim().to_ascii_lowercase();
    if !matches!(
        kind.as_str(),
        "click"
            | "double_click"
            | "right_click"
            | "move"
            | "hover"
            | "drag"
            | "fill"
            | "type"
            | "press"
            | "key_press"
            | "select"
            | "scroll"
            | "eval"
            | "new_tab"
            | "close_tab"
            | "activate_tab"
            | "close_browser"
    ) {
        return Err(Error::invalid(format!(
            "unknown `browser_action` kind `{kind}` (expected `click`, `double_click`, `right_click`, `move`, `drag`, `fill`, `type`, `press`, `select`, `scroll`, `eval`, `new_tab`, `close_tab`, `activate_tab`, or `close_browser`)"
        )));
    }

    let port = resolve_cdp_port(cdp_port)?;

    match kind.as_str() {
        "close_browser" => {
            browser_close(Some(port))?;
            return Ok(BrowserActionReport {
                cdp_port: port,
                tab_id: String::new(),
                action: "close_browser".into(),
                url: String::new(),
                title: String::new(),
                verified: true,
                delivery: "cdp_background".into(),
                summary: format!("Closed Chrome CDP session on 127.0.0.1:{port}."),
                value: None,
            });
        }
        "new_tab" => {
            let target_url = text
                .or(selector)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("about:blank");
            let (new_id, new_title) = if let Some((bws_url, _)) = browser_ws_for_port(port) {
                let mut ws = WsClient::connect_with_timeout(&bws_url, Duration::from_secs(30))?;
                let res = ws.call("Target.createTarget", json!({ "url": target_url }))?;
                let id = res["targetId"].as_str().unwrap_or("").to_string();
                (id, String::new())
            } else {
                let encoded = url_encode_query_value(target_url);
                let path = format!("/json/new?{encoded}");
                let body =
                    cdp_http_request(port, "PUT", &path).or_else(|_| cdp_http_get(port, &path))?;
                let val: Value = serde_json::from_str(&body).unwrap_or_default();
                (
                    val["id"].as_str().unwrap_or("").to_string(),
                    val["title"].as_str().unwrap_or("").to_string(),
                )
            };
            if !new_id.is_empty() {
                set_active_cdp(port, Some(new_id.clone()), None);
                if target_url != "about:blank" {
                    let _ = wait_for_ready_state(port, &new_id, None, Duration::from_secs(6));
                }
            }
            return Ok(BrowserActionReport {
                cdp_port: port,
                tab_id: new_id.clone(),
                action: "new_tab".into(),
                url: target_url.to_string(),
                title: new_title,
                verified: !new_id.is_empty(),
                delivery: "cdp_background".into(),
                summary: format!("Opened new browser tab `{new_id}` -> `{target_url}`."),
                value: None,
            });
        }
        "close_tab" => {
            let tab = resolve_tab(port, tab_id)?;
            if let Some((bws_url, _)) = browser_ws_for_port(port) {
                let mut ws = WsClient::connect_with_timeout(&bws_url, Duration::from_secs(30))?;
                let _ = ws.call("Target.closeTarget", json!({ "targetId": tab.id }))?;
            } else {
                let _ = cdp_http_get(port, &format!("/json/close/{}", tab.id))?;
            }
            clear_active_tab(&tab.id);
            std::thread::sleep(Duration::from_millis(60));
            let still_open = list_tabs_on_port(port)
                .map(|tabs| tabs.iter().any(|t| t.id == tab.id))
                .unwrap_or(false);
            return Ok(BrowserActionReport {
                cdp_port: port,
                tab_id: tab.id.clone(),
                action: "close_tab".into(),
                url: tab.url,
                title: tab.title,
                verified: !still_open,
                delivery: "cdp_background".into(),
                summary: format!(
                    "Closed browser tab `{}` (verified={}).",
                    tab.id, !still_open
                ),
                value: None,
            });
        }
        "activate_tab" => {
            // Select active CDP target internally without calling `/json/activate`,
            // which on several window managers raises the browser window and steals focus.
            let tab = resolve_tab(port, tab_id.or(selector))?;
            set_active_cdp(port, Some(tab.id.clone()), None);
            return Ok(BrowserActionReport {
                cdp_port: port,
                tab_id: tab.id.clone(),
                action: "activate_tab".into(),
                url: tab.url.clone(),
                title: tab.title.clone(),
                verified: true,
                delivery: "cdp_background".into(),
                summary: format!(
                    "Selected active CDP tab `{}` (`{}`) in background.",
                    tab.id, tab.title
                ),
                value: None,
            });
        }
        _ => {}
    }

    let tab = resolve_tab(port, tab_id)?;
    let mut ws = connect_tab_ws(port, &tab)?;

    match kind.as_str() {
        "click" => {
            if element_index.is_some()
                || selector.map(str::trim).filter(|s| !s.is_empty()).is_some()
            {
                let expr = target_js_expr(element_index, selector)?;
                let js = format!(
                    r#"(() => {{
                        const el = {expr};
                        if (!el) return {{ ok: false, error: 'element not found in DOM' }};
                        el.scrollIntoView({{ block: 'center', inline: 'center' }});
                        const r = el.getBoundingClientRect();
                        const cx = Math.round(r.left + r.width / 2);
                        const cy = Math.round(r.top + r.height / 2);
                        if (typeof el.focus === 'function') el.focus();
                        if (typeof el.click === 'function') el.click();
                        return {{
                            ok: true,
                            x: cx,
                            y: cy,
                            tag: (el.tagName || '').toLowerCase(),
                            name: (el.innerText || el.value || el.getAttribute('aria-label') || '').replace(/\s+/g, ' ').trim().slice(0, 80),
                            url: String(location.href || ''),
                            title: String(document.title || '')
                        }};
                    }})()"#
                );
                let res = ws.call(
                    "Runtime.evaluate",
                    json!({ "expression": js, "returnByValue": true, "awaitPromise": true }),
                )?;
                check_js_exception(&res)?;
                let v = &res["result"]["value"];
                if !v["ok"].as_bool().unwrap_or(false) {
                    return Err(Error::NotFound(format!(
                        "browser click target not found in tab `{}` ({}). Run `browser_snapshot` first to inspect current element indices.",
                        tab.id,
                        v["error"].as_str().unwrap_or("no match")
                    )));
                }
                let url = v["url"].as_str().unwrap_or(&tab.url).to_string();
                let title = v["title"].as_str().unwrap_or(&tab.title).to_string();
                let tag = v["tag"].as_str().unwrap_or("element");
                let name = v["name"].as_str().unwrap_or("");
                Ok(BrowserActionReport {
                    cdp_port: port,
                    tab_id: tab.id,
                    action: "click".into(),
                    url,
                    title,
                    verified: true,
                    delivery: "cdp_background".into(),
                    summary: format!("Clicked <{tag}> `{name}` in background via CDP."),
                    value: Some(v.clone()),
                })
            } else if let Some((px, py)) = coords {
                let (x, y) = map_browser_point(Some(&tab.id), px, py);
                let cmds = vec![
                    (
                        "Input.dispatchMouseEvent",
                        json!({ "type": "mouseMoved", "x": x, "y": y, "button": "none", "buttons": 0, "clickCount": 0 }),
                    ),
                    (
                        "Input.dispatchMouseEvent",
                        json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": 1 }),
                    ),
                    (
                        "Input.dispatchMouseEvent",
                        json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "buttons": 0, "clickCount": 1 }),
                    ),
                ];
                ws.call_batch(&cmds)?;
                let (url, title) = current_url_title(&mut ws, &tab);
                Ok(BrowserActionReport {
                    cdp_port: port,
                    tab_id: tab.id,
                    action: "click".into(),
                    url,
                    title,
                    verified: true,
                    delivery: "cdp_background".into(),
                    summary: format!("Clicked ({x}, {y}) in background via CDP."),
                    value: Some(json!({ "x": x, "y": y })),
                })
            } else {
                Err(Error::invalid(
                    "`browser_action` with `click` requires `element_index`, `selector`, or `x` and `y`",
                ))
            }
        }
        "double_click" | "right_click" => {
            let (x, y, label) = if element_index.is_some()
                || selector.map(str::trim).filter(|s| !s.is_empty()).is_some()
            {
                let (cx, cy, tag, name) =
                    resolve_element_center_in_tab(&mut ws, element_index, selector)?;
                (cx, cy, format!("<{tag}> `{name}` ({cx}, {cy})"))
            } else if let Some((px, py)) = coords {
                let (mx, my) = map_browser_point(Some(&tab.id), px, py);
                (mx, my, format!("({mx}, {my})"))
            } else {
                return Err(Error::invalid(format!(
                    "`browser_action` `{kind}` requires `element_index`, `selector`, or `x` and `y`"
                )));
            };
            let cmds = if kind == "right_click" {
                vec![
                    (
                        "Input.dispatchMouseEvent",
                        json!({ "type": "mouseMoved", "x": x, "y": y, "button": "none", "buttons": 0, "clickCount": 0 }),
                    ),
                    (
                        "Input.dispatchMouseEvent",
                        json!({ "type": "mousePressed", "x": x, "y": y, "button": "right", "buttons": 2, "clickCount": 1 }),
                    ),
                    (
                        "Input.dispatchMouseEvent",
                        json!({ "type": "mouseReleased", "x": x, "y": y, "button": "right", "buttons": 0, "clickCount": 1 }),
                    ),
                ]
            } else {
                vec![
                    (
                        "Input.dispatchMouseEvent",
                        json!({ "type": "mouseMoved", "x": x, "y": y, "button": "none", "buttons": 0, "clickCount": 0 }),
                    ),
                    (
                        "Input.dispatchMouseEvent",
                        json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": 1 }),
                    ),
                    (
                        "Input.dispatchMouseEvent",
                        json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "buttons": 0, "clickCount": 1 }),
                    ),
                    (
                        "Input.dispatchMouseEvent",
                        json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": 2 }),
                    ),
                    (
                        "Input.dispatchMouseEvent",
                        json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "buttons": 0, "clickCount": 2 }),
                    ),
                ]
            };
            ws.call_batch(&cmds)?;
            let (url, title) = current_url_title(&mut ws, &tab);
            Ok(BrowserActionReport {
                cdp_port: port,
                tab_id: tab.id,
                action: kind.clone(),
                url,
                title,
                verified: true,
                delivery: "cdp_background".into(),
                summary: format!("Performed {kind} at {label} via CDP background."),
                value: Some(json!({ "x": x, "y": y })),
            })
        }
        "move" | "hover" => {
            let (x, y) = if element_index.is_some()
                || selector.map(str::trim).filter(|s| !s.is_empty()).is_some()
            {
                let (cx, cy, _, _) =
                    resolve_element_center_in_tab(&mut ws, element_index, selector)?;
                (cx, cy)
            } else if let Some((px, py)) = coords {
                map_browser_point(Some(&tab.id), px, py)
            } else {
                return Err(Error::invalid(
                    "`browser_action` `move` requires `x`/`y` coordinates or `element_index`/`selector`",
                ));
            };
            ws.call(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseMoved",
                    "x": x,
                    "y": y,
                    "button": "none",
                    "buttons": 0,
                    "clickCount": 0
                }),
            )?;
            let (url, title) = current_url_title(&mut ws, &tab);
            Ok(BrowserActionReport {
                cdp_port: port,
                tab_id: tab.id,
                action: "move".into(),
                url,
                title,
                verified: true,
                delivery: "cdp_background".into(),
                summary: format!("Moved browser pointer to ({x}, {y}) via CDP background."),
                value: Some(json!({ "x": x, "y": y })),
            })
        }
        "drag" => {
            let (sx, sy) = if let Some((px, py)) = coords {
                map_browser_point(Some(&tab.id), px, py)
            } else if element_index.is_some()
                || selector.map(str::trim).filter(|s| !s.is_empty()).is_some()
            {
                let (cx, cy, _, _) =
                    resolve_element_center_in_tab(&mut ws, element_index, selector)?;
                (cx, cy)
            } else {
                return Err(Error::invalid(
                    "`browser_action` `drag` requires start `x`/`y` (or `element_index`/`selector`) and `end_x`/`end_y`",
                ));
            };
            let (raw_ex, raw_ey) = end_coords.ok_or_else(|| {
                Error::invalid("`browser_action` `drag` requires `end_x` and `end_y`")
            })?;
            let (ex, ey) = map_browser_point(Some(&tab.id), raw_ex, raw_ey);
            let dist = (((ex - sx) as f64).hypot((ey - sy) as f64)).round() as usize;
            let steps = (dist / 40).clamp(4, 10);
            let mut cmds: Vec<(&str, Value)> = Vec::with_capacity(steps + 3);
            cmds.push((
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseMoved", "x": sx, "y": sy, "button": "none", "buttons": 0, "clickCount": 0 }),
            ));
            cmds.push((
                "Input.dispatchMouseEvent",
                json!({ "type": "mousePressed", "x": sx, "y": sy, "button": "left", "buttons": 1, "clickCount": 1 }),
            ));
            for i in 1..=steps {
                let t = i as f64 / steps as f64;
                let ix = (sx as f64 + (ex - sx) as f64 * t).round() as i32;
                let iy = (sy as f64 + (ey - sy) as f64 * t).round() as i32;
                cmds.push((
                    "Input.dispatchMouseEvent",
                    json!({ "type": "mouseMoved", "x": ix, "y": iy, "button": "left", "buttons": 1, "clickCount": 0 }),
                ));
            }
            cmds.push((
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseReleased", "x": ex, "y": ey, "button": "left", "buttons": 0, "clickCount": 1 }),
            ));
            ws.call_batch(&cmds)?;
            let (url, title) = current_url_title(&mut ws, &tab);
            Ok(BrowserActionReport {
                cdp_port: port,
                tab_id: tab.id,
                action: "drag".into(),
                url,
                title,
                verified: true,
                delivery: "cdp_background".into(),
                summary: format!("Dragged ({sx}, {sy}) -> ({ex}, {ey}) in background via CDP."),
                value: Some(json!({ "x": sx, "y": sy, "end_x": ex, "end_y": ey })),
            })
        }
        "fill" | "type" => {
            let input_text = text.ok_or_else(|| {
                Error::invalid(format!("`browser_action` `{kind}` requires `text`"))
            })?;
            if element_index.is_some()
                || selector.map(str::trim).filter(|s| !s.is_empty()).is_some()
            {
                let expr = target_js_expr(element_index, selector)?;
                let clear_first = kind == "fill";
                let text_lit = serde_json::to_string(input_text).unwrap_or_else(|_| "\"\"".into());
                let js = format!(
                    r#"(() => {{
                        const el = {expr};
                        if (!el) return {{ ok: false, error: 'element not found in DOM' }};
                        el.scrollIntoView({{ block: 'center', inline: 'center' }});
                        if (typeof el.focus === 'function') el.focus();
                        const text = {text_lit};
                        const clear = {clear_first};
                        if (el.isContentEditable) {{
                            el.innerText = clear ? text : (el.innerText + text);
                            el.dispatchEvent(new InputEvent('input', {{ bubbles: true, data: text }}));
                            return {{ ok: true, readback: el.innerText }};
                        }}
                        const nextVal = clear ? text : ((el.value || '') + text);
                        const proto = el.tagName === 'TEXTAREA'
                            ? window.HTMLTextAreaElement.prototype
                            : window.HTMLInputElement.prototype;
                        const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
                        if (setter) {{
                            setter.call(el, nextVal);
                        }} else {{
                            el.value = nextVal;
                        }}
                        el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                        el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                        return {{
                            ok: true,
                            readback: String(el.value ?? ''),
                            url: String(location.href || ''),
                            title: String(document.title || '')
                        }};
                    }})()"#
                );
                let res = ws.call(
                    "Runtime.evaluate",
                    json!({ "expression": js, "returnByValue": true, "awaitPromise": true }),
                )?;
                check_js_exception(&res)?;
                let v = &res["result"]["value"];
                if !v["ok"].as_bool().unwrap_or(false) {
                    return Err(Error::NotFound(format!(
                        "browser input element not found in tab `{}` ({}). Run `browser_snapshot` first.",
                        tab.id,
                        v["error"].as_str().unwrap_or("no match")
                    )));
                }
                let readback = v["readback"].as_str().unwrap_or("");
                let verified = if clear_first {
                    readback == input_text
                } else {
                    readback.ends_with(input_text)
                };
                let url = v["url"].as_str().unwrap_or(&tab.url).to_string();
                let title = v["title"].as_str().unwrap_or(&tab.title).to_string();
                Ok(BrowserActionReport {
                    cdp_port: port,
                    tab_id: tab.id,
                    action: kind,
                    url,
                    title,
                    verified,
                    delivery: "cdp_background".into(),
                    summary: format!(
                        "Entered {} char(s) via CDP background (verified={verified}).",
                        input_text.chars().count()
                    ),
                    value: Some(json!({ "readback": readback })),
                })
            } else {
                ws.call("Input.insertText", json!({ "text": input_text }))?;
                let (url, title) = current_url_title(&mut ws, &tab);
                Ok(BrowserActionReport {
                    cdp_port: port,
                    tab_id: tab.id,
                    action: kind,
                    url,
                    title,
                    verified: false,
                    delivery: "cdp_background".into(),
                    summary: format!(
                        "Inserted {} char(s) into focused element via CDP.",
                        input_text.chars().count()
                    ),
                    value: None,
                })
            }
        }
        "select" => {
            let wanted = text.ok_or_else(|| {
                Error::invalid("`browser_action` `select` requires `text` (option value or label)")
            })?;
            let expr = target_js_expr(element_index, selector)?;
            let wanted_lit = serde_json::to_string(wanted).unwrap_or_else(|_| "\"\"".into());
            let js = format!(
                r#"(() => {{
                    const el = {expr};
                    if (!el || el.tagName !== 'SELECT') return {{ ok: false, error: 'target is not a <select> element' }};
                    const q = {wanted_lit};
                    const ql = q.toLowerCase();
                    const opt = Array.from(el.options).find(o => o.value === q || (o.text || '').trim() === q || o.value.toLowerCase() === ql || (o.text || '').trim().toLowerCase().includes(ql));
                    if (!opt) return {{ ok: false, error: 'option not found' }};
                    el.value = opt.value;
                    el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                    el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                    return {{ ok: true, selected_value: el.value, selected_text: (opt.text || '').trim(), matched: el.value === opt.value }};
                }})()"#
            );
            let res = ws.call(
                "Runtime.evaluate",
                json!({ "expression": js, "returnByValue": true }),
            )?;
            check_js_exception(&res)?;
            let v = &res["result"]["value"];
            if !v["ok"].as_bool().unwrap_or(false) {
                return Err(Error::NotFound(format!(
                    "could not select `{wanted}`: {}",
                    v["error"].as_str().unwrap_or("not found")
                )));
            }
            let verified = v["matched"].as_bool().unwrap_or(false);
            let (url, title) = current_url_title(&mut ws, &tab);
            Ok(BrowserActionReport {
                cdp_port: port,
                tab_id: tab.id,
                action: "select".into(),
                url,
                title,
                verified,
                delivery: "cdp_background".into(),
                summary: format!(
                    "Selected option `{}` (value `{}`).",
                    v["selected_text"].as_str().unwrap_or(wanted),
                    v["selected_value"].as_str().unwrap_or(wanted)
                ),
                value: Some(v.clone()),
            })
        }
        "press" | "key_press" => {
            let raw_key = key
                .or(text)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| Error::invalid("`browser_action` `press` requires `key`"))?;
            dispatch_cdp_key(&mut ws, raw_key)?;
            let (url, title) = current_url_title(&mut ws, &tab);
            Ok(BrowserActionReport {
                cdp_port: port,
                tab_id: tab.id,
                action: "press".into(),
                url,
                title,
                verified: true,
                delivery: "cdp_background".into(),
                summary: format!("Sent key `{raw_key}` to browser tab via CDP."),
                value: None,
            })
        }
        "scroll" => {
            let delta = scroll_delta.unwrap_or(3);
            let pixels = delta.saturating_mul(120);
            let target_expr = if element_index.is_some()
                || selector.map(str::trim).filter(|s| !s.is_empty()).is_some()
            {
                target_js_expr(element_index, selector)?
            } else if let Some((px, py)) = coords {
                let (wx, wy) = map_browser_point(Some(&tab.id), px, py);
                format!("document.elementFromPoint({wx}, {wy})")
            } else {
                "null".to_string()
            };
            // Deterministic DOM scroll on the nearest scrollable container (or
            // `window`) avoids macOS headless Chrome hanging on `mouseWheel`
            // momentum gestures while supporting nested overflow containers.
            let js = format!(
                r#"(() => {{
                    const dy = {pixels};
                    let el = {target_expr};
                    while (el && el !== document.body && el !== document.documentElement) {{
                        const st = window.getComputedStyle(el);
                        const oy = st ? st.overflowY : '';
                        if ((oy === 'auto' || oy === 'scroll' || oy === 'overlay') && el.scrollHeight > el.clientHeight + 1) {{
                            const before = el.scrollTop;
                            el.scrollBy({{ top: dy, left: 0, behavior: 'instant' }});
                            if (el.scrollTop !== before) {{
                                return {{ scope: 'element', scroll_y: Math.round(el.scrollTop) }};
                            }}
                        }}
                        el = el.parentElement;
                    }}
                    window.scrollBy({{ top: dy, left: 0, behavior: 'instant' }});
                    return {{ scope: 'window', scroll_y: Math.round(window.scrollY || 0) }};
                }})()"#
            );
            let res = ws.call(
                "Runtime.evaluate",
                json!({ "expression": js, "returnByValue": true }),
            )?;
            check_js_exception(&res)?;
            let sy = res["result"]["value"]["scroll_y"].as_i64().unwrap_or(0);
            let scope = res["result"]["value"]["scope"].as_str().unwrap_or("window");
            let (url, title) = current_url_title(&mut ws, &tab);
            Ok(BrowserActionReport {
                cdp_port: port,
                tab_id: tab.id,
                action: "scroll".into(),
                url,
                title,
                verified: true,
                delivery: "cdp_background".into(),
                summary: format!("Scrolled {scope} by {pixels}px (scrollY={sy})."),
                value: Some(json!({ "scope": scope, "scroll_y": sy })),
            })
        }
        "eval" => {
            let expr = text.or(selector).ok_or_else(|| {
                Error::invalid("`browser_action` `eval` requires JavaScript expression in `text`")
            })?;
            let res = ws.call(
                "Runtime.evaluate",
                json!({
                    "expression": expr,
                    "returnByValue": true,
                    "awaitPromise": true
                }),
            )?;
            check_js_exception(&res)?;
            let val = res["result"]["value"].clone();
            let raw_val_str = val.to_string();
            // Keep up to 256 KiB here so `Outcome::process_output` spills >30k chars cleanly
            // to `tools_result/computer_use/`, while bounding detail Value for UI IPC.
            let val_str = truncate_utf8(&raw_val_str, 256 * 1024);
            let bounded_detail_val = if raw_val_str.len() <= 4096 {
                val
            } else {
                Value::String(truncate_utf8(&raw_val_str, 4096))
            };
            let (url, title) = current_url_title(&mut ws, &tab);
            Ok(BrowserActionReport {
                cdp_port: port,
                tab_id: tab.id,
                action: "eval".into(),
                url,
                title,
                verified: true,
                delivery: "cdp_background".into(),
                summary: format!("Evaluated JavaScript in tab: {val_str}"),
                value: Some(bounded_detail_val),
            })
        }
        _ => unreachable!(),
    }
}

/// Capture a PNG screenshot of a browser tab over CDP (`Page.captureScreenshot`)
/// in the background without raising the browser window or stealing focus.
pub fn browser_screenshot(
    cdp_port: Option<u16>,
    tab_id: Option<&str>,
    out_path: &Path,
) -> Result<Capture> {
    let port = resolve_cdp_port(cdp_port)?;
    let tab = resolve_tab(port, tab_id)?;
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut ws = connect_tab_ws(port, &tab)?;
    let (css_w, css_h) = ws
        .call(
            "Runtime.evaluate",
            json!({
                "expression": "({w: Math.round(window.innerWidth || 0), h: Math.round(window.innerHeight || 0)})",
                "returnByValue": true
            }),
        )
        .ok()
        .and_then(|r| {
            let v = &r["result"]["value"];
            Some((v["w"].as_u64()? as u32, v["h"].as_u64()? as u32))
        })
        .filter(|&(w, h)| w > 0 && h > 0)
        .unwrap_or((0, 0));

    let res = match ws.call(
        "Page.captureScreenshot",
        json!({
            "format": "png",
            "fromSurface": true
        }),
    ) {
        Ok(r) => r,
        Err(first_err) => {
            // While the OS screen is locked or monitor DPMS is asleep, compositors can
            // pause BeginFrame for visible windows; attempt `fromSurface: false` once
            // and return an honest diagnostic if still blocked.
            match ws.call(
                "Page.captureScreenshot",
                json!({
                    "format": "png",
                    "fromSurface": false
                }),
            ) {
                Ok(r) => r,
                Err(_) if super::is_screen_locked() => {
                    return Err(Error::Denied(format!(
                        "CDP `Page.captureScreenshot` could not obtain a rendered frame while the screen is locked ({first_err}). DOM operations (`browser_navigate`, `browser_snapshot`, `browser_action`, `eval`) still work while locked; relaunch with `headless: true` if visual screenshots are required while the screen is locked."
                    )));
                }
                Err(_) => return Err(first_err),
            }
        }
    };
    let b64 = res["data"]
        .as_str()
        .ok_or_else(|| Error::tool("CDP Page.captureScreenshot returned no image data"))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| Error::tool(format!("failed to decode CDP PNG base64: {e}")))?;
    std::fs::write(out_path, &bytes)?;
    let orig = png_dimensions(out_path)
        .ok_or_else(|| Error::tool("CDP screenshot saved but PNG header was unreadable"))?;
    let _ = downscale_png(out_path, MAX_SCREENSHOT_EDGE);
    let sent = png_dimensions(out_path).unwrap_or(orig);
    let logical_w = if css_w > 0 { css_w } else { orig.0 };
    let logical_h = if css_h > 0 { css_h } else { orig.1 };
    record_browser_capture_transform(&tab.id, logical_w, logical_h, sent.0, sent.1);
    let scale = if logical_w == 0 {
        1.0
    } else {
        sent.0 as f64 / logical_w as f64
    };
    Ok(Capture {
        path: out_path.to_path_buf(),
        orig_width: logical_w,
        orig_height: logical_h,
        width: sent.0,
        height: sent.1,
        scale: if scale > 0.0 { scale } else { 1.0 },
        window_title: Some(if tab.title.is_empty() {
            tab.url
        } else {
            tab.title
        }),
        window_handle: Some(tab.id),
        focus_changed: false,
        delivery: "cdp_background".into(),
    })
}

/// Gracefully close a Rune-spawned CDP browser instance on `cdp_port`, or safely
/// detach without closing the browser when attached to the user's own browser.
pub fn browser_close(cdp_port: Option<u16>) -> Result<()> {
    let port = resolve_cdp_port(cdp_port)?;
    let (owned_pid, owned_dir, is_user_attached) = take_owned_cdp_for_port(port);
    if is_user_attached || owned_pid.is_none() {
        // Attached to user's own browser (or an externally managed debug port):
        // detach cleanly and NEVER kill or close the user's browser window!
        return Ok(());
    }
    if let Ok(ver) = cdp_http_get(port, "/json/version") {
        if let Ok(val) = serde_json::from_str::<Value>(&ver) {
            if let Some(ws_url) = val["webSocketDebuggerUrl"].as_str() {
                if let Ok(mut ws) = WsClient::connect(ws_url) {
                    let _ = ws.call("Browser.close", json!({}));
                }
            }
        }
    }
    std::thread::sleep(Duration::from_millis(150));
    if let Some(pid) = owned_pid {
        kill_pid(pid);
    }
    if let Some(dir) = owned_dir {
        let _ = std::fs::remove_dir_all(dir);
    }
    Ok(())
}

fn current_url_title(ws: &mut WsClient, fallback: &BrowserTab) -> (String, String) {
    if let Ok(res) = ws.call(
        "Runtime.evaluate",
        json!({
            "expression": "({url: String(location.href || ''), title: String(document.title || '')})",
            "returnByValue": true
        }),
    ) {
        let v = &res["result"]["value"];
        let u = v["url"].as_str().unwrap_or(&fallback.url).to_string();
        let t = v["title"].as_str().unwrap_or(&fallback.title).to_string();
        return (u, t);
    }
    (fallback.url.clone(), fallback.title.clone())
}

fn dispatch_cdp_key(ws: &mut WsClient, raw: &str) -> Result<()> {
    let chord = super::KeyChord::parse(raw);
    let mut modifiers = 0u32;
    if chord.alt {
        modifiers |= 1;
    }
    if chord.ctrl {
        modifiers |= 2;
    }
    if chord.meta {
        modifiers |= 4;
    }
    if chord.shift {
        modifiers |= 8;
    }
    let (dom_key, dom_code, vk, text) = match chord.key.as_str() {
        "return" => ("Enter".into(), "Enter".into(), 13u32, "\r"),
        "tab" => ("Tab".into(), "Tab".into(), 9, ""),
        "escape" => ("Escape".into(), "Escape".into(), 27, ""),
        "backspace" => ("Backspace".into(), "Backspace".into(), 8, ""),
        "delete" => ("Delete".into(), "Delete".into(), 46, ""),
        "up" => ("ArrowUp".into(), "ArrowUp".into(), 38, ""),
        "down" => ("ArrowDown".into(), "ArrowDown".into(), 40, ""),
        "left" => ("ArrowLeft".into(), "ArrowLeft".into(), 37, ""),
        "right" => ("ArrowRight".into(), "ArrowRight".into(), 39, ""),
        "home" => ("Home".into(), "Home".into(), 36, ""),
        "end" => ("End".into(), "End".into(), 35, ""),
        "pageup" => ("PageUp".into(), "PageUp".into(), 33, ""),
        "pagedown" => ("PageDown".into(), "PageDown".into(), 34, ""),
        "space" => (" ".into(), "Space".into(), 32, " "),
        other if other.chars().count() == 1 => {
            let ch = other.chars().next().unwrap_or(' ');
            let upper = ch.to_ascii_uppercase();
            let (code, vk) = if ch.is_ascii_alphabetic() {
                (format!("Key{upper}"), upper as u32)
            } else if ch.is_ascii_digit() {
                (format!("Digit{ch}"), ch as u32)
            } else {
                let mapped = match ch {
                    '-' | '_' => ("Minus", 189),
                    '=' | '+' => ("Equal", 187),
                    '[' | '{' => ("BracketLeft", 219),
                    ']' | '}' => ("BracketRight", 221),
                    '\\' | '|' => ("Backslash", 220),
                    ';' | ':' => ("Semicolon", 186),
                    '\'' | '"' => ("Quote", 222),
                    ',' | '<' => ("Comma", 188),
                    '.' | '>' => ("Period", 190),
                    '/' | '?' => ("Slash", 191),
                    '`' | '~' => ("Backquote", 192),
                    _ => ("", if ch.is_ascii() { ch as u32 } else { 0 }),
                };
                (mapped.0.to_string(), mapped.1)
            };
            (other.to_string(), code, vk, "")
        }
        other => (other.to_string(), other.to_string(), 0, ""),
    };

    if dom_key == "Enter" && modifiers == 0 {
        let _ = ws.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "rawKeyDown",
                "key": "Enter",
                "code": "Enter",
                "windowsVirtualKeyCode": 13,
                "nativeVirtualKeyCode": 13
            }),
        )?;
        let _ = ws.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "char",
                "key": "Enter",
                "code": "Enter",
                "windowsVirtualKeyCode": 13,
                "text": "\r",
                "unmodifiedText": "\r"
            }),
        )?;
        let _ = ws.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": "Enter",
                "code": "Enter",
                "windowsVirtualKeyCode": 13
            }),
        )?;
        return Ok(());
    }

    let mut down = json!({
        "type": "keyDown",
        "key": dom_key,
        "code": dom_code,
        "windowsVirtualKeyCode": vk,
        "modifiers": modifiers
    });
    if !text.is_empty() {
        down["text"] = json!(text);
    }
    ws.call("Input.dispatchKeyEvent", down)?;
    ws.call(
        "Input.dispatchKeyEvent",
        json!({
            "type": "keyUp",
            "key": dom_key,
            "code": dom_code,
            "windowsVirtualKeyCode": vk,
            "modifiers": modifiers
        }),
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Minimal HTTP/1.1 + RFC 6455 WebSocket + RFC 3174 SHA-1 (Pure Rust)
// ---------------------------------------------------------------------------

fn cdp_http_get(port: u16, path: &str) -> Result<String> {
    cdp_http_request(port, "GET", path)
}

fn cdp_http_request(port: u16, method: &str, path: &str) -> Result<String> {
    let addr: SocketAddr = format!("127.0.0.1:{port}")
        .parse()
        .map_err(|e| Error::invalid(format!("invalid CDP address: {e}")))?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(800))
        .map_err(|e| Error::tool(format!("CDP connect 127.0.0.1:{port} failed: {e}")))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(4)));
    let req =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| Error::tool(format!("CDP HTTP write failed: {e}")))?;
    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_len: Option<usize> = None;
    let mut chunked = false;
    loop {
        let n = match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => return Err(Error::tool(format!("CDP HTTP read failed: {e}"))),
        };
        raw.extend_from_slice(&chunk[..n]);
        if header_end.is_none() {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                let end = pos + 4;
                header_end = Some(end);
                let hdr_str = String::from_utf8_lossy(&raw[..end]);
                for line in hdr_str.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("Content-Length") {
                            content_len = v.trim().parse::<usize>().ok();
                        } else if k.trim().eq_ignore_ascii_case("Transfer-Encoding")
                            && v.to_ascii_lowercase().contains("chunked")
                        {
                            chunked = true;
                        }
                    }
                }
            }
        }
        if let (Some(end), Some(clen)) = (header_end, content_len) {
            if raw.len() >= end + clen {
                raw.truncate(end + clen);
                break;
            }
        }
    }
    let text = String::from_utf8_lossy(&raw);
    let Some((headers, body)) = text.split_once("\r\n\r\n") else {
        return Err(Error::tool("malformed CDP HTTP response"));
    };
    if !headers.starts_with("HTTP/1.1 200") && !headers.starts_with("HTTP/1.0 200") {
        let status_line = headers.lines().next().unwrap_or("HTTP error");
        return Err(Error::tool(format!(
            "CDP HTTP `{path}` returned {status_line}"
        )));
    }
    if chunked {
        return Ok(decode_chunked_body(body));
    }
    Ok(body.to_string())
}

fn decode_chunked_body(body: &str) -> String {
    let bytes = body.as_bytes();
    let mut i = 0;
    let mut out = Vec::with_capacity(bytes.len());
    while i < bytes.len() {
        let Some(rel) = bytes[i..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_str = std::str::from_utf8(&bytes[i..i + rel])
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let Ok(len) = usize::from_str_radix(size_str, 16) else {
            break;
        };
        i += rel + 2;
        if len == 0 || i + len > bytes.len() {
            break;
        }
        out.extend_from_slice(&bytes[i..i + len]);
        i += len;
        if bytes.get(i..i + 2) == Some(b"\r\n") {
            i += 2;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Pure-Rust RFC 3174 SHA-1 digest used exclusively for RFC 6455
/// `Sec-WebSocket-Accept` computation.
pub(crate) fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xEFCDAB89;
    let mut h2: u32 = 0x98BADCFE;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xC3D2E1F0;

    let bit_len = (data.len() as u64) * 8;
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

pub(crate) fn websocket_accept_key(client_key_b64: &str) -> String {
    let mut input = String::with_capacity(client_key_b64.len() + 36);
    input.push_str(client_key_b64);
    input.push_str("258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let digest = sha1_digest(input.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(digest)
}

const MAX_WS_FRAME_BYTES: usize = 64 * 1024 * 1024;

struct WsClient {
    stream: TcpStream,
    buf: Vec<u8>,
    next_id: u64,
    session_id: Option<String>,
}

impl Drop for WsClient {
    fn drop(&mut self) {
        let _ = self.send_frame(0x8, &[]);
    }
}

impl WsClient {
    fn connect(ws_url: &str) -> Result<Self> {
        Self::connect_with_timeout(ws_url, Duration::from_secs(12))
    }

    fn connect_with_timeout(ws_url: &str, io_timeout: Duration) -> Result<Self> {
        let rest = ws_url
            .strip_prefix("ws://")
            .ok_or_else(|| Error::invalid(format!("unsupported WebSocket URL `{ws_url}`")))?;
        let (host_port, path) = match rest.split_once('/') {
            Some((hp, p)) => (hp, format!("/{p}")),
            None => (rest, "/".to_string()),
        };
        let addr: SocketAddr = host_port.parse().map_err(|e| {
            Error::invalid(format!("invalid CDP WebSocket address `{host_port}`: {e}"))
        })?;
        let mut stream =
            TcpStream::connect_timeout(&addr, Duration::from_secs(3)).map_err(|e| {
                Error::tool(format!(
                    "failed to connect to CDP WebSocket `{ws_url}`: {e}"
                ))
            })?;
        let _ = stream.set_read_timeout(Some(io_timeout));
        let _ = stream.set_write_timeout(Some(io_timeout));
        let _ = stream.set_nodelay(true);

        let nonce: [u8; 16] = rand::random();
        let key_b64 = base64::engine::general_purpose::STANDARD.encode(nonce);
        let expected_accept = websocket_accept_key(&key_b64);

        let handshake = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {host_port}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {key_b64}\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        stream
            .write_all(handshake.as_bytes())
            .map_err(|e| Error::tool(format!("CDP WebSocket handshake write failed: {e}")))?;

        let mut buf = Vec::with_capacity(4096);
        let mut tmp = [0u8; 1024];
        let header_end = loop {
            let n = stream
                .read(&mut tmp)
                .map_err(|e| Error::tool(format!("CDP WebSocket handshake read failed: {e}")))?;
            if n == 0 {
                return Err(Error::tool("CDP WebSocket closed during handshake"));
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            if buf.len() > 16384 {
                return Err(Error::tool("CDP WebSocket handshake headers too large"));
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]);
        if !headers.starts_with("HTTP/1.1 101") {
            return Err(Error::tool(format!(
                "CDP WebSocket upgrade rejected: {}",
                headers.lines().next().unwrap_or("unknown status")
            )));
        }
        let accept_ok = headers.lines().any(|line| {
            if let Some((k, v)) = line.split_once(':') {
                k.trim().eq_ignore_ascii_case("Sec-WebSocket-Accept") && v.trim() == expected_accept
            } else {
                false
            }
        });
        if !accept_ok {
            return Err(Error::tool("CDP WebSocket Sec-WebSocket-Accept mismatch"));
        }
        let _ = stream.set_read_timeout(Some(Duration::from_secs(12)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(12)));
        let leftover = buf[header_end..].to_vec();
        Ok(Self {
            stream,
            buf: leftover,
            next_id: 1,
            session_id: None,
        })
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let mut msg = json!({
            "id": id,
            "method": method,
            "params": params
        });
        if let Some(ref sid) = self.session_id {
            msg["sessionId"] = json!(sid);
        }
        self.send_frame(0x1, msg.to_string().as_bytes())?;
        loop {
            let text = self.recv_text_message()?;
            let val: Value = serde_json::from_str(&text)
                .map_err(|e| Error::tool(format!("invalid CDP JSON frame: {e}")))?;
            if val.get("method").and_then(Value::as_str) == Some("Page.javascriptDialogOpening") {
                let ev_sid = val.get("sessionId").and_then(Value::as_str);
                if self.session_id.as_deref() == ev_sid {
                    let dismiss_id = self.next_id;
                    self.next_id += 1;
                    let mut dismiss = json!({
                        "id": dismiss_id,
                        "method": "Page.handleJavaScriptDialog",
                        "params": { "accept": false }
                    });
                    if let Some(s) = ev_sid {
                        dismiss["sessionId"] = json!(s);
                    }
                    let _ = self.send_frame(0x1, dismiss.to_string().as_bytes());
                }
                continue;
            }
            if val.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = val.get("error") {
                    let msg = err["message"].as_str().unwrap_or("CDP error");
                    return Err(Error::tool(format!("CDP `{method}` error: {msg}")));
                }
                return Ok(val["result"].clone());
            }
        }
    }

    fn call_batch(&mut self, commands: &[(&str, Value)]) -> Result<()> {
        if commands.is_empty() {
            return Ok(());
        }
        let mut pending = std::collections::BTreeSet::new();
        for (method, params) in commands {
            let id = self.next_id;
            self.next_id += 1;
            let mut msg = json!({
                "id": id,
                "method": method,
                "params": params
            });
            if let Some(ref sid) = self.session_id {
                msg["sessionId"] = json!(sid);
            }
            self.send_frame(0x1, msg.to_string().as_bytes())?;
            pending.insert(id);
        }
        while !pending.is_empty() {
            let text = self.recv_text_message()?;
            let val: Value = serde_json::from_str(&text)
                .map_err(|e| Error::tool(format!("invalid CDP JSON frame: {e}")))?;
            if val.get("method").and_then(Value::as_str) == Some("Page.javascriptDialogOpening") {
                let ev_sid = val.get("sessionId").and_then(Value::as_str);
                if self.session_id.as_deref() == ev_sid {
                    let dismiss_id = self.next_id;
                    self.next_id += 1;
                    let mut dismiss = json!({
                        "id": dismiss_id,
                        "method": "Page.handleJavaScriptDialog",
                        "params": { "accept": false }
                    });
                    if let Some(s) = ev_sid {
                        dismiss["sessionId"] = json!(s);
                    }
                    let _ = self.send_frame(0x1, dismiss.to_string().as_bytes());
                }
                continue;
            }
            if let Some(id) = val.get("id").and_then(Value::as_u64) {
                if pending.remove(&id) {
                    if let Some(err) = val.get("error") {
                        let msg = err["message"].as_str().unwrap_or("CDP error");
                        return Err(Error::tool(format!("CDP batch command error: {msg}")));
                    }
                }
            }
        }
        Ok(())
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<()> {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | (opcode & 0x0F)); // FIN = 1
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | (len as u8)); // MASK = 1
        } else if len <= 65535 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mask: [u8; 4] = rand::random();
        frame.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i & 3]);
        }
        self.stream
            .write_all(&frame)
            .map_err(|e| Error::tool(format!("CDP WebSocket write failed: {e}")))
    }

    fn fill_at_least(&mut self, needed: usize) -> Result<()> {
        let mut tmp = [0u8; 16384];
        while self.buf.len() < needed {
            let n = self
                .stream
                .read(&mut tmp)
                .map_err(|e| Error::tool(format!("CDP WebSocket read failed: {e}")))?;
            if n == 0 {
                return Err(Error::tool("CDP WebSocket closed by browser"));
            }
            self.buf.extend_from_slice(&tmp[..n]);
        }
        Ok(())
    }

    fn recv_raw_frame(&mut self) -> Result<(bool, u8, Vec<u8>)> {
        self.fill_at_least(2)?;
        let b0 = self.buf[0];
        let b1 = self.buf[1];
        let fin = (b0 & 0x80) != 0;
        let opcode = b0 & 0x0F;
        let masked = (b1 & 0x80) != 0;
        let mut header_len = 2usize;
        let len_code = (b1 & 0x7F) as usize;
        let payload_len = if len_code < 126 {
            len_code
        } else if len_code == 126 {
            header_len += 2;
            self.fill_at_least(header_len)?;
            u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize
        } else {
            header_len += 8;
            self.fill_at_least(header_len)?;
            u64::from_be_bytes([
                self.buf[2],
                self.buf[3],
                self.buf[4],
                self.buf[5],
                self.buf[6],
                self.buf[7],
                self.buf[8],
                self.buf[9],
            ]) as usize
        };
        if payload_len > MAX_WS_FRAME_BYTES {
            return Err(Error::tool(format!(
                "CDP WebSocket frame exceeded maximum allowed size ({payload_len} bytes)"
            )));
        }
        let mask_offset = header_len;
        if masked {
            header_len += 4;
        }
        let total = header_len + payload_len;
        self.fill_at_least(total)?;
        let mut payload = self.buf[header_len..total].to_vec();
        if masked {
            let mask = [
                self.buf[mask_offset],
                self.buf[mask_offset + 1],
                self.buf[mask_offset + 2],
                self.buf[mask_offset + 3],
            ];
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i & 3];
            }
        }
        self.buf.drain(..total);
        Ok((fin, opcode, payload))
    }

    fn recv_text_message(&mut self) -> Result<String> {
        let mut message = Vec::new();
        loop {
            let (fin, opcode, payload) = self.recv_raw_frame()?;
            match opcode {
                0x0..=0x2 => {
                    message.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(message).map_err(|e| {
                            Error::tool(format!("CDP WebSocket frame was not valid UTF-8: {e}"))
                        });
                    }
                }
                0x9 => {
                    // Ping -> Pong
                    let _ = self.send_frame(0xA, &payload);
                }
                0xA => {
                    // Pong -> ignore
                }
                0x8 => {
                    return Err(Error::tool("CDP WebSocket closed by peer"));
                }
                _ => {}
            }
        }
    }
}

#[doc(hidden)]
pub fn spawn_headless_devtools_active_port_for_test(
    url: &str,
) -> Result<(std::process::Child, PathBuf, u16)> {
    let bin = find_chrome_binary().ok_or_else(|| Error::NotFound("no browser binary".into()))?;
    let dir = short_cdp_profile_dir_for(&bin, 0);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let mut cmd = std::process::Command::new(&bin);
    cmd.arg("--remote-debugging-port=0")
        .arg("--remote-allow-origins=*")
        .arg(format!("--user-data-dir={}", dir.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--headless=new")
        .arg("--disable-gpu")
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    if unsafe { libc::geteuid() } == 0 {
        cmd.arg("--no-sandbox").arg("--disable-dev-shm-usage");
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| Error::tool(format!("failed to spawn test browser: {e}")))?;
    let dt_file = dir.join("DevToolsActivePort");
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if dt_file.is_file() {
            if let Some((port, _)) = probe_devtools_active_port(&dir) {
                return Ok((child, dir, port));
            }
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
    Err(Error::tool(
        "test browser `--remote-debugging-port=0` did not produce a live DevToolsActivePort within 15s",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6455_websocket_accept_key_matches_spec_test_vector() {
        // RFC 6455 Section 1.3 standard test vector:
        // Key: "dGhlIHNhbXBsZSBub25jZQ==" -> Accept: "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        assert_eq!(
            websocket_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn short_cdp_profile_dir_fits_well_below_unix_sun_path_limit() {
        let dir = short_cdp_profile_dir(19222);
        let sock = dir.join("SingletonSocket");
        assert!(
            sock.display().to_string().len() < 80,
            "SingletonSocket path must stay below 104 bytes: {}",
            sock.display()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn url_encode_and_chunked_decoding_and_ws_url_redaction_work() {
        let encoded = url_encode_query_value("https://example.com/a b#frag\r\nX-Evil: 1");
        assert!(!encoded.contains('\r') && !encoded.contains('\n') && !encoded.contains(' '));
        assert!(encoded.contains("%20") && encoded.contains("%23"));

        let decoded = decode_chunked_body("5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n");
        assert_eq!(decoded, "hello world");

        let tab = BrowserTab {
            id: "T1".into(),
            title: "Test".into(),
            url: "https://example.com".into(),
            ws_url: "ws://127.0.0.1:9222/devtools/page/T1".into(),
        };
        let serialized = serde_json::to_string(&tab).unwrap();
        assert!(
            !serialized.contains("ws://"),
            "ws_url must not leak to serialized model payload: {serialized}"
        );
    }
}
