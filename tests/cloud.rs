#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const ID: &str = "task_e_00000000000000000000000000000042";

fn pipe_ref(cmd: &mut Command, value: &str) -> std::process::Output {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{value}").unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn cached_cloud_sessions_use_normal_log_search_and_show_but_cannot_resume() {
    let home = tempfile::tempdir().unwrap();
    let codex = home.path().join(".codex");
    std::fs::create_dir(&codex).unwrap();
    let auth = |owner: &str| {
        std::fs::write(
            codex.join("auth.json"),
            json!({"auth_mode":"chatgpt","tokens":{
                "access_token":"fixture-only", "account_id":"workspace","login_owner_id":owner
            }})
            .to_string(),
        )
        .unwrap();
        std::fs::set_permissions(
            codex.join("auth.json"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    };
    auth("owner");
    let key = Sha256::digest(b"owner\0workspace");
    let root = home.path().join(".ah-codex-cloud");
    let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
    let cache = root.join(hex);
    for dir in [&root, &cache] {
        std::fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
    }
    let entry = cache.join(format!("{ID}.jsonl"));
    let snapshot = [
        json!({"type":"session_meta","payload":{"id":ID,"cloud_title":"Example","cloud_created_at":2.0}}),
        json!({"type":"response_item","payload":{"type":"message","role":"user",
            "ah_cloud_text":true,"content":[{"type":"input_text","text":"# Cloud example prompt"}]}}),
        json!({"type":"response_item","payload":{"type":"message","role":"assistant",
            "ah_cloud_text":true,"content":[{"type":"output_text","text":"Cloud response"}]}}),
    ].map(|row| row.to_string()).join("\n");
    std::fs::write(&entry, snapshot).unwrap();
    symlink(
        &entry,
        cache.join("task_e_00000000000000000000000000000043.jsonl"),
    )
    .unwrap();

    let enable_cloud = |enabled| {
        std::fs::write(
            home.path().join(".ahrc"),
            format!("[cloud.codex]\nenabled = {enabled}\n"),
        )
        .unwrap();
    };
    let call = |args: &[&str], enabled: bool| {
        enable_cloud(enabled);
        Command::new(env!("CARGO_BIN_EXE_ah"))
            .env("HOME", home.path())
            .env("CODEX_HOME", &codex)
            .env_remove("AH_NO_CLOUD_SYNC")
            .current_dir(home.path())
            .args(args)
            .output()
            .unwrap()
    };
    let out = call(
        &[
            "-a",
            "-q",
            "Cloud example",
            "log",
            "--offline",
            "--json",
            "-o",
            "agent,id,origin,coverage,url,project,resume_cmd",
        ],
        true,
    );
    assert!(out.status.success(), "{:?}", out.stderr);
    let info: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(info["agent"], "codex");
    assert_eq!(info["id"], ID);
    assert_eq!(info["origin"], "cloud");
    assert_eq!(info["coverage"], "latest-turn");
    assert_eq!(info["url"], format!("https://chatgpt.com/codex/tasks/{ID}"));
    assert_eq!(info["project"], "");
    assert_eq!(info["resume_cmd"], "");

    let url = format!("https://chatgpt.com/codex/tasks/{ID}");
    let out = call(&["show", "--offline", "--json", &url], true);
    assert!(out.status.success(), "{:?}", out.stderr);
    let show = String::from_utf8(out.stdout).unwrap();
    assert!(show.contains("# Cloud example prompt") && show.contains("Cloud response"));
    for dash in [false, true] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ah"));
        cmd.env("HOME", home.path())
            .env("CODEX_HOME", &codex)
            .current_dir(home.path())
            .args(["show", "--offline", "--json"]);
        if dash {
            cmd.arg("-");
        }
        let out = pipe_ref(&mut cmd, &url);
        assert!(out.status.success(), "{:?}", out.stderr);
        assert_eq!(out.stdout, show.as_bytes());
    }
    let relative = entry.strip_prefix(home.path()).unwrap().to_str().unwrap();
    let out = call(&["show", "--offline", "--json", relative], true);
    assert!(out.status.success());
    assert_eq!(out.stdout, show.as_bytes());
    let basename = Command::new(env!("CARGO_BIN_EXE_ah"))
        .env("HOME", home.path())
        .env("CODEX_HOME", &codex)
        .current_dir(&cache)
        .args([
            "show",
            "--offline",
            "--json",
            entry.file_name().unwrap().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(basename.status.success());
    assert_eq!(basename.stdout, show.as_bytes());
    assert!(!call(&["resume", "--print", ID], true).status.success());
    assert!(!call(&["show", "--offline", ID], false).status.success());
    let outside_alias = home.path().join("legacy-cache-alias.jsonl");
    symlink(&entry, &outside_alias).unwrap();
    auth("another-owner");
    for path in [&entry, &outside_alias] {
        let denied = call(&["show", "--raw", path.to_str().unwrap()], true);
        assert!(!denied.status.success(), "{:?}", denied);
        assert!(denied.stdout.is_empty());
    }
    auth("owner");

    enable_cloud(true);
    let mut mcp = Command::new(env!("CARGO_BIN_EXE_ah"))
        .env("HOME", home.path())
        .env("CODEX_HOME", &codex)
        .env_remove("AH_NO_CLOUD_SYNC")
        .args(["mcp", "-a", "--agent", "codex"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = mcp.stdin.take().unwrap();
    let mut output = BufReader::new(mcp.stdout.take().unwrap());
    let mut call_mcp = |id| {
        let req = json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":"log","arguments":{"fields":["id"]}}});
        writeln!(input, "{req}").unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["id"], id);
        assert!(parsed.get("error").is_none(), "{line}");
        line
    };
    assert!(call_mcp(1).contains(ID));
    auth("another-owner");
    assert!(!call_mcp(2).contains(ID));
    drop(input);
    assert!(mcp.wait().unwrap().success());

    assert!(!call(&["show", "--offline", ID], true).status.success());
}

#[test]
fn offline_log_does_not_attempt_cloud_authentication() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".ahrc");
    let run = |offline| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ah"));
        cmd.env("HOME", home.path())
            .env("CODEX_HOME", home.path().join("no-login"))
            .env_remove("AH_NO_CLOUD_SYNC")
            .args(["log", "-a", "--json"]);
        if offline {
            cmd.arg("--offline");
        }
        String::from_utf8(cmd.output().unwrap().stderr).unwrap()
    };
    assert!(!run(false).contains("cannot read Codex file login"));
    std::fs::write(&config, "[cloud.codex]\nenabled = false\n").unwrap();
    assert!(!run(false).contains("cannot read Codex file login"));
    std::fs::write(&config, "[cloud.codex]\nenabled = true\n").unwrap();
    assert!(run(false).contains("cannot read Codex file login"));
    assert!(!run(true).contains("cannot read Codex file login"));
}

#[test]
fn cloud_conversations_scope_cache_and_distinguish_local_id_collisions() {
    const THREAD: &str = "11111111-1111-1111-1111-111111111111";
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let codex = home.join(".codex");
    std::fs::create_dir(&codex).unwrap();
    let auth = |account: &str| {
        let path = codex.join("auth.json");
        std::fs::write(
            &path,
            json!({"auth_mode":"chatgpt","tokens":{
                "access_token":"fixture-only", "account_id":account,"login_owner_id":"owner"
            }})
            .to_string(),
        )
        .unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    };
    auth("first");
    let helper = home.join("bridge");
    let trace = home.join("trace");
    std::fs::write(&helper, format!(r#"#!/bin/sh
req=$(cat)
printf '%s\n' "$req" >> '{}'
case "$req" in
  *'"account":"first"'*'"id":null'*)
    printf '%s' '{{"data":[{{"id":"{THREAD}","name":"Example Cloud","created":1700000000,"updated":1700000001}}],"nextCursor":null}}'
    ;;
  *'"account":"first"'*'"id":"{THREAD}"'*)
    printf '%s' '{{"id":"{THREAD}","messages":[{{"role":"user","text":"first question"}},{{"role":"assistant","text":"first answer"}},{{"role":"user","text":"follow-up marker"}},{{"role":"assistant","text":"second answer"}}],"nextCursor":null}}'
    ;;
  *) exit 1;;
esac
"#, trace.display())).unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        home.join(".ahrc"),
        format!(
            "[cloud.codex_conversations]\nenabled = true\nhelper = {:?}\n",
            helper
        ),
    )
    .unwrap();
    let call = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ah"))
            .env("HOME", home)
            .env("CODEX_HOME", &codex)
            .env_remove("AH_NO_CLOUD_SYNC")
            .current_dir(home)
            .args(args)
            .output()
            .unwrap()
    };
    let url = format!("https://chatgpt.com/local/{THREAD}");
    assert!(!call(&["show", "--offline", &url]).status.success());
    assert!(!trace.exists());
    let shown = call(&["show", "--json", &url]);
    assert!(shown.status.success(), "{:?}", shown.stderr);
    assert!(String::from_utf8_lossy(&shown.stdout).contains("second answer"));
    let calls = std::fs::read_to_string(&trace).unwrap();
    assert_eq!(calls.lines().count(), 1);
    assert!(!calls.contains("fixture-only"));
    let logged = call(&[
        "-a",
        "-q",
        "follow-up marker",
        "log",
        "--offline",
        "--json",
        "-o",
        "agent,id,origin,coverage",
    ]);
    assert!(logged.status.success(), "{:?}", logged.stderr);
    let log: Value = serde_json::from_slice(&logged.stdout).unwrap();
    assert_eq!(log["id"], THREAD);
    assert_eq!(log["agent"], "codex");
    assert_eq!(log["origin"], "cloud");
    assert_eq!(log["coverage"], "messages");
    assert_eq!(std::fs::read_to_string(&trace).unwrap(), calls);
    let mut mcp = Command::new(env!("CARGO_BIN_EXE_ah"))
        .env("HOME", home)
        .env("CODEX_HOME", &codex)
        .current_dir(home)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = mcp.stdin.take().unwrap();
    let mut output = BufReader::new(mcp.stdout.take().unwrap());
    for id in [1, 2] {
        let req = json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":"log","arguments":{"fields":["id"]}}});
        writeln!(input, "{req}").unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        assert!(
            !line.contains(THREAD),
            "new provider cache must not be exposed via MCP"
        );
        auth("second");
    }
    drop(input);
    assert!(mcp.wait().unwrap().success());
    auth("first");
    let info = call(&["-a", "log", "--offline", "--json", "-o", "path"]);
    let row: Value = serde_json::from_slice(&info.stdout).unwrap();
    let cloud_path = std::path::Path::new(row["path"].as_str().unwrap());
    let canonical_home = home.canonicalize().unwrap();
    let relative = cloud_path
        .strip_prefix(&canonical_home)
        .unwrap()
        .to_str()
        .unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ah"));
    cmd.env("HOME", home)
        .env("CODEX_HOME", &codex)
        .current_dir(home)
        .args(["show", "--json", "-"]);
    let piped = pipe_ref(&mut cmd, &url);
    assert!(piped.status.success(), "{:?}", piped.stderr);
    assert_eq!(shown.stdout, piped.stdout);
    let unknown = pipe_ref(
        &mut cmd,
        "https://chatgpt.com/local/22222222-2222-2222-2222-222222222222",
    );
    assert!(!unknown.status.success());
    assert_eq!(std::fs::read_to_string(&trace).unwrap(), calls);
    let showed_relative = call(&["show", "--offline", "--json", relative]);
    assert!(showed_relative.status.success());
    assert!(String::from_utf8_lossy(&showed_relative.stdout).contains("second answer"));

    let refreshed = call(&["-a", "log", "--refresh", "--json", "-o", "id,origin"]);
    assert!(refreshed.status.success(), "{:?}", refreshed.stderr);
    assert!(String::from_utf8_lossy(&refreshed.stdout).contains(THREAD));

    let local = codex.join("sessions/2026/11/22");
    std::fs::create_dir_all(&local).unwrap();
    std::fs::write(
        local.join(format!("rollout-2026-11-22T12-00-00-{THREAD}.jsonl")),
        [
            json!({"type":"session_meta","payload":{"id":THREAD,"cwd":"/local"}}),
            json!({"type":"response_item","payload":{"role":"user","type":"message","content":[{"type":"input_text","text":"local marker"}]}}),
        ].map(|row| row.to_string()).join("\n")
    ).unwrap();
    let listed = call(&["-a", "log", "--offline", "--json", "-o", "id,origin"]);
    assert_eq!(
        String::from_utf8_lossy(&listed.stdout)
            .matches(THREAD)
            .count(),
        2
    );
    let ambiguous = call(&["show", "--offline", THREAD]);
    assert!(!ambiguous.status.success());
    assert!(String::from_utf8_lossy(&ambiguous.stderr).contains("Ambiguous"));
    let printed = call(&["resume", "--print", &url]);
    assert!(printed.status.success(), "{:?}", printed.stderr);
    assert!(String::from_utf8_lossy(&printed.stdout).contains(&url));

    auth("second");
    assert!(!call(&["show", "--offline", &url]).status.success());
    let listed = call(&["-a", "log", "--offline", "--json", "-o", "id,origin"]);
    assert_eq!(
        String::from_utf8_lossy(&listed.stdout)
            .matches(THREAD)
            .count(),
        1
    );
}

