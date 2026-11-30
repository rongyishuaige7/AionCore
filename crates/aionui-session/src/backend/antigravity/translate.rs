//! agy wire events -> backend-neutral `SessionEvent`. Pure: no IO, no spawning.
//!
//! Demux key: agy's `step_index` is monotonic within a conversation and keeps
//! counting across a `--conversation` resume, so `step-<index>` is a stable
//! id for pairing a tool's ACTIVE and DONE frames.

use std::collections::BTreeMap;

use super::wire::{AgyEvent, AgyState, AgyStepType, AgyStepUpdate, AgySubagent, AgyUsage};
use super::{CODE_DISCONNECTED_AFTER_REPLY, CODE_STEPS_FAILED, CODE_TURN_TIME_LIMIT};
use crate::event::{
    CancelReason, LocalizedText, NoticeLevel, SessionEvent, ToolResultContent, TurnOutcome, UsageBreakdown,
};

/// Rewrite agy's terminal error into something the user can act on.
///
/// agy reports a signed-out run as `authentication failed or timed out`, which
/// tells the user nothing about what to do. The same words also come back when
/// the sign-in check with Google merely timed out, which a proxy does now and
/// then: runs half an hour either side of such a failure went through with
/// nobody signing in again. So the message names both and does not send the
/// user off to sign in when that is usually not it. Everything else is passed
/// through unchanged rather than guessed at.
pub(crate) fn explain_turn_error(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("timed out") && lower.contains("authentication") {
        return format!(
            "Antigravity could not confirm its Google sign-in: the check timed out, usually on the network or proxy, \
             or it is signed out. If it keeps failing, run `agy` in a terminal to check the sign-in. (agy: {raw})"
        );
    }
    if lower.contains("authentication") || lower.contains("not logged in") || lower.contains("sign in") {
        return format!(
            "Antigravity is not signed in. Run `agy` in a terminal to log in with your Google account, then try again. (agy: {raw})"
        );
    }
    raw.to_owned()
}

/// The limit agy names when its `--print-timeout` ended the turn, shortened
/// (`1h0m0s` -> `1h`), or `None` for any other error.
///
/// agy words it three ways (agy 1.5.16): "print timeout after 1h0m0s with the
/// turn still in progress; the response is partial", "… while the agent was
/// waiting on N background task(s); the response may be incomplete", and
/// either one followed by "; terminated <conversation>/task-<n> (<command>,
/// running <time>)" for the background command it stopped. None of it is the
/// model provider timing out, which is what a bare "timeout" reads as.
fn print_timeout_limit(raw: &str) -> Option<String> {
    let (_, rest) = raw.split_once("print timeout after ")?;
    let limit = rest.split(|c: char| c.is_whitespace() || c == ';').next()?;
    let mut short = limit;
    for zero in ["0s", "0m"] {
        if short.len() > zero.len() && short.ends_with(zero) {
            let trimmed = &short[..short.len() - zero.len()];
            if trimmed.ends_with(|c: char| c.is_ascii_alphabetic()) {
                short = trimmed;
            }
        }
    }
    (!short.is_empty()).then(|| short.to_owned())
}

/// Whether agy's terminal error is its connection to the model service
/// dropping, as opposed to the service refusing or failing the request.
///
/// Observed: `API error (attempt 1): request failed: Post
/// "https://daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse": EOF`.
fn is_connection_drop(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| word == "eof")
        || [
            "connection reset",
            "broken pipe",
            "connection closed",
            "stream closed",
            "stream reset",
        ]
        .iter()
        .any(|phrase| lower.contains(phrase))
}

/// Folds the agy stream into `SessionEvent`s, carrying the small amount of
/// cross-frame state the translation needs.
#[derive(Debug, Default)]
pub(crate) struct Translator {
    /// The agy conversation id to resume with. Only ever set from a NON-EMPTY
    /// id: a failed run (e.g. logged out) reports `conversation_id: ""`, and
    /// storing that would launch the next turn with an empty `--conversation`.
    backend_session_id: Option<String>,
    /// Model agy echoed in `init`.
    current_model: Option<String>,
    /// `init` arrived without a `model` key, which is how agy reports that it
    /// rejected `--model` and fell back to its default. There is no error on
    /// stderr, so this flag is the only signal.
    model_fallback: bool,
    /// How many steps agy failed during THIS turn.
    ///
    /// agy reports a turn as `SUCCESS` even when every tool in it was refused,
    /// and its closing message claims the work is done. Counting these is the
    /// only way to notice, because the terminal frame carries no trace of them.
    failed_steps: u32,
    /// Per-call counters keyed by step, not result's session-cumulative counters.
    /// Verified: agy 1.3.5 captures summarized in ARCHITECTURE.md.
    step_usage: BTreeMap<u64, AgyUsage>,
    /// The step whose reply text is streaming, so a DONE frame without text of
    /// its own still counts as a finished reply.
    reply_step: Option<u64>,
    /// THIS turn's reply finished (an `agent_response` step reached DONE with
    /// text) and no tool or subagent step started after it.
    ///
    /// agy can end such a turn as `ERROR` when its connection to the model
    /// service drops afterwards (`… streamGenerateContent …: EOF`). Logs from
    /// 2026-11-18..20 show 20 agy turns failed this way, every one with its
    /// reply already persisted: the user saw an error card, and a Retry that
    /// would run the whole prompt again, for an answer they already had.
    reply_complete: bool,
}

impl Translator {
    pub(crate) fn backend_session_id(&self) -> Option<&str> {
        self.backend_session_id.as_deref()
    }

    pub(crate) fn current_model(&self) -> Option<&str> {
        self.current_model.as_deref()
    }

    pub(crate) fn model_fallback_detected(&self) -> bool {
        self.model_fallback
    }

