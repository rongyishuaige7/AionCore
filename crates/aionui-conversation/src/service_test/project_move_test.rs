use super::*;
use aionui_api_types::MoveConversationToProjectRequest;
use aionui_db::{CreateAcpSessionParams, SqliteAcpSessionRepository, SqliteConversationRepository, SqliteProjectStore};
use aionui_project::{ProjectService, canonical};
use std::{future::Future, pin::Pin};

struct MoveManager {
    inner: MockTaskManager,
    fail: AtomicBool,
    /// Refuse to resume a session, as an agent that keeps sessions per folder does.
    refuse_resume: AtomicBool,
    hold: AtomicBool,
    started: Notify,
    release: Notify,
    built_workspaces: Mutex<Vec<String>>,
    built_anchors: Mutex<Vec<Option<String>>>,
}

impl MoveManager {
    fn new() -> Self {
        Self {
            inner: MockTaskManager::new(),
            fail: AtomicBool::new(false),
            refuse_resume: AtomicBool::new(false),
            hold: AtomicBool::new(false),
            started: Notify::new(),
            release: Notify::new(),
            built_workspaces: Mutex::new(Vec::new()),
            built_anchors: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait::async_trait]
impl IWorkerTaskManager for MoveManager {
    fn get_task(&self, id: &str) -> Option<AgentInstance> {
        self.inner.get_task(id)
    }
    async fn get_or_build_task(&self, id: &str, options: BuildTaskOptions) -> Result<AgentInstance, AgentError> {
        self.built_workspaces
            .lock()
            .unwrap()
            .push(options.context.workspace.path.clone());
        self.started.notify_one();
        if self.hold.load(Ordering::SeqCst) {
            self.release.notified().await;
        }
        let anchor = match &options.context.kind {
            AgentSessionKind::Acp(ctx) => ctx.session_id.clone(),
            _ => None,
        };
        self.built_anchors.lock().unwrap().push(anchor.clone());
        if anchor.is_some() && self.refuse_resume.load(Ordering::SeqCst) {
            return Err(AgentError::Acp(AcpError::InvalidParams {
                message: "session cwd does not match".into(),
            }));
        }
        if self.fail.load(Ordering::SeqCst) {
            return Err(AgentError::bad_gateway("test startup failure"));
        }
        let mut agent = MockAgent::new(id);
        agent.workspace_override = Some(options.context.workspace.path);
        let instance = AgentInstance::Mock(Arc::new(agent));
        self.inner.insert_agent(id, instance.clone());
        Ok(instance)
    }
    fn kill(&self, id: &str, reason: Option<AgentKillReason>) -> Result<(), AgentError> {
        self.inner.kill(id, reason)
    }
    fn kill_and_wait(&self, id: &str, reason: Option<AgentKillReason>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        self.inner.kill_and_wait(id, reason)
    }
    async fn clear(&self) {
        self.inner.clear().await;
    }
    fn active_count(&self) -> usize {
        self.inner.active_count()
    }
    fn active_conversation_ids(&self) -> Vec<String> {
        self.inner.active_conversation_ids()
    }
    fn collect_idle(&self, threshold: TimestampMs) -> Vec<String> {
        self.inner.collect_idle(threshold)
    }
}

struct MoveFixture {
    service: ConversationService,
    repo: Arc<SqliteConversationRepository>,
    acp: Arc<SqliteAcpSessionRepository>,
    manager: Arc<MoveManager>,
    target: String,
    source: String,
    destination: String,
    _db: aionui_db::Database,
    _source_dir: tempfile::TempDir,
    _destination_dir: tempfile::TempDir,
}

impl MoveFixture {
    async fn new() -> Self {
        let db = init_database_memory().await.unwrap();
        for user in ["user_1", "user_2"] {
            sqlx::query("INSERT INTO users (id,user_type,username,password_hash,status,session_generation,created_at,updated_at) VALUES (?,'local',?,'hash','active',0,1,1)")
                .bind(user).bind(user).execute(db.pool()).await.unwrap();
        }
        let source_dir = tempfile::tempdir().unwrap();
        let destination_dir = tempfile::tempdir().unwrap();
        let projects = Arc::new(ProjectService::new(
            Arc::new(SqliteProjectStore::new(db.pool().clone())),
            source_dir.path().join("managed"),
        ));
        let target = projects
            .resolve_existing("user_1", canonical::to_file_uri(destination_dir.path()).unwrap())
            .await
            .unwrap()
            .project
            .project_id;
        let source = source_dir.path().to_string_lossy().into_owned();
        let destination = destination_dir.path().to_string_lossy().into_owned();
        let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
        repo.create(&ConversationRow {
            id: "moving".into(),
            user_id: "user_1".into(),
            name: "Keep this title".into(),
            r#type: "acp".into(),
            model: None,
            extra: json!({"workspace":source,"backend":"claude","skills":["retained-skill"]}).to_string(),
            status: Some("finished".into()),
            source: Some("aionui".into()),
            channel_chat_id: None,
            pinned: true,
            pinned_at: Some(1),
            created_at: 1,
            updated_at: 1,
            project_id: None,
            folder_id: None,
            name_source: Some("user".into()),
        })
        .await
        .unwrap();
        repo.insert_message(
            "user_1",
            &MessageRow {
                id: "history".into(),
                conversation_id: "moving".into(),
                msg_id: None,
                r#type: "text".into(),
                content: json!({"content":"Remember earlier work"}).to_string(),
                position: Some("right".into()),
                status: Some("finish".into()),
                hidden: false,
                created_at: 2,
                backend_turn_id: Some("native-history-anchor".into()),
            },
        )
        .await
        .unwrap();
        let manager = Arc::new(MoveManager::new());
        let acp = Arc::new(SqliteAcpSessionRepository::new(db.pool().clone()));
        let service = ConversationService::new(
            source_dir.path().join("app"),
            Arc::new(MockBroadcaster::new()),
            Arc::new(FixedSkillResolver { names: vec![] }),
            manager.clone(),
            repo.clone(),
            Arc::new(StubAgentMetadataRepo),
            acp.clone(),
        );
        service.with_project_service(projects);
        Self {
            service,
            repo,
            acp,
            manager,
            target,
            source,
            destination,
            _db: db,
            _source_dir: source_dir,
            _destination_dir: destination_dir,
        }
    }
    fn request(&self) -> MoveConversationToProjectRequest {
        MoveConversationToProjectRequest {
            project_id: self.target.clone(),
            expected_workspace: self.source.clone(),
        }
    }
    fn manager(&self) -> Arc<dyn IWorkerTaskManager> {
        self.manager.clone()
    }
    /// Give the conversation a backend session to resume.
    async fn anchor(&self, session_id: &str) {
        self.acp
            .create(&CreateAcpSessionParams {
                user_id: "user_1",
                conversation_id: "moving",
                agent_source: "builtin",
                agent_id: "builtin-claude-test",
            })
            .await
            .unwrap();
        self.acp
            .update_session_id_for_user("user_1", "moving", session_id)
            .await
            .unwrap();
    }
    async fn session_id(&self) -> Option<String> {
        self.acp
            .get_for_user("user_1", "moving")
            .await
            .unwrap()
            .and_then(|row| row.session_id)
    }
    async fn extra(&self) -> serde_json::Value {
        let row = self.repo.get("user_1", "moving").await.unwrap().unwrap();
        serde_json::from_str(&row.extra).unwrap()
    }
}

#[tokio::test]
async fn moves_the_runtime_and_binding_while_preserving_history_pin_and_skills() {
    let f = MoveFixture::new().await;
    let moved = f
        .service
        .move_to_project("user_1", "moving", f.request(), &f.manager())
        .await
        .unwrap();
    assert_eq!(moved.project_id.as_deref(), Some(f.target.as_str()));
    assert_eq!(
        f.manager.built_workspaces.lock().unwrap().as_slice(),
        std::slice::from_ref(&f.destination)
    );
    let row = f.repo.get("user_1", "moving").await.unwrap().unwrap();
    assert!(row.pinned);
    assert_eq!(row.name, "Keep this title");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&row.extra).unwrap()["skills"],
        json!(["retained-skill"])
    );
    let history = f
        .repo
        .list_messages_page(
            "user_1",
            "moving",
            &MessagePageParams {
                limit: 10,
                direction: MessagePageDirection::InitialLatest,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        history.items[0].backend_turn_id.as_deref(),
        Some("native-history-anchor")
    );
}

#[tokio::test]
async fn failed_startup_keeps_the_original_unbound_workspace_and_releases_the_gate() {
    let f = MoveFixture::new().await;
    f.manager.fail.store(true, Ordering::SeqCst);
    let result = f
        .service
        .move_to_project("user_1", "moving", f.request(), &f.manager())
        .await;
    assert!(matches!(
        result,
        Err(ConversationError::AgentCannotStartInFolder { .. })
    ));
    let row = f.repo.get("user_1", "moving").await.unwrap().unwrap();
    assert_eq!(row.project_id, None);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&row.extra).unwrap()["workspace"],
        f.source
    );
    assert!(!f.service.runtime_state().is_restarting("moving"));
    assert!(f.manager.get_task("moving").is_none());
}

