//! Paths the guard protects without the contract listing them.
//!
//! A contract is only as fixed as the files that give its scripts their
//! meaning: a check script the builder may rewrite, or a manifest that drops
//! a crate from the test run, would let it "fix the check" while the frozen
//! contract's hash stays the same.

use crate::contract::Contract;

/// Always protected: the contract itself and the harness's own files.
pub(super) const ALWAYS: [&str; 2] = ["contract.toml", ".ohara/**"];

/// Build manifests and test-runner configuration at the repository root:
/// editing them can change what a check builds or which tests it runs.
pub(super) const MANIFESTS: [&str; 12] = [
    "Cargo.toml",
    ".cargo/**",
    "rust-toolchain",
    "rust-toolchain.toml",
    "package.json",
    "pyproject.toml",
    "setup.cfg",
    "tox.ini",
    "pytest.ini",
    "conftest.py",
    "Makefile",
    "justfile",
];

/// Lockfiles: protected once they exist. Creating one (a first `cargo
/// build` in a library without a committed `Cargo.lock`) is allowed.
pub(super) const LOCKFILES: [&str; 7] = [
    "Cargo.lock",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "poetry.lock",
    "uv.lock",
    "Pipfile.lock",
];

/// Characters that separate words inside a script's argv elements (which
/// may be whole shell command lines, as in `sh -c "..."`).
const SEPARATORS: &[char] = &[
    ' ', '\t', '\n', ';', '|', '&', '(', ')', '<', '>', '\'', '"', '`', '=', ',',
];

/// Repository-relative paths named by the contract's scripts: every word of
/// every argv element that looks like a relative file path (`check.py`,
/// `./scripts/check.sh`, `--manifest-path=sub/Cargo.toml`).
pub(super) fn script_paths(c: &Contract) -> Vec<String> {
    let mut out: Vec<String> = c
        .scripts
        .iter()
        .flat_map(|s| s.run.iter())
        .flat_map(|arg| arg.split(SEPARATORS))
        .filter_map(as_path)
        .collect();
    out.sort();
    out.dedup();
    out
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
