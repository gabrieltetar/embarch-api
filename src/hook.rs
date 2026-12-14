use clap::Args;
use fancy_regex::{Regex, RegexBuilder};
use serde_json::{json, Map, Value};
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const ABOUT: &str = "The suite's policy hook engine for Claude Code: hookify-format rules over a PreToolUse payload on stdin, or a SessionStart policy text. Needs no config and no Core, and always exits 0 as a hook";
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(8);
const COMMAND_POLL: Duration = Duration::from_millis(10);
pub const DEFAULT_CASE_CWD: &str = "/work/firmware-repo";
const PREFIX: &str = "embarch-api hook";
const FRONTMATTER_FENCE: &str = "---";
const CASES_SUFFIXES: [&str; 2] = [".cases.json", "-cases.json"];
const RULE_EXTENSION: &str = "md";

#[derive(Args, Debug, Clone, Default)]
pub struct HookArgs {
    #[arg(
        long = "rules-dir",
        value_name = "DIR",
        help = "A folder of hookify-format rule files (*.md); repeatable. With a PreToolUse payload on stdin, prints the deny or additionalContext JSON Claude Code reads"
    )]
    pub rules_dir: Vec<PathBuf>,
    #[arg(
        long,
        value_name = "FILE",
        help = "Print FILE as a SessionStart hook's additionalContext (with --rules-dir too: only when the payload's hook_event_name is SessionStart)"
    )]
    pub session_start: Option<PathBuf>,
    #[arg(long, help = "Load every rule, run every <rule>.cases.json beside it, and report; exits 1 on a problem or a failed case")]
    pub check: bool,
    #[arg(long, requires = "check", help = "With --check, a rule with no cases file is a problem")]
    pub require_cases: bool,
    #[arg(
        long = "cases",
        value_name = "FILE",
        help = "Run this cases file against the rule its name names (<rule>.cases.json or <rule>-cases.json); repeatable; implies --check"
    )]
    pub cases: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FrontValue {
    Text(String),
    Flag(bool),
    List(Vec<ListItem>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum ListItem {
    Text(String),
    Map(Vec<(String, String)>),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Frontmatter {
    entries: Vec<(String, FrontValue)>,
}

impl Frontmatter {
    pub fn get(&self, key: &str) -> Option<&FrontValue> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    fn set(&mut self, key: String, value: FrontValue) {
        match self.entries.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = value,
            None => self.entries.push((key, value)),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn text(&self, key: &str) -> Option<String> {
        self.get(key).map(FrontValue::as_text).filter(|s| !s.is_empty())
    }
}

impl FrontValue {
    fn as_text(&self) -> String {
        match self {
            FrontValue::Text(s) => s.clone(),
            FrontValue::Flag(true) => "True".to_string(),
            FrontValue::Flag(false) => "False".to_string(),
            FrontValue::List(items) => format!("{items:?}"),
        }
    }

    fn truthy(&self) -> bool {
        match self {
            FrontValue::Text(s) => !s.is_empty(),
            FrontValue::Flag(b) => *b,
            FrontValue::List(items) => !items.is_empty(),
        }
    }
}

fn unquote(value: &str) -> String {
    value.trim_matches('"').trim_matches('\'').to_string()
}

fn indent_of(line: &str) -> usize {
    line.chars().count() - line.trim_start().chars().count()
}

pub fn extract_frontmatter(content: &str) -> (Frontmatter, String) {
    let mut front = Frontmatter::default();
    if !content.starts_with(FRONTMATTER_FENCE) {
        return (front, content.to_string());
    }
    let after_open = &content[FRONTMATTER_FENCE.len()..];
    let Some(close) = after_open.find(FRONTMATTER_FENCE) else {
        return (front, content.to_string());
    };
    let text = &after_open[..close];
    let message = after_open[close + FRONTMATTER_FENCE.len()..].trim().to_string();

    let mut current_key: Option<String> = None;
    let mut current_list: Vec<ListItem> = Vec::new();
    let mut current_dict: Vec<(String, String)> = Vec::new();
    let mut in_list = false;
    let mut in_dict_item = false;

    for line in text.split('\n') {
        let stripped = line.trim();
        if stripped.is_empty() || stripped.starts_with('#') {
            continue;
        }
        let indent = indent_of(line);
        if indent == 0 && line.contains(':') && !stripped.starts_with('-') {
            if in_list {
                if let Some(key) = current_key.clone() {
                    if in_dict_item && !current_dict.is_empty() {
                        current_list.push(ListItem::Map(std::mem::take(&mut current_dict)));
                    }
                    front.set(key, FrontValue::List(std::mem::take(&mut current_list)));
                    in_list = false;
                    in_dict_item = false;
                }
            }
            let (key, value) = line.split_once(':').unwrap_or((line, ""));
            let key = key.trim().to_string();
            let value = value.trim();
            if value.is_empty() {
                current_key = Some(key);
                in_list = true;
                current_list = Vec::new();
            } else {
                let value = unquote(value);
                let parsed = match value.to_lowercase().as_str() {
                    "true" => FrontValue::Flag(true),
                    "false" => FrontValue::Flag(false),
                    _ => FrontValue::Text(value),
                };
                front.set(key, parsed);
            }
        } else if stripped.starts_with('-') && in_list {
            if in_dict_item && !current_dict.is_empty() {
                current_list.push(ListItem::Map(std::mem::take(&mut current_dict)));
            }
            let item = stripped[1..].trim();
            if item.contains(':') && item.contains(',') {
                let mut dict = Vec::new();
                for part in item.split(',') {
                    if let Some((k, v)) = part.split_once(':') {
                        upsert(&mut dict, k.trim().to_string(), unquote(v.trim()));
                    }
                }
                current_list.push(ListItem::Map(dict));
                in_dict_item = false;
            } else if let Some((k, v)) = item.split_once(':') {
                in_dict_item = true;
                current_dict = vec![(k.trim().to_string(), unquote(v.trim()))];
            } else {
                current_list.push(ListItem::Text(unquote(item)));
                in_dict_item = false;
            }
        } else if indent > 2 && in_dict_item && line.contains(':') {
            if let Some((k, v)) = stripped.split_once(':') {
                upsert(&mut current_dict, k.trim().to_string(), unquote(v.trim()));
            }
        }
    }
    if in_list {
        if let Some(key) = current_key {
            if in_dict_item && !current_dict.is_empty() {
                current_list.push(ListItem::Map(current_dict));
            }
            front.set(key, FrontValue::List(current_list));
        }
    }
    (front, message)
}

fn upsert(dict: &mut Vec<(String, String)>, key: String, value: String) {
    match dict.iter_mut().find(|(k, _)| *k == key) {
        Some(slot) => slot.1 = value,
        None => dict.push((key, value)),
    }
}

#[derive(Debug, Clone)]
pub struct Condition {
    pub field: String,
    pub operator: String,
    pub pattern: String,
    regex: OnceLock<Result<Regex, String>>,
}

#[derive(Debug, Clone)]
pub struct Rule {
    pub file: PathBuf,
    pub stem: String,
    pub name: String,
    pub enabled: bool,
    pub event: String,
    pub action: String,
    pub tool_matcher: Option<String>,
    pub conditions: Vec<Condition>,
    pub message: String,
    pub command: Option<String>,
    command_enabled: bool,
    cwd: Option<Regex>,
    tools: Option<Regex>,
}

pub const ACTION_BLOCK: &str = "block";
pub const ACTION_COMMAND: &str = "command";
const EVENT_ALL: &str = "all";
const EVENT_BASH: &str = "bash";
const EVENT_FILE: &str = "file";
const OPERATOR_REGEX: &str = "regex_match";

fn rule_regex(pattern: &str) -> Result<Regex, String> {
    RegexBuilder::new(pattern).case_insensitive(true).build().map_err(|e| format!("invalid regex {pattern:?}: {e}"))
}

fn scope_regex(pattern: &str, what: &str) -> Result<Regex, String> {
    Regex::new(pattern).map_err(|e| format!("invalid {what} regex {pattern:?}: {e}"))
}

fn whole_match(pattern: &str) -> String {
    format!(r"\A(?:{pattern})\z")
}

fn legacy_field(event: &str) -> &'static str {
    match event {
        EVENT_BASH => "command",
        EVENT_FILE => "new_text",
        _ => "content",
    }
}

impl Rule {
    pub fn parse(file: &Path, content: &str) -> Result<Rule, String> {
        let (front, message) = extract_frontmatter(content);
        if front.is_empty() {
            return Err("no frontmatter (a rule file starts with ---)".to_string());
        }
        let event = front.get("event").map(FrontValue::as_text).unwrap_or_else(|| EVENT_ALL.to_string());
        let action = front.get("action").map(FrontValue::as_text).unwrap_or_else(|| "warn".to_string());
        let mut conditions = Vec::new();
        if let Some(FrontValue::List(items)) = front.get("conditions") {
            for item in items {
                let ListItem::Map(pairs) = item else {
                    return Err(format!("a condition is not a field/operator/pattern map: {item:?}"));
                };
                let get = |k: &str, default: &str| {
                    pairs.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone()).unwrap_or_else(|| default.to_string())
                };
                conditions.push(Condition::new(get("field", ""), get("operator", OPERATOR_REGEX), get("pattern", "")));
            }
        }
        if conditions.is_empty() {
            if let Some(pattern) = front.get("pattern").filter(|v| v.truthy()) {
                conditions.push(Condition::new(legacy_field(&event).to_string(), OPERATOR_REGEX.to_string(), pattern.as_text()));
            }
        }
        let cwd = match front.text("cwd") {
            Some(p) => Some(scope_regex(&p, "cwd")?),
            None => None,
        };
        let tools = match front.text("tools") {
            Some(p) => Some(scope_regex(&whole_match(&p), "tools")?),
            None => None,
        };
        Ok(Rule {
            stem: file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
            file: file.to_path_buf(),
            name: front.get("name").map(FrontValue::as_text).unwrap_or_else(|| "unnamed".to_string()),
            enabled: front.get("enabled").map(FrontValue::truthy).unwrap_or(true),
            command_enabled: front.get("enabled") != Some(&FrontValue::Flag(false)),
            event,
            action,
            tool_matcher: front.text("tool_matcher"),
            conditions,
            message,
            command: front.text("command"),
            cwd,
            tools,
        })
    }

    pub fn validate(&self) -> Result<(), String> {
        for condition in &self.conditions {
            if condition.operator == OPERATOR_REGEX {
                condition.regex()?;
            }
        }
        Ok(())
    }

    fn in_scope(&self, cwd: &str) -> Result<bool, String> {
        match &self.cwd {
            None => Ok(true),
            Some(re) => re.is_match(cwd).map_err(|e| format!("{}: cwd regex: {e}", self.stem)),
        }
    }

    fn runs_command_for(&self, tool: &str, cwd: &str) -> Result<bool, String> {
        if self.action != ACTION_COMMAND || !self.command_enabled || self.command.is_none() {
            return Ok(false);
        }
        let tool_ok = match &self.tools {
            None => true,
            Some(re) => re.is_match(tool).map_err(|e| format!("{}: tools regex: {e}", self.stem))?,
        };
        Ok(tool_ok && self.in_scope(cwd)?)
    }

    fn applies_to_event(&self, tool_event: Option<&str>) -> bool {
        self.event == EVENT_ALL || Some(self.event.as_str()) == tool_event
    }

    fn tool_matches(&self, tool: &str) -> bool {
        match self.tool_matcher.as_deref() {
            None | Some("*") => true,
            Some(m) => m.split('|').any(|t| t == tool),
        }
    }

    fn matches(&self, tool: &str, input: &Value) -> Result<bool, String> {
        if !self.tool_matches(tool) || self.conditions.is_empty() {
            return Ok(false);
        }
        for condition in &self.conditions {
            if !condition.holds(tool, input).map_err(|e| format!("{}: {e}", self.stem))? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl Condition {
    fn new(field: String, operator: String, pattern: String) -> Condition {
        Condition { field, operator, pattern, regex: OnceLock::new() }
    }

    fn regex(&self) -> Result<&Regex, String> {
        self.regex.get_or_init(|| rule_regex(&self.pattern)).as_ref().map_err(String::clone)
    }

    fn holds(&self, tool: &str, input: &Value) -> Result<bool, String> {
        let Some(value) = extract_field(&self.field, tool, input) else {
            return Ok(false);
        };
        Ok(match self.operator.as_str() {
            OPERATOR_REGEX => self.regex()?.is_match(&value).map_err(|e| format!("pattern {:?}: {e}", self.pattern))?,
            "contains" => value.contains(&self.pattern),
            "equals" => value == self.pattern,
            "not_contains" => !value.contains(&self.pattern),
            "starts_with" => value.starts_with(&self.pattern),
            "ends_with" => value.ends_with(&self.pattern),
            _ => false,
        })
    }
}

pub fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => py_quote(s),
        Value::Array(items) => format!("[{}]", items.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(map) => {
            format!("{{{}}}", map.iter().map(|(k, v)| format!("{}: {}", py_quote(k), py_repr(v))).collect::<Vec<_>>().join(", "))
        }
    }
}

fn py_quote(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::from(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn text_or_empty(map: Option<&Map<String, Value>>, key: &str) -> String {
    map.and_then(|m| m.get(key)).map(py_str).unwrap_or_default()
}

fn truthy_json(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
    }
}

pub fn extract_field(field: &str, tool: &str, input: &Value) -> Option<String> {
    let tool_input = input.get("tool_input").and_then(Value::as_object);
    if let Some(v) = tool_input.and_then(|m| m.get(field)) {
        return Some(py_str(v));
    }
    match field {
        "reason" => return Some(input.get("reason").map(py_str).unwrap_or_default()),
        "user_prompt" => return Some(input.get("user_prompt").map(py_str).unwrap_or_default()),
        "transcript" => {
            if let Some(path) = input.get("transcript_path").and_then(Value::as_str).filter(|p| !p.is_empty()) {
                return Some(std::fs::read_to_string(path).unwrap_or_default());
            }
        }
        _ => {}
    }
    match tool {
        "Bash" if field == "command" => Some(text_or_empty(tool_input, "command")),
        "Write" | "Edit" => match field {
            "content" => {
                let content = tool_input.and_then(|m| m.get("content"));
                if truthy_json(content) {
                    content.map(py_str)
                } else {
                    Some(text_or_empty(tool_input, "new_string"))
                }
            }
            "new_text" | "new_string" => Some(text_or_empty(tool_input, "new_string")),
            "old_text" | "old_string" => Some(text_or_empty(tool_input, "old_string")),
            "file_path" => Some(text_or_empty(tool_input, "file_path")),
            _ => None,
        },
        "MultiEdit" => match field {
            "file_path" => Some(text_or_empty(tool_input, "file_path")),
            "new_text" | "content" => {
                let edits = tool_input.and_then(|m| m.get("edits")).and_then(Value::as_array).cloned().unwrap_or_default();
                Some(edits.iter().map(|e| text_or_empty(e.as_object(), "new_string")).collect::<Vec<_>>().join(" "))
            }
            _ => None,
        },
        _ => None,
    }
}

pub fn event_for_tool(tool: &str) -> Option<&'static str> {
    match tool {
        "Bash" => Some(EVENT_BASH),
        "Edit" | "Write" | "MultiEdit" => Some(EVENT_FILE),
        _ => None,
    }
}

#[derive(Debug, Default)]
pub struct Engine {
    pub rules: Vec<Rule>,
    pub problems: Vec<String>,
    pub rule_files: Vec<PathBuf>,
}

fn rule_files_in(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("no rules folder at {}: {e}", dir.display()))?;
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.is_file()
                && p.extension().is_some_and(|x| x == RULE_EXTENSION)
                && !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'))
        })
        .collect();
    files.sort();
    Ok(files)
}

fn file_label(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string())
}

