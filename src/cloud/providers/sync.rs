//! Provider-specific HTTP / helper fetching, parsing, and cache persistence.
use super::snapshot::{Line, Snapshot, bytes, messages_coverage, read};
use super::{CLAUDE_IDENTITY, Kind, Row, Source, claude_cloud_id, is_uuid};
use crate::cloud::{INTERVAL, MAX_BODY, RETRY_INTERVAL, lock_dirs, recent_stamp, write_stamp};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::Value;
use std::fs::{self, FileTimes};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

/// Bridge pages read for one transcript per refresh. Browser runs carry
/// hundreds of non-message items, so a thread can need more; the rest is
/// read on later refreshes.
const CODEX_PAGES_PER_FETCH: usize = 32;

impl Source {
    pub(crate) fn name(&self) -> &'static str {
        match self.kind {
            Kind::Cursor => "Cursor Cloud",
            Kind::OpenCode => "OpenCode server",
            Kind::Codex => "Codex Cloud conversations",
            Kind::Copilot => "Copilot Cloud tasks",
            Kind::Claude => "Claude Code Cloud",
        }
    }
    pub(crate) fn agent(&self) -> &'static str {
        match self.kind {
            Kind::Cursor => "cursor",
            Kind::OpenCode => "opencode",
            Kind::Codex => "codex",
            Kind::Copilot => "copilot",
            Kind::Claude => "claude",
        }
    }
    pub(super) fn private_cache(&self) -> bool {
        crate::cloud::private_dir(&self.root) && crate::cloud::private_dir(&self.cache)
    }
    pub(super) fn valid_id(&self, id: &str) -> bool {
        if matches!(self.kind, Kind::Codex | Kind::Copilot) {
            return is_uuid(id);
        }
        if self.kind == Kind::Claude {
            return claude_cloud_id(id);
        }
        let prefix = match self.kind {
            Kind::Cursor if id.starts_with("bc-") => "bc-",
            Kind::Cursor => "bc_",
            Kind::OpenCode => "ses_",
            Kind::Codex | Kind::Copilot | Kind::Claude => unreachable!(),
        };
        id.strip_prefix(prefix).is_some_and(|x| {
            !x.is_empty()
                && x.len() <= 128
                && x.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
        })
    }
    pub(super) fn path(&self, id: &str) -> PathBuf {
        self.cache.join(format!("{id}.json"))
    }
    /// An unfinished transcript fetch, kept apart from the published
    /// snapshot so a complete one is not replaced by a part of it.
    pub(super) fn checkpoint_path(&self, id: &str) -> PathBuf {
        self.cache.join(format!(".{id}.partial"))
    }
    fn drop_checkpoint(&self, id: &str) {
        let _ = fs::remove_file(self.checkpoint_path(id));
    }
    /// Store a fetched transcript. A finished one is published and ends any
    /// checkpoint. An unfinished one becomes the checkpoint; it is published
    /// only while nothing more complete is, so it can be found meanwhile.
    pub(super) fn publish(&self, id: &str, snapshot: Snapshot) -> Result<PathBuf, &'static str> {
        if snapshot.cursor.is_none() {
            let published = self.store(id, snapshot)?;
            self.drop_checkpoint(id);
            return Ok(published);
        }
        let mut temp =
            tempfile::NamedTempFile::new_in(&self.cache).map_err(|_| "cannot save progress")?;
        serde_json::to_writer(&mut temp, &snapshot).map_err(|_| "cannot save progress")?;
        temp.persist(self.checkpoint_path(id))
            .map_err(|_| "cannot save progress")?;
        let path = self.path(id);
        let complete =
            read(&path).is_some_and(|s| s.coverage == "messages" && !s.messages.is_empty());
        if complete || (snapshot.messages.is_empty() && path.exists()) {
            return Ok(path);
        }
        let mut shown = snapshot;
        shown.cursor = None;
        shown.across_change = false;
        // Fetched again until done (see the checkpoint check in `refresh`).
        shown.revision = None;
        self.store(id, shown)
    }
    pub(super) fn http(&self) -> ureq::Agent {
        ureq::Agent::config_builder()
            .max_redirects(0)
            .proxy(None)
            .https_only(self.endpoint.starts_with("https://"))
            .build()
            .into()
    }
    fn get(
        &self,
        http: &ureq::Agent,
        route: &str,
        deadline: Instant,
    ) -> Result<Value, &'static str> {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or("deadline reached")?;
        let mut response = http
            .get(format!("{}{route}", self.endpoint))
            .header("Authorization", &self.authorization)
            .header("Accept", "application/json")
            .header("User-Agent", "ah-cli")
            .config()
            .timeout_global(Some(remaining))
            .build()
            .call()
            .map_err(|e| match e {
                ureq::Error::StatusCode(401 | 403) => "login rejected",
                ureq::Error::StatusCode(404) => "session not found or not accessible",
                _ => "request failed or timed out",
            })?;
        if response.status() != 200 {
            return Err("unexpected HTTP response");
        }
        let mut body = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take(MAX_BODY + 1)
            .read_to_end(&mut body)
            .map_err(|_| "could not read response")?;
        if body.len() as u64 > MAX_BODY {
            return Err("response exceeds size limit");
        }
        serde_json::from_slice(&body).map_err(|_| "unsupported response")
    }
    fn row(&self, row: &Value) -> Result<Row, &'static str> {
        let id = row["id"]
            .as_str()
            .filter(|id| self.valid_id(id))
            .ok_or("invalid session ID")?;
        let (title, created, revision) = match self.kind {
            Kind::Claude => return Err("Claude Cloud has no list route"),
            Kind::Codex => (
                row["name"].as_str(),
                row["created"].as_u64(),
                row["updated"].as_u64().map(|n| n.to_string()),
            ),
            Kind::Copilot => (
                row["name"].as_str(),
                rfc3339(row["created_at"].as_str()),
                row["updated_at"].as_str().map(str::to_owned),
            ),
            Kind::Cursor => (
                row["name"].as_str(),
                row["createdAt"]
                    .as_str()
                    .and_then(crate::datetime::parse_rfc3339)
                    .and_then(|t| u64::try_from(crate::datetime::unix_seconds(t)).ok()),
                row["updatedAt"].as_str().map(str::to_owned),
            ),
            Kind::OpenCode => (
                row["title"].as_str(),
                row["time"]["created"].as_u64().map(|ms| ms / 1000),
                row["time"]["updated"].as_u64().map(|n| n.to_string()),
            ),
        };
        let (originator, thread_source) = match self.kind {
            Kind::Codex => (label(&row["originator"]), label(&row["threadSource"])),
            _ => (None, None),
        };
        let modified = match self.kind {
            Kind::Claude => None,
            Kind::Codex => row["updated"].as_u64(),
            Kind::Copilot => rfc3339(row["updated_at"].as_str()),
            Kind::Cursor => row["updatedAt"]
                .as_str()
                .and_then(crate::datetime::parse_rfc3339)
                .and_then(|t| u64::try_from(crate::datetime::unix_seconds(t)).ok()),
            Kind::OpenCode => row["time"]["updated"].as_u64().map(|ms| ms / 1000),
        };
        Ok(Row {
            modified: modified.or(created),
            id: id.to_owned(),
            title: title.filter(|t| !t.trim().is_empty()).unwrap_or(id).into(),
            created,
            revision,
            originator,
            thread_source,
        })
    }
    pub(super) fn detail(
        &self,
        http: &ureq::Agent,
        id: &str,
        hint: Option<Row>,
        resume: Option<Snapshot>,
        deadline: Instant,
    ) -> Result<Snapshot, &'static str> {
        match self.kind {
            Kind::Claude => {
                let response = run_helper(
                    self.helper
                        .as_deref()
                        .ok_or("Claude Cloud helper not configured")?,
                    serde_json::json!({
                        "id": id, "repo": self.endpoint, "account": CLAUDE_IDENTITY.get()
                    }),
                    deadline,
                )?;
                if response["id"].as_str() != Some(id) {
                    return Err("session ID mismatch");
                }
                let lines: Vec<Line> = serde_json::from_value(response["messages"].clone())
                    .map_err(|_| "invalid Claude Cloud export")?;
                let title = lines
                    .iter()
                    .find(|l| l.role == "user")
                    .and_then(|l| l.text.lines().next())
                    .filter(|l| !l.is_empty())
                    .ok_or("no user messages in Claude Cloud export")?
                    .chars()
                    .take(180)
                    .collect();
                let mut data = snapshot(
                    Row {
                        id: id.into(),
                        title,
                        ..Default::default()
                    },
                    lines,
                );
                data.coverage = "teleport-export".into();
                Ok(data)
            }
            Kind::Codex => {
                let mut row = hint.unwrap_or_else(|| Row {
                    id: id.into(),
                    title: id.into(),
                    ..Default::default()
                });
                // Continue an incomplete transcript where the last refresh
                // stopped. A thread still being written to keeps changing, so
                // the fetch goes on across changes; a transcript put together
                // across a change is checked once more from the start.
                let start_revision = row.revision.clone();
                let mut across_change = false;
                let (mut lines, mut cursor, mut first_created, mut last_updated) = match resume {
                    Some(saved) if saved.cursor.is_some() => {
                        across_change = saved.across_change || saved.revision != start_revision;
                        (saved.messages, saved.cursor, saved.created, saved.modified)
                    }
                    _ => (Vec::new(), None, None, None),
                };
                let resumed = cursor.is_some();
                // A resumed fetch that hits a broken page cannot go on from
                // its saved position: start over next time.
                let fail = |e: &'static str| {
                    if resumed {
                        self.drop_checkpoint(id);
                    }
                    e
                };
                let mut length: usize = lines.iter().map(|l| l.text.len()).sum();
                let mut seen: std::collections::HashSet<String> = cursor.iter().cloned().collect();
                let mut pages = 0;
                let complete = loop {
                    if pages == CODEX_PAGES_PER_FETCH {
                        break false;
                    }
                    let page = match self.run_bridge(Some(id), cursor.as_deref(), deadline) {
                        Ok(page) => page,
                        // Out of time: keep what was read for the next refresh.
                        Err(_) if pages > 0 => break false,
                        // Out of time before the first page: try again later.
                        Err(e @ ("deadline reached" | "helper timed out")) => return Err(e),
                        // The saved position no longer works (an expired
                        // cursor, a deleted thread): start over next time.
                        Err(e) => return Err(fail(e)),
                    };
                    pages += 1;
                    if page["id"].as_str() != Some(id) {
                        return Err(fail("session ID mismatch"));
                    }
                    if let Some(t) = page["created"].as_u64() {
                        first_created = Some(first_created.map_or(t, |old| old.min(t)));
                    }
                    if let Some(t) = page["updated"].as_u64() {
                        last_updated = Some(last_updated.map_or(t, |old| old.max(t)));
                    }
                    let messages = page["messages"]
                        .as_array()
                        .ok_or_else(|| fail("unsupported transcript"))?;
                    for msg in messages {
                        length += msg["text"]
                            .as_str()
                            .ok_or_else(|| fail("invalid transcript item"))?
                            .len();
                        if length > MAX_BODY as usize {
                            return Err(fail("transcript exceeds size limit"));
                        }
                        lines.push(
                            serde_json::from_value(msg.clone())
                                .map_err(|_| fail("invalid transcript item"))?,
                        );
                    }
                    let Some(next) = page["nextCursor"].as_str() else {
                        break true;
                    };
                    // The saved cursor counts as seen: a page pointing back
                    // to it loops.
                    if !seen.insert(next.to_owned()) {
                        return Err(fail("repeated pagination cursor"));
                    }
                    cursor = Some(next.to_owned());
                };
                row.created = row.created.or(first_created);
                row.modified = row.modified.or(last_updated).or(row.created);
                // An untitled thread keeps its empty title (or id): the title
                // shown is chosen when listing (see `resolve_title`).
                if complete {
                    if across_change {
                        // Not the revision of any single moment: fetch again.
                        row.revision = None;
                    }
                    return Ok(snapshot(row, lines));
                }
                // The checkpoint keeps the revision the fetch started from.
                row.revision = start_revision;
                let mut data = snapshot(row, lines);
                data.coverage = "messages-partial".into();
                data.cursor = cursor;
                data.across_change = across_change;
                Ok(data)
            }
            Kind::Copilot => {
                let detail = self.get(http, &format!("/agents/tasks/{id}"), deadline)?;
                let row = self.row(&detail)?;
                if row.id != id {
                    return Err("session ID mismatch");
                }
                let sessions = detail["sessions"]
                    .as_array()
                    .ok_or("unsupported task sessions")?;
                let mut messages = Vec::with_capacity(sessions.len());
                for s in sessions {
                    if s["task_id"].as_str() != Some(id) {
                        return Err("task ID mismatch");
                    }
                    if let Some(prompt) = s["prompt"].as_str().filter(|p| !p.is_empty()) {
                        messages.push(Line {
                            role: "user".into(),
                            text: prompt.into(),
                        });
                    }
                }
                let mut snapshot = snapshot(row, messages);
                if !snapshot.messages.is_empty() {
                    snapshot.coverage = "prompt-only".into();
                }
                Ok(snapshot)
            }
            Kind::Cursor => {
                let row = match hint {
                    Some(row) => row,
                    None => self.row(&self.get(http, &format!("/v0/agents/{id}"), deadline)?)?,
                };
                let detail = self.get(http, &format!("/v0/agents/{id}/conversation"), deadline)?;
                if detail["id"].as_str() != Some(id) || row.id != id {
                    return Err("session ID mismatch");
                }
                Ok(snapshot(row, cursor_messages(&detail)?))
            }
            Kind::OpenCode => {
                let raw = self.get(
                    http,
                    &format!("/api/experimental/session/{id}/export"),
                    deadline,
                )?;
                let data = &raw["data"];
                let row = self.row(&data["info"])?;
                if row.id != id {
                    return Err("session ID mismatch");
                }
                Ok(snapshot(row, opencode_messages(data)?))
            }
        }
    }
    pub(crate) fn due(&self, force: bool) -> bool {
        self.kind != Kind::Claude
            && (force
                || !self.private_cache()
                || !(recent_stamp(&self.cache.join(".last-success"), INTERVAL)
                    || recent_stamp(&self.cache.join(".last-attempt"), RETRY_INTERVAL)))
    }
    pub(crate) fn refresh(&self, force: bool, deadline: Instant) -> Result<(), &'static str> {
        let Some(_lock) = lock_dirs(&self.root, &self.cache)? else {
            return if force { Err("cache is busy") } else { Ok(()) };
        };
        if !force
            && (recent_stamp(&self.cache.join(".last-success"), INTERVAL)
                || recent_stamp(&self.cache.join(".last-attempt"), RETRY_INTERVAL))
        {
            return Ok(());
        }
        write_stamp(&self.cache, ".last-attempt")?;
        let http = self.http();
        let mut cursor = String::new();
        let mut previous = self.saved_cursor();
        let mut seen_cursors = std::collections::HashSet::new();
        let mut seen = std::collections::HashSet::new();
        let mut limited = false;
        let mut error = None;
        let mut invalid_rows = false;
        let mut revalidation_used = false;
        // Always scan the current head. If a previous scan reached older
        // pages, resume that backfill after processing the head.
        let pages = 4;
        for page_no in 0..pages {
            let (page, key) = match self.kind {
                Kind::Claude => return Err("Claude Cloud has no list route; use the exact URL"),
                Kind::Cursor => {
                    let query = if cursor.is_empty() {
                        String::new()
                    } else {
                        format!("&cursor={}", encode_query(&cursor))
                    };
                    (
                        self.get(&http, &format!("/v0/agents?limit=20{query}"), deadline),
                        "agents",
                    )
                }
                Kind::OpenCode => (self.get(&http, "/api/session", deadline), "data"),
                Kind::Copilot => (
                    self.get(&http, "/agents/tasks?per_page=20", deadline),
                    "tasks",
                ),
                Kind::Codex => (
                    self.run_bridge(
                        None,
                        (!cursor.is_empty()).then_some(cursor.as_str()),
                        deadline,
                    ),
                    "data",
                ),
            };
            let page = match page {
                Ok(page) => page,
                Err(e) => {
                    // The old cursor may have expired. Restart backfill at the
                    // head on a later request instead of retrying it forever.
                    if !cursor.is_empty() && Instant::now() < deadline {
                        self.save_cursor(None)?;
                    }
                    return Err(e);
                }
            };
            let rows = page[key].as_array().ok_or("unsupported session list")?;
            let limit = if self.kind == Kind::OpenCode {
                1000
            } else {
                20
            };
            limited |= rows.len() > limit;
            let mut changed = Vec::new();
            let mut unchanged_oldest: Option<(u64, Row)> = None;
            for entry in rows.iter().take(limit) {
                let Ok(mut row) = self.row(entry) else {
                    invalid_rows = true;
                    continue;
                };
                if !seen.insert(row.id.clone()) {
                    continue;
                }
                let cached = read(&self.path(&row.id));
                // The title/ID may be useful even when the budget is too
                // small for an older or larger transcript.
                if cached.is_none() {
                    let mut meta = snapshot(row.clone(), Vec::new());
                    meta.fetched = 0;
                    self.store(&row.id, meta)?;
                }
                // Only the list says where a conversation came from, and a
                // helper built before that was read does not say. Keep what
                // is recorded when the list is silent, so that fetching the
                // transcript again does not erase it; and record what the
                // list says on a snapshot saved earlier, without fetching.
                if let Some(current) = &cached {
                    if row.originator.is_none() {
                        row.originator.clone_from(&current.originator);
                    }
                    if row.thread_source.is_none() {
                        row.thread_source.clone_from(&current.thread_source);
                    }
                }
                let cached = match cached {
                    Some(mut current)
                        if row.originator != current.originator
                            || row.thread_source != current.thread_source =>
                    {
                        current.originator.clone_from(&row.originator);
                        current.thread_source.clone_from(&row.thread_source);
                        self.store(&row.id, current)?;
                        read(&self.path(&row.id))
                    }
                    cached => cached,
                };
                // Revalidate periodically even if upstream time has not
                // changed; --refresh bypasses the refresh TTL, not this
                // per-record debounce.
                let unfinished = self.checkpoint_path(&row.id).exists()
                    || cached
                        .as_ref()
                        .is_some_and(|c| c.coverage == "messages-partial");
                match cached {
                    Some(current)
                        if current.fetched != 0
                            && !unfinished
                            && (row.revision.is_none() || current.revision == row.revision) =>
                    {
                        if !revalidation_used
                            && unix_now().saturating_sub(current.fetched) >= 900
                            && unchanged_oldest
                                .as_ref()
                                .is_none_or(|(t, _)| current.fetched < *t)
                        {
                            unchanged_oldest = Some((current.fetched, row));
                        }
                    }
                    _ => changed.push(row),
                }
            }
            if let Some((_, row)) = unchanged_oldest {
                changed.push(row);
                revalidation_used = true;
            }
            // Threads still being fetched in parts go last, so a long one
            // does not hold back new conversations.
            // So does the recheck of a complete one fetched across a change.
            changed.sort_by_key(|row| {
                self.checkpoint_path(&row.id).exists()
                    || read(&self.path(&row.id)).is_some_and(|s| {
                        s.coverage == "messages" && s.revision.is_none() && !s.messages.is_empty()
                    })
            });
            for row in changed {
                if Instant::now() >= deadline {
                    limited = true;
                    break;
                }
                let id = row.id.clone();
                let retry = format!(".{id}.retry");
                let cooldown = std::time::Duration::from_secs(180);
                if !force && recent_stamp(&self.cache.join(&retry), cooldown) {
                    continue;
                }
                let resume = read(&self.checkpoint_path(&id));
                if let Err(e) = self
                    .detail(&http, &id, Some(row), resume, deadline)
                    .and_then(|s| self.publish(&id, s).map(drop))
                {
                    error.get_or_insert(e);
                    write_stamp(&self.cache, &retry)?;
                }
            }
            let next = page["nextCursor"].as_str().filter(|s| !s.is_empty());
            if matches!(self.kind, Kind::OpenCode | Kind::Copilot) {
                limited |= self.kind == Kind::Copilot && rows.len() == 20;
                break;
            }
            let next = if page_no == 0 && next.is_some() {
                previous.take().or_else(|| next.map(str::to_owned))
            } else {
                next.map(str::to_owned)
            };
            if let Some(ref token) = next
                && (token.len() > 1024
                    || token.chars().any(char::is_control)
                    || !seen_cursors.insert(token.clone()))
            {
                self.save_cursor(None)?;
                return Err("invalid or repeated pagination cursor");
            }
            self.save_cursor(next.as_deref())?;
            let Some(next) = next else {
                break;
            };
            cursor = next;
            if page_no + 1 == pages {
                limited = true;
            }
        }
        // An isolated transcript error does not undo a valid discovery
        // pass, or make every automatic invocation retry the same record.
        write_stamp(&self.cache, ".last-success")?;
        if force {
            if let Some(error) = error {
                return Err(error);
            }
            if limited || invalid_rows {
                return Err("refresh reached a page limit or skipped unsupported records");
            }
        }
        Ok(())
    }
    fn saved_cursor(&self) -> Option<String> {
        let cursor = String::from_utf8(bytes(&self.cache.join(".next-page"))?).ok()?;
        (!cursor.is_empty() && cursor.len() <= 1024 && !cursor.chars().any(char::is_control))
            .then_some(cursor)
    }

    fn save_cursor(&self, cursor: Option<&str>) -> Result<(), &'static str> {
        let mut temp =
            tempfile::NamedTempFile::new_in(&self.cache).map_err(|_| "cannot save pagination")?;
        temp.write_all(cursor.unwrap_or_default().as_bytes())
            .map_err(|_| "cannot save pagination")?;
        temp.persist(self.cache.join(".next-page"))
            .map_err(|_| "cannot publish pagination")?;
        Ok(())
    }

    fn run_bridge(
        &self,
        id: Option<&str>,
        cursor: Option<&str>,
        deadline: Instant,
    ) -> Result<Value, &'static str> {
        let login = crate::cloud::source()?;
        let helper = self
            .helper
            .as_ref()
            .ok_or("Codex Cloud helper not configured")?;
        run_helper(
            helper,
            serde_json::json!({
                "owner": login.owner, "account": login.account, "id": id, "cursor": cursor
            }),
            deadline,
        )
    }

    pub(super) fn store(&self, id: &str, mut snapshot: Snapshot) -> Result<PathBuf, &'static str> {
        let path = self.path(id);
        if self.kind == Kind::Claude && snapshot.modified.is_none() {
            // The terminal export has no trustworthy upstream timestamp.
            // Keep the last observed change time if revalidation finds the same text.
            snapshot.modified = Some(
                read(&path)
                    .filter(|saved| saved.messages == snapshot.messages)
                    .and_then(|saved| saved.modified)
                    .unwrap_or(snapshot.fetched),
            );
        }
        if snapshot.messages.is_empty() && read(&path).is_some_and(|s| !s.messages.is_empty()) {
            return Err("empty response; previous history preserved");
        }
        let mut temp =
            tempfile::NamedTempFile::new_in(&self.cache).map_err(|_| "cannot create snapshot")?;
        if serde_json::to_writer(&mut temp, &snapshot).is_err()
            || temp.flush().is_err()
            || temp
                .as_file()
                .metadata()
                .map_or(true, |m| m.len() > MAX_BODY)
        {
            return Err("could not write snapshot");
        }
        temp.as_file()
            .set_times(
                FileTimes::new().set_modified(
                    snapshot
                        .modified
                        .and_then(|n| crate::cloud::epoch(n as f64))
                        .unwrap_or(SystemTime::UNIX_EPOCH),
                ),
            )
            .map_err(|_| "could not set snapshot timestamp")?;
        temp.persist(&path)
            .map_err(|_| "could not publish snapshot")?;
        Ok(path)
    }
    pub(super) fn url(&self, id: &str) -> String {
        match self.kind {
            Kind::Claude => format!("https://claude.ai/code/{id}"),
            Kind::Cursor if id.starts_with("bc-") => format!("https://cursor.com/agents/{id}"),
            Kind::Cursor => format!("https://cursor.com/agents?id={id}"),
            Kind::OpenCode => format!(
                "{}/server/{}/session/{id}",
                self.endpoint,
                URL_SAFE_NO_PAD.encode(&self.endpoint)
            ),
            Kind::Copilot => String::new(),
            Kind::Codex => format!("https://chatgpt.com/local/{id}"),
        }
    }
}

