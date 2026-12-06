//! Read-only providers using the common normalized session cache.
mod codex_app;
mod snapshot;
mod sync;

pub(crate) use codex_app::app_thread_path;
pub(crate) use snapshot::PLUGIN;

use super::{FOREGROUND_BUDGET, INTERVAL, may_contact_cloud};
use crate::config;
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::Value;
use sha2::Sha256;
use snapshot::{Snapshot, open_snapshot, read};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;
use sync::{run_helper, unix_now};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Cursor,
    OpenCode,
    Codex,
    Copilot,
    Claude,
}

pub(crate) struct Source {
    kind: Kind,
    endpoint: String,
    authorization: String,
    helper: Option<PathBuf>,
    root: PathBuf,
    cache: PathBuf,
}

#[derive(Clone, Debug, Default)]
struct Row {
    modified: Option<u64>,
    id: String,
    title: String,
    created: Option<u64>,
    revision: Option<String>,
    originator: Option<String>,
    thread_source: Option<String>,
}

fn open_code_origin(input: &str) -> Option<String> {
    let input = input.strip_suffix('/').unwrap_or(input);
    let (scheme, authority) = input.split_once("://")?;
    if authority.is_empty()
        || !authority
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-:[]".contains(&c))
    {
        return None;
    }
    // Port and host parsing are delegated to the HTTP client's URI type.
    let uri: ureq::http::Uri = input.parse().ok()?;
    let host = uri.host()?;
    if scheme != "https" && !(scheme == "http" && matches!(host, "127.0.0.1" | "[::1]")) {
        return None;
    }
    Some(input.to_owned())
}

// Public output may include cache paths. A private random key prevents a
// path from serving as an offline verifier for a low-entropy server password.
#[cfg(unix)]
fn cache_key(root: &Path) -> Option<[u8; 32]> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
    match fs::DirBuilder::new().mode(0o700).create(root) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return None,
    }
    if !super::private_dir(root) {
        return None;
    }
    let path = root.join(".namespace-key");
    let read_key = || {
        let mut f = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .ok()?;
        let m = f.metadata().ok()?;
        if !m.is_file()
            || m.len() != 32
            || m.uid() != unsafe { libc::geteuid() }
            || m.mode() & 0o077 != 0
        {
            return None;
        }
        let mut key = [0u8; 32];
        f.read_exact(&mut key).ok()?;
        Some(key)
    };
    if let Some(key) = read_key() {
        return Some(key);
    }
    if fs::symlink_metadata(&path).is_ok() {
        return None;
    }
    let mut key = [0u8; 32];
    fs::File::open("/dev/urandom")
        .ok()?
        .read_exact(&mut key)
        .ok()?;
    let mut file = tempfile::NamedTempFile::new_in(root).ok()?;
    file.write_all(&key).ok()?;
    match file.persist_noclobber(&path) {
        Ok(_) => Some(key),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => read_key(),
        Err(_) => None,
    }
}

#[cfg(not(unix))]
fn cache_key(_: &Path) -> Option<[u8; 32]> {
    None
}

static CLAUDE_IDENTITY: OnceLock<Value> = OnceLock::new();

/// Only foreground CLI dispatch may obtain the current account. Offline,
/// MCP, SSH children and fzf never start a Claude subprocess or expose a
/// previously-authenticated account's cache.
pub(crate) fn pin_claude_account(agent: Option<&str>) {
    if !may_contact_cloud() || agent.is_some_and(|a| a != "claude") {
        return;
    }
    let Some(entry) = config::cloud_entries().and_then(|entries| entries.get("claude")) else {
        return;
    };
    let Some(helper) = entry
        .helper
        .as_deref()
        .filter(|p| entry.enabled && p.is_absolute())
    else {
        return;
    };
    if !entry.repo.as_ref().is_some_and(|p| p.is_absolute()) {
        return;
    }
    let Ok(response) = run_helper(
        helper,
        serde_json::json!({"identity": true}),
        Instant::now() + std::time::Duration::from_millis(800),
    ) else {
        return;
    };
    if let Some(account) = response.get("identity").filter(|v| {
        v.as_array().is_some_and(|v| {
            v.len() == 2
                && v.iter().all(|part| {
                    part.as_str()
                        .is_some_and(|s| !s.is_empty() && s.len() <= 256)
                })
        })
    }) {
        let _ = CLAUDE_IDENTITY.set(account.clone());
    }
}

