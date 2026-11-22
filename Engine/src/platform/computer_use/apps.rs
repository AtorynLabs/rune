//! Application discovery (`list_apps`) and desktop application launcher
//! (`launch_app`) with automatic `window_handle` resolution.
//!
//! Never switches the user's virtual desktop and never forcefully maximizes
//! existing user windows. When an application is not installed, `launch_app`
//! fails immediately with a suggestion of installed desktop applications so
//! the model never wastes turns guessing uninstalled binaries.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{command_with_desktop_env, invalidate_window_cache, list_windows, WindowInfo};
use crate::error::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledApp {
    pub name: String,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchReport {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub resolved: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_handle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

/// Split an application launch string such as `"libreoffice --draw"` into
/// `(program, args)` cleanly while preserving quoted arguments.
pub fn split_app_command(raw: &str) -> (String, Vec<String>) {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in raw.trim().chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => current.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    parts.push(std::mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    if parts.is_empty() {
        (String::new(), Vec::new())
    } else {
        let prog = parts.remove(0);
        (prog, parts)
    }
}

fn executable_exists(prog: &str) -> bool {
    if prog.is_empty() {
        return false;
    }
    let path = Path::new(prog);
    if path.is_absolute() {
        return path.is_file();
    }
    crate::platform::find_program(prog).is_some()
}

fn clean_desktop_exec(raw_exec: &str) -> Option<(String, String)> {
    let (prog, args) = split_app_command(raw_exec);
    if prog.is_empty() {
        return None;
    }
    let kept_args: Vec<String> = args
        .into_iter()
        .filter_map(|a| {
            if matches!(
                a.as_str(),
                "%f" | "%F"
                    | "%u"
                    | "%U"
                    | "%i"
                    | "%c"
                    | "%k"
                    | "%d"
                    | "%D"
                    | "%n"
                    | "%N"
                    | "%v"
                    | "%m"
            ) || (a.starts_with('%') && !a.starts_with("%%"))
            {
                return None;
            }
            // Drop options carrying embedded freedesktop placeholders like `--file=%f`.
            if [
                "%f", "%F", "%u", "%U", "%i", "%c", "%k", "%d", "%D", "%n", "%N", "%v", "%m",
            ]
            .iter()
            .any(|code| a.contains(code))
            {
                return None;
            }
            Some(a.replace("%%", "%"))
        })
        .collect();
    let full = if kept_args.is_empty() {
        prog.clone()
    } else {
        format!("{prog} {}", kept_args.join(" "))
    };
    Some((prog, full))
}

fn linux_application_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = crate::platform::home_dir() {
        dirs.push(home.join(".local/share/applications"));
        dirs.push(home.join(".local/share/flatpak/exports/share/applications"));
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_DIRS") {
        for part in xdg.split(':').filter(|s| !s.trim().is_empty()) {
            dirs.push(PathBuf::from(part).join("applications"));
        }
    }
    for std_dir in [
        "/usr/local/share/applications",
        "/usr/share/applications",
        "/var/lib/flatpak/exports/share/applications",
        "/var/lib/snapd/desktop/applications",
    ] {
        let pb = PathBuf::from(std_dir);
        if !dirs.contains(&pb) {
            dirs.push(pb);
        }
    }
    dirs
}

/// Enumerate installed GUI applications on the current OS, optionally filtered
/// by a case-insensitive substring `query` matching name, command, or category.
pub fn list_installed_apps(query: Option<&str>) -> Vec<InstalledApp> {
    let mut apps = if cfg!(target_os = "macos") {
        list_apps_macos()
    } else if cfg!(target_os = "windows") {
        list_apps_windows()
    } else {
        list_apps_linux()
    };

    if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
        let terms: Vec<String> = q
            .split(['|', ','])
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if !terms.is_empty() {
            apps.retain(|a| {
                let name = a.name.to_ascii_lowercase();
                let cmd = a.command.to_ascii_lowercase();
                let did = a
                    .desktop_id
                    .as_deref()
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                let cats: Vec<String> = a
                    .categories
                    .iter()
                    .map(|c| c.to_ascii_lowercase())
                    .collect();
                terms.iter().any(|term| {
                    name.contains(term)
                        || cmd.contains(term)
                        || did.contains(term)
                        || cats.iter().any(|c| c.contains(term))
                })
            });
        }
    }
    apps.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
    });
    apps.truncate(200);
    apps
}

