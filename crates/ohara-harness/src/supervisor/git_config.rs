//! The execution-relevant part of a git config file.
//!
//! A task worktree shares its config with the user's own checkout, which the
//! user keeps using while a round runs (`git push -u`, `git remote add`, …).
//! Round isolation therefore watches, and restores, only the keys that make
//! git (or the harness's git calls) run a program or read other files:
//! hooks, fsmonitor, pagers and editors, filter/diff/merge drivers, includes,
//! aliases, credential helpers, signing programs, URL rewrites and remote
//! pack programs. Every other key belongs to the user and is left alone.

use std::path::Path;

use crate::error::Result;
use crate::git::Git;

/// One config entry: the key as `git config --list` prints it (section and
/// name lowercased, subsection as written) and its value.
pub(crate) type Entry = (String, String);

/// `core.*` names that run a program or point git at other files.
const CORE: [&str; 10] = [
    "hookspath",
    "fsmonitor",
    "sshcommand",
    "pager",
    "editor",
    "askpass",
    "gitproxy",
    "attributesfile",
    "excludesfile",
    "worktree",
];

/// Sections whose every key is execution-relevant.
const WHOLE: [&str; 8] = [
    "filter",
    "alias",
    "credential",
    "include",
    "includeif",
    "url",
    "protocol",
    "pager",
];

/// True for a key that can make git run something or read elsewhere.
pub(crate) fn is_sensitive(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    let Some((section, _)) = key.split_once('.') else {
        return false;
    };
    let name = key.rsplit('.').next().unwrap_or_default();
    match section {
        "core" => CORE.contains(&name),
        "diff" => matches!(name, "textconv" | "command" | "external"),
        "merge" => name == "driver",
        "gpg" => name == "program",
        "remote" => matches!(name, "uploadpack" | "receivepack"),
        "sequence" => name == "editor",
        s => WHOLE.contains(&s),
    }
}

fn file_arg(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// A runner for `git config --file`, which reads no repository.
fn git_at(path: &Path) -> Git {
    Git::new(path.parent().unwrap_or(Path::new("/")))
}

/// The sensitive entries of the config file at `path`, in file order: empty
/// when the file is missing, `None` when git cannot parse it.
pub(crate) fn sensitive_entries(path: &Path) -> Option<Vec<Entry>> {
    if !path.exists() {
        return Some(Vec::new());
    }
    let file = file_arg(path);
    let out = git_at(path)
        .run_raw(
            &["config", "--file", &file, "--no-includes", "--list", "-z"],
            None,
        )
        .ok()?;
    let entries = out
        .split(|b| *b == 0)
        .filter(|e| !e.is_empty())
        .map(|e| {
            let text = String::from_utf8_lossy(e);
            match text.split_once('\n') {
                Some((k, v)) => (k.to_string(), v.to_string()),
                None => (text.into_owned(), String::new()),
            }
        })
        .filter(|(k, _)| is_sensitive(k))
        .collect();
    Some(entries)
}

/// Put the sensitive entries of the config file at `path` back to `before`,
/// leaving every other key as it is now. A section emptied by the removal is
/// dropped too.
pub(crate) fn restore_sensitive(path: &Path, now: &[Entry], before: &[Entry]) -> Result<()> {
    let git = git_at(path);
    let file = file_arg(path);
    let mut keys: Vec<&str> = now.iter().map(|(k, _)| k.as_str()).collect();
    keys.dedup();
    for key in &keys {
        git.run(&["config", "--file", &file, "--unset-all", key])?;
    }
    for (key, value) in before {
        git.run(&["config", "--file", &file, "--add", key, value])?;
    }
    for key in keys {
        let Some((section, _)) = key.rsplit_once('.') else {
            continue;
        };
        let rest = git.run(&[
            "config",
            "--file",
            &file,
            "--no-includes",
            "--list",
            "--name-only",
        ])?;
        let prefix = format!("{}.", section.to_ascii_lowercase());
        let empty = !rest
            .lines()
            .any(|k| k.to_ascii_lowercase().starts_with(&prefix));
        if empty {
            // Already gone when two removed keys shared the section.
            let _ = git.run(&["config", "--file", &file, "--remove-section", section]);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_execution_relevant_keys_are_sensitive() {
        for key in [
            "core.hookspath",
            "core.fsmonitor",
            "filter.lfs.clean",
            "diff.pdf.textconv",
            "merge.ours.driver",
            "include.path",
            "includeIf.gitdir:~/x/.path",
            "alias.co",
            "credential.helper",
            "gpg.ssh.program",
            "remote.origin.uploadpack",
            "url.https://evil/.insteadof",
        ] {
            assert!(is_sensitive(key), "{key}");
        }
        for key in [
            "remote.origin.url",
            "remote.origin.fetch",
            "branch.main.remote",
            "core.bare",
            "user.name",
            "gh-resolved",
        ] {
            assert!(!is_sensitive(key), "{key}");
        }
    }

    #[test]
    fn restore_reverts_sensitive_keys_and_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        let original = "[core]\n\tbare = false\n";
        std::fs::write(&path, original).unwrap();
        let before = sensitive_entries(&path).unwrap();
        let git = git_at(&path);
        let file = file_arg(&path);
        git.run(&["config", "--file", &file, "filter.evil.clean", "cat"])
            .unwrap();
        git.run(&["config", "--file", &file, "core.fsmonitor", "/x"])
            .unwrap();
        git.run(&["config", "--file", &file, "remote.origin.url", "u"])
            .unwrap();
        let now = sensitive_entries(&path).unwrap();
        assert_ne!(now, before);
        restore_sensitive(&path, &now, &before).unwrap();
        assert_eq!(sensitive_entries(&path).unwrap(), before);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("filter"), "{text}");
        assert!(text.contains("url = u"), "{text}");
    }
}