impl Engine {
    pub fn load(dirs: &[PathBuf]) -> Engine {
        let mut engine = Engine::default();
        for dir in dirs {
            match rule_files_in(dir) {
                Ok(files) => {
                    for file in files {
                        match std::fs::read_to_string(&file).map_err(|e| e.to_string()).and_then(|text| Rule::parse(&file, &text)) {
                            Ok(rule) => engine.rules.push(rule),
                            Err(why) => engine.problems.push(format!("{}: {why}", file_label(&file))),
                        }
                        engine.rule_files.push(file);
                    }
                }
                Err(why) => engine.problems.push(why),
            }
        }
        engine
    }

    pub fn single(rule: Rule) -> Engine {
        Engine { rule_files: vec![rule.file.clone()], rules: vec![rule], problems: Vec::new() }
    }

    pub fn evaluate(&self, input: &Value) -> Value {
        let mut problems = self.problems.clone();
        let tool = input.get("tool_name").and_then(Value::as_str).unwrap_or_default();
        let hook_event = input.get("hook_event_name").and_then(Value::as_str).unwrap_or_default().to_string();
        let cwd = input
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .map(str::to_string)
            .or_else(|| std::env::current_dir().ok().map(|d| d.display().to_string()))
            .unwrap_or_default();
        let tool_event = event_for_tool(tool);

        let mut blocking = Vec::new();
        let mut warnings = Vec::new();
        let mut commands = Vec::new();
        for rule in &self.rules {
            if rule.action == ACTION_COMMAND {
                match rule.runs_command_for(tool, &cwd) {
                    Ok(true) => commands.push(rule),
                    Ok(false) => {}
                    Err(why) => problems.push(why),
                }
                continue;
            }
            if !rule.enabled || !rule.applies_to_event(tool_event) {
                continue;
            }
            let matched = rule.in_scope(&cwd).and_then(|ok| if ok { rule.matches(tool, input) } else { Ok(false) });
            match matched {
                Ok(true) if rule.action == ACTION_BLOCK => blocking.push(rule),
                Ok(true) => warnings.push(rule),
                Ok(false) => {}
                Err(why) => problems.push(why),
            }
        }

        let mut result = Map::new();
        let joined = |rules: &[&Rule]| rules.iter().map(|r| format!("**[{}]**\n{}", r.name, r.message)).collect::<Vec<_>>().join("\n\n");
        if !blocking.is_empty() {
            let message = joined(&blocking);
            match hook_event.as_str() {
                "PreToolUse" | "PostToolUse" => {
                    result.insert("hookSpecificOutput".into(), json!({ "hookEventName": hook_event, "permissionDecision": "deny" }));
                }
                "Stop" => {
                    result.insert("decision".into(), json!("block"));
                    result.insert("reason".into(), json!(message));
                }
                _ => {}
            }
            result.insert("systemMessage".into(), json!(message));
        } else if !warnings.is_empty() {
            result.insert("systemMessage".into(), json!(joined(&warnings)));
        }

        let mut blocked = is_deny(&result);
        for rule in commands {
            let Some(command) = rule.command.as_deref() else { continue };
            let own = match run_command(command, input) {
                Ok(own) => own,
                Err(why) => {
                    problems.push(format!("{}: {why}", rule.stem));
                    continue;
                }
            };
            let own = own.as_ref().and_then(|v| v.get("hookSpecificOutput")).cloned().unwrap_or(Value::Null);
            if own.get("permissionDecision").and_then(Value::as_str) == Some("deny") && !blocked {
                let event = own.get("hookEventName").and_then(Value::as_str).unwrap_or("PreToolUse");
                let reason = own.get("permissionDecisionReason").map(py_str).unwrap_or_default();
                result = Map::new();
                result.insert("hookSpecificOutput".into(), json!({ "hookEventName": event, "permissionDecision": "deny" }));
                result.insert("systemMessage".into(), json!(reason));
                blocked = true;
            }
        }

        let message = result.get("systemMessage").and_then(Value::as_str).map(str::to_string);
        if blocked {
            if let Some(Value::Object(out)) = result.get_mut("hookSpecificOutput") {
                out.insert("permissionDecisionReason".into(), json!(message.unwrap_or_default()));
            }
        } else if let Some(message) = message.filter(|m| !m.is_empty() && hook_event == "PreToolUse") {
            result.insert("hookSpecificOutput".into(), json!({ "hookEventName": "PreToolUse", "additionalContext": message }));
        }
        if !problems.is_empty() {
            let line = problems_line(&problems);
            let combined = match result.get("systemMessage").and_then(Value::as_str) {
                Some(existing) if !existing.is_empty() => format!("{existing}\n\n{line}"),
                _ => line,
            };
            result.insert("systemMessage".into(), json!(combined));
        }
        Value::Object(result)
    }
}

