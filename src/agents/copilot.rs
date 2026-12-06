use super::entries::{RecordVisitor, SearchKind as K, TypedVisitor};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use regex::Regex;

use super::AgentPlugin;
use super::Message;
use super::common::{
    for_each_jsonl_value, for_each_jsonl_value_bytes, format_mtime, is_pid_alive,
    process_start_time, strip_home, visit_tool_call, visit_tool_output,
};
use super::{MemoryKind, MemorySource};

static RE_COPILOT_SESSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(.*/session-state/[^/]+)/.*").unwrap());

pub static PLUGIN: CopilotPlugin = CopilotPlugin;

pub struct CopilotPlugin;

impl CopilotPlugin {
    fn session_dir(path: &Path) -> Option<PathBuf> {
        RE_COPILOT_SESSION
            .captures(&path.to_string_lossy())
            .map(|caps| PathBuf::from(&caps[1]))
    }

    fn read_workspace_field(path: &Path, field: &str) -> Option<String> {
        let session_dir = Self::session_dir(path)?;
        let content = fs::read_to_string(session_dir.join("workspace.yaml")).ok()?;
        yaml_scalar(&content, field).filter(|value| !value.is_empty())
    }

    fn events_path(path: &Path) -> Option<PathBuf> {
        Self::session_dir(path).map(|d| d.join("events.jsonl"))
    }

    fn workspace_path(path: &Path) -> PathBuf {
        Self::session_dir(path).map_or_else(|| path.to_path_buf(), |d| d.join("workspace.yaml"))
    }

    /// A `workspace.yaml` timestamp (RFC 3339, written in UTC).
    fn workspace_time(path: &Path, field: &str) -> Option<SystemTime> {
        let ts = Self::read_workspace_field(path, field)?;
        crate::datetime::parse_rfc3339(&ts).and_then(|t| SystemTime::try_from(t).ok())
    }
}

/// Whether a line continues the current value (indented or blank) rather
/// than starting the next top-level key.
fn is_continuation(line: &str) -> bool {
    line.trim().is_empty() || line.starts_with([' ', '\t'])
}

/// Read a top-level scalar from the flat YAML mapping Copilot writes to
/// `workspace.yaml`: plain, single-/double-quoted, or block (`|`, `>`) values.
/// A plain `null` / `~` and a malformed quoted value count as absent.
fn yaml_scalar(content: &str, field: &str) -> Option<String> {
    let mut lines = content.lines();
    let rest = lines.by_ref().find_map(|line| {
        line.strip_prefix(field)
            .and_then(|rest| rest.strip_prefix(':'))
            .filter(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
    })?;
    let rest = rest.trim();
    let mut continuation = lines.take_while(|line| is_continuation(line));
    if rest.starts_with(['|', '>']) {
        let folded = rest.starts_with('>');
        let block: Vec<&str> = continuation.collect();
        let indent = block
            .iter()
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.len() - line.trim_start().len())
            .min()
            .unwrap_or(0);
        let body: Vec<&str> = block
            .iter()
            .map(|line| line.get(indent..).unwrap_or("").trim_end())
            .collect();
        let text = if folded {
            // Folded style joins lines with spaces; a blank line is a newline.
            body.split(|line| line.is_empty())
                .map(|para| para.join(" "))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            body.join("\n")
        };
        return Some(text.trim().to_string());
    }
    if let Some(quoted) = rest.strip_prefix('\'') {
        return unquote(quoted, &mut continuation, false);
    }
    if let Some(quoted) = rest.strip_prefix('"') {
        return unquote(quoted, &mut continuation, true);
    }
    if matches!(rest, "null" | "Null" | "NULL" | "~") {
        return None;
    }
    Some(rest.to_string())
}

/// Body of a quoted scalar: `''` escapes a quote in single-quoted style,
/// backslash escapes apply in double-quoted style. A scalar that continues
/// onto following (indented) lines is folded with spaces. `None` when the
/// closing quote is missing.
fn unquote<'a>(
    first: &'a str,
    rest: &mut impl Iterator<Item = &'a str>,
    double: bool,
) -> Option<String> {
    let quote = if double { '"' } else { '\'' };
    let mut out = String::new();
    let mut line = first;
    loop {
        let mut chars = line.chars().peekable();
        // A `\` at the end of a double-quoted line joins the next line
        // without the folding space.
        let mut escaped_break = false;
        while let Some(c) = chars.next() {
            if c == quote {
                if !double && chars.peek() == Some(&'\'') {
                    chars.next();
                    out.push('\'');
                    continue;
                }
                return Some(out);
            }
            if double && c == '\\' {
                if chars.peek().is_none() {
                    escaped_break = true;
                } else {
                    push_escape(&mut out, &mut chars)?;
                }
                continue;
            }
            out.push(c);
        }
        // Line folding: blank lines become newlines; otherwise a single break
        // becomes a space, or nothing after an escaped break.
        let mut blank_lines = 0;
        line = loop {
            let next = rest.next()?;
            if next.trim().is_empty() {
                blank_lines += 1;
            } else {
                break next.trim_start();
            }
        };
        if !escaped_break {
            out.truncate(out.trim_end_matches([' ', '\t']).len());
        }
        if blank_lines > 0 {
            out.extend(std::iter::repeat_n('\n', blank_lines));
        } else if !escaped_break {
            out.push(' ');
        }
    }
}

