# System Architecture: `memcage` + `agenthub`

A local-first, ultra-lean, two-repository Rust stack engineered for **16 GB Apple Silicon Macs**. It eliminates Docker Desktop, Playwright/Node bloat, and multi-agent RAM exhaustion while unifying Claude Code, Codex CLI, Gemini CLI, and OpenCode into a single terminal workflow.

---

## 1. Plain-English Mental Model

Imagine running a high-speed workshop on a small desk (**16 GB unified RAM**) with four specialist contractors (**Claude Code, Codex, Gemini, OpenCode**). Running all four at once with separate browsers and bloated chat logs collapses the desk.

This system replaces that chaos with **two lean Rust assistants**:

1. **`memcage` (Repo 1 — The Security Guard & Power Manager)**
   * Knows **nothing** about AI, prompts, or LLMs. Usable standalone for any Mac coding, build, or sandbox workload.
   * **Tier 0 (Native Seatbelt)** applies a workload-specific macOS policy through the single-threaded launch helper.
   * **Tier 1 (Linux microVM)** uses the external `msb` backend with an explicit OCI image, guest RAM budget and 512 MiB host allowance.
   * **Mach watchdog and process leases** track physical memory (`ri_phys_footprint`), VM pressure and process identity. Recovery leaves unverifiable process groups untouched.

2. **`agenthub` (Repo 2 — The Shared Brain, Flight Recorder & Fast Eyes)**
   * Imports `memcage` as a normal versioned Rust dependency.
   * **Few Agents, Hibernate-to-Capsule:** At most three agents of 3 GB run at once, and the line shell keeps one of its own. Switching harnesses or hitting idle/yellow memory pressure snapshots a deterministic **Handoff Capsule** (goal, `jj`/Git diff, last test error, dead-ends) and terminates the idle agent—reclaiming **500 MB–2 GB** immediately.
   * **Code-Anchored Flight Recorder:** Scrubs secrets at ingest, archives lossless raw dumps in BLAKE3 Zstd blobs, and indexes work by `(repo, file_path, line_range, vcs_rev)` in SQLite WAL + FTS5. A sub-5 ms `SessionStart` hook injects a ~300-token table of contents; deep proof is pulled on demand via MCP.
   * **5-Tier Web & UI Escalator (Zero Playwright/Node):** Climbs the cheapest possible ladder—Search API → Rust HTTP/Markdown → Moli Headless JS → Moli On-Demand Paint → Ephemeral `chrome-headless-shell`.

---

## 2. High-Level Architecture Diagram

```mermaid
flowchart TB
    subgraph Z1["1. Developer Terminal & Harnesses"]
        direction LR
        CLI["Unified `hub` Shell<br/>(ACP Multiplexer + PTY Escape Hatch)"]
        VCS["Colocated Jujutsu (jj) + Git<br/>(Host POSIX, Zero Virtualization)"]
        CLI --- VCS
    end

    subgraph Z2["2. Repo 2: agenthub (Context, Shell & Web/UI Hub)"]
        direction TB
        subgraph Z2A["Memory & Orchestration"]
            direction LR
            HOOK["hub-hook<br/>(<5 ms, ~300-tok TOC)"]
            INGEST["hub-ingest & adapters<br/>(OTLP + Log Pruner)"]
            REDACT["hub-redact<br/>(Secret & Cookie Scrubber)"]
            STORE["hub-store<br/>(SQLite WAL + FTS5 + Zstd Blobs)"]
        end

        subgraph Z2B["Handoff & Tools"]
            direction LR
            CAPSULE["hub-capsule<br/>(Hibernate / Wake)"]
            MCP["hub-mcp<br/>(Stdio MCP + ACP Delegate)"]
            WEB["hub-web<br/>(5-Tier Web & UI Router)"]
        end

        INGEST --> REDACT --> STORE
        HOOK <--> STORE
        CAPSULE <--> STORE
        MCP <--> STORE
        MCP --> WEB
        WEB --> REDACT
    end

    subgraph Z3["3. Repo 1: memcage (Standalone 16 GB Runtime & Watchdog)"]
        direction LR
        ROUTER["Two-Tier Router"]
        SEATBELT["Tier 0: macOS Seatbelt<br/>(0 MB overhead, Native Speed)"]
        MICROVM["Tier 1: msb MicroVM<br/>(OCI image + 512 MiB host allowance)"]
        WATCHDOG["Mach Watchdog & Leases<br/>(ri_phys_footprint, 0 Orphans)"]
        CACHE["Host Shared LRU Caches<br/>(cargo/uv/pnpm + APFS clonefile)"]

        ROUTER --> SEATBELT
        ROUTER --> MICROVM
        SEATBELT --> CACHE
        MICROVM --> CACHE
        WATCHDOG -. supervises .-> SEATBELT
        WATCHDOG -. supervises .-> MICROVM
    end

    subgraph Z4["4. External & Ephemeral Workers"]
        direction LR
        SEARCH["Tier 0: Search APIs<br/>(Exa / Parallel / Brave / Linkup)"]
        MOLI["Tiers 2-3: Shared Moli<br/>(Rust+V8, ~40-140 MB, 25-ctx recycle)"]
        CHROME["Tier 4: chrome-headless-shell<br/>(chromiumoxide, 1.2 GB cap, 60s reap)"]
    end

    CLI --> HOOK
    CLI --> INGEST
    CLI <--> MCP
    CLI --> ROUTER
    WATCHDOG -. idle / yellow pressure .-> CAPSULE
    WEB --> SEARCH
    WEB --> MOLI
    WEB --> CHROME
    WATCHDOG -. leases & reaps .-> MOLI
    WATCHDOG -. leases & Seatbelts .-> CHROME
```

