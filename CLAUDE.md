# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project

Peer-to-peer container orchestrator in Rust. Single binary — daemon + CLI. No manager/worker split; all nodes are equal.

- `orchester.md` — the single source of truth. Felix owns it. Do not edit it.
  - Part I: the design (goals, decisions, security model, development conventions in §26).
  - Part II: how agents work: what makes a task ready and the session routine. Read it before starting any task.
  - Part III: build order and the design phases share. Part IV: the steps and named tests for each task (`tasks.toml` `spec` links there). Part V: design questions Q1–Q20 and Felix's answers.
- `tasks/tasks.toml` — the tasks. Change only `status` (and `blocked_by`).
- `PROGRESS.md` — append one entry per session.
- `docs/findings/<id>.md` — spike results.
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
- Decide small things yourself and log them as rulings; ask only in the cases `orchester.md` Part II lists.
- Never skip, ignore, weaken or delete a test to get green.
- Never change a wire enum except by appending a variant at the end.
- Commit messages and PR titles name the task id, e.g. `R2: refuse join tokens valid for more than 7 days`. CI's `guard` job (`scripts/guard-pr`) enforces these rules on such PRs.
