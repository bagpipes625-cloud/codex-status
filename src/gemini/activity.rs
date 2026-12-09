use crate::winutil::JitterRng;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetProcessIoCounters, GetProcessTimes, IO_COUNTERS, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION,
};

pub const ACTIVITY_BUFFER_MIN_SECS: u64 = 15;
pub const ACTIVITY_BUFFER_MAX_SECS: u64 = 45;
pub const ACTIVITY_COOLDOWN_MIN_SECS: u64 = 8 * 60;
pub const ACTIVITY_COOLDOWN_MAX_SECS: u64 = 14 * 60;
pub const MANUAL_REFRESH_MIN_COOLDOWN_SECS: u64 = 30;
const FAILURE_BACKOFF_SECS: [u64; 3] = [60, 180, 300];
pub const MAX_CONSECUTIVE_FAILURES_BEFORE_HOLD: u8 = 3;

/// Empirically calibrated joint thresholds across consecutive 30s Win32 process snapshots:
/// - Idle `agy.exe acp`: 0~15.6 ms CPU (0~1 timer tick), 0 B write; 6-min heartbeat ~306 B write.
/// - Idle SQLite WAL checkpoint: 0 ms CPU, ~1.1 MB write (rejected by CPU gate).
/// - Short-lived `agy -p /usage` (~6s): ~600 ms CPU, ~33 KiB write (rejected by both first-seen
///   baseline rule and 64 KiB write gate).
/// - Real conversation turn: >= 156 ms CPU & >= 2 MB write (even for a 1-sentence reply).
pub const ACTIVITY_MIN_DELTA_CPU_MS: u64 = 60;
pub const ACTIVITY_MIN_DELTA_CPU_100NS: u64 = ACTIVITY_MIN_DELTA_CPU_MS * 10_000;
pub const ACTIVITY_MIN_DELTA_WRITE_BYTES: u64 = 64 * 1024;

static OWN_AGY_PIDS: OnceLock<Mutex<HashMap<u32, usize>>> = OnceLock::new();

fn own_agy_pids() -> &'static Mutex<HashMap<u32, usize>> {
    OWN_AGY_PIDS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// RAII registration for a child `agy.exe` PID spawned by CodexStatus itself (`--version` or
/// `-p /usage`) so the Win32 process activity monitor never self-triggers on our own probes.
#[derive(Debug)]
pub struct OwnAgyPidGuard {
    pid: u32,
}

impl Drop for OwnAgyPidGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = own_agy_pids().lock()
            && let Some(count) = map.get_mut(&self.pid)
        {
            if *count <= 1 {
                map.remove(&self.pid);
            } else {
                *count -= 1;
            }
        }
    }
}

/// Registers `pid` as an own CodexStatus-spawned `agy.exe` child process until the returned guard
/// is dropped (which must happen only after the child process has terminated and been reaped).
pub fn register_own_agy_pid(pid: u32) -> OwnAgyPidGuard {
    if let Ok(mut map) = own_agy_pids().lock() {
        *map.entry(pid).or_insert(0) += 1;
    }
    OwnAgyPidGuard { pid }
}

pub(crate) fn snapshot_own_agy_pids() -> HashSet<u32> {
    own_agy_pids().lock().map(|map| map.keys().copied().collect()).unwrap_or_default()
}

/// Read-only snapshot of a single external `agy.exe` process from public Win32 counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessSample {
    pub pid: u32,
    pub creation_time_100ns: u64,
    pub cpu_time_100ns: u64,
    pub write_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProcessCounters {
    creation_time_100ns: u64,
    cpu_time_100ns: u64,
    write_bytes: u64,
}

impl From<&ProcessSample> for ProcessCounters {
    fn from(sample: &ProcessSample) -> Self {
        Self {
            creation_time_100ns: sample.creation_time_100ns,
            cpu_time_100ns: sample.cpu_time_100ns,
            write_bytes: sample.write_bytes,
        }
    }
}

/// Pure, Win32-decoupled delta tracker over external `agy.exe` process snapshots.
///
/// Anti-false-trigger invariants:
/// - First-seen `(pid, creation_time)` only establishes a baseline and never triggers, making
///   short-lived external probes (e.g. Orca's 15-minute ~6s `agy -p /usage`) and cold-starting
///   idle `agy.exe acp` tabs naturally immune to false triggers.
/// - Same `(pid, creation_time)` across consecutive snapshots triggers only when BOTH
///   `delta_cpu >= 60 ms` AND `delta_write >= 64 KiB`.
/// - Baselines advance on every snapshot so idle timer ticks and 6-minute heartbeats never
///   accumulate across hours of unattended idling.
/// - PID reuse (`creation_time_100ns` changed) resets baseline cleanly; counter regressions use
///   `saturating_sub`; exited PIDs are pruned on every snapshot.
#[derive(Debug, Clone, Default)]
pub struct ProcessActivityTracker {
    baselines: HashMap<u32, ProcessCounters>,
}

