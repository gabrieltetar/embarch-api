//! Live Zephyr/west target discovery for a `discovery = "zephyr-west"`
//! project (decision 12).
//!
//! Nothing in here is cached, at any granularity, within or across sessions
//! — it's pure filesystem + YAML reads, already cheap enough to redo on
//! every call, and caching it would reintroduce the exact staleness bug
//! decision 12 exists to eliminate.
//!
//! This module owns two things a static, hand-maintained `[[projects]]`
//! entry used to leave to a human: enumerating what's actually buildable
//! (`scan`), and refusing to propose a (soc, cpucluster, variant, revision)
//! combination that isn't real — two distinct failure modes, both found by
//! checking against a real target repo rather than a synthetic fixture
//! alone:
//! - **No devicetree source at all** (`dts_status`): `board.yml` can declare
//!   a SoC/variant that was never given real `.dts` files (confirmed real
//!   example: `ref_nrf54dk` declares `nrf54l05`/`nrf54l10`/an `nrf54l15`
//!   `xip`/`ns` split that board.yml lists but only one of those five
//!   combinations — bare `nrf54l15`/`cpuapp` — has a `.dts` file backing
//!   it). Proposing the other four fails loud, at CMake configure time —
//!   not silent, but still wrong information for `list_targets` to hand out.
//! - **Wrong revision-overlay shape applied** (`revision_is_backed`):
//!   Zephyr's board-revision mechanism auto-applies a revision-suffixed
//!   overlay/defconfig file *if one exists*, and silently falls back to the
//!   board's un-revisioned base files if it doesn't — so a (variant,
//!   revision) combination is only real if a matching file exists, never
//!   just because `board.yml` lists the revision's name. This one *is*
//!   silent, which is why decision 12 exists at all.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

// ---- board.yml schema (Zephyr's hardware model v2) -----------------------
//
// Only the fields this module actually needs. A real board.yml carries more
// (vendor, full_name, documentation links, ...) — deliberately not modeled,
// so a schema addition upstream doesn't break parsing here.

#[derive(Debug, Deserialize)]
struct BoardYml {
    board: BoardSection,
}

#[derive(Debug, Deserialize)]
struct BoardSection {
    name: String,
    #[serde(default)]
    socs: Vec<SocSection>,
    /// Nested under `board:`, not a sibling top-level key — confirmed
    /// against the real reference-dut repo's `board.yml` files (`ref_board`,
    /// `dut_dev`, `ref_nrf54dk`, `dut_demo`), all four of which nest it here.
    /// An earlier version of this module assumed a top-level `revision:`
    /// key instead, which silently discarded every real board's revision
    /// data instead of erroring — the exact kind of "succeeds while quietly
    /// wrong" failure this decision otherwise exists to prevent.
    #[serde(default)]
    revision: Option<RevisionSection>,
}

#[derive(Debug, Deserialize)]
struct SocSection {
    name: String,
    #[serde(default)]
    variants: Vec<VariantSection>,
}

/// A board variant. `cpucluster` lives *on the variant*, not on a separate
/// nesting level above it — confirmed against the real repo: `ref_nrf54dk`'s
/// `nrf54l15` SoC declares two variants (`xip`/`cpuflpr`, `ns`/`cpuapp`) each
/// with its own `cpucluster`, and a SoC can have zero variants at all
/// (`ref_nrf54dk`'s `nrf54l05`) — handled the same way an empty `variants`
/// list always was, as "one implicit unnamed variant, no cpucluster."
#[derive(Debug, Deserialize)]
struct VariantSection {
    name: String,
    #[serde(default)]
    cpucluster: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RevisionSection {
    #[serde(default)]
    default: Option<String>,
    #[serde(default)]
    revisions: Vec<RevisionEntry>,
}

#[derive(Debug, Deserialize)]
struct RevisionEntry {
    name: String,
}

/// A `snippets/<dir>/snippet.yml` file. Only `name` matters here — real
/// snippets add `EXTRA_CONF_FILE`/`EXTRA_DTC_OVERLAY_FILE` and more, which
/// this module doesn't need: it only has to know a snippet exists and what
/// it's called, to validate a call-time `-S` selection and pass it through
/// to `west build` unchanged.
#[derive(Debug, Deserialize)]
struct SnippetYml {
    name: String,
}

/// A parsed `board.yml`, plus the directory it lives in — needed later to
/// check whether a revision-suffixed overlay/defconfig file actually exists
/// there.
struct BoardDef {
    dir: PathBuf,
    yml: BoardYml,
}

/// One live-scanned, file-backing-validated buildable target. Every field
/// but `board`/`soc`/`app` is optional because not every board declares a
/// cpucluster, a variant, or a revision scheme at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Target {
    pub board: String,
    pub soc: String,
    pub cpucluster: Option<String>,
    pub variant: Option<String>,
    pub revision: Option<String>,
    pub app: String,
}

impl Target {
    /// The board qualifier string `west build -b` expects:
    /// `<board>[@<revision>]/<soc>[/<cpucluster>][/<variant>]`.
    pub fn board_qualifier(&self) -> String {
        let mut s = self.board.clone();
        if let Some(rev) = &self.revision {
            s.push('@');
            s.push_str(rev);
        }
        s.push('/');
        s.push_str(&self.soc);
        if let Some(c) = &self.cpucluster {
            s.push('/');
            s.push_str(c);
        }
        if let Some(v) = &self.variant {
            s.push('/');
            s.push_str(v);
        }
        s
    }

    /// `board_qualifier()` plus the app name, for a human-readable listing
    /// (error messages, `list_targets`' CLI text form) — not itself a valid
    /// `west build -b` argument.
    pub fn board_qualifier_with_app(&self) -> String {
        format!("{} app={}", self.board_qualifier(), self.app)
    }

    /// Per-target build directory name, satisfying
    /// `embarch-umbrella` decision 10's no-shared-build-dir
    /// rule without a human naming each one:
    /// `<board>-<variant-or-'default'>-<revision-or-'none'>-<app>[-<snippets>][-args<hash>]`.
    /// `snippets` (deduped by the caller — `resolve.rs` — but **in the
    /// caller's order**, which is load-bearing) is folded in here too: two
    /// builds of the same (board, variant, revision, app) with a different
    /// `-S` selection are different CMake configurations and must not share
    /// a build directory, same reasoning as every other axis in this name.
    /// **Two orderings of the same snippets are two such selections**,
    /// since west applies `-S` in order and reversals row 109 is a case
    /// where that order decides whether the image works at all; joining in
    /// order is what keeps them in separate directories. `extra_args`
    /// (arbitrary passthrough `west build` flags — see `build_command`) is
    /// folded in via a hash rather than joined verbatim: unlike snippet
    /// names, an arbitrary flag can contain characters unsafe in a
    /// directory name (`=`, `/`, quotes). Both lists preserve caller-given
    /// order; neither is sorted first. The hash is
    /// `extra_args_hash` — FNV-1a, spelled out in this crate — *not*
    /// `DefaultHasher`, whose output the standard library does not promise
    /// to keep stable across Rust releases (decision 19).
    pub fn build_dir_name(&self, snippets: &[String], extra_args: &[String]) -> String {
        let mut name = format!(
            "{}-{}-{}-{}",
            self.board,
            self.variant.as_deref().unwrap_or("default"),
            self.revision.as_deref().unwrap_or("none"),
            self.app
        );
        if !snippets.is_empty() {
            name.push('-');
            name.push_str(&snippets.join("_"));
        }
        if !extra_args.is_empty() {
            name.push_str(&format!("-args{:016x}", extra_args_hash(extra_args)));
        }
        name
    }
}

/// The `-args<hash>` segment of a build directory name (decision 19).
///
/// **FNV-1a (64-bit), written out here on purpose.** This value names a
/// directory on disk that a later run has to find again, so it has to be
/// fixed by *this crate* and nothing else. `std::collections::hash_map::
/// DefaultHasher` — what this used to be — documents its output as an
/// implementation detail that may change between Rust releases, so a
/// toolchain bump would silently rename every `-args*` directory: the next
/// build misses its cache, builds into a new directory beside the old one,
/// and the old one becomes an orphan that no selection reaches and that
/// `embarch-umbrella` decision 26 forbids pruning, because it belongs to a
/// still-valid target.
///
/// The encoding is **length-prefixed per argument**, so no arrangement of
/// separators inside the arguments can make two different lists hash the
/// same the way a plain join could (`["a", "b"]` vs `["a b"]`).
///
/// FNV-1a rather than a keyed SipHash: `extra_args` comes from this
/// machine's own project config, never from an untrusted caller, so there
/// is no hash-flooding threat to defend against — only accidental
/// collisions over a handful of short flag strings, which a 64-bit
/// avalanche hash covers — and FNV needs no dependency and no key to keep
/// in step with the on-disk names.
///
/// Changing this function renames directories. `build_dir_name_args_hash_
/// matches_a_hard_coded_literal` is the tripwire that makes that a failing
/// test rather than a silent orphaning.
fn extra_args_hash(extra_args: &[String]) -> u64 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    fn feed(mut h: u64, bytes: &[u8]) -> u64 {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(FNV_PRIME);
        }
        h
    }

    let mut h = FNV_OFFSET_BASIS;
    for arg in extra_args {
        h = feed(h, &(arg.len() as u64).to_le_bytes());
        h = feed(h, arg.as_bytes());
    }
    h
}

