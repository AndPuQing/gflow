mod event_loop;
mod gpu;
mod jobs;
mod monitors;
mod off_hours;
mod persistence;
mod retry;
mod serialization;
#[cfg(target_os = "linux")]
mod shared;
#[cfg(test)]
mod tests;

pub use event_loop::run_event_driven;
#[cfg(target_os = "linux")]
pub(super) use shared::LeaseExecutor;

use super::state_saver::StateSaverHandle;
use anyhow::{bail, Context, Result};
use compact_str::CompactString;
use gflow::config::GpuAdmissionConfig;
use gflow::core::executor::{ExecutionResult, ExecutionStatus, Executor};
use gflow::core::gpu::{GPUSlot, GpuUuid};
use gflow::core::gpu_allocation::{GpuAllocationStrategy, GpuTopology};
use gflow::core::info::IgnoredGpuProcess;
use gflow::core::job::{GpuSharingMode, Job, JobSpec, JobState};
use gflow::core::scheduler::{Scheduler, SchedulerBuilder};
use nvml_wrapper::Nvml;
use off_hours::OffHoursWindow;
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{atomic::AtomicU64, Arc, Mutex},
    time::Duration,
};
use tokio::sync::RwLock;

pub type SharedState = Arc<RwLock<SchedulerRuntime>>;

pub(crate) use gpu::{ignore_gpu_process_async, unignore_gpu_process_async};
pub(crate) use jobs::prefetch_external_run_names;
pub(crate) use persistence::persist_pending_state;
#[cfg(target_os = "linux")]
pub(crate) use shared::{reclaim_async, sample_observations};

/// State transitions produced while the daemon re-adopts jobs during startup.
#[derive(Debug, Clone)]
pub(crate) struct RecoveryOutcome {
    pub job_id: u32,
    pub final_state: JobState,
    pub gpu_ids: Option<gflow::core::job::GpuIds>,
    pub memory_mb: Option<u64>,
    pub retry_job_id: Option<u32>,
}

/// Wrapper to make Arc<dyn Executor> compatible with Box<dyn Executor>
struct ArcExecutorWrapper(Arc<dyn Executor>);

impl Executor for ArcExecutorWrapper {
    fn execute(&self, job: &Job) -> Result<()> {
        self.0.execute(job)
    }
}

/// Mutually-exclusive in-flight execution or termination phase for a
/// personal-mode job.
pub(super) enum ActiveLifecycle {
    /// Synchronous `executor.execute` is running off-lock; lifecycle side
    /// effects are deferred until launch completion.
    Dispatching,
    /// Synchronous `executor.terminate_tracked` is running off-lock.
    Terminating,
    /// Process group received a stop signal and is draining.
    Draining(gflow::core::executor::ExitCheck),
    /// Timeout stop failed; keep allocation until a real exit report or
    /// explicit intervention.
    StopFailed,
}

/// Runtime adapter for Scheduler with system integration
pub struct SchedulerRuntime {
    scheduler: Scheduler,
    projects_config: gflow::config::ProjectsConfig,
    off_hours: Option<OffHoursWindow>,
    nvml: Option<Arc<Nvml>>,
    gpu_admission: Option<GpuAdmissionConfig>,
    retry_gpu_admission: bool,
    gpu_sample_seq: AtomicU64,
    last_applied_gpu_sample: u64,
    last_gpu_observations: Option<gpu::GpuObservations>,
    deadlines_changed: Arc<tokio::sync::Notify>,
    /// Mutually-exclusive in-flight launch/stop state for personal-mode jobs.
    active_lifecycles: HashMap<u32, ActiveLifecycle>,
    #[cfg(target_os = "linux")]
    lease_links: HashMap<u32, shared::LeaseLink>,
    #[cfg(target_os = "linux")]
    runners: HashMap<u32, shared::RunnerLink>,
    /// Shared stop requests awaiting a successful durable save before the
    /// owning runner is woken.
    #[cfg(target_os = "linux")]
    pending_stop_notifications: HashMap<u32, u64>,
    executor: Arc<dyn Executor>,
    dirty: bool, // Tracks if state has changed since last save
    dirty_generation: u64,
    last_saved_generation: u64,
    persistence_writer: Arc<Mutex<()>>,
    committed_generation: Arc<AtomicU64>,
    state_saver: Option<StateSaverHandle>, // Handle for async background state persistence
    state_writable: bool,                  // False when state load/migration failed
    state_load_error: Option<String>,
    state_backup_path: Option<PathBuf>,
    journal_path: PathBuf,
    journal_writable: bool,
    journal_error: Option<String>,
    journal_applied: bool,
    ignored_gpu_processes: HashSet<IgnoredGpuProcess>,
    reported_gpu_availability: HashMap<u32, bool>,
    /// Test-only stand-in for NVML: compute PIDs per GPU UUID.
    #[cfg(test)]
    fake_gpu_processes: Option<HashMap<GpuUuid, Vec<u32>>>,
    #[cfg(test)]
    fake_gpu_sample: Option<gpu::FakeGpuSampler>,
}

