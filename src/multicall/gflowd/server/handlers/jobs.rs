use super::super::shared::Peer;
use super::super::state::{reject_if_read_only, ServerState};
use crate::multicall::gflowd::events::SchedulerEvent;
use axum::Extension;
use axum::{
    extract::{Path, Query, State},
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use gflow::client::{JobBatch, ListJobsQuery, LIST_JOBS_TOTAL_HEADER};
use gflow::core::job::{Job, JobRuntime, JobSpec, JobState};
use std::borrow::Cow;

fn merge_job_ids<'a>(mut indexes: impl Iterator<Item = &'a [u32]>) -> Cow<'a, [u32]> {
    let first = indexes.next().unwrap_or_default();
    let Some(second) = indexes.next() else {
        return Cow::Borrowed(first);
    };

    let mut ids = first.to_vec();
    ids.extend_from_slice(second);
    ids.extend(indexes.flatten().copied());
    ids.sort_unstable();
    ids.dedup();
    Cow::Owned(ids)
}

#[axum::debug_handler]
pub(in crate::multicall::gflowd::server) async fn list_jobs(
    State(server_state): State<ServerState>,
    Query(params): Query<ListJobsQuery>,
    peer: Option<Extension<Peer>>,
) -> Result<Response, StatusCode> {
    let states: Vec<JobState> = params
        .state
        .iter()
        .flat_map(|states| states.split(','))
        .filter_map(|state| state.trim().parse().ok())
        .collect();
    let users: Vec<&str> = params
        .user
        .iter()
        .flat_map(|users| users.split(','))
        .map(str::trim)
        .collect();
    let time_filter = params.created_after.and_then(|secs| {
        use std::time::{Duration, UNIX_EPOCH};
        UNIX_EPOCH.checked_add(Duration::from_secs(secs.max(0) as u64))
    });

    let state = server_state.scheduler.read().await;
    let specs = state.job_specs();
    let runtimes = state.job_runtimes();
    // Use the smaller index when both filters are present.
    let user_ids = users.iter().filter_map(|user| state.job_ids_by_user(user));
    let state_ids = states
        .iter()
        .filter_map(|&state_name| state.job_ids_by_state(state_name));
    let candidate_ids = match (users.is_empty(), states.is_empty()) {
        (true, true) => None,
        (false, true) => Some(merge_job_ids(user_ids)),
        (true, false) => Some(merge_job_ids(state_ids)),
        (false, false) => {
            let user_count = user_ids.clone().map(|ids| ids.len()).sum::<usize>();
            let state_count = state_ids.clone().map(|ids| ids.len()).sum::<usize>();
            Some(if user_count <= state_count {
                merge_job_ids(user_ids)
            } else {
                merge_job_ids(state_ids)
            })
        }
    };

    let offset = params.offset.unwrap_or(0);
    let limit = params.limit.unwrap_or(usize::MAX);
    let descending = params
        .order
        .as_deref()
        .is_some_and(|order| order.eq_ignore_ascii_case("desc"));
    let mut matched = 0;
    let mut jobs = Vec::new();
    let mut collect_job = |(spec, rt): (&JobSpec, &JobRuntime)| {
        if (!states.is_empty() && !states.contains(&rt.state))
            || (!users.is_empty() && !users.contains(&spec.submitted_by.as_str()))
            || time_filter.is_some_and(|cutoff| spec.submitted_at.is_none_or(|ts| ts < cutoff))
        {
            return false;
        }

        if matched >= offset && jobs.len() < limit {
            let job = Job::from_parts(spec.clone(), rt.clone());
            jobs.push(match &peer {
                Some(Extension(peer)) => peer.visible(job),
                None => job,
            });
        }
        matched += 1;
        !params.include_total && jobs.len() >= limit
    };

    if let Some(ids) = candidate_ids {
        let visit_id = |&id: &u32| {
            let Some(index) = id.checked_sub(1).map(|index| index as usize) else {
                return false;
            };
            specs
                .get(index)
                .zip(runtimes.get(index))
                .is_some_and(&mut collect_job)
        };
        if descending {
            ids.iter().rev().any(visit_id);
        } else {
            ids.iter().any(visit_id);
        }
    } else {
        let mut records = specs.iter().zip(runtimes);
        if descending {
            records.rev().any(collect_job);
        } else {
            records.any(collect_job);
        }
    }

    for job in &mut jobs {
        state.annotate_lease(job);
    }
    let executor = state.executor();
    drop(state);
    // Liveness is a display hint. Probe after snapshotting the page and releasing the lock.
    if jobs.iter().any(|job| job.state == JobState::Running) {
        jobs = tokio::task::spawn_blocking(move || {
            executor.annotate_liveness(&mut jobs);
            jobs
        })
        .await
        .map_err(|error| {
            tracing::error!(%error, "Job liveness probe failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    }

    let mut response = Json(jobs).into_response();
    if params.include_total {
        response
            .headers_mut()
            .insert(LIST_JOBS_TOTAL_HEADER, HeaderValue::from(matched));
    }
    Ok(response)
}

#[axum::debug_handler]
pub(in crate::multicall::gflowd::server) async fn create_job(
    State(server_state): State<ServerState>,
    Json(input): Json<Job>,
) -> Response {
    if let Some(resp) = reject_if_read_only(&server_state).await {
        return resp;
    }
    tracing::info!(
        user = %input.submitted_by,
        gpus = input.gpus,
        group_id = ?input.group_id,
        max_concurrent = ?input.max_concurrent,
        "Received job submission"
    );

    // Validate dependency and submit job. External tmux session names are
    // probed off-lock; the write lock only performs in-memory scheduling.
    let external_reserved =
        crate::multicall::gflowd::scheduler_runtime::prefetch_external_run_names(
            &server_state.scheduler,
        )
        .await;
    let (job_id, run_name) = {
        let mut state = server_state.scheduler.write().await;

        // Collect all dependencies (legacy + new)
        let mut all_deps = input.depends_on_ids.clone();
        if let Some(dep) = input.depends_on {
            if !all_deps.contains(&dep) {
                all_deps.push(dep);
            }
        }

        // Validate all dependencies exist
        for dep_id in &all_deps {
            if state.get_job(*dep_id).is_none() {
                tracing::warn!(
                    dep_id = dep_id,
                    "Job submission failed: dependency job does not exist"
                );
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": format!("Dependency job {} does not exist", dep_id)
                    })),
                )
                    .into_response();
            }
        }

        // Check for circular dependencies
        let next_id = state.next_job_id();
        if let Err(cycle_msg) = state.validate_no_circular_dependency(next_id, &all_deps) {
            tracing::warn!("Circular dependency detected: {}", cycle_msg);
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": cycle_msg
                })),
            )
                .into_response();
        }

        let (job_id, run_name, _job_clone) = match state
            .submit_job_with_reserved(input, external_reserved)
            .await
        {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(%error, "Job submission failed: project policy validation");
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": error.to_string()
                    })),
                )
                    .into_response();
            }
        };
        (job_id, run_name)
    }; // Lock released here

    // Publish JobSubmitted event to trigger scheduling
    server_state
        .event_bus
        .publish(SchedulerEvent::JobSubmitted { job_id });

    // Record metrics
    #[cfg(feature = "metrics")]
    {
        let state = server_state.scheduler.read().await;
        if let Some(job) = state.get_job(job_id) {
            gflow::metrics::JOB_SUBMISSIONS
                .with_label_values(&[&job.submitted_by])
                .inc();
        }
    }

    tracing::info!(job_id = job_id, run_name = %run_name, "Job created");

    (
        StatusCode::CREATED,
        Json(serde_json::json!({ "id": job_id, "run_name": run_name })),
    )
        .into_response()
}