    pub(crate) fn translate(&mut self, ev: AgyEvent) -> Vec<SessionEvent> {
        match ev {
            AgyEvent::Init(init) => {
                self.step_usage.clear();
                self.reply_step = None;
                self.reply_complete = false;
                if !init.conversation_id.is_empty() {
                    self.backend_session_id = Some(init.conversation_id.clone());
                }
                self.model_fallback = init.model.is_none();
                self.current_model = init.model;
                vec![SessionEvent::BackendBound {
                    backend_session_id: self.backend_session_id.clone(),
                }]
            }
            AgyEvent::StepUpdate(su) => self.translate_step(su),
            AgyEvent::Result(r) => {
                if !r.conversation_id.is_empty() {
                    self.backend_session_id = Some(r.conversation_id);
                }
                let status = r.status.to_ascii_uppercase();
                let reply_complete = std::mem::take(&mut self.reply_complete);
                self.reply_step = None;
                // A dropped connection after a finished reply is not a failed
                // turn: the answer is delivered, and nothing is left to retry.
                let dropped_after_reply = reply_complete
                    && status != "SUCCESS"
                    && status != "INTERRUPTED"
                    && r.error.as_deref().is_some_and(is_connection_drop);
                // agy's own turn limit, not a failure of the model: what it did
                // until then is delivered, and replaying the turn would only
                // run into the same limit an hour later.
                let time_limit = (status != "SUCCESS" && status != "INTERRUPTED")
                    .then(|| r.error.as_deref().and_then(print_timeout_limit))
                    .flatten();
                let is_error = status != "SUCCESS" && !dropped_after_reply && time_limit.is_none();
                let outcome = match status.as_str() {
                    "SUCCESS" => TurnOutcome::EndTurn,
                    _ if dropped_after_reply || time_limit.is_some() => TurnOutcome::EndTurn,
                    "INTERRUPTED" => TurnOutcome::Cancelled {
                        reason: CancelReason::UserCancel,
                    },
                    _ => TurnOutcome::Failed,
                };
                let dropped_detail = if dropped_after_reply { r.error.clone() } else { None };
                let time_limit_detail = time_limit.as_ref().and(r.error.clone());
                // On failure agy puts the reason in `error`, not `response`.
                let result_text = if is_error {
                    explain_turn_error(&r.error.unwrap_or(r.response))
                } else {
                    r.response
                };
                let mut out = Vec::with_capacity(4);
                // A resumed result includes PREVIOUS turns. Only the completed
                // steps in this turn can supply current occupancy or new spend.
                if let Some(usage) = self.take_turn_usage() {
                    out.push(usage);
                }
                // Before the terminal, for the same reason as the notice below.
                // Info: the reply is complete and there is nothing to act on;
                // the note only keeps agy's error from vanishing silently.
                if let Some(detail) = dropped_detail {
                    out.push(SessionEvent::Notice {
                        level: NoticeLevel::Info,
                        message: format!(
                            "agy lost its connection to the model service after the reply was complete ({detail}). \
                             The reply is complete; the turn is not counted as failed."
                        ),
                        localized: Some(LocalizedText::new(CODE_DISCONNECTED_AFTER_REPLY).with("detail", detail)),
                        supersedes_key: None,
                    });
                }
                if let (Some(limit), Some(detail)) = (time_limit, time_limit_detail) {
                    out.push(SessionEvent::Notice {
                        level: NoticeLevel::Warning,
                        message: format!(
                            "agy ended this turn at its {limit} limit and stopped any background command still \
                             running. What it did until then is shown above. (agy: {detail})"
                        ),
                        localized: Some(
                            LocalizedText::new(CODE_TURN_TIME_LIMIT)
                                .with("limit", limit)
                                .with("detail", detail),
                        ),
                        supersedes_key: None,
                    });
                }
                // BEFORE the terminal, and it MUST stay there. `StreamRelay`
                // breaks out of its receive loop the moment it sees the turn's
                // terminal frame (stream_relay.rs, `break RelayOutcome`), so
                // anything emitted after it is never persisted and never
                // rendered. Moving this below `TurnResult` to give the
                // correction the last word silently deleted it: verified live in
                // conversation 0803-4, where the log shows four denied
                // permissions, `event=Notice` at 05:58:29.558 — and no tips row
                // in the database at all.
                //
                // The cost is that it renders above the claim it corrects. That
                // is worse than ideal and better than absent.
                //
                // It states what the STREAM shows — N steps failed — and never
                // what the agent said. Whether the reply claims success is not
                // knowable from these frames: the same refusal that produced
                // "已成功创建 …" once produced an honest apology the next turn,
                // and a notice opening "The agent reported success, but …" then
                // accused it of a lie it had not told.
                //
                // agy's own text is still delivered unchanged — it can carry
                // real reasoning, and rewriting the agent's words would be its
                // own kind of lie. This only refuses to let "success" stand
                // unqualified.
                let failed = std::mem::take(&mut self.failed_steps);
                if !is_error && failed > 0 {
                    out.push(SessionEvent::Notice {
                        // Info, not Warning. The common trigger is a refusal the
                        // user made on purpose and already understands, so an
                        // alarm-styled card on every such turn is noise that
                        // trains them to dismiss it — and this notice is only
                        // worth anything if it is still read on the turn where
                        // agy fabricates a result.
                        level: NoticeLevel::Info,
                        message: format!(
                            "{failed} step{} failed and did NOT take effect. agy ends such turns as successful, \
                             so check the result rather than the reply.",
                            if failed == 1 { "" } else { "s" }
                        ),
                        localized: Some(LocalizedText::new(CODE_STEPS_FAILED).with("count", failed)),
                        supersedes_key: None,
                    });
                }
                out.push(SessionEvent::TurnResult {
                    is_error,
                    api_error_status: None,
                    result_text,
                    // The adapter layer is epoch-agnostic; the ai-agent reader
                    // stamps the live epoch when forwarding.
                    epoch: 0,
                    outcome,
                });
                out
            }
        }
    }

    /// agy routes EVERY MCP tool through the single `call_mcp_tool` tool and
    /// puts the real target in the parameters. Left as-is, a team conversation
    /// renders as a run of identical `call_mcp_tool` steps with no indication
    /// of what the agent actually did.
    fn display_tool_name(name: &str, params: Option<&serde_json::Value>) -> String {
        if name != "call_mcp_tool" {
            return name.to_owned();
        }
        let Some(p) = params else {
            return name.to_owned();
        };
        match (
            p.get("ServerName").and_then(|v| v.as_str()),
            p.get("ToolName").and_then(|v| v.as_str()),
        ) {
            (Some(server), Some(tool)) => format!("{server}/{tool}"),
            (None, Some(tool)) => tool.to_owned(),
            _ => name.to_owned(),
        }
    }

