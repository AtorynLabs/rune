//! Cross-platform desktop and browser automation backend (Option 1: Action Ladder).
//!
//! Architecture:
//! 1. **Browser (Chrome/Chromium/Edge via CDP)**: 100% background over WebSocket
//!    (`cdp.rs`), visible window on screen (unless headless is requested), zero
//!    cursor or focus interruption, identical across Linux (all distros, X11 and
//!    Wayland), Windows, and macOS.
//! 2. **Desktop GUI — Semantic Accessibility (`UIA` / `AX` / `AT-SPI2`)**: invokes
//!    controls (`Invoke`/`AXPress`/`do_action`) and sets editable text in the
//!    background without moving the user's cursor when the target element
//!    exposes an accessibility action.
//! 3. **Desktop GUI — Live Foreground Input**: honest live screen control via
//!    standard OS mechanisms (Linux X11 `xdotool`, Linux Wayland KWin EIS and
//!    cross-distro `xdg-desktop-portal` `RemoteDesktop` + `ScreenCast`/`Screenshot`,
//!    Windows Win32 `SendInput` + `PrintWindow`, macOS native CoreGraphics FFI).
//!    Never switches or mutates the user's virtual desktops.

pub mod apps;
pub mod cdp;
pub mod linux;
pub mod macos;
pub mod png_ops;
pub mod windows;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

pub use apps::{launch_app, list_installed_apps, split_app_command, InstalledApp, LaunchReport};
pub use cdp::{
    active_cdp_port, attach_devtools_active_port_dir, browser_action, browser_close,
    browser_navigate, browser_screenshot, browser_snapshot, browser_tabs, discover_browsers,
    find_chrome_binary, launch_chrome, launch_chrome_with_browser, list_chrome_profiles,
    probe_devtools_active_port, spawn_headless_devtools_active_port_for_test, validate_debug_port,
    BrowserActionReport, BrowserElement, BrowserInstall, BrowserSnapshot, BrowserTab,
    ChromeProfile,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayBackend {
    LinuxX11,
    LinuxWaylandKde,
    LinuxWaylandGnome,
    LinuxWaylandHyprland,
    LinuxWaylandSway,
    LinuxWaylandOther,
    Windows,
    MacOs,
    Headless,
}

impl DisplayBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LinuxX11 => "linux_x11",
            Self::LinuxWaylandKde => "linux_wayland_kde",
            Self::LinuxWaylandGnome => "linux_wayland_gnome",
            Self::LinuxWaylandHyprland => "linux_wayland_hyprland",
            Self::LinuxWaylandSway => "linux_wayland_sway",
            Self::LinuxWaylandOther => "linux_wayland_other",
            Self::Windows => "windows",
            Self::MacOs => "macos",
            Self::Headless => "headless",
        }
    }

    pub fn is_wayland(self) -> bool {
        matches!(
            self,
            Self::LinuxWaylandKde
                | Self::LinuxWaylandGnome
                | Self::LinuxWaylandHyprland
                | Self::LinuxWaylandSway
                | Self::LinuxWaylandOther
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilitiesStatus {
    pub os: String,
    pub backend: String,
    pub display_available: bool,
    pub window_listing: bool,
    pub screenshot: bool,
    pub accessibility: bool,
    pub raw_input: bool,
    pub raw_input_driver: String,
    pub browser_cdp: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chrome_binary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_cdp_port: Option<u16>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub handle: String,
    pub title: String,
    pub app: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiElement {
    pub role: String,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<String>,
    #[serde(default)]
    pub editable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

impl UiElement {
    pub fn center(&self) -> (i32, i32) {
        (
            self.x + (self.width as i32) / 2,
            self.y + (self.height as i32) / 2,
        )
    }
}

#[derive(Debug, Clone)]
pub enum A11yActionResult {
    Confirmed {
        element: UiElement,
        action: String,
        verified: bool,
    },
    FallbackNeeded {
        element: Option<UiElement>,
        reason: String,
    },
}

/// Detect the active desktop display server / compositor without failing in headless environments.
pub fn display_backend() -> DisplayBackend {
    if cfg!(target_os = "windows") {
        return DisplayBackend::Windows;
    }
    if cfg!(target_os = "macos") {
        return DisplayBackend::MacOs;
    }
    linux::detect_linux_backend()
}

pub fn require_display() -> Result<DisplayBackend> {
    let backend = display_backend();
    if backend == DisplayBackend::Headless {
        return Err(Error::invalid(
            "no desktop display server detected (headless session: DISPLAY and WAYLAND_DISPLAY are unset). Browser automation can still run in headless mode via `launch_chrome` with `headless: true`.",
        ));
    }
    Ok(backend)
}

/// Probe and report the honest runtime capabilities of this machine without
/// faking unsupported routes.
pub fn capabilities_status() -> CapabilitiesStatus {
    let backend = display_backend();
    let chrome = cdp::find_chrome_binary();
    let port = cdp::active_cdp_port();
    let mut st = if cfg!(target_os = "windows") {
        windows::status(backend, chrome, port)
    } else if cfg!(target_os = "macos") {
        macos::status(backend, chrome, port)
    } else {
        linux::status(backend, chrome, port)
    };
    if is_screen_locked() {
        st.screenshot = false;
        st.raw_input = false;
        st.notes.push(
            "Screen is currently locked: desktop screenshot and raw input are blocked by the OS security boundary; browser automation via CDP (`launch_chrome` + `browser_*`) still works (pass `headless: true` if screenshots pause while locked)."
                .into(),
        );
    }
    st
}

/// Compute a smooth cubic Bezier pointer trajectory with human-like arc and ease-in/out.
pub fn bezier_path(from: (i32, i32), to: (i32, i32), steps: usize) -> Vec<(i32, i32)> {
    let steps = steps.max(2);
    let dx = (to.0 - from.0) as f64;
    let dy = (to.1 - from.1) as f64;
    let dist = (dx * dx + dy * dy).sqrt();
    if dist < 2.0 {
        let mut pts = Vec::with_capacity(steps);
        for i in 0..steps {
            let t = i as f64 / (steps - 1) as f64;
            let x = (from.0 as f64 + dx * t).round() as i32;
            let y = (from.1 as f64 + dy * t).round() as i32;
            pts.push((x, y));
        }
        if let Some(last) = pts.last_mut() {
            *last = to;
        }
        return pts;
    }
    let min_x = from.0.min(to.0).min(0);
    let min_y = from.1.min(to.1).min(0);
    let nx = -dy / dist;
    let ny = dx / dist;
    let arc = (dist * 0.08).clamp(4.0, 28.0);
    let c1 = (
        from.0 as f64 + dx * 0.30 + nx * arc,
        from.1 as f64 + dy * 0.30 + ny * arc,
    );
    let c2 = (
        from.0 as f64 + dx * 0.72 - nx * (arc * 0.45),
        from.1 as f64 + dy * 0.72 - ny * (arc * 0.45),
    );
    let mut pts = Vec::with_capacity(steps);
    for i in 0..steps {
        let raw_t = i as f64 / (steps - 1) as f64;
        let t = raw_t * raw_t * (3.0 - 2.0 * raw_t);
        let u = 1.0 - t;
        let x = u * u * u * (from.0 as f64)
            + 3.0 * u * u * t * c1.0
            + 3.0 * u * t * t * c2.0
            + t * t * t * (to.0 as f64);
        let y = u * u * u * (from.1 as f64)
            + 3.0 * u * u * t * c1.1
            + 3.0 * u * t * t * c2.1
            + t * t * t * (to.1 as f64);
        pts.push(((x.round() as i32).max(min_x), (y.round() as i32).max(min_y)));
    }
    if let Some(first) = pts.first_mut() {
        *first = from;
    }
    if let Some(last) = pts.last_mut() {
        *last = to;
    }
    pts
}

/// Read actual `(width, height)` from a PNG file's IHDR header.
pub fn png_dimensions(path: &Path) -> Option<(u32, u32)> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut hdr = [0u8; 24];
    file.read_exact(&mut hdr).ok()?;
    if &hdr[0..8] != b"\x89PNG\r\n\x1a\n" || &hdr[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]);
    let h = u32::from_be_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);
    Some((w, h))
}

pub(crate) const HELPER_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const MOVE_STEPS: usize = 6;
pub(crate) const MOVE_SLEEP_MS: u64 = 3;

fn drain_bounded(rx: Option<std::sync::mpsc::Receiver<Vec<u8>>>) -> Vec<u8> {
    rx.and_then(|r| r.recv_timeout(Duration::from_millis(500)).ok())
        .unwrap_or_default()
}

pub(crate) fn run_child(
    mut child: std::process::Child,
    program: &str,
    timeout: Duration,
) -> Result<std::process::Output> {
    let out_rx = child.stdout.take().map(|mut pipe| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            let _ = tx.send(buf);
        });
        rx
    });
    let err_rx = child.stderr.take().map(|mut pipe| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            let _ = tx.send(buf);
        });
        rx
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Error::tool(format!(
                        "`{program}` did not finish within {}s and was stopped",
                        timeout.as_secs()
                    )));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => {
                return Err(Error::tool(format!(
                    "`{program}` could not be watched: {e}"
                )))
            }
        }
    };
    Ok(std::process::Output {
        status,
        stdout: drain_bounded(out_rx),
        stderr: drain_bounded(err_rx),
    })
}

