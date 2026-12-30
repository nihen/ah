use super::entries::{RecordVisitor, SearchKind as K, TypedVisitor};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use memchr::memmem;
use rayon::prelude::*;

use super::common::{
    RE_HOME_PREFIX, canonicalize_if_exists, decode_claude_project, for_each_jsonl_value,
    for_each_jsonl_value_bytes, is_pid_alive, json_pid, mmap_file, process_start_ticks,
    visit_tool_call, visit_tool_output,
};
use super::{AgentMemoryFile, AgentPlugin, MemoryKind, MemorySource, Message};

/// Parent session id of a subagent transcript
/// (`projects/<project>/<parent id>/subagents/agent-<id>.jsonl`).
fn subagent_parent(path: &Path) -> Option<&str> {
    let dir = path.parent()?;
    let parent = dir.parent()?;
    // `projects/subagents/<id>.jsonl` is a top-level transcript of a
    // project directory named `subagents`.
    if dir.file_name()? != "subagents" || parent.parent()?.parent()?.file_name()? != "projects" {
        return None;
    }
    parent.file_name()?.to_str()
}

/// The `projects/<project>` directory a transcript belongs to.
fn project_dir(path: &Path) -> Option<&Path> {
    match subagent_parent(path) {
        Some(_) => path.parent()?.parent()?.parent(),
        None => path.parent(),
    }
}

/// The values of a line `answer_model` looks at.
const MODEL_PATHS: &[&[&str]] = &[&["type"], &["message", "model"]];

/// The model of an answer. `<synthetic>` marks messages Claude Code wrote
/// itself (e.g. API errors).
fn answer_model(val: &serde_json::Value) -> Option<&str> {
    if val.get("type")?.as_str()? != "assistant" {
        return None;
    }
    val.pointer("/message/model")?
        .as_str()
        .filter(|model| *model != "<synthetic>")
}

pub static PLUGIN: ClaudePlugin = ClaudePlugin;

/// Recent Claude Code versions write several header records (`mode`,
/// `permission-mode`, `bridge-session`, ...) before the first line carrying
/// `cwd`, so look further than the first few lines.
const CWD_SCAN_LINES: usize = 50;
/// Bytes read from the start of a session to find its cwd; most sessions
/// name it well within them.
const CWD_HEAD_BYTES: usize = 32 * 1024;

/// How far from the end of a session to look for title records. They are
/// re-appended after every turn and observed within ~40 KiB of the end;
/// a missed title falls back to the first prompt.
const TITLE_SCAN_TAIL_BYTES: usize = 128 * 1024;

pub struct ClaudePlugin;

impl ClaudePlugin {
    fn extract_cwd_from_bytes(data: &[u8]) -> Option<String> {
        let cwd_needle = b"\"cwd\"";
        for line_bytes in super::common::jsonl_lines(data).take(CWD_SCAN_LINES) {
            if memchr::memmem::find(line_bytes, cwd_needle).is_none() {
                continue;
            }
            let Ok(line) = std::str::from_utf8(line_bytes) else {
                continue;
            };
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(line)
                && let Some(cwd) = val.get("cwd").and_then(|v| v.as_str())
                && !cwd.is_empty()
            {
                return Some(cwd.to_string());
            }
        }
        None
    }

    /// The cwd as `extract_cwd_from_bytes` finds it, read from the first
    /// `CWD_HEAD_BYTES` of the file without mapping it. `None` when those
    /// bytes do not decide it: the file is longer and its complete lines
    /// among them name no cwd.
    fn cwd_from_head(path: &Path) -> Option<Option<String>> {
        use std::io::Read;
        let file = std::fs::File::open(path).ok()?;
        // Reading a FIFO or a device could block, and so could opening it
        // again to map it: such a path has no cwd.
        if !file.metadata().ok()?.is_file() {
            return Some(None);
        }
        let mut head = Vec::with_capacity(CWD_HEAD_BYTES);
        file.take(CWD_HEAD_BYTES as u64)
            .read_to_end(&mut head)
            .ok()?;
        if head.len() < CWD_HEAD_BYTES {
            return Some(Self::extract_cwd_from_bytes(&head));
        }
        let complete = memchr::memrchr(b'\n', &head)?;
        Self::extract_cwd_from_bytes(&head[..complete]).map(Some)
    }

