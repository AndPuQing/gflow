use crate::core::job::{Job, JobState};
use anyhow::Result;
use std::sync::Arc;
use tokio::sync::Notify;

/// Non-blocking confirmation that an asynchronous stop has completed.
pub type ExitCheck = Box<dyn Fn() -> bool + Send + Sync>;

/// The result reported by an execution runner after the payload exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionResult {
    pub job_id: u32,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
}

impl ExecutionResult {
    pub fn succeeded(self) -> bool {
        self.exit_code == Some(0) && self.signal.is_none()
    }
}

/// The state of the external execution entity for a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionStatus {
    Running,
    Finished(ExecutionResult),
    Missing,
}

/// Abstraction over how a job's payload is actually executed.
///
/// The default implementation (selected when no `[executor]` config is set) is
/// the `TmuxExecutor`, which runs each job in a detached tmux session with
/// terminal key injection. The `ProcessExecutor` spawns a detached child
/// process group (`setsid`) and redirects its stdio to the job log file; it is
/// available as an opt-in via `[executor] type = "process"`.
///
/// All methods other than `execute` provide defaults so that mock executors
/// used in tests only need to implement `execute`.
pub trait Executor: Send + Sync {
    /// Start executing a job. Must return quickly (spawn, not wait).
    fn execute(&self, job: &Job) -> Result<()>;

    /// Backend identifier, e.g. `"process"` or `"tmux"`. Exposed via the
    /// daemon's `/info` endpoint so clients can render mode-appropriate
    /// liveness indicators.
    fn kind(&self) -> &'static str {
        "unknown"
    }

    /// Terminate a running job (used by cancel / timeout / shutdown paths).
    ///
    /// `run_name` is the job's session/run name (only meaningful for tmux).
    /// Executors that cannot actively terminate should leave this as a no-op.
    fn terminate(&self, _job_id: u32, _run_name: Option<&str>) -> Result<()> {
        Ok(())
    }

    /// Executors with a shutdown grace period return an exit check and wake
    /// the deadline monitor when the shutdown worker finishes.
    fn terminate_tracked(
        &self,
        job_id: u32,
        run_name: Option<&str>,
        _wake: Option<Arc<Notify>>,
    ) -> Result<Option<ExitCheck>> {
        self.terminate(job_id, run_name)?;
        Ok(None)
    }

    /// Return the durable state of the job's external execution entity.
    ///
    /// The default implementation preserves the legacy executor contract: an
    /// executor that cannot distinguish an exited process from an unavailable
    /// probe is treated as alive and is therefore never falsely failed.
    fn execution_status(&self, job_id: u32, run_name: Option<&str>) -> ExecutionStatus {
        if self.is_running(job_id, run_name) {
            ExecutionStatus::Running
        } else {
            ExecutionStatus::Missing
        }
    }

    /// Whether the job's underlying execution is still alive (zombie monitor).
    ///
    /// Executors that cannot probe liveness should return `true` so they never
    /// false-positive a running job as a zombie.
    fn is_running(&self, _job_id: u32, _run_name: Option<&str>) -> bool {
        true
    }

    /// Add display-only liveness hints to Running jobs in a response.
    fn annotate_liveness(&self, jobs: &mut [Job]) {
        for job in jobs.iter_mut().filter(|job| job.state == JobState::Running) {
            job.alive = Some(self.is_running(job.id, job.run_name.as_deref()));
        }
    }

    /// Return execution results that were recorded while the daemon was
    /// running or offline. The default executor has no durable result store.
    fn collect_finished(&self) -> Vec<ExecutionResult> {
        Vec::new()
    }

    /// Best-effort cleanup after a job reaches a terminal state.
    fn cleanup(&self, _job: &Job) {}

    /// Terminate everything this executor manages (daemon shutdown).
    fn shutdown(&self) {}
}
