# ChunkEncoder

**Closed-loop, per-scene AV1 encoding** — ChunkEncoder splits a video into scene-aware chunks,
encodes each chunk with real quality feedback (VMAF / XPSNR / SSIM), and converges every chunk
onto a user-defined quality target. It ships as a native GUI (egui) and as a headless CLI, and
bundles a custom FFmpeg build so the release is self-contained.

Current release: **v0.97**.

## Features

- **Closed-loop per-scene AV1 encoding** — scene detection, per-chunk binary-search encoding
  against the selected quality metric, warm-starts and instant resume from a persisted queue.
- **Quality metrics**: VMAF, XPSNR and SSIM, with a target range of 70–99 and an optional
  minimum-bitrate floor.
- **Auto film grain** — measured per title and synthesized into the encode (SVT-AV1 film grain).
- **External tracks auto-muxed** — `.srt`/`.ass`/`.sub` subtitles and additional audio tracks
  found next to the source are muxed into the output with graceful per-container degradation.
- **3D support** — Side-by-Side (SBS) and Top-and-Bottom (TAB) stereo packing with
  `stereo_mode` metadata and correct SAR/DAR propagation.
- **Blu-ray folder (BDMV) sources** — point ChunkEncoder at a 2D or 3D MVC Blu-ray rip folder;
  the longest playlist (main movie) is selected automatically (override with `--bd-playlist`),
  chapters, audio and external subtitles are preserved. 3D MVC discs (SSIF) are decoded through
  the bundled MVC pipeline into Full-SBS / Full-TAB.
- **Encoders**: SVT-AV1 (default), libaom, and hardware NVENC / QSV AV1 where available.
- **GUI + headless CLI** — batch queue with drag-and-drop, resume, and a `--dry-run` mode that
  probes and plans without encoding.

## Downloads

Release zips (Windows and Linux, self-contained: app + `bin/ffmpeg` + `bin/ffprobe` + MVC
decoder + manuals) are attached to the GitHub releases. Unpack and run `chunk-encoder`
(Windows: `chunk-encoder.exe`).

## Building from source

Requires a Rust toolchain with edition 2024 support (rustc 1.100 or newer was used for v0.97).

```
cargo build --release
```

The runtime looks for `ffmpeg`/`ffprobe` in `<exe_dir>/bin` first, then falls back to `vendor/`
and `PATH`. Prebuilt Windows/Linux `ffmpeg.exe` / `ffprobe.exe` binaries live in `vendor/`
(custom static FFmpeg build — see `THIRD_PARTY_LICENSES.md`); they are not tracked in git, so
drop your own build there or point `PATH` at an FFmpeg with AV1 support.

Optional — rebuild the bundled ITU-T JM MVC reference decoder (needed only for 3D MVC Blu-ray
when no faster drop-in decoder is present; requires WSL with a mingw-w64 cross-compiler):

```
wsl -d Debian -- bash /path/to/repo/vendor/build_mvc_decoder.sh
```

See `vendor/README.md` for decoder resolution order and licenses.

## Usage

### GUI

Run `chunk-encoder` (or `chunk-encoder.exe`). Pick a source file (or **BD Folder...** for a
Blu-ray rip), choose encoder/preset/quality target, and start. Drag-and-drop files, folders and
Blu-ray folders onto the window to queue them.

### CLI

```
chunk-encoder --cli -i video.mp4 -o out.mp4
chunk-encoder --cli -i ./videos -o ./encoded --encoder libsvtav1 --preset fast --target 90
chunk-encoder --cli -i "C:\Movies\Movie_Name" --bd-playlist 888 -o out.mkv   # Blu-ray folder
chunk-encoder --cli --dry-run -i ./videos                                     # probe + plan only
chunk-encoder --cli --resume --no-skip-existing
```

Run `chunk-encoder --cli -h` for the full option list (`--format`, `--metric`, `--floor`,
`--workers`, `--film-grain`, `--10bit/--8bit`, `--stereo-3d`, `--bd-playlist`, …). Defaults are
read from `settings.json` next to the executable; the queue persists in `queue_state.json` for
`--resume`. Exit codes: `0` = all successful, `1` = error or cancellation.

## Manuals

Full user manuals (shipped inside every release zip):

- English: [`ChunkEncoder_Manual_v0.97_EN.pdf`](ChunkEncoder_Manual_v0.97_EN.pdf)
- Italiano: [`ChunkEncoder_Manual_v0.97_IT.pdf`](ChunkEncoder_Manual_v0.97_IT.pdf)

Regenerate them with `python make_manual.py` (version is read from `Cargo.toml`).

## Repository layout

| Path | Contents |
|---|---|
| `src/` | Rust sources: `main.rs` (GUI + CLI), `engine.rs` (workflow orchestration), `chunk_encode.rs` (closed-loop chunk pipeline), `bluray.rs` (BDMV/MPLS), `mvc.rs` / `stereo3d.rs` (3D), `ffmpeg.rs`, `quality.rs`, `analyze.rs`, `report.rs`, … |
| `vendor/` | Bundled runtime binaries and the JM decoder builder (see `vendor/README.md`) |
| `make_manual.py` | Generates the versioned PDF manuals (IT + EN) |
| `bench_charts.py` | Regenerates the benchmark charts used in the manuals |
| `package.ps1` / `package.sh` | Release packaging (Windows + Linux zips) |
| `CHANGELOG.md` | Version history |

## License

ChunkEncoder's own code is released under the **MIT License** — see [`LICENSE`](LICENSE).

Bundled and third-party components keep their own licenses (bundled FFmpeg build is GPL v3 and
runs as a separate program; the JM MVC decoder is under the ITU-T/ISO reference license; Rust
crates are MIT/Apache-2.0). Full details in [`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md).