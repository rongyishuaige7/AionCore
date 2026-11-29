//! Claude Code files each session under the folder it ran in
//! (`<config>/projects/<key>/<session>.jsonl`, plus a `<session>/` folder of
//! side files) and resumes it only when started in that same folder. After a
//! move, each moved session is copied under the new folder's key in every
//! Claude config folder that has it. The old copy stays where it was, and
//! nothing already at the new place is overwritten.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::paths::claude_project_key;

/// A session to carry: its id, and the folder it moves from and to.
pub(crate) struct Carry {
    pub session_id: String,
    pub from: PathBuf,
    pub to: PathBuf,
}

/// How the sessions fared, one count per session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Carried {
    /// Copied to the new folder's key.
    pub copied: usize,
    /// Already there, or under a key the move does not change.
    pub present: usize,
    /// Found in no config folder; the conversation starts a fresh session.
    pub missing: usize,
    pub failed: usize,
}

enum Outcome {
    Copied,
    Present,
    Missing,
    Failed,
}

/// Claude config folders in `home` (`.claude`, `.claude-pro`, …) that keep
/// sessions, leaving out backups.
pub(crate) fn config_dirs(home: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(home) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with(".claude") && !name.contains(".bak") && !name.contains("backup")
        })
        .map(|entry| entry.path())
        .filter(|dir| dir.join("projects").is_dir())
        .collect();
    dirs.sort();
    dirs
}

pub(crate) fn carry_sessions(config_dirs: &[PathBuf], sessions: &[Carry]) -> Carried {
    let mut carried = Carried::default();
    for session in sessions {
        match carry_one(config_dirs, session) {
            Outcome::Copied => carried.copied += 1,
            Outcome::Present => carried.present += 1,
            Outcome::Missing => carried.missing += 1,
            Outcome::Failed => carried.failed += 1,
        }
    }
    carried
}

fn carry_one(config_dirs: &[PathBuf], session: &Carry) -> Outcome {
    let sid = session.session_id.as_str();
    let safe = !sid.is_empty()
        && sid
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
    let (Some(old_key), Some(new_key)) = (claude_project_key(&session.from), claude_project_key(&session.to)) else {
        return Outcome::Failed;
    };
    if !safe {
        return Outcome::Failed;
    }
    let (mut copied, mut present, mut failed) = (false, false, false);
    for dir in config_dirs {
        let projects = dir.join("projects");
        let source = projects.join(&old_key).join(format!("{sid}.jsonl"));
        if !source.is_file() {
            continue;
        }
        if old_key == new_key {
            present = true;
            continue;
        }
        let target_dir = projects.join(&new_key);
        match copy_session(&source, &target_dir, sid) {
            Ok(true) => copied = true,
            Ok(false) => present = true,
            Err(error) => {
                tracing::warn!(session_id = sid, config = %dir.display(), %error, "copying a moved Claude session failed");
                failed = true;
            }
        }
        // Side files are a bonus: the transcript alone resumes the session.
        let sidecar = projects.join(&old_key).join(sid);
        if sidecar.is_dir()
            && let Err(error) = copy_tree(&sidecar, &target_dir.join(sid))
        {
            tracing::warn!(session_id = sid, %error, "copying a moved Claude session's side files failed");
        }
    }
    match (failed, copied, present) {
        (true, _, _) => Outcome::Failed,
        (_, true, _) => Outcome::Copied,
        (_, _, true) => Outcome::Present,
        _ => Outcome::Missing,
    }
}

/// Copy the transcript in, through a partial file so Claude never reads half
/// of one. `false` when one is already there.
fn copy_session(source: &Path, target_dir: &Path, sid: &str) -> io::Result<bool> {
    let target = target_dir.join(format!("{sid}.jsonl"));
    if target.exists() {
        return Ok(false);
    }
    fs::create_dir_all(target_dir)?;
    let partial = target_dir.join(format!(".{sid}.jsonl.partial"));
    fs::copy(source, &partial)?;
    if target.exists() {
        fs::remove_file(&partial)?;
        return Ok(false);
    }
    fs::rename(&partial, &target)?;
    Ok(true)
}

/// Copy a folder's files in, leaving any file already there alone.
fn copy_tree(source: &Path, target: &Path) -> io::Result<()> {
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let to = target.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&entry.path(), &to)?;
        } else if kind.is_file() && !to.exists() {
            fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn a_moved_session_is_copied_under_the_new_key_and_the_old_one_kept() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".claude-pro");
        let old = config.join("projects/-h-Desktop-shop");
        write(&old.join("s1.jsonl"), "transcript");
        write(&old.join("s1/subagents/a.jsonl"), "side");
        write(&old.join("s2.jsonl"), "other");
        write(&config.join("projects/-h-Developer-shop/s2.jsonl"), "already");
        write(
            &home.path().join(".claude-pro.bak-1/projects/-h-Desktop-shop/s1.jsonl"),
            "backup",
        );
        let dirs = config_dirs(home.path());
        assert_eq!(dirs, std::slice::from_ref(&config));

        let carry = |sid: &str| Carry {
            session_id: sid.into(),
            from: PathBuf::from("/h/Desktop/shop"),
            to: PathBuf::from("/h/Developer/shop"),
        };
        let carried = carry_sessions(&dirs, &[carry("s1"), carry("s2"), carry("s3"), carry("../x")]);
        assert_eq!(
            carried,
            Carried {
                copied: 1,
                present: 1,
                missing: 1,
                failed: 1
            }
        );
        let new = config.join("projects/-h-Developer-shop");
        assert_eq!(fs::read_to_string(new.join("s1.jsonl")).unwrap(), "transcript");
        assert_eq!(fs::read_to_string(new.join("s1/subagents/a.jsonl")).unwrap(), "side");
        assert_eq!(fs::read_to_string(new.join("s2.jsonl")).unwrap(), "already");
        assert!(old.join("s1.jsonl").is_file());
        assert!(!new.join(".s1.jsonl.partial").exists());
    }
}
