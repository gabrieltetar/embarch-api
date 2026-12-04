pub const NEXT_STEP: &str = "reset";

const NRFUTIL_PROGRAMMED_PREFIX: &str = "nrf54l";

pub fn next_step_for(chip: &str) -> Option<&'static str> {
    chip.to_ascii_lowercase()
        .starts_with(NRFUTIL_PROGRAMMED_PREFIX)
        .then_some(NEXT_STEP)
}

pub fn human_sentence(chip: &str, project: &str) -> String {
    match next_step_for(chip) {
        Some(step) => format!("; the target is left halted, run `{step} {project}` to start the image"),
        None => String::new(),
    }
}

pub fn stamp(value: &mut serde_json::Value, chip: &str) {
    if let (Some(step), Some(map)) = (next_step_for(chip), value.as_object_mut()) {
        map.insert("next_step".to_string(), serde_json::Value::String(step.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_nrf54l_chip_names_reset_in_both_forms() {
        assert_eq!(next_step_for("nRF54L15"), Some("reset"));
        assert_eq!(next_step_for("nRF54L10_M33"), Some("reset"));
        assert!(human_sentence("nRF54L15", "dut").contains("`reset dut`"));
        let mut v = serde_json::json!({"success": true});
        stamp(&mut v, "nRF54L15");
        assert_eq!(v["next_step"], "reset");
    }

    #[test]
    fn every_other_chip_is_left_unchanged() {
        for chip in ["nRF52840_xxAA", "STM32G0B1", "ESP32-C5", "nRF54H20", ""] {
            assert_eq!(next_step_for(chip), None);
            assert_eq!(human_sentence(chip, "dut"), "");
            let mut v = serde_json::json!({"success": true});
            stamp(&mut v, chip);
            assert_eq!(v, serde_json::json!({"success": true}));
        }
    }
}