/// An unsigned ID token with the ChatGPT user id claim, as Codex saves it.
fn id_token(user: &str) -> String {
    use base64::Engine;
    let part = |v: Value| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string().as_bytes())
    };
    format!(
        "{}.{}.sig",
        part(json!({"alg":"none"})),
        part(json!({"https://api.openai.com/auth":{"chatgpt_user_id":user}}))
    )
}

/// A home with a Codex Cloud login (account `first`, user `user-1`) and the bridge
/// `script`, enabled for `codex_conversations`. Returns the Codex home.
fn codex_cloud_home(home: &std::path::Path, script: &str) -> std::path::PathBuf {
    let codex = home.join(".codex");
    std::fs::create_dir_all(codex.join("sqlite")).unwrap();
    let auth = codex.join("auth.json");
    std::fs::write(
        &auth,
        json!({"auth_mode":"chatgpt","tokens":{
            "access_token":"fixture-only", "account_id":"first","login_owner_id":"owner",
            "id_token": id_token("user-1")
        }})
        .to_string(),
    )
    .unwrap();
    std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o600)).unwrap();
    let helper = home.join("bridge");
    std::fs::write(&helper, script).unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        home.join(".ahrc"),
        format!("[cloud.codex_conversations]\nenabled = true\nhelper = {helper:?}\n"),
    )
    .unwrap();
    codex
}