pub(crate) fn check_status(program: &str, out: &std::process::Output) -> Result<()> {
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        return Err(Error::tool(format!(
            "`{program}` failed ({}): {detail}",
            out.status
        )));
    }
    Ok(())
}

pub(crate) fn command_with_desktop_env(program: &str) -> Command {
    let mut cmd = Command::new(program);
    if !cfg!(target_os = "windows") && !cfg!(target_os = "macos") {
        for (k, v) in linux::desktop_env_vars() {
            cmd.env(k, v);
        }
    }
    cmd
}

pub(crate) fn run_cmd_timeout(program: &str, args: &[&str], timeout: Duration) -> Result<String> {
    let child = command_with_desktop_env(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Error::tool(format!("failed to start `{program}`: {e}")))?;
    let out = run_child(child, program, timeout)?;
    check_status(program, &out)?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub(crate) fn run_cmd(program: &str, args: &[&str]) -> Result<String> {
    run_cmd_timeout(program, args, HELPER_TIMEOUT)
}

pub(crate) fn run_cmd_with_stdin(program: &str, args: &[&str], stdin_data: &str) -> Result<String> {
    let mut child = command_with_desktop_env(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Error::tool(format!("failed to start `{program}`: {e}")))?;
    let mut writer = None;
    if let Some(mut stdin) = child.stdin.take() {
        let payload = stdin_data.as_bytes().to_vec();
        writer = Some(std::thread::spawn(move || {
            let _ = stdin.write_all(&payload);
        }));
    }
    let out = run_child(child, program, HELPER_TIMEOUT)?;
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    check_status(program, &out)?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Metadata of the latest capture per window handle (or CDP browser tab) so
/// image-space coordinates sent by vision models map accurately back to
/// logical OS/CSS coordinates even under HiDPI/Retina/fractional scaling.
#[derive(Debug, Clone)]
pub struct CaptureTransform {
    pub handle: Option<String>,
    pub origin_x: i32,
    pub origin_y: i32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub scale: f64,
    pub sent_width: u32,
    pub sent_height: u32,
    pub is_window_cropped: bool,
}

#[derive(Default)]
struct CaptureRegistry {
    by_key: BTreeMap<String, CaptureTransform>,
    last_key: Option<String>,
    browser_by_tab: BTreeMap<String, CaptureTransform>,
    last_browser_tab: Option<String>,
}

static CAPTURES: Mutex<CaptureRegistry> = Mutex::new(CaptureRegistry {
    by_key: BTreeMap::new(),
    last_key: None,
    browser_by_tab: BTreeMap::new(),
    last_browser_tab: None,
});

const DESKTOP_KEY: &str = "__desktop__";
const BROWSER_KEY: &str = "__browser__";

fn is_uncropped_desktop_delivery(delivery: &str) -> bool {
    matches!(
        delivery,
        "macos_screencapture_display"
            | "x11_root"
            | "kde_spectacle_fullscreen_uncropped"
            | "portal_screenshot_uncropped"
            | "win32_screen_copy_full"
    )
}

#[doc(hidden)]
pub fn record_capture_transform_for_test(cap: &Capture, win: Option<&WindowInfo>) {
    record_capture_transform(cap, win);
}

#[doc(hidden)]
pub fn record_browser_capture_transform_for_test(
    tab_id: &str,
    css_width: u32,
    css_height: u32,
    sent_width: u32,
    sent_height: u32,
) {
    record_browser_capture_transform(tab_id, css_width, css_height, sent_width, sent_height);
}

pub(crate) fn record_capture_transform(cap: &Capture, win: Option<&WindowInfo>) {
    let uncropped_fallback = is_uncropped_desktop_delivery(&cap.delivery);
    let effective_win = if uncropped_fallback { None } else { win };
    let (origin_x, origin_y) = effective_win.map_or((0, 0), |w| (w.x, w.y));
    let (logical_width, logical_height) = match effective_win {
        Some(w) if w.width > 0 && w.height > 0 => (w.width, w.height),
        _ => (cap.orig_width.max(1), cap.orig_height.max(1)),
    };
    let key = if effective_win.is_some() {
        cap.window_handle
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DESKTOP_KEY)
            .to_string()
    } else {
        DESKTOP_KEY.to_string()
    };
    let eff_scale = if logical_width > 0 && cap.width > 0 {
        cap.width as f64 / logical_width as f64
    } else if cap.scale > 0.0 {
        cap.scale
    } else {
        1.0
    };
    let tf = CaptureTransform {
        handle: effective_win.map(|w| w.handle.clone()),
        origin_x,
        origin_y,
        logical_width,
        logical_height,
        scale: eff_scale,
        sent_width: cap.width.max(1),
        sent_height: cap.height.max(1),
        is_window_cropped: effective_win.is_some(),
    };
    let mut guard = crate::panic::lock(&CAPTURES);
    if let Some(w) = effective_win {
        guard.by_key.insert(w.handle.clone(), tf.clone());
    }
    guard.by_key.insert(key.clone(), tf);
    guard.last_key = Some(key);
}

pub(crate) fn record_browser_capture_transform(
    tab_id: &str,
    css_width: u32,
    css_height: u32,
    sent_width: u32,
    sent_height: u32,
) {
    let lw = css_width.max(1);
    let lh = css_height.max(1);
    let sw = sent_width.max(1);
    let sh = sent_height.max(1);
    let tf = CaptureTransform {
        handle: Some(tab_id.to_string()),
        origin_x: 0,
        origin_y: 0,
        logical_width: lw,
        logical_height: lh,
        scale: sw as f64 / lw as f64,
        sent_width: sw,
        sent_height: sh,
        is_window_cropped: true,
    };
    let mut guard = crate::panic::lock(&CAPTURES);
    guard.browser_by_tab.insert(tab_id.to_string(), tf.clone());
    guard.browser_by_tab.insert(BROWSER_KEY.to_string(), tf);
    guard.last_browser_tab = Some(tab_id.to_string());
}

fn project_with_transform(tf: &CaptureTransform, px: i32, py: i32) -> Option<(i32, i32)> {
    if px < 0 || py < 0 {
        return None;
    }
    if (px as u32) <= tf.sent_width && (py as u32) <= tf.sent_height {
        let clamped_x = (px as u32).min(tf.sent_width.saturating_sub(1)) as f64;
        let clamped_y = (py as u32).min(tf.sent_height.saturating_sub(1)) as f64;
        let sx = (clamped_x * (tf.logical_width as f64) / (tf.sent_width.max(1) as f64)).round()
            as i32
            + tf.origin_x;
        let sy = (clamped_y * (tf.logical_height as f64) / (tf.sent_height.max(1) as f64)).round()
            as i32
            + tf.origin_y;
        return Some((sx, sy));
    }
    None
}

/// Map PNG image coordinates from `browser_screenshot` back into CSS viewport
/// pixels for CDP `Input.dispatchMouseEvent`.
pub fn map_browser_point(tab_id: Option<&str>, px: i32, py: i32) -> (i32, i32) {
    if px < 0 || py < 0 {
        return (px, py);
    }
    let guard = crate::panic::lock(&CAPTURES);
    let tf = tab_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|id| guard.browser_by_tab.get(id))
        .or_else(|| {
            guard
                .last_browser_tab
                .as_deref()
                .and_then(|id| guard.browser_by_tab.get(id))
        })
        .or_else(|| guard.browser_by_tab.get(BROWSER_KEY));
    if let Some(tf) = tf {
        if let Some(mapped) = project_with_transform(tf, px, py) {
            return mapped;
        }
    }
    (px, py)
}

