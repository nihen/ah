use std::path::Path;
use std::time::{Instant, SystemTime};

use rayon::prelude::*;
use regex::Regex;
use regex::bytes::Regex as BytesRegex;

use crate::agents;
use crate::cli::{Field, FieldFilter, SearchMode, SortOrder};
use crate::collector;
use crate::color;
use crate::config;
use crate::resolver::{self, ResolveOpts};
use crate::search;
use crate::session::Session;

/// Parameters controlling the unified session pipeline.
pub struct PipelineParams {
    pub resolve_fields: Vec<Field>,
    pub resolve_opts: ResolveOpts,
    pub filters: Vec<FieldFilter>,
    pub since: Option<SystemTime>,
    pub until: Option<SystemTime>,
    pub query: String,
    pub search_mode: SearchMode,
    pub sort_field: Field,
    pub sort_order: SortOrder,
    pub collect_limit: usize,
    pub running: bool,
    pub require_resume_cmd: bool,
}

/// Result of the pipeline execution.
pub struct PipelineResult {
    pub sessions: Vec<Session>,
}

/// Unified session pipeline: collect → filter → resolve → sort.
///
/// All session-listing code paths (log, show -i, resume -i, find_latest_matching)
/// use this single function so that filters behave identically everywhere.
pub fn run_pipeline(params: &PipelineParams) -> Result<PipelineResult, String> {
    let debug = color::is_debug();
    let t0 = Instant::now();

    let has_query = !params.query.is_empty();
    let raw_search = params.search_mode == SearchMode::Raw;
    let bytes_pattern = if has_query && raw_search {
        Some(compile_bytes_regex(&params.query)?)
    } else {
        None
    };
    let text_pattern = if has_query && !raw_search {
        Some(compile_text_regex(&params.query)?)
    } else {
        None
    };

    // Running sessions are looked up while the files are scanned. Started
    // only once the query is known to compile: nothing below returns early,
    // so the lookup is always joined.
    let running = std::thread::Builder::new()
        .spawn(crate::agents::running_session_map)
        .ok();

    let home = agents::common::canonical_home();
    let files = collector::collect_files(params.collect_limit);

    if debug {
        eprintln!(
            "[debug] pipeline: {} files collected  ({:.1}ms)",
            files.len(),
            t0.elapsed().as_secs_f64() * 1000.0
        );
        if !params.query.is_empty() {
            eprintln!(
                "[debug] pipeline: query={:?} mode={:?}",
                params.query, params.search_mode
            );
        }
        if !params.filters.is_empty() {
            for f in &params.filters {
                eprintln!("[debug] pipeline: filter {}={:?}", f.field.name(), f.value);
            }
        }
    }

    let query_prefilter = if has_query && !raw_search {
        search::QueryPrefilter::new(&params.query)
    } else {
        None
    };
    let prompt_only = params.search_mode == SearchMode::Prompt;
    let line_check = if has_query && !raw_search && !prompt_only {
        search::LineCheck::new(&params.query)
    } else {
        None
    };

    let mut resolve_fields = params.resolve_fields.clone();
    if !resolve_fields.contains(&Field::ModifiedAt) {
        resolve_fields.push(Field::ModifiedAt);
    }
    // Sorting compares resolved values, so the sort field is resolved even
    // when the caller does not output it.
    if !resolve_fields.contains(&params.sort_field) {
        resolve_fields.push(params.sort_field);
    }
    if !resolve_fields.contains(&Field::Id) {
        resolve_fields.push(Field::Id);
    }
    if !resolve_fields.contains(&Field::ParentId) {
        resolve_fields.push(Field::ParentId);
    }
    FieldFilter::ensure_fields(&params.filters, &mut resolve_fields);
    let wants_matched = resolve_fields.contains(&Field::Matched);
    let resolve_fields_but_matched: Vec<Field> = resolve_fields
        .iter()
        .copied()
        .filter(|f| *f != Field::Matched)
        .collect();

    let cwd_filters: Vec<FieldFilter> = params
        .filters
        .iter()
        .filter(|f| f.field == Field::Cwd)
        .cloned()
        .collect();
    let late_filters: Vec<&FieldFilter> = params
        .filters
        .iter()
        .filter(|f| !matches!(f.field, Field::Cwd | Field::Agent))
        .collect();

    // Pre-compute fast literal needle for ASCII queries without regex metacharacters.
    // Uses memchr SIMD search instead of regex for massive speedup.
    let fast_needle: Option<Vec<u8>> = if has_query
        && raw_search
        && params.query.is_ascii()
        && !params.query.chars().any(|c| {
            matches!(
                c,
                '\\' | '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|'
            )
        }) {
        Some(
            params
                .query
                .as_bytes()
                .iter()
                .map(|b| b.to_ascii_lowercase())
                .collect(),
        )
    } else {
        None
    };

    // Whether a raw search may read sessions line by line (see
    // `AgentPlugin::streams_raw_lines`) and find what it finds on their
    // whole text.
    let raw_line_local =
        has_query && raw_search && search::raw_matches_lie_within_lines(&params.query);

    let sessions: Vec<(Session, SystemTime)> = files
        .par_iter()
        .filter_map(|(path, mtime)| {
            if crate::cancel::checkpoint() {
                return None;
            }
            // Time range filter
            if let Some(since) = &params.since
                && mtime < since
            {
                return None;
            }
            if let Some(until) = &params.until
                && mtime > until
            {
                return None;
            }

            let plugin = agents::find_plugin_for_path(path);
            // Path attribution alone can reject other agents, even when
            // resolving the cwd would require parsing the session.
            if params.filters.iter().any(|f| {
                f.field == Field::Agent
                    && config::find_agent_for_path(path).map_or(plugin.id(), |a| a.id.as_str())
                        != f.value
            }) {
                return None;
            }
            let prepared = plugin.prepare_session(path).ok()?;
            let plugin = prepared.as_deref().unwrap_or(plugin);

            // Mmap the search file once — shared across search, resolve_matched,
            // resolve_title, and resolve_cwd. Plugins with expensive session
            // bytes (e.g. SQLite exports) load them after the early filters,
            // and only for full-text search.
            let search_path = plugin.search_path(path);
            let is_session_file = search_path == *path;
            let cheap_bytes = plugin.cheap_session_bytes(path);
            // With early filters, sessions they reject are not mapped at all
            // unless the plugin reads the cwd from these bytes.
            let load_early =
                cheap_bytes && (cwd_filters.is_empty() || plugin.cwd_in_session_bytes());
            let mut mmap = if load_early {
                plugin.session_bytes(path)
            } else {
                None
            };

            // Resolve cwd before query search.
            // Use mmap for cwd resolution when the search file IS the session file.
            if !cwd_filters.is_empty() {
                let session_mmap = if is_session_file {
                    mmap.as_deref()
                } else {
                    None
                };
                let early_fields = resolver::resolve_fields_with_mmap(
                    path,
                    plugin,
                    *mtime,
                    &home,
                    &[Field::Cwd],
                    &params.resolve_opts,
                    session_mmap,
                );
                if !FieldFilter::matches_all(&cwd_filters, &early_fields) {
                    return None;
                }
            }

            // Sessions read line by line are not loaded whole, except for a
            // raw search whose matches may span lines.
            let streams = mmap.is_none() && is_session_file && plugin.streams_raw_lines(path);
            let stream_raw = streams && raw_line_local;
            if !load_early && (cheap_bytes || (has_query && raw_search && !stream_raw)) {
                mmap = plugin.session_bytes(path);
            }

            // Query search using pre-loaded mmap. Message search yields the
            // match context, reused as the `matched` field.
            let mut matched = None;
            if has_query {
                let matches = if raw_search {
                    match &mmap {
                        Some(m) => {
                            if let Some(needle) = &fast_needle {
                                ascii_case_insensitive_contains(m, needle)
                            } else {
                                bytes_pattern.as_ref().is_some_and(|re| re.is_match(m))
                            }
                        }
                        None if stream_raw => {
                            // The match context comes with the match, so the
                            // session is not read again for `matched`.
                            matched = bytes_pattern.as_ref().and_then(|re| {
                                resolver::streamed_raw_match(
                                    path,
                                    plugin,
                                    re,
                                    fast_needle.as_deref(),
                                )
                            });
                            matched.is_some()
                        }
                        None => false,
                    }
                } else {
                    matched = text_pattern.as_ref().and_then(|re| {
                        let data = if is_session_file {
                            mmap.as_deref()
                        } else {
                            None
                        };
                        // A session read line by line: parse only the lines
                        // the prefilter lets through, as for loaded bytes.
                        if let (true, Some(prefilter), None) =
                            (streams, &query_prefilter, mmap.as_deref())
                        {
                            let per_line = if prompt_only {
                                plugin.prompts_per_jsonl_line()
                            } else {
                                plugin.search_texts_per_jsonl_line()
                            };
                            if per_line {
                                let mut found = None;
                                plugin.for_each_raw_line(path, &mut |line| {
                                    if crate::cancel::requested() {
                                        return false;
                                    }
                                    if !prefilter.may_match(line) {
                                        return true;
                                    }
                                    found = if prompt_only {
                                        search::search_prompts(path, plugin, re, Some(line))
                                    } else if !plugin.line_may_hold_search_texts(line)
                                        || line_check.as_ref().is_some_and(|c| !c.may_match(line))
                                    {
                                        None
                                    } else {
                                        search::search_texts(path, plugin, re, Some(line))
                                    };
                                    found.is_none()
                                });
                                return found;
                            }
                        }
                        if prompt_only {
                            if let (Some(prefilter), Some(m)) = (&query_prefilter, mmap.as_deref())
                            {
                                if plugin.prompts_per_jsonl_line() && is_session_file {
                                    let lines = prefilter.candidate_lines(m)?;
                                    return search::search_prompts(
                                        path,
                                        plugin,
                                        re,
                                        Some(lines.as_ref()),
                                    );
                                }
                                if plugin.prompts_in_session_json() && !prefilter.may_match(m) {
                                    return None;
                                }
                            }
                            return search::search_prompts(path, plugin, re, data);
                        }
                        // Search texts are read from `session_bytes`, loaded
                        // here as `mmap` when cheap.
                        if let (Some(prefilter), Some(m)) = (&query_prefilter, mmap.as_deref()) {
                            if plugin.search_texts_per_jsonl_line() {
                                // Parse candidate lines one at a time and stop
                                // at the first match.
                                let mut found = None;
                                let keep = |line: &[u8]| plugin.line_may_hold_search_texts(line);
                                prefilter.for_each_candidate_line(m, keep, |line| {
                                    if line_check.as_ref().is_some_and(|c| !c.may_match(line)) {
                                        return true;
                                    }
                                    found = search::search_texts(path, plugin, re, Some(line));
                                    found.is_none()
                                });
                                return found;
                            }
                            if plugin.search_texts_in_session_json() && !prefilter.may_match(m) {
                                return None;
                            }
                        }
                        search::search_texts(path, plugin, re, mmap.as_deref())
                    });
                    matched.is_some()
                };
                if !matches {
                    return None;
                }
            }

            // Resolve fields, passing mmap for reuse by resolve_matched/title/cwd
            let session_mmap = if is_session_file {
                mmap.as_deref()
            } else {
                None
            };
            let mut fields = resolver::resolve_fields_with_mmap(
                path,
                plugin,
                *mtime,
                &home,
                if matched.is_some() {
                    &resolve_fields_but_matched
                } else {
                    &resolve_fields
                },
                &params.resolve_opts,
                session_mmap,
            );
            if let Some(matched) = matched
                && wants_matched
            {
                fields.insert(Field::Matched, matched);
            }

            // Skip if Matched was requested but is empty
            if has_query
                && resolve_fields.contains(&Field::Matched)
                && fields.get(&Field::Matched).is_none_or(|v| v.is_empty())
            {
                return None;
            }

            // Late field filters (--project etc.)
            for f in &late_filters {
                if fields.get(&f.field).map_or("", |v| v.as_str()) != f.value {
                    return None;
                }
            }

            // Resume command required check
            if params.require_resume_cmd
                && fields.get(&Field::ResumeCmd).is_none_or(|v| v.is_empty())
            {
                return None;
            }

            Some((
                Session {
                    path: path.clone(),
                    fields,
                },
                *mtime,
            ))
        })
        .collect();
    let mut sessions = dedup_by_id(sessions);

    if debug {
        eprintln!(
            "[debug] pipeline: {} sessions after filter+resolve  ({:.1}ms)",
            sessions.len(),
            t0.elapsed().as_secs_f64() * 1000.0
        );
    }

    // Running sessions reported by the agent plugins
    let pid_map = running
        .and_then(|lookup| lookup.join().ok())
        .unwrap_or_else(crate::agents::running_session_map);
    for session in &mut sessions {
        let plugin_id = agents::find_plugin_for_path(&session.path).id();
        let session_id = session.fields.get(&Field::Id).cloned().unwrap_or_default();
        if let Some(pid) = pid_map.get(&(plugin_id, session_id)) {
            if let Some(pid) = pid {
                session.fields.insert(Field::Pid, pid.to_string());
            }
            session.fields.insert(Field::Running, "true".to_string());
        } else {
            session.fields.insert(Field::Running, "false".to_string());
        }
    }
    if params.running {
        sessions.retain(|s| s.fields.get(&Field::Running).is_some_and(|v| v == "true"));
    }

    // Sort
    let numeric = params.sort_field.is_numeric();
    match params.sort_order {
        SortOrder::Desc => sessions.sort_by(|a, b| {
            crate::output::compare_field_values(
                b.fields.get(&params.sort_field),
                a.fields.get(&params.sort_field),
                numeric,
            )
        }),
        SortOrder::Asc => sessions.sort_by(|a, b| {
            crate::output::compare_field_values(
                a.fields.get(&params.sort_field),
                b.fields.get(&params.sort_field),
                numeric,
            )
        }),
    }

    if debug {
        eprintln!(
            "[debug] pipeline: {} sessions final  ({:.1}ms total)",
            sessions.len(),
            t0.elapsed().as_secs_f64() * 1000.0
        );
    }

    Ok(PipelineResult { sessions })
}

