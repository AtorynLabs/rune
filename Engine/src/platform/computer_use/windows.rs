//! Windows desktop automation backend:
//! - Native Win32 / GDI FFI (`user32.dll`, `gdi32.dll`, `CreateProcessW` with
//!   `SW_SHOWNOACTIVATE`, `ToolHelp` process tree, `EnumWindows`, `PrintWindow` /
//!   multi-monitor `BitBlt` + pure-Rust PNG encoder, DPI-aware `SetCursorPos` +
//!   `SendInput` with Unicode & `Win`/`Meta` key support) executing in <2ms.
//! - Background UI Automation (`InvokePattern`, `TogglePattern`,
//!   `SelectionItemPattern`, `ValuePattern`) + Win32 `BM_CLICK` / `WM_SETTEXT`
//!   with read-back verification.

use std::path::Path;
#[cfg(target_os = "windows")]
use std::time::Duration;

use serde_json::Value;

use super::{
    bezier_path, find_matching_window, run_cmd, A11yActionResult, CapabilitiesStatus,
    DisplayBackend, KeyChord, UiElement, WindowInfo, MOVE_STEPS,
};
#[cfg(target_os = "windows")]
use super::{png_dimensions, MOVE_SLEEP_MS};
use crate::error::{Error, Result};

#[cfg(target_os = "windows")]
mod ffi {
    use std::ffi::c_void;

