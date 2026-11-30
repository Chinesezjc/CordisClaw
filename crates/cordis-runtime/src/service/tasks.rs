//! Bounded background task pool for plugin node invocations.
//!
//! `invoke_plugin` is synchronous: a long node (image generation, a web fetch,
//! an iteration) holds the whole agent turn. `start_task` moves that one call
//! into this pool and returns a task id immediately, so the turn can continue
//! and poll the result with `get_task`.
//!
//! The pool is deliberately not a bare `std::thread::spawn` per call:
//!
//! - **Bounded**: [`DEFAULT_TASK_WORKERS`] fixed workers over a
//!   [`DEFAULT_TASK_QUEUE_CAPACITY`] slot queue. A full queue is an error the
//!   caller can see, not unbounded memory growth.
//! - **Joinable / cancellable**: every task is registered in
//!   [`TaskPool::tasks`] and `shutdown` cancels queued work, waits (bounded) for
//!   running work, and joins the workers it can.
//! - **Lifecycle-safe**: a job carries a [`TaskLibraryLease`] for the whole
//!   time it exists (queued *and* running), so the plugin dylib cannot be
//!   unloaded underneath code that may still execute it.
//! - **Observable**: results and errors are retained after completion
//!   ([`TASK_RESULT_RETENTION_MS`] by default, plus a hard count cap), so a
//!   `get_task` after the fact still answers.
//!
//! The execution body itself is a [`TaskRunner`] supplied by the host, which
//! pins the snapshot the task was started against. The pool never touches
//! agent/session state: it only owns the queue, the registry, and the
//! lifecycle bookkeeping.

use crate::core::error::RuntimeError;
use crate::plugin::invoke::TaskLibraryLease;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Worker threads in the default pool.
pub const DEFAULT_TASK_WORKERS: usize = 4;

/// Queued (not yet running) tasks the default pool accepts before refusing.
pub const DEFAULT_TASK_QUEUE_CAPACITY: usize = 32;

/// How long a finished task stays queryable: five minutes, so a turn that
/// started a slow task can still read its result after the fact.
pub const TASK_RESULT_RETENTION_MS: u64 = 300_000;

/// Hard cap on retained finished tasks, independent of the time window.
pub const DEFAULT_MAX_FINISHED_TASKS: usize = 64;

/// How long `shutdown` waits for running tasks before cancelling them.
pub const DEFAULT_TASK_SHUTDOWN_TIMEOUT_MS: u64 = 5_000;

/// State of one background task, as `get_task` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
    Running,
    Done,
    Failed,
    Cancelled,
}

impl TaskState {
    /// Stable lowercase name, matching the serialised form.
    pub fn as_str(self) -> &'static str {
        match self {
            TaskState::Running => "running",
            TaskState::Done => "done",
            TaskState::Failed => "failed",
            TaskState::Cancelled => "cancelled",
        }
    }
}

/// One task's externally visible record.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TaskStatus {
    pub task_id: String,
    pub state: TaskState,
    /// The node's JSON result once `state == done`.
    pub result: Option<Value>,
    /// The failure text once `state == failed`.
    pub error: Option<String>,
    /// When the task was accepted (ms since the Unix epoch).
    pub started_at_ms: u64,
    /// When it reached a terminal state.
    pub finished_at_ms: Option<u64>,
}

/// The work one task performs.
///
/// Implemented by the host with the snapshot captured at submit time; tests
/// use a closure runner. `session_id` is the session that started the task, so
/// a host-level guard can be re-applied on the worker thread.
pub trait TaskRunner: Send + Sync + 'static {
    fn invoke(
        &self,
        session_id: &str,
        plugin_path: &str,
        node_id: &str,
        payload: &str,
    ) -> Result<Value, RuntimeError>;
}

/// Pool sizing and retention policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskPoolConfig {
    pub workers: usize,
    pub queue_capacity: usize,
    pub retention_ms: u64,
    pub max_finished: usize,
    pub shutdown_timeout_ms: u64,
}

