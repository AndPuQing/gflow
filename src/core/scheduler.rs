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
mod tests {
    use super::*;
    use crate::core::job::scheduling::{Decision, QuotaResource};
    use crate::core::job::JobBuilder;
    use serde::Serialize;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use uuid::Uuid;

    /// Mock executor for testing
    struct MockExecutor {
        executions: Arc<Mutex<Vec<Job>>>,
        should_fail: bool,
    }

    impl Executor for MockExecutor {
        fn execute(&self, job: &Job) -> anyhow::Result<()> {
            if self.should_fail {
                anyhow::bail!("Mock execution failed")
            } else {
                self.executions.lock().unwrap().push(job.clone());
                Ok(())
            }
        }
    }

    fn create_test_scheduler() -> Scheduler {
        let executor = Box::new(MockExecutor {
            executions: Arc::new(Mutex::new(Vec::new())),
            should_fail: false,
        });

        SchedulerBuilder::new()
            .with_executor(executor)
            .with_state_path(PathBuf::from("/tmp/test.json"))
            .with_total_memory_mb(16 * 1024)
            .build()
    }

    #[test]
    fn test_deserialize_legacy_jobs_map_msgpack_int_keys() {
        #[derive(Serialize)]
        struct LegacySchedulerState {
            version: u32,
            jobs: HashMap<u32, Job>,
            state_path: PathBuf,
            next_job_id: u32,
            allowed_gpu_indices: Option<Vec<u32>>,
            reservations: Vec<GpuReservation>,
            next_reservation_id: u32,
        }

        let mut jobs = HashMap::new();
        let mut job = JobBuilder::new().command("echo hi").gpus(1).build();
        job.id = 1;
        jobs.insert(1, job);

        let legacy = LegacySchedulerState {
            version: crate::core::migrations::CURRENT_VERSION,
            jobs,
            state_path: PathBuf::from("state.json"),
            next_job_id: 2,
            allowed_gpu_indices: None,
            reservations: Vec::new(),
            next_reservation_id: 1,
        };

        let bytes = rmp_serde::to_vec_named(&legacy).unwrap();
        let scheduler: Scheduler = rmp_serde::from_slice(&bytes).unwrap();

        assert_eq!(scheduler.job_specs.len(), 1);
        assert_eq!(scheduler.job_runtimes.len(), 1);
        let cmd = scheduler
            .get_job_spec(1)
            .unwrap()
            .command
            .as_ref()
            .map(|s| s.as_str());
        assert_eq!(cmd, Some("echo hi"));
    }

    #[test]
    fn test_deserialize_legacy_scheduler_seq_msgpack_v2() {
        // Old state.msgpack layout (array of 5):
        // (version, jobs, state_path, next_job_id, allowed_gpu_indices)
        let mut job = JobBuilder::new().command("echo hi").gpus(1).build();
        job.id = 1;
        let jobs = vec![job];

        let legacy = (
            2u32,
            jobs,
            PathBuf::from("/home/happy/.local/share/gflow/state.json"),
            2u32,
            Option::<Vec<u32>>::None,
        );

        // Default rmp-serde encoding (array) matches what old gflowd wrote.
        let bytes = rmp_serde::to_vec(&legacy).unwrap();
        let scheduler: Scheduler = rmp_serde::from_slice(&bytes).unwrap();

        assert_eq!(scheduler.job_specs.len(), 1);
        assert_eq!(scheduler.job_runtimes.len(), 1);
        let cmd = scheduler
            .get_job_spec(1)
            .unwrap()
            .command
            .as_ref()
            .map(|s| s.as_str());
        assert_eq!(cmd, Some("echo hi"));
    }

    fn create_test_job(username: &str) -> Job {
        JobBuilder::new()
            .submitted_by(username.to_string())
            .run_dir("/tmp")
            .build()
    }

    #[test]
    fn test_submit_job() {
        let mut scheduler = create_test_scheduler();
        let job = create_test_job("test");

        let (job_id, run_name) = scheduler.submit_job(job);
        assert_eq!(job_id, 1);
        assert_eq!(run_name, "gjob-1");
        assert!(scheduler.job_exists(1));
        assert_eq!(scheduler.get_job(1).unwrap().state, JobState::Queued);
    }

    #[test]
    fn off_hours_jobs_wait_for_time_and_yield_scheduling_priority() {
        let time_limit = Duration::from_secs(3600);
        for fair_share in [false, true] {
            let mut scheduler = SchedulerBuilder::new()
                .with_total_memory_mb(1024)
                .with_fair_share(fair_share, DEFAULT_FAIR_SHARE_HALF_LIFE_SECS)
                .build();
            let (off_hours_id, _) = scheduler.submit_job(
                JobBuilder::new()
                    .off_hours(true)
                    .time_limit(time_limit)
                    .memory_limit_mb(1024)
                    .priority(u8::MAX)
                    .build(),
            );

            for remaining in [None, Some(time_limit - Duration::from_secs(1))] {
                assert!(scheduler
                    .prepare_jobs_for_execution_with_off_hours(remaining)
                    .is_empty());
                let job = scheduler.get_job(off_hours_id).unwrap();
                assert_eq!(job.state, JobState::Queued);
                assert_eq!(
                    job.reason.as_deref(),
                    Some(&JobStateReason::WaitingForOffHours)
                );
            }

            let regular_job = JobBuilder::new().memory_limit_mb(1024).priority(0).build();
            let (regular_id, _) = scheduler.submit_job(regular_job.clone());
            let prepared = scheduler.prepare_jobs_for_execution_with_off_hours(Some(time_limit));
            assert_eq!(prepared.len(), 1);
            assert_eq!(prepared[0].id, regular_id);
            scheduler.finish_job(regular_id).unwrap();

            let prepared = scheduler.prepare_jobs_for_execution_with_off_hours(Some(time_limit));
            assert_eq!(prepared.len(), 1);
            assert_eq!(prepared[0].id, off_hours_id);

            let (next_regular_id, _) = scheduler.submit_job(regular_job);
            assert!(scheduler.prepare_jobs_for_execution().is_empty());
            assert_eq!(
                scheduler.get_job(off_hours_id).unwrap().state,
                JobState::Running
            );
            assert_eq!(
                scheduler.get_job(next_regular_id).unwrap().state,
                JobState::Queued
            );
        }
    }

    #[test]
    fn test_submit_job_with_future_begin_time_stays_queued() {
        let mut scheduler = create_test_scheduler();
        let job = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .scheduled_at(SystemTime::now() + Duration::from_secs(3600))
            .build();

        let (job_id, _) = scheduler.submit_job(job);

        // The job is queued but waiting for its begin time (reason "BeginTime").
        assert_eq!(scheduler.get_job(job_id).unwrap().state, JobState::Queued);
        assert_eq!(
            scheduler.get_job(job_id).and_then(|j| j.reason.map(|r| *r)),
            Some(JobStateReason::WaitingForStartTime)
        );

        // It must not be scheduled while the begin time is in the future.
        let to_execute = scheduler.prepare_jobs_for_execution();
        assert!(to_execute.is_empty());
        assert_eq!(scheduler.get_job(job_id).unwrap().state, JobState::Queued);
        assert!(scheduler.release_due_scheduled_jobs().is_empty());
    }

    #[test]
    fn test_begin_time_in_past_runs_immediately() {
        let mut scheduler = create_test_scheduler();
        let job = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .scheduled_at(SystemTime::now() - Duration::from_secs(60))
            .build();

        let (job_id, _) = scheduler.submit_job(job);

        let to_execute = scheduler.prepare_jobs_for_execution();
        assert_eq!(to_execute.len(), 1);
        assert_eq!(to_execute[0].id, job_id);
    }

    #[test]
    fn test_delayed_release_releases_job_at_begin_time() {
        let mut scheduler = create_test_scheduler();
        let job = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .build();
        let (job_id, _) = scheduler.submit_job(job);
        assert!(scheduler.hold_job(job_id));

        // Release deferred to ~50ms in the future: queued now, not runnable yet.
        let at = SystemTime::now() + Duration::from_millis(50);
        assert!(scheduler.release_job_at(job_id, at));
        assert_eq!(scheduler.get_job(job_id).unwrap().state, JobState::Queued);
        assert_eq!(
            scheduler.get_job(job_id).and_then(|j| j.reason.map(|r| *r)),
            Some(JobStateReason::WaitingForStartTime)
        );
        assert!(scheduler.prepare_jobs_for_execution().is_empty());

        // Once the begin time arrives, the monitor-style release makes it runnable.
        std::thread::sleep(Duration::from_millis(200));
        let released = scheduler.release_due_scheduled_jobs();
        assert_eq!(released, vec![job_id]);
        assert_eq!(scheduler.get_job(job_id).unwrap().reason, None);

        let to_execute = scheduler.prepare_jobs_for_execution();
        assert_eq!(to_execute.len(), 1);
        assert_eq!(to_execute[0].id, job_id);
    }

    #[test]
    fn test_next_scheduled_begin_time() {
        let mut scheduler = create_test_scheduler();

        // No scheduled jobs -> no deadline.
        assert_eq!(scheduler.next_scheduled_begin_time(), None);

        let late = SystemTime::now() + Duration::from_secs(7200);
        let early = SystemTime::now() + Duration::from_secs(60);
        let (late_id, _) = scheduler.submit_job(
            JobBuilder::new()
                .submitted_by("test")
                .run_dir("/tmp")
                .scheduled_at(late)
                .build(),
        );
        let (early_id, _) = scheduler.submit_job(
            JobBuilder::new()
                .submitted_by("test")
                .run_dir("/tmp")
                .scheduled_at(early)
                .build(),
        );

        // The earliest begin time wins.
        assert_eq!(scheduler.next_scheduled_begin_time(), Some(early));

        // Jobs no longer waiting on their begin time stop contributing a
        // deadline (cancelled here; released jobs behave the same way).
        scheduler.cancel_job(early_id, None);
        assert_eq!(scheduler.next_scheduled_begin_time(), Some(late));
        scheduler.cancel_job(late_id, None);
        assert_eq!(scheduler.next_scheduled_begin_time(), None);
    }

