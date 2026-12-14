---
name: block-root-shell
enabled: true
event: bash
action: block
pattern: ^(?!\s*ssh\s+(?:test-box)\s+'[^']*'\s*(?:<<\s*'(\w+)'\n(?:(?!\n\1(?:\n|$))[\s\S])*\n\1\s*)?$)[\s\S]*?(?:^|[;&|(){}`'"=\n])\s*(?:\w+=\S*\s+)*(?:(?:env|nohup|exec|time|nice|xargs|timeout\s+\S+)\s+)*sudo\b
---

**Blocked: sudo on this machine.** A fixture for the engine: a negative lookahead holding a backreference to a quoted heredoc delimiter. A whole `ssh test-box '<command>'`, or `ssh test-box 'bash -s' <<'EOF'` … `EOF`, may run `sudo` on that box; anything else may not.
