//! Round isolation (R22): git metadata and ignored files must not carry a
//! round's side effects past the checkpoint.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use crate::error::{Error, Result};
use crate::git::Git;

/// Ignored directories that are caches, kept across rounds and checks.
const KEEP: [&str; 3] = ["target", "node_modules", ".venv"];

/// What the worktree looked like before a round's build.
#[derive(Debug, Clone)]
pub(super) struct Baseline {
    /// Each metadata file and its content (`None` when missing).
    meta: Vec<(PathBuf, Option<Vec<u8>>)>,
    /// Ignored paths that already existed.
    ignored: BTreeSet<String>,
}

fn read_opt(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// A missing file counts as empty.
fn same(a: &Option<Vec<u8>>, b: &Option<Vec<u8>>) -> bool {
    a.as_deref().unwrap_or_default() == b.as_deref().unwrap_or_default()
}

/// True for a path on the keep list (any component is a cache dir).
fn kept(path: &str) -> bool {
    Path::new(path)
        .components()
        .any(|c| matches!(c, Component::Normal(n) if KEEP.iter().any(|k| n == *k)))
}

impl Baseline {
    /// Snapshot metadata contents and existing ignored paths.
    pub(super) fn take(git: &Git) -> Result<Self> {
        let meta = git
            .metadata_files()?
            .into_iter()
            .map(|p| read_opt(&p).map(|c| (p, c)))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            meta,
            ignored: git.ignored_paths()?,
        })
    }

    /// True when any metadata file differs from the snapshot.
    pub(super) fn meta_changed(&self) -> Result<bool> {
        for (path, before) in &self.meta {
            if !same(before, &read_opt(path)?) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Put every metadata file back as snapshotted.
    pub(super) fn restore_meta(&self) -> Result<()> {
        for (path, before) in &self.meta {
            if same(before, &read_opt(path)?) {
                continue;
            }
            match before {
                Some(bytes) => std::fs::write(path, bytes)?,
                None => std::fs::remove_file(path)?,
            }
        }
        Ok(())
    }

    /// Remove ignored paths created since the snapshot, except caches on the
    /// keep list. Returns what was removed.
    pub(super) fn remove_new_ignored(&self, git: &Git) -> Result<Vec<String>> {
        let mut removed = Vec::new();
        for rel in git.ignored_paths()?.difference(&self.ignored) {
            if kept(rel) {
                continue;
            }
            let trimmed = rel.trim_end_matches('/');
            let inside = Path::new(trimmed)
                .components()
                .all(|c| matches!(c, Component::Normal(_)));
            if !inside {
                return Err(Error::Git(format!("refusing to remove {rel:?}")));
            }
            let path = git.cwd().join(trimmed);
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            match meta.is_dir() {
                true => std::fs::remove_dir_all(&path)?,
                false => std::fs::remove_file(&path)?,
            }
            removed.push(rel.clone());
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_list_matches_any_component() {
        assert!(kept("target/"));
        assert!(kept("web/node_modules/"));
        assert!(kept(".venv/"));
        assert!(!kept("build.log"));
        assert!(!kept("targets/"));
    }

    #[test]
    fn restore_does_not_write_through_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let git = Git::new(dir.path());
        git.run(&["init", "-q"]).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim");
        std::fs::write(&victim, "precious\n").unwrap();
        let base = Baseline::take(&git).unwrap();
        let exclude = dir.path().join(".git/info/exclude");
        let original = std::fs::read(&exclude).unwrap();
        std::fs::remove_file(&exclude).unwrap();
        std::os::unix::fs::symlink(&victim, &exclude).unwrap();
        assert!(base.meta_changed().unwrap());
        base.restore_meta().unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious\n");
        let meta = std::fs::symlink_metadata(&exclude).unwrap();
        assert!(meta.file_type().is_file(), "the link is replaced");
        assert_eq!(std::fs::read(&exclude).unwrap(), original);
    }

    #[test]
    fn missing_counts_as_empty() {
        assert!(same(&None, &Some(vec![])));
        assert!(!same(&None, &Some(b"x".to_vec())));
    }
}
