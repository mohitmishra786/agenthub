# Running the five local benchmarks

Run from the repository root. The [canonical plan](../docs/ROADMAP_AND_BENCHMARKS.md)
defines the exit gates. The executable is part of `hub-cli`.

```sh
cargo run -p hub-cli -- bench --mock
cargo run --release -p hub-cli --features wreq-impersonate -- bench --urls urls.txt
```

The first command launches loopback HTTP and WebSocket doubles. It exercises
the transport, process lifecycle, reporting, SSIM comparison and soak workload.
Mock browser responses are synthetic. Only a live run measures browser quality.
The live command requires an installed Moli binary. Without Chrome Headless
Shell, the report marks the Chrome start and the SSIM comparison as `skipped`.
See [browser setup](../docs/WEB.md).

Supply 20 URLs, one per line, grouped in fives as static docs, SSR apps,
client-rendered SPAs and protected blogs. Omitting the file selects synthetic
loopback hydration samples. Live requests contact those URLs. Keep credentials
out of the input. Run on a 16 GB Apple Silicon Mac and record a baseline
with Claude, Codex and Cargo running under typical load.

| Report field | What it records |
| --- | --- |
| `cold` | Median of three starts for each engine, idle and active process observations and surviving group members after teardown |
| `hydration` | Tier 1 successes, median latency and unresolved fraction of the first ten URLs |
| `interactions` | Overlay hit test, hover, controlled input and upload, drag, delayed iframe geometry, failed network call with console error |
| `fidelity` | Ten luma SSIM comparisons over 8×8 windows, five fixture layouts at two viewport sizes |
| `escalation` | Screenshots without a URL: of a DOM page, of the painted page and after the browser ended. Whether each one was rendered again |
| `soak` | Four concurrent callers sharing a browser slot, 80 navigations, 20 captures, approximate token size, observed FDs and idle teardown |

The local fixture includes React and prebuilt Tailwind utilities. It does not
require a JavaScript package manager. See [third-party notices](vendor/README.md).
Measurements use system commands where available. Missing macOS-only readings
appear as null. Interpret RSS separately from physical footprint. The benchmark
samples memory and descriptor counts, so it may miss brief peaks. Idle waiting
uses the configured Moli timeout, 90 seconds by default.

## Isolated binary verification

Run `python3 scripts/verify-artifact.py /absolute/path/to/hub` from the
repository root to exercise a candidate binary. The script supplies a fresh
private home, synthetic vendor inputs and temporary memcage roots. It validates
the generated plist, both startup hook formats and their project scope, the
default history cutoff, visibility of committed OpenCode WAL frames, packing and
vacuum. It never
loads a service or reads live vendor settings. Reported latency includes process
startup over 100 launches per mode after a warm-up. Compare optimized binaries
on the same host and distinguish these results from debug-build timings.

For mixed storage comparisons, use the same fixture bytes and a new private
home per run. Set `[logs]` with `backfill_days = 0` for the unlimited run.
Use a separate fresh home for the seven-day run. Record `hub stats` before
and after stopping the daemon so changes in WAL size are visible. Compare both
logical and allocated bytes and record the number of ingested records.
