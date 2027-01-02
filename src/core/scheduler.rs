use crate::core::executor::Executor;
use crate::core::gpu::{GPUSlot, GpuUuid};
use crate::core::gpu_allocation::{GpuAllocationStrategy, GpuTopology};
use crate::core::info::{GpuInfo, SchedulerInfo};
use crate::core::job::{
    DependencyMode, GpuIds, GpuSharingMode, Job, JobRuntime, JobSpec, JobState, JobStateReason,
    JobView,
};
use crate::core::reservation::{GpuReservation, ReservationStatus};
use compact_str::{format_compact, CompactString};
use serde::{Deserialize, Deserializer, Serialize};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

#[path = "scheduler/access.rs"]
mod access;
#[path = "scheduler/backfill.rs"]
mod backfill;
#[path = "scheduler/builder.rs"]
mod builder;
#[path = "scheduler/persistence.rs"]
mod persistence;
#[path = "scheduler/quotas.rs"]
mod quotas;
#[path = "scheduler/reservations.rs"]
mod reservations;
#[path = "scheduler/scheduling.rs"]
mod scheduling;
#[path = "scheduler/transitions.rs"]
mod transitions;

pub use builder::SchedulerBuilder;

/// Default fair-share usage half-life: 7 days (in seconds), matching Slurm's
/// `PriorityDecayHalfLife` default.
pub(crate) const DEFAULT_FAIR_SHARE_HALF_LIFE_SECS: f64 = 7.0 * 24.0 * 3600.0;

/// Current wall-clock time as Unix seconds (for fair-share decay accounting).
pub(crate) fn current_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DependencyRuntime {
    pub total: u32,
    pub success: u32,
    pub terminal_non_success: u32,
    pub deps_satisfied: bool,
    pub impossible: bool,
    pub ready_epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReadyEntry {
    pub job_id: u32,
    pub epoch: u64,
    pub off_hours: bool,
    pub priority: u8,
    pub time_bonus: u32,
}

impl Ord for ReadyEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        (
            !self.off_hours,
            self.priority,
            self.time_bonus,
            std::cmp::Reverse(self.job_id),
            self.epoch,
        )
            .cmp(&(
                !other.off_hours,
                other.priority,
                other.time_bonus,
                std::cmp::Reverse(other.job_id),
                other.epoch,
            ))
    }
}

impl PartialOrd for ReadyEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Decayed historical GPU-time usage for a single user, used for fair-share
/// scheduling. `usage` holds GPU-seconds already decayed as of `last_update`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct FairShareUsage {
    /// Decayed cumulative GPU-seconds (gpus * runtime) credited to this user.
    pub usage: f64,
    /// Unix timestamp (seconds) at which `usage` was last decayed/updated.
    pub last_update: i64,
}

impl Default for FairShareUsage {
    fn default() -> Self {
        Self {
            usage: 0.0,
            last_update: 0,
        }
    }
}

impl FairShareUsage {
    /// Return the stored usage decayed forward to `now` using an exponential
    /// half-life: `usage * 2^(-dt / half_life_secs)`.
    pub(crate) fn decayed_to(&self, now: i64, half_life_secs: f64) -> f64 {
        if half_life_secs <= 0.0 {
            return 0.0;
        }
        let dt = (now - self.last_update).max(0) as f64;
        self.usage * 2.0_f64.powf(-dt / half_life_secs)
    }
}

pub(crate) type Environment = Vec<(std::ffi::OsString, std::ffi::OsString)>;

/// Core scheduler with dependency injection for execution strategy
#[derive(Serialize)]
#[serde(default)]
pub struct Scheduler {
    #[serde(default)]
    pub version: u32,

    // Parallel vectors for split storage (serialized in v4+)
    #[serde(default)]
    pub(crate) job_specs: Vec<JobSpec>,
    #[serde(default)]
    pub(crate) job_runtimes: Vec<JobRuntime>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub(crate) environments: HashMap<uuid::Uuid, Environment>,

