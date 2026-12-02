use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

// `CoreConfig` (base_url/host/port/token/token_env/*_timeout_secs) and its
// `resolve_token`/`is_auto` moved into the shared `embarch-core-client`
// crate 2026-08-24 — `embarch-ui` decision 5's resolution — so embarch-api
// and embarch-ui depend on one implementation of "how do I reach
// embarch-core" rather than each
// carrying their own. Re-exported here so `crate::config::CoreConfig`
// keeps working unchanged for every existing caller in this repo.
pub use embarch_core_client::CoreConfig;

fn default_build_timeout_secs() -> u64 {
    300
}

/// How a project's build command / chip / artifact path are determined
/// (decision 12). `Static` is the default and today's
/// fully-unchanged schema; `ZephyrWest` defers all of that to a live,
/// per-call scan (`zephyr.rs`) instead of a hand-maintained config entry.
#[derive(Debug, Default, Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
pub enum Discovery {
    #[default]
    Static,
    ZephyrWest,
}

/// A per-project **base** target selection for a `discovery =
/// "zephyr-west"` project (decision 20). Every field is
/// optional: what is set here fills in the corresponding call-time param
/// when the call omits it, and a call that names a field wins over this one
/// for that field alone.
///
/// **Why it exists**, stated rather than left implicit: decision 12's
/// narrowing resolves a selection against a *live* scan, so a repo with
/// exactly one board resolves a bare `build` today and starts erroring
/// `Ambiguous` the moment a second board lands — the behaviour of an
/// unchanged call changing because somebody else's commit grew the repo.
/// Pinning the common case here makes that growth a non-event.
#[derive(Debug, Default, Deserialize, Clone)]
pub struct DefaultTarget {
    #[serde(default)]
    pub board: Option<String>,
    #[serde(default)]
    pub variant: Option<String>,
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default)]
    pub app: Option<String>,
}

impl DefaultTarget {
    /// True when the table was written but says nothing — `validate()`
    /// refuses that rather than accepting a no-op an operator plainly meant
    /// to fill in.
    fn is_empty(&self) -> bool {
        self.board.is_none()
            && self.variant.is_none()
            && self.revision.is_none()
            && self.app.is_none()
    }
}

/// How this project's DUT is bootloaded over MCUboot serial recovery
/// (decision 80; `embarch-core` decision 77). Every field is a fact about the
/// DUT's firmware, so each is declared here rather than guessed, and the table
/// may be left out entirely: a DUT already sitting in its bootloader needs
/// none of it.
#[derive(Debug, Default, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BootloadConfig {
    /// Typed at the application's shell to reboot it into serial recovery.
    /// Absent, the DUT must already be in its bootloader when a bootload
    /// starts.
    #[serde(default)]
    pub entry_command: Option<String>,
    /// What ends the entry command's line: `lf`, `cr` or `crlf`. Core sends
    /// `lf` when absent.
    #[serde(default)]
    pub entry_line_ending: Option<String>,
    /// The signed image's file name inside the application image's `zephyr/`
    /// output directory. Defaults to [`DEFAULT_BOOTLOAD_ARTIFACT`].
    #[serde(default)]
    pub artifact: Option<String>,
    /// The DUT's `CONFIG_BOOT_SERIAL_MAX_RECEIVE_SIZE`. Serial recovery cannot
    /// report it, and it is the throughput: a 200 KB image is 207 requests at
    /// 1,024 and 1,423 at the conservative default used when it is absent
    /// (`embarch-smp` decision 7).
    #[serde(default)]
    pub buffer_size: Option<u32>,
}

/// One command of a named bench snapshot (`[projects.snapshots.<name>]`,
/// decision 89): the same four fields a `bench_exchange` step takes.
#[derive(Debug, Default, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SnapshotStep {
    pub signal: String,
    pub write: String,
    #[serde(default)]
    pub until: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub delay_ms: Option<u64>,
}

/// A named list of status commands across signals, run by
/// `bench_exchange`'s `snapshot` param and answered in its timeline shape.
#[derive(Debug, Default, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SnapshotConfig {
    pub steps: Vec<SnapshotStep>,
    /// Signals recorded while the snapshot runs.
    #[serde(default)]
    pub listen: Vec<String>,
    #[serde(default)]
    pub tail_ms: Option<u64>,
}

impl SnapshotConfig {
    /// Structural checks only. Whether each signal is declared is Core's
    /// to say and is checked when the snapshot runs (decision 89).
    fn validate(&self, project: &str, name: &str) -> Result<()> {
        let at = format!("project '{project}' snapshot '{name}'");
        if name.trim().is_empty() {
            bail!("project '{project}' has a snapshot with an empty name");
        }
        if self.steps.is_empty() {
            bail!("{at} has no steps");
        }
        for (i, s) in self.steps.iter().enumerate() {
            if s.signal.trim().is_empty() || s.write.trim().is_empty() {
                bail!("{at} step {} needs a non-empty signal and write", i + 1);
            }
            if s.until.as_deref().is_some_and(|u| u.is_empty()) {
                bail!("{at} step {} has an empty until; remove it or give the text to wait for", i + 1);
            }
        }
        if self.listen.iter().any(|l| l.trim().is_empty()) {
            bail!("{at} has an empty signal name in listen");
        }
        Ok(())
    }
}

/// What `imgtool` writes beside `zephyr.bin` when a build has MCUboot.
pub const DEFAULT_BOOTLOAD_ARTIFACT: &str = "zephyr.signed.bin";

/// The name a call uses for a project's build with no variant, as in
/// `vs = "default"`. Reserved: no `[projects.build_variants.<name>]` may
/// take it.
pub const DEFAULT_BUILD_VARIANT: &str = "default";

/// The longest build variant name; it becomes part of a directory name.
const MAX_BUILD_VARIANT_NAME: usize = 40;

/// `[projects.build_variants.<name>]`: one named build of the project's
/// image, with Kconfig fragments, devicetree overlays and CMake defines on
/// top of the default, built in a directory of its own (decision 103).
/// Unknown keys are refused, so a misspelt list fails at load instead of
/// building the default image under the variant's name.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BuildVariant {
    /// Kconfig fragments, `EXTRA_CONF_FILE`. Zephyr resolves a relative path
    /// against the application directory.
    #[serde(default)]
    pub extra_conf_files: Vec<String>,
    /// Devicetree overlays, `EXTRA_DTC_OVERLAY_FILE`, resolved the same way.
    #[serde(default)]
    pub overlays: Vec<String>,
    /// `NAME=VALUE` pairs, each passed as `-DNAME=VALUE`.
    #[serde(default)]
    pub defines: Vec<String>,
}

impl BuildVariant {
    /// The CMake arguments this variant adds after `west build`'s `--`.
    pub fn cmake_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if !self.extra_conf_files.is_empty() {
            args.push(format!("-DEXTRA_CONF_FILE={}", self.extra_conf_files.join(";")));
        }
        if !self.overlays.is_empty() {
            args.push(format!("-DEXTRA_DTC_OVERLAY_FILE={}", self.overlays.join(";")));
        }
        args.extend(self.defines.iter().map(|d| format!("-D{d}")));
        args
    }

    fn validate(&self, project: &str, name: &str) -> Result<()> {
        let at = format!("project '{project}' [projects.build_variants.{name}]");
        if name == DEFAULT_BUILD_VARIANT {
            bail!("{at}: \"{DEFAULT_BUILD_VARIANT}\" is reserved for the build with no variant; rename it");
        }
        let name_ok = !name.is_empty()
            && name.len() <= MAX_BUILD_VARIANT_NAME
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !name_ok {
            bail!(
                "{at}: a build variant name is 1 to {MAX_BUILD_VARIANT_NAME} letters, digits, '-' or '_', \
                 because it names a build directory"
            );
        }
        if self.extra_conf_files.is_empty() && self.overlays.is_empty() && self.defines.is_empty() {
            bail!(
                "{at} sets none of extra_conf_files, overlays or defines, so it would build the default \
                 image in a second directory; give it one or remove it"
            );
        }
        let items = self.extra_conf_files.iter().chain(&self.overlays).chain(&self.defines);
        if let Some(bad) = items.clone().find(|v| v.trim().is_empty() || v.contains(';')) {
            bail!("{at} has the entry \"{bad}\"; an entry is one non-empty path or define, and ';' would split it in CMake's list");
        }
        if let Some(bad) = self.defines.iter().find(|d| d.starts_with('-') || d.split_once('=').is_none_or(|(n, _)| n.is_empty())) {
            bail!("{at} has the define \"{bad}\"; write NAME=VALUE, without the -D");
        }
        Ok(())
    }
}

