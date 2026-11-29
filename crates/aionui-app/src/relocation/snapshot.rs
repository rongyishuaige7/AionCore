//! Every record that names a folder, as read in one go, and what the disk says
//! about a path. Both the folder list and a move's plan are worked out from
//! these, so neither touches the database or the disk itself.

use std::path::{Path, PathBuf};

use serde::Serialize;

/// A conversation that runs in a folder.
#[derive(Debug, Clone)]
pub(crate) struct ConversationRef {
    pub id: String,
    pub name: String,
    /// The workspace exactly as stored: a write only lands while it still says this.
    pub raw_workspace: String,
    pub workspace: PathBuf,
    /// What colors it: the engine, or the agent's name for one that only reports the protocol.
    pub engine: String,
    /// Runs on Claude Code, which files its sessions by folder.
    pub claude: bool,
    /// The engine's own session id, when one has been bound.
    pub session_id: Option<String>,
    pub archived: bool,
    pub team_id: Option<String>,
    pub updated_at: i64,
    pub project_id: Option<String>,
    pub folder_id: Option<String>,
}

/// A team whose members share a folder.
#[derive(Debug, Clone)]
pub(crate) struct TeamRef {
    pub id: String,
    pub name: String,
    pub raw_workspace: String,
    pub workspace: PathBuf,
    pub archived: bool,
    pub project_id: Option<String>,
    pub folder_id: Option<String>,
}

/// A scheduled task that opens its conversations in a folder.
#[derive(Debug, Clone)]
pub(crate) struct CronRef {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub raw_workspace: String,
    pub workspace: PathBuf,
}

/// A project, by id and the name the sidebar shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectRef {
    pub project_id: String,
    pub name: String,
}

/// A registered folder, and the project it is the workspace of, if any.
#[derive(Debug, Clone)]
pub(crate) struct FolderRef {
    pub folder_id: String,
    pub canonical: String,
    pub path: PathBuf,
    pub workspace_of: Option<ProjectRef>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Snapshot {
    pub conversations: Vec<ConversationRef>,
    pub teams: Vec<TeamRef>,
    pub cron_jobs: Vec<CronRef>,
    pub folders: Vec<FolderRef>,
}

/// What is at a path on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PathState {
    Present,
    Missing,
    NotDirectory,
}

/// The disk, as far as a move needs to know it.
pub(crate) trait Probe {
    fn state(&self, path: &Path) -> PathState;
    /// The synced folder (`~/Desktop`, `~/Documents`, iCloud Drive…) that
    /// `path` lies in, when a sync service keeps it.
    fn cloud_zone(&self, path: &Path) -> Option<PathBuf>;
}

/// The real disk. Which of the home folders a sync service keeps is read once,
/// when the probe is made.
pub(crate) struct DiskProbe {
    zones: Vec<PathBuf>,
}

/// Set on a folder a File Provider (iCloud Drive's "Desktop & Documents",
/// among others) keeps in sync.
const FILE_PROVIDER_XATTR: &str = "com.apple.file-provider-domain-id";

impl DiskProbe {
    pub(crate) fn new(home: &Path) -> Self {
        let mut zones: Vec<PathBuf> = ["Desktop", "Documents"]
            .iter()
            .map(|name| home.join(name))
            .filter(|dir| has_xattr(dir, FILE_PROVIDER_XATTR))
            .collect();
        // Always synced when present, whatever their attributes say.
        zones.push(home.join("Library/Mobile Documents"));
        zones.push(home.join("Library/CloudStorage"));
        Self { zones }
    }
}

impl Probe for DiskProbe {
    fn state(&self, path: &Path) -> PathState {
        match std::fs::metadata(path) {
            Ok(meta) if meta.is_dir() => PathState::Present,
            Ok(_) => PathState::NotDirectory,
            Err(_) => PathState::Missing,
        }
    }

    fn cloud_zone(&self, path: &Path) -> Option<PathBuf> {
        self.zones.iter().find(|zone| path.starts_with(zone)).cloned()
    }
}

#[cfg(target_os = "macos")]
fn has_xattr(path: &Path, name: &str) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let (Ok(path), Ok(name)) = (CString::new(path.as_os_str().as_bytes()), CString::new(name)) else {
        return false;
    };
    // SAFETY: both pointers come from live CStrings; a null buffer of size 0
    // only asks for the value's length, so nothing is written.
    let size = unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0, 0, 0) };
    size >= 0
}

#[cfg(not(target_os = "macos"))]
fn has_xattr(_path: &Path, _name: &str) -> bool {
    false
}

#[cfg(test)]
pub(crate) mod fake {
    use std::collections::BTreeMap;

    use super::*;

    /// A disk made of the paths it is told about.
    #[derive(Default)]
    pub(crate) struct FakeProbe {
        pub states: BTreeMap<PathBuf, PathState>,
        pub zones: Vec<PathBuf>,
    }

    impl FakeProbe {
        pub(crate) fn with_dirs(dirs: &[&str]) -> Self {
            Self {
                states: dirs.iter().map(|d| (PathBuf::from(d), PathState::Present)).collect(),
                zones: Vec::new(),
            }
        }

        pub(crate) fn zone(mut self, zone: &str) -> Self {
            self.zones.push(PathBuf::from(zone));
            self
        }
    }

    impl Probe for FakeProbe {
        fn state(&self, path: &Path) -> PathState {
            self.states.get(path).copied().unwrap_or(PathState::Missing)
        }

        fn cloud_zone(&self, path: &Path) -> Option<PathBuf> {
            self.zones.iter().find(|zone| path.starts_with(zone)).cloned()
        }
    }

    /// A conversation in `workspace`; one on Claude has a session bound.
    pub(crate) fn conversation(id: &str, workspace: &str, engine: &str, updated_at: i64) -> ConversationRef {
        ConversationRef {
            id: id.into(),
            name: id.into(),
            raw_workspace: workspace.into(),
            workspace: PathBuf::from(workspace),
            engine: engine.into(),
            claude: engine == "claude",
            session_id: (engine == "claude").then(|| format!("sid-{id}")),
            archived: false,
            team_id: None,
            updated_at,
            project_id: None,
            folder_id: None,
        }
    }
}