/// Map image-space `(px, py)` into display/screen coordinates using the capture
/// recorded for `handle` (or the latest capture when `handle` is omitted).
pub fn map_image_point(handle: Option<&str>, px: i32, py: i32) -> (i32, i32) {
    if px < 0 || py < 0 {
        return (px, py);
    }
    let resolved_handle = handle
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|h| {
            find_matching_window(Some(h))
                .map(|w| w.handle)
                .or_else(|| Some(h.to_string()))
        });

    let guard = crate::panic::lock(&CAPTURES);
    let tf = match resolved_handle.as_deref() {
        Some(h) => guard.by_key.get(h),
        None => guard
            .last_key
            .as_deref()
            .and_then(|k| guard.by_key.get(k))
            .or_else(|| guard.by_key.get(DESKTOP_KEY)),
    }
    .cloned();
    drop(guard);

    let Some(tf) = tf else {
        // If a handle was passed whose window wasn't captured yet, offset by the
        // window's current top-left if coordinates fall inside the window size.
        if let Some(win) = find_matching_window(handle) {
            if (px as u32) < win.width && (py as u32) < win.height && (win.x != 0 || win.y != 0) {
                return (px + win.x, py + win.y);
            }
        }
        return (px, py);
    };
    project_with_transform(&tf, px, py).unwrap_or((px, py))
}

pub(crate) fn available_windows_hint() -> String {
    let windows = list_windows_cached().unwrap_or_default();
    if windows.is_empty() {
        return "No windows are open (or window enumeration is unavailable on this compositor)."
            .to_string();
    }
    let listed: Vec<String> = windows
        .iter()
        .take(12)
        .map(|w| {
            let title = if w.title.trim().is_empty() {
                w.app.clone()
            } else {
                format!("{} - {}", w.app, w.title)
            };
            format!("handle `{}` ({})", w.handle, title)
        })
        .collect();
    format!("Available windows: {}.", listed.join("; "))
}

const WINDOW_CACHE_TTL: Duration = Duration::from_millis(400);
static WINDOW_CACHE: Mutex<Option<(Instant, Vec<WindowInfo>)>> = Mutex::new(None);

pub fn invalidate_window_cache() {
    *crate::panic::lock(&WINDOW_CACHE) = None;
}

pub fn list_windows_cached() -> Result<Vec<WindowInfo>> {
    if let Some((at, windows)) = crate::panic::lock(&WINDOW_CACHE).as_ref() {
        if at.elapsed() < WINDOW_CACHE_TTL {
            return Ok(windows.clone());
        }
    }
    let windows = list_windows()?;
    *crate::panic::lock(&WINDOW_CACHE) = Some((Instant::now(), windows.clone()));
    Ok(windows)
}

pub fn find_matching_window(handle: Option<&str>) -> Option<WindowInfo> {
    let h = handle.map(str::trim).filter(|s| !s.is_empty())?;
    let q = h.to_ascii_lowercase();
    let windows = list_windows_cached().ok()?;
    windows
        .iter()
        .find(|w| w.handle == h)
        .or_else(|| {
            // Match by `pid:<N>` or numeric PID string
            let pid_str = h.strip_prefix("pid:").unwrap_or(h);
            pid_str
                .parse::<u32>()
                .ok()
                .and_then(|pid| windows.iter().find(|w| w.pid == Some(pid)))
        })
        .or_else(|| {
            windows
                .iter()
                .find(|w| w.title.to_ascii_lowercase().contains(&q))
        })
        .or_else(|| {
            windows
                .iter()
                .find(|w| w.app.to_ascii_lowercase().contains(&q))
        })
        .cloned()
}

pub fn list_windows() -> Result<Vec<WindowInfo>> {
    let backend = require_display()?;
    match backend {
        DisplayBackend::Windows => windows::list_windows(),
        DisplayBackend::MacOs => macos::list_windows(),
        DisplayBackend::Headless => Err(Error::invalid("no display available")),
        _ => linux::list_windows(backend),
    }
}

pub fn focus_window(handle: &str) -> Result<WindowInfo> {
    let backend = require_display()?;
    let wanted = handle.trim();
    if wanted.is_empty() {
        return Err(Error::invalid("`window_handle` cannot be empty"));
    }
    let win = find_matching_window(Some(wanted)).ok_or_else(|| {
        Error::NotFound(format!(
            "no window matches `{wanted}`. {}",
            available_windows_hint()
        ))
    })?;
    match backend {
        DisplayBackend::Windows => windows::focus_window(&win)?,
        DisplayBackend::MacOs => macos::focus_window(&win)?,
        DisplayBackend::Headless => return Err(Error::invalid("no display available")),
        _ => linux::focus_window(backend, &win)?,
    }
    invalidate_window_cache();
    Ok(win)
}

pub fn inspect_tree(handle: Option<&str>) -> Result<Vec<UiElement>> {
    let backend = require_display()?;
    match backend {
        DisplayBackend::Windows => windows::inspect_tree(handle),
        DisplayBackend::MacOs => macos::inspect_tree(handle),
        DisplayBackend::Headless => Err(Error::invalid("no display available")),
        _ => linux::inspect_tree(handle),
    }
}

/// Attempt a true background accessibility click/invoke on `target_element`
/// inside `handle` without moving the user's cursor or raising the window.
pub fn a11y_click(handle: &str, target_element: &str) -> Result<A11yActionResult> {
    let backend = require_display()?;
    match backend {
        DisplayBackend::Windows => windows::a11y_click(handle, target_element),
        DisplayBackend::MacOs => macos::a11y_click(handle, target_element),
        DisplayBackend::Headless => Err(Error::invalid("no display available")),
        _ => linux::a11y_click(handle, target_element),
    }
}

/// Attempt to set text on an editable accessibility element in the background
/// without moving the cursor or stealing focus.
pub fn a11y_set_text(handle: &str, target_element: &str, text: &str) -> Result<A11yActionResult> {
    let backend = require_display()?;
    match backend {
        DisplayBackend::Windows => windows::a11y_set_text(handle, target_element, text),
        DisplayBackend::MacOs => macos::a11y_set_text(handle, target_element, text),
        DisplayBackend::Headless => Err(Error::invalid("no display available")),
        _ => linux::a11y_set_text(handle, target_element, text),
    }
}

pub const MAX_SCREENSHOT_EDGE: u32 = 1280;

#[derive(Debug, Clone, PartialEq)]
pub struct Capture {
    pub path: PathBuf,
    pub orig_width: u32,
    pub orig_height: u32,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub window_title: Option<String>,
    pub window_handle: Option<String>,
    pub focus_changed: bool,
    pub delivery: String,
}

impl Capture {
    pub(crate) fn of(
        path: &Path,
        orig: (u32, u32),
        win: Option<&WindowInfo>,
        focus_changed: bool,
        delivery: &str,
    ) -> Capture {
        let sent = png_dimensions(path).unwrap_or(orig);
        let scale = if orig.0 == 0 {
            1.0
        } else {
            sent.0 as f64 / orig.0 as f64
        };
        Capture {
            path: path.to_path_buf(),
            orig_width: orig.0,
            orig_height: orig.1,
            width: sent.0,
            height: sent.1,
            scale: if scale > 0.0 { scale } else { 1.0 },
            window_title: win.map(|w| w.title.clone()),
            window_handle: win.map(|w| w.handle.clone()),
            focus_changed,
            delivery: delivery.to_string(),
        }
    }
}

