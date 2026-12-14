use embarch_api::approval::{Approval, TOOLS};
use std::collections::BTreeSet;
use std::process::Command;

const TOOLS_SRC: &str = include_str!("../src/tools.rs");

fn tool_fns() -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut lines = TOOLS_SRC.lines();
    while let Some(line) = lines.next() {
        if !line.trim_start().starts_with("#[tool(description") {
            continue;
        }
        for next in lines.by_ref() {
            if let Some(rest) = next.trim_start().strip_prefix("async fn ") {
                names.insert(rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect());
                break;
            }
        }
    }
    names
}

#[test]
fn every_mcp_tool_has_exactly_one_approval_class() {
    let table: BTreeSet<String> = TOOLS.iter().map(|(n, _)| n.to_string()).collect();
    assert_eq!(table.len(), TOOLS.len(), "a tool is listed twice");
    let tools = tool_fns();
    assert!(tools.len() > 60, "found only {} tools in src/tools.rs", tools.len());
    let missing: Vec<_> = tools.difference(&table).collect();
    let stale: Vec<_> = table.difference(&tools).collect();
    assert!(missing.is_empty(), "tools with no approval class: {missing:?}");
    assert!(stale.is_empty(), "approval classes for tools that no longer exist: {stale:?}");
}

#[test]
fn flashing_and_recording_ask_and_reads_and_builds_are_allowed() {
    let class = |name: &str| TOOLS.iter().find(|(n, _)| *n == name).map(|(_, c)| *c).unwrap();
    for name in ["flash", "build_and_flash", "bootload", "run_study", "publish", "enroll_probe", "answer_prompt", "discard_study"] {
        assert_eq!(class(name), Approval::Ask, "{name}");
    }
    for name in ["build", "status", "serial_log", "reset", "mem_read", "cancel_study", "run_test"] {
        assert_eq!(class(name), Approval::Allow, "{name}");
    }
}

#[test]
fn tools_json_prints_every_rule_with_its_class_and_needs_no_config() {
    let dir = std::env::temp_dir().join(format!("embarch-api-tools-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_embarch-api"))
        .current_dir(&dir)
        .env_remove("EMBARCH_API_CONFIG")
        .args(["--json", "tools"])
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["schema_version"], embarch_api::json_out::SCHEMA_VERSION);
    assert_eq!(v["server"], "embarch-api");
    let tools = v["tools"].as_array().unwrap();
    assert_eq!(tools.len(), TOOLS.len());
    let flash = tools.iter().find(|t| t["name"] == "flash").unwrap();
    assert_eq!(flash["approval"], "ask");
    assert_eq!(flash["rule"], "mcp__embarch-api__flash");
}