fn ah_in(home: &std::path::Path, codex: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_ah"))
        .env("HOME", home)
        .env("CODEX_HOME", codex)
        .env_remove("AH_NO_CLOUD_SYNC")
        .current_dir(home)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn codex_conversations_record_where_they_came_from() {
    const USER: &str = "44444444-4444-4444-4444-444444444444";
    const CHILD: &str = "55555555-5555-5555-5555-555555555555";
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    // Until `labelled` exists the bridge answers like one built before the
    // list carried `originator` and `threadSource`.
    let labelled = home.join("labelled");
    // While `moved` exists that older bridge reports a later update of USER.
    let moved = home.join("moved");
    let trace = home.join("trace");
    let script = format!(
        r#"#!/bin/sh
req=$(cat)
case "$req" in
  *'"id":null'*)
    if [ -e '{labelled}' ]; then
      printf '%s' '{{"data":[{{"id":"{USER}","name":"Asked","created":1700000000,"updated":1700000001,"originator":"codex_work_web","threadSource":"user"}},{{"id":"{CHILD}","name":"Delegated","created":1700000002,"updated":1700000003,"originator":"codex_work_cca","threadSource":"not a label"}}],"nextCursor":null}}'
    elif [ -e '{moved}' ]; then
      printf '%s' '{{"data":[{{"id":"{USER}","name":"Asked","created":1700000000,"updated":1700000009}},{{"id":"{CHILD}","name":"Delegated","created":1700000002,"updated":1700000003}}],"nextCursor":null}}'
    else
      printf '%s' '{{"data":[{{"id":"{USER}","name":"Asked","created":1700000000,"updated":1700000001}},{{"id":"{CHILD}","name":"Delegated","created":1700000002,"updated":1700000003}}],"nextCursor":null}}'
    fi
    ;;
  *)
    printf 'x\n' >> '{trace}'
    id=$(printf '%s' "$req" | sed 's/.*"id":"\([0-9a-f-]*\)".*/\1/')
    printf '{{"id":"%s","messages":[{{"role":"user","text":"question"}},{{"role":"assistant","text":"answer"}}],"nextCursor":null}}' "$id"
    ;;
esac
"#,
        labelled = labelled.display(),
        moved = moved.display(),
        trace = trace.display(),
    );
    let codex = codex_cloud_home(home, &script);
    let log = || {
        let out = ah_in(
            home,
            &codex,
            &[
                "-a",
                "log",
                "--refresh",
                "--ltsv",
                "-o",
                "id,agent,origin,coverage,originator,thread_source",
            ],
        );
        assert!(out.status.success(), "{:?}", out.stderr);
        let text = String::from_utf8(out.stdout).unwrap();
        let row = |id: &str| {
            text.lines()
                .find(|line| line.contains(id))
                .unwrap_or_else(|| panic!("{id} missing in {text}"))
                .to_owned()
        };
        (row(USER), row(CHILD))
    };
    let tail = "agent:codex\torigin:cloud\tcoverage:messages";
    // A bridge that does not report them leaves both fields empty.
    let (user, child) = log();
    assert_eq!(
        user,
        format!("id:{USER}\t{tail}\toriginator:\tthread_source:")
    );
    assert_eq!(
        child,
        format!("id:{CHILD}\t{tail}\toriginator:\tthread_source:")
    );
    let fetched = std::fs::read_to_string(&trace).unwrap();
    assert_eq!(fetched.lines().count(), 2);
    // Once the list reports them they are added to the saved snapshots
    // without fetching the unchanged transcripts again; a value that is not
    // a plain name is not shown.
    std::fs::write(&labelled, "").unwrap();
    let (user, child) = log();
    assert_eq!(
        user,
        format!("id:{USER}\t{tail}\toriginator:codex_work_web\tthread_source:user")
    );
    assert_eq!(
        child,
        format!("id:{CHILD}\t{tail}\toriginator:codex_work_cca\tthread_source:")
    );
    assert_eq!(std::fs::read_to_string(&trace).unwrap(), fetched);
    // An older bridge afterwards does not erase what was recorded.
    std::fs::remove_file(&labelled).unwrap();
    let (user, _) = log();
    assert_eq!(
        user,
        format!("id:{USER}\t{tail}\toriginator:codex_work_web\tthread_source:user")
    );
    assert_eq!(std::fs::read_to_string(&trace).unwrap(), fetched);
    // Nor does it when the conversation has moved on and its transcript is
    // fetched again.
    std::fs::write(&moved, "").unwrap();
    let (user, _) = log();
    assert_eq!(
        user,
        format!("id:{USER}\t{tail}\toriginator:codex_work_web\tthread_source:user")
    );
    assert_eq!(
        std::fs::read_to_string(&trace).unwrap().lines().count(),
        fetched.lines().count() + 1
    );
}

