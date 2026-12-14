---
name: deny-by-command
enabled: true
event: all
action: command
tools: Grep|Bash
cwd: /firmware-repo
command: printf '%s' '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"denied by a command rule"}}' && exit 0
---

A fixture: a rule that is a program. Its command reads the tool call on stdin and denies every call it sees.
