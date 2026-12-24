<p align="center">
  <img src="assets/icon.png" alt="ChunkEncoder" width="128">
</p>

<h1 align="center">ChunkEncoder</h1>

<p align="center">
  <b>Closed-loop, per-scene AV1 encoding</b> — pick your quality target (VMAF / XPSNR / SSIM)<br>
  and let the encoder converge every scene to it.<br>
  Native GUI + headless CLI · 3D SBS/TAB · Blu-ray BDMV &amp; MVC · Windows &amp; Linux
</p>

<p align="center">
  <a href="https://github.com/brainedroma/chunk-encoder/actions/workflows/ci.yml"><img src="https://github.com/brainedroma/chunk-encoder/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/brainedroma/chunk-encoder/releases/latest"><img src="https://img.shields.io/github/v/release/brainedroma/chunk-encoder?label=release&color=2da44e" alt="Release"></a>
  <img src="https://img.shields.io/badge/license-MIT-0a7ebb" alt="License">
  <img src="https://img.shields.io/badge/platform-Windows%20%C2%B7%20Linux-59636e" alt="Platform">
  <img src="https://img.shields.io/badge/codecs-AV1%20%C2%B7%20SVT--AV1%20%C2%B7%20VMAF-bc4c99" alt="Codecs">
  <a href="https://sonarcloud.io/project/overview?id=brainedroma_chunk-encoder"><img alt="Scanned by SonarCloud" src="https://img.shields.io/badge/Scanned_by-SonarCloud-4b9fd5?style=flat-square&logo=sonarqubecloud&logoColor=white"></a>
</p>

---

## At a glance

![ChunkEncoder main window](assets/screenshot-main.png)

*The main window — source &amp; output rows (single file, folder batch or **BD Folder…**),
the **GLOBAL ENGINE** and **FILE DEFAULTS** cards, batch queue and live console.*

- **Source / Output** — file, folder or Blu-ray folder; external subtitles &amp; audio tracks are discovered and previewed automatically.
- **GLOBAL ENGINE** — session-wide settings: encoder (SVT-AV1 / AOM / NVENC / QSV), parallel workers, quality metric (VMAF 70–110 / XPSNR / SSIM) and 10-bit.
- **FILE DEFAULTS** — defaults applied to every output: Format, Target + Min bitrate, Tracks, Film grain, Preset, Audio and 3D.
- **Output** — container (original / MKV / MP4 / WebM), auto-naming, per-job log file.
- **Queue &amp; console** — drag &amp; drop to queue, a persistent **Options…** window for per-file Format / Preset / Film grain / Audio / 3D / VMAF target plus real stream filtering, color-coded live log.

## Why closed-loop?

| Feature | What it does |
|---|---|
| 🎯 **Quality you can name** | Scene-aware chunking plus binary-search encoding against VMAF, XPSNR or SSIM: every chunk converges to your target (70–110) instead of guessing one global CRF. |
| ♻️ **Recovers its own waste** | The loop keeps the size it recovers: when the last attempt buys only a little p5 at a much higher byte cost, the marginal-gain rule keeps the cheaper earlier attempt — preferring the ones whose mean already cleared the target — and long multi-minute spans get interpolated CRF steps plus a p5 floor tuned for dark, grainy content instead of explosive -6/-8 jumps. Every keep is written to the report ledger ("Best earlier attempt kept: N chunks, X.X MB saved"). |
| 🎞️ **Auto film grain** | Noise, luma and inter-frame motion are measured per chunk in a **single decode** (scratch in `/dev/shm` on Linux, never the system temp) and feed both the synthesized grain level and a dark-scene CRF warm-start — grain-true output without the bitrate tax of raw grain. |
| 💬 **Tracks just work** | External `.srt`/`.ass` subtitles and extra audio tracks found next to the source are auto-discovered and muxed in, with graceful per-container fallback. The **Tracks** menu picks the exact streams to keep (index, language, codec, channels, title), filters by language across the whole queue, and preserves chapters &amp; MKV attachments (fonts, cover art). |
| 🕶️ **3D &amp; Blu-ray** | SBS / TAB stereo packing with correct `stereo_mode` metadata and SAR/DAR. Blu-ray folder (BDMV) sources — 2D and 3D MVC rips decoded through the bundled JM pipeline into Full-SBS / Full-TAB; the richest playlist (most audio + subtitle tracks) is auto-selected (override with `--bd-playlist`), chapters &amp; audio preserved. |
| 🖥️ **GUI + headless CLI** | Same engine everywhere: batch queue with resume &amp; instant restart, `--dry-run` planning, per-item quality overrides, full automation via flags. |
| 📦 **Self-contained** | Every release ships a custom static FFmpeg (SVT-AV1, libvmaf, libbluray…) and the JM MVC reference decoder. One zip — nothing to install. |