    pub type Hwnd = isize;
    pub type Hdc = isize;
    pub type HgdIObj = isize;
    pub type Bool = i32;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct Rect {
        pub left: i32,
        pub top: i32,
        pub right: i32,
        pub bottom: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct BitmapInfoHeader {
        pub bi_size: u32,
        pub bi_width: i32,
        pub bi_height: i32,
        pub bi_planes: u16,
        pub bi_bit_count: u16,
        pub bi_compression: u32,
        pub bi_size_image: u32,
        pub bi_x_pels_per_meter: i32,
        pub bi_y_pels_per_meter: i32,
        pub bi_clr_used: u32,
        pub bi_clr_important: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct BitmapInfo {
        pub bmi_header: BitmapInfoHeader,
        pub bmi_colors: [u32; 1],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct MouseInput {
        pub dx: i32,
        pub dy: i32,
        pub mouse_data: u32,
        pub dw_flags: u32,
        pub time: u32,
        pub dw_extra_info: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct KeybdInput {
        pub w_vk: u16,
        pub w_scan: u16,
        pub dw_flags: u32,
        pub time: u32,
        pub dw_extra_info: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub union InputUnion {
        pub mi: MouseInput,
        pub ki: KeybdInput,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Input {
        pub r#type: u32,
        pub u: InputUnion,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = assert!(std::mem::size_of::<Input>() == 40);

    pub const INPUT_MOUSE: u32 = 0;
    pub const INPUT_KEYBOARD: u32 = 1;

    pub const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
    pub const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
    pub const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
    pub const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
    pub const MOUSEEVENTF_MIDDLEDOWN: u32 = 0x0020;
    pub const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;
    pub const MOUSEEVENTF_WHEEL: u32 = 0x0800;

    pub const KEYEVENTF_KEYUP: u32 = 0x0002;
    pub const KEYEVENTF_UNICODE: u32 = 0x0004;

    pub const SW_SHOWNOACTIVATE: u16 = 4;
    pub const SW_SHOW: i32 = 5;
    pub const SW_RESTORE: i32 = 9;

    pub const HWND_BOTTOM: Hwnd = 1;
    pub const SWP_NOSIZE: u32 = 0x0001;
    pub const SWP_NOMOVE: u32 = 0x0002;
    pub const SWP_NOACTIVATE: u32 = 0x0010;

    pub const SM_XVIRTUALSCREEN: i32 = 76;
    pub const SM_YVIRTUALSCREEN: i32 = 77;
    pub const SM_CXVIRTUALSCREEN: i32 = 78;
    pub const SM_CYVIRTUALSCREEN: i32 = 79;

    pub const SRCCOPY: u32 = 0x00CC_0020;
    pub const CAPTUREBLT: u32 = 0x4000_0000;
    pub const DIB_RGB_COLORS: u32 = 0;

    pub const DESKTOP_READOBJECTS: u32 = 0x0001;
    pub const UOI_NAME: i32 = 2;
    pub const ERROR_ACCESS_DENIED: u32 = 5;

    pub type EnumWindowsProc = unsafe extern "system" fn(Hwnd, isize) -> Bool;

    #[link(name = "kernel32")]
    extern "system" {
        pub fn GetLastError() -> u32;
    }

    #[link(name = "user32")]
    extern "system" {
        pub fn OpenInputDesktop(dw_flags: u32, f_inherit: Bool, dw_desired_access: u32) -> Hwnd;
        pub fn CloseDesktop(h_desktop: Hwnd) -> Bool;
        pub fn GetUserObjectInformationW(
            h_obj: Hwnd,
            n_index: i32,
            pv_info: *mut c_void,
            n_length: u32,
            lpn_length_needed: *mut u32,
        ) -> Bool;
        pub fn SetProcessDpiAwarenessContext(value: isize) -> Bool;
        pub fn SetProcessDPIAware() -> Bool;
        pub fn EnumWindows(lp_enum_func: EnumWindowsProc, l_param: isize) -> Bool;
        pub fn IsWindowVisible(hwnd: Hwnd) -> Bool;
        pub fn IsIconic(hwnd: Hwnd) -> Bool;
        pub fn GetWindowTextW(hwnd: Hwnd, lp_string: *mut u16, n_max_count: i32) -> i32;
        pub fn GetWindowRect(hwnd: Hwnd, lp_rect: *mut Rect) -> Bool;
        pub fn GetWindowThreadProcessId(hwnd: Hwnd, lpdw_process_id: *mut u32) -> u32;
        pub fn GetForegroundWindow() -> Hwnd;
        pub fn SetForegroundWindow(hwnd: Hwnd) -> Bool;
        pub fn BringWindowToTop(hwnd: Hwnd) -> Bool;
        pub fn ShowWindow(hwnd: Hwnd, n_cmd_show: i32) -> Bool;
        pub fn SetWindowPos(
            hwnd: Hwnd,
            hwnd_insert_after: Hwnd,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            u_flags: u32,
        ) -> Bool;
        pub fn AttachThreadInput(id_attach: u32, id_attach_to: u32, f_attach: Bool) -> Bool;
        pub fn PrintWindow(hwnd: Hwnd, hdc_blt: Hdc, n_flags: u32) -> Bool;
        pub fn GetDC(hwnd: Hwnd) -> Hdc;
        pub fn ReleaseDC(hwnd: Hwnd, hdc: Hdc) -> i32;
        pub fn GetSystemMetrics(n_index: i32) -> i32;
        pub fn SetCursorPos(x: i32, y: i32) -> Bool;
        pub fn SendInput(c_inputs: u32, p_inputs: *const Input, cb_size: i32) -> u32;
    }

    #[link(name = "gdi32")]
    extern "system" {
        pub fn CreateCompatibleDC(hdc: Hdc) -> Hdc;
        pub fn DeleteDC(hdc: Hdc) -> Bool;
        pub fn CreateDIBSection(
            hdc: Hdc,
            pbmi: *const BitmapInfo,
            usage: u32,
            ppv_bits: *mut *mut c_void,
            h_section: isize,
            offset: u32,
        ) -> HgdIObj;
        pub fn SelectObject(hdc: Hdc, h: HgdIObj) -> HgdIObj;
        pub fn DeleteObject(ho: HgdIObj) -> Bool;
        pub fn BitBlt(
            hdc: Hdc,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            hdc_src: Hdc,
            x1: i32,
            y1: i32,
            rop: u32,
        ) -> Bool;
    }

    pub fn ensure_dpi_aware() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| unsafe {
            if SetProcessDpiAwarenessContext(-4) == 0 {
                let _ = SetProcessDPIAware();
            }
        });
    }
}

pub fn is_screen_locked() -> bool {
    #[cfg(target_os = "windows")]
    unsafe {
        let desk = ffi::OpenInputDesktop(0, 0, ffi::DESKTOP_READOBJECTS);
        if desk == 0 {
            return ffi::GetLastError() == ffi::ERROR_ACCESS_DENIED;
        }
        let mut buf = [0u16; 128];
        let mut needed: u32 = 0;
        let ok = ffi::GetUserObjectInformationW(
            desk,
            ffi::UOI_NAME,
            buf.as_mut_ptr() as *mut std::ffi::c_void,
            (buf.len() * 2) as u32,
            &mut needed,
        );
        let _ = ffi::CloseDesktop(desk);
        if ok != 0 {
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let name = String::from_utf16_lossy(&buf[..len]);
            return name.eq_ignore_ascii_case("Winlogon")
                || name.eq_ignore_ascii_case("Screen-saver");
        }
        false
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

pub fn status(
    backend: DisplayBackend,
    chrome_binary: Option<String>,
    active_cdp_port: Option<u16>,
) -> CapabilitiesStatus {
    let browser_cdp = chrome_binary.is_some();
    let mut notes = vec![
        "Windows native Win32/GDI FFI, UI Automation (InvokePattern / ValuePattern), and PrintWindow run in the background without moving your cursor when supported by the target control."
            .into(),
        "Windows UIPI blocks non-elevated processes from injecting input into elevated (Administrator) windows."
            .into(),
    ];
    if browser_cdp {
        notes.push(
            "Browser automation via `launch_chrome` + `browser_*` runs 100% in the background over CDP."
                .into(),
        );
    }
    CapabilitiesStatus {
        os: "windows".into(),
        backend: backend.as_str().into(),
        display_available: true,
        window_listing: true,
        screenshot: true,
        accessibility: true,
        raw_input: true,
        raw_input_driver: "win32_sendinput_uia_ffi".into(),
        browser_cdp,
        chrome_binary,
        active_cdp_port,
        notes,
    }
}

#[cfg(target_os = "windows")]
fn process_name_by_pid(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    unsafe {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 512];
        let mut sz = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut sz);
        let _ = CloseHandle(handle);
        if ok == 0 || sz == 0 {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..sz as usize]);
        Path::new(&full)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or(full)
    }
}

pub fn list_windows() -> Result<Vec<WindowInfo>> {
    #[cfg(target_os = "windows")]
    unsafe {
        ffi::ensure_dpi_aware();
        struct Ctx {
            fg: ffi::Hwnd,
            rows: Vec<WindowInfo>,
        }
        unsafe extern "system" fn enum_cb(hwnd: ffi::Hwnd, lparam: isize) -> ffi::Bool {
            if ffi::IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let mut title_buf = [0u16; 256];
            let len = ffi::GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32);
            if len <= 0 {
                return 1;
            }
            let title = String::from_utf16_lossy(&title_buf[..len as usize]);
            if title.trim().is_empty() {
                return 1;
            }
            let mut rect = ffi::Rect::default();
            if ffi::GetWindowRect(hwnd, &mut rect) == 0 {
                return 1;
            }
            let w = (rect.right - rect.left).max(0) as u32;
            let h = (rect.bottom - rect.top).max(0) as u32;
            if w <= 2 || h <= 2 {
                return 1;
            }
            let mut pid = 0u32;
            ffi::GetWindowThreadProcessId(hwnd, &mut pid);
            let app = process_name_by_pid(pid);
            let ctx = &mut *(lparam as *mut Ctx);
            ctx.rows.push(WindowInfo {
                handle: hwnd.to_string(),
                title,
                app,
                pid: (pid > 0).then_some(pid),
                x: rect.left,
                y: rect.top,
                width: w,
                height: h,
                active: hwnd == ctx.fg,
            });
            1
        }
        let mut ctx = Ctx {
            fg: ffi::GetForegroundWindow(),
            rows: Vec::new(),
        };
        let _ = ffi::EnumWindows(enum_cb, (&mut ctx as *mut Ctx) as isize);
        Ok(ctx.rows)
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(Vec::new())
    }
}

/// Return the current foreground HWND so callers can restore focus if a newly
/// launched GUI process attempts to steal keyboard focus.
pub fn current_foreground_hwnd() -> Option<isize> {
    #[cfg(target_os = "windows")]
    unsafe {
        let fg = ffi::GetForegroundWindow();
        (fg != 0).then_some(fg)
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Place a newly spawned window behind the user's active window without
/// activating it, and restore `prev_fg` if focus shifted during startup.
pub fn isolate_launched_window(prev_fg: Option<isize>, new_handle: Option<&str>) {
    #[cfg(target_os = "windows")]
    unsafe {
        if let Some(hwnd_str) = new_handle.and_then(is_pure_hwnd) {
            if let Ok(hwnd) = hwnd_str.parse::<isize>() {
                if hwnd != 0 && Some(hwnd) != prev_fg {
                    let _ = ffi::SetWindowPos(
                        hwnd,
                        ffi::HWND_BOTTOM,
                        0,
                        0,
                        0,
                        0,
                        ffi::SWP_NOMOVE | ffi::SWP_NOSIZE | ffi::SWP_NOACTIVATE,
                    );
                }
            }
        }
        if let Some(fg) = prev_fg.filter(|&h| h != 0) {
            if ffi::GetForegroundWindow() != fg {
                let _ = ffi::SetForegroundWindow(fg);
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (prev_fg, new_handle);
    }
}

/// Collect `root_pid` and all descendant PIDs on Windows using `ToolHelp` snapshot.
pub fn descendant_pids(root_pid: u32) -> Vec<u32> {
    #[cfg(target_os = "windows")]
    unsafe {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        };
        let mut set = vec![root_pid];
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return set;
        }
        let mut pairs = Vec::new();
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                pairs.push((entry.th32ProcessID, entry.th32ParentProcessID));
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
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
        set
    }
    #[cfg(not(target_os = "windows"))]
    {
        vec![root_pid]
    }
}

#[cfg(target_os = "windows")]
fn quote_win_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            out.push_str(&"\\".repeat(backslashes * 2 + 1));
            out.push('"');
            backslashes = 0;
        } else {
            if backslashes > 0 {
                out.push_str(&"\\".repeat(backslashes));
                backslashes = 0;
            }
            out.push(ch);
        }
    }
    if backslashes > 0 {
        out.push_str(&"\\".repeat(backslashes * 2));
    }
    out.push('"');
    out
}

/// Spawn a Windows GUI application with `STARTUPINFOW.wShowWindow = SW_SHOWNOACTIVATE`
/// so its window maps visibly for `PrintWindow`/UIA without stealing focus from the user.
#[cfg(target_os = "windows")]
pub fn spawn_no_activate(
    program: &str,
    args: &[String],
    stderr_file: Option<&Path>,
) -> std::io::Result<u32> {
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::Foundation::{
        CloseHandle, SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT,
    };
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, PROCESS_INFORMATION, STARTF_USESHOWWINDOW, STARTF_USESTDHANDLES,
        STARTUPINFOW,
    };

    let resolved = if Path::new(program).is_file() {
        Path::new(program).to_path_buf()
    } else {
        crate::platform::find_program(program).unwrap_or_else(|| Path::new(program).to_path_buf())
    };
    let prog_str = resolved.display().to_string();
    let mut cmd_line = quote_win_arg(&prog_str);
    for a in args {
        cmd_line.push(' ');
        cmd_line.push_str(&quote_win_arg(a));
    }
    let mut wide_cmd: Vec<u16> = cmd_line.encode_utf16().chain(std::iter::once(0)).collect();

    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    si.dwFlags = STARTF_USESHOWWINDOW;
    si.wShowWindow = ffi::SW_SHOWNOACTIVATE;

    let mut owned_err_handle: HANDLE = std::ptr::null_mut();
    let mut inherit_handles = 0i32;
    if let Some(err_path) = stderr_file {
        if let Ok(f) = std::fs::File::create(err_path) {
            let raw = f.into_raw_handle() as HANDLE;
            unsafe {
                let _ = SetHandleInformation(raw, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
            }
            si.dwFlags |= STARTF_USESTDHANDLES;
            si.hStdError = raw;
            owned_err_handle = raw;
            inherit_handles = 1;
        }
    }

    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        CreateProcessW(
            std::ptr::null(),
            wide_cmd.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            inherit_handles,
            0,
            std::ptr::null(),
            std::ptr::null(),
            &si,
            &mut pi,
        )
    };
    if !owned_err_handle.is_null() {
        unsafe {
            let _ = CloseHandle(owned_err_handle);
        }
    }
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let pid = pi.dwProcessId;
    unsafe {
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
    }
    Ok(pid)
}

fn is_pure_hwnd(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        if !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            if let Ok(val) = i64::from_str_radix(hex, 16) {
                return Some(val.to_string());
            }
        }
        return None;
    }
    if let Ok(val) = trimmed.parse::<i64>() {
        if val != 0 {
            return Some(val.to_string());
        }
    }
    None
}

