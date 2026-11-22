//! Windows desktop automation backend (Win32 + UI Automation `InvokePattern` /
//! `ValuePattern` background actions + `PrintWindow` background capture +
//! DPI-aware foreground input).

use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use super::{
    bezier_path, escape_sendkeys, find_matching_window, png_dimensions, run_cmd, A11yActionResult,
    CapabilitiesStatus, DisplayBackend, KeyChord, UiElement, WindowInfo, MOVE_SLEEP_MS, MOVE_STEPS,
};
use crate::error::{Error, Result};

pub fn status(
    backend: DisplayBackend,
    chrome_binary: Option<String>,
    active_cdp_port: Option<u16>,
) -> CapabilitiesStatus {
    let browser_cdp = chrome_binary.is_some();
    let mut notes = vec![
        "Windows UI Automation (InvokePattern / ValuePattern) and PrintWindow run in the background without moving your cursor when the target control supports them."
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
        raw_input_driver: "win32_user32_uia".into(),
        browser_cdp,
        chrome_binary,
        active_cdp_port,
        notes,
    }
}

pub fn list_windows() -> Result<Vec<WindowInfo>> {
    let script = r#"
Add-Type @"
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;
public class RuneWinRow {
    public string handle;
    public string title;
    public string app;
    public uint pid;
    public int x;
    public int y;
    public int width;
    public int height;
    public bool active;
}
public class RuneWin {
    public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr value);
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc lpEnumFunc, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr hWnd, StringBuilder text, int count);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT rect);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
    public static List<RuneWinRow> List() {
        try { SetProcessDpiAwarenessContext(new IntPtr(-4)); } catch { try { SetProcessDPIAware(); } catch {} }
        IntPtr fg = GetForegroundWindow();
        var rows = new List<RuneWinRow>();
        EnumWindows((h, lp) => {
            if (!IsWindowVisible(h)) return true;
            var sb = new StringBuilder(256);
            GetWindowText(h, sb, 256);
            string title = sb.ToString();
            if (string.IsNullOrEmpty(title)) return true;
            RECT r;
            if (!GetWindowRect(h, out r)) return true;
            int w = Math.Max(0, r.Right - r.Left);
            int ht = Math.Max(0, r.Bottom - r.Top);
            if (w <= 2 || ht <= 2) return true;
            uint pid = 0;
            GetWindowThreadProcessId(h, out pid);
            string pname = "";
            try { pname = Process.GetProcessById((int)pid).ProcessName; } catch {}
            rows.Add(new RuneWinRow {
                handle = h.ToInt64().ToString(),
                title = title,
                app = pname,
                pid = pid,
                x = r.Left,
                y = r.Top,
                width = w,
                height = ht,
                active = (h == fg)
            });
            return true;
        }, IntPtr.Zero);
        return rows;
    }
}
"@
[RuneWin]::List() | ConvertTo-Json -Compress
"#;
    let raw = run_cmd("powershell", &["-NoProfile", "-Command", script])?;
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
        .map(|v| WindowInfo {
            handle: v["handle"].as_str().unwrap_or("").to_string(),
            title: v["title"].as_str().unwrap_or("").to_string(),
            app: v["app"].as_str().unwrap_or("").to_string(),
            pid: v["pid"].as_u64().map(|p| p as u32).filter(|&p| p > 0),
            x: v["x"].as_i64().unwrap_or(0) as i32,
            y: v["y"].as_i64().unwrap_or(0) as i32,
            width: v["width"].as_u64().unwrap_or(0) as u32,
            height: v["height"].as_u64().unwrap_or(0) as u32,
            active: v["active"].as_bool().unwrap_or(false),
        })
        .collect())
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
    let numeric: String = win
        .handle
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    if numeric.is_empty() {
        return Err(Error::invalid(format!(
            "`{}` has no usable Windows HWND",
            win.handle
        )));
    }
    let script = format!(
        r#"
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class RuneFocus {{
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr value);
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int cmd);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid);
    [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
    [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint idAttach, uint idAttachTo, bool fAttach);
    [DllImport("user32.dll")] public static extern void keybd_event(byte bVk, byte bScan, uint dwFlags, UIntPtr dwExtraInfo);
}}
"@
try {{ [void][RuneFocus]::SetProcessDpiAwarenessContext([IntPtr]::new(-4)) }} catch {{ [void][RuneFocus]::SetProcessDPIAware() }}
$h = [IntPtr]::new([int64]"{numeric}")
if ([RuneFocus]::IsIconic($h)) {{
    [void][RuneFocus]::ShowWindow($h, 9)
}} else {{
    [void][RuneFocus]::ShowWindow($h, 5)
}}
[void][RuneFocus]::BringWindowToTop($h)
$ok = [RuneFocus]::SetForegroundWindow($h)
if (-not $ok -or ([RuneFocus]::GetForegroundWindow() -ne $h)) {{
    # Bypass Windows foreground lock via ALT dummy key + AttachThreadInput
    [RuneFocus]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero)
    [RuneFocus]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
    $fg = [RuneFocus]::GetForegroundWindow()
    [uint32]$fgPid = 0
    $fgTid = [RuneFocus]::GetWindowThreadProcessId($fg, [ref]$fgPid)
    $curTid = [RuneFocus]::GetCurrentThreadId()
    if ($fgTid -ne 0 -and $fgTid -ne $curTid) {{
        [void][RuneFocus]::AttachThreadInput($curTid, $fgTid, $true)
        [void][RuneFocus]::BringWindowToTop($h)
        [void][RuneFocus]::SetForegroundWindow($h)
        [void][RuneFocus]::AttachThreadInput($curTid, $fgTid, $false)
    }} else {{
        [void][RuneFocus]::SetForegroundWindow($h)
    }}
}}
if ([RuneFocus]::GetForegroundWindow() -eq $h) {{ "focused" }} else {{ "raised" }}
"#
    );
    let _ = run_cmd("powershell", &["-NoProfile", "-Command", &script])?;
    Ok(())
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
    # WinForms TextBox without UIA bridge exposes only numeric HWND as AutomationId;
    # if a single Win32 Edit control exists in the target window, select it.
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
    let out_str = out_path
        .to_str()
        .ok_or_else(|| Error::invalid("screenshot path must be UTF-8"))?;
    let escaped_out = out_str.replace('\'', "''");

    if let Some(w) = win {
        let hwnd: String = w
            .handle
            .chars()
            .filter(|c| c.is_ascii_digit() || *c == '-')
            .collect();
        let width = w.width.max(1);
        let height = w.height.max(1);
        let x = w.x;
        let y = w.y;
        let script = format!(
            r#"
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class RuneCap {{
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr value);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr hWnd, IntPtr hdcBlt, uint nFlags);
}}
"@
try {{ [void][RuneCap]::SetProcessDpiAwarenessContext([IntPtr]::new(-4)) }} catch {{}}
$bmp = New-Object System.Drawing.Bitmap({width}, {height})
$g = [System.Drawing.Graphics]::FromImage($bmp)
$mode = "win32_screen_copy"
if ("{hwnd}" -ne "") {{
    $h = [IntPtr]::new([int64]"{hwnd}")
    $hdc = $g.GetHdc()
    $pw = [RuneCap]::PrintWindow($h, $hdc, 2)
    if (-not $pw) {{ $pw = [RuneCap]::PrintWindow($h, $hdc, 0) }}
    $g.ReleaseHdc($hdc)
    if ($pw) {{
        $nonBlack = $false
        $stepX = [Math]::Max(1, [int]($bmp.Width / 8))
        $stepY = [Math]::Max(1, [int]($bmp.Height / 8))
        for ($sy = $stepY; $sy -lt $bmp.Height -and -not $nonBlack; $sy += $stepY) {{
            for ($sx = $stepX; $sx -lt $bmp.Width -and -not $nonBlack; $sx += $stepX) {{
                $px = $bmp.GetPixel($sx, $sy)
                if ($px.R -ne 0 -or $px.G -ne 0 -or $px.B -ne 0) {{ $nonBlack = $true }}
            }}
        }}
        if ($nonBlack) {{ $mode = "win32_print_window" }}
    }}
}}
if ($mode -ne "win32_print_window") {{
    $g.CopyFromScreen({x}, {y}, 0, 0, $bmp.Size)
}}
$g.Dispose()
$bmp.Save('{escaped_out}', [System.Drawing.Imaging.ImageFormat]::Png)
$bmp.Dispose()
$mode
"#
        );
        let mode = run_cmd("powershell", &["-NoProfile", "-Command", &script])?;
        let dims = png_dimensions(out_path).unwrap_or((width, height));
        let delivery = if mode.trim().contains("win32_print_window") {
            "win32_print_window"
        } else {
            "win32_screen_copy"
        };
        return Ok((dims, false, delivery));
    }

    let script = format!(
        r#"
Add-Type -AssemblyName System.Drawing,System.Windows.Forms
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class RuneDpi {{
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr value);
}}
"@
try {{ [void][RuneDpi]::SetProcessDpiAwarenessContext([IntPtr]::new(-4)) }} catch {{}}
$b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
$w = [Math]::Max(1, $b.Width)
$h = [Math]::Max(1, $b.Height)
$bmp = New-Object System.Drawing.Bitmap($w, $h)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($b.X, $b.Y, 0, 0, $bmp.Size)
$g.Dispose()
$bmp.Save('{escaped_out}', [System.Drawing.Imaging.ImageFormat]::Png)
$bmp.Dispose()
"#
    );
    run_cmd("powershell", &["-NoProfile", "-Command", &script])?;
    let dims = png_dimensions(out_path)
        .ok_or_else(|| Error::tool("Windows desktop screenshot PNG dimensions unreadable"))?;
    Ok((dims, false, "win32_desktop"))
}

