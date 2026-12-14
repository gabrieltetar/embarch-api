mod support;

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("hook")
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = support::unique_dir(name);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn embarch_api(cwd: &Path, log_dir: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_embarch-api"));
    c.current_dir(cwd)
        .env_remove("EMBARCH_API_CONFIG")
        .env("XDG_DATA_HOME", log_dir)
        .env("LOCALAPPDATA", log_dir);
    c
}

fn hook(args: &[&str], stdin: &str) -> (i32, String) {
    let scratch = Scratch::new("hook-cli");
    let mut child = embarch_api(&scratch.0, &scratch.0.join("data"))
        .arg("hook")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned())
}

fn payload(tool: &str, input: Value, cwd: &str) -> String {
    json!({ "session_id": "s", "hook_event_name": "PreToolUse", "tool_name": tool, "tool_input": input, "cwd": cwd }).to_string()
}

fn bash(command: &str) -> String {
    payload("Bash", json!({ "command": command }), "/work/firmware-repo")
}

fn rules_dir() -> String {
    fixtures().join("rules").display().to_string()
}

fn parsed(stdout: &str) -> Value {
    serde_json::from_str(stdout.trim()).unwrap_or_else(|e| panic!("hook stdout is not one JSON object ({e}): {stdout}"))
}

#[test]
fn every_fixture_rule_passes_its_cases_lookahead_and_backreference_corpora_included() {
    let (code, stdout) = hook(&["--rules-dir", &rules_dir(), "--check", "--require-cases"], "");
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("ok   block-hand-build (block): 29 case(s)"), "{stdout}");
    assert!(stdout.contains("ok   block-root-shell (block): 32 case(s)"), "{stdout}");
    assert!(stdout.ends_with("6 rule(s), 82 case(s), 0 failure(s), 0 problem(s)\n"), "{stdout}");
}

