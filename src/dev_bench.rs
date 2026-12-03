//! Resolves the `embarch-dev-bench` build target this machine's bench is
//! wired to into a `resolve::Resolved`, the same shape `resolve::resolve`
//! produces for a `[[projects]]` entry — so `build.rs`'s
//! `BuildLocks`/`run_build` and `embarch-core-client`'s `CoreClient::flash`
//! are reused as-is, with no new build/flash machinery. Deliberately **not**
//! a `[[projects]]` entry itself (see `config::DevBenchConfig`'s own doc
//! comment for why): dev-bench isn't a DUT a firmware engineer or an agent
//! configures/discovers, it's EmbArch's own test rig.
//!
//! **This file used to hold the board itself as constants** — `BOARD`,
//! `CHIP`, `FLASH_FORMAT`, `BASE_ADDRESS`, all ESP32-C5 — on the premise
//! that there was exactly one dev-bench board and so nothing to resolve.
//! That premise died on 2026-08-31 when an nRF54L15DK became the bench for
//! the second time (`embarch-decision-reversals.md` row 13 was the first
//! reversal in this pair; this is its counter-reversal), and the two boards
//! disagree about every one of those four values. They now come from
//! `[dev_bench]` config, undefaulted — `config::DevBenchConfig`'s doc
//! comment has the reasoning for why no default is better than a plausible
//! one here.
//!
//! decision 32.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};

use embarch_core_client::{CoreClient, FlashResponse};
use embarch_firmware_build::zephyr;

use crate::build::BuildPlan;
use crate::config::DevBenchConfig;
use crate::resolve::Resolved;

/// The app directory within the workspace. Still a constant, and legitimately
/// so: it's `embarch-dev-bench`'s own repo layout (`workspaces/*/app` is a
/// symlink to the one shared `app/`, that repo's `spec.md` §2), identical
/// for every vendor-family workspace and not a property of any board.
const APP_DIR: &str = "app";

const BUILD_ROOT: &str = "build";

fn board_build_dir(board: &str) -> PathBuf {
    let folder: String = board
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect();
    Path::new(BUILD_ROOT).join(folder)
}

fn artifact_within_build_dir(artifact_path: &Path) -> Result<&Path> {
    artifact_path.strip_prefix(BUILD_ROOT).map_err(|_| {
        anyhow!(
            "[dev_bench] artifact_path {} must start with `{BUILD_ROOT}/`: the bench builds each board into \
             `{BUILD_ROOT}/<board>/`, and artifact_path names the image inside that folder",
            artifact_path.display()
        )
    })
}

/// Resolves `config` into a `Resolved`, ready for `build::BuildLocks::run_build`
/// and `embarch_core_client::CoreClient::flash`. Infallible today (every field is
/// either already-validated config or repo layout) — returns `Result`
/// anyway so a future check (e.g. confirming `app/` exists under
/// `source_path`) can be added without changing this function's signature.
pub fn resolve(config: &DevBenchConfig) -> Result<Resolved> {
    let build_dir = board_build_dir(&config.board);
    let artifact_path = config
        .source_path
        .join(&build_dir)
        .join(artifact_within_build_dir(&config.artifact_path)?);
    let command = vec![
        config.west_binary.display().to_string(),
        "build".to_string(),
        "-b".to_string(),
        config.board.clone(),
        "-d".to_string(),
        build_dir.display().to_string(),
        APP_DIR.to_string(),
    ];

    Ok(Resolved {
        plan: BuildPlan {
            lock_key: "dev_bench".to_string(),
            cwd: config.source_path.clone(),
            command,
            artifact_path,
            timeout_secs: config.build_timeout_secs,
            env: config.env.clone(),
            manifest: None,
        },
        chip: config.chip.clone(),
        flash_format: config.flash_format.clone(),
        base_address: crate::resolve::format_base_address(config.base_address),
        probe_serial: config.probe_serial.clone(),
        pristine: None,
        descriptor: serde_json::json!({
            "dev_bench": true,
            "board": config.board,
            "chip": config.chip,
        }),
    })
}

pub fn images_to_flash(config: &DevBenchConfig, resolved: &Resolved) -> Result<Vec<PathBuf>> {
    let build_dir = config.source_path.join(board_build_dir(&config.board));
    Ok(match zephyr::sysbuild_images(&build_dir, &resolved.flash_format)? {
        Some(images) => images,
        None => vec![resolved.plan.artifact_path.clone()],
    })
}

