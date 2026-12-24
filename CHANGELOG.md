# Changelog

All entries below are reconstructed from git history (one release per commit, tags `v0.54`–`v1.0.0`).

## v1.1.0 (2026-12-24) — "Recycle It!"

The size-recovery release: the retry loop stops paying for marginal p5 gains and the overshoot probe reaches the warm-started high-CRF band, recovering the size the loop used to keep by habit — a measured ~17% less size on the Chuck re-runs at the same working point.

### Quality loop
- Marginal-gain discard: an attempt that buys at most 3.0 p5 points at a cost of 1.25x or more bytes is rejected in favour of the smallest earlier attempt that still passes acceptance. The comparison runs against every earlier attempt of the chunk, not just the previous one, so a cheap mid-retry winner is kept even when the last attempt only looks marginally worse than it. The report carries the ledger line "Best earlier attempt kept: N chunks, X MB saved". Measured on analog-origin, heavy-grain re-runs — the worst case for the encoder: 268-382 chunks discarded per episode, 102-204 MB saved each (~1-2% of total size). A later refinement (the mean guard, described under "Long spans" below) changes which earlier attempt is preferred when one of them already cleared the target.
- Upward-probe gate lifted from CRF 28 to 31: chunks whose warm start lands at 29-31 (attempt 0, at least 4000 kbps) now receive the overshoot probe as well. About 15 MB per episode for ~2 extra minutes.

### Target defaults
- Default target lowered to 91 (101 for the 2160p model variants): 92 was the model's nominal default, not the working point. At target 91 the loop behaves as a floor — the re-runs converge to mean 93.1-94.4 and p5 90.6-91.9 while aggregate size drops ~17% against the previous builds on the same sources.

### Final whole-file check: fixed 2-thread pool, decoder cap 1, native subsampling
- The check pool is **fixed at 2 threads** (`check_threads_for_mem` = min(cores, 2)): the memory-scaling experiment (3 GiB per thread, 16 GiB threshold) was measured end to end on the 16 GB VM and rejected — above 2 threads libvmaf's own internal memory dominates (peak 15.0 GiB at 4 threads against 0.9 GiB at 2), and the framesync queue between the two decoded streams only matters at 2 threads.
- The per-input decoder cap is **1 thread on both sides**: at cap 1 neither decoder outruns libvmaf's consumption, so the framesync queue of unpaired frames (raw 1080p10 YUV, ~6.2 MB per frame) stays at ~0 for any source codec (measured on h264, hevc 8- and 10-bit); at cap 2 the same queue added 6-10 GiB. `-filter_complex_threads` is 2.
- Subsampling happens inside libvmaf with `n_subsample=2` instead of a `select=` stage in front of the two-input filter: `select=` ahead of framesync lost backpressure on the fast side; `n_subsample` keeps the queue bounded. A bundled libvmaf that rejects `n_subsample` falls back to `select=`.
- The filter branches carry `setpts=N/TB` only (no scale/format stage): both sides already carry the target pixel format and even dimensions, and the extra scale copied every frame through an extra pool.
- Measured peak RSS of the check process (16 GB VM): cap 1/1 + 2t = 0.86-0.95 GiB in ~6-6.7 min with swap flat; cap 2/2 + 2t = 7.3-11.2 GiB; cap 2/2 + 4t = 15.0 GiB; matched-rate cap 4/3 + 4t = 14.99-15.07 GiB across three episodes; 6 threads OOMed on 12 GB.
- The diagnostic lines added during the investigation (`[CHECK] mem sample` every 20 s, the available/swap-free suffix on the `[CHECK]` line, `[PROC] ... peak RSS` from VmHWM) were removed before the release; `available_mem_gib` remains for the worker-pool memory cap.

### Logs: aligned columns and complete saved logs
- Per-chunk log lines go through a macro that right-aligns the chunk index in a 4-char field and zero-pads grain values to two digits: message columns line up vertically in the GUI console, the saved `.log` and the Copy buffer, where the column used to shift with the index digit count.
- The saved job log is flushed at setup and every 50 reference extractions: the 500-entry console ring no longer evicts the early lines before the first write, so the `.log` starts at the job's first line instead of mid-extraction.

### Reference extraction: lookback 10 s → 2 s
- The two-stage fast seek decoded `lookback + keyframe misalignment` seconds per chunk on top of the chunk itself; with a 10 s lookback against typical ~2 s chunks that was 5-7× redundant decode (and ~6× source re-reads). `DEFAULT_SEEK_LOOKBACK_S` is now 2.0: measured per-chunk extraction median 1.4 s → 0.8 s (−45%) over the 600 chunks common to both configurations, with zero exact-seek fallbacks — the safety net for containers whose keyframes/PTS misalign is unchanged.

### Workers and threads
- The resolution-aware auto resolution of the worker count is unchanged; what was tried and **removed** is a memory cap on the pool (`mem_limited` at a fixed GiB per worker): on the 8 GB validation VM the uncapped pool held through a full episode batch and a 109-minute dark, grain-heavy film with swap peaking at 2.0 GiB and no OOM, so the over-conservative cap was dropped instead of shipping it.
- The per-worker thread budget is raised (threads_per_worker clamped 1..8 instead of 1..3, vmaf_threads 1..8 instead of 1..4) and the auto ceiling moves from 6 to 8 (the `WORKER_OPTIONS` max): on big servers the extra cores are used by raising `threads_per_worker` rather than by spawning more workers. The existing `[SETUP] phys_cores=… workers=… threads_per_worker=… vmaf_threads=…` line reports the resolved values.

### Long spans: retry steps, p5 relief and the mean guard
- Spans over 60 s get their own retry mechanics: the adaptive table steps (up to -8) make a single attempt explode in size on multi-minute scenes (measured 58 → 89 MB in one step), so the step is interpolated from the measured mean deficit (~1.5 mean points per CRF point) and clamped to [2, 3] — the -2 floor because -1 buys too little mean per attempt on long spans — and p5-only failures (mean already at target) keep the adaptive step under the same bounds. On the validation film the long scenes that retried closed with the smaller steps, and the hardest scene finished at 74.9 MB with mean 91.14 where the previous rules kept 92 MB at mean 92.32.
- On spans over 60 s, once the mean has cleared the target the p5 floor relaxes to target - 6: a p5 that low on a multi-minute scene is distributed dark/grain content, not an isolated spike, and chasing it with deeper CRF steps costs more size than the frames it saves.
- The marginal-gain decision now prefers, among the earlier attempts, those whose mean already cleared the target (and that are cheaper than the rejected last attempt while staying within 3 p5 of it); only when no such attempt exists does the cheapest attempt satisfying the plain marginality test win. On the validation film this kept the mean-acceptable attempt (91.14 / 84.45) instead of letting the last attempt's +1.4 p5 for +23% bytes settle the chunk.

### Robustness and CLI
- The whole-file check retries once after a process-level failure (one episode lost its check to a glibc pthread fatal and the report silently omitted the line); with the pool now fixed at 2 threads the retry is a second attempt, not a downgrade. A check that fails both attempts is rendered as "Final whole-file check: FAILED (<reason>)" instead of vanishing.
- A relative `--output` no longer breaks the VMAF verify step: the measurement subprocess runs with the scratch directory as cwd, so both the single-file and batch branches now anchor the output to the launch directory up front.
- Adaptive retry weights the p5 gap at full value when the mean already sits at or above the target: the p5 gap IS the deficit when the mean is there (it stays halved only while the mean still lags). A p5-only failure previously undershot with the halved gap and burned 3-6 attempts per chunk (1408 extra attempts on the worst overnight episode). The 4-point step cap and the deep-CRF sweep this builds on are described in earlier releases.

### Console and queue
- Drag-reorder of queue rows requires a real drag: it activates only after the pointer moves 6 px or more from the press, and reorders only on a primary-button release over another row. A plain click — jitter included, e.g. over RDP — no longer moves rows.
- Queue adds of a single file no longer mirror the source's parent folder under the batch output directory: the output lands directly under the destination, while folder/batch adds keep the mirrored subfolder so series collections stay grouped. The placement is per item and persisted in `queue_state.json`, so entries already in a queue keep theirs.

### CI and tooling
- All GitHub Actions pinned to full commit SHAs (checkout v7, rust-toolchain at rust 1.100.0, rust-cache v2, cache v6, upload/download-artifact v7/v8); an HTTPS scheme guard runs before the bundled-ffmpeg downloads; `pip install` uses `--only-binary=:all:`.
- `make_manual.py` validates its output-directory argument (realpath + isdir) and a dead conditional was removed; `vendor/build_mvc_decoder.sh` uses `[[ ]]` tests.

### Validation on the 8 GB batch VM
- Test bench: Proxmox VM, AMD Ryzen with AVX-512, 11 threads visible to the app (`phys_cores=11`), 8 GB RAM, Debian 13 with XFCE desktop; sources and outputs over CIFS from TrueNAS; encoder libsvtav1 Balanced+ 10-bit, 3 workers, film grain auto.
- Validation scope on the sources: both test sources are already-encoded HEVC (H.265) rips at moderate-to-high bitrate — the film averages 8214 kbps (`Source avg bitrate` in the report) — not original-Blu-ray remuxes at tens of Mbps. The 8 GB result therefore does not claim coverage of very high bitrate sources; nothing in the memory curve is expected to change with source bitrate (the pressure comes from decoded frames and filter queues), but no run was made above ~10 Mbps.
- A full TV episode and a 109-minute film with dark scenes, heavy grain and 5-6 minute scene spans completed with the uncapped worker pool: swap peaked at 2.0 GiB and MemAvailable bottomed at 0.1 GiB during the final whole-file check, with no OOM, no crash and no stall — the only log gaps over 60 s in the whole film log are the three run boundaries.
- The job-level `[MEM] ram/swap` sampler that collected these numbers (every 20 s for the whole job) is temporary instrumentation and is removed before the release, like the check diagnostics above.

### Documentation
- Manuals, README excerpt and screenshots regenerated on the post-v1.0.0 fixes and the app's VMAF model.

## v1.0.0 (2026-12-19) — "Intersect"

The quality-loop release: the closed loop now recovers its own overshoot instead of keeping the extra bits, the warm-start offsets stop double-counting once the rolling average converges, and the console/queue/report gained the observability needed to run unattended batches.

### Quality loop (mainline configuration)
- Warm-start gate: the grain/dark warm-start offsets (sum of the two factors) are applied only while the job is in warm-up (`CrfHistory.total() < 10`). After that the rolling average already carries the grained and dark winners, and re-subtracting the offsets double-counted and collapsed the start (measured: CRF 20-22 where 26-27 was enough).
- Upward probe: a first attempt that overshoots the target by at least 3 mean points and 1.5 p5 points is re-encoded at CRF +5 (+6 on extreme overshoot) and promoted when the lighter encode still passes acceptance. This recovers the overshoot band that previously kept its extra bits; the report carries the ledger line "Upward probes: X run, Y promoted".
- High-mean acceptance band widened to target - 4.0: when the mean already exceeds the target by 2 points, the p5 threshold relaxes to target - 4.0 (mean surplus buys the p5 deficit), so end-credits and fade-to-black frames no longer force retries.
- Measured against the released v0.99.9 build on the same 1080p24 source (2205.9 MB input, 1152 scenes): v0.99.9 produced 1620.3 MB (0.73x) with mean 94.71 / p5 92.77 and whole-file 94.71 / 90.81, while the new configuration produces 1362.8 MB (0.62x) with mean 94.05 / p5 91.98 and whole-file 95.11 / 91.18 — about 16% less size, about 0.7 points less per-chunk mean, and a whole-file check about 0.4 points higher on both mean and p5.