    /// Stable id for the step's tool card.
    ///
    /// NAMESPACED by agy's conversation id, because `messages.id` is unique
    /// across the whole database while `step_index` only counts within one agy
    /// conversation. Bare `step-<n>` collided the moment a second conversation
    /// reached the same index — observed 52 times in one log
    /// ("Duplicate record: Message with id 'step-6' already exists outside the
    /// requested conversation"), which silently dropped the tool card for every
    /// conversation after the first to use that number.
    ///
    /// Falls back to the bare form only before `init` has bound a session id,
    /// where there is nothing to namespace with and no second conversation to
    /// collide against yet.
    fn step_id(&self, step_index: u64) -> String {
        match self.backend_session_id.as_deref() {
            Some(session) => format!("{session}-step-{step_index}"),
            None => format!("step-{step_index}"),
        }
    }

    fn translate_step(&mut self, su: AgyStepUpdate) -> Vec<SessionEvent> {
        let id = self.step_id(su.step_index);
        let mut out = Vec::new();

        match su.step_type {
            AgyStepType::AgentResponse => {
                let has_text = su.text_delta.as_deref().is_some_and(|t| !t.is_empty());
                if let Some(text) = su.text_delta.filter(|t| !t.is_empty()) {
                    out.push(SessionEvent::MessageDelta { item_id: id, text });
                }
                if has_text {
                    self.reply_step = Some(su.step_index);
                }
                // Streaming text means a reply is under way, not finished.
                self.reply_complete = su.state == AgyState::Done && self.reply_step == Some(su.step_index);
                // NOTE: `usage.thinking_tokens` is a COUNT only — agy never
                // emits thinking text. Synthesizing a ThoughtDelta here would
                // render a permanently empty thought card.
            }
            AgyStepType::Tool => {
                if su.state == AgyState::Active {
                    self.reply_complete = false;
                }
                let info = su.tool_info;
                let raw_name = info
                    .as_ref()
                    .map(|i| i.name.clone())
                    .filter(|n| !n.is_empty())
                    .or(su.tool_name)
                    .unwrap_or_default();
                let name = Self::display_tool_name(&raw_name, info.as_ref().and_then(|i| i.parameters.as_ref()));
                match su.state {
                    AgyState::Active => out.push(SessionEvent::ToolCall {
                        tool_use_id: id,
                        name,
                        subagent: Default::default(),
                        input: info.and_then(|i| i.parameters).unwrap_or(serde_json::Value::Null),
                        parent_tool_use_id: None,
                    }),
                    AgyState::Done => {
                        let text = info.and_then(|i| i.output).unwrap_or_default();
                        out.push(SessionEvent::ToolResult {
                            tool_use_id: id,
                            is_error: false,
                            content: if text.is_empty() {
                                Vec::new()
                            } else {
                                vec![ToolResultContent::Text(text)]
                            },
                            parent_tool_use_id: None,
                        });
                    }
                    AgyState::Error => {
                        let msg = info
                            .and_then(|i| i.error)
                            .map(|e| e.message)
                            .unwrap_or_else(|| "tool failed".to_owned());
                        out.push(SessionEvent::ToolResult {
                            tool_use_id: id,
                            is_error: true,
                            content: vec![ToolResultContent::Text(msg)],
                            parent_tool_use_id: None,
                        });
                    }
                    AgyState::Unknown => {}
                }
            }
            // Pure bookkeeping frames: agy echoes the user turn, checkpoints and
            // system notices as steps. They carry no user-visible content.
            // A subagent dispatch is work the user should be able to watch. agy
            // pairs ACTIVE/DONE on one step index, so it maps onto the
            // tool-call shape the frontend already renders — no new surface.
            //
            // The DONE frame carries no result: agy folds the subagent's answer
            // into its own prose. The card therefore settles empty rather than
            // inventing an output it was never given.
            AgyStepType::Subagent => {
                if su.state == AgyState::Active {
                    self.reply_complete = false;
                }
                let agents = su.subagent_info.map(|i| i.subagents).unwrap_or_default();
                match su.state {
                    AgyState::Active => out.push(SessionEvent::ToolCall {
                        tool_use_id: id,
                        name: subagent_display_name(&agents),
                        subagent: Default::default(),
                        input: subagent_input(&agents),
                        parent_tool_use_id: None,
                    }),
                    AgyState::Done | AgyState::Error => out.push(SessionEvent::ToolResult {
                        tool_use_id: id,
                        is_error: su.state == AgyState::Error,
                        content: Vec::new(),
                        parent_tool_use_id: None,
                    }),
                    // A state this build does not know is not evidence the
                    // dispatch started or finished; settling the card on it
                    // would report an outcome agy never sent.
                    AgyState::Unknown => {}
                }
            }
            // Counted, not rendered: the frame carries no message, tool name or
            // cause (only `duration_seconds`), so there is nothing truthful to
            // put on screen per-step. The count is what makes the turn's
            // closing "success" answerable.
            AgyStepType::ErrorMessage => {
                if su.state == AgyState::Done {
                    self.failed_steps = self.failed_steps.saturating_add(1);
                }
            }
            AgyStepType::UserInput | AgyStepType::Checkpoint | AgyStepType::SystemMessage | AgyStepType::Unknown => {}
        }

        if su.state == AgyState::Done
            && let Some(u) = su.usage
        {
            self.step_usage.insert(su.step_index, u);
            if let Some(used) = self.context_tokens() {
                // Live waterline only. Publish the billed breakdown once, at
                // result, so the spend ledger does not count each step twice.
                out.push(SessionEvent::UsageDelta {
                    report_id: None,
                    input_tokens: 0,
                    output_tokens: 0,
                    total_tokens: 0,
                    context_tokens: Some(used),
                    cost_usd: None,
                    breakdown: UsageBreakdown::default(),
                    context_window: None,
                });
            }
        }
        out
    }

    fn context_tokens(&self) -> Option<u64> {
        self.step_usage
            .values()
            .rev()
            .find_map(|u| u.input_tokens.map(|input| input.saturating_add(u.cache_read_tokens)))
    }

    /// Flush completed calls on result or EOF; a cancelled process may omit result.
    pub(crate) fn take_turn_usage(&mut self) -> Option<SessionEvent> {
        if self.step_usage.is_empty() {
            return None;
        }
        let usage = self.turn_usage();
        self.step_usage.clear();
        Some(usage)
    }

