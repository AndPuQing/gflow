use super::super::events::{EventBus, EventEnvelope, SchedulerEvent};
use super::*;
use gflow::core::job::scheduling::Decision;
use std::sync::Arc;
use std::time::SystemTime;
use tracing::Instrument;

/// Event-driven scheduling loop
pub async fn run_event_driven(
    shared_state: SharedState,
    event_bus: Arc<EventBus>,
    gpu_poll_interval: Duration,
) {
    // Re-adopt execution entities before the first scheduling cycle. This is
    // intentionally done after state loading but before new queued work is
    // started, so resources from recovered Running jobs remain accounted for.
    let recovery_outcomes = {
        let mut state_guard = shared_state.write().await;
        if state_guard.is_shared() {
            Vec::new()
        } else {
            state_guard.recover_running_jobs().await
        }
    };

    // Spawn all event handlers and monitors
    let mut handles = vec![
        // Scheduler trigger handler with debouncing
        tokio::spawn(
            scheduler_trigger_handler_with_debounce(
                event_bus.subscribe(),
                Arc::clone(&shared_state),
                Arc::clone(&event_bus),
            )
            .instrument(tracing::info_span!("scheduler_trigger_task")),
        ),
        // GPU monitor - polls NVML using the configured interval
        tokio::spawn(
            super::monitors::gpu_monitor_task(
                Arc::clone(&shared_state),
                Arc::clone(&event_bus),
                gpu_poll_interval,
            )
            .instrument(tracing::info_span!("gpu_monitor_task")),
        ),
        // Personal executors need a fallback liveness check.
        tokio::spawn(
            super::monitors::zombie_monitor_task(Arc::clone(&shared_state), Arc::clone(&event_bus))
                .instrument(tracing::info_span!("zombie_monitor_task")),
        ),
        // Zombie handler - reacts to zombie events
        tokio::spawn(
            super::monitors::zombie_handler_task(
                event_bus.subscribe(),
                Arc::clone(&shared_state),
                Arc::clone(&event_bus),
            )
            .instrument(tracing::info_span!("zombie_handler_task")),
        ),
        // Begin-time monitor - sleeps precisely until the next scheduled start
        // time (woken early by events when a new begin-time job arrives)
        tokio::spawn(
            super::monitors::begin_time_monitor_task(
                Arc::clone(&shared_state),
                Arc::clone(&event_bus),
                event_bus.subscribe(),
            )
            .instrument(tracing::info_span!("begin_time_monitor_task")),
        ),
        // Sleep until the earliest running job deadline.
        tokio::spawn(
            super::monitors::timeout_monitor_task(
                Arc::clone(&shared_state),
                Arc::clone(&event_bus),
            )
            .instrument(tracing::info_span!("timeout_monitor_task")),
        ),
        // Reservation monitor - uses precise timers for status transitions
        tokio::spawn(
            super::monitors::reservation_monitor_task(
                Arc::clone(&shared_state),
                Arc::clone(&event_bus),
                event_bus.subscribe(),
            )
            .instrument(tracing::info_span!("reservation_monitor_task")),
        ),
        // Metrics updater - updates metrics every 5s
        #[cfg(feature = "metrics")]
        tokio::spawn(
            super::monitors::metrics_updater_task(Arc::clone(&shared_state))
                .instrument(tracing::info_span!("metrics_updater_task")),
        ),
    ];

    if let Some(window) = shared_state.read().await.off_hours {
        handles.push(tokio::spawn(
            super::monitors::off_hours_monitor_task(
                Arc::clone(&shared_state),
                Arc::clone(&event_bus),
                window,
                SystemTime::now(),
            )
            .instrument(tracing::info_span!("off_hours_monitor_task")),
        ));
    }

    let mut refresh_released_gpus = false;
    for outcome in recovery_outcomes {
        refresh_released_gpus |= outcome.gpu_ids.as_ref().is_some_and(|ids| !ids.is_empty());
        event_bus.publish(SchedulerEvent::JobCompleted {
            job_id: outcome.job_id,
            final_state: outcome.final_state,
            gpu_ids: outcome.gpu_ids,
            memory_mb: outcome.memory_mb,
        });
        if let Some(job_id) = outcome.retry_job_id {
            event_bus.publish(SchedulerEvent::JobSubmitted { job_id });
        }
    }

    // Do not rely on the broadcast delivery race at startup to schedule retry
    // jobs. Run one scheduling pass directly after recovery; subsequent state
    // changes continue to use the event-driven trigger.
    trigger_scheduling(&shared_state, &event_bus, refresh_released_gpus).await;

    // Wait for all handlers (they run forever)
    for handle in handles {
        if let Err(e) = handle.await {
            tracing::error!(error = ?e, "Event handler task panicked");
        }
    }
}