/// Whether a `static` project's command is a plain `west build` this crate
/// can append a build directory and CMake arguments to, with its artifact
/// under west's default `build/`, so the same relative path finds it inside
/// another directory. Build variants need it (decision 103), and so does
/// `build --each`, which also adds a module override (decision 104). `needs`
/// names which, for the error.
pub fn require_plain_west_build(project: &ProjectConfig, needs: &str) -> Result<()> {
    let command = project.build_command.as_deref().unwrap_or_default();
    let is_west = command.first().is_some_and(|p| {
        Path::new(p)
            .file_stem()
            .is_some_and(|s| s.eq_ignore_ascii_case("west"))
    }) && command.get(1).map(String::as_str) == Some("build");
    let claims_dir = command
        .iter()
        .any(|a| a == "-d" || a == "--" || a == "--build-dir" || a.starts_with("--build-dir=") || (a.starts_with("-d") && a.len() > 2));
    let under_build = project
        .artifact_path
        .as_deref()
        .and_then(|p| p.components().next())
        .is_some_and(|c| c.as_os_str() == "build");
    if is_west && !claims_dir && under_build {
        return Ok(());
    }
    bail!(
        "project '{}' (discovery = \"static\") {needs}, which needs a build_command that \
         runs `west build` directly (program west, first argument build) with no -d/--build-dir and no \
         `--`, and an artifact_path under build/: this crate adds its own `-d` and CMake arguments, \
         and finds the artifact at the same path inside that directory. A command wrapped in a shell, \
         or one that already names its build directory, cannot be extended without guessing; set \
         discovery = \"zephyr-west\" instead",
        project.name
    )
}

impl BootloadConfig {
    pub fn artifact(&self) -> &str {
        self.artifact.as_deref().unwrap_or(DEFAULT_BOOTLOAD_ARTIFACT)
    }

