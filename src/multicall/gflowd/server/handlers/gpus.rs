use super::super::state::{reject_if_read_only, ServerState};
use crate::multicall::gflowd::events::SchedulerEvent;
use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};

#[axum::debug_handler]
pub(in crate::multicall::gflowd::server) async fn list_ignored_gpu_processes(
    State(server_state): State<ServerState>,
) -> impl IntoResponse {
    let state = server_state.scheduler.read().await;
    let processes = state.list_ignored_gpu_processes();
    (StatusCode::OK, Json(processes))
}

#[derive(serde::Deserialize)]
pub(in crate::multicall::gflowd::server) struct SetGpusRequest {
    allowed_indices: Option<Vec<u32>>,
}

#[derive(serde::Deserialize)]
pub(in crate::multicall::gflowd::server) struct GpuProcessOverrideRequest {
    gpu_index: u32,
    pid: u32,
}

#[axum::debug_handler]
pub(in crate::multicall::gflowd::server) async fn set_allowed_gpus(
    State(server_state): State<ServerState>,
    Json(request): Json<SetGpusRequest>,
) -> Response {
    if let Some(resp) = reject_if_read_only(&server_state).await {
        return resp;
    }
    let mut state = server_state.scheduler.write().await;

    // Validate GPU indices
    let detected_count = state.gpu_slots_count();
    if let Some(ref allowed) = request.allowed_indices {
        let invalid: Vec<_> = allowed
            .iter()
            .filter(|&&idx| idx >= detected_count as u32)
            .copied()
            .collect();

        if !invalid.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": format!(
                        "Invalid GPU indices {:?} (only {} GPUs detected)",
                        invalid, detected_count
                    )
                })),
            )
                .into_response();
        }
    }

    state.set_allowed_gpu_indices(request.allowed_indices.clone());
    server_state
        .event_bus
        .publish(SchedulerEvent::ScheduleRequested);

    tracing::info!(allowed_indices = ?request.allowed_indices, "GPU configuration updated");

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "allowed_gpu_indices": request.allowed_indices
        })),
    )
        .into_response()
}

#[axum::debug_handler]
pub(in crate::multicall::gflowd::server) async fn ignore_gpu_process(
    State(server_state): State<ServerState>,
    Json(request): Json<GpuProcessOverrideRequest>,
) -> Response {
    if let Some(resp) = reject_if_read_only(&server_state).await {
        return resp;
    }

    let result = crate::multicall::gflowd::scheduler_runtime::ignore_gpu_process_async(
        &server_state.scheduler,
        request.gpu_index,
        request.pid,
        &server_state.event_bus,
    )
    .await;

    match result {
        Ok((inserted, available_after)) => {
            tracing::warn!(
                gpu_index = request.gpu_index,
                pid = request.pid,
                inserted,
                "Manual GPU process ignore override updated"
            );
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "gpu_index": request.gpu_index,
                    "pid": request.pid,
                    "inserted": inserted,
                    "available": available_after,
                })),
            )
                .into_response()
        }
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": error.to_string()
            })),
        )
            .into_response(),
    }
}

#[axum::debug_handler]
pub(in crate::multicall::gflowd::server) async fn unignore_gpu_process(
    State(server_state): State<ServerState>,
    Json(request): Json<GpuProcessOverrideRequest>,
) -> Response {
    if let Some(resp) = reject_if_read_only(&server_state).await {
        return resp;
    }

    let (removed, available_after) =
        match crate::multicall::gflowd::scheduler_runtime::unignore_gpu_process_async(
            &server_state.scheduler,
            request.gpu_index,
            request.pid,
            &server_state.event_bus,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::error!(
                    gpu_index = request.gpu_index,
                    pid = request.pid,
                    %error,
                    "Failed to unignore GPU process"
                );
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "error": error.to_string()
                    })),
                )
                    .into_response();
            }
        };

    if !removed {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": format!(
                    "Ignore override for PID {} on GPU {} was not found",
                    request.pid, request.gpu_index
                )
            })),
        )
            .into_response();
    }

    tracing::info!(
        gpu_index = request.gpu_index,
        pid = request.pid,
        "Manual GPU process ignore override removed"
    );

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "gpu_index": request.gpu_index,
            "pid": request.pid,
            "removed": true,
            "available": available_after,
        })),
    )
        .into_response()
}
