# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project

Peer-to-peer container orchestrator in Rust. Single binary — daemon + CLI. No manager/worker split; all nodes are equal.

- `orchester.md` — the design: goals, decisions, roadmap, security model, development conventions (§26). Felix owns it. Do not edit it.
- `docs/specs/README.md` — how agents work: what makes a task ready and the session routine. Read it before starting any task.
- `tasks/tasks.toml` — the tasks. Change only `status` (and `blocked_by`).
- `docs/specs/<phase>.md` — the steps and named tests for each task. Do not edit.
- `PROGRESS.md` — append one entry per session.
- `docs/questions.md` — where unclear or wrong specs go; then block the task, open the PR and end the session (one task per session).

## Commands

```bash
just check                           # fmt + clippy -D warnings + all tests; run before every commit
scripts/done-when <id> [--red [--e2e]]  # a task's done_when (+ keeps_passing); --red: its named tests exist and fail
cargo test -p <crate> <test path>    # one test, e.g. cargo test -p daemon join::tests
just e2e [filter]                    # end-to-end tests on Docker
just up [N] / just down              # local dev cluster
cargo run -- <args>                  # run the CLI
```

## Rules

- One task per session, one agent at a time. Tests named in `done_when` first; `scripts/done-when <id> --red` must show them failing before you implement.
- Decide small things yourself and log them as rulings; ask only in the cases `docs/specs/README.md` lists.
- Never skip, ignore, weaken or delete a test to get green.
- Never change a wire enum except by appending a variant at the end.
- Commit messages and PR titles name the task id, e.g. `R2: refuse join tokens valid for more than 7 days`. CI's `guard` job (`scripts/guard-pr`) enforces these rules on such PRs.
