use assert_cmd::Command;
use chrono::{Duration, Utc};
use nca_common::message::Message;
use nca_common::session::{SessionMeta, SessionState, SessionStatus};
use serde_json::Value;
use std::fs;
use std::path::Path;
use tempfile::tempdir;

fn write_local_config(workspace: &Path) {
    write_local_config_contents(workspace, "[provider.minimax]\napi_key = \"test-key\"\n");
}

fn write_local_config_contents(workspace: &Path, contents: &str) {
    let config_dir = workspace.join(".nca");
    fs::create_dir_all(&config_dir).expect("create config dir");
    fs::write(config_dir.join("config.local.toml"), contents).expect("write local config");
}

fn write_session(
    workspace: &Path,
    id: &str,
    updated_at: chrono::DateTime<Utc>,
    model: &str,
    status: SessionStatus,
) {
    let sessions_dir = workspace.join(".nca").join("sessions");
    fs::create_dir_all(&sessions_dir).expect("create sessions dir");

    let session = SessionState {
        meta: SessionMeta {
            id: id.to_string(),
            created_at: updated_at - Duration::minutes(1),
            updated_at,
            workspace: workspace.to_path_buf(),
            model: model.to_string(),
            status,
            pid: None,
            socket_path: None,
            worktree_path: None,
            branch: None,
            base_branch: None,
            parent_session_id: None,
            child_session_ids: Vec::new(),
            inherited_summary: None,
            spawn_reason: None,
            session_summary: None,
            title: None,
            orchestration: None,
        },
        messages: vec![Message::user("hello")],
        total_input_tokens: 0,
        total_output_tokens: 0,
        estimated_cost_usd: 0.0,
        todos: Vec::new(),
    };

    let json = serde_json::to_string_pretty(&session).expect("serialize session");
    fs::write(sessions_dir.join(format!("{id}.json")), json).expect("write session");
}