impl SchedulerRuntime {
    fn init_nvml() -> Result<Nvml, nvml_wrapper::error::NvmlError> {
        // Unit tests supply their own GPU slots and samples, including on reload.
        if cfg!(test) {
            return Err(nvml_wrapper::error::NvmlError::DriverNotLoaded);
        }
        Nvml::init()
    }

    /// Create a new scheduler runtime with state loading and NVML initialization
    pub fn with_state_path(
        executor: Box<dyn Executor>,
        state_dir: PathBuf,
        allowed_gpu_indices: Option<Vec<u32>>,
        gpu_allocation_strategy: GpuAllocationStrategy,
        projects_config: gflow::config::ProjectsConfig,
        fair_share: gflow::config::FairShareConfig,
    ) -> anyhow::Result<Self> {
        // Try to initialize NVML, but continue without it if it fails
        let (nvml, gpu_slots, gpu_topology) = match Self::init_nvml() {
            Ok(nvml) => {
                let (slots, topology) = gpu::discover_gpus(&nvml, gpu_allocation_strategy);
                (Some(Arc::new(nvml)), slots, topology)
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to initialize NVML: {}. Running without GPU support.",
                    e
                );
                if is_apple_silicon() {
                    tracing::info!(
                        "Apple Silicon detected; creating synthetic GPU slot with unified memory."
                    );
                    let mut slots = HashMap::new();
                    slots.insert(
                        "apple-gpu-0".to_string(),
                        GPUSlot {
                            index: 0,
                            available: true,
                            total_memory_mb: None,
                            reason: None,
                        },
                    );
                    (None, slots, GpuTopology::default())
                } else {
                    (None, HashMap::new(), GpuTopology::default())
                }
            }
        };

        // Validate and filter allowed GPU indices
        let validated_gpu_indices = if let Some(ref allowed) = allowed_gpu_indices {
            let detected_count = gpu_slots.len();
            let (valid, invalid): (Vec<_>, Vec<_>) = allowed
                .iter()
                .copied()
                .partition(|&idx| idx < detected_count as u32);

            if !invalid.is_empty() {
                tracing::warn!(
                    "Invalid GPU indices {:?} specified (only {} GPUs detected). These will be filtered out.",
                    invalid,
                    detected_count
                );
            }

            if valid.is_empty() {
                tracing::warn!(
                    "No valid GPU indices remaining after filtering. Allowing all GPUs."
                );
                None
            } else {
                tracing::info!("GPU restriction enabled: allowing only GPUs {:?}", valid);
                Some(valid)
            }
        } else {
            None
        };

        let total_memory_mb = Self::get_total_system_memory_mb();
        let unified_memory = is_apple_silicon() && nvml.is_none();

        // Store executor in Arc for lock-free access during job execution
        let executor_arc: Arc<dyn Executor> = Arc::from(executor);

        // Clone Arc for scheduler
        let executor_for_scheduler: Box<dyn Executor> =
            Box::new(ArcExecutorWrapper(executor_arc.clone()));

