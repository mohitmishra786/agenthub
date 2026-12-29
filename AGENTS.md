# Working on agenthub

The [architecture](docs/ARCHITECTURE.md) and
[roadmap and benchmarks](docs/ROADMAP_AND_BENCHMARKS.md) are the sources of
truth. Follow the phase order and exit gates. Keep Rustls as the portable default. Exercise the optional
`wreq-impersonate` feature on macOS 26. Keep `rmcp` defaults disabled.

## Runtime constraints

- Budget for 16 GB of unified RAM on Apple Silicon. Use no Docker, Playwright,
  Node browser stack or DuckDB. Allow `max_agents` (3) agents of `harness_mb`
  (3 GB) at once, each with a lock in `state/agents`. Save the deterministic
  capsule of an agent before retiring it on switch, idle or yellow memory pressure.
- Never read, copy or proxy a vendor's login. Start the vendor's own program and
  let it sign in. Remove every variable in `auth::BILLING` from each agent and set
  only the ones of its account. Configuration holds names of keys, never keys.
- Keep the store closed to agents. Their MCP servers and hooks go through the relay
  of the process that started them, which enforces network and delegation limits.
  Run Git on their repositories only through `hub_trace`, which ignores settings
  that start programs.
- Dependencies flow only from agenthub to memcage. Pin all six libraries to
  Git tag `v0.1.1`. Use the memcage lease store for recovery, never legacy
  PIDs. Start every leased command through memcage's `Launcher` and call
  `dispatch` first in `main`, before Tokio. Keep Mach, policy, cache, clone and VM code upstream.
  Linux has real POSIX leases and no native memory or sandbox enforcement.
- Give managed agents the `harness_idle` timer and raw terminals none. Never
  end an agent in use because of warning pressure. Save before retirement.
  Recover partial capsules on emergency callbacks and final outcomes.
  Keep clones disposable, cache locks alive and guest network access opt-in.
  Never fall back to host execution for a VM request.
- Check native confinement, physical footprint, VM pressure, crash recovery
  and callbacks in both macOS CI jobs. Keep live VM boot conditional on
  `msb` and `AGENTHUB_TEST_IMAGE`.
- Bind OTLP only to `127.0.0.1` on `otlp_port`, 4318 by default. Route ingest **and browser egress**
  through `hub-redact` before persistence, logging or model output. Block
  unsanitized data, including secrets, tokens and session cookies.
- Use SQLite WAL + FTS5 and BLAKE3-addressed Zstd blobs. Verify every hash of
  a pack frame before removing loose files. Keep the state
  directory at 0700 and blobs at 0600. Confirm archival before pruning logs.
  Target idle daemon RSS under 25 MB and SessionStart under 5 ms with a
  roughly 300-token table of contents of the current project. Fetch details on demand.

## Web and UI constraints

- Escalate from cached search to Rust fetch, Moli DOM, Moli layout and finally
  ephemeral Chrome. Recycle Moli every 25 browser contexts and enforce a hard
  15-second HTTP/2 timeout. Both browsers require GuiTier4 and ephemeral
  IPv4 loopback listeners. Refuse Moli without verified `--host` support.
  Deny credentials, lease databases and hub state to browsers and builds.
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
