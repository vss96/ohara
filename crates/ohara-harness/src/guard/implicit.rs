//! Paths the guard protects without the contract listing them.
//!
//! A contract is only as fixed as the files that give its scripts their
//! meaning: a check script the builder may rewrite, or a manifest that drops
//! a crate from the test run, would let it "fix the check" while the frozen
//! contract's hash stays the same.

use crate::contract::Contract;

/// Always protected: the contract itself and the harness's own files.
pub(super) const ALWAYS: [&str; 2] = ["contract.toml", ".ohara/**"];

/// Build manifests and test-runner configuration, at any depth (workspace
/// members and nested packages count). Changing, deleting or creating one
/// can change what a check builds or which tests it runs, so any change is
/// a violation.
pub(super) const MANIFESTS: [&str; 24] = [
    "**/Cargo.toml",
    "**/.cargo/**",
    "**/rust-toolchain",
    "**/rust-toolchain.toml",
    "**/package.json",
    "**/pnpm-workspace.yaml",
    "**/.npmrc",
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
    "**/conftest.py",
    "**/noxfile.py",
    "**/Makefile",
    "**/GNUmakefile",
    "**/justfile",
    "**/CMakeLists.txt",
];

/// Lockfiles, at any depth: protected once they exist. Creating one (a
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
        out.extend(words.into_iter().filter_map(as_path));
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
        .filter_map(as_path)
        .collect()
}

/// `word` as a repository-relative path, when it looks like one.
fn as_path(word: &str) -> Option<String> {
    let path = word.trim_start_matches("./");
    let looks_like_path = path.contains('/') || path.contains('.');
    let unusable = path.is_empty()
        || path.starts_with('-')
        || path.starts_with('/')
        || path.starts_with('$')
        || path.starts_with('~')
        || path.contains("://")
        || path.split('/').any(|c| c == "..")
        || path.contains(['*', '?', '[', ']', '{', '}', '\\']);
    (looks_like_path && !unusable).then(|| path.trim_end_matches('/').to_string())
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
            "*.py",
            "$HOME/x.sh",
        ];
        let got: Vec<String> = words.iter().filter_map(|w| as_path(w)).collect();
        assert_eq!(got, ["check_totals.py", "scripts/check.sh"]);
    }
}