#[tokio::test]
async fn active_turn_and_stale_drag_are_rejected_without_killing_a_runtime() {
    let f = MoveFixture::new().await;
    let claim = f.service.runtime_state().try_claim_turn("moving", "turn-1").unwrap();
    assert!(matches!(
        f.service
            .move_to_project("user_1", "moving", f.request(), &f.manager())
            .await,
        Err(ConversationError::Busy { .. })
    ));
    drop(claim);
    let mut stale = f.request();
    stale.expected_workspace = "/outdated".into();
    assert!(matches!(
        f.service.move_to_project("user_1", "moving", stale, &f.manager()).await,
        Err(ConversationError::Busy { .. })
    ));
    assert_eq!(f.manager.inner.kill_count(), 0);
}

#[tokio::test]
async fn foreign_conversation_and_foreign_project_are_rejected_before_runtime_mutation() {
    let f = MoveFixture::new().await;
    assert!(matches!(
        f.service
            .move_to_project("user_2", "moving", f.request(), &f.manager())
            .await,
        Err(ConversationError::NotFound { .. })
    ));
    let mut foreign = f.request();
    foreign.project_id = "not-owned".into();
    assert!(matches!(
        f.service
            .move_to_project("user_1", "moving", foreign, &f.manager())
            .await,
        Err(ConversationError::NotFoundReason { .. })
    ));
    assert_eq!(f.manager.inner.kill_count(), 0);
}

