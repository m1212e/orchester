# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project

Peer-to-peer container orchestrator in Rust. Single binary — daemon + CLI. No manager/worker split; all nodes are equal. See `orchester.md` for full architecture, design decisions, and the complete CLI specification.

## Commands

```bash
cargo build                          # build all crates
cargo test                           # run all tests
cargo test -p <crate>                # run tests for one crate
cargo clippy -- -D warnings          # lint
cargo run -- <args>                  # run the CLI
```
## AI Scope Restrictions

**Do not implement core logic without explicit permission.** This includes:
- P2P transport, gossip, iroh-docs integration
- Scheduling, placement, self-healing
- WireGuard overlay management
- Container runtime integration
- Rhai DSL evaluation
- Secrets/key management
- Authorization and `SignedOperation` handling

**Permitted without asking:**
- CLI structure and argument parsing (`clap`)
- Config file loading/parsing
- Test scaffolding and integration test helpers
- TUI layout and widget structure (`ratatui`)
- Logging setup (`tracing`)
- Trait and type definitions that carry no logic

If a task touches restricted areas, **ask for permission first** and describe what you intend to implement.