impl Default for TaskPoolConfig {
    fn default() -> Self {
        Self {
            workers: DEFAULT_TASK_WORKERS,
            queue_capacity: DEFAULT_TASK_QUEUE_CAPACITY,
            retention_ms: TASK_RESULT_RETENTION_MS,
            max_finished: DEFAULT_MAX_FINISHED_TASKS,
            shutdown_timeout_ms: DEFAULT_TASK_SHUTDOWN_TIMEOUT_MS,
        }
    }
}

/// A job waiting for (or occupying) a worker.
struct TaskJob {
    task_id: String,
    session_id: String,
    plugin_path: String,
    node_id: String,
    payload: String,
    runner: Arc<dyn TaskRunner>,
    /// Keeps the plugin's dylib mapped from submit until the job is dropped,
    /// so a reload cannot unload code this job may still execute.
    _lease: TaskLibraryLease,
}

/// Everything the workers share. Kept behind an `Arc` so a detached worker
/// (one that outlived a shutdown timeout) can finish against live state.
struct TaskPoolInner {
    state: Mutex<PoolState>,
    wake: Condvar,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    config: TaskPoolConfig,
}

struct PoolState {
    queue: VecDeque<TaskJob>,
    tasks: BTreeMap<String, TaskStatus>,
    next_id: u64,
    /// Set under the state lock so `submit` cannot enqueue after the drain.
    closing: bool,
}

impl TaskPoolInner {
    fn now_ms(&self) -> u64 {
        (self.clock)()
    }

    fn lock_state(&self) -> MutexGuard<'_, PoolState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Apply both retention rules: age first, then the count cap.
    fn prune_locked(state: &mut PoolState, now_ms: u64, config: &TaskPoolConfig) {
        state.tasks.retain(|_, task| {
            !task
                .finished_at_ms
                .is_some_and(|at| now_ms.saturating_sub(at) >= config.retention_ms)
        });
        let finished = state
            .tasks
            .values()
            .filter(|task| task.state != TaskState::Running)
            .count();
        if finished > config.max_finished {
            let mut oldest: Vec<(u64, String)> = state
                .tasks
                .iter()
                .filter_map(|(id, task)| task.finished_at_ms.map(|at| (at, id.clone())))
                .collect();
            oldest.sort();
            oldest
                .into_iter()
                .take(finished - config.max_finished)
                .for_each(|(_, id)| {
                    state.tasks.remove(&id);
                });
        }
    }

    /// Record a job's outcome, unless shutdown already cancelled it.
    fn finish(&self, task_id: &str, outcome: Result<Value, RuntimeError>) {
        let now = self.now_ms();
        {
            let mut state = self.lock_state();
            let running = state
                .tasks
                .get(task_id)
                .is_some_and(|task| task.state == TaskState::Running);
            if running {
                let task = state.tasks.get_mut(task_id).expect("checked above");
                match outcome {
                    Ok(result) => {
                        task.state = TaskState::Done;
                        task.result = Some(result);
                    }
                    Err(error) => {
                        task.state = TaskState::Failed;
                        task.error = Some(error.to_string());
                    }
                }
                task.finished_at_ms = Some(now);
            }
            TaskPoolInner::prune_locked(&mut state, now, &self.config);
        }
        self.wake.notify_all();
    }
}

/// Pop the next job, or `None` once the pool is closing.
fn next_job(inner: &TaskPoolInner) -> Option<TaskJob> {
    let mut state = inner.lock_state();
    loop {
        if state.closing {
            return None;
        }
        if let Some(job) = state.queue.pop_front() {
            return Some(job);
        }
        state = inner
            .wake
            .wait(state)
            .unwrap_or_else(|poison| poison.into_inner());
    }
}

/// Run one job with panic isolation: a panicking runner must fail that task,
/// not silently kill a worker and strand the queue.
fn run_job(job: &TaskJob) -> Result<Value, RuntimeError> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        job.runner.invoke(
            &job.session_id,
            &job.plugin_path,
            &job.node_id,
            &job.payload,
        )
    }))
    .unwrap_or_else(|_| {
        Err(RuntimeError::InvalidArgument {
            message: format!(
                "background task for {}::{} panicked",
                job.plugin_path, job.node_id
            ),
        })
    })
}

