//! Local-only Gemini / Claude quota reader backed by a ConPTY-hosted `agy.exe`
//! session and the official `statusLine` command bridge.

pub mod host;

use crate::app_server::{AppServerError, AppServerFailure, AppServerSnapshot};
use crate::model::{
    AccountSummary, QuotaSnapshot, QuotaWindow, SESSION_MINUTES, SecondaryQuotas, WEEK_MINUTES,
};
use crate::settings::write_json_atomic;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::Path;

pub use host::{AgyHostConfig, GeminiHost, GeminiHostStatus, HostError, resolve_agy_binary};

const MAX_BRIDGE_STDIN_BYTES: usize = 256 * 1024;
const MAX_QUOTA_FILE_BYTES: u64 = 256 * 1024;
const BRIDGE_WRITE_THROTTLE_SECS: i64 = 30;
pub const QUOTA_STALE_SECS: i64 = 15 * 60;
pub const MAX_FUTURE_CLOCK_SKEW_SECS: i64 = 300;

const BUCKET_GEMINI_5H: &str = "gemini-5h";
const BUCKET_GEMINI_WEEKLY: &str = "gemini-weekly";
const BUCKET_CLAUDE_5H: &str = "3p-5h";
const BUCKET_CLAUDE_WEEKLY: &str = "3p-weekly";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StatusLineBucket {
    pub remaining_fraction: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_time: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StatusLineQuotaFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_tier: Option<String>,
    pub quota: BTreeMap<String, StatusLineBucket>,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_changed_at: Option<i64>,
}

impl StatusLineQuotaFile {
    pub fn has_same_content(&self, other: &Self) -> bool {
        self.account_key == other.account_key
            && self.plan_tier == other.plan_tier
            && self.quota == other.quota
    }
}

enum BoundedReadError {
    NotFound,
    TooLarge,
    Io,
}

fn read_bounded_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>, BoundedReadError> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(BoundedReadError::NotFound);
        }
        Err(_) => return Err(BoundedReadError::Io),
    };
    let mut bytes = Vec::new();
    let limit = max_bytes.saturating_add(1);
    if file.take(limit).read_to_end(&mut bytes).is_err() {
        return Err(BoundedReadError::Io);
    }
    if bytes.len() as u64 > max_bytes {
        return Err(BoundedReadError::TooLarge);
    }
    Ok(bytes)
}

/// Reads the `updated_at` timestamp from a local `agy-quota.json` file if valid.
pub fn read_quota_updated_at(quota_path: &Path) -> Option<i64> {
    let bytes = read_bounded_file(quota_path, MAX_QUOTA_FILE_BYTES).ok()?;
    let record: StatusLineQuotaFile = serde_json::from_slice(&bytes).ok()?;
    Some(record.updated_at)
}

/// Entrypoint for `codex-status.exe --statusline-bridge <output_path>`.
///
/// Reads at most 256 KiB from stdin, hashes `email` to `gemini:<sha256>`, and
/// writes the sanitized quota file atomically (throttled to 30s when unchanged).
/// Never writes to stdout and exits with code 0.
pub fn run_statusline_bridge(output_path: &Path) -> i32 {
    let mut raw = Vec::new();
    let mut stdin = io::stdin().take((MAX_BRIDGE_STDIN_BYTES + 1) as u64);
    if stdin.read_to_end(&mut raw).is_err() || raw.is_empty() || raw.len() > MAX_BRIDGE_STDIN_BYTES
    {
        return 0;
    }
    let now = Utc::now().timestamp();
    if let Some(record) = parse_statusline_payload(&raw, now) {
        let _ = write_statusline_quota_throttled(output_path, &record, now);
    }
    0
}