fn sources() -> &'static [Source] {
    // The CLI pins its login for one command. MCP is long-lived and may
    // outlive a login or credential change; do not expose these snapshots
    // there until all providers support per-request identity pinning.
    if super::MCP_CACHE.get().is_some() {
        return &[];
    }
    static SOURCES: OnceLock<Vec<Source>> = OnceLock::new();
    SOURCES.get_or_init(|| {
        if !cfg!(unix) {
            return Vec::new();
        }
        let home = crate::agents::common::canonical_home();
        let root = home.join(".ah-provider-cloud");
        // Never distribute the credential namespace key with a cache backup.
        let private = home.join(".ah-provider-private");
        let Some(settings) = config::cloud_entries() else {
            return Vec::new();
        };
        let mut sources = Vec::new();
        for (name, entry) in settings {
            if !entry.enabled {
                continue;
            }
            if name == "claude" {
                let Some(account) = CLAUDE_IDENTITY.get() else {
                    continue;
                };
                let (Some(helper), Some(repo)) = (&entry.helper, &entry.repo) else {
                    continue;
                };
                let Some(key) = cache_key(&private) else {
                    continue;
                };
                let mut mac =
                    Hmac::<Sha256>::new_from_slice(&key).expect("HMAC accepts 32-byte keys");
                mac.update(b"claude\0");
                mac.update(account.to_string().as_bytes());
                let namespace = crate::agents::common::hex(&mac.finalize().into_bytes());
                sources.push(Source {
                    kind: Kind::Claude,
                    endpoint: repo.to_string_lossy().into_owned(),
                    authorization: String::new(),
                    helper: Some(helper.clone()),
                    root: root.clone(),
                    cache: root.join(format!("claude-{namespace}")),
                });
                continue;
            }
            if name == "codex_conversations" {
                let Some(helper) = entry.helper.as_ref().filter(|p| p.is_absolute()) else {
                    continue;
                };
                let Ok(login) = super::source() else { continue };
                let cache = super::settle(
                    &root,
                    root.join(format!("{name}-{}", login.name)),
                    login
                        .former
                        .as_ref()
                        .map(|former| root.join(format!("{name}-{former}"))),
                    super::may_contact_cloud(),
                );
                sources.push(Source {
                    kind: Kind::Codex,
                    endpoint: String::new(),
                    authorization: String::new(),
                    helper: Some(helper.clone()),
                    root: root.clone(),
                    cache,
                });
                continue;
            }
            let (kind, default_env) = match name.as_str() {
                "copilot" => (Kind::Copilot, "GH_TOKEN"),
                "cursor" => (Kind::Cursor, "CURSOR_API_KEY"),
                "opencode" => (Kind::OpenCode, "OPENCODE_PASSWORD"),
                _ => continue,
            };
            let Some(secret) =
                std::env::var(entry.credential_env.as_deref().unwrap_or(default_env)).ok()
            else {
                continue;
            };
            if secret.is_empty() || secret.len() > 4096 || !super::safe_header(&secret) {
                continue;
            }
            let (endpoint, username, password) = match kind {
                Kind::Cursor => ("https://api.cursor.com".into(), secret.as_str(), ""),
                Kind::OpenCode => {
                    let Some(endpoint) = entry.endpoint.as_deref().and_then(open_code_origin)
                    else {
                        continue;
                    };
                    let username = entry.username.as_deref().unwrap_or("opencode");
                    if !super::safe_header(username) || username.contains(':') {
                        continue;
                    }
                    (endpoint, username, secret.as_str())
                }
                Kind::Copilot => ("https://api.github.com".into(), secret.as_str(), ""),
                Kind::Codex | Kind::Claude => unreachable!(),
            };
            if kind == Kind::Cursor && username.contains(':') {
                continue;
            }
            let value = format!("{username}:{password}");
            let Some(key) = cache_key(&private) else {
                continue;
            };
            let mut mac = Hmac::<Sha256>::new_from_slice(&key).expect("HMAC accepts 32-byte keys");
            mac.update(name.as_bytes());
            mac.update(&[0]);
            mac.update(endpoint.as_bytes());
            mac.update(&[0]);
            mac.update(value.as_bytes());
            let namespace = crate::agents::common::hex(&mac.finalize().into_bytes());
            sources.push(Source {
                kind,
                endpoint,
                authorization: if kind == Kind::Copilot {
                    format!("Bearer {secret}")
                } else {
                    format!("Basic {}", STANDARD.encode(value))
                },
                helper: None,
                root: root.clone(),
                cache: root.join(format!("{name}-{namespace}")),
            });
        }
        sources.sort_by_key(Source::name);
        sources
    })
}

pub(crate) fn active(agent: Option<&str>) -> Vec<&'static Source> {
    sources()
        .iter()
        .filter(|s| {
            agent.is_none_or(|a| a == s.agent())
                && config::active_agents().any(|a| a.id == s.agent())
        })
        .collect()
}

