mod analyzer;
mod bench_exchange;
mod bootload;
mod build_claims;
mod build_each;
mod build_info;
mod bundle;
mod capacity;
mod cli;
mod dev_bench;
mod dev_bench_link;
mod firmware_path;
mod halted_after_flash;
mod fresh_config;
mod guide;
mod hil_repo;
mod hil_run;
mod host_study;
mod identity_act;
mod instrument;
mod lease;
mod live_log;
mod logging;
mod scope;
mod session_desk;
mod patches;
mod person_cli;
mod person_mirror;
mod reflash;
mod stack;
mod test_ledger;
mod study;
mod tools;
mod worktree;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
// `build` is the one module that lives behind this package's `lib` target
// rather than in the binary, so `tests/` can reach it at all (see `lib.rs`).
// Re-imported at the crate root so the sibling modules' existing
// `crate::build::…` paths keep resolving.
pub(crate) use embarch_api::build;
// `config`/`resolve`/`zephyr` moved out to `embarch-firmware-build`
// (2026-09-18) for `embarch-ui`'s sake, and the first two are re-imported
// here for the same reason `build` is above: every `crate::config::…` /
// `crate::resolve::…` path in `cli.rs`, `tools.rs`, `reflash.rs` and
// `dev_bench.rs` keeps resolving unchanged, so the move is provably a
// move. `zephyr` is not re-imported because nothing outside `resolve`/
// `config` ever named it — the scan is reached through the resolution that
// consumes it, not directly.
pub(crate) use embarch_firmware_build::{config, resolve, verdict};
use embarch_core_client::{CoreClient, CoreConfig, TokenScope};
use rmcp::ServiceExt;
use std::path::PathBuf;
use std::sync::Arc;

use config::Config;
use tools::EmbarchApi;

#[derive(Parser)]
// `--version` names the commit this binary was built from (decision 93).
#[command(name = "embarch-api", version = build_info::VERSION_LINE)]
#[command(about = "MCP server + build orchestrator sitting between Claude Code and embarch-core")]
struct Cli {
    /// Path to the TOML config file. Falls back to the EMBARCH_API_CONFIG
    /// env var if not given.
    #[arg(long)]
    config: Option<PathBuf>,

    /// Emit machine-readable JSON on stdout instead of human-readable text.
    /// Only meaningful alongside a subcommand; harmless (ignored) in MCP mode.
    #[arg(long)]
    json: bool,

    /// Make an identity act (enroll-probe, declare-signal, ...) with the person's token, after
    /// the act is shown and `yes` is typed. For an attested Core, which refuses the agent's token
    /// those acts (decision 143). Refused for every other subcommand.
    #[arg(long, global = true)]
    as_person: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

/// The four `discovery = "zephyr-west"` selection flags (decision 12),
/// shared by every subcommand that runs a build or needs a
/// chip. A `discovery = "static"` project **refuses** any of them, naming
/// which were given (decision 51) — it builds its configured
/// `build_command` verbatim and has nowhere to apply them.
#[derive(clap::Args, Debug)]
pub struct TargetSelection {
    /// Zephyr board name. Only for a discovery = "zephyr-west" project — a
    /// static project refuses it rather than ignoring it.
    #[arg(long)]
    pub board: Option<String>,
    /// Board variant (e.g. a product LED configuration). Only for a
    /// discovery = "zephyr-west" project — a static project refuses it.
    #[arg(long)]
    pub variant: Option<String>,
    /// Hardware revision. Only for a discovery = "zephyr-west" project — a
    /// static project refuses it rather than ignoring it.
    #[arg(long)]
    pub revision: Option<String>,
    /// App directory name under app/. Only for a discovery = "zephyr-west"
    /// project — a static project refuses it.
    #[arg(long)]
    pub app: Option<String>,
    /// A `-S` snippet to build with; may be given more than once. Only for a
    /// discovery = "zephyr-west" project — a static project refuses it.
    /// Omitted entirely falls back to the project's configured
    /// default_snippets, not "no snippets" — see `list-targets` for what's
    /// available. `--snippet none` (the reserved literal, alone) forces a
    /// build with no snippets despite that default; mixed with real names it
    /// is refused rather than guessed at.
    #[arg(long = "snippet")]
    pub snippet: Vec<String>,
    /// An extra `west build` flag (e.g. `-p`, `always`, passed as two
    /// separate --extra-arg occurrences); may be given more than once. Only
    /// for a discovery = "zephyr-west" project — a static project refuses it.
    /// Opaque passthrough — unlike snippets, not validated against anything.
    /// Omitted entirely falls back to the project's configured
    /// default_extra_args, not "no extra args".
    #[arg(long = "extra-arg")]
    pub extra_arg: Vec<String>,
}

#[derive(clap::Args, Debug)]
pub struct CaptureFilterArgs {
    #[arg(long, help = "Strip ANSI escapes, carriage returns, NULs and the shell prompt; drop lines left empty")]
    pub clean: bool,
    #[arg(long, help = "The prompt --clean strips (default \"uart:~$ \")")]
    pub prompt: Option<String>,
    #[arg(long, help = "Regex: keep only matching lines, e.g. '<(inf|wrn|err|dbg)>'")]
    pub include: Option<String>,
    #[arg(long, help = "Regex: drop matching lines")]
    pub exclude: Option<String>,
}

impl CaptureFilterArgs {
    pub fn query(self, lines: bool) -> Option<embarch_core_client::CaptureLineQuery> {
        embarch_api::capture_export::line_query(lines, self.clean, self.prompt, self.include, self.exclude)
    }
}

/// What `build` and `build-and-flash` take beyond the target (decisions
/// 102, 103).
#[derive(clap::Args, Debug)]
pub struct BuildOptions {
    /// A named build variant from the project's [projects.build_variants]
    /// (Kconfig fragments, overlays, CMake defines), built in its own
    /// directory so switching variant is incremental. "default" is the build
    /// with none.
    #[arg(long)]
    pub build_variant: Option<String>,
    /// Also print FLASH/RAM change against another build variant's last
    /// recorded build ("default" for the build with none).
    #[arg(long)]
    pub vs: Option<String>,
    /// Start from an empty build directory (west build -p always). A static
    /// project's default build refuses it.
    #[arg(long)]
    pub pristine: bool,
    /// Print the full stdout/stderr (up to 64 KB each) instead of the
    /// verdict. The whole log is on disk either way.
    #[arg(long)]
    pub verbose: bool,
}

impl BuildOptions {
    pub fn choice(&self) -> crate::resolve::BuildChoice<'_> {
        crate::resolve::BuildChoice { build_variant: self.build_variant.as_deref(), pristine: self.pristine }
    }
}

