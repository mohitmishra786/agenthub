# agenthub

Agenthub is a local-first Rust workspace for running Claude Code, Codex CLI,
Gemini CLI and OpenCode on a 16 GB Apple Silicon Mac. The design keeps one
harness active, ties session history to code revisions and uses a five-tier
web/UI engine to avoid keeping a full browser resident.

**Scaffold status.** The `hub` binary parses commands and prints placeholder
messages to stderr. No agent, listener, database or browser starts. The browser
and storage stubs report unavailable operations. Redaction blocks all payloads
until a scrubber is implemented.

Read the [architecture](docs/ARCHITECTURE.md) for the design and the
[roadmap and benchmarks](docs/ROADMAP_AND_BENCHMARKS.md) for the build order,
guardrails and performance targets.

## Build and inspect

Use stable Rust with rustfmt and Clippy. The workspace uses edition 2024
and declares Rust 1.85 as its minimum version.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo check --workspace
cargo test --workspace
cargo run -p hub-cli -- --help
```

Bare `hub` selects the interactive ACP shell placeholder. The other entry points
are `hub daemon`, `hub hook`, `hub mcp`, `hub handoff`, `hub stats` and `hub bench`.

## Workspace map

The 11 libraries and one binary share a [workspace manifest](Cargo.toml).
Agenthub imports `memcage-core` from the
[`memcage` main branch](https://github.com/mohitmishra786/memcage/tree/main).
Cargo.lock pins the revision. The dependency runs one way. Isolation, process
leases and memory pressure supervision belong to memcage.

| Crate | Responsibility |
| --- | --- |
| [hub-schema](crates/hub-schema) | Harness kinds, telemetry spans, trace edges, capsules and errors |
| [hub-redact](crates/hub-redact) | Secret and cookie scrubbing at ingest and browser egress |
| [hub-store](crates/hub-store) | SQLite WAL and FTS5, BLAKE3-addressed Zstd blobs and URL TTL cache |
| [hub-adapters](crates/hub-adapters) | Four vendor log parsers and safe post-archive pruning |
| [hub-ingest](crates/hub-ingest) | Loopback OTLP receiver and incremental log tailer |
| [hub-trace](crates/hub-trace) | Code anchors over colocated jj/Git and deterministic session cards |
| [hub-capsule](crates/hub-capsule) | Handoff snapshots, hibernation and wake |
| [hub-acp](crates/hub-acp) | ACP multiplexer and wrapped PTY access |
| [hub-web](crates/hub-web) | Search, Rust fetch, Moli DOM, Moli layout and ephemeral Chrome |
| [hub-mcp](crates/hub-mcp) | Stdio memory and handoff tools plus five web/UI tools |
| [hub-hook](crates/hub-hook) | SessionStart table of contents and lifecycle hooks |
| [hub-cli](crates/hub-cli) | The `hub` command and subcommands |
