use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{tool, tool_router, ErrorData as McpError};

use super::EmbarchApi;
use embarch_core_client::{AnalyzerRead, AnalyzerStart};

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AnalyzerParams {
    #[schemars(description = "A declared instrument with protocol usbpd-analyzer.")]
    pub name: String,
    #[schemars(description = "Retry the open this long, in ms, while another program holds the analyzer (WinUSB opens are exclusive). Default 0, Core's cap 30000.")]
    #[serde(default)]
    pub open_wait_ms: Option<u64>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AnalyzerCaptureStartParams {
    #[schemars(description = "A declared instrument with protocol usbpd-analyzer.")]
    pub name: String,
    #[schemars(description = "Monitor CC2 for attach, detach and Rp changes instead of CC1: pick the CC line the reading shows active (about 0.4 V default USB, 0.9 V 1.5 A, 1.7 V 3 A against Rd). Default false.")]
    #[serde(default)]
    pub cc2: Option<bool>,
    #[schemars(description = "Record the 1 kHz VBUS, IBUS, CC1 and CC2 samples as scope rows. Default true.")]
    #[serde(default)]
    pub scope: Option<bool>,
    #[schemars(description = "Record attach, detach and Rp change events. Default true.")]
    #[serde(default)]
    pub rp_monitor: Option<bool>,
    #[schemars(description = "The Rp monitor's debounce in the analyzer firmware's own units. Default 600.")]
    #[serde(default)]
    pub debounce_units: Option<u16>,
    #[schemars(description = "Add each scope sample's raw ADC counts to its row. Default false.")]
    #[serde(default)]
    pub raw: Option<bool>,
    #[schemars(description = "End the capture after this many seconds. Core's default 60, cap 600.")]
    #[serde(default)]
    pub max_s: Option<u64>,
    #[schemars(description = "End the capture at this many rows. Core's default 200000, cap 1000000.")]
    #[serde(default)]
    pub max_rows: Option<u64>,
    #[schemars(description = "Retry the open this long, in ms, while another program holds the analyzer.")]
    #[serde(default)]
    pub open_wait_ms: Option<u64>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AnalyzerCaptureReadParams {
    #[schemars(description = "A declared instrument with protocol usbpd-analyzer.")]
    pub name: String,
    #[schemars(description = "Row index to read from: pass the previous answer's next_offset. Default 0.")]
    #[serde(default)]
    pub after: Option<u64>,
    #[schemars(description = "Most rows to return. Core's default 500, cap 5000.")]
    #[serde(default)]
    pub limit: Option<u64>,
    #[schemars(description = "Only these row kinds, comma-separated: pd, event, scope, record, note. \"pd,event\" reads the messages and attach/detach alone.")]
    #[serde(default)]
    pub kind: Option<String>,
    #[schemars(description = "Keep every Nth scope row: 1000 keeps about one per second.")]
    #[serde(default)]
    pub scope_every: Option<u64>,
    #[schemars(description = "The id analyzer_capture_start returned; an older capture answers 404.")]
    #[serde(default)]
    pub id: Option<String>,
    #[schemars(description = "Return the scope rows as one CSV string (i,t_us,rx_ms,vbus_mv,ibus_ma,cc1_mv,cc2_mv) instead of row objects; implies kind scope.")]
    #[serde(default)]
    pub csv: Option<bool>,
}

impl AnalyzerCaptureReadParams {
    fn read(&self) -> AnalyzerRead {
        AnalyzerRead {
            after: self.after,
            limit: self.limit,
            kind: if self.csv == Some(true) { Some("scope".into()) } else { self.kind.clone() },
            scope_every: self.scope_every,
            id: self.id.clone(),
        }
    }
}

fn shaped(mut answer: serde_json::Value, csv: bool) -> serde_json::Value {
    if csv {
        let rows = answer["rows"].as_array().cloned().unwrap_or_default();
        if let Some(map) = answer.as_object_mut() {
            map.remove("rows");
            map.insert("csv".into(), serde_json::Value::String(crate::analyzer::scope_csv(&rows)));
        }
    }
    answer
}

#[tool_router(router = analyzer_tool_router, vis = "pub(crate)")]
impl EmbarchApi {
    #[tool(description = "Read a USB PD analyzer's firmware version via embarch-core's POST /instruments/{name}/version (embarch-core decision 172). Lease-gated and in the call log. While a capture runs on it, the answer is the version read at the capture's start (via_capture true): the analyzer answers no command while it captures.")]
    async fn analyzer_version(&self, Parameters(p): Parameters<AnalyzerParams>) -> Result<CallToolResult, McpError> {
        match self.core.analyzer_version(&p.name, p.open_wait_ms.unwrap_or(0)).await {
            Ok(v) => Self::ok_json(v),
            Err(e) => Self::err_text(format!("analyzer_version failed: {e:#}")),
        }
    }

    #[tool(description = "One VBUS, IBUS, CC1 and CC2 reading from a USB PD analyzer, scaled to mV and mA, via embarch-core's POST /instruments/{name}/reading. Lease-gated and in the call log. The analyzer is passive: it only measures the line between a source and a sink. IBUS's sign follows the analyzer's own (raw - 2048) * 100 / 36 and its direction is unverified. While a capture runs, the answer is the capture's latest scope sample (via_capture true, sample_t_us), since the analyzer answers no command while it captures.")]
    async fn analyzer_read(&self, Parameters(p): Parameters<AnalyzerParams>) -> Result<CallToolResult, McpError> {
        match self.core.analyzer_reading(&p.name, p.open_wait_ms.unwrap_or(0)).await {
            Ok(v) => Self::ok_json(v),
            Err(e) => Self::err_text(format!("analyzer_read failed: {e:#}")),
        }
    }

    #[tool(description = "Start a background capture on a USB PD analyzer via embarch-core's POST /instruments/{name}/capture (embarch-core decision 172). Returns at once with the capture id; Core holds the analyzer and records rows until analyzer_capture_stop, max_s or max_rows. Rows: kind pd (one PD message: sop, message, header fields, data_objects, decoded Source_Capabilities PDOs and Request RDOs, raw record hex), kind event (vbus_up, vbus_down, rp_default, rp_1.5a, rp_3a, detach), kind scope (t_us, vbus_mv, ibus_ma, cc1_mv, cc2_mv at about 1 kHz). t_us is the analyzer's microsecond clock from the start; rx_ms is Core's arrival time. Lease-gated and in the call log; one capture per analyzer (a second start is a 409).")]
    async fn analyzer_capture_start(&self, Parameters(p): Parameters<AnalyzerCaptureStartParams>) -> Result<CallToolResult, McpError> {
        let start = AnalyzerStart {
            cc2: p.cc2.unwrap_or(false),
            scope: p.scope.unwrap_or(true),
            rp_monitor: p.rp_monitor.unwrap_or(true),
            debounce_units: p.debounce_units,
            raw: p.raw.unwrap_or(false),
            max_s: p.max_s,
            max_rows: p.max_rows,
            open_wait_ms: p.open_wait_ms.unwrap_or(0),
        };
        match self.core.analyzer_capture_start(&p.name, &start).await {
            Ok(v) => Self::ok_json(v),
            Err(e) => Self::err_text(format!("analyzer_capture_start failed: {e:#}")),
        }
    }

    #[tool(description = "Read a USB PD analyzer capture's rows via GET /instruments/{name}/capture, from row index `after` (pass the answer's next_offset back to read only what is new; this tool keeps no state). kind filters rows (\"pd,event\" for the messages alone), scope_every thins the 1 kHz scope rows, csv returns scope rows as CSV text. Also returns state (running, stopped, expired, row_cap, failed), counts per kind and total_rows. Reads Core's memory only: not lease-gated.")]
    async fn analyzer_capture_read(&self, Parameters(p): Parameters<AnalyzerCaptureReadParams>) -> Result<CallToolResult, McpError> {
        match self.core.analyzer_capture_read(&p.name, &p.read()).await {
            Ok(v) => Self::ok_json(shaped(v, p.csv == Some(true))),
            Err(e) => Self::err_text(format!("analyzer_capture_read failed: {e:#}")),
        }
    }

    #[tool(description = "Stop a USB PD analyzer capture via DELETE /instruments/{name}/capture: Core sends the analyzer its stop command, releases it, and returns the rows from `after` with the same filters as analyzer_capture_read. The capture is dropped: the next read is a 404. Lease-gated and in the call log.")]
    async fn analyzer_capture_stop(&self, Parameters(p): Parameters<AnalyzerCaptureReadParams>) -> Result<CallToolResult, McpError> {
        match self.core.analyzer_capture_stop(&p.name, &p.read()).await {
            Ok(v) => Self::ok_json(shaped(v, p.csv == Some(true))),
            Err(e) => Self::err_text(format!("analyzer_capture_stop failed: {e:#}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_replaces_the_rows_with_one_string_of_scope_rows() {
        let answer = serde_json::json!({"id": "pdcap-1", "rows": [{"i": 0, "kind": "scope", "t_us": 1, "rx_ms": 2, "vbus_mv": 3, "ibus_ma": 4, "cc1_mv": 5, "cc2_mv": 6}]});
        let s = shaped(answer.clone(), true);
        assert!(s.get("rows").is_none());
        assert_eq!(s["csv"], format!("{}\n0,1,2,3,4,5,6", crate::analyzer::SCOPE_CSV_HEADER));
        assert_eq!(shaped(answer.clone(), false), answer);
    }

    #[test]
    fn every_analyzer_tool_is_in_the_server_router() {
        let names: Vec<String> = EmbarchApi::all_tools().list_all().into_iter().map(|t| t.name.to_string()).collect();
        for tool in ["analyzer_version", "analyzer_read", "analyzer_capture_start", "analyzer_capture_read", "analyzer_capture_stop", "capture_start"] {
            assert!(names.iter().any(|n| n == tool), "{tool} missing from {names:?}");
        }
    }
}
