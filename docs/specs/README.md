# Specs and tasks for agents

`orchester.md` says what orchester is and how it is designed. It belongs to
Felix. The files here turn it into work an agent can do alone.

| File | What it holds | Who changes it |
|---|---|---|
| `orchester.md` | Goals, design, decisions, roadmap | Felix (or a supervised session he approves) |
| `docs/specs/<phase>.md` | One phase broken into tasks: files, types, steps, named tests | Written in a supervised design pass, approved by Felix |
| `tasks/tasks.toml` | Every task with its spec, dependencies, size, `done_when` and `status` | Agents change only `status` and `blocked_by` |
| `PROGRESS.md` | One entry per agent session | Agents append |
| `docs/questions.md` | Questions an agent could not answer from the spec | Agents add questions, Felix answers |
| `docs/specs/findings/<id>.md` | Results of a spike | The agent doing the spike |

## What makes a task ready

A task may be `todo` only if all of this holds; otherwise it stays `blocked`.

1. **One outcome.** It changes one behaviour or adds one capability, described in one sentence.
2. **Small.** `S` is up to about two hours of focused work, `M` up to about half a day. Anything larger is split.
3. **Located.** The spec names the files and functions to change and the pattern file to copy from.
4. **Decided.** No step needs a design choice. If one does, it is a question for Felix, not for the agent.
5. **Provable.** `done_when` lists commands that pass only when the task is done: named tests (written first, failing first), `just check`, and `just e2e` when a node is involved. An e2e test is named as `grep -q 'fn <name>()' crates/e2e/tests/<file>.rs` next to `just e2e`, because `scripts/done-when` cannot run an ignored test by name. "Looks right" is never a criterion.
6. **Safe to fail.** It can be reverted on its own; wire enums only grow at the end.

A spike is a task whose output is knowledge, not code: its `done_when` is a findings file that answers the spec's questions, with the code that proved each answer.

## Session routine for an agent

Only one agent session runs at a time. Sessions run one after another, so a
task's `in_progress` status, `tasks.toml` and `PROGRESS.md` never conflict
between two open pull requests.

1. Read `CLAUDE.md`, the last entries of `PROGRESS.md`, `git log --oneline -20` and `tasks/tasks.toml`.
2. **Open agent PRs first.** If a pull request titled `<id>: …` or `FIX: …` is still open, this session finishes it instead of starting a task: check out its branch, read its CI failure, fix it on that branch (see "When CI fails"). Never open a second agent PR next to an open one.
3. **Red main.** Run `just check` on the latest `main`. If it fails, open a pull request titled `FIX: <what failed>` that fixes only that, with an entry in `PROGRESS.md`, and end the session.
4. Pick the first task with `status = "todo"` whose `depends_on` are all `done`. If there is none, the queue is empty: end the session and say so; do not invent or split tasks. Set it to `in_progress` and commit that on the branch `task/<id>`, forked from the latest `main`.
5. Read its spec section and the `orchester.md` sections it cites.
6. Write the tests named in `done_when` first. Run `scripts/done-when <id> --red`: every named test must exist and fail for the right reason. Keep that output for the PR.
7. Implement until `scripts/done-when <id>` passes. It runs every `done_when` command and fails if a named test did not run. Do not change other tests to make them pass; never skip, ignore or delete a test.
8. Review your own diff before opening the PR (with `/code-review` where it is available). Fix every correctness finding with a test that fails first; list minor findings in the PR instead.
9. Set `status = "done"`, append to `PROGRESS.md`, commit with a message naming the task id, push `task/<id>` and open a pull request into `main` titled `<id>: <title>`. The body holds the `--red` output, the rulings you made (see below) and anything the next session must know. Enable auto-merge. CI runs `check` (`just check`), `e2e` (`just e2e`) and `guard` (`scripts/guard-pr`, then `scripts/done-when <id>`); the PR merges itself when all three are green. Never merge by hand or disable a check.
10. If the spec is unclear or wrong in a way the rules below do not let you decide: add a question to `docs/questions.md`, set the task to `blocked` with `blocked_by = "docs/questions.md Q<n>"`, revert unfinished code, log it, and open the PR with only those changes. Then the session ends.

One task per session. Do not start a second task in the same session, and do not edit `orchester.md`, `CLAUDE.md`, `justfile`, `scripts/`, `.github/` or any spec except `docs/specs/findings/`. `scripts/guard-pr` fails the PR if you do.

## What you decide yourself, and what you ask

A spec cannot name everything. Decide these yourself, without asking:

- Names, signatures and placement of private helpers, test helpers and test fixtures.
- How a test builds its inputs, as long as it asserts what the spec says.
- Error and log wording, except text the spec quotes, which is exact.
- Small refactors inside the files the task touches that the change needs.
- Adding a dev-dependency, or a feature of a crate already in `Cargo.toml`.
- Which of two equivalent ways to write something, when the spec does not say.

Write each such choice as a ruling in the PR body and in `PROGRESS.md`:
`Ruling: <what you decided> — <why> — <what it costs if wrong>`.

Stop and ask (step 10) when the step would:

- change a wire format, a postcard or `redb` layout, or a wire enum other than appending at the end;
- change security behaviour beyond what the spec says: what is accepted, refused, trusted or signed;
- change the CLI surface (commands, flags, output that scripts read) beyond the spec;
- add a runtime dependency the spec or `orchester.md` §26 does not name;
- contradict `orchester.md`, the code, or another spec;
- need a test outside `done_when` to be changed, or the spec's tests cannot be written as described.

## When CI fails

- Read the failing job's log and fix the cause on the same branch.
- A failure in code the PR did not touch may be a flaky test: re-run the failed jobs once. If it passes, note the flaky test in `PROGRESS.md` and in the PR. If it fails again, treat it as real.
- After three pushes that do not make CI green, stop: convert the PR to a draft, add a question to `docs/questions.md` with what you tried, and end the session. The next session's step 2 finds the draft and does not start new work; Felix decides.

## Starting sessions

Felix (or a scheduled trigger) starts each session in this repository with a prompt such as:
"Work on orchester following docs/specs/README.md: one session routine, then stop."
D0–D14 are specified in `docs/specs/d*.md` (overview and shared design in `docs/specs/roadmap.md`, read it before any D task). Their tasks stay `blocked` until Felix answers the design questions in `docs/questions.md` that each names. When the queue is empty, the next phases (D15+) need a supervised design pass first.
