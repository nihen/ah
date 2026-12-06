//! Codex desktop app catalog lookup for untitled Cloud conversations.
use super::snapshot::read;
use super::{Kind, active, source_for_path};
use crate::config;
use std::fs;
use std::path::{Path, PathBuf};

/// A conversation in the Codex desktop app's own catalog
/// (`<CODEX_HOME>/sqlite/codex.db`). The app lists Cloud conversations (made
/// e.g. by the ChatGPT app's browser) under its own thread id and with a
/// title the Cloud service does not return; they are matched to ah's
/// snapshots by creation time.
pub(super) struct AppThread {
    pub(super) id: String,
    pub(super) title: String,
    pub(super) created: f64,
}

/// The app's Cloud conversations of the signed-in account, read once;
/// empty without the app or a Codex Cloud login.
fn app_threads() -> &'static [AppThread] {
    static THREADS: std::sync::OnceLock<Vec<AppThread>> = std::sync::OnceLock::new();
    THREADS.get_or_init(|| {
        let (Some(base), Ok(login)) = (config::resolve_agent_base("codex"), crate::cloud::source())
        else {
            return Vec::new();
        };
        // Rows are tied to a login by its user id; without it, none are used.
        let Some(user) = login.user.as_deref() else {
            return Vec::new();
        };
        let host = format!("chatgpt:{}:{user}", login.account);
        read_app_threads(&base.join("sqlite/codex.db"), &host).unwrap_or_default()
    })
}

/// A temporary directory for the catalog snapshot, readable only by the
/// owner: the copy holds the user's thread titles and paths.
pub(super) fn private_catalog_dir() -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

/// Rows of the app catalog `db` for the login's `host`
/// (`chatgpt:<account>:<user>`). The live database is in WAL mode; it is
/// copied, with its log, and the copy is read, so nothing is written next
/// to the app's files.
fn read_app_threads(db: &Path, host: &str) -> Option<Vec<AppThread>> {
    if !db.is_file() {
        return None;
    }
    let dir = private_catalog_dir().ok()?;
    let copy = dir.path().join("codex.db");
    fs::copy(db, &copy).ok()?;
    let wal = PathBuf::from(format!("{}-wal", db.display()));
    if wal.is_file() {
        fs::copy(&wal, dir.path().join("codex.db-wal")).ok()?;
    }
    let conn = rusqlite::Connection::open(&copy).ok()?;
    let mut stmt = conn
        .prepare(
            "SELECT thread_id, display_title, source_created_at FROM local_thread_catalog \
             WHERE source_kind = 'chatgpt' AND missing_candidate = 0 AND host_id = ?1",
        )
        .ok()?;
    let rows = stmt
        .query_map([host], |row| {
            Ok(AppThread {
                id: row.get(0)?,
                title: row.get(1)?,
                created: row.get(2)?,
            })
        })
        .ok()?
        .flatten()
        .collect();
    Some(rows)
}

/// How much later the app records a thread than the Cloud service's
/// whole-second creation time: measured 0.3 to 1.2 seconds, while the app's
/// threads are many seconds apart.
const APP_CREATED_LAG: std::ops::RangeInclusive<f64> = 0.0..=1.5;

fn app_lag_matches(app: f64, cloud: u64) -> bool {
    APP_CREATED_LAG.contains(&(app - cloud as f64))
}

/// The app thread created right after `created`, if exactly one was.
fn app_thread_at(created: Option<u64>) -> Option<&'static AppThread> {
    let created = created?;
    let mut near = app_threads()
        .iter()
        .filter(|t| app_lag_matches(t.created, created));
    let found = near.next()?;
    near.next().is_none().then_some(found)
}

fn codex_snapshot_paths() -> impl Iterator<Item = PathBuf> {
    active(Some("codex"))
        .into_iter()
        .filter(|s| s.kind == Kind::Codex)
        .flat_map(|s| fs::read_dir(&s.cache).into_iter().flatten().flatten())
        .map(|entry| entry.path())
        .filter(|path| source_for_path(path).is_some())
}

/// Creation times of the Codex Cloud snapshots, with how many share each.
fn codex_snapshot_times() -> &'static std::collections::HashMap<u64, usize> {
    static TIMES: std::sync::OnceLock<std::collections::HashMap<u64, usize>> =
        std::sync::OnceLock::new();
    TIMES.get_or_init(|| {
        let mut times = std::collections::HashMap::new();
        for path in codex_snapshot_paths() {
            if let Some(created) = read(&path).and_then(|s| s.created) {
                *times.entry(created).or_insert(0) += 1;
            }
        }
        times
    })
}

/// The app thread of the snapshot created at `created`, when the two match
/// one to one: no other app thread, and no other snapshot, at that time.
pub(super) fn app_thread_of_snapshot(created: Option<u64>) -> Option<&'static AppThread> {
    if app_threads().is_empty() {
        return None;
    }
    let thread = app_thread_at(created)?;
    let snapshots: usize = codex_snapshot_times()
        .iter()
        .filter(|(t, _)| app_lag_matches(thread.created, **t))
        .map(|(_, n)| n)
        .sum();
    (snapshots == 1).then_some(thread)
}

/// The Codex Cloud snapshot of the app thread `id`, so the id the app shows
/// works with `ah show` and `ah resume`.
pub(crate) fn app_thread_path(id: &str) -> Option<PathBuf> {
    let thread = app_threads().iter().find(|t| t.id == id)?;
    let mut found = codex_snapshot_paths().filter(|path| {
        app_thread_of_snapshot(read(path).and_then(|s| s.created))
            .is_some_and(|t| t.id == thread.id)
    });
    let path = found.next()?;
    found.next().is_none().then_some(path)
}
