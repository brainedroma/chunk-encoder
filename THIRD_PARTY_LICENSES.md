# Third-Party Licenses and Attribution

ChunkEncoder is distributed under the **MIT License** (see `LICENSE`). This file documents the
third-party software it uses, bundles, or depends on.

## 1. FFmpeg (bundled custom build)

The release packages ship a custom **statically linked FFmpeg build** as
`bin/ffmpeg.exe` / `bin/ffprobe.exe` (Windows) and `bin/ffmpeg` / `bin/ffprobe` (Linux).
ChunkEncoder invokes it as a **separate program** (subprocess); it does not link against FFmpeg,
so the MIT license of ChunkEncoder's own code is unaffected (mere aggregation).

The v0.97 release bundles FFmpeg `N-129876-gaf226e2171` (master-branch auto-build of
2026-12-11); `bin/ffmpeg.exe -version` prints the exact build of any packaged copy.

The bundled build is configured with `--enable-gpl --enable-version3`, which makes the
distribution of that build subject to the **GNU General Public License, version 3 or later**
(the `LICENSE.txt` shipped with the FFmpeg source/distribution tree). Notable enabled
components relevant to ChunkEncoder and their licenses:

| Component | Used for | License |
|---|---|---|
| SVT-AV1 (`libsvtav1`) | primary AV1 encoder | BSD-2-Clause + AOMedia patent grant |
| libvmaf | VMAF quality metric | BSD-2-Clause |
| libbluray | Blu-ray folder (`bluray:` protocol) source support | LGPL-2.1-or-later |
| libx264 | H.264 encoding (reference clips) | GPL-2.0-or-later |
| libx265 | HEVC encoding | BSD-2-Clause |
| libaom / dav1d | AV1 encode / decode | BSD-2-Clause (+ patents) |
| libopus, libvorbis | audio | BSD-3-Clause |
| libmp3lame | audio | LGPL-2.0-or-later |
| libass | subtitle rendering | ISC |
| FreeType, fontconfig, harfbuzz | text/subtitle rasterization | FreeType License / fontconfig license / MIT-style |
| libxml2 | metadata parsing | MIT |
| libwebp, libvpx, libtheora | misc codecs | BSD-style |

The complete component list of the bundled build is printed by
`ffmpeg.exe -buildconf`. FFmpeg project: https://ffmpeg.org (LGPL-2.1+ by default;
GPL when `--enable-gpl` is used, as in this build).

## 2. ITU-T JM reference software (H.264/MVC decoder)

`vendor/ldecod` (Linux) and `vendor/ldecod.exe` (Windows) are builds of the official
**ITU-T/ISO H.264 and MVC reference decoder (JM)** from Fraunhofer HHI, used to decode
3D Blu-ray MVC streams when no faster drop-in decoder is present. Sources:
`vendor/jm-src.zip` (mirror of the Fraunhofer HHI repository).

License: the ITU-T/ISO reference license as documented in `COPYRIGHT_ITU.txt` and
`COPYRIGHT_ISO_IEC.txt` inside the JM source archive — free to use, modify and
redistribute for research, development and conformance purposes.
Rebuild instructions: `vendor/build_mvc_decoder.sh` (see `vendor/README.md`).

## 3. Optional drop-in MVC decoders (not bundled by default)

ChunkEncoder also accepts, in order of priority, third-party MVC/H.264 decoders that may be
dropped into `vendor/` or `bin/`:

- **FRIM** decoders (`FRIMDecode64.exe`, `FRIMDecode.exe`) — Fraunhofer HHI real-time
  IMplementations license; not bundled by default.
- **Intel `sample_decode`** — MIT-style Intel VPL sample license; not bundled by default.

See `vendor/README.md` for the resolution order.

## 4. Rust crates

Direct dependencies (see `Cargo.toml` / `Cargo.lock`), all dual-licensed
**MIT OR Apache-2.0**:

- `eframe` / `egui` — immediate-mode GUI framework
- `rfd` — native file dialogs
- `serde`, `serde_json` — settings serialization
- `image` — ICO icon handling
- `embed-resource` (build dependency, Windows only)

Transitive dependencies inherit the licenses of their respective crates; the full resolved
list is in `Cargo.lock` (inspect with `cargo metadata` or `cargo tree`).

## 5. AV1 format patents

The AV1 bitstreams produced by ChunkEncoder are covered by royalty-free licensing schemes:
the **AOMedia Patent License 1.0** and the **Access Advance AV1 patent portfolio**. No
additional license is required from ChunkEncoder itself.

## 6. Project assets

The ChunkEncoder icon (`icon.ico`, embedded as the application/window icon via `icon.rc`) is a
project asset distributed with the application. The user manuals
(`ChunkEncoder_Manual_v*_IT.pdf` / `_EN.pdf`) and `CHANGELOG.md` are part of this repository.

## 7. Netflix VMAF (bundled CLI and model files)

The release bundles the Netflix VMAF command-line tool (`bin/vmaf.exe` on Windows, `bin/vmaf`
on Linux, version 3.2.1) and its model JSON files (`bin/models/`), used for closed-loop
quality verification. Source: <https://github.com/Netflix/vmaf> (v3.2.1 tag; the
`hdr_vmaf_v1.1.8` models come from the master branch, which postdates the tag).

License: **BSD-2-Clause-Patent**, Copyright (c) 2020 Netflix, Inc. The full license text is
distributed with the release as `LICENSE-VMAF.txt` next to this file.