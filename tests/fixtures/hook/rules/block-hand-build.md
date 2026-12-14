---
name: block-hand-build
enabled: true
event: bash
action: block
pattern: ^(?![\s\S]*\bEMBARCH_HAND_BUILD=1\b)(?![\s\S]*(?:\s-b|--board)(?:\s+|=)\S*(?:native_sim|native_posix|qemu_|unit_testing))[\s\S]*?(?:^|[;&|(`]\s*|\$\(\s*|\n\s*)(?:\w+=(?:"[^"]*"|'[^']*'|\S*)\s+|(?:sudo|env|nohup|setsid|exec|time|command)\s+(?:-\S+\s+)*|timeout\s+(?:-\S+\s+)*\S+\s+)*(?:[^\s"';&|]*/)?west\s+(?:-\S+\s+(?:[^-\s]\S*\s+)?)*(?:build|flash)\b
---

**Denied once: a firmware build by hand.**

Build the product's firmware with the EmbArch build tool instead: the `embarch-api` MCP tool `build` (or `build_and_flash`, which flashes the same build under the bench lease). Its build folder is the one the hardware atlas loads, so the devicetree and configuration facts your next lookup reads come from this build of the working tree. A hand build leaves the atlas reading the last bench build, and every fact your edits touched stays marked stale.

Host-side runs are not affected: `west twister`, and `west build` for `native_sim`, `native_posix`, `qemu_*` or `unit_testing` boards, pass.

If a hand build is really needed (no bench, a build the tool cannot express), repeat the command with `EMBARCH_HAND_BUILD=1` in front of it; that is the one call this rule lets through, and the atlas will not load its folder.
