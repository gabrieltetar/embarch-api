//! Every `--json` object the real binary prints carries `schema_version`.
//!
//! The behavioural half of `embarch-doc/embarch-api/decisions.md` decision
//! 50. `json_out`'s own unit tests pin the stamper; `cli.rs`'s
//! `no_json_reaches_stdout_except_through_json_out` pins that nothing
//! bypasses it. Neither of those runs the binary, and the failure this task
//! exists to close was not a broken stamper — it was a documented field
//! that no code path ever wrote. So this drives **every subcommand** as a
//! subprocess and reads what actually landed on stdout.
//!
//! # Why no embarch-core, and why that is enough
//!
//! Core is addressed at a closed loopback port, so every Core-backed
//! subcommand takes its failure path. That is deliberate rather than a
//! compromise: the failure object is the one a scripted caller was told to
//! read `error_kind` off of, it is the shape that reaches a caller on a
//! fresh machine, and it is the one an emitter is most likely to build by
//! hand. Two success shapes are covered too — `list-projects` and
//! `list-targets`, the only two that need nothing but config — and
//! `list-targets`' is the awkward one, since it merges `success` into a
//! value `resolve` built rather than constructing a fresh object.
//!
//! Not covered here: an NDJSON *event* line, which needs a Core emitting
//! SSE frames. `study-status --follow` against a dead Core still exercises
//! the path (its `transport` items and its error object), and
//! `json_out::line` is unit-tested; a live event line is pinned in
//! `tests/study_events_sse.rs`'s territory, against the mock, at the client
//! layer.

mod support;

