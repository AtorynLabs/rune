//! macOS desktop automation backend using native `CoreGraphics`,
//! `CoreFoundation`, and `ApplicationServices` FFI (zero PyObjC / `import Quartz`
//! dependency) plus `screencapture` and `System Events` Accessibility (`AXPress`
//! and `AXValue`).

use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use super::{
    bezier_path, find_matching_window, png_dimensions, run_cmd, A11yActionResult,
    CapabilitiesStatus, DisplayBackend, KeyChord, UiElement, WindowInfo, MOVE_SLEEP_MS, MOVE_STEPS,
};
use crate::error::{Error, Result};

#[cfg(target_os = "macos")]
mod ffi {
    use std::ffi::{c_char, c_void, CStr, CString};

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct CGPoint {
        pub x: f64,
        pub y: f64,
    }

    pub const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    pub const K_CF_NUMBER_SINT64_TYPE: isize = 4;
    pub const K_CF_NUMBER_FLOAT64_TYPE: isize = 6;

    pub const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
    pub const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;

    pub const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
    pub const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
    pub const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
    pub const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
    pub const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
    pub const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
    pub const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
    pub const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
    pub const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
    pub const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;

    pub const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
    pub const K_CG_MOUSE_BUTTON_RIGHT: u32 = 1;
    pub const K_CG_MOUSE_BUTTON_CENTER: u32 = 2;

    pub const K_CG_HID_EVENT_TAP: u32 = 0;
    pub const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;
    pub const K_CG_SCROLL_EVENT_UNIT_LINE: u32 = 1;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        pub fn CFArrayGetCount(the_array: *const c_void) -> isize;
        pub fn CFArrayGetValueAtIndex(the_array: *const c_void, idx: isize) -> *const c_void;
        pub fn CFDictionaryGetValue(the_dict: *const c_void, key: *const c_void) -> *const c_void;
        pub fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const c_char,
            encoding: u32,
        ) -> *const c_void;
        pub fn CFStringGetCString(
            the_string: *const c_void,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> bool;
        pub fn CFStringGetLength(the_string: *const c_void) -> isize;
        pub fn CFNumberGetValue(
            number: *const c_void,
            the_type: isize,
            value_ptr: *mut c_void,
        ) -> bool;
        pub fn CFRelease(cf: *const c_void);
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        pub fn CGPreflightScreenCaptureAccess() -> bool;
        pub fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *const c_void;
        pub fn CGEventCreateMouseEvent(
            source: *const c_void,
            mouse_type: u32,
            mouse_cursor_position: CGPoint,
            mouse_button: u32,
        ) -> *mut c_void;
        pub fn CGEventSetIntegerValueField(event: *mut c_void, field: u32, value: i64);
        pub fn CGEventCreateScrollWheelEvent(
            source: *const c_void,
            units: u32,
            wheel_count: u32,
            wheel1: i32,
        ) -> *mut c_void;
        pub fn CGEventPost(tap: u32, event: *mut c_void);
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        pub fn AXIsProcessTrusted() -> bool;
    }

    pub unsafe fn cf_str(s: &str) -> *const c_void {
        let cs = CString::new(s).unwrap_or_default();
        CFStringCreateWithCString(std::ptr::null(), cs.as_ptr(), K_CF_STRING_ENCODING_UTF8)
    }

    pub unsafe fn dict_string(dict: *const c_void, key: &str) -> Option<String> {
        let k = cf_str(key);
        if k.is_null() {
            return None;
        }
        let val = CFDictionaryGetValue(dict, k);
        CFRelease(k);
        if val.is_null() {
            return None;
        }
        let len = CFStringGetLength(val);
        let cap = (len * 4 + 4).max(64) as usize;
        let mut buf = vec![0 as c_char; cap];
        if CFStringGetCString(
            val,
            buf.as_mut_ptr(),
            cap as isize,
            K_CF_STRING_ENCODING_UTF8,
        ) {
            Some(CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
        } else {
            None
        }
    }

    pub unsafe fn dict_i64(dict: *const c_void, key: &str) -> Option<i64> {
        let k = cf_str(key);
        if k.is_null() {
            return None;
        }
        let val = CFDictionaryGetValue(dict, k);
        CFRelease(k);
        if val.is_null() {
            return None;
        }
        let mut out: i64 = 0;
        if CFNumberGetValue(
            val,
            K_CF_NUMBER_SINT64_TYPE,
            (&mut out as *mut i64).cast::<c_void>(),
        ) {
            return Some(out);
        }
        let mut f: f64 = 0.0;
        if CFNumberGetValue(
            val,
            K_CF_NUMBER_FLOAT64_TYPE,
            (&mut f as *mut f64).cast::<c_void>(),
        ) {
            return Some(f.round() as i64);
        }
        None
    }

    pub unsafe fn dict_subdict(dict: *const c_void, key: &str) -> *const c_void {
        let k = cf_str(key);
        if k.is_null() {
            return std::ptr::null();
        }
        let val = CFDictionaryGetValue(dict, k);
        CFRelease(k);
        val
    }
}

