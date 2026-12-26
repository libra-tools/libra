//! Shared SIGINT/SIGTERM process-terminate gate.
//!
//! Extracted from the retired TUI module (W5-03): the gate never depended on
//! any UI — it installs signal listeners and lets long-running foreground
//! commands (`libra code`'s Web lifecycle) await the first terminate signal
//! and coordinate a graceful shutdown.

use std::{sync::Arc, time::Instant};

/// Shared SIGTERM gate for foreground Code lifecycle shutdown.
#[derive(Clone, Debug)]
pub struct ProcessTerminateGate {
    signaled: Arc<std::sync::atomic::AtomicBool>,
    signaled_at: Arc<std::sync::Mutex<Option<Instant>>>,
    notify: Arc<tokio::sync::Notify>,
}

impl ProcessTerminateGate {
    /// Install SIGINT and (on Unix) SIGTERM listeners synchronously, then wait
    /// for the first signal on a background task.
    pub fn install() -> anyhow::Result<Self> {
        let gate = Self {
            signaled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            signaled_at: Arc::new(std::sync::Mutex::new(None)),
            notify: Arc::new(tokio::sync::Notify::new()),
        };
        let signaled = Arc::clone(&gate.signaled);
        let signaled_at = Arc::clone(&gate.signaled_at);
        let notify = Arc::clone(&gate.notify);

        // Install the platform listeners synchronously so a signal arriving
        // immediately after `install()` returns cannot be missed before the
        // background task is first polled.
        let shutdown = ShutdownSignal::install();
        tokio::spawn(async move {
            shutdown.wait().await;
            {
                let mut stamped = signaled_at
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if stamped.is_none() {
                    *stamped = Some(Instant::now());
                }
            }
            signaled.store(true, std::sync::atomic::Ordering::Release);
            notify.notify_waiters();
        });

        Ok(gate)
    }

    pub fn is_signaled(&self) -> bool {
        self.signaled.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Instant the first terminate signal was observed, if any.
    pub fn signaled_at(&self) -> Option<Instant> {
        *self
            .signaled_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub async fn wait(&self) {
        loop {
            // Creating `Notified` does not register a waiter until it is
            // enabled/polled. Enable first, then read the flag, otherwise a
            // SIGINT/SIGTERM between the load and registration is lost and
            // web-only `wait()` can hang forever.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_signaled() {
                return;
            }
            notified.await;
        }
    }
}

/// Installed platform shutdown listeners.
///
/// Unix listens for SIGINT and SIGTERM; Windows listens for console
/// `CTRL_C_EVENT`, `CTRL_BREAK_EVENT`, and `CTRL_CLOSE_EVENT`. When no
/// platform listener can be registered, waiting falls back to Tokio's
/// portable `ctrl_c()`.
pub struct ShutdownSignal {
    #[cfg(unix)]
    interrupt: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    terminate: Option<tokio::signal::unix::Signal>,
    #[cfg(windows)]
    ctrl_c: Option<tokio::signal::windows::CtrlC>,
    #[cfg(windows)]
    ctrl_break: Option<tokio::signal::windows::CtrlBreak>,
    #[cfg(windows)]
    ctrl_close: Option<tokio::signal::windows::CtrlClose>,
}

impl ShutdownSignal {
    /// Register all listeners supported by the current platform.
    pub fn install() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};

            Self {
                interrupt: signal(SignalKind::interrupt()).ok(),
                terminate: signal(SignalKind::terminate()).ok(),
            }
        }
        #[cfg(windows)]
        {
            use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close};

            Self {
                ctrl_c: ctrl_c().ok(),
                ctrl_break: ctrl_break().ok(),
                ctrl_close: ctrl_close().ok(),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            Self {}
        }
    }

    /// Wait for the first shutdown signal.
    pub async fn wait(self) {
        #[cfg(unix)]
        {
            match (self.interrupt, self.terminate) {
                (Some(mut interrupt), Some(mut terminate)) => {
                    tokio::select! {
                        _ = interrupt.recv() => {}
                        _ = terminate.recv() => {}
                    }
                }
                (Some(mut interrupt), None) => {
                    let _ = interrupt.recv().await;
                }
                (None, Some(mut terminate)) => {
                    let _ = terminate.recv().await;
                }
                (None, None) => {
                    let _ = tokio::signal::ctrl_c().await;
                }
            }
        }
        #[cfg(windows)]
        {
            let Self {
                ctrl_c,
                ctrl_break,
                ctrl_close,
            } = self;
            if ctrl_c.is_none() && ctrl_break.is_none() && ctrl_close.is_none() {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
            let wait_ctrl_c = async move {
                if let Some(mut signal) = ctrl_c {
                    let _ = signal.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let wait_ctrl_break = async move {
                if let Some(mut signal) = ctrl_break {
                    let _ = signal.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let wait_ctrl_close = async move {
                if let Some(mut signal) = ctrl_close {
                    let _ = signal.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                _ = wait_ctrl_c => {}
                _ = wait_ctrl_break => {}
                _ = wait_ctrl_close => {}
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = self;
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

#[cfg(test)]
mod process_terminate_gate_tests {
    use std::{sync::Arc, time::Duration};

    use super::ProcessTerminateGate;

    fn test_gate() -> ProcessTerminateGate {
        ProcessTerminateGate {
            signaled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            signaled_at: Arc::new(std::sync::Mutex::new(None)),
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    #[tokio::test]
    async fn wait_returns_when_already_signaled_without_notify() {
        let gate = test_gate();
        gate.signaled
            .store(true, std::sync::atomic::Ordering::Release);
        tokio::time::timeout(Duration::from_millis(100), gate.wait())
            .await
            .expect("already-signaled wait must return without a notification");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wait_does_not_miss_concurrent_terminate_signal() {
        for _ in 0..100 {
            let gate = test_gate();
            let waiter = {
                let gate = gate.clone();
                tokio::spawn(async move {
                    gate.wait().await;
                })
            };
            let signaler = {
                let gate = gate.clone();
                tokio::spawn(async move {
                    gate.signaled
                        .store(true, std::sync::atomic::Ordering::Release);
                    {
                        let mut stamped = gate
                            .signaled_at
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        *stamped = Some(std::time::Instant::now());
                    }
                    gate.notify.notify_waiters();
                })
            };
            signaler.await.expect("signaler join");
            tokio::time::timeout(Duration::from_millis(500), waiter)
                .await
                .expect("wait must observe concurrent terminate without lost wakeup")
                .expect("waiter join");
        }
    }
}
