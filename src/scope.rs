use embarch_core_client::scope::ScopeAnswer;
use embarch_core_client::CoreClient;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub const DEFAULT_ARM_TIMEOUT_MS: u64 = 10_000;
pub const DEFAULT_WAIT_TIMEOUT_MS: u64 = 30_000;
pub const SLOPES: &[&str] = &["positive", "negative", "either"];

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

#[derive(Debug, Clone, PartialEq, serde::Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChannelArg {
    #[schemars(description = "Analog channel, 1 to 4.")]
    pub channel: u8,
    #[schemars(description = "Vertical scale in volts per division, above zero.")]
    pub scale_v: f64,
    #[schemars(description = "Vertical offset in volts; default 0.")]
    #[serde(default)]
    pub offset_v: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ArmArgs {
    pub channels: Vec<ChannelArg>,
    pub timebase_s: f64,
    pub position_s: f64,
    pub trigger_channel: u8,
    pub slope: String,
    pub level_v: f64,
    pub timeout_ms: u64,
}

pub fn parse_channel_spec(spec: &str) -> Result<ChannelArg, String> {
    let fields: Vec<&str> = spec.split(':').collect();
    let number = |what: &str, text: &str| text.trim().parse::<f64>().map_err(|_| format!("--chan `{spec}`: {what} `{text}` is not a number"));
    match fields.as_slice() {
        [channel, scale] | [channel, scale, _] => Ok(ChannelArg {
            channel: channel.trim().parse().map_err(|_| format!("--chan `{spec}`: channel `{channel}` is not a channel number"))?,
            scale_v: number("volts per division", scale)?,
            offset_v: match fields.get(2) {
                Some(offset) => number("offset", offset)?,
                None => 0.0,
            },
        }),
        _ => Err(format!("--chan `{spec}` is not CHANNEL:VOLTS_PER_DIV[:OFFSET_V]")),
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

pub fn arm_body(args: &ArmArgs) -> Result<Value, String> {
    Ok(json!({
        "channels": args.channels,
        "timebase_s": args.timebase_s,
        "position_s": args.position_s,
        "trigger": { "channel": args.trigger_channel, "slope": slope_named(&args.slope)?, "level_v": args.level_v },
        "timeout_ms": args.timeout_ms,
    }))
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

pub async fn identify(core: &CoreClient, name: &str) -> Report {
    match json_call(core, name, "identify", json!({}), 0).await {
        Ok(v) => {
            let human = format!("{}\ntrigger: {}", text(&v, "idn"), text(&v, "trigger_status"));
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
            let human = if armed {
                format!("armed: {}", text(&v, "trigger_status"))
            } else {
                format!("not armed after {} ms, trigger status {}", args.timeout_ms, text(&v, "trigger_status"))
            };
            Report::done(armed, v, human)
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
    #[schemars(description = "Channels to switch on and scale; each {channel, scale_v, offset_v}. Omitted, no channel's scale is touched.")]
    #[serde(default)]
    pub channels: Vec<ChannelArg>,
    #[schemars(description = "Horizontal scale in seconds per division, above zero.")]
    pub timebase_s: f64,
    #[schemars(description = "Horizontal position (trigger offset) in seconds; default 0.")]
    #[serde(default)]
    pub position_s: f64,
    #[schemars(description = "Edge trigger source channel, 1 to 4.")]
    pub trigger_channel: u8,
    #[schemars(description = "\"positive\", \"negative\" or \"either\".")]
    pub slope: String,
    #[schemars(description = "Edge trigger level in volts.")]
    pub level_v: f64,
    #[schemars(description = "How long to wait for the trigger to read WAIT or RUN after :SINGle; default 10000, max 300000.")]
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
            trigger_channel: self.trigger_channel,
            slope: self.slope.clone(),
            level_v: self.level_v,
            timeout_ms: self.timeout_ms.unwrap_or(DEFAULT_ARM_TIMEOUT_MS),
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

    #[test]
    fn a_channel_spec_is_channel_scale_and_an_optional_offset() {
        assert_eq!(parse_channel_spec("1:0.5:-1.2").unwrap(), ChannelArg { channel: 1, scale_v: 0.5, offset_v: -1.2 });
        assert_eq!(parse_channel_spec("3:2").unwrap(), ChannelArg { channel: 3, scale_v: 2.0, offset_v: 0.0 });
        for bad in ["1", "1:a", "x:1", "1:1:1:1", "1:1:z"] {
            assert!(parse_channel_spec(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_arm_body_is_what_core_parses() {
        let args = ArmArgs {
            channels: vec![ChannelArg { channel: 2, scale_v: 1.0, offset_v: 0.5 }],
            timebase_s: 0.001,
            position_s: 0.0,
            trigger_channel: 2,
            slope: "Positive".into(),
            level_v: 1.65,
            timeout_ms: 5000,
        };
        assert_eq!(
            arm_body(&args).unwrap(),
            json!({
                "channels": [{"channel": 2, "scale_v": 1.0, "offset_v": 0.5}],
                "timebase_s": 0.001, "position_s": 0.0,
                "trigger": {"channel": 2, "slope": "positive", "level_v": 1.65},
                "timeout_ms": 5000
            })
        );
        let bad = ArmArgs { slope: "RFALl".into(), ..args };
        assert!(arm_body(&bad).unwrap_err().contains("positive, negative, either"));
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
