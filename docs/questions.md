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
