use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::Mutex as AsyncMutex;

use crate::verdict::{self, Record, Verdict};

/// Cap on captured stdout/stderr text handed back through MCP, so a runaway
/// build log doesn't blow up the tool response.
///
/// This bounds the **retained log bytes**: head plus tail together never
/// exceed it. The one marker line describing the cut sits on top of it, as
/// it always has — the cap is not doubled by the split.
///
/// `pub` so `tests/build_capture.rs` can size its fixtures against the real
/// cap instead of restating 65536 and drifting from it.
pub const OUTPUT_CAP_BYTES: usize = 64 * 1024;

/// The share of [`OUTPUT_CAP_BYTES`] spent on the *head* of an over-cap log;
/// the rest goes to the tail.
///
/// A Zephyr build's first error is usually the actionable one and everything
/// after it is cascade, so the head has to survive — but the tail carries the
/// failing recipe and the final summary, which is where a reader looks first.
/// 16 KB is far more than one compiler diagnostic plus the `cmake`/Kconfig
/// preamble it follows, and cheap against the 48 KB left for the tail.
pub const OUTPUT_HEAD_BYTES: usize = 16 * 1024;

/// Everything a build actually needs to run, independent of whether it came
/// from a `discovery = "static"` project (today's fully-static schema) or a
/// `discovery = "zephyr-west"` project's live, per-call target resolution
/// (`resolve.rs`, decision 12) — `build.rs` itself doesn't
/// know or care which produced it.
pub struct BuildPlan {
    /// Locks per distinct build output, not just per project: two different
    /// targets of the same `zephyr-west` project (different board/variant)
    /// build into different directories and shouldn't serialize against
    /// each other, only against themselves.
    pub lock_key: String,
    /// Working directory the build command runs in.
    pub cwd: PathBuf,
    /// Full argv, program included (split via `.split_first()` below).
    pub command: Vec<String>,
    pub artifact_path: PathBuf,
    pub timeout_secs: u64,
    pub env: HashMap<String, String>,
    /// The provenance file dropped beside the build output, or `None` where
    /// the directory is already self-describing (decision
    /// 19). `Some` only for a `zephyr-west` target, whose directory *name*
    /// is lossy: `extra_args` is folded into it as a hash, and `-` is legal
    /// inside a board, app and snippet name, so the name cannot be parsed
    /// back into the selection that produced it. A `static` project resolves
    /// no selection at all and dev-bench builds into west's default `build/`.
    pub manifest: Option<TargetManifest>,
}

/// The resolved selection, and the per-target build directory it is written
/// into as [`TARGET_MANIFEST_NAME`].
pub struct TargetManifest {
    /// The build directory itself — `BuildPlan::cwd` is the *source* tree
    /// for a `zephyr-west` build (`west build -d` is absolute), and
    /// `artifact_path` is a file well inside the output, so neither of them
    /// names this.
    pub dir: PathBuf,
    /// **The same `serde_json::Value` the tool response echoes back as its
    /// descriptor**, not a second serialization of the same facts: a
    /// directory's provenance and the answer the caller was given cannot
    /// then drift apart.
    pub target: serde_json::Value,
}

/// What a build directory's provenance file is called.
pub const TARGET_MANIFEST_NAME: &str = "target.json";

/// Tolerance absorbing wall-clock read jitter between the parent's
/// pre-spawn `SystemTime::now()` and whatever clock stamped the child's
/// file write — observed on WSL2 as the child's mtime landing a few ms
/// *before* the parent's own timestamp (Hyper-V/WSL2 clock-sync jitter
/// between two reads taken microseconds apart, not mtime-resolution
/// truncation). A build takes at least seconds, so this grace can't mask a
/// genuinely stale artifact from a previous run.
pub const FRESHNESS_CLOCK_GRACE: Duration = Duration::from_millis(500);

pub struct BuildOutcome {
    pub timed_out: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub artifact_path: PathBuf,
    pub artifact_fresh: bool,
    /// Wall-clock time from spawn to exit (or to the kill).
    pub seconds: f64,
    /// The whole log, both pipes in the order they were read, untruncated;
    /// `None` only if it could not be written (decision 102).
    pub log_path: Option<PathBuf>,
    /// What the log says, read out of it: warnings, the first error, the
    /// linker's memory table, test results (decision 102).
    pub verdict: Verdict,
    /// `true` when this log printed no memory table (nothing relinked) and
    /// `verdict.memory` is the previous build's, read from its record.
    pub memory_from_previous_build: bool,
    pub atlas_load: Option<String>,
}