#[test]
fn signing_in_again_keeps_the_cloud_history_of_the_same_user() {
    const THREAD: &str = "66666666-6666-6666-6666-666666666666";
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let script = format!(
        r#"#!/bin/sh
req=$(cat)
case "$req" in
  *'"id":null'*)
    printf '%s' '{{"data":[{{"id":"{THREAD}","name":"Kept","created":1700000000,"updated":1700000001}}],"nextCursor":null}}'
    ;;
  *)
    printf '%s' '{{"id":"{THREAD}","messages":[{{"role":"user","text":"question"}},{{"role":"assistant","text":"answer"}}],"nextCursor":null}}'
    ;;
esac
"#
    );
    let codex = codex_cloud_home(home, &script);
    let sign_in = |owner: &str, user: Option<&str>| {
        let mut tokens = json!({
            "access_token":"fixture-only", "account_id":"first", "login_owner_id":owner
        });
        if let Some(user) = user {
            tokens["id_token"] = id_token(user).into();
        }
        let auth = codex.join("auth.json");
        std::fs::write(
            &auth,
            json!({"auth_mode":"chatgpt","tokens":tokens}).to_string(),
        )
        .unwrap();
        std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o600)).unwrap();
    };
    let name = |input: &[u8]| -> String {
        Sha256::digest(input)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let (of_user, of_login) = (name(b"user\0first\0user-1"), name(b"owner\0first"));
    let tasks = home.join(".ah-codex-cloud");
    let conversations = |name: &str| {
        home.join(".ah-provider-cloud")
            .join(format!("codex_conversations-{name}"))
    };

    let refreshed = ah_in(home, &codex, &["-a", "log", "--refresh", "-o", "id"]);
    assert!(refreshed.status.success(), "{:?}", refreshed.stderr);
    assert!(String::from_utf8_lossy(&refreshed.stdout).contains(THREAD));
    assert!(conversations(&of_user).is_dir());

    // What a version that named the cache after the login left behind, for
    // conversations and for tasks. Tasks are only read from here on: asking
    // for them would reach the real service.
    std::fs::rename(conversations(&of_user), conversations(&of_login)).unwrap();
    for dir in [&tasks, &tasks.join(&of_login)] {
        std::fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
    }
    std::fs::write(
        tasks.join(&of_login).join(format!("{ID}.jsonl")),
        json!({"type":"session_meta","payload":{"id":ID,"cloud_title":"Task","cloud_created_at":2.0}})
            .to_string(),
    )
    .unwrap();
    let config = home.join(".ahrc");
    let mut enabled = std::fs::read_to_string(&config).unwrap();
    enabled.push_str("[cloud.codex]\nenabled = true\n");
    std::fs::write(&config, enabled).unwrap();
    let listed = || {
        // Finding no session at all is reported as a failure.
        let out = ah_in(home, &codex, &["-a", "log", "--offline", "-o", "id"]);
        let text = String::from_utf8(out.stdout).unwrap();
        (text.contains(THREAD), text.contains(ID))
    };

    // A run that must not update the cache reads it where it is.
    let read_only = Command::new(env!("CARGO_BIN_EXE_ah"))
        .env("HOME", home)
        .env("CODEX_HOME", &codex)
        .env("AH_NO_CLOUD_SYNC", "1")
        .current_dir(home)
        .args(["-a", "log", "-o", "id"])
        .output()
        .unwrap();
    let text = String::from_utf8(read_only.stdout).unwrap();
    assert!(text.contains(THREAD) && text.contains(ID), "{text}");
    assert!(conversations(&of_login).is_dir() && !conversations(&of_user).exists());
    assert!(tasks.join(&of_login).is_dir() && !tasks.join(&of_user).exists());

    assert_eq!(listed(), (true, true));
    assert!(conversations(&of_user).is_dir() && !conversations(&of_login).exists());
    assert!(tasks.join(&of_user).is_dir() && !tasks.join(&of_login).exists());

    sign_in("another-login", Some("user-1"));
    assert_eq!(listed(), (true, true));

    sign_in("another-login", Some("user-2"));
    assert_eq!(listed(), (false, false));
    // A login that does not say who signed in has a cache of its own.
    sign_in("another-login", None);
    assert_eq!(listed(), (false, false));

    sign_in("owner", Some("user-1"));
    assert_eq!(listed(), (true, true));
}