/// Preference among files that share a session id: a dedicated session file
/// over a secondary record, then the most recently modified, then the path
/// (for a stable choice). Shared by `log` and id lookups so both pick the
/// same copy (e.g. a Gemini session migrated from .json to .jsonl).
pub fn copy_preference(path: &Path, mtime: SystemTime) -> (bool, SystemTime, &Path) {
    let secondary = agents::find_plugin_for_path(path).is_secondary_record(path);
    (!secondary, mtime, path)
}

/// One file of a session, as the id dedup sees it.
pub struct SessionCopy<'a> {
    pub path: &'a Path,
    pub mtime: SystemTime,
    pub id: &'a str,
    pub parent_id: &'a str,
}

/// Cloud and local copies of a public ID are not interchangeable.
pub(crate) fn cloud_namespace(path: &Path) -> Option<&Path> {
    (crate::cloud::providers::source_for_path(path).is_some() || crate::cloud::is_cache_path(path))
        .then(|| path.parent())
        .flatten()
}

/// Which of `copies` to keep, in input order: one per agent, id and parent,
/// the copy `copy_preference` ranks highest. The parent keeps subagents of
/// different sessions that share an id distinct, and the agent keeps
/// sessions of different agents that happen to share one. Copies without an
/// id are distinct and all kept.
pub fn unique_session_copies<'a>(copies: impl Iterator<Item = SessionCopy<'a>>) -> Vec<bool> {
    let copies: Vec<SessionCopy<'a>> = copies.collect();
    let mut best: std::collections::HashMap<(&str, &str, &str, Option<&Path>), usize> =
        std::collections::HashMap::new();
    for (i, copy) in copies.iter().enumerate() {
        if copy.id.is_empty() {
            continue;
        }
        let agent = config::find_agent_for_path(copy.path).map_or("", |a| a.id.as_str());
        best.entry((agent, copy.id, copy.parent_id, cloud_namespace(copy.path)))
            .and_modify(|j| {
                let other = &copies[*j];
                if copy_preference(copy.path, copy.mtime) > copy_preference(other.path, other.mtime)
                {
                    *j = i;
                }
            })
            .or_insert(i);
    }
    let keep: std::collections::HashSet<usize> = best.into_values().collect();
    copies
        .iter()
        .enumerate()
        .map(|(i, copy)| copy.id.is_empty() || keep.contains(&i))
        .collect()
}