fn list_apps_linux() -> Vec<InstalledApp> {
    let mut seen_ids = BTreeSet::new();
    let mut seen_names = BTreeSet::new();
    let mut out = Vec::new();
    for dir in linux_application_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "desktop") {
                continue;
            }
            let desktop_id = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if desktop_id.is_empty() || !seen_ids.insert(desktop_id.clone()) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let mut in_main = false;
            let mut name = String::new();
            let mut exec = String::new();
            let mut try_exec = String::new();
            let mut no_display = false;
            let mut hidden = false;
            let mut is_app = true;
            let mut categories = Vec::new();
            for line in text.lines() {
                let t = line.trim();
                if t.starts_with('[') && t.ends_with(']') {
                    in_main = t == "[Desktop Entry]";
                    continue;
                }
                if !in_main || t.starts_with('#') {
                    continue;
                }
                if let Some(v) = t.strip_prefix("Name=") {
                    if name.is_empty() {
                        name = v.trim().to_string();
                    }
                } else if let Some(v) = t.strip_prefix("Exec=") {
                    if exec.is_empty() {
                        exec = v.trim().to_string();
                    }
                } else if let Some(v) = t.strip_prefix("TryExec=") {
                    try_exec = v.trim().to_string();
                } else if let Some(v) = t.strip_prefix("NoDisplay=") {
                    no_display = v.trim().eq_ignore_ascii_case("true");
                } else if let Some(v) = t.strip_prefix("Hidden=") {
                    hidden = v.trim().eq_ignore_ascii_case("true");
                } else if let Some(v) = t.strip_prefix("Type=") {
                    is_app = v.trim().eq_ignore_ascii_case("Application");
                } else if let Some(v) = t.strip_prefix("Categories=") {
                    categories = v
                        .split(';')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect();
                }
            }
            if !is_app || no_display || hidden || name.is_empty() || exec.is_empty() {
                continue;
            }
            if !try_exec.is_empty() && !executable_exists(&try_exec) {
                continue;
            }
            let Some((prog, cleaned_cmd)) = clean_desktop_exec(&exec) else {
                continue;
            };
            if !executable_exists(&prog) {
                continue;
            }
            let key = format!(
                "{}|{}",
                name.to_ascii_lowercase(),
                cleaned_cmd.to_ascii_lowercase()
            );
            if !seen_names.insert(key) {
                continue;
            }
            out.push(InstalledApp {
                name,
                command: cleaned_cmd,
                desktop_id: Some(desktop_id),
                categories,
            });
        }
    }
    out
}

fn list_apps_macos() -> Vec<InstalledApp> {
    let mut dirs = vec![
        PathBuf::from("/Applications"),
        PathBuf::from("/System/Applications"),
        PathBuf::from("/System/Applications/Utilities"),
    ];
    if let Some(home) = crate::platform::home_dir() {
        dirs.push(home.join("Applications"));
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "app") {
                continue;
            }
            let name = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name.is_empty() || !seen.insert(name.to_ascii_lowercase()) {
                continue;
            }
            out.push(InstalledApp {
                name: name.clone(),
                command: name,
                desktop_id: Some(path.display().to_string()),
                categories: Vec::new(),
            });
        }
    }
    out
}

fn list_apps_windows() -> Vec<InstalledApp> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for (name, cmd, cat) in [
        ("Notepad", "notepad.exe", "Utility"),
        ("Calculator", "calc.exe", "Utility"),
        ("Paint", "mspaint.exe", "Graphics"),
        ("File Explorer", "explorer.exe", "System"),
        ("Windows PowerShell", "powershell.exe", "System"),
    ] {
        if crate::platform::find_program(cmd).is_some() {
            seen.insert(name.to_ascii_lowercase());
            out.push(InstalledApp {
                name: name.into(),
                command: cmd.into(),
                desktop_id: None,
                categories: vec![cat.into()],
            });
        }
    }
    if let Some(browser) = super::cdp::find_chrome_binary() {
        let name = if browser.to_ascii_lowercase().contains("edge") {
            "Microsoft Edge"
        } else {
            "Google Chrome"
        };
        if seen.insert(name.to_ascii_lowercase()) {
            out.push(InstalledApp {
                name: name.into(),
                command: browser,
                desktop_id: None,
                categories: vec!["Network".into(), "WebBrowser".into()],
            });
        }
    }
    let mut start_dirs = Vec::new();
    if let Some(pd) = std::env::var_os("ProgramData") {
        start_dirs.push(PathBuf::from(pd).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    if let Some(ad) = std::env::var_os("APPDATA") {
        start_dirs.push(PathBuf::from(ad).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    fn walk_start_menu(
        dir: &Path,
        depth: usize,
        seen: &mut BTreeSet<String>,
        out: &mut Vec<InstalledApp>,
    ) {
        if depth > 3 || out.len() >= 180 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                walk_start_menu(&p, depth + 1, seen, out);
            } else if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk")) {
                let stem = p
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if stem.is_empty()
                    || stem.to_ascii_lowercase().contains("uninstall")
                    || !seen.insert(stem.to_ascii_lowercase())
                {
                    continue;
                }
                out.push(InstalledApp {
                    name: stem,
                    command: p.display().to_string(),
                    desktop_id: None,
                    categories: Vec::new(),
                });
            }
        }
    }
    for dir in start_dirs {
        walk_start_menu(&dir, 0, &mut seen, &mut out);
    }
    out
}

