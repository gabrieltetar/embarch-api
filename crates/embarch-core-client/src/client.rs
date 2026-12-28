use anyhow::{anyhow, Context, Result};
use bytes::Bytes;
use embarch_study_designer::{StreamEncoding, Study, StudyResult};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::OnceCell;

use crate::{CoreConfig, TokenScope};

mod analyzer;
pub use analyzer::{AnalyzerRead, AnalyzerStart};
use embarch_topology::software::{ProbeOutcome, TopologyClass};

/// Where Core's address comes from.
enum Address {
    /// Declared in config, used as-is.
    Declared(String),
    /// `base_url = "auto"` — discovered by probing (config.rs, decision
    /// 11). Deliberately not resolved at construction time: the startup
    /// connectivity check is MCP-mode-only and `list_projects` is meant to
    /// work with Core down, both of which eager resolution would break.
    Auto {
        host: Option<String>,
        port: u16,
    },
    Container {
        default_port: u16,
    },
}

#[derive(Clone)]
pub struct CoreClient {
    address: Arc<Address>,
    /// Resolution happens at most once per process. Not persisted anywhere:
    /// the next invocation re-resolves, which is exactly what makes a changed
    /// WSL2 gateway IP a non-event. Carries the winning `TopologyClass`
    /// alongside the address — `flash`'s only consumer (§9 of the design
    /// doc, the 2026-08-18 Session-0/UNC finding): a `WslHost`/`Remote` Core
    /// can't be assumed to share a filesystem with this process, so `flash`
    /// uploads bytes instead of sending a path for those classes.
    resolved: Arc<OnceCell<(String, TopologyClass)>>,
    token: String,
    /// `token` came from config or a named env var, not from the machine-wide
    /// file: it wins over the development token, but still waits for a challenge.
    token_explicit: bool,
    /// Where the fingerprint and development token are read from; `None` is the
    /// real discovery. Only [`CoreClient::with_store_dirs`] sets it.
    store_dirs: Option<(PathBuf, PathBuf)>,
    container: Option<crate::container::ContainerMode>,
    /// What the last challenge decided, cleared when the connection drops so a
    /// reconnect asks again. Held across the challenge, so concurrent first
    /// requests make one.
    trust: Arc<tokio::sync::Mutex<Option<Trust>>>,
    /// Which of Core's two tokens `token` is. Fixed at construction.
    scope: TokenScope,
    /// The bench lease this process holds or was handed (decision 93 of
    /// embarch-core; `embarch-api` decision 90). `dispatch` sends it as
    /// `X-Embarch-Lease` on every request; when empty it falls back to
    /// `EMBARCH_LEASE_TOKEN`, which is how a second process inherits one.
    lease: Arc<Mutex<HeldLease>>,
    /// Refuse a hardware route while no lease is live (`embarch-api` decision
    /// 101). Set by [`CoreClient::with_lease_required`], off everywhere else,
    /// which leaves `embarch-ui` and the other users of this crate unchanged.
    lease_required: bool,
    client: reqwest::Client,
    status_timeout: Duration,
    reset_timeout: Duration,
    flash_timeout: Duration,
    bootload_timeout: Duration,
    serial_timeout: Duration,
    study_timeout: Duration,
}

/// The token chosen after a challenge, and what chose it.
#[derive(Clone)]
struct Trust {
    token: String,
    attestation: crate::attest::Attestation,
}

/// `POST /auth/challenge`'s answer, exactly as Core sent it (nothing checked).
#[derive(Debug, Clone, Deserialize)]
pub struct ChallengeAnswer {
    pub frame: String,
    pub core_nonce: String,
    pub keyid: String,
    pub public_key: String,
    pub signature: String,
}

// `Serialize`/`Clone` added 2026-08-24 (`ProbeInfo`, `StatusResponse`,
// `EnrolledBoardResponse`, `AlertResponse`, `DevBenchPortResponse`) —
// `embarch-ui`'s Dashboard/Topology tabs re-serialize what they deserialize
// from Core, to hand it back to the browser as JSON/SSE payloads.
// `embarch-api` itself never needed either derive, but adding them is
// behavior-neutral for every existing deserialize-only caller.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeInfo {
    pub identifier: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub serial_number: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "StatusWire")]
pub struct StatusResponse {
    pub status: String,
    pub probes: Vec<ProbeInfo>,
    /// The **host type** schema version Core was built against, read from
    /// `host_type_schema_version` and, failing that, the older
    /// `study_designer_schema_version` (embarch-api decision 58; see
    /// [`StatusWire`])
    /// (`embarch-study-designer` decision 12 and its
    /// 2026-08-25 amendment) — the number that guards this hop, which
    /// carries `Study`/`StudyResult` whole rather than the dev-bench subset.
    ///
    /// `Option` only so a Core predating the field still *parses*, which is
    /// what lets [`CoreClient::post_study`] report the drift by name instead
    /// of failing as an opaque JSON decode error. `None` is not treated as
    /// "compatible" — see that method.
    pub host_type_schema_version: Option<u32>,
    /// The live bench lease without its token, `None` when none is live or
    /// Core predates the lease (embarch-core decision 93).
    #[serde(default)]
    pub lease: Option<LeaseView>,
    /// The last image Core flashed or bootloaded per chip since it started.
    /// **An absent entry means unknown, not "nothing flashed"**: the record
    /// is in memory and a flash by another tool does not appear. `None` for a
    /// Core that predates it (unknown, embarch-api decision 58); `Some([])`
    /// is Core saying it has flashed nothing since it started.
    #[serde(default)]
    pub last_images: Option<Vec<FlashedImage>>,
    /// Which Core this is: `"service"` or `"development"` (embarch-core
    /// decision 129). `None` for a Core predating it: unknown, not `service`.
    #[serde(default)]
    pub mode: Option<String>,
    /// The fingerprint of the key Core seals attestations with (decision 129).
    /// `None` for a Core predating it.
    #[serde(default)]
    pub keyid: Option<String>,
    #[serde(default)]
    pub statement: Option<serde_json::Value>,
}

/// `GET /status`'s body as Core serves it, before [`StatusResponse`] folds the
/// two spellings of the host-type schema version into one field. A Core that
/// has both serves both keys, so `#[serde(alias)]` on one field would fail
/// that body as a duplicate field; two fields cannot.
#[derive(Deserialize)]
struct StatusWire {
    status: String,
    probes: Vec<ProbeInfo>,
    #[serde(default)]
    host_type_schema_version: Option<u32>,
    #[serde(default)]
    study_designer_schema_version: Option<u32>,
    #[serde(default)]
    lease: Option<LeaseView>,
    #[serde(default)]
    last_images: Option<Vec<FlashedImage>>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    keyid: Option<String>,
    #[serde(default)]
    statement: Option<serde_json::Value>,
}

impl From<StatusWire> for StatusResponse {
    fn from(w: StatusWire) -> Self {
        StatusResponse {
            status: w.status,
            probes: w.probes,
            host_type_schema_version: w.host_type_schema_version.or(w.study_designer_schema_version),
            lease: w.lease,
            last_images: w.last_images,
            mode: w.mode,
            keyid: w.keyid,
            statement: w.statement,
        }
    }
}

/// Environment variable `dispatch` reads on every request for a lease token
/// when this process holds none of its own. `embarch-atlas` reaches Core only
/// by running the `embarch-api` CLI, so exporting this reaches it unchanged.
pub const LEASE_TOKEN_ENV: &str = "EMBARCH_LEASE_TOKEN";

/// The request header Core reads the lease token from.
pub const LEASE_HEADER: &str = "X-Embarch-Lease";

/// A bench lease as Core shows it: everything except the token.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LeaseView {
    pub holder: String,
    pub purpose: String,
    pub started_at: String,
    pub expires_at: String,
    pub ttl_s: u64,
}

/// `POST /lease`'s answer: the view plus the token, which Core shows once.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LeaseGrant {
    pub token: String,
    #[serde(flatten)]
    pub lease: LeaseView,
}

/// One `last_images` entry of `GET /status`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FlashedImage {
    pub chip: String,
    #[serde(default)]
    pub probe_serial: Option<String>,
    pub path: String,
    #[serde(default)]
    pub sha256: Option<String>,
    pub flashed_at: String,
    #[serde(default)]
    pub lease_holder: Option<String>,
}

/// Core refused a hardware request, or a lease call, because another session
/// holds the bench. `message` is Core's own text, verbatim: it names the
/// holder, the purpose, and when the lease started and expires.
#[derive(Debug)]
pub struct LeaseHeldError {
    pub message: String,
}

impl std::fmt::Display for LeaseHeldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LeaseHeldError {}

/// A session made to hold the bench lease tried a hardware route while no
/// lease was live (`embarch-api` decision 101). Never reached Core's route.
#[derive(Debug)]
pub struct LeaseRequiredError;

impl std::fmt::Display for LeaseRequiredError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "no bench lease is live, and this session must hold one for hardware ({} is set): take one with \
             the lease_take tool or `embarch-api lease-take`; a token taken in another process reaches this \
             one through {LEASE_TOKEN_ENV}",
            crate::lease_gate::REQUIRE_LEASE_ENV
        )
    }
}

impl std::error::Error for LeaseRequiredError {}

/// This process's lease is gone (Core answered a renew `404`: released after
/// 30 minutes with no hardware call, expired, or Core restarted), so a
/// hardware route is refused here, before Core, until the lease is taken again
/// (`embarch-api` decisions 90 and 101). `reason` is Core's own text.
#[derive(Debug)]
pub struct LeaseGoneError {
    pub reason: String,
}

impl std::fmt::Display for LeaseGoneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "this session's bench lease is gone ({}): take it again with the lease_take tool or `embarch-api lease-take`",
            self.reason
        )
    }
}

impl std::error::Error for LeaseGoneError {}

/// Core's `409` body for a request without the live lease's token starts
/// with this (`embarch-core` `lease.rs`, `LeaseView::refusal`). The only
/// thing that tells it from a study or dev-bench `409`, which share the status.
const LEASE_REFUSAL_PREFIX: &str = "bench leased by ";

fn lease_refusal(status: reqwest::StatusCode, body: &str) -> Option<anyhow::Error> {
    (status == reqwest::StatusCode::CONFLICT && body.starts_with(LEASE_REFUSAL_PREFIX))
        .then(|| anyhow::Error::new(LeaseHeldError { message: body.to_string() }))
}

/// The lease this process holds, and when it last renewed it.
#[derive(Default)]
struct HeldLease {
    token: Option<String>,
    ttl_s: Option<u64>,
    renewed: Option<Instant>,
    /// Core's reason when a renew found no lease live. While set, no token is
    /// sent (`EMBARCH_LEASE_TOKEN` included) and gated routes refuse here.
    /// Cleared by taking, adopting or releasing a lease.
    gone: Option<String>,
}

/// `embarch-api` and Core disagree about `embarch-study-designer`'s host
/// type schema (`embarch-study-designer` decision 12).
/// Downcastable so a caller can distinguish it from a transport failure —
/// the same idiom `StudyConflictError` already uses.
#[derive(Debug)]
pub struct SchemaVersionMismatch {
    pub api_version: u32,
    /// `None` when Core served no version at all, i.e. a Core built before
    /// the constant was split out onto `GET /status`.
    pub core_version: Option<u32>,
}

impl std::fmt::Display for SchemaVersionMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.core_version {
            Some(core) => write!(
                f,
                "embarch-study-designer host type schema mismatch: this embarch-api was built \
                 against v{}, embarch-core reports v{core}. A `Study` crosses this hop whole, so \
                 submitting across the drift would fail in whatever way serde happens to fail. \
                 Rebuild and redeploy whichever side is behind.",
                self.api_version
            ),
            None => write!(
                f,
                "embarch-study-designer host type schema mismatch: this embarch-api was built \
                 against v{}, and embarch-core served no version at all — it predates \
                 `GET /status` carrying one (`embarch-study-designer` decision 12's 2026-08-25 amendment). \
                 Redeploy embarch-core.",
                self.api_version
            ),
        }
    }
}

impl std::error::Error for SchemaVersionMismatch {}

#[derive(Debug, Serialize)]
struct FlashRequest<'a> {
    chip: &'a str,
    firmware_path: &'a str,
    format: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_address: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    probe_serial: Option<&'a str>,
    /// Omitted entirely when false, so a Core predating the field is
    /// unaffected by callers that don't ask for an erase.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    erase: bool,
    /// The build's `outpost-manifest.json`, when one sits beside the artifact.
    /// Omitted entirely when there is none, so a Core predating the field is
    /// unaffected.
    #[serde(skip_serializing_if = "Option::is_none")]
    manifest_path: Option<&'a str>,
}

/// The manifest an `embarch-outpost` build leaves beside its artifact
/// (`embarch-outpost` decision 9).
///
/// **Derived from the firmware path rather than passed in**, deliberately.
/// That decision says the engineer never handles this file, "because the
/// failure mode of forgetting is not a visible error but a silently
/// mislabelled trace, and the only reliable fix is for the manifest to travel
/// automatically with the build that produced it." A parameter is a thing a
/// caller can forget, and this crate has a dozen `flash` call sites across
/// `tools.rs`, `cli.rs` and `reflash.rs` — every one of which would be a place
/// to forget it. A rule applied here cannot be.
///
/// Absent for anything that is not an outpost-carrying build, including every
/// dev-bench flash, which is why nothing needs to know which board it is
/// talking to.
fn manifest_beside(firmware_path: &str) -> Option<PathBuf> {
    let path = Path::new(firmware_path).parent()?.join(OUTPOST_MANIFEST_FILE);
    path.is_file().then_some(path)
}

/// The name `embarch-outpost`'s post-link CMake step emits.
const OUTPOST_MANIFEST_FILE: &str = "outpost-manifest.json";

#[derive(Debug, Deserialize)]
pub struct FlashResponse {
    pub flashed: bool,
    pub chip: String,
    /// Ranges `erase: true` blanked, like `"0x08000000..0x08080000"`
    /// (`embarch-core` decision 84). `Some(empty)` without `erase` or after a
    /// vendor-tool flash; `None` when Core did not say (an older Core), which
    /// is not the same answer as "nothing erased" (decision 58).
    #[serde(default)]
    pub erased: Option<Vec<String>>,
}

/// What a bootload is told about the DUT, from the project's
/// `[projects.bootload]` table. Every field is optional on the wire.
#[derive(Debug, Default, Clone)]
pub struct BootloadOptions {
    pub entry_command: Option<String>,
    pub entry_line_ending: Option<String>,
    pub buffer_size: Option<u32>,
}

/// `POST /bootload`'s answer (`embarch-core` decision 77).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BootloadResponse {
    pub bytes: u64,
    pub requests: u64,
    pub duration_ms: u64,
    pub upload_ms: u64,
    /// `already-in-bootloader` or `shell-command`.
    pub entered_via: String,
    pub bootloader_port: String,
    /// Whether the application enumerated again after the reset — reported,
    /// not asserted. `None` when no application identity is declared.
    pub app_reappeared: Option<bool>,
}

#[derive(Debug, Serialize)]
struct DeclareBootloadPortsRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    app: Option<&'a UsbPortId>,
    bootloader: &'a UsbPortId,
}

/// A `404` from a bootload route with no body is axum's own answer for a
/// route it does not have — a Core older than `embarch-core` decision 77 —
/// while Core's own `404`s always say why. Told apart so the remedy is the
/// right one.
fn bootload_route_missing(status: reqwest::StatusCode, body: &str) -> Option<anyhow::Error> {
    (status == reqwest::StatusCode::NOT_FOUND && body.trim().is_empty()).then(|| {
        anyhow!(
            "embarch-core returned 404 with no body: this Core predates bootloading \
             (embarch-core decision 77); deploy a newer one"
        )
    })
}

/// The instrument routes' version of [`bootload_route_missing`]: a body-less
/// `404` is a Core older than `embarch-core` decision 104.
fn instrument_route_missing(status: reqwest::StatusCode, body: &str) -> Option<anyhow::Error> {
    (status == reqwest::StatusCode::NOT_FOUND && body.trim().is_empty()).then(|| {
        anyhow!(
            "embarch-core returned 404 with no body: this Core predates bench instruments \
             (embarch-core decision 104); deploy a newer one"
        )
    })
}

#[derive(Debug, Serialize)]
struct ResetRequest<'a> {
    chip: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    probe_serial: Option<&'a str>,
}

#[derive(Debug, Deserialize)]
pub struct ResetResponse {
    pub reset: bool,
}

/// Request body for [`CoreClient::set_dev_bench_link`] — mirrors Core's own
/// `SetDevBenchLinkRequest` (`embarch-core`'s `api.rs`). Write-only: no
/// `GET` echoes this back, unlike [`SignalLink`], so this is a plain
/// `Serialize` struct rather than a round-trip type.
#[derive(Debug, Serialize)]
struct SetDevBenchLinkRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    serial: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    interface: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    control_port: Option<UsbPortId>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    clear_serial: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    clear_interface: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    clear_control_port: bool,
}

/// `embarch-core`'s `POST /probes/enroll` — the
/// only sanctioned way to populate/update embarch-topology's enrollment
/// storage, which `embarch-topology` decision 14 moved into that crate while
/// leaving the route itself Core's (that crate's decision 28 names this route
/// as "the Core route that owns the mutation"). Thin request/response wrappers, matching every other Core call in
/// this file: `embarch-api` holds no opinion on the shape of that enrollment
/// record itself, just relays this one call (decision 34's own rationale for why
/// this stays a two-layer wrapper rather than growing config of its own).
#[derive(Debug, Serialize)]
struct EnrollProbeRequest<'a> {
    role: &'a str,
    chip: &'a str,
    /// Picks which currently-attached probe to enroll when more than one is
    /// present (`embarch-topology` decision 15's optional override; the
    /// "exactly one attached" requirement it relaxes is `embarch-core`
    /// decision 22's, whose mechanism `embarch-topology` decision 14 moved) — omitted,
    /// Core falls back to its original "exactly one attached" requirement.
    /// Added 2026-08-24: this field existed on Core's side since
    /// `embarch-topology` decision 15 but had no way to reach it through this client until `embarch-ui`'s
    /// Enroll tab needed to send exactly what its drag-and-drop UI already
    /// knows.
    #[serde(skip_serializing_if = "Option::is_none")]
    probe_serial: Option<&'a str>,
    /// What this physical board is called (`embarch-ui` decision 44).
    /// Recorded beside the role and interpreted by nobody on the way
    /// through: a role says which slot on the bench, a name says which
    /// board is in it. Omitted when empty, so a caller with no name to give
    /// sends the same body it always did.
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
}

// `Serialize` added 2026-08-24 alongside `embarch-ui` decision 5's amendment
// — the Enroll tab hands this straight back to the browser as JSON after a
// successful enroll.
#[derive(Debug, Serialize, Deserialize)]
pub struct EnrollProbeResponse {
    pub probe_serial: String,
    pub role: String,
    /// The name Core recorded for this board. `#[serde(default)]` because a
    /// Core older than `embarch-ui` decision 44 does not send the field —
    /// which reads as an empty name, never as a missing response.
    #[serde(default)]
    pub name: String,
    pub chip: String,
    /// The **probe/JTAG-read** hardware ID — the one Core read off the chip
    /// through the debug probe while enrolling, not anything the bench
    /// reported about itself. Unprefixed is the suite's default spelling for
    /// this concept (`embarch-core` decision 56, `tasks/api/044`); the only
    /// prefixed one is `probe_hardware_id` on `GET /dev-bench/hello`, where
    /// it sits beside `self_reported_hardware_id` and has to say which it is.
    pub hardware_id: String,
    pub confirmed_at_utc_ms: u64,
    /// The row this enrol replaced, when it was a different board's
    /// (`embarch-core` decision 87). Absent when nothing was replaced, and
    /// kept absent on re-serialisation, so a caller that never reads it
    /// sees the body it always saw (`embarch-api` decision 87).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub displaced: Option<EnrolledBoard>,
    /// The role this probe held before the enrol moved it (re-enrolling the
    /// dev-bench probe as `dut` vacates `dev-bench`). Absent when none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vacated: Option<EnrolledBoard>,
    /// `vacated`'s row was kept (board type left in place) rather than
    /// removed. Absent when `vacated` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vacated_kept: Option<bool>,
}

impl EnrollProbeResponse {
    /// One sentence per role this enrol moved, empty when none. Shared by
    /// the CLI and the MCP tool so both say the same thing.
    pub fn moved_roles_note(&self) -> String {
        let mut parts = Vec::new();
        if let Some(v) = &self.vacated {
            parts.push(format!(
                "role '{}' was vacated by this probe ({})",
                v.role,
                if self.vacated_kept == Some(true) { "its board type is kept" } else { "its row is removed" }
            ));
        }
        if let Some(d) = &self.displaced {
            parts.push(format!(
                "the board previously in role '{}' ({}) was displaced",
                d.role,
                d.probe_serial.as_deref().unwrap_or("no probe")
            ));
        }
        parts.join("; ")
    }
}

/// `embarch-core` decision 28's `POST /validate` — an
/// explicit, non-destructive re-check of an already-enrolled board's live
/// identity, the same check `flash`/`reset`/`run_study` already run
/// mid-attach, callable on its own without touching hardware otherwise.
#[derive(Debug, Serialize)]
struct ValidateRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    probe_serial: Option<&'a str>,
}

/// Which enrolled board a validate or a live read reaches (`embarch-api`
/// decision 95, `embarch-core` decision 103): the board holding a role, or any
/// enrolled board by its probe serial, a role-less bench board included
/// (`embarch-topology` decision 41). Sent as exactly one of `role` and
/// `probe_serial`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Board<'a> {
    Role(&'a str),
    Probe(&'a str),
}

impl<'a> Board<'a> {
    fn role(self) -> Option<&'a str> {
        match self {
            Board::Role(role) => Some(role),
            Board::Probe(_) => None,
        }
    }

    fn probe_serial(self) -> Option<&'a str> {
        match self {
            Board::Probe(probe) => Some(probe),
            Board::Role(_) => None,
        }
    }

    /// A Core older than decision 103 ignores `probe_serial` and reads the
    /// DUT, its default role. The answer names the probe it read through, so
    /// a by-probe read that came back from another probe is refused here
    /// rather than handed on as the bench board's.
    fn check_answered(self, answered_probe: &str) -> Result<()> {
        if let Board::Probe(asked) = self {
            if answered_probe != asked {
                anyhow::bail!(
                    "asked Core to read through probe '{asked}' and it answered from probe \
                     '{answered_probe}': this Core predates reading a board by probe serial \
                     (embarch-core decision 103) and fell back to the DUT; upgrade Core"
                );
            }
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
pub struct ValidateResponse {
    pub role: String,
    pub probe_serial: String,
    pub chip: String,
    /// The **probe/JTAG-read** hardware ID, same concept and same spelling as
    /// `EnrollProbeResponse::hardware_id` — see `embarch-core` decision 56 for
    /// why this stays unprefixed while `GET /dev-bench/hello` prefixes its own.
    pub hardware_id: String,
    pub confirmed_at_utc_ms: u64,
    /// The instant *this* live check's hardware-ID compare passed — distinct
    /// from `confirmed_at_utc_ms` above, which names *enrolment* time and
    /// does not move on a re-check (`embarch-topology` decision 26,
    /// `embarch-core` decision 50). Flat, top-level, same as every other
    /// field here — `POST /validate`'s response shape is not
    /// `embarch_topology::hardware::Validation`'s nested `{ board, .. }`.
    ///
    /// `Option` so a Core older than `tasks/core/026` (predating this field)
    /// still parses, rather than every `validate` call failing at
    /// deserialization (`embarch-api` decision 58 — the crate's rule, not
    /// this field's exception; see `link_port_interface` and
    /// `host_type_schema_version` for the same shape). `None` must never
    /// be presented as "validated at 1970" — a fabricated timestamp is worse
    /// than the parse error it replaces.
    #[serde(default)]
    pub validated_at_utc_ms: Option<u64>,
}

/// `POST /validate`'s `409 Conflict`/`503 Service Unavailable` body — the
/// enrolled board's live identity no longer matches what's recorded
/// (`"mismatch"`, `409`), or the enrolled probe could not be opened at all
/// (`"not_attached"`, `503`) — `embarch-core` decision 59 split what used to
/// be one shape rendered under one `topology mismatch` lead regardless of
/// which condition actually held.
#[derive(Debug, Deserialize)]
struct TopologyMismatchBody {
    role: String,
    probe_serial: String,
    chip: String,
    recorded_hardware_id: String,
    live_hardware_id: Option<String>,
    reason: String,
    /// `"not_attached"` or `"mismatch"` (`embarch-core` decision 59), or
    /// absent entirely against a Core older than that decision. Left as
    /// `Option` rather than defaulted to `"mismatch"` here: whether the
    /// field is present is a fact about *which Core answered*, and the
    /// conversion to [`TopologyMismatchError`] is the one place that reads
    /// it — never inferred from `live_hardware_id.is_none()`, since that
    /// inference is exactly what decision 59 moved server-side into a real
    /// field (`embarch-api` decision 73).
    #[serde(default)]
    kind: Option<String>,
    /// `None` on the `"not_attached"` arm (`embarch-core` decision 59): the
    /// fix for a detached probe is a USB cable, not the Topology tab, and
    /// serving the same URL both times invited the same lead-conflation this
    /// shape exists to end.
    #[serde(default)]
    fix_it_url: Option<String>,
}

/// Distinct error for `POST /validate`'s `409`/`503` — kept as its own
/// downcastable type (`StudyConflictError`'s own precedent above) so a
/// caller that wants to branch on "this specifically is a stale identity or
/// an absent probe, not some other failure" can
/// `e.downcast_ref::<TopologyMismatchError>()` for it, then branch further on
/// [`kind`](Self::kind) — never on `reason`'s wording (`embarch-core`
/// decision 59). `fix_it_url` is relayed onward when present, never
/// auto-opened here — `embarch-topology` decision 12's "opening the UI is the
/// caller's job," and this crate's own posture is to relay it as text, same
/// as `embarch-topology validate`'s own CLI never opening a browser.
#[derive(Debug)]
pub struct TopologyMismatchError {
    pub role: String,
    pub probe_serial: String,
    pub chip: String,
    pub recorded_hardware_id: String,
    pub live_hardware_id: Option<String>,
    pub reason: String,
    /// `"not_attached"`, `"mismatch"`, or `"unknown"` — the field a caller
    /// branches on (`embarch-core` decision 59; `"unknown"`, `embarch-api`
    /// decision 73). Use [`Self::is_not_attached`]/[`Self::is_unknown`]
    /// rather than comparing this string directly, so a caller need not
    /// know the literal spelling.
    pub kind: String,
    /// `None` on the `"not_attached"` arm — no fix-it URL applies to an
    /// unplugged probe — and on the `"unknown"` arm: offering a fix-it link
    /// on a response this client could not classify invites the one
    /// destructive action the enrollment safety property exists to gate
    /// (`embarch-api` decision 73).
    pub fix_it_url: Option<String>,
}

impl TopologyMismatchError {
    /// Whether this is the "probe couldn't be opened at all" condition
    /// (unplugged, ordinarily) rather than a genuine identity mismatch —
    /// the one distinction `embarch-core` decision 59 exists to carry as a
    /// field instead of leaving a caller to parse `reason`.
    pub fn is_not_attached(&self) -> bool {
        self.kind == "not_attached"
    }

    /// Whether the Core that answered predates `kind` entirely (a fact
    /// about *which Core answered*, read from the wire body's own absence
    /// of the field — never inferred from `live_hardware_id.is_none()`,
    /// which is the condition-guessing `embarch-core` decision 59 already
    /// forbids client-side). Distinct from [`Self::is_not_attached`]: this says
    /// "unclassifiable", never "safe to carry on" (`embarch-api` decision
    /// 73).
    pub fn is_unknown(&self) -> bool {
        self.kind == "unknown"
    }
}

impl From<TopologyMismatchBody> for TopologyMismatchError {
    /// A `kind` absent from the wire body becomes `"unknown"`, not the
    /// `"mismatch"` this crate defaulted to before `embarch-api` decision
    /// 73 — and `fix_it_url` is dropped on that arm regardless of what the
    /// body carried, for the same reason `embarch-core` decision 59 drops
    /// it on `"not_attached"`.
    fn from(m: TopologyMismatchBody) -> Self {
        let (kind, fix_it_url) = match m.kind {
            Some(k) => (k, m.fix_it_url),
            None => ("unknown".to_string(), None),
        };
        TopologyMismatchError {
            role: m.role,
            probe_serial: m.probe_serial,
            chip: m.chip,
            recorded_hardware_id: m.recorded_hardware_id,
            live_hardware_id: m.live_hardware_id,
            reason: m.reason,
            kind,
            fix_it_url,
        }
    }
}

impl std::fmt::Display for TopologyMismatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_not_attached() {
            write!(f, "probe not attached: {}", self.reason)
        } else if self.is_unknown() {
            write!(
                f,
                "topology status unknown (this Core predates kind classification): {}",
                self.reason
            )
        } else if let Some(url) = &self.fix_it_url {
            write!(f, "topology mismatch: {} — fix it at {url}", self.reason)
        } else {
            write!(f, "topology mismatch: {}", self.reason)
        }
    }
}