    fn validate(&self, project: &str) -> Result<()> {
        if let Some(ending) = &self.entry_line_ending {
            if !matches!(ending.as_str(), "lf" | "cr" | "crlf") {
                bail!("project '{project}' has [projects.bootload] entry_line_ending = \"{ending}\"; expected \"lf\", \"cr\" or \"crlf\"");
            }
        }
        if self.entry_command.as_deref().is_some_and(|c| c.trim().is_empty()) {
            bail!("project '{project}' has an empty [projects.bootload] entry_command; remove it if the DUT has none");
        }
        if let Some(artifact) = &self.artifact {
            if artifact.is_empty() || artifact.contains(['/', '\\']) {
                bail!(
                    "project '{project}' has [projects.bootload] artifact = \"{artifact}\"; it is a file name \
                     inside the application image's zephyr/ directory, not a path"
                );
            }
        }
        // A buffer at or under the frame's own 4 bytes of length and CRC can
        // carry nothing; Core refuses it too, but a config error says so at
        // startup rather than at the first bootload.
        if self.buffer_size.is_some_and(|b| b <= 4) {
            bail!("project '{project}' has [projects.bootload] buffer_size {}, which cannot carry a frame", self.buffer_size.unwrap());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProjectConfig {
    pub name: String,
    pub source_path: PathBuf,
    #[serde(default)]
    pub discovery: Discovery,
    #[serde(default)]
    pub build_cwd: Option<PathBuf>,
    /// Required when `discovery = "static"` (the default); absent for
    /// `discovery = "zephyr-west"`, where it's assembled per call instead
    /// (`zephyr::build_command`).
    #[serde(default)]
    pub build_command: Option<Vec<String>>,
    /// Required when `discovery = "static"`; absent for `zephyr-west`,
    /// where it's computed per call (`zephyr::artifact_path`).
    #[serde(default)]
    pub artifact_path: Option<PathBuf>,
    /// Required when `discovery = "static"`; absent for `zephyr-west`,
    /// where it's resolved per call via Core's `POST /resolve-chip`
    /// (`embarch-core` decision 8).
    #[serde(default)]
    pub chip: Option<String>,
    pub flash_format: String,
    /// Flash offset for this project's artifact (decision 42),
    /// passed straight through to Core's `POST /flash` — a **build-config
    /// fact of the project**, not a per-call parameter, for the same reason
    /// `flash_format` isn't one: an agent should never have to know or
    /// supply a hex number to flash a board.
    ///
    /// Required in practice for a `flash_format = "bin"` project, which has
    /// no self-describing load address of its own
    /// (`embarch-core` decision 18); silently ignored by Core
    /// for a self-locating format like `hex`/`elf`, so leaving it set across
    /// a format change is harmless.
    ///
    /// Opaque pass-through — deliberately **not** validated here against the
    /// target's memory map, same posture `chip`/`flash_format` already have
    /// (§3 decision 8). Written as a TOML integer, hex literal included
    /// (`base_address = 0x2000`); `resolve.rs` formats it back to the hex
    /// string Core's endpoint takes.
    #[serde(default)]
    pub base_address: Option<u64>,
    #[serde(default = "default_build_timeout_secs")]
    pub build_timeout_secs: u64,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub serial_port: Option<String>,
    #[serde(default)]
    pub serial_baud: Option<u32>,
    /// Disambiguates this project's own debug probe when more than one is
    /// attached (`embarch-core` decision 9) — matched against
    /// `ProbeInfo.serial_number` (`status`'s own `probes` list). Documented
    /// in this file's own §4 table since that decision was written, but
    /// never actually wired up here until dev-bench's own build/flash
    /// pipeline made a second real probe common enough to need it for real.
    #[serde(default)]
    pub probe_serial: Option<String>,
    /// `discovery = "zephyr-west"` only: the `west` binary to invoke (often
    /// not on bare `PATH` — see `config.example.toml`). **Refused outright
    /// for a `static` project**, which assembles no west argv (decision 20).
    #[serde(default)]
    pub west_binary: Option<PathBuf>,
    /// `discovery = "zephyr-west"` only: parent directory under which each
    /// distinct target gets its own build subdirectory
    /// (`embarch-umbrella` decision 10's no-shared-build-dir
    /// rule), named by `zephyr::Target::build_dir_name`. **Refused outright
    /// for a `static` project**, whose build directory is its
    /// `build_command`'s own business (decision 20).
    #[serde(default)]
    pub build_dir_root: Option<PathBuf>,
    /// `[[projects.targets]]`, **retired** (decision 53).
    /// Decision 12 added it as a selectable menu for a `static` project and
    /// nothing was ever wired to select from it: a build runs the
    /// project-level `build_command` regardless, and decision 51 made every
    /// selection param a `static` project takes an outright refusal — so
    /// the config advertised a menu whose every entry was rejected.
    ///
    /// The field survives **only so a config that still declares one is
    /// refused by name** rather than parsed into something nothing reads:
    /// decision 51's reject-rather-than-ignore posture, applied at load
    /// instead of per call. `toml::Value` because this crate no longer has
    /// an opinion about a row's shape — every shape of it is equally
    /// retired.
    #[serde(default, rename = "targets")]
    pub retired_targets: Vec<toml::Value>,
    /// `soc_chip_overrides`, **retired unbuilt** (decision 13). It was
    /// described in `interfaces/config.md` and in decision 13 as a
    /// per-project `{soc, chip}` list consulted *before* Core's
    /// `POST /resolve-chip`, and nothing ever deserialized it: with no
    /// `deny_unknown_fields` on this struct, a config declaring the key
    /// parsed and dropped it in silence on **both** discovery kinds.
    ///
    /// Retired rather than built, because the short-circuit was the whole
    /// design and the short-circuit is what makes it wrong: Core validates
    /// every mapping against probe-rs's own registry (`embarch-core`
    /// decision 8) and a hit here would skip that check, so a typo would
    /// reach `/flash` as a real chip name and attach the wrong physical
    /// target. An unmapped SoC stops at Core's 404, which names it.
    ///
    /// The field survives **only so a config written from the old doc is
    /// refused by name** rather than dropped silently — the same posture
    /// decision 53 gave `[[projects.targets]]`. `toml::Value` for the same
    /// reason: every shape of it is equally retired.
    #[serde(default, rename = "soc_chip_overrides")]
    pub retired_soc_chip_overrides: Option<toml::Value>,
    /// Only meaningful for `discovery = "zephyr-west"`: the `-S` snippets a
    /// build uses when a call omits `snippets` entirely (`resolve::Selection`).
    /// Exists because a repo's normal dev build often always wants the same
    /// snippet(s) (e.g. this repo's own prior static config always built
    /// with `-S ble-shell`) — without this, moving that project to
    /// `zephyr-west` would silently drop it on every call unless a caller
    /// remembered to pass `snippets` by hand every time. **Refused outright
    /// for a `static` project**, which honours no snippet at all
    /// (decision 20).
    #[serde(default)]
    pub default_snippets: Vec<String>,
    /// Only meaningful for `discovery = "zephyr-west"`: the base
    /// (board, variant, revision, app) selection a call narrows from
    /// (decision 20). See `DefaultTarget`; refused outright
    /// for a `static` project, which honours no selection at all
    /// (decision 51).
    #[serde(default)]
    pub default_target: Option<DefaultTarget>,
    /// Only meaningful for `discovery = "zephyr-west"`: extra `west build`
    /// flags (e.g. `-p always` for a pristine rebuild) applied when a call
    /// omits `extra_args` entirely (`resolve::Selection`). Opaque, unlike
    /// `default_snippets` — there's no real-file list to validate arbitrary
    /// flags against, so these are passed straight through to `west build`,
    /// same posture `discovery = "static"`'s `build_command` already has for
    /// its whole argv. **Refused outright for a `static` project**, whose
    /// argv is configured in full and takes nothing appended (decision 20).
    #[serde(default)]
    pub default_extra_args: Vec<String>,
    /// How to produce **this project's own firmware version string**, run in
    /// `source_path`, for `run_study --reflash dut|both`
    /// (decision 40). Defaults to
    /// `["git", "describe", "--always", "--dirty", "--abbrev=8"]` — the same
    /// invocation `embarch-dev-bench`'s own build embeds and
    /// `embarch-umbrella`'s doctor check 13 compares against, so the default
    /// is the suite's existing convention rather than a new one.
    ///
    /// **Declared, not inferred, and the distinction is the point.** There is
    /// no readback path from a DUT — this string describes the *tree that was
    /// built*, and EmbArch has no way to confirm the image actually embeds
    /// it. If a project's build stamps something else (a `VERSION` file, a
    /// CI-supplied tag), declare the command that produces that instead;
    /// EmbArch is not going to guess at it, for the same reason
    /// `embarch-study-designer` decision 35 keeps firmware
    /// semantics out of anything this suite derives on its own.
    ///
    /// Only ever consulted when a run actually reflashes the DUT. A project
    /// nobody reflashes through `run_study` never needs it.
    #[serde(default)]
    pub version_command: Option<Vec<String>>,
    /// `[projects.bootload]`: how this DUT is bootloaded, for `bootload` and
    /// `build_and_bootload`. Absent is the same as an empty table.
    #[serde(default)]
    pub bootload: Option<BootloadConfig>,
    /// `[projects.snapshots.<name>]`: named status-command lists for
    /// `bench_exchange`'s `snapshot` param (decision 89).
    #[serde(default)]
    pub snapshots: HashMap<String, SnapshotConfig>,
    /// `[projects.build_variants.<name>]`, for both discovery kinds
    /// (decision 103). Sorted, so a listing is stable.
    #[serde(default)]
    pub build_variants: std::collections::BTreeMap<String, BuildVariant>,
    /// The config file this project was loaded from, set by
    /// [`Config::load_from_path`]; named in an unknown-build-variant refusal.
    #[serde(skip)]
    pub config_path: Option<PathBuf>,
}

impl ProjectConfig {
    /// The directory the build command should run in: `source_path` joined
    /// with `build_cwd` if set, else `source_path` itself. Only meaningful
    /// for `discovery = "static"` — a `zephyr-west` project's build
    /// directory is per-target (`zephyr::Target::build_dir_name`), not
    /// project-wide.
    pub fn build_dir(&self) -> PathBuf {
        match &self.build_cwd {
            Some(cwd) => self.source_path.join(cwd),
            None => self.source_path.clone(),
        }
    }

    /// The artifact path resolved relative to the build directory. Only
    /// meaningful for `discovery = "static"`; panics if `artifact_path` is
    /// unset, which `validate()` already guarantees can't happen for a
    /// `static` project.
    pub fn resolved_artifact_path(&self) -> PathBuf {
        self.build_dir().join(
            self.artifact_path
                .as_ref()
                .expect("static project always has artifact_path (validate() enforces this)"),
        )
    }

    pub fn is_zephyr_west(&self) -> bool {
        self.discovery == Discovery::ZephyrWest
    }
}

/// The dev-bench build target this machine's bench is wired to —
/// deliberately still not a `[[projects]]` entry (decision
/// 32): a DUT project is something a firmware
/// engineer or an agent adds/discovers per repo, and dev-bench remains
/// EmbArch's own test rig, one at a time, addressed by no project name.
///
/// **What changed 2026-08-31: which board it is stopped being a constant.**
/// `board`/`chip`/`flash_format`/`artifact_path` used to live in
/// `dev_bench.rs` as hardcoded ESP32-C5 values, on the premise that there
/// was exactly one dev-bench board this suite would ever know about. That
/// premise has now been falsified twice by the same physical bench: the
/// nRF54L15DK was the original target, the ESP32-C5 replaced it when the DK
/// broke (`embarch-decision-reversals.md` row 13), and an nRF54L15DK is the
/// bench again as of this date. The two boards disagree about every one of
/// those four facts — different west board target, different probe-rs chip,
/// `hex` vs a `bin` needing a `base_address`, and (because NCS defaults to
/// sysbuild and vanilla Zephyr doesn't) even a different artifact path
/// under `build/`.
///
/// So they are declared here, and **none of them is optional or defaulted**.
/// A default would have to pick one of the two boards, and picking wrong
/// means flashing the wrong image through the wrong debug interface at the
/// wrong chip — the exact class of silent-wrong-answer this suite refuses
/// to guess at elsewhere (decision 15's
/// `artifact_path_for_core` retrospective). A missing field is a startup
/// error naming it, which is cheap; a wrong default is not.
#[derive(Debug, Deserialize)]
pub struct DevBenchConfig {
    /// Absolute path to the `embarch-dev-bench` workspace this bench builds
    /// from — one of that repo's `workspaces/*` (per-vendor-family, see its
    /// own `spec.md` §2), matching `board` below. Not auto-derived from a
    /// sibling-repo convention at runtime: an explicit, declared fact, same
    /// posture every DUT project's own `source_path` already has,
    /// deliberately not guessed the way an earlier `artifact_path_for_core`
    /// UNC-guessing scheme was (decision 15's retrospective
    /// on exactly that class of mistake).
    pub source_path: PathBuf,
    /// The west board target to build (e.g.
    /// `"nrf54l15dk/nrf54l15/cpuapp"`, `"esp32c5_devkitc/esp32c5/hpcore"`).
    /// Must be one `app/boards/` in `embarch-dev-bench` carries a `.conf`
    /// fragment for — the shared `app/` builds for any board, but only a
    /// board with that fragment gets the BLE/logging Kconfig this firmware
    /// actually needs.
    pub board: String,
    /// The probe-rs chip target Core attaches as (e.g. `"nRF54L15"`,
    /// `"esp32c5"`). Distinct from `board`: one names a Zephyr build target,
    /// the other names silicon to a debug probe, and neither is derivable
    /// from the other by anything this crate should be inventing.
    pub chip: String,
    /// `"hex"` or `"bin"` — what `artifact_path` below points at, and what
    /// Core's `/flash` is told to expect.
    pub flash_format: String,
    /// Where the flashable artifact lands, **relative to `source_path`**.
    /// Declared rather than derived because it genuinely varies by more
    /// than `flash_format`: NCS turns sysbuild on by default, which moves
    /// the image down a level (`build/app/zephyr/zephyr.hex`), while the
    /// vanilla-Zephyr espressif workspace has no sysbuild and leaves it at
    /// `build/zephyr/zephyr.bin`.
    pub artifact_path: PathBuf,
    /// Flash offset for the image, written as a TOML hex literal
    /// (`base_address = 0x2000`). Only meaningful for `flash_format =
    /// "bin"` (`embarch-core` decision 18) — and
    /// [`Config::validate`] *requires* it there, since a `bin` written at
    /// the wrong offset is a bricked bench, not an error message.
    #[serde(default)]
    pub base_address: Option<u64>,
    /// The `west` binary to invoke — often not on bare `PATH` (see
    /// `config.example.toml`), same reasoning as a `discovery = "zephyr-west"`
    /// project's own `west_binary` field.
    pub west_binary: PathBuf,
    #[serde(default = "default_build_timeout_secs")]
    pub build_timeout_secs: u64,
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Disambiguates dev-bench's own debug probe from a DUT's, whenever both
    /// are attached at once (`embarch-core` decision 9) — a
    /// real, not hypothetical, need the moment a DUT probe is also plugged
    /// in: Core's default `open_first_probe()` isn't guaranteed to pick the
    /// right one, and picking wrong fails outright (wrong debug interface
    /// for the wrong chip), not silently. Find it via embarch-api's own
    /// `status` tool/CLI subcommand's `probes` list.
    #[serde(default)]
    pub probe_serial: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Config {
    pub core: CoreConfig,
    #[serde(default, rename = "projects")]
    pub projects: Vec<ProjectConfig>,
    /// Absent means dev-bench build/flash tools are unavailable — a clear
    /// "not configured" error rather than a silent no-op or a guessed path.
    #[serde(default)]
    pub dev_bench: Option<DevBenchConfig>,
    /// `[publish]`: where `publish` writes a run's zip. **No default**
    /// (`embarch-api` decision 112): absent, `publish` refuses and says how to
    /// set it.
    #[serde(default)]
    pub publish: Option<PublishConfig>,
}

/// `[publish]`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishConfig {
    /// The local folder a published zip is written to. Created if its parent
    /// exists.
    pub folder: PathBuf,
}

impl Config {
    pub fn load_from_path(path: &Path) -> Result<Config> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config file at {}", path.display()))?;
        let mut config: Config = toml::from_str(&raw)
            .with_context(|| format!("failed to parse config file at {}", path.display()))?;
        for project in &mut config.projects {
            project.config_path = Some(path.to_path_buf());
        }
        config.validate()?;
        Ok(config)
    }

    pub fn project(&self, name: &str) -> Result<&ProjectConfig> {
        self.projects
            .iter()
            .find(|p| p.name == name)
            .with_context(|| {
                let known: Vec<&str> = self.projects.iter().map(|p| p.name.as_str()).collect();
                format!("no project named '{name}' in config (known projects: {known:?})")
            })
    }

    fn validate(&self) -> Result<()> {
        self.core.resolve_token().context("invalid [core] config")?;

        if let Some(dev_bench) = &self.dev_bench {
            if !dev_bench.source_path.exists() {
                bail!(
                    "[dev_bench] has source_path {} which does not exist",
                    dev_bench.source_path.display()
                );
            }
            // Same pairing rule `[[projects]]` entries live under, applied
            // here for the first time now that dev-bench's format is
            // declared rather than a constant: a raw `bin` carries no
            // addresses of its own, so an absent offset is not "flash it at
            // 0", it is "nobody said where this goes". Refuse at startup
            // rather than let Core pick.
            match dev_bench.flash_format.as_str() {
                "bin" => {
                    if dev_bench.base_address.is_none() {
                        bail!(
                            "[dev_bench] has flash_format = \"bin\" but no base_address — a raw \
                             binary has no load address in it, so the flash offset has to be \
                             declared (e.g. base_address = 0x2000)"
                        );
                    }
                }
                "hex" => {
                    if dev_bench.base_address.is_some() {
                        bail!(
                            "[dev_bench] has flash_format = \"hex\" and a base_address — a hex \
                             image carries its own addresses, so an offset here would be \
                             ignored rather than honoured; remove it"
                        );
                    }
                }
                other => bail!(
                    "[dev_bench] has flash_format = \"{other}\", which is not one of \"hex\" or \"bin\""
                ),
            }
        }

        let mut seen = std::collections::HashSet::new();
        for project in &self.projects {
            if !seen.insert(project.name.as_str()) {
                bail!("duplicate project name '{}' in config", project.name);
            }
            if !project.source_path.exists() {
                bail!(
                    "project '{}' has source_path {} which does not exist",
                    project.name,
                    project.source_path.display()
                );
            }
            if let Some(bootload) = &project.bootload {
                bootload.validate(&project.name)?;
            }
            for (name, snap) in &project.snapshots {
                snap.validate(&project.name, name)?;
            }
            for (name, variant) in &project.build_variants {
                variant.validate(&project.name, name)?;
            }
            if !project.build_variants.is_empty() && project.discovery == Discovery::Static {
                require_plain_west_build(project, "declares build_variants")?;
            }

            // Decision 53: `[[projects.targets]]` is retired, and a config
            // that still carries rows fails here naming it rather than
            // loading into a field nothing reads. Checked for both
            // discovery kinds — the menu was never honourable for either —
            // and deliberately *above* the `match` below, so the one
            // invariant lives in one place and a config carrying both rows
            // and a per-kind field error hears about the retired menu
            // first. Only the remediation branches, because the two kinds
            // migrate off the menu in opposite directions: decision 12
            // forbids a `zephyr-west` project the very fields a `static`
            // project must move its rows into, so a shared tail is
            // guaranteed to misadvise one of them (task `api/015`).
            if !project.retired_targets.is_empty() {
                let advice = match project.discovery {
                    Discovery::Static => {
                        "A build runs the project's own build_command regardless, and a static \
                         project refuses board/variant/revision/app/snippets/extra_args outright, \
                         so the menu advertised a choice that did not exist. Declare one \
                         [[projects]] entry per target instead, each with its own \
                         name/build_command/chip/artifact_path; a Zephyr/west repo can set \
                         discovery = \"zephyr-west\" and have its targets discovered live per call"
                    }
                    Discovery::ZephyrWest => {
                        "This project already discovers its targets live from the repo on every \
                         call, so the rows were a second, stale copy of what west reports. Delete \
                         them: a caller picks a target with board/variant/revision/app on the call \
                         itself, and [projects.default_target] sets the one used when a call names \
                         none. Do not move them into build_command/chip/artifact_path — a \
                         discovery = \"zephyr-west\" project is refused those three fields \
                         outright, because caching them is the staleness this discovery kind \
                         exists to eliminate"
                    }
                };
                bail!(
                    "project '{}' declares [[projects.targets]], which is retired. Nothing ever \
                     selected a row. {advice}",
                    project.name
                );
            }

            // Decision 13: `soc_chip_overrides` is retired unbuilt. Nothing
            // ever deserialized it, so a config written from the interface
            // doc set it and was silently ignored on *both* discovery
            // kinds. Refused here for both, for the retired menu's reason
            // one branch up — the author believed it did something — and
            // with a remedy that is a real place to put the answer rather
            // than a second dead end.
            if project.retired_soc_chip_overrides.is_some() {
                bail!(
                    "project '{}' declares soc_chip_overrides, which is retired and was never \
                     built — nothing ever read the key, on either discovery kind. An unmapped SoC \
                     stops at embarch-core's 404, which names the SoC: add the mapping to Core's \
                     own SoC->chip table, where it is checked against probe-rs's registry and \
                     every project on every machine gets it, instead of one config disagreeing \
                     with the rest. `embarch-core chip-list <filter>` finds the target string. \
                     Remove the key",
                    project.name
                );
            }

            match project.discovery {
                Discovery::Static => {
                    if project.build_command.as_ref().is_none_or(|c| c.is_empty()) {
                        bail!(
                            "project '{}' (discovery = \"static\") has no build_command",
                            project.name
                        );
                    }
                    if project.chip.is_none() {
                        bail!(
                            "project '{}' (discovery = \"static\") has no chip",
                            project.name
                        );
                    }
                    if project.artifact_path.is_none() {
                        bail!(
                            "project '{}' (discovery = \"static\") has no artifact_path",
                            project.name
                        );
                    }
                    // Decision 51: a static project refuses every selection
                    // field on a *call*, so a config that cannot ever be
                    // honoured fails at load, the cheapest place to learn
                    // it. **The whole class, not just `default_target`**
                    // (decision 20): the other four were equally
                    // unhonourable here and loaded silently, which is an
                    // asymmetry nobody decided and a trap for the next
                    // field added. One shared remedy is honest here —
                    // unlike the retired-menu branch above, where the two
                    // discovery kinds migrate in opposite directions, every
                    // one of these moves the same way.
                    let unhonourable: Vec<&str> = [
                        ("default_target", project.default_target.is_some()),
                        ("default_snippets", !project.default_snippets.is_empty()),
                        (
                            "default_extra_args",
                            !project.default_extra_args.is_empty(),
                        ),
                        ("west_binary", project.west_binary.is_some()),
                        ("build_dir_root", project.build_dir_root.is_some()),
                    ]
                    .into_iter()
                    .filter_map(|(name, set)| set.then_some(name))
                    .collect();
                    if !unhonourable.is_empty() {
                        // `west_binary` and `build_dir_root` are exactly the
                        // two fields the `zephyr-west` arm *requires*, so
                        // when one of them is the offender a fixed "adding
                        // west_binary and build_dir_root" tail told the
                        // operator to add back the field the same sentence
                        // had just told them to remove (task `api/019`).
                        // Switching kinds *keeps* such a field; only this
                        // tail varies, and no fourth posture is introduced.
                        let (kept, needed): (Vec<&str>, Vec<&str>) =
                            ["west_binary", "build_dir_root"]
                                .into_iter()
                                .partition(|f| unhonourable.contains(f));
                        let requires_tail = match (kept.as_slice(), needed.as_slice()) {
                            ([], needed) => {
                                format!("adding {}, which it requires", needed.join(" and "))
                            }
                            (kept, []) => {
                                format!("keeping {}, which it requires", kept.join(" and "))
                            }
                            (kept, needed) => format!(
                                "keeping {} and adding {}, both of which it requires",
                                kept.join(" and "),
                                needed.join(" and "),
                            ),
                        };
                        bail!(
                            "project '{}' (discovery = \"static\") sets {}, which only a \
                             discovery = \"zephyr-west\" project can honour — a static project \
                             runs its configured build_command verbatim, refuses \
                             board/variant/revision/app/snippets/extra_args on a call outright, \
                             and never assembles a west argv for a snippet, flag or build \
                             directory to land in. Remove {}, or set discovery = \"zephyr-west\" \
                             and drop build_command/chip/artifact_path, which that kind resolves \
                             per call instead, {}",
                            project.name,
                            unhonourable.join("/"),
                            if unhonourable.len() == 1 { "it" } else { "them" },
                            requires_tail,
                        );
                    }
                }
                Discovery::ZephyrWest => {
                    if project.west_binary.is_none() {
                        bail!(
                            "project '{}' (discovery = \"zephyr-west\") has no west_binary",
                            project.name
                        );
                    }
                    if project.build_dir_root.is_none() {
                        bail!(
                            "project '{}' (discovery = \"zephyr-west\") has no build_dir_root",
                            project.name
                        );
                    }
                    if project.build_command.is_some()
                        || project.chip.is_some()
                        || project.artifact_path.is_some()
                    {
                        bail!(
                            "project '{}' (discovery = \"zephyr-west\") must not set build_command/chip/artifact_path — these are resolved per call instead",
                            project.name
                        );
                    }
                    if project.default_target.as_ref().is_some_and(|d| d.is_empty()) {
                        bail!(
                            "project '{}' has an empty [projects.default_target] — it sets none of \
                             board/variant/revision/app, so it changes nothing. Fill in the \
                             field(s) that pin this repo's common target, or remove the table",
                            project.name
                        );
                    }
                    // Decision 21's sentinel is a *call-time* override of
                    // this list; as the list itself it would mean "default
                    // to no snippets", which is what omitting the field
                    // already means. Refuse rather than leave a config that
                    // reads as meaningful and is not.
                    if project
                        .default_snippets
                        .iter()
                        .any(|s| s == crate::resolve::NO_SNIPPETS)
                    {
                        bail!(
                            "project '{}' has default_snippets containing the reserved literal \
                             \"{}\" — that literal is a call-time override meaning \"build with no \
                             snippets despite the configured default\", so it says nothing as a \
                             default. Omit default_snippets entirely for that",
                            project.name,
                            crate::resolve::NO_SNIPPETS,
                        );
                    }
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `[publish]` has no default (`embarch-api` decision 112): absent is
    /// `None`, and an unknown key in it is refused.
    #[test]
    fn the_publish_folder_has_no_default_and_a_typo_is_refused() {
        let base = "[core]\nbase_url = \"http://127.0.0.1:1\"\n";
        let none: Config = toml::from_str(base).unwrap();
        assert!(none.publish.is_none());
        let some: Config = toml::from_str(&format!("{base}[publish]\nfolder = \"/x/y\"\n")).unwrap();
        assert_eq!(some.publish.unwrap().folder, PathBuf::from("/x/y"));
        assert!(toml::from_str::<Config>(&format!("{base}[publish]\nfolders = \"/x\"\n")).is_err());
    }

    // Minimal tempdir helper, same pattern as `zephyr.rs`'s tests — avoids
    // pulling in the `tempfile` crate for a handful of directory-existence
    // checks.
    struct TempDir(PathBuf);
    impl TempDir {
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn tempdir() -> TempDir {
        let mut base = std::env::temp_dir();
        base.push(format!(
            "embarch-api-config-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        TempDir(base)
    }

    /// Renders a path for embedding inside a TOML basic (double-quoted)
    /// string in these tests' fixture bodies. `Path::display()` on Windows
    /// prints backslashes (`C:\Users\...`), and a raw backslash inside a
    /// TOML basic string is an escape sequence — `\U`/`\u` must be followed
    /// by hex digits or the whole file fails to parse, which is exactly what
    /// a tempdir path's arbitrary characters trigger. TOML accepts forward
    /// slashes in a path on Windows too, so normalizing here keeps the same
    /// fixture bodies working on both platforms without switching to TOML's
    /// literal (single-quoted) string, which cannot represent every path.
    fn toml_path(path: &Path) -> String {
        path.display().to_string().replace('\\', "/")
    }

    fn write_config(dir: &Path, body: &str) -> Config {
        let path = dir.join("config.toml");
        std::fs::write(&path, body).unwrap();
        Config::load_from_path(&path).expect("config should load")
    }

    fn bootload_project_with(dir: &Path, extra: &str) -> Result<Config> {
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[[projects]]
name = "p"
source_path = "{}"
build_command = ["true"]
chip = "nRF54L15"
artifact_path = "build/zephyr/zephyr.hex"
flash_format = "hex"
{extra}
"#,
                toml_path(dir)
            ),
        )
        .unwrap();
        Config::load_from_path(&path)
    }

    #[test]
    fn a_bootload_table_loads_and_its_absence_is_no_table() {
        let dir = tempdir();
        let config = bootload_project_with(
            dir.path(),
            "[projects.bootload]\nentry_command = \"mcuboot\"\nentry_line_ending = \"crlf\"\nbuffer_size = 1024\n",
        )
        .unwrap();
        let bootload = config.projects[0].bootload.as_ref().unwrap();
        assert_eq!(bootload.entry_command.as_deref(), Some("mcuboot"));
        assert_eq!(bootload.entry_line_ending.as_deref(), Some("crlf"));
        assert_eq!(bootload.buffer_size, Some(1024));
        assert_eq!(bootload.artifact(), DEFAULT_BOOTLOAD_ARTIFACT);

        let config = bootload_project_with(dir.path(), "").unwrap();
        assert!(config.projects[0].bootload.is_none());
    }

    #[test]
    fn a_bootload_table_that_cannot_be_honoured_is_refused_at_load() {
        let dir = tempdir();
        for (body, names) in [
            ("entry_line_ending = \"nl\"", "entry_line_ending"),
            ("entry_command = \" \"", "entry_command"),
            ("artifact = \"build/zephyr.signed.bin\"", "artifact"),
            ("buffer_size = 4", "buffer_size"),
            ("buffer = 1024", "buffer"),
        ] {
            let err = bootload_project_with(dir.path(), &format!("[projects.bootload]\n{body}\n")).unwrap_err();
            assert!(format!("{err:#}").contains(names), "{body}: {err:#}");
        }
    }

    #[test]
    fn discovery_defaults_to_static_when_omitted() {
        let dir = tempdir();
        let config = write_config(
            dir.path(),
            &format!(
                r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[[projects]]
name = "p"
source_path = "{}"
build_command = ["true"]
chip = "nRF54L15"
artifact_path = "out.hex"
flash_format = "hex"
"#,
                toml_path(dir.path())
            ),
        );
        assert_eq!(config.projects[0].discovery, Discovery::Static);
        assert!(!config.projects[0].is_zephyr_west());
    }

    #[test]
    fn base_address_defaults_to_none_and_reads_a_toml_hex_literal() {
        let dir = tempdir();
        let config = write_config(
            dir.path(),
            &format!(
                r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[[projects]]
name = "hex-project"
source_path = "{dir}"
build_command = ["true"]
chip = "nRF54L15"
artifact_path = "out.hex"
flash_format = "hex"

[[projects]]
name = "bin-project"
source_path = "{dir}"
build_command = ["true"]
chip = "esp32c5"
artifact_path = "out.bin"
flash_format = "bin"
base_address = 0x2000
"#,
                dir = toml_path(dir.path())
            ),
        );
        // Absent is the default — every project predating decision 42 keeps
        // loading unchanged.
        assert_eq!(config.project("hex-project").unwrap().base_address, None);
        // TOML's own hex-integer literal, so the config reads the way an
        // offset is actually written down.
        assert_eq!(
            config.project("bin-project").unwrap().base_address,
            Some(0x2000)
        );
    }

    #[test]
    fn static_project_missing_chip_fails_validation() {
        let dir = tempdir();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[[projects]]
name = "p"
source_path = "{}"
build_command = ["true"]
artifact_path = "out.hex"
flash_format = "hex"
"#,
                toml_path(dir.path())
            ),
        )
        .unwrap();
        let err = Config::load_from_path(&path).unwrap_err();
        assert!(err.to_string().contains("no chip"), "{err}");
    }

    #[test]
    fn zephyr_west_project_setting_chip_fails_validation() {
        let dir = tempdir();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[[projects]]
name = "p"
source_path = "{}"
discovery = "zephyr-west"
west_binary = "west"
build_dir_root = "{}"
chip = "nRF54L15"
flash_format = "hex"
"#,
                toml_path(dir.path()),
                toml_path(dir.path())
            ),
        )
        .unwrap();
        let err = Config::load_from_path(&path).unwrap_err();
        assert!(err.to_string().contains("must not set"), "{err}");
    }

    /// Decision 20. Per-field, and a `zephyr-west` project without the table
    /// keeps loading exactly as before it existed.
    #[test]
    fn zephyr_west_project_reads_a_default_target_and_defaults_it_absent() {
        let dir = tempdir();
        let config = write_config(
            dir.path(),
            &format!(
                r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[[projects]]
name = "unpinned"
source_path = "{dir}"
discovery = "zephyr-west"
west_binary = "west"
build_dir_root = "{dir}"
flash_format = "hex"

[[projects]]
name = "pinned"
source_path = "{dir}"
discovery = "zephyr-west"
west_binary = "west"
build_dir_root = "{dir}"
flash_format = "hex"

[projects.default_target]
board = "my_board"
app = "my-app"
"#,
                dir = toml_path(dir.path())
            ),
        );
        assert!(config.project("unpinned").unwrap().default_target.is_none());
        let pinned = config.project("pinned").unwrap();
        let default_target = pinned
            .default_target
            .as_ref()
            .expect("the configured table should have been read");
        assert_eq!(default_target.board.as_deref(), Some("my_board"));
        assert_eq!(default_target.app.as_deref(), Some("my-app"));
        // Every axis is independently optional — a repo pinning board+app
        // while leaving revision free is the case decision 20 is for.
        assert_eq!(default_target.variant, None);
        assert_eq!(default_target.revision, None);
    }

    /// Decision 51 refuses every selection field on a *call* to a static
    /// project, so a configured default one can never be honoured — refused
    /// at load rather than at every use.
    #[test]
    fn static_project_setting_default_target_fails_validation() {
        let dir = tempdir();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[[projects]]
name = "p"
source_path = "{dir}"
build_command = ["true"]
chip = "nRF54L15"
artifact_path = "out.hex"
flash_format = "hex"

[projects.default_target]
board = "my_board"
"#,
                dir = toml_path(dir.path())
            ),
        )
        .unwrap();
        let err = Config::load_from_path(&path).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("default_target"), "{message}");
        assert!(message.contains("static"), "{message}");
    }

