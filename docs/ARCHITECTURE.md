# System Architecture: `memcage` + `agenthub`

A local-first, ultra-lean, two-repository Rust stack engineered for **16 GB Apple Silicon Macs**. It eliminates Docker Desktop, Playwright/Node bloat, and multi-agent RAM exhaustion while unifying Claude Code, Codex CLI, Gemini CLI, and OpenCode into a single terminal workflow.

---

## 1. Plain-English Mental Model

Imagine running a high-speed workshop on a small desk (**16 GB unified RAM**) with four specialist contractors (**Claude Code, Codex, Gemini, OpenCode**). Running all four at once with separate browsers and bloated chat logs collapses the desk.

This system replaces that chaos with **two lean Rust assistants**:

1. **`memcage` (Repo 1 — The Security Guard & Power Manager)**
   * Knows **nothing** about AI, prompts, or LLMs. Usable standalone for any Mac coding, build, or sandbox workload.
   * **Tier 0 (Native Seatbelt):** Runs 90% of work at 100% Apple Silicon speed with 0 MB VM overhead, locking filesystem access to the active repo/cache via macOS kernel policies.
   * **Tier 1 (Embedded `libkrun` MicroVM):** Runs untrusted code or Linux/OCI images in under 200 ms with hard RAM caps and `MADV_FREE` memory reclamation back to macOS.
   * **Mach Watchdog & RAII Leases:** Tracks true physical memory (`ri_phys_footprint`) and macOS VM pressure, triggering graceful pre-kill callbacks and guaranteeing **0 orphaned child processes**.

2. **`agenthub` (Repo 2 — The Shared Brain, Flight Recorder & Fast Eyes)**
   * Imports `memcage` as a normal versioned Rust dependency.
   * **One Active Harness at a Time (Hibernate-to-Capsule):** Keeps only one agent resident. Switching harnesses or hitting idle/yellow memory pressure snapshots a deterministic **Handoff Capsule** (goal, `jj`/Git diff, last test error, dead-ends) and terminates the idle agent—reclaiming **500 MB–2 GB** immediately.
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
        MICROVM["Tier 1: libkrun MicroVM<br/>(<200 ms, Hard Cap, MADV_FREE)"]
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

### Flow A: 16 GB Hibernate-to-Capsule (Switching Harnesses)

```mermaid
sequenceDiagram
    participant U as Developer (`hub` Shell)
    participant W as memcage-watchdog
    participant C as hub-capsule
    participant S as hub-store (SQLite)
    participant A1 as Active Agent (e.g. Claude)
    participant A2 as Next Agent (e.g. Codex)

    Note over U,W: Triggered by `/switch codex`, idle timeout, or macOS yellow memory pressure
    W->>C: Pre-kill / Hibernate Callback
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
    T3["Tier 3: Moli --layout<br/>On-Demand Stylo/Taffy/Vello<br/>Flexbox/Grid Screenshots<br/>(~90-140 MB)"]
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
    ├── memcage-microvm/         # Tier 1: embedded libkrun / microsandbox OCI + APFS clonefile
    ├── memcage-cache/           # Shared host build caches (cargo/uv/pnpm) + LRU disk sweeper
    └── memcage-cli/             # Binary: `memcage run`, `memcage cap`, `memcage ps`, `memcage gc`
```

### Repo 2: `agenthub` (Cargo Workspace)
```text
agenthub/
├── Cargo.toml                   # Depends on memcage-* crates
├── docs/
│   ├── ARCHITECTURE.md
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
    ├── hub-web/                 # 5-tier web/UI engine (search, fetch, moli, chrome, a11y, waterfall)
    ├── hub-mcp/                 # Stdio MCP server (memory/handoff + 5 web/UI tools, ~550-tok schema)
    ├── hub-hook/                # Sub-5 ms lifecycle hook binary (SessionStart TOC, PostToolUse, End)
    └── hub-cli/                 # Binary: `hub`, `hub daemon`, `hub hook`, `hub mcp`, `hub handoff`, `hub stats`
```

### On-Disk Storage Layout
```text
~/.local/share/agenthub/         # chmod 0700
├── state.db                     # SQLite WAL + FTS5 (spans, traces, capsules, URL cache, leases)
├── blobs/                       # BLAKE3 Zstd cold archive (raw dumps, full DOM spills)
│   └── dicts/                   # Versioned Zstd JSON dictionaries
└── config.toml                  # 16 GB profile, API key refs (env/Keychain), harness paths

~/.cache/memcage/                # LRU-capped shared host cache root (e.g., 10 GB max)
├── cargo-target/                # Shared Rust build artifacts / sccache
├── uv/                          # Shared Python cache
├── pnpm/                        # Shared JS cache
└── browsers/                    # Managed moli + chrome-headless-shell binaries & ephemeral profiles
```

---

## 5. Locked-In Technology & 16 GB Budget Decisions

| Layer | Winning Choice | Target Footprint / Speed | Rejected Alternatives |
|---|---|---|---|
| **Code & Undo** | Colocated `jj` + Git + Seatbelt | 0 MB overhead, 100% native | Turso `agentfs` (beta NFS/Git/Rust bugs) |
| **Untrusted / Linux** | Embedded `libkrun` (`microsandbox`) | <200 ms boot, `MADV_FREE` reclaim | Docker Desktop (~752 MB tax), Apple `container` (no free-page reporting) |
| **Hot Index & Search** | SQLite WAL + FTS5 | <25 MB RSS, 0.07 ms BM25 | DuckDB (single-writer lock breaks multi-process CLI) |
| **Cold Archive** | BLAKE3 CAS + Zstd (lvl 1–3 + dict) | 510 MB/s write, 1,550 MB/s read | Raw vendor `.jsonl` (30-day Gemini purge, startup RAM leaks) |
| **Tier 0 Search** | Exa / Parallel Fast (+ Brave / Linkup) | 0 MB local RAM, $0–$5/mo | SearXNG (Google `SG_SS` challenge broke scraping), Firecrawl (7 Docker containers) |
| **Tier 1 Fetch** | `wreq` + Hydration JSON + `dom_smoothie` + `html-to-markdown` | ~8–15 MB RSS, 30–150 ms | Crawl4AI (Python + Playwright), Node scrapers |
| **Tiers 2–3 UI/JS** | `lexmount/moli` (Rust + V8, `--layout`) | ~35 ms start, ~40–140 MB | Lightpanda (no CSS renderer, AGPL, silent click-through), Obscura (layout/cookie bugs), OxiBrowser (`boa_engine` SPA gaps) |
| **Tier 4 Fallback** | Ephemeral `chrome-headless-shell` (`chromiumoxide`) | 1 shared process, **0 MB** after 60s idle | `@playwright/mcp` (~3,600-tok schema bloat + Node), `safaridriver` (no headless mode) |