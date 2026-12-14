---
name: block-dump-connectors-toml
enabled: true
event: bash
action: block
pattern: (?:\b(?:cat|less|more|head|tail|bat|grep|rg|sed|awk|jq|tomlq|yq|cp|scp|strings|xxd|od|base64|diff|vim?|nano)\b[^;&|]*connectors\.toml|\b(?:python3?|perl|node|ruby)\b[^\n]*connectors\.toml|<\s*\S*connectors\.toml|connectors\.toml\s*\|)
---

**Blocked: reading the desk's connectors.toml.**

It holds account secrets at two depths (`token`, and `refresh_token` in a nested table), and a one-level redaction once printed a refresh token into a transcript. To see which accounts exist, use the desk's `GET /connectors` or `embarch-desk status`, which return labels only. The Read tool is not covered by this rule.
