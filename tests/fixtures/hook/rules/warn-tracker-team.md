---
name: warn-tracker-team
enabled: true
event: all
action: warn
tool_matcher: mcp__tracker__save_issue
conditions:
  - field: team
    operator: regex_match
    pattern: ^\s*(?:ABC)\b
---

**An issue for team ABC through the tracker tool.** A fixture for the engine: an `all` rule on an MCP tool's own input field.
