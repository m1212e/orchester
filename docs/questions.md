# Questions for Felix

When a spec is wrong, unclear or contradicts the code, an agent does not
change the spec. It adds a question here, sets the task to "blocked" with
`blocked_by = "docs/questions.md#<id>"`, and moves on to another task.
Felix answers below the question and updates the spec; then the task goes
back to "todo".

Format:

```
## Q<n> — <task id> — <one-line question>
- Context: what the spec says, what the code does, what is unclear.
- Options the agent sees, with the one it would pick and why.
- Answer: (Felix)
```

No open questions.
