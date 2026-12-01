//! Sending "继续" to a conversation once the subscription window it ran into
//! has reset, so the work it was doing carries on.
//!
//! A turn that ends on a spent window (`USER_LLM_PROVIDER_QUOTA_EXHAUSTED`,
//! with the reset in its `resets_at_ms` param) can be given a plan: with the
//! user's switch on every such turn gets one; otherwise the user asks for it
//! from the limit's card. A plan fires a little after the reset, unless the
//! conversation has moved on by then: any later turn ending in it drops the
//! plan, and a conversation still answering is left alone.

mod book;
mod routes;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use aionui_ai_agent::IWorkerTaskManager;
use aionui_api_types::{AgentErrorCode, AgentStreamErrorData, SendMessageRequest, WebSocketMessage};
use aionui_common::now_ms;
use aionui_conversation::runtime_state::ConversationRuntimeStateService;
use aionui_conversation::{ConversationError, ConversationService, OnConversationTurnEnded};
use aionui_db::IConversationRepository;
use aionui_realtime::EventBroadcaster;
use serde::Serialize;
use tokio::sync::{Mutex, Notify};
use tracing::{info, warn};

use book::{Book, Plan, Shelf};
pub(crate) use routes::quota_resume_routes;

/// What goes out when a plan fires.
const RESUME_TEXT: &str = "继续";
const BOOK_FILE: &str = "quota-resume.json";
/// The timer looks at the wall clock at least this often, so a Mac waking
/// from sleep does not wait out the whole of a sleep it slept through.
const MAX_NAP: Duration = Duration::from_secs(60);
const EVENT: &str = "quota-resume.changed";

/// A user's switch and plans, as the client sees them.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct QuotaResumeView {
    pub auto: bool,
    pub plans: std::collections::BTreeMap<String, Plan>,
}

impl From<Shelf> for QuotaResumeView {
    fn from(shelf: Shelf) -> Self {
        Self {
            auto: shelf.auto,
            plans: shelf.plans,
        }
    }
}

pub(crate) struct QuotaResume {
    file: PathBuf,
    book: Mutex<Book>,
    conversations: ConversationService,
    conversation_repo: Arc<dyn IConversationRepository>,
    task_manager: Arc<dyn IWorkerTaskManager>,
    runtime_state: Arc<ConversationRuntimeStateService>,
    broadcaster: Arc<dyn EventBroadcaster>,
    wake: Notify,
    timer_started: AtomicBool,
}

/// Why "继续" did not go out.
enum ResumeRefused {
    Busy,
    Send(ConversationError),
}

