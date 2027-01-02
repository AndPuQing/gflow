use super::gpu::GpuObservations;
use super::*;
use crate::multicall::gflowd::events::{EventBus, SchedulerEvent};
use crate::multicall::shared::{stream::GRACE, Action, LeaseReport, Report, Work};
use gflow::core::job::{Attempt, AttemptPhase};
use std::time::{Instant, SystemTime};
use tokio::sync::mpsc;

// One bounded wake channel per active UID. Multiple changes coalesce into
// one fresh snapshot. Heartbeats never walk queued jobs or trigger a dispatch.
pub(super) struct RunnerLink {
    seen: Instant,
    wake: mpsc::Sender<()>,
}

pub(super) struct LeaseLink {
    seen: Instant,
    confirmed: bool,
}

impl Default for LeaseLink {
    fn default() -> Self {
        Self {
            seen: Instant::now(),
            confirmed: false,
        }
    }
}

pub(in crate::multicall::gflowd) struct LeaseExecutor;

impl Executor for LeaseExecutor {
    fn kind(&self) -> &'static str {
        "lease"
    }
    fn execute(&self, _: &Job) -> Result<()> {
        bail!("A lease must be collected by its submitter")
    }
    fn annotate_liveness(&self, _: &mut [Job]) {}
}

impl SchedulerRuntime {
    pub(in crate::multicall::gflowd) fn runner_missing(&self, id: u32) -> bool {
        if let Some(link) = self.lease_links.get(&id) {
            return link.seen.elapsed() > GRACE;
        }
        // Queued jobs share the runner's liveness. A submission can precede
        // its first connection (or gbatch may exit before waking the runner).
        let Some(spec) = self.scheduler.get_job_spec(id) else {
            return false;
        };
        let submitted = spec
            .submitted_at
            .and_then(|t| t.elapsed().ok())
            .unwrap_or_default();
        submitted > GRACE
            && spec.shared.as_ref().is_some_and(|s| {
                self.runners
                    .get(&s.owner_uid)
                    .is_none_or(|link| link.seen.elapsed() > GRACE)
            })
    }

    pub(super) fn uncertain_grant(&self, id: u32) -> bool {
        self.lease_links
            .get(&id)
            .is_none_or(|w| !w.confirmed || w.seen.elapsed() > GRACE)
    }

    pub(super) fn notify(&self, id: u32) {
        if let Some(link) = self
            .scheduler
            .get_job_spec(id)
            .and_then(|spec| spec.shared.as_ref())
            .and_then(|s| self.runners.get(&s.owner_uid))
        {
            let _ = link.wake.try_send(());
        }
    }

    // Reclaiming a lease or cancelling a dependency can remove the last
    // pending job of another runner. Let it observe the empty queue too.
    pub(super) fn notify_idle_runners(&mut self, owners: &HashSet<u32>) {
        self.runners.retain(|uid, link| {
            if owners.contains(uid) {
                return true;
            }
            let _ = link.wake.try_send(());
            !link.wake.is_closed()
        });
    }

    pub(in crate::multicall::gflowd) fn attach_runner(
        &mut self,
        uid: u32,
        events: &EventBus,
    ) -> mpsc::Receiver<()> {
        let (wake, rx) = mpsc::channel(1);
        self.runners.insert(
            uid,
            RunnerLink {
                seen: Instant::now(),
                wake,
            },
        );
        // A pending job may have been skipped while this user was offline.
        if self
            .job_ids_by_state(JobState::Queued)
            .unwrap_or_default()
            .iter()
            .any(|&id| self.owned_by(id, uid))
        {
            events.publish(SchedulerEvent::ScheduleRequested);
        }
        rx
    }

    fn has_backfill_candidate(&self) -> bool {
        self.scheduler.backfill.enabled
            && self
                .job_ids_by_state(JobState::Queued)
                .unwrap_or_default()
                .iter()
                .any(|&id| {
                    self.scheduler
                        .get_job_runtime(id)
                        .is_some_and(|rt| rt.gpus >= 2)
                })
    }

    pub(in crate::multicall::gflowd) fn runner_disconnected(&self, uid: u32, events: &EventBus) {
        // A displaced connection must not undo a new runner's protection.
        if self
            .runners
            .get(&uid)
            .is_some_and(|link| link.wake.is_closed())
            && self.has_backfill_candidate()
            && [JobState::Queued, JobState::Running]
                .into_iter()
                .any(|state| {
                    self.job_ids_by_state(state)
                        .unwrap_or_default()
                        .iter()
                        .any(|&id| self.owned_by(id, uid))
                })
        {
            events.publish(SchedulerEvent::ScheduleRequested);
        }
    }

    pub(super) fn request_stop(&mut self, id: u32, phase: AttemptPhase) -> bool {
        let Some((spec, rt)) = self.scheduler.get_job_parts_mut(id) else {
            return false;
        };
        if rt.state != JobState::Running {
            return false;
        }
        let Some(attempt) = spec.shared.as_mut().and_then(|s| s.attempt.as_mut()) else {
            return false;
        };
        if matches!(
            attempt.phase,
            AttemptPhase::Canceling | AttemptPhase::TimingOut
        ) {
            return true;
        }
        attempt.phase = phase;
        self.mark_dirty();
        // Wake the runner only after the stop phase is durably persisted.
        self.pending_stop_notifications
            .insert(id, self.dirty_generation);
        true
    }

