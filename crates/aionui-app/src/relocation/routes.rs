// `ApiError` is the intended error type at this HTTP boundary.
#![allow(clippy::disallowed_types)]

//! `/api/workspace-relocation/*`: the folders the app has work in, the plan
//! for moving one of them, and carrying that plan out.
//!
//! Carrying it out holds every conversation it moves at the restart gate, so
//! no turn starts on the old folder; stops their runtimes, which start again
//! in the new folder on the next turn; writes every record in one
//! transaction; then copies Claude Code's sessions under the new folder.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use aionui_ai_agent::IWorkerTaskManager;
use aionui_api_types::ApiResponse;
use aionui_auth::CurrentUser;
use aionui_common::{AgentKillReason, ApiError};
use aionui_conversation::runtime_state::ConversationRuntimeStateService;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Json, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Extension, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::SqlitePool;

use super::claude::{Carried, Carry, carry_sessions, config_dirs};
use super::paths::normalize;
use super::plan::{Plan, plan_move};
use super::sites::{SitesResponse, list_sites};
use super::snapshot::{DiskProbe, Snapshot};
use super::store::{ApplyError, Written, apply_plan, load_snapshot};

#[derive(Clone)]
pub(crate) struct RelocationState {
    pub pool: SqlitePool,
    pub home: PathBuf,
    /// The app's own data folders; nothing inside them is offered for a move.
    pub managed: Vec<PathBuf>,
    pub runtime_state: Arc<ConversationRuntimeStateService>,
    pub task_manager: Arc<dyn IWorkerTaskManager>,
}

impl RelocationState {
    /// Whether a conversation is answering, stopping, or waiting on the user.
    fn busy(&self, conversation_id: &str) -> bool {
        self.runtime_state.is_claimed(conversation_id)
            || self.runtime_state.is_cancelling(conversation_id)
            || self
                .task_manager
                .get_task(conversation_id)
                .is_some_and(|agent| !agent.get_confirmations().is_empty() || agent.live_background_tasks() > 0)
    }

    async fn snapshot(&self, user_id: &str) -> Result<Snapshot, ApiError> {
        load_snapshot(&self.pool, user_id, &self.managed)
            .await
            .map_err(|error| ApiError::Internal(format!("reading the folders in use: {error}")))
    }

    async fn plan(&self, user_id: &str, from: &Path, to: &Path) -> Result<Plan, ApiError> {
        let snapshot = self.snapshot(user_id).await?;
        let (state, home, from, to) = (self.clone(), self.home.clone(), from.to_path_buf(), to.to_path_buf());
        tokio::task::spawn_blocking(move || {
            let probe = DiskProbe::new(&home);
            plan_move(&snapshot, &probe, &from, &to, &|id| state.busy(id))
        })
        .await
        .map_err(|_| ApiError::Internal("planning the move stopped".into()))
    }
}

pub(crate) fn relocation_routes(state: RelocationState) -> Router {
    Router::new()
        .route("/api/workspace-relocation/sites", get(sites))
        .route("/api/workspace-relocation/plan", post(plan))
        .route("/api/workspace-relocation/apply", post(apply))
        .with_state(state)
}

#[derive(Deserialize)]
struct PlanRequest {
    from: String,
    to: String,
}

#[derive(Deserialize)]
struct ApplyRequest {
    from: String,
    to: String,
    /// The plan's fingerprint as the user saw it.
    fingerprint: String,
}

#[derive(Serialize)]
struct ApplyResponse {
    from: String,
    to: String,
    written: Written,
    runtimes_stopped: usize,
    claude: Carried,
}

fn paths(from: &str, to: &str) -> Result<(PathBuf, PathBuf), ApiError> {
    match (normalize(from), normalize(to)) {
        (Some(from), Some(to)) => Ok((from, to)),
        _ => Err(ApiError::coded(
            StatusCode::BAD_REQUEST,
            "relocation_invalid_path",
            "Both folders must be absolute paths",
            None,
        )),
    }
}

fn body<T>(payload: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    payload
        .map(|Json(value)| value)
        .map_err(|rejection| ApiError::BadRequest(rejection.body_text()))
}

/// `GET /api/workspace-relocation/sites`
async fn sites(
    State(state): State<RelocationState>,
    Extension(user): Extension<CurrentUser>,
) -> Result<Json<ApiResponse<SitesResponse>>, ApiError> {
    let snapshot = state.snapshot(&user.id).await?;
    let home = state.home.clone();
    let sites = tokio::task::spawn_blocking(move || {
        let probe = DiskProbe::new(&home);
        SitesResponse {
            home: home.to_string_lossy().into_owned(),
            sites: list_sites(&snapshot, &probe, &home),
        }
    })
    .await
    .map_err(|_| ApiError::Internal("listing the folders stopped".into()))?;
    Ok(Json(ApiResponse::ok(sites)))
}