pub fn pointer_move(from: (i32, i32), to: (i32, i32), humanize: bool) -> Result<()> {
    let points = if humanize {
        bezier_path(from, to, MOVE_STEPS)
    } else {
        vec![to]
    };
    let mut cmds = String::from(
        "Add-Type -AssemblyName System.Windows.Forms\n\
         Add-Type -MemberDefinition '[DllImport(\"user32.dll\")] public static extern bool SetProcessDpiAwarenessContext(IntPtr v);' -Name D -Namespace W\n\
         try { [void][W.D]::SetProcessDpiAwarenessContext([IntPtr]::new(-4)) } catch {}\n",
    );
    for (x, y) in &points {
        cmds.push_str(&format!(
            "[System.Windows.Forms.Cursor]::Position = New-Object System.Drawing.Point({x}, {y})\n"
        ));
        if humanize {
            cmds.push_str(&format!("Start-Sleep -Milliseconds {MOVE_SLEEP_MS}\n"));
        }
    }
    run_cmd("powershell", &["-NoProfile", "-Command", &cmds])?;
    Ok(())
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
    let clicks = if double_click { 2 } else { 1 };
    let (down, up) = match button {
        "right" => ("0x0008", "0x0010"),
        "middle" => ("0x0020", "0x0040"),
        _ => ("0x0002", "0x0004"),
    };
    let script = format!(
        r#"
Add-Type -MemberDefinition '[DllImport("user32.dll")] public static extern void mouse_event(int flags, int dx, int dy, int cButtons, int info);' -Name U -Namespace W
for ($i=0; $i -lt {clicks}; $i++) {{ [W.U]::mouse_event({down}, 0, 0, 0, 0); Start-Sleep -Milliseconds 20; [W.U]::mouse_event({up}, 0, 0, 0, 0); if ($i + 1 -lt {clicks}) {{ Start-Sleep -Milliseconds 40 }} }}
"#
    );
    run_cmd("powershell", &["-NoProfile", "-Command", &script])?;
    Ok(())
}

