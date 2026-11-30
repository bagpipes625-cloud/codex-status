use crate::winutil::JitterRng;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gemini::{
        parse_statusline_payload, read_quota_updated_at, write_statusline_quota_throttled,
    };
    use serde_json::json;
    use std::time::UNIX_EPOCH;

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
}
