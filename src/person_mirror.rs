use std::collections::{BTreeMap, BTreeSet};
use std::io::BufRead;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use embarch_api::person_writer::{relative_path, ConfinedWriter, Kind};
use embarch_core_client::CoreClient;
use serde_json::{json, Value};

const READ_CAP_BYTES: u64 = 8 << 20;
const OUTBOX_DEPTH_MAX: usize = 8;
const OUTBOX_FILES_MAX: usize = 1000;
const DIFF_CELLS_MAX: usize = 4_000_000;
const PLAN_HASH_CHARS: usize = 12;
const OUTBOX_SUBPATH: [&str; 2] = ["outbox", "embarch"];
const MEASURED_FILE: &str = "atlas/measured.jsonl";
const MEASURED_NAME: &str = "measured";
const TOPOLOGIES_DIR: &str = "topologies";
const TOPOLOGY_EXT: &str = ".json";
const RESULTS_FILE: &str = "tests/results.jsonl";
const RESULTS_NAME: &str = "results";
const CORE_CALL_LOG_NAME: &str = "core-call-log";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ask {
    Never,
    OnConflict,
    Always,
}

struct Planned {
    kind: Kind,
    name: String,
    bytes: Vec<u8>,
    source: String,
    ask: Ask,
}

#[derive(Default)]
pub struct Report {
    pub written: Vec<String>,
    pub unchanged: Vec<String>,
    pub declined: Vec<String>,
    pub ignored: Vec<String>,
    pub failed: Vec<String>,
    pub notes: Vec<String>,
}

impl Report {
    pub fn ok(&self) -> bool {
        self.failed.is_empty() && self.declined.is_empty()
    }

    pub fn value(&self) -> Value {
        json!({
            "success": self.ok(),
            "sent": !self.written.is_empty(),
            "written": self.written,
            "unchanged": self.unchanged,
            "declined": self.declined,
            "ignored": self.ignored,
            "failed": self.failed,
            "notes": self.notes,
        })
    }

    pub fn human(&self) -> String {
        let mut out = Vec::new();
        for (label, list) in [("written", &self.written), ("unchanged", &self.unchanged), ("not written: no typed `yes`", &self.declined), ("ignored", &self.ignored), ("failed", &self.failed), ("note", &self.notes)] {
            for item in list {
                out.push(format!("{label}: {item}"));
            }
        }
        out.push(format!("person mirror: {} written, {} unchanged, {} declined, {} ignored, {} failed", self.written.len(), self.unchanged.len(), self.declined.len(), self.ignored.len(), self.failed.len()));
        out.join("\n")
    }
}

pub fn repo_or_cwd(repo: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(r) = repo {
        return Ok(r);
    }
    let cwd = std::env::current_dir().context("person mirror: cannot read the working directory")?;
    match crate::live_log::repo_above(&cwd) {
        Some(r) => Ok(r),
        None => bail!("person mirror: no repo with an embarch/ folder above {}; give --repo", cwd.display()),
    }
}

pub async fn run(client: &CoreClient, repo: Option<PathBuf>, exchange: Option<PathBuf>, input: &mut dyn BufRead) -> Result<Report> {
    let repo = repo_or_cwd(repo)?;
    let writer = ConfinedWriter::open(&repo)?;
    let mut report = Report::default();

    match plan_definitions(client, &mut report).await {
        Ok(planned) => apply_all(&repo, &writer, planned, input, &mut report),
        Err(e) => report.failed.push(format!("Core's definitions: {e:#}")),
    }
    match plan_results(client, &repo).await {
        Ok(p) => apply_all(&repo, &writer, vec![p], input, &mut report),
        Err(e) => report.failed.push(format!("the test results: {e:#}")),
    }
    match plan_live_log(client, &mut report).await {
        Ok(p) => apply_all(&repo, &writer, vec![p], input, &mut report),
        Err(e) => report.failed.push(format!("the live log: {e:#}")),
    }
    match exchange {
        None => report.notes.push("the outbox was not read: no --exchange folder given".to_string()),
        Some(dir) => match plan_outbox(&repo, &dir, &mut report) {
            Ok(planned) => apply_all(&repo, &writer, planned, input, &mut report),
            Err(e) => report.failed.push(format!("the outbox: {e:#}")),
        },
    }
    Ok(report)
}

