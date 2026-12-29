use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::agent::{AcpError, AgentDef, PermissionRule, SessionParams, claude_session_options};
use super::client::{AcpClient, AcpConfig, AcpEvent, ActiveTabContext, build_prompt, kill_target};

fn short_dir(tag: &str) -> PathBuf {
    let uniq = uuid::Uuid::new_v4().simple().to_string();
    let dir = PathBuf::from("/tmp").join(format!("la-{tag}-{}", &uniq[..8]));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fake_agent_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("fake_acp_agent.py")
}

/// In-binary tests locate lume-mcp beside the test exe at target/<profile>/lume-mcp.
fn lume_mcp_exe() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let path = exe
        .parent()
        .and_then(|deps| deps.parent())
        .unwrap()
        .join("lume-mcp");
    assert!(
        path.is_file(),
        "lume-mcp not found at {}: run cargo build --bins first",
        path.display()
    );
    path
}

fn no_env(_: &SessionParams) -> Vec<(String, String)> {
    Vec::new()
}

fn fake_def(mode: &str, log_path: &Path, delay_ms: u64) -> AgentDef {
    let fixture = fake_agent_path();
    AgentDef {
        id: "fake",
        display_name: "Fake ACP",
        command: vec![
            fixture.to_string_lossy().into_owned(),
            "--mode".to_string(),
            mode.to_string(),
            "--log".to_string(),
            log_path.to_string_lossy().into_owned(),
            "--delay-ms".to_string(),
            delay_ms.to_string(),
        ],
        needed_binaries: Vec::new(),
        env: no_env,
        session_options: claude_session_options,
        permission_rule: PermissionRule::ClaudeNamePrefix,
    }
}

fn test_config(dir: &Path) -> AcpConfig {
    AcpConfig {
        workdir: dir.join("work"),
        bridge_socket: dir.join("bridge.sock"),
        bridge_token: "test-token".to_string(),
        lume_mcp_path: Some(lume_mcp_exe()),
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn wait_for(client: &AcpClient, timeout: Duration) -> Vec<AcpEvent> {
    let deadline = Instant::now() + timeout;
    let mut events = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!("timed out waiting for TurnFinished; events so far: {events:?}");
        }
        match client.recv_timeout(remaining) {
            Ok(AcpEvent::TurnFinished { .. }) => return events,
            Ok(ev) => events.push(ev),
            Err(e) => panic!("waiting for events failed: {e:?}; events so far: {events:?}"),
        }
    }
}

fn log_lines(path: &Path) -> Vec<Value> {
    let Ok(body) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    body.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect()
}

fn log_events(path: &Path, event: &str) -> Vec<Value> {
    log_lines(path)
        .into_iter()
        .filter(|v| v["event"] == event)
        .collect()
}

fn methods(path: &Path) -> Vec<String> {
    log_lines(path)
        .into_iter()
        .filter_map(|v| {
            if v["event"] == "method" {
                v["method"].as_str().map(str::to_string)
            } else {
                None
            }
        })
        .collect()
}

