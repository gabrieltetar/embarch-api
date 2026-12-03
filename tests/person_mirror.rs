mod support;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde_json::{json, Value};
use support::{Behavior, MockCore, RecordedRequest};

fn reply(body: Value) -> Behavior {
    Behavior::Reply { status: 200, reason: "x".into(), content_type: "application/json".into(), body: body.to_string() }
}

fn study_def(name: &str, v: u32) -> Value {
    json!({ "name": name, "version": v })
}

fn core(study: &Value) -> Behavior {
    Behavior::Router {
        routes: vec![
            ("/definitions".into(), reply(json!([
                { "hash": "h-study", "kind": "study", "name": "ble-gatt", "scope": "agent", "time": 1, "run_ids": [] },
                { "hash": "h-test", "kind": "test", "name": "t-one", "scope": "agent", "time": 2, "run_ids": [] },
                { "hash": "h-suite", "kind": "suite", "name": "pd@1", "scope": "agent", "time": 3, "run_ids": [] },
                { "hash": "h-plan", "kind": "plan", "name": "", "scope": "agent", "time": 4, "run_ids": [] },
                { "hash": "h-hook", "kind": "hook", "name": "boot", "scope": "agent", "time": 5, "run_ids": [] },
                { "hash": "h-bad", "kind": "study", "name": "Bad Name", "scope": "agent", "time": 6, "run_ids": [] },
            ]))),
            ("/definitions/h-study".into(), reply(json!({ "hash": "h-study", "kind": "study", "definition": study, "confirmation": "not_required" }))),
            ("/definitions/h-test".into(), reply(json!({ "hash": "h-test", "kind": "test", "definition": { "test_id": "t-one" }, "confirmation": "unconfirmed" }))),
            ("/definitions/h-suite".into(), reply(json!({ "hash": "h-suite", "kind": "suite", "definition": { "id": "pd", "version": "1", "tests": [{ "hash": "h-test" }] }, "confirmation": "x" }))),
            ("/definitions/h-plan".into(), reply(json!({ "hash": "h-plan", "kind": "plan", "definition": { "suite": { "id": "pd" } }, "confirmation": "x" }))),
            ("/definitions/h-bad".into(), reply(json!({ "hash": "h-bad", "kind": "study", "definition": {}, "confirmation": "x" }))),
            ("/run-log".into(), reply(json!({ "verified": true, "length": 1, "head": "x", "entries": [
                { "hash": "e1", "entry": { "type": "test", "seq": 0, "test_id": "t-one", "verdict": "pass", "run_id": "r1" } }
            ] }))),
            ("/call-log".into(), reply(json!({ "verified": true, "length": 1, "from": 0, "to": 1, "entries": [{ "seq": 0, "path": "/live/reset" }] }))),
        ],
        otherwise: Box::new(Behavior::Reply { status: 404, reason: "x".into(), content_type: "application/json".into(), body: "\"no\"".into() }),
    }
}

struct Run {
    code: Option<i32>,
    stderr: String,
    stdout: String,
    requests: Vec<RecordedRequest>,
}

struct Sandbox {
    repo: PathBuf,
    exchange: PathBuf,
}

fn sandbox() -> Sandbox {
    let dir = support::unique_dir("mirror");
    let repo = dir.join("repo");
    let exchange = dir.join("exchange");
    std::fs::create_dir_all(repo.join("embarch")).unwrap();
    std::fs::create_dir_all(exchange.join("outbox/embarch")).unwrap();
    Sandbox { repo, exchange }
}

