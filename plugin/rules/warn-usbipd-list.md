---
name: warn-usbipd-list
enabled: true
event: bash
action: warn
pattern: \busbipd(?:\.exe)?\s+(?:wsl\s+)?list\b
---

**`usbipd list` as a probe check.** It shows only what is shared into WSL. The probes EmbArch uses belong to Core, which may run on the Windows side: list them with the `embarch-api` `status` tool (or `embarch-api status`).
