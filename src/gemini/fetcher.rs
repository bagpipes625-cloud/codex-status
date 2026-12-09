//! Compliant short-lived headless Antigravity CLI (`agy -p /usage --output-format json`)
//! quota fetcher with version gating (`>= 1.1.11`), model-turn safety latch, sign-in hold
//! detection, static proxy passthrough, and `IsolatedChild` JobObject timeout isolation.

use crate::gemini::activity::{OwnAgyPidGuard, register_own_agy_pid};
use crate::gemini::{
    BUCKET_CLAUDE_5H, BUCKET_CLAUDE_WEEKLY, BUCKET_GEMINI_5H, BUCKET_GEMINI_WEEKLY,
    CachedQuotaFile, QuotaBucketRecord, hash_account_email, quota_snapshot_from_file,
    roll_expired_windows_to_unused, write_cached_quota,
};
use crate::model::QuotaSnapshot;
use crate::process::{IsolatedChild, ProcessError};
use chrono::Utc;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use windows::Win32::Foundation::{GlobalFree, HGLOBAL};
use windows::Win32::Networking::WinHttp::{
    WINHTTP_CURRENT_USER_IE_PROXY_CONFIG, WinHttpGetIEProxyConfigForCurrentUser,
};
use windows::core::PWSTR;
use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;

pub const MIN_SUPPORTED_AGY_VERSION: (u64, u64, u64) = (1, 1, 11);
const VERSION_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
const HEADLESS_HARD_TIMEOUT: Duration = Duration::from_secs(28);
const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(50);
const MAX_HEADLESS_OUTPUT_BYTES: usize = 512 * 1024;
const MAX_VERSION_OUTPUT_BYTES: usize = 64 * 1024;

// NEVER pass `--disable-slash-commands`: `/usage` itself is a built-in slash command,
// and disabling slash commands would route `/usage` as a normal LLM prompt and burn quota.
const HEADLESS_USAGE_ARGS: [&str; 6] =
    ["-p", "/usage", "--output-format", "json", "--print-timeout", "20s"];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HeadlessFetchError {
    #[error("Antigravity CLI (agy) is not installed")]
    AgyNotFound,
    #[error(
        "Antigravity CLI {found} is too old; upgrade to >= {}.{}.{}",
        MIN_SUPPORTED_AGY_VERSION.0,
        MIN_SUPPORTED_AGY_VERSION.1,
        MIN_SUPPORTED_AGY_VERSION.2
    )]
    UnsupportedVersion { found: String },
    #[error("Antigravity CLI version check failed: {0}")]
    VersionCheckFailed(String),
    #[error("Antigravity CLI triggered a model turn for /usage; headless polling disabled")]
    ModelTurnBlocked,
    #[error("Antigravity CLI requires sign-in; run `agy` to log in, then refresh")]
    SignInRequired,
    #[error("Antigravity CLI /usage timed out")]
    TimedOut,
    #[error("Antigravity CLI /usage failed: {0}")]
    Execution(String),
    #[error("Antigravity CLI /usage returned invalid quota JSON: {0}")]
    InvalidOutput(String),
}

impl HeadlessFetchError {
    pub fn is_sign_in_required(&self) -> bool {
        matches!(self, Self::SignInRequired)
    }
}