pub(crate) fn source_for_path(path: &Path) -> Option<&'static Source> {
    if path.extension()?.to_str()? != "json" {
        return None;
    }
    let parent = path.parent()?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let stem = path.file_stem()?.to_str()?;
    let sources = sources();
    let source = sources
        .iter()
        .find(|s| parent == s.cache && s.valid_id(stem))
        .or_else(|| {
            // Only resolve aliases when the file name is valid for a configured
            // provider. Ordinary agent history should not incur a realpath call.
            if (parent.is_absolute()
                && !parent
                    .components()
                    .any(|part| part.as_os_str() == ".ah-provider-cloud"))
                || !sources.iter().any(|s| s.valid_id(stem))
            {
                return None;
            }
            let resolved = fs::canonicalize(parent).ok()?;
            sources
                .iter()
                .find(|s| resolved == s.cache && s.valid_id(stem))
        })?;
    if !source.private_cache() || open_snapshot(path).is_none() {
        return None;
    }
    Some(source)
}

pub(crate) fn cache_patterns() -> impl Iterator<Item = String> {
    active(None)
        .into_iter()
        .filter(|s| s.private_cache())
        .map(|s| {
            format!(
                "{}/*.json",
                glob::Pattern::escape(&s.cache.to_string_lossy())
            )
        })
}

fn routed(value: &str, agent: Option<&str>) -> Option<(&'static Source, String)> {
    let candidates: Vec<_> = active(agent)
        .into_iter()
        .filter_map(|s| {
            let id = match s.kind {
                Kind::Claude => value.strip_prefix("https://claude.ai/code/")?,
                Kind::Codex => value.strip_prefix("https://chatgpt.com/local/")?,
                Kind::Cursor => value
                    .strip_prefix("https://cursor.com/agents?id=")
                    .or_else(|| value.strip_prefix("https://cursor.com/agents/"))
                    .unwrap_or(value),
                Kind::Copilot if agent == Some("copilot") => value,
                Kind::Copilot => return None,
                Kind::OpenCode => {
                    let prefix = format!(
                        "{}/server/{}/session/",
                        s.endpoint,
                        URL_SAFE_NO_PAD.encode(&s.endpoint)
                    );
                    value.strip_prefix(&prefix).unwrap_or(value)
                }
            };
            s.valid_id(id).then(|| (s, id.to_owned()))
        })
        .collect();
    if candidates.len() == 1 {
        candidates.into_iter().next()
    } else {
        None
    }
}

pub(crate) fn is_url_ref(value: &str, agent: Option<&str>) -> bool {
    value.contains("://") && routed(value, agent).is_some()
}

pub(crate) fn fetch(
    value: &str,
    offline: bool,
    agent: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    let Some((source, id)) = routed(value, agent) else {
        return Ok(None);
    };
    fetch_source(
        source,
        &id,
        offline,
        source.kind == Kind::Claude && value.contains("://"),
    )
}

pub(crate) fn hydrate(path: &Path, offline: bool) -> Result<(), String> {
    if let Some(source) = source_for_path(path)
        && let Some(id) = path.file_stem().and_then(|s| s.to_str())
    {
        fetch_source(source, id, offline, false)?;
    }
    Ok(())
}

fn fetch_source(
    source: &Source,
    id: &str,
    offline: bool,
    revalidate_claude: bool,
) -> Result<Option<PathBuf>, String> {
    let path = source.path(id);
    let read_cached = || read(&path).filter(|_| source_for_path(&path).is_some());
    let fresh = |s: &Snapshot| {
        s.fetched != 0
            && (!revalidate_claude || unix_now().saturating_sub(s.fetched) < INTERVAL.as_secs())
    };
    let cached = read_cached();
    if cached.as_ref().is_some_and(fresh) || offline || !may_contact_cloud() {
        return Ok(cached.map(|_| path));
    }
    let work = || {
        let deadline = Instant::now()
            + if source.kind == Kind::Claude {
                std::time::Duration::from_secs(24)
            } else {
                FOREGROUND_BUDGET
            };
        let Some(_lock) = super::lock_dirs(&source.root, &source.cache)? else {
            return if cached.is_some() {
                Ok(Some(path.clone()))
            } else {
                Err("cache is busy")
            };
        };
        let cached = read_cached();
        if cached.as_ref().is_some_and(fresh) {
            return Ok(Some(path.clone()));
        }
        let http = source.http();
        let hint = cached
            .as_ref()
            .filter(|_| source.kind == Kind::Codex)
            .map(|s| Row {
                id: id.to_owned(),
                title: s.title.clone(),
                created: s.created,
                modified: s.modified,
                revision: s.revision.clone(),
                originator: s.originator.clone(),
                thread_source: s.thread_source.clone(),
            });
        let resume = read(&source.checkpoint_path(id));
        match source
            .detail(&http, id, hint, resume, deadline)
            .and_then(|snapshot| source.publish(id, snapshot))
        {
            Ok(published) => Ok(Some(published)),
            Err(err) if cached.is_some() && source_for_path(&path).is_some() => {
                eprintln!(
                    "Cloud history not refreshed: {}: {}",
                    source.name(),
                    crate::output::sanitize_multiline(err)
                );
                Ok(Some(path.clone()))
            }
            Err(err) => Err(err),
        }
    };
    work().map_err(|e| format!("{}: {e}", source.name()))
}

