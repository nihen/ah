use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use regex::Regex;
use regex::bytes::Regex as BytesRegex;

use crate::agents::common::format_mtime;
use crate::agents::{AgentPlugin, Message, MessageRole};
use crate::cli::{Field, SearchMode};

/// Fields that require iterating through all messages.
const MESSAGE_FIELDS: &[Field] = &[
    Field::FirstPrompt,
    Field::LastPrompt,
    Field::Prompts,
    Field::Responses,
    Field::Messages,
    Field::Transcript,
    Field::Turns,
    Field::PromptTimes,
];

/// Fields that require collecting ALL messages (not just the first user message).
const HEAVY_MESSAGE_FIELDS: &[Field] = &[
    Field::LastPrompt,
    Field::Prompts,
    Field::Responses,
    Field::Messages,
    Field::Transcript,
];

fn default_project(path: &Path) -> String {
    path.parent()
        .and_then(|p| p.file_name())
        .map_or_else(|| "?".to_string(), |f| f.to_string_lossy().to_string())
}

fn project_name(value: &str) -> String {
    let trimmed = value.trim_end_matches('/');
    if trimmed.is_empty() {
        return "?".to_string();
    }

    PathBuf::from(trimmed)
        .file_name()
        .map(|f| f.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| trimmed.to_string())
}

fn resolve_project_fallback(path: &Path, plugin: &dyn AgentPlugin, home: &Path) -> String {
    plugin
        .resolve_project(path, home)
        .map_or_else(|| default_project(path), |value| project_name(&value))
}

fn resolve_date(path: &Path, plugin: &dyn AgentPlugin, mtime: SystemTime) -> String {
    plugin
        .resolve_date(path, mtime)
        .unwrap_or_else(|| format_mtime(mtime))
}

fn resolve_created(path: &Path, plugin: &dyn AgentPlugin, mtime: SystemTime) -> String {
    plugin
        .session_created(path)
        .map_or_else(|| format_mtime(mtime), format_mtime)
}

fn truncate_chars(s: &str, limit: usize) -> String {
    if limit == 0 || s.chars().count() <= limit {
        return s.to_string();
    }
    let truncated: String = s.chars().take(limit).collect();
    format!("{}..", truncated)
}

fn resolve_size(path: &Path, plugin: &dyn AgentPlugin) -> u64 {
    plugin.session_size(path).unwrap_or(0)
}

pub fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }

    let escaped = value.replace('\'', "'\"'\"'");
    format!("'{}'", escaped)
}

fn resolve_resume_command(
    path: &Path,
    plugin: &dyn AgentPlugin,
    home: &Path,
    cwd: &Option<String>,
) -> String {
    let Some(args) = plugin.resume_args(path, home) else {
        return String::new();
    };
    if args.is_empty() {
        return String::new();
    }

    let command = args
        .iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");

    match cwd {
        Some(cwd) => format!("cd {} && {}", shell_quote(cwd), command),
        None => command,
    }
}

/// Resolve Matched field. In Raw mode, searches the raw file via mmap;
/// otherwise iterates the search texts (user messages only in Prompt mode).
fn resolve_matched(
    path: &Path,
    plugin: &dyn AgentPlugin,
    opts: &ResolveOpts,
    preloaded_mmap: Option<&[u8]>,
) -> String {
    match opts.search_mode {
        SearchMode::Raw => {
            let Some(bytes_re) = &opts.bytes_query_re else {
                return String::new();
            };
            resolve_matched_mmap(
                path,
                plugin,
                bytes_re,
                preloaded_mmap,
                opts.literal_needle.as_deref(),
                opts.raw_line_local,
            )
        }
        SearchMode::Text | SearchMode::Prompt => {
            let Some(re) = &opts.query_re else {
                return String::new();
            };
            let found = if opts.search_mode == SearchMode::Prompt {
                crate::search::search_prompts(path, plugin, re, None)
            } else {
                crate::search::search_texts(path, plugin, re, None)
            };
            found.unwrap_or_default()
        }
    }
}

/// Fast path: search raw file bytes via mmap.
/// Uses bytes::Regex to find match position, then converts only the
/// surrounding ~200 bytes to UTF-8 for context extraction.
fn resolve_matched_mmap(
    path: &Path,
    plugin: &dyn AgentPlugin,
    bytes_re: &BytesRegex,
    preloaded: Option<&[u8]>,
    literal_needle: Option<&[u8]>,
    line_local: bool,
) -> String {
    if preloaded.is_none() && line_local && plugin.streams_raw_lines(path) {
        return streamed_raw_match(path, plugin, bytes_re, literal_needle).unwrap_or_default();
    }
    let mmap_holder;
    let data: &[u8] = if let Some(d) = preloaded {
        d
    } else {
        mmap_holder = plugin.session_bytes(path);
        match &mmap_holder {
            Some(m) => m,
            None => return String::new(),
        }
    };
    matched_in_bytes(data, bytes_re, literal_needle)
}

/// The context of the first match in `data`, or an empty string.
fn matched_in_bytes(data: &[u8], bytes_re: &BytesRegex, literal_needle: Option<&[u8]>) -> String {
    match first_raw_match(data, bytes_re, literal_needle) {
        Some((start, end)) => extract_context_from_bytes(data, start, end, MATCH_CONTEXT),
        None => String::new(),
    }
}

/// Characters of context around a raw match.
const MATCH_CONTEXT: usize = 30;

/// The byte range of the first raw match in `data`: of the lowercase ASCII
/// `literal_needle` when given (found with memchr), else of `bytes_re`.
fn first_raw_match(
    data: &[u8],
    bytes_re: &BytesRegex,
    literal_needle: Option<&[u8]>,
) -> Option<(usize, usize)> {
    match literal_needle {
        Some(needle) => find_literal_ci(data, needle).map(|start| (start, start + needle.len())),
        None => bytes_re.find(data).map(|m| (m.start(), m.end())),
    }
}

