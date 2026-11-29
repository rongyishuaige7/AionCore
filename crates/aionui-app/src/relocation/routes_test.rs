#![allow(clippy::disallowed_types)]

use std::path::Path;

use aionui_ai_agent::AgentError;
use aionui_ai_agent::AgentInstance;
use aionui_ai_agent::types::BuildTaskOptions;
use aionui_common::TimestampMs;
use aionui_db::init_database_memory;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

use super::*;

const USER: &str = "system_default_user";

struct NoTasks;

#[async_trait::async_trait]
impl IWorkerTaskManager for NoTasks {
    fn get_task(&self, _: &str) -> Option<AgentInstance> {
        None
    }
    async fn get_or_build_task(&self, _: &str, _: BuildTaskOptions) -> Result<AgentInstance, AgentError> {
        Err(AgentError::internal("no tasks here"))
    }
    fn kill(&self, _: &str, _: Option<AgentKillReason>) -> Result<(), AgentError> {
        Ok(())
    }
    fn kill_and_wait(
        &self,
        _: &str,
        _: Option<AgentKillReason>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(std::future::ready(()))
    }
    async fn clear(&self) {}
    fn active_count(&self) -> usize {
        0
    }
    fn collect_idle(&self, _: TimestampMs) -> Vec<String> {
        Vec::new()
    }
}

struct Fixture {
    router: Router,
    runtime_state: Arc<ConversationRuntimeStateService>,
    pool: SqlitePool,
    home: tempfile::TempDir,
    _db: aionui_db::Database,
}

impl Fixture {
    fn path(&self, rel: &str) -> String {
        self.home.path().join(rel).to_string_lossy().into_owned()
    }

    async fn send(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let builder = Request::builder().method(method).uri(uri);
        let request = match body {
            Some(body) => builder
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
            None => builder.body(Body::empty()).unwrap(),
        };
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }
}

/// A home with a Desktop folder that held two conversations, one of them on
/// Claude with its session filed under the old folder, and a copy of the
/// folder already in Developer.
async fn fixture() -> Fixture {
    let db = init_database_memory().await.unwrap();
    let pool = db.pool().clone();
    let home = tempfile::tempdir().unwrap();
    let old = home.path().join("Desktop/shop");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::create_dir_all(home.path().join("Developer/shop")).unwrap();
    for (id, backend) in [("a", "claude"), ("b", "codex")] {
        sqlx::query(
            "INSERT INTO conversations (id, user_id, name, type, extra, created_at, updated_at) VALUES (?, ?, ?, 'acp', ?, 1, 1)",
        )
        .bind(id)
        .bind(USER)
        .bind(id)
        .bind(json!({ "workspace": old, "backend": backend }).to_string())
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO acp_session (conversation_id, agent_source, agent_id, session_id) VALUES ('a', 'builtin', 'claude', 's1')")
        .execute(&pool)
        .await
        .unwrap();
    let key = super::super::paths::claude_project_key(&old).unwrap();
    let sessions = home.path().join(".claude/projects").join(key);
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(sessions.join("s1.jsonl"), "transcript").unwrap();

    let runtime_state = Arc::new(ConversationRuntimeStateService::default());
    let router = relocation_routes(RelocationState {
        pool: pool.clone(),
        home: home.path().to_path_buf(),
        managed: Vec::new(),
        runtime_state: runtime_state.clone(),
        task_manager: Arc::new(NoTasks),
    })
    .layer(Extension(CurrentUser {
        id: USER.to_owned(),
        username: "admin".to_owned(),
        user_type: aionui_db::UserType::Local,
        status: aionui_db::UserStatus::Active,
    }));
    Fixture {
        router,
        runtime_state,
        pool,
        home,
        _db: db,
    }
}

#[tokio::test]
async fn a_folder_is_listed_planned_and_moved_with_its_claude_session() {
    let f = fixture().await;
    let (status, sites) = f.send("GET", "/api/workspace-relocation/sites", None).await;
    assert_eq!(status, StatusCode::OK);
    let site = &sites["data"]["sites"][0];
    assert_eq!(site["path"], f.path("Desktop/shop"));
    assert_eq!(site["conversations"], 2);
    assert_eq!(site["claude_sessions"], 1);

    let request = json!({ "from": f.path("Desktop/shop"), "to": f.path("Developer/shop") });
    let (status, plan) = f
        .send("POST", "/api/workspace-relocation/plan", Some(request.clone()))
        .await;
    assert_eq!(status, StatusCode::OK);
    let plan = &plan["data"];
    assert_eq!(plan["blockers"], json!([]));
    assert_eq!(plan["conversations"].as_array().unwrap().len(), 2);
    assert!(plan["conversations"][0].get("raw_from").is_none());

    let mut go = request.clone();
    go["fingerprint"] = plan["fingerprint"].clone();
    let (status, done) = f.send("POST", "/api/workspace-relocation/apply", Some(go)).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["data"]["written"]["conversations"], 2);
    assert_eq!(done["data"]["claude"]["copied"], 1);

    let moved: String =
        sqlx::query_scalar("SELECT json_extract(extra, '$.workspace') FROM conversations WHERE id = 'b'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(moved, f.path("Developer/shop"));
    let new_key = super::super::paths::claude_project_key(Path::new(&f.path("Developer/shop"))).unwrap();
    assert!(
        f.home
            .path()
            .join(".claude/projects")
            .join(new_key)
            .join("s1.jsonl")
            .is_file()
    );
    // The gate is open again once the move is done.
    assert!(f.runtime_state.begin_restart("a").is_ok());
}

#[tokio::test]
async fn a_stale_fingerprint_or_a_busy_conversation_stops_the_move() {
    let f = fixture().await;
    let mut request = json!({
        "from": f.path("Desktop/shop"),
        "to": f.path("Developer/shop"),
        "fingerprint": "old",
    });
    let (status, body) = f
        .send("POST", "/api/workspace-relocation/apply", Some(request.clone()))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "relocation_plan_changed");

    let (_, plan) = f
        .send("POST", "/api/workspace-relocation/plan", Some(request.clone()))
        .await;
    request["fingerprint"] = plan["data"]["fingerprint"].clone();
    let _turn = f.runtime_state.try_claim_turn("b", "turn-1").unwrap();
    let (status, body) = f.send("POST", "/api/workspace-relocation/apply", Some(request)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "relocation_blocked");
    assert_eq!(body["details"]["blockers"], json!(["busy"]));
    // Nothing was held or written.
    assert!(f.runtime_state.begin_restart("a").is_ok());
    let kept: String =
        sqlx::query_scalar("SELECT json_extract(extra, '$.workspace') FROM conversations WHERE id = 'a'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(kept, f.path("Desktop/shop"));
}

#[tokio::test]
async fn a_relative_path_is_refused() {
    let f = fixture().await;
    let (status, body) = f
        .send(
            "POST",
            "/api/workspace-relocation/plan",
            Some(json!({ "from": "Desktop/shop", "to": "/x" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "relocation_invalid_path");
}