impl std::error::Error for TopologyMismatchError {}

// ---------------------------------------------------------------------------
// The topology wire types Core serves, named rather than mirrored.
//
// Until 2026-09-12 the six types below were hand-written copies of
// `embarch_topology::hardware`'s, because that module sat behind the
// `hardware` feature and this crate must never link `probe-rs`/`serialport`
// (decisions 37, 38). `embarch-topology` decision 31 split a `wire` feature
// out of `hardware` — the plain data types, pure serde, no C toolchain — so
// the originals are reachable here now and the copies are gone (`suite/035`).
//
// **What used to guard the copies, and what guards this instead.** A block of
// mirror-pinning tests asserted field-for-field that each copy still matched
// its original's serde shape, because nothing else could: two structs in two
// crates that never meet are not comparable by any compiler. That comparison
// is gone now that there is one type Core and this crate both name — but the
// tests themselves are kept, re-scoped from "our copy matches theirs" to "the
// wire has not moved under a deployed Core" (`embarch-api` decision 72).
//
// The old names are kept as aliases. They are what `embarch-api` and
// `embarch-ui` spell at their call sites, and this crate is shipped, so
// renaming every one of them is churn that buys nothing; a `*Response` suffix
// is also still an honest name for "the shape `GET /alerts` returns".
pub use embarch_topology::hardware::{
    Ack, Alert, BootloadPorts, Calibration, DetectedPort, EnrolledBoard, Instrument, InstrumentProtocol,
    MeasuringRange, Metrology, MetrologyBasis, Route, SignalDirection, SignalLink, UsbPortId,
};
/// The `timeout_ms` Core uses for an instrument command when none is sent (`embarch-topology` decision 49).
pub use embarch_topology::hardware::instrument::DEFAULT_TIMEOUT_MS as INSTRUMENT_DEFAULT_TIMEOUT_MS;

/// One entry from `GET /alerts`. Alias of
/// [`embarch_topology::hardware::Alert`] — the type Core raises and serves,
/// not a copy of it.
pub type AlertResponse = Alert;

/// One entry from `embarch-core`'s `GET /probes/enrolled`, a thin read over the
/// enrollment storage `embarch-topology` decision 14 moved into that crate
/// (`link_port_serial` added `embarch-topology` decision 17) — every currently
/// enrolled board. Added 2026-08-24 for `embarch-ui`'s Dashboard/Topology
/// tabs (`embarch-ui` decision 5's amendment): reading this
/// over HTTP, rather than `embarch_topology::hardware::list_enrolled()`
/// in-process, is what keeps it correct when Core runs on a different
/// machine than whichever process is asking — the same "never link
/// probe-rs/serialport directly" rule §11 already states for this crate.
///
/// Alias of [`embarch_topology::hardware::EnrolledBoard`]. **This one is the
/// case for the whole change**: the mirror it replaces dropped
/// `link_port_interface` for a release and nothing failed — a field the
/// nRF54L15DK's two-VCOM story had made real (`embarch-topology` decision 20)
/// was simply absent from the copy, and `tasks/api/032` exists because of it.
/// A type that is the original cannot drift from itself.
pub type EnrolledBoardResponse = EnrolledBoard;

/// Where a signal currently goes — alias of
/// [`embarch_topology::hardware::Route`], kept under this crate's older name.
///
/// The `tag = "kind"` representation is part of the wire contract rather than
/// a styling choice: it is what Core's `Json<SignalLink>` extractor matches
/// on. That is now a property of the one type both sides name, instead of a
/// convention two copies had to agree on.
pub type SignalRoute = Route;

/// One serial port from `GET /serial-ports` — alias of
/// [`embarch_topology::hardware::DetectedPort`].
///
/// This is **Core's** enumeration, and that distinction is the point: a
/// serial port on the machine running the asking process is not a serial port
/// on the machine running Core (`embarch-ui` decision 5).
///
/// Naming the original gained a field the mirror never had: `guessed_among`,
/// which says a port was picked among equally-plausible candidates rather
/// than determined. A caller that used to read a confident-looking answer can
/// now see it was a guess.
pub type SerialPortResponse = DetectedPort;

/// `GET /studies`' body — every study still on embarch-core's disk, newest
/// first.
///
/// The one route that makes a past study reachable **without having kept its
/// id**. Before it, results sat in `study_results/<id>/` addressable only by
/// a caller that had written the id down.
#[derive(Debug, Clone, Deserialize)]
pub struct StudyListing {
    pub studies: Vec<StudySummary>,
    /// The retention count in force on Core (`EMBARCH_STUDY_RESULTS_KEEP`),
    /// so a caller showing this list can say what it is a list *of* rather
    /// than implying it is every study ever run. `0` means retention is off
    /// and this is everything on disk.
    #[serde(default)]
    pub keep: usize,
}

/// One study, as `GET /studies` summarises it.
#[derive(Debug, Clone, Deserialize)]
pub struct StudySummary {
    pub study_id: String,
    #[serde(default)]
    pub study_name: Option<String>,
    /// `"pending"`/`"running"` from Core's live job registry;
    /// `"completed"`/`"failed"` as Core reports them elsewhere; and
    /// **`"interrupted"`** — an `events.json.partial` with no job behind it,
    /// i.e. Core restarted or died mid-study (`embarch-core` decision 69).
    ///
    /// **`"interrupted"` is neither of its neighbours and must not be
    /// rendered as one.** The study did not complete, and nothing said it
    /// failed: a failed run and a Core killed mid-run leave byte-identical
    /// evidence on disk, so this is the fact the filesystem carries rather
    /// than a guess between the two.
    pub status: String,
    #[serde(default)]
    pub started_utc_ms: Option<u64>,
    #[serde(default)]
    pub ended_utc_ms: Option<u64>,
    /// How the steps came out, counted. **`None` means Core could not read
    /// the record**, not that the study ran no steps — the two are opposite
    /// facts, and `note` says which. `GET /study/{id}/steps` serves the steps
    /// themselves.
    #[serde(default)]
    pub steps: Option<StudyStepTally>,
    /// The taps this study declared. `None` for the same reason `steps` is —
    /// no readable `streams/index.json`, which is not the same as no taps.
    #[serde(default)]
    pub taps: Option<Vec<StudyTapSummary>>,
    /// Why something above is missing, in Core's own prose. Set only when
    /// there is something to say.
    #[serde(default)]
    pub note: Option<String>,
}

/// How a study's steps came out. `unknown` counts steps whose outcome this
/// build of Core did not recognise as one of the three — news, not a
/// rounding bin.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct StudyStepTally {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub timed_out: usize,
    pub unknown: usize,
}

/// One declared tap as the listing summarises it — the same facts
/// [`StudyStreamEntry`] carries, minus the file bookkeeping, so a row can say
/// "this study has a trace and two consoles" without a request per study.
#[derive(Debug, Clone, Deserialize)]
pub struct StudyTapSummary {
    pub name: String,
    pub encoding: StreamEncoding,
    pub rendered: bool,
    /// `None` is "the question does not apply to this tap", never "no" — the
    /// same three-valued shape [`StudyStreamEntry`] uses.
    #[serde(default)]
    pub named: Option<bool>,
    #[serde(default)]
    pub timed: Option<bool>,
    #[serde(default)]
    pub self_excluded: Option<bool>,
    #[serde(default)]
    pub source_deferred: Option<bool>,
}

/// `GET /study/{study_id}/steps`' body — every step the study recorded, with
/// the two edges of the window embarch-core waited for each across.
///
/// The stamps are **Core's own arrival times**, not the DUT's or dev-bench's:
/// `StepResult` carries no timestamp, deliberately. Read off `events.json` on
/// disk rather than out of Core's job registry, because a study outlives the
/// Core process that ran it and a post-hoc reader is exactly the caller here.
#[derive(Debug, Clone, Deserialize)]
pub struct StudySteps {
    #[serde(default)]
    pub study_name: Option<String>,
    /// Whether every step carries both of its stamps. False for a study run
    /// before 2026-08-27, when Core recorded neither — the one thing a caller
    /// has to branch on.
    pub timed: bool,
    pub steps: Vec<StudyStepEntry>,
}

/// One step, reduced to what a reader placing it on a timeline needs.
#[derive(Debug, Clone, Deserialize)]
pub struct StudyStepEntry {
    pub index: usize,
    pub step_name: String,
    /// `"Pass"`, `"Fail"` or `"TimedOut"`. Core splits `Outcome`'s
    /// externally-tagged JSON so a caller does not re-implement its wire
    /// shape to find out which of the three it was.
    pub outcome: String,
    /// dev-bench's own words, on a `Fail` and never otherwise.
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub delay_before_ms: Option<u32>,
    #[serde(default)]
    pub started_utc_ms: Option<u64>,
    #[serde(default)]
    pub ended_utc_ms: Option<u64>,
}

/// `POST /study/{id}/report-data`'s body (`embarch-core/interfaces/publish.md`).
#[derive(Debug, Clone, Deserialize)]
pub struct ReportDataResponse {
    pub revision: u64,
    pub report_data_sha256: String,
    pub keyid: String,
    /// The data as JSON; the file's own bytes are `publish_file(.., "report-data.json")`.
    pub report_data: serde_json::Value,
}

/// One of embarch-api's own files, as `POST /study/{id}/publish` lists it.
#[derive(Debug, Clone, Serialize)]
pub struct PublishFile {
    pub name: String,
    pub sha256: String,
}

/// `POST /study/{id}/publish`'s body.
#[derive(Debug, Clone, Deserialize)]
pub struct PublishResponse {
    pub revision: u64,
    pub entry: serde_json::Value,
    pub keyid: String,
}

/// `GET /study/{study_id}/streams`' body — what a study's taps captured, and
/// **why a trace has no names when it has none**
/// (`embarch-core` decision 30(c)'s 2026-08-26 amendment).
#[derive(Debug, Clone, Deserialize)]
pub struct StudyStreamIndex {
    pub streams: Vec<StudyStreamEntry>,
}

/// One declared tap, as the study's own stream index reports it.
#[derive(Debug, Clone, Deserialize)]
pub struct StudyStreamEntry {
    pub id: u8,
    pub name: String,
    pub encoding: StreamEncoding,
    /// Whether a decoded rendering exists — i.e. whether
    /// [`CoreClient::get_study_stream`] with `raw = false` hands back a
    /// decoded rendering or the raw bytes.
    pub rendered: bool,
    /// Why this tap's rendering is missing, incomplete, **unnamed** or
    /// **untimed**.
    ///
    /// The one field this whole endpoint exists for. `None` is "nothing to
    /// report"; `Some` on an `OutpostTrace` tap means the trace decoded into
    /// structure but is missing its names, its times, or both — and a caller
    /// must not present it as a complete one (`embarch-ui` decision 10,
    /// trace half). **Prose, for a person:** branch on the two booleans
    /// below, never on this text.
    #[serde(default)]
    pub note: Option<String>,
    /// Whether an applicable manifest named this trace's threads, ISRs and
    /// markers (`embarch-outpost` decision 9). `None` from a Core
    /// that predates the field, or on a tap where the question is meaningless.
    #[serde(default)]
    pub named: Option<bool>,
    /// Whether this trace's frames carry Core's own receipt time — the clock
    /// that **places** a trace against the study's other streams, alongside
    /// the DUT's own per-record `cycles` that measures it
    /// (`embarch-outpost` decisions 4, 17). `Some(false)` is a
    /// trace with no placement: real, and still fully measurable on the DUT's
    /// clock.
    #[serde(default)]
    pub timed: Option<bool>,
    /// Whether the firmware kept **itself** out of this trace — no record of
    /// the outpost's own drain thread or its own UART's interrupt
    /// (`embarch-outpost` decision 19,
    /// `CONFIG_EMBARCH_OUTPOST_TRACE_SELF=n`, the default).
    ///
    /// A third independent fact beside `named`/`timed`, and the only one the
    /// *firmware* decides. `Some(true)` means intervals covered by no lane are
    /// the instrument's own rather than unexplained, and a caller must say so
    /// rather than presenting the timeline as an account of everything the CPU
    /// did. `None` from a Core that predates the field.
    #[serde(default)]
    pub self_excluded: Option<bool>,
    /// Whether this tap was declared against a source `embarch-dev-bench` has
    /// no front end for (`embarch-dev-bench` decision 24) — power sampling,
    /// today. `Some(true)` means the tap's `bytes_written: 0` is an **accepted
    /// but unsupported** declaration, not a mis-named signal or an authoring
    /// mistake; `Some(false)` is a tap against a source the bench does serve.
    /// `None` from a Core that predates the field — read it the same as
    /// `Some(false)`, since a Core that cannot say this yet cannot have
    /// deferred anything either.
    #[serde(default)]
    pub source_deferred: Option<bool>,
}

impl StudyStreamEntry {
    /// Whether an applicable manifest named this trace.
    ///
    /// Falls back to the old conjunction for a Core that predates
    /// [`named`](Self::named) — which was correct while `note` could only ever
    /// mean "unnamed". It stopped being correct when a trace gained a second
    /// way to be incomplete: an untimed trace carries a note and is *named*,
    /// and the fallback calls it unnamed. Hence the field.
    pub fn is_named(&self) -> bool {
        self.named.unwrap_or(self.rendered && self.note.is_none())
    }

    /// Whether this trace's frames carry receipt times. `None` — a Core that
    /// predates the field — reads as **not timed**: a caller that assumed
    /// otherwise would draw a millisecond axis over frame indices.
    pub fn is_timed(&self) -> bool {
        self.timed.unwrap_or(false)
    }
}

/// `GET /study/{id}/stream/{name}/load`'s success body and its parts
/// (`embarch-core` decision 62): Core's own definitions from
/// `embarch-core-wire` (`embarch-core` decision 164), not a mirror. See
/// [`CoreClient::get_study_load`].
pub use embarch_core_wire::{LoadAnswer, LoadSubject, LoadSummary};

/// `GET /dev-bench/port`'s success body (`embarch-core` spec.md) —
/// which serial port `embarch-dev-bench` is on right now. Every field but
/// `port_name`/`detected_by` is nullable, matching Core's own endpoint doc:
/// an explicitly-configured port need not be USB-enumerable.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevBenchPortResponse {
    pub port_name: String,
    pub detected_by: String,
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    pub serial_number: Option<String>,
    pub product: Option<String>,
    pub interface: Option<u8>,
    /// How many equally-plausible ports this one was **guessed** among, when
    /// nothing declared could narrow them; absent when the port was
    /// determined rather than picked. Core has served it since
    /// `embarch-topology` decision 20 (`DetectedPort::guessed_among`) and
    /// this mirror dropped it until `embarch-ui` decision 44 needed it for
    /// the Validate-topology pass — a guessed port is the exact state the
    /// lowest-interface fallback gets wrong on a two-VCOM probe, and a
    /// caller that cannot see this field reports it as a clean answer.
    ///
    /// `#[serde(default)]` for the crate's usual reason: a Core that does
    /// not send it reads as "not reported", never as "determined".
    #[serde(default)]
    pub guessed_among: Option<usize>,
}

/// `GET /logs/recent`'s body (`embarch-core` spec.md) — plain lines
/// exactly as `tracing_subscriber`'s own formatter wrote them, no
/// server-side structuring/filtering (`embarch-core` decision 16's
/// choice of a plain-text body over reformatting into JSON for one client).
#[derive(Debug, Deserialize)]
struct LogsRecentResponse {
    lines: Vec<String>,
}

/// `GET /serial-log`'s body. `truncated` is Core's byte-cap flag
/// (`EMBARCH_SERIAL_LOG_MAX_BYTES`): `Some(true)` means `lines` is a prefix of
/// what the port said. `None` is "this Core did not say" (an older Core), never
/// "no" — decision 58's three-valued shape.
#[derive(Debug, Deserialize)]
pub struct SerialLogResponse {
    pub port: String,
    pub lines: Vec<String>,
    #[serde(default)]
    pub truncated: Option<bool>,
}

impl SerialLogResponse {
    /// The one line a surface shows next to the capture, or `None` when Core
    /// said the capture is complete.
    pub fn truncation_note(&self) -> Option<&'static str> {
        match self.truncated {
            Some(true) => Some("[TRUNCATED — Core's byte cap cut this capture short; the lines are a prefix]"),
            Some(false) => None,
            None => Some("[truncation unknown — this Core did not report whether the capture was cut short]"),
        }
    }

    /// The JSON both the CLI and the MCP tool emit: `truncated` is `true`,
    /// `false` or `null` (not reported), with a `truncation_note` when it is
    /// not a plain `false`.
    pub fn to_json(&self) -> serde_json::Value {
        let mut v = serde_json::json!({ "port": self.port, "lines": self.lines, "truncated": self.truncated });
        if let Some(n) = self.truncation_note() {
            v["truncation_note"] = n.into();
        }
        v
    }
}

/// `POST /signals/{name}/capture`'s body (`embarch-core` decision 92).
#[derive(Debug, Serialize)]
struct SignalCaptureRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    max_s: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    until_lease_end: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct CaptureLineQuery {
    #[serde(default)]
    pub clean: bool,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub include: Option<String>,
    #[serde(default)]
    pub exclude: Option<String>,
}

impl CaptureLineQuery {
    fn query(&self) -> Vec<(&'static str, String)> {
        let mut q = vec![("format", "lines".to_string())];
        if self.clean {
            q.push(("clean", "true".to_string()));
        }
        for (key, value) in [("prompt", &self.prompt), ("include", &self.include), ("exclude", &self.exclude)] {
            if let Some(v) = value {
                q.push((key, v.clone()));
            }
        }
        q
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CaptureEntry {
    pub t: String,
    pub offset: u64,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct CaptureRawChunk {
    pub id: String,
    pub state: String,
    pub offset: u64,
    pub next_offset: u64,
    pub total_bytes: u64,
    pub bytes: Vec<u8>,
}

/// One `gaps` entry of a capture: the port went away (a USB device
/// re-enumerating) and came back. `offset` is where in the byte stream the
/// `[embarch: port lost]` marker sits.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct CaptureGap {
    #[serde(default)]
    pub offset: u64,
    #[serde(default)]
    pub lost_at_ms: u64,
    /// `None` while the port is still away.
    #[serde(default)]
    pub reopened_at_ms: Option<u64>,
}

/// The reply of all three `/signals/{name}/capture` routes (`embarch-core`
/// decision 92). Fields beyond `state` default so an older or newer Core
/// still parses.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SignalCaptureResponse {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub signal: String,
    #[serde(default)]
    pub port: String,
    #[serde(default)]
    pub baud: u32,
    /// `running`, `reopening`, `stopped`, `expired` or `byte_cap`.
    pub state: String,
    #[serde(default)]
    pub running: bool,
    /// Byte offset `text` starts at (the `after` that was asked for).
    #[serde(default)]
    pub offset: u64,
    /// Pass this back as `after` to read only what is new.
    #[serde(default)]
    pub next_offset: u64,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub gaps: Vec<CaptureGap>,
    /// The capture's start, UTC ms since the Unix epoch (`embarch-core`
    /// decision 94). `None`: this Core did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_utc_ms: Option<u64>,
    /// One entry per line whose first byte lies in `[offset, next_offset)`.
    /// `None`: this Core sent no per-line times, which is not "no lines".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<CaptureLine>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_lease_end: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entries: Option<Vec<CaptureEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_error: Option<String>,
}

/// A captured line's first-byte receive time (`embarch-core` decision 94).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CaptureLine {
    /// Absolute byte offset of the line's first byte in the capture.
    pub offset: u64,
    /// Ms after `started_utc_ms`, ascending across `lines`.
    pub rx_ms: u64,
}

#[derive(Debug, Serialize)]
struct SignalExchangeRequest<'a> {
    write: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    until: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    port_wait_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    match_after_echo: Option<bool>,
}

/// `POST /signals/{name}/exchange`'s reply (`embarch-core` decision 79).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SignalExchangeResponse {
    pub signal: String,
    pub port: String,
    pub baud: u32,
    /// Everything read after the write, escape codes included.
    pub text: String,
    pub until_seen: bool,
    pub truncated: bool,
    pub elapsed_ms: u64,
    /// When the exchange began, UTC ms since the Unix epoch, on the clock a
    /// capture shares (`embarch-core` decision 94). `None`: this Core did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_utc_ms: Option<u64>,
    /// Bytes that came back (`embarch-core` decision 85). `None`: this Core did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_read: Option<usize>,
    /// The written line appeared in the reply: a live shell. `None`: this Core did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub echo_seen: Option<bool>,
    /// The write and its flush succeeded. `None`: this Core did not say, which is not `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written: Option<bool>,
    /// A read error after the write: `text` holds what arrived, and the command ran.
    /// `None`: this Core did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_lost: Option<bool>,
    /// Only when no byte came back: which port Core opened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_identity: Option<ExchangePortIdentity>,
    /// Only when no byte came back: what the DUT core's `DHCSR` said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_state: Option<ExchangeCoreState>,
}

/// `port_identity` of an exchange reply.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ExchangePortIdentity {
    #[serde(default)]
    pub vendor_id: Option<u16>,
    #[serde(default)]
    pub product_id: Option<u16>,
    #[serde(default)]
    pub product: Option<String>,
    #[serde(default)]
    pub serial_number: Option<String>,
}

/// `core_state` of an exchange reply; `unavailable` carries the reason instead of a register.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ExchangeCoreState {
    #[serde(default)]
    pub dhcsr: Option<u32>,
    #[serde(default)]
    pub s_halt: Option<bool>,
    #[serde(default)]
    pub s_sleep: Option<bool>,
    #[serde(default)]
    pub s_lockup: Option<bool>,
    #[serde(default)]
    pub s_reset_st: Option<bool>,
    #[serde(default)]
    pub s_retire_st: Option<bool>,
    #[serde(default)]
    pub unavailable: Option<String>,
}

impl SignalExchangeResponse {
    /// One line per wire fact worth saying beyond `text`, or empty for an ordinary
    /// reply. Never advises a resend: a reply that says `written` ran the command.
    pub fn wire_notes(&self, line: &str) -> Vec<String> {
        let mut notes = Vec::new();
        let echo = if self.echo_seen == Some(true) || self.text.contains(line.trim_end_matches('\n')) { "seen" } else { "not seen" };
        if self.port_lost == Some(true) {
            notes.push(format!(
                "port lost after the write: the command ran (do not resend it); {} bytes arrived before the port went, echo {echo}",
                self.text.len()
            ));
        }
        if self.text.is_empty() {
            let mut s = format!("no byte came back: echo {echo}");
            match self.written {
                Some(true) => s.push_str(", the line was written"),
                Some(false) => s.push_str(", the line was not written"),
                None => s.push_str(", this Core did not say whether the line was written"),
            }
            notes.push(s);
        }
        if let Some(p) = &self.port_identity {
            let hex = |v: Option<u16>| v.map_or("?".to_string(), |v| format!("{v:04x}"));
            notes.push(format!(
                "port opened: {}:{} product {} serial {}",
                hex(p.vendor_id),
                hex(p.product_id),
                p.product.as_deref().unwrap_or("?"),
                p.serial_number.as_deref().unwrap_or("?")
            ));
        }
        if let Some(c) = &self.core_state {
            if let Some(why) = &c.unavailable {
                notes.push(format!("core state unavailable: {why}"));
            } else {
                let flag = |n: &str, v: Option<bool>| v.map(|v| format!("{n}={}", u8::from(v)));
                let flags: Vec<String> = [
                    flag("S_HALT", c.s_halt),
                    flag("S_SLEEP", c.s_sleep),
                    flag("S_LOCKUP", c.s_lockup),
                    flag("S_RESET_ST", c.s_reset_st),
                    flag("S_RETIRE_ST", c.s_retire_st),
                ]
                .into_iter()
                .flatten()
                .collect();
                let dhcsr = c.dhcsr.map_or(String::new(), |d| format!("DHCSR {d:#010x} "));
                notes.push(format!("core state: {dhcsr}{}", flags.join(" ")));
            }
        }
        notes
    }
}

#[derive(Debug, Serialize)]
struct MemReadRange {
    address: u64,
    words: u32,
}

#[derive(Debug, Serialize)]
struct MemReadRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    probe_serial: Option<&'a str>,
    ranges: Vec<MemReadRange>,
}

/// `GET /call-log`'s answer: a range of Core's call-log entries and the chain's state.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CallLogResponse {
    pub verified: bool,
    #[serde(default)]
    pub error: Option<String>,
    pub length: usize,
    #[serde(default)]
    pub head: Option<String>,
    pub from: usize,
    pub to: usize,
    #[serde(default)]
    pub truncated: bool,
    pub entries: Vec<serde_json::Value>,
    #[serde(default)]
    pub pending_fold: Option<serde_json::Value>,
    /// The log file's size and its quota; `None` from a Core older than decision 161.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_bytes: Option<u64>,
}

/// One range of a `POST /live/mem-read` reply.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MemReadRangeResponse {
    pub address: u64,
    pub words: Vec<u32>,
}

/// `POST /live/mem-read`'s reply (`embarch-core` decision 81).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MemReadResponse {
    pub role: String,
    pub chip: String,
    pub probe_serial: String,
    pub ranges: Vec<MemReadRangeResponse>,
    /// How long this read's own halt lasted; 0 when it was already halted.
    pub halted_us: u64,
    /// The core's state when the request arrived. `None` from a Core older
    /// than decision 97.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub found: Option<RunState>,
    /// The core's state when the request returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<RunState>,
    /// Every halt the request made, the identity gate's included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub halt_count: Option<u32>,
}

/// Whether a core was executing or stopped by a debugger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunState {
    Running,
    Halted,
}

#[derive(Debug, Serialize)]
struct CoreStateRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    probe_serial: Option<&'a str>,
    halt: bool,
    samples: u32,
}

/// `DHCSR` as Core decoded it.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Dhcsr {
    pub raw: u32,
    pub s_halt: bool,
    pub s_sleep: bool,
    pub s_lockup: bool,
    pub s_retire_st: bool,
    pub s_reset_st: bool,
    /// `lockup`, `halted`, `sleeping` or `running`.
    pub state: String,
}

/// `halt=true`'s register file.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CoreRegisters {
    pub r: Vec<u32>,
    pub sp: u32,
    pub lr: u32,
    pub pc: u32,
    pub xpsr: u32,
    pub control: u32,
    pub primask: u32,
}

/// `SCB_ICSR`, decoded.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Icsr {
    pub raw: u32,
    pub vectactive: u32,
    pub vectpending: u32,
    pub isrpending: bool,
    pub pendstset: bool,
    pub nmipendset: bool,
}

/// `POST /live/core-state`'s reply (`embarch-core` decision 97).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CoreStateResponse {
    pub role: String,
    pub chip: String,
    pub probe_serial: String,
    pub found: RunState,
    pub left: RunState,
    pub halt_count: u32,
    pub halted_us: u64,
    pub dhcsr: Dhcsr,
    /// Default mode only.
    #[serde(default)]
    pub dhcsr_after: Option<Dhcsr>,
    /// `null` is a sample the core withheld.
    #[serde(default)]
    pub pc_samples: Vec<Option<u32>>,
    #[serde(default)]
    pub pc_note: Option<String>,
    /// `halt=true` only.
    #[serde(default)]
    pub registers: Option<CoreRegisters>,
    /// `halt=true` only.
    #[serde(default)]
    pub scb_icsr: Option<Icsr>,
}

#[derive(Debug, Serialize)]
struct ResolveChipRequest<'a> {
    soc: &'a str,
}

