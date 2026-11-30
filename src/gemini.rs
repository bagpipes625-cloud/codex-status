//! Local-only Gemini / Claude quota reader backed by a ConPTY-hosted `agy.exe`
//! session and the official `statusLine` command bridge.

pub mod host;

use crate::app_server::{AppServerError, AppServerFailure, AppServerSnapshot};
use crate::model::{
    AccountSummary, QuotaSnapshot, QuotaWindow, SESSION_MINUTES, SecondaryQuotas, WEEK_MINUTES,
};
use crate::settings::write_json_atomic;
use crate::winutil::JitterRng;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

pub use host::{AgyHostConfig, GeminiHost, GeminiHostStatus, HostError, resolve_agy_binary};

const MAX_BRIDGE_STDIN_BYTES: usize = 256 * 1024;
const MAX_QUOTA_FILE_BYTES: u64 = 256 * 1024;
const BRIDGE_WRITE_THROTTLE_SECS: i64 = 30;
pub const MAX_FUTURE_CLOCK_SKEW_SECS: i64 = 300;
pub const ACTIVITY_BUFFER_MIN_SECS: u64 = 15;
pub const ACTIVITY_BUFFER_MAX_SECS: u64 = 45;
pub const ACTIVITY_COOLDOWN_MIN_SECS: u64 = 8 * 60;
pub const ACTIVITY_COOLDOWN_MAX_SECS: u64 = 14 * 60;
pub const MANUAL_REFRESH_MIN_COOLDOWN_SECS: u64 = 30;
pub const UNRESPONSIVE_LIMIT: u8 = 3;

const ORCA_ACTIVITY_SIGNAL_FILES: [&str; 3] =
    ["conversation_summaries.db-wal", "conversation_summaries.db", "jetbox_summaries_proto.pb"];

/// Pure read-only check of Orca/agy conversation activity files under
/// `%USERPROFILE%\.gemini\antigravity-cli\`. Only reads file metadata (`modified()`),
/// never opens or locks SQLite files, and quietly returns `None` if absent.
pub fn detect_orca_activity_mtime() -> Option<SystemTime> {
    let profile = std::env::var_os("USERPROFILE")?;
    let dir = PathBuf::from(profile).join(".gemini").join("antigravity-cli");
    detect_activity_mtime_in(&dir)
}

pub fn detect_activity_mtime_in(dir: &Path) -> Option<SystemTime> {
    ORCA_ACTIVITY_SIGNAL_FILES
        .iter()
        .filter_map(|name| fs::metadata(dir.join(name)).and_then(|m| m.modified()).ok())
        .max()
}

/// De-mechanized activity-driven `/usage` refresh scheduler.
///
/// - Zero unattended heartbeat: never auto-refreshes without observed conversation activity.
/// - Anchored random buffer delay (`15..=45s`) from the first observed activity so continuous
///   multi-agent activity cannot starve automatic refreshes.
/// - Random cooldown (`8..=14 min`, `480..=840s`) between automatic `/usage` refreshes.
/// - Manual refresh requires the host's initial statusLine frame (`updated_at >= host_started_unix`)
///   or a 30s post-start fallback (in case a `<30s` fast restart with unchanged quota is skipped
///   by the 30s bridge write throttle), and enforces a `30s` minimum cooldown aligned with the
///   bridge write throttle.
#[derive(Debug, Clone)]
pub struct ActivityRefreshScheduler {
    rng: JitterRng,
    host_started_at: Option<Instant>,
    host_started_unix: Option<i64>,
    initial_frame_ready: bool,
    last_seen_activity: Option<SystemTime>,
    pending_due_at: Option<Instant>,
    cooldown_until: Option<Instant>,
    manual_cooldown_until: Option<Instant>,
    last_observed_updated_at: Option<i64>,
    pending_baseline_updated_at: Option<i64>,
    consecutive_unresponsive: u8,
    unresponsive_warned: bool,
}

impl Default for ActivityRefreshScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl ActivityRefreshScheduler {
    pub fn new() -> Self {
        Self::from_rng(JitterRng::new())
    }