    #[serde(skip)]
    pub(crate) executor: Option<Box<dyn Executor>>,
    #[serde(skip)]
    pub(crate) gpu_slots: HashMap<GpuUuid, GPUSlot>,
    #[serde(skip)]
    pub(crate) gpu_topology: GpuTopology,
    #[serde(skip)]
    pub(crate) backfill: crate::config::BackfillConfig,
    #[serde(skip)]
    pub(crate) total_memory_mb: u64,
    #[serde(skip)]
    pub(crate) available_memory_mb: u64,
    pub(crate) state_path: PathBuf,
    pub(crate) next_job_id: u32,
    /// GPU indices that scheduler is allowed to use (None = all GPUs)
    pub(crate) allowed_gpu_indices: Option<Vec<u32>>,
    /// Strategy for selecting which available GPU indices to assign to a job.
    #[serde(skip)]
    pub(crate) gpu_allocation_strategy: GpuAllocationStrategy,
    /// When true, GPU memory and host memory share a single pool (e.g. Apple Silicon unified memory).
    #[serde(skip)]
    pub(crate) unified_memory: bool,
    /// Index of job IDs by username for fast dependency resolution
    /// Maps username -> sorted list of job IDs (ascending order)
    #[serde(skip)]
    pub(crate) user_jobs_index: HashMap<CompactString, Vec<u32>>,
    /// Index of job IDs by state for faster state filtering.
    /// Maps state -> sorted list of job IDs (ascending order)
    #[serde(skip)]
    pub(crate) state_jobs_index: HashMap<JobState, Vec<u32>>,
    /// Index of job IDs by project for fast project filtering.
    /// Maps project -> sorted list of job IDs (ascending order)
    #[serde(skip)]
    pub(crate) project_jobs_index: HashMap<CompactString, Vec<u32>>,
    /// Reverse dependency graph for fast dependent lookup
    /// Maps dependency job ID -> sorted list of dependent job IDs
    #[serde(skip)]
    pub(crate) dependents_graph: HashMap<u32, Vec<u32>>,
    /// Runtime dependency state aligned with job IDs (job_id - 1).
    #[serde(skip)]
    pub(crate) dependency_runtimes: Vec<DependencyRuntime>,
    /// Heap of queued jobs whose dependencies are already satisfied.
    #[serde(skip)]
    pub(crate) ready_heap: BinaryHeap<ReadyEntry>,
    /// Index of running job counts by group_id for O(1) group concurrency checks
    /// Maps group_id -> count of running jobs in that group
    #[serde(skip)]
    pub(crate) group_running_count: HashMap<uuid::Uuid, usize>,
    /// Per-user / per-project running usage for O(1) quota checks.
    #[serde(skip)]
    pub(crate) quota_usage: crate::core::quota::QuotaUsageIndex,
    /// Per-user decayed historical GPU-time usage for fair-share scheduling.
    /// Maps username -> FairShareUsage. Persisted so fairness survives restarts
    /// and independent of job-history retention.
    #[serde(default)]
    pub(crate) fair_share_usage: HashMap<CompactString, FairShareUsage>,
    /// Quota baseline loaded from `gflow.toml` (runtime config, not persisted).
    #[serde(skip)]
    pub(crate) quota_baseline: crate::config::QuotaConfig,
    /// Runtime quota overrides set via `gctl quota`. Persisted so they survive
    /// restarts; merged over `quota_baseline` field-wise.
    #[serde(default)]
    #[serde(skip_serializing_if = "crate::config::QuotaConfig::is_empty")]
    pub(crate) quota_overrides: crate::config::QuotaConfig,
    /// Whether fair-share reordering influences scheduling (runtime config).
    #[serde(skip)]
    pub(crate) fair_share_enabled: bool,
    /// Half-life (seconds) for fair-share usage decay (runtime config).
    #[serde(skip)]
    pub(crate) fair_share_half_life_secs: f64,
    /// GPU reservations
    pub reservations: Vec<GpuReservation>,
    /// Next reservation ID
    pub next_reservation_id: u32,
}

#[cfg(test)]
mod tests;