    /// A static `[[projects]]` block carrying exactly the one extra line
    /// under test, for the refusal below.
    fn static_project_with(dir: &Path, extra: &str) -> String {
        format!(
            r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[[projects]]
name = "p"
source_path = "{dir}"
build_command = ["true"]
chip = "nRF54L15"
artifact_path = "out.hex"
flash_format = "hex"
{extra}
"#,
            dir = toml_path(dir)
        )
    }

    /// **The refusal covers the class, not one member of it** (decision 20).
    /// `default_target` failed at load while `default_snippets`,
    /// `default_extra_args`, `west_binary` and `build_dir_root` were equally
    /// unhonourable on a static project and loaded silently. One case per
    /// newly-refused field, because a shared loop is exactly the thing that
    /// can lose a field without a test noticing.
    #[test]
    fn static_project_setting_any_zephyr_only_field_fails_validation() {
        for (field, line, requires_tail) in [
            (
                "default_snippets",
                r#"default_snippets = ["ble-shell"]"#,
                "adding west_binary and build_dir_root, which it requires",
            ),
            (
                "default_extra_args",
                r#"default_extra_args = ["-p", "always"]"#,
                "adding west_binary and build_dir_root, which it requires",
            ),
            // Decision 20 / task `api/019`: these two are exactly what the
            // `zephyr-west` arm requires, so the switch-discovery remedy
            // *keeps* the offender rather than telling the operator to add
            // back what the same sentence told them to remove.
            (
                "west_binary",
                r#"west_binary = "/usr/bin/west""#,
                "keeping west_binary and adding build_dir_root, both of which it requires",
            ),
            (
                "build_dir_root",
                r#"build_dir_root = "/tmp/build""#,
                "keeping build_dir_root and adding west_binary, both of which it requires",
            ),
        ] {
            let dir = tempdir();
            let path = dir.path().join("config.toml");
            std::fs::write(&path, static_project_with(dir.path(), line)).unwrap();
            let message = Config::load_from_path(&path)
                .err()
                .unwrap_or_else(|| panic!("{field} loaded on a static project"))
                .to_string();
            assert!(message.contains(field), "{field}: {message}");
            assert!(message.contains("static"), "{field}: {message}");
            // Assert the *advice*, not only the refusal (task `api/015`):
            // both halves have to be things this operator can carry out.
            assert!(message.contains("Remove it"), "{field}: {message}");
            assert!(
                message.contains("set discovery = \"zephyr-west\""),
                "{field}: {message}"
            );
            // The switch-discovery half is only followable if it also says
            // what that kind refuses, or it routes the reader straight into
            // the next branch of this same `validate()`.
            assert!(
                message.contains("drop build_command/chip/artifact_path"),
                "{field}: {message}"
            );
            // And what that kind *requires*, which is the other half and
            // was missing (task `api/017`): a static project that followed
            // the remedy literally landed on `has no west_binary`, then on
            // `has no build_dir_root`, in the very next arm of this
            // `validate()`. Naming what it refuses is not enough.
            assert!(message.contains(requires_tail), "{field}: {message}");
            // …and without contradicting the first half: no message ever
            // says remove *and* add the same field (task `api/019`).
            assert!(
                !message.contains(&format!("adding {field}")),
                "{field}: remedy removes and adds the same field: {message}"
            );
        }
    }

