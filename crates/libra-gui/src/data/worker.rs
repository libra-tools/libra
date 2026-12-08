//! Single background worker that owns every repository read for the window.
//!
//! The worker binds its reader futures to a task-local request scope, runs async readers on
//! one long-lived current-thread runtime, and publishes numbered snapshots.
//! The UI only sends requests and takes snapshots; it never touches a database
//! or the filesystem on the GPUI main thread (ADR-UID-01).

use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use super::{
    repo,
    snapshot::{DataError, RepoContext, Snapshot},
    state::SourceState,
};
use crate::internal::worktree_scope::{RequestScope, with_request_scope};

/// Upper bound on queued requests; older requests are dropped (superseded).
pub const QUEUE_CAP: usize = 8;
/// Budget for joining the worker when the window closes.
pub const CLOSE_BUDGET: Duration = Duration::from_secs(3);

/// One read result: state, optional context/message and History rows.
#[derive(Debug, Clone)]
pub struct ReadOutcome {
    pub state: SourceState,
    pub context: Option<RepoContext>,
    pub message: Option<String>,
    pub history: Vec<super::history::HistoryRow>,
    /// History-specific failure while the context itself is available.
    pub history_error: Option<String>,
    /// The typed History source state.
    pub history_state: SourceState,
    /// Captured sessions for the Sessions surface.
    pub sessions: Vec<super::sessions::SessionRow>,
    /// Sessions-specific failure while the context itself is available.
    pub sessions_error: Option<String>,
    /// The typed Sessions source state (absent, available, corrupt, …).
    pub sessions_state: SourceState,
    /// Operation snapshot for the Operations surface.
    pub operations: super::operations::OperationsRead,
    /// Operations-specific failure while the context itself is available.
    pub operations_error: Option<String>,
    /// Memory projection for the Memory surface.
    pub memory: super::memory::MemoryRead,
    /// Memory-specific failure while the context itself is available.
    pub memory_error: Option<String>,
    /// Run records for Reviews/Investigate.
    pub runs: super::runs::RunsRead,
    /// Runs-specific failure while the context itself is available.
    pub runs_error: Option<String>,
}

impl ReadOutcome {
    /// Build an outcome without history (tests and non-History readers).
    pub fn new(state: SourceState, context: Option<RepoContext>, message: Option<String>) -> Self {
        let operations_state = state.clone();
        let sessions_state = state.clone();
        let history_state = state.clone();
        Self {
            state,
            context,
            message,
            history: Vec::new(),
            history_error: None,
            history_state,
            sessions: Vec::new(),
            sessions_error: None,
            sessions_state,
            operations: super::operations::OperationsRead {
                state: operations_state.clone(),
                rows: Vec::new(),
                truncated: false,
            },
            operations_error: None,
            memory: super::memory::MemoryRead {
                state: operations_state.clone(),
                rows: Vec::new(),
            },
            memory_error: None,
            runs: super::runs::RunsRead {
                state: operations_state.clone(),
                rows: Vec::new(),
                truncated: false,
            },
            runs_error: None,
        }
    }
}
/// A boxed read future; readers are async so the worker can drive them on its
/// own runtime instead of starting a nested runtime.
pub type ReadFuture = Pin<Box<dyn Future<Output = Result<ReadOutcome, DataError>> + Send>>;
/// Reader signature used by the worker (and injected by tests).
pub type Reader = dyn Fn(Option<RequestScope>) -> ReadFuture + Send + Sync;

/// One registered worker handle, keyed by handle id.
type WorkerEntry = (u64, JoinHandle<()>);
/// Process-lifetime owner of workers that did not finish inside the budget.
static WORKER_HANDLES: OnceLock<Mutex<Vec<WorkerEntry>>> = OnceLock::new();
static NEXT_WORKER_ID: AtomicU64 = AtomicU64::new(1);

fn registry() -> &'static Mutex<Vec<WorkerEntry>> {
    WORKER_HANDLES.get_or_init(|| Mutex::new(Vec::new()))
}

