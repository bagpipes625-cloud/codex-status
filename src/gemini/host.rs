//! Hidden ConPTY host for the official interactive Antigravity CLI (`agy.exe`).
//!
//! Launches `agy.exe --settings <temp_settings.json>` inside a windowless Windows
//! Pseudo Console (ConPTY) with a kill-on-close `JobObject`, draining PTY output
//! on a lightweight background thread. Quota refreshes are driven by the official
//! `statusLine` command bridge and on-demand humanized `/usage` + smart `Esc`
//! keystroke sequences (zero LLM tokens).

use crate::settings::write_json_atomic;
use crate::winutil::{JitterRng, wide0};
use chrono::Utc;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsString, c_void};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use windows::Win32::Foundation::{
    CloseHandle, E_HANDLE, GlobalFree, HANDLE, HGLOBAL, WAIT_OBJECT_0,
};
use windows::Win32::Networking::WinHttp::{
    WINHTTP_CURRENT_USER_IE_PROXY_CONFIG, WinHttpGetIEProxyConfigForCurrentUser,
};
use windows::Win32::System::Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, ResumeThread, STARTF_USESHOWWINDOW,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{PCWSTR, PWSTR};
use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;

const PTY_COLS: i16 = 120;
const PTY_ROWS: i16 = 30;
const GRACEFUL_STOP_FIRST_WAIT_MS: u32 = 150;
const GRACEFUL_STOP_SECOND_WAIT_MS: u32 = 650;
const PROCESS_STOP_WAIT_MS: u32 = 2_000;
const USAGE_ESC_TO_CLEAR_MIN_MS: u64 = 60;
const USAGE_ESC_TO_CLEAR_MAX_MS: u64 = 120;
const USAGE_CLEAR_SETTLE_MIN_MS: u64 = 80;
const USAGE_CLEAR_SETTLE_MAX_MS: u64 = 160;
const USAGE_CHAR_DELAY_MIN_MS: u64 = 50;
const USAGE_CHAR_DELAY_MAX_MS: u64 = 150;
const USAGE_ENTER_DELAY_MIN_MS: u64 = 100;
const USAGE_ENTER_DELAY_MAX_MS: u64 = 300;
const USAGE_POLL_INTERVAL_MS: u64 = 200;
const USAGE_POST_UPDATE_CLOSE_MIN_MS: u64 = 1_000;
const USAGE_POST_UPDATE_CLOSE_MAX_MS: u64 = 3_000;
const USAGE_FALLBACK_CLOSE_MIN_MS: u64 = 8_000;
const USAGE_FALLBACK_CLOSE_MAX_MS: u64 = 12_000;
const USAGE_SLEEP_SLICE_MS: u64 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UsageKeystrokeTiming {
    esc_to_clear_ms: u64,
    clear_settle_ms: u64,
    char_delays_ms: [u64; 5],
    enter_delay_ms: u64,
    post_update_close_delay_ms: u64,
    fallback_close_timeout_ms: u64,
}

impl UsageKeystrokeTiming {
    fn random() -> Self {
        Self::from_rng(&mut JitterRng::new())
    }

    #[cfg(test)]
    fn from_seed(seed: u64) -> Self {
        Self::from_rng(&mut JitterRng::from_seed(seed))
    }