---

## 3. Core Runtime Flows

### Runtime integration in memcage v0.1.1

The six Git dependencies share the same release tag. `hub-capsule` owns
the adapter. Every leased command starts through memcage's `Launcher`: `hub`
starts a second copy of itself, which waits until its group, owner, boot
identity and budget are durably registered, enters Seatbelt and then becomes
the command. `main` calls `dispatch` first, before any argument is parsed or
thread is started. The policy travels through a pipe, so it does not appear in
process listings. Waiting for the start happens on a thread of its own, and a
command that cannot start is reported with the reason.

ACP agents talk over the pipes from `Lease::take_stdio`. `hub attach --raw`
uses `Lease::spawn_on_terminal`, so the agent has its own session and a
controlling terminal. The terminal starts with the size of the one that `hub`
runs in, or 80 by 24 without one, and follows later changes.

The supervisor samples every 250 ms on macOS and runs on a dedicated thread.
What happens to an agent depends on whether it is in use, which means during a
turn, a one-shot run or a raw terminal:

| Event | Agent in use | Agent waiting for a prompt |
| :--- | :--- | :--- |
| Warning pressure | Continues | Hibernates |
| 80% of the hard limit | Hibernates after the turn, except raw and one-shot runs | Hibernates |
| No CPU activity for `harness_idle` | Ends with a capsule, except raw and one-shot runs | Hibernates |
| Hard limit or critical pressure | Ends with a capsule | Ends with a capsule |

Warning pressure is the normal state of many 16 GB machines, so it never ends
work in progress. The idle warning comes 30 seconds before the end and saves a
complete capsule. memcage counts any CPU time as activity. For agents that use a
little all the time, the shell also hibernates after `harness_idle` plus those
30 seconds without a prompt. `on_ended` is always delivered and saves a partial
capsule if there is none, and the error names the reason and the capsule.

memcage cannot measure footprints or pressure on Linux. There, process groups,
identity checks, idle limits, cancellation and recovery work without Mach or
Seatbelt. Real GUI launches require Seatbelt.

Each harness has a preset (`hub-capsule/src/preset.rs`) on top of the Workspace
profile: its project, its own folders and its installation, with network access.
Rules that memcage cannot express are appended to its policy there. Build and
GuiTier4 default to loopback. None of them can read hub state, credential trees or
the authoritative lease database.

MCP servers and hooks inside an agent reach the hub through a Unix socket below
`/private/tmp`, which belongs to the `ah` process that started the agent. A random
token in `AGENTHUB_RELAY` protects it. The relay runs the tools with the network
setting, account and delegation depth of that agent.
Remote navigation needs an explicit browser grant. Moli must advertise
`--host` before launch. Both CDP listeners use ephemeral IPv4 loopback
ports and returned endpoints must match. Browser watchdog TTLs run alongside
activity timers (Moli 90 seconds, Chrome 60 seconds).

`--clone` uses lease scratch, with APFS copy-on-write or ordinary copies.
The original workspace keys shared caches. Cache locks survive through
supervision. `--sandbox` mounts the selected workspace and caches with
guest networking denied by default. Failure to run the requested image
ends the operation. Delegation keeps the same sequential handoff order.

