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
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    command_with_desktop_env, downscale_png, find_matching_window, invalidate_window_cache,
    list_windows, png_dimensions, Capture, LaunchReport, MAX_SCREENSHOT_EDGE,
};
use crate::error::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChromeProfile {
    pub directory: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserTab {
    pub id: String,
    pub title: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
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
    last_tab_id: Option<String>,
    pid: Option<u32>,
}

static ACTIVE_CDP: Mutex<ActiveCdpState> = Mutex::new(ActiveCdpState {
    port: None,
    last_tab_id: None,
    pid: None,
});

pub fn active_cdp_port() -> Option<u16> {
    let port = crate::panic::lock(&ACTIVE_CDP).port?;
    if cdp_http_get(port, "/json/version").is_ok() {
        Some(port)
    } else {
        None
    }
}

pub fn set_active_cdp(port: u16, tab_id: Option<String>, pid: Option<u32>) {
    let mut guard = crate::panic::lock(&ACTIVE_CDP);
    guard.port = Some(port);
    if tab_id.is_some() {
        guard.last_tab_id = tab_id;
    }
    if pid.is_some() {
        guard.pid = pid;
    }
}

fn resolve_cdp_port(explicit: Option<u16>) -> Result<u16> {
    if let Some(p) = explicit {
        if cdp_http_get(p, "/json/version").is_ok() {
            set_active_cdp(p, None, None);
            return Ok(p);
        }
        return Err(Error::NotFound(format!(
            "no Chrome DevTools endpoint is listening on 127.0.0.1:{p}. Call `launch_chrome` first."
        )));
    }
    if let Some(p) = crate::panic::lock(&ACTIVE_CDP).port {
        if cdp_http_get(p, "/json/version").is_ok() {
            return Ok(p);
        }
    }
    for candidate in [9222u16, 9223, 9224, 9229] {
        if cdp_http_get(candidate, "/json/version").is_ok() {
            set_active_cdp(candidate, None, None);
            return Ok(candidate);
        }
    }
    Err(Error::NotFound(
        "no active Chrome CDP session found. Launch the browser first with `launch_chrome`.".into(),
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

/// Locate an installed Chromium-family browser executable across Linux, macOS,
/// and Windows.
pub fn find_chrome_binary() -> Option<String> {
    if cfg!(target_os = "macos") {
        for path in [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        ] {
            if Path::new(path).is_file() {
                return Some(path.to_string());
            }
        }
        for bin in [
            "google-chrome",
            "chromium",
            "Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        ] {
            if let Some(p) = crate::platform::find_program(bin) {
                return Some(p.display().to_string());
            }
        }
        None
    } else if cfg!(target_os = "windows") {
        for bin in ["chrome", "msedge", "chromium"] {
            if let Some(p) = crate::platform::find_program(bin) {
                return Some(p.display().to_string());
            }
        }
        let mut candidates = vec![
            PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
            PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
            PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
        ];
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let base = PathBuf::from(local);
            candidates.push(base.join(r"Google\Chrome\Application\chrome.exe"));
            candidates.push(base.join(r"Microsoft\Edge\Application\msedge.exe"));
        }
        candidates
            .into_iter()
            .find(|p| p.is_file())
            .map(|p| p.display().to_string())
    } else {
        for bin in [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "microsoft-edge",
            "microsoft-edge-stable",
            "brave-browser",
        ] {
            if let Some(p) = crate::platform::find_program(bin) {
                return Some(p.display().to_string());
            }
        }
        None
    }
}

/// Enumerate local Chrome user profiles from `Local State` (`Default`, `Profile 1`, etc.).
pub fn list_chrome_profiles() -> Vec<ChromeProfile> {
    let Some(home) = crate::platform::home_dir() else {
        return Vec::new();
    };
    let candidates = if cfg!(target_os = "macos") {
        vec![
            home.join("Library/Application Support/Google/Chrome/Local State"),
            home.join("Library/Application Support/Chromium/Local State"),
            home.join("Library/Application Support/Microsoft Edge/Local State"),
        ]
    } else if cfg!(target_os = "windows") {
        let local_app = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData/Local"));
        vec![
            local_app.join("Google/Chrome/User Data/Local State"),
            local_app.join("Microsoft/Edge/User Data/Local State"),
        ]
    } else {
        vec![
            home.join(".config/google-chrome/Local State"),
            home.join(".config/chromium/Local State"),
            home.join(".config/microsoft-edge/Local State"),
        ]
    };
    for path in candidates {
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Some(cache) = val
                    .pointer("/profile/info_cache")
                    .and_then(|v| v.as_object())
                {
                    let mut profiles: Vec<ChromeProfile> = cache
                        .iter()
                        .map(|(dir, info)| ChromeProfile {
                            directory: dir.clone(),
                            name: info["name"].as_str().unwrap_or(dir).to_string(),
                            email: info["user_name"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .map(str::to_string),
                        })
                        .collect();
                    profiles.sort_by(|a, b| a.directory.cmp(&b.directory));
                    return profiles;
                }
            }
        }
    }
    Vec::new()
}

/// Short directory path for Chrome's `--user-data-dir` so `SingletonSocket`
/// never exceeds Unix's 108-byte `sun_path` limit even when `TMPDIR` points to
/// a deep session scratch folder.
fn short_cdp_profile_dir(port: u16) -> PathBuf {
    if !cfg!(target_os = "windows") {
        let p = PathBuf::from(format!("/tmp/rune-cdp-{port}"));
        let _ = std::fs::create_dir_all(&p);
        return p;
    }
    let p = std::env::temp_dir().join(format!("rcdp-{port}"));
    let _ = std::fs::create_dir_all(&p);
    p
}

/// Launch a visible (or headless when requested) Chrome/Chromium/Edge session
/// with a guaranteed bound CDP port so subsequent `browser_*` actions run 100%
/// in the background without touching the user's cursor or focus.
pub fn launch_chrome(
    profile: Option<&str>,
    guest: bool,
    url: Option<&str>,
    debug_port: Option<u16>,
    headless: bool,
) -> Result<LaunchReport> {
    let bin = find_chrome_binary().ok_or_else(|| {
        Error::NotFound(
            "no Chromium-based browser (`google-chrome`, `chromium`, or `msedge`) was found on this machine"
                .into(),
        )
    })?;
    let port = debug_port.unwrap_or_else(pick_free_port);
    // If a CDP browser is already listening on `port`, reuse it and open/navigate tab.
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
        let win =
            find_matching_window(Some("chrome")).or_else(|| find_matching_window(Some("edge")));
        return Ok(LaunchReport {
            message: format!(
                "Connected to active Chrome CDP session on 127.0.0.1:{port} (tab `{}`). All browser operations run in the background without moving your cursor.",
                tab_id.as_deref().unwrap_or("default")
            ),
            pid: None,
            resolved: bin,
            window_handle: win.as_ref().map(|w| w.handle.clone()),
            window_title: win.as_ref().map(|w| w.title.clone()),
            cdp_port: Some(port),
            tab_id,
        });
    }

    let data_dir = short_cdp_profile_dir(port);
    let mut args = vec![
        format!("--remote-debugging-port={port}"),
        "--remote-allow-origins=*".to_string(),
        format!("--user-data-dir={}", data_dir.display()),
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
        // Containerized Linux distros running as root require --no-sandbox for Chromium.
        args.push("--no-sandbox".to_string());
        args.push("--disable-dev-shm-usage".to_string());
    }
    if guest {
        args.push("--guest".to_string());
    } else if let Some(p) = profile.map(str::trim).filter(|s| !s.is_empty()) {
        let profiles = list_chrome_profiles();
        let dir = profiles
            .iter()
            .find(|cp| {
                cp.directory.eq_ignore_ascii_case(p)
                    || cp.name.eq_ignore_ascii_case(p)
                    || cp
                        .email
                        .as_deref()
                        .is_some_and(|e| e.eq_ignore_ascii_case(p))
            })
            .map(|cp| cp.directory.clone())
            .unwrap_or_else(|| p.to_string());
        args.push(format!("--profile-directory={dir}"));
    }
    let initial_url = url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("about:blank");
    args.push("about:blank".to_string());

    let before_handles: Vec<String> = list_windows()
        .unwrap_or_default()
        .into_iter()
        .map(|w| w.handle)
        .collect();

    let err_log_path = data_dir.join("chrome-stderr.log");
    let stderr_cfg = std::fs::File::create(&err_log_path)
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null());
    let mut cmd = command_with_desktop_env(&bin);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr_cfg);
    if !cfg!(target_os = "windows") {
        // Prevent long RUNE scratch TMPDIR from breaking Chrome's SingletonSocket sun_path limit.
        cmd.env("TMPDIR", "/tmp");
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| Error::tool(format!("could not launch `{bin}`: {e}")))?;
    let pid = child.id();
    let _ = std::thread::Builder::new()
        .name("cu-chrome-reap".into())
        .spawn(move || {
            let _ = child.wait();
        });

    // Wait up to 20 seconds for the CDP HTTP endpoint and a real page target
    // (returns in <1s on warm systems; tolerates cold-start profile creation on slower VMs).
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
        let _ = std::fs::remove_dir_all(&data_dir);
        return Err(Error::tool(format!(
            "launched `{bin}` (PID {pid}) but its CDP endpoint on 127.0.0.1:{port} did not become ready within 20s ({stderr_tail})"
        )));
    }
    invalidate_window_cache();
    let tab_id = first_tab.as_ref().map(|t| t.id.clone());
    set_active_cdp(port, tab_id.clone(), Some(pid));

    // Perform deterministic CDP Page.navigate if an initial URL was given.
    if initial_url != "about:blank" {
        if let Some(ref tid) = tab_id {
            let _ = browser_navigate(Some(port), Some(tid), initial_url);
        }
    }

    let new_win = if !use_headless {
        list_windows().ok().and_then(|wins| {
            wins.iter()
                .find(|w| w.pid == Some(pid) || !before_handles.contains(&w.handle))
                .or_else(|| {
                    wins.iter().find(|w| {
                        let a = w.app.to_ascii_lowercase();
                        a.contains("chrome") || a.contains("chromium") || a.contains("edge")
                    })
                })
                .cloned()
        })
    } else {
        None
    };

    let mode_note = if use_headless {
        "headless CDP mode"
    } else {
        "visible window + background CDP mode (0% cursor/focus interruption)"
    };
    let mut message = format!("Launched Chrome (PID {pid}, CDP 127.0.0.1:{port}, {mode_note}).");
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
    })
}

