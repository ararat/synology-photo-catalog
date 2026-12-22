//! Background job runner with live progress, plus a process-wide work lock so
//! only one heavy disk task (scan, sort, verify, move, thumbnails, AI labeling,
//! incoming batch) runs at a time on the 2-core NAS.

use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

static WORK_LOCK: Mutex<Option<String>> = Mutex::new(None);

/// Held while a heavy task runs; released on drop.
pub struct WorkGuard {
    _private: (),
}

impl Drop for WorkGuard {
    fn drop(&mut self) {
        *WORK_LOCK.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Try to take the work lock. `Err` carries the name of the task holding it.
pub fn try_acquire_work(name: &str) -> Result<WorkGuard, String> {
    let mut g = WORK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cur) = g.as_ref() {
        return Err(cur.clone());
    }
    *g = Some(name.to_string());
    Ok(WorkGuard { _private: () })
}

pub fn current_work() -> Option<String> {
    WORK_LOCK.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Live progress handle passed to a running job.
#[derive(Default)]
pub struct JobCtx {
    pub total: AtomicU64,
    pub done: AtomicU64,
    pub errors: AtomicU64,
    cancel: AtomicBool,
    phase: Mutex<String>,
    current: Mutex<Option<String>>,
    message: Mutex<Option<String>>,
}

impl JobCtx {
    pub fn set_phase(&self, p: &str) {
        *self.phase.lock().unwrap() = p.to_string();
    }
    pub fn set_total(&self, n: u64) {
        self.total.store(n, Ordering::Relaxed);
        self.done.store(0, Ordering::Relaxed);
    }
    pub fn inc_done(&self) {
        self.done.fetch_add(1, Ordering::Relaxed);
    }
    pub fn inc_error(&self) {
        self.errors.fetch_add(1, Ordering::Relaxed);
    }
    pub fn set_current(&self, s: &str) {
        if let Ok(mut g) = self.current.try_lock() {
            *g = Some(s.to_string());
        }
    }
    pub fn set_message(&self, s: &str) {
        *self.message.lock().unwrap() = Some(s.to_string());
    }
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
    /// A context for synchronous use (CLI, tests, the incoming watcher).
    pub fn detached() -> Arc<JobCtx> {
        Arc::new(JobCtx::default())
    }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct JobSnapshot {
    pub running: bool,
    pub kind: Option<String>,
    pub phase: String,
    pub total: u64,
    pub done: u64,
    pub errors: u64,
    pub current: Option<String>,
    pub message: Option<String>,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub result: Option<serde_json::Value>,
    pub error: Option<String>,
    /// Name of whatever currently holds the work lock (a job, a scan, the watcher).
    pub busy_with: Option<String>,
}

struct JobMeta {
    running: bool,
    kind: Option<String>,
    started_at: Option<i64>,
    finished_at: Option<i64>,
    result: Option<serde_json::Value>,
    error: Option<String>,
}

pub struct JobManager {
    ctx: Mutex<Arc<JobCtx>>,
    meta: Arc<Mutex<JobMeta>>,
}

impl Default for JobManager {
    fn default() -> Self {
        Self::new()
    }
}

impl JobManager {
    pub fn new() -> Self {
        Self {
            ctx: Mutex::new(Arc::new(JobCtx::default())),
            meta: Arc::new(Mutex::new(JobMeta {
                running: false,
                kind: None,
                started_at: None,
                finished_at: None,
                result: None,
                error: None,
            })),
        }
    }

    /// Start `f` on a background thread. Fails if any heavy task already runs.
    pub fn start<F>(&self, kind: &str, f: F) -> Result<(), String>
    where
        F: FnOnce(&JobCtx) -> anyhow::Result<serde_json::Value> + Send + 'static,
    {
        let guard = try_acquire_work(kind).map_err(|cur| format!("Busy: {} is running", cur))?;
        let ctx = Arc::new(JobCtx::default());
        *self.ctx.lock().unwrap() = Arc::clone(&ctx);
        {
            let mut m = self.meta.lock().unwrap();
            m.running = true;
            m.kind = Some(kind.to_string());
            m.started_at = Some(now_secs());
            m.finished_at = None;
            m.result = None;
            m.error = None;
        }
        let meta = Arc::clone(&self.meta);
        let kind_owned = kind.to_string();
        std::thread::spawn(move || {
            let _guard = guard;
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&ctx)));
            let mut m = meta.lock().unwrap();
            m.running = false;
            m.finished_at = Some(now_secs());
            match outcome {
                Ok(Ok(v)) => m.result = Some(v),
                Ok(Err(e)) => {
                    eprintln!("job {} failed: {:#}", kind_owned, e);
                    m.error = Some(format!("{:#}", e));
                }
                Err(_) => m.error = Some("Job crashed unexpectedly".into()),
            }
        });
        Ok(())
    }

    pub fn cancel(&self) -> bool {
        let running = self.meta.lock().unwrap().running;
        if running {
            self.ctx.lock().unwrap().cancel.store(true, Ordering::Relaxed);
        }
        running
    }

    pub fn snapshot(&self) -> JobSnapshot {
        let ctx = Arc::clone(&self.ctx.lock().unwrap());
        let phase = ctx.phase.lock().unwrap().clone();
        let current = ctx.current.lock().unwrap().clone();
        let message = ctx.message.lock().unwrap().clone();
        let m = self.meta.lock().unwrap();
        JobSnapshot {
            running: m.running,
            kind: m.kind.clone(),
            phase,
            total: ctx.total.load(Ordering::Relaxed),
            done: ctx.done.load(Ordering::Relaxed),
            errors: ctx.errors.load(Ordering::Relaxed),
            current: if m.running { current } else { None },
            message,
            started_at: m.started_at,
            finished_at: m.finished_at,
            result: m.result.clone(),
            error: m.error.clone(),
            busy_with: current_work(),
        }
    }
}