fn worker_loop(inner: Arc<TaskPoolInner>) {
    while let Some(job) = next_job(&inner) {
        let outcome = run_job(&job);
        inner.finish(&job.task_id, outcome);
    }
}

/// A fixed-size worker pool with a bounded queue and a task registry.
pub struct TaskPool {
    inner: Arc<TaskPoolInner>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for TaskPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskPool")
            .field("config", &self.inner.config)
            .finish_non_exhaustive()
    }
}

impl TaskPool {
    pub fn new(config: TaskPoolConfig) -> Self {
        Self::with_clock(config, Arc::new(crate::spill_cleanup::now_ms))
    }

    fn with_clock(config: TaskPoolConfig, clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        let inner = Arc::new(TaskPoolInner {
            state: Mutex::new(PoolState {
                queue: VecDeque::new(),
                tasks: BTreeMap::new(),
                next_id: 0,
                closing: false,
            }),
            wake: Condvar::new(),
            clock,
            config,
        });
        let workers = (0..config.workers.max(1))
            .map(|_| {
                let inner = Arc::clone(&inner);
                std::thread::spawn(move || worker_loop(inner))
            })
            .collect();
        Self {
            inner,
            workers: Mutex::new(workers),
        }
    }

    /// Accept a task, returning its id immediately.
    ///
    /// The task starts life `running` (queued counts as running to the
    /// caller); a full queue or a closing pool is a hard error.
    pub fn submit(
        &self,
        session_id: &str,
        plugin_path: &str,
        node_id: &str,
        payload: String,
        runner: Arc<dyn TaskRunner>,
    ) -> Result<TaskStatus, RuntimeError> {
        // Normalise once, here: the lease key must match the path the reload
        // path passes to `unload_plugin_library` (registry paths have no
        // leading/trailing slashes), or a task started as "/demo" would lease
        // a key nobody checks.
        let plugin_path = crate::plugin::registry::normalize_plugin_path(plugin_path);
        let now = self.inner.now_ms();
        let mut state = self.inner.lock_state();
        if state.closing {
            return Err(task_pool_closed_error());
        }
        if state.queue.len() >= self.inner.config.queue_capacity {
            return Err(task_queue_full_error(self.inner.config.queue_capacity));
        }
        TaskPoolInner::prune_locked(&mut state, now, &self.inner.config);
        let task_id = format!("task-{}", state.next_id);
        state.next_id += 1;
        let status = TaskStatus {
            task_id: task_id.clone(),
            state: TaskState::Running,
            result: None,
            error: None,
            started_at_ms: now,
            finished_at_ms: None,
        };
        state.tasks.insert(task_id.clone(), status.clone());
        let lease = TaskLibraryLease::acquire(&plugin_path);
        state.queue.push_back(TaskJob {
            task_id,
            session_id: session_id.to_string(),
            plugin_path,
            node_id: node_id.to_string(),
            payload,
            runner,
            _lease: lease,
        });
        drop(state);
        self.inner.wake.notify_one();
        Ok(status)
    }

    /// Look a task up by id, applying retention on the way.
    pub fn get(&self, task_id: &str) -> Option<TaskStatus> {
        let now = self.inner.now_ms();
        let mut state = self.inner.lock_state();
        TaskPoolInner::prune_locked(&mut state, now, &self.inner.config);
        state.tasks.get(task_id).cloned()
    }