#[derive(Debug, Clone)]
pub struct HeadlessFetchSuccess {
    pub snapshot: QuotaSnapshot,
    pub account_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CachedVersionResult {
    Supported((u64, u64, u64)),
    Unsupported(String),
}

type VersionCacheKey = (PathBuf, Option<SystemTime>);

static VERSION_CACHE: OnceLock<Mutex<HashMap<VersionCacheKey, CachedVersionResult>>> =
    OnceLock::new();
static MODEL_TURN_BLOCKED_PATHS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

fn version_cache() -> &'static Mutex<HashMap<VersionCacheKey, CachedVersionResult>> {
    VERSION_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn blocked_paths() -> &'static Mutex<HashSet<PathBuf>> {
    MODEL_TURN_BLOCKED_PATHS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn is_path_model_turn_blocked(path: &Path) -> bool {
    blocked_paths().lock().is_ok_and(|set| set.contains(path))
}

fn mark_path_model_turn_blocked(path: &Path) {
    if let Ok(mut set) = blocked_paths().lock() {
        set.insert(path.to_path_buf());
    }
}

/// Discovers `agy.exe` strictly from absolute `PATH` entries or `%LOCALAPPDATA%\agy\bin\agy.exe`.
/// Relative `PATH` segments are ignored to avoid CWD hijacking.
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

/// Parses the first `major.minor.patch` semantic version triple found in `text`.
/// Accepts bare versions (`"1.5.23"`), prefixed (`"agy v1.1.11"`), or suffixed (`"1.5.23-beta.1"`).
pub fn parse_agy_semver(text: &str) -> Option<(u64, u64, u64)> {
    for token in text.split(|ch: char| ch.is_whitespace() || matches!(ch, ',' | ';' | '(' | ')')) {
        let candidate = token.trim().trim_start_matches(['v', 'V']);
        if candidate.is_empty() {
            continue;
        }
        let core = candidate.split(['-', '+']).next().unwrap_or("");
        let mut parts = core.split('.');
        let (Some(maj), Some(min), Some(pat), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if maj.is_empty() || min.is_empty() || pat.is_empty() {
            continue;
        }
        if let (Ok(major), Ok(minor), Ok(patch)) =
            (maj.parse::<u64>(), min.parse::<u64>(), pat.parse::<u64>())
        {
            return Some((major, minor, patch));
        }
    }
    None
}

pub fn is_supported_agy_version(version: (u64, u64, u64)) -> bool {
    version >= MIN_SUPPORTED_AGY_VERSION
}

fn check_agy_version(agy_exe: &Path) -> Result<(u64, u64, u64), HeadlessFetchError> {
    let mtime = fs::metadata(agy_exe).ok().and_then(|m| m.modified().ok());
    let cache_key = (agy_exe.to_path_buf(), mtime);
    if let Ok(guard) = version_cache().lock()
        && let Some(cached) = guard.get(&cache_key)
    {
        return match cached {
            CachedVersionResult::Supported(ver) => Ok(*ver),
            CachedVersionResult::Unsupported(found) => {
                Err(HeadlessFetchError::UnsupportedVersion { found: found.clone() })
            }
        };
    }

    let output =
        run_isolated_agy(agy_exe, &["--version"], VERSION_CHECK_TIMEOUT, MAX_VERSION_OUTPUT_BYTES)
            .map_err(|err| match err {
                HeadlessFetchError::Execution(msg) => HeadlessFetchError::VersionCheckFailed(msg),
                other => other,
            })?;
    if output.timed_out {
        return Err(HeadlessFetchError::VersionCheckFailed("timed out".to_owned()));
    }
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed = parse_agy_semver(&combined).ok_or_else(|| {
        HeadlessFetchError::VersionCheckFailed(
            "could not parse semver from `agy --version`".to_owned(),
        )
    })?;
    if !is_supported_agy_version(parsed) {
        let found = format!("{}.{}.{}", parsed.0, parsed.1, parsed.2);
        if let Ok(mut guard) = version_cache().lock() {
            guard.insert(cache_key, CachedVersionResult::Unsupported(found.clone()));
        }
        return Err(HeadlessFetchError::UnsupportedVersion { found });
    }
    if let Ok(mut guard) = version_cache().lock() {
        guard.insert(cache_key, CachedVersionResult::Supported(parsed));
    }
    Ok(parsed)
}

/// Runs a compliant, short-lived headless `agy -p /usage --output-format json --print-timeout 20s`
/// command, validates the JSON envelope, atomically persists `agy-quota.json`, and returns
/// the fresh `QuotaSnapshot`.
pub fn fetch_headless_and_save(
    quota_path: &Path,
) -> Result<HeadlessFetchSuccess, HeadlessFetchError> {
    let agy_exe = resolve_agy_binary().ok_or(HeadlessFetchError::AgyNotFound)?;
    if is_path_model_turn_blocked(&agy_exe) {
        return Err(HeadlessFetchError::ModelTurnBlocked);
    }
    let _version = check_agy_version(&agy_exe)?;
    let output = run_isolated_agy(
        &agy_exe,
        &HEADLESS_USAGE_ARGS,
        HEADLESS_HARD_TIMEOUT,
        MAX_HEADLESS_OUTPUT_BYTES,
    )?;
    if output.timed_out {
        let err = classify_timed_out_usage_output(&output.stdout, &output.stderr);
        if matches!(err, HeadlessFetchError::ModelTurnBlocked) {
            mark_path_model_turn_blocked(&agy_exe);
        }
        return Err(err);
    }

    let now = Utc::now().timestamp();
    let parsed = parse_headless_usage_output(&output.stdout, &output.stderr, output.success, now);
    match parsed {
        Ok(record) => {
            let _ = write_cached_quota(quota_path, &record);
            let mut snapshot = quota_snapshot_from_file(&record)
                .map_err(|err| HeadlessFetchError::InvalidOutput(err.to_string()))?;
            roll_expired_windows_to_unused(&mut snapshot, now);
            Ok(HeadlessFetchSuccess { snapshot, account_key: record.account_key })
        }
        Err(HeadlessFetchError::ModelTurnBlocked) => {
            mark_path_model_turn_blocked(&agy_exe);
            Err(HeadlessFetchError::ModelTurnBlocked)
        }
        Err(err) => Err(err),
    }
}

struct CapturedCommandOutput {
    success: bool,
    timed_out: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn read_bounded_pipe<R: Read>(mut reader: R, max_bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if out.len() < max_bytes {
                    let take = n.min(max_bytes - out.len());
                    out.extend_from_slice(&buf[..take]);
                }
            }
        }
    }
    out
}