#[test]
fn long_untitled_codex_threads_are_fetched_over_refreshes() {
    const THREAD: &str = "33333333-3333-3333-3333-333333333333";
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    // An untitled thread whose transcript spans 40 pages (a browser run is
    // mostly non-message items): one message on the first page and one on
    // the last; cursors are page numbers. Files switch the bridge's
    // behavior: `expired` rejects every saved cursor, `updated` moves the
    // thread's update time.
    let expired = home.join("expired");
    let updated = home.join("updated");
    let script = format!(
        r#"#!/bin/sh
req=$(cat)
case "$req" in
  *'"id":null'*)
    when=1700000100; [ -e '{updated}' ] && when=1700000200
    printf '{{"data":[{{"id":"{THREAD}","name":"","created":1700000000,"updated":%s}}],"nextCursor":null}}' $when
    ;;
  *'"cursor":null'*)
    printf '%s' '{{"id":"{THREAD}","messages":[{{"role":"user","text":"\nbrowse the admin page"}}],"nextCursor":"1"}}'
    ;;
  *)
    [ -e '{expired}' ] && exit 1
    n=$(printf '%s' "$req" | sed 's/.*"cursor":"\([0-9]*\)".*/\1/')
    if [ "$n" = 39 ]; then
      printf '%s' '{{"id":"{THREAD}","messages":[{{"role":"assistant","text":"final browsing report"}}],"nextCursor":null}}'
    else
      printf '{{"id":"{THREAD}","messages":[],"nextCursor":"%s"}}' $((n + 1))
    fi
    ;;
esac
"#,
        updated = updated.display(),
        expired = expired.display(),
    );
    let codex = codex_cloud_home(home, &script);
    let log = || {
        let out = ah_in(
            home,
            &codex,
            &[
                "-a",
                "log",
                "--refresh",
                "--json",
                "-o",
                "id,coverage,title,transcript,path",
            ],
        );
        let row: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(row["id"], THREAD);
        row
    };
    let checkpoint = |row: &Value| {
        let path = std::path::Path::new(row["path"].as_str().unwrap());
        path.with_file_name(format!(".{THREAD}.partial"))
    };
    // The first refresh reads 32 pages and publishes what it has; the title
    // is the first prompt, not empty.
    let first = log();
    assert_eq!(first["coverage"], "messages-partial");
    assert_eq!(
        first["title"],
        "[cloud:messages-partial] browse the admin page"
    );
    assert!(
        !first["transcript"]
            .as_str()
            .unwrap()
            .contains("final browsing report")
    );
    assert!(checkpoint(&first).exists());
    // A saved position that stops working is dropped, not retried forever.
    std::fs::write(&expired, "").unwrap();
    let failed = log();
    assert_eq!(failed["coverage"], "messages-partial");
    assert!(!checkpoint(&failed).exists());
    std::fs::remove_file(&expired).unwrap();
    // Then the fetch starts over and finishes over the next refreshes.
    assert_eq!(log()["coverage"], "messages-partial");
    let done = log();
    assert_eq!(done["coverage"], "messages");
    let transcript = done["transcript"].as_str().unwrap();
    assert!(transcript.contains("browse the admin page"), "{transcript}");
    assert!(transcript.contains("final browsing report"), "{transcript}");
    assert!(!checkpoint(&done).exists());
    // When the thread changes, the refetch keeps its progress aside: the
    // complete transcript stays shown until the new one is complete.
    std::fs::write(&updated, "").unwrap();
    let refetching = log();
    assert_eq!(refetching["coverage"], "messages");
    assert!(
        refetching["transcript"]
            .as_str()
            .unwrap()
            .contains("final browsing report")
    );
    assert!(checkpoint(&refetching).exists());
    assert_eq!(log()["coverage"], "messages");
    assert!(!checkpoint(&refetching).exists());
}

#[test]
fn codex_app_ids_and_titles_find_cloud_threads() {
    const THREAD: &str = "44444444-4444-4444-4444-444444444444";
    const APP_ID: &str = "55555555-5555-5555-5555-555555555555";
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let script = format!(
        r#"#!/bin/sh
req=$(cat)
case "$req" in
  *'"id":null'*)
    printf '%s' '{{"data":[{{"id":"{THREAD}","name":"","created":1700000000,"updated":1700000100}}],"nextCursor":null}}'
    ;;
  *)
    printf '%s' '{{"id":"{THREAD}","messages":[{{"role":"user","text":"open the DAO settings"}},{{"role":"assistant","text":"settings need a wallet sign-in"}}],"nextCursor":null}}'
    ;;
