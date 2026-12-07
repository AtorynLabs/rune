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

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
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

const CDP_WS_IO_TIMEOUT: Duration = Duration::from_secs(30);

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_context_id: Option<String>,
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
struct ProfileRoute {
    port: u16,
    user_data_dir: Option<PathBuf>,
    profile_dir: Option<String>,
    browser_context_id: Option<String>,
    owned_tab_ids: HashSet<String>,
    last_tab_id: Option<String>,
}

struct CdpBrowserSession {
    port: u16,
    browser_ws_url: Option<String>,
    pooled_ws: Option<Arc<Mutex<WsClient>>>,
    tab_sessions: HashMap<String, String>,
    direct_tab_ws: HashMap<String, Arc<Mutex<WsClient>>>,
    is_user_attached: bool,
    last_tab_id: Option<String>,
    pid: Option<u32>,
    owned_port: Option<u16>,
    owned_data_dir: Option<PathBuf>,
    cleanup_data_dir: bool,
    user_data_dir: Option<PathBuf>,
    browser_label: Option<String>,
}

impl CdpBrowserSession {
    fn new(port: u16) -> Self {
        Self {
            port,
            browser_ws_url: None,
            pooled_ws: None,
            tab_sessions: HashMap::new(),
            direct_tab_ws: HashMap::new(),
            is_user_attached: false,
            last_tab_id: None,
            pid: None,
            owned_port: None,
            owned_data_dir: None,
            cleanup_data_dir: false,
            user_data_dir: None,
            browser_label: None,
        }
    }
}

#[derive(Default)]
struct CdpRegistry {
    sessions: HashMap<u16, CdpBrowserSession>,
    active_port: Option<u16>,
    profile_routes: HashMap<String, ProfileRoute>,
}

static CDP_REGISTRY: OnceLock<Mutex<CdpRegistry>> = OnceLock::new();

fn registry() -> &'static Mutex<CdpRegistry> {
    CDP_REGISTRY.get_or_init(|| Mutex::new(CdpRegistry::default()))
}

fn paths_same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn normalize_profile_key(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("rune-") || lower.starts_with("rune:") {
        return format!("rune:{}", sanitize_profile_slug(t));
    }
    lower
}

fn tcp_alive(port: u16, timeout_ms: u64) -> bool {
    let Ok(addr) = format!("127.0.0.1:{port}").parse::<SocketAddr>() else {
        return false;
    };
    TcpStream::connect_timeout(&addr, Duration::from_millis(timeout_ms)).is_ok()
}

fn port_alive(port: u16, has_bws: bool) -> bool {
    if has_bws {
        tcp_alive(port, 350)
    } else {
        cdp_http_get(port, "/json/version").is_ok()
    }
}

pub fn active_cdp_port() -> Option<u16> {
    active_cdp_port_for_profile(None)
}

pub fn active_cdp_port_for_profile(profile: Option<&str>) -> Option<u16> {
    if let Some(raw) = profile.map(str::trim).filter(|s| !s.is_empty()) {
        let pk = normalize_profile_key(raw);
        let candidate = {
            let g = crate::panic::lock(registry());
            g.profile_routes.get(&pk).and_then(|r| {
                g.sessions
                    .get(&r.port)
                    .map(|s| (r.port, s.browser_ws_url.is_some() || s.pooled_ws.is_some()))
            })
        };
        if let Some((port, has_bws)) = candidate {
            if port_alive(port, has_bws) {
                return Some(port);
            }
        }
        return None;
    }

    let (active, candidates) = {
        let g = crate::panic::lock(registry());
        let active = g.active_port.and_then(|p| {
            g.sessions
                .get(&p)
                .map(|s| (p, s.browser_ws_url.is_some() || s.pooled_ws.is_some()))
        });
        let others: Vec<(u16, bool)> = g
            .sessions
            .values()
            .map(|s| (s.port, s.browser_ws_url.is_some() || s.pooled_ws.is_some()))
            .collect();
        (active, others)
    };
    if let Some((p, has_bws)) = active {
        if port_alive(p, has_bws) {
            return Some(p);
        }
    }
    for (p, has_bws) in candidates {
        if port_alive(p, has_bws) {
            return Some(p);
        }
    }
    None
}

pub fn set_active_cdp(port: u16, tab_id: Option<String>, pid: Option<u32>) {
    let mut guard = crate::panic::lock(registry());
    guard.active_port = Some(port);
    let sess = guard
        .sessions
        .entry(port)
        .or_insert_with(|| CdpBrowserSession::new(port));
    if tab_id.is_some() {
        sess.last_tab_id = tab_id;
    }
    if pid.is_some() {
        sess.pid = pid;
    }
}

fn set_attached_browser_ws(
    port: u16,
    ws_url: String,
    tab_id: Option<String>,
    user_attached: bool,
    user_data_dir: Option<PathBuf>,
    browser_label: Option<String>,
) {
    let mut guard = crate::panic::lock(registry());
    guard.active_port = Some(port);
    let sess = guard
        .sessions
        .entry(port)
        .or_insert_with(|| CdpBrowserSession::new(port));
    if sess.browser_ws_url.as_deref() != Some(ws_url.as_str()) {
        sess.browser_ws_url = Some(ws_url);
        sess.pooled_ws = None;
        sess.tab_sessions.clear();
    }
    if user_attached {
        sess.is_user_attached = true;
        sess.pid = None;
        sess.owned_port = None;
        sess.owned_data_dir = None;
        sess.cleanup_data_dir = false;
    }
    if let Some(tid) = tab_id {
        sess.last_tab_id = Some(tid);
    }
    if let Some(dir) = user_data_dir {
        sess.user_data_dir = Some(dir);
    }
    if let Some(lbl) = browser_label {
        sess.browser_label = Some(lbl);
    }
}

fn set_owned_cdp(
    port: u16,
    tab_id: Option<String>,
    pid: u32,
    data_dir: PathBuf,
    cleanup_data_dir: bool,
    browser_ws_url: Option<String>,
) {
    let mut guard = crate::panic::lock(registry());
    guard.active_port = Some(port);
    let sess = guard
        .sessions
        .entry(port)
        .or_insert_with(|| CdpBrowserSession::new(port));
    if sess.browser_ws_url != browser_ws_url {
        sess.browser_ws_url = browser_ws_url;
        sess.pooled_ws = None;
        sess.tab_sessions.clear();
    }
    sess.direct_tab_ws.clear();
    sess.is_user_attached = false;
    sess.last_tab_id = tab_id;
    sess.pid = Some(pid);
    sess.owned_port = Some(port);
    sess.owned_data_dir = Some(data_dir.clone());
    sess.user_data_dir = Some(data_dir);
    sess.cleanup_data_dir = cleanup_data_dir;
}

fn browser_ws_for_port(port: u16) -> Option<(String, bool)> {
    let g = crate::panic::lock(registry());
    g.sessions
        .get(&port)
        .and_then(|s| s.browser_ws_url.clone().map(|u| (u, s.is_user_attached)))
}

fn has_browser_ws(port: u16) -> bool {
    let g = crate::panic::lock(registry());
    g.sessions
        .get(&port)
        .is_some_and(|s| s.browser_ws_url.is_some())
}

fn registry_has_session(port: u16) -> bool {
    let g = crate::panic::lock(registry());
    g.sessions.contains_key(&port)
}

fn record_profile_route(
    raw_profile: &str,
    port: u16,
    user_data_dir: Option<PathBuf>,
    profile_dir: Option<String>,
    browser_context_id: Option<String>,
    tab_id: Option<String>,
) {
    let pk = normalize_profile_key(raw_profile);
    if pk.is_empty() {
        return;
    }
    let mut guard = crate::panic::lock(registry());
    let route = guard.profile_routes.entry(pk).or_default();
    if route.port != port {
        route.port = port;
        route.owned_tab_ids.clear();
        route.last_tab_id = None;
        route.browser_context_id = None;
    }
    if user_data_dir.is_some() {
        route.user_data_dir = user_data_dir;
    }
    if profile_dir.is_some() {
        route.profile_dir = profile_dir;
    }
    if let Some(bcid) = browser_context_id.filter(|s| !s.is_empty()) {
        route.browser_context_id = Some(bcid);
    }
    if let Some(tid) = tab_id.filter(|s| !s.is_empty()) {
        route.owned_tab_ids.insert(tid.clone());
        route.last_tab_id = Some(tid);
    }
}

fn clear_active_tab(port: u16, closed_id: &str) {
    let mut guard = crate::panic::lock(registry());
    if let Some(sess) = guard.sessions.get_mut(&port) {
        if sess.last_tab_id.as_deref() == Some(closed_id) {
            sess.last_tab_id = None;
        }
        sess.tab_sessions.remove(closed_id);
        sess.direct_tab_ws.remove(closed_id);
    }
    for route in guard.profile_routes.values_mut() {
        if route.port == port {
            route.owned_tab_ids.remove(closed_id);
            if route.last_tab_id.as_deref() == Some(closed_id) {
                route.last_tab_id = route.owned_tab_ids.iter().next().cloned();
            }
        }
    }
}

struct RemovedCdpSession {
    owned_pid: Option<u32>,
    cleanup_dir: Option<PathBuf>,
    is_user_attached: bool,
    pooled_ws: Option<Arc<Mutex<WsClient>>>,
    direct_tab_ws: HashMap<String, Arc<Mutex<WsClient>>>,
}

fn take_owned_cdp_for_port(port: u16) -> RemovedCdpSession {
    let mut guard = crate::panic::lock(registry());
    guard.profile_routes.retain(|_, r| r.port != port);
    let removed = guard.sessions.remove(&port);
    if guard.active_port == Some(port) {
        guard.active_port = guard.sessions.keys().copied().next();
    }
    match removed {
        Some(mut sess) => {
            let is_user = sess.is_user_attached;
            let pid = if sess.owned_port == Some(port) && !is_user {
                sess.pid.take()
            } else {
                None
            };
            let dir = if sess.owned_port == Some(port) && sess.cleanup_data_dir {
                sess.owned_data_dir.take()
            } else {
                None
            };
            RemovedCdpSession {
                owned_pid: pid,
                cleanup_dir: dir,
                is_user_attached: is_user,
                pooled_ws: sess.pooled_ws.take(),
                direct_tab_ws: std::mem::take(&mut sess.direct_tab_ws),
            }
        }
        None => RemovedCdpSession {
            owned_pid: None,
            cleanup_dir: None,
            is_user_attached: false,
            pooled_ws: None,
            direct_tab_ws: HashMap::new(),
        },
    }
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

fn probe_devtools_active_port_for_port(target_port: u16) -> Option<(PathBuf, String)> {
    for browser in discover_browsers() {
        if let Some(ref udir) = browser.user_data_dir {
            if let Some((p, ws)) = probe_devtools_active_port(udir) {
                if p == target_port {
                    return Some((udir.clone(), ws));
                }
            }
        }
    }
    if let Some(root) = rune_persistent_profiles_root() {
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    if let Some((port, ws)) = probe_devtools_active_port(&p) {
                        if port == target_port {
                            return Some((p, ws));
                        }
                    }
                }
            }
        }
    }
    None
}

fn resolve_cdp_port(explicit: Option<u16>) -> Result<u16> {
    resolve_cdp_port_for_profile(explicit, None)
}

