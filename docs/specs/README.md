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
5. **Provable.** `done_when` lists commands that pass only when the task is done: named tests (written first, failing first), `just check`, and `just e2e` when a node is involved. "Looks right" is never a criterion.
6. **Safe to fail.** It can be reverted on its own; wire enums only grow at the end.

A spike is a task whose output is knowledge, not code: its `done_when` is a findings file that answers the spec's questions, with the code that proved each answer.

## Session routine for an agent

1. Read `CLAUDE.md`, the last entries of `PROGRESS.md`, `git log --oneline -20` and `tasks/tasks.toml`.
2. Run `just check`. If it fails on `main`, fixing that is the task; log it.
3. Pick the first task with `status = "todo"` whose `depends_on` are all `done`. Set it to `in_progress` and commit that.
4. Read its spec section and the `orchester.md` sections it cites.
5. Write the tests named in `done_when` first and watch them fail for the right reason.
6. Implement until every `done_when` command passes. Do not change other tests to make them pass; never skip, ignore or delete a test.
7. Set `status = "done"`, append to `PROGRESS.md`, commit with a message naming the task id, push the branch `task/<id>` and open a pull request into `main` on GitHub with auto-merge enabled. CI (`.github/workflows/ci.yml`) runs `just check` and `just e2e`; the PR merges itself when both are green. If CI fails, fix it on the same branch; never merge by hand or disable a check.
8. If the spec is unclear or wrong: add a question to `docs/questions.md`, set the task to `blocked`, revert unfinished code, log it, and pick another task.

Work on a branch `task/<id>` forked from the latest `main`. One task per session. Do not start a second task in the same session, and do not edit `orchester.md` or any spec.