esac
"#
    );
    let codex = codex_cloud_home(home, &script);
    // The desktop app lists the thread under its own id, with a title, a
    // fraction of a second after the Cloud service's creation time. It
    // also lists another account's thread and a local one at that time.
    let db = codex.join("sqlite/codex.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(&format!(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE local_thread_catalog (host_id TEXT, thread_id TEXT, display_title TEXT,
           source_created_at REAL, source_kind TEXT, missing_candidate INTEGER);
         INSERT INTO local_thread_catalog VALUES
           ('chatgpt:first:user-1', '{APP_ID}', 'Tally settings survey', 1700000000.6, 'chatgpt', 0),
           ('chatgpt:other:user-2', '77777777-7777-7777-7777-777777777777', 'Other account', 1700000000.4, 'chatgpt', 0),
           ('local', '66666666-6666-6666-6666-666666666666', 'Local', 1700000000.2, 'cli', 0);"
    ))
    .unwrap();
    // Keep the rows in the write-ahead log, as the running app does.
    std::mem::forget(conn);
    let sidecars = || {
        let mut names: Vec<String> = std::fs::read_dir(codex.join("sqlite"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    let before = sidecars();
    let out = ah_in(
        home,
        &codex,
        &["-a", "log", "--refresh", "--json", "-o", "id,title"],
    );
    let row: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(row["id"], THREAD);
    assert_eq!(row["title"], "[cloud:messages] Tally settings survey");
    // The id the app shows opens the same conversation.
    let shown = ah_in(home, &codex, &["show", "--offline", "--json", APP_ID]);
    assert!(
        shown.status.success(),
        "{}",
        String::from_utf8_lossy(&shown.stderr)
    );
    assert!(String::from_utf8_lossy(&shown.stdout).contains("settings need a wallet sign-in"));
    // Other ids still fail, including another account's thread.
    for other in [
        "66666666-6666-6666-6666-666666666666",
        "77777777-7777-7777-7777-777777777777",
    ] {
        assert!(
            !ah_in(home, &codex, &["show", "--offline", "--json", other])
                .status
                .success()
        );
    }
    // The app's database is read from a copy: nothing is added beside it.
    assert_eq!(sidecars(), before);
}

/// A bridge for one untitled thread of 40 pages whose messages are on the
/// last page only; each listing moves its update time when `moving`.
fn browser_thread_bridge(thread: &str, home: &std::path::Path, moving: bool) -> String {
    let counter = home.join("listings");
    let when = if moving {
        format!(
            "n=$(cat '{0}' 2>/dev/null || echo 0); n=$((n + 1)); echo $n > '{0}'; when=$((1700000100 + n))",
            counter.display()
        )
    } else {
        "when=1700000100".to_owned()
    };
    format!(
        r#"#!/bin/sh
req=$(cat)
case "$req" in
  *'"id":null'*)
    {when}
    printf '{{"data":[{{"id":"{thread}","name":"","created":1700000000,"updated":%s}}],"nextCursor":null}}' $when
    ;;
  *'"cursor":null'*)
    printf '%s' '{{"id":"{thread}","messages":[],"nextCursor":"1"}}'
    ;;
  *)
    n=$(printf '%s' "$req" | sed 's/.*"cursor":"\([0-9]*\)".*/\1/')
    if [ "$n" = 39 ]; then
      printf '%s' '{{"id":"{thread}","messages":[{{"role":"user","text":"inspect the page"}},{{"role":"assistant","text":"page inspected"}}],"nextCursor":null}}'
    else
      printf '{{"id":"{thread}","messages":[],"nextCursor":"%s"}}' $((n + 1))
    fi
    ;;
esac
"#
    )
}

#[test]
fn a_thread_without_messages_in_its_first_pages_opens_by_url() {
    const THREAD: &str = "88888888-8888-8888-8888-888888888888";
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let codex = codex_cloud_home(home, &browser_thread_bridge(THREAD, home, false));
    let url = format!("https://chatgpt.com/local/{THREAD}");
    // Nothing to show yet, but the snapshot exists and the fetch goes on.
    let first = ah_in(home, &codex, &["show", "--json", &url]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let out = ah_in(
        home,
        &codex,
        &[
            "-a",
            "log",
            "--refresh",
            "--json",
            "-o",
            "coverage,transcript",
        ],
    );
    let row: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(row["coverage"], "messages");
    assert!(
        row["transcript"]
            .as_str()
            .unwrap()
            .contains("page inspected")
    );
}

#[test]
fn a_long_thread_still_being_written_is_fetched() {
    const THREAD: &str = "99999999-9999-9999-9999-999999999999";
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let codex = codex_cloud_home(home, &browser_thread_bridge(THREAD, home, true));
    let refresh = || {
        let out = ah_in(
            home,
            &codex,
            &[
                "-a",
                "log",
                "--refresh",
                "--json",
                "-o",
                "coverage,transcript",
            ],
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    assert_ne!(refresh()["coverage"], "messages");
    // The update time moves on every listing, yet the fetch continues.
    let done = refresh();
    assert_eq!(done["coverage"], "messages");
    assert!(
        done["transcript"]
            .as_str()
            .unwrap()
            .contains("page inspected")
    );
}

#[test]
fn codex_app_catalog_rows_of_other_users_are_not_used() {
    const THREAD: &str = "aaaaaaaa-0000-0000-0000-000000000000";
    const APP_ID: &str = "bbbbbbbb-0000-0000-0000-000000000000";
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let script = format!(
        r#"#!/bin/sh
req=$(cat)
case "$req" in
  *'"id":null'*)
    printf '%s' '{{"data":[{{"id":"{THREAD}","name":"","created":1700000000,"updated":1700000100}}],"nextCursor":null}}'
    ;;
  *)
    printf '%s' '{{"id":"{THREAD}","messages":[{{"role":"user","text":"first prompt"}}],"nextCursor":null}}'
    ;;
esac
"#
    );
    let codex = codex_cloud_home(home, &script);
    // Only another user of the account (e.g. an earlier login) has a thread
    // at that time.
    let conn = rusqlite::Connection::open(codex.join("sqlite/codex.db")).unwrap();
    conn.execute_batch(&format!(
        "CREATE TABLE local_thread_catalog (host_id TEXT, thread_id TEXT, display_title TEXT,
           source_created_at REAL, source_kind TEXT, missing_candidate INTEGER);
         INSERT INTO local_thread_catalog VALUES
           ('chatgpt:first:user-2', '{APP_ID}', 'Someone else', 1700000000.6, 'chatgpt', 0);"
    ))
    .unwrap();
    drop(conn);
    let out = ah_in(
        home,
        &codex,
        &["-a", "log", "--refresh", "--json", "-o", "title"],
    );
    let row: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(row["title"], "[cloud:messages] first prompt");
    assert!(
        !ah_in(home, &codex, &["show", "--offline", "--json", APP_ID])
            .status
            .success()
    );
}