    fn from_rng(rng: &mut JitterRng) -> Self {
        let esc_to_clear_ms =
            rng.next_range_inclusive(USAGE_ESC_TO_CLEAR_MIN_MS, USAGE_ESC_TO_CLEAR_MAX_MS);
        let clear_settle_ms =
            rng.next_range_inclusive(USAGE_CLEAR_SETTLE_MIN_MS, USAGE_CLEAR_SETTLE_MAX_MS);
        let char_delays_ms = [
            rng.next_range_inclusive(USAGE_CHAR_DELAY_MIN_MS, USAGE_CHAR_DELAY_MAX_MS),
            rng.next_range_inclusive(USAGE_CHAR_DELAY_MIN_MS, USAGE_CHAR_DELAY_MAX_MS),
            rng.next_range_inclusive(USAGE_CHAR_DELAY_MIN_MS, USAGE_CHAR_DELAY_MAX_MS),
            rng.next_range_inclusive(USAGE_CHAR_DELAY_MIN_MS, USAGE_CHAR_DELAY_MAX_MS),
            rng.next_range_inclusive(USAGE_CHAR_DELAY_MIN_MS, USAGE_CHAR_DELAY_MAX_MS),
        ];
        let enter_delay_ms =
            rng.next_range_inclusive(USAGE_ENTER_DELAY_MIN_MS, USAGE_ENTER_DELAY_MAX_MS);
        let post_update_close_delay_ms = rng
            .next_range_inclusive(USAGE_POST_UPDATE_CLOSE_MIN_MS, USAGE_POST_UPDATE_CLOSE_MAX_MS);
        let fallback_close_timeout_ms =
            rng.next_range_inclusive(USAGE_FALLBACK_CLOSE_MIN_MS, USAGE_FALLBACK_CLOSE_MAX_MS);
        Self {
            esc_to_clear_ms,
            clear_settle_ms,
            char_delays_ms,
            enter_delay_ms,
            post_update_close_delay_ms,
            fallback_close_timeout_ms,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AgyHostConfig {
    pub workspace_dir: PathBuf,
    pub settings_path: PathBuf,
    pub quota_path: PathBuf,
    pub bridge_exe: PathBuf,
}

impl AgyHostConfig {
    pub fn from_paths(
        workspace_dir: PathBuf,
        settings_path: PathBuf,
        quota_path: PathBuf,
    ) -> std::io::Result<Self> {
        let bridge_exe = std::env::current_exe()?;
        Ok(Self { workspace_dir, settings_path, quota_path, bridge_exe })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeminiHostStatus {
    Running { started_at: Instant },
    Stopped,
    NotInstalled,
}

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("Antigravity CLI (agy) is not installed")]
    AgyNotFound,
    #[error("Could not prepare agy workspace or settings: {0}")]
    Io(#[from] std::io::Error),
    #[error("Could not start hidden ConPTY host for agy: {0}")]
    Windows(#[from] windows::core::Error),
}

struct OwnedHandle(HANDLE);

unsafe impl Send for OwnedHandle {}

impl OwnedHandle {
    fn raw(&self) -> HANDLE {
        self.0
    }

    fn take(&mut self) -> HANDLE {
        let h = self.0;
        self.0 = HANDLE::default();
        h
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = HANDLE::default();
        }
    }
}

struct OwnedPseudoConsole(HPCON);

unsafe impl Send for OwnedPseudoConsole {}

impl Drop for OwnedPseudoConsole {
    fn drop(&mut self) {
        if self.0.0 != 0 {
            unsafe {
                ClosePseudoConsole(self.0);
            }
            self.0 = HPCON(0);
        }
    }
}

struct ProcThreadAttrList {
    // Store as usize words to guarantee pointer alignment for the opaque Windows structure.
    _buffer: Vec<usize>,
    ptr: LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl ProcThreadAttrList {
    fn new_with_pseudoconsole(hpc: HPCON) -> windows::core::Result<Self> {
        let mut size = 0usize;
        unsafe {
            let _ = InitializeProcThreadAttributeList(None, 1, None, &mut size);
        }
        if size == 0 {
            return Err(windows::core::Error::from_thread());
        }
        let words = size.div_ceil(size_of::<usize>());
        let mut buffer = vec![0usize; words];
        let ptr = LPPROC_THREAD_ATTRIBUTE_LIST(buffer.as_mut_ptr().cast());
        unsafe {
            InitializeProcThreadAttributeList(Some(ptr), 1, None, &mut size)?;
            if let Err(err) = UpdateProcThreadAttribute(
                ptr,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                Some(hpc.0 as *const c_void),
                size_of::<HPCON>(),
                None,
                None,
            ) {
                DeleteProcThreadAttributeList(ptr);
                return Err(err);
            }
        }
        Ok(Self { _buffer: buffer, ptr })
    }
}

impl Drop for ProcThreadAttrList {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.ptr);
        }
    }
}

pub(crate) struct HostedAgy {
    // Drop order matters: close JobObject first to terminate the entire process tree,
    // then close PseudoConsole so the output pipe hits EOF and the drain thread exits.
    job: Option<OwnedHandle>,
    pty: Option<OwnedPseudoConsole>,
    pty_input_write: Arc<Mutex<Option<File>>>,
    quota_path: PathBuf,
    cancel: Arc<AtomicBool>,
    usage_refresh_in_flight: Arc<AtomicBool>,
    process: Option<OwnedHandle>,
    drain_thread: Option<thread::JoinHandle<()>>,
    #[cfg(test)]
    captured_output: Arc<Mutex<Vec<u8>>>,
    pid: u32,
    started_at: Instant,
    started_unix: i64,
}

struct InFlightGuard(Arc<AtomicBool>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn sleep_interruptible(total_ms: u64, cancel: &AtomicBool) -> bool {
    let mut remaining = total_ms;
    while remaining > 0 {
        if cancel.load(Ordering::Acquire) {
            return false;
        }
        let step = remaining.min(USAGE_SLEEP_SLICE_MS);
        thread::sleep(Duration::from_millis(step));
        remaining -= step;
    }
    !cancel.load(Ordering::Acquire)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SmartPanelWaitOutcome {
    UpdatedThenClosed,
    FallbackTimeout,
    Cancelled,
}

fn quota_file_mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

fn has_quota_file_advanced(path: &Path, baseline: Option<SystemTime>) -> bool {
    let Some(current) = quota_file_mtime(path) else {
        return false;
    };
    match baseline {
        Some(prev) => current > prev,
        None => true,
    }
}

fn wait_for_usage_panel_close<F>(
    post_update_delay_ms: u64,
    fallback_timeout_ms: u64,
    poll_interval_ms: u64,
    cancel: &AtomicBool,
    mut has_updated: F,
) -> SmartPanelWaitOutcome
where
    F: FnMut() -> bool,
{
    let start = Instant::now();
    let fallback_timeout = Duration::from_millis(fallback_timeout_ms);
    let poll_interval = Duration::from_millis(poll_interval_ms.max(1));
    loop {
        if cancel.load(Ordering::Acquire) {
            return SmartPanelWaitOutcome::Cancelled;
        }
        if has_updated() {
            return if sleep_interruptible(post_update_delay_ms, cancel) {
                SmartPanelWaitOutcome::UpdatedThenClosed
            } else {
                SmartPanelWaitOutcome::Cancelled
            };
        }
        let elapsed = start.elapsed();
        if elapsed >= fallback_timeout {
            return SmartPanelWaitOutcome::FallbackTimeout;
        }
        let step = (fallback_timeout - elapsed).min(poll_interval);
        let step_ms = u64::try_from(step.as_millis()).unwrap_or(u64::MAX).max(1);
        if !sleep_interruptible(step_ms, cancel) {
            return SmartPanelWaitOutcome::Cancelled;
        }
    }
}

fn write_pty_bytes(input: &Mutex<Option<File>>, cancel: &AtomicBool, bytes: &[u8]) -> bool {
    if cancel.load(Ordering::Acquire) {
        return false;
    }
    let Ok(mut guard) = input.lock() else {
        return false;
    };
    if cancel.load(Ordering::Acquire) {
        return false;
    }
    let Some(ref mut file) = *guard else {
        return false;
    };
    file.write_all(bytes).is_ok() && file.flush().is_ok()
}

impl HostedAgy {
    fn is_alive(&self) -> bool {
        let Some(ref proc_handle) = self.process else {
            return false;
        };
        unsafe { WaitForSingleObject(proc_handle.raw(), 0) != WAIT_OBJECT_0 }
    }

    /// Triggers an asynchronous built-in `/usage` refresh inside the hosted `agy` TUI
    /// (zero LLM tokens) without blocking the UI thread.
    ///
    /// Returns `Ok(true)` if a new refresh sequence was dispatched, or `Ok(false)` if
    /// another `/usage` sequence is already in flight.
    pub(crate) fn trigger_usage_refresh(&mut self) -> windows::core::Result<bool> {
        if !self.is_alive() || self.cancel.load(Ordering::Acquire) {
            return Err(windows::core::Error::from_hresult(E_HANDLE));
        }
        if self
            .usage_refresh_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(false);
        }
        let input = Arc::clone(&self.pty_input_write);
        let quota_path = self.quota_path.clone();
        let cancel = Arc::clone(&self.cancel);
        let in_flight = Arc::clone(&self.usage_refresh_in_flight);
        let timing = UsageKeystrokeTiming::random();
        let spawned = thread::Builder::new()
            .name("codex-status-agy-usage".to_owned())
            .stack_size(128 * 1024)
            .spawn(move || {
                let _guard = InFlightGuard(in_flight);
                let baseline_mtime = quota_file_mtime(&quota_path);
                // 1. Esc (dismiss any open panel/completion), pause 60–120 ms so terminals do not
                //    parse Esc+Ctrl+U as Alt+Ctrl+U, then Ctrl+U (clear any stray input).
                if !write_pty_bytes(&input, &cancel, b"\x1b") {
                    return;
                }
                if !sleep_interruptible(timing.esc_to_clear_ms, &cancel) {
                    return;
                }
                if !write_pty_bytes(&input, &cancel, b"\x15") {
                    return;
                }
                if !sleep_interruptible(timing.clear_settle_ms, &cancel) {
                    return;
                }
                // 2. Type `/usage` character-by-character with randomized 50–150 ms gaps to
                //    avoid TUI slash-completion races, then wait 100–300 ms before Enter.
                let cmd = b"/usage";
                for (idx, byte) in cmd.iter().enumerate() {
                    if !write_pty_bytes(&input, &cancel, std::slice::from_ref(byte)) {
                        return;
                    }
                    if let Some(&delay_ms) = timing.char_delays_ms.get(idx)
                        && !sleep_interruptible(delay_ms, &cancel)
                    {
                        return;
                    }
                }
                if !sleep_interruptible(timing.enter_delay_ms, &cancel) {
                    return;
                }
                if !write_pty_bytes(&input, &cancel, b"\r") {
                    return;
                }
                // 3. Poll `agy-quota.json` mtime every ~200 ms (metadata-only, zero lock
                //    contention). Once updated, dwell a natural 1–3 s before pressing Esc;
                //    under slow networks fall back after a randomized 8–12 s cap.
                let wait_outcome = wait_for_usage_panel_close(
                    timing.post_update_close_delay_ms,
                    timing.fallback_close_timeout_ms,
                    USAGE_POLL_INTERVAL_MS,
                    &cancel,
                    || has_quota_file_advanced(&quota_path, baseline_mtime),
                );
                if wait_outcome == SmartPanelWaitOutcome::Cancelled {
                    return;
                }
                let _ = write_pty_bytes(&input, &cancel, b"\x1b");
            });
        if spawned.is_err() {
            self.usage_refresh_in_flight.store(false, Ordering::Release);
            return Err(windows::core::Error::from_hresult(E_HANDLE));
        }
        Ok(true)
    }

    fn try_graceful_exit(&mut self) {
        if !self.is_alive() {
            return;
        }
        let Some(ref proc_handle) = self.process else {
            return;
        };
        let proc_raw = proc_handle.raw();
        let Ok(mut guard) = self.pty_input_write.lock() else {
            return;
        };
        let Some(ref mut input_write) = *guard else {
            return;
        };
        let _ = input_write.write_all(&[0x03_u8]);
        let _ = input_write.flush();
        if unsafe { WaitForSingleObject(proc_raw, GRACEFUL_STOP_FIRST_WAIT_MS) } == WAIT_OBJECT_0 {
            return;
        }
        let _ = input_write.write_all(&[0x03_u8]);
        let _ = input_write.flush();
        unsafe {
            let _ = WaitForSingleObject(proc_raw, GRACEFUL_STOP_SECOND_WAIT_MS);
        }
    }

    fn shutdown(&mut self) {
        // 0. Cancel any in-flight `/usage` writer so it stops touching PTY stdin.
        self.cancel.store(true, Ordering::Release);
        // 1. Attempt a brief graceful exit (Ctrl+C via PTY stdin) before hard termination so
        //    agy can flush session/state files cleanly.
        self.try_graceful_exit();
        // 2. Closing the kill-on-close JobObject terminates agy.exe and any remaining descendants.
        self.job = None;
        // 3. Closing the PseudoConsole releases conhost and causes pty_output_read to hit EOF.
        self.pty = None;
        // 4. Close our write end of PTY stdin under the mutex so no writer can use-after-close.
        if let Ok(mut guard) = self.pty_input_write.lock() {
            *guard = None;
        }
        // 5. Reap process handle with a bounded wait.
        if let Some(proc_handle) = self.process.take() {
            unsafe {
                let _ = WaitForSingleObject(proc_handle.raw(), PROCESS_STOP_WAIT_MS);
            }
        }
        // 6. Join the output drain thread (already unblocked by ClosePseudoConsole).
        if let Some(handle) = self.drain_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for HostedAgy {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub struct GeminiHost {
    config: AgyHostConfig,
    session: Option<HostedAgy>,
}

impl GeminiHost {
    pub fn new(config: AgyHostConfig) -> Self {
        Self { config, session: None }
    }

    pub fn config(&self) -> &AgyHostConfig {
        &self.config
    }

    pub fn quota_path(&self) -> &Path {
        &self.config.quota_path
    }

    pub fn is_running(&mut self) -> bool {
        if let Some(ref session) = self.session {
            if session.is_alive() {
                return true;
            }
            self.session = None;
        }
        false
    }

    pub fn pid(&mut self) -> Option<u32> {
        if self.is_running() { self.session.as_ref().map(|s| s.pid) } else { None }
    }

    pub fn started_unix(&self) -> Option<i64> {
        self.session.as_ref().map(|s| s.started_unix)
    }

    #[cfg(test)]
    pub(crate) fn is_usage_refresh_in_flight(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.usage_refresh_in_flight.load(Ordering::Acquire))
    }

    #[cfg(test)]
    pub(crate) fn captured_output_lossy(&self) -> String {
        self.session
            .as_ref()
            .and_then(|s| s.captured_output.lock().ok())
            .map(|buf| String::from_utf8_lossy(&buf).into_owned())
            .unwrap_or_default()
    }

    pub fn status(&mut self) -> GeminiHostStatus {
        if self.is_running()
            && let Some(ref session) = self.session
        {
            return GeminiHostStatus::Running { started_at: session.started_at };
        }
        if resolve_agy_binary().is_none() {
            GeminiHostStatus::NotInstalled
        } else {
            GeminiHostStatus::Stopped
        }
    }

    pub fn start(&mut self) -> Result<(), HostError> {
        if self.is_running() {
            return Ok(());
        }
        let session = spawn_hosted_agy_from_config(&self.config)?;
        self.session = Some(session);
        Ok(())
    }

    pub(crate) fn install_session(&mut self, session: HostedAgy) -> Option<HostedAgy> {
        self.session.replace(session)
    }

    pub(crate) fn take_session(&mut self) -> Option<HostedAgy> {
        self.session.take()
    }

    pub(crate) fn trigger_usage_refresh(&mut self) -> windows::core::Result<bool> {
        if !self.is_running() {
            return Err(windows::core::Error::from_hresult(E_HANDLE));
        }
        let Some(ref mut session) = self.session else {
            return Err(windows::core::Error::from_hresult(E_HANDLE));
        };
        session.trigger_usage_refresh()
    }

    pub fn stop(&mut self) {
        self.session = None;
    }
}

pub(crate) fn spawn_hosted_agy_from_config(config: &AgyHostConfig) -> Result<HostedAgy, HostError> {
    let agy_exe = resolve_agy_binary().ok_or(HostError::AgyNotFound)?;
    spawn_hosted_agy(&agy_exe, config)
}

impl Drop for GeminiHost {
    fn drop(&mut self) {
        self.stop();
    }
}

const LEGACY_BRIDGE_SCRIPT_NAME: &str = "bridge.cmd";
const ENV_BRIDGE_CMD: &str = "CODEX_STATUS_BRIDGE_CMD";
// Single quote-free ASCII token so agy's `cmd /C <command>` launcher never escapes `"`
// into `\"` (Go/Rust Windows arg escaping) and never triggers `cmd /C` outer-quote stripping.
// The actual quoted Unicode paths live inside the UTF-16 `CODEX_STATUS_BRIDGE_CMD` env var.
const STATUSLINE_BRIDGE_COMMAND: &str = "%CODEX_STATUS_BRIDGE_CMD%";

pub fn build_statusline_command() -> &'static str {
    STATUSLINE_BRIDGE_COMMAND
}

fn build_bridge_command_env_value(config: &AgyHostConfig) -> OsString {
    let mut cmd = OsString::from("\"");
    cmd.push(config.bridge_exe.as_os_str());
    cmd.push("\" --statusline-bridge \"");
    cmd.push(config.quota_path.as_os_str());
    cmd.push("\"");
    cmd
}

pub fn build_statusline_settings_json(workspace_dir: &Path) -> Value {
    json!({
        "trustedWorkspaces": [workspace_dir.to_string_lossy()],
        "statusLine": {
            "type": "command",
            "command": build_statusline_command(),
            "enabled": true,
            "stack_with_default": false
        }
    })
}

fn build_conpty_startup_info(attr_list: LPPROC_THREAD_ATTRIBUTE_LIST) -> STARTUPINFOEXW {
    let mut startup_info = STARTUPINFOEXW::default();
    startup_info.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    // Set STARTF_USESTDHANDLES with null std handles so Windows binds the child's
    // console stdio to the PseudoConsole instead of inheriting redirected parent pipes,
    // and STARTF_USESHOWWINDOW + SW_HIDE (never CREATE_NO_WINDOW) so ConPTY never
    // flashes a visible console window on launch.
    startup_info.StartupInfo.dwFlags = STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW;
    startup_info.StartupInfo.wShowWindow = SW_HIDE.0 as u16;
    startup_info.lpAttributeList = attr_list;
    startup_info
}

struct DrainGuard {
    pty: Option<OwnedPseudoConsole>,
    drain_thread: Option<thread::JoinHandle<()>>,
}

impl DrainGuard {
    fn into_parts(mut self) -> (OwnedPseudoConsole, thread::JoinHandle<()>) {
        let pty = self.pty.take().expect("pty present");
        let drain_thread = self.drain_thread.take().expect("drain thread present");
        (pty, drain_thread)
    }
}

impl Drop for DrainGuard {
    fn drop(&mut self) {
        // ClosePseudoConsole first so conhost exits and the output pipe hits EOF,
        // then join the drain thread so no error path can stall or leak.
        self.pty = None;
        if let Some(handle) = self.drain_thread.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_hosted_agy(agy_exe: &Path, config: &AgyHostConfig) -> Result<HostedAgy, HostError> {
    fs::create_dir_all(&config.workspace_dir)?;
    if let Some(parent) = config.quota_path.parent() {
        fs::create_dir_all(parent)?;
    }

    // Clean up any legacy bridge.cmd left over from v0.6.22/v0.6.23 workspaces.
    let _ = fs::remove_file(config.workspace_dir.join(LEGACY_BRIDGE_SCRIPT_NAME));

    let settings_json = build_statusline_settings_json(&config.workspace_dir);
    write_json_atomic(&config.settings_path, &settings_json)?;

    // Create two anonymous pipes for ConPTY I/O (non-inheritable).
    let mut pty_in_read = HANDLE::default();
    let mut pty_in_write = HANDLE::default();
    unsafe {
        CreatePipe(&mut pty_in_read, &mut pty_in_write, None, 0)?;
    }
    let pty_in_read = OwnedHandle(pty_in_read);
    let mut pty_in_write = OwnedHandle(pty_in_write);

    let mut pty_out_read = HANDLE::default();
    let mut pty_out_write = HANDLE::default();
    unsafe {
        CreatePipe(&mut pty_out_read, &mut pty_out_write, None, 0)?;
    }
    let mut pty_out_read = OwnedHandle(pty_out_read);
    let pty_out_write = OwnedHandle(pty_out_write);

    let hpc = unsafe {
        CreatePseudoConsole(
            COORD { X: PTY_COLS, Y: PTY_ROWS },
            pty_in_read.raw(),
            pty_out_write.raw(),
            0,
        )?
    };
    let pty = OwnedPseudoConsole(hpc);

    // ConPTY duplicated its own ends; close our copies immediately.
    drop(pty_in_read);
    drop(pty_out_write);

    // Start the ConPTY output drain thread BEFORE spawning the child process so every
    // subsequent error path (and ClosePseudoConsole) is guaranteed to have an active reader.
    #[cfg(test)]
    let captured_output = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    #[cfg(test)]
    let captured_for_thread = captured_output.clone();
    let raw_read = pty_out_read.take();
    let mut pipe = unsafe { File::from_raw_handle(raw_read.0) };
    let drain_thread = match thread::Builder::new()
        .name("codex-status-agy-pty-drain".to_owned())
        .stack_size(128 * 1024)
        .spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        #[cfg(test)]
                        if let Ok(mut guard) = captured_for_thread.lock()
                            && guard.len() < 8192
                        {
                            let take = n.min(8192 - guard.len());
                            guard.extend_from_slice(&buf[..take]);
                        }
                        #[cfg(not(test))]
                        let _ = n;
                    }
                }
            }
        }) {
        Ok(handle) => handle,
        Err(err) => {
            // Drop `pty` after releasing the read end (already moved into closure and dropped on
            // spawn failure), so ClosePseudoConsole cannot block on a full output pipe.
            drop(pty);
            return Err(HostError::Io(err));
        }
    };
    let drain_guard = DrainGuard { pty: Some(pty), drain_thread: Some(drain_thread) };

    let attr_list =
        ProcThreadAttrList::new_with_pseudoconsole(drain_guard.pty.as_ref().expect("pty").0)?;
    let startup_info = build_conpty_startup_info(attr_list.ptr);

    let app_wide = wide0(agy_exe);
    let cmd_str =
        format!("\"{}\" --settings \"{}\"", agy_exe.display(), config.settings_path.display());
    let mut cmd_wide = wide0(&cmd_str);
    let cwd_wide = wide0(&config.workspace_dir);
    let env_block = build_child_environment(config);

    let mut proc_info = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessW(
            PCWSTR(app_wide.as_ptr()),
            Some(PWSTR(cmd_wide.as_mut_ptr())),
            None,
            None,
            false,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
            Some(env_block.as_ptr().cast()),
            PCWSTR(cwd_wide.as_ptr()),
            &startup_info.StartupInfo,
            &mut proc_info,
        )?;
    }
    drop(attr_list);

