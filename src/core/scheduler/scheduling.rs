use super::backfill::{Backfill, Occupancy};
use super::reservations::RunWindow;
use super::*;
use crate::config::QuotaConfig;
use crate::core::job::scheduling::{
    BackfillConstraint, BackfillRole, Decision, PlacementBasis, Rank, Scheduling,
};
use crate::core::quota::{QuotaScope, QuotaUsage};

/// The resource counters relevant to one job. Use the same admission rules
/// for the current indexes and for the forecast at the head job's start.
#[derive(Clone, Copy, Default)]
pub(super) struct Usage {
    memory_mb: u64,
    group: usize,
    user: QuotaUsage,
    project: QuotaUsage,
}

impl Usage {
    fn current(s: &Scheduler, spec: &JobSpec, rt: &JobRuntime) -> Self {
        Self {
            memory_mb: s.total_memory_mb - s.available_memory_mb,
            group: rt
                .group_id
                .and_then(|g| s.group_running_count.get(&g).copied())
                .unwrap_or(0),
            user: s.quota_usage.user(&spec.submitted_by),
            project: spec
                .project
                .as_ref()
                .map(|p| s.quota_usage.project(p))
                .unwrap_or_default(),
        }
    }

    pub(super) fn add(&mut self, s: &Scheduler, head: u32, id: u32) {
        let (owner, queued) = s.get_job_parts(head).expect("queued head");
        let (spec, rt) = s.get_job_parts(id).expect("scheduled job");
        self.memory_mb = self.memory_mb.saturating_add(s.host_memory(rt));
        if queued.group_id.is_some() && queued.group_id == rt.group_id {
            self.group += 1;
        }
        if owner.submitted_by == spec.submitted_by {
            self.user.add(rt.gpus);
        }
        if owner.project.is_some() && owner.project == spec.project {
            self.project.add(rt.gpus);
        }
    }

    pub(super) fn wait_reason(
        &self,
        s: &Scheduler,
        quotas: &QuotaConfig,
        spec: &JobSpec,
        rt: &JobRuntime,
    ) -> Option<Decision> {
        let requested_mb = s.host_memory(rt);
        let available_mb = s.total_memory_mb.saturating_sub(self.memory_mb);
        if requested_mb > available_mb {
            return Some(Decision::InsufficientRam {
                requested_mb,
                available_mb,
            });
        }
        if let Some(limit) = rt
            .max_concurrent
            .filter(|&max| rt.group_id.is_some() && self.group >= max)
        {
            return Some(Decision::GroupLimit {
                running: self.group,
                limit,
            });
        }
        quotas
            .user_limits(&spec.submitted_by)
            .blocker(QuotaScope::User, self.user, rt.gpus)
            .or_else(|| {
                quotas.project_limits(spec.project.as_deref())?.blocker(
                    QuotaScope::Project,
                    self.project,
                    rt.gpus,
                )
            })
    }
}

impl Scheduler {
    pub fn calculate_time_bonus(time_limit: &Option<Duration>) -> u32 {
        match time_limit {
            None => 100, // Jobs without time limits get lowest bonus
            Some(limit) => {
                // Normalize time limit against a 24-hour maximum
                let max_time_secs = 24.0 * 3600.0; // 24 hours in seconds
                let limit_secs = limit.as_secs_f64();
                let normalized = (limit_secs / max_time_secs).min(1.0);

                // Shorter jobs get higher bonus (up to 300)
                // Longer jobs get lower bonus (down to 200)
                // Formula: 200 + (1 - normalized) * 100
                200 + ((1.0 - normalized) * 100.0) as u32
            }
        }
    }

    /// Compute the effective host-memory footprint of a running job.
    ///
    /// In unified-memory mode (e.g. Apple Silicon), `gpu_memory_limit_mb` draws
    /// from the same physical pool as `memory_limit_mb`, so we combine them.
    /// In split-memory mode (NVIDIA), they are tracked separately and only
    /// `memory_limit_mb` counts against the host pool.
    fn effective_host_memory_mb(
        unified_memory: bool,
        memory_limit_mb: Option<u64>,
        gpu_memory_limit_mb: Option<u64>,
        gpus: u32,
    ) -> u64 {
        let base = memory_limit_mb.unwrap_or(0);
        if unified_memory {
            base + gpu_memory_limit_mb.unwrap_or(0) * gpus as u64
        } else {
            base
        }
    }