/// Decode one YAML double-quoted escape (the part after `\`).
fn push_escape(out: &mut String, chars: &mut impl Iterator<Item = char>) -> Option<()> {
    let hex = |chars: &mut dyn Iterator<Item = char>, len: usize| {
        let digits: String = chars.take(len).collect();
        u32::from_str_radix(&digits, 16)
            .ok()
            .and_then(char::from_u32)
    };
    let decoded = match chars.next()? {
        '0' => '\0',
        'a' => '\x07',
        'b' => '\x08',
        't' | '\t' => '\t',
        'n' => '\n',
        'v' => '\x0b',
        'f' => '\x0c',
        'r' => '\r',
        'e' => '\x1b',
        ' ' => ' ',
        'N' => '\u{85}',
        '_' => '\u{a0}',
        'L' => '\u{2028}',
        'P' => '\u{2029}',
        'x' => hex(chars, 2)?,
        'u' => hex(chars, 4)?,
        'U' => hex(chars, 8)?,
        other => other,
    };
    out.push(decoded);
    Some(())
}

fn copilot_message_from_value(val: &serde_json::Value) -> Option<Message> {
    // Tool-call-only assistant turns carry an empty `content`.
    let text = val
        .pointer("/data/content")
        .and_then(|v| v.as_str())
        .filter(|text| !text.trim().is_empty())?;
    match val.get("type").and_then(|v| v.as_str()) {
        Some("user.message") => Some(Message::user(text.to_string()).at(val.get("timestamp"))),
        Some("assistant.message") => {
            Some(Message::assistant(text.to_string()).at(val.get("timestamp")))
        }
        _ => None,
    }
}

