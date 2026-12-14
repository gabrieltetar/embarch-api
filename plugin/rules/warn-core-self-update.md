---
name: warn-core-self-update
enabled: true
event: bash
action: warn
pattern: embarch-core(?:\.exe)?[\"']?\s+update\b
---

**`embarch-core update`.** Run it from the installed binary's own path, passing the new build as the argument, never the new build against itself: `update` replaces the binary at its own path, so a self-update renames itself to `.bak`, fails, rolls back and leaves the service stopped.
