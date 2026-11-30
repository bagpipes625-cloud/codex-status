//! Hidden ConPTY host for the official interactive Antigravity CLI (`agy.exe`).
//!
//! Launches `agy.exe --settings <temp_settings.json>` inside a windowless Windows
//! Pseudo Console (ConPTY) with a kill-on-close `JobObject`, draining PTY output
//! on a lightweight background thread while receiving quota updates passively via
//! the official `statusLine` command bridge.

use crate::settings::write_json_atomic;
use crate::winhttp::{ProxyMode, Session, Timeouts};
use crate::winutil::wide0;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::ffi::{OsString, c_void};
use std::fs::{self, File};
use std::io::Read;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Instant;
use windows::Win32::Foundation::{
    CloseHandle, GlobalFree, HANDLE, HGLOBAL, INVALID_HANDLE_VALUE, STILL_ACTIVE,
};
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_NAMED_PROXY, WINHTTP_AUTO_DETECT_TYPE_DHCP, WINHTTP_AUTO_DETECT_TYPE_DNS_A,
    WINHTTP_AUTOPROXY_AUTO_DETECT, WINHTTP_AUTOPROXY_CONFIG_URL, WINHTTP_AUTOPROXY_OPTIONS,
    WINHTTP_CURRENT_USER_IE_PROXY_CONFIG, WINHTTP_PROXY_INFO,
    WinHttpGetIEProxyConfigForCurrentUser, WinHttpGetProxyForUrl,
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
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR, w};
use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;

const PTY_COLS: i16 = 120;
const PTY_ROWS: i16 = 30;
const PROCESS_STOP_WAIT_MS: u32 = 2_000;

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

struct HostedAgy {
    // Drop order matters: close JobObject first to terminate the entire process tree,
    // then close PseudoConsole so the output pipe hits EOF and the drain thread exits.
    job: Option<OwnedHandle>,
    pty: Option<OwnedPseudoConsole>,
    pty_input_write: Option<OwnedHandle>,
    process: Option<OwnedHandle>,
    drain_thread: Option<thread::JoinHandle<()>>,
    #[cfg(test)]
    captured_output: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    pid: u32,
    started_at: Instant,
}

impl HostedAgy {
    fn is_alive(&self) -> bool {
        let Some(ref proc_handle) = self.process else {
            return false;
        };
        let mut exit_code = 0u32;
        let ok = unsafe { GetExitCodeProcess(proc_handle.raw(), &mut exit_code).is_ok() };
        ok && exit_code == STILL_ACTIVE.0 as u32
    }

    fn shutdown(&mut self) {
        // 1. Closing the kill-on-close JobObject immediately terminates agy.exe and all descendants.
        self.job = None;
        // 2. Closing the PseudoConsole releases conhost and causes pty_output_read to hit EOF.
        self.pty = None;
        // 3. Close our write end of PTY stdin.
        self.pty_input_write = None;
        // 4. Reap process handle with a bounded wait.
        if let Some(proc_handle) = self.process.take() {
            unsafe {
                let _ = WaitForSingleObject(proc_handle.raw(), PROCESS_STOP_WAIT_MS);
            }
        }
        // 5. Join the output drain thread (already unblocked by ClosePseudoConsole).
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
        let agy_exe = resolve_agy_binary().ok_or(HostError::AgyNotFound)?;
        let session = spawn_hosted_agy(&agy_exe, &self.config)?;
        self.session = Some(session);
        Ok(())
    }

    pub fn stop(&mut self) {
        self.session = None;
    }

    pub fn restart(&mut self) -> Result<(), HostError> {
        self.stop();
        self.start()
    }
}

impl Drop for GeminiHost {
    fn drop(&mut self) {
        self.stop();
    }
}

const BRIDGE_SCRIPT_NAME: &str = "bridge.cmd";

fn escape_cmd_path(path: &Path) -> String {
    path.to_string_lossy().replace('%', "%%")
}

