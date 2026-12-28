//! The three capture calls round-tripped against the mock Core
//! (`tasks/api/143`, `embarch-core` decision 92): the request each puts on
//! the wire, a read that passes `next_offset` back, and Core's `404` / `409`
//! text surfacing unchanged. The mock is not a stateful Core, so replies are
//! scripted; what is under test is the client, not Core's offsets.

mod support;

use embarch_core_client::{CoreClient, CoreConfig};
use serde_json::json;
use support::{Behavior, MockCore};

fn client(mock: &MockCore) -> CoreClient {
    let cfg: CoreConfig = serde_json::from_value(json!({ "token": "t", "base_url": mock.base_url() })).unwrap();
    CoreClient::new(&cfg).unwrap()
}

fn reply(state: &str, text: &str, offset: u64, next: u64) -> serde_json::Value {
    json!({
        "id": "cap-1", "signal": "console", "port": "COM9", "baud": 115200, "state": state,
        "running": state == "running" || state == "reopening", "offset": offset, "next_offset": next,
        "total_bytes": next, "text": text, "elapsed_ms": 1200,
        "gaps": [{ "offset": 3, "lost_at_ms": 100, "reopened_at_ms": 400 }],
    })
}

#[tokio::test]
async fn start_sends_the_caps_and_parses_the_reply() {
    let mock = MockCore::start(Behavior::json_ok(reply("running", "", 0, 0))).await;
    let r = client(&mock).signal_capture_start("console", Some(30), None).await.unwrap();
    assert_eq!((r.id.as_str(), r.state.as_str(), r.running), ("cap-1", "running", true));
    let req = &mock.requests()[0];
    assert_eq!(req.route(), ("POST".to_string(), "/signals/console/capture".to_string()));
    assert_eq!(serde_json::from_str::<serde_json::Value>(&req.body_text()).unwrap(), json!({ "max_s": 30 }));
}

#[tokio::test]
async fn a_read_that_passes_next_offset_back_asks_only_for_what_is_new() {
    let mock = MockCore::start(Behavior::Sequence(vec![
        Behavior::json_ok(reply("running", "hello", 0, 5)),
        Behavior::json_ok(reply("running", " world", 5, 11)),
    ]))
    .await;
    let c = client(&mock);
    let first = c.signal_capture_read("console", None, None, None).await.unwrap();
    assert_eq!((first.text.as_str(), first.next_offset), ("hello", 5));
    let second = c.signal_capture_read("console", Some(first.next_offset), Some(100), Some("cap-1")).await.unwrap();
    assert_eq!(second.text, " world");
    assert_eq!(second.gaps[0].reopened_at_ms, Some(400));
    let reqs = mock.requests();
    assert_eq!(reqs[0].target, "/signals/console/capture");
    assert_eq!(reqs[1].target, "/signals/console/capture?after=5&limit=100&id=cap-1");
}

#[tokio::test]
async fn stop_is_a_delete_with_the_final_state() {
    let mock = MockCore::start(Behavior::json_ok(reply("stopped", "tail", 11, 15))).await;
    let r = client(&mock).signal_capture_stop("console", Some(11), None, None).await.unwrap();
    assert_eq!((r.state.as_str(), r.running, r.text.as_str()), ("stopped", false, "tail"));
    let req = &mock.requests()[0];
    assert_eq!((req.method.as_str(), req.target.as_str()), ("DELETE", "/signals/console/capture?after=11"));
}

#[tokio::test]
async fn a_409_on_start_surfaces_core_s_text() {
    let mock = MockCore::start(Behavior::plain_text_error(409, "Conflict", "signal console already has a running capture cap-0")).await;
    let e = client(&mock).signal_capture_start("console", None, None).await.unwrap_err();
    let t = format!("{e:#}");
    assert!(t.contains("409") && t.contains("already has a running capture cap-0"), "{t}");
}

#[tokio::test]
async fn a_404_on_read_and_stop_surfaces_core_s_text() {
    let mock = MockCore::start(Behavior::plain_text_error(404, "Not Found", "no capture on console")).await;
    let c = client(&mock);
    for e in [
        c.signal_capture_read("console", None, None, None).await.unwrap_err(),
        c.signal_capture_stop("console", None, None, None).await.unwrap_err(),
    ] {
        let t = format!("{e:#}");
        assert!(t.contains("404") && t.contains("no capture on console"), "{t}");
    }
}