    /// Value of `field` in the latest `record_type` record within the tail of
    /// the session, or `None` when that record is missing or its value is
    /// empty. Title records always start a line with their `type` key, so
    /// anchoring the needle there never matches message text.
    fn latest_record_value(data: &[u8], record_type: &str, field: &str) -> Option<String> {
        let needle = format!("\n{{\"type\":\"{record_type}\"");
        let finder = memmem::FinderRev::new(needle.as_bytes());
        let tail_start = data.len().saturating_sub(TITLE_SCAN_TAIL_BYTES);
        // Start one byte early so a line beginning exactly at `tail_start`
        // still has its preceding newline inside the searched range.
        let search_start = tail_start.saturating_sub(1);
        let mut end = data.len();
        let mut line_starts = std::iter::from_fn(|| {
            let rel_pos = finder.rfind(&data[search_start..end])?;
            end = search_start + rel_pos;
            Some(end + 1)
        })
        .chain((tail_start == 0 && data.starts_with(&needle.as_bytes()[1..])).then_some(0));
        line_starts.find_map(|line_start| {
            let line_end = memchr::memchr(b'\n', &data[line_start..])
                .map_or(data.len(), |idx| line_start + idx);
            // A line that fails to parse (e.g. still being appended) is
            // skipped in favor of the previous record.
            let val =
                serde_json::from_slice::<serde_json::Value>(&data[line_start..line_end]).ok()?;
            if val.get("type").and_then(|v| v.as_str()) != Some(record_type) {
                return None;
            }
            Some(
                val.get(field)
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string),
            )
        })?
    }

    /// Title priority: user-set custom title, then the title Claude Code
    /// generates, then the first user prompt. Claude Code re-appends title
    /// records after each turn, so the latest one of each kind is current
    /// and sits near the end of the file.
    fn extract_title_from_bytes(data: &[u8]) -> Option<String> {
        Self::latest_record_value(data, "custom-title", "customTitle")
            .or_else(|| Self::latest_record_value(data, "ai-title", "aiTitle"))
            .or_else(|| Self::first_user_prompt_from_mmap(data))
    }

    pub(crate) fn first_user_prompt_from_mmap(mmap: &[u8]) -> Option<String> {
        for line_bytes in super::common::jsonl_lines(mmap) {
            if line_bytes.len() < 10 {
                continue;
            }
            if memchr::memmem::find(line_bytes, b"\"type\":\"user\"").is_none() {
                continue;
            }
            let line = std::str::from_utf8(line_bytes).ok()?;
            let val: serde_json::Value = serde_json::from_str(line).ok()?;
            if val.get("type").and_then(|v| v.as_str()) != Some("user") {
                continue;
            }
            let msg = val.get("message")?;
            if let Some(text) = msg
                .get("content")
                .and_then(|v| v.as_str())
                .or_else(|| msg.as_str())
            {
                if !text.starts_with('<') {
                    return Some(text.to_string());
                }
                continue;
            }
            if let Some(contents) = msg.get("content").and_then(|v| v.as_array()) {
                for item in contents {
                    if let Some(text) = item.get("text").and_then(|v| v.as_str())
                        && !text.starts_with('<')
                        && !text.starts_with("# ")
                    {
                        return Some(text.to_string());
                    }
                }
            }
        }
        None
    }
}

impl ClaudePlugin {
    /// Search texts of one record: its messages, then `tool_use` inputs and
    /// `tool_result` contents. Returns `false` when `visit` stops.
    fn visit_search_texts(&self, val: &serde_json::Value, visit: &mut TypedVisitor<'_>) -> bool {
        let role = val.get("type").and_then(|v| v.as_str());
        let Some(content) = val
            .pointer("/message/content")
            .or_else(|| val.get("message").filter(|m| m.is_string()))
        else {
            return true;
        };
        // Every text block, excluding injected user context.
        let texts_ok = match content {
            serde_json::Value::String(text) => match role {
                Some("user") => text.starts_with('<') || visit(K::User, text),
                Some("assistant") => visit(K::Assistant, text),
                _ => true,
            },
            serde_json::Value::Array(items) => items.iter().all(|item| {
                let text = match item.get("type").and_then(|v| v.as_str()) {
                    Some("text" | "input_text") | None => item.get("text").and_then(|v| v.as_str()),
                    _ => None,
                };
                match (role, text) {
                    (Some("user"), Some(text)) => {
                        text.starts_with('<') || text.starts_with("# ") || visit(K::User, text)
                    }
                    (Some("assistant"), Some(text)) => visit(K::Assistant, text),
                    _ => true,
                }
            }),
            _ => true,
        };
        if !texts_ok {
            return false;
        }
        let Some(items) = content.as_array() else {
            return true;
        };
        items
            .iter()
            .all(|item| match item.get("type").and_then(|v| v.as_str()) {
                Some("tool_use" | "server_tool_use") => {
                    visit_tool_call(item.get("name"), item.get("input"), &mut |text| {
                        visit(K::ToolInput, text)
                    })
                }
                // `tool_result`, and server-tool results such as
                // `web_search_tool_result`
                Some(kind) if kind.ends_with("tool_result") => {
                    item.get("content").is_none_or(|content| {
                        visit_tool_output(content, &mut |text| visit(K::ToolOutput, text))
                    })
                }
                _ => true,
            })
    }
}

