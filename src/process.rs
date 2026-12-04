//! Isolated Windows child process spawning (`CREATE_SUSPENDED` + JobObject).

use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
};

#[derive(Debug)]
pub enum ProcessError {
    Spawn(std::io::Error),
    Isolation(String),
}

pub struct IsolatedChild {
    pub child: Child,
    job: Option<JobGuard>,
}

impl IsolatedChild {
    /// Spawns `cmd` suspended with `CREATE_NO_WINDOW`, assigns it to a kill-on-close JobObject,
    /// and then resumes the primary thread.
    pub fn spawn(cmd: &mut Command) -> Result<Self, ProcessError> {
        Self::spawn_with_options(cmd, false)
    }

    /// Spawns `cmd` suspended with `CREATE_NO_WINDOW`, assigns it to a kill-on-close JobObject
    /// with `JOB_OBJECT_LIMIT_ACTIVE_PROCESS = 1` (preventing child-process spawning such as
    /// background updaters), and then resumes the primary thread.
    pub fn spawn_single_process(cmd: &mut Command) -> Result<Self, ProcessError> {
        Self::spawn_with_options(cmd, true)
    }

    fn spawn_with_options(
        cmd: &mut Command,
        single_process_limit: bool,
    ) -> Result<Self, ProcessError> {
        cmd.creation_flags(CREATE_NO_WINDOW.0 | CREATE_SUSPENDED.0);
        let mut child = cmd.spawn().map_err(ProcessError::Spawn)?;
        let suspended_thread = match SuspendedThread::find(child.id()) {
            Ok(thread) => thread,
            Err(error) => {
                terminate_child(&mut child);
                return Err(ProcessError::Isolation(error.to_string()));
            }
        };
        let job = match JobGuard::assign(&child, single_process_limit) {
            Ok(job) => job,
            Err(error) => {
                terminate_child(&mut child);
                return Err(ProcessError::Isolation(error.to_string()));
            }
        };
        if let Err(error) = suspended_thread.resume() {
            drop(job);
            terminate_child(&mut child);
            return Err(ProcessError::Isolation(error.to_string()));
        }
        drop(suspended_thread);
        Ok(Self { child, job: Some(job) })
    }

    /// Closes the JobObject first to terminate the entire process tree (releasing any inherited
    /// pipes), then ensures the direct child is terminated and reaped.
    pub fn terminate(&mut self) {
        self.job = None;
        terminate_child(&mut self.child);
    }
}

impl Drop for IsolatedChild {
    fn drop(&mut self) {
        self.terminate();
    }
}

pub fn terminate_child(child: &mut Child) {
    if child.try_wait().ok().flatten().is_none() {
        let _ = child.kill();
    }
    let _ = child.wait();
}

struct SuspendedThread(HANDLE);

impl SuspendedThread {
    fn find(process_id: u32) -> windows::core::Result<Self> {
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)?;
            let mut entry = THREADENTRY32 {
                dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
                ..Default::default()
            };
            let result = (|| {
                Thread32First(snapshot, &mut entry)?;
                loop {
                    if entry.th32OwnerProcessID == process_id {
                        return OpenThread(THREAD_SUSPEND_RESUME, false, entry.th32ThreadID)
                            .map(Self);
                    }
                    if Thread32Next(snapshot, &mut entry).is_err() {
                        return Err(windows::core::Error::from_thread());
                    }
                }
            })();
            let _ = CloseHandle(snapshot);
            result
        }
    }

    fn resume(&self) -> windows::core::Result<()> {
        let previous_count = unsafe { ResumeThread(self.0) };
        if previous_count == u32::MAX { Err(windows::core::Error::from_thread()) } else { Ok(()) }
    }
}

impl Drop for SuspendedThread {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct JobGuard(HANDLE);

impl JobGuard {
    fn assign(child: &Child, single_process_limit: bool) -> windows::core::Result<Self> {
        unsafe {
            let job = CreateJobObjectW(None, None)?;
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if single_process_limit {
                limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
                limits.BasicLimitInformation.ActiveProcessLimit = 1;
            }
            if let Err(error) = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                std::mem::size_of_val(&limits) as u32,
            ) {
                let _ = CloseHandle(job);
                return Err(error);
            }
            let process = HANDLE(child.as_raw_handle());
            if let Err(error) = AssignProcessToJobObject(job, process) {
                let _ = CloseHandle(job);
                return Err(error);
            }
            Ok(Self(job))
        }
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::process::Stdio;

    #[test]
    fn isolated_child_runs_command_and_terminates_cleanly() {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/D", "/C", "echo 0123456789"]).stdin(Stdio::null()).stdout(Stdio::piped());
        let mut isolated = IsolatedChild::spawn(&mut cmd).unwrap();
        let mut stdout = String::new();
        isolated.child.stdout.take().unwrap().read_to_string(&mut stdout).unwrap();
        let status = isolated.child.wait().unwrap();
        assert!(status.success());
        assert_eq!(stdout.trim(), "0123456789");
    }

    #[test]
    fn isolated_child_single_process_limit_runs_builtin_command() {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/D", "/C", "echo single-proc"]).stdin(Stdio::null()).stdout(Stdio::piped());
        let mut isolated = IsolatedChild::spawn_single_process(&mut cmd).unwrap();
        let mut stdout = String::new();
        isolated.child.stdout.take().unwrap().read_to_string(&mut stdout).unwrap();
        let status = isolated.child.wait().unwrap();
        assert!(status.success());
        assert_eq!(stdout.trim(), "single-proc");
    }
}
