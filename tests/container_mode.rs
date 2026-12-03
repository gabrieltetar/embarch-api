mod support;

use embarch_core_client::attest::TokenMode;
use embarch_core_client::{CoreClient, CoreConfig, TokenScope};
use serde_json::json;
use std::path::{Path, PathBuf};
use support::{challenge_fingerprint, Behavior, ChallengeFault, MockCore};

const AGENT: &str = "agent-token-in-mount";
const DEV: &str = "dev-token-in-mount";

fn mock_core(seed: u8) -> Behavior {
    Behavior::Router {
        routes: vec![
            ("/auth/challenge".into(), Behavior::Challenge { seed, fault: ChallengeFault::None }),
            ("/flash".into(), Behavior::json_ok(json!({ "flashed": true, "chip": "nRF52840_xxAA" }))),
        ],
        otherwise: Box::new(Behavior::json_ok(json!({ "status": "ok", "probes": [] }))),
    }
}

fn port_of(mock: &MockCore) -> u16 {
    mock.base_url().rsplit(':').next().unwrap().parse().unwrap()
}

fn root_for(mock: &MockCore, tag: &str, fingerprint: Option<String>, dev: bool) -> PathBuf {
    let root = support::unique_dir(tag);
    let etc = root.join("etc/embarch-agent");
    std::fs::create_dir_all(etc.join("start")).unwrap();
    std::fs::create_dir_all(root.join("run/embarch")).unwrap();
    std::fs::write(etc.join("container.toml"), format!("name = \"fw-agent\"\ncore_port = {}\n", port_of(mock))).unwrap();
    std::fs::write(etc.join("start/core-addr"), "127.0.0.1\n").unwrap();
    std::fs::write(root.join("run/embarch/token"), AGENT).unwrap();
    if dev {
        std::fs::write(root.join("run/embarch/dev-token"), DEV).unwrap();
    }
    if let Some(f) = fingerprint {
        std::fs::write(etc.join("core-fingerprint"), format!("{f}\n")).unwrap();
    }
    root
}

fn config() -> CoreConfig {
    serde_json::from_value(json!({ "base_url": "auto" })).unwrap()
}

fn plant_proc_version(root: &Path) {
    std::fs::create_dir_all(root.join("proc")).unwrap();
    std::fs::write(root.join("proc/version"), "Linux version 6.6.0-microsoft-standard-WSL2").unwrap();
}

#[tokio::test]
async fn the_client_reads_address_token_and_fingerprint_from_its_mounts() {
    let mock = MockCore::start(mock_core(7)).await;
    let root = root_for(&mock, "ctr-mounts", Some(challenge_fingerprint(7)), true);
    plant_proc_version(&root);
    let c = CoreClient::new_in_root(&config(), TokenScope::Agent, &root).unwrap();
    assert_eq!(c.container_name(), Some("fw-agent"));
    c.status().await.unwrap();
    let status = mock.requests().into_iter().find(|r| r.path() == "/status").unwrap();
    assert_eq!(status.header("authorization").unwrap(), format!("Bearer {AGENT}"));
    assert_eq!(c.attestation().await.mode, TokenMode::Matched);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_core_whose_key_is_not_the_fingerprint_copy_gets_the_dev_token() {
    let mock = MockCore::start(mock_core(7)).await;
    let root = root_for(&mock, "ctr-dev", Some(challenge_fingerprint(9)), true);
    let c = CoreClient::new_in_root(&config(), TokenScope::Agent, &root).unwrap();
    c.status().await.unwrap();
    let status = mock.requests().into_iter().find(|r| r.path() == "/status").unwrap();
    assert_eq!(status.header("authorization").unwrap(), format!("Bearer {DEV}"));
    assert_eq!(c.attestation().await.mode, TokenMode::Development);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_flash_arrives_as_multipart_bytes() {
    let mock = MockCore::start(mock_core(7)).await;
    let root = root_for(&mock, "ctr-flash", Some(challenge_fingerprint(7)), false);
    let image = root.join("app.hex");
    std::fs::write(&image, b"firmware-image-bytes").unwrap();
    let c = CoreClient::new_in_root(&config(), TokenScope::Agent, &root).unwrap();
    c.flash("nRF52840_xxAA", image.to_str().unwrap(), "hex", None, None, false).await.unwrap();
    let flash = mock.requests().into_iter().find(|r| r.path() == "/flash").unwrap();
    assert!(flash.header("content-type").unwrap().starts_with("multipart/form-data"));
    assert!(flash.body_text().contains("firmware-image-bytes"));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_person_scoped_client_errors_and_never_opens_a_person_token() {
    let mock = MockCore::start(mock_core(7)).await;
    let root = root_for(&mock, "ctr-person", None, false);
    std::fs::create_dir(root.join("run/embarch/person-token")).unwrap();
    let e = CoreClient::new_in_root(&config(), TokenScope::Person, &root).err().unwrap();
    assert!(format!("{e:#}").contains("the person's token is never in the agent's container"), "{e:#}");
    let c = CoreClient::new_in_root(&config(), TokenScope::Agent, &root).unwrap();
    c.status().await.unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn without_the_container_file_nothing_changes() {
    let mock = MockCore::start(mock_core(7)).await;
    let root = support::unique_dir("ctr-none");
    std::fs::create_dir_all(&root).unwrap();
    let cfg: CoreConfig = serde_json::from_value(json!({ "base_url": mock.base_url(), "token": "t" })).unwrap();
    let c = CoreClient::new_in_root(&cfg, TokenScope::Agent, &root).unwrap();
    assert_eq!(c.container_name(), None);
    let _ = std::fs::remove_dir_all(root);
}