        let state_file = state_dir.join("state.json");
        let journal_path = state_dir.join("state.journal.jsonl");
        let mut scheduler = SchedulerBuilder::new()
            .with_executor(executor_for_scheduler)
            .with_gpu_slots(gpu_slots)
            .with_state_path(state_file)
            .with_total_memory_mb(total_memory_mb)
            .with_allowed_gpu_indices(validated_gpu_indices)
            .with_gpu_allocation_strategy(gpu_allocation_strategy)
            .with_unified_memory(unified_memory)
            .with_fair_share(fair_share.enabled, fair_share.half_life_secs as f64)
            .build();
        scheduler.gpu_topology = gpu_topology;

        let mut runtime = Self {
            scheduler,
            projects_config,
            off_hours: None,
            nvml,
            gpu_admission: None,
            retry_gpu_admission: false,
            gpu_sample_seq: AtomicU64::new(0),
            last_applied_gpu_sample: 0,
            last_gpu_observations: None,
            deadlines_changed: Arc::new(tokio::sync::Notify::new()),
            active_lifecycles: HashMap::new(),
            #[cfg(target_os = "linux")]
            lease_links: HashMap::new(),
            #[cfg(target_os = "linux")]
            runners: HashMap::new(),
            #[cfg(target_os = "linux")]
            pending_stop_notifications: HashMap::new(),
            executor: executor_arc,
            dirty: false,
            dirty_generation: 0,
            last_saved_generation: 0,
            persistence_writer: Arc::new(Mutex::new(())),
            committed_generation: Arc::new(AtomicU64::new(0)),
            state_saver: None,
            state_writable: true,
            state_load_error: None,
            state_backup_path: None,
            journal_path,
            journal_writable: false,
            journal_error: None,
            journal_applied: false,
            ignored_gpu_processes: HashSet::new(),
            reported_gpu_availability: HashMap::new(),
            #[cfg(test)]
            fake_gpu_processes: None,
            #[cfg(test)]
            fake_gpu_sample: None,
        };
        runtime.load_state();
        runtime.init_journal();
        Ok(runtime)
    }

    pub(super) fn is_dispatching(&self, job_id: u32) -> bool {
        matches!(
            self.active_lifecycles.get(&job_id),
            Some(ActiveLifecycle::Dispatching)
        )
    }

    pub(super) fn is_terminating(&self, job_id: u32) -> bool {
        matches!(
            self.active_lifecycles.get(&job_id),
            Some(ActiveLifecycle::Terminating)
        )
    }

    pub(super) fn is_stop_failed(&self, job_id: u32) -> bool {
        matches!(
            self.active_lifecycles.get(&job_id),
            Some(ActiveLifecycle::StopFailed)
        )
    }

    pub(super) fn configure_off_hours(&mut self, config: &gflow::config::Config) -> Result<()> {
        self.off_hours = config
            .daemon
            .off_hours
            .as_ref()
            .map(|window| OffHoursWindow::new(window, config.timezone.as_deref()))
            .transpose()?;
        Ok(())
    }

    pub fn is_shared(&self) -> bool {
        self.executor.kind() == "lease"
    }

    pub(super) fn annotate_lease(&self, job: &mut Job) {
        #[cfg(target_os = "linux")]
        if self.is_shared() && !job.state.is_final() {
            let detached = self.runner_missing(job.id);
            if job.state == JobState::Running {
                job.alive = Some(!detached);
            }
            if detached {
                use gflow::core::job::{
                    scheduling::{Decision, Scheduling},
                    JobStateReason,
                };
                // A live connection is required only once a queued job is
                // eligible. Do not hide explicit holds, start times or dependencies.
                if job.state == JobState::Hold
                    || matches!(
                        job.reason.as_deref(),
                        Some(
                            JobStateReason::WaitingForStartTime
                                | JobStateReason::WaitingForDependency
                        )
                    )
                {
                    return;
                }
                job.reason = Some(Box::new(JobStateReason::RunnerDetached));
                // Keep the original placement for a running lease. A redacted
                // queue row has no shared spec and gets no private evidence.
                if job.state == JobState::Queued && job.shared.is_some() {
                    job.scheduling = Some(Box::new(Scheduling::status(Decision::RunnerOffline)));
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = job;
    }

    pub fn state_writable(&self) -> bool {
        self.state_writable
    }

    /// Handle to the configured job executor (used by cancel/zombie paths and
    /// daemon shutdown).
    pub fn executor(&self) -> Arc<dyn Executor> {
        Arc::clone(&self.executor)
    }

    pub(in crate::multicall::gflowd) fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn journal_writable(&self) -> bool {
        self.journal_writable
    }

    pub fn persistence_mode(&self) -> &'static str {
        if self.state_writable {
            "state"
        } else if self.journal_writable {
            "journal"
        } else {
            "read_only"
        }
    }

    pub fn can_mutate(&self) -> bool {
        self.state_writable || self.journal_writable
    }

    pub fn state_load_error(&self) -> Option<&str> {
        self.state_load_error.as_deref()
    }

    pub fn state_backup_path(&self) -> Option<&std::path::Path> {
        self.state_backup_path.as_deref()
    }

    pub fn journal_path(&self) -> &std::path::Path {
        &self.journal_path
    }

    pub fn journal_error(&self) -> Option<&str> {
        self.journal_error.as_deref()
    }

    /// Get total system memory in MB by reading /proc/meminfo (Linux)
    fn get_total_system_memory_mb() -> u64 {
        // Try to read /proc/meminfo on Linux
        if let Ok(content) = std::fs::read_to_string("/proc/meminfo") {
            for line in content.lines() {
                if line.starts_with("MemTotal:") {
                    // MemTotal:       32864256 kB
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() >= 2 {
                        if let Ok(kb) = parts[1].parse::<u64>() {
                            return kb / 1024; // Convert KB to MB
                        }
                    }
                }
            }
        }

        // macOS: use sysctl to read hw.memsize (bytes)
        if cfg!(target_os = "macos") {
            if let Ok(output) = std::process::Command::new("sysctl")
                .args(["-n", "hw.memsize"])
                .output()
            {
                if let Ok(s) = std::str::from_utf8(&output.stdout) {
                    if let Ok(bytes) = s.trim().parse::<u64>() {
                        return bytes / (1024 * 1024);
                    }
                }
            }
        }

        // Fallback: assume 16GB if we can't read system memory
        tracing::warn!("Could not read system memory, assuming 16GB");
        16 * 1024
    }

    // Read-only delegated methods (no state changes)

    pub fn resolve_dependency(&self, username: &str, shorthand: &str) -> Option<u32> {
        self.scheduler.resolve_dependency(username, shorthand)
    }

    pub fn info(&self) -> gflow::core::info::SchedulerInfo {
        let mut info = self.scheduler.info();
        info.executor = self.executor.kind().to_string();
        info
    }

    pub fn gpu_slots_count(&self) -> usize {
        self.scheduler.gpu_slots_count()
    }

    pub fn set_allowed_gpu_indices(&mut self, indices: Option<Vec<u32>>) {
        self.scheduler.set_allowed_gpu_indices(indices);
        self.mark_dirty();
    }

    pub(super) fn set_backfill(&mut self, policy: gflow::config::BackfillConfig) {
        self.scheduler.backfill = policy;
    }

    // ===== Quota methods =====

    /// Set the file-based quota baseline (from `gflow.toml`).
    pub fn set_quota_baseline(&mut self, quota: gflow::config::QuotaConfig) {
        self.scheduler.set_quota_baseline(quota);
    }

    /// Snapshot of quota subjects with effective limits and current usage.
    pub fn quota_status(&self) -> Vec<gflow::core::quota::QuotaStatusEntry> {
        self.scheduler.quota_status()
    }

    /// Persisted runtime overrides (for diagnostics / listing).
    pub fn quota_overrides(&self) -> gflow::config::QuotaConfig {
        self.scheduler.quota_overrides().clone()
    }

    /// Merge a runtime quota override; persists via mark_dirty.
    pub fn merge_quota_override(
        &mut self,
        scope: gflow::core::quota::QuotaScope,
        name: Option<&str>,
        limits: &gflow::config::QuotaLimits,
    ) -> bool {
        let changed = self.scheduler.merge_quota_override(scope, name, limits);
        if changed {
            self.mark_dirty();
        }
        changed
    }

    /// Remove a runtime quota override; persists via mark_dirty.
    pub fn remove_quota_override(
        &mut self,
        scope: gflow::core::quota::QuotaScope,
        name: Option<&str>,
    ) -> bool {
        let changed = self.scheduler.remove_quota_override(scope, name);
        if changed {
            self.mark_dirty();
        }
        changed
    }

    pub fn gpu_available(&self, gpu_index: u32) -> Option<bool> {
        self.scheduler
            .info()
            .gpus
            .into_iter()
            .find(|gpu| gpu.index == gpu_index)
            .map(|gpu| gpu.available)
    }

    // Materialize all jobs for server handlers (allocates/clones).
    pub fn jobs(&self) -> Vec<Job> {
        self.scheduler.jobs_as_vec()
    }

    // Get a job by ID (materialized).
    pub fn get_job(&self, job_id: u32) -> Option<Job> {
        self.scheduler.get_job(job_id)
    }

    // Read-only access to hot runtimes for monitors/metrics.
    pub fn job_runtimes(&self) -> &[gflow::core::job::JobRuntime] {
        self.scheduler.job_runtimes()
    }

    // Read-only access to cold specs (used by list APIs to avoid full materialization).
    pub fn job_specs(&self) -> &[JobSpec] {
        self.scheduler.job_specs()
    }

    pub fn job_ids_by_user(&self, username: &str) -> Option<&[u32]> {
        self.scheduler.job_ids_by_user(username)
    }

    pub fn job_ids_by_state(&self, state: gflow::core::job::JobState) -> Option<&[u32]> {
        self.scheduler.job_ids_by_state(state)
    }

    // Debug/metrics accessors
    pub fn next_job_id(&self) -> u32 {
        self.scheduler.next_job_id()
    }

    pub fn validate_no_circular_dependency(
        &self,
        new_job_id: u32,
        dependency_ids: &[u32],
    ) -> Result<(), String> {
        self.scheduler
            .validate_no_circular_dependency(new_job_id, dependency_ids)
    }

    pub fn total_memory_mb(&self) -> u64 {
        self.scheduler.total_memory_mb()
    }

    pub fn available_memory_mb(&self) -> u64 {
        self.scheduler.available_memory_mb()
    }

    // GPU Reservation methods
    pub fn create_reservation(
        &mut self,
        user: compact_str::CompactString,
        gpu_spec: gflow::core::reservation::GpuSpec,
        start_time: std::time::SystemTime,
        duration: std::time::Duration,
    ) -> anyhow::Result<u32> {
        let result = self
            .scheduler
            .create_reservation(user, gpu_spec, start_time, duration)?;
        self.mark_dirty();
        Ok(result)
    }

    pub fn get_reservation(&self, id: u32) -> Option<&gflow::core::reservation::GpuReservation> {
        self.scheduler.get_reservation(id)
    }

    pub fn cancel_reservation(&mut self, id: u32) -> anyhow::Result<()> {
        self.scheduler.cancel_reservation(id)?;
        self.mark_dirty();
        Ok(())
    }

    pub fn list_reservations(
        &self,
        user_filter: Option<&str>,
        status_filter: Option<gflow::core::reservation::ReservationStatus>,
        active_only: bool,
    ) -> Vec<&gflow::core::reservation::GpuReservation> {
        self.scheduler
            .list_reservations(user_filter, status_filter, active_only)
    }
}

/// Returns true when running on Apple Silicon (macOS + aarch64).
fn is_apple_silicon() -> bool {
    cfg!(target_os = "macos") && std::env::consts::ARCH == "aarch64"
}