impl BuildOutcome {
    pub fn build_succeeded(&self) -> bool {
        !self.timed_out && self.exit_code == Some(0)
    }

    pub fn ready_to_flash(&self) -> bool {
        self.build_succeeded() && self.artifact_fresh
    }

    /// Why this build cannot be flashed, **in the words a person reads
    /// first** — including the compiler's own first error where there is
    /// one.
    ///
    /// Added 2026-09-19 after watching a real failure: the message that
    /// reached `embarch-ui`'s build card was *"did not produce a fresh
    /// artifact, so nothing was flashed. west exited Some(1)."* Two things
    /// wrong with it, and the second is the one that matters.
    ///
    /// **`Some(1)` is a Rust `Option`'s debug formatting in front of an
    /// engineer.** An exit code has two honest readings — a status, or "no
    /// status, because the process was killed" — and `{:?}` renders the
    /// distinction as syntax nobody outside this codebase can parse.
    ///
    /// **It never said what broke.** The compiler's error was on screen, 35
    /// lines up a 104-line console, while the banner — the thing read first
    /// and the thing quoted into a bug report — described only the shape of
    /// the failure. So this scans the captured output for the first
    /// `error:` line and puts it in the sentence. The whole log is still
    /// there; this is about which line arrives without scrolling.
    ///
    /// A cascade is not summarised: only the *first* error is quoted,
    /// because in a C build every one after it is usually a consequence of
    /// it, and the first is the one to go fix.
    pub fn failure_reason(&self) -> String {
        let what = if self.timed_out {
            "it timed out".to_string()
        } else if self.exit_code != Some(0) {
            match self.exit_code {
                Some(code) => format!("the build command exited {code}"),
                // No code at all: killed by a signal, or never reported one.
                None => "the build command was terminated without an exit code".to_string(),
            }
        } else {
            "the build reported success but left no fresh artifact".to_string()
        };

        match self.first_error_line() {
            Some(line) => format!("{what} — {line}"),
            None => what,
        }
    }

    /// The first line of captured output that looks like a compiler
    /// diagnostic. `stderr` first, since that is where a toolchain puts
    /// them, falling back to `stdout` because ninja interleaves.
    ///
    /// Matched on `"error:"` rather than on a parsed format: this reads
    /// gcc, clang, `cmake`, Kconfig and `west` itself, none of which share
    /// a grammar, and a wrong guess here costs a worse message rather than
    /// a wrong build.
    fn first_error_line(&self) -> Option<String> {
        [self.stderr.as_str(), self.stdout.as_str()]
            .into_iter()
            .flat_map(|text| text.lines())
            .find(|line| line.contains("error:"))
            .map(|line| line.trim().to_string())
    }
}

/// Per-project build locks, so two overlapping build/build_and_flash calls
/// for the same project can't stomp the same output directory. Separate
/// concern from Core's own hardware lock (USB contention) — this guards the
/// build workspace only.
#[derive(Default)]
pub struct BuildLocks {
    locks: StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    /// Where the cross-process lock files live; `None` is the default
    /// (`<temp dir>/embarch-build-locks`). See [`BuildLocks::with_lock_dir`].
    lock_dir: Option<PathBuf>,
}

/// How often a caller that has to wait re-tries the file lock. Polling
/// `File::try_lock` instead of a blocking `lock` keeps the wait cancel-safe
/// (a dropped future simply stops polling) and parks no runtime thread.
const LOCK_POLL: Duration = Duration::from_millis(200);

impl BuildLocks {
    pub fn new() -> BuildLocks {
        BuildLocks::default()
    }

    /// A `BuildLocks` whose cross-process lock files live in `dir` instead of
    /// the default. Two `BuildLocks` (in one process or two) serialize on a
    /// key only when they share a lock directory; tests use this to stay out
    /// of the shared one.
    pub fn with_lock_dir(dir: PathBuf) -> BuildLocks {
        BuildLocks { lock_dir: Some(dir), ..BuildLocks::default() }
    }