fn configure_agy_command_env(cmd: &mut Command) {
    cmd.env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    cmd.env("AGY_DISABLE_AUTO_UPDATE", "1");

    let has_env_proxy = ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"]
        .iter()
        .any(|key| std::env::var_os(key).is_some_and(|v| !v.is_empty()));
    if !has_env_proxy && let Some(resolved) = resolve_static_windows_proxy() {
        cmd.env("HTTP_PROXY", &resolved.server);
        cmd.env("HTTPS_PROXY", &resolved.server);
        if std::env::var_os("NO_PROXY").is_none_or(|v| v.is_empty()) {
            cmd.env("NO_PROXY", format_no_proxy(resolved.bypass.as_deref()));
        }
    }
}

/// Drops `isolated` before `_pid_guard` (declaration order) so the child process is terminated
/// and reaped before its PID is removed from the own-PID exclusion registry.
struct TrackedIsolatedChild {
    isolated: IsolatedChild,
    _pid_guard: OwnAgyPidGuard,
}

fn run_isolated_agy(
    agy_exe: &Path,
    args: &[&str],
    hard_timeout: Duration,
    max_output_bytes: usize,
) -> Result<CapturedCommandOutput, HeadlessFetchError> {
    let mut cmd = Command::new(agy_exe);
    cmd.args(args)
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_agy_command_env(&mut cmd);

    let isolated = IsolatedChild::spawn_single_process(&mut cmd).map_err(|err| match err {
        ProcessError::Spawn(io_err) => HeadlessFetchError::Execution(io_err.to_string()),
        ProcessError::Isolation(msg) => HeadlessFetchError::Execution(msg),
    })?;
    let pid_guard = register_own_agy_pid(isolated.child.id());
    let mut tracked = TrackedIsolatedChild { isolated, _pid_guard: pid_guard };

    let stdout_pipe = tracked.isolated.child.stdout.take();
    let stderr_pipe = tracked.isolated.child.stderr.take();

    let stdout_thread = thread::Builder::new()
        .name("codex-status-agy-stdout".to_owned())
        .stack_size(128 * 1024)
        .spawn(move || {
            stdout_pipe.map(|pipe| read_bounded_pipe(pipe, max_output_bytes)).unwrap_or_default()
        })
        .map_err(|err| HeadlessFetchError::Execution(err.to_string()))?;

    let stderr_thread = thread::Builder::new()
        .name("codex-status-agy-stderr".to_owned())
        .stack_size(128 * 1024)
        .spawn(move || {
            stderr_pipe.map(|pipe| read_bounded_pipe(pipe, max_output_bytes)).unwrap_or_default()
        })
        .map_err(|err| HeadlessFetchError::Execution(err.to_string()))?;

    let deadline = Instant::now() + hard_timeout;
    let status = loop {
        match tracked.isolated.child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    tracked.isolated.terminate();
                    break None;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                thread::sleep(remaining.min(CHILD_POLL_INTERVAL));
            }
            Err(_) => {
                tracked.isolated.terminate();
                break None;
            }
        }
    };

    // Ensure the JobObject and child are dropped and reaped before joining pipe readers and
    // unregistering the child PID.
    drop(tracked);

    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();

    let (success, timed_out) = match status {
        Some(exit) => (exit.success(), false),
        None => (false, true),
    };

    Ok(CapturedCommandOutput { success, timed_out, stdout, stderr })
}

