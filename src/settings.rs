use crate::history::UsageLedger;
use crate::model::{ProviderKind, QuotaKind};
use crate::winutil::wide0;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{
    ERROR_SHARING_VIOLATION, ERROR_UNABLE_TO_MOVE_REPLACEMENT, ERROR_UNABLE_TO_MOVE_REPLACEMENT_2,
    ERROR_UNABLE_TO_REMOVE_REPLACED,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    REPLACEFILE_WRITE_THROUGH, ReplaceFileW,
};
use windows::core::{HRESULT, PCWSTR};

const APP_DIR: &str = "CodexStatus";
const SMALL_STATE_LIMIT: u64 = 1024 * 1024;
const HISTORY_STATE_LIMIT: u64 = 8 * 1024 * 1024;
const TRAY_LOG_LIMIT: u64 = 256 * 1024;
const STALE_TEMP_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const REPLACE_RETRY_BUDGET: Duration = Duration::from_millis(200);
const REPLACE_RETRY_SLEEP: Duration = Duration::from_millis(25);
static TEMPORARY_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub provider: ProviderKind,
    pub refresh_minutes: u32,
    pub display_quota: QuotaKind,
    pub alert_threshold: Option<u8>,
    pub locale: String,
    pub theme: String,
    pub onboarding_shown: bool,
    pub last_alert_reset: Option<i64>,
    pub last_alert_reset_gemini: Option<i64>,
    pub gemini_auto_refresh_enabled: bool,
    pub refresh_on_expand_enabled: bool,
    pub refresh_on_expand_interval_mins: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            provider: ProviderKind::Codex,
            refresh_minutes: 5,
            display_quota: QuotaKind::FiveHour,
            alert_threshold: None,
            locale: "auto".to_owned(),
            theme: "system".to_owned(),
            onboarding_shown: false,
            last_alert_reset: None,
            last_alert_reset_gemini: None,
            gemini_auto_refresh_enabled: true,
            refresh_on_expand_enabled: true,
            refresh_on_expand_interval_mins: 10,
        }
    }
}

impl Settings {
    pub fn last_alert_reset_for(&self, provider: ProviderKind) -> Option<i64> {
        match provider {
            ProviderKind::Codex => self.last_alert_reset,
            ProviderKind::Gemini => self.last_alert_reset_gemini,
        }
    }

    pub fn set_last_alert_reset_for(&mut self, provider: ProviderKind, value: Option<i64>) {
        match provider {
            ProviderKind::Codex => self.last_alert_reset = value,
            ProviderKind::Gemini => self.last_alert_reset_gemini = value,
        }
    }

    pub fn normalize(&mut self) {
        if !matches!(self.refresh_minutes, 1 | 5 | 15) {
            self.refresh_minutes = 5;
        }
        if !matches!(self.alert_threshold, None | Some(10 | 20 | 30)) {
            self.alert_threshold = None;
        }
        if !matches!(self.locale.as_str(), "auto" | "en" | "zh-CN") {
            self.locale = "auto".to_owned();
        }
        if !matches!(self.theme.as_str(), "system" | "light" | "dark") {
            self.theme = "system".to_owned();
        }
        if !matches!(self.refresh_on_expand_interval_mins, 1 | 5 | 10 | 15) {
            self.refresh_on_expand_interval_mins = 10;
        }
    }
}

#[derive(Debug, Clone)]
pub struct AppStore {
    directory: PathBuf,
    updates_directory: PathBuf,
}