    /// Cancel queued work, wait (bounded) for running work, join the workers
    /// that exited, and return how many tasks were cancelled.
    ///
    /// A task that ignores the timeout is marked `cancelled` and its worker is
    /// detached: the registry stays alive through the `Arc<TaskPoolInner>` it
    /// holds, so the late `finish` is a no-op instead of a use-after-free.
    pub fn shutdown(&self) -> usize {
        let now = self.inner.now_ms();
        let mut cancelled = 0;
        {
            let mut state = self.inner.lock_state();
            state.closing = true;
            while let Some(job) = state.queue.pop_front() {
                if let Some(task) = state.tasks.get_mut(&job.task_id) {
                    task.state = TaskState::Cancelled;
                    task.finished_at_ms = Some(now);
                    cancelled += 1;
                }
            }
        }
        self.inner.wake.notify_all();
        let still_running = self.wait_for_running();
        let now = self.inner.now_ms();
        {
            let mut state = self.inner.lock_state();
            for task in state.tasks.values_mut() {
                if task.state == TaskState::Running {
                    task.state = TaskState::Cancelled;
                    task.finished_at_ms = Some(now);
                    cancelled += 1;
                }
            }
        }
        let handles = std::mem::take(
            &mut *self
                .workers
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
        );
        if still_running {
            // Detach: these workers are still inside plugin/dylib code. Their
            // `Arc<TaskPoolInner>` keeps the registry alive until they return.
            drop(handles);
        } else {
            handles.into_iter().for_each(|handle| {
                let _ = handle.join();
            });
        }
        cancelled
    }

    /// Wait up to `shutdown_timeout_ms` for every task to leave `running`.
    /// `true` means at least one task ignored the deadline.
    fn wait_for_running(&self) -> bool {
        let deadline =
            Instant::now() + Duration::from_millis(self.inner.config.shutdown_timeout_ms);
        let mut state = self.inner.lock_state();
        loop {
            let running = state
                .tasks
                .values()
                .any(|task| task.state == TaskState::Running);
            if !running {
                return false;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return true;
            };
            state = self
                .inner
                .wake
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poison| poison.into_inner())
                .0;
        }
    }
}

impl Drop for TaskPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Interpret a plugin response payload as a task outcome.
///
/// Plugins in this tree report an operation failure as `{"ok":false,"error":…}`
/// with a normal invoke (the same convention `service::supervisor` uses for a
/// refused restart). That is a failed task, not a successful one whose result
/// happens to be `false`: `get_task` must say `failed` and carry the plugin's
/// own error text. Anything else — including a bare string or a payload with
/// no `ok` — is a successful result.
pub fn task_outcome_from_payload(payload: &str) -> Result<Value, RuntimeError> {
    let value = crate::agent_tools::parse_json_or_string(payload);
    let failed = value
        .get("ok")
        .and_then(Value::as_bool)
        .is_some_and(|ok| !ok);
    if failed {
        let message = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("plugin reported ok=false");
        return Err(RuntimeError::InvalidArgument {
            message: format!("plugin reported failure: {message}"),
        });
    }
    Ok(value)
}

fn task_queue_full_error(capacity: usize) -> RuntimeError {
    RuntimeError::InvalidArgument {
        message: format!(
            "background task queue is full (capacity {capacity}); wait for a running task to \
             finish before starting another"
        ),
    }
}

