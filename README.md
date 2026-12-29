# agenthub

Agenthub runs Claude Code, Codex, OpenCode and Antigravity side by side on a 16 GB
Apple Silicon Mac. It runs each agent in a sandbox with a chosen account, gives all of
them one shared memory, hands work from one to the next without a model, and reads web
pages without keeping a full browser resident.

[![How agenthub works, in eight steps](docs/diagrams/02-high-level-overview.png)](docs/ARCHITECTURE.md)

**Start with the [architecture](docs/ARCHITECTURE.md).** It begins with a one-minute
overview and goes down to the threat model, recovery and measured budgets.

| Page | For |
| --- | --- |
| [Architecture](docs/ARCHITECTURE.md) | How it works and why |
| [Running agents](docs/RUNNING_AGENTS.md) | Accounts, sandbox, network, skills, telemetry |
| [Workspace](docs/WORKSPACE.md) | Panes, keys and commands of `ah` |
| [Handing work over](docs/HANDOFF.md) | `ah handoff`, limits and summaries |
| [Web engine](docs/WEB.md) | Search, fetch and browsers |
| [Roadmap and benchmarks](docs/ROADMAP_AND_BENCHMARKS.md) | Build order and performance targets |

[memcage v0.1.1](https://github.com/mohitmishra786/memcage/tree/v0.1.1)
supervises harnesses and ephemeral browsers. On macOS, Seatbelt controls
native access and a watchdog samples physical footprint and VM pressure
every 250 ms. Linux keeps POSIX leases, crash recovery and cancellation.
Linux native workloads lack filesystem, network and memory enforcement.
Run trusted native code only there. Real browser launch requires macOS.

## Install

Releases contain one program for Apple Silicon and its checksum. `ah` is a second
name for it.

```sh
gh release download --repo mohitmishra786/agenthub --pattern 'hub-aarch64-apple-darwin*'
shasum -a 256 -c hub-aarch64-apple-darwin.sha256
install -m 755 hub-aarch64-apple-darwin ~/.local/bin/hub
ln -sf hub ~/.local/bin/ah
ah auth status
ah claude
```

`ah` alone opens a [workspace](docs/WORKSPACE.md) with several agents side by side.
[Running agents](docs/RUNNING_AGENTS.md) describes accounts, sandbox, skills, MCP servers
and telemetry.

## Build and inspect

Use stable Rust with rustfmt and Clippy. The workspace uses edition 2024
and declares Rust 1.99 as its minimum version.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo check --workspace
cargo test --workspace
cargo run -p hub-cli -- --help
```

Install with `cargo install --locked --path crates/hub-cli` and add the link for `ah`. The default
build uses Rustls, bundled SQLite with FTS5 and Zstd. Add
`--features wreq-impersonate` for the BoringSSL backend on a machine with
CMake, Clang and Perl. Production browser binaries are installed separately.

## Working locally

| Command | Behaviour |
| --- | --- |
| `ah` | Open the workspace: `/claude`, `/codex` and others in panes, with handoff between them. |
| `ah claude` | Run an agent: `claude`, `codex`, `opencode`, `gemini`, `antigravity` or one from `[harnesses]`. |
| `ah handoff --copy` | Compile what the next agent needs to know, without a model. See [handing work over](docs/HANDOFF.md). |
| `ah sandbox status` | Show the files and hosts that each agent can reach. `ah sandbox allow PATH` opens one. |
| `ah auth status` | Show the account of each agent without keys. |
| `ah skills list` | List the skills that each agent sees, and links that stay closed. |
| `ah telemetry` | Summarize tools, tokens, caches, memory, hooks and delegations. |
| `ah trace rebuild` | Fill the index of changed files from the logs of all agents. |
| `ah capsule list` | List handoff capsules. `ah capsule delete ID` deletes one. |
| `ah shell` | Line shell. Use `/switch gemini` or `/quit` in a Git worktree. |
| `hub doctor [--json]` | Inspect permissions, SQLite, OTLP, tools, logs, search credentials and runtime capabilities without changing state. |
| `hub init [--dry-run]` | Preview MCP, hook and OTLP snippets for all four harnesses. |
| `hub init --write ./snippets` | Create the vendor snippets and an optional LaunchAgent plist in a review directory. |
| `hub daemon` | Listen on `127.0.0.1:4318` (`otlp_port`), poll local vendor logs and pack the archive when idle. |
| `hub daemon --once --dry-run` | Archive and report eligible JSONL files without removing them. |
| `hub daemon --once --prune` | Remove eligible JSONL files after verifying every archived record. |
| `hub stats` | Report usage, spans, dropped batches and logical vs allocated storage. |
| `hub hook SessionStart` | Read a cached summary of the sessions in this repository or folder. Add `--all-projects` for all. PostToolUse and SessionEnd accept JSON on stdin. Kebab-case names such as `session-start` also work. |
| `ah read-blob ID` | Print an archived record that a handoff names. |
| `hub attach --raw codex` | The same as `ah codex` on a terminal. |
| `hub mcp` | Serve five memory tools, five web/UI tools and delegation over stdio. |
| `hub export` | Stream NDJSON. Add `--include-blobs` to include scrubbed bodies. |
| `hub gc --days 30 --dry-run` | Preview archive expiry, orphan recovery, scratch cleanup and cache eviction. Also works while the daemon and agents run. |
| `hub gc --pack` | Move loose blobs into compressed groups inside `state.db` and rewrite groups that are mostly unused. |
| `hub gc --vacuum --dry-run` | Estimate SQLite space requirements. Remove the dry-run flag to compact while the daemon is stopped. `--pack --vacuum` does both. |
| `hub bench --mock` | Exercise all five scenarios with local browser doubles. |

See the [browser guide](docs/WEB.md) and [benchmark guide](benches/README.md).
Each tool server maintains its own active browser context. Browser search,
remote fetch and live harness use depend on installed tools, configured
credentials and reachable services.

### First run

Run `hub doctor` before onboarding. Missing optional tools, unused search
providers, a new state directory and platform-gated capabilities produce warnings
and exit 0. Actionable errors exit 1. The versioned JSON report includes
`ok` and a `checks` array with a name, status, detail and remediation for each
check. Provider values are never printed. The OTLP probe checks TCP only.
SQLite diagnostics read the database including its live WAL while the daemon
runs, without changing a file.

Preview `hub init` and review the snippets before merging them into the
listed targets. With `--write DIR`, the parent directory must exist.
Agenthub rejects symlinks, parent traversal and existing snippet names.
It never edits vendor settings. Put `hub` on the harness PATH and start
`hub daemon` to collect telemetry. Claude uses `PostToolUse`. Gemini uses
`AfterTool` and passes `--format gemini-json` on all three lifecycle hooks
to keep stdout a single JSON object. Both can read the cached
`SessionStart` context without opening SQLite. The context lists only sessions
of the current repository, including its worktrees, or of the exact folder
outside a repository. Without any, the hook prints nothing.

### Optional macOS background service

`hub init --write ./snippets` emits `agenthub.launchd.plist` for review.
Generate it from the installed executable. The file contains its absolute path
and a PATH including the current user's `~/.local/bin`. It uses Background,
RunAtLoad, KeepAlive and a 30-second restart throttle. It runs
`hub daemon --quiet`, which discards both output streams inside the process.
No growing log file is involved. Run the daemon in the foreground without
`--quiet` to diagnose startup errors. Review the environment and storage
location before opting in. The snippet does not inherit shell overrides.
Agenthub never installs or starts a LaunchAgent.

### Running isolated workloads

Run from a project directory. Agents have network access unless `--net` or
`harness_network` says otherwise, and `allowlist` opens [only listed
hosts](docs/RUNNING_AGENTS.md#network). They have only their own folders of the home directory.
Use absolute paths in `harness_read` and `harness_write` to grant specific
tool directories to all agents. Build mode strips inherited credentials and limits
networking to localhost by default.

```sh
hub --profile build --clone
hub --sandbox registry.example/linux-harness:1 --clone
hub doctor --json
hub gc --dry-run
```

`--clone` creates disposable scratch per lease. APFS supports copy-on-write.
Other filesystems may need space for a full copy. Changes disappear on
release. Native one-shot runs print a partial capsule ID for the diff.
Use a project root free of credentials. Shared Cargo targets are keyed by
the original workspace. Native cache variables override generated defaults.

`--sandbox IMAGE` requires a working `msb` on PATH or via `MEMCAGE_MSB`
and an OCI image containing the harness. The guest has no network by
default. Use `--net allow` to opt in. Budget 512 MiB of additional host
memory. Missing images or tools fail the request. A guest mounts the
workspace writable, so add `--clone` for disposable edits. The MCP
`delegate` tool accepts the same options as `"clone": true` and
`"sandbox": "registry.example/linux-harness:1"`.

The authoritative lease store is `$MEMCAGE_STATE_DIR/leases.db` (default
`~/.local/state/memcage/leases.db`). The cache root defaults to
`~/.cache/memcage` and honors `MEMCAGE_CACHE_DIR`. Stop archive writers
before GC. Review `hub gc --dry-run` before removing the flag. The report
separates expired blobs, verified orphans, scratch and shared cache entries.
Expired blobs include files of at least seven days that nothing refers to, such as
the pages behind old inspections. The 10 GiB LRU sweep skips locked entries. Dry
runs change nothing and do not upgrade an older store.

### Configuration and privacy

State defaults to `~/.local/share/agenthub`. Set `AGENTHUB_HOME` to a dedicated
directory to isolate a project. The directory is private (0700), and
`config.toml`, the database and blobs use 0600. Commands that initialize storage
create a default config. Override individual keys with `AGENTHUB_CONFIG_<KEY>`, for
example `AGENTHUB_CONFIG_HARNESS_IDLE=600`. Keep credentials out of config.

```toml
harness = "claude"
prune = false
harness_idle = 600
harness_mb = 3072 # memory limit of each agent
max_agents = 3
max_delegate_depth = 1
harness_profile = "workspace"
# harness_network = "allowlist" # or "deny", "localhost"
allow_hosts = [] # more hosts for the allowlist, "!github.com" closes a usual one
sandbox_network = "deny"
otlp_port = 4318 # 0 picks a free port
browser_network = "localhost" # use "allow" for remote browser navigation
moli_idle = 90
chrome_idle = 60

[logs]
backfill_days = 7
tail_only = false
# claude = ["/absolute/path/to/logs"]  # [] disables this vendor

[logs.overrides.codex]
backfill_days = 14
tail_only = false

[acp]
codex = ["/absolute/path/to/your-acp-adapter"]

[native]
claude = ["claude", "-p", "--output-format", "json"]
```

Shell commands use argument arrays. Native protocols receive the prompt as
a final argument, which can appear in local process listings. Gemini and
OpenCode try ACP first. ACP permission requests default to cancellation.
An MCP child of the line shell queues delegation until the end of the
current turn. The shell saves the parent capsule before retiring its lease,
runs the child, then resumes the parent with a scrubbed summary. Under `ah claude`
and in a standalone server, the child runs next to its caller.

`search_sessions` accepts `origin` (`claude`, `codex`, `gemini`, `opencode`,
`delegate` or `otlp`), `project` (a folder, for sessions that started
there or changed files in it) and `limit` (20 by default, 100 at most).
Without `origin`, the agents take turns in the results.

Ingest accepts OTLP HTTP JSON or Protobuf under `/v1/traces`, `/v1/logs` and
`/v1/metrics` with a 4 MiB request limit. Default log discovery covers
`~/.claude/projects`, `~/.codex/sessions`, `~/.gemini/tmp` and
`~/.local/share/opencode/opencode.db`. Explicit `[logs]` entries take precedence
over `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GEMINI_CLI_HOME` and `XDG_DATA_HOME`.
Codex ingest reads rollouts, skipping prompt history. Exported activities
include parent sessions or turn identifiers and marker states when available.
The SQLite view `turn_states` summarizes each Codex session and turn.
Compressed `.jsonl.zst` rollouts are read as well and never pruned.
OpenCode ingest supports the `session_message` and the older `message` layout.
The daemon gives each harness a one-second turn and reads recent logs first.
Input tokens include cache reads and writes. Output tokens include reasoning.
Usage that a vendor repeats for one response counts once.
The logs of Claude, Codex, Gemini and OpenCode are the source of truth for
their tokens. When these tools also send OTLP, `hub stats` shows what they
reported as `observed_tokens_in` and `observed_tokens_out`, outside the totals.
Other OTLP services count normally, and a span that arrives twice counts once.
On the first inventory per enabled vendor, the default history window is seven
days. `backfill_days = 0` includes all history. `tail_only = true` skips the
existing prefix. Overrides use the names claude, codex, gemini and opencode.
Changing these settings does not rewind existing checkpoints. New files and
appends are ingested even if backdated. A skipped prefix permanently disqualifies
its file from pruning. File filters use modification time. OpenCode uses
message update timestamps in milliseconds when available. Unknown timestamps
are included in window mode. Unfinished assistants are revisited separately.

OpenCode scans an isolated DB and WAL snapshot using APFS clones where
available. Ordinary copies are limited to 256 MiB per pair. SQLite rebuilds
SHM privately. Unstable snapshots are retried and an unsuccessful scan leaves
the original cursor in place. Unknown vendor schemas can cause records to be skipped. Check `hub stats` and inspect a scrubbed export before enabling pruning.

Archival is lossless after redaction, except for single records above 4 MiB.
Their long texts are shortened while they are read, at word boundaries and
after redaction, with a marker that gives the original size. Tokens, times and
identifiers are kept, the record is marked `truncated`, and its log is never
pruned. Secret detection is heuristic. Review
exports before sharing them. Pruning defaults off, requires a complete JSONL
file at least ten minutes old, and skips files while leases are registered.
Torn lines wait for a newline. A complete corrupt record advances the cursor
and logs only a file fingerprint, line number and error class. Affected files
are excluded from automatic pruning, as are unfinished or ambiguous turns.
The pruner cannot detect every external writer. Retention is indefinite unless a
cutoff is supplied to GC or configured with `retention_days`. Dictionary
training uses 900 samples for training and 100 for validation and requires
a 10% reduction including frame overhead. A completed backfill, including
`hub daemon --once`, can train a dictionary for subsequent writes. Preserve the entire state directory,
including `blobs/dicts`, when backing up or restoring.

### Storage and upgrades

Versions 0.4.0 and 0.5.0 use the archive of 0.3.0. Version 0.5.0 adds tables that 0.4.0
ignores. Before going back to 0.4.0, remove `[handoff]` and `allow_hosts` from
`config.toml`. Version 0.3.0 upgraded older
archives to schema 9 on first open. **The upgrade
is one-way: older versions cannot open the archive afterwards.** Before
upgrading, stop the daemon and all `hub` sessions, copy the whole state
directory and check that the copy opens. The upgrade runs in one transaction,
refuses to start while an older version has the archive open, and leaves the
old archive untouched if it fails.

```sh
launchctl bootout gui/$(id -u)/agenthub.launchd  # if the LaunchAgent is loaded
cp -c -R -p ~/.local/share/agenthub ~/agenthub-backup
AGENTHUB_HOME=~/agenthub-backup hub stats        # with the old version
```

To return to the old version, restore this copy. Run `ah trace rebuild` once after
the upgrade to fill the new tables from existing logs. The daemon packs
existing blobs in small steps while it is idle. `hub gc --pack --vacuum` does it
at once. Packing joins small blobs into groups of 256 KiB that compress about
three times better than single files and take no extra blocks on disk. Every
group is decompressed and every hash in it checked before the loose files are
removed. Larger blobs stay files in `blobs/`.

Indexing keeps up to 1,536 UTF-8 bytes
of literals and 512 bytes of expanded terms per record. Paths, identifiers
and errors get priority. Search can miss words outside this excerpt.
The full redacted payload remains available through the CAS.

`hub stats` reports file counts, logical bytes and allocated blocks separately
for the database, WAL, SHM, blobs (including dictionaries) and their total.
Allocated bytes can include space shared with other APFS clones.
Deleting records frees SQLite pages for reuse. To return space to the
filesystem, stop active sessions and the daemon and review
`hub gc --days 30 --vacuum --dry-run`. The free-page estimate describes
current fragmentation. The required space is twice the larger of the logical
database and main file size plus 64 MiB. Actual compaction is explicit and
holds the archive maintenance lock through retention and vacuum.

## Workspace map

The 13 libraries and one binary share a [workspace manifest](Cargo.toml).
The six runtime libraries come from the
[`memcage` v0.1.1 tag](https://github.com/mohitmishra786/memcage/tree/v0.1.1).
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
| [hub-capsule](crates/hub-capsule) | Hibernation, leases, isolation, network proxy and watchdog callbacks |
| [hub-handoff](crates/hub-handoff) | Handoff packets, digests for summaries, files and clipboard |
| [hub-acp](crates/hub-acp) | ACP multiplexer, wrapped PTY access, limits and summaries |
| [hub-tui](crates/hub-tui) | Terminal workspace: panes, input, layout and drawing |
| [hub-web](crates/hub-web) | Search, Rust fetch, Moli DOM, Moli layout and ephemeral Chrome |
| [hub-mcp](crates/hub-mcp) | Stdio memory and handoff tools plus five web/UI tools |
| [hub-hook](crates/hub-hook) | SessionStart table of contents and lifecycle hooks |
| [hub-cli](crates/hub-cli) | The `hub` command and subcommands |