### Scene detection and analysis
- Scene detection restored to a single full-source scdet pass: the segmented variant lost the cuts because with `-copyts` an output `-t` is an absolute pts cap (empty segments, 0 cuts). The fixed-interval fallback (12 s chunks) fires only when a long video shows 0 cuts even after the half-threshold retry.
- Reference-clip pre-extraction parallelized up to 4 threads instead of one ffmpeg at a time.
- The frame probe and the scdet pass now run as two concurrent processes instead of back-to-back: both are independent full-source decodes, so the pre-analysis of a full episode finishes noticeably sooner.
- Resume is keyed by source and target: a restarted job reuses the persisted scene plan even when the encoder, preset, grain or 10-bit settings changed (the workers apply those per chunk anyway); only a source or target change re-runs the analysis.

### Console, queue and report
- Every console line is prefixed with its local wall-clock time (HH:MM:SS.mmm) behind a persisted "Timestamps" checkbox; saved logs stay plain. "Hide cmds" now also recognizes ffmpeg/ffprobe executable paths containing spaces; "Hide procs" filters the process lifecycle lines.
- Queue items accumulate their elapsed time across resumes; the report's "Elapsed time" shows the cumulative figure for stopped-and-restarted jobs.
- Files re-added to the queue are deduplicated by name and size instead of silently doubling the list.
- The report's first line carries the generating version (`=== ChunkEncoder <version> Report ===`), so numbers from different builds can be told apart at a glance.
- The ETA uses a sliding window of the last 50 chunk durations: the median of the window blended with the overall mean, so one slow chunk no longer skews the remaining-time estimate. The queue ETA applies the same method to file durations.

### Target and per-file controls
- The per-file VMAF override in the Options popup is a continuous slider with the same
  model-dependent window as the global Target, replacing the fixed 11-step ladder: any value
  is selectable per file, and dragging exactly onto the global value clears the override
  (back to "follow global"). The ladder (`QUEUE_VMAF_LADDER` / `queue_vmaf_options`) is
  removed.
- The code default without `settings.json` is 92 — the v1.0.16 model default — instead of the
  old 94: loading a source no longer silently moves the target for users who never touched
  it.
- Both target sliders follow the model family: 90-110 for the 2160p variants (their score
  scale reaches ~110, default 102), 70-100 for the legacy v0.6.1 (saturates at 100), 80-100
  otherwise (default 92 centred). A stored target outside the window is clamped when the
  source changes.

### Robustness
- The whole-file check is capped at 4 threads: the subsampled libvmaf filter graph OOMs at 8.
- Stale `.av1_vmaftmp_*` scratch folders are swept at startup.
- Headless GUI tests fixed (epui textures delta without a rendering integration).

### Cleanup
- Internal reorganisation: the queue model and its persistence moved to `queue.rs`, the closed-loop quality rules (warm-start, probe, retry, acceptance) moved to `closed_loop.rs` — pure moves, no behaviour change.
- Dead code left by the configuration experiments removed: `combine_warm_offset`, the unused `suggested_vmaf` field and the inert lavfi/segmented-probe helpers.

## v0.99.9 (2026-12-17)

A correctness release: the whole-file quality check finally measures what it claims to, the deep CRF sweep respects how compressed the source already is, and test scratch leaves the system temp.

### Measurement correctness
- The libvmaf filter measurement (whole-file check and per-chunk verify) now pairs the two inputs by frame index (`setpts=N/TB` on both sides) instead of by pts. On joined or decoded MKVs the pts grid can be shifted or quantized (concat millisecond grid, 24000/1001 sources), so pts-based framesync matched wrong neighbours: the final whole-file check read mean ~61-65 / p5 0.00 on episodes whose per-chunk ledger said ~95. Verified on Chuck 1x05 (window 60-80 s): mean 61.2 paired by pts vs 97.7 paired by index, the index number matching the ledger. The y4m CLI path (HDR) was already order-based and is untouched.

### Source-aware CRF floor
- `analyze_source_compression` classifies a source by bits-per-pixel (< 0.065 heavily compressed, < 0.110 moderate, else generous) and caps the deep CRF sweep accordingly (14 / 12 / 8): on already-tight sources the CRF-8 sweep was buying size instead of quality. The bitrate is first scaled to its H.264-equivalent (HEVC/H.265 x1.35), so a good HEVC rip is not misread as mediocre. A warning appears in the log and in `--dry-run` when the requested VMAF target exceeds what a heavily compressed source can reward.

### Test hygiene
- Test scratch now lives in `target/test_scratch_<pid>` inside the project instead of the system temp directory (project rule: scratch on the job disk or in RAM, never the system SSD).

## v0.99.8 (2026-12-17)

A speed-and-polish release: fewer decodes per chunk, scratch files off the job disk, a measurement policy that matches what each ffmpeg build can actually do, and readable process logs.

### Measurement policy (SDR vs HDR)
- SDR measurements run entirely through the libvmaf built into the bundled ffmpeg (filter path, no CLI): faster and without y4m scratch, as since v0.99.7 for the whole-file check.
- HDR measurements (the hdr_vmaf v1.1.8 models) run through the external Netflix CLI, which is the only build whose libvmaf carries zimg. The HDR models declare an ICtCp 420 16-bit `conversion_target` inside the JSON; only libvmaf's own converter can produce it, and pre-converting with `zscale` was verified not to help (same "built without zimg support" error on a tagged HDR10 clip). SDR stays on the bundled filter, HDR on the CLI — each on the strongest available path.

### One decode per chunk for the dark/motion/noise probe
- The per-chunk probe now measures noise (SSIM against a Gaussian-blurred copy), luma (`signalstats` YAVG) and inter-frame motion (frame-difference YAVG) in a single ffmpeg decode: one sub-sampled stream split into three filter branches, each writing its series to a scratch file. Values are bit-identical to the previous two-pass probe.
- The dark-scene/motion warm-start reuses that same decode instead of scanning the reference clip a second time, so an encoded chunk costs one probe decode in total instead of two or three.

### Scratch files: RAM first, never the system temp
- The probe's scratch files go to `/dev/shm` on Linux when it exists and is writable (per-job subdirectory, removed after use; writability checked with a probe file), otherwise to the job's working directory next to the reference clip, and only as a last resort to the folder the program was launched from. The system temp directory is never used, per the project rule; on Windows the working directory is the effective destination.

### Observability
- `[PROC] pid=N start` lines now carry the spawned process's purpose when the call site knows it — e.g. "probing ref_435.mp4 (luma, motion, noise)", "encoding chunk_435_0.mp4 at crf 31", "measuring VMAF", "remuxing output" — via a one-shot per-thread label consumed by the process runner; unlabeled calls keep the plain line.
- A persisted "Hide procs" checkbox next to "Hide cmds" filters the `[PROC]` lifecycle lines (start/done/killed) off both the console view and the copy buffer.

## v0.99.7 (2026-12-16)

### Measurement & disk footprint
- The final whole-file check reads the joined output through the libvmaf built into the bundled ffmpeg instead of the external CLI: same named model (including the 4K `_2160` and HDR variants, all verified embedded in the bundled libvmaf), and no intermediate y4m copies — the ~135 GB/side (720p) to ~4.3 TB/side (2160p) y4m scratch is gone from both the SSD and the job disk.
- The grain-matched diagnostic measures only the drop regions reported by the whole-file check (up to three non-overlapping windows, ~60 s total) or a centered 60 s slice, and reports the plain score on the same windows ("Grain-matched check on <windows>: … (plain same windows: …)"), so the denoise-vs-normal comparison is apples-to-apples in seconds instead of 10-20 minutes at 99%.
- y4m temporaries for the remaining (per-chunk/windowed) CLI measurements go to /dev/shm when available, then to a hidden `.av1_vmaftmp_<pid>` directory next to the output (the job disk), never to the system SSD; the directory is removed with the check.

### Queue & remembered selection
- The remembered track selection is now persisted in settings.json together with its layout fingerprint and the languages of the kept tracks; items added after a restart — or restored from queue_state.json at startup — receive it automatically, re-derived by language when the track layout differs, logged as "[QUEUE] remembered track selection (by language) applied to …".
- Changing the selection in Options re-arms the still-unselected pending items immediately, without waiting for the next startup.

### Observability
- Every spawned child process logs "[PROC] pid=N start" and "[PROC] pid=N done rc=… Ns" (or killed/error with elapsed time) right after its command line, so the process churn visible in htop/btop can be read from the console and the saved log.

## v0.99.6 (2026-12-16)

A release centred on the queue: resumability that survives restarts and re-added batches,
track selections that stick across a whole series, and a final quality report that explains
instead of alarming.

### Queue & folder propagation
- Adding files to the queue with no source loaded now probes the first queued video and adopts it as the representative source (source card, target slider, per-model default target, e.g. 92 for 720p), instead of leaving the UI stale.
- The folder master's Options stay read-only while the master is Running, not only Pending.
- The folder master's track selection is inherited at encode time by items that have none, when the probed track layouts match (fingerprint check): closes the race where the background "Apply to folder" sync finished after Start and later episodes got remuxed with every track kept.
- The last track selection is now remembered in settings.json together with the fingerprint of the track layout it was made on. Items added afterwards — including after a restart or in a later batch of the same series — inherit it automatically when their layout matches ("[QUEUE] remembered track selection applied to …"); a different layout never receives wrong indices, so deselecting the same tracks once is enough for a whole season.

### Resume & caching
- state.json now carries the source mtime: same-size in-place edits invalidate the chunk cache; legacy states without mtime still match (mtime==0 tolerance).
- The scene plan is persisted in state.json: a matching resume skips the frame probe and scene detection ("[RESUME] scene plan recovered from state.json"), so restarting an interrupted job goes straight back to encoding.
- Dark scenes: a per-chunk luma/motion probe applies a -2/-4 CRF warm-start offset so near-black content starts closer to lossless and burns fewer retries.

### Report & diagnostics
- The final whole-file check reports the low-score frame distribution ("Low-score frames (<50): X% over N runs; worst run A-B s") and, when the p5 is below 60, a grain-matched denoise re-measurement ("Whole-file check (grain-matched denoise)") to separate synthesized-grain mismatch from real quality loss.
- The grain-matched diagnostic previously failed silently on models the bundled libvmaf cannot parse ("could not parse model config"): it now falls back to the default model and logs that it did, so the denoise line actually appears.
- When the whole-file p5 reads 15+ points below the per-chunk ledger, the report and the log carry a "Note:" line explaining the gap — isolated dark frames where synthesized grain mismatches the source — and confirming that the per-chunk ledger stays the quality gate.

### UI
- Bottom bar: Start becomes "Resume Queue" with a tooltip listing the skipped-chunk count when a resumable state exists; the grey "Stop" button pauses non-destructively (chunks, state and reference clips kept); the destructive "Cancel" moves to the right slot (where Open Output Folder used to be) and Open Output Folder is removed.
- Console lines carry a local-time HH:MM:SS.mmm prefix so phase and command durations can be read off two consecutive lines; a persisted "Timestamps" checkbox next to "Hide cmds" toggles them.

## v0.99.5 (2026-12-15)

### Fixes
- The "New version available" notice now shows only when the latest GitHub tag is actually newer than the running version: 0.99.4 used to announce "v0.99.4 available" on top of itself because the fetched tag was accepted without a comparison.

### Packaging & CI
- `package.ps1` gains `-Platform windows|linux` so each platform is packaged on its own runner; the automatic version bump now steps the patch component (0.99.4 -> 0.99.5) instead of the minor one, which turned 0.99.3 into 0.100.0.
- CI publishes releases: pushing a `v*` tag builds both zips on the GitHub runners after the test suites pass and creates the release with them via `GITHUB_TOKEN`, so the shipped zips are always the tested binaries.

## v0.99.4 (2026-12-15)

### Update notice
- The GUI checks the GitHub releases API once at startup; when a newer tag exists, a centred orange text link appears in the bottom bar (between Reset and Open Output Folder), highlighted on hover, and opens the releases page in the browser. No self-update: download and install stay manual.

### Audit fixes (security & robustness)
- `embed::find_in_path` split `PATH` on the Windows main separator, so the system-ffmpeg fallback never resolved on Windows; it now uses `std::env::split_paths`.
- The single-file and queue worker threads are panic-contained (`catch_unwind`): a panic no longer leaves the busy flag stuck true or poisons the shared mutexes (which made every later GUI frame panic too).
- VMAF CLI y4m/json temp artifacts are PID-unique: two concurrent ChunkEncoder processes no longer stomp on each other's measurement files.
- Blu-ray extraction zero-length check: `!len > 0` parsed as a bitwise NOT of the u64 and worked only by accident via the second clause; now an explicit comparison.
- Persist failures (state.json, whole_state.json, settings.json, queue_state.json) and the source fps-probe fallback in the remux now log instead of being swallowed.

### Audit follow-ups
- `get_video_packets` replaces the ffprobe json value tree with csv line parsing: hundreds of MB of small allocations on multi-hour 4K sources become a few MB.
- A reference clip is reused only when its decoded frame count equals the chunk's range; references truncated by a Cancel are re-extracted (exact-seek fallback) instead of burning the retry loop on misaligned scores.
- Removed the never-read `EngineResult.scene_crf` and `PassRecord/passes`; `Encoder.desc` is surfaced in the encoder combo tooltip instead of carrying `#[allow(dead_code)]`.

### CI
- New Linux test job (FFmpeg-Builds `linux64-gpl` static tarball into `vendor/`): the Linux zip is now built and tested on every push, not only locally via WSL.

### Linux packaging
- The Linux zip ships `chunk-encoder.desktop`, `icon.png` and `install-linux.sh`: running `sh install-linux.sh` from the extracted folder (optional) registers ChunkEncoder in the system application menu with its icon under `~/.local/share/` only. An ELF carries no icon resource of its own, so the launcher entry is the supported way to get the icon in the desktop/menu; the binary and its in-window/taskbar icon work without the script.
- `uninstall-linux.sh` removes the entry and icon again (idempotent, no sudo); `install-linux.sh` now warns when the previous entry pointed at a folder that no longer exists, so upgrading by extracting a new version and re-running install repoints the launcher cleanly.

## v0.99.3 (2026-12-14)

### Quality measurement: Netflix VMAF CLI v3.2.1 with external models
- Chunk verification now runs through the bundled **Netflix VMAF CLI v3.2.1** (`bin/vmaf.exe` on Windows, `bin/vmaf` on Linux) with the model files shipped as external JSON in `bin/models/` (v1.0.16 family from the v3.2.1 tag; `hdr_vmaf_v1.1.8` from master, since the v3.2.1 tag does not ship them). The ffmpeg libvmaf filter remains the fallback when the CLI is missing.
- HDR sources (PQ/HLG) are measured with the v1.1.8 HDR models; the CLI needs no explicit colorimetry flags, removing the zimg limitation of the bundled libvmaf.
- `build.rs` and `package.ps1` stage the CLI and the models next to the executable and into both release zips.

### Per-model default targets and wider target range
- With the Auto metric the default target is **92** for the v1.0.16 models and **102** for the 2160p variants (their score scale reaches ~110); it applies only until the user moves the target slider, after which the saved value wins.
- The target slider and its per-item override now span **70–110** instead of 70–99.

### Target row usability
- The target row stays disabled until a source is probed or an explicit metric is picked; with no source it shows the VMAF scale (it used to fall into the XPSNR dB scale because an absent source probes as 0 lines).
- The XPSNR dB write-back tolerates egui's 0.1-step rounding, so an idle slider no longer drifts the target (the 93.9-instead-of-92 artifact) nor marks it user-customized.

### Closed-loop retry
- The deep CRF sweep (down to CRF 8) triggers on a missing bitrate floor **or** on insufficient quality, and the adaptive retry step is capped at 4 points so the sweep samples the middle of the CRF range within the retry budget.

### Join/remux timestamp precision
- The concat demuxer quantizes timestamps to whole milliseconds; the remux now re-stamps the video onto the exact source-rate grid (`setts` bitstream filter), so whole-file measurements and players agree with the per-chunk scores again.
- Second timestamp fix: on MP4-family outputs with an audio track, `-avoid_negative_ts make_zero` shifted the video track by the B-frame composition offset (first video pts landed at ~0.044 s instead of 0, 44 ms out of sync with audio), and the VMAF CLI's y4m conversion used the default CFR vsync, duplicating the first frame so every frame was compared against the previous source frame — the whole-file check read 21.73 against a per-chunk 96.87. `make_zero` is now MKV/WebM-only and the y4m conversions use `-fps_mode passthrough`; verified end-to-end: whole-file 96.87 == per-chunk aggregate, video and audio both start at 0.000000.

### Final whole-file check
- After a successful run the joined output is re-measured once against the source with the same model as the chunks: a green `[VMAF] final whole-file check vs source: mean=… p5=…` log line and `Model used` / `Final whole-file check` report lines. A join artifact can no longer slip through unnoticed.
- An always-visible green `[VMAF] using model version=…` line announces the model that will judge the chunks and the final check.
- The queue's "Hide cmds" filter also hides the VMAF CLI command lines; the green `[VMAF]` lines are never hidden by it.

### Metric labels
- The `[DONE]` summary now shows the exact VMAF model used for the file (e.g. `| vmaf_v1.0.16_3d0h mean=98.20 |`); the backend name is `vmaf` (queue rows, report) since the engine is the bundled VMAF CLI with external models, not necessarily libvmaf; the startup line no longer prints `(libvmaf)` — the green model line already announces the engine.

### Licensing
- The bundled Netflix VMAF CLI and its model files are **BSD-2-Clause-Patent** (Copyright 2020 Netflix): `LICENSE-VMAF.txt` ships in both release zips next to the other license files, and `THIRD_PARTY_LICENSES.md` gained a section covering CLI v3.2.1, the `bin/models/` JSONs and their origins.

### Documentation
- README and both manual languages document the VMAF model matrix per source type (SD/HD/UHD/HDR, frame-rate classes, default targets) and the measurement engine.

## v0.99.2 (2026-12-14)

### Queue toolbar: grouping, "+ Queue", alignment
- The queue toolbar groups its commands into four families divided by thin vertical separators: **add** (Add Files… / Add Folder… / + Queue), **destination** (Output Dir… / ✕ / path / Open Dest), **output options** (Add .av1 suffix / Stop after current file) and **queue management** (Clear Completed / Clear All).
- New **"+ Queue"** button moves the loaded source (file or Blu-ray folder) into the batch queue carrying its track selection and the chosen BD playlist, then clears the source bar for the next pick.
- Open Dest now follows the path label (set → clear → read → act); the path label is a fixed-width, vertically centred slot with the full text on hover; the clear (✕) button is a drawn cross centred on the button rect, aligned with the toolbar row height.

### CLI: track & attachment filtering
- New flags **--langs <CODES>**, **--no-chapters** and **--no-attachments** mirror the GUI track filter for headless runs; **--dry-run** prints the effective "Track filter" line before encoding.

### Queue completion summary
- When a complete, non-cancelled run finishes with at least one success, the app logs and shows an aggregate line: `[QUEUE DONE] <ok>/<tot> succeeded | <in> -> <out> (<pct>% of source) | Elapsed: <dur>`.

### Per-item Blu-ray playlist
- Queue items can carry their own BD playlist override (persisted in queue_state.json); "+ Queue" carries the source bar's selection over. The engine honours the per-item override and falls back to the session selection.

### Screenshots
- The screenshot capture now grabs exactly the client area (no title bar, no border strips): verified on Windows 10 21H2 LTSC, 100% scaling (window 1346x659, client 1330x620, client origin 8,31).

## v0.99.1 (2026-12-13)

A usability and interface-cleanup release: the batch queue becomes folder-aware, drag-reorderable and self-explanatory, while the options UI gets tighter and the reports more transparent.

