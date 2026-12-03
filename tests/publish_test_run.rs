//! `publish` of a Test run: one zip over the whole run, built through Core's
//! three Test routes against a mock Core (`embarch-api` decision 144;
//! `embarch-core` decisions 148 to 150). Nothing here reaches a real Core.
#![cfg(feature = "pdf")]

mod support;

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use base64::Engine as _;
use embarch_api::publish::{self, PublishRequest};
use embarch_api::report_pdf::{report_text, RenderOptions, Staging};
use embarch_core_client::{CoreClient, CoreConfig};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use support::{Behavior, MockCore};

const RUN: &str = "fedcba9876543210fedcba9876543210";
const NOW: i64 = 1_763_700_000;
const STATEMENT: &str = "This report is pre-compliance evidence. It is not a certification and not an accredited test report.";

fn sha(b: &[u8]) -> String {
    Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

fn client(base: &str) -> CoreClient {
    let cfg: CoreConfig = serde_json::from_value(json!({ "token": "t", "base_url": base })).unwrap();
    CoreClient::new(&cfg).unwrap()
}

/// R1 is `not_verified` because T2 was skipped for a gap; R2 passes with T1,
/// which failed once on the unit before it passed.
fn report_data() -> String {
    json!({
        "schema": 1, "run_id": RUN, "kind": "test_run", "revision": 1, "run_status": "completed", "reason": null,
        "resumes": null, "suite": { "id": "usb-pd", "version": "1.2", "commit": "abc123" },
        "standard": { "name": "USB PD", "revision": "R3.2", "requirement_count": null, "atlas": { "joined": false, "note": "none" } },
        "unit": { "unit_key": "hw-42", "identity_read": true, "declared_serial": "SN7", "board_revision": "B", "declared": true },
        "person": "A. Person", "go_by": "person", "published_by": "agent", "statement": STATEMENT,
        "attestation": { "label": "agent-scoped only", "core_attested": false, "reason": "no person act" },
        "summary": { "verdict": "not_verified", "counts": { "pass": 1 }, "qualifiers": [] },
        "requirements": {
            "R1": { "verdict": "not_verified", "counts": {}, "qualifiers": [], "n_of_m": null, "tests": ["T2"],
                    "skipped_tests": [{ "test_id": "T2", "reason": "requires_not_met" }] },
            "R2": { "verdict": "pass", "counts": { "pass": 1 }, "qualifiers": ["bench_firmware_unreleased", "n_of_m_run"], "n_of_m": { "n": 3, "m": 5 }, "tests": ["T1"], "skipped_tests": [] },
        },
        "tests": [
            { "test_id": "T1", "verdict": "pass", "reason": null, "qualifiers": [], "study_ids": ["s1"], "dut_image": "img1" },
            { "test_id": "T2", "verdict": "skipped", "reason": "requires_not_met", "qualifiers": [], "study_ids": [], "dut_image": "img1" },
        ],
        "manual_verdicts": [],
        "not_run": [{ "source": "run", "test_id": "T2", "reason": "requires_not_met" }],
        "coverage": { "tests_in_run": 2 },
        "runs_on_unit": [{ "test_id": "T1", "requirements": ["R2"], "dut_image": "img1", "definition_hash": "dh",
            "runs": [{ "run_id": "earlier-failed-run", "verdict": "fail", "log_index": 4 }, { "run_id": RUN, "verdict": "pass", "log_index": 9 }] }],
        "rules": [{ "name": "worst_of", "behaviour": "the worst verdict among the tests that ran" }],
        "core": { "version": "0.0.0", "keyid": "k" }, "record_sha256": sha(b"record"), "study_ids": ["s1"],
    })
    .to_string()
}

fn core_files() -> BTreeMap<String, String> {
    let mut f = BTreeMap::new();
    f.insert("run.json".to_string(), r#"{"plan_hash":"plan-h1"}"#.to_string());
    f.insert("result.json".to_string(), r#"{"tests":[]}"#.to_string());
    f.insert("test-run.dsse.json".to_string(), r#"{"payloadType":"x"}"#.to_string());
    f.insert("studies/s1/events.json".to_string(), r#"{"steps":[]}"#.to_string());
    f.insert("studies/s1/study.json".to_string(), r#"{"name":"t1"}"#.to_string());
    f.insert(
        "studies/s1/measurements.json".to_string(),
        r#"{"measurements":[{"name":"rate","value":12.5,"unit":"Hz","uncertainty":{"U":0.5,"k":2},"by":"dut","bench_image":"none","u_source":"declared","declared_by":[],"at_utc_ms":5000}]}"#.to_string(),
    );
    f.insert("studies/s1/streams/rate.bin".to_string(), "raw".to_string());
    f.insert("report-data.json".to_string(), report_data());
    f.insert("report-data.dsse.json".to_string(), r#"{"payloadType":"rd"}"#.to_string());
    f.insert("run-log-segment.jsonl".to_string(), "{\"n\":0}\n".to_string());
    f
}

fn manifest(files: &BTreeMap<String, String>) -> String {
    let subject: Vec<Value> =
        files.iter().map(|(n, b)| json!({ "name": n, "digest": { "sha256": sha(b.as_bytes()) } })).collect();
    let statement = json!({ "subject": subject, "predicateType": "urn:embarch:predicate:publish-manifest:v1" });
    let payload = base64::engine::general_purpose::STANDARD.encode(statement.to_string());
    json!({ "payloadType": "application/vnd.in-toto+json", "payload": payload, "signatures": [] }).to_string()
}

fn ok_text(body: &str) -> Behavior {
    Behavior::Reply { status: 200, reason: "OK".into(), content_type: "application/octet-stream".into(), body: body.into() }
}

fn router(files: &BTreeMap<String, String>) -> Behavior {
    let rd = &files["report-data.json"];
    let mut routes: Vec<(String, Behavior)> = vec![
        (format!("/test-runs/{RUN}"), Behavior::json_ok(json!({ "run_id": RUN, "state": "ended" }))),
        (
            "/report-data".into(),
            Behavior::json_ok(json!({
                "revision": 1, "report_data_sha256": sha(rd.as_bytes()), "keyid": "k",
                "report_data": serde_json::from_str::<Value>(rd).unwrap(),
            })),
        ),
        ("/publish".into(), Behavior::json_ok(json!({ "revision": 1, "entry": {}, "keyid": "k" }))),
        ("/files/manifest.dsse.json".into(), ok_text(&manifest(files))),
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

fn tmp(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("embarch-publish-test-run-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

async fn publish_fixture(tag: &str) -> (publish::PublishOutcome, BTreeMap<String, Vec<u8>>, BTreeMap<String, String>, MockCore) {
    let files = core_files();
    let mock = MockCore::start(router(&files)).await;
    let dir = tmp(tag);
    let out = publish::run(
        &client(mock.base_url()),
        Some(&dir),
        &PublishRequest { run_id: RUN, notes: None, report_typ: None, prose: &[] },
        NOW,
    )
    .await
    .unwrap();
    let zip = unzip(&out.zip);
    (out, zip, files, mock)
}

#[tokio::test]
async fn a_fixture_test_run_publishes_one_zip_holding_every_study_runs_files_and_the_signed_records() {
    let (out, zip, files, mock) = publish_fixture("zip").await;
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    assert_eq!(out.zip.file_name().unwrap(), "2025-11-21-usb-pd-fedcba98.zip");
    for name in files.keys() {
        assert_eq!(zip[name], files[name].as_bytes(), "{name}");
    }
    for name in ["manifest.dsse.json", "report.pdf", "report.typ", "appendix.typ", "exports/junit.xml", "exports/ocp-tv.jsonl"] {
        assert!(zip.contains_key(name), "the zip lacks {name}: {:?}", zip.keys().collect::<Vec<_>>());
    }
    // The hashes sent to Core are the zip's own, and none of Core's files is claimed as embarch-api's.
    let reqs = mock.requests();
    let p = reqs.iter().find(|r| r.method == "POST" && r.path().ends_with("/publish")).unwrap();
    assert!(p.path().starts_with(&format!("/test-runs/{RUN}/")), "{}", p.path());
    let body: Value = serde_json::from_slice(&p.body).unwrap();
    let sent = body["files"].as_array().unwrap();
    assert_eq!(sent.len(), 5);
    for f in sent {
        let name = f["name"].as_str().unwrap();
        assert_eq!(sha(&zip[name]), f["sha256"].as_str().unwrap(), "{name}");
    }
}

#[tokio::test]
async fn the_zip_carries_both_exports_listed_as_this_crates_and_mapped_from_report_data() {
    let (out, zip, _files, _mock) = publish_fixture("exports").await;
    for name in ["exports/junit.xml", "exports/ocp-tv.jsonl"] {
        assert!(out.embarch_api_files.iter().any(|f| f.name == name), "{name} is not listed as embarch-api's");
    }
    let x = String::from_utf8(zip["exports/junit.xml"].clone()).unwrap();
    assert!(x.contains("<error type=\"not_verified\" message=\"requires_not_met\"/>"), "{x}");
    assert!(x.contains("name=\"not_verified_requirements\" value=\"R1\""), "{x}");
    assert!(x.contains("name=\"measurement.rate\" value=\"12.5 Hz"), "{x}");
    assert!(x.contains("bench_firmware_unreleased"), "{x}");
    let o = String::from_utf8(zip["exports/ocp-tv.jsonl"].clone()).unwrap();
    assert!(o.contains("\"result\":\"PASS\""), "{o}");
    assert!(o.contains("\"not_verified\":true"), "{o}");
}

#[tokio::test]
async fn the_pdf_names_a_not_verified_requirement_the_gap_behind_it_the_statement_and_an_earlier_failed_run() {
    let (out, zip, _files, _mock) = publish_fixture("pdf").await;
    assert!(zip["report.pdf"].starts_with(b"%PDF-"));
    let mut s = Staging::new().unwrap();
    for name in ["report.typ", "appendix.typ", "report-data.json"] {
        s.stage_bytes(name, &zip[name]).unwrap();
    }
    let text = report_text(&s, &RenderOptions { ident: format!("{RUN}-r{}", out.revision), timestamp_unix: NOW })
        .unwrap()
        .concat()
        .concat();
    for needle in [
        "not_verified", "requires_not_met", "T2",
        "pass, bench firmware unreleased, 3 of 5 tests run",
        "pre-compliance evidence", "not a certification", "not an accredited test report",
        "earlier-failed-run", "fail", "hw-42", "plan-h1", "Audit appendix",
    ] {
        assert!(text.contains(needle), "the PDF lacks {needle:?}: {text}");
    }
}

#[tokio::test]
async fn a_test_run_takes_no_notes_prose_or_report_and_is_refused_before_core_hears_of_it() {
    let files = core_files();
    let mock = MockCore::start(router(&files)).await;
    let dir = tmp("refuse");
    let err = publish::run(
        &client(mock.base_url()),
        Some(&dir),
        &PublishRequest { run_id: RUN, notes: Some("words"), report_typ: None, prose: &[] },
        NOW,
    )
    .await
    .unwrap_err();
    assert!(format!("{err:#}").contains("takes no notes"), "{err:#}");
    assert!(!mock.requests().iter().any(|r| r.method == "POST"));
}

fn revision_two_files() -> BTreeMap<String, String> {
    let mut files = core_files();
    let rd = files["report-data.json"].replace("\"revision\":1", "\"revision\":2");
    files.insert("report-data.json".to_string(), rd);
    files
}

fn swept_router(files: &BTreeMap<String, String>, refuse_manifest: bool) -> Behavior {
    let rd = &files["report-data.json"];
    let ok = Behavior::json_ok(json!({
        "revision": 2, "report_data_sha256": sha(rd.as_bytes()), "keyid": "k",
        "report_data": serde_json::from_str::<Value>(rd).unwrap(),
    }));
    let mut routes = match router(files) {
        Behavior::Router { routes, .. } => routes,
        _ => unreachable!(),
    };
    for (p, b) in routes.iter_mut() {
        if p == "/report-data" {
            *b = Behavior::Sequence(vec![Behavior::plain_text_error(409, "Conflict", "the run's studies were swept; hand back manifest.dsse.json"), ok.clone()]);
        }
        if p == "/publish" {
            *b = Behavior::json_ok(json!({ "revision": 2, "entry": {}, "keyid": "k" }));
        }
    }
    let manifest_restore = if refuse_manifest {
        Behavior::plain_text_error(422, "Unprocessable Entity", "the manifest is not the one the run log names")
    } else {
        Behavior::json_ok(json!({ "restored": "manifest.dsse.json" }))
    };
    routes.insert(0, ("/restore/manifest.dsse.json".into(), manifest_restore));
    for n in files.keys().filter(|n| !n.starts_with("report-data.") && *n != "run-log-segment.jsonl" && *n != "run.json") {
        routes.insert(0, (format!("/restore/{n}"), Behavior::json_ok(json!({ "restored": n }))));
    }
    Behavior::Router { routes, otherwise: Box::new(Behavior::plain_text_error(404, "Not Found", "no such route in the mock")) }
}

#[tokio::test]
async fn a_swept_test_run_is_restored_from_the_earlier_zip_and_republished_as_revision_two() {
    let dir = tmp("swept");
    let req = PublishRequest { run_id: RUN, notes: None, report_typ: None, prose: &[] };
    let files1 = core_files();
    let mock1 = MockCore::start(router(&files1)).await;
    let first = publish::run(&client(mock1.base_url()), Some(&dir), &req, NOW).await.unwrap();
    let r1 = unzip(&first.zip);

    let files2 = revision_two_files();
    let mock2 = MockCore::start(swept_router(&files2, false)).await;
    let later = publish::run(&client(mock2.base_url()), Some(&dir), &req, NOW + 86_400).await.unwrap();
    assert_eq!(later.revision, 2);
    assert_eq!(later.supersedes.as_ref().map(|s| s.revision), Some(1));

    let reqs = mock2.requests();
    let puts: Vec<_> = reqs.iter().filter(|r| r.method == "PUT").collect();
    assert!(puts[0].path().ends_with(&format!("/test-runs/{RUN}/restore/manifest.dsse.json")), "{:?}", puts.iter().map(|r| r.path()).collect::<Vec<_>>());
    assert_eq!(puts[0].body_text().as_bytes(), r1["manifest.dsse.json"].as_slice());
    for name in ["result.json", "test-run.dsse.json", "studies/s1/events.json", "studies/s1/streams/rate.bin"] {
        let put = puts.iter().find(|r| r.path().ends_with(&format!("/restore/{name}"))).unwrap_or_else(|| panic!("{name} is not restored"));
        assert_eq!(put.body_text().as_bytes(), r1[name].as_slice(), "{name}");
    }
    assert!(!puts.iter().any(|r| r.path().ends_with("/restore/run.json") || r.path().contains("/restore/report-data") || r.path().contains("run-log-segment")));
    let last_rd = reqs.iter().rposition(|r| r.path().ends_with("/report-data")).unwrap();
    assert!(reqs.iter().rposition(|r| r.method == "PUT").unwrap() < last_rd);
    assert_eq!(reqs.iter().filter(|r| r.path().ends_with("/report-data")).count(), 2);
}

#[tokio::test]
async fn a_manifest_core_refuses_is_reported_in_cores_words_and_nothing_is_retried() {
    let dir = tmp("swept-refused");
    let req = PublishRequest { run_id: RUN, notes: None, report_typ: None, prose: &[] };
    let files1 = core_files();
    let mock1 = MockCore::start(router(&files1)).await;
    publish::run(&client(mock1.base_url()), Some(&dir), &req, NOW).await.unwrap();

    let files2 = revision_two_files();
    let mock2 = MockCore::start(swept_router(&files2, true)).await;
    let err = publish::run(&client(mock2.base_url()), Some(&dir), &req, NOW + 86_400).await.unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("422") && text.contains("the manifest is not the one the run log names"), "{text}");
    let reqs = mock2.requests();
    assert_eq!(reqs.iter().filter(|r| r.method == "PUT").count(), 1);
    assert_eq!(reqs.iter().filter(|r| r.path().ends_with("/report-data")).count(), 1);
    assert!(!reqs.iter().any(|r| r.method == "POST" && r.path().ends_with("/publish")));
}

#[tokio::test]
async fn a_swept_test_run_with_no_earlier_zip_refuses_and_writes_nothing() {
    let dir = tmp("swept-none");
    let req = PublishRequest { run_id: RUN, notes: None, report_typ: None, prose: &[] };
    let mock = MockCore::start(swept_router(&revision_two_files(), false)).await;
    let err = publish::run(&client(mock.base_url()), Some(&dir), &req, NOW).await.unwrap_err();
    assert!(format!("{err:#}").contains("earlier zip"), "{err:#}");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    assert!(!mock.requests().iter().any(|r| r.method == "PUT"));
}

#[tokio::test]
async fn a_409_naming_the_later_run_of_a_pair_is_shown_without_restoring_files() {
    let dir = tmp("earlier-of-pair");
    let req = PublishRequest { run_id: RUN, notes: None, report_typ: None, prose: &[] };
    let files1 = core_files();
    let mock1 = MockCore::start(router(&files1)).await;
    publish::run(&client(mock1.base_url()), Some(&dir), &req, NOW).await.unwrap();

    let mut routes = match router(&files1) {
        Behavior::Router { routes, .. } => routes,
        _ => unreachable!(),
    };
    for (p, b) in routes.iter_mut() {
        if p == "/report-data" {
            *b = Behavior::plain_text_error(
                409,
                "Conflict",
                &format!("run {RUN} was published as the earlier run of the resumed pair published under later-run; publish later-run again instead"),
            );
        }
    }
    let mock2 = MockCore::start(Behavior::Router { routes, otherwise: Box::new(Behavior::plain_text_error(404, "Not Found", "no such route in the mock")) }).await;
    let err = publish::run(&client(mock2.base_url()), Some(&dir), &req, NOW + 86_400).await.unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("later-run") && text.contains("nothing was restored"), "{text}");
    let reqs = mock2.requests();
    assert!(!reqs.iter().any(|r| r.method == "PUT"), "{:?}", reqs.iter().map(|r| r.path()).collect::<Vec<_>>());
    assert_eq!(reqs.iter().filter(|r| r.path().ends_with("/report-data")).count(), 1);
}