#[derive(Debug, Deserialize)]
struct ResolveChipResponse {
    chip: String,
}

/// `POST /study`'s success (200) body — this repo's `spec.md`: `{ "study_id": "<uuid-string>", "status": "accepted" }`. Only
/// `study_id` is modeled — `run_study`/`run-study` return `{ study_id }`
/// verbatim (per spec) and have no use for `status`, which is always
/// `"accepted"` on a 200 anyway; serde ignores the extra field on
/// deserialize.
#[derive(Debug, Deserialize)]
pub struct PostStudyResponse {
    pub study_id: String,
}

/// The two out-of-band run parameters `POST /study` accepts as **query
/// parameters** (`embarch-core` decision 31's amendment, `embarch-study-designer` decision 40).
///
/// Neither can ride inside the `Study` body: `embarch-study-designer`
/// decision 40 settles that reflash is "a run parameter, not a study
/// field", so a saved study would otherwise carry a reflash instruction into
/// every later re-read of its own results. Keeping them out of the body also
/// leaves `Study`'s bytes — and therefore `steps_crc`/`streams_crc` — exactly
/// as they were.
///
/// [`Default`] is "nothing was flashed, nothing is waived", which is the
/// shape every caller that does not orchestrate a flash wants and the
/// behavior every caller had before this existed.
#[derive(Debug, Default, Clone)]
pub struct StudyRunOptions {
    /// Proceed past a version requirement this run does not satisfy. The
    /// override is **recorded** in `StudyResult.provenance.overrides`, never
    /// silently honoured.
    pub allow_version_mismatch: bool,
    /// What this run just flashed onto the DUT, if it did. Its presence is
    /// what lets Core write `VersionSource::FlashedThisRun` honestly —
    /// `POST /flash` and `POST /study` are separate calls with nothing
    /// linking them, so the process that sequenced both is the only one that
    /// can say so (`embarch-core` decision 31's implementation
    /// note).
    pub flashed_firmware_version: Option<String>,
}

impl StudyRunOptions {
    /// The `?k=v` suffix for `POST /study`, empty when nothing is set — so a
    /// default-options submit is byte-identical to the URL every caller sent
    /// before these existed.
    fn query_suffix(&self, build: &BuildClaims) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.allow_version_mismatch {
            parts.push("allow_version_mismatch=1".to_string());
        }
        if let Some(version) = &self.flashed_firmware_version {
            parts.push(format!("flashed_firmware_version={}", urlencode(version)));
        }
        parts.extend(build.query_pairs());
        join_query(parts)
    }
}

/// What a client says about the build a study runs against: `POST /study` and
/// `POST /host-studies` take it as `build_commit`, `build_dirty` and
/// `build_toolchain` and record it under the run record's `claimed.build`,
/// kept apart from what Core observed (`embarch-core` decision 110). Core
/// cannot check any of it.
///
/// **Each field is sent only when known.** `BuildClaims::default()` sends
/// nothing, which is what a client with no git checkout must send: an absent
/// parameter reads as "not claimed", a made-up one as a fact.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BuildClaims {
    /// Full lowercase hex commit id the build's checkout was at (Core takes 7 to 64).
    pub commit: Option<String>,
    /// Whether tracked files differed from `commit`.
    pub dirty: Option<bool>,
    /// Free-form printable text, at most 200 bytes (Core's limit).
    pub toolchain: Option<String>,
}

impl BuildClaims {
    /// The `k=v` pairs for whatever is known, in a fixed order.
    fn query_pairs(&self) -> Vec<String> {
        let mut parts = Vec::new();
        if let Some(commit) = &self.commit {
            parts.push(format!("build_commit={}", urlencode(commit)));
        }
        if let Some(dirty) = self.dirty {
            parts.push(format!("build_dirty={dirty}"));
        }
        if let Some(toolchain) = &self.toolchain {
            parts.push(format!("build_toolchain={}", urlencode(toolchain)));
        }
        parts
    }
}

/// Joins `pairs` into a `?a=b&c=d` suffix, empty when there are none.
fn join_query(pairs: Vec<String>) -> String {
    if pairs.is_empty() {
        String::new()
    } else {
        format!("?{}", pairs.join("&"))
    }
}

/// The query of a capture read or stop: only the parameters the caller set.
fn capture_query(after: Option<u64>, limit: Option<u64>, id: Option<&str>) -> Vec<(&'static str, String)> {
    let mut q = Vec::new();
    if let Some(a) = after {
        q.push(("after", a.to_string()));
    }
    if let Some(l) = limit {
        q.push(("limit", l.to_string()));
    }
    if let Some(i) = id {
        q.push(("id", i.to_string()));
    }
    q
}

/// Percent-encodes everything outside the unreserved set. A version string
/// is `git describe` output in practice — `g1a2b3c-dirty`, all unreserved —
/// but it is free-form and reaches this from a config-declared command, so
/// encoding it is not optional. Hand-rolled rather than adding a dependency
/// for one call site.
pub(crate) fn urlencode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// `GET /dev-bench/hello`'s body — mirrors `embarch-core`'s own
/// `study::HelloAckInfo` (`src/study.rs`) field-for-field, not
/// `embarch_topology::hardware`'s comparison types, since Core is what
/// actually serializes this route and this crate can't link
/// `embarch-topology`'s `hardware` feature to check the two agree (see
/// `SignalLink`'s own doc comment above for the same constraint on a
/// different type). `dev_bench_version` is what the bench currently running
/// actually reports, which is the only version in this suite that is
/// genuinely read back off the thing it describes.
///
/// **It is the *bench's* build, named for the `Study` field it is compared
/// against, `requires.dev_bench_version`.** Core served it as
/// `firmware_version` until `embarch-core` decision 108 renamed it — the
/// name that, on a `Study`, is the DUT's (`embarch-study-designer` decision
/// 74), so a caller matching name to name pinned a DUT requirement to the
/// bench's build. The wire `HelloAck` keeps `firmware_version`; only this
/// route's JSON moved.
///
/// **`Option<String>` with `#[serde(default)]`, per `embarch-api` decision
/// 58, and deliberately not aliased to `firmware_version`** (decision 105),
/// the same way the identity fields below are not aliased to `hardware_id`.
/// A Core older than the rename sends no `dev_bench_version`, and `None`
/// says so: a fact about the Core, never an empty version, and never
/// satisfied by any requirement but `any` (`reflash.rs`'s gate refuses it).
///
/// **`link_identity` is the whole point of this route being served at
/// all** — `self_reported_hardware_id` compared against `probe_hardware_id`
/// is the only place in the suite that surfaces both the JTAG-read and the
/// bench's own self-reported identity, and how they relate, as data. It is a
/// stable string (`"match"`/`"mismatch"`/`"not-reported"`/`"undeclared"`),
/// deliberately not a `bool`: today's real answer for every chip is
/// `"undeclared"` (`embarch-core` §3 decision 35), and collapsing that to
/// `compatible: true`-shaped success would make an unverified board look
/// confirmed. A caller that only reads `compatible` and ignores this field
/// has silently thrown away the one fact this endpoint exists to report.
///
/// Field named `self_reported_hardware_id`, not `hardware_id`, because Core
/// decision 47 (2026-09-07, `tasks/core/020`) renamed it after finding that
/// name collided with the JTAG-read `hardware_id` served by
/// `/probes/enroll`, `/probes/enrolled` and `POST /validate` — this route's
/// own `probe_hardware_id` field is that same JTAG-read value, spelled
/// differently *within this one route* on purpose (see those three structs'
/// own `hardware_id` fields — this route never used the ambiguous name so
/// nothing here needed changing). **That rename is now cancelled rather than
/// pending**: `embarch-core` decision 56 (`tasks/api/044`) settles unprefixed
/// `hardware_id` as the suite's name for the probe-read ID, and keeps the
/// `probe_hardware_id` prefix confined to this route, where the two IDs are
/// neighbours in one body.
///
/// **The three identity fields are `Option<String>` with `#[serde(default)]`,
/// per `embarch-api` decision 58** — every response field this crate
/// deserializes that Core may not yet send is optional, because the rename
/// above (`embarch-core` decision 47) happened *after* this route already
/// existed: a Core that predates the rename serves `hardware_id`, not
/// `self_reported_hardware_id`, and does not serve `link_identity` or
/// `probe_hardware_id` under those spellings at all. A bare required field
/// here would make `serde` fail the whole response on a missing key against
/// exactly that Core — turning the one route built to answer *is the board
/// on the link the board the probe verified?* into a deserialization error
/// instead of an answer. `None` means "this Core did not send it", which is
/// a fact about the Core, not about the bench — never conflate it with the
/// bench's own `"not-reported"` (a real, declared answer) — see the two
/// rendering states in `embarch-api` decision 60's tool.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct HelloAckResponse {
    pub schema_version: u32,
    pub compatible: bool,
    #[serde(default)]
    pub dev_bench_version: Option<String>,
    #[serde(default)]
    pub self_reported_hardware_id: Option<String>,
    #[serde(default)]
    pub link_identity: Option<String>,
    #[serde(default)]
    pub probe_hardware_id: Option<String>,
}

/// Renders a [`HelloAckResponse`] for a reader, per `embarch-api` decision
/// 60 — the rendering call settled after this unit was refused once for
/// treating a missing field as a pass.
///
/// **Two states that must not be reachable from each other:**
///
/// - **Complete** (all three identity fields present): each is rendered
///   verbatim, under its own label, exactly as the bytes Core sent —
///   `"not-reported"`/`"undeclared"` reach the reader unaltered, because
///   they are the *board's* own answers and are real bench results, not a
///   client-side judgement. A trailing note says so explicitly.
/// - **Incomplete** (any of the three is `None`): the output **leads** with
///   a line naming the cross-check unavailable and which field(s) were
///   absent, points at `embarch-core` decision 47 (the rename that an older
///   Core predates) as the known cause and `embarch-api` decision 58 as why
///   the call tolerates it instead of failing, and only then may render the
///   fields Core did report — never above that line, never implying a
///   comparison was made.
///
/// This function never computes a verdict of its own from the two hardware
/// ids — `link_identity` is Core's own answer to the cross-check and is
/// surfaced, not replaced (`embarch-topology` decision 20's failure mode,
/// named in `embarch-api` decision 60).
///
/// A `None` field renders as exactly one thing, a sentence, never a token:
/// never an empty string, `null`, `-`, `"unknown"`, and — the one that
/// actually matters — **never `"not-reported"`**, a different fact with a
/// different cause (the *board* declining to state an identity, versus
/// *this Core* not having the field at all).
///
/// `dev_bench_version` is not one of the three: its absence (a Core older
/// than `embarch-core` decision 108) is the same kind of sentence on its own
/// line, and never moves the complete/unavailable verdict (decision 105).
pub fn render_hello_ack(info: &HelloAckResponse) -> String {
    fn field_line(label: &str, value: &Option<String>) -> String {
        match value {
            Some(v) => format!("{label}: {v}"),
            None => format!("{label}: this Core did not send this field."),
        }
    }

    let missing: Vec<&str> = [
        ("self_reported_hardware_id", info.self_reported_hardware_id.is_none()),
        ("probe_hardware_id", info.probe_hardware_id.is_none()),
        ("link_identity", info.link_identity.is_none()),
    ]
    .into_iter()
    .filter_map(|(name, is_missing)| is_missing.then_some(name))
    .collect();

    // Not part of the identity cross-check, so its absence never moves the
    // complete/unavailable verdict below; it is said on its own line.
    let dev_bench_version = match &info.dev_bench_version {
        Some(v) => format!("dev_bench_version: {v}"),
        None => "dev_bench_version: this Core did not send this field, so the bench's build is \
                 unknown (a Core older than embarch-core decision 108 serves it as \
                 firmware_version, which this client does not read)."
            .to_string(),
    };
    let core_fields = format!(
        "schema_version: {}\ncompatible: {}\n{dev_bench_version}",
        info.schema_version, info.compatible
    );
    let identity_fields = format!(
        "{}\n{}\n{}",
        field_line("self_reported_hardware_id", &info.self_reported_hardware_id),
        field_line("probe_hardware_id", &info.probe_hardware_id),
        field_line("link_identity", &info.link_identity),
    );

    if missing.is_empty() {
        format!(
            "Identity cross-check: complete — self_reported_hardware_id, probe_hardware_id \
             and link_identity were all reported by this Core.\n\n{core_fields}\n{identity_fields}\n\n\
             Note: \"not-reported\" and \"undeclared\" above are the board's own answers, not \
             confirmations — read link_identity itself; never infer a pass from compatible or \
             from the two ids' mere presence."
        )
    } else {
        format!(
            "Identity cross-check: UNAVAILABLE — this Core did not send {}.\n\n\
             embarch-core decision 47 (tasks/core/020) renamed hardware_id to \
             self_reported_hardware_id; a Core older than that rename does not serve these \
             fields under these names. embarch-api decision 58 is why this client tolerates the \
             missing field(s) rather than failing the call outright, and decision 60 is why this \
             tool renders \"unavailable\" here rather than a partial pass.\n\n\
             Fields this Core did report (not a cross-check — the comparison itself is \
             unavailable):\n{core_fields}\n{identity_fields}",
            missing.join(", "),
        )
    }
}

/// Distinct error for `GET /dev-bench/hello`'s `409 Conflict`: a study is
/// already in flight on Core and this route refused to race it for the
/// link, rather than actually attempting (and failing) the handshake. Kept
/// as its own downcastable type (`StudyConflictError`'s own precedent above)
/// so a caller — `embarch-api`'s MCP tool in particular — can send an
/// operator to "wait for the study" rather than "the bench is unplugged or
/// broken", which is what [`DevBenchHandshakeError`] means instead.
#[derive(Debug)]
pub struct DevBenchBusyError {
    pub message: String,
}

impl std::fmt::Display for DevBenchBusyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for DevBenchBusyError {}

/// Distinct error for `GET /dev-bench/hello`'s `502 Bad Gateway`: the
/// `Hello`/`HelloAck` handshake itself failed — dev-bench didn't answer, a
/// declared identity mismatch was found, or its firmware reported itself
/// incompatible. Nothing here says a study is running; this is the "go
/// look at the bench" case, [`DevBenchBusyError`]'s opposite.
#[derive(Debug)]
pub struct DevBenchHandshakeError {
    pub message: String,
}

impl std::fmt::Display for DevBenchHandshakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for DevBenchHandshakeError {}

/// `POST /study`'s `409 Conflict` body: `{"study_id": "<uuid-string>"}`
/// naming the study already in-flight.
#[derive(Debug, Deserialize)]
struct StudyConflictBody {
    study_id: String,
}

/// Distinct error for `POST /study`'s `409 Conflict` — Core already has a
/// study in flight. Kept as its own type (rather than folded into a
/// generic `anyhow!(...)` string) so a caller that wants to branch on "a
/// study is already running" specifically (as opposed to any other error)
/// can `e.downcast_ref::<StudyConflictError>()` for it.
#[derive(Debug)]
pub struct StudyConflictError {
    pub study_id: String,
}

impl std::fmt::Display for StudyConflictError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "embarch-core already has a study in-flight (study_id: {})",
            self.study_id
        )
    }
}

impl std::error::Error for StudyConflictError {}

/// `GET /study/{id}` answered 404: Core has no record of the id. Its own type
/// so `follow_study` can tell "no such study" (fatal, even with a stream
/// open, because Core's SSE route opens for any id) from a poll that merely
/// failed. Message text is unchanged from the string it replaces.
#[derive(Debug)]
pub struct UnknownStudyError {
    pub study_id: String,
}

impl std::fmt::Display for UnknownStudyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "unknown study_id '{}': embarch-core has no record of it",
            self.study_id
        )
    }
}

impl std::error::Error for UnknownStudyError {}

/// Why `GET /study/{id}/measurements` refused (`embarch-core` `interfaces/
/// measurements.md`), by name. `Display` leads with the name so a caller
/// reading only the first words knows which of the four it is, then keeps
/// Core's own plain-text body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeasurementsRefusal {
    /// 404: the run log has no run of that id.
    NoSuchRun { study_id: String, body: String },
    /// 409: the study is still running; its file is written as it ends.
    StillRunning { study_id: String, body: String },
    /// 422: the run is there but wrote no `measurements.json`. Recognised by
    /// the status, never by Core's wording: a body `code` of
    /// `"no_measurements"` (newer Core) or none (older Core) are the same.
    NoMeasurements { study_id: String, body: String },
    /// 410: the run's files are gone (discarded or swept by retention).
    FilesGone { study_id: String, body: String },
}

impl MeasurementsRefusal {
    /// The refusal's stable name.
    pub fn name(&self) -> &'static str {
        match self {
            Self::NoSuchRun { .. } => "no-such-run",
            Self::StillRunning { .. } => "still-running",
            Self::NoMeasurements { .. } => "no-measurements",
            Self::FilesGone { .. } => "files-gone",
        }
    }

    fn from_status(status: reqwest::StatusCode, study_id: &str, body: &str) -> Option<Self> {
        let (study_id, body) = (study_id.to_string(), body.trim().to_string());
        Some(match status.as_u16() {
            404 => Self::NoSuchRun { study_id, body },
            409 => Self::StillRunning { study_id, body },
            422 => Self::NoMeasurements { study_id, body },
            410 => Self::FilesGone { study_id, body },
            _ => return None,
        })
    }
}

impl std::fmt::Display for MeasurementsRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (code, study_id, body) = match self {
            Self::NoSuchRun { study_id, body } => (404, study_id, body),
            Self::StillRunning { study_id, body } => (409, study_id, body),
            Self::NoMeasurements { study_id, body } => (422, study_id, body),
            Self::FilesGone { study_id, body } => (410, study_id, body),
        };
        write!(f, "{} ({code}) for study '{study_id}': {body}", self.name())
    }
}

impl std::error::Error for MeasurementsRefusal {}

/// `GET /study/{study_id}`'s body — this repo's `spec.md`. `status` is
/// left as a plain `String` (matching how `StatusResponse.status` above is
/// already handled) rather than a closed enum, since this is a
/// loosely-typed pass-through of whatever Core reports.
#[derive(Debug, Deserialize)]
pub struct StudyStatusResponse {
    pub status: String,
    pub current_step: Option<u32>,
    pub total_steps: Option<u32>,
    pub result: Option<StudyResult>,
    pub reason: Option<String>,
    /// A host study's record (`events.json` with `kind: "host"`), which is
    /// not a bench `StudyResult` and is carried as Core wrote it. Moved here
    /// out of `result` by [`CoreClient::get_study_status`].
    #[serde(default)]
    pub host_result: Option<serde_json::Value>,
    /// A running host study's unanswered `Prompt` (`embarch-core` decision
    /// 105). Absent from an older Core, and whenever nothing is waiting.
    #[serde(default)]
    pub pending_prompt: Option<PendingPrompt>,
}

/// A host study's `Prompt` waiting for a person, as `GET /study/{id}` and
/// `PromptPending` carry it (`embarch-core` decision 105).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct PendingPrompt {
    /// What an answer must name: an answer to a prompt that already ended is
    /// refused rather than taken for the next one.
    pub prompt_id: u32,
    pub list: embarch_study_designer::HostList,
    pub step_index: u32,
    pub step_name: String,
    pub text: String,
    /// The bench configuration the step names (`embarch-study-designer`
    /// decision 88), forwarded by Core unresolved (`embarch-core` decision
    /// 107): the surface showing the prompt looks it up in its own live
    /// bench. Absent from an older Core, and when the step names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bench_config: Option<String>,
    pub opened_utc_ms: u64,
    pub deadline_utc_ms: u64,
    /// Set only on a device study's session prompt (`embarch-core` decision
    /// 127): which of the two it is and, on Start, the run fields to fill.
    /// Absent for a host study's prompt and from an older Core.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionPromptInfo>,
    /// The prompt's kind in a Test run (`embarch-core` decision 138); absent
    /// outside one and from an older Core.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<embarch_study_designer::host_study::PromptKind>,
    /// An `observation` prompt's declared answer, as Core sends it:
    /// `{name, answers?, number?}`. Left as JSON, since Core's shape is the
    /// study designer's and a surface only reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<serde_json::Value>,
    /// The outputs Core last switched on (decision 138); empty outside a Test run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub switched_on: Vec<SwitchedOn>,
}

/// One output Core last switched on, by an energising step it ran
/// (`embarch-core` decision 138).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SwitchedOn {
    /// The signal or instrument the step addressed.
    pub target: String,
    /// The line it sent.
    pub line: String,
    pub step: String,
}

/// Which of a session's two prompts (`embarch-core` decision 127).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionPhase {
    Start,
    Done,
}

/// One run field a Start prompt asks for.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RunFieldInfo {
    pub name: String,
    pub label: String,
    pub required: bool,
}

/// What a prompt says about itself when it belongs to a session.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SessionPromptInfo {
    pub phase: SessionPhase,
    /// The Start prompt's run fields in declared order; empty on Done.
    #[serde(default)]
    pub run_fields: Vec<RunFieldInfo>,
}

/// One run field's value in a Start answer.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RunFieldAnswer {
    pub name: String,
    pub value: String,
}

/// A person's answer to a prompt, as `POST /study/{id}/prompt` takes it.
#[derive(Debug, Clone, Serialize)]
pub struct PromptAnswerRequest {
    pub prompt_id: u32,
    /// `confirmed` or `cancelled`.
    pub answer: String,
    /// The surface relaying it: `ui`, `mcp` or `cli`.
    pub answered_by: String,
    /// The values for a session Start prompt's run fields (`embarch-core`
    /// decision 127); left out of the body when empty, so a host study's
    /// answer is byte-for-byte what it was.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub run_fields: Vec<RunFieldAnswer>,
    /// An `observation` prompt's value (`embarch-core` decision 138): one of
    /// its declared answers (a string) or a number, sent with `confirmed`.
    /// Left out of the body when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
}

/// `POST /study/{id}/prompt`'s `200` body.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PromptAnswered {
    pub study_id: String,
    pub prompt_id: u32,
    pub answer: String,
    pub answered_by: String,
    pub status: String,
}

/// `POST /study/{id}/cancel`'s `202` body.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct StudyCancelled {
    pub study_id: String,
    /// `cancelling`: the stop is asked for, not yet done.
    pub status: String,
}

/// `GET /study/{id}`'s body as a [`StudyStatusResponse`]. A host study's
/// `result` is its own record (`kind: "host"`), not a bench `StudyResult`, so
/// it moves to `host_result` before the typed parse rather than failing it.
pub fn study_status_from_json(mut body: serde_json::Value) -> Result<StudyStatusResponse> {
    if body.pointer("/result/kind").and_then(|k| k.as_str()) == Some("host") {
        let record = body["result"].take();
        body["host_result"] = record;
    }
    serde_json::from_value(body).context("failed to parse embarch-core's response as JSON")
}

/// Core's structured non-2xx error body (`embarch-core` decision 12): `{"code": "...", "message": "...", "cause": "..."}`. Not
/// every Core error response uses this shape yet (existing endpoints still
/// return plain text, per `send`'s doc comment above) — so parsing this is
/// attempted, with a plain-text fallback, rather than assumed.
#[derive(Debug, Deserialize)]
struct CoreErrorBody {
    code: Option<String>,
    message: Option<String>,
    cause: Option<String>,
}

impl CoreClient {
    /// The scope of the token this client sends.
    pub fn scope(&self) -> TokenScope {
        self.scope
    }

    /// A client sending the agent's token, as every caller has always had.
    pub fn new(config: &CoreConfig) -> Result<CoreClient> {
        Self::new_with_scope(config, TokenScope::Agent)
    }

    /// A client sending the token of `scope`. The scope is chosen once, here;
    /// no method switches it afterwards.
    pub fn new_with_scope(config: &CoreConfig, scope: TokenScope) -> Result<CoreClient> {
        Self::build(config, scope, None, crate::container::detect(Path::new("/"))?)
    }

    pub fn new_in_root(config: &CoreConfig, scope: TokenScope, root: &Path) -> Result<CoreClient> {
        Self::build(config, scope, None, crate::container::detect(root)?)
    }

    pub fn container_name(&self) -> Option<&str> {
        self.container.as_ref().map(|c| c.name())
    }

    /// [`CoreClient::new_with_scope`] reading the machine-wide token, the
    /// `core-fingerprint` and the development token from these directories
    /// instead of Core's real ones. For tests: the real discovery is the only
    /// one a shipped caller has. A token named in `config` still wins.
    pub fn new_with_stores(config: &CoreConfig, scope: TokenScope, machine_dir: PathBuf, dev_dir: PathBuf) -> Result<CoreClient> {
        Self::build(config, scope, Some((machine_dir, dev_dir)), None)
    }

    fn build(config: &CoreConfig, scope: TokenScope, store_dirs: Option<(PathBuf, PathBuf)>, container: Option<crate::container::ContainerMode>) -> Result<CoreClient> {
        if container.is_some() && scope == TokenScope::Person {
            return Err(anyhow!(crate::container::PERSON_TOKEN_REFUSAL));
        }
        let token_explicit = config.token_is_explicit(scope);
        let token = match (&store_dirs, token_explicit) {
            (_, false) if container.is_some() => container.as_ref().map(|c| c.agent_token()).transpose()?.unwrap_or_default(),
            (Some((machine, _)), false) => {
                let name = match scope {
                    TokenScope::Agent => "token",
                    TokenScope::Person => "person-token",
                };
                crate::token_discovery::read_optional_token(&machine.join(name))
                    .ok_or_else(|| anyhow!("no token file {name} in {}", machine.display()))?
            }
            _ => config.resolve_token_for(scope)?,
        };
        let client = reqwest::Client::builder()
            .build()
            .context("failed to build reqwest client")?;

        let address = if container.is_some() {
            Address::Container { default_port: config.port }
        } else if config.is_auto() {
            Address::Auto {
                host: config.host.clone(),
                port: config.port,
            }
        } else {
            Address::Declared(config.base_url.trim_end_matches('/').to_string())
        };

        Ok(CoreClient {
            address: Arc::new(address),
            resolved: Arc::new(OnceCell::new()),
            token,
            token_explicit,
            store_dirs,
            container,
            trust: Arc::new(tokio::sync::Mutex::new(None)),
            scope,
            lease: Arc::new(Mutex::new(HeldLease::default())),
            lease_required: false,
            client,
            status_timeout: Duration::from_secs(config.status_timeout_secs),
            reset_timeout: Duration::from_secs(config.reset_timeout_secs),
            flash_timeout: Duration::from_secs(config.flash_timeout_secs),
            bootload_timeout: Duration::from_secs(config.bootload_timeout_secs),
            serial_timeout: Duration::from_secs(config.serial_timeout_secs),
            study_timeout: Duration::from_secs(config.study_timeout_secs),
        })
    }

    /// Core's base URL, discovering it on first use if `base_url = "auto"`.
    ///
    /// The failure message names every candidate tried and what each one
    /// said, because "couldn't find Core" is useless on its own — the useful
    /// information is whether nothing was listening, or something answered
    /// and wasn't Core.
    async fn resolved_address(&self) -> Result<&(String, TopologyClass)> {
        self.resolved
            .get_or_try_init(|| async {
                let (host, port) = match self.address.as_ref() {
                    // A declared address is exactly the same-machine dev
                    // workflow (`embarch-dev-workflow.md` §2) `flash` has
                    // always assumed for it: no probing, and treated as
                    // `Local` so a path sent to Core stays a plain path,
                    // unchanged from before this decision existed.
                    Address::Declared(url) => {
                        return Ok::<(String, TopologyClass), anyhow::Error>((
                            url.clone(),
                            TopologyClass::Local,
                        ))
                    }
                    Address::Container { default_port } => {
                        let container = self.container.as_ref().ok_or_else(|| anyhow!("container address without container mode"))?;
                        return Ok::<(String, TopologyClass), anyhow::Error>((
                            container.core_base_url(*default_port)?,
                            TopologyClass::Remote,
                        ));
                    }
                    Address::Auto { host, port } => (host.as_deref(), *port),
                };

                // `embarch-topology` decisions 2, 3: live, in-process,
                // every call — this crate no longer owns any of the WSL2/
                // gateway/probe I/O itself (formerly `env.rs`/`probe.rs`/this
                // module's own `topology.rs` mirror).
                let resolved = embarch_topology::software::resolve_software_topology(port, host, None).await;

                match resolved.winner {
                    Some(candidate) => {
                        tracing::info!(
                            "embarch-core found at {} ({})",
                            candidate.base_url,
                            candidate.class.as_str()
                        );
                        Ok((candidate.base_url, candidate.class))
                    }
                    None => {
                        let tried = resolved
                            .attempts
                            .iter()
                            .map(|a| {
                                let why = match a.outcome {
                                    ProbeOutcome::Unreachable => "nothing listening".to_string(),
                                    ProbeOutcome::NotCore { status } => format!(
                                        "answered HTTP {status}, but isn't embarch-core"
                                    ),
                                    ProbeOutcome::Core { .. } => unreachable!("a hit would win"),
                                };
                                format!("\n  {} ({}) — {why}", a.candidate.base_url, a.candidate.class.as_str())
                            })
                            .collect::<String>();
                        Err(anyhow!(
                            "embarch-core not found (base_url = \"auto\"). Tried:{tried}\n\
                             Start embarch-core, or set [core].base_url to an explicit URL \
                             (or [core].host, for a Core on another machine)."
                        ))
                    }
                }
            })
            .await
    }

