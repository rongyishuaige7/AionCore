//! Keeps a scheduled job's old runs out of the conversation list.
//!
//! A job that starts a conversation per run leaves one behind each time; a
//! half-hourly job leaves hundreds a week, and every list request carries
//! them. Once a new run starts, the job's runs beyond its newest few that
//! nobody has touched for a day move to the archive, where they can still be
//! read and answered.
//!
//! A run the backend stopped in the middle of is run again in a new
//! conversation; the one it had started is closed with a note saying so.

use aionui_common::{TimestampMs, now_ms};
use aionui_conversation::ConversationService;
use aionui_db::models::{ConversationRow, MessageRow};
use aionui_db::{ConversationRowUpdate, IConversationRepository};
use tracing::{info, warn};

/// Tip code shown in a run's conversation once the run went on elsewhere.
pub(crate) const CODE_RUN_INTERRUPTED: &str = "CRON_RUN_INTERRUPTED";
const RUN_INTERRUPTED_TEXT: &str =
    "This run was cut short when the backend restarted, and it ran again in a new conversation.";

/// Runs of a job that stay in the conversation list whatever their age.
const KEEP_RECENT_RUNS: u32 = 10;
/// A run nobody has touched for this long may go to the archive.
const ARCHIVE_IDLE_AFTER_MS: TimestampMs = 24 * 60 * 60 * 1000;

/// Archives the stale runs of `job_id`, never `own_conversation_id` (the
/// conversation the job belongs to). Best-effort: a failure is logged and the
/// new run goes ahead.
pub(crate) async fn archive_stale_runs(
    repo: &dyn IConversationRepository,
    user_id: &str,
    job_id: &str,
    own_conversation_id: &str,
) {
    let now = now_ms();
    match repo
        .archive_stale_cron_runs(
            user_id,
            job_id,
            own_conversation_id,
            KEEP_RECENT_RUNS,
            now - ARCHIVE_IDLE_AFTER_MS,
            now,
        )
        .await
    {
        Ok(ids) if !ids.is_empty() => {
            info!(job_id = %job_id, archived = ids.len(), "Archived earlier runs of cron job");
        }
        Ok(_) => {}
        Err(error) => {
            warn!(job_id = %job_id, error = %error, "Archiving earlier runs of cron job failed");
        }
    }
}

/// The occurrence a new conversation is being started for, and what tells an
/// earlier attempt at it apart.
pub(crate) struct Rerun<'a> {
    pub job_id: &'a str,
    /// The conversation the job belongs to, never one of its runs.
    pub own_conversation_id: &'a str,
    /// The conversation the run goes on in now.
    pub conversation_id: &'a str,
    pub scheduled_at: TimestampMs,
    /// When this backend started: a conversation of the same occurrence made
    /// before then was started by a backend that has since stopped.
    pub backend_started_at: TimestampMs,
}

/// Conversations an earlier backend started for this occurrence and left
/// unfinished, leaving out any that has a turn running now.
fn interrupted_attempts<'r>(
    runs: &'r [ConversationRow],
    rerun: &Rerun<'_>,
    is_running: impl Fn(&str) -> bool,
) -> Vec<&'r ConversationRow> {
    runs.iter()
        .filter(|run| run.id != rerun.conversation_id && run.id != rerun.own_conversation_id)
        .filter(|run| run.created_at >= rerun.scheduled_at && run.created_at < rerun.backend_started_at)
        .filter(|run| run.status.as_deref() != Some("finished"))
        .filter(|run| !is_running(&run.id))
        .collect()
}

