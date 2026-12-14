---
name: warn-serial-console-by-hand
enabled: true
event: bash
action: warn
pattern: (?:^|[;&|(]\s*)(?:\w+=\S*\s+)*(?:[^\s"';&|]*/)?(?:minicom|picocom|putty|plink|screen\s+/dev/tty\w+|cu\s+-l|python3?\s+-m\s+serial\.tools\.miniterm|pyserial-miniterm)\b
---

**A board console opened by hand.** The board console goes through EmbArch's `signal_exchange` and `serial_log` tools under the bench lease, so Core keeps the port and the log is recorded. Use those unless the engineer asked for this port.
