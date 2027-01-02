use super::super::state::ServerState;
use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};

#[axum::debug_handler]
pub(in crate::multicall::gflowd::server) async fn info(
    State(server_state): State<ServerState>,
) -> impl IntoResponse {
    let state = server_state.scheduler.read().await;
    let info = state.info();
    (StatusCode::OK, Json(info))
}

#[axum::debug_handler]
pub(in crate::multicall::gflowd::server) async fn daemon_status(
    State(server_state): State<ServerState>,
) -> impl IntoResponse {
    use gflow::core::info::DaemonStatus;

    let state = server_state.scheduler.read().await;
    let info = state.info();
    let gpu_total = info.gpus.len();
    let gpu_available = info.gpus.iter().filter(|g| g.available).count();
    let status = DaemonStatus {
        version: gflow::build_info::version()
            .lines()
            .next()
            .unwrap_or_default()
            .to_string(),
        pid: std::process::id(),
        uptime_secs: server_state.started_at.elapsed().as_secs(),
        executor: info.executor,
        gpu_total,
        gpu_available,
    };
    (StatusCode::OK, Json(status))
}

#[axum::debug_handler]
pub(in crate::multicall::gflowd::server) async fn get_health(
    State(server_state): State<ServerState>,
) -> impl IntoResponse {
    let pid = std::process::id();

    let state = server_state.scheduler.read().await;
    let state_writable = state.state_writable();
    let journal_writable = state.journal_writable();
    let mode = state.persistence_mode();
    if state_writable {
        return (
            StatusCode::OK,
            Json(serde_json::json!({ "status": "ok", "pid": pid })),
        );
    }

    let backup_path = state.state_backup_path().map(|p| p.display().to_string());
    let journal_path = state.journal_path().display().to_string();

    if journal_writable {
        return (
            StatusCode::OK,
            Json(serde_json::json!({
                "status": "recovery",
                "mode": mode,
                "pid": pid,
                "detail": state.state_load_error(),
                "state_backup": backup_path,
                "journal": journal_path,
                "journal_error": state.journal_error(),
            })),
        );
    }

    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({
            "status": "read_only",
            "pid": pid,
            "detail": state.state_load_error(),
            "state_backup": backup_path,
            "journal": journal_path,
            "journal_error": state.journal_error(),
        })),
    )
}