use embarch_api::json_out::{SCHEMA_VERSION, SCHEMA_VERSION_FIELD};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Every subcommand, with arguments chosen so that **nothing executes**: an
/// unknown project name or study id, a closed Core port, no `[dev_bench]`
/// table. A real build or flash has no place in a host-side test.
///
/// Keep this exhaustive. `cli.rs`'s
/// `every_subcommand_is_covered_by_the_json_surface_test` fails when the
/// subcommand surface grows and this list has not.
const EVERY_SUBCOMMAND: &[&[&str]] = &[
    &["list-projects"],
    &["guide", "hil"],
    &["person", "name", "Ada"],
    &["verify", "/no/such/zip.zip", "--public-key", "0000000000000000000000000000000000000000000000000000000000000000"],
    &["list-targets", "demo"],
    &["status"],
    &["core-key"],
    &["build", "no-such-project"],
    &["build", "demo", "--each", "HEAD~1..HEAD"],
    &["flash", "no-such-project"],
    &["build-and-flash", "no-such-project"],
    &["reset", "no-such-project"],
    &["bootload", "no-such-project"],
    &["build-and-bootload", "no-such-project"],
    &["bundle", "no-such-project"],
    &["declare-bootload-ports", "--bootloader", "2fe3:000c"],
    &["show-bootload-ports"],
    &["run-host-study", "--study-file", "no-such-host-study.json"],
    &["answer-prompt", "no-such-study", "1", "confirmed"],
    &["cancel-study", "no-such-study"],
    &["discard-study", "no-such-study"],
    &["run-test", "--suite", "s", "--project", "no-such-project"],
    &["test-status", "no-such-run"],
    &["resume-test", "no-such-run"],
    &["publish", "no-such-run"],
    &["test-add", "some-test", "pass", "--reason", "r", "--unit-key", "u", "--project", "no-such-project"],
    &["test-show", "--project", "no-such-project"],
    &["test-pending", "--project", "no-such-project"],
    &["test-propose", "test", "--definition-file", "no-such-definition.json", "--project", "no-such-project"],
    &["test-plan", "--plan", "p", "--project", "no-such-project"],
    &["lease-take"],
    &["lease-renew"],
    &["lease-release"],
    &["lease-show"],
    &["clear-bootload-ports"],
    &["serial-log", "no-such-project"],
    &["run-study", "--study-file", "no-such-study.json"],
    &["study-status", "no-such-study"],
    &["study-status", "no-such-study", "--follow", "--follow-timeout", "1"],
    &["study-stream-data", "no-such-study", "--name", "some-tap"],
    &["list-study-streams", "no-such-study"],
    &["list-studies"],
    &["study-measurements", "no-such-study"],
    &["study-stream-load", "no-such-study", "--name", "some-tap"],
    &["export-audio", "no-such-study", "--name", "some-tap", "--study-file", "no-such-study.json"],
    &["build-dev-bench"],
    &["flash-dev-bench"],
    &["build-and-flash-dev-bench"],
    &["reset-dev-bench"],
    &["dev-bench-hello"],
    &["enroll-probe", "--role", "dut", "--chip", "nRF54L15", "--name", "some-board"],
    &["unenroll-probe", "--role", "dut"],
    &["set-role-board", "--role", "dut", "--board", "nrf54l15dk", "--chip", "nRF54L15"],
    &["validate", "--role", "some-role"],
    &["alerts"],
    &["call-log", "--seq", "0"],
    &["list-serial-ports"],
    &["scope-identify", "some-scope"],
    &["scope-measure", "some-scope", "--item", "VPP", "--channel", "1"],
    &["scope-arm", "some-scope", "--chan", "1:0.5:0", "--timebase", "0.001", "--trig-chan", "1", "--slope", "positive", "--level", "1.5"],
    &[
        "scope-arm", "some-scope", "--chan", "3:2:-6,attenuation=10,coupling=dc,bw_limit=20M", "--timebase", "0.05", "--type", "slope", "--trig-chan", "3",
        "--polarity", "positive", "--when", "greater", "--lower", "0.01", "--level-a", "4.5", "--level-b", "0.5", "--holdoff", "0.5", "--noise-reject", "true",
    ],
    &["scope-run", "some-scope", "--sweep", "auto", "--chan", "1,attenuation=10"],
    &["scope-stop", "some-scope"],
    &["scope-wait", "some-scope", "--timeout-ms", "100"],
    &["scope-waveform", "some-scope", "/no/such/dir/trace.csv", "1"],
    &["scope-screenshot", "some-scope", "/no/such/dir/screen.png"],
    &["scope-query", "some-scope", ":TRIGger:STATus?"],
    &[
        "declare-signal",
        "--name",
        "some-signal",
        "--origin-role",
        "dut",
        "--direction",
        "dut-to-host",
        "--route-kind",
        "direct",
        "--port-serial",
        "ABC123",
    ],
    &["list-signals"],
    &["remove-signal", "no-such-signal"],
    &["signal-exchange", "--name", "no-such-signal", "--write", "help"],
    &["bench-exchange", "--listen", "no-such-signal"],
    &["capture-start", "no-such-signal"],
    &["analyzer-version", "no-such-analyzer"],
    &["analyzer-read", "no-such-analyzer"],
    &["analyzer-capture-start", "no-such-analyzer"],
    &["analyzer-capture-read", "no-such-analyzer"],
    &["analyzer-capture-stop", "no-such-analyzer"],
    &["capture-read", "no-such-signal"],
    &["capture-stop", "no-such-signal"],
    &["capture-export", "no-such-signal", "--dir", "no-such-export-dir"],
    &["mem-read", "--range", "0x4002103C"],
    &["core-state", "--halt"],
    &["dev-bench-link", "--interface", "2"],
    &["dev-bench-link", "--control-vid", "2fe3", "--control-pid", "0100"],
    &["versions"],
    &["patches", "import", "--scratch", "no-such-scratch-dir"],
    &["stack", "fold", "--repo", "no-such-repo-dir"],
];

struct TempDir(PathBuf);