pub fn has_screen_capture_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        unsafe { ffi::CGPreflightScreenCaptureAccess() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

pub fn has_accessibility_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        unsafe { ffi::AXIsProcessTrusted() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

pub fn status(
    backend: DisplayBackend,
    chrome_binary: Option<String>,
    active_cdp_port: Option<u16>,
) -> CapabilitiesStatus {
    let screen_ok = has_screen_capture_permission();
    let ax_ok = has_accessibility_permission();
    let browser_cdp = chrome_binary.is_some();
    let mut notes = Vec::new();
    if !screen_ok {
        notes.push(
            "macOS Screen Recording permission is not granted to this terminal (`CGPreflightScreenCaptureAccess() == false`). Desktop/window screenshots via `screencapture` require granting Screen Recording in System Settings -> Privacy & Security -> Screen & System Audio Recording. Browser screenshots via `browser_screenshot` (CDP) work without TCC Screen Recording."
                .into(),
        );
    }
    if !ax_ok {
        notes.push(
            "macOS Accessibility permission is not granted (`AXIsProcessTrusted() == false`). `inspect_tree`, `key_press`, `type_text`, and `CGEventPost` input require granting Accessibility in System Settings -> Privacy & Security -> Accessibility. Browser actions via `browser_*` (CDP) work without TCC Accessibility."
                .into(),
        );
    }
    if browser_cdp {
        notes.push(
            "Browser automation via `launch_chrome` + `browser_*` runs 100% in the background over CDP without TCC prompts or cursor movement."
                .into(),
        );
    }
    CapabilitiesStatus {
        os: "macos".into(),
        backend: backend.as_str().into(),
        display_available: true,
        window_listing: true,
        screenshot: screen_ok,
        accessibility: ax_ok,
        raw_input: ax_ok,
        raw_input_driver: "coregraphics_cgevent_ffi".into(),
        browser_cdp,
        chrome_binary,
        active_cdp_port,
        notes,
    }
}

pub fn list_windows() -> Result<Vec<WindowInfo>> {
    #[cfg(target_os = "macos")]
    unsafe {
        let opts = ffi::K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY
            | ffi::K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS;
        let arr = ffi::CGWindowListCopyWindowInfo(opts, 0);
        if arr.is_null() {
            return Ok(Vec::new());
        }
        let count = ffi::CFArrayGetCount(arr);
        let mut out = Vec::new();
        for i in 0..count {
            let dict = ffi::CFArrayGetValueAtIndex(arr, i);
            if dict.is_null() {
                continue;
            }
            let layer = ffi::dict_i64(dict, "kCGWindowLayer").unwrap_or(0);
            if layer != 0 {
                continue;
            }
            let id = ffi::dict_i64(dict, "kCGWindowNumber").unwrap_or(0);
            if id <= 0 {
                continue;
            }
            let owner = ffi::dict_string(dict, "kCGWindowOwnerName").unwrap_or_default();
            let name = ffi::dict_string(dict, "kCGWindowName").unwrap_or_default();
            if owner.is_empty() && name.is_empty() {
                continue;
            }
            let pid = ffi::dict_i64(dict, "kCGWindowOwnerPID")
                .filter(|&p| p > 0)
                .map(|p| p as u32);
            let bounds = ffi::dict_subdict(dict, "kCGWindowBounds");
            let (x, y, w, h) = if !bounds.is_null() {
                (
                    ffi::dict_i64(bounds, "X").unwrap_or(0) as i32,
                    ffi::dict_i64(bounds, "Y").unwrap_or(0) as i32,
                    ffi::dict_i64(bounds, "Width").unwrap_or(0).max(0) as u32,
                    ffi::dict_i64(bounds, "Height").unwrap_or(0).max(0) as u32,
                )
            } else {
                (0, 0, 0, 0)
            };
            if w <= 2 || h <= 2 {
                continue;
            }
            let active = out.is_empty(); // CGWindowListCopyWindowInfo orders front-to-back on layer 0
            out.push(WindowInfo {
                handle: id.to_string(),
                title: if name.is_empty() { owner.clone() } else { name },
                app: owner,
                pid,
                x,
                y,
                width: w,
                height: h,
                active,
            });
        }
        ffi::CFRelease(arr);
        Ok(out)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(Vec::new())
    }
}

pub fn focus_window(win: &WindowInfo) -> Result<()> {
    let app = win.app.replace('\\', "\\\\").replace('"', "\\\"");
    let title = win.title.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        r#"
set appName to "{app}"
set winTitle to "{title}"
tell application "System Events"
    if exists (application process appName) then
        set frontmost of application process appName to true
        try
            tell application process appName
                repeat with w in windows
                    if winTitle is "" or (name of w as text) contains winTitle then
                        perform action "AXRaise" of w
                        exit repeat
                    end if
                end repeat
            end tell
        end try
    end if
end tell
"#
    );
    let _ = run_cmd("osascript", &["-e", &script]);
    Ok(())
}

pub fn inspect_tree(handle: Option<&str>) -> Result<Vec<UiElement>> {
    if !has_accessibility_permission() {
        return Err(Error::Denied(
            "macOS Accessibility permission is not granted to this process (`AXIsProcessTrusted() == false`). Grant Accessibility in System Settings -> Privacy & Security -> Accessibility, or use `browser_snapshot` for Chrome/Chromium pages."
                .into(),
        ));
    }
    let app_name = handle
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .and_then(|h| find_matching_window(Some(h)))
        .map(|w| w.app)
        .unwrap_or_default();
    let jxa = format!(
        r#"
const se = Application("System Events");
const wanted = {target};
const procs = se.applicationProcesses();
let front = null;
if (wanted) {{
    const wl = wanted.toLowerCase();
    for (let i = 0; i < procs.length; i++) {{
        try {{
            if (String(procs[i].name() || "").toLowerCase() === wl) {{ front = procs[i]; break; }}
        }} catch (e) {{}}
    }}
}}
if (!front) front = se.applicationProcesses.whose({{ frontmost: true }})[0];
const out = [];
try {{
    const elems = front.entireContents();
    for (let i = 0; i < elems.length && out.length < 120; i++) {{
        try {{
            const el = elems[i];
            const name = String(el.name() || el.description() || "");
            const role = String(el.role() || "");
            if (!name && role !== "AXTextField" && role !== "AXTextArea") continue;
            const pos = el.position();
            const sz = el.size();
            if (sz[0] > 0 && sz[1] > 0) {{
                const ed = (role === "AXTextField" || role === "AXTextArea" || role === "AXComboBox");
                let val = null;
                if (ed) {{
                    try {{ val = String(el.value() ?? ""); }} catch (e) {{}}
                }}
                out.push({{
                    role: role,
                    name: name,
                    x: Math.round(pos[0]),
                    y: Math.round(pos[1]),
                    width: Math.round(sz[0]),
                    height: Math.round(sz[1]),
                    actions: ["AXPress"],
                    editable: ed,
                    value: val
                }});
            }}
        }} catch (e) {{}}
    }}
}} catch (e) {{}}
JSON.stringify(out);
"#,
        target = serde_json::to_string(&app_name).unwrap_or_else(|_| "\"\"".into())
    );
    let raw = run_cmd("osascript", &["-l", "JavaScript", "-e", &jxa])?;
    Ok(serde_json::from_str(raw.trim()).unwrap_or_default())
}

pub fn a11y_click(handle: &str, target_element: &str) -> Result<A11yActionResult> {
    if !has_accessibility_permission() {
        return Ok(A11yActionResult::FallbackNeeded {
            element: None,
            reason: "macOS Accessibility permission not granted".into(),
        });
    }
    let app_name = find_matching_window(Some(handle))
        .map(|w| w.app)
        .unwrap_or_else(|| handle.to_string());
    let jxa = format!(
        r#"
const se = Application("System Events");
const appName = {app_lit};
const wanted = {target_lit}.trim().toLowerCase();
const procs = se.applicationProcesses();
let proc = null;
for (let i = 0; i < procs.length; i++) {{
    try {{
        if (String(procs[i].name() || "").toLowerCase() === appName.toLowerCase()) {{ proc = procs[i]; break; }}
    }} catch (e) {{}}
}}
if (!proc) proc = se.applicationProcesses.whose({{ frontmost: true }})[0];
let found = null;
try {{
    const elems = proc.entireContents();
    for (let i = 0; i < elems.length && i < 250; i++) {{
        try {{
            const el = elems[i];
            const n = String(el.name() || el.description() || "").trim();
            if (!n) continue;
            if (n.toLowerCase() === wanted) {{ found = el; break; }}
            if (!found && n.toLowerCase().includes(wanted)) {{ found = el; }}
        }} catch (e) {{}}
    }}
}} catch (e) {{}}
if (!found) {{
    JSON.stringify({{ status: "not_found" }});
}} else {{
    const pos = found.position();
    const sz = found.size();
    const elObj = {{
        role: String(found.role() || ""),
        name: String(found.name() || found.description() || ""),
        x: Math.round(pos[0]),
        y: Math.round(pos[1]),
        width: Math.round(sz[0]),
        height: Math.round(sz[1]),
        actions: ["AXPress"],
        editable: false
    }};
    try {{
        found.click();
        JSON.stringify({{ status: "confirmed", action: "AXPress", element: elObj }});
    }} catch (e) {{
        JSON.stringify({{ status: "fallback", reason: String(e), element: elObj }});
    }}
}}
"#,
        app_lit = serde_json::to_string(&app_name).unwrap_or_else(|_| "\"\"".into()),
        target_lit = serde_json::to_string(target_element).unwrap_or_else(|_| "\"\"".into())
    );
    let raw = run_cmd("osascript", &["-l", "JavaScript", "-e", &jxa])?;
    let val: Value = serde_json::from_str(raw.trim()).unwrap_or_default();
    match val["status"].as_str().unwrap_or("") {
        "confirmed" => {
            let element: UiElement = serde_json::from_value(val["element"].clone())
                .map_err(|e| Error::tool(format!("invalid AX element payload: {e}")))?;
            Ok(A11yActionResult::Confirmed {
                element,
                action: "AXPress".into(),
                verified: true,
            })
        }
        "fallback" => {
            let element: Option<UiElement> = serde_json::from_value(val["element"].clone()).ok();
            let reason = val["reason"].as_str().unwrap_or("AXPress failed").into();
            Ok(A11yActionResult::FallbackNeeded { element, reason })
        }
        _ => Ok(A11yActionResult::FallbackNeeded {
            element: None,
            reason: format!("element `{target_element}` not found in macOS AX tree"),
        }),
    }
}

pub fn a11y_set_text(handle: &str, target_element: &str, text: &str) -> Result<A11yActionResult> {
    if !has_accessibility_permission() {
        return Ok(A11yActionResult::FallbackNeeded {
            element: None,
            reason: "macOS Accessibility permission not granted".into(),
        });
    }
    let app_name = find_matching_window(Some(handle))
        .map(|w| w.app)
        .unwrap_or_else(|| handle.to_string());
    let jxa = format!(
        r#"
const se = Application("System Events");
const appName = {app_lit};
const wanted = {target_lit}.trim().toLowerCase();
const newText = {text_lit};
const procs = se.applicationProcesses();
let proc = null;
for (let i = 0; i < procs.length; i++) {{
    try {{
        if (String(procs[i].name() || "").toLowerCase() === appName.toLowerCase()) {{ proc = procs[i]; break; }}
    }} catch (e) {{}}
}}
if (!proc) proc = se.applicationProcesses.whose({{ frontmost: true }})[0];
let found = null;
try {{
    const elems = proc.entireContents();
    for (let i = 0; i < elems.length && i < 250; i++) {{
        try {{
            const el = elems[i];
            const r = String(el.role() || "");
            if (r !== "AXTextField" && r !== "AXTextArea" && r !== "AXComboBox") continue;
            const n = String(el.name() || el.description() || "").trim().toLowerCase();
            if (!wanted || n === wanted || n.includes(wanted)) {{
                found = el;
                if (n === wanted) break;
            }}
        }} catch (e) {{}}
    }}
}} catch (e) {{}}
if (!found) {{
    JSON.stringify({{ status: "not_found" }});
}} else {{
    const pos = found.position();
    const sz = found.size();
    try {{
        found.value = newText;
        const rb = String(found.value() ?? "");
        const elObj = {{
            role: String(found.role() || ""),
            name: String(found.name() || found.description() || ""),
            x: Math.round(pos[0]),
            y: Math.round(pos[1]),
            width: Math.round(sz[0]),
            height: Math.round(sz[1]),
            actions: ["AXValue"],
            editable: true,
            value: rb
        }};
        JSON.stringify({{ status: "confirmed", verified: rb === newText, element: elObj }});
    }} catch (e) {{
        JSON.stringify({{ status: "fallback", reason: String(e) }});
    }}
}}
"#,
        app_lit = serde_json::to_string(&app_name).unwrap_or_else(|_| "\"\"".into()),
        target_lit = serde_json::to_string(target_element).unwrap_or_else(|_| "\"\"".into()),
        text_lit = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into()),
    );
    let raw = run_cmd("osascript", &["-l", "JavaScript", "-e", &jxa])?;
    let val: Value = serde_json::from_str(raw.trim()).unwrap_or_default();
    match val["status"].as_str().unwrap_or("") {
        "confirmed" => {
            let element: UiElement = serde_json::from_value(val["element"].clone())
                .map_err(|e| Error::tool(format!("invalid AX element payload: {e}")))?;
            let verified = val["verified"].as_bool().unwrap_or(false);
            Ok(A11yActionResult::Confirmed {
                element,
                action: "AXValue".into(),
                verified,
            })
        }
        _ => Ok(A11yActionResult::FallbackNeeded {
            element: None,
            reason: format!("editable AX element `{target_element}` not found"),
        }),
    }
}

