//! Local Gemini / Claude quota storage, activity-driven refresh scheduling, and
//! compliant short-lived headless `agy -p /usage --output-format json` fetching.

pub mod activity;
pub mod fetcher;

use crate::app_server::{AppServerError, AppServerFailure, AppServerSnapshot};
use crate::model::{
    AccountSummary, QuotaSnapshot, QuotaWindow, SESSION_MINUTES, SecondaryQuotas, WEEK_MINUTES,
};
use crate::settings::write_json_atomic;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::Path;

pub use activity::*;
pub use fetcher::{
    HeadlessFetchError, HeadlessFetchSuccess, MIN_SUPPORTED_AGY_VERSION, fetch_headless_and_save,
    is_supported_agy_version, parse_agy_semver, parse_headless_usage_output, resolve_agy_binary,
};

const MAX_QUOTA_FILE_BYTES: u64 = 256 * 1024;
pub const MAX_FUTURE_CLOCK_SKEW_SECS: i64 = 300;

pub(crate) const BUCKET_GEMINI_5H: &str = "gemini-5h";
pub(crate) const BUCKET_GEMINI_WEEKLY: &str = "gemini-weekly";
pub(crate) const BUCKET_CLAUDE_5H: &str = "3p-5h";
pub(crate) const BUCKET_CLAUDE_WEEKLY: &str = "3p-weekly";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuotaBucketRecord {
    pub remaining_fraction: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_time: Option<String>,
}

/// Persisted local quota cache (`%LOCALAPPDATA%\CodexStatus\agy-quota.json`).
/// Schema is intentionally kept backwards-compatible with v0.6.32 so existing caches load
/// immediately across upgrades.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CachedQuotaFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_tier: Option<String>,
    pub quota: BTreeMap<String, QuotaBucketRecord>,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_changed_at: Option<i64>,
}

impl CachedQuotaFile {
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
    let record: CachedQuotaFile = serde_json::from_slice(&bytes).ok()?;
    Some(record.updated_at)
}