pub struct FlashedImage {
    pub path: PathBuf,
    pub response: FlashResponse,
}

pub struct FlashFailure {
    pub path: PathBuf,
    pub error: anyhow::Error,
}

pub async fn flash_images(
    core: &CoreClient,
    resolved: &Resolved,
    images: &[PathBuf],
    erase: bool,
) -> (Vec<FlashedImage>, Option<FlashFailure>) {
    let mut flashed = Vec::new();
    for (index, path) in images.iter().enumerate() {
        let erase_this_image = erase && index == 0;
        let result = core
            .flash(
                &resolved.chip,
                &path.display().to_string(),
                &resolved.flash_format,
                resolved.base_address.as_deref(),
                resolved.probe_serial.as_deref(),
                erase_this_image,
            )
            .await;
        match result {
            Ok(response) => flashed.push(FlashedImage { path: path.clone(), response }),
            Err(error) => return (flashed, Some(FlashFailure { path: path.clone(), error })),
        }
    }
    (flashed, None)
}

pub fn flash_value(flashed: &[FlashedImage]) -> serde_json::Value {
    let first = &flashed[0].response;
    let last = &flashed[flashed.len() - 1];
    serde_json::json!({
        "flashed": true,
        "chip": first.chip,
        "erased": first.erased,
        "firmware_path": last.path.display().to_string(),
        "firmware_paths": flashed.iter().map(|f| f.path.display().to_string()).collect::<Vec<_>>(),
    })
}