impl TempDir {
    /// Minimal tempdir, matching the pattern `config.rs`/`zephyr.rs`/
    /// `main.rs` already use rather than adding a `tempfile` dependency for
    /// one directory.
    fn new() -> TempDir {
        let base = support::unique_dir("json-surface");
        std::fs::create_dir_all(&base).unwrap();
        TempDir(base)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A config that loads, names one static project, and points Core at a port
/// nothing listens on.
///
/// Port 1 rather than a random high port: it is privileged, so no test
/// process on the machine can be holding it, and a loopback connection to a
/// closed port is refused immediately rather than timing out. `base_url` is
/// explicit rather than `"auto"` for the same reason — `"auto"` would probe
/// loopback, the WSL2 host gateway and `host`, and could find a **real**
/// Core on the developer's own machine.
fn write_config(dir: &Path) -> PathBuf {
    let source_path = dir.join("demo-src");
    std::fs::create_dir_all(&source_path).unwrap();
    let config_path = dir.join("api.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"
[core]
base_url = "http://127.0.0.1:1"
token = "json-surface-test-token"

[[projects]]
name = "demo"
source_path = "{source}"
build_command = ["true"]
artifact_path = "build/zephyr/zephyr.hex"
chip = "nRF54L15"
flash_format = "hex"
"#,
            source = source_path.display().to_string().replace('\\', "\\\\"),
        ),
    )
    .unwrap();
    config_path
}

fn run(config_path: &Path, log_dir: &Path, args: &[&str]) -> (String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_embarch-api"));
    command
        .arg("--config")
        .arg(config_path)
        .arg("--json")
        .args(args)
        // Keep this run's rolling logfile out of the developer's real
        // per-user data dir (`embarch_core_client::user_dirs`).
        .env("XDG_DATA_HOME", log_dir)
        .env("LOCALAPPDATA", log_dir);
    let output = command
        .output()
        .unwrap_or_else(|e| panic!("failed to run the binary for {args:?}: {e}"));
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Parses stdout as a sequence of JSON values, which covers both `--json`
/// shapes at once: one pretty object, or NDJSON records (and, for a
/// `--follow` that loses its stream, records *followed by* an error
/// object).
fn json_values(stdout: &str) -> Vec<serde_json::Value> {
    serde_json::Deserializer::from_str(stdout)
        .into_iter::<serde_json::Value>()
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_else(|e| panic!("stdout was not a JSON value sequence: {e}\n--- stdout ---\n{stdout}"))
}

#[test]
fn every_subcommands_json_output_carries_the_schema_version() {
    let dir = TempDir::new();
    let config_path = write_config(dir.path());
    let log_dir = dir.path().join("data");

    for args in EVERY_SUBCOMMAND {
        let (stdout, stderr) = run(&config_path, &log_dir, args);
        let values = json_values(&stdout);

        assert!(
            !values.is_empty(),
            "`{}` printed no JSON object at all under --json. Every failure is \
             promised as an object on stdout (interfaces/tools.md), so a script \
             only has to check the exit code.\n--- stderr ---\n{stderr}",
            args.join(" ")
        );

        for value in &values {
            assert!(
                value.is_object(),
                "`{}` printed a non-object under --json: {value}",
                args.join(" ")
            );
            assert_eq!(
                value.get(SCHEMA_VERSION_FIELD),
                Some(&serde_json::json!(SCHEMA_VERSION)),
                "`{}` printed a --json object without `{SCHEMA_VERSION_FIELD}`: {value}",
                args.join(" ")
            );
        }
    }
}

#[test]
fn a_startup_failure_is_a_json_object_on_stdout_not_a_rust_error_on_stderr() {
    // The gap found while building decision 50: a config that will not load
    // used to escape as `main`'s `Err`, so `--json` printed nothing and a
    // script checking stdout saw an empty result rather than a failure.
    let dir = TempDir::new();
    let log_dir = dir.path().join("data");
    let bad_config = dir.path().join("broken.toml");
    std::fs::write(&bad_config, "this is not valid toml = = =\n").unwrap();

    let (stdout, stderr) = run(&bad_config, &log_dir, &["list-projects"]);
    let values = json_values(&stdout);
    assert_eq!(
        values.len(),
        1,
        "expected exactly one failure object on stdout\n--- stdout ---\n{stdout}\n\
         --- stderr ---\n{stderr}"
    );
    assert_eq!(values[0]["success"], serde_json::json!(false));
    assert_eq!(
        values[0][SCHEMA_VERSION_FIELD],
        serde_json::json!(SCHEMA_VERSION)
    );
    assert!(
        values[0]["error"]
            .as_str()
            .is_some_and(|e| e.contains("failed to parse config file")),
        "the failure object should name what went wrong: {}",
        values[0]
    );
}

/// Decision 52's load-bearing half: `versions` answers from compiled
/// constants, so it must answer on a machine where config resolution is
/// exactly what is broken.
///
/// `embarch doctor` runs the *installed* binary from wherever `embarch`
/// happens to be invoked. If this reported the same startup failure every
/// other subcommand does, the check that wants the number would get one
/// precisely when a mismatched install is most likely — which is the whole
/// failure this surface exists to make visible.
#[test]
fn versions_answers_without_a_loadable_config() {
    let dir = TempDir::new();
    let log_dir = dir.path().join("data");
    let empty_cwd = dir.path().join("nowhere");
    std::fs::create_dir_all(&empty_cwd).unwrap();

    // Two ways to have no config: a path that does not exist (`status` in
    // the test above turns this into a failure object), and no `--config`,
    // no env var, and a cwd with no `embarch/embarch.toml` above it.
    let with_absent_path = {
        let (stdout, stderr) = run(&dir.path().join("absent.toml"), &log_dir, &["versions"]);
        assert!(!stdout.is_empty(), "no stdout\n--- stderr ---\n{stderr}");
        json_values(&stdout)
    };

    let output = Command::new(env!("CARGO_BIN_EXE_embarch-api"))
        .arg("--json")
        .arg("versions")
        .current_dir(&empty_cwd)
        .env_remove("EMBARCH_API_CONFIG")
        .env("XDG_DATA_HOME", &log_dir)
        .env("LOCALAPPDATA", &log_dir)
        .output()
        .expect("failed to run the binary for `versions` with no config at all");
    assert!(
        output.status.success(),
        "`versions` with no config exited {:?}\n--- stderr ---\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let with_no_config = json_values(&String::from_utf8_lossy(&output.stdout));

    for values in [&with_absent_path, &with_no_config] {
        assert_eq!(values.len(), 1, "expected one object: {values:?}");
        let value = &values[0];
        assert_eq!(value["success"], serde_json::json!(true));
        // The number `embarch doctor`'s schema-agreement check reads. Pinned
        // against the constant itself rather than a literal: the point is
        // that the surface reports *this binary's* compiled value, and a
        // literal here would have to be edited on every schema bump.
        assert_eq!(
            value["host_type_schema_version"],
            serde_json::json!(embarch_study_designer::HOST_TYPE_SCHEMA_VERSION),
            "`versions` did not report the compiled host type schema version: {value}"
        );
        // Distinct from the stamp: one versions the study-designer host
        // types, the other this crate's JSON shape. Conflating them is the
        // mistake the key names exist to prevent.
        assert_eq!(
            value[SCHEMA_VERSION_FIELD],
            serde_json::json!(SCHEMA_VERSION)
        );
        assert_eq!(value["api_version"], serde_json::json!(env!("CARGO_PKG_VERSION")));
        // Decision 93: the build's own commit, dirty flag and checkout, which
        // `embarch doctor` check 18 reads. Pinned against the stamp itself.
        assert_eq!(value["commit"], serde_json::json!(env!("EMBARCH_BUILD_COMMIT")));
        assert_eq!(value["dirty"], serde_json::json!(env!("EMBARCH_BUILD_DIRTY") == "1"));
        assert_eq!(value["source_dir"], serde_json::json!(env!("EMBARCH_BUILD_SOURCE")));
    }
}

#[test]
fn a_missing_config_is_also_a_json_object() {
    let dir = TempDir::new();
    let log_dir = dir.path().join("data");
    let (stdout, stderr) = run(&dir.path().join("absent.toml"), &log_dir, &["status"]);
    let values = json_values(&stdout);
    assert_eq!(
        values.len(),
        1,
        "expected exactly one failure object on stdout\n--- stdout ---\n{stdout}\n\
         --- stderr ---\n{stderr}"
    );
    assert_eq!(values[0]["success"], serde_json::json!(false));
    assert_eq!(
        values[0][SCHEMA_VERSION_FIELD],
        serde_json::json!(SCHEMA_VERSION)
    );
}
