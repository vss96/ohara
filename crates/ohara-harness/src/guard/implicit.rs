//! Paths the guard protects without the contract listing them.
//!
//! A contract is only as fixed as the files that give its scripts their
//! meaning: a check script the builder may rewrite, or a manifest that drops
//! a crate from the test run, would let it "fix the check" while the frozen
//! contract's hash stays the same.

use std::path::{Component, Path, PathBuf};

use crate::contract::Contract;
use crate::error::{Error, Result};

/// Always protected: the contract itself and the harness's own files.
pub(super) const ALWAYS: [&str; 2] = ["contract.toml", ".ohara/**"];

/// Build manifests and test-runner configuration, at any depth (workspace
/// members and nested packages count) and in any case (`makefile`,
/// `Justfile`). Changing, deleting or creating one
/// can change what a check builds or which tests it runs, so any change is
/// a violation.
pub(super) const MANIFESTS: [&str; 34] = [
    "**/Cargo.toml",
    "**/.cargo/**",
    "**/rust-toolchain",
    "**/rust-toolchain.toml",
    "**/package.json",
    "**/pnpm-workspace.yaml",
    "**/.npmrc",
    "**/.yarnrc*",
    "**/tsconfig*.json",
    "**/jest.config.*",
    "**/vitest.config.*",
    "**/vite.config.*",
    "**/babel.config.*",
    "**/.babelrc*",
    "**/pyproject.toml",
    "**/setup.py",
    "**/setup.cfg",
    "**/tox.ini",
    "**/pytest.ini",
    "**/.pytest.ini",
    "**/conftest.py",
    "**/noxfile.py",
    "**/build.gradle*",
    "**/settings.gradle*",
    "**/gradle.properties",
    "**/pom.xml",
    "**/go.mod",
    "**/go.sum",
    "**/go.work",
    "**/Makefile",
    "**/GNUmakefile",
    "**/justfile",
    "**/.justfile",
    "**/CMakeLists.txt",
];

/// Lockfiles, at any depth and in any case: protected once they exist. Creating one (a
/// first `cargo build` in a library without a committed `Cargo.lock`) is
/// allowed.
pub(super) const LOCKFILES: [&str; 7] = [
    "**/Cargo.lock",
    "**/package-lock.json",
    "**/yarn.lock",
    "**/pnpm-lock.yaml",
    "**/poetry.lock",
    "**/uv.lock",
    "**/Pipfile.lock",
];

/// Shells whose `-c` string the harness reads, best effort, for file names.
const SHELLS: [&str; 5] = ["sh", "bash", "zsh", "dash", "ksh"];

/// Characters that separate words inside a script's argv elements (which
/// may be whole shell command lines, as in `sh -c "..."`).
const SEPARATORS: &[char] = &[
    ' ', '\t', '\n', ';', '|', '&', '(', ')', '<', '>', '\'', '"', '`', '=', ',',
];

/// Repository-relative paths named by the contract's scripts.
///
/// Scripts are argv (R15), so for a plain command every argument that looks
/// like a relative file path counts exactly (`check.py`,
/// `./scripts/check.sh`, the value of `--manifest-path=sub/Cargo.toml`).
/// Only for a shell's `-c` string (`sh -c "…"`) are words picked out best
/// effort, without a shell parser; a `cd` or `pushd` in it cannot be
/// followed, so its names are still taken relative to the worktree root and
/// a warning is logged.
pub(super) fn script_paths(c: &Contract) -> Vec<String> {
    let mut out = Vec::new();
    for script in &c.scripts {
        let Some(line) = shell_line(&script.run) else {
            out.extend(script.run.iter().flat_map(|a| exact_words(a)));
            continue;
        };
        let words: Vec<&str> = line.split(SEPARATORS).collect();
        if words.iter().any(|w| *w == "cd" || *w == "pushd") {
            tracing::warn!(
                script = %script.name,
                "script changes directory inside `-c`; files it names are protected relative to the worktree root only"
            );
        }
        out.extend(words.into_iter().filter_map(|w| as_path(w, false)));
        out.extend(
            script
                .run
                .iter()
                .filter(|a| a.as_str() != line)
                .flat_map(|a| exact_words(a)),
        );
    }
    out.sort();
    out.dedup();
    out
}