    #[doc(hidden)]
    pub fn run_build_path_for_test(&self, key: &str) -> PathBuf {
        self.lock_path(key)
    }

    fn lock_path(&self, key: &str) -> PathBuf {
        let dir = self
            .lock_dir
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("embarch-build-locks"));
        dir.join(format!("{}.lock", key_file_stem(key)))
    }

    /// Takes the in-process mutex, then the OS advisory lock on the key's
    /// file. Returns both guards and a note when another process made the
    /// caller wait. The OS releases the file lock when the holder exits or
    /// is killed, so a dead holder never blocks the next build.
    async fn acquire(
        &self,
        key: &str,
        sink: Option<&LineSink>,
    ) -> Result<(tokio::sync::OwnedMutexGuard<()>, std::fs::File, Option<String>)> {
        let guard = self.lock_for(key).lock_owned().await;
        let path = self.lock_path(key);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("failed to create build lock dir {}", dir.display()))?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("failed to open build lock {}", path.display()))?;
        let mut waited_since: Option<std::time::Instant> = None;
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {
                    if waited_since.is_none() {
                        waited_since = Some(std::time::Instant::now());
                        let msg = format!(
                            "another process is already building {key}; waiting for it to finish"
                        );
                        tracing::warn!("{msg}");
                        if let Some(sink) = sink {
                            sink(BuildStream::Stderr, &msg);
                        }
                    }
                    tokio::time::sleep(LOCK_POLL).await;
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(e).with_context(|| {
                        format!("failed to lock build lock {}", path.display())
                    });
                }
            }
        }
        let note = waited_since.map(|t| {
            format!(
                "note: waited {:.1}s for another process's build of {key} to finish\n",
                t.elapsed().as_secs_f64()
            )
        });
        Ok((guard, file, note))
    }

    fn lock_for(&self, key: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self.locks.lock().expect("build locks poisoned");
        locks
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    pub async fn run_build(&self, plan: &BuildPlan) -> Result<BuildOutcome> {
        let (_guard, _file, note) = self.acquire(&plan.lock_key, None).await?;
        let mut outcome = run_build_locked(plan, None).await?;
        if let Some(note) = note {
            outcome.stderr.insert_str(0, &note);
        }
        Ok(outcome)
    }

    /// The same build, with each line of output handed to `sink` as it
    /// arrives as well as accumulated into the returned [`BuildOutcome`].
    ///
    /// **Added for a reader who is waiting**, not for a caller who wants
    /// the text: `embarch-ui` shows a build as a phase of a run in
    /// progress, and a Zephyr build is tens of seconds of silence otherwise.
    /// `run_build` above is unchanged and is still the right call for
    /// `embarch-api`'s MCP tools, where nothing is watching and the whole
    /// log is one response field.
    ///
    /// The sink sees **every** line, including ones the returned text drops
    /// to [`OUTPUT_CAP_BYTES`]: truncation exists to bound a tool response,
    /// and a live reader is not a tool response. It is called from the
    /// drain task, so it must not block.
    pub async fn run_build_streaming(
        &self,
        plan: &BuildPlan,
        sink: LineSink,
    ) -> Result<BuildOutcome> {
        let (_guard, _file, note) = self.acquire(&plan.lock_key, Some(&sink)).await?;
        let mut outcome = run_build_locked(plan, Some(sink)).await?;
        if let Some(note) = note {
            outcome.stderr.insert_str(0, &note);
        }
        Ok(outcome)
    }
}

/// Which of the child's two pipes a line came out of. Kept distinct all the
/// way to the sink because a Zephyr build puts its warnings and its errors
/// on stderr and its progress on stdout, and a reader wants them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildStream {
    Stdout,
    Stderr,
}

/// Where a streaming build's lines go. `Arc<dyn Fn>` rather than a generic:
/// both drain tasks share one sink and each is a `tokio::spawn`, so it has
/// to be cloneable, `Send + Sync` and `'static` — which a closure captured
/// by value would not be.
pub type LineSink = Arc<dyn Fn(BuildStream, &str) + Send + Sync>;