pub(crate) fn crop_png_to_window(path: &Path, win: &WindowInfo) -> Result<(u32, u32)> {
    let Some((iw, ih)) = png_dimensions(path) else {
        return Err(Error::tool("unreadable PNG dimensions before window crop"));
    };
    if win.width == 0 || win.height == 0 {
        return Ok((iw, ih));
    }
    if iw.abs_diff(win.width) <= 2 && ih.abs_diff(win.height) <= 2 {
        return Ok((iw, ih));
    }
    png_ops::crop_png_in_place(path, win.x, win.y, win.width, win.height)
}

pub(crate) fn downscale_png(path: &Path, max_edge: u32) -> Option<(u32, u32)> {
    png_ops::downscale_png_in_place(path, max_edge)
        .ok()
        .or_else(|| png_dimensions(path))
}

/// Capture the desktop, or the window `handle` names, into `out_path`.
///
/// Unlike the legacy implementation, this NEVER unconditionally steals focus on
/// full-desktop captures, and uses background window capture APIs (`import -window`,
/// `PrintWindow`, `screencapture -l`, or portal/fullscreen crop) before ever
/// raising a window.
/// Report whether the active OS session screen locker is engaged.
pub fn is_screen_locked() -> bool {
    if cfg!(target_os = "linux") {
        linux::is_screen_locked()
    } else if cfg!(target_os = "windows") {
        windows::is_screen_locked()
    } else if cfg!(target_os = "macos") {
        macos::is_screen_locked()
    } else {
        false
    }
}

pub fn capture_window_png(handle: Option<&str>, out_path: &Path) -> Result<Capture> {
    let backend = require_display()?;
    if is_screen_locked() {
        return Err(Error::Denied(
            "desktop screenshot refused because the screen is currently locked. Unlock the screen, or use `browser_*` / `browser_screenshot` (CDP, or `headless: true` if the compositor pauses visible rendering while locked)."
                .into(),
        ));
    }
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let wanted = handle.map(str::trim).filter(|s| !s.is_empty());
    let win = find_matching_window(wanted);
    if wanted.is_some() && win.is_none() {
        return Err(Error::NotFound(format!(
            "no window matches `{}`. {}",
            wanted.unwrap_or_default(),
            available_windows_hint()
        )));
    }
    let (orig, focus_changed, delivery) = match backend {
        DisplayBackend::Windows => windows::capture_png(win.as_ref(), out_path)?,
        DisplayBackend::MacOs => macos::capture_png(win.as_ref(), out_path)?,
        DisplayBackend::Headless => return Err(Error::invalid("no display available")),
        _ => linux::capture_png(backend, win.as_ref(), out_path)?,
    };
    let _ = downscale_png(out_path, MAX_SCREENSHOT_EDGE);
    let cap = Capture::of(out_path, orig, win.as_ref(), focus_changed, delivery);
    record_capture_transform(&cap, win.as_ref());
    Ok(cap)
}

#[derive(Debug, Clone, Default)]
pub(crate) struct LaunchFocusGuard {
    pub prev_active_window: Option<WindowInfo>,
    pub prev_win_hwnd: Option<isize>,
}

pub(crate) fn capture_focus_guard() -> LaunchFocusGuard {
    invalidate_window_cache();
    let prev_active_window = list_windows()
        .ok()
        .and_then(|wins| wins.into_iter().find(|w| w.active));
    let prev_win_hwnd = windows::current_foreground_hwnd();
    LaunchFocusGuard {
        prev_active_window,
        prev_win_hwnd,
    }
}

pub(crate) fn isolate_and_restore_after_launch(
    guard: &LaunchFocusGuard,
    new_handle: Option<&str>,
) -> Option<String> {
    let backend = display_backend();
    match backend {
        DisplayBackend::Windows => {
            windows::isolate_launched_window(guard.prev_win_hwnd, new_handle);
            invalidate_window_cache();
            None
        }
        DisplayBackend::MacOs => {
            if let Some(ref prev_win) = guard.prev_active_window {
                invalidate_window_cache();
                if let Ok(wins) = list_windows() {
                    if wins
                        .first()
                        .is_some_and(|front| front.handle != prev_win.handle)
                    {
                        let _ = macos::focus_window(prev_win);
                        invalidate_window_cache();
                    }
                }
            }
            None
        }
        DisplayBackend::Headless => None,
        _ => {
            let prev_h = guard.prev_active_window.as_ref().map(|w| w.handle.as_str());
            match new_handle.map(str::trim).filter(|s| !s.is_empty()) {
                Some(h) => linux::move_window_to_empty_desktop_silent(backend, h, prev_h),
                None => {
                    linux::restore_active_window_linux(backend, prev_h);
                    None
                }
            }
        }
    }
}

pub(crate) fn spawn_gui_background(
    program: &str,
    args: &[String],
    stderr_file: Option<&Path>,
) -> std::io::Result<u32> {
    #[cfg(target_os = "windows")]
    {
        windows::spawn_no_activate(program, args, stderr_file)
    }
    #[cfg(not(target_os = "windows"))]
    {
        if cfg!(target_os = "linux") {
            linux::arm_kde_pre_spawn_catcher();
        }
        let stderr_cfg = match stderr_file {
            Some(p) => std::fs::File::create(p)
                .map(Stdio::from)
                .unwrap_or_else(|_| Stdio::null()),
            None => Stdio::null(),
        };
        let mut cmd = command_with_desktop_env(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr_cfg);
        if stderr_file.is_some() {
            // Keep Chrome's SingletonSocket well below Unix's 108-byte sun_path limit.
            cmd.env("TMPDIR", "/tmp");
        }
        let mut child = cmd.spawn()?;
        let pid = child.id();
        let _ = std::thread::Builder::new()
            .name("cu-gui-reap".into())
            .spawn(move || {
                let _ = child.wait();
            });
        Ok(pid)
    }
}

pub(crate) fn pids_for_launched_process(root_pid: u32, cmdline_needle: Option<&str>) -> Vec<u32> {
    if cfg!(target_os = "windows") {
        return windows::descendant_pids(root_pid);
    }
    if cfg!(target_os = "linux") {
        return linux::descendant_and_matching_pids(root_pid, cmdline_needle);
    }
    let mut set = vec![root_pid];
    if root_pid > 0 {
        if let Ok(out) = run_cmd("ps", &["-axo", "pid=,ppid="]) {
            let mut pairs = Vec::new();
            for line in out.lines() {
                let mut parts = line.split_whitespace();
                if let (Some(p), Some(pp)) = (
                    parts.next().and_then(|s| s.parse::<u32>().ok()),
                    parts.next().and_then(|s| s.parse::<u32>().ok()),
                ) {
                    pairs.push((p, pp));
                }
            }
            let mut changed = true;
            while changed {
                changed = false;
                for &(p, pp) in &pairs {
                    if p > 0 && set.contains(&pp) && !set.contains(&p) {
                        set.push(p);
                        changed = true;
                    }
                }
            }
        }
    }
    set
}

/// Focus `window_handle` before raw foreground input when a handle is given and
/// it is not already the active window.
pub fn prepare_foreground_input(window_handle: Option<&str>) -> Result<bool> {
    if is_screen_locked() {
        return Err(Error::Denied(
            "desktop input refused because the screen is currently locked. Unlock the screen or use `browser_*` (CDP) for background web automation."
                .into(),
        ));
    }
    if let Some(h) = window_handle.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(win) = find_matching_window(Some(h)) {
            if !win.active {
                focus_window(&win.handle)?;
                let deadline = Instant::now() + Duration::from_millis(280);
                while Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(40));
                    invalidate_window_cache();
                    if find_matching_window(Some(&win.handle)).is_some_and(|w| w.active) {
                        break;
                    }
                }
                return Ok(true);
            }
            return Ok(false);
        }
        focus_window(h)?;
        std::thread::sleep(Duration::from_millis(80));
        return Ok(true);
    }
    Ok(false)
}