    let process_handle = OwnedHandle(proc_info.hProcess);
    let thread_handle = OwnedHandle(proc_info.hThread);
    let pid = proc_info.dwProcessId;

    // Assign to a kill-on-close JobObject WITHOUT ActiveProcessLimit so agy can spawn
    // `codex-status.exe --statusline-bridge` and helper processes normally.
    let job = match assign_kill_on_close_job(process_handle.raw()) {
        Ok(job) => job,
        Err(err) => {
            unsafe {
                let _ = TerminateProcess(process_handle.raw(), 1);
            }
            return Err(HostError::Windows(err));
        }
    };

    let started_unix = Utc::now().timestamp();
    let resume_res = unsafe { ResumeThread(thread_handle.raw()) };
    if resume_res == u32::MAX {
        let err = windows::core::Error::from_thread();
        unsafe {
            let _ = TerminateProcess(process_handle.raw(), 1);
        }
        return Err(HostError::Windows(err));
    }
    drop(thread_handle);

    let (pty, drain_thread) = drain_guard.into_parts();
    let pty_input_write = unsafe { File::from_raw_handle(pty_in_write.take().0) };
    Ok(HostedAgy {
        job: Some(job),
        pty: Some(pty),
        pty_input_write: Arc::new(Mutex::new(Some(pty_input_write))),
        quota_path: config.quota_path.clone(),
        cancel: Arc::new(AtomicBool::new(false)),
        usage_refresh_in_flight: Arc::new(AtomicBool::new(false)),
        process: Some(process_handle),
        drain_thread: Some(drain_thread),
        #[cfg(test)]
        captured_output,
        pid,
        started_at: Instant::now(),
        started_unix,
    })
}