A screenshot without a URL shows the current page. A browser with layout
captures it directly. A page in DOM mode, or one whose browser was idle and
ended, is loaded again from its address in Tier 3, and the result is marked
`re_rendered`. Clicks and typed values are never repeated. A page that has left
loopback cannot use the reload to reach a loopback address.

`hub doctor` probes process identity, Mach footprint and VM pressure
read-only. Policy application, clone capability on the selected volume
and VM boot are checked when used. The database check reads a running archive
through a read-only connection with a read-only WAL index, and a private copy if
the index is missing. Startup and `hub gc` sweep verified
orphans through memcage. GC also handles abandoned scratch, unlocked build
caches above 10 GiB and expired archive data. Legacy hub lease entries
only protect pruning.

### Archive and ingest

The version 6 migration projects scrubbed content into two bounded FTS5
columns (1,536 literal bytes and 512 expansion bytes). The version 7 migration
records the initial vendor inventory, historical boundaries and pending
OpenCode rows. Both retain the original archive and progress records. The version 9
migration adds tables for tool calls, model usage, accounts, runs and timings, and
the origin and time of trace edges.
OpenCode reads a private DB/WAL pair and creates its own SHM. Only the
agenthub database is eligible for checkpoint or vacuum. SQLite uses a
1 MiB page cache per connection and ingest discards oversized batch buffers.
A burst can trigger an opportunistic WAL truncate without waiting for readers.

The version 8 migration adds `pack_frames` and `packed`. A new blob is written
as a file first, so ingest never waits for compression of a group. When nothing
new arrives, the daemon packs files of up to 256 KiB in slices of one second. It
collects blobs in record order into frames of 256 KiB, compresses them with
Zstd level 3, decompresses each frame again and checks every BLAKE3 hash. The
frames are committed with full synchronization, and only then are the files
deleted. A crash at any step leaves a file, a packed copy or both, and the next
run removes the duplicates. Readers look for the file first and then in the
index. `hub gc` drops frames without live blobs, and `--pack` rewrites those that
are mostly unused. After each slice, the daemon returns freed memory to the
system, because the allocator of macOS would keep it.

Several programs write to the store at once. Every transaction that writes takes
the write lock at its start and holds it for about 100 ms at most. After a long one,
the writer pauses for an eighth of that time, and the others try every 4 ms for up
to 15 seconds. The timeout of SQLite sleeps for up to 100 ms between attempts and
could miss every gap of a busy daemon.

Dictionary training calls the fastCover trainer with a small table (`f = 18`)
and at most 2 MiB of samples. The defaults of Zstd allocate tens of megabytes of
working memory for the same ratio, which was the peak of the daemon.

`hub-adapters::shorten` handles records above 4 MiB. It copies the JSON as a
stream, keeps the structure and all numbers, and shortens long strings. Each
string is redacted before it is cut, and the word at the cut is dropped, so that
half of a secret cannot pass as ordinary text.

### Session context by project

A card belongs to the project where its session was first seen. The project is
the repository around the working directory, found by walking up to `.git` or
`.jj` without starting a process. Linked worktrees and further jj workspaces
count as their main repository, and a submodule is a project of its own. Outside
a repository, the project is exactly this folder. Tool and end events write the
table of contents of the project to `toc/<id>.txt` and that of all projects to
`toc.txt`. `hub hook SessionStart` reads one of these files and opens no database.
Cards from before 0.2.0 have no project until their session continues.

### Terminal workspace

`ah` on a terminal runs `hub-tui`. Each pane is an ordinary memcage lease on a
terminal of its own, started like `ah claude` with its own account, Seatbelt policy and
relay.

- A thread per pane reads the terminal of the agent into `alacritty_terminal`, and
  another one writes its input. A panic of this engine is caught, and only that pane
  gets a new screen. Version 0.26 panics after 4,096 nested keyboard modes.
- Keys reach the agent as the bytes that the terminal sent. A scanner takes out only
  the prefix key, the mouse, pasted text and answers to our own questions.
- The main loop waits for input, output, signals and one-shot timers. Output within
  8 ms becomes one frame. A frame contains the changed cells only and is wrapped in
  synchronized output (mode 2026).
- Footprint and pressure come from the watchdog, which measures every 250 ms anyway.
  It wakes the workspace after changes of 5 MB or of the pressure level.
- An agent works if its output keeps a steady rhythm. Echo, resizing and single updates
  do not count, and nothing reads the text.
