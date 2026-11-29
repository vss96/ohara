//! Guard: protected paths and test weakening.

mod implicit;
mod weakening;

use std::path::PathBuf;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use crate::contract::{normalize_glob, Contract};
use crate::error::{Error, Result};
use crate::git::Git;

use weakening::TestFiles;

/// A rule the agent's work broke.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Violation {
    /// A protected path (or the contract itself) was changed.
    ProtectedPathChanged(PathBuf),
    /// A test file was deleted.
    TestFileDeleted(PathBuf),
    /// Ignore/skip markers were added to a test file.
    TestsIgnored {
        /// The test file.
        file: PathBuf,
        /// How many markers were added.
        added: u32,
    },
    /// A test file has fewer tests than before.
    TestCountDropped {
        /// The test file.
        file: PathBuf,
        /// Test tokens before.
        before: u32,
        /// Test tokens after.
        after: u32,
    },
    /// A test file has fewer assertions than before.
    AssertionsDropped {
        /// The test file.
        file: PathBuf,
        /// Assertion tokens before.
        before: u32,
        /// Assertion tokens after.
        after: u32,
    },
}

/// Result of a guard run. Empty means clean.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuardReport {
    /// Every violation found.
    pub violations: Vec<Violation>,
}

/// One path's content at both revisions. `None` means the path does not
/// exist at that revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    /// Repo-relative path.
    pub path: String,
    /// Content at `from`.
    pub before: Option<String>,
    /// Content at `to`.
    pub after: Option<String>,
}

/// Check the work between commits `from` and `to`.
///
/// Fails closed: whether a path exists at each revision comes from
/// `git diff --name-status` (authoritative), and any failure to read a blob
/// that should exist is an error, never a clean report. `--no-renames` makes a
/// rename or deletion list both the old and the new path.
pub fn guard(git: &Git, c: &Contract, from: &str, to: &str) -> Result<GuardReport> {
    let protected = Protection::of(c)?;
    let tests = TestFiles::new()?;
    let out = git.run(&["diff", "--name-status", "-z", "--no-renames", from, to])?;
    let mut entries = parse_name_status(&out)?;
    entries.sort();
    let mut files = Vec::new();
    for (status, path) in entries {
        let before = match status {
            'A' => None,
            _ => Some(show(git, from, &path)?),
        };
        let after = match status {
            'D' => None,
            _ => Some(show(git, to, &path)?),
        };
        files.push(FileChange {
            path,
            before,
            after,
        });
    }
    Ok(evaluate(c, &protected, &tests, &files))
}

/// `(status, path)` pairs from `diff --name-status -z --no-renames`.
fn parse_name_status(out: &str) -> Result<Vec<(char, String)>> {
    let mut parts = out.split('\0').filter(|p| !p.is_empty());
    let mut entries = Vec::new();
    while let Some(status) = parts.next() {
        let path = parts
            .next()
            .ok_or_else(|| Error::Guard(format!("malformed diff output near {status:?}")))?;
        let letter = status.chars().next().unwrap_or('M');
        entries.push((letter, path.to_string()));
    }
    Ok(entries)
}

/// Pure core of [`guard`]: violations for already-gathered changes.
pub fn check(c: &Contract, files: &[FileChange]) -> Result<GuardReport> {
    Ok(evaluate(c, &Protection::of(c)?, &TestFiles::new()?, files))
}

fn evaluate(
    c: &Contract,
    protected: &Protection,
    tests: &TestFiles,
    files: &[FileChange],
) -> GuardReport {
    let allow_removal = c.scripts.iter().any(|s| s.allow_test_removal);
    let mut violations = Vec::new();
    for f in files {
        if protected.covers(f) {
            violations.push(Violation::ProtectedPathChanged(PathBuf::from(&f.path)));
        }
        if tests.is_test_file(&f.path, f.before.as_deref(), f.after.as_deref()) {
            violations.extend(weakening::compare(
                &f.path,
                f.before.as_deref(),
                f.after.as_deref(),
                allow_removal,
            ));
        }
    }
    GuardReport { violations }
}

