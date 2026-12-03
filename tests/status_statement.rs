//! `status` names the container statement `/status` carries (`embarch-api` decision 154).

mod support;

use serde_json::{json, Value};
use support::{Behavior, MockCore};

async fn status_text(statement: Option<Value>) -> (String, Value) {
    let mut body = json!({ "status": "ok", "probes": [] });
    if let Some(s) = statement {
        body["statement"] = s;
    }
    let mock = MockCore::start(Behavior::json_ok(body)).await;
    let dir = support::unique_dir("status-statement");
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("api.toml");
    std::fs::write(&cfg, format!("[core]\nbase_url = \"{}\"\ntoken = \"t\"\n", mock.base_url())).unwrap();
    let run = |json: bool| {
        let mut c = support::api_command(env!("CARGO_BIN_EXE_embarch-api"));
        c.arg("--config").arg(&cfg);
        if json {
            c.arg("--json");
        }
        c.arg("status").env("XDG_DATA_HOME", dir.join("data")).env("LOCALAPPDATA", dir.join("data"));
        tokio::task::spawn_blocking(move || c.output().unwrap())
    };
    let text = run(false).await.unwrap();
    let json_out = run(true).await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (String::from_utf8_lossy(&text.stdout).to_string(), serde_json::from_slice(&json_out.stdout).unwrap())
}

#[tokio::test]
async fn status_prints_the_stated_container_with_its_date() {
    let (text, json) = status_text(Some(json!({ "stated": true, "agent_in_container": true, "date": 1_764_720_000_000i64, "seq": 0 }))).await;
    assert!(text.contains("agent in a container: stated 2025-12-03"), "{text}");
    assert_eq!(json["statement_line"], "agent in a container: stated 2025-12-03");
}

#[tokio::test]
async fn status_says_no_container_stated_when_none_or_an_old_core() {
    let (text, json) = status_text(Some(json!({ "stated": false }))).await;
    assert!(text.contains("no container stated"), "{text}");
    assert_eq!(json["statement_line"], "no container stated");
    let (text, _) = status_text(None).await;
    assert!(text.contains("no container stated"), "{text}");
}
