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

## 2026-12-20 — plan review fixes (supervised)
- Q1–Q20 are answered and the D tasks are `todo`; the "all blocked" notes above are out of date.
- Spike gates: D4.1 (after S1), D7.2 (after S3) and D2.5 (after S4) stay `blocked` until Felix checks the findings. Findings files start with a `Verdict:` line.
- `tasks.toml` has `keeps_passing` for regression tests (R1, R2, R5); `scripts/done-when --red` skips them, `--e2e` also runs named e2e tests, and named e2e tests must be real `#[test] #[ignore = "needs Docker…"]` functions.
- `scripts/guard-pr`: `task/…` and `fix/…` branches always count as agent PRs; checks the task was `todo` with its dependencies `done` on the base, that named tests did not exist on the base, and that only e2e tests are ignored as "needs Docker"; FIX PRs need a PROGRESS entry too.
- Spec fixes: per-object fold with `seq` gaps and retention computed from the operation set (D3.2, D3.7); `command` reaches the runtime (D7.3, D7.4, D8.9, D13.1); endorsed statements under their own registry prefixes (D4.8); control requests over iroh need the rights in roadmap.md's table (D0.1); `node sleep` needs a signed statement (D14.5); D8.4/D8.8, D12.2/D12.4, D14.3/D14.5, D9.5/D9.6, D6.9 made self-contained.
- Rust is pinned in `rust-toolchain.toml` (1.100.1, what CI used).

## 2026-12-21 — one source of truth (supervised, Felix's request)
- `docs/specs/*.md` and the Q1–Q20 record are folded into `orchester.md`: Part I design (§1–§26 unchanged), Part II how agents work (was `docs/specs/README.md`), Part III roadmap and shared design (was `roadmap.md`), Part IV task specs in build order (was `review-fixes.md` and `d*.md`), Part V design questions Q1–Q20. Spec text is unchanged except references to the old files.
- `tasks.toml` `spec` fields now link `orchester.md#<id>` (e.g. `#d31`); spike findings move to `docs/findings/<id>.md`; `docs/questions.md` keeps only new agent questions (from Q21).
- `scripts/guard-pr` protects everything under `docs/` except `docs/questions.md` and `docs/findings/`.