/// The `-c` command string when `run` is `<shell> [opts] -c <string> …`.
fn shell_line(run: &[String]) -> Option<&str> {
    let program = run.first()?;
    let name = program.rsplit('/').next().unwrap_or(program);
    if !SHELLS.contains(&name) {
        return None;
    }
    let flag = run
        .iter()
        .skip(1)
        .position(|a| a.starts_with('-') && !a.starts_with("--") && a.contains('c'))?;
    run.get(flag + 2).map(String::as_str)
}

/// An exact argv element as path candidates: itself and, for
/// `--flag=value`, the value.
fn exact_words(arg: &str) -> Vec<String> {
    let value = arg.split_once('=').map(|(_, v)| v);
    [Some(arg), value]
        .into_iter()
        .flatten()
        .filter_map(|w| as_path(w, true))
        .collect()
}

/// `word` as a repository-relative path, when it looks like one. A
/// `literal` word (an exact argv element) may contain glob characters, which
/// are part of the file name; in a shell string they are shell globs, so
/// such a word is skipped.
fn as_path(word: &str, literal: bool) -> Option<String> {
    let path = word.trim_start_matches("./");
    let looks_like_path = path.contains('/') || path.contains('.');
    let unusable = path.is_empty()
        || path.starts_with('-')
        || path.starts_with('/')
        || path.starts_with('$')
        || path.starts_with('~')
        || path.contains("://")
        || path.contains('\\')
        || path.split('/').any(|c| c == "..")
        || (!literal && path.contains(['*', '?', '[', ']', '{', '}']));
    (looks_like_path && !unusable).then(|| path.trim_end_matches('/').to_string())
}

/// Refuse a script file `path` reached through a symlinked directory under
/// the canonical worktree `root`: git tracks the link, not the file, so the
/// guard could not hold the file fixed. Checked whether or not `path` is
/// tracked.
pub(super) fn refuse_linked_dirs(root: &Path, path: &str) -> Result<()> {
    let mut at = root.to_path_buf();
    let parts: Vec<&str> = path.split('/').collect();
    for dir in parts.iter().take(parts.len().saturating_sub(1)) {
        at.push(dir);
        if at.is_symlink() {
            return refusal(
                path,
                format!(
                    "it is reached through the symlinked directory {}; name its real path",
                    at.strip_prefix(root).unwrap_or(&at).display()
                ),
            );
        }
    }
    Ok(())
}

fn refusal<T>(path: &str, why: String) -> Result<T> {
    Err(Error::Guard(format!(
        "script file {path}: {why}; refusing to approve"
    )))
}

/// For a tracked script file `path` under the canonical worktree `root`:
/// its target, relative to `root`, when it is a symlink, else `None`.
///
/// Only what the guard can then hold fixed is accepted: a link to another
/// link (whose middle hop stays editable), a link to a directory and a link
/// leading outside the worktree are refused.
pub(super) fn link_target(root: &Path, path: &str) -> Result<Option<String>> {
    let refuse = |why: String| refusal(path, why);
    let full = root.join(path);
    if !std::fs::symlink_metadata(&full)?.file_type().is_symlink() {
        return Ok(None);
    }
    let resolved = std::fs::canonicalize(&full)?;
    let Ok(inside) = resolved.strip_prefix(root) else {
        return refuse(format!(
            "it links outside the worktree ({})",
            resolved.display()
        ));
    };
    let direct = lexical(full.parent().unwrap_or(root), &std::fs::read_link(&full)?);
    if resolved != direct {
        return refuse("it links through another link; point it at the file itself".into());
    }
    if resolved.is_dir() {
        return refuse("it links to a directory".into());
    }
    Ok(Some(inside.to_string_lossy().into_owned()))
}

/// `target` joined onto `base` with `.` and `..` resolved by name only.
fn lexical(base: &Path, target: &Path) -> PathBuf {
    let mut out = base.to_path_buf();
    for part in target.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            Component::Normal(name) => out.push(name),
            Component::RootDir | Component::Prefix(_) => out = PathBuf::from(part.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_words_are_picked_out_of_command_lines() {
        let words = [
            "python",
            "check_totals.py",
            "./scripts/check.sh",
            "--strict",
            "--manifest-path",
            "https://x.y/z",
            "../outside.py",
            "/abs/path.sh",
            "$HOME/x.sh",
        ];
        let got: Vec<String> = words.iter().filter_map(|w| as_path(w, true)).collect();
        assert_eq!(got, ["check_totals.py", "scripts/check.sh"]);
        assert_eq!(
            as_path("check[ab].py", true).as_deref(),
            Some("check[ab].py")
        );
        assert_eq!(as_path("*.py", false), None);
    }
}
