use embarch_api::json_out;
use embarch_core_client::{AnalyzerRead, AnalyzerStart, CoreClient};
use serde_json::Value;

pub const SCOPE_CSV_HEADER: &str = "i,t_us,rx_ms,vbus_mv,ibus_ma,cc1_mv,cc2_mv";
const SCOPE_CSV_FIELDS: [&str; 7] = ["i", "t_us", "rx_ms", "vbus_mv", "ibus_ma", "cc1_mv", "cc2_mv"];

#[derive(clap::Args, Debug, Clone, Default)]
pub struct ReadArgs {
    #[arg(long, help = "Row index to read from: pass the previous answer's next_offset. Default 0.")]
    pub after: Option<u64>,
    #[arg(long, help = "Most rows to return; Core's default and cap apply.")]
    pub limit: Option<u64>,
    #[arg(long, help = "Only these row kinds, comma-separated: pd, event, scope, record, note.")]
    pub kind: Option<String>,
    #[arg(long, help = "Keep every Nth scope row (the analyzer samples at about 1 kHz).")]
    pub scope_every: Option<u64>,
    #[arg(long, help = "The capture id the start returned; an older capture answers 404.")]
    pub id: Option<String>,
    #[arg(long, help = "Print the scope rows as CSV (implies --kind scope).")]
    pub csv: bool,
}

impl ReadArgs {
    pub fn to_read(&self) -> AnalyzerRead {
        AnalyzerRead {
            after: self.after,
            limit: self.limit,
            kind: if self.csv { Some("scope".into()) } else { self.kind.clone() },
            scope_every: self.scope_every,
            id: self.id.clone(),
        }
    }
}

#[derive(clap::Args, Debug, Clone)]
pub struct NameArgs {
    #[arg(help = "A declared instrument with protocol usbpd-analyzer.")]
    pub name: String,
    #[arg(long, default_value_t = 0, help = "Retry the open this long while another program holds the analyzer.")]
    pub open_wait_ms: u64,
}

#[derive(clap::Args, Debug, Clone)]
pub struct StartArgs {
    #[arg(help = "A declared instrument with protocol usbpd-analyzer.")]
    pub name: String,
    #[arg(long, help = "Monitor CC2 for attach, detach and Rp changes instead of CC1.")]
    pub cc2: bool,
    #[arg(long, help = "Leave out the 1 kHz VBUS, IBUS, CC1 and CC2 samples.")]
    pub no_scope: bool,
    #[arg(long, help = "Leave out the attach, detach and Rp events.")]
    pub no_rp_monitor: bool,
    #[arg(long, help = "The Rp monitor's debounce in the firmware's own units; Core's default is 600.")]
    pub debounce_units: Option<u16>,
    #[arg(long, help = "Add each scope sample's raw ADC counts to its row.")]
    pub raw: bool,
    #[arg(long, help = "End the capture after this many seconds; Core's default and cap apply.")]
    pub max_s: Option<u64>,
    #[arg(long, help = "End the capture at this many rows; Core's default and cap apply.")]
    pub max_rows: Option<u64>,
    #[arg(long, default_value_t = 0, help = "Retry the open this long while another program holds the analyzer.")]
    pub open_wait_ms: u64,
}

#[derive(clap::Args, Debug, Clone)]
pub struct CaptureArgs {
    #[arg(help = "A declared instrument with protocol usbpd-analyzer.")]
    pub name: String,
    #[command(flatten)]
    pub read: ReadArgs,
}

pub fn scope_csv(rows: &[Value]) -> String {
    let mut out = String::from(SCOPE_CSV_HEADER);
    for row in rows.iter().filter(|r| r["kind"] == "scope") {
        out.push('\n');
        let cells: Vec<String> = SCOPE_CSV_FIELDS.iter().map(|f| row.get(*f).map(Value::to_string).unwrap_or_default()).collect();
        out.push_str(&cells.join(","));
    }
    out
}

pub fn rows_jsonl(rows: &[Value]) -> String {
    rows.iter().map(|r| json_out::line(r.clone())).collect::<Vec<_>>().join("\n")
}

pub fn summary(answer: &Value) -> String {
    format!(
        "capture {} on {}: state {}, rows {} (pd {}, event {}, scope {}), next_offset {}, elapsed {} ms{}",
        answer["id"].as_str().unwrap_or("?"),
        answer["instrument"].as_str().unwrap_or("?"),
        answer["state"].as_str().unwrap_or("?"),
        answer["total_rows"],
        answer["counts"]["pd"],
        answer["counts"]["event"],
        answer["counts"]["scope"],
        answer["next_offset"],
        answer["elapsed_ms"],
        answer["error"].as_str().map(|e| format!(", error: {e}")).unwrap_or_default()
    )
}

fn reading_text(v: &Value) -> String {
    format!(
        "{}: VBUS {} mV, IBUS {} mA, CC1 {} mV, CC2 {} mV{}",
        v["instrument"].as_str().unwrap_or("?"),
        v["vbus_mv"],
        v["ibus_ma"],
        v["cc1_mv"],
        v["cc2_mv"],
        if v["via_capture"] == true { " (the running capture's latest scope sample)" } else { "" }
    )
}