    pub(super) fn host_memory(&self, rt: &JobRuntime) -> u64 {
        Self::effective_host_memory_mb(
            self.unified_memory,
            rt.memory_limit_mb,
            rt.gpu_memory_limit_mb,
            rt.gpus,
        )
    }

    /// Refresh available memory by calculating memory used by running jobs
    pub fn refresh_available_memory(&mut self) {
        let memory_used: u64 = self
            .job_runtimes
            .iter()
            .filter(|rt| rt.state == JobState::Running)
            .map(|rt| self.host_memory(rt))
            .sum();

        self.available_memory_mb = self.total_memory_mb.saturating_sub(memory_used);
    }

    fn record_wait(&mut self, job_id: u32, result: Scheduling) {
        if let Some(rt) = self.get_job_runtime_mut(job_id) {
            rt.record_decision(result);
        }
        self.enqueue_if_ready(job_id);
    }

    /// Prepare jobs for execution by allocating resources and marking them as Running
    ///
    /// # Warning
    /// This method **mutates scheduler state** by:
    /// - Transitioning jobs from Queued to Running
    /// - Allocating GPU and memory resources
    /// - Setting started_at timestamps
    ///
    /// **IMPORTANT**: You MUST either:
    /// 1. Execute the returned jobs (via executor or `execute_jobs_no_lock`)
    /// 2. Handle failures (via `handle_execution_failures`) if execution fails
    ///
    /// Failure to execute will leave jobs stuck in Running state with resources allocated.
    ///
    /// # Returns
    /// Vector of jobs ready to execute with resources already allocated
    ///
    /// # Example
    /// ```ignore
    /// let jobs = scheduler.prepare_jobs_for_execution();
    /// let results = scheduler.execute_jobs_no_lock(&jobs);
    /// scheduler.handle_execution_failures(&results);
    /// ```
    pub fn prepare_jobs_for_execution(&mut self) -> Vec<Job> {
        self.prepare_jobs_for_execution_with_off_hours(None)
    }

    /// Prepare jobs with the time available for off-hours jobs in this window.
    pub(crate) fn prepare_jobs_for_execution_with_off_hours(
        &mut self,
        off_hours_remaining: Option<Duration>,
    ) -> Vec<Job> {
        self.prepare_ready_jobs(off_hours_remaining, |_, _| true)
    }