/// Keep one session per agent, id and parent (see `unique_session_copies`).
fn dedup_by_id(sessions: Vec<(Session, SystemTime)>) -> Vec<Session> {
    fn field(session: &Session, field: Field) -> &str {
        session.fields.get(&field).map_or("", |v| v.as_str())
    }
    let keep = unique_session_copies(sessions.iter().map(|(session, mtime)| SessionCopy {
        path: &session.path,
        mtime: *mtime,
        id: field(session, Field::Id),
        parent_id: field(session, Field::ParentId),
    }));
    sessions
        .into_iter()
        .zip(keep)
        .filter(|(_, keep)| *keep)
        .map(|((session, _), _)| session)
        .collect()
}

/// Fast case-insensitive byte search for ASCII patterns using SIMD-accelerated memchr.
fn ascii_case_insensitive_contains(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    let first_lower = needle_lower[0];
    let first_upper = first_lower.to_ascii_uppercase();
    let has_case = first_lower != first_upper;

    let mut start = 0;
    loop {
        if start + needle_lower.len() > haystack.len() {
            return false;
        }
        let found = if has_case {
            memchr::memchr2(first_lower, first_upper, &haystack[start..])
        } else {
            memchr::memchr(first_lower, &haystack[start..])
        };
        let Some(pos) = found else { return false };
        let abs = start + pos;
        if abs + needle_lower.len() > haystack.len() {
            return false;
        }
        if haystack[abs..abs + needle_lower.len()]
            .iter()
            .zip(needle_lower)
            .all(|(h, n)| h.to_ascii_lowercase() == *n)
        {
            return true;
        }
        start = abs + 1;
    }
}

fn compile_bytes_regex(query: &str) -> Result<BytesRegex, String> {
    BytesRegex::new(&format!("(?iu){}", query))
        .map_err(|e| format!("Invalid regex '{}': {}", query, e))
}

pub(crate) fn compile_text_regex(query: &str) -> Result<Regex, String> {
    Regex::new(&format!("(?i){}", query)).map_err(|e| format!("Invalid regex '{}': {}", query, e))
}
