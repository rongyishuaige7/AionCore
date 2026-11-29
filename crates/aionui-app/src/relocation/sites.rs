//! The folders the app has work in: every folder a conversation, team or
//! scheduled task names, with a folder that holds others shown as their root.
//! Each says what is there on disk, whether a sync service keeps it, how much
//! work a move would carry, and where it may already have been copied to.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::paths::is_within;
use super::snapshot::{PathState, Probe, Snapshot};

/// Where a user's projects usually live, tried after the parents of folders
/// already in use.
const PROJECT_HOMES: &[&str] = &[
    "Developer",
    "Github",
    "GitHub",
    "Projects",
    "Code",
    "code",
    "src",
    "workspace",
    "Workspace",
];

#[derive(Debug, Clone, Serialize)]
pub(crate) struct EngineCount {
    pub key: String,
    pub count: usize,
}

/// A folder the move could land in, found by the folder's name.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Suggestion {
    pub path: String,
    /// Already holds work of its own, so the move joins it.
    pub occupied: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Site {
    pub path: String,
    pub state: PathState,
    /// The synced folder it lies in.
    pub cloud_zone: Option<String>,
    pub project_name: Option<String>,
    /// Everything below counts the folder and what lies inside it.
    pub conversations: usize,
    pub archived: usize,
    pub engines: Vec<EngineCount>,
    pub teams: usize,
    pub cron_jobs: usize,
    pub cron_enabled: usize,
    pub claude_sessions: usize,
    pub last_active_at: Option<i64>,
    pub suggestion: Option<Suggestion>,
    /// Folders in use inside this one (only on a root).
    pub children: Vec<Site>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SitesResponse {
    pub home: String,
    pub sites: Vec<Site>,
}

/// Every folder in use, roots first by latest activity.
pub(crate) fn list_sites(snapshot: &Snapshot, probe: &dyn Probe, home: &Path) -> Vec<Site> {
    let paths: BTreeSet<&Path> = snapshot
        .conversations
        .iter()
        .map(|c| c.workspace.as_path())
        .chain(snapshot.teams.iter().map(|t| t.workspace.as_path()))
        .chain(snapshot.cron_jobs.iter().map(|j| j.workspace.as_path()))
        .collect();
    let roots: Vec<&Path> = paths
        .iter()
        .copied()
        .filter(|path| !paths.iter().any(|other| other != path && is_within(path, other)))
        .collect();

    let bases = suggestion_bases(snapshot, probe, home);
    let mut sites: Vec<Site> = roots
        .into_iter()
        .map(|root| {
            let mut site = tally(snapshot, probe, root);
            site.children = paths
                .iter()
                .filter(|path| **path != root && is_within(path, root))
                .map(|path| tally(snapshot, probe, path))
                .collect();
            if site.state != PathState::Present || site.cloud_zone.is_some() {
                site.suggestion = suggest(root, probe, &bases, &paths);
            }
            site
        })
        .collect();
    sites.sort_by(|a, b| {
        b.last_active_at
            .cmp(&a.last_active_at)
            .then_with(|| a.path.cmp(&b.path))
    });
    sites
}

fn tally(snapshot: &Snapshot, probe: &dyn Probe, site: &Path) -> Site {
    let mut engines: BTreeMap<&str, usize> = BTreeMap::new();
    let mut conversations = 0;
    let mut archived = 0;
    let mut claude_sessions = 0;
    let mut last_active_at = None;
    for conversation in snapshot.conversations.iter().filter(|c| is_within(&c.workspace, site)) {
        *engines.entry(conversation.engine.as_str()).or_default() += 1;
        if conversation.archived {
            archived += 1;
        } else {
            conversations += 1;
        }
        if conversation.claude && conversation.session_id.is_some() {
            claude_sessions += 1;
        }
        last_active_at = last_active_at.max(Some(conversation.updated_at));
    }
    let mut engines: Vec<EngineCount> = engines
        .into_iter()
        .map(|(key, count)| EngineCount {
            key: key.to_owned(),
            count,
        })
        .collect();
    engines.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.key.cmp(&b.key)));
    let cron: Vec<_> = snapshot
        .cron_jobs
        .iter()
        .filter(|job| is_within(&job.workspace, site))
        .collect();
    Site {
        path: site.to_string_lossy().into_owned(),
        state: probe.state(site),
        cloud_zone: probe.cloud_zone(site).map(|zone| zone.to_string_lossy().into_owned()),
        project_name: snapshot
            .folders
            .iter()
            .find(|folder| folder.path == site)
            .and_then(|folder| folder.workspace_of.as_ref())
            .map(|project| project.name.clone()),
        conversations,
        archived,
        engines,
        teams: snapshot
            .teams
            .iter()
            .filter(|team| is_within(&team.workspace, site))
            .count(),
        cron_jobs: cron.len(),
        cron_enabled: cron.iter().filter(|job| job.enabled).count(),
        claude_sessions,
        last_active_at,
        suggestion: None,
        children: Vec::new(),
    }
}