/// The first raw match in a session read line by line, with its context
/// as `matched_in_bytes` gives it on the whole text: the context reaches
/// into the lines around the match. `None` when nothing matches; the
/// matches of the query must lie within lines
/// (`search::raw_matches_lie_within_lines`).
pub fn streamed_raw_match(
    path: &Path,
    plugin: &dyn AgentPlugin,
    bytes_re: &BytesRegex,
    literal_needle: Option<&[u8]>,
) -> Option<String> {
    // The bytes `extract_context_from_bytes` may read on each side.
    let window = MATCH_CONTEXT * 4;
    // The last `window` bytes before the current line.
    let mut before: Vec<u8> = Vec::with_capacity(window);
    // Once a match is found: the bytes around it read so far, where it is
    // in them, and how many bytes after them the context still needs.
    let mut found: Option<(Vec<u8>, usize, usize, usize)> = None;
    plugin.for_each_raw_line(path, &mut |line| {
        if crate::cancel::requested() {
            return false;
        }
        // A skipped line (visited empty) ends the context: the bytes around
        // it are not neighbours.
        if line.is_empty() {
            before.clear();
            return found.is_none();
        }
        if let Some((text, _, _, needed)) = &mut found {
            let take = (*needed).min(line.len());
            text.extend_from_slice(&line[..take]);
            *needed -= take;
            return *needed > 0;
        }
        if let Some((start, end)) = first_raw_match(line, bytes_re, literal_needle) {
            // The line from `window` bytes before the match, after the
            // bytes before the line when the match is near its start.
            let from = start.saturating_sub(window);
            let to = (end + window).min(line.len());
            let mut text = if from == 0 {
                std::mem::take(&mut before)
            } else {
                Vec::new()
            };
            let offset = text.len();
            text.extend_from_slice(&line[from..to]);
            let needed = (end + window).saturating_sub(line.len());
            found = Some((text, offset + start - from, offset + end - from, needed));
            return needed > 0;
        }
        if line.len() >= window {
            before.clear();
            before.extend_from_slice(&line[line.len() - window..]);
        } else {
            let excess = (before.len() + line.len()).saturating_sub(window);
            before.drain(..excess);
            before.extend_from_slice(line);
        }
        true
    });
    let (text, start, end, _) = found?;
    Some(extract_context_from_bytes(&text, start, end, MATCH_CONTEXT))
}

/// Start of the first case-insensitive occurrence of the lowercase ASCII
/// `needle_lower` in `data`, found with memchr.
fn find_literal_ci(data: &[u8], needle_lower: &[u8]) -> Option<usize> {
    if needle_lower.is_empty() {
        return None;
    }
    let first_lower = needle_lower[0];
    let first_upper = first_lower.to_ascii_uppercase();
    let has_case = first_lower != first_upper;

    let mut start = 0;
    loop {
        if start + needle_lower.len() > data.len() {
            return None;
        }
        let found = if has_case {
            memchr::memchr2(first_lower, first_upper, &data[start..])
        } else {
            memchr::memchr(first_lower, &data[start..])
        };
        let pos = found?;
        let abs = start + pos;
        if abs + needle_lower.len() > data.len() {
            return None;
        }
        if data[abs..abs + needle_lower.len()]
            .iter()
            .zip(needle_lower)
            .all(|(h, n)| h.to_ascii_lowercase() == *n)
        {
            return Some(abs);
        }
        start = abs + 1;
    }
}

/// Extract context snippet from raw bytes around a match position.
fn extract_context_from_bytes(data: &[u8], start: usize, end: usize, max_context: usize) -> String {
    // Take a generous byte window around the match (4 bytes per char max in UTF-8)
    let window = max_context.saturating_mul(4);
    let mut slice_start = start.saturating_sub(window);
    let slice_end = end.saturating_add(window).min(data.len());

    // Align slice_start to a UTF-8 char boundary (skip continuation bytes 10xxxxxx)
    while slice_start < start && data[slice_start] & 0xC0 == 0x80 {
        slice_start += 1;
    }

    let slice = &data[slice_start..slice_end];
    let text = match std::str::from_utf8(slice) {
        Ok(t) => t,
        Err(e) => {
            let valid_end = e.valid_up_to();
            if valid_end == 0 {
                return String::new();
            }
            match std::str::from_utf8(&slice[..valid_end]) {
                Ok(t) => t,
                Err(_) => return String::new(),
            }
        }
    };

    // Adjust match positions relative to the slice, snapping to char boundaries
    let mut rel_start = start - slice_start;
    let mut rel_end = end - slice_start;
    if rel_end > text.len() {
        return String::new();
    }
    // Snap to nearest UTF-8 char boundaries (bytes::Regex may return mid-char offsets)
    while rel_start > 0 && !text.is_char_boundary(rel_start) {
        rel_start -= 1;
    }
    while rel_end < text.len() && !text.is_char_boundary(rel_end) {
        rel_end += 1;
    }

    extract_match_context(text, rel_start, rel_end, max_context)
}

/// Extract a snippet around a match, keeping total ~max_context chars.
/// Tries to split context evenly before/after the match.
/// Only examines bytes near the match position — O(max_context), not O(file_size).
pub(crate) fn extract_match_context(
    text: &str,
    start: usize,
    end: usize,
    max_context: usize,
) -> String {
    // Validate that start/end are within bounds and on UTF-8 char boundaries
    if start > end
        || end > text.len()
        || !text.is_char_boundary(start)
        || !text.is_char_boundary(end)
    {
        return String::new();
    }

    // Count chars in the match span
    let match_text = &text[start..end];
    let match_len_chars = match_text.chars().count();
    let remaining = max_context.saturating_sub(match_len_chars);
    let before_chars = remaining / 2;
    let after_chars = remaining - before_chars;

    // Walk backward from start to find ctx_start_byte (before_chars chars back)
    let ctx_start_byte = if before_chars == 0 {
        start
    } else {
        text[..start]
            .char_indices()
            .rev()
            .nth(before_chars - 1)
            .map_or(0, |(i, _)| i)
    };

    // Walk forward from end to find ctx_end_byte (after_chars chars forward)
    let ctx_end_byte = text[end..]
        .char_indices()
        .nth(after_chars)
        .map_or(text.len(), |(i, _)| end + i);

    let mut result = String::new();
    if ctx_start_byte > 0 {
        result.push_str("...");
    }
    result.push_str(&text[ctx_start_byte..ctx_end_byte]);
    if ctx_end_byte < text.len() {
        result.push_str("...");
    }
    result
}