fn resolve_cdp_port_for_profile(explicit: Option<u16>, profile: Option<&str>) -> Result<u16> {
    if let Some(p) = explicit {
        if browser_ws_for_port(p).is_some() && tcp_alive(p, 400) {
            return Ok(p);
        }
        if let Some((dir, ws_url)) = probe_devtools_active_port_for_port(p) {
            set_attached_browser_ws(p, ws_url, None, true, Some(dir), None);
            return Ok(p);
        }
        if let Ok(ver_json) = cdp_http_get(p, "/json/version") {
            let bws = serde_json::from_str::<Value>(&ver_json)
                .ok()
                .and_then(|v| v["webSocketDebuggerUrl"].as_str().map(str::to_string))
                .filter(|u| u.starts_with("ws://"));
            if let Some(ws_url) = bws {
                set_attached_browser_ws(p, ws_url, None, false, None, None);
            } else {
                set_active_cdp(p, None, None);
            }
            return Ok(p);
        }
        return Err(Error::NotFound(format!(
            "no browser DevTools endpoint is listening on 127.0.0.1:{p}. Call `launch_chrome` first."
        )));
    }

    if let Some(raw_prof) = profile.map(str::trim).filter(|s| !s.is_empty()) {
        let pk = normalize_profile_key(raw_prof);
        let route_info = {
            let g = crate::panic::lock(registry());
            g.profile_routes.get(&pk).map(|r| {
                let has_bws = g
                    .sessions
                    .get(&r.port)
                    .is_some_and(|s| s.browser_ws_url.is_some() || s.pooled_ws.is_some());
                (
                    r.port,
                    has_bws,
                    r.user_data_dir.clone(),
                    r.profile_dir.clone(),
                )
            })
        };
        if let Some((port, has_bws, udir, pdir)) = route_info {
            if port_alive(port, has_bws) {
                return Ok(port);
            }
            if let Some(ref dir) = udir {
                if let Some((new_port, new_ws)) = probe_devtools_active_port(dir) {
                    let is_user = !(raw_prof.to_ascii_lowercase().starts_with("rune-")
                        || raw_prof.to_ascii_lowercase().starts_with("rune:"));
                    set_attached_browser_ws(
                        new_port,
                        new_ws,
                        None,
                        is_user,
                        Some(dir.clone()),
                        None,
                    );
                    record_profile_route(raw_prof, new_port, Some(dir.clone()), pdir, None, None);
                    return Ok(new_port);
                }
            }
            let pdir_note = pdir
                .as_deref()
                .map(|d| format!(" (profile directory `{d}`)"))
                .unwrap_or_default();
            return Err(Error::NotFound(format!(
                "browser CDP session for `chrome_profile` `{raw_prof}`{pdir_note} on 127.0.0.1:{port} is no longer running. Call `launch_chrome` with `chrome_profile: \"{raw_prof}\"` to reopen or re-attach."
            )));
        }
        let raw_lower = raw_prof.to_ascii_lowercase();
        if raw_lower.starts_with("rune-") || raw_lower.starts_with("rune:") {
            if let Some(root) = rune_persistent_profiles_root() {
                let dir = root.join(sanitize_profile_slug(raw_prof));
                if dir.is_dir() {
                    if let Some(port) = find_live_session_for_rune_dir(&pk, &dir) {
                        record_profile_route(raw_prof, port, Some(dir), None, None, None);
                        return Ok(port);
                    }
                }
            }
        }
        return Err(Error::NotFound(format!(
            "no active browser CDP session found for `chrome_profile` `{raw_prof}`. Call `launch_chrome` with `chrome_profile: \"{raw_prof}\"` first."
        )));
    }

    if let Some(p) = active_cdp_port_for_profile(None) {
        return Ok(p);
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

    let rune_root = rune_persistent_profiles_root();
    for proc_info in super::linux::scan_running_browser_processes() {
        let Some(udir) = proc_info.user_data_dir else {
            continue;
        };
        if rune_root.as_ref().is_some_and(|r| udir.starts_with(r)) {
            continue;
        }
        if out.iter().any(|b| {
            b.user_data_dir
                .as_ref()
                .is_some_and(|d| paths_same_dir(d, &udir))
        }) {
            continue;
        }
        let (kind, display_name, inspect_url) = browser_spec_for_executable(&proc_info.executable);
        out.push(BrowserInstall {
            kind,
            display_name,
            inspect_url,
            executable: proc_info.executable,
            user_data_dir: Some(udir),
        });
    }
    out
}

fn browser_spec_for_executable(exe: &str) -> (&'static str, &'static str, &'static str) {
    let lower = exe.to_ascii_lowercase();
    if lower.contains("brave") {
        ("brave", "Brave", "brave://inspect/#remote-debugging")
    } else if lower.contains("edge") || lower.contains("msedge") {
        ("edge", "Microsoft Edge", "edge://inspect/#remote-debugging")
    } else if lower.contains("vivaldi") {
        ("vivaldi", "Vivaldi", "vivaldi://inspect/#remote-debugging")
    } else if lower.contains("chromium") {
        ("chromium", "Chromium", "chrome://inspect/#remote-debugging")
    } else {
        (
            "chrome",
            "Google Chrome",
            "chrome://inspect/#remote-debugging",
        )
    }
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

fn profiles_in_user_data_dir(
    data_dir: &Path,
    browser_name: &str,
    live_ready: bool,
) -> Vec<ChromeProfile> {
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
                        browser: browser_name.to_string(),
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
                return b_profiles;
            }
        }
    }
    Vec::new()
}

