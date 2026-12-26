# Phased Build Roadmap & 16 GB Benchmark Plan

Build strictly in vertical slices so you start saving RAM and using the stack by **Week 2**, rather than waiting two months for a monolith.

---

## 1. Phased Build Roadmap

### Phase 0: Groundwork & 5-Test Browser Shootout (Days 1–4)
* Capture baseline 16 GB Mac metrics (`memory_pressure`, swap deltas, `footprint`) running Claude + Codex + `cargo test`.
* Run the 5-Test Local Benchmark Plan below to validate `wreq`, `moli`, `moli --layout`, and `chrome-headless-shell` empirically on your Mac.
* Freeze the tiny shared trait contracts in `memcage-core` and `hub-schema`.

### Phase 1: Repo 1 (`memcage`) MVP — Leases, Seatbelt & Watchdog (Weeks 1–2)
* Implement `memcage-lease` (`setpgid`, SQLite lease registry, idle TTL reaper, crash-recovery orphan sweep).
* Implement `memcage-seatbelt` (Tier 0 policy generator for worktrees, caches, and headless browsers).
* Implement `memcage-watchdog` (Mach `ri_phys_footprint` + macOS VM memory-pressure listener with configurable 8/16/32 GB profiles and pre-kill callbacks).
* Implement `memcage-cache` (shared host build caches + LRU disk cap sweeper) and `memcage-cli` (`run`, `cap`, `ps`, `gc`).
* **Exit Gate:** `memcage cap --mem 4g -- cargo test` enforces hard RAM caps cleanly, and forced `Ctrl-C` leaves **0 surviving child processes** within 200 ms.

### Phase 2: Repo 2 (`agenthub`) Flight Recorder & Log Pruner (Weeks 3–4)
* Implement `hub-redact` (mandatory secret/token/cookie scrubber) and `hub-store` (SQLite WAL + FTS5 + BLAKE3 Zstd CAS `blobs/` with `0600` permissions).
* Implement `hub-ingest` (localhost HTTP OTLP receiver on `127.0.0.1:4318` + incremental byte-offset tailer) and isolated parsers in `hub-adapters` (`claude.rs`, `codex.rs`, `gemini.rs`, `opencode.rs`).
* Enable safe post-archive rotation/pruning of bloated vendor `.jsonl` logs.
* **Exit Gate:** Idle `hub daemon` RSS stays **under 25 MB**, 100% of raw dumps survive losslessly in Zstd CAS, and `hub stats` reports cross-harness metrics accurately.

### Phase 3: Cross-Harness Brain, Hibernate-to-Capsule & ACP Shell (Weeks 5–6)
* Implement `hub-trace` (code-anchored `(repo, file_path, line_range, vcs_rev)` index over colocated `jj`/Git + deterministic zero-LLM session cards).
* Implement `hub-hook` (sub-5 ms `SessionStart` TOC injector capped at ~300–400 tokens) and memory tools in `hub-mcp` (`trace_for_files`, `search_sessions`, `read_blob`, `capsule_read/write`).
* Implement `hub-capsule` (deterministic Handoff Capsule wired to `memcage-watchdog` callbacks) and `hub-acp` (unified terminal shell with `/switch` + `hub attach --raw` PTY escape hatch).
* **Exit Gate:** `hub hook` runs in **under 5 ms**; switching harnesses hibernates the outgoing agent (reclaiming 500 MB–2 GB) and boots the next with exact diff + test state + dead-ends.

### Phase 4: Ultra-Lean 5-Tier Web & UI Engine (Weeks 7–8)
* Implement `hub-web`: `search.rs` (SQLite TTL cache + Exa/Parallel/Brave/Linkup + `/llms.txt`), `fetch.rs` (`wreq` + hydration JSON + `dom_smoothie` + `html-to-markdown`), `moli.rs` (shared ephemeral Moli CDP pool), `chrome.rs` (Tier 4 ephemeral `chrome-headless-shell` via `chromiumoxide`), and `a11y.rs` (interactive `@e1..@eN` refs capped at 800–1,200 tokens + batched `ui_act` diffs + SQLite full-DOM spill).
* Wire the **5 MCP tools** (`web_search`, `web_fetch`, `ui_inspect`, `ui_act`, `ui_screenshot`, ~550 tokens total schema).
* **Exit Gate:** Passes 4-agent concurrency soak test (80 navigations + 20 screenshots) with macOS `memory_pressure` staying Normal, average inspect payload **under 1,200 tokens**, and **0 MB** browser RAM 60 seconds after the last call.