pub(crate) fn url_for_path(path: &Path) -> Option<String> {
    let source = source_for_path(path)?;
    Some(source.url(path.file_stem()?.to_str()?))
}

pub(crate) fn coverage(path: &Path) -> String {
    read(path).map_or_else(|| "metadata".into(), |s| s.coverage)
}

/// The client that created the conversation; empty when not recorded.
pub(crate) fn originator(path: &Path) -> String {
    read(path).and_then(|s| s.originator).unwrap_or_default()
}

/// How the conversation was started; empty when not recorded.
pub(crate) fn thread_source(path: &Path) -> String {
    read(path).and_then(|s| s.thread_source).unwrap_or_default()
}

fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

fn claude_cloud_id(id: &str) -> bool {
    id.strip_prefix("session_")
        .or_else(|| id.strip_prefix("cse_"))
        .is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix.len() <= 128
                && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

pub(crate) fn looks_like_claude_ref(value: &str, home: &Path) -> bool {
    let value = crate::output::strip_quotes(value);
    if claude_cloud_id(value) || value.starts_with("https://claude.ai/code/") {
        return true;
    }
    // Resolve the raw path first, including a symlink or relative alias.
    // Fall back to an escaped TSV path only if the raw value cannot resolve.
    fs::canonicalize(value)
        .or_else(|_| fs::canonicalize(Path::new(&*crate::output::unescape_tsv(value))))
        .is_ok_and(|path| {
            path.strip_prefix(home.join(".ah-provider-cloud"))
                .ok()
                .and_then(|p| p.components().next())
                .and_then(|part| part.as_os_str().to_str())
                .is_some_and(|name| name.starts_with("claude-"))
        })
}

pub(crate) fn configured_claude_url(value: &str, agent: Option<&str>) -> bool {
    agent.is_none_or(|a| a == "claude")
        && config::active_agents().any(|a| a.id == "claude")
        && config::cloud_entries()
            .and_then(|e| e.get("claude"))
            .is_some_and(|e| e.enabled)
        && value
            .strip_prefix("https://claude.ai/code/")
            .is_some_and(claude_cloud_id)
}

pub(crate) fn explicit_resume(value: &str, agent: Option<&str>) -> Option<Vec<String>> {
    if value.contains("://")
        && let Some((source, id)) = routed(value, agent)
    {
        let url = source.url(&id);
        if !url.is_empty() {
            return Some(browser_args(url));
        }
    }
    let entries = config::cloud_entries()?;
    if agent.is_none_or(|a| a == "claude")
        && config::active_agents().any(|a| a.id == "claude")
        && entries.get("claude").is_some_and(|e| e.enabled)
    {
        let id = value.strip_prefix("https://claude.ai/code/")?;
        if claude_cloud_id(id) {
            return Some(browser_args(format!("https://claude.ai/code/{id}")));
        }
    }
    None
}

pub(crate) fn browser_args(url: String) -> Vec<String> {
    vec![
        if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        }
        .into(),
        url,
    ]
}

#[cfg(all(test, unix))]
mod tests {
    use super::codex_app::private_catalog_dir;
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::time::Duration;

