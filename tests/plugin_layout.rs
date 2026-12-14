use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

const PLUGIN_NAME: &str = "embarch-api";
const RULES_PLACEHOLDER: &str = "${CLAUDE_PLUGIN_ROOT}/rules";
const POLICY_PLACEHOLDER: &str = "${CLAUDE_PLUGIN_ROOT}/policy.md";
const FORBIDDEN: [&str; 9] =
    ["/home/", "/mnt/c/", "C:\\Users", "/Users/", "global CLAUDE.md", "Memory:", "AI agent", "the owner", "~/claude-shared"];

fn plugin() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin")
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(files(&path));
        } else {
            out.push(path);
        }
    }
    out.sort();
    out
}

fn json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn frontmatter_keys(path: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(path).unwrap();
    let body = text.strip_prefix("---\n").unwrap_or_else(|| panic!("{} has no frontmatter", path.display()));
    let end = body.find("\n---").unwrap_or_else(|| panic!("{} has an unclosed frontmatter", path.display()));
    body[..end].lines().filter_map(|l| l.split_once(':').map(|(k, _)| k.trim().to_string())).collect()
}

#[test]
fn the_manifest_names_the_plugin_and_carries_the_crate_version() {
    let manifest = json(&plugin().join(".claude-plugin").join("plugin.json"));
    assert_eq!(manifest["name"], PLUGIN_NAME);
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest["license"], "MIT");
    assert!(manifest["description"].as_str().is_some_and(|d| d.len() > 40));
}

#[test]
fn the_hooks_run_the_engine_over_files_the_plugin_ships() {
    let hooks = json(&plugin().join("hooks").join("hooks.json"));
    let pre = &hooks["hooks"]["PreToolUse"][0];
    assert_eq!(pre["matcher"], "Bash");
    let command = pre["hooks"][0]["command"].as_str().unwrap();
    assert!(command.starts_with("embarch-api hook --rules-dir ") && command.contains(RULES_PLACEHOLDER), "{command}");
    let start = hooks["hooks"]["SessionStart"][0]["hooks"][0]["command"].as_str().unwrap();
    assert!(start.starts_with("embarch-api hook --session-start ") && start.contains(POLICY_PLACEHOLDER), "{start}");
    assert!(plugin().join("rules").is_dir());
    assert!(plugin().join("policy.md").is_file());
}

#[test]
fn every_rule_loads_has_cases_and_passes_them() {
    let out = Command::new(env!("CARGO_BIN_EXE_embarch-api"))
        .args(["hook", "--rules-dir"])
        .arg(plugin().join("rules"))
        .arg("--session-start")
        .arg(plugin().join("policy.md"))
        .args(["--check", "--require-cases"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(stdout.contains(" 0 failure(s), 0 problem(s)"), "{stdout}");
}

#[test]
fn a_hand_flash_is_denied_and_a_host_side_twister_run_passes_through_the_shipped_rules() {
    let run = |command: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_embarch-api"))
            .args(["hook", "--rules-dir"])
            .arg(plugin().join("rules"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let payload = serde_json::json!({ "hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": { "command": command }, "cwd": "/work/fw" });
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), payload.to_string().as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    assert_eq!(run("west flash -d build")["hookSpecificOutput"]["permissionDecision"], "deny");
    assert_eq!(run("west twister -p native_sim -T tests"), serde_json::json!({}));
}

#[test]
fn every_skill_and_command_has_the_frontmatter_claude_code_reads() {
    for skill in std::fs::read_dir(plugin().join("skills")).unwrap() {
        let file = skill.unwrap().path().join("SKILL.md");
        let keys = frontmatter_keys(&file);
        assert!(keys.contains(&"name".to_string()) && keys.contains(&"description".to_string()), "{}", file.display());
    }
    for command in std::fs::read_dir(plugin().join("commands")).unwrap() {
        let file = command.unwrap().path();
        assert!(frontmatter_keys(&file).contains(&"description".to_string()), "{}", file.display());
    }
}

#[test]
fn nothing_shipped_names_a_machine_path_or_a_personal_rule_source() {
    for file in files(&plugin()) {
        let text = std::fs::read_to_string(&file).unwrap();
        for word in FORBIDDEN {
            assert!(!text.contains(word), "{} contains {word:?}", file.display());
        }
    }
}