impl AppStore {
    pub fn load_reset_attempt(&self) -> io::Result<Option<crate::reset::ResetAttempt>> {
        let path = self.directory.join("reset-attempt.json");
        match fs::metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
            Ok(metadata) if metadata.len() > SMALL_STATE_LIMIT => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Reset request record too large",
                ));
            }
            Ok(_) => {}
        }
        let attempt: Option<crate::reset::ResetAttempt> = serde_json::from_slice(&fs::read(path)?)?;
        if attempt.as_ref().is_some_and(|a| !a.valid()) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Invalid reset request record"));
        }
        Ok(attempt)
    }

    pub fn save_reset_attempt(
        &self,
        attempt: Option<&crate::reset::ResetAttempt>,
    ) -> io::Result<()> {
        write_json_atomic(&self.directory.join("reset-attempt.json"), &attempt)
    }
    pub fn discover() -> Self {
        let base =
            std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let channel = env!("CODEX_STATUS_CHANNEL");
        let store = Self {
            directory: channel_directory(&base, channel),
            updates_directory: base.join(APP_DIR).join("updates").join(channel),
        };
        store.cleanup_stale_state_files();
        store.cleanup_legacy_agy_host_files();
        store
    }

    #[cfg(test)]
    pub fn at(directory: PathBuf) -> Self {
        let updates_directory = directory.join("updates").join(env!("CODEX_STATUS_CHANNEL"));
        Self { directory, updates_directory }
    }

    pub fn load_settings(&self) -> Settings {
        let path = self.directory.join("settings.json");
        let mut settings = match read_json::<Settings>(&path, SMALL_STATE_LIMIT) {
            Some(settings) => settings,
            None => {
                backup_corrupt_settings(&path);
                Settings::default()
            }
        };
        settings.normalize();
        settings
    }

    pub fn save_settings(&self, settings: &Settings) -> io::Result<()> {
        write_json_atomic(&self.directory.join("settings.json"), settings)
    }

    pub fn load_usage_history(&self) -> UsageLedger {
        let mut history: UsageLedger =
            read_json(&self.directory.join("usage-history.json"), HISTORY_STATE_LIMIT)
                .unwrap_or_default();
        history.prune();
        history
    }

    pub fn save_usage_history(&self, history: &UsageLedger) -> io::Result<()> {
        write_json_atomic(&self.directory.join("usage-history.json"), history)
    }

    pub fn updates_directory(&self) -> PathBuf {
        self.updates_directory.clone()
    }

    pub fn gemini_quota_path(&self) -> PathBuf {
        self.directory.join("agy-quota.json")
    }

    /// Best-effort cleanup of obsolete ConPTY/statusLine files left by v0.6.32 and earlier.
    /// Never removes user data (`agy-quota.json`, `settings.json`, `usage-history.json`,
    /// `snapshot.json`, `tray-errors.log`), a non-empty `agy-workspace/`, or files through a
    /// symlink/junction reparse point.
    pub fn cleanup_legacy_agy_host_files(&self) {
        let _ = fs::remove_file(self.directory.join("agy-statusline-settings.json"));
        let _ = fs::remove_file(self.directory.join("bridge.cmd"));
        let workspace = self.directory.join("agy-workspace");
        if let Ok(meta) = fs::symlink_metadata(&workspace)
            && meta.file_type().is_dir()
            && !meta.file_type().is_symlink()
            && (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0
        {
            let _ = fs::remove_file(workspace.join("bridge.cmd"));
            // Only removes `agy-workspace` if it is completely empty.
            let _ = fs::remove_dir(&workspace);
        }
    }

    pub fn append_tray_error(&self, entry: &str) -> io::Result<()> {
        fs::create_dir_all(&self.directory)?;
        let path = self.directory.join("tray-errors.log");
        if path.metadata().is_ok_and(|metadata| metadata.len() >= TRAY_LOG_LIMIT) {
            let backup = self.directory.join("tray-errors.old.log");
            let _ = fs::remove_file(&backup);
            let _ = fs::rename(&path, backup);
        }
        let mut file = fs::OpenOptions::new().create(true).append(true).open(path)?;
        writeln!(file, "{entry}")
    }

    pub fn write_settings_error(&self, entry: &str) -> io::Result<()> {
        fs::create_dir_all(&self.directory)?;
        fs::write(self.directory.join("settings-error.log"), entry)
    }

    fn cleanup_stale_state_files(&self) {
        let Ok(entries) = fs::read_dir(&self.directory) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !is_state_temporary_name(&name) {
                continue;
            }
            let Ok(metadata) = fs::symlink_metadata(&path) else { continue };
            if !metadata.file_type().is_file()
                || !metadata
                    .modified()
                    .ok()
                    .and_then(|modified| modified.elapsed().ok())
                    .is_some_and(|age| age >= STALE_TEMP_AGE)
            {
                continue;
            }
            let _ = fs::remove_file(path);
        }
    }
}

