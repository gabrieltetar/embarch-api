---
name: warn-scoped
enabled: true
event: bash
action: warn
cwd: /firmware-repo(/|$)
pattern: \bgit\s+add\s+-A\b
---

**`git add -A` in the firmware repo.** A fixture for the engine: the `cwd` key scopes a rule to the folders its regex finds.