fn write_event_log(workspace: &Path, id: &str, lines: &str) {
    let sessions_dir = workspace.join(".nca").join("sessions");
    fs::create_dir_all(&sessions_dir).expect("create sessions dir");
    fs::write(sessions_dir.join(format!("{id}.events.jsonl")), lines).expect("write event log");
}
fn nca_cmd(workspace: &Path, home: &Path) -> Command {
    let mut cmd = Command::cargo_bin("nca").expect("binary");
    cmd.current_dir(workspace).env("HOME", home);
    for key in [
        "MINIMAX_API_KEY",
        "MINIMAX_BASE_URL",
        "MINIMAX_MODEL",
        "OPENAI_API_KEY",
        "OPENAI_BASE_URL",
        "OPENAI_MODEL",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_MODEL",
        "OPENROUTER_API_KEY",
        "OPENROUTER_BASE_URL",
        "OPENROUTER_MODEL",
        "TRUSTEDROUTER_API_KEY",
        "TRUSTEDROUTER_BASE_URL",
        "TRUSTEDROUTER_MODEL",
        "CUSTOM_PROVIDER_API_KEY",
        "CUSTOM_PROVIDER_BASE_URL",
        "CUSTOM_PROVIDER_MODEL",
        "DASHSCOPE_API_KEY",
        "DASHSCOPE_BASE_URL",
        "DASHSCOPE_MODEL",
        "ALIBABA_API_KEY",
        "ALIBABA_BASE_URL",
        "ALIBABA_MODEL",
        "COMMAND_CODE_API_KEY",
        "COMMAND_CODE_BASE_URL",
        "COMMAND_CODE_MODEL",
        "NCA_DEFAULT_PROVIDER",
        "NCA_MODEL",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

#[test]
fn run_without_config_exits_nonzero() {
    let temp = tempdir().expect("tempdir");

    nca_cmd(temp.path(), temp.path())
        .arg("run")
        .arg("--prompt")
        .arg("hello")
        .arg("--stream")
        .arg("off")
        .assert()
        .failure()
        .code(10)
        .stderr(predicates::str::contains("missing MiniMax API key"));
}

#[test]
fn sessions_lists_newest_saved_sessions_first_with_status() {
    let temp = tempdir().expect("tempdir");
    let now = Utc::now();

    write_session(
        temp.path(),
        "session-older",
        now - Duration::minutes(5),
        "MiniMax-M2.5",
        SessionStatus::Completed,
    );
    write_session(
        temp.path(),
        "session-newer",
        now,
        "MiniMax-M2.5",
        SessionStatus::Cancelled,
    );

    nca_cmd(temp.path(), temp.path())
        .arg("sessions")
        .assert()
        .success()
        .stdout(predicates::str::contains("session-newer  status=Cancelled"))
        .stdout(predicates::str::contains("session-older  status=Completed"));
}

/// Same selection rule as `nca --resume` (latest `updated_at`).
#[tokio::test]
async fn resume_targets_session_with_latest_updated_at() {
    let temp = tempdir().expect("tempdir");
    let now = Utc::now();

    write_local_config(temp.path());
    write_session(
        temp.path(),
        "session-older",
        now - Duration::minutes(5),
        "MiniMax-M2.5",
        SessionStatus::Completed,
    );
    write_session(
        temp.path(),
        "session-newer",
        now,
        "MiniMax-M2.5-latest",
        SessionStatus::Completed,
    );

    let store =
        nca_runtime::session_store::SessionStore::new(temp.path().join(".nca").join("sessions"));
    let ids = store.list().await.expect("list");
    let mut latest: Option<(String, chrono::DateTime<Utc>)> = None;
    for id in ids {
        let Ok(session) = store.load(&id).await else {
            continue;
        };
        let replace = latest
            .as_ref()
            .map(|(_, t)| session.meta.updated_at > *t)
            .unwrap_or(true);
        if replace {
            latest = Some((session.meta.id, session.meta.updated_at));
        }
    }
    assert_eq!(latest.map(|(id, _)| id).as_deref(), Some("session-newer"));
}

#[test]
fn sessions_json_emits_sorted_machine_snapshots() {
    let temp = tempdir().expect("tempdir");
    let now = Utc::now();

    write_session(
        temp.path(),
        "session-older",
        now - Duration::minutes(5),
        "MiniMax-M2.5",
        SessionStatus::Completed,
    );
    write_session(
        temp.path(),
        "session-newer",
        now,
        "MiniMax-M2.5",
        SessionStatus::Running,
    );

    let output = nca_cmd(temp.path(), temp.path())
        .arg("sessions")
        .arg("--json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let payload: Value = serde_json::from_slice(&output).expect("json");
    let sessions = payload["sessions"].as_array().expect("sessions array");
    assert_eq!(sessions[0]["id"], "session-newer");
    assert_eq!(sessions[0]["status"], "running");
    assert_eq!(sessions[1]["id"], "session-older");
    assert!(
        payload["unreadable"]
            .as_array()
            .expect("unreadable array")
            .is_empty()
    );
}

#[test]
fn status_outputs_session_snapshot_json() {
    let temp = tempdir().expect("tempdir");
    let now = Utc::now();
    write_session(
        temp.path(),
        "session-status",
        now,
        "MiniMax-M2.5",
        SessionStatus::Completed,
    );

    let output = nca_cmd(temp.path(), temp.path())
        .arg("status")
        .arg("session-status")
        .arg("--json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let payload: Value = serde_json::from_slice(&output).expect("json");
    assert_eq!(payload["id"], "session-status");
    assert_eq!(payload["status"], "completed");
    assert_eq!(payload["model"], "MiniMax-M2.5");
    assert_eq!(payload["estimated_cost_usd"], 0.0);
}

#[test]
fn cancel_json_updates_session_snapshot() {
    let temp = tempdir().expect("tempdir");
    let now = Utc::now();
    write_session(
        temp.path(),
        "session-cancel",
        now,
        "MiniMax-M2.5",
        SessionStatus::Running,
    );

    let output = nca_cmd(temp.path(), temp.path())
        .arg("cancel")
        .arg("session-cancel")
        .arg("--json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let payload: Value = serde_json::from_slice(&output).expect("json");
    assert_eq!(payload["cancelled"], true);
    assert_eq!(payload["session"]["status"], "cancelled");
}

#[test]
fn attach_falls_back_to_enveloped_event_log() {
    let temp = tempdir().expect("tempdir");
    let now = Utc::now();
    write_session(
        temp.path(),
        "session-log",
        now,
        "MiniMax-M2.5",
        SessionStatus::Completed,
    );
    write_event_log(
        temp.path(),
        "session-log",
        "{\"id\":1,\"ts\":\"2026-03-14T00:00:00Z\",\"event\":{\"type\":\"SessionEnded\",\"reason\":\"Completed\"}}\n",
    );

    nca_cmd(temp.path(), temp.path())
        .arg("attach")
        .arg("session-log")
        .arg("--json")
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "\"event\":{\"type\":\"SessionEnded\"",
        ));
}

#[test]
fn spawn_json_reports_machine_paths() {
    let temp = tempdir().expect("tempdir");

    let output = nca_cmd(temp.path(), temp.path())
        .arg("spawn")
        .arg("--prompt")
        .arg("hello")
        .arg("--json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let payload: Value = serde_json::from_slice(&output).expect("json");
    let session_id = payload["session_id"].as_str().expect("session id");
    assert!(session_id.starts_with("session-"));
    assert!(
        payload["spawn_log_path"]
            .as_str()
            .expect("spawn log path")
            .ends_with(".spawn.log")
    );
    assert!(
        payload["event_log_path"]
            .as_str()
            .expect("event log path")
            .ends_with(".events.jsonl")
    );
}

#[test]
fn models_json_lists_all_provider_models() {
    let temp = tempdir().expect("tempdir");
    write_local_config_contents(
        temp.path(),
        r#"
[provider]
default = "openai"

[provider.minimax]
api_key = "minimax-key"

[provider.openai]
api_key = "openai-key"
model = "gpt-4o"

[provider.anthropic]
api_key = "anthropic-key"
model = "claude-3-7-sonnet-latest"

[provider.openrouter]
api_key = "openrouter-key"
model = "openai/gpt-4o-mini"
"#,
    );

    let output = nca_cmd(temp.path(), temp.path())
        .arg("models")
        .arg("--json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let payload: Value = serde_json::from_slice(&output).expect("json");
    assert_eq!(payload["default_provider"], "OpenAI");
    assert_eq!(payload["default_model"], "gpt-4o");
    let provider_models = payload["provider_models"]
        .as_array()
        .expect("provider_models array");
    assert_eq!(provider_models.len(), 8);
    assert!(provider_models.iter().any(|entry| {
        entry["provider"] == "OpenAI" && entry["model"] == "gpt-4o" && entry["selected"] == true
    }));
    assert!(provider_models.iter().any(|entry| {
        entry["provider"] == "CommandCode"
            && entry["model"] == "google/gemini-3.8-flash"
            && entry["selected"] == false
    }));
    assert!(provider_models.iter().any(|entry| {
        entry["provider"] == "TrustedRouter"
            && entry["model"] == "openai/gpt-6-luna"
            && entry["selected"] == false
    }));
    assert!(provider_models.iter().any(|entry| {
        entry["provider"] == "Alibaba"
            && entry["model"] == "qwen2.5-coder-32b-instruct"
            && entry["selected"] == false
    }));
    assert!(provider_models.iter().any(|entry| {
        entry["provider"] == "Custom"
            && entry["model"] == "custom-model"
            && entry["selected"] == false
    }));
}

#[test]
fn doctor_json_reports_provider_readiness_for_all_backends() {
    let temp = tempdir().expect("tempdir");
    write_local_config_contents(
        temp.path(),
        r#"
[provider]
default = "anthropic"

[provider.minimax]
api_key = "minimax-key"

[provider.anthropic]
api_key = "anthropic-key"
model = "claude-3-7-sonnet-latest"
"#,
    );

    let output = nca_cmd(temp.path(), temp.path())
        .arg("doctor")
        .arg("--json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let payload: Value = serde_json::from_slice(&output).expect("json");
    assert_eq!(payload["provider"], "Anthropic");
    assert_eq!(payload["default_model"], "claude-3-7-sonnet-latest");
    let providers = payload["providers"].as_array().expect("providers array");
    assert_eq!(providers.len(), 8);
    assert!(providers.iter().any(|entry| {
        entry["provider"] == "CommandCode"
            && entry["selected"] == false
            && entry["api_key_present"] == false
            && entry["api_key_env"] == "COMMAND_CODE_API_KEY"
    }));
    assert!(providers.iter().any(|entry| {
        entry["provider"] == "Anthropic"
            && entry["selected"] == true
            && entry["api_key_present"] == true
    }));
    assert!(providers.iter().any(|entry| {
        entry["provider"] == "Alibaba"
            && entry["selected"] == false
            && entry["api_key_present"] == false
    }));
    assert!(providers.iter().any(|entry| {
        entry["provider"] == "OpenAI"
            && entry["selected"] == false
            && entry["api_key_present"] == false
    }));
    assert!(providers.iter().any(|entry| {
        entry["provider"] == "Custom"
            && entry["selected"] == false
            && entry["api_key_present"] == false
    }));
}

#[test]
fn index_build_writes_cli_index_json_under_nca_home() {
    let ws = tempdir().expect("ws");
    let home = tempdir().expect("home");
    write_local_config(ws.path());

    nca_cmd(ws.path(), home.path())
        .args(["index", "build"])
        .assert()
        .success()
        .stdout(predicates::str::contains("wrote"));

    let workspaces = home.path().join(".local/share/ncacli/workspaces");
    assert!(workspaces.is_dir(), "expected {:?}", workspaces);
    let mut index_path = None;
    for entry in fs::read_dir(&workspaces).expect("read workspaces") {
        let p = entry.expect("entry").path().join("cli-index.json");
        if p.is_file() {
            index_path = Some(p);
            break;
        }
    }
    let index_path = index_path.expect("cli-index.json under workspaces");
    let raw = fs::read_to_string(&index_path).expect("read index");
    let v: Value = serde_json::from_str(&raw).expect("parse index");
    assert_eq!(v["schema_version"], 1);
    let cmds = v["commands"].as_array().expect("commands");
    assert!(!cmds.is_empty());
    assert!(cmds.iter().any(|c| c["path"] == serde_json::json!(["run"])));
}

#[test]
fn index_show_and_build_json_status() {
    let ws = tempdir().expect("ws");
    let home = tempdir().expect("home");
    write_local_config(ws.path());

    nca_cmd(ws.path(), home.path())
        .args(["index", "build"])
        .assert()
        .success();

    nca_cmd(ws.path(), home.path())
        .args(["index", "show"])
        .assert()
        .success()
        .stdout(predicates::str::contains("CLI index"));

    nca_cmd(ws.path(), home.path())
        .args(["index", "show", "--json"])
        .assert()
        .success()
        .stdout(predicates::str::contains("schema_version"));

    let out = nca_cmd(ws.path(), home.path())
        .args(["index", "build", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let status: Value = serde_json::from_slice(&out).expect("status json");
    assert!(status["path"].as_str().unwrap().contains("cli-index.json"));
    assert!(status["workspace_id"].as_str().unwrap().len() > 10);
}

#[test]
fn config_json_redacts_api_keys() {
    let ws = tempdir().expect("ws");
    let home = tempdir().expect("home");
    write_local_config_contents(
        ws.path(),
        "[provider.minimax]\napi_key = \"super_secret_minimax_value_12345\"\n",
    );

    let out = nca_cmd(ws.path(), home.path())
        .args(["config", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout_str = String::from_utf8(out).expect("utf8");
    assert!(!stdout_str.contains("super_secret_minimax_value_12345"));
    assert!(stdout_str.contains("[REDACTED]"));
}

#[test]
fn check_leaks_passes_on_clean_dir_and_catches_leaks_without_printing_secret() {
    let ws = tempdir().expect("ws");
    let home = tempdir().expect("home");
    let scan_dir = ws.path().join("results");
    fs::create_dir_all(&scan_dir).expect("mkdir");
    fs::write(scan_dir.join("clean.md"), "Just normal marketing copy.\n").expect("write");

    nca_cmd(ws.path(), home.path())
        .args(["check-leaks", scan_dir.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicates::str::contains("No secret leaks found"));

    let fake_key = "cmd_live_secret_value_do_not_print_987654";
    fs::write(scan_dir.join("oops.txt"), format!("token = {fake_key}\n")).expect("write");

    let assert = nca_cmd(ws.path(), home.path())
        .env("COMMAND_CODE_API_KEY", fake_key)
        .args(["check-leaks", scan_dir.to_str().unwrap()])
        .assert()
        .failure();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).expect("utf8");
    assert!(stderr.contains("oops.txt:1"));
    assert!(!stderr.contains(fake_key));
}

#[test]
fn raw_mode_end_to_end_commandcode_multi_model_out_and_log() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let seen_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_bg = Arc::clone(&seen_paths);

    std::thread::spawn(move || {
        for _ in 0..2 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let first_line = req.lines().next().unwrap_or("");
            let path = first_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("")
                .to_string();
            seen_bg.lock().unwrap().push(path.clone());

            let (content_type, body) = if path.ends_with("/messages") {
                (
                    "text/event-stream",
                    concat!(
                        "event: message_start\n",
                        "data: {\"message\":{\"usage\":{\"input_tokens\":14}}}\n\n",
                        "event: content_block_delta\n",
                        "data: {\"delta\":{\"type\":\"text_delta\",\"text\":\"Claude copy\"}}\n\n",
                        "event: message_delta\n",
                        "data: {\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":6}}\n\n"
                    ),
                )
            } else {
                (
                    "text/event-stream",
                    concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"Gemini copy\"},\"index\":0,\"finish_reason\":\"stop\"}]}\n\n",
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":5}}\n\n",
                        "data: [DONE]\n\n"
                    ),
                )
            };

            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let ws = tempdir().expect("ws");
    let home = tempdir().expect("home");
    let sys_file = ws.path().join("brief.md");
    fs::write(&sys_file, "You are a concise copywriter.").expect("write brief");
    let out_dir = ws.path().join("results");
    let log_file = ws.path().join("calls.jsonl");
    let secret = "cmd_e2e_secret_key_never_leak";

    nca_cmd(ws.path(), home.path())
        .env("COMMAND_CODE_API_KEY", secret)
        .env(
            "COMMAND_CODE_BASE_URL",
            format!("http://{addr}/provider/v1"),
        )
        .args([
            "run",
            "--raw",
            "--provider",
            "commandcode",
            "--system",
            sys_file.to_str().unwrap(),
            "--max-tokens",
            "1024",
            "--reasoning-effort",
            "low",
            "-m",
            "google/gemini-3.8-flash",
            "-m",
            "claude-sonnet-4-6",
            "--out",
            out_dir.to_str().unwrap(),
            "--log",
            log_file.to_str().unwrap(),
            "Write a tagline",
        ])
        .assert()
        .success();

    assert_eq!(
        fs::read_to_string(out_dir.join("google__gemini-3.8-flash.md")).expect("gemini out"),
        "Gemini copy"
    );
    assert_eq!(
        fs::read_to_string(out_dir.join("claude-sonnet-4-6.md")).expect("claude out"),
        "Claude copy"
    );
    let paths = seen_paths.lock().unwrap().clone();
    assert_eq!(
        paths,
        vec!["/provider/v1/chat/completions", "/provider/v1/messages"]
    );
    let log_text = fs::read_to_string(&log_file).expect("log");
    assert_eq!(log_text.lines().count(), 2);
    assert!(!log_text.contains(secret));
}

#[test]
fn models_provider_commandcode_grep_and_plan_blocked_cache() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = r#"{"data":[{"id":"google/gemini-3.8-flash"},{"id":"google/gemini-4-neon"},{"id":"Qwen/Qwen4-Max"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let ws = tempdir().expect("ws");
    let home = tempdir().expect("home");
    let base_url = format!("http://{addr}/provider/v1");

    // Pre-seed the plan-blocked cache under NCA_HOME to verify `nca models` marks blocked models.
    let nca_home = home.path().join(".local/share/ncacli");
    let cache_path = nca_home.join("cache/plan-blocked-models.json");
    let cache = nca_core::provider::plan_cache::PlanBlockedCache::new(cache_path);
    cache.record_blocked(
        "commandcode",
        &base_url,
        "google/gemini-4-neon",
        "MODEL_NOT_IN_PLAN: requires Pro plan",
    );

    let out = nca_cmd(ws.path(), home.path())
        .env("NCA_HOME", &nca_home)
        .env("COMMAND_CODE_API_KEY", "cmd_models_test_key")
        .env("COMMAND_CODE_BASE_URL", &base_url)
        .args([
            "models",
            "--provider",
            "commandcode",
            "--grep",
            "gemini",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let payload: Value = serde_json::from_slice(&out).expect("json");
    assert_eq!(payload["provider"], "commandcode");
    let models = payload["models"].as_array().expect("models array");
    assert_eq!(models.len(), 2);
    assert!(
        models
            .iter()
            .any(|m| { m["id"] == "google/gemini-3.8-flash" && m["plan_blocked"] == false })
    );
    assert!(
        models
            .iter()
            .any(|m| { m["id"] == "google/gemini-4-neon" && m["plan_blocked"] == true })
    );
}