/// Add to `c.protected_paths` every file its scripts name (`python
/// check.py`, `./scripts/check.sh`) that is tracked at `HEAD` of the
/// worktree `git` is rooted at and not protected already; a tracked symlink
/// also protects its target. Run at approval, before the contract is frozen,
/// so the frozen contract (and its hash) carries them and the user sees them
/// in the approval report. The paths are added glob-escaped, so a name such
/// as `check[ab].py` matches only itself. Returns the patterns added.
///
/// Fails closed: a git error is an error, never "untracked", and a script
/// file reached through a symlinked directory, linked through a chain of
/// links, linked to a directory or linked outside the worktree is refused.
pub fn protect_script_files(c: &mut Contract, git: &Git) -> Result<Vec<String>> {
    let root = std::fs::canonicalize(git.cwd())?;
    let covered = glob_set(c.protected_paths.iter().map(|g| normalize_glob(g)), false)?;
    let mut added: Vec<String> = Vec::new();
    for path in implicit::script_paths(c) {
        implicit::refuse_linked_dirs(&root, &path)?;
        let spec = format!(":(literal){path}");
        let tracked = git.run_raw(&["ls-files", "-z", "--", &spec], None)?;
        let is_tracked = tracked.split(|b| *b == 0).any(|p| p == path.as_bytes());
        if !is_tracked {
            continue;
        }
        let target = implicit::link_target(&root, &path)?;
        for p in std::iter::once(path).chain(target) {
            let pattern = globset::escape(&p);
            if !covered.is_match(&p) && !added.contains(&pattern) {
                added.push(pattern);
            }
        }
    }
    c.protected_paths.extend(added.iter().cloned());
    Ok(added)
}

/// Everything the guard protects for one contract.
struct Protection {
    /// Any change to these is a violation: the contract's own list (which
    /// approval extends with the files its scripts name) and the harness's
    /// files.
    paths: GlobSet,
    /// Build manifests and runner configs, in any case (`makefile` shadows
    /// `Makefile`): any change is a violation.
    manifests: GlobSet,
    /// Lockfiles, in any case: changing or deleting one is a violation,
    /// creating is not.
    locks: GlobSet,
    /// The contract's `allow_manifest_edits`: manifests and lockfiles the
    /// user let the builder change. It never lifts `paths`.
    allowed: GlobSet,
}

impl Protection {
    fn of(c: &Contract) -> Result<Self> {
        let named = c
            .protected_paths
            .iter()
            .map(|g| normalize_glob(g))
            .chain(implicit::ALWAYS.map(str::to_string));
        Ok(Self {
            paths: glob_set(named, false)?,
            manifests: glob_set(implicit::MANIFESTS.map(str::to_string), true)?,
            locks: glob_set(implicit::LOCKFILES.map(str::to_string), true)?,
            allowed: glob_set(
                c.allow_manifest_edits.iter().map(|g| normalize_glob(g)),
                false,
            )?,
        })
    }

    fn covers(&self, f: &FileChange) -> bool {
        let manifest = self.manifests.is_match(&f.path)
            || (f.before.is_some() && self.locks.is_match(&f.path));
        self.paths.is_match(&f.path) || (manifest && !self.allowed.is_match(&f.path))
    }
}

fn glob_set(patterns: impl IntoIterator<Item = String>, any_case: bool) -> Result<GlobSet> {
    let mut b = GlobSetBuilder::new();
    for g in patterns {
        // Each pattern also protects everything beneath it, so a bare
        // directory name covers its contents.
        for p in [g.clone(), format!("{g}/**")] {
            let glob = GlobBuilder::new(&p)
                .case_insensitive(any_case)
                .build()
                .map_err(|e| Error::Guard(format!("protected path {p}: {e}")))?;
            b.add(glob);
        }
    }
    b.build()
        .map_err(|e| Error::Guard(format!("protected paths: {e}")))
}

/// File content at `rev`. Called only for paths git says exist there, so any
/// failure is an error.
fn show(git: &Git, rev: &str, path: &str) -> Result<String> {
    git.run(&["show", &format!("{rev}:{path}")])
}