pub fn failure_text(flashed: &[FlashedImage], failure: &FlashFailure) -> String {
    if flashed.is_empty() {
        return format!("{:#}", failure.error);
    }
    let done: Vec<String> = flashed.iter().map(|f| f.path.display().to_string()).collect();
    format!(
        "{:#} (flashing {}; already flashed: {}; the images after it were not attempted)",
        failure.error,
        failure.path.display(),
        done.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// The nRF54L15DK bench: NCS, so sysbuild, so the image is a level
    /// deeper than the espressif workspace's, and a `hex` with no offset.
    fn nordic_config() -> DevBenchConfig {
        DevBenchConfig {
            source_path: PathBuf::from("/some/dev-bench/workspaces/nordic"),
            west_binary: PathBuf::from("/some/venv/bin/west"),
            board: "nrf54l15dk/nrf54l15/cpuapp".to_string(),
            chip: "nRF54L15".to_string(),
            flash_format: "hex".to_string(),
            artifact_path: PathBuf::from("build/app/zephyr/zephyr.hex"),
            base_address: None,
            build_timeout_secs: 900,
            env: Default::default(),
            probe_serial: None,
        }
    }

    /// The ESP32-C5 bench this file used to hardcode, now expressed as
    /// config — kept as a test case precisely because it is the shape the
    /// constants encoded, and it must still resolve identically.
    fn espressif_config() -> DevBenchConfig {
        DevBenchConfig {
            source_path: PathBuf::from("/some/dev-bench/workspaces/espressif"),
            west_binary: PathBuf::from("/some/venv/bin/west"),
            board: "esp32c5_devkitc/esp32c5/hpcore".to_string(),
            chip: "esp32c5".to_string(),
            flash_format: "bin".to_string(),
            artifact_path: PathBuf::from("build/zephyr/zephyr.bin"),
            base_address: Some(0x2000),
            build_timeout_secs: 900,
            env: Default::default(),
            probe_serial: None,
        }
    }

    #[test]
    fn resolves_the_declared_board_chip_and_format() {
        let resolved = resolve(&nordic_config()).unwrap();
        assert_eq!(resolved.chip, "nRF54L15");
        assert_eq!(resolved.flash_format, "hex");
        assert_eq!(resolved.base_address, None);
    }

    /// The regression that matters: the two supported benches must not
    /// resolve to each other's board, chip, format, offset or artifact path.
    /// Every one of these five differed, which is why none of them could
    /// stay a constant.
    #[test]
    fn the_two_benches_agree_about_nothing_that_used_to_be_a_constant() {
        let nordic = resolve(&nordic_config()).unwrap();
        let espressif = resolve(&espressif_config()).unwrap();

        assert_ne!(nordic.chip, espressif.chip);
        assert_ne!(nordic.flash_format, espressif.flash_format);
        assert_ne!(nordic.base_address, espressif.base_address);
        assert_ne!(nordic.descriptor["board"], espressif.descriptor["board"]);
        assert_ne!(
            nordic.plan.artifact_path.file_name(),
            espressif.plan.artifact_path.file_name()
        );
    }

    /// A `bin` bench's offset survives the trip as the hex string Core's
    /// `/flash` wants, rather than as a decimal integer.
    #[test]
    fn a_bin_benchs_base_address_is_formatted_the_way_core_expects() {
        let resolved = resolve(&espressif_config()).unwrap();
        assert_eq!(resolved.base_address.as_deref(), Some("0x2000"));
    }

    #[test]
    fn build_command_and_artifact_path_use_the_configured_source_path() {
        let resolved = resolve(&nordic_config()).unwrap();
        assert_eq!(
            resolved.plan.cwd,
            PathBuf::from("/some/dev-bench/workspaces/nordic")
        );
        assert_eq!(
            resolved.plan.command,
            vec![
                "/some/venv/bin/west",
                "build",
                "-b",
                "nrf54l15dk/nrf54l15/cpuapp",
                "-d",
                "build/nrf54l15dk_nrf54l15_cpuapp",
                "app"
            ]
        );
        assert_eq!(
            resolved.plan.artifact_path,
            PathBuf::from("/some/dev-bench/workspaces/nordic/build/nrf54l15dk_nrf54l15_cpuapp/app/zephyr/zephyr.hex"
            )
        );
    }

    fn nrf52840_config() -> DevBenchConfig {
        DevBenchConfig {
            board: "nrf52840dk/nrf52840".to_string(),
            chip: "nRF52840_xxAA".to_string(),
            ..nordic_config()
        }
    }

    fn build_folder_of(resolved: &Resolved) -> String {
        let at = resolved.plan.command.iter().position(|a| a == "-d").unwrap();
        resolved.plan.command[at + 1].clone()
    }

    #[test]
    fn two_boards_in_one_workspace_build_into_their_own_folders() {
        let a = resolve(&nordic_config()).unwrap();
        let b = resolve(&nrf52840_config()).unwrap();
        assert_eq!(a.plan.cwd, b.plan.cwd);
        assert_eq!(build_folder_of(&a), "build/nrf54l15dk_nrf54l15_cpuapp");
        assert_eq!(build_folder_of(&b), "build/nrf52840dk_nrf52840");
        assert_ne!(build_folder_of(&a), build_folder_of(&b));
        assert!(a.plan.command.iter().any(|x| x == "nrf54l15dk/nrf54l15/cpuapp"));
        assert!(b.plan.command.iter().any(|x| x == "nrf52840dk/nrf52840"));
    }

    #[test]
    fn each_boards_artifact_is_inside_the_folder_its_build_wrote() {
        for config in [nordic_config(), nrf52840_config(), espressif_config()] {
            let resolved = resolve(&config).unwrap();
            let folder = config.source_path.join(build_folder_of(&resolved));
            assert!(resolved.plan.artifact_path.starts_with(&folder));
            assert_eq!(
                resolved.plan.artifact_path.strip_prefix(&folder).unwrap(),
                config.artifact_path.strip_prefix("build").unwrap()
            );
        }
    }

    #[test]
    fn an_artifact_path_outside_build_is_refused() {
        let mut config = nordic_config();
        config.artifact_path = PathBuf::from("out/app/zephyr/zephyr.hex");
        let err = resolve(&config).err().unwrap().to_string();
        assert!(err.contains("must start with `build/`"), "{err}");
    }

    #[test]
    fn lock_key_is_stable_regardless_of_config_contents() {
        // Only one dev-bench build can ever be in flight at a time — unlike
        // a DUT project's lock_key (which varies per target so unrelated
        // builds don't serialize against each other), dev-bench's is a
        // fixed constant since there's only ever one. Still true now that
        // *which* board it is varies: the bench is one at a time.
        assert_eq!(resolve(&nordic_config()).unwrap().plan.lock_key, "dev_bench");
        assert_eq!(
            resolve(&espressif_config()).unwrap().plan.lock_key,
            "dev_bench"
        );
    }
}
