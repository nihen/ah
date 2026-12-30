use super::entries::{RecordVisitor, SearchKind as K};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rusqlite::Connection;

use super::common::for_each_jsonl_value_bytes;
use super::opencode::{SessionBudget, millis_to_system_time, warn_once_as, with_connection};
use super::{AgentPlugin, Message, SessionBytes};

pub static PLUGIN: GrokBotPlugin = GrokBotPlugin;

/// Grok Bot (xAI's personal agent), from the search index on its computer.
///
/// Layout: `~/sand-data/search-index.db`, a SQLite database whose
/// `messages` table holds what was said to and by every bot of the account
/// (`agent_id`, `role`, `body`, `timestamp_ms`, `seq`). A bot's chat is one
/// session, listed under the virtual path `<db>/<agent id>`. Its name is in
/// `~/sand-data/agents/<agent id>/profile.json`.
///
/// The index holds text only, and only the messages the bot's computer has
/// fetched from the server: tool calls are not in it, and a chat can have
/// gaps. The transcript itself is kept on the server.
pub struct GrokBotPlugin;

/// The rows that are messages. The table declares these columns, but a row
/// of another shape (a later version of the index, a damaged copy) is left
/// out rather than failing the bots beside it.
const IS_MESSAGE: &str = "typeof(agent_id) = 'text' AND typeof(role) = 'text' \
     AND typeof(body) = 'text' AND typeof(timestamp_ms) = 'integer'";

/// Split a virtual session path into (database path, agent id).
fn split_virtual_path(path: &Path) -> Option<(&Path, &str)> {
    let id = path.file_name()?.to_str()?;
    let db = path.parent()?;
    (db.extension()? == "db" && !id.is_empty()).then_some((db, id))
}

/// One line per message, in the order of the chat:
/// `{"role":…,"text":…,"time":<ms>}`.
fn export(conn: &Connection, id: &str) -> rusqlite::Result<SessionBytes> {
    let mut budget = SessionBudget::of_rows(
        conn,
        "SELECT coalesce(sum(octet_length(body)), 0) FROM messages WHERE agent_id = ?1",
        id,
    )?;
    let mut stmt = conn.prepare(&format!(
        "SELECT role, body, timestamp_ms FROM messages WHERE agent_id = ?1 AND {IS_MESSAGE} \
         ORDER BY seq IS NULL, seq, timestamp_ms, id"
    ))?;
    let mut rows = stmt.query([id])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        if crate::cancel::checkpoint() {
            return Ok(SessionBytes::Owned(Vec::new()));
        }
        let line = serde_json::json!({
            "role": row.get::<_, String>(0)?,
            "text": row.get::<_, String>(1)?,
            "time": row.get::<_, i64>(2)?,
        })
        .to_string();
        budget.take(line.len())?;
        out.extend_from_slice(line.as_bytes());
        out.push(b'\n');
    }
    Ok(budget.session_bytes(out))
}

/// First and last message times (ms) of a bot's chat.
fn span(path: &Path) -> Option<(i64, i64)> {
    let (db, id) = split_virtual_path(path)?;
    with_connection(db, |conn| {
        conn.query_row(
            &format!(
                "SELECT min(timestamp_ms), max(timestamp_ms) FROM messages \
                 WHERE agent_id = ?1 AND {IS_MESSAGE}"
            ),
            [id],
            |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<i64>>(1)?)),
        )
    })
    .map_err(|e| warn_once_as("grokbot", db, &e))
    .ok()
    .and_then(|(first, last)| Some((first?, last?)))
}

fn message(val: &serde_json::Value) -> Option<Message> {
    let text = val.get("text")?.as_str()?;
    if text.trim().is_empty() {
        return None;
    }
    let message = match val.get("role")?.as_str()? {
        "user" => Message::user(text.to_string()),
        "assistant" => Message::assistant(text.to_string()),
        _ => return None,
    };
    Some(message.at(val.get("time")))
}

fn kind_and_text(val: &serde_json::Value) -> Option<(K, &str)> {
    let kind = match val.get("role")?.as_str()? {
        "user" => K::User,
        "assistant" => K::Assistant,
        _ => return None,
    };
    Some((kind, val.get("text")?.as_str()?))
}