#[axum::debug_handler]
pub(in crate::multicall::gflowd::server) async fn create_jobs_batch(
    State(server_state): State<ServerState>,
    peer: Option<Extension<Peer>>,
    Json(batch): Json<JobBatch>,
) -> Response {
    if let Some(resp) = reject_if_read_only(&server_state).await {
        return resp;
    }
    let (mut input, shared) = match (peer, batch) {
        (None, JobBatch::Personal(jobs)) => (jobs, None),
        (Some(Extension(peer)), JobBatch::Shared { jobs, environment }) => {
            (jobs, Some((peer, environment)))
        }
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                "Submission does not match queue mode",
            )
                .into_response()
        }
    };
    if input.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "Batch must contain at least one job"})),
        )
            .into_response();
    }

    if input.len() > 1000 {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(serde_json::json!({"error": "Batch size exceeds maximum of 1000 jobs"})),
        )
            .into_response();
    }

    let snapshot = if let Some((peer, environment)) = shared {
        match peer.bind(&mut input) {
            Ok(id) => Some((id, environment)),
            Err(error) => return (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
        }
    } else {
        None
    };
    tracing::info!(count = input.len(), "Received batch job submission");

    // Validate and submit jobs. Probe external tmux session names off-lock.
    let external_reserved =
        crate::multicall::gflowd::scheduler_runtime::prefetch_external_run_names(
            &server_state.scheduler,
        )
        .await;
    let (results, _jobs_to_save, _next_job_id) = {
        let mut state = server_state.scheduler.write().await;

        // Validate all dependencies exist before submitting any (fail-fast)
        for job in &input {
            // Collect all dependencies (legacy + new)
            let mut all_deps = job.depends_on_ids.clone();
            if let Some(dep) = job.depends_on {
                if !all_deps.contains(&dep) {
                    all_deps.push(dep);
                }
            }

            // Validate all dependencies exist
            for dep_id in &all_deps {
                if state.get_job(*dep_id).is_none() {
                    tracing::warn!(
                        dep_id = dep_id,
                        "Batch job submission failed: dependency job does not exist"
                    );
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "error": format!("Dependency job {} does not exist", dep_id)
                        })),
                    )
                        .into_response();
                }
            }

            // Check for circular dependencies
            let next_id = state.next_job_id();
            if let Err(cycle_msg) = state.validate_no_circular_dependency(next_id, &all_deps) {
                tracing::warn!("Circular dependency detected: {}", cycle_msg);
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": cycle_msg
                    })),
                )
                    .into_response();
            }
        }

        match state
            .submit_jobs_with_reserved(input, snapshot, external_reserved)
            .await
        {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(%error, "Batch job submission failed: project policy validation");
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": error.to_string()
                    })),
                )
                    .into_response();
            }
        }
    }; // Lock released here

    // Publish JobSubmitted events for all submitted jobs
    for (job_id, _, _) in &results {
        server_state
            .event_bus
            .publish(SchedulerEvent::JobSubmitted { job_id: *job_id });
    }

    // Record metrics
    #[cfg(feature = "metrics")]
    for (_, _, submitted_by) in &results {
        gflow::metrics::JOB_SUBMISSIONS
            .with_label_values(&[submitted_by])
            .inc();
    }

    tracing::info!(count = results.len(), "Batch jobs created");

    let response: Vec<_> = results
        .into_iter()
        .map(|(job_id, run_name, _)| {
            serde_json::json!({
                "id": job_id,
                "run_name": run_name
            })
        })
        .collect();

    (
        StatusCode::CREATED,
        Json(serde_json::Value::Array(response)),
    )
        .into_response()
}