## Real-World benchmarks (v1.1.0)

| Content | Length | Source → output | Ratio | VMAF mean / p5 (chunks) | Whole-file mean / p5 | Wall time |
|---|---|---|---|---|---|---|
| TV episode, broadcast slot | 41.5 min | 1378 → 650 MB | 0.47x | 93.6 / 91.1 | 93.6 / 89.4 | 93 min |
| TV episode, broadcast slot | 41.3 min | 1442 → 639 MB | 0.44x | 93.1 / 90.9 | 93.1 / 89.4 | 106 min |
| TV episode, broadcast slot | 41.3 min | 1265 → 659 MB | 0.52x | 92.7 / 90.9 | 92.7 / 89.2 | 116 min |
| Feature film, dark + grain-heavy | 109.2 min | 6419 → 2271 MB | 0.35x | 93.8 / 90.8 | 93.7 / 88.3 | ~240 min |

Sources are pre-encoded HEVC rips (~8 Mbps average); target 91, libsvtav1 Balanced+ 10-bit, film grain auto; all runs on an 8 GB VM with 11 threads (3 workers).
Whole-file p5 reading below 91 on dark content is expected: the per-chunk gate holds p5 ≥ 90.9 and the whole-file check is a safety net, not a gate.

Loop behaviour on the same runs (retry pressure and the size-recovery ledgers):

| Content | Length | Ratio | Retried chunks (extra attempts) | Earlier attempt kept (saved) | Wall clock |
|---|---|---|---|---|---|
| TV episode, broadcast slot | 41.5 min | 0.47x | 378 (700) | 318 (77.3 MB) | 93 min |
| TV episode, broadcast slot | 41.3 min | 0.44x | 537 (970) | 464 (90.2 MB) | 106 min |
| TV episode, broadcast slot | 41.3 min | 0.52x | 508 (982) | 453 (108.3 MB) | 116 min |
| Feature film, dark + grain-heavy | 109.2 min | 0.35x | 101 (247) | 94 (55.9 MB) | ~240 min |

Upward probes fired 3, 4, 13 and 3 times across these runs and were promoted 3/3, 4/4, 11/13 and 3/3: the lighter-replacement path rarely triggers but almost always pays.

## Which VMAF model is used?

Chunk verification measures every chunk against the source **in memory** with the
**libvmaf built into the bundled FFmpeg** for SDR, and with the bundled **Netflix VMAF
CLI (v3.2.1)** for the HDR models — the only build whose libvmaf carries zimg, which the
`hdr_vmaf_v1.1.8` `conversion_target` (ICtCp 16-bit) requires. Both paths pair frames by
index (`setpts=N/TB`), so pts quirks of joined MKVs can never misalign the measurement.
With the **Auto** metric the model is picked from the probed source:

| Source type | Metric | model | Default target |
|---|---|---|---|
| SD — 480p and below (< 576 lines) | XPSNR | — (dB scale) | intent 92 → 35.7 dB (converted) |
| HD — 720p/1080p, ≤ 55 fps | VMAF | `vmaf_v1.0.16_3d0h` | 92 (scale to 100) |
| HD — 720p/1080p, > 55 fps | VMAF | `vmaf_v1.0.16_hfr_3d0h` | 92 (scale to 100) |
| UHD — 2160p, ≤ 55 fps | VMAF | `vmaf_v1.0.16_3d0h_2160` | 102 (scale to 110) |
| UHD — 2160p, > 55 fps | VMAF | `vmaf_v1.0.16_hfr_3d0h_2160` | 102 (scale to 110) |
| HDR (PQ/HLG) — HD/HFR | VMAF | `hdr_vmaf_v1.1.8_3d0h` | 92 (scale to 100) |
| HDR (PQ/HLG) — UHD | VMAF | `hdr_vmaf_v1.1.8_3d0h_2160` | 102 (scale to 110) |