/// Defense-in-depth classification for timed-out `agy -p /usage` invocations: before returning
/// `TimedOut`, inspect any captured stdout/stderr for an accidental model turn (so callers can
/// latch the path) or an interactive sign-in prompt (so auto-refresh holds immediately).
fn classify_timed_out_usage_output(stdout: &[u8], stderr: &[u8]) -> HeadlessFetchError {
    if stdout.is_empty() && stderr.is_empty() {
        return HeadlessFetchError::TimedOut;
    }
    let stdout_text = String::from_utf8_lossy(stdout);
    let stderr_text = String::from_utf8_lossy(stderr);

    if let Some(envelope) = extract_json_envelope(&stdout_text) {
        if envelope_indicates_model_turn(&envelope) {
            return HeadlessFetchError::ModelTurnBlocked;
        }
        if envelope_indicates_sign_in_required(&envelope) {
            return HeadlessFetchError::SignInRequired;
        }
    }
    if text_indicates_sign_in_required(&stderr_text)
        || text_indicates_sign_in_required(&stdout_text)
    {
        return HeadlessFetchError::SignInRequired;
    }
    HeadlessFetchError::TimedOut
}

/// Scans `stdout` line-by-line for a JSON object envelope (tolerating surrounding CLI log noise),
/// enforces the model-turn safety latch and sign-in hold detection, and parses quota buckets.
pub fn parse_headless_usage_output(
    stdout: &[u8],
    stderr: &[u8],
    exit_success: bool,
    now: i64,
) -> Result<CachedQuotaFile, HeadlessFetchError> {
    let stdout_text = String::from_utf8_lossy(stdout);
    let stderr_text = String::from_utf8_lossy(stderr);

    let envelope = extract_json_envelope(&stdout_text);
    let envelope_is_success = envelope
        .as_ref()
        .is_some_and(|v| v.get("status").and_then(Value::as_str) == Some("SUCCESS"));

    if let Some(ref value) = envelope {
        if envelope_indicates_model_turn(value) {
            return Err(HeadlessFetchError::ModelTurnBlocked);
        }
        if envelope_indicates_sign_in_required(value) {
            return Err(HeadlessFetchError::SignInRequired);
        }
    }

    if (!envelope_is_success && text_indicates_sign_in_required(&stderr_text))
        || (envelope.is_none() && text_indicates_sign_in_required(&stdout_text))
    {
        return Err(HeadlessFetchError::SignInRequired);
    }

    let Some(value) = envelope else {
        if !exit_success {
            let detail = summarize_error_text(&stderr_text, &stdout_text);
            return Err(HeadlessFetchError::Execution(detail));
        }
        return Err(HeadlessFetchError::InvalidOutput(
            "no JSON envelope found in stdout".to_owned(),
        ));
    };

    let status = value.get("status").and_then(Value::as_str).unwrap_or("");
    if status != "SUCCESS" {
        let detail = extract_envelope_error_detail(&value)
            .unwrap_or_else(|| summarize_error_text(&stderr_text, &stdout_text));
        if text_indicates_sign_in_required(&detail) {
            return Err(HeadlessFetchError::SignInRequired);
        }
        return Err(HeadlessFetchError::Execution(if detail.is_empty() {
            format!("unexpected status `{status}`")
        } else {
            detail
        }));
    }

    let command = value
        .get("command")
        .and_then(Value::as_object)
        .ok_or_else(|| HeadlessFetchError::InvalidOutput("missing `command` object".to_owned()))?;
    let command_name = command.get("name").and_then(Value::as_str).unwrap_or("");
    if command_name != "usage" {
        return Err(HeadlessFetchError::InvalidOutput(format!(
            "unexpected command.name `{command_name}`"
        )));
    }
    let groups = command
        .get("data")
        .and_then(|data| data.get("groups"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            HeadlessFetchError::InvalidOutput("missing `command.data.groups` array".to_owned())
        })?;

    let mut quota = BTreeMap::new();
    for group in groups {
        let Some(buckets) = group.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        for bucket in buckets {
            if bucket.get("disabled").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let Some(id) = bucket.get("id").and_then(Value::as_str) else {
                continue;
            };
            if !matches!(
                id,
                BUCKET_GEMINI_5H | BUCKET_GEMINI_WEEKLY | BUCKET_CLAUDE_5H | BUCKET_CLAUDE_WEEKLY
            ) {
                continue;
            }
            let remaining_fraction = match bucket
                .get("remaining_fraction")
                .or_else(|| bucket.get("remainingFraction"))
            {
                None => 0.0,
                Some(v) => match v.as_f64() {
                    Some(f) if f.is_finite() => f,
                    _ => continue,
                },
            };
            let reset_time = bucket
                .get("reset_time")
                .or_else(|| bucket.get("resetTime"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            quota.insert(
                id.to_owned(),
                QuotaBucketRecord {
                    remaining_fraction: remaining_fraction.clamp(0.0, 1.0),
                    reset_time,
                },
            );
        }
    }

    if !quota.contains_key(BUCKET_GEMINI_5H) && !quota.contains_key(BUCKET_GEMINI_WEEKLY) {
        return Err(HeadlessFetchError::InvalidOutput(
            "no recognizable Gemini quota buckets found".to_owned(),
        ));
    }

    let account_key = value
        .get("email")
        .or_else(|| command.get("data").and_then(|d| d.get("email")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(hash_account_email);

    let plan_tier = value
        .get("plan_tier")
        .or_else(|| value.get("planTier"))
        .or_else(|| {
            command.get("data").and_then(|d| d.get("plan_tier").or_else(|| d.get("planTier")))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    Ok(CachedQuotaFile {
        account_key,
        plan_tier,
        quota,
        updated_at: now,
        content_changed_at: Some(now),
    })
}

fn extract_json_envelope(stdout: &str) -> Option<Value> {
    let mut fallback = None;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if !value.is_object() {
            continue;
        }
        if value.get("command").is_some() || value.get("status").is_some() {
            return Some(value);
        }
        if fallback.is_none() {
            fallback = Some(value);
        }
    }
    fallback
}

/// Model-turn safety latch: detects when `agy -p /usage` accidentally executed an LLM turn
/// instead of the built-in `/usage` slash command.
pub(crate) fn envelope_indicates_model_turn(value: &Value) -> bool {
    let command_name = value.get("command").and_then(|c| c.get("name")).and_then(Value::as_str);
    if command_name == Some("usage") {
        return false;
    }

    let has_conversation_id =
        value.get("conversation_id").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
    let has_stats_models =
        value.get("stats").and_then(|s| s.get("models")).is_some_and(|models| match models {
            Value::Object(map) => !map.is_empty(),
            Value::Array(arr) => !arr.is_empty(),
            _ => false,
        });
    let has_turns = value.get("num_turns").and_then(Value::as_u64).is_some_and(|n| n > 0);
    let has_tokens = value
        .get("usage")
        .and_then(|u| u.get("total_tokens"))
        .and_then(Value::as_u64)
        .is_some_and(|n| n > 0);

    has_conversation_id || has_stats_models || has_turns || has_tokens
}

fn envelope_indicates_sign_in_required(value: &Value) -> bool {
    if value.get("status").and_then(Value::as_str) == Some("SUCCESS") {
        return false;
    }
    if let Some(detail) = extract_envelope_error_detail(value)
        && text_indicates_sign_in_required(&detail)
    {
        return true;
    }
    if let Some(response) = value.get("response").and_then(Value::as_str)
        && text_indicates_sign_in_required(response)
    {
        return true;
    }
    false
}

fn extract_envelope_error_detail(value: &Value) -> Option<String> {
    for key in ["error", "message", "error_message", "detail"] {
        if let Some(field) = value.get(key) {
            if let Some(s) = field.as_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            } else if let Some(msg) = field.get("message").and_then(Value::as_str) {
                let trimmed = msg.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }
    None
}

fn text_indicates_sign_in_required(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "not logged in",
        "not signed in",
        "sign in",
        "sign-in",
        "login required",
        "please log in",
        "please login",
        "interactive login",
        "not authenticated",
        "unauthenticated",
        "authentication required",
        "open your browser",
        "browser login",
        "no credentials",
        "credentials expired",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn summarize_error_text(stderr: &str, stdout: &str) -> String {
    let source = if !stderr.trim().is_empty() { stderr } else { stdout };
    let first_line = source
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("process exited with an error");
    first_line.chars().take(160).collect()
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
    use serde_json::json;

    fn sample_headless_envelope() -> String {
        json!({
            "conversation_id": "",
            "status": "SUCCESS",
            "response": "Gemini Models\tWeekly Limit Remaining\t96%\t2026-12-08T06:11:54Z\n",
            "duration_seconds": 0,
            "num_turns": 0,
            "usage": {
                "input_tokens": 0,
                "output_tokens": 0,
                "thinking_tokens": 0,
                "cache_read_tokens": 0,
                "total_tokens": 0
            },
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {
                                    "id": "gemini-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 0.96189,
                                    "reset_time": "2026-12-08T06:11:54Z"
                                },
                                {
                                    "id": "gemini-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "window": "5h",
                                    "remaining_fraction": 0.98156,
                                    "reset_time": "2026-12-04T06:30:36Z"
                                }
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "buckets": [
                                {
                                    "id": "3p-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 0.40688,
                                    "reset_time": "2026-12-04T03:57:19Z"
                                },
                                {
                                    "id": "3p-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "window": "5h",
                                    "remaining_fraction": 1,
                                    "reset_time": "1970-01-01T00:00:00Z"
                                }
                            ]
                        }
                    ]
                }
            }
        })
        .to_string()
    }

    #[test]
    fn headless_args_never_disable_slash_commands() {
        assert!(!HEADLESS_USAGE_ARGS.contains(&"--disable-slash-commands"));
        assert_eq!(
            HEADLESS_USAGE_ARGS,
            ["-p", "/usage", "--output-format", "json", "--print-timeout", "20s"]
        );
    }

    #[test]
    fn semver_gating_accepts_1_1_11_and_newer_with_prefixes_and_suffixes() {
        assert_eq!(parse_agy_semver("1.5.23\n"), Some((1, 5, 23)));
        assert_eq!(parse_agy_semver("agy v1.1.11-rc.1"), Some((1, 1, 11)));
        assert_eq!(parse_agy_semver("Antigravity CLI 1.1.10+build.9"), Some((1, 1, 10)));
        assert_eq!(parse_agy_semver("no version here"), None);

        assert!(!is_supported_agy_version((0, 9, 99)));
        assert!(!is_supported_agy_version((1, 0, 99)));
        assert!(!is_supported_agy_version((1, 1, 10)));
        assert!(is_supported_agy_version((1, 1, 11)));
        assert!(is_supported_agy_version((1, 5, 23)));
        assert!(is_supported_agy_version((2, 0, 0)));
    }

    #[test]
    fn parses_full_headless_envelope_with_surrounding_noise_and_epoch_zero() {
        let noisy_stdout =
            format!("[info] starting headless mode\n{}\n[info] done\n", sample_headless_envelope());
        let now = 1_796_000_000;
        let record = parse_headless_usage_output(noisy_stdout.as_bytes(), b"", true, now).unwrap();
        assert_eq!(record.updated_at, now);
        assert_eq!(record.quota.len(), 4);
        assert!((record.quota["gemini-5h"].remaining_fraction - 0.98156).abs() < 1e-6);
        assert!((record.quota["gemini-weekly"].remaining_fraction - 0.96189).abs() < 1e-6);
        assert!((record.quota["3p-weekly"].remaining_fraction - 0.40688).abs() < 1e-6);
        assert!((record.quota["3p-5h"].remaining_fraction - 1.0).abs() < 1e-6);

        let snap = quota_snapshot_from_file(&record).unwrap();
        let claude = snap.account.claude_quotas.unwrap();
        assert_eq!(claude.five_hour.unwrap().resets_at, None, "epoch 0 must map to unused");
        assert!(claude.weekly.unwrap().resets_at.is_some());
    }

    #[test]
    fn skips_disabled_buckets_in_headless_envelope() {
        let payload = json!({
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [{
                        "buckets": [
                            {"id": "gemini-5h", "remaining_fraction": 0.9, "reset_time": "2026-12-04T06:30:36Z"},
                            {"id": "gemini-weekly", "remaining_fraction": 0.5, "disabled": true},
                            {"id": "3p-weekly", "remaining_fraction": 0.4, "disabled": true},
                            {"id": "3p-5h", "remaining_fraction": 0.8, "disabled": false}
                        ]
                    }]
                }
            }
        })
        .to_string();
        let record =
            parse_headless_usage_output(payload.as_bytes(), b"", true, 1_796_000_000).unwrap();
        assert!(record.quota.contains_key("gemini-5h"));
        assert!(!record.quota.contains_key("gemini-weekly"));
        assert!(!record.quota.contains_key("3p-weekly"));
        assert!(record.quota.contains_key("3p-5h"));
    }

    #[test]
    fn rejects_invalid_json_or_missing_groups() {
        let err =
            parse_headless_usage_output(b"not json at all", b"", true, 1_796_000_000).unwrap_err();
        assert!(matches!(err, HeadlessFetchError::InvalidOutput(_)));

        let missing_groups = json!({
            "status": "SUCCESS",
            "command": { "name": "usage", "data": {} }
        })
        .to_string();
        let err = parse_headless_usage_output(missing_groups.as_bytes(), b"", true, 1_796_000_000)
            .unwrap_err();
        assert!(matches!(err, HeadlessFetchError::InvalidOutput(_)));
    }

    #[test]
    fn model_turn_safety_latch_detects_non_usage_turn_and_blocks_path() {
        let model_turn_conv = json!({
            "conversation_id": "conv-123",
            "status": "SUCCESS",
            "response": "Hello!"
        })
        .to_string();
        let err = parse_headless_usage_output(model_turn_conv.as_bytes(), b"", true, 1_796_000_000)
            .unwrap_err();
        assert_eq!(err, HeadlessFetchError::ModelTurnBlocked);

        let model_turn_stats = json!({
            "status": "SUCCESS",
            "stats": { "models": { "gemini-4": { "tokens": 42 } } }
        })
        .to_string();
        let err =
            parse_headless_usage_output(model_turn_stats.as_bytes(), b"", true, 1_796_000_000)
                .unwrap_err();
        assert_eq!(err, HeadlessFetchError::ModelTurnBlocked);

        // Path-level latch remembers blocked paths for the process lifetime.
        let fake_path = PathBuf::from(r"C:\fake-test-latch\agy.exe");
        assert!(!is_path_model_turn_blocked(&fake_path));
        mark_path_model_turn_blocked(&fake_path);
        assert!(is_path_model_turn_blocked(&fake_path));
    }

    #[test]
    fn detects_sign_in_required_from_stderr_or_error_envelope() {
        let err = parse_headless_usage_output(
            b"",
            b"Error: Not logged in. Please sign in to continue.",
            false,
            1_796_000_000,
        )
        .unwrap_err();
        assert_eq!(err, HeadlessFetchError::SignInRequired);

        let envelope_err = json!({
            "status": "ERROR",
            "error": { "message": "Authentication required: open your browser to sign in" }
        })
        .to_string();
        let err = parse_headless_usage_output(envelope_err.as_bytes(), b"", false, 1_796_000_000)
            .unwrap_err();
        assert_eq!(err, HeadlessFetchError::SignInRequired);
    }

    #[test]
    fn success_envelope_is_not_overridden_by_auth_info_in_stderr() {
        let payload = sample_headless_envelope();
        let stderr = b"Authenticated as user@example.com\nUsing cached OAuth credentials\n";
        let record =
            parse_headless_usage_output(payload.as_bytes(), stderr, true, 1_796_000_000).unwrap();
        assert_eq!(record.quota.len(), 4);
        assert!((record.quota["gemini-5h"].remaining_fraction - 0.98156).abs() < 1e-6);
    }

    #[test]
    fn success_envelope_with_message_field_parses_normally() {
        let mut value: Value = serde_json::from_str(&sample_headless_envelope()).unwrap();
        value["message"] = json!("Signed in with cached OAuth credentials");
        let payload = value.to_string();
        let record =
            parse_headless_usage_output(payload.as_bytes(), b"", true, 1_796_000_000).unwrap();
        assert_eq!(record.quota.len(), 4);
        assert!((record.quota["gemini-weekly"].remaining_fraction - 0.96189).abs() < 1e-6);
    }

    #[test]
    fn timed_out_output_defense_in_depth_detects_model_turn_and_sign_in_before_timeout() {
        // Model-turn JSON emitted before hard timeout triggers ModelTurnBlocked so path can latch.
        let model_turn = json!({
            "conversation_id": "conv-timeout-1",
            "status": "SUCCESS",
            "num_turns": 1
        })
        .to_string();
        assert_eq!(
            classify_timed_out_usage_output(model_turn.as_bytes(), b""),
            HeadlessFetchError::ModelTurnBlocked
        );

        // Interactive sign-in prompt stalling until hard timeout maps to SignInRequired.
        assert_eq!(
            classify_timed_out_usage_output(
                b"",
                b"Opening browser for interactive login. Please sign in to continue..."
            ),
            HeadlessFetchError::SignInRequired
        );
        assert_eq!(
            classify_timed_out_usage_output(b"Not logged in; open your browser to sign in", b""),
            HeadlessFetchError::SignInRequired
        );

        // Empty or generic partial logs fall through cleanly to TimedOut.
        assert_eq!(classify_timed_out_usage_output(b"", b""), HeadlessFetchError::TimedOut);
        assert_eq!(
            classify_timed_out_usage_output(b"[info] fetching quota...", b"[warn] slow network"),
            HeadlessFetchError::TimedOut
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
    fn normalize_proxy_server_handles_windows_registry_formats() {
        assert_eq!(
            normalize_proxy_server("127.0.0.1:7890"),
            Some("http://127.0.0.1:7890".to_owned())
        );
        assert_eq!(
            normalize_proxy_server("http=127.0.0.1:8080;https=127.0.0.1:8443"),
            Some("http://127.0.0.1:8443".to_owned())
        );
        assert_eq!(
            normalize_proxy_server("socks=127.0.0.1:1080"),
            Some("socks5://127.0.0.1:1080".to_owned())
        );
        assert_eq!(normalize_proxy_server("DIRECT"), None);
    }
}