#[cfg(unix)]
pub(super) fn run_helper(
    helper: &Path,
    request: Value,
    deadline: Instant,
) -> Result<Value, &'static str> {
    use std::os::{fd::AsRawFd, unix::process::CommandExt};
    use std::process::{Command, Stdio};
    if Instant::now() >= deadline {
        return Err("deadline reached");
    }
    let request = serde_json::to_vec(&request).map_err(|_| "invalid Cloud request")?;
    if request.len() > 2048 {
        return Err("oversized Cloud request");
    }
    let mut child = Command::new(helper)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "could not start Cloud helper")?;
    let result = (|| {
        child
            .stdin
            .take()
            .ok_or("helper input unavailable")?
            .write_all(&request)
            .map_err(|_| "could not write helper request")?;
        let mut stdout = child.stdout.take().ok_or("helper output unavailable")?;
        let fd = stdout.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err("could not set helper deadline");
        }
        let mut data = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            if Instant::now() >= deadline {
                return Err("helper timed out");
            }
            match stdout.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if data.len() + n > MAX_BODY as usize {
                        return Err("helper output too large");
                    }
                    data.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(_) => return Err("helper output unavailable"),
            }
        }
        loop {
            match child.try_wait().map_err(|_| "could not wait for helper")? {
                Some(status) if status.success() => break,
                Some(_) => return Err("helper failed; check login, setup and helper version"),
                None if Instant::now() >= deadline => return Err("helper timed out"),
                None => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }
        serde_json::from_slice(&data).map_err(|_| "unsupported helper response")
    })();
    if result.is_err() {
        // Allow the teleport helper to stop its own terminal and remove
        // its temporary worktree before escalating.
        let _ = unsafe { libc::kill(-(child.id() as i32), libc::SIGTERM) };
        let limit = Instant::now() + std::time::Duration::from_millis(800);
        while Instant::now() < limit && child.try_wait().is_ok_and(|s| s.is_none()) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if child.try_wait().is_ok_and(|s| s.is_none()) {
            let _ = unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            let _ = child.wait();
        }
    }
    result
}