fn resolve_hwnd_numeric(handle: Option<&str>) -> Option<String> {
    let h = handle.map(str::trim).filter(|s| !s.is_empty())?;
    if let Some(win) = find_matching_window(Some(h)) {
        if let Some(num) = is_pure_hwnd(&win.handle) {
            return Some(num);
        }
    }
    is_pure_hwnd(h)
}

pub fn focus_window(win: &WindowInfo) -> Result<()> {
    let numeric = is_pure_hwnd(&win.handle)
        .ok_or_else(|| Error::invalid(format!("`{}` has no usable Windows HWND", win.handle)))?;
    #[cfg(target_os = "windows")]
    unsafe {
        ffi::ensure_dpi_aware();
        let hwnd: ffi::Hwnd = numeric
            .parse::<isize>()
            .map_err(|_| Error::invalid(format!("invalid HWND `{numeric}`")))?;
        if ffi::IsIconic(hwnd) != 0 {
            let _ = ffi::ShowWindow(hwnd, ffi::SW_RESTORE);
        } else {
            let _ = ffi::ShowWindow(hwnd, ffi::SW_SHOW);
        }
        let _ = ffi::BringWindowToTop(hwnd);
        if ffi::SetForegroundWindow(hwnd) == 0 || ffi::GetForegroundWindow() != hwnd {
            let cur_tid = windows_sys::Win32::System::Threading::GetCurrentThreadId();
            let fg = ffi::GetForegroundWindow();
            let mut fg_pid = 0u32;
            let fg_tid = ffi::GetWindowThreadProcessId(fg, &mut fg_pid);
            if fg_tid != 0 && fg_tid != cur_tid {
                let _ = ffi::AttachThreadInput(cur_tid, fg_tid, 1);
                let _ = ffi::BringWindowToTop(hwnd);
                let _ = ffi::SetForegroundWindow(hwnd);
                let _ = ffi::AttachThreadInput(cur_tid, fg_tid, 0);
            } else {
                let _ = ffi::SetForegroundWindow(hwnd);
            }
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = numeric;
        Err(Error::invalid("Windows focus_window called on non-Windows"))
    }
}

pub fn inspect_tree(handle: Option<&str>) -> Result<Vec<UiElement>> {
    let target = resolve_hwnd_numeric(handle).unwrap_or_else(|| "0".to_string());
    let script = format!(
        r#"
Add-Type -AssemblyName UIAutomationClient,UIAutomationTypes
$root = if ("{target}" -ne "0") {{
    try {{ [System.Windows.Automation.AutomationElement]::FromHandle([IntPtr]::new([int64]"{target}")) }}
    catch {{ [System.Windows.Automation.AutomationElement]::RootElement }}
}} else {{ [System.Windows.Automation.AutomationElement]::RootElement }}
$cond = [System.Windows.Automation.Condition]::TrueCondition
$els = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $cond)
$out = @()
for ($i = 0; $i -lt [Math]::Min($els.Count, 140); $i++) {{
    $el = $els.Item($i)
    $r = $el.Current.BoundingRectangle
    if (-not [double]::IsInfinity($r.X) -and -not [double]::IsNaN($r.X) -and $r.Width -gt 0 -and $r.Height -gt 0) {{
        $rawName = "$($el.Current.Name)".Trim()
        $autoId = "$($el.Current.AutomationId)".Trim()
        $cls = "$($el.Current.ClassName)".Trim()
        $name = if ($rawName.Length -gt 0) {{ $rawName }} else {{ $autoId }}
        $role = "$($el.Current.ControlType.ProgrammaticName)".Replace("ControlType.", "")
        $acts = @()
        $ed = $false
        $val = $null
        try {{ $null = $el.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern); $acts += "Invoke" }} catch {{}}
        try {{ $null = $el.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern); $acts += "Toggle" }} catch {{}}
        try {{ $null = $el.GetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern); $acts += "Select" }} catch {{}}
        try {{
            $vp = $el.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern)
            $acts += "SetValue"
            $ed = -not $vp.Current.IsReadOnly
            $val = "$($vp.Current.Value)"
        }} catch {{}}
        if ($role -eq "Pane" -and $cls -match "(?i)\.EDIT\.|^Edit$|RichEdit") {{
            $role = "Edit"
            $ed = $true
            if ($acts -notcontains "SetValue") {{ $acts += "WM_SETTEXT" }}
        }} elseif ($role -eq "Pane" -and $cls -match "(?i)\.BUTTON\.|^Button$") {{
            $role = "Button"
            if ($acts -notcontains "Invoke") {{ $acts += "BM_CLICK" }}
        }}
        if ($name.Length -gt 0 -or $ed -or $acts.Count -gt 0) {{
            $out += [PSCustomObject]@{{
                role = $role
                name = $name
                x = [int]$r.X
                y = [int]$r.Y
                width = [int]$r.Width
                height = [int]$r.Height
                actions = $acts
                editable = $ed
                value = $val
            }}
        }}
    }}
}}
$out | ConvertTo-Json -Depth 5 -Compress
"#
    );
    let raw = run_cmd("powershell", &["-NoProfile", "-Command", &script])?;
    let val: Value = serde_json::from_str(raw.trim()).unwrap_or_else(|_| serde_json::json!([]));
    let arr = if val.is_array() {
        val.as_array().cloned().unwrap_or_default()
    } else if val.is_object() {
        vec![val]
    } else {
        Vec::new()
    };
    Ok(arr
        .into_iter()
        .map(|v| UiElement {
            role: v["role"].as_str().unwrap_or("").to_string(),
            name: v["name"].as_str().unwrap_or("").to_string(),
            x: v["x"].as_i64().unwrap_or(0) as i32,
            y: v["y"].as_i64().unwrap_or(0) as i32,
            width: v["width"].as_u64().unwrap_or(0) as u32,
            height: v["height"].as_u64().unwrap_or(0) as u32,
            actions: match &v["actions"] {
                Value::Array(a) => a
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
                Value::String(s) if !s.is_empty() => vec![s.clone()],
                _ => Vec::new(),
            },
            editable: v["editable"].as_bool().unwrap_or(false),
            value: v["value"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        })
        .collect())
}