fn is_state_temporary_name(name: &str) -> bool {
    [
        "settings.tmp-",
        "snapshot.tmp-",
        "usage-history.tmp-",
        "reset-attempt.tmp-",
        "agy-quota.tmp-",
        "agy-statusline-settings.tmp-",
    ]
    .into_iter()
    .find_map(|prefix| name.strip_prefix(prefix))
    .is_some_and(|suffix| {
        let part_count = suffix.split('-').count();
        matches!(part_count, 2 | 3)
            && suffix
                .split('-')
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    })
}

fn backup_corrupt_settings(path: &Path) {
    let Ok(metadata) = fs::metadata(path) else {
        return;
    };
    if !metadata.is_file() {
        return;
    }
    let Some(parent) = path.parent() else {
        return;
    };
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let mut backup = parent.join(format!("settings.corrupt-{ts}.json"));
    if backup.exists() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        backup = parent.join(format!("settings.corrupt-{ts}-{nanos}.json"));
    }
    if fs::rename(path, &backup).is_err() {
        let _ = fs::copy(path, &backup);
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path, limit: u64) -> Option<T> {
    if path.metadata().ok()?.len() > limit {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub(crate) fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    write_bytes_atomic(path, &bytes)
}

pub(crate) fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let sequence = TEMPORARY_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let temporary = path.with_extension(format!("tmp-{}-{nonce}-{sequence}", std::process::id()));
    let write_result = (|| {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok::<(), io::Error>(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    match replace_file(&temporary, path) {
        Ok(()) => Ok(()),
        Err(ReplaceError { error, preserve_temporary }) => {
            if !preserve_temporary {
                let _ = fs::remove_file(&temporary);
            }
            Err(error)
        }
    }
}

fn channel_directory(base: &Path, channel: &str) -> PathBuf {
    let root = base.join(APP_DIR);
    if channel == "stable" { root } else { root.join("channels").join(channel) }
}

struct ReplaceError {
    error: io::Error,
    preserve_temporary: bool,
}

fn is_replace_fallback_error(error: &windows::core::Error) -> bool {
    let code = error.code();
    code == HRESULT::from_win32(ERROR_UNABLE_TO_REMOVE_REPLACED.0)
        || code == HRESULT::from_win32(ERROR_UNABLE_TO_MOVE_REPLACEMENT.0)
        || code == HRESULT::from_win32(ERROR_UNABLE_TO_MOVE_REPLACEMENT_2.0)
}

fn windows_error_to_io(error: windows::core::Error) -> io::Error {
    let raw = error.code().0 as u32;
    if (raw & 0xFFFF_0000) == 0x8007_0000 {
        io::Error::from_raw_os_error((raw & 0xFFFF) as i32)
    } else {
        io::Error::from_raw_os_error(error.code().0)
    }
}

fn replace_file(temporary: &Path, destination: &Path) -> Result<(), ReplaceError> {
    let destination_exists = destination.exists();
    let temporary = wide0(temporary);
    let destination = wide0(destination);
    let move_fallback = || {
        retry_sharing_violation(REPLACE_RETRY_BUDGET, || unsafe {
            MoveFileExW(
                PCWSTR(temporary.as_ptr()),
                PCWSTR(destination.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        })
    };
    if !destination_exists {
        return move_fallback().map_err(|error| ReplaceError {
            error: windows_error_to_io(error),
            preserve_temporary: false,
        });
    }
    match retry_sharing_violation(REPLACE_RETRY_BUDGET, || unsafe {
        ReplaceFileW(
            PCWSTR(destination.as_ptr()),
            PCWSTR(temporary.as_ptr()),
            PCWSTR::null(),
            REPLACEFILE_WRITE_THROUGH,
            None,
            None,
        )
    }) {
        Ok(()) => Ok(()),
        Err(error) if is_replace_fallback_error(&error) => {
            // ReplaceFileW 1175/1176/1177 may have already removed or partially moved the
            // destination while leaving the temporary file intact. Fall back to MoveFileExW
            // and preserve the temporary file if fallback also fails so neither copy is lost.
            move_fallback().map_err(|fallback_error| ReplaceError {
                error: windows_error_to_io(fallback_error),
                preserve_temporary: true,
            })
        }
        Err(error) => {
            Err(ReplaceError { error: windows_error_to_io(error), preserve_temporary: false })
        }
    }
}

fn retry_sharing_violation(
    budget: Duration,
    mut operation: impl FnMut() -> windows::core::Result<()>,
) -> windows::core::Result<()> {
    let deadline = Instant::now() + budget;
    loop {
        match operation() {
            Ok(()) => return Ok(()),
            Err(error) => {
                let sharing_violation =
                    error.code() == HRESULT::from_win32(ERROR_SHARING_VIOLATION.0);
                if !sharing_violation || Instant::now() >= deadline {
                    return Err(error);
                }
                std::thread::sleep(
                    deadline.saturating_duration_since(Instant::now()).min(REPLACE_RETRY_SLEEP),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn normalizes_untrusted_settings() {
        let mut settings = Settings {
            refresh_minutes: 2,
            alert_threshold: Some(99),
            locale: "invalid".to_owned(),
            theme: "sepia".to_owned(),
            refresh_on_expand_interval_mins: 7,
            ..Settings::default()
        };
        settings.normalize();
        assert_eq!(settings, Settings::default());
        assert_eq!(settings.refresh_on_expand_interval_mins, 10);

        for valid in [1, 5, 10, 15] {
            let mut s = Settings { refresh_on_expand_interval_mins: valid, ..Settings::default() };
            s.normalize();
            assert_eq!(s.refresh_on_expand_interval_mins, valid);
        }
        for invalid in [0, 2, 3, 20, 60, u32::MAX] {
            let mut s =
                Settings { refresh_on_expand_interval_mins: invalid, ..Settings::default() };
            s.normalize();
            assert_eq!(s.refresh_on_expand_interval_mins, 10);
        }
    }

    #[test]
    fn old_settings_default_to_the_five_hour_quota() {
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "refreshMinutes": 5,
            "locale": "auto",
            "theme": "system",
            "lastAlertReset": 1_700_000_000
        }))
        .unwrap();
        assert_eq!(settings.display_quota, QuotaKind::FiveHour);
        assert_eq!(settings.last_alert_reset_for(ProviderKind::Codex), Some(1_700_000_000));
        assert_eq!(settings.last_alert_reset_for(ProviderKind::Gemini), None);
        assert!(settings.gemini_auto_refresh_enabled);
        assert!(settings.refresh_on_expand_enabled);
        assert_eq!(settings.refresh_on_expand_interval_mins, 10);
    }

    #[test]
    fn explicit_false_refresh_on_expand_in_existing_settings_is_preserved() {
        let mut settings: Settings = serde_json::from_value(serde_json::json!({
            "provider": "gemini",
            "refreshOnExpandEnabled": false,
            "refreshOnExpandIntervalMins": 10
        }))
        .unwrap();
        settings.normalize();
        assert!(!settings.refresh_on_expand_enabled);
        assert_eq!(settings.refresh_on_expand_interval_mins, 10);
    }

    #[test]
    fn v0_6_32_settings_with_legacy_gemini_host_enabled_deserialize_cleanly() {
        for flag in [true, false] {
            let settings: Settings = serde_json::from_value(serde_json::json!({
                "provider": "gemini",
                "refreshMinutes": 5,
                "displayQuota": "fiveHour",
                "locale": "zh-CN",
                "theme": "dark",
                "geminiHostEnabled": flag,
                "geminiAutoRefreshEnabled": false,
                "refreshOnExpandEnabled": true,
                "refreshOnExpandIntervalMins": 15
            }))
            .unwrap();
            assert_eq!(settings.provider, ProviderKind::Gemini);
            assert!(!settings.gemini_auto_refresh_enabled);
            assert!(settings.refresh_on_expand_enabled);
            assert_eq!(settings.refresh_on_expand_interval_mins, 15);
            assert_eq!(settings.locale, "zh-CN");
            assert_eq!(settings.theme, "dark");
        }
    }

    #[test]
    fn cleanup_legacy_agy_host_files_removes_only_obsolete_artifacts() {
        let suffix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("codex-status-legacy-clean-{suffix}"));
        let store = AppStore::at(dir.clone());
        let workspace = dir.join("agy-workspace");
        fs::create_dir_all(&workspace).unwrap();

        // Obsolete files that should be removed
        let legacy_settings = dir.join("agy-statusline-settings.json");
        let legacy_root_bridge = dir.join("bridge.cmd");
        let legacy_ws_bridge = workspace.join("bridge.cmd");
        fs::write(&legacy_settings, b"{}").unwrap();
        fs::write(&legacy_root_bridge, b"@echo off").unwrap();
        fs::write(&legacy_ws_bridge, b"@echo off").unwrap();

        // Protected user files that MUST remain untouched
        let protected = [
            dir.join("agy-quota.json"),
            dir.join("settings.json"),
            dir.join("usage-history.json"),
            dir.join("snapshot.json"),
            dir.join("tray-errors.log"),
        ];
        for path in &protected {
            fs::write(path, b"keep").unwrap();
        }

        store.cleanup_legacy_agy_host_files();

        assert!(!legacy_settings.exists());
        assert!(!legacy_root_bridge.exists());
        assert!(!legacy_ws_bridge.exists());
        assert!(!workspace.exists(), "empty agy-workspace should be removed");
        for path in &protected {
            assert!(path.exists(), "protected file must survive cleanup: {}", path.display());
        }

        // If agy-workspace contains any unknown file, it must NOT be removed.
        fs::create_dir_all(&workspace).unwrap();
        let user_file = workspace.join("user-note.txt");
        fs::write(&user_file, b"important").unwrap();
        store.cleanup_legacy_agy_host_files();
        assert!(user_file.exists());
        assert!(workspace.exists());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn alert_reset_timestamps_are_isolated_per_provider() {
        let mut settings = Settings::default();
        settings.set_last_alert_reset_for(ProviderKind::Codex, Some(100));
        settings.set_last_alert_reset_for(ProviderKind::Gemini, Some(200));
        assert_eq!(settings.last_alert_reset_for(ProviderKind::Codex), Some(100));
        assert_eq!(settings.last_alert_reset_for(ProviderKind::Gemini), Some(200));
    }

    #[test]
    fn round_trips_settings_atomically() {
        let suffix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let directory = std::env::temp_dir().join(format!("codex-status-settings-{suffix}"));
        let store = AppStore::at(directory.clone());
        let settings =
            Settings { refresh_minutes: 15, alert_threshold: Some(20), ..Settings::default() };
        store.save_settings(&settings).unwrap();
        assert_eq!(store.load_settings(), settings);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn serializes_new_refresh_switches_with_exact_camel_case_keys_and_round_trips() {
        let non_default = Settings {
            gemini_auto_refresh_enabled: false,
            refresh_on_expand_enabled: false,
            refresh_on_expand_interval_mins: 5,
            ..Settings::default()
        };
        let value = serde_json::to_value(&non_default).unwrap();
        assert_eq!(value.get("geminiAutoRefreshEnabled"), Some(&serde_json::json!(false)));
        assert_eq!(value.get("refreshOnExpandEnabled"), Some(&serde_json::json!(false)));
        assert_eq!(value.get("refreshOnExpandIntervalMins"), Some(&serde_json::json!(5)));

        let decoded: Settings = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, non_default);
    }

    #[test]
    fn corrupt_settings_file_is_backed_up_before_falling_back_to_defaults() {
        let suffix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let directory =
            std::env::temp_dir().join(format!("codex-status-corrupt-settings-{suffix}"));
        fs::create_dir_all(&directory).unwrap();
        let store = AppStore::at(directory.clone());

        // Missing file returns defaults without creating any backup.
        assert_eq!(store.load_settings(), Settings::default());
        let backups_before = fs::read_dir(&directory)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("settings.corrupt-"))
            .count();
        assert_eq!(backups_before, 0);

        // Corrupt JSON is preserved verbatim in settings.corrupt-*.json and defaults are returned.
        let raw_corrupt = r#"{"refreshMinutes":"not-a-number","theme":"dark"}"#;
        fs::write(directory.join("settings.json"), raw_corrupt).unwrap();
        assert_eq!(store.load_settings(), Settings::default());

        let backups: Vec<PathBuf> = fs::read_dir(&directory)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name().and_then(|name| name.to_str()).is_some_and(|name| {
                    name.starts_with("settings.corrupt-") && name.ends_with(".json")
                })
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read_to_string(&backups[0]).unwrap(), raw_corrupt);

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn reset_attempt_survives_restart_and_corruption_fails_closed() {
        let suffix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let directory = std::env::temp_dir().join(format!("codex-status-reset-record-{suffix}"));
        let store = AppStore::at(directory.clone());
        assert_eq!(store.load_reset_attempt().unwrap(), None);
        let attempt = crate::reset::ResetAttempt::new(
            "a".repeat(64),
            crate::model::ResetCredit { id: Some("fixture".into()), expires_at: None },
        )
        .unwrap();
        store.save_reset_attempt(Some(&attempt)).unwrap();
        assert_eq!(AppStore::at(directory.clone()).load_reset_attempt().unwrap(), Some(attempt));
        store.save_reset_attempt(None).unwrap();
        assert_eq!(store.load_reset_attempt().unwrap(), None);
        fs::write(directory.join("reset-attempt.json"), b"invalid").unwrap();
        assert!(store.load_reset_attempt().is_err());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn round_trips_usage_history_atomically() {
        let suffix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let directory = std::env::temp_dir().join(format!("codex-status-history-{suffix}"));
        let store = AppStore::at(directory.clone());
        let history = UsageLedger::default();
        store.save_usage_history(&history).unwrap();
        assert_eq!(store.load_usage_history(), history);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn stable_keeps_its_existing_state_directory_and_other_channels_are_isolated() {
        let base = Path::new(r"C:\Users\Example\AppData\Local");
        assert_eq!(channel_directory(base, "stable"), base.join(APP_DIR));
        assert_eq!(
            channel_directory(base, "development"),
            base.join(APP_DIR).join("channels").join("development")
        );
        assert_eq!(
            channel_directory(base, "portable"),
            base.join(APP_DIR).join("channels").join("portable")
        );
    }

    #[test]
    fn failed_atomic_replace_removes_its_temporary_file() {
        let directory =
            std::env::temp_dir().join(format!("codex-status-settings-{}", std::process::id()));
        let destination = directory.join("settings.json");
        fs::create_dir_all(&destination).unwrap();

        assert!(write_json_atomic(&destination, &Settings::default()).is_err());
        let leftovers = fs::read_dir(&directory)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("settings.tmp-"))
            .count();
        assert_eq!(leftovers, 0);

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn oversized_history_file_is_rejected_before_reading() {
        let suffix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let directory = std::env::temp_dir().join(format!("codex-status-history-limit-{suffix}"));
        fs::create_dir_all(&directory).unwrap();
        let file = fs::File::create(directory.join("usage-history.json")).unwrap();
        file.set_len(HISTORY_STATE_LIMIT + 1).unwrap();
        let store = AppStore::at(directory.clone());
        assert_eq!(store.load_usage_history(), UsageLedger::default());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn tray_error_log_rotates_at_the_fixed_limit() {
        let suffix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let directory = std::env::temp_dir().join(format!("codex-status-tray-log-{suffix}"));
        fs::create_dir_all(&directory).unwrap();
        fs::File::create(directory.join("tray-errors.log"))
            .unwrap()
            .set_len(TRAY_LOG_LIMIT)
            .unwrap();
        let store = AppStore::at(directory.clone());
        store.append_tray_error("new failure").unwrap();
        assert!(directory.join("tray-errors.old.log").is_file());
        assert_eq!(fs::read_to_string(directory.join("tray-errors.log")).unwrap(), "new failure\n");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn stale_cleanup_matches_only_our_exact_temporary_names() {
        assert!(is_state_temporary_name("settings.tmp-123-0"));
        assert!(is_state_temporary_name("settings.tmp-123-456789-0"));
        assert!(is_state_temporary_name("snapshot.tmp-7-42"));
        assert!(is_state_temporary_name("usage-history.tmp-1-9"));
        assert!(is_state_temporary_name("reset-attempt.tmp-1-9"));
        assert!(!is_state_temporary_name("reset-attempt.json"));
        assert!(!is_state_temporary_name("notes.tmp-backup"));
        assert!(!is_state_temporary_name("settings.tmp-old-0"));
        assert!(!is_state_temporary_name("settings.tmp-1-2-extra"));
    }

    #[test]
    fn sharing_violation_retry_recovers_and_skips_permanent_errors() {
        let mut attempts = 0;
        let recovered = retry_sharing_violation(Duration::from_millis(100), || {
            attempts += 1;
            if attempts < 3 {
                Err(windows::core::Error::from_hresult(HRESULT::from_win32(
                    ERROR_SHARING_VIOLATION.0,
                )))
            } else {
                Ok(())
            }
        });
        assert!(recovered.is_ok());
        assert_eq!(attempts, 3);

        let mut permanent_attempts = 0;
        let permanent = retry_sharing_violation(Duration::from_millis(100), || {
            permanent_attempts += 1;
            Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL))
        });
        assert!(permanent.is_err());
        assert_eq!(permanent_attempts, 1);
    }

    #[test]
    fn replace_fallback_classifier_matches_1175_1176_and_1177_only() {
        let e1175 = windows::core::Error::from_hresult(HRESULT::from_win32(
            ERROR_UNABLE_TO_REMOVE_REPLACED.0,
        ));
        let e1176 = windows::core::Error::from_hresult(HRESULT::from_win32(
            ERROR_UNABLE_TO_MOVE_REPLACEMENT.0,
        ));
        let e1177 = windows::core::Error::from_hresult(HRESULT::from_win32(
            ERROR_UNABLE_TO_MOVE_REPLACEMENT_2.0,
        ));
        let sharing =
            windows::core::Error::from_hresult(HRESULT::from_win32(ERROR_SHARING_VIOLATION.0));
        assert!(is_replace_fallback_error(&e1175));
        assert!(is_replace_fallback_error(&e1176));
        assert!(is_replace_fallback_error(&e1177));
        assert!(!is_replace_fallback_error(&sharing));
    }

    #[test]
    fn windows_error_to_io_preserves_win32_error_kind() {
        use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND};
        let denied = windows_error_to_io(windows::core::Error::from_hresult(HRESULT::from_win32(
            ERROR_ACCESS_DENIED.0,
        )));
        assert_eq!(denied.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(denied.raw_os_error(), Some(ERROR_ACCESS_DENIED.0 as i32));

        let not_found = windows_error_to_io(windows::core::Error::from_hresult(
            HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0),
        ));
        assert_eq!(not_found.kind(), io::ErrorKind::NotFound);
        assert_eq!(not_found.raw_os_error(), Some(ERROR_FILE_NOT_FOUND.0 as i32));
    }
}