fn capture_answer(r: anyhow::Result<Value>, what: &str, csv: bool, json: bool) -> i32 {
    match r {
        Ok(answer) => {
            let rows = answer["rows"].as_array().cloned().unwrap_or_default();
            if !json {
                eprintln!("{what}: {}", summary(&answer));
            }
            let human = if csv { scope_csv(&rows) } else { rows_jsonl(&rows) };
            crate::cli::finish(json, true, serde_json::json!({ "success": true, "capture": answer }), human)
        }
        Err(e) => crate::cli::error_result(json, format!("{what} failed: {e:#}")),
    }
}

pub async fn version(core: &CoreClient, a: NameArgs, json: bool) -> i32 {
    match core.analyzer_version(&a.name, a.open_wait_ms).await {
        Ok(v) => {
            let human = format!("{}: firmware {}{}", a.name, v["version"].as_str().unwrap_or("?"), if v["via_capture"] == true { " (read at the running capture's start)" } else { "" });
            crate::cli::finish(json, true, serde_json::json!({ "success": true, "version": v }), human)
        }
        Err(e) => crate::cli::error_result(json, format!("analyzer-version failed: {e:#}")),
    }
}

pub async fn read(core: &CoreClient, a: NameArgs, json: bool) -> i32 {
    match core.analyzer_reading(&a.name, a.open_wait_ms).await {
        Ok(v) => {
            let human = reading_text(&v);
            crate::cli::finish(json, true, serde_json::json!({ "success": true, "reading": v }), human)
        }
        Err(e) => crate::cli::error_result(json, format!("analyzer-read failed: {e:#}")),
    }
}

pub async fn capture_start(core: &CoreClient, a: StartArgs, json: bool) -> i32 {
    let start = AnalyzerStart {
        cc2: a.cc2,
        scope: !a.no_scope,
        rp_monitor: !a.no_rp_monitor,
        debounce_units: a.debounce_units,
        raw: a.raw,
        max_s: a.max_s,
        max_rows: a.max_rows,
        open_wait_ms: a.open_wait_ms,
    };
    match core.analyzer_capture_start(&a.name, &start).await {
        Ok(v) => {
            let human = summary(&v);
            crate::cli::finish(json, true, serde_json::json!({ "success": true, "capture": v }), human)
        }
        Err(e) => crate::cli::error_result(json, format!("analyzer-capture-start failed: {e:#}")),
    }
}

pub async fn capture_read(core: &CoreClient, a: CaptureArgs, json: bool) -> i32 {
    capture_answer(core.analyzer_capture_read(&a.name, &a.read.to_read()).await, "analyzer-capture-read", a.read.csv, json)
}

pub async fn capture_stop(core: &CoreClient, a: CaptureArgs, json: bool) -> i32 {
    capture_answer(core.analyzer_capture_stop(&a.name, &a.read.to_read()).await, "analyzer-capture-stop", a.read.csv, json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn answer() -> Value {
        json!({
            "id": "pdcap-1", "instrument": "pd", "state": "running", "total_rows": 3, "next_offset": 3, "elapsed_ms": 12,
            "counts": {"pd": 1, "event": 0, "scope": 2}, "error": null,
            "rows": [
                {"i": 0, "kind": "scope", "t_us": 579, "rx_ms": 5, "vbus_mv": 5089, "ibus_ma": -5, "cc1_mv": 362, "cc2_mv": 1644},
                {"i": 1, "kind": "pd", "message": "GoodCRC"},
                {"i": 2, "kind": "scope", "t_us": 1581, "rx_ms": 5, "vbus_mv": 5080, "ibus_ma": 2, "cc1_mv": 361, "cc2_mv": 1648}
            ]
        })
    }

    #[test]
    fn scope_rows_render_as_csv_and_other_rows_are_left_out() {
        let rows = answer()["rows"].as_array().unwrap().clone();
        assert_eq!(scope_csv(&rows), format!("{SCOPE_CSV_HEADER}\n0,579,5,5089,-5,362,1644\n2,1581,5,5080,2,361,1648"));
        assert_eq!(scope_csv(&[]), SCOPE_CSV_HEADER);
    }

    #[test]
    fn rows_print_one_json_line_each_and_the_summary_counts_them() {
        let a = answer();
        let lines = rows_jsonl(a["rows"].as_array().unwrap());
        assert_eq!(lines.lines().count(), 3);
        assert!(lines.lines().nth(1).unwrap().contains("\"GoodCRC\""));
        let s = summary(&a);
        assert!(s.contains("state running, rows 3 (pd 1, event 0, scope 2), next_offset 3"), "{s}");
    }

    #[test]
    fn csv_asks_core_for_scope_rows_only() {
        let r = ReadArgs { csv: true, kind: Some("pd".into()), after: Some(4), ..Default::default() }.to_read();
        assert_eq!((r.kind.as_deref(), r.after), (Some("scope"), Some(4)));
    }
}