/// Scheduler trigger handler with debouncing
async fn scheduler_trigger_handler_with_debounce(
    mut events: tokio::sync::broadcast::Receiver<EventEnvelope>,
    state: SharedState,
    event_bus: Arc<EventBus>,
) {
    // Run the first event immediately and coalesce bursts. No timer is
    // armed while there is no pending work.
    let mut next_pass = tokio::time::Instant::now();
    let mut pending_schedule = false;
    let mut refresh_released_gpus = false;

    loop {
        tokio::select! {
            result = events.recv() => {
                match result {
                    Ok(event) => {
                        let handling_span = event.handling_span("scheduler_trigger_handler");
                        let _entered = handling_span.enter();
                        match event.event {
                            SchedulerEvent::JobCompleted { gpu_ids, .. } => {
                                pending_schedule = true;
                                refresh_released_gpus |= gpu_ids.is_some_and(|ids| !ids.is_empty());
                            }
                            SchedulerEvent::JobSubmitted { .. }
                            | SchedulerEvent::JobUpdated { .. }
                            | SchedulerEvent::JobTimedOut { .. }
                            | SchedulerEvent::GpuAvailabilityChanged { .. }
                            | SchedulerEvent::ManualGpuOverrideChanged { .. }
                            | SchedulerEvent::MemoryAvailabilityChanged { .. }
                            | SchedulerEvent::ScheduleRequested
                            | SchedulerEvent::ReservationCreated { .. }
                            | SchedulerEvent::ReservationCancelled { .. } => {
                                pending_schedule = true;
                            }
                            _ => {}
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "Scheduler trigger handler lagged");
                        pending_schedule = true;
                        refresh_released_gpus = true;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        tracing::info!("Event bus closed, scheduler trigger handler exiting");
                        break;
                    }
                }
            }
            _ = tokio::time::sleep_until(next_pass), if pending_schedule => {
                next_pass = tokio::time::Instant::now() + Duration::from_millis(100);
                trigger_scheduling(&state, &event_bus, refresh_released_gpus).await;
                pending_schedule = false;
                refresh_released_gpus = false;
            }
        }
    }
}

/// Explain a scheduling pass that started nothing while jobs are still queued.
fn log_idle_scheduling_pass(scheduler: &gflow::core::scheduler::Scheduler) {
    let mut queued = 0usize;
    let mut top: Option<&gflow::core::job::JobRuntime> = None;
    for rt in scheduler
        .job_runtimes()
        .iter()
        .filter(|rt| rt.state == JobState::Queued)
    {
        queued += 1;
        if top.is_none_or(|best| rt.priority > best.priority) {
            top = Some(rt);
        }
    }
    let Some(top) = top else {
        return;
    };
    tracing::debug!(
        queued,
        available_gpus = ?scheduler.get_available_gpu_slots(),
        top_job_id = top.id,
        top_job_priority = top.priority,
        top_job_reason = ?top.reason,
        "Scheduling pass started no jobs"
    );
}

