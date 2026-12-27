# Working on agenthub

The [architecture](docs/ARCHITECTURE.md) and
[roadmap and benchmarks](docs/ROADMAP_AND_BENCHMARKS.md) are the sources of
truth. Follow the phase order and exit gates. Keep Rustls as the portable default. Exercise the optional
`wreq-impersonate` feature on macOS 26. Keep `rmcp` defaults disabled.

## Runtime constraints

- Budget for 16 GB of unified RAM on Apple Silicon. Use no Docker, Playwright,
  Node browser stack or DuckDB. Keep one active harness. Save its deterministic
  capsule before retiring the lease on switch, idle or yellow memory pressure.
- Dependencies flow only from agenthub to memcage. Use the workspace Git
  dependency on `memcage-core`. Keep process groups, leases, Seatbelt,
  microVMs and pressure supervision in memcage. Leave no orphaned children.
- Bind OTLP only to `127.0.0.1:4318`. Route ingest **and browser egress**
  through `hub-redact` before persistence, logging or model output. Block
  unsanitized data, including secrets, tokens and session cookies.
- Use SQLite WAL + FTS5 and BLAKE3-addressed Zstd blobs. Keep the state
  directory at 0700 and blobs at 0600. Confirm archival before pruning logs.
  Target idle daemon RSS under 25 MB and SessionStart under 5 ms with a
  roughly 300-token table of contents. Fetch details on demand.

## Web and UI constraints

- Escalate from cached search to Rust fetch, Moli DOM, Moli layout and finally
  ephemeral Chrome. Recycle Moli every 25 browser contexts and enforce a hard
  15-second HTTP/2 timeout.
- Send CSS animations, SVG filters, webfonts, stale iframe or timer geometry,
  Cloudflare and OAuth flows to Tier 4. Never attach CDP to a daily profile.
  Use a dedicated Chrome-for-Testing profile under
  `~/.cache/memcage/browsers/` for OAuth. Share one leased Chrome process,
  cap it at 1.2 GB and reap it after 60 seconds idle.
- Keep the web/UI MCP surface to exactly five tools and about 550 schema tokens
  total. Use `web_search`, `web_fetch`, `ui_inspect`, `ui_act` and
  `ui_screenshot`. Return compact interactive refs and action diffs within an
  800–1,200 token inspect budget. Never inline raw HTML.

## Workspace checks

In the Linux Cloud workspace, set these variables in every Rust shell.

```sh
export CARGO_HOME=/workspace/.cargo
export RUSTUP_HOME=/workspace/.rustup
export PATH="/workspace/.cargo/bin:$PATH"
export CARGO_BUILD_JOBS=2 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0
```

Run from the repository root.

```sh
cargo fmt --all
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo check --workspace
cargo test --workspace
```