#[test]
fn a_thread_changed_during_a_long_fetch_is_checked_again() {
    const THREAD: &str = "dddddddd-0000-0000-0000-000000000000";
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    // 80 pages; the thread changes once, after the first refresh.
    let changed = home.join("changed");
    let script = format!(
        r#"#!/bin/sh
req=$(cat)
case "$req" in
  *'"id":null'*)
    when=1700000100; [ -e '{changed}' ] && when=1700000200
    printf '{{"data":[{{"id":"{THREAD}","name":"","created":1700000000,"updated":%s}}],"nextCursor":null}}' $when
    ;;
  *'"cursor":null'*)
    printf '%s' '{{"id":"{THREAD}","messages":[{{"role":"user","text":"start"}}],"nextCursor":"1"}}'
    ;;
  *)
    n=$(printf '%s' "$req" | sed 's/.*"cursor":"\([0-9]*\)".*/\1/')
    if [ "$n" = 79 ]; then
      printf '%s' '{{"id":"{THREAD}","messages":[{{"role":"assistant","text":"end"}}],"nextCursor":null}}'
    else
      printf '{{"id":"{THREAD}","messages":[],"nextCursor":"%s"}}' $((n + 1))
    fi
    ;;
esac
"#,
        changed = changed.display()
    );
    let codex = codex_cloud_home(home, &script);
    let refresh = || {
        let out = ah_in(
            home,
            &codex,
            &["-a", "log", "--refresh", "--json", "-o", "coverage,path"],
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let partial = |row: &Value| {
        std::path::Path::new(row["path"].as_str().unwrap())
            .with_file_name(format!(".{THREAD}.partial"))
            .exists()
    };
    assert_eq!(refresh()["coverage"], "messages-partial");
    std::fs::write(&changed, "").unwrap();
    assert_eq!(refresh()["coverage"], "messages-partial");
    // Finished, but read across the change: the next refresh starts over.
    let done = refresh();
    assert_eq!(done["coverage"], "messages");
    assert!(!partial(&done));
    let again = refresh();
    assert_eq!(again["coverage"], "messages");
    assert!(
        partial(&again),
        "a transcript read across a change is fetched again"
    );
}

#[test]
fn claude_cloud_resume_prints_only_the_selected_session_link() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join(".ahrc"), "[cloud.claude]\nenabled = true\n").unwrap();
    let url = "https://claude.ai/code/session_01example";
    let out = Command::new(env!("CARGO_BIN_EXE_ah"))
        .env("HOME", tmp.path())
        .args(["resume", "--print", url])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", out.stderr);
    assert!(String::from_utf8_lossy(&out.stdout).contains(url));
}

#[test]
fn claude_explicit_cloud_export_is_scoped_and_never_teleports_from_log() {
    const ID: &str = "session_testClaudeCloud012";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let helper = home.join("helper");
    let requests = home.join("requests");
    std::fs::write(&helper, format!(r#"#!/bin/sh
req=$(cat)
printf '%s\n' "$req" >> '{}'
case "$req" in
  *'"identity":true'*)
    printf '{{"identity":["%s","fixture-org"]}}' "$MOCK_CLAUDE_ACCOUNT"
    ;;
  *'"account":["first","fixture-org"]'*'"id":"{ID}"'*)
    if test -f fail-export; then exit 1; fi
    extra=
    if test -f new-turn; then extra=',{{"role":"assistant","text":"a new turn"}}'; fi
    printf '%s%s%s' '{{"id":"{ID}","messages":[{{"role":"user","text":"first Claude question"}},{{"role":"assistant","text":"first response"}},{{"role":"user","text":"Claude follow-up fixture"}}' "$extra" ']}}'
    ;;
  *) exit 1;;