/// CLI subcommand surface (decisions 3, 10) — mirrors embarch-api's MCP
/// tools in `tools.rs` one-for-one, so a human with no MCP client can invoke
/// the identical operations directly.
#[derive(Subcommand, Debug)]
pub enum Commands {
    /// List every project configured in embarch-api's config file.
    ListProjects,
    /// List live-discovered build targets for a discovery = "zephyr-west"
    /// project, or the single configured target — the project itself — for a
    /// discovery = "static" one.
    ListTargets { project: String },
    /// Get embarch-core's status: reachability and connected debug probes.
    Status,
    /// Build a configured project by running its configured build command.
    /// Prints the verdict (warnings, first error, FLASH/RAM, log path), not
    /// the log; --verbose prints the log.
    Build {
        project: String,
        #[command(flatten)]
        target: TargetSelection,
        #[command(flatten)]
        options: BuildOptions,
        /// Build every commit of BASE..TIP in the default build and every
        /// build variant (or only --build-variant), each from that commit's
        /// own module sources, and print one row per commit and variant.
        #[arg(long, value_name = "BASE..TIP")]
        each: Option<String>,
        /// With --each: assert the tip's tree equals this ref's, and that
        /// their images differ only in embedded commit ids.
        #[arg(long, requires = "each")]
        same_tree_as: Option<String>,
        /// With --each: stop at the first build that fails.
        #[arg(long, requires = "each")]
        stop_at_first_failure: bool,
    },
    /// Flash a firmware artifact via embarch-core.
    Flash {
        project: String,
        #[command(flatten)]
        target: TargetSelection,
        /// Flash this file instead of the project's configured artifact_path.
        #[arg(long)]
        firmware_path: Option<String>,
        /// Flash this build variant's artifact rather than the default
        /// build's.
        #[arg(long)]
        build_variant: Option<String>,
        /// Erase every writable flash region before writing, rather than
        /// only the sectors the new image covers. Without it, flash regions
        /// the new image doesn't cover (a Zephyr settings/NVS partition, and
        /// so any BLE bonds or provisioning state in it) survive from the
        /// previous firmware. Skips alias and non-writable regions (an
        /// STM32's option bytes) and never chip-erases; prints the erased
        /// ranges.
        #[arg(long)]
        erase: bool,
    },
    /// Build a project and, only if it succeeds with a fresh artifact, flash it.
    BuildAndFlash {
        project: String,
        #[command(flatten)]
        target: TargetSelection,
        #[command(flatten)]
        options: BuildOptions,
        /// Erase every writable flash region before writing, rather than
        /// only the sectors the new image covers. Without it, flash regions
        /// the new image doesn't cover (a Zephyr settings/NVS partition, and
        /// so any BLE bonds or provisioning state in it) survive from the
        /// previous firmware. Skips alias and non-writable regions (an
        /// STM32's option bytes) and never chip-erases; prints the erased
        /// ranges.
        #[arg(long)]
        erase: bool,
    },
    /// Upload a project's signed MCUboot image to the DUT's own bootloader
    /// (MCUboot serial recovery over USB) via embarch-core — no probe. Uses
    /// the resolved target's last build, found sysbuild-aware, unless
    /// --image-path names a file. Does not build.
    Bootload {
        project: String,
        #[command(flatten)]
        target: TargetSelection,
        /// Upload this signed image instead of the one the build left.
        #[arg(long)]
        image_path: Option<String>,
    },
    /// Build a project and, only if it writes a fresh signed image, upload it
    /// to the DUT's bootloader.
    BuildAndBootload {
        project: String,
        #[command(flatten)]
        target: TargetSelection,
    },
    /// Package a project's finished build for a bench engineer: a
    /// `<name>-<short-sha>/` folder holding the merged hex and a README of
    /// flash commands, and the same folder zipped. Reuses the artifact when
    /// it is newer than its sources and builds one when it is not; refuses
    /// a hex that lacks the bootloader or the application slot.
    Bundle {
        project: String,
        #[command(flatten)]
        target: TargetSelection,
        /// A file appended to the README (the bench checklist).
        #[arg(long)]
        notes: Option<PathBuf>,
        /// Where the folder and the zip are written. Defaults to the
        /// current directory.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Declare the DUT's two USB identities for bootloading: the
    /// bootloader's, where the image goes, and optionally the application's,
    /// where the entry command goes. Each is VID:PID or VID:PID:SERIAL in hex.
    DeclareBootloadPorts {
        /// The bootloader's USB identity (e.g. 2fe3:000c).
        #[arg(long)]
        bootloader: String,
        /// Which USB interface of the bootloader's device.
        #[arg(long)]
        bootloader_interface: Option<u8>,
        /// The application's USB identity.
        #[arg(long)]
        app: Option<String>,
        /// Which USB interface of the application's device.
        #[arg(long)]
        app_interface: Option<u8>,
    },
    /// Show the DUT's declared bootload ports.
    ShowBootloadPorts,
    /// Retract the DUT's declared bootload ports. Reports removed=false, not
    /// an error, when none were declared.
    ClearBootloadPorts,
    #[command(about = "Declare a bench instrument, or replace the one of the same name: a serial SCPI instrument (an electronic load, a supply; --preset et54 fills an ET54-series load's line facts), with --protocol usbpd-analyzer a USB PD analyzer, or with --protocol usbtmc a USB-TMC one such as a bench oscilloscope")]
    DeclareInstrument {
        /// What study steps and instrument steps call it.
        name: String,
        /// Its USB serial identity, VID:PID or VID:PID:SERIAL in hex.
        #[arg(long)]
        port: String,
        #[arg(long, help = "scpi (default, a serial line); usbpd-analyzer (a USB PD analyzer, port its own VID:PID); or usbtmc (a USB-TMC instrument such as a bench oscilloscope, reached through Core's VISA library). The last two take no baud, terminators, acks, preset or safe-off.")]
        protocol: Option<String>,
        /// Which USB interface of that device.
        #[arg(long)]
        interface: Option<u8>,
        /// A known model's line facts (et54). Explicit flags override it.
        #[arg(long)]
        preset: Option<String>,
        #[arg(long, help = "Required without a preset for a scpi instrument; refused for usbtmc")]
        baud: Option<u32>,
        /// lf, cr or crlf (default lf).
        #[arg(long)]
        write_terminator: Option<String>,
        /// lf, cr or crlf (default crlf).
        #[arg(long)]
        read_terminator: Option<String>,
        /// The least time between two commands.
        #[arg(long)]
        min_interval_ms: Option<u32>,
        /// What a carried-out set answers; with it, a set's reply is checked.
        #[arg(long)]
        ack_ok: Option<String>,
        /// What a refused set answers.
        #[arg(long)]
        ack_err: Option<String>,
        /// One command that switches the output off (repeat the flag for
        /// several, sent in order): Core sends them at a study's start and a
        /// graceful stop. Left out, the stored declaration's list is kept;
        /// `--clear-safe-off` drops it.
        #[arg(long)]
        safe_off: Vec<String>,
        /// Clear a stored safe-off (with no --safe-off, the declaration then
        /// has none).
        #[arg(long, conflicts_with = "safe_off")]
        clear_safe_off: bool,
        /// What one reading of a quantity is worth, as a JSON object:
        /// {"quantity","unit","resolution","U","k","basis","range":{"min","max"}}.
        /// Repeat the flag for several. Left out, the stored list is kept;
        /// `--clear-metrology` drops it.
        #[arg(long)]
        metrology: Vec<String>,
        /// Clear the stored metrology (with no --metrology).
        #[arg(long, conflicts_with = "metrology")]
        clear_metrology: bool,
        /// The calibration, as a JSON object: {"serial","certificate_ref",
        /// "due":"yyyy-mm-dd","certificate":"<file path>"}. Only the file's
        /// SHA-256 is sent. Left out, the stored one is kept.
        #[arg(long)]
        calibration: Option<String>,
        /// Clear the stored calibration (with no --calibration).
        #[arg(long, conflicts_with = "calibration")]
        clear_calibration: bool,
    },
    /// List the declared bench instruments.
    ListInstruments,
    #[command(about = "A declared USB PD analyzer's firmware version, via Core's POST /instruments/{name}/version.")]
    AnalyzerVersion(analyzer::NameArgs),
    #[command(about = "One VBUS, IBUS, CC1 and CC2 reading from a USB PD analyzer, scaled, via POST /instruments/{name}/reading.")]
    AnalyzerRead(analyzer::NameArgs),
    #[command(about = "Start a background capture of a USB PD analyzer's PD messages, events and scope samples, via POST /instruments/{name}/capture.")]
    AnalyzerCaptureStart(analyzer::StartArgs),
    #[command(about = "Read a USB PD analyzer capture's rows from an offset, via GET /instruments/{name}/capture.")]
    AnalyzerCaptureRead(analyzer::CaptureArgs),
    #[command(about = "Stop a USB PD analyzer capture and return its rows from an offset, via DELETE /instruments/{name}/capture.")]
    AnalyzerCaptureStop(analyzer::CaptureArgs),
    /// Retract a declared instrument. Reports removed=false, not an error,
    /// when nothing was declared under the name.
    RemoveInstrument { name: String },
    #[command(about = "Ask a declared usbtmc oscilloscope for its *IDN?, trigger status, and each channel's attenuation, scale, offset, coupling and bandwidth limit")]
    ScopeIdentify { instrument: String },
    #[command(about = "Read one automatic measurement of one scope channel (:MEASure:ITEM?)")]
    ScopeMeasure {
        instrument: String,
        #[arg(long, help = "The scope's measurement name: VPP, VMAX, FREQuency, ...")]
        item: String,
        #[arg(long, help = "Analog channel, 1 to 4")]
        channel: u8,
    },
    #[command(about = "Set up the scope and arm a single-shot edge, slope or pulse trigger; changes its settings")]
    ScopeArm {
        instrument: String,
        #[arg(long = "chan", help = "CHANNEL[:VOLTS_PER_DIV[:OFFSET_V]][,attenuation=X][,coupling=dc|ac|gnd][,bw_limit=off|20M], repeat for several")]
        chan: Vec<String>,
        #[arg(long, help = "Seconds per division")]
        timebase: f64,
        #[arg(long, default_value_t = 0.0, allow_negative_numbers = true, help = "Horizontal position in seconds")]
        position: f64,
        #[arg(long = "type", help = "edge (default), slope or pulse")]
        trigger_type: Option<String>,
        #[arg(long, help = "Trigger source channel")]
        trig_chan: u8,
        #[arg(long, help = "Edge trigger: positive, negative or either")]
        slope: Option<String>,
        #[arg(long, allow_negative_numbers = true, help = "Edge or pulse trigger level in volts")]
        level: Option<f64>,
        #[arg(long, help = "Slope or pulse trigger: positive or negative")]
        polarity: Option<String>,
        #[arg(long, help = "Slope or pulse trigger: greater (than --lower), less (than --upper) or within")]
        when: Option<String>,
        #[arg(long, help = "Lower time bound in seconds (slope transition time, pulse width)")]
        lower: Option<f64>,
        #[arg(long, help = "Upper time bound in seconds")]
        upper: Option<f64>,
        #[arg(long, allow_negative_numbers = true, help = "Slope trigger upper level A in volts")]
        level_a: Option<f64>,
        #[arg(long, allow_negative_numbers = true, help = "Slope trigger lower level B in volts")]
        level_b: Option<f64>,
        #[arg(long, help = "Trigger holdoff in seconds, 8 ns to 10 s")]
        holdoff: Option<f64>,
        #[arg(long, help = "Trigger noise rejection: true or false")]
        noise_reject: Option<bool>,
        #[arg(long, help = "Edge trigger coupling: dc, ac, lf_reject or hf_reject")]
        trig_coupling: Option<String>,
        #[arg(long, default_value_t = crate::scope::DEFAULT_ARM_TIMEOUT_MS, help = "How long to wait, all told, for the scope to leave STOP and then arm")]
        timeout_ms: u64,
    },
    #[command(about = "Run the scope continuously in auto or normal sweep, to watch a steady level; changes its settings")]
    ScopeRun {
        instrument: String,
        #[arg(long, default_value = "auto", help = "auto or normal")]
        sweep: String,
        #[arg(long = "chan", help = "As scope-arm's --chan, repeat for several")]
        chan: Vec<String>,
        #[arg(long, default_value_t = crate::scope::DEFAULT_RUN_TIMEOUT_MS, help = "How long to wait for the trigger status to leave STOP")]
        timeout_ms: u64,
    },
    #[command(about = "Stop the scope's acquisition (:STOP)")]
    ScopeStop {
        instrument: String,
        #[arg(long, default_value_t = crate::scope::DEFAULT_STOP_TIMEOUT_MS, help = "How long to wait for STOP")]
        timeout_ms: u64,
    },
    #[command(about = "Wait for the armed scope's trigger status to read STOP")]
    ScopeWait {
        instrument: String,
        #[arg(long, default_value_t = crate::scope::DEFAULT_WAIT_TIMEOUT_MS)]
        timeout_ms: u64,
    },
    #[command(about = "Write the scope's on-screen waveform of each channel to a CSV")]
    ScopeWaveform {
        instrument: String,
        out: std::path::PathBuf,
        #[arg(required = true)]
        channels: Vec<u8>,
    },
    #[command(about = "Save the scope's screen as a PNG")]
    ScopeScreenshot { instrument: String, out: std::path::PathBuf },
    #[command(about = "Send one SCPI query (its header ends in ?) and print the reply")]
    ScopeQuery {
        instrument: String,
        line: String,
        #[arg(long, help = "The reply is an IEEE 488.2 block: return it base64")]
        block: bool,
    },
    /// Run a host study: Core runs its Exchange, Instrument, Wait and Prompt
    /// steps itself, with no dev bench (embarch-core decisions 95, 105).
    /// Prints the study id; follow it with `study-status <id> --follow`.
    RunHostStudy {
        /// A `HostStudy` as JSON. A Prompt may name the bench configuration
        /// it asks for (`bench_config`); the surface showing it resolves it.
        #[arg(long)]
        study_file: PathBuf,
    },
    /// Relay a person's answer to a host study's waiting Prompt. Only what
    /// the person said: never answer a prompt on your own judgement.
    AnswerPrompt {
        study_id: String,
        /// The id the prompt was published under (study-status shows it).
        prompt_id: u32,
        /// confirmed or cancelled.
        answer: String,
    },
    /// Ask a running study, host or device, to stop. Core answers at once and
    /// the study ends after its teardown (or the bench's stop); follow it with
    /// `study-status <id>`.
    CancelStudy {
        study_id: String,
    },
    /// Delete a finished study's captures: the files under its `streams/`.
    /// Its run-log entry, `study.json`, `events.json`, the record and the
    /// capture hashes stay. Core refuses a failed, errored, timed-out or
    /// inconclusive run and a published one to the agent's token (403);
    /// `--as-person` makes that discard with the person's token after a typed
    /// `yes`. A refused discard deletes nothing.
    DiscardStudy {
        study_id: String,
    },
    /// Publish a finished Study run as one zip in the configured publish
    /// folder: the PDF, the run's signed files from Core, both exports and the
    /// sources the PDF was built from. Refuses until `[publish] folder` is set
    /// in the config. A publish is never overwritten; publishing again is the
    /// next revision.
    Publish {
        run_id: String,
        /// The operator's notes, the person's own words verbatim.
        #[arg(long)]
        notes: Option<String>,
        /// The study's report.typ. Without it the zip carries a generated
        /// data section.
        #[arg(long)]
        report: Option<PathBuf>,
        /// A prose file you wrote for the run; repeatable. Its numbers are
        /// listed in the audit appendix and it is carried as prose/<name>.
        #[arg(long)]
        prose: Vec<PathBuf>,
        /// The author of every --prose file: your model id for an agent's
        /// block, a person's name for a person's. Printed as a claim.
        #[arg(long)]
        prose_author: Option<String>,
        /// The person who reviewed and adopted the --prose files.
        #[arg(long)]
        prose_reviewed_by: Option<String>,
    },
    /// Show the test ledger: the entries of Core's run log (a Test run's tests and the
    /// manual verdicts), newest last, and the legacy `embarch/ledger/` rows apart.
    /// Brings `embarch/tests/results.jsonl` to the log first.
    TestShow {
        #[arg(long, default_value = "desk")]
        project: String,
        /// Only this test's entries.
        #[arg(long)]
        test: Option<String>,
        /// How many entries, newest last. Default 20.
        #[arg(long)]
        limit: Option<usize>,
    },
    /// The tests that have not run or must rerun on the current image, grouped by the
    /// bench each needs, computed from Core's run log. Never stored.
    TestPending {
        #[arg(long, default_value = "desk")]
        project: String,
        /// The image as rebuilt now: only runs on it count.
        #[arg(long)]
        image: Option<PathBuf>,
        #[arg(long)]
        image_hash: Option<String>,
    },
    /// Enter a manual verdict through Core's `POST /manual-verdicts`. With the agent's
    /// token it is recorded as relayed by the agent and never counts as a pass.
    TestAdd {
        /// The test id.
        test: String,
        /// pass, fail or inconclusive.
        verdict: String,
        #[arg(long)]
        reason: String,
        /// The DUT's unit key (its hardware ID).
        #[arg(long)]
        unit_key: String,
        #[arg(long, default_value = "desk")]
        project: String,
        /// The test's definition hash, 64 hex; default is the hash of the test in the
        /// repo's suites.
        #[arg(long)]
        definition_hash: Option<String>,
        /// The image on the DUT.
        #[arg(long)]
        dut_image: Option<String>,
        #[arg(long)]
        note: Option<String>,
    },
    /// Propose a test, a capability or a hook for the engineer to confirm
    /// (decision 134). The crate checks it first; a proposal it refuses never
    /// reaches Core. Core keeps it and answers its hash; the engineer confirms
    /// it on the card in embarch-ui or in the terminal.
    TestPropose {
        /// test, capability or hook.
        kind: String,
        /// The definition, a JSON file.
        #[arg(long)]
        definition_file: PathBuf,
        /// The test's host study, a JSON file; goes with --bench-file.
        #[arg(long)]
        study_file: Option<PathBuf>,
        /// The suite bench the test runs on, a JSON file.
        #[arg(long)]
        bench_file: Option<PathBuf>,
        /// `{<measurement>: {by, source, range_min, range_max, resolution, u}}`, a JSON file.
        #[arg(long)]
        measured_file: Option<PathBuf>,
        /// A custom suite under `embarch/tests/suites/` to write the test into.
        #[arg(long)]
        suite: Option<String>,
        #[arg(long, default_value = "desk")]
        project: String,
    },
    /// Write or read a test plan under `embarch/tests/plans/`, or list a
    /// suite's applicable tests grouped by bench. Writing a plan selects its
    /// suite: the suite's benches are copied into `embarch/topologies/`,
    /// never over a saved bench (decision 134).
    TestPlan {
        /// The plan's file name, without `.json`.
        #[arg(long)]
        plan: Option<String>,
        /// List this suite's applicable tests, by bench.
        #[arg(long)]
        suite: Option<String>,
        /// A plan to write, a JSON file; needs --plan.
        #[arg(long)]
        definition_file: Option<PathBuf>,
        /// The DUT's capabilities to list against, a JSON array file.
        #[arg(long)]
        capabilities_file: Option<PathBuf>,
        #[arg(long, default_value = "desk")]
        project: String,
    },
    /// Prepare a HIL Test run and show its card (decision 135). Nothing is
    /// started: the engineer gives the go on the card or in their terminal.
    /// With --suite and no --test, --tag or --all, lists the applicable tests.
    RunTest {
        /// A saved plan under `embarch/tests/plans/`, without `.json`.
        #[arg(long)]
        plan: Option<String>,
        /// A suite, a repo one or a premade one Core reads.
        #[arg(long)]
        suite: Option<String>,
        /// A test id to run; repeat for more.
        #[arg(long = "test")]
        tests: Vec<String>,
        /// A tag; every test carrying it runs. Repeat for more.
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Every test of the suite that applies.
        #[arg(long)]
        all: bool,
        /// The DUT's capabilities `[{name, value, provenance}]`, a JSON file.
        #[arg(long)]
        capabilities_file: Option<PathBuf>,
        /// The hook mappings `[{hook, target}]`, a JSON file.
        #[arg(long)]
        hooks_file: Option<PathBuf>,
        /// End the run at the first fail.
        #[arg(long)]
        stop_on_fail: bool,
        /// The suite pin's commit for a plan built from --suite.
        #[arg(long)]
        commit: Option<String>,
        #[arg(long)]
        standard_name: Option<String>,
        #[arg(long)]
        standard_revision: Option<String>,
        #[arg(long)]
        declared_serial: Option<String>,
        #[arg(long)]
        board_revision: Option<String>,
        #[arg(long)]
        hardware_id: Option<String>,
        #[arg(long, default_value = "desk")]
        project: String,
    },
    /// Prepare a new Test run of what an interrupted run left pending
    /// (embarch-api decision 148, embarch-core decision 153) and show its
    /// card. Nothing is started: the new run has its own go.
    ResumeTest {
        /// The interrupted run to resume.
        run_id: String,
        /// The id the new run takes; a fresh one when omitted.
        #[arg(long)]
        new_run_id: Option<String>,
    },
    /// A Test run's state, current bench and test, verdicts so far and any
    /// waiting prompt (embarch-core decision 136).
    TestStatus {
        run_id: String,
        /// Each study's own status underneath.
        #[arg(long)]
        studies: bool,
    },
    /// Take the bench lease (embarch-core decision 93): this session holds
    /// both boards until it releases or the TTL runs out, and every other
    /// session's hardware call is refused by name. Prints the token once;
    /// export it as EMBARCH_LEASE_TOKEN so every later call, and embarch-atlas,
    /// sends it. Nothing renews a CLI-taken lease: run lease-renew, or take a
    /// long enough --ttl-s. Core releases a lease after 30 minutes with no
    /// hardware call.
    LeaseTake {
        /// Who is taking it, shown to anyone refused. Defaults to "embarch-api cli".
        #[arg(long)]
        holder: Option<String>,
        /// What for, shown to anyone refused.
        #[arg(long)]
        purpose: Option<String>,
        /// Seconds, 1 to 14400. Defaults to 3600.
        #[arg(long)]
        ttl_s: Option<u64>,
    },
    /// Renew the lease whose token EMBARCH_LEASE_TOKEN carries, to --ttl-s
    /// from now (its own TTL when omitted).
    LeaseRenew {
        #[arg(long)]
        ttl_s: Option<u64>,
    },
    /// Release the lease whose token EMBARCH_LEASE_TOKEN carries.
    LeaseRelease,
    /// Show the live bench lease (holder, purpose, expiry; never the token),
    /// or that there is none. Core releases a lease after 30 minutes with no
    /// hardware call.
    LeaseShow,
    /// Reset a project's target chip via embarch-core.
    Reset {
        project: String,
        #[command(flatten)]
        target: TargetSelection,
    },
    /// Read the serial console log for a project via embarch-core.
    SerialLog {
        /// Project name; not needed with --signal.
        #[arg(required_unless_present = "signal")]
        project: Option<String>,
        /// PREFERRED: a declared signal's name. Core resolves its USB serial to
        /// the port's current name and reads at the signal's baud.
        #[arg(long)]
        signal: Option<String>,
        /// With --signal: wait up to this many ms (max 10000) for a USB console
        /// that is re-enumerating, e.g. right after a reset.
        #[arg(long = "port-wait-ms")]
        port_wait_ms: Option<u64>,
        /// Fallback for an undeclared port: serial port to read from. Defaults
        /// to the project's configured serial_port.
        #[arg(long)]
        port: Option<String>,
        /// Baud rate. Defaults to the project's configured serial_baud, or
        /// 115200; with --signal, the signal's baud unless given here.
        #[arg(long)]
        baud: Option<u32>,
        /// How long to read for, in milliseconds. Defaults to 2000.
        #[arg(long = "duration-ms")]
        duration_ms: Option<u64>,
    },
    /// Submit a Study (embarch-study-designer's schema) for embarch-core to
    /// run against whatever DUT is connected through its dev-bench serial
    /// link. All three seals (steps_crc over steps, streams_crc over
    /// streams, protocols_crc over protocols) are recomputed and overwritten
    /// regardless of what's in the file.
    ///
    /// The study's `requires` names the dev-bench and DUT builds it is meant
    /// to run against ("any" if it genuinely doesn't matter); --reflash says
    /// what to do about it. --project is needed only to reflash the DUT: a
    /// study isn't tied to a configured project, but rebuilding that DUT's
    /// firmware is.
    RunStudy {
        /// Path to a JSON file matching Study's schema.
        #[arg(long = "study-file")]
        study_file: PathBuf,
        /// Which firmware to rebuild and reflash before running, from the
        /// working tree AS IT CURRENTLY STANDS: none (the default),
        /// dev-bench, dut, or both. Defaults to none because flashing is the
        /// destructive half — a study that merely observes a board you just
        /// flashed by hand should not silently overwrite it.
        ///
        /// This never runs `git checkout`. If the tree isn't at the revision
        /// the study requires, the run fails naming both revisions and
        /// leaves the tree — and the board — alone.
        #[arg(long, default_value = "none")]
        reflash: String,
        /// Proceed even though a version requirement isn't satisfied. The
        /// override is recorded in the result's provenance.overrides, never
        /// silently honoured. It does not cover a bench version Core did not
        /// report, which is always refused (embarch-api decision 105).
        #[arg(long = "allow-version-mismatch")]
        allow_version_mismatch: bool,
        /// Which configured project is the DUT. Required by
        /// `--reflash dut|both`, ignored otherwise: a study isn't tied to a
        /// project, but rebuilding the DUT's firmware is.
        #[arg(long)]
        project: Option<String>,
        #[command(flatten)]
        target: TargetSelection,
    },
    /// Get a submitted study's status via embarch-core.
    ///
    /// Without --follow this is a single snapshot, exactly as it has always
    /// been. With --follow it subscribes to embarch-core's live event stream
    /// (`GET /study/{id}/events`) and reports each step, sample batch and
    /// status change as it happens, until the study finishes.
    StudyStatus {
        study_id: String,
        /// Watch the study live instead of taking one snapshot.
        ///
        /// Subscribes to embarch-core's SSE event stream and prints one line
        /// per event. If the stream will not open, or drops mid-study, this
        /// falls back to polling the same endpoint the snapshot uses and says
        /// so on its own line — a lost stream is never a failed command.
        ///
        /// Under --json the output is **NDJSON**: one compact JSON object per
        /// line, ending with a `{"type": "summary", ...}` line. Every other
        /// subcommand's --json prints a single pretty object; a stream cannot,
        /// and line-delimited is what a reader of a stream can consume
        /// incrementally.
        #[arg(long, short = 'f')]
        follow: bool,
        /// Stop following after this many seconds even if the study has not
        /// finished. Only meaningful with --follow; unset follows to the end.
        ///
        /// Hitting it exits 1 — "watch this to the end, but not longer than
        /// N" was asked and the answer is no. A study that *fails* still
        /// exits 0: reporting a failed study is a successful report.
        #[arg(long = "follow-timeout")]
        follow_timeout: Option<u64>,
    },
    /// Fetch one declared stream tap's capture from a study, by the name the
    /// Study gave it. Serves the tap's rendered file when its declared
    /// StreamEncoding has one (CSV for Samples and GattTranscript), or its
    /// byte-for-byte capture when it doesn't (Raw, OutpostTrace) or when
    /// --raw is given. Writes to stdout, or to --out if given — and --out is
    /// the way to get a binary capture out intact. Run list-study-streams
    /// first rather than guessing a name: it also reports whether a capture
    /// was truncated. A study that declared no such tap is reported as an
    /// error naming study_id, not silently empty output.
    StudyStreamData {
        study_id: String,
        /// The tap's declared name — StreamTap.name in the submitted Study.
        #[arg(long)]
        name: String,
        /// Serve the byte-for-byte capture instead of the tap's rendered
        /// file. No effect on a tap whose encoding has no rendering.
        #[arg(long)]
        raw: bool,
        /// Write the capture to this file instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// A finished run's own `measurements.json`, exactly as embarch-core wrote
    /// it, before any publish: every entry's value, unit, by, u_source and
    /// declared_by unchanged. Writes to stdout, or to --out. A refusal is
    /// reported by name: no-such-run (404), still-running (409),
    /// no-measurements (422: none declared, not completed, or a host study with no parse step) or
    /// files-gone (410: discarded or swept by retention).
    StudyMeasurements {
        study_id: String,
        /// Write the file to this path instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// List what a completed study actually captured: one row per declared
    /// stream tap, with its name, bytes written, and whether it was
    /// TRUNCATED — which is how you learn a capture is short rather than
    /// complete (a retention rotation deleted a segment, or dev-bench
    /// reported dropping records). A row with 0 bytes is a tap that was
    /// declared and captured nothing, which is a different fact from a tap
    /// that was never declared.
    ListStudyStreams { study_id: String },
    /// List every study Core still retains, newest first (by start time; a
    /// study with none after those that have one, by id), each with its
    /// taps. Takes no lease. `--limit N` keeps the first N after sorting.
    ListStudies {
        #[arg(long)]
        limit: Option<usize>,
    },
    /// An outpost OutpostTrace tap's own load repartition: per-subject load
    /// shares and the coverage line, computed once on embarch-core rather
    /// than re-implemented here (suite decision 4) — the same answer
    /// embarch-ui's Trace tab already renders for a person. Fails rather
    /// than returning empty or zero: a tap that is not an OutpostTrace, one
    /// that has not rendered yet, or a rendered CSV whose columns don't
    /// match this build's expectation are all reported as an error naming
    /// why, never silently empty output. Run list-study-streams first
    /// rather than guessing a name.
    StudyStreamLoad {
        study_id: String,
        /// The tap's declared name — StreamTap.name in the submitted Study.
        #[arg(long)]
        name: String,
    },
    /// Export a framed analog tap as 16-bit PCM mono WAV at its declared rate:
    /// one file per gap-free segment, markers as WAV cue points plus an
    /// Audacity label file beside each, written to the study's export folder
    /// (its session's export_dir; --out-dir replaces it). The rate, block
    /// layout and export folder come from the Study JSON the run was
    /// submitted from. A tap with no declared rate is refused with the reason.
    ExportAudio {
        study_id: String,
        /// The tap's declared name — StreamTap.name in the submitted Study.
        #[arg(long)]
        name: String,
        /// The Study JSON the run was submitted from.
        #[arg(long)]
        study_file: PathBuf,
        /// Write here instead of the study's export folder.
        #[arg(long)]
        out_dir: Option<PathBuf>,
    },
    /// Build embarch-dev-bench's own firmware by running `west build`.
    /// No project — dev-bench isn't a `[[projects]]` entry, see config.rs's
    /// `DevBenchConfig`. Which board gets built comes from [dev_bench]
    /// config (board/chip/flash_format/artifact_path), not from a constant.
    /// Builds into `build/<board>/` under the workspace, so switching the
    /// board needs no hand step.
    BuildDevBench,
    /// Flash embarch-dev-bench's own firmware via embarch-core.
    FlashDevBench {
        /// Flash this file instead of dev-bench's own configured build
        /// artifact.
        #[arg(long)]
        firmware_path: Option<String>,
        /// Erase every writable flash region before writing, rather than
        /// only the sectors the new image covers. Without it, flash regions
        /// the new image doesn't cover (a Zephyr settings/NVS partition, and
        /// so any BLE bonds or provisioning state in it) survive from the
        /// previous firmware. Skips alias and non-writable regions (an
        /// STM32's option bytes) and never chip-erases; prints the erased
        /// ranges.
        #[arg(long)]
        erase: bool,
    },
    /// Build embarch-dev-bench's own firmware and, only if the build
    /// succeeds with a fresh artifact, flash it.
    BuildAndFlashDevBench {
        /// Erase every writable flash region before writing, rather than
        /// only the sectors the new image covers. Without it, flash regions
        /// the new image doesn't cover (a Zephyr settings/NVS partition, and
        /// so any BLE bonds or provisioning state in it) survive from the
        /// previous firmware. Skips alias and non-writable regions (an
        /// STM32's option bytes) and never chip-erases; prints the erased
        /// ranges.
        #[arg(long)]
        erase: bool,
    },
    /// Reset embarch-dev-bench's own chip via embarch-core — needed after
    /// flash-dev-bench/build-and-flash-dev-bench, since flashing halts the
    /// core rather than starting it running.
    ResetDevBench,
    /// Run the dev-bench Hello/HelloAck handshake on its own via
    /// embarch-core's GET /dev-bench/hello and report the identity
    /// cross-check — the only place in the suite that serves the JTAG-read
    /// identity, the board's self-reported identity and how they relate,
    /// together. Opens the dev-bench serial link just long enough for the
    /// handshake and closes it again; no Study runs and no firmware is
    /// flashed.
    ///
    /// Against a Core new enough to report all three identity fields, the
    /// output reads "complete" and renders self_reported_hardware_id (what
    /// the bench itself claims over the wire), probe_hardware_id (what the
    /// enrolled probe just read over JTAG) and link_identity (Core's own
    /// comparison of those two — "match"/"mismatch"/"not-reported"/
    /// "undeclared") verbatim under its own label. Read link_identity
    /// itself, never infer it from compatible or from the two ids' mere
    /// presence: "not-reported"/"undeclared" is the real, common answer
    /// today and is NOT a pass. Against an older Core (predating
    /// embarch-core decision 47's rename of hardware_id to
    /// self_reported_hardware_id), one or more of those three fields is
    /// missing, and the output instead leads with a line saying the
    /// cross-check is UNAVAILABLE and naming which field(s) this Core did
    /// not send (embarch-api decisions 58/59) — never read a missing field
    /// as a confirmed match.
    ///
    /// Exits nonzero with a distinct message on each of Core's two error
    /// statuses: 409 means a study is already using the dev-bench link and
    /// this call was refused rather than racing it — retry once the study
    /// finishes, this is not a fault; 502 means the handshake itself was
    /// attempted and failed (dev-bench absent, unreachable, reporting a
    /// declared identity mismatch, or reporting itself schema-incompatible)
    /// — that is a real bench problem to go look at, not a busy signal.
    DevBenchHello,
    /// Enroll a physical probe with embarch-topology's enrollment storage
    /// (`embarch-topology` decision 14), recording which board its serial number is
    /// wired to. Requires exactly one debug probe currently attached.
    EnrollProbe {
        /// Which slot on the bench this board fills: `dut` or `dev-bench`,
        /// and nothing else — Core answers 400 to anything outside that
        /// pair (`embarch-ui` decision 44). What the board is *called* goes
        /// in `--name`. Omitted, the board is a **bench board** (decision
        /// 84): flashed and checked by its probe serial, holding no role,
        /// and `--name` is then required.
        #[arg(long)]
        role: Option<String>,
        /// The probe-rs chip target this probe should attach as (e.g.
        /// "nRF54L15", "esp32c5").
        #[arg(long)]
        chip: String,
        /// Picks which currently-attached probe to enroll when more than
        /// one is present (`embarch-topology` decision 15).
        /// Omitted, falls back to "exactly one attached" — unchanged.
        #[arg(long)]
        probe_serial: Option<String>,
        /// What this physical board is called (e.g. "client-nucleo").
        /// Free text, recorded verbatim beside the role; the surfaces that
        /// render it resolve it against a firmware repo's
        /// `embarch/boards.toml`. Omitted, the board enrols unnamed.
        #[arg(long)]
        name: Option<String>,
    },
    /// Declare which **board type** is in a role — the shape a firmware
    /// repo builds for (`nrf54l15dk`), not a piece of hardware. Opens no
    /// probe: this half of a role carries no identity claim, so it works
    /// with nothing plugged in. `validate` is what reads silicon.
    SetRoleBoard {
        #[arg(long)]
        role: String,
        #[arg(long)]
        board: String,
        /// The probe-rs target that board type attaches as.
        #[arg(long)]
        chip: String,
    },
    /// Retract whatever board holds a role, leaving that role empty. Opens
    /// no probe, so an unplugged board retracts exactly like an attached
    /// one, and nothing enrolled under the role is reported as
    /// `removed: false` rather than as a failure. Also the way to clear a
    /// board enrolled under an invented role from before the vocabulary
    /// closed to dut/dev-bench.
    UnenrollProbe {
        /// The role to empty.
        #[arg(long, conflicts_with = "probe_serial", required_unless_present = "probe_serial")]
        role: Option<String>,
        /// Retract the board enrolled through this probe instead, whatever
        /// role it holds — the only way to retract a bench board.
        #[arg(long)]
        probe_serial: Option<String>,
    },
    /// Explicit, non-destructive re-check of an already-enrolled board's
    /// live identity via embarch-core (`embarch-core` decision 28) — the same
    /// check flash/reset/run-study already run mid-attach, callable on its
    /// own. A genuine identity mismatch exits nonzero with the recorded/live
    /// hardware IDs and a fix_it_url printed to stderr — never opened
    /// automatically (`embarch-topology`'s own `validate` CLI does the same).
    /// A probe that is unavailable — not found, or found but unable to
    /// open, power-check, attach, core-select, or read a hardware ID from —
    /// is a distinct condition, reported with its own lead and no
    /// fix_it_url (`embarch-core` decision 59, `embarch-api` decision 76).
    Validate {
        /// The enrollment role to re-check (e.g. "dev-bench"). Give this or
        /// --probe-serial.
        #[arg(long)]
        role: Option<String>,
        /// Re-check the board enrolled on this probe instead: any enrolled
        /// board, a role-less bench board included (`embarch-api` decision 95).
        #[arg(long, conflicts_with = "role")]
        probe_serial: Option<String>,
    },
    /// List the most recent topology-mismatch alerts from embarch-core's
    /// durable log (`embarch-core` decision 28).
    Alerts {
        /// How many of the most recent alerts to return.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Read entries of embarch-core's call log (`GET /call-log`, `embarch-core`
    /// decision 122): the one entry `--seq` names, or `--from` (inclusive) to
    /// `--to` (exclusive), the whole log by default. An entry's `seq` is its
    /// position. Not lease-gated.
    CallLog {
        /// The one entry with this `seq`.
        #[arg(long, conflicts_with_all = ["from", "to"])]
        seq: Option<usize>,
        /// First entry, inclusive.
        #[arg(long)]
        from: Option<usize>,
        /// End of the range, exclusive.
        #[arg(long)]
        to: Option<usize>,
    },
    /// List every USB serial port embarch-core's OWN machine currently
    /// enumerates (`GET /serial-ports`) — not this CLI's machine. Use this
    /// when a project has no configured serial_port, or when a port name
    /// guessed from this machine (e.g. a WSL2 /dev/ttyACM0) fails to open:
    /// serial-log wants a name Core's OS recognises, a Windows COM name on
    /// the suite's own primary topology. An empty list is a real answer —
    /// nothing plugged into Core's machine — not an error.
    ListSerialPorts,
    /// Declare (or re-declare) where a named DUT signal currently goes, via
    /// embarch-core (`embarch-topology` decision 18's 2026-08-25 amendment).
    /// Idempotent by name: re-declaring an existing name overwrites it — the
    /// migration path for moving a signal from a Direct route onto
    /// dev-bench pins or back, with no saved Study change, since a study
    /// names the signal and never its carrier.
    DeclareSignal {
        /// What a Study names when it taps this signal. Unique within the
        /// table.
        #[arg(long)]
        name: String,
        /// The enrollment role the signal comes out of (e.g. "dut"). Give
        /// this or --origin-board.
        #[arg(long)]
        origin_role: Option<String>,
        /// The role-less bench board the signal comes out of instead, by its
        /// enrolled name or probe serial (`embarch-topology` decision 48).
        #[arg(long, conflicts_with = "origin_role")]
        origin_board: Option<String>,
        /// dut-to-host, host-to-dut, or bidirectional.
        #[arg(long)]
        direction: String,
        /// direct (needs --port-serial) or via-dev-bench (needs --rx-pin
        /// and --tx-pin).
        #[arg(long = "route-kind")]
        route_kind: String,
        /// Required when --route-kind is direct: the USB-UART bridge's own
        /// serial number, one of list-serial-ports's serial_number values.
        #[arg(long)]
        port_serial: Option<String>,
        /// Only with --route-kind direct, when --port-serial's device exposes
        /// several serial ports under one serial: the USB interface number
        /// carrying this signal (list-serial-ports shows one per interface).
        #[arg(long)]
        interface: Option<u8>,
        /// Required when --route-kind is via-dev-bench: the declared
        /// dev-bench pin the signal's RX side terminates on.
        #[arg(long)]
        rx_pin: Option<String>,
        /// Required when --route-kind is via-dev-bench: the declared
        /// dev-bench pin the signal's TX side terminates on.
        #[arg(long)]
        tx_pin: Option<String>,
        /// The signal's own line rate (e.g. 115200 for a DUT console);
        /// without it Core uses its default.
        #[arg(long)]
        baud: Option<u32>,
        /// The command that switches this signal's output off: Core sends it
        /// at a study's start and a graceful stop. Left out, the stored
        /// line is kept; an empty value (`--safe-off ""`) clears it.
        #[arg(long)]
        safe_off: Option<String>,
    },
    /// Write a line to a declared host-to-dut or bidirectional signal and
    /// print what came back, via embarch-core (`embarch-core` decision 79).
    ///
    /// Exit codes: 0 a complete reply; 1 any failure; 3 --until given and
    /// never seen; 4 zero bytes back; 5 reply truncated. 3, 4 and 5 print
    /// one line to stderr and still print the reply.
    SignalExchange {
        /// The declared signal's name.
        #[arg(long)]
        name: String,
        /// What to send; a trailing newline is added unless --no-newline.
        #[arg(long)]
        write: String,
        /// Stop reading as soon as this text appears (e.g. "uart:~$ ").
        #[arg(long)]
        until: Option<String>,
        /// Read deadline in ms (Core's default 2000, cap 10000).
        #[arg(long)]
        timeout_ms: Option<u64>,
        /// Send --write exactly as given.
        #[arg(long)]
        no_newline: bool,
        /// Wait up to this long (ms, max 10000) for the signal's port to
        /// appear, e.g. a USB console re-enumerating after a reset.
        #[arg(long)]
        port_wait_ms: Option<u64>,
        /// Whether --until is searched only after the echo of the written
        /// line (Core's default, true). Pass `false` for a console with echo
        /// off, which never echoes, so the read would run to the timeout.
        #[arg(long)]
        match_after_echo: Option<bool>,
        /// Print the command's output alone: escape codes out (a cursor move
        /// kept as spaces), the echo and everything before it dropped, the
        /// closing prompt (the --until text) dropped. Same as the atlas
        /// `shell`. Not applied to --json.
        #[arg(long)]
        clean: bool,
    },
    /// Start recording a declared signal's console in the background, via
    /// embarch-core (`embarch-core` decision 92). Prints Core's answer (id,
    /// state); read it with `capture-read`, end it with `capture-stop`.
    CaptureStart {
        /// The declared signal's name (a direct route).
        signal: String,
        /// Core's default (60) and cap apply.
        #[arg(long)]
        max_s: Option<u64>,
        /// Core's default and cap apply.
        #[arg(long)]
        max_bytes: Option<u64>,
        #[arg(long, conflicts_with = "max_s", help = "Record until the bench lease ends (embarch-core decision 173); needs the lease; --max-bytes is then the disk cap")]
        until_lease_end: bool,
    },
    /// Print a background capture's text from byte offset --after, and on
    /// stderr the next offset to pass back, the state and any gaps (a USB
    /// device re-enumerating is not a failure).
    CaptureRead {
        signal: String,
        /// Byte offset to read from (default 0): the previous next_offset.
        #[arg(long)]
        after: Option<u64>,
        /// Most bytes to return; Core's cap applies.
        #[arg(long)]
        limit: Option<u64>,
        /// The id `capture-start` returned.
        #[arg(long)]
        id: Option<String>,
        #[command(flatten)]
        filter: CaptureFilterArgs,
        #[arg(long, help = "Print complete lines as `<utc> <text>`; implied by any filter flag")]
        lines: bool,
    },
    /// Stop a background capture and print its final text from --after. The
    /// capture is dropped: the next `capture-read` is a 404.
    CaptureStop {
        signal: String,
        #[arg(long)]
        after: Option<u64>,
        #[arg(long)]
        limit: Option<u64>,
        #[arg(long)]
        id: Option<String>,
        #[arg(long, help = "Export it into this directory first, as capture-export does")]
        export_dir: Option<PathBuf>,
        #[command(flatten)]
        filter: CaptureFilterArgs,
    },
    #[command(about = "Write a capture's raw bytes and its timestamped lines (JSON lines) into a directory (embarch-core decision 173)")]
    CaptureExport {
        signal: String,
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        id: Option<String>,
        #[command(flatten)]
        filter: CaptureFilterArgs,
        #[arg(long, help = "Keep appending until the capture ends")]
        follow: bool,
        #[arg(long, default_value_t = 2000, help = "How often --follow polls Core")]
        poll_ms: u64,
    },
    /// Run console commands across declared signals while recording others,
    /// and print one timeline of every row (`+ms signal| text`), filtered.
    /// Times are this client's, not Core's (decision 89). Steps, filters and
    /// listen go in as JSON, the shape of the `bench_exchange` MCP tool.
    BenchExchange {
        /// JSON array of steps: [{"signal":"bench","write":"pd status","until":"uart:~$ "}]
        #[arg(long)]
        steps: Option<String>,
        /// A signal to record from before the first step to --tail-ms after
        /// the last; repeatable.
        #[arg(long)]
        listen: Vec<String>,
        /// Keep recording this long after the last step (ms).
        #[arg(long)]
        tail_ms: Option<u64>,
        /// JSON object of per-signal filters keyed by signal name ("*" for the
        /// rest): {"dut":{"level":"wrn","exclude":["noise"],"max_lines":50}}
        #[arg(long)]
        filters: Option<String>,
        /// A snapshot from `[projects.snapshots.<name>]`; runs after --steps.
        #[arg(long)]
        snapshot: Option<String>,
        /// The project declaring the snapshot (optional when only one does).
        #[arg(long)]
        project: Option<String>,
        /// Read listened consoles this often (ms, default 100, minimum 20).
        #[arg(long)]
        poll_ms: Option<u64>,
    },
    /// Read 32-bit words of an enrolled target's memory over its probe, via
    /// embarch-core (`embarch-core` decision 81). Every range is read under
    /// one halt of a running core, which is then let run again; the answer
    /// says for how long.
    MemRead {
        /// ADDRESS[:WORDS], hex (0x...) or decimal, the address a multiple of
        /// 4; WORDS defaults to 1. Repeat for more ranges (Core's caps: 32
        /// ranges, 256 words in all).
        #[arg(long = "range", required = true)]
        ranges: Vec<String>,
        /// The enrolled role to read from; dut when neither this nor
        /// --probe-serial is given.
        #[arg(long)]
        role: Option<String>,
        /// Read the board enrolled on this probe instead, a bench board
        /// included (`embarch-api` decision 95).
        #[arg(long, conflicts_with = "role")]
        probe_serial: Option<String>,
    },
    /// Where a core is, read-only, via embarch-core (`embarch-core` decision
    /// 97). Never halts unless --halt: reads DHCSR and DWT_PCSR samples; with
    /// --halt it stops the core once (counted in halt_count), reads its
    /// registers and puts it back as found.
    CoreState {
        /// The enrolled role to read from; dut when neither this nor
        /// --probe-serial is given.
        #[arg(long)]
        role: Option<String>,
        /// As mem-read's --probe-serial (`embarch-api` decision 95).
        #[arg(long, conflicts_with = "role")]
        probe_serial: Option<String>,
        /// Halt the core once to read R0-R12, SP, LR, PC, xPSR, CONTROL,
        /// PRIMASK and SCB_ICSR; it is left as found.
        #[arg(long)]
        halt: bool,
        /// DWT_PCSR samples, 1 ms apart, when not halting (1 to 64).
        #[arg(long, default_value_t = 8)]
        samples: u32,
    },
    /// List every declared signal link via embarch-core. An empty list is
    /// the normal starting state — nothing has been wired yet.
    ListSignals,
    /// Un-declare a signal via embarch-core. Reports removed=false, not an
    /// error, when nothing was declared under that name.
    RemoveSignal {
        /// The declared signal's name, as given to declare-signal.
        name: String,
    },
    /// Declare dev-bench's runtime link via embarch-core: the bridge's own
    /// USB serial number and/or which interface of it, and/or a CDC control
    /// port's USB identity (--control-vid/--control-pid, hexadecimal, with
    /// or without 0x), and/or --clear-control-port. At least one must be
    /// given. dev-bench must already be enrolled via enroll-probe first —
    /// this only ever amends that existing row.
    DevBenchLink {
        /// The link bridge's own USB serial number.
        #[arg(long)]
        serial: Option<String>,
        /// Which interface of that bridge is the link — needed when the
        /// bridge exposes more than one VCOM port under the same serial
        /// (the nRF54L15DK's own case, interface 2).
        #[arg(long)]
        interface: Option<u8>,
        /// Forget a recorded link serial; detection returns to the enrolled probe's own.
        #[arg(long, conflicts_with = "serial")]
        clear_serial: bool,
        /// Forget a recorded link interface.
        #[arg(long, conflicts_with = "interface")]
        clear_interface: bool,
        /// USB vendor ID of a CDC control port, hexadecimal (2fe3 or 0x2fe3).
        /// Detection then finds the bench by it, not by the SEGGER VID.
        #[arg(long, requires = "control_pid")]
        control_vid: Option<String>,
        /// USB product ID of the control port, hexadecimal.
        #[arg(long, requires = "control_vid")]
        control_pid: Option<String>,
        /// The control port's own USB serial number.
        #[arg(long, requires = "control_vid")]
        control_serial: Option<String>,
        /// Which interface of a composite device is the control port.
        #[arg(long, requires = "control_vid")]
        control_interface: Option<u8>,
        /// Forget a recorded control port; detection returns to the SEGGER VID.
        #[arg(long, conflicts_with = "control_vid")]
        clear_control_port: bool,
    },
    /// Print the version numbers compiled into THIS binary: its crate
    /// version, the commit it was built from (and whether that build had
    /// uncommitted changes, and the checkout it was built in), the
    /// `embarch-study-designer` host type schema version it submits studies
    /// under, and its `--json` shape version.
    ///
    /// Loads no config and contacts no embarch-core — these are facts about
    /// the installed binary, not about a running system, and the caller that
    /// needs them most (`embarch doctor`'s schema-agreement check) is
    /// diagnosing a machine where the config or Core may be exactly what is
    /// broken. `--json` is the surface to read: `host_type_schema_version`.
    Versions,
    /// Round-trip a west manifest's module patch series through one scratch
    /// checkout (export, import, regroup). Needs only `git`: no config, no Core.
    Patches {
        #[command(subcommand)]
        action: patches::PatchesAction,
    },
    /// The engineer's own acts, sent with the person's token and only after a
    /// typed `yes`: confirm a definition, give a Test run's go, answer its
    /// prompt, declare a unit or a name. A person's verb: no MCP tool has it.
    Person {
        #[command(subcommand)]
        action: person_cli::PersonAction,
    },
    /// Check a published Study zip offline: signatures, manifest, measurements,
    /// labels, exports and the run log's segment, from the zip and Core's
    /// public key alone. Needs no config and no Core; exits 1 when a check fails.
    Verify {
        zip: PathBuf,
        /// Core's public key, 64 hex characters, as the engineer handed it out
        /// of band (never one read from the zip). Its SHA-256 is the key
        /// fingerprint.
        #[arg(long)]
        public_key: String,
        /// The attested key fingerprint from Core's elevated install. Without
        /// it, or with another, the result says "origin unattested".
        #[arg(long)]
        attested_fingerprint: Option<String>,
    },
    /// Print the public key of the Core `status` reaches (64 hex characters,
    /// the form `verify --public-key` takes) and its SHA-256 fingerprint, after
    /// checking Core's signature over a fresh nonce's challenge frame. Exits 1,
    /// saying why, when the signature does not check or Core is unreachable.
    CoreKey,
    /// Print the hardware-in-the-loop guide embedded in this binary (`guide
    /// hil [live|study|test]`). Needs no config, no Core and no embarch-doc.
    Guide {
        #[command(subcommand)]
        action: guide::GuideAction,
    },
    /// Fold review fixes into the commits they belong to and restack a PR
    /// stack (plan, fold, restack). Needs only `git`: no config, no Core.
    Stack {
        #[command(subcommand)]
        action: stack::StackAction,
    },
}

fn main() -> Result<()> {
    // `Builder::thread_stack_size` only sizes threads the *runtime* spawns
    // (worker/blocking-pool threads) — the top-level future driven by
    // `block_on` still runs on whatever thread calls it, which for a plain
    // `fn main` is the process's own main thread, at the OS/platform
    // default (8 MiB on Linux, 1 MiB on Windows) with no `Builder` knob to
    // change it. That's not enough to deserialize a real `StudyResult` in
    // place (~1.3 MB by value, `embarch-study-designer`'s
    // worst-case-capacity `heapless` fields, `embarch-core`
    // decision 24, plus unoptimized debug-build frame overhead on top) —
    // confirmed via a real crash, not just the type's known size: this
    // exact shape (`Builder::thread_stack_size` alone, no thread
    // respawn) still `SIGABRT`-crashed on `main` itself serving
    // `study_status` for a real 3-step Milestone 3 study
    // (`BleConnect`->`GattDiscover`->`GattMonitorAll`) against real
    // hardware, both over MCP and via this same subcommand run directly.
    // Matches the exact "debug builds only" risk
    // `embarch-study-designer` decision 63 (`decisions/limits.md`) already tracked from a smaller
    // 2-step case — this is that same bug, not a new one, just the first
    // real GATT-sized trigger, and the first time it's needed a real
    // production fix rather than a test-only `RUST_MIN_STACK`/
    // `std::thread::Builder` workaround (already used for exactly this in
    // `study.rs`'s own tests — same fix, now applied to the real binary).
    // The actual fix: spawn the runtime itself, `block_on` included, on a
    // dedicated thread with an explicit stack size, since that's the only
    // lever that covers the calling thread too. 512 MiB is what empirical
    // testing required: 64 MiB — matching the `RUST_MIN_STACK` value this
    // repo's tests already use for the same underlying cause — still
    // overflowed against this real GATT-heavy payload.
    std::thread::Builder::new()
        .stack_size(512 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(512 * 1024 * 1024)
                .build()
                .context("failed to build the tokio runtime")?
                .block_on(async_main())
        })
        .context("failed to spawn main worker thread")?
        .join()
        .map_err(|_| anyhow::anyhow!("main worker thread panicked"))?
}

async fn async_main() -> Result<()> {
    // Parsed before logging is installed, not after: `logging::init` needs
    // to know which mode this process is, and the presence of a subcommand
    // is the only thing that says so (§3 decision 43 — one file, both
    // modes, every line tagged with which). Nothing logs before this point,
    // and clap reports its own errors without tracing.
    let cli = Cli::parse();
    logging::init(if cli.command.is_some() {
        logging::Mode::Cli
    } else {
        logging::Mode::Mcp
    });
    // `versions` answers from compiled constants alone, so it is dispatched
    // **before** config resolution rather than through `cli::run` (decision
    // 52). Every other subcommand needs a `Config` and a `CoreClient`, and a
    // missing or unreadable config exits 1 below — which would make the one
    // subcommand whose whole job is "what is this binary" unreadable on a
    // machine whose config is the thing being diagnosed. `cli::run` keeps a
    // matching arm so the surface is exhaustive from either entry point.
    if matches!(cli.command, Some(Commands::Versions)) {
        std::process::exit(cli::versions(cli.json));
    }
    // `patches` is host-side git work only (decision 92): same early dispatch.
    if let Some(Commands::Patches { action }) = cli.command {
        std::process::exit(patches::run(action, cli.json));
    }
    // `guide` prints compiled-in text (decision 108): same early dispatch.
    if let Some(Commands::Guide { action }) = cli.command {
        std::process::exit(guide::run(action, cli.json));
    }
    // `verify` reads a zip and a key, nothing else (decision 118): same early dispatch.
    if let Some(Commands::Verify { zip, public_key, attested_fingerprint }) = &cli.command {
        std::process::exit(cli::verify(zip, public_key, attested_fingerprint.as_deref(), cli.json));
    }
    // `stack` is host-side git work only (decision 96): same early dispatch.
    if let Some(Commands::Stack { action }) = cli.command {
        std::process::exit(stack::run(action, cli.json));
    }
    // Grouped into one fallible step so a CLI run can report a startup
    // failure *through the surface it was asked for*. Returning these
    // straight out of `async_main` printed Rust's default `Err` rendering
    // to stderr and left `--json` with no object at all — see
    // `cli::startup_failure`. MCP mode still returns the error: there is no
    // JSON surface to put it on, and a protocol-level failure to start is
    // what `interfaces/tools.md` already says an unloadable config is.
    let startup = (|| -> Result<(PathBuf, Config, CoreClient)> {
        let config_path = embarch_core_client::config_discovery::find_config_path(
            cli.config.as_deref(),
            &std::env::current_dir().context("cannot read the working directory")?,
        )?;

        let mut config = Config::load_from_path(&config_path)
            .with_context(|| format!("failed to load config from {}", config_path.display()))?;
        // Decision 106: a worktree session builds its own tree, not the
        // main clone the linked config names.
        if let Ok(cwd) = std::env::current_dir() {
            for note in worktree::rebase_onto_worktree(&mut config, &cwd)? {
                tracing::info!("{note}");
            }
        }
        let core = agent_core_client(&config.core)
            .context("failed to build embarch-core client")?
            .with_lease_required(embarch_core_client::lease_gate::required_by_env());
        Ok((config_path, config, core))
    })();

    let (config_path, config, core) = match startup {
        Ok(started) => started,
        Err(e) => {
            if cli.command.is_some() {
                let message = format!("{e:#}");
                tracing::error!("cli invocation failed before it started: {message}");
                std::process::exit(cli::startup_failure(cli.json, message));
            }
            return Err(e);
        }
    };

    if let Some(command) = cli.command {
        // A one-shot CLI run would otherwise leave nothing in the logfile at
        // all — most subcommands emit no `tracing` events of their own, and
        // the process is gone before anyone looks (§3 decision 43's whole
        // motivating case). These two lines are the record: what was asked
        // for, and how it came out. `{command:?}` is clap's derived `Debug`,
        // which carries the subcommand's own arguments with it.
        tracing::info!("cli invocation: {command:?} (config {})", config_path.display());
        let exit_code = cli::run(command, cli.json, cli.as_person, Arc::new(config), core).await;
        tracing::info!("cli invocation finished with exit code {exit_code}");
        std::process::exit(exit_code);
    }

    tracing::info!(
        "embarch-api starting (config {}): {} project(s) configured, core base_url={}{}",
        config_path.display(),
        config.projects.len(),
        config.core.base_url,
        if config.core.is_auto() {
            " (resolved on first use)"
        } else {
            ""
        }
    );

    // Renews whichever lease this process sends a token for (one it took, or
    // one inherited from EMBARCH_LEASE_TOKEN), so a holder does not depend on
    // a model remembering to (decision 90).
    let keepalive = core.clone();
    tokio::spawn(async move { keepalive.lease_keepalive().await });

    let server = EmbarchApi::new(Arc::new(config), core).with_config_path(config_path.clone());
    let running = server
        .serve(rmcp::transport::stdio())
        .await
        .context("failed to start MCP stdio server")?;
    running.waiting().await.context("MCP server exited with an error")?;

    Ok(())
}

/// The client the MCP server and the CLI verbs use: always the agent's token
/// (`embarch-api` decision 109). Only `person` and `--as-person` (cli.rs, decisions 141, 143) reach the person's.
fn agent_core_client(config: &CoreConfig) -> Result<CoreClient> {
    CoreClient::new_with_scope(config, TokenScope::Agent)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_client_is_built_with_the_agents_token_even_when_a_person_token_is_configured() {
        let cfg: CoreConfig = serde_json::from_value(serde_json::json!({
            "base_url": "http://127.0.0.1:1", "token": "agent-t", "person_token": "person-t"
        }))
        .unwrap();
        assert_eq!(agent_core_client(&cfg).unwrap().scope(), TokenScope::Agent);
    }

    use super::*;
}