    pub(super) fn reserve_attempt(&mut self, job: &mut Job) -> Result<()> {
        let slots = self.scheduler.gpu_slots();
        let gpu_uuids = job
            .gpu_ids
            .iter()
            .flatten()
            .map(|index| {
                slots
                    .iter()
                    .find(|(_, slot)| slot.index == *index)
                    .map(|(uuid, _)| uuid.clone())
                    .context("Missing GPU UUID")
            })
            .collect::<Result<Vec<_>>>()?;
        let shared = job.shared.as_mut().context("Missing authenticated owner")?;
        // Retries in gflow get a fresh job ID. The attempt number follows the
        // retry lineage, while an RPC retry always uses the original key.
        let number = job
            .retried_from
            .and_then(|id| self.scheduler.get_job_spec(id))
            .and_then(|s| s.shared.as_ref())
            .and_then(|s| s.attempt.as_ref())
            .map_or(1, |a| a.number.saturating_add(1));
        shared.attempt = Some(Attempt {
            number,
            gpu_uuids,
            phase: AttemptPhase::Launching,
            acknowledged: false,
        });
        let (spec, _) = self
            .scheduler
            .get_job_parts_mut(job.id)
            .context("Missing job")?;
        spec.shared = job.shared.clone();
        self.lease_links.insert(job.id, LeaseLink::default());
        Ok(())
    }

    /// Restore every lease before handling HTTP or starting any new dispatch.
    /// Only the matching runner can confirm a running job after a restart.
    pub(in crate::multicall::gflowd) fn recover_leases(&mut self) -> Result<()> {
        for job in self.jobs().into_iter().filter(|j| !j.state.is_final()) {
            let shared = job.shared.as_ref().context("Missing shared job settings")?;
            anyhow::ensure!(
                self.scheduler.environments.contains_key(&shared.environment_id),
                "Job {} has no saved environment. Drain older shared jobs with the previous version before upgrading.",
                job.id
            );
            if job.state != JobState::Running {
                continue;
            }
            self.lease_links.entry(job.id).or_default();
            let attempt = job
                .shared
                .and_then(|s| s.attempt)
                .context("Missing durable lease")?;
            anyhow::ensure!(
                attempt.gpu_uuids.len() == job.gpus as usize,
                "Incomplete GPU lease"
            );
            // An absent device is not schedulable. Remap all present UUIDs,
            // never retain stale indices or block unrelated devices.
            let ids: gflow::core::job::GpuIds = attempt
                .gpu_uuids
                .iter()
                .filter_map(|uuid| self.scheduler.gpu_slots().get(uuid).map(|slot| slot.index))
                .collect();
            self.scheduler.get_job_runtime_mut(job.id).unwrap().gpu_ids =
                (!ids.is_empty()).then_some(ids);
        }
        self.refresh_gpu_slots();
        self.mark_dirty();
        self.persist_shared_changes()
    }

    async fn settle(
        &mut self,
        job: Job,
        code: Option<i32>,
        observations: Option<&GpuObservations>,
    ) -> Result<SchedulerEvent> {
        let id = job.id;
        let phase = job
            .shared
            .as_ref()
            .and_then(|s| s.attempt.as_ref())
            .context("Missing attempt")?
            .phase;
        let final_state = match phase {
            AttemptPhase::Canceling => {
                self.scheduler.cancel_job(id, None);
                JobState::Cancelled
            }
            AttemptPhase::TimingOut => {
                self.timeout_job(id).await;
                JobState::Timeout
            }
            _ => match code {
                Some(0) => {
                    self.finish_job(id).await;
                    JobState::Finished
                }
                Some(_) => {
                    self.fail_job(id).await;
                    JobState::Failed
                }
                None => {
                    self.scheduler.mark_unknown(id);
                    JobState::Unknown
                }
            },
        };
        self.lease_links.remove(&id);
        self.mark_dirty();
        if let Some(observations) = observations {
            if observations.seq > self.last_applied_gpu_sample {
                self.apply_gpu_observations_sampled(observations);
            } else {
                self.reconcile_gpu_slots();
            }
        } else {
            // Do not run synchronous NVML FFI while holding the write lock.
            // Reconcile cached state and fail closed on the freed GPUs so an
            // unverified exit cannot expose a busy device.
            self.reconcile_gpu_slots();
            if let Some(indices) = &job.gpu_ids {
                for slot in self.scheduler.gpu_slots_mut().values_mut() {
                    if indices.contains(&slot.index) && slot.available {
                        slot.available = false;
                        slot.reason = Some(gflow::core::gpu::GpuSlotReason::SampleFailed(
                            "GPU observation unavailable on exit".into(),
                        ));
                    }
                }
            }
        }
        Ok(SchedulerEvent::JobCompleted {
            job_id: id,
            final_state,
            gpu_ids: job.gpu_ids,
            memory_mb: job.memory_limit_mb,
        })
    }

    #[allow(dead_code)]
    pub(in crate::multicall::gflowd) fn reclaim(
        &mut self,
        id: u32,
        events: &EventBus,
    ) -> Result<()> {
        let job = self.get_job(id).context("Unknown job")?;
        anyhow::ensure!(
            job.state == JobState::Running && self.runner_missing(id),
            "Only a detached job can be reclaimed"
        );
        let attempt = job
            .shared
            .as_ref()
            .and_then(|s| s.attempt.as_ref())
            .context("Missing lease")?;
        let samples = self.observe_gpu_processes();
        for uuid in &attempt.gpu_uuids {
            anyhow::ensure!(
                samples
                    .iter()
                    .any(|(u, p)| u == uuid && p.as_ref().is_ok_and(Vec::is_empty)),
                "GPU {uuid} is busy or NVML could not verify it"
            );
        }
        anyhow::ensure!(self.scheduler.mark_unknown(id), "Could not settle job");
        self.lease_links.remove(&id);
        self.mark_dirty();
        self.refresh_gpu_slots();
        self.persist_shared_changes()?;
        events.publish(SchedulerEvent::JobCompleted {
            job_id: id,
            final_state: JobState::Unknown,
            gpu_ids: job.gpu_ids,
            memory_mb: job.memory_limit_mb,
        });
        Ok(())
    }