    #[cfg(test)]
    pub fn with_seed(seed: u64) -> Self {
        Self::from_rng(JitterRng::from_seed(seed))
    }

    fn from_rng(rng: JitterRng) -> Self {
        Self {
            rng,
            host_started_at: None,
            host_started_unix: None,
            initial_frame_ready: false,
            last_seen_activity: None,
            pending_due_at: None,
            cooldown_until: None,
            manual_cooldown_until: None,
            last_observed_updated_at: None,
            pending_baseline_updated_at: None,
            consecutive_unresponsive: 0,
            unresponsive_warned: false,
        }
    }

    fn next_range_secs(&mut self, min_secs: u64, max_secs: u64) -> Duration {
        Duration::from_secs(self.rng.next_range_inclusive(min_secs, max_secs))
    }

    pub fn reset(&mut self) {
        self.host_started_at = None;
        self.host_started_unix = None;
        self.initial_frame_ready = false;
        self.last_seen_activity = None;
        self.pending_due_at = None;
        self.cooldown_until = None;
        self.manual_cooldown_until = None;
        self.last_observed_updated_at = None;
        self.pending_baseline_updated_at = None;
        self.consecutive_unresponsive = 0;
        self.unresponsive_warned = false;
    }

    pub fn on_host_started(
        &mut self,
        now: Instant,
        host_started_unix: i64,
        initial_activity: Option<SystemTime>,
    ) {
        self.reset();
        self.host_started_at = Some(now);
        self.host_started_unix = Some(host_started_unix);
        self.last_seen_activity = initial_activity;
        let cooldown = self.next_range_secs(ACTIVITY_COOLDOWN_MIN_SECS, ACTIVITY_COOLDOWN_MAX_SECS);
        self.cooldown_until = Some(now + cooldown);
        self.manual_cooldown_until =
            Some(now + Duration::from_secs(MANUAL_REFRESH_MIN_COOLDOWN_SECS));
    }

    /// Observes the latest Orca conversation activity timestamp.
    /// Returns `true` when new activity was detected and scheduled.
    pub fn observe_activity(&mut self, now: Instant, activity_mtime: Option<SystemTime>) -> bool {
        let Some(mtime) = activity_mtime else {
            return false;
        };
        if self.last_seen_activity.is_some_and(|prev| mtime <= prev) {
            return false;
        }
        self.last_seen_activity = Some(mtime);
        self.schedule_buffered_refresh(now);
        true
    }

    /// Anchors a pending refresh after a random `15..=45s` buffer (respecting any active
    /// cooldown) on the first observed activity without pushing it out on subsequent events.
    fn schedule_buffered_refresh(&mut self, now: Instant) {
        let earliest = self.cooldown_until.map_or(now, |c| c.max(now));
        self.pending_due_at = Some(match self.pending_due_at {
            Some(existing) => existing.max(earliest),
            None => {
                let buffer =
                    self.next_range_secs(ACTIVITY_BUFFER_MIN_SECS, ACTIVITY_BUFFER_MAX_SECS);
                earliest + buffer
            }
        });
    }

    pub fn is_tui_ready(&self, now: Instant) -> bool {
        self.initial_frame_ready
            || self.host_started_at.is_some_and(|started| {
                now.saturating_duration_since(started)
                    >= Duration::from_secs(MANUAL_REFRESH_MIN_COOLDOWN_SECS)
            })
    }

    pub fn should_trigger_activity_refresh(&self, now: Instant) -> bool {
        self.is_tui_ready(now)
            && self.pending_due_at.is_some_and(|due| now >= due)
            && self.cooldown_until.is_none_or(|c| now >= c)
    }

    pub fn can_trigger_manual_refresh(&self, now: Instant) -> bool {
        self.is_tui_ready(now) && self.manual_cooldown_until.is_none_or(|c| now >= c)
    }

