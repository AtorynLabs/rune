//! Zero-telemetry release version checker (`https://api.atoryn.com/Studio/version.json`).
//!
//! Runs through Rune's single [`crate::net`] gate with strict timeouts,
//! bounded body reads (4 KiB), zero redirects, `If-None-Match` ETag support,
//! and strict payload sanitization so a tampered or malformed response can
//! never inject terminal escapes or misleading text into the UI.

use std::time::Duration;

use serde_json::Value;

use super::Http;

pub const VERSION_CHECK_URL: &str = "https://api.atoryn.com/Studio/version.json";
const MAX_VERSION_BODY_BYTES: u64 = 4096;
const CHECK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRelease {
    pub version: String,
    pub channel: String,
    pub label: String,
    pub etag: Option<String>,
}

impl RemoteRelease {
    pub fn display_label(&self) -> String {
        if !self.label.is_empty() {
            self.label.clone()
        } else if self.channel == "preview" {
            format!("{} Preview", self.version)
        } else {
            self.version.clone()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    Updated(RemoteRelease),
    NotModified,
    Unavailable,
}

/// Perform one zero-telemetry HTTPS check against the canonical Studio API
/// endpoint (`api.atoryn.com/Studio/version.json`). Never returns an error to
/// callers: network failures, timeouts, 429/503 responses, or invalid JSON
/// degrade silently to [`CheckOutcome::Unavailable`].
pub fn check_latest(etag: Option<&str>) -> CheckOutcome {
    let settings = crate::settings::configuration::Shared::default();
    let http = Http::public(&settings, Some(CHECK_TIMEOUT), Default::default())
        .with_max_response(MAX_VERSION_BODY_BYTES);
    check_latest_with(&http, VERSION_CHECK_URL, etag)
}

pub fn check_latest_with(http: &Http, url: &str, etag: Option<&str>) -> CheckOutcome {
    let mut headers = vec![("Accept".to_string(), "application/json".to_string())];
    if let Some(tag) = etag
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
    {
        if tag.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
            headers.push(("If-None-Match".to_string(), tag.to_string()));
        }
    }
    let Ok(resp) = http.get(url, &headers) else {
        return CheckOutcome::Unavailable;
    };
    if resp.status == 304 {
        return CheckOutcome::NotModified;
    }
    if resp.status != 200 {
        return CheckOutcome::Unavailable;
    }
    match parse_and_validate(&resp.body, resp.etag) {
        Some(rel) => CheckOutcome::Updated(rel),
        None => CheckOutcome::Unavailable,
    }
}

pub fn parse_and_validate(body: &Value, etag: Option<String>) -> Option<RemoteRelease> {
    let obj = body.as_object()?;
    let version = obj.get("version")?.as_str()?.trim();
    parse_semver(version)?;

    let channel_raw = obj
        .get("channel")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("stable");
    let channel = match channel_raw {
        "" | "stable" => "stable".to_string(),
        "preview" => "preview".to_string(),
        _ => return None,
    };

    let label = match obj.get("label").and_then(Value::as_str).map(str::trim) {
        Some(raw) if !raw.is_empty() => {
            if !is_safe_label(raw) {
                return None;
            }
            raw.to_string()
        }
        _ => {
            if channel == "preview" {
                format!("{version} Preview")
            } else {
                version.to_string()
            }
        }
    };

    let clean_etag = etag.and_then(|t| {
        let s = t.trim();
        (!s.is_empty() && s.len() <= 128 && s.bytes().all(|b| (0x20..=0x7E).contains(&b)))
            .then(|| s.to_string())
    });

    Some(RemoteRelease {
        version: version.to_string(),
        channel,
        label,
        etag: clean_etag,
    })
}

fn parse_semver(s: &str) -> Option<(u64, u64, u64)> {
    if s.is_empty() || s.len() > 24 || !s.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let mut it = s.split('.');
    let major = it.next()?.parse::<u64>().ok()?;
    let minor = it.next()?.parse::<u64>().ok()?;
    let patch = it.next()?.parse::<u64>().ok()?;
    it.next().is_none().then_some((major, minor, patch))
}

fn is_safe_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b' ' | b'-' | b'_'))
}

/// Returns `Some(remote_label)` when `remote` is strictly newer than the
/// running build (`local_version` + `local_channel`), including graduating
/// from `X.Y.Z Preview` to stable `X.Y.Z`.
pub fn available_update_label(
    remote: &RemoteRelease,
    local_version: &str,
    local_channel: &str,
) -> Option<String> {
    let remote_v = parse_semver(&remote.version)?;
    let local_v = parse_semver(local_version)?;
    if remote_v > local_v {
        return Some(remote.display_label());
    }
    if remote_v == local_v && local_channel == "preview" && remote.channel != "preview" {
        return Some(remote.display_label());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compares_versions_and_preview_graduation_accurately() {
        let same_preview = parse_and_validate(
            &json!({"version": "0.13.0", "channel": "preview", "label": "0.13.0 Preview"}),
            None,
        )
        .unwrap();
        assert_eq!(
            available_update_label(&same_preview, "0.13.0", "preview"),
            None
        );

        let graduated_stable = parse_and_validate(
            &json!({"version": "0.13.0", "channel": "stable", "label": "0.13.0"}),
            None,
        )
        .unwrap();
        assert_eq!(
            available_update_label(&graduated_stable, "0.13.0", "preview").as_deref(),
            Some("0.13.0")
        );
        assert_eq!(
            available_update_label(&graduated_stable, "0.13.0", "stable"),
            None
        );

        let newer = parse_and_validate(
            &json!({"version": "0.13.1", "channel": "stable", "label": "0.13.1"}),
            None,
        )
        .unwrap();
        assert_eq!(
            available_update_label(&newer, "0.13.0", "preview").as_deref(),
            Some("0.13.1")
        );

        let older =
            parse_and_validate(&json!({"version": "0.12.9", "channel": "stable"}), None).unwrap();
        assert_eq!(available_update_label(&older, "0.13.0", "preview"), None);
    }

    #[test]
    fn rejects_injected_ansi_or_malformed_version_payloads() {
        assert!(parse_and_validate(
            &json!({"version": "0.13.1\x1b[31m", "channel": "stable"}),
            None
        )
        .is_none());
        assert!(parse_and_validate(
            &json!({"version": "0.13.1", "channel": "stable", "label": "0.13.1\x1b[2J"}),
            None
        )
        .is_none());
        assert!(
            parse_and_validate(&json!({"version": "0.13.1", "channel": "evil"}), None).is_none()
        );
        assert!(parse_and_validate(
            &json!({"version": "0.13.1", "channel": "stable", "label": "x".repeat(40)}),
            None
        )
        .is_none());
    }
}
