use crate::gemini::MAX_FUTURE_CLOCK_SKEW_SECS;
use crate::winutil::JitterRng;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

pub const ACTIVITY_BUFFER_MIN_SECS: u64 = 15;
pub const ACTIVITY_BUFFER_MAX_SECS: u64 = 45;
pub const ACTIVITY_COOLDOWN_MIN_SECS: u64 = 8 * 60;
pub const ACTIVITY_COOLDOWN_MAX_SECS: u64 = 14 * 60;
pub const MANUAL_REFRESH_MIN_COOLDOWN_SECS: u64 = 30;
pub const TUI_READY_FALLBACK_SECS: u64 = 30;
pub const UNRESPONSIVE_LIMIT: u8 = 3;

const TRANSCRIPT_PROBE_TOP_K: usize = 16;

/// Pure read-only check of agy/Orca conversation activity under
/// `%USERPROFILE%\.gemini\antigravity-cli\`.
///
/// Signals come exclusively from per-session files:
/// - `conversations/*.db-wal` (regular file with `len > 0`)
/// - `brain/<id>/.system_generated/logs/transcript.jsonl` (regular file) for the deduplicated
///   union of sessions that currently have a non-empty WAL and the top-K most recently modified
///   `conversations/<id>.db` entries (where `.db` mtime is used solely as a prefilter, never as
///   an activity signal).
///
/// Top-level summary files (`conversation_summaries.db*`, `jetbox_summaries_proto.pb`) and
/// `history.jsonl` are explicitly excluded to prevent self-triggering from host startup
/// reconciliation or `/usage` slash commands. Only reads file metadata (`modified()`), never
/// opens SQLite files or reads transcript contents, and quietly returns `None` if absent.
pub fn detect_agy_activity_mtime() -> Option<SystemTime> {
    let profile = std::env::var_os("USERPROFILE")?;
    let dir = PathBuf::from(profile).join(".gemini").join("antigravity-cli");
    detect_activity_mtime_in(&dir)
}

pub fn detect_activity_mtime_in(root: &Path) -> Option<SystemTime> {
    let ceiling = SystemTime::now() + Duration::from_secs(MAX_FUTURE_CLOCK_SKEW_SECS as u64);
    let accept = |t: SystemTime| (t <= ceiling).then_some(t);
    let mut best: Option<SystemTime> = None;
    let mut probe: Vec<String> = Vec::new();
    let mut dbs: Vec<(SystemTime, String)> = Vec::new();

    if let Ok(rd) = fs::read_dir(root.join("conversations")) {
        for entry in rd.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if let Some(id) = name.strip_suffix(".db-wal") {
                // MUST use path-based `fs::metadata`: on Windows NTFS, `DirEntry::metadata()`
                // returns cached FindFirstFile attributes that stay stale for WAL files held
                // open by SQLite.
                if let Ok(m) = fs::metadata(entry.path())
                    && m.is_file()
                    && m.len() > 0
                    && let Some(t) = m.modified().ok().and_then(accept)
                {
                    best = best.max(Some(t));
                    probe.push(id.to_owned());
                }
            } else if let Some(id) = name.strip_suffix(".db")
                && let Ok(m) = entry.metadata()
                && m.is_file()
                && let Ok(t) = m.modified()
            {
                // Prefilter only: `.db` mtime is never treated as an activity signal.
                dbs.push((t, id.to_owned()));
            }
        }
    }

    dbs.sort_unstable_by_key(|b| std::cmp::Reverse(b.0));
    probe.extend(dbs.into_iter().take(TRANSCRIPT_PROBE_TOP_K).map(|(_, id)| id));
    probe.sort_unstable();
    probe.dedup();

    let brain = root.join("brain");
    for id in probe {
        let p = brain.join(&id).join(".system_generated").join("logs").join("transcript.jsonl");
        // Path-based `fs::metadata` for fresh NTFS mtime without opening or reading the file.
        if let Ok(m) = fs::metadata(&p)
            && m.is_file()
            && let Some(t) = m.modified().ok().and_then(accept)
        {
            best = best.max(Some(t));
        }
    }

    best
}