- The first frame does not wait for the store. Recovery after a crash follows it.
- Leaving, `SIGTERM`, a hangup and a panic restore the terminal and end every lease.

### Usage from two sources

OTLP spans carry the tokens that a harness reports about itself. The same usage
is in its log, so records from the four known harnesses keep them in
`observed_in` and `observed_out` and only the log counts.

### Flow A: 16 GB Hibernate-to-Capsule (Switching Harnesses)

```mermaid
sequenceDiagram
    participant U as Developer (`hub` Shell)
    participant W as memcage-watchdog
    participant C as hub-capsule
    participant S as hub-store (SQLite)
    participant A1 as Active Agent (e.g. Claude)
    participant A2 as Next Agent (e.g. Codex)

    Note over U,W: Triggered by `/switch codex`, idle timeout, or yellow memory pressure between turns
    W->>C: on_idle_warning / on_pressure / on_soft_limit
    C->>S: Save Handoff Capsule (goal, jj diff, last test error, dead-ends)
    C->>W: Safe to terminate outgoing lease
    W->>A1: SIGTERM -> SIGKILL process group (reclaims 500 MB - 2 GB)
    U->>A2: Wake via ACP + inject Handoff Capsule + hub-mcp
    A2-->>U: Continues seamlessly with zero copy-paste
```

### Flow B: 5-Tier Lean Web & UI Escalation Waterfall

```mermaid
flowchart LR
    T0["Tier 0: Search<br/>SQLite Cache -> Exa / Parallel<br/>(0 MB local RAM)"]
    T1["Tier 1: Rust Fetch<br/>wreq + Hydration JSON +<br/>dom_smoothie + Markdown<br/>(~10 MB / <150 ms)"]
    T2["Tier 2: Moli DOM/JS<br/>Rust + V8, No Paint<br/>Interactive @e1 refs<br/>(~40-80 MB / ~35 ms)"]
    T3["Tier 3: Moli --lazy<br/>On-Demand Stylo/Taffy/Vello<br/>Flexbox/Grid Screenshots<br/>(~90-140 MB)"]
    T4["Tier 4: Ephemeral Chrome<br/>chrome-headless-shell +<br/>chromiumoxide + Seatbelt<br/>(60s idle auto-reap -> 0 MB)"]

    T0 -->|URL selected| T1
    T1 -->|Empty SPA / 403 / UI needed| T2
    T2 -->|Needs CSS layout / screenshot| T3
    T3 -->|SVG / Animation / OAuth / Anti-bot| T4
```

---

## 4. Repository Split & Workspace Structure

**Strict One-Way Dependency Law:** `agenthub` (Repo 2) depends on `memcage` (Repo 1). `memcage` **never** imports anything from `agenthub`.

### Repo 1: `memcage` (Cargo Workspace)
```text
memcage/
├── Cargo.toml
├── docs/
│   └── ARCHITECTURE.md          # Pure systems scope (no AI/LLM mentions)
└── crates/
    ├── memcage-core/            # SandboxSpec, MemoryBudget, MachineProfile, LeaseHandle, PressureLevel
    ├── memcage-lease/           # POSIX setpgid process groups, SQLite leases, idle TTL & crash sweep
    ├── memcage-watchdog/        # Mach ri_phys_footprint + VM pressure monitor + pre-kill callbacks
    ├── memcage-seatbelt/        # Tier 0: macOS Seatbelt policy compiler + FFI wrapper
    ├── memcage-microvm/         # Tier 1: msb OCI backend + APFS clonefile
    ├── memcage-cache/           # Shared host build caches (cargo/uv/pnpm) + LRU disk sweeper
    └── memcage-cli/             # Binary: `memcage run`, `memcage cap`, `memcage ps`, `memcage gc`
```

