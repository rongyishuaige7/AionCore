//! Reading every record that names a folder, and writing a planned move back
//! in one transaction. Each write lands only while its record still says what
//! the plan saw, so a record changed in between rolls the whole move back.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use aionui_common::now_ms;
use aionui_conversation::session_mentions::team_id_from_extra_str;
use aionui_project::canonical;
use serde::Serialize;
use serde_json::Value;
use sqlx::{Row, SqlitePool};

use super::paths::{is_scratch_folder, is_within, normalize};
use super::plan::{FolderAction, Plan};
use super::snapshot::{ConversationRef, CronRef, FolderRef, ProjectRef, Snapshot, TeamRef};

/// Runtimes that name only the protocol an agent speaks, not its engine.
const GENERIC_RUNTIMES: &[&str] = &["", "acp", "custom"];

/// Everything of `user_id`'s that names a folder the user chose. Scratch
/// folders the app made for one conversation or team, and anything inside
/// `managed` (the app's own data folders), are left out.
pub(crate) async fn load_snapshot(
    pool: &SqlitePool,
    user_id: &str,
    managed: &[PathBuf],
) -> Result<Snapshot, sqlx::Error> {
    let chosen =
        |path: &Path, owner: &str| !is_scratch_folder(path, owner) && !managed.iter().any(|root| is_within(path, root));
    let agents = load_agents(pool).await?;

    let mut conversations = Vec::new();
    let rows = sqlx::query(
        "SELECT c.id, c.name, c.type, c.extra, c.archived_at, c.updated_at, c.project_id, c.folder_id, \
         s.session_id FROM conversations c LEFT JOIN acp_session s ON s.conversation_id = c.id \
         WHERE c.user_id = ?",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    for row in rows {
        let id: String = row.try_get("id")?;
        let extra_text: String = row.try_get("extra")?;
        let Ok(extra) = serde_json::from_str::<Value>(&extra_text) else {
            continue;
        };
        let Some(raw) = extra.get("workspace").and_then(Value::as_str) else {
            continue;
        };
        let Some(workspace) = normalize(raw).filter(|path| chosen(path, &id)) else {
            continue;
        };
        let kind: String = row.try_get("type")?;
        let engine = engine_of(&extra, &kind, &agents);
        conversations.push(ConversationRef {
            name: row.try_get("name")?,
            raw_workspace: raw.to_owned(),
            workspace,
            claude: engine == "claude",
            engine,
            session_id: row
                .try_get::<Option<String>, _>("session_id")?
                .filter(|sid| !sid.is_empty()),
            archived: row.try_get::<Option<i64>, _>("archived_at")?.is_some(),
            team_id: team_id_from_extra_str(&extra_text),
            updated_at: row.try_get("updated_at")?,
            project_id: row.try_get("project_id")?,
            folder_id: row.try_get("folder_id")?,
            id,
        });
    }

    let mut teams = Vec::new();
    let rows =
        sqlx::query("SELECT id, name, workspace, archived_at, project_id, folder_id FROM teams WHERE user_id = ?")
            .bind(user_id)
            .fetch_all(pool)
            .await?;
    for row in rows {
        let id: String = row.try_get("id")?;
        let raw: String = row.try_get("workspace")?;
        let Some(workspace) = normalize(&raw).filter(|path| chosen(path, &id)) else {
            continue;
        };
        teams.push(TeamRef {
            name: row.try_get("name")?,
            raw_workspace: raw,
            workspace,
            archived: row.try_get::<Option<i64>, _>("archived_at")?.is_some(),
            project_id: row.try_get("project_id")?,
            folder_id: row.try_get("folder_id")?,
            id,
        });
    }

    let mut cron_jobs = Vec::new();
    let rows = sqlx::query(
        "SELECT id, name, enabled, agent_config FROM cron_jobs WHERE user_id = ? AND agent_config IS NOT NULL",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    for row in rows {
        let config: String = row.try_get("agent_config")?;
        let Ok(config) = serde_json::from_str::<Value>(&config) else {
            continue;
        };
        let Some(raw) = config.get("workspace").and_then(Value::as_str) else {
            continue;
        };
        let Some(workspace) = normalize(raw).filter(|path| chosen(path, "")) else {
            continue;
        };
        cron_jobs.push(CronRef {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            enabled: row.try_get::<i64, _>("enabled")? != 0,
            raw_workspace: raw.to_owned(),
            workspace,
        });
    }

    let mut workspace_of: BTreeMap<String, ProjectRef> = BTreeMap::new();
    let rows = sqlx::query(
        "SELECT pe.folder_id, p.project_id, p.name FROM project_explorer pe \
         JOIN projects p ON p.project_id = pe.project_id \
         WHERE pe.role = 'workspace' AND pe.owner_user_id = ? AND p.user_id = ?",
    )
    .bind(user_id)
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    for row in rows {
        workspace_of.insert(
            row.try_get("folder_id")?,
            ProjectRef {
                project_id: row.try_get("project_id")?,
                name: row.try_get("name")?,
            },
        );
    }
    let mut folders = Vec::new();
    for row in sqlx::query("SELECT folder_id, resource_uri, resource_canonical FROM folders")
        .fetch_all(pool)
        .await?
    {
        let uri: String = row.try_get("resource_uri")?;
        let Some(path) = canonical::uri_to_path(&uri)
            .ok()
            .and_then(|path| normalize(&path.to_string_lossy()))
        else {
            continue;
        };
        let folder_id: String = row.try_get("folder_id")?;
        folders.push(FolderRef {
            workspace_of: workspace_of.get(&folder_id).cloned(),
            folder_id,
            canonical: row.try_get("resource_canonical")?,
            path,
        });
    }

    Ok(Snapshot {
        conversations,
        teams,
        cron_jobs,
        folders,
    })
}

/// Every agent's `(backend, name)`, by id.
async fn load_agents(pool: &SqlitePool) -> Result<BTreeMap<String, (Option<String>, Option<String>)>, sqlx::Error> {
    let mut agents = BTreeMap::new();
    for row in sqlx::query("SELECT agent_id, backend, name FROM agent_metadata")
        .fetch_all(pool)
        .await?
    {
        agents.insert(
            row.try_get("agent_id")?,
            (row.try_get("backend")?, row.try_get("name")?),
        );
    }
    Ok(agents)
}

/// The engine a conversation runs on: its runtime, or for one that names only
/// the protocol, its agent's backend, else the agent's name.
fn engine_of(extra: &Value, kind: &str, agents: &BTreeMap<String, (Option<String>, Option<String>)>) -> String {
    let text = |key: &str| extra.get(key).and_then(Value::as_str).filter(|value| !value.is_empty());
    let runtime = text("backend").unwrap_or(kind);
    if !GENERIC_RUNTIMES.contains(&runtime) {
        return runtime.to_owned();
    }
    let agent = text("agent_id").and_then(|id| agents.get(id));
    agent
        .and_then(|(backend, _)| backend.as_deref())
        .filter(|backend| !GENERIC_RUNTIMES.contains(backend))
        .or_else(|| agent.and_then(|(_, name)| name.as_deref()))
        .or_else(|| text("agent_name"))
        .unwrap_or(runtime)
        .to_owned()
}

/// What a move wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Written {
    pub conversations: usize,
    pub teams: usize,
    pub cron_jobs: usize,
    pub folders_renamed: usize,
    pub folders_merged: usize,
    pub projects_renamed: usize,
    pub projects_retired: usize,
}

#[derive(Debug)]
pub(crate) enum ApplyError {
    /// A record no longer says what the plan saw; nothing was written.
    Stale {
        kind: &'static str,
        id: String,
    },
    Db(sqlx::Error),
}

impl From<sqlx::Error> for ApplyError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

/// A merged folder's target, and the projects its work leaves and joins.
struct Merge<'a> {
    into_folder_id: &'a str,
    from_project: Option<&'a ProjectRef>,
    into_project: Option<&'a ProjectRef>,
}