fn is_deny(result: &Map<String, Value>) -> bool {
    result.get("hookSpecificOutput").and_then(|o| o.get("permissionDecision")).and_then(Value::as_str) == Some("deny")
}

pub fn problems_line(problems: &[String]) -> String {
    format!("{PREFIX}: {} rule problem(s), not checked: {}", problems.len(), problems.join("; ").replace('\n', " "))
}

fn fail_open(why: &str) -> Value {
    json!({ "systemMessage": format!("{PREFIX}: {why}; rules not checked") })
}

fn shell(command: &str) -> Command {
    if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", command]);
        c
    } else {
        let mut c = Command::new("bash");
        c.args(["-c", command]);
        c
    }
}

fn run_command(command: &str, input: &Value) -> Result<Option<Value>, String> {
    let mut child = shell(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run its command: {e}"))?;
    let payload = input.to_string();
    let mut stdin = child.stdin.take();
    let writer = std::thread::spawn(move || {
        if let Some(pipe) = stdin.as_mut() {
            let _ = pipe.write_all(payload.as_bytes());
        }
    });
    let mut stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        if let Some(pipe) = stdout.as_mut() {
            let _ = pipe.read_to_string(&mut out);
        }
        out
    });
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() >= COMMAND_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = writer.join();
                let _ = reader.join();
                return Err(format!("its command ran past {} s", COMMAND_TIMEOUT.as_secs()));
            }
            Ok(None) => std::thread::sleep(COMMAND_POLL),
            Err(e) => return Err(format!("cannot wait for its command: {e}")),
        }
    }
    let _ = writer.join();
    let out = reader.join().unwrap_or_default();
    if out.trim().is_empty() {
        return Ok(None);
    }
    Ok(serde_json::from_str(out.trim()).ok())
}