    pub(crate) fn prepare_ready_jobs(
        &mut self,
        off_hours_remaining: Option<Duration>,
        online: impl Fn(&JobSpec, &JobRuntime) -> bool,
    ) -> Vec<Job> {
        // Update reservation statuses first
        self.update_reservation_statuses();
        // Recompute host RAM from currently running jobs before making new decisions.
        // Without this, finished/cancelled jobs can leave stale memory pressure behind.
        self.refresh_available_memory();

        let mut job_ids_to_execute = Vec::new();
        let available_gpus = self.get_available_gpu_slots();
        let mut used = Occupancy::current(self, &online);
        let mut runnable_jobs = Vec::new();
        let mut seen_ready_jobs = HashSet::new();
        while let Some(entry) = self.ready_heap.pop() {
            let Some(rt) = self.get_job_runtime(entry.job_id) else {
                continue;
            };
            let Some(dep_rt) = self.dependency_runtime(entry.job_id) else {
                continue;
            };

            if rt.state != JobState::Queued
                || dep_rt.ready_epoch != entry.epoch
                || !dep_rt.deps_satisfied
            {
                continue;
            }

            // A stale entry can sort ahead of the current one after a priority update.
            if seen_ready_jobs.insert(entry.job_id) {
                runnable_jobs.push(entry.job_id);
            }
        }

        // Apply fair-share reordering. The ready heap orders jobs by static keys
        // (regular jobs first, priority, time bonus, FIFO) captured at enqueue time; fair-share is
        // dynamic, so after draining the heap we recompute each user's current
        // factor and re-sort the feasible set. This only reorders jobs within a
        // priority band — hard constraints (group concurrency limits,
        // reservations, memory/GPU availability) are still enforced per job below.
        let factors = self
            .fair_share_enabled
            .then(|| self.fair_share_factors(current_unix_secs()));
        if let Some(factors) = &factors {
            runnable_jobs.sort_by(|&a, &b| {
                self.fair_share_sort_key(b, factors)
                    .cmp(&self.fair_share_sort_key(a, factors))
            });
        }

        // Recompute at each dispatch, after priority, dependencies and fair-share.
        let quotas = self.effective_quotas();
        let mut backfill: Option<Backfill> = None;
        for (index, job_id) in runnable_jobs.into_iter().enumerate() {
            let Some((spec, rt)) = self.get_job_parts(job_id) else {
                continue;
            };
            if !online(spec, rt) {
                // Liveness is supplied by the daemon on reads, including its
                // connection grace period. Do not retain a stale resource gap.
                self.get_job_runtime_mut(job_id)
                    .expect("queued job")
                    .invalidate_decision();
                self.enqueue_if_ready(job_id);
                continue;
            }
            let rank = Rank {
                position: index + 1,
                priority: rt.priority,
                time_bonus: Self::calculate_time_bonus(&rt.time_limit),
                fair_share_score: factors
                    .as_ref()
                    .map(|f| self.fair_share_sort_key(job_id, f).2),
            };

            let evaluated = |decision, now| Scheduling::evaluated(decision, now, Some(rank));

            if spec.off_hours
                && !rt.time_limit.is_some_and(|limit| {
                    !limit.is_zero()
                        && off_hours_remaining.is_some_and(|remaining| limit <= remaining)
                })
            {
                self.record_wait(job_id, evaluated(Decision::OffHours, SystemTime::now()));
                continue;
            }
            let required_memory = self.host_memory(rt);
            let reason = Usage::current(self, spec, rt).wait_reason(self, &quotas, spec, rt);
            let can_protect = backfill.is_none() && self.backfill.enabled && rt.gpus >= 2;
            // A temporary limit can clear at the same time as the blocking
            // GPUs. A job exceeding even an idle machine's limits cannot.
            if let Some(blocker) = reason.filter(|_| {
                !can_protect
                    || Usage::default()
                        .wait_reason(self, &quotas, spec, rt)
                        .is_some()
            }) {
                self.record_wait(job_id, evaluated(blocker, SystemTime::now()));
                continue;
            }
            let mut candidates = available_gpus.clone();
            self.reorder_usable_gpus(job_id, &mut candidates);
            candidates.dedup();
            let mut gpu_blocker = used.retain_compatible(&mut candidates, rt);
            let count = rt.gpus as usize;
            let waiting_for_devices = candidates.len() < count;
            let now = SystemTime::now();
            if !waiting_for_devices && count > 0 {
                gpu_blocker = self.retain_reservable(
                    job_id,
                    RunWindow::new(now, rt.time_limit),
                    &used,
                    &mut candidates,
                    None,
                );
            }
            if candidates.len() < count || reason.is_some() {
                let blocker = reason
                    .or(gpu_blocker)
                    .expect("failed admission has a blocker");
                let mut result = evaluated(blocker, now);
                if can_protect && waiting_for_devices {
                    backfill = Backfill::plan(
                        self,
                        job_id,
                        &candidates,
                        &mut used,
                        off_hours_remaining,
                        &quotas,
                    );
                    result.backfill = backfill.as_ref().map(|plan| plan.protection(now));
                }
                self.record_wait(job_id, result);
                continue;
            }

            let long = backfill
                .as_mut()
                .filter(|plan| !plan.fits_gap(rt.time_limit, now));
            if let Some(plan) = long.as_ref() {
                if let Err(constraint) = plan.allow_long_job(self, job_id, &quotas, &mut candidates)
                {
                    self.record_wait(
                        job_id,
                        evaluated(plan.blocked(rt.time_limit, now, constraint), now),
                    );
                    continue;
                }
            }
            let (gpus, basis) = match self.gpu_allocation_strategy {
                GpuAllocationStrategy::Topology => {
                    self.gpu_topology
                        .select(&candidates, count, |gpu| used.is_idle(gpu))
                }
                strategy => {
                    let basis = if count == candidates.len() {
                        PlacementBasis::OnlyChoice
                    } else if strategy == GpuAllocationStrategy::Random {
                        PlacementBasis::Random
                    } else {
                        PlacementBasis::Sequential
                    };
                    (GpuIds::from_slice(&candidates[..count]), basis)
                }
            };
            if let Some(plan) = long.as_ref() {
                if !plan.preserves_counts(self, &used, job_id, &gpus) {
                    let blocker = plan.blocked(rt.time_limit, now, BackfillConstraint::Reservation);
                    self.record_wait(job_id, evaluated(blocker, now));
                    continue;
                }
            }
            if self.transition_job_state(job_id, JobState::Running, None) == Some(true) {
                let used_spare = long.is_some();
                if let Some(plan) = long {
                    plan.consume(self, job_id, &gpus);
                }
                let strategy = self.gpu_allocation_strategy;
                let rt = self.get_job_runtime_mut(job_id).expect("just started");
                if count > 0 {
                    let mut result = evaluated(
                        Decision::Selected {
                            strategy,
                            basis,
                            candidates: candidates.len(),
                        },
                        now,
                    );
                    result.backfill = backfill.as_ref().map(|plan| {
                        let protected_job_id = plan.head;
                        if used_spare {
                            BackfillRole::SpareCapacity { protected_job_id }
                        } else {
                            BackfillRole::FitsGap { protected_job_id }
                        }
                    });
                    rt.record_decision(result);
                }
                rt.gpu_ids = Some(gpus);
                used.record(rt, true);
                self.available_memory_mb -= required_memory;
                job_ids_to_execute.push(job_id);
            } else {
                self.record_wait(job_id, evaluated(Decision::DispatchDeferred, now));
            }
        }

        // Clone jobs only once after all allocations are done
        job_ids_to_execute
            .into_iter()
            .filter_map(|id| self.get_job(id))
            .collect()
    }