/// Enumerate local Chromium-family profiles (`Google Chrome`, `Brave`, `Microsoft Edge`,
/// `Chromium`, `Vivaldi`) with live remote-debugging readiness, plus persistent
/// Rune profiles (`rune-*`).
pub fn list_chrome_profiles() -> Vec<ChromeProfile> {
    let mut all = Vec::new();
    let running = super::linux::scan_running_browser_processes();
    for browser in discover_browsers() {
        let Some(ref data_dir) = browser.user_data_dir else {
            continue;
        };
        let live_ready = probe_devtools_active_port(data_dir).is_some();
        let b_profiles = profiles_in_user_data_dir(data_dir, browser.display_name, live_ready);
        if !b_profiles.is_empty() {
            all.extend(b_profiles);
        } else if live_ready {
            let dir_name = running
                .iter()
                .find(|r| {
                    r.user_data_dir
                        .as_ref()
                        .is_some_and(|d| paths_same_dir(d, data_dir))
                })
                .and_then(|r| r.profile_directory.clone())
                .unwrap_or_else(|| "Default".to_string());
            let label = data_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&dir_name)
                .to_string();
            all.push(ChromeProfile {
                browser: browser.display_name.to_string(),
                directory: dir_name,
                name: label,
                email: None,
                live_attach_ready: true,
            });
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

fn get_or_connect_browser_ws(port: u16) -> Result<(Arc<Mutex<WsClient>>, bool, Option<PathBuf>)> {
    let (existing, bws_url, udir, label) = {
        let g = crate::panic::lock(registry());
        let sess = g.sessions.get(&port).ok_or_else(|| {
            Error::NotFound(format!("no active browser CDP session on 127.0.0.1:{port}"))
        })?;
        (
            sess.pooled_ws.clone(),
            sess.browser_ws_url.clone(),
            sess.user_data_dir.clone(),
            sess.browser_label.clone(),
        )
    };
    if let Some(ws_arc) = existing {
        return Ok((ws_arc, true, udir));
    }
    let url = bws_url.ok_or_else(|| {
        let lbl = label.as_deref().unwrap_or("browser");
        Error::NotFound(format!(
            "no {lbl} WebSocket URL recorded for CDP port {port}"
        ))
    })?;
    let ws = WsClient::connect_with_timeout(&url, CDP_WS_IO_TIMEOUT)?;
    let new_arc = Arc::new(Mutex::new(ws));
    let mut g = crate::panic::lock(registry());
    if let Some(sess) = g.sessions.get_mut(&port) {
        if let Some(ref race_winner) = sess.pooled_ws {
            return Ok((Arc::clone(race_winner), true, sess.user_data_dir.clone()));
        }
        sess.pooled_ws = Some(Arc::clone(&new_arc));
    }
    Ok((new_arc, false, udir))
}

fn evict_pooled_browser_ws(port: u16, ws_arc: &Arc<Mutex<WsClient>>, refresh_dir: Option<&Path>) {
    let mut g = crate::panic::lock(registry());
    if let Some(sess) = g.sessions.get_mut(&port) {
        if sess
            .pooled_ws
            .as_ref()
            .is_some_and(|cur| Arc::ptr_eq(cur, ws_arc))
        {
            sess.pooled_ws = None;
            sess.tab_sessions.clear();
            if let Some(dir) = refresh_dir {
                if let Some((new_port, new_ws)) = probe_devtools_active_port(dir) {
                    if new_port == port {
                        sess.browser_ws_url = Some(new_ws);
                    }
                }
            }
        }
    }
}

fn browser_ws_call(port: u16, method: &str, params: Value) -> Result<Value> {
    for attempt in 0..2 {
        let (ws_arc, was_reused, udir) = get_or_connect_browser_ws(port)?;
        let (res, poisoned) = {
            let mut ws = crate::panic::lock(&ws_arc);
            let r = ws.call_on(None, method, params.clone());
            let p = ws.poisoned;
            (r, p)
        };
        match res {
            Ok(val) => return Ok(val),
            Err(err) => {
                if poisoned {
                    evict_pooled_browser_ws(port, &ws_arc, udir.as_deref());
                    if was_reused && attempt == 0 {
                        continue;
                    }
                }
                return Err(err);
            }
        }
    }
    unreachable!()
}

fn is_stale_session_error(err: &Error) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("session with given id not found")
        || msg.contains("session not found")
        || msg.contains("no target with given id")
        || msg.contains("target closed")
        || msg.contains("cannot find context with specified id")
        || msg.contains("execution context was destroyed")
        || msg.contains("inspected target navigated or closed")
        || msg.contains("no session with given id")
}

fn get_or_connect_direct_tab_ws(
    port: u16,
    tab: &BrowserTab,
) -> Result<(Arc<Mutex<WsClient>>, bool)> {
    let existing = {
        let g = crate::panic::lock(registry());
        g.sessions
            .get(&port)
            .and_then(|s| s.direct_tab_ws.get(&tab.id).cloned())
    };
    if let Some(ws_arc) = existing {
        return Ok((ws_arc, true));
    }
    let ws_url = if !tab.ws_url.is_empty() {
        tab.ws_url.clone()
    } else {
        list_tabs_on_port(port)?
            .into_iter()
            .find(|t| t.id == tab.id)
            .map(|t| t.ws_url)
            .filter(|u| !u.is_empty())
            .ok_or_else(|| {
                Error::NotFound(format!(
                    "tab `{}` has no WebSocket URL on port {port}",
                    tab.id
                ))
            })?
    };
    let ws = WsClient::connect_with_timeout(&ws_url, CDP_WS_IO_TIMEOUT)?;
    let new_arc = Arc::new(Mutex::new(ws));
    let mut g = crate::panic::lock(registry());
    let sess = g
        .sessions
        .entry(port)
        .or_insert_with(|| CdpBrowserSession::new(port));
    if let Some(race_winner) = sess.direct_tab_ws.get(&tab.id) {
        return Ok((Arc::clone(race_winner), true));
    }
    sess.direct_tab_ws
        .insert(tab.id.clone(), Arc::clone(&new_arc));
    Ok((new_arc, false))
}

fn evict_direct_tab_ws(port: u16, tab_id: &str, ws_arc: &Arc<Mutex<WsClient>>) {
    let mut g = crate::panic::lock(registry());
    if let Some(sess) = g.sessions.get_mut(&port) {
        if sess
            .direct_tab_ws
            .get(tab_id)
            .is_some_and(|cur| Arc::ptr_eq(cur, ws_arc))
        {
            sess.direct_tab_ws.remove(tab_id);
        }
    }
}

fn tab_session_call(port: u16, tab: &BrowserTab, method: &str, params: Value) -> Result<Value> {
    if has_browser_ws(port) {
        for attempt in 0..2 {
            let (ws_arc, was_reused, udir) = get_or_connect_browser_ws(port)?;
            let cached_sid = {
                let g = crate::panic::lock(registry());
                g.sessions
                    .get(&port)
                    .and_then(|s| s.tab_sessions.get(&tab.id).cloned())
            };
            let mut updated_sid: Option<String> = None;
            let mut dropped_sid = false;
            let (res, poisoned) = {
                let mut ws = crate::panic::lock(&ws_arc);
                let mut was_cached = cached_sid.is_some();
                let mut sid_res: Result<String> = match cached_sid {
                    Some(s) => Ok(s),
                    None => ws
                        .call_on(
                            None,
                            "Target.attachToTarget",
                            json!({ "targetId": tab.id, "flatten": true }),
                        )
                        .and_then(|attach| {
                            let s = attach["sessionId"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .ok_or_else(|| {
                                    Error::tool("CDP Target.attachToTarget returned no sessionId")
                                })?
                                .to_string();
                            updated_sid = Some(s.clone());
                            Ok(s)
                        }),
                };
                let call_res = match sid_res {
                    Ok(ref sid) => match ws.call_on(Some(sid), method, params.clone()) {
                        Ok(v) => Ok(v),
                        Err(err) if !ws.poisoned && was_cached && is_stale_session_error(&err) => {
                            dropped_sid = true;
                            was_cached = false;
                            sid_res = ws
                                .call_on(
                                    None,
                                    "Target.attachToTarget",
                                    json!({ "targetId": tab.id, "flatten": true }),
                                )
                                .and_then(|attach| {
                                    let s = attach["sessionId"]
                                        .as_str()
                                        .filter(|s| !s.is_empty())
                                        .ok_or_else(|| {
                                            Error::tool(
                                                "CDP Target.attachToTarget returned no sessionId",
                                            )
                                        })?
                                        .to_string();
                                    updated_sid = Some(s.clone());
                                    Ok(s)
                                });
                            match sid_res {
                                Ok(ref fresh_sid) => {
                                    ws.call_on(Some(fresh_sid), method, params.clone())
                                }
                                Err(attach_err) => Err(attach_err),
                            }
                        }
                        Err(err) => Err(err),
                    },
                    Err(attach_err) => Err(attach_err),
                };
                (call_res, ws.poisoned)
            };
            if poisoned {
                evict_pooled_browser_ws(port, &ws_arc, udir.as_deref());
                if was_reused && attempt == 0 {
                    continue;
                }
            } else {
                let mut g = crate::panic::lock(registry());
                if let Some(sess) = g.sessions.get_mut(&port) {
                    if let Some(ns) = updated_sid {
                        sess.tab_sessions.insert(tab.id.clone(), ns);
                    } else if dropped_sid {
                        sess.tab_sessions.remove(&tab.id);
                    }
                }
            }
            return res;
        }
        unreachable!()
    }

    let mut cur_tab = tab.clone();
    for attempt in 0..2 {
        let (ws_arc, was_reused) = get_or_connect_direct_tab_ws(port, &cur_tab)?;
        let (res, poisoned) = {
            let mut ws = crate::panic::lock(&ws_arc);
            let r = ws.call_on(None, method, params.clone());
            let p = ws.poisoned;
            (r, p)
        };
        match res {
            Ok(v) => return Ok(v),
            Err(err) => {
                if poisoned {
                    evict_direct_tab_ws(port, &cur_tab.id, &ws_arc);
                    if was_reused && attempt == 0 {
                        cur_tab.ws_url.clear();
                        continue;
                    }
                }
                return Err(err);
            }
        }
    }
    unreachable!()
}

fn tab_session_call_batch(port: u16, tab: &BrowserTab, commands: &[(&str, Value)]) -> Result<()> {
    if commands.is_empty() {
        return Ok(());
    }
    if has_browser_ws(port) {
        for attempt in 0..2 {
            let (ws_arc, was_reused, udir) = get_or_connect_browser_ws(port)?;
            let cached_sid = {
                let g = crate::panic::lock(registry());
                g.sessions
                    .get(&port)
                    .and_then(|s| s.tab_sessions.get(&tab.id).cloned())
            };
            let mut updated_sid: Option<String> = None;
            let mut dropped_sid = false;
            let (res, poisoned) = {
                let mut ws = crate::panic::lock(&ws_arc);
                let was_cached = cached_sid.is_some();
                let sid_res: Result<String> = match cached_sid {
                    Some(s) => Ok(s),
                    None => ws
                        .call_on(
                            None,
                            "Target.attachToTarget",
                            json!({ "targetId": tab.id, "flatten": true }),
                        )
                        .and_then(|attach| {
                            let s = attach["sessionId"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .ok_or_else(|| {
                                    Error::tool("CDP Target.attachToTarget returned no sessionId")
                                })?
                                .to_string();
                            updated_sid = Some(s.clone());
                            Ok(s)
                        }),
                };
                let batch_res = match sid_res {
                    Ok(ref sid) => match ws.call_batch_on(Some(sid), commands) {
                        Ok(()) => Ok(()),
                        Err(err) if !ws.poisoned && was_cached && is_stale_session_error(&err) => {
                            dropped_sid = true;
                            match ws.call_on(
                                None,
                                "Target.attachToTarget",
                                json!({ "targetId": tab.id, "flatten": true }),
                            ) {
                                Ok(attach) => match attach["sessionId"]
                                    .as_str()
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string)
                                {
                                    Some(fresh_sid) => {
                                        updated_sid = Some(fresh_sid.clone());
                                        ws.call_batch_on(Some(&fresh_sid), commands)
                                    }
                                    None => Err(Error::tool(
                                        "CDP Target.attachToTarget returned no sessionId",
                                    )),
                                },
                                Err(attach_err) => Err(attach_err),
                            }
                        }
                        Err(err) => Err(err),
                    },
                    Err(attach_err) => Err(attach_err),
                };
                (batch_res, ws.poisoned)
            };
            if poisoned {
                evict_pooled_browser_ws(port, &ws_arc, udir.as_deref());
                if was_reused && attempt == 0 {
                    continue;
                }
            } else {
                let mut g = crate::panic::lock(registry());
                if let Some(sess) = g.sessions.get_mut(&port) {
                    if let Some(ns) = updated_sid {
                        sess.tab_sessions.insert(tab.id.clone(), ns);
                    } else if dropped_sid {
                        sess.tab_sessions.remove(&tab.id);
                    }
                }
            }
            return res;
        }
        unreachable!()
    }

    let mut cur_tab = tab.clone();
    for attempt in 0..2 {
        let (ws_arc, was_reused) = get_or_connect_direct_tab_ws(port, &cur_tab)?;
        let (res, poisoned) = {
            let mut ws = crate::panic::lock(&ws_arc);
            let r = ws.call_batch_on(None, commands);
            let p = ws.poisoned;
            (r, p)
        };
        match res {
            Ok(()) => return Ok(()),
            Err(err) => {
                if poisoned {
                    evict_direct_tab_ws(port, &cur_tab.id, &ws_arc);
                    if was_reused && attempt == 0 {
                        cur_tab.ws_url.clear();
                        continue;
                    }
                }
                return Err(err);
            }
        }
    }
    unreachable!()
}

fn other_profile_ownership_on_port(
    port: u16,
    current_pk: &str,
) -> (HashSet<String>, HashSet<String>) {
    let g = crate::panic::lock(registry());
    let mut other_tabs = HashSet::new();
    let mut other_bcids = HashSet::new();
    for (k, route) in &g.profile_routes {
        if route.port == port && k != current_pk {
            other_tabs.extend(route.owned_tab_ids.iter().cloned());
            if let Some(ref bcid) = route.browser_context_id {
                other_bcids.insert(bcid.clone());
            }
        }
    }
    (other_tabs, other_bcids)
}

fn filter_tabs_for_profile(
    port: u16,
    tabs: Vec<BrowserTab>,
    profile: Option<&str>,
) -> Vec<BrowserTab> {
    let Some(raw_prof) = profile.map(str::trim).filter(|s| !s.is_empty()) else {
        return tabs;
    };
    let pk = normalize_profile_key(raw_prof);
    let (route_opt, other_tabs, other_bcids) = {
        let g = crate::panic::lock(registry());
        let route_opt = g.profile_routes.get(&pk).cloned();
        let mut other_tabs = HashSet::new();
        let mut other_bcids = HashSet::new();
        for (k, r) in &g.profile_routes {
            if r.port == port && k != &pk {
                other_tabs.extend(r.owned_tab_ids.iter().cloned());
                if let Some(ref b) = r.browser_context_id {
                    other_bcids.insert(b.clone());
                }
            }
        }
        (route_opt, other_tabs, other_bcids)
    };
    let Some(route) = route_opt else {
        return tabs
            .into_iter()
            .filter(|t| !other_tabs.contains(&t.id))
            .collect();
    };
    if route.port != port {
        return Vec::new();
    }
    let has_distinct_bcid = route
        .browser_context_id
        .as_ref()
        .is_some_and(|b| !other_bcids.contains(b));

    if !route.owned_tab_ids.is_empty() {
        tabs.into_iter()
            .filter(|t| {
                route.owned_tab_ids.contains(&t.id)
                    || (has_distinct_bcid
                        && !other_tabs.contains(&t.id)
                        && t.browser_context_id.as_deref() == route.browser_context_id.as_deref())
            })
            .collect()
    } else if has_distinct_bcid {
        tabs.into_iter()
            .filter(|t| {
                !other_tabs.contains(&t.id)
                    && t.browser_context_id.as_deref() == route.browser_context_id.as_deref()
            })
            .collect()
    } else {
        tabs.into_iter()
            .filter(|t| !other_tabs.contains(&t.id))
            .collect()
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
    attach_devtools_active_port_dir_for_profile(
        user_data_dir,
        browser_label,
        None,
        None,
        None,
        url,
        user_owned,
    )
}

pub fn attach_devtools_active_port_dir_for_profile(
    user_data_dir: &Path,
    browser_label: &str,
    browser_executable: Option<&str>,
    matched_profile_dir: Option<&str>,
    profile_key: Option<&str>,
    url: Option<&str>,
    user_owned: bool,
) -> Result<LaunchReport> {
    let (port, ws_url) = probe_devtools_active_port(user_data_dir).ok_or_else(|| {
        Error::NotFound(format!(
            "no live `DevToolsActivePort` endpoint found in `{}`",
            user_data_dir.display()
        ))
    })?;

    let had_existing_session = registry_has_session(port);
    set_attached_browser_ws(
        port,
        ws_url.clone(),
        None,
        user_owned,
        Some(user_data_dir.to_path_buf()),
        Some(browser_label.to_string()),
    );
    let tabs = list_tabs_on_port(port).map_err(|e| {
        if !had_existing_session {
            let _ = take_owned_cdp_for_port(port);
        }
        Error::tool(format!(
            "connected to {browser_label} on 127.0.0.1:{port} (`DevToolsActivePort`), but CDP session handshake was refused or timed out ({e}). If {browser_label} showed an 'Allow remote debugging' prompt, click Allow and retry."
        ))
    })?;

    let target_url = url
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "about:blank");
    let raw_pk = profile_key.map(str::trim).filter(|s| !s.is_empty());

    if let Some(pk_raw) = raw_pk {
        let norm_pk = normalize_profile_key(pk_raw);
        let existing_route = crate::panic::lock(registry())
            .profile_routes
            .get(&norm_pk)
            .cloned();
        let (other_tabs, other_bcids) = other_profile_ownership_on_port(port, &norm_pk);

        let mut profile_tabs: Vec<BrowserTab> = if let Some(ref route) = existing_route {
            if route.port == port {
                tabs.iter()
                    .filter(|t| {
                        route.owned_tab_ids.contains(&t.id)
                            || (route
                                .browser_context_id
                                .as_ref()
                                .is_some_and(|b| !other_bcids.contains(b))
                                && !other_tabs.contains(&t.id)
                                && t.browser_context_id.as_deref()
                                    == route.browser_context_id.as_deref())
                    })
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        if profile_tabs.is_empty() && !other_tabs.is_empty() {
            // Look for an unowned tab in a distinct browserContextId not owned by other profiles.
            if let Some(distinct_tab) = tabs.iter().find(|t| {
                !other_tabs.contains(&t.id)
                    && t.browser_context_id
                        .as_ref()
                        .is_some_and(|b| !other_bcids.contains(b))
            }) {
                let distinct_bcid = distinct_tab.browser_context_id.clone();
                profile_tabs = tabs
                    .iter()
                    .filter(|t| {
                        !other_tabs.contains(&t.id) && t.browser_context_id == distinct_bcid
                    })
                    .cloned()
                    .collect();
            }
        } else if profile_tabs.is_empty() && other_tabs.is_empty() {
            profile_tabs = tabs.clone();
        }

        let mut route_bcid = existing_route
            .as_ref()
            .filter(|r| r.port == port)
            .and_then(|r| r.browser_context_id.clone())
            .or_else(|| {
                profile_tabs
                    .first()
                    .and_then(|t| t.browser_context_id.clone())
            });

        // If another profile already owns existing tabs on this port and no tab/context
        // exists for this profile yet, help launch `--profile-directory` if available
        // (respecting focus guard), or open an isolated tab for this profile.
        if profile_tabs.is_empty() && !other_tabs.is_empty() {
            record_profile_route(
                pk_raw,
                port,
                Some(user_data_dir.to_path_buf()),
                matched_profile_dir.map(str::to_string),
                route_bcid.clone(),
                None,
            );
            if let (Some(exe), Some(pdir)) = (browser_executable, matched_profile_dir) {
                let exe_exists =
                    Path::new(exe).is_file() || crate::platform::find_program(exe).is_some();
                if exe_exists {
                    let before_ids: HashSet<String> = tabs.iter().map(|t| t.id.clone()).collect();
                    let screen_locked = super::is_screen_locked();
                    let focus_guard = (!screen_locked).then(capture_focus_guard);
                    let launch_url = target_url.unwrap_or("about:blank");
                    let args = vec![
                        format!("--user-data-dir={}", user_data_dir.display()),
                        format!("--profile-directory={pdir}"),
                        launch_url.to_string(),
                    ];
                    if spawn_gui_background(exe, &args, None).is_ok() {
                        let poll_deadline = Instant::now() + Duration::from_millis(3500);
                        let mut spawned_tab: Option<BrowserTab> = None;
                        while Instant::now() < poll_deadline {
                            if let Ok(cur_tabs) = list_tabs_on_port(port) {
                                if let Some(new_t) =
                                    cur_tabs.into_iter().find(|t| !before_ids.contains(&t.id))
                                {
                                    spawned_tab = Some(new_t);
                                    break;
                                }
                            }
                            std::thread::sleep(Duration::from_millis(120));
                        }
                        if let Some(ref guard) = focus_guard {
                            let _ = isolate_and_restore_after_launch(guard, None);
                        }
                        if let Some(st) = spawned_tab {
                            route_bcid = route_bcid.or_else(|| st.browser_context_id.clone());
                            record_profile_route(
                                pk_raw,
                                port,
                                Some(user_data_dir.to_path_buf()),
                                Some(pdir.to_string()),
                                route_bcid,
                                Some(st.id.clone()),
                            );
                            set_active_cdp(port, Some(st.id.clone()), None);
                            if target_url.is_some() {
                                let _ = wait_for_ready_state(
                                    port,
                                    &st.id,
                                    Some(pk_raw),
                                    None,
                                    target_url,
                                    Duration::from_secs(6),
                                )?;
                            }
                            return Ok(LaunchReport {
                                message: format!(
                                    "Attached directly to live {browser_label} profile `{pdir}` on 127.0.0.1:{port} (tab `{}`). Logged-in accounts and tabs are isolated via background CDP.",
                                    st.id
                                ),
                                pid: None,
                                resolved: browser_label.to_string(),
                                window_handle: None,
                                window_title: (!st.title.is_empty()).then_some(st.title),
                                cdp_port: Some(port),
                                tab_id: Some(st.id),
                                workspace: None,
                            });
                        }
                    }
                }
            }
        }

        if profile_tabs.is_empty() {
            record_profile_route(
                pk_raw,
                port,
                Some(user_data_dir.to_path_buf()),
                matched_profile_dir.map(str::to_string),
                route_bcid.clone(),
                None,
            );
        } else {
            for t in profile_tabs.iter().rev() {
                record_profile_route(
                    pk_raw,
                    port,
                    Some(user_data_dir.to_path_buf()),
                    matched_profile_dir.map(str::to_string),
                    route_bcid.clone().or_else(|| t.browser_context_id.clone()),
                    Some(t.id.clone()),
                );
            }
        }

        let mut active_tab_id = profile_tabs.first().map(|t| t.id.clone());
        let mut active_title = profile_tabs.first().map(|t| t.title.clone());
        if let Some(u) = target_url {
            let rep = browser_action_for_profile(
                Some(port),
                None,
                Some(pk_raw),
                "new_tab",
                None,
                None,
                Some(u),
                None,
                None,
                None,
                None,
            )?;
            if rep.tab_id.is_empty() {
                return Err(Error::tool(format!(
                    "opened new tab in {browser_label} for `{u}` on 127.0.0.1:{port}, but CDP returned no tab_id"
                )));
            }
            active_tab_id = Some(rep.tab_id);
            if !rep.title.is_empty() {
                active_title = Some(rep.title);
            }
        } else if active_tab_id.is_none() && !other_tabs.is_empty() {
            let rep = browser_action_for_profile(
                Some(port),
                None,
                Some(pk_raw),
                "new_tab",
                None,
                None,
                Some("about:blank"),
                None,
                None,
                None,
                None,
            )?;
            if !rep.tab_id.is_empty() {
                active_tab_id = Some(rep.tab_id);
            }
        } else if let Some(ref tid) = active_tab_id {
            set_active_cdp(port, Some(tid.clone()), None);
        }

        return Ok(LaunchReport {
            message: format!(
                "Attached directly to live {browser_label} session on 127.0.0.1:{port} ({} profile tab(s), active tab `{}`). Logged-in accounts and open tabs are ready via background CDP (0% cursor/focus interruption).",
                profile_tabs.len().max(usize::from(active_tab_id.is_some())),
                active_tab_id.as_deref().unwrap_or("none"),
            ),
            pid: None,
            resolved: browser_label.to_string(),
            window_handle: None,
            window_title: active_title,
            cdp_port: Some(port),
            tab_id: active_tab_id,
            workspace: None,
        });
    }

    let mut active_tab_id = tabs.first().map(|t| t.id.clone());
    let mut active_title = tabs.first().map(|t| t.title.clone());
    if let Some(u) = target_url {
        // When attaching to the user's live browser, open requested URL in a new tab
        // rather than overwriting the user's currently open tab unless no tabs exist.
        let rep = browser_action_for_profile(
            Some(port),
            None,
            None,
            "new_tab",
            None,
            None,
            Some(u),
            None,
            None,
            None,
            None,
        )?;
        if rep.tab_id.is_empty() {
            return Err(Error::tool(format!(
                "opened new tab in {browser_label} for `{u}` on 127.0.0.1:{port}, but CDP returned no tab_id"
            )));
        }
        active_tab_id = Some(rep.tab_id);
        if !rep.title.is_empty() {
            active_title = Some(rep.title);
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
        window_title: active_title,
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

fn match_browser_profile<'a>(
    candidate_browsers: &[&'a BrowserInstall],
    prof_query: &str,
    running: &[super::linux::RunningBrowserProcess],
) -> Option<(&'a BrowserInstall, Option<ChromeProfile>)> {
    let q = prof_query.trim();
    if q.is_empty() {
        return None;
    }
    let mut ordered: Vec<&'a BrowserInstall> = Vec::with_capacity(candidate_browsers.len());
    for &b in candidate_browsers {
        if b.user_data_dir
            .as_ref()
            .is_some_and(|d| probe_devtools_active_port(d).is_some())
        {
            ordered.push(b);
        }
    }
    for &b in candidate_browsers {
        if !b
            .user_data_dir
            .as_ref()
            .is_some_and(|d| probe_devtools_active_port(d).is_some())
        {
            ordered.push(b);
        }
    }
    // 1. Exact case-insensitive match on Local State directory, name, or email.
    for &b in &ordered {
        let Some(ref udir) = b.user_data_dir else {
            continue;
        };
        let profs = profiles_in_user_data_dir(udir, b.display_name, false);
        if let Some(cp) = profs.into_iter().find(|cp| {
            cp.directory.eq_ignore_ascii_case(q)
                || cp.name.eq_ignore_ascii_case(q)
                || cp
                    .email
                    .as_deref()
                    .is_some_and(|e| e.eq_ignore_ascii_case(q))
        }) {
            return Some((b, Some(cp)));
        }
    }
    // 2. Match running browser process `--profile-directory` or `--user-data-dir` path/basename.
    for &b in &ordered {
        let Some(ref udir) = b.user_data_dir else {
            continue;
        };
        if udir.to_string_lossy().eq_ignore_ascii_case(q)
            || udir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|s| s.eq_ignore_ascii_case(q))
        {
            return Some((b, None));
        }
        if running.iter().any(|r| {
            r.user_data_dir
                .as_ref()
                .is_some_and(|d| paths_same_dir(d, udir))
                && r.profile_directory
                    .as_deref()
                    .is_some_and(|pd| pd.eq_ignore_ascii_case(q))
        }) {
            return Some((
                b,
                Some(ChromeProfile {
                    browser: b.display_name.to_string(),
                    directory: q.to_string(),
                    name: q.to_string(),
                    email: None,
                    live_attach_ready: probe_devtools_active_port(udir).is_some(),
                }),
            ));
        }
    }
    // 3. Substring match on Local State name or email.
    let q_low = q.to_ascii_lowercase();
    for &b in &ordered {
        let Some(ref udir) = b.user_data_dir else {
            continue;
        };
        let profs = profiles_in_user_data_dir(udir, b.display_name, false);
        if let Some(cp) = profs.into_iter().find(|cp| {
            cp.name.to_ascii_lowercase().contains(&q_low)
                || cp
                    .email
                    .as_deref()
                    .is_some_and(|e| e.to_ascii_lowercase().contains(&q_low))
        }) {
            return Some((b, Some(cp)));
        }
    }
    None
}

fn find_live_session_for_rune_dir(profile_key: &str, dir: &Path) -> Option<u16> {
    let reg_port = {
        let g = crate::panic::lock(registry());
        let from_route = g.profile_routes.get(profile_key).and_then(|r| {
            g.sessions
                .get(&r.port)
                .map(|s| (r.port, s.browser_ws_url.is_some() || s.pooled_ws.is_some()))
        });
        from_route.or_else(|| {
            g.sessions
                .values()
                .find(|s| {
                    s.owned_data_dir
                        .as_ref()
                        .is_some_and(|d| paths_same_dir(d, dir))
                        || s.user_data_dir
                            .as_ref()
                            .is_some_and(|d| paths_same_dir(d, dir))
                })
                .map(|s| (s.port, s.browser_ws_url.is_some() || s.pooled_ws.is_some()))
        })
    };
    if let Some((p, has_bws)) = reg_port {
        if port_alive(p, has_bws) {
            return Some(p);
        }
    }
    if let Some((p, ws_url)) = probe_devtools_active_port(dir) {
        set_attached_browser_ws(
            p,
            ws_url,
            None,
            false,
            Some(dir.to_path_buf()),
            Some("Rune Isolated".into()),
        );
        return Some(p);
    }
    None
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
    if browsers.is_empty() && browser_hint.is_none() && debug_port.is_none() {
        return Err(Error::NotFound(
            "no Chromium-based browser (`google-chrome`, `brave`, `msedge`, `chromium`, or `vivaldi`) was found on this machine"
                .into(),
        ));
    }

    // 1. Explicit `debug_port` attach if already listening.
    if let Some(port) = debug_port {
        let mut live = browser_ws_for_port(port).is_some() && tcp_alive(port, 400);
        let mut discovered_dir: Option<PathBuf> = None;
        if !live {
            if let Some((dir, ws_url)) = probe_devtools_active_port_for_port(port) {
                set_attached_browser_ws(
                    port,
                    ws_url,
                    None,
                    true,
                    Some(dir.clone()),
                    Some("Chromium Browser".into()),
                );
                discovered_dir = Some(dir);
                live = true;
            }
        }
        if !live {
            if let Ok(ver_json) = cdp_http_get(port, "/json/version") {
                let bws = serde_json::from_str::<Value>(&ver_json)
                    .ok()
                    .and_then(|v| v["webSocketDebuggerUrl"].as_str().map(str::to_string))
                    .filter(|u| u.starts_with("ws://"));
                if let Some(ws_url) = bws {
                    set_attached_browser_ws(port, ws_url, None, false, None, None);
                } else {
                    set_active_cdp(port, None, None);
                }
                live = true;
            }
        }
        if live {
            let tabs = list_tabs_on_port(port)?;
            let target_url = url
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("about:blank");
            let prof_raw = profile.map(str::trim).filter(|s| !s.is_empty());
            let mut active_title = tabs.first().map(|t| t.title.clone());
            let tab_id = if let Some(pk) = prof_raw {
                let norm_pk = normalize_profile_key(pk);
                let (other_tabs, _) = other_profile_ownership_on_port(port, &norm_pk);
                let existing_scoped = filter_tabs_for_profile(port, tabs.clone(), Some(pk));
                if let Some(existing) = existing_scoped.first() {
                    record_profile_route(
                        pk,
                        port,
                        discovered_dir.clone(),
                        None,
                        existing.browser_context_id.clone(),
                        Some(existing.id.clone()),
                    );
                    if target_url != "about:blank" {
                        let nav = browser_navigate_for_profile(
                            Some(port),
                            Some(&existing.id),
                            Some(pk),
                            target_url,
                        )?;
                        active_title = Some(nav.title);
                    }
                    Some(existing.id.clone())
                } else if target_url != "about:blank" || !other_tabs.is_empty() {
                    record_profile_route(pk, port, discovered_dir.clone(), None, None, None);
                    let rep = browser_action_for_profile(
                        Some(port),
                        None,
                        Some(pk),
                        "new_tab",
                        None,
                        None,
                        Some(target_url),
                        None,
                        None,
                        None,
                        None,
                    )?;
                    if !rep.title.is_empty() {
                        active_title = Some(rep.title);
                    }
                    (!rep.tab_id.is_empty()).then_some(rep.tab_id)
                } else {
                    record_profile_route(pk, port, discovered_dir.clone(), None, None, None);
                    None
                }
            } else if target_url != "about:blank" {
                if let Some(first) = tabs.first() {
                    let nav = browser_navigate(Some(port), Some(&first.id), target_url)?;
                    active_title = Some(nav.title);
                    Some(first.id.clone())
                } else {
                    let rep = browser_action(
                        Some(port),
                        None,
                        "new_tab",
                        None,
                        None,
                        Some(target_url),
                        None,
                        None,
                        None,
                        None,
                    )?;
                    if !rep.title.is_empty() {
                        active_title = Some(rep.title);
                    }
                    (!rep.tab_id.is_empty()).then_some(rep.tab_id)
                }
            } else {
                tabs.first().map(|t| t.id.clone())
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
                window_title: active_title,
                cdp_port: Some(port),
                tab_id,
                workspace: None,
            });
        }
    }

    // 2. Profile handling: distinguish `rune-*` persistent isolated profiles vs
    //    the user's main logged-in browser profiles (`Default`, `Profile 100`, email/name).
    let mut persistent_rune_dir: Option<PathBuf> = None;
    let mut rune_profile_raw: Option<String> = None;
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

            let raw_lower = raw_prof.to_ascii_lowercase();
            if raw_lower.starts_with("rune-") || raw_lower.starts_with("rune:") {
                let slug = sanitize_profile_slug(raw_prof);
                let norm_pk = normalize_profile_key(raw_prof);
                if let Some(root) = rune_persistent_profiles_root() {
                    let dir = root.join(&slug);
                    let _ = std::fs::create_dir_all(&dir);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ =
                            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
                    }

                    // Re-attach to an already-running `rune-*` profile instead of hitting SingletonLock!
                    if let Some(existing_port) = find_live_session_for_rune_dir(&norm_pk, &dir) {
                        let tabs = list_tabs_on_port(existing_port)?;
                        let scoped =
                            filter_tabs_for_profile(existing_port, tabs.clone(), Some(raw_prof));
                        let chosen_tab = scoped.first().or_else(|| tabs.first()).cloned();
                        let bcid = chosen_tab
                            .as_ref()
                            .and_then(|t| t.browser_context_id.clone());
                        record_profile_route(
                            raw_prof,
                            existing_port,
                            Some(dir.clone()),
                            None,
                            bcid,
                            chosen_tab.as_ref().map(|t| t.id.clone()),
                        );
                        let target_url = url
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && *s != "about:blank");
                        let mut active_title = chosen_tab.as_ref().map(|t| t.title.clone());
                        let final_tab_id = if let Some(u) = target_url {
                            if let Some(ref tab) = chosen_tab {
                                let nav = browser_navigate_for_profile(
                                    Some(existing_port),
                                    Some(&tab.id),
                                    Some(raw_prof),
                                    u,
                                )?;
                                active_title = Some(nav.title);
                                Some(nav.tab_id)
                            } else {
                                let rep = browser_action_for_profile(
                                    Some(existing_port),
                                    None,
                                    Some(raw_prof),
                                    "new_tab",
                                    None,
                                    None,
                                    Some(u),
                                    None,
                                    None,
                                    None,
                                    None,
                                )?;
                                if !rep.title.is_empty() {
                                    active_title = Some(rep.title);
                                }
                                (!rep.tab_id.is_empty()).then_some(rep.tab_id)
                            }
                        } else {
                            chosen_tab.map(|t| t.id)
                        };
                        set_active_cdp(existing_port, final_tab_id.clone(), None);
                        return Ok(LaunchReport {
                            message: format!(
                                "Re-attached to running persistent AI profile `{raw_prof}` on 127.0.0.1:{existing_port} (tab `{}`). All browser operations run in the background without moving your cursor.",
                                final_tab_id.as_deref().unwrap_or("default")
                            ),
                            pid: None,
                            resolved: dir.display().to_string(),
                            window_handle: None,
                            window_title: active_title,
                            cdp_port: Some(existing_port),
                            tab_id: final_tab_id,
                            workspace: None,
                        });
                    }

                    persistent_rune_dir = Some(dir);
                    rune_profile_raw = Some(raw_prof.to_string());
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

                if prof_query.eq_ignore_ascii_case("live")
                    || prof_query.eq_ignore_ascii_case("active")
                {
                    for b in &candidate_browsers {
                        if let Some(ref udir) = b.user_data_dir {
                            if probe_devtools_active_port(udir).is_some() {
                                return attach_devtools_active_port_dir_for_profile(
                                    udir,
                                    b.display_name,
                                    Some(&b.executable),
                                    None,
                                    Some(raw_prof),
                                    url,
                                    true,
                                );
                            }
                        }
                    }
                }

                // Match `prof_query` to the exact browser owning this profile BEFORE attaching!
                let running = super::linux::scan_running_browser_processes();
                let matched = match_browser_profile(&candidate_browsers, prof_query, &running);
                if let Some((owner_browser, matched_cp)) = matched {
                    if let Some(ref udir) = owner_browser.user_data_dir {
                        if probe_devtools_active_port(udir).is_some() {
                            return attach_devtools_active_port_dir_for_profile(
                                udir,
                                owner_browser.display_name,
                                Some(&owner_browser.executable),
                                matched_cp.as_ref().map(|c| c.directory.as_str()),
                                Some(raw_prof),
                                url,
                                true,
                            );
                        }
                    }
                    let prof_desc = match matched_cp {
                        Some(mp) => format!("`{}` (\"{}\")", mp.directory, mp.name),
                        None => format!("`{prof_query}`"),
                    };
                    return Err(Error::Denied(format!(
                        "cannot attach to {} user profile {prof_desc} yet because modern Chromium (136+) blocks external attachment to main user profiles unless remote debugging is enabled inside the browser. To let Rune control your logged-in {} account and open tabs without opening a blank profile: in your {} window, open `{}`, enable 'Allow remote debugging for this browser instance', then retry `launch_chrome` (and click Allow on the browser banner). For a separate clean or persistent automation browser that needs no toggle, omit `chrome_profile` or pass `chrome_profile: \"rune-default\"`.",
                        owner_browser.display_name,
                        owner_browser.display_name,
                        owner_browser.display_name,
                        owner_browser.inspect_url
                    )));
                }

                let fallback_browser = candidate_browsers
                    .first()
                    .copied()
                    .or_else(|| browsers.first());
                let b_name = fallback_browser
                    .map(|b| b.display_name)
                    .unwrap_or("Google Chrome");
                let inspect_url = fallback_browser
                    .map(|b| b.inspect_url)
                    .unwrap_or("chrome://inspect/#remote-debugging");
                return Err(Error::Denied(format!(
                    "cannot attach to {b_name} user profile `{prof_query}`: no matching live or configured browser profile was found with remote debugging active. To let Rune control your logged-in {b_name} account: in your {b_name} window, open `{inspect_url}`, enable 'Allow remote debugging for this browser instance', then retry `launch_chrome` (and click Allow on the browser banner). For a separate clean or persistent automation browser that needs no toggle, omit `chrome_profile` or pass `chrome_profile: \"rune-default\"`."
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
    let discovered_bws = probe_devtools_active_port(&data_dir)
        .filter(|(p, _)| *p == port)
        .map(|(_, ws)| ws)
        .or_else(|| {
            cdp_http_get(port, "/json/version").ok().and_then(|v| {
                serde_json::from_str::<Value>(&v)
                    .ok()
                    .and_then(|json_v| json_v["webSocketDebuggerUrl"].as_str().map(str::to_string))
                    .filter(|u| u.starts_with("ws://"))
            })
        });
    let tab_id = first_tab.as_ref().map(|t| t.id.clone());
    set_owned_cdp(
        port,
        tab_id.clone(),
        pid,
        data_dir.clone(),
        cleanup_dir,
        discovered_bws,
    );
    if let Some(ref rprof) = rune_profile_raw {
        let rich_tab = if has_browser_ws(port) {
            list_tabs_on_port(port)
                .ok()
                .and_then(|ts| ts.into_iter().next())
        } else {
            first_tab.clone()
        };
        record_profile_route(
            rprof,
            port,
            Some(data_dir.clone()),
            None,
            rich_tab.as_ref().and_then(|t| t.browser_context_id.clone()),
            rich_tab
                .as_ref()
                .map(|t| t.id.clone())
                .or_else(|| tab_id.clone()),
        );
    }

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
            if let Err(err) = browser_navigate_for_profile(
                Some(port),
                Some(tid),
                rune_profile_raw.as_deref(),
                initial_url,
            ) {
                let _ = browser_close(Some(port));
                return Err(err);
            }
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

fn list_tabs_on_port(port: u16) -> Result<Vec<BrowserTab>> {
    if has_browser_ws(port) {
        let res = browser_ws_call(port, "Target.getTargets", json!({}))?;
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
            let browser_context_id = item["browserContextId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            tabs.push(BrowserTab {
                id,
                title: item["title"].as_str().unwrap_or("").to_string(),
                url: url.to_string(),
                ws_url: String::new(),
                browser_context_id,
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
        let browser_context_id = item["browserContextId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        tabs.push(BrowserTab {
            id,
            title: item["title"].as_str().unwrap_or("").to_string(),
            url: url.to_string(),
            ws_url,
            browser_context_id,
        });
    }
    Ok(tabs)
}

pub fn browser_tabs(cdp_port: Option<u16>) -> Result<Vec<BrowserTab>> {
    browser_tabs_for_profile(cdp_port, None)
}

pub fn browser_tabs_for_profile(
    cdp_port: Option<u16>,
    profile: Option<&str>,
) -> Result<Vec<BrowserTab>> {
    let port = resolve_cdp_port_for_profile(cdp_port, profile)?;
    let tabs = list_tabs_on_port(port)?;
    Ok(filter_tabs_for_profile(port, tabs, profile))
}

fn resolve_tab_for_profile(
    port: u16,
    tab_id: Option<&str>,
    profile: Option<&str>,
) -> Result<BrowserTab> {
    let all_tabs = list_tabs_on_port(port)?;
    let prof_clean = profile.map(str::trim).filter(|s| !s.is_empty());
    let tabs = filter_tabs_for_profile(port, all_tabs, prof_clean);
    if tabs.is_empty() {
        return Err(Error::NotFound(match prof_clean {
            Some(pk) => {
                format!("browser on 127.0.0.1:{port} has no open page tabs for profile `{pk}`")
            }
            None => format!("browser on 127.0.0.1:{port} has no open page tabs"),
        }));
    }

    let explicit_tab = tab_id.map(str::trim).filter(|s| !s.is_empty());
    if let Some(w) = explicit_tab {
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
            if let Some(pk) = prof_clean {
                record_profile_route(
                    pk,
                    port,
                    None,
                    None,
                    found.browser_context_id.clone(),
                    Some(found.id.clone()),
                );
            }
            return Ok(found.clone());
        }
        return Err(Error::NotFound(match prof_clean {
            Some(pk) => format!("tab `{w}` was not found for profile `{pk}` on 127.0.0.1:{port}"),
            None => format!("tab `{w}` was not found on 127.0.0.1:{port}"),
        }));
    }

    let stored_last = {
        let g = crate::panic::lock(registry());
        if let Some(pk) = prof_clean {
            let norm = normalize_profile_key(pk);
            g.profile_routes
                .get(&norm)
                .filter(|r| r.port == port)
                .and_then(|r| r.last_tab_id.clone())
        } else {
            g.sessions.get(&port).and_then(|s| s.last_tab_id.clone())
        }
    };
    if let Some(ref w) = stored_last {
        if let Some(found) = tabs.iter().find(|t| t.id.eq_ignore_ascii_case(w)) {
            set_active_cdp(port, Some(found.id.clone()), None);
            return Ok(found.clone());
        }
    }
    let first = tabs[0].clone();
    set_active_cdp(port, Some(first.id.clone()), None);
    if let Some(pk) = prof_clean {
        record_profile_route(
            pk,
            port,
            None,
            None,
            first.browser_context_id.clone(),
            Some(first.id.clone()),
        );
    }
    Ok(first)
}

fn wait_for_ready_state(
    port: u16,
    tab_id: &str,
    profile: Option<&str>,
    prev_marker: Option<&str>,
    expect_url: Option<&str>,
    timeout: Duration,
) -> Result<(String, String, bool)> {
    let tab = resolve_tab_for_profile(port, Some(tab_id), profile)?;
    let deadline = Instant::now() + timeout;
    loop {
        let eval_res = tab_session_call(
            port,
            &tab,
            "Runtime.evaluate",
            json!({
                "expression": "({ready: document.readyState, url: String(location.href || ''), title: String(document.title || ''), marker: String(window.__runeNavGen || ''), hasBody: Boolean(document.body && document.body.children && document.body.children.length > 0)})",
                "returnByValue": true
            }),
        );
        let res = match eval_res {
            Ok(r) => r,
            Err(err) => {
                let msg = err.to_string().to_ascii_lowercase();
                if (msg.contains("execution context was destroyed")
                    || msg.contains("cannot find context with specified id"))
                    && Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(60));
                    continue;
                }
                return Err(err);
            }
        };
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
        let url_ok = expect_url.is_none_or(|want| url == want);
        // Explicit accept matrix over (expect_url, prev_marker):
        //  - navigate with a known previous document: URL matches target
        //    (same-URL / hash-only) OR a fresh document (redirect landed us
        //    elsewhere). The old document fails both, so we never latch onto it.
        //  - new tab / launch (no previous marker): the target URL is required.
        //  - back/forward/reload (no expected URL): a fresh document is required.
        let accepted = match (expect_url, prev_marker) {
            (Some(_), Some(_)) => url_ok || transitioned,
            (Some(_), None) => url_ok,
            (None, _) => transitioned,
        };
        if accepted && url != "about:blank" && !url.is_empty() && ready == "complete" && has_body {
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
    browser_navigate_for_profile(cdp_port, tab_id, None, url)
}

/// Navigate a browser tab scoped to an optional `chrome_profile` via CDP.
pub fn browser_navigate_for_profile(
    cdp_port: Option<u16>,
    tab_id: Option<&str>,
    profile: Option<&str>,
    url: &str,
) -> Result<BrowserActionReport> {
    let port = resolve_cdp_port_for_profile(cdp_port, profile)?;
    let tab = resolve_tab_for_profile(port, tab_id, profile)?;
    let target = url.trim();
    if target.is_empty() {
        return Err(Error::invalid(
            "`url` cannot be empty for `browser_navigate`",
        ));
    }
    let _ = tab_session_call(port, &tab, "Page.enable", json!({}))?;
    let nav_marker = format!("gen_{}", crate::store::now_ms());
    let _ = tab_session_call(
        port,
        &tab,
        "Runtime.evaluate",
        json!({
            "expression": format!("window.__runeNavGen = {}; true", serde_json::to_string(&nav_marker).unwrap_or_else(|_| "\"\"".into())),
            "returnByValue": true
        }),
    );
    let action_name = match target.to_ascii_lowercase().as_str() {
        "back" => {
            let _ = tab_session_call(
                port,
                &tab,
                "Runtime.evaluate",
                json!({"expression": "history.back(); true", "returnByValue": true}),
            )?;
            "back"
        }
        "forward" => {
            let _ = tab_session_call(
                port,
                &tab,
                "Runtime.evaluate",
                json!({"expression": "history.forward(); true", "returnByValue": true}),
            )?;
            "forward"
        }
        "reload" => {
            let _ = tab_session_call(port, &tab, "Page.reload", json!({}))?;
            "reload"
        }
        _ => {
            let nav = tab_session_call(port, &tab, "Page.navigate", json!({ "url": target }))?;
            if let Some(err) = nav["errorText"].as_str().filter(|s| !s.is_empty()) {
                return Err(Error::tool(format!(
                    "CDP navigation to `{target}` failed: {err}"
                )));
            }
            "navigate"
        }
    };
    std::thread::sleep(Duration::from_millis(80));
    let is_nav = action_name == "navigate";
    let (final_url, final_title, verified) = wait_for_ready_state(
        port,
        &tab.id,
        profile,
        Some(nav_marker.as_str()),
        if is_nav { Some(target) } else { None },
        Duration::from_secs(6),
    )?;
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
    browser_snapshot_for_profile(cdp_port, tab_id, None)
}

/// Inspect the active DOM and interactive elements of a tab scoped to an
/// optional `chrome_profile` via CDP.
pub fn browser_snapshot_for_profile(
    cdp_port: Option<u16>,
    tab_id: Option<&str>,
    profile: Option<&str>,
) -> Result<BrowserSnapshot> {
    let port = resolve_cdp_port_for_profile(cdp_port, profile)?;
    let tab = resolve_tab_for_profile(port, tab_id, profile)?;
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
    let res = tab_session_call(
        port,
        &tab,
        "Runtime.evaluate",
        json!({
            "expression": js,
            "returnByValue": true,
            "awaitPromise": true
        }),
    )?;
    check_js_exception(&res)?;
    let val = res
        .pointer("/result/value")
        .filter(|v| v.is_object())
        .ok_or_else(|| {
            Error::tool(format!(
                "CDP `browser_snapshot` on tab `{}` returned no DOM snapshot payload",
                tab.id
            ))
        })?;
    let elements: Vec<BrowserElement> =
        serde_json::from_value(val["elements"].clone()).map_err(|e| {
            Error::tool(format!(
                "CDP `browser_snapshot` returned invalid elements: {e}"
            ))
        })?;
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
    port: u16,
    tab: &BrowserTab,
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
    let res = tab_session_call(
        port,
        tab,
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
    browser_action_for_profile(
        cdp_port,
        tab_id,
        None,
        action,
        element_index,
        selector,
        text,
        key,
        coords,
        end_coords,
        scroll_delta,
    )
}

/// Perform a DOM / input action inside a browser tab scoped to an optional
/// `chrome_profile` over CDP without moving the user's cursor or stealing focus.
#[allow(clippy::too_many_arguments)]
pub fn browser_action_for_profile(
    cdp_port: Option<u16>,
    tab_id: Option<&str>,
    profile: Option<&str>,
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

    let port = resolve_cdp_port_for_profile(cdp_port, profile)?;
    let prof_clean = profile.map(str::trim).filter(|s| !s.is_empty());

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
            let prof_bcid = prof_clean.and_then(|pk| {
                let norm = normalize_profile_key(pk);
                let g = crate::panic::lock(registry());
                g.profile_routes
                    .get(&norm)
                    .filter(|r| r.port == port)
                    .and_then(|r| r.browser_context_id.clone())
            });
            let (new_id, mut new_title) = if has_browser_ws(port) {
                let mut create_params = json!({ "url": target_url });
                if let Some(ref bcid) = prof_bcid {
                    create_params["browserContextId"] = json!(bcid);
                }
                let res = browser_ws_call(port, "Target.createTarget", create_params)?;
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
            let mut final_url = target_url.to_string();
            if !new_id.is_empty() {
                set_active_cdp(port, Some(new_id.clone()), None);
                if let Some(pk) = prof_clean {
                    let created_bcid = list_tabs_on_port(port)
                        .ok()
                        .and_then(|ts| ts.into_iter().find(|t| t.id == new_id))
                        .and_then(|t| t.browser_context_id)
                        .or(prof_bcid);
                    record_profile_route(pk, port, None, None, created_bcid, Some(new_id.clone()));
                }
                if target_url != "about:blank" {
                    let (u, t, _) = wait_for_ready_state(
                        port,
                        &new_id,
                        prof_clean,
                        None,
                        Some(target_url),
                        Duration::from_secs(6),
                    )?;
                    if !u.is_empty() {
                        final_url = u;
                    }
                    if new_title.is_empty() && !t.is_empty() {
                        new_title = t;
                    }
                }
            }
            return Ok(BrowserActionReport {
                cdp_port: port,
                tab_id: new_id.clone(),
                action: "new_tab".into(),
                url: final_url,
                title: new_title,
                verified: !new_id.is_empty(),
                delivery: "cdp_background".into(),
                summary: format!("Opened new browser tab `{new_id}` -> `{target_url}`."),
                value: None,
            });
        }
        "close_tab" => {
            let tab = resolve_tab_for_profile(port, tab_id, prof_clean)?;
            if has_browser_ws(port) {
                let _ = browser_ws_call(port, "Target.closeTarget", json!({ "targetId": tab.id }))?;
            } else {
                let _ = cdp_http_get(port, &format!("/json/close/{}", tab.id))?;
            }
            clear_active_tab(port, &tab.id);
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
            let tab = resolve_tab_for_profile(port, tab_id.or(selector), prof_clean)?;
            set_active_cdp(port, Some(tab.id.clone()), None);
            if let Some(pk) = prof_clean {
                record_profile_route(
                    pk,
                    port,
                    None,
                    None,
                    tab.browser_context_id.clone(),
                    Some(tab.id.clone()),
                );
            }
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

    let tab = resolve_tab_for_profile(port, tab_id, prof_clean)?;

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
                let res = tab_session_call(
                    port,
                    &tab,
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
                tab_session_call_batch(port, &tab, &cmds)?;
                let (url, title) = current_url_title(port, &tab);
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
                    resolve_element_center_in_tab(port, &tab, element_index, selector)?;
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
            tab_session_call_batch(port, &tab, &cmds)?;
            let (url, title) = current_url_title(port, &tab);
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
                    resolve_element_center_in_tab(port, &tab, element_index, selector)?;
                (cx, cy)
            } else if let Some((px, py)) = coords {
                map_browser_point(Some(&tab.id), px, py)
            } else {
                return Err(Error::invalid(
                    "`browser_action` `move` requires `x`/`y` coordinates or `element_index`/`selector`",
                ));
            };
            tab_session_call(
                port,
                &tab,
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
            let (url, title) = current_url_title(port, &tab);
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
                    resolve_element_center_in_tab(port, &tab, element_index, selector)?;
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
            tab_session_call_batch(port, &tab, &cmds)?;
            let (url, title) = current_url_title(port, &tab);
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
                let res = tab_session_call(
                    port,
                    &tab,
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
                tab_session_call(
                    port,
                    &tab,
                    "Input.insertText",
                    json!({ "text": input_text }),
                )?;
                let (url, title) = current_url_title(port, &tab);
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
            let res = tab_session_call(
                port,
                &tab,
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
            let (url, title) = current_url_title(port, &tab);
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
            dispatch_cdp_key(port, &tab, raw_key)?;
            let (url, title) = current_url_title(port, &tab);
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
            let res = tab_session_call(
                port,
                &tab,
                "Runtime.evaluate",
                json!({ "expression": js, "returnByValue": true }),
            )?;
            check_js_exception(&res)?;
            let sy = res["result"]["value"]["scroll_y"].as_i64().unwrap_or(0);
            let scope = res["result"]["value"]["scope"].as_str().unwrap_or("window");
            let (url, title) = current_url_title(port, &tab);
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
            let res = tab_session_call(
                port,
                &tab,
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
            let (url, title) = current_url_title(port, &tab);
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
    browser_screenshot_for_profile(cdp_port, tab_id, None, out_path)
}

/// Capture a PNG screenshot of a browser tab scoped to an optional
/// `chrome_profile` over CDP in the background.
pub fn browser_screenshot_for_profile(
    cdp_port: Option<u16>,
    tab_id: Option<&str>,
    profile: Option<&str>,
    out_path: &Path,
) -> Result<Capture> {
    let port = resolve_cdp_port_for_profile(cdp_port, profile)?;
    let tab = resolve_tab_for_profile(port, tab_id, profile)?;
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let (css_w, css_h) = tab_session_call(
        port,
        &tab,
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

    let res = match tab_session_call(
        port,
        &tab,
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
            match tab_session_call(
                port,
                &tab,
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
    let removed = take_owned_cdp_for_port(port);
    if removed.is_user_attached || removed.owned_pid.is_none() {
        // Attached to user's own browser (or an externally managed debug port):
        // detach cleanly and NEVER kill or close the user's browser window!
        drop(removed.pooled_ws);
        drop(removed.direct_tab_ws);
        return Ok(());
    }
    let mut closed_via_pool = false;
    if let Some(ref ws_arc) = removed.pooled_ws {
        let mut ws = crate::panic::lock(ws_arc);
        if ws.call_on(None, "Browser.close", json!({})).is_ok() {
            closed_via_pool = true;
        }
    }
    drop(removed.pooled_ws);
    drop(removed.direct_tab_ws);
    if !closed_via_pool {
        if let Ok(ver) = cdp_http_get(port, "/json/version") {
            if let Ok(val) = serde_json::from_str::<Value>(&ver) {
                if let Some(ws_url) = val["webSocketDebuggerUrl"].as_str() {
                    if let Ok(mut ws) = WsClient::connect(ws_url) {
                        let _ = ws.call("Browser.close", json!({}));
                    }
                }
            }
        }
    }
    std::thread::sleep(Duration::from_millis(150));
    if let Some(pid) = removed.owned_pid {
        kill_pid(pid);
    }
    if let Some(dir) = removed.cleanup_dir {
        let _ = std::fs::remove_dir_all(dir);
    }
    Ok(())
}

fn current_url_title(port: u16, fallback: &BrowserTab) -> (String, String) {
    if let Ok(res) = tab_session_call(
        port,
        fallback,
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

fn dispatch_cdp_key(port: u16, tab: &BrowserTab, raw: &str) -> Result<()> {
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
        let _ = tab_session_call(
            port,
            tab,
            "Input.dispatchKeyEvent",
            json!({
                "type": "rawKeyDown",
                "key": "Enter",
                "code": "Enter",
                "windowsVirtualKeyCode": 13,
                "nativeVirtualKeyCode": 13
            }),
        )?;
        let _ = tab_session_call(
            port,
            tab,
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
        let _ = tab_session_call(
            port,
            tab,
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
    tab_session_call(port, tab, "Input.dispatchKeyEvent", down)?;
    tab_session_call(
        port,
        tab,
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

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn websocket_accept_key_for_test(client_key_b64: &str) -> String {
    websocket_accept_key(client_key_b64)
}

const MAX_WS_FRAME_BYTES: usize = 64 * 1024 * 1024;

struct WsClient {
    stream: TcpStream,
    buf: Vec<u8>,
    next_id: u64,
    poisoned: bool,
}

impl Drop for WsClient {
    fn drop(&mut self) {
        if !self.poisoned {
            let _ = self.send_frame(0x8, &[]);
        }
    }
}

impl WsClient {
    fn connect(ws_url: &str) -> Result<Self> {
        Self::connect_with_timeout(ws_url, CDP_WS_IO_TIMEOUT)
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
        let connect_to = io_timeout.min(Duration::from_secs(3));
        let mut stream = TcpStream::connect_timeout(&addr, connect_to).map_err(|e| {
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
        let leftover = buf[header_end..].to_vec();
        Ok(Self {
            stream,
            buf: leftover,
            next_id: 1,
            poisoned: false,
        })
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.call_on(None, method, params)
    }

    fn call_on(&mut self, session_id: Option<&str>, method: &str, params: Value) -> Result<Value> {
        if self.poisoned {
            return Err(Error::tool("CDP WebSocket connection is closed/poisoned"));
        }
        let id = self.next_id;
        self.next_id += 1;
        let mut msg = json!({
            "id": id,
            "method": method,
            "params": params
        });
        if let Some(sid) = session_id {
            msg["sessionId"] = json!(sid);
        }
        if let Err(e) = self.send_frame(0x1, msg.to_string().as_bytes()) {
            self.poisoned = true;
            return Err(e);
        }
        loop {
            let text = match self.recv_text_message() {
                Ok(t) => t,
                Err(e) => {
                    self.poisoned = true;
                    return Err(e);
                }
            };
            let val: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(e) => {
                    self.poisoned = true;
                    return Err(Error::tool(format!("invalid CDP JSON frame: {e}")));
                }
            };
            if val.get("method").and_then(Value::as_str) == Some("Page.javascriptDialogOpening") {
                let ev_sid = val.get("sessionId").and_then(Value::as_str);
                if session_id == ev_sid {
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
                    if let Err(e) = self.send_frame(0x1, dismiss.to_string().as_bytes()) {
                        self.poisoned = true;
                        return Err(e);
                    }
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

    fn call_batch_on(
        &mut self,
        session_id: Option<&str>,
        commands: &[(&str, Value)],
    ) -> Result<()> {
        if commands.is_empty() {
            return Ok(());
        }
        if self.poisoned {
            return Err(Error::tool("CDP WebSocket connection is closed/poisoned"));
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
            if let Some(sid) = session_id {
                msg["sessionId"] = json!(sid);
            }
            if let Err(e) = self.send_frame(0x1, msg.to_string().as_bytes()) {
                self.poisoned = true;
                return Err(e);
            }
            pending.insert(id);
        }
        let mut first_cdp_err: Option<Error> = None;
        while !pending.is_empty() {
            let text = match self.recv_text_message() {
                Ok(t) => t,
                Err(e) => {
                    self.poisoned = true;
                    return Err(e);
                }
            };
            let val: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(e) => {
                    self.poisoned = true;
                    return Err(Error::tool(format!("invalid CDP JSON frame: {e}")));
                }
            };
            if val.get("method").and_then(Value::as_str) == Some("Page.javascriptDialogOpening") {
                let ev_sid = val.get("sessionId").and_then(Value::as_str);
                if session_id == ev_sid {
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
                    if let Err(e) = self.send_frame(0x1, dismiss.to_string().as_bytes()) {
                        self.poisoned = true;
                        return Err(e);
                    }
                }
                continue;
            }
            if let Some(id) = val.get("id").and_then(Value::as_u64) {
                if pending.remove(&id) {
                    if let Some(err) = val.get("error") {
                        if first_cdp_err.is_none() {
                            let msg = err["message"].as_str().unwrap_or("CDP error");
                            first_cdp_err =
                                Some(Error::tool(format!("CDP batch command error: {msg}")));
                        }
                    }
                }
            }
        }
        if let Some(err) = first_cdp_err {
            return Err(err);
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
            browser_context_id: None,
        };
        let serialized = serde_json::to_string(&tab).unwrap();
        assert!(
            !serialized.contains("ws://"),
            "ws_url must not leak to serialized model payload: {serialized}"
        );
    }

    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn read_ws_client_frame(stream: &mut TcpStream) -> Option<(u8, Vec<u8>)> {
        let mut hdr = [0u8; 2];
        if stream.read_exact(&mut hdr).is_err() {
            return None;
        }
        let opcode = hdr[0] & 0x0F;
        let masked = (hdr[1] & 0x80) != 0;
        let len_code = (hdr[1] & 0x7F) as usize;
        let payload_len = if len_code < 126 {
            len_code
        } else if len_code == 126 {
            let mut ext = [0u8; 2];
            if stream.read_exact(&mut ext).is_err() {
                return None;
            }
            u16::from_be_bytes(ext) as usize
        } else {
            let mut ext = [0u8; 8];
            if stream.read_exact(&mut ext).is_err() {
                return None;
            }
            u64::from_be_bytes(ext) as usize
        };
        let mut mask = [0u8; 4];
        if masked && stream.read_exact(&mut mask).is_err() {
            return None;
        }
        let mut payload = vec![0u8; payload_len];
        if payload_len > 0 && stream.read_exact(&mut payload).is_err() {
            return None;
        }
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i & 3];
            }
        }
        Some((opcode, payload))
    }

    fn write_ws_server_text(stream: &mut TcpStream, text: &str) -> std::io::Result<()> {
        let payload = text.as_bytes();
        let mut frame = Vec::with_capacity(payload.len() + 10);
        frame.push(0x81);
        if payload.len() < 126 {
            frame.push(payload.len() as u8);
        } else if payload.len() <= 65535 {
            frame.push(126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            frame.push(127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(payload);
        stream.write_all(&frame)
    }

    fn spawn_mock_cdp_server<F>(handler: F) -> (u16, Arc<AtomicUsize>, Arc<AtomicBool>)
    where
        F: Fn(usize, &str, &Value) -> Option<Value> + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock CDP port");
        let port = listener.local_addr().unwrap().port();
        let _ = listener.set_nonblocking(true);
        let handshakes = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let handshakes_bg = Arc::clone(&handshakes);
        let stop_bg = Arc::clone(&stop);
        let handler = Arc::new(handler);

        std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let hs = Arc::clone(&handshakes_bg);
                        let stop_conn = Arc::clone(&stop_bg);
                        let handler = Arc::clone(&handler);
                        std::thread::spawn(move || {
                            let mut buf = Vec::with_capacity(1024);
                            let mut tmp = [0u8; 512];
                            let header_end = loop {
                                match stream.read(&mut tmp) {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => {
                                        buf.extend_from_slice(&tmp[..n]);
                                        if let Some(pos) =
                                            buf.windows(4).position(|w| w == b"\r\n\r\n")
                                        {
                                            break pos + 4;
                                        }
                                    }
                                }
                            };
                            let req_str = String::from_utf8_lossy(&buf[..header_end]);
                            let first_line = req_str.lines().next().unwrap_or("");
                            if first_line.starts_with("GET /json/version") {
                                let body = format!(
                                    r#"{{"Browser":"MockChrome","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/browser/mock"}}"#
                                );
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                );
                                let _ = stream.write_all(resp.as_bytes());
                                return;
                            }
                            let ws_key = req_str.lines().find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.trim()
                                    .eq_ignore_ascii_case("Sec-WebSocket-Key")
                                    .then(|| v.trim().to_string())
                            });
                            let Some(key) = ws_key else {
                                return;
                            };
                            let conn_num = hs.fetch_add(1, Ordering::SeqCst) + 1;
                            let accept = websocket_accept_key(&key);
                            let upgrade = format!(
                                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                            );
                            if stream.write_all(upgrade.as_bytes()).is_err() {
                                return;
                            }
                            while !stop_conn.load(Ordering::Relaxed) {
                                let Some((opcode, payload)) = read_ws_client_frame(&mut stream)
                                else {
                                    break;
                                };
                                if opcode == 0x8 {
                                    break;
                                }
                                if opcode != 0x1 {
                                    continue;
                                }
                                let Ok(req) = serde_json::from_slice::<Value>(&payload) else {
                                    break;
                                };
                                let id = req["id"].as_u64().unwrap_or(0);
                                let method = req["method"].as_str().unwrap_or("").to_string();
                                match handler(conn_num, &method, &req) {
                                    Some(mut resp) => {
                                        if resp.get("id").is_none() {
                                            resp["id"] = json!(id);
                                        }
                                        if write_ws_server_text(&mut stream, &resp.to_string())
                                            .is_err()
                                        {
                                            break;
                                        }
                                    }
                                    None => break,
                                }
                            }
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        (port, handshakes, stop)
    }

    #[test]
    fn pooled_browser_ws_reuses_single_handshake_and_reconnects_when_dropped() {
        let tabs = Arc::new(Mutex::new(vec![json!({
            "targetId": "T1",
            "type": "page",
            "title": "Home",
            "url": "https://example.com",
            "browserContextId": "BC1"
        })]));
        let drop_once = Arc::new(AtomicBool::new(false));
        let tabs_h = Arc::clone(&tabs);
        let drop_h = Arc::clone(&drop_once);

        let (port, handshakes, stop) = spawn_mock_cdp_server(move |conn_num, method, req| {
            if method == "Target.getTargets" {
                let list = tabs_h.lock().unwrap().clone();
                return Some(json!({ "result": { "targetInfos": list } }));
            }
            if method == "Target.attachToTarget" {
                return Some(json!({ "result": { "sessionId": format!("S-{conn_num}") } }));
            }
            if method == "Target.createTarget" {
                let url = req["params"]["url"].as_str().unwrap_or("about:blank");
                tabs_h.lock().unwrap().push(json!({
                    "targetId": "T2",
                    "type": "page",
                    "title": "Tab Two",
                    "url": url,
                    "browserContextId": "BC1"
                }));
                return Some(json!({ "result": { "targetId": "T2" } }));
            }
            if method == "Target.closeTarget" {
                let tid = req["params"]["targetId"].as_str().unwrap_or("");
                tabs_h
                    .lock()
                    .unwrap()
                    .retain(|t| t["targetId"].as_str() != Some(tid));
                return Some(json!({ "result": {} }));
            }
            if method == "Runtime.evaluate" {
                if drop_h.swap(false, Ordering::SeqCst) {
                    return None;
                }
                let expr = req["params"]["expression"].as_str().unwrap_or("");
                if expr.contains("data-rune-idx") {
                    return Some(json!({
                        "result": {
                            "result": {
                                "value": {
                                    "url": "https://example.com",
                                    "title": "Home",
                                    "vw": 1280,
                                    "vh": 800,
                                    "sx": 0,
                                    "sy": 0,
                                    "sh": 800,
                                    "elements": [],
                                    "text_excerpt": format!("conn-{conn_num}")
                                }
                            }
                        }
                    }));
                }
                return Some(json!({
                    "result": {
                        "result": {
                            "value": { "url": "https://example.com", "title": "Home" }
                        }
                    }
                }));
            }
            Some(json!({ "result": {} }))
        });

        set_attached_browser_ws(
            port,
            format!("ws://127.0.0.1:{port}/devtools/browser/mock"),
            None,
            true,
            None,
            Some("Mock Chrome".into()),
        );

        let listed = browser_tabs_for_profile(Some(port), None).unwrap();
        assert_eq!(listed.len(), 1);
        let snap1 = browser_snapshot_for_profile(Some(port), Some("T1"), None).unwrap();
        assert_eq!(snap1.text_excerpt, "conn-1");
        let eval_rep = browser_action_for_profile(
            Some(port),
            Some("T1"),
            None,
            "eval",
            None,
            None,
            Some("1 + 1"),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(eval_rep.verified);
        let nt = browser_action_for_profile(
            Some(port),
            None,
            None,
            "new_tab",
            None,
            None,
            Some("about:blank"),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(nt.tab_id, "T2");
        let ct = browser_action_for_profile(
            Some(port),
            Some("T2"),
            None,
            "close_tab",
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(ct.verified);
        assert_eq!(
            handshakes.load(Ordering::SeqCst),
            1,
            "pooled browser WS must reuse a single handshake across multiple tab/session operations"
        );

        // Simulate abrupt WS disconnect on next Runtime.evaluate: must auto-evict, reconnect, and succeed!
        drop_once.store(true, Ordering::SeqCst);
        let snap2 = browser_snapshot_for_profile(Some(port), Some("T1"), None).unwrap();
        assert_eq!(snap2.text_excerpt, "conn-2");
        assert_eq!(
            handshakes.load(Ordering::SeqCst),
            2,
            "broken pooled WS must automatically reconnect once"
        );

        let _ = take_owned_cdp_for_port(port);
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn ws_client_honors_caller_timeout_after_http_101_without_12s_reset() {
        let (port, _hs, stop) = spawn_mock_cdp_server(|_conn, _method, _req| {
            std::thread::sleep(Duration::from_millis(320));
            Some(json!({ "result": {} }))
        });
        let url = format!("ws://127.0.0.1:{port}/devtools/browser/mock");

        let caller = Duration::from_millis(90);
        let mut ws_fast = WsClient::connect_with_timeout(&url, caller).unwrap();
        // Linux rounds SO_RCVTIMEO up to the timer quantum, so the observed
        // value can sit a few ms above the requested caller timeout.
        let read = ws_fast.stream.read_timeout().unwrap();
        assert!(
            read.is_some(),
            "read timeout must NOT be overwritten to 12s after HTTP 101"
        );
        assert_ne!(
            read,
            Some(Duration::from_secs(12)),
            "read timeout must NOT be overwritten to 12s after HTTP 101"
        );
        assert!(
            read >= Some(caller) && read <= Some(caller + Duration::from_millis(10)),
            "read timeout {read:?} must stay within {caller:?}..+10ms after HTTP 101"
        );
        let started = Instant::now();
        let err = ws_fast
            .call_on(None, "Browser.getVersion", json!({}))
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "caller 90ms timeout must fire promptly instead of waiting 12s (took {elapsed:?}): {err}"
        );
        assert!(
            ws_fast.poisoned,
            "timed-out WS client must be marked poisoned"
        );

        let ws_default = WsClient::connect(&url).unwrap();
        assert_eq!(
            ws_default.stream.read_timeout().unwrap(),
            Some(CDP_WS_IO_TIMEOUT),
            "default WsClient timeout must respect 30s CDP_WS_IO_TIMEOUT"
        );
        drop(ws_default);
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn snapshot_and_navigate_do_not_swallow_errors_into_empty_or_stale_output() {
        let (port, _hs, stop) = spawn_mock_cdp_server(|_conn, method, req| match method {
            "Target.getTargets" => Some(json!({
                "result": {
                    "targetInfos": [{
                        "targetId": "T1",
                        "type": "page",
                        "title": "Stale Title",
                        "url": "https://stale.example",
                        "browserContextId": "BC1"
                    }]
                }
            })),
            "Target.attachToTarget" => Some(json!({ "result": { "sessionId": "S1" } })),
            "Page.enable" | "Page.navigate" => Some(json!({ "result": {} })),
            "Runtime.evaluate" => {
                let expr = req["params"]["expression"].as_str().unwrap_or("");
                if expr.contains("data-rune-idx") {
                    Some(json!({
                        "result": {
                            "exceptionDetails": { "text": "ReferenceError: dom_boom" }
                        }
                    }))
                } else if expr.contains("document.readyState") {
                    None
                } else {
                    Some(json!({ "result": { "result": { "value": true } } }))
                }
            }
            _ => Some(json!({ "result": {} })),
        });

        set_attached_browser_ws(
            port,
            format!("ws://127.0.0.1:{port}/devtools/browser/mock"),
            None,
            true,
            None,
            None,
        );

        let snap_err = browser_snapshot_for_profile(Some(port), Some("T1"), None)
            .unwrap_err()
            .to_string();
        assert!(
            snap_err.contains("dom_boom"),
            "snapshot must propagate JS error instead of returning empty elements: {snap_err}"
        );

        let nav_err =
            browser_navigate_for_profile(Some(port), Some("T1"), None, "https://next.example")
                .unwrap_err();
        assert!(
            !nav_err.to_string().is_empty(),
            "navigate must propagate ready-state connection failure instead of returning stale tab URL/title"
        );

        let _ = take_owned_cdp_for_port(port);
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn multi_profile_routing_isolates_accounts_and_scoped_tabs() {
        // 1. Separate browser ports for Account A and Account B: opening B must not overwrite A.
        let (port_a, _hs_a, stop_a) = spawn_mock_cdp_server(|_conn, method, _req| match method {
            "Target.getTargets" => Some(json!({
                "result": {
                    "targetInfos": [{
                        "targetId": "TA1",
                        "type": "page",
                        "title": "Account A",
                        "url": "https://a.example",
                        "browserContextId": "BC_A"
                    }]
                }
            })),
            _ => Some(json!({ "result": {} })),
        });
        let (port_b, _hs_b, stop_b) = spawn_mock_cdp_server(|_conn, method, _req| match method {
            "Target.getTargets" => Some(json!({
                "result": {
                    "targetInfos": [{
                        "targetId": "TB1",
                        "type": "page",
                        "title": "Account B",
                        "url": "https://b.example",
                        "browserContextId": "BC_B"
                    }]
                }
            })),
            _ => Some(json!({ "result": {} })),
        });

        set_attached_browser_ws(
            port_a,
            format!("ws://127.0.0.1:{port_a}/devtools/browser/a"),
            Some("TA1".into()),
            false,
            None,
            None,
        );
        record_profile_route(
            "rune-acct-a",
            port_a,
            None,
            None,
            Some("BC_A".into()),
            Some("TA1".into()),
        );
        set_attached_browser_ws(
            port_b,
            format!("ws://127.0.0.1:{port_b}/devtools/browser/b"),
            Some("TB1".into()),
            false,
            None,
            None,
        );
        record_profile_route(
            "rune-acct-b",
            port_b,
            None,
            None,
            Some("BC_B".into()),
            Some("TB1".into()),
        );

        assert_eq!(
            active_cdp_port_for_profile(Some("rune-acct-a")),
            Some(port_a)
        );
        assert_eq!(
            active_cdp_port_for_profile(Some("rune-acct-b")),
            Some(port_b)
        );
        let tabs_a = browser_tabs_for_profile(None, Some("rune-acct-a")).unwrap();
        let tabs_b = browser_tabs_for_profile(None, Some("rune-acct-b")).unwrap();
        assert_eq!(
            tabs_a.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["TA1"]
        );
        assert_eq!(
            tabs_b.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["TB1"]
        );

        let _ = take_owned_cdp_for_port(port_a);
        let _ = take_owned_cdp_for_port(port_b);
        stop_a.store(true, Ordering::Relaxed);
        stop_b.store(true, Ordering::Relaxed);

        // 2. Shared browser port with two profiles scoped by browserContextId + owned_tab_ids.
        let seen_create_bcid = Arc::new(Mutex::new(None::<String>));
        let seen_bcid_h = Arc::clone(&seen_create_bcid);
        let shared_tabs = Arc::new(Mutex::new(vec![
            json!({
                "targetId": "SH_A1",
                "type": "page",
                "title": "Prof A Tab",
                "url": "https://a.example",
                "browserContextId": "CTX_A"
            }),
            json!({
                "targetId": "SH_B1",
                "type": "page",
                "title": "Prof B Tab",
                "url": "https://b.example",
                "browserContextId": "CTX_B"
            }),
        ]));
        let shared_tabs_h = Arc::clone(&shared_tabs);
        let (port_s, _hs_s, stop_s) =
            spawn_mock_cdp_server(move |_conn, method, req| match method {
                "Target.getTargets" => {
                    let list = shared_tabs_h.lock().unwrap().clone();
                    Some(json!({ "result": { "targetInfos": list } }))
                }
                "Target.createTarget" => {
                    let bcid = req["params"]["browserContextId"]
                        .as_str()
                        .map(str::to_string);
                    *seen_bcid_h.lock().unwrap() = bcid.clone();
                    shared_tabs_h.lock().unwrap().push(json!({
                        "targetId": "SH_B2",
                        "type": "page",
                        "title": "Prof B New",
                        "url": "about:blank",
                        "browserContextId": bcid.unwrap_or_else(|| "CTX_B".into())
                    }));
                    Some(json!({ "result": { "targetId": "SH_B2" } }))
                }
                "Target.closeTarget" => {
                    let tid = req["params"]["targetId"].as_str().unwrap_or("");
                    shared_tabs_h
                        .lock()
                        .unwrap()
                        .retain(|t| t["targetId"].as_str() != Some(tid));
                    Some(json!({ "result": {} }))
                }
                _ => Some(json!({ "result": {} })),
            });

        set_attached_browser_ws(
            port_s,
            format!("ws://127.0.0.1:{port_s}/devtools/browser/shared"),
            None,
            true,
            None,
            None,
        );
        record_profile_route(
            "Profile A",
            port_s,
            None,
            Some("Default".into()),
            Some("CTX_A".into()),
            Some("SH_A1".into()),
        );
        record_profile_route(
            "Profile B",
            port_s,
            None,
            Some("Profile 1".into()),
            Some("CTX_B".into()),
            Some("SH_B1".into()),
        );

        let a_tabs = browser_tabs_for_profile(Some(port_s), Some("Profile A")).unwrap();
        let b_tabs = browser_tabs_for_profile(Some(port_s), Some("Profile B")).unwrap();
        assert_eq!(
            a_tabs.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["SH_A1"]
        );
        assert_eq!(
            b_tabs.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["SH_B1"]
        );

        let new_b = browser_action_for_profile(
            Some(port_s),
            None,
            Some("Profile B"),
            "new_tab",
            None,
            None,
            Some("about:blank"),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(new_b.tab_id, "SH_B2");
        assert_eq!(seen_create_bcid.lock().unwrap().as_deref(), Some("CTX_B"));

        let a_after = browser_tabs_for_profile(Some(port_s), Some("Profile A")).unwrap();
        let b_after = browser_tabs_for_profile(Some(port_s), Some("Profile B")).unwrap();
        assert_eq!(
            a_after.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["SH_A1"]
        );
        assert_eq!(
            b_after.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["SH_B1", "SH_B2"]
        );

        let closed_b2 = browser_action_for_profile(
            Some(port_s),
            Some("SH_B2"),
            Some("Profile B"),
            "close_tab",
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(closed_b2.verified);
        let b_final = browser_tabs_for_profile(Some(port_s), Some("Profile B")).unwrap();
        assert_eq!(
            b_final.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["SH_B1"]
        );

        let _ = take_owned_cdp_for_port(port_s);
        stop_s.store(true, Ordering::Relaxed);
    }

    #[test]
    fn rune_profile_reattaches_live_port_from_devtools_active_port() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind live port");
        let port = listener.local_addr().unwrap().port();
        let dir =
            std::env::temp_dir().join(format!("rune-cdp-reattach-{}-{}", std::process::id(), port));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("DevToolsActivePort"),
            format!("{port}\n/devtools/browser/reattach-uuid\n"),
        )
        .unwrap();

        let found = find_live_session_for_rune_dir("rune:acct-reattach", &dir);
        assert_eq!(found, Some(port));
        assert_eq!(
            browser_ws_for_port(port).map(|(u, _)| u),
            Some(format!(
                "ws://127.0.0.1:{port}/devtools/browser/reattach-uuid"
            ))
        );

        let _ = take_owned_cdp_for_port(port);
        drop(listener);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