/// De-mechanized activity-driven `/usage` refresh scheduler.
///
/// - Zero unattended heartbeat: never auto-refreshes without observed per-session conversation
///   activity (`conversations/*.db-wal` or `brain/<id>/.system_generated/logs/transcript.jsonl`).
/// - Anchored random buffer delay (`15..=45s`) from the first observed activity so continuous
///   multi-agent activity cannot starve automatic refreshes.
/// - Random cooldown (`8..=14 min`, `480..=840s`) between automatic `/usage` refreshes.
/// - Manual refresh requires the host's initial statusLine frame (`updated_at >= host_started_unix`)
///   or a 30s post-start fallback (`TUI_READY_FALLBACK_SECS`, in case a `<30s` fast restart with
///   unchanged quota is skipped by the 30s bridge write throttle), and enforces a `30s` minimum
///   cooldown aligned with the bridge write throttle.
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

    /// Observes the latest per-session agy/Orca conversation activity timestamp.
    /// Returns `true` when new activity was detected and scheduled.
    ///
    /// Note: `last_seen_activity` is intentionally monotonic so WAL removal falling back to an
    /// older transcript mtime never re-triggers. If the system clock is stepped significantly
    /// backward, automatic activity detection stays quiet until file mtimes catch up or the
    /// built-in agy host is restarted (`on_host_started` resets the baseline).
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
                    >= Duration::from_secs(TUI_READY_FALLBACK_SECS)
            })
    }

    pub fn should_trigger_activity_refresh(&self, now: Instant) -> bool {
        !self.is_unresponsive()
            && self.is_tui_ready(now)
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

    /// Drops any queued automatic activity refresh (e.g. when the user disables auto-refresh).
    pub fn clear_pending_activity(&mut self) {
        self.pending_due_at = None;
    }

    /// Advances the activity baseline to `current_activity` and clears any pending trigger so
    /// re-enabling auto-refresh does not immediately fire on stale activity from while disabled.
    /// Monotonic like `observe_activity`; a large backward system clock jump clears on host restart.
    pub fn sync_activity_baseline(&mut self, current_activity: Option<SystemTime>) {
        self.pending_due_at = None;
        if let Some(mtime) = current_activity
            && self.last_seen_activity.is_none_or(|prev| mtime > prev)
        {
            self.last_seen_activity = Some(mtime);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gemini::{
        parse_statusline_payload, read_quota_updated_at, write_statusline_quota_throttled,
    };
    use serde_json::json;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::UNIX_EPOCH;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_activity_root(label: &str) -> PathBuf {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("codex-status-act-{label}-{nanos}-{seq}"))
    }

    fn write_file_with_mtime(path: &Path, content: &[u8], mtime: SystemTime) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut f = fs::File::create(path).unwrap();
        if !content.is_empty() {
            f.write_all(content).unwrap();
        }
        f.set_modified(mtime).unwrap();
    }

    fn transcript_path(root: &Path, id: &str) -> PathBuf {
        root.join("brain").join(id).join(".system_generated").join("logs").join("transcript.jsonl")
    }

    fn past_time(secs_ago: u64) -> SystemTime {
        let now_secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        UNIX_EPOCH + Duration::from_secs(now_secs.saturating_sub(secs_ago))
    }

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

    // T1
    #[test]
    fn activity_ignores_top_level_summary_and_history_files() {
        let root = temp_activity_root("t1");
        let t = past_time(10);
        for name in [
            "conversation_summaries.db",
            "conversation_summaries.db-wal",
            "conversation_summaries.db-shm",
            "jetbox_summaries_proto.pb",
            "history.jsonl",
        ] {
            write_file_with_mtime(&root.join(name), b"payload", t);
        }
        assert_eq!(detect_activity_mtime_in(&root), None);
        fs::remove_dir_all(root).unwrap();
    }

    // T2
    #[test]
    fn activity_ignores_zero_byte_wal() {
        let root = temp_activity_root("t2");
        write_file_with_mtime(&root.join("conversations").join("a.db-wal"), b"", past_time(10));
        assert_eq!(detect_activity_mtime_in(&root), None);
        fs::remove_dir_all(root).unwrap();
    }

    // T3
    #[test]
    fn activity_detects_non_empty_wal() {
        let root = temp_activity_root("t3");
        let t = past_time(15);
        write_file_with_mtime(&root.join("conversations").join("a.db-wal"), b"wal-bytes", t);
        assert_eq!(detect_activity_mtime_in(&root), Some(t));
        fs::remove_dir_all(root).unwrap();
    }

    // T4
    #[test]
    fn activity_ignores_db_and_shm_files() {
        let root = temp_activity_root("t4");
        let t = past_time(15);
        write_file_with_mtime(&root.join("conversations").join("a.db"), b"sqlite-db", t);
        write_file_with_mtime(&root.join("conversations").join("a.db-shm"), b"sqlite-shm", t);
        assert_eq!(detect_activity_mtime_in(&root), None);
        fs::remove_dir_all(root).unwrap();
    }

    // T5
    #[test]
    fn activity_detects_transcript_jsonl() {
        let root = temp_activity_root("t5");
        let t_db = past_time(60);
        let t_tr = past_time(20);
        write_file_with_mtime(&root.join("conversations").join("sess-1.db"), b"db", t_db);
        write_file_with_mtime(&transcript_path(&root, "sess-1"), b"{}\n", t_tr);
        assert_eq!(detect_activity_mtime_in(&root), Some(t_tr));
        fs::remove_dir_all(root).unwrap();
    }

    // T6
    #[test]
    fn activity_ignores_other_brain_files() {
        let root = temp_activity_root("t6");
        let t = past_time(20);
        write_file_with_mtime(&root.join("conversations").join("sess-1.db"), b"db", t);
        let brain = root.join("brain").join("sess-1");
        write_file_with_mtime(
            &brain.join(".system_generated").join("logs").join("transcript_full.jsonl"),
            b"{}\n",
            t,
        );
        write_file_with_mtime(
            &brain
                .join(".system_generated")
                .join("chunks")
                .join("transcript")
                .join("00000000.jsonl"),
            b"{}\n",
            t,
        );
        write_file_with_mtime(
            &brain.join(".system_generated").join("steps").join("1").join("output.txt"),
            b"out",
            t,
        );
        write_file_with_mtime(&brain.join("scratch").join("x"), b"tmp", t);
        assert_eq!(detect_activity_mtime_in(&root), None);
        fs::remove_dir_all(root).unwrap();
    }

    // T7
    #[test]
    fn activity_returns_max_across_wal_and_transcript() {
        let root = temp_activity_root("t7");
        let t1 = past_time(100);
        let t2 = past_time(40);
        write_file_with_mtime(&root.join("conversations").join("s1.db-wal"), b"wal", t1);
        write_file_with_mtime(&transcript_path(&root, "s1"), b"tr", t2);
        assert_eq!(detect_activity_mtime_in(&root), Some(t2));

        // Swap: WAL newer than transcript
        write_file_with_mtime(&root.join("conversations").join("s1.db-wal"), b"wal2", t2);
        write_file_with_mtime(&transcript_path(&root, "s1"), b"tr2", t1);
        assert_eq!(detect_activity_mtime_in(&root), Some(t2));

        fs::remove_dir_all(root).unwrap();
    }

    // T8
    #[test]
    fn activity_missing_dirs_degrade_to_none() {
        let missing = temp_activity_root("t8-missing");
        assert_eq!(detect_activity_mtime_in(&missing), None);

        let empty = temp_activity_root("t8-empty");
        fs::create_dir_all(&empty).unwrap();
        assert_eq!(detect_activity_mtime_in(&empty), None);

        let only_conv = temp_activity_root("t8-conv");
        fs::create_dir_all(only_conv.join("conversations")).unwrap();
        assert_eq!(detect_activity_mtime_in(&only_conv), None);

        let only_brain = temp_activity_root("t8-brain");
        fs::create_dir_all(only_brain.join("brain")).unwrap();
        assert_eq!(detect_activity_mtime_in(&only_brain), None);

        fs::remove_dir_all(empty).unwrap();
        fs::remove_dir_all(only_conv).unwrap();
        fs::remove_dir_all(only_brain).unwrap();
    }

    // T9
    #[test]
    fn activity_wal_disappearance_does_not_retrigger() {
        let root = temp_activity_root("t9");
        let t0 = past_time(200);
        let t1 = past_time(150);
        let t2 = past_time(100);
        let t3 = past_time(50);

        let wal_path = root.join("conversations").join("s1.db-wal");
        write_file_with_mtime(&root.join("conversations").join("s1.db"), b"db", t1);
        write_file_with_mtime(&transcript_path(&root, "s1"), b"tr", t1);
        write_file_with_mtime(&wal_path, b"wal", t2);

        let start = Instant::now();
        let mut sched = ActivityRefreshScheduler::with_seed(11);
        sched.on_host_started(start, 1_000, Some(t0));

        // First observation sees WAL = t2 -> schedules refresh.
        let detected = detect_activity_mtime_in(&root);
        assert_eq!(detected, Some(t2));
        assert!(sched.observe_activity(start + Duration::from_secs(10), detected));

        // WAL disappears (checkpointed); detector falls back to transcript = t1 < t2 -> must NOT retrigger.
        fs::remove_file(&wal_path).unwrap();
        let after_delete = detect_activity_mtime_in(&root);
        assert_eq!(after_delete, Some(t1));
        assert!(!sched.observe_activity(start + Duration::from_secs(20), after_delete));

        // New activity creates WAL = t3 > t2 -> triggers again.
        write_file_with_mtime(&wal_path, b"wal-new", t3);
        let after_new = detect_activity_mtime_in(&root);
        assert_eq!(after_new, Some(t3));
        assert!(sched.observe_activity(start + Duration::from_secs(30), after_new));

        fs::remove_dir_all(root).unwrap();
    }

    // T10
    #[test]
    fn activity_skips_directory_named_like_signal_files() {
        let root = temp_activity_root("t10");
        fs::create_dir_all(root.join("conversations").join("x.db-wal")).unwrap();
        write_file_with_mtime(&root.join("conversations").join("y.db"), b"db", past_time(20));
        fs::create_dir_all(transcript_path(&root, "y")).unwrap();
        write_file_with_mtime(&root.join("conversations").join("z.db"), b"db", past_time(10));
        write_file_with_mtime(&root.join("brain").join("z"), b"not-a-dir", past_time(10));

        assert_eq!(detect_activity_mtime_in(&root), None);
        fs::remove_dir_all(root).unwrap();
    }

    // T11
    #[test]
    fn activity_probe_includes_wal_sessions_beyond_top_k() {
        let root = temp_activity_root("t11");
        // Create K + 5 newer .db files (without transcripts) to fill Top-K.
        for i in 0..(TRANSCRIPT_PROBE_TOP_K + 5) {
            let db_time = past_time(50 + i as u64);
            write_file_with_mtime(
                &root.join("conversations").join(format!("newer-{i:02}.db")),
                b"db",
                db_time,
            );
        }
        // Older session outside Top-K by .db mtime, but has a non-empty WAL and the newest transcript.
        let t_old_db = past_time(1000);
        let t_wal = past_time(30);
        let t_transcript = past_time(10);
        write_file_with_mtime(&root.join("conversations").join("older.db"), b"db", t_old_db);
        write_file_with_mtime(&root.join("conversations").join("older.db-wal"), b"wal", t_wal);
        write_file_with_mtime(&transcript_path(&root, "older"), b"tr", t_transcript);

        assert_eq!(detect_activity_mtime_in(&root), Some(t_transcript));
        fs::remove_dir_all(root).unwrap();
    }

    // T12
    #[test]
    fn activity_probe_top_k_covers_recently_closed_sessions() {
        let root = temp_activity_root("t12");
        // Closed session (no WAL) with .db inside Top-K and latest transcript.
        let t_db = past_time(15);
        let t_transcript = past_time(45);
        write_file_with_mtime(&root.join("conversations").join("closed.db"), b"db", t_db);
        write_file_with_mtime(&transcript_path(&root, "closed"), b"tr", t_transcript);
        for i in 0..5 {
            write_file_with_mtime(
                &root.join("conversations").join(format!("older-{i}.db")),
                b"db",
                past_time(100 + i * 10),
            );
        }

        assert_eq!(detect_activity_mtime_in(&root), Some(t_transcript));
        fs::remove_dir_all(root).unwrap();
    }

    // T13
    #[test]
    fn activity_ignores_future_mtime() {
        let root = temp_activity_root("t13");
        let future = SystemTime::now() + Duration::from_secs(3600);
        let valid = past_time(30);
        write_file_with_mtime(&root.join("conversations").join("s1.db"), b"db", valid);
        write_file_with_mtime(&transcript_path(&root, "s1"), b"future-tr", future);
        assert_eq!(detect_activity_mtime_in(&root), None);

        // Valid WAL alongside future transcript still returns the valid WAL timestamp.
        write_file_with_mtime(&root.join("conversations").join("s1.db-wal"), b"wal", valid);
        assert_eq!(detect_activity_mtime_in(&root), Some(valid));
        fs::remove_dir_all(root).unwrap();
    }

    // T14
    #[test]
    fn scheduler_none_baseline_then_first_activity_schedules() {
        let start = Instant::now();
        let t1 = past_time(10);
        let mut sched = ActivityRefreshScheduler::with_seed(55);
        sched.on_host_started(start, 1_000, None);
        sched.observe_quota_updated_at(Some(1_000));

        assert!(sched.observe_activity(start + Duration::from_secs(5), Some(t1)));
        let due =
            start + Duration::from_secs(ACTIVITY_COOLDOWN_MAX_SECS + ACTIVITY_BUFFER_MAX_SECS);
        assert!(sched.should_trigger_activity_refresh(due));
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
        let at_30s = start + Duration::from_secs(TUI_READY_FALLBACK_SECS);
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
    fn auto_refresh_toggle_off_clears_pending_and_toggle_on_syncs_baseline_without_false_trigger() {
        let start = Instant::now();
        let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let t1 = t0 + Duration::from_secs(60);
        let t2 = t0 + Duration::from_secs(600);
        let t3 = t0 + Duration::from_secs(900);

        let mut sched = ActivityRefreshScheduler::with_seed(77);
        sched.on_host_started(start, 1_000, Some(t0));
        sched.observe_quota_updated_at(Some(1_000));

        // Activity arrives and queues a pending refresh.
        assert!(sched.observe_activity(start + Duration::from_secs(10), Some(t1)));

        // Disabling auto-refresh clears the queued pending trigger so it will never fire later.
        sched.clear_pending_activity();
        let after_cd =
            start + Duration::from_secs(ACTIVITY_COOLDOWN_MAX_SECS + ACTIVITY_BUFFER_MAX_SECS + 10);
        assert!(!sched.should_trigger_activity_refresh(after_cd));

        // While disabled, new activity occurs at t2. Re-enabling syncs the baseline to t2.
        sched.sync_activity_baseline(Some(t2));
        // Observing t2 again right after re-enable must NOT trigger.
        assert!(!sched.observe_activity(after_cd + Duration::from_secs(1), Some(t2)));
        assert!(!sched.should_trigger_activity_refresh(after_cd + Duration::from_secs(60)));
        // Even if WAL disappeared and detector fell back to t1 < t2, baseline must not regress.
        sched.sync_activity_baseline(Some(t1));
        assert!(!sched.observe_activity(after_cd + Duration::from_secs(2), Some(t2)));

        // Genuine new activity t3 > t2 after re-enabling schedules normally.
        assert!(sched.observe_activity(after_cd + Duration::from_secs(5), Some(t3)));
        assert!(sched.should_trigger_activity_refresh(
            after_cd + Duration::from_secs(5 + ACTIVITY_BUFFER_MAX_SECS),
        ));
    }

    #[test]
    fn unresponsive_suppresses_activity_refresh_but_still_allows_manual_refresh() {
        let start = Instant::now();
        let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let t1 = t0 + Duration::from_secs(60);
        let mut sched = ActivityRefreshScheduler::with_seed(55);
        sched.on_host_started(start, 1_000, Some(t0));
        sched.observe_quota_updated_at(Some(1_000));

        // Drive scheduler into 3-strike unresponsive state.
        let mut cursor = start + Duration::from_secs(MANUAL_REFRESH_MIN_COOLDOWN_SECS);
        for _ in 0..3 {
            sched.record_refresh_triggered(cursor, Some(1_000));
            sched.record_sync_window_expired(Some(1_000));
            cursor += Duration::from_secs(MANUAL_REFRESH_MIN_COOLDOWN_SECS);
        }
        assert!(sched.is_unresponsive());

        // New activity arrives and cooldown + buffer elapse, but activity refresh stays suppressed.
        assert!(sched.observe_activity(cursor, Some(t1)));
        let after_cd =
            cursor + Duration::from_secs(ACTIVITY_COOLDOWN_MAX_SECS + ACTIVITY_BUFFER_MAX_SECS);
        assert!(!sched.should_trigger_activity_refresh(after_cd));
        // Explicit manual refresh remains allowed after cooldown.
        assert!(sched.can_trigger_manual_refresh(after_cd));

        // Once quota advances, unresponsive clears and automatic refresh resumes.
        sched.observe_quota_updated_at(Some(1_500));
        assert!(!sched.is_unresponsive());
        assert!(sched.should_trigger_activity_refresh(after_cd));
    }
}