/// A file name for a build key: a readable prefix for a person looking in
/// the directory, plus a hash of the whole key so two keys that sanitize
/// alike stay apart. FNV-1a by hand: `DefaultHasher` is not promised stable
/// across compiler versions, and `embarch-ui` and `embarch-api` may be built
/// by different ones yet must agree on the file.
pub fn key_file_stem(key: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in key.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let readable: String = key
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .take(48)
        .collect();
    format!("{readable}-{hash:016x}")
}

/// What a build's whole log is called inside its build directory.
pub const LOG_NAME: &str = "embarch-build.log";
/// What its [`Record`] is called beside it.
pub const RECORD_NAME: &str = "embarch-build.json";

/// Where a plan's log and record go (decision 102): inside its build
/// directory, beside `target.json`, when the plan names one and it exists;
/// otherwise a per-key file under `<temp dir>/embarch-build-logs/`, because
/// a `static` project's default build directory is its own command's
/// business and a directory no build produced is not created to hold a log.
/// `pub` so a `vs` comparison finds another build's record the same way.
pub fn log_location(plan: &BuildPlan) -> (PathBuf, PathBuf) {
    match plan.manifest.as_ref().map(|m| &m.dir).filter(|d| d.is_dir()) {
        Some(dir) => (dir.join(LOG_NAME), dir.join(RECORD_NAME)),
        None => {
            let dir = std::env::temp_dir().join("embarch-build-logs");
            let stem = key_file_stem(&plan.lock_key);
            (dir.join(format!("{stem}.log")), dir.join(format!("{stem}.json")))
        }
    }
}

/// Keeps the first [`OUTPUT_HEAD_BYTES`] and the last
/// `OUTPUT_CAP_BYTES - OUTPUT_HEAD_BYTES` of a captured stream, dropping the
/// middle behind a marker that says how much went and what was kept. Under
/// the cap the text is returned untouched and unmarked.
///
/// **Both cuts land on a UTF-8 character boundary, and that is the whole
/// point**: slicing a `str` at an index inside a codepoint **panics**, so a
/// build whose log happens to cross either offset mid-`é` would take the MCP
/// server down rather than return a truncated log. The head cut rounds
/// *down* to a boundary and the tail cut rounds *up*, so an adjustment can
/// only ever drop bytes — head plus tail stays within the cap by
/// construction.
///
/// `pub` so `tests/build_capture.rs` can hold both boundaries directly as
/// well as through a real child process.
pub fn truncate_log(s: String) -> String {
    if s.len() <= OUTPUT_CAP_BYTES {
        return s;
    }
    let original_len = s.len();
    let head_end = floor_char_boundary(&s, OUTPUT_HEAD_BYTES);
    let tail_start = ceil_char_boundary(&s, original_len - (OUTPUT_CAP_BYTES - OUTPUT_HEAD_BYTES));
    // `tail_start` starts strictly above `OUTPUT_HEAD_BYTES` whenever the log
    // is over the cap, and rounding only moves the two further apart, so the
    // kept halves never overlap and something is always dropped.
    let dropped = tail_start - head_end;
    let head_len = head_end;
    let tail_len = original_len - tail_start;
    format!(
        "{head}\n...[{dropped} bytes dropped from the middle of a {original_len}-byte log; \
         kept the first {head_len} and last {tail_len}, cap {OUTPUT_CAP_BYTES}]...\n{tail}",
        head = &s[..head_end],
        tail = &s[tail_start..],
    )
}

/// The largest character boundary at or below `i`. `str::floor_char_boundary`
/// is still unstable, and a UTF-8 codepoint is at most 4 bytes, so this walks
/// at most 3 steps.
fn floor_char_boundary(s: &str, i: usize) -> usize {
    if i >= s.len() {
        return s.len();
    }
    (0..=i)
        .rev()
        .find(|&j| s.is_char_boundary(j))
        .expect("index 0 is always a character boundary")
}

/// The smallest character boundary at or above `i`.
fn ceil_char_boundary(s: &str, i: usize) -> usize {
    (i..=s.len())
        .find(|&j| s.is_char_boundary(j))
        .unwrap_or(s.len())
}

