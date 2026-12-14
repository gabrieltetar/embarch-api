---
name: block-manual-bench-tools
enabled: true
event: bash
action: block
pattern: (?:^|[;&(]\s*|\|\s+|\$\(\s*)(?:\w+=(?:"[^"]*"|'[^']*'|\S*)\s+|(?:sudo|env|nohup|setsid|exec|time|command|stdbuf)\s+(?:-\S+\s+)*|timeout\s+(?:-\S+\s+)*\S+\s+|(?:cmd(?:\.exe)?\s+/c|powershell(?:\.exe)?(?:\s+-\w+)*)\s+["']?&?\s*["']?)*(?:"[^"]*[\\/]|'[^']*[\\/]|[^\s"';&|]*[\\/])?(?:west\s+flash|nrfjprog|nrfutil|JLinkExe|JLink\.exe|probe-rs|STM32_Programmer_CLI(?:\.exe)?|usbipd(?:\.exe)?\s+(?:wsl\s+)?attach)\b
---

**Blocked: a bench tool run by hand.**

Bench work goes through EmbArch: build, flash, reset, bootload, the board console and a hex for someone else's probe use the `embarch-api` MCP tools (`build`, `flash`, `build_and_flash`, `reset`, `signal_exchange`, `package`) under the bench lease. A memory read goes through `mem_read`. Core owns the probe, and a vendor tool run beside it contends with Core for it.

Never `west flash`, `nrfjprog`, `nrfutil`, `JLinkExe`, `probe-rs`, STM32CubeProgrammer's `STM32_Programmer_CLI` or `usbipd attach` by hand, also not by full path or behind `PATH=...`. Host-side `west twister` and `west build` are fine.

If this session has no `embarch-api` tools, or the repo has no `embarch/embarch.toml`, stop and tell the engineer the missing step (`embarch setup`, `embarch init` in the repo, then a new session) instead.