/// Folders a moved project is looked for in: the parents of folders already
/// in use outside any synced folder (busiest first), the usual project homes,
/// then home itself.
fn suggestion_bases(snapshot: &Snapshot, probe: &dyn Probe, home: &Path) -> Vec<PathBuf> {
    let mut activity: BTreeMap<PathBuf, i64> = BTreeMap::new();
    for conversation in &snapshot.conversations {
        let Some(parent) = conversation.workspace.parent() else {
            continue;
        };
        if parent == home || !is_within(parent, home) || probe.cloud_zone(&conversation.workspace).is_some() {
            continue;
        }
        let latest = activity.entry(parent.to_path_buf()).or_default();
        *latest = (*latest).max(conversation.updated_at);
    }
    let mut used: Vec<(PathBuf, i64)> = activity.into_iter().collect();
    used.sort_by_key(|(_, latest)| std::cmp::Reverse(*latest));
    let mut bases: Vec<PathBuf> = Vec::new();
    for base in used
        .into_iter()
        .map(|(path, _)| path)
        .chain(PROJECT_HOMES.iter().map(|name| home.join(name)))
        .chain(std::iter::once(home.to_path_buf()))
    {
        if !bases.contains(&base) {
            bases.push(base);
        }
    }
    bases
}

/// The first copy of `site` found under a base: by its path inside its synced
/// folder (`Desktop/a/b` → `<base>/a/b`), then by its name alone.
fn suggest(site: &Path, probe: &dyn Probe, bases: &[PathBuf], in_use: &BTreeSet<&Path>) -> Option<Suggestion> {
    let name = site.file_name()?;
    let inner = probe
        .cloud_zone(site)
        .and_then(|zone| site.strip_prefix(&zone).ok().map(Path::to_path_buf))
        .filter(|inner| inner.components().count() > 1);
    bases
        .iter()
        .flat_map(|base| inner.iter().map(|inner| base.join(inner)).chain([base.join(name)]))
        .find(|candidate| {
            candidate != site && probe.cloud_zone(candidate).is_none() && probe.state(candidate) == PathState::Present
        })
        .map(|candidate| Suggestion {
            occupied: in_use.iter().any(|path| is_within(path, &candidate)),
            path: candidate.to_string_lossy().into_owned(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relocation::snapshot::fake::{FakeProbe, conversation};
    use crate::relocation::snapshot::{CronRef, TeamRef};

    fn snapshot() -> Snapshot {
        Snapshot {
            conversations: vec![
                conversation("a", "/h/Desktop/shop", "antigravity", 30),
                conversation("b", "/h/Desktop/shop/intel", "claude", 40),
                conversation("c", "/h/Desktop/gone", "codex", 10),
                conversation("d", "/h/Developer/app", "codex", 50),
            ],
            teams: vec![TeamRef {
                id: "t".into(),
                name: "team".into(),
                raw_workspace: "/h/Desktop/shop".into(),
                workspace: PathBuf::from("/h/Desktop/shop"),
                archived: false,
                project_id: None,
                folder_id: None,
            }],
            cron_jobs: vec![CronRef {
                id: "j".into(),
                name: "daily".into(),
                enabled: true,
                raw_workspace: "/h/Desktop/shop/intel".into(),
                workspace: PathBuf::from("/h/Desktop/shop/intel"),
            }],
            folders: Vec::new(),
        }
    }

    #[test]
    fn a_folder_holding_others_is_their_root_and_counts_them() {
        let probe =
            FakeProbe::with_dirs(&["/h/Desktop/shop", "/h/Desktop/shop/intel", "/h/Developer/app"]).zone("/h/Desktop");
        let sites = list_sites(&snapshot(), &probe, Path::new("/h"));
        let paths: Vec<_> = sites.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(paths, ["/h/Developer/app", "/h/Desktop/shop", "/h/Desktop/gone"]);

        let shop = &sites[1];
        assert_eq!(shop.cloud_zone.as_deref(), Some("/h/Desktop"));
        assert_eq!(
            (shop.conversations, shop.teams, shop.cron_jobs, shop.cron_enabled),
            (2, 1, 1, 1)
        );
        assert_eq!(shop.claude_sessions, 1);
        assert_eq!(shop.children.len(), 1);
        assert_eq!(shop.children[0].path, "/h/Desktop/shop/intel");
        assert_eq!(shop.children[0].conversations, 1);
        assert_eq!(sites[2].state, PathState::Missing);
    }

    #[test]
    fn a_copy_beside_folders_already_in_use_is_suggested() {
        let probe = FakeProbe::with_dirs(&[
            "/h/Desktop/shop",
            "/h/Developer/app",
            "/h/Developer/shop",
            "/h/Developer/gone",
        ])
        .zone("/h/Desktop");
        let sites = list_sites(&snapshot(), &probe, Path::new("/h"));
        let shop = sites.iter().find(|s| s.path == "/h/Desktop/shop").unwrap();
        let suggestion = shop.suggestion.as_ref().unwrap();
        assert_eq!(suggestion.path, "/h/Developer/shop");
        assert!(!suggestion.occupied);
        // A folder outside any synced folder that is still there needs no move.
        let app = sites.iter().find(|s| s.path == "/h/Developer/app").unwrap();
        assert!(app.suggestion.is_none());
    }

    #[test]
    fn a_nested_copy_keeps_its_place_inside_the_synced_folder() {
        let mut snap = snapshot();
        snap.conversations
            .push(conversation("e", "/h/Desktop/pan/store", "antigravity", 60));
        let probe = FakeProbe::with_dirs(&["/h/Developer/app", "/h/Developer/pan/store", "/h/Developer/store"])
            .zone("/h/Desktop");
        let sites = list_sites(&snap, &probe, Path::new("/h"));
        let store = sites.iter().find(|s| s.path == "/h/Desktop/pan/store").unwrap();
        assert_eq!(store.suggestion.as_ref().unwrap().path, "/h/Developer/pan/store");
    }

    #[test]
    fn a_suggestion_already_in_use_is_marked_occupied() {
        let mut snap = snapshot();
        snap.conversations
            .push(conversation("f", "/h/Developer/gone", "codex", 5));
        let probe = FakeProbe::with_dirs(&["/h/Developer/app", "/h/Developer/gone"]).zone("/h/Desktop");
        let sites = list_sites(&snap, &probe, Path::new("/h"));
        let gone = sites.iter().find(|s| s.path == "/h/Desktop/gone").unwrap();
        let suggestion = gone.suggestion.as_ref().unwrap();
        assert_eq!(suggestion.path, "/h/Developer/gone");
        assert!(suggestion.occupied);
    }
}