    async fn apply_reports_inner(
        &mut self,
        uid: u32,
        reports: Vec<LeaseReport>,
        observations: Option<&GpuObservations>,
    ) -> Result<(bool, Vec<SchedulerEvent>, bool)> {
        let mut exited = false;
        let mut schedulable = false;
        let mut new_gpu_lease = false;
        let mut deferred_events = Vec::new();
        for LeaseReport { id, token, report } in reports {
            exited |= matches!(report, Report::Exited(_));
            let (spec, rt) = self
                .scheduler
                .get_job_parts_mut(id)
                .context("Unknown job")?;
            let shared = spec.shared.as_mut().context("Not a lease")?;
            anyhow::ensure!(
                shared.owner_uid == uid && shared.token == token,
                "Invalid lease identity"
            );
            if rt.state.is_final() {
                // The previous response may have been lost after settling a job.
                continue;
            }
            anyhow::ensure!(rt.state == JobState::Running, "Unexpected job report");
            let attempt = shared.attempt.as_mut().context("Missing attempt")?;
            match report {
                Report::Exited(code) => {
                    let job = self.get_job(id).context("Missing job")?;
                    deferred_events.push(self.settle(job, code, observations).await?);
                }
                Report::Running => {
                    let link = self.lease_links.entry(id).or_default();
                    // A recovered or newly confirmed sharing grant may allow
                    // other work on this card. Ordinary heartbeats do not.
                    if rt.gpus > 0 && (!link.confirmed || link.seen.elapsed() > GRACE) {
                        schedulable |= rt.gpu_sharing_mode == GpuSharingMode::Shared;
                        new_gpu_lease = true;
                    }
                    link.seen = Instant::now();
                    link.confirmed = true;
                    if !attempt.acknowledged {
                        attempt.acknowledged = true;
                        if attempt.phase == AttemptPhase::Launching {
                            attempt.phase = AttemptPhase::Running;
                        }
                        self.mark_dirty();
                    }
                }
            }
        }
        if let Some(link) = self.runners.get_mut(&uid) {
            schedulable |= link.seen.elapsed() > GRACE;
            link.seen = Instant::now();
        }
        let schedule_requested = schedulable || (new_gpu_lease && self.has_backfill_candidate());
        Ok((exited, deferred_events, schedule_requested))
    }

    /// Only active attempts are reported. Return a fresh snapshot for exits
    /// (including replayed exits) so the runner can remove its durable markers.
    #[allow(dead_code)]
    pub(in crate::multicall::gflowd) async fn apply_reports(
        &mut self,
        uid: u32,
        reports: Vec<LeaseReport>,
        events: &EventBus,
    ) -> Result<bool> {
        let observations = reports
            .iter()
            .any(|report| matches!(report.report, Report::Exited(_)))
            .then(|| self.gpu_observation_plan(true).sample());
        let (exited, deferred_events, schedule_requested) = self
            .apply_reports_inner(uid, reports, observations.as_ref())
            .await?;
        self.persist_shared_changes()?;
        for event in deferred_events {
            events.publish(event);
        }
        if schedule_requested {
            events.publish(SchedulerEvent::ScheduleRequested);
        }
        Ok(exited)
    }

    /// Production path: settle reports under the state lock, then persist and
    /// publish events after the lock is released.
    pub(in crate::multicall::gflowd) async fn apply_reports_unpersisted(
        &mut self,
        uid: u32,
        reports: Vec<LeaseReport>,
        observations: Option<&GpuObservations>,
    ) -> Result<(bool, Vec<SchedulerEvent>, bool, bool)> {
        let dirty_before = self.dirty_generation;
        let (exited, events, schedule_requested) =
            self.apply_reports_inner(uid, reports, observations).await?;
        let changed = self.dirty_generation != dirty_before;
        Ok((exited, events, schedule_requested, changed))
    }

    fn owned_by(&self, id: u32, uid: u32) -> bool {
        self.scheduler
            .get_job_spec(id)
            .and_then(|s| s.shared.as_ref())
            .is_some_and(|s| s.owner_uid == uid)
    }

    /// Return a fresh snapshot, including unacknowledged grants after a restart.
    /// Never transmit the pending queue or resend payloads for running jobs.
    #[allow(dead_code)]
    pub(in crate::multicall::gflowd) fn work(&mut self, uid: u32) -> Result<Work> {
        self.persist_shared_changes()?;
        self.work_unpersisted(uid)
    }