    /// Compute a fair-share factor in `(0, 1]` for each user, combining decayed
    /// historical usage with live usage from currently running jobs. A higher
    /// factor means the user is more underserved and should be scheduled sooner.
    ///
    /// The factor is `2^(-level)` where `level = (usage / total_usage) * N` and
    /// `N` is the number of users with usage: a user at exactly their fair share
    /// (1/N of total) has level 1 (factor 0.5), an idle user approaches 1, and a
    /// resource hog approaches 0. With no recorded usage every user maps to 1.0,
    /// which falls back to the existing ordering. Users absent from the returned
    /// map (brand-new users) should be treated as factor 1.0 by callers.
    pub(super) fn fair_share_factors(&self, now: i64) -> HashMap<CompactString, f64> {
        let half_life = self.fair_share_half_life_secs;

        // Effective usage = decayed historical credit + live running usage.
        let mut effective: HashMap<CompactString, f64> = HashMap::new();
        for (user, usage) in &self.fair_share_usage {
            let decayed = usage.decayed_to(now, half_life);
            if decayed > 0.0 {
                *effective.entry(user.clone()).or_insert(0.0) += decayed;
            }
        }

        for (idx, rt) in self.job_runtimes.iter().enumerate() {
            if rt.state != JobState::Running || rt.gpus == 0 {
                continue;
            }
            let Some(started) = rt.started_at else {
                continue;
            };
            let Some(spec) = self.job_specs.get(idx) else {
                continue;
            };
            let started_unix = started
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(now);
            let elapsed = (now - started_unix).max(0) as f64;
            *effective.entry(spec.submitted_by.clone()).or_insert(0.0) += rt.gpus as f64 * elapsed;
        }

        let total: f64 = effective.values().sum();
        let n = effective.len();
        effective
            .into_iter()
            .map(|(user, usage)| {
                let factor = if total <= f64::EPSILON || n == 0 {
                    1.0
                } else {
                    let level = (usage / total) * n as f64;
                    2.0_f64.powf(-level)
                };
                (user, factor)
            })
            .collect()
    }

