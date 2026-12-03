use super::entries::{RecordVisitor, SearchKind as K, TypedVisitor};
use std::path::Path;
use std::time::SystemTime;

use memchr::memmem;
use serde::Deserialize;

use super::common::{for_each_jsonl_value_bytes, mmap_file, visit_tool_call, visit_tool_output};
use super::{AgentPlugin, Message};

pub static PLUGIN: MusePlugin = MusePlugin;

/// Meta Muse personal agent.
///
/// Layout, on the agent's own computer:
/// `~/agents/agent-<id>/sessions/<id>.jsonl`, next to a `sessions.json`
/// that records the model. The first line is the session header
/// (`session_id`, `created_at`); every other line is an `item` (a message,
/// a tool call or its output, the agent's reasoning) or a
/// `compaction_checkpoint`. A session has no working directory.
///
/// One file is written per agent: the chats with the person, and every
/// background run and subagent the runtime starts. The files do not record
/// which is which, so a session counts as a chat by the records only a chat
/// has (see `is_chat`); the others are listed as subagents.
pub struct MusePlugin;

/// The notice a side chat gets when it is forked from the main chat. The
/// items before it are a copy of the main chat's.
const FORK_NOTICE: &[u8] = br#""source":"runtime.side_chat""#;
/// Sources that only a chat with the person has. The first also matches
/// `runtime.side_chat_main`, the main chat's record of a fork. A
/// `chat_context` is not one: a scheduled run has the chat it reports to.
const CHAT_MARKS: [&[u8]; 2] = [
    br#""source":"runtime.side_chat"#,
    br#""source":"runtime.chats""#,
];
/// The first source of the main chat; a subagent forked from it starts with
/// the same items and is told it is one.
const ONBOARDING: &[u8] = br#""source":"runtime.onboarding""#;
const SUBAGENT_NOTICE: &[u8] = b"[Subagent Context] You are running as a subagent";

/// The item of an `item` record.
fn item(val: &serde_json::Value) -> Option<&serde_json::Value> {
    (val.get("type")?.as_str()? == "item")
        .then(|| val.get("item"))
        .flatten()
}

/// The role of a message item. The `user` message that opens the main chat
/// is the runtime's, not the person's, and has no role here.
fn role<'a>(val: &'a serde_json::Value, item: &'a serde_json::Value) -> Option<&'a str> {
    let role = str_of(item, "role")?;
    (role != "user" || str_of(val, "source") != Some("runtime.onboarding")).then_some(role)
}

fn str_of<'a>(val: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    val.get(key)?.as_str()
}

/// The text of a message item: `text`, or the first text part of
/// `message_parts` (the other parts are attached files).
fn message_text(item: &serde_json::Value) -> Option<&str> {
    match str_of(item, "type")? {
        "message" => str_of(item, "text"),
        "message_parts" => item.get("parts")?.as_array()?.iter().find_map(|part| {
            (str_of(part, "type") == Some("text"))
                .then(|| str_of(part, "text"))
                .flatten()
        }),
        _ => None,
    }
}

#[derive(Deserialize)]
struct SessionIndex {
    #[serde(default)]
    sessions: Vec<IndexedSession>,
}

#[derive(Deserialize)]
struct IndexedSession {
    session_id: Option<String>,
    context_window_usage: Option<ContextWindowUsage>,
}

#[derive(Deserialize)]
struct ContextWindowUsage {
    model_id: Option<String>,
}

impl MusePlugin {
    /// The session header is the first line of the file.
    fn header(data: &[u8]) -> Option<serde_json::Value> {
        let line = super::common::jsonl_lines(data).next()?;
        let val: serde_json::Value = serde_json::from_slice(line).ok()?;
        (str_of(&val, "type")? == "session_header").then_some(val)
    }

    /// The part of a session that is its own: all of it, or what follows
    /// the fork notice of a side chat.
    fn own_records(data: &[u8]) -> &[u8] {
        let Some(at) = memmem::find(data, FORK_NOTICE) else {
            return data;
        };
        let start = memchr::memrchr(b'\n', &data[..at]).map_or(0, |i| i + 1);
        &data[start..]
    }

    fn is_chat(data: &[u8]) -> bool {
        if memmem::find(data, SUBAGENT_NOTICE).is_some() {
            return false;
        }
        CHAT_MARKS
            .iter()
            .any(|mark| memmem::find(data, mark).is_some())
            || super::common::jsonl_lines(data)
                .nth(1)
                .is_some_and(|line| memmem::find(line, ONBOARDING).is_some())
    }

