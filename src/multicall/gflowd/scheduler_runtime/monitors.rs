use super::super::events::{EventBus, EventEnvelope, SchedulerEvent};
use super::*;
use std::sync::Arc;
use std::time::SystemTime;

const ZOMBIE_STARTUP_GRACE_PERIOD: Duration = Duration::from_secs(30);

fn should_check_missing_session_as_zombie(
    started_at: Option<std::time::SystemTime>,
    now: std::time::SystemTime,
) -> bool {
    let Some(started_at) = started_at else {
        // Legacy/recovered Running jobs may not have persisted `started_at`.
        // Keep checking them so they don't get stuck in Running forever.
        return true;
    };

    let Ok(elapsed) = now.duration_since(started_at) else {
        // Clock skew/backwards adjustments can make `started_at` appear in the future.
        // Keep checking so missing sessions still get recovered.
        return true;
    };

    elapsed >= ZOMBIE_STARTUP_GRACE_PERIOD
}

/// GPU monitor task - polls NVML on the configured interval and publishes changes
pub(super) async fn gpu_monitor_task(
    state: SharedState,
    event_bus: Arc<EventBus>,
    poll_interval: Duration,
) {
    let mut interval = tokio::time::interval(poll_interval);

    loop {
        interval.tick().await;
        let plan = { state.read().await.gpu_observation_plan(true) };
        let Some(observations) = super::gpu::sample_observation_plan(plan).await else {
            continue;
        };
        let mut state_guard = state.write().await;
        state_guard.poll_gpu_availability_sampled(&observations, &event_bus);
    }
}