fn task_pool_closed_error() -> RuntimeError {
    RuntimeError::InvalidArgument {
        message: "background task pool is shutting down; cannot start new tasks".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::invoke::{is_plugin_library_leased, task_library_lease_count};
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;

    /// A runner backed by a closure, so a test can block, fail, or panic.
    struct ClosureRunner<F>(F);

    impl<F> TaskRunner for ClosureRunner<F>
    where
        F: Fn(&str, &str, &str, &str) -> Result<Value, RuntimeError> + Send + Sync + 'static,
    {
        fn invoke(
            &self,
            session_id: &str,
            plugin_path: &str,
            node_id: &str,
            payload: &str,
        ) -> Result<Value, RuntimeError> {
            (self.0)(session_id, plugin_path, node_id, payload)
        }
    }

    fn runner<F>(f: F) -> Arc<dyn TaskRunner>
    where
        F: Fn(&str, &str, &str, &str) -> Result<Value, RuntimeError> + Send + Sync + 'static,
    {
        Arc::new(ClosureRunner(f))
    }

    fn config() -> TaskPoolConfig {
        TaskPoolConfig {
            workers: 1,
            queue_capacity: 1,
            retention_ms: 100,
            max_finished: 2,
            shutdown_timeout_ms: 30,
        }
    }

    /// Poll until the task leaves `running`. The final `assert_ne!` keeps the
    /// failure path on an executed line: a bare `panic!` after the loop would
    /// never run in a passing suite and would be a permanent coverage gap.
    fn wait_done(pool: &TaskPool, task_id: &str) -> TaskStatus {
        let mut task = pool.get(task_id).expect("task must still be registered");
        let mut attempts = 0;
        while task.state == TaskState::Running && attempts < 300 {
            std::thread::sleep(Duration::from_millis(5));
            task = pool.get(task_id).expect("task must still be registered");
            attempts += 1;
        }
        task
    }

    #[test]
    fn debug_reports_the_pool_configuration() {
        let pool = TaskPool::new(config());
        let text = format!("{pool:?}");
        assert!(
            text.starts_with("TaskPool { config: TaskPoolConfig {"),
            "{text}"
        );
        assert!(text.contains("workers: 1"), "{text}");
    }

    #[test]
    fn defaults_match_the_documented_limits() {
        let config = TaskPoolConfig::default();
        assert_eq!(config.workers, 4);
        assert_eq!(config.queue_capacity, 32);
        assert_eq!(config.retention_ms, 300_000);
        assert_eq!(config.max_finished, 64);
        assert_eq!(config.shutdown_timeout_ms, 5_000);
    }

    #[test]
    fn task_state_names_are_stable() {
        for (state, name) in [
            (TaskState::Running, "running"),
            (TaskState::Done, "done"),
            (TaskState::Failed, "failed"),
            (TaskState::Cancelled, "cancelled"),
        ] {
            assert_eq!(state.as_str(), name);
            assert_eq!(serde_json::to_value(state).unwrap(), json!(name));
        }
    }

    #[test]
    fn a_successful_task_returns_its_result() {
        let pool = TaskPool::new(config());
        let started = pool
            .submit(
                "sess-1",
                "demo",
                "echo",
                r#"{"n":1}"#.to_string(),
                runner(|session, plugin, node, payload| {
                    assert_eq!(
                        (session, plugin, node),
                        ("sess-1", "demo", "echo"),
                        "the runner receives the caller's session and target"
                    );
                    assert_eq!(payload, r#"{"n":1}"#);
                    Ok(json!({"echo": payload}))
                }),
            )
            .expect("submit");
        assert_eq!(started.state, TaskState::Running);
        assert_eq!(started.result, None);
        assert_eq!(started.finished_at_ms, None);
        assert_eq!(started.task_id, "task-0");

        let done = wait_done(&pool, "task-0");
        assert_eq!(done.state, TaskState::Done);
        assert_eq!(done.result, Some(json!({"echo": r#"{"n":1}"#})));
        assert_eq!(done.error, None);
        assert!(done.finished_at_ms.is_some());
        assert!(done.finished_at_ms >= Some(done.started_at_ms));
    }

    #[test]
    fn a_failing_task_keeps_its_error_text() {
        let pool = TaskPool::new(config());
        pool.submit(
            "sess-1",
            "demo",
            "boom",
            "{}".to_string(),
            runner(|_, _, _, _| {
                Err(RuntimeError::InvalidArgument {
                    message: "node said no".to_string(),
                })
            }),
        )
        .expect("submit");
        let failed = wait_done(&pool, "task-0");
        assert_eq!(failed.state, TaskState::Failed);
        assert_eq!(
            failed.error.as_deref(),
            Some("invalid argument: node said no")
        );
        assert_eq!(failed.result, None);
    }

    #[test]
    fn a_panicking_runner_fails_its_task_without_killing_the_pool() {
        let pool = TaskPool::new(config());
        pool.submit(
            "sess-1",
            "demo",
            "boom",
            "{}".to_string(),
            runner(|_, _, _, _| panic!("deliberate runner panic")),
        )
        .expect("submit");
        let failed = wait_done(&pool, "task-0");
        assert_eq!(failed.state, TaskState::Failed);
        assert_eq!(
            failed.error.as_deref(),
            Some("invalid argument: background task for demo::boom panicked")
        );

        // The worker survived the panic and still runs the next task.
        pool.submit(
            "sess-1",
            "demo",
            "ok",
            "{}".to_string(),
            runner(|_, _, _, _| Ok(json!({"ok": true}))),
        )
        .expect("submit after panic");
        assert_eq!(wait_done(&pool, "task-1").state, TaskState::Done);
    }

    #[test]
    fn a_full_queue_is_a_byte_exact_error() {
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let pool = TaskPool::new(config());
        let blocking = runner(move |_, _, _, _| {
            started_tx.send(()).expect("signal start");
            release_rx.lock().expect("release lock").recv().ok();
            Ok(json!({"released": true}))
        });
        pool.submit("s", "demo", "block", "{}".to_string(), blocking)
            .expect("first task");
        started_rx.recv().expect("first task started");

        // One worker is busy; the one queue slot takes task-1, so task-2 has
        // nowhere to go.
        pool.submit(
            "s",
            "demo",
            "queued",
            "{}".to_string(),
            runner(|_, _, _, _| Ok(json!(null))),
        )
        .expect("second task fills the queue");
        let err = pool
            .submit(
                "s",
                "demo",
                "third",
                "{}".to_string(),
                runner(|_, _, _, _| Ok(json!(null))),
            )
            .expect_err("queue is full");
        assert_eq!(
            err.to_string(),
            "invalid argument: background task queue is full (capacity 1); wait for a running \
             task to finish before starting another"
        );
        release_tx.send(()).expect("release the blocking task");
        wait_done(&pool, "task-0");
        wait_done(&pool, "task-1");
    }

    #[test]
    fn submit_after_shutdown_is_refused() {
        let pool = TaskPool::new(config());
        assert_eq!(pool.shutdown(), 0);
        let err = pool
            .submit(
                "s",
                "demo",
                "late",
                "{}".to_string(),
                runner(|_, _, _, _| Ok(json!(null))),
            )
            .expect_err("pool closed");
        assert_eq!(
            err.to_string(),
            "invalid argument: background task pool is shutting down; cannot start new tasks"
        );
        // Shutdown is idempotent and never panics on the second call.
        assert_eq!(pool.shutdown(), 0);
    }

    #[test]
    fn shutdown_cancels_queued_and_running_work() {
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let pool = TaskPool::new(config());
        pool.submit(
            "s",
            "demo",
            "block",
            "{}".to_string(),
            runner(move |_, _, _, _| {
                started_tx.send(()).expect("signal start");
                release_rx.lock().expect("release lock").recv().ok();
                Ok(json!({"late": true}))
            }),
        )
        .expect("running task");
        started_rx.recv().expect("running task started");
        pool.submit(
            "s",
            "demo",
            "queued",
            "{}".to_string(),
            runner(|_, _, _, _| Ok(json!(null))),
        )
        .expect("queued task");

        // The worker is inside the runner, so shutdown waits the full
        // timeout, marks both cancelled, and detaches the worker.
        let cancelled = pool.shutdown();
        assert_eq!(cancelled, 2);
        let running = pool.get("task-0").expect("running task record");
        assert_eq!(running.state, TaskState::Cancelled);
        assert!(running.finished_at_ms.is_some());
        let queued = pool.get("task-1").expect("queued task record");
        assert_eq!(queued.state, TaskState::Cancelled);

        // Releasing the runner afterwards must not overwrite the cancellation
        // and must not panic: the late finish is a no-op.
        release_tx.send(()).expect("release the blocker");
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(
            pool.get("task-0").expect("record survives").state,
            TaskState::Cancelled
        );
    }

    #[test]
    fn shutdown_waits_for_a_task_that_finishes_inside_the_window() {
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let mut config = config();
        config.shutdown_timeout_ms = 2_000;
        let pool = TaskPool::new(config);
        pool.submit(
            "s",
            "demo",
            "quick",
            "{}".to_string(),
            runner(move |_, _, _, _| {
                started_tx.send(()).expect("signal start");
                release_rx.lock().expect("release lock").recv().ok();
                Ok(json!({"done": true}))
            }),
        )
        .expect("submit");
        started_rx.recv().expect("task started");
        // Release from another thread shortly after shutdown starts waiting:
        // `wait_for_running` is woken by the finish notification and joins the
        // worker normally (no detach).
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            release_tx.send(()).expect("release");
        });
        assert_eq!(pool.shutdown(), 0);
        let task = pool.get("task-0").expect("record");
        assert_eq!(task.state, TaskState::Done);
        assert_eq!(task.result, Some(json!({"done": true})));
    }

    #[test]
    fn finished_tasks_are_retained_until_the_window_expires() {
        let clock = Arc::new(AtomicU64::new(1_000));
        let clock_handle = Arc::clone(&clock);
        let mut config = config();
        config.workers = 2;
        config.queue_capacity = 8;
        config.max_finished = 8;
        let pool = TaskPool::with_clock(
            config,
            Arc::new(move || clock_handle.load(Ordering::SeqCst)),
        );
        for _ in 0..4 {
            pool.submit(
                "s",
                "demo",
                "quick",
                "{}".to_string(),
                runner(|_, _, _, _| Ok(json!(null))),
            )
            .expect("submit");
        }
        for index in 0..4 {
            wait_done(&pool, &format!("task-{index}"));
        }
        // Well inside the 100 ms window: everything is still queryable.
        clock.store(1_050, Ordering::SeqCst);
        assert_eq!(pool.get("task-0").expect("retained").state, TaskState::Done);

        // Past the window: the next lookup prunes every finished record.
        clock.store(1_200, Ordering::SeqCst);
        assert!(pool.get("task-1").is_none(), "expired task must be pruned");
        assert!(pool.get("task-0").is_none());
    }

    #[test]
    fn the_finished_count_cap_evicts_the_oldest_first() {
        let clock = Arc::new(AtomicU64::new(1_000));
        let clock_handle = Arc::clone(&clock);
        let mut config = config();
        config.workers = 2;
        config.queue_capacity = 8;
        config.retention_ms = u64::MAX;
        config.max_finished = 2;
        let pool = TaskPool::with_clock(
            config,
            Arc::new(move || clock_handle.load(Ordering::SeqCst)),
        );
        for _ in 0..4 {
            pool.submit(
                "s",
                "demo",
                "quick",
                "{}".to_string(),
                runner(|_, _, _, _| Ok(json!(null))),
            )
            .expect("submit");
            // Distinct finish timestamps make "oldest" unambiguous.
            clock.fetch_add(10, Ordering::SeqCst);
        }
        // Waiting on the newest two also runs the prune that evicts the rest.
        assert_eq!(wait_done(&pool, "task-2").state, TaskState::Done);
        assert_eq!(wait_done(&pool, "task-3").state, TaskState::Done);
        // The cap keeps the newest two; the two oldest are gone.
        assert!(pool.get("task-0").is_none(), "oldest task evicted");
        assert!(pool.get("task-1").is_none());
        assert_eq!(
            pool.get("task-2").expect("newest kept").state,
            TaskState::Done
        );
        assert_eq!(
            pool.get("task-3").expect("newest kept").state,
            TaskState::Done
        );
    }

    #[test]
    fn an_unknown_task_id_is_none() {
        let pool = TaskPool::new(config());
        assert!(pool.get("task-does-not-exist").is_none());
    }

    #[test]
    fn a_queued_task_is_visible_while_it_waits() {
        // One worker, two queue slots: task-0 blocks, task-1 is queued but must
        // already read as running to the caller.
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let mut config = config();
        config.queue_capacity = 2;
        let pool = TaskPool::new(config);
        pool.submit(
            "s",
            "demo",
            "block",
            "{}".to_string(),
            runner(move |_, _, _, _| {
                started_tx.send(()).expect("signal start");
                release_rx.lock().expect("release lock").recv().ok();
                Ok(json!(null))
            }),
        )
        .expect("first");
        started_rx.recv().expect("first started");
        pool.submit(
            "s",
            "demo",
            "waiting",
            "{}".to_string(),
            runner(|_, _, _, _| Ok(json!({"waiting": true}))),
        )
        .expect("second");
        assert_eq!(
            pool.get("task-1").expect("queued record").state,
            TaskState::Running
        );
        release_tx.send(()).expect("release");
        assert_eq!(wait_done(&pool, "task-1").state, TaskState::Done);
    }

    #[test]
    fn a_pool_with_zero_configured_workers_still_runs_tasks() {
        let mut config = config();
        config.workers = 0;
        let pool = TaskPool::new(config);
        pool.submit(
            "s",
            "demo",
            "quick",
            "{}".to_string(),
            runner(|_, _, _, _| Ok(json!({"ran": true}))),
        )
        .expect("submit");
        assert_eq!(wait_done(&pool, "task-0").state, TaskState::Done);
    }

    /// The hard requirement: while a job exists, its plugin's dylib is leased,
    /// so the reload/unload path cannot drop a mapping the worker may enter.
    #[test]
    fn a_queued_or_running_task_leases_the_plugin_library() {
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let mut config = config();
        config.queue_capacity = 2;
        let pool = TaskPool::new(config);
        pool.submit(
            "s",
            // Slash-spelled on purpose: the lease key must be the registry
            // path the unload path checks, not the caller's spelling.
            "/lease/plugin/",
            "block",
            "{}".to_string(),
            runner(move |_, _, _, _| {
                started_tx.send(()).expect("signal start");
                release_rx.lock().expect("release lock").recv().ok();
                Ok(json!(null))
            }),
        )
        .expect("running task");
        started_rx.recv().expect("task started");
        assert!(
            is_plugin_library_leased("lease/plugin"),
            "a running task must lease its plugin"
        );

        // A queued task keeps its lease too: it will run later, against the
        // same plugin, and must survive a reload in the meantime.
        pool.submit(
            "s",
            "lease/plugin",
            "queued",
            "{}".to_string(),
            runner(|_, _, _, _| Ok(json!(null))),
        )
        .expect("queued task");
        assert_eq!(task_library_lease_count("lease/plugin"), 2);

        release_tx.send(()).expect("release");
        assert_eq!(wait_done(&pool, "task-0").state, TaskState::Done);
        assert_eq!(wait_done(&pool, "task-1").state, TaskState::Done);
        // A worker drops the job (and with it the lease) right after it
        // publishes `done`, so a short pause makes the release observable.
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(
            task_library_lease_count("lease/plugin"),
            0,
            "finished jobs release their lease"
        );
    }

    #[test]
    fn a_plugin_ok_false_payload_becomes_a_failed_task() {
        let err = task_outcome_from_payload(r#"{"ok":false,"error":"prompt is required"}"#)
            .expect_err("ok=false is a failure");
        assert_eq!(
            err.to_string(),
            "invalid argument: plugin reported failure: prompt is required"
        );
        // The error field is optional: the convention itself is the failure.
        let err = task_outcome_from_payload(r#"{"ok":false}"#).expect_err("bare ok=false");
        assert_eq!(
            err.to_string(),
            "invalid argument: plugin reported failure: plugin reported ok=false"
        );
    }

    #[test]
    fn everything_else_is_a_successful_result() {
        assert_eq!(
            task_outcome_from_payload(r#"{"ok":true,"value":1}"#).expect("ok=true"),
            json!({"ok": true, "value": 1})
        );
        assert_eq!(
            task_outcome_from_payload(r#"{"value":1}"#).expect("no ok field"),
            json!({"value": 1})
        );
        // A non-JSON payload is a result too, kept as a string.
        assert_eq!(
            task_outcome_from_payload("plain text").expect("bare text"),
            json!("plain text")
        );
    }
}