    #[test]
    fn test_scheduling_options_persist_through_serde_roundtrip() {
        let at = SystemTime::now() + Duration::from_secs(3600);
        let job = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .scheduled_at(at)
            .off_hours(true)
            .build();

        let json = serde_json::to_string(&job).unwrap();
        let deserialized: Job = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.scheduled_at, Some(at));
        assert!(deserialized.off_hours);

        let mut scheduler = create_test_scheduler();
        let (job_id, _) = scheduler.submit_job(job);
        let saved = rmp_serde::to_vec_named(&scheduler).unwrap();
        let loaded: Scheduler = rmp_serde::from_slice(&saved).unwrap();
        assert!(loaded.get_job(job_id).unwrap().off_hours);

        // Old persisted state without the field still deserializes.
        let old = r#"{"id":1,"gpus":0,"run_dir":"/tmp","priority":10,"submitted_by":"test","state":"Queued"}"#;
        let legacy: Job = serde_json::from_str(old).unwrap();
        assert_eq!(legacy.scheduled_at, None);
        assert!(!legacy.off_hours);
    }

    #[test]
    fn test_submit_job_sets_waiting_for_dependency_reason() {
        let mut scheduler = create_test_scheduler();

        let parent = create_test_job("test");
        let (parent_id, _) = scheduler.submit_job(parent);

        let child = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .depends_on_ids(vec![parent_id])
            .build();
        let (child_id, _) = scheduler.submit_job(child);

        assert_eq!(
            scheduler
                .get_job(child_id)
                .and_then(|j| j.reason.map(|r| *r)),
            Some(JobStateReason::WaitingForDependency)
        );
    }
    #[test]
    fn test_dependency_update_refresh_uses_wavefront_for_deep_queued_chain() {
        let mut scheduler = create_test_scheduler();

        let job_a = create_test_job("test");
        let (job_a_id, _) = scheduler.submit_job(job_a);

        let job_b = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .depends_on_ids(vec![job_a_id])
            .build();
        let (job_b_id, _) = scheduler.submit_job(job_b);

        let job_c = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .depends_on_ids(vec![job_b_id])
            .build();
        let (job_c_id, _) = scheduler.submit_job(job_c);

        let initial_epoch_c = scheduler
            .dependency_runtime(job_c_id)
            .map(|dep_rt| dep_rt.ready_epoch)
            .unwrap();

        let job_b_idx = (job_b_id - 1) as usize;
        scheduler.job_specs[job_b_idx].depends_on = None;
        scheduler.job_specs[job_b_idx].depends_on_ids.clear();
        scheduler.replace_job_dependencies(job_b_id, vec![job_a_id], vec![]);

        assert_eq!(
            scheduler
                .get_job(job_b_id)
                .and_then(|j| j.reason.map(|r| *r)),
            None
        );
        assert_eq!(
            scheduler
                .dependency_runtime(job_c_id)
                .map(|dep_rt| dep_rt.ready_epoch)
                .unwrap(),
            initial_epoch_c + 1
        );
        assert_eq!(
            scheduler
                .get_job(job_c_id)
                .and_then(|j| j.reason.map(|r| *r)),
            Some(JobStateReason::WaitingForDependency)
        );
    }

    #[test]
    fn test_terminal_dependency_propagation_keeps_ready_entry_valid() {
        let mut scheduler = create_test_scheduler();

        let parent = create_test_job("test");
        let (parent_id, _) = scheduler.submit_job(parent);

        let child = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .depends_on_ids(vec![parent_id])
            .build();
        let (child_id, _) = scheduler.submit_job(child);

        scheduler.transition_job_state(parent_id, JobState::Running, None);
        scheduler.finish_job(parent_id);

        let prepared = scheduler.prepare_jobs_for_execution();
        assert_eq!(prepared.len(), 1);
        assert_eq!(prepared[0].id, child_id);
        assert_eq!(
            scheduler.get_job(child_id).map(|j| j.state),
            Some(JobState::Running)
        );
    }

    #[test]
    fn test_wavefront_refresh_requeues_already_ready_any_mode_job() {
        let mut scheduler = create_test_scheduler();

        let job_b_parent = create_test_job("test");
        let (job_b_parent_id, _) = scheduler.submit_job(job_b_parent);

        let job_b = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .depends_on_ids(vec![job_b_parent_id])
            .build();
        let (job_b_id, _) = scheduler.submit_job(job_b);

        let job_x = create_test_job("test");
        let (job_x_id, _) = scheduler.submit_job(job_x);
        scheduler.transition_job_state(job_x_id, JobState::Running, None);
        scheduler.finish_job(job_x_id);

        let job_d = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .depends_on_ids(vec![job_b_id, job_x_id])
            .dependency_mode(Some(DependencyMode::Any))
            .build();
        let (job_d_id, _) = scheduler.submit_job(job_d);

        assert_eq!(
            scheduler
                .dependency_runtime(job_d_id)
                .map(|dep_rt| dep_rt.deps_satisfied),
            Some(true)
        );

        let job_b_idx = (job_b_id - 1) as usize;
        scheduler.job_specs[job_b_idx].depends_on = None;
        scheduler.job_specs[job_b_idx].depends_on_ids.clear();
        scheduler.replace_job_dependencies(job_b_id, vec![job_b_parent_id], vec![]);

        let prepared = scheduler.prepare_jobs_for_execution();
        assert!(prepared.iter().any(|job| job.id == job_d_id));
    }

    #[test]
    fn test_gpu_allocation_strategy_sequential_uses_lowest_indices_first() {
        let mut scheduler = create_test_scheduler();
        scheduler.set_gpu_allocation_strategy(GpuAllocationStrategy::Sequential);

        for i in 0..4 {
            scheduler.gpu_slots.insert(
                format!("GPU-{}", i),
                GPUSlot {
                    index: i,
                    available: true,
                    total_memory_mb: None,
                    reason: None,
                },
            );
        }

        scheduler.gpu_topology = GpuTopology::discover(4, |i, j| {
            use crate::core::gpu_allocation::GpuLink;
            if (i, j) == (2, 3) {
                GpuLink::NvLink
            } else {
                GpuLink::System
            }
        });
        let job = JobBuilder::new()
            .submitted_by("alice")
            .run_dir("/tmp")
            .gpus(2)
            .build();
        let (job_id, _) = scheduler.submit_job(job);

        let prepared = scheduler.prepare_jobs_for_execution();
        assert_eq!(prepared.len(), 1);
        assert_eq!(prepared[0].id, job_id);
        assert_eq!(
            scheduler.get_job(job_id).and_then(|j| j.gpu_ids),
            Some(GpuIds::from_iter([0, 1]))
        );
    }

    #[test]
    fn topology_only_ranks_eligible_gpus_and_updates_occupancy_in_the_same_pass() {
        use crate::core::gpu_allocation::GpuLink;
        use crate::core::reservation::GpuSpec;
        let mut scheduler = create_test_scheduler();
        for index in 0..8 {
            scheduler.gpu_slots.insert(
                format!("GPU-{index}"),
                GPUSlot {
                    index,
                    available: index != 1,
                    total_memory_mb: Some(if index == 3 { 1024 } else { 8192 }),
                    reason: None,
                },
            );
        }
        scheduler.set_allowed_gpu_indices(Some((1..8).collect()));
        scheduler.reservations.push(GpuReservation {
            id: 1,
            user: "bob".into(),
            gpu_spec: GpuSpec::Indices(vec![2]),
            start_time: SystemTime::now() - Duration::from_secs(60),
            duration: Duration::from_secs(3600),
            status: ReservationStatus::Active,
            created_at: SystemTime::now() - Duration::from_secs(120),
            cancelled_at: None,
        });
        scheduler.gpu_topology = GpuTopology::discover(8, |i, j| match (i, j) {
            (0..=3, _) => GpuLink::NvLink,
            (5, 7) => GpuLink::SingleSwitch,
            _ => GpuLink::System,
        });
        for shared in [true, false] {
            scheduler.submit_job(
                JobBuilder::new()
                    .submitted_by("alice")
                    .run_dir("/tmp")
                    .gpus(2)
                    .shared(shared)
                    .gpu_memory_limit_mb(shared.then_some(4096))
                    .build(),
            );
        }
        let prepared = scheduler.prepare_jobs_for_execution();
        assert_eq!(prepared.len(), 2);
        assert_eq!(prepared[0].gpu_ids, Some(GpuIds::from_iter([5, 7])));
        assert_eq!(prepared[1].gpu_ids, Some(GpuIds::from_iter([3, 4])));
    }

    #[test]
    fn test_shared_jobs_can_share_same_gpu() {
        let mut scheduler = create_test_scheduler();
        scheduler.gpu_slots.insert(
            "GPU-0".to_string(),
            GPUSlot {
                index: 0,
                available: true,
                total_memory_mb: None,
                reason: None,
            },
        );

        let job_a = JobBuilder::new()
            .submitted_by("alice")
            .run_dir("/tmp")
            .gpus(1)
            .shared(true)
            .build();
        let (job_a_id, _) = scheduler.submit_job(job_a);

        let prepared_a = scheduler.prepare_jobs_for_execution();
        assert_eq!(prepared_a.len(), 1);
        assert_eq!(prepared_a[0].id, job_a_id);
        assert_eq!(
            scheduler.get_job(job_a_id).and_then(|j| j.gpu_ids),
            Some(GpuIds::from_iter([0]))
        );

        let job_b = JobBuilder::new()
            .submitted_by("alice")
            .run_dir("/tmp")
            .gpus(1)
            .shared(true)
            .build();
        let (job_b_id, _) = scheduler.submit_job(job_b);

        let prepared_b = scheduler.prepare_jobs_for_execution();
        assert_eq!(prepared_b.len(), 1);
        assert_eq!(prepared_b[0].id, job_b_id);
        assert_eq!(
            scheduler.get_job(job_b_id).and_then(|j| j.gpu_ids),
            Some(GpuIds::from_iter([0]))
        );
    }

    #[test]
    fn test_exclusive_job_waits_when_shared_job_is_running() {
        let mut scheduler = create_test_scheduler();
        scheduler.gpu_slots.insert(
            "GPU-0".to_string(),
            GPUSlot {
                index: 0,
                available: true,
                total_memory_mb: None,
                reason: None,
            },
        );

        let shared_job = JobBuilder::new()
            .submitted_by("alice")
            .run_dir("/tmp")
            .gpus(1)
            .shared(true)
            .build();
        let (shared_job_id, _) = scheduler.submit_job(shared_job);
        scheduler.prepare_jobs_for_execution();

        let exclusive_job = JobBuilder::new()
            .submitted_by("alice")
            .run_dir("/tmp")
            .gpus(1)
            .build();
        let (exclusive_job_id, _) = scheduler.submit_job(exclusive_job);

        let prepared = scheduler.prepare_jobs_for_execution();
        assert!(prepared.is_empty());
        assert_eq!(
            scheduler.get_job(exclusive_job_id).map(|j| j.state),
            Some(JobState::Queued)
        );
        assert_eq!(
            scheduler
                .get_job(exclusive_job_id)
                .and_then(|j| j.reason.map(|r| *r)),
            Some(JobStateReason::WaitingForGpu)
        );

        scheduler.finish_job(shared_job_id);
        let prepared_after_finish = scheduler.prepare_jobs_for_execution();
        assert_eq!(prepared_after_finish.len(), 1);
        assert_eq!(prepared_after_finish[0].id, exclusive_job_id);
        assert_eq!(scheduler.get_job(exclusive_job_id).unwrap().reason, None);
    }

    // ===== Fair-share scheduling tests =====

    fn create_single_gpu_scheduler() -> Scheduler {
        let mut scheduler = create_test_scheduler();
        scheduler.gpu_slots.insert(
            "GPU-0".to_string(),
            GPUSlot {
                index: 0,
                available: true,
                total_memory_mb: None,
                reason: None,
            },
        );
        scheduler
    }

    fn gpu_job(username: &str, priority: u8) -> Job {
        JobBuilder::new()
            .submitted_by(username.to_string())
            .run_dir("/tmp")
            .gpus(1)
            .priority(priority)
            .build()
    }

    #[test]
    fn gpu_diagnosis_distinguishes_capacity_busy_and_per_device_vram() {
        let mut scheduler = create_single_gpu_scheduler();
        let slot = scheduler.gpu_slots.values_mut().next().unwrap();
        slot.total_memory_mb = Some(8192);
        let first = JobBuilder::new()
            .gpus(1)
            .shared(true)
            .gpu_memory_limit_mb(6144)
            .priority(100)
            .build();
        scheduler.submit_job(first);
        let busy = scheduler.submit_job(gpu_job("alice", 60)).0;
        let vram = scheduler
            .submit_job(
                JobBuilder::new()
                    .gpus(1)
                    .shared(true)
                    .gpu_memory_limit_mb(4096)
                    .build(),
            )
            .0;
        let over = scheduler.submit_job(JobBuilder::new().gpus(2).build()).0;
        let jobs = scheduler.prepare_jobs_for_execution();
        assert_eq!(jobs.len(), 1);
        let decision = |id| scheduler.get_job(id).unwrap().scheduling.unwrap().decision;
        assert_eq!(
            decision(busy),
            Decision::InsufficientGpus {
                requested: 1,
                available: 0
            }
        );
        assert_eq!(
            decision(vram),
            Decision::InsufficientVram {
                requested_mb: 4096,
                available_mb: 2048
            }
        );
        assert_eq!(
            decision(over),
            Decision::ExceedsCapacity {
                requested: 2,
                enabled: 1
            }
        );
        scheduler.set_allowed_gpu_indices(Some(vec![]));
        assert!(scheduler.prepare_jobs_for_execution().is_empty());
        assert_eq!(
            scheduler
                .get_job(busy)
                .unwrap()
                .scheduling
                .unwrap()
                .decision,
            Decision::ExceedsCapacity {
                requested: 1,
                enabled: 0
            }
        );
    }

    #[test]
    fn decision_uses_first_actual_gate_and_expires_on_transition() {
        let mut s = create_single_gpu_scheduler();
        let group = Uuid::new_v4();
        let grouped = || {
            JobBuilder::new()
                .gpus(1)
                .group_id_uuid(Some(group))
                .max_concurrent(Some(1))
        };
        s.quota_baseline.default_user.max_running_jobs = Some(1);
        let first = s
            .submit_job(grouped().priority(99).memory_limit_mb(4096).build())
            .0;
        let ram = s.submit_job(grouped().memory_limit_mb(16384).build()).0;
        let limit = s.submit_job(grouped().build()).0;
        let quota = s.submit_job(JobBuilder::new().gpus(1).build()).0;
        assert_eq!(s.prepare_jobs_for_execution()[0].id, first);
        let decision = |id| s.get_job(id).unwrap().scheduling.unwrap().decision;
        assert_eq!(
            decision(ram),
            Decision::InsufficientRam {
                requested_mb: 16384,
                available_mb: 12288
            }
        );
        assert_eq!(
            decision(limit),
            Decision::GroupLimit {
                running: 1,
                limit: 1
            }
        );
        assert_eq!(
            decision(quota),
            Decision::QuotaReached {
                scope: crate::core::quota::QuotaScope::User,
                resource: QuotaResource::Jobs,
                used: 1,
                requested: 1,
                limit: 1
            }
        );
        s.hold_job(ram);
        assert_eq!(
            s.get_job(ram).unwrap().scheduling.unwrap().decision,
            Decision::Held
        );
        s.release_job(ram);
        assert!(s.get_job(ram).unwrap().scheduling.is_none());
        s.finish_job(first);
        assert!(s.get_job(first).unwrap().scheduling.is_none());
    }

    #[test]
    fn scheduling_is_read_only_and_recomputed_after_dependency_changes() {
        let mut s = create_single_gpu_scheduler();
        let first = s.submit_job(gpu_job("alice", 100)).0;
        let next = s
            .submit_job(JobBuilder::new().depends_on(first).gpus(1).build())
            .0;
        let waiting = s.get_job(next).unwrap();
        assert_eq!(
            waiting.scheduling.as_ref().unwrap().decision,
            Decision::Dependency {
                job_id: Some(first)
            }
        );
        let mut wire = serde_json::to_value(&waiting).unwrap();
        wire["scheduling"]["summary"] = "forged".into();
        let mut submitted: Job = serde_json::from_value(wire).unwrap();
        assert_eq!(
            submitted.scheduling.as_ref().unwrap().decision.to_string(),
            "After #1"
        );
        submitted.depends_on = None;
        let new_id = s.submit_job(submitted).0;
        assert!(s.get_job(new_id).unwrap().scheduling.is_none());
        let snapshot = rmp_serde::to_vec_named(&s).unwrap();
        for _ in 0..3 {
            let _ = s.jobs_as_vec();
            let _ = s.get_job(next);
        }
        assert_eq!(snapshot, rmp_serde::to_vec_named(&s).unwrap());
        assert_eq!(s.prepare_jobs_for_execution()[0].id, first);
        s.finish_job(first);
        assert!(s.get_job(next).unwrap().scheduling.is_none());
        assert_eq!(s.prepare_jobs_for_execution()[0].id, next);
    }

    #[test]
    fn test_fair_share_schedules_lower_usage_user_first() {
        let mut scheduler = create_single_gpu_scheduler();
        let now = current_unix_secs();
        scheduler.fair_share_usage.insert(
            "alice".into(),
            FairShareUsage {
                usage: 1_000_000.0,
                last_update: now,
            },
        );

        // Alice submits first, so FIFO alone would favor her.
        let (alice_id, _) = scheduler.submit_job(gpu_job("alice", 0));
        let (bob_id, _) = scheduler.submit_job(gpu_job("bob", 0));

        let prepared = scheduler.prepare_jobs_for_execution();
        assert_eq!(prepared.len(), 1);
        let bob_rank = prepared[0].scheduling.as_ref().unwrap().rank.unwrap();
        let alice_rank = scheduler
            .get_job(alice_id)
            .unwrap()
            .scheduling
            .unwrap()
            .rank
            .unwrap();
        assert_eq!((bob_rank.position, alice_rank.position), (1, 2));
        assert!(bob_rank.fair_share_score > alice_rank.fair_share_score);
        assert_eq!(
            prepared[0].id, bob_id,
            "underserved user should win the only GPU"
        );
        assert_eq!(
            scheduler.get_job(alice_id).map(|j| j.state),
            Some(JobState::Queued)
        );
    }

    #[test]
    fn test_fair_share_priority_band_dominates_usage() {
        let mut scheduler = create_single_gpu_scheduler();
        let now = current_unix_secs();
        scheduler.fair_share_usage.insert(
            "alice".into(),
            FairShareUsage {
                usage: 1_000_000.0,
                last_update: now,
            },
        );

        // Bob is underserved but low priority; Alice is a heavy user but high priority.
        let (bob_id, _) = scheduler.submit_job(gpu_job("bob", 0));
        let (alice_id, _) = scheduler.submit_job(gpu_job("alice", 10));

        let prepared = scheduler.prepare_jobs_for_execution();
        assert_eq!(prepared.len(), 1);
        assert_eq!(
            prepared[0].id, alice_id,
            "priority band must dominate fair-share"
        );
        assert_eq!(
            scheduler.get_job(bob_id).map(|j| j.state),
            Some(JobState::Queued)
        );
    }

    #[test]
    fn test_fair_share_disabled_falls_back_to_fifo() {
        let mut scheduler = create_single_gpu_scheduler();
        scheduler.fair_share_enabled = false;
        let now = current_unix_secs();
        scheduler.fair_share_usage.insert(
            "alice".into(),
            FairShareUsage {
                usage: 1_000_000.0,
                last_update: now,
            },
        );

        let (alice_id, _) = scheduler.submit_job(gpu_job("alice", 0));
        let (_bob_id, _) = scheduler.submit_job(gpu_job("bob", 0));

        let prepared = scheduler.prepare_jobs_for_execution();
        assert_eq!(prepared.len(), 1);
        assert_eq!(
            prepared[0].id, alice_id,
            "disabled fair-share keeps FIFO order"
        );
    }

    #[test]
    fn test_fair_share_factors_rank_underserved_higher() {
        let mut scheduler = create_test_scheduler();
        let now = current_unix_secs();
        scheduler.fair_share_usage.insert(
            "alice".into(),
            FairShareUsage {
                usage: 3000.0,
                last_update: now,
            },
        );
        scheduler.fair_share_usage.insert(
            "bob".into(),
            FairShareUsage {
                usage: 1000.0,
                last_update: now,
            },
        );

        let factors = scheduler.fair_share_factors(now);
        let alice = factors.get("alice").copied().unwrap();
        let bob = factors.get("bob").copied().unwrap();
        assert!(
            bob > alice,
            "lower usage => higher factor (bob {bob} > alice {alice})"
        );
        // Bob is below his fair share (> 0.5), Alice is above hers (< 0.5).
        assert!(bob > 0.5);
        assert!(alice < 0.5);
    }

    #[test]
    fn test_fair_share_usage_decays_with_half_life() {
        let usage = FairShareUsage {
            usage: 1000.0,
            last_update: 0,
        };
        let half_life = 3600.0;
        assert!((usage.decayed_to(0, half_life) - 1000.0).abs() < 1e-9);
        assert!((usage.decayed_to(3600, half_life) - 500.0).abs() < 1e-9);
        assert!((usage.decayed_to(7200, half_life) - 250.0).abs() < 1e-9);
        // Time going backwards must not increase usage.
        assert!((usage.decayed_to(-100, half_life) - 1000.0).abs() < 1e-9);
    }

    #[test]
    fn test_terminal_job_credits_fair_share_usage() {
        let mut scheduler = create_single_gpu_scheduler();
        let (job_id, _) = scheduler.submit_job(gpu_job("alice", 0));

        let prepared = scheduler.prepare_jobs_for_execution();
        assert_eq!(prepared.len(), 1);

        // Backdate the start so the credited GPU-time is deterministic.
        scheduler.job_runtimes[(job_id - 1) as usize].started_at =
            Some(std::time::SystemTime::now() - std::time::Duration::from_secs(100));

        scheduler.finish_job(job_id);

        let usage = scheduler.fair_share_usage.get("alice").copied().unwrap();
        // 1 GPU * ~100s runtime.
        assert!(
            (99.0..=101.0).contains(&usage.usage),
            "expected ~100 GPU-seconds, got {}",
            usage.usage
        );
    }

    #[test]
    fn test_cancelled_queued_job_credits_no_usage() {
        let mut scheduler = create_test_scheduler();
        let (job_id, _) = scheduler.submit_job(gpu_job("alice", 0));

        // Cancel while still queued (never ran).
        scheduler.cancel_job(job_id, None);

        assert!(!scheduler.fair_share_usage.contains_key("alice"));
    }

    #[test]
    fn test_fair_share_usage_persists_through_serde_roundtrip() {
        let mut scheduler = create_test_scheduler();
        scheduler.fair_share_usage.insert(
            "alice".into(),
            FairShareUsage {
                usage: 1234.5,
                last_update: 42,
            },
        );

        let json = serde_json::to_string(&scheduler).unwrap();
        let restored: Scheduler = serde_json::from_str(&json).unwrap();

        assert_eq!(
            restored.fair_share_usage.get("alice").copied(),
            Some(FairShareUsage {
                usage: 1234.5,
                last_update: 42,
            })
        );
    }

    #[test]
    fn test_shared_job_can_still_schedule_after_one_shared_job_finishes() {
        let mut scheduler = create_test_scheduler();
        scheduler.gpu_slots.insert(
            "GPU-0".to_string(),
            GPUSlot {
                index: 0,
                available: true,
                total_memory_mb: None,
                reason: None,
            },
        );

        let job_a = JobBuilder::new()
            .submitted_by("alice")
            .run_dir("/tmp")
            .gpus(1)
            .shared(true)
            .build();
        let (job_a_id, _) = scheduler.submit_job(job_a);

        let job_b = JobBuilder::new()
            .submitted_by("alice")
            .run_dir("/tmp")
            .gpus(1)
            .shared(true)
            .build();
        let (job_b_id, _) = scheduler.submit_job(job_b);

        let prepared = scheduler.prepare_jobs_for_execution();
        assert_eq!(prepared.len(), 2);
        assert_eq!(
            scheduler.get_job(job_b_id).map(|j| j.state),
            Some(JobState::Running)
        );

        scheduler.finish_job(job_a_id);

        let job_c = JobBuilder::new()
            .submitted_by("alice")
            .run_dir("/tmp")
            .gpus(1)
            .shared(true)
            .build();
        let (job_c_id, _) = scheduler.submit_job(job_c);

        let prepared_c = scheduler.prepare_jobs_for_execution();
        assert_eq!(prepared_c.len(), 1);
        assert_eq!(prepared_c[0].id, job_c_id);
        assert_eq!(
            scheduler.get_job(job_c_id).and_then(|j| j.gpu_ids),
            Some(GpuIds::from_iter([0]))
        );
    }

    #[test]
    fn test_shared_jobs_respect_per_gpu_memory_limits() {
        let mut scheduler = create_test_scheduler();
        scheduler.gpu_slots.insert(
            "GPU-0".to_string(),
            GPUSlot {
                index: 0,
                available: true,
                total_memory_mb: Some(10_000),
                reason: None,
            },
        );

        let job_a = JobBuilder::new()
            .submitted_by("alice")
            .run_dir("/tmp")
            .gpus(1)
            .shared(true)
            .gpu_memory_limit_mb(Some(8_000))
            .build();
        scheduler.submit_job(job_a);
        let first = scheduler.prepare_jobs_for_execution();
        assert_eq!(first.len(), 1);

        let job_b = JobBuilder::new()
            .submitted_by("alice")
            .run_dir("/tmp")
            .gpus(1)
            .shared(true)
            .gpu_memory_limit_mb(Some(3_000))
            .build();
        let (job_b_id, _) = scheduler.submit_job(job_b);

        // 8GB + 3GB > 10GB, so second shared job must wait.
        let second = scheduler.prepare_jobs_for_execution();
        assert!(second.is_empty());
        assert_eq!(
            scheduler.get_job(job_b_id).map(|j| j.state),
            Some(JobState::Queued)
        );
    }

    #[test]
    fn test_scheduler_info_includes_gpu_allocation_strategy() {
        let mut scheduler = create_test_scheduler();
        scheduler.set_gpu_allocation_strategy(GpuAllocationStrategy::Random);

        let info = scheduler.info();
        assert_eq!(info.gpu_allocation_strategy, GpuAllocationStrategy::Random);
    }

    #[test]
    fn test_group_running_count_updates_on_run_and_finish() {
        let mut scheduler = create_test_scheduler();
        let group_id = Uuid::new_v4();

        let job = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .group_id_uuid(Some(group_id))
            .max_concurrent(Some(10))
            .build();
        let (job_id, _) = scheduler.submit_job(job);

        let jobs = scheduler.prepare_jobs_for_execution();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, job_id);
        assert_eq!(scheduler.group_running_count.get(&group_id), Some(&1));
        assert!(scheduler
            .state_jobs_index
            .get(&JobState::Running)
            .is_some_and(|v| v.contains(&job_id)));

        scheduler.finish_job(job_id).unwrap();
        assert!(!scheduler.group_running_count.contains_key(&group_id));
        assert!(scheduler
            .state_jobs_index
            .get(&JobState::Finished)
            .is_some_and(|v| v.contains(&job_id)));
    }

    fn quota_test_scheduler() -> Scheduler {
        let mut scheduler = create_test_scheduler();
        scheduler.gpu_slots.insert(
            "GPU-0".to_string(),
            GPUSlot {
                index: 0,
                available: true,
                total_memory_mb: None,
                reason: None,
            },
        );
        scheduler.gpu_slots.insert(
            "GPU-1".to_string(),
            GPUSlot {
                index: 1,
                available: true,
                total_memory_mb: None,
                reason: None,
            },
        );
        scheduler
    }

    #[test]
    fn test_quota_max_running_jobs_gates_scheduling() {
        let mut scheduler = quota_test_scheduler();
        scheduler.set_quota_baseline(crate::config::QuotaConfig {
            default_user: crate::config::QuotaLimits {
                max_running_jobs: Some(1),
                ..Default::default()
            },
            ..Default::default()
        });

        let (job_a, _) = scheduler.submit_job(
            JobBuilder::new()
                .submitted_by("alice")
                .run_dir("/tmp")
                .gpus(1)
                .shared(true)
                .build(),
        );
        let (job_b, _) = scheduler.submit_job(
            JobBuilder::new()
                .submitted_by("alice")
                .run_dir("/tmp")
                .gpus(1)
                .shared(true)
                .build(),
        );

        let prepared = scheduler.prepare_jobs_for_execution();
        assert_eq!(prepared.len(), 1);
        assert_eq!(prepared[0].id, job_a);
        assert_eq!(
            scheduler.get_job(job_b).map(|j| j.state),
            Some(JobState::Queued)
        );
        assert!(matches!(
            scheduler.get_job(job_b).and_then(|j| j.reason).map(|r| *r),
            Some(JobStateReason::WaitingForQuota)
        ));
        assert_eq!(scheduler.quota_user_usage("alice").jobs, 1);

        // Another user is not affected by alice's quota.
        let (job_c, _) = scheduler.submit_job(
            JobBuilder::new()
                .submitted_by("bob")
                .run_dir("/tmp")
                .gpus(1)
                .shared(true)
                .build(),
        );
        let prepared = scheduler.prepare_jobs_for_execution();
        assert_eq!(prepared.len(), 1);
        assert_eq!(prepared[0].id, job_c);

        // Finishing alice's job releases the quota slot for job_b.
        scheduler.finish_job(job_a).unwrap();
        assert_eq!(scheduler.quota_user_usage("alice").jobs, 0);
        let prepared = scheduler.prepare_jobs_for_execution();
        assert_eq!(prepared.len(), 1);
        assert_eq!(prepared[0].id, job_b);
    }

    #[test]
    fn test_quota_max_running_gpus_counts_requested_gpus() {
        let mut scheduler = quota_test_scheduler();
        scheduler.set_quota_baseline(crate::config::QuotaConfig {
            users: [(
                "alice".to_string(),
                crate::config::QuotaLimits {
                    max_running_gpus: Some(1),
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        });

        let (job_a, _) = scheduler.submit_job(
            JobBuilder::new()
                .submitted_by("alice")
                .run_dir("/tmp")
                .gpus(1)
                .shared(true)
                .build(),
        );
        let (job_b, _) = scheduler.submit_job(
            JobBuilder::new()
                .submitted_by("alice")
                .run_dir("/tmp")
                .gpus(1)
                .shared(true)
                .build(),
        );

        let prepared = scheduler.prepare_jobs_for_execution();
        assert_eq!(prepared.len(), 1);
        assert_eq!(prepared[0].id, job_a);
        assert_eq!(scheduler.quota_user_usage("alice").gpus, 1);
        assert_eq!(
            scheduler.get_job(job_b).map(|j| j.state),
            Some(JobState::Queued)
        );
    }

    #[test]
    fn test_quota_project_limits_apply_across_users() {
        let mut scheduler = quota_test_scheduler();
        scheduler.set_quota_baseline(crate::config::QuotaConfig {
            projects: [(
                "cv-team".to_string(),
                crate::config::QuotaLimits {
                    max_running_jobs: Some(1),
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        });

        let (job_a, _) = scheduler.submit_job(
            JobBuilder::new()
                .submitted_by("alice")
                .run_dir("/tmp")
                .gpus(1)
                .shared(true)
                .project(Some("cv-team".to_string()))
                .build(),
        );
        let (job_b, _) = scheduler.submit_job(
            JobBuilder::new()
                .submitted_by("bob")
                .run_dir("/tmp")
                .gpus(1)
                .shared(true)
                .project(Some("cv-team".to_string()))
                .build(),
        );
        // Jobs without a project are not subject to project quotas.
        let (job_c, _) = scheduler.submit_job(
            JobBuilder::new()
                .submitted_by("bob")
                .run_dir("/tmp")
                .gpus(1)
                .shared(true)
                .build(),
        );

        let prepared = scheduler.prepare_jobs_for_execution();
        assert_eq!(prepared.len(), 2);
        let prepared_ids: Vec<u32> = prepared.iter().map(|j| j.id).collect();
        assert!(prepared_ids.contains(&job_a));
        assert!(prepared_ids.contains(&job_c));
        assert_eq!(
            scheduler.get_job(job_b).map(|j| j.state),
            Some(JobState::Queued)
        );
        assert_eq!(scheduler.quota_project_usage("cv-team").jobs, 1);
    }

    #[test]
    fn test_quota_usage_index_rebuilt_from_state() {
        let mut scheduler = quota_test_scheduler();
        let (job_a, _) = scheduler.submit_job(
            JobBuilder::new()
                .submitted_by("alice")
                .run_dir("/tmp")
                .gpus(2)
                .shared(true)
                .project(Some("cv-team".to_string()))
                .build(),
        );
        scheduler.prepare_jobs_for_execution();
        assert_eq!(scheduler.quota_user_usage("alice").gpus, 2);

        // Simulate a daemon restart: indexes are rebuilt from persisted jobs.
        scheduler.rebuild_user_jobs_index();
        assert_eq!(scheduler.quota_user_usage("alice").jobs, 1);
        assert_eq!(scheduler.quota_user_usage("alice").gpus, 2);
        assert_eq!(scheduler.quota_project_usage("cv-team").jobs, 1);

        scheduler.finish_job(job_a).unwrap();
        assert_eq!(scheduler.quota_user_usage("alice").jobs, 0);
        assert_eq!(scheduler.quota_project_usage("cv-team").gpus, 0);
    }

    #[test]
    fn test_quota_overrides_persist_through_serde_roundtrip() {
        let mut scheduler = create_test_scheduler();
        scheduler.set_quota_baseline(crate::config::QuotaConfig {
            default_user: crate::config::QuotaLimits {
                max_running_jobs: Some(4),
                ..Default::default()
            },
            ..Default::default()
        });
        assert!(scheduler.merge_quota_override(
            crate::core::quota::QuotaScope::User,
            Some("alice"),
            &crate::config::QuotaLimits {
                max_running_gpus: Some(8),
                ..Default::default()
            }
        ));
        // Merging empty limits changes nothing.
        assert!(!scheduler.merge_quota_override(
            crate::core::quota::QuotaScope::User,
            Some("alice"),
            &crate::config::QuotaLimits::default()
        ));

        let json = serde_json::to_string(&scheduler).unwrap();
        let restored: Scheduler = serde_json::from_str(&json).unwrap();

        // Overrides survive; the baseline is runtime config and is not persisted.
        assert_eq!(
            restored.quota_overrides().users.get("alice"),
            Some(&crate::config::QuotaLimits {
                max_running_gpus: Some(8),
                ..Default::default()
            })
        );
        assert!(restored.quota_baseline.is_empty());

        // Removing the override clears it.
        let mut restored = restored;
        assert!(restored.remove_quota_override(crate::core::quota::QuotaScope::User, Some("alice")));
        assert!(restored.quota_overrides().is_empty());
    }

    #[test]
    fn test_check_queue_quota_counts_pending_and_bias() {
        let mut scheduler = create_test_scheduler();
        scheduler.set_quota_baseline(crate::config::QuotaConfig {
            default_user: crate::config::QuotaLimits {
                max_queued_jobs: Some(2),
                ..Default::default()
            },
            ..Default::default()
        });

        scheduler.submit_job(
            JobBuilder::new()
                .submitted_by("alice")
                .run_dir("/tmp")
                .build(),
        );
        scheduler.submit_job(
            JobBuilder::new()
                .submitted_by("alice")
                .run_dir("/tmp")
                .build(),
        );

        let no_bias = HashMap::new();
        let violation = scheduler.check_queue_quota("alice", None, &no_bias, &no_bias);
        assert!(violation.is_some());
        assert!(violation.unwrap().contains("2/2"));

        // Other users are unaffected.
        assert!(scheduler
            .check_queue_quota("bob", None, &no_bias, &no_bias)
            .is_none());

        // Batch bias counts jobs accepted earlier in the same batch.
        let mut bias = HashMap::new();
        bias.insert(CompactString::from("carol"), 2);
        assert!(scheduler
            .check_queue_quota("carol", None, &bias, &no_bias)
            .is_some());
    }

    #[test]
    fn test_resolve_dependency_most_recent() {
        let mut scheduler = create_test_scheduler();

        for _i in 0..3 {
            let job = JobBuilder::new()
                .submitted_by("alice")
                .run_dir("/tmp")
                .build();
            scheduler.submit_job(job);
        }

        assert_eq!(scheduler.resolve_dependency("alice", "@"), Some(3));
    }

    #[test]
    fn test_resolve_dependency_offset() {
        let mut scheduler = create_test_scheduler();

        for _i in 0..5 {
            let job = JobBuilder::new()
                .submitted_by("bob")
                .run_dir("/tmp")
                .build();
            scheduler.submit_job(job);
        }

        assert_eq!(scheduler.resolve_dependency("bob", "@~1"), Some(5));
        assert_eq!(scheduler.resolve_dependency("bob", "@~2"), Some(4));
        assert_eq!(scheduler.resolve_dependency("bob", "@~5"), Some(1));
        assert_eq!(scheduler.resolve_dependency("bob", "@~6"), None); // Out of range
    }

    #[test]
    fn test_calculate_time_bonus() {
        // No time limit
        assert_eq!(Scheduler::calculate_time_bonus(&None), 100);

        // 1 minute (very short)
        assert_eq!(
            Scheduler::calculate_time_bonus(&Some(Duration::from_secs(60))),
            299
        );

        // 24 hours (maximum)
        assert_eq!(
            Scheduler::calculate_time_bonus(&Some(Duration::from_secs(24 * 3600))),
            200
        );
    }

    #[test]
    fn test_refresh_available_memory() {
        let mut scheduler = create_test_scheduler();
        let total = scheduler.total_memory_mb;

        // Submit and "run" a job with memory limit
        let job = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .memory_limit_mb(Some(1024))
            .build();
        let (job_id, _) = scheduler.submit_job(job);

        // Transition to Running (so indices stay consistent).
        assert!(scheduler
            .transition_job_state(job_id, JobState::Running, None)
            .unwrap());

        scheduler.refresh_available_memory();
        assert_eq!(scheduler.available_memory_mb, total - 1024);
    }

    #[test]
    fn test_prepare_jobs_refreshes_memory_after_finished_job() {
        let mut scheduler = create_test_scheduler();
        let total = scheduler.total_memory_mb;

        let first_job = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .memory_limit_mb(Some(12 * 1024))
            .build();
        let (first_job_id, _) = scheduler.submit_job(first_job);

        let first_results = scheduler.prepare_jobs_for_execution();
        assert_eq!(first_results.len(), 1);
        assert_eq!(
            scheduler.get_job(first_job_id).unwrap().state,
            JobState::Running
        );
        assert_eq!(scheduler.available_memory_mb, total - 12 * 1024);

        scheduler.finish_job(first_job_id).unwrap();
        assert_eq!(
            scheduler.get_job(first_job_id).unwrap().state,
            JobState::Finished
        );

        let second_job = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .memory_limit_mb(Some(8 * 1024))
            .build();
        let (second_job_id, _) = scheduler.submit_job(second_job);

        let second_results = scheduler.prepare_jobs_for_execution();
        assert_eq!(second_results.len(), 1);
        assert_eq!(second_results[0].id, second_job_id);
        assert_eq!(
            scheduler.get_job(second_job_id).unwrap().state,
            JobState::Running
        );
        assert_eq!(scheduler.available_memory_mb, total - 8 * 1024);
    }

    #[test]
    fn test_job_wait_reason_distinguishes_host_memory_pressure() {
        let mut scheduler = create_test_scheduler();

        let first_job = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .memory_limit_mb(Some(12 * 1024))
            .build();
        let (first_job_id, _) = scheduler.submit_job(first_job);
        scheduler.prepare_jobs_for_execution();
        assert_eq!(
            scheduler.get_job(first_job_id).unwrap().state,
            JobState::Running
        );

        let second_job = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .memory_limit_mb(Some(8 * 1024))
            .build();
        let (second_job_id, _) = scheduler.submit_job(second_job);

        let prepared = scheduler.prepare_jobs_for_execution();
        assert!(prepared.is_empty());
        assert_eq!(
            scheduler.get_job(second_job_id).map(|j| j.state),
            Some(JobState::Queued)
        );
        assert_eq!(
            scheduler
                .get_job(second_job_id)
                .and_then(|j| j.reason.map(|r| *r)),
            Some(JobStateReason::WaitingForMemory)
        );
    }

    #[test]
    fn test_lowering_queued_job_priority_keeps_it_schedulable() {
        let mut scheduler = SchedulerBuilder::new().with_total_memory_mb(1024).build();
        let (job_id, _) = scheduler.submit_job(
            JobBuilder::new()
                .priority(200)
                .memory_limit_mb(2048)
                .build(),
        );

        assert!(scheduler.prepare_jobs_for_execution().is_empty());
        let job = scheduler.get_job_runtime_mut(job_id).unwrap();
        assert_eq!(
            job.reason.as_deref(),
            Some(&JobStateReason::WaitingForMemory)
        );
        job.priority = 1;
        job.memory_limit_mb = Some(512);
        scheduler.refresh_job_readiness(job_id);

        let (higher_priority_id, _) =
            scheduler.submit_job(JobBuilder::new().priority(100).memory_limit_mb(512).build());
        let prepared = scheduler.prepare_jobs_for_execution();
        let prepared_ids: Vec<_> = prepared.iter().map(|job| job.id).collect();

        assert_eq!(prepared_ids, [higher_priority_id, job_id]);
    }

    #[test]
    fn test_unified_memory_combines_host_and_gpu_memory() {
        let mut scheduler = SchedulerBuilder::new()
            .with_executor(Box::new(MockExecutor {
                executions: Arc::new(Mutex::new(Vec::new())),
                should_fail: false,
            }))
            .with_state_path(PathBuf::from("/tmp/test.json"))
            .with_total_memory_mb(64 * 1024)
            .with_unified_memory(true)
            .build();

        // Simulate an Apple Silicon GPU slot (no per-GPU VRAM total → skip per-GPU check).
        scheduler.gpu_slots.insert(
            "apple-gpu-0".to_string(),
            GPUSlot {
                index: 0,
                available: true,
                total_memory_mb: None,
                reason: None,
            },
        );

        // Job requesting 30G host + 30G GPU memory on a 64G unified-memory machine.
        let job = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .gpus(1)
            .shared(true)
            .memory_limit_mb(Some(30 * 1024))
            .gpu_memory_limit_mb(Some(30 * 1024))
            .build();
        let (job_id, _) = scheduler.submit_job(job);
        scheduler.prepare_jobs_for_execution();

        assert_eq!(
            scheduler.get_job(job_id).map(|j| j.state),
            Some(JobState::Running),
        );
        // 30G + 30G = 60G deducted from the single 64G pool.
        assert_eq!(scheduler.available_memory_mb, 64 * 1024 - 60 * 1024);
    }

    #[test]
    fn test_unified_memory_blocks_when_combined_exceeds_total() {
        let mut scheduler = SchedulerBuilder::new()
            .with_executor(Box::new(MockExecutor {
                executions: Arc::new(Mutex::new(Vec::new())),
                should_fail: false,
            }))
            .with_state_path(PathBuf::from("/tmp/test.json"))
            .with_total_memory_mb(32 * 1024)
            .with_unified_memory(true)
            .build();

        scheduler.gpu_slots.insert(
            "apple-gpu-0".to_string(),
            GPUSlot {
                index: 0,
                available: true,
                total_memory_mb: None,
                reason: None,
            },
        );

        // 20G host + 20G GPU = 40G > 32G total → should block.
        let job = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .gpus(1)
            .shared(true)
            .memory_limit_mb(Some(20 * 1024))
            .gpu_memory_limit_mb(Some(20 * 1024))
            .build();
        let (job_id, _) = scheduler.submit_job(job);

        let prepared = scheduler.prepare_jobs_for_execution();
        assert!(prepared.is_empty());
        assert_eq!(
            scheduler.get_job(job_id).and_then(|j| j.reason.map(|r| *r)),
            Some(JobStateReason::WaitingForMemory),
        );
    }

    #[test]
    fn test_unified_memory_returns_gpu_memory_on_failure() {
        let mut scheduler = SchedulerBuilder::new()
            .with_executor(Box::new(MockExecutor {
                executions: Arc::new(Mutex::new(Vec::new())),
                should_fail: false,
            }))
            .with_state_path(PathBuf::from("/tmp/test.json"))
            .with_total_memory_mb(64 * 1024)
            .with_unified_memory(true)
            .build();

        scheduler.gpu_slots.insert(
            "apple-gpu-0".to_string(),
            GPUSlot {
                index: 0,
                available: true,
                total_memory_mb: None,
                reason: None,
            },
        );

        let job = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .gpus(1)
            .shared(true)
            .memory_limit_mb(Some(10 * 1024))
            .gpu_memory_limit_mb(Some(20 * 1024))
            .build();
        let (job_id, _) = scheduler.submit_job(job);
        scheduler.prepare_jobs_for_execution();

        assert_eq!(scheduler.available_memory_mb, 64 * 1024 - 30 * 1024);

        // Simulate execution failure → memory should be fully returned.
        scheduler.fail_job(job_id);
        scheduler.refresh_available_memory();
        assert_eq!(scheduler.available_memory_mb, 64 * 1024);
    }

    #[test]
    fn test_state_jobs_index_updates_on_transitions() {
        let mut scheduler = create_test_scheduler();

        let job = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .build();
        let (job_id, _) = scheduler.submit_job(job);

        assert_eq!(
            scheduler.state_jobs_index.get(&JobState::Queued).unwrap(),
            &vec![job_id]
        );

        assert!(scheduler
            .transition_job_state(job_id, JobState::Running, None)
            .unwrap());

        assert!(scheduler
            .state_jobs_index
            .get(&JobState::Queued)
            .is_none_or(|v| !v.contains(&job_id)));
        assert!(scheduler
            .state_jobs_index
            .get(&JobState::Running)
            .is_some_and(|v| v.contains(&job_id)));

        scheduler.finish_job(job_id).unwrap();
        assert!(scheduler
            .state_jobs_index
            .get(&JobState::Running)
            .is_none_or(|v| !v.contains(&job_id)));
        assert!(scheduler
            .state_jobs_index
            .get(&JobState::Finished)
            .is_some_and(|v| v.contains(&job_id)));

        // Rebuild indices should preserve state index contents.
        scheduler.rebuild_user_jobs_index();
        assert!(scheduler
            .state_jobs_index
            .get(&JobState::Finished)
            .is_some_and(|v| v.contains(&job_id)));
    }

    #[test]
    #[allow(deprecated)]
    fn test_schedule_jobs_without_executor_does_not_mutate_state() {
        // Create scheduler WITHOUT executor (simulating misconfiguration)
        let mut scheduler = SchedulerBuilder::new()
            .with_state_path(PathBuf::from("/tmp/test.json"))
            .with_total_memory_mb(16 * 1024)
            .build();

        // Submit a job
        let job = create_test_job("test");
        let (job_id, _) = scheduler.submit_job(job);

        // Verify job is Queued
        assert_eq!(scheduler.get_job(job_id).unwrap().state, JobState::Queued);
        let initial_available_memory = scheduler.available_memory_mb;

        // Try to schedule jobs without executor
        let results = scheduler.schedule_jobs();

        // Should return empty results
        assert_eq!(results.len(), 0);

        // Job should STILL be Queued (not stuck in Running)
        assert_eq!(
            scheduler.get_job(job_id).unwrap().state,
            JobState::Queued,
            "Job should remain Queued when no executor is present"
        );

        // Memory should not be allocated
        assert_eq!(
            scheduler.available_memory_mb, initial_available_memory,
            "Memory should not be allocated when no executor is present"
        );

        // GPU IDs should not be assigned
        assert_eq!(
            scheduler.get_job(job_id).unwrap().gpu_ids,
            None,
            "GPU IDs should not be assigned when no executor is present"
        );

        // started_at should not be set
        assert_eq!(
            scheduler.get_job(job_id).unwrap().started_at,
            None,
            "started_at should not be set when no executor is present"
        );
    }

    #[test]
    fn test_auto_cancel_direct_dependent() {
        let mut scheduler = create_test_scheduler();

        // Create job A
        let job_a = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .build();
        let (job_a_id, _) = scheduler.submit_job(job_a);

        // Create job B that depends on A with auto_cancel enabled
        let job_b = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .depends_on_ids(vec![job_a_id])
            .auto_cancel_on_dependency_failure(true)
            .build();
        let (job_b_id, _) = scheduler.submit_job(job_b);

        scheduler.transition_job_state(job_a_id, JobState::Running, None);
        // Fail job A
        scheduler.fail_job(job_a_id);
        assert_eq!(
            scheduler.get_job(job_b_id).unwrap().state,
            JobState::Cancelled
        );
        assert_eq!(
            scheduler.get_job(job_b_id).unwrap().reason,
            Some(Box::new(JobStateReason::DependencyFailed(job_a_id)))
        );
    }

    #[test]
    fn test_auto_cancel_transitive_dependencies() {
        let mut scheduler = create_test_scheduler();

        // Create job A
        let job_a = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .build();
        let (job_a_id, _) = scheduler.submit_job(job_a);

        // Create job B that depends on A with auto_cancel enabled
        let job_b = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .depends_on_ids(vec![job_a_id])
            .auto_cancel_on_dependency_failure(true)
            .build();
        let (job_b_id, _) = scheduler.submit_job(job_b);

        // Create job C that depends on B with auto_cancel enabled
        let job_c = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .depends_on_ids(vec![job_b_id])
            .auto_cancel_on_dependency_failure(true)
            .build();
        let (job_c_id, _) = scheduler.submit_job(job_c);

        scheduler.transition_job_state(job_a_id, JobState::Running, None);
        // Fail job A
        scheduler.fail_job(job_a_id);
        assert_eq!(
            scheduler.get_job(job_b_id).unwrap().state,
            JobState::Cancelled
        );
        assert_eq!(
            scheduler.get_job(job_c_id).unwrap().state,
            JobState::Cancelled
        );
        assert_eq!(
            scheduler.get_job(job_b_id).unwrap().reason,
            Some(Box::new(JobStateReason::DependencyFailed(job_a_id)))
        );
        assert_eq!(
            scheduler.get_job(job_c_id).unwrap().reason,
            Some(Box::new(JobStateReason::DependencyFailed(job_b_id)))
        );
    }

    #[test]
    fn test_auto_cancel_deep_chain() {
        let mut scheduler = create_test_scheduler();

        // Create a chain: A -> B -> C -> D -> E
        let job_a = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .build();
        let (job_a_id, _) = scheduler.submit_job(job_a);

        let job_b = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .depends_on_ids(vec![job_a_id])
            .auto_cancel_on_dependency_failure(true)
            .build();
        let (job_b_id, _) = scheduler.submit_job(job_b);

        let job_c = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .depends_on_ids(vec![job_b_id])
            .auto_cancel_on_dependency_failure(true)
            .build();
        let (job_c_id, _) = scheduler.submit_job(job_c);

        let job_d = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .depends_on_ids(vec![job_c_id])
            .auto_cancel_on_dependency_failure(true)
            .build();
        let (job_d_id, _) = scheduler.submit_job(job_d);

        let job_e = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .depends_on_ids(vec![job_d_id])
            .auto_cancel_on_dependency_failure(true)
            .build();
        let (job_e_id, _) = scheduler.submit_job(job_e);

        scheduler.transition_job_state(job_a_id, JobState::Running, None);
        // Fail job A
        scheduler.fail_job(job_a_id);
        assert_eq!(
            scheduler.get_job(job_b_id).unwrap().state,
            JobState::Cancelled
        );
        assert_eq!(
            scheduler.get_job(job_c_id).unwrap().state,
            JobState::Cancelled
        );
        assert_eq!(
            scheduler.get_job(job_d_id).unwrap().state,
            JobState::Cancelled
        );
        assert_eq!(
            scheduler.get_job(job_e_id).unwrap().state,
            JobState::Cancelled
        );
    }

    #[test]
    fn test_auto_cancel_respects_flag() {
        let mut scheduler = create_test_scheduler();

        // Create job A
        let job_a = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .build();
        let (job_a_id, _) = scheduler.submit_job(job_a);

        // Create job B that depends on A but WITHOUT auto_cancel enabled
        let job_b = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .depends_on_ids(vec![job_a_id])
            .auto_cancel_on_dependency_failure(false)
            .build();
        let (job_b_id, _) = scheduler.submit_job(job_b);

        scheduler.transition_job_state(job_a_id, JobState::Running, None);
        // Fail job A
        scheduler.fail_job(job_a_id);
        assert_eq!(scheduler.get_job(job_b_id).unwrap().state, JobState::Queued);
    }

    #[test]
    fn test_auto_cancel_mixed_flags() {
        let mut scheduler = create_test_scheduler();

        // Create job A
        let job_a = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .build();
        let (job_a_id, _) = scheduler.submit_job(job_a);

        // Create job B that depends on A with auto_cancel enabled
        let job_b = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .depends_on_ids(vec![job_a_id])
            .auto_cancel_on_dependency_failure(true)
            .build();
        let (job_b_id, _) = scheduler.submit_job(job_b);

        // Create job C that depends on B WITHOUT auto_cancel enabled
        let job_c = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .depends_on_ids(vec![job_b_id])
            .auto_cancel_on_dependency_failure(false)
            .build();
        let (job_c_id, _) = scheduler.submit_job(job_c);

        scheduler.transition_job_state(job_a_id, JobState::Running, None);
        // Fail job A
        scheduler.fail_job(job_a_id);
        assert_eq!(
            scheduler.get_job(job_b_id).unwrap().state,
            JobState::Cancelled
        );
        assert_eq!(scheduler.get_job(job_c_id).unwrap().state, JobState::Queued);
    }

    #[test]
    fn test_auto_cancel_waits_for_any_mode_to_become_impossible() {
        let mut scheduler = create_test_scheduler();

        let job_a = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .build();
        let (job_a_id, _) = scheduler.submit_job(job_a);

        let job_b = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .build();
        let (job_b_id, _) = scheduler.submit_job(job_b);

        let job_c = JobBuilder::new()
            .submitted_by("test")
            .run_dir("/tmp")
            .depends_on_ids(vec![job_a_id, job_b_id])
            .dependency_mode(Some(DependencyMode::Any))
            .auto_cancel_on_dependency_failure(true)
            .build();
        let (job_c_id, _) = scheduler.submit_job(job_c);

        scheduler.transition_job_state(job_a_id, JobState::Running, None);
        scheduler.fail_job(job_a_id);
        assert_eq!(scheduler.get_job(job_c_id).unwrap().state, JobState::Queued);

        scheduler.transition_job_state(job_b_id, JobState::Running, None);
        scheduler.fail_job(job_b_id);
        assert_eq!(
            scheduler.get_job(job_c_id).unwrap().state,
            JobState::Cancelled
        );
    }

    #[test]
    fn test_create_reservation_with_indices() {
        use crate::core::reservation::GpuSpec;
        let mut scheduler = create_test_scheduler();

        // Add some GPU slots
        for i in 0..4 {
            scheduler.gpu_slots.insert(
                format!("GPU-{}", i),
                GPUSlot {
                    index: i,
                    available: true,
                    total_memory_mb: None,
                    reason: None,
                },
            );
        }

        let start_time = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        let duration = std::time::Duration::from_secs(7200);

        // Create reservation with specific GPU indices
        let result = scheduler.create_reservation(
            "alice".into(),
            GpuSpec::Indices(vec![0, 2]),
            start_time,
            duration,
        );

        assert!(result.is_ok());
        let reservation_id = result.unwrap();
        assert_eq!(reservation_id, 1);

        let reservation = scheduler.get_reservation(reservation_id).unwrap();
        assert_eq!(reservation.user, "alice");
        assert_eq!(reservation.gpu_spec, GpuSpec::Indices(vec![0, 2]));
        assert_eq!(reservation.gpu_spec.count(), 2);
    }

    #[test]
    fn test_reservation_conflict_indices_vs_indices() {
        use crate::core::reservation::GpuSpec;
        let mut scheduler = create_test_scheduler();

        // Add GPU slots
        for i in 0..4 {
            scheduler.gpu_slots.insert(
                format!("GPU-{}", i),
                GPUSlot {
                    index: i,
                    available: true,
                    total_memory_mb: None,
                    reason: None,
                },
            );
        }

        let start_time = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        let duration = std::time::Duration::from_secs(7200);

        // Create first reservation for GPU 0, 1
        scheduler
            .create_reservation(
                "alice".into(),
                GpuSpec::Indices(vec![0, 1]),
                start_time,
                duration,
            )
            .unwrap();

        // Try to create overlapping reservation for GPU 1, 2 (should fail due to GPU 1 conflict)
        let result = scheduler.create_reservation(
            "bob".into(),
            GpuSpec::Indices(vec![1, 2]),
            start_time,
            duration,
        );

        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("GPU index 1 is already reserved"));

        // Create non-overlapping reservation for GPU 2, 3 (should succeed)
        let result = scheduler.create_reservation(
            "bob".into(),
            GpuSpec::Indices(vec![2, 3]),
            start_time,
            duration,
        );

        assert!(result.is_ok());
    }

    #[test]
    fn test_reservation_conflict_count_vs_indices() {
        use crate::core::reservation::GpuSpec;
        let mut scheduler = create_test_scheduler();

        // Add 4 GPU slots
        for i in 0..4 {
            scheduler.gpu_slots.insert(
                format!("GPU-{}", i),
                GPUSlot {
                    index: i,
                    available: true,
                    total_memory_mb: None,
                    reason: None,
                },
            );
        }

        let start_time = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        let duration = std::time::Duration::from_secs(7200);

        // Create index-based reservation for GPU 0, 1
        scheduler
            .create_reservation(
                "alice".into(),
                GpuSpec::Indices(vec![0, 1]),
                start_time,
                duration,
            )
            .unwrap();

        // Try to create count-based reservation for 3 GPUs (should fail - only 2 unreserved GPUs left)
        let result =
            scheduler.create_reservation("bob".into(), GpuSpec::Count(3), start_time, duration);

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("conflicts"));

        // Create count-based reservation for 2 GPUs (should succeed - GPUs 2, 3 available)
        let result =
            scheduler.create_reservation("bob".into(), GpuSpec::Count(2), start_time, duration);

        assert!(result.is_ok());
    }

    #[test]
    fn test_reservation_out_of_range_index() {
        use crate::core::reservation::GpuSpec;
        let mut scheduler = create_test_scheduler();

        // Add only 2 GPU slots
        for i in 0..2 {
            scheduler.gpu_slots.insert(
                format!("GPU-{}", i),
                GPUSlot {
                    index: i,
                    available: true,
                    total_memory_mb: None,
                    reason: None,
                },
            );
        }

        let start_time = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        let duration = std::time::Duration::from_secs(7200);

        // Try to reserve GPU index 3 (out of range)
        let result = scheduler.create_reservation(
            "alice".into(),
            GpuSpec::Indices(vec![0, 3]),
            start_time,
            duration,
        );

        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("GPU index 3 is out of range"));
    }

    // Property-based tests for GPU allocation invariants
    mod proptests {
        use super::*;
        use crate::core::reservation::GpuSpec;
        use proptest::prelude::*;

        // Helper to create a scheduler with N GPUs
        fn scheduler_with_gpus(n: u32) -> Scheduler {
            let mut scheduler = create_test_scheduler();
            for i in 0..n {
                scheduler.gpu_slots.insert(
                    format!("GPU-{}", i),
                    GPUSlot {
                        index: i,
                        available: true,
                        total_memory_mb: None,
                        reason: None,
                    },
                );
            }
            scheduler
        }

        proptest! {
            /// Property: Total allocated GPUs never exceeds system total
            /// Create multiple reservations and verify no over-allocation
            #[test]
            fn prop_no_gpu_overallocation(
                total_gpus in 2u32..8,
                reservation_count in 1usize..5,
            ) {
                let mut scheduler = scheduler_with_gpus(total_gpus);
                let start_time = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
                let duration = std::time::Duration::from_secs(7200);

                let mut successful_reservations = Vec::new();

                // Try to create multiple reservations
                for i in 0..reservation_count {
                    let gpu_count = (i as u32 % total_gpus) + 1;
                    let result = scheduler.create_reservation(
                        format!("user{}", i).into(),
                        GpuSpec::Count(gpu_count),
                        start_time,
                        duration,
                    );

                    if result.is_ok() {
                        successful_reservations.push(gpu_count);
                    }
                }

                // Verify: sum of successful reservations <= total_gpus
                let total_allocated: u32 = successful_reservations.iter().sum();
                prop_assert!(total_allocated <= total_gpus);
            }

            /// Property: Index-based reservations never have overlapping indices
            #[test]
            fn prop_no_index_overlap(
                total_gpus in 4u32..8,
            ) {
                let mut scheduler = scheduler_with_gpus(total_gpus);
                let start_time = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
                let duration = std::time::Duration::from_secs(7200);

                // Create first reservation with indices [0, 1]
                let res1 = scheduler.create_reservation(
                    "alice".into(),
                    GpuSpec::Indices(vec![0, 1]),
                    start_time,
                    duration,
                );
                prop_assert!(res1.is_ok());

                // Try to create second reservation with overlapping index [1, 2]
                let res2 = scheduler.create_reservation(
                    "bob".into(),
                    GpuSpec::Indices(vec![1, 2]),
                    start_time,
                    duration,
                );
                // Should fail due to index 1 conflict
                prop_assert!(res2.is_err());

                // Create third reservation with non-overlapping indices [2, 3]
                let res3 = scheduler.create_reservation(
                    "charlie".into(),
                    GpuSpec::Indices(vec![2, 3]),
                    start_time,
                    duration,
                );
                // Should succeed
                prop_assert!(res3.is_ok());
            }

            /// Property: Count-based reservations respect index-based reservations
            #[test]
            fn prop_count_respects_indices(
                total_gpus in 4u32..8,
                reserved_indices_count in 1u32..3,
            ) {
                let mut scheduler = scheduler_with_gpus(total_gpus);
                let start_time = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
                let duration = std::time::Duration::from_secs(7200);

                // Create index-based reservation
                let indices: Vec<u32> = (0..reserved_indices_count).collect();
                scheduler.create_reservation(
                    "alice".into(),
                    GpuSpec::Indices(indices),
                    start_time,
                    duration,
                ).unwrap();

                let available_for_count = total_gpus - reserved_indices_count;

                // Try to reserve exactly the available count (should succeed)
                let res1 = scheduler.create_reservation(
                    "bob".into(),
                    GpuSpec::Count(available_for_count),
                    start_time,
                    duration,
                );
                prop_assert!(res1.is_ok());

                // Try to reserve one more (should fail)
                let res2 = scheduler.create_reservation(
                    "charlie".into(),
                    GpuSpec::Count(1),
                    start_time,
                    duration,
                );
                prop_assert!(res2.is_err());
            }

            /// Property: Non-overlapping time ranges never conflict
            #[test]
            fn prop_no_conflict_different_times(
                total_gpus in 2u32..8,
                gpu_count in 1u32..4,
                time_gap in 1u64..1000,
            ) {
                let mut scheduler = scheduler_with_gpus(total_gpus);
                let gpu_count = std::cmp::min(gpu_count, total_gpus);

                let start1 = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
                let duration1 = std::time::Duration::from_secs(7200);

                // Create first reservation
                let res1 = scheduler.create_reservation(
                    "alice".into(),
                    GpuSpec::Count(gpu_count),
                    start1,
                    duration1,
                );
                prop_assert!(res1.is_ok());

                // Create second reservation starting after first ends
                let start2 = start1 + duration1 + std::time::Duration::from_secs(time_gap);
                let duration2 = std::time::Duration::from_secs(3600);

                let res2 = scheduler.create_reservation(
                    "bob".into(),
                    GpuSpec::Count(gpu_count),
                    start2,
                    duration2,
                );
                // Should succeed since time ranges don't overlap
                prop_assert!(res2.is_ok());
            }

            /// Property: Cancelling a reservation frees up resources
            #[test]
            fn prop_cancel_frees_resources(
                total_gpus in 2u32..8,
            ) {
                let mut scheduler = scheduler_with_gpus(total_gpus);
                let start_time = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
                let duration = std::time::Duration::from_secs(7200);

                // Reserve all GPUs
                let res1_id = scheduler.create_reservation(
                    "alice".into(),
                    GpuSpec::Count(total_gpus),
                    start_time,
                    duration,
                ).unwrap();

                // Try to create another reservation (should fail)
                let res2 = scheduler.create_reservation(
                    "bob".into(),
                    GpuSpec::Count(1),
                    start_time,
                    duration,
                );
                prop_assert!(res2.is_err());

                // Cancel first reservation
                scheduler.cancel_reservation(res1_id).unwrap();

                // Now should be able to create new reservation
                let res3 = scheduler.create_reservation(
                    "charlie".into(),
                    GpuSpec::Count(total_gpus),
                    start_time,
                    duration,
                );
                prop_assert!(res3.is_ok());
            }

            /// Property: Invalid GPU indices are always rejected
            #[test]
            fn prop_reject_invalid_indices(
                total_gpus in 2u32..8,
                invalid_index in 8u32..100,
            ) {
                let mut scheduler = scheduler_with_gpus(total_gpus);
                let start_time = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
                let duration = std::time::Duration::from_secs(7200);

                // Try to reserve an out-of-range GPU index
                let result = scheduler.create_reservation(
                    "alice".into(),
                    GpuSpec::Indices(vec![0, invalid_index]),
                    start_time,
                    duration,
                );

                prop_assert!(result.is_err());
                prop_assert!(result.unwrap_err().to_string().contains("out of range"));
            }

            /// Property: Zero GPU count is always rejected
            #[test]
            fn prop_reject_zero_gpus(
                total_gpus in 2u32..8,
            ) {
                let mut scheduler = scheduler_with_gpus(total_gpus);
                let start_time = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
                let duration = std::time::Duration::from_secs(7200);

                let result = scheduler.create_reservation(
                    "alice".into(),
                    GpuSpec::Count(0),
                    start_time,
                    duration,
                );

                prop_assert!(result.is_err());
                prop_assert!(result.unwrap_err().to_string().contains("must be greater than 0"));
            }

            /// Property: Requesting more GPUs than available is always rejected
            #[test]
            fn prop_reject_excessive_gpus(
                total_gpus in 2u32..8,
                extra in 1u32..10,
            ) {
                let mut scheduler = scheduler_with_gpus(total_gpus);
                let start_time = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
                let duration = std::time::Duration::from_secs(7200);

                let excessive_count = total_gpus + extra;
                let result = scheduler.create_reservation(
                    "alice".into(),
                    GpuSpec::Count(excessive_count),
                    start_time,
                    duration,
                );

                prop_assert!(result.is_err());
            }
        }
    }
}
