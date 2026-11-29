use std::path::{Path, PathBuf};

use aionui_db::init_database_memory;
use serde_json::json;
use sqlx::SqlitePool;

use super::*;
use crate::relocation::plan::{Plan, plan_move};
use crate::relocation::snapshot::fake::FakeProbe;

const USER: &str = "system_default_user";

async fn conversation(pool: &SqlitePool, id: &str, extra: Value, project: Option<&str>, folder: Option<&str>) {
    sqlx::query(
        "INSERT INTO conversations (id, user_id, name, type, extra, created_at, updated_at, project_id, folder_id) \
         VALUES (?, ?, ?, 'acp', ?, 1, 7, ?, ?)",
    )
    .bind(id)
    .bind(USER)
    .bind(format!("chat {id}"))
    .bind(extra.to_string())
    .bind(project)
    .bind(folder)
    .execute(pool)
    .await
    .unwrap();
}

async fn project(pool: &SqlitePool, project_id: &str, name: &str, folder_id: &str, path: &str) {
    let uri = canonical::to_file_uri(Path::new(path)).unwrap();
    let canonical = canonical::canonicalize(&uri).unwrap().as_str().to_owned();
    sqlx::query(
        "INSERT INTO folders (folder_id, resource_uri, resource_canonical, created_at, updated_at) VALUES (?, ?, ?, 1, 1)",
    )
    .bind(folder_id)
    .bind(uri)
    .bind(canonical)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO projects (project_id, user_id, name, kind, created_at, updated_at) VALUES (?, ?, ?, 'standard', 1, 1)",
    )
    .bind(project_id)
    .bind(USER)
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO project_explorer (pe_id, project_id, owner_user_id, folder_id, role, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'workspace', 1, 1)",
    )
    .bind(format!("pe-{project_id}"))
    .bind(project_id)
    .bind(USER)
    .bind(folder_id)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed(pool: &SqlitePool) {
    project(pool, "p1", "shop", "f1", "/h/Desktop/shop").await;
    conversation(
        pool,
        "a",
        json!({ "workspace": "/h/Desktop/shop", "backend": "claude" }),
        Some("p1"),
        Some("f1"),
    )
    .await;
    conversation(
        pool,
        "b",
        json!({ "workspace": "/h/Desktop/shop/intel/", "backend": "codex", "teamId": "t1" }),
        None,
        None,
    )
    .await;
    conversation(pool, "c", json!({ "workspace": "/h/Desktop/shopping" }), None, None).await;
    // Folders the app made, which are never offered for a move.
    conversation(
        pool,
        "d1",
        json!({ "workspace": "/h/Desktop/hermes-temp-d1" }),
        None,
        None,
    )
    .await;
    conversation(pool, "d2", json!({ "workspace": "/data/conversations/x" }), None, None).await;
    sqlx::query("INSERT INTO acp_session (conversation_id, agent_source, agent_id, session_id) VALUES ('a', 'builtin', 'claude', 'sid-a')")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO teams (id, user_id, name, workspace, created_at, updated_at, project_id, folder_id) \
         VALUES ('t1', ?, 'crew', '/h/Desktop/shop', 1, 1, 'p1', 'f1')",
    )
    .bind(USER)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO cron_jobs (id, name, schedule_kind, schedule_value, payload_message, execution_mode, agent_config, \
         conversation_id, created_by, created_at, updated_at, user_id) \
         VALUES ('j1', 'daily', 'cron', '0 9 * * *', 'go', 'new_conversation', ?, 'a', 'user', 1, 1, ?)",
    )
    .bind(json!({ "workspace": "/h/Desktop/shop/intel", "backend": "codex" }).to_string())
    .bind(USER)
    .execute(pool)
    .await
    .unwrap();
}

fn plan(snapshot: &Snapshot, probe: &FakeProbe, to: &str) -> Plan {
    plan_move(snapshot, probe, Path::new("/h/Desktop/shop"), Path::new(to), &|_| false)
}