impl AgentPlugin for CopilotPlugin {
    fn id(&self) -> &'static str {
        "copilot"
    }

    fn description(&self) -> &'static str {
        "GitHub Copilot CLI"
    }

    fn can_resume(&self) -> bool {
        true
    }
    fn prompts_in_session_json(&self) -> bool {
        true
    }
    fn search_texts_in_session_json(&self) -> bool {
        true
    }
    fn search_texts_per_jsonl_line(&self) -> bool {
        true
    }

    fn can_detect_running(&self) -> bool {
        // Needs a pid liveness check, which is only implemented on Unix.
        cfg!(unix)
    }

    fn can_memory(&self) -> bool {
        true
    }
    fn can_follow(&self) -> bool {
        true
    }

    fn follow_path(&self, path: &Path) -> Option<PathBuf> {
        Self::events_path(path).filter(|p| p.is_file())
    }

    fn messages_from_value(&self, val: &serde_json::Value) -> Vec<Message> {
        copilot_message_from_value(val).into_iter().collect()
    }

    fn global_memory_sources(&self, home: &Path) -> Vec<MemorySource> {
        let base =
            crate::config::resolve_agent_base(self.id()).unwrap_or_else(|| home.join(".copilot"));
        vec![
            MemorySource::new(&base, "copilot-instructions.md", MemoryKind::Instruction),
            MemorySource::new(&base, "skills/*/SKILL.md", MemoryKind::Skill),
        ]
    }

    fn project_memory_sources(&self, dir: &Path) -> Vec<MemorySource> {
        vec![
            MemorySource::new(
                dir,
                ".github/copilot-instructions.md",
                MemoryKind::Instruction,
            ),
            // Path-specific instructions (`applyTo` frontmatter).
            MemorySource::new(
                dir,
                ".github/instructions/**/*.instructions.md",
                MemoryKind::Rule,
            ),
            MemorySource::new(dir, ".github/skills/*/SKILL.md", MemoryKind::Skill),
        ]
    }

    fn project_desc(&self) -> &'static str {
        "basename of cwd (raw: home-relative path of cwd)"
    }

    fn glob_patterns(&self) -> &'static [&'static str] {
        &[".copilot/session-state/*/workspace.yaml"]
    }

    fn path_markers(&self) -> &'static [&'static str] {
        &["/.copilot/"]
    }

    fn search_path(&self, path: &Path) -> PathBuf {
        Self::events_path(path).unwrap_or_else(|| path.to_path_buf())
    }

    /// The session's last activity: `events.jsonl` keeps growing after
    /// `workspace.yaml` stops changing.
    fn session_mtime(&self, path: &Path) -> Option<SystemTime> {
        let mtime = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
        let yaml = mtime(&Self::workspace_path(path));
        let events = Self::events_path(path).and_then(|p| mtime(&p));
        yaml.max(events).or_else(|| mtime(path))
    }

    /// Size of the session data: `events.jsonl` holds the conversation,
    /// `workspace.yaml` only metadata.
    fn session_size(&self, path: &Path) -> Option<u64> {
        let size = |p: &Path| fs::metadata(p).map(|m| m.len()).ok();
        Self::events_path(path)
            .and_then(|p| size(&p))
            .or_else(|| size(path))
    }

    fn session_created(&self, path: &Path) -> Option<SystemTime> {
        Self::workspace_time(path, "created_at").or_else(|| {
            fs::metadata(Self::workspace_path(path))
                .and_then(|m| m.created())
                .ok()
        })
    }

    /// The models that actually answered; `session.start` only records the
    /// selection, which may be `auto`. Older logs name the model on tool
    /// executions and at shutdown but not on assistant messages. At shutdown
    /// the models that received requests are the keys of `modelMetrics`
    /// (`currentModel` is only the selection, even with no reply).
    fn resolve_models(&self, path: &Path) -> Option<super::common::ModelList> {
        let data = super::common::mmap_file(&Self::events_path(path)?)?;
        let finder = memchr::memmem::Finder::new(b"odel");
        // Replies naming no model and run starts still bear on who
        // answered last.
        let reply = memchr::memmem::Finder::new(b"assistant.message");
        let run = memchr::memmem::Finder::new(b"\"session.");
        let mut models = super::common::ModelList::default();
        for line in super::common::jsonl_lines(&data) {
            if finder.find(line).is_none() && reply.find(line).is_none() && run.find(line).is_none()
            {
                continue;
            }
            const PATHS: &[&[&str]] = &[&["type"], &["data", "model"], &["data", "modelMetrics"]];
            let Some(val) = super::common::parse_json_paths(line, PATHS) else {
                continue;
            };
            let kind = val.get("type").and_then(|v| v.as_str());
            if matches!(kind, Some("session.start" | "session.resume")) {
                models.start_run();
                continue;
            }
            let Some(data) = val.get("data") else {
                continue;
            };
            match kind {
                Some(kind @ ("assistant.message" | "tool.execution_complete")) => {
                    match data.get("model").and_then(|v| v.as_str()) {
                        Some(model) => models.push(model),
                        None if kind == "assistant.message" => models.push_unnamed(),
                        None => {}
                    }
                }
                Some("session.shutdown") if data.get("modelMetrics").is_some() => {
                    // `Value` sorts object keys; read them in written order.
                    if let Ok(event) = serde_json::from_slice::<ShutdownEvent>(line) {
                        // Models that received requests, in first-use order.
                        // They fill in models older replies do not name.
                        models.push_metered(&event.data.model_metrics.0);
                    }
                }
                _ => {}
            }
        }
        models.merge_metered();
        models.non_empty()
    }

    fn iter_messages(&self, path: &Path, visit: &mut dyn FnMut(Message) -> bool) {
        let Some(events_path) = Self::events_path(path) else {
            return;
        };
        for_each_jsonl_value(&events_path, |val| match copilot_message_from_value(val) {
            Some(message) => visit(message),
            None => true,
        });
    }

    /// Messages plus tool calls (`tool.execution_start`: tool name and
    /// arguments) and tool results (`tool.execution_complete`).
    fn iter_search_records(&self, path: &Path, visit: &mut RecordVisitor<'_>) {
        if let Some(data) = self.session_bytes(path) {
            for_each_jsonl_value_bytes(&data, |val| {
                visit.record(|emit| visit_search_record(val, emit))
            });
        }
    }

    fn iter_search_texts(&self, path: &Path, visit: &mut dyn FnMut(&str) -> bool) {
        if let Some(bytes) = self.session_bytes(path) {
            self.iter_search_texts_from_bytes(path, &bytes, visit);
        }
    }

    /// `data` is `session_bytes`, i.e. `events.jsonl`.
    fn iter_search_texts_from_bytes(
        &self,
        _path: &Path,
        data: &[u8],
        visit: &mut dyn FnMut(&str) -> bool,
    ) {
        for_each_jsonl_value_bytes(data, |val| {
            visit_search_record(val, &mut |_, text| visit(text))
        });
    }

    fn resolve_project(&self, path: &Path, home: &Path) -> Option<String> {
        if let Some(cwd) = self.resolve_cwd(path, home) {
            Some(strip_home(&cwd, home))
        } else {
            Self::session_dir(path)
                .and_then(|dir| dir.file_name().map(|f| f.to_string_lossy().to_string()))
                .or_else(|| Some("?".to_string()))
        }
    }

    fn resolve_date(&self, path: &Path, mtime: SystemTime) -> Option<String> {
        let modified = self
            .session_mtime(path)
            .or_else(|| Self::workspace_time(path, "updated_at"))
            .unwrap_or(mtime);
        Some(format_mtime(modified))
    }

    fn resolve_cwd(&self, path: &Path, _home: &Path) -> Option<String> {
        Self::read_workspace_field(path, "cwd")
    }

    /// `name` (set by Copilot or `/rename`) first, then the older `summary`.
    /// Without either, the first prompt is used (resolver fallback); a
    /// session with no prompt at all (e.g. no `events.jsonl`) is titled by its
    /// id rather than the file name `workspace`.
    fn resolve_title(&self, path: &Path, home: &Path) -> Option<String> {
        ["name", "summary"]
            .iter()
            .find_map(|field| {
                let value = Self::read_workspace_field(path, field)?;
                let first_line = value.lines().map(str::trim).find(|l| !l.is_empty())?;
                Some(first_line.to_string())
            })
            .or_else(|| {
                let mut has_prompt = false;
                self.iter_messages(path, &mut |message| {
                    has_prompt = message.role == super::MessageRole::User;
                    !has_prompt
                });
                if has_prompt {
                    None
                } else {
                    self.resolve_resume_id(path, home)
                }
            })
    }

    fn resolve_resume_id(&self, path: &Path, _home: &Path) -> Option<String> {
        Self::session_dir(path).and_then(|dir| {
            dir.file_name()
                .map(|name| name.to_string_lossy().to_string())
        })
    }

    fn resume_args(&self, path: &Path, home: &Path) -> Option<Vec<String>> {
        let id = self.resolve_resume_id(path, home)?;
        // `--resume` takes an optional value; the attached form is the one
        // `copilot --help` documents for a specific session.
        Some(vec!["copilot".to_string(), format!("--resume={}", id)])
    }

    fn running_sessions(&self) -> Vec<(String, Option<u32>)> {
        crate::config::resolve_agent_base("copilot")
            .map(|base| running_in(&base.join("session-state"), process_start_time))
            .unwrap_or_default()
    }
}