pub fn pointer_drag(from: (i32, i32), to: (i32, i32), button: &str, humanize: bool) -> Result<()> {
    let points = bezier_path(from, to, if humanize { 10 } else { 4 });
    let (down, up) = match button {
        "right" => ("0x0008", "0x0010"),
        "middle" => ("0x0020", "0x0040"),
        _ => ("0x0002", "0x0004"),
    };
    let mut script = String::from(
        "Add-Type -AssemblyName System.Windows.Forms\n\
         Add-Type -MemberDefinition '[DllImport(\"user32.dll\")] public static extern void mouse_event(int flags, int dx, int dy, int cButtons, int info); [DllImport(\"user32.dll\")] public static extern bool SetProcessDpiAwarenessContext(IntPtr v);' -Name U -Namespace W\n\
         try { [void][W.U]::SetProcessDpiAwarenessContext([IntPtr]::new(-4)) } catch {}\n",
    );
    script.push_str(&format!(
        "[System.Windows.Forms.Cursor]::Position = New-Object System.Drawing.Point({}, {})\n[W.U]::mouse_event({down}, 0, 0, 0, 0)\n",
        from.0, from.1
    ));
    for (px, py) in points.iter().skip(1) {
        script.push_str(&format!(
            "Start-Sleep -Milliseconds 15\n[System.Windows.Forms.Cursor]::Position = New-Object System.Drawing.Point({px}, {py})\n"
        ));
    }
    script.push_str(&format!(
        "Start-Sleep -Milliseconds 15\n[W.U]::mouse_event({up}, 0, 0, 0, 0)\n"
    ));
    run_cmd("powershell", &["-NoProfile", "-Command", &script])?;
    Ok(())
}

pub fn pointer_scroll(delta: i32) -> Result<()> {
    let wheel_amount = delta.saturating_neg().saturating_mul(120);
    let wheel_amount = if wheel_amount == 0 {
        -120
    } else {
        wheel_amount
    };
    let script = format!(
        r#"
Add-Type -MemberDefinition '[DllImport("user32.dll")] public static extern void mouse_event(int flags, int dx, int dy, int cButtons, int info);' -Name U -Namespace W
[W.U]::mouse_event(0x0800, 0, 0, {wheel_amount}, 0)
"#
    );
    run_cmd("powershell", &["-NoProfile", "-Command", &script])?;
    Ok(())
}

pub fn type_text(text: &str) -> Result<()> {
    let escaped = escape_sendkeys(text).replace('\'', "''");
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.SendKeys]::SendWait('{escaped}')"
    );
    run_cmd("powershell", &["-NoProfile", "-Command", &script])?;
    std::thread::sleep(Duration::from_millis(20));
    Ok(())
}

pub fn key_press(chord: &KeyChord) -> Result<()> {
    let keys = chord.sendkeys().replace('\'', "''");
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.SendKeys]::SendWait('{keys}')"
    );
    run_cmd("powershell", &["-NoProfile", "-Command", &script])?;
    Ok(())
}