pub fn capture_png(
    win: Option<&WindowInfo>,
    out_path: &Path,
) -> Result<((u32, u32), bool, &'static str)> {
    let out_str = out_path
        .to_str()
        .ok_or_else(|| Error::invalid("screenshot path must be UTF-8"))?;
    if let Some(w) = win {
        // `screencapture -x -o -l <CGWindowID>` captures a specific window in the
        // background without shadow (`-o`) and without stealing focus.
        if run_cmd("screencapture", &["-x", "-o", "-l", &w.handle, out_str]).is_ok() {
            if let Some(dims) = png_dimensions(out_path).filter(|&(pw, ph)| pw > 0 && ph > 0) {
                return Ok((dims, false, "macos_screencapture_window"));
            }
        }
    }
    if run_cmd("screencapture", &["-x", out_str]).is_ok() {
        if let Some(dims) = png_dimensions(out_path).filter(|&(pw, ph)| pw > 0 && ph > 0) {
            return Ok((dims, false, "macos_screencapture_display"));
        }
    }
    if !has_screen_capture_permission() {
        return Err(Error::Denied(
            "macOS refused `screencapture` because Screen Recording permission is not granted (`CGPreflightScreenCaptureAccess() == false`). Grant Screen Recording in System Settings -> Privacy & Security -> Screen & System Audio Recording, or use `browser_screenshot` for Chrome/Chromium pages."
                .into(),
        ));
    }
    Err(Error::tool(
        "macOS `screencapture` failed to write a PNG (display may be asleep or locked)",
    ))
}