pub fn hash_account_email(email: &str) -> String {
    let normalized = email.trim().to_ascii_lowercase();
    let digest = Sha256::digest(format!("gemini:{normalized}").as_bytes());
    format!("gemini:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

/// Atomically writes the local `agy-quota.json` cache, preserving `content_changed_at` when
/// quota values are unchanged.
pub fn write_cached_quota(output_path: &Path, record: &CachedQuotaFile) -> io::Result<()> {
    let mut to_write = record.clone();
    if let Ok(bytes) = read_bounded_file(output_path, MAX_QUOTA_FILE_BYTES)
        && let Ok(existing) = serde_json::from_slice::<CachedQuotaFile>(&bytes)
        && existing.has_same_content(&to_write)
    {
        to_write.content_changed_at = existing.content_changed_at.or(Some(existing.updated_at));
    } else {
        to_write.content_changed_at = Some(to_write.updated_at);
    }
    write_json_atomic(output_path, &to_write)
}

/// Pure local read-only Gemini/Claude quota cache load from `<app_data_dir>\agy-quota.json`.
pub fn load_cached_snapshot(quota_path: &Path) -> Result<AppServerSnapshot, AppServerFailure> {
    load_cached_snapshot_at(quota_path, Utc::now().timestamp())
}

pub fn load_cached_snapshot_at(
    quota_path: &Path,
    now: i64,
) -> Result<AppServerSnapshot, AppServerFailure> {
    let bytes = match read_bounded_file(quota_path, MAX_QUOTA_FILE_BYTES) {
        Ok(bytes) => bytes,
        Err(BoundedReadError::NotFound) => {
            return Err(failure("Waiting for Antigravity quota refresh"));
        }
        Err(BoundedReadError::TooLarge) => {
            return Err(failure("Local Antigravity quota file exceeded size limit"));
        }
        Err(BoundedReadError::Io) => {
            return Err(failure("Could not read local Antigravity quota file"));
        }
    };
    let record: CachedQuotaFile = serde_json::from_slice(&bytes)
        .map_err(|_| failure("Invalid local Antigravity quota file"))?;

    if record.updated_at > now.saturating_add(MAX_FUTURE_CLOCK_SKEW_SECS) {
        return Err(failure("Local Antigravity quota timestamp is in the future"));
    }

    let mut quota = quota_snapshot_from_file(&record).map_err(|error| AppServerFailure {
        error,
        account_key: record.account_key.clone(),
        token_usage: None,
    })?;
    roll_expired_windows_to_unused(&mut quota, now);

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

fn bucket_to_window(bucket: &QuotaBucketRecord, window_minutes: u64) -> Option<QuotaWindow> {
    if !bucket.remaining_fraction.is_finite() {
        return None;
    }
    let remaining_percent = bucket.remaining_fraction.clamp(0.0, 1.0) * 100.0;
    let used_percent = (100.0 - remaining_percent).clamp(0.0, 100.0);
    let resets_at = parse_reset_time_str(bucket.reset_time.as_deref());
    Some(QuotaWindow { used_percent, remaining_percent, window_minutes, resets_at })
}

fn roll_window_to_unused_if_expired(window: &mut QuotaWindow, now: i64) -> bool {
    if window.resets_at.is_some_and(|reset| reset <= now) {
        let already_clean = window.used_percent <= 0.0
            && window.remaining_percent >= 100.0
            && window.resets_at.is_none();
        if !already_clean {
            window.used_percent = 0.0;
            window.remaining_percent = 100.0;
            window.resets_at = None;
            return true;
        }
    }
    false
}

/// Locally rolls any expired (`resets_at <= now`) Gemini or Claude quota window back to
/// `100% / unused` (`resets_at = None`) without issuing any network or `/usage` request.
/// Active windows whose `resets_at` is still in the future are left untouched.
pub fn roll_expired_windows_to_unused(snapshot: &mut QuotaSnapshot, now: i64) -> bool {
    let mut changed = false;
    if let Some(ref mut session) = snapshot.session {
        changed |= roll_window_to_unused_if_expired(session, now);
    }
    if let Some(ref mut weekly) = snapshot.weekly {
        changed |= roll_window_to_unused_if_expired(weekly, now);
    }
    if let Some(ref mut claude) = snapshot.account.claude_quotas {
        if let Some(ref mut five_hour) = claude.five_hour {
            changed |= roll_window_to_unused_if_expired(five_hour, now);
        }
        if let Some(ref mut weekly) = claude.weekly {
            changed |= roll_window_to_unused_if_expired(weekly, now);
        }
    }
    changed
}

pub(crate) fn quota_snapshot_from_file(
    record: &CachedQuotaFile,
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
    use std::time::{SystemTime, UNIX_EPOCH};

    fn sample_cached_record(now: i64) -> CachedQuotaFile {
        let mut quota = BTreeMap::new();
        quota.insert(
            BUCKET_GEMINI_5H.to_owned(),
            QuotaBucketRecord {
                remaining_fraction: 0.9657054,
                reset_time: Some("2026-11-30T06:33:03Z".to_owned()),
            },
        );
        quota.insert(
            BUCKET_GEMINI_WEEKLY.to_owned(),
            QuotaBucketRecord {
                remaining_fraction: 0.9336942,
                reset_time: Some("2026-12-03T10:16:10Z".to_owned()),
            },
        );
        quota.insert(
            BUCKET_CLAUDE_5H.to_owned(),
            QuotaBucketRecord {
                remaining_fraction: 1.0,
                reset_time: Some("1970-01-01T00:00:00Z".to_owned()),
            },
        );
        quota.insert(
            BUCKET_CLAUDE_WEEKLY.to_owned(),
            QuotaBucketRecord {
                remaining_fraction: 0.8851833,
                reset_time: Some("2026-12-04T03:57:19Z".to_owned()),
            },
        );
        CachedQuotaFile {
            account_key: Some(hash_account_email("User@Example.com")),
            plan_tier: Some("Google AI Ultra".to_owned()),
            quota,
            updated_at: now,
            content_changed_at: Some(now),
        }
    }

    #[test]
    fn cached_quota_loads_rolls_expired_windows_and_rejects_future_clock() {
        let suffix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("codex-status-gemini-cache-{suffix}"));
        let path = dir.join("agy-quota.json");
        let now = 1_796_016_000; // 2026-11-30T05:20:00Z (before 5h reset at 06:33:03Z)

        let record = sample_cached_record(now);
        write_cached_quota(&path, &record).unwrap();
        assert_eq!(read_quota_updated_at(&path), Some(now));

        let loaded = load_cached_snapshot_at(&path, now).unwrap();
        assert_eq!(loaded.quota.session.as_ref().unwrap().display_percent(), 97);
        assert_eq!(loaded.quota.weekly.as_ref().unwrap().display_percent(), 93);
        let claude = loaded.quota.account.claude_quotas.as_ref().unwrap();
        assert_eq!(claude.five_hour.as_ref().unwrap().resets_at, None);

        // 6 hours later: 5h window crossed reset_time -> locally rolled to 100% / unused.
        let rolled = load_cached_snapshot_at(&path, now + 6 * 3600).unwrap();
        let rolled_5h = rolled.quota.session.as_ref().unwrap();
        assert_eq!(rolled_5h.display_percent(), 100);
        assert_eq!(rolled_5h.resets_at, None);
        assert!(rolled_5h.is_unused(now + 6 * 3600));
        assert_eq!(rolled.quota.weekly.as_ref().unwrap().display_percent(), 93);

        // Future timestamp beyond skew limit is rejected.
        assert!(load_cached_snapshot_at(&path, now - MAX_FUTURE_CLOCK_SKEW_SECS - 10).is_err());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn roll_expired_windows_locally_resets_only_crossed_5h_or_weekly_windows() {
        use crate::model::{DisplayState, QuotaKind};

        let base_now = Utc::now().timestamp();
        let reset_5h = base_now + 3_600;
        let reset_wk = base_now + 86_400;
        let make_window = |used: f64, mins: u64, reset: Option<i64>| QuotaWindow {
            used_percent: used,
            remaining_percent: 100.0 - used,
            window_minutes: mins,
            resets_at: reset,
        };

        let mut snap = QuotaSnapshot {
            session: Some(make_window(40.0, SESSION_MINUTES, Some(reset_5h))),
            weekly: Some(make_window(20.0, WEEK_MINUTES, Some(reset_wk))),
            account: AccountSummary {
                plan_type: Some("Google AI Ultra".to_owned()),
                claude_quotas: Some(SecondaryQuotas {
                    five_hour: Some(make_window(35.0, SESSION_MINUTES, Some(reset_5h))),
                    weekly: Some(make_window(15.0, WEEK_MINUTES, Some(reset_wk))),
                }),
                ..AccountSummary::default()
            },
            fetched_at: base_now,
        };

        assert!(!roll_expired_windows_to_unused(&mut snap, reset_5h - 1));
        assert!(roll_expired_windows_to_unused(&mut snap, reset_5h));
        assert!(!roll_expired_windows_to_unused(&mut snap, reset_5h));

        let g5 = snap.session.as_ref().unwrap();
        assert_eq!(g5.display_percent(), 100);
        assert_eq!(g5.resets_at, None);
        assert_eq!(snap.weekly.as_ref().unwrap().display_percent(), 80);

        let live = DisplayState::live(snap.clone());
        assert_eq!(live.quota_percent(QuotaKind::FiveHour), Some(100));
        assert_eq!(live.quota_percent(QuotaKind::Weekly), Some(80));
    }
}