fn put(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

async fn mirror(sb: &Sandbox, behavior: Behavior, with_exchange: bool, stdin: &str) -> Run {
    let mock = MockCore::start(behavior).await;
    let cfg = sb.repo.parent().unwrap().join("api.toml");
    std::fs::write(&cfg, format!("[core]\nbase_url = \"{}\"\ntoken = \"agent-t\"\nperson_token = \"person-t\"\n", mock.base_url())).unwrap();
    let mut cmd = support::api_command(env!("CARGO_BIN_EXE_embarch-api"));
    cmd.arg("--config").arg(&cfg).args(["person", "mirror", "--repo"]).arg(&sb.repo);
    if with_exchange {
        cmd.arg("--exchange").arg(&sb.exchange);
    }
    let mut child = cmd
        .env("XDG_DATA_HOME", sb.repo.parent().unwrap().join("data"))
        .env("LOCALAPPDATA", sb.repo.parent().unwrap().join("data"))
        .env_remove("EMBARCH_PERSON_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    let out = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap()).await.unwrap();
    Run { code: out.status.code(), stderr: String::from_utf8_lossy(&out.stderr).to_string(), stdout: String::from_utf8_lossy(&out.stdout).to_string(), requests: mock.requests() }
}

fn read(sb: &Sandbox, rel: &str) -> String {
    std::fs::read_to_string(sb.repo.join("embarch").join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn exists(sb: &Sandbox, rel: &str) -> bool {
    sb.repo.join("embarch").join(rel).exists()
}

#[tokio::test]
async fn a_study_a_test_a_plan_the_results_and_the_live_log_land_in_the_persons_embarch() {
    let sb = sandbox();
    let run = mirror(&sb, core(&study_def("ble-gatt", 1)), false, "").await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert!(run.requests.iter().all(|r| r.header("authorization") == Some("Bearer person-t")));
    assert!(run.requests.iter().all(|r| r.method == "GET"));
    assert_eq!(serde_json::from_str::<Value>(&read(&sb, "studies/ble-gatt.study.json")).unwrap(), study_def("ble-gatt", 1));
    assert_eq!(serde_json::from_str::<Value>(&read(&sb, "tests/suites/pd/t-one/test.json")).unwrap(), json!({ "test_id": "t-one" }));
    assert!(exists(&sb, "tests/suites/pd/suite.json"));
    assert!(exists(&sb, "tests/plans/plan-h-plan.json"));
    assert!(read(&sb, "tests/results.jsonl").contains("\"test_id\":\"t-one\""));
    assert!(read(&sb, "live/core-call-log.jsonl").contains("/live/reset"));
    assert!(run.stdout.contains("hook"), "{}", run.stdout);
    assert!(run.stdout.contains("Bad Name"), "{}", run.stdout);
}

#[tokio::test]
async fn a_conflicting_name_shows_a_diff_and_writes_only_after_a_typed_yes() {
    let sb = sandbox();
    put(&sb.repo, "embarch/studies/ble-gatt.study.json", "{\n  \"name\": \"mine\"\n}\n");
    let declined = mirror(&sb, core(&study_def("ble-gatt", 2)), false, "no\n").await;
    assert!(declined.stderr.contains("- \"  \\\"name\\\": \\\"mine\\\"\""), "{}", declined.stderr);
    assert_eq!(read(&sb, "studies/ble-gatt.study.json"), "{\n  \"name\": \"mine\"\n}\n");

    let accepted = mirror(&sb, core(&study_def("ble-gatt", 2)), false, "yes\n").await;
    assert_eq!(serde_json::from_str::<Value>(&read(&sb, "studies/ble-gatt.study.json")).unwrap(), study_def("ble-gatt", 2));
    assert!(accepted.stderr.contains("write embarch/studies/ble-gatt.study.json"), "{}", accepted.stderr);
}

#[tokio::test]
async fn the_outbox_shows_a_diff_per_change_and_writes_nothing_without_a_typed_yes() {
    let sb = sandbox();
    put(&sb.repo, "embarch/atlas/measured.jsonl", "{\"a\":1}\n");
    put(&sb.exchange, "outbox/embarch/atlas/measured.jsonl", "{\"a\":1}\n{\"b\":2}\n");
    put(&sb.exchange, "outbox/embarch/topologies/pd-bench.json", "{\"name\":\"pd\"}");
    put(&sb.exchange, "outbox/embarch/notes.txt", "hello");
    put(&sb.exchange, "outbox/embarch/tests/suites/x/test.json", "{}");

    let none = mirror(&sb, core(&study_def("ble-gatt", 1)), true, "").await;
    assert!(none.stderr.contains("+ \"{\\\"b\\\":2}\""), "{}", none.stderr);
    assert!(none.stderr.contains("embarch/topologies/pd-bench.json"), "{}", none.stderr);
    assert_eq!(read(&sb, "atlas/measured.jsonl"), "{\"a\":1}\n");
    assert!(!exists(&sb, "topologies/pd-bench.json"));
    assert_eq!(none.code, Some(1));

    let yes = mirror(&sb, core(&study_def("ble-gatt", 1)), true, "yes\nyes\n").await;
    assert_eq!(read(&sb, "atlas/measured.jsonl"), "{\"a\":1}\n{\"b\":2}\n");
    assert_eq!(read(&sb, "topologies/pd-bench.json"), "{\"name\":\"pd\"}");
    let all = format!("{}{}", yes.stderr, yes.stdout);
    assert!(all.contains("notes.txt"), "{all}");
    assert!(all.contains("tests/suites/x/test.json"), "{all}");
    assert!(!exists(&sb, "notes.txt"));
}