struct Shared {
    queue: VecDeque<u64>,
    latest: Option<Snapshot>,
    delivered: Option<u64>,
    seq: u64,
    detail_request: Option<(u64, String)>,
    detail_seq: u64,
    latest_detail: Option<(u64, super::session_detail::SessionDetail)>,
    delivered_detail: Option<u64>,
    cancelled: bool,
    done: bool,
    stalled: bool,
    probe: Option<super::context::Availability>,
    probe_taken: bool,
}

/// Handle to the window's data worker.
#[derive(Clone)]
pub struct DataHandle {
    inner: Arc<(Mutex<Shared>, Condvar)>,
    notify: tokio::sync::watch::Sender<u64>,
    reads: Arc<AtomicU64>,
    worker_id: u64,
    worker_thread: Arc<Mutex<Option<thread::ThreadId>>>,
}

impl DataHandle {
    /// Start a worker that reads repository context from the current directory.
    pub fn spawn() -> Self {
        Self::spawn_with(|scope| {
            Box::pin(async move {
                match scope {
                    None => Ok(ReadOutcome::new(
                        SourceState::Absent,
                        None,
                        Some("no repository".to_string()),
                    )),
                    Some(scope) => match repo::read_context(&scope).await {
                        Ok(context) => {
                            // Sessions are read independently of History so one
                            // surface's failure never hides the other.
                            let sessions_outcome = super::sessions::read_sessions(&scope).await;
                            let (sessions_read, sessions_error) = match sessions_outcome {
                                Ok(read) => (read, None),
                                Err(error) => (
                                    super::sessions::SessionsRead {
                                        state: error.state,
                                        rows: Vec::new(),
                                    },
                                    Some(error.message),
                                ),
                            };
                            let sessions = sessions_read.rows;
                            let sessions_state = sessions_read.state;
                            // Operations are read independently too.
                            let operations_outcome =
                                super::operations::read_operations(&scope).await;
                            let (operations, operations_error) = match operations_outcome {
                                Ok(read) => (read, None),
                                Err(error) => (
                                    super::operations::OperationsRead {
                                        state: error.state,
                                        rows: Vec::new(),
                                        truncated: false,
                                    },
                                    Some(error.message),
                                ),
                            };
                            let memory_outcome = super::memory::read_memory(&scope).await;
                            let (memory, memory_error) = match memory_outcome {
                                Ok(read) => (read, None),
                                Err(error) => (
                                    super::memory::MemoryRead {
                                        state: error.state,
                                        rows: Vec::new(),
                                    },
                                    Some(error.message),
                                ),
                            };
                            let runs_outcome = super::runs::read_runs(&scope).await;
                            let (runs, runs_error) = match runs_outcome {
                                Ok(read) => (read, None),
                                Err(error) => (
                                    super::runs::RunsRead {
                                        state: error.state,
                                        rows: Vec::new(),
                                        truncated: false,
                                    },
                                    Some(error.message),
                                ),
                            };
                            let head_oid = context.head_oid.clone();
                            let history = match super::history::read_history(&scope, head_oid).await
                            {
                                Ok(history) => history,
                                Err(error) => {
                                    // The context read succeeded; keep it
                                    // available and report only the history
                                    // failure.
                                    return Ok(ReadOutcome {
                                        state: SourceState::Available,
                                        context: Some(context),
                                        message: None,
                                        history: Vec::new(),
                                        history_error: Some(error.message),
                                        history_state: error.state.clone(),
                                        sessions,
                                        sessions_error,
                                        sessions_state,
                                        operations,
                                        operations_error,
                                        memory,
                                        memory_error,
                                        runs,
                                        runs_error,
                                    });
                                }
                            };
                            Ok(ReadOutcome {
                                state: SourceState::Available,
                                context: Some(context),
                                message: None,
                                history,
                                history_error: None,
                                history_state: SourceState::Available,
                                sessions,
                                sessions_error,
                                sessions_state,
                                operations,
                                operations_error,
                                memory,
                                memory_error,
                                runs,
                                runs_error,
                            })
                        }
                        Err(error) => Err(error),
                    },
                }
            })
        })
    }

