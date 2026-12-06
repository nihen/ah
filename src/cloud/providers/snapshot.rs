//! On-disk snapshot cache reading and `AgentPlugin` implementation.
use super::codex_app::app_thread_of_snapshot;
use super::{Kind, browser_args, source_for_path, url_for_path};
use crate::agents::entries::{RecordVisitor, SearchKind};
use crate::agents::{AgentPlugin, Message};
use crate::cloud::MAX_BODY;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::SystemTime;

#[derive(Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct Line {
    pub(super) role: String,
    pub(super) text: String,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Snapshot {
    pub(super) fetched: u64,
    #[serde(default = "messages_coverage")]
    pub(super) coverage: String,
    pub(super) modified: Option<u64>,
    pub(super) title: String,
    pub(super) created: Option<u64>,
    pub(super) revision: Option<String>,
    pub(super) messages: Vec<Line>,
    /// Where an incomplete transcript continues: a long Codex Cloud thread
    /// is fetched over several refreshes, keeping what was read so far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) cursor: Option<String>,
    /// The checkpoint's transcript was read across a change of the thread,
    /// so the finished one is fetched again from the start.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) across_change: bool,
    /// The client that created a Codex Cloud conversation, as the service
    /// names it (`codex_work_web`, ...); only its conversation list has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) originator: Option<String>,
    /// How the conversation was started, as the service names it (`user`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) thread_source: Option<String>,
}

/// The first line of the first prompt, as the title of a conversation the
/// service left untitled.
fn first_prompt_title(lines: &[Line]) -> Option<String> {
    lines
        .iter()
        .find(|line| line.role == "user")
        .and_then(|line| line.text.lines().find(|l| !l.trim().is_empty()))
        .map(|line| line.trim().chars().take(180).collect())
}

pub(super) fn messages_coverage() -> String {
    "messages".into()
}

#[cfg(unix)]
pub(super) fn open_snapshot(path: &Path) -> Option<fs::File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let m = file.metadata().ok()?;
    if !m.is_file()
        || m.len() > MAX_BODY
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o077 != 0
    {
        return None;
    }
    Some(file)
}

#[cfg(not(unix))]
pub(super) fn open_snapshot(_: &Path) -> Option<fs::File> {
    None
}

pub(super) fn bytes(path: &Path) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    open_snapshot(path)?
        .take(MAX_BODY + 1)
        .read_to_end(&mut body)
        .ok()?;
    (body.len() as u64 <= MAX_BODY).then_some(body)
}

pub(super) fn read(path: &Path) -> Option<Snapshot> {
    serde_json::from_slice(&bytes(path)?).ok()
}

pub(crate) struct SnapshotPlugin;
pub(crate) static PLUGIN: SnapshotPlugin = SnapshotPlugin;

impl AgentPlugin for SnapshotPlugin {
    fn id(&self) -> &'static str {
        "cloud-snapshot"
    }
    fn description(&self) -> &'static str {
        "Read-only cloud conversation cache"
    }
    fn glob_patterns(&self) -> &'static [&'static str] {
        &[]
    }
    fn path_markers(&self) -> &'static [&'static str] {
        &[]
    }
    fn session_bytes(&self, path: &Path) -> Option<crate::agents::common::SessionBytes> {
        Some(crate::agents::common::SessionBytes::Owned(bytes(path)?))
    }
    fn raw_content(&self, path: &Path) -> Option<String> {
        let data = read(path)?;
        if !data.messages.is_empty() {
            return String::from_utf8(bytes(path)?).ok();
        }
        Some(data.title)
    }
    fn iter_messages(&self, path: &Path, visit: &mut dyn FnMut(Message) -> bool) {
        if let Some(data) = read(path) {
            messages(data, visit);
        }
    }
    fn iter_search_records(&self, path: &Path, visit: &mut RecordVisitor<'_>) {
        self.iter_messages(path, &mut |message| {
            visit.record(|emit| emit(SearchKind::from_role(message.role), &message.text))
        });
    }
    fn iter_messages_from_bytes(
        &self,
        _path: &Path,
        bytes: &[u8],
        visit: &mut dyn FnMut(Message) -> bool,
    ) {
        if let Ok(data) = serde_json::from_slice(bytes) {
            messages(data, visit);
        }
    }
    fn session_id(&self, path: &Path, _home: &Path) -> Option<String> {
        Some(path.file_stem()?.to_str()?.to_owned())
    }
    fn session_created(&self, path: &Path) -> Option<SystemTime> {
        crate::cloud::epoch(read(path)?.created? as f64)
    }
    fn resolve_title(&self, path: &Path, _home: &Path) -> Option<String> {
        let snapshot = read(path)?;
        // Some services leave a conversation untitled (an empty title, or
        // just its id); show its first prompt instead.
        let title = if snapshot.title.trim().is_empty()
            || path
                .file_stem()
                .is_some_and(|id| id == snapshot.title.as_str())
        {
            // The Codex app may know the title the service left out.
            source_for_path(path)
                .filter(|s| s.kind == Kind::Codex)
                .and_then(|_| app_thread_of_snapshot(snapshot.created))
                .map(|t| t.title.trim().to_owned())
                .filter(|t| !t.is_empty())
                .or_else(|| first_prompt_title(&snapshot.messages))
                .unwrap_or(snapshot.title)
        } else {
            snapshot.title
        };
        Some(format!("[cloud:{}] {}", snapshot.coverage, title))
    }
    fn resume_args(&self, path: &Path, _home: &Path) -> Option<Vec<String>> {
        let url = url_for_path(path)?;
        (!url.is_empty()).then(|| browser_args(url))
    }
}

fn messages(data: Snapshot, visit: &mut dyn FnMut(Message) -> bool) {
    for line in data.messages {
        let m = match line.role.as_str() {
            "user" => Message::user(line.text),
            "assistant" => Message::assistant(line.text),
            _ => continue,
        };
        if !visit(m) {
            break;
        }
    }
}
