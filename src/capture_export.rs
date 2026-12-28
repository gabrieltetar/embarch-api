use anyhow::{Context, Result};
use embarch_core_client::{CaptureLineQuery, CoreClient};
use serde::Serialize;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

const READ_LIMIT: u64 = 4 * 1024 * 1024;

pub struct Request<'a> {
    pub signal: &'a str,
    pub id: Option<&'a str>,
    pub dir: &'a Path,
    pub lines: CaptureLineQuery,
    pub follow: Option<Duration>,
}

#[derive(Debug, Serialize)]
pub struct Outcome {
    pub capture_id: String,
    pub raw_path: PathBuf,
    pub lines_path: PathBuf,
    pub raw_bytes: u64,
    pub lines_written: u64,
    pub lines_dropped: u64,
    pub lines_next_offset: u64,
    pub state: String,
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<String>,
}

fn file_safe(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

struct Sink {
    raw: File,
    lines: File,
    raw_at: u64,
    lines_at: u64,
    written: u64,
    dropped: u64,
}

impl Sink {
    async fn drain_raw(&mut self, core: &CoreClient, signal: &str, id: &str) -> Result<()> {
        loop {
            let chunk = core.signal_capture_read_raw(signal, Some(self.raw_at), Some(READ_LIMIT), Some(id)).await?;
            self.raw.write_all(&chunk.bytes)?;
            self.raw_at = chunk.next_offset;
            if chunk.bytes.is_empty() || chunk.next_offset >= chunk.total_bytes {
                self.raw.flush()?;
                return Ok(());
            }
        }
    }

    async fn drain_lines(&mut self, core: &CoreClient, signal: &str, id: &str, query: &CaptureLineQuery) -> Result<embarch_core_client::SignalCaptureResponse> {
        loop {
            let r = core.signal_capture_read_lines(signal, Some(self.lines_at), Some(READ_LIMIT), Some(id), query).await?;
            for e in r.entries.as_deref().unwrap_or_default() {
                serde_json::to_writer(&mut self.lines, e)?;
                self.lines.write_all(b"\n")?;
                self.written += 1;
            }
            self.dropped += r.dropped.unwrap_or(0);
            let moved = r.next_offset > self.lines_at;
            self.lines_at = r.next_offset;
            if !moved || r.next_offset >= r.total_bytes {
                self.lines.flush()?;
                return Ok(r);
            }
        }
    }
}

pub async fn run(core: &CoreClient, req: &Request<'_>) -> Result<Outcome> {
    let head = core.signal_capture_read(req.signal, Some(0), Some(0), req.id).await?;
    let id = head.id.clone();
    std::fs::create_dir_all(req.dir).with_context(|| format!("could not create {}", req.dir.display()))?;
    let stem = format!("{}-{}-{}", file_safe(req.signal), head.started_utc_ms.unwrap_or_default(), file_safe(&id));
    let raw_path = req.dir.join(format!("{stem}.raw"));
    let lines_path = req.dir.join(format!("{stem}.lines.jsonl"));
    let create = |p: &Path| File::create(p).with_context(|| format!("could not create {}", p.display()));
    let mut sink = Sink { raw: create(&raw_path)?, lines: create(&lines_path)?, raw_at: 0, lines_at: 0, written: 0, dropped: 0 };
    loop {
        let drained = match sink.drain_raw(core, req.signal, &id).await {
            Ok(()) => sink.drain_lines(core, req.signal, &id, &req.lines).await,
            Err(e) => Err(e),
        };
        let last = drained.with_context(|| {
            format!("capture {id} on '{}': the files hold {} raw bytes and {} lines so far", req.signal, sink.raw_at, sink.written)
        })?;
        let caught_up = !last.running && sink.raw_at >= last.total_bytes && sink.lines_at >= last.total_bytes;
        match req.follow {
            Some(poll) if !caught_up => tokio::time::sleep(poll).await,
            _ => {
                return Ok(Outcome {
                    capture_id: id,
                    raw_path,
                    lines_path,
                    raw_bytes: sink.raw_at,
                    lines_written: sink.written,
                    lines_dropped: sink.dropped,
                    lines_next_offset: sink.lines_at,
                    state: last.state,
                    running: last.running,
                    end_reason: last.end_reason,
                })
            }
        }
    }
}

pub fn outcome_json(o: &Outcome) -> serde_json::Value {
    serde_json::json!({ "success": true, "export": o })
}

pub fn outcome_text(o: &Outcome) -> String {
    format!(
        "capture {} ({}{}): {} raw bytes to {}, {} lines to {} ({} dropped by the filter); lines read to offset {}",
        o.capture_id,
        o.state,
        o.end_reason.as_deref().map(|r| format!(": {r}")).unwrap_or_default(),
        o.raw_bytes,
        o.raw_path.display(),
        o.lines_written,
        o.lines_path.display(),
        o.lines_dropped,
        o.lines_next_offset
    )
}

pub fn line_query(lines: bool, clean: bool, prompt: Option<String>, include: Option<String>, exclude: Option<String>) -> Option<CaptureLineQuery> {
    let filtered = clean || prompt.is_some() || include.is_some() || exclude.is_some();
    (lines || filtered).then_some(CaptureLineQuery { clean, prompt, include, exclude })
}

pub struct Stopped {
    pub capture: embarch_core_client::SignalCaptureResponse,
    pub export: Outcome,
}

pub async fn stop_and_export(
    core: &CoreClient,
    signal: &str,
    id: Option<&str>,
    after: Option<u64>,
    limit: Option<u64>,
    dir: &Path,
    lines: CaptureLineQuery,
) -> Result<Stopped> {
    let kept = core.signal_capture_stop_keep(signal, id).await?;
    let export = run(core, &Request { signal, id: Some(&kept.id), dir, lines, follow: None }).await?;
    let capture = core.signal_capture_stop(signal, after, limit, Some(&kept.id)).await?;
    Ok(Stopped { capture, export })
}
