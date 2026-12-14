---
name: block-secret-edit
enabled: true
event: file
action: block
tool_matcher: Edit|Write
conditions:
  - field: file_path
    operator: regex_match
    pattern: (^|/)secrets\.toml$
  - field: content
    operator: not_contains
    pattern: placeholder
---

**Blocked: writing the secrets file.** A fixture for the engine: a file rule with two conditions and a tool matcher. A Read of the same path is not a file event and passes.