/// `POST /api/workspace-relocation/plan` — what moving `from` to `to` would do.
async fn plan(
    State(state): State<RelocationState>,
    Extension(user): Extension<CurrentUser>,
    payload: Result<Json<PlanRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<Plan>>, ApiError> {
    let request = body(payload)?;
    let (from, to) = paths(&request.from, &request.to)?;
    Ok(Json(ApiResponse::ok(state.plan(&user.id, &from, &to).await?)))
}

/// `POST /api/workspace-relocation/apply` — carry out the plan the user saw.
/// The work runs to the end even if the caller goes away.
async fn apply(
    State(state): State<RelocationState>,
    Extension(user): Extension<CurrentUser>,
    payload: Result<Json<ApplyRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<ApplyResponse>>, ApiError> {
    let request = body(payload)?;
    let (from, to) = paths(&request.from, &request.to)?;
    let response = tokio::spawn(async move { carry_out(&state, &user.id, &from, &to, &request.fingerprint).await })
        .await
        .map_err(|_| ApiError::Internal("the move stopped".into()))??;
    Ok(Json(ApiResponse::ok(response)))
}

async fn carry_out(
    state: &RelocationState,
    user_id: &str,
    from: &Path,
    to: &Path,
    fingerprint: &str,
) -> Result<ApplyResponse, ApiError> {
    let plan = state.plan(user_id, from, to).await?;
    check(&plan, fingerprint)?;

    let gate = Gate::hold(state.runtime_state.clone(), &plan.conversation_ids())?;
    // A turn may have started between planning and the gate closing.
    if let Some(busy) = gate.ids.iter().find(|id| state.busy(id)) {
        return Err(busy_error(busy));
    }
    let mut runtimes_stopped = 0;
    for id in &gate.ids {
        if state.task_manager.get_task(id).is_some() {
            state
                .task_manager
                .kill_and_wait(id, Some(AgentKillReason::RuntimeRestart))
                .await;
            runtimes_stopped += 1;
        }
    }

    let written = apply_plan(&state.pool, user_id, &plan)
        .await
        .map_err(|error| match error {
            ApplyError::Stale { kind, id } => ApiError::coded(
                StatusCode::CONFLICT,
                "relocation_plan_changed",
                format!("A {kind} changed after the move was planned"),
                json!({ "kind": kind, "id": id }),
            ),
            ApplyError::Db(error) => ApiError::Internal(format!("writing the move: {error}")),
        })?;
    drop(gate);
    tracing::info!(
        from = %plan.from,
        to = %plan.to,
        conversations = written.conversations,
        teams = written.teams,
        cron_jobs = written.cron_jobs,
        "workspace relocated"
    );

    let sessions: Vec<Carry> = plan
        .conversations
        .iter()
        .filter(|c| c.claude)
        .filter_map(|c| {
            Some(Carry {
                session_id: c.session_id.clone()?,
                from: PathBuf::from(&c.from),
                to: PathBuf::from(&c.to),
            })
        })
        .collect();
    let home = state.home.clone();
    let claude = tokio::task::spawn_blocking(move || carry_sessions(&config_dirs(&home), &sessions))
        .await
        .unwrap_or_default();

    Ok(ApplyResponse {
        from: plan.from,
        to: plan.to,
        written,
        runtimes_stopped,
        claude,
    })
}

/// The plan as it stands now must be the one the user saw, and go ahead.
fn check(plan: &Plan, fingerprint: &str) -> Result<(), ApiError> {
    if plan.fingerprint != fingerprint {
        return Err(ApiError::coded(
            StatusCode::CONFLICT,
            "relocation_plan_changed",
            "The folders changed after the move was planned",
            json!({ "fingerprint": plan.fingerprint }),
        ));
    }
    if !plan.blockers.is_empty() {
        return Err(ApiError::coded(
            StatusCode::CONFLICT,
            "relocation_blocked",
            "The move cannot go ahead",
            json!({ "blockers": plan.blockers }),
        ));
    }
    Ok(())
}

fn busy_error(conversation_id: &str) -> ApiError {
    ApiError::coded(
        StatusCode::CONFLICT,
        "relocation_busy",
        "A conversation in this folder is answering or waiting on you",
        json!({ "conversation_id": conversation_id }),
    )
}

/// The restart gate held on every moved conversation, released when dropped.
struct Gate {
    state: Arc<ConversationRuntimeStateService>,
    ids: Vec<String>,
}

impl Gate {
    fn hold(state: Arc<ConversationRuntimeStateService>, ids: &[String]) -> Result<Self, ApiError> {
        let mut gate = Self {
            state,
            ids: Vec::with_capacity(ids.len()),
        };
        for id in ids {
            if gate.state.begin_restart(id).is_err() {
                return Err(busy_error(id));
            }
            gate.ids.push(id.clone());
        }
        Ok(gate)
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        for id in &self.ids {
            self.state.clear_restarting(id);
        }
    }
}

#[cfg(test)]
#[path = "routes_test.rs"]
mod tests;