#[cfg(target_os = "macos")]
fn post_mouse_event(event_type: u32, x: i32, y: i32, button: u32, click_state: i64) {
    unsafe {
        let pt = ffi::CGPoint {
            x: x as f64,
            y: y as f64,
        };
        let ev = ffi::CGEventCreateMouseEvent(std::ptr::null(), event_type, pt, button);
        if !ev.is_null() {
            if click_state > 0 {
                ffi::CGEventSetIntegerValueField(
                    ev,
                    ffi::K_CG_MOUSE_EVENT_CLICK_STATE,
                    click_state,
                );
            }
            ffi::CGEventPost(ffi::K_CG_HID_EVENT_TAP, ev);
            ffi::CFRelease(ev);
        }
    }
}

pub fn pointer_move(from: (i32, i32), to: (i32, i32), humanize: bool) -> Result<()> {
    let points = if humanize {
        bezier_path(from, to, MOVE_STEPS)
    } else {
        vec![to]
    };
    let pause = Duration::from_millis(MOVE_SLEEP_MS);
    #[cfg(target_os = "macos")]
    {
        for (x, y) in points {
            post_mouse_event(
                ffi::K_CG_EVENT_MOUSE_MOVED,
                x,
                y,
                ffi::K_CG_MOUSE_BUTTON_LEFT,
                0,
            );
            if humanize {
                std::thread::sleep(pause);
            }
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (points, pause);
        Err(Error::invalid("macOS pointer_move called on non-macOS"))
    }
}

pub fn pointer_click(
    x: i32,
    y: i32,
    button: &str,
    double_click: bool,
    humanize: bool,
) -> Result<()> {
    pointer_move(
        (x.saturating_sub(40), y.saturating_sub(24)),
        (x, y),
        humanize,
    )?;
    #[cfg(target_os = "macos")]
    {
        let (dn, up, btn) = match button {
            "right" => (
                ffi::K_CG_EVENT_RIGHT_MOUSE_DOWN,
                ffi::K_CG_EVENT_RIGHT_MOUSE_UP,
                ffi::K_CG_MOUSE_BUTTON_RIGHT,
            ),
            "middle" => (
                ffi::K_CG_EVENT_OTHER_MOUSE_DOWN,
                ffi::K_CG_EVENT_OTHER_MOUSE_UP,
                ffi::K_CG_MOUSE_BUTTON_CENTER,
            ),
            _ => (
                ffi::K_CG_EVENT_LEFT_MOUSE_DOWN,
                ffi::K_CG_EVENT_LEFT_MOUSE_UP,
                ffi::K_CG_MOUSE_BUTTON_LEFT,
            ),
        };
        let clicks = if double_click { 2 } else { 1 };
        for click_num in 1..=clicks {
            post_mouse_event(dn, x, y, btn, click_num);
            std::thread::sleep(Duration::from_millis(20));
            post_mouse_event(up, x, y, btn, click_num);
            if click_num < clicks {
                std::thread::sleep(Duration::from_millis(40));
            }
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (button, double_click);
        Err(Error::invalid("macOS pointer_click called on non-macOS"))
    }
}

pub fn pointer_drag(from: (i32, i32), to: (i32, i32), button: &str, humanize: bool) -> Result<()> {
    let points = bezier_path(from, to, if humanize { 10 } else { 4 });
    #[cfg(target_os = "macos")]
    {
        let (dn, drag, up, btn) = match button {
            "right" => (
                ffi::K_CG_EVENT_RIGHT_MOUSE_DOWN,
                ffi::K_CG_EVENT_RIGHT_MOUSE_DRAGGED,
                ffi::K_CG_EVENT_RIGHT_MOUSE_UP,
                ffi::K_CG_MOUSE_BUTTON_RIGHT,
            ),
            "middle" => (
                ffi::K_CG_EVENT_OTHER_MOUSE_DOWN,
                ffi::K_CG_EVENT_OTHER_MOUSE_DRAGGED,
                ffi::K_CG_EVENT_OTHER_MOUSE_UP,
                ffi::K_CG_MOUSE_BUTTON_CENTER,
            ),
            _ => (
                ffi::K_CG_EVENT_LEFT_MOUSE_DOWN,
                ffi::K_CG_EVENT_LEFT_MOUSE_DRAGGED,
                ffi::K_CG_EVENT_LEFT_MOUSE_UP,
                ffi::K_CG_MOUSE_BUTTON_LEFT,
            ),
        };
        post_mouse_event(dn, from.0, from.1, btn, 1);
        for (px, py) in points.iter().skip(1) {
            std::thread::sleep(Duration::from_millis(15));
            post_mouse_event(drag, *px, *py, btn, 1);
        }
        std::thread::sleep(Duration::from_millis(15));
        post_mouse_event(up, to.0, to.1, btn, 1);
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (points, button);
        Err(Error::invalid("macOS pointer_drag called on non-macOS"))
    }
}

pub fn pointer_scroll(delta: i32) -> Result<()> {
    #[cfg(target_os = "macos")]
    unsafe {
        let ev = ffi::CGEventCreateScrollWheelEvent(
            std::ptr::null(),
            ffi::K_CG_SCROLL_EVENT_UNIT_LINE,
            1,
            -delta,
        );
        if ev.is_null() {
            return Err(Error::tool("CGEventCreateScrollWheelEvent returned null"));
        }
        ffi::CGEventPost(ffi::K_CG_HID_EVENT_TAP, ev);
        ffi::CFRelease(ev);
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = delta;
        Err(Error::invalid("macOS pointer_scroll called on non-macOS"))
    }
}

fn macos_string(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

pub fn type_text(text: &str) -> Result<()> {
    if !has_accessibility_permission() {
        return Err(Error::Denied(
            "macOS Accessibility permission is not granted (`AXIsProcessTrusted() == false`). Grant Accessibility in System Settings -> Privacy & Security -> Accessibility, or use `browser_action` for Chrome/Chromium pages."
                .into(),
        ));
    }
    let escaped = macos_string(text);
    run_cmd(
        "osascript",
        &[
            "-e",
            &format!("tell application \"System Events\" to keystroke \"{escaped}\""),
        ],
    )?;
    Ok(())
}

pub fn key_press(chord: &KeyChord) -> Result<()> {
    if !has_accessibility_permission() {
        return Err(Error::Denied(
            "macOS Accessibility permission is not granted (`AXIsProcessTrusted() == false`). Grant Accessibility in System Settings -> Privacy & Security -> Accessibility, or use `browser_action` for Chrome/Chromium pages."
                .into(),
        ));
    }
    let script = format!(
        "tell application \"System Events\" to {}",
        chord.apple_script()
    );
    run_cmd("osascript", &["-e", &script])?;
    Ok(())
}

pub fn macos_key_code(key: &str) -> Option<u32> {
    Some(match key {
        "return" => 36,
        "tab" => 48,
        "space" => 49,
        "backspace" => 51,
        "escape" => 53,
        "delete" => 117,
        "left" => 123,
        "right" => 124,
        "down" => 125,
        "up" => 126,
        "home" => 115,
        "end" => 119,
        "pageup" => 116,
        "pagedown" => 121,
        "f1" => 122,
        "f2" => 120,
        "f3" => 99,
        "f4" => 118,
        "f5" => 96,
        "f6" => 97,
        "f7" => 98,
        "f8" => 100,
        "f9" => 101,
        "f10" => 109,
        "f11" => 103,
        "f12" => 111,
        _ => return None,
    })
}