    /// Every unhonourable field is named at once rather than one per
    /// re-run: an operator migrating a config fixes it in one pass.
    #[test]
    fn a_static_project_is_told_about_all_its_unhonourable_fields_at_once() {
        let dir = tempdir();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            static_project_with(
                dir.path(),
                "default_snippets = [\"ble-shell\"]\nwest_binary = \"/usr/bin/west\"",
            ),
        )
        .unwrap();
        let message = Config::load_from_path(&path).unwrap_err().to_string();
        assert!(message.contains("default_snippets"), "{message}");
        assert!(message.contains("west_binary"), "{message}");
        assert!(message.contains("them"), "{message}");
    }

    /// The refusal is set-membership, not "a static project is suspicious":
    /// a static project setting none of them loads exactly as before, which
    /// is the half that bounds the breaking-config-change cost.
    #[test]
    fn a_static_project_setting_none_of_them_still_loads() {
        let dir = tempdir();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, static_project_with(dir.path(), "")).unwrap();
        let config = Config::load_from_path(&path).unwrap();
        assert_eq!(config.project("p").unwrap().discovery, Discovery::Static);
    }

    #[test]
    fn an_empty_default_target_table_fails_validation_rather_than_doing_nothing() {
        let dir = tempdir();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[[projects]]
name = "p"
source_path = "{dir}"
discovery = "zephyr-west"
west_binary = "west"
build_dir_root = "{dir}"
flash_format = "hex"

[projects.default_target]
"#,
                dir = toml_path(dir.path())
            ),
        )
        .unwrap();
        let err = Config::load_from_path(&path).unwrap_err();
        assert!(err.to_string().contains("empty"), "{err}");
    }

    /// Decision 21's literal is a call-time override; as a configured
    /// default it would mean what omitting the field already means.
    #[test]
    fn default_snippets_containing_the_reserved_literal_fails_validation() {
        let dir = tempdir();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[[projects]]
name = "p"
source_path = "{dir}"
discovery = "zephyr-west"
west_binary = "west"
build_dir_root = "{dir}"
flash_format = "hex"
default_snippets = ["none"]
"#,
                dir = toml_path(dir.path())
            ),
        )
        .unwrap();
        let err = Config::load_from_path(&path).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("default_snippets"), "{message}");
        assert!(message.contains("none"), "{message}");
    }

    #[test]
    fn dev_bench_absent_by_default() {
        let dir = tempdir();
        let config = write_config(
            dir.path(),
            r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"
"#,
        );
        assert!(config.dev_bench.is_none());
    }

    #[test]
    fn dev_bench_missing_source_path_fails_validation() {
        let dir = tempdir();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[dev_bench]
source_path = "/definitely/does/not/exist/anywhere"
west_binary = "/usr/bin/west"
board = "nrf54l15dk/nrf54l15/cpuapp"
chip = "nRF54L15"
flash_format = "hex"
artifact_path = "build/app/zephyr/zephyr.hex"
"#,
        )
        .unwrap();
        let err = Config::load_from_path(&path).unwrap_err();
        assert!(err.to_string().contains("[dev_bench]"), "{err}");
    }

    #[test]
    fn dev_bench_loads_when_source_path_exists() {
        let dir = tempdir();
        let config = write_config(
            dir.path(),
            &format!(
                r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[dev_bench]
source_path = "{}"
west_binary = "/usr/bin/west"
board = "nrf54l15dk/nrf54l15/cpuapp"
chip = "nRF54L15"
flash_format = "hex"
artifact_path = "build/app/zephyr/zephyr.hex"
"#,
                toml_path(dir.path())
            ),
        );
        let dev_bench = config.dev_bench.expect("dev_bench should be present");
        assert_eq!(dev_bench.build_timeout_secs, default_build_timeout_secs());
        assert_eq!(dev_bench.board, "nrf54l15dk/nrf54l15/cpuapp");
        assert_eq!(dev_bench.chip, "nRF54L15");
        assert_eq!(dev_bench.base_address, None);
    }

    /// The four fields that used to be `dev_bench.rs` constants are
    /// required, not defaulted — see `DevBenchConfig`'s own doc comment for
    /// why a plausible default is worse here than a startup error. Pinned as
    /// a test because "we deliberately did not add a default" is invisible
    /// in the type otherwise, and the obvious "helpful" follow-up edit is to
    /// add one back.
    #[test]
    fn dev_bench_board_and_chip_have_no_default() {
        let dir = tempdir();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[dev_bench]
source_path = "{}"
west_binary = "/usr/bin/west"
"#,
                toml_path(dir.path())
            ),
        )
        .unwrap();
        let err = Config::load_from_path(&path).unwrap_err();
        assert!(format!("{err:#}").contains("board"), "{err:#}");
    }

    /// Decision 53: the retired `[[projects.targets]]` menu is refused by
    /// name at load, not dropped. A config carrying rows was written by
    /// somebody who believed they selected something, and the whole reason
    /// the menu is going is that a thing that reads as meaningful and is not
    /// is worse than an error.
    #[test]
    fn a_retired_projects_targets_menu_is_refused_by_name() {
        let dir = tempdir();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[[projects]]
name = "p"
source_path = "{}"
build_command = ["true"]
chip = "nRF54L15"
artifact_path = "out.hex"
flash_format = "hex"

[[projects.targets]]
name = "target-a"
build_command = ["make", "TARGET=a"]
"#,
                toml_path(dir.path())
            ),
        )
        .unwrap();
        let err = Config::load_from_path(&path).unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("[[projects.targets]]"), "{message}");
        assert!(message.contains("retired"), "{message}");
        assert!(message.contains("project 'p'"), "{message}");
        // Assert the *advice*, not only the refusal. A static project's
        // remedy is one `[[projects]]` entry per target, and that remedy is
        // exactly what a `zephyr-west` project must never be told (see
        // `a_zephyr_west_project_is_refused_the_retired_menu_too`), so
        // pinning it here is half of what keeps the two branches apart.
        assert!(
            message.contains("Declare one [[projects]] entry per target"),
            "{message}"
        );
        assert!(
            message.contains("name/build_command/chip/artifact_path"),
            "{message}"
        );
    }

    /// The refusal is not scoped to `static`: a `zephyr-west` project could
    /// always declare rows too, and they were every bit as unread there.
    ///
    /// **What it is advised to do matters as much as that it is refused**
    /// (task `api/015`). Until then this test asserted only
    /// `contains("retired")`, so it stayed green while the shared message
    /// told a `zephyr-west` operator to store the three fields decision 12
    /// removed — advice the very next branch of this same `validate()`
    /// refuses. The assertions below are deliberately about the remedy.
    #[test]
    fn a_zephyr_west_project_is_refused_the_retired_menu_too() {
        let dir = tempdir();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[[projects]]
name = "z"
source_path = "{dir}"
discovery = "zephyr-west"
west_binary = "/usr/bin/west"
build_dir_root = "{dir}"
flash_format = "hex"

[[projects.targets]]
name = "target-a"
"#,
                dir = toml_path(dir.path())
            ),
        )
        .unwrap();
        let err = Config::load_from_path(&path).unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("[[projects.targets]]"), "{message}");
        assert!(message.contains("retired"), "{message}");
        assert!(message.contains("project 'z'"), "{message}");
        // The remedy it is given is one it can actually carry out: the rows
        // go away, and a target is named per call or defaulted in config.
        assert!(message.contains("discovers its targets live"), "{message}");
        assert!(
            message.contains("board/variant/revision/app on the call itself"),
            "{message}"
        );
        assert!(message.contains("[projects.default_target]"), "{message}");
        // And it is *not* given the static project's remedy, which is the
        // defect this test exists to hold shut. Asserted as the absence of
        // the static branch's own pinned phrase, so the two cannot converge
        // back onto one shared tail without one of the two tests failing.
        assert!(
            !message.contains("Declare one [[projects]] entry per target"),
            "zephyr-west was handed the static project's remedy: {message}"
        );
        // Stronger than a phrase check: whatever this message says, the
        // fields it names must be ones a `zephyr-west` project may set.
        // `build_command`/`chip`/`artifact_path` may appear only under an
        // explicit prohibition, never as an instruction.
        if message.contains("build_command") {
            assert!(
                message.contains("Do not move them into build_command/chip/artifact_path"),
                "build_command is named to a zephyr-west caller as something other than a \
                 prohibition; the next branch of validate() refuses it: {message}"
            );
        }
    }

    /// Decision 13: `soc_chip_overrides` was retired unbuilt, and a config
    /// declaring it is refused by name rather than dropped — which is what
    /// happened for as long as the interface doc described it as a real
    /// field. Both discovery kinds, because it was read on neither, so a
    /// refusal scoped to one would re-create the asymmetry decision 20
    /// exists to have removed.
    #[test]
    fn a_retired_soc_chip_overrides_table_is_refused_on_both_discovery_kinds() {
        let overrides = r#"soc_chip_overrides = [{ soc = "nrf54l15", chip = "nRF54L15" }]"#;
        let dir = tempdir();
        let static_path = dir.path().join("static.toml");
        std::fs::write(&static_path, static_project_with(dir.path(), overrides)).unwrap();
        let zephyr_path = dir.path().join("zephyr.toml");
        std::fs::write(
            &zephyr_path,
            format!(
                r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[[projects]]
name = "p"
source_path = "{dir}"
discovery = "zephyr-west"
west_binary = "/usr/bin/west"
build_dir_root = "{dir}"
flash_format = "hex"
{overrides}
"#,
                dir = toml_path(dir.path())
            ),
        )
        .unwrap();

        for path in [&static_path, &zephyr_path] {
            let message = Config::load_from_path(path)
                .err()
                .unwrap_or_else(|| panic!("{} loaded with soc_chip_overrides", path.display()))
                .to_string();
            assert!(message.contains("soc_chip_overrides"), "{message}");
            assert!(message.contains("retired"), "{message}");
            // The remedy has to be a real place to put the answer, or this
            // refusal is just the dead end decision 13 was written to fix
            // with one more step in front of it.
            assert!(message.contains("chip-list"), "{message}");
            assert!(message.contains("Core's"), "{message}");
        }
    }

    /// A raw `bin` has no load address in it, so an absent offset is not
    /// "flash it at 0" — it is nobody having said where the image goes.
    #[test]
    fn a_bin_dev_bench_without_a_base_address_is_rejected() {
        let dir = tempdir();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[dev_bench]
source_path = "{}"
west_binary = "/usr/bin/west"
board = "esp32c5_devkitc/esp32c5/hpcore"
chip = "esp32c5"
flash_format = "bin"
artifact_path = "build/zephyr/zephyr.bin"
"#,
                toml_path(dir.path())
            ),
        )
        .unwrap();
        let err = Config::load_from_path(&path).unwrap_err();
        assert!(format!("{err:#}").contains("base_address"), "{err:#}");
    }

    /// The mirror image: a `hex` carries its own addresses, so an offset
    /// beside one would be silently ignored. Saying so beats honouring
    /// nothing.
    #[test]
    fn a_hex_dev_bench_with_a_base_address_is_rejected() {
        let dir = tempdir();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[dev_bench]
source_path = "{}"
west_binary = "/usr/bin/west"
board = "nrf54l15dk/nrf54l15/cpuapp"
chip = "nRF54L15"
flash_format = "hex"
artifact_path = "build/app/zephyr/zephyr.hex"
base_address = 0x2000
"#,
                toml_path(dir.path())
            ),
        )
        .unwrap();
        let err = Config::load_from_path(&path).unwrap_err();
        assert!(format!("{err:#}").contains("base_address"), "{err:#}");
    }

    #[test]
    fn zephyr_west_project_loads_cleanly_without_static_fields() {
        let dir = tempdir();
        let config = write_config(
            dir.path(),
            &format!(
                r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[[projects]]
name = "p"
source_path = "{}"
discovery = "zephyr-west"
west_binary = "west"
build_dir_root = "{}"
flash_format = "hex"
"#,
                toml_path(dir.path()),
                toml_path(dir.path())
            ),
        );
        let project = &config.projects[0];
        assert!(project.is_zephyr_west());
        assert!(project.chip.is_none());
        assert!(project.build_command.is_none());
        assert!(project.artifact_path.is_none());
    }

    /// `config.example.toml` is the file a new engineer copies (`README.md`
    /// calls it "the full configuration schema"), so it has to load through
    /// the real loader, not just parse as TOML. Its three `[[projects]]`
    /// `source_path`s are illustrative placeholders (`/path/to/...`) that
    /// exist on nobody's machine — `validate()` requires each to exist, so
    /// point every one of them at the same real tempdir instead of editing
    /// the example to be less legible as an example.
    ///
    /// **The path reaches up out of this crate, and that is deliberate.**
    /// The schema moved here on 2026-09-18; the example file did not,
    /// because it is the file an `embarch-api` operator copies and
    /// `embarch-api/README.md` names it by that path. Validating the
    /// parent package's example against the schema crate is the honest
    /// arrangement — the alternative is a second example that can drift
    /// from the one anybody actually reads.
    #[test]
    fn config_example_toml_loads_through_the_real_loader() {
        let raw = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../config.example.toml"
        ))
        .expect("embarch-api/config.example.toml should be readable");

        let dir = tempdir();
        let patched = raw
            .replace("/path/to/my-nrf-project", &toml_path(dir.path()))
            .replace("/path/to/my-stm32-project", &toml_path(dir.path()))
            .replace("/path/to/my-multi-board-project", &toml_path(dir.path()));

        let config = write_config(dir.path(), &patched);
        assert_eq!(config.projects.len(), 3);
        assert_eq!(config.projects[0].name, "my-nrf-project");
        assert_eq!(config.projects[2].discovery, Discovery::ZephyrWest);
        // The retired UNC field is gone from the example entirely.
        assert!(!raw.contains("artifact_path_for_core"));
        // dev_bench is fully commented out in the example.
        assert!(config.dev_bench.is_none());
    }

    // --- build variants (decision 103) ---

    fn variant_project_with(dir: &Path, command: &str, variants: &str) -> Result<Config> {
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[core]
base_url = "auto"
token_env = "EMBARCH_TOKEN"

[[projects]]
name = "p"
source_path = "{}"
build_command = {command}
chip = "nRF54L15"
artifact_path = "build/zephyr/zephyr.hex"
flash_format = "hex"
{variants}
"#,
                toml_path(dir)
            ),
        )
        .unwrap();
        Config::load_from_path(&path)
    }

    const WEST: &str = r#"["west", "build", "-b", "b", "app"]"#;

    #[test]
    fn a_static_west_build_takes_variants_and_renders_their_cmake_args() {
        let dir = tempdir();
        let config = variant_project_with(
            dir.path(),
            WEST,
            "[projects.build_variants.bench]\nextra_conf_files = [\"a.conf\", \"b.conf\"]\ndefines = [\"X=1\"]\n",
        )
        .unwrap();
        let v = &config.projects[0].build_variants["bench"];
        assert_eq!(v.cmake_args(), ["-DEXTRA_CONF_FILE=a.conf;b.conf", "-DX=1"]);
    }

    #[test]
    fn variants_on_a_static_command_this_crate_cannot_extend_are_refused() {
        let dir = tempdir();
        let bench = "[projects.build_variants.bench]\ndefines = [\"X=1\"]\n";
        for command in [
            r#"["bash", "-lc", "west build -b b app"]"#,
            r#"["west", "build", "-b", "b", "-d", "out", "app"]"#,
            r#"["west", "build", "-b", "b", "app", "--", "-DX=2"]"#,
        ] {
            let err = variant_project_with(dir.path(), command, bench).err().unwrap();
            assert!(format!("{err:#}").contains("declares build_variants"), "{command}: {err:#}");
        }
    }

    #[test]
    fn a_variant_must_be_named_well_set_something_and_write_defines_bare() {
        let dir = tempdir();
        for (table, expect) in [
            ("[projects.build_variants.default]\ndefines = [\"X=1\"]\n", "reserved"),
            ("[projects.build_variants.\"a b\"]\ndefines = [\"X=1\"]\n", "names a build directory"),
            ("[projects.build_variants.bench]\n", "sets none of"),
            ("[projects.build_variants.bench]\ndefines = [\"-DX=1\"]\n", "without the -D"),
            ("[projects.build_variants.bench]\ndefines = [\"X\"]\n", "NAME=VALUE"),
            ("[projects.build_variants.bench]\noverlays = [\"a;b\"]\n", "';' would split"),
        ] {
            let err = variant_project_with(dir.path(), WEST, table).err().unwrap();
            assert!(format!("{err:#}").contains(expect), "{table}: {err:#}");
        }
        // A misspelt key is refused, not built as the default image.
        let err = variant_project_with(dir.path(), WEST, "[projects.build_variants.bench]\ndefine = [\"X=1\"]\n")
            .err()
            .unwrap();
        assert!(format!("{err:#}").contains("unknown field"), "{err:#}");
    }
}
