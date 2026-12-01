// `ApiError` is the intended error type at this HTTP boundary.
#![allow(clippy::disallowed_types)]

//! `/api/quota-resume/*`: the user's switch and plans, asking for or calling
//! off a conversation's resume, and resuming it now.

use std::sync::Arc;

use aionui_api_types::ApiResponse;
use aionui_auth::CurrentUser;
use aionui_common::{ApiError, now_ms};
use axum::extract::rejection::JsonRejection;
use axum::extract::{Json, Path, State};
use axum::routing::{get, post, put};
use axum::{Extension, Router};
use serde::Deserialize;

use super::book::MAX_AHEAD_MS;
use super::{QuotaResume, QuotaResumeView, ResumeRefused};

type ViewResponse = Result<Json<ApiResponse<QuotaResumeView>>, ApiError>;

pub(crate) fn quota_resume_routes(resume: Arc<QuotaResume>) -> Router {
    Router::new()
        .route("/api/quota-resume", get(view))
        .route("/api/quota-resume/auto", put(set_auto))
        .route("/api/quota-resume/conversations/{id}", put(schedule).delete(cancel))
        .route("/api/quota-resume/conversations/{id}/now", post(resume_now))
        .with_state(resume)
}

#[derive(Deserialize)]
struct AutoRequest {
    auto: bool,
}

#[derive(Deserialize)]
struct ScheduleRequest {
    resets_at_ms: i64,
}

fn body<T>(payload: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    payload
        .map(|Json(value)| value)
        .map_err(|rejection| ApiError::BadRequest(rejection.body_text()))
}

async fn owned(resume: &QuotaResume, user: &CurrentUser, id: &str) -> Result<(), ApiError> {
    if resume.owns(&user.id, id).await {
        Ok(())
    } else {
        Err(ApiError::NotFound(format!("Conversation not found: {id}")))
    }
}

/// `GET /api/quota-resume`
async fn view(State(resume): State<Arc<QuotaResume>>, Extension(user): Extension<CurrentUser>) -> ViewResponse {
    Ok(Json(ApiResponse::ok(resume.view(&user.id).await)))
}

/// `PUT /api/quota-resume/auto` — the switch. Plans already made stay.
async fn set_auto(
    State(resume): State<Arc<QuotaResume>>,
    Extension(user): Extension<CurrentUser>,
    payload: Result<Json<AutoRequest>, JsonRejection>,
) -> ViewResponse {
    let auto = body(payload)?.auto;
    let (view, ()) = resume
        .update(&user.id, |shelf| (std::mem::replace(&mut shelf.auto, auto) != auto, ()))
        .await;
    Ok(Json(ApiResponse::ok(view)))
}

/// `PUT /api/quota-resume/conversations/{id}` — resume it after its reset.
async fn schedule(
    State(resume): State<Arc<QuotaResume>>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    payload: Result<Json<ScheduleRequest>, JsonRejection>,
) -> ViewResponse {
    let resets_at_ms = body(payload)?.resets_at_ms;
    owned(&resume, &user, &id).await?;
    let now = now_ms();
    let (view, plan) = resume
        .update(&user.id, |shelf| {
            let plan = shelf.schedule(&id, resets_at_ms, now);
            (plan.is_some(), plan)
        })
        .await;
    match plan {
        Some(_) => Ok(Json(ApiResponse::ok(view))),
        None => Err(ApiError::BadRequest(format!(
            "The reset is more than {} hours away",
            MAX_AHEAD_MS / 3_600_000
        ))),
    }
}

/// `DELETE /api/quota-resume/conversations/{id}`
async fn cancel(
    State(resume): State<Arc<QuotaResume>>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> ViewResponse {
    let (view, ()) = resume.update(&user.id, |shelf| (shelf.cancel(&id), ())).await;
    Ok(Json(ApiResponse::ok(view)))
}

/// `POST /api/quota-resume/conversations/{id}/now` — send "继续" now, in place
/// of any plan.
async fn resume_now(
    State(resume): State<Arc<QuotaResume>>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> ViewResponse {
    owned(&resume, &user, &id).await?;
    let busy = || ApiError::Conflict("The conversation is answering already".into());
    if resume.busy(&id) {
        return Err(busy());
    }
    // Called off first: the turn "继续" starts may end on the limit again,
    // and the plan that leaves must stay.
    let (view, ()) = resume.update(&user.id, |shelf| (shelf.cancel(&id), ())).await;
    match resume.resume(&user.id, &id).await {
        Ok(()) => Ok(Json(ApiResponse::ok(view))),
        Err(ResumeRefused::Busy) => Err(busy()),
        Err(ResumeRefused::Send(error)) => Err(ApiError::from(error)),
    }
}