#[axum::debug_handler]
pub(in crate::multicall::gflowd::server) async fn get_job(
    State(server_state): State<ServerState>,
    Path(id): Path<u32>,
) -> Result<Json<Job>, StatusCode> {
    let state = server_state.scheduler.read().await;
    let Some(mut job) = state.get_job(id) else {
        return Err(StatusCode::NOT_FOUND);
    };
    state.annotate_lease(&mut job);
    let needs_liveness = job.state == JobState::Running;
    let executor = state.executor();
    drop(state);
    let job = if needs_liveness {
        tokio::task::spawn_blocking(move || {
            executor.annotate_liveness(std::slice::from_mut(&mut job));
            job
        })
        .await
        .map_err(|error| {
            tracing::error!(%error, job_id = id, "Job liveness probe failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
    } else {
        job
    };
    Ok(Json(job))
}

#[axum::debug_handler]
pub(in crate::multicall::gflowd::server) async fn finish_job(
    State(server_state): State<ServerState>,
    Path(id): Path<u32>,
) -> Response {
    if let Some(resp) = reject_if_read_only(&server_state).await {
        return resp;
    }
    tracing::info!(job_id = id, "Finishing job");

    // Get job info before finishing (for metrics and events)
    #[cfg(feature = "metrics")]
    let user = {
        let state = server_state.scheduler.read().await;
        state.get_job(id).map(|j| j.submitted_by.clone())
    };

    let (success, gpu_ids, memory_mb) = {
        let mut state = server_state.scheduler.write().await;
        let job_info = state
            .get_job(id)
            .map(|j| (j.gpu_ids.clone(), j.memory_limit_mb));
        let success = state.finish_job(id).await;
        if let Some((gpu_ids, memory_mb)) = job_info {
            (success, gpu_ids, memory_mb)
        } else {
            (success, None, None)
        }
    }; // Lock released here

    if success {
        // Publish JobCompleted event to trigger scheduling and cascade
        server_state
            .event_bus
            .publish(SchedulerEvent::JobCompleted {
                job_id: id,
                final_state: JobState::Finished,
                gpu_ids,
                memory_mb,
            });
    }

    // Record metrics only on successful transition
    #[cfg(feature = "metrics")]
    if success {
        if let Some(submitted_by) = user {
            gflow::metrics::JOB_FINISHED
                .with_label_values(&[&submitted_by])
                .inc();
        }
    }

    if success {
        (StatusCode::OK, Json(())).into_response()
    } else {
        (StatusCode::NOT_FOUND, Json(())).into_response()
    }
}

#[axum::debug_handler]
pub(in crate::multicall::gflowd::server) async fn fail_job(
    State(server_state): State<ServerState>,
    Path(id): Path<u32>,
) -> Response {
    if let Some(resp) = reject_if_read_only(&server_state).await {
        return resp;
    }
    tracing::info!(job_id = id, "Failing job");

    // Get user and job info before failing (for metrics and events)
    #[cfg(feature = "metrics")]
    let user = {
        let state = server_state.scheduler.read().await;
        state.get_job(id).map(|j| j.submitted_by.clone())
    };

    let (_success, gpu_ids, memory_mb) = {
        let state = server_state.scheduler.read().await;
        if let Some(job) = state.get_job(id) {
            (true, job.gpu_ids.clone(), job.memory_limit_mb)
        } else {
            (false, None, None)
        }
    };

    let result = {
        let mut state = server_state.scheduler.write().await;
        state.explicit_fail_job(id).await
    }; // Lock released here

    if result {
        // Publish JobCompleted event to trigger cascade cancellation
        server_state
            .event_bus
            .publish(SchedulerEvent::JobCompleted {
                job_id: id,
                final_state: JobState::Failed,
                gpu_ids,
                memory_mb,
            });

        #[cfg(feature = "metrics")]
        if let Some(submitted_by) = user {
            gflow::metrics::JOB_FAILED
                .with_label_values(&[&submitted_by])
                .inc();
        }

        (StatusCode::OK, Json(())).into_response()
    } else {
        (StatusCode::NOT_FOUND, Json(())).into_response()
    }
}

#[axum::debug_handler]
pub(in crate::multicall::gflowd::server) async fn cancel_job(
    State(server_state): State<ServerState>,
    Path(id): Path<u32>,
) -> Response {
    if let Some(resp) = reject_if_read_only(&server_state).await {
        return resp;
    }
    tracing::info!(job_id = id, "Cancelling job");

    // Get user and job info before cancelling (for metrics and events)
    #[cfg(feature = "metrics")]
    let user = {
        let state = server_state.scheduler.read().await;
        state.get_job(id).map(|j| j.submitted_by.clone())
    };

    let (_success, gpu_ids, memory_mb) = {
        let state = server_state.scheduler.read().await;
        if let Some(job) = state.get_job(id) {
            (true, job.gpu_ids.clone(), job.memory_limit_mb)
        } else {
            (false, None, None)
        }
    };

    let result = {
        let mut state = server_state.scheduler.write().await;
        let canceled = state.cancel_job(id).await;
        if canceled
            && state.is_shared()
            && state
                .get_job(id)
                .is_some_and(|job| job.state == JobState::Running)
        {
            return StatusCode::ACCEPTED.into_response();
        }
        canceled
    }; // Lock released here

    if result {
        // Publish JobCompleted event to trigger cascade cancellation
        server_state
            .event_bus
            .publish(SchedulerEvent::JobCompleted {
                job_id: id,
                final_state: JobState::Cancelled,
                gpu_ids,
                memory_mb,
            });
    }

    // Record metrics only on successful transition
    #[cfg(feature = "metrics")]
    if result {
        if let Some(submitted_by) = user {
            gflow::metrics::JOB_CANCELLED
                .with_label_values(&[&submitted_by])
                .inc();
        }
    }

    if result {
        (StatusCode::OK, Json(())).into_response()
    } else {
        (StatusCode::NOT_FOUND, Json(())).into_response()
    }
}

#[axum::debug_handler]
pub(in crate::multicall::gflowd::server) async fn hold_job(
    State(server_state): State<ServerState>,
    Path(id): Path<u32>,
) -> Response {
    if let Some(resp) = reject_if_read_only(&server_state).await {
        return resp;
    }
    tracing::info!(job_id = id, "Holding job");

    let success = {
        let mut state = server_state.scheduler.write().await;
        state.hold_job(id).await
    }; // Lock released here

    if success {
        // A held job no longer needs the resources protected for backfill.
        server_state
            .event_bus
            .publish(SchedulerEvent::ScheduleRequested);
        (StatusCode::OK, Json(())).into_response()
    } else {
        (StatusCode::NOT_FOUND, Json(())).into_response()
    }
}

/// Optional query parameters for the release endpoint.
#[derive(Debug, serde::Deserialize)]
pub(in crate::multicall::gflowd::server) struct ReleaseQuery {
    /// Unix seconds (epoch) at which the job should start. When present the
    /// release is deferred: the job is queued now but is not runnable before
    /// this time (delayed release, `gjob release --at <time>`).
    pub at: Option<i64>,
}

#[axum::debug_handler]
pub(in crate::multicall::gflowd::server) async fn release_job(
    State(server_state): State<ServerState>,
    Path(id): Path<u32>,
    Query(query): Query<ReleaseQuery>,
) -> Response {
    if let Some(resp) = reject_if_read_only(&server_state).await {
        return resp;
    }
    tracing::info!(job_id = id, at = ?query.at, "Releasing job");

    let success = {
        let mut state = server_state.scheduler.write().await;
        match query.at {
            Some(unix_secs) if unix_secs >= 0 => {
                let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(unix_secs as u64);
                state.release_job_at(id, at).await
            }
            Some(_) => {
                tracing::error!(job_id = id, "Invalid release time (negative unix seconds)");
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": "Invalid release time: 'at' must be a non-negative unix timestamp"
                    })),
                )
                    .into_response();
            }
            None => state.release_job(id).await,
        }
    }; // Lock released here

    if success {
        // Publish JobSubmitted event since released job may be ready to run
        server_state
            .event_bus
            .publish(SchedulerEvent::JobSubmitted { job_id: id });
    }

    if success {
        (StatusCode::OK, Json(())).into_response()
    } else {
        (StatusCode::NOT_FOUND, Json(())).into_response()
    }
}

