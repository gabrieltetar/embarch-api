mod support;

use std::path::PathBuf;

use serde_json::{json, Value};
use support::{Behavior, MockCore, RecordedRequest};

struct Bench {
    dir: PathBuf,
    config: PathBuf,
    build: PathBuf,
}

impl Bench {
    fn new(mock: &MockCore) -> Bench {
        let dir = support::unique_dir("devbenchsysbuild");
        let build = dir.join("source/build/nrf52840dk_nrf52840");
        std::fs::create_dir_all(&build).unwrap();
        let config = dir.join("api.toml");
        std::fs::write(
            &config,
            format!(
                "[core]\nbase_url = \"{}\"\ntoken = \"t\"\n\n[dev_bench]\nsource_path = \"{}\"\nboard = \"nrf52840dk/nrf52840\"\n\
                 chip = \"nRF52840_xxAA\"\nflash_format = \"hex\"\nartifact_path = \"build/merged.hex\"\nwest_binary = \"/bin/false\"\n",
                mock.base_url(),
                dir.join("source").display()
            ),
        )
        .unwrap();
        Bench { dir, config, build }
    }

    fn image(&self, domain: &str, file: &str) -> PathBuf {
        let zephyr = self.build.join(domain).join("zephyr");
        std::fs::create_dir_all(&zephyr).unwrap();
        let path = zephyr.join(file);
        std::fs::write(&path, b":00000001FF").unwrap();
        path
    }

    fn domains(&self, names: &[&str]) {
        self.domains_with_flash_order(names, &[]);
    }

    fn domains_with_flash_order(&self, names: &[&str], flash_order: &[&str]) {
        let mut yaml = format!("default: app\nbuild_dir: {}\ndomains:\n", self.build.display());
        for name in names {
            yaml.push_str(&format!("  - name: {name}\n    build_dir: {}/{name}\n", self.build.display()));
        }
        if !flash_order.is_empty() {
            yaml.push_str("flash_order:\n");
            for name in flash_order {
                yaml.push_str(&format!("  - {name}\n"));
            }
        }
        std::fs::write(self.build.join("domains.yaml"), yaml).unwrap();
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        support::api_command(env!("CARGO_BIN_EXE_embarch-api"))
            .arg("--config")
            .arg(&self.config)
            .arg("--json")
            .args(args)
            .env("XDG_DATA_HOME", self.dir.join("data"))
            .env("LOCALAPPDATA", self.dir.join("data"))
            .output()
            .unwrap()
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn flashes(reqs: &[RecordedRequest]) -> Vec<Value> {
    reqs.iter()
        .filter(|r| r.method == "POST" && r.path() == "/flash")
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

fn paths(flashes: &[Value]) -> Vec<String> {
    flashes.iter().map(|f| f["firmware_path"].as_str().unwrap().to_string()).collect()
}

fn ok_core() -> Behavior {
    Behavior::json_ok(json!({ "flashed": true, "chip": "nRF52840_xxAA", "erased": [] }))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sysbuild_build_flashes_mcuboot_then_the_signed_app_in_domains_order() {
    let mock = MockCore::start(ok_core()).await;
    let bench = Bench::new(&mock);
    let mcuboot = bench.image("mcuboot", "zephyr.hex");
    bench.image("app", "zephyr.hex");
    let signed = bench.image("app", "zephyr.signed.hex");
    bench.domains(&["mcuboot", "app"]);
    let out = bench.run(&["flash-dev-bench"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    let sent = flashes(&mock.requests());
    assert_eq!(paths(&sent), vec![mcuboot.display().to_string(), signed.display().to_string()]);
    let printed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(printed["firmware_paths"].as_array().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn flash_order_wins_over_the_order_domains_are_listed_in() {
    let mock = MockCore::start(ok_core()).await;
    let bench = Bench::new(&mock);
    let mcuboot = bench.image("mcuboot", "zephyr.hex");
    let signed = bench.image("app", "zephyr.signed.hex");
    bench.domains_with_flash_order(&["app", "mcuboot"], &["mcuboot", "app"]);
    let out = bench.run(&["flash-dev-bench", "--erase"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    let sent = flashes(&mock.requests());
    assert_eq!(paths(&sent), vec![mcuboot.display().to_string(), signed.display().to_string()]);
    assert_eq!(sent[0]["erase"], json!(true));
    assert_ne!(sent[1]["erase"], json!(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_flash_order_naming_an_unlisted_domain_is_refused_and_nothing_is_flashed() {
    let mock = MockCore::start(ok_core()).await;
    let bench = Bench::new(&mock);
    bench.image("mcuboot", "zephyr.hex");
    bench.image("app", "zephyr.signed.hex");
    bench.domains_with_flash_order(&["app", "mcuboot"], &["mcuboot", "app", "net"]);
    let out = bench.run(&["flash-dev-bench"]);
    assert!(!out.status.success());
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("flash_order") && text.contains("`net`"), "{text}");
    assert!(flashes(&mock.requests()).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn erase_applies_to_the_first_image_only() {
    let mock = MockCore::start(ok_core()).await;
    let bench = Bench::new(&mock);
    bench.image("mcuboot", "zephyr.hex");
    bench.image("app", "zephyr.signed.hex");
    bench.domains(&["mcuboot", "app"]);
    let out = bench.run(&["flash-dev-bench", "--erase"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    let sent = flashes(&mock.requests());
    assert_eq!(sent[0]["erase"], json!(true));
    assert_ne!(sent[1]["erase"], json!(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_build_without_domains_yaml_flashes_its_one_artifact() {
    let mock = MockCore::start(ok_core()).await;
    let bench = Bench::new(&mock);
    let out = bench.run(&["flash-dev-bench"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    let sent = flashes(&mock.requests());
    assert_eq!(sent.len(), 1);
    assert!(paths(&sent)[0].ends_with("build/nrf52840dk_nrf52840/merged.hex"), "{sent:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_explicit_firmware_path_flashes_that_file_alone() {
    let mock = MockCore::start(ok_core()).await;
    let bench = Bench::new(&mock);
    bench.image("mcuboot", "zephyr.hex");
    bench.image("app", "zephyr.signed.hex");
    bench.domains(&["mcuboot", "app"]);
    let out = bench.run(&["flash-dev-bench", "--firmware-path", "/x/one.hex"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    assert_eq!(paths(&flashes(&mock.requests())), vec!["/x/one.hex".to_string()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_domain_with_no_image_is_refused_naming_the_file_and_nothing_is_flashed() {
    let mock = MockCore::start(ok_core()).await;
    let bench = Bench::new(&mock);
    bench.image("mcuboot", "zephyr.hex");
    bench.domains(&["mcuboot", "app"]);
    let out = bench.run(&["flash-dev-bench"]);
    assert!(!out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("app/zephyr/zephyr.signed.hex"), "{text}");
    assert!(flashes(&mock.requests()).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_image_stops_the_run_and_says_what_was_already_flashed() {
    let mock = MockCore::start(Behavior::Sequence(vec![
        ok_core(),
        Behavior::plain_text_error(500, "Internal Server Error", "probe lost"),
        ok_core(),
    ]))
    .await;
    let bench = Bench::new(&mock);
    let mcuboot = bench.image("mcuboot", "zephyr.hex");
    bench.image("app", "zephyr.signed.hex");
    bench.image("net", "zephyr.hex");
    bench.domains(&["mcuboot", "app", "net"]);
    let out = bench.run(&["flash-dev-bench"]);
    assert!(!out.status.success());
    assert_eq!(flashes(&mock.requests()).len(), 2);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("already flashed") && text.contains(&mcuboot.display().to_string()), "{text}");
}