#[cfg(not(unix))]
pub(super) fn run_helper(_: &Path, _: Value, _: Instant) -> Result<Value, &'static str> {
    Err("Cloud helper requires Unix")
}

pub(super) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn encode_query(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(char::from(b));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn rfc3339(v: Option<&str>) -> Option<u64> {
    crate::datetime::parse_rfc3339(v?)
        .and_then(|t| u64::try_from(crate::datetime::unix_seconds(t)).ok())
}

fn snapshot(row: Row, messages: Vec<Line>) -> Snapshot {
    let coverage = if messages.is_empty() {
        "metadata".into()
    } else {
        messages_coverage()
    };
    Snapshot {
        coverage,
        fetched: unix_now(),
        modified: row.modified,
        title: row.title,
        created: row.created,
        revision: row.revision,
        messages,
        cursor: None,
        across_change: false,
        originator: row.originator,
        thread_source: row.thread_source,
    }
}

/// A short machine name the service gave (`codex_work_web`, `user`); anything
/// else is dropped rather than shown.
fn label(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|s| {
            (1..=64).contains(&s.len())
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-.:".contains(&c))
        })
        .map(str::to_owned)
}

fn cursor_messages(detail: &Value) -> Result<Vec<Line>, &'static str> {
    detail["messages"]
        .as_array()
        .ok_or("unsupported transcript")?
        .iter()
        .map(|msg| {
            let role = match msg["type"].as_str() {
                Some("user_message") => "user",
                Some("assistant_message") => "assistant",
                _ => return Err("unsupported transcript role"),
            };
            let text = msg["text"].as_str().ok_or("unsupported transcript text")?;
            Ok(Line {
                role: role.into(),
                text: text.into(),
            })
        })
        .collect()
}

fn opencode_messages(detail: &Value) -> Result<Vec<Line>, &'static str> {
    let mut lines = Vec::new();
    for msg in detail["messages"]
        .as_array()
        .ok_or("unsupported transcript")?
    {
        let (role, text) = match msg["type"].as_str() {
            Some("user") => ("user", msg["text"].as_str().unwrap_or_default().to_owned()),
            Some("assistant") => (
                "assistant",
                msg["content"]
                    .as_array()
                    .ok_or("unsupported assistant message")?
                    .iter()
                    .filter(|p| p["type"] == "text")
                    .filter_map(|p| p["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => continue,
        };
        if !text.is_empty() {
            lines.push(Line {
                role: role.into(),
                text,
            });
        }
    }
    Ok(lines)
}
