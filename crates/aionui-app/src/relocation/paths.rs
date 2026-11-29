//! Path arithmetic for moving a folder: one spelling per path, which recorded
//! paths a move reaches, where each of them lands, and the key Claude Code
//! files a folder's sessions under.

use std::path::{Component, Path, PathBuf};

/// Longest project key Claude Code uses verbatim; longer ones get a hash
/// suffix this module does not reproduce.
const CLAUDE_KEY_MAX: usize = 200;

/// A recorded path in one spelling: absolute, `.` and `..` resolved, no
/// trailing separator. `None` for anything that is not an absolute path.
pub(crate) fn normalize(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    let path = Path::new(trimmed);
    if trimmed.is_empty() || !path.is_absolute() {
        return None;
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    Some(out)
}

/// Where `path` lands when `from` moves to `to`: `None` unless `path` is
/// `from` itself or lies inside it. Compared by whole components, so moving
/// `/a/b` never reaches `/a/bc`.
pub(crate) fn rebase(path: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    let rest = path.strip_prefix(from).ok()?;
    Some(if rest.as_os_str().is_empty() {
        to.to_path_buf()
    } else {
        to.join(rest)
    })
}

/// Whether `path` is `root` or lies inside it.
pub(crate) fn is_within(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

/// The directory name Claude Code keeps a folder's sessions under, in
/// `<config>/projects/<key>/<session>.jsonl`: every UTF-16 unit that is not an
/// ASCII letter or digit becomes `-`, as its `/[^a-zA-Z0-9]/g` does. `None`
/// when the key would be long enough for Claude to shorten it.
pub(crate) fn claude_project_key(path: &Path) -> Option<String> {
    let key: String = path
        .to_string_lossy()
        .encode_utf16()
        .map(|unit| match u8::try_from(unit) {
            Ok(byte) if byte.is_ascii_alphanumeric() => char::from(byte),
            _ => '-',
        })
        .collect();
    (key.len() <= CLAUDE_KEY_MAX).then_some(key)
}

/// Shortest id a scratch folder is recognised by without knowing its owner.
const SCRATCH_ID_MIN: usize = 8;

/// Whether a workspace is a scratch folder the app made for one conversation
/// or team (`<label>-temp-<id>`), rather than a folder the user chose: the id
/// is the owner's, or reads as one (hex digits and dashes).
pub(crate) fn is_scratch_folder(path: &Path, owner_id: &str) -> bool {
    let Some(id) = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.rsplit_once("-temp-"))
        .map(|(_, id)| id)
    else {
        return false;
    };
    (!owner_id.is_empty() && id == owner_id)
        || (id.len() >= SCRATCH_ID_MIN && id.chars().all(|ch| ch.is_ascii_hexdigit() || ch == '-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(raw: &str) -> PathBuf {
        PathBuf::from(raw)
    }

    #[test]
    fn normalize_gives_one_spelling_per_folder() {
        assert_eq!(normalize("/a/b/"), Some(p("/a/b")));
        assert_eq!(normalize("  /a/./b/../c  "), Some(p("/a/c")));
        assert_eq!(normalize("/a//b"), Some(p("/a/b")));
        assert_eq!(normalize("relative/path"), None);
        assert_eq!(normalize("   "), None);
    }

    #[test]
    fn rebase_moves_the_folder_and_what_lies_inside_it() {
        let from = p("/Users/me/Desktop/shop");
        let to = p("/Users/me/Developer/shop");
        assert_eq!(rebase(&from, &from, &to), Some(to.clone()));
        assert_eq!(
            rebase(&p("/Users/me/Desktop/shop/intel_hub"), &from, &to),
            Some(p("/Users/me/Developer/shop/intel_hub"))
        );
        assert_eq!(rebase(&p("/Users/me/Desktop/shopping"), &from, &to), None);
        assert_eq!(rebase(&p("/Users/me/Desktop"), &from, &to), None);
    }

    #[test]
    fn claude_key_matches_the_folders_claude_code_writes() {
        // Real keys from a Claude config dir: CJK and `_` become dashes too.
        assert_eq!(
            claude_project_key(&p("/Users/rongyi/Desktop/跨境电商/competitor_intel_hub")).as_deref(),
            Some("-Users-rongyi-Desktop------competitor-intel-hub")
        );
        assert_eq!(
            claude_project_key(&p("/Users/rongyi/Desktop/yiapi-vps")).as_deref(),
            Some("-Users-rongyi-Desktop-yiapi-vps")
        );
        // A character outside the BMP is two UTF-16 units, so two dashes.
        assert_eq!(claude_project_key(&p("/a/😀")).as_deref(), Some("-a---"));
        assert_eq!(claude_project_key(&p(&format!("/{}", "x".repeat(240)))), None);
    }

    #[test]
    fn scratch_folders_are_told_apart_from_chosen_ones() {
        assert!(is_scratch_folder(
            &p("/data/2026/11/05/hermes-temp-71b2f066"),
            "71b2f066"
        ));
        assert!(is_scratch_folder(&p("/data/team-temp-01a1"), "01a1"));
        // A team's members share one, named after neither of them.
        assert!(is_scratch_folder(&p("/dev/11/06/hermes-temp-a208115f"), "other"));
        assert!(!is_scratch_folder(&p("/Users/me/Desktop/my-temp-notes"), ""));
        assert!(!is_scratch_folder(&p("/Users/me/Desktop/a-temp-cafe"), ""));
        assert!(!is_scratch_folder(&p("/Users/me/Desktop/shop"), "shop"));
        assert!(!is_scratch_folder(&p("/Users/me/Desktop/shop"), ""));
    }
}