pub fn a11y_click(handle: &str, target_element: &str) -> Result<A11yActionResult> {
    let Some(hwnd) = resolve_hwnd_numeric(Some(handle)) else {
        return Ok(A11yActionResult::FallbackNeeded {
            element: None,
            reason: format!("no HWND resolved for `{handle}`"),
        });
    };
    let wanted = target_element.replace('\'', "''");
    let script = format!(
        r#"
Add-Type -AssemblyName UIAutomationClient,UIAutomationTypes
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class RuneWinBtn {{
    [DllImport("user32.dll")] public static extern IntPtr SendMessage(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);
}}
"@
$root = [System.Windows.Automation.AutomationElement]::FromHandle([IntPtr]::new([int64]"{hwnd}"))
$els = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
$q = '{wanted}'.Trim().ToLower()
$found = $null
for ($i = 0; $i -lt [Math]::Min($els.Count, 250); $i++) {{
    $el = $els.Item($i)
    $n = "$($el.Current.Name)".Trim()
    $aid = "$($el.Current.AutomationId)".Trim()
    if ($n.ToLower() -eq $q -or $aid.ToLower() -eq $q) {{ $found = $el; break }}
    if (-not $found -and (($n.Length -gt 0 -and $n.ToLower().Contains($q)) -or ($aid.Length -gt 0 -and $aid.ToLower().Contains($q)))) {{ $found = $el }}
}}
if (-not $found) {{
    @{{ status = "not_found" }} | ConvertTo-Json -Depth 5 -Compress
    exit 0
}}
$r = $found.Current.BoundingRectangle
$rx = if ([double]::IsInfinity($r.X) -or [double]::IsNaN($r.X)) {{ 0 }} else {{ [int]$r.X }}
$ry = if ([double]::IsInfinity($r.Y) -or [double]::IsNaN($r.Y)) {{ 0 }} else {{ [int]$r.Y }}
$rw = if ([double]::IsInfinity($r.Width) -or [double]::IsNaN($r.Width)) {{ 0 }} else {{ [int][Math]::Max(0, $r.Width) }}
$rh = if ([double]::IsInfinity($r.Height) -or [double]::IsNaN($r.Height)) {{ 0 }} else {{ [int][Math]::Max(0, $r.Height) }}
$label = if ("$($found.Current.Name)".Trim().Length -gt 0) {{ "$($found.Current.Name)".Trim() }} else {{ "$($found.Current.AutomationId)".Trim() }}
$elObj = @{{
    role = "$($found.Current.ControlType.ProgrammaticName)".Replace("ControlType.", "")
    name = $label
    x = $rx
    y = $ry
    width = $rw
    height = $rh
    editable = $false
}}
try {{
    $ip = $found.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern)
    $ip.Invoke()
    @{{ status = "confirmed"; action = "InvokePattern.Invoke"; element = $elObj }} | ConvertTo-Json -Depth 5 -Compress
    exit 0
}} catch {{}}
try {{
    $tp = $found.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)
    $tp.Toggle()
    @{{ status = "confirmed"; action = "TogglePattern.Toggle"; element = $elObj }} | ConvertTo-Json -Depth 5 -Compress
    exit 0
}} catch {{}}
try {{
    $sp = $found.GetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern)
    $sp.Select()
    @{{ status = "confirmed"; action = "SelectionItemPattern.Select"; element = $elObj }} | ConvertTo-Json -Depth 5 -Compress
    exit 0
}} catch {{}}
$bh = [IntPtr]::new([int64]$found.Current.NativeWindowHandle)
$cls = "$($found.Current.ClassName)"
if ($bh -ne [IntPtr]::Zero -and $cls -match "(?i)\.BUTTON\.|^Button$") {{
    [void][RuneWinBtn]::SendMessage($bh, 0x00F5, [IntPtr]::Zero, [IntPtr]::Zero)
    @{{ status = "confirmed"; action = "Win32.BM_CLICK"; element = $elObj }} | ConvertTo-Json -Depth 5 -Compress
    exit 0
}}
@{{ status = "fallback"; reason = "element does not expose Invoke/Toggle/Select UIA pattern"; element = $elObj }} | ConvertTo-Json -Depth 5 -Compress
"#
    );
    let raw = run_cmd("powershell", &["-NoProfile", "-Command", &script])?;
    let val: Value = serde_json::from_str(raw.trim()).unwrap_or_default();
    match val["status"].as_str().unwrap_or("") {
        "confirmed" => {
            let element: UiElement = serde_json::from_value(val["element"].clone())
                .map_err(|e| Error::tool(format!("invalid UIA element payload: {e}")))?;
            let action = val["action"].as_str().unwrap_or("Invoke").to_string();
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
                .unwrap_or("UIA pattern unavailable")
                .to_string();
            Ok(A11yActionResult::FallbackNeeded { element, reason })
        }
        _ => Ok(A11yActionResult::FallbackNeeded {
            element: None,
            reason: format!("element `{target_element}` not found in Windows UIA tree"),
        }),
    }
}

