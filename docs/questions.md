# Questions for Felix

When a spec in `orchester.md` is wrong, unclear or contradicts the code, an
agent does not change it. It adds a question here, sets the task to
"blocked" with `blocked_by = "docs/questions.md Q<n>"`, and ends the session.
Felix answers below the question and updates `orchester.md`; then the task
goes back to "todo".

Q1–Q20 (the D0–D14 design pass, all answered on 2026-12-20) are recorded in
`orchester.md` Part V. New questions start at Q21.

Format:

```
## Q<n> — <task id> — <one-line question>
- Context: what the spec says, what the code does, what is unclear.
- Options the agent sees, with the one it would pick and why.
- Answer: (Felix)
```

---

## Q21 — R1 — The e2e test `init_refuses_a_root_key_that_is_not_ed25519` asserts the old error text
- Context: R1 step 1 gives the new error text "Only Ed25519 keys (ssh-ed25519 or sk-ssh-ed25519) can be the root key, …". `crates/e2e/tests/cluster.rs` asserts the old substring "Only Ed25519 keys can be the root key", so `just e2e` fails with the spec's text unless that test changes, and Part II makes changing a test outside `done_when` a question.
- Options: (a) keep the spec's text and update the e2e assertion to the new substring (equally strict); (b) word the error so both substrings match, deviating from the spec's exact text. I'd pick (a): the spec's quoted text is exact, and the assertion stays as strict as before.
- Decided provisionally on branch claude/project-thread-vi7c3u: (a), the e2e assertion now expects "Only Ed25519 keys (ssh-ed25519 or sk-ssh-ed25519) can be the root key".
- Answer: (Felix)

## Q22 — R3 — `first_sync_succeeds_through_a_joined_member` passes before the change
- Context: R3 lists `node_registry::tests::first_sync_succeeds_through_a_joined_member` in `done_when`, but it guards behaviour that already works (a first sync through an admitted member succeeded before R3 too), so `scripts/done-when R3 --red` reports it as "passes already". Part II says such a test belongs in `keeps_passing`.
- Options: (a) keep the test as written and treat it as a regression test; (b) make it fail first by asserting something new. I'd pick (a): the test asserts exactly what the spec says, and nothing new about the success path changes.
- Decided provisionally on branch claude/project-thread-vi7c3u: (a); the test exists and passes, `tasks.toml` is unchanged (agents may not move it to `keeps_passing`).
- Answer: (Felix)

## Q23 — R5 — `cargo test -p config …` in `done_when` is ambiguous
- Context: R5's `done_when` and `keeps_passing` run `cargo test -p config tests::…`, but cargo refuses: "specification `config` is ambiguous" (our crate `config@0.1.0` and the crates.io `config@0.15.24`). After R7 renames the crate to `orchester-config`, `-p config` names only the crates.io package, which is not a workspace member, so these entries can never pass as written.
- Options: (a) verify with `cargo test -p config@0.1.0 …` before R7 and `-p orchester-config …` after, and leave `tasks.toml` alone (agents may not edit it); (b) block R5. I'd pick (a): the tests exist and pass; only the package spec in the command is wrong. Felix should change the two entries to `cargo test -p orchester-config tests::…`.
- Decided provisionally on branch claude/project-thread-vi7c3u: (a). `scripts/done-when R5` still reports the two `-p config` entries as not done.
- Answer: (Felix)