pub fn session_start(file: &Path) -> Value {
    match std::fs::read_to_string(file) {
        Ok(text) if !text.trim().is_empty() => {
            json!({ "hookSpecificOutput": { "hookEventName": "SessionStart", "additionalContext": text.trim() } })
        }
        Ok(_) => json!({ "systemMessage": format!("{PREFIX}: the policy text {} is empty", file.display()) }),
        Err(e) => json!({ "systemMessage": format!("{PREFIX}: cannot read the policy text {}: {e}", file.display()) }),
    }
}

pub fn hook_output(args: &HookArgs, stdin: &str) -> Value {
    let input: Value = if stdin.trim().is_empty() {
        json!({})
    } else {
        match serde_json::from_str(stdin) {
            Ok(v) => v,
            Err(e) => return fail_open(&format!("the hook input is not JSON ({e})")),
        }
    };
    let event = input.get("hook_event_name").and_then(Value::as_str).unwrap_or_default();
    if let Some(file) = &args.session_start {
        if args.rules_dir.is_empty() || event == "SessionStart" {
            return session_start(file);
        }
    }
    if args.rules_dir.is_empty() {
        return json!({});
    }
    let engine = Engine::load(&args.rules_dir);
    if engine.rules.is_empty() && !engine.problems.is_empty() && engine.rule_files.is_empty() {
        return fail_open(&engine.problems.join("; "));
    }
    engine.evaluate(&input)
}