pub fn hash_account_email(email: &str) -> String {
    let normalized = email.trim().to_ascii_lowercase();
    let digest = Sha256::digest(format!("gemini:{normalized}").as_bytes());
    format!("gemini:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

pub fn parse_statusline_payload(raw: &[u8], now: i64) -> Option<StatusLineQuotaFile> {
    let value: Value = serde_json::from_slice(raw).ok()?;
    let quota_obj = value.get("quota")?.as_object()?;
    if quota_obj.is_empty() {
        return None;
    }

    let mut quota = BTreeMap::new();
    for key in [BUCKET_GEMINI_5H, BUCKET_GEMINI_WEEKLY, BUCKET_CLAUDE_5H, BUCKET_CLAUDE_WEEKLY] {
        let Some(bucket_val) = quota_obj.get(key) else { continue };
        // proto3 JSON omits zero-valued numeric fields, so an absent remaining_fraction means 0.0.
        // If the field is present but non-numeric (e.g. null or string), skip only this bucket.
        let remaining_fraction = match bucket_val
            .get("remaining_fraction")
            .or_else(|| bucket_val.get("remainingFraction"))
        {
            None => 0.0,
            Some(v) => match v.as_f64() {
                Some(f) if f.is_finite() => f,
                _ => continue,
            },
        };
        let reset_time = bucket_val
            .get("reset_time")
            .or_else(|| bucket_val.get("resetTime"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        quota.insert(
            key.to_owned(),
            StatusLineBucket { remaining_fraction: remaining_fraction.clamp(0.0, 1.0), reset_time },
        );
    }

    if !quota.contains_key(BUCKET_GEMINI_5H) && !quota.contains_key(BUCKET_GEMINI_WEEKLY) {
        return None;
    }

    let account_key = value
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(hash_account_email);

    let plan_tier = value
        .get("plan_tier")
        .or_else(|| value.get("planTier"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    Some(StatusLineQuotaFile {
        account_key,
        plan_tier,
        quota,
        updated_at: now,
        content_changed_at: Some(now),
    })
}

pub fn write_statusline_quota_throttled(
    output_path: &Path,
    record: &StatusLineQuotaFile,
    now: i64,
) -> io::Result<bool> {
    let mut to_write = record.clone();
    to_write.updated_at = now;
    if let Ok(bytes) = read_bounded_file(output_path, MAX_QUOTA_FILE_BYTES)
        && let Ok(existing) = serde_json::from_slice::<StatusLineQuotaFile>(&bytes)
        && existing.has_same_content(&to_write)
    {
        let within_throttle = existing.updated_at <= now.saturating_add(MAX_FUTURE_CLOCK_SKEW_SECS)
            && now.saturating_sub(existing.updated_at) < BRIDGE_WRITE_THROTTLE_SECS;
        if within_throttle {
            return Ok(false);
        }
        to_write.content_changed_at = existing.content_changed_at.or(Some(existing.updated_at));
    } else {
        to_write.content_changed_at = Some(now);
    }
    write_json_atomic(output_path, &to_write)?;
    Ok(true)
}

/// Pure local read-only Gemini/Claude quota fetch from `<app_data_dir>\agy-quota.json`.
pub fn fetch(
    quota_path: &Path,
    host_status: GeminiHostStatus,
) -> Result<AppServerSnapshot, AppServerFailure> {
    fetch_at(quota_path, host_status, Utc::now().timestamp())
}

pub fn fetch_at(
    quota_path: &Path,
    host_status: GeminiHostStatus,
    now: i64,
) -> Result<AppServerSnapshot, AppServerFailure> {
    match host_status {
        GeminiHostStatus::NotInstalled => {
            return Err(failure("Antigravity CLI (agy) is not installed"));
        }
        GeminiHostStatus::Stopped => {
            return Err(failure("Built-in agy host is stopped; start it from the tray menu"));
        }
        GeminiHostStatus::Running { .. } => {}
    }

    let bytes = match read_bounded_file(quota_path, MAX_QUOTA_FILE_BYTES) {
        Ok(bytes) => bytes,
        Err(BoundedReadError::NotFound) => {
            return Err(failure("Waiting for built-in agy initial sync"));
        }
        Err(BoundedReadError::TooLarge) => {
            return Err(failure("Local Antigravity quota file exceeded size limit"));
        }
        Err(BoundedReadError::Io) => {
            return Err(failure("Could not read local Antigravity quota file"));
        }
    };
    let record: StatusLineQuotaFile = serde_json::from_slice(&bytes)
        .map_err(|_| failure("Invalid local Antigravity quota file"))?;

    if record.updated_at > now.saturating_add(MAX_FUTURE_CLOCK_SKEW_SECS)
        || now.saturating_sub(record.updated_at) > QUOTA_STALE_SECS
    {
        return Err(failure(
            "Built-in agy quota data is stale; restart built-in agy from the tray menu",
        ));
    }

    let quota = quota_snapshot_from_file(&record).map_err(|error| AppServerFailure {
        error,
        account_key: record.account_key.clone(),
        token_usage: None,
    })?;

    Ok(AppServerSnapshot {
        quota,
        token_usage: None,
        account_key: record.account_key,
        supplement_allowed: false,
    })
}

fn failure(message: &str) -> AppServerFailure {
    AppServerFailure {
        error: AppServerError::Rpc { method: "gemini/local", message: message.to_owned() },
        account_key: None,
        token_usage: None,
    }
}

fn parse_reset_time_str(raw: Option<&str>) -> Option<i64> {
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    let ts = text
        .parse::<i64>()
        .ok()
        .or_else(|| chrono::DateTime::parse_from_rfc3339(text).ok().map(|dt| dt.timestamp()))?;
    (ts > 0).then_some(ts)
}

fn bucket_to_window(bucket: &StatusLineBucket, window_minutes: u64) -> Option<QuotaWindow> {
    if !bucket.remaining_fraction.is_finite() {
        return None;
    }
    let remaining_percent = bucket.remaining_fraction.clamp(0.0, 1.0) * 100.0;
    let used_percent = (100.0 - remaining_percent).clamp(0.0, 100.0);
    let resets_at = parse_reset_time_str(bucket.reset_time.as_deref());
    Some(QuotaWindow { used_percent, remaining_percent, window_minutes, resets_at })
}

pub(crate) fn quota_snapshot_from_file(
    record: &StatusLineQuotaFile,
) -> Result<QuotaSnapshot, AppServerError> {
    let gem_5h = record
        .quota
        .get(BUCKET_GEMINI_5H)
        .and_then(|bucket| bucket_to_window(bucket, SESSION_MINUTES));
    let gem_wk = record
        .quota
        .get(BUCKET_GEMINI_WEEKLY)
        .and_then(|bucket| bucket_to_window(bucket, WEEK_MINUTES));
    let claude_5h = record
        .quota
        .get(BUCKET_CLAUDE_5H)
        .and_then(|bucket| bucket_to_window(bucket, SESSION_MINUTES));
    let claude_wk = record
        .quota
        .get(BUCKET_CLAUDE_WEEKLY)
        .and_then(|bucket| bucket_to_window(bucket, WEEK_MINUTES));

    if gem_5h.is_none() && gem_wk.is_none() {
        return Err(AppServerError::Rpc {
            method: "gemini/quota",
            message: "Gemini quota file contained no recognizable rate-limit windows".into(),
        });
    }

    let claude_quotas = (claude_5h.is_some() || claude_wk.is_some())
        .then_some(SecondaryQuotas { five_hour: claude_5h, weekly: claude_wk });

    Ok(QuotaSnapshot {
        weekly: gem_wk,
        session: gem_5h,
        account: AccountSummary {
            plan_type: record.plan_tier.clone(),
            claude_quotas,
            ..AccountSummary::default()
        },
        fetched_at: record.updated_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    fn sample_statusline_json() -> Vec<u8> {
        serde_json::to_vec(&json!({
            "quota": {
                "3p-5h": {"remaining_fraction": 1, "reset_time": "1970-01-01T00:00:00Z", "reset_in_seconds": 0},
                "3p-weekly": {"remaining_fraction": 0.8851833, "reset_time": "2026-12-04T03:57:19Z", "reset_in_seconds": 340196},
                "gemini-5h": {"remaining_fraction": 0.9657054, "reset_time": "2026-11-30T06:33:03Z", "reset_in_seconds": 3943},
                "gemini-weekly": {"remaining_fraction": 0.9336942, "reset_time": "2026-12-03T10:16:10Z", "reset_in_seconds": 276527}
            },
            "plan_tier": "Google AI Ultra",
            "email": "User@Example.com"
        }))
        .unwrap()
    }

    #[test]
    fn parses_statusline_payload_and_hashes_email_without_plaintext() {
        let now = 1_796_000_000;
        let record = parse_statusline_payload(&sample_statusline_json(), now).unwrap();

        let serialized = serde_json::to_string(&record).unwrap();
        assert!(!serialized.to_ascii_lowercase().contains("user@example.com"));
        let key = record.account_key.as_deref().unwrap();
        assert!(key.starts_with("gemini:"));
        assert_eq!(key, hash_account_email("  user@example.com "));
        assert_eq!(record.plan_tier.as_deref(), Some("Google AI Ultra"));
        assert_eq!(record.updated_at, now);

        let snap = quota_snapshot_from_file(&record).unwrap();
        assert_eq!(snap.session.as_ref().unwrap().display_percent(), 97);
        assert_eq!(snap.weekly.as_ref().unwrap().display_percent(), 93);
        assert_eq!(snap.account.plan_type.as_deref(), Some("Google AI Ultra"));

        let claude = snap.account.claude_quotas.as_ref().unwrap();
        let claude_5h = claude.five_hour.as_ref().unwrap();
        assert_eq!(claude_5h.display_percent(), 100);
        assert_eq!(claude_5h.resets_at, None);
        assert!(claude_5h.is_unused(now));
        assert_eq!(claude.weekly.as_ref().unwrap().display_percent(), 89);
    }

    #[test]
    fn ignores_authenticating_frame_without_quota() {
        let raw = br#"{"status":"authenticating","email":"user@example.com"}"#;
        assert!(parse_statusline_payload(raw, 1_796_000_000).is_none());

        let empty_quota = br#"{"quota":{},"email":"user@example.com"}"#;
        assert!(parse_statusline_payload(empty_quota, 1_796_000_000).is_none());
    }

    #[test]
    fn throttles_identical_statusline_writes_within_30_seconds() {
        let suffix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("codex-status-bridge-throttle-{suffix}"));
        let path = dir.join("agy-quota.json");

        let base_now = 1_796_000_000;
        let first = parse_statusline_payload(&sample_statusline_json(), base_now).unwrap();
        assert!(write_statusline_quota_throttled(&path, &first, base_now).unwrap());

        // Same content 10s later -> skipped.
        let second = parse_statusline_payload(&sample_statusline_json(), base_now + 10).unwrap();
        assert!(!write_statusline_quota_throttled(&path, &second, base_now + 10).unwrap());

        // Same content 30s later -> written as heartbeat refresh, preserving content_changed_at.
        let third = parse_statusline_payload(&sample_statusline_json(), base_now + 30).unwrap();
        assert!(write_statusline_quota_throttled(&path, &third, base_now + 30).unwrap());
        let saved_third: StatusLineQuotaFile =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved_third.updated_at, base_now + 30);
        assert_eq!(saved_third.content_changed_at, Some(base_now));

        // Changed content 5s later -> written immediately and advances content_changed_at.
        let mut changed = third.clone();
        changed.updated_at = base_now + 35;
        changed.quota.get_mut(BUCKET_GEMINI_5H).unwrap().remaining_fraction = 0.5;
        assert!(write_statusline_quota_throttled(&path, &changed, base_now + 35).unwrap());
        let saved_changed: StatusLineQuotaFile =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved_changed.updated_at, base_now + 35);
        assert_eq!(saved_changed.content_changed_at, Some(base_now + 35));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn skips_non_numeric_bucket_without_dropping_valid_buckets() {
        let raw = serde_json::to_vec(&json!({
            "quota": {
                "3p-5h": {"remaining_fraction": "invalid"},
                "3p-weekly": {"remaining_fraction": null},
                "gemini-5h": {"remaining_fraction": 0.75},
                "gemini-weekly": {}
            },
            "email": "user@example.com"
        }))
        .unwrap();
        let record = parse_statusline_payload(&raw, 1_796_000_000).unwrap();
        assert!(record.quota.contains_key(BUCKET_GEMINI_5H));
        assert_eq!(record.quota[BUCKET_GEMINI_WEEKLY].remaining_fraction, 0.0);
        assert!(!record.quota.contains_key(BUCKET_CLAUDE_5H));
        assert!(!record.quota.contains_key(BUCKET_CLAUDE_WEEKLY));
    }

    #[test]
    fn rejects_future_clock_skew_and_oversized_quota_files_and_accepts_legacy_format() {
        let suffix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("codex-status-gemini-p28-{suffix}"));
        let path = dir.join("agy-quota.json");
        let now = 1_796_000_000;
        let running = GeminiHostStatus::Running { started_at: Instant::now() };

        // Legacy file without `content_changed_at` remains readable.
        fs::create_dir_all(&dir).unwrap();
        let legacy = json!({
            "account_key": "gemini:abc",
            "plan_tier": "Google AI Pro",
            "quota": {
                "gemini-5h": {"remaining_fraction": 0.8}
            },
            "updated_at": now
        });
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert!(fetch_at(&path, running, now + 10).is_ok());

        // Timestamp far in the future (> 300s) is rejected as stale.
        let future = json!({
            "account_key": "gemini:abc",
            "quota": {
                "gemini-5h": {"remaining_fraction": 0.8}
            },
            "updated_at": now + MAX_FUTURE_CLOCK_SKEW_SECS + 1
        });
        fs::write(&path, serde_json::to_vec(&future).unwrap()).unwrap();
        let err = fetch_at(&path, running, now).unwrap_err();
        assert!(err.error.to_string().to_ascii_lowercase().contains("stale"));

        // Oversized file is rejected by bounded read.
        fs::write(&path, vec![b' '; (MAX_QUOTA_FILE_BYTES + 16) as usize]).unwrap();
        let err = fetch_at(&path, running, now).unwrap_err();
        assert!(err.error.to_string().to_ascii_lowercase().contains("size limit"));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn fetch_reports_stopped_not_installed_waiting_and_stale_states() {
        let suffix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("codex-status-gemini-fetch-{suffix}"));
        let path = dir.join("agy-quota.json");
        let now = 1_796_000_000;

        let err = fetch_at(&path, GeminiHostStatus::NotInstalled, now).unwrap_err();
        assert!(err.error.to_string().to_ascii_lowercase().contains("not installed"));

        let err = fetch_at(&path, GeminiHostStatus::Stopped, now).unwrap_err();
        assert!(err.error.to_string().to_ascii_lowercase().contains("stopped"));

        let running = GeminiHostStatus::Running { started_at: Instant::now() };
        let err = fetch_at(&path, running, now).unwrap_err();
        assert!(err.error.to_string().to_ascii_lowercase().contains("waiting"));

        let record = parse_statusline_payload(&sample_statusline_json(), now).unwrap();
        write_statusline_quota_throttled(&path, &record, now).unwrap();

        let ok = fetch_at(&path, running, now + 60).unwrap();
        assert_eq!(ok.quota.session.as_ref().unwrap().display_percent(), 97);
        assert!(ok.account_key.as_deref().unwrap().starts_with("gemini:"));

        let stale = fetch_at(&path, running, now + QUOTA_STALE_SECS + 1).unwrap_err();
        assert!(stale.error.to_string().to_ascii_lowercase().contains("stale"));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn normalizes_windows_proxy_server_values() {
        assert_eq!(
            host::normalize_proxy_server("127.0.0.1:7897").as_deref(),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            host::normalize_proxy_server("http=127.0.0.1:8080;https=127.0.0.1:8443").as_deref(),
            Some("http://127.0.0.1:8443")
        );
        assert_eq!(
            host::normalize_proxy_server("PROXY 127.0.0.1:7897; DIRECT").as_deref(),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            host::normalize_proxy_server("SOCKS 127.0.0.1:7897; DIRECT").as_deref(),
            Some("socks5://127.0.0.1:7897")
        );
        assert_eq!(host::normalize_proxy_server("DIRECT"), None);
    }

    #[test]
    #[ignore = "explicit opt-in only: spawns hidden ConPTY agy.exe and verifies statusLine bridge end-to-end"]
    fn live_conpty_statusline_bridge_smoke_test() {
        assert_eq!(std::env::var("CODEX_STATUS_CONPTY_SMOKE").as_deref(), Ok("1"));
        let bridge_exe = std::env::var("CODEX_STATUS_BRIDGE_EXE")
            .map(std::path::PathBuf::from)
            .expect("CODEX_STATUS_BRIDGE_EXE must point to built codex-status.exe");
        assert!(bridge_exe.is_file(), "bridge exe missing: {}", bridge_exe.display());

        let suffix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("codex-status-conpty-smoke-{suffix}"));
        let config = AgyHostConfig {
            workspace_dir: dir.join("agy-workspace"),
            settings_path: dir.join("agy-statusline-settings.json"),
            quota_path: dir.join("agy-quota.json"),
            bridge_exe,
        };

        let mut host = GeminiHost::new(config.clone());
        host.start().expect("start ConPTY agy host");
        let pid = host.pid().expect("hosted agy pid");
        assert!(host.is_running(), "hosted agy should be running");

        let deadline = Instant::now() + std::time::Duration::from_secs(25);
        let mut last_err = None;
        let mut snapshot = None;
        while Instant::now() < deadline {
            match fetch(&config.quota_path, host.status()) {
                Ok(snap) => {
                    snapshot = Some(snap);
                    break;
                }
                Err(err) => {
                    last_err = Some(err.error.to_string());
                    std::thread::sleep(std::time::Duration::from_millis(500));
                }
            }
        }

        let raw_json = fs::read_to_string(&config.quota_path).ok();
        let alive_at_end = host.is_running();
        let captured = host.captured_output_lossy();
        host.stop();
        assert!(!host.is_running(), "hosted agy (pid {pid}) should stop cleanly");
        let _ = fs::remove_dir_all(&dir);

        let snap = snapshot.unwrap_or_else(|| {
            let cleaned: String = captured
                .chars()
                .filter(|c| !c.is_control() || *c == '\n')
                .take(1500)
                .collect();
            panic!("ConPTY statusLine bridge did not produce quota within 25s; alive={alive_at_end}, last_err={last_err:?}, raw_json={raw_json:?}, pty_out={cleaned:?}")
        });
        let raw_text = raw_json.expect("agy-quota.json content");
        println!("CONPTY_SMOKE_PID={pid}");
        println!("CONPTY_SMOKE_QUOTA_JSON={raw_text}");
        assert!(!raw_text.contains('@'), "quota json must not contain plaintext email");
        let claude = snap.quota.account.claude_quotas.expect("Claude quota group");
        assert!(snap.quota.session.is_some(), "missing Gemini 5h quota");
        assert!(snap.quota.weekly.is_some(), "missing Gemini weekly quota");
        assert!(claude.five_hour.is_some(), "missing Claude 5h quota");
        assert!(claude.weekly.is_some(), "missing Claude weekly quota");
        assert!(
            snap.account_key.as_deref().is_some_and(|k| k.starts_with("gemini:")),
            "missing hashed account_key"
        );
    }

    #[test]
    #[ignore = "explicit opt-in only: verifies ResizePseudoConsole nudge refreshes agy-quota.json with zero network requests"]
    fn live_conpty_nudge_statusline_refreshes_without_network() {
        assert_eq!(std::env::var("CODEX_STATUS_CONPTY_NUDGE_TEST").as_deref(), Ok("1"));
        let bridge_exe = std::env::var("CODEX_STATUS_BRIDGE_EXE")
            .map(std::path::PathBuf::from)
            .expect("CODEX_STATUS_BRIDGE_EXE must point to built codex-status.exe");
        assert!(bridge_exe.is_file(), "bridge exe missing: {}", bridge_exe.display());

        let suffix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("codex-status-conpty-nudge-{suffix}"));
        let config = AgyHostConfig {
            workspace_dir: dir.join("agy-workspace"),
            settings_path: dir.join("agy-statusline-settings.json"),
            quota_path: dir.join("agy-quota.json"),
            bridge_exe,
        };

        let mut host = GeminiHost::new(config.clone());
        host.start().expect("start ConPTY agy host");
        let pid = host.pid().expect("hosted agy pid");
        println!("CONPTY_NUDGE_PID={pid}");

        // 1. Wait for initial statusLine frame (t1).
        let init_deadline = Instant::now() + std::time::Duration::from_secs(30);
        let mut t1 = None;
        while Instant::now() < init_deadline {
            if let Some(ts) = read_quota_updated_at(&config.quota_path) {
                t1 = Some(ts);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        let Some(t1) = t1 else {
            host.stop();
            let _ = fs::remove_dir_all(&dir);
            panic!("initial agy-quota.json was not written within 30s");
        };
        println!("CONPTY_NUDGE_T1={t1}");

        // 2. Sleep 35s so any post-init burst settles and we are past the 30s bridge write throttle.
        std::thread::sleep(std::time::Duration::from_secs(35));
        let t_before_nudge = read_quota_updated_at(&config.quota_path)
            .expect("agy-quota.json should still exist before nudge");
        let now_before_nudge = Utc::now().timestamp();
        // Ensure we are strictly past the 30s throttle from the latest pre-nudge write.
        if now_before_nudge - t_before_nudge < BRIDGE_WRITE_THROTTLE_SECS + 2 {
            let extra =
                (BRIDGE_WRITE_THROTTLE_SECS + 2 - (now_before_nudge - t_before_nudge)) as u64;
            std::thread::sleep(std::time::Duration::from_secs(extra));
        }
        let t_before_nudge = read_quota_updated_at(&config.quota_path)
            .expect("agy-quota.json should exist right before nudge");
        let nudge_ts = Utc::now().timestamp();
        let before_nudge_utc = Utc::now().to_rfc3339();
        println!("CONPTY_NUDGE_T1_SETTLED={t_before_nudge}");
        println!("CONPTY_NUDGE_TRIGGER_TS={nudge_ts}");
        println!("CONPTY_NUDGE_TRIGGER_UTC={before_nudge_utc}");

        // 3. Single alternating ResizePseudoConsole nudge (120 -> 121 cols).
        host.nudge_statusline().expect("nudge_statusline should succeed");

        // 4. Verify updated_at strictly advances to >= nudge_ts within 10s.
        let nudge_deadline = Instant::now() + std::time::Duration::from_secs(10);
        let mut t2 = None;
        while Instant::now() < nudge_deadline {
            if let Some(ts) = read_quota_updated_at(&config.quota_path)
                && ts > t_before_nudge
                && ts >= nudge_ts
            {
                t2 = Some(ts);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        let raw_after = fs::read_to_string(&config.quota_path).ok();
        host.stop();
        assert!(!host.is_running(), "hosted agy (pid {pid}) should stop cleanly");
        let _ = fs::remove_dir_all(&dir);

        let t2 = t2.unwrap_or_else(|| {
            panic!("nudge_statusline did not advance updated_at beyond t1={t_before_nudge} (nudge_ts={nudge_ts}); raw={raw_after:?}")
        });
        println!("CONPTY_NUDGE_T2={t2}");
        println!("CONPTY_NUDGE_DELTA_SECS={}", t2 - t_before_nudge);
        println!("CONPTY_NUDGE_QUOTA_JSON={}", raw_after.unwrap_or_default());
        assert!(t2 > t_before_nudge);
        assert!(t2 >= nudge_ts);
    }
}