/// A project directory doesn't look Zephyr/west-shaped: no `boards/*/*.yml`
/// found at all (unrelated to whether any of them turned out file-backing
/// valid), or neither an `app/` nor an `apps/` directory exists at all
/// (decision 63) — distinct from *finding* one of those directories empty of
/// real apps, which is a legitimate "this repo has no buildable app yet" and
/// stays a plain empty target list, not an error.
#[derive(Debug)]
pub enum ScanError {
    NoBoardYml,
    NoAppDir,
    /// `board.yml` files were found but every (SoC, cluster, variant)
    /// candidate was dropped for lack of devicetree source (decision 86).
    /// One line per dropped candidate: the board, and the file(s) looked for.
    AllBoardsDropped(Vec<String>),
}

impl std::fmt::Display for ScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScanError::NoBoardYml => write!(
                f,
                "no board.yml files found under boards/ — this doesn't look like a Zephyr/west project"
            ),
            ScanError::NoAppDir => write!(
                f,
                "neither app/ nor apps/ found under the project's source_path — this doesn't look like a Zephyr/west project"
            ),
            ScanError::AllBoardsDropped(notes) => write!(
                f,
                "found board.yml files but no board has devicetree source Zephyr would accept, so no targets:\n  {}",
                notes.join("\n  ")
            ),
        }
    }
}

impl std::error::Error for ScanError {}

/// Live-scan `source_path` for every file-backing-validated (board, soc,
/// cpucluster, variant, revision, app) tuple. Pure filesystem + YAML reads —
/// no `west` invocation, so cheap enough to call on every request.
pub fn scan(source_path: &Path) -> Result<Vec<Target>, ScanError> {
    let boards = scan_boards(source_path);
    if boards.is_empty() {
        return Err(ScanError::NoBoardYml);
    }
    let apps = scan_apps(source_path)?;

    let socs = scan_soc_clusters(source_path);
    let mut targets = Vec::new();
    let mut notes = Vec::new();
    let mut survivors = 0usize;
    for board in &boards {
        let single_soc = board.yml.board.socs.len() == 1;
        for soc in &board.yml.board.socs {
            survivors += push_targets_for_soc(&mut targets, &mut notes, board, soc, single_soc, &apps, &socs);
        }
    }
    if survivors == 0 {
        return Err(ScanError::AllBoardsDropped(notes));
    }
    Ok(targets)
}

/// A SoC with no declared `variants` (e.g. `ref_nrf54dk`'s `nrf54l05`) gets
/// exactly one implicit variant — no name, no cpucluster — same posture an
/// empty list always had, just no longer requiring a separate nesting level
/// to express "this SoC has no cpucluster/variant split."
///
/// A variant literally named `default` (e.g. `dut_dev`, `dut_demo`) is
/// treated the same way — confirmed against the real repo, not assumed: its
/// name never appears in any board filename (`dut_dev_nrf54l15_cpuapp.dts`,
/// `_6.overlay`, `_7.overlay` — never `_default_...`), and the real board
/// qualifier `west` actually built with (`build/build_info.yml`'s
/// `qualifiers: 'nrf54l15/cpuapp'`) has no variant component at all. It's a
/// schema placeholder for "this SoC's cpucluster, no real variant split,"
/// not a selectable value — carrying it through as `Some("default")` would
/// make both file-backing lookups and the assembled `west build -b` qualifier
/// wrong (e.g. looking for a `_default_7.overlay` that doesn't exist, or
/// building `dut_dev/nrf54l15/cpuapp/default` instead of the real
/// `dut_dev/nrf54l15/cpuapp`).
///
/// A SoC that *does* declare named product variants can still have a real,
/// separately-buildable variant-less build for the same cpucluster —
/// confirmed against `ref_board`: `board.yml` declares three named variants
/// (`os`, `max_3led`, `max_5led`) under `nrf54l15`/`cpuapp`, but
/// `ref_board_nrf54l15_cpuapp.dts` (no variant suffix) also exists, and is
/// exactly what the real day-to-day static config builds
/// (`ref_board@2/nrf54l15/cpuapp`, no variant at all) — Zephyr's
/// board-qualifier variant component is always optional, declaring named
/// variants doesn't make selecting one mandatory. Without offering this
/// candidate too, `list_targets` would never surface the one target this
/// project's real config actually uses. One candidate is added per distinct
/// cpucluster already present among the named variants (skipping any
/// cpucluster a `default`-named variant already maps to `None` for, to avoid
/// a duplicate) — then every candidate, named or synthesized, still has to
/// pass `dts_status` below to survive at all.
///
/// Returns how many candidates had devicetree source behind them (before the
/// revision and app axes), and appends one line to `notes` per candidate that
/// did not (decision 86).
fn push_targets_for_soc(
    out: &mut Vec<Target>,
    notes: &mut Vec<String>,
    board: &BoardDef,
    soc: &SocSection,
    single_soc: bool,
    apps: &[String],
    socs: &SocClusters,
) -> usize {
    struct Selected<'a> {
        name: Option<&'a str>,
        cpucluster: Option<&'a str>,
    }
    // Decision 127: a board.yml that names no cpucluster takes them from the
    // SoC's own soc.yml, the way Zephyr's board qualifiers do.
    let board_names_cluster = soc.variants.iter().any(|v| v.cpucluster.is_some());
    let soc_clusters: &[String] = match socs.get(&soc.name) {
        Some(c) if !board_names_cluster => c,
        _ => &[],
    };
    let mut candidates: Vec<Selected> = if !soc_clusters.is_empty() {
        let mut all = Vec::new();
        for cluster in soc_clusters {
            all.push(Selected { name: None, cpucluster: Some(cluster.as_str()) });
            for v in soc.variants.iter().filter(|v| v.name != "default") {
                all.push(Selected { name: Some(v.name.as_str()), cpucluster: Some(cluster.as_str()) });
            }
        }
        all
    } else if soc.variants.is_empty() {
        vec![Selected { name: None, cpucluster: None }]
    } else {
        let named: Vec<Selected> = soc
            .variants
            .iter()
            .map(|v| Selected {
                name: (v.name != "default").then_some(v.name.as_str()),
                cpucluster: v.cpucluster.as_deref(),
            })
            .collect();

        let already_bare: std::collections::HashSet<Option<&str>> =
            named.iter().filter(|s| s.name.is_none()).map(|s| s.cpucluster).collect();
        let mut clusters: Vec<&str> = named.iter().filter_map(|s| s.cpucluster).collect();
        clusters.sort_unstable();
        clusters.dedup();

        let mut all = named;
        for cluster in clusters {
            if !already_bare.contains(&Some(cluster)) {
                all.push(Selected { name: None, cpucluster: Some(cluster) });
            }
        }
        all
    };

    // Every candidate — named, implicit, or synthesized bare — needs real
    // devicetree source behind it, independent of the revision axis. This
    // is the check that excludes `ref_nrf54dk`'s `nrf54l05`/`nrf54l10`/
    // `nrf54l15`-`xip`/`nrf54l15`-`ns`: board.yml declares all four, but none
    // has a `.dts` file, only bare `nrf54l15`/`cpuapp` does.
    candidates.retain(|c| {
        match dts_status(&board.dir, &board.yml.board.name, &soc.name, c.cpucluster, c.name, single_soc) {
            DtsStatus::Found => true,
            DtsStatus::Dropped(why) => {
                if !socs.contains_key(&soc.name) && c.cpucluster.is_none() {
                    notes.push(format!("{why}; found no soc.yml defining soc {}, so no CPU clusters to try", soc.name));
                } else {
                    notes.push(why);
                }
                false
            }
        }
    });
    let survivors = candidates.len();

    let revisions = candidate_revisions(&board.yml.board.revision);
    let default_revision = board.yml.board.revision.as_ref().and_then(|r| r.default.as_deref());

    for variant in &candidates {
        for revision in &revisions {
            let backed = revision_is_backed(
                &board.dir,
                &board.yml.board.name,
                &soc.name,
                variant.cpucluster,
                variant.name,
                revision.as_deref(),
                default_revision,
                single_soc,
            );
            if !backed {
                continue;
            }
            for app in apps {
                out.push(Target {
                    board: board.yml.board.name.clone(),
                    soc: soc.name.clone(),
                    cpucluster: variant.cpucluster.map(str::to_string),
                    variant: variant.name.map(str::to_string),
                    revision: revision.clone(),
                    app: app.clone(),
                });
            }
        }
    }
    survivors
}

/// SoC name -> CPU cluster names, from every `soc.yml` the scan can reach.
type SocClusters = std::collections::HashMap<String, Vec<String>>;

