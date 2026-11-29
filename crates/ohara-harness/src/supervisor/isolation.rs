//! Round isolation (R22): git metadata and ignored files must not carry a
//! round's side effects past the checkpoint.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::git_config::{restore_sensitive, sensitive_entries, Entry};
use crate::error::{Error, Result};
use crate::git::Git;

/// Ignored directories that are caches, kept across rounds and checks.
const KEEP: [&str; 3] = ["target", "node_modules", ".venv"];

/// What the worktree looked like before a round's build.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Baseline {
    /// Each metadata file and its content (`None` when missing).
    meta: Vec<(PathBuf, Option<Vec<u8>>)>,
    /// For each config file among `meta`: its execution-relevant entries
    /// (`None` when git could not parse it). Only these are compared and
    /// restored, so the user's own edits to the shared config survive.
    #[serde(default)]
    config: Vec<(PathBuf, Option<Vec<Entry>>)>,
    /// Ignored paths that already existed: files, plus directories as `dir/`.
    /// Written as bytes; a baseline saved before that (paths as strings)
    /// still loads.
    #[serde(deserialize_with = "ignored_any_format")]
    ignored: BTreeSet<Vec<u8>>,
}

/// One saved ignored path: raw bytes now, a string in older baselines.
#[derive(Deserialize)]
#[serde(untagged)]
enum SavedIgnored {
    Bytes(Vec<u8>),
    Text(String),
}

fn ignored_any_format<'de, D>(d: D) -> std::result::Result<BTreeSet<Vec<u8>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let saved = Vec::<SavedIgnored>::deserialize(d)?;
    Ok(saved
        .into_iter()
        .map(|p| match p {
            SavedIgnored::Bytes(b) => b,
            SavedIgnored::Text(t) => t.into_bytes(),
        })
        .collect())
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

/// True for a git config file (`config`, `config.worktree`).
fn is_config(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with("config"))
}

/// A missing file counts as empty.
fn same(a: &Option<Vec<u8>>, b: &Option<Vec<u8>>) -> bool {
    a.as_deref().unwrap_or_default() == b.as_deref().unwrap_or_default()
}

/// A raw entry as a path.
fn as_path(entry: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(entry))
}

/// True for a path on the keep list (any component is a cache dir).
fn kept(path: &[u8]) -> bool {
    as_path(path)
        .components()
        .any(|c| matches!(c, Component::Normal(n) if KEEP.iter().any(|k| n == *k)))
}

/// Every ignored path as an individual entry, as raw bytes so names that are
/// not UTF-8 round-trip: files and symlinks by path, directories as `dir/`.
/// Git collapses a wholly ignored directory to one entry, which would hide a
/// file added to it later, so those are walked here. Cache directories on the
/// keep list stay one whole entry and are not walked; symlinks are never
/// followed.
fn ignored_entries(git: &Git) -> Result<BTreeSet<Vec<u8>>> {
    let mut out = BTreeSet::new();
    for entry in git.ignored_paths()? {
        let Some(dir) = entry.strip_suffix(b"/") else {
            out.insert(entry);
            continue;
        };
        let dir = dir.to_vec();
        let walkable = !kept(&entry);
        out.insert(entry);
        if walkable {
            walk(git.cwd(), as_path(&dir), &mut out)?;
        }
    }
    Ok(out)
}

/// Add everything under `rel` (relative to `root`) to `out`.
fn walk(root: &Path, rel: &Path, out: &mut BTreeSet<Vec<u8>>) -> Result<()> {
    let read = match std::fs::read_dir(root.join(rel)) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    for item in read {
        let item = item?;
        let child = rel.join(item.file_name());
        let mut name = child.as_os_str().as_bytes().to_vec();
        if !item.file_type()?.is_dir() {
            out.insert(name);
            continue;
        }
        let descend = !kept(&name);
        name.push(b'/');
        out.insert(name);
        if descend {
            walk(root, &child, out)?;
        }
    }
    Ok(())
}