    fn turn_usage(&self) -> SessionEvent {
        let mut input_tokens = 0u64;
        let mut output_tokens = 0u64;
        let mut total_tokens = 0u64;
        let mut breakdown = UsageBreakdown::default();
        for usage in self.step_usage.values() {
            input_tokens = input_tokens.saturating_add(usage.input_tokens.unwrap_or(0));
            output_tokens = output_tokens.saturating_add(usage.output_tokens);
            total_tokens = total_tokens
                .saturating_add(usage.input_tokens.unwrap_or(0))
                .saturating_add(usage.output_tokens)
                .saturating_add(usage.cache_read_tokens);
            breakdown.cached_read_tokens = breakdown.cached_read_tokens.saturating_add(usage.cache_read_tokens);
            breakdown.thought_tokens = breakdown.thought_tokens.saturating_add(usage.thinking_tokens);
        }
        SessionEvent::UsageDelta {
            report_id: None,
            input_tokens,
            output_tokens,
            total_tokens,
            context_tokens: self.context_tokens(),
            cost_usd: None,
            breakdown,
            context_window: None,
        }
    }
}

/// Card title for a subagent dispatch.
///
/// `role` is agy's own description of the job ("File Counter") and is what a
/// reader wants; `type_name` ("research") is the template behind it and only
/// stands in when there is no role. A batch is summarised by count instead of
/// concatenated, which would overflow the card.
fn subagent_display_name(agents: &[AgySubagent]) -> String {
    match agents {
        [] => "subagent".to_owned(),
        [one] => {
            let label = [one.role.trim(), one.type_name.trim()]
                .into_iter()
                .find(|v| !v.is_empty())
                .unwrap_or("subagent");
            format!("subagent: {label}")
        }
        many => format!("{} subagents", many.len()),
    }
}

