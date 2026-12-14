//! `embarch-api`'s library face — deliberately two modules wide.
//!
//! This crate is a binary: an MCP server plus the mirroring CLI, and
//! everything in `main.rs` stays in `main.rs`. The modules lifted behind a
//! `lib` target are [`build`] and [`json_out`], and in both cases the
//! reason is testability rather than reuse.
//!
//! A Rust binary crate has no importable surface at all — each file under
//! `tests/` compiles as its own crate and can reach a package's `lib` and
//! nothing else. Three of the six acceptance criteria `embarch-api/open.md`
//! has carried unwritten since the MCP surface landed (the two-pipe drain
//! invariant, truncation on a UTF-8 character boundary, and an untouched
//! pre-existing artifact not counting as fresh) all live in [`build`], so
//! until this file existed they were not merely untested but *untestable*
//! from an integration test. See `embarch-doc/embarch-api/decisions.md`
//! decision 47.
//!
//! `main.rs` imports [`build`] from here rather than declaring it a second
//! time, so there is exactly one compiled copy and the bin and the tests
//! exercise the same code.
//!
//! **Both modules now live in `embarch-firmware-build`** (2026-09-18) and
//! are re-exported here. Nothing above changes: a file under `tests/` still
//! reaches them as `embarch_api::build` / `embarch_api::json_out`, and the
//! acceptance criteria named below are still pinned from there. What the
//! move buys is `embarch-ui` reaching the same implementation, which it
//! could never do through this crate's `lib` face — it cannot depend on
//! this package at all.

/// `export-audio`: a framed analog tap as WAV, one file per gap-free segment (decision 130).
pub mod audio_export;

/// `core-key`: Core's public key from its challenge, signature checked (decision 129).
pub mod core_key;

pub mod approval;

pub mod hook;

/// The confined writer for the person's `embarch/` folder (decision 132). In the
/// library so `tests/` can reach it.
pub mod person_writer;

pub use embarch_firmware_build::build;

/// The `--json` surface's single serializer, lifted here for the same
/// reason [`build`] was: `tests/` cannot reach a binary crate's modules, and
/// `tests/json_surface.rs` has to compare what the binary printed against
/// [`json_out::SCHEMA_VERSION`] rather than against a second copy of the
/// number. See `embarch-doc/embarch-api/decisions.md` decision 50.
pub use embarch_firmware_build::json_out;

/// Typst-built-in PDF rendering of a report (`embarch-api` decision 109, HIL
/// milestone M1.9). Behind the `pdf` feature, on by default; M1.10's `publish`
/// is its caller. It is in the library so `tests/` can reach it.
#[cfg(feature = "pdf")]
pub mod report_pdf;

/// `publish <run id>`: a finished Study run as one zip (`embarch-api` decisions
/// 112 and 113, HIL milestone M1.10). In the library so `tests/` can reach it,
/// and behind `pdf` because the report is its PDF.
#[cfg(feature = "pdf")]
pub mod publish;
/// A Test run's publish: one zip over every study run's files, and a PDF
/// organised by requirement (`embarch-api` decision 144).
#[cfg(feature = "pdf")]
pub mod publish_test;
/// The two interop exports of a Study run, pure functions of the signed data.
#[cfg(feature = "pdf")]
pub mod publish_export;
/// The two interop exports of a Test run, mapped from its verdicts.
#[cfg(feature = "pdf")]
pub mod publish_test_export;
/// The numeric-oracle listing of the audit appendix: every number in the prose
/// files and `report.typ`, cited, tagged, unbound, untagged or hardcoded.
#[cfg(feature = "pdf")]
pub mod publish_oracle;
/// `verify <zip>`: a published zip checked offline (`embarch-api` decisions 118
/// to 121). Behind `pdf` with the exports it regenerates.
#[cfg(feature = "pdf")]
pub mod verify;
/// `verify` of a Test run's zip (`embarch-api` decision 146).
#[cfg(feature = "pdf")]
pub mod verify_test;
/// `verify` checks 4, 6 and 9 (`embarch-api` decisions 122 to 125).
#[cfg(feature = "pdf")]
pub mod verify_report;
/// The whitelist of `report.typ`'s syntax tree, which `publish` and `verify` share.
#[cfg(feature = "pdf")]
pub mod report_whitelist;
/// The Typst sources `publish` generates: the audit appendix and a Study's
/// data section.
#[cfg(feature = "pdf")]
pub mod publish_report;