/// Reads CPU clusters from the Zephyr tree's `soc.yml` files (decision 127).
/// Looks under `<source>/soc`, `<source>/zephyr/soc` and `<source>/../zephyr/soc`
/// (the west workspace layout, where the project repo sits beside `zephyr/`).
/// A SoC listed with `cpuclusters:` maps to those names; anything else is absent.
fn scan_soc_clusters(source_path: &Path) -> SocClusters {
    let mut out = SocClusters::new();
    let roots = [
        source_path.join("soc"),
        source_path.join("zephyr").join("soc"),
        source_path.join("..").join("zephyr").join("soc"),
    ];
    for root in roots {
        let mut stack = vec![(root, 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if depth < 6 {
                        stack.push((path, depth + 1));
                    }
                } else if path.file_name().is_some_and(|n| n == "soc.yml") {
                    if let Ok(raw) = std::fs::read_to_string(&path) {
                        if let Ok(v) = serde_yaml::from_str::<serde_yaml::Value>(&raw) {
                            collect_soc_clusters(&v, &mut out);
                        }
                    }
                }
            }
        }
    }
    out
}

/// Walks a parsed `soc.yml`, recording every mapping that has a `name` and a
/// `cpuclusters` list of `name`s.
fn collect_soc_clusters(v: &serde_yaml::Value, out: &mut SocClusters) {
    match v {
        serde_yaml::Value::Mapping(m) => {
            let name = m.get("name").and_then(|n| n.as_str());
            let clusters = m.get("cpuclusters").and_then(|c| c.as_sequence());
            if let (Some(name), Some(clusters)) = (name, clusters) {
                let names: Vec<String> = clusters
                    .iter()
                    .filter_map(|c| c.get("name").and_then(|n| n.as_str()).map(str::to_string))
                    .collect();
                if !names.is_empty() {
                    out.entry(name.to_string()).or_insert(names);
                }
            }
            for (_, child) in m {
                collect_soc_clusters(child, out);
            }
        }
        serde_yaml::Value::Sequence(seq) => {
            for child in seq {
                collect_soc_clusters(child, out);
            }
        }
        _ => {}
    }
}

/// `<board>[_<soc>][_<cpucluster>][_<variant>]` — the file stem Zephyr
/// looks for. `with_soc = false` is the shortened form Zephyr accepts only
/// for a board declaring exactly one SoC (`dts.cmake`'s
/// `BOARD_<board>_SINGLE_SOC` branch, decision 86).
fn board_stem(board: &str, soc: &str, cpucluster: Option<&str>, variant: Option<&str>, with_soc: bool) -> String {
    let mut stem = board.to_string();
    if with_soc {
        stem.push('_');
        stem.push_str(soc);
    }
    if let Some(c) = cpucluster {
        stem.push('_');
        stem.push_str(c);
    }
    if let Some(v) = variant {
        stem.push('_');
        stem.push_str(v);
    }
    stem
}

enum DtsStatus {
    Found,
    /// Why the candidate was dropped, one line naming board and files.
    Dropped(String),
}

/// Whether devicetree source Zephyr would accept exists for a (soc,
/// cpucluster, variant) combination — the real gate on whether it can build
/// at all, independent of the revision axis `revision_is_backed` covers. See
/// the module doc for the real `ref_nrf54dk` finding this exists to catch.
///
/// Mirrors `zephyr/cmake/modules/dts.cmake`: `<board>_<soc>….dts` always;
/// the shortened `<board>….dts` only for a single-SoC board (a multi-SoC
/// board with one is Zephyr's `FATAL_ERROR`), and never together with the
/// long one (Zephyr's "conflicting file names" error). Decision 86.
fn dts_status(
    board_dir: &Path,
    board: &str,
    soc: &str,
    cpucluster: Option<&str>,
    variant: Option<&str>,
    single_soc: bool,
) -> DtsStatus {
    let long = format!("{}.dts", board_stem(board, soc, cpucluster, variant, true));
    let short = format!("{}.dts", board_stem(board, soc, cpucluster, variant, false));
    let has_long = board_dir.join(&long).exists();
    let has_short = board_dir.join(&short).exists();
    match (has_long, has_short, single_soc) {
        (true, true, true) => DtsStatus::Dropped(format!(
            "board '{board}' (soc {soc}): both {long} and {short} exist; Zephyr refuses conflicting file names, keep one"
        )),
        (_, true, false) => DtsStatus::Dropped(format!(
            "board '{board}' (soc {soc}): {short} found but the board declares multiple SoCs, so Zephyr refuses the shortened name; use {long}"
        )),
        (true, _, _) | (_, true, true) => DtsStatus::Found,
        (false, false, true) => {
            DtsStatus::Dropped(format!("board '{board}' (soc {soc}): looked for {long} or {short}, found neither"))
        }
        (false, false, false) => DtsStatus::Dropped(format!("board '{board}' (soc {soc}): looked for {long}, not found")),
    }
}

/// Every revision worth considering: the declared default (even if
/// `revisions` doesn't separately list it) plus every declared revision.
/// A board with no `revision:` section at all has exactly one "revision" —
/// `None`, meaning the axis doesn't apply.
fn candidate_revisions(revision: &Option<RevisionSection>) -> Vec<Option<String>> {
    match revision {
        None => vec![None],
        Some(r) => {
            let mut names: Vec<String> = r.revisions.iter().map(|e| e.name.clone()).collect();
            if let Some(default) = &r.default {
                if !names.contains(default) {
                    names.push(default.clone());
                }
            }
            if names.is_empty() {
                vec![None]
            } else {
                names.into_iter().map(Some).collect()
            }
        }
    }
}

/// The mechanical safety check this decision exists for: Zephyr's
/// board-revision mechanism auto-applies a revision-suffixed
/// overlay/defconfig file *if one exists*, and silently falls back to the
/// board's un-revisioned base files if it doesn't. So a (variant, revision)
/// combination is only real if the default revision applies (implicitly
/// backed by the base files) or a matching revision-suffixed file exists —
/// never just because `board.yml` lists the revision's name.
///
/// **The "default revision is automatically backed" shortcut only applies
/// when `variant` is `None`.** Confirmed necessary against `ref_board`'s
/// real `revision.cmake`: it declares default revision `"1"`, but its own
/// custom logic hard-errors if a named product variant (`os`, `max_3led`,
/// `max_5led`) is built at any revision *other than* `evt1` — variants there
/// aren't just cosmetically tied to hardware revision, they're revision-
/// gated by name, deliberately, in code this module can't (and per decision
/// 12's own "pure filesystem + YAML reads" scope, shouldn't try to)
/// interpret. A board using `format: custom` opts out of Zephyr's default
/// per-revision-file convention entirely, so treating "this is the declared
/// default revision" as sufficient for *every* variant is an assumption
/// that only holds for the variant-less axis: the default revision's whole
/// point (per that repo's own comment) is being the one "no-override"
/// revision — safe because it carries no per-variant coupling — while
/// naming a product variant re-introduces exactly the coupling that default
/// was safe from. Requiring an explicit revision-suffixed file for any
/// named variant, even at the default revision, is the conservative
/// posture consistent with decision 12's original purpose: erring toward
/// fewer, correct proposals rather than more, unverifiable ones.
#[allow(clippy::too_many_arguments)]
fn revision_is_backed(
    board_dir: &Path,
    board: &str,
    soc: &str,
    cpucluster: Option<&str>,
    variant: Option<&str>,
    revision: Option<&str>,
    default_revision: Option<&str>,
    single_soc: bool,
) -> bool {
    let Some(revision) = revision else {
        // No revision axis for this board at all — always backed by the
        // plain base files.
        return true;
    };
    if variant.is_none() && Some(revision) == default_revision {
        return true;
    }

    // A single-SoC board may use the shortened stem here too (decision 86).
    let suffix = revision.replace('.', "_");
    let mut stems = vec![board_stem(board, soc, cpucluster, variant, true)];
    if single_soc {
        stems.push(board_stem(board, soc, cpucluster, variant, false));
    }
    stems.iter().any(|stem| {
        [".overlay", ".defconfig"]
            .iter()
            .any(|ext| board_dir.join(format!("{stem}_{suffix}{ext}")).exists())
    })
}

/// Every `board.yml`/`.yaml` under `source_path/boards`, recursively — not
/// just one level deep, since real repos nest boards under a vendor
/// directory (`boards/<vendor>/<board>/<board>.yml`). Files that don't
/// parse as a board definition (wrong shape, or genuinely not one) are
/// skipped rather than treated as an error — a `boards/` directory
/// legitimately holds other YAML too.
fn scan_boards(source_path: &Path) -> Vec<BoardDef> {
    let boards_dir = source_path.join("boards");
    let mut out = Vec::new();
    let mut stack = vec![boards_dir];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let is_yaml = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e == "yml" || e == "yaml");
            if !is_yaml {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Ok(yml) = serde_yaml::from_str::<BoardYml>(&raw) {
                out.push(BoardDef {
                    dir: path.parent().map(Path::to_path_buf).unwrap_or(dir.clone()),
                    yml,
                });
            }
        }
    }
    out
}

/// The two conventional west app-directory names, checked in this order
/// (decision 63). `apps/` (plural) is listed second but **wins a same-name
/// collision** in `app_dir` below — see that function's doc.
const APP_DIR_NAMES: [&str; 2] = ["app", "apps"];