/// Collect all messages once and derive multiple fields from them.
fn resolve_message_fields(
    messages: &[Message],
    fields: &[Field],
    transcript_limit: usize,
) -> BTreeMap<Field, String> {
    let mut map = BTreeMap::new();

    for field in fields {
        if !MESSAGE_FIELDS.contains(field) {
            continue;
        }
        let value = match field {
            Field::FirstPrompt => messages
                .iter()
                .find(|m| m.role == MessageRole::User)
                .map(|m| m.text.clone())
                .unwrap_or_default(),
            Field::LastPrompt => messages
                .iter()
                .rev()
                .find(|m| m.role == MessageRole::User)
                .map(|m| m.text.clone())
                .unwrap_or_default(),
            Field::Prompts => {
                let arr: Vec<_> = messages
                    .iter()
                    .filter(|m| m.role == MessageRole::User)
                    .map(|m| serde_json::Value::String(m.text.clone()))
                    .collect();
                serde_json::to_string(&arr).unwrap_or_else(|_| "[]".to_string())
            }
            Field::Responses => {
                let arr: Vec<_> = messages
                    .iter()
                    .filter(|m| m.role == MessageRole::Assistant)
                    .map(|m| serde_json::Value::String(m.text.clone()))
                    .collect();
                serde_json::to_string(&arr).unwrap_or_else(|_| "[]".to_string())
            }
            Field::Messages => {
                let arr: Vec<_> = messages
                    .iter()
                    .map(|m| {
                        let role = match m.role {
                            MessageRole::User => "user",
                            MessageRole::Assistant => "assistant",
                        };
                        let mut item = serde_json::Map::new();
                        item.insert(
                            "role".to_string(),
                            serde_json::Value::String(role.to_string()),
                        );
                        item.insert(
                            "text".to_string(),
                            serde_json::Value::String(m.text.clone()),
                        );
                        serde_json::Value::Object(item)
                    })
                    .collect();
                serde_json::to_string(&arr).unwrap_or_else(|_| "[]".to_string())
            }
            Field::Transcript => {
                let mut body = String::new();
                for m in messages {
                    if !body.is_empty() {
                        body.push('\n');
                    }
                    body.push_str(&m.text);
                    if transcript_limit > 0 && body.chars().count() >= transcript_limit {
                        body = body.chars().take(transcript_limit).collect();
                        body.push_str("..");
                        break;
                    }
                }
                body
            }
            Field::Turns => messages
                .iter()
                .filter(|m| m.role == MessageRole::User)
                .count()
                .to_string(),
            // Replaced by the caller, which can ask the plugin for times
            // recorded outside the messages.
            Field::PromptTimes => String::new(),
            _ => unreachable!(),
        };
        map.insert(*field, value);
    }

    map
}

/// `prompt_times` value: a JSON array with one entry per user prompt. Times
/// missing from the messages come from `AgentPlugin::prompt_times` when it
/// accounts for every prompt.
fn prompt_times_json(plugin: &dyn AgentPlugin, path: &Path, mut times: Vec<Option<i64>>) -> String {
    if times.iter().any(Option::is_none)
        && let Some(recorded) = plugin
            .prompt_times(path)
            .filter(|recorded| recorded.len() == times.len())
    {
        times = recorded;
    }
    let times: Vec<String> = times
        .into_iter()
        .map(|t| t.map_or_else(|| "null".to_string(), |t| t.to_string()))
        .collect();
    format!("[{}]", times.join(","))
}

/// Options for resolve_fields that remain constant across files.
pub struct ResolveOpts {
    pub transcript_limit: usize,
    pub title_limit: usize,
    pub query_re: Option<Regex>,
    pub bytes_query_re: Option<BytesRegex>,
    pub search_mode: SearchMode,
    /// Pre-computed lowercase needle for fast literal match context extraction.
    pub literal_needle: Option<Vec<u8>>,
    /// Whether the raw matches of the query lie within lines, so sessions
    /// read line by line need not be loaded whole.
    pub raw_line_local: bool,
}

impl ResolveOpts {
    pub fn new(query: &str, transcript_limit: usize, title_limit: usize) -> Self {
        let query_re = if !query.is_empty() {
            Regex::new(&format!("(?i){}", query)).ok()
        } else {
            None
        };
        let bytes_query_re = if !query.is_empty() {
            BytesRegex::new(&format!("(?iu){}", query)).ok()
        } else {
            None
        };
        let literal_needle = if !query.is_empty() && Self::is_literal_ascii(query) {
            Some(
                query
                    .as_bytes()
                    .iter()
                    .map(|b| b.to_ascii_lowercase())
                    .collect(),
            )
        } else {
            None
        };
        Self {
            transcript_limit,
            title_limit,
            query_re,
            bytes_query_re,
            search_mode: SearchMode::Text,
            literal_needle,
            raw_line_local: crate::search::raw_matches_lie_within_lines(query),
        }
    }

    fn is_literal_ascii(query: &str) -> bool {
        query.is_ascii()
            && !query.chars().any(|c| {
                matches!(
                    c,
                    '\\' | '.'
                        | '^'
                        | '$'
                        | '*'
                        | '+'
                        | '?'
                        | '('
                        | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '|'
                )
            })
    }

    pub fn with_search_mode(mut self, mode: SearchMode) -> Self {
        self.search_mode = mode;
        self
    }

    pub fn default_with_title_limit(title_limit: usize) -> Self {
        Self {
            title_limit,
            ..Default::default()
        }
    }
}

