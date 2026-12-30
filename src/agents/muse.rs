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
/// The opening of the prompt a subagent is started with.
const SUBAGENT_NOTICE: &str = "[Subagent Context] You are running as a subagent";
const USER_ROLE: &[u8] = br#""role":"user""#;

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

/// The texts of a message item: `text`, or the text parts of
/// `message_parts` (the other parts are attached files). The runtime writes
/// a prompt of its own as several parts: a notice, then the task.
fn message_texts(item: &serde_json::Value) -> impl Iterator<Item = &str> {
    let (text, parts) = match str_of(item, "type") {
        Some("message") => (str_of(item, "text"), None),
        Some("message_parts") => (None, item.get("parts").and_then(|parts| parts.as_array())),
        _ => (None, None),
    };
    text.into_iter()
        .chain(
            parts
                .into_iter()
                .flatten()
                .filter(|part| str_of(part, "type") == Some("text"))
                .filter_map(|part| str_of(part, "text")),
        )
        .filter(|text| !text.trim().is_empty())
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

    /// Whether a prompt of the session opens with the subagent notice. A
    /// chat can show the notice too (a reply that quotes it, the output of a
    /// tool that read a subagent's file), so the record is looked at: once
    /// for a line, and only if the line is a user's.
    fn starts_as_subagent(data: &[u8]) -> bool {
        let notice = memmem::Finder::new(SUBAGENT_NOTICE);
        let mut from = 0;
        while let Some(found) = notice.find(&data[from..]) {
            let at = from + found;
            let start = memchr::memrchr(b'\n', &data[..at]).map_or(0, |i| i + 1);
            let end = memchr::memchr(b'\n', &data[at..]).map_or(data.len(), |i| at + i);
            let line = &data[start..end];
            if memmem::find(line, USER_ROLE).is_some()
                && serde_json::from_slice::<serde_json::Value>(line)
                    .ok()
                    .as_ref()
                    .and_then(item)
                    .is_some_and(|item| {
                        str_of(item, "role") == Some("user")
                            && message_texts(item)
                                .next()
                                .is_some_and(|text| text.starts_with(SUBAGENT_NOTICE))
                    })
            {
                return true;
            }
            from = end;
        }
        false
    }

    fn is_chat(data: &[u8]) -> bool {
        if Self::starts_as_subagent(data) {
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
                message_texts(item).all(|text| visit(kind, text))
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

    fn has_cwd(&self) -> bool {
        false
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
    /// or the parent agent's elsewhere (but see `role`). The agent's replies
    /// and the notes it shows while it works are its messages. A prompt is
    /// one message, its first text part (the others are still searched); a
    /// reply is a message for each part. Either is one string of the file.
    fn messages_from_value(&self, val: &serde_json::Value) -> Vec<Message> {
        let Some(item) = item(val) else {
            return Vec::new();
        };
        let time = val.get("created_at");
        let assistant = |text: &str| Message::assistant(text.to_string()).at(time);
        match (str_of(item, "type"), role(val, item)) {
            (Some("commentary_text"), _) => str_of(item, "text")
                .filter(|text| !text.trim().is_empty())
                .map(assistant)
                .into_iter()
                .collect(),
            (Some("message" | "message_parts"), Some("user")) => message_texts(item)
                .take(1)
                .map(|text| Message::user(text.to_string()).at(time))
                .collect(),
            (Some("message" | "message_parts"), Some("assistant")) => {
                message_texts(item).map(assistant).collect()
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
    fn the_main_chat_keeps_what_precedes_its_record_of_a_fork() {
        let got = messages(&[
            HEADER,
            r#"{"type":"item","seq":7,"source":"runtime","item":{"type":"message","role":"user","text":"before the fork"},"created_at":"2026-11-21T10:43:52.000000000+00:00"}"#,
            r#"{"type":"item","seq":8,"source":"runtime.side_chat_main","item":{"type":"message","role":"developer","text":"a side chat was forked"},"created_at":"2026-11-21T10:43:53.000000000+00:00"}"#,
            r#"{"type":"item","seq":9,"source":"runtime","item":{"type":"message","role":"user","text":"after the fork"},"created_at":"2026-11-21T10:43:54.000000000+00:00"}"#,
        ]);
        assert_eq!(
            got.iter().map(|m| m.1.as_str()).collect::<Vec<_>>(),
            ["before the fork", "after the fork"]
        );
    }

    #[test]
    fn every_text_part_of_a_message_is_read() {
        let lines = [
            HEADER,
            r#"{"type":"item","seq":1,"source":"runtime","item":{"type":"message_parts","role":"user","parts":[{"type":"text","text":" "},{"type":"text","text":"the notice"},{"type":"file_ref","path":"a.png"},{"type":"text","text":"the task"}]},"created_at":"2026-11-21T10:43:52.000000000+00:00"}"#,
            r#"{"type":"item","seq":2,"source":"runtime","item":{"type":"message_parts","role":"assistant","parts":[{"type":"text","text":"done"},{"type":"text","text":"and more"}]},"created_at":"2026-11-21T10:43:53.000000000+00:00"}"#,
        ];
        let got = messages(&lines);
        assert_eq!(
            got.iter().map(|m| (m.0, m.1.as_str())).collect::<Vec<_>>(),
            [
                (MessageRole::User, "the notice"),
                (MessageRole::Assistant, "done"),
                (MessageRole::Assistant, "and more"),
            ]
        );
        let mut texts = Vec::new();
        PLUGIN.iter_search_texts_from_bytes(
            Path::new("x.jsonl"),
            lines.join("\n").as_bytes(),
            &mut |text| {
                texts.push(text.to_string());
                true
            },
        );
        assert_eq!(texts, ["the notice", "the task", "done", "and more"]);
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
        // as a later part of a prompt, or a prompt written as parts
        let parts = |texts: &str| {
            format!(
                r#"{{"type":"item","seq":1,"source":"runtime","item":{{"type":"message_parts","role":"user","parts":[{texts}]}},"created_at":"2026-11-21T10:43:53.000000000+00:00"}}"#
            )
        };
        let notice = r#"{"type":"text","text":"[Subagent Context] You are running as a subagent (depth 1/2)"}"#;
        let task = r#"{"type":"text","text":"do this"}"#;
        assert!(!chat(parts(&format!("{notice},{task}"))));
        // a chat whose reply opens with the notice, or whose prompt has it
        // after other text, is still a chat
        let reply = r#"{"type":"item","seq":2,"source":"runtime","item":{"type":"message","role":"assistant","text":"[Subagent Context] You are running as a subagent is what a subagent is told"},"created_at":"2026-11-21T10:43:54.000000000+00:00"}"#;
        for shown in [reply.to_string(), parts(&format!("{task},{notice}"))] {
            assert!(MusePlugin::is_chat(
                [HEADER, &user("runtime.chats", "", "hello"), &shown]
                    .join("\n")
                    .as_bytes()
            ));
        }
        // a chat that shows a subagent's prompt (in a tool output) is still a chat
        let quoting = r#"{"type":"item","seq":1,"source":"runtime","item":{"type":"function_call_output","call_id":"c","output":"{\"text\":\"[Subagent Context] You are running as a subagent (depth 1/2)\"}"},"created_at":"2026-11-21T10:43:53.000000000+00:00"}"#;
        assert!(MusePlugin::is_chat(
            [HEADER, &user("runtime.chats", "", "hello"), quoting]
                .join("\n")
                .as_bytes()
        ));
        // text that names a mark is not one: quotes inside a string are escaped
        assert!(!chat(user(
            "runtime",
            "",
            r#"\"source\":\"runtime.chats\""#
        )));
    }
}