pub fn pointer_move_in(
    handle: Option<&str>,
    from: (i32, i32),
    to: (i32, i32),
    humanize: bool,
) -> Result<()> {
    let _ = prepare_foreground_input(handle)?;
    pointer_move(from, to, humanize)
}

pub fn pointer_click_in(
    handle: Option<&str>,
    x: i32,
    y: i32,
    button: &str,
    double_click: bool,
    humanize: bool,
) -> Result<()> {
    let _ = prepare_foreground_input(handle)?;
    pointer_click(x, y, button, double_click, humanize)
}

pub fn pointer_drag_in(
    handle: Option<&str>,
    from: (i32, i32),
    to: (i32, i32),
    button: &str,
    humanize: bool,
) -> Result<()> {
    let _ = prepare_foreground_input(handle)?;
    pointer_drag(from, to, button, humanize)
}

pub fn pointer_scroll_in(handle: Option<&str>, delta: i32) -> Result<()> {
    let _ = prepare_foreground_input(handle)?;
    pointer_scroll(delta)
}

pub fn type_text_in(handle: Option<&str>, text: &str) -> Result<()> {
    let _ = prepare_foreground_input(handle)?;
    type_text(text)
}

pub fn key_press_in(handle: Option<&str>, key: &str) -> Result<()> {
    let _ = prepare_foreground_input(handle)?;
    key_press(key)
}

pub fn pointer_move(from: (i32, i32), to: (i32, i32), humanize: bool) -> Result<()> {
    let backend = require_display()?;
    match backend {
        DisplayBackend::Windows => windows::pointer_move(from, to, humanize),
        DisplayBackend::MacOs => macos::pointer_move(from, to, humanize),
        DisplayBackend::Headless => Err(Error::invalid("no display available")),
        _ => linux::pointer_move(backend, from, to, humanize),
    }
}

pub fn pointer_click(
    x: i32,
    y: i32,
    button: &str,
    double_click: bool,
    humanize: bool,
) -> Result<()> {
    let backend = require_display()?;
    match backend {
        DisplayBackend::Windows => windows::pointer_click(x, y, button, double_click, humanize),
        DisplayBackend::MacOs => macos::pointer_click(x, y, button, double_click, humanize),
        DisplayBackend::Headless => Err(Error::invalid("no display available")),
        _ => linux::pointer_click(backend, x, y, button, double_click, humanize),
    }
}

pub fn pointer_drag(from: (i32, i32), to: (i32, i32), button: &str, humanize: bool) -> Result<()> {
    let backend = require_display()?;
    match backend {
        DisplayBackend::Windows => windows::pointer_drag(from, to, button, humanize),
        DisplayBackend::MacOs => macos::pointer_drag(from, to, button, humanize),
        DisplayBackend::Headless => Err(Error::invalid("no display available")),
        _ => linux::pointer_drag(backend, from, to, button, humanize),
    }
}

pub fn pointer_scroll(delta: i32) -> Result<()> {
    let backend = require_display()?;
    match backend {
        DisplayBackend::Windows => windows::pointer_scroll(delta),
        DisplayBackend::MacOs => macos::pointer_scroll(delta),
        DisplayBackend::Headless => Err(Error::invalid("no display available")),
        _ => linux::pointer_scroll(backend, delta),
    }
}

pub fn type_text(text: &str) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let backend = require_display()?;
    match backend {
        DisplayBackend::Windows => windows::type_text(text),
        DisplayBackend::MacOs => macos::type_text(text),
        DisplayBackend::Headless => Err(Error::invalid("no display available")),
        _ => linux::type_text(backend, text),
    }
}

pub fn key_press(key: &str) -> Result<()> {
    let chord = KeyChord::parse(key);
    let backend = require_display()?;
    match backend {
        DisplayBackend::Windows => windows::key_press(&chord),
        DisplayBackend::MacOs => macos::key_press(&chord),
        DisplayBackend::Headless => Err(Error::invalid("no display available")),
        _ => linux::key_press(backend, &chord),
    }
}

/// A key or chord, parsed once and rendered per platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyChord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
    pub key: String,
}

impl KeyChord {
    pub fn parse(raw: &str) -> KeyChord {
        let mut chord = KeyChord {
            ctrl: false,
            alt: false,
            shift: false,
            meta: false,
            key: String::new(),
        };
        let parts: Vec<&str> = raw
            .split('+')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let (modifiers, base) = if parts.is_empty() {
            (&parts[..], "+")
        } else if raw.trim_end().ends_with('+') && parts.len() > 1 {
            (&parts[..parts.len() - 1], "+")
        } else {
            (&parts[..parts.len() - 1], parts[parts.len() - 1])
        };
        for m in modifiers {
            match m.to_ascii_lowercase().as_str() {
                "ctrl" | "control" | "ctl" | "ctrl_l" | "control_l" => chord.ctrl = true,
                "alt" | "option" | "opt" | "alt_l" => chord.alt = true,
                "shift" | "shift_l" => chord.shift = true,
                "super" | "meta" | "win" | "cmd" | "command" => chord.meta = true,
                _ => {}
            }
        }
        chord.key = canonical_key(base);
        chord
    }

    pub fn named(key: &str) -> Option<&'static str> {
        Some(match key {
            "return" => "Return",
            "escape" => "Escape",
            "tab" => "Tab",
            "backspace" => "BackSpace",
            "delete" => "Delete",
            "insert" => "Insert",
            "up" => "Up",
            "down" => "Down",
            "left" => "Left",
            "right" => "Right",
            "home" => "Home",
            "end" => "End",
            "pageup" => "Page_Up",
            "pagedown" => "Page_Down",
            "space" => "space",
            "f1" => "F1",
            "f2" => "F2",
            "f3" => "F3",
            "f4" => "F4",
            "f5" => "F5",
            "f6" => "F6",
            "f7" => "F7",
            "f8" => "F8",
            "f9" => "F9",
            "f10" => "F10",
            "f11" => "F11",
            "f12" => "F12",
            _ => return None,
        })
    }

    pub fn keysym(&self) -> String {
        if let Some(name) = KeyChord::named(&self.key) {
            return name.to_string();
        }
        let mut chars = self.key.chars();
        match (chars.next(), chars.next()) {
            (Some(ch), None) => ch.to_string(),
            _ => self.key.clone(),
        }
    }

    pub fn xdotool(&self) -> String {
        let mut out = String::new();
        for (on, name) in [
            (self.ctrl, "ctrl"),
            (self.alt, "alt"),
            (self.shift, "shift"),
            (self.meta, "super"),
        ] {
            if on {
                out.push_str(name);
                out.push('+');
            }
        }
        out.push_str(&self.keysym());
        out
    }

    pub fn wtype_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        let mut held: Vec<&str> = Vec::new();
        if self.ctrl {
            held.push("ctrl");
        }
        if self.alt {
            held.push("alt");
        }
        if self.meta {
            held.push("logo");
        }
        let keysym = if self.shift && KeyChord::named(&self.key).is_none() {
            let mut chars = self.key.chars();
            match (chars.next(), chars.next()) {
                (Some(ch), None) => ch.to_uppercase().to_string(),
                _ => self.key.clone(),
            }
        } else {
            if self.shift {
                held.push("shift");
            }
            self.keysym()
        };
        for m in &held {
            args.push("-M".into());
            args.push((*m).into());
        }
        args.push("-k".into());
        args.push(keysym);
        for m in held.iter().rev() {
            args.push("-m".into());
            args.push((*m).into());
        }
        args
    }

    pub fn sendkeys(&self) -> String {
        let mut out = String::new();
        if self.ctrl {
            out.push('^');
        }
        if self.alt {
            out.push('%');
        }
        if self.shift {
            out.push('+');
        }
        let base = match self.key.as_str() {
            "return" => "{ENTER}",
            "escape" => "{ESC}",
            "tab" => "{TAB}",
            "backspace" => "{BACKSPACE}",
            "delete" => "{DELETE}",
            "insert" => "{INSERT}",
            "up" => "{UP}",
            "down" => "{DOWN}",
            "left" => "{LEFT}",
            "right" => "{RIGHT}",
            "home" => "{HOME}",
            "end" => "{END}",
            "pageup" => "{PGUP}",
            "pagedown" => "{PGDN}",
            "space" => " ",
            other if KeyChord::named(other).is_some() => {
                let name = KeyChord::named(other).unwrap_or(other);
                return format!("{out}{{{name}}}");
            }
            other => other,
        };
        out.push_str(base);
        out
    }

    pub fn apple_script(&self) -> String {
        let mut mods: Vec<&str> = Vec::new();
        if self.ctrl {
            mods.push("control down");
        }
        if self.alt {
            mods.push("option down");
        }
        if self.shift {
            mods.push("shift down");
        }
        if self.meta {
            mods.push("command down");
        }
        let using = if mods.is_empty() {
            String::new()
        } else {
            format!(" using {{{}}}", mods.join(", "))
        };
        let lower = self.key.as_str();
        if let Some(code) = macos::macos_key_code(lower) {
            format!("key code {code}{using}")
        } else {
            let ch = self.key.chars().next().unwrap_or(' ');
            format!("keystroke \"{ch}\"{using}")
        }
    }
}