    pub fn observe_quota_updated_at(&mut self, updated_at: Option<i64>) {
        let Some(current) = updated_at else {
            return;
        };
        if self.host_started_unix.is_some_and(|started| current >= started) {
            self.initial_frame_ready = true;
        }
        let advanced_pending =
            self.pending_baseline_updated_at.is_some_and(|baseline| current > baseline);
        let advanced_observed = match self.last_observed_updated_at {
            Some(prev) => current > prev,
            None => self.consecutive_unresponsive > 0 && current > 0,
        };
        if self.last_observed_updated_at.is_none_or(|prev| current > prev) {
            self.last_observed_updated_at = Some(current);
        }
        if advanced_pending || advanced_observed {
            if advanced_pending {
                self.pending_baseline_updated_at = None;
            }
            self.consecutive_unresponsive = 0;
            self.unresponsive_warned = false;
        }
    }

    fn record_unresponsive_strike(&mut self) -> bool {
        self.consecutive_unresponsive = self.consecutive_unresponsive.saturating_add(1);
        if self.consecutive_unresponsive >= UNRESPONSIVE_LIMIT && !self.unresponsive_warned {
            self.unresponsive_warned = true;
            true
        } else {
            false
        }
    }

    /// Records that a `/usage` refresh was dispatched. Resets the next random cooldown and
    /// returns `true` if this attempt newly crossed the 3-strike unresponsive threshold.
    pub fn record_refresh_triggered(
        &mut self,
        now: Instant,
        baseline_updated_at: Option<i64>,
    ) -> bool {
        let newly_unresponsive = if self.pending_baseline_updated_at.is_some() {
            self.record_unresponsive_strike()
        } else {
            false
        };
        if let Some(ts) = baseline_updated_at
            && self.last_observed_updated_at.is_none_or(|prev| ts > prev)
        {
            self.last_observed_updated_at = Some(ts);
        }
        self.pending_due_at = None;
        let cooldown = self.next_range_secs(ACTIVITY_COOLDOWN_MIN_SECS, ACTIVITY_COOLDOWN_MAX_SECS);
        self.cooldown_until = Some(now + cooldown);
        self.manual_cooldown_until =
            Some(now + Duration::from_secs(MANUAL_REFRESH_MIN_COOLDOWN_SECS));
        self.pending_baseline_updated_at = Some(baseline_updated_at.unwrap_or(0));
        newly_unresponsive
    }

    pub fn record_sync_window_expired(&mut self, current_updated_at: Option<i64>) -> bool {
        self.observe_quota_updated_at(current_updated_at);
        if self.pending_baseline_updated_at.take().is_some() {
            return self.record_unresponsive_strike();
        }
        false
    }

    pub fn has_pending_sync(&self) -> bool {
        self.pending_baseline_updated_at.is_some()
    }