pub fn a11y_set_text(handle: &str, target_element: &str, text: &str) -> Result<A11yActionResult> {
    let Some(hwnd) = resolve_hwnd_numeric(Some(handle)) else {
        return Ok(A11yActionResult::FallbackNeeded {
            element: None,
            reason: format!("no HWND resolved for `{handle}`"),
        });
    };
    let wanted = target_element.replace('\'', "''");
    let escaped_text = text.replace('\'', "''");
    let script = format!(
        r#"
Add-Type -AssemblyName UIAutomationClient,UIAutomationTypes
Add-Type @"
using System;
using System.Runtime.InteropServices;
using System.Text;
public class RuneWinText {{
    [DllImport("user32.dll", CharSet=CharSet.Unicode)]
    public static extern IntPtr SendMessage(IntPtr hWnd, uint Msg, IntPtr wParam, string lParam);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)]
    public static extern int GetWindowText(IntPtr hWnd, StringBuilder lpString, int nMaxCount);
}}
"@
$root = [System.Windows.Automation.AutomationElement]::FromHandle([IntPtr]::new([int64]"{hwnd}"))
$els = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
$q = '{wanted}'.Trim().ToLower()
$found = $null
$vp = $null
$firstEdit = $null
for ($i = 0; $i -lt [Math]::Min($els.Count, 250); $i++) {{
    $el = $els.Item($i)
    $p = $null
    try {{ $p = $el.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern) }} catch {{ $p = $null }}
    $n = "$($el.Current.Name)".Trim().ToLower()
    $aid = "$($el.Current.AutomationId)".Trim().ToLower()
    $role = "$($el.Current.ControlType.ProgrammaticName)".Replace("ControlType.", "").ToLower()
    $cls = "$($el.Current.ClassName)"
    $isWin32Edit = ($role -eq "edit" -or $cls -match "(?i)\.EDIT\.|^Edit$|RichEdit")
    if ($isWin32Edit -and $firstEdit -eq $null) {{ $firstEdit = $el }}
    $isHit = ($q.Length -eq 0 -or $n -eq $q -or $aid -eq $q -or $n.Contains($q) -or $aid.Contains($q) -or ($isWin32Edit -and ($q -eq "edit" -or $q -eq "textbox" -or $q -eq "entry")))
    if ($isHit) {{
        if ($p -ne $null -and (-not $p.Current.IsReadOnly)) {{
            $found = $el
            $vp = $p
            if ($n -eq $q -or $aid -eq $q) {{ break }}
        }} elseif ($isWin32Edit -and $found -eq $null) {{
            $found = $el
        }}
    }}
}}
if (-not $found -and $firstEdit -ne $null) {{
    $found = $firstEdit
}}
if (-not $found) {{
    @{{ status = "not_found" }} | ConvertTo-Json -Depth 5 -Compress
    exit 0
}}
$actionUsed = "ValuePattern.SetValue"
if ($vp -ne $null) {{
    $vp.SetValue('{escaped_text}')
    $rb = "$($vp.Current.Value)"
}} else {{
    $eh = [IntPtr]::new([int64]$found.Current.NativeWindowHandle)
    if ($eh -eq [IntPtr]::Zero) {{
        @{{ status = "not_found" }} | ConvertTo-Json -Depth 5 -Compress
        exit 0
    }}
    [void][RuneWinText]::SendMessage($eh, 0x000C, [IntPtr]::Zero, '{escaped_text}')
    $sb = New-Object System.Text.StringBuilder 512
    [void][RuneWinText]::GetWindowText($eh, $sb, 512)
    $actionUsed = "Win32.WM_SETTEXT"
    $rb = $sb.ToString()
}}
$r = $found.Current.BoundingRectangle
$rx = if ([double]::IsInfinity($r.X) -or [double]::IsNaN($r.X)) {{ 0 }} else {{ [int]$r.X }}
$ry = if ([double]::IsInfinity($r.Y) -or [double]::IsNaN($r.Y)) {{ 0 }} else {{ [int]$r.Y }}
$rw = if ([double]::IsInfinity($r.Width) -or [double]::IsNaN($r.Width)) {{ 0 }} else {{ [int][Math]::Max(0, $r.Width) }}
$rh = if ([double]::IsInfinity($r.Height) -or [double]::IsNaN($r.Height)) {{ 0 }} else {{ [int][Math]::Max(0, $r.Height) }}
$label = if ("$($found.Current.Name)".Trim().Length -gt 0) {{ "$($found.Current.Name)".Trim() }} else {{ "$($found.Current.AutomationId)".Trim() }}
$elObj = @{{
    role = "$($found.Current.ControlType.ProgrammaticName)".Replace("ControlType.", "")
    name = $label
    x = $rx
    y = $ry
    width = $rw
    height = $rh
    editable = $true
    value = $rb
}}
@{{ status = "confirmed"; action = $actionUsed; verified = ($rb -eq '{escaped_text}'); element = $elObj }} | ConvertTo-Json -Depth 5 -Compress
"#
    );
    let raw = run_cmd("powershell", &["-NoProfile", "-Command", &script])?;
    let val: Value = serde_json::from_str(raw.trim()).unwrap_or_default();
    match val["status"].as_str().unwrap_or("") {
        "confirmed" => {
            let mut element: UiElement = serde_json::from_value(val["element"].clone())
                .map_err(|e| Error::tool(format!("invalid UIA element payload: {e}")))?;
            let action = val["action"]
                .as_str()
                .unwrap_or("ValuePattern.SetValue")
                .to_string();
            element.actions = vec![action.clone()];
            let verified = val["verified"].as_bool().unwrap_or(false);
            Ok(A11yActionResult::Confirmed {
                element,
                action,
                verified,
            })
        }
        _ => Ok(A11yActionResult::FallbackNeeded {
            element: None,
            reason: format!("editable ValuePattern element `{target_element}` not found"),
        }),
    }
}