impl AgentPlugin for GrokBotPlugin {
    fn id(&self) -> &'static str {
        "grokbot"
    }

    fn description(&self) -> &'static str {
        "Grok Bot (xAI)"
    }

    fn project_desc(&self) -> &'static str {
        "always \"grokbot\" (a chat has no working directory)"
    }

    fn has_cwd(&self) -> bool {
        false
    }

    fn glob_patterns(&self) -> &'static [&'static str] {
        &["sand-data/search-index.db"]
    }

    fn path_markers(&self) -> &'static [&'static str] {
        &["/sand-data/search-index.db"]
    }

    fn expand_sessions(&self, file: &Path) -> Option<Vec<(PathBuf, SystemTime)>> {
        let rows = with_connection(file, |conn| {
            conn.prepare(&format!(
                "SELECT agent_id, max(timestamp_ms) FROM messages WHERE {IS_MESSAGE} \
                 GROUP BY agent_id"
            ))?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|e| warn_once_as("grokbot", file, &e))
        .unwrap_or_default();
        Some(
            rows.into_iter()
                .filter(|(id, _)| {
                    !id.is_empty()
                        && id != "."
                        && id != ".."
                        && !id.contains(['/', '\\'])
                        && !id.contains(char::is_control)
                })
                .map(|(id, last)| (file.join(id), millis_to_system_time(last)))
                .collect(),
        )
    }

    fn session_mtime(&self, path: &Path) -> Option<SystemTime> {
        span(path).map(|(_, last)| millis_to_system_time(last))
    }

    fn session_created(&self, path: &Path) -> Option<SystemTime> {
        span(path).map(|(first, _)| millis_to_system_time(first))
    }

    fn session_size(&self, path: &Path) -> Option<u64> {
        self.session_bytes(path).map(|bytes| bytes.len() as u64)
    }

    fn session_bytes(&self, path: &Path) -> Option<SessionBytes> {
        let (db, id) = split_virtual_path(path)?;
        with_connection(db, |conn| export(conn, id))
            .map_err(|e| warn_once_as("grokbot", db, &e))
            .ok()
            .filter(|bytes| !bytes.is_empty())
    }

    fn cheap_session_bytes(&self, _path: &Path) -> bool {
        false
    }

    fn prompts_in_session_json(&self) -> bool {
        true
    }
    fn search_texts_in_session_json(&self) -> bool {
        true
    }

    fn raw_content(&self, path: &Path) -> Option<String> {
        self.session_bytes(path)?.into_string()
    }

    fn iter_messages(&self, path: &Path, visit: &mut dyn FnMut(Message) -> bool) {
        if let Some(data) = self.session_bytes(path) {
            self.iter_messages_from_bytes(path, &data, visit);
        }
    }

    fn iter_messages_from_bytes(
        &self,
        _path: &Path,
        data: &[u8],
        visit: &mut dyn FnMut(Message) -> bool,
    ) {
        for_each_jsonl_value_bytes(data, |val| message(val).is_none_or(&mut *visit));
    }

    fn iter_search_records(&self, path: &Path, visit: &mut RecordVisitor<'_>) {
        if let Some(data) = self.session_bytes(path) {
            for_each_jsonl_value_bytes(&data, |val| {
                visit.record(|emit| kind_and_text(val).is_none_or(|(kind, text)| emit(kind, text)))
            });
        }
    }

    fn iter_search_texts(&self, path: &Path, visit: &mut dyn FnMut(&str) -> bool) {
        if let Some(data) = self.session_bytes(path) {
            self.iter_search_texts_from_bytes(path, &data, visit);
        }
    }

    fn iter_search_texts_from_bytes(
        &self,
        _path: &Path,
        data: &[u8],
        visit: &mut dyn FnMut(&str) -> bool,
    ) {
        for_each_jsonl_value_bytes(data, |val| {
            kind_and_text(val).is_none_or(|(_, text)| visit(text))
        });
    }

    fn resolve_project(&self, _path: &Path, _home: &Path) -> Option<String> {
        Some("grokbot".to_string())
    }

    /// The bot's name.
    fn resolve_title(&self, path: &Path, _home: &Path) -> Option<String> {
        let (db, id) = split_virtual_path(path)?;
        let profile =
            std::fs::read(db.parent()?.join("agents").join(id).join("profile.json")).ok()?;
        let profile: serde_json::Value = serde_json::from_slice(&profile).ok()?;
        let name = profile.get("name")?.as_str()?.trim();
        (!name.is_empty()).then(|| name.to_string())
    }

    fn session_id(&self, path: &Path, _home: &Path) -> Option<String> {
        split_virtual_path(path).map(|(_, id)| id.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::MessageRole;

    fn create_db(dir: &Path) -> PathBuf {
        let db = dir.join("search-index.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, agent_id TEXT NOT NULL, \
               entry_id TEXT NOT NULL, role TEXT NOT NULL, timestamp_ms INTEGER NOT NULL, \
               body TEXT NOT NULL, seq INTEGER, in_main_chat INTEGER NOT NULL);
             INSERT INTO messages VALUES
               (3, 'bot-a', 't0s0', 'assistant', 1795257834000, 'here is a plan', 5, 1),
               (2, 'bot-a', 't0u', 'user', 1795257832000, 'plan the trip', 3, 1),
               (1, 'bot-b', 't0u', 'user', 1795257900000, 'set up mail', 3, 1);",
        )
        .unwrap();
        db
    }

    #[test]
    fn each_bot_is_a_session_named_after_it() {
        let tmp = tempfile::tempdir().unwrap();
        let db = create_db(tmp.path());
        let profile = tmp.path().join("agents/bot-a");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("profile.json"), r#"{"name":"Travel planner"}"#).unwrap();

        let mut sessions = PLUGIN.expand_sessions(&db).unwrap();
        sessions.sort();
        assert_eq!(
            sessions,
            [
                (db.join("bot-a"), millis_to_system_time(1795257834000)),
                (db.join("bot-b"), millis_to_system_time(1795257900000)),
            ]
        );
        let path = db.join("bot-a");
        let mut messages = Vec::new();
        PLUGIN.iter_messages(&path, &mut |m| {
            messages.push((m.role, m.text, m.time));
            true
        });
        assert_eq!(
            messages,
            [
                (
                    MessageRole::User,
                    "plan the trip".to_string(),
                    Some(1795257832)
                ),
                (
                    MessageRole::Assistant,
                    "here is a plan".to_string(),
                    Some(1795257834)
                ),
            ]
        );
        let home = Path::new("/");
        assert_eq!(
            PLUGIN.resolve_title(&path, home).as_deref(),
            Some("Travel planner")
        );
        assert_eq!(PLUGIN.resolve_title(&db.join("bot-b"), home), None);
        assert_eq!(PLUGIN.session_id(&path, home).as_deref(), Some("bot-a"));
        assert_eq!(
            PLUGIN.session_created(&path),
            Some(millis_to_system_time(1795257832000))
        );
        assert!(PLUGIN.session_bytes(&db.join("no-such-bot")).is_none());
    }

    #[test]
    fn a_body_past_the_limit_fails_its_bot_only() {
        let tmp = tempfile::tempdir().unwrap();
        let db = create_db(tmp.path());
        Connection::open(&db)
            .unwrap()
            .execute(
                "UPDATE messages SET body = replace(hex(zeroblob(?1)), '0', 'x') \
                 WHERE agent_id = 'bot-b'",
                [33 << 20],
            )
            .unwrap();
        assert_eq!(PLUGIN.expand_sessions(&db).unwrap().len(), 2);
        assert!(PLUGIN.session_bytes(&db.join("bot-b")).is_none());
        assert!(PLUGIN.session_bytes(&db.join("bot-a")).is_some());
    }

    #[test]
    fn rows_that_are_not_messages_are_left_out() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("search-index.db");
        Connection::open(&db)
            .unwrap()
            .execute_batch(
                "CREATE TABLE messages (id INTEGER PRIMARY KEY, agent_id, entry_id, role, \
                   timestamp_ms, body, seq, in_main_chat);
                 INSERT INTO messages VALUES
                   (1, 'bot-a', 't0u', 'user', 1795257832000, 'plan the trip', 3, 1),
                   (2, 'bot-a', 't0s', 'assistant', 1795257834000, NULL, 4, 1),
                   (3, 'bot-a', 't1u', 'user', 'soon', 'no time', 5, 1),
                   (4, NULL, 't0u', 'user', 1795257900000, 'whose', 3, 1),
                   (5, '..', 't0u', 'user', 1795257900000, 'not a name', 3, 1),
                   (6, 'bot' || char(10) || 'c', 't0u', 'user', 1795257900000, 'two lines', 3, 1);",
            )
            .unwrap();
        assert_eq!(
            PLUGIN.expand_sessions(&db).unwrap(),
            [(db.join("bot-a"), millis_to_system_time(1795257832000))]
        );
        let bytes = PLUGIN.session_bytes(&db.join("bot-a")).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&bytes),
            "{\"role\":\"user\",\"text\":\"plan the trip\",\"time\":1795257832000}\n"
        );
    }
}
