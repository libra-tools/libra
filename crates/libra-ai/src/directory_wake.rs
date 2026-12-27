//! Best-effort macOS wakeups for filesystem queues. No directory contents
//! are read here. The caller always rescans and enforces its own locks.
use std::{
    fs::{File, OpenOptions},
    os::unix::{
        fs::OpenOptionsExt,
        io::{AsRawFd, FromRawFd, OwnedFd},
    },
    path::Path,
    ptr,
    time::Duration,
};

pub(crate) struct DirectoryWake {
    queue: OwnedFd,
    _directory: File,
}

impl DirectoryWake {
    pub(crate) fn arm(path: &Path) -> Option<Self> {
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
            .ok()?;
        // SAFETY: kqueue takes no arguments and returns a new fd on success.
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return None;
        }
        // SAFETY: ownership of the newly allocated descriptor transfers once.
        let queue = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: fd is open and the third argument is a valid descriptor flag.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return None;
        }
        let change = libc::kevent {
            ident: dir.as_raw_fd() as _,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: libc::NOTE_WRITE | libc::NOTE_RENAME | libc::NOTE_DELETE,
            data: 0,
            udata: ptr::null_mut(),
        };
        // SAFETY: one initialized change, no output buffer, both fds live.
        let result = unsafe { libc::kevent(fd, &change, 1, ptr::null_mut(), 0, ptr::null()) };
        (result == 0).then_some(Self {
            queue,
            _directory: dir,
        })
    }

    // Never put the caller's admission or consumer lock into this blocking
    // task. Cancellation can leave only the two private fds until timeout.
    pub(crate) async fn wait(self, duration: Duration) -> Option<Self> {
        let until = std::time::Instant::now() + duration.min(Duration::from_millis(200));
        tokio::task::spawn_blocking(move || {
            let remaining = until.saturating_duration_since(std::time::Instant::now());
            let timeout = libc::timespec {
                tv_sec: 0,
                tv_nsec: remaining.subsec_nanos().into(),
            };
            let mut event = std::mem::MaybeUninit::<libc::kevent>::uninit();
            // SAFETY: the queue and timeout are live, the kernel can write one event.
            let count = unsafe {
                libc::kevent(
                    self.queue.as_raw_fd(),
                    ptr::null(),
                    0,
                    event.as_mut_ptr(),
                    1,
                    &timeout,
                )
            };
            if count < 0 {
                return None;
            }
            if count == 1 {
                // SAFETY: kevent returned one initialized entry.
                let event = unsafe { event.assume_init() };
                if event.flags & (libc::EV_ERROR | libc::EV_EOF) != 0
                    || event.fflags & (libc::NOTE_DELETE | libc::NOTE_RENAME) != 0
                {
                    return None;
                }
            }
            Some(self)
        })
        .await
        .ok()
        .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn invalidated_directory_falls_back_to_scanning() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("queue");
        assert!(DirectoryWake::arm(&dir).is_none());
        std::fs::create_dir(&dir).unwrap();
        let watch = DirectoryWake::arm(&dir).unwrap();
        std::fs::rename(&dir, root.path().join("old")).unwrap();
        assert!(watch.wait(Duration::from_millis(100)).await.is_none());
    }
}
