---
description: "Show EmbArch's permission split for this repo's .claude/settings.local.json and write it only on a yes"
category: "Repo setup"
disable-model-invocation: true
---

Propose EmbArch's permission split for the open repo, and write it only when I say yes.

**The rule** (suite/agent-guide.md §1.1): reading and building are safe and frequent, so they are allowed; anything that reaches a board, or rewrites what EmbArch remembers about one, asks every time.

**The `embarch-api` split comes from the binary.** Run `embarch-api --json tools`: each entry's `rule` (`mcp__embarch-api__<tool>`) and `approval` (`allow` or `ask`) is the split, one class per tool, kept in step with the tools by a test in `embarch-api`. A Live session's reads and resets run under the bench lease, which Core enforces, so they are allowed. `embarch setup` already writes this same split at user scope into each login it set up; this command is for a repo-local copy, in a login setup has not touched.

The atlas's server is registered as `embarch-atlas`, so each rule is `mcp__embarch-atlas__<tool>`.

- **allow**: its static lookups and, on a Live board, the lease-gated reads: `applies`, `code`, `config`, `core_state`, `decode`, `doc_section`, `doc_toc`, `dt_node`, `find_fact`, `find_text`, `footprint`, `live_stacks`, `mismatch_report`, `net_find`, `net_trace`, `part_card`, `parts`, `pin_trace`, `rc_timing`, `reg_read`, `register`, `schematic_text`, `shell`, `shell_commands`, `shell_run`, `stacks`, `states`, `transitions`
- **ask**: `reg_read_bank` (writes a page select) and `reg_read_clear` (reads a register whose read clears a flag or pops a FIFO)

`run_study` is the one to be deliberate about: with `reflash` it builds and flashes from the working tree as it stands, on both boards. `answer_prompt` relays your answer to a host study waiting on a person, and a lab supply or load is driven only by a host study's `Instrument` step, run with `run_host_study`: both ask, so the person stays the one deciding. `publish` writes a signed deliverable, so it asks.

Steps:
1. Check each server's live tool list (the `mcp__embarch-api__*` and `mcp__embarch-atlas__*` tools this session has). An atlas tool in neither of its lists goes to **ask**, named in the summary so the split can be updated; an `embarch-api` tool missing from `embarch-api tools` means the session's server is older or newer than the binary on PATH, so say so. A listed tool that no longer exists is left out; a server this session does not have gets no rules.
2. Read `.claude/settings.local.json` if it exists. Merge: add the missing rules to `permissions.allow` and `permissions.ask`; never remove a rule, and never move one already placed. If one of these tools already sits in `allow`, `ask` or `deny` differently from the proposal, keep it as it is and list it as a difference.
3. Show the resulting file as a diff (the whole file if it is new), and one count line: N added to allow, M to ask, K left as they were.
4. Write it only on my yes. Never write `.claude/settings.json` (shared with the team) and never touch a file outside this repo.
5. Check that `.claude/settings.local.json` is git-ignored. If it is not, say so; do not edit `.gitignore` without asking.