#[axum::debug_handler]
pub(in crate::multicall::gflowd::server) async fn update_job(
    State(server_state): State<ServerState>,
    Path(id): Path<u32>,
    Json(request): Json<UpdateJobRequest>,
) -> Response {
    if let Some(resp) = reject_if_read_only(&server_state).await {
        return resp;
    }
    tracing::info!(job_id = id, "Updating job parameters");

    let result = {
        let mut state = server_state.scheduler.write().await;
        state.update_job(id, request).await
    }; // Lock released here

    match result {
        Ok((job, updated_fields)) => {
            tracing::info!(
                job_id = id,
                updated_fields = ?updated_fields,
                "Job updated successfully"
            );

            // Trigger re-scheduling in case updated fields affect scheduling decisions
            server_state
                .event_bus
                .publish(SchedulerEvent::JobUpdated { job_id: id });

            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "job": job,
                    "updated_fields": updated_fields,
                })),
            )
                .into_response()
        }
        Err(error) => {
            tracing::error!(job_id = id, error = %error, "Failed to update job");
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": error,
                })),
            )
                .into_response()
        }
    }
}

#[axum::debug_handler]
pub(in crate::multicall::gflowd::server) async fn resolve_dependency(
    State(server_state): State<ServerState>,
    axum::extract::Query(params): axum::extract::Query<ResolveDependencyQuery>,
) -> impl IntoResponse {
    let state = server_state.scheduler.read().await;

    if let Some(resolved_id) = state.resolve_dependency(&params.username, &params.shorthand) {
        (
            StatusCode::OK,
            Json(serde_json::json!({ "job_id": resolved_id })),
        )
    } else {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": format!("Cannot resolve dependency '{}' for user '{}'", params.shorthand, params.username)
            })),
        )
    }
}