/// Drains a child stream line-by-line **as bytes**, not as UTF-8 text.
///
/// `AsyncBufReadExt::lines()`/`next_line()` decode each line as UTF-8 and
/// return `Err(InvalidData)` on the first byte that isn't — and the caller
/// here used to treat that identically to a clean EOF (`while let Ok(Some(..))
/// = ...`), so a single stray non-UTF-8 byte anywhere in the log silently
/// ended the drain and dropped everything after it, with no error and no
/// marker. `read_until(b'\n', ..)` has no such failure mode: it hands back
/// raw bytes regardless of their encoding, so a toolchain emitting a
/// latin-1 path or a stray control byte only ever costs that one line, not
/// the rest of the compiler output.
///
/// Each line is decoded with [`String::from_utf8`] first; only a line that
/// actually fails gets the lossy fallback (`from_utf8_lossy`, substituting
/// U+FFFD), and only then is it counted. Every replaced line is named in a
/// summary marker appended to the end of the capture, in the same
/// "arithmetic that adds back up" style [`truncate_log`]'s marker uses, so a
/// caller relying on the returned text ever being silently wrong sees that
/// it happened instead of an output that merely looks complete.
async fn drain_stream<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    sink: Option<(LineSink, BuildStream)>,
    combined: Arc<StdMutex<String>>,
) -> String {
    let mut reader = BufReader::new(reader);
    let mut out = String::new();
    let mut raw = Vec::new();
    let mut bad_lines: Vec<usize> = Vec::new();
    let mut line_no = 0usize;
    loop {
        raw.clear();
        match reader.read_until(b'\n', &mut raw).await {
            Ok(0) => break,
            Ok(_) => {
                line_no += 1;
                // Mirror `Lines`' own normalization: a trailing `\n` (and, for
                // a `\r\n` terminator, the `\r` ahead of it) is stripped, then
                // re-added below, uniformly, whether or not the child's last
                // line was newline-terminated at all.
                if raw.last() == Some(&b'\n') {
                    raw.pop();
                    if raw.last() == Some(&b'\r') {
                        raw.pop();
                    }
                }
                let line = match String::from_utf8(std::mem::take(&mut raw)) {
                    Ok(line) => line,
                    Err(err) => {
                        bad_lines.push(line_no);
                        String::from_utf8_lossy(err.as_bytes()).into_owned()
                    }
                };
                if let Some((sink, stream)) = &sink {
                    sink(*stream, &line);
                }
                {
                    let mut all = combined.lock().expect("combined log poisoned");
                    all.push_str(&line);
                    all.push('\n');
                }
                out.push_str(&line);
                out.push('\n');
            }
            Err(_) => break,
        }
    }
    if !bad_lines.is_empty() {
        out.push_str(&format!(
            "...[{count} line(s) contained non-UTF-8 bytes and were decoded lossily \
             (invalid bytes replaced with U+FFFD): line(s) {lines}]...\n",
            count = bad_lines.len(),
            lines = bad_lines
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }
    out
}

async fn run_build_locked(plan: &BuildPlan, sink: Option<LineSink>) -> Result<BuildOutcome> {
    if !plan.cwd.exists() {
        anyhow::bail!("build working directory {} does not exist", plan.cwd.display());
    }

    let artifact_path = plan.artifact_path.clone();
    let artifact_existed_before = artifact_path.exists();
    let build_start = SystemTime::now();
    let started = std::time::Instant::now();

    let (program, args) = plan
        .command
        .split_first()
        .context("build command must have at least one element")?;

    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(&plan.cwd)
        .envs(&plan.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        // Put the child in its own process group so a timeout can kill the
        // whole tree (west/cmake/make chains fork sub-processes that a plain
        // kill() on just the immediate child would orphan).
        command.process_group(0);
    }

    let mut child = command
        .spawn()
        .with_context(|| format!("failed to spawn build command ({})", plan.lock_key))?;

    // Windows has no process-group equivalent; a Job Object is the tree-kill
    // mechanism instead (`embarch-api` decision 75). Created and assigned
    // right after spawn rather than with CREATE_SUSPENDED: a small race
    // where the child forks a grandchild before assignment is accepted here,
    // the same trade-off decision 75's text records.
    #[cfg(windows)]
    let windows_job = windows_job::assign(&child);

    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let combined = Arc::new(StdMutex::new(String::new()));
    let stdout_task = tokio::spawn(drain_stream(
        stdout,
        sink.clone().map(|s| (s, BuildStream::Stdout)),
        combined.clone(),
    ));
    let stderr_task = tokio::spawn(drain_stream(
        stderr,
        sink.map(|s| (s, BuildStream::Stderr)),
        combined.clone(),
    ));

    let timeout = Duration::from_secs(plan.timeout_secs);
    let wait_result = tokio::time::timeout(timeout, child.wait()).await;

    let timed_out = wait_result.is_err();
    if timed_out {
        #[cfg(unix)]
        kill_process_tree(&mut child);
        #[cfg(windows)]
        kill_process_tree(&mut child, windows_job.as_ref());
    }

    let exit_code = match wait_result {
        Ok(Ok(status)) => status.code(),
        Ok(Err(_)) | Err(_) => None,
    };

    let stdout_text = truncate_log(stdout_task.await.unwrap_or_default());
    let stderr_text = truncate_log(stderr_task.await.unwrap_or_default());
    let seconds = started.elapsed().as_secs_f64();
    let full_log = std::mem::take(&mut *combined.lock().expect("combined log poisoned"));

    let artifact_fresh = !timed_out
        && exit_code == Some(0)
        && artifact_path.exists()
        && artifact_is_fresh(&artifact_path, artifact_existed_before, build_start);

    // Regardless of exit code: a failed build still leaves a directory, and
    // an unattributable one is exactly what decision 19 exists to prevent.
    // Best-effort — provenance losing a build that would otherwise have
    // succeeded is the wrong trade, and the file's absence is already
    // defined as "unattributable" rather than as any positive claim.
    if let Some(manifest) = &plan.manifest {
        if let Err(e) = write_target_manifest(manifest) {
            tracing::warn!(
                "build {} produced no {TARGET_MANIFEST_NAME}: {e:#}",
                plan.lock_key
            );
        }
    }

    // After `target.json`, so a build that just created its directory keeps
    // its log in it rather than in the temp fallback.
    let (log_path, record_path) = log_location(plan);
    let mut verdict = verdict::parse(&full_log, Some(&plan.cwd));
    let previous = verdict::read_record(&record_path);
    let memory_from_previous_build = verdict.memory.is_empty()
        && exit_code == Some(0)
        && previous.as_ref().is_some_and(|r| !r.memory.is_empty());
    if memory_from_previous_build {
        verdict.memory = previous.map(|r| r.memory).unwrap_or_default();
    }
    let record = Record {
        success: !timed_out && exit_code == Some(0),
        memory: verdict.memory.clone(),
        finished_at: SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    };
    let log_path = match write_log(&log_path, &record_path, &full_log, &record) {
        Ok(()) => Some(log_path),
        Err(e) => {
            tracing::warn!("build {} kept no log: {e:#}", plan.lock_key);
            None
        }
    };

    let atlas_load = if record.success {
        match plan.manifest.as_ref().map(|m| m.dir.clone()) {
            Some(dir) => Some(dir).filter(|d| d.is_dir()),
            None if artifact_fresh => crate::atlas_load::record_static(
                &plan.cwd,
                &artifact_path,
                &plan.command,
                record.finished_at,
            ),
            None => None,
        }
        .and_then(|d| crate::atlas_load::queue(&plan.cwd, &d))
    } else {
        None
    };

    Ok(BuildOutcome {
        timed_out,
        exit_code,
        stdout: stdout_text,
        stderr: stderr_text,
        artifact_path,
        artifact_fresh,
        seconds,
        log_path,
        verdict,
        memory_from_previous_build,
        atlas_load,
    })
}

/// Writes the whole log and the build's [`Record`]. The record is written
/// only when it has memory figures or none were there before, so a failed
/// build does not erase the figures a later `vs` compares against.
fn write_log(log_path: &Path, record_path: &Path, log: &str, record: &Record) -> Result<()> {
    if let Some(dir) = log_path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
    }
    std::fs::write(log_path, log).with_context(|| format!("failed to write {}", log_path.display()))?;
    if record.success || !record_path.exists() {
        let json = serde_json::to_string_pretty(record).context("failed to serialize the build record")?;
        std::fs::write(record_path, json)
            .with_context(|| format!("failed to write {}", record_path.display()))?;
    }
    Ok(())
}

/// Writes the resolved selection to `<build_dir>/target.json`, so a human
/// (or `embarch-umbrella doctor`) staring at a directory listing can recover
/// what produced a given directory instead of reverse-engineering the
/// `-args<hash>` segment of its name (decision 19).
///
/// **It never creates the directory**, and returns `Ok(false)` when it is
/// absent: the file is evidence *about* a build directory, so writing one
/// beside a directory no build has produced would manufacture the evidence.
/// That is also why this runs after the build command rather than before it
/// — nothing this crate does has to be correct for `west build -d` to treat
/// an empty-but-existing directory as its own.
///
/// **An absent `target.json` therefore means "unattributable", never
/// "orphaned".** Every directory built before this shipped has none, and a
/// consumer that reads absence as "no live target claims this" would delete
/// exactly the directories it has no evidence about.
pub fn write_target_manifest(manifest: &TargetManifest) -> Result<bool> {
    if !manifest.dir.is_dir() {
        return Ok(false);
    }
    // Through the one serializer, like every other JSON object this crate
    // emits (`json_out`, decision 50): the file is read by another program,
    // so it gets `schema_version` for the same reason a `--json` object
    // does, rather than a second versioning story of its own.
    let mut json = crate::json_out::pretty(manifest.target.clone());
    json.push('\n');
    let path = manifest.dir.join(TARGET_MANIFEST_NAME);
    std::fs::write(&path, json).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(true)
}

/// An artifact only counts as "fresh" if it exists after a zero exit code
/// AND (when it already existed before the build) its mtime advanced past
/// the recorded build-start time. Without this, a build that fails partway
/// through — or a misconfigured artifact_path pointing at a leftover file
/// from a previous build — could silently "succeed" by flashing stale
/// firmware, which is the worst failure mode for hardware bring-up.
///
/// `pub` so `tests/build_capture.rs` can pin the rule on every platform,
/// not only where its end-to-end companion can spawn a shell.
pub fn artifact_is_fresh(path: &Path, existed_before: bool, build_start: SystemTime) -> bool {
    if !existed_before {
        return true;
    }
    match std::fs::metadata(path).and_then(|m| m.modified()) {
        Ok(mtime) => match mtime.checked_add(FRESHNESS_CLOCK_GRACE) {
            Some(grace_adjusted_mtime) => grace_adjusted_mtime >= build_start,
            None => true,
        },
        Err(_) => false,
    }
}

#[cfg(unix)]
fn kill_process_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        // Negative pid targets the whole process group created via
        // process_group(0) above.
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &format!("-{pid}")])
            .status();
    }
    let _ = child.start_kill();
}

