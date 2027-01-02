use super::super::events::EventBus;
use super::super::scheduler_runtime::SharedState;
use super::super::state_saver::StateSaverHandle;
use axum::{
    extract::FromRequestParts,
    http::{request::Parts, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use std::sync::Arc;
use std::time::Instant;

/// Server state that includes both the scheduler and the event bus
#[derive(Clone)]
pub(super) struct ServerState {
    pub(super) scheduler: SharedState,
    pub(super) event_bus: Arc<EventBus>,
    pub(super) _state_saver: StateSaverHandle,
    /// When the daemon started, used to report uptime via `GET /status`.
    pub(super) started_at: Instant,
}

impl ServerState {
    pub(super) fn new(
        scheduler: SharedState,
        event_bus: Arc<EventBus>,
        state_saver: StateSaverHandle,
    ) -> Self {
        Self {
            scheduler,
            event_bus,
            _state_saver: state_saver,
            started_at: Instant::now(),
        }
    }
}

/// Extractor guaranteeing the daemon is writable (persistence available).
///
/// Handlers that mutate scheduler state extract `WritableState` instead of
/// `State<ServerState>` so read-only enforcement cannot be forgotten on a new route.
pub(super) struct WritableState(pub(super) ServerState);

impl std::ops::Deref for WritableState {
    type Target = ServerState;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl FromRequestParts<ServerState> for WritableState {
    type Rejection = Response;

    async fn from_request_parts(
        _parts: &mut Parts,
        state: &ServerState,
    ) -> Result<Self, Self::Rejection> {
        if let Some(rejection) = reject_if_read_only(state).await {
            return Err(rejection);
        }
        Ok(Self(state.clone()))
    }
}

async fn reject_if_read_only(server_state: &ServerState) -> Option<Response> {
    let state = server_state.scheduler.read().await;
    if state.can_mutate() {
        return None;
    }

    let backup_path = state.state_backup_path().map(|p| p.display().to_string());
    let journal_path = state.journal_path().display().to_string();

    Some(
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": "gflowd is in read-only mode (no persistence available)",
                "detail": state.state_load_error(),
                "state_backup": backup_path,
                "journal": journal_path,
                "journal_error": state.journal_error(),
                "hint": "Fix/upgrade the version that can migrate your state.json, or restore from the backup file. If the journal path is unwritable, fix permissions."
            })),
        )
            .into_response(),
    )
}
