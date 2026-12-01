//! macOS desktop automation backend using native `CoreGraphics`,
//! `CoreFoundation`, and `ApplicationServices` FFI (zero PyObjC / `import Quartz`
//! dependency) plus `screencapture` and `System Events` Accessibility (`AXPress`
//! and `AXValue`).

use std::path::Path;
use std::time::Duration;

#[cfg(target_os = "macos")]
use super::find_matching_window;
use super::{
    bezier_path, png_dimensions, run_cmd, A11yActionResult, CapabilitiesStatus, DisplayBackend,
    KeyChord, UiElement, WindowInfo, MOVE_SLEEP_MS, MOVE_STEPS,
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

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct CGSize {
        pub width: f64,
        pub height: f64,
    }

    pub const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    pub const K_CF_NUMBER_SINT64_TYPE: isize = 4;
    pub const K_CF_NUMBER_FLOAT64_TYPE: isize = 6;
    pub const K_AX_VALUE_CGPOINT_TYPE: u32 = 1;
    pub const K_AX_VALUE_CGSIZE_TYPE: u32 = 2;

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

    pub const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
    pub const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
    pub const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
    pub const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        pub fn CFGetTypeID(cf: *const c_void) -> usize;
        pub fn CFStringGetTypeID() -> usize;
        pub fn CFBooleanGetTypeID() -> usize;
        pub fn CFBooleanGetValue(boolean: *const c_void) -> bool;
        pub fn CFArrayGetTypeID() -> usize;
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
        pub fn CFRetain(cf: *const c_void) -> *const c_void;
        pub fn CFRelease(cf: *const c_void);
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        pub fn CGPreflightScreenCaptureAccess() -> bool;
        pub fn CGSessionCopyCurrentDictionary() -> *const c_void;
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
        pub fn CGEventCreateKeyboardEvent(
            source: *const c_void,
            virtual_key: u16,
            key_down: bool,
        ) -> *mut c_void;
        pub fn CGEventKeyboardSetUnicodeString(
            event: *mut c_void,
            string_length: usize,
            unicode_string: *const u16,
        );
        pub fn CGEventSetFlags(event: *mut c_void, flags: u64);
        pub fn CGEventPost(tap: u32, event: *mut c_void);
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        pub fn AXIsProcessTrusted() -> bool;
        pub fn AXUIElementCreateApplication(pid: i32) -> *const c_void;
        pub fn AXUIElementCreateSystemWide() -> *const c_void;
        pub fn AXUIElementCopyAttributeValue(
            element: *const c_void,
            attribute: *const c_void,
            value: *mut *const c_void,
        ) -> i32;
        pub fn AXUIElementSetAttributeValue(
            element: *const c_void,
            attribute: *const c_void,
            value: *const c_void,
        ) -> i32;
        pub fn AXUIElementCopyActionNames(element: *const c_void, names: *mut *const c_void)
            -> i32;
        pub fn AXUIElementPerformAction(element: *const c_void, action: *const c_void) -> i32;
        pub fn AXValueGetValue(value: *const c_void, the_type: u32, value_ptr: *mut c_void)
            -> bool;
    }

    pub unsafe fn cf_string_to_rust(val: *const c_void) -> Option<String> {
        if val.is_null() || CFGetTypeID(val) != CFStringGetTypeID() {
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

    pub unsafe fn ax_copy_attr(el: *const c_void, attr: &str) -> *const c_void {
        let k = cf_str(attr);
        if k.is_null() {
            return std::ptr::null();
        }
        let mut out: *const c_void = std::ptr::null();
        let err = AXUIElementCopyAttributeValue(el, k, &mut out);
        CFRelease(k);
        if err == 0 {
            out
        } else {
            std::ptr::null()
        }
    }

    pub unsafe fn ax_string_attr(el: *const c_void, attr: &str) -> Option<String> {
        let val = ax_copy_attr(el, attr);
        if val.is_null() {
            return None;
        }
        let res = cf_string_to_rust(val);
        CFRelease(val);
        res
    }

    pub unsafe fn ax_rect(el: *const c_void) -> (i32, i32, u32, u32) {
        let mut pt = CGPoint { x: 0.0, y: 0.0 };
        let mut sz = CGSize {
            width: 0.0,
            height: 0.0,
        };
        let pos_val = ax_copy_attr(el, "AXPosition");
        let mut pos_ok = false;
        if !pos_val.is_null() {
            pos_ok = AXValueGetValue(
                pos_val,
                K_AX_VALUE_CGPOINT_TYPE,
                (&mut pt as *mut CGPoint).cast::<c_void>(),
            );
            CFRelease(pos_val);
        }
        let sz_val = ax_copy_attr(el, "AXSize");
        let mut sz_ok = false;
        if !sz_val.is_null() {
            sz_ok = AXValueGetValue(
                sz_val,
                K_AX_VALUE_CGSIZE_TYPE,
                (&mut sz as *mut CGSize).cast::<c_void>(),
            );
            CFRelease(sz_val);
        }
        if !pos_ok || !sz_ok {
            return (0, 0, 0, 0);
        }
        (
            pt.x.round() as i32,
            pt.y.round() as i32,
            sz.width.round().max(0.0) as u32,
            sz.height.round().max(0.0) as u32,
        )
    }

    pub unsafe fn ax_actions(el: *const c_void) -> Vec<String> {
        let mut arr: *const c_void = std::ptr::null();
        if AXUIElementCopyActionNames(el, &mut arr) != 0 || arr.is_null() {
            return Vec::new();
        }
        let mut out = Vec::new();
        if CFGetTypeID(arr) == CFArrayGetTypeID() {
            let n = CFArrayGetCount(arr);
            for i in 0..n {
                let item = CFArrayGetValueAtIndex(arr, i);
                if let Some(s) = cf_string_to_rust(item) {
                    out.push(s);
                }
            }
        }
        CFRelease(arr);
        out
    }

    pub unsafe fn cf_str(s: &str) -> *const c_void {
        let clean = if s.contains('\0') {
            s.replace('\0', "")
        } else {
            s.to_string()
        };
        let cs = CString::new(clean).unwrap_or_default();
        CFStringCreateWithCString(std::ptr::null(), cs.as_ptr(), K_CF_STRING_ENCODING_UTF8)
    }

    pub unsafe fn dict_string(dict: *const c_void, key: &str) -> Option<String> {
        let k = cf_str(key);
        if k.is_null() {
            return None;
        }
        let val = CFDictionaryGetValue(dict, k);
        CFRelease(k);
        if val.is_null() || CFGetTypeID(val) != CFStringGetTypeID() {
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

pub fn is_screen_locked() -> bool {
    #[cfg(target_os = "macos")]
    unsafe {
        let dict = ffi::CGSessionCopyCurrentDictionary();
        if dict.is_null() {
            return false;
        }
        let key = ffi::cf_str("CGSSessionScreenIsLocked");
        let val = ffi::CFDictionaryGetValue(dict, key);
        let locked = if !val.is_null() && ffi::CFGetTypeID(val) == ffi::CFBooleanGetTypeID() {
            ffi::CFBooleanGetValue(val)
        } else {
            false
        };
        ffi::CFRelease(key);
        ffi::CFRelease(dict);
        locked
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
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

#[cfg(target_os = "macos")]
unsafe fn ax_root_for_handle(handle: Option<&str>) -> *const std::ffi::c_void {
    if let Some(win) = handle
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .and_then(|h| find_matching_window(Some(h)))
    {
        if let Some(pid) = win.pid {
            let app = ffi::AXUIElementCreateApplication(pid as i32);
            if !app.is_null() {
                return app;
            }
        }
    }
    // Fallback to focused application on system-wide element
    let sys = ffi::AXUIElementCreateSystemWide();
    if !sys.is_null() {
        let focused = ffi::ax_copy_attr(sys, "AXFocusedApplication");
        ffi::CFRelease(sys);
        if !focused.is_null() {
            return focused;
        }
    }
    if let Ok(wins) = list_windows() {
        if let Some(pid) = wins.first().and_then(|w| w.pid) {
            let app = ffi::AXUIElementCreateApplication(pid as i32);
            if !app.is_null() {
                return app;
            }
        }
    }
    std::ptr::null()
}

#[cfg(target_os = "macos")]
unsafe fn ax_walk_elements(
    node: *const std::ffi::c_void,
    depth: usize,
    out: &mut Vec<(UiElement, *const std::ffi::c_void)>,
    limit: usize,
) {
    if node.is_null() || depth > 12 || out.len() >= limit {
        return;
    }
    let role = ffi::ax_string_attr(node, "AXRole").unwrap_or_default();
    let name = ffi::ax_string_attr(node, "AXTitle")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| ffi::ax_string_attr(node, "AXDescription").filter(|s| !s.trim().is_empty()))
        .or_else(|| ffi::ax_string_attr(node, "AXIdentifier").filter(|s| !s.trim().is_empty()))
        .unwrap_or_default()
        .trim()
        .to_string();
    let actions = ffi::ax_actions(node);
    let editable = matches!(
        role.as_str(),
        "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField"
    );
    let value = if editable || matches!(role.as_str(), "AXStaticText" | "AXValueIndicator") {
        ffi::ax_string_attr(node, "AXValue").filter(|s| !s.is_empty())
    } else {
        None
    };
    let (x, y, width, height) = ffi::ax_rect(node);
    let keep = (!name.is_empty() || editable || value.is_some())
        && (width > 0 && height > 0 || !actions.is_empty() || value.is_some());
    if keep && role != "AXApplication" && role != "AXWindow" && role != "AXGroup" {
        ffi::CFRetain(node);
        out.push((
            UiElement {
                role,
                name,
                x,
                y,
                width,
                height,
                actions,
                editable,
                value,
            },
            node,
        ));
    }
    let children = ffi::ax_copy_attr(node, "AXChildren");
    if !children.is_null() {
        if ffi::CFGetTypeID(children) == ffi::CFArrayGetTypeID() {
            let n = ffi::CFArrayGetCount(children).min(120);
            for i in 0..n {
                if out.len() >= limit {
                    break;
                }
                let child = ffi::CFArrayGetValueAtIndex(children, i);
                ax_walk_elements(child, depth + 1, out, limit);
            }
        }
        ffi::CFRelease(children);
    }
}

pub fn inspect_tree(handle: Option<&str>) -> Result<Vec<UiElement>> {
    if !has_accessibility_permission() {
        return Err(Error::Denied(
            "macOS Accessibility permission is not granted to this process (`AXIsProcessTrusted() == false`). Grant Accessibility in System Settings -> Privacy & Security -> Accessibility, or use `browser_snapshot` for Chrome/Chromium pages."
                .into(),
        ));
    }
    #[cfg(target_os = "macos")]
    unsafe {
        let root = ax_root_for_handle(handle);
        if root.is_null() {
            return Ok(Vec::new());
        }
        let mut nodes = Vec::new();
        ax_walk_elements(root, 0, &mut nodes, 160);
        ffi::CFRelease(root);
        let mut elems = Vec::with_capacity(nodes.len());
        for (el, ptr) in nodes {
            ffi::CFRelease(ptr);
            elems.push(el);
        }
        Ok(elems)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = handle;
        Ok(Vec::new())
    }
}

pub fn a11y_click(handle: &str, target_element: &str) -> Result<A11yActionResult> {
    if !has_accessibility_permission() {
        return Ok(A11yActionResult::FallbackNeeded {
            element: None,
            reason: "macOS Accessibility permission not granted".into(),
        });
    }
    #[cfg(target_os = "macos")]
    unsafe {
        let root = ax_root_for_handle(Some(handle));
        if root.is_null() {
            return Ok(A11yActionResult::FallbackNeeded {
                element: None,
                reason: format!("no AX application resolved for `{handle}`"),
            });
        }
        let mut nodes = Vec::new();
        ax_walk_elements(root, 0, &mut nodes, 240);
        ffi::CFRelease(root);
        let q = target_element.trim().to_ascii_lowercase();
        let chosen_idx = nodes
            .iter()
            .position(|(el, _)| {
                el.name.to_ascii_lowercase() == q && el.actions.iter().any(|a| a == "AXPress")
            })
            .or_else(|| {
                nodes
                    .iter()
                    .position(|(el, _)| el.name.to_ascii_lowercase() == q)
            })
            .or_else(|| {
                nodes.iter().position(|(el, _)| {
                    el.name.to_ascii_lowercase().contains(&q)
                        && el.actions.iter().any(|a| a == "AXPress")
                })
            })
            .or_else(|| {
                nodes
                    .iter()
                    .position(|(el, _)| el.name.to_ascii_lowercase().contains(&q))
            });

        let result = if let Some(idx) = chosen_idx {
            let (ref el, ptr) = nodes[idx];
            let action_name = el
                .actions
                .iter()
                .find(|a| a.as_str() == "AXPress")
                .or_else(|| el.actions.first())
                .cloned()
                .unwrap_or_else(|| "AXPress".to_string());
            let act_cf = ffi::cf_str(&action_name);
            let err = ffi::AXUIElementPerformAction(ptr, act_cf);
            ffi::CFRelease(act_cf);
            if err == 0 {
                A11yActionResult::Confirmed {
                    element: el.clone(),
                    action: action_name,
                    verified: true,
                }
            } else {
                A11yActionResult::FallbackNeeded {
                    element: Some(el.clone()),
                    reason: format!("AXUIElementPerformAction({action_name}) returned error {err}"),
                }
            }
        } else {
            A11yActionResult::FallbackNeeded {
                element: None,
                reason: format!("element `{target_element}` not found in macOS AX tree"),
            }
        };
        for (_, ptr) in nodes {
            ffi::CFRelease(ptr);
        }
        Ok(result)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (handle, target_element);
        Ok(A11yActionResult::FallbackNeeded {
            element: None,
            reason: "not on macOS".into(),
        })
    }
}

pub fn a11y_set_text(handle: &str, target_element: &str, text: &str) -> Result<A11yActionResult> {
    if !has_accessibility_permission() {
        return Ok(A11yActionResult::FallbackNeeded {
            element: None,
            reason: "macOS Accessibility permission not granted".into(),
        });
    }
    #[cfg(target_os = "macos")]
    unsafe {
        let root = ax_root_for_handle(Some(handle));
        if root.is_null() {
            return Ok(A11yActionResult::FallbackNeeded {
                element: None,
                reason: format!("no AX application resolved for `{handle}`"),
            });
        }
        let mut nodes = Vec::new();
        ax_walk_elements(root, 0, &mut nodes, 240);
        ffi::CFRelease(root);
        let q = target_element.trim().to_ascii_lowercase();
        let chosen_idx = nodes
            .iter()
            .position(|(el, _)| el.editable && (q.is_empty() || el.name.to_ascii_lowercase() == q))
            .or_else(|| {
                nodes
                    .iter()
                    .position(|(el, _)| el.editable && el.name.to_ascii_lowercase().contains(&q))
            });

        let result = if let Some(idx) = chosen_idx {
            let (mut el, ptr) = (nodes[idx].0.clone(), nodes[idx].1);
            let k = ffi::cf_str("AXValue");
            let v = ffi::cf_str(text);
            let err = ffi::AXUIElementSetAttributeValue(ptr, k, v);
            ffi::CFRelease(k);
            ffi::CFRelease(v);
            if err == 0 {
                let rb = ffi::ax_string_attr(ptr, "AXValue");
                let verified = rb.as_deref() == Some(text);
                el.value = rb;
                A11yActionResult::Confirmed {
                    element: el,
                    action: "AXValue".into(),
                    verified,
                }
            } else {
                A11yActionResult::FallbackNeeded {
                    element: Some(el),
                    reason: format!("AXUIElementSetAttributeValue(AXValue) returned error {err}"),
                }
            }
        } else {
            A11yActionResult::FallbackNeeded {
                element: None,
                reason: format!("editable AX element `{target_element}` not found"),
            }
        };
        for (_, ptr) in nodes {
            ffi::CFRelease(ptr);
        }
        Ok(result)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (handle, target_element, text);
        Ok(A11yActionResult::FallbackNeeded {
            element: None,
            reason: "not on macOS".into(),
        })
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

#[cfg(target_os = "macos")]
fn post_key_vk(vk: u16, flags: u64) {
    unsafe {
        for down in [true, false] {
            let ev = ffi::CGEventCreateKeyboardEvent(std::ptr::null(), vk, down);
            if !ev.is_null() {
                if flags != 0 {
                    ffi::CGEventSetFlags(ev, flags);
                }
                ffi::CGEventPost(ffi::K_CG_HID_EVENT_TAP, ev);
                ffi::CFRelease(ev);
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn post_unicode_char(ch: char) {
    let mut utf16 = [0u16; 2];
    let encoded = ch.encode_utf16(&mut utf16);
    unsafe {
        for down in [true, false] {
            let ev = ffi::CGEventCreateKeyboardEvent(std::ptr::null(), 0, down);
            if !ev.is_null() {
                ffi::CGEventKeyboardSetUnicodeString(ev, encoded.len(), encoded.as_ptr());
                ffi::CGEventPost(ffi::K_CG_HID_EVENT_TAP, ev);
                ffi::CFRelease(ev);
            }
        }
    }
}

pub fn type_text(text: &str) -> Result<()> {
    if !has_accessibility_permission() {
        return Err(Error::Denied(
            "macOS Accessibility permission is not granted (`AXIsProcessTrusted() == false`). Grant Accessibility in System Settings -> Privacy & Security -> Accessibility, or use `browser_action` for Chrome/Chromium pages."
                .into(),
        ));
    }
    #[cfg(target_os = "macos")]
    {
        for ch in text.chars() {
            match ch {
                '\n' => post_key_vk(36, 0),
                '\r' => {}
                '\t' => post_key_vk(48, 0),
                other => post_unicode_char(other),
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = text;
        Err(Error::invalid("macOS type_text called on non-macOS"))
    }
}

pub fn key_press(chord: &KeyChord) -> Result<()> {
    if !has_accessibility_permission() {
        return Err(Error::Denied(
            "macOS Accessibility permission is not granted (`AXIsProcessTrusted() == false`). Grant Accessibility in System Settings -> Privacy & Security -> Accessibility, or use `browser_action` for Chrome/Chromium pages."
                .into(),
        ));
    }
    #[cfg(target_os = "macos")]
    {
        let mut flags = 0u64;
        if chord.shift {
            flags |= ffi::K_CG_EVENT_FLAG_MASK_SHIFT;
        }
        if chord.ctrl {
            flags |= ffi::K_CG_EVENT_FLAG_MASK_CONTROL;
        }
        if chord.alt {
            flags |= ffi::K_CG_EVENT_FLAG_MASK_ALTERNATE;
        }
        if chord.meta {
            flags |= ffi::K_CG_EVENT_FLAG_MASK_COMMAND;
        }
        if let Some(vk) = macos_key_code(&chord.key).map(|c| c as u16) {
            post_key_vk(vk, flags);
            return Ok(());
        }
        if flags == 0 && chord.key.chars().count() == 1 {
            if let Some(ch) = chord.key.chars().next() {
                post_unicode_char(ch);
                return Ok(());
            }
        }
        let script = format!(
            "tell application \"System Events\" to {}",
            chord.apple_script()
        );
        run_cmd("osascript", &["-e", &script])?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = chord;
        Err(Error::invalid("macOS key_press called on non-macOS"))
    }
}

pub fn macos_key_code(key: &str) -> Option<u32> {
    Some(match key {
        "a" => 0,
        "s" => 1,
        "d" => 2,
        "f" => 3,
        "h" => 4,
        "g" => 5,
        "z" => 6,
        "x" => 7,
        "c" => 8,
        "v" => 9,
        "b" => 11,
        "q" => 12,
        "w" => 13,
        "e" => 14,
        "r" => 15,
        "y" => 16,
        "t" => 17,
        "1" => 18,
        "2" => 19,
        "3" => 20,
        "4" => 21,
        "6" => 22,
        "5" => 23,
        "=" => 24,
        "9" => 25,
        "7" => 26,
        "-" => 27,
        "8" => 28,
        "0" => 29,
        "]" => 30,
        "o" => 31,
        "u" => 32,
        "[" => 33,
        "i" => 34,
        "p" => 35,
        "return" => 36,
        "l" => 37,
        "j" => 38,
        "'" => 39,
        "k" => 40,
        ";" => 41,
        "\\" => 42,
        "," => 43,
        "/" => 44,
        "n" => 45,
        "m" => 46,
        "." => 47,
        "tab" => 48,
        "space" => 49,
        "`" => 50,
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