/// What the card shows when expanded. agy's internal handles
/// (`conversation_id`, `log_uri`) are deliberately left out: they point into
/// its private brain directory and mean nothing to the user.
fn subagent_input(agents: &[AgySubagent]) -> serde_json::Value {
    serde_json::Value::Array(
        agents
            .iter()
            .map(|a| {
                serde_json::json!({
                    "type": a.type_name,
                    "role": a.role,
                    "prompt": a.initial_prompt,
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::antigravity::wire::parse_line;

    fn tr(lines: &[&str]) -> (Translator, Vec<SessionEvent>) {
        let mut t = Translator::default();
        let mut out = Vec::new();
        for l in lines {
            if let Some(ev) = parse_line(l) {
                out.extend(t.translate(ev));
            }
        }
        (t, out)
    }

    #[test]
    fn init_binds_backend_session_id() {
        let (t, evs) = tr(&[r#"{"event":"init","conversation_id":"conv-9","init":{"cwd":"/w"}}"#]);
        assert_eq!(t.backend_session_id(), Some("conv-9"));
        assert!(matches!(
            evs.first(),
            Some(SessionEvent::BackendBound {
                backend_session_id: Some(id)
            }) if id == "conv-9"
        ));
    }

    #[test]
    fn init_records_the_model_agy_reported() {
        let (t, _) = tr(&[r#"{"event":"init","conversation_id":"c1","init":{"model":"gemini-3.1-pro-high"}}"#]);
        assert_eq!(t.current_model(), Some("gemini-3.1-pro-high"));
    }

    #[test]
    fn missing_init_model_is_flagged_as_fallback() {
        // agy silently ignores an unusable `--model` and runs its default.
        let (t, _) = tr(&[r#"{"event":"init","conversation_id":"c1","init":{"cwd":"/w"}}"#]);
        assert!(t.model_fallback_detected());
    }

    #[test]
    fn agent_response_delta_becomes_message_delta() {
        let (_, evs) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"agent_response","text_delta":"Hel"}}"#,
        ]);
        match &evs[0] {
            SessionEvent::MessageDelta { item_id, text } => {
                assert_eq!(item_id, "step-2");
                assert_eq!(text, "Hel");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn tool_active_then_done_pairs_by_step_index() {
        let (_, evs) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":3,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"echo hi"}}}}"#,
            r#"{"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","output":"hi\n"}}}"#,
        ]);
        match &evs[0] {
            SessionEvent::ToolCall {
                tool_use_id,
                name,
                input,
                ..
            } => {
                assert_eq!(tool_use_id, "step-3");
                assert_eq!(name, "run_command");
                assert_eq!(input["CommandLine"], "echo hi");
            }
            other => panic!("unexpected {other:?}"),
        }
        match &evs[1] {
            SessionEvent::ToolResult {
                tool_use_id,
                is_error,
                content,
                ..
            } => {
                assert_eq!(tool_use_id, "step-3");
                assert!(!is_error);
                assert!(matches!(content.first(), Some(ToolResultContent::Text(t)) if t == "hi\n"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn mcp_calls_are_displayed_as_server_slash_tool() {
        // Otherwise every team step reads as a bare "call_mcp_tool".
        let (_, evs) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":6,"state":"ACTIVE","step_type":"tool","tool_name":"call_mcp_tool","tool_info":{"name":"call_mcp_tool","parameters":{"ServerName":"aionui-team","ToolName":"aionui_team_ping","Arguments":{}}}}}"#,
        ]);
        match &evs[0] {
            SessionEvent::ToolCall { name, .. } => assert_eq!(name, "aionui-team/aionui_team_ping"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_non_mcp_tool_name_is_left_alone() {
        let (_, evs) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":3,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"echo hi"}}}}"#,
        ]);
        match &evs[0] {
            SessionEvent::ToolCall { name, .. } => assert_eq!(name, "run_command"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_malformed_mcp_call_degrades_to_the_raw_name() {
        // Missing ServerName/ToolName must not panic or produce "/"-junk.
        let (_, evs) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":7,"state":"ACTIVE","step_type":"tool","tool_name":"call_mcp_tool","tool_info":{"name":"call_mcp_tool","parameters":{}}}}"#,
        ]);
        match &evs[0] {
            SessionEvent::ToolCall { name, .. } => assert_eq!(name, "call_mcp_tool"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn tool_error_marks_is_error_and_carries_the_message() {
        let (_, evs) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":4,"state":"ERROR","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","error":{"type":"TOOL_ERROR","message":"denied"}}}}"#,
        ]);
        match evs.last() {
            Some(SessionEvent::ToolResult { is_error, content, .. }) => {
                assert!(is_error);
                assert!(matches!(content.first(), Some(ToolResultContent::Text(t)) if t.contains("denied")));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn thinking_tokens_never_synthesize_a_thought() {
        // agy reports thinking_tokens but emits NO thinking text. Fabricating a
        // ThoughtDelta would render a permanently empty thought card.
        let (_, evs) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":5,"state":"DONE","step_type":"agent_response","usage":{"thinking_tokens":260,"total_tokens":300}}}"#,
        ]);
        assert!(!evs.iter().any(|e| matches!(e, SessionEvent::ThoughtDelta { .. })));
    }

    #[test]
    fn usage_is_forwarded_as_usage_delta() {
        let (_, evs) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":5,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12}}}"#,
            r#"{"event":"result","result":{"status":"SUCCESS","usage":{"input_tokens":1000,"output_tokens":200,"total_tokens":1200}}}"#,
        ]);
        assert!(evs.iter().any(|e| matches!(
            e,
            SessionEvent::UsageDelta {
                total_tokens: 12,
                context_tokens: Some(10),
                ..
            }
        )));
    }

    /// Usage-only excerpts of real agy 1.3.5 resumed turns.
    /// Source: /tmp/aion-context-usage.DZEJKK/{turn1,turn2}.ndjson.
    #[test]
    fn captured_resumed_result_cannot_replace_the_latest_step_with_session_spend() {
        let (_, events) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":4,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":16026,"output_tokens":108,"thinking_tokens":107,"cache_read_tokens":0,"total_tokens":16134}}}"#,
            r#"{"event":"result","result":{"status":"SUCCESS","usage":{"input_tokens":31743,"output_tokens":206,"thinking_tokens":204,"cache_read_tokens":0,"total_tokens":31949}}}"#,
        ]);
        assert!(matches!(
            events[0],
            SessionEvent::UsageDelta {
                context_tokens: Some(16_026),
                input_tokens: 0,
                ..
            }
        ));
        assert!(matches!(
            events[1],
            SessionEvent::UsageDelta {
                context_tokens: Some(16_026),
                input_tokens: 16_026,
                output_tokens: 108,
                total_tokens: 16_134,
                ..
            }
        ));
        assert!(matches!(events[2], SessionEvent::TurnResult { .. }));
    }

    #[test]
    fn smaller_post_compact_step_wins_even_as_cumulative_billing_rises() {
        let (_, events) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":10,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":900000,"output_tokens":100,"total_tokens":900100}}}"#,
            r#"{"event":"step_update","step_update":{"step_index":14,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":20000,"cache_read_tokens":10000,"output_tokens":100,"total_tokens":30100}}}"#,
            r#"{"event":"result","result":{"status":"SUCCESS","usage":{"input_tokens":1759000,"output_tokens":285,"total_tokens":1759285}}}"#,
        ]);
        assert!(matches!(
            events[1],
            SessionEvent::UsageDelta {
                context_tokens: Some(30_000),
                ..
            }
        ));
        assert!(matches!(
            events[2],
            SessionEvent::UsageDelta {
                context_tokens: Some(30_000),
                input_tokens: 920_000,
                total_tokens: 930_200,
                ..
            }
        ));
    }

    #[test]
    fn duplicated_and_out_of_order_steps_do_not_double_bill_or_rewind_the_waterline() {
        let older = r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":900,"output_tokens":100,"total_tokens":1000}}}"#;
        let newer = r#"{"event":"step_update","step_update":{"step_index":5,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}"#;
        let (_, events) = tr(&[
            older,
            newer,
            older,
            newer,
            r#"{"event":"result","result":{"status":"SUCCESS"}}"#,
        ]);
        assert!(matches!(
            events[2],
            SessionEvent::UsageDelta {
                context_tokens: Some(100),
                ..
            }
        ));
        assert!(matches!(
            events[4],
            SessionEvent::UsageDelta {
                total_tokens: 1110,
                input_tokens: 1000,
                ..
            }
        ));
    }

    #[test]
    fn result_without_a_step_measurement_never_invents_context_or_rebills_history() {
        let (_, events) = tr(&[
            r#"{"event":"result","result":{"status":"SUCCESS","usage":{"input_tokens":31743,"total_tokens":31949}}}"#,
        ]);
        assert!(matches!(events.as_slice(), [SessionEvent::TurnResult { .. }]));
    }

    /// Real two-call tool turn: source
    /// /tmp/aion-context-usage.DZEJKK/tool_turn.ndjson (agy 1.3.5).
    #[test]
    fn captured_cache_read_counts_once_in_context_and_once_per_call_in_spend() {
        let (_, events) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":13,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":16882,"output_tokens":126,"thinking_tokens":96,"cache_read_tokens":0,"total_tokens":17008}}}"#,
            r#"{"event":"step_update","step_update":{"step_index":15,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":3569,"output_tokens":82,"thinking_tokens":77,"cache_read_tokens":16891,"total_tokens":3651}}}"#,
            r#"{"event":"result","result":{"status":"SUCCESS","usage":{"input_tokens":68517,"output_tokens":497,"thinking_tokens":459,"cache_read_tokens":16891,"total_tokens":69014}}}"#,
        ]);
        assert!(matches!(
            events[2],
            SessionEvent::UsageDelta {
                context_tokens: Some(20_460),
                input_tokens: 20_451,
                output_tokens: 208,
                total_tokens: 37_550,
                breakdown: UsageBreakdown {
                    cached_read_tokens: 16_891,
                    thought_tokens: 173,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn explicit_zero_input_is_a_measurement_but_missing_input_is_not() {
        let (_, zero) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":0}}}"#,
        ]);
        assert!(matches!(
            zero.as_slice(),
            [SessionEvent::UsageDelta {
                context_tokens: Some(0),
                ..
            }]
        ));
        let (_, missing) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"agent_response","usage":{"output_tokens":100}}}"#,
            r#"{"event":"result","result":{"status":"SUCCESS"}}"#,
        ]);
        assert!(matches!(
            missing[0],
            SessionEvent::UsageDelta {
                context_tokens: None,
                output_tokens: 100,
                ..
            }
        ));
    }

    #[test]
    fn result_produces_turn_result() {
        let (_, evs) = tr(&[
            r#"{"event":"result","result":{"conversation_id":"c1","status":"SUCCESS","response":"PONG\n","num_turns":1}}"#,
        ]);
        match evs.last() {
            Some(SessionEvent::TurnResult {
                is_error, result_text, ..
            }) => {
                assert!(!is_error);
                assert_eq!(result_text, "PONG\n");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn interrupted_turn_retains_completed_call_spend_without_billing_twice_on_eof() {
        let (mut translator, _) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":100,"output_tokens":20}}}"#,
        ]);
        assert!(matches!(
            translator.take_turn_usage(),
            Some(SessionEvent::UsageDelta {
                context_tokens: Some(100),
                total_tokens: 120,
                ..
            })
        ));
        assert!(translator.take_turn_usage().is_none());
        let (mut finished, _) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":100,"output_tokens":20}}}"#,
            r#"{"event":"result","result":{"status":"SUCCESS"}}"#,
        ]);
        assert!(finished.take_turn_usage().is_none());
    }

    #[test]
    fn empty_conversation_id_is_never_bound_as_resume_anchor() {
        // A logged-out run reports conversation_id:"" — binding it would make
        // the next turn launch with an empty `--conversation`.
        let (t, evs) = tr(&[
            r#"{"event":"result","result":{"conversation_id":"","status":"ERROR","error":"authentication failed or timed out"}}"#,
        ]);
        assert_eq!(t.backend_session_id(), None);
        match evs.last() {
            Some(SessionEvent::TurnResult {
                is_error, result_text, ..
            }) => {
                assert!(is_error);
                assert!(result_text.contains("authentication"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_signed_out_turn_tells_the_user_how_to_fix_it() {
        // Probing cannot detect a signed-out install (agy --version exits 0
        // either way), so this message is the user's ONLY signal.
        let (_, evs) = tr(&[
            r#"{"event":"result","result":{"conversation_id":"","status":"ERROR","error":"authentication failed or timed out"}}"#,
        ]);
        match evs.last() {
            Some(SessionEvent::TurnResult {
                is_error, result_text, ..
            }) => {
                assert!(is_error);
                assert!(
                    result_text.contains("agy"),
                    "must name the command to run: {result_text}"
                );
                assert!(
                    result_text.to_lowercase().contains("sign"),
                    "must say what is wrong: {result_text}"
                );
                // The original text stays for diagnosis.
                assert!(result_text.contains("authentication failed or timed out"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_sign_in_check_that_may_have_timed_out_is_not_called_a_sign_out() {
        let text = explain_turn_error("authentication failed or timed out");
        assert!(!text.contains("is not signed in"), "{text}");
        assert!(text.contains("timed out") && text.contains("proxy"), "{text}");
        // An unambiguous refusal still says what it is.
        assert!(explain_turn_error("authentication failed").contains("is not signed in"));
    }

    #[test]
    fn an_unrelated_error_is_passed_through_untouched() {
        // Only the auth case is recognised; inventing explanations for other
        // failures would mislead.
        assert_eq!(explain_turn_error("disk quota exceeded"), "disk quota exceeded");
    }

    /// Captured from agy 1.1.10 (trimmed to the fields we read).
    const SUBAGENT_ACTIVE: &str = r#"{"event":"step_update","step_update":{"step_index":3,"state":"ACTIVE","step_type":"subagent","subagent_info":{"subagents":[{"type_name":"research","role":"File Counter","initial_prompt":"Count the files.","conversation_id":"108d172f","log_uri":"file:///brain/log"}]}}}"#;
    const SUBAGENT_DONE: &str = r#"{"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"subagent","duration_seconds":0.06,"subagent_info":{"subagents":[{"type_name":"research","role":"File Counter","initial_prompt":"Count the files.","conversation_id":"108d172f","log_uri":"file:///brain/log"}]}}}"#;

    #[test]
    fn tool_ids_do_not_collide_across_conversations() {
        // `messages.id` is unique across the whole database, but `step_index`
        // only counts within one agy conversation. A bare `step-<n>` therefore
        // collided as soon as a second conversation reached the same index:
        // "Duplicate record: Message with id 'step-6' already exists outside
        // the requested conversation" — 52 of them in one log, each a tool card
        // silently dropped. Every existing test drove a single Translator, so
        // none of them could see it.
        let tool_step = r#"{"event":"step_update","step_update":{"step_index":3,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{}}}}"#;
        let id_in = |conv: &str| {
            let init = format!(r#"{{"event":"init","conversation_id":"{conv}","init":{{"cwd":"/w"}}}}"#);
            let (_, evs) = tr(&[&init, tool_step]);
            evs.iter()
                .find_map(|e| match e {
                    SessionEvent::ToolCall { tool_use_id, .. } => Some(tool_use_id.clone()),
                    _ => None,
                })
                .expect("tool call")
        };
        assert_ne!(
            id_in("conv-a"),
            id_in("conv-b"),
            "the same step index in two conversations must not produce the same message id"
        );
    }

    #[test]
    fn a_subagent_dispatch_is_visible_as_a_tool_call() {
        // Before this arm the step fell to `Unknown` and the dispatch was
        // dropped: the user saw only whatever prose agy wrote afterwards, with
        // no sign that work had been handed to a subagent at all.
        let (_, evs) = tr(&[SUBAGENT_ACTIVE, SUBAGENT_DONE]);
        let (name, input) = evs
            .iter()
            .find_map(|e| match e {
                SessionEvent::ToolCall { name, input, .. } => Some((name.clone(), input.clone())),
                _ => None,
            })
            .expect("a dispatch must open a card");
        // The role is the human-written job description; the template name is
        // not what a reader is looking for.
        assert!(name.contains("File Counter"), "{name}");
        assert!(
            input.to_string().contains("Count the files."),
            "the prompt the subagent was given must be inspectable: {input}"
        );
        // agy's private handles are not the user's business.
        let rendered = format!("{name}{input}");
        assert!(
            !rendered.contains("108d172f") && !rendered.contains("brain/log"),
            "{rendered}"
        );

        assert!(
            evs.iter()
                .any(|e| matches!(e, SessionEvent::ToolResult { is_error: false, .. })),
            "the card must settle, or it spins forever: {evs:?}"
        );
    }

    #[test]
    fn a_batch_dispatch_is_summarised_not_concatenated() {
        let two = r#"{"event":"step_update","step_update":{"step_index":3,"state":"ACTIVE","step_type":"subagent","subagent_info":{"subagents":[{"role":"A"},{"role":"B"}]}}}"#;
        let (_, evs) = tr(&[two]);
        let name = evs
            .iter()
            .find_map(|e| match e {
                SessionEvent::ToolCall { name, .. } => Some(name.clone()),
                _ => None,
            })
            .expect("card");
        assert_eq!(name, "2 subagents");
    }

    #[test]
    fn a_dispatch_without_details_still_opens_a_card() {
        // Never drop the signal because a field is missing: that is how the
        // whole step type went unnoticed in the first place.
        let bare = r#"{"event":"step_update","step_update":{"step_index":7,"state":"ACTIVE","step_type":"subagent"}}"#;
        let (_, evs) = tr(&[bare]);
        assert!(
            evs.iter()
                .any(|e| matches!(e, SessionEvent::ToolCall { name, .. } if name == "subagent")),
            "{evs:?}"
        );
    }

    #[test]
    fn bookkeeping_steps_emit_nothing() {
        let (_, evs) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":0,"state":"DONE","step_type":"user_input"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"checkpoint"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"system_message"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":9,"state":"DONE","step_type":"brand_new_thing"}}"#,
        ]);
        assert!(evs.is_empty(), "unexpected events: {evs:?}");
    }

    /// The exact frame sequence agy 1.1.9 produced when a PreToolUse hook
    /// answered `deny`: failed steps, then a SUCCESS terminal claiming "DONE",
    /// with the file never written.
    const REFUSED_TURN: &[&str] = &[
        r#"{"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"error_message","duration_seconds":0.62}}"#,
        r#"{"event":"step_update","step_update":{"step_index":6,"state":"DONE","step_type":"error_message","duration_seconds":0.02}}"#,
        r#"{"event":"step_update","step_update":{"step_index":11,"state":"DONE","step_type":"agent_response","text_delta":"DONE\n"}}"#,
        r#"{"event":"result","result":{"conversation_id":"c1","status":"SUCCESS","response":"DONE\n"}}"#,
    ];

    #[test]
    fn a_success_that_hides_refused_steps_is_flagged() {
        let (_, evs) = tr(REFUSED_TURN);
        let notice = evs
            .iter()
            .find_map(|e| match e {
                SessionEvent::Notice { level, message, .. } => Some((level, message)),
                _ => None,
            })
            .expect("a turn that refused work must not read as plain success");
        assert_eq!(*notice.0, NoticeLevel::Info);
        assert!(notice.1.contains('2'), "the count is the whole signal: {}", notice.1);
        // The stream shows which STEPS failed, never what the agent claimed.
        // Asserting the reply said "success" accused an agy that had just
        // apologised for the same refusal (observed in 0803-2).
        let lower = notice.1.to_ascii_lowercase();
        assert!(
            !lower.contains("reported success") && !lower.contains("the agent said"),
            "the notice must not characterise the agent's words: {}",
            notice.1
        );

        // agy's own text still reaches the user — it may carry real reasoning,
        // and silently rewriting the agent's words would be its own kind of lie.
        assert!(evs.iter().any(|e| matches!(
            e,
            SessionEvent::TurnResult { is_error: false, result_text, .. } if result_text.contains("DONE")
        )));
    }

    #[test]
    fn the_notice_precedes_the_terminal_or_it_is_never_delivered() {
        // NOT cosmetic ordering. `StreamRelay` breaks out of its receive loop on
        // the terminal frame, so an event emitted after it is dropped before
        // persistence. Moving the notice below `TurnResult` — to give the
        // correction the last word — deleted it outright: conversation 0803-4
        // logged four denied permissions and `event=Notice`, and no tips row was
        // ever written. Reading above the claim is the price of existing.
        let (_, evs) = tr(REFUSED_TURN);
        let result_at = evs
            .iter()
            .position(|e| matches!(e, SessionEvent::TurnResult { .. }))
            .expect("a terminal is always emitted");
        let notice_at = evs
            .iter()
            .position(|e| matches!(e, SessionEvent::Notice { .. }))
            .expect("a refused turn must be flagged");
        assert!(
            notice_at < result_at,
            "a notice after the terminal is discarded by the relay, got notice@{notice_at} result@{result_at}"
        );
    }

    #[test]
    fn agys_own_turn_limit_ends_the_turn_with_a_notice_not_a_provider_timeout() {
        let (_, evs) = tr(&[
            r#"{"event":"result","result":{"conversation_id":"c1","status":"ERROR","response":"partial","error":"print timeout after 1h0m0s while the agent was waiting on 1 background task(s); the response may be incomplete; terminated c1/task-46 (find / -name x, running 59m58s)"}}"#,
        ]);
        let notice = evs.iter().find_map(|e| match e {
            SessionEvent::Notice { localized, .. } => localized.clone(),
            _ => None,
        });
        let notice = notice.expect("the limit is explained");
        assert_eq!(notice.code, CODE_TURN_TIME_LIMIT);
        assert_eq!(notice.params["limit"], "1h");
        match evs.last() {
            Some(SessionEvent::TurnResult {
                is_error,
                result_text,
                outcome,
                ..
            }) => {
                assert!(!is_error);
                assert_eq!(result_text, "partial");
                assert_eq!(*outcome, TurnOutcome::EndTurn);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn turn_limits_are_read_from_each_of_agys_wordings() {
        assert_eq!(
            print_timeout_limit("print timeout after 1h0m0s with the turn still in progress; the response is partial")
                .as_deref(),
            Some("1h")
        );
        assert_eq!(
            print_timeout_limit("print timeout after 5m0s while the agent was waiting on background task(s)")
                .as_deref(),
            Some("5m")
        );
        assert_eq!(
            print_timeout_limit("print timeout after 1h30m0s with the turn").as_deref(),
            Some("1h30m")
        );
        assert_eq!(
            print_timeout_limit("print timeout after 30s with the turn").as_deref(),
            Some("30s")
        );
        assert_eq!(print_timeout_limit("upstream gateway timeout"), None);
    }

    #[test]
    fn a_clean_turn_stays_quiet() {
        // The warning must mean something; firing it on healthy turns would
        // train the user to ignore it.
        let (_, evs) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"hi"}}"#,
            r#"{"event":"result","result":{"conversation_id":"c1","status":"SUCCESS","response":"hi"}}"#,
        ]);
        assert!(
            !evs.iter().any(|e| matches!(e, SessionEvent::Notice { .. })),
            "unexpected notice: {evs:?}"
        );
    }

    #[test]
    fn an_already_failed_turn_is_not_double_reported() {
        // The terminal already says it failed; a second warning adds nothing.
        let (_, evs) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"error_message"}}"#,
            r#"{"event":"result","result":{"conversation_id":"c1","status":"ERROR","error":"boom"}}"#,
        ]);
        assert!(
            !evs.iter().any(|e| matches!(e, SessionEvent::Notice { .. })),
            "unexpected notice: {evs:?}"
        );
    }

    #[test]
    fn the_count_does_not_leak_into_the_next_turn() {
        // One Translator lives for the whole session (agy resumes by id), so a
        // refused turn must not make every later success look suspect.
        let mut t = Translator::default();
        for line in REFUSED_TURN {
            t.translate(parse_line(line).expect("fixture must parse"));
        }
        let clean: Vec<_> = t.translate(
            parse_line(r#"{"event":"result","result":{"conversation_id":"c1","status":"SUCCESS","response":"ok"}}"#)
                .expect("fixture must parse"),
        );
        assert!(
            !clean.iter().any(|e| matches!(e, SessionEvent::Notice { .. })),
            "stale count leaked: {clean:?}"
        );
    }

    #[test]
    fn an_in_flight_failed_step_is_counted_once() {
        // agy emits ACTIVE then DONE for a step; counting both would double it.
        let (_, evs) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":3,"state":"ACTIVE","step_type":"error_message"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"error_message"}}"#,
            r#"{"event":"result","result":{"conversation_id":"c1","status":"SUCCESS","response":"done"}}"#,
        ]);
        let msg = evs
            .iter()
            .find_map(|e| match e {
                SessionEvent::Notice { message, .. } => Some(message.clone()),
                _ => None,
            })
            .expect("notice expected");
        assert!(msg.contains('1') && !msg.contains('2'), "counted twice: {msg}");
    }

    /// agy 1.x ending a turn as ERROR after its reply was complete: the
    /// connection to the model service dropped once the answer was out.
    const REPLY_THEN_EOF: &[&str] = &[
        r#"{"event":"step_update","step_update":{"step_index":4,"state":"ACTIVE","step_type":"tool","tool_name":"search_web","tool_info":{"name":"search_web"}}}"#,
        r#"{"event":"step_update","step_update":{"step_index":4,"state":"DONE","step_type":"tool","tool_name":"search_web","tool_info":{"name":"search_web","output":"…"}}}"#,
        r#"{"event":"step_update","step_update":{"step_index":5,"state":"DONE","step_type":"agent_response","text_delta":"Here is the answer."}}"#,
        r#"{"event":"result","result":{"conversation_id":"c1","status":"ERROR","error":"API error (attempt 1): request failed: Post \"https://daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse\": EOF"}}"#,
    ];

    fn terminal(evs: &[SessionEvent]) -> (bool, &TurnOutcome) {
        evs.iter()
            .find_map(|e| match e {
                SessionEvent::TurnResult { is_error, outcome, .. } => Some((*is_error, outcome)),
                _ => None,
            })
            .expect("a terminal is always emitted")
    }

    #[test]
    fn a_connection_drop_after_a_finished_reply_ends_the_turn_normally() {
        let (_, evs) = tr(REPLY_THEN_EOF);
        let (is_error, outcome) = terminal(&evs);
        assert!(!is_error, "the reply was delivered: {evs:?}");
        assert!(matches!(outcome, TurnOutcome::EndTurn));

        let notice_at = evs
            .iter()
            .position(|e| {
                matches!(e, SessionEvent::Notice { level: NoticeLevel::Info, localized: Some(l), .. }
                    if l.code == CODE_DISCONNECTED_AFTER_REPLY && l.params.get("detail").is_some_and(|d| d.as_str().is_some_and(|d| d.ends_with("EOF"))))
            })
            .expect("agy's error must not vanish silently");
        let result_at = evs
            .iter()
            .position(|e| matches!(e, SessionEvent::TurnResult { .. }))
            .unwrap();
        assert!(
            notice_at < result_at,
            "a notice after the terminal is dropped by the relay"
        );
    }

    #[test]
    fn a_connection_drop_before_the_reply_finished_still_fails() {
        // Text streaming but never DONE: the answer may be cut off.
        let (_, evs) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":5,"state":"ACTIVE","step_type":"agent_response","text_delta":"Here is the ans"}}"#,
            r#"{"event":"result","result":{"conversation_id":"c1","status":"ERROR","error":"request failed: unexpected EOF"}}"#,
        ]);
        assert!(terminal(&evs).0);

        // A tool started after the reply: the turn was still working.
        let (_, evs) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":5,"state":"DONE","step_type":"agent_response","text_delta":"Let me check."}}"#,
            r#"{"event":"step_update","step_update":{"step_index":6,"state":"ACTIVE","step_type":"tool","tool_name":"run_command"}}"#,
            r#"{"event":"result","result":{"conversation_id":"c1","status":"ERROR","error":"request failed: EOF"}}"#,
        ]);
        assert!(terminal(&evs).0);
    }

    #[test]
    fn a_service_error_after_a_finished_reply_still_fails() {
        let (_, evs) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":5,"state":"DONE","step_type":"agent_response","text_delta":"Done."}}"#,
            r#"{"event":"result","result":{"conversation_id":"c1","status":"ERROR","error":"RESOURCE_EXHAUSTED (code 429): quota exceeded"}}"#,
        ]);
        assert!(terminal(&evs).0);
        assert!(!evs.iter().any(|e| matches!(e, SessionEvent::Notice { .. })));
    }

    #[test]
    fn a_reply_streamed_before_its_done_frame_counts_as_finished() {
        let (_, evs) = tr(&[
            r#"{"event":"step_update","step_update":{"step_index":5,"state":"ACTIVE","step_type":"agent_response","text_delta":"Here is "}}"#,
            r#"{"event":"step_update","step_update":{"step_index":5,"state":"DONE","step_type":"agent_response"}}"#,
            r#"{"event":"result","result":{"conversation_id":"c1","status":"ERROR","error":"read: connection reset by peer"}}"#,
        ]);
        assert!(!terminal(&evs).0);
    }

    #[test]
    fn a_finished_reply_does_not_carry_into_the_next_turn() {
        let mut t = Translator::default();
        for line in REPLY_THEN_EOF {
            t.translate(parse_line(line).expect("fixture must parse"));
        }
        t.translate(parse_line(r#"{"event":"init","conversation_id":"c1","init":{"model":"m"}}"#).expect("init"));
        let evs = t.translate(
            parse_line(r#"{"event":"result","result":{"conversation_id":"c1","status":"ERROR","error":"request failed: EOF"}}"#)
                .expect("fixture must parse"),
        );
        assert!(terminal(&evs).0, "a turn with no reply of its own must fail: {evs:?}");
    }
}
