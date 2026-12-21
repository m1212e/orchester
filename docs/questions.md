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