fn canonical_key(raw: &str) -> String {
    let cleaned = raw
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim_matches('{')
        .trim_matches('}');
    let lower = cleaned.to_ascii_lowercase();
    match lower.as_str() {
        "enter" | "return" => "return".into(),
        "esc" | "escape" => "escape".into(),
        "backspace" | "back_space" => "backspace".into(),
        "del" | "delete" => "delete".into(),
        "ins" | "insert" => "insert".into(),
        "pgup" | "page_up" | "pageup" | "prior" => "pageup".into(),
        "pgdn" | "pagedn" | "page_down" | "pagedown" | "next" => "pagedown".into(),
        "spacebar" | "space" => "space".into(),
        "tab" => "tab".into(),
        "arrowup" | "up" => "up".into(),
        "arrowdown" | "down" => "down".into(),
        "arrowleft" | "left" => "left".into(),
        "arrowright" | "right" => "right".into(),
        "home" | "end" => lower,
        other if other.chars().count() > 1 && KeyChord::named(other).is_some() => other.into(),
        other => other.to_string(),
    }
}

pub fn escape_sendkeys(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '{' | '}' | '+' | '^' | '%' | '~' | '(' | ')') {
            out.push('{');
            out.push(ch);
            out.push('}');
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bezier_cursor_path_starts_and_ends_at_exact_coordinates_with_human_curve() {
        let pts = bezier_path((100, 100), (500, 300), 16);
        assert_eq!(pts.len(), 16);
        assert_eq!(pts.first(), Some(&(100, 100)));
        assert_eq!(pts.last(), Some(&(500, 300)));
        let mid = pts[8];
        let linear_y = 100 + (mid.0 - 100) * 200 / 400;
        assert_ne!(mid.1, linear_y, "humanized trajectory should arc slightly");
    }

    #[test]
    fn display_backend_detection_returns_a_valid_enum_on_every_os() {
        let b = display_backend();
        assert!(!b.as_str().is_empty());
        let st = capabilities_status();
        assert_eq!(st.backend, b.as_str());
    }

    #[test]
    fn png_dimensions_reads_valid_ihdr_header() {
        let path = std::env::temp_dir().join(format!("rune-png-test-{}.png", std::process::id()));
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&1366u32.to_be_bytes());
        bytes.extend_from_slice(&768u32.to_be_bytes());
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(png_dimensions(&path), Some((1366, 768)));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn per_window_capture_transforms_do_not_corrupt_each_other() {
        let win_a = WindowInfo {
            handle: "win-a".into(),
            title: "Alpha".into(),
            app: "alpha".into(),
            pid: Some(10),
            x: 100,
            y: 200,
            width: 800,
            height: 600,
            active: false,
        };
        let win_b = WindowInfo {
            handle: "win-b".into(),
            title: "Beta".into(),
            app: "beta".into(),
            pid: Some(20),
            x: 500,
            y: 50,
            width: 1000,
            height: 500,
            active: true,
        };
        let cap_a = Capture {
            path: PathBuf::from("/tmp/a.png"),
            orig_width: 800,
            orig_height: 600,
            width: 400,
            height: 300,
            scale: 0.5,
            window_title: Some("Alpha".into()),
            window_handle: Some("win-a".into()),
            focus_changed: false,
            delivery: "background".into(),
        };
        let cap_b = Capture {
            path: PathBuf::from("/tmp/b.png"),
            orig_width: 1000,
            orig_height: 500,
            width: 1000,
            height: 500,
            scale: 1.0,
            window_title: Some("Beta".into()),
            window_handle: Some("win-b".into()),
            focus_changed: false,
            delivery: "background".into(),
        };
        record_capture_transform(&cap_a, Some(&win_a));
        record_capture_transform(&cap_b, Some(&win_b));

        // Even after win-b was captured, mapping a point on win-a uses win-a's 0.5 scale + (100,200) origin.
        assert_eq!(map_image_point(Some("win-a"), 50, 40), (200, 280));
        assert_eq!(map_image_point(Some("win-b"), 50, 40), (550, 90));
    }

    #[test]
    fn hidpi_and_uncropped_capture_transforms_map_accurately() {
        // Retina 2x window (logical 800x600 at 100,50; raw PNG 1600x1200 downscaled to 1280x960)
        let retina_win = WindowInfo {
            handle: "mac-retina-1".into(),
            title: "Retina".into(),
            app: "Preview".into(),
            pid: Some(77),
            x: 100,
            y: 50,
            width: 800,
            height: 600,
            active: true,
        };
        let retina_cap = Capture {
            path: PathBuf::from("/tmp/retina.png"),
            orig_width: 1600,
            orig_height: 1200,
            width: 1280,
            height: 960,
            scale: 0.8,
            window_title: Some("Retina".into()),
            window_handle: Some("mac-retina-1".into()),
            focus_changed: false,
            delivery: "macos_screencapture_window".into(),
        };
        record_capture_transform(&retina_cap, Some(&retina_win));
        // Center of 1280x960 image (640, 480) must land on logical center (100+400, 50+300) = (500, 350).
        assert_eq!(map_image_point(Some("mac-retina-1"), 640, 480), (500, 350));

        // Uncropped full-display fallback must NOT double-offset by win.x/win.y.
        let uncropped_cap = Capture {
            path: PathBuf::from("/tmp/full.png"),
            orig_width: 1920,
            orig_height: 1080,
            width: 1280,
            height: 720,
            scale: 1280.0 / 1920.0,
            window_title: Some("Retina".into()),
            window_handle: Some("mac-retina-1".into()),
            focus_changed: false,
            delivery: "macos_screencapture_display".into(),
        };
        record_capture_transform(&uncropped_cap, Some(&retina_win));
        assert_eq!(map_image_point(None, 640, 360), (960, 540));

        // Browser CDP downscaled screenshot maps PNG coords back to CSS viewport pixels.
        record_browser_capture_transform("tab-hidpi", 1920, 1080, 1280, 720);
        assert_eq!(map_browser_point(Some("tab-hidpi"), 640, 360), (960, 540));
    }

    #[test]
    fn bezier_path_respects_steps_and_never_warps_negative() {
        let tiny = bezier_path((10, 10), (11, 10), 5);
        assert_eq!(tiny.len(), 5);
        assert_eq!(tiny.first(), Some(&(10, 10)));
        assert_eq!(tiny.last(), Some(&(11, 10)));

        let edge = bezier_path((0, 0), (120, 2), 12);
        assert_eq!(edge.len(), 12);
        assert!(
            edge.iter().all(|&(x, y)| x >= 0 && y >= 0),
            "points near origin must not warp negative: {edge:?}"
        );
    }

    #[test]
    fn evdev_key_mapping_covers_ascii_and_chords() {
        assert_eq!(linux::char_to_evdev('a'), Some((30, false)));
        assert_eq!(linux::char_to_evdev('A'), Some((30, true)));
        assert_eq!(linux::key_name_to_evdev("ctrl"), Some(29));
        assert_eq!(linux::key_name_to_evdev("Return"), Some(28));
        assert_eq!(linux::key_name_to_evdev("l"), Some(38));
    }

    #[test]
    fn e2e_list_apps_and_uninstalled_launch_refusal_are_honest() {
        let apps = list_installed_apps(None);
        // On any real desktop/CI machine at least one application or system utility is discoverable,
        // and launching a non-existent binary fails fast with an honest NotFound error.
        let err = launch_app("definitely_uninstalled_app_xyz_987654", &[])
            .expect_err("uninstalled application must not claim success");
        let msg = err.to_string();
        assert!(
            msg.contains("definitely_uninstalled_app_xyz_987654"),
            "error must name the missing app: {msg}"
        );
        if !apps.is_empty() {
            let first_name = &apps[0].name;
            let filtered = list_installed_apps(Some(first_name));
            assert!(
                !filtered.is_empty(),
                "filtering by `{first_name}` must return at least that app"
            );
        }
    }

    #[test]
    #[ignore = "spawns real Chrome/Chromium over CDP (run with --ignored or via computer_use_gui_e2e)"]
    fn e2e_browser_cdp_roundtrip_verifies_real_dom_mutation_and_png_screenshot() {
        let Some(_bin) = find_chrome_binary() else {
            println!("skipping CDP E2E test: no Chrome/Chromium/Edge binary installed");
            return;
        };
        let html = "data:text/html,<html><head><title>Rune%20CDP%20E2E</title></head><body>\
            <h1>Rune%20Option%201%20Harness</h1>\
            <label%20for='user'>Username</label><input%20id='user'%20type='text'%20value=''>\
            <select%20id='plan'><option%20value='free'>Free</option><option%20value='pro'>Pro</option></select>\
            <button%20id='go'%20onclick=\"document.getElementById('out').textContent='SUBMITTED:'+document.getElementById('user').value+':'+document.getElementById('plan').value;document.title='Submitted%20OK';\">Submit%20Form</button>\
            <div%20id='out'>IDLE</div>\
            </body></html>";

        // Use headless=true in the automated unit test so running `cargo test` never flashes a window
        // over the developer's terminal; live visible window E2E is tested in `live_desktop_computer_use_roundtrip`.
        let launch =
            launch_chrome(None, false, Some(html), None, true).expect("launch_chrome via CDP");
        let port = launch.cdp_port.expect("CDP port must be bound");
        let tab_id = launch.tab_id.clone();

        let result = (|| -> Result<()> {
            let tabs = browser_tabs(Some(port))?;
            assert!(!tabs.is_empty(), "expected at least 1 CDP page tab");

            let snap1 = browser_snapshot(Some(port), tab_id.as_deref())?;
            assert_eq!(snap1.delivery, "cdp_background");
            assert!(
                snap1.elements.len() >= 3,
                "expected input, select, and button in snapshot, got: {:?}",
                snap1.elements
            );

            let input_idx = snap1
                .elements
                .iter()
                .find(|e| e.tag == "input")
                .map(|e| e.index)
                .expect("input element in snapshot");
            let select_idx = snap1
                .elements
                .iter()
                .find(|e| e.tag == "select")
                .map(|e| e.index)
                .expect("select element in snapshot");
            let btn_idx = snap1
                .elements
                .iter()
                .find(|e| e.tag == "button")
                .map(|e| e.index)
                .expect("button element in snapshot");

            // 1. Fill text input and verify read-back
            let fill_rep = browser_action(
                Some(port),
                tab_id.as_deref(),
                "fill",
                Some(input_idx),
                None,
                Some("AtorynRune"),
                None,
                None,
                None,
                None,
            )?;
            assert!(
                fill_rep.verified,
                "CDP fill must verify DOM value read-back"
            );
            assert_eq!(fill_rep.delivery, "cdp_background");

            // 2. Select dropdown option and verify read-back
            let sel_rep = browser_action(
                Some(port),
                tab_id.as_deref(),
                "select",
                Some(select_idx),
                None,
                Some("Pro"),
                None,
                None,
                None,
                None,
            )?;
            assert!(sel_rep.verified);

            // 3. Click button and verify DOM mutation + title change
            let click_rep = browser_action(
                Some(port),
                tab_id.as_deref(),
                "click",
                Some(btn_idx),
                None,
                None,
                None,
                None,
                None,
                None,
            )?;
            assert!(click_rep.verified);
            assert_eq!(click_rep.title, "Submitted OK");

            let snap2 = browser_snapshot(Some(port), tab_id.as_deref())?;
            assert_eq!(snap2.title, "Submitted OK");
            assert!(
                snap2.text_excerpt.contains("SUBMITTED:AtorynRune:pro"),
                "DOM mutation must be reflected in snapshot text: {}",
                snap2.text_excerpt
            );

            // 4. Background CDP screenshot
            let shot_path =
                std::env::temp_dir().join(format!("rune-cdp-e2e-{}.png", std::process::id()));
            let cap = browser_screenshot(Some(port), tab_id.as_deref(), &shot_path)?;
            assert!(!cap.focus_changed, "CDP screenshot must never steal focus");
            assert_eq!(cap.delivery, "cdp_background");
            assert!(cap.width >= 400 && cap.height >= 300);
            assert_eq!(png_dimensions(&shot_path), Some((cap.width, cap.height)));
            let _ = std::fs::remove_file(&shot_path);

            // 5. Real HTML5 canvas drawing via CDP background `drag` (no JS draw cheat)
            let canvas_html = "data:text/html,<html><body style='margin:0'><canvas id='c' width='400' height='300' style='display:block;background:%23fff'></canvas><script>\
const c=document.getElementById('c'),x=c.getContext('2d');let down=false;x.strokeStyle='%23ff0000';x.lineWidth=6;\
c.addEventListener('mousedown',e=>{down=true;x.beginPath();x.moveTo(e.offsetX,e.offsetY);});\
c.addEventListener('mousemove',e=>{if(!down)return;x.lineTo(e.offsetX,e.offsetY);x.stroke();});\
window.addEventListener('mouseup',()=>{down=false;});\
</script></body></html>";
            let nav_c = browser_navigate(Some(port), tab_id.as_deref(), canvas_html)?;
            assert!(nav_c.verified, "canvas page navigation must verify");
            let c_shot =
                std::env::temp_dir().join(format!("rune-cdp-canvas-{}.png", std::process::id()));
            let _ = browser_screenshot(Some(port), tab_id.as_deref(), &c_shot)?;
            let drag_rep = browser_action(
                Some(port),
                tab_id.as_deref(),
                "drag",
                None,
                None,
                None,
                None,
                Some((50, 50)),
                Some((300, 200)),
                None,
            )?;
            assert!(drag_rep.verified);
            assert_eq!(drag_rep.action, "drag");
            // Verify actual red pixels were painted by real pointer drag events
            let px_rep = browser_action(
                Some(port),
                tab_id.as_deref(),
                "eval",
                None,
                None,
                Some("(() => { const d = document.getElementById('c').getContext('2d').getImageData(0,0,400,300).data; let r = 0; for (let i=0;i<d.length;i+=4) if (d[i]>200 && d[i+1]<50 && d[i+2]<50) r++; return r; })()"),
                None,
                None,
                None,
                None,
            )?;
            let red_pixels = px_rep.value.and_then(|v| v.as_u64()).unwrap_or(0);
            assert!(
                red_pixels > 200,
                "CDP drag must paint real red stroke pixels on HTML5 canvas (got {red_pixels})"
            );
            let _ = std::fs::remove_file(&c_shot);
            Ok(())
        })();

        let _ = browser_close(Some(port));
        result.expect("CDP E2E roundtrip must succeed");
    }

    #[test]
    #[ignore = "requires an active graphical desktop session (run with --ignored)"]
    fn live_desktop_computer_use_roundtrip() {
        let backend = display_backend();
        assert_ne!(
            backend,
            DisplayBackend::Headless,
            "need WAYLAND_DISPLAY or DISPLAY"
        );
        let st = capabilities_status();
        println!(
            "capabilities_status: {}",
            serde_json::to_string_pretty(&st).unwrap()
        );

        let windows_before = list_windows().expect("list_windows");
        let active_before: Vec<String> = windows_before
            .iter()
            .filter(|w| w.active)
            .map(|w| w.handle.clone())
            .collect();
        println!(
            "backend={} windows={} active_before={:?}",
            backend.as_str(),
            windows_before.len(),
            active_before
        );

        // 1. Full desktop screenshot must NOT change active window focus (or must report honest
        // screen-lock refusal when KScreenLocker is active).
        let shot = std::env::temp_dir().join(format!("rune-cu-live-{}.png", std::process::id()));
        match capture_window_png(None, &shot) {
            Ok(cap) => {
                assert!(
                    !cap.focus_changed,
                    "full desktop capture must not change focus"
                );
                assert!(cap.width > 0 && cap.height > 0);
                assert_eq!(png_dimensions(&shot), Some((cap.width, cap.height)));
                let _ = std::fs::remove_file(&shot);
            }
            Err(e) if linux::is_screen_locked() => {
                let msg = e.to_string();
                assert!(
                    msg.contains("currently locked"),
                    "locked screen must report honest lock error: {msg}"
                );
                println!("screen is currently locked; verified honest lock error: {msg}");
            }
            Err(e) => panic!("capture_window_png full desktop failed: {e}"),
        }

        invalidate_window_cache();
        let windows_after_shot = list_windows().expect("list_windows after shot");
        let active_after_shot: Vec<String> = windows_after_shot
            .iter()
            .filter(|w| w.active)
            .map(|w| w.handle.clone())
            .collect();
        assert_eq!(
            active_before, active_after_shot,
            "full desktop capture must leave user's active window untouched"
        );

        // 2. Real Desktop GUI application (kcalc on KDE/Linux when installed): launch, verify
        // returned window_handle, inspect AT-SPI2 tree, compute 7 * 6 = 42 in 100% background
        // mode via a11y_click, and verify the live calculator display reads "42".
        if crate::platform::find_program("kcalc").is_some() {
            let launched = launch_app("kcalc", &[]).expect("launch_app kcalc");
            let kpid = launched.pid.expect("kcalc pid");
            let khandle = launched
                .window_handle
                .clone()
                .expect("launch_app kcalc must return a resolved window_handle");
            println!(
                "launched kcalc: pid={kpid} handle={khandle} title={:?}",
                launched.window_title
            );
            std::thread::sleep(Duration::from_millis(800));
            for btn in ["All clear", "Seven", "Multiply", "Six", "Equals"] {
                match a11y_click(&khandle, btn).expect("a11y_click kcalc") {
                    A11yActionResult::Confirmed {
                        element, action, ..
                    } => {
                        println!("  kcalc a11y_click({btn}) -> {action} on {}", element.name);
                    }
                    A11yActionResult::FallbackNeeded { reason, .. } => {
                        panic!(
                            "expected kcalc `{btn}` to succeed via background AT-SPI2: {reason}"
                        );
                    }
                }
                std::thread::sleep(Duration::from_millis(60));
            }
            std::thread::sleep(Duration::from_millis(150));
            let tree = inspect_tree(Some(&khandle)).expect("inspect_tree kcalc");
            let has_42 = tree.iter().any(|el| {
                el.value.as_deref().is_some_and(|v| v.contains("42")) || el.name.contains("42")
            });
            println!(
                "kcalc tree elements={} has_42={has_42} values={:?}",
                tree.len(),
                tree.iter()
                    .filter_map(|e| e.value.as_deref())
                    .collect::<Vec<_>>()
            );
            assert!(
                has_42,
                "kcalc display must read 42 after background AT-SPI 7 * 6 ="
            );
            let _ = run_cmd("kill", &[&kpid.to_string()]);
        }

        // 3. Visible Chrome window controlled 100% via background CDP
        if find_chrome_binary().is_some() {
            let html = "data:text/html,<html><head><title>Rune%20Live%20Visible%20CDP</title></head>\
                <body><input%20id='box'%20value='init'><button%20id='b'%20onclick=\"document.title='LIVE_CDP_OK:'+document.getElementById('box').value\">Go</button></body></html>";
            let rep = launch_chrome(None, false, Some(html), None, false)
                .expect("launch visible Chrome with CDP");
            let port = rep.cdp_port.expect("CDP port");
            println!(
                "visible Chrome launched: pid={:?} handle={:?} port={port}",
                rep.pid, rep.window_handle
            );
            let snap = browser_snapshot(Some(port), rep.tab_id.as_deref()).expect("snapshot");
            let in_idx = snap
                .elements
                .iter()
                .find(|e| e.tag == "input")
                .unwrap()
                .index;
            let btn_idx = snap
                .elements
                .iter()
                .find(|e| e.tag == "button")
                .unwrap()
                .index;
            let _ = browser_action(
                Some(port),
                rep.tab_id.as_deref(),
                "fill",
                Some(in_idx),
                None,
                Some("VisibleZeroSteal"),
                None,
                None,
                None,
                None,
            )
            .expect("fill");
            let click_res = browser_action(
                Some(port),
                rep.tab_id.as_deref(),
                "click",
                Some(btn_idx),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .expect("click");
            assert_eq!(click_res.title, "LIVE_CDP_OK:VisibleZeroSteal");
            let cdp_shot =
                std::env::temp_dir().join(format!("rune-cu-live-cdp-{}.png", std::process::id()));
            let cdp_cap =
                browser_screenshot(Some(port), rep.tab_id.as_deref(), &cdp_shot).expect("cdp shot");
            assert!(!cdp_cap.focus_changed);
            assert!(cdp_cap.width >= 400 && cdp_cap.height >= 300);
            println!(
                "visible Chrome CDP shot={}x{} workspace={:?}",
                cdp_cap.width, cdp_cap.height, rep.workspace
            );
            let _ = std::fs::remove_file(&cdp_shot);
            let _ = browser_close(Some(port));
        }
    }

    #[test]
    #[ignore = "launches real LibreOffice Draw on live desktop to verify empty workspace + full unsplit size"]
    fn live_launch_app_empty_workspace_full_canvas() {
        if crate::platform::find_program("libreoffice").is_none() {
            println!("skipping: libreoffice not installed");
            return;
        }
        let matches = list_installed_apps(Some("draw|paint|krita|gimp|inkscape"));
        assert!(
            matches
                .iter()
                .any(|a| a.name.to_ascii_lowercase().contains("draw")),
            "alternation query must find LibreOffice Draw: {matches:?}"
        );
        let rep = launch_app("libreoffice --draw", &[]).expect("launch libreoffice --draw");
        println!(
            "LibreOffice Draw launch report: pid={:?} handle={:?} title={:?} workspace={:?} msg={}",
            rep.pid, rep.window_handle, rep.window_title, rep.workspace, rep.message
        );
        let handle = rep
            .window_handle
            .clone()
            .expect("launch_app libreoffice --draw must return window_handle within 8s");
        invalidate_window_cache();
        let win = find_matching_window(Some(&handle)).expect("LibreOffice Draw window must exist");
        println!(
            "LibreOffice Draw live geometry: {}x{} @ {},{}",
            win.width, win.height, win.x, win.y
        );
        assert!(
            win.width >= 1000 && win.height >= 600,
            "LibreOffice Draw must open full/unsplit instead of 50:50 Polonium split (got {}x{})",
            win.width,
            win.height
        );
        if let Some(p) = rep.pid {
            let _ = run_cmd("kill", &[&p.to_string()]);
        }
        if let Some(p) = win.pid {
            let _ = run_cmd("kill", &[&p.to_string()]);
        }
    }
}
