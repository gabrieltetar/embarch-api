mod support;

use serde_json::{json, Value};
use support::{Behavior, MockCore};

struct Setup {
    dir: std::path::PathBuf,
    config: std::path::PathBuf,
}

impl Setup {
    fn new(mock: &MockCore, chip: &str) -> Setup {
        let dir = support::unique_dir("flash-next-step");
        let source = dir.join("src");
        std::fs::create_dir_all(source.join("build/zephyr")).unwrap();
        std::fs::write(source.join("build/zephyr/zephyr.hex"), ":00000001FF\n").unwrap();
        let config = dir.join("api.toml");
        std::fs::write(
            &config,
            format!(
                "[core]\nbase_url = \"{}\"\ntoken = \"t\"\n\n[[projects]]\nname = \"demo\"\nsource_path = \"{}\"\nbuild_command = [\"true\"]\nartifact_path = \"build/zephyr/zephyr.hex\"\nchip = \"{chip}\"\nflash_format = \"hex\"\n",
                mock.base_url(),
                source.display()
            ),
        )
        .unwrap();
        Setup { dir, config }
    }

    fn run(&self, args: &[&str]) -> (String, String) {
        let out = support::api_command(env!("CARGO_BIN_EXE_embarch-api"))
            .arg("--config")
            .arg(&self.config)
            .args(args)
            .env("XDG_DATA_HOME", self.dir.join("data"))
            .env("LOCALAPPDATA", self.dir.join("data"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        (String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn core_for(chip: &str) -> Behavior {
    Behavior::json_ok(json!({ "flashed": true, "chip": chip, "erased": [] }))
}

#[tokio::test(flavor = "multi_thread")]
async fn flash_on_an_nrf54l_says_reset_starts_the_image() {
    let mock = MockCore::start(core_for("nRF54L15")).await;
    let setup = Setup::new(&mock, "nRF54L15");
    let (human, _) = setup.run(&["flash", "demo"]);
    assert!(human.contains("left halted") && human.contains("`reset demo`"), "{human}");
    let (json_out, _) = setup.run(&["--json", "flash", "demo"]);
    let value: Value = serde_json::from_str(&json_out).unwrap();
    assert_eq!(value["next_step"], "reset");
}

#[tokio::test(flavor = "multi_thread")]
async fn build_and_flash_on_an_nrf54l_says_reset_starts_the_image() {
    let mock = MockCore::start(core_for("nRF54L15")).await;
    let setup = Setup::new(&mock, "nRF54L15");
    let (human, _) = setup.run(&["build-and-flash", "demo"]);
    assert!(human.contains("`reset demo`"), "{human}");
    let (json_out, _) = setup.run(&["--json", "build-and-flash", "demo"]);
    let value: Value = serde_json::from_str(&json_out).unwrap();
    assert_eq!(value["next_step"], "reset");
}

#[tokio::test(flavor = "multi_thread")]
async fn another_chip_gets_neither_the_sentence_nor_the_field() {
    let mock = MockCore::start(core_for("nRF52840_xxAA")).await;
    let setup = Setup::new(&mock, "nRF52840_xxAA");
    for verb in ["flash", "build-and-flash"] {
        let (human, _) = setup.run(&[verb, "demo"]);
        assert!(!human.contains("halted") && !human.contains("reset"), "{human}");
        let (json_out, _) = setup.run(&["--json", verb, "demo"]);
        let value: Value = serde_json::from_str(&json_out).unwrap();
        assert!(value.get("next_step").is_none(), "{value}");
    }
}