#[cfg(windows)]
fn kill_process_tree(child: &mut tokio::process::Child, job: Option<&windows_job::WindowsJob>) {
    // `TerminateJobObject` closes every process assigned to the job,
    // including grandchildren a west/cmake/ninja tree forks after this
    // process spawned — the Windows equivalent of the unix arm's
    // process-group SIGKILL (`embarch-api` decision 75). Falls back to
    // killing just the immediate child if the job could not be created or
    // assigned (see `windows_job::assign`), which is the pre-existing,
    // incomplete behavior this replaces.
    match job {
        Some(job) => job.terminate(),
        None => {
            let _ = child.start_kill();
        }
    }
}

/// Any non-unix, non-Windows target (none currently shipped by this crate,
/// see `Cargo.toml`/`release.yml`) falls back to the pre-existing,
/// immediate-child-only behavior rather than silently compiling to nothing.
#[cfg(all(not(unix), not(windows)))]
fn kill_process_tree(child: &mut tokio::process::Child) {
    let _ = child.start_kill();
}

#[cfg(windows)]
mod windows_job {
    //! Win32 Job Object wrapper used to kill a build's whole process tree on
    //! timeout (`embarch-api` decision 75). A job created with
    //! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` kills every assigned process,
    //! including ones the immediate child has since forked, either when
    //! `TerminateJobObject` is called explicitly or when the job's last
    //! handle closes — so a normal (non-timeout) build exit is also safe:
    //! dropping `WindowsJob` after a clean exit closes an already-empty job.
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    pub struct WindowsJob {
        handle: HANDLE,
    }