impl Merge<'_> {
    /// The folder and project a record bound to `folder_id` in `project_id` ends up in.
    fn rebind(merges: &BTreeMap<&str, Merge<'_>>, folder_id: Option<&str>, project_id: Option<&str>) -> Binding {
        let Some(merge) = folder_id.and_then(|id| merges.get(id)) else {
            return (folder_id.map(str::to_owned), project_id.map(str::to_owned));
        };
        let project = match (merge.from_project, merge.into_project) {
            (Some(from), Some(into)) if project_id == Some(from.project_id.as_str()) => Some(into.project_id.clone()),
            _ => project_id.map(str::to_owned),
        };
        (Some(merge.into_folder_id.to_owned()), project)
    }
}

type Binding = (Option<String>, Option<String>);

/// Write `plan` for `user_id`, all or nothing. The conversations' order in the
/// sidebar is kept: no `updated_at` changes on a moved conversation.
pub(crate) async fn apply_plan(pool: &SqlitePool, user_id: &str, plan: &Plan) -> Result<Written, ApplyError> {
    let now = now_ms();
    let merges: BTreeMap<&str, Merge<'_>> = plan
        .folders
        .iter()
        .filter_map(|folder| match &folder.action {
            FolderAction::Merge {
                into_folder_id,
                from_project,
                into_project_ref,
                ..
            } => Some((
                folder.folder_id.as_str(),
                Merge {
                    into_folder_id,
                    from_project: from_project.as_ref(),
                    into_project: into_project_ref.as_ref(),
                },
            )),
            FolderAction::Rename { .. } => None,
        })
        .collect();
    let stale = |kind: &'static str, id: &str| ApplyError::Stale {
        kind,
        id: id.to_owned(),
    };
    let mut written = Written::default();
    let mut tx = pool.begin().await?;

    for c in &plan.conversations {
        let (folder_id, project_id) = Merge::rebind(&merges, c.folder_id.as_deref(), c.project_id.as_deref());
        let done = sqlx::query(
            "UPDATE conversations SET extra = json_set(extra, '$.workspace', ?), folder_id = ?, project_id = ? \
             WHERE id = ? AND user_id = ? AND json_extract(extra, '$.workspace') = ?",
        )
        .bind(&c.to)
        .bind(folder_id)
        .bind(project_id)
        .bind(&c.id)
        .bind(user_id)
        .bind(&c.raw_from)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            return Err(stale("conversation", &c.id));
        }
        written.conversations += 1;
    }

    for t in &plan.teams {
        let (folder_id, project_id) = Merge::rebind(&merges, t.folder_id.as_deref(), t.project_id.as_deref());
        let done = sqlx::query(
            "UPDATE teams SET workspace = ?, folder_id = ?, project_id = ? \
             WHERE id = ? AND user_id = ? AND workspace = ?",
        )
        .bind(&t.to)
        .bind(folder_id)
        .bind(project_id)
        .bind(&t.id)
        .bind(user_id)
        .bind(&t.raw_from)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            return Err(stale("team", &t.id));
        }
        written.teams += 1;
    }

    for j in &plan.cron_jobs {
        let done = sqlx::query(
            "UPDATE cron_jobs SET agent_config = json_set(agent_config, '$.workspace', ?) \
             WHERE id = ? AND user_id = ? AND json_extract(agent_config, '$.workspace') = ?",
        )
        .bind(&j.to)
        .bind(&j.id)
        .bind(user_id)
        .bind(&j.raw_from)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            return Err(stale("cron job", &j.id));
        }
        written.cron_jobs += 1;
    }

    for folder in &plan.folders {
        match &folder.action {
            FolderAction::Rename { rename_project, .. } => {
                let done = sqlx::query(
                    "UPDATE folders SET resource_uri = ?, resource_canonical = ?, updated_at = ? \
                     WHERE folder_id = ? AND resource_canonical = ?",
                )
                .bind(&folder.new_uri)
                .bind(&folder.new_canonical)
                .bind(now)
                .bind(&folder.folder_id)
                .bind(&folder.canonical)
                .execute(&mut *tx)
                .await?;
                if done.rows_affected() == 0 {
                    return Err(stale("folder", &folder.folder_id));
                }
                written.folders_renamed += 1;
                let new_name = Path::new(&folder.to)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned());
                if let (Some(project), Some(new_name)) = (rename_project, new_name) {
                    let done = sqlx::query(
                        "UPDATE projects SET name = ?, updated_at = ? WHERE project_id = ? AND user_id = ? AND name = ?",
                    )
                    .bind(new_name)
                    .bind(now)
                    .bind(&project.project_id)
                    .bind(user_id)
                    .bind(&project.name)
                    .execute(&mut *tx)
                    .await?;
                    written.projects_renamed += done.rows_affected() as usize;
                }
            }
            FolderAction::Merge {
                into_folder_id,
                from_project,
                into_project_ref,
                ..
            } => {
                written.folders_merged += 1;
                match (from_project, into_project_ref) {
                    // Its work joined the other project: drop the old one once nothing is left in it.
                    (Some(from), Some(_)) => {
                        let left: i64 = sqlx::query_scalar(
                            "SELECT (SELECT COUNT(*) FROM conversations WHERE project_id = ?1) \
                             + (SELECT COUNT(*) FROM teams WHERE project_id = ?1)",
                        )
                        .bind(&from.project_id)
                        .fetch_one(&mut *tx)
                        .await?;
                        if left == 0 {
                            sqlx::query("DELETE FROM project_explorer WHERE project_id = ? AND owner_user_id = ?")
                                .bind(&from.project_id)
                                .bind(user_id)
                                .execute(&mut *tx)
                                .await?;
                            let done = sqlx::query("DELETE FROM projects WHERE project_id = ? AND user_id = ?")
                                .bind(&from.project_id)
                                .bind(user_id)
                                .execute(&mut *tx)
                                .await?;
                            written.projects_retired += done.rows_affected() as usize;
                        }
                    }
                    // The new place is registered but no project's workspace: the project moves onto it.
                    (Some(from), None) => {
                        sqlx::query(
                            "UPDATE project_explorer SET folder_id = ?1, updated_at = ?2 \
                             WHERE project_id = ?3 AND folder_id = ?4 AND owner_user_id = ?5 \
                             AND NOT EXISTS (SELECT 1 FROM project_explorer o WHERE o.project_id = ?3 AND o.folder_id = ?1)",
                        )
                        .bind(into_folder_id)
                        .bind(now)
                        .bind(&from.project_id)
                        .bind(&folder.folder_id)
                        .bind(user_id)
                        .execute(&mut *tx)
                        .await?;
                    }
                    (None, _) => {}
                }
            }
        }
    }

    tx.commit().await?;
    Ok(written)
}

#[cfg(test)]
#[path = "store_test.rs"]
mod tests;
