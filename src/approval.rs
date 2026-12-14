use serde_json::json;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    Allow,
    Ask,
}

impl Approval {
    pub fn as_str(self) -> &'static str {
        match self {
            Approval::Allow => "allow",
            Approval::Ask => "ask",
        }
    }
}

pub const SERVER: &str = "embarch-api";

use Approval::{Allow, Ask};

pub const TOOLS: &[(&str, Approval)] = &[
    ("alerts", Allow),
    ("answer_prompt", Ask),
    ("bench_exchange", Allow),
    ("bootload", Ask),
    ("build", Allow),
    ("build_and_bootload", Ask),
    ("build_and_flash", Ask),
    ("build_and_flash_dev_bench", Ask),
    ("build_dev_bench", Allow),
    ("build_each", Allow),
    ("bundle", Allow),
    ("call_log", Allow),
    ("cancel_study", Allow),
    ("capture_read", Allow),
    ("capture_start", Allow),
    ("capture_stop", Allow),
    ("clear_bootload_ports", Ask),
    ("core_state", Allow),
    ("declare_bootload_ports", Ask),
    ("declare_instrument", Ask),
    ("declare_signal", Ask),
    ("dev_bench_hello", Allow),
    ("dev_bench_link", Ask),
    ("discard_study", Ask),
    ("enroll_probe", Ask),
    ("export_audio", Allow),
    ("flash", Ask),
    ("flash_dev_bench", Ask),
    ("lease_release", Allow),
    ("lease_renew", Allow),
    ("lease_show", Allow),
    ("lease_take", Allow),
    ("list_instruments", Allow),
    ("list_projects", Allow),
    ("list_serial_ports", Allow),
    ("list_signals", Allow),
    ("list_study_streams", Allow),
    ("list_targets", Allow),
    ("mem_read", Allow),
    ("publish", Ask),
    ("remove_instrument", Ask),
    ("remove_signal", Ask),
    ("reset", Allow),
    ("reset_dev_bench", Allow),
    ("resume_test", Allow),
    ("run_host_study", Ask),
    ("run_study", Ask),
    ("run_test", Allow),
    ("serial_log", Allow),
    ("set_role_board", Ask),
    ("show_bootload_ports", Allow),
    ("signal_exchange", Allow),
    ("status", Allow),
    ("study_measurements", Allow),
    ("study_status", Allow),
    ("study_stream_data", Allow),
    ("study_stream_load", Allow),
    ("study_watch", Allow),
    ("test_add", Ask),
    ("test_pending", Allow),
    ("test_plan", Allow),
    ("test_propose", Allow),
    ("test_show", Allow),
    ("test_status", Allow),
    ("unenroll_probe", Ask),
    ("validate", Allow),
];

pub fn rule(tool: &str) -> String {
    format!("mcp__{SERVER}__{tool}")
}

pub fn names(class: Approval) -> Vec<&'static str> {
    TOOLS.iter().filter(|(_, c)| *c == class).map(|(n, _)| *n).collect()
}

pub fn run(json_out: bool) -> i32 {
    if json_out {
        let tools: Vec<_> = TOOLS
            .iter()
            .map(|(name, class)| json!({ "name": name, "approval": class.as_str(), "rule": rule(name) }))
            .collect();
        println!("{}", crate::json_out::pretty(json!({ "success": true, "server": SERVER, "tools": tools })));
    } else {
        for class in [Allow, Ask] {
            let line = format!("{}: {}", class.as_str(), names(class).join(", "));
            println!("{line}");
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_is_sorted_and_names_each_tool_once() {
        let names: Vec<&str> = TOOLS.iter().map(|(n, _)| *n).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(names, sorted);
    }

    #[test]
    fn a_rule_is_the_tool_under_the_servers_registered_name() {
        assert_eq!(rule("flash"), "mcp__embarch-api__flash");
    }
}