impl AgentPlugin for ClaudePlugin {
    fn id(&self) -> &'static str {
        "claude"
    }

    fn description(&self) -> &'static str {
        "Claude Code (Anthropic)"
    }

    fn can_resume(&self) -> bool {
        true
    }
    fn prompts_in_session_json(&self) -> bool {
        true
    }
    fn prompts_per_jsonl_line(&self) -> bool {
        true
    }
    fn search_texts_in_session_json(&self) -> bool {
        true
    }
    fn search_texts_per_jsonl_line(&self) -> bool {
        true
    }
    fn can_detect_running(&self) -> bool {
        true
    }
    fn can_memory(&self) -> bool {
        true
    }
    fn can_follow(&self) -> bool {
        true
    }

    fn project_desc(&self) -> &'static str {
        "basename of cwd (raw: decoded from session dir name)"
    }

    fn glob_patterns(&self) -> &'static [&'static str] {
        &[".claude/projects/*/*.jsonl"]
    }

    fn subagent_glob_patterns(&self) -> &'static [&'static str] {
        &[".claude/projects/*/*/subagents/agent-*.jsonl"]
    }

    fn is_subagent(&self, path: &Path) -> bool {
        subagent_parent(path).is_some()
    }

    fn parent_session_id(&self, path: &Path) -> Option<String> {
        subagent_parent(path).map(str::to_string)
    }

    fn resolve_models(&self, path: &Path) -> Option<super::common::ModelList> {
        super::common::jsonl_models(path, b"\"model\"", MODEL_PATHS, answer_model)
    }

    fn resolve_last_model(&self, path: &Path) -> Option<String> {
        super::common::jsonl_last_model(path, b"\"model\"", MODEL_PATHS, answer_model)
    }

    fn path_markers(&self) -> &'static [&'static str] {
        &["/.claude/"]
    }

    fn iter_messages(&self, path: &Path, visit: &mut dyn FnMut(Message) -> bool) {
        for_each_jsonl_value(path, |val| {
            for msg in self.messages_from_value(val) {
                if !visit(msg) {
                    return false;
                }
            }
            true
        });
    }

    fn iter_messages_from_bytes(
        &self,
        _path: &Path,
        data: &[u8],
        visit: &mut dyn FnMut(Message) -> bool,
    ) {
        for_each_jsonl_value_bytes(data, |val| {
            for msg in self.messages_from_value(val) {
                if !visit(msg) {
                    return false;
                }
            }
            true
        });
    }

    fn iter_search_records(&self, path: &Path, visit: &mut RecordVisitor<'_>) {
        for_each_jsonl_value(path, |val| {
            visit.record(|emit| self.visit_search_texts(val, emit))
        });
    }

    fn iter_search_texts(&self, path: &Path, visit: &mut dyn FnMut(&str) -> bool) {
        for_each_jsonl_value(path, |val| {
            self.visit_search_texts(val, &mut |_, text| visit(text))
        });
    }

    /// Only `user` and `assistant` records hold search texts. A quoted
    /// `"type":"user"` outside a JSON string is always a real key.
    fn line_may_hold_search_texts(&self, line: &[u8]) -> bool {
        // JSON allows whitespace around `:`; a `type` value with an escape
        // cannot be read here, so its line is kept.
        static RECORD_TYPE: std::sync::LazyLock<regex::bytes::Regex> =
            std::sync::LazyLock::new(|| {
                regex::bytes::Regex::new(r#""type"\s*:\s*"(?:user"|assistant"|[^"]*\\)"#).unwrap()
            });
        RECORD_TYPE.is_match(line)
    }

    fn iter_search_texts_from_bytes(
        &self,
        _path: &Path,
        data: &[u8],
        visit: &mut dyn FnMut(&str) -> bool,
    ) {
        for_each_jsonl_value_bytes(data, |val| {
            self.visit_search_texts(val, &mut |_, text| visit(text))
        });
    }

    fn messages_from_value(&self, val: &serde_json::Value) -> Vec<Message> {
        let mut msgs = Vec::new();
        match val.get("type").and_then(|v| v.as_str()) {
            Some("user") => {
                let Some(msg) = val.get("message") else {
                    return msgs;
                };
                if let Some(text) = msg
                    .get("content")
                    .and_then(|v| v.as_str())
                    .or_else(|| msg.as_str())
                {
                    if !text.starts_with('<') {
                        msgs.push(Message::user(text.to_string()).at(val.get("timestamp")));
                    }
                    return msgs;
                }
                if let Some(contents) = msg.get("content").and_then(|v| v.as_array()) {
                    for item in contents {
                        let text = match item.get("type").and_then(|v| v.as_str()) {
                            Some("text" | "input_text") => {
                                item.get("text").and_then(|v| v.as_str())
                            }
                            _ => item.get("text").and_then(|v| v.as_str()),
                        };
                        if let Some(text) = text
                            && !text.starts_with('<')
                            && !text.starts_with("# ")
                        {
                            msgs.push(Message::user(text.to_string()).at(val.get("timestamp")));
                            return msgs;
                        }
                    }
                }
            }
            Some("assistant") => {
                if let Some(contents) = val.pointer("/message/content").and_then(|v| v.as_array()) {
                    for item in contents {
                        if item.get("type").and_then(|v| v.as_str()) == Some("text")
                            && let Some(text) = item.get("text").and_then(|v| v.as_str())
                        {
                            msgs.push(
                                Message::assistant(text.to_string()).at(val.get("timestamp")),
                            );
                        }
                    }
                }
            }
            _ => {}
        }
        msgs
    }

    fn resolve_project(&self, path: &Path, _home: &Path) -> Option<String> {
        let raw = project_dir(path)?.file_name()?.to_string_lossy();
        Some(RE_HOME_PREFIX.replace(&raw, "").replace('-', "/"))
    }

    fn resolve_cwd(&self, path: &Path, _home: &Path) -> Option<String> {
        if let Some(cwd) = Self::cwd_from_head(path) {
            return cwd;
        }
        let mmap = mmap_file(path)?;
        Self::extract_cwd_from_bytes(&mmap)
    }

    fn resolve_cwd_from_mmap(&self, _path: &Path, _home: &Path, mmap: &[u8]) -> Option<String> {
        Self::extract_cwd_from_bytes(mmap)
    }

    fn resolve_title(&self, path: &Path, _home: &Path) -> Option<String> {
        let mmap = mmap_file(path)?;
        Self::extract_title_from_bytes(&mmap)
    }

    fn resolve_title_from_mmap(&self, _path: &Path, _home: &Path, mmap: &[u8]) -> Option<String> {
        Self::extract_title_from_bytes(mmap)
    }

    // `claude --resume` cannot open a subagent transcript.
    fn resolve_resume_id(&self, path: &Path, _home: &Path) -> Option<String> {
        if subagent_parent(path).is_some() {
            None
        } else {
            path.file_stem().map(|s| s.to_string_lossy().to_string())
        }
    }

    /// A subagent is identified by its agent id (`agent-<id>.jsonl`).
    fn session_id(&self, path: &Path, home: &Path) -> Option<String> {
        if subagent_parent(path).is_some() {
            let stem = path.file_stem()?.to_str()?;
            return Some(stem.strip_prefix("agent-").unwrap_or(stem).to_string());
        }
        self.resolve_resume_id(path, home)
    }

    fn resume_args(&self, path: &Path, home: &Path) -> Option<Vec<String>> {
        // An id starting with `-` would be read as an option by the CLI.
        let id = self
            .resolve_resume_id(path, home)
            .filter(|id| super::common::is_safe_cli_id(id))?;
        Some(vec!["claude".to_string(), "--resume".to_string(), id])
    }

    fn running_sessions(&self) -> Vec<(String, Option<u32>)> {
        crate::config::resolve_agent_base("claude")
            .map(|base| running_in(&base.join("sessions"), process_start_ticks))
            .unwrap_or_default()
    }

    fn global_memory_sources(&self, home: &Path) -> Vec<MemorySource> {
        let base = claude_base(home);
        vec![
            MemorySource::new(&base, "CLAUDE.md", MemoryKind::Instruction),
            MemorySource::new(&base, "rules/**/*.md", MemoryKind::Rule),
            // Subagent memory, user scope: agent-memory/<agent>/*.md
            MemorySource::new(&base, "agent-memory/*/*.md", MemoryKind::Memory),
            MemorySource::new(&base, "skills/*/SKILL.md", MemoryKind::Skill),
        ]
    }

    fn project_memory_sources(&self, dir: &Path) -> Vec<MemorySource> {
        vec![
            MemorySource::new(dir, "CLAUDE.md", MemoryKind::Instruction),
            MemorySource::new(dir, "CLAUDE.local.md", MemoryKind::Instruction),
            MemorySource::new(dir, ".claude/CLAUDE.md", MemoryKind::Instruction),
            MemorySource::new(dir, ".claude/rules/**/*.md", MemoryKind::Rule),
            MemorySource::new(dir, ".claude/agent-memory/*/*.md", MemoryKind::Memory),
            MemorySource::new(dir, ".claude/agent-memory-local/*/*.md", MemoryKind::Memory),
            MemorySource::new(dir, ".claude/skills/*/SKILL.md", MemoryKind::Skill),
        ]
    }

    /// Auto memory: `projects/<encoded-cwd>/memory/*.md` (MEMORY.md is its index).
    fn agent_memory_files(&self, home: &Path, cwds: Option<&[String]>) -> Vec<AgentMemoryFile> {
        let projects_dir = claude_base(home).join("projects");
        let pattern = format!(
            "{}/*/memory/*.md",
            glob::Pattern::escape(&projects_dir.to_string_lossy())
        );
        let memory_files: Vec<PathBuf> = glob::glob(&pattern)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|p| {
                !p.file_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case("MEMORY.md"))
            })
            .collect();
        // Resolve each project directory's session cwd once, in parallel.
        let project_dirs: HashSet<PathBuf> = memory_files
            .iter()
            .filter_map(|f| f.parent()?.parent().map(Path::to_path_buf))
            .collect();
        let project_cwds: HashMap<PathBuf, Option<String>> = project_dirs
            .into_par_iter()
            .map(|dir| {
                if crate::cancel::checkpoint() {
                    return (dir, None);
                }
                let cwd = claude_project_cwd(&dir, home);
                (dir, cwd)
            })
            .collect();
        let encoded_cwds: Option<HashSet<String>> =
            cwds.map(|c| c.iter().map(|d| encode_path_for_claude(d)).collect());

        memory_files
            .into_iter()
            .filter_map(|path| {
                if crate::cancel::checkpoint() {
                    return None;
                }
                let project_dir = path.parent()?.parent()?;
                let encoded_name = project_dir.file_name()?.to_string_lossy().to_string();
                let session_cwd = project_cwds.get(project_dir).cloned().flatten();
                if let (Some(encoded), Some(cwds)) = (&encoded_cwds, cwds) {
                    let by_cwd = session_cwd
                        .as_deref()
                        .is_some_and(|s| cwds.iter().any(|c| c == s));
                    if !encoded.contains(&encoded_name) && !by_cwd {
                        return None;
                    }
                }
                let project = session_cwd
                    .as_deref()
                    .and_then(|c| Path::new(c).file_name())
                    .map_or_else(
                        || decode_claude_project(&encoded_name),
                        |n| n.to_string_lossy().to_string(),
                    );
                Some(AgentMemoryFile { path, project })
            })
            .collect()
    }
}