fn raw_reply(id: &str, bytes: &str, offset: u64, total: u64) -> Behavior {
    Behavior::ReplyWithHeaders {
        status: 200,
        reason: "OK".to_string(),
        content_type: "application/octet-stream".to_string(),
        body: bytes.to_string(),
        headers: vec![
            ("x-embarch-capture-id".to_string(), id.to_string()),
            ("x-embarch-capture-state".to_string(), "lease_ended".to_string()),
            ("x-embarch-capture-offset".to_string(), offset.to_string()),
            ("x-embarch-capture-next-offset".to_string(), (offset + bytes.len() as u64).to_string()),
            ("x-embarch-capture-total-bytes".to_string(), total.to_string()),
        ],
    }
}

fn lines_reply(entries: serde_json::Value, next: u64, dropped: u64) -> serde_json::Value {
    let mut r = reply("lease_ended", "", 0, next);
    r["running"] = json!(false);
    r["started_utc_ms"] = json!(1_798_416_721_000u64);
    r["entries"] = entries;
    r["dropped"] = json!(dropped);
    r["until_lease_end"] = json!(true);
    r["end_reason"] = json!("the lease held by 's' was released");
    r
}

#[tokio::test]
async fn until_lease_end_asks_for_it_and_refuses_a_core_that_ignored_it() {
    let mut leased = reply("running", "", 0, 0);
    leased["until_lease_end"] = json!(true);
    let mock = MockCore::start(Behavior::json_ok(leased)).await;
    let r = client(&mock).signal_capture_start_until_lease_end("console", None).await.unwrap();
    assert_eq!(r.until_lease_end, Some(true));
    let req = &mock.requests()[0];
    assert_eq!(serde_json::from_str::<serde_json::Value>(&req.body_text()).unwrap(), json!({ "until_lease_end": true }));

    let old = MockCore::start(Behavior::json_ok(reply("running", "", 0, 0))).await;
    let e = client(&old).signal_capture_start_until_lease_end("console", Some(4096)).await.unwrap_err();
    assert!(format!("{e:#}").contains("predates until_lease_end"), "{e:#}");
    let reqs = old.requests();
    assert_eq!(serde_json::from_str::<serde_json::Value>(&reqs[0].body_text()).unwrap(), json!({ "max_bytes": 4096, "until_lease_end": true }));
    assert_eq!((reqs[1].method.as_str(), reqs[1].target.as_str()), ("DELETE", "/signals/console/capture?limit=0&id=cap-1"));
}

#[tokio::test]
async fn a_lines_read_sends_the_filters_and_parses_the_entries() {
    let entries = json!([{ "t": "2026-12-28T00:12:01.123Z", "offset": 0, "text": "<inf> a: up" }]);
    let mock = MockCore::start(Behavior::json_ok(lines_reply(entries, 12, 3))).await;
    let q = embarch_core_client::CaptureLineQuery { clean: true, prompt: None, include: Some("<(inf|err)>".into()), exclude: Some("noisy".into()) };
    let r = client(&mock).signal_capture_read_lines("console", Some(5), None, Some("cap-1"), &q).await.unwrap();
    assert_eq!(r.entries.unwrap()[0].text, "<inf> a: up");
    assert_eq!(r.dropped, Some(3));
    assert_eq!(mock.requests()[0].target, "/signals/console/capture?after=5&id=cap-1&format=lines&clean=true&include=%3C%28inf%7Cerr%29%3E&exclude=noisy");

    let old = MockCore::start(Behavior::json_ok(reply("running", "text", 0, 4))).await;
    let e = client(&old).signal_capture_read_lines("console", None, None, None, &q).await.unwrap_err();
    assert!(format!("{e:#}").contains("predates format=lines"), "{e:#}");
}

#[tokio::test]
async fn a_raw_read_returns_the_bytes_and_core_s_offsets() {
    let mock = MockCore::start(raw_reply("cap-1", "boot\x1b[0m", 4, 20)).await;
    let r = client(&mock).signal_capture_read_raw("console", Some(4), Some(8), Some("cap-1")).await.unwrap();
    assert_eq!((r.id.as_str(), r.offset, r.next_offset, r.total_bytes), ("cap-1", 4, 12, 20));
    assert_eq!(r.bytes, b"boot\x1b[0m");
    assert_eq!(mock.requests()[0].target, "/signals/console/capture?after=4&limit=8&id=cap-1&format=raw");
    let old = MockCore::start(Behavior::json_ok(reply("running", "text", 0, 4))).await;
    let e = client(&old).signal_capture_read_raw("console", None, None, None).await.unwrap_err();
    assert!(format!("{e:#}").contains("predates format=raw"), "{e:#}");
}