    pub fn is_unresponsive(&self) -> bool {
        self.consecutive_unresponsive >= UNRESPONSIVE_LIMIT
    }
}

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

    if record.updated_at > now.saturating_add(MAX_FUTURE_CLOCK_SKEW_SECS) {
        return Err(failure(
            "Built-in agy quota data is stale; restart built-in agy from the tray menu",
        ));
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

fn bucket_to_window(bucket: &StatusLineBucket, window_minutes: u64) -> Option<QuotaWindow> {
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
    fn fetch_reports_stopped_not_installed_waiting_and_stays_valid_while_idle() {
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

        // Long idle (e.g. 6 hours without new activity) must remain valid while host is alive.
        // At now + 6h, gemini-5h (reset ~1h after now) has expired and rolls locally to 100%/unused,
        // while gemini-weekly (reset days later) stays at 93%.
        let idle_ok = fetch_at(&path, running, now + 6 * 3600).unwrap();
        let rolled_5h = idle_ok.quota.session.as_ref().unwrap();
        assert_eq!(rolled_5h.display_percent(), 100);
        assert_eq!(rolled_5h.resets_at, None);
        assert!(rolled_5h.is_unused(now + 6 * 3600));
        assert_eq!(idle_ok.quota.weekly.as_ref().unwrap().display_percent(), 93);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn roll_expired_windows_locally_resets_only_crossed_5h_or_weekly_windows() {
        use crate::model::{DisplayState, QuotaKind};

        let base_now = 1_796_000_000;
        let reset_5h = base_now + 3_600;
        let reset_wk = base_now + 86_400;
        let make_window = |used: f64, mins: u64, reset: Option<i64>| QuotaWindow {
            used_percent: used,
            remaining_percent: 100.0 - used,
            window_minutes: mins,
            resets_at: reset,
        };

        // Case 1: 5H expires while weekly is still active -> only 5H rolls to 100% / unused.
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
        // Second call at same timestamp is idempotent.
        assert!(!roll_expired_windows_to_unused(&mut snap, reset_5h));

        let g5 = snap.session.as_ref().unwrap();
        assert_eq!(g5.display_percent(), 100);
        assert_eq!(g5.used_percent, 0.0);
        assert_eq!(g5.resets_at, None);
        assert!(g5.is_unused(reset_5h));

        let gwk = snap.weekly.as_ref().unwrap();
        assert_eq!(gwk.display_percent(), 80);
        assert_eq!(gwk.resets_at, Some(reset_wk));

        let claude = snap.account.claude_quotas.as_ref().unwrap();
        let c5 = claude.five_hour.as_ref().unwrap();
        assert_eq!(c5.display_percent(), 100);
        assert_eq!(c5.resets_at, None);
        assert!(c5.is_unused(reset_5h));
        let cwk = claude.weekly.as_ref().unwrap();
        assert_eq!(cwk.display_percent(), 85);
        assert_eq!(cwk.resets_at, Some(reset_wk));

        // Live DisplayState exposes the rolled 5H window as 100% (never `--`).
        let live = DisplayState::live(snap.clone());
        assert_eq!(live.quota_percent(QuotaKind::FiveHour), Some(100));
        assert_eq!(live.quota_percent(QuotaKind::Weekly), Some(80));

        // Case 2: Weekly expires while 5H is active -> only weekly rolls to 100% / unused.
        let mut snap_wk_only = QuotaSnapshot {
            session: Some(make_window(25.0, SESSION_MINUTES, Some(reset_wk + 7_200))),
            weekly: Some(make_window(50.0, WEEK_MINUTES, Some(reset_wk))),
            account: AccountSummary {
                claude_quotas: Some(SecondaryQuotas {
                    five_hour: Some(make_window(10.0, SESSION_MINUTES, Some(reset_wk + 7_200))),
                    weekly: Some(make_window(60.0, WEEK_MINUTES, Some(reset_wk))),
                }),
                ..AccountSummary::default()
            },
            fetched_at: base_now,
        };
        assert!(roll_expired_windows_to_unused(&mut snap_wk_only, reset_wk));
        assert_eq!(snap_wk_only.session.as_ref().unwrap().display_percent(), 75);
        assert_eq!(snap_wk_only.session.as_ref().unwrap().resets_at, Some(reset_wk + 7_200));
        assert_eq!(snap_wk_only.weekly.as_ref().unwrap().display_percent(), 100);
        assert_eq!(snap_wk_only.weekly.as_ref().unwrap().resets_at, None);
        let c = snap_wk_only.account.claude_quotas.as_ref().unwrap();
        assert_eq!(c.five_hour.as_ref().unwrap().display_percent(), 90);
        assert_eq!(c.weekly.as_ref().unwrap().display_percent(), 100);
        assert_eq!(c.weekly.as_ref().unwrap().resets_at, None);
    }

    #[test]
    fn activity_detector_reads_latest_mtime_and_handles_missing_dir() {
        let suffix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let missing = std::env::temp_dir().join(format!("codex-status-missing-orca-{suffix}"));
        assert!(detect_activity_mtime_in(&missing).is_none());

        let dir = std::env::temp_dir().join(format!("codex-status-orca-activity-{suffix}"));
        fs::create_dir_all(&dir).unwrap();
        assert!(detect_activity_mtime_in(&dir).is_none());

        fs::write(dir.join("unrelated.txt"), b"x").unwrap();
        assert!(detect_activity_mtime_in(&dir).is_none());

        fs::write(dir.join("conversation_summaries.db"), b"db").unwrap();
        let first = detect_activity_mtime_in(&dir).expect("db mtime");
        std::thread::sleep(Duration::from_millis(20));
        fs::write(dir.join("jetbox_summaries_proto.pb"), b"pb").unwrap();
        let second = detect_activity_mtime_in(&dir).expect("pb mtime");
        assert!(second >= first);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn activity_scheduler_has_zero_idle_heartbeat_and_enforces_random_buffer_and_cooldown() {
        let start = Instant::now();
        let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut sched = ActivityRefreshScheduler::with_seed(42);
        sched.on_host_started(start, 1_000, Some(t0));

        // Zero unattended heartbeat: hours of idle with unchanged activity never trigger.
        assert!(!sched.observe_activity(start + Duration::from_secs(3600), Some(t0)));
        assert!(!sched.should_trigger_activity_refresh(start + Duration::from_secs(3600)));

        // New activity during initial cooldown (8..=14 min) is queued, not triggered immediately.
        let t1 = t0 + Duration::from_secs(10);
        assert!(sched.observe_activity(start + Duration::from_secs(10), Some(t1)));
        assert!(!sched.should_trigger_activity_refresh(start + Duration::from_secs(60)));
        assert!(!sched.should_trigger_activity_refresh(start + Duration::from_secs(479)));

        // Eventually triggers once after cooldown (<= 840s) + buffer (<= 45s).
        let due_check =
            start + Duration::from_secs(ACTIVITY_COOLDOWN_MAX_SECS + ACTIVITY_BUFFER_MAX_SECS);
        assert!(sched.should_trigger_activity_refresh(due_check));
        assert!(!sched.record_refresh_triggered(due_check, Some(1_000)));
        sched.observe_quota_updated_at(Some(1_900));
        assert!(!sched.has_pending_sync());

        // After cooldown expires, new activity waits for random 15..=45s buffer.
        let after_cd = due_check + Duration::from_secs(ACTIVITY_COOLDOWN_MAX_SECS + 10);
        let t2 = t1 + Duration::from_secs(1000);
        assert!(sched.observe_activity(after_cd, Some(t2)));
        assert!(!sched.should_trigger_activity_refresh(after_cd + Duration::from_secs(14)));
        assert!(sched.should_trigger_activity_refresh(after_cd + Duration::from_secs(45)));
    }

    #[test]
    fn activity_scheduler_does_not_starve_under_continuous_10s_activity() {
        let start = Instant::now();
        let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut sched = ActivityRefreshScheduler::with_seed(7);
        sched.on_host_started(start, 1_000, Some(t0));
        sched.observe_quota_updated_at(Some(1_000));

        // Simulate continuous activity every 10s; refresh must still fire once cooldown + buffer
        // elapses rather than being pushed out indefinitely.
        let mut triggered_at = None;
        for step in 1_u64..=120 {
            let now = start + Duration::from_secs(step * 10);
            let mtime = t0 + Duration::from_secs(step * 10);
            sched.observe_activity(now, Some(mtime));
            if sched.should_trigger_activity_refresh(now) {
                triggered_at = Some(step * 10);
                let _ = sched.record_refresh_triggered(now, Some(1_000));
                sched.observe_quota_updated_at(Some(1_000 + step as i64 * 10));
                break;
            }
        }
        let first_trigger = triggered_at.expect("continuous 10s activity must not starve refresh");
        assert!(
            first_trigger >= ACTIVITY_COOLDOWN_MIN_SECS,
            "must respect minimum cooldown: {first_trigger}s"
        );
        assert!(
            first_trigger <= ACTIVITY_COOLDOWN_MAX_SECS + ACTIVITY_BUFFER_MAX_SECS + 10,
            "must fire promptly once cooldown + buffer expires: {first_trigger}s"
        );

        // After the next cooldown expires, continuous 10s activity triggers within <= 45s (+10s step).
        let post_cd_start =
            start + Duration::from_secs(first_trigger + ACTIVITY_COOLDOWN_MAX_SECS + 20);
        let mut second_trigger_offset = None;
        for step in 0_u64..=10 {
            let now = post_cd_start + Duration::from_secs(step * 10);
            let mtime = t0 + Duration::from_secs(10_000 + step * 10);
            sched.observe_activity(now, Some(mtime));
            if sched.should_trigger_activity_refresh(now) {
                second_trigger_offset = Some(step * 10);
                break;
            }
        }
        let offset = second_trigger_offset.expect("post-cooldown continuous activity must fire");
        assert!((ACTIVITY_BUFFER_MIN_SECS..=ACTIVITY_BUFFER_MAX_SECS + 10).contains(&offset));
    }

    #[test]
    fn activity_scheduler_requires_tui_ready_manual_cooldown_and_recovers_after_unresponsive() {
        let start = Instant::now();
        let host_started_unix = 1_000;
        let mut sched = ActivityRefreshScheduler::with_seed(99);
        sched.on_host_started(start, host_started_unix, None);

        // Before initial statusLine frame (`updated_at >= host_started_unix`), TUI readiness is
        // gated during the first 30s after startup, and stale pre-start timestamps do not unlock
        // it early.
        assert!(!sched.is_tui_ready(start));
        assert!(!sched.is_tui_ready(start + Duration::from_secs(29)));
        assert!(!sched.can_trigger_manual_refresh(start + Duration::from_secs(29)));
        sched.observe_quota_updated_at(Some(host_started_unix - 1));
        assert!(!sched.is_tui_ready(start + Duration::from_secs(29)));
        assert!(!sched.can_trigger_manual_refresh(start + Duration::from_secs(29)));

        // First fresh frame unlocks TUI readiness immediately, still respecting the 30s manual cooldown.
        sched.observe_quota_updated_at(Some(host_started_unix));
        assert!(sched.is_tui_ready(start + Duration::from_secs(5)));
        assert!(!sched.can_trigger_manual_refresh(start + Duration::from_secs(29)));
        assert!(sched.can_trigger_manual_refresh(start + Duration::from_secs(30)));

        // Strike 1
        let t1 = start + Duration::from_secs(30);
        assert!(!sched.record_refresh_triggered(t1, Some(1_000)));
        assert!(!sched.can_trigger_manual_refresh(t1 + Duration::from_secs(10)));
        assert!(!sched.record_sync_window_expired(Some(1_000)));
        assert!(!sched.is_unresponsive());

        // Strike 2
        let t2 = t1 + Duration::from_secs(35);
        assert!(sched.can_trigger_manual_refresh(t2));
        assert!(!sched.record_refresh_triggered(t2, Some(1_000)));
        assert!(!sched.record_sync_window_expired(Some(1_000)));
        assert!(!sched.is_unresponsive());

        // Strike 3 -> warns once, and `pending_baseline_updated_at` is consumed by `take()`.
        let t3 = t2 + Duration::from_secs(35);
        assert!(!sched.record_refresh_triggered(t3, Some(1_000)));
        assert!(sched.record_sync_window_expired(Some(1_000)));
        assert!(sched.is_unresponsive());
        assert!(!sched.has_pending_sync());

        // Unchanged updated_at keeps unresponsive state.
        sched.observe_quota_updated_at(Some(1_000));
        assert!(sched.is_unresponsive());

        // Passive recovery: advancing updated_at unconditionally clears unresponsive state even
        // when `pending_baseline_updated_at` is `None`.
        sched.observe_quota_updated_at(Some(1_200));
        assert!(!sched.is_unresponsive());
    }

    #[test]
    fn activity_scheduler_fast_restart_throttled_first_frame_unblocks_after_30s() {
        let suffix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("codex-status-fast-restart-{suffix}"));
        let path = dir.join("agy-quota.json");

        // Previous host wrote agy-quota.json at t = 1_796_000_000.
        let prev_write_unix = 1_796_000_000;
        let first = parse_statusline_payload(&sample_statusline_json(), prev_write_unix).unwrap();
        assert!(write_statusline_quota_throttled(&path, &first, prev_write_unix).unwrap());

        // Host restarts 10s later (< 30s) and emits an identical first frame at +12s; the 30s
        // bridge write throttle skips the write, leaving updated_at < host_started_unix.
        let host_started_unix = prev_write_unix + 10;
        let first_frame =
            parse_statusline_payload(&sample_statusline_json(), host_started_unix + 2).unwrap();
        assert!(
            !write_statusline_quota_throttled(&path, &first_frame, host_started_unix + 2).unwrap()
        );
        let observed_updated_at = read_quota_updated_at(&path);
        assert_eq!(observed_updated_at, Some(prev_write_unix));
        assert!(observed_updated_at.unwrap() < host_started_unix);

        let start = Instant::now();
        let t0 = UNIX_EPOCH + Duration::from_secs(1_796_000_000);
        let mut sched = ActivityRefreshScheduler::with_seed(123);
        sched.on_host_started(start, host_started_unix, Some(t0));
        sched.observe_quota_updated_at(observed_updated_at);

        // Before 30s post-start: TUI gate still protects against premature keystrokes.
        assert!(!sched.is_tui_ready(start));
        assert!(!sched.is_tui_ready(start + Duration::from_secs(29)));
        assert!(!sched.can_trigger_manual_refresh(start + Duration::from_secs(29)));
        assert!(!sched.should_trigger_activity_refresh(start + Duration::from_secs(29)));

        // At 30s post-start: fallback unlocks TUI readiness and manual refresh works.
        let at_30s = start + Duration::from_secs(MANUAL_REFRESH_MIN_COOLDOWN_SECS);
        assert!(sched.is_tui_ready(at_30s));
        assert!(sched.can_trigger_manual_refresh(at_30s));
        assert!(!sched.record_refresh_triggered(at_30s, observed_updated_at));
        assert!(!sched.can_trigger_manual_refresh(at_30s + Duration::from_secs(29)));
        assert!(sched.can_trigger_manual_refresh(at_30s + Duration::from_secs(30)));

        // Automatic activity refresh also works normally once cooldown + buffer elapse.
        let t1 = t0 + Duration::from_secs(40);
        assert!(sched.observe_activity(at_30s + Duration::from_secs(10), Some(t1)));
        let due_check =
            at_30s + Duration::from_secs(ACTIVITY_COOLDOWN_MAX_SECS + ACTIVITY_BUFFER_MAX_SECS);
        assert!(sched.is_tui_ready(due_check));
        assert!(sched.should_trigger_activity_refresh(due_check));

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
    #[ignore = "explicit opt-in only: verifies built-in /usage trigger refreshes agy-quota.json via doRefreshQuota with zero LLM tokens"]
    fn live_conpty_usage_refresh_triggers_quota_update() {
        assert_eq!(std::env::var("CODEX_STATUS_CONPTY_USAGE_TEST").as_deref(), Ok("1"));
        let bridge_exe = std::env::var("CODEX_STATUS_BRIDGE_EXE")
            .map(std::path::PathBuf::from)
            .expect("CODEX_STATUS_BRIDGE_EXE must point to built codex-status.exe");
        assert!(bridge_exe.is_file(), "bridge exe missing: {}", bridge_exe.display());

        let suffix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("codex-status-conpty-usage-{suffix}"));
        let config = AgyHostConfig {
            workspace_dir: dir.join("agy-workspace"),
            settings_path: dir.join("agy-statusline-settings.json"),
            quota_path: dir.join("agy-quota.json"),
            bridge_exe,
        };

        let mut host = GeminiHost::new(config.clone());
        host.start().expect("start ConPTY agy host");
        let pid = host.pid().expect("hosted agy pid");
        println!("CONPTY_USAGE_PID={pid}");

        // 1. Wait for initial statusLine frame (t1).
        let init_deadline = Instant::now() + Duration::from_secs(30);
        let mut t1 = None;
        while Instant::now() < init_deadline {
            if let Some(ts) = read_quota_updated_at(&config.quota_path) {
                t1 = Some(ts);
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        let Some(t1) = t1 else {
            host.stop();
            let _ = fs::remove_dir_all(&dir);
            panic!("initial agy-quota.json was not written within 30s");
        };
        println!("CONPTY_USAGE_T1={t1}");

        // 2. Sleep > 32s so any post-init burst settles and we are past the 30s bridge write throttle.
        std::thread::sleep(Duration::from_secs(33));
        let t_before_trigger = read_quota_updated_at(&config.quota_path)
            .expect("agy-quota.json should still exist before /usage");
        let now_before = Utc::now().timestamp();
        if now_before - t_before_trigger < BRIDGE_WRITE_THROTTLE_SECS + 2 {
            let extra = (BRIDGE_WRITE_THROTTLE_SECS + 2 - (now_before - t_before_trigger)) as u64;
            std::thread::sleep(Duration::from_secs(extra));
        }
        let t_before_trigger = read_quota_updated_at(&config.quota_path)
            .expect("agy-quota.json should exist right before /usage");
        let trigger_ts = Utc::now().timestamp();
        let trigger_utc = Utc::now().to_rfc3339();
        println!("CONPTY_USAGE_T1_SETTLED={t_before_trigger}");
        println!("CONPTY_USAGE_TRIGGER_TS={trigger_ts}");
        println!("CONPTY_USAGE_TRIGGER_UTC={trigger_utc}");

        // 3. Trigger built-in `/usage` + Esc sequence.
        let dispatched =
            host.trigger_usage_refresh().expect("trigger_usage_refresh should succeed");
        assert!(dispatched, "expected /usage refresh to be dispatched");

        // 4. Verify updated_at strictly advances to >= trigger_ts within 12s.
        let refresh_deadline = Instant::now() + Duration::from_secs(12);
        let mut t2 = None;
        while Instant::now() < refresh_deadline {
            if let Some(ts) = read_quota_updated_at(&config.quota_path)
                && ts > t_before_trigger
                && ts >= trigger_ts
            {
                t2 = Some(ts);
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        // Wait for the smart 1–3 s post-update dwell (or 8–12 s fallback) + trailing Esc to finish.
        let update_detected_at = Instant::now();
        let close_deadline = Instant::now() + Duration::from_secs(14);
        while host.is_usage_refresh_in_flight() && Instant::now() < close_deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        let close_after_update_ms = update_detected_at.elapsed().as_millis();
        println!("CONPTY_USAGE_CLOSE_AFTER_UPDATE_MS={close_after_update_ms}");
        assert!(
            !host.is_usage_refresh_in_flight(),
            "in-flight /usage + Esc sequence should complete before host stop"
        );
        let raw_after = fs::read_to_string(&config.quota_path).ok();
        let captured = host.captured_output_lossy();
        host.stop();
        assert!(!host.is_running(), "hosted agy (pid {pid}) should stop cleanly");
        let _ = fs::remove_dir_all(&dir);

        let t2 = t2.unwrap_or_else(|| {
            let cleaned: String = captured
                .chars()
                .filter(|c| !c.is_control() || *c == '\n')
                .take(1500)
                .collect();
            panic!("trigger_usage_refresh did not advance updated_at beyond t1={t_before_trigger} (trigger_ts={trigger_ts}); raw={raw_after:?}; pty_out={cleaned:?}")
        });
        println!("CONPTY_USAGE_T2={t2}");
        println!("CONPTY_USAGE_DELTA_SECS={}", t2 - t_before_trigger);
        println!("CONPTY_USAGE_QUOTA_JSON={}", raw_after.unwrap_or_default());
        assert!(t2 > t_before_trigger);
        assert!(t2 >= trigger_ts);
    }
}