pub fn build_bridge_script_content(bridge_exe: &Path, quota_path: &Path) -> String {
    format!(
        "@echo off\r\nchcp 65001 >nul\r\n\"{}\" --statusline-bridge \"{}\"\r\n",
        escape_cmd_path(bridge_exe),
        escape_cmd_path(quota_path),
    )
}

pub fn build_statusline_settings_json(workspace_dir: &Path) -> Value {
    json!({
        "trustedWorkspaces": [workspace_dir.to_string_lossy()],
        "statusLine": {
            "type": "command",
            "command": BRIDGE_SCRIPT_NAME,
            "enabled": true,
            "stack_with_default": false
        }
    })
}

fn spawn_hosted_agy(agy_exe: &Path, config: &AgyHostConfig) -> Result<HostedAgy, HostError> {
    fs::create_dir_all(&config.workspace_dir)?;
    if let Some(parent) = config.quota_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let bridge_script_path = config.workspace_dir.join(BRIDGE_SCRIPT_NAME);
    let bridge_script = build_bridge_script_content(&config.bridge_exe, &config.quota_path);
    fs::write(&bridge_script_path, bridge_script.as_bytes())?;

    let settings_json = build_statusline_settings_json(&config.workspace_dir);
    write_json_atomic(&config.settings_path, &settings_json)?;

    // Create two anonymous pipes for ConPTY I/O (non-inheritable).
    let mut pty_in_read = HANDLE::default();
    let mut pty_in_write = HANDLE::default();
    unsafe {
        CreatePipe(&mut pty_in_read, &mut pty_in_write, None, 0)?;
    }
    let pty_in_read = OwnedHandle(pty_in_read);
    let pty_in_write = OwnedHandle(pty_in_write);

    let mut pty_out_read = HANDLE::default();
    let mut pty_out_write = HANDLE::default();
    unsafe {
        CreatePipe(&mut pty_out_read, &mut pty_out_write, None, 0)?;
    }
    let pty_out_read = OwnedHandle(pty_out_read);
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

    let attr_list = ProcThreadAttrList::new_with_pseudoconsole(pty.0)?;
    let mut startup_info = STARTUPINFOEXW::default();
    startup_info.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    // Set STARTF_USESTDHANDLES with null std handles so Windows binds the child's
    // console stdio to the PseudoConsole instead of inheriting redirected parent pipes.
    startup_info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup_info.lpAttributeList = attr_list.ptr;

    let app_wide = wide0(agy_exe);
    let cmd_str =
        format!("\"{}\" --settings \"{}\"", agy_exe.display(), config.settings_path.display());
    let mut cmd_wide = wide0(&cmd_str);
    let cwd_wide = wide0(&config.workspace_dir);
    let env_block = build_child_environment();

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

    let resume_res = unsafe { ResumeThread(thread_handle.raw()) };
    if resume_res == u32::MAX {
        let err = windows::core::Error::from_thread();
        unsafe {
            let _ = TerminateProcess(process_handle.raw(), 1);
        }
        return Err(HostError::Windows(err));
    }
    drop(thread_handle);

    // Spawn a lightweight background thread to continuously drain ConPTY output
    // so the pipe buffer never fills up and stalls the interactive TUI.
    let mut out_read_for_thread = pty_out_read;
    let raw_read = out_read_for_thread.take();
    let mut pipe = unsafe { File::from_raw_handle(raw_read.0) };
    #[cfg(test)]
    let captured_output = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    #[cfg(test)]
    let captured_for_thread = captured_output.clone();
    let drain_thread = thread::Builder::new()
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
        })
        .ok();

    Ok(HostedAgy {
        job: Some(job),
        pty: Some(pty),
        pty_input_write: Some(pty_in_write),
        process: Some(process_handle),
        drain_thread,
        #[cfg(test)]
        captured_output,
        pid,
        started_at: Instant::now(),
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

fn build_child_environment() -> Vec<u16> {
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

    let has_env_proxy =
        ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"].iter().any(|key| vars.contains_key(*key));
    if !has_env_proxy && let Some(proxy) = resolve_windows_proxy_for_url() {
        vars.insert(
            "HTTP_PROXY".to_owned(),
            (OsString::from("HTTP_PROXY"), OsString::from(&proxy)),
        );
        vars.insert(
            "HTTPS_PROXY".to_owned(),
            (OsString::from("HTTPS_PROXY"), OsString::from(&proxy)),
        );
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
            let candidate = dir.join("agy.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        let candidate = PathBuf::from(local_app_data).join("agy").join("bin").join("agy.exe");
        if candidate.is_file() {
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

fn resolve_windows_proxy_for_url() -> Option<String> {
    let mut ie_config = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
    if unsafe { WinHttpGetIEProxyConfigForCurrentUser(&mut ie_config) }.is_err() {
        return read_windows_system_proxy();
    }
    let auto_detect = ie_config.fAutoDetect.as_bool();
    let auto_config_url = pwstr_to_string_and_free(ie_config.lpszAutoConfigUrl);
    let fixed_proxy = pwstr_to_string_and_free(ie_config.lpszProxy);
    let _ = pwstr_to_string_and_free(ie_config.lpszProxyBypass);

    if let Some(proxy) = fixed_proxy.as_deref().and_then(normalize_proxy_server) {
        return Some(proxy);
    }

    if auto_config_url.is_some() || auto_detect {
        let session =
            Session::open("CodexStatus Proxy Resolver", ProxyMode::NoProxy, Timeouts::API).ok()?;
        let pac_wide: Option<Vec<u16>> = auto_config_url.as_deref().map(wide0);
        let mut options =
            WINHTTP_AUTOPROXY_OPTIONS { fAutoLogonIfChallenged: true.into(), ..Default::default() };
        if let Some(ref wide) = pac_wide {
            options.dwFlags = WINHTTP_AUTOPROXY_CONFIG_URL;
            options.lpszAutoConfigUrl = PCWSTR(wide.as_ptr());
        } else {
            options.dwFlags = WINHTTP_AUTOPROXY_AUTO_DETECT;
            options.dwAutoDetectFlags =
                WINHTTP_AUTO_DETECT_TYPE_DHCP | WINHTTP_AUTO_DETECT_TYPE_DNS_A;
        }
        for probe_url in
            [w!("https://antigravity.google/"), w!("https://cloudcode-pa.googleapis.com/")]
        {
            let mut proxy_info = WINHTTP_PROXY_INFO::default();
            let ok = unsafe {
                WinHttpGetProxyForUrl(
                    session.raw_handle(),
                    probe_url,
                    &mut options,
                    &mut proxy_info,
                )
                .is_ok()
            };
            let resolved = pwstr_to_string_and_free(proxy_info.lpszProxy);
            let _ = pwstr_to_string_and_free(proxy_info.lpszProxyBypass);
            if ok
                && proxy_info.dwAccessType == WINHTTP_ACCESS_TYPE_NAMED_PROXY
                && let Some(proxy) = resolved.as_deref().and_then(normalize_proxy_server)
            {
                return Some(proxy);
            }
        }
    }

    read_windows_system_proxy()
}

fn read_windows_system_proxy() -> Option<String> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key =
        hkcu.open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings").ok()?;
    let enabled: u32 = key.get_value("ProxyEnable").unwrap_or(0);
    if enabled == 0 {
        return None;
    }
    let server: String = key.get_value("ProxyServer").ok()?;
    normalize_proxy_server(&server)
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

// Compile-time check that INVALID_HANDLE_VALUE is available if needed.
const _: HANDLE = INVALID_HANDLE_VALUE;

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut startup_info = STARTUPINFOEXW::default();
        startup_info.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup_info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup_info.lpAttributeList = attr_list.ptr;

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
}