    pub(crate) async fn base_url(&self) -> Result<&str> {
        Ok(&self.resolved_address().await?.0)
    }

    /// The shared `reqwest` client, for the one caller that builds its
    /// request outside this file: `study_events`, which streams a body
    /// instead of parsing one and must set no request timeout. It carries
    /// **no** credential — the token is applied by [`CoreClient::dispatch`],
    /// which that caller goes through like every other route.
    pub(crate) fn http(&self) -> &reqwest::Client {
        &self.client
    }

    /// **The one place an outbound request is authenticated and sent.**
    ///
    /// Every route in this client hands its `RequestBuilder` here — the
    /// ones that just want JSON back, via [`CoreClient::send`], and equally
    /// the ones that read a status themselves (a `404` that means "not
    /// enrolled", a `409` that carries a topology mismatch) or that stream.
    /// That makes `Authorization: Bearer …` unconditional **by
    /// construction rather than by convention**, the shape `json_out` takes
    /// for `schema_version` (`embarch-api` decisions 50, 55), and
    /// `every_outbound_request_is_sent_through_the_one_funnel` fails if a
    /// second send site appears anywhere in the crate.
    ///
    /// `timeout: None` is the streaming case and nothing else: `reqwest`'s
    /// per-request timeout covers the body too, so applying one to an SSE
    /// subscription would cut a healthy stream off — see
    /// [`CoreClient::open_study_events`], which bounds itself per read
    /// instead.
    ///
    /// ***Rejected: `default_headers` on the `ClientBuilder`.*** It would
    /// attach the token to every request this `reqwest::Client` makes
    /// rather than to every request *this client's routes* make, and those
    /// are not the same set once anything else is built on the handle
    /// `http()` already hands out. Per-route attachment also stays
    /// observable: the mocked sweep can assert the header on the wire for
    /// each route, which a builder default makes invisible at every call
    /// site.
    pub(crate) async fn dispatch(
        &self,
        request: reqwest::RequestBuilder,
        timeout: Option<Duration>,
    ) -> Result<reqwest::Response> {
        self.dispatch_with(request, timeout, true).await
    }

    /// The one funnel (`dispatch` is `bearer = true`). `bearer = false` is for
    /// `/auth/challenge` alone: it sends neither the token nor the lease token,
    /// because it runs before the caller knows which Core is answering.
    pub(crate) async fn dispatch_with(
        &self,
        request: reqwest::RequestBuilder,
        timeout: Option<Duration>,
        bearer: bool,
    ) -> Result<reqwest::Response> {
        // The token is chosen by a verified challenge first (decision 109);
        // nothing below reads `self.token` directly.
        let token = if bearer { Some(Box::pin(self.attested()).await?.token) } else { None };
        let request = if bearer { self.refuse_without_a_live_lease(request).await? } else { request };
        let request = match &token {
            Some(t) => request.bearer_auth(t),
            None => request,
        };
        let request = match self.effective_lease_token().filter(|_| bearer) {
            Some(token) => {
                let mut value = reqwest::header::HeaderValue::from_str(&token)
                    .map_err(|_| anyhow!("the bench lease token is not a valid HTTP header value (check {LEASE_TOKEN_ENV})"))?;
                value.set_sensitive(true);
                request.header(LEASE_HEADER, value)
            }
            None => request,
        };
        let request = match timeout {
            Some(timeout) => request.timeout(timeout),
            None => request,
        };
        // Names the configured budget only when the failure actually WAS a
        // timeout (`reqwest::Error::is_timeout()`): a connection-refused, a
        // DNS failure and a TLS error are not the same fact as a request
        // that ran out its clock, and reporting them identically is the
        // trap decision 50 refused (`decisions/surface.md`; decision 74's
        // amendment in `decisions/smoke-harness.md`, `tasks/api/092`). A
        // real timeout still gets its bound named —
        // `reqwest`'s own error already says "operation timed out", but not
        // *how long it waited*, which is the fact a reader needs to tell a
        // slow-but-alive Core from a dead one without re-running the call.
        // Collected only inside a `call_trace::scope`, and only for a gated route.
        let sent = if bearer && crate::call_trace::active() { crate::call_trace::peek(&request) } else { None };
        match request.send().await {
            Ok(response) => {
                if let Some(sent) = sent.filter(|s| crate::lease_gate::is_gated(&s.method, &s.path)) {
                    crate::call_trace::note(crate::call_trace::entry(sent, response.status(), response.headers()));
                }
                Ok(response)
            }
            Err(err) => {
                if bearer && err.is_connect() {
                    *self.trust.lock().await = None;
                }
                let context = match (err.is_timeout(), timeout) {
                    (true, Some(timeout)) => format!(
                        "request to embarch-core failed (request timeout {}s)",
                        timeout.as_secs()
                    ),
                    _ => "request to embarch-core failed".to_string(),
                };
                Err(anyhow::Error::new(err).context(context))
            }
        }
    }

    /// The check [`CoreClient::with_lease_required`] turns on: a hardware
    /// route with no lease live is refused here. With one live, the request
    /// goes on and Core decides by its token, so a refusal still names the
    /// holder. Asking Core rather than looking for a token is what catches a
    /// token left over from an expired lease or a Core restart. `lease_show`
    /// comes back through `dispatch`, and `/lease` is not gated, so this ends
    /// after one level; the box is what lets the two call each other.
    ///
    /// A lease that went away under this process (a renew answered `404`,
    /// [`LeaseGoneError`]) refuses a gated route here whether or not the check
    /// is on, so a session does not drift into unleased hardware calls.
    async fn refuse_without_a_live_lease(&self, request: reqwest::RequestBuilder) -> Result<reqwest::RequestBuilder> {
        let gone = self.lease.lock().expect("lease state poisoned").gone.clone();
        if !self.lease_required && gone.is_none() {
            return Ok(request);
        }
        let (client, built) = request.build_split();
        let built = built.context("request to embarch-core failed")?;
        if crate::lease_gate::is_gated(built.method().as_str(), built.url().path()) {
            if let Some(reason) = gone {
                return Err(anyhow::Error::new(LeaseGoneError { reason }));
            }
            if Box::pin(self.lease_show()).await?.is_none() {
                return Err(anyhow::Error::new(LeaseRequiredError));
            }
        }
        Ok(reqwest::RequestBuilder::from_parts(client, built))
    }

    /// The winning topology class — `Local` for a declared address (no
    /// probing done), otherwise whichever candidate actually answered.
    /// `flash`'s only consumer: a `WslHost`/`Remote` Core can't be assumed
    /// to share a filesystem with this process (decision 15's 2026-08-18
    /// finding — a Session-0-service Core can't reach a `WslHost`'s
    /// `\\wsl.localhost` UNC path at all), so those classes get the
    /// artifact's bytes instead of a path.
    async fn topology_class(&self) -> Result<TopologyClass> {
        Ok(self.resolved_address().await?.1)
    }

