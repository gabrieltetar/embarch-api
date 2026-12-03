mod support;

use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;

use serde_json::{json, Value};
use support::{Behavior, MockCore};

const AGENT: &str = "agent-t";
const PERSON: &str = "person-t";
const ENTRY: &str = "{\"event\":\"discarded\",\"study_id\":\"s-1\"}";

fn config(mock: &MockCore, dir: &std::path::Path) -> std::path::PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let cfg = dir.join("api.toml");
    std::fs::write(&cfg, format!("[core]\nbase_url = \"{}\"\ntoken = \"{AGENT}\"\nperson_token = \"{PERSON}\"\n", mock.base_url())).unwrap();
    cfg
}

fn ok_reply() -> Behavior {
    Behavior::Reply { status: 200, reason: "OK".into(), content_type: "application/json".into(), body: ENTRY.into() }
}

const REFUSALS: [(u16, &str, &str); 3] = [
    (403, "Forbidden", "run s-1 failed: only the person discards it"),
    (404, "Not Found", "no study 's-1' is known to this Core"),
    (409, "Conflict", "study 's-1' is already discarded"),
];

async fn cli(mock: &MockCore, args: &[&str], stdin: &str) -> (bool, Value, String) {
    let dir = support::unique_dir("discard-study");
    let cfg = config(mock, &dir);
    let mut child = support::api_command(env!("CARGO_BIN_EXE_embarch-api"))
        .arg("--config")
        .arg(&cfg)
        .args(args)
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("LOCALAPPDATA", dir.join("data"))
        .env_remove("EMBARCH_PERSON_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    let out = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap()).await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let v = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    (out.status.success(), v, String::from_utf8_lossy(&out.stderr).to_string())
}

#[tokio::test]
async fn the_verb_posts_the_discard_with_the_agents_token_and_prints_cores_entry() {
    let mock = MockCore::start(ok_reply()).await;
    let (ok, v, stderr) = cli(&mock, &["--json", "discard-study", "s-1"], "").await;
    assert!(ok, "{stderr}");
    assert_eq!(v["success"], true);
    assert_eq!(v["discard"]["event"], "discarded");
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    assert_eq!((reqs[0].method.as_str(), reqs[0].target.as_str()), ("POST", "/study/s-1/discard"));
    assert_eq!(reqs[0].header("authorization").unwrap(), format!("Bearer {AGENT}"));
}

#[tokio::test]
async fn a_refusal_reaches_the_caller_as_core_said_it() {
    for (status, reason, body) in REFUSALS {
        let mock = MockCore::start(Behavior::plain_text_error(status, reason, body)).await;
        let (ok, v, _) = cli(&mock, &["--json", "discard-study", "s-1"], "").await;
        assert!(!ok);
        assert_eq!(v["success"], false);
        let err = v["error"].to_string();
        assert!(err.contains(body) && err.contains(&status.to_string()), "{err}");
        assert_eq!(mock.requests().len(), 1);
    }
}

#[tokio::test]
async fn as_person_sends_the_discard_with_the_persons_token_after_a_yes() {
    let mock = MockCore::start(ok_reply()).await;
    let (ok, _, stderr) = cli(&mock, &["discard-study", "s-1", "--as-person"], "yes\n").await;
    assert!(ok, "{stderr}");
    assert!(stderr.contains("discard-study"), "the act is shown: {stderr}");
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    assert_eq!((reqs[0].method.as_str(), reqs[0].target.as_str()), ("POST", "/study/s-1/discard"));
    assert_eq!(reqs[0].header("authorization").unwrap(), format!("Bearer {PERSON}"));
}

#[tokio::test]
async fn as_person_without_a_typed_yes_sends_nothing() {
    for input in ["", "\n", "no\n", "y\n", "YES\n"] {
        let mock = MockCore::start(ok_reply()).await;
        let (ok, _, _) = cli(&mock, &["discard-study", "s-1", "--as-person"], input).await;
        assert!(!ok && mock.requests().is_empty(), "{input:?}");
    }
}

#[tokio::test]
async fn as_person_reports_a_refusal_as_core_said_it() {
    let mock = MockCore::start(Behavior::plain_text_error(409, "Conflict", "study 's-1' is already discarded")).await;
    let (ok, _, stderr) = cli(&mock, &["discard-study", "s-1", "--as-person"], "yes\n").await;
    assert!(!ok);
    assert!(stderr.contains("already discarded"), "{stderr}");
}

async fn tool_call(mock: &MockCore, study_id: &str) -> (Value, Vec<support::RecordedRequest>) {
    let dir = support::unique_dir("discard-mcp");
    let cfg = config(mock, &dir);
    let mut child = support::api_command(env!("CARGO_BIN_EXE_embarch-api"))
        .arg("--config")
        .arg(&cfg)
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("LOCALAPPDATA", dir.join("data"))
        .env_remove("EMBARCH_PERSON_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let id = study_id.to_string();
    let result = tokio::task::spawn_blocking(move || {
        let mut send = |v: Value| {
            writeln!(stdin, "{v}").unwrap();
            stdin.flush().unwrap();
        };
        let mut read_id = |want: u64| -> Value {
            loop {
                let mut line = String::new();
                assert!(out.read_line(&mut line).unwrap() > 0, "closed before answering {want}");
                let v: Value = serde_json::from_str(&line).unwrap();
                if v["id"] == json!(want) {
                    return v;
                }
            }
        };
        send(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "t", "version": "0" } } }));
        read_id(1);
        send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        send(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "discard_study", "arguments": { "study_id": id } } }));
        let call = read_id(2);
        send(json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }));
        let list = read_id(3);
        json!({ "call": call, "list": list })
    })
    .await
    .unwrap();
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
    (result, mock.requests())
}

#[tokio::test]
async fn the_tool_posts_the_discard_with_the_agents_token_and_describes_what_goes() {
    let mock = MockCore::start(ok_reply()).await;
    let (r, reqs) = tool_call(&mock, "s-1").await;
    let text = r["call"]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("discarded"), "{text}");
    assert_ne!(r["call"]["result"]["isError"], json!(true));
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    assert_eq!((reqs[0].method.as_str(), reqs[0].target.as_str()), ("POST", "/study/s-1/discard"));
    assert_eq!(reqs[0].header("authorization").unwrap(), format!("Bearer {AGENT}"));
    let tool = r["list"]["result"]["tools"].as_array().unwrap().iter().find(|t| t["name"] == "discard_study").unwrap();
    let d = tool["description"].as_str().unwrap();
    for needle in ["streams/", "study.json", "events.json", "capture hashes", "run-log entry", "deletes nothing"] {
        assert!(d.contains(needle), "{needle}: {d}");
    }
}

#[tokio::test]
async fn a_tool_refusal_is_an_error_result_with_cores_text() {
    for (status, reason, body) in REFUSALS {
        let mock = MockCore::start(Behavior::plain_text_error(status, reason, body)).await;
        let (r, _) = tool_call(&mock, "s-1").await;
        assert_eq!(r["call"]["result"]["isError"], json!(true), "{r}");
        let text = r["call"]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(body) && text.contains(&status.to_string()), "{text}");
    }
}