/// `<source_path>/<app>` — the directory a given app's `CMakeLists.txt`,
/// snippets, and `app_path` actually live under, checked against whichever
/// of `app/`/`apps/` (decision 63) really has a `CMakeLists.txt` for that
/// name.
///
/// **On a same-name collision — `app` present under both `app/<name>` and
/// `apps/<name>`** — `apps/` wins: it's the newer, plural convention this
/// decision added support for, and picking one deterministically beats
/// guessing which the caller meant. This only matters for the pathological
/// case of one repo maintaining two directories with an identically-named
/// app in each; the ordinary case (a repo uses exactly one of the two) never
/// reaches the collision branch at all.
///
/// Falls back to `app/<name>` if neither has a real `CMakeLists.txt` for it
/// (shouldn't happen for a name that came out of `scan_apps`, which already
/// filtered on that).
fn app_dir(source_path: &Path, app: &str) -> PathBuf {
    for name in ["apps", "app"] {
        let candidate = source_path.join(name).join(app);
        if candidate.join("CMakeLists.txt").is_file() {
            return candidate;
        }
    }
    source_path.join("app").join(app)
}

/// Every snippet name declared under `<app dir>/<app>/snippets`
/// (`app_dir` above), recursively — matching Zephyr's own `snippets.py`
/// (`os.walk` under a snippet root, not a fixed one-level nesting), since a
/// `snippet.yml`'s directory nesting depth isn't itself meaningful.
/// Confirmed against a real target repo: ten snippets (`ble-shell`,
/// `release`, `factory-test`, `datalogging_cli`, `charging-state`, `wdt31`,
/// `sensor01-evk`, `sensor01-evt-3led`, `sensor01-evt-5led`, `max_signal`)
/// all one level deep, but not assumed to always be. The name comes from `snippet.yml`'s
/// own `name:` field, not the directory name — they match by convention in
/// every real example here, but Zephyr doesn't require it.
///
/// Only `<app dir>/<app>/snippets` is scanned, not `boards/**/snippets` or a
/// workspace-wide `snippets/` root — both real Zephyr snippet locations this
/// module doesn't yet cover, since the real repo only uses the former.
fn scan_snippets(source_path: &Path, app: &str) -> Vec<String> {
    let snippets_dir = app_dir(source_path, app).join("snippets");
    let mut out = Vec::new();
    let mut stack = vec![snippets_dir];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.file_name().and_then(|n| n.to_str()) != Some("snippet.yml") {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Ok(yml) = serde_yaml::from_str::<SnippetYml>(&raw) {
                out.push(yml.name);
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Every `<CMakeLists.txt>`-backed app directory name under `source_path`
/// (decision 63): both `app/` and `apps/` are scanned, and either alone is
/// enough — a repo using only one of the two conventional names still gets
/// its real apps back. **Neither directory existing at all** is refused
/// (`ScanError::NoAppDir`), kept distinguishable from "one of them exists
/// but holds no real app subdirectory", which is a legitimate empty `Vec`
/// and not an error — the caller needs to tell "this repo isn't laid out the
/// way this scanner expects" apart from "this repo really has nothing
/// buildable yet".
fn scan_apps(source_path: &Path) -> Result<Vec<String>, ScanError> {
    let present: Vec<&str> = APP_DIR_NAMES
        .iter()
        .copied()
        .filter(|name| source_path.join(name).is_dir())
        .collect();
    if present.is_empty() {
        return Err(ScanError::NoAppDir);
    }

    let mut apps: Vec<String> = present
        .into_iter()
        .flat_map(|name| {
            let dir = source_path.join(name);
            let entries = std::fs::read_dir(&dir).into_iter().flatten().flatten();
            entries
                .filter(|e| e.path().is_dir() && e.path().join("CMakeLists.txt").is_file())
                .filter_map(|e| e.file_name().into_string().ok())
                .collect::<Vec<_>>()
        })
        .collect();
    apps.sort();
    apps.dedup();
    Ok(apps)
}

/// Narrows `targets` by whatever subset of `board`/`variant`/`revision`/`app`
/// is given. Never guesses: exactly one match proceeds, zero or more than
/// one is an error (decision 12) — the caller decides how to
/// report each case (`Selection::NoMatch` lists nothing to fall back to
/// beyond the full scan; `Selection::Ambiguous` carries exactly the
/// narrowed remainder, not the full unfiltered list).
#[derive(Debug)]
pub enum Selection {
    Ambiguous(Vec<Target>),
    NoMatch,
}

pub fn select(
    targets: &[Target],
    board: Option<&str>,
    variant: Option<&str>,
    revision: Option<&str>,
    app: Option<&str>,
) -> Result<Target, Selection> {
    let filtered: Vec<Target> = targets
        .iter()
        .filter(|t| board.is_none_or(|b| t.board == b))
        .filter(|t| variant.is_none_or(|v| t.variant.as_deref() == Some(v)))
        .filter(|t| revision.is_none_or(|r| t.revision.as_deref() == Some(r)))
        .filter(|t| app.is_none_or(|a| t.app == a))
        .cloned()
        .collect();

    match filtered.len() {
        1 => Ok(filtered.into_iter().next().expect("len == 1")),
        0 => Err(Selection::NoMatch),
        _ => Err(Selection::Ambiguous(filtered)),
    }
}

/// `<build dir>/zephyr/zephyr.<ext>`, per `flash_format` — the standard
/// `west build` output layout, same convention a `discovery = "static"`
/// project's `artifact_path` already assumes by hand.
pub fn artifact_path(build_dir: &Path, flash_format: &str) -> PathBuf {
    build_dir.join("zephyr").join(format!("zephyr.{flash_format}"))
}

#[derive(Deserialize)]
struct Domains {
    default: String,
    domains: Vec<Domain>,
    #[serde(default)]
    flash_order: Vec<String>,
}

fn domains_in_flash_order<'a>(domains: &'a Domains, domains_file: &Path) -> Result<Vec<&'a Domain>> {
    if domains.flash_order.is_empty() {
        return Ok(domains.domains.iter().collect());
    }
    domains
        .flash_order
        .iter()
        .map(|name| {
            domains.domains.iter().find(|d| &d.name == name).with_context(|| {
                format!(
                    "{} names `{name}` in its flash_order but lists no domain by that name",
                    domains_file.display()
                )
            })
        })
        .collect()
}

#[derive(Deserialize)]
struct Domain {
    name: String,
    build_dir: PathBuf,
}

fn read_domains(domains_file: &Path) -> Result<Domains> {
    let raw = std::fs::read_to_string(domains_file)
        .with_context(|| format!("failed to read {}", domains_file.display()))?;
    serde_yaml::from_str(&raw)
        .with_context(|| format!("{} does not parse as sysbuild's domains file", domains_file.display()))
}

pub fn sysbuild_images(build_dir: &Path, flash_format: &str) -> Result<Option<Vec<PathBuf>>> {
    let domains_file = build_dir.join("domains.yaml");
    if !domains_file.is_file() {
        return Ok(None);
    }
    let domains = read_domains(&domains_file)?;
    if domains.domains.is_empty() {
        anyhow::bail!("{} lists no domains, so there is no image to flash", domains_file.display());
    }
    let mut images = Vec::new();
    for domain in domains_in_flash_order(&domains, &domains_file)? {
        let zephyr_dir = domain.build_dir.join("zephyr");
        let signed = zephyr_dir.join(format!("zephyr.signed.{flash_format}"));
        let plain = zephyr_dir.join(format!("zephyr.{flash_format}"));
        if signed.is_file() {
            images.push(signed);
        } else if plain.is_file() {
            images.push(plain);
        } else {
            anyhow::bail!(
                "{} lists domain `{}` but neither {} nor {} exists",
                domains_file.display(),
                domain.name,
                signed.display(),
                plain.display()
            );
        }
    }
    Ok(Some(images))
}

/// Where the application image's signed MCUboot image is, given the
/// artifact path a build resolved for flashing (`<build dir>/zephyr/zephyr.<ext>`)
/// and the signed image's file name (decision 81).
///
/// **Sysbuild-aware, by reading what sysbuild wrote rather than assuming a
/// layout.** A sysbuild build puts each image in its own directory and
/// records them in `<build dir>/domains.yaml`, whose `default` names the
/// application; the signed image is that domain's `zephyr/<file_name>`.
/// With no `domains.yaml` the build is single-image and the signed image sits
/// beside the flash artifact. A `domains.yaml` that does not say which domain
/// is the application is an error, not a guess.
pub fn signed_image_path(artifact_path: &Path, file_name: &str) -> Result<PathBuf> {
    let zephyr_dir = artifact_path.parent().unwrap_or(Path::new(""));
    let domains_file = zephyr_dir.parent().map(|build_dir| build_dir.join("domains.yaml"));
    let Some(domains_file) = domains_file.filter(|f| f.is_file()) else {
        return Ok(zephyr_dir.join(file_name));
    };

    let domains = read_domains(&domains_file)?;
    let app = domains.domains.iter().find(|d| d.name == domains.default).with_context(|| {
        format!(
            "{} names `{}` as its default domain but lists no domain by that name",
            domains_file.display(),
            domains.default
        )
    })?;
    Ok(app.build_dir.join("zephyr").join(file_name))
}

/// Every real snippet name declared for `target`'s app — see `scan_snippets`
/// for what's scanned and why. Exposed separately from `Target` itself
/// (rather than as one of its fields) because a snippet selection isn't part
/// of the (board, soc, cpucluster, variant, revision, app) tuple `select`
/// narrows: it's an independent, purely additive build flag, validated
/// against this list at `build_command` call time instead.
pub fn available_snippets(source_path: &Path, app: &str) -> Vec<String> {
    scan_snippets(source_path, app)
}

/// The `west build` argv for a resolved target: `west build [extra_args...]
/// -b <qualifier> -S <snippet> [-S <snippet> ...] -d <build_dir>
/// <app_path>`. One repeated `-S` per snippet — confirmed against the real
/// `west build` argument parser (`-S`/`--snippet`, `action='append'`), not a
/// single comma-joined value. `extra_args` is opaque, unvalidated passthrough
/// — arbitrary `west build` flags (e.g. `-p always` for a pristine rebuild),
/// the same posture `discovery = "static"`'s hand-authored `build_command`
/// already has for its whole argv (decision 5): there's no fixed set of
/// "valid" west flags to check against, unlike `snippets`, which really can
/// be validated against real files. Inserted right after the `build`
/// subcommand, matching the shape a real hand-run `west build -p always -b
/// ...` invocation has, not appended at the end.
pub fn build_command(
    west_binary: &Path,
    target: &Target,
    snippets: &[String],
    extra_args: &[String],
    build_dir: &Path,
    app_path: &Path,
) -> Vec<String> {
    let mut cmd = vec![west_binary.display().to_string(), "build".to_string()];
    cmd.extend(extra_args.iter().cloned());
    cmd.push("-b".to_string());
    cmd.push(target.board_qualifier());
    for snippet in snippets {
        cmd.push("-S".to_string());
        cmd.push(snippet.clone());
    }
    cmd.push("-d".to_string());
    cmd.push(build_dir.display().to_string());
    cmd.push(app_path.display().to_string());
    cmd
}

fn context_result<T>(r: Result<T, ScanError>, source_path: &Path) -> Result<T> {
    r.with_context(|| format!("{} does not look like a Zephyr/west project", source_path.display()))
}

/// Convenience wrapper returning `anyhow::Result` for callers that just want
/// a single error type (MCP tool / CLI handlers), rather than matching on
/// `ScanError` themselves.
pub fn scan_or_err(source_path: &Path) -> Result<Vec<Target>> {
    context_result(scan(source_path), source_path)
}

/// Public so callers resolving a real filesystem path for an already-known
/// app name (e.g. `resolve.rs`'s `west build <app_path>` argument) use the
/// same `app/`-vs-`apps/` resolution `scan`/`scan_snippets` do, rather than
/// re-hardcoding `app/<name>` (decision 63).
pub fn app_path(source_path: &Path, app: &str) -> PathBuf {
    app_dir(source_path, app)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Builds a synthetic repo tree modeling `ref_board`'s real current
    /// shape (checked directly against `boards/nordic/ref_board/board.yml`
    /// and its sibling files, not reconstructed from memory — an earlier
    /// version of this fixture modeled a since-stale shape with four
    /// variants and default revision `"2"`; both this fixture and the
    /// behavior it tests were corrected together after re-checking the real
    /// files): one SoC/cpucluster, three named product variants (`os`,
    /// `max_3led`, `max_5led`), default revision `"1"`, and a real,
    /// separately-buildable variant-less ("bare") build for the same
    /// cpucluster — `ref_board_nrf54l15_cpuapp.dts` exists alongside each
    /// variant's own `.dts`, and the real day-to-day static config builds
    /// exactly this bare target (`ref_board@2/nrf54l15/cpuapp`, no
    /// variant).
    ///
    /// The revision-backing shape mirrors a real, verified finding
    /// (`ref_board`'s own `revision.cmake`): the bare target is backed at
    /// its default revision `"1"` (no override needed) and explicitly at
    /// `"2"` (`ref_board_nrf54l15_cpuapp_2.overlay`), but *not* at `"evt1"`
    /// — that revision has no board behind it without a product variant
    /// selected. Named variants are the opposite: `revision.cmake` hard-
    /// errors unless a named variant is built at exactly `"evt1"`, so **the
    /// default-revision shortcut must not apply to a named variant at
    /// all** — modeled here by giving only `os` a real `_evt1.overlay` and
    /// no `_1`/`_2` file for any variant, and giving `max_3led`/`max_5led`
    /// no revision-suffixed file whatsoever (declared in `board.yml`, never
    /// actually backed at any revision — the same "don't trust the
    /// declared list" lesson the original fixture's `os_5led` taught).
    fn write_synthetic_repo(root: &Path) {
        let board_dir = root.join("boards/acme/ref_board");
        fs::create_dir_all(&board_dir).unwrap();
        fs::write(
            board_dir.join("ref_board.yml"),
            r#"
board:
  name: ref_board
  socs:
    - name: nrf54l15
      variants:
        - name: os
          cpucluster: cpuapp
        - name: max_3led
          cpucluster: cpuapp
        - name: max_5led
          cpucluster: cpuapp
  revision:
    format: custom
    default: "1"
    revisions:
      - name: "1"
      - name: "2"
      - name: "evt1"
"#,
        )
        .unwrap();

        // Devicetree source: the bare (variant-less) build and all three
        // named variants each have real .dts files — every one of these
        // four combinations is buildable at all, just not at every revision.
        for stem in [
            "ref_board_nrf54l15_cpuapp",
            "ref_board_nrf54l15_cpuapp_os",
            "ref_board_nrf54l15_cpuapp_max_3led",
            "ref_board_nrf54l15_cpuapp_max_5led",
        ] {
            fs::write(board_dir.join(format!("{stem}.dts")), "").unwrap();
        }

        // Bare + revision "2" is explicitly backed (matches the real static
        // config's actual day-to-day build). Bare has no "evt1" overlay —
        // that revision only exists as a product-tier variant.
        fs::write(board_dir.join("ref_board_nrf54l15_cpuapp_2.overlay"), "").unwrap();
        // Only "os" actually has a real evt1 overlay — matches the real
        // finding: not every variant board.yml declares is really backed at
        // any revision. "max_3led"/"max_5led" get none at all, deliberately.
        fs::write(board_dir.join("ref_board_nrf54l15_cpuapp_os_evt1.overlay"), "").unwrap();

        let app_dir = root.join("app/reference-dut");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("CMakeLists.txt"), "").unwrap();
    }

    #[test]
    fn bare_target_is_backed_at_default_and_explicit_revision_but_not_evt1() {
        let dir = tempfile_dir();
        write_synthetic_repo(dir.path());
        let targets = scan(dir.path()).unwrap();

        let bare_revisions: std::collections::BTreeSet<_> = targets
            .iter()
            .filter(|t| t.variant.is_none())
            .map(|t| t.revision.clone().unwrap())
            .collect();
        assert_eq!(
            bare_revisions,
            ["1", "2"].into_iter().map(String::from).collect(),
            "{targets:#?}"
        );
    }

    #[test]
    fn named_variant_is_never_backed_by_the_default_revision_shortcut() {
        let dir = tempfile_dir();
        write_synthetic_repo(dir.path());
        let targets = scan(dir.path()).unwrap();

        // "os" is declared at "1"/"2"/"evt1" but only really backed at
        // "evt1" — the default-revision shortcut ("1" is the default) must
        // not apply just because board.yml lists it, since a named variant
        // has no base-file fallback the way a bare build does.
        let os_revisions: std::collections::BTreeSet<_> = targets
            .iter()
            .filter(|t| t.variant.as_deref() == Some("os"))
            .map(|t| t.revision.clone().unwrap())
            .collect();
        assert_eq!(os_revisions, ["evt1"].into_iter().map(String::from).collect(), "{targets:#?}");
    }

    #[test]
    fn unbacked_variant_revision_combo_never_appears() {
        let dir = tempfile_dir();
        write_synthetic_repo(dir.path());
        let targets = scan(dir.path()).unwrap();

        // "max_3led"/"max_5led" are declared in board.yml with real .dts
        // files (so they're buildable in principle) but have no
        // revision-suffixed overlay/defconfig at any revision — must never
        // appear, unlike naively trusting board.yml's declared revision list.
        let bogus = targets
            .iter()
            .any(|t| matches!(t.variant.as_deref(), Some("max_3led") | Some("max_5led")));
        assert!(!bogus, "{targets:#?}");
    }

    #[test]
    fn no_board_yml_is_not_zephyr_west() {
        let dir = tempfile_dir();
        fs::create_dir_all(dir.path().join("app/foo")).unwrap();
        assert!(scan(dir.path()).is_err());
    }

    fn write_single_board(root: &Path) {
        let board_dir = root.join("boards/acme/single");
        fs::create_dir_all(&board_dir).unwrap();
        fs::write(
            board_dir.join("single.yml"),
            "board:\n  name: single\n  socs:\n    - name: nrf54l15\n",
        )
        .unwrap();
        fs::write(board_dir.join("single_nrf54l15.dts"), "").unwrap();
    }

    /// Decision 63: `apps/` (plural) scans exactly like `app/` (singular).
    #[test]
    fn apps_dir_plural_scans_like_app_singular() {
        let dir = tempfile_dir();
        write_single_board(dir.path());
        let app_dir = dir.path().join("apps/widget");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("CMakeLists.txt"), "").unwrap();

        let targets = scan(dir.path()).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].app, "widget");
    }

    /// Decision 63: neither `app/` nor `apps/` existing at all is a distinct
    /// error, never silently indistinguishable from "found no apps" (a
    /// legitimate empty `Vec` when one of the two directories exists but has
    /// no real app subdirectory — see `both_dirs_present_merges_and_apps_wins_a_collision`
    /// and `one_app_dir_present_but_empty_is_a_plain_empty_result`).
    #[test]
    fn neither_app_dir_is_a_distinct_error_from_found_no_apps() {
        let dir = tempfile_dir();
        write_single_board(dir.path());
        match scan(dir.path()) {
            Err(ScanError::NoAppDir) => {}
            other => panic!("expected ScanError::NoAppDir, got {other:?}"),
        }
    }

    #[test]
    fn one_app_dir_present_but_empty_is_a_plain_empty_result() {
        let dir = tempfile_dir();
        write_single_board(dir.path());
        fs::create_dir_all(dir.path().join("app")).unwrap();

        let targets = scan(dir.path()).unwrap();
        assert_eq!(targets, vec![], "{targets:#?}");
    }

    /// Decision 63: both `app/` and `apps/` present merges their real apps,
    /// and a same-name collision resolves to `apps/`'s copy deterministically
    /// rather than either an error or an arbitrary pick.
    #[test]
    fn both_dirs_present_merges_and_apps_wins_a_collision() {
        let dir = tempfile_dir();
        write_single_board(dir.path());

        let widget_app = dir.path().join("app/widget");
        fs::create_dir_all(&widget_app).unwrap();
        fs::write(widget_app.join("CMakeLists.txt"), "").unwrap();

        let widget_apps = dir.path().join("apps/widget");
        fs::create_dir_all(&widget_apps).unwrap();
        fs::write(widget_apps.join("CMakeLists.txt"), "").unwrap();
        // Marker only `apps/widget` carries, to prove app_path resolves here.
        fs::create_dir_all(widget_apps.join("snippets/only-in-apps")).unwrap();
        fs::write(widget_apps.join("snippets/only-in-apps/snippet.yml"), "name: only-in-apps\n").unwrap();

        let extra_app = dir.path().join("apps/extra");
        fs::create_dir_all(&extra_app).unwrap();
        fs::write(extra_app.join("CMakeLists.txt"), "").unwrap();

        let targets = scan(dir.path()).unwrap();
        let apps: std::collections::BTreeSet<_> = targets.iter().map(|t| t.app.clone()).collect();
        assert_eq!(
            apps,
            ["extra", "widget"].into_iter().map(String::from).collect(),
            "{targets:#?}"
        );

        assert_eq!(app_path(dir.path(), "widget"), widget_apps);
        let snippets = scan_snippets(dir.path(), "widget");
        assert_eq!(snippets, vec!["only-in-apps".to_string()]);
    }

    /// Regression test using the real reference-dut repo's actual
    /// `boards/nordic/dut_dev/board.yml` content verbatim (checked directly
    /// against the repo, not reconstructed from memory) plus its real
    /// per-revision overlay files, no synthetic simplification. Guards two
    /// real bugs an earlier version of this module had, both found only by
    /// checking against the real repo: a variant literally named `default`
    /// must not appear in the assembled filename stem or board qualifier
    /// (it's a schema placeholder here, not a real product variant — its
    /// name never appears in any real board filename), and `revision` lives
    /// under `board:`, not as a top-level sibling key.
    #[test]
    fn real_dut_dev_board_yml_resolves_every_real_revision() {
        let dir = tempfile_dir();
        let board_dir = dir.path().join("boards/nordic/dut_dev");
        fs::create_dir_all(&board_dir).unwrap();
        fs::write(
            board_dir.join("board.yml"),
            r#"
board:
  name: dut_dev
  full_name: Reference DUT Development Board
  vendor: nordic
  socs:
    - name: nrf54l15
      variants:
        - name: default
          cpucluster: cpuapp
  revision:
    format: number
    default: "3"
    exact: true
    revisions:
      - name: "3"
      - name: "6"
      - name: "7"
"#,
        )
        .unwrap();
        fs::write(board_dir.join("dut_dev_nrf54l15_cpuapp.dts"), "").unwrap();
        for rev in ["6", "7"] {
            fs::write(board_dir.join(format!("dut_dev_nrf54l15_cpuapp_{rev}.overlay")), "").unwrap();
        }
        let app_dir = dir.path().join("app/reference-dut");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("CMakeLists.txt"), "").unwrap();

        let targets = scan(dir.path()).unwrap();
        let revisions: std::collections::BTreeSet<_> =
            targets.iter().map(|t| t.revision.clone().unwrap()).collect();
        assert_eq!(
            revisions,
            ["3", "6", "7"].into_iter().map(String::from).collect(),
            "{targets:#?}"
        );
        assert!(targets.iter().all(|t| t.variant.is_none()), "{targets:#?}");

        let picked = select(&targets, None, None, Some("7"), None).unwrap();
        assert_eq!(picked.board_qualifier(), "dut_dev@7/nrf54l15/cpuapp");
    }

    #[test]
    fn select_narrows_to_singleton() {
        let dir = tempfile_dir();
        write_synthetic_repo(dir.path());
        let targets = scan(dir.path()).unwrap();

        let picked = select(&targets, None, Some("os"), Some("evt1"), None).unwrap();
        assert_eq!(picked.variant.as_deref(), Some("os"));
        assert_eq!(picked.revision.as_deref(), Some("evt1"));
    }

    #[test]
    fn select_with_no_filters_is_ambiguous_when_more_than_one_target_exists() {
        let dir = tempfile_dir();
        write_synthetic_repo(dir.path());
        let targets = scan(dir.path()).unwrap();

        match select(&targets, None, None, None, None) {
            Err(Selection::Ambiguous(remaining)) => assert_eq!(remaining.len(), targets.len()),
            other => panic!("expected Ambiguous, got {other:?}"),
        }
    }

    #[test]
    fn select_narrows_a_singleton_variant_without_it_being_typed() {
        // A SoC with no variants declared at all (real example: ref_nrf54dk's
        // nrf54l05) gets exactly one implicit variant — no name, no
        // cpucluster — so board/variant/revision/app never has to be typed
        // to disambiguate it.
        let dir = tempfile_dir();
        let board_dir = dir.path().join("boards/acme/single");
        fs::create_dir_all(&board_dir).unwrap();
        fs::write(
            board_dir.join("single.yml"),
            r#"
board:
  name: single
  socs:
    - name: nrf54l15
"#,
        )
        .unwrap();
        fs::write(board_dir.join("single_nrf54l15.dts"), "").unwrap();
        let app_dir = dir.path().join("app/dev");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("CMakeLists.txt"), "").unwrap();

        let targets = scan(dir.path()).unwrap();
        assert_eq!(targets.len(), 1);
        let picked = select(&targets, None, None, None, None).unwrap();
        assert_eq!(picked.board, "single");
        assert_eq!(picked.variant, None);
        assert_eq!(picked.revision, None);
    }

    fn write_soc_board(root: &Path, board_yml: &str, dts: &str) {
        let board_dir = root.join("boards/acme/socb");
        fs::create_dir_all(&board_dir).unwrap();
        fs::write(board_dir.join("board.yml"), board_yml).unwrap();
        fs::write(board_dir.join(dts), "").unwrap();
        let app_dir = root.join("app/dev");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("CMakeLists.txt"), "").unwrap();
    }

    const SOC_YML: &str = r#"