Picking **VMAF** manually now resolves the same external model family as Auto (forced
backend), so it no longer falls back to the v0.6.1 default. The per-model defaults (92 for
the v1.0.16 and HDR models, 102 for the 2160p variants of both families) apply only until you move
the target slider (range 70–110): afterwards your value wins and is saved.

A codec-aware **bits-per-pixel analysis** of the source also caps the deep CRF sweep: a
heavily compressed source (judged on its H.264-equivalent bitrate, so good HEVC rips are
not misread) stops the sweep before it buys size instead of quality, and `--dry-run` warns
when the requested target exceeds what the source can reward.

## The queue

![Batch queue with completed and pending items](assets/screenshot-queue.png)

*Completed items keep their size-reduction summary and measured VMAF (mean / p5); pending items
open the persistent **Options…** window (Format, Preset, Film grain, Audio, 3D, VMAF target
+ stream filtering) — it stays open while you change settings and
closes with Close / × / Esc. The queue survives restarts and Ctrl+C — continue with `--resume`
or the Resume button.*

## Watch it work

```text
$ chunk-encoder --cli -i movie.mp4 -o movie.av1.mkv --encoder libsvtav1 --preset "Ultra Fast" --target 92

[ENCODERS] Available: SVT-AV1 (libsvtav1), RaV1e (librav1e), AOM AV1 (libaom-av1)
Detected quality metric: Auto — Ready
[VMAF] using model version=vmaf_v1.0.16_3d0h
[DISK] pre-flight OK: 198.88 GB free on the output filesystem, ~313.7 MB needed
[SETUP] workers=auto->4 (16 threads, 1920p)
[PHASE] Analyzing video & detecting scenes
[PHASE] Encoding & checking scenes
[SETUP] film-grain auto — measuring noise per chunk
[PHASE] Pre-extracting 10 reference chunks via fast keyframe seeking...
[REF] Extracted 10/10 reference chunks
[CHUNK 4] grain=24 (noise=3.858)
[CHUNK 4] warm-start crf=30.0 -> 26.0 (grain=24, dark=0, target=92)
[CHUNK 4] attempt 0 crf=26 mean=95.64 p5=94.52 bits=3847k ACCEPTED (within -0.40 mean / -0.20 p5 tolerance)
[CHUNK 4] promoted 1182051 bytes -> .av1_work\chunk_4.mp4
[CHUNK 3] attempt 0 crf=28 mean=96.18 p5=93.97 bits=5278k -> overshoot (+4.18), probing upward crf=33 (+5)
[CHUNK 3] upward probe crf=33 mean=94.43 p5=91.79 bits=3978k ACCEPTED — lighter, replaces attempt 0 (mean=96.18)
[CHUNK 3] promoted 1325934 bytes -> .av1_work\chunk_3.mp4
10% — 1/10 chunks (Last VMAF: 95.64 | Elapsed: 13.3s)
[PHASE] Joining segments & remuxing
[PHASE] Measuring final bitrate
[VMAF] final whole-file check vs source: mean=96.53 p5=93.53 (model version=vmaf_v1.0.16_3d0h, 0.0% of frames below 50 over 0 runs)
[QUEUE DONE] 1/1 succeeded | 28.9 MB -> 13.7 MB (47.5% of source) | Elapsed: 00:45
[DONE] 1 succeeded · 0 failed · 0 cancelled
```

*Real run — test.m4v (10 chunks, 1080x1920), SVT-AV1 "Ultra Fast", target VMAF 92; excerpt
with timestamps and command echoes elided. Each chunk is encoded, measured with the bundled
libvmaf filter (v1.0.16 model) and re-tried until it meets the target; chunks that overshoot
the target are re-encoded lighter by the upward probe and promoted (`promoted … bytes`).*

## Download & quick start

