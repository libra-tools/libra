//! Kill-on-close Windows Job Objects for spawned child process trees.

use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr,
};

use windows_sys::Win32::{
    Foundation::HANDLE,
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
        },
        Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        },
    },
};

pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Owns a Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
///
/// Callers retain this guard for the lifetime of the child tree. Dropping the
/// guard closes the job handle, which terminates every process still assigned
/// to the job. A memory ceiling can be enabled atomically with the job limits.
pub(crate) struct WindowsJobGuard {
    handle: OwnedHandle,
}

impl WindowsJobGuard {
    pub(crate) fn new(memory_limit: Option<u64>) -> io::Result<Self> {
        // SAFETY: both name and security attributes are optional; a non-null
        // handle is immediately owned by `OwnedHandle`.
        let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `CreateJobObjectW` returned a fresh owned handle.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if let Some(bytes) = memory_limit {
            if bytes == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Windows job memory limit must be greater than zero",
                ));
            }
            let limit = usize::try_from(bytes).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Windows job memory limit exceeds address space",
                )
            })?;
            limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY;
            limits.ProcessMemoryLimit = limit;
        }
        // SAFETY: `handle` is live and `limits` is initialized for the
        // JobObjectExtendedLimitInformation class.
        let set = unsafe {
            SetInformationJobObject(
                handle.as_raw_handle() as HANDLE,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if set == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle })
    }

    /// Assign one live process to this job. Callers invoke this promptly after
    /// spawning the process so descendants inherit the job before they fork.
    pub(crate) fn assign(&self, pid: u32) -> io::Result<()> {
        if pid == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows job cannot assign PID 0",
            ));
        }
        // SAFETY: OpenProcess either returns null or a fresh process handle.
        let raw = unsafe {
            OpenProcess(
                PROCESS_SET_QUOTA | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            )
        };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a non-null process handle owned by this scope.
        let process = unsafe { OwnedHandle::from_raw_handle(raw) };
        // SAFETY: both handles are live and owned for the duration of the call.
        if unsafe {
            AssignProcessToJobObject(
                self.handle.as_raw_handle() as HANDLE,
                process.as_raw_handle() as HANDLE,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Terminate every process currently in the job without closing the job.
    pub(crate) fn terminate(&self, exit_code: u32) -> io::Result<()> {
        // SAFETY: `self.handle` is a live Job Object handle.
        if unsafe { TerminateJobObject(self.handle.as_raw_handle() as HANDLE, exit_code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        os::windows::process::CommandExt,
        process::Command,
        time::{Duration, Instant},
    };

    use super::*;

    #[test]
    fn closing_job_terminates_assigned_child() {
        let mut child = Command::new("cmd.exe")
            .args(["/V:OFF", "/S", "/C", "ping -n 30 127.0.0.1 >nul"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn job fixture");
        let job = WindowsJobGuard::new(Some(512 * 1024 * 1024)).expect("create kill-on-close job");
        job.assign(child.id()).expect("assign child to job");
        drop(job);
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait().expect("wait for child").is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            child.try_wait().expect("wait for child").is_some(),
            "closing the job handle must terminate its assigned child"
        );
        let _ = child.kill();
        let _ = child.wait();
    }
}