/// Claude's config directory (`CLAUDE_CONFIG_DIR` or `~/.claude`).
fn claude_base(home: &Path) -> PathBuf {
    crate::config::resolve_agent_base("claude").unwrap_or_else(|| home.join(".claude"))
}

/// Encode a filesystem path to Claude's project directory naming convention.
/// Claude Code replaces every UTF-16 code unit outside `[A-Za-z0-9]` with `-`:
/// `/Users/you/src/github.com/my_app` → `-Users-you-src-github-com-my-app`
pub(crate) fn encode_path_for_claude(path: &str) -> String {
    path.encode_utf16()
        .map(|u| match char::from_u32(u32::from(u)) {
            Some(c) if c.is_ascii_alphanumeric() => c,
            _ => '-',
        })
        .collect()
}

/// Session files tried, newest first, when looking for a project's cwd.
const PROJECT_CWD_SCAN_LIMIT: usize = 20;
/// Working directory recorded by the newest Claude session in a project
/// directory that has one. Used to name the project and to match the current
/// directory when the encoded directory name alone does not (e.g. a
/// truncated name). Sessions without a readable cwd are skipped.
fn claude_project_cwd(project_dir: &Path, home: &Path) -> Option<String> {
    let mut sessions: Vec<(SystemTime, PathBuf)> = fs::read_dir(project_dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .filter_map(|p| {
            if crate::cancel::requested() {
                return None;
            }
            let mtime = fs::metadata(&p).and_then(|m| m.modified()).ok()?;
            Some((mtime, p))
        })
        .collect();
    sessions.sort_unstable_by(|a, b| b.cmp(a));
    sessions
        .iter()
        .take(PROJECT_CWD_SCAN_LIMIT)
        .find_map(|(_, p)| PLUGIN.resolve_cwd(p, home))
        .map(|c| canonicalize_if_exists(&c))
}

/// Running sessions from Claude Code's `sessions/<pid>.json` registry.
/// `procStart` records the process start time (on Linux, clock ticks since
/// boot); when both it and the live process's start time are known, a
/// mismatch means the PID was reused by an unrelated process.
fn running_in(
    sessions_dir: &Path,
    start_ticks: impl Fn(u32) -> Option<u64>,
) -> Vec<(String, Option<u32>)> {
    let Ok(entries) = std::fs::read_dir(sessions_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Some(val) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
        else {
            continue;
        };
        let Some(pid) = json_pid(&val, "pid") else {
            continue;
        };
        let session_id = val.get("sessionId").and_then(|v| v.as_str()).unwrap_or("");
        if session_id.is_empty() || !is_pid_alive(pid) {
            continue;
        }
        let recorded = val.get("procStart").and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        });
        if let (Some(recorded), Some(actual)) = (recorded, start_ticks(pid))
            && recorded != actual
        {
            continue;
        }
        out.push((session_id.to_string(), Some(pid)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::common::checked_models;

    #[test]
    fn option_like_ids_are_not_resumed() {
        let home = Path::new("/h");
        let hostile = Path::new("/h/.claude/projects/-tmp-p/--dangerously-skip-permissions.jsonl");
        assert_eq!(PLUGIN.resume_args(hostile, home), None);
        let normal = Path::new("/h/.claude/projects/-tmp-p/sess-1.jsonl");
        assert_eq!(
            PLUGIN.resume_args(normal, home),
            Some(vec!["claude".into(), "--resume".into(), "sess-1".into()])
        );
    }

    #[test]
    fn subagent_transcripts_are_recognized_by_layout() {
        let home = Path::new("/h");
        let child = Path::new("/h/.claude/projects/-tmp-p/sess-1/subagents/agent-a1.jsonl");
        assert_eq!(subagent_parent(child), Some("sess-1"));
        assert_eq!(PLUGIN.resume_args(child, home), None);
        // A project directory named `subagents` holds top-level transcripts.
        let top = Path::new("/h/.claude/projects/subagents/sess-2.jsonl");
        assert_eq!(subagent_parent(top), None);
        assert_eq!(
            PLUGIN.resolve_resume_id(top, home).as_deref(),
            Some("sess-2")
        );
    }

    fn fixture(name: &str) -> Vec<u8> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        std::fs::read(path).unwrap()
    }

    #[test]
    fn cwd_found_after_header_records() {
        let data = fixture("claude_session_headers.jsonl");
        assert_eq!(
            ClaudePlugin::extract_cwd_from_bytes(&data).as_deref(),
            Some("/Users/test/headers-project")
        );
    }

    #[test]
    fn cwd_is_read_the_same_from_the_head_and_the_whole_file() {
        let dir = tempfile::tempdir().unwrap();
        let home = Path::new("/h");
        let cwd_line = "{\"cwd\":\"/work\"}\n";
        let filler = format!("{{\"pad\":\"{}\"}}\n", "x".repeat(CWD_HEAD_BYTES));
        let cases = [
            // the whole file fits in the head
            (cwd_line.to_string(), Some("/work")),
            ("{\"type\":\"mode\"}\n".to_string(), None),
            (String::new(), None),
            // the cwd line lies within the head of a longer file
            (format!("{cwd_line}{filler}"), Some("/work")),
            // the cwd line lies beyond the head
            (format!("{filler}{cwd_line}"), Some("/work")),
            (format!("{filler}{filler}"), None),
        ];
        for (i, (content, expected)) in cases.iter().enumerate() {
            let path = dir.path().join(format!("{i}.jsonl"));
            std::fs::write(&path, content).unwrap();
            assert_eq!(PLUGIN.resolve_cwd(&path, home).as_deref(), *expected);
            assert_eq!(
                ClaudePlugin::extract_cwd_from_bytes(content.as_bytes()).as_deref(),
                *expected
            );
        }
    }

    /// A FIFO whose writer sends nothing must not block the lookup.
    #[cfg(unix)]
    #[test]
    fn cwd_lookup_skips_a_fifo() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fifo.jsonl");
        let c_path = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        // Opening for both ends does not wait for a peer and keeps a writer.
        let _writer = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert_eq!(PLUGIN.resolve_cwd(&path, Path::new("/h")), None);
    }

    #[test]
    fn cwd_scan_is_bounded() {
        let mut data = Vec::new();
        for _ in 0..CWD_SCAN_LINES {
            data.extend_from_slice(b"{\"type\":\"mode\",\"mode\":\"default\"}\n");
        }
        data.extend_from_slice(b"{\"type\":\"user\",\"cwd\":\"/late\"}\n");
        assert_eq!(ClaudePlugin::extract_cwd_from_bytes(&data), None);
    }

    #[test]
    fn title_uses_latest_ai_title() {
        let data = fixture("claude_session_headers.jsonl");
        assert_eq!(
            ClaudePlugin::extract_title_from_bytes(&data).as_deref(),
            Some("Add uploader retry with logging")
        );
    }

    #[test]
    fn custom_title_wins_over_ai_title_regardless_of_position() {
        let big = "x".repeat(16 * 1024);
        let data = format!(
            "{{\"type\":\"custom-title\",\"customTitle\":\"my-name\"}}\n\
             {{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"{big}\"}}}}\n\
             {{\"type\":\"ai-title\",\"aiTitle\":\"generated\"}}\n"
        );
        assert_eq!(
            ClaudePlugin::extract_title_from_bytes(data.as_bytes()).as_deref(),
            Some("my-name")
        );
    }

    fn padded_session(title_line: &str, padding: usize) -> Vec<u8> {
        let mut data =
            b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"prompt\"}}\n"
                .to_vec();
        data.extend_from_slice(title_line.as_bytes());
        data.push(b'\n');
        let filler =
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"";
        let fill_len = padding.saturating_sub(filler.len() + "\"}]}}\n".len());
        data.extend_from_slice(filler.as_bytes());
        data.extend(std::iter::repeat_n(b'x', fill_len));
        data.extend_from_slice(b"\"}]}}\n");
        data
    }

    #[test]
    fn title_starting_at_tail_window_start_is_found() {
        let title = "{\"type\":\"custom-title\",\"customTitle\":\"in-window\"}";
        // The title line starts exactly TITLE_SCAN_TAIL_BYTES before the end.
        let data = padded_session(title, TITLE_SCAN_TAIL_BYTES - title.len() - 1);
        assert_eq!(
            ClaudePlugin::extract_title_from_bytes(&data).as_deref(),
            Some("in-window")
        );
    }

    #[test]
    fn title_outside_tail_window_falls_back_to_first_prompt() {
        let title = "{\"type\":\"ai-title\",\"aiTitle\":\"too-far\"}";
        // The title line starts one byte before the window.
        let data = padded_session(title, TITLE_SCAN_TAIL_BYTES - title.len());
        assert_eq!(
            ClaudePlugin::extract_title_from_bytes(&data).as_deref(),
            Some("prompt")
        );
    }

    #[test]
    fn empty_latest_custom_title_does_not_revive_older_one() {
        let data = b"{\"type\":\"custom-title\",\"customTitle\":\"old\"}\n\
{\"type\":\"ai-title\",\"aiTitle\":\"generated\"}\n\
{\"type\":\"custom-title\",\"customTitle\":\"\"}\n";
        assert_eq!(
            ClaudePlugin::extract_title_from_bytes(data).as_deref(),
            Some("generated")
        );
    }

    #[test]
    fn custom_title_keeps_whitespace_but_blank_is_empty() {
        let data = b"{\"type\":\"ai-title\",\"aiTitle\":\"generated\"}\n\
{\"type\":\"custom-title\",\"customTitle\":\" padded \"}\n";
        assert_eq!(
            ClaudePlugin::extract_title_from_bytes(data).as_deref(),
            Some(" padded ")
        );
        let blank = b"{\"type\":\"ai-title\",\"aiTitle\":\"generated\"}\n\
{\"type\":\"custom-title\",\"customTitle\":\"   \"}\n";
        assert_eq!(
            ClaudePlugin::extract_title_from_bytes(blank).as_deref(),
            Some("generated")
        );
    }

    #[test]
    fn message_text_ending_in_title_is_not_a_record() {
        let data = b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n\
{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"x\\n{\\\"type\\\":\\\"ai-title\\\",\\\"aiTitle\\\":\\\"fake\\\"}\"}]}}\n";
        assert_eq!(
            ClaudePlugin::extract_title_from_bytes(data).as_deref(),
            Some("hello")
        );
    }

    #[test]
    fn title_record_type_must_match() {
        let data = b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n\
{\"note\":{\"type\":\"ai-title\",\"aiTitle\":\"nested\"},\"type\":\"summary\"}\n";
        assert_eq!(
            ClaudePlugin::extract_title_from_bytes(data).as_deref(),
            Some("hello")
        );
    }

    #[test]
    fn title_falls_back_to_first_prompt() {
        let data =
            b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"first prompt\"}}\n";
        assert_eq!(
            ClaudePlugin::extract_title_from_bytes(data).as_deref(),
            Some("first prompt")
        );
    }

    #[cfg(unix)]
    #[test]
    fn running_in_checks_liveness_and_pid_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::process::id();
        let write = |name: &str, body: String| std::fs::write(dir.path().join(name), body).unwrap();
        write(
            "a.json",
            format!(r#"{{"pid":{me},"sessionId":"alive","procStart":"100"}}"#),
        );
        write(
            "b.json",
            format!(r#"{{"pid":{me},"sessionId":"reused","procStart":"999"}}"#),
        );
        write(
            "c.json",
            format!(r#"{{"pid":{me},"sessionId":"no-start"}}"#),
        );
        write(
            "d.json",
            format!(r#"{{"pid":{},"sessionId":"dead"}}"#, i32::MAX),
        );
        write("e.json", format!(r#"{{"pid":{me},"sessionId":""}}"#));
        write(
            "f.txt",
            format!(r#"{{"pid":{me},"sessionId":"not-json-ext"}}"#),
        );

        let mut got = running_in(dir.path(), |pid| (pid == me).then_some(100));
        got.sort();
        assert_eq!(
            got,
            vec![
                ("alive".to_string(), Some(me)),
                ("no-start".to_string(), Some(me)),
            ]
        );

        // Start time unavailable (e.g. non-Linux): fall back to liveness only.
        let mut got = running_in(dir.path(), |_| None);
        got.sort();
        let ids: Vec<&str> = got.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, vec!["alive", "no-start", "reused"]);
    }

    #[test]
    fn model_lists_assistant_models_in_first_use_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let lines = [
            r#"{"type":"user","message":{"role":"user","content":"hi","model":"ignored"}}"#,
            r#"{"type":"assistant","message":{"model":"claude-sonnet-5","content":[]}}"#,
            r#"{"type":"assistant","message":{"model":"<synthetic>","content":[]}}"#,
            r#"{"type":"assistant","message":{"model":"claude-opus-5-5","content":[]}}"#,
            r#"{"type":"assistant","message":{"model":"claude-sonnet-5","content":[]}}"#,
        ];
        fs::write(&path, lines.join("\n")).unwrap();
        assert_eq!(
            checked_models(&PLUGIN, &path)
                .map(|m| m.joined())
                .as_deref(),
            Some("claude-sonnet-5,claude-opus-5-5")
        );
        assert_eq!(
            checked_models(&PLUGIN, &path).unwrap().last(),
            "claude-sonnet-5"
        );
        fs::write(&path, lines[0]).unwrap();
        assert!(checked_models(&PLUGIN, &path).is_none());
    }
}