#[test]
fn a_hand_flash_is_denied_with_the_reason_in_both_fields() {
    let (code, stdout) = hook(&["--rules-dir", &rules_dir()], &bash("cd app && west flash"));
    assert_eq!(code, 0);
    let out = parsed(&stdout);
    assert_eq!(out["hookSpecificOutput"]["hookEventName"], "PreToolUse");
    assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
    let reason = out["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap();
    assert!(reason.starts_with("**[block-hand-build]**\n"), "{reason}");
    assert_eq!(out["systemMessage"].as_str(), Some(reason));
}

#[test]
fn a_host_side_run_passes_with_an_empty_object() {
    let (code, stdout) = hook(&["--rules-dir", &rules_dir()], &bash("west twister -p native_sim -T tests"));
    assert_eq!((code, parsed(&stdout)), (0, json!({})));
}

#[test]
fn a_warning_is_additional_context_and_the_call_goes_ahead() {
    let (_, stdout) = hook(&["--rules-dir", &rules_dir()], &bash("minicom -D /dev/ttyACM0"));
    let out = parsed(&stdout);
    assert!(out["hookSpecificOutput"]["additionalContext"].as_str().unwrap().starts_with("**[warn-console]**"));
    assert!(out["hookSpecificOutput"].get("permissionDecision").is_none());
}

#[test]
fn a_read_of_a_path_a_file_rule_names_is_not_a_file_event() {
    let read = payload("Read", json!({ "file_path": "/work/firmware-repo/secrets.toml" }), "/work/firmware-repo");
    let (_, stdout) = hook(&["--rules-dir", &rules_dir()], &read);
    assert_eq!(parsed(&stdout), json!({}));
}

#[test]
fn broken_rules_fail_open_with_one_line_and_the_good_rule_still_holds() {
    let broken = fixtures().join("broken").display().to_string();
    let (code, stdout) = hook(&["--rules-dir", &broken], &bash("ls -la"));
    assert_eq!(code, 0);
    let out = parsed(&stdout);
    assert_eq!(out.as_object().unwrap().len(), 1, "{out}");
    let line = out["systemMessage"].as_str().unwrap();
    assert!(!line.contains('\n'), "{line}");
    assert!(line.starts_with("embarch-api hook: 2 rule problem(s), not checked: "), "{line}");
    assert!(line.contains("no-frontmatter.md") && line.contains("broken-regex"), "{line}");

    let (_, stdout) = hook(&["--rules-dir", &broken], &bash("forbidden-tool --now"));
    let out = parsed(&stdout);
    assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
    assert!(out["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap().starts_with("**[block-forbidden-tool]**"));
    assert!(!out["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap().contains("rule problem"));
    let message = out["systemMessage"].as_str().unwrap();
    assert!(message.starts_with("**[block-forbidden-tool]**"), "{message}");
    assert!(message.ends_with(&format!("\n\n{}", line)), "{message}");
}

#[test]
fn input_that_is_not_json_and_a_missing_folder_fail_open() {
    let (code, stdout) = hook(&["--rules-dir", &rules_dir()], "{oops");
    assert_eq!(code, 0);
    assert!(parsed(&stdout)["systemMessage"].as_str().unwrap().ends_with("; rules not checked"));
    let (code, stdout) = hook(&["--rules-dir", "/no/such/rules"], &bash("west flash"));
    assert_eq!(code, 0);
    assert!(parsed(&stdout)["systemMessage"].as_str().unwrap().starts_with("embarch-api hook: no rules folder at /no/such/rules"));
}

#[test]
fn the_session_start_policy_is_additional_context() {
    let policy = fixtures().join("policy.md").display().to_string();
    let (code, stdout) = hook(&["--session-start", &policy], r#"{"hook_event_name":"SessionStart","source":"compact"}"#);
    assert_eq!(code, 0);
    assert_eq!(
        parsed(&stdout),
        json!({ "hookSpecificOutput": { "hookEventName": "SessionStart", "additionalContext": "Fixture policy text: bench work goes through the bench tools." } })
    );
}

#[test]
fn the_hook_needs_no_config_and_writes_no_log() {
    let scratch = Scratch::new("hook-no-config");
    let log_dir = scratch.0.join("data");
    let mut child = embarch_api(&scratch.0, &log_dir)
        .args(["hook", "--rules-dir", &rules_dir()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(bash("west flash").as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert_eq!(parsed(&String::from_utf8_lossy(&out.stdout))["hookSpecificOutput"]["permissionDecision"], "deny");
    assert!(!log_dir.exists(), "the hook wrote under {}", log_dir.display());
}

#[test]
fn check_json_is_stamped_and_a_failed_case_exits_one() {
    let scratch = Scratch::new("hook-check-fail");
    std::fs::copy(fixtures().join("rules").join("warn-console.md"), scratch.0.join("warn-console.md")).unwrap();
    std::fs::write(scratch.0.join("warn-console.cases.json"), r#"[{"expect": "block", "command": "minicom"}]"#).unwrap();
    let out = embarch_api(&scratch.0, &scratch.0.join("data"))
        .args(["--json", "hook", "--rules-dir", &scratch.0.display().to_string(), "--check"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let report = parsed(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(report["schema_version"], json!(embarch_api::json_out::SCHEMA_VERSION));
    assert_eq!(report["success"], false);
    assert_eq!(report["failures"][0]["expect"], "block");
    assert_eq!(report["failures"][0]["got"], "warn");
}

#[test]
fn require_cases_names_a_rule_without_cases() {
    let broken = fixtures().join("broken").display().to_string();
    let (code, stdout) = hook(&["--rules-dir", &broken, "--check", "--require-cases"], "");
    assert_eq!(code, 1);
    assert!(stdout.contains("problem: block-forbidden-tool.md: no cases file"), "{stdout}");
}

#[cfg(unix)]
#[test]
fn a_command_rule_runs_with_the_call_on_stdin_and_its_deny_wins() {
    let dir = fixtures().join("command-rules").display().to_string();
    let grep = payload("Grep", json!({ "pattern": "x" }), "/work/firmware-repo");
    let (_, stdout) = hook(&["--rules-dir", &dir], &grep);
    let out = parsed(&stdout);
    assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
    assert_eq!(out["hookSpecificOutput"]["permissionDecisionReason"], "denied by a command rule");

    let (_, stdout) = hook(&["--rules-dir", &dir], &bash("ls"));
    assert_eq!(parsed(&stdout)["hookSpecificOutput"]["permissionDecisionReason"], "denied by a command rule");

    let elsewhere = payload("Bash", json!({ "command": "ls" }), "/work/other");
    let (_, stdout) = hook(&["--rules-dir", &dir], &elsewhere);
    assert!(parsed(&stdout)["hookSpecificOutput"]["additionalContext"].as_str().unwrap().starts_with("**[warn-anything]**"));

    let read = payload("Read", json!({ "file_path": "x" }), "/work/firmware-repo");
    let (_, stdout) = hook(&["--rules-dir", &dir], &read);
    assert_eq!(parsed(&stdout), json!({}));
}

fn firmware_repo(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    let deep = repo.join("src").join("deep");
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::create_dir_all(repo.join("embarch")).unwrap();
    std::fs::write(
        repo.join("embarch").join("embarch.toml"),
        format!(
            "[core]\nbase_url = \"http://127.0.0.1:1\"\ntoken = \"walk-up-test-token\"\n\n[[projects]]\nname = \"walked\"\nsource_path = \"{}\"\nbuild_command = [\"true\"]\nartifact_path = \"build/zephyr/zephyr.hex\"\nchip = \"nRF54L15\"\nflash_format = \"hex\"\n",
            repo.display().to_string().replace('\\', "\\\\")
        ),
    )
    .unwrap();
    deep
}

#[test]
fn with_no_config_flag_a_subcommand_walks_up_from_a_deep_folder_to_the_repos_embarch_toml() {
    let scratch = Scratch::new("walk-up-cli");
    let deep = firmware_repo(&scratch.0);
    let out = embarch_api(&deep, &scratch.0.join("data")).args(["--json", "list-projects"]).output().unwrap();
    let report = parsed(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(out.status.code(), Some(0), "{report}");
    assert!(report.to_string().contains("\"walked\""), "{report}");
}

#[test]
fn with_no_config_flag_the_mcp_server_started_deep_in_a_repo_answers_initialize() {
    let scratch = Scratch::new("walk-up-mcp");
    let deep = firmware_repo(&scratch.0);
    let mut child = embarch_api(&deep, &scratch.0.join("data"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        "{}",
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "walk-up-test", "version": "0" } } })
    )
    .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let _ = child.kill();
    let _ = child.wait();
    let reply = parsed(&line);
    assert_eq!(reply["id"], 1, "{reply}");
    assert!(reply["result"]["serverInfo"].is_object(), "{reply}");
}

#[test]
fn with_no_config_flag_and_no_embarch_toml_above_the_folder_it_names_what_is_missing() {
    let scratch = Scratch::new("walk-up-none");
    let bare = scratch.0.join("not-a-firmware-repo");
    std::fs::create_dir_all(&bare).unwrap();
    let above = bare.ancestors().map(|d| d.join("embarch").join("embarch.toml")).find(|c| c.is_file());
    if let Some(found) = above {
        eprintln!("skipped: {} exists above the scratch folder", found.display());
        return;
    }
    let out = embarch_api(&bare, &scratch.0.join("data")).args(["--json", "list-projects"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let report = parsed(&String::from_utf8_lossy(&out.stdout));
    assert!(report.to_string().contains("embarch/embarch.toml"), "{report}");

    let mcp = embarch_api(&bare, &scratch.0.join("data")).stdin(Stdio::null()).output().unwrap();
    assert!(!mcp.status.success());
    assert!(String::from_utf8_lossy(&mcp.stderr).contains("embarch/embarch.toml"));
}