#[derive(serde::Deserialize)]
pub(in crate::multicall::gflowd::server) struct ResolveDependencyQuery {
    username: String,
    shorthand: String,
}

#[derive(serde::Deserialize)]
pub(in crate::multicall::gflowd::server) struct SetGroupMaxConcurrencyRequest {
    max_concurrent: usize,
}

pub(crate) use gflow::client::UpdateJobRequest;

#[axum::debug_handler]
pub(in crate::multicall::gflowd::server) async fn set_group_max_concurrency(
    State(server_state): State<ServerState>,
    Path(group_id): Path<String>,
    Json(request): Json<SetGroupMaxConcurrencyRequest>,
) -> Response {
    if let Some(resp) = reject_if_read_only(&server_state).await {
        return resp;
    }
    tracing::info!(
        group_id = %group_id,
        max_concurrent = request.max_concurrent,
        "Setting group max_concurrency"
    );

    // Parse group_id string to UUID
    let group_uuid = match uuid::Uuid::parse_str(&group_id) {
        Ok(uuid) => uuid,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": format!("Invalid UUID format: '{}'", group_id)
                })),
            )
                .into_response();
        }
    };

    let updated_jobs = {
        let mut state = server_state.scheduler.write().await;

        // Find all jobs in this group and collect their IDs
        let job_ids: Vec<u32> = state
            .job_runtimes()
            .iter()
            .filter(|rt| rt.group_id.as_ref() == Some(&group_uuid))
            .map(|rt| rt.id)
            .collect();

        if job_ids.is_empty() {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": format!("No jobs found with group_id '{}'", group_id)
                })),
            )
                .into_response();
        }

        // Update max_concurrent for all jobs in the group
        let mut updated_jobs = Vec::new();
        for job_id in job_ids {
            if let Some(job) = state.update_job_max_concurrent(job_id, request.max_concurrent) {
                updated_jobs.push(job);
            }
        }

        updated_jobs
    }; // Lock released here

    server_state
        .event_bus
        .publish(SchedulerEvent::ScheduleRequested);
    tracing::info!(
        group_id = %group_id,
        updated_count = updated_jobs.len(),
        "Group max_concurrency updated"
    );

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "group_id": group_id,
            "max_concurrent": request.max_concurrent,
            "updated_jobs": updated_jobs.len()
        })),
    )
        .into_response()
}