fn read_stdin() -> String {
    let mut text = String::new();
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        let _ = stdin.lock().read_to_string(&mut text);
    }
    text
}

pub fn run(args: &HookArgs, json_out: bool) -> i32 {
    if args.check || !args.cases.is_empty() {
        return check(args, json_out);
    }
    if args.rules_dir.is_empty() && args.session_start.is_none() {
        eprintln!("{PREFIX}: give --rules-dir DIR (a PreToolUse hook), --session-start FILE (a SessionStart hook), or --check");
        return 2;
    }
    let stdin = read_stdin();
    let output = std::panic::catch_unwind(|| hook_output(args, &stdin))
        .unwrap_or_else(|_| fail_open("the engine panicked"));
    println!("{output}");
    0
}

#[derive(Debug, Clone, PartialEq)]
pub struct CaseFailure {
    pub rule: String,
    pub expect: String,
    pub got: String,
    pub case: Value,
}

pub fn case_payload(case: &Value) -> Value {
    let tool = case.get("tool_name").and_then(Value::as_str).unwrap_or("Bash");
    let tool_input = match case.get("tool_input") {
        Some(v) => v.clone(),
        None => json!({ "command": case.get("command").and_then(Value::as_str).unwrap_or_default() }),
    };
    let cwd = case.get("cwd").and_then(Value::as_str).unwrap_or(DEFAULT_CASE_CWD);
    json!({ "hook_event_name": "PreToolUse", "tool_name": tool, "tool_input": tool_input, "cwd": cwd })
}

pub fn classify(output: &Value) -> &'static str {
    let out = output.get("hookSpecificOutput");
    if out.and_then(|o| o.get("permissionDecision")).and_then(Value::as_str) == Some("deny") {
        "block"
    } else if out.and_then(|o| o.get("additionalContext")).is_some() {
        "warn"
    } else {
        "allow"
    }
}

fn rule_stem_of_cases(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_string_lossy().into_owned();
    CASES_SUFFIXES.iter().find_map(|s| name.strip_suffix(s).map(str::to_string))
}

pub fn run_cases(rule: &Rule, cases: &[Value]) -> Vec<CaseFailure> {
    let engine = Engine::single(rule.clone());
    cases
        .iter()
        .filter_map(|case| {
            let expect = case.get("expect").and_then(Value::as_str).unwrap_or_default().to_string();
            let got = classify(&engine.evaluate(&case_payload(case))).to_string();
            (got != expect).then(|| CaseFailure { rule: rule.stem.clone(), expect, got, case: case.clone() })
        })
        .collect()
}

#[derive(Debug, Default)]
pub struct CheckReport {
    pub rules: Vec<(String, String, String, usize)>,
    pub failures: Vec<CaseFailure>,
    pub problems: Vec<String>,
}