impl ProcessActivityTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.baselines.clear();
    }

    pub fn tracked_count(&self) -> usize {
        self.baselines.len()
    }

    /// Replaces the baseline table with all non-excluded samples without triggering activity.
    pub fn sync_baseline(&mut self, samples: &[ProcessSample], excluded_pids: &HashSet<u32>) {
        self.baselines.clear();
        for sample in samples {
            if excluded_pids.contains(&sample.pid) {
                continue;
            }
            self.baselines.insert(sample.pid, ProcessCounters::from(sample));
        }
    }

    /// Compares `samples` against the previous baseline table, updates baselines (pruning exited
    /// PIDs), and returns `true` if any non-excluded process with the same `(pid, creation_time)`
    /// exceeded both the CPU and Write I/O delta thresholds.
    pub fn observe(&mut self, samples: &[ProcessSample], excluded_pids: &HashSet<u32>) -> bool {
        let mut detected = false;
        let mut next_baselines = HashMap::with_capacity(samples.len());

        for sample in samples {
            if excluded_pids.contains(&sample.pid) || next_baselines.contains_key(&sample.pid) {
                continue;
            }
            if let Some(prev) = self.baselines.get(&sample.pid)
                && prev.creation_time_100ns == sample.creation_time_100ns
            {
                let delta_cpu = sample.cpu_time_100ns.saturating_sub(prev.cpu_time_100ns);
                let delta_write = sample.write_bytes.saturating_sub(prev.write_bytes);
                if delta_cpu >= ACTIVITY_MIN_DELTA_CPU_100NS
                    && delta_write >= ACTIVITY_MIN_DELTA_WRITE_BYTES
                {
                    detected = true;
                }
            }
            next_baselines.insert(sample.pid, ProcessCounters::from(sample));
        }

        self.baselines = next_baselines;
        detected
    }
}

struct HandleGuard(HANDLE);

impl HandleGuard {
    fn new(handle: HANDLE) -> Option<Self> {
        if handle.is_invalid() || handle.0.is_null() { None } else { Some(Self(handle)) }
    }
}

impl Drop for HandleGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn is_agy_exe_name(wide_buf: &[u16]) -> bool {
    const TARGET: &[u8] = b"agy.exe";
    let len = wide_buf.iter().position(|&ch| ch == 0).unwrap_or(wide_buf.len());
    if len != TARGET.len() {
        return false;
    }
    wide_buf[..len]
        .iter()
        .zip(TARGET.iter())
        .all(|(&w, &b)| u8::try_from(w).is_ok_and(|c| c.eq_ignore_ascii_case(&b)))
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

fn sample_process_handle(handle: HANDLE, pid: u32) -> Option<ProcessSample> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let mut io = IO_COUNTERS::default();
    unsafe {
        GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user).ok()?;
        GetProcessIoCounters(handle, &mut io).ok()?;
    }
    Some(ProcessSample {
        pid,
        creation_time_100ns: filetime_to_u64(creation),
        cpu_time_100ns: filetime_to_u64(kernel).saturating_add(filetime_to_u64(user)),
        write_bytes: io.WriteTransferCount,
    })
}

/// Pure read-only Win32 enumeration of external `agy.exe` processes using
/// `CreateToolhelp32Snapshot` + `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` +
/// `GetProcessTimes` + `GetProcessIoCounters`.
///
/// - Never accesses Orca or `agy` private directories, SQLite WALs, or transcript files.
/// - Excludes any PID registered in `OWN_AGY_PIDS` (checked both before and after enumeration to
///   close spawn/reap races).
/// - Returns `None` if Win32 snapshot enumeration fails so callers degrade silently without
///   wiping existing baselines.
pub fn sample_external_agy_processes() -> Option<Vec<ProcessSample>> {
    let excluded_before = snapshot_own_agy_pids();
    let snap_handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?;
    let snap = HandleGuard::new(snap_handle)?;

    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    if unsafe { Process32FirstW(snap.0, &mut entry) }.is_err() {
        return None;
    }

    let current_pid = std::process::id();
    let mut samples = Vec::new();
    loop {
        let pid = entry.th32ProcessID;
        if pid != 0
            && pid != current_pid
            && !excluded_before.contains(&pid)
            && is_agy_exe_name(&entry.szExeFile)
            && let Ok(proc_handle) =
                unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
            && let Some(proc_guard) = HandleGuard::new(proc_handle)
            && let Some(sample) = sample_process_handle(proc_guard.0, pid)
        {
            samples.push(sample);
        }
        if unsafe { Process32NextW(snap.0, &mut entry) }.is_err() {
            break;
        }
    }
    drop(snap);

    let excluded_after = snapshot_own_agy_pids();
    if !excluded_after.is_empty() {
        samples.retain(|sample| !excluded_after.contains(&sample.pid));
    }
    Some(samples)
}