### Repo 2: `agenthub` (Cargo Workspace)
```text
agenthub/
├── Cargo.toml                   # Depends on memcage-* crates
├── docs/
│   ├── ARCHITECTURE.md
│   ├── RUNNING_AGENTS.md
│   ├── WORKSPACE.md
│   └── ROADMAP_AND_BENCHMARKS.md
├── benches/                     # 5-test 16 GB local benchmark suite
└── crates/
    ├── hub-schema/              # OTel GenAI spans, Agent Trace, HandoffCapsule, 5 web/UI MCP schemas
    ├── hub-redact/              # Mandatory secret/token/cookie scrubber (regex + Shannon entropy)
    ├── hub-store/               # SQLite WAL + FTS5 + BLAKE3 Zstd CAS blobs + URL TTL cache
    ├── hub-adapters/            # Isolated parsers: claude.rs, codex.rs, gemini.rs, opencode.rs + pruner
    ├── hub-ingest/              # Localhost HTTP OTLP receiver (127.0.0.1:4318) + incremental tailer
    ├── hub-trace/               # Code-anchored (repo, file, line_range, rev) index + deterministic cards
    ├── hub-capsule/             # Handoff Capsule builder + Hibernate/Wake controller
    ├── hub-acp/                 # Unified CLI multiplexer (ACP + wrapped PTY escape hatch)
    ├── hub-tui/                 # Terminal workspace: panes, input, layout and drawing
    ├── hub-web/                 # 5-tier web/UI engine (search, fetch, moli, chrome, a11y, waterfall)
    ├── hub-mcp/                 # Stdio MCP server (memory/handoff + 5 web/UI tools, ~550-tok schema)
    ├── hub-hook/                # Sub-5 ms lifecycle hook binary (SessionStart TOC, PostToolUse, End)
    └── hub-cli/                 # Binary: `hub`, `hub daemon`, `hub hook`, `hub mcp`, `hub handoff`, `hub stats`
```

### On-Disk Storage Layout
```text
~/.local/share/agenthub/         # chmod 0700
├── state.db                     # SQLite WAL + FTS5 (packed blobs, spans, traces, capsules, URL cache)
├── blobs/                       # BLAKE3 Zstd files: new blobs and those above 256 KiB
│   └── dicts/                   # Versioned Zstd JSON dictionaries
├── toc/                         # Session context of each project, toc.txt has all
└── config.toml                  # 16 GB profile, API key refs (env/Keychain), harness paths

~/.local/state/memcage/          # MEMCAGE_STATE_DIR
├── leases.db                    # Authoritative process identities and budgets
└── scratch/                     # Private per-lease workspaces and temporary files

~/.cache/memcage/                # MEMCAGE_CACHE_DIR for the shared build caches
├── cargo-target/                # Rust targets keyed by workspace
├── sccache/                     # Compiler cache
├── uv/                          # Shared Python cache
├── pnpm/                        # Shared JS cache
└── browsers/                    # Managed moli + chrome-headless-shell binaries & ephemeral profiles
```

---

## 5. Locked-In Technology & 16 GB Budget Decisions

| Layer | Winning Choice | Target Footprint / Speed | Rejected Alternatives |
|---|---|---|---|
| **Code & Undo** | Colocated `jj` + Git + Seatbelt | 0 MB overhead, 100% native | Turso `agentfs` (beta NFS/Git/Rust bugs) |
| **Untrusted / Linux** | memcage `MsbBackend` | Guest cap + 512 MiB host allowance | Docker Desktop (~752 MB tax), Apple `container` (no free-page reporting) |
| **Hot Index & Search** | SQLite WAL + FTS5 | <25 MB RSS, 0.07 ms BM25 | DuckDB (single-writer lock breaks multi-process CLI) |
| **Cold Archive** | BLAKE3 CAS + Zstd (lvl 1–3, dict, 256 KiB groups) | 510 MB/s write, 1,550 MB/s read | Raw vendor `.jsonl` (30-day Gemini purge, startup RAM leaks) |
| **Tier 0 Search** | Exa / Parallel Fast (+ Brave / Linkup) | 0 MB local RAM, $0–$5/mo | SearXNG (Google `SG_SS` challenge broke scraping), Firecrawl (7 Docker containers) |
| **Tier 1 Fetch** | `wreq` + Hydration JSON + `dom_smoothie` + `html-to-markdown` | ~8–15 MB RSS, 30–150 ms | Crawl4AI (Python + Playwright), Node scrapers |
| **Tiers 2–3 UI/JS** | `lexmount/moli` (Rust + V8, `--mock` and `--lazy`) | ~35 ms start, ~40–140 MB | Lightpanda (no CSS renderer, AGPL, silent click-through), Obscura (layout/cookie bugs), OxiBrowser (`boa_engine` SPA gaps) |
| **Tier 4 Fallback** | Ephemeral `chrome-headless-shell` (`chromiumoxide`) | 1 shared process, **0 MB** after 60s idle | `@playwright/mcp` (~3,600-tok schema bloat + Node), `safaridriver` (no headless mode) |