/// Trigger job scheduling
pub(super) async fn trigger_scheduling(
    state: &SharedState,
    event_bus: &Arc<EventBus>,
    refresh_released_gpus: bool,
) {
    #[cfg(target_os = "linux")]
    if state.read().await.is_shared() {
        super::shared::dispatch(state, event_bus).await;
        return;
    }
    let scheduling_span = tracing::info_span!("trigger_scheduling");
    let _entered = scheduling_span.enter();
    #[cfg(feature = "metrics")]
    let started_at = std::time::Instant::now();

    // Step 1a: decide whether GPU observations are needed, then sample NVML
    // outside the scheduler lock.
    let observation_plan = {
        let state_guard = state.read().await;
        let has_queued_gpu_jobs = state_guard
            .job_ids_by_state(JobState::Queued)
            .unwrap_or_default()
            .iter()
            .filter_map(|&job_id| state_guard.scheduler.get_job_runtime(job_id))
            .any(|rt| rt.gpus > 0);
        (refresh_released_gpus || has_queued_gpu_jobs)
            .then(|| state_guard.gpu_observation_plan(true))
    };
    let mut observations = match observation_plan {
        Some(plan) => super::gpu::sample_observation_plan(plan).await,
        None => None,
    };

    // Step 1b: apply the pre-sampled observations, prepare jobs, and mark them
    // as dispatching so cancellation side effects are deferred until launch
    // completion. If a GPU job arrived after Step 1a, resample once off-lock.
    let mut resampled_for_gpu_job = false;
    let jobs_to_execute = loop {
        let retry_plan = {
            let mut state_guard = state.write().await;
            if let Some(observations) = &observations {
                state_guard.apply_gpu_observations_sampled(observations);
            }
            if observations.is_none() && !resampled_for_gpu_job {
                let has_queued_gpu_jobs = state_guard
                    .job_ids_by_state(JobState::Queued)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|&job_id| state_guard.scheduler.get_job_runtime(job_id))
                    .any(|rt| rt.gpus > 0);
                if has_queued_gpu_jobs {
                    Err(state_guard.gpu_observation_plan(true))
                } else {
                    Ok(prepare_jobs_under_lock(&mut state_guard))
                }
            } else {
                Ok(prepare_jobs_under_lock(&mut state_guard))
            }
        };
        match retry_plan {
            Ok(jobs) => break jobs,
            Err(plan) => {
                resampled_for_gpu_job = true;
                observations = super::gpu::sample_observation_plan(plan).await;
            }
        }
    };

    if jobs_to_execute.is_empty() {
        #[cfg(feature = "metrics")]
        gflow::metrics::observe_scheduler_latency("trigger_scheduling", started_at.elapsed());
        return;
    }

    // Persist the Running transition before spawning any external runner. The
    // snapshot is captured under a brief lock; serialization and disk I/O run
    // without holding the scheduler lock.
    super::persistence::persist_pending_state(state, false).await;

    tracing::info!(
        job_count = jobs_to_execute.len(),
        "Prepared jobs for execution"
    );

    // Step 2: recheck each reservation, sample admission off-lock, and launch
    // on a blocking thread without holding the scheduler lock.
    let mut failed_dispatches = Vec::new();
    let mut persist_after_defer = false;
    for job in &jobs_to_execute {
        let launch_plan = {
            let state_guard = state.read().await;
            if state_guard.timing_out.contains_key(&job.id)
                || !state_guard.dispatching.contains(&job.id)
                || !state_guard
                    .scheduler
                    .get_job_runtime(job.id)
                    .is_some_and(|rt| rt.state == JobState::Running)
            {
                None
            } else {
                Some((
                    state_guard.gpu_admission_plan_for_job(job),
                    state_guard.executor(),
                ))
            }
        };
        let Some((admission_plan, executor)) = launch_plan else {
            failed_dispatches.push(job.id);
            continue;
        };

        let admission_result = match super::gpu::sample_admission_plan(admission_plan, job.id).await
        {
            Some(result) => result,
            None => Err(Decision::GpuStateUnknown),
        };
        if let Err(reason) = admission_result {
            let mut state_guard = state.write().await;
            state_guard.dispatching.remove(&job.id);
            state_guard.deadlines_changed.notify_one();
            if state_guard.scheduler.defer_gpu_dispatch(job.id, reason) {
                state_guard.retry_gpu_admission = true;
                // Re-project the newest applied driver sample now that the
                // deferred job no longer occupies the GPU.
                state_guard.reconcile_gpu_slots();
                state_guard.mark_dirty();
                persist_after_defer = true;
            }
            continue;
        }

        let still_ready = {
            let state_guard = state.read().await;
            !state_guard.timing_out.contains_key(&job.id)
                && state_guard.dispatching.contains(&job.id)
                && state_guard
                    .scheduler
                    .get_job_runtime(job.id)
                    .is_some_and(|rt| rt.state == JobState::Running)
        };
        if !still_ready {
            failed_dispatches.push(job.id);
            continue;
        }

        let job_for_exec = job.clone();
        let execution = tokio::task::spawn_blocking(move || executor.execute(&job_for_exec))
            .await
            .unwrap_or_else(|error| Err(anyhow::anyhow!("Executor task failed: {error}")));
        match execution {
            Ok(()) => {
                let cleanup = {
                    let mut state_guard = state.write().await;
                    state_guard.dispatching.remove(&job.id);
                    state_guard.deadlines_changed.notify_one();
                    let current_job = state_guard.get_job(job.id);
                    let current_state = current_job.as_ref().map(|job| job.state);
                    if current_state == Some(JobState::Running) {
                        tracing::info!(job_id = job.id, "Executed job");
                        None
                    } else {
                        // The job was cancelled/timed out/finished while the
                        // executor was starting. The runner is now registered, so
                        // this completion path owns termination/cleanup.
                        let cleanup_job = current_job.unwrap_or_else(|| job.clone());
                        let terminate = cleanup_job.state != JobState::Finished;
                        Some((state_guard.executor(), cleanup_job, terminate))
                    }
                };
                if let Some((executor, cleanup_job, terminate)) = cleanup {
                    spawn_post_launch_cleanup(executor, cleanup_job, terminate);
                }
            }
            Err(error) => {
                tracing::error!(job_id = job.id, error = ?error, "Failed to execute job");
                let cleanup = {
                    let mut state_guard = state.write().await;
                    let current_job = state_guard.get_job(job.id);
                    if current_job
                        .as_ref()
                        .is_some_and(|job| job.state == JobState::Running)
                    {
                        // Keep the job in `dispatching` until Step 3 settles it
                        // so `timeout_monitor_task` cannot race the settlement.
                        failed_dispatches.push(job.id);
                        None
                    } else {
                        state_guard.dispatching.remove(&job.id);
                        state_guard.deadlines_changed.notify_one();
                        let cleanup_job = current_job.unwrap_or_else(|| job.clone());
                        let terminate = cleanup_job.state != JobState::Finished;
                        Some((state_guard.executor(), cleanup_job, terminate))
                    }
                };
                if let Some((executor, cleanup_job, terminate)) = cleanup {
                    spawn_post_launch_cleanup(executor, cleanup_job, terminate);
                }
            }
        }
    }

    if persist_after_defer {
        super::persistence::persist_pending_state(state, false).await;
    }

    // Step 3: Handle failures (write lock - brief)
    if !failed_dispatches.is_empty() {
        let mut failed_jobs = Vec::new();
        let mut retried_jobs = Vec::new();
        let mut dirty = false;
        {
            let mut state_guard = state.write().await;
            for job_id in failed_dispatches {
                state_guard.dispatching.remove(&job_id);
                state_guard.deadlines_changed.notify_one();
                // The deadline may have elapsed after allocation but before
                // this launch. We know this payload was never started.
                if !state_guard.terminating.contains(&job_id)
                    && state_guard.timing_out.remove(&job_id).is_some()
                {
                    if state_guard.timeout_job(job_id).await.is_some() {
                        dirty = true;
                        failed_jobs.push(SchedulerEvent::JobTimedOut {
                            job_id,
                            run_name: state_guard
                                .get_job(job_id)
                                .and_then(|job| job.run_name.map(|s| s.to_string())),
                        });
                    }
                    continue;
                }
                let Some(rt) = state_guard.scheduler.get_job_runtime_mut(job_id) else {
                    continue;
                };
                let gpu_ids = rt.gpu_ids.take();
                let had_gpus = gpu_ids.is_some();
                let memory_mb = rt.memory_limit_mb;

                if rt.state == JobState::Running {
                    if let Some(retry_job_id) = state_guard.fail_job(job_id).await {
                        dirty = true;
                        failed_jobs.push(SchedulerEvent::JobCompleted {
                            job_id,
                            final_state: JobState::Failed,
                            gpu_ids,
                            memory_mb,
                        });
                        retried_jobs.extend(retry_job_id);
                    }
                }

                if had_gpus {
                    state_guard.scheduler.refresh_available_memory();
                }
            }
        } // lock released before publishing/persisting

        for event in failed_jobs {
            event_bus.publish(event);
        }
        for job_id in retried_jobs {
            event_bus.publish(SchedulerEvent::JobSubmitted { job_id });
        }
        if dirty {
            super::persistence::persist_pending_state(state, false).await;
        }
    }

    #[cfg(feature = "metrics")]
    gflow::metrics::observe_scheduler_latency("trigger_scheduling", started_at.elapsed());
}