fn apply_all(repo: &Path, writer: &ConfinedWriter, planned: Vec<Planned>, input: &mut dyn BufRead, report: &mut Report) {
    for p in planned {
        apply(repo, writer, &p, input, report);
    }
}

fn apply(repo: &Path, writer: &ConfinedWriter, p: &Planned, input: &mut dyn BufRead, report: &mut Report) {
    let rel = match relative_path(p.kind, &p.name) {
        Ok(r) => r,
        Err(e) => {
            report.ignored.push(format!("{}: {e:#}", p.source));
            return;
        }
    };
    let shown = format!("embarch/{rel}");
    let existing = match read_existing(repo, &rel) {
        Ok(e) => e,
        Err(e) => {
            report.failed.push(format!("{shown}: {e:#}"));
            return;
        }
    };
    if existing.as_deref() == Some(p.bytes.as_slice()) {
        report.unchanged.push(shown);
        return;
    }
    let needs_yes = p.ask == Ask::Always || (p.ask == Ask::OnConflict && existing.is_some());
    if needs_yes {
        let old = existing.as_deref().map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default();
        let new = String::from_utf8_lossy(&p.bytes).into_owned();
        let text = format!("{shown} ({}):\n{}", p.source, diff(&old, &new));
        if !crate::person_cli::ask_text(&text, &format!("write {shown}"), input) {
            report.declined.push(shown);
            return;
        }
    }
    match writer.write(p.kind, &p.name, &p.bytes) {
        Ok(_) => report.written.push(shown),
        Err(e) => report.failed.push(format!("{shown}: {e:#}")),
    }
}

fn read_existing(repo: &Path, rel: &str) -> Result<Option<Vec<u8>>> {
    let mut cur = repo.join("embarch");
    let parts: Vec<&str> = rel.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        cur.push(part);
        let md = match std::fs::symlink_metadata(&cur) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => bail!("reading {}: {e}", cur.display()),
        };
        if md.file_type().is_symlink() {
            bail!("refused: {} is a link", cur.display());
        }
        if i + 1 == parts.len() {
            if !md.is_file() {
                bail!("refused: {} is not a plain file", cur.display());
            }
            if md.len() > READ_CAP_BYTES {
                bail!("refused: {} is over {READ_CAP_BYTES} bytes", cur.display());
            }
        } else if !md.is_dir() {
            bail!("refused: {} is not a folder", cur.display());
        }
    }
    Ok(Some(std::fs::read(&cur).with_context(|| format!("reading {}", cur.display()))?))
}

fn diff(old: &str, new: &str) -> String {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    if a.len() * b.len() > DIFF_CELLS_MAX {
        return format!("{} lines replaced by {} lines (too long to diff)\n", a.len(), b.len());
    }
    let w = b.len() + 1;
    let mut table = vec![0u32; (a.len() + 1) * w];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            table[i * w + j] = if a[i] == b[j] { table[(i + 1) * w + j + 1] + 1 } else { table[(i + 1) * w + j].max(table[i * w + j + 1]) };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut out = String::new();
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            i += 1;
            j += 1;
        } else if table[(i + 1) * w + j] >= table[i * w + j + 1] {
            out.push_str(&format!("- {:?}\n", a[i]));
            i += 1;
        } else {
            out.push_str(&format!("+ {:?}\n", b[j]));
            j += 1;
        }
    }
    for line in &a[i..] {
        out.push_str(&format!("- {line:?}\n"));
    }
    for line in &b[j..] {
        out.push_str(&format!("+ {line:?}\n"));
    }
    if out.is_empty() {
        out.push_str("(only the final newline differs)\n");
    }
    out
}

