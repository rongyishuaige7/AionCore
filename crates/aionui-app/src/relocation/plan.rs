//! What moving one folder reaches, and what stands in the way. The plan is
//! shown before anything is written, and its fingerprint is handed back with
//! the go-ahead so a move is never carried out against records that changed
//! after the user looked.

use std::path::Path;

use aionui_project::canonical;
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::paths::{is_within, rebase};
use super::snapshot::{PathState, Probe, ProjectRef, Snapshot};

/// Why a move cannot go ahead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Blocker {
    /// The new place is the old one.
    SamePath,
    /// The new place lies inside the folder being moved.
    TargetInsideSource,
    /// The filesystem root, which holds everything, cannot be moved.
    SourceIsRoot,
    TargetMissing,
    TargetNotDirectory,
    /// Nothing the app keeps names the folder.
    NothingToMove,
    /// A conversation is answering or waiting on the user.
    Busy,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ConversationMove {
    pub id: String,
    pub name: String,
    pub engine: String,
    pub archived: bool,
    pub team_id: Option<String>,
    pub updated_at: i64,
    pub from: String,
    pub to: String,
    /// The folder is already there at the new place.
    pub target_exists: bool,
    pub busy: bool,
    /// Has Claude Code session records to carry along.
    pub claude_session: bool,
    #[serde(skip)]
    pub raw_from: String,
    #[serde(skip)]
    pub session_id: Option<String>,
    #[serde(skip)]
    pub claude: bool,
    #[serde(skip)]
    pub project_id: Option<String>,
    #[serde(skip)]
    pub folder_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct TeamMove {
    pub id: String,
    pub name: String,
    pub archived: bool,
    pub from: String,
    pub to: String,
    pub target_exists: bool,
    #[serde(skip)]
    pub raw_from: String,
    #[serde(skip)]
    pub project_id: Option<String>,
    #[serde(skip)]
    pub folder_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct CronMove {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub from: String,
    pub to: String,
    pub target_exists: bool,
    #[serde(skip)]
    pub raw_from: String,
}

/// What becomes of a registered folder.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum FolderAction {
    /// Points at the new place; its project keeps its identity, and a name
    /// that was the old folder's name follows the new one.
    Rename {
        project: Option<String>,
        #[serde(skip)]
        rename_project: Option<ProjectRef>,
    },
    /// The new place is registered already, so what lived in this folder
    /// joins that one, and its project.
    Merge {
        into_project: Option<String>,
        /// The old project is left with nothing and is removed with the move.
        retires_project: bool,
        #[serde(skip)]
        into_folder_id: String,
        #[serde(skip)]
        from_project: Option<ProjectRef>,
        #[serde(skip)]
        into_project_ref: Option<ProjectRef>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct FolderMove {
    pub folder_id: String,
    pub from: String,
    pub to: String,
    pub action: FolderAction,
    /// The registration as it stands: a rename only lands while it still says this.
    #[serde(skip)]
    pub canonical: String,
    #[serde(skip)]
    pub new_uri: String,
    #[serde(skip)]
    pub new_canonical: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Plan {
    pub from: String,
    pub to: String,
    pub target: PathState,
    pub target_cloud_zone: Option<String>,
    pub fingerprint: String,
    pub conversations: Vec<ConversationMove>,
    pub teams: Vec<TeamMove>,
    pub cron_jobs: Vec<CronMove>,
    pub folders: Vec<FolderMove>,
    pub blockers: Vec<Blocker>,
}

impl Plan {
    pub(crate) fn conversation_ids(&self) -> Vec<String> {
        self.conversations.iter().map(|c| c.id.clone()).collect()
    }
}

/// Plan moving `from` to `to` (both already normalized). `busy` says whether a
/// conversation is mid-turn.
pub(crate) fn plan_move(
    snapshot: &Snapshot,
    probe: &dyn Probe,
    from: &Path,
    to: &Path,
    busy: &dyn Fn(&str) -> bool,
) -> Plan {
    let target = probe.state(to);
    let landing = |path: &Path| rebase(path, from, to).unwrap_or_else(|| to.to_path_buf());
    let exists = |path: &Path| probe.state(path) == PathState::Present;
    let text = |path: &Path| path.to_string_lossy().into_owned();

    let conversations: Vec<ConversationMove> = snapshot
        .conversations
        .iter()
        .filter(|c| is_within(&c.workspace, from))
        .map(|c| {
            let new = landing(&c.workspace);
            ConversationMove {
                id: c.id.clone(),
                name: c.name.clone(),
                engine: c.engine.clone(),
                archived: c.archived,
                team_id: c.team_id.clone(),
                updated_at: c.updated_at,
                from: text(&c.workspace),
                to: text(&new),
                target_exists: exists(&new),
                busy: busy(&c.id),
                claude_session: c.claude && c.session_id.is_some(),
                raw_from: c.raw_workspace.clone(),
                session_id: c.session_id.clone(),
                claude: c.claude,
                project_id: c.project_id.clone(),
                folder_id: c.folder_id.clone(),
            }
        })
        .collect();
    let teams: Vec<TeamMove> = snapshot
        .teams
        .iter()
        .filter(|t| is_within(&t.workspace, from))
        .map(|t| {
            let new = landing(&t.workspace);
            TeamMove {
                id: t.id.clone(),
                name: t.name.clone(),
                archived: t.archived,
                from: text(&t.workspace),
                to: text(&new),
                target_exists: exists(&new),
                raw_from: t.raw_workspace.clone(),
                project_id: t.project_id.clone(),
                folder_id: t.folder_id.clone(),
            }
        })
        .collect();
    let cron_jobs: Vec<CronMove> = snapshot
        .cron_jobs
        .iter()
        .filter(|j| is_within(&j.workspace, from))
        .map(|j| {
            let new = landing(&j.workspace);
            CronMove {
                id: j.id.clone(),
                name: j.name.clone(),
                enabled: j.enabled,
                from: text(&j.workspace),
                to: text(&new),
                target_exists: exists(&new),
                raw_from: j.raw_workspace.clone(),
            }
        })
        .collect();
    let folders = plan_folders(snapshot, from, to);

    let mut blockers = Vec::new();
    if from.parent().is_none() {
        blockers.push(Blocker::SourceIsRoot);
    }
    if from == to {
        blockers.push(Blocker::SamePath);
    } else if is_within(to, from) {
        blockers.push(Blocker::TargetInsideSource);
    }
    match target {
        PathState::Present => {}
        PathState::Missing => blockers.push(Blocker::TargetMissing),
        PathState::NotDirectory => blockers.push(Blocker::TargetNotDirectory),
    }
    if conversations.is_empty() && teams.is_empty() && cron_jobs.is_empty() {
        blockers.push(Blocker::NothingToMove);
    }
    if conversations.iter().any(|c| c.busy) {
        blockers.push(Blocker::Busy);
    }

    let mut plan = Plan {
        from: text(from),
        to: text(to),
        target,
        target_cloud_zone: probe.cloud_zone(to).map(|zone| text(&zone)),
        fingerprint: String::new(),
        conversations,
        teams,
        cron_jobs,
        folders,
        blockers,
    };
    plan.fingerprint = fingerprint(&plan);
    plan
}

fn plan_folders(snapshot: &Snapshot, from: &Path, to: &Path) -> Vec<FolderMove> {
    snapshot
        .folders
        .iter()
        .filter(|folder| is_within(&folder.path, from))
        .filter_map(|folder| {
            let new_path = rebase(&folder.path, from, to)?;
            let new_uri = canonical::to_file_uri(&new_path).ok()?;
            let new_canonical = canonical::canonicalize(&new_uri).ok()?.as_str().to_owned();
            let existing = snapshot
                .folders
                .iter()
                .find(|other| other.folder_id != folder.folder_id && other.canonical == new_canonical);
            let action = match existing {
                Some(into) => FolderAction::Merge {
                    into_project: into.workspace_of.as_ref().map(|p| p.name.clone()),
                    retires_project: into.workspace_of.is_some()
                        && folder
                            .workspace_of
                            .as_ref()
                            .is_some_and(|project| !kept_outside(snapshot, from, &project.project_id)),
                    into_folder_id: into.folder_id.clone(),
                    from_project: folder.workspace_of.clone(),
                    into_project_ref: into.workspace_of.clone(),
                },
                None => {
                    let old_name = folder.path.file_name().map(|n| n.to_string_lossy().into_owned());
                    let rename_project = folder
                        .workspace_of
                        .as_ref()
                        .filter(|project| Some(&project.name) == old_name.as_ref())
                        .filter(|_| new_path.file_name() != folder.path.file_name())
                        .cloned();
                    FolderAction::Rename {
                        project: folder.workspace_of.as_ref().map(|p| p.name.clone()),
                        rename_project,
                    }
                }
            };
            Some(FolderMove {
                folder_id: folder.folder_id.clone(),
                from: folder.path.to_string_lossy().into_owned(),
                to: new_path.to_string_lossy().into_owned(),
                action,
                canonical: folder.canonical.clone(),
                new_uri,
                new_canonical,
            })
        })
        .collect()
}

/// Whether a project still holds work the move does not reach.
fn kept_outside(snapshot: &Snapshot, from: &Path, project_id: &str) -> bool {
    let outside = |project: &Option<String>, workspace: &Path| {
        project.as_deref() == Some(project_id) && !is_within(workspace, from)
    };
    snapshot
        .conversations
        .iter()
        .any(|c| outside(&c.project_id, &c.workspace))
        || snapshot.teams.iter().any(|t| outside(&t.project_id, &t.workspace))
}

/// A digest of everything the plan would write, as it stands now.
fn fingerprint(plan: &Plan) -> String {
    let mut hasher = Sha256::new();
    let mut line = |parts: &[&str]| {
        for part in parts {
            hasher.update(part.as_bytes());
            hasher.update([0]);
        }
        hasher.update([b'\n']);
    };
    line(&["move", &plan.from, &plan.to]);
    for c in &plan.conversations {
        line(&["conversation", &c.id, &c.raw_from]);
    }
    for t in &plan.teams {
        line(&["team", &t.id, &t.raw_from]);
    }
    for j in &plan.cron_jobs {
        line(&["cron", &j.id, &j.raw_from]);
    }
    for f in &plan.folders {
        let into = match &f.action {
            FolderAction::Rename { .. } => "",
            FolderAction::Merge { into_folder_id, .. } => into_folder_id.as_str(),
        };
        line(&["folder", &f.folder_id, &f.from, into]);
    }
    let digest = hasher.finalize();
    digest.iter().take(12).map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::relocation::snapshot::fake::{FakeProbe, conversation};
    use crate::relocation::snapshot::{CronRef, FolderRef, TeamRef};

    fn folder(id: &str, path: &str, project: Option<(&str, &str)>) -> FolderRef {
        let uri = canonical::to_file_uri(Path::new(path)).unwrap();
        FolderRef {
            folder_id: id.into(),
            canonical: canonical::canonicalize(&uri).unwrap().as_str().to_owned(),
            path: PathBuf::from(path),
            workspace_of: project.map(|(project_id, name)| ProjectRef {
                project_id: project_id.into(),
                name: name.into(),
            }),
        }
    }

    fn snapshot() -> Snapshot {
        Snapshot {
            conversations: vec![
                conversation("a", "/h/Desktop/shop", "antigravity", 1),
                conversation("b", "/h/Desktop/shop/intel", "claude", 2),
                conversation("c", "/h/Desktop/shopping", "codex", 3),
            ],
            teams: vec![TeamRef {
                id: "t".into(),
                name: "team".into(),
                raw_workspace: "/h/Desktop/shop/".into(),
                workspace: PathBuf::from("/h/Desktop/shop"),
                archived: false,
                project_id: Some("p1".into()),
                folder_id: Some("f1".into()),
            }],
            cron_jobs: vec![CronRef {
                id: "j".into(),
                name: "daily".into(),
                enabled: true,
                raw_workspace: "/h/Desktop/shop/intel".into(),
                workspace: PathBuf::from("/h/Desktop/shop/intel"),
            }],
            folders: vec![
                folder("f1", "/h/Desktop/shop", Some(("p1", "shop"))),
                folder("f2", "/h/Desktop/shop/intel", Some(("p2", "intel"))),
                folder("f9", "/h/Desktop/shopping", Some(("p9", "shopping"))),
            ],
        }
    }

    fn idle(_: &str) -> bool {
        false
    }

    #[test]
    fn a_move_carries_the_folder_and_everything_inside_it() {
        let probe = FakeProbe::with_dirs(&["/h/Developer/shop", "/h/Developer/shop/intel"]);
        let plan = plan_move(
            &snapshot(),
            &probe,
            Path::new("/h/Desktop/shop"),
            Path::new("/h/Developer/shop"),
            &idle,
        );
        assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
        let moved: Vec<_> = plan
            .conversations
            .iter()
            .map(|c| (c.id.as_str(), c.to.as_str()))
            .collect();
        assert_eq!(moved, [("a", "/h/Developer/shop"), ("b", "/h/Developer/shop/intel")]);
        assert!(plan.conversations[1].claude_session);
        assert_eq!(plan.teams[0].raw_from, "/h/Desktop/shop/");
        assert_eq!(plan.cron_jobs[0].to, "/h/Developer/shop/intel");
        let folders: Vec<_> = plan.folders.iter().map(|f| f.folder_id.as_str()).collect();
        assert_eq!(folders, ["f1", "f2"]);
        assert!(matches!(
            plan.folders[0].action,
            FolderAction::Rename {
                rename_project: None,
                ..
            }
        ));
    }

    #[test]
    fn a_new_place_already_registered_is_joined() {
        let mut snap = snapshot();
        snap.folders
            .push(folder("f5", "/h/Developer/shop", Some(("p5", "shop"))));
        let probe = FakeProbe::with_dirs(&["/h/Developer/shop", "/h/Developer/shop/intel"]);
        let plan = plan_move(
            &snap,
            &probe,
            Path::new("/h/Desktop/shop"),
            Path::new("/h/Developer/shop"),
            &idle,
        );
        match &plan.folders[0].action {
            FolderAction::Merge {
                into_folder_id,
                into_project_ref,
                from_project,
                ..
            } => {
                assert_eq!(into_folder_id, "f5");
                assert!(matches!(
                    plan.folders[0].action,
                    FolderAction::Merge {
                        retires_project: true,
                        ..
                    }
                ));
                assert_eq!(into_project_ref.as_ref().unwrap().project_id, "p5");
                assert_eq!(from_project.as_ref().unwrap().project_id, "p1");
            }
            other => panic!("expected a merge, got {other:?}"),
        }
    }

    #[test]
    fn a_project_named_after_its_folder_follows_a_new_name() {
        let probe = FakeProbe::with_dirs(&["/h/Developer/store"]);
        let plan = plan_move(
            &snapshot(),
            &probe,
            Path::new("/h/Desktop/shop"),
            Path::new("/h/Developer/store"),
            &idle,
        );
        match &plan.folders[0].action {
            FolderAction::Rename { rename_project, .. } => {
                assert_eq!(rename_project.as_ref().unwrap().project_id, "p1");
            }
            other => panic!("expected a rename, got {other:?}"),
        }
        // Inside the moved folder, a subfolder the new place lacks is flagged.
        assert!(!plan.conversations[1].target_exists);
    }

    #[test]
    fn what_stands_in_the_way_is_named() {
        let snap = snapshot();
        let probe = FakeProbe::with_dirs(&["/h/Desktop/shop"]);
        let from = Path::new("/h/Desktop/shop");
        let same = plan_move(&snap, &probe, from, from, &idle);
        assert!(same.blockers.contains(&Blocker::SamePath));
        let inside = plan_move(&snap, &probe, from, Path::new("/h/Desktop/shop/sub"), &idle);
        assert!(inside.blockers.contains(&Blocker::TargetInsideSource));
        assert!(inside.blockers.contains(&Blocker::TargetMissing));
        let nothing = plan_move(&snap, &probe, Path::new("/h/Elsewhere"), from, &idle);
        assert!(nothing.blockers.contains(&Blocker::NothingToMove));
        let busy = plan_move(
            &snap,
            &FakeProbe::with_dirs(&["/h/Developer/shop"]),
            from,
            Path::new("/h/Developer/shop"),
            &|id| id == "b",
        );
        assert_eq!(busy.blockers, [Blocker::Busy]);
        assert!(busy.conversations[1].busy);
    }

    #[test]
    fn the_fingerprint_changes_with_what_would_be_written() {
        let probe = FakeProbe::with_dirs(&["/h/Developer/shop"]);
        let from = Path::new("/h/Desktop/shop");
        let to = Path::new("/h/Developer/shop");
        let before = plan_move(&snapshot(), &probe, from, to, &idle).fingerprint;
        assert_eq!(before, plan_move(&snapshot(), &probe, from, to, &idle).fingerprint);
        let mut snap = snapshot();
        snap.conversations
            .push(conversation("z", "/h/Desktop/shop", "codex", 9));
        assert_ne!(before, plan_move(&snap, &probe, from, to, &idle).fingerprint);
    }
}