pub fn capture_png(
    win: Option<&WindowInfo>,
    out_path: &Path,
) -> Result<((u32, u32), bool, &'static str)> {
    #[cfg(target_os = "windows")]
    unsafe {
        ffi::ensure_dpi_aware();
        let screen_dc = ffi::GetDC(0);
        if screen_dc == 0 {
            return Err(Error::tool("Win32 GetDC(0) failed"));
        }
        let mem_dc = ffi::CreateCompatibleDC(screen_dc);
        if mem_dc == 0 {
            ffi::ReleaseDC(0, screen_dc);
            return Err(Error::tool("Win32 CreateCompatibleDC failed"));
        }

        let (src_x, src_y, width, height, target_hwnd) = if let Some(w) = win {
            let hwnd = is_pure_hwnd(&w.handle)
                .and_then(|s| s.parse::<isize>().ok())
                .unwrap_or(0);
            (w.x, w.y, w.width.max(1), w.height.max(1), hwnd)
        } else {
            let vx = ffi::GetSystemMetrics(ffi::SM_XVIRTUALSCREEN);
            let vy = ffi::GetSystemMetrics(ffi::SM_YVIRTUALSCREEN);
            let vw = ffi::GetSystemMetrics(ffi::SM_CXVIRTUALSCREEN).max(1) as u32;
            let vh = ffi::GetSystemMetrics(ffi::SM_CYVIRTUALSCREEN).max(1) as u32;
            (vx, vy, vw, vh, 0)
        };

        let mut bmi = ffi::BitmapInfo::default();
        bmi.bmi_header.bi_size = std::mem::size_of::<ffi::BitmapInfoHeader>() as u32;
        bmi.bmi_header.bi_width = width as i32;
        bmi.bmi_header.bi_height = -(height as i32); // top-down DIB
        bmi.bmi_header.bi_planes = 1;
        bmi.bmi_header.bi_bit_count = 32;
        bmi.bmi_header.bi_compression = 0; // BI_RGB

        let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let dib = ffi::CreateDIBSection(screen_dc, &bmi, ffi::DIB_RGB_COLORS, &mut bits_ptr, 0, 0);
        if dib == 0 || bits_ptr.is_null() {
            let _ = ffi::DeleteDC(mem_dc);
            ffi::ReleaseDC(0, screen_dc);
            return Err(Error::tool("Win32 CreateDIBSection failed"));
        }
        let old_obj = ffi::SelectObject(mem_dc, dib);
        let byte_len = (width as usize) * (height as usize) * 4;
        let slice = std::slice::from_raw_parts(bits_ptr as *const u8, byte_len);

        let mut delivery = if win.is_some() {
            "win32_screen_copy"
        } else {
            "win32_desktop"
        };

        let mut captured_via_print = false;
        if target_hwnd != 0 {
            let mut pw_ok = ffi::PrintWindow(target_hwnd, mem_dc, 2) != 0;
            if !pw_ok {
                pw_ok = ffi::PrintWindow(target_hwnd, mem_dc, 0) != 0;
            }
            if pw_ok {
                // Verify PrintWindow rendered non-black content
                let non_black = slice
                    .chunks_exact(4)
                    .step_by(17)
                    .any(|px| px[0] != 0 || px[1] != 0 || px[2] != 0);
                if non_black {
                    captured_via_print = true;
                    delivery = "win32_print_window";
                }
            }
        }
        if !captured_via_print {
            let ok = ffi::BitBlt(
                mem_dc,
                0,
                0,
                width as i32,
                height as i32,
                screen_dc,
                src_x,
                src_y,
                ffi::SRCCOPY | ffi::CAPTUREBLT,
            );
            if ok == 0 {
                let _ = ffi::SelectObject(mem_dc, old_obj);
                let _ = ffi::DeleteObject(dib);
                let _ = ffi::DeleteDC(mem_dc);
                ffi::ReleaseDC(0, screen_dc);
                return Err(Error::tool("Win32 BitBlt screen capture failed"));
            }
        }

        let write_res = super::png_ops::write_bgra_png(out_path, width, height, slice);
        let _ = ffi::SelectObject(mem_dc, old_obj);
        let _ = ffi::DeleteObject(dib);
        let _ = ffi::DeleteDC(mem_dc);
        ffi::ReleaseDC(0, screen_dc);
        write_res?;

        let dims = png_dimensions(out_path).unwrap_or((width, height));
        Ok((dims, false, delivery))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (win, out_path);
        Err(Error::invalid("Windows capture_png called on non-Windows"))
    }
}