impl QuotaResume {
    /// Reads the plans kept in `data_dir` and hooks into every turn's end.
    pub fn new(
        data_dir: &std::path::Path,
        conversations: ConversationService,
        conversation_repo: Arc<dyn IConversationRepository>,
        task_manager: Arc<dyn IWorkerTaskManager>,
        runtime_state: Arc<ConversationRuntimeStateService>,
        broadcaster: Arc<dyn EventBroadcaster>,
    ) -> Arc<Self> {
        let file = data_dir.join(BOOK_FILE);
        let book = match std::fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                warn!(error = %error, "quota resume: the kept plans could not be read; starting with none");
                Book::default()
            }),
            Err(_) => Book::default(),
        };
        let resume = Arc::new(Self {
            file,
            book: Mutex::new(book),
            conversations: conversations.clone(),
            conversation_repo,
            task_manager,
            runtime_state,
            broadcaster,
            wake: Notify::new(),
            timer_started: AtomicBool::new(false),
        });
        conversations.with_turn_ended_hook(Arc::new(TurnEndedHook(Arc::downgrade(&resume))));
        resume
    }

    /// Starts the timer that fires plans. Only the first call starts one.
    pub fn spawn_timer(self: &Arc<Self>) {
        if self.timer_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let resume = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                let next = resume.fire_due().await;
                let nap = next
                    .map(|at| Duration::from_millis(at.saturating_sub(now_ms()).max(0) as u64))
                    .map_or(MAX_NAP, |wait| wait.min(MAX_NAP));
                tokio::select! {
                    () = tokio::time::sleep(nap) => {}
                    () = resume.wake.notified() => {}
                }
            }
        });
    }

    async fn view(&self, user_id: &str) -> QuotaResumeView {
        self.book.lock().await.shelf(user_id).into()
    }

    /// Changes a user's shelf; keeps and announces the change when `change`
    /// reports one.
    async fn update<T>(&self, user_id: &str, change: impl FnOnce(&mut Shelf) -> (bool, T)) -> (QuotaResumeView, T) {
        let mut book = self.book.lock().await;
        let (changed, out) = change(book.shelf_mut(user_id));
        let view: QuotaResumeView = book.shelf(user_id).into();
        if changed {
            self.keep(&book).await;
            drop(book);
            self.announce(user_id, &view);
            self.wake.notify_one();
        }
        (view, out)
    }

    async fn owns(&self, user_id: &str, conversation_id: &str) -> bool {
        matches!(self.conversation_repo.get(user_id, conversation_id).await, Ok(Some(_)))
    }

    /// Whether the conversation is answering, or stopping.
    fn busy(&self, conversation_id: &str) -> bool {
        self.runtime_state.is_claimed(conversation_id) || self.runtime_state.is_cancelling(conversation_id)
    }

    /// Sends "继续" now, unless the conversation is answering already.
    async fn resume(&self, user_id: &str, conversation_id: &str) -> Result<(), ResumeRefused> {
        if self.busy(conversation_id) {
            return Err(ResumeRefused::Busy);
        }
        let request = SendMessageRequest {
            content: RESUME_TEXT.to_owned(),
            files: Vec::new(),
            sessions: Vec::new(),
            roles: Vec::new(),
            inject_skills: Vec::new(),
            hidden: false,
        };
        self.conversations
            .send_message(user_id, conversation_id, request, &self.task_manager)
            .await
            .map(|_| ())
            .map_err(ResumeRefused::Send)
    }

    async fn turn_ended(&self, user_id: &str, conversation_id: &str, hit: Option<Option<i64>>) {
        let now = now_ms();
        let (view, ()) = self
            .update(user_id, |shelf| (shelf.turn_ended(conversation_id, hit, now), ()))
            .await;
        if hit.is_some() {
            info!(
                conversation_id,
                planned = view.plans.contains_key(conversation_id),
                "quota resume: a turn ran into a subscription limit"
            );
        }
    }

    /// Fires the plans whose time has come; returns when the next one is due.
    async fn fire_due(&self) -> Option<i64> {
        let mut book = self.book.lock().await;
        let (due, touched) = book.take_due(now_ms());
        let next = book.next_fire_at();
        if touched.is_empty() {
            return next;
        }
        self.keep(&book).await;
        let views: Vec<(String, QuotaResumeView)> = touched
            .into_iter()
            .map(|user_id| {
                let view = book.shelf(&user_id).into();
                (user_id, view)
            })
            .collect();
        drop(book);
        for (user_id, view) in &views {
            self.announce(user_id, view);
        }
        for plan in due {
            let outcome = self.resume(&plan.user_id, &plan.conversation_id).await;
            match outcome {
                Ok(()) => info!(conversation_id = %plan.conversation_id, "quota resume: sent"),
                Err(ResumeRefused::Busy) => info!(
                    conversation_id = %plan.conversation_id,
                    "quota resume: skipped, the conversation is answering already"
                ),
                Err(ResumeRefused::Send(error)) => warn!(
                    conversation_id = %plan.conversation_id,
                    error = %error,
                    "quota resume: could not send"
                ),
            }
        }
        next
    }

    async fn keep(&self, book: &Book) {
        let bytes = match serde_json::to_vec(book) {
            Ok(bytes) => bytes,
            Err(error) => {
                warn!(error = %error, "quota resume: could not serialize the plans");
                return;
            }
        };
        let tmp = self.file.with_extension("json.tmp");
        let written = async {
            tokio::fs::write(&tmp, &bytes).await?;
            tokio::fs::rename(&tmp, &self.file).await
        }
        .await;
        if let Err(error) = written {
            warn!(error = %error, "quota resume: could not keep the plans");
        }
    }

    fn announce(&self, user_id: &str, view: &QuotaResumeView) {
        let mut payload = serde_json::to_value(view).unwrap_or_default();
        payload["user_id"] = serde_json::Value::String(user_id.to_owned());
        self.broadcaster.broadcast(WebSocketMessage::new(EVENT, payload));
    }
}

/// The reset of the limit a turn ran into: `Some(None)` when it ran into one
/// whose reset is unknown, `None` when it did not run into one.
fn limit_hit(error: Option<&AgentStreamErrorData>) -> Option<Option<i64>> {
    let error = error.filter(|error| error.code == Some(AgentErrorCode::UserLlmProviderQuotaExhausted))?;
    Some(
        error
            .params
            .as_ref()
            .and_then(|params| params.get("resets_at_ms"))
            .and_then(|value| value.parse().ok()),
    )
}

/// Holds the scheduler weakly: the conversation service it hooks into is one
/// of the scheduler's own fields.
struct TurnEndedHook(Weak<QuotaResume>);

#[async_trait::async_trait]
impl OnConversationTurnEnded for TurnEndedHook {
    async fn on_turn_ended(&self, user_id: &str, conversation_id: &str, error: Option<&AgentStreamErrorData>) {
        if let Some(resume) = self.0.upgrade() {
            resume.turn_ended(user_id, conversation_id, limit_hit(error)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aionui_api_types::AgentErrorOwnership;
    use std::collections::BTreeMap;

    fn error(code: AgentErrorCode, resets: Option<&str>) -> AgentStreamErrorData {
        let mut params = BTreeMap::new();
        if let Some(resets) = resets {
            params.insert("resets_at_ms".to_owned(), resets.to_owned());
        }
        AgentStreamErrorData::classified(
            "limit",
            code,
            AgentErrorOwnership::UserLlmProvider,
            None,
            false,
            false,
            None,
        )
        .with_params(params)
    }

    #[test]
    fn only_a_spent_window_counts_as_a_hit() {
        assert_eq!(limit_hit(None), None);
        assert_eq!(
            limit_hit(Some(&error(AgentErrorCode::UserLlmProviderRateLimited, Some("1")))),
            None
        );
        assert_eq!(
            limit_hit(Some(&error(
                AgentErrorCode::UserLlmProviderQuotaExhausted,
                Some("1795887000000")
            ))),
            Some(Some(1_795_887_000_000))
        );
        assert_eq!(
            limit_hit(Some(&error(AgentErrorCode::UserLlmProviderQuotaExhausted, None))),
            Some(None)
        );
    }
}