pub fn check_report(args: &HookArgs) -> CheckReport {
    let engine = Engine::load(&args.rules_dir);
    let mut report = CheckReport { problems: engine.problems.clone(), ..CheckReport::default() };
    let mut invalid: Vec<String> = Vec::new();
    for rule in &engine.rules {
        if let Err(why) = rule.validate() {
            report.problems.push(format!("{}: {why}", file_label(&rule.file)));
            invalid.push(rule.stem.clone());
        }
    }
    let mut case_files: Vec<PathBuf> = Vec::new();
    for dir in &args.rules_dir {
        if let Ok(entries) = std::fs::read_dir(dir) {
            let mut found: Vec<PathBuf> =
                entries.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| rule_stem_of_cases(p).is_some()).collect();
            found.sort();
            case_files.extend(found);
        }
    }
    for file in &args.cases {
        let key = file.canonicalize().ok();
        if key.is_none() || !case_files.iter().any(|p| p.canonicalize().ok() == key) {
            case_files.push(file.clone());
        }
    }

    let mut counts: Vec<(String, usize)> = Vec::new();
    for file in &case_files {
        let Some(stem) = rule_stem_of_cases(file) else {
            report.problems.push(format!("{}: a cases file is named <rule>.cases.json or <rule>-cases.json", file_label(file)));
            continue;
        };
        let Some(rule) = engine.rules.iter().find(|r| r.stem == stem || r.name == stem) else {
            report.problems.push(format!("{}: no rule named {stem}", file_label(file)));
            continue;
        };
        let cases: Vec<Value> = match std::fs::read_to_string(file).map_err(|e| e.to_string()).and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string())) {
            Ok(Value::Array(cases)) => cases,
            Ok(_) => {
                report.problems.push(format!("{}: not a JSON array of cases", file_label(file)));
                continue;
            }
            Err(e) => {
                report.problems.push(format!("{}: {e}", file_label(file)));
                continue;
            }
        };
        for case in &cases {
            let expect = case.get("expect").and_then(Value::as_str).unwrap_or_default();
            if !["block", "warn", "allow"].contains(&expect) {
                report.problems.push(format!("{}: a case's expect is block, warn or allow, not {expect:?}", file_label(file)));
            }
        }
        report.failures.extend(run_cases(rule, &cases));
        match counts.iter_mut().find(|(s, _)| *s == rule.stem) {
            Some(slot) => slot.1 += cases.len(),
            None => counts.push((rule.stem.clone(), cases.len())),
        }
    }
    for rule in engine.rules.iter().filter(|r| !invalid.contains(&r.stem)) {
        let n = counts.iter().find(|(s, _)| *s == rule.stem).map(|(_, n)| *n).unwrap_or(0);
        if args.require_cases && n == 0 {
            report.problems.push(format!("{}: no cases file", file_label(&rule.file)));
        }
        report.rules.push((rule.stem.clone(), rule.action.clone(), rule.event.clone(), n));
    }
    if let Some(file) = &args.session_start {
        if let Some(why) = session_start(file).get("systemMessage").and_then(Value::as_str) {
            report.problems.push(why.to_string());
        }
    }
    report
}

