mod support;

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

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

struct Session {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Session {
    fn start(cwd: &Path, data: &Path) -> Session {
        let mut child = Command::new(env!("CARGO_BIN_EXE_embarch-api"))
            .current_dir(cwd)
            .env_remove("EMBARCH_API_CONFIG")
            .env("XDG_DATA_HOME", data)
            .env("LOCALAPPDATA", data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut s = Session { child, stdin, stdout };
        let init = s.request(
            1,
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "no-repo-test", "version": "0" } }),
        );
        assert!(init["result"]["serverInfo"].is_object(), "{init}");
        writeln!(s.stdin, "{}", json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).unwrap();
        s
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        writeln!(self.stdin, "{}", json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).unwrap();
        loop {
            let mut line = String::new();
            assert!(self.stdout.read_line(&mut line).unwrap() > 0, "the server closed stdout before answering {method}");
            let v: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
            if v.get("id") == Some(&json!(id)) {
                return v;
            }
        }
    }

    fn text(result: &Value) -> String {
        result["result"]["content"].as_array().unwrap().iter().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("\n")
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn no_repo_above(folder: &Path) -> bool {
    folder.ancestors().all(|d| !d.join("embarch").join("embarch.toml").is_file())
}

#[test]
fn outside_any_repo_the_server_starts_lists_its_tools_and_each_call_names_embarch_init() {
    let scratch = Scratch::new("mcp-no-repo");
    let folder = scratch.0.join("not-a-firmware-repo").join("deep");
    std::fs::create_dir_all(&folder).unwrap();
    if !no_repo_above(&folder) {
        eprintln!("skipped: an embarch/embarch.toml exists above the scratch folder");
        return;
    }
    let mut s = Session::start(&folder, &scratch.0.join("data"));

    let list = s.request(2, "tools/list", json!({}));
    let names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    assert!(names.contains(&"build") && names.contains(&"status") && names.contains(&"list_projects"), "{names:?}");

    for (id, tool, args) in [(3, "status", json!({})), (4, "build", json!({ "project": "anything" }))] {
        let call = s.request(id, "tools/call", json!({ "name": tool, "arguments": args }));
        assert_eq!(call["result"]["isError"], true, "{call}");
        let text = Session::text(&call);
        assert!(text.contains("is not an EmbArch repo"), "{text}");
        assert!(text.contains("`embarch init`"), "{text}");
        assert!(text.contains(&folder.display().to_string()), "{text}");
    }
    assert!(s.child.try_wait().unwrap().is_none(), "the server must still be running");
}

#[test]
fn deep_in_a_repo_the_walk_up_still_finds_its_config_and_the_tools_answer() {
    let scratch = Scratch::new("mcp-walk-up");
    let repo = scratch.0.join("repo");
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
    let mut s = Session::start(&deep, &scratch.0.join("data"));
    let call = s.request(2, "tools/call", json!({ "name": "list_projects", "arguments": {} }));
    assert_ne!(call["result"]["isError"], true, "{call}");
    let text = Session::text(&call);
    assert!(text.contains("walked"), "{text}");
    assert!(!text.contains("is not an EmbArch repo"), "{text}");
}

#[test]
fn a_named_config_that_does_not_exist_still_stops_the_server() {
    let scratch = Scratch::new("mcp-named-missing");
    let out = Command::new(env!("CARGO_BIN_EXE_embarch-api"))
        .current_dir(&scratch.0)
        .env_remove("EMBARCH_API_CONFIG")
        .env("XDG_DATA_HOME", scratch.0.join("data"))
        .env("LOCALAPPDATA", scratch.0.join("data"))
        .args(["--config", "/no/such/embarch.toml"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("/no/such/embarch.toml"));
}