impl Default for ResolveOpts {
    fn default() -> Self {
        Self {
            transcript_limit: 0,
            title_limit: 0,
            query_re: None,
            bytes_query_re: None,
            search_mode: SearchMode::Text,
            literal_needle: None,
            raw_line_local: false,
        }
    }
}

pub fn resolve_fields(
    path: &Path,
    plugin: &dyn AgentPlugin,
    mtime: SystemTime,
    home: &Path,
    fields: &[Field],
    opts: &ResolveOpts,
) -> BTreeMap<Field, String> {
    resolve_fields_with_mmap(path, plugin, mtime, home, fields, opts, None)
}

pub fn resolve_fields_with_mmap(
    path: &Path,
    plugin: &dyn AgentPlugin,
    mtime: SystemTime,
    home: &Path,
    fields: &[Field],
    opts: &ResolveOpts,
    preloaded_mmap: Option<&[u8]>,
) -> BTreeMap<Field, String> {
    let mut map = BTreeMap::new();
    let other_cloud = plugin.id() == crate::cloud::providers::PLUGIN.id();
    let cloud = other_cloud || crate::cloud::is_cache_path(path);

    // Resolve cwd once (needed by Project, Cwd, ResumeCmd)
    let needs_cwd = fields.iter().any(|f| {
        matches!(
            f,
            Field::Cwd | Field::Project | Field::ProjectRaw | Field::ResumeCmd
        )
    });
    let cwd = if needs_cwd {
        if let Some(mmap) = preloaded_mmap {
            plugin.resolve_cwd_from_mmap(path, home, mmap)
        } else {
            plugin.resolve_cwd(path, home)
        }
    } else {
        None
    };

    // Try resolving title via plugin first (fast path: no message iteration needed)
    let plugin_title = if fields.contains(&Field::Title) {
        if let Some(mmap) = preloaded_mmap {
            plugin.resolve_title_from_mmap(path, home, mmap)
        } else {
            plugin.resolve_title(path, home)
        }
    } else {
        None
    };

    // Determine what level of message iteration is needed.
    // Title falls back to FirstPrompt, so include it when Title is requested
    // AND plugin didn't provide a title.
    let needs_first_prompt_for_title = fields.contains(&Field::Title)
        && plugin_title.is_none()
        && !fields.contains(&Field::FirstPrompt);
    let needs_any_message =
        fields.iter().any(|f| MESSAGE_FIELDS.contains(f)) || needs_first_prompt_for_title;
    let needs_heavy = fields.iter().any(|f| HEAVY_MESSAGE_FIELDS.contains(f));

    let resolve_message_fields_list: Vec<Field> = if needs_first_prompt_for_title {
        let mut list: Vec<Field> = fields.to_vec();
        list.push(Field::FirstPrompt);
        list
    } else {
        fields.to_vec()
    };

    // Use iter_messages_from_bytes when we have pre-loaded mmap to avoid redundant file I/O
    macro_rules! iter_msgs {
        ($plugin:expr, $path:expr, $visit:expr) => {
            if let Some(data) = preloaded_mmap {
                $plugin.iter_messages_from_bytes($path, data, $visit);
            } else {
                $plugin.iter_messages($path, $visit);
            }
        };
    }

    let message_results = if needs_heavy {
        let mut collected = Vec::new();
        let mut retained = 0usize;
        let mut last_prompt = None;
        let mut turn_count = 0usize;
        let mut prompt_times = Vec::new();
        let mut truncated = false;
        let needs_tail = resolve_message_fields_list
            .iter()
            .any(|field| matches!(field, Field::LastPrompt | Field::Turns | Field::PromptTimes));
        iter_msgs!(plugin, path, &mut |message| {
            if crate::cancel::requested() {
                return false;
            }
            if message.role == MessageRole::User {
                turn_count += 1;
                if resolve_message_fields_list.contains(&Field::LastPrompt) {
                    let mut end = message
                        .text
                        .len()
                        .min(crate::show::MAX_RETAINED_TRANSCRIPT_BYTES);
                    while !message.text.is_char_boundary(end) {
                        end -= 1;
                    }
                    last_prompt = Some(message.text[..end].to_owned());
                    truncated |= end < message.text.len();
                }
                if resolve_message_fields_list.contains(&Field::PromptTimes)
                    && prompt_times.len() < 1_000_000
                {
                    prompt_times.push(message.time);
                }
            }
            // Messages are kept up to the first that does not fit, so the
            // kept ones stay a contiguous prefix of the transcript.
            let cost = message.text.len().saturating_add(128);
            if truncated
                || retained.saturating_add(cost) > crate::show::MAX_RETAINED_TRANSCRIPT_BYTES
            {
                truncated = true;
                return needs_tail;
            }
            retained += cost;
            collected.push(message);
            true
        });
        let mut result = resolve_message_fields(
            &collected,
            &resolve_message_fields_list,
            opts.transcript_limit,
        );
        if resolve_message_fields_list.contains(&Field::LastPrompt) {
            result.insert(Field::LastPrompt, last_prompt.unwrap_or_default());
        }
        if resolve_message_fields_list.contains(&Field::Turns) {
            result.insert(Field::Turns, turn_count.to_string());
        }
        if resolve_message_fields_list.contains(&Field::PromptTimes) {
            result.insert(
                Field::PromptTimes,
                prompt_times_json(plugin, path, prompt_times),
            );
        }
        if truncated {
            eprintln!("Transcript fields truncated at the retained-data safety limit.");
        }
        result
    } else if needs_any_message {
        let needs_first_prompt = resolve_message_fields_list.contains(&Field::FirstPrompt);
        let needs_times = resolve_message_fields_list.contains(&Field::PromptTimes);
        let needs_turns = needs_times || resolve_message_fields_list.contains(&Field::Turns);
        let mut first_prompt: Option<String> = None;
        let mut turn_count: usize = 0;
        let mut prompt_times: Vec<Option<i64>> = Vec::new();

        iter_msgs!(plugin, path, &mut |message| {
            if crate::cancel::requested() {
                return false;
            }
            if message.role == MessageRole::User {
                turn_count += 1;
                if needs_times {
                    prompt_times.push(message.time);
                }
                if first_prompt.is_none() && needs_first_prompt {
                    first_prompt = Some(message.text);
                    if !needs_turns {
                        return false;
                    }
                }
            }
            true
        });

        let mut result = BTreeMap::new();
        if let Some(fp) = first_prompt {
            result.insert(Field::FirstPrompt, fp);
        }
        if resolve_message_fields_list.contains(&Field::Turns) {
            result.insert(Field::Turns, turn_count.to_string());
        }
        if needs_times {
            result.insert(
                Field::PromptTimes,
                prompt_times_json(plugin, path, prompt_times),
            );
        }
        result
    } else {
        BTreeMap::new()
    };

    // Title may fall back to first_prompt (first line, truncated) from message_results
    let title_fallback = || {
        message_results
            .get(&Field::FirstPrompt)
            .filter(|s| !s.is_empty())
            .map(|s| {
                let first_line = s.lines().next().unwrap_or(s);
                truncate_chars(first_line, opts.title_limit)
            })
    };

    // `model` and `models` share one scan; `model` alone may need less.
    let models_cell = std::cell::OnceCell::new();
    let models = || models_cell.get_or_init(|| plugin.resolve_models(path));

    for field in fields {
        if let Some(value) = message_results.get(field) {
            map.insert(*field, value.clone());
            continue;
        }

        let value = match field {
            Field::Agent => crate::config::find_agent_for_path(path)
                .map_or_else(|| plugin.id().to_string(), |a| a.id.clone()),
            Field::Origin => if cloud { "cloud" } else { "local" }.into(),
            Field::Coverage if other_cloud => crate::cloud::providers::coverage(path),
            Field::Coverage if cloud => "latest-turn".into(),
            Field::Url if other_cloud => {
                crate::cloud::providers::url_for_path(path).unwrap_or_default()
            }
            Field::Url => crate::cloud::url_for_path(path),
            Field::Originator if other_cloud => crate::cloud::providers::originator(path),
            Field::ThreadSource if other_cloud => crate::cloud::providers::thread_source(path),
            Field::Project | Field::ProjectRaw if cloud => String::new(),
            Field::Project => match cwd {
                Some(ref cwd_str) => project_name(cwd_str),
                None => resolve_project_fallback(path, plugin, home),
            },
            Field::ProjectRaw => plugin
                .resolve_project(path, home)
                .unwrap_or_else(|| default_project(path)),
            Field::ModifiedAt => resolve_date(path, plugin, mtime),
            Field::CreatedAt => resolve_created(path, plugin, mtime),
            Field::Title => plugin_title
                .clone()
                .map(|s| truncate_chars(&s, opts.title_limit))
                .or_else(title_fallback)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    path.file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_default(),
            Field::Path => path.to_string_lossy().to_string(),
            Field::Cwd => cwd.clone().unwrap_or_default(),
            Field::Id => plugin.session_id(path, home).unwrap_or_default(),
            Field::ParentId => plugin.parent_session_id(path).unwrap_or_default(),
            Field::Model if fields.contains(&Field::Models) => models()
                .as_ref()
                .map(|m| m.last().to_string())
                .unwrap_or_default(),
            Field::Model => plugin.resolve_last_model(path).unwrap_or_default(),
            Field::Models => models().as_ref().map(|m| m.joined()).unwrap_or_default(),
            Field::ResumeCmd => resolve_resume_command(path, plugin, home, &cwd),
            Field::Size => resolve_size(path, plugin).to_string(),
            Field::Archived => plugin.is_archived(path).to_string(),
            Field::Matched => resolve_matched(path, plugin, opts, preloaded_mmap),
            _ => String::new(),
        };
        map.insert(*field, value);
    }

    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::common::mmap_file;
    use crate::agents::find_plugin;
    use std::path::PathBuf;
    use std::sync::Once;

    static INIT: Once = Once::new();

    fn ensure_config() {
        INIT.call_once(|| {
            let home = crate::agents::common::canonical_home();
            crate::config::init(&home);
        });
    }

    fn fixture_path(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    fn opts(transcript_limit: usize, title_limit: usize) -> ResolveOpts {
        ResolveOpts::new("", transcript_limit, title_limit)
    }

    #[test]
    fn test_resolve_fields_claude() {
        ensure_config();
        let path = fixture_path("claude_session.jsonl");
        let plugin = find_plugin("claude").unwrap();
        let home = Path::new("/Users/test");
        let fields = vec![
            Field::Agent,
            Field::Project,
            Field::Title,
            Field::Turns,
            Field::Size,
            Field::FirstPrompt,
        ];
        let result = resolve_fields(
            &path,
            plugin,
            SystemTime::now(),
            home,
            &fields,
            &opts(500, 30),
        );
        assert_eq!(result.get(&Field::Agent).unwrap(), "claude");
        assert_eq!(result.get(&Field::Project).unwrap(), "myproject");
        assert_eq!(result.get(&Field::Title).unwrap(), "fix-auth-bug");
        assert_eq!(result.get(&Field::Turns).unwrap(), "2");
        assert_eq!(result.get(&Field::FirstPrompt).unwrap(), "fix the auth bug");
        assert!(result.get(&Field::Size).unwrap().parse::<u64>().unwrap() > 0);
    }

    #[test]
    fn test_resolve_project_codex_basename() {
        let path = fixture_path("codex_session.jsonl");
        let plugin = find_plugin("codex").unwrap();
        let home = Path::new("/Users/test");
        let fields = vec![Field::Project];
        let result = resolve_fields(
            &path,
            plugin,
            SystemTime::now(),
            home,
            &fields,
            &opts(500, 30),
        );
        assert_eq!(result.get(&Field::Project).unwrap(), "api-server");
    }

    #[test]
    fn test_resolve_transcript_gemini() {
        let path = fixture_path("gemini_session.json");
        let plugin = find_plugin("gemini").unwrap();
        let fields = vec![Field::Transcript];
        let result = resolve_fields(
            &path,
            plugin,
            SystemTime::now(),
            Path::new("/"),
            &fields,
            &opts(500, 30),
        );
        let body = result.get(&Field::Transcript).unwrap();
        assert!(body.contains("review this plan"));
        assert!(body.contains("Looks good."));
    }

    #[test]
    fn test_resolve_messages_cursor() {
        let path = fixture_path("cursor_session.jsonl");
        let plugin = find_plugin("cursor").unwrap();
        let fields = vec![Field::Messages];
        let result = resolve_fields(
            &path,
            plugin,
            SystemTime::now(),
            Path::new("/"),
            &fields,
            &opts(500, 30),
        );
        let arr: Vec<serde_json::Value> =
            serde_json::from_str(result.get(&Field::Messages).unwrap()).unwrap();
        assert_eq!(arr[0]["role"], "user");
        assert_eq!(arr[1]["role"], "assistant");
    }

    #[test]
    fn test_resolve_turns_gemini() {
        let path = fixture_path("gemini_session.json");
        let plugin = find_plugin("gemini").unwrap();
        let fields = vec![Field::Turns];
        let result = resolve_fields(
            &path,
            plugin,
            SystemTime::now(),
            Path::new("/"),
            &fields,
            &opts(500, 30),
        );
        assert_eq!(result.get(&Field::Turns).unwrap(), "2");
    }

    #[test]
    fn test_resolve_fields_gemini_jsonl() {
        let path = fixture_path("gemini_session.jsonl");
        let plugin = find_plugin("gemini").unwrap();
        let fields = vec![Field::Turns, Field::FirstPrompt, Field::Id];
        let result = resolve_fields(
            &path,
            plugin,
            SystemTime::now(),
            Path::new("/"),
            &fields,
            &opts(500, 30),
        );
        assert_eq!(result.get(&Field::Turns).unwrap(), "2");
        assert_eq!(
            result.get(&Field::FirstPrompt).unwrap(),
            "draft the migration plan"
        );
        assert_eq!(result.get(&Field::Id).unwrap(), "gemini-jsonl-001");
    }

    #[test]
    fn test_resolve_matched_prompt_only() {
        let path = fixture_path("claude_session.jsonl");
        let plugin = find_plugin("claude").unwrap();
        let fields = vec![Field::Matched];
        let result = resolve_fields(
            &path,
            plugin,
            SystemTime::now(),
            Path::new("/"),
            &fields,
            &ResolveOpts::new("auth", 500, 30),
        );
        assert!(result.get(&Field::Matched).unwrap().contains("auth"));
    }

    #[test]
    fn test_resolve_resume_command_claude() {
        let path = fixture_path("claude_session.jsonl");
        let plugin = find_plugin("claude").unwrap();
        let home = Path::new("/Users/test");
        let fields = vec![Field::ResumeCmd];
        let result = resolve_fields(
            &path,
            plugin,
            SystemTime::now(),
            home,
            &fields,
            &opts(500, 30),
        );
        assert_eq!(
            result.get(&Field::ResumeCmd),
            Some(&"cd '/Users/test/myproject' && 'claude' '--resume' 'claude_session'".to_string())
        );
    }

    #[test]
    fn test_resolve_resume_command_codex() {
        let path = fixture_path("codex_session.jsonl");
        let plugin = find_plugin("codex").unwrap();
        let home = Path::new("/Users/test");
        let fields = vec![Field::ResumeCmd];
        let result = resolve_fields(
            &path,
            plugin,
            SystemTime::now(),
            home,
            &fields,
            &opts(500, 30),
        );
        assert_eq!(
            result.get(&Field::ResumeCmd),
            Some(&"cd '/Users/test/api-server' && 'codex' 'resume' 'codex-sess-001'".to_string())
        );
    }

    #[test]
    fn test_truncate_chars() {
        assert_eq!(truncate_chars("short", 30), "short");
        assert_eq!(truncate_chars("hello world", 5), "hello..");
        assert_eq!(truncate_chars("exact", 5), "exact");
        assert_eq!(truncate_chars("日本語テスト", 3), "日本語..");
        assert_eq!(truncate_chars("anything", 0), "anything");
    }

    #[test]
    fn test_title_fallback_truncated() {
        let path = fixture_path("codex_session.jsonl");
        let plugin = find_plugin("codex").unwrap();
        let home = Path::new("/Users/test");
        let fields = vec![Field::Title];
        let result = resolve_fields(
            &path,
            plugin,
            SystemTime::now(),
            home,
            &fields,
            &opts(500, 10),
        );
        let title = result.get(&Field::Title).unwrap();
        assert!(title.ends_with("..") || title.chars().count() <= 10);
    }

    #[test]
    fn test_title_fallback_without_first_prompt_field() {
        let path = fixture_path("codex_session.jsonl");
        let plugin = find_plugin("codex").unwrap();
        let home = Path::new("/Users/test");
        let fields = vec![Field::Title];
        let result = resolve_fields(
            &path,
            plugin,
            SystemTime::now(),
            home,
            &fields,
            &opts(500, 30),
        );
        let title = result.get(&Field::Title).unwrap();
        assert!(
            !title.is_empty(),
            "Title should not be empty when first prompt exists"
        );
    }

    #[test]
    fn test_title_explicit_truncated_by_limit() {
        let path = fixture_path("claude_session.jsonl");
        let plugin = find_plugin("claude").unwrap();
        let home = Path::new("/Users/test");
        let fields = vec![Field::Title];
        let result = resolve_fields(
            &path,
            plugin,
            SystemTime::now(),
            home,
            &fields,
            &opts(500, 5),
        );
        assert_eq!(result.get(&Field::Title).unwrap(), "fix-a..");
    }

    #[test]
    fn test_title_explicit_no_truncate_when_short() {
        let path = fixture_path("claude_session.jsonl");
        let plugin = find_plugin("claude").unwrap();
        let home = Path::new("/Users/test");
        let fields = vec![Field::Title];
        let result = resolve_fields(
            &path,
            plugin,
            SystemTime::now(),
            home,
            &fields,
            &opts(500, 50),
        );
        assert_eq!(result.get(&Field::Title).unwrap(), "fix-auth-bug");
    }

    #[test]
    fn test_title_no_limit() {
        let path = fixture_path("codex_session.jsonl");
        let plugin = find_plugin("codex").unwrap();
        let home = Path::new("/Users/test");
        let fields = vec![Field::Title];
        let result = resolve_fields(
            &path,
            plugin,
            SystemTime::now(),
            home,
            &fields,
            &opts(500, 0),
        );
        let title = result.get(&Field::Title).unwrap();
        assert!(!title.is_empty());
        assert!(!title.ends_with(".."), "title_limit=0 should not truncate");
    }

    #[test]
    fn test_cursor_title_unwraps_user_query() {
        let path = fixture_path("cursor_user_query.jsonl");
        let plugin = find_plugin("cursor").unwrap();
        let fields = vec![Field::Title];
        let result = resolve_fields(
            &path,
            plugin,
            SystemTime::now(),
            Path::new("/"),
            &fields,
            &opts(500, 80),
        );
        assert_eq!(result.get(&Field::Title).unwrap(), "wrapped prompt line");
    }

    #[test]
    fn test_claude_user_content_array() {
        let path = fixture_path("claude_user_array.jsonl");
        let plugin = find_plugin("claude").unwrap();
        let fields = vec![Field::FirstPrompt];
        let result = resolve_fields(
            &path,
            plugin,
            SystemTime::now(),
            Path::new("/Users/test"),
            &fields,
            &opts(500, 30),
        );
        assert_eq!(
            result.get(&Field::FirstPrompt).unwrap(),
            "from array content"
        );
    }

    #[test]
    fn test_title_fallback_to_stem() {
        let plugin = find_plugin("cursor").unwrap();
        let dir = std::env::temp_dir().join(format!("ah-title-stem-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("only_assistant.jsonl");
        std::fs::write(
            &empty,
            r#"{"role":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#,
        )
        .unwrap();
        let fields = vec![Field::Title];
        let result = resolve_fields(
            &empty,
            plugin,
            SystemTime::now(),
            Path::new("/"),
            &fields,
            &opts(500, 30),
        );
        assert_eq!(result.get(&Field::Title).unwrap(), "only_assistant");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_resolve_matched_mmap_basic() {
        let path = fixture_path("claude_session.jsonl");
        let re = BytesRegex::new("(?iu)auth").unwrap();
        let result = resolve_matched_mmap(
            &path,
            find_plugin("claude").unwrap(),
            &re,
            None,
            None,
            false,
        );
        assert!(!result.is_empty());
        assert!(result.contains("auth"));
    }

    #[test]
    fn test_resolve_matched_mmap_no_match() {
        let path = fixture_path("claude_session.jsonl");
        let re = BytesRegex::new("ZZZZNOTEXIST").unwrap();
        let result = resolve_matched_mmap(
            &path,
            find_plugin("claude").unwrap(),
            &re,
            None,
            None,
            false,
        );
        assert!(result.is_empty());
    }

    #[test]
    fn test_resolve_matched_mmap_nonexistent_file() {
        let re = BytesRegex::new("test").unwrap();
        let result = resolve_matched_mmap(
            Path::new("/nonexistent"),
            find_plugin("claude").unwrap(),
            &re,
            None,
            None,
            false,
        );
        assert!(result.is_empty());
    }

    #[test]
    fn test_resolve_matched_mmap_returns_first_match_only() {
        let dir = std::env::temp_dir().join(format!("ah-matched-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("many_matches.txt");
        let content = (0..10)
            .map(|i| format!("line {} hello world", i))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, content).unwrap();
        let re = BytesRegex::new("hello").unwrap();
        let result = resolve_matched_mmap(
            &path,
            find_plugin("claude").unwrap(),
            &re,
            None,
            None,
            false,
        );
        // Returns only the first match context (no " | " separator)
        assert!(result.contains("hello"));
        assert!(
            !result.contains(" | "),
            "Should return single excerpt, got: {}",
            result
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_resolve_matched_prompts() {
        let path = fixture_path("claude_session.jsonl");
        let plugin = find_plugin("claude").unwrap();
        let re = Regex::new("(?i)auth").unwrap();
        let result = crate::search::search_prompts(&path, plugin, &re, None).unwrap_or_default();
        assert!(result.contains("auth"));
    }

    #[test]
    fn test_resolve_matched_prompts_no_assistant_match() {
        // "fix" appears only in assistant response "I'll fix that for you."
        let path = fixture_path("claude_session.jsonl");
        let plugin = find_plugin("claude").unwrap();
        let re = Regex::new("(?i)fix that").unwrap();
        let result = crate::search::search_prompts(&path, plugin, &re, None).unwrap_or_default();
        // Should NOT match since it's in assistant text, not user prompt
        assert!(result.is_empty());
    }

    #[test]
    fn test_extract_match_context_basic() {
        let text = "hello world, this is a test string";
        let start = text.find("test").unwrap();
        let end = start + "test".len();
        let result = extract_match_context(text, start, end, 10);
        assert!(result.contains("test"));
    }

    #[test]
    fn test_extract_match_context_no_before_context() {
        // When match is long enough that before_chars == 0
        let text = "abcdefghijklmnopqrstuvwxyz";
        // Match the entire string (match_len_chars >= max_context)
        let result = extract_match_context(text, 0, text.len(), 5);
        assert!(!result.is_empty());
    }

    #[test]
    fn test_extract_match_context_multibyte() {
        let text = "こんにちは世界テスト文字列";
        // Find "テスト" in the string
        let start = text.find("テスト").unwrap();
        let end = start + "テスト".len();
        let result = extract_match_context(text, start, end, 10);
        assert!(result.contains("テスト"));
    }

    #[test]
    fn test_extract_match_context_invalid_boundary() {
        let text = "café";
        // 'é' is 2 bytes (0xC3 0xA9); byte offset 3 is the start of 'é' and byte offset 4 is mid-character
        let result = extract_match_context(text, 4, 5, 10);
        assert_eq!(result, "");
    }

    #[test]
    fn test_extract_match_context_at_start() {
        let text = "hello world";
        let result = extract_match_context(text, 0, 5, 10);
        assert!(result.starts_with("hello"));
    }

    #[test]
    fn test_extract_match_context_at_end() {
        let text = "hello world";
        let result = extract_match_context(text, 6, 11, 10);
        assert!(result.ends_with("world"));
    }

    #[test]
    fn test_extract_context_from_bytes_ascii() {
        let data = b"hello world test string";
        let start = 12; // "test"
        let end = 16;
        let result = extract_context_from_bytes(data, start, end, 10);
        assert!(result.contains("test"));
    }

    #[test]
    fn test_extract_context_from_bytes_multibyte() {
        let text = "前後のテスト文字列です";
        let data = text.as_bytes();
        let start = text.find("テスト").unwrap();
        let end = start + "テスト".len();
        let result = extract_context_from_bytes(data, start, end, 10);
        assert!(result.contains("テスト"));
    }

    #[test]
    fn test_extract_context_from_bytes_boundary_snap() {
        // Simulate bytes::Regex returning mid-char offset
        let text = "cafébar";
        let data = text.as_bytes();
        // 'é' = bytes [4,5], so offset 5 is mid-char in the 'é'
        // This should snap and still produce output
        let result = extract_context_from_bytes(data, 4, 6, 10);
        assert!(!result.is_empty());
    }

    #[test]
    fn test_claude_first_user_prompt_from_mmap() {
        use crate::agents::claude::ClaudePlugin;
        let path = fixture_path("claude_session.jsonl");
        let mmap = mmap_file(&path).unwrap();
        let result = ClaudePlugin::first_user_prompt_from_mmap(&mmap);
        assert_eq!(result, Some("fix the auth bug".to_string()));
    }

    #[test]
    fn test_claude_first_user_prompt_from_mmap_skips_system() {
        use crate::agents::claude::ClaudePlugin;
        let path = fixture_path("claude_session.jsonl");
        let mmap = mmap_file(&path).unwrap();
        let result = ClaudePlugin::first_user_prompt_from_mmap(&mmap);
        // Should skip the <command-name> line and return first real user prompt
        assert_eq!(result, Some("fix the auth bug".to_string()));
    }

    #[test]
    fn test_claude_first_user_prompt_from_mmap_content_array() {
        use crate::agents::claude::ClaudePlugin;
        let path = fixture_path("claude_user_array.jsonl");
        let mmap = mmap_file(&path).unwrap();
        let result = ClaudePlugin::first_user_prompt_from_mmap(&mmap);
        assert_eq!(result, Some("from array content".to_string()));
    }

    #[test]
    fn test_resolve_opts_default() {
        let opts = ResolveOpts::default();
        assert_eq!(opts.transcript_limit, 0);
        assert_eq!(opts.title_limit, 0);
        assert!(opts.query_re.is_none());
    }

    #[test]
    fn test_resolve_opts_default_with_title_limit() {
        let opts = ResolveOpts::default_with_title_limit(50);
        assert_eq!(opts.title_limit, 50);
        assert_eq!(opts.transcript_limit, 0);
        assert!(opts.query_re.is_none());
    }

    #[test]
    fn test_resolve_opts_new_with_query() {
        let opts = ResolveOpts::new("auth", 500, 30);
        assert_eq!(opts.transcript_limit, 500);
        assert_eq!(opts.title_limit, 30);
        assert!(opts.query_re.is_some());
    }

    #[test]
    fn test_resolve_opts_new_empty_query() {
        let opts = ResolveOpts::new("", 0, 0);
        assert!(opts.query_re.is_none());
    }

    #[test]
    fn last_prompt_is_resolved_beyond_the_retained_transcript_prefix() {
        use std::io::Write;
        crate::config::init(Path::new("/nonexistent/home"));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-2026-09-27T10-00-00-tail.jsonl");
        let mut out = std::fs::File::create(&path).unwrap();
        let text = "x".repeat(1 << 20);
        for _ in 0..10 {
            writeln!(out, "{}", serde_json::json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}})).unwrap();
        }
        writeln!(out, "{}", serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"latest prompt"}]}})).unwrap();
        drop(out);
        let result = resolve_fields(
            &path,
            crate::agents::find_plugin("codex").unwrap(),
            SystemTime::now(),
            dir.path(),
            &[Field::LastPrompt],
            &ResolveOpts::default(),
        );
        assert_eq!(
            result.get(&Field::LastPrompt).map(String::as_str),
            Some("latest prompt")
        );
    }

    #[test]
    fn retained_transcript_fields_keep_a_contiguous_prefix() {
        use std::io::Write;
        crate::config::init(Path::new("/nonexistent/home"));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-2026-09-27T10-00-00-prefix.jsonl");
        let mut out = std::fs::File::create(&path).unwrap();
        let user = |text: &str| serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}});
        writeln!(out, "{}", user("first")).unwrap();
        writeln!(
            out,
            "{}",
            user(&"x".repeat(crate::show::MAX_RETAINED_TRANSCRIPT_BYTES))
        )
        .unwrap();
        writeln!(out, "{}", user("after")).unwrap();
        drop(out);
        let result = resolve_fields(
            &path,
            crate::agents::find_plugin("codex").unwrap(),
            SystemTime::now(),
            dir.path(),
            &[Field::Prompts, Field::Turns],
            &ResolveOpts::default(),
        );
        assert_eq!(
            result.get(&Field::Prompts).map(String::as_str),
            Some(r#"["first"]"#)
        );
        assert_eq!(result.get(&Field::Turns).map(String::as_str), Some("3"));
    }
}
