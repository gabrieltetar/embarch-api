use embarch_core_client::scope::ScopeAnswer;
use embarch_core_client::CoreClient;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub const DEFAULT_ARM_TIMEOUT_MS: u64 = 10_000;
pub const DEFAULT_WAIT_TIMEOUT_MS: u64 = 30_000;
pub const DEFAULT_RUN_TIMEOUT_MS: u64 = 10_000;
pub const DEFAULT_STOP_TIMEOUT_MS: u64 = 10_000;
pub const SLOPES: &[&str] = &["positive", "negative", "either"];
pub const TRIGGER_TYPES: &[&str] = &["edge", "slope", "pulse"];
pub const SWEEPS: &[&str] = &["auto", "normal"];
pub const CHANNEL_SPEC: &str = "CHANNEL[:VOLTS_PER_DIV[:OFFSET_V]][,attenuation=X][,coupling=dc|ac|gnd][,bw_limit=off|20M]";

pub struct Report {
    pub success: bool,
    pub value: Value,
    pub human: String,
}

impl Report {
    fn failed(message: String) -> Report {
        Report { success: false, value: json!({ "success": false, "error": message }), human: message }
    }

    fn done(success: bool, mut value: Value, human: String) -> Report {
        if let Some(map) = value.as_object_mut() {
            map.insert("success".into(), success.into());
        }
        Report { success, value, human }
    }
}

#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChannelArg {
    #[schemars(description = "Analog channel, 1 to 4.")]
    pub channel: u8,
    #[schemars(description = "Vertical scale in volts per division at the probe tip, above zero; omitted, the scale is left as it is. At attenuation A the scope takes 500 uV x A to 10 V x A.")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale_v: Option<f64>,
    #[schemars(description = "Vertical offset in volts; omitted, 0 when scale_v is given, otherwise left as it is.")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_v: Option<f64>,
    #[schemars(description = "Probe attenuation, the probe ratio: 10 for a 10x probe. One of 0.0001, 0.0002, 0.0005, 0.001, ..., 1, 2, 5, 10, 20, 50, ..., 50000 (the 1-2-5 steps). The scope scales the screen, scale_v, offset_v and trigger levels by it, so set it with or before them; scope_identify reads each channel's back. Omitted, left as it is.")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attenuation: Option<f64>,
    #[schemars(description = "Input coupling: \"dc\", \"ac\" or \"gnd\". Omitted, left as it is.")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coupling: Option<String>,
    #[schemars(description = "Bandwidth limit: \"off\" or \"20M\", the two every MSO5000 model takes. Omitted, left as it is.")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bw_limit: Option<String>,
}