    pub(in crate::multicall::gflowd) fn work_unpersisted(&mut self, uid: u32) -> Result<Work> {
        let mut work = Work {
            pending: [JobState::Queued, JobState::Hold].into_iter().any(|state| {
                self.job_ids_by_state(state)
                    .unwrap_or_default()
                    .iter()
                    .any(|&id| self.owned_by(id, uid))
            }),
            ..Default::default()
        };
        for &id in self.job_ids_by_state(JobState::Running).unwrap_or_default() {
            let Some(shared) = self
                .scheduler
                .get_job_spec(id)
                .and_then(|s| s.shared.as_ref())
                .filter(|s| s.owner_uid == uid)
            else {
                continue;
            };
            let attempt = shared.attempt.as_ref().context("Missing attempt")?;
            let action = match attempt.phase {
                AttemptPhase::Launching => {
                    let key = shared.environment_id;
                    let environment = self
                        .scheduler
                        .environments
                        .get(&key)
                        .context("Missing submission environment")?;
                    work.environments
                        .entry(key)
                        .or_insert_with(|| environment.clone());
                    Action::Launch(Box::new(self.get_job(id).context("Missing job")?))
                }
                AttemptPhase::Running => Action::Watch,
                AttemptPhase::Canceling | AttemptPhase::TimingOut => Action::Cancel {
                    unconfirmed: !attempt.acknowledged,
                },
            };
            work.assignments.push((id, shared.token, action));
        }
        Ok(work)
    }
}

pub(super) async fn dispatch(state: &SharedState, events: &EventBus) {
    // Flush pending mutations and sample NVML outside the scheduler lock.
    if !super::persistence::persist_pending_state(state, false).await {
        return;
    }
    let observation_plan = { state.read().await.gpu_observation_plan(true) };
    let Some(observations) = super::gpu::sample_observation_plan(observation_plan).await else {
        return;
    };

    let (grants, applied_changes) = {
        let mut rt = state.write().await;
        let changes = rt.apply_gpu_observations_sampled(&observations);
        let off_hours = rt.off_hours.and_then(|w| w.remaining(SystemTime::now()));
        let jobs = {
            let SchedulerRuntime {
                scheduler,
                runners,
                lease_links,
                ..
            } = &mut *rt;
            let runners = &*runners;
            let leases = &*lease_links;
            scheduler.prepare_ready_jobs(off_hours, |spec, job| {
                let Some(shared) = &spec.shared else {
                    return false;
                };
                let online = runners
                    .get(&shared.owner_uid)
                    .is_some_and(|link| !link.wake.is_closed() && link.seen.elapsed() <= GRACE);
                // A disconnected or stale grant still occupies the GPU but cannot
                // promise capacity for backfill. Only the runner can settle it.
                online
                    && (job.state == JobState::Queued
                        || (shared
                            .attempt
                            .as_ref()
                            // TimingOut still holds its lease. Keep the expired
                            // deadline so no new loan fits during graceful shutdown.
                            .is_some_and(|a| {
                                matches!(a.phase, AttemptPhase::Running | AttemptPhase::TimingOut)
                            })
                            && leases.get(&job.id).is_some_and(|lease| {
                                lease.confirmed && lease.seen.elapsed() <= GRACE
                            })))
            })
        };
        if jobs.is_empty() {
            return;
        }
        rt.mark_dirty();
        let mut grants = Vec::new();
        let latest_admission = rt
            .last_gpu_observations
            .as_ref()
            .map(|obs| obs.admission.clone())
            .unwrap_or_default();
        for mut job in jobs {
            if let Err(reason) = rt.check_job_gpu_admission_observed(&job, &latest_admission) {
                rt.retry_gpu_admission = true;
                rt.scheduler.defer_gpu_dispatch(job.id, reason);
                continue;
            }
            if let Err(error) = rt.reserve_attempt(&mut job) {
                tracing::error!(%error, id = job.id, "Deferring incomplete assignment");
                rt.scheduler.defer_gpu_dispatch(
                    job.id,
                    gflow::core::job::scheduling::Decision::DispatchDeferred,
                );
                continue;
            }
            grants.push(job.id);
        }
        // Re-project GPU availability against the newest applied sample before
        // releasing the write lock so granted GPUs immediately show unavailable.
        let mut changes = changes;
        changes.extend(rt.reconcile_gpu_slots());
        (grants, changes)
    };

    if !super::persistence::persist_pending_state(state, false).await {
        tracing::error!("Refusing to grant unpersisted leases");
        return;
    }

    let mut rt = state.write().await;
    for id in grants {
        rt.notify(id);
    }
    rt.publish_polled_gpu_changes(events, applied_changes);
}

/// Sample full GPU observations off the state lock for shared report handling.
pub async fn sample_observations(state: &SharedState) -> Option<GpuObservations> {
    let plan = { state.read().await.gpu_observation_plan(true) };
    super::gpu::sample_observation_plan(plan).await
}