fn pretty_bytes(v: &Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec_pretty(v).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

fn text_of(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or("").to_string()
}

async fn plan_definitions(client: &CoreClient, report: &mut Report) -> Result<Vec<Planned>> {
    let listed = client.definitions(None).await?;
    let items = listed.as_array().cloned().unwrap_or_default();
    let mut kept: Vec<(String, String, String, Value)> = Vec::new();
    for item in &items {
        let (hash, kind, name) = (text_of(item, "hash"), text_of(item, "kind"), text_of(item, "name"));
        if !matches!(kind.as_str(), "study" | "host_study" | "test" | "suite" | "plan") {
            report.ignored.push(format!("Core definition {hash:?} of kind {kind:?}: the writer writes no file of that kind"));
            continue;
        }
        match client.definition(&hash).await {
            Ok(v) => kept.push((hash, kind, name, v["definition"].clone())),
            Err(e) => report.failed.push(format!("Core definition {hash:?}: {e:#}")),
        }
    }
    let mut suites_of_test: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (_, kind, _, def) in &kept {
        if kind == "suite" {
            for t in def["tests"].as_array().into_iter().flatten() {
                suites_of_test.entry(text_of(t, "hash")).or_default().push(text_of(def, "id"));
            }
        }
    }
    let mut by_target: BTreeMap<String, Planned> = BTreeMap::new();
    for (hash, kind, name, def) in kept {
        let source = format!("Core definition {hash:?}");
        let mut targets: Vec<(Kind, String)> = Vec::new();
        match kind.as_str() {
            "study" => targets.push((Kind::Study, name)),
            "host_study" => targets.push((Kind::HostStudy, name)),
            "suite" => targets.push((Kind::Suite, text_of(&def, "id"))),
            "plan" => targets.push((Kind::Plan, format!("plan-{}", hash.chars().take(PLAN_HASH_CHARS).collect::<String>()))),
            _ => match suites_of_test.get(&hash) {
                Some(suites) => {
                    for s in suites {
                        targets.push((Kind::Test, format!("{s}/{}", text_of(&def, "test_id"))));
                    }
                }
                None => report.ignored.push(format!("{source}: a test no kept suite names has no suite folder to go to")),
            },
        }
        for (k, n) in targets {
            let key = format!("{k:?}/{n}");
            let planned = Planned { kind: k, name: n, bytes: pretty_bytes(&def), source: source.clone(), ask: Ask::OnConflict };
            if let Some(old) = by_target.insert(key, planned) {
                report.ignored.push(format!("{}: superseded by a newer definition of the same name", old.source));
            }
        }
    }
    Ok(by_target.into_values().collect())
}

async fn plan_results(client: &CoreClient, repo: &Path) -> Result<Planned> {
    let log = client.run_log().await.context("reading Core's run log")?;
    let entries = crate::test_ledger::entries_of(&log);
    let old = read_existing(repo, RESULTS_FILE)?.map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    let (text, _) = crate::test_ledger::merge_mirror(&entries, &old, &crate::test_ledger::head(repo));
    Ok(Planned { kind: Kind::TestResultsLog, name: RESULTS_NAME.to_string(), bytes: text.into_bytes(), source: "Core's run log".to_string(), ask: Ask::Never })
}

async fn plan_live_log(client: &CoreClient, report: &mut Report) -> Result<Planned> {
    let log = client.call_log(None, None).await.context("reading Core's call log")?;
    if !log.verified {
        report.notes.push(format!("Core's call log does not verify: {}", log.error.as_deref().unwrap_or("no reason given")));
    }
    if log.truncated {
        report.notes.push(format!("Core's call log was cut at its cap: entries {} to {} of {}", log.from, log.to, log.length));
    }
    let mut text = String::new();
    for e in &log.entries {
        text.push_str(&e.to_string());
        text.push('\n');
    }
    Ok(Planned { kind: Kind::LiveLog, name: CORE_CALL_LOG_NAME.to_string(), bytes: text.into_bytes(), source: "Core's call log".to_string(), ask: Ask::Never })
}

fn plan_outbox(repo: &Path, exchange: &Path, report: &mut Report) -> Result<Vec<Planned>> {
    let mut root = exchange.to_path_buf();
    root.extend(OUTBOX_SUBPATH);
    match std::fs::symlink_metadata(&root) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => bail!("{} is not a folder", root.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            report.notes.push(format!("no outbox at {}", root.display()));
            return Ok(Vec::new());
        }
        Err(e) => bail!("reading {}: {e}", root.display()),
    }
    let mut files = Vec::new();
    walk(&root, "", 0, &mut files, report);
    let mut planned = Vec::new();
    for rel in files {
        let path = root.join(&rel);
        let source = format!("outbox {rel:?}");
        let recognised = rel == MEASURED_FILE || rel.strip_prefix(&format!("{TOPOLOGIES_DIR}/")).is_some_and(|n| n.ends_with(TOPOLOGY_EXT) && !n.contains('/'));
        if !recognised {
            report.ignored.push(format!("{source}: not a file the mirror takes from the outbox"));
            continue;
        }
        match std::fs::metadata(&path) {
            Ok(m) if m.len() <= READ_CAP_BYTES => {}
            Ok(_) => {
                report.ignored.push(format!("{source}: over {READ_CAP_BYTES} bytes"));
                continue;
            }
            Err(e) => {
                report.failed.push(format!("{source}: {e}"));
                continue;
            }
        }
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                report.failed.push(format!("{source}: {e}"));
                continue;
            }
        };
        let Ok(text) = String::from_utf8(bytes) else {
            report.ignored.push(format!("{source}: not UTF-8 text"));
            continue;
        };
        if rel == MEASURED_FILE {
            match measured_with_new_lines(repo, &text) {
                Ok(bytes) => planned.push(Planned { kind: Kind::AtlasMeasuredLog, name: MEASURED_NAME.to_string(), bytes, source, ask: Ask::Always }),
                Err(e) => report.ignored.push(format!("{source}: {e:#}")),
            }
        } else {
            let name = rel[TOPOLOGIES_DIR.len() + 1..rel.len() - TOPOLOGY_EXT.len()].to_string();
            if serde_json::from_str::<Value>(&text).is_err() {
                report.ignored.push(format!("{source}: not JSON"));
                continue;
            }
            planned.push(Planned { kind: Kind::Topology, name, bytes: text.into_bytes(), source, ask: Ask::Always });
        }
    }
    Ok(planned)
}