#[tokio::test]
async fn a_move_excludes_sends_and_other_moves_until_the_new_workspace_is_ready() {
    let f = MoveFixture::new().await;
    f.manager.hold.store(true, Ordering::SeqCst);
    let service = f.service.clone();
    let manager = f.manager();
    let request = f.request();
    let first = tokio::spawn(async move { service.move_to_project("user_1", "moving", request, &manager).await });
    f.manager.started.notified().await;
    assert!(matches!(
        f.service.runtime_state().try_claim_turn("moving", "new-turn"),
        Err(ConversationError::RuntimeRestarting { .. })
    ));
    assert!(matches!(
        f.service
            .move_to_project("user_1", "moving", f.request(), &f.manager())
            .await,
        Err(ConversationError::RuntimeRestarting { .. })
    ));
    f.manager.release.notify_one();
    first.await.unwrap().unwrap();
    assert!(!f.service.runtime_state().is_restarting("moving"));
}

#[tokio::test]
async fn disconnecting_the_http_request_does_not_abandon_a_move_halfway() {
    let f = MoveFixture::new().await;
    f.manager.hold.store(true, Ordering::SeqCst);
    let service = f.service.clone();
    let manager = f.manager();
    let request = f.request();
    let request_task =
        tokio::spawn(async move { service.move_to_project("user_1", "moving", request, &manager).await });
    f.manager.started.notified().await;
    request_task.abort();
    f.manager.release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), async {
        while f.service.runtime_state().is_restarting("moving") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        f.repo
            .get("user_1", "moving")
            .await
            .unwrap()
            .unwrap()
            .project_id
            .as_deref(),
        Some(f.target.as_str())
    );
}

#[tokio::test]
async fn a_session_the_agent_takes_along_stays_the_conversations_own() {
    let f = MoveFixture::new().await;
    f.anchor("ses-own").await;
    f.service
        .move_to_project("user_1", "moving", f.request(), &f.manager())
        .await
        .unwrap();
    assert_eq!(
        f.manager.built_anchors.lock().unwrap().as_slice(),
        [Some("ses-own".to_owned())]
    );
    assert_eq!(f.session_id().await.as_deref(), Some("ses-own"));
    assert!(f.extra().await.get("moved_handoff").is_none());
    assert!(f.manager.get_task("moving").is_some());
}

