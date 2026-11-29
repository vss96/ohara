//! Thin shell-out wrapper over the `git` CLI.
//!
//! The harness writes refs and commits inside a task's own worktree, so it
//! uses the `git` binary directly (simple, and tests can drive a temp repo).
//! The API is synchronous so `reset_hard` fits the `Fn() -> Result<()>` reset
//! closure taken by the role runner.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::error::{Error, Result};

/// Identity used for commits the harness itself creates.
const IDENTITY: [&str; 4] = [
    "-c",
    "user.name=ohara-harness",
    "-c",
    "user.email=ohara-harness@localhost",
];

/// Applied to every harness git call: repository hooks and fsmonitor are
/// agent-writable (an unsandboxed builder can plant them), so they must
/// never run inside the harness's own staging, reset or status calls.
pub(crate) const SAFE_CONFIG: [&str; 4] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
];

/// Environment variables that would redirect git away from `cwd`.
pub(crate) const REDIRECT_ENV: [&str; 6] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
];

/// Git operations rooted at one working directory.
#[derive(Debug, Clone)]
pub struct Git {
    cwd: PathBuf,
}

impl Git {
    /// A runner executing `git` inside `cwd`.
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self { cwd: cwd.into() }
    }

    /// The directory git commands run in.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// Run `git <args>` and return stdout. Non-zero exit is `Error::Git`.
    pub fn run(&self, args: &[&str]) -> Result<String> {
        self.run_with_stdin(args, None)
    }

    /// Run `git <args>` feeding `stdin`, returning stdout. Hooks and
    /// fsmonitor are always disabled ([`SAFE_CONFIG`]).
    pub fn run_with_stdin(&self, args: &[&str], stdin: Option<&str>) -> Result<String> {
        let out = self.run_raw(args, stdin)?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// [`Git::run_with_stdin`] returning stdout bytes untouched, for paths
    /// that need not be valid UTF-8.
    pub(crate) fn run_raw(&self, args: &[&str], stdin: Option<&str>) -> Result<Vec<u8>> {
        let mut cmd = Command::new("git");
        for var in REDIRECT_ENV {
            cmd.env_remove(var);
        }
        let mut child = cmd
            .args(SAFE_CONFIG)
            .args(args)
            .current_dir(&self.cwd)
            .stdin(match stdin {
                Some(_) => Stdio::piped(),
                None => Stdio::null(),
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
            pipe.write_all(text.as_bytes())?;
        }
        let out = child.wait_with_output()?;
        if !out.status.success() {
            return Err(Error::Git(format!(
                "git {} failed ({}): {}",
                args.join(" "),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(out.stdout)
    }

    /// Run `git <args>` with the harness commit identity configured.
    pub(crate) fn run_as_harness(&self, args: &[&str], stdin: Option<&str>) -> Result<String> {
        let full: Vec<&str> = IDENTITY
            .iter()
            .copied()
            .chain(args.iter().copied())
            .collect();
        self.run_with_stdin(&full, stdin)
    }

    /// Fail unless `cwd` is itself the top level of a git work tree.
    ///
    /// Git searches parent directories, so a plain directory inside another
    /// repository would otherwise make mutating commands hit that repository.
    /// Every mutating helper calls this first.
    pub(crate) fn ensure_own_toplevel(&self) -> Result<()> {
        let top = self.run(&["rev-parse", "--show-toplevel"])?;
        let top = std::fs::canonicalize(top.trim())?;
        let cwd = std::fs::canonicalize(&self.cwd)?;
        if top != cwd {
            return Err(Error::Git(format!(
                "{} is not a git work tree root (nearest is {})",
                cwd.display(),
                top.display()
            )));
        }
        Ok(())
    }

    /// The commit `HEAD` points at.
    pub fn head(&self) -> Result<String> {
        Ok(self.run(&["rev-parse", "HEAD"])?.trim().to_string())
    }

    /// The ref `HEAD` is attached to (`refs/heads/<branch>`), or `None` when
    /// it is detached. Read from the `HEAD` file itself, so an unborn branch
    /// still names its ref.
    pub fn head_ref(&self) -> Result<Option<String>> {
        let path = self.run(&["rev-parse", "--path-format=absolute", "--git-path", "HEAD"])?;
        let text = std::fs::read_to_string(path.trim())?;
        Ok(text
            .trim()
            .strip_prefix("ref:")
            .map(|r| r.trim().to_string()))
    }

    /// Point `HEAD` back at what the harness owns before it resets: attach
    /// it to `head` (a full ref such as `refs/heads/ohara/<id>`) or, when
    /// `head` is `None`, detach it at `sha`. No branch moves here, so a
    /// following `reset --hard` only ever moves the harness's own ref.
    pub fn set_head(&self, head: Option<&str>, sha: &str) -> Result<()> {
        self.ensure_own_toplevel()?;
        match head {
            Some(r) => self.run(&["symbolic-ref", "HEAD", r]).map(|_| ()),
            None => self
                .run(&["update-ref", "--no-deref", "HEAD", sha])
                .map(|_| ()),
        }
    }

    /// A harness commit of `tree` whose only parent is `parent`
    /// (`git commit-tree`), returning its id. No ref moves and no hook or
    /// signing runs.
    pub fn commit_tree(&self, tree: &str, parent: &str, msg: &str) -> Result<String> {
        let args = [
            "-c",
            "commit.gpgsign=false",
            "commit-tree",
            tree,
            "-p",
            parent,
            "-m",
            msg,
        ];
        Ok(self.run_as_harness(&args, None)?.trim().to_string())
    }

    /// Move `head` (a full ref, or the detached `HEAD` when `None`) from
    /// `old` to `new`, failing if it no longer points at `old` (`None`:
    /// must not exist).
    pub fn advance(&self, head: Option<&str>, new: &str, old: Option<&str>) -> Result<()> {
        self.ensure_own_toplevel()?;
        let old = old.unwrap_or("");
        let args: Vec<&str> = match head {
            Some(r) => vec!["update-ref", "-m", "ohara: checkpoint", r, new, old],
            None => vec![
                "update-ref",
                "--no-deref",
                "-m",
                "ohara: checkpoint",
                "HEAD",
                new,
                old,
            ],
        };
        self.run(&args).map(|_| ())
    }

    /// `git reset --hard <sha>`.
    pub fn reset_hard(&self, sha: &str) -> Result<()> {
        self.ensure_own_toplevel()?;
        self.run(&["reset", "--hard", sha]).map(|_| ())
    }

    /// Remove untracked files and directories (`git clean -ffd`; ignored
    /// files are kept). Refused outside the work tree root.
    pub fn clean(&self) -> Result<()> {
        self.ensure_own_toplevel()?;
        self.run(&["clean", "-ffd"]).map(|_| ())
    }

    /// `git status --porcelain` output (empty when the tree is clean), listing
    /// every untracked file whatever `status.showUntrackedFiles` says.
    pub fn status_porcelain(&self) -> Result<String> {
        self.run(&["status", "--porcelain", "--untracked-files=all"])
    }

    /// Stage everything (`git add -A`, tracked and untracked) and commit it,
    /// returning the new `HEAD`. An empty change set still yields a commit.
    ///
    /// Safe only inside the task's own worktree (refused elsewhere): it sweeps
    /// up every file in the working directory. Hooks (as for every call) and
    /// commit signing are disabled: checkpoints are harness commits and must never block on user
    /// configuration.
    pub fn commit_all(&self, msg: &str) -> Result<String> {
        self.ensure_own_toplevel()?;
        self.run(&["add", "-A"])?;
        self.run_as_harness(
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--no-verify",
                "--allow-empty",
                "-m",
                msg,
            ],
            None,
        )?;
        self.head()
    }

    /// `git worktree add -b <branch> <path> <base>`.
    pub fn worktree_add(&self, path: &Path, branch: &str, base: &str) -> Result<()> {
        self.ensure_own_toplevel()?;
        let path = path.to_string_lossy();
        self.run(&["worktree", "add", "-b", branch, &path, base])
            .map(|_| ())
    }

    /// `git worktree remove --force <path>`, run from the main checkout.
    pub fn worktree_remove(&self, path: &Path) -> Result<()> {
        self.ensure_own_toplevel()?;
        let path = path.to_string_lossy();
        self.run(&["worktree", "remove", "--force", &path])
            .map(|_| ())
    }

    /// `git branch -D <branch>`, run from the main checkout.
    pub fn branch_delete(&self, branch: &str) -> Result<()> {
        self.ensure_own_toplevel()?;
        self.run(&["branch", "-D", branch]).map(|_| ())
    }

    /// Paths changed between two commits.
    pub fn diff_names(&self, from: &str, to: &str) -> Result<Vec<String>> {
        let out = self.run(&["diff", "--name-only", "-z", "--no-renames", from, to])?;
        Ok(out
            .split('\0')
            .filter(|n| !n.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// Added plus deleted lines between two commits (`git diff --numstat`;
    /// binary files count as 0).
    pub fn diff_numstat(&self, from: &str, to: &str) -> Result<u32> {
        let out = self.run(&["diff", "--numstat", "--no-renames", from, to])?;
        let mut total = 0u32;
        for line in out.lines() {
            let mut cols = line.split('\t');
            for col in [cols.next(), cols.next()] {
                total = total.saturating_add(col.and_then(|c| c.parse().ok()).unwrap_or(0));
            }
        }
        Ok(total)
    }

    /// The object id `rev` names, or `None` when it does not resolve.
    pub fn resolve(&self, rev: &str) -> Option<String> {
        let spec = format!("{rev}^{{commit}}");
        let out = self
            .run(&["rev-parse", "--verify", "--quiet", &spec])
            .ok()?;
        Some(out.trim().to_string())
    }

    /// `git branch -f <branch> <sha>`: create or move a branch that is not
    /// checked out anywhere.
    pub fn branch_force(&self, branch: &str, sha: &str) -> Result<()> {
        self.ensure_own_toplevel()?;
        self.run(&["branch", "-f", branch, sha]).map(|_| ())
    }

    /// Detach `HEAD` at its current commit, freeing the branch it was on.
    pub fn detach_head(&self) -> Result<()> {
        self.ensure_own_toplevel()?;
        self.run(&["checkout", "--detach", "--quiet"]).map(|_| ())
    }

    /// URL of remote `name`, if configured.
    pub fn remote_url(&self, name: &str) -> Option<String> {
        let out = self.run(&["remote", "get-url", name]).ok()?;
        Some(out.trim().to_string())
    }

    /// The remote's default branch (`origin/HEAD`), if known.
    pub fn default_branch(&self) -> Option<String> {
        let out = self
            .run(&["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])
            .ok()?;
        out.trim().strip_prefix("origin/").map(str::to_string)
    }

    /// Stage everything (`git add -A`) and return the index's tree id,
    /// without committing. Refused outside the work tree root.
    pub fn stage_tree(&self) -> Result<String> {
        self.ensure_own_toplevel()?;
        self.run(&["add", "-A"])?;
        Ok(self.run(&["write-tree"])?.trim().to_string())
    }

    /// The tree a commit points at.
    pub fn tree_of(&self, commit: &str) -> Result<String> {
        Ok(self
            .run(&["rev-parse", &format!("{commit}^{{tree}}")])?
            .trim()
            .to_string())
    }

    /// Git metadata a builder could use to change what later rounds see:
    /// the common dir's `info/exclude` and `config`, and this worktree's
    /// `config.worktree`. Paths are absolute; the files may not exist.
    pub fn metadata_files(&self) -> Result<Vec<PathBuf>> {
        let dir = |flag: &str| -> Result<PathBuf> {
            let out = self.run(&["rev-parse", "--path-format=absolute", flag])?;
            Ok(PathBuf::from(out.trim()))
        };
        let common = dir("--git-common-dir")?;
        let own = dir("--git-dir")?;
        Ok(vec![
            common.join("info").join("exclude"),
            common.join("config"),
            own.join("config.worktree"),
        ])
    }

    /// Ignored untracked paths as raw bytes (names need not be UTF-8), with
    /// wholly ignored directories collapsed to `dir/`
    /// (`git ls-files -o -i --exclude-standard --directory`).
    pub fn ignored_paths(&self) -> Result<BTreeSet<Vec<u8>>> {
        let out = self.run_raw(
            &[
                "ls-files",
                "-o",
                "-i",
                "--exclude-standard",
                "--directory",
                "-z",
            ],
            None,
        )?;
        Ok(out
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(<[u8]>::to_vec)
            .collect())
    }

    /// Tracked files whose changes git would not see: flagged
    /// `skip-worktree` (`S`) or `assume-unchanged` (lowercase tag) in
    /// `git ls-files -v`.
    pub fn hidden_files(&self) -> Result<Vec<String>> {
        let out = self.run(&["ls-files", "-v", "-z"])?;
        Ok(out
            .split('\0')
            .filter_map(|entry| entry.split_once(' '))
            .filter(|(tag, _)| *tag == "S" || tag.chars().any(|c| c.is_ascii_lowercase()))
            .map(|(_, path)| path.to_string())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> (tempfile::TempDir, Git) {
        let dir = tempfile::tempdir().unwrap();
        let git = Git::new(dir.path());
        git.run(&["init", "-q"]).unwrap();
        git.run(&["config", "user.name", "t"]).unwrap();
        git.run(&["config", "user.email", "t@example.com"]).unwrap();
        (dir, git)
    }

    #[test]
    fn status_lists_untracked_files_despite_user_config() {
        let (dir, git) = repo();
        std::fs::write(dir.path().join("a.txt"), "1").unwrap();
        git.commit_all("first").unwrap();
        git.run(&["config", "status.showUntrackedFiles", "no"])
            .unwrap();
        std::fs::write(dir.path().join("new.txt"), "x").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/inner.txt"), "x").unwrap();
        let status = git.status_porcelain().unwrap();
        assert!(status.contains("new.txt"), "{status}");
        assert!(status.contains("sub/inner.txt"), "{status}");
    }

    #[test]
    fn commit_all_head_diff_reset_and_worktree() {
        let (dir, git) = repo();
        std::fs::write(dir.path().join("a.txt"), "1").unwrap();
        let first = git.commit_all("first").unwrap();
        assert_eq!(git.head().unwrap(), first);
        std::fs::write(dir.path().join("b.txt"), "2").unwrap();
        let second = git.commit_all("second").unwrap();
        assert_eq!(git.diff_names(&first, &second).unwrap(), vec!["b.txt"]);
        git.reset_hard(&first).unwrap();
        assert_eq!(git.head().unwrap(), first);
        assert!(!dir.path().join("b.txt").exists());

        let wt = dir.path().join("wt");
        git.worktree_add(&wt, "ohara/x", &first).unwrap();
        assert!(wt.join("a.txt").exists());
        assert!(git.run(&["bogus-subcommand"]).is_err());
    }

    #[test]
    fn stage_tree_matches_commit_and_hidden_files_are_listed() {
        let (dir, git) = repo();
        std::fs::write(dir.path().join("a.txt"), "1").unwrap();
        std::fs::write(dir.path().join("b.txt"), "2").unwrap();
        let tree = git.stage_tree().unwrap();
        let sha = git.commit_all("first").unwrap();
        assert_eq!(git.tree_of(&sha).unwrap(), tree);
        assert!(git.hidden_files().unwrap().is_empty());
        git.run(&["update-index", "--skip-worktree", "a.txt"])
            .unwrap();
        git.run(&["update-index", "--assume-unchanged", "b.txt"])
            .unwrap();
        assert_eq!(git.hidden_files().unwrap(), vec!["a.txt", "b.txt"]);
    }

    #[test]
    fn harness_git_calls_never_run_repo_hooks() {
        let (dir, git) = repo();
        std::fs::write(dir.path().join("a.txt"), "1").unwrap();
        let first = git.commit_all("first").unwrap();
        // Outside the work tree, so `clean` cannot remove the evidence.
        let elsewhere = tempfile::tempdir().unwrap();
        let marker = elsewhere.path().join("hook-ran");
        let hooks = dir.path().join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        for name in [
            "post-index-change",
            "reference-transaction",
            "post-checkout",
        ] {
            let hook = hooks.join(name);
            std::fs::write(
                &hook,
                format!("#!/bin/sh\necho {name} >> '{}'\n", marker.display()),
            )
            .unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(dir.path().join("b.txt"), "2").unwrap();
        git.stage_tree().unwrap();
        git.reset_hard(&first).unwrap();
        git.clean().unwrap();
        git.status_porcelain().unwrap();
        assert!(
            !marker.exists(),
            "hook ran: {}",
            std::fs::read_to_string(&marker).unwrap_or_default()
        );
    }

    #[test]
    fn commit_all_refuses_non_repo_subdir_of_outer_repo() {
        let (outer, outer_git) = repo();
        std::fs::write(outer.path().join("a.txt"), "1").unwrap();
        let before = outer_git.commit_all("first").unwrap();
        let sub = outer.path().join("plain");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("new.txt"), "x").unwrap();
        let inner = Git::new(&sub);
        assert!(inner.commit_all("nope").is_err());
        assert!(inner.reset_hard(&before).is_err());
        assert_eq!(outer_git.head().unwrap(), before);
        assert!(outer_git
            .run(&["status", "--porcelain"])
            .unwrap()
            .contains("plain"));
    }

    #[test]
    fn commit_all_skips_hooks_and_signing() {
        let (dir, git) = repo();
        let hook = dir.path().join(".git/hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        git.run(&["config", "commit.gpgsign", "true"]).unwrap();
        git.run(&["config", "gpg.program", "false"]).unwrap();
        std::fs::write(dir.path().join("a.txt"), "1").unwrap();
        assert!(git.commit_all("checkpoint").is_ok());
    }

    #[test]
    fn diff_names_is_nul_split_and_unrenamed() {
        let (dir, git) = repo();
        std::fs::write(dir.path().join("caf\u{e9} \"x\".txt"), "1").unwrap();
        let first = git.commit_all("first").unwrap();
        std::fs::rename(
            dir.path().join("caf\u{e9} \"x\".txt"),
            dir.path().join("b.txt"),
        )
        .unwrap();
        let second = git.commit_all("second").unwrap();
        let mut names = git.diff_names(&first, &second).unwrap();
        names.sort();
        assert_eq!(
            names,
            vec!["b.txt".to_string(), "caf\u{e9} \"x\".txt".to_string()]
        );
    }

    #[test]
    fn numstat_counts_text_lines_and_treats_binary_as_zero() {
        let (dir, git) = repo();
        std::fs::write(dir.path().join("a.txt"), "1").unwrap();
        let first = git.commit_all("first").unwrap();
        std::fs::write(dir.path().join("t.txt"), "a\nb\nc\n").unwrap();
        std::fs::write(dir.path().join("b.bin"), [0u8, 159, 146, 150, 0, 1]).unwrap();
        let second = git.commit_all("second").unwrap();
        assert_eq!(git.diff_numstat(&first, &second).unwrap(), 3);
    }
}