fn walk(dir: &Path, prefix: &str, depth: usize, files: &mut Vec<String>, report: &mut Report) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        report.failed.push(format!("outbox folder {prefix:?} cannot be read"));
        return;
    };
    let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
        let Ok(md) = std::fs::symlink_metadata(e.path()) else {
            report.ignored.push(format!("outbox {rel:?}: cannot be read"));
            continue;
        };
        if md.file_type().is_symlink() {
            report.ignored.push(format!("outbox {rel:?}: a link, never followed"));
        } else if md.is_dir() {
            if depth + 1 >= OUTBOX_DEPTH_MAX {
                report.ignored.push(format!("outbox {rel:?}: folders nest too deep"));
            } else {
                walk(&e.path(), &rel, depth + 1, files, report);
            }
        } else if md.is_file() {
            if files.len() >= OUTBOX_FILES_MAX {
                report.ignored.push(format!("outbox {rel:?}: more than {OUTBOX_FILES_MAX} files"));
            } else {
                files.push(rel);
            }
        } else {
            report.ignored.push(format!("outbox {rel:?}: not a plain file"));
        }
    }
}

fn measured_with_new_lines(repo: &Path, outbox_text: &str) -> Result<Vec<u8>> {
    let mut text = read_existing(repo, MEASURED_FILE)?.map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    let have: BTreeSet<String> = text.lines().map(|l| l.trim().to_string()).collect();
    let mut seen = have.clone();
    let mut added = String::new();
    for line in outbox_text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(_)) => {}
            _ => bail!("a line is not a JSON object: {line:?}"),
        }
        if seen.insert(line.to_string()) {
            added.push_str(line);
            added.push('\n');
        }
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&added);
    Ok(text.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_diff_quotes_every_line_and_names_each_change() {
        let d = diff("a\nb\nc\n", "a\nB\nc\nd\n");
        assert_eq!(d, "- \"b\"\n+ \"B\"\n+ \"d\"\n");
        assert!(diff("x\n", "x").contains("final newline"));
        assert!(diff("x\u{1b}[2J\n", "y\n").contains("\\u{1b}"));
    }

    #[test]
    fn only_new_measured_lines_are_added_and_a_non_object_line_refuses_the_file() {
        let root = std::env::temp_dir().join(format!("person-mirror-m-{}", std::process::id()));
        std::fs::create_dir_all(root.join("embarch/atlas")).unwrap();
        std::fs::write(root.join("embarch/atlas/measured.jsonl"), "{\"a\":1}\n").unwrap();
        let out = measured_with_new_lines(&root, "{\"a\":1}\n{\"b\":2}\n\n").unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "{\"a\":1}\n{\"b\":2}\n");
        assert!(measured_with_new_lines(&root, "not json\n").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_existing_link_is_refused_not_read() {
        let root = std::env::temp_dir().join(format!("person-mirror-l-{}", std::process::id()));
        std::fs::create_dir_all(root.join("embarch/studies")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc/passwd", root.join("embarch/studies/a.study.json")).unwrap();
            assert!(read_existing(&root, "studies/a.study.json").is_err());
        }
        assert_eq!(read_existing(&root, "studies/none.study.json").unwrap(), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