    // The handle is only ever touched through the Win32 calls below, all of
    // which are safe to call from any thread.
    unsafe impl Send for WindowsJob {}
    unsafe impl Sync for WindowsJob {}

    impl WindowsJob {
        pub fn terminate(&self) {
            unsafe {
                let _ = TerminateJobObject(self.handle, 1);
            }
        }
    }

    impl Drop for WindowsJob {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }

    /// Creates a Job Object with kill-on-close semantics and assigns the
    /// given child process to it. Returns `None` (rather than erroring the
    /// whole build) on any Win32 failure — the caller falls back to
    /// `child.start_kill()`, the pre-existing behavior, so a Job Object
    /// failure degrades to "same as before" instead of failing the build.
    pub fn assign(child: &tokio::process::Child) -> Option<WindowsJob> {
        // `raw_handle()` returns `None` once the child has already exited,
        // the same case `id()` guards against on the unix side.
        let raw_handle = child.raw_handle()? as HANDLE;

        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }

            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                let _ = CloseHandle(job);
                return None;
            }

            if AssignProcessToJobObject(job, raw_handle) == 0 {
                let _ = CloseHandle(job);
                return None;
            }

            Some(WindowsJob { handle: job })
        }
    }
}

#[cfg(test)]
mod failure_reason_tests {
    use super::*;

