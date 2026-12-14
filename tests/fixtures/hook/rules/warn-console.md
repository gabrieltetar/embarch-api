---
name: warn-console
enabled: true
event: bash
action: warn
pattern: (?:^|[;&|(]\s*)(?:minicom|picocom)\b
---

**A board console opened by hand.** A fixture for the engine: a legacy `pattern` on a bash rule, matched case-insensitively.
