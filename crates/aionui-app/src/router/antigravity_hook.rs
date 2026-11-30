//! Callback endpoint for the Antigravity permission hook.
//!
//! agy cannot prompt for tool permission in headless mode, so AionUi registers
//! its own binary as agy's `PreToolUse` hook. That hook process posts here and
//! blocks; we raise the user's permission card and answer once they choose.
//!
//! This route is deliberately NOT behind `auth_middleware`: the hook is a local
//! process with no user session. It authenticates with a per-conversation token
//! instead, checked here. Every failure answers `deny` — an unapproved tool must
//! never run because the bridge was unhealthy.

use std::sync::Arc;

use aionui_ai_agent::agent_task::AgentInstance;
use aionui_ai_agent::antigravity_hook::HookTokenRegistry;
use aionui_ai_agent::task_manager::IWorkerTaskManager;
use aionui_api_types::{AntigravityHookConfig, AntigravityHookInput, AntigravityHookOutput};
use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::routing::post;

#[derive(Clone)]
pub struct AntigravityHookRouterState {
    pub task_manager: Arc<dyn IWorkerTaskManager>,
    pub tokens: Arc<HookTokenRegistry>,
}

pub fn antigravity_hook_routes(state: AntigravityHookRouterState) -> Router {
    Router::new()
        .route("/internal/antigravity-hook/{conversation_id}", post(handle_hook))
        .route("/internal/antigravity-hook/{conversation_id}/stop", post(handle_stop))
        .with_state(state)
}

