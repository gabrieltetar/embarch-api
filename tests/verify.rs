//! M1.11, `verify` (`embarch-api` decisions 118 to 121): a zip `publish` wrote
//! against a mock Core is re-signed with a real Ed25519 key (the mock cannot
//! sign, and `verify` needs a manifest naming embarch-api's hashes), then
//! checked, and tampered one way at a time.
#![cfg(feature = "pdf")]

mod support;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use ed25519_dalek::{Signer, SigningKey};
use embarch_api::publish::{self, PublishRequest};
use embarch_api::verify::{self, Options, Report, Status};
use embarch_core_client::{CoreClient, CoreConfig};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use support::{Behavior, MockCore};

const RUN: &str = "0123456789abcdef0123456789abcdef";
const NOW: i64 = 1_763_700_000;
const NOTE: &str = "the person said: ok";
const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const CSV: &str = "t_s,value,core_rx_utc_ms\n0,1.0,1000\n0.01,3.0,1010\n";

fn sha(b: &[u8]) -> String {
    Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn pub_hex(k: &SigningKey) -> String {
    k.verifying_key().as_bytes().iter().map(|x| format!("{x:02x}")).collect()
}

fn envelope(k: &SigningKey, statement: &Value) -> String {
    let payload = serde_json::to_vec(statement).unwrap();
    let ty = "application/vnd.in-toto+json";
    let mut signed = format!("DSSEv1 {} {} {} ", ty.len(), ty, payload.len()).into_bytes();
    signed.extend_from_slice(&payload);
    let b64 = base64::engine::general_purpose::STANDARD;
    json!({ "payloadType": ty, "payload": b64.encode(&payload),
            "signatures": [{ "keyid": sha(k.verifying_key().as_bytes()), "sig": b64.encode(k.sign(&signed).to_bytes()) }] })
    .to_string()
}

fn subjects(files: &BTreeMap<String, String>) -> Vec<Value> {
    files.iter().map(|(n, b)| json!({ "name": n, "digest": { "sha256": sha(b.as_bytes()) } })).collect()
}

fn log_line(entry: Value) -> (String, String) {
    let hash = sha(&serde_json::to_vec(&entry).unwrap());
    (json!({ "entry": entry, "hash": hash }).to_string(), hash)
}

/// Core's run files, signed by `k`, with a run log of two entries. The manifest
/// is the placeholder `publish` is served; `resign` replaces it.
fn core_files(k: &SigningKey) -> BTreeMap<String, String> {
    core_files_with(k, false)
}

/// Three invented call-log entries after two earlier ones (seq 2 to 4), hash-chained
/// from `before`, the hash of the entry at seq 1.
fn call_entries(before: &str) -> Vec<(String, String)> {
    let mut prev = before.to_string();
    let mut out = Vec::new();
    for seq in 2..5u64 {
        let (line, hash) = log_line(json!({ "type": "call", "method": "POST", "route": "/live/flash", "status": 200,
            "prev": prev, "seq": seq }));
        prev = hash.clone();
        out.push((line, hash));
    }
    out
}

const CALL_BEFORE: &str = "1111111111111111111111111111111111111111111111111111111111111111";

/// A call-log segment's bytes: the header, then the lines.
fn call_segment(entries: &[(String, String)], prev: &str, head: &str, first: u64, last: u64) -> String {
    let header = json!({ "call_log_segment": { "prev": prev, "head": head, "first_seq": first, "last_seq": last } });
    let mut out = format!("{header}\n");
    for (l, _) in entries {
        out.push_str(&format!("{l}\n"));
    }
    out
}

/// `core_files`, with `calls`: the signed record names a call-log range (seq 2
/// to 4 of a log five long) and a citation of the entry at seq 3, and the zip
/// holds the segment.
fn core_files_with(k: &SigningKey, calls: bool) -> BTreeMap<String, String> {
    core_files_full(k, calls, false)
}

/// With `host`, the steps are the study's own and the records carry what Core records (list,
/// index, the reply, the flags, the parsed number), and `measurements.json` holds the parse.
fn core_files_full(k: &SigningKey, calls: bool, host: bool) -> BTreeMap<String, String> {
    core_files_inner(k, calls, host, None)
}

/// With `release`, the record carries `observed.mode` and `observed.release` and the report-data the newer attestation.
fn core_files_inner(k: &SigningKey, calls: bool, host: bool, release: Option<(&str, Value)>) -> BTreeMap<String, String> {
    core_files_attested(k, calls, host, release, None)
}

struct Attest {
    person: bool,
    statement: Option<Value>,
    changed: Option<Vec<u64>>,
    before_run: Option<bool>,
    after_run: Option<bool>,
    label: &'static str,
}

fn statement_entry(agent_in_container: bool) -> Value {
    json!({ "type": "statement", "agent_in_container": agent_in_container, "text_sha256": "ab".repeat(32), "scope": "person", "at_utc_ms": 5 })
}

fn core_files_attested(k: &SigningKey, calls: bool, host: bool, release: Option<(&str, Value)>, attest: Option<&Attest>) -> BTreeMap<String, String> {
    let mut f = BTreeMap::new();
    let mut study = json!({
        "name": "GATT rate / loss",
        "streams": [{ "id": 0, "name": "rate", "encoding": { "Samples": { "unit": "Volts" } } }],
        "measurements": [{ "name": "avg", "reducer": "mean", "tap": 0 }],
    });
    let mut steps = json!([
        { "step_name": "connect", "outcome": "Pass", "started_utc_ms": 1000, "ended_utc_ms": 2000 },
        { "step_name": "read", "outcome": { "Fail": { "reason": "no reply" } } },
    ]);
    if host {
        study["steps"] = json!([
            { "name": "connect", "timeout_ms": 1000, "action": { "Exchange": { "signal": "console", "line": "vbus", "until": "OK",
                "refused_on": "ERR", "parse": { "name": "vbus", "pattern": "vbus: (\\S+) mV", "unit": "mV" } } } },
            { "name": "read", "timeout_ms": 1000, "action": { "Exchange": { "signal": "console", "line": "go", "until": "DONE",
                "refused_on": "ERR" } } },
        ]);
        steps = json!([
            { "step_name": "connect", "outcome": "Pass", "started_utc_ms": 1000, "ended_utc_ms": 2000, "list": "Steps", "index": 0,
              "reply": "vbus: 5012 mV\nOK\n", "reply_truncated": false, "reply_bytes": 17, "until_seen": true, "port_lost": false,
              "parsed": { "name": "vbus", "value": 5012.0 } },
            { "step_name": "read", "outcome": { "Fail": { "reason": "refused: the reply holds the refusal marker" } }, "list": "Steps",
              "index": 1, "reply": "ERR nope\n", "reply_truncated": false, "reply_bytes": 9, "until_seen": false, "port_lost": false },
        ]);
    }
    f.insert("study.json".into(), study.to_string());
    f.insert("events.json".into(), json!({ "study_name": "GATT rate / loss", "provenance": "declared by the study", "steps": steps }).to_string());
    f.insert("streams/rate.bin".into(), "raw-bytes".into());
    f.insert("streams/rate.csv".into(), CSV.into());
    let mut ms = json!({
        "schema": 1, "run_id": RUN, "behaviours": { "mean": 1 },
        "measurements": [{ "name": "avg", "value": 2.0, "unit": "V", "at_utc_ms": 1010,
            "source": { "file": "streams/rate.csv", "rows": [0, 1] }, "by": "bench", "instrument": null,
            "bench_image": "unverified",
            "method": { "kind": "reducer", "name": "mean", "behaviour": 1, "window": {} },
            "resolution": null, "uncertainty": null, "u_source": "undeclared", "declared_by": [], "incomplete": [] }],
    });
    if host {
        ms["measurements"].as_array_mut().unwrap().push(json!({ "name": "vbus", "value": 5012.0, "unit": "mV", "at_utc_ms": 1500,
            "source": { "file": "events.json", "step": "connect" }, "by": "dut", "instrument": null, "bench_image": "unverified",
            "method": { "kind": "parse", "pattern": "vbus: (\\S+) mV" }, "resolution": null, "uncertainty": null,
            "u_source": "undeclared", "declared_by": [], "incomplete": [] }));
    }
    f.insert("measurements.json".into(), ms.to_string());
    let entries = call_entries(CALL_BEFORE);
    let mut record = json!({ "_type": "https://in-toto.io/Statement/v1", "subject": subjects(&f),
        "predicateType": "urn:embarch:predicate:study-run:v1",
        "predicate": { "schema": 1, "study_id": RUN, "observed": { "behaviours": { "mean": 1 },
            "image_status": "unverified", "declarations": { "witnessed_since_utc_ms": 0, "entries": [] } } } });
    if calls {
        record["predicate"]["observed"]["call_log"] = json!({ "prev": CALL_BEFORE, "head": entries[2].1, "length": 5,
            "first_seq": 2, "last_seq": 4, "cites": [{ "seq": 3, "hash": entries[1].1 }] });
        f.insert("call-log-segment.jsonl".into(), call_segment(&entries, CALL_BEFORE, &entries[2].1, 2, 4));
    }
    if let Some((mode, rel)) = &release {
        record["predicate"]["observed"]["mode"] = json!(mode);
        record["predicate"]["observed"]["release"] = rel.clone();
    }
    if let Some(a) = attest {
        let o = &mut record["predicate"]["observed"];
        if let Some(st) = &a.statement {
            o["statement"] = st.clone();
        }
        if let Some(ch) = &a.changed {
            o["changed_during_run"] = json!(ch);
        }
        if a.person {
            o["declarations"]["entries"] = json!([{ "what": "role", "name": "dut", "scope": "person", "at_utc_ms": 1 }]);
        }
    }
    f.insert("record.dsse.json".into(), envelope(k, &record));

    let mut log_entries: Vec<Value> = Vec::new();
    if let Some(a) = attest.and_then(|a| a.before_run) {
        log_entries.push(statement_entry(a));
    }
    log_entries.push(json!({ "type": "run", "study_id": RUN, "kind": "device", "status": "completed",
        "clean": false, "record_sha256": sha(f["record.dsse.json"].as_bytes()), "go_by": "agent",
        "captures": [{ "name": "rate.bin", "sha256": sha(b"raw-bytes") }, { "name": "rate.csv", "sha256": sha(CSV.as_bytes()) }] }));
    log_entries.push(json!({ "type": "adopted", "study_id": RUN, "kind": "note",
        "name": "notes/operator-notes.txt", "text_sha256": sha(NOTE.as_bytes()), "scope": "agent", "at_utc_ms": 1 }));
    if let Some(a) = attest.and_then(|a| a.after_run) {
        log_entries.push(statement_entry(a));
    }
    let mut segment = String::new();
    let mut prev = GENESIS.to_string();
    for (seq, mut e) in log_entries.into_iter().enumerate() {
        e["prev"] = json!(prev);
        e["seq"] = json!(seq);
        let (line, hash) = log_line(e);
        segment.push_str(&format!("{line}\n"));
        prev = hash;
    }
    f.insert("run-log-segment.jsonl".into(), segment);

    let rd = json!({
        "schema": 1, "study_id": RUN, "kind": "device", "revision": 1, "run_status": "step_failed",
        "steps": { "total": 2, "pass": 1, "fail": 1, "timed_out": 0, "other": 0 },
        "subject": { "study_name": "GATT rate / loss", "provenance": "declared by the study" },
        "attestation": { "label": "agent-scoped only", "core_attested": false, "reason": "x" },
        "go_by": "agent", "published_by": "agent",
        "adopted": [{ "kind": "note", "name": "notes/operator-notes.txt", "text_sha256": sha(NOTE.as_bytes()),
                      "scope": "agent", "attribution": "relayed by the agent", "at_utc_ms": 1 }],
        "observed": { "image_status": "unverified", "declarations": { "witnessed_since_utc_ms": 0, "entries": [] } },
        "claimed": { "build": null }, "core": { "version": "0.0.0", "keyid": sha(k.verifying_key().as_bytes()) },
        "record_sha256": sha(f["record.dsse.json"].as_bytes()),
    });
    let mut rd = rd;
    if let Some((mode, rel)) = &release {
        rd["attestation"] = json!({ "label": "agent-scoped only", "core_mode": mode, "release": rel, "reason": "x" });
    }
    if let Some(a) = attest {
        rd["attestation"]["label"] = json!(a.label);
        if let Some(st) = &a.statement {
            rd["attestation"]["statement"] = if st.is_null() { Value::Null } else { json!({ "agent_in_container": st["agent_in_container"], "date": st["date"] }) };
        }
        if a.person {
            rd["observed"]["declarations"]["entries"] = json!([{ "what": "role", "name": "dut", "scope": "person", "at_utc_ms": 1 }]);
        }
    }
    if calls {
        rd["observed"]["call_log"] = json!({ "head": entries[2].1, "first_seq": 2, "last_seq": 4, "count": 3 });
    }
    f.insert("report-data.json".into(), rd.to_string());
    let st = json!({ "_type": "https://in-toto.io/Statement/v1",
        "subject": [{ "name": "report-data.json", "digest": { "sha256": sha(rd.to_string().as_bytes()) } }],
        "predicateType": "urn:embarch:predicate:report-data:v1", "predicate": rd });
    f.insert("report-data.dsse.json".into(), envelope(k, &st));
    f
}

fn manifest_for(k: &SigningKey, core: &BTreeMap<String, String>, api: &[(String, String)]) -> String {
    let log = &core["run-log-segment.jsonl"];
    let head = serde_json::from_str::<Value>(log.lines().last().unwrap()).unwrap()["hash"].clone();
    let listed: Vec<Value> = api.iter().map(|(n, h)| json!({ "name": n, "sha256": h })).collect();
    let statement = json!({ "_type": "https://in-toto.io/Statement/v1", "subject": subjects(core),
        "predicateType": "urn:embarch:predicate:publish-manifest:v1",
        "predicate": { "schema": 1, "study_id": RUN, "revision": 1, "supersedes": null, "published_by": "agent",
            "published_utc_ms": 1, "core": { "version": "0.0.0" }, "run_log": { "head": head, "length": log.lines().count() },
            "record_sha256": sha(core["record.dsse.json"].as_bytes()),
            "report_data_sha256": sha(core["report-data.json"].as_bytes()), "embarch_api_files": listed } });
    envelope(k, &statement)
}

fn ok_text(b: &str) -> Behavior {
    Behavior::Reply { status: 200, reason: "OK".into(), content_type: "application/octet-stream".into(), body: b.into() }
}

fn router(files: &BTreeMap<String, String>, placeholder_manifest: &str) -> Behavior {
    let rd = &files["report-data.json"];
    let mut routes: Vec<(String, Behavior)> = vec![
        ("/adopt".into(), Behavior::json_ok(json!({ "entry": {}, "hash": "h" }))),
        ("/report-data".into(), Behavior::json_ok(json!({ "revision": 1, "report_data_sha256": sha(rd.as_bytes()),
            "keyid": "k", "report_data": serde_json::from_str::<Value>(rd).unwrap() }))),
        ("/publish".into(), Behavior::json_ok(json!({ "revision": 1, "entry": {}, "keyid": "k" }))),
        ("/streams".into(), Behavior::json_ok(json!({ "streams": [{ "id": 0, "name": "rate", "encoding": "Raw", "rendered": true }] }))),
        ("/stream/rate".into(), ok_text(CSV)),
        ("/steps".into(), Behavior::json_ok(json!({ "study_name": "GATT rate / loss", "timed": true, "steps": [
            { "index": 0, "step_name": "connect", "outcome": "Pass", "started_utc_ms": 1000, "ended_utc_ms": 2000 },
            { "index": 1, "step_name": "read", "outcome": "Fail", "reason": "no reply" } ] }))),
        ("/files/manifest.dsse.json".into(), ok_text(placeholder_manifest)),
    ];
    for (n, b) in files {
        routes.push((format!("/files/{n}"), ok_text(b)));
    }
    Behavior::Router { routes, otherwise: Box::new(Behavior::plain_text_error(404, "Not Found", "no such route in the mock")) }
}

fn unzip(path: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut z = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    let mut out = BTreeMap::new();
    for i in 0..z.len() {
        let mut f = z.by_index(i).unwrap();
        let mut b = Vec::new();
        f.read_to_end(&mut b).unwrap();
        out.insert(f.name().unwrap().to_string(), b);
    }
    out
}

fn write_zip(path: &Path, files: &BTreeMap<String, Vec<u8>>) {
    let mut w = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (n, b) in files {
        w.start_file(n.as_str(), zip::write::SimpleFileOptions::default()).unwrap();
        w.write_all(b).unwrap();
    }
    w.finish().unwrap();
}

fn tmp(tag: &str) -> PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let d = std::env::temp_dir().join(format!("embarch-verify-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A zip `publish` wrote, its manifest then signed over the hashes of the
/// embarch-api files it holds. Returns the files.
async fn published(k: &SigningKey) -> BTreeMap<String, Vec<u8>> {
    published_with(k, None).await
}

/// The same, for a Study that brings its own `report.typ`.
async fn published_with(k: &SigningKey, report: Option<&str>) -> BTreeMap<String, Vec<u8>> {
    published_full(k, report, false).await
}

/// The same, with the signed record naming a call-log range and the zip holding its segment.
async fn published_full(k: &SigningKey, report: Option<&str>, calls: bool) -> BTreeMap<String, Vec<u8>> {
    published_from(k, report, core_files_with(k, calls)).await
}

async fn published_from(k: &SigningKey, report: Option<&str>, core: BTreeMap<String, String>) -> BTreeMap<String, Vec<u8>> {
    let mock = MockCore::start(router(&core, &manifest_for(k, &core, &[]))).await;
    let cfg: CoreConfig = serde_json::from_value(json!({ "token": "t", "base_url": mock.base_url() })).unwrap();
    let dir = tmp("pub");
    let report_path = dir.join("report-src.typ");
    if let Some(src) = report {
        std::fs::write(&report_path, src).unwrap();
    }
    let out = publish::run(
        &CoreClient::new(&cfg).unwrap(),
        Some(&dir),
        &PublishRequest { run_id: RUN, notes: Some(NOTE), report_typ: report.map(|_| report_path.as_path()), prose: &[] },
        NOW,
    )
    .await
    .unwrap();
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    let mut files = unzip(&out.zip);
    let api: Vec<(String, String)> =
        files.iter().filter(|(n, _)| !core.contains_key(*n) && *n != "manifest.dsse.json").map(|(n, b)| (n.clone(), sha(b))).collect();
    files.insert("manifest.dsse.json".into(), manifest_for(k, &core, &api).into_bytes());
    files
}

fn check(files: &BTreeMap<String, Vec<u8>>, tag: &str, public_key: &str, attested: Option<&str>) -> Report {
    let path = tmp(tag).join("z.zip");
    write_zip(&path, files);
    verify::run(&path, &Options { public_key_hex: public_key, attested_fingerprint: attested, file_fingerprint: None }).unwrap()
}

fn status(r: &Report, id: u8) -> Status {
    r.checks.iter().find(|c| c.id == id).unwrap().status
}

#[tokio::test]
async fn a_published_zip_verifies_and_a_tampered_copy_fails_the_check_that_names_it() {
    let k = key(7);
    let files = published(&k).await;
    let fp = sha(k.verifying_key().as_bytes());

    // The untampered zip, unattested then attested.
    let r = check(&files, "ok", &pub_hex(&k), None);
    assert!(r.ok(), "{}", r.to_text());
    for id in [0, 1, 5, 6, 7, 8, 9] {
        assert_eq!(status(&r, id), Status::Pass, "check {id}\n{}", r.to_text());
    }
    assert_ne!(status(&r, 4), Status::Fail, "{}", r.to_text());
    assert_eq!(status(&r, 2), Status::Partial, "step outcomes are not re-evaluated");
    assert_eq!(status(&r, 3), Status::NotApplicable);
    assert!(!r.complete());
    assert!(!r.attested && r.to_text().contains("origin unattested") && r.to_text().contains("integrity only"));
    assert!(r.to_text().contains("recomputes to 2.0"), "{}", r.to_text());
    assert!(r.produced_by.is_some());
    assert!(check(&files, "att", &pub_hex(&k), Some(&fp)).attested);

    // A key that is not the signer's.
    let r = check(&files, "key", &pub_hex(&key(9)), None);
    assert_eq!(status(&r, 0), Status::Fail);
    assert!(!r.ok());

    // A changed number in measurements.json.
    let mut f = files.clone();
    let m = String::from_utf8(f["measurements.json"].clone()).unwrap().replace("2.0", "2.5");
    f.insert("measurements.json".into(), m.into_bytes());
    let r = check(&f, "num", &pub_hex(&k), None);
    assert!(!r.ok());
    assert_eq!(status(&r, 1), Status::Fail);
    assert_eq!(status(&r, 2), Status::Fail);

    // A forged attestation label.
    let mut f = files.clone();
    let rd = String::from_utf8(f["report-data.json"].clone()).unwrap().replace("agent-scoped only", "passkey");
    f.insert("report-data.json".into(), rd.into_bytes());
    let r = check(&f, "label", &pub_hex(&k), None);
    assert_eq!(status(&r, 5), Status::Fail, "{}", r.to_text());

    // An edited note, and an edited prose file nobody adopted.
    let mut f = files.clone();
    f.insert("notes/operator-notes.txt".into(), b"the person said: no".to_vec());
    let r = check(&f, "note", &pub_hex(&k), None);
    assert_eq!(status(&r, 5), Status::Fail, "{}", r.to_text());
    let mut f = files.clone();
    f.insert("prose/extra.md".into(), b"hello".to_vec());
    assert_eq!(status(&check(&f, "prose", &pub_hex(&k), None), 5), Status::Fail);

    // A dropped run-log entry.
    let mut f = files.clone();
    let seg = String::from_utf8(f["run-log-segment.jsonl"].clone()).unwrap();
    let kept: String = seg.lines().take(1).map(|l| format!("{l}\n")).collect();
    f.insert("run-log-segment.jsonl".into(), kept.into_bytes());
    let r = check(&f, "log", &pub_hex(&k), None);
    assert_eq!(status(&r, 8), Status::Fail, "{}", r.to_text());
}

const STUDY_REPORT: &str = "#import \"@embarch/report:0.1.0\": minmax-plot, m\n= Report\nThe mean was #m(\"avg\", path(\"measurements.json\")).\n\n#minmax-plot(path(\"streams/rate.csv\"), x: \"t_s\", y: \"value\", bins: 50)\n";

/// The manifest signed again over the files as they now stand, so a tampered
/// embarch-api file is caught by the check that names it, not by check 1.
fn resign(k: &SigningKey, files: &mut BTreeMap<String, Vec<u8>>) {
    let core = core_files(k);
    let api: Vec<(String, String)> =
        files.iter().filter(|(n, _)| !core.contains_key(*n) && *n != "manifest.dsse.json").map(|(n, b)| (n.clone(), sha(b))).collect();
    files.insert("manifest.dsse.json".into(), manifest_for(k, &core, &api).into_bytes());
}

fn edit(files: &mut BTreeMap<String, Vec<u8>>, name: &str, from: &str, to: &str) {
    let text = String::from_utf8(files[name].clone()).unwrap();
    assert!(text.contains(from), "{name} has no {from:?}");
    files.insert(name.to_string(), text.replace(from, to).into_bytes());
}

#[tokio::test]
async fn a_study_zip_with_a_plot_passes_checks_4_6_and_9() {
    let k = key(7);
    let files = published_with(&k, Some(STUDY_REPORT)).await;
    let r = check(&files, "study-ok", &pub_hex(&k), None);
    assert!(r.ok(), "{}", r.to_text());
    for id in [6, 9] {
        assert_eq!(status(&r, id), Status::Pass, "check {id}\n{}", r.to_text());
    }
    assert!(r.to_text().contains("a plot of streams/rate.csv"), "{}", r.to_text());
    assert!(r.to_text().contains("axis tick derived") && !r.to_text().contains(", 0 an axis tick"), "ticks were read: {}", r.to_text());
    assert!(r.to_text().contains("a footer's page number") && !r.to_text().contains("0 a footer's"), "{}", r.to_text());
}

#[tokio::test]
async fn a_changed_number_in_the_pdf_fails_check_4() {
    let k = key(7);
    let mut files = published(&k).await;
    // The PDF of a report whose appendix prints 2.5 where the signed measurement says 2.0,
    // shipped beside the appendix.typ that says 2.0.
    let mut st = embarch_api::report_pdf::Staging::new().unwrap();
    st.stage_bytes("report.typ", &files["report.typ"]).unwrap();
    let appendix = String::from_utf8(files["appendix.typ"].clone()).unwrap();
    let forged = appendix.replace("2.0", "2.5");
    assert_ne!(appendix, forged, "the appendix prints the measurement");
    st.stage_bytes("appendix.typ", forged.as_bytes()).unwrap();
    let pdf = embarch_api::report_pdf::render_report(&st, &embarch_api::report_pdf::RenderOptions { ident: "x".into(), timestamp_unix: NOW }).unwrap();
    files.insert("report.pdf".into(), pdf);
    resign(&k, &mut files);
    let r = check(&files, "pdf-num", &pub_hex(&k), None);
    assert_eq!(status(&r, 4), Status::Fail, "{}", r.to_text());
    assert!(r.to_text().contains("2.5"), "{}", r.to_text());
    assert_eq!(status(&r, 1), Status::Pass, "{}", r.to_text());
}

#[tokio::test]
async fn a_picture_an_alias_or_a_package_off_the_list_fails_check_9() {
    let k = key(7);
    let files = published_with(&k, Some(STUDY_REPORT)).await;
    for (tag, from, to) in [
        ("image", "= Report", "= Report\n#image(\"logo.png\")"),
        ("alias", "#minmax-plot(path", "#let p = minmax-plot\n#p(path"),
        ("eval", "= Report", "= Report\n#eval(\"1\")"),
        ("unsigned", "streams/rate.csv", "mine.csv"),
    ] {
        let mut f = files.clone();
        edit(&mut f, "report.typ", from, to);
        resign(&k, &mut f);
        let r = check(&f, tag, &pub_hex(&k), None);
        assert_eq!(status(&r, 9), Status::Fail, "{tag}\n{}", r.to_text());
    }
    let mut f = files.clone();
    edit(&mut f, "typst-packages/embarch/report/0.1.0/lib.typ", "#let tick-target = 5", "#let tick-target = 6");
    resign(&k, &mut f);
    let r = check(&f, "pkg", &pub_hex(&k), None);
    assert_eq!(status(&r, 9), Status::Fail, "{}", r.to_text());
    assert!(r.to_text().contains("differs from the package file this build ships"), "{}", r.to_text());
}

#[tokio::test]
async fn a_report_data_that_disagrees_with_the_records_fails_check_6() {
    let k = key(7);
    let files = published(&k).await;
    // Core's own signature over report-data stays valid, so only the recompute can catch a record that says otherwise:
    // here the run log says the run was not clean and the report-data says it was.
    let mut f = files.clone();
    let seg = String::from_utf8(f["run-log-segment.jsonl"].clone()).unwrap();
    assert!(seg.contains("\"clean\":false"));
    let mut rd: Value = serde_json::from_slice(&f["report-data.json"]).unwrap();
    rd["steps"]["pass"] = json!(2);
    rd["steps"]["fail"] = json!(0);
    f.insert("report-data.json".into(), rd.to_string().into_bytes());
    let r = check(&f, "rd", &pub_hex(&k), None);
    assert_eq!(status(&r, 6), Status::Fail, "{}", r.to_text());
    assert!(r.to_text().contains("steps"), "{}", r.to_text());
}

fn check8_text(r: &Report) -> String {
    let c = r.checks.iter().find(|c| c.id == 8).unwrap();
    format!("{}\n{}", c.compared.join("\n"), c.problems.join("\n"))
}

/// A call-log segment's lines, as the zip holds it.
fn seg_lines(f: &BTreeMap<String, Vec<u8>>) -> Vec<String> {
    String::from_utf8(f["call-log-segment.jsonl"].clone()).unwrap().lines().map(str::to_string).collect()
}

fn put_seg(f: &mut BTreeMap<String, Vec<u8>>, lines: &[String]) {
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    f.insert("call-log-segment.jsonl".into(), text.into_bytes());
}

#[tokio::test]
async fn check_8_recomputes_the_call_log_segment_against_the_signed_range() {
    let k = key(7);
    let files = published_full(&k, None, true).await;
    assert!(files.contains_key("call-log-segment.jsonl"));

    let r = check(&files, "calls-ok", &pub_hex(&k), None);
    assert_eq!(status(&r, 8), Status::Pass, "{}", r.to_text());
    let t = check8_text(&r);
    assert!(t.contains("the call log: 3 entries, seq 2 to 4"), "{t}");
    assert!(t.contains("1 call-log entries the signed record cites"), "{t}");
    assert!(!t.contains("no call log"), "{t}");

    // An entry dropped from the middle.
    let mut f = files.clone();
    let mut l = seg_lines(&f);
    l.remove(2);
    put_seg(&mut f, &l);
    let r = check(&f, "calls-drop", &pub_hex(&k), None);
    assert_eq!(status(&r, 8), Status::Fail, "{}", r.to_text());
    assert!(check8_text(&r).contains("dropped or added"), "{}", check8_text(&r));

    // An entry altered.
    let mut f = files.clone();
    edit(&mut f, "call-log-segment.jsonl", "/live/flash", "/live/reset");
    let r = check(&f, "calls-alter", &pub_hex(&k), None);
    assert_eq!(status(&r, 8), Status::Fail, "{}", r.to_text());
    assert!(check8_text(&r).contains("altered"), "{}", check8_text(&r));

    // A segment from another run: a chain that is valid in itself, from another prev.
    let mut f = files.clone();
    let other = call_entries("2222222222222222222222222222222222222222222222222222222222222222");
    f.insert("call-log-segment.jsonl".into(), call_segment(&other, "2222222222222222222222222222222222222222222222222222222222222222", &other[2].1, 2, 4).into_bytes());
    let r = check(&f, "calls-other", &pub_hex(&k), None);
    assert_eq!(status(&r, 8), Status::Fail, "{}", r.to_text());
    assert!(check8_text(&r).contains("another run's"), "{}", check8_text(&r));

    // A header naming the signed range over entries that are another's.
    let mut f = files.clone();
    f.insert("call-log-segment.jsonl".into(), call_segment(&other, CALL_BEFORE, &other[2].1, 2, 4).into_bytes());
    let r = check(&f, "calls-forged-header", &pub_hex(&k), None);
    assert_eq!(status(&r, 8), Status::Fail, "{}", r.to_text());

    // A header that matches the record and a segment cut short at the end.
    let mut f = files.clone();
    let mut l = seg_lines(&f);
    l.pop();
    put_seg(&mut f, &l);
    assert_eq!(status(&check(&f, "calls-short", &pub_hex(&k), None), 8), Status::Fail);

    // The segment missing from a zip whose record names a range.
    let mut f = files.clone();
    f.remove("call-log-segment.jsonl");
    let r = check(&f, "calls-missing", &pub_hex(&k), None);
    assert_eq!(status(&r, 8), Status::Fail, "{}", r.to_text());

    // A citation of an entry the segment does not hold, and one whose hash differs.
    let sig = |cites: Value| {
        let mut core = core_files_with(&k, true);
        let rec: Value = serde_json::from_slice(
            &base64::engine::general_purpose::STANDARD
                .decode(serde_json::from_str::<Value>(&core["record.dsse.json"]).unwrap()["payload"].as_str().unwrap())
                .unwrap(),
        )
        .unwrap();
        let mut rec = rec;
        rec["predicate"]["observed"]["call_log"]["cites"] = cites;
        core.insert("record.dsse.json".into(), envelope(&k, &rec));
        core
    };
    for (tag, cites) in [("calls-cite-absent", json!([{ "seq": 9, "hash": "x" }])), ("calls-cite-hash", json!([{ "seq": 3, "hash": "x" }]))] {
        let core = sig(cites);
        let mut f: BTreeMap<String, Vec<u8>> = files.clone();
        f.insert("record.dsse.json".into(), core["record.dsse.json"].clone().into_bytes());
        let r = check(&f, tag, &pub_hex(&k), None);
        assert_eq!(status(&r, 8), Status::Fail, "{tag}\n{}", r.to_text());
        assert!(check8_text(&r).contains("cites call-log entry"), "{tag} {}", check8_text(&r));
    }
}

#[tokio::test]
async fn a_zip_with_no_call_log_segment_reads_no_call_log_and_is_not_failed() {
    let k = key(7);
    let files = published(&k).await;
    assert!(!files.contains_key("call-log-segment.jsonl"));
    let r = check(&files, "nocalls", &pub_hex(&k), None);
    assert_eq!(status(&r, 8), Status::Pass, "{}", r.to_text());
    assert!(check8_text(&r).contains("no call log"), "{}", check8_text(&r));

    // A segment in a zip whose record names no range is another run's.
    let mut f = files.clone();
    let e = call_entries(CALL_BEFORE);
    f.insert("call-log-segment.jsonl".into(), call_segment(&e, CALL_BEFORE, &e[2].1, 2, 4).into_bytes());
    assert_eq!(status(&check(&f, "nocalls-extra", &pub_hex(&k), None), 8), Status::Fail);
}

#[tokio::test]
async fn check_6_recomputes_the_call_log_claim_and_the_appendix_prints_it() {
    let k = key(7);
    let files = published_full(&k, None, true).await;
    let r = check(&files, "rd-calls-ok", &pub_hex(&k), None);
    assert_eq!(status(&r, 6), Status::Pass, "{}", r.to_text());

    let appendix = String::from_utf8(files["appendix.typ"].clone()).unwrap();
    let rd: Value = serde_json::from_slice(&files["report-data.json"]).unwrap();
    let head = rd["observed"]["call_log"]["head"].as_str().unwrap();
    assert!(appendix.contains(head) && appendix.contains("seq 2 to 4") && appendix.contains("Call log entries"), "{appendix}");
    assert!(appendix.contains("the calls made to Core") && appendix.contains("hardware reached without Core is not in it"), "{appendix}");
    assert!(!appendix.contains("no call log"), "{appendix}");

    // A changed count fails check 6, naming the field.
    let mut f = files.clone();
    let mut bad = rd.clone();
    bad["observed"]["call_log"]["count"] = json!(4);
    f.insert("report-data.json".into(), bad.to_string().into_bytes());
    let r = check(&f, "rd-calls-count", &pub_hex(&k), None);
    assert_eq!(status(&r, 6), Status::Fail, "{}", r.to_text());
    assert!(r.to_text().contains("observed.call_log"), "{}", r.to_text());

    // A record naming a range over a report-data with no field fails, naming it.
    let mut f = files.clone();
    let mut bad = rd.clone();
    bad["observed"].as_object_mut().unwrap().remove("call_log");
    f.insert("report-data.json".into(), bad.to_string().into_bytes());
    let r = check(&f, "rd-calls-missing", &pub_hex(&k), None);
    assert_eq!(status(&r, 6), Status::Fail, "{}", r.to_text());
    assert!(r.to_text().contains("observed.call_log"), "{}", r.to_text());

    // A field the record does not back fails too.
    let mut f = published(&k).await;
    let mut bad: Value = serde_json::from_slice(&f["report-data.json"]).unwrap();
    bad["observed"]["call_log"] = rd["observed"]["call_log"].clone();
    f.insert("report-data.json".into(), bad.to_string().into_bytes());
    let r = check(&f, "rd-calls-extra", &pub_hex(&k), None);
    assert_eq!(status(&r, 6), Status::Fail, "{}", r.to_text());

    // Milestone 1: no field, check 6 passes, the appendix says no call log.
    let m1 = published(&k).await;
    assert_eq!(status(&check(&m1, "rd-m1", &pub_hex(&k), None), 6), Status::Pass);
    let appendix = String::from_utf8(m1["appendix.typ"].clone()).unwrap();
    assert!(appendix.contains("no call log"), "{appendix}");
}

// ---- check 2: step outcomes and step-time numbers (EMB-374) ------------------

#[tokio::test]
async fn check_2_recomputes_step_outcomes_and_numbers_and_names_what_it_catches() {
    let k = key(7);
    let files = published_from(&k, None, core_files_full(&k, false, true)).await;
    let r = check(&files, "host-ok", &pub_hex(&k), None);
    assert_eq!(status(&r, 2), Status::Pass, "{}", r.to_text());
    assert!(r.to_text().contains("2 step outcomes re-evaluated") && r.to_text().contains("1 step numbers re-parsed"), "{}", r.to_text());

    // One reply byte changed so the refusal marker vanishes: the recorded Fail no longer follows.
    let mut f = files.clone();
    edit(&mut f, "events.json", "ERR nope", "ERX nope");
    let r = check(&f, "host-marker", &pub_hex(&k), None);
    assert_eq!(status(&r, 2), Status::Fail, "{}", r.to_text());
    assert!(r.to_text().contains("step read: its recorded reply recomputes to TimedOut"), "{}", r.to_text());

    // A step's parsed number altered, in the record and then in measurements.json.
    let mut f = files.clone();
    edit(&mut f, "events.json", "\"value\":5012.0", "\"value\":5013.0");
    let r = check(&f, "host-rec", &pub_hex(&k), None);
    assert_eq!(status(&r, 2), Status::Fail, "{}", r.to_text());
    assert!(r.to_text().contains("vbus: the step connect record says"), "{}", r.to_text());
    let mut f = files.clone();
    edit(&mut f, "measurements.json", "\"value\":5012.0", "\"value\":5013.0");
    let r = check(&f, "host-ms", &pub_hex(&k), None);
    assert_eq!(status(&r, 2), Status::Fail, "{}", r.to_text());
    assert!(r.to_text().contains("vbus: recomputed Some(5012.0) from step connect's reply"), "{}", r.to_text());

    // A cut reply cannot decide the refusal: reported, not matched.
    let mut f = files.clone();
    let mut ev: Value = serde_json::from_slice(&f["events.json"]).unwrap();
    ev["steps"][1]["reply"] = json!("nope\n");
    ev["steps"][1]["reply_truncated"] = json!(true);
    f.insert("events.json".into(), ev.to_string().into_bytes());
    let r = check(&f, "host-cut", &pub_hex(&k), None);
    assert_eq!(status(&r, 2), Status::Partial, "{}", r.to_text());
    assert!(r.to_text().contains("step read: outcome not recomputed (the reply was cut"), "{}", r.to_text());
}

// ---- check 6 reads the attestation by the signed record's mode and release (EMB-332) ----

#[tokio::test]
async fn check_6_reads_the_attestation_by_the_signed_records_mode_and_release() {
    let k = key(7);
    let rel = json!({ "suite_version": "1.2.3", "manifest_sha256": "ab".repeat(32) });
    for (mode, release) in [("service", rel.clone()), ("development", Value::Null)] {
        let files = published_from(&k, None, core_files_inner(&k, false, false, Some((mode, release.clone())))).await;
        let r = check(&files, "rel-ok", &pub_hex(&k), None);
        assert_eq!(status(&r, 6), Status::Pass, "{mode}: {}", r.to_text());
        let appendix = String::from_utf8(files["appendix.typ"].clone()).unwrap();
        assert!(appendix.contains("Core mode") && appendix.contains(mode) && appendix.contains("Release"), "{appendix}");
        assert!(!appendix.contains("Core attested"), "{appendix}");

        let rd: Value = serde_json::from_slice(&files["report-data.json"]).unwrap();
        for (field, bad) in [("core_mode", json!(if mode == "service" { "development" } else { "service" })), ("release", json!({ "suite_version": "9" }))] {
            let mut f = files.clone();
            let mut b = rd.clone();
            b["attestation"][field] = bad;
            f.insert("report-data.json".into(), b.to_string().into_bytes());
            let r = check(&f, "rel-bad", &pub_hex(&k), None);
            assert_eq!(status(&r, 6), Status::Fail, "{}", r.to_text());
            assert!(r.to_text().contains(&format!("attestation.{field}")), "{}", r.to_text());
        }
        // The old key beside the new ones is refused too.
        let mut f = files.clone();
        let mut b = rd.clone();
        b["attestation"]["core_attested"] = json!(false);
        f.insert("report-data.json".into(), b.to_string().into_bytes());
        let r = check(&f, "rel-old", &pub_hex(&k), None);
        assert!(r.to_text().contains("attestation.core_attested"), "{}", r.to_text());
    }
    // A record without `release` keeps the milestone-1 shape.
    let m1 = published(&k).await;
    assert_eq!(status(&check(&m1, "rel-m1", &pub_hex(&k), None), 6), Status::Pass);
    let appendix = String::from_utf8(m1["appendix.typ"].clone()).unwrap();
    assert!(appendix.contains("Core attested") && !appendix.contains("Core mode"), "{appendix}");
}

const CONTAINER_LABEL: &str = "person-scoped token, agent in a container (the engineer's statement)";

fn stated(seq: u64, in_container: bool) -> Value {
    json!({ "seq": seq, "agent_in_container": in_container, "date": "2026-12-01" })
}

#[tokio::test]
async fn check_6_recomputes_the_container_attestation_for_every_label_and_reason() {
    let k = key(7);
    let rel = json!({ "suite_version": "1.2.3", "manifest_sha256": "ab".repeat(32) });
    let cases: Vec<(&str, &str, Option<Value>, Attest)> = vec![
        ("service", "agent", Some(stated(0, true)), Attest { person: false, statement: Some(stated(0, true)), changed: Some(vec![]), before_run: Some(true), after_run: None, label: "agent-scoped only" }),
        ("service", "container", Some(stated(0, true)), Attest { person: true, statement: Some(stated(0, true)), changed: Some(vec![]), before_run: Some(true), after_run: None, label: CONTAINER_LABEL }),
        ("development", "development", Some(stated(0, true)), Attest { person: true, statement: Some(stated(0, true)), changed: Some(vec![]), before_run: Some(true), after_run: None, label: "person's acts not protected" }),
        ("service", "none-stated", Some(Value::Null), Attest { person: true, statement: Some(Value::Null), changed: Some(vec![]), before_run: None, after_run: None, label: "person's acts not protected" }),
        ("service", "no-container", Some(stated(0, false)), Attest { person: true, statement: Some(stated(0, false)), changed: Some(vec![]), before_run: Some(false), after_run: None, label: "person's acts not protected" }),
        ("service", "changed-during", Some(stated(0, true)), Attest { person: true, statement: Some(stated(0, true)), changed: Some(vec![1]), before_run: Some(true), after_run: None, label: "person's acts not protected" }),
        ("service", "changed-before-publish", Some(stated(0, true)), Attest { person: true, statement: Some(stated(0, true)), changed: Some(vec![]), before_run: Some(true), after_run: Some(false), label: "person's acts not protected" }),
        ("service", "no-statement-key", None, Attest { person: true, statement: None, changed: None, before_run: None, after_run: None, label: "person's acts not protected" }),
    ];
    for (mode, tag, _, attest) in &cases {
        let release = if *mode == "service" { rel.clone() } else { Value::Null };
        let files = published_from(&k, None, core_files_attested(&k, false, false, Some((mode, release)), Some(attest))).await;
        let r = check(&files, tag, &pub_hex(&k), None);
        for id in [5, 6] {
            assert_eq!(status(&r, id), Status::Pass, "{tag}: check {id}\n{}", r.to_text());
        }
        let appendix = String::from_utf8(files["appendix.typ"].clone()).unwrap();
        assert_eq!(appendix.contains("Container statement"), attest.statement.is_some(), "{tag}: {appendix}");

        let rd: Value = serde_json::from_slice(&files["report-data.json"]).unwrap();
        let mut wrong = rd.clone();
        wrong["attestation"]["label"] = json!(if attest.label == CONTAINER_LABEL { "person's acts not protected" } else { CONTAINER_LABEL });
        let mut f = files.clone();
        f.insert("report-data.json".into(), wrong.to_string().into_bytes());
        let r = check(&f, "wrong-label", &pub_hex(&k), None);
        assert_ne!(status(&r, 5), Status::Pass, "{tag}\n{}", r.to_text());
        assert_eq!(status(&r, 6), Status::Fail, "{tag}\n{}", r.to_text());

        if attest.statement.as_ref().is_some_and(|s| !s.is_null()) {
            let mut b = rd.clone();
            b["attestation"]["statement"]["date"] = json!("2026-12-02");
            let mut f = files.clone();
            f.insert("report-data.json".into(), b.to_string().into_bytes());
            let r = check(&f, "bad-date", &pub_hex(&k), None);
            assert_eq!(status(&r, 6), Status::Fail, "{tag}\n{}", r.to_text());
            assert!(r.to_text().contains("attestation.statement"), "{tag}\n{}", r.to_text());
        }
        if attest.statement.is_some() {
            let mut b = rd.clone();
            b["attestation"].as_object_mut().unwrap().remove("statement");
            let mut f = files.clone();
            f.insert("report-data.json".into(), b.to_string().into_bytes());
            let r = check(&f, "no-statement", &pub_hex(&k), None);
            assert_eq!(status(&r, 6), Status::Fail, "{tag}\n{}", r.to_text());
            assert!(r.to_text().contains("attestation.statement"), "{tag}\n{}", r.to_text());
        }
    }
}

fn check_with_file(files: &BTreeMap<String, Vec<u8>>, tag: &str, public_key: &str, explicit: Option<&str>, file: Option<&verify::FileFingerprint>) -> Report {
    let path = tmp(tag).join("z.zip");
    write_zip(&path, files);
    verify::run(&path, &Options { public_key_hex: public_key, attested_fingerprint: explicit, file_fingerprint: file }).unwrap()
}

fn repo_with_fingerprint(tag: &str, text: &str) -> PathBuf {
    let repo = tmp(tag);
    std::fs::create_dir_all(repo.join("embarch")).unwrap();
    std::fs::write(repo.join("embarch/core-fingerprint"), text).unwrap();
    repo.join("src")
}

#[tokio::test]
async fn the_repos_core_fingerprint_attests_only_where_it_is_protected() {
    let k = key(7);
    let files = published(&k).await;
    let fp = sha(k.verifying_key().as_bytes());
    let spaced = format!("{}\n", fp.to_uppercase().as_bytes().chunks(8).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join(":"));
    let start = repo_with_fingerprint("fpfile", &spaced);

    let protected = verify::FileFingerprint::find(&start, true).unwrap();
    let r = check_with_file(&files, "fp-container", &pub_hex(&k), None, Some(&protected));
    assert!(r.attested, "{}", r.to_text());
    assert!(r.to_text().contains("fingerprint from embarch/core-fingerprint, read-only in this container"), "{}", r.to_text());
    assert!(r.to_json()["fingerprint_source"].as_str().unwrap().contains("read-only in this container"));

    let open = verify::FileFingerprint::find(&start, false).unwrap();
    let r = check_with_file(&files, "fp-host", &pub_hex(&k), None, Some(&open));
    assert!(!r.attested, "{}", r.to_text());
    assert!(r.to_text().contains("matches embarch/core-fingerprint") && r.to_text().contains("fingerprint not protected here: the agent shares this account and could have rewritten the file"));
    assert!(r.to_text().contains("origin unattested"));

    let r = check_with_file(&files, "fp-other-key", &pub_hex(&key(9)), None, Some(&protected));
    assert!(!r.attested && r.to_text().contains("does not match embarch/core-fingerprint"), "{}", r.to_text());
}

#[tokio::test]
async fn an_explicit_fingerprint_wins_over_the_file_and_no_file_is_as_before() {
    let k = key(7);
    let files = published(&k).await;
    let fp = sha(k.verifying_key().as_bytes());
    let start = repo_with_fingerprint("fpwin", &format!("{}\n", "0".repeat(64)));
    let wrong_file = verify::FileFingerprint::find(&start, true).unwrap();
    let r = check_with_file(&files, "win-explicit", &pub_hex(&k), Some(&fp), Some(&wrong_file));
    assert!(r.attested && r.fingerprint_source.is_none());
    let r = check_with_file(&files, "win-bad-explicit", &pub_hex(&k), Some(&"0".repeat(64)), None);
    assert!(!r.attested);

    let r = check_with_file(&files, "none", &pub_hex(&k), None, None);
    assert!(!r.attested && r.fingerprint_source.is_none());
    assert!(verify::FileFingerprint::find(&tmp("fpnone").join("src"), true).is_none());
}