impl ChannelArg {
    pub fn normalised(&self) -> ChannelArg {
        ChannelArg {
            coupling: self.coupling.as_deref().map(str::to_ascii_lowercase),
            bw_limit: self.bw_limit.as_deref().map(|b| if b.eq_ignore_ascii_case("off") { "off".to_string() } else { b.to_ascii_uppercase() }),
            ..self.clone()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TriggerArgs {
    pub kind: Option<String>,
    pub channel: u8,
    pub slope: Option<String>,
    pub level_v: Option<f64>,
    pub polarity: Option<String>,
    pub when: Option<String>,
    pub lower_s: Option<f64>,
    pub upper_s: Option<f64>,
    pub level_a_v: Option<f64>,
    pub level_b_v: Option<f64>,
    pub holdoff_s: Option<f64>,
    pub noise_reject: Option<bool>,
    pub coupling: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ArmArgs {
    pub channels: Vec<ChannelArg>,
    pub timebase_s: f64,
    pub position_s: f64,
    pub trigger: TriggerArgs,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunArgs {
    pub sweep: String,
    pub channels: Vec<ChannelArg>,
    pub timeout_ms: u64,
}

fn channel_option(spec: &str, arg: &mut ChannelArg, option: &str) -> Result<(), String> {
    let Some((key, value)) = option.split_once('=') else {
        return Err(format!("--chan `{spec}`: `{option}` is not key=value; the form is {CHANNEL_SPEC}"));
    };
    let value = value.trim();
    match key.trim().to_ascii_lowercase().as_str() {
        "attenuation" | "atten" | "probe" => {
            let ratio = value.trim_end_matches(['x', 'X']);
            arg.attenuation = Some(ratio.parse().map_err(|_| format!("--chan `{spec}`: attenuation `{value}` is not a number"))?);
        }
        "coupling" => arg.coupling = Some(value.to_string()),
        "bw_limit" | "bw" => arg.bw_limit = Some(value.to_string()),
        other => return Err(format!("--chan `{spec}`: unknown key `{other}`; the form is {CHANNEL_SPEC}")),
    }
    Ok(())
}

pub fn parse_channel_spec(spec: &str) -> Result<ChannelArg, String> {
    let mut parts = spec.split(',');
    let head = parts.next().unwrap_or("");
    let fields: Vec<&str> = head.split(':').collect();
    let number = |what: &str, text: &str| text.trim().parse::<f64>().map_err(|_| format!("--chan `{spec}`: {what} `{text}` is not a number"));
    if fields.len() > 3 {
        return Err(format!("--chan `{spec}` is not {CHANNEL_SPEC}"));
    }
    let mut arg = ChannelArg {
        channel: fields[0].trim().parse().map_err(|_| format!("--chan `{spec}`: channel `{}` is not a channel number", fields[0]))?,
        scale_v: fields.get(1).map(|scale| number("volts per division", scale)).transpose()?,
        offset_v: fields.get(2).map(|offset| number("offset", offset)).transpose()?,
        ..ChannelArg::default()
    };
    for option in parts {
        channel_option(spec, &mut arg, option)?;
    }
    Ok(arg)
}

fn one_of(what: &str, value: &str, names: &[&str]) -> Result<String, String> {
    let lower = value.to_ascii_lowercase();
    if names.contains(&lower.as_str()) {
        Ok(lower)
    } else {
        Err(format!("{what} `{value}` is not one of {}", names.join(", ")))
    }
}

pub fn slope_named(slope: &str) -> Result<String, String> {
    let lower = slope.to_ascii_lowercase();
    if SLOPES.contains(&lower.as_str()) {
        Ok(lower)
    } else {
        Err(format!("slope `{slope}` is not one of {}", SLOPES.join(", ")))
    }
}

pub fn trigger_body(t: &TriggerArgs) -> Result<Value, String> {
    let kind = one_of("trigger type", t.kind.as_deref().unwrap_or("edge"), TRIGGER_TYPES)?;
    let mut map = serde_json::Map::new();
    if kind != "edge" {
        map.insert("type".into(), kind.into());
    }
    map.insert("channel".into(), t.channel.into());
    if let Some(slope) = &t.slope {
        map.insert("slope".into(), slope_named(slope)?.into());
    }
    for (key, value) in [("polarity", &t.polarity), ("when", &t.when), ("coupling", &t.coupling)] {
        if let Some(v) = value {
            map.insert(key.into(), v.to_ascii_lowercase().replace('-', "_").into());
        }
    }
    for (key, value) in [
        ("level_v", t.level_v),
        ("lower_s", t.lower_s),
        ("upper_s", t.upper_s),
        ("level_a_v", t.level_a_v),
        ("level_b_v", t.level_b_v),
        ("holdoff_s", t.holdoff_s),
    ] {
        if let Some(v) = value {
            map.insert(key.into(), v.into());
        }
    }
    if let Some(reject) = t.noise_reject {
        map.insert("noise_reject".into(), reject.into());
    }
    Ok(Value::Object(map))
}

pub fn arm_body(args: &ArmArgs) -> Result<Value, String> {
    let channels: Vec<ChannelArg> = args.channels.iter().map(ChannelArg::normalised).collect();
    Ok(json!({
        "channels": channels,
        "timebase_s": args.timebase_s,
        "position_s": args.position_s,
        "trigger": trigger_body(&args.trigger)?,
        "timeout_ms": args.timeout_ms,
    }))
}

pub fn run_body(args: &RunArgs) -> Result<Value, String> {
    let channels: Vec<ChannelArg> = args.channels.iter().map(ChannelArg::normalised).collect();
    Ok(json!({ "sweep": one_of("sweep", &args.sweep, SWEEPS)?, "channels": channels, "timeout_ms": args.timeout_ms }))
}

pub fn png_path(out: &Path) -> PathBuf {
    match out.extension() {
        Some(e) if e.eq_ignore_ascii_case("png") => out.to_path_buf(),
        _ => out.with_extension("png"),
    }
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    }
    std::fs::write(path, bytes).map_err(|e| format!("could not write {}: {e}", path.display()))
}

pub fn save_waveform(mut value: Value, out: &Path) -> Result<Value, String> {
    let csv = value
        .as_object_mut()
        .and_then(|m| m.remove("csv"))
        .and_then(|c| c.as_str().map(str::to_string))
        .ok_or("Core's waveform answer has no csv")?;
    write_file(out, csv.as_bytes())?;
    if let Some(map) = value.as_object_mut() {
        map.insert("saved".into(), out.display().to_string().into());
        map.insert("csv_bytes".into(), csv.len().into());
    }
    Ok(value)
}

pub fn save_screenshot(answer: ScopeAnswer, instrument: &str, out: &Path) -> Result<Value, String> {
    let ScopeAnswer::Png { bytes, resource } = answer else {
        return Err("Core answered the screenshot with JSON, not a PNG".to_string());
    };
    let path = png_path(out);
    write_file(&path, &bytes)?;
    Ok(json!({ "instrument": instrument, "resource": resource, "saved": path.display().to_string(), "bytes": bytes.len() }))
}

async fn json_call(core: &CoreClient, name: &str, action: &str, body: Value, waits_ms: u64) -> Result<Value, String> {
    match core.scope_call(name, action, &body, waits_ms).await {
        Ok(ScopeAnswer::Json(v)) => Ok(v),
        Ok(ScopeAnswer::Png { .. }) => Err(format!("Core answered scope {action} with a PNG, not JSON")),
        Err(e) => Err(format!("scope {action} failed: {e:#}")),
    }
}

fn text(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn number(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_f64).map(|n| n.to_string()).unwrap_or_else(|| "?".to_string())
}

pub fn channel_line(c: &Value) -> String {
    format!(
        "CH{} {} attenuation {}x, {} V/div, offset {} V, {} coupling, bw limit {}",
        number(c, "channel"),
        if c.get("display").and_then(Value::as_bool).unwrap_or(false) { "on" } else { "off" },
        number(c, "attenuation"),
        number(c, "scale_v"),
        number(c, "offset_v"),
        text(c, "coupling"),
        text(c, "bw_limit")
    )
}

pub async fn identify(core: &CoreClient, name: &str) -> Report {
    match json_call(core, name, "identify", json!({}), 0).await {
        Ok(v) => {
            let mut human = format!(
                "{}\ntrigger: {}, mode {}, sweep {}",
                text(&v, "idn"),
                text(&v, "trigger_status"),
                text(&v, "trigger_mode"),
                text(&v, "sweep")
            );
            for c in v.get("channels").and_then(Value::as_array).into_iter().flatten() {
                human.push('\n');
                human.push_str(&channel_line(c));
            }
            Report::done(true, v, human)
        }
        Err(e) => Report::failed(e),
    }
}

pub async fn measure(core: &CoreClient, name: &str, item: &str, channel: u8) -> Report {
    match json_call(core, name, "measure", json!({ "item": item, "channel": channel }), 0).await {
        Ok(v) => {
            let human = format!("CHANnel{channel} {item} {}", text(&v, "reply"));
            Report::done(true, v, human)
        }
        Err(e) => Report::failed(e),
    }
}

pub async fn arm(core: &CoreClient, name: &str, args: &ArmArgs) -> Report {
    let body = match arm_body(args) {
        Ok(b) => b,
        Err(e) => return Report::failed(e),
    };
    match json_call(core, name, "arm", body, args.timeout_ms).await {
        Ok(v) => {
            let armed = v.get("armed").and_then(Value::as_bool).unwrap_or(false);
            let human = arm_human(&v, armed, args.timeout_ms);
            Report::done(armed, v, human)
        }
        Err(e) => Report::failed(e),
    }
}

pub fn arm_human(v: &Value, armed: bool, timeout_ms: u64) -> String {
    let status = text(v, "trigger_status");
    let triggered = v.get("triggered").and_then(Value::as_bool).unwrap_or(false);
    match (armed, triggered, status.as_str()) {
        (true, true, _) => format!("armed and already triggered ({status}): the trigger fired before the first poll; read it with scope-waveform or scope-screenshot"),
        (true, false, "TD") => "armed and the trigger fired (TD): scope-wait for STOP before reading it".to_string(),
        (true, false, _) => format!("armed: {status}"),
        (false, _, _) => format!("not armed after {timeout_ms} ms, trigger status {status}"),
    }
}

pub async fn run(core: &CoreClient, name: &str, args: &RunArgs) -> Report {
    let body = match run_body(args) {
        Ok(b) => b,
        Err(e) => return Report::failed(e),
    };
    match json_call(core, name, "run", body, args.timeout_ms).await {
        Ok(v) => {
            let running = v.get("running").and_then(Value::as_bool).unwrap_or(false);
            let human = if running {
                format!("running, sweep {}, trigger status {}", text(&v, "sweep"), text(&v, "trigger_status"))
            } else {
                format!("not running after {} ms, trigger status {}", args.timeout_ms, text(&v, "trigger_status"))
            };
            Report::done(running, v, human)
        }
        Err(e) => Report::failed(e),
    }
}

pub async fn stop(core: &CoreClient, name: &str, timeout_ms: u64) -> Report {
    match json_call(core, name, "stop", json!({ "timeout_ms": timeout_ms }), timeout_ms).await {
        Ok(v) => {
            let stopped = v.get("stopped").and_then(Value::as_bool).unwrap_or(false);
            let human = if stopped {
                "stopped".to_string()
            } else {
                format!("not stopped after {timeout_ms} ms, trigger status {}", text(&v, "trigger_status"))
            };
            Report::done(stopped, v, human)
        }
        Err(e) => Report::failed(e),
    }
}

pub async fn wait(core: &CoreClient, name: &str, timeout_ms: u64) -> Report {
    match json_call(core, name, "wait", json!({ "timeout_ms": timeout_ms }), timeout_ms).await {
        Ok(v) => {
            let triggered = v.get("triggered").and_then(Value::as_bool).unwrap_or(false);
            let human = if triggered {
                "triggered".to_string()
            } else {
                format!("no trigger after {timeout_ms} ms, trigger status {}", text(&v, "trigger_status"))
            };
            Report::done(triggered, v, human)
        }
        Err(e) => Report::failed(e),
    }
}

pub async fn waveform(core: &CoreClient, name: &str, channels: &[u8], out: &Path) -> Report {
    match json_call(core, name, "waveform", json!({ "channels": channels }), 0).await.and_then(|v| save_waveform(v, out)) {
        Ok(v) => {
            let human = format!("saved {} {} points", out.display(), v.get("points").and_then(Value::as_u64).unwrap_or(0));
            Report::done(true, v, human)
        }
        Err(e) => Report::failed(e),
    }
}

pub async fn screenshot(core: &CoreClient, name: &str, out: &Path) -> Report {
    let saved = match core.scope_call(name, "screenshot", &json!({}), 0).await {
        Ok(answer) => save_screenshot(answer, name, out),
        Err(e) => Err(format!("scope screenshot failed: {e:#}")),
    };
    match saved {
        Ok(v) => {
            let human = format!("saved {} {} bytes", text(&v, "saved"), v.get("bytes").and_then(Value::as_u64).unwrap_or(0));
            Report::done(true, v, human)
        }
        Err(e) => Report::failed(e),
    }
}

pub async fn query(core: &CoreClient, name: &str, line: &str, block: bool) -> Report {
    match json_call(core, name, "query", json!({ "line": line, "block": block }), 0).await {
        Ok(v) => {
            let human = if block {
                format!("{} block bytes (base64 under --json)", v.get("block_bytes").and_then(Value::as_u64).unwrap_or(0))
            } else {
                text(&v, "reply")
            };
            Report::done(true, v, human)
        }
        Err(e) => Report::failed(e),
    }
}

const INSTRUMENT_HELP: &str = "A declared usbtmc instrument (declare_instrument with protocol \"usbtmc\"; list_instruments).";

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ScopeIdentifyParams {
    #[schemars(description = INSTRUMENT_HELP)]
    pub instrument: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ScopeMeasureParams {
    #[schemars(description = INSTRUMENT_HELP)]
    pub instrument: String,
    #[schemars(description = "The scope's own measurement name, ASCII letters only: VPP, VMAX, VMIN, VAVG, VRMS, FREQuency, PERiod, RTIMe, FTIMe, PWIDth, NWIDth, ...")]
    pub item: String,
    #[schemars(description = "Analog channel, 1 to 4.")]
    pub channel: u8,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ScopeArmParams {
    #[schemars(description = INSTRUMENT_HELP)]
    pub instrument: String,
    #[schemars(description = "Channels to switch on and set up; each {channel, scale_v?, offset_v?, attenuation?, coupling?, bw_limit?}. A field left out is left as the scope has it. Omitted, no channel is touched.")]
    #[serde(default)]
    pub channels: Vec<ChannelArg>,
    #[schemars(description = "Horizontal scale in seconds per division, above zero.")]
    pub timebase_s: f64,
    #[schemars(description = "Horizontal position (trigger offset) in seconds; default 0.")]
    #[serde(default)]
    pub position_s: f64,
    #[schemars(description = "\"edge\" (default), \"slope\" or \"pulse\". edge takes slope and level_v (and trigger_coupling); slope takes polarity, when, lower_s/upper_s, level_a_v and level_b_v; pulse takes polarity, when, lower_s/upper_s and level_v. A field another type takes is refused.")]
    pub trigger_type: Option<String>,
    #[schemars(description = "Trigger source channel, 1 to 4.")]
    pub trigger_channel: u8,
    #[schemars(description = "Edge trigger only: \"positive\", \"negative\" or \"either\".")]
    pub slope: Option<String>,
    #[schemars(description = "Edge or pulse trigger level in volts. When channels sets the source's scale_v, it must lie within 5 divisions of the screen centre: -5 x scale_v - offset_v to 5 x scale_v - offset_v.")]
    pub level_v: Option<f64>,
    #[schemars(description = "Slope or pulse trigger: \"positive\" (a rising transition, a high pulse) or \"negative\".")]
    pub polarity: Option<String>,
    #[schemars(description = "Slope or pulse trigger condition on the transition time (slope: the time to cross from level_b_v to level_a_v) or the pulse width: \"greater\" (above lower_s), \"less\" (below upper_s) or \"within\" (between lower_s and upper_s). A slope trigger with greater catches a slow ramp and ignores fast spikes.")]
    pub when: Option<String>,
    #[schemars(description = "Lower time bound in seconds, for when greater or within: 800 ps to 10 s, below upper_s.")]
    pub lower_s: Option<f64>,
    #[schemars(description = "Upper time bound in seconds, for when less or within: 800 ps to 10 s.")]
    pub upper_s: Option<f64>,
    #[schemars(description = "Slope trigger upper level A in volts, above level_b_v; same range rule as level_v.")]
    pub level_a_v: Option<f64>,
    #[schemars(description = "Slope trigger lower level B in volts, below level_a_v.")]
    pub level_b_v: Option<f64>,
    #[schemars(description = "Any trigger type: holdoff in seconds, 8 ns to 10 s; the scope does not re-arm until it has passed.")]
    pub holdoff_s: Option<f64>,
    #[schemars(description = "Any trigger type: true turns the scope's trigger noise rejection on, false off. Omitted, left as it is.")]
    pub noise_reject: Option<bool>,
    #[schemars(description = "Edge trigger only (the scope takes trigger coupling for an edge trigger on an analog channel): \"dc\", \"ac\", \"lf_reject\" or \"hf_reject\".")]
    pub trigger_coupling: Option<String>,
    #[schemars(description = "How long to wait, all told, for the scope to leave STOP after :RUN and then to read WAIT, RUN, TD or STOP after :SINGle; default 10000, max 300000.")]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ScopeRunParams {
    #[schemars(description = INSTRUMENT_HELP)]
    pub instrument: String,
    #[schemars(description = "\"auto\" (default: the screen updates whether or not the trigger fires, the way to watch a steady level) or \"normal\" (it updates on each trigger).")]
    pub sweep: Option<String>,
    #[schemars(description = "Channels to switch on and set up first, as scope_arm's channels.")]
    #[serde(default)]
    pub channels: Vec<ChannelArg>,
    #[schemars(description = "How long to wait for the trigger status to leave STOP after :RUN; default 10000, max 300000.")]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ScopeStopParams {
    #[schemars(description = INSTRUMENT_HELP)]
    pub instrument: String,
    #[schemars(description = "How long to wait for the trigger status to read STOP after :STOP; default 10000, max 300000.")]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ScopeWaitParams {
    #[schemars(description = INSTRUMENT_HELP)]
    pub instrument: String,
    #[schemars(description = "How long to wait for the trigger status to read STOP; default 30000, max 300000.")]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ScopeWaveformParams {
    #[schemars(description = INSTRUMENT_HELP)]
    pub instrument: String,
    #[schemars(description = "Analog channels to read, 1 to 4, each once.")]
    pub channels: Vec<u8>,
    #[schemars(description = "Path of the CSV to write on the machine this server runs on; absolute, since a relative path resolves against this server's working directory.")]
    pub out: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ScopeScreenshotParams {
    #[schemars(description = INSTRUMENT_HELP)]
    pub instrument: String,
    #[schemars(description = "Path of the PNG to write on the machine this server runs on (the extension becomes .png); absolute.")]
    pub out: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ScopeQueryParams {
    #[schemars(description = INSTRUMENT_HELP)]
    pub instrument: String,
    #[schemars(description = "One SCPI query on Core's read-only allowlist (*IDN?, *OPC?, *STB?, *ESE?, *SRE?, or a query under :MEASure, :CHANnel<n>, :TIMebase, :TRIGger, :ACQuire, :WAVeform, or :SYSTem:VERSion?, :SYSTem:ERRor:COUNt?), printable ASCII, no `;`. Only :MEASure:ITEM? <item>[,<source>[,<source>]] and :MEASure:STATistic:ITEM? <type>,<item>[,<source>[,<source>]] take parameters, after one space, e.g. \":MEASure:ITEM? VPP,CHANnel1\". The terminator is added.")]
    pub line: String,
    #[schemars(description = "The reply is an IEEE 488.2 definite-length block: return its payload base64 instead of a text line.")]
    #[serde(default)]
    pub block: bool,
}

impl ScopeArmParams {
    pub fn args(&self) -> ArmArgs {
        ArmArgs {
            channels: self.channels.clone(),
            timebase_s: self.timebase_s,
            position_s: self.position_s,
            trigger: TriggerArgs {
                kind: self.trigger_type.clone(),
                channel: self.trigger_channel,
                slope: self.slope.clone(),
                level_v: self.level_v,
                polarity: self.polarity.clone(),
                when: self.when.clone(),
                lower_s: self.lower_s,
                upper_s: self.upper_s,
                level_a_v: self.level_a_v,
                level_b_v: self.level_b_v,
                holdoff_s: self.holdoff_s,
                noise_reject: self.noise_reject,
                coupling: self.trigger_coupling.clone(),
            },
            timeout_ms: self.timeout_ms.unwrap_or(DEFAULT_ARM_TIMEOUT_MS),
        }
    }
}

impl ScopeRunParams {
    pub fn args(&self) -> RunArgs {
        RunArgs {
            sweep: self.sweep.clone().unwrap_or_else(|| SWEEPS[0].to_string()),
            channels: self.channels.clone(),
            timeout_ms: self.timeout_ms.unwrap_or(DEFAULT_RUN_TIMEOUT_MS),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("scope-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn scaled(channel: u8, scale_v: f64, offset_v: Option<f64>) -> ChannelArg {
        ChannelArg { channel, scale_v: Some(scale_v), offset_v, ..ChannelArg::default() }
    }

    #[test]
    fn a_channel_spec_is_channel_scale_an_optional_offset_and_named_settings() {
        assert_eq!(parse_channel_spec("1:0.5:-1.2").unwrap(), scaled(1, 0.5, Some(-1.2)));
        assert_eq!(parse_channel_spec("3:2").unwrap(), scaled(3, 2.0, None));
        assert_eq!(parse_channel_spec("2").unwrap(), ChannelArg { channel: 2, ..ChannelArg::default() });
        assert_eq!(
            parse_channel_spec("4:2:-6,attenuation=10x,coupling=AC,bw=20m").unwrap(),
            ChannelArg { attenuation: Some(10.0), coupling: Some("AC".into()), bw_limit: Some("20m".into()), ..scaled(4, 2.0, Some(-6.0)) }
        );
        assert_eq!(parse_channel_spec("1,atten=0.1").unwrap().attenuation, Some(0.1));
        for bad in ["1:a", "x:1", "1:1:1:1", "1:1:z", "1,attenuation", "1,attenuation=ten", "1,gain=2"] {
            assert!(parse_channel_spec(bad).is_err(), "{bad}");
        }
    }

    fn edge_args() -> ArmArgs {
        ArmArgs {
            channels: vec![scaled(2, 1.0, Some(0.5))],
            timebase_s: 0.001,
            position_s: 0.0,
            trigger: TriggerArgs { channel: 2, slope: Some("Positive".into()), level_v: Some(1.65), ..TriggerArgs::default() },
            timeout_ms: 5000,
        }
    }

    #[test]
    fn the_edge_arm_body_is_the_form_an_older_core_parses() {
        assert_eq!(
            arm_body(&edge_args()).unwrap(),
            json!({
                "channels": [{"channel": 2, "scale_v": 1.0, "offset_v": 0.5}],
                "timebase_s": 0.001, "position_s": 0.0,
                "trigger": {"channel": 2, "slope": "positive", "level_v": 1.65},
                "timeout_ms": 5000
            })
        );
        let mut bad = edge_args();
        bad.trigger.slope = Some("RFALl".into());
        assert!(arm_body(&bad).unwrap_err().contains("positive, negative, either"));
        bad.trigger = TriggerArgs { kind: Some("window".into()), ..edge_args().trigger };
        assert!(arm_body(&bad).unwrap_err().contains("edge, slope, pulse"));
    }

    #[test]
    fn a_slope_arm_body_carries_its_type_bounds_levels_and_channel_setup() {
        let args = ArmArgs {
            channels: vec![ChannelArg { attenuation: Some(10.0), coupling: Some("DC".into()), bw_limit: Some("20m".into()), ..scaled(3, 2.0, None) }],
            timebase_s: 0.05,
            position_s: 0.2,
            trigger: TriggerArgs {
                kind: Some("Slope".into()),
                channel: 3,
                polarity: Some("Positive".into()),
                when: Some("GREATER".into()),
                lower_s: Some(0.01),
                level_a_v: Some(4.5),
                level_b_v: Some(0.5),
                holdoff_s: Some(0.5),
                noise_reject: Some(true),
                ..TriggerArgs::default()
            },
            timeout_ms: 10000,
        };
        assert_eq!(
            arm_body(&args).unwrap(),
            json!({
                "channels": [{"channel": 3, "scale_v": 2.0, "attenuation": 10.0, "coupling": "dc", "bw_limit": "20M"}],
                "timebase_s": 0.05, "position_s": 0.2,
                "trigger": {
                    "type": "slope", "channel": 3, "polarity": "positive", "when": "greater",
                    "lower_s": 0.01, "level_a_v": 4.5, "level_b_v": 0.5, "holdoff_s": 0.5, "noise_reject": true
                },
                "timeout_ms": 10000
            })
        );
        let pulse = TriggerArgs { kind: Some("pulse".into()), channel: 1, coupling: Some("LF-Reject".into()), ..TriggerArgs::default() };
        assert_eq!(trigger_body(&pulse).unwrap(), json!({"type": "pulse", "channel": 1, "coupling": "lf_reject"}));
    }

    #[test]
    fn a_run_body_names_its_sweep_and_the_reports_say_what_the_scope_did() {
        let args = RunArgs { sweep: "NORMAL".into(), channels: vec![ChannelArg { channel: 1, bw_limit: Some("OFF".into()), ..ChannelArg::default() }], timeout_ms: 2000 };
        assert_eq!(run_body(&args).unwrap(), json!({"sweep": "normal", "channels": [{"channel": 1, "bw_limit": "off"}], "timeout_ms": 2000}));
        assert!(run_body(&RunArgs { sweep: "single".into(), ..args }).unwrap_err().contains("auto, normal"));
        assert!(arm_human(&json!({"triggered": true, "trigger_status": "STOP"}), true, 10).contains("already triggered"));
        assert!(arm_human(&json!({"triggered": false, "trigger_status": "TD"}), true, 10).contains("scope-wait"));
        assert_eq!(arm_human(&json!({"triggered": false, "trigger_status": "WAIT"}), true, 10), "armed: WAIT");
        assert_eq!(arm_human(&json!({"trigger_status": "STOP"}), false, 10), "not armed after 10 ms, trigger status STOP");
        let line = channel_line(&json!({"channel": 2, "display": true, "attenuation": 10.0, "scale_v": 2.0, "offset_v": -6.0, "coupling": "DC", "bw_limit": "20M"}));
        assert_eq!(line, "CH2 on attenuation 10x, 2 V/div, offset -6 V, DC coupling, bw limit 20M");
    }

    #[test]
    fn a_waveform_is_saved_as_csv_and_left_out_of_the_answer() {
        let dir = scratch("wave");
        let out = dir.join("sub/trace.csv");
        let v = save_waveform(json!({"points": 2, "csv": "time_s,ch1_v\n0,1\n"}), &out).unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "time_s,ch1_v\n0,1\n");
        assert!(v.get("csv").is_none());
        assert_eq!((v["csv_bytes"].as_u64(), v["saved"].as_str()), (Some(17), Some(out.to_str().unwrap())));
        assert!(save_waveform(json!({"points": 2}), &out).unwrap_err().contains("no csv"));
    }

    #[test]
    fn a_screenshot_is_saved_with_a_png_extension() {
        let dir = scratch("shot");
        let answer = ScopeAnswer::Png { bytes: b"\x89PNG data".to_vec(), resource: Some("USB0::1::2::3::INSTR".into()) };
        let v = save_screenshot(answer, "scope", &dir.join("screen.bmp")).unwrap();
        let saved = dir.join("screen.png");
        assert_eq!(v["saved"], saved.display().to_string());
        assert_eq!(std::fs::read(&saved).unwrap(), b"\x89PNG data");
        assert_eq!(png_path(Path::new("a/b.PNG")), Path::new("a/b.PNG"));
        assert!(save_screenshot(ScopeAnswer::Json(json!({})), "scope", &saved).is_err());
    }
}