#[cfg(target_os = "windows")]
fn send_mouse_flag(dw_flags: u32, mouse_data: u32) {
    unsafe {
        let inp = ffi::Input {
            r#type: ffi::INPUT_MOUSE,
            u: ffi::InputUnion {
                mi: ffi::MouseInput {
                    dx: 0,
                    dy: 0,
                    mouse_data,
                    dw_flags,
                    time: 0,
                    dw_extra_info: 0,
                },
            },
        };
        let _ = ffi::SendInput(1, &inp, std::mem::size_of::<ffi::Input>() as i32);
    }
}

#[cfg(target_os = "windows")]
fn send_vk(vk: u16, key_up: bool) {
    unsafe {
        let inp = ffi::Input {
            r#type: ffi::INPUT_KEYBOARD,
            u: ffi::InputUnion {
                ki: ffi::KeybdInput {
                    w_vk: vk,
                    w_scan: 0,
                    dw_flags: if key_up { ffi::KEYEVENTF_KEYUP } else { 0 },
                    time: 0,
                    dw_extra_info: 0,
                },
            },
        };
        let _ = ffi::SendInput(1, &inp, std::mem::size_of::<ffi::Input>() as i32);
    }
}

#[cfg(target_os = "windows")]
fn send_unicode_unit(unit: u16, key_up: bool) {
    unsafe {
        let flags = ffi::KEYEVENTF_UNICODE | if key_up { ffi::KEYEVENTF_KEYUP } else { 0 };
        let inp = ffi::Input {
            r#type: ffi::INPUT_KEYBOARD,
            u: ffi::InputUnion {
                ki: ffi::KeybdInput {
                    w_vk: 0,
                    w_scan: unit,
                    dw_flags: flags,
                    time: 0,
                    dw_extra_info: 0,
                },
            },
        };
        let _ = ffi::SendInput(1, &inp, std::mem::size_of::<ffi::Input>() as i32);
    }
}