/// Closes what an earlier attempt at this occurrence left behind: a tip
/// saying the run went on in a new conversation, and the conversation marked
/// finished, as a completed turn would have left it. Best-effort: a failure
/// is logged and the new run goes ahead.
pub(crate) async fn close_interrupted_runs(
    repo: &dyn IConversationRepository,
    user_id: &str,
    rerun: &Rerun<'_>,
    is_running: impl Fn(&str) -> bool,
) {
    let runs = match repo.list_by_cron_job(user_id, rerun.job_id).await {
        Ok(runs) => runs,
        Err(error) => {
            warn!(job_id = %rerun.job_id, error = %error, "Listing earlier runs of cron job failed");
            return;
        }
    };
    for run in interrupted_attempts(&runs, rerun, is_running) {
        let now = now_ms();
        let tip = MessageRow {
            id: ConversationService::mint_msg_id(),
            conversation_id: run.id.clone(),
            msg_id: None,
            r#type: "tips".into(),
            content: serde_json::json!({
                "content": RUN_INTERRUPTED_TEXT,
                "type": "warning",
                "code": CODE_RUN_INTERRUPTED,
            })
            .to_string(),
            position: Some("center".into()),
            status: Some("finish".into()),
            hidden: false,
            created_at: now,
            backend_turn_id: None,
        };
        if let Err(error) = repo.insert_message(user_id, &tip).await {
            warn!(job_id = %rerun.job_id, conversation_id = %run.id, error = %error, "Noting an interrupted cron run failed");
        }
        let finished = ConversationRowUpdate {
            status: Some("finished".to_owned()),
            updated_at: Some(now),
            ..Default::default()
        };
        match repo.update(user_id, &run.id, &finished).await {
            Ok(()) => info!(
                job_id = %rerun.job_id,
                conversation_id = %run.id,
                rerun = %rerun.conversation_id,
                "Closed a cron run the backend stopped in the middle of"
            ),
            Err(error) => {
                warn!(job_id = %rerun.job_id, conversation_id = %run.id, error = %error, "Closing an interrupted cron run failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aionui_db::models::ConversationRow;
    use aionui_db::{SqliteConversationRepository, init_database_memory};

    const USER: &str = "system_default_user";
    const HOUR_MS: TimestampMs = 60 * 60 * 1000;

    fn run(id: &str, created_at: TimestampMs, updated_at: TimestampMs) -> ConversationRow {
        ConversationRow {
            id: id.into(),
            user_id: USER.into(),
            name: "Patrol".into(),
            r#type: "acp".into(),
            extra: r#"{"cron_job_id":"cron-1"}"#.into(),
            model: None,
            status: Some("finished".into()),
            source: Some("aionui".into()),
            channel_chat_id: None,
            pinned: false,
            pinned_at: None,
            created_at,
            updated_at,
            project_id: None,
            folder_id: None,
            name_source: None,
        }
    }

    async fn archived_ids(db: &aionui_db::Database) -> Vec<String> {
        sqlx::query_scalar("SELECT id FROM conversations WHERE archived_at IS NOT NULL ORDER BY created_at")
            .fetch_all(db.pool())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn keeps_the_newest_ten_runs_and_any_run_touched_within_a_day() {
        let db = init_database_memory().await.unwrap();
        let repo = SqliteConversationRepository::new(db.pool().clone());
        let now = now_ms();
        let two_days_ago = now - 48 * HOUR_MS;

        // Oldest first: one run answered an hour ago, then twelve untouched ones.
        repo.create(&run("touched", two_days_ago, now - HOUR_MS)).await.unwrap();
        for index in 0..12 {
            let id = format!("run-{index:02}");
            repo.create(&run(&id, two_days_ago + 1 + index, two_days_ago + 1 + index))
                .await
                .unwrap();
        }

        archive_stale_runs(&repo, USER, "cron-1", "thread").await;

        assert_eq!(archived_ids(&db).await, vec!["run-00", "run-01"]);
    }

    const SCHEDULED_AT: TimestampMs = 1_000 * HOUR_MS;
    const RESTARTED_AT: TimestampMs = SCHEDULED_AT + HOUR_MS / 2;

    fn attempt(id: &str, created_at: TimestampMs, status: &str) -> ConversationRow {
        ConversationRow {
            status: Some(status.into()),
            ..run(id, created_at, created_at)
        }
    }

    fn rerun() -> Rerun<'static> {
        Rerun {
            job_id: "cron-1",
            own_conversation_id: "thread",
            conversation_id: "rerun",
            scheduled_at: SCHEDULED_AT,
            backend_started_at: RESTARTED_AT,
        }
    }

    #[test]
    fn only_an_unfinished_attempt_an_earlier_backend_made_for_this_occurrence_counts() {
        let runs = vec![
            attempt("cut-short", SCHEDULED_AT + 5, "pending"),
            attempt("rerun", RESTARTED_AT + 10, "pending"),
            attempt("thread", SCHEDULED_AT + 1, "pending"),
            attempt("done", SCHEDULED_AT + 6, "finished"),
            attempt("yesterday", SCHEDULED_AT - 24 * HOUR_MS, "pending"),
            attempt("made-since-restart", RESTARTED_AT + 1, "pending"),
            attempt("running", SCHEDULED_AT + 7, "running"),
        ];
        let ids: Vec<&str> = interrupted_attempts(&runs, &rerun(), |id| id == "running")
            .into_iter()
            .map(|run| run.id.as_str())
            .collect();
        assert_eq!(ids, vec!["cut-short"]);
    }

    #[tokio::test]
    async fn an_interrupted_attempt_is_noted_and_marked_finished() {
        let db = init_database_memory().await.unwrap();
        let repo = SqliteConversationRepository::new(db.pool().clone());
        repo.create(&attempt("cut-short", SCHEDULED_AT + 5, "pending"))
            .await
            .unwrap();
        repo.create(&attempt("rerun", RESTARTED_AT + 10, "pending"))
            .await
            .unwrap();

        close_interrupted_runs(&repo, USER, &rerun(), |_| false).await;

        let status = |id: &'static str| {
            let pool = db.pool().clone();
            async move {
                sqlx::query_scalar::<_, Option<String>>("SELECT status FROM conversations WHERE id = ?")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(status("cut-short").await.as_deref(), Some("finished"));
        assert_eq!(status("rerun").await.as_deref(), Some("pending"));

        let tips: Vec<(String, String)> =
            sqlx::query_as("SELECT conversation_id, content FROM messages WHERE type = 'tips'")
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(tips.len(), 1);
        assert_eq!(tips[0].0, "cut-short");
        let content: serde_json::Value = serde_json::from_str(&tips[0].1).unwrap();
        assert_eq!(content["code"], CODE_RUN_INTERRUPTED);
    }
}