fn list_tabs_on_port(port: u16) -> Result<Vec<BrowserTab>> {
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
            "Chrome on 127.0.0.1:{port} has no open page tabs"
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

fn wait_for_ready_state(port: u16, tab_id: &str, timeout: Duration) -> Result<(String, String)> {
    let tab = resolve_tab(port, Some(tab_id))?;
    let mut ws = WsClient::connect(&tab.ws_url)?;
    let deadline = Instant::now() + timeout;
    loop {
        let res = ws.call(
            "Runtime.evaluate",
            json!({
                "expression": "({ready: document.readyState, url: String(location.href || ''), title: String(document.title || ''), hasBody: Boolean(document.body && document.body.children && document.body.children.length > 0)})",
                "returnByValue": true
            }),
        )?;
        let val = &res["result"]["value"];
        let ready = val["ready"].as_str().unwrap_or("");
        let url = val["url"].as_str().unwrap_or(&tab.url).to_string();
        let title = val["title"].as_str().unwrap_or(&tab.title).to_string();
        let has_body = val["hasBody"].as_bool().unwrap_or(false);
        if (url != "about:blank" && !url.is_empty() && ready == "complete" && has_body)
            || Instant::now() >= deadline
        {
            return Ok((url, title));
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
    let mut ws = WsClient::connect(&tab.ws_url)?;
    let _ = ws.call("Page.enable", json!({}));
    match target.to_ascii_lowercase().as_str() {
        "back" => {
            let _ = ws.call(
                "Runtime.evaluate",
                json!({"expression": "history.back(); true", "returnByValue": true}),
            )?;
        }
        "forward" => {
            let _ = ws.call(
                "Runtime.evaluate",
                json!({"expression": "history.forward(); true", "returnByValue": true}),
            )?;
        }
        "reload" => {
            let _ = ws.call("Page.reload", json!({}))?;
        }
        _ => {
            let nav = ws.call("Page.navigate", json!({ "url": target }))?;
            if let Some(err) = nav["errorText"].as_str().filter(|s| !s.is_empty()) {
                return Err(Error::tool(format!(
                    "CDP navigation to `{target}` failed: {err}"
                )));
            }
        }
    }
    drop(ws);
    std::thread::sleep(Duration::from_millis(80));
    let (final_url, final_title) = wait_for_ready_state(port, &tab.id, Duration::from_secs(6))
        .unwrap_or((target.into(), tab.title));
    Ok(BrowserActionReport {
        cdp_port: port,
        tab_id: tab.id.clone(),
        action: "navigate".into(),
        url: final_url.clone(),
        title: final_title.clone(),
        verified: true,
        delivery: "cdp_background".into(),
        summary: format!(
            "Navigated tab `{}` to `{final_url}` (title: `{final_title}`).",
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
    let mut ws = WsClient::connect(&tab.ws_url)?;
    let js = r#"
(() => {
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
        if (el.id) {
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
        viewport_width: val["vw"].as_u64().unwrap_or(1280) as u32,
        viewport_height: val["vh"].as_u64().unwrap_or(800) as u32,
        scroll_x: val["sx"].as_i64().unwrap_or(0) as i32,
        scroll_y: val["sy"].as_i64().unwrap_or(0) as i32,
        scroll_height: val["sh"].as_u64().unwrap_or(800) as u32,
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
    scroll_delta: Option<i32>,
) -> Result<BrowserActionReport> {
    let port = resolve_cdp_port(cdp_port)?;
    let kind = action.trim().to_ascii_lowercase();

    match kind.as_str() {
        "new_tab" => {
            let target_url = text
                .or(selector)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("about:blank");
            let path = format!("/json/new?{target_url}");
            let body =
                cdp_http_request(port, "PUT", &path).or_else(|_| cdp_http_get(port, &path))?;
            let val: Value = serde_json::from_str(&body).unwrap_or_default();
            let new_id = val["id"].as_str().unwrap_or("").to_string();
            if !new_id.is_empty() {
                set_active_cdp(port, Some(new_id.clone()), None);
            }
            return Ok(BrowserActionReport {
                cdp_port: port,
                tab_id: new_id.clone(),
                action: "new_tab".into(),
                url: target_url.to_string(),
                title: val["title"].as_str().unwrap_or("").to_string(),
                verified: !new_id.is_empty(),
                delivery: "cdp_background".into(),
                summary: format!("Opened new browser tab `{new_id}` -> `{target_url}`."),
                value: None,
            });
        }
        "close_tab" => {
            let tab = resolve_tab(port, tab_id)?;
            let _ = cdp_http_get(port, &format!("/json/close/{}", tab.id))?;
            return Ok(BrowserActionReport {
                cdp_port: port,
                tab_id: tab.id.clone(),
                action: "close_tab".into(),
                url: tab.url,
                title: tab.title,
                verified: true,
                delivery: "cdp_background".into(),
                summary: format!("Closed browser tab `{}`.", tab.id),
                value: None,
            });
        }
        "activate_tab" => {
            let tab = resolve_tab(port, tab_id.or(selector))?;
            let _ = cdp_http_get(port, &format!("/json/activate/{}", tab.id))?;
            set_active_cdp(port, Some(tab.id.clone()), None);
            return Ok(BrowserActionReport {
                cdp_port: port,
                tab_id: tab.id.clone(),
                action: "activate_tab".into(),
                url: tab.url.clone(),
                title: tab.title.clone(),
                verified: true,
                delivery: "cdp_background".into(),
                summary: format!("Activated browser tab `{}` (`{}`).", tab.id, tab.title),
                value: None,
            });
        }
        _ => {}
    }

    let tab = resolve_tab(port, tab_id)?;
    let mut ws = WsClient::connect(&tab.ws_url)?;

    match kind.as_str() {
        "click" => {
            if element_index.is_some() || selector.map(str::trim).filter(|s| !s.is_empty()).is_some() {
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
            } else if let Some((x, y)) = coords {
                for (ev_type, button, count) in [
                    ("mouseMoved", "none", 0),
                    ("mousePressed", "left", 1),
                    ("mouseReleased", "left", 1),
                ] {
                    ws.call(
                        "Input.dispatchMouseEvent",
                        json!({
                            "type": ev_type,
                            "x": x,
                            "y": y,
                            "button": button,
                            "clickCount": count
                        }),
                    )?;
                }
                let (url, title) = current_url_title(&mut ws, &tab);
                Ok(BrowserActionReport {
                    cdp_port: port,
                    tab_id: tab.id,
                    action: "click".into(),
                    url,
                    title,
                    verified: true,
                    delivery: "cdp_background".into(),
                    summary: format!("Dispatched CDP background click at ({x}, {y})."),
                    value: None,
                })
            } else {
                Err(Error::invalid(
                    "`browser_action` with `click` requires `element_index`, `selector`, or `x` and `y`",
                ))
            }
        }
        "fill" | "type" => {
            let input_text = text.ok_or_else(|| {
                Error::invalid(format!("`browser_action` `{kind}` requires `text`"))
            })?;
            if element_index.is_some() || selector.map(str::trim).filter(|s| !s.is_empty()).is_some() {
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
                    verified: true,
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
                    return {{ ok: true, selected_value: el.value, selected_text: (opt.text || '').trim() }};
                }})()"#
            );
            let res = ws.call(
                "Runtime.evaluate",
                json!({ "expression": js, "returnByValue": true }),
            )?;
            let v = &res["result"]["value"];
            if !v["ok"].as_bool().unwrap_or(false) {
                return Err(Error::NotFound(format!(
                    "could not select `{wanted}`: {}",
                    v["error"].as_str().unwrap_or("not found")
                )));
            }
            let (url, title) = current_url_title(&mut ws, &tab);
            Ok(BrowserActionReport {
                cdp_port: port,
                tab_id: tab.id,
                action: "select".into(),
                url,
                title,
                verified: true,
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
            let pixels = delta * 120;
            let res = ws.call(
                "Runtime.evaluate",
                json!({
                    "expression": format!("window.scrollBy(0, {pixels}); ({{scrollY: Math.round(window.scrollY)}})"),
                    "returnByValue": true
                }),
            )?;
            let sy = res["result"]["value"]["scrollY"].as_i64().unwrap_or(0);
            let (url, title) = current_url_title(&mut ws, &tab);
            Ok(BrowserActionReport {
                cdp_port: port,
                tab_id: tab.id,
                action: "scroll".into(),
                url,
                title,
                verified: true,
                delivery: "cdp_background".into(),
                summary: format!("Scrolled browser tab by {pixels}px (scrollY={sy})."),
                value: Some(json!({ "scroll_y": sy })),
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
            if let Some(exc) = res.get("exceptionDetails") {
                return Err(Error::tool(format!(
                    "JavaScript evaluation threw an exception: {}",
                    exc["text"].as_str().unwrap_or("exception")
                )));
            }
            let val = res["result"]["value"].clone();
            let (url, title) = current_url_title(&mut ws, &tab);
            Ok(BrowserActionReport {
                cdp_port: port,
                tab_id: tab.id,
                action: "eval".into(),
                url,
                title,
                verified: true,
                delivery: "cdp_background".into(),
                summary: format!("Evaluated JavaScript in tab: {val}"),
                value: Some(val),
            })
        }
        other => Err(Error::invalid(format!(
            "unknown `browser_action` kind `{other}` (expected `click`, `fill`, `type`, `press`, `select`, `scroll`, `eval`, `new_tab`, `close_tab`, or `activate_tab`)"
        ))),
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
    let mut ws = WsClient::connect(&tab.ws_url)?;
    let res = ws.call(
        "Page.captureScreenshot",
        json!({
            "format": "png",
            "fromSurface": true
        }),
    )?;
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
    let scale = if orig.0 == 0 {
        1.0
    } else {
        sent.0 as f64 / orig.0 as f64
    };
    Ok(Capture {
        path: out_path.to_path_buf(),
        orig_width: orig.0,
        orig_height: orig.1,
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

/// Gracefully close the CDP browser instance on `cdp_port` and remove its
/// temporary user-data directory.
pub fn browser_close(cdp_port: Option<u16>) -> Result<()> {
    let port = resolve_cdp_port(cdp_port)?;
    if let Ok(tab) = resolve_tab(port, None) {
        if let Ok(mut ws) = WsClient::connect(&tab.ws_url) {
            let _ = ws.call("Browser.close", json!({}));
        }
    } else if let Ok(ver) = cdp_http_get(port, "/json/version") {
        if let Ok(val) = serde_json::from_str::<Value>(&ver) {
            if let Some(ws_url) = val["webSocketDebuggerUrl"].as_str() {
                if let Ok(mut ws) = WsClient::connect(ws_url) {
                    let _ = ws.call("Browser.close", json!({}));
                }
            }
        }
    }
    let dir = short_cdp_profile_dir(port);
    std::thread::sleep(Duration::from_millis(120));
    let _ = std::fs::remove_dir_all(dir);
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
            let code = if ch.is_ascii_alphabetic() {
                format!("Key{upper}")
            } else if ch.is_ascii_digit() {
                format!("Digit{ch}")
            } else {
                String::new()
            };
            (other.to_string(), code, upper as u32, "")
        }
        other => (other.to_string(), other.to_string(), 0, ""),
    };

    if dom_key == "Enter" && modifiers == 0 {
        // Also trigger form submit / active element click if focused inside an input.
        let _ = ws.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "rawKeyDown",
                "key": "Enter",
                "code": "Enter",
                "windowsVirtualKeyCode": 13,
                "nativeVirtualKeyCode": 13,
                "text": "\r",
                "unmodifiedText": "\r"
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
    loop {
        let n = match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if header_end.is_some() && content_len.is_none() => {
                let _ = e;
                break;
            }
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
    Ok(body.to_string())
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

struct WsClient {
    stream: TcpStream,
    buf: Vec<u8>,
    next_id: u64,
}

impl WsClient {
    fn connect(ws_url: &str) -> Result<Self> {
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
        let _ = stream.set_read_timeout(Some(Duration::from_secs(12)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(12)));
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
        })
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({
            "id": id,
            "method": method,
            "params": params
        });
        self.send_frame(0x1, msg.to_string().as_bytes())?;
        loop {
            let text = self.recv_text_message()?;
            let val: Value = serde_json::from_str(&text)
                .map_err(|e| Error::tool(format!("invalid CDP JSON frame: {e}")))?;
            if val.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = val.get("error") {
                    let msg = err["message"].as_str().unwrap_or("CDP error");
                    return Err(Error::tool(format!("CDP `{method}` error: {msg}")));
                }
                return Ok(val["result"].clone());
            }
        }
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
}