pub fn pointer_move(from: (i32, i32), to: (i32, i32), humanize: bool) -> Result<()> {
    let points = if humanize {
        bezier_path(from, to, MOVE_STEPS)
    } else {
        vec![to]
    };
    #[cfg(target_os = "windows")]
    unsafe {
        ffi::ensure_dpi_aware();
        for (x, y) in points {
            let _ = ffi::SetCursorPos(x, y);
            if humanize {
                std::thread::sleep(Duration::from_millis(MOVE_SLEEP_MS));
            }
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = points;
        Err(Error::invalid("Windows pointer_move called on non-Windows"))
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
    #[cfg(target_os = "windows")]
    {
        let (down, up) = match button {
            "right" => (ffi::MOUSEEVENTF_RIGHTDOWN, ffi::MOUSEEVENTF_RIGHTUP),
            "middle" => (ffi::MOUSEEVENTF_MIDDLEDOWN, ffi::MOUSEEVENTF_MIDDLEUP),
            _ => (ffi::MOUSEEVENTF_LEFTDOWN, ffi::MOUSEEVENTF_LEFTUP),
        };
        let clicks = if double_click { 2 } else { 1 };
        for i in 0..clicks {
            send_mouse_flag(down, 0);
            std::thread::sleep(Duration::from_millis(20));
            send_mouse_flag(up, 0);
            if i + 1 < clicks {
                std::thread::sleep(Duration::from_millis(40));
            }
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (button, double_click);
        Err(Error::invalid(
            "Windows pointer_click called on non-Windows",
        ))
    }
}

pub fn pointer_drag(from: (i32, i32), to: (i32, i32), button: &str, humanize: bool) -> Result<()> {
    let points = bezier_path(from, to, if humanize { 10 } else { 4 });
    #[cfg(target_os = "windows")]
    unsafe {
        ffi::ensure_dpi_aware();
        let (down, up) = match button {
            "right" => (ffi::MOUSEEVENTF_RIGHTDOWN, ffi::MOUSEEVENTF_RIGHTUP),
            "middle" => (ffi::MOUSEEVENTF_MIDDLEDOWN, ffi::MOUSEEVENTF_MIDDLEUP),
            _ => (ffi::MOUSEEVENTF_LEFTDOWN, ffi::MOUSEEVENTF_LEFTUP),
        };
        let _ = ffi::SetCursorPos(from.0, from.1);
        send_mouse_flag(down, 0);
        for &(px, py) in points.iter().skip(1) {
            std::thread::sleep(Duration::from_millis(15));
            let _ = ffi::SetCursorPos(px, py);
        }
        std::thread::sleep(Duration::from_millis(15));
        send_mouse_flag(up, 0);
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (points, button);
        Err(Error::invalid("Windows pointer_drag called on non-Windows"))
    }
}

pub fn pointer_scroll(delta: i32) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        let wheel_amount = delta.saturating_neg().saturating_mul(120);
        let wheel_amount = if wheel_amount == 0 {
            -120
        } else {
            wheel_amount
        };
        send_mouse_flag(ffi::MOUSEEVENTF_WHEEL, wheel_amount as u32);
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = delta;
        Err(Error::invalid(
            "Windows pointer_scroll called on non-Windows",
        ))
    }
}

pub fn type_text(text: &str) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        for ch in text.chars() {
            match ch {
                '\n' => {
                    send_vk(0x0D, false);
                    send_vk(0x0D, true);
                }
                '\r' => {}
                '\t' => {
                    send_vk(0x09, false);
                    send_vk(0x09, true);
                }
                other => {
                    let mut units = [0u16; 2];
                    for &u in other.encode_utf16(&mut units).iter() {
                        send_unicode_unit(u, false);
                        send_unicode_unit(u, true);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = text;
        Err(Error::invalid("Windows type_text called on non-Windows"))
    }
}

pub fn windows_vk_code(key: &str) -> Option<u16> {
    if key.chars().count() == 1 {
        let ch = key.chars().next()?;
        if ch.is_ascii_alphabetic() {
            return Some(ch.to_ascii_uppercase() as u16);
        }
        if ch.is_ascii_digit() {
            return Some(ch as u16);
        }
        return Some(match ch {
            ';' | ':' => 0xBA,
            '=' | '+' => 0xBB,
            ',' | '<' => 0xBC,
            '-' | '_' => 0xBD,
            '.' | '>' => 0xBE,
            '/' | '?' => 0xBF,
            '`' | '~' => 0xC0,
            '[' | '{' => 0xDB,
            '\\' | '|' => 0xDC,
            ']' | '}' => 0xDD,
            '\'' | '"' => 0xDE,
            ' ' => 0x20,
            _ => return None,
        });
    }
    Some(match key {
        "backspace" => 0x08,
        "tab" => 0x09,
        "return" => 0x0D,
        "escape" => 0x1B,
        "space" => 0x20,
        "pageup" => 0x21,
        "pagedown" => 0x22,
        "end" => 0x23,
        "home" => 0x24,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "insert" => 0x2D,
        "delete" => 0x2E,
        "f1" => 0x70,
        "f2" => 0x71,
        "f3" => 0x72,
        "f4" => 0x73,
        "f5" => 0x74,
        "f6" => 0x75,
        "f7" => 0x76,
        "f8" => 0x77,
        "f9" => 0x78,
        "f10" => 0x79,
        "f11" => 0x7A,
        "f12" => 0x7B,
        _ => return None,
    })
}

pub fn key_press(chord: &KeyChord) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        let mut mods = Vec::new();
        if chord.ctrl {
            mods.push(0x11u16); // VK_CONTROL
        }
        if chord.alt {
            mods.push(0x12u16); // VK_MENU
        }
        if chord.shift {
            mods.push(0x10u16); // VK_SHIFT
        }
        if chord.meta {
            mods.push(0x5Bu16); // VK_LWIN
        }
        if let Some(vk) = windows_vk_code(&chord.key) {
            for &m in &mods {
                send_vk(m, false);
            }
            send_vk(vk, false);
            std::thread::sleep(Duration::from_millis(12));
            send_vk(vk, true);
            for &m in mods.iter().rev() {
                send_vk(m, true);
            }
            return Ok(());
        }
        let keys = chord.sendkeys().replace('\'', "''");
        let script = format!(
            "Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.SendKeys]::SendWait('{keys}')"
        );
        run_cmd("powershell", &["-NoProfile", "-Command", &script])?;
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = chord;
        Err(Error::invalid("Windows key_press called on non-Windows"))
    }
}