async fn handle_hook(
    State(state): State<AntigravityHookRouterState>,
    Path(conversation_id): Path<String>,
    headers: HeaderMap,
    Json(input): Json<AntigravityHookInput>,
) -> Json<AntigravityHookOutput> {
    let presented = headers
        .get(AntigravityHookConfig::TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !state.tokens.verify(&conversation_id, presented) {
        // Do not echo the tool or conversation: an unauthenticated caller
        // should learn nothing about the session.
        tracing::warn!("antigravity hook: rejected a callback with an invalid token");
        return Json(AntigravityHookOutput::deny(
            "aionui rejected an unauthenticated hook callback",
        ));
    }

    // Expanded so an MCP call names its real target instead of the generic
    // `call_mcp_tool` wrapper agy routes them all through.
    let tool_name = match input.tool_call.display_name() {
        n if n.is_empty() => "unknown tool".to_owned(),
        n => n,
    };

    let Some(AgentInstance::Session(task)) = state.task_manager.get_task(&conversation_id) else {
        // The conversation was closed or rebuilt while agy was mid-tool.
        tracing::warn!(
            conversation_id = %conversation_id,
            tool = %tool_name,
            "antigravity hook: no live session to ask; denying"
        );
        return Json(AntigravityHookOutput::deny(
            "aionui has no live session for this conversation",
        ));
    };

    // Blocks until the user answers, the turn ends, or the session is torn
    // down; every one of those paths resolves the request rather than leaving
    // the hook (and agy's tool call) hanging.
    let outcome = task
        .request_external_permission(tool_name.clone(), input.tool_call.args.clone())
        .await;

    tracing::info!(
        conversation_id = %conversation_id,
        tool = %tool_name,
        approved = outcome.is_approved(),
        outcome = outcome.as_str(),
        "antigravity hook: permission answered"
    );

    Json(hook_output_for_outcome(outcome))
}

/// agy's `Stop` hook: its root agent is about to end the turn.
///
/// Answers `{"decision":"continue","reason":…}` to keep it going, anything
/// else to let it stop. Unlike a tool approval, every failure here lets the
/// stop through: holding a turn open is never the safe default.
async fn handle_stop(
    State(state): State<AntigravityHookRouterState>,
    Path(conversation_id): Path<String>,
    headers: HeaderMap,
    Json(input): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let let_stop = || Json(serde_json::json!({ "decision": "stop" }));
    let presented = headers
        .get(AntigravityHookConfig::TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !state.tokens.verify(&conversation_id, presented) {
        tracing::warn!("antigravity stop hook: rejected a callback with an invalid token");
        return let_stop();
    }
    let Some(AgentInstance::Session(task)) = state.task_manager.get_task(&conversation_id) else {
        return let_stop();
    };
    let stop = agent_stop_from(&input);
    let reason = task.on_agent_stop(stop.clone()).await;
    tracing::info!(
        conversation_id = %conversation_id,
        termination_reason = %stop.termination_reason,
        fully_idle = stop.fully_idle,
        continuation_active = stop.continuation_active,
        keep_going = reason.is_some(),
        "antigravity stop hook answered"
    );
    match reason {
        Some(reason) => Json(serde_json::json!({ "decision": "continue", "reason": reason })),
        None => let_stop(),
    }
}

/// Read agy's `Stop` payload. A field it did not send counts as "nothing is
/// running and no hook has kept the turn going", which lets the stop through.
fn agent_stop_from(input: &serde_json::Value) -> aionui_session::AgentStop {
    aionui_session::AgentStop {
        termination_reason: input
            .get("terminationReason")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned(),
        fully_idle: input.get("fullyIdle").and_then(|v| v.as_bool()).unwrap_or(true),
        continuation_active: input
            .get("continuationActive")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    }
}

fn hook_output_for_outcome(outcome: aionui_session::ExternalPermissionOutcome) -> AntigravityHookOutput {
    match outcome {
        aionui_session::ExternalPermissionOutcome::Approved => AntigravityHookOutput::allow("approved in AionUi"),
        aionui_session::ExternalPermissionOutcome::Denied => AntigravityHookOutput::deny("rejected by user in AionUi"),
        aionui_session::ExternalPermissionOutcome::TimedOut => {
            AntigravityHookOutput::deny("approval timed out after 20s in AionUi (no user response)")
        }
        aionui_session::ExternalPermissionOutcome::SessionClosed => {
            AntigravityHookOutput::deny("approval cancelled in AionUi (turn ended or session closed)")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aionui_ai_agent::WorkerTaskManagerImpl;
    use aionui_ai_agent::task_manager::AgentFactory;
    use aionui_api_types::{AntigravityHookDecision, AntigravityHookToolCall};
    use futures_util::FutureExt;

    fn state() -> (AntigravityHookRouterState, Arc<HookTokenRegistry>) {
        // A factory that is never invoked: these tests never build a task, they
        // exercise the paths where no live session exists.
        let factory: AgentFactory = Arc::new(|_| async { unreachable!("no task is built in these tests") }.boxed());
        let tokens = Arc::new(HookTokenRegistry::new());
        (
            AntigravityHookRouterState {
                task_manager: Arc::new(WorkerTaskManagerImpl::new(factory)),
                tokens: Arc::clone(&tokens),
            },
            tokens,
        )
    }

    fn request(tool: &str) -> AntigravityHookInput {
        AntigravityHookInput {
            conversation_id: "conv-1".into(),
            tool_call: AntigravityHookToolCall {
                name: tool.into(),
                args: serde_json::json!({"CommandLine": "rm -rf /"}),
            },
            ..Default::default()
        }
    }

    fn headers_with(token: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(t) = token {
            h.insert(AntigravityHookConfig::TOKEN_HEADER, t.parse().unwrap());
        }
        h
    }

    #[test]
    fn a_stop_payload_missing_fields_lets_the_agent_stop() {
        let stop = agent_stop_from(&serde_json::json!({
            "hookEventName": "Stop",
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": false,
            "continuationActive": false,
        }));
        assert_eq!(stop.termination_reason, "NO_TOOL_CALL");
        assert!(!stop.fully_idle);
        let bare = agent_stop_from(&serde_json::json!({}));
        assert!(bare.fully_idle && !bare.continuation_active);
    }

    #[tokio::test]
    async fn a_stop_with_a_bad_token_or_no_session_is_let_through() {
        let (st, tokens) = state();
        let body = serde_json::json!({"terminationReason": "NO_TOOL_CALL", "fullyIdle": false});
        let Json(out) = handle_stop(
            State(st.clone()),
            Path("conv-1".into()),
            headers_with(Some("wrong")),
            Json(body.clone()),
        )
        .await;
        assert_eq!(out["decision"], "stop");
        let token = tokens.issue("conv-1");
        let Json(out) = handle_stop(State(st), Path("conv-1".into()), headers_with(Some(&token)), Json(body)).await;
        assert_eq!(out["decision"], "stop");
    }

    #[tokio::test]
    async fn a_missing_token_is_denied() {
        // Without this check any local process could approve tool execution on
        // the user's behalf — the endpoint has no user session to fall back on.
        let (st, _) = state();
        let Json(out) = handle_hook(
            State(st),
            Path("conv-1".to_owned()),
            headers_with(None),
            Json(request("run_command")),
        )
        .await;
        assert_eq!(out.decision, AntigravityHookDecision::Deny);
    }

    #[tokio::test]
    async fn a_wrong_token_is_denied() {
        let (st, tokens) = state();
        tokens.issue("conv-1");
        let Json(out) = handle_hook(
            State(st),
            Path("conv-1".to_owned()),
            headers_with(Some("not-the-token")),
            Json(request("run_command")),
        )
        .await;
        assert_eq!(out.decision, AntigravityHookDecision::Deny);
    }

    #[tokio::test]
    async fn a_valid_token_without_a_live_session_is_denied() {
        // The conversation was closed or rebuilt while agy was mid-tool: there
        // is nobody to ask, so the tool must not run.
        let (st, tokens) = state();
        let token = tokens.issue("conv-1");
        let Json(out) = handle_hook(
            State(st),
            Path("conv-1".to_owned()),
            headers_with(Some(&token)),
            Json(request("run_command")),
        )
        .await;
        assert_eq!(out.decision, AntigravityHookDecision::Deny);
    }

    #[tokio::test]
    async fn a_token_for_another_conversation_is_denied() {
        let (st, tokens) = state();
        let other = tokens.issue("conv-2");
        let Json(out) = handle_hook(
            State(st),
            Path("conv-1".to_owned()),
            headers_with(Some(&other)),
            Json(request("run_command")),
        )
        .await;
        assert_eq!(out.decision, AntigravityHookDecision::Deny);
    }

    #[test]
    fn hook_output_distinguishes_rejection_timeout_and_session_close() {
        use aionui_session::ExternalPermissionOutcome;

        let approved = hook_output_for_outcome(ExternalPermissionOutcome::Approved);
        assert_eq!(approved.decision, AntigravityHookDecision::Allow);
        assert_eq!(approved.reason.as_deref(), Some("approved in AionUi"));

        let denied = hook_output_for_outcome(ExternalPermissionOutcome::Denied);
        assert_eq!(denied.decision, AntigravityHookDecision::Deny);
        assert!(
            denied
                .reason
                .as_deref()
                .unwrap_or_default()
                .contains("rejected by user")
        );

        let timed_out = hook_output_for_outcome(ExternalPermissionOutcome::TimedOut);
        assert_eq!(timed_out.decision, AntigravityHookDecision::Deny);
        assert!(timed_out.reason.as_deref().unwrap_or_default().contains("timed out"));

        let closed = hook_output_for_outcome(ExternalPermissionOutcome::SessionClosed);
        assert_eq!(closed.decision, AntigravityHookDecision::Deny);
        assert!(closed.reason.as_deref().unwrap_or_default().contains("cancelled"));
    }
}