/// Refuse a path whose parent components (below `root`) include a symlink:
/// deleting through one could leave the worktree.
fn ensure_real_parents(root: &Path, rel: &Path) -> Result<()> {
    let mut cur = root.to_path_buf();
    let parents = rel.parent().into_iter().flat_map(Path::components);
    for comp in parents {
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(Error::Guard(format!(
                    "refusing to clean {}: {} is a symlink",
                    rel.display(),
                    cur.display()
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// True when `dir` is non-empty and everything inside it, at any depth, is a
/// keep-list cache directory or a directory holding only such caches. Cache
/// directories are not walked; symlinks and files are never caches.
fn only_caches_remain(dir: &Path) -> bool {
    let Ok(read) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut any = false;
    for item in read {
        let Ok(item) = item else { return false };
        let Ok(kind) = item.file_type() else {
            return false;
        };
        if !kind.is_dir() {
            return false;
        }
        let is_cache = KEEP.iter().any(|k| item.file_name() == *k);
        if !is_cache && !only_caches_remain(&item.path()) {
            return false;
        }
        any = true;
    }
    any
}

/// Delete one new ignored entry under `root`. A file or symlink is unlinked
/// (never followed); a directory only if it ends up empty or holds nothing but
/// cache directories. Returns whether something was removed.
fn remove_entry(root: &Path, entry: &[u8]) -> Result<bool> {
    let rel = as_path(entry.strip_suffix(b"/").unwrap_or(entry));
    if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(Error::Git(format!("refusing to remove {rel:?}")));
    }
    ensure_real_parents(root, rel)?;
    let path = root.join(rel);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if !meta.is_dir() {
        std::fs::remove_file(&path)?;
        return Ok(true);
    }
    match std::fs::remove_dir(&path) {
        Ok(()) => Ok(true),
        Err(_) if only_caches_remain(&path) => Ok(false),
        Err(e) => Err(Error::Guard(format!(
            "cannot remove new ignored directory {}: {e}",
            rel.display()
        ))),
    }
}

impl Baseline {
    /// Snapshot metadata contents and existing ignored paths.
    pub(crate) fn take(git: &Git) -> Result<Self> {
        let meta = git
            .metadata_files()?
            .into_iter()
            .map(|p| read_opt(&p).map(|c| (p, c)))
            .collect::<Result<Vec<_>>>()?;
        let config = meta
            .iter()
            .filter(|(p, _)| is_config(p))
            .map(|(p, _)| (p.clone(), sensitive_entries(p)))
            .collect();
        Ok(Self {
            meta,
            config,
            ignored: ignored_entries(git)?,
        })
    }

    /// The snapshotted sensitive entries of config file `path`, when it is
    /// one and both then and now parse: `Some((before, now))`.
    fn config_entries(&self, path: &Path, now: &Current) -> Option<(Vec<Entry>, Vec<Entry>)> {
        if !matches!(now, Current::File(_)) {
            return None;
        }
        let (_, before) = self.config.iter().find(|(p, _)| p == path)?;
        Some((before.clone()?, sensitive_entries(path)?))
    }

    /// True when any metadata file differs from the snapshot: `info/exclude`
    /// by content, a config file by its execution-relevant keys only (a file
    /// replaced by a symlink always counts as changed).
    pub(crate) fn meta_changed(&self) -> Result<bool> {
        for (path, before) in &self.meta {
            let now = current(path)?;
            let changed = match self.config_entries(path, &now) {
                Some((was, is)) => was != is,
                None => !unchanged(before, &now),
            };
            if changed {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Put every metadata file back as snapshotted. A config file that
    /// still parses gets only its execution-relevant keys restored (see
    /// `git_config`); anything else is replaced whole: whatever is there now
    /// is removed first (a symlink is removed, never written through) and the
    /// original content is written to a newly created file.
    pub(crate) fn restore_meta(&self) -> Result<()> {
        for (path, before) in &self.meta {
            let now = current(path)?;
            if let Some((was, is)) = self.config_entries(path, &now) {
                // A config file that still parses: put back only its
                // execution-relevant keys, never the user's other edits.
                if was != is {
                    restore_sensitive(path, &is, &was)?;
                }
                continue;
            }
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
    /// afterwards; one that existed before is never removed. A path that
    /// cannot be removed safely is an error, never skipped. Returns what was
    /// removed (names lossily rendered, for reporting only).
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
            if remove_entry(git.cwd(), rel)? {
                removed.push(String::from_utf8_lossy(rel).into_owned());
            }
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_baseline_saved_with_string_ignored_paths_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("round-baseline.json");
        std::fs::write(
            &path,
            r#"{"meta":[["/x/info/exclude",null]],"ignored":["build.log","target/"]}"#,
        )
        .unwrap();
        let base = Baseline::load(&path).unwrap().unwrap();
        let want: BTreeSet<Vec<u8>> = [b"build.log".to_vec(), b"target/".to_vec()].into();
        assert_eq!(base.ignored, want);
        base.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("build.log"), "saved as bytes: {text}");
        assert_eq!(Baseline::load(&path).unwrap().unwrap().ignored, want);
    }

    #[test]
    fn keep_list_matches_any_component() {
        assert!(kept(b"target/"));
        assert!(kept(b"web/node_modules/"));
        assert!(kept(b".venv/"));
        assert!(!kept(b"build.log"));
        assert!(!kept(b"targets/"));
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

    #[test]
    fn a_symlinked_parent_is_refused_and_nothing_outside_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("victim"), "precious").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        let err = remove_entry(dir.path(), b"link/victim").unwrap_err();
        assert!(matches!(err, Error::Guard(_)), "{err}");
        assert!(outside.path().join("victim").exists());
    }

    #[test]
    fn a_new_symlink_is_unlinked_not_followed() {
        let (dir, git) = ignoring_repo();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("victim"), "precious").unwrap();
        std::fs::create_dir_all(dir.path().join("private")).unwrap();
        let base = Baseline::take(&git).unwrap();
        let link = dir.path().join("private/link");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        base.remove_new_ignored(&git).unwrap();
        assert!(std::fs::symlink_metadata(&link).is_err(), "link removed");
        assert!(outside.path().join("victim").exists());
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
        // Some filesystems (APFS) reject such names, so none can exist there.
        if std::fs::write(&bad, "x").is_err() {
            return;
        }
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
    fn nested_cache_inside_new_ignored_dir_is_kept() {
        let (dir, git) = ignoring_repo();
        let base = Baseline::take(&git).unwrap();
        let private = dir.path().join("private");
        std::fs::create_dir_all(private.join("pkg/node_modules")).unwrap();
        std::fs::write(private.join("pkg/node_modules/x"), "x").unwrap();
        std::fs::write(private.join("other.txt"), "x").unwrap();
        std::fs::write(private.join("pkg/stray.txt"), "x").unwrap();
        base.remove_new_ignored(&git).unwrap();
        assert!(private.join("pkg/node_modules/x").exists());
        assert!(!private.join("other.txt").exists());
        assert!(!private.join("pkg/stray.txt").exists());
    }

    #[test]
    fn leftover_non_cache_beside_nested_cache_is_not_cache_only() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("pkg");
        std::fs::create_dir_all(pkg.join("node_modules")).unwrap();
        assert!(only_caches_remain(dir.path()));
        std::fs::write(pkg.join("stray.txt"), "x").unwrap();
        assert!(!only_caches_remain(dir.path()));
        std::fs::remove_file(pkg.join("stray.txt")).unwrap();
        std::os::unix::fs::symlink("/nonexistent", pkg.join("link")).unwrap();
        assert!(!only_caches_remain(dir.path()), "a symlink is not a cache");
    }

    #[test]
    fn missing_counts_as_empty() {
        assert!(same(&None, &Some(vec![])));
        assert!(!same(&None, &Some(b"x".to_vec())));
    }
}
