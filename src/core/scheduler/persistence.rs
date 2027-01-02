use super::*;

/// Custom deserializer for jobs field that handles both old HashMap and new Vec formats
fn deserialize_jobs<'de, D>(deserializer: D) -> Result<Vec<Job>, D::Error>
where
    D: Deserializer<'de>,
{
    use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
    use std::fmt;

    struct JobsVisitor;

    impl<'de> Visitor<'de> for JobsVisitor {
        type Value = Vec<Job>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("jobs as an array, a map of id->job, or null")
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(Vec::new())
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(Vec::new())
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut jobs = Vec::new();
            while let Some(job) = seq.next_element::<Job>()? {
                jobs.push(job);
            }
            Ok(jobs)
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut jobs = Vec::new();
            while let Some((_key, job)) = map.next_entry::<IgnoredAny, Job>()? {
                jobs.push(job);
            }
            jobs.sort_by_key(|j| j.id);
            Ok(jobs)
        }
    }

    deserializer.deserialize_any(JobsVisitor)
}

#[derive(Deserialize)]
#[serde(default)]
struct SchedulerSerde {
    pub version: u32,
    pub job_specs: Vec<JobSpec>,
    pub job_runtimes: Vec<JobRuntime>,
    pub environments: HashMap<uuid::Uuid, Environment>,
    #[serde(deserialize_with = "deserialize_jobs", default)]
    pub jobs: Vec<Job>,
    pub(crate) state_path: PathBuf,
    pub(crate) next_job_id: u32,
    pub(crate) allowed_gpu_indices: Option<Vec<u32>>,
    pub reservations: Vec<GpuReservation>,
    pub next_reservation_id: u32,
    #[serde(default)]
    pub(crate) fair_share_usage: HashMap<CompactString, FairShareUsage>,
    #[serde(default)]
    pub(crate) quota_overrides: crate::config::QuotaConfig,
}

#[derive(Deserialize)]
struct SchedulerSeqV2(u32, Vec<Job>, PathBuf, u32, Option<Vec<u32>>);

#[derive(Deserialize)]
#[serde(untagged)]
enum SchedulerPersisted {
    Current(Box<SchedulerSerde>),
    SeqV2(SchedulerSeqV2),
}

impl Default for SchedulerSerde {
    fn default() -> Self {
        Self {
            version: crate::core::migrations::CURRENT_VERSION,
            job_specs: Vec::new(),
            job_runtimes: Vec::new(),
            environments: HashMap::new(),
            jobs: Vec::new(),
            state_path: PathBuf::from("state.json"),
            next_job_id: 1,
            allowed_gpu_indices: None,
            reservations: Vec::new(),
            next_reservation_id: 1,
            fair_share_usage: HashMap::new(),
            quota_overrides: crate::config::QuotaConfig::default(),
        }
    }
}

impl Default for Scheduler {
    fn default() -> Self {
        Self {
            version: crate::core::migrations::CURRENT_VERSION,
            job_specs: Vec::new(),
            job_runtimes: Vec::new(),
            environments: HashMap::new(),
            executor: None,
            gpu_slots: HashMap::new(),
            gpu_topology: GpuTopology::default(),
            backfill: Default::default(),
            total_memory_mb: 16 * 1024,
            available_memory_mb: 16 * 1024,
            state_path: PathBuf::from("state.json"),
            next_job_id: 1,
            allowed_gpu_indices: None,
            gpu_allocation_strategy: GpuAllocationStrategy::default(),
            unified_memory: false,
            user_jobs_index: HashMap::new(),
            state_jobs_index: HashMap::new(),
            project_jobs_index: HashMap::new(),
            dependents_graph: HashMap::new(),
            dependency_runtimes: Vec::new(),
            ready_heap: std::collections::BinaryHeap::new(),
            group_running_count: HashMap::new(),
            fair_share_usage: HashMap::new(),
            fair_share_enabled: true,
            fair_share_half_life_secs: crate::core::scheduler::DEFAULT_FAIR_SHARE_HALF_LIFE_SECS,
            quota_baseline: crate::config::QuotaConfig::default(),
            quota_overrides: crate::config::QuotaConfig::default(),
            quota_usage: crate::core::quota::QuotaUsageIndex::default(),
            reservations: Vec::new(),
            next_reservation_id: 1,
        }
    }
}

impl<'de> Deserialize<'de> for Scheduler {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::Error;