fn check(args: &HookArgs, json_out: bool) -> i32 {
    let report = check_report(args);
    let ok = report.failures.is_empty() && report.problems.is_empty();
    if json_out {
        let rules: Vec<Value> = report
            .rules
            .iter()
            .map(|(stem, action, event, n)| json!({ "rule": stem, "action": action, "event": event, "cases": n }))
            .collect();
        let failures: Vec<Value> = report
            .failures
            .iter()
            .map(|f| json!({ "rule": f.rule, "expect": f.expect, "got": f.got, "case": f.case }))
            .collect();
        println!(
            "{}",
            crate::json_out::pretty(json!({ "success": ok, "rules": rules, "failures": failures, "problems": report.problems }))
        );
    } else {
        for (stem, action, _, n) in &report.rules {
            let status = if report.failures.iter().any(|f| f.rule == *stem) { "FAIL" } else { "ok  " };
            let line = format!("{status} {stem} ({action}): {n} case(s)");
            println!("{line}");
        }
        for f in &report.failures {
            let case = f.case.get("command").map(py_str).unwrap_or_else(|| f.case.to_string());
            let line = format!("FAIL {}: expect={} got={} {case:?}", f.rule, f.expect, f.got);
            println!("{line}");
        }
        for p in &report.problems {
            let line = format!("problem: {p}");
            println!("{line}");
        }
        let total: usize = report.rules.iter().map(|r| r.3).sum();
        let summary = format!(
            "{} rule(s), {total} case(s), {} failure(s), {} problem(s)",
            report.rules.len(),
            report.failures.len(),
            report.problems.len()
        );
        println!("{summary}");
    }
    if ok {
        0
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(text: &str) -> Rule {
        Rule::parse(Path::new("fixture-rule.md"), text).unwrap()
    }

    fn bash(command: &str) -> Value {
        json!({ "hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": { "command": command }, "cwd": "/w" })
    }

    #[test]
    fn frontmatter_reads_scalars_flags_and_strips_quotes_like_hookify() {
        let (front, message) = extract_frontmatter("---\nname: \"quoted\"\nenabled: TRUE\naction: 'warn'\n# a comment line\n\npattern: a:b\n---\n\nbody text\n");
        assert_eq!(front.get("name"), Some(&FrontValue::Text("quoted".into())));
        assert_eq!(front.get("enabled"), Some(&FrontValue::Flag(true)));
        assert_eq!(front.get("action"), Some(&FrontValue::Text("warn".into())));
        assert_eq!(front.get("pattern"), Some(&FrontValue::Text("a:b".into())));
        assert_eq!(message, "body text");
    }

    #[test]
    fn frontmatter_reads_multi_line_and_inline_condition_maps() {
        let text = "---\nconditions:\n  - field: file_path\n    operator: contains\n    pattern: x\n  - field: command, operator: equals, pattern: y\n  - plain item\nevent: file\n---\nm";
        let (front, _) = extract_frontmatter(text);
        let Some(FrontValue::List(items)) = front.get("conditions") else { panic!("{front:?}") };
        assert_eq!(items.len(), 3);
        assert_eq!(
            items[0],
            ListItem::Map(vec![("field".into(), "file_path".into()), ("operator".into(), "contains".into()), ("pattern".into(), "x".into())])
        );
        assert_eq!(
            items[1],
            ListItem::Map(vec![("field".into(), "command".into()), ("operator".into(), "equals".into()), ("pattern".into(), "y".into())])
        );
        assert_eq!(items[2], ListItem::Text("plain item".into()));
        assert_eq!(front.get("event"), Some(&FrontValue::Text("file".into())));
    }

    #[test]
    fn frontmatter_ends_at_the_second_fence_wherever_it_is() {
        let (front, message) = extract_frontmatter("---\npattern: a---b\n---\nm");
        assert_eq!(front.get("pattern"), Some(&FrontValue::Text("a".into())));
        assert!(message.starts_with("b"), "{message}");
        assert!(extract_frontmatter("no fence").0.is_empty());
        assert!(extract_frontmatter("---\nname: x\n").0.is_empty());
    }

    #[test]
    fn a_legacy_pattern_becomes_a_condition_on_the_events_field() {
        assert_eq!(rule("---\nevent: bash\npattern: x\n---\nm").conditions[0].field, "command");
        assert_eq!(rule("---\nevent: file\npattern: x\n---\nm").conditions[0].field, "new_text");
        assert_eq!(rule("---\npattern: x\n---\nm").conditions[0].field, "content");
        assert_eq!(rule("---\nevent: bash\npattern: x\nconditions:\n  - field: f\n    pattern: y\n---\nm").conditions[0].field, "f");
    }

    #[test]
    fn a_condition_that_is_not_a_map_makes_the_rule_malformed() {
        assert!(Rule::parse(Path::new("r.md"), "---\nconditions:\n  - just text\n---\nm").is_err());
    }

    #[test]
    fn a_rule_without_a_condition_never_matches() {
        let engine = Engine::single(rule("---\nname: empty\nevent: bash\naction: block\n---\nm"));
        assert_eq!(engine.evaluate(&bash("anything")), json!({}));
    }

    #[test]
    fn block_output_carries_the_reason_the_agent_reads() {
        let engine = Engine::single(rule("---\nname: no-x\nevent: bash\naction: block\npattern: \\bx\\b\n---\nUse y."));
        let out = engine.evaluate(&bash("run x now"));
        let message = "**[no-x]**\nUse y.";
        assert_eq!(
            out,
            json!({ "hookSpecificOutput": { "hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": message }, "systemMessage": message })
        );
    }

    #[test]
    fn a_warning_reaches_the_agent_as_additional_context() {
        let engine = Engine::single(rule("---\nname: careful\nevent: bash\npattern: rm\n---\nCareful."));
        let out = engine.evaluate(&bash("rm a"));
        assert_eq!(out["hookSpecificOutput"]["additionalContext"], "**[careful]**\nCareful.");
        assert_eq!(out["systemMessage"], "**[careful]**\nCareful.");
        assert!(out["hookSpecificOutput"].get("permissionDecision").is_none());
    }

    #[test]
    fn a_block_drops_the_warnings_and_joins_every_block() {
        let mut engine = Engine::load(&[]);
        engine.rules.push(rule("---\nname: w\nevent: bash\npattern: a\n---\nwarn"));
        engine.rules.push(rule("---\nname: b1\nevent: bash\naction: block\npattern: a\n---\none"));
        engine.rules.push(rule("---\nname: b2\nevent: bash\naction: block\npattern: a\n---\ntwo"));
        let out = engine.evaluate(&bash("a"));
        assert_eq!(out["systemMessage"], "**[b1]**\none\n\n**[b2]**\ntwo");
    }

    #[test]
    fn patterns_match_case_insensitively_and_scopes_case_sensitively() {
        let r = rule("---\nevent: bash\naction: block\ncwd: /Repo$\npattern: west flash\n---\nm");
        let engine = Engine::single(r);
        let at = |cwd: &str| json!({ "hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": { "command": "WEST FLASH" }, "cwd": cwd });
        assert_eq!(classify(&engine.evaluate(&at("/x/Repo"))), "block");
        assert_eq!(classify(&engine.evaluate(&at("/x/repo"))), "allow");
    }

    #[test]
    fn events_are_strict_a_read_never_fires_a_file_rule() {
        let engine = Engine::single(rule("---\nevent: file\naction: block\nconditions:\n  - field: file_path\n    pattern: secret\n---\nm"));
        let call = |tool: &str| json!({ "hook_event_name": "PreToolUse", "tool_name": tool, "tool_input": { "file_path": "/a/secret" }, "cwd": "/w" });
        assert_eq!(classify(&engine.evaluate(&call("Write"))), "block");
        assert_eq!(classify(&engine.evaluate(&call("Read"))), "allow");
        assert_eq!(classify(&engine.evaluate(&call("Grep"))), "allow");
        assert_eq!(classify(&engine.evaluate(&call("Bash"))), "allow");
    }

    #[test]
    fn tool_matcher_is_an_exact_name_list_or_a_star() {
        let r = rule("---\naction: block\ntool_matcher: Edit|Write\nconditions:\n  - field: file_path\n    pattern: .\n---\nm");
        assert!(r.tool_matches("Edit") && r.tool_matches("Write") && !r.tool_matches("MultiEdit") && !r.tool_matches("Edi"));
        assert!(rule("---\ntool_matcher: *\npattern: x\n---\nm").tool_matches("Anything"));
    }

    #[test]
    fn fields_resolve_as_hookify_resolves_them() {
        let edit = json!({ "tool_name": "Edit", "tool_input": { "file_path": "f", "old_string": "o", "new_string": "n", "replace_all": true } });
        assert_eq!(extract_field("content", "Edit", &edit).as_deref(), Some("n"));
        assert_eq!(extract_field("new_text", "Edit", &edit).as_deref(), Some("n"));
        assert_eq!(extract_field("old_text", "Edit", &edit).as_deref(), Some("o"));
        assert_eq!(extract_field("replace_all", "Edit", &edit).as_deref(), Some("True"));
        assert_eq!(extract_field("command", "Edit", &edit), None);
        let multi = json!({ "tool_name": "MultiEdit", "tool_input": { "file_path": "f", "edits": [{ "new_string": "a" }, { "new_string": "b" }] } });
        assert_eq!(extract_field("new_text", "MultiEdit", &multi).as_deref(), Some("a b"));
        let empty_bash = json!({ "tool_name": "Bash", "tool_input": {} });
        assert_eq!(extract_field("command", "Bash", &empty_bash).as_deref(), Some(""));
        assert_eq!(extract_field("reason", "", &json!({})).as_deref(), Some(""));
        assert_eq!(extract_field("team", "mcp__t__x", &json!({ "tool_input": { "team": ["A", 1, null] } })).as_deref(), Some("['A', 1, None]"));
    }

    #[test]
    fn a_disabled_rule_is_skipped() {
        let engine = Engine::single(rule("---\nenabled: false\nevent: bash\naction: block\npattern: x\n---\nm"));
        assert_eq!(engine.evaluate(&bash("x")), json!({}));
    }

    #[test]
    fn a_pattern_that_does_not_compile_is_one_problem_line_and_blocks_nothing() {
        let engine = Engine::single(rule("---\nevent: bash\naction: block\npattern: ([bad\n---\nm"));
        let out = engine.evaluate(&bash("anything"));
        assert_eq!(classify(&out), "allow");
        let line = out["systemMessage"].as_str().unwrap();
        assert!(line.starts_with("embarch-api hook: 1 rule problem(s), not checked: fixture-rule: invalid regex"), "{line}");
        assert!(!line.contains('\n'), "{line}");
    }

    #[test]
    fn lookahead_and_backreferences_compile() {
        let engine = Engine::single(rule("---\nevent: bash\naction: block\npattern: ^(?!.*\\bSAFE=1\\b)(['\"])x\\1\n---\nm"));
        assert_eq!(classify(&engine.evaluate(&bash("'x'"))), "block");
        assert_eq!(classify(&engine.evaluate(&bash("'x\""))), "allow");
        assert_eq!(classify(&engine.evaluate(&bash("SAFE=1 'x'"))), "allow");
    }

    #[test]
    fn input_that_is_not_json_fails_open_with_one_line() {
        let args = HookArgs { rules_dir: vec![PathBuf::from("unused")], ..HookArgs::default() };
        let out = hook_output(&args, "{not json");
        assert_eq!(out.as_object().unwrap().len(), 1);
        assert!(out["systemMessage"].as_str().unwrap().ends_with("rules not checked"));
    }

    #[test]
    fn session_start_text_is_the_additional_context_and_routes_by_event() {
        let dir = std::env::temp_dir().join(format!("embarch-hook-unit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let policy = dir.join("policy.md");
        std::fs::write(&policy, "\nThe policy.\n").unwrap();
        let only = HookArgs { session_start: Some(policy.clone()), ..HookArgs::default() };
        assert_eq!(
            hook_output(&only, ""),
            json!({ "hookSpecificOutput": { "hookEventName": "SessionStart", "additionalContext": "The policy." } })
        );
        let rules = dir.join("rules");
        std::fs::create_dir_all(&rules).unwrap();
        let both = HookArgs { session_start: Some(policy), rules_dir: vec![rules], ..HookArgs::default() };
        assert_eq!(hook_output(&both, &bash("ls").to_string()), json!({}));
        assert_eq!(hook_output(&both, r#"{"hook_event_name":"SessionStart"}"#)["hookSpecificOutput"]["hookEventName"], "SessionStart");
        let missing = HookArgs { session_start: Some(dir.join("none.md")), ..HookArgs::default() };
        assert!(hook_output(&missing, "")["systemMessage"].as_str().unwrap().contains("cannot read the policy text"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cases_file_names_its_rule() {
        assert_eq!(rule_stem_of_cases(Path::new("a/block-x.cases.json")).as_deref(), Some("block-x"));
        assert_eq!(rule_stem_of_cases(Path::new("block-x-cases.json")).as_deref(), Some("block-x"));
        assert_eq!(rule_stem_of_cases(Path::new("block-x.json")), None);
    }

    #[test]
    fn a_case_defaults_to_a_bash_call_in_a_neutral_folder() {
        let payload = case_payload(&json!({ "expect": "block", "command": "west flash" }));
        assert_eq!(payload["tool_name"], "Bash");
        assert_eq!(payload["tool_input"]["command"], "west flash");
        assert_eq!(payload["cwd"], DEFAULT_CASE_CWD);
        assert_eq!(payload["hook_event_name"], "PreToolUse");
    }
}
