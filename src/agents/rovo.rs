//! Rovo CLI keeps a rewritable session_context.json and metadata.json in a
//! UUID directory. Context includes workplace data, so discovery is opt-in
//! and even raw reads use a projection of just the conversation.
use std::borrow::Cow;
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::SystemTime;

use regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use super::common::{SessionBytes, canonicalize_if_exists, strip_home};
use super::entries::{RecordVisitor, SearchKind};
use super::{AgentPlugin, Message, MessageRole};

pub static PLUGIN: RovoPlugin = RovoPlugin { selected: None };
pub struct RovoPlugin {
    selected: Option<(PathBuf, Session)>,
}

const METADATA_LIMIT: u64 = 256 << 10;
const CONTEXT_LIMIT: u64 = 64 << 20;

static UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap()
});

#[derive(Deserialize)]
struct Metadata {
    id: Option<String>,
    workspace_path: Option<String>,
    title: Option<String>,
}

#[derive(Deserialize)]
struct Context {
    id: String,
    workspace_path: Option<String>,
    prompts: HashSet<String>,
    message_history: Vec<Turn>,
}

#[derive(Deserialize)]
struct Turn {
    kind: String,
    timestamp: Option<Value>,
    parts: Vec<Part>,
}

// Ignore tool arguments and all other fields outside the visible transcript.
#[derive(Deserialize)]
struct Part {
    part_kind: String,
    #[serde(default)]
    content: Value,
    timestamp: Option<Value>,
}

#[derive(Clone)]
struct Session {
    id: String,
    cwd: String,
    title: Option<String>,
    messages: Vec<Message>,
}

fn file_mtime(path: &Path, limit: u64) -> Option<SystemTime> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > limit {
        return None;
    }
    meta.modified().ok()
}

