//! Round isolation (R22): git metadata and ignored files must not carry a
//! round's side effects past the checkpoint.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::git::Git;

/// Ignored directories that are caches, kept across rounds and checks.
const KEEP: [&str; 3] = ["target", "node_modules", ".venv"];

/// What the worktree looked like before a round's build.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Baseline {
    /// Each metadata file and its content (`None` when missing).
    meta: Vec<(PathBuf, Option<Vec<u8>>)>,
    /// Ignored paths that already existed: files, plus directories as `dir/`.
    ignored: BTreeSet<String>,
}

fn read_opt(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// What is at a metadata path now, without following symlinks.
enum Current {
    Missing,
    /// A regular file and its content.
    File(Vec<u8>),
    /// A symlink, directory or anything else: never read or written through.
    Other,
}

fn current(path: &Path) -> Result<Current> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Current::Missing),
        Err(e) => return Err(e.into()),
    };
    if !meta.file_type().is_file() {
        return Ok(Current::Other);
    }
    Ok(Current::File(std::fs::read(path)?))
}

/// True when `now` still matches the snapshot `before`.
fn unchanged(before: &Option<Vec<u8>>, now: &Current) -> bool {
    match now {
        Current::Missing => same(before, &None),
        Current::File(bytes) => same(before, &Some(bytes.clone())),
        Current::Other => false,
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

/// Every ignored path as an individual entry: files and symlinks by path,
/// directories as `dir/`. Git collapses a wholly ignored directory to one
/// entry, which would hide a file added to it later, so those are walked
/// here. Cache directories on the keep list stay one whole entry and are not
/// walked; symlinks are never followed.
fn ignored_entries(git: &Git) -> Result<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    for entry in git.ignored_paths()? {
        let Some(dir) = entry.strip_suffix('/') else {
            out.insert(entry);
            continue;
        };
        let walkable = !kept(&entry);
        let dir = dir.to_string();
        out.insert(entry);
        if walkable {
            walk(git.cwd(), Path::new(&dir), &mut out)?;
        }
    }
    Ok(out)
}

/// Add everything under `rel` (relative to `root`) to `out`.
fn walk(root: &Path, rel: &Path, out: &mut BTreeSet<String>) -> Result<()> {
    let read = match std::fs::read_dir(root.join(rel)) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    for item in read {
        let item = item?;
        let child = rel.join(item.file_name());
        let name = child.to_string_lossy().into_owned();
        if !item.file_type()?.is_dir() {
            out.insert(name);
            continue;
        }
        out.insert(format!("{name}/"));
        if !kept(&name) {
            walk(root, &child, out)?;
        }
    }
    Ok(())
}

impl Baseline {
    /// Snapshot metadata contents and existing ignored paths.
    pub(crate) fn take(git: &Git) -> Result<Self> {
        let meta = git
            .metadata_files()?
            .into_iter()
            .map(|p| read_opt(&p).map(|c| (p, c)))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            meta,
            ignored: ignored_entries(git)?,
        })
    }

    /// True when any metadata file differs from the snapshot (a file
    /// replaced by a symlink always counts as changed).
    pub(crate) fn meta_changed(&self) -> Result<bool> {
        for (path, before) in &self.meta {
            if !unchanged(before, &current(path)?) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Put every metadata file back as snapshotted. Whatever is there now is
    /// removed first (a symlink is removed, never written through) and the
    /// original content is written to a newly created file.
    pub(crate) fn restore_meta(&self) -> Result<()> {
        for (path, before) in &self.meta {
            let now = current(path)?;
            if unchanged(before, &now) {
                continue;
            }
            match now {
                Current::Missing => {}
                Current::File(_) => std::fs::remove_file(path)?,
                Current::Other => match std::fs::symlink_metadata(path)?.is_dir() {
                    true => std::fs::remove_dir_all(path)?,
                    false => std::fs::remove_file(path)?,
                },
            }
            if let Some(bytes) = before {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(path)?
                    .write_all(bytes)?;
            }
        }
        Ok(())
    }

    /// Persist the baseline so a resumed run can unwind an interrupted round.
    pub(super) fn save(&self, path: &Path) -> Result<()> {
        let json =
            serde_json::to_vec(self).map_err(|e| Error::Runtime(format!("round baseline: {e}")))?;
        std::fs::write(path, json)?;
        Ok(())
    }

    /// A baseline saved by [`Baseline::save`], if there is one.
    pub(super) fn load(path: &Path) -> Result<Option<Self>> {
        let Some(bytes) = read_opt(path)? else {
            return Ok(None);
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| Error::Runtime(format!("round baseline {}: {e}", path.display())))
    }

    /// Remove ignored paths created since the snapshot, except caches on the
    /// keep list. A directory is removed only when it is new and empty
    /// afterwards; one that existed before is never removed. Returns what was
    /// removed.
    pub(crate) fn remove_new_ignored(&self, git: &Git) -> Result<Vec<String>> {
        let mut removed = Vec::new();
        let now = ignored_entries(git)?;
        // Children sort after their parent, so reverse order empties a new
        // directory before it is considered.
        for rel in now
            .difference(&self.ignored)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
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
            if !meta.is_dir() {
                std::fs::remove_file(&path)?;
                removed.push(rel.clone());
                continue;
            }
            // A directory that is still non-empty holds something kept.
            if std::fs::remove_dir(&path).is_ok() {
                removed.push(rel.clone());
            }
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

    fn ignoring_repo() -> (tempfile::TempDir, Git) {
        let dir = tempfile::tempdir().unwrap();
        let git = Git::new(dir.path());
        git.run(&["init", "-q"]).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "private/\ntarget/\n").unwrap();
        git.commit_all("init").unwrap();
        (dir, git)
    }

    #[test]
    fn new_file_inside_preexisting_ignored_dir_is_removed() {
        let (dir, git) = ignoring_repo();
        let private = dir.path().join("private");
        std::fs::create_dir_all(private.join("sub")).unwrap();
        std::fs::write(private.join("old.txt"), "keep").unwrap();
        let base = Baseline::take(&git).unwrap();
        std::fs::write(private.join("new.txt"), "x").unwrap();
        std::fs::create_dir_all(private.join("fresh")).unwrap();
        std::fs::write(private.join("fresh/deep.txt"), "x").unwrap();
        let removed = base.remove_new_ignored(&git).unwrap();
        assert!(!removed.is_empty());
        assert!(!private.join("new.txt").exists());
        assert!(!private.join("fresh").exists(), "new empty dir removed");
        assert!(private.join("old.txt").exists());
        assert!(private.join("sub").is_dir(), "pre-existing dir kept");
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_file_names_are_removed_too() {
        use std::os::unix::ffi::OsStrExt;
        let (dir, git) = ignoring_repo();
        let private = dir.path().join("private");
        std::fs::create_dir_all(&private).unwrap();
        std::fs::write(private.join("old.txt"), "keep").unwrap();
        let base = Baseline::take(&git).unwrap();
        let bad = private.join(std::ffi::OsStr::from_bytes(b"bad\xff.txt"));
        std::fs::write(&bad, "x").unwrap();
        base.remove_new_ignored(&git).unwrap();
        assert!(!bad.exists(), "a non-UTF-8 name must not survive cleanup");
        assert!(private.join("old.txt").exists());
    }

    #[test]
    fn cache_dirs_are_neither_walked_nor_touched() {
        let (dir, git) = ignoring_repo();
        let base = Baseline::take(&git).unwrap();
        std::fs::create_dir_all(dir.path().join("target")).unwrap();
        std::fs::write(dir.path().join("target/cache.bin"), "x").unwrap();
        assert!(base.remove_new_ignored(&git).unwrap().is_empty());
        assert!(dir.path().join("target/cache.bin").exists());
    }

    #[test]
    fn missing_counts_as_empty() {
        assert!(same(&None, &Some(vec![])));
        assert!(!same(&None, &Some(b"x".to_vec())));
    }
}