fn prepare_jobs_under_lock(state_guard: &mut SchedulerRuntime) -> Vec<Job> {
    let off_hours_remaining = state_guard
        .off_hours
        .and_then(|window| window.remaining(SystemTime::now()));
    let jobs = state_guard
        .scheduler
        .prepare_jobs_for_execution_with_off_hours(off_hours_remaining);

    if jobs.is_empty() && tracing::enabled!(tracing::Level::DEBUG) {
        log_idle_scheduling_pass(&state_guard.scheduler);
    }

    if !jobs.is_empty() {
        // Make new allocations visible before releasing the write lock using
        // the newest applied driver sample.
        if jobs.iter().any(|job| job.gpus > 0) {
            state_guard.reconcile_gpu_slots();
        }
        for job in &jobs {
            state_guard.dispatching.insert(job.id);
        }
        // prepare_jobs_for_execution mutates job state/resources, so we must persist
        state_guard.mark_dirty();
    }

    jobs
}

fn spawn_post_launch_cleanup(executor: Arc<dyn Executor>, job: Job, terminate: bool) {
    tokio::spawn(async move {
        if terminate {
            let terminate_executor = Arc::clone(&executor);
            let job_id = job.id;
            let run_name = job.run_name.as_deref().map(str::to_owned);
            let _ = tokio::task::spawn_blocking(move || {
                if let Err(error) = terminate_executor.terminate(job_id, run_name.as_deref()) {
                    tracing::debug!(job_id, %error, "Deferred terminate failed");
                }
            })
            .await;
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let _ = tokio::task::spawn_blocking(move || executor.cleanup(&job)).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::multicall::gflowd::scheduler_runtime::gpu::GpuSample;
    use gflow::core::job::JobStateReason;
    use gflow::core::reservation::{GpuReservation, GpuSpec, ReservationStatus};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::mpsc;

    struct RecordingExecutor(mpsc::UnboundedSender<u32>);

    impl Executor for RecordingExecutor {
        fn execute(&self, job: &Job) -> Result<()> {
            self.0.send(job.id).context("Test executor receiver closed")
        }
    }

    async fn assert_reservation_release_schedules_job(expires_after: Option<Duration>) {
        let temp_dir = tempfile::tempdir().unwrap();
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let mut runtime = SchedulerRuntime::with_state_path(
            Box::new(RecordingExecutor(started_tx)),
            temp_dir.path().to_path_buf(),
            None,
            Default::default(),
            Default::default(),
            Default::default(),
        )
        .unwrap();
        runtime.nvml = None;
        runtime.scheduler.update_gpu_slots(HashMap::from([(
            "test-gpu".into(),
            GPUSlot {
                index: 0,
                available: true,
                total_memory_mb: None,
                reason: None,
            },
        )]));

        let now = SystemTime::now();
        let elapsed = Duration::from_secs(1);
        let reservation_id = 1;
        runtime.scheduler.reservations.push(GpuReservation {
            id: reservation_id,
            user: "alice".into(),
            gpu_spec: GpuSpec::Indices(vec![0]),
            start_time: now - elapsed,
            duration: elapsed + expires_after.unwrap_or(Duration::from_secs(60)),
            status: ReservationStatus::Active,
            created_at: now - elapsed,
            cancelled_at: None,
        });
        let (job_id, _) = runtime
            .scheduler
            .submit_job(Job::builder().gpus(1).submitted_by("bob").build());
        assert!(runtime.scheduler.prepare_jobs_for_execution().is_empty());

        let state = Arc::new(RwLock::new(runtime));
        let events = Arc::new(EventBus::new(8));
        let scheduler = tokio::spawn(scheduler_trigger_handler_with_debounce(
            events.subscribe(),
            Arc::clone(&state),
            Arc::clone(&events),
        ));
        let timer = if expires_after.is_some() {
            Some(tokio::spawn(
                super::super::monitors::reservation_monitor_task(
                    Arc::clone(&state),
                    Arc::clone(&events),
                    events.subscribe(),
                ),
            ))
        } else {
            state
                .write()
                .await
                .cancel_reservation(reservation_id)
                .unwrap();
            events.publish(SchedulerEvent::ReservationCancelled { reservation_id });
            None
        };

        let started = tokio::time::timeout(Duration::from_secs(3), started_rx.recv()).await;
        scheduler.abort();
        if let Some(timer) = timer {
            timer.abort();
        }
        assert_eq!(
            started.expect("Reservation release did not wake the scheduler"),
            Some(job_id)
        );
    }

    fn runtime_with_gpu(
        state_dir: PathBuf,
        started_tx: mpsc::UnboundedSender<u32>,
    ) -> SchedulerRuntime {
        let mut runtime = SchedulerRuntime::with_state_path(
            Box::new(RecordingExecutor(started_tx)),
            state_dir,
            None,
            Default::default(),
            Default::default(),
            Default::default(),
        )
        .unwrap();
        runtime.nvml = None;
        runtime.fake_gpu_processes = Some(HashMap::from([("test-gpu".into(), Vec::new())]));
        runtime.scheduler.update_gpu_slots(HashMap::from([(
            "test-gpu".into(),
            GPUSlot {
                index: 0,
                available: true,
                total_memory_mb: None,
                reason: None,
            },
        )]));
        runtime
    }

    #[tokio::test]
    async fn backfill_personal_timeout_waits_for_the_process_group() {
        use gflow::core::executor::ExitCheck;
        use std::sync::atomic::AtomicBool;
        use tokio::sync::Notify;

        struct Draining(Arc<AtomicBool>, mpsc::UnboundedSender<Arc<Notify>>);
        impl Executor for Draining {
            fn execute(&self, _: &Job) -> Result<()> {
                Ok(())
            }

            fn terminate_tracked(
                &self,
                id: u32,
                _: Option<&str>,
                wake: Option<Arc<Notify>>,
            ) -> Result<Option<ExitCheck>> {
                if id == 2 {
                    return Ok(None);
                }
                self.1.send(wake.unwrap()).unwrap();
                let exited = self.0.clone();
                Ok(Some(Box::new(move || exited.load(Ordering::Acquire))))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let (started, _rx) = mpsc::unbounded_channel();
        let mut rt = runtime_with_gpu(dir.path().into(), started);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let exited = Arc::new(AtomicBool::new(false));
        rt.executor = Arc::new(Draining(exited.clone(), tx));
        rt.scheduler.gpu_slots_mut().insert(
            "second".into(),
            GPUSlot {
                index: 1,
                available: true,
                total_memory_mb: None,
                reason: None,
            },
        );
        for gpus in [1, 0] {
            rt.scheduler.submit_job(
                Job::builder()
                    .gpus(gpus)
                    .time_limit(Duration::from_secs(1200))
                    .build(),
            );
        }
        assert_eq!(rt.scheduler.prepare_jobs_for_execution().len(), 2);
        for id in [1, 2] {
            rt.scheduler.get_job_runtime_mut(id).unwrap().started_at =
                Some(SystemTime::now() - Duration::from_secs(1205));
        }
        let head = rt
            .scheduler
            .submit_job(Job::builder().gpus(2).priority(90).build())
            .0;
        let short = rt
            .scheduler
            .submit_job(
                Job::builder()
                    .gpus(1)
                    .priority(10)
                    .time_limit(Duration::from_secs(1))
                    .build(),
            )
            .0;
        let state = Arc::new(RwLock::new(rt));
        let events = Arc::new(EventBus::new(8));
        let mut listener = events.subscribe();
        let monitor = tokio::spawn(super::super::monitors::timeout_monitor_task(
            state.clone(),
            events,
        ));
        let wake = rx.recv().await.unwrap();
        // Another deadline must not be delayed by the first group's cleanup.
        assert!(matches!(
            listener.recv().await.unwrap().event,
            SchedulerEvent::JobTimedOut { job_id: 2, .. }
        ));
        {
            let mut rt = state.write().await;
            assert!(!rt.finish_job(1).await);
            assert!(rt.fail_job(1).await.is_none());
            assert!(!rt.explicit_fail_job(1).await);
            assert!(!rt.cancel_job(1).await);
            assert!(rt.scheduler.prepare_jobs_for_execution().is_empty());
            assert_eq!(rt.get_job(1).unwrap().state, JobState::Running);
            assert_eq!(
                rt.get_job(short).unwrap().reason.as_deref(),
                Some(&JobStateReason::WaitingForBackfill(head))
            );
        }
        exited.store(true, Ordering::Release);
        wake.notify_one();
        assert!(matches!(
            listener.recv().await.unwrap().event,
            SchedulerEvent::JobTimedOut { job_id: 1, .. }
        ));
        monitor.abort();
        let mut rt = state.write().await;
        assert!(rx.is_empty());
        assert!(
            rt.timing_out.is_empty(),
            "timing_out keys: {:?}",
            rt.timing_out.keys().collect::<Vec<_>>()
        );
        assert_eq!(rt.get_job(1).unwrap().state, JobState::Timeout);
        assert_eq!(rt.scheduler.prepare_jobs_for_execution()[0].id, head);
    }

    #[tokio::test]
    async fn gpu_admission_defers_the_launch_and_retries_on_a_steady_poll() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let mut runtime = runtime_with_gpu(temp_dir.path().to_path_buf(), started_tx);
        runtime.gpu_admission = Some(GpuAdmissionConfig {
            max_utilization_percent: 50,
            max_memory_used_percent: 60,
        });

        let events = Arc::new(EventBus::new(8));
        runtime.fake_gpu_sample = Some(std::sync::Arc::new(|_| {
            Ok(GpuSample {
                utilization: 49,
                memory_used: 5999,
                memory_total: 10000,
            })
        }));
        runtime.poll_gpu_availability(&events);

        let samples = AtomicUsize::new(0);
        runtime.fake_gpu_sample = Some(std::sync::Arc::new(move |_| {
            // Selection succeeds, but used memory reaches the limit at launch.
            let at_launch = samples.fetch_add(1, Ordering::Relaxed) == 1;
            Ok(GpuSample {
                utilization: 49,
                memory_used: if at_launch { 6000 } else { 5999 },
                memory_total: 10000,
            })
        }));
        let (job_id, _) = runtime.scheduler.submit_job(
            Job::builder()
                .gpus(1)
                .memory_limit_mb(Some(8))
                .submitted_by("a")
                .build(),
        );
        let state = Arc::new(RwLock::new(runtime));
        trigger_scheduling(&state, &events, false).await;
        assert!(started_rx.try_recv().is_err());
        {
            let runtime = state.read().await;
            let job = runtime.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Queued);
            assert_eq!(job.reason.as_deref(), Some(&JobStateReason::WaitingForGpu));
            assert_eq!(
                job.scheduling.unwrap().decision,
                gflow::core::job::scheduling::Decision::GpuThreshold
            );
            assert!(job.gpu_ids.is_none());
            assert!(job.started_at.is_none());
            assert_eq!(runtime.available_memory_mb(), runtime.total_memory_mb());
            assert_eq!(runtime.gpu_available(0), Some(true));
        }

        let mut monitor_events = events.subscribe();
        let scheduler = tokio::spawn(scheduler_trigger_handler_with_debounce(
            events.subscribe(),
            Arc::clone(&state),
            Arc::clone(&events),
        ));
        state.write().await.poll_gpu_availability(&events);
        assert!(matches!(
            monitor_events.try_recv().unwrap().event,
            SchedulerEvent::ScheduleRequested
        ));
        let started = tokio::time::timeout(Duration::from_secs(3), started_rx.recv()).await;
        scheduler.abort();
        assert_eq!(started.unwrap(), Some(job_id));
    }

    #[tokio::test]
    async fn gpu_admission_missing_nvml_blocks_only_gpu_jobs() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let mut runtime = runtime_with_gpu(temp_dir.path().to_path_buf(), started_tx);
        runtime.gpu_admission = Some(GpuAdmissionConfig {
            max_utilization_percent: 50,
            max_memory_used_percent: 60,
        });
        let (gpu_job, _) = runtime.scheduler.submit_job(Job::builder().gpus(1).build());
        let (cpu_job, _) = runtime.scheduler.submit_job(Job::builder().gpus(0).build());

        let state = Arc::new(RwLock::new(runtime));
        let events = Arc::new(EventBus::new(8));
        trigger_scheduling(&state, &events, false).await;
        assert_eq!(started_rx.try_recv().unwrap(), cpu_job);
        assert!(started_rx.try_recv().is_err());
        let runtime = state.read().await;
        let pending = runtime.get_job(gpu_job).unwrap();
        assert_eq!(pending.state, JobState::Queued);
        assert_eq!(
            pending.scheduling.unwrap().decision,
            gflow::core::job::scheduling::Decision::GpuStateUnknown
        );
        assert_eq!(runtime.gpu_available(0), Some(false));
        assert!(runtime.info().gpus[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("NVML is unavailable"));
    }

    #[tokio::test]
    async fn slow_gpu_sampling_does_not_hold_the_scheduler_lock() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (started_tx, _started_rx) = mpsc::unbounded_channel();
        let mut runtime = runtime_with_gpu(temp_dir.path().to_path_buf(), started_tx);
        runtime.gpu_admission = Some(GpuAdmissionConfig {
            max_utilization_percent: 50,
            max_memory_used_percent: 60,
        });
        let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release = Arc::new(std::sync::Mutex::new(release_rx));
        let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
        runtime.fake_gpu_sample = Some(Arc::new(move |_| {
            if first.swap(false, Ordering::SeqCst) {
                let _ = entered_tx.send(());
                let _ = release.lock().unwrap().recv();
            }
            Ok(GpuSample {
                utilization: 0,
                memory_used: 0,
                memory_total: 10000,
            })
        }));
        let _ = runtime.scheduler.submit_job(Job::builder().gpus(1).build());
        let state = Arc::new(RwLock::new(runtime));
        let events = Arc::new(EventBus::new(8));

        let scheduler = tokio::spawn({
            let state = Arc::clone(&state);
            let events = Arc::clone(&events);
            async move { trigger_scheduling(&state, &events, true).await }
        });
        tokio::time::timeout(Duration::from_secs(3), entered_rx.recv())
            .await
            .expect("GPU sampling did not start")
            .expect("entered channel closed");

        // While NVML is blocked on the blocking thread, state write access and
        // new submissions must remain responsive.
        tokio::time::timeout(Duration::from_secs(1), async {
            let mut runtime = state.write().await;
            runtime
                .scheduler
                .submit_job(Job::builder().gpus(0).submitted_by("cpu").build());
        })
        .await
        .expect("scheduler lock was held during GPU sampling");

        release_tx.send(()).unwrap();
        scheduler.await.unwrap();
    }

    #[tokio::test]
    async fn cancellation_during_a_blocked_launch_terminates_the_runner_after_registering() {
        struct BlockedLaunchExecutor {
            entered: mpsc::UnboundedSender<u32>,
            release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
            terminated: mpsc::UnboundedSender<u32>,
        }

        impl Executor for BlockedLaunchExecutor {
            fn execute(&self, job: &Job) -> Result<()> {
                self.entered
                    .send(job.id)
                    .context("Test executor entered receiver closed")?;
                self.release
                    .lock()
                    .unwrap()
                    .recv()
                    .context("Test executor release channel closed")?;
                Ok(())
            }

            fn terminate(&self, job_id: u32, _run_name: Option<&str>) -> Result<()> {
                let _ = self.terminated.send(job_id);
                Ok(())
            }
        }

        let temp_dir = tempfile::tempdir().unwrap();
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (terminated_tx, mut terminated_rx) = mpsc::unbounded_channel();
        let mut runtime = runtime_with_gpu(temp_dir.path().to_path_buf(), started_tx);
        runtime.executor = Arc::new(BlockedLaunchExecutor {
            entered: entered_tx,
            release: std::sync::Mutex::new(release_rx),
            terminated: terminated_tx,
        });
        runtime.gpu_admission = Some(GpuAdmissionConfig {
            max_utilization_percent: 50,
            max_memory_used_percent: 60,
        });
        runtime.fake_gpu_sample = Some(std::sync::Arc::new(|_| {
            Ok(GpuSample {
                utilization: 0,
                memory_used: 0,
                memory_total: 10000,
            })
        }));
        let (job_id, _) = runtime.scheduler.submit_job(Job::builder().gpus(1).build());
        let state = Arc::new(RwLock::new(runtime));
        let events = Arc::new(EventBus::new(8));

        let scheduler = tokio::spawn({
            let state = Arc::clone(&state);
            let events = Arc::clone(&events);
            async move { trigger_scheduling(&state, &events, false).await }
        });
        let entered_job = tokio::time::timeout(Duration::from_secs(3), entered_rx.recv())
            .await
            .expect("launch did not start")
            .expect("entered channel closed");
        assert_eq!(entered_job, job_id);

        // The global state lock is free while the executor is blocked: a
        // cancellation request must proceed without waiting for the launch.
        let canceled = {
            let mut runtime = state.write().await;
            runtime.cancel_job(job_id).await
        };
        assert!(canceled);
        assert_eq!(
            state.read().await.get_job(job_id).unwrap().state,
            JobState::Cancelled
        );

        release_tx.send(()).unwrap();
        scheduler.await.unwrap();
        let terminated_job = tokio::time::timeout(Duration::from_secs(3), terminated_rx.recv())
            .await
            .expect("deferred termination did not run")
            .expect("terminated channel closed");
        assert_eq!(terminated_job, job_id);
        assert!(started_rx.try_recv().is_err());
    }

    /// Regression: an exclusive job that starts and fails before the GPU
    /// monitor polls again must not leave its GPU looking busy to the
    /// scheduling pass triggered by its completion.
    #[tokio::test]
    async fn job_failing_between_gpu_polls_frees_gpu_for_next_pass() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let mut runtime = runtime_with_gpu(temp_dir.path().to_path_buf(), started_tx);

        let (high, _, _) = runtime
            .submit_job(
                Job::builder()
                    .gpus(1)
                    .priority(10)
                    .submitted_by("a")
                    .build(),
            )
            .await
            .unwrap();
        let (low, _, _) = runtime
            .submit_job(Job::builder().gpus(1).priority(3).submitted_by("a").build())
            .await
            .unwrap();

        let state = Arc::new(RwLock::new(runtime));
        let events = Arc::new(EventBus::new(8));

        trigger_scheduling(&state, &events, false).await;
        assert_eq!(started_rx.try_recv().ok(), Some(high));
        assert!(started_rx.try_recv().is_err());
        assert_eq!(state.read().await.gpu_available(0), Some(false));

        // Fail the running job the way `POST /jobs/{id}/fail` does, without
        // the GPU monitor running in between.
        assert!(state.write().await.explicit_fail_job(high).await);

        trigger_scheduling(&state, &events, true).await;
        assert_eq!(started_rx.try_recv().ok(), Some(low));
        let state = state.read().await;
        assert_eq!(
            state.scheduler.get_job_runtime(low).map(|rt| rt.state),
            Some(JobState::Running)
        );
    }

    #[tokio::test]
    async fn gpu_monitor_wakes_queued_job_when_lingering_process_exits() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let mut runtime = runtime_with_gpu(temp_dir.path().to_path_buf(), started_tx);
        let (first, _) = runtime.scheduler.submit_job(
            Job::builder()
                .gpus(1)
                .priority(10)
                .submitted_by("a")
                .build(),
        );
        let (second, _) = runtime
            .scheduler
            .submit_job(Job::builder().gpus(1).priority(3).submitted_by("a").build());
        let events = Arc::new(EventBus::new(8));
        runtime.poll_gpu_availability(&events);
        let state = Arc::new(RwLock::new(runtime));

        trigger_scheduling(&state, &events, false).await;
        assert_eq!(started_rx.try_recv().ok(), Some(first));
        {
            let mut runtime = state.write().await;
            runtime.fake_gpu_processes = Some(HashMap::from([("test-gpu".into(), vec![123])]));
            assert!(runtime.explicit_fail_job(first).await);
        }
        trigger_scheduling(&state, &events, true).await;
        assert!(started_rx.try_recv().is_err());

        let scheduler = tokio::spawn(scheduler_trigger_handler_with_debounce(
            events.subscribe(),
            Arc::clone(&state),
            Arc::clone(&events),
        ));
        {
            let mut runtime = state.write().await;
            runtime.fake_gpu_processes = Some(HashMap::from([("test-gpu".into(), vec![])]));
            runtime.poll_gpu_availability(&events);
        }

        let started = tokio::time::timeout(Duration::from_secs(3), started_rx.recv()).await;
        scheduler.abort();
        assert_eq!(started.unwrap(), Some(second));
    }

    #[tokio::test]
    async fn unignore_refresh_wakes_queued_job_before_the_monitor_polls() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let mut runtime = runtime_with_gpu(temp_dir.path().to_path_buf(), started_tx);
        runtime.fake_gpu_processes = Some(HashMap::from([("test-gpu".into(), vec![123])]));
        let (job_id, _) = runtime
            .scheduler
            .submit_job(Job::builder().gpus(1).submitted_by("a").build());
        let events = Arc::new(EventBus::new(8));
        runtime.poll_gpu_availability(&events);
        let state = Arc::new(RwLock::new(runtime));

        trigger_scheduling(&state, &events, false).await;
        assert!(started_rx.try_recv().is_err());
        let mut availability_events = events.subscribe();
        let scheduler = tokio::spawn(scheduler_trigger_handler_with_debounce(
            events.subscribe(),
            Arc::clone(&state),
            Arc::clone(&events),
        ));
        {
            let mut runtime = state.write().await;
            runtime.fake_gpu_processes = Some(HashMap::from([("test-gpu".into(), vec![])]));
            assert!(!runtime.unignore_gpu_process(0, 123, &events));
            assert!(matches!(
                availability_events.try_recv().unwrap().event,
                SchedulerEvent::GpuAvailabilityChanged {
                    gpu_index: 0,
                    available: true
                }
            ));
        }

        let started = tokio::time::timeout(Duration::from_secs(3), started_rx.recv()).await;
        scheduler.abort();
        assert_eq!(started.unwrap(), Some(job_id));
    }

    #[tokio::test]
    async fn reservation_expiry_wakes_scheduler() {
        assert_reservation_release_schedules_job(Some(Duration::from_millis(500))).await;
    }

    #[tokio::test]
    async fn reservation_cancellation_wakes_scheduler() {
        assert_reservation_release_schedules_job(None).await;
    }

    #[tokio::test]
    async fn finish_during_blocked_launch_passes_finished_state_to_cleanup() {
        struct BlockedCleanupExecutor {
            entered: mpsc::UnboundedSender<u32>,
            release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
            cleaned_state: mpsc::UnboundedSender<(u32, JobState, bool)>,
        }

        impl Executor for BlockedCleanupExecutor {
            fn execute(&self, job: &Job) -> Result<()> {
                let _ = self.entered.send(job.id);
                let _ = self.release.lock().unwrap().recv();
                Ok(())
            }

            fn cleanup(&self, job: &Job) {
                let _ = self
                    .cleaned_state
                    .send((job.id, job.state, job.auto_close_tmux));
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (cleaned_tx, mut cleaned_rx) = mpsc::unbounded_channel();
        let mut runtime = SchedulerRuntime::with_state_path(
            Box::new(BlockedCleanupExecutor {
                entered: entered_tx,
                release: std::sync::Mutex::new(release_rx),
                cleaned_state: cleaned_tx,
            }),
            dir.path().to_path_buf(),
            None,
            gflow::core::gpu_allocation::GpuAllocationStrategy::Sequential,
            gflow::config::ProjectsConfig::default(),
            gflow::config::FairShareConfig::default(),
        )
        .unwrap();
        let (job_id, _) = runtime.scheduler.submit_job(
            Job::builder()
                .command("echo fast")
                .auto_close_tmux(true)
                .build(),
        );
        let state = Arc::new(RwLock::new(runtime));
        let events = Arc::new(EventBus::new(8));

        let sched = tokio::spawn({
            let state = Arc::clone(&state);
            let events = Arc::clone(&events);
            async move { trigger_scheduling(&state, &events, false).await }
        });
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), entered_rx.recv())
                .await
                .unwrap()
                .unwrap(),
            job_id
        );
        assert!(state.write().await.finish_job(job_id).await);
        release_tx.send(()).unwrap();
        sched.await.unwrap();

        let (cleaned_id, cleaned_state, auto_close) =
            tokio::time::timeout(Duration::from_secs(3), cleaned_rx.recv())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(cleaned_id, job_id);
        assert_eq!(cleaned_state, JobState::Finished);
        assert!(auto_close);
    }

    #[tokio::test]
    async fn stale_gpu_observations_do_not_overwrite_newer_slot_state() {
        let dir = tempfile::tempdir().unwrap();
        let (started_tx, _started_rx) = mpsc::unbounded_channel();
        let mut runtime = runtime_with_gpu(dir.path().to_path_buf(), started_tx);
        runtime.scheduler.gpu_slots_mut().insert(
            "gpu-1".into(),
            GPUSlot {
                index: 1,
                available: true,
                reason: None,
                total_memory_mb: None,
            },
        );
        let events = Arc::new(EventBus::new(8));

        let stale_obs = super::super::gpu::GpuObservations {
            seq: 10,
            processes: vec![
                ("test-gpu".into(), Ok(vec![])),
                ("gpu-1".into(), Ok(vec![])),
            ],
            admission: HashMap::new(),
        };
        let fresh_obs = super::super::gpu::GpuObservations {
            seq: 11,
            processes: vec![
                ("test-gpu".into(), Ok(vec![9999])),
                ("gpu-1".into(), Ok(vec![])),
            ],
            admission: HashMap::new(),
        };
        runtime.apply_gpu_observations_sampled(&fresh_obs);
        assert_eq!(runtime.gpu_available(0), Some(false));
        assert_eq!(runtime.gpu_available(1), Some(true));

        // Applying a stale sample must be ignored and reconcile must keep gpu 0 blocked.
        assert!(runtime
            .apply_gpu_observations_sampled(&stale_obs)
            .is_empty());
        assert_eq!(runtime.gpu_available(0), Some(false));
        runtime.reconcile_gpu_slots();
        assert_eq!(runtime.gpu_available(0), Some(false));

        // Because gpu_sample_seq starts at 0 while last_applied_gpu_sample is 11,
        // ignore/unignore deterministically exercise the overtaken reconcile branch.
        runtime.fake_gpu_processes = Some(HashMap::from([
            ("test-gpu".into(), vec![9999]),
            ("gpu-1".into(), vec![]),
        ]));
        let state = Arc::new(RwLock::new(runtime));
        let (inserted, avail_after_ignore) =
            super::super::gpu::ignore_gpu_process_async(&state, 0, 9999, &events)
                .await
                .unwrap();
        assert!(inserted);
        assert_eq!(avail_after_ignore, Some(true));

        let (removed, avail_after_unignore) =
            super::super::gpu::unignore_gpu_process_async(&state, 0, 9999, &events)
                .await
                .unwrap();
        assert!(removed);
        assert_eq!(avail_after_unignore, Some(false));
    }
}