    /// Composite ordering key for fair-share scheduling: regular jobs first,
    /// then priority band,
    /// then fair-share factor (higher = more underserved), then the existing
    /// time bonus and FIFO tie-breakers. The factor is quantized to an integer
    /// so the key stays `Ord` without a float-ordering dependency.
    fn fair_share_sort_key(
        &self,
        job_id: u32,
        factors: &HashMap<CompactString, f64>,
    ) -> (bool, u8, u64, u32, std::cmp::Reverse<u32>) {
        let Some((spec, rt)) = self.get_job_parts(job_id) else {
            return (false, 0, 0, 0, std::cmp::Reverse(job_id));
        };
        let factor = factors.get(&spec.submitted_by).copied().unwrap_or(1.0);
        let factor_q = (factor.clamp(0.0, 1.0) * 1_000_000_000.0) as u64;
        let time_bonus = Self::calculate_time_bonus(&rt.time_limit);
        (
            !spec.off_hours,
            rt.priority,
            factor_q,
            time_bonus,
            std::cmp::Reverse(job_id),
        )
    }

    /// Phase 2: Execute jobs (call executor - can be done WITHOUT holding lock)
    /// This is separated so the caller can release locks before doing I/O
    /// Returns execution results WITHOUT modifying state
    pub fn execute_jobs_no_lock(&self, jobs: &[Job]) -> Vec<(u32, Result<(), String>)> {
        if self.executor.is_none() {
            tracing::warn!("Scheduler has no executor, cannot execute jobs");
            return Vec::new();
        }

        let executor = self.executor.as_ref().unwrap();
        let mut results = Vec::new();

        for job in jobs {
            match executor.execute(job) {
                Ok(_) => {
                    tracing::info!("Executing job: {job:?}");
                    results.push((job.id, Ok(())));
                }
                Err(e) => {
                    tracing::error!("Failed to execute job {}: {e:?}", job.id);
                    results.push((job.id, Err(e.to_string())));
                }
            }
        }

        results
    }

    /// Handle execution failures by marking jobs as failed and releasing resources
    /// Should be called WITH a lock after execute_jobs_no_lock
    pub fn handle_execution_failures(&mut self, results: &[(u32, Result<(), String>)]) {
        for (job_id, result) in results {
            if result.is_err() {
                let Some((had_gpus, required_memory)) = (|| {
                    let unified = self.unified_memory;
                    let rt = self.get_job_runtime_mut(*job_id)?;
                    let had_gpus = rt.gpu_ids.take().is_some();
                    let required_memory = Self::effective_host_memory_mb(
                        unified,
                        rt.memory_limit_mb,
                        rt.gpu_memory_limit_mb,
                        rt.gpus,
                    );
                    Some((had_gpus, required_memory))
                })() else {
                    continue;
                };

                // Keep previous behavior: return `true` (job exists) even if transition isn't valid,
                // and always release resources when they were allocated.
                self.transition_job_state(*job_id, JobState::Failed, None);

                // Return memory if we had allocated GPUs (i.e. we were running).
                if had_gpus {
                    self.available_memory_mb =
                        self.available_memory_mb.saturating_add(required_memory);
                    // Note: GPUs will be returned in next refresh cycle.
                }
            }
        }
    }

