# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project

Peer-to-peer container orchestrator in Rust. Single binary — daemon + CLI. No manager/worker split; all nodes are equal.

`orchester.md` is the single source of truth: goals, design, what is built, decided, proposed and open, the roadmap, the security model and the development workflow (§26). Read the sections that touch your change before you start, and update `orchester.md` in the same change as the code it describes. There is no separate plan file.

## Commands

```bash
just check                           # fmt + clippy -D warnings + all tests; run before every commit
cargo test -p <crate>                # tests for one crate
just up [N] / just down              # local dev cluster
just e2e [filter]                    # end-to-end tests on Docker
cargo run -- <args>                  # run the CLI
```
