//! Embed build target and short git commit for `rune -version`.
use std::path::PathBuf;
use std::process::Command;

fn git_commit() -> String {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let repo = manifest.parent().unwrap_or(&manifest);
    let head = repo.join(".git/HEAD");
    if head.exists() {
        println!("cargo:rerun-if-changed={}", head.display());
        if let Ok(content) = std::fs::read_to_string(&head) {
            if let Some(reference) = content.trim().strip_prefix("ref: ") {
                let ref_path = repo.join(".git").join(reference);
                if ref_path.exists() {
                    println!("cargo:rerun-if-changed={}", ref_path.display());
                }
            }
        }
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--short=7", "HEAD"])
        .output();
    match output {
        Ok(out) if out.status.success() => {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit()) {
                return s;
            }
            "unknown".to_string()
        }
        _ => "unknown".to_string(),
    }
}

fn main() {
    let target = std::env::var("TARGET").unwrap_or_else(|_| "unknown".to_string());
    let commit = git_commit();
    println!("cargo:rustc-env=RUNE_BUILD_TARGET={target}");
    println!("cargo:rustc-env=RUNE_GIT_COMMIT={commit}");
}