/// Slack for comparing a lock file's mtime with its owner's start time.
const LOCK_START_SLACK: Duration = Duration::from_secs(2);

/// Running sessions from the `session-state/<id>/inuse.<pid>.lock` files an
/// interactive Copilot CLI holds while a session is open. Locks survive a
/// crash, so the pid must be alive, and a process that started after the
/// lock was written is an unrelated one that reused the pid.
fn running_in(
    state_dir: &Path,
    start_time: impl Fn(u32) -> Option<SystemTime>,
) -> Vec<(String, Option<u32>)> {
    let Ok(sessions) = fs::read_dir(state_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for session in sessions.flatten() {
        let Ok(files) = fs::read_dir(session.path()) else {
            continue;
        };
        for file in files.flatten() {
            let name = file.file_name();
            let Some(pid) = name
                .to_str()
                .and_then(|n| n.strip_prefix("inuse.")?.strip_suffix(".lock"))
                .and_then(|p| p.parse::<u32>().ok())
            else {
                continue;
            };
            if !is_pid_alive(pid) {
                continue;
            }
            let locked_at = file.metadata().and_then(|m| m.modified()).ok();
            if let (Some(locked_at), Some(started)) = (locked_at, start_time(pid))
                && started > locked_at + LOCK_START_SLACK
            {
                continue;
            }
            out.push((
                session.file_name().to_string_lossy().into_owned(),
                Some(pid),
            ));
            break;
        }
    }
    out
}

fn visit_search_record(val: &serde_json::Value, visit: &mut TypedVisitor<'_>) -> bool {
    let data = val.get("data");
    match val.get("type").and_then(|v| v.as_str()) {
        Some("user.message" | "assistant.message") => data
            .and_then(|d| d.get("content"))
            .and_then(|v| v.as_str())
            .filter(|text| !text.trim().is_empty())
            .is_none_or(|text| {
                visit(
                    if val.get("type").and_then(|v| v.as_str()) == Some("user.message") {
                        K::User
                    } else {
                        K::Assistant
                    },
                    text,
                )
            }),
        Some("tool.execution_start") => data.is_none_or(|d| {
            visit_tool_call(d.get("toolName"), d.get("arguments"), &mut |text| {
                visit(K::ToolInput, text)
            })
        }),
        Some("tool.execution_complete") => data
            .and_then(|d| d.get("result"))
            .is_none_or(|v| visit_tool_output(v, &mut |text| visit(K::ToolOutput, text))),
        _ => true,
    }
}

/// A `session.shutdown` event, reading only the `modelMetrics` keys.
#[derive(serde::Deserialize)]
struct ShutdownEvent {
    data: ShutdownData,
}

#[derive(serde::Deserialize)]
struct ShutdownData {
    #[serde(rename = "modelMetrics", default)]
    model_metrics: KeysInOrder,
}

/// Keys of a JSON object in the order they are written.
#[derive(Default)]
struct KeysInOrder(Vec<String>);

impl<'de> serde::Deserialize<'de> for KeysInOrder {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Keys;
        impl<'de> serde::de::Visitor<'de> for Keys {
            type Value = KeysInOrder;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<KeysInOrder, A::Error> {
                let mut keys = Vec::new();
                while let Some((key, serde::de::IgnoredAny)) = map.next_entry::<String, _>()? {
                    keys.push(key);
                }
                Ok(KeysInOrder(keys))
            }
        }
        deserializer.deserialize_map(Keys)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORKSPACE: &str = "id: s1\n\
cwd: /work/proj\n\
name: 'It''s a \"name\"'\n\
summary: |-\n  first line\n  second line\n\
quoted: \"a\\tb \\u00e9\"\n\
folded: >\n  one\n  two\n\
wrapped: 'long\n  value'\n\
plain: list models\n\
created_at: 2026-09-27T02:34:43.613Z\n";

    #[test]
    fn yaml_scalar_styles() {
        assert_eq!(yaml_scalar(WORKSPACE, "name").unwrap(), "It's a \"name\"");
        assert_eq!(
            yaml_scalar(WORKSPACE, "summary").unwrap(),
            "first line\nsecond line"
        );
        assert_eq!(yaml_scalar(WORKSPACE, "quoted").unwrap(), "a\tb é");
        assert_eq!(yaml_scalar(WORKSPACE, "folded").unwrap(), "one two");
        assert_eq!(yaml_scalar(WORKSPACE, "wrapped").unwrap(), "long value");
        assert_eq!(yaml_scalar(WORKSPACE, "plain").unwrap(), "list models");
        // A key that is only a prefix of another key does not match.
        assert_eq!(yaml_scalar(WORKSPACE, "creat"), None);
        assert_eq!(yaml_scalar(WORKSPACE, "missing"), None);
    }

    #[test]
    fn yaml_scalar_edge_cases() {
        let yaml = "esc: \"cr\\rX \\x41 \\U0001F600 nul\\0 q\\\" b\\\\\"\n\
null_name: null\n\
tilde: ~\n\
quoted_null: 'null'\n\
broken: 'abc def\n\
next: value\n\
joined: \"long\\\n  title\"\n\
joined_blank: \"long\\\n\n  title\"\n\
folded_quote: 'one  \n  two\n\n  three'\n\
paras: >\n  one\n  two\n\n  three\n";
        assert_eq!(
            yaml_scalar(yaml, "esc").unwrap(),
            "cr\rX A \u{1F600} nul\0 q\" b\\"
        );
        assert_eq!(yaml_scalar(yaml, "null_name"), None);
        assert_eq!(yaml_scalar(yaml, "tilde"), None);
        assert_eq!(yaml_scalar(yaml, "quoted_null").unwrap(), "null");
        // A missing closing quote does not swallow the next key.
        assert_eq!(yaml_scalar(yaml, "broken"), None);
        assert_eq!(yaml_scalar(yaml, "next").unwrap(), "value");
        assert_eq!(yaml_scalar(yaml, "joined").unwrap(), "longtitle");
        assert_eq!(yaml_scalar(yaml, "joined_blank").unwrap(), "long\ntitle");
        assert_eq!(yaml_scalar(yaml, "folded_quote").unwrap(), "one two\nthree");
        assert_eq!(yaml_scalar(yaml, "paras").unwrap(), "one two\nthree");
    }

    fn session(dir: &Path, id: &str, yaml: &str, events: Option<&str>) -> PathBuf {
        let session_dir = dir.join(".copilot/session-state").join(id);
        fs::create_dir_all(&session_dir).unwrap();
        let path = session_dir.join("workspace.yaml");
        fs::write(&path, yaml).unwrap();
        if let Some(events) = events {
            fs::write(session_dir.join("events.jsonl"), events).unwrap();
        }
        path
    }

    #[test]
    fn title_prefers_name_then_summary_first_line() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path();
        let named = session(home, "a", WORKSPACE, Some(""));
        assert_eq!(
            PLUGIN.resolve_title(&named, home).unwrap(),
            "It's a \"name\""
        );
        let summary_only = session(home, "b", "summary: |-\n  first\n  second\n", Some(""));
        assert_eq!(PLUGIN.resolve_title(&summary_only, home).unwrap(), "first");
        // A null name does not hide the summary.
        let null_name = session(home, "b2", "name: null\nsummary: useful\n", Some(""));
        assert_eq!(PLUGIN.resolve_title(&null_name, home).unwrap(), "useful");
        // With a prompt but no name/summary, the resolver's first-prompt
        // fallback is used instead.
        let prompt = r#"{"type":"user.message","data":{"content":"hi"}}"#;
        let untitled = session(home, "c", "cwd: /x\n", Some(prompt));
        assert_eq!(PLUGIN.resolve_title(&untitled, home), None);
        // Without any prompt (empty or missing events) the id stands in.
        let no_prompt = session(home, "c-uuid", "cwd: /x\n", Some(""));
        assert_eq!(PLUGIN.resolve_title(&no_prompt, home).unwrap(), "c-uuid");
        let empty = session(home, "d-uuid", "cwd: /x\n", None);
        assert_eq!(PLUGIN.resolve_title(&empty, home).unwrap(), "d-uuid");
    }

    #[test]
    fn modified_is_the_later_of_workspace_and_events() {
        let tmp = tempfile::TempDir::new().unwrap();
        let old = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let new = old + std::time::Duration::from_secs(3600);
        let set = |p: &Path, t: SystemTime| {
            fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(t)
                .unwrap();
        };

        let path = session(tmp.path(), "m", "cwd: /x\n", Some(""));
        let events = path.with_file_name("events.jsonl");
        set(&path, old);
        set(&events, new);
        assert_eq!(PLUGIN.session_mtime(&path), Some(new));
        assert_eq!(PLUGIN.resolve_date(&path, old).unwrap(), format_mtime(new));
        // Addressed through events.jsonl, workspace.yaml still counts.
        set(&path, new);
        set(&events, old);
        assert_eq!(PLUGIN.session_mtime(&events), Some(new));

        let yaml_only = session(tmp.path(), "n", "cwd: /x\n", None);
        set(&yaml_only, old);
        assert_eq!(PLUGIN.session_mtime(&yaml_only), Some(old));
    }

    #[test]
    fn skips_empty_assistant_turns() {
        let tmp = tempfile::TempDir::new().unwrap();
        let events = concat!(
            r#"{"type":"user.message","data":{"content":"hi"}}"#,
            "\n",
            r#"{"type":"assistant.message","data":{"content":"","toolRequests":[{}]}}"#,
            "\n",
            r#"{"type":"assistant.message","data":{"content":"hello"}}"#,
            "\n"
        );
        let path = session(tmp.path(), "e", "cwd: /x\n", Some(events));
        let mut texts = Vec::new();
        PLUGIN.iter_messages(&path, &mut |m| {
            texts.push((m.role, m.text));
            true
        });
        assert_eq!(
            texts,
            vec![
                (super::super::MessageRole::User, "hi".to_string()),
                (super::super::MessageRole::Assistant, "hello".to_string()),
            ]
        );
    }

    #[test]
    fn created_at_is_parsed_as_utc() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = session(tmp.path(), "f", WORKSPACE, None);
        let created = PLUGIN.session_created(&path).unwrap();
        let expected = SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(1_790_476_483_613);
        assert_eq!(created, expected);
    }

    #[test]
    fn resume_uses_attached_value() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = session(tmp.path(), "abc-123", WORKSPACE, None);
        assert_eq!(
            PLUGIN.resume_args(&path, tmp.path()).unwrap(),
            vec!["copilot".to_string(), "--resume=abc-123".to_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn running_in_requires_live_owner_that_predates_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::process::id();
        let lock = |session: &str, pid: u32| {
            let d = dir.path().join(session);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join(format!("inuse.{pid}.lock")), pid.to_string()).unwrap();
        };
        lock("live", me);
        lock("dead", i32::MAX as u32);
        fs::create_dir_all(dir.path().join("idle")).unwrap();
        fs::write(dir.path().join("idle/workspace.yaml"), "id: idle").unwrap();
        fs::write(dir.path().join("idle/inuse.notapid.lock"), "").unwrap();

        let past = SystemTime::now() - Duration::from_secs(3600);
        assert_eq!(
            running_in(dir.path(), |_| Some(past)),
            vec![("live".to_string(), Some(me))]
        );
        // Unknown start time: liveness only.
        assert_eq!(
            running_in(dir.path(), |_| None),
            vec![("live".to_string(), Some(me))]
        );
        // Owner started after the lock was written: the pid was reused.
        let future = SystemTime::now() + Duration::from_secs(3600);
        assert!(running_in(dir.path(), |_| Some(future)).is_empty());
        assert!(running_in(&dir.path().join("missing"), |_| None).is_empty());
    }

    #[test]
    fn model_is_the_answering_model_not_the_selection() {
        let tmp = tempfile::TempDir::new().unwrap();
        let events = concat!(
            r#"{"type":"session.start","data":{"selectedModel":"auto"}}"#,
            "\n",
            r#"{"type":"tool.execution_complete","data":{"model": "claude-opus-4.6"}}"#,
            "\n",
            r#"{"type":"assistant.message","data":{"model":"gpt-6-luna","content":"x"}}"#,
            "\n",
            r#"{"type":"session.shutdown","data":{"currentModel":"gpt-6-luna"}}"#,
            "\n",
        );
        let path = session(tmp.path(), "m1", WORKSPACE, Some(events));
        assert_eq!(
            PLUGIN.resolve_models(&path).map(|m| m.joined()).as_deref(),
            Some("claude-opus-4.6,gpt-6-luna")
        );
        let auto_only = r#"{"type":"session.start","data":{"selectedModel":"auto"}}"#;
        let path = session(tmp.path(), "m2", WORKSPACE, Some(auto_only));
        assert!(PLUGIN.resolve_models(&path).is_none());
        let path = session(tmp.path(), "m3", WORKSPACE, None);
        assert!(PLUGIN.resolve_models(&path).is_none());
        // Closed before any reply: shutdown only repeats the selection.
        let no_reply = concat!(
            r#"{"type":"session.start","data":{"selectedModel":"gpt-6-luna"}}"#,
            "\n",
            r#"{"type":"session.shutdown","data":{"currentModel":"gpt-6-luna"}}"#,
        );
        let path = session(tmp.path(), "m4", WORKSPACE, Some(no_reply));
        assert!(PLUGIN.resolve_models(&path).is_none());
        // Older log: the reply names no model, shutdown does.
        let legacy = concat!(
            r#"{"type":"assistant.message","data":{"content":"x"}}"#,
            "\n",
            r#"{"type":"session.shutdown","data":{"currentModel":"claude-opus-4.6","modelMetrics":{"claude-opus-4.6":{}}}}"#,
        );
        let path = session(tmp.path(), "m5", WORKSPACE, Some(legacy));
        assert_eq!(
            PLUGIN.resolve_models(&path).map(|m| m.joined()).as_deref(),
            Some("claude-opus-4.6")
        );
        // Switched to another model after the last reply.
        let switched = concat!(
            r#"{"type":"assistant.message","data":{"model":"gpt-6-luna","content":"x"}}"#,
            "\n",
            r#"{"type":"session.model_change","data":{"newModel":"claude-opus-4.6"}}"#,
            "\n",
            r#"{"type":"session.shutdown","data":{"currentModel":"claude-opus-4.6","modelMetrics":{"gpt-6-luna":{}}}}"#,
        );
        let path = session(tmp.path(), "m6", WORKSPACE, Some(switched));
        assert_eq!(
            PLUGIN.resolve_models(&path).map(|m| m.joined()).as_deref(),
            Some("gpt-6-luna")
        );
        // Older log with text-only replies from two models.
        let legacy_two = concat!(
            r#"{"type":"assistant.message","data":{"content":"x"}}"#,
            "\n",
            r#"{"type":"session.shutdown","data":{"currentModel":"claude-opus-4.6","modelMetrics":{"gpt-5.6-luna":{},"claude-opus-4.6":{}}}}"#,
        );
        let path = session(tmp.path(), "m7", WORKSPACE, Some(legacy_two));
        assert_eq!(
            PLUGIN.resolve_models(&path).map(|m| m.joined()).as_deref(),
            Some("gpt-5.6-luna,claude-opus-4.6")
        );
        // No reply names a model: the last metered model stands in.
        assert_eq!(
            PLUGIN.resolve_models(&path).unwrap().last(),
            "claude-opus-4.6"
        );
        // A text-only reply from one model, then a tool run by another.
        let legacy_tool = concat!(
            r#"{"type":"assistant.message","data":{"content":"x"}}"#,
            "\n",
            r#"{"type":"tool.execution_complete","data":{"model":"gpt-5.6-luna"}}"#,
            "\n",
            r#"{"type":"session.shutdown","data":{"modelMetrics":{"claude-opus-4.6":{},"gpt-5.6-luna":{}}}}"#,
        );
        let path = session(tmp.path(), "m8", WORKSPACE, Some(legacy_tool));
        assert_eq!(
            PLUGIN.resolve_models(&path).map(|m| m.joined()).as_deref(),
            Some("claude-opus-4.6,gpt-5.6-luna")
        );
        assert_eq!(PLUGIN.resolve_models(&path).unwrap().last(), "gpt-5.6-luna");
        // A tool run by one model, then text-only replies.
        let legacy_switch = concat!(
            r#"{"type":"tool.execution_complete","data":{"model":"claude-opus-4.6"}}"#,
            "\n",
            r#"{"type":"assistant.message","data":{"content":"x"}}"#,
            "\n",
            r#"{"type":"session.shutdown","data":{"modelMetrics":{"claude-opus-4.6":{},"gpt-5.6-luna":{}}}}"#,
        );
        let path = session(tmp.path(), "m10", WORKSPACE, Some(legacy_switch));
        // Metrics order is not reply order; the named model stands.
        assert_eq!(
            PLUGIN.resolve_models(&path).unwrap().last(),
            "claude-opus-4.6"
        );
        // The last reply names its model; metrics order does not override it.
        let named_last = concat!(
            r#"{"type":"assistant.message","data":{"model":"claude-opus-4.6","content":"x"}}"#,
            "\n",
            r#"{"type":"assistant.message","data":{"content":"y"}}"#,
            "\n",
            r#"{"type":"assistant.message","data":{"model":"claude-opus-4.6","content":"z"}}"#,
            "\n",
            r#"{"type":"session.shutdown","data":{"modelMetrics":{"claude-opus-4.6":{},"gpt-5.6-luna":{}}}}"#,
        );
        let path = session(tmp.path(), "m11", WORKSPACE, Some(named_last));
        let models = PLUGIN.resolve_models(&path).unwrap();
        assert_eq!(
            (models.joined().as_str(), models.last()),
            ("claude-opus-4.6,gpt-5.6-luna", "claude-opus-4.6")
        );
        // Resumed: a model metered only before the last named reply is older.
        let resumed = concat!(
            r#"{"type":"assistant.message","data":{"content":"x"}}"#,
            "\n",
            r#"{"type":"session.shutdown","data":{"modelMetrics":{"claude-opus-4.6":{},"gpt-5.6-luna":{}}}}"#,
            "\n",
            r#"{"type":"tool.execution_complete","data":{"model":"claude-opus-4.6"}}"#,
            "\n",
            r#"{"type":"assistant.message","data":{"content":"y"}}"#,
            "\n",
            r#"{"type":"session.shutdown","data":{"modelMetrics":{"claude-opus-4.6":{}}}}"#,
        );
        let path = session(tmp.path(), "m12", WORKSPACE, Some(resumed));
        let models = PLUGIN.resolve_models(&path).unwrap();
        assert_eq!(
            (models.joined().as_str(), models.last()),
            ("claude-opus-4.6,gpt-5.6-luna", "claude-opus-4.6")
        );
        // A model metered before the last named one is not newer.
        let tool_last = concat!(
            r#"{"type":"assistant.message","data":{"content":"x"}}"#,
            "\n",
            r#"{"type":"tool.execution_complete","data":{"model":"gpt-5.6-luna"}}"#,
            "\n",
            r#"{"type":"assistant.message","data":{"content":"y"}}"#,
            "\n",
            r#"{"type":"session.shutdown","data":{"modelMetrics":{"claude-opus-4.6":{},"gpt-5.6-luna":{}}}}"#,
        );
        let path = session(tmp.path(), "m13", WORKSPACE, Some(tool_last));
        let models = PLUGIN.resolve_models(&path).unwrap();
        assert_eq!(
            (models.joined().as_str(), models.last()),
            ("claude-opus-4.6,gpt-5.6-luna", "gpt-5.6-luna")
        );
        // Resumed twice: the last run has only an unnamed reply.
        let switched_back = concat!(
            r#"{"type":"assistant.message","data":{"model":"gpt-5.6-luna","content":"x"}}"#,
            "\n",
            r#"{"type":"session.shutdown","data":{"modelMetrics":{"gpt-5.6-luna":{}}}}"#,
            "\n",
            r#"{"type":"assistant.message","data":{"model":"claude-opus-4.6","content":"y"}}"#,
            "\n",
            r#"{"type":"session.shutdown","data":{"modelMetrics":{"claude-opus-4.6":{}}}}"#,
            "\n",
            r#"{"type":"assistant.message","data":{"content":"z"}}"#,
            "\n",
            r#"{"type":"session.shutdown","data":{"modelMetrics":{"gpt-5.6-luna":{}}}}"#,
        );
        let path = session(tmp.path(), "m14", WORKSPACE, Some(switched_back));
        let models = PLUGIN.resolve_models(&path).unwrap();
        assert_eq!(
            (models.joined().as_str(), models.last()),
            ("gpt-5.6-luna,claude-opus-4.6", "gpt-5.6-luna")
        );
        // A run ended without shutdown; the resumed run has only an
        // unnamed reply.
        let crashed = concat!(
            r#"{"type":"session.start","data":{}}"#,
            "\n",
            r#"{"type":"tool.execution_complete","data":{"model":"claude-opus-4.6"}}"#,
            "\n",
            r#"{"type":"session.resume","data":{}}"#,
            "\n",
            r#"{"type":"assistant.message","data":{"content":"x"}}"#,
            "\n",
            r#"{"type":"session.shutdown","data":{"modelMetrics":{"gpt-5.6-luna":{}}}}"#,
        );
        let path = session(tmp.path(), "m15", WORKSPACE, Some(crashed));
        assert_eq!(PLUGIN.resolve_models(&path).unwrap().last(), "gpt-5.6-luna");
        // Replies name both models; shutdown metrics name only the last.
        let mixed = concat!(
            r#"{"type":"assistant.message","data":{"model":"claude-opus-4.6","content":"x"}}"#,
            "\n",
            r#"{"type":"assistant.message","data":{"model":"gpt-5.6-luna","content":"y"}}"#,
            "\n",
            r#"{"type":"session.shutdown","data":{"modelMetrics":{"gpt-5.6-luna":{}}}}"#,
        );
        let path = session(tmp.path(), "m9", WORKSPACE, Some(mixed));
        assert_eq!(
            PLUGIN.resolve_models(&path).map(|m| m.joined()).as_deref(),
            Some("claude-opus-4.6,gpt-5.6-luna")
        );
    }

    #[test]
    fn follow_uses_events_jsonl_and_extracts_messages() {
        let tmp = tempfile::tempdir().unwrap();
        let path = session(
            tmp.path(),
            "f1",
            WORKSPACE,
            Some(r#"{"type":"user.message","data":{"content":"hello"}}"#),
        );
        assert!(PLUGIN.can_follow());
        assert_eq!(
            PLUGIN.follow_path(&path).as_deref(),
            Some(path.parent().unwrap().join("events.jsonl").as_path())
        );

        let user: serde_json::Value =
            serde_json::from_str(r#"{"type":"user.message","data":{"content":"hi"}}"#).unwrap();
        let assistant: serde_json::Value =
            serde_json::from_str(r#"{"type":"assistant.message","data":{"content":"hey"}}"#)
                .unwrap();
        let tool_only: serde_json::Value =
            serde_json::from_str(r#"{"type":"assistant.message","data":{"content":"   "}}"#)
                .unwrap();

        let u_msgs = PLUGIN.messages_from_value(&user);
        assert_eq!(u_msgs.len(), 1);
        assert_eq!(u_msgs[0].role, crate::agents::MessageRole::User);
        assert_eq!(u_msgs[0].text, "hi");

        let a_msgs = PLUGIN.messages_from_value(&assistant);
        assert_eq!(a_msgs.len(), 1);
        assert_eq!(a_msgs[0].role, crate::agents::MessageRole::Assistant);
        assert_eq!(a_msgs[0].text, "hey");

        assert!(PLUGIN.messages_from_value(&tool_only).is_empty());

        let no_events = session(tmp.path(), "f2", WORKSPACE, None);
        assert_eq!(PLUGIN.follow_path(&no_events), None);
    }
}