esac
"#, requests.display())).unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        home.join(".ahrc"),
        format!("[cloud]\nunknown = 1\n[cloud.claude]\nenabled = true\nhelper = {helper:?}\nrepo = {home:?}\n"),
    )
    .unwrap();
    let call = |account: &str, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ah"))
            .env("HOME", home)
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("MOCK_CLAUDE_ACCOUNT", account)
            .env_remove("AH_NO_CLOUD_SYNC")
            .args(["-a", "--agent", "claude"])
            .args(args)
            .current_dir(home)
            .output()
            .unwrap()
    };
    let url = format!("https://claude.ai/code/{ID}");
    assert!(!call("first", &["show", "--offline", &url]).status.success());
    assert!(!requests.exists());
    let empty = call("first", &["log", "--json"]);
    assert!(empty.stdout.is_empty(), "{:?}", empty);
    assert!(!String::from_utf8_lossy(&empty.stderr).contains("ignoring invalid"));
    assert_eq!(
        std::fs::read_to_string(&requests).unwrap().lines().count(),
        1
    );
    let shown = call("first", &["show", "--json", &url]);
    assert!(shown.status.success(), "{:?}", shown.stderr);
    assert!(String::from_utf8_lossy(&shown.stdout).contains("Claude follow-up fixture"));
    let args = [
        "-q",
        "follow-up fixture",
        "log",
        "--json",
        "-o",
        "id,origin,coverage",
    ];
    let found = call("first", &args);
    assert_eq!(
        serde_json::from_slice::<Value>(&found.stdout).unwrap(),
        json!({"id":ID,"origin":"cloud","coverage":"teleport-export"}),
    );
    let detail_search = call("first", &["search", "follow-up fixture", "--json"]);
    assert!(detail_search.status.success(), "{:?}", detail_search.stderr);
    assert!(String::from_utf8_lossy(&detail_search.stdout).contains(ID));
    let hits = |text, flags: &[&str]| {
        let mut args = vec!["search", text, "--json"];
        args.extend_from_slice(flags);
        let out = call("first", &args);
        assert!(out.status.success(), "{:?}", out.stderr);
        out.stdout
    };
    let prompt = hits("follow-up fixture", &["-p"]);
    let found: Value = serde_json::from_slice(&prompt).unwrap();
    assert_eq!(found["kind"], "user");
    let reply = hits("first response", &["--kind", "user,assistant"]);
    let found: Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!(found["kind"], "assistant");
    assert!(hits("first response", &["-p"]).is_empty());

    assert!(
        call("second", &["search", "follow-up fixture", "--json"])
            .stdout
            .is_empty()
    );
    assert!(call("second", &args).stdout.is_empty());
    let trace = std::fs::read_to_string(&requests).unwrap();
    assert_eq!(trace.lines().filter(|line| line.contains(ID)).count(), 1);
    let resume = call("first", &["resume", "--print", ID]);
    assert!(resume.status.success(), "{:?}", resume.stderr);
    assert!(String::from_utf8_lossy(&resume.stdout).contains(&url));

    let out = call("first", &["log", "--json", "-o", "path"]);
    let row: Value = serde_json::from_slice(&out.stdout).unwrap();
    let snapshot = std::path::Path::new(row["path"].as_str().unwrap());
    let cached_path = format!("path:{}", snapshot.display());
    let path_resume = call("first", &["resume", "--print", &cached_path]);
    assert!(path_resume.status.success(), "{:?}", path_resume.stderr);
    assert_eq!(resume.stdout, path_resume.stdout);
    let alias = home.join("outside-cache-alias.json");
    symlink(snapshot, &alias).unwrap();
    let canonical_home = home.canonicalize().unwrap();
    let relative = snapshot.strip_prefix(&canonical_home).unwrap();
    for path in [snapshot, &alias, relative] {
        for format in [
            vec!["--raw"],
            vec![],
            vec!["--json"],
            vec!["-o", "transcript"],
        ] {
            let mut args = vec!["show"];
            args.extend_from_slice(&format);
            args.push(path.to_str().unwrap());
            let other = call("second", &args);
            assert!(!other.status.success(), "{:?}", other);
            assert!(other.stdout.is_empty());
            args.insert(1, "--offline");
            let offline = call("first", &args);
            assert!(!offline.status.success(), "{:?}", offline);
            assert!(offline.stdout.is_empty());
        }
    }
    let stdin = |reference, dash| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ah"));
        cmd.env("HOME", home)
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("MOCK_CLAUDE_ACCOUNT", "first")
            .env_remove("AH_NO_CLOUD_SYNC")
            .current_dir(home)
            .args(["show", "--json"]);
        if dash {
            cmd.arg("-");
        }
        pipe_ref(&mut cmd, reference)
    };
    for reference in [&url[..], alias.to_str().unwrap()] {
        for dash in [false, true] {
            let piped = stdin(reference, dash);
            assert!(piped.status.success(), "{:?}", piped.stderr);
            assert_eq!(shown.stdout, piped.stdout);
        }
    }
    let missing = stdin("https://claude.ai/code/session_unknown", true);
    assert!(!missing.status.success());
    let trace = std::fs::read_to_string(&requests).unwrap();
    assert_eq!(
        trace
            .lines()
            .filter(|line| line.contains("\"id\":"))
            .count(),
        1
    );

    let read_snapshot =
        || serde_json::from_slice::<Value>(&std::fs::read(snapshot).unwrap()).unwrap();
    let modified = read_snapshot()["modified"].as_u64().unwrap();
    let recent = call("first", &["log", "--since", "1h", "--json", "-o", "id"]);
    assert_eq!(
        serde_json::from_slice::<Value>(&recent.stdout).unwrap()["id"],
        ID
    );
    let recent_hits = call(
        "first",
        &["search", "follow-up fixture", "--since", "1h", "--json"],
    );
    assert!(String::from_utf8_lossy(&recent_hits.stdout).contains(ID));

    let expire = || {
        let mut data: Value = serde_json::from_slice(&std::fs::read(snapshot).unwrap()).unwrap();
        data["fetched"] = json!(1);
        std::fs::write(snapshot, data.to_string()).unwrap();
    };
    let old_change = modified - 120;
    let mut data = read_snapshot();
    data["modified"] = json!(old_change);
    data["fetched"] = json!(1);
    std::fs::write(snapshot, data.to_string()).unwrap();
    let same = call("first", &["show", "--json", &url]);
    assert_eq!(shown.stdout, same.stdout);
    assert_eq!(read_snapshot()["modified"], old_change);

    std::fs::write(home.join("new-turn"), "").unwrap();
    let fresh = call("first", &["show", "--json", &url]);
    assert_eq!(shown.stdout, fresh.stdout);
    expire();
    let refreshed = call("first", &["show", "--json", &url]);
    assert!(refreshed.status.success(), "{:?}", refreshed.stderr);
    assert!(String::from_utf8_lossy(&refreshed.stdout).contains("a new turn"));
    assert!(read_snapshot()["modified"].as_u64().unwrap() > old_change);
    assert!(!hits("a new turn", &["--kind", "assistant"]).is_empty());
    std::fs::write(home.join("fail-export"), "").unwrap();
    expire();
    let fallback = call("first", &["show", "--json", &url]);
    assert!(fallback.status.success(), "{:?}", fallback.stderr);
    assert_eq!(refreshed.stdout, fallback.stdout);
    assert!(String::from_utf8_lossy(&fallback.stderr).contains("not refreshed"));
}

#[test]
fn an_ordinary_log_does_not_wait_for_a_slow_cloud_service() {
    const THREAD: &str = "66666666-6666-6666-6666-666666666666";
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let script = format!(
        r#"#!/bin/sh
req=$(cat)
case "$req" in
  *'"id":null'*)
    sleep 2
    printf '%s' '{{"data":[{{"id":"{THREAD}","name":"Slow","created":1700000000,"updated":1700000001}}],"nextCursor":null}}'
    ;;
  *)
    printf '{{"id":"{THREAD}","messages":[{{"role":"user","text":"question"}},{{"role":"assistant","text":"answer"}}],"nextCursor":null}}'
    ;;
esac
"#
    );
    let codex = codex_cloud_home(home, &script);
    let started = std::time::Instant::now();
    let out = ah_in(home, &codex, &["-a", "log", "-o", "id"]);
    assert!(
        started.elapsed() < std::time::Duration::from_millis(1500),
        "log waited {:?} for the Cloud service",
        started.elapsed()
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains(THREAD));
    // The detached update makes the conversation appear in a later run.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let out = ah_in(home, &codex, &["-a", "log", "--offline", "-o", "id"]);
        if String::from_utf8_lossy(&out.stdout).contains(THREAD) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the background update did not save the conversation"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}