#[tokio::test]
async fn a_session_the_agent_will_not_take_along_is_left_behind_and_the_next_turn_gets_the_recent_rounds() {
    let f = MoveFixture::new().await;
    f.anchor("ses-own").await;
    f.manager.refuse_resume.store(true, Ordering::SeqCst);
    let moved = f
        .service
        .move_to_project("user_1", "moving", f.request(), &f.manager())
        .await
        .unwrap();
    assert_eq!(moved.project_id.as_deref(), Some(f.target.as_str()));
    // Tried on its own session, then started fresh in the new folder.
    assert_eq!(
        f.manager.built_anchors.lock().unwrap().as_slice(),
        [Some("ses-own".to_owned()), None]
    );
    // Left unanchored and stopped, for the next turn to open a fresh session.
    assert_eq!(f.session_id().await, None);
    assert!(f.manager.get_task("moving").is_none());
    assert_eq!(
        f.extra().await["moved_handoff"],
        json!({ "from": f.source, "to": f.destination })
    );

    let mut row = f.repo.get("user_1", "moving").await.unwrap().unwrap();
    let content = f
        .service
        .with_move_handoff("user_1", &mut row, "next-question", "What next?".into())
        .await;
    assert!(content.starts_with("<conversation-handoff>"), "{content}");
    assert!(content.contains("Remember earlier work"), "{content}");
    assert!(content.contains(&f.destination), "{content}");
    assert!(content.ends_with("</conversation-handoff>\n\nWhat next?"), "{content}");
    assert!(f.extra().await.get("moved_handoff").is_none());
    let tips = f
        .repo
        .list_messages_page(
            "user_1",
            "moving",
            &MessagePageParams {
                limit: 10,
                direction: MessagePageDirection::InitialLatest,
            },
        )
        .await
        .unwrap();
    assert!(
        tips.items
            .iter()
            .any(|m| m.r#type == "tips" && m.content.contains("moved_to_fresh_session"))
    );
    // Handed over once.
    let again = f
        .service
        .with_move_handoff("user_1", &mut row, "later", "And then?".into())
        .await;
    assert_eq!(again, "And then?");
}

#[tokio::test]
async fn an_agent_that_cannot_start_in_the_new_folder_at_all_keeps_the_conversation_and_its_session() {
    let f = MoveFixture::new().await;
    f.anchor("ses-own").await;
    f.manager.refuse_resume.store(true, Ordering::SeqCst);
    f.manager.fail.store(true, Ordering::SeqCst);
    let result = f
        .service
        .move_to_project("user_1", "moving", f.request(), &f.manager())
        .await;
    assert!(matches!(
        result,
        Err(ConversationError::AgentCannotStartInFolder { .. })
    ));
    assert_eq!(f.session_id().await.as_deref(), Some("ses-own"));
    let extra = f.extra().await;
    assert_eq!(extra["workspace"], f.source);
    assert!(extra.get("moved_handoff").is_none());
    assert!(f.manager.get_task("moving").is_none());
}

#[test]
fn a_move_handoff_keeps_the_latest_rounds_and_says_where_the_conversation_went() {
    use crate::role_thread::{Line, RoleThreadMark, Speaker};
    let line = |id: &str, speaker, text: &str| Line {
        mark: RoleThreadMark {
            created_at: 1,
            id: id.into(),
        },
        speaker,
        text: text.into(),
    };
    assert!(crate::service::project_move::render_move_handoff(&[], false, "/old", "/new").is_none());
    let lines = [
        line("1", Speaker::User, "first ask"),
        line("2", Speaker::Assistant, "first answer"),
        line("3", Speaker::User, "second ask"),
        line("4", Speaker::Assistant, "second answer"),
        line("5", Speaker::User, "third ask"),
        line("6", Speaker::Assistant, "third answer"),
    ];
    let handoff = crate::service::project_move::render_move_handoff(&lines, false, "/old", "/new").unwrap();
    assert_eq!(handoff.rounds, 2);
    assert!(handoff.text.contains("from the folder `/old` to `/new`"));
    let earlier = handoff.text.find("## Earlier in the conversation").unwrap();
    let latest = handoff.text.find("## The latest exchanges").unwrap();
    assert!(earlier < handoff.text.find("first ask").unwrap());
    assert!(latest < handoff.text.find("second ask").unwrap());
    assert!(!handoff.text.contains("is not shown"));
    let partial = crate::service::project_move::render_move_handoff(&lines, true, "/old", "/new").unwrap();
    assert!(
        partial
            .text
            .contains("(The earlier part of the conversation is not shown.)")
    );
}