    /// Legacy method for backward compatibility - calls both phases
    #[deprecated(
        note = "Use prepare_jobs_for_execution + execute_jobs_no_lock for better performance"
    )]
    pub fn schedule_jobs(&mut self) -> Vec<(u32, Result<(), String>)> {
        // Guard: Check executor exists before mutating state
        if self.executor.is_none() {
            tracing::warn!("Scheduler has no executor, cannot schedule jobs");
            return Vec::new();
        }

        let jobs_to_execute = self.prepare_jobs_for_execution();
        let results = self.execute_jobs_no_lock(&jobs_to_execute);
        self.handle_execution_failures(&results);
        results
    }

    /// Update GPU slot availability
    pub fn update_gpu_slots(&mut self, new_slots: HashMap<GpuUuid, GPUSlot>) {
        // New physical indices may belong to different devices.
        self.gpu_topology = GpuTopology::default();
        self.gpu_slots = new_slots;
    }

    /// Update total and available memory
    pub fn update_memory(&mut self, total_memory_mb: u64) {
        self.total_memory_mb = total_memory_mb;
        self.refresh_available_memory();
    }

    pub(crate) fn gpu_slots(&self) -> &HashMap<GpuUuid, GPUSlot> {
        &self.gpu_slots
    }

    /// Get a reference to gpu_slots for external access
    pub fn gpu_slots_mut(&mut self) -> &mut HashMap<GpuUuid, GPUSlot> {
        &mut self.gpu_slots
    }

    /// Get the state path
    pub fn state_path(&self) -> &PathBuf {
        &self.state_path
    }

    /// Get the next job ID
    pub fn next_job_id(&self) -> u32 {
        self.next_job_id
    }

    /// Get total memory in MB
    pub fn total_memory_mb(&self) -> u64 {
        self.total_memory_mb
    }

    /// Get available memory in MB
    pub fn available_memory_mb(&self) -> u64 {
        self.available_memory_mb
    }

    /// Set the next job ID
    pub fn set_next_job_id(&mut self, id: u32) {
        self.next_job_id = id;
    }

    /// Rebuild user jobs index from current jobs
    /// Should be called after loading state from disk
    pub fn rebuild_user_jobs_index(&mut self) {
        self.user_jobs_index.clear();
        self.state_jobs_index.clear();
        self.project_jobs_index.clear();
        self.dependents_graph.clear();
        self.dependency_runtimes = vec![DependencyRuntime::default(); self.job_specs.len()];
        self.ready_heap.clear();
        self.group_running_count.clear();
        self.quota_usage.clear();

        self.check_invariant();

        for (idx, spec) in self.job_specs.iter().enumerate() {
            let rt = &mut self.job_runtimes[idx];
            // A persisted resource label is from a previous pass. The
            // readiness rebuild below restores dependency and time gates.
            if rt.state == JobState::Queued {
                rt.reason = None;
                rt.scheduling = None;
            }

            // Rebuild user index.
            self.user_jobs_index
                .entry(spec.submitted_by.clone())
                .or_default()
                .push(rt.id);

            // Rebuild state index.
            self.state_jobs_index
                .entry(rt.state)
                .or_default()
                .push(rt.id);

            // Rebuild project index.
            if let Some(ref project) = spec.project {
                self.project_jobs_index
                    .entry(project.clone())
                    .or_default()
                    .push(rt.id);
            }

            // Rebuild group running count index.
            if rt.state == JobState::Running {
                if let Some(group_id) = rt.group_id {
                    *self.group_running_count.entry(group_id).or_insert(0) += 1;
                }
                // Rebuild quota usage index.
                self.quota_usage
                    .record_running(&spec.submitted_by, spec.project.as_ref(), rt.gpus);
            }
        }

        let job_ids: Vec<u32> = self.job_runtimes.iter().map(|rt| rt.id).collect();
        for job_id in &job_ids {
            let Some(spec) = self.get_job_spec(*job_id) else {
                continue;
            };
            let deps = Self::normalized_dependency_ids(spec);
            self.insert_job_dependencies_index(*job_id, &deps);
        }

        for job_id in job_ids {
            let dep_rt = self.build_dependency_runtime(job_id);
            self.set_dependency_runtime(job_id, dep_rt);
            self.sync_queued_wait_reason(job_id);
            self.enqueue_if_ready(job_id);
        }
    }

    /// Get the sorted list of job IDs for a state.
    ///
    /// This is primarily intended for API/query paths to avoid scanning all jobs.
    pub fn job_ids_by_state(&self, state: JobState) -> Option<&[u32]> {
        self.state_jobs_index.get(&state).map(|v| v.as_slice())
    }

    /// Get count of jobs by state for monitoring
    pub fn get_job_counts_by_state(&self) -> std::collections::HashMap<JobState, usize> {
        self.state_jobs_index
            .iter()
            .map(|(&state, ids)| (state, ids.len()))
            .collect()
    }

    /// Get all jobs submitted by a specific user using the index for O(n) performance
    /// where n is the number of jobs by that user (not total jobs)
    pub fn get_jobs_by_user(&self, username: &str) -> Vec<Job> {
        let Some(job_ids) = self.user_jobs_index.get(username) else {
            return Vec::new();
        };

        job_ids.iter().filter_map(|&id| self.get_job(id)).collect()
    }

    /// Get the sorted list of job IDs submitted by a user.
    ///
    /// This is primarily intended for API/query paths to avoid scanning all jobs.
    pub fn job_ids_by_user(&self, username: &str) -> Option<&[u32]> {
        self.user_jobs_index.get(username).map(|v| v.as_slice())
    }

    // ===== GPU Reservation Methods =====
}