family:
  - name: nrf54l
    series:
      - name: nrf54l
        socs:
          - name: nrf54l15
            cpuclusters:
              - name: cpuapp
              - name: cpuflpr
"#;

    #[test]
    fn cluster_from_soc_yml_when_board_yml_lists_only_the_soc() {
        let dir = tempfile_dir();
        write_soc_board(dir.path(), "board:\n  name: socb\n  socs:\n    - name: nrf54l15\n", "socb_nrf54l15_cpuapp.dts");
        let soc_dir = dir.path().join("zephyr/soc/nordic/nrf54l");
        fs::create_dir_all(&soc_dir).unwrap();
        fs::write(soc_dir.join("soc.yml"), SOC_YML).unwrap();
        let targets = scan(dir.path()).unwrap();
        assert_eq!(targets.len(), 1, "{targets:#?}");
        assert_eq!(targets[0].board_qualifier(), "socb/nrf54l15/cpuapp");
    }

    #[test]
    fn board_yml_clusters_win_over_soc_yml() {
        let dir = tempfile_dir();
        write_soc_board(
            dir.path(),
            "board:\n  name: socb\n  socs:\n    - name: nrf54l15\n      variants:\n        - name: default\n          cpucluster: cpuflpr\n",
            "socb_nrf54l15_cpuflpr.dts",
        );
        let soc_dir = dir.path().join("soc/nordic");
        fs::create_dir_all(&soc_dir).unwrap();
        fs::write(soc_dir.join("soc.yml"), SOC_YML).unwrap();
        let targets = scan(dir.path()).unwrap();
        assert_eq!(targets.len(), 1, "{targets:#?}");
        assert_eq!(targets[0].cpucluster.as_deref(), Some("cpuflpr"));
    }

    #[test]
    fn no_soc_yml_keeps_the_drop_message_and_says_so() {
        let dir = tempfile_dir();
        write_soc_board(dir.path(), "board:\n  name: socb\n  socs:\n    - name: nrf54l15\n", "socb_nrf54l15_cpuapp.dts");
        match scan(dir.path()) {
            Err(ScanError::AllBoardsDropped(notes)) => {
                assert!(notes[0].contains("found neither"), "{notes:?}");
                assert!(notes[0].contains("found no soc.yml"), "{notes:?}");
            }
            other => panic!("expected AllBoardsDropped, got {other:?}"),
        }
    }

    #[test]
    fn soc_with_no_dts_backing_at_all_yields_no_targets() {
        // Real example this guards: ref_nrf54dk's board.yml declares
        // nrf54l05 with no variants at all, but the real repo has no
        // ref_nrf54dk_nrf54l05.dts file — must yield zero targets for that
        // SoC, not one bogus implicit-variant target that would fail at
        // CMake configure time.
        let dir = tempfile_dir();
        let board_dir = dir.path().join("boards/acme/nodts");
        fs::create_dir_all(&board_dir).unwrap();
        fs::write(
            board_dir.join("nodts.yml"),
            r#"
board:
  name: nodts
  socs:
    - name: nrf54l05
"#,
        )
        .unwrap();
        let app_dir = dir.path().join("app/dev");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("CMakeLists.txt"), "").unwrap();

        match scan(dir.path()) {
            Err(ScanError::AllBoardsDropped(notes)) => {
                assert_eq!(notes.len(), 1, "{notes:?}");
                assert!(notes[0].contains("nodts_nrf54l05.dts"), "{notes:?}");
                assert!(notes[0].contains("nodts.dts"), "{notes:?}");
            }
            other => panic!("expected AllBoardsDropped, got {other:?}"),
        }
    }

    #[test]
    fn named_variant_with_no_dts_is_excluded_but_sibling_with_dts_survives() {
        // Real example this guards: ref_nrf54dk's nrf54l15 SoC declares two
        // variants (xip/cpuflpr, ns/cpuapp) that board.yml lists but that
        // have no .dts file at all — only a *bare* (no-variant) cpuapp .dts
        // exists. list_targets must offer exactly that bare target, not the
        // two declared-but-unbacked variants.
        let dir = tempfile_dir();
        let board_dir = dir.path().join("boards/acme/mixed");
        fs::create_dir_all(&board_dir).unwrap();
        fs::write(
            board_dir.join("mixed.yml"),
            r#"
board:
  name: mixed
  socs:
    - name: nrf54l15
      variants:
        - name: xip
          cpucluster: cpuflpr
        - name: ns
          cpucluster: cpuapp
"#,
        )
        .unwrap();
        // Only the bare cpuapp .dts is real — neither "xip"/cpuflpr nor
        // "ns"/cpuapp variant has its own .dts.
        fs::write(board_dir.join("mixed_nrf54l15_cpuapp.dts"), "").unwrap();
        let app_dir = dir.path().join("app/dev");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("CMakeLists.txt"), "").unwrap();

        let targets = scan(dir.path()).unwrap();
        assert_eq!(targets.len(), 1, "{targets:#?}");
        assert_eq!(targets[0].cpucluster.as_deref(), Some("cpuapp"));
        assert_eq!(targets[0].variant, None);
    }

    /// Writes a board dir the way upstream single-SoC boards lay it out
    /// (`<board>.dts`, `<board>_defconfig`, a `board.yml` with `socs`) plus
    /// one app, and returns the repo root's board dir.
    fn write_board_repo(root: &Path, yml: &str, files: &[&str]) -> PathBuf {
        let board_dir = root.join("boards/acme/brd");
        fs::create_dir_all(&board_dir).unwrap();
        fs::write(board_dir.join("board.yml"), yml).unwrap();
        for f in files {
            fs::write(board_dir.join(f), "").unwrap();
        }
        let app_dir = root.join("app/dev");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("CMakeLists.txt"), "").unwrap();
        board_dir
    }

    const ONE_SOC: &str = "board:\n  name: brd\n  socs:\n    - name: stm32g0b1xx\n";

    /// Decision 86: an upstream-shaped single-SoC board (`<board>.dts`, no
    /// `<board>_<soc>.dts`) yields its target.
    #[test]
    fn single_soc_board_with_shortened_dts_yields_its_target() {
        let dir = tempfile_dir();
        write_board_repo(dir.path(), ONE_SOC, &["brd.dts", "brd_defconfig"]);
        let targets = scan(dir.path()).unwrap();
        assert_eq!(targets.len(), 1, "{targets:#?}");
        assert_eq!(targets[0].board, "brd");
        assert_eq!(targets[0].soc, "stm32g0b1xx");
        assert_eq!(targets[0].cpucluster, None);
    }

    /// Decision 86: Zephyr's own `FATAL_ERROR` — a multi-SoC board may not
    /// use the shortened name — becomes a named reason, not a target.
    #[test]
    fn multi_soc_board_with_shortened_dts_is_refused_with_a_reason() {
        let dir = tempfile_dir();
        let yml = "board:\n  name: brd\n  socs:\n    - name: a1\n    - name: b2\n";
        write_board_repo(dir.path(), yml, &["brd.dts"]);
        match scan(dir.path()) {
            Err(ScanError::AllBoardsDropped(notes)) => {
                assert_eq!(notes.len(), 2, "{notes:?}");
                assert!(notes[0].contains("multiple SoCs") && notes[0].contains("brd.dts"), "{notes:?}");
            }
            other => panic!("expected AllBoardsDropped, got {other:?}"),
        }
    }

    /// Decision 86: both stems present is Zephyr's "conflicting file names"
    /// error; the board is refused by name.
    #[test]
    fn single_soc_board_with_both_dts_names_is_refused_by_name() {
        let dir = tempfile_dir();
        write_board_repo(dir.path(), ONE_SOC, &["brd.dts", "brd_stm32g0b1xx.dts"]);
        match scan(dir.path()) {
            Err(ScanError::AllBoardsDropped(notes)) => {
                assert_eq!(notes.len(), 1, "{notes:?}");
                assert!(notes[0].contains("board 'brd'") && notes[0].contains("conflicting"), "{notes:?}");
            }
            other => panic!("expected AllBoardsDropped, got {other:?}"),
        }
    }

    /// Decision 86: one dropped board among live ones is not an error; only
    /// "every candidate dropped" is.
    #[test]
    fn a_dropped_board_beside_a_live_one_is_not_an_error() {
        let dir = tempfile_dir();
        write_board_repo(dir.path(), ONE_SOC, &["brd.dts"]);
        write_single_board(dir.path());
        let targets = scan(dir.path()).unwrap();
        assert_eq!(targets.len(), 2, "{targets:#?}");
    }

    /// Decision 86: `revision_is_backed` accepts the shortened revision
    /// overlay for a single-SoC board, and not for a multi-SoC one.
    #[test]
    fn shortened_revision_overlay_backs_a_single_soc_board_only() {
        let dir = tempfile_dir();
        let board_dir = write_board_repo(dir.path(), ONE_SOC, &["brd.dts", "brd_2.overlay"]);
        assert!(revision_is_backed(&board_dir, "brd", "stm32g0b1xx", None, None, Some("2"), Some("1"), true));
        assert!(!revision_is_backed(&board_dir, "brd", "stm32g0b1xx", None, None, Some("2"), Some("1"), false));
        assert!(!revision_is_backed(&board_dir, "brd", "stm32g0b1xx", None, None, Some("3"), Some("1"), true));
    }

    #[test]
    fn single_soc_board_with_revisions_keeps_its_shortened_revision() {
        let dir = tempfile_dir();
        let yml = "board:\n  name: brd\n  socs:\n    - name: stm32g0b1xx\n  revision:\n    default: \"1\"\n    revisions:\n      - name: \"1\"\n      - name: \"2\"\n";
        write_board_repo(dir.path(), yml, &["brd.dts", "brd_2.overlay"]);
        let revs: Vec<_> = scan(dir.path()).unwrap().into_iter().map(|t| t.revision).collect();
        assert_eq!(revs.len(), 2, "{revs:?}");
    }

    #[test]
    fn board_qualifier_formats_correctly() {
        let t = Target {
            board: "ref_board".into(),
            soc: "nrf54l15".into(),
            cpucluster: Some("cpuapp".into()),
            variant: Some("os_5led".into()),
            revision: Some("evt1".into()),
            app: "reference-dut".into(),
        };
        assert_eq!(t.board_qualifier(), "ref_board@evt1/nrf54l15/cpuapp/os_5led");
    }

    #[test]
    fn board_qualifier_omits_absent_axes() {
        let t = Target {
            board: "dut_dev".into(),
            soc: "nrf54l15".into(),
            cpucluster: Some("cpuapp".into()),
            variant: None,
            revision: None,
            app: "reference-dut".into(),
        };
        assert_eq!(t.board_qualifier(), "dut_dev/nrf54l15/cpuapp");
    }

    #[test]
    fn build_dir_name_is_stable_and_unique_per_target() {
        let a = Target {
            board: "ref_board".into(),
            soc: "nrf54l15".into(),
            cpucluster: Some("cpuapp".into()),
            variant: Some("os_5led".into()),
            revision: Some("evt1".into()),
            app: "widget".into(),
        };
        assert_eq!(a.build_dir_name(&[], &[]), "ref_board-os_5led-evt1-widget");
    }

    #[test]
    fn build_dir_name_folds_in_snippets_so_they_dont_share_a_build_dir() {
        let a = Target {
            board: "ref_board".into(),
            soc: "nrf54l15".into(),
            cpucluster: Some("cpuapp".into()),
            variant: Some("os_5led".into()),
            revision: Some("evt1".into()),
            app: "widget".into(),
        };
        let snippets = vec!["ble-shell".to_string(), "wdt31".to_string()];
        assert_eq!(
            a.build_dir_name(&snippets, &[]),
            "ref_board-os_5led-evt1-widget-ble-shell_wdt31"
        );
        assert_ne!(a.build_dir_name(&snippets, &[]), a.build_dir_name(&[], &[]));
        // And the *order* is part of the name, because it is part of the
        // image: `-S ble-shell -S wdt31` and `-S wdt31 -S ble-shell` are two
        // builds (reversals row 109), so they get two directories.
        let reversed = vec!["wdt31".to_string(), "ble-shell".to_string()];
        assert_ne!(
            a.build_dir_name(&snippets, &[]),
            a.build_dir_name(&reversed, &[]),
            "two snippet orderings share a build directory and would overwrite each other"
        );
    }

    #[test]
    fn build_dir_name_folds_in_extra_args_so_they_dont_share_a_build_dir() {
        let a = Target {
            board: "ref_board".into(),
            soc: "nrf54l15".into(),
            cpucluster: Some("cpuapp".into()),
            variant: None,
            revision: Some("2".into()),
            app: "widget".into(),
        };
        let with_pristine = vec!["-p".to_string(), "always".to_string()];
        assert_ne!(a.build_dir_name(&[], &with_pristine), a.build_dir_name(&[], &[]));
        // Stable for the same input — within this process. That is all this
        // assertion proves, and it is why the test below exists as well:
        // `DefaultHasher` satisfied this one too, while renaming every
        // directory on a toolchain bump.
        assert_eq!(a.build_dir_name(&[], &with_pristine), a.build_dir_name(&[], &with_pristine));
    }

    /// The tripwire for decision 19's stability promise. Unlike the
    /// same-process `assert_eq!` above — which a toolchain-dependent hash
    /// passes just as happily — this pins the hash to a **literal computed
    /// once and written down**, so any change to `extra_args_hash` (a
    /// different algorithm, a different encoding, a different constant)
    /// fails here instead of silently renaming every `-args*` build
    /// directory already on disk and orphaning it.
    ///
    /// If this fails, the fix is almost never "update the literal".
    #[test]
    fn build_dir_name_args_hash_matches_a_hard_coded_literal() {
        let a = Target {
            board: "ref_board".into(),
            soc: "nrf54l15".into(),
            cpucluster: Some("cpuapp".into()),
            variant: None,
            revision: Some("2".into()),
            app: "widget".into(),
        };
        let with_pristine = vec!["-p".to_string(), "always".to_string()];
        assert_eq!(
            a.build_dir_name(&[], &with_pristine),
            "ref_board-default-2-widget-args6222ab5e7fce6ae9"
        );

        // The raw hash, for the two shapes the encoding is chosen to keep
        // apart: length-prefixing each argument means no arrangement of
        // separators inside one can collide with a longer list.
        assert_eq!(extra_args_hash(&with_pristine), 0x6222_ab5e_7fce_6ae9);
        assert_eq!(extra_args_hash(&["-p".to_string()]), 0x9b94_0bd3_27fb_f12a);
        assert_ne!(
            extra_args_hash(&["-p always".to_string()]),
            extra_args_hash(&with_pristine)
        );
        // Empty is never used (`build_dir_name` skips the segment), but the
        // basis is part of the pinned definition.
        assert_eq!(extra_args_hash(&[]), 0xcbf2_9ce4_8422_2325);
    }

    #[test]
    fn build_command_places_extra_args_right_after_the_build_subcommand() {
        let t = Target {
            board: "dut_dev".into(),
            soc: "nrf54l15".into(),
            cpucluster: Some("cpuapp".into()),
            variant: None,
            revision: Some("7".into()),
            app: "widget".into(),
        };
        let cmd = build_command(
            Path::new("/venv/bin/west"),
            &t,
            &["ble-shell".to_string()],
            &["-p".to_string(), "always".to_string()],
            Path::new("/repo/build"),
            Path::new("/repo/app/widget"),
        );
        // Matches the real, hand-run invocation this feature is modeled on:
        // `west build -p always -b dut_dev@7/nrf54l15/cpuapp -S ble-shell -d
        // <dir> <app>`.
        assert_eq!(
            cmd,
            vec![
                "/venv/bin/west",
                "build",
                "-p",
                "always",
                "-b",
                "dut_dev@7/nrf54l15/cpuapp",
                "-S",
                "ble-shell",
                "-d",
                "/repo/build",
                "/repo/app/widget",
            ]
        );
    }

    #[test]
    fn scan_snippets_finds_every_real_snippet_regardless_of_nesting() {
        let dir = tempfile_dir();
        let app_dir = dir.path().join("app/widget");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("CMakeLists.txt"), "").unwrap();

        // One level deep, matching the real repo's layout.
        let ble_dir = dir.path().join("app/widget/snippets/ble-shell");
        fs::create_dir_all(&ble_dir).unwrap();
        fs::write(ble_dir.join("snippet.yml"), "name: ble-shell\n").unwrap();

        // Nested two levels deep — must still be found, since Zephyr's own
        // scanner (`os.walk`) doesn't assume a fixed depth either.
        let nested_dir = dir.path().join("app/widget/snippets/datalogging_cli/boards");
        fs::create_dir_all(&nested_dir).unwrap();
        fs::write(
            dir.path()
                .join("app/widget/snippets/datalogging_cli/snippet.yml"),
            "name: datalogging_cli\n",
        )
        .unwrap();

        let boards_dir = dir.path().join("boards/acme/single");
        fs::create_dir_all(&boards_dir).unwrap();
        fs::write(
            boards_dir.join("single.yml"),
            "board:\n  name: single\n  socs:\n    - name: nrf54l15\n",
        )
        .unwrap();

        let found = available_snippets(dir.path(), "widget");
        assert_eq!(found, vec!["ble-shell".to_string(), "datalogging_cli".to_string()]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>());
    }

    #[test]
    fn a_single_image_build_keeps_its_signed_image_beside_the_flash_artifact() {
        let dir = tempfile_dir();
        let artifact = dir.path().join("build/zephyr/zephyr.hex");
        assert_eq!(
            signed_image_path(&artifact, "zephyr.signed.bin").unwrap(),
            dir.path().join("build/zephyr/zephyr.signed.bin")
        );
    }

    #[test]
    fn a_sysbuild_build_keeps_it_in_the_default_domains_own_directory() {
        let dir = tempfile_dir();
        let build = dir.path().join("build");
        fs::create_dir_all(&build).unwrap();
        fs::write(
            build.join("domains.yaml"),
            format!(
                "default: blinky\nbuild_dir: {b}\ndomains:\n  - name: mcuboot\n    build_dir: {b}/mcuboot\n  \
                 - name: blinky\n    build_dir: {b}/blinky\nflash_order:\n  - mcuboot\n  - blinky\n",
                b = build.display().to_string().replace('\\', "/")
            ),
        )
        .unwrap();
        let artifact = build.join("zephyr/zephyr.hex");
        let found = signed_image_path(&artifact, "zephyr.signed.bin").unwrap();
        assert_eq!(found, PathBuf::from(format!("{}/blinky", build.display().to_string().replace('\\', "/"))).join("zephyr/zephyr.signed.bin"));

        fs::write(build.join("domains.yaml"), "default: app\ndomains:\n  - name: mcuboot\n    build_dir: /x\n").unwrap();
        let err = signed_image_path(&artifact, "zephyr.signed.bin").unwrap_err();
        assert!(format!("{err:#}").contains("`app`"), "{err:#}");
    }

    // Minimal tempdir helper — avoids pulling in the `tempfile` crate for a
    // handful of tests. Cleans up via Drop, same guarantee `tempfile` gives.
    struct TempDir(PathBuf);
    impl TempDir {
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn tempfile_dir() -> TempDir {
        let mut base = std::env::temp_dir();
        let unique = format!(
            "embarch-api-zephyr-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        base.push(unique);
        fs::create_dir_all(&base).unwrap();
        TempDir(base)
    }
}