    fn fixture(
        kind: Kind,
        replies: Vec<(&'static str, u16, Value)>,
        verify: impl FnOnce(Source, Instant),
    ) {
        let home = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let root = home.path().join("root");
        let source = Source {
            kind,
            endpoint,
            authorization: "Basic dGVzdDo=".to_owned(),
            helper: None,
            cache: root.join("private"),
            root,
        };
        std::thread::scope(|scope| {
            let server = scope.spawn(move || {
                for (expect, status, reply) in replies {
                    let mut stream = loop {
                        match listener.accept() {
                            Ok((stream, _)) => break stream,
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                assert!(Instant::now() < deadline, "missing request for {expect}");
                                std::thread::sleep(Duration::from_millis(5));
                            }
                            Err(e) => panic!("{e}"),
                        }
                    };
                    // On macOS the accepted stream inherits the listener's
                    // non-blocking mode, and a read before the request
                    // arrives fails with WouldBlock.
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    let mut lines = BufReader::new(&mut stream);
                    let mut line = String::new();
                    lines.read_line(&mut line).unwrap();
                    assert!(line.starts_with(&format!("GET {expect} ")), "{line}");
                    let mut auth = false;
                    loop {
                        line.clear();
                        let size = lines.read_line(&mut line).unwrap();
                        if size == 0 || line == "\r\n" {
                            break;
                        }
                        auth |= line.eq_ignore_ascii_case("Authorization: Basic dGVzdDo=\r\n");
                    }
                    assert!(auth);
                    let body = reply.to_string();
                    write!(
                        stream,
                        "HTTP/1.1 {} Result\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        status,
                        body.len(),
                        body
                    )
                    .unwrap();
                }
            });
            verify(source, deadline);
            server.join().unwrap();
        });
    }

    #[test]
    fn open_code_refresh_skips_invalid_rows_retains_messages_and_obeys_ttl() {
        let id = "ses_example";
        let row = json!({"id":id,"title":"Demo","time":{"created":1700000000000u64,"updated":1700000001000u64}});
        fixture(
            Kind::OpenCode,
            vec![
                (
                    "/api/session",
                    200,
                    json!({"data":[{"id":"not/a/session"},row]}),
                ),
                (
                    "/api/experimental/session/ses_example/export",
                    200,
                    json!({"data":{"info":row,"messages":[
                        {"type":"user","text":"question"},
                        {"type":"assistant","content":[{"type":"text","text":"response"}]}
                    ]}}),
                ),
            ],
            |source, deadline| {
                source.refresh(false, deadline).unwrap();
                let result = read(&source.path(id)).unwrap();
                assert_eq!(result.messages.len(), 2);
                assert_eq!(result.modified, Some(1700000001));
                assert!(!source.due(false));
                source.refresh(false, deadline).unwrap();
                assert!(source.url(id).ends_with("/session/ses_example"));
            },
        );
    }

    #[test]
    fn cursor_reads_all_roles_and_rejects_mismatched_id() {
        fixture(
            Kind::Cursor,
            vec![
                (
                    "/v0/agents/bc_example",
                    200,
                    json!({"id":"bc_example","name":"Heading"}),
                ),
                (
                    "/v0/agents/bc_example/conversation",
                    200,
                    json!({"id":"bc_example","messages":[
                        {"type":"user_message","text":"first"},
                        {"type":"assistant_message","text":"a"},
                        {"type":"user_message","text":"second"}
                    ]}),
                ),
                (
                    "/v0/agents/bc_example",
                    200,
                    json!({"id":"bc_example","name":"Heading"}),
                ),
                (
                    "/v0/agents/bc_example/conversation",
                    200,
                    json!({"id":"bc_wrong","messages":[]}),
                ),
            ],
            |source, deadline| {
                let http = source.http();
                let full = source
                    .detail(&http, "bc_example", None, None, deadline)
                    .ok()
                    .unwrap();
                assert_eq!(full.messages[2].text, "second");
                assert_eq!(
                    source
                        .detail(&http, "bc_example", None, None, deadline)
                        .err(),
                    Some("session ID mismatch")
                );
            },
        );
    }

    #[test]
    fn copilot_only_labels_the_prompts_and_reports_rejected_auth() {
        const ID: &str = "11111111-1111-1111-1111-111111111111";
        const ROUTE: &str = "/agents/tasks/11111111-1111-1111-1111-111111111111";
        fixture(
            Kind::Copilot,
            vec![
                (
                    ROUTE,
                    200,
                    json!({"id":ID,"sessions":[{"task_id":ID,"prompt":"work request"}]}),
                ),
                (ROUTE, 401, json!({})),
            ],
            |source, deadline| {
                let http = source.http();
                let p = source.detail(&http, ID, None, None, deadline).ok().unwrap();
                assert_eq!(p.coverage, "prompt-only");
                assert_eq!(p.messages.len(), 1);
                assert_eq!(p.messages[0].role, "user");
                assert!(source.url(ID).is_empty());
                assert_eq!(
                    source.detail(&http, ID, None, None, deadline).err(),
                    Some("login rejected")
                );
            },
        );
    }

    #[test]
    fn catalog_snapshot_directory_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = private_catalog_dir().unwrap();
        assert_eq!(
            fs::metadata(dir.path()).unwrap().permissions().mode() & 0o077,
            0
        );
    }
}