/// Async reclaim path: verify idle GPUs from an off-lock sample, then settle
/// under a brief state lock and persist outside the lock.
pub async fn reclaim_async(state: &SharedState, id: u32, events: &Arc<EventBus>) -> Result<()> {
    // Validate the cheap state conditions before sampling NVML.
    {
        let rt = state.read().await;
        let job = rt.get_job(id).context("Unknown job")?;
        anyhow::ensure!(
            job.state == JobState::Running && rt.runner_missing(id),
            "Only a detached job can be reclaimed"
        );
    }
    let observation_plan = { state.read().await.gpu_observation_plan(true) };
    let observations = super::gpu::sample_observation_plan(observation_plan)
        .await
        .context("GPU observation task failed")?;

    let event = {
        let mut rt = state.write().await;
        let job = rt.get_job(id).context("Unknown job")?;
        anyhow::ensure!(
            job.state == JobState::Running && rt.runner_missing(id),
            "Only a detached job can be reclaimed"
        );
        let attempt = job
            .shared
            .as_ref()
            .and_then(|s| s.attempt.as_ref())
            .context("Missing lease")?;
        for uuid in &attempt.gpu_uuids {
            anyhow::ensure!(
                observations
                    .processes
                    .iter()
                    .any(|(u, p)| { u == uuid && p.as_ref().is_ok_and(Vec::is_empty) }),
                "GPU {uuid} is busy or NVML could not verify it"
            );
        }
        anyhow::ensure!(rt.scheduler.mark_unknown(id), "Could not settle job");
        rt.lease_links.remove(&id);
        rt.mark_dirty();
        if observations.seq > rt.last_applied_gpu_sample {
            rt.apply_gpu_observations_sampled(&observations);
        } else {
            rt.reconcile_gpu_slots();
        }
        SchedulerEvent::JobCompleted {
            job_id: id,
            final_state: JobState::Unknown,
            gpu_ids: job.gpu_ids,
            memory_mb: job.memory_limit_mb,
        }
    };
    let state = Arc::clone(state);
    let events = Arc::clone(events);
    let persisted = tokio::spawn(async move {
        if super::persistence::persist_pending_state(&state, false).await {
            events.publish(event);
            true
        } else {
            false
        }
    })
    .await
    .unwrap_or(false);
    if !persisted {
        anyhow::bail!("Could not persist reclaimed lease");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gflow::core::job::SharedJob;
    use std::path::Path;
    use uuid::Uuid;

    fn runtime(dir: &Path, index: u32) -> SharedState {
        let mut rt = SchedulerRuntime::with_state_path(
            Box::new(LeaseExecutor),
            dir.into(),
            None,
            Default::default(),
            Default::default(),
            Default::default(),
        )
        .unwrap();
        rt.nvml = None;
        rt.fake_gpu_processes = Some(HashMap::from([("GPU-test".into(), Vec::new())]));
        rt.scheduler.update_gpu_slots(HashMap::from([(
            "GPU-test".into(),
            GPUSlot {
                index,
                available: true,
                total_memory_mb: None,
                reason: None,
            },
        )]));
        rt.recover_leases().unwrap();
        Arc::new(RwLock::new(rt))
    }

    async fn submit(state: &SharedState) -> LeaseReport {
        let token = Uuid::new_v4();
        let environment_id = Uuid::new_v4();
        let mut job = Job::builder()
            .submitted_by("alice")
            .command("echo hello")
            .run_dir("/home/alice")
            .gpus(1)
            .max_retries(1)
            .build();
        job.shared = Some(Box::new(SharedJob {
            owner_uid: 1001,
            token,
            environment_id,
            argv: vec!["echo".into(), "hello".into()],
            ..Default::default()
        }));
        let mut rt = state.write().await;
        let id = rt.submit_job(job).await.unwrap().0;
        rt.scheduler
            .environments
            .insert(environment_id, vec![("VAR".into(), "value".into())]);
        rt.persist_shared_changes().unwrap();
        LeaseReport {
            id,
            token,
            report: Report::Running,
        }
    }

    async fn poll(state: &SharedState, reports: Vec<LeaseReport>) -> mpsc::Receiver<()> {
        let mut rt = state.write().await;
        let events = EventBus::new(8);
        let rx = rt.attach_runner(1001, &events);
        rt.apply_reports(1001, reports, &events).await.unwrap();
        rx
    }

    #[tokio::test]
    async fn runner_disconnection_respects_explicit_gates_and_edits_clear_old_evidence() {
        use gflow::core::job::scheduling::Decision;
        let dir = tempfile::tempdir().unwrap();
        let state = runtime(dir.path(), 0);
        let first = submit(&state).await.id;
        let queued = submit(&state).await.id;
        let mut rt = state.write().await;
        let (spec, _) = rt.scheduler.get_job_parts_mut(queued).unwrap();
        spec.submitted_at = Some(SystemTime::now() - GRACE - Duration::from_secs(1));
        rt.scheduler.prepare_jobs_for_execution();
        assert!(matches!(
            rt.get_job(queued).unwrap().scheduling.unwrap().decision,
            Decision::InsufficientGpus { .. }
        ));
        let observe = |rt: &SchedulerRuntime| {
            let mut job = rt.get_job(queued).unwrap();
            rt.annotate_lease(&mut job);
            job.scheduling.unwrap().decision
        };
        assert_eq!(observe(&rt), Decision::RunnerOffline);
        let (edited, _) = rt
            .update_job(
                queued,
                gflow::client::UpdateJobRequest {
                    gpus: Some(2),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(edited.scheduling.is_none() && edited.reason.is_none());
        rt.update_job(
            queued,
            gflow::client::UpdateJobRequest {
                depends_on_ids: Some(vec![first]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            observe(&rt),
            Decision::Dependency {
                job_id: Some(first)
            }
        );
        rt.scheduler.hold_job(queued);
        assert_eq!(observe(&rt), Decision::Held);
        rt.scheduler
            .release_job_at(queued, SystemTime::now() + Duration::from_secs(3600));
        assert!(matches!(observe(&rt), Decision::ScheduledTime { .. }));
    }

    async fn grant(state: &SharedState) -> LeaseReport {
        let job = submit(state).await;
        let mut rx = poll(state, vec![]).await;
        dispatch(state, &EventBus::new(8)).await;
        rx.try_recv().unwrap();
        job
    }

    #[tokio::test]
    async fn only_changes_wake_the_scheduler_and_the_current_runner() {
        let dir = tempfile::tempdir().unwrap();
        let state = runtime(dir.path(), 0);
        let job = submit(&state).await;
        let events = EventBus::new(8);
        let mut listener = events.subscribe();
        let mut rt = state.write().await;
        let old = rt.attach_runner(1001, &events);
        assert!(matches!(
            listener.try_recv().unwrap().event,
            SchedulerEvent::ScheduleRequested
        ));
        for _ in 0..3 {
            assert!(!rt.apply_reports(1001, vec![], &events).await.unwrap());
        }
        assert!(listener.is_empty());
        let mut current = rt.attach_runner(1001, &events);
        assert!(old.is_closed());
        assert!(matches!(
            listener.try_recv().unwrap().event,
            SchedulerEvent::ScheduleRequested
        ));
        drop(rt);

        dispatch(&state, &EventBus::new(8)).await;
        current.try_recv().unwrap();
        let mut rt = state.write().await;
        for _ in 0..3 {
            assert!(!rt.apply_reports(1001, vec![job], &events).await.unwrap());
        }
        assert!(listener.is_empty() && current.is_empty());
        assert!(!rt.dirty);
        assert!(rt.cancel_job(job.id).await);
        assert!(current.try_recv().is_err());
        rt.persist_shared_changes().unwrap();
        current.try_recv().unwrap();
        assert!(matches!(
            rt.work(1001).unwrap().assignments[0].2,
            Action::Cancel { .. }
        ));
    }

    #[tokio::test]
    async fn backfill_reacts_to_lease_confirmation_and_real_disconnects_only() {
        let dir = tempfile::tempdir().unwrap();
        let state = runtime(dir.path(), 0);
        let running = grant(&state).await;
        let pending = submit(&state).await;
        let mut rt = state.write().await;
        rt.scheduler.get_job_runtime_mut(pending.id).unwrap().gpus = 2;
        let events = EventBus::new(8);
        let old = rt.attach_runner(1001, &events);
        let current = rt.attach_runner(1001, &events);
        let mut listener = events.subscribe();
        drop(old);
        rt.runner_disconnected(1001, &events);
        assert!(listener.is_empty());
        rt.apply_reports(1001, vec![running], &events)
            .await
            .unwrap();
        assert!(matches!(
            listener.try_recv().unwrap().event,
            SchedulerEvent::ScheduleRequested
        ));
        rt.apply_reports(1001, vec![running], &events)
            .await
            .unwrap();
        assert!(listener.is_empty());
        drop(current);
        rt.runner_disconnected(1001, &events);
        assert!(matches!(
            listener.try_recv().unwrap().event,
            SchedulerEvent::ScheduleRequested
        ));
        assert_eq!(rt.get_job(running.id).unwrap().state, JobState::Running);
    }

    /// Prepare two online owners and two cards. Alice holds one while
    /// Bob waits for both. Use the real dispatch and lease state machine.
    async fn backfill_queue(
        state: &SharedState,
    ) -> (LeaseReport, u32, mpsc::Receiver<()>, mpsc::Receiver<()>) {
        let running = grant(state).await;
        let alice = poll(state, vec![running]).await;
        let pending = submit(state).await;
        let mut rt = state.write().await;
        rt.scheduler.gpu_slots_mut().insert(
            "GPU-second".into(),
            GPUSlot {
                index: 1,
                available: true,
                total_memory_mb: Some(8192),
                reason: None,
            },
        );
        rt.fake_gpu_processes
            .as_mut()
            .unwrap()
            .insert("GPU-second".into(), vec![]);
        rt.scheduler
            .get_job_runtime_mut(running.id)
            .unwrap()
            .time_limit = Some(Duration::from_secs(1200));
        let (spec, job) = rt.scheduler.get_job_parts_mut(pending.id).unwrap();
        spec.shared.as_mut().unwrap().owner_uid = 1002;
        spec.submitted_by = "bob".into();
        job.gpus = 2;
        job.priority = 90;
        rt.scheduler.rebuild_user_jobs_index();
        let bob = rt.attach_runner(1002, &EventBus::new(8));
        (running, pending.id, alice, bob)
    }

    #[tokio::test]
    async fn backfill_drops_protection_when_the_head_runner_disconnects() {
        let dir = tempfile::tempdir().unwrap();
        let state = runtime(dir.path(), 0);
        let (running, head, _alice, bob) = backfill_queue(&state).await;
        let next = submit(&state).await;
        let events = EventBus::new(8);
        dispatch(&state, &events).await;
        assert_eq!(
            state.read().await.get_job(next.id).unwrap().state,
            JobState::Queued
        );
        drop(bob);
        state.read().await.runner_disconnected(1002, &events);
        dispatch(&state, &events).await;
        let rt = state.read().await;
        assert_eq!(rt.get_job(next.id).unwrap().state, JobState::Running);
        assert_eq!(rt.get_job(head).unwrap().state, JobState::Queued);
        assert_eq!(rt.get_job(running.id).unwrap().state, JobState::Running);
    }

    #[tokio::test]
    async fn backfill_ignores_a_managed_gpu_when_nvml_fails() {
        let dir = tempfile::tempdir().unwrap();
        let state = runtime(dir.path(), 0);
        let (running, head, _alice, _bob) = backfill_queue(&state).await;
        let next = submit(&state).await;
        let mut rt = state.write().await;
        rt.apply_gpu_observations(
            &[
                ("GPU-test".into(), Err("lost device".into())),
                ("GPU-second".into(), Ok(vec![])),
            ],
            &HashMap::new(),
        );
        let jobs = rt.scheduler.prepare_jobs_for_execution();
        assert_eq!(jobs.iter().map(|j| j.id).collect::<Vec<_>>(), [next.id]);
        assert_eq!(jobs[0].gpu_ids.as_deref(), Some(&[1][..]));
        assert_eq!(rt.get_job(head).unwrap().state, JobState::Queued);
        assert_eq!(rt.get_job(running.id).unwrap().state, JobState::Running);
    }

    #[tokio::test]
    async fn backfill_timing_out_keeps_the_head_until_the_runner_exits() {
        let dir = tempfile::tempdir().unwrap();
        let state = runtime(dir.path(), 0);
        let (running, head, _alice, _bob) = backfill_queue(&state).await;
        let next = submit(&state).await;
        {
            let mut rt = state.write().await;
            rt.scheduler
                .get_job_runtime_mut(running.id)
                .unwrap()
                .started_at = Some(SystemTime::now() - Duration::from_secs(1205));
            rt.scheduler
                .get_job_runtime_mut(next.id)
                .unwrap()
                .time_limit = Some(Duration::from_secs(1));
            rt.scheduler.refresh_job_readiness(next.id);
            assert!(rt.request_stop(running.id, AttemptPhase::TimingOut));
        }
        let events = EventBus::new(8);
        dispatch(&state, &events).await;
        {
            let mut rt = state.write().await;
            assert_eq!(
                rt.get_job(next.id).unwrap().reason.as_deref(),
                Some(&gflow::core::job::JobStateReason::WaitingForBackfill(head))
            );
            assert_eq!(rt.get_job(running.id).unwrap().state, JobState::Running);
            rt.apply_reports(
                1001,
                vec![LeaseReport {
                    report: Report::Exited(None),
                    ..running
                }],
                &events,
            )
            .await
            .unwrap();
        }
        dispatch(&state, &events).await;
        let rt = state.read().await;
        assert_eq!(rt.get_job(running.id).unwrap().state, JobState::Timeout);
        assert_eq!(rt.get_job(head).unwrap().state, JobState::Running);
    }

    #[tokio::test]
    async fn cancelling_last_pending_job_wakes_idle_runner_after_save() {
        let dir = tempfile::tempdir().unwrap();
        let state = runtime(dir.path(), 0);
        let job = submit(&state).await;
        let mut runner = poll(&state, vec![]).await;
        let mut rt = state.write().await;
        assert!(rt.work(1001).unwrap().pending);
        assert!(rt.cancel_job(job.id).await);
        assert!(runner.is_empty());
        rt.persist_shared_changes().unwrap();
        runner.try_recv().unwrap();
        assert!(!rt.work(1001).unwrap().pending);
    }

    #[tokio::test]
    async fn dispatch_requires_a_live_runner_and_a_durable_lease() {
        let dir = tempfile::tempdir().unwrap();
        let state = runtime(dir.path(), 0);
        let job = submit(&state).await;
        drop(poll(&state, vec![]).await);
        dispatch(&state, &EventBus::new(8)).await;
        assert_eq!(
            state.read().await.get_job(job.id).unwrap().state,
            JobState::Queued
        );

        struct DirModeGuard {
            path: std::path::PathBuf,
        }
        impl Drop for DirModeGuard {
            fn drop(&mut self) {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o700));
            }
        }
        let mut rx = poll(&state, vec![]).await;
        let _restore = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
            DirModeGuard {
                path: dir.path().to_path_buf(),
            }
        };
        dispatch(&state, &EventBus::new(8)).await;
        assert_eq!(rx.try_recv(), Err(mpsc::error::TryRecvError::Disconnected));
        assert!(state.read().await.dirty);
        drop(state);
        drop(_restore);
        let restored = runtime(dir.path(), 0);
        assert_eq!(
            restored.read().await.get_job(job.id).unwrap().state,
            JobState::Queued
        );
    }

    #[tokio::test]
    async fn failed_stop_write_is_replayed_on_reconnect() {
        let dir = tempfile::tempdir().unwrap();
        let state = runtime(dir.path(), 0);
        let job = grant(&state).await;
        let rx = poll(&state, vec![job]).await;
        struct DirModeGuard {
            path: std::path::PathBuf,
        }
        impl Drop for DirModeGuard {
            fn drop(&mut self) {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o700));
            }
        }
        {
            let mut rt = state.write().await;
            assert!(rt.cancel_job(job.id).await);
        }
        let _restore = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
            DirModeGuard {
                path: dir.path().to_path_buf(),
            }
        };
        assert!(!persist_pending_state(&state, false).await);
        assert!(rx.is_closed());
        let mut rt = state.write().await;
        assert!(rt.work(1001).is_err());
        drop(_restore);
        let _new = rt.attach_runner(1001, &EventBus::new(8));
        let work = rt.work(1001).unwrap();
        assert!(matches!(
            work.assignments[0].2,
            Action::Cancel { unconfirmed: false }
        ));
        assert!(!rt.dirty);
    }

    #[tokio::test]
    async fn lost_grant_is_replayed_by_uuid_and_cancel_waits_for_exit() {
        let dir = tempfile::tempdir().unwrap();
        let job = grant(&runtime(dir.path(), 0)).await;
        let state = runtime(dir.path(), 1);
        assert_eq!(state.read().await.gpu_available(1), Some(false));
        let work = state.write().await.work(1001).unwrap();
        let [(id, token, Action::Launch(payload))] = &work.assignments[..] else {
            panic!("expected a replayed grant");
        };
        assert_eq!((*id, *token), (job.id, job.token));
        let meta = payload.shared.as_ref().unwrap();
        assert_eq!(meta.attempt.as_ref().unwrap().gpu_uuids, ["GPU-test"]);
        assert_eq!(meta.argv, ["echo", "hello"]);
        assert_eq!(work.environments[&meta.environment_id][0].1, "value");
        let mut running = poll(&state, vec![job]).await;
        let work = state.write().await.work(1001).unwrap();
        assert!(work.environments.is_empty());
        assert!(matches!(work.assignments[0].2, Action::Watch));
        assert!(state.write().await.cancel_job(job.id).await);
        assert!(running.try_recv().is_err());
        assert!(persist_pending_state(&state, false).await);
        running.try_recv().unwrap();
        drop(state);

        let state = runtime(dir.path(), 2);
        let work = state.write().await.work(1001).unwrap();
        assert!(matches!(
            work.assignments[0].2,
            Action::Cancel { unconfirmed: false }
        ));
        assert_eq!(state.read().await.gpu_available(2), Some(false));
        state.write().await.fake_gpu_processes =
            Some(HashMap::from([("GPU-test".into(), vec![123])]));
        drop(
            poll(
                &state,
                vec![LeaseReport {
                    report: Report::Exited(None),
                    ..job
                }],
            )
            .await,
        );
        let mut rt = state.write().await;
        assert_eq!(rt.get_job(job.id).unwrap().state, JobState::Cancelled);
        assert_eq!(rt.gpu_available(2), Some(false));
        rt.fake_gpu_processes = Some(HashMap::new());
        rt.refresh_gpu_slots();
        assert_eq!(rt.gpu_available(2), Some(false));
    }

    #[tokio::test]
    async fn cancel_can_overtake_a_grant_but_cannot_forget_an_acknowledgement() {
        let dir = tempfile::tempdir().unwrap();
        let state = runtime(dir.path(), 0);
        let job = grant(&state).await;
        assert!(state.write().await.cancel_job(job.id).await);
        let work = state.write().await.work(1001).unwrap();
        assert!(matches!(
            work.assignments[0].2,
            Action::Cancel { unconfirmed: true }
        ));
        drop(poll(&state, vec![job]).await);
        drop(state);
        let state = runtime(dir.path(), 0);
        let work = state.write().await.work(1001).unwrap();
        assert!(matches!(
            work.assignments[0].2,
            Action::Cancel { unconfirmed: false }
        ));
        assert_eq!(state.read().await.gpu_available(0), Some(false));
    }

    #[tokio::test]
    async fn detached_lease_requires_manual_reclaim_and_fresh_idle_sample() {
        let dir = tempfile::tempdir().unwrap();
        let state = runtime(dir.path(), 0);
        let job = grant(&state).await;
        let events = EventBus::new(8);
        let mut rt = state.write().await;
        assert!(rt.reclaim(job.id, &events).is_err());
        rt.lease_links.get_mut(&job.id).unwrap().seen -= GRACE;
        rt.fake_gpu_processes = None;
        assert!(rt.reclaim(job.id, &events).is_err());
        rt.fake_gpu_processes = Some(HashMap::from([("GPU-test".into(), vec![123])]));
        assert!(rt.reclaim(job.id, &events).is_err());
        rt.fake_gpu_processes = Some(HashMap::from([("GPU-test".into(), vec![])]));
        rt.refresh_gpu_slots();
        assert_eq!(rt.gpu_available(0), Some(false));
        rt.reclaim(job.id, &events).unwrap();
        assert_eq!(rt.gpu_available(0), Some(true));
        assert_eq!(rt.get_job(job.id).unwrap().state, JobState::Unknown);
    }

    #[tokio::test]
    async fn losing_an_exit_ack_does_not_duplicate_a_retry() {
        let dir = tempfile::tempdir().unwrap();
        let state = runtime(dir.path(), 0);
        let job = grant(&state).await;
        let exit = LeaseReport {
            report: Report::Exited(Some(7)),
            ..job
        };
        drop(poll(&state, vec![exit]).await);
        drop(state);
        let restored = runtime(dir.path(), 0);
        let _rx = poll(&restored, vec![exit]).await;
        assert_eq!(restored.read().await.jobs().len(), 2);
        dispatch(&restored, &EventBus::new(8)).await;
        let work = restored.write().await.work(1001).unwrap();
        assert_eq!(work.assignments[0].0, job.id + 1);
        assert_eq!(work.environments.len(), 1);
    }

    #[tokio::test]
    async fn missing_exit_report_does_not_retry() {
        let dir = tempfile::tempdir().unwrap();
        let state = runtime(dir.path(), 0);
        let job = grant(&state).await;
        drop(
            poll(
                &state,
                vec![LeaseReport {
                    report: Report::Exited(None),
                    ..job
                }],
            )
            .await,
        );
        let rt = state.read().await;
        assert_eq!(rt.get_job(job.id).unwrap().state, JobState::Unknown);
        assert_eq!(rt.jobs().len(), 1);
        assert!(rt.scheduler.environments.is_empty());
    }

    #[tokio::test]
    async fn only_the_owning_runner_can_collect_or_acknowledge_work() {
        let dir = tempfile::tempdir().unwrap();
        let state = runtime(dir.path(), 0);
        let first = grant(&state).await;
        submit(&state).await;
        let mut rt = state.write().await;
        let other = rt.work(1002).unwrap();
        assert!(!other.pending);
        assert!(other.assignments.is_empty());
        assert!(other.environments.is_empty());
        assert!(rt
            .apply_reports(1002, vec![first], &EventBus::new(8))
            .await
            .is_err());
        let own = rt.work(1001).unwrap();
        assert!(own.pending);
        assert_eq!(own.assignments.len(), 1);
        assert!(matches!(own.assignments[0].2, Action::Launch(_)));
        assert_eq!(own.environments.len(), 1);
    }
}