#[tokio::test]
async fn an_export_writes_the_raw_bytes_and_the_timestamped_lines() {
    let entries = json!([
        { "t": "2026-12-28T00:12:01.123Z", "offset": 0, "text": "<inf> a: up" },
        { "t": "2026-12-28T00:12:02.000Z", "offset": 18, "text": "<err> b: down" },
    ]);
    let mut head = lines_reply(json!([]), 0, 0);
    head.as_object_mut().unwrap().remove("entries");
    let mock = MockCore::start(Behavior::Sequence(vec![
        Behavior::json_ok(head),
        raw_reply("cap-1", "<inf> a: up\r\nuart:~$ <err> b: down\r\n", 0, 36),
        Behavior::json_ok(lines_reply(entries, 36, 1)),
    ]))
    .await;
    let dir = std::env::temp_dir().join(format!("embarch-capture-export-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let req = embarch_api::capture_export::Request {
        signal: "console",
        id: None,
        dir: &dir,
        lines: embarch_api::capture_export::line_query(true, true, None, None, None).unwrap(),
        follow: None,
    };
    let o = embarch_api::capture_export::run(&client(&mock), &req).await.unwrap();
    assert_eq!((o.capture_id.as_str(), o.raw_bytes, o.lines_written, o.lines_dropped, o.running), ("cap-1", 36, 2, 1, false));
    assert_eq!(o.raw_path, dir.join("console-1798416721000-cap-1.raw"));
    assert_eq!(std::fs::read(&o.raw_path).unwrap(), b"<inf> a: up\r\nuart:~$ <err> b: down\r\n");
    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&o.lines_path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines[1], json!({ "t": "2026-12-28T00:12:02.000Z", "offset": 18, "text": "<err> b: down" }));
    let targets: Vec<String> = mock.requests().iter().map(|r| r.target.clone()).collect();
    assert_eq!(targets, [
        "/signals/console/capture?after=0&limit=0",
        "/signals/console/capture?after=0&limit=4194304&id=cap-1&format=raw",
        "/signals/console/capture?after=0&limit=4194304&id=cap-1&format=lines&clean=true",
    ]);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_stop_with_keep_checks_core_honours_keep_then_asks_for_it() {
    let mut current = reply("running", "", 0, 15);
    current["until_lease_end"] = json!(true);
    let mock = MockCore::start(Behavior::Sequence(vec![Behavior::json_ok(current), Behavior::json_ok(reply("stopped", "", 0, 15))])).await;
    client(&mock).signal_capture_stop_keep("console", None).await.unwrap();
    let reqs: Vec<(String, String)> = mock.requests().iter().map(|r| (r.method.clone(), r.target.clone())).collect();
    assert_eq!(reqs, [
        ("GET".to_string(), "/signals/console/capture?limit=0".to_string()),
        ("DELETE".to_string(), "/signals/console/capture?limit=0&id=cap-1&keep=true".to_string()),
    ]);
}

#[tokio::test]
async fn a_stop_with_export_on_an_older_core_stops_nothing_and_says_why() {
    let old = MockCore::start(Behavior::json_ok(reply("running", "boot\n", 0, 5))).await;
    let dir = std::env::temp_dir().join(format!("embarch-capture-old-core-{}", std::process::id()));
    let lines = embarch_api::capture_export::line_query(true, false, None, None, None).unwrap();
    let e = match embarch_api::capture_export::stop_and_export(&client(&old), "console", None, None, None, &dir, lines).await {
        Ok(_) => panic!("an older Core must not be stopped for an export"),
        Err(e) => format!("{e:#}"),
    };
    assert!(e.contains("predates DELETE keep=true") && e.contains("nothing was stopped"), "{e}");
    assert!(old.requests().iter().all(|r| r.method == "GET"), "no DELETE reached the older Core");
    assert!(!dir.exists());
}
