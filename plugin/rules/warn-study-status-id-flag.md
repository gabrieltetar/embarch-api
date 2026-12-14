---
name: warn-study-status-id-flag
enabled: true
event: bash
action: warn
pattern: \bstudy-status\b[^;&|]*--study-id\b
---

**`study-status --study-id`.** `study-status` takes the id positionally: `embarch-api study-status <id> --follow`.