    /// Start a worker with an injected reader (tests and future surfaces).
    pub fn spawn_with<F>(reader: F) -> Self
    where
        F: Fn(Option<RequestScope>) -> ReadFuture + Send + Sync + 'static,
    {
        let inner = Arc::new((
            Mutex::new(Shared {
                queue: VecDeque::new(),
                latest: None,
                delivered: None,
                seq: 0,
                detail_request: None,
                detail_seq: 0,
                latest_detail: None,
                delivered_detail: None,
                cancelled: false,
                done: false,
                stalled: false,
                probe: None,
                probe_taken: false,
            }),
            Condvar::new(),
        ));
        let (notify, _) = tokio::sync::watch::channel(0u64);
        let worker_notify = notify.clone();
        let reads = Arc::new(AtomicU64::new(0));
        let worker_thread: Arc<Mutex<Option<thread::ThreadId>>> = Arc::new(Mutex::new(None));
        let worker_thread_slot = Arc::clone(&worker_thread);
        let worker_id = NEXT_WORKER_ID.fetch_add(1, Ordering::SeqCst);
        let worker_inner = Arc::clone(&inner);
        let worker_reads = Arc::clone(&reads);
        let reader: Arc<Reader> = Arc::new(reader);
        match thread::Builder::new()
            .name("libra-ui-data".to_string())
            .spawn(move || {
                if let Ok(mut slot) = worker_thread_slot.lock() {
                    *slot = Some(thread::current().id());
                }
                worker_loop(worker_inner, worker_notify, worker_reads, reader);
            }) {
            Ok(handle) => {
                if let Ok(mut slot) = registry().lock() {
                    slot.push((worker_id, handle));
                }
            }
            Err(error) => {
                let (lock, cv) = &*inner;
                let mut shared = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                shared.latest = Some(Snapshot {
                    seq: 0,
                    state: SourceState::Worker,
                    context: None,
                    message: Some(format!("the data worker could not start: {error}")),
                    history: Vec::new(),
                    history_error: None,
                    history_state: SourceState::Worker,
                    sessions: Vec::new(),
                    sessions_error: None,
                    sessions_state: SourceState::Worker,
                    operations: super::operations::OperationsRead {
                        state: SourceState::Worker,
                        rows: Vec::new(),
                        truncated: false,
                    },
                    operations_error: None,
                    memory: super::memory::MemoryRead {
                        state: SourceState::Worker,
                        rows: Vec::new(),
                    },
                    memory_error: None,
                    runs: super::runs::RunsRead {
                        state: SourceState::Worker,
                        rows: Vec::new(),
                        truncated: false,
                    },
                    runs_error: None,
                });
                shared.done = true;
                cv.notify_all();
                notify.send_modify(|revision| *revision = revision.wrapping_add(1));
            }
        }
        Self {
            inner,
            notify,
            reads,
            worker_id,
            worker_thread,
        }
    }

    /// Test seam: a handle whose worker failed at startup (sequence zero).
    pub fn spawn_with_startup_failure(message: String) -> Self {
        let inner = Arc::new((
            Mutex::new(Shared {
                queue: VecDeque::new(),
                latest: None,
                delivered: None,
                seq: 0,
                detail_request: None,
                detail_seq: 0,
                latest_detail: None,
                delivered_detail: None,
                cancelled: false,
                done: false,
                stalled: false,
                probe: None,
                probe_taken: false,
            }),
            Condvar::new(),
        ));
        let (notify, _) = tokio::sync::watch::channel(0u64);
        finish_with_error(&inner, &notify, message);
        Self {
            inner,
            notify,
            reads: Arc::new(AtomicU64::new(0)),
            worker_id: 0,
            worker_thread: Arc::new(Mutex::new(None)),
        }
    }

