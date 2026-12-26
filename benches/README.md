# Local benchmarks for a 16 GB Apple Silicon Mac

This directory reserves space for the five tests in the
[benchmark plan](../docs/ROADMAP_AND_BENCHMARKS.md). The scaffold does not
run browsers or collect measurements.

1. Measure cold start, physical memory and process-group teardown.
2. Compare static and SPA hydration recall across 20 URLs.
3. Exercise six localhost React and Tailwind interaction cases.
4. Compare Moli layout screenshots with Chrome using SSIM.
5. Run four concurrent sessions and track file descriptors, memory pressure and inspect tokens.