/// De-mechanized activity-driven headless `/usage` refresh scheduler.
///
/// - Zero unattended heartbeat: never auto-refreshes without observed external `agy.exe` CPU +
///   Write I/O activity exceeding calibrated thresholds across consecutive snapshots.
/// - Anchored random buffer delay (`15..=45s`) from the first observed activity so continuous
///   multi-agent activity cannot starve automatic refreshes.
/// - Random cooldown (`8..=14 min`, `480..=840s`) between automatic `/usage` refreshes.
/// - `30s` minimum cooldown on manual/expand refreshes, single-flight `in_flight` guard,
///   `sign_in_hold` gate (engaged immediately on `SignInRequired` or after
///   `MAX_CONSECUTIVE_FAILURES_BEFORE_HOLD` consecutive failures including `TimedOut`), and
///   exponential failure backoff.
#[derive(Debug, Clone)]
pub struct ActivityRefreshScheduler {
    rng: JitterRng,
    tracker: ProcessActivityTracker,
    pending_due_at: Option<Instant>,
    cooldown_until: Option<Instant>,
    manual_cooldown_until: Option<Instant>,
    in_flight: bool,
    sign_in_hold: bool,
    consecutive_failures: u8,
    backoff_until: Option<Instant>,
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
            tracker: ProcessActivityTracker::new(),
            pending_due_at: None,
            cooldown_until: None,
            manual_cooldown_until: None,
            in_flight: false,
            sign_in_hold: false,
            consecutive_failures: 0,
            backoff_until: None,
        }
    }

    fn next_range_secs(&mut self, min_secs: u64, max_secs: u64) -> Duration {
        Duration::from_secs(self.rng.next_range_inclusive(min_secs, max_secs))
    }

    pub fn reset(&mut self) {
        self.tracker.clear();
        self.pending_due_at = None;
        self.cooldown_until = None;
        self.manual_cooldown_until = None;
        self.in_flight = false;
        self.sign_in_hold = false;
        self.consecutive_failures = 0;
        self.backoff_until = None;
    }

    /// Initializes the scheduler process baseline when entering Gemini mode or starting up.
    /// Never schedules a refresh on startup.
    pub fn on_initialized(&mut self, initial_samples: Option<&[ProcessSample]>) {
        self.sync_activity_baseline(initial_samples);
    }

    /// Observes a snapshot of external `agy.exe` processes. Returns `true` when qualifying
    /// conversation activity was detected and scheduled.
    pub fn observe_processes(&mut self, now: Instant, samples: Option<&[ProcessSample]>) -> bool {
        self.observe_processes_with_excluded(now, samples, &HashSet::new())
    }

    pub fn observe_processes_with_excluded(
        &mut self,
        now: Instant,
        samples: Option<&[ProcessSample]>,
        excluded_pids: &HashSet<u32>,
    ) -> bool {
        let Some(samples) = samples else {
            return false;
        };
        if !self.tracker.observe(samples, excluded_pids) {
            return false;
        }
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

    pub fn is_in_flight(&self) -> bool {
        self.in_flight
    }

    pub fn is_sign_in_hold(&self) -> bool {
        self.sign_in_hold
    }

    pub fn consecutive_failures(&self) -> u8 {
        self.consecutive_failures
    }

    pub fn tracked_process_count(&self) -> usize {
        self.tracker.tracked_count()
    }

    pub fn should_trigger_activity_refresh(&self, now: Instant) -> bool {
        !self.in_flight
            && !self.sign_in_hold
            && self.pending_due_at.is_some_and(|due| now >= due)
            && self.cooldown_until.is_none_or(|c| now >= c)
            && self.backoff_until.is_none_or(|b| now >= b)
    }

    pub fn can_trigger_expand_refresh(&self, now: Instant) -> bool {
        !self.in_flight
            && !self.sign_in_hold
            && self.manual_cooldown_until.is_none_or(|c| now >= c)
            && self.backoff_until.is_none_or(|b| now >= b)
    }

    /// Explicit manual refresh is allowed even during `sign_in_hold` or failure backoff so the
    /// user can retry after signing in, while still enforcing single-flight and 30s debounce.
    pub fn can_trigger_manual_refresh(&self, now: Instant) -> bool {
        !self.in_flight && self.manual_cooldown_until.is_none_or(|c| now >= c)
    }

    /// Records that a headless `/usage` fetch has been dispatched. Sets `in_flight` and
    /// schedules the next random automatic cooldown (`8..=14m`) and `30s` manual cooldown.
    pub fn record_fetch_started(&mut self, now: Instant) {
        self.in_flight = true;
        self.pending_due_at = None;
        let cooldown = self.next_range_secs(ACTIVITY_COOLDOWN_MIN_SECS, ACTIVITY_COOLDOWN_MAX_SECS);
        self.cooldown_until = Some(now + cooldown);
        self.manual_cooldown_until =
            Some(now + Duration::from_secs(MANUAL_REFRESH_MIN_COOLDOWN_SECS));
    }

    /// Marks the in-flight headless fetch as succeeded, clearing `sign_in_hold` and failure
    /// backoff while preserving existing process baselines and any `pending_due_at` scheduled
    /// from external activity observed while the fetch was in flight (own `agy.exe` PIDs are
    /// already excluded by `OwnAgyPidGuard`).
    pub fn record_fetch_succeeded(&mut self) {
        self.in_flight = false;
        self.sign_in_hold = false;
        self.consecutive_failures = 0;
        self.backoff_until = None;
    }

    /// Marks the in-flight headless fetch as failed, optionally activating `sign_in_hold`
    /// immediately (for `SignInRequired`) or after `MAX_CONSECUTIVE_FAILURES_BEFORE_HOLD`
    /// consecutive failures (including `TimedOut`), and setting exponential failure backoff.
    pub fn record_fetch_failed(&mut self, now: Instant, hold_auto_refresh: bool) {
        self.in_flight = false;
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if hold_auto_refresh || self.consecutive_failures >= MAX_CONSECUTIVE_FAILURES_BEFORE_HOLD {
            self.sign_in_hold = true;
        }
        let idx = usize::from(self.consecutive_failures.saturating_sub(1))
            .min(FAILURE_BACKOFF_SECS.len() - 1);
        self.backoff_until = Some(now + Duration::from_secs(FAILURE_BACKOFF_SECS[idx]));
    }

    /// Drops any queued automatic activity refresh (e.g. when the user disables auto-refresh).
    pub fn clear_pending_activity(&mut self) {
        self.pending_due_at = None;
    }

    /// Advances the process baseline to `current_samples` and clears any pending trigger so
    /// initialization, re-enabling auto-refresh, or waking from system sleep does not immediately
    /// fire on prior activity or post-resume reconnect bursts.
    pub fn sync_activity_baseline(&mut self, current_samples: Option<&[ProcessSample]>) {
        self.pending_due_at = None;
        match current_samples {
            Some(samples) => self.tracker.sync_baseline(samples, &HashSet::new()),
            None => self.tracker.clear(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(pid: u32, creation: u64, cpu_ms: u64, write_bytes: u64) -> ProcessSample {
        ProcessSample {
            pid,
            creation_time_100ns: creation,
            cpu_time_100ns: cpu_ms * 10_000,
            write_bytes,
        }
    }

    #[test]
    fn exe_name_matcher_is_case_insensitive_and_exact() {
        let to_wide = |s: &str| {
            let mut buf = [0u16; 32];
            for (dst, src) in buf.iter_mut().zip(s.encode_utf16()) {
                *dst = src;
            }
            buf
        };
        assert!(is_agy_exe_name(&to_wide("agy.exe")));
        assert!(is_agy_exe_name(&to_wide("AGY.EXE")));
        assert!(is_agy_exe_name(&to_wide("Agy.Exe")));
        assert!(!is_agy_exe_name(&to_wide("agy.exe.bak")));
        assert!(!is_agy_exe_name(&to_wide("myagy.exe")));
        assert!(!is_agy_exe_name(&to_wide("agy")));
        assert!(!is_agy_exe_name(&to_wide("codex.exe")));
    }

    #[test]
    fn initialization_baseline_does_not_trigger_and_first_seen_new_pid_only_builds_baseline() {
        let start = Instant::now();
        let mut sched = ActivityRefreshScheduler::with_seed(11);
        let p1 = sample(1000, 500, 2_000, 20_000_000);
        sched.on_initialized(Some(&[p1]));
        assert_eq!(sched.tracked_process_count(), 1);
        assert!(!sched.should_trigger_activity_refresh(start + Duration::from_secs(60)));

        // A brand-new PID (e.g. Orca's 15-minute ~6s `agy -p /usage` or newly opened tab) appears
        // with high cumulative counters on its first observation -> builds baseline only, no trigger.
        let short_usage = sample(2000, 900, 625, 33_309);
        let new_acp = sample(3000, 950, 2_200, 23_000_000);
        assert!(
            !sched.observe_processes(
                start + Duration::from_secs(30),
                Some(&[p1, short_usage, new_acp]),
            )
        );
        assert_eq!(sched.tracked_process_count(), 3);
        assert!(!sched.should_trigger_activity_refresh(start + Duration::from_secs(120)));

        // Short-lived `/usage` PID exits before next 30s tick -> pruned, zero false trigger.
        assert!(!sched.observe_processes(start + Duration::from_secs(60), Some(&[p1, new_acp])));
        assert_eq!(sched.tracked_process_count(), 2);
    }

    #[test]
    fn own_pid_exclusion_ignores_codex_status_spawned_agy_during_and_after_fetch() {
        let start = Instant::now();
        let mut sched = ActivityRefreshScheduler::with_seed(22);
        let own_pid = 42_420;
        let own_excluded = HashSet::from([own_pid]);

        // Registry RAII guard adds and removes own PID cleanly (including nested refcount).
        assert!(!snapshot_own_agy_pids().contains(&own_pid));
        {
            let guard1 = register_own_agy_pid(own_pid);
            assert!(snapshot_own_agy_pids().contains(&own_pid));
            {
                let guard2 = register_own_agy_pid(own_pid);
                assert!(snapshot_own_agy_pids().contains(&own_pid));
                drop(guard2);
            }
            assert!(snapshot_own_agy_pids().contains(&own_pid));
            drop(guard1);
        }
        assert!(!snapshot_own_agy_pids().contains(&own_pid));

        // Even if own PID spans two snapshots with huge deltas, excluded_pids skips it completely.
        let s0 = sample(own_pid, 100, 100, 10_000);
        let s1 = sample(own_pid, 100, 900, 5_000_000);
        assert!(!sched.observe_processes_with_excluded(
            start + Duration::from_secs(10),
            Some(&[s0]),
            &own_excluded,
        ));
        assert_eq!(sched.tracked_process_count(), 0);
        assert!(!sched.observe_processes_with_excluded(
            start + Duration::from_secs(40),
            Some(&[s1]),
            &own_excluded,
        ));
        assert_eq!(sched.tracked_process_count(), 0);
        assert!(!sched.should_trigger_activity_refresh(start + Duration::from_secs(120)));
    }

    #[test]
    fn pid_reuse_with_different_creation_time_resets_baseline_without_trigger_or_underflow() {
        let mut tracker = ProcessActivityTracker::new();
        let empty = HashSet::new();
        let old_proc = sample(5000, 1_000, 5_000, 50_000_000);
        tracker.sync_baseline(&[old_proc], &empty);

        // Same PID reused by a new process with lower counters -> no underflow, no trigger.
        let reused_lower = sample(5000, 2_000, 100, 32_000);
        assert!(!tracker.observe(&[reused_lower], &empty));

        // Same PID reused with higher counters -> still different creation_time, so baseline only.
        let reused_higher = sample(5000, 3_000, 9_000, 90_000_000);
        assert!(!tracker.observe(&[reused_higher], &empty));

        // Subsequent real delta on the new (pid, creation_time = 3_000) triggers normally.
        let reused_active = sample(5000, 3_000, 9_200, 92_000_000);
        assert!(tracker.observe(&[reused_active], &empty));
    }

    #[test]
    fn counter_regression_uses_saturating_sub_safely() {
        let mut tracker = ProcessActivityTracker::new();
        let empty = HashSet::new();
        tracker.sync_baseline(&[sample(6000, 1_000, 1_000, 1_000_000)], &empty);

        // Anomalous backward counter values must not panic or trigger.
        assert!(!tracker.observe(&[sample(6000, 1_000, 500, 500_000)], &empty));
        // Subsequent real delta above the updated baseline triggers.
        assert!(tracker.observe(
            &[sample(
                6000,
                1_000,
                500 + ACTIVITY_MIN_DELTA_CPU_MS,
                500_000 + ACTIVITY_MIN_DELTA_WRITE_BYTES,
            )],
            &empty,
        ));
    }

    #[test]
    fn idle_heartbeats_wal_checkpoints_and_single_axis_spikes_never_trigger() {
        let mut tracker = ProcessActivityTracker::new();
        let empty = HashSet::new();
        let mut cpu_ms = 2_000_u64;
        let mut write_bytes = 20_000_000_u64;
        tracker.sync_baseline(&[sample(7000, 1_000, cpu_ms, write_bytes)], &empty);

        // Simulate 120 windows (1 hour) of idle ticks + 6-minute 306B heartbeats: must never
        // accumulate or trigger because baselines advance on every tick.
        for window in 1_u64..=120 {
            if window % 2 == 0 {
                cpu_ms += 16; // ~15.625ms Windows timer tick
            }
            if window % 12 == 0 {
                write_bytes += 306; // 6-minute heartbeat log write
            }
            assert!(
                !tracker.observe(&[sample(7000, 1_000, cpu_ms, write_bytes)], &empty),
                "idle window {window} must not trigger"
            );
        }

        // Idle SQLite WAL checkpoint (0ms CPU, 1.1 MB write): rejected by CPU gate.
        write_bytes += 1_126_400;
        assert!(!tracker.observe(&[sample(7000, 1_000, cpu_ms, write_bytes)], &empty));

        // High CPU spike with tiny write (e.g. GC + heartbeat 306B): rejected by Write gate.
        cpu_ms += 250;
        write_bytes += 306;
        assert!(!tracker.observe(&[sample(7000, 1_000, cpu_ms, write_bytes)], &empty));

        // Just below threshold on either axis: must not trigger.
        cpu_ms += ACTIVITY_MIN_DELTA_CPU_MS - 1;
        write_bytes += ACTIVITY_MIN_DELTA_WRITE_BYTES + 1024;
        assert!(!tracker.observe(&[sample(7000, 1_000, cpu_ms, write_bytes)], &empty));

        cpu_ms += ACTIVITY_MIN_DELTA_CPU_MS + 100;
        write_bytes += ACTIVITY_MIN_DELTA_WRITE_BYTES - 1;
        assert!(!tracker.observe(&[sample(7000, 1_000, cpu_ms, write_bytes)], &empty));

        // Real conversation turn exceeding both gates triggers immediately.
        cpu_ms += 156;
        write_bytes += 2_024_264;
        assert!(tracker.observe(&[sample(7000, 1_000, cpu_ms, write_bytes)], &empty));
    }

    #[test]
    fn exited_pids_are_pruned_and_transient_none_preserves_baselines() {
        let start = Instant::now();
        let mut sched = ActivityRefreshScheduler::with_seed(33);
        let p1 = sample(8001, 10, 100, 100_000);
        let p2 = sample(8002, 20, 200, 200_000);
        sched.on_initialized(Some(&[p1, p2]));
        assert_eq!(sched.tracked_process_count(), 2);

        // Transient enumeration failure (`None`) preserves existing baselines.
        assert!(!sched.observe_processes(start + Duration::from_secs(30), None));
        assert_eq!(sched.tracked_process_count(), 2);

        // p2 exited; p1 became active -> triggers and prunes p2.
        let p1_active = sample(8001, 10, 300, 2_000_000);
        assert!(sched.observe_processes(start + Duration::from_secs(60), Some(&[p1_active])));
        assert_eq!(sched.tracked_process_count(), 1);

        // All agy processes exited -> baseline table becomes empty (zero leak).
        assert!(!sched.observe_processes(start + Duration::from_secs(90), Some(&[])));
        assert_eq!(sched.tracked_process_count(), 0);
    }

    #[test]
    fn activity_scheduler_has_zero_idle_heartbeat_and_enforces_random_buffer_and_cooldown() {
        let start = Instant::now();
        let mut sched = ActivityRefreshScheduler::with_seed(42);
        let mut p = sample(1001, 10, 2_000, 20_000_000);
        sched.on_initialized(Some(&[p]));

        // Zero unattended heartbeat: hours of idle never trigger.
        assert!(!sched.observe_processes(start + Duration::from_secs(3600), Some(&[p])));
        assert!(!sched.should_trigger_activity_refresh(start + Duration::from_secs(3600)));

        // After initial fetch starts, cooldown (8..=14 min) applies.
        sched.record_fetch_started(start);
        assert!(sched.is_in_flight());
        sched.record_fetch_succeeded();
        assert!(!sched.is_in_flight());

        // New real conversation activity during cooldown is queued, not triggered immediately.
        p.cpu_time_100ns += 500 * 10_000;
        p.write_bytes += 5_000_000;
        assert!(sched.observe_processes(start + Duration::from_secs(10), Some(&[p])));
        assert!(!sched.should_trigger_activity_refresh(start + Duration::from_secs(60)));
        assert!(!sched.should_trigger_activity_refresh(start + Duration::from_secs(479)));

        // Eventually triggers once after cooldown (<= 840s) + buffer (<= 45s).
        let due_check =
            start + Duration::from_secs(ACTIVITY_COOLDOWN_MAX_SECS + ACTIVITY_BUFFER_MAX_SECS);
        assert!(sched.should_trigger_activity_refresh(due_check));
        sched.record_fetch_started(due_check);
        sched.record_fetch_succeeded();

        // After cooldown expires, new activity waits for random 15..=45s buffer.
        let after_cd = due_check + Duration::from_secs(ACTIVITY_COOLDOWN_MAX_SECS + 10);
        p.cpu_time_100ns += 500 * 10_000;
        p.write_bytes += 5_000_000;
        assert!(sched.observe_processes(after_cd, Some(&[p])));
        assert!(!sched.should_trigger_activity_refresh(after_cd + Duration::from_secs(14)));
        assert!(sched.should_trigger_activity_refresh(after_cd + Duration::from_secs(45)));
    }

    #[test]
    fn activity_scheduler_does_not_starve_under_continuous_activity() {
        let start = Instant::now();
        let mut sched = ActivityRefreshScheduler::with_seed(7);
        let mut p = sample(1002, 10, 1_000, 10_000_000);
        sched.on_initialized(Some(&[p]));
        sched.record_fetch_started(start);
        sched.record_fetch_succeeded();

        let mut triggered_at = None;
        for step in 1_u64..=120 {
            let now = start + Duration::from_secs(step * 10);
            p.cpu_time_100ns += 200 * 10_000;
            p.write_bytes += 1_000_000;
            sched.observe_processes(now, Some(&[p]));
            if sched.should_trigger_activity_refresh(now) {
                triggered_at = Some(step * 10);
                sched.record_fetch_started(now);
                sched.record_fetch_succeeded();
                break;
            }
        }
        let first_trigger = triggered_at.expect("continuous activity must not starve refresh");
        assert!(first_trigger >= ACTIVITY_COOLDOWN_MIN_SECS);
        assert!(first_trigger <= ACTIVITY_COOLDOWN_MAX_SECS + ACTIVITY_BUFFER_MAX_SECS + 10);

        let post_cd_start =
            start + Duration::from_secs(first_trigger + ACTIVITY_COOLDOWN_MAX_SECS + 20);
        let mut second_trigger_offset = None;
        for step in 0_u64..=10 {
            let now = post_cd_start + Duration::from_secs(step * 10);
            p.cpu_time_100ns += 200 * 10_000;
            p.write_bytes += 1_000_000;
            sched.observe_processes(now, Some(&[p]));
            if sched.should_trigger_activity_refresh(now) {
                second_trigger_offset = Some(step * 10);
                break;
            }
        }
        let offset = second_trigger_offset.expect("post-cooldown continuous activity must fire");
        assert!((ACTIVITY_BUFFER_MIN_SECS..=ACTIVITY_BUFFER_MAX_SECS + 10).contains(&offset));
    }

    #[test]
    fn activity_scheduler_enforces_in_flight_manual_debounce_and_failure_backoff() {
        let start = Instant::now();
        let mut sched = ActivityRefreshScheduler::with_seed(99);
        let p = sample(1003, 10, 1_000, 10_000_000);
        sched.on_initialized(Some(&[p]));

        assert!(sched.can_trigger_manual_refresh(start));
        sched.record_fetch_started(start);
        assert!(sched.is_in_flight());
        assert!(!sched.can_trigger_manual_refresh(start + Duration::from_secs(60)));

        let fail_at = start + Duration::from_secs(5);
        sched.record_fetch_failed(fail_at, false);
        assert!(!sched.is_in_flight());
        assert!(!sched.is_sign_in_hold());
        assert_eq!(sched.consecutive_failures(), 1);
        assert!(!sched.can_trigger_manual_refresh(start + Duration::from_secs(29)));
        assert!(sched.can_trigger_manual_refresh(start + Duration::from_secs(30)));
        assert!(!sched.can_trigger_expand_refresh(fail_at + Duration::from_secs(59)));
        assert!(sched.can_trigger_expand_refresh(fail_at + Duration::from_secs(60)));
    }

    #[test]
    fn sign_in_hold_and_three_consecutive_failures_gate_auto_and_expand_until_manual_success() {
        let start = Instant::now();
        let mut sched = ActivityRefreshScheduler::with_seed(202);
        let mut p = sample(1004, 10, 1_000, 10_000_000);
        sched.on_initialized(Some(&[p]));

        // 1st and 2nd non-hold failures (e.g. TimedOut or Execution) do NOT hold yet.
        for i in 0_u64..2 {
            let t = start + Duration::from_secs(i * 400);
            sched.record_fetch_started(t);
            sched.record_fetch_failed(t + Duration::from_secs(28), false);
            assert!(!sched.is_sign_in_hold());
            assert_eq!(sched.consecutive_failures(), (i + 1) as u8);
        }

        // 3rd consecutive failure engages hold -> blocks both auto and expand refreshes.
        let third = start + Duration::from_secs(800);
        sched.record_fetch_started(third);
        sched.record_fetch_failed(third + Duration::from_secs(28), false);
        assert_eq!(sched.consecutive_failures(), MAX_CONSECUTIVE_FAILURES_BEFORE_HOLD);
        assert!(sched.is_sign_in_hold());

        let later = third + Duration::from_secs(3600);
        p.cpu_time_100ns += 500 * 10_000;
        p.write_bytes += 5_000_000;
        assert!(sched.observe_processes(later, Some(&[p])));
        assert!(!sched.should_trigger_activity_refresh(later + Duration::from_secs(60)));
        assert!(!sched.can_trigger_expand_refresh(later + Duration::from_secs(60)));

        // Manual refresh succeeds -> clears hold and resets failure count.
        assert!(sched.can_trigger_manual_refresh(later));
        sched.record_fetch_started(later);
        sched.record_fetch_succeeded();
        assert!(!sched.is_sign_in_hold());
        assert_eq!(sched.consecutive_failures(), 0);
        assert!(sched.can_trigger_expand_refresh(later + Duration::from_secs(30)));

        // Explicit SignInRequired (`hold_auto_refresh = true`) immediately pauses auto and expand.
        let sign_in_start = later + Duration::from_secs(1000);
        sched.record_fetch_started(sign_in_start);
        sched.record_fetch_failed(sign_in_start + Duration::from_secs(2), true);
        assert!(sched.is_sign_in_hold());

        let much_later = sign_in_start + Duration::from_secs(3600);
        p.cpu_time_100ns += 500 * 10_000;
        p.write_bytes += 5_000_000;
        assert!(sched.observe_processes(much_later, Some(&[p])));
        assert!(!sched.should_trigger_activity_refresh(much_later + Duration::from_secs(60)));
        assert!(!sched.can_trigger_expand_refresh(much_later + Duration::from_secs(60)));

        // Manual refresh succeeds -> clears sign-in hold.
        assert!(sched.can_trigger_manual_refresh(much_later));
        sched.record_fetch_started(much_later);
        sched.record_fetch_succeeded();
        assert!(!sched.is_sign_in_hold());
        assert_eq!(sched.consecutive_failures(), 0);
        assert!(sched.can_trigger_expand_refresh(much_later + Duration::from_secs(30)));
    }

    #[test]
    fn auto_refresh_toggle_off_clears_pending_and_toggle_on_syncs_baseline_without_false_trigger() {
        let start = Instant::now();
        let mut sched = ActivityRefreshScheduler::with_seed(77);
        let p0 = sample(1005, 10, 1_000, 10_000_000);
        let p1 = sample(1005, 10, 1_500, 15_000_000);
        let p2 = sample(1005, 10, 3_000, 30_000_000);
        let p3 = sample(1005, 10, 3_600, 36_000_000);

        sched.on_initialized(Some(&[p0]));
        sched.record_fetch_started(start);
        sched.record_fetch_succeeded();

        // Activity arrives and queues a pending refresh.
        assert!(sched.observe_processes(start + Duration::from_secs(10), Some(&[p1])));

        // Disabling auto-refresh clears the queued pending trigger so it will never fire later.
        sched.clear_pending_activity();
        let after_cd =
            start + Duration::from_secs(ACTIVITY_COOLDOWN_MAX_SECS + ACTIVITY_BUFFER_MAX_SECS + 10);
        assert!(!sched.should_trigger_activity_refresh(after_cd));

        // While disabled, process counters grew to p2. Re-enabling syncs baseline to p2.
        sched.sync_activity_baseline(Some(&[p2]));
        assert!(!sched.observe_processes(after_cd + Duration::from_secs(1), Some(&[p2])));
        assert!(!sched.should_trigger_activity_refresh(after_cd + Duration::from_secs(60)));

        // Genuine new activity p3 after re-enabling schedules normally.
        assert!(sched.observe_processes(after_cd + Duration::from_secs(5), Some(&[p3])));
        assert!(sched.should_trigger_activity_refresh(
            after_cd + Duration::from_secs(5 + ACTIVITY_BUFFER_MAX_SECS),
        ));
    }

    #[test]
    fn fetch_completion_preserves_in_flight_external_activity_and_triggers_after_cooldown() {
        let start = Instant::now();
        let mut sched = ActivityRefreshScheduler::with_seed(505);
        let p0 = sample(1006, 10, 1_000, 10_000_000);
        let p1 = sample(1006, 10, 1_400, 14_000_000);
        let p2 = sample(1006, 10, 1_800, 18_000_000);
        sched.on_initialized(Some(&[p0]));

        // External activity observed while a fetch is in flight schedules `pending_due_at`.
        sched.record_fetch_started(start);
        assert!(sched.observe_processes(start + Duration::from_secs(5), Some(&[p1])));

        // Fetch completion must NOT wipe `pending_due_at` or existing baselines.
        sched.record_fetch_succeeded();
        assert!(!sched.should_trigger_activity_refresh(start + Duration::from_secs(60)));
        let after_first_cd =
            start + Duration::from_secs(ACTIVITY_COOLDOWN_MAX_SECS + ACTIVITY_BUFFER_MAX_SECS);
        assert!(
            sched.should_trigger_activity_refresh(after_first_cd),
            "activity observed during fetch must still trigger follow-up refresh after cooldown"
        );

        // Same invariant holds for non-hold fetch failures: external activity during a failing
        // fetch survives `record_fetch_failed` and triggers once cooldown & backoff elapse.
        sched.record_fetch_started(after_first_cd);
        assert!(sched.observe_processes(after_first_cd + Duration::from_secs(5), Some(&[p2])));
        sched.record_fetch_failed(after_first_cd + Duration::from_secs(10), false);
        assert!(!sched.should_trigger_activity_refresh(after_first_cd + Duration::from_secs(60)));
        let after_second_cd = after_first_cd
            + Duration::from_secs(ACTIVITY_COOLDOWN_MAX_SECS + ACTIVITY_BUFFER_MAX_SECS);
        assert!(
            sched.should_trigger_activity_refresh(after_second_cd),
            "activity observed during a failed fetch must survive until cooldown expires"
        );
    }

    #[test]
    fn win32_process_enumeration_succeeds_and_honors_own_pid_guard() {
        let initial =
            sample_external_agy_processes().expect("Win32 process snapshot should succeed");
        let self_pid = std::process::id();
        assert!(initial.iter().all(|s| s.pid != self_pid));

        if let Some(first) = initial.first() {
            let pid = first.pid;
            let guard = register_own_agy_pid(pid);
            let filtered =
                sample_external_agy_processes().expect("Win32 process snapshot should succeed");
            assert!(
                filtered.iter().all(|s| s.pid != pid),
                "registered own PID {pid} must be excluded from external process snapshot"
            );
            drop(guard);
            assert!(sample_external_agy_processes().is_some());
        }
    }
}