        let persisted = match SchedulerPersisted::deserialize(deserializer)? {
            SchedulerPersisted::Current(persisted) => *persisted,
            SchedulerPersisted::SeqV2(SchedulerSeqV2(
                version,
                jobs,
                state_path,
                next_job_id,
                allowed_gpu_indices,
            )) => SchedulerSerde {
                version,
                jobs,
                state_path,
                next_job_id,
                allowed_gpu_indices,
                ..SchedulerSerde::default()
            },
        };
        tracing::debug!(
            "Deserialized persisted scheduler: version={}, job_specs={}, job_runtimes={}, legacy_jobs={}",
            persisted.version,
            persisted.job_specs.len(),
            persisted.job_runtimes.len(),
            persisted.jobs.len()
        );

        let mut job_specs = persisted.job_specs;
        let mut job_runtimes = persisted.job_runtimes;
        let has_split = !job_specs.is_empty() || !job_runtimes.is_empty();

        if has_split {
            if job_specs.len() != job_runtimes.len() {
                return Err(D::Error::custom(format!(
                    "Invalid state: job_specs({}) and job_runtimes({}) length mismatch",
                    job_specs.len(),
                    job_runtimes.len()
                )));
            }
        } else if !persisted.jobs.is_empty() {
            let (specs, runtimes): (Vec<_>, Vec<_>) = persisted
                .jobs
                .into_iter()
                .map(|job| job.into_parts())
                .unzip();
            job_specs = specs;
            job_runtimes = runtimes;
        }

        let scheduler = Scheduler {
            version: persisted.version,
            job_specs,
            job_runtimes,
            environments: persisted.environments,
            executor: None,
            gpu_slots: HashMap::new(),
            gpu_topology: GpuTopology::default(),
            backfill: Default::default(),
            total_memory_mb: 16 * 1024,
            available_memory_mb: 16 * 1024,
            state_path: persisted.state_path,
            next_job_id: persisted.next_job_id,
            allowed_gpu_indices: persisted.allowed_gpu_indices,
            gpu_allocation_strategy: GpuAllocationStrategy::default(),
            unified_memory: false,
            user_jobs_index: HashMap::new(),
            state_jobs_index: HashMap::new(),
            project_jobs_index: HashMap::new(),
            dependents_graph: HashMap::new(),
            dependency_runtimes: Vec::new(),
            ready_heap: std::collections::BinaryHeap::new(),
            group_running_count: HashMap::new(),
            fair_share_usage: persisted.fair_share_usage,
            fair_share_enabled: true,
            fair_share_half_life_secs: crate::core::scheduler::DEFAULT_FAIR_SHARE_HALF_LIFE_SECS,
            quota_baseline: crate::config::QuotaConfig::default(),
            quota_overrides: persisted.quota_overrides,
            quota_usage: crate::core::quota::QuotaUsageIndex::default(),
            reservations: persisted.reservations,
            next_reservation_id: persisted.next_reservation_id,
        };

        Ok(scheduler)
    }
}

impl Scheduler {
    /// Clone the persisted state without runtime-only handles so it can be
    /// serialized and written on a blocking thread after the scheduler lock is
    /// released.
    pub fn persistence_snapshot(&self) -> Scheduler {
        Scheduler {
            version: self.version,
            job_specs: self.job_specs.clone(),
            job_runtimes: self.job_runtimes.clone(),
            environments: self.environments.clone(),
            state_path: self.state_path.clone(),
            next_job_id: self.next_job_id,
            allowed_gpu_indices: self.allowed_gpu_indices.clone(),
            reservations: self.reservations.clone(),
            next_reservation_id: self.next_reservation_id,
            fair_share_usage: self.fair_share_usage.clone(),
            quota_overrides: self.quota_overrides.clone(),
            ..Scheduler::default()
        }
    }

    /// Apply persisted state from another Scheduler instance.
    ///
    /// This intentionally does NOT overwrite runtime-only fields like executor,
    /// gpu slots, memory tracking, or the configured state path.
    pub fn apply_persisted_state(&mut self, mut loaded: Scheduler) {
        let state_path = self.state_path.clone();

        self.version = loaded.version;
        self.job_specs = std::mem::take(&mut loaded.job_specs);
        self.job_runtimes = std::mem::take(&mut loaded.job_runtimes);
        self.next_job_id = loaded.next_job_id;
        self.allowed_gpu_indices = loaded.allowed_gpu_indices;
        self.reservations = std::mem::take(&mut loaded.reservations);
        self.next_reservation_id = loaded.next_reservation_id;
        self.environments = std::mem::take(&mut loaded.environments);
        self.fair_share_usage = std::mem::take(&mut loaded.fair_share_usage);
        self.quota_overrides = std::mem::take(&mut loaded.quota_overrides);

        self.state_path = state_path;
    }
}