### Phase 5: Tier 1 MicroVMs (`libkrun`), ACP Delegation & v0.1.0 Release (Weeks 9–10)
* Implement `memcage-microvm` (embedded `libkrun` / `microsandbox` OCI runner, APFS `clonefile` workspaces, verified `MADV_FREE` return).
* Add `delegate(harness, mode, capsule_id)` to `hub-mcp` over ACP with linked parent-child OTel `trace_id`s.
* Add optional trained Zstd dictionary support in `hub-store` once archive volume passes ~1,000 JSON records.
* **Exit Gate:** Untrusted Linux/OCI tasks boot in under 200 ms with hard RAM caps, parent-child traces link cleanly, and `memcage` ships `v0.1.0`.

---

## 2. Six Non-Negotiable Engineering Guardrails

1. **Recycle Moli every 25 `BrowserContext`s:** Avoids macOS's 1,024 file-descriptor limit (`lexmount/moli#3803`).
2. **Enforce a hard 15-second HTTP/2 timeout on Moli:** Prevents indefinite hangs on dead HTTP/2 `GOAWAY` streams (`lexmount/moli#3854`).
3. **Auto-escalate known Moli rendering gaps to Tier 4:** Route CSS animation checks (`#3845`), SVG filter/webfont checks (`#3077`), stale iframe/timer geometry (`#4942`), or Cloudflare/OAuth flows to `chrome-headless-shell`.
4. **Never attach CDP to your daily Chrome profile:** Always use a dedicated Chrome-for-Testing profile inside `~/.cache/memcage/browsers/` when OAuth is needed.
5. **Scrub both ingest AND browser egress through `hub-redact`:** Prevents `.env` files, API keys, and logged-in session cookies from leaking into SQLite or LLM prompts.
6. **Guard the 5-tool / ~550-token MCP budget strictly:** Never bloat `hub mcp` with 30 Playwright-style tools or dump raw HTML inline.

---

## 3. 1-Afternoon Local Benchmark Plan (Phase 0)

Measure real Apple Silicon unified memory using Mach `ri_phys_footprint` (`proc_pid_rusage` / `/usr/bin/time -l` / `footprint -p <PID>`).

1. **Test 1 — Cold-Start & Teardown Hygiene:** Spawn each engine (`moli`, `chrome-headless-shell`) in a fresh `setpgid(0, 0)` group; measure median ms to CDP `/json/version` (target: <150 ms Tier 2, <400 ms Tier 4), idle/active `ri_phys_footprint`, and confirm `0` surviving children 200 ms after `SIGTERM` to `-pgid`.
2. **Test 2 — Static vs. SPA Hydration Recall (20 URLs):** Test 5 static docs, 5 Next.js/Remix SSR apps (`__NEXT_DATA__`), 5 client SPAs, and 5 Cloudflare-fronted dev blogs. Measure % resolved by Tier 1 (`wreq` + hydration JSON + `dom_smoothie` + `html-to-markdown`), median latency, and false-negative escalation rate.
3. **Test 3 — Localhost React/Tailwind UI Torture Suite (6 Cases):** Test (a) button obscured by `z-50` modal (must reject click), (b) `:hover` dropdown, (c) controlled input + file upload, (d) pointer drag-and-drop, (e) `setTimeout` + `<iframe>` mutation followed by `getBoundingClientRect()` (`moli#4942`), and (f) `console.error` + failed `fetch('/api/404')`.
4. **Test 4 — Pixel Screenshot Fidelity (SSIM):** Render 5 Tailwind pages at `1440x900` and `390x844`; compare `moli --layout` PNGs against `chrome-headless-shell` ground truth (target: >0.95 SSIM on Flexbox/Grid at <150 MB peak RAM).
5. **Test 5 — 4-Agent Concurrency & FD Soak Test:** 4 concurrent sessions × 20 navigations + 5 screenshots (80 navs, 20 screenshots). Verify macOS `memory_pressure` stays `Normal`, open FDs stay well below 1,024 across 60+ context teardowns, and average inspect payload stays under 1,200 tokens.