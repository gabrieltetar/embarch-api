---
name: block-bench-debug-tools
enabled: true
event: bash
action: block
pattern: (?:^|[;&|(]\s*|\$\(\s*)(?:\w+=(?:"[^"]*"|'[^']*'|\S*)\s+|(?:sudo|env|nohup|setsid|exec|time|command|stdbuf)\s+(?:-\S+\s+)*|timeout\s+(?:-\S+\s+)*\S+\s+|(?:cmd(?:\.exe)?\s+/c|powershell(?:\.exe)?(?:\s+-\w+)*)\s+["']?&?\s*["']?)*(?:"[^"]*[\\/]|'[^']*[\\/]|[^\s"';&|]*[\\/])?(?:pyocd|openocd|JLinkGDBServer\w*|JLinkRTT\w*|JLinkSWOViewer\w*|west\s+(?:debug|debugserver|attach|rtt))\b
---

**Blocked: a probe or debug tool run by hand.**

`pyocd`, `openocd`, the J-Link GDB, RTT and SWO servers and `west debug|debugserver|attach|rtt` all open the probe that EmbArch's Core owns, and contend with it. Bench work goes through EmbArch: use the `embarch-api` tools (`flash`, `reset`, `mem_read`, `signal_exchange`) under the bench lease, or ask the engineer.