// Bound both parts, including a snapshot that grows during the read.
fn read_json<T: serde::de::DeserializeOwned>(path: &Path, limit: u64) -> Option<T> {
    file_mtime(path, limit)?;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    let file = options.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > limit {
        return None;
    }
    let mut bytes = Vec::new();
    (&file).take(limit + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 != meta.len()
        || file.metadata().ok()?.modified().ok()? != meta.modified().ok()?
    {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn session_dir(path: &Path) -> Option<(&Path, &str)> {
    let dir = path.parent()?;
    let id = dir.file_name()?.to_str()?;
    if path.file_name()? != "session_context.json"
        || !UUID.is_match(id)
        || !fs::symlink_metadata(dir).ok()?.is_dir()
        || !fs::symlink_metadata(dir.parent()?).ok()?.is_dir()
    {
        return None;
    }
    Some((dir, id))
}

fn read_session(path: &Path) -> Option<Session> {
    let (dir, id) = session_dir(path)?;
    let meta = read_json::<Metadata>(&dir.join("metadata.json"), METADATA_LIMIT)?;
    let ctx = read_json::<Context>(path, CONTEXT_LIMIT)?;
    if ctx.id != id || meta.id.is_some_and(|value| value != id) {
        return None;
    }
    let cwd = meta.workspace_path.or(ctx.workspace_path.clone())?;
    if !Path::new(&cwd).is_absolute()
        || cwd.contains(char::is_control)
        || ctx.workspace_path.is_some_and(|value| value != cwd)
    {
        return None;
    }
    let mut messages = Vec::new();
    for turn in ctx.message_history {
        let (part_kind, build): (_, fn(String) -> Message) = match turn.kind.as_str() {
            "request" => ("user-prompt", Message::user),
            "response" if !messages.is_empty() => ("text", Message::assistant),
            _ => continue,
        };
        let mut texts = Vec::new();
        let mut time = turn.timestamp.as_ref();
        for part in &turn.parts {
            if part.part_kind != part_kind {
                continue;
            }
            let Some(text) = part.content.as_str() else {
                continue;
            };
            // Injected context can itself be a user-prompt part. Only the
            // separate list of typed prompts identifies what the user said.
            if text.trim().is_empty() || (part_kind == "user-prompt" && !ctx.prompts.contains(text))
            {
                continue;
            }
            texts.push(text);
            time = time.or(part.timestamp.as_ref());
        }
        if !texts.is_empty() {
            messages.push(build(texts.join("\n\n")).at(time));
        }
    }
    if messages.is_empty() {
        return None;
    }
    Some(Session {
        id: ctx.id,
        cwd,
        title: meta
            .title
            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|s| !s.is_empty()),
        messages,
    })
}

impl RovoPlugin {
    fn session(&self, path: &Path) -> Option<Cow<'_, Session>> {
        match &self.selected {
            Some((selected, session)) => (selected == path).then_some(Cow::Borrowed(session)),
            None => read_session(path).map(Cow::Owned),
        }
    }
}

impl AgentPlugin for RovoPlugin {
    fn id(&self) -> &'static str {
        "rovo"
    }
    fn description(&self) -> &'static str {
        "Rovo CLI (Atlassian, opt-in via extra_patterns)"
    }
    fn project_desc(&self) -> &'static str {
        "workspace_path in the Rovo session"
    }
    // Let ~/.ahrc extra_patterns supply both the glob and path marker.
    fn glob_patterns(&self) -> &'static [&'static str] {
        &[]
    }
    fn path_markers(&self) -> &'static [&'static str] {
        &[]
    }
    fn can_resume(&self) -> bool {
        true
    }

    fn session_mtime(&self, path: &Path) -> Option<SystemTime> {
        let (dir, _) = session_dir(path)?;
        let updated = file_mtime(&dir.join("metadata.json"), METADATA_LIMIT)?;
        Some(updated.max(file_mtime(path, CONTEXT_LIMIT)?))
    }

    fn prepare_session(&self, path: &Path) -> Result<Option<Box<dyn AgentPlugin>>, String> {
        let session = read_session(path).ok_or("Invalid Rovo session")?;
        Ok(Some(Box::new(Self {
            selected: Some((path.to_owned(), session)),
        })))
    }

    fn cheap_session_bytes(&self, _path: &Path) -> bool {
        false
    }

    fn session_bytes(&self, path: &Path) -> Option<SessionBytes> {
        let mut bytes = Vec::new();
        for message in &self.session(path)?.messages {
            let role = match message.role {
                MessageRole::User => "user",
                MessageRole::Assistant => "assistant",
            };
            let record = serde_json::json!({"role":role, "text":message.text, "time":message.time});
            serde_json::to_writer(&mut bytes, &record).ok()?;
            bytes.push(b'\n');
        }
        Some(SessionBytes::Owned(bytes))
    }

    fn raw_content(&self, path: &Path) -> Option<String> {
        String::from_utf8(self.session_bytes(path)?.to_vec()).ok()
    }

    fn iter_messages(&self, path: &Path, visit: &mut dyn FnMut(Message) -> bool) {
        if let Some(session) = self.session(path) {
            for message in &session.messages {
                if !visit(message.clone()) {
                    break;
                }
            }
        }
    }

    fn iter_search_records(&self, path: &Path, visit: &mut RecordVisitor<'_>) {
        self.iter_messages(path, &mut |msg| {
            visit.record(|emit| emit(SearchKind::from_role(msg.role), &msg.text))
        });
    }

    fn resolve_cwd(&self, path: &Path, _home: &Path) -> Option<String> {
        Some(canonicalize_if_exists(&self.session(path)?.cwd))
    }

    fn resolve_project(&self, path: &Path, home: &Path) -> Option<String> {
        self.resolve_cwd(path, home)
            .map(|cwd| strip_home(&cwd, home))
    }

    fn resolve_title(&self, path: &Path, _home: &Path) -> Option<String> {
        self.session(path)?.title.clone()
    }

    fn may_match_session_id(&self, path: &Path, prefix: &str) -> bool {
        // read_session requires the context id to equal the directory UUID.
        path.parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .is_some_and(|id| id.starts_with(prefix))
    }

    fn resolve_resume_id(&self, path: &Path, _home: &Path) -> Option<String> {
        Some(self.session(path)?.id.clone())
    }

    fn resume_args(&self, path: &Path, home: &Path) -> Option<Vec<String>> {
        let id = self.resolve_resume_id(path, home)?;
        Some(vec!["rovo".into(), "run".into(), "--restore".into(), id])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn id_prefilter_uses_only_the_parent_uuid() {
        let id = "08d49ef2-7d64-431f-be89-5e0f334c781a";
        let path = Path::new(id).join("session_context.json");
        assert!(PLUGIN.may_match_session_id(&path, id));
        assert!(PLUGIN.may_match_session_id(&path, "08d49ef2"));
        assert!(!PLUGIN.may_match_session_id(&path, "08D49EF2"));
        assert!(!PLUGIN.may_match_session_id(&path, "7d64"));
        assert!(!PLUGIN.may_match_session_id(&path, "session"));
    }

    #[test]
    fn discovery_only_stats_the_pair_before_selection() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("08d49ef2-7d64-431f-be89-5e0f334c781a");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("session_context.json");
        let meta = dir.join("metadata.json");
        // Both are present, but neither is valid JSON. The collector must
        // still be able to rank the pair without decoding either file.
        fs::write(&path, [0xff]).unwrap();
        assert!(PLUGIN.session_mtime(&path).is_none());
        fs::write(&meta, [0xff]).unwrap();
        let stamp = |file: &Path, seconds| {
            let updated = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
            fs::OpenOptions::new()
                .write(true)
                .open(file)
                .unwrap()
                .set_modified(updated)
                .unwrap();
            updated
        };
        stamp(&path, 1000);
        let newer = stamp(&meta, 2000);
        assert_eq!(PLUGIN.session_mtime(&path), Some(newer));
        let latest = stamp(&path, 3000);
        assert_eq!(PLUGIN.session_mtime(&path), Some(latest));
        assert!(PLUGIN.prepare_session(&path).is_err());
        assert!(PLUGIN.session_bytes(&path).is_none());
        fs::write(&meta, "").unwrap();
        assert!(PLUGIN.session_mtime(&path).is_none());
    }

    #[test]
    fn require_consistent_regular_files_on_every_read() {
        let tmp = tempfile::tempdir().unwrap();
        let id = "08d49ef2-7d64-431f-be89-5e0f334c781a";
        let dir = tmp.path().join(id);
        fs::create_dir(&dir).unwrap();
        let path = dir.join("session_context.json");
        let meta = dir.join("metadata.json");
        let ctx = json!({"id":id, "workspace_path":tmp.path(),"prompts":["find"],
            "message_history":[{"kind":"request","parts":[{"part_kind":"user-prompt","content":"find"}]}]});
        let rejected = || {
            assert!(PLUGIN.prepare_session(&path).is_err());
            assert!(PLUGIN.session_bytes(&path).is_none());
            assert!(PLUGIN.resume_args(&path, tmp.path()).is_none());
        };
        fs::write(&path, ctx.to_string()).unwrap();
        rejected();
        for bad in [json!({"id":"other"}), json!({"workspace_path":"different"})] {
            fs::write(&meta, bad.to_string()).unwrap();
            rejected();
        }
        fs::write(&meta, "{}").unwrap();
        assert_eq!(
            PLUGIN.resolve_resume_id(&path, tmp.path()).as_deref(),
            Some(id)
        );
        for key in ["id", "prompts", "message_history"] {
            let mut invalid = ctx.clone();
            invalid[key] = Value::Null;
            fs::write(&path, invalid.to_string()).unwrap();
            rejected();
        }
        fs::write(&path, "{").unwrap();
        rejected();
        #[cfg(unix)]
        {
            let other = tmp.path().join("other.json");
            fs::write(&other, ctx.to_string()).unwrap();
            fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(other, &path).unwrap();
            assert!(PLUGIN.session_mtime(&path).is_none());
            rejected();
        }
    }
}