    /// Search texts of one record: prompts and replies, the notes the
    /// agent shows while it works, tool calls and their outputs. The
    /// messages the runtime writes for the agent (`developer`) are injected
    /// instructions and are not searched. Returns `false` when `visit` stops.
    fn visit_search_texts(val: &serde_json::Value, visit: &mut TypedVisitor<'_>) -> bool {
        let Some(item) = item(val) else {
            return true;
        };
        match str_of(item, "type") {
            Some("message" | "message_parts") => {
                let kind = match role(val, item) {
                    Some("user") => K::User,
                    Some("assistant") => K::Assistant,
                    _ => return true,
                };
                message_text(item).is_none_or(|text| visit(kind, text))
            }
            Some("commentary_text") => {
                str_of(item, "text").is_none_or(|text| visit(K::Assistant, text))
            }
            Some("function_call") => {
                visit_tool_call(item.get("name"), item.get("arguments"), &mut |text| {
                    visit(K::ToolInput, text)
                })
            }
            Some("function_call_output") => item.get("output").is_none_or(|output| {
                visit_tool_output(output, &mut |text| visit(K::ToolOutput, text))
            }),
            _ => true,
        }
    }
}

impl AgentPlugin for MusePlugin {
    fn id(&self) -> &'static str {
        "muse"
    }

    fn description(&self) -> &'static str {
        "Muse (Meta)"
    }

    fn prompts_in_session_json(&self) -> bool {
        true
    }
    fn search_texts_in_session_json(&self) -> bool {
        true
    }
    fn can_follow(&self) -> bool {
        true
    }

    fn project_desc(&self) -> &'static str {
        "always \"muse\" (a session has no working directory)"
    }

    fn glob_patterns(&self) -> &'static [&'static str] {
        &["agents/agent-*/sessions/*.jsonl"]
    }

    fn path_markers(&self) -> &'static [&'static str] {
        &["/agents/agent-"]
    }

    fn iter_messages(&self, path: &Path, visit: &mut dyn FnMut(Message) -> bool) {
        if let Some(data) = mmap_file(path) {
            self.iter_messages_from_bytes(path, &data, visit);
        }
    }

    fn iter_messages_from_bytes(
        &self,
        _path: &Path,
        data: &[u8],
        visit: &mut dyn FnMut(Message) -> bool,
    ) {
        for_each_jsonl_value_bytes(Self::own_records(data), |val| {
            self.messages_from_value(val).into_iter().all(&mut *visit)
        });
    }

    /// A `user` message is a prompt: the person's in a chat, the runtime's
    /// or the parent agent's elsewhere (but see `role`). The agent's replies and the notes it
    /// shows while it works are its messages.
    fn messages_from_value(&self, val: &serde_json::Value) -> Vec<Message> {
        let Some(item) = item(val) else {
            return Vec::new();
        };
        let time = val.get("created_at");
        let text = match str_of(item, "type") {
            Some("commentary_text") => str_of(item, "text"),
            _ => message_text(item),
        };
        let Some(text) = text.filter(|text| !text.trim().is_empty()) else {
            return Vec::new();
        };
        match (str_of(item, "type"), role(val, item)) {
            (Some("message" | "message_parts"), Some("user")) => {
                vec![Message::user(text.to_string()).at(time)]
            }
            (Some("message"), Some("assistant")) | (Some("commentary_text"), _) => {
                vec![Message::assistant(text.to_string()).at(time)]
            }
            _ => Vec::new(),
        }
    }

    fn iter_search_records(&self, path: &Path, visit: &mut RecordVisitor<'_>) {
        let Some(data) = mmap_file(path) else {
            return;
        };
        for_each_jsonl_value_bytes(Self::own_records(&data), |val| {
            visit.record(|emit| Self::visit_search_texts(val, emit))
        });
    }

    fn iter_search_texts(&self, path: &Path, visit: &mut dyn FnMut(&str) -> bool) {
        if let Some(data) = mmap_file(path) {
            self.iter_search_texts_from_bytes(path, &data, visit);
        }
    }

    fn iter_search_texts_from_bytes(
        &self,
        _path: &Path,
        data: &[u8],
        visit: &mut dyn FnMut(&str) -> bool,
    ) {
        for_each_jsonl_value_bytes(Self::own_records(data), |val| {
            Self::visit_search_texts(val, &mut |_, text| visit(text))
        });
    }

    /// The model `sessions.json` records for the session: the one that
    /// answered last.
    fn resolve_models(&self, path: &Path) -> Option<super::common::ModelList> {
        let id = path.file_stem()?.to_str()?;
        let index = mmap_file(&path.with_file_name("sessions.json"))?;
        let index: SessionIndex = serde_json::from_slice(&index).ok()?;
        let model = index
            .sessions
            .into_iter()
            .find(|session| session.session_id.as_deref() == Some(id))?
            .context_window_usage?
            .model_id?;
        let mut models = super::common::ModelList::default();
        models.push(&model);
        Some(models)
    }

    fn resolve_project(&self, _path: &Path, _home: &Path) -> Option<String> {
        Some("muse".to_string())
    }

    /// When the session started. The file's birth time is not, for a copy
    /// of the agent's files on another computer.
    fn session_created(&self, path: &Path) -> Option<SystemTime> {
        mmap_file(path)
            .and_then(|data| Self::header(&data))
            .and_then(|header| super::common::unix_time(header.get("created_at")?))
            .and_then(|secs| {
                SystemTime::UNIX_EPOCH
                    .checked_add(std::time::Duration::from_secs(secs.try_into().ok()?))
            })
            .or_else(|| path.metadata().ok()?.created().ok())
    }

    fn is_subagent(&self, path: &Path) -> bool {
        mmap_file(path).is_some_and(|data| !Self::is_chat(&data))
    }

    /// The id in the header, which is also the file name.
    fn session_id(&self, path: &Path, _home: &Path) -> Option<String> {
        mmap_file(path)
            .and_then(|data| Some(str_of(&Self::header(&data)?, "session_id")?.to_string()))
            .filter(|id| !id.is_empty())
            .or_else(|| Some(path.file_stem()?.to_str()?.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::MessageRole;

    const HEADER: &str = r#"{"type":"session_header","version":1,"session_id":"0192-muse","agent_id":"0192-muse","created_at":"2026-11-21T10:43:51.669000000+00:00"}"#;

    fn messages(lines: &[&str]) -> Vec<(MessageRole, String, Option<i64>)> {
        let data = lines.join("\n");
        let mut out = Vec::new();
        PLUGIN.iter_messages_from_bytes(Path::new("x.jsonl"), data.as_bytes(), &mut |m| {
            out.push((m.role, m.text, m.time));
            true
        });
        out
    }

    #[test]
    fn prompts_replies_and_notes_are_messages() {
        let got = messages(&[
            HEADER,
            r#"{"type":"item","seq":0,"source":"runtime","item":{"type":"message","role":"developer","text":"context"},"created_at":"2026-11-21T10:43:52.000000000+00:00"}"#,
            r#"{"type":"item","seq":1,"source":"runtime","item":{"type":"message_parts","role":"user","parts":[{"type":"file_ref","path":"a.png"},{"type":"text","text":"what is this"}]},"created_at":"2026-11-21T10:43:52.000000000+00:00"}"#,
            r#"{"type":"item","seq":2,"source":"runtime","item":{"type":"thinking","thinking":"hm","signature":"s"},"created_at":"2026-11-21T10:43:53.000000000+00:00"}"#,
            r#"{"type":"item","seq":3,"source":"runtime","item":{"type":"commentary_text","text":"looking"},"created_at":"2026-11-21T10:43:53.000000000+00:00"}"#,
            r#"{"type":"item","seq":4,"source":"runtime","item":{"type":"message","role":"assistant","text":"a cat"},"created_at":"2026-11-21T10:43:54.000000000+00:00"}"#,
            r#"{"type":"compaction_checkpoint","summary":"old","created_at":"1795257835"}"#,
        ]);
        assert_eq!(
            got,
            [
                (
                    MessageRole::User,
                    "what is this".to_string(),
                    Some(1795257832)
                ),
                (
                    MessageRole::Assistant,
                    "looking".to_string(),
                    Some(1795257833)
                ),
                (
                    MessageRole::Assistant,
                    "a cat".to_string(),
                    Some(1795257834)
                ),
            ]
        );
    }

    #[test]
    fn a_side_chat_starts_at_its_fork_notice() {
        let got = messages(&[
            HEADER,
            r#"{"type":"item","seq":7,"source":"runtime","item":{"type":"message","role":"user","text":"from the main chat"},"created_at":"2026-11-21T10:43:52.000000000+00:00"}"#,
            r#"{"type":"item","seq":8,"source":"runtime.side_chat","item":{"type":"message","role":"developer","text":"forked"},"created_at":"2026-11-21T10:43:53.000000000+00:00"}"#,
            r#"{"type":"item","seq":9,"source":"runtime","item":{"type":"message","role":"user","text":"in the side chat"},"created_at":"2026-11-21T10:43:54.000000000+00:00"}"#,
        ]);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1, "in the side chat");
    }

    #[test]
    fn only_chats_with_the_person_are_not_subagents() {
        let user = |source: &str, extra: &str, text: &str| {
            format!(
                r#"{{"type":"item","seq":0,"source":"{source}","item":{{"type":"message","role":"user","text":"{text}"}},"created_at":"2026-11-21T10:43:52.000000000+00:00"{extra}}}"#
            )
        };
        let chat = |line: String| MusePlugin::is_chat([HEADER, &line].join("\n").as_bytes());
        assert!(chat(user("runtime.onboarding", "", "set up")));
        assert!(chat(user("runtime.chats", "", "hello")));
        assert!(chat(user("runtime.side_chat_main", "", "forked")));
        // a background run, a subagent, and a subagent forked from the main chat
        assert!(!chat(user("runtime.feed", "", "write the feed")));
        assert!(!chat(user(
            "scheduler.cron",
            r#","chat_context":{"chat_id":"c"}"#,
            "run the job"
        )));
        assert!(!chat(user("runtime", "", "carry out this assignment")));
        assert!(!chat(user(
            "runtime.onboarding",
            "",
            "[Subagent Context] You are running as a subagent (depth 1/2)"
        )));
        // text that names a mark is not one: quotes inside a string are escaped
        assert!(!chat(user(
            "runtime",
            "",
            r#"\"source\":\"runtime.chats\""#
        )));
    }
}