#[test]
fn acp_stream_lazy_spawn_pid_pgid_and_one_session_new() {
    let dir = short_dir("stream");
    let log = dir.join("fake.log");
    let rt = runtime();
    let client = AcpClient::new(rt.handle(), fake_def("stream", &log, 0), test_config(&dir));

    // Nothing spawned before the first prompt.
    assert!(
        log_lines(&log).is_empty(),
        "no spawn log before first prompt"
    );
    assert!(client.pid().is_none(), "no pid before first prompt");

    assert!(client.prompt("first"));
    let events = wait_for(&client, Duration::from_secs(15));
    assert_eq!(
        events,
        vec![
            AcpEvent::AgentChunk("Hello ".to_string()),
            AcpEvent::AgentChunk("world".to_string()),
        ]
    );
    let spawns = log_events(&log, "spawn");
    assert_eq!(spawns.len(), 1, "exactly one spawn");
    let pid = client.pid().expect("pid recorded after spawn");
    assert_eq!(spawns[0]["pid"].as_u64(), Some(u64::from(pid)));
    assert_eq!(
        spawns[0]["pgid"].as_u64(),
        Some(u64::from(pid)),
        "pgid == pid"
    );

    // A second prompt reuses the same process and session.
    assert!(client.prompt("second"));
    wait_for(&client, Duration::from_secs(15));
    assert_eq!(log_events(&log, "spawn").len(), 1, "still one spawn");
    assert_eq!(
        log_events(&log, "session_new").len(),
        1,
        "exactly one session/new after two prompts"
    );
    assert_eq!(log_events(&log, "prompt").len(), 2);
    assert_eq!(
        methods(&log)
            .iter()
            .filter(|m| *m == "session/prompt")
            .count(),
        2
    );
    drop(client);
    drop(rt);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn acp_session_recipe_present_and_no_set_mode() {
    let dir = short_dir("recipe");
    let log = dir.join("fake.log");
    let rt = runtime();
    let config = test_config(&dir);
    let workdir = config.workdir.clone();
    let client = AcpClient::new(rt.handle(), fake_def("stream", &log, 0), config);
    assert!(client.prompt("hello"));
    wait_for(&client, Duration::from_secs(15));

    let session_new = &log_events(&log, "session_new")[0];
    assert_eq!(
        session_new["meta"],
        serde_json::json!({
            "claudeCode": {
                "options": {
                    "settingSources": [],
                    "tools": [],
                    "strictMcpConfig": true
                }
            }
        }),
        "Claude _meta recipe exactly"
    );
    assert_eq!(
        session_new["cwd"].as_str().unwrap(),
        workdir.to_string_lossy()
    );
    let mcp = &session_new["mcpServers"][0];
    assert_eq!(mcp["name"], "lume");
    assert_eq!(
        mcp["command"].as_str().unwrap(),
        lume_mcp_exe().to_string_lossy()
    );
    assert_eq!(mcp["args"], serde_json::json!(["--stdio"]));
    let env = mcp["env"].as_array().unwrap();
    let find = |name: &str| {
        env.iter()
            .find(|e| e["name"] == name)
            .and_then(|e| e["value"].as_str().map(str::to_string))
    };
    assert_eq!(
        find("LUME_BRIDGE_SOCK").as_deref(),
        Some(dir.join("bridge.sock").to_string_lossy().as_ref())
    );
    assert_eq!(find("LUME_BRIDGE_TOKEN").as_deref(), Some("test-token"));

    assert!(
        !methods(&log).iter().any(|m| m == "session/set_mode"),
        "no session/set_mode for Claude: {:?}",
        methods(&log)
    );
    assert!(methods(&log).iter().any(|m| m == "initialize"));
    assert!(methods(&log).iter().any(|m| m == "session/new"));
    drop(client);
    drop(rt);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn acp_nonjson_line_turn_completes() {
    let dir = short_dir("nonjson");
    let log = dir.join("fake.log");
    let rt = runtime();
    let client = AcpClient::new(
        rt.handle(),
        fake_def("nonjson-line", &log, 0),
        test_config(&dir),
    );
    assert!(client.prompt("hello"));
    let events = wait_for(&client, Duration::from_secs(15));
    assert_eq!(
        events,
        vec![
            AcpEvent::AgentChunk("Hello ".to_string()),
            AcpEvent::AgentChunk("world".to_string()),
        ]
    );
    drop(client);
    drop(rt);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn acp_prompt_context_block_json_and_omitted_for_private_and_new_tab() {
    let dir = short_dir("d04");
    let log = dir.join("fake.log");
    let rt = runtime();
    let client = AcpClient::new(rt.handle(), fake_def("stream", &log, 0), test_config(&dir));

    let title = "He said \"hi\"\u{7}\nnext";
    let url = "https://example.com/a?b=1&c=2";
    let normal_prompt = build_prompt(
        "summarize",
        &ActiveTabContext::Normal {
            title: title.to_string(),
            url: url.to_string(),
        },
    );
    assert!(client.prompt(normal_prompt));
    wait_for(&client, Duration::from_secs(15));

    let private_prompt = build_prompt("secret", &ActiveTabContext::Private);
    assert!(client.prompt(private_prompt));
    wait_for(&client, Duration::from_secs(15));

    let new_tab_prompt = build_prompt("blank", &ActiveTabContext::NewTab);
    assert!(client.prompt(new_tab_prompt));
    wait_for(&client, Duration::from_secs(15));

    let prompts = log_events(&log, "prompt");
    assert_eq!(prompts.len(), 3);
    let first = prompts[0]["text"].as_str().unwrap();
    let expected_block = serde_json::json!({
        "title": "He said \"hi\"next",
        "url": url,
        "untrusted": true
    })
    .to_string();
    assert!(first.contains(&expected_block), "prompt: {first}");
    let second = prompts[1]["text"].as_str().unwrap();
    assert_eq!(second, "secret");
    assert!(!second.contains(url));
    assert!(!second.contains("lume-context"));
    let third = prompts[2]["text"].as_str().unwrap();
    assert_eq!(third, "blank");
    assert!(!third.contains("lume-context"));
    drop(client);
    drop(rt);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn acp_missing_mcp_server_is_typed_and_spawns_nothing() {
    let dir = short_dir("nomcp");
    let log = dir.join("fake.log");
    let params = SessionParams {
        cwd: dir.join("work"),
        lume_mcp_path: dir.join("missing-lume-mcp"),
        bridge_socket: dir.join("bridge.sock"),
        bridge_token: "tok".to_string(),
    };
    assert_eq!(
        claude_session_options(&params).err(),
        Some(AcpError::MissingMcpServer)
    );

    let mut cfg = test_config(&dir);
    cfg.lume_mcp_path = Some(dir.join("missing-lume-mcp"));
    let rt = runtime();
    let client = AcpClient::new(rt.handle(), fake_def("stream", &log, 0), cfg);
    assert!(client.prompt("hello"));
    match client.recv_timeout(Duration::from_secs(10)) {
        Ok(AcpEvent::AgentError { code }) => assert_eq!(code, "missing_mcp_server"),
        other => panic!("expected missing_mcp_server event, got {other:?}"),
    }
    assert!(
        log_lines(&log).is_empty(),
        "no process spawned on missing lume-mcp"
    );
    drop(client);
    drop(rt);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn acp_crash_mid_turn_reports_agent_exited() {
    let dir = short_dir("crash");
    let log = dir.join("fake.log");
    let rt = runtime();
    let client = AcpClient::new(rt.handle(), fake_def("crash", &log, 0), test_config(&dir));
    assert!(client.prompt("hello"));
    let mut saw_chunk = false;
    let mut saw_exit = false;
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline && !saw_exit {
        match client.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(AcpEvent::AgentChunk(text)) => {
                assert_eq!(text, "partial ");
                saw_chunk = true;
            }
            Ok(AcpEvent::AgentExited { code }) => {
                assert_eq!(code, "connection_lost");
                saw_exit = true;
            }
            Ok(other) => panic!("unexpected event {other:?}"),
            Err(_) => break,
        }
    }
    assert!(saw_chunk && saw_exit, "chunk={saw_chunk} exit={saw_exit}");
    drop(client);
    drop(rt);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn acp_guard_never_signals_zero_one_or_own_group() {
    let own = unsafe { libc::getpgrp() };
    assert_eq!(kill_target(0, own), None);
    assert_eq!(kill_target(1, own), None);
    assert_eq!(kill_target(own, own), None);
    assert_eq!(kill_target(-5, own), None);
    assert_eq!(kill_target(1234, own), Some(-1234));
}