**[⬇ Download v1.1.0 — Windows / Linux](https://github.com/brainedroma/chunk-encoder/releases/tag/v1.1.0)** —
unpack and run: no installer, no dependencies. On Linux, `sh install-linux.sh` inside the
extracted folder registers ChunkEncoder in the application menu with its icon;
`sh uninstall-linux.sh` removes the entry and icon again.

```
chunk-encoder --cli -i video.mp4 -o out.mkv --target 95
chunk-encoder --cli -i ./movies -o ./av1 --preset fast            # folder batch
chunk-encoder --cli -i "C:\Movies\Movie_Name" --bd-playlist 888   # Blu-ray folder
chunk-encoder --cli --dry-run -i ./movies                          # probe & plan only
chunk-encoder --cli --resume --no-skip-existing
```

Run `chunk-encoder --cli -h` for the full option list (`--format`, `--encoder`, `--preset`,
`--target`, `--metric`, `--floor`, `--seek-lookback`, `--workers`, `--film-grain`,
`--10bit/--8bit`, `--stereo-3d`, `--bd-playlist`, `--langs`, `--audio`, `--no-chapters`,
`--no-attachments`, `--no-av1-suffix`, `--no-skip-existing`, …). Defaults are
read from `settings.json` next to the executable; the queue persists in `queue_state.json` for
`--resume`. Exit codes: `0` = all successful, `1` = error or cancellation; panics append to
`crash.log` next to the executable, so headless crashes stay diagnosable.

## Build from source

Requires a Rust toolchain with edition 2024 support (rustc 1.100 or newer was used for v0.99.5).

```
cargo build --release
```

The runtime looks for `ffmpeg`/`ffprobe` in `<exe_dir>/bin` first, then falls back to `vendor/`
and `PATH`. Prebuilt Windows/Linux `ffmpeg.exe` / `ffprobe.exe` binaries live in `vendor/`
(custom static FFmpeg build — see `THIRD_PARTY_LICENSES.md`); they are not tracked in git, so
drop your own build there or point `PATH` at an FFmpeg with AV1 support. The bundled Netflix
VMAF CLI (`vendor/vmaf.exe` / `vendor/vmaf`) and its model JSONs (`vendor/models/`) are tracked
in git and ship inside the release zips.

Optional — rebuild the bundled ITU-T JM MVC reference decoder (needed only for 3D MVC Blu-ray
when no faster drop-in decoder is present; requires WSL with a mingw-w64 cross-compiler):

```
wsl -d Debian -- bash /path/to/repo/vendor/build_mvc_decoder.sh
```

See `vendor/README.md` for decoder resolution order and licenses.

## Documentation

- 📖 **Manual** — [English](assets/ChunkEncoder_Manual_v1.1_EN.pdf) · [Italiano](assets/ChunkEncoder_Manual_v1.1_IT.pdf) (shipped in every release zip; regenerate with `python make_manual.py`)
- 📜 **[CHANGELOG.md](CHANGELOG.md)** — full version history, v0.54 → v1.1.0
- ⚖️ **[THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md)** — bundled FFmpeg (GPL v3, separate program), JM MVC decoder, Netflix VMAF (BSD-2-Clause-Patent), Rust crates

## Repository layout

| Path | Contents |
|---|---|
| `src/` | Rust sources: `main.rs` (GUI + CLI), `engine.rs` (workflow orchestration), `chunk_encode.rs` (chunk pipeline: probe, encode, join), `closed_loop.rs` (warm-start, upward probe, retry and acceptance rules), `queue.rs` (queue model + `queue_state.json` persistence), `tracks.rs` (stream &amp; sidecar probing), `bluray.rs` (BDMV/MPLS), `mvc.rs` / `stereo3d.rs` (3D), `external_audio.rs`, `subtitles.rs`, `disk.rs`, `ffmpeg.rs`, `quality.rs`, `analyze.rs`, `report.rs`, … |
| `assets/` | Images and generated docs: icon, screenshots (regenerate with `CHUNKENCODER_SHOT=main` / `CHUNKENCODER_SHOT=queue`), manual charts (`bench_charts.py`) and manual PDFs (`make_manual.py`) |
| `vendor/` | Bundled runtime binaries (FFmpeg, Netflix VMAF CLI + model JSONs), the JM decoder builder and the bundled licenses (see `vendor/README.md`) |
| `make_manual.py` | Generates the versioned PDF manuals (IT + EN) |
| `bench_charts.py` | Regenerates the benchmark charts used in the manuals |
| `package.ps1` | Release packaging (Windows + Linux zips; Linux build via WSL) |
| `CHANGELOG.md` | Version history |

## License

ChunkEncoder's own code is released under the **MIT License** — see [`LICENSE`](LICENSE).

Bundled and third-party components keep their own licenses (bundled FFmpeg build is GPL v3 and
runs as a separate program; the JM MVC decoder is under the ITU-T/ISO reference license; the
Netflix VMAF CLI and its models are BSD-2-Clause-Patent, `LICENSE-VMAF.txt` in the release;
Rust crates are MIT/Apache-2.0). Full details in [`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md).