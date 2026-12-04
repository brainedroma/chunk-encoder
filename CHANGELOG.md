# Changelog

## v0.70 (2026-12-04)

### New features
- **Resolution-aware Auto worker count (default).** Selecting "Auto" (now the default) picks the parallel-worker count from the video resolution and available CPU cores: HD sources cap at 6 workers, 4K/UHD sources at 4, scaling down with fewer cores. UI options are now Auto/1/2/3/4/6/8 and the CLI accepts `--workers auto`.
- **SVT-AV1 tuning flags.** `tune=0`, `enable-qm=1` and `qm-min=0` are now passed to libsvtav1 to disable the speed-oriented tune and enable the quality-masker path; existing user-supplied parameters are preserved.

### Improved behavior
- **Cancel preserves the Pending queue.** Cancelling a run moves the in-flight item back to `Pending` (instead of `Cancelled`) and keeps completed chunks, so the next start resumes from cache instead of re-encoding.
- **Auto-skip of existing outputs.** Starting a queue skips items whose output file already exists (non-trivial size) and whose per-job work directory is absent or clean; such items are marked `Done` and reported as "Skipped (already exists)".
- **Portable test suite.** Tests no longer require the dev fixture `G:\av1test\tA.mp4`: they honor `CHUNK_ENCODER_TEST_VIDEO` or generate a short 1920x1080@24fps clip on demand. Added unit tests for the Auto worker-count table, the SVT-AV1 parameter merge, and the queue auto-skip path.
