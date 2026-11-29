//! Filesystem path helpers shared by the CLI and MCP server.
//!
//! The single source of truth for `OHARA_HOME` resolution and per-repo
//! index database paths. CLI and MCP both call these so the layout stays
//! consistent.

use crate::types::RepoId;
use crate::{OhraError, Result};
use std::path::PathBuf;

/// Resolve the on-disk root for ohara state.
///
/// Honors `$OHARA_HOME` if set (made absolute against the current
/// directory when relative); otherwise falls back to `$HOME/.ohara`
/// (or `$USERPROFILE/.ohara` on Windows). Returns `OhraError::Config`
/// if no suitable home directory is set.
pub fn ohara_home() -> Result<PathBuf> {
    let user = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok();
    home_from(std::env::var("OHARA_HOME").ok(), user)
}

/// [`ohara_home`] from explicit values (no environment access): `ohara_home`
/// (`$OHARA_HOME`) wins, else `<user_home>/.ohara`.
fn home_from(ohara_home: Option<String>, user_home: Option<String>) -> Result<PathBuf> {
    if let Some(s) = ohara_home {
        // Absolute once, here: git runs from the repo or a task worktree
        // while files resolve against the process cwd, so a relative home
        // would point the two at different places.
        return std::path::absolute(&s)
            .map_err(|e| OhraError::Config(format!("resolving OHARA_HOME {s:?}: {e}")));
    }
    let home = user_home.ok_or_else(|| OhraError::Config("HOME or USERPROFILE not set".into()))?;
    Ok(PathBuf::from(home).join(".ohara"))
}

/// Per-repo SQLite index database path: `<ohara_home>/<repo_id>/index.sqlite`.
pub fn index_db_path(id: &RepoId) -> Result<PathBuf> {
    Ok(ohara_home()?.join(id.as_str()).join("index.sqlite"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests in this module mutate process-global env vars; serialize them
    /// behind a Mutex so they don't race when run concurrently.
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        use std::sync::{Mutex, OnceLock};
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn relative_ohara_home_is_made_absolute() {
        let p = home_from(Some("rel/ohara".into()), None).unwrap();
        assert!(p.is_absolute(), "{}", p.display());
        assert!(p.ends_with("rel/ohara"));
        let p = home_from(None, Some("/h".into())).unwrap();
        assert_eq!(p, PathBuf::from("/h/.ohara"));
        assert!(home_from(None, None).is_err());
    }

    #[test]
    fn ohara_home_uses_env_when_set() {
        let _g = env_lock();
        std::env::set_var("OHARA_HOME", "/tmp/ohara-test-home");
        let p = ohara_home().expect("ohara_home should succeed when OHARA_HOME set");
        assert_eq!(p, PathBuf::from("/tmp/ohara-test-home"));
        std::env::remove_var("OHARA_HOME");
    }

    #[test]
    fn ohara_home_falls_back_to_home() {
        let _g = env_lock();
        std::env::remove_var("OHARA_HOME");
        std::env::set_var("HOME", "/tmp/fake-home");
        let p = ohara_home().expect("ohara_home should fall back to HOME");
        assert_eq!(p, PathBuf::from("/tmp/fake-home/.ohara"));
    }

    #[test]
    fn index_db_path_joins_repo_id_and_filename() {
        let _g = env_lock();
        std::env::set_var("OHARA_HOME", "/tmp/ohara-idx-test");
        let id = RepoId::from_parts("deadbeef", "/Users/x/foo");
        let p = index_db_path(&id).expect("index_db_path should succeed");
        assert_eq!(
            p,
            PathBuf::from(format!("/tmp/ohara-idx-test/{}/index.sqlite", id.as_str()))
        );
        std::env::remove_var("OHARA_HOME");
    }
}