/// Zombie monitor task - probes job liveness through the configured executor
/// (process executor: real process liveness; tmux: session existence) every 10s.
pub(super) async fn zombie_monitor_task(state: SharedState, event_bus: Arc<EventBus>) {
    #[cfg(target_os = "linux")]
    if state.read().await.is_shared() {
        return;
    }
    let mut interval = tokio::time::interval(Duration::from_secs(10));

    loop {
        interval.tick().await;

        // Collect running jobs and the executor handle (with read lock)
        let (running_jobs, executor) = {
            let state_guard = state.read().await;
            let executor = state_guard.executor();
            let jobs = state_guard
                .job_runtimes()
                .iter()
                .filter(|rt| rt.state == JobState::Running)
                .filter(|rt| {
                    !state_guard.dispatching.contains(&rt.id)
                        && !state_guard.terminating.contains(&rt.id)
                })
                .filter(|rt| {
                    // A group may outlive its leader or the last escalation
                    // signal. Probe it instead of the runner/session then.
                    if let Some(Some(exited)) = state_guard.timing_out.get(&rt.id) {
                        if exited() {
                            state_guard.deadlines_changed.notify_one();
                        }
                        return false;
                    }
                    true
                })
                .map(|rt| {
                    let run_name = state_guard
                        .scheduler
                        .get_job_spec(rt.id)
                        .and_then(|spec| spec.run_name.clone());
                    (rt.id, run_name, rt.started_at)
                })
                .collect::<Vec<_>>();
            (jobs, executor)
        };

        if running_jobs.is_empty() {
            continue;
        }

        let running_job_ids: HashSet<u32> = running_jobs.iter().map(|(id, _, _)| *id).collect();
        let collect_executor = Arc::clone(&executor);
        let finished_results: Vec<_> =
            tokio::task::spawn_blocking(move || collect_executor.collect_finished())
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|result| running_job_ids.contains(&result.job_id))
                .collect();
        let finished_ids: HashSet<u32> = finished_results
            .iter()
            .map(|result| result.job_id)
            .collect();

        // Process completion results before applying the startup grace period:
        // a payload that exited successfully while the daemon was offline must
        // be finalized immediately after its result file becomes visible.
        for result in finished_results {
            tracing::info!(
                job_id = result.job_id,
                exit_code = ?result.exit_code,
                signal = ?result.signal,
                "Collected job runner exit result"
            );
            event_bus.publish(SchedulerEvent::JobExecutionFinished {
                job_id: result.job_id,
                exit_code: result.exit_code,
                signal: result.signal,
            });
        }

        // Sample time after building the Running-job snapshot so jobs that
        // started during snapshot construction don't look like future starts.
        let now = std::time::SystemTime::now();

        // Check which jobs are zombies (no lock held, and executor probes run
        // on a blocking thread because tmux/process liveness touches OS APIs).
        let candidates: Vec<_> = running_jobs
            .into_iter()
            .filter(|(job_id, _, started_at)| {
                !finished_ids.contains(job_id)
                    && should_check_missing_session_as_zombie(*started_at, now)
            })
            .collect();
        let zombie_executor = Arc::clone(&executor);
        let zombies = tokio::task::spawn_blocking(move || {
            candidates
                .into_iter()
                .filter(|(job_id, run_name, _)| {
                    !zombie_executor.is_running(*job_id, run_name.as_deref())
                })
                .map(|(job_id, run_name, _)| (job_id, run_name))
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        for (job_id, run_name) in zombies {
            tracing::warn!(job_id, run_name = ?run_name, "Found zombie job");
            event_bus.publish(SchedulerEvent::ZombieJobDetected { job_id });
        }
    }
}

/// Runner completion and zombie handler. A durable exit result is mapped to
/// Finished/Failed through SchedulerRuntime so resource accounting, retries,
/// dependencies, and executor cleanup all use the normal transition path.
pub(super) async fn zombie_handler_task(
    mut events: tokio::sync::broadcast::Receiver<EventEnvelope>,
    state: SharedState,
    event_bus: Arc<EventBus>,
) {
    loop {
        match events.recv().await {
            Ok(event) => {
                let handling_span = event.handling_span("execution_result_handler");
                let _entered = handling_span.enter();
                let result = match event.event {
                    SchedulerEvent::JobExecutionFinished {
                        job_id,
                        exit_code,
                        signal,
                    } => ExecutionResult {
                        job_id,
                        exit_code,
                        signal,
                    },
                    SchedulerEvent::ZombieJobDetected { job_id } => ExecutionResult {
                        job_id,
                        exit_code: None,
                        signal: None,
                    },
                    _ => continue,
                };

                finalize_execution_result(&state, &event_bus, result).await;
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::warn!(skipped, "Execution result handler lagged");
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                tracing::info!("Event bus closed, execution result handler exiting");
                break;
            }
        }
    }
}

async fn finalize_execution_result(
    state: &SharedState,
    event_bus: &Arc<EventBus>,
    result: ExecutionResult,
) {
    let transition = {
        let mut state_guard = state.write().await;
        let Some(job) = state_guard.get_job(result.job_id) else {
            return;
        };
        if state_guard.terminating.contains(&result.job_id) {
            return;
        }
        if matches!(state_guard.timing_out.get(&result.job_id), Some(None)) {
            // A failed stop followed by a failed probe is still unknown.
            // Only a real exit result settles it, without a retry.
            if result.exit_code.is_some() || result.signal.is_some() {
                state_guard.timing_out.remove(&result.job_id);
                if state_guard.timeout_job(result.job_id).await.is_some() {
                    event_bus.publish(SchedulerEvent::JobTimedOut {
                        job_id: result.job_id,
                        run_name: job.run_name.map(|s| s.to_string()),
                    });
                }
            }
            return;
        }
        let gpu_ids = job.gpu_ids.clone();
        let memory_mb = job.memory_limit_mb;

        if result.succeeded() {
            if state_guard.finish_job(result.job_id).await {
                Some((JobState::Finished, gpu_ids, memory_mb, None))
            } else {
                None
            }
        } else {
            state_guard
                .fail_job(result.job_id)
                .await
                .map(|retry_job_id| (JobState::Failed, gpu_ids, memory_mb, retry_job_id))
        }
    };

    if let Some((final_state, gpu_ids, memory_mb, retry_job_id)) = transition {
        event_bus.publish(SchedulerEvent::JobCompleted {
            job_id: result.job_id,
            final_state,
            gpu_ids,
            memory_mb,
        });
        if let Some(new_job_id) = retry_job_id {
            event_bus.publish(SchedulerEvent::JobSubmitted { job_id: new_job_id });
        }

        if final_state == JobState::Finished {
            tracing::info!(
                job_id = result.job_id,
                exit_code = ?result.exit_code,
                "Marked job finished from runner exit result"
            );
        } else {
            tracing::info!(
                job_id = result.job_id,
                exit_code = ?result.exit_code,
                signal = ?result.signal,
                "Marked job failed from runner exit result"
            );
        }
    }
}

/// Begin-time monitor task - releases queued jobs whose scheduled start time
/// (`--begin` / `scheduled_at`) has arrived.
///
/// Uses a precise timer instead of polling: it sleeps exactly until the
/// earliest begin time among waiting jobs and is woken early by the event bus
/// when a new job (with a possibly earlier begin time) is submitted or
/// released. On startup it releases immediately so jobs whose begin time
/// passed while the daemon was down are picked up right away.
pub(super) async fn begin_time_monitor_task(
    state: SharedState,
    event_bus: Arc<EventBus>,
    mut events: tokio::sync::broadcast::Receiver<EventEnvelope>,
) {
    // On startup, immediately release any jobs whose begin time already passed
    // (e.g. the daemon was down across their start time).
    let released = {
        let mut state_guard = state.write().await;
        state_guard.release_due_scheduled_jobs()
    };
    if !released.is_empty() {
        super::event_loop::trigger_scheduling(&state, &event_bus, false).await;
    }

    loop {
        // Compute the next begin-time deadline among waiting jobs.
        let deadline = {
            let state_guard = state.read().await;
            state_guard.scheduler.next_scheduled_begin_time()
        };

        match deadline {
            Some(deadline) => {
                let now = std::time::SystemTime::now();
                let sleep_duration = deadline
                    .duration_since(now)
                    .unwrap_or(Duration::from_secs(0));

                // Wait until the deadline, or until a state change may have
                // added a job with an earlier begin time.
                tokio::select! {
                    _ = tokio::time::sleep(sleep_duration) => {
                        let released = {
                            let mut state_guard = state.write().await;
                            state_guard.release_due_scheduled_jobs()
                        };
                        if !released.is_empty() {
                            tracing::info!(
                                released = ?released,
                                "Released scheduled jobs whose begin time arrived"
                            );
                            // Run a scheduling pass so the released jobs can
                            // start immediately (the direct call avoids a fake
                            // "job submitted" event, which would fire
                            // webhooks/notifications for submitted jobs).
                            super::event_loop::trigger_scheduling(&state, &event_bus, false).await;
                        }
                    }
                    result = events.recv() => {
                        match result {
                            Ok(event) => {
                                let handling_span = event.handling_span("begin_time_monitor");
                                let _entered = handling_span.enter();
                                if matches!(event.event, SchedulerEvent::JobSubmitted { .. }) {
                                    // A new job may have an earlier begin time:
                                    // recalculate the deadline.
                                    continue;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                // Fall through and recompute the deadline.
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                tracing::info!("Event bus closed, begin-time monitor exiting");
                                break;
                            }
                        }
                    }
                }
            }
            None => {
                // No job is waiting on a begin time; wait for a new one to be
                // submitted or released.
                match events.recv().await {
                    Ok(event) => {
                        let handling_span = event.handling_span("begin_time_monitor");
                        let _entered = handling_span.enter();
                        if matches!(event.event, SchedulerEvent::JobSubmitted { .. }) {
                            continue;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        tracing::info!("Event bus closed, begin-time monitor exiting");
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                }
            }
        }
    }
}

/// Run a scheduling pass when the next off-hours window opens, even without new jobs.
pub(super) async fn off_hours_monitor_task(
    state: SharedState,
    event_bus: Arc<EventBus>,
    window: OffHoursWindow,
    mut now: SystemTime,
) {
    while let Some(start) = window.next_start(now) {
        loop {
            let remaining = start.duration_since(SystemTime::now()).unwrap_or_default();
            if remaining.is_zero() {
                break;
            }
            tokio::time::sleep(remaining).await;
        }
        super::event_loop::trigger_scheduling(&state, &event_bus, false).await;
        now = SystemTime::now();
    }
}

/// A stop already in flight must not continually re-arm an expired deadline.
fn job_deadline(state: &SchedulerRuntime, id: u32) -> Option<SystemTime> {
    use gflow::core::job::AttemptPhase;
    // A launch in flight holds no scheduler lock; defer deadline handling
    // until the executor has registered the runner.
    if state.dispatching.contains(&id) || state.terminating.contains(&id) {
        return None;
    }
    let (spec, rt) = state.scheduler.get_job_parts(id)?;
    if rt.state != JobState::Running
        || state
            .timing_out
            .get(&id)
            .is_some_and(|check| check.as_ref().is_none_or(|exited| !exited()))
        || spec
            .shared
            .as_ref()
            .and_then(|s| s.attempt.as_ref())
            .is_some_and(|a| matches!(a.phase, AttemptPhase::Canceling | AttemptPhase::TimingOut))
    {
        return None;
    }
    rt.deadline()
}

/// Recompute only on mutations and deadline expiry. Notify keeps a permit if
/// a job starts between the read lock being released and the wait beginning.
pub(super) async fn timeout_monitor_task(state: SharedState, event_bus: Arc<EventBus>) {
    let changed = state.read().await.deadlines_changed.clone();
    loop {
        let next = {
            let rt = state.read().await;
            rt.job_ids_by_state(JobState::Running)
                .unwrap_or_default()
                .iter()
                .filter_map(|&id| Some((job_deadline(&rt, id)?, id)))
                .min()
        };
        let Some((deadline, job_id)) = next else {
            changed.notified().await;
            continue;
        };
        if let Ok(remaining) = deadline.duration_since(SystemTime::now()) {
            tokio::select! {
                _ = changed.notified() => {}
                _ = tokio::time::sleep(remaining) => {}
            }
            continue;
        }

        let (run_name, executor) = {
            let mut rt = state.write().await;
            if job_deadline(&rt, job_id) != Some(deadline) {
                continue;
            }
            let run_name = rt
                .scheduler
                .get_job_spec(job_id)
                .and_then(|spec| spec.run_name.as_ref().map(ToString::to_string));
            #[cfg(target_os = "linux")]
            if rt.is_shared() {
                if rt.request_stop(job_id, gflow::core::job::AttemptPhase::TimingOut) {
                    drop(rt);
                    if super::persistence::persist_pending_state(&state, false).await {
                        event_bus.publish(SchedulerEvent::JobTimedOut { job_id, run_name });
                    }
                }
                continue;
            }

            // Keep the running allocation and its expired deadline until the
            // executor confirms exit. Other deadlines remain independently armed.
            if rt.timing_out.remove(&job_id).is_some() {
                if let Some(retry) = rt.timeout_job(job_id).await {
                    drop(rt);
                    event_bus.publish(SchedulerEvent::JobTimedOut { job_id, run_name });
                    if let Some(job_id) = retry {
                        event_bus.publish(SchedulerEvent::JobSubmitted { job_id });
                    }
                }
                continue;
            }
            if !rt.terminating.insert(job_id) {
                continue;
            }
            (run_name, rt.executor())
        };

        // Executor termination may shell out (tmux) or read metadata files.
        // Run it on a blocking thread without holding the scheduler lock.
        let wake_check = changed.clone();
        let terminated = tokio::task::spawn_blocking(move || {
            executor.terminate_tracked(job_id, run_name.as_deref(), Some(wake_check))
        })
        .await;

        let mut rt = state.write().await;
        rt.terminating.remove(&job_id);
        rt.deadlines_changed.notify_one();
        let still_running = rt
            .get_job(job_id)
            .is_some_and(|job| job.state == JobState::Running);
        let run_name = rt
            .scheduler
            .get_job_spec(job_id)
            .and_then(|spec| spec.run_name.as_ref().map(ToString::to_string));
        let outcome = match terminated {
            Ok(Ok(Some(exited))) => {
                if still_running {
                    rt.timing_out.insert(job_id, Some(exited));
                } else {
                    rt.timing_out.remove(&job_id);
                }
                continue;
            }
            Ok(Ok(None)) => Ok(()),
            Ok(Err(error)) => Err(error.to_string()),
            Err(error) => Err(format!("terminate task failed: {error}")),
        };
        if let Err(error) = outcome {
            tracing::error!(job_id, %error, "Could not confirm timeout, retaining allocation");
            if still_running {
                rt.timing_out.insert(job_id, None);
            } else {
                rt.timing_out.remove(&job_id);
            }
            continue;
        }
        if still_running {
            rt.timing_out.remove(&job_id);
            if let Some(retry) = rt.timeout_job(job_id).await {
                drop(rt);
                event_bus.publish(SchedulerEvent::JobTimedOut { job_id, run_name });
                if let Some(job_id) = retry {
                    event_bus.publish(SchedulerEvent::JobSubmitted { job_id });
                }
            }
        } else {
            rt.timing_out.remove(&job_id);
        }
    }
}

/// Metrics updater task - updates metrics every 5s
#[cfg(feature = "metrics")]
pub(super) async fn metrics_updater_task(state: SharedState) {
    // Shared queues expose no HTTP metrics endpoint.
    if state.read().await.is_shared() {
        return;
    }
    let mut interval = tokio::time::interval(Duration::from_secs(5));

    loop {
        interval.tick().await;

        let state_guard = state.read().await;

        // Update job state metrics
        gflow::metrics::update_job_state_metrics_runtimes(state_guard.job_runtimes());

        // Update GPU metrics
        let info = state_guard.info();
        let available_gpus = info.gpus.iter().filter(|g| g.available).count();
        let total_gpus = info.gpus.len();
        gflow::metrics::update_resource_metrics(
            available_gpus,
            total_gpus,
            state_guard.available_memory_mb(),
            state_guard.total_memory_mb(),
        );
    }
}

/// Reservation monitor task - uses precise timers for status transitions
pub(super) async fn reservation_monitor_task(
    state: SharedState,
    event_bus: Arc<EventBus>,
    mut events: tokio::sync::broadcast::Receiver<EventEnvelope>,
) {
    // CRITICAL: On startup/reload, immediately update reservation statuses
    // to handle any transitions that occurred while gflowd was down
    {
        let mut state_guard = state.write().await;
        let before_count = state_guard.scheduler.reservations.len();
        state_guard.scheduler.update_reservation_statuses();
        let after_count = state_guard.scheduler.reservations.len();

        if before_count != after_count {
            tracing::info!(
                "Startup: Updated reservation statuses ({} -> {} active reservations)",
                before_count,
                after_count
            );
            state_guard.mark_dirty();
        }
    }

    loop {
        // Calculate next transition time
        let next_transition = {
            let state_guard = state.read().await;
            calculate_next_reservation_transition(&state_guard.scheduler.reservations)
        };

        match next_transition {
            Some(deadline) => {
                let now = std::time::SystemTime::now();
                let sleep_duration = deadline.duration_since(now).unwrap_or_default();
                let wait_for_deadline = async {
                    if !sleep_duration.is_zero() {
                        tokio::time::sleep(sleep_duration).await;
                    }
                };

                // Wait until the next transition or a reservation change event
                tokio::select! {
                    biased;
                    _ = wait_for_deadline => {
                        // Transition time reached, update statuses
                        let mut state_guard = state.write().await;
                        state_guard.scheduler.update_reservation_statuses();
                        state_guard.mark_dirty();
                        drop(state_guard);
                        event_bus.publish(SchedulerEvent::ScheduleRequested);
                    }
                    result = events.recv() => {
                        match result {
                            Ok(event) => {
                                let handling_span = event.handling_span("reservation_monitor");
                                let _entered = handling_span.enter();
                                match event.event {
                                    SchedulerEvent::ReservationCreated { .. } | SchedulerEvent::ReservationCancelled { .. } => {
                                        // Reservation list changed, recalculate next transition
                                        continue;
                                    }
                                    _ => {}
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                tracing::info!("Event bus closed, reservation monitor exiting");
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            }
            None => {
                // No reservations, wait for a new one to be created
                match events.recv().await {
                    Ok(event) => {
                        let handling_span = event.handling_span("reservation_monitor");
                        let _entered = handling_span.enter();
                        if matches!(event.event, SchedulerEvent::ReservationCreated { .. }) {
                            // New reservation added, recalculate
                            continue;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        tracing::info!("Event bus closed, reservation monitor exiting");
                        break;
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Find the earliest unprocessed transition, including overdue deadlines.
fn calculate_next_reservation_transition(
    reservations: &[gflow::core::reservation::GpuReservation],
) -> Option<std::time::SystemTime> {
    reservations
        .iter()
        .filter_map(gflow::core::reservation::GpuReservation::transition_deadline)
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gflow::core::reservation::{GpuReservation, GpuSpec, ReservationStatus};
    use std::time::{Duration, SystemTime};

    #[tokio::test]
    async fn backfill_failed_stop_needs_a_real_exit_report_and_never_retries() {
        struct FailedStop(Arc<tokio::sync::Notify>);
        impl Executor for FailedStop {
            fn execute(&self, _: &Job) -> Result<()> {
                Ok(())
            }
            fn terminate(&self, _: u32, _: Option<&str>) -> Result<()> {
                self.0.notify_one();
                bail!("unknown process group")
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let attempted = Arc::new(tokio::sync::Notify::new());
        let mut rt = SchedulerRuntime::with_state_path(
            Box::new(FailedStop(attempted.clone())),
            dir.path().into(),
            None,
            Default::default(),
            Default::default(),
            Default::default(),
        )
        .unwrap();
        let (id, _) = rt.scheduler.submit_job(
            Job::builder()
                .time_limit(Duration::from_secs(1))
                .max_retries(1)
                .build(),
        );
        assert_eq!(rt.scheduler.prepare_jobs_for_execution().len(), 1);
        rt.scheduler.get_job_runtime_mut(id).unwrap().started_at =
            Some(SystemTime::now() - Duration::from_secs(6));
        let state = Arc::new(RwLock::new(rt));
        let events = Arc::new(EventBus::new(8));
        let monitor = tokio::spawn(timeout_monitor_task(state.clone(), events.clone()));
        attempted.notified().await;
        // Wait for the off-lock failed stop to finish and record `timing_out[id] = None`.
        tokio::time::timeout(Duration::from_secs(3), async {
            while state.read().await.terminating.contains(&id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("terminate_tracked did not finish");
        let mut result = ExecutionResult {
            job_id: id,
            exit_code: None,
            signal: None,
        };
        finalize_execution_result(&state, &events, result).await;
        {
            let rt = state.read().await;
            assert_eq!(rt.get_job(id).unwrap().state, JobState::Running);
            assert!(job_deadline(&rt, id).is_none());
        }
        result.exit_code = Some(1);
        finalize_execution_result(&state, &events, result).await;
        monitor.abort();
        let rt = state.read().await;
        assert_eq!(rt.get_job(id).unwrap().state, JobState::Timeout);
        assert!(rt.timing_out.is_empty() && rt.get_job(id + 1).is_none());
    }

    #[test]
    fn zombie_check_allows_legacy_jobs_without_start_time() {
        let now = SystemTime::now();
        assert!(should_check_missing_session_as_zombie(None, now));
    }

    #[test]
    fn zombie_check_skips_recently_started_jobs() {
        let now = SystemTime::now();
        let started_at = now.checked_sub(Duration::from_secs(5));
        assert!(!should_check_missing_session_as_zombie(started_at, now));
    }

    #[test]
    fn zombie_check_allows_old_running_jobs() {
        let now = SystemTime::now();
        let started_at = now.checked_sub(Duration::from_secs(45));
        assert!(should_check_missing_session_as_zombie(started_at, now));
    }

    #[test]
    fn zombie_check_allows_future_started_at_jobs() {
        let now = SystemTime::now();
        let started_at = now.checked_add(Duration::from_secs(45));
        assert!(should_check_missing_session_as_zombie(started_at, now));
    }

    #[test]
    fn test_calculate_next_transition_no_reservations() {
        let reservations = vec![];
        let result = calculate_next_reservation_transition(&reservations);
        assert!(result.is_none());
    }

    #[test]
    fn test_calculate_next_transition_pending_reservation() {
        let now = SystemTime::now();
        let start_time = now + Duration::from_secs(3600); // 1 hour from now

        let reservation = GpuReservation {
            id: 1,
            user: "alice".into(),
            gpu_spec: GpuSpec::Count(2),
            start_time,
            duration: Duration::from_secs(7200), // 2 hours
            status: ReservationStatus::Pending,
            created_at: now,
            cancelled_at: None,
        };

        let result = calculate_next_reservation_transition(&[reservation]);
        assert_eq!(result, Some(start_time));
    }

    #[test]
    fn test_calculate_next_transition_active_reservation() {
        let now = SystemTime::now();
        let start_time = now - Duration::from_secs(1800); // Started 30 min ago
        let duration = Duration::from_secs(3600); // 1 hour total
        let end_time = start_time + duration;

        let mut reservation = GpuReservation {
            id: 1,
            user: "alice".into(),
            gpu_spec: GpuSpec::Count(2),
            start_time,
            duration,
            status: ReservationStatus::Active,
            created_at: now - Duration::from_secs(2000),
            cancelled_at: None,
        };

        let result = calculate_next_reservation_transition(&[reservation.clone()]);
        assert_eq!(result, Some(end_time));

        // Test with completed reservation (should be ignored)
        reservation.status = ReservationStatus::Completed;
        let result = calculate_next_reservation_transition(&[reservation]);
        assert!(result.is_none());
    }

    #[test]
    fn test_calculate_next_transition_multiple_reservations() {
        let now = SystemTime::now();
        let start1 = now + Duration::from_secs(3600); // 1 hour from now
        let start2 = now + Duration::from_secs(1800); // 30 min from now (earlier)
        let start3 = now + Duration::from_secs(7200); // 2 hours from now

        let reservations = vec![
            GpuReservation {
                id: 1,
                user: "alice".into(),
                gpu_spec: GpuSpec::Count(2),
                start_time: start1,
                duration: Duration::from_secs(3600),
                status: ReservationStatus::Pending,
                created_at: now,
                cancelled_at: None,
            },
            GpuReservation {
                id: 2,
                user: "bob".into(),
                gpu_spec: GpuSpec::Count(1),
                start_time: start2,
                duration: Duration::from_secs(3600),
                status: ReservationStatus::Pending,
                created_at: now,
                cancelled_at: None,
            },
            GpuReservation {
                id: 3,
                user: "charlie".into(),
                gpu_spec: GpuSpec::Count(1),
                start_time: start3,
                duration: Duration::from_secs(3600),
                status: ReservationStatus::Pending,
                created_at: now,
                cancelled_at: None,
            },
        ];

        let result = calculate_next_reservation_transition(&reservations);
        // Should return the earliest transition time (start2)
        assert_eq!(result, Some(start2));
    }

    #[test]
    fn test_calculate_next_transition_keeps_overdue_end_time() {
        let now = SystemTime::now();
        let past_time = now - Duration::from_secs(3600);
        let duration = Duration::from_secs(1800);
        let future_time = now + Duration::from_secs(3600);

        let reservations = vec![
            GpuReservation {
                id: 1,
                user: "alice".into(),
                gpu_spec: GpuSpec::Count(2),
                start_time: past_time,
                duration,
                status: ReservationStatus::Active,
                created_at: now - Duration::from_secs(7200),
                cancelled_at: None,
            },
            GpuReservation {
                id: 2,
                user: "bob".into(),
                gpu_spec: GpuSpec::Count(1),
                start_time: future_time,
                duration: Duration::from_secs(3600),
                status: ReservationStatus::Pending,
                created_at: now,
                cancelled_at: None,
            },
        ];

        let result = calculate_next_reservation_transition(&reservations);
        assert_eq!(result, Some(past_time + duration));
    }

    #[test]
    fn test_calculate_next_transition_cancelled_ignored() {
        let now = SystemTime::now();
        let start_time = now + Duration::from_secs(3600);

        let reservation = GpuReservation {
            id: 1,
            user: "alice".into(),
            gpu_spec: GpuSpec::Count(2),
            start_time,
            duration: Duration::from_secs(3600),
            status: ReservationStatus::Cancelled,
            created_at: now,
            cancelled_at: Some(now),
        };

        let result = calculate_next_reservation_transition(&[reservation]);
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn terminating_job_cannot_be_settled_by_finish_cancel_or_execution_result() {
        struct TestNoopExecutor;
        impl Executor for TestNoopExecutor {
            fn execute(&self, _: &Job) -> Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut runtime = SchedulerRuntime::with_state_path(
            Box::new(TestNoopExecutor),
            dir.path().to_path_buf(),
            None,
            gflow::core::gpu_allocation::GpuAllocationStrategy::Sequential,
            gflow::config::ProjectsConfig::default(),
            gflow::config::FairShareConfig::default(),
        )
        .unwrap();
        let (job_id, _) = runtime.scheduler.submit_job(
            Job::builder()
                .command("sleep 60")
                .submitted_by("tester")
                .build(),
        );
        assert_eq!(runtime.scheduler.prepare_jobs_for_execution().len(), 1);
        runtime.terminating.insert(job_id);
        let state = Arc::new(RwLock::new(runtime));
        let events = Arc::new(EventBus::new(8));

        assert!(!state.write().await.finish_job(job_id).await);
        assert!(!state.write().await.cancel_job(job_id).await);
        assert!(state.write().await.fail_job(job_id).await.is_none());

        finalize_execution_result(
            &state,
            &events,
            ExecutionResult {
                job_id,
                exit_code: Some(0),
                signal: None,
            },
        )
        .await;
        assert_eq!(
            state.read().await.get_job(job_id).unwrap().state,
            JobState::Running
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn shared_timeout_monitor_persists_before_publishing_and_wakes_runner() {
        use gflow::core::job::SharedJob;

        let dir = tempfile::tempdir().unwrap();
        let mut runtime = SchedulerRuntime::with_state_path(
            Box::new(LeaseExecutor),
            dir.path().to_path_buf(),
            None,
            gflow::core::gpu_allocation::GpuAllocationStrategy::Sequential,
            gflow::config::ProjectsConfig::default(),
            gflow::config::FairShareConfig::default(),
        )
        .unwrap();
        let mut job = Job::builder()
            .command("sleep 60")
            .submitted_by("alice")
            .time_limit(Duration::from_millis(50))
            .build();
        job.shared = Some(Box::new(SharedJob {
            owner_uid: 1001,
            argv: vec!["sleep".into(), "60".into()],
            ..Default::default()
        }));
        let (job_id, _) = runtime.scheduler.submit_job(job);
        let events = Arc::new(EventBus::new(16));
        let mut rx = runtime.attach_runner(1001, &events);
        let mut prepared = runtime.scheduler.prepare_jobs_for_execution();
        assert_eq!(prepared.len(), 1);
        runtime.reserve_attempt(&mut prepared[0]).unwrap();
        runtime.mark_dirty();
        let state = Arc::new(RwLock::new(runtime));
        assert!(super::persistence::persist_pending_state(&state, false).await);

        let mut sub = events.subscribe();
        let monitor = tokio::spawn(timeout_monitor_task(
            Arc::clone(&state),
            Arc::clone(&events),
        ));

        let timed_out = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(env) = sub.recv().await {
                    if matches!(env.event, SchedulerEvent::JobTimedOut { job_id: id, .. } if id == job_id)
                    {
                        break true;
                    }
                }
            }
        })
        .await
        .unwrap_or(false);
        monitor.abort();
        assert!(timed_out);
        assert!(!state.read().await.dirty);
        assert!(matches!(rx.try_recv(), Ok(())));
    }
}