async fn workspace_of(pool: &SqlitePool, id: &str) -> (String, Option<String>, Option<String>, i64) {
    sqlx::query_as(
        "SELECT json_extract(extra, '$.workspace'), project_id, folder_id, updated_at FROM conversations WHERE id = ?",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn the_snapshot_holds_what_the_user_chose_and_how_it_runs() {
    let db = init_database_memory().await.unwrap();
    let pool = db.pool();
    seed(pool).await;
    let snapshot = load_snapshot(pool, USER, &[PathBuf::from("/data")]).await.unwrap();

    let ids: Vec<_> = snapshot.conversations.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, ["a", "b", "c"]);
    let a = &snapshot.conversations[0];
    assert!(a.claude);
    assert_eq!(a.session_id.as_deref(), Some("sid-a"));
    let b = &snapshot.conversations[1];
    assert_eq!(b.workspace, PathBuf::from("/h/Desktop/shop/intel"));
    assert_eq!(b.raw_workspace, "/h/Desktop/shop/intel/");
    assert_eq!(b.team_id.as_deref(), Some("t1"));
    assert_eq!(snapshot.conversations[2].engine, "acp");
    assert_eq!(snapshot.teams[0].folder_id.as_deref(), Some("f1"));
    assert_eq!(snapshot.cron_jobs[0].workspace, PathBuf::from("/h/Desktop/shop/intel"));
    let folder = &snapshot.folders[0];
    assert_eq!(folder.path, PathBuf::from("/h/Desktop/shop"));
    assert_eq!(folder.workspace_of.as_ref().unwrap().name, "shop");
}

#[test]
fn a_protocol_only_runtime_is_named_after_its_agent() {
    let agents = BTreeMap::from([
        ("dsh1".to_owned(), (Some("dsh".to_owned()), Some("DSH".to_owned()))),
        ("x".to_owned(), (None, Some("Nanobot".to_owned()))),
    ]);
    let engine = |extra: Value| engine_of(&extra, "acp", &agents);
    assert_eq!(engine(json!({ "backend": "claude", "agent_id": "dsh1" })), "claude");
    assert_eq!(engine(json!({ "backend": "acp", "agent_id": "dsh1" })), "dsh");
    assert_eq!(engine(json!({ "backend": "acp", "agent_id": "x" })), "Nanobot");
    assert_eq!(engine(json!({ "agent_name": "Helper" })), "Helper");
    assert_eq!(engine_of(&json!({}), "antigravity", &agents), "antigravity");
}

#[tokio::test]
async fn a_move_rewrites_every_record_and_keeps_the_sidebar_order() {
    let db = init_database_memory().await.unwrap();
    let pool = db.pool();
    seed(pool).await;
    let snapshot = load_snapshot(pool, USER, &[]).await.unwrap();
    let plan = plan(
        &snapshot,
        &FakeProbe::with_dirs(&["/h/Developer/store"]),
        "/h/Developer/store",
    );
    let written = apply_plan(pool, USER, &plan).await.unwrap();
    assert_eq!(
        written,
        Written {
            conversations: 2,
            teams: 1,
            cron_jobs: 1,
            folders_renamed: 1,
            folders_merged: 0,
            projects_renamed: 1,
            projects_retired: 0,
        }
    );

    assert_eq!(
        workspace_of(pool, "a").await,
        ("/h/Developer/store".into(), Some("p1".into()), Some("f1".into()), 7)
    );
    assert_eq!(workspace_of(pool, "b").await.0, "/h/Developer/store/intel");
    assert_eq!(workspace_of(pool, "c").await.0, "/h/Desktop/shopping");
    let team: String = sqlx::query_scalar("SELECT workspace FROM teams WHERE id = 't1'")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(team, "/h/Developer/store");
    let cron: String = sqlx::query_scalar("SELECT json_extract(agent_config, '$.workspace') FROM cron_jobs")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(cron, "/h/Developer/store/intel");
    let (uri, name): (String, String) = sqlx::query_as(
        "SELECT f.resource_uri, p.name FROM folders f, projects p WHERE f.folder_id = 'f1' AND p.project_id = 'p1'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((uri.as_str(), name.as_str()), ("file:///h/Developer/store", "store"));
}

#[tokio::test]
async fn a_move_onto_a_project_folds_the_old_one_into_it() {
    let db = init_database_memory().await.unwrap();
    let pool = db.pool();
    seed(pool).await;
    project(pool, "p2", "shop", "f2", "/h/Developer/shop").await;
    let snapshot = load_snapshot(pool, USER, &[]).await.unwrap();
    let plan = plan(
        &snapshot,
        &FakeProbe::with_dirs(&["/h/Developer/shop"]),
        "/h/Developer/shop",
    );
    let written = apply_plan(pool, USER, &plan).await.unwrap();
    assert_eq!((written.folders_merged, written.projects_retired), (1, 1));

    assert_eq!(
        workspace_of(pool, "a").await,
        ("/h/Developer/shop".into(), Some("p2".into()), Some("f2".into()), 7)
    );
    let team: (Option<String>, Option<String>) =
        sqlx::query_as("SELECT project_id, folder_id FROM teams WHERE id = 't1'")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(team, (Some("p2".into()), Some("f2".into())));
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM projects WHERE project_id = 'p1'")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    // The registration stays: folders are shared, and history may still name it.
    let folders: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM folders")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(folders, 2);
}

#[tokio::test]
async fn a_record_changed_after_planning_rolls_the_move_back() {
    let db = init_database_memory().await.unwrap();
    let pool = db.pool();
    seed(pool).await;
    let snapshot = load_snapshot(pool, USER, &[]).await.unwrap();
    let plan = plan(
        &snapshot,
        &FakeProbe::with_dirs(&["/h/Developer/shop"]),
        "/h/Developer/shop",
    );
    sqlx::query("UPDATE cron_jobs SET agent_config = json_set(agent_config, '$.workspace', '/elsewhere')")
        .execute(pool)
        .await
        .unwrap();

    match apply_plan(pool, USER, &plan).await {
        Err(ApplyError::Stale { kind, id }) => assert_eq!((kind, id.as_str()), ("cron job", "j1")),
        other => panic!("expected a stale plan, got {other:?}"),
    }
    assert_eq!(workspace_of(pool, "a").await.0, "/h/Desktop/shop");
    let team: String = sqlx::query_scalar("SELECT workspace FROM teams WHERE id = 't1'")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(team, "/h/Desktop/shop");
}