    fn outcome(exit: Option<i32>, timed_out: bool, stdout: &str, stderr: &str) -> BuildOutcome {
        BuildOutcome {
            timed_out,
            exit_code: exit,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
            artifact_path: PathBuf::from("/nonexistent"),
            artifact_fresh: false,
            seconds: 0.0,
            log_path: None,
            verdict: Verdict::default(),
            memory_from_previous_build: false,
            atlas_load: None,
        }
    }

    /// The defect this replaced, pinned so it cannot come back: an `Option`'s
    /// debug formatting reached an engineer's screen as `west exited Some(1)`.
    #[test]
    fn an_exit_code_never_renders_as_a_rust_option() {
        let r = outcome(Some(1), false, "", "").failure_reason();
        assert!(!r.contains("Some("), "{r}");
        assert!(r.contains("exited 1"), "{r}");
    }

    /// No code is a different fact from code zero, and it has a name.
    #[test]
    fn no_exit_code_at_all_says_so_rather_than_guessing_one() {
        let r = outcome(None, false, "", "").failure_reason();
        assert!(r.contains("without an exit code"), "{r}");
        assert!(!r.contains("None"), "{r}");
    }

    #[test]
    fn a_timeout_reads_as_a_timeout_not_as_an_exit() {
        let r = outcome(None, true, "", "").failure_reason();
        assert!(r.contains("timed out"), "{r}");
    }

    /// The half that actually helps: the banner names what broke, not only
    /// that something did.
    #[test]
    fn the_compilers_first_error_is_quoted_into_the_sentence() {
        let log = "[1/9] Building foo.c.obj\n                   src/main.c:31:46: error: expected ';' before 'static'\n                   src/main.c:44:1: error: a cascade nobody should chase\n";
        let r = outcome(Some(1), false, log, "").failure_reason();
        assert!(r.contains("expected ';' before 'static'"), "{r}");
        // Only the first: every later one is usually a consequence of it.
        assert!(!r.contains("cascade"), "{r}");
    }

    #[test]
    fn stderr_is_preferred_over_stdout_because_that_is_where_diagnostics_go() {
        let r = outcome(Some(1), false, "out: error: from stdout\n", "err: error: from stderr\n")
            .failure_reason();
        assert!(r.contains("from stderr"), "{r}");
        assert!(!r.contains("from stdout"), "{r}");
    }

    /// A build can fail with nothing that looks like a diagnostic — a linker
    /// script, a killed process. The sentence still has to stand alone.
    #[test]
    fn a_failure_with_no_diagnostic_still_reads_as_a_sentence() {
        let r = outcome(Some(2), false, "ninja: build stopped.\n", "").failure_reason();
        assert_eq!(r, "the build command exited 2");
    }

    /// Exit zero with no fresh artifact is the third state, and it is the one
    /// that most needs saying out loud: the build "worked" and there is
    /// nothing to flash.
    #[test]
    fn success_with_no_fresh_artifact_is_its_own_reason() {
        let r = outcome(Some(0), false, "", "").failure_reason();
        assert!(r.contains("left no fresh artifact"), "{r}");
    }
}
