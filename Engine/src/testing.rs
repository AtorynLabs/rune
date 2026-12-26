//! What tests share across the workspace — the engine's own, its
//! integration tests and the CLI's: how their POSIX scripts run on every OS,
//! and the programs their fixtures need. Never part of a build that ships
//! (`test-support`, or this crate's own tests).

/// The scripts these tests run are POSIX. On Windows, where `auto` is
/// PowerShell, they run in Git Bash (`platform::fixture::posix_shell`): what
/// is tested is Rune's terminal on Windows — ConPTY, jobs, confinement — not
/// PowerShell reading bash. The Windows shells have tests of their own.
pub fn posix_shell_for_tests(data: &std::path::Path) {
    if crate::platform::OS != crate::platform::Os::Windows {
        return;
    }
    if let Some(shell) = crate::platform::fixture::posix_shell() {
        crate::settings::configuration::Configuration::edit(
            data,
            Some("terminal.shell"),
            Some(serde_json::json!(shell.to_string_lossy())),
            false,
            None,
        )
        .unwrap();
    }
}

/// A POSIX command starting `command` outside its own process group, as a
/// daemon does: `setsid` on Linux, Perl's `POSIX::setsid` on macOS (no
/// `setsid` command there; every macOS has `/usr/bin/perl`). `None` on
/// Windows, which has no groups to leave — a job holds the whole tree, and
/// the Windows platform's own tests stop it.
pub fn leaving_its_group(command: &str) -> Option<String> {
    use crate::platform::Os;
    match crate::platform::OS {
        Os::Linux => Some(format!("setsid {command}")),
        Os::MacOs => Some(format!(
            "perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV' {command}"
        )),
        Os::Windows => None,
    }
}

/// An absolute Python for the MCP fixture (`McpFixture.py`): on macOS, prefer
/// a direct `python3` from `PATH` (outside `/usr/bin`) because `/usr/bin/python3`
/// is an `xcrun` shim that can spend over 10 seconds probing Xcode under Seatbelt
/// and trip MCP `server/discover`'s fallback timer. On Linux, `/usr/bin/python3`
/// is preferred when present; on Windows, never pick the Store alias in
/// `WindowsApps`.
pub fn python() -> std::path::PathBuf {
    let os = crate::platform::OS;
    let windows = os == crate::platform::Os::Windows;
    if os == crate::platform::Os::Linux {
        let usual = std::path::PathBuf::from("/usr/bin/python3");
        if usual.is_file() {
            return usual;
        }
    }
    let names: &[&str] = if windows {
        &["python.exe", "python3.exe"]
    } else {
        &["python3"]
    };
    let on_path = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .filter(|dir| {
            dir.is_absolute()
                && !dir.to_string_lossy().contains("WindowsApps")
                && !(os == crate::platform::Os::MacOs && dir == std::path::Path::new("/usr/bin"))
        })
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|candidate| candidate.is_file());
    if let Some(found) = on_path {
        return found;
    }
    if os == crate::platform::Os::MacOs {
        let usual = std::path::PathBuf::from("/usr/bin/python3");
        if usual.is_file() {
            return usual;
        }
    }
    panic!("a Python on this machine for the MCP fixture")
}