### Queue: folder-aware operations ("Apply to folder")
- **One item can command its whole source folder.** A single "Apply to folder" checkbox (bottom-right of the item's Options window) turns it into the folder's master: its encoding overrides (Format, Preset, Film grain, Audio, 3D, VMAF target) and its track selection propagate to every pending item from the same folder. Track selection only propagates to items whose probed track layout matches (stream fingerprint); mismatched items are skipped and the console reports how many were applied vs skipped. Unchecking releases the folder; items keep their last values.
- While a folder is mastered, the other items' Options buttons are read-only (the tooltip names the master); the master's button is highlighted so the group's owner is obvious.

### Queue: drag & drop reorder
- Rows reorder by dragging (press anywhere on a row except its buttons). An orange insertion line shows exactly where the row will land and the dragged row carries the highlight; the order is persisted and drives the worker.

### Queue: status, focus and feedback
- **Failed items sink to the bottom** of the queue and carry a **Retry** button: one click re-queues them as Pending (keeping their overrides) so options can be adjusted before trying again.
- The running row shows **its own percentage and ETA** instead of only the global bar.
- The running row is force-centred **only while the queue stays idle for 60 s**, so the list can be scrolled or reordered during an encode and the view re-follows automatically once you stop.
- The window **title flashes a completion summary** ("queue completed: N ok / M failed") when the last item settles.
- The Options window **opens next to the button** that opened it instead of top-left over the queue.
- "Reset to defaults" moved into the Options footer row (next to Close and "Apply to folder", separated by a gap): it resets the whole item, so it belongs with the other item-level actions, not buried at the end of the Streams list.
- Polish: no text selection while dragging, optically centred delete/grip glyphs, uniform combo widths in the Options popup.

### Options: per-item VMAF moved inside
- The per-row VMAF dropdown became a **"VMAF" row in Options → Encoding defaults** (right after Format), part of the section covered by "Apply to folder". The queue rows stay clean.

### Dialogs and outputs
- File/folder dialogs **reopen in the last folder used**.
- With a batch output directory, **each source folder writes under `<base>/<source folder name>`**, so series stay separate automatically.

### Reports, CI and manual
- The report gains a **retry-reason breakdown** per failed attempt (`quality`, `bitrate-floor`, `p5`), so retry tuning can be driven by data.
- CI actions bumped to Node-24 targets (`actions/checkout` v7, `actions/cache` v6); the Node-20 deprecation warning is gone.
- Manual: Blu-ray playlist selection documented as richness-based with resolved track languages (v0.99 follow-up), plus **bitrate-floor guidance for low-resolution/low-quality sources** — the default VMAF model rescales small sources to 1080p before comparing and scores optimistically on them, so the floor is the safety net there.

## v0.99 (2026-12-13)

### Blu-ray: selection by track richness + real track selection (2026-12-13)

- **Auto picks the movie by track richness, not by duration.** The old heuristic ("longest
  playlist = main movie") selects the background loop on discs that carry one (e.g. a 4h33m
  menu loop over a 2h25m movie). The playlist with the most audio+subtitle tracks among the
  long candidates (≥ 10 min) is now selected instead; ties break to the longest, then the
  lowest number. Verified on a real UHD disc: auto moved from the 1-audio/0-subtitle
  background loop (00020) to the 7-audio/14-subtitle movie (00800).
- **Playlist dropdown reordered:** likely feature candidates are listed on top annotated with
  their track counts (`★ 00800 — 2h25m02s — 7A/14S`), the rest below in numeric order.
  Dual-cut discs (theatrical + extended) show both versions at the top.
- **Track selection works for BD folders:** the selected playlist's internal streams are
  listed through the `bluray:` protocol, so GLOBAL ENGINE → Tracks (and the quick language
  toggles) reflect the chosen playlist's real audio/subtitle tracks. Switching the playlist
  in the dropdown re-probes the track list.
- **BD track languages resolve.** The `bluray:` demuxer reports no per-stream language, so the
  Tracks menu showed every track as `(und)`. Languages are now read from the playlist's CLIPINF
  (.clpi) STN tables and matched to each stream by its MPEG-TS id (a TrueHD track and its
  bundled AC-3 core correctly share one language). On a real disc the audio resolves to
  `eng/eng/eng/eng/fra/fra/tha` and the subtitles to `eng/eng/zho/.../kor/spa/tha/...` instead
  of all `(und)`.
- **The extracted MKV carries the languages.** BD extraction now writes the resolved per-stream
  languages into the working MKV (`-metadata:s:a/<n> language=…`), so the final output keeps them
  (players label the tracks) and the encode-time language filter sees real languages instead of
  `(und)`. `norm_lang` canonicalises the ISO-639-2/B codes the Matroska muxer writes (`fre`,
  `chi`, `ger`, `dut`) to their 639-2/T forms (`fra`, `zho`, `deu`, `nld`) so a language filter
  matches regardless of which form a tag uses.
- CLI `--dry-run` reports the same auto-selection ("auto (richest)") and now also dumps the
  resolved BD audio/subtitle tracks with their languages; `--bd-playlist` override unchanged.

## v0.98 (2026-12-12)

### Added
- **Control panel split into GLOBAL ENGINE and FILE DEFAULTS cards.** Session-wide settings (Encoder, parallel Workers, quality Metric, 10-bit) live in the GLOBAL ENGINE card; the per-output defaults (Format, Target quality + Min bitrate, Tracks, Film grain, Preset, Audio, 3D Mode) live in the FILE DEFAULTS card, laid out as aligned grid columns with equal heights.
- **Persistent per-item Options window.** Every pending queue row has an "Options…" button ("Options*" when the item carries overrides) that opens a window with per-file Format / Preset / Film grain / Audio / 3D overrides plus that file's real stream list; unlike a dropdown it stays open while you change settings and closes via Close, the window × or Esc. Overrides persist in `queue_state.json` and a Format change recomputes the output extension immediately.
- **Real stream selection (new `src/tracks.rs`).** Audio/subtitle streams are labelled with index, language, codec, channels and title (`#1 [ita] dts 6ch — Italiano`); external `.srt`/`.ass`/audio sidecars are listed alongside; Chapters and MKV Attachments flags; per-language filtering across a batch queue (unchecking a language drops "Keep all tracks" while keeping the rest checked). Selections persist in `settings.json` (`track_filter`) and `queue_state.json`.
- **`crash.log` diagnostics.** Panics append the message, code location and backtrace to `crash.log` next to the executable, in both GUI and headless runs.
- **Screenshot regeneration hook.** `CHUNKENCODER_SHOT=<name>` seeds a deterministic demo state, waits for the lazy probes to settle and captures the window to `assets/screenshot-<name>.png` (Windows; BitBlt + GetDIBits, no new runtime dependencies).

### Changed
- Queue rows show the effective per-item VMAF target and the "Options…" button; completed rows report the quality summary as `VMAF=<mean> p5=<p5>`.
- README screenshots and the IT/EN manuals are refreshed for the new UI (manuals regenerate as v0.98); CI workflow (`.github/workflows/ci.yml`) runs the test suite on Windows with a pinned FFmpeg-Builds static ffmpeg.

## v0.97 (2026-12-10)

### Added
- **Blu-ray folder (`BDMV`) source support — 2D and 3D MVC (new `src/bluray.rs`).** Point ChunkEncoder at a Blu-ray folder rip (a directory containing `BDMV/index.bdmv`, or the `BDMV` folder itself) and the whole pipeline runs on the disc's main movie: the selected playlist is extracted once with the bundled ffmpeg's libbluray protocol (`-playlist <N> -i "bluray:<root>" -map 0 -c copy`) into a working MKV next to the output, and the existing closed-loop AV1 pipeline (probe → scene analysis → chunk extraction → per-chunk verification → remux) encodes from it unchanged. Playlists are enumerated by parsing `BDMV/PLAYLIST/*.mpls` directly (libbluray-compatible parser: PlayItem In/Out spans in 45 kHz ticks, PlayListMark chapter entries); the **longest playlist is selected by default** (the main feature, matching ffmpeg's own title selection), with the playlist table and the selection logged as `[BD]` lines. Chapter markers from the playlist's PlayListMark entries are carried into the output through an ffmetadata chapters file mapped at remux time, and audio/subtitle streams are preserved by the working-file remux.
- **3D MVC Blu-ray routing.** A disc carrying SSIF dependent-view streams (`BDMV/STREAM/*.ssif`) is detected as 3D and routed through the existing MVC pipeline (vendor decoder → Full-SBS/Full-TAB stacking), exactly like MakeMKV 3D rips; when 3D Mode is not Off the SSIF presence alone forces the MVC path (libbluray may expose only the base view, in which case the stacker falls back to duplicating the decoded view with a log note).
- **GUI: "BD Folder…" button + playlist selector.** A new `BD Folder…` button next to the source `Browse...` opens a folder picker that validates the BDMV structure; a compact `BD playlist` dropdown then lists every playlist (`00888 — 5m20s`, with a `3D disc (SSIF)` tag) and lets you pin one instead of the auto/longest selection. Blu-ray folders are also recognized on **drag-and-drop** (single drop into an empty queue becomes the source; otherwise queued) and by **Add Folder…** / recursive scans — a BD folder is queued as a single title, never as its raw `.m2ts` fragments. External `.srt`/audio discovery for BD sources covers files placed **inside the root folder or beside it**, matched against the root's name; the auto-named output uses the root folder's name (`Movie_Name/` → `Movie_Name.av1.mkv`).
- **CLI: BD directories + `--bd-playlist <N|auto>`.** A directory input that is a BD folder is encoded as a single Blu-ray title (no recursive `.m2ts` scan); `--bd-playlist` pins the playlist number (or `auto` for the default longest). `--dry-run` reports the BD root (2D/3D), the full playlist table with the resolved selection, the stream probe through the `bluray:` URL, external tracks and a disk estimate based on the playlist's clip sizes.
- **Short-playlist fallback.** Playlists below libbluray's 180 s title floor (bonus features, trailers) are extracted directly from their `BDMV/STREAM/*.m2ts` clips (`-ss <in> -t <dur>` per PlayItem + concat demuxer), so every playlist on the disc is encodable.

### Changed
- **Bundled FFmpeg build refreshed to `N-129876-gaf226e2171` (2026-12-11 auto-build)**, replacing `N-129000-g64f6bcffaf` (2026-11-17). The new static GPL build (same component set: SVT-AV1, libvmaf, libbluray, x264/x265, dav1d, libaom, …) was validated with the full test suite (141 tests: probing, scene analysis, closed-loop SVT-AV1+VMAF encodes, `bluray:` BD extraction, remux) and an end-to-end CLI encode before bundling.

### Fixed
- **`probe_stream_info` never reported audio/subtitle codecs.** The ffprobe invocation requested `stream=codec_name,width,height,…` without `codec_type`, so the JSON carried no type field and `audio_codecs`/`subtitle_codecs` were always empty — the MP4/M4V compatibility warning could never fire from a real probe. `codec_type` is now requested, making the source-card warning and the engine's MP4 check work as designed.

### Tests
- New `bluray` module tests: `detect_bluray_root` (root folder / `BDMV` subfolder / case-insensitive / non-BD directory / file), the MPLS parser (duration, clips, chapter marks, garbage rejection), `list_playlists` numbering/sorting, `select_playlist` (longest, explicit override, unknown override, deterministic tie-break), `input_args`/`extraction_args` construction (`-playlist N`, `bluray:` URL, `-map 0`, `-map_chapters 1`), the chapters ffmetadata writer (verified format, dedup, out-of-range clamping), `discover_bd_extras` (inside + beside the root), `playlist_size_bytes`, and a full end-to-end extraction on a synthetic two-playlist disc built in-test (auto-select → 200 s working MKV with h264+ac3 and 3 chapters; `--bd-playlist`-style override → the 185 s bonus; unknown number → clear error). New `main` tests: BD-root output stem naming, `expand_drop_paths`/`collect_videos` queueing a BD folder as a single title, and `--bd-playlist` flag recognition/parsing.

### Docs
- Both user manuals (IT/EN): new "Blu-ray folder (BDMV)" section covering folder detection, playlist selection (auto/longest vs pinned), 3D MVC discs, chapters, external tracks inside/beside the root, the CLI flags and the `--dry-run` BD report; PDFs regenerated for v0.97.

## v0.96 (2026-12-10)

### Fixed
- **Compact `Encoder` dropdown.** The 320 px dropdown introduced with the availability markers pushed `Audio`/`Workers` off the right edge of the `OUTPUT & PERFORMANCE` card; the closed button is now forced to a strict `135.0` pt (`.width(135.0)` + `wrap_mode(Truncate)`, verified by a layout-bounds unit test even with the longest `(not detected)` label selected), and the software labels were shortened to `SVT-AV1 (SW)`, `RaV1e (SW)`, `AOM AV1 (SW)` so the selected entry never truncates. The open popup still shows the full greyed-out `(not detected)` labels (egui renders menu labels with wrap Extend), and the hover tooltip now always carries the full label of the selected encoder.
- **No bundled `settings.json` in the release zips.** The packaged copy had drifted from the code defaults (it shipped `preset_idx = 2` / Balanced while the default is `DEFAULT_PRESET_IDX = 3` / Balanced+, and lacked the newer keys). With the file absent the app falls back to the exact code defaults and writes its own `settings.json` next to the executable on the first settings change, so the zip no longer ships a stale template.
- **Windowless startup probes + background initialisation.** The 1-frame encoder probes now spawn with `CREATE_NO_WINDOW` on Windows (no stray console windows), and the whole startup probe sweep (encoder availability + quality-metric detection) runs on a background thread: the window opens immediately and the `[ENCODERS]` / `Detected quality metric` lines land cleanly inside the GUI log panel (`poll_startup_probes` each frame; the headless CLI blocks once with `wait_startup_probes`).
- **Hardware encoder availability detection.** `ffmpeg -encoders` lists every wrapper compiled into the build (`av1_nvenc`, `av1_qsv`, `av1_amf`, `av1_d3d12va`, `av1_mf`, `av1_vulkan`, …) even when the system lacks the matching GPU or driver, so the v0.95 dropdown markers could still show a broken GPU encoder as available. `config::detect_available` now verifies every candidate with a fast **parallel 1-frame null-sink test encode** (`-f lavfi color=black:s=128x128:d=0.04 -frames:v 1 -c:v <id> -f null -`, 3 s timeout): encoders that fail or hang are reported unavailable, and the GUI dropdown shows them greyed-out with the `(not detected)` suffix.
- **Color-coded startup encoder log.** The per-encoder orange warning lines are replaced by a clean two-line summary: the working encoders in **green** (`[ENCODERS] Available: SVT-AV1 (libsvtav1), RaV1e (librav1e), …`) and the unavailable ones on a single **muted gray** line (`[ENCODERS] Not available on this system: NVENC, QSV, …`). An orange warning remains only when the saved `encoder_idx` in `settings.json` is unavailable and the job falls back (`config::default_encoder`).

### Added
- **Per-item target VMAF in the batch queue.** Every queue row now carries a compact VMAF selector: `Global (N)` follows the Target quality setting, or a dedicated value from an 80–99 ladder can be pinned for that file only — movies at VMAF 95 and TV episodes at 90 in the same batch. The override lives on `QueueItem`, persists in `queue_state.json` (`target_quality` key, absent = global), is displayed as the row's effective target, and is what `run_queue_worker` passes to the engine — so the per-file `<name>_report.txt` records the effective target.
- **CLI `--dry-run` inspection mode.** `chunk-encoder --cli --dry-run -i <file…>` runs the full inspection chain without encoding: ffprobe source probe, 3D SBS/TAB detection, MVC detection, external `.srt`/audio discovery, encoder availability (with the fallback name when the selection is unavailable) and the disk pre-flight — printing a per-file summary block (resolved output path, container, encoder/preset, target VMAF, audio handling, source info, 3D/MVC, external tracks, disk verdict) and exiting `0`. Documented in the CLI help and both manuals.
- **External audio preview badge in the GUI.** Alongside the existing external `.srt` preview line on the source card, detected external audio files are listed as `N external audio detected: Italiano (ac3), English (dts) — will be muxed into the output` (green), using the same discovery the remux runs.

### Tests
- New `config` tests: `detect_available` against the bundled build (libsvtav1 detected, no stray names, green `[ENCODERS] Available:` summary logged, no per-encoder warning lines) and `probe_encoder_runs` accepting a working encoder / rejecting a bogus id, plus `encoder_availability_summary` formatting and `software_encoder_labels_use_the_short_sw_suffix`. New `main` tests: `queue_vmaf_options` ladder + `effective_target` override precedence, `queue_state.json` roundtrip preserving the override, `encoder_entry_label` `(not detected)` formatting, `audio_preview_label` lowercased extensions, `--dry-run` flag parsing/`is_cli_flag`, an end-to-end `dry_run_plan` on a junk source with sidecar `.srt`/`.dts` files (graceful probe-failure degradation), `encoder_summary_lines_render_green_and_muted_gray` console colors, and `encoder_combo_is_strictly_135px_and_audio_fits_the_card` layout bounds.

### Docs
- Both user manuals (IT/EN): the encoder availability entry now documents the 1-frame probe, the batch-queue section gains a "Target VMAF per item / Per-item target VMAF" entry, the CLI options list `--dry-run`, and the external-audio entry mentions the source-card preview; PDFs regenerated for v0.96.

## v0.95 (2026-12-10)

### Added
- **In-job disk monitoring with automatic pause.** The v0.94 pre-flight check only guards the start of a job, but the work dir keeps growing during a chunked run (lossless references + chunk files). The chunk loop now calls `disk::wait_for_space_if_low` before starting every new chunk: while the output filesystem is below **1 GB free or 5% of its total capacity** the job pauses (logging `[DISK] low disk space … — pausing`), polls every 5 s, and resumes automatically with a `[DISK] space restored … — resuming` note once space is freed. Cancel stays responsive during the pause (100 ms polling steps). New `disk::space_info` (free + total via `GetDiskFreeSpaceExW` / `statvfs`) and `disk::low_space` predicate.
- **Encoder availability in the dropdown.** At startup the app detects which catalogued encoders the bundled ffmpeg actually supports (`config::detect_available`); the Encoder menu marks missing entries greyed-out with a `(not detected)` suffix, and when the selected encoder is unavailable an amber warning names the fallback the job will use (`config::default_encoder`) — the runtime fallback is no longer silent.
- **Backtrace in `crash.log`.** The existing panic hook (which writes the panic payload and location next to the executable so GUI crashes stop silently) now also captures `std::backtrace::Backtrace::force_capture()`, so crashes are diagnosable regardless of `RUST_BACKTRACE`. The entry builder is extracted as a testable `crash_entry` helper.

### Tests
- New `disk` tests: low-space threshold boundary cases (absolute 1 GB floor strict, 5% relative floor, unknown total), `space_info` free/total sanity, and the non-blocking fast path of `wait_for_space_if_low`. New `main` tests: `crash_entry` formatting (timestamp, payload, location placeholder, thread name) and an end-to-end panic-hook test asserting payload + backtrace reach `crash.log`.

### Docs
- Both user manuals (IT/EN): new "Rilevamento disponibilità / Availability detection" entry under the encoders section and a new "Controllo dello spazio su disco / Disk space check" entry in the workflow section; PDFs regenerated for v0.95.

## v0.94 (2026-12-10)

### Added
- **WebM now carries external subtitles as WebVTT.** `subtitle_codec_for_container("webm")` returns `webvtt` instead of skipping: external `.srt` files next to the source are converted to WebVTT (the codec the Matroska-based WebM muxer accepts) with full `language`/`title` metadata, per-stream `-c:N webvtt` encoding. Containers without a text-subtitle codec (e.g. AVI) still skip them with an info log. Verified end-to-end: a WebM output of an 8 s source with `smoke.it.srt` carries `av1 + opus + webvtt(ita/Italiano)`.
- **Pre-flight disk-space check (new `src/disk.rs`).** Before every job the engine queries the free space on the output filesystem (Windows `GetDiskFreeSpaceExW` / Unix `statvfs`, no extra crates) and compares it against an estimate of 2× the input size plus 256 MB headroom (the work dir keeps ~3× the expected output at peak: chunk files + combined intermediate + final output). Insufficient space fails the job early with a clear `[DISK]` error instead of dying half-way on a full disk; the passing check is logged as `[DISK] pre-flight OK`.
- **External .srt preview in the source card.** The subtitle discovery the remux uses now runs when the source path changes and the GUI shows a line under the Source field — `N external .srt detected: Italiano, English (SDH) — will be muxed into the output` (green), or the skip warning in amber when the selected container cannot carry them — before the job is launched.
- **Atomic writes for `settings.json` and `queue_state.json`.** Both are serialized into a `.json.tmp` sibling and renamed over the target (with a direct-write fallback), so a crash mid-write can no longer leave a corrupted configuration or queue behind.

### Tests
- New `disk` unit tests (free-space query resolves through missing ancestors, `estimate_needed` scaling/saturation, `human_size` units). The container-codec test now expects `webvtt` for WebM, and a remux argument test asserts the per-stream `-c:N webvtt` conversion plus language/title metadata for WebM outputs.

### Docs
- Both user manuals (IT/EN): the external-.srt entry now documents the WebVTT conversion for WebM and the source-card preview; PDFs regenerated for v0.94.

## v0.93 (2026-12-10)

### Added
- **Automatic external audio track discovery and muxing.** New module `src/external_audio.rs` mirrors the external `.srt` subtitle workflow: audio files next to the source are auto-discovered by exact stem match (`Movie.mka`) or language/tag suffix match (`Movie.it.ac3`, `Movie.eng.dts`, `Movie.it.commentary.aac`) across the extensions `mka, ac3, eac3, dts, dtshd, aac, m4a, opus, ogg, flac, mp3, wav`, case-insensitively and sorted deterministically; the source file itself and unrelated audio files are ignored. Suffix tags are parsed with the same ISO-639-2 mapping as the subtitles (`it`→`ita`, `en`→`eng`, …; unknown → `und`) into a clean stream title (`"Italiano"`, `"English"`, `"Italiano (Commentary)"`), attached as `language`/`title` metadata on the output audio streams.
- **Container/codec-aware muxing with fallback.** During the final remux each external audio file is passed as an extra `-i` input and mapped right after the embedded audio streams, honouring the Audio setting and the output container: **Copy** keeps compatible codecs (`aac`, `ac3`, `eac3`, `flac`, `opus`, `mp3`) in MKV, transcodes MP4-incompatible codecs (DTS/DTS-HD, raw PCM, …) to AAC for MP4/M4V via per-stream `-c:a:N aac`, and transcodes every external track to `libopus` 128k for WebM; **Opus 128k/96k** re-encodes embedded and external tracks alike with the global `-c:a opus -b:a`. The gradual remux fallback chain is preserved: a malformed/unreadable external audio file is attached only to the richest attempt, so it never fails the overall job. Discovered tracks are logged as `[AUDIO] external audio: …` and listed in the new `External Audio` section of `<name>_report.txt`.

### Changed
- **Versioned PDF manuals.** `make_manual.py` now writes `ChunkEncoder_Manual_v<VER>_IT.pdf` / `ChunkEncoder_Manual_v<VER>_EN.pdf` with the version read dynamically from `Cargo.toml` (cover `Version 0.93` / `Versione 0.93`, footers `ChunkEncoder v0.93 — N`) and removes stale older-version PDFs automatically; `package.ps1` bundles the versioned manuals into both release archives. Section 3 (*Join & remux* / *Giunzione e remux*) documents the external-audio auto-muxing, and the Report entry lists the new section.

### Tests
- New `external_audio` unit tests: discovery of exact and tagged files (`.mka`, `.it.ac3`, `.eng.dts`, `.it.commentary.aac`) with ignoring of unrelated files and of the source itself, language extraction and title generation, MP4 copy-safe codec classification, and remux argument generation across Copy/Opus and mkv/mp4/webm (including embedded-audio index shifts). A `chunk_encode` remux test asserts the extra inputs, metadata and per-container transcoding; the report test covers the `External Audio` section.

## v0.92 (2026-12-10)

### Added
- **Blu-ray 3D (H.264 MVC) support via a bundled `vendor/` decoder.** New module `src/mvc.rs` detects multiview sources at the probe stage — H.264 with the `Stereo High` / `Multiview High` profile (MakeMKV/BD 3D rips), a `views` stream field >= 2, an MKV `stereo_mode` tag, or a `.ssif` file name (`.m2ts` with a 3D filename token also counts). When an MVC source is found and `3D Mode` is `Auto`/`SBS`/`TAB`, both views are decoded with the bundled decoder and stacked into **Full-SBS** (`3840x1080`, SAR 1:2 for a 1080p base view) or **Full-TAB** (`1920x2160`, SAR 2:1) so the exact 16:9 DAR is preserved; the stacked intermediate then runs through the standard scene-by-scene closed-loop AV1 encoding and VMAF/XPSNR/SSIM verification with identical geometry, and the final remux propagates `stereo_mode` (MKV/WebM StereoMode element 1/3, MP4/M4V the descriptive string) plus `-aspect`. With `3D Mode = Off` the dependent eye is skipped (logged) and the 2D base view is encoded normally. Audio, subtitles and chapters keep coming from the original source even when the video input is the stacked intermediate.
- **Bundled reference MVC decoder.** `vendor/ldecod` (Linux ELF) and `vendor/ldecod.exe` (Windows PE) are the official open-source ITU-T H.264/MVC reference decoder (JM 19.0, Fraunhofer HHI), built by `vendor/build_mvc_decoder.sh` (native gcc + mingw-w64 cross-compiler in WSL Debian; the script patches three upstream portability issues: `-fcommon` for duplicate `ColorComponent` symbols, the `intptr_t` typedef guard in `win32.h`, and a `Winsock2.h` case-alias shim). Faster drop-in decoders are honoured when present, in priority order `FRIMDecode64.exe` / `FRIMDecode.exe` → `sample_decode` → `ldecod.exe` / `ldecod`, resolved from `vendor/` next to the executable, the packaged `bin/`, or the source-tree `vendor/` (development runs). `vendor/README.md` documents the bundle, the alternatives and the licenses; `package.ps1` now copies the decoders and the README into both the Windows and Linux release packages.
- **Clear runtime error when no decoder is bundled:** an MVC source without any `vendor/`/`bin/` decoder fails the job with a message listing the expected binaries, pointing at `vendor/README.md` / `vendor/build_mvc_decoder.sh`, and suggesting the `3D Mode = Off` fallback.

### Tests
- New `mvc` unit tests: MVC detection from profile / `views` / `stereo_mode` tag / `.ssif` (plus negative cases for plain H.264/HEVC and broken JSON), vendor-decoder priority resolution across `vendor/` and `bin/`, Full-SBS / Full-TAB geometry and SAR/DAR calculation (both restore the 16:9 DAR), and a remux argument test asserting the StereoMode element and `-aspect` for an MVC-stacked source.

### Docs
- Both user manuals (IT/EN) gain a "Blu-ray 3D (MVC)" entry covering detection, the bundled decoders and their priority order, the stacking geometry/SAR, the `3D Mode = Off` fallback and the rebuild script; PDFs regenerated for v0.92.

## v0.91 (2026-12-10)

### Added
- **Native 3D Side-by-Side (SBS) / Top-and-Bottom (TAB) support.** New module `src/stereo3d.rs` auto-detects packed 3D sources at the probe stage (in priority order): container/stream `stereo_mode` tags (`side_by_side_*`, `top_bottom_*`, `block_lr`/`block_rl` and the canonical Matroska element strings ffprobe reports back), H.264/HEVC frame-packing side data visible in the raw ffprobe JSON, and — as a fallback — case-insensitive filename tokens (`hsbs`, `sbs`, `full-sbs`, `htab`, `tab`, `hou`, `ou`, `3d.sbs`, `3d.tab`; token matching, so `Table.Readings.mkv` stays 2D). Half- vs Full-SBS/TAB is classified from the coded resolution and `sample_aspect_ratio` so the display aspect ratio (DAR) is preserved accurately.
- **New `3D Mode` setting (Auto / Off / SBS / TAB).** Persisted in `settings.json` as `"stereo_3d_mode"`, exposed as a GUI dropdown in the OUTPUT & PERFORMANCE card and as the CLI flag `--stereo-3d <auto|off|sbs|tab>` (aliases: `2d`/`off`, `side-by-side`, `ou`/`over-under`). `Auto` is the default; an explicit mode forces the layout (half/full still from the filename, else from the geometry heuristic).
- **3D metadata propagation at the final remux.** The output video stream carries the `stereo_mode` metadata — the native Matroska StereoMode element (`stereo_mode=1` SBS / `=3` TAB) for MKV/WebM, the descriptive string (`side_by_side_left` / `top_bottom_left`) for MP4/M4V/MOV — plus `-aspect` whenever the source SAR is non-trivial, so SAR/DAR survive the remux and 3D TVs / VR players (Bigscreen, Skybox, Kodi, VLC) switch to 3D mode automatically. The packed frame geometry is untouched by the encode pipeline (no scaling anywhere), so reference and encoded chunks keep identical geometry through scene detection, extraction, encoding and VMAF/XPSNR/SSIM verification.
- **3D status in the console and the report.** The detected/applied mode is logged as `[3D] SBS (Half-SBS, detected via …)` and `<name>_report.txt` gains a `3D Stereo Mode:` line in the Settings section.

### Tests
- New `stereo3d` unit tests: `--stereo-3d` parsing and aliases, container-tag and canonical-element mapping, frame-packing text scan, filename-token detection for Half/Full SBS and TAB plus 2D false-positive guards (`Table.Readings`, `Subtitles`), half/full geometry classification (including anamorphic SAR and 2.35:1), SAR parsing and DAR computation, and the per-container `stereo_mode` values. Remux argument tests assert the StereoMode element on MKV, the string form on MP4, `-aspect` propagation and its absence for 2D. Settings round-trip covers `"stereo_3d_mode"` (valid, bogus and missing values).

### Docs
- Both user manuals (IT/EN) document the new `3D Mode` option, the automatic SBS/TAB handling and the `--stereo-3d` CLI flag.

## v0.90 (2026-12-09)

### Added
- **New `Balanced+` speed tier (index 3), now the default across all encoders.** The preset scale grows from 7 to 8 tiers (`0..=7`): `Balanced+` is inserted between `Balanced` and `Medium` with per-encoder native flags — SVT-AV1 `-preset 5`, RaV1e `-speed 3`, AOM `-cpu-used 4`, NVENC `p4`, QSV `p4`, AMF `42` (plus proportional mid-tier values for D3D12VA, MediaFoundation, VAAPI and Vulkan). `Settings` defaults (`preset_idx`) move from `Balanced` (2) to `Balanced+` (3) for fresh installs, for `settings.json` files missing the key, and for the app's built-in defaults; out-of-range values clamp to `0..=7`.
- **CLI `--preset` accepts the new tier and an alias.** `--preset` now takes `0..7` plus any tier label case-insensitively (including `Balanced+`) and the `balanced_plus` alias; parsing moved into a tested `parse_preset_arg` helper and the error message/help text were updated to the 8-tier scale.

### Changed
- **Preset benchmark chart re-measured for 8 tiers.** The manual's `Speed vs compression by preset tier` chart re-runs the equal-quality method (VMAF 94 reached per tier by VMAF-CRF interpolation on the 28 s 1080p sample) across all 8 SVT-AV1 presets including `Balanced+` at preset 5, with alternating label placement so the denser cluster stays readable.
- **User manuals (IT/EN) updated for the 8-tier scale:** the Preset description marks `Balanced+` as default, the native-flag mapping table gains the `Balanced+` row, the CLI `--preset` docs list `0..7` and the alias, the `settings.json` example shows `"preset_idx": 3`, and the `preset_idx` settings doc lists the full 0–7 mapping with the new default.

### Tests
- Updated the preset mapping tests to the 8-tier scale for all ten encoders; new tests cover `DEFAULT_PRESET_IDX == 3`, the `Balanced+` flags for every encoder, and `parse_preset_arg` (labels in any case, numeric clamping, `balanced_plus` alias, rejection of unknown values).

## v0.89 (2026-12-09)

### Added
- **External `.srt` subtitles next to the source are auto-discovered and muxed into the output.** At the final remux stage, new module `src/subtitles.rs` scans the source folder for `.srt` files matching the source stem — exact (`Movie.srt`, language `und`, title "External") or with dot-separated tags (`Movie.it.srt`, `Movie.eng.srt`, `Movie.it.forced.srt`, `Movie.en.sdh.srt`), case-insensitively and sorted deterministically. Suffix tags are parsed into an ISO-639-2 language code (2-letter codes mapped: it→ita, en→eng, es→spa, fr→fre, de→ger, pt→por, ja→jpn, ko→kor, zh→chi, ru→rus, nl→dut, pl→pol; known 3-letter codes accepted verbatim; unknown → `und`), a human-readable stream title ("Italiano", "English (SDH)", "Italiano (Forced)") and a `forced` disposition.
- **Container-aware subtitle muxing with the existing fallback chain preserved.** Each discovered `.srt` is passed as an extra `-i` input and mapped right after the embedded subtitle streams: MKV encodes them as `srt` (per-stream `-c:N:0`, embedded tracks stay `copy`), MP4/M4V/MOV convert everything to `mov_text`, WebM skips external SRTs with an info log. Language/title metadata and the `forced` disposition are written to the output subtitle streams (indexes computed from a one-shot ffprobe of the source's embedded subtitle count). A malformed `.srt` only degrades along the gradual remux chain (video+audio+all subs → video+audio+embedded subs → video+audio → video-only) instead of failing the job.
- **Discovered subtitles are logged and reported.** Each external subtitle is logged as `[SUBS] external subtitle: … (language=…, title=…)` and listed in a new `--- External Subtitles ---` section of `<name>_report.txt`. Unit tests cover discovery/matching, the 2→3-letter language mapping, title generation, the `forced` flag, container codec mapping (mkv→srt, mp4/m4v→mov_text, webm→skipped) and the generated ffmpeg arguments.

## v0.88 (2026-12-09)

### Changed
- **Long durations now render in days instead of cumulative hours.** `fmt_duration` switched from an unbounded `HH:MM:SS` field to a days-based format past 24 hours, so multi-day queue ETAs stay scannable (`47d 23:43:39` instead of `1143:43:39`). Elapsed time, file ETA and queue ETA all benefit; a unit test covers the boundary at 23:59:59 and the day rollover.
- **The progress-bar status chip no longer spills outside the bar.** The dark contrast chip carrying the status text had 8px vertical padding that pushed it above and below the bar, making the composition read as two elements. Padding is reduced to 4px and the chip height is clamped to the bar height (never below the text height, so glyphs are never clipped), leaving the bar reading as a single element.

### Fixed
- **Removed a residual `unused_must_use` warning** in the quality-grid layout test (`ctx.run_ui` result is now explicitly ignored), so the test build compiles warning-free.

## v0.87 (2026-12-08)

### Changed
- **The settings cards are laid out with `egui::columns` instead of manual width math.** `QUALITY` and `OUTPUT & PERFORMANCE` now share two equal columns whose outer edges match the Source/Output rows, the Queue card and the console card exactly; on windows wider than 1380px the pair is centred inside that cap via a fixed-width, vertically centred scope. Minimum window width raised to 1310x560 (default 1330x620) so nothing clips at the right edge.

## v0.86 (2026-12-08)

### Changed
- **Responsive width for the settings cards.** The combined `QUALITY` + `OUTPUT & PERFORMANCE` row is capped at 1360px: at or below that the cards stay flush with the Source/Output rows and the Queue card (widths still account for the egui item spacing, the gap, and both cards' borders plus inner margins), while wider windows centre the pair horizontally instead of stretching it. The minimum window width is now 1210x540 (default 1240x600), the true non-clipping width of both grids at the minimum column gap.

## v0.85 (2026-12-08)

### Fixed
- **The settings cards no longer push past the right window edge at minimum width.** The horizontal row that places `QUALITY` and `OUTPUT & PERFORMANCE` side by side now subtracts the egui item spacing between the two frames, the 8px gap, and both cards' borders plus inner margins from the available width before splitting it, so the right border of `OUTPUT & PERFORMANCE` — and with it the Queue card and console card — shares the exact symmetric right margin as the left one. The minimum window width is raised to 1160x540 so both grids still fit with the minimum column gap.
- **The 10-bit checkbox is vertically centred with its row.** Column 3 of the quality grid wraps the checkbox in a left-to-right, centre-aligned layout with a 26px minimum height, so `10-bit` shares the same vertical centre as the Metric and Target cells instead of sitting a few pixels high. The console toolbar's theme button also gets a 4px inset from the right border.

## v0.84 (2026-12-08)

### Changed
- **Settings panels restyled to line up with the rest of the UI.** The QUALITY and OUTPUT & PERFORMANCE cards now share the exact same outer left/right edges as the Source/Output rows above and the Queue card below (full-width split with an 8px gap and 12px inner margins). The grids are left-aligned and their column gap scales with the spare card width (clamped to 14–48px), so no wide empty gap remains in the middle of either card. Minimum window size is now 1140x540 (default 1200x600); a layout test asserts both grids fit at the minimum width.
- **Cleaner control rows.** Source file / Output file labels are left-aligned in a fixed 84px column so both text inputs start at the same x, and the Auto-name checkbox sits to the right of the Browse button on the Output row. In QUALITY, the Target slider and the Min bitrate slider share a fixed 88px cell so they align vertically, and the 10-bit checkbox moves to the third column. The console toolbar's theme toggle is right-anchored for any label width.

## v0.83 (2026-12-07)

### Fixed
- **Whole-file encode cache is now validated against a job fingerprint.** The `combined_video.mp4` left in the `.av1_work_*` directory by a previous whole-file run was reused based only on its existence and size, so a resumed run with a different encoder, CRF, or grain level would silently re-attach the stale encode to the new output. The cache is now reused only when the persisted fingerprint (input path + size, encoder, CRF, grain level — stored in `whole_state.json`) matches the current job; otherwise the file is re-encoded.
- **No more panics on NaN metric/PTS values.** Several sorting and percentile helpers used `partial_cmp().unwrap()`, which panics when a value is NaN (e.g. a malformed `pts_time` in container metadata or a NaN VMAF score). All of them now order with `total_cmp`, so degenerate data degrades gracefully instead of crashing a worker thread.
- **state.json and the report now record the CRF that was actually accepted.** When a chunk needed retries, the persisted `VerifiedChunk.crf` and the per-chunk report statistics carried the last (discarded) retry CRF instead of the CRF of the attempt that was promoted. The accepted/best attempt's CRF is now tracked separately and persisted.
- **Encoder detection no longer false-positives on suffix matches.** `has_encoder_id` accepted substring matches, so probing for `av1_mf` could match a longer encoder name ending in `av1_mf` (e.g. `libav1_mf`). It now matches only exact whitespace-delimited tokens of the `ffmpeg -encoders` output.

### Changed
- **End-to-end probe test no longer depends on a machine-specific fixture path.** `probe_stream_info_end_to_end` now uses the shared fixture resolver (`CHUNK_ENCODER_TEST_VIDEO` env override → `G:\av1test\tA.mp4` → generated clip) so it runs on any machine.

## v0.82 (2026-12-07)

### Changed
- **Initial CRF warm-start lowered on high-grain scenes at high targets.** When a scene carries heavy analog film grain (grain level >= 15) alongside a high quality target (>= 94.0), the initial warm-start CRF used before the closed loop begins is now lowered by 3 points, or by 4 points when the grain is very heavy (>= 22) at an even higher target (>= 95.0), clamped to the CRF 14 floor. This starts the retry loop closer to lossless so noisy scenes need fewer retries; when the grain or target is below threshold the initial CRF is unchanged. A unit test covers the offset thresholds and the CRF 14 clamp.

## v0.81 (2026-12-06)

### Fixed
- **UTC report timestamp rendered the wrong year.** The civil-from-days date algorithm was missing its epoch offset, so the generation timestamp in `<name>_report.txt` showed a year around `0057` instead of the real one (e.g. `0057-02-03` instead of `2026-12-06` for the same moment). The offset is now applied and the timestamp renders the correct year. A unit test asserts that a fixed epoch-second value formats to `2026-12-06 20:46:40 UTC`.

### Changed
- **Report grain statistics reflect the level actually used per chunk.** The text report previously reported the film-grain level from the job configuration, which stayed `0` when the level is measured automatically per chunk (`Film grain: Auto`), undercounting the number of chunks with film grain. It now reports the grain level actually applied while encoding each chunk, shows how many of the total chunks carry film grain, and adds the average grain level across those grained chunks.
- **Report sections reordered and de-duplicated.** The `--- CRF / Retry / Grain ---` section — which no longer repeats the total chunk count already shown in the source-scene distribution above — now appears before `--- Output Bitrate Distribution ---`, and both appear before `--- Result ---`. The output-bitrate distribution now lists only the min/max/average chunk bitrate (no 10-bucket histogram), and the source scene distribution header is renamed to `Source Scene Bitrate Distribution` to distinguish it from the per-chunk output-bitrate distribution.

## v0.80 (2026-12-06)

### Changed
- **Text report now documents the effective job, file sizes, and per-chunk encoding statistics.** The generated `<name>_report.txt` (written next to the output) previously covered only codec, resolution, fps, bitrate, encoder, passes, and measured quality. It now also records a human-readable UTC generation timestamp; the settings actually applied to the run (ten-bit, worker count, min-bitrate fraction, film-grain mode, audio codec, and elapsed wall-clock time); the input and output file sizes in human-readable form plus the compression ratio; a per-chunk output-bitrate distribution (min/max/average and a 10-bucket histogram of the encoded segments); and per-chunk statistics on the CRF range used, the number of chunks that required a retry (and how many extra attempts that involved), how many were accepted on the first attempt, and how many carry film grain. A unit test asserts all of these fields appear in the rendered report.

## v0.79 (2026-12-06)

### Changed
- **Concat list no longer breaks on apostrophes in paths.** The ffmpeg `concat` demuxer list was written with absolute, single-quoted file paths, so a working directory whose name contains an apostrophe or other special character (e.g. derived from `Che Pasticcio L'amore!.mkv`) produced a malformed `file '...'` entry that the demuxer mangled, silently failing the join. The list now records only each chunk's filename as a relative entry (`file 'chunk_0.mp4'`); because `list.txt` lives alongside the chunks, the demuxer resolves it against that directory and the workdir's own name never appears, so no escaping is required and the list stays portable. A unit test writes the generated list for an apostrophe-named workdir and confirms the real concat demuxer accepts it and produces non-empty output.
- **Work dir preserved across failed runs; removal gated on a verified output.** The temporary `.av1_work_*` directory is now removed only after the final concat and the audio/subtitle remux both succeed and the final output file is verified to be non-empty (size > 0), instead of merely after the first existing output file. A run that fails mid-remux — or produces a zero-byte output — now keeps its chunk artifacts so a later run can resume rather than re-encode; the non-empty check applies to both the chunked and whole-file paths.

## v0.78 (2026-12-06)

### Changed
- **Robust scene analysis for filenames with special characters.** The per-frame probe embedded the input path in a lavfi `movie=` filter value, which requires backslash-escaping; that handled brackets and colons but not apostrophes, so a typical TV-rip title such as `Geronimo Stilton - 1x16 - Che Pasticcio L'amore! [WEBRip 1080p].mkv` failed to parse and yielded zero frames, silently degrading the whole run to a single-file encode. The probe now passes the base filename as a direct `-i` argument (with the working directory set to the file's parent) restricted to the first video stream (`-select_streams v:0`), which resolves names containing apostrophes, brackets, colons or spaces while returning exactly the same video-only frame set the previous lavfi source produced. An end-to-end unit test covers an apostrophe-and-bracket filename.
- **Fixed-interval chunk fallback reliably reached for long videos without cuts.** Because scene analysis no longer collapses to zero frames on special-character filenames, videos longer than 20 s that still report no hard cuts after the half-threshold retry are now consistently split into regular 12 s fixed-duration chunks (using real frame timestamps) instead of falling back to encoding the entire file as a single chunk.

## v0.77 (2026-12-05)

### Changed
- **Robust scene detection with low-threshold retry and fixed-chunk fallback.** When the default ffmpeg `scdet` pass finds no hard cuts on a video longer than 20 s, it now retries once at half the threshold to catch soft fades and low-contrast transitions that the default score (≥ 4.0) misses. If that second pass also finds nothing, the video is split into regular 12 s fixed-duration chunks using real frame timestamps instead of falling back to a single monolithic encode. An abnormal scdet exit and a zero-event result are now logged with a short excerpt of ffmpeg stderr so failures are visible. Unit tests cover the fixed-interval boundary calculation, the half-threshold retry, and the stderr excerpt helper.

## v0.76 (2026-12-05)

### Changed
- **Exact-seek reference fallback on PTS-misaligned chunks.** The fast two-stage (input-side + output-side) seek used to extract each chunk's reference clip can land on the wrong frame — or produce an empty clip — when the source container has a PTS discontinuity or missing keyframes. When that happens, the chunk is now re-encoded once from a frame-accurate reference: the reference is re-extracted using a single exact (output-side) `-ss` with an explicit frame count, and the chunk encode is retried at the same CRF. The fallback is triggered when the extracted reference contains zero frames or when the initial encoded quality score is abnormally low (mean < 65.0 or worst-frame p5 < 20.0), and runs at most once per chunk so it cannot oscillate with the retry loop. Unit tests cover the exact-seek argument generation and the trigger condition.

## v0.75 (2026-12-05)

### Changed
- **Episode quality is now a frame-weighted aggregate.** The single overall VMAF/SSIM mean and worst-case p5 reported in the UI and the text report are computed as the frame-count-weighted average across all promoted chunks (each verified frame-exact against its own reference clip), replacing the previous uniform per-chunk average combined with an unweighted minimum. Because every chunk's score is now weighted by how many frames it actually covers, a long low-quality scene correctly pulls the result down instead of being diluted by short high-quality chunks, and the number no longer depends on a redundant whole-file verification pass over the remuxed output. The calculation lives in a dedicated `aggregate_chunk_quality` helper with unit tests for weighted, missing-chunk, and empty inputs.

## v0.74 (2026-12-04)

### New features
- **OS-synced theme with explicit override.** A new "Theme" control in the console toolbar cycles between Auto, Dark and Light. "Auto" follows the operating system's color preference at runtime; "Dark" and "Light" force a fixed theme. The choice is persisted to settings.json as `theme` (`"auto"`, `"dark"` or `"light"`), replacing the legacy `theme_dark` boolean which is still read for backward compatibility.

### Changed
- **Queue ETA stays meaningful during the first active file.** Previously, "Queue ETA" on the progress bar showed 00:00 while the first file of a run was still encoding (no item had completed yet, so the worker's queue estimate was not populated). It now falls back to an estimate derived from the active file's projected duration and the number of pending items, so it remains useful throughout the whole run.
- **Consistent per-file quality summary in the queue.** Completed queue rows now render their mean and p5 (worst-frame) scores through a single shared formatter, producing `<metric>=<mean> p5=<p5>` (e.g. `VMAF=96.10 p5=93.85`) in both the success and fallback code paths.
- **User manuals regenerated and bundled.** The Italian and English user manuals are regenerated to document the new controls (theme, audio, min-bitrate, save log, hide FFmpeg commands, stop-after-current, the 7-tier preset and worker options), and the release ZIPs now ship the manuals together with the CHANGELOG alongside the executable.

## v0.73 (2026-12-04)

### New features
- **7-tier encoder presets.** The preset selector now offers seven speed tiers — Slow, Quality, Balanced, Medium, Fast, Very Fast, Ultra Fast — instead of the previous three. Every one of the 10 supported encoders maps each tier to its native speed/preset/quality flag (SVT-AV1 `-preset`, RAV1E `-speed`, AOM `-cpu-used`, NVENC/QSV `-preset`, AMF `-preset`, D3D12VA `-me_precision`, MediaFoundation `-quality`, VAAPI `-rc_mode`, Vulkan `-quality`), so a given tier means the same relative speed across backends. The default remains "Balanced".
- **Applied preset recorded in the report.** The text report now lists the encoder preset tier that was actually used for the run.

### Changed
- **Wider, single-line top row.** The window now opens at 1160×580 (minimum 1120×520), and the "Film grain" / "Grain level" labels are shortened to "Grain" / "Level", so the full set of top controls fits on a single line.
- **Phase label on the progress bar.** The progress bar now prefixes the active sub-phase name (e.g. `[Extracting references]`) during non-encoding phases so reference extraction and quality verification are distinguishable from actual encoding, in both GUI and CLI modes.
- **Simplified report.** The per-scene bitrate listing (including the `+N` overflow line) is dropped; the report keeps only the aggregate segment count and min/max/avg bitrate.

## v0.72 (2026-12-04)

### New features
- **Audio codec selector.** A new "Audio" option controls how the non-video stream is handled at remux time: keep the source codec untouched ("Copy"), or re-encode it to Opus at a fixed bitrate (128k or 96k). The setting is persisted in settings.json.
- **Stop after current file.** A new checkbox in the queue toolbar pauses the queue once the currently encoding file completes; remaining items stay in the queue and can resume later.
- **Auto-scroll to running item.** While encoding, the queue list keeps the currently encoding item visible by scrolling to it.
- **ETA on the progress bar.** The progress bar now shows an estimated time remaining — for the current file in single-file mode, and for both the current file and the whole queue in queue mode — derived from the actual processing speed.

### Improved behavior
- **Hardened retry / CRF loop.** The per-chunk retry budget was raised from 6 to 12 attempts, and the downward CRF recovery step is now adaptive to the measured VMAF deficit (a small surgical nudge when the deficit is tiny, larger steps for complex/high-motion scenes), so quality failures converge faster instead of burning the budget with uniform tiny steps.
- **p5 score shown next to VMAF for completed queue items.** Queue item summaries now display both the mean and p5 (worst-frame) quality scores alongside the file-size summary.
- **Quality persistence in queue state.** Mean and p5 quality scores are now saved to `queue_state.json`, so completed items retain their scores across restarts.

## v0.71 (2026-12-04)

### Changed
- **Min bitrate control redesigned.** The separate "Floor (%)" label, always-visible slider and "Floor On"/"Floor Off" toggle button are replaced by a single "Min bitrate" checkbox (off by default); the percentage slider (displayed as %, e.g. 60%) is shown next to the checkbox and disabled while it is unchecked.
- **Hover tooltips on all UI controls.** Every top-bar and queue control now shows an informative tooltip on hover: source video / output file / auto-name (auto-naming rules), format (mkv recommended for AC3/DTS/ASS/PGS), encoder, preset (speed vs compression efficiency), workers (Auto = CPU-thread/resolution based), film grain (Off for clean animation, Auto for live-action, Fixed for constant level), grain level, 10-bit (color banding), metric & target (per-scene-chunk mean + p5 worst-frame floor), min bitrate, save log and hide FFmpeg commands, plus the entire queue toolbar (output dir, add files/folder, open destination, .av1 suffix, clear completed, clear all).

## v0.70 (2026-12-04)

### New features
- **Resolution-aware Auto worker count (default).** Selecting "Auto" (now the default) picks the parallel-worker count from the video resolution and available CPU cores: HD sources cap at 6 workers, 4K/UHD sources at 4, scaling down with fewer cores. UI options are now Auto/1/2/3/4/6/8 and the CLI accepts `--workers auto`.
- **SVT-AV1 tuning flags.** `tune=0`, `enable-qm=1` and `qm-min=0` are now passed to libsvtav1 to disable the speed-oriented tune and enable the quality-masker path; existing user-supplied parameters are preserved.
- **Headless CLI mode.** A full no-GUI path (`--cli`) accepting `--input` (file or directory), `--output`, `--format`, `--encoder`, `--preset`, `--target`, `--metric`, `--floor`, `--seek-lookback`, `--workers`, `--film-grain`, `--8bit`/`--10bit`, `--no-av1-suffix`, `--no-skip-existing`, and `--resume`.
- **Streaming frame data during scene analysis.** Scene detection now streams per-frame metrics (pts, size, si, ti, score) in a single pass and computes scene complexity from those metrics, instead of buffering the whole file.
- **Save log streaming to disk.** Job logs can be written incrementally to `<output>.log` (append-only, deduped per job).

### Improved behavior
- **Cancel preserves the Pending queue.** Cancelling a run moves the in-flight item back to `Pending` (instead of `Cancelled`) and keeps completed chunks, so the next start resumes from cache instead of re-encoding.
- **Auto-skip of existing outputs.** Starting a queue skips items whose output file already exists (non-trivial size) and whose per-job work directory is absent or clean; such items are marked `Done` and reported as "Skipped (already exists)".
- **Live progress during reference pre-extraction.** The "Extracting references" phase reports per-chunk progress (completed/total + percentage).
- **Relaxed VMAF/SSIM thread caps and worker count.** Thread counts now scale up with available CPU cores (per-worker and VMAF threads), up to 4–6, instead of fixed low caps.
- **Portable test suite.** Tests no longer require the dev fixture `G:\av1test\tA.mp4`: they honor `CHUNK_ENCODER_TEST_VIDEO` or generate a short 1920x1080@24fps clip on demand. Added unit tests for the Auto worker-count table, the SVT-AV1 parameter merge, and the queue auto-skip path.

## v0.68 (2026-12-03)

### Changed
- Use fast two-stage keyframe seeking for reference chunk extraction.

## v0.67 (2026-12-03)

### Changed
- Single-pass reference extraction.
- UI cleanup.
- `[REF]` logs.

## v0.66 (2026-12-03)

### New features
- Highlight `[CHUNK]` logs.
- Add "Hide FFmpeg cmds" filter.
- Optional Save log to output folder.

## v0.65 (2026-12-03)

### Changed
- Scale upward CRF step proportionally on VMAF overshoot.

## v0.64 (2026-12-03)

### Fixed
- Fix `create_dir_all` creating folders with the output filename.
- Unify `.av1` suffix handling.

## v0.63 (2026-12-03)

### Changed
- Raise CRF_CEIL to 48 and allow warm-start CRF to climb above base_crf on VMAF overshoot.

## v0.62 (2026-12-03)

### New features
- Add "Original" as the default output format.
- Add MP4 compatibility warning.

### Changed
- Rename "Add .av1 suffix".
- Unify Auto naming.

## v0.61 (2026-12-03)

### Fixed
- Fix queue output extension.
- Escape brackets in lavfi scene detection.

### New features
- Add recursive Add Folder.

## v0.60 (2026-12-03)

### Changed
- Revert work_dir UI changes and keep the MKV interleaving playback fix.

## v0.59 (2026-12-03)

### Fixed
- Fix Matroska interleaving freeze at 00:00.

### New features
- Add optional local work directory.

## v0.58 (2026-12-02)

### Changed
- Stop retry loop at CRF floor (14.0) to prevent duplicate encodes and accept minor p5 dips when mean exceeds target.

## v0.57 (2026-12-01)

### Changed
- Use adaptive VMAF-delta CRF step during closed-loop retries.

## v0.56 (2026-12-01)

### Fixed
- Fix Linux physical core detection on single-socket systems and VMs.

## v0.55 (2026-12-01)

### Fixed
- Fix AV1 multi-chunk playback and A/V seeking via MKV concat and timestamp alignment.

### Changed
- Set default VMAF to 94 and Film Grain to Auto.
- Set unified version 0.55.

## v0.54 (2026-12-01)

### Changed
- Set unified version 0.54.
- Derive window title from CARGO_PKG_VERSION.
- Package separate Windows/Linux zips with +0.01 auto-bump.

## Pre-v0.54 (development history, 2026-11-30 – 2026-12-01)

Unreleased work leading up to the first tagged release (`v0.54`):

- Build Linux release binary via WSL Debian in `package.ps1`.
- Fix Linux eframe surface adapter panic with safe renderer fallback.
- Fix Linux/WSL chunk promotion/concat reliability and clean window exit.
- Force X11/XWayland on WSLg to prevent Broken pipe crash on window resize.
- Fix EPERM in `promote_chunk_file` on WSL NTFS mounts.
- Add per-scene film-grain noise estimation and SVT-AV1 injection (Part 1).
- Add FilmGrainMode UI selector and update release binaries (Part 2).
- Fix Auto ISO grain stdout parsing and run probe fast on ref clips.
- Remove grain bypass and persist real VMAF scores in state.json.
- Fix GUI "Not Responding" by lowering ffmpeg priority, non-blocking UI reads, and making pre-analysis cancellable.
- Allow warm-start CRF upward recovery and make progress bar / Cancel high-contrast in both themes.