    /// Core's error responses are plain-text bodies (axum's IntoResponse for
    /// `(StatusCode, String)`), not JSON — so non-2xx bodies must be read as
    /// text, never parsed as JSON, or Core's actual error message is lost.
    ///
    /// The default funnel: any status but 2xx is an error. A route that
    /// gives a particular status its own meaning goes through
    /// [`CoreClient::dispatch`] directly and reads the status itself.
    async fn send<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        timeout: Duration,
    ) -> Result<T> {
        let response = self.dispatch(request, Some(timeout)).await?;

        let status = response.status();
        if !status.is_success() {
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "<no response body>".to_string());
            return Err(anyhow!("embarch-core returned {status}: {body}"));
        }

        response
            .json::<T>()
            .await
            .context("failed to parse embarch-core's response as JSON")
    }

    /// `send`'s counterpart for a route that answers `204 No Content`.
    ///
    /// Needed because [`CoreClient::send`] always parses a body, and axum's
    /// `StatusCode`-only responses have none — `send::<()>` would fail on the
    /// empty body rather than on anything real.
    async fn send_no_content(
        &self,
        request: reqwest::RequestBuilder,
        timeout: Duration,
    ) -> Result<()> {
        let response = self.dispatch(request, Some(timeout)).await?;

        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "<no response body>".to_string());
        Err(anyhow!("embarch-core returned {status}: {body}"))
    }

    /// Formats a non-2xx `/study/*` error body: Core's new `{code, message,
    /// cause}` shape (`embarch-core` decision 12) if the body
    /// parses as one, else the raw text — same fallback posture as `send`'s
    /// doc comment above, since not every endpoint has moved to the
    /// structured shape yet.
    fn format_study_error(status: reqwest::StatusCode, body: &str) -> String {
        match serde_json::from_str::<CoreErrorBody>(body) {
            Ok(CoreErrorBody { code, message: Some(message), cause }) => {
                let code = code.as_deref().unwrap_or("error");
                match cause {
                    Some(cause) => format!("embarch-core returned {status} [{code}]: {message}\ncause: {cause}"),
                    None => format!("embarch-core returned {status} [{code}]: {message}"),
                }
            }
            _ => format!("embarch-core returned {status}: {body}"),
        }
    }

    /// Refuse a hardware route while no lease is live (`embarch-api` decision
    /// 101). `embarch-api` turns this on from `EMBARCH_REQUIRE_LEASE`; this
    /// crate's other users do not.
    pub fn with_lease_required(mut self, required: bool) -> Self {
        self.lease_required = required;
        self
    }

    /// Whether [`CoreClient::with_lease_required`] turned the check on.
    pub fn lease_required(&self) -> bool {
        self.lease_required
    }

    /// The token `dispatch` sends: the one this process took or was given
    /// ([`CoreClient::set_lease_token`]), else `EMBARCH_LEASE_TOKEN`, read on
    /// every call so a long-lived process sees a later export. Blank is none.
    pub fn effective_lease_token(&self) -> Option<String> {
        let held = {
            let held = self.lease.lock().expect("lease state poisoned");
            if held.gone.is_some() {
                return None;
            }
            held.token.clone()
        };
        held.or_else(|| std::env::var(LEASE_TOKEN_ENV).ok())
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
    }

    /// Adopt a token another process took, so this one sends it and
    /// [`CoreClient::lease_keepalive`] renews it.
    pub fn set_lease_token(&self, token: String) {
        let mut held = self.lease.lock().expect("lease state poisoned");
        *held = HeldLease { token: Some(token), ttl_s: None, renewed: None, gone: None };
    }

    /// `POST /lease`. On success this client holds the token: every later
    /// request of this process carries it. A live lease held by another
    /// session is a [`LeaseHeldError`] naming it. The token is in the result
    /// and **only there**; Core shows it once.
    pub async fn lease_take(&self, holder: &str, purpose: Option<&str>, ttl_s: u64) -> Result<LeaseGrant> {
        let url = format!("{}/lease", self.base_url().await?);
        let body = serde_json::json!({ "holder": holder, "purpose": purpose, "ttl_s": ttl_s });
        let response = self.dispatch(self.client.post(url).json(&body), Some(self.status_timeout)).await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_else(|_| "<no response body>".to_string());
            return Err(lease_refusal(status, &body).unwrap_or_else(|| anyhow!("embarch-core returned {status}: {body}")));
        }
        let grant: LeaseGrant = response.json().await.context("failed to parse embarch-core's response as JSON")?;
        *self.lease.lock().expect("lease state poisoned") = HeldLease {
            token: Some(grant.token.clone()),
            ttl_s: Some(grant.lease.ttl_s),
            renewed: Some(Instant::now()),
            gone: None,
        };
        Ok(grant)
    }

    /// `PUT /lease` with this client's token. `ttl_s` of `None` renews to the
    /// lease's own TTL. A `404` (no lease: released, expired, or Core
    /// restarted) and a `409` (not our token) are errors carrying Core's text.
    pub async fn lease_renew(&self, ttl_s: Option<u64>) -> Result<LeaseView> {
        let url = format!("{}/lease", self.base_url().await?);
        let body = serde_json::json!({ "ttl_s": ttl_s });
        let response = self.dispatch(self.client.put(url).json(&body), Some(self.status_timeout)).await?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_else(|_| "<no response body>".to_string());
            if status == reqwest::StatusCode::NOT_FOUND {
                // No lease is live: drop the token (the env one too) and keep
                // Core's reason for the next hardware call to refuse with.
                self.lease.lock().expect("lease state poisoned").gone = Some(text.clone());
            }
            return Err(anyhow!("embarch-core returned {status}: {text}"));
        }
        let view: LeaseView = response.json().await.context("failed to parse embarch-core's response as JSON")?;
        let mut held = self.lease.lock().expect("lease state poisoned");
        held.ttl_s = Some(view.ttl_s);
        held.renewed = Some(Instant::now());
        Ok(view)
    }

    /// `DELETE /lease` with this client's token; forgets it on success.
    pub async fn lease_release(&self) -> Result<()> {
        let url = format!("{}/lease", self.base_url().await?);
        self.send_no_content(self.client.delete(url), self.status_timeout).await?;
        *self.lease.lock().expect("lease state poisoned") = HeldLease::default();
        Ok(())
    }

    /// `GET /lease`: the live lease without its token, `Ok(None)` for none.
    pub async fn lease_show(&self) -> Result<Option<LeaseView>> {
        let url = format!("{}/lease", self.base_url().await?);
        let response = self.dispatch(self.client.get(url), Some(self.status_timeout)).await?;
        let status = response.status();
        if status.is_success() {
            return response.json().await.context("failed to parse embarch-core's response as JSON").map(Some);
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let body = response.text().await.unwrap_or_default();
        Err(anyhow!("embarch-core returned {status}: {body}"))
    }

    /// Renews whichever lease this client sends a token for, forever, so a
    /// holder does not depend on a model remembering to. Meant to be spawned
    /// once by a long-lived process (the MCP server) on a clone of the
    /// client. Wakes each second and renews when a third of the TTL has
    /// passed since the last renew; a token of unknown TTL (taken by another
    /// process) renews at once, which also learns the TTL. A failed renew is
    /// logged and retried a third of a TTL later, never fatal.
    pub async fn lease_keepalive(&self) {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if self.effective_lease_token().is_none() {
                continue;
            }
            let (ttl_s, renewed) = {
                let held = self.lease.lock().expect("lease state poisoned");
                (held.ttl_s, held.renewed)
            };
            let due = match (ttl_s, renewed) {
                (Some(ttl), Some(at)) => at.elapsed() >= Duration::from_secs((ttl / 3).max(1)),
                _ => true,
            };
            if !due {
                continue;
            }
            if let Err(e) = self.lease_renew(None).await {
                tracing::warn!("bench lease renew failed: {e:#}");
                let mut held = self.lease.lock().expect("lease state poisoned");
                held.ttl_s.get_or_insert(90);
                held.renewed = Some(Instant::now());
            }
        }
    }

    fn machine_path(&self, name: &str) -> Result<PathBuf> {
        if let Some(c) = &self.container {
            return Ok(match name {
                "core-fingerprint" => c.fingerprint_path(),
                _ => c.agent_token_path(),
            });
        }
        match &self.store_dirs {
            Some((m, _)) => Ok(m.join(name)),
            None => crate::token_discovery::machine_file(name),
        }
    }

    fn dev_path(&self, name: &str) -> Result<PathBuf> {
        if let Some(c) = &self.container {
            return Ok(c.dev_token_path());
        }
        match &self.store_dirs {
            Some((_, d)) => Ok(d.join(name)),
            None => crate::token_discovery::dev_file(name),
        }
    }

    /// Challenge Core and check the answer; the key it proved it holds.
    async fn challenged(&self) -> Result<crate::attest::CoreKey> {
        let nonce = crate::attest::fresh_nonce()?;
        let answer = self.auth_challenge(&nonce).await?;
        crate::attest::check(&nonce, &answer)
    }

    /// The token to send, chosen once per connection (decision 109). With a
    /// `core-fingerprint` beside the token file, Core is challenged first: a
    /// match sends the machine-wide token, a mismatch the development token
    /// or nothing. Without one, no Core here is attested and the token goes
    /// as it always did. An explicit token waits for a good challenge too.
    async fn attested(&self) -> Result<Trust> {
        use crate::attest::{Attestation, AttestationRefused, TokenMode};
        let mut held = self.trust.lock().await;
        if let Some(t) = held.as_ref() {
            return Ok(t.clone());
        }
        let installed = match self.machine_path("core-fingerprint") {
            Ok(p) => crate::token_discovery::read_fingerprint(&p),
            Err(e) => {
                tracing::warn!("cannot locate core-fingerprint, treating this machine as unattested: {e:#}");
                None
            }
        };
        let Some(installed) = installed else {
            let t = Trust {
                token: self.token.clone(),
                attestation: Attestation { mode: TokenMode::Unattested, fingerprint: None, installed_fingerprint: None, matches: None, error: None },
            };
            *held = Some(t.clone());
            return Ok(t);
        };
        let key = self.challenged().await.map_err(|e| {
            anyhow::Error::new(AttestationRefused {
                core_fingerprint: None,
                installed_fingerprint: installed.clone(),
                message: format!("a core-fingerprint is installed, but Core did not pass its challenge, so no token was sent: {e:#}"),
            })
        })?;
        let matches = key.fingerprint == installed;
        let (token, mode) = if self.token_explicit {
            (self.token.clone(), TokenMode::Explicit)
        } else if matches {
            (self.token.clone(), TokenMode::Matched)
        } else {
            let path = self.dev_path(self.scope_file_name()).ok();
            match path.as_deref().and_then(crate::token_discovery::read_optional_token) {
                Some(t) => (t, TokenMode::Development),
                None => {
                    return Err(anyhow::Error::new(AttestationRefused {
                        message: format!(
                            "the Core answering has fingerprint {} but the installed Core's is {installed}, and there is no development token{}; no token was sent",
                            key.fingerprint,
                            path.map(|p| format!(" at {}", p.display())).unwrap_or_default()
                        ),
                        core_fingerprint: Some(key.fingerprint),
                        installed_fingerprint: installed,
                    }))
                }
            }
        };
        let t = Trust {
            token,
            attestation: Attestation { mode, fingerprint: Some(key.fingerprint), installed_fingerprint: Some(installed), matches: Some(matches), error: None },
        };
        *held = Some(t.clone());
        Ok(t)
    }

    fn scope_file_name(&self) -> &'static str {
        match self.scope {
            TokenScope::Agent => "token",
            TokenScope::Person => "person-token",
        }
    }

    /// Which token this client sends and the fingerprint of the Core it
    /// reaches, for `status`. With no `core-fingerprint` nothing is challenged, so
    /// no fingerprint is shown.
    pub async fn attestation(&self) -> crate::attest::Attestation {
        use crate::attest::{Attestation, AttestationRefused, TokenMode};
        match self.attested().await {
            Ok(t) => t.attestation,
            Err(e) => {
                let refused = e.downcast_ref::<AttestationRefused>();
                Attestation {
                    mode: TokenMode::Refused,
                    matches: refused.and_then(|r| r.core_fingerprint.as_ref().map(|c| *c == r.installed_fingerprint)),
                    fingerprint: refused.and_then(|r| r.core_fingerprint.clone()),
                    installed_fingerprint: refused.map(|r| r.installed_fingerprint.clone()),
                    error: Some(format!("{e:#}")),
                }
            }
        }
    }

    /// `POST /auth/challenge` (`embarch-core` decision 110): the one route that
    /// takes **no token**, so none is sent: its point is to learn which Core
    /// answers before a token goes to it. The answer is unchecked here; see
    /// `crate::attest` for the frame and signature check.
    pub async fn auth_challenge(&self, nonce: &str) -> Result<ChallengeAnswer> {
        let url = format!("{}/auth/challenge", self.base_url().await?);
        let request = self.client.post(url).json(&serde_json::json!({ "nonce": nonce }));
        let response = self.dispatch_with(request, Some(self.status_timeout), false).await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_else(|_| "<no response body>".to_string());
            return Err(anyhow!("embarch-core returned {status}: {body}"));
        }
        response.json::<ChallengeAnswer>().await.context("failed to parse embarch-core's challenge answer as JSON")
    }

    pub async fn status(&self) -> Result<StatusResponse> {
        let url = format!("{}/status", self.base_url().await?);
        self.send(self.client.get(url), self.status_timeout).await
    }

    /// `firmware_path` is always a path *this process* can read — the
    /// WSL2-local artifact path, or a CLI `--firmware-path` override, never
    /// a UNC form the caller computed for Core. What gets sent to Core
    /// depends on the resolved topology (decision 15's 2026-08-18
    /// finding): `Local` (same machine, or a declared dev-workflow address)
    /// sends the path as JSON, unchanged from before this decision — Core
    /// can just open it. `WslHost`/`Remote` — Core running natively on the
    /// Windows host of this WSL2 guest, or on a genuinely separate machine
    /// — reads the file here and uploads its bytes as `multipart/form-data`
    /// instead, since a Core running as an installed Windows service (as
    /// opposed to a foreground `run`) has no access to this process's
    /// `\\wsl.localhost` share at all — confirmed by direct A/B test, not
    /// assumed. This is strictly more general than the UNC-path mechanism it
    /// replaces for these classes: it works identically whether Core is
    /// foreground or an installed service, so callers no longer need to
    /// compute or send a `firmware_path_for_core`-style UNC form at all.
    /// `base_address` (`embarch-core` decision 18) is only
    /// meaningful for `format = "bin"` — silently ignored by Core otherwise,
    /// same posture that decision's own text documents at Core's single call
    /// site, so a caller that always passes the same value regardless of
    /// format doesn't have to special-case it here either.
    ///
    /// `erase` requests a full chip erase before writing (`west flash
    /// --erase`), rather than erasing only the sectors the image covers.
    /// Threaded through both transports — the JSON body and the multipart
    /// upload — since a WSL-host Core takes the latter, and an erase that
    /// silently applied on one path but not the other would be worse than
    /// not offering it.
    ///
    /// `probe_serial` (`embarch-core` decision 9) disambiguates
    /// which attached debug probe to use when more than one is present —
    /// designed there well ahead of a real second probe existing, and never
    /// actually threaded through from this side until dev-bench's own
    /// flashing pipeline made that real: `open_first_probe()` picking
    /// whichever probe happens to enumerate first is a real, reproducible
    /// failure ("interface Jtag must be selected... currently using
    /// interface Swd") the moment a DUT's probe and dev-bench's own probe
    /// are both plugged in and this is omitted.
    pub async fn flash(
        &self,
        chip: &str,
        firmware_path: &str,
        format: &str,
        base_address: Option<&str>,
        probe_serial: Option<&str>,
        erase: bool,
    ) -> Result<FlashResponse> {
        let url = format!("{}/flash", self.base_url().await?);
        let manifest = manifest_beside(firmware_path);
        if let Some(manifest) = manifest.as_deref() {
            tracing::debug!(
                manifest = %manifest.display(),
                "an outpost manifest sits beside this artifact; sending it with the flash"
            );
        }

        match self.topology_class().await? {
            TopologyClass::Local => {
                let manifest_path = manifest.as_deref().and_then(Path::to_str);
                let body = FlashRequest {
                    chip,
                    firmware_path,
                    format,
                    base_address,
                    probe_serial,
                    erase,
                    manifest_path,
                };
                self.send(self.client.post(url).json(&body), self.flash_timeout)
                    .await
            }
            TopologyClass::WslHost | TopologyClass::Remote => {
                let path = Path::new(firmware_path);
                let bytes = tokio::fs::read(path).await.with_context(|| {
                    format!("failed to read firmware artifact at {}", path.display())
                })?;
                let file_name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("firmware.bin")
                    .to_string();
                let mut form = reqwest::multipart::Form::new()
                    .text("chip", chip.to_string())
                    .text("format", format.to_string());
                if let Some(base_address) = base_address {
                    form = form.text("base_address", base_address.to_string());
                }
                if let Some(probe_serial) = probe_serial {
                    form = form.text("probe_serial", probe_serial.to_string());
                }
                if erase {
                    form = form.text("erase", "true");
                }
                // Uploaded as bytes for the same reason the artifact is: a
                // `WslHost`/`Remote` Core cannot open a path on this side.
                if let Some(manifest) = manifest.as_deref() {
                    let json = tokio::fs::read_to_string(manifest).await.with_context(|| {
                        format!("failed to read the outpost manifest at {}", manifest.display())
                    })?;
                    form = form.text("manifest", json);
                }
                let form = form.part(
                    "firmware",
                    reqwest::multipart::Part::bytes(bytes).file_name(file_name),
                );
                self.send(self.client.post(url).multipart(form), self.flash_timeout)
                    .await
            }
        }
    }

    /// `POST /bootload` — the signed image at `image_path` into the DUT's
    /// MCUboot serial-recovery bootloader (`embarch-core` decision 77).
    ///
    /// **Always uploaded as bytes**, whatever the topology: Core's route is
    /// multipart only, and a signed image is small enough that a path-only
    /// branch would be a second shape kept in step for no gain.
    pub async fn bootload(&self, image_path: &Path, options: &BootloadOptions) -> Result<BootloadResponse> {
        let url = format!("{}/bootload", self.base_url().await?);
        let bytes = tokio::fs::read(image_path)
            .await
            .with_context(|| format!("failed to read the signed image at {}", image_path.display()))?;
        let file_name = image_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("zephyr.signed.bin")
            .to_string();
        let mut form = reqwest::multipart::Form::new();
        if let Some(command) = &options.entry_command {
            form = form.text("entry_command", command.clone());
        }
        if let Some(ending) = &options.entry_line_ending {
            form = form.text("entry_line_ending", ending.clone());
        }
        if let Some(size) = options.buffer_size {
            form = form.text("buffer_size", size.to_string());
        }
        let form = form.part("image", reqwest::multipart::Part::bytes(bytes).file_name(file_name));

        let response = self
            .dispatch(self.client.post(url).multipart(form), Some(self.bootload_timeout))
            .await?;
        let status = response.status();
        if status.is_success() {
            return response
                .json()
                .await
                .context("failed to parse embarch-core's bootload response as JSON");
        }
        let body = response.text().await.unwrap_or_default();
        Err(bootload_route_missing(status, &body).unwrap_or_else(|| anyhow!("embarch-core returned {status}: {body}")))
    }

    /// `PUT /bootload/ports` — declares the DUT's application and bootloader
    /// USB identities (`embarch-core` decision 78, `embarch-topology`
    /// decision 36). Returns what Core stored. Reuses `status_timeout`: an
    /// enrollment-file write, no hardware touched.
    pub async fn declare_bootload_ports(&self, app: Option<&UsbPortId>, bootloader: &UsbPortId) -> Result<BootloadPorts> {
        let url = format!("{}/bootload/ports", self.base_url().await?);
        let body = DeclareBootloadPortsRequest { app, bootloader };
        let response = self
            .dispatch(self.client.put(url).json(&body), Some(self.status_timeout))
            .await?;
        let status = response.status();
        if status.is_success() {
            return response.json().await.context("failed to parse embarch-core's response as JSON");
        }
        let body = response.text().await.unwrap_or_default();
        Err(bootload_route_missing(status, &body).unwrap_or_else(|| anyhow!("embarch-core returned {status}: {body}")))
    }

    /// `GET /bootload/ports`. `Ok(None)` when nothing is declared — the
    /// normal state of a DUT nobody has bootloaded.
    pub async fn bootload_ports(&self) -> Result<Option<BootloadPorts>> {
        let url = format!("{}/bootload/ports", self.base_url().await?);
        let response = self.dispatch(self.client.get(url), Some(self.status_timeout)).await?;
        let status = response.status();
        if status.is_success() {
            return response.json().await.context("failed to parse embarch-core's response as JSON").map(Some);
        }
        let body = response.text().await.unwrap_or_default();
        if let Some(missing) = bootload_route_missing(status, &body) {
            return Err(missing);
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Err(anyhow!("embarch-core returned {status}: {body}"))
    }

    /// `DELETE /bootload/ports`. `Ok(false)` when nothing was declared, the
    /// same distinction [`CoreClient::remove_signal`] keeps.
    /// `PUT /instruments` — declares a bench instrument, or replaces the one
    /// of the same name (`embarch-core` decision 104, `embarch-topology`
    /// decision 49). Returns what Core stored. Reuses `status_timeout`: an
    /// enrollment-file write, no hardware touched.
    pub async fn declare_instrument(&self, inst: &Instrument) -> Result<Instrument> {
        let url = format!("{}/instruments", self.base_url().await?);
        let response = self.dispatch(self.client.put(url).json(inst), Some(self.status_timeout)).await?;
        let status = response.status();
        if status.is_success() {
            return response.json().await.context("failed to parse embarch-core's response as JSON");
        }
        let body = response.text().await.unwrap_or_default();
        Err(instrument_route_missing(status, &body).unwrap_or_else(|| anyhow!("embarch-core returned {status}: {body}")))
    }

    /// `GET /instruments` — every declared instrument; empty when none are.
    pub async fn instruments(&self) -> Result<Vec<Instrument>> {
        let url = format!("{}/instruments", self.base_url().await?);
        let response = self.dispatch(self.client.get(url), Some(self.status_timeout)).await?;
        let status = response.status();
        if status.is_success() {
            return response.json().await.context("failed to parse embarch-core's response as JSON");
        }
        let body = response.text().await.unwrap_or_default();
        Err(instrument_route_missing(status, &body).unwrap_or_else(|| anyhow!("embarch-core returned {status}: {body}")))
    }

    /// `DELETE /instruments/{name}`. `Ok(false)` when nothing was declared
    /// under it, the distinction [`CoreClient::remove_signal`] keeps.
    pub async fn remove_instrument(&self, name: &str) -> Result<bool> {
        let url = format!("{}/instruments/{}", self.base_url().await?, urlencode(name));
        let response = self.dispatch(self.client.delete(url), Some(self.status_timeout)).await?;
        let status = response.status();
        if status.is_success() {
            return Ok(true);
        }
        let body = response.text().await.unwrap_or_default();
        if let Some(missing) = instrument_route_missing(status, &body) {
            return Err(missing);
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        Err(anyhow!("embarch-core returned {status}: {body}"))
    }

    pub async fn clear_bootload_ports(&self) -> Result<bool> {
        let url = format!("{}/bootload/ports", self.base_url().await?);
        let response = self.dispatch(self.client.delete(url), Some(self.status_timeout)).await?;
        let status = response.status();
        if status.is_success() {
            return Ok(true);
        }
        let body = response.text().await.unwrap_or_default();
        if let Some(missing) = bootload_route_missing(status, &body) {
            return Err(missing);
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        Err(anyhow!("embarch-core returned {status}: {body}"))
    }

    pub async fn reset(&self, chip: &str, probe_serial: Option<&str>) -> Result<ResetResponse> {
        let url = format!("{}/reset", self.base_url().await?);
        let body = ResetRequest { chip, probe_serial };
        self.send(self.client.post(url).json(&body), self.reset_timeout)
            .await
    }

    /// `embarch-core`'s `POST /probes/enroll` — the route that owns the
    /// mutation into the storage `embarch-topology` decision 14 moved into
    /// that crate (wrapped per
    /// decision 34) — records which physical
    /// board `role`'s probe is. `probe_serial` picks a specific attached
    /// probe when more than one is present (given, e.g. by a drag-and-drop
    /// UI that already knows exactly which card was dropped); omitted,
    /// Core falls back to its "exactly one attached" requirement. Reuses
    /// `reset_timeout`: like `reset`, this is one probe attach plus a
    /// couple of memory reads, not a multi-second flash.
    pub async fn enroll_probe(
        &self,
        role: &str,
        chip: &str,
        probe_serial: Option<&str>,
        name: Option<&str>,
    ) -> Result<EnrollProbeResponse> {
        let url = format!("{}/probes/enroll", self.base_url().await?);
        let body = EnrollProbeRequest { role, chip, probe_serial, name };
        self.send(self.client.post(url).json(&body), self.reset_timeout)
            .await
    }

    /// `embarch-core`'s `PUT /probes/enrolled/{role}/board` — declares
    /// which **board type** is in a role (`embarch-ui` decision 45), the
    /// half of a role that carries no identity claim and so opens no probe.
    /// Reuses `status_timeout`: an enrollment-file write on Core's side,
    /// the same posture as `set_dev_bench_link`.
    pub async fn set_role_board(
        &self,
        role: &str,
        board: &str,
        chip: &str,
    ) -> Result<EnrolledBoardResponse> {
        let url = format!("{}/probes/enrolled/{}/board", self.base_url().await?, urlencode(role));
        let body = serde_json::json!({ "board": board, "chip": chip });
        self.send(self.client.put(url).json(&body), self.status_timeout).await
    }

    /// `embarch-core`'s `DELETE /probes/enrolled/{role}` — retracts
    /// whatever board holds `role`, the counterpart enrolling went without
    /// until `embarch-ui` decision 44. Core opens no probe for it, so this
    /// reuses `status_timeout` rather than `reset_timeout`: it is an
    /// enrollment-file write, the same posture as `declare_signal` and
    /// `set_dev_bench_link`.
    ///
    /// `Ok(false)` is Core's deliberate `404` — nothing was enrolled under
    /// that role — relayed as an answer rather than an error, the same
    /// shape [`CoreClient::remove_signal`] carries, so a caller can say
    /// "there was nothing to retract" without parsing an error string.
    pub async fn unenroll_probe(&self, role: &str) -> Result<bool> {
        let url = format!("{}/probes/enrolled/{}", self.base_url().await?, urlencode(role));
        self.delete_enrollment(url).await
    }

    /// `embarch-core`'s `DELETE /probes/by-serial/{serial}` — retracts the
    /// board enrolled through probe `serial`, whatever role it holds: the
    /// only retraction a **bench board** has (`embarch-api` decision 84),
    /// since it holds no role to name it by. `Ok(false)` on Core's `404`,
    /// as [`Self::unenroll_probe`].
    pub async fn unenroll_probe_by_serial(&self, serial: &str) -> Result<bool> {
        let url = format!("{}/probes/by-serial/{}", self.base_url().await?, urlencode(serial));
        self.delete_enrollment(url).await
    }

    /// The `DELETE` both retractions share: `404` is `Ok(false)`, a success
    /// is `Ok(true)`, anything else is the error Core sent.
    async fn delete_enrollment(&self, url: String) -> Result<bool> {
        let response = self
            .dispatch(self.client.delete(url), Some(self.status_timeout))
            .await?;

        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if status.is_success() {
            return Ok(true);
        }
        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "<no response body>".to_string());
        Err(anyhow!("embarch-core returned {status}: {body}"))
    }

    /// `POST /validate` (`embarch-core` decision 28) — the
    /// explicit, non-destructive counterpart to the live re-check
    /// `flash`/`reset`/`run_study` already run mid-attach: same underlying
    /// `embarch_topology::hardware::validate_role` call, callable on its own
    /// at any time. Reuses `reset_timeout`, same reasoning as `enroll_probe`
    /// above: one probe attach plus a couple of memory reads, not a
    /// multi-second flash.
    pub async fn validate(&self, role: &str) -> Result<ValidateResponse> {
        self.validate_board(Board::Role(role)).await
    }

    /// [`Self::validate`] on a board named by role or by probe serial
    /// (`embarch-api` decision 95). A Core older than `embarch-core` decision
    /// 103 refuses a body with no `role`, so the by-probe form fails loudly there.
    pub async fn validate_board(&self, board: Board<'_>) -> Result<ValidateResponse> {
        let url = format!("{}/validate", self.base_url().await?);
        let response = self
            .dispatch(
                self.client.post(url).json(&ValidateRequest { role: board.role(), probe_serial: board.probe_serial() }),
                Some(self.reset_timeout),
            )
            .await?;

        let status = response.status();
        if status.is_success() {
            return response
                .json::<ValidateResponse>()
                .await
                .context("failed to parse embarch-core's response as JSON");
        }

        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "<no response body>".to_string());

        if let Some(held) = lease_refusal(status, &body) {
            return Err(held);
        }
        if status == reqwest::StatusCode::CONFLICT || status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
            return match serde_json::from_str::<TopologyMismatchBody>(&body) {
                Ok(m) => Err(anyhow::Error::new(TopologyMismatchError::from(m))),
                Err(_) => Err(anyhow!(
                    "embarch-core returned {status} (a topology mismatch or an unattached \
                     probe), but its response body didn't parse as expected: {body}"
                )),
            };
        }

        if status == reqwest::StatusCode::NOT_FOUND {
            // Core's 404 body is already a complete, human-readable message
            // (`embarch-topology::hardware::NotEnrolled`'s own `Display`) —
            // relayed verbatim rather than wrapped in more prose.
            return Err(anyhow!("{body}"));
        }

        Err(anyhow!("embarch-core returned {status}: {body}"))
    }

    /// `GET /alerts` (`embarch-core` decision 28) — recent
    /// topology-mismatch alerts from Core's durable log
    /// (`embarch_topology::hardware::recent_alerts`). Reuses
    /// `status_timeout`: a pure local-file read on Core's side, no hardware
    /// touched.
    pub async fn alerts(&self, limit: usize) -> Result<Vec<AlertResponse>> {
        let url = format!("{}/alerts", self.base_url().await?);
        let request = self.client.get(url).query(&[("limit", limit.to_string())]);
        self.send(request, self.status_timeout).await
    }

    /// `embarch-core`'s `GET /probes/enrolled` — every
    /// currently enrolled board. Reuses `status_timeout`: a pure read
    /// of the storage `embarch-topology` decision 14 moved into that crate,
    /// served from Core's side, no hardware
    /// touched — same posture as `alerts` above.
    pub async fn list_enrolled(&self) -> Result<Vec<EnrolledBoardResponse>> {
        let url = format!("{}/probes/enrolled", self.base_url().await?);
        self.send(self.client.get(url), self.status_timeout).await
    }

    /// `GET /dev-bench/port` (`embarch-core` spec.md) — which
    /// serial port `embarch-dev-bench` is on right now, if any. Core's own
    /// `404` for "no port matches" is an expected state (bench unplugged),
    /// not a Core failure, so it's surfaced as `Ok(None)` rather than an
    /// error — a caller that wants to render "not connected" doesn't need
    /// to match on an error string to do it.
    pub async fn dev_bench_port(&self) -> Result<Option<DevBenchPortResponse>> {
        let url = format!("{}/dev-bench/port", self.base_url().await?);
        let response = self
            .dispatch(self.client.get(url), Some(self.status_timeout))
            .await?;

        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status.is_success() {
            return response
                .json::<DevBenchPortResponse>()
                .await
                .map(Some)
                .context("failed to parse embarch-core's response as JSON");
        }

        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "<no response body>".to_string());
        Err(anyhow!("embarch-core returned {status}: {body}"))
    }

    /// `GET /logs/recent` (`embarch-core` spec.md, `embarch-ui` decision 7)
    /// — the tail of Core's own current daily log file.
    /// Reuses `status_timeout`: a pure local-file read on Core's side, no
    /// hardware touched. `embarch-ui`'s own Debug tab is the first caller —
    /// never a direct filesystem read of Core's logfile, since Core can run
    /// on a different machine (the whole reason `embarch-topology` exists).
    pub async fn logs_recent(&self, tail: usize) -> Result<Vec<String>> {
        let url = format!("{}/logs/recent", self.base_url().await?);
        let request = self.client.get(url).query(&[("tail", tail.to_string())]);
        let response: LogsRecentResponse = self.send(request, self.status_timeout).await?;
        Ok(response.lines)
    }

    pub async fn serial_log(
        &self,
        port: &str,
        baud: u32,
        duration_ms: u64,
    ) -> Result<SerialLogResponse> {
        let url = format!("{}/serial-log", self.base_url().await?);
        let request = self
            .client
            .get(url)
            .query(&[("port", port), ("baud", &baud.to_string()), ("duration_ms", &duration_ms.to_string())]);
        self.send(request, self.serial_timeout).await
    }

    /// `GET /serial-log?signal=<name>` (`embarch-api` decision 94): Core
    /// resolves the declared signal's USB serial to the port's current name
    /// and reads at the signal's baud, waiting up to `port_wait_ms` for a
    /// re-enumerating port, exactly as `signal_exchange` does. `baud` is sent
    /// only when the caller gave one (an explicit override); otherwise the
    /// signal's own baud is Core's to use. This client never resolves a signal
    /// itself: one resolver, Core's.
    pub async fn serial_log_signal(
        &self,
        signal: &str,
        baud: Option<u32>,
        duration_ms: u64,
        port_wait_ms: Option<u64>,
    ) -> Result<SerialLogResponse> {
        let url = format!("{}/serial-log", self.base_url().await?);
        let mut q: Vec<(&str, String)> = vec![("signal", signal.to_string()), ("duration_ms", duration_ms.to_string())];
        if let Some(b) = baud {
            q.push(("baud", b.to_string()));
        }
        if let Some(w) = port_wait_ms {
            q.push(("port_wait_ms", w.to_string()));
        }
        let request = self.client.get(url).query(&q);
        self.send(request, self.serial_timeout).await
    }

    /// Resolve a Zephyr SoC name to a probe-rs chip target string via
    /// Core's `POST /resolve-chip` (`embarch-core` decision 8) —
    /// used by a `discovery = "zephyr-west"` project's per-call target
    /// resolution (`resolve.rs`, decision 12), since Core
    /// owns the one copy of this mapping. Reuses `status_timeout`: this is
    /// as quick a call as `/status`, no hardware touched on either end.
    pub async fn resolve_chip(&self, soc: &str) -> Result<String> {
        let url = format!("{}/resolve-chip", self.base_url().await?);
        let body = ResolveChipRequest { soc };
        let resp: ResolveChipResponse = self
            .send(self.client.post(url).json(&body), self.status_timeout)
            .await?;
        Ok(resp.chip)
    }

    /// Submit a `Study` for Core to run against whatever DUT is connected
    /// through its one dev-bench serial link (this repo's `spec.md` —
    /// no `project` param, unlike `build`/`flash`, since a study isn't
    /// tied to one of this file's configured projects). Async: a `200`
    /// means Core accepted the study and started it, not that it finished
    /// — poll `get_study_status` for progress.
    ///
    /// Callers must have already recomputed `study.steps_crc` via
    /// `embarch_study_designer::steps_crc` before calling this — this
    /// method sends `study` exactly as given, it does not recompute
    /// anything itself.
    /// Submits a `Study`, **after** confirming Core agrees about
    /// `embarch-study-designer`'s host type schema
    /// (`embarch-study-designer` decision 12 and its
    /// 2026-08-25 amendment).
    ///
    /// The check lives here rather than at each caller because both the CLI
    /// and the MCP path submit through this one method, and a drift detector
    /// that only one of them runs is not a detector. `GET /status` is
    /// already this hop's connection-establishment check, so this is one
    /// extra cheap read immediately before the submit rather than a separate
    /// handshake.
    ///
    /// **A mismatch detector, not a negotiator** — there is no fallback to
    /// an older shape, matching the suite's standing posture. A Core serving
    /// no version at all is reported as a mismatch too, not waved through:
    /// it is a Core built before this field existed, which is precisely the
    /// drift the field was added to catch.
    ///
    /// `run` carries the two things that deliberately cannot ride inside the
    /// `Study` body — see [`StudyRunOptions`]. Passing
    /// `&StudyRunOptions::default()` is the pre-item-2 behavior exactly, and
    /// produces a byte-identical request.
    pub async fn post_study(
        &self,
        study: &Study,
        run: &StudyRunOptions,
    ) -> Result<PostStudyResponse> {
        self.post_study_claiming(study, run, &BuildClaims::default()).await
    }

    /// [`CoreClient::post_study`] that also tells Core what it knows about the
    /// build (see [`BuildClaims`]). With `BuildClaims::default()` the request
    /// is byte-identical to `post_study`'s.
    pub async fn post_study_claiming(
        &self,
        study: &Study,
        run: &StudyRunOptions,
        build: &BuildClaims,
    ) -> Result<PostStudyResponse> {
        let core_version = self.status().await?.host_type_schema_version;
        if core_version != Some(embarch_study_designer::HOST_TYPE_SCHEMA_VERSION) {
            return Err(anyhow::Error::new(SchemaVersionMismatch {
                api_version: embarch_study_designer::HOST_TYPE_SCHEMA_VERSION,
                core_version,
            }));
        }

        let url = format!("{}/study{}", self.base_url().await?, run.query_suffix(build));
        let response = self
            .dispatch(self.client.post(url).json(study), Some(self.study_timeout))
            .await?;

        let status = response.status();
        if status.is_success() {
            return response
                .json::<PostStudyResponse>()
                .await
                .context("failed to parse embarch-core's response as JSON");
        }

        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "<no response body>".to_string());

        if let Some(held) = lease_refusal(status, &body) {
            return Err(held);
        }
        if status == reqwest::StatusCode::CONFLICT {
            return match serde_json::from_str::<StudyConflictBody>(&body) {
                Ok(conflict) => Err(anyhow::Error::new(StudyConflictError {
                    study_id: conflict.study_id,
                })),
                Err(_) => Err(anyhow!(
                    "embarch-core returned 409 Conflict (a study is already in-flight), \
                     but its response body didn't name a study_id: {body}"
                )),
            };
        }

        Err(anyhow!(Self::format_study_error(status, &body)))
    }

    /// Poll a submitted study's status via `GET /study/{study_id}`.
    pub async fn get_study_status(&self, study_id: &str) -> Result<StudyStatusResponse> {
        let url = format!("{}/study/{study_id}", self.base_url().await?);
        let response = self
            .dispatch(self.client.get(url), Some(self.study_timeout))
            .await?;

        let status = response.status();
        if status.is_success() {
            let body: serde_json::Value = response
                .json()
                .await
                .context("failed to parse embarch-core's response as JSON")?;
            return study_status_from_json(body);
        }

        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "<no response body>".to_string());

        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(anyhow::Error::new(UnknownStudyError {
                study_id: study_id.to_string(),
            }));
        }

        Err(anyhow!(Self::format_study_error(status, &body)))
    }

    /// `GET /study/{study_id}/measurements` — a finished run's own
    /// `measurements.json`, byte for byte as Core wrote it, before any
    /// publish. Core's four refusals come back as a [`MeasurementsRefusal`]
    /// inside the error, so a caller can tell them apart by name.
    pub async fn get_study_measurements(&self, study_id: &str) -> Result<Bytes> {
        let url = format!("{}/study/{study_id}/measurements", self.base_url().await?);
        let response = self.dispatch(self.client.get(url), Some(self.study_timeout)).await?;
        let status = response.status();
        if status.is_success() {
            return response.bytes().await.context("failed to read embarch-core's response body");
        }
        let body = response.text().await.unwrap_or_else(|_| "<no response body>".to_string());
        match MeasurementsRefusal::from_status(status, study_id, &body) {
            Some(refusal) => Err(anyhow::Error::new(refusal)),
            None => Err(anyhow!(Self::format_study_error(status, &body))),
        }
    }

    /// `POST /host-studies` — a study Core runs itself, with no dev bench
    /// (`embarch-core` decisions 95, 105). Same schema gate as
    /// [`CoreClient::post_study`]: `HostStudy` is a study-designer host type.
    pub async fn post_host_study(&self, study: &embarch_study_designer::HostStudy) -> Result<PostStudyResponse> {
        self.post_host_study_claiming(study, &BuildClaims::default()).await
    }

    /// [`CoreClient::post_host_study`] that also tells Core what it knows
    /// about the build (see [`BuildClaims`]).
    pub async fn post_host_study_claiming(
        &self,
        study: &embarch_study_designer::HostStudy,
        build: &BuildClaims,
    ) -> Result<PostStudyResponse> {
        let core_version = self.status().await?.host_type_schema_version;
        if core_version != Some(embarch_study_designer::HOST_TYPE_SCHEMA_VERSION) {
            return Err(anyhow::Error::new(SchemaVersionMismatch {
                api_version: embarch_study_designer::HOST_TYPE_SCHEMA_VERSION,
                core_version,
            }));
        }
        let url = format!("{}/host-studies{}", self.base_url().await?, join_query(build.query_pairs()));
        let response = self.dispatch(self.client.post(url).json(study), Some(self.study_timeout)).await?;
        let status = response.status();
        if status.is_success() {
            return response.json::<PostStudyResponse>().await.context("failed to parse embarch-core's response as JSON");
        }
        let body = response.text().await.unwrap_or_else(|_| "<no response body>".to_string());
        if let Some(held) = lease_refusal(status, &body) {
            return Err(held);
        }
        if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::METHOD_NOT_ALLOWED {
            return Err(anyhow!(
                "embarch-core returned {status} for POST /host-studies: it predates host-run studies (embarch-core decision 95); update Core"
            ));
        }
        Err(anyhow!(Self::format_study_error(status, &body)))
    }

    /// `POST /study/{id}/prompt` — relay a person's answer to a host study's
    /// pending `Prompt` (`embarch-core` decision 105). A `409` (the prompt is
    /// not the one waiting, was already answered, or nothing waits) comes back
    /// as Core's own text.
    pub async fn answer_prompt(&self, study_id: &str, req: &PromptAnswerRequest) -> Result<PromptAnswered> {
        let url = format!("{}/study/{}/prompt", self.base_url().await?, urlencode(study_id));
        let response = self.dispatch(self.client.post(url).json(req), Some(self.status_timeout)).await?;
        let status = response.status();
        if status.is_success() {
            return response.json::<PromptAnswered>().await.context("failed to parse embarch-core's response as JSON");
        }
        let body = response.text().await.unwrap_or_else(|_| "<no response body>".to_string());
        if status == reqwest::StatusCode::NOT_FOUND && body.contains(study_id) {
            return Err(anyhow::Error::new(UnknownStudyError { study_id: study_id.to_string() }));
        }
        if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::METHOD_NOT_ALLOWED {
            return Err(anyhow!(
                "embarch-core returned {status} for POST /study/{{id}}/prompt: it predates prompts (embarch-core decision 105); update Core"
            ));
        }
        Err(anyhow!("embarch-core returned {status}: {body}"))
    }

    /// `POST /study/{id}/cancel` — ask the running study, host or device, to
    /// stop (`embarch-core` decision 128). `202` at once; the run ends later.
    /// A `409` (not running) or `404` (unknown id) comes back as Core's text.
    pub async fn cancel_study(&self, study_id: &str) -> Result<StudyCancelled> {
        let url = format!("{}/study/{}/cancel", self.base_url().await?, urlencode(study_id));
        let response = self.dispatch(self.client.post(url), Some(self.status_timeout)).await?;
        let status = response.status();
        let body = response.text().await.unwrap_or_else(|_| "<no response body>".to_string());
        if let Some(held) = lease_refusal(status, &body) {
            return Err(held);
        }
        if status.is_success() {
            return serde_json::from_str::<StudyCancelled>(&body).context("failed to parse embarch-core's response as JSON");
        }
        Err(anyhow!("embarch-core returned {status}: {body}"))
    }

    /// Shared by every "fetch a study's captured bytes" call — since the three
    /// fixed-channel aliases were retired, that is
    /// [`CoreClient::get_study_stream`] alone. `GET /study/{study_id}/<endpoint>`
    /// returning a raw body; kept split out because the endpoint and the
    /// meaning of a `404` are the only things that ever varied.
    ///
    /// Deliberately **not** a "looks like CSV" branch anywhere: what a tap's
    /// bytes mean is its declared `StreamEncoding` and nothing else
    /// (`embarch-study-designer` decision 39), and Core has
    /// already applied that declaration by the time these bytes are served.
    async fn get_study_csv(&self, endpoint: &str, study_id: &str, not_found: &str) -> Result<Bytes> {
        let url = format!("{}/study/{study_id}/{endpoint}", self.base_url().await?);
        let response = self
            .dispatch(self.client.get(url), Some(self.study_timeout))
            .await?;

        let status = response.status();
        if status.is_success() {
            return response
                .bytes()
                .await
                .context("failed to read embarch-core's response body");
        }

        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "<no response body>".to_string());
        // Core's 404 body says which case applies (undeclared tap, listing the
        // declared ones; no captured streams; a tap that captured nothing), so
        // it is kept. `not_found` is only the fallback for an empty body.
        if status == reqwest::StatusCode::NOT_FOUND && body.trim().is_empty() {
            return Err(anyhow!("{not_found} (study_id: {study_id})"));
        }
        Err(anyhow!(Self::format_study_error(status, &body)))
    }

    /// `GET /study/{study_id}/stream/{name}` (`embarch-core` decision 30)
    /// — one declared stream tap's capture, as bytes.
    ///
    /// **This replaced three fixed-channel calls** —
    /// `get_study_power_data`/`get_study_waveform_data`/`get_study_gatt_data`
    /// over `/power-data`, `/waveform-data` and `/gatt-data` — which were kept
    /// as aliases for one release and are now retired. They could not report a
    /// truncated capture, which is why [`CoreClient::study_streams`] exists;
    /// call that to learn a study's tap names rather than guessing one.
    ///
    /// `raw` picks the byte-for-byte `.bin` over the tap's rendered file.
    /// Rendered is the default *when the tap's declared `StreamEncoding` has
    /// a rendering*; a `Raw` or `OutpostTrace` tap has none and serves its
    /// raw bytes either way. Nothing here inspects the bytes to decide —
    /// Core resolved the tap's declared encoding through the study's own
    /// `streams/index.json` before serving anything.
    ///
    /// A `404` covers two expected outcomes and says which: the study
    /// declared no tap by that name (Core's body lists the ones it did), or
    /// that tap captured nothing. Use
    /// [`CoreClient::get_study_status`]'s `result.streams` to see what a
    /// completed study actually captured rather than guessing a name.
    pub async fn get_study_stream(&self, study_id: &str, name: &str, raw: bool) -> Result<Bytes> {
        let endpoint = if raw {
            format!("stream/{}?raw=1", urlencode(name))
        } else {
            format!("stream/{}", urlencode(name))
        };
        self.get_study_csv(
            &endpoint,
            study_id,
            &format!("no capture served for stream tap '{name}'"),
        )
        .await
    }

    /// `GET /study/{study_id}/stream/{name}/arrivals` — one tap's **arrival
    /// sidecar**: embarch-core's own receipt times for the bytes of a capture
    /// that carries none of its own.
    ///
    /// Two encodings have one, each keyed by the only coordinate its bytes
    /// have: an `OutpostTrace` tap by **frame index**
    /// (`frame_index,rx_utc_ms,frame_bytes`), which Core already joins into
    /// the rendered CSV itself; and a `Text` tap by **byte offset**
    /// (`byte_offset,core_rx_utc_ms,bytes`), which has no rendered CSV to join
    /// it into — a console's raw file *is* its rendering. The second is what
    /// makes a console placeable on a shared axis after the run, instead of
    /// bytes with no times at all.
    ///
    /// A `404` covers three expected outcomes and Core's body says which: no
    /// such tap, a tap whose encoding keeps no sidecar, or a tap that captured
    /// nothing.
    pub async fn get_study_stream_arrivals(&self, study_id: &str, name: &str) -> Result<Bytes> {
        self.get_study_csv(
            &format!("stream/{}/arrivals", urlencode(name)),
            study_id,
            &format!("no arrival stamps served for stream tap '{name}'"),
        )
        .await
    }

    /// `GET /study/{study_id}/stream/{name}/load` (`embarch-core` decision
    /// 62) — an `OutpostTrace` tap's load
    /// repartition: per-subject load shares and the coverage line, computed
    /// once on Core rather than re-implemented here (suite decision 4,
    /// `../../embarch-doc/suite/decisions.md`). This is the property that
    /// decision closes: an agent reaching the same answer a human already
    /// gets through `embarch-ui`'s Trace tab, without a second
    /// implementation of the timeline arithmetic on this side of the wire.
    ///
    /// A sibling of [`CoreClient::get_study_stream`], not a variant of it —
    /// `?raw=1` already picks between two *files* the byte route serves,
    /// while this is a computed result over the rendered one and gets its
    /// own path segment rather than a second, unrelated meaning on the same
    /// query string.
    ///
    /// Three refusals, and callers must relay each rather than smooth it
    /// into an empty answer: a `400` names the tap's real encoding when it
    /// isn't `OutpostTrace` — there is no timeline to repartition in a
    /// `Samples`/`GattTranscript`/`Raw`/`Text` tap; a `404` covers "no such
    /// tap" and "declared but not rendered yet", the same two cases
    /// [`CoreClient::get_study_stream`]'s own `404` covers; a `422` means
    /// the rendered CSV's column list didn't match this build's
    /// `outpost::csv_header()` (`embarch-ui` decision 10 (trace)'s pin,
    /// carried across deliberately — reversals row 86 is why) and is a real
    /// refusal, not a capture that happened to be empty.
    pub async fn get_study_load(&self, study_id: &str, name: &str) -> Result<LoadAnswer> {
        let url = format!(
            "{}/study/{study_id}/stream/{}/load",
            self.base_url().await?,
            urlencode(name)
        );
        let response = self
            .dispatch(self.client.get(url), Some(self.study_timeout))
            .await?;

        let status = response.status();
        if status.is_success() {
            return response
                .json::<LoadAnswer>()
                .await
                .context("failed to parse embarch-core's response as JSON");
        }

        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "<no response body>".to_string());
        Err(anyhow!(Self::format_study_error(status, &body)))
    }

    /// `POST /signals` — declares (or re-declares) where a named DUT signal
    /// currently goes (`embarch-topology` decision 18).
    ///
    /// Idempotent by name, and that overwrite **is** the migration path the
    /// decision promises: moving the outpost from a `Direct` route onto
    /// dev-bench pins is one call, and no saved `Study` changes, because a
    /// study names the signal and never the carrier.
    ///
    /// Goes over HTTP rather than calling
    /// `embarch_topology::hardware::declare_signal` in-process for the same
    /// reason enrollment does: Core owns writes to that storage, and a write
    /// from elsewhere would bypass its `hw_lock` (`embarch-topology`
    /// decision 14) — and on this suite's real primary deployment a plain-user
    /// process cannot write the file at all.
    ///
    /// Reuses `status_timeout`: an enrollment-file write on Core's side, no
    /// hardware touched.
    pub async fn declare_signal(&self, link: &SignalLink) -> Result<()> {
        let url = format!("{}/signals", self.base_url().await?);
        self.send_no_content(self.client.post(url).json(link), self.status_timeout)
            .await?;
        // A Core older than `embarch-topology` decision 48 ignores
        // `origin_board` and stores the signal with an empty role, answering
        // 204 all the same. Read the row back so that is an error, not a
        // signal that silently leaves no board (`embarch-api` decision 95).
        if link.origin_board.is_some() {
            let stored = self.list_signals().await?.into_iter().find(|s| s.name == link.name);
            if stored.as_ref().and_then(|s| s.origin_board.as_ref()).is_none() {
                anyhow::bail!(
                    "Core stored signal '{}' without its board origin: this Core predates a signal \
                     leaving a bench board (embarch-topology decision 48) and kept an empty role; \
                     remove it (remove_signal) and upgrade Core",
                    link.name
                );
            }
        }
        Ok(())
    }

    /// `POST /definitions` — a proposed test, capability or hook for the engineer to
    /// confirm (`embarch-core` decision 133). `body` is `{kind, definition, study?,
    /// bench?, measured?}`; the answer is `{hash, kind, kept, checked, confirmation}`,
    /// `201` when new and `200` when already kept. A `422` is the crate's reason, one
    /// refusal per line, and comes back as the error text; nothing was kept.
    ///
    /// Reuses `status_timeout`: a file write on Core's side, no hardware touched.
    pub async fn post_definition(&self, body: &serde_json::Value) -> Result<serde_json::Value> {
        let url = format!("{}/definitions", self.base_url().await?);
        self.send(self.client.post(url).json(body), self.status_timeout).await
    }

    pub async fn definitions(&self, kind: Option<&str>) -> Result<serde_json::Value> {
        let url = format!("{}/definitions", self.base_url().await?);
        let mut query: Vec<(&str, &str)> = Vec::new();
        if let Some(k) = kind {
            query.push(("kind", k));
        }
        self.send(self.client.get(url).query(&query), self.status_timeout).await
    }

    /// `GET /definitions/{hash}` — a kept definition and its confirmation standing.
    pub async fn definition(&self, hash: &str) -> Result<serde_json::Value> {
        let url = format!("{}/definitions/{}", self.base_url().await?, urlencode(hash));
        self.send(self.client.get(url), self.status_timeout).await
    }

    /// `GET /suites` — the premade suites Core reads now, each with its tests' hashes.
    pub async fn suites(&self) -> Result<serde_json::Value> {
        let url = format!("{}/suites", self.base_url().await?);
        self.send(self.client.get(url), self.status_timeout).await
    }

    /// `GET /confirmations/pending` — what waits for the engineer's confirmation:
    /// `{pending: [{hash, kind, name}]}`, no card data and no nonce. Either token may list.
    pub async fn pending_confirmations(&self) -> Result<serde_json::Value> {
        let url = format!("{}/confirmations/pending", self.base_url().await?);
        self.send(self.client.get(url), self.status_timeout).await
    }

    /// `GET /confirmations/{hash}/card` — the card to show and, when the definition
    /// still waits, a one-use `nonce` with `expires_utc_ms`: `{card, confirmation,
    /// nonce, expires_utc_ms}`. Core refuses the agent's token `403`; the refusal
    /// comes back as the error text. Only the person's surface calls this.
    pub async fn confirmation_card(&self, hash: &str) -> Result<serde_json::Value> {
        let url = format!("{}/confirmations/{}/card", self.base_url().await?, urlencode(hash));
        self.send(self.client.get(url), self.status_timeout).await
    }

    /// `POST /confirmations` with `{hash, nonce, surface}` — the person's confirmation
    /// of exactly what the card showed. `surface` labels where they acted (`ui`,
    /// `cli`); Core records it and never trusts it. A refusal (`403` nonce unknown,
    /// spent, expired or for another card; `409` needs no confirmation; `404`) comes
    /// back as `embarch-core returned {status}: {body}`. The nonce is spent by the attempt.
    pub async fn confirm(&self, hash: &str, nonce: &str, surface: Option<&str>) -> Result<serde_json::Value> {
        let url = format!("{}/confirmations", self.base_url().await?);
        let mut body = serde_json::json!({ "hash": hash, "nonce": nonce });
        if let Some(surface) = surface {
            body["surface"] = serde_json::Value::from(surface);
        }
        self.send(self.client.post(url).json(&body), self.status_timeout).await
    }

    /// `PUT /units/{key}` with `{serial, board_revision}` — the person's declaration of a
    /// unit's serial and board revision (core decision 147). Core refuses the agent's token
    /// `403`; only the person's surface calls this.
    pub async fn declare_unit(&self, key: &str, serial: &str, board_revision: &str) -> Result<serde_json::Value> {
        let url = format!("{}/units/{}", self.base_url().await?, urlencode(key));
        let body = serde_json::json!({ "serial": serial, "board_revision": board_revision });
        self.send(self.client.put(url).json(&body), self.status_timeout).await
    }

    /// `PUT /person` with `{name}` — the person's declared name (core decision 147);
    /// the agent's token is refused `403`. Only the person's surface calls this.
    pub async fn declare_person(&self, name: &str) -> Result<serde_json::Value> {
        let url = format!("{}/person", self.base_url().await?);
        self.send(self.client.put(url).json(&serde_json::json!({ "name": name })), self.status_timeout).await
    }

    pub async fn statement(&self) -> Result<serde_json::Value> {
        let url = format!("{}/statement", self.base_url().await?);
        self.send(self.client.get(url), self.status_timeout).await
    }

    pub async fn statement_card(&self) -> Result<serde_json::Value> {
        let url = format!("{}/statement/card", self.base_url().await?);
        self.send(self.client.get(url), self.status_timeout).await
    }

    pub async fn put_statement(&self, agent_in_container: bool, nonce: &str) -> Result<serde_json::Value> {
        let url = format!("{}/statement", self.base_url().await?);
        self.send(self.client.put(url).json(&serde_json::json!({ "agent_in_container": agent_in_container, "nonce": nonce })), self.status_timeout).await
    }

    /// `PUT /call-log/quota` with `{quota_bytes}` (core decision 161): `{quota_bytes,
    /// previous_bytes, size_bytes}`; `400` for 0, `403` for the agent's token. Only the person's surface calls this.
    pub async fn set_call_log_quota(&self, quota_bytes: u64) -> Result<serde_json::Value> {
        let url = format!("{}/call-log/quota", self.base_url().await?);
        self.send(self.client.put(url).json(&serde_json::json!({ "quota_bytes": quota_bytes })), self.status_timeout).await
    }

    /// `GET /run-log` — `{verified, error, length, head, entries}`, `entries` the
    /// `{entry, hash}` lines in chain order (core decision 111). Either token may read it.
    pub async fn run_log(&self) -> Result<serde_json::Value> {
        let url = format!("{}/run-log", self.base_url().await?);
        self.send(self.client.get(url), self.status_timeout).await
    }

    /// `POST /manual-verdicts` with `{test_id, definition_hash, unit_key, verdict, reason,
    /// dut_image?, note?}` (core decision 147): a `manual_verdict` entry in the run log,
    /// answered `{entry, hash}`. Either token; the agent's is recorded `relayed: true`.
    pub async fn manual_verdict(&self, body: &serde_json::Value) -> Result<serde_json::Value> {
        let url = format!("{}/manual-verdicts", self.base_url().await?);
        self.send(self.client.post(url).json(body), self.status_timeout).await
    }

    /// `POST /test-runs` with `{run, plan, suite?, studies}` — prepares a Test run and
    /// starts nothing (core decision 134): Core re-expands `run.json` from its
    /// definitions and refuses one it does not reproduce. `201 {run_id, run_hash,
    /// lease_holder, duration_bound_ms}`; a refusal (`422` naming the first differing
    /// key, `409` the id is prepared, `400`) comes back as `embarch-core returned
    /// {status}: {body}`. The go is `test_run_go`, the person's.
    pub async fn prepare_test_run(&self, body: &serde_json::Value) -> Result<serde_json::Value> {
        let url = format!("{}/test-runs", self.base_url().await?);
        self.send(self.client.post(url).json(body), self.status_timeout).await
    }

    /// `GET /test-runs/{run_id}` — `{run_id, run_hash, state, bench, test, verdicts,
    /// waiting_prompt}`; either token may read it.
    pub async fn test_run_status(&self, run_id: &str) -> Result<serde_json::Value> {
        let url = format!("{}/test-runs/{}", self.base_url().await?, urlencode(run_id));
        self.send(self.client.get(url), self.status_timeout).await
    }

    /// Whether Core holds a prepared Test run of this id: `GET /test-runs/{run_id}`,
    /// `Ok(false)` for a `404`. How `publish` tells a Test run's id from a Study's.
    pub async fn is_test_run(&self, run_id: &str) -> Result<bool> {
        let url = format!("{}/test-runs/{}", self.base_url().await?, urlencode(run_id));
        let response = self.dispatch(self.client.get(url), Some(self.status_timeout)).await?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if status.is_success() {
            return Ok(true);
        }
        let body = response.text().await.unwrap_or_else(|_| "<no response body>".to_string());
        Err(anyhow!("embarch-core returned {status}: {body}"))
    }

    /// `POST /test-runs/{run_id}/report-data` (`embarch-core` decision 148): a Test
    /// run's `report-data.json` for the next revision, as [`CoreClient::report_data`]
    /// is a Study's.
    pub async fn test_report_data(&self, run_id: &str) -> Result<ReportDataResponse> {
        let url = format!("{}/test-runs/{}/report-data", self.base_url().await?, urlencode(run_id));
        self.send(self.client.post(url), self.study_timeout).await
    }

    /// `POST /test-runs/{run_id}/publish` (`embarch-core` decision 149): signs the
    /// manifest over every study run's files and the run's own. `files` are
    /// embarch-api's, listed and not vouched for.
    pub async fn test_publish(&self, run_id: &str, files: &[PublishFile]) -> Result<PublishResponse> {
        let url = format!("{}/test-runs/{}/publish", self.base_url().await?, urlencode(run_id));
        let body = serde_json::json!({ "files": files });
        self.send(self.client.post(url).json(&body), self.study_timeout).await
    }

    pub async fn test_restore_file(&self, run_id: &str, name: &str, bytes: &[u8]) -> Result<serde_json::Value> {
        let name = name.split('/').map(urlencode).collect::<Vec<_>>().join("/");
        let url = format!("{}/test-runs/{}/restore/{name}", self.base_url().await?, urlencode(run_id));
        self.send(self.client.put(url).body(bytes.to_vec()), self.study_timeout).await
    }

    /// `GET /test-runs/{run_id}/publish/{revision}/files/{name}` (`embarch-core`
    /// decision 150): one file of a Test run's revision, `Ok(None)` for a `404`.
    /// `name` may hold `/` (`studies/<id>/events.json`); each segment is encoded.
    pub async fn test_publish_file(&self, run_id: &str, revision: u64, name: &str) -> Result<Option<Bytes>> {
        let name = name.split('/').map(urlencode).collect::<Vec<_>>().join("/");
        let url = format!(
            "{}/test-runs/{}/publish/{revision}/files/{name}",
            self.base_url().await?,
            urlencode(run_id)
        );
        let response = self.dispatch(self.client.get(url), Some(self.study_timeout)).await?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status.is_success() {
            return response.bytes().await.map(Some).context("failed to read embarch-core's response body");
        }
        let body = response.text().await.unwrap_or_else(|_| "<no response body>".to_string());
        Err(anyhow!("embarch-core returned {status}: {body}"))
    }

    /// `GET /test-runs/{run_id}/card` — the go card rendered from Core's record of the
    /// run. `nonce` and `expires_utc_ms` come back `null` for the agent's token.
    pub async fn test_run_card(&self, run_id: &str) -> Result<serde_json::Value> {
        let url = format!("{}/test-runs/{}/card", self.base_url().await?, urlencode(run_id));
        self.send(self.client.get(url), self.status_timeout).await
    }

    /// `POST /test-runs/{run_id}/go` with `{run_id, run_hash, nonce}` — the person's go,
    /// of exactly what the card showed (core decision 135). The bearer is whichever token
    /// the client was built with; Core answers `403` to the agent's token, and a stale
    /// `run_hash` or a spent nonce is refused too. **No MCP tool or CLI verb may call
    /// this** — only the person's surface (the UI); `tests/run_test_cli.rs` fails if the
    /// agent's sources name it.
    pub async fn test_run_go(&self, run_id: &str, run_hash: &str, nonce: &str) -> Result<serde_json::Value> {
        let url = format!("{}/test-runs/{}/go", self.base_url().await?, urlencode(run_id));
        let body = serde_json::json!({ "run_id": run_id, "run_hash": run_hash, "nonce": nonce });
        self.send(self.client.post(url).json(&body), self.status_timeout).await
    }

    pub async fn discard_study(&self, study_id: &str) -> Result<serde_json::Value> {
        let url = format!("{}/study/{}/discard", self.base_url().await?, urlencode(study_id));
        self.send(self.client.post(url), self.status_timeout).await
    }

    pub async fn study_log(&self, study_id: &str) -> Result<serde_json::Value> {
        let url = format!("{}/study/{}/log", self.base_url().await?, urlencode(study_id));
        self.send(self.client.get(url), self.status_timeout).await
    }

    /// `POST /test-runs/{run_id}/resume` with `{run_id: new_run_id}` (`embarch-core` decision
    /// 153): prepares a new run of what the interrupted run `run_id` left pending and starts
    /// nothing. `201 {run_id, run_hash, resumes, lease_holder, duration_bound_ms, pending,
    /// kept}`; a refusal (`404`, `409` for a run not interrupted, already resumed, with nothing
    /// pending or an id in use, `400`) comes back as `embarch-core returned {status}: {body}`.
    /// Either token may call it; the new run's go is the person's, as any run's.
    pub async fn resume_test_run(&self, run_id: &str, new_run_id: &str) -> Result<serde_json::Value> {
        let url = format!("{}/test-runs/{}/resume", self.base_url().await?, urlencode(run_id));
        let body = serde_json::json!({ "run_id": new_run_id });
        self.send(self.client.post(url).json(&body), self.status_timeout).await
    }

    /// `GET /signals` — every declared signal link.
    ///
    /// An empty list is the normal starting state, not a failure: nothing has
    /// been wired yet, and a wire between two headers is invisible to software
    /// until someone says it is there.
    pub async fn list_signals(&self) -> Result<Vec<SignalLink>> {
        let url = format!("{}/signals", self.base_url().await?);
        self.send(self.client.get(url), self.status_timeout).await
    }

    /// `DELETE /signals/{name}` — un-declares a signal.
    ///
    /// `Ok(false)` when nothing was declared under that name, mirroring
    /// `embarch_topology::hardware::remove_signal`'s own distinction rather
    /// than flattening Core's `404` into an error: a caller retracting a row
    /// it thought existed wants to learn it did not, not to handle an error
    /// string.
    pub async fn remove_signal(&self, name: &str) -> Result<bool> {
        let url = format!("{}/signals/{}", self.base_url().await?, urlencode(name));
        let response = self
            .dispatch(self.client.delete(url), Some(self.status_timeout))
            .await?;

        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if status.is_success() {
            return Ok(true);
        }
        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "<no response body>".to_string());
        Err(anyhow!("embarch-core returned {status}: {body}"))
    }

    /// `POST /signals/{name}/exchange` — writes `write` to a declared
    /// `host-to-dut` or `bidirectional` signal and returns what came back,
    /// read until `until` appears or `timeout_ms` passes (`embarch-core`
    /// decision 79). Reuses `serial_timeout`: Core caps `timeout_ms` under
    /// it, for the same reason it caps `/serial-log`. `port_wait_ms` lets
    /// Core wait that long for a port that is gone (a CDC ACM console during
    /// its device's reset), and is added to the request's timeout.
    pub async fn signal_exchange(
        &self,
        name: &str,
        write: &str,
        until: Option<&str>,
        timeout_ms: Option<u64>,
        port_wait_ms: Option<u64>,
    ) -> Result<SignalExchangeResponse> {
        self.signal_exchange_with(name, write, until, timeout_ms, port_wait_ms, None).await
    }

    /// [`CoreClient::signal_exchange`] plus Core's `match_after_echo`:
    /// `None` sends nothing (Core's default, on, holds); `Some(false)` makes
    /// `until` match from the first byte, for a console with echo off.
    pub async fn signal_exchange_with(
        &self,
        name: &str,
        write: &str,
        until: Option<&str>,
        timeout_ms: Option<u64>,
        port_wait_ms: Option<u64>,
        match_after_echo: Option<bool>,
    ) -> Result<SignalExchangeResponse> {
        let url = format!("{}/signals/{}/exchange", self.base_url().await?, urlencode(name));
        let body = SignalExchangeRequest { write, until, timeout_ms, port_wait_ms, match_after_echo };
        // The port wait comes before the exchange's own deadline, so it adds to the request's.
        let timeout = self.serial_timeout + Duration::from_millis(port_wait_ms.unwrap_or(0));
        self.send(self.client.post(url).json(&body), timeout).await
    }

    /// `POST /signals/{name}/capture` — starts a background read of a direct
    /// signal's port and returns at once (`embarch-core` decision 92).
    /// Caps and defaults are Core's; an out-of-range value is Core's `400`,
    /// a capture already running is its `409` (named in the error text).
    /// Reuses `status_timeout`: the request returns in milliseconds.
    pub async fn signal_capture_start(
        &self,
        name: &str,
        max_s: Option<u64>,
        max_bytes: Option<u64>,
    ) -> Result<SignalCaptureResponse> {
        let url = format!("{}/signals/{}/capture", self.base_url().await?, urlencode(name));
        let body = SignalCaptureRequest { max_s, max_bytes, until_lease_end: None };
        self.send(self.client.post(url).json(&body), self.status_timeout).await
    }

    pub async fn signal_capture_start_until_lease_end(&self, name: &str, max_bytes: Option<u64>) -> Result<SignalCaptureResponse> {
        let url = format!("{}/signals/{}/capture", self.base_url().await?, urlencode(name));
        let body = SignalCaptureRequest { max_s: None, max_bytes, until_lease_end: Some(true) };
        let resp: SignalCaptureResponse = self.send(self.client.post(url).json(&body), self.status_timeout).await?;
        if resp.until_lease_end == Some(true) {
            return Ok(resp);
        }
        let stopped = self.signal_capture_stop(name, None, Some(0), Some(&resp.id)).await;
        Err(anyhow!(
            "this embarch-core predates until_lease_end (embarch-core decision 173) and started capture {} with its default max_s instead; {}",
            resp.id,
            if stopped.is_ok() { "it was stopped".to_string() } else { format!("stop it with capture_stop: {}", stopped.err().map(|e| format!("{e:#}")).unwrap_or_default()) }
        ))
    }

    pub async fn signal_capture_read_lines(
        &self,
        name: &str,
        after: Option<u64>,
        limit: Option<u64>,
        id: Option<&str>,
        lines: &CaptureLineQuery,
    ) -> Result<SignalCaptureResponse> {
        let url = format!("{}/signals/{}/capture", self.base_url().await?, urlencode(name));
        let mut query = capture_query(after, limit, id);
        query.extend(lines.query());
        let resp: SignalCaptureResponse = self.send(self.client.get(url).query(&query), self.status_timeout).await?;
        if resp.entries.is_none() {
            return Err(anyhow!("this embarch-core predates format=lines (embarch-core decision 173): it answered with text and no entries"));
        }
        Ok(resp)
    }

    pub async fn signal_capture_read_raw(&self, name: &str, after: Option<u64>, limit: Option<u64>, id: Option<&str>) -> Result<CaptureRawChunk> {
        let url = format!("{}/signals/{}/capture", self.base_url().await?, urlencode(name));
        let mut query = capture_query(after, limit, id);
        query.push(("format", "raw".to_string()));
        let response = self.dispatch(self.client.get(url).query(&query), Some(self.status_timeout)).await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_else(|_| "<no response body>".to_string());
            return Err(anyhow!("embarch-core returned {status}: {body}"));
        }
        let header = |n: &str| response.headers().get(n).and_then(|v| v.to_str().ok()).map(str::to_string);
        let number = |n: &str| {
            header(n)
                .and_then(|v| v.parse::<u64>().ok())
                .ok_or_else(|| anyhow!("embarch-core's raw capture answer has no {n} header: this Core predates format=raw (embarch-core decision 173)"))
        };
        let head = CaptureRawChunk {
            id: header("x-embarch-capture-id").unwrap_or_default(),
            state: header("x-embarch-capture-state").unwrap_or_default(),
            offset: number("x-embarch-capture-offset")?,
            next_offset: number("x-embarch-capture-next-offset")?,
            total_bytes: number("x-embarch-capture-total-bytes")?,
            bytes: Vec::new(),
        };
        let bytes = response.bytes().await.context("failed to read embarch-core's response body")?;
        Ok(CaptureRawChunk { bytes: bytes.to_vec(), ..head })
    }

    pub async fn signal_capture_stop_keep(&self, name: &str, id: Option<&str>) -> Result<SignalCaptureResponse> {
        let head = self.signal_capture_read(name, None, Some(0), id).await?;
        if head.until_lease_end.is_none() {
            return Err(anyhow!(
                "this embarch-core predates DELETE keep=true (embarch-core decision 173): it would stop and drop capture {} and lose its bytes, so nothing was stopped; read it with capture_read, then stop it without export_dir",
                head.id
            ));
        }
        let url = format!("{}/signals/{}/capture", self.base_url().await?, urlencode(name));
        let mut query = capture_query(None, Some(0), Some(&head.id));
        query.push(("keep", "true".to_string()));
        self.send(self.client.delete(url).query(&query), self.status_timeout).await
    }

    /// `GET /signals/{name}/capture` — the capture's bytes from `after`
    /// (`limit` caps them, Core's maximum applies) with `next_offset`.
    /// `id` pins a capture: an older one answers `404`.
    pub async fn signal_capture_read(
        &self,
        name: &str,
        after: Option<u64>,
        limit: Option<u64>,
        id: Option<&str>,
    ) -> Result<SignalCaptureResponse> {
        let url = format!("{}/signals/{}/capture", self.base_url().await?, urlencode(name));
        self.send(self.client.get(url).query(&capture_query(after, limit, id)), self.status_timeout).await
    }

    /// `DELETE /signals/{name}/capture` — stops the capture, answers as the
    /// read does with its final state, and drops it.
    pub async fn signal_capture_stop(
        &self,
        name: &str,
        after: Option<u64>,
        limit: Option<u64>,
        id: Option<&str>,
    ) -> Result<SignalCaptureResponse> {
        let url = format!("{}/signals/{}/capture", self.base_url().await?, urlencode(name));
        self.send(self.client.delete(url).query(&capture_query(after, limit, id)), self.status_timeout).await
    }

    /// `POST /live/mem-read` — each `(address, words)` range of the target
    /// enrolled under `role`, read over its probe under one halt and let run
    /// again (`embarch-core` decision 81). Reuses `reset_timeout`: an
    /// identity check and an attach, like `/reset`.
    pub async fn mem_read(&self, role: &str, ranges: &[(u64, u32)]) -> Result<MemReadResponse> {
        self.mem_read_board(Board::Role(role), ranges).await
    }

    /// [`Self::mem_read`] on a board named by role or by probe serial
    /// (`embarch-api` decision 95); a by-probe answer from another probe is
    /// refused ([`Board`]).
    pub async fn mem_read_board(&self, board: Board<'_>, ranges: &[(u64, u32)]) -> Result<MemReadResponse> {
        let url = format!("{}/live/mem-read", self.base_url().await?);
        let ranges = ranges.iter().map(|&(address, words)| MemReadRange { address, words }).collect();
        let body = MemReadRequest { role: board.role(), probe_serial: board.probe_serial(), ranges };
        let resp: MemReadResponse = self.send(self.client.post(url).json(&body), self.reset_timeout).await?;
        board.check_answered(&resp.probe_serial)?;
        Ok(resp)
    }

    /// `POST /live/core-state` — where the core of the target enrolled under
    /// `role` is, read-only (`embarch-core` decision 97). Never halts unless
    /// `halt`. Reuses `reset_timeout`: an identity check and an attach.
    pub async fn core_state(&self, role: &str, halt: bool, samples: u32) -> Result<CoreStateResponse> {
        self.core_state_board(Board::Role(role), halt, samples).await
    }

    /// [`Self::core_state`] on a board named by role or by probe serial
    /// (`embarch-api` decision 95), checked as [`Self::mem_read_board`] is.
    pub async fn core_state_board(&self, board: Board<'_>, halt: bool, samples: u32) -> Result<CoreStateResponse> {
        let url = format!("{}/live/core-state", self.base_url().await?);
        let body = CoreStateRequest { role: board.role(), probe_serial: board.probe_serial(), halt, samples };
        let resp: CoreStateResponse = self.send(self.client.post(url).json(&body), self.reset_timeout).await?;
        board.check_answered(&resp.probe_serial)?;
        Ok(resp)
    }

    /// `GET /call-log` — Core's hash-chained log of every gated call
    /// (`embarch-core` decision 122), `from` inclusive to `to` exclusive by
    /// position (an entry's `seq` is its position), the whole log by default
    /// and at most Core's cap. Not lease-gated.
    pub async fn call_log(&self, from: Option<usize>, to: Option<usize>) -> Result<CallLogResponse> {
        let url = format!("{}/call-log", self.base_url().await?);
        let mut query: Vec<(&str, String)> = Vec::new();
        if let Some(f) = from {
            query.push(("from", f.to_string()));
        }
        if let Some(t) = to {
            query.push(("to", t.to_string()));
        }
        self.send(self.client.get(url).query(&query), self.status_timeout).await
    }

    /// `POST /dev-bench/link` — declares dev-bench's runtime link: the link
    /// bridge's USB serial and/or which interface of it, and/or (Core
    /// decision 124) the USB identity of a CDC control port, which detection
    /// then finds the bench by instead of by the SEGGER VID.
    /// `clear_control_port` forgets a recorded one. At least one of the four
    /// must be given, and `control_port` with `clear_control_port` is a
    /// contradiction — both checked here rather than making a doomed round
    /// trip, since Core's own 400 says exactly this.
    ///
    /// dev-bench must already be enrolled via [`CoreClient::enroll_probe`]
    /// first — this only ever amends that existing row, same posture
    /// [`CoreClient::declare_signal`] documents for its own write. Reuses
    /// `status_timeout`: a plain enrollment-file write on Core's side, no
    /// hardware touched.
    pub async fn set_dev_bench_link(
        &self,
        serial: Option<&str>,
        interface: Option<u8>,
        control_port: Option<&UsbPortId>,
        clear_control_port: bool,
    ) -> Result<()> {
        self.set_dev_bench_link_facts(serial, interface, control_port, false, false, clear_control_port)
            .await
    }

    pub async fn set_dev_bench_link_facts(
        &self,
        serial: Option<&str>,
        interface: Option<u8>,
        control_port: Option<&UsbPortId>,
        clear_serial: bool,
        clear_interface: bool,
        clear_control_port: bool,
    ) -> Result<()> {
        if serial.is_none()
            && interface.is_none()
            && control_port.is_none()
            && !clear_serial
            && !clear_interface
            && !clear_control_port
        {
            return Err(anyhow!(
                "set_dev_bench_link needs at least one of serial, interface, control_port, clear_serial, clear_interface or clear_control_port"
            ));
        }
        if serial.is_some() && clear_serial {
            return Err(anyhow!("serial and clear_serial contradict each other"));
        }
        if interface.is_some() && clear_interface {
            return Err(anyhow!("interface and clear_interface contradict each other"));
        }
        if control_port.is_some() && clear_control_port {
            return Err(anyhow!("control_port and clear_control_port contradict each other"));
        }
        let url = format!("{}/dev-bench/link", self.base_url().await?);
        let body = SetDevBenchLinkRequest {
            serial: serial.map(str::to_string),
            interface,
            control_port: control_port.cloned(),
            clear_serial,
            clear_interface,
            clear_control_port,
        };
        self.send_no_content(self.client.post(url).json(&body), self.status_timeout)
            .await
    }

    /// `GET /serial-ports` — every USB serial port **Core's** machine
    /// currently enumerates, unnarrowed.
    ///
    /// What a human picks a `Route::Direct` signal's carrier from
    /// (`embarch-ui` decision 10, routing half). Not
    /// [`CoreClient::dev_bench_port`] with the filter off: that answers "which
    /// port is dev-bench's link" and VID-gates to do it, while a `Direct`
    /// route's USB-UART bridge is a wire's carrier and can carry any VID.
    ///
    /// An empty list is a success — nothing plugged in is a real answer.
    /// Reuses `status_timeout`: Core only reads USB descriptors the OS already
    /// enumerated, opening nothing.
    pub async fn list_serial_ports(&self) -> Result<Vec<SerialPortResponse>> {
        let url = format!("{}/serial-ports", self.base_url().await?);
        self.send(self.client.get(url), self.status_timeout).await
    }

    /// `GET /studies` — every study still on Core's disk, newest first and
    /// bounded by the retention count Core reports back as `keep`.
    ///
    /// The listing is a *disk* read, so it answers after a restart that
    /// emptied the job registry — which is the case a post-hoc reader is
    /// always in. A study it lists as `"interrupted"` is one Core cannot
    /// distinguish from a failure by its files alone; see
    /// [`StudySummary::status`].
    ///
    /// An empty list is a success: no study has run, or the sweep has taken
    /// them all. Reuses `status_timeout` — Core stats each directory and
    /// parses only what changed since its last listing.
    pub async fn list_studies(&self) -> Result<StudyListing> {
        let url = format!("{}/studies", self.base_url().await?);
        self.send(self.client.get(url), self.status_timeout).await
    }

    /// `GET /study/{study_id}/streams` — what a study's taps captured, and
    /// why a trace has no names when it has none.
    ///
    /// `Ok(None)` for a study with no `streams/` directory at all: one that
    /// predates it, or one that never got far enough to write it. That is an
    /// expected state rather than a Core failure, same posture
    /// [`CoreClient::dev_bench_port`] takes for "not plugged in".
    ///
    /// This is the **only** place over HTTP where an unnamed outpost trace is
    /// distinguishable from a named one: `GET /study/{id}`'s `StreamRef` has
    /// no room for the reason and `GET /study/{id}/stream/{name}` serves the
    /// rendered CSV either way. A caller that renders a trace without reading
    /// this is capable of presenting numeric thread pointers as resolved
    /// names, which is the exact defect the manifest check exists to prevent.
    pub async fn study_streams(&self, study_id: &str) -> Result<Option<StudyStreamIndex>> {
        let url = format!("{}/study/{}/streams", self.base_url().await?, urlencode(study_id));
        let response = self
            .dispatch(self.client.get(url), Some(self.status_timeout))
            .await?;

        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status.is_success() {
            return response
                .json::<StudyStreamIndex>()
                .await
                .map(Some)
                .context("failed to parse embarch-core's response as JSON");
        }
        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "<no response body>".to_string());
        Err(anyhow!("embarch-core returned {status}: {body}"))
    }

    /// `GET /study/{study_id}/steps` — every step in a completed study's
    /// `events.json`, with Core's own per-step arrival stamps.
    ///
    /// `Ok(None)` for a study with no `events.json`: one that never finished,
    /// or one Core's retention sweep has since removed. An expected state, not
    /// an error — same posture as [`CoreClient::study_streams`].
    ///
    /// Reuses `status_timeout`: this is one small file read, not a capture.
    pub async fn study_steps(&self, study_id: &str) -> Result<Option<StudySteps>> {
        let url = format!("{}/study/{}/steps", self.base_url().await?, urlencode(study_id));
        let response = self
            .dispatch(self.client.get(url), Some(self.status_timeout))
            .await?;

        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status.is_success() {
            return response
                .json::<StudySteps>()
                .await
                .map(Some)
                .context("failed to parse embarch-core's response as JSON");
        }
        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "<no response body>".to_string());
        Err(anyhow!("embarch-core returned {status}: {body}"))
    }

    /// `POST /study/{study_id}/adopt` (`embarch-core` decision 117): hands Core a
    /// note or a prose block, whose text it hashes and whose token scope it
    /// records. Returns Core's `adopted` `{entry, hash}` as it came.
    pub async fn adopt(&self, study_id: &str, kind: &str, name: &str, text: &str) -> Result<serde_json::Value> {
        let url = format!("{}/study/{}/adopt", self.base_url().await?, urlencode(study_id));
        let body = serde_json::json!({ "kind": kind, "name": name, "text": text });
        self.send(self.client.post(url).json(&body), self.study_timeout).await
    }

    /// `POST /study/{study_id}/report-data` (`embarch-core` decision 116): Core
    /// writes and signs `report-data.json` for the next revision and answers
    /// it. Writes no log entry and may be asked again.
    pub async fn report_data(&self, study_id: &str) -> Result<ReportDataResponse> {
        let url = format!("{}/study/{}/report-data", self.base_url().await?, urlencode(study_id));
        self.send(self.client.post(url), self.study_timeout).await
    }

    /// `POST /study/{study_id}/publish` (`embarch-core` decision 116): Core
    /// hashes every file it produced, signs the manifest and appends the
    /// `published` entry. `files` are embarch-api's own, listed and not vouched
    /// for. Reuses `study_timeout`: Core hashes the run's captures here, so a
    /// very large run may need longer; **assumed**, not measured.
    pub async fn publish(&self, study_id: &str, files: &[PublishFile]) -> Result<PublishResponse> {
        let url = format!("{}/study/{}/publish", self.base_url().await?, urlencode(study_id));
        let body = serde_json::json!({ "files": files });
        self.send(self.client.post(url).json(&body), self.study_timeout).await
    }

    /// `PUT /study/{study_id}/restore/{name}` (`embarch-core` decision 120): hands
    /// Core one file of a run its retention sweep took, raw. `manifest.dsse.json`
    /// first, then every Core file it names; Core checks each against the logged
    /// manifest and refuses (`409`, `422`) what does not match. `name` may hold
    /// `/`; each segment is encoded. Reuses `study_timeout`: a capture can be
    /// large; **assumed**, not measured.
    pub async fn restore_file(&self, study_id: &str, name: &str, bytes: &[u8]) -> Result<serde_json::Value> {
        let name = name.split('/').map(urlencode).collect::<Vec<_>>().join("/");
        let url = format!("{}/study/{}/restore/{name}", self.base_url().await?, urlencode(study_id));
        self.send(self.client.put(url).body(bytes.to_vec()), self.study_timeout).await
    }

    /// `GET /study/{study_id}/publish/{revision}/files/{name}`: one file of a
    /// revision, `Ok(None)` for a `404` (Core serves nothing it does not name).
    /// `name` may hold `/`; each segment is encoded.
    pub async fn publish_file(&self, study_id: &str, revision: u64, name: &str) -> Result<Option<Bytes>> {
        let name = name.split('/').map(urlencode).collect::<Vec<_>>().join("/");
        let url = format!(
            "{}/study/{}/publish/{revision}/files/{name}",
            self.base_url().await?,
            urlencode(study_id)
        );
        let response = self.dispatch(self.client.get(url), Some(self.study_timeout)).await?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status.is_success() {
            return response.bytes().await.map(Some).context("failed to read embarch-core's response body");
        }
        let body = response.text().await.unwrap_or_else(|_| "<no response body>".to_string());
        Err(anyhow!("embarch-core returned {status}: {body}"))
    }

    /// `GET /dev-bench/hello` (`embarch-core` spec.md) — runs the
    /// `Hello`/`HelloAck` handshake on its own and reports what the bench
    /// currently flashed actually says it is. No `Study` is involved and no
    /// study lock is taken beyond Core's own refusal while one is in flight.
    ///
    /// This is the only version string in the suite that is genuinely read
    /// back off the thing it describes, which is why `run_study`'s pre-flight
    /// check uses it rather than deriving the bench's version from a local
    /// checkout the way `embarch-umbrella`'s doctor check 13 has to.
    ///
    /// Reuses `serial_timeout`, not `status_timeout`: unlike every other
    /// `status_timeout` caller in this file, Core does not just read a local
    /// file or an OS-cached USB descriptor before it can answer here — it
    /// opens the bench's serial link, runs the `Hello`/`HelloAck` handshake,
    /// and only then reads the boot log the bench flushes after that ack
    /// (`embarch-core` decision 37), before closing the link. That is link
    /// setup plus a live exchange with the board, the same shape of cost
    /// `serial_log` budgets for on the same physical link, so this route
    /// reuses that budget rather than `status_timeout`'s "no hardware"
    /// justification, which does not hold here. No handshake duration has
    /// been measured on any bench, so 15 s is **assumed**, not measured —
    /// carried over from `serial_log` rather than sized for this route in
    /// particular. A timed authenticated `curl` of this endpoint on the
    /// primary bench would size both at once.
    ///
    /// Goes through [`CoreClient::dispatch`] directly rather than `send`,
    /// because this route gives two non-2xx statuses two entirely different
    /// meanings that a caller needs to tell apart: `409` ([`DevBenchBusyError`])
    /// means a study is already using the link and this call was refused
    /// rather than racing it, `502` ([`DevBenchHandshakeError`]) means the
    /// handshake itself was attempted and failed. Collapsing both into one
    /// generic "non-2xx" error (as `send`'s default funnel does) is exactly
    /// what would send an operator to the wrong place.
    pub async fn dev_bench_hello(&self) -> Result<HelloAckResponse> {
        let url = format!("{}/dev-bench/hello", self.base_url().await?);
        let response = self.dispatch(self.client.get(url), Some(self.serial_timeout)).await?;

        let status = response.status();
        if status.is_success() {
            return response
                .json::<HelloAckResponse>()
                .await
                .context("failed to parse embarch-core's response as JSON");
        }

        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "<no response body>".to_string());

        if let Some(held) = lease_refusal(status, &body) {
            return Err(held);
        }
        if status == reqwest::StatusCode::CONFLICT {
            return Err(anyhow::Error::new(DevBenchBusyError { message: body }));
        }
        if status == reqwest::StatusCode::BAD_GATEWAY {
            return Err(anyhow::Error::new(DevBenchHandshakeError { message: body }));
        }
        Err(anyhow!("embarch-core returned {status}: {body}"))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn status_reads_the_host_type_schema_version_from_either_key_or_both() {
        let parse = |extra: &str| -> StatusResponse {
            serde_json::from_str(&format!(r#"{{"status":"ok","probes":[]{extra}}}"#)).unwrap()
        };
        let old = parse(r#","study_designer_schema_version":17"#);
        let new = parse(r#","host_type_schema_version":17"#);
        let both = parse(r#","host_type_schema_version":17,"study_designer_schema_version":17"#);
        let neither = parse("");
        assert_eq!(old.host_type_schema_version, Some(17));
        assert_eq!(new.host_type_schema_version, Some(17));
        assert_eq!(both.host_type_schema_version, Some(17));
        assert_eq!(neither.host_type_schema_version, None);
        // The new key wins if a Core ever serves two different numbers.
        let split = parse(r#","host_type_schema_version":18,"study_designer_schema_version":17"#);
        assert_eq!(split.host_type_schema_version, Some(18));
    }

    #[test]
    fn status_parses_cores_mode_and_keyid_and_a_body_with_neither() {
        let new: StatusResponse = serde_json::from_str(r#"{"status":"ok","probes":[],"mode":"development","keyid":"abc123"}"#).unwrap();
        assert_eq!(new.mode.as_deref(), Some("development"));
        assert_eq!(new.keyid.as_deref(), Some("abc123"));
        let old: StatusResponse = serde_json::from_str(r#"{"status":"ok","probes":[]}"#).unwrap();
        assert!(old.mode.is_none() && old.keyid.is_none());
    }

    #[test]
    fn new_is_the_agents_client_and_a_person_client_uses_the_person_token() {
        let cfg: CoreConfig = serde_json::from_value(serde_json::json!({
            "base_url": "http://127.0.0.1:1", "token": "agent-t", "person_token": "person-t"
        }))
        .unwrap();
        let agent = CoreClient::new(&cfg).unwrap();
        assert_eq!(agent.scope(), TokenScope::Agent);
        assert_eq!(agent.token, "agent-t");
        let person = CoreClient::new_with_scope(&cfg, TokenScope::Person).unwrap();
        assert_eq!(person.scope(), TokenScope::Person);
        assert_eq!(person.token, "person-t");
    }

    #[test]
    fn exchange_response_parses_an_old_body_and_a_new_one() {
        let old: SignalExchangeResponse = serde_json::from_str(
            r#"{"signal":"s","port":"COM1","baud":115200,"text":"ok","until_seen":true,"truncated":false,"elapsed_ms":5}"#,
        )
        .unwrap();
        assert!(old.port_lost.is_none() && old.bytes_read.is_none() && old.echo_seen.is_none() && old.written.is_none() && old.port_identity.is_none() && old.core_state.is_none());
        assert!(old.wire_notes("x\n").is_empty());
        let out = serde_json::to_value(&old).unwrap();
        for k in ["bytes_read", "echo_seen", "written", "port_lost"] {
            assert!(out.get(k).is_none(), "{k} was fabricated: {out}");
        }
        // An old-shape reply with no text says the write is unknown, not false.
        let silent: SignalExchangeResponse = serde_json::from_str(
            r#"{"signal":"s","port":"c","baud":1,"text":"","until_seen":false,"truncated":false,"elapsed_ms":1}"#,
        )
        .unwrap();
        let n = silent.wire_notes("x\n").join("\n");
        assert!(n.contains("did not say whether") && !n.contains("not written"), "{n}");
        let new: SignalExchangeResponse = serde_json::from_str(
            r#"{"signal":"s","port":"COM1","baud":115200,"text":"","until_seen":false,"truncated":false,"elapsed_ms":5,
            "bytes_read":0,"echo_seen":false,"written":true,"port_lost":false,
            "port_identity":{"vendor_id":1155,"product_id":22336,"product":"STLink","serial_number":"A1"},
            "core_state":{"dhcsr":50331648,"s_halt":false,"s_sleep":true,"s_lockup":false,"s_reset_st":false,"s_retire_st":false}}"#,
        )
        .unwrap();
        let n = new.wire_notes("x\n").join("\n");
        assert!(n.contains("no byte came back") && n.contains("0483:5740") && n.contains("S_SLEEP=1"), "{n}");
        let lost: SignalExchangeResponse = serde_json::from_str(
            r#"{"signal":"s","port":"c","baud":1,"text":"ab","until_seen":false,"truncated":false,"elapsed_ms":1,"written":true,"port_lost":true,"bytes_read":2,"echo_seen":false,
            "core_state":{"unavailable":"no probe"}}"#,
        )
        .unwrap();
        let n = lost.wire_notes("x\n").join("\n");
        assert!(n.contains("the command ran (do not resend it)") && n.contains("unavailable: no probe"), "{n}");
    }

    #[test]
    fn flash_response_erased_is_none_for_an_older_core() {
        let old: FlashResponse = serde_json::from_str(r#"{"flashed":true,"chip":"c"}"#).unwrap();
        assert!(old.erased.is_none());
        let new: FlashResponse = serde_json::from_str(
            r#"{"flashed":true,"chip":"c","erased":["0x08000000..0x08080000"]}"#,
        )
        .unwrap();
        assert_eq!(new.erased, Some(vec!["0x08000000..0x08080000".to_string()]));
    }

    use super::*;

    /// **The wire shape, written out** — re-scoped 2026-09-12 by `suite/035`
    /// (`embarch-api` decision 72), not retired with the mirror it used to
    /// guard.
    ///
    /// [`SignalLink`] is no longer a hand-maintained copy: it is
    /// `embarch_topology::hardware::SignalLink` itself, reachable here since
    /// that crate's `wire` feature (`embarch-topology` decision 31). The
    /// drift this literal was written for — two structs in two crates that no
    /// compiler can compare — is gone, and it would have been easy to delete
    /// these three round-trip tests along with the copies.
    ///
    /// **That would have removed a guarantee nothing else provides.** The
    /// compiler now proves the client and Core agree with *each other*; it
    /// proves nothing about agreeing with a Core that is already deployed.
    /// Rename a field on the shared type and both sides change together,
    /// silently and compatibly — and every running Core, every
    /// `enrollment.toml` on disk, speaks the old spelling. This literal is
    /// what notices.
    ///
    /// `embarch-core`'s `the_signal_link_wire_shape_is_what_clients_send`
    /// pins the same string from the other side. If you change this literal,
    /// change that test too, and understand that you are changing the wire.
    const SIGNAL_LINK_JSON: &str = concat!(
        r#"{"name":"outpost","origin_role":"dut","direction":"dut-to-host","#,
        r#""route":{"kind":"direct","port_serial":"ABC123"}}"#
    );

    fn outpost_signal() -> SignalLink {
        SignalLink {
            name: "outpost".to_string(),
            origin_role: "dut".to_string(),
            origin_board: None,
            direction: SignalDirection::DutToHost,
            route: SignalRoute::Direct { port_serial: "ABC123".to_string(), interface: None },
            baud: None,
            safe_off: None,
        }
    }

    #[test]
    fn a_declared_signal_serializes_to_the_shape_core_parses() {
        assert_eq!(serde_json::to_string(&outpost_signal()).unwrap(), SIGNAL_LINK_JSON);
        assert_eq!(
            serde_json::from_str::<SignalLink>(SIGNAL_LINK_JSON).unwrap(),
            outpost_signal()
        );
    }

    /// A declared interface (`embarch-topology` decision 46, amended by `suite/052`) rides inside
    /// the route, and only when declared — the literal above, with none, is unchanged on the wire.
    /// `embarch-core`'s `a_declared_interface_is_part_of_the_direct_route_on_the_wire` pins it too.
    #[test]
    fn a_declared_interface_rides_inside_the_direct_route() {
        const WITH_INTERFACE: &str = concat!(
            r#"{"name":"outpost","origin_role":"dut","direction":"dut-to-host","#,
            r#""route":{"kind":"direct","port_serial":"ABC123","interface":2}}"#
        );
        let link = SignalLink {
            route: SignalRoute::Direct { port_serial: "ABC123".to_string(), interface: Some(2) },
            ..outpost_signal()
        };
        assert_eq!(serde_json::to_string(&link).unwrap(), WITH_INTERFACE);
        assert_eq!(serde_json::from_str::<SignalLink>(WITH_INTERFACE).unwrap(), link);
    }

    /// [`AlertResponse`]'s half of the same wire contract
    /// [`SIGNAL_LINK_JSON`] documents. `embarch-core`'s own
    /// `alert_round_trips_against_the_client_s_pinned_shape` (`src/api.rs`,
    /// `tasks/core/024`) pins the same literal from the other side; if the
    /// two ever disagree, that disagreement — not just a red test here — is
    /// the finding.
    const ALERT_RESPONSE_JSON: &str = concat!(
        r#"{"id":"18f3a2-4242","occurred_at_utc_ms":1725000000000,"role":"dut","#,
        r#""probe_serial":"ABC123","chip":"nrf54l15","recorded_hardware_id":"AAAA","#,
        r#""live_hardware_id":"BBBB","reason":"hardware id mismatch"}"#
    );

    fn sample_alert() -> AlertResponse {
        AlertResponse {
            id: "18f3a2-4242".to_string(),
            occurred_at_utc_ms: 1725000000000,
            role: "dut".to_string(),
            probe_serial: "ABC123".to_string(),
            chip: "nrf54l15".to_string(),
            recorded_hardware_id: "AAAA".to_string(),
            live_hardware_id: Some("BBBB".to_string()),
            reason: "hardware id mismatch".to_string(),
        }
    }

    #[test]
    fn an_alert_round_trips_against_the_pinned_shape() {
        assert_eq!(serde_json::to_string(&sample_alert()).unwrap(), ALERT_RESPONSE_JSON);
        assert_eq!(
            serde_json::from_str::<AlertResponse>(ALERT_RESPONSE_JSON).unwrap(),
            sample_alert()
        );
    }

    /// [`EnrolledBoardResponse`]'s half of the same wire contract, pinning
    /// `link_port_interface` in particular (`embarch-topology` decision 20)
    /// — the field the retired mirror dropped for a release, which is the
    /// concrete reason `suite/035` stopped mirroring this type at all.
    /// `embarch-core`'s own
    /// `enrolled_board_round_trips_against_the_client_s_pinned_shape`
    /// (`src/api.rs`, `tasks/core/024`) pins the same literal from the other
    /// side, `link_port_interface` included; if the two ever disagree, that
    /// disagreement — not just a red test here — is the finding.
    const ENROLLED_BOARD_RESPONSE_JSON: &str = concat!(
        r#"{"probe_serial":"ABC123","role":"dev-bench","name":"bench-nrf54l15dk","#,
        r#""chip":"nrf54l15","#,
        r#""hardware_id":"AAAA","confirmed_at_utc_ms":1725000000000,"#,
        r#""link_port_serial":"D607104","link_port_interface":2}"#
    );

    fn sample_enrolled_board() -> EnrolledBoardResponse {
        EnrolledBoardResponse {
            probe_serial: Some("ABC123".to_string()),
            role: "dev-bench".to_string(),
            name: "bench-nrf54l15dk".to_string(),
            chip: "nrf54l15".to_string(),
            hardware_id: Some("AAAA".to_string()),
            confirmed_at_utc_ms: Some(1725000000000),
            link_port_serial: Some("D607104".to_string()),
            link_port_interface: Some(2),
        }
    }

    #[test]
    fn an_enroll_response_reads_with_and_without_the_moved_role_fields() {
        let bare = r#"{"probe_serial":"A","role":"dut","name":"n","chip":"c","hardware_id":"H","confirmed_at_utc_ms":1}"#;
        let r: EnrollProbeResponse = serde_json::from_str(bare).unwrap();
        assert!(r.displaced.is_none() && r.vacated.is_none() && r.vacated_kept.is_none());
        assert_eq!(r.moved_roles_note(), "");
        assert_eq!(serde_json::to_string(&r).unwrap(), bare);
        let full = format!(
            r#"{{"probe_serial":"A","role":"dut","name":"n","chip":"c","hardware_id":"H","confirmed_at_utc_ms":1,"vacated":{b},"vacated_kept":true,"displaced":{b}}}"#,
            b = ENROLLED_BOARD_RESPONSE_JSON
        );
        let r: EnrollProbeResponse = serde_json::from_str(&full).unwrap();
        assert_eq!(r.vacated, Some(sample_enrolled_board()));
        assert_eq!(r.displaced, Some(sample_enrolled_board()));
        assert_eq!(r.vacated_kept, Some(true));
        let note = r.moved_roles_note();
        assert!(note.contains("'dev-bench' was vacated") && note.contains("kept") && note.contains("displaced"), "{note}");
    }

    #[test]
    fn an_enrolled_board_round_trips_against_the_pinned_shape() {
        assert_eq!(
            serde_json::to_string(&sample_enrolled_board()).unwrap(),
            ENROLLED_BOARD_RESPONSE_JSON
        );
        assert_eq!(
            serde_json::from_str::<EnrolledBoardResponse>(ENROLLED_BOARD_RESPONSE_JSON).unwrap(),
            sample_enrolled_board()
        );
    }

    /// [`ValidateResponse`]'s wire shape (`embarch-core/src/api.rs`'s
    /// `ValidateOkResponse`, flat and top-level — not
    /// `embarch_topology::hardware::Validation`'s nested `{ board, .. }`).
    /// Pins that `validated_at_utc_ms` (this call's own live check,
    /// `embarch-topology` decision 26 / `embarch-core` decision 50) parses
    /// distinctly from `confirmed_at_utc_ms` (enrolment time) rather than
    /// one silently shadowing the other.
    #[test]
    fn a_validate_response_parses_both_distinct_timestamps() {
        let json = concat!(
            r#"{"ok":true,"role":"dut","probe_serial":"ABC123","chip":"nrf54l15","#,
            r#""hardware_id":"AAAA","confirmed_at_utc_ms":1725000000000,"#,
            r#""validated_at_utc_ms":1726000000000}"#
        );
        let resp: ValidateResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.confirmed_at_utc_ms, 1725000000000);
        assert_eq!(resp.validated_at_utc_ms, Some(1726000000000));
    }

    /// An older Core that predates `validated_at_utc_ms` (before
    /// `tasks/core/026`) still parses — `#[serde(default)]` to `None`,
    /// mirroring `an_older_core_body_missing_link_port_interface_still_parses`.
    /// `None` must never be read as "validated at 1970".
    #[test]
    fn an_older_core_validate_body_missing_validated_at_still_parses() {
        let json = concat!(
            r#"{"ok":true,"role":"dut","probe_serial":"ABC123","chip":"nrf54l15","#,
            r#""hardware_id":"AAAA","confirmed_at_utc_ms":1725000000000}"#
        );
        let resp: ValidateResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.confirmed_at_utc_ms, 1725000000000);
        assert_eq!(resp.validated_at_utc_ms, None);
    }

    /// `embarch-core` decision 59: `kind: "not_attached"` and
    /// `kind: "mismatch"` are opposite conditions, and this task exists
    /// because a wrapper conflated them under one "topology mismatch" lead.
    /// Constructs both shapes and asserts the two `Display`ed leads differ —
    /// and that `is_not_attached()` reads the field, not `reason`'s wording.
    #[test]
    fn not_attached_and_mismatch_render_distinct_leads() {
        let not_attached = TopologyMismatchError {
            role: "dev-bench".to_string(),
            probe_serial: "001057729826".to_string(),
            chip: "nRF54L15".to_string(),
            recorded_hardware_id: "6fcddc36cb781b71".to_string(),
            live_hardware_id: None,
            reason: "probe '001057729826' enrolled as role 'dev-bench' is not currently \
                      attached"
                .to_string(),
            kind: "not_attached".to_string(),
            fix_it_url: None,
        };
        let mismatch = TopologyMismatchError {
            role: "dev-bench".to_string(),
            probe_serial: "001057729826".to_string(),
            chip: "nRF54L15".to_string(),
            recorded_hardware_id: "6fcddc36cb781b71".to_string(),
            live_hardware_id: Some("aaaaaaaaaaaaaaaa".to_string()),
            reason: "live hardware_id disagrees with the recorded one".to_string(),
            kind: "mismatch".to_string(),
            fix_it_url: Some("http://127.0.0.1:4890/#topology".to_string()),
        };

        assert!(not_attached.is_not_attached());
        assert!(!mismatch.is_not_attached());

        let not_attached_text = not_attached.to_string();
        let mismatch_text = mismatch.to_string();
        assert_ne!(not_attached_text, mismatch_text);
        assert!(
            !not_attached_text.starts_with("topology mismatch"),
            "not_attached must not lead with 'topology mismatch': {not_attached_text}"
        );
        assert!(mismatch_text.starts_with("topology mismatch"), "{mismatch_text}");
        assert!(
            !not_attached_text.contains("fix it at"),
            "not_attached must not offer a fix_it_url: {not_attached_text}"
        );
        assert!(mismatch_text.contains("fix it at"), "{mismatch_text}");
    }

    /// A `409`/`503` body without a `kind` field at all (a Core older than
    /// `embarch-core` decision 59) parses `kind` as `None`, not defaulted
    /// to a guessed string — absence is a fact about which Core answered,
    /// read at this layer and turned into a condition only by
    /// `TopologyMismatchError::from` (`embarch-api` decision 73).
    #[test]
    fn an_older_core_body_has_no_kind_field() {
        let json = concat!(
            r#"{"role":"dev-bench","probe_serial":"ABC123","chip":"nrf54l15","#,
            r#""recorded_hardware_id":"AAAA","live_hardware_id":"BBBB","#,
            r#""reason":"live hardware_id disagrees","#,
            r#""fix_it_url":"http://127.0.0.1:4890/#topology"}"#
        );
        let body: TopologyMismatchBody = serde_json::from_str(json).unwrap();
        assert_eq!(body.kind, None);
        assert_eq!(body.fix_it_url, Some("http://127.0.0.1:4890/#topology".to_string()));
    }

    /// `embarch-core` decision 59's `"not_attached"` arm: `fix_it_url` is
    /// `null` and `kind` names the condition explicitly.
    #[test]
    fn a_not_attached_body_has_no_fix_it_url() {
        let json = concat!(
            r#"{"role":"dev-bench","probe_serial":"ABC123","chip":"nrf54l15","#,
            r#""recorded_hardware_id":"AAAA","live_hardware_id":null,"#,
            r#""reason":"probe is not currently attached","kind":"not_attached","#,
            r#""fix_it_url":null}"#
        );
        let body: TopologyMismatchBody = serde_json::from_str(json).unwrap();
        assert_eq!(body.kind, Some("not_attached".to_string()));
        assert_eq!(body.fix_it_url, None);
    }

    /// The absent-`kind` case end to end: a `409`/`503` body with no `kind`
    /// field converts to a `TopologyMismatchError` with `kind == "unknown"`
    /// — not `"mismatch"` — `is_not_attached()` false, `is_unknown()` true,
    /// and no `fix_it_url`, even though the body itself carried one. This
    /// is the exact shape a Core older than `embarch-core` decision 59
    /// sends for a probe that is simply unplugged, and the case nothing
    /// tested before `embarch-api` decision 73: rendering it as a genuine
    /// mismatch offered a `fix_it_url` inviting the re-enrolment the
    /// enrollment safety property exists to prevent.
    #[test]
    fn a_body_with_no_kind_field_converts_to_an_unknown_error_with_no_fix_it_url() {
        let json = concat!(
            r#"{"role":"dev-bench","probe_serial":"001057729826","chip":"nRF54L15","#,
            r#""recorded_hardware_id":"6fcddc36cb781b71","live_hardware_id":null,"#,
            r#""reason":"probe '001057729826' enrolled as role 'dev-bench' is not currently attached","#,
            r#""fix_it_url":"http://127.0.0.1:4890/#topology"}"#
        );
        let body: TopologyMismatchBody = serde_json::from_str(json).unwrap();
        let error = TopologyMismatchError::from(body);

        assert_eq!(error.kind, "unknown");
        assert!(!error.is_not_attached());
        assert!(error.is_unknown());
        assert_eq!(
            error.fix_it_url, None,
            "an unclassifiable response must not offer a fix_it_url"
        );

        let text = error.to_string();
        assert!(!text.contains("fix it at"), "{text}");
        assert!(!text.starts_with("topology mismatch"), "{text}");
    }

    /// An older Core that predates `link_port_interface` (and, in
    /// principle, `link_port_serial`) still parses — both fields
    /// `#[serde(default)]` to `None`.
    #[test]
    fn an_older_core_body_missing_link_port_interface_still_parses() {
        let json = concat!(
            r#"{"probe_serial":"ABC123","role":"dev-bench","chip":"nrf54l15","#,
            r#""hardware_id":"AAAA","confirmed_at_utc_ms":1725000000000}"#
        );
        let board: EnrolledBoardResponse = serde_json::from_str(json).unwrap();
        assert_eq!(board.link_port_serial, None);
        assert_eq!(board.link_port_interface, None);
    }

    /// The other route variant, whose tag is the one a `rename_all` could
    /// plausibly get wrong (`via-dev-bench`, not `viaDevBench` or
    /// `via_dev_bench`).
    #[test]
    fn the_via_dev_bench_route_keeps_its_kebab_tag() {
        let link = SignalLink {
            name: "outpost".to_string(),
            origin_role: "dut".to_string(),
            origin_board: None,
            direction: SignalDirection::DutToHost,
            route: SignalRoute::ViaDevBench { rx_pin: "P0.04".to_string(), tx_pin: "P0.05".to_string() },
            baud: None,
            safe_off: None,
        };
        let json = serde_json::to_string(&link).unwrap();
        assert!(json.contains(r#""kind":"via-dev-bench""#), "{json}");
        assert_eq!(serde_json::from_str::<SignalLink>(&json).unwrap(), link);
    }

    /// [`HelloAckResponse`] stays lenient (decision 49), so it is held to
    /// `embarch-core-wire`'s `HelloAckInfo` here: what Core's type writes reads
    /// into this one and writes back the same bytes. The string is `HelloAckInfo`'s
    /// own pin.
    const HELLO_ACK_RESPONSE_JSON: &str = concat!(
        r#"{"schema_version":10,"compatible":true,"dev_bench_version":"g1a2b3c",""#,
        r#"self_reported_hardware_id":"AAAABBBB","link_identity":"undeclared",""#,
        r#"probe_hardware_id":"BBBBAAAA"}"#
    );

    fn sample_hello_ack() -> HelloAckResponse {
        HelloAckResponse {
            schema_version: 10,
            compatible: true,
            dev_bench_version: Some("g1a2b3c".to_string()),
            self_reported_hardware_id: Some("AAAABBBB".to_string()),
            link_identity: Some("undeclared".to_string()),
            probe_hardware_id: Some("BBBBAAAA".to_string()),
        }
    }

    #[test]
    fn the_shared_hello_answer_reads_into_the_lenient_client_type() {
        let info: embarch_core_wire::HelloAckInfo = serde_json::from_str(HELLO_ACK_RESPONSE_JSON).unwrap();
        assert_eq!(serde_json::to_string(&info).unwrap(), HELLO_ACK_RESPONSE_JSON);
        let ack: HelloAckResponse = serde_json::from_str(&serde_json::to_string(&info).unwrap()).unwrap();
        assert_eq!(ack, sample_hello_ack());
    }

    #[test]
    fn a_hello_ack_round_trips_against_the_pinned_shape() {
        assert_eq!(serde_json::to_string(&sample_hello_ack()).unwrap(), HELLO_ACK_RESPONSE_JSON);
        assert_eq!(
            serde_json::from_str::<HelloAckResponse>(HELLO_ACK_RESPONSE_JSON).unwrap(),
            sample_hello_ack()
        );
    }

    /// **`link_identity`'s not-a-pass contract, written out.** `"undeclared"`
    /// (today's real answer for every chip, `embarch-core` §3 decision 35)
    /// must round-trip as that exact string, not coerce to any boolean —
    /// this is the regression that would let an absent identity check start
    /// reading as a confirmed one.
    #[test]
    fn link_identity_survives_as_the_literal_string_not_a_bool() {
        let ack = sample_hello_ack();
        assert_eq!(ack.link_identity.as_deref(), Some("undeclared"));
        let json = serde_json::to_string(&ack).unwrap();
        assert!(json.contains(r#""link_identity":"undeclared""#), "{json}");
        assert!(!json.contains(r#""link_identity":true"#));
        assert!(!json.contains(r#""link_identity":false"#));
    }

    /// **`embarch-api` decision 58's whole reason for existing, pinned at
    /// this struct.** A Core older than `embarch-core` decision 47
    /// (`tasks/core/020`, 2026-09-07) serves none of the three identity
    /// fields under these spellings — `self_reported_hardware_id` in
    /// particular predates the rename as plain `hardware_id`, which this
    /// struct does not (and must not) alias. Against that Core's response
    /// body, every field this struct cannot yet see must deserialize to
    /// `None`, not fail the whole response — a bare required `String` here
    /// is exactly the defect `api/036` was refused at the merge for.
    #[test]
    fn an_older_core_missing_all_three_identity_fields_still_deserializes() {
        let json = r#"{"schema_version":9,"compatible":true,"dev_bench_version":"g0f0f0f"}"#;
        let ack: HelloAckResponse = serde_json::from_str(json).unwrap();
        assert_eq!(ack.schema_version, 9);
        assert!(ack.compatible);
        assert_eq!(ack.dev_bench_version.as_deref(), Some("g0f0f0f"));
        assert_eq!(ack.self_reported_hardware_id, None);
        assert_eq!(ack.link_identity, None);
        assert_eq!(ack.probe_hardware_id, None);
    }

    /// **Decision 105, pinned at this struct.** A Core older than
    /// `embarch-core` decision 108 serves the bench's build as
    /// `firmware_version` and sends no `dev_bench_version`. That body still
    /// deserializes (decision 58), the field is `None` rather than the old
    /// key read through an alias, and the render says the build is unknown
    /// instead of printing a blank where a version belongs.
    #[test]
    fn a_core_older_than_the_rename_leaves_dev_bench_version_none_and_says_so() {
        let json = concat!(
            r#"{"schema_version":15,"compatible":true,"firmware_version":"g0f0f0f","#,
            r#""self_reported_hardware_id":"AAAABBBB","link_identity":"undeclared","#,
            r#""probe_hardware_id":"BBBBAAAA"}"#
        );
        let ack: HelloAckResponse = serde_json::from_str(json).unwrap();
        assert_eq!(ack.dev_bench_version, None);

        let rendered = render_hello_ack(&ack);
        // The identity verdict is its own question and is untouched by this.
        assert!(rendered.starts_with("Identity cross-check: complete"), "{rendered}");
        assert!(rendered.contains("dev_bench_version: this Core did not send this field"), "{rendered}");
        assert!(rendered.contains("embarch-core decision 108"), "{rendered}");
        assert!(!rendered.contains("g0f0f0f"), "the old key must not be read: {rendered}");
    }

    /// The refused unit's whole reason for coming back, written as a test:
    /// a response missing `self_reported_hardware_id` **entirely** (not
    /// present as `null`, absent as a key — the shape an older
    /// `embarch-core` actually sends) still deserializes, and the render
    /// leads with the unavailable line rather than a partial pass.
    #[test]
    fn an_incomplete_response_renders_the_unavailable_line_first() {
        let json = concat!(
            r#"{"schema_version":9,"compatible":true,"dev_bench_version":"g0f0f0f","#,
            r#""link_identity":"undeclared","probe_hardware_id":"BBBBAAAA"}"#
        );
        let ack: HelloAckResponse = serde_json::from_str(json).unwrap();
        assert_eq!(ack.self_reported_hardware_id, None);

        let rendered = render_hello_ack(&ack);
        let unavailable_line = rendered.lines().next().unwrap();
        assert!(unavailable_line.contains("UNAVAILABLE"), "{rendered}");
        assert!(unavailable_line.contains("self_reported_hardware_id"), "{rendered}");
        // The one thing this whole task exists to prevent: an absent field
        // must never render as the board's own "not-reported" answer.
        assert!(!rendered.contains("self_reported_hardware_id: not-reported"), "{rendered}");
        assert!(rendered.contains("this Core did not send this field"), "{rendered}");
        // The present fields may still appear, but only below the leading line.
        let unavailable_pos = rendered.find("UNAVAILABLE").unwrap();
        let probe_pos = rendered.find("probe_hardware_id: BBBBAAAA").unwrap();
        assert!(probe_pos > unavailable_pos, "{rendered}");
    }

    /// The complete-response half of the same contract: every field present
    /// renders verbatim and the note about not-reported/undeclared appears.
    #[test]
    fn a_complete_response_renders_every_field_verbatim() {
        let rendered = render_hello_ack(&sample_hello_ack());
        assert!(rendered.starts_with("Identity cross-check: complete"), "{rendered}");
        assert!(rendered.contains("self_reported_hardware_id: AAAABBBB"), "{rendered}");
        assert!(rendered.contains("probe_hardware_id: BBBBAAAA"), "{rendered}");
        assert!(rendered.contains("link_identity: undeclared"), "{rendered}");
        assert!(rendered.contains("not confirmations"), "{rendered}");
    }

    /// Named and timed are **two** facts, and the pair is why they are two
    /// fields instead of one note.
    #[test]
    fn named_and_timed_are_independent_and_neither_is_read_off_the_note() {
        let entry = |rendered: bool, note: Option<&str>, named, timed| StudyStreamEntry {
            self_excluded: None,
            source_deferred: None,
            id: 0,
            name: "outpost".to_string(),
            encoding: StreamEncoding::OutpostTrace,
            rendered,
            note: note.map(str::to_string),
            named,
            timed,
        };

        let both = entry(true, None, Some(true), Some(true));
        assert!(both.is_named() && both.is_timed());

        // The case the old single-flag rule got wrong: a note, and a trace
        // that is genuinely named.
        let untimed = entry(
            true,
            Some("decoded but NOT timed: no arrival stamps were recorded"),
            Some(true),
            Some(false),
        );
        assert!(untimed.is_named(), "an untimed trace is still a named one");
        assert!(!untimed.is_timed());

        let unnamed = entry(true, Some("decoded but NOT named: …"), Some(false), Some(true));
        assert!(!unnamed.is_named());
        assert!(unnamed.is_timed());

        // A Core that predates the fields: fall back to the old conjunction
        // for names, and never claim a time base nobody reported.
        let old = entry(true, None, None, None);
        assert!(old.is_named());
        assert!(!old.is_timed());
        assert!(!entry(true, Some("decoded but NOT named: …"), None, None).is_named());
        assert!(!entry(false, None, None, None).is_named());
    }

    /// `embarch-core` decision 63: a tap declared against a source this bench
    /// has no front end for says so via `source_deferred`, a fourth
    /// `#[serde(default)] Option<bool>` beside `named`/`timed`/`self_excluded`.
    /// This is the client-crate half of that decision, so what is pinned here
    /// is only what this repo does with the wire field — a Core that omits it
    /// deserializes as `None`, and a Core that sends `true` deserializes as
    /// `Some(true)` — never what Core actually puts there (`tasks/core/061`).
    #[test]
    fn source_deferred_defaults_to_none_and_round_trips_some_true() {
        let without_it = serde_json::json!({
            "id": 0,
            "name": "power",
            "encoding": "Raw",
            "rendered": false,
            "note": "power sampling has no dev-bench front end yet",
        });
        let entry: StudyStreamEntry =
            serde_json::from_value(without_it).expect("a pre-decision-63 Core body still parses");
        assert_eq!(entry.source_deferred, None, "a Core that predates the field says nothing");

        let with_it = serde_json::json!({
            "id": 0,
            "name": "power",
            "encoding": "Raw",
            "rendered": false,
            "note": "power sampling has no dev-bench front end yet",
            "source_deferred": true,
        });
        let entry: StudyStreamEntry =
            serde_json::from_value(with_it).expect("a decision-63 Core body parses");
        assert_eq!(entry.source_deferred, Some(true));
    }

    /// The manifest travels because it *sits beside the artifact*, not because
    /// a caller remembered to name it. This is the whole mechanism, so it is
    /// pinned here rather than left to whichever call site happens to be
    /// exercised.
    #[test]
    fn a_manifest_beside_the_artifact_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let artifact = dir.path().join("zephyr.hex");
        std::fs::write(&artifact, b"x").unwrap();

        assert_eq!(
            manifest_beside(artifact.to_str().unwrap()),
            None,
            "a build with no outpost must send no manifest"
        );

        let manifest = dir.path().join("outpost-manifest.json");
        std::fs::write(&manifest, b"{}").unwrap();
        assert_eq!(manifest_beside(artifact.to_str().unwrap()), Some(manifest));
    }

    #[test]
    fn a_directory_named_like_the_manifest_is_not_one() {
        let dir = tempfile::tempdir().unwrap();
        let artifact = dir.path().join("zephyr.hex");
        std::fs::write(&artifact, b"x").unwrap();
        std::fs::create_dir(dir.path().join("outpost-manifest.json")).unwrap();

        assert_eq!(manifest_beside(artifact.to_str().unwrap()), None);
    }

    /// A default-options submit must produce the exact URL every caller sent
    /// before these parameters existed. The three old MCP tools and the
    /// `embarch-ui` Study Designer are still on that path, and an alias that
    /// quietly started sending something different is precisely the
    /// mid-flight breakage keeping them as aliases exists to avoid.
    #[test]
    fn default_run_options_change_the_request_not_at_all() {
        assert_eq!(StudyRunOptions::default().query_suffix(&BuildClaims::default()), "");
    }

    #[test]
    fn each_run_option_appears_only_when_it_is_actually_set() {
        let allow = StudyRunOptions { allow_version_mismatch: true, ..Default::default() };
        assert_eq!(allow.query_suffix(&BuildClaims::default()), "?allow_version_mismatch=1");

        let flashed = StudyRunOptions {
            flashed_firmware_version: Some("g1a2b3c".to_string()),
            ..Default::default()
        };
        assert_eq!(flashed.query_suffix(&BuildClaims::default()), "?flashed_firmware_version=g1a2b3c");

        let both = StudyRunOptions {
            allow_version_mismatch: true,
            flashed_firmware_version: Some("g1a2b3c-dirty".to_string()),
        };
        assert_eq!(
            both.query_suffix(&BuildClaims::default()),
            "?allow_version_mismatch=1&flashed_firmware_version=g1a2b3c-dirty"
        );
    }

    /// A version string is free-form: it comes from a project-declared
    /// command, not from a fixed `git describe` this crate controls. A space
    /// or an `&` in one must not become a second query parameter.
    #[test]
    fn a_version_string_cannot_smuggle_a_second_query_parameter() {
        let sneaky = StudyRunOptions {
            flashed_firmware_version: Some("v1 &allow_version_mismatch=1".to_string()),
            ..Default::default()
        };
        let suffix = sneaky.query_suffix(&BuildClaims::default());
        assert_eq!(suffix, "?flashed_firmware_version=v1%20%26allow_version_mismatch%3D1");
        assert!(!suffix.contains("&allow_version_mismatch=1"));
    }

    #[test]
    fn build_claims_send_only_what_is_known_and_never_a_blank() {
        assert!(BuildClaims::default().query_pairs().is_empty());
        let some = BuildClaims { dirty: Some(false), ..Default::default() };
        assert_eq!(StudyRunOptions::default().query_suffix(&some), "?build_dirty=false");
        let all = BuildClaims {
            commit: Some("abcdef1234".to_string()),
            dirty: Some(true),
            toolchain: Some("West version: v1.2.0".to_string()),
        };
        assert_eq!(
            StudyRunOptions { allow_version_mismatch: true, ..Default::default() }.query_suffix(&all),
            "?allow_version_mismatch=1&build_commit=abcdef1234&build_dirty=true&build_toolchain=West%20version%3A%20v1.2.0"
        );
    }

    #[test]
    fn urlencode_leaves_the_unreserved_set_alone() {
        assert_eq!(urlencode("g1a2b3c-dirty_x.y~z"), "g1a2b3c-dirty_x.y~z");
        assert_eq!(urlencode("a/b"), "a%2Fb");
    }

    /// A realistic Core body for `LoadAnswer`, which is `embarch-core-wire`'s
    /// own type: this pins the client's read of a body with Core's real
    /// numbers in it, not the type's agreement with Core.
    #[test]
    fn a_load_answer_deserializes_from_a_realistic_core_body() {
        let body = serde_json::json!({
            "rows": 9205,
            "rows_dropped_by_cap": 0,
            "row_cap": 250_000,
            "rows_unparsed": 3,
            "summary": {
                "unit": "us",
                "window_extent": 1_500_000,
                "gap_extent": 12_000,
                "gap_fraction": 0.008,
                "records_lost": 2,
                "has_time_base": true,
                "thread_extent": 1_200_000,
                "idle_record_extent": 250_000,
                "isr_extent": 38_000,
                "unaccounted_extent": 0,
                "below_resolution_spans": 1,
                "subjects": [{
                    "key": "thread:main",
                    "label": "main",
                    "unnamed": false,
                    "kind": "thread",
                    "entries": 42,
                    "measured_spans": 40,
                    "total_extent": 1_100_000,
                    "share": 0.7333,
                    "excluded_spans": 0,
                    "excluded_extent": 0,
                    "gap_crossing_spans": 1,
                    "open_ended_spans": 0,
                    "open_started_spans": 0,
                    "below_resolution_spans": 0,
                }],
            },
        });

        let answer: LoadAnswer = serde_json::from_value(body).expect("a realistic Core body parses");
        assert_eq!(answer.rows, 9205);
        assert_eq!(answer.summary.unit, "us");
        assert_eq!(answer.summary.subjects.len(), 1);
        assert_eq!(answer.summary.subjects[0].label, "main");
        assert!((answer.summary.subjects[0].share - 0.7333).abs() < f64::EPSILON);
    }

    /// `GET /studies` parses the three shapes that matter, from one body.
    ///
    /// The `interrupted` row is the reason this test exists: it is a status
    /// no other route serves, and a client that folded it into `failed` or
    /// `completed` would be asserting something disk cannot support.
    #[test]
    fn a_studies_listing_parses_interrupted_and_tells_absent_apart_from_empty() {
        let body = serde_json::json!({
            "keep": 50,
            "studies": [
                {
                    "study_id": "aa",
                    "study_name": "nightly",
                    "status": "completed",
                    "started_utc_ms": 10u64,
                    "ended_utc_ms": 45u64,
                    "steps": { "total": 2, "passed": 1, "failed": 1, "timed_out": 0, "unknown": 0 },
                    "taps": [{
                        "name": "dev-bench",
                        "encoding": "Text",
                        "rendered": false,
                    }],
                },
                // Core restarted mid-run: a `.partial` with no job behind it.
                { "study_id": "bb", "status": "interrupted",
                  "steps": { "total": 1, "passed": 1, "failed": 0, "timed_out": 0, "unknown": 0 },
                  "taps": [] },
                // Unreadable: `steps` and `taps` are absent, not zeroed.
                { "study_id": "cc", "status": "unknown",
                  "note": "this build cannot read its events file: EOF while parsing" },
            ],
        });

        let listing: StudyListing = serde_json::from_value(body).expect("a Core body parses");
        assert_eq!(listing.keep, 50);

        let done = &listing.studies[0];
        assert_eq!(done.status, "completed");
        assert_eq!(done.steps.as_ref().unwrap().failed, 1);
        assert_eq!(done.taps.as_ref().unwrap()[0].name, "dev-bench");
        // `named`/`timed`/… are absent for a tap they do not apply to, and
        // absent must not read as `false`.
        assert_eq!(done.taps.as_ref().unwrap()[0].named, None);

        assert_eq!(listing.studies[1].status, "interrupted");
        assert!(listing.studies[1].taps.as_ref().unwrap().is_empty(), "declared none");

        let unreadable = &listing.studies[2];
        assert!(unreadable.steps.is_none(), "unreadable is not a study that ran no steps");
        assert!(unreadable.taps.is_none());
        assert!(unreadable.note.as_deref().unwrap().contains("cannot read"));
    }

    #[test]
    fn capture_and_exchange_receive_times_are_optional_old_core_reads_none() {
        let old: SignalCaptureResponse = serde_json::from_value(serde_json::json!({"state":"running","text":"a\n"})).unwrap();
        assert!(old.started_utc_ms.is_none() && old.lines.is_none(), "unknown, not no lines");
        let new: SignalCaptureResponse = serde_json::from_value(serde_json::json!({
            "state":"running","started_utc_ms":1000,"lines":[{"offset":0,"rx_ms":5},{"offset":3,"rx_ms":9}]})).unwrap();
        assert_eq!(new.started_utc_ms, Some(1000));
        assert_eq!(new.lines.as_ref().unwrap()[1].rx_ms, 9);
        let empty: SignalCaptureResponse = serde_json::from_value(serde_json::json!({"state":"running","lines":[]})).unwrap();
        assert_eq!(empty.lines.map(|l| l.len()), Some(0));
        let ex_old: SignalExchangeResponse = serde_json::from_value(serde_json::json!({"signal":"s","port":"p","baud":1,"text":"",
            "until_seen":false,"truncated":false,"elapsed_ms":1})).unwrap();
        assert!(ex_old.started_utc_ms.is_none());
        let ex_new: SignalExchangeResponse = serde_json::from_value(serde_json::json!({"signal":"s","port":"p","baud":1,"text":"",
            "until_seen":false,"truncated":false,"elapsed_ms":1,"started_utc_ms":77})).unwrap();
        assert_eq!(ex_new.started_utc_ms, Some(77));
    }

    #[test]
    fn mem_read_carries_found_left_and_halt_count_and_tolerates_an_old_core() {
        let base = serde_json::json!({"role":"dut","chip":"c","probe_serial":"p","ranges":[],"halted":false,"halted_us":0});
        let old: MemReadResponse = serde_json::from_value(base.clone()).unwrap();
        assert!(old.found.is_none() && old.halt_count.is_none());
        let old_json = serde_json::to_value(&old).unwrap();
        assert!(old_json.get("found").is_none() && old_json.get("halted").is_none());
        let mut new = base;
        new["found"] = "running".into();
        new["left"] = "halted".into();
        new["halt_count"] = 2.into();
        let r: MemReadResponse = serde_json::from_value(new).unwrap();
        assert_eq!((r.found, r.left, r.halt_count), (Some(RunState::Running), Some(RunState::Halted), Some(2)));
        assert_eq!(serde_json::to_value(&r).unwrap()["left"], "halted");
    }

    #[test]
    fn core_state_response_parses_both_modes() {
        let dh = |raw: u32, state: &str| serde_json::json!({"raw":raw,"s_halt":false,"s_sleep":false,"s_lockup":false,
            "s_retire_st":true,"s_reset_st":false,"state":state});
        let default_mode: CoreStateResponse = serde_json::from_value(serde_json::json!({
            "role":"dut","chip":"stm32g0b1ve","probe_serial":"p","found":"running","left":"running","halt_count":1,
            "halted_us":0,"dhcsr":dh(0x0100_0000,"running"),"dhcsr_after":dh(0x0100_0000,"running"),
            "pc_samples":[134217728,null],"pc_note":null,"registers":null,"scb_icsr":null})).unwrap();
        assert_eq!(default_mode.pc_samples, vec![Some(0x0800_0000), None]);
        assert!(default_mode.registers.is_none());
        let halted: CoreStateResponse = serde_json::from_value(serde_json::json!({
            "role":"dut","chip":"c","probe_serial":"p","found":"halted","left":"halted","halt_count":0,"halted_us":0,
            "dhcsr":dh(0x0003_0003,"halted"),"dhcsr_after":null,"pc_samples":[],"pc_note":"halted",
            "registers":{"r":[0,1,2,3,4,5,6,7,8,9,10,11,12],"sp":1,"lr":2,"pc":3,"xpsr":4,"control":0,"primask":0},
            "scb_icsr":{"raw":5,"vectactive":5,"vectpending":0,"isrpending":false,"pendstset":false,"nmipendset":false}})).unwrap();
        assert_eq!(halted.found, RunState::Halted);
        assert_eq!(halted.registers.unwrap().r.len(), 13);
        assert_eq!(halted.scb_icsr.unwrap().vectactive, 5);
    }
}