    /// Subscribe to worker publication updates (probes, snapshots, errors)
    /// without polling on a timer.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.notify.subscribe()
    }

    /// Queue a read request; returns the sequence number it will answer.
    pub fn request(&self) -> u64 {
        let (lock, cv) = &*self.inner;
        let mut shared = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        shared.seq += 1;
        let seq = shared.seq;
        while shared.queue.len() >= QUEUE_CAP {
            shared.queue.pop_front();
        }
        shared.queue.push_back(seq);
        cv.notify_one();
        seq
    }

    /// Request an on-demand read-only detail snapshot for one session.
    /// Supersedes any older pending detail request so rapid list navigation
    /// never builds a backlog.
    pub fn request_session_detail(&self, session_id: String) -> u64 {
        let (lock, cv) = &*self.inner;
        let mut shared = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        shared.detail_seq += 1;
        let seq = shared.detail_seq;
        shared.detail_request = Some((seq, session_id));
        cv.notify_one();
        seq
    }

    /// Take the newest on-demand session detail that has not been delivered yet.
    pub fn take_session_detail(&self) -> Option<super::session_detail::SessionDetail> {
        let (lock, _) = &*self.inner;
        let mut shared = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (seq, _) = shared.latest_detail.as_ref()?;
        if shared.delivered_detail == Some(*seq) {
            return None;
        }
        shared.delivered_detail = Some(*seq);
        shared
            .latest_detail
            .as_ref()
            .map(|(_, detail)| detail.clone())
    }

    /// Take the newest snapshot that has not been delivered yet.
    pub fn take_snapshot(&self) -> Option<Snapshot> {
        let (lock, _) = &*self.inner;
        let mut shared = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // Check the sequence BEFORE cloning the (potentially large) snapshot.
        let seq = shared.latest.as_ref()?.seq;
        if shared.delivered == Some(seq) {
            return None;
        }
        shared.delivered = Some(seq);
        shared.latest.clone()
    }

    /// Take the bounded availability probe (published without a snapshot).
    pub fn take_probe(&self) -> Option<super::context::Availability> {
        let (lock, _) = &*self.inner;
        let mut shared = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if shared.probe_taken {
            return None;
        }
        shared.probe_taken = true;
        shared.probe.clone()
    }

    /// Number of requests waiting in the bounded queue (test seam).
    pub fn pending_requests(&self) -> usize {
        let (lock, _) = &*self.inner;
        lock.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .queue
            .len()
    }

    /// Number of reads performed by the worker (never by the caller).
    pub fn worker_reads(&self) -> u64 {
        self.reads.load(Ordering::SeqCst)
    }

    /// Thread id of the worker (test seam: proves reads run off the caller).
    pub fn worker_thread_id(&self) -> Option<thread::ThreadId> {
        self.worker_thread.lock().ok().and_then(|slot| *slot)
    }

    /// Whether the worker was recorded as stalled during shutdown.
    pub fn stalled(&self) -> bool {
        let (lock, _) = &*self.inner;
        lock.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .stalled
    }

    /// Stop the worker within [`CLOSE_BUDGET`].
    ///
    /// Returns `true` when the thread joined inside the budget. Otherwise the
    /// handle stays in the process-lifetime registry (never detached) and the
    /// stalled flag is recorded.
    pub fn shutdown(&self) -> bool {
        let (lock, cv) = &*self.inner;
        {
            let mut shared = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            shared.cancelled = true;
            cv.notify_all();
        }
        let mut shared = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let deadline = std::time::Instant::now() + CLOSE_BUDGET;
        loop {
            if shared.done {
                break;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                shared.stalled = true;
                return false;
            }
            let (next, _) = cv
                .wait_timeout(shared, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            shared = next;
        }
        drop(shared);
        // Remove the handle before joining: a slow runtime teardown must not
        // hold the registry lock for other workers.
        let handle = {
            let mut slot = registry()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.iter()
                .position(|(id, _)| *id == self.worker_id)
                .map(|position| slot.remove(position).1)
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        true
    }
}

fn worker_loop(
    inner: Arc<(Mutex<Shared>, Condvar)>,
    notify: tokio::sync::watch::Sender<u64>,
    reads: Arc<AtomicU64>,
    reader: Arc<Reader>,
) {
    let workdir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let scope = repo::resolve_scope(workdir);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let runtime = match runtime {
        Ok(runtime) => runtime,
        Err(error) => {
            finish_with_error(
                &inner,
                &notify,
                format!("the data runtime could not start: {error}"),
            );
            return;
        }
    };
    {
        let _guard = runtime.enter();
        enum WorkItem {
            Stop,
            Snapshot(u64),
            SessionDetail(u64, String),
        }
        loop {
            let work = {
                let (lock, cv) = &*inner;
                let mut shared = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                loop {
                    if shared.cancelled {
                        break WorkItem::Stop;
                    }
                    if let Some(seq) = shared.queue.pop_front() {
                        break WorkItem::Snapshot(seq);
                    }
                    if let Some((dseq, sid)) = shared.detail_request.take() {
                        break WorkItem::SessionDetail(dseq, sid);
                    }
                    shared = cv
                        .wait(shared)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            };
            let seq = match work {
                WorkItem::Stop => break,
                WorkItem::SessionDetail(dseq, session_id) => {
                    let scope_value = match &scope {
                        Ok(scope) => scope.clone(),
                        Err(_) => None,
                    };
                    let detail = match &scope_value {
                        Some(req_scope) => {
                            let req_scope_cloned = req_scope.clone();
                            let sid = session_id.clone();
                            runtime.block_on(with_request_scope(
                                Some(req_scope_cloned.clone()),
                                async move {
                                    super::session_detail::read_session_detail(
                                        &req_scope_cloned,
                                        &sid,
                                    )
                                    .await
                                },
                            ))
                        }
                        None => super::session_detail::SessionDetail {
                            session_id: session_id.clone(),
                            provider_session_id: super::session_detail::short_session_id(
                                &session_id,
                            ),
                            agent_kind: String::new(),
                            state: String::new(),
                            scope_state: String::new(),
                            parent_commit: None,
                            working_dir_label: String::new(),
                            started_at: 0,
                            last_event_at: 0,
                            stopped_at: None,
                            receipt_count: 0,
                            finalizer_status: None,
                            model: None,
                            derived_title: None,
                            summary_excerpt: None,
                            usage_input: None,
                            usage_output: None,
                            usage_cached: None,
                            usage_reasoning: None,
                            tool_call_count: 0,
                            checkpoints: Vec::new(),
                            lifecycle_events: Vec::new(),
                            diagnostics: Vec::new(),
                            files: Vec::new(),
                            turns: Vec::new(),
                            transcript_source: "none".to_string(),
                            transcript_truncated: false,
                            error: Some("no repository scope available".to_string()),
                        },
                    };
                    let published = {
                        let (lock, _) = &*inner;
                        let mut shared =
                            lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        if dseq == shared.detail_seq {
                            shared.latest_detail = Some((dseq, detail));
                            true
                        } else {
                            false
                        }
                    };
                    if published {
                        notify.send_modify(|revision| *revision = revision.wrapping_add(1));
                    }
                    continue;
                }
                WorkItem::Snapshot(seq) => seq,
            };
            reads.fetch_add(1, Ordering::SeqCst);
            let scope_value = match &scope {
                Ok(scope) => scope.clone(),
                Err(_) => None,
            };
            // Publish the bounded availability probe WITHOUT consuming a
            // snapshot sequence, so `request()`/supersession stays intact.
            let probe = match &scope {
                Ok(_) => runtime.block_on(super::context::probe_availability(scope_value.as_ref())),
                Err(_) => super::context::unresolved_availability(),
            };
            {
                let (lock, cv) = &*inner;
                let mut shared = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                shared.probe = Some(probe);
                shared.probe_taken = false;
                cv.notify_all();
            }
            notify.send_modify(|revision| *revision = revision.wrapping_add(1));
            let outcome = match &scope {
                Err(error) => Err(error.clone()),
                Ok(scope) => runtime.block_on(with_request_scope(scope_value, async {
                    reader(scope.clone()).await
                })),
            };
            let snapshot = match outcome {
                Ok(outcome) => Snapshot {
                    seq,
                    state: outcome.state,
                    context: outcome.context,
                    message: outcome.message,
                    history: outcome.history,
                    history_error: outcome.history_error,
                    history_state: outcome.history_state,
                    sessions: outcome.sessions,
                    sessions_error: outcome.sessions_error,
                    sessions_state: outcome.sessions_state,
                    operations: outcome.operations,
                    operations_error: outcome.operations_error,
                    memory: outcome.memory,
                    memory_error: outcome.memory_error,
                    runs: outcome.runs,
                    runs_error: outcome.runs_error,
                },
                Err(error) => Snapshot {
                    seq,
                    state: error.state.clone(),
                    context: None,
                    message: Some(error.message),
                    history: Vec::new(),
                    history_error: None,
                    history_state: error.state.clone(),
                    sessions: Vec::new(),
                    sessions_error: None,
                    sessions_state: SourceState::Unchecked,
                    operations: super::operations::OperationsRead {
                        state: error.state.clone(),
                        rows: Vec::new(),
                        truncated: false,
                    },
                    operations_error: None,
                    memory: super::memory::MemoryRead {
                        state: error.state.clone(),
                        rows: Vec::new(),
                    },
                    memory_error: None,
                    runs: super::runs::RunsRead {
                        state: SourceState::Unchecked,
                        rows: Vec::new(),
                        truncated: false,
                    },
                    runs_error: None,
                },
            };
            let published = {
                let (lock, _) = &*inner;
                let mut shared = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                // Publish only when this response still answers the newest request;
                // obsolete in-flight responses are dropped (supersession).
                if seq == shared.seq {
                    // Keep the probe available for late polls (a fast failure can
                    // finish before the window's next tick).
                    shared.probe_taken = false;
                    shared.latest = Some(snapshot);
                    true
                } else {
                    false
                }
            };
            if published {
                notify.send_modify(|revision| *revision = revision.wrapping_add(1));
            }
        }
    }
    // Include runtime teardown before signalling completion so the close
    // budget covers it.
    drop(runtime);
    mark_done(&inner, &notify);
}

fn mark_done(inner: &Arc<(Mutex<Shared>, Condvar)>, notify: &tokio::sync::watch::Sender<u64>) {
    let (lock, cv) = &**inner;
    let mut shared = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    shared.done = true;
    cv.notify_all();
    notify.send_modify(|revision| *revision = revision.wrapping_add(1));
}

fn finish_with_error(
    inner: &Arc<(Mutex<Shared>, Condvar)>,
    notify: &tokio::sync::watch::Sender<u64>,
    message: String,
) {
    let (lock, cv) = &**inner;
    let mut shared = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    shared.latest = Some(Snapshot {
        seq: 0,
        state: SourceState::Worker,
        context: None,
        message: Some(message),
        history: Vec::new(),
        history_error: None,
        history_state: SourceState::Worker,
        sessions: Vec::new(),
        sessions_error: None,
        sessions_state: SourceState::Worker,
        operations: super::operations::OperationsRead {
            state: SourceState::Worker,
            rows: Vec::new(),
            truncated: false,
        },
        operations_error: None,
        memory: super::memory::MemoryRead {
            state: SourceState::Worker,
            rows: Vec::new(),
        },
        memory_error: None,
        runs: super::runs::RunsRead {
            state: SourceState::Worker,
            rows: Vec::new(),
            truncated: false,
        },
        runs_error: None,
    });
    shared.done = true;
    cv.notify_all();
    notify.send_modify(|revision| *revision = revision.wrapping_add(1));
}