fn resolve_linux_desktop_app(app: &str) -> Option<(String, Vec<String>, String)> {
    if crate::platform::find_program(app).is_some() {
        return Some((app.to_string(), Vec::new(), app.to_string()));
    }
    let lower = app.to_ascii_lowercase();
    let installed = list_apps_linux();
    if let Some(found) = installed
        .iter()
        .find(|a| {
            a.name.eq_ignore_ascii_case(app)
                || a.desktop_id
                    .as_deref()
                    .is_some_and(|id| id.trim_end_matches(".desktop").eq_ignore_ascii_case(app))
        })
        .or_else(|| {
            installed.iter().find(|a| {
                a.name.to_ascii_lowercase().contains(&lower)
                    || a.command.to_ascii_lowercase().contains(&lower)
                    || a.desktop_id
                        .as_deref()
                        .is_some_and(|id| id.to_ascii_lowercase().contains(&lower))
            })
        })
    {
        let (prog, args) = split_app_command(&found.command);
        if !prog.is_empty() {
            return Some((prog, args, found.command.clone()));
        }
    }
    None
}

fn spawn_detached_silent(program: &str, args: &[String]) -> std::io::Result<u32> {
    let mut command = command_with_desktop_env(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn()?;
    let pid = child.id();
    let _ = std::thread::Builder::new()
        .name("cu-reap".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(pid)
}

fn find_new_window(
    before: Option<&[WindowInfo]>,
    pid: Option<u32>,
    prog_hint: &str,
    timeout: Duration,
) -> Option<WindowInfo> {
    let before_handles: Option<BTreeSet<&str>> =
        before.map(|list| list.iter().map(|w| w.handle.as_str()).collect());
    let valid_pid = pid.filter(|&p| p > 0);
    let hint_lower = Path::new(prog_hint)
        .file_stem()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_else(|| prog_hint.to_ascii_lowercase());
    let matches_hint = |w: &WindowInfo| -> bool {
        !hint_lower.is_empty()
            && (w.app.to_ascii_lowercase().contains(&hint_lower)
                || w.title.to_ascii_lowercase().contains(&hint_lower))
    };
    let is_new = |w: &WindowInfo| -> bool {
        before_handles
            .as_ref()
            .is_some_and(|set| !set.contains(w.handle.as_str()))
    };
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        invalidate_window_cache();
        if let Ok(current) = list_windows() {
            // 1. Exact PID match on a newly opened window
            if let Some(p) = valid_pid {
                if let Some(w) = current.iter().find(|w| w.pid == Some(p) && is_new(w)) {
                    return Some(w.clone());
                }
            }
            // 2. Newly appeared window matching the application hint
            if let Some(w) = current
                .iter()
                .find(|w| is_new(w) && matches_hint(w) && w.width > 20 && w.height > 20)
            {
                return Some(w.clone());
            }
            // 3. Exact PID match even if window listing before launch was unavailable
            if let Some(p) = valid_pid {
                if let Some(w) = current.iter().find(|w| w.pid == Some(p)) {
                    return Some(w.clone());
                }
            }
            // 4. Any newly appeared sizable window (only when pre-launch snapshot succeeded)
            if before_handles.is_some() {
                if let Some(w) = current
                    .iter()
                    .find(|w| is_new(w) && w.width > 20 && w.height > 20)
                {
                    return Some(w.clone());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(140));
    }
    // 5. Fallback: match by program name if it is a single-instance app that reused an existing window
    invalidate_window_cache();
    if !hint_lower.is_empty() {
        if let Ok(current) = list_windows() {
            if let Some(w) = current.iter().find(|w| matches_hint(w)) {
                return Some(w.clone());
            }
        }
    }
    None
}

fn app_not_found_error(trimmed: &str) -> Error {
    let suggestions: Vec<String> = list_installed_apps(None)
        .into_iter()
        .take(15)
        .map(|a| format!("`{}` ({})", a.command, a.name))
        .collect();
    let hint = if suggestions.is_empty() {
        "Call `list_apps` to inspect installed applications.".to_string()
    } else {
        format!(
            "Installed applications include: {}. Call `computer_use` with `operation: \"list_apps\"` to search all installed software.",
            suggestions.join(", ")
        )
    };
    Error::NotFound(format!(
        "application `{trimmed}` is not installed on this machine. {hint}"
    ))
}

fn resolve_macos_app(app: &str) -> Option<(String, bool)> {
    let p = Path::new(app);
    if p.exists() {
        let is_bundle = p.extension().is_some_and(|e| e.eq_ignore_ascii_case("app"));
        return Some((app.to_string(), is_bundle));
    }
    let trimmed = app.trim_end_matches(".app");
    let lower = trimmed.to_ascii_lowercase();
    let installed = list_apps_macos();
    if let Some(found) = installed
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(trimmed))
        .or_else(|| {
            installed
                .iter()
                .find(|a| a.name.to_ascii_lowercase().contains(&lower))
        })
    {
        return Some((found.name.clone(), true));
    }
    if executable_exists(app) {
        return Some((app.to_string(), false));
    }
    None
}

fn resolve_windows_app(app: &str) -> Option<(String, bool)> {
    if executable_exists(app) {
        return Some((app.to_string(), false));
    }
    let p = Path::new(app);
    if p.is_file() {
        let is_lnk = p.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk"));
        return Some((app.to_string(), is_lnk));
    }
    let lower = app.to_ascii_lowercase();
    let installed = list_apps_windows();
    if let Some(found) = installed
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(app) || a.command.eq_ignore_ascii_case(app))
        .or_else(|| {
            installed.iter().find(|a| {
                a.name.to_ascii_lowercase().contains(&lower)
                    || a.command.to_ascii_lowercase().contains(&lower)
            })
        })
    {
        let is_lnk = Path::new(&found.command)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"));
        return Some((found.command.clone(), is_lnk));
    }
    None
}

/// Launch a desktop application on the active screen, wait for its window to
/// appear, and return its `window_handle` and `window_title`.
pub fn launch_app(app: &str, extra_args: &[String]) -> Result<LaunchReport> {
    let trimmed = app.trim();
    if trimmed.is_empty() {
        return Err(Error::invalid("`app` name cannot be empty"));
    }

    let (parsed_prog, inline_args) = split_app_command(trimmed);
    let mut combined_extra = inline_args;
    let prog_lower = parsed_prog.to_ascii_lowercase();
    if (prog_lower == "libreoffice"
        || prog_lower.starts_with("libreoffice")
        || prog_lower == "soffice"
        || matches!(
            prog_lower.as_str(),
            "lowriter" | "localc" | "lodraw" | "loimpress"
        ))
        && !combined_extra.iter().any(|a| a == "--nologo")
        && !extra_args.iter().any(|a| a == "--nologo")
    {
        combined_extra.push("--nologo".into());
    }
    if (prog_lower == "libreoffice"
        || prog_lower.starts_with("libreoffice")
        || prog_lower == "soffice")
        && !combined_extra.iter().any(|a| a == "--norestore")
        && !extra_args.iter().any(|a| a == "--norestore")
    {
        combined_extra.push("--norestore".into());
    }
    combined_extra.extend(extra_args.iter().cloned());

    let (program, args, resolved, sync_launcher) = if cfg!(target_os = "macos") {
        let Some((target, is_bundle)) =
            resolve_macos_app(trimmed).or_else(|| resolve_macos_app(&parsed_prog))
        else {
            return Err(app_not_found_error(trimmed));
        };
        if is_bundle {
            let mut a = vec!["-a".to_string(), target.clone()];
            if !combined_extra.is_empty() {
                a.push("--args".to_string());
                a.extend(combined_extra.iter().cloned());
            }
            ("open".to_string(), a, target, true)
        } else {
            (target.clone(), combined_extra.clone(), target, false)
        }
    } else if cfg!(target_os = "windows") {
        let Some((target, is_lnk)) =
            resolve_windows_app(&parsed_prog).or_else(|| resolve_windows_app(trimmed))
        else {
            return Err(app_not_found_error(trimmed));
        };
        if is_lnk {
            let ps_quote = |s: &str| format!("'{}'", s.replace('\'', "''"));
            let mut script = format!("Start-Process -FilePath {}", ps_quote(&target));
            if !combined_extra.is_empty() {
                let arg_list: Vec<String> = combined_extra.iter().map(|x| ps_quote(x)).collect();
                script.push_str(&format!(" -ArgumentList @({})", arg_list.join(", ")));
            }
            (
                "powershell".to_string(),
                vec!["-NoProfile".to_string(), "-Command".to_string(), script],
                target,
                false,
            )
        } else {
            (target.clone(), combined_extra.clone(), target, false)
        }
    } else if let Some((program, mut desktop_args, resolved)) =
        resolve_linux_desktop_app(&parsed_prog).or_else(|| resolve_linux_desktop_app(trimmed))
    {
        desktop_args.extend(combined_extra.iter().cloned());
        (program, desktop_args, resolved, false)
    } else {
        return Err(app_not_found_error(trimmed));
    };

    let before = list_windows().ok();
    let pid = if sync_launcher {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        super::run_cmd(&program, &refs)
            .map_err(|e| Error::tool(format!("could not launch `{trimmed}`: {e}")))?;
        None
    } else {
        Some(
            spawn_detached_silent(&program, &args)
                .map_err(|e| Error::tool(format!("could not launch `{trimmed}`: {e}")))?,
        )
    };
    invalidate_window_cache();

    let mut win = find_new_window(
        before.as_deref(),
        pid,
        &parsed_prog,
        Duration::from_millis(8000),
    );

    let workspace = win
        .as_ref()
        .and_then(|w| super::try_place_window_in_empty_workspace(&w.handle));
    if workspace.is_some() {
        if let Some(ref orig) = win.clone() {
            let settle_deadline = Instant::now() + Duration::from_millis(750);
            while Instant::now() < settle_deadline {
                std::thread::sleep(Duration::from_millis(120));
                invalidate_window_cache();
                if let Some(refreshed) = super::find_matching_window(Some(&orig.handle)) {
                    let grew = refreshed.width > orig.width || refreshed.height > orig.height;
                    win = Some(refreshed);
                    if grew {
                        break;
                    }
                }
            }
        }
    }

    let effective_pid = win.as_ref().and_then(|w| w.pid).or(pid);
    let mut message = match effective_pid {
        Some(p) => format!("Launched `{trimmed}` (PID {p})."),
        None => format!("Launched `{trimmed}`."),
    };
    if resolved != trimmed {
        message.push_str(&format!(" Resolved to `{resolved}`."));
    }
    if let Some(ref ws) = workspace {
        message.push_str(&format!(" Placed full-screen in empty workspace `{ws}`."));
    }
    if let Some(ref w) = win {
        message.push_str(&format!(
            " Window handle `{}` (title `{}` at {},{} {}x{}).",
            w.handle, w.title, w.x, w.y, w.width, w.height
        ));
    }
    Ok(LaunchReport {
        message,
        pid: effective_pid,
        resolved,
        window_handle: win.as_ref().map(|w| w.handle.clone()),
        window_title: win.as_ref().map(|w| w.title.clone()),
        cdp_port: None,
        tab_id: None,
        workspace,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_app_command_handles_flags_and_quotes_cleanly() {
        assert_eq!(
            split_app_command("libreoffice --draw"),
            ("libreoffice".into(), vec!["--draw".into()])
        );
        assert_eq!(
            split_app_command("gimp \"/tmp/my file.png\""),
            ("gimp".into(), vec!["/tmp/my file.png".into()])
        );
    }

    #[test]
    fn clean_desktop_exec_strips_freedesktop_field_codes() {
        assert_eq!(
            clean_desktop_exec("libreoffice --writer %U"),
            Some(("libreoffice".into(), "libreoffice --writer".into()))
        );
        assert_eq!(
            clean_desktop_exec("app --file=%f --pct=100%%"),
            Some(("app".into(), "app --pct=100%".into()))
        );
    }

    #[test]
    fn list_installed_apps_supports_pipe_and_comma_alternation_queries() {
        let all = list_installed_apps(None);
        if let Some(first) = all.first() {
            let needle = first.name.split_whitespace().next().unwrap_or(&first.name);
            let combined = format!("definitely_no_match_zzz|{needle},another_no_match_yyy");
            let found = list_installed_apps(Some(&combined));
            assert!(
                found.iter().any(|a| a.name == first.name),
                "pipe/comma alternation query `{combined}` must match `{}`",
                first.name
            );
        }
    }
}