fn assign_kill_on_close_job(process: HANDLE) -> windows::core::Result<OwnedHandle> {
    unsafe {
        let job = OwnedHandle(CreateJobObjectW(None, None)?);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job.raw(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )?;
        AssignProcessToJobObject(job.raw(), process)?;
        Ok(job)
    }
}

fn build_child_environment(config: &AgyHostConfig) -> Vec<u16> {
    let mut vars: BTreeMap<String, (OsString, OsString)> = BTreeMap::new();
    for (k, v) in std::env::vars_os() {
        let upper = k.to_string_lossy().to_ascii_uppercase();
        vars.insert(upper, (k, v));
    }
    vars.insert(
        "AGY_DISABLE_AUTO_UPDATE".to_owned(),
        (OsString::from("AGY_DISABLE_AUTO_UPDATE"), OsString::from("1")),
    );
    vars.insert(
        "AGY_CLI_DISABLE_AUTO_UPDATE".to_owned(),
        (OsString::from("AGY_CLI_DISABLE_AUTO_UPDATE"), OsString::from("1")),
    );
    // Pass Unicode paths via UTF-16 environment block so `%CODEX_STATUS_BRIDGE_CMD%` works with
    // spaces/CJK paths without a temporary `bridge.cmd` or literal quotes in `statusLine.command`.
    vars.insert(
        ENV_BRIDGE_CMD.to_owned(),
        (OsString::from(ENV_BRIDGE_CMD), build_bridge_command_env_value(config)),
    );

    let has_env_proxy =
        ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"].iter().any(|key| vars.contains_key(*key));
    if !has_env_proxy && let Some(resolved) = resolve_static_windows_proxy() {
        vars.insert(
            "HTTP_PROXY".to_owned(),
            (OsString::from("HTTP_PROXY"), OsString::from(&resolved.server)),
        );
        vars.insert(
            "HTTPS_PROXY".to_owned(),
            (OsString::from("HTTPS_PROXY"), OsString::from(&resolved.server)),
        );
        if !vars.contains_key("NO_PROXY") {
            let no_proxy = format_no_proxy(resolved.bypass.as_deref());
            vars.insert(
                "NO_PROXY".to_owned(),
                (OsString::from("NO_PROXY"), OsString::from(no_proxy)),
            );
        }
    }

    let mut block = Vec::new();
    for (_, (k, v)) in vars {
        block.extend(k.encode_wide());
        block.push(b'=' as u16);
        block.extend(v.encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

pub fn resolve_agy_binary() -> Option<PathBuf> {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if !dir.is_absolute() {
                continue;
            }
            let candidate = dir.join("agy.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        let candidate = PathBuf::from(local_app_data).join("agy").join("bin").join("agy.exe");
        if candidate.is_absolute() && candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn pwstr_to_string_and_free(ptr: PWSTR) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let text = unsafe { ptr.to_string().ok() };
    unsafe {
        let _ = GlobalFree(Some(HGLOBAL(ptr.0.cast())));
    }
    text.filter(|s| !s.trim().is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StaticWindowsProxy {
    server: String,
    bypass: Option<String>,
}

/// Reads only the static fixed Windows proxy (IE `lpszProxy` / registry `ProxyServer`) and its
/// bypass list without triggering WPAD/PAC auto-discovery or network probes.
fn resolve_static_windows_proxy() -> Option<StaticWindowsProxy> {
    let mut ie_config = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
    if unsafe { WinHttpGetIEProxyConfigForCurrentUser(&mut ie_config) }.is_ok() {
        let _ = pwstr_to_string_and_free(ie_config.lpszAutoConfigUrl);
        let fixed_proxy = pwstr_to_string_and_free(ie_config.lpszProxy);
        let bypass = pwstr_to_string_and_free(ie_config.lpszProxyBypass);
        if let Some(server) = fixed_proxy.as_deref().and_then(normalize_proxy_server) {
            return Some(StaticWindowsProxy { server, bypass });
        }
    }
    read_windows_system_proxy()
}

fn read_windows_system_proxy() -> Option<StaticWindowsProxy> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key =
        hkcu.open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings").ok()?;
    let enabled: u32 = key.get_value("ProxyEnable").unwrap_or(0);
    if enabled == 0 {
        return None;
    }
    let server: String = key.get_value("ProxyServer").ok()?;
    let server = normalize_proxy_server(&server)?;
    let bypass: Option<String> =
        key.get_value::<String, _>("ProxyOverride").ok().filter(|s| !s.trim().is_empty());
    Some(StaticWindowsProxy { server, bypass })
}

pub(super) fn format_no_proxy(raw_bypass: Option<&str>) -> String {
    let mut entries: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push = |item: &str| {
        let trimmed = item.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("<local>") {
            return;
        }
        let lower = trimmed.to_ascii_lowercase();
        if seen.insert(lower) {
            entries.push(trimmed.to_owned());
        }
    };
    if let Some(raw) = raw_bypass {
        for part in raw.split([';', ',']) {
            push(part);
        }
    }
    for required in ["localhost", "127.0.0.1", "::1"] {
        push(required);
    }
    entries.join(",")
}

pub(super) fn normalize_proxy_server(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains('=') {
        let mut https_val = None;
        let mut http_val = None;
        let mut socks_val = None;
        for part in trimmed.split(';') {
            let part = part.trim();
            if let Some(val) = part.strip_prefix("https=").or_else(|| part.strip_prefix("HTTPS=")) {
                https_val = Some(val.trim());
            } else if let Some(val) =
                part.strip_prefix("http=").or_else(|| part.strip_prefix("HTTP="))
            {
                http_val = Some(val.trim());
            } else if let Some(val) =
                part.strip_prefix("socks=").or_else(|| part.strip_prefix("SOCKS="))
            {
                socks_val = Some(val.trim());
            }
        }
        if let Some(val) = https_val.or(http_val).filter(|v| !v.is_empty()) {
            return Some(if val.contains("://") {
                val.to_owned()
            } else {
                format!("http://{val}")
            });
        }
        if let Some(val) = socks_val.filter(|v| !v.is_empty()) {
            return Some(if val.contains("://") {
                val.to_owned()
            } else {
                format!("socks5://{val}")
            });
        }
        return None;
    }

    for entry in trimmed.split(';') {
        let entry = entry.trim();
        if entry.is_empty() || entry.eq_ignore_ascii_case("DIRECT") {
            continue;
        }
        let mut parts = entry.split_whitespace();
        let first = parts.next()?;
        if first.eq_ignore_ascii_case("PROXY") || first.eq_ignore_ascii_case("HTTP") {
            if let Some(host) = parts.next() {
                return Some(if host.contains("://") {
                    host.to_owned()
                } else {
                    format!("http://{host}")
                });
            }
            continue;
        }
        if first.eq_ignore_ascii_case("HTTPS") {
            if let Some(host) = parts.next() {
                return Some(if host.contains("://") {
                    host.to_owned()
                } else {
                    format!("https://{host}")
                });
            }
            continue;
        }
        if first.eq_ignore_ascii_case("SOCKS") || first.eq_ignore_ascii_case("SOCKS5") {
            if let Some(host) = parts.next() {
                return Some(if host.contains("://") {
                    host.to_owned()
                } else {
                    format!("socks5://{host}")
                });
            }
            continue;
        }
        return Some(if first.contains("://") {
            first.to_owned()
        } else {
            format!("http://{first}")
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    #[test]
    fn conpty_captures_simple_command_output() {
        let mut pty_in_read = HANDLE::default();
        let mut pty_in_write = HANDLE::default();
        unsafe { CreatePipe(&mut pty_in_read, &mut pty_in_write, None, 0).unwrap() };
        let pty_in_read = OwnedHandle(pty_in_read);
        let pty_in_write = OwnedHandle(pty_in_write);

        let mut pty_out_read = HANDLE::default();
        let mut pty_out_write = HANDLE::default();
        unsafe { CreatePipe(&mut pty_out_read, &mut pty_out_write, None, 0).unwrap() };
        let pty_out_read = OwnedHandle(pty_out_read);
        let pty_out_write = OwnedHandle(pty_out_write);

        let hpc = unsafe {
            CreatePseudoConsole(COORD { X: 80, Y: 24 }, pty_in_read.raw(), pty_out_write.raw(), 0)
                .unwrap()
        };
        let pty = OwnedPseudoConsole(hpc);
        drop(pty_in_read);
        drop(pty_out_write);

        let attr_list = ProcThreadAttrList::new_with_pseudoconsole(pty.0).unwrap();
        let startup_info = build_conpty_startup_info(attr_list.ptr);

        let mut cmd_wide = wide0("cmd.exe /C echo CONPTY_OK");
        let mut proc_info = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessW(
                PCWSTR::null(),
                Some(PWSTR(cmd_wide.as_mut_ptr())),
                None,
                None,
                false,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED,
                None,
                PCWSTR::null(),
                &startup_info.StartupInfo,
                &mut proc_info,
            )
            .unwrap();
        }
        let process_handle = OwnedHandle(proc_info.hProcess);
        let thread_handle = OwnedHandle(proc_info.hThread);
        let _job = assign_kill_on_close_job(process_handle.raw()).unwrap();
        assert_ne!(unsafe { ResumeThread(thread_handle.raw()) }, u32::MAX);
        drop(thread_handle);

        let mut out_read_for_thread = pty_out_read;
        let raw_read = out_read_for_thread.take();
        let mut pipe = unsafe { File::from_raw_handle(raw_read.0) };
        let reader = thread::spawn(move || {
            let mut all = Vec::new();
            let _ = pipe.read_to_end(&mut all);
            all
        });

        unsafe {
            let _ = WaitForSingleObject(process_handle.raw(), 5_000);
        }
        drop(pty);
        drop(pty_in_write);
        let out = reader.join().unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("CONPTY_OK"), "unexpected conpty output: {text:?}");
    }

    #[test]
    fn conpty_startup_info_sets_hide_window_and_stdhandles() {
        let attr_ptr = LPPROC_THREAD_ATTRIBUTE_LIST(std::ptr::null_mut());
        let startup_info = build_conpty_startup_info(attr_ptr);
        assert_eq!(startup_info.StartupInfo.cb, size_of::<STARTUPINFOEXW>() as u32);
        assert_eq!(startup_info.StartupInfo.dwFlags, STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW);
        assert_eq!(startup_info.StartupInfo.wShowWindow, SW_HIDE.0 as u16);
    }

    #[test]
    fn statusline_settings_use_utf16_env_var_command_without_bridge_cmd() {
        let workspace = Path::new(r"C:\Users\张三 Alice\AppData\Local\CodexStatus\agy-workspace");
        let bridge_exe =
            Path::new(r"C:\Users\张三 Alice\AppData\Local\Programs\CodexStatus\CodexStatus.exe");
        let quota_path = Path::new(r"C:\Users\张三 Alice\AppData\Local\CodexStatus\agy-quota.json");

        let settings = build_statusline_settings_json(workspace);
        let command = settings["statusLine"]["command"].as_str().unwrap();
        assert_eq!(command, "%CODEX_STATUS_BRIDGE_CMD%");
        assert!(command.is_ascii());
        assert!(!command.contains('"'));
        assert!(!command.contains(' '));
        assert!(!command.to_ascii_lowercase().contains("bridge.cmd"));
        assert!(!command.to_ascii_lowercase().contains("chcp"));

        let cfg = AgyHostConfig {
            workspace_dir: workspace.to_path_buf(),
            settings_path: workspace.join("agy-statusline-settings.json"),
            quota_path: quota_path.to_path_buf(),
            bridge_exe: bridge_exe.to_path_buf(),
        };
        let env_block = build_child_environment(&cfg);
        let entries: Vec<String> = env_block
            .split(|&c| c == 0)
            .filter(|slice| !slice.is_empty())
            .map(String::from_utf16_lossy)
            .collect();
        let expected_bridge_cmd = format!(
            "{ENV_BRIDGE_CMD}=\"{}\" --statusline-bridge \"{}\"",
            bridge_exe.display(),
            quota_path.display()
        );
        assert!(
            entries.iter().any(|e| e == &expected_bridge_cmd),
            "missing {ENV_BRIDGE_CMD} in child environment"
        );
        assert!(
            !entries.iter().any(|e| e.starts_with("CODEX_STATUS_BRIDGE_EXE=")),
            "redundant CODEX_STATUS_BRIDGE_EXE should not be injected"
        );
        assert!(
            !entries.iter().any(|e| e.starts_with("CODEX_STATUS_QUOTA_PATH=")),
            "redundant CODEX_STATUS_QUOTA_PATH should not be injected"
        );
    }

    #[test]
    fn format_no_proxy_normalizes_bypass_and_always_includes_loopback() {
        assert_eq!(format_no_proxy(None), "localhost,127.0.0.1,::1");
        assert_eq!(
            format_no_proxy(Some("*.corp.local; <local>; localhost; 10.0.0.0/8; LOCALHOST")),
            "*.corp.local,localhost,10.0.0.0/8,127.0.0.1,::1"
        );
    }

    #[test]
    fn hosted_conpty_usage_refresh_coalesces_and_detects_exit_code_259() {
        let mut pty_in_read = HANDLE::default();
        let mut pty_in_write = HANDLE::default();
        unsafe { CreatePipe(&mut pty_in_read, &mut pty_in_write, None, 0).unwrap() };
        let pty_in_read = OwnedHandle(pty_in_read);
        let mut pty_in_write = OwnedHandle(pty_in_write);

        let mut pty_out_read = HANDLE::default();
        let mut pty_out_write = HANDLE::default();
        unsafe { CreatePipe(&mut pty_out_read, &mut pty_out_write, None, 0).unwrap() };
        let mut pty_out_read = OwnedHandle(pty_out_read);
        let pty_out_write = OwnedHandle(pty_out_write);

        let hpc = unsafe {
            CreatePseudoConsole(
                COORD { X: PTY_COLS, Y: PTY_ROWS },
                pty_in_read.raw(),
                pty_out_write.raw(),
                0,
            )
            .unwrap()
        };
        let pty = OwnedPseudoConsole(hpc);
        drop(pty_in_read);
        drop(pty_out_write);

        let raw_read = pty_out_read.take();
        let mut pipe = unsafe { File::from_raw_handle(raw_read.0) };
        let drain_thread = thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while matches!(pipe.read(&mut buf), Ok(n) if n > 0) {}
        });

        let attr_list = ProcThreadAttrList::new_with_pseudoconsole(pty.0).unwrap();
        let startup_info = build_conpty_startup_info(attr_list.ptr);

        // Exit with 259 (STILL_ACTIVE) after a short pause so we can verify both in-flight
        // coalescing while alive and WaitForSingleObject exit detection after exit code 259.
        let mut cmd_wide = wide0("cmd.exe /C ping -n 2 127.0.0.1 >nul & exit /b 259");
        let mut proc_info = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessW(
                PCWSTR::null(),
                Some(PWSTR(cmd_wide.as_mut_ptr())),
                None,
                None,
                false,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED,
                None,
                PCWSTR::null(),
                &startup_info.StartupInfo,
                &mut proc_info,
            )
            .unwrap();
        }
        drop(attr_list);
        let process_handle = OwnedHandle(proc_info.hProcess);
        let thread_handle = OwnedHandle(proc_info.hThread);
        let job = assign_kill_on_close_job(process_handle.raw()).unwrap();
        assert_ne!(unsafe { ResumeThread(thread_handle.raw()) }, u32::MAX);
        drop(thread_handle);

        let pty_input_write = unsafe { File::from_raw_handle(pty_in_write.take().0) };
        let mut hosted = HostedAgy {
            job: Some(job),
            pty: Some(pty),
            pty_input_write: Arc::new(Mutex::new(Some(pty_input_write))),
            quota_path: std::env::temp_dir().join("codex-status-unused-test-quota.json"),
            cancel: Arc::new(AtomicBool::new(false)),
            usage_refresh_in_flight: Arc::new(AtomicBool::new(false)),
            process: Some(process_handle),
            drain_thread: Some(drain_thread),
            captured_output: Arc::new(Mutex::new(Vec::new())),
            pid: proc_info.dwProcessId,
            started_at: Instant::now(),
            started_unix: Utc::now().timestamp(),
        };

        assert!(hosted.is_alive());
        assert!(hosted.trigger_usage_refresh().unwrap());
        // Overlapping trigger while sequence is in flight is cleanly skipped.
        assert!(!hosted.trigger_usage_refresh().unwrap());

        let proc_raw = hosted.process.as_ref().unwrap().raw();
        unsafe {
            let _ = WaitForSingleObject(proc_raw, 5_000);
        }
        // Exit code 259 (STILL_ACTIVE) must NOT fool is_alive().
        assert!(!hosted.is_alive());
        assert!(hosted.trigger_usage_refresh().is_err());
        hosted.shutdown();
    }

    #[test]
    fn usage_keystroke_timing_stays_within_humanized_bounds_and_varies() {
        let mut esc_delays = HashSet::new();
        let mut post_delays = HashSet::new();
        let mut fallback_caps = HashSet::new();
        let mut enter_delays = HashSet::new();
        for seed in 1_u64..=32 {
            let t = UsageKeystrokeTiming::from_seed(seed);
            assert!(
                (USAGE_ESC_TO_CLEAR_MIN_MS..=USAGE_ESC_TO_CLEAR_MAX_MS)
                    .contains(&t.esc_to_clear_ms)
            );
            assert!(
                (USAGE_CLEAR_SETTLE_MIN_MS..=USAGE_CLEAR_SETTLE_MAX_MS)
                    .contains(&t.clear_settle_ms)
            );
            for d in t.char_delays_ms {
                assert!((USAGE_CHAR_DELAY_MIN_MS..=USAGE_CHAR_DELAY_MAX_MS).contains(&d));
            }
            assert!(
                (USAGE_ENTER_DELAY_MIN_MS..=USAGE_ENTER_DELAY_MAX_MS).contains(&t.enter_delay_ms)
            );
            assert!(
                (USAGE_POST_UPDATE_CLOSE_MIN_MS..=USAGE_POST_UPDATE_CLOSE_MAX_MS)
                    .contains(&t.post_update_close_delay_ms)
            );
            assert!(
                (USAGE_FALLBACK_CLOSE_MIN_MS..=USAGE_FALLBACK_CLOSE_MAX_MS)
                    .contains(&t.fallback_close_timeout_ms)
            );
            esc_delays.insert(t.esc_to_clear_ms);
            post_delays.insert(t.post_update_close_delay_ms);
            fallback_caps.insert(t.fallback_close_timeout_ms);
            enter_delays.insert(t.enter_delay_ms);
        }
        assert!(esc_delays.len() > 1, "Esc-to-Ctrl+U delay should vary across seeds");
        assert!(post_delays.len() > 1, "post-update close delay should vary across seeds");
        assert!(fallback_caps.len() > 1, "fallback timeout should vary across seeds");
        assert!(enter_delays.len() > 1, "enter delay should vary across seeds");
    }

    #[test]
    fn smart_panel_wait_closes_after_update_falls_back_on_timeout_and_cancels_promptly() {
        let cancel = AtomicBool::new(false);

        // 1. Detects update on the 2nd poll and adds post-update delay before closing.
        let mut polls = 0_u32;
        let start = Instant::now();
        let outcome = wait_for_usage_panel_close(60, 1_000, 20, &cancel, || {
            polls += 1;
            polls >= 2
        });
        assert_eq!(outcome, SmartPanelWaitOutcome::UpdatedThenClosed);
        assert!(start.elapsed() >= Duration::from_millis(70));
        assert!(start.elapsed() < Duration::from_millis(500));

        // 2. Never updates -> falls back cleanly at timeout cap.
        let start = Instant::now();
        let outcome = wait_for_usage_panel_close(500, 90, 20, &cancel, || false);
        assert_eq!(outcome, SmartPanelWaitOutcome::FallbackTimeout);
        assert!(start.elapsed() >= Duration::from_millis(80));
        assert!(start.elapsed() < Duration::from_millis(400));

        // 3. Cancel signal interrupts immediately.
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancel_flag);
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            cancel_trigger.store(true, Ordering::Release);
        });
        let start = Instant::now();
        let outcome = wait_for_usage_panel_close(2_000, 5_000, 20, &cancel_flag, || false);
        handle.join().unwrap();
        assert_eq!(outcome, SmartPanelWaitOutcome::Cancelled);
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn has_quota_file_advanced_detects_creation_and_mtime_advance() {
        let suffix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("codex-status-smart-esc-{suffix}"));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agy-quota.json");

        assert!(!has_quota_file_advanced(&path, None));
        fs::write(&path, b"{}").unwrap();
        assert!(has_quota_file_advanced(&path, None));

        let baseline = quota_file_mtime(&path);
        assert!(!has_quota_file_advanced(&path, baseline));

        thread::sleep(Duration::from_millis(25));
        fs::write(&path, b"{\"updated_at\":1}").unwrap();
        assert!(has_quota_file_advanced(&path, baseline));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn normalizes_windows_proxy_server_values() {
        assert_eq!(
            normalize_proxy_server("127.0.0.1:7897").as_deref(),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            normalize_proxy_server("http=127.0.0.1:8080;https=127.0.0.1:8443").as_deref(),
            Some("http://127.0.0.1:8443")
        );
        assert_eq!(
            normalize_proxy_server("PROXY 127.0.0.1:7897; DIRECT").as_deref(),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            normalize_proxy_server("SOCKS 127.0.0.1:7897; DIRECT").as_deref(),
            Some("socks5://127.0.0.1:7897")
        );
        assert_eq!(normalize_proxy_server("DIRECT"), None);
    }
}
