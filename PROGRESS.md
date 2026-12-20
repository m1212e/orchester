# Progress log

Agents append one entry per session, newest at the bottom. Never edit or
delete earlier entries. Format:

```
## YYYY-MM-DD HH:MM UTC — <task id> — <done | blocked | in progress>
- What changed (files, behaviour).
- How it was verified (the done_when commands and their result).
- Anything the next session must know.
```

## 2026-12-20 — setup
- Task list, phase specs and this log created. First tasks: R1–R7, S1, S2 (see tasks/tasks.toml).

## 2026-12-20 — design pass D0–D14 (supervised)
- Wrote `docs/specs/roadmap.md` (order, shared design, module map) and one spec per phase: `d0-client.md`, `d2-gossip.md`, `d3-state.md`, `d4-delegation.md`, `d6-network.md`, `d7-runtime.md`, `d8-scheduler.md`, `d9-health.md`, `d10-secrets.md`, `d11-dns.md`, `d12-upgrades.md`, `d13-placeholders.md`, `d14-power.md`. D1 and D5 need no tasks.
- Added 61 tasks (D0.1–D14.5 and spike S3) to `tasks/tasks.toml`, all `blocked` on the design questions Q1–Q20 in `docs/questions.md`.
- Task ids may now carry a step (`D3.1`); `scripts/guard-pr` accepts them in PR titles.
- Next: Felix answers Q1–Q20; a supervised session then unblocks the tasks or rewrites the affected spec sections.
