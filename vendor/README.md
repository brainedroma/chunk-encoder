# vendor/ — bundled runtime binaries

This folder ships the binaries ChunkEncoder needs at runtime. The release packages
(`dist/chunk-encoder-v*-windows.zip` / `-linux.zip`) copy the decoders and this README
into the package next to the `bin/` tools.

## 3D decoders (Blu-ray 3D / H.264 MVC)

| File              | Role                                             | Priority |
|-------------------|--------------------------------------------------|----------|
| `FRIMDecode64.exe`| FRIM fast MVC/H.264 decoder (drop-in)            | 1        |
| `FRIMDecode.exe`  | FRIM 32-bit variant (drop-in)                    | 2        |
| `sample_decode`   | Intel VPL/libmfx sample decoder (drop-in)        | 3        |
| `ldecod.exe`      | JM reference decoder, Windows (bundled build)    | 4        |
| `ldecod`          | JM reference decoder, Linux (bundled build)      | 5        |

ChunkEncoder resolves the first existing name in the directories `vendor/` (next to the
executable), `bin/` (packaged layout) and the source-tree `vendor/` (development runs).
The decoders decode both views of an H.264 MVC (multiview) stream; ChunkEncoder stacks
them into Full-SBS (`3840x1080`, SAR 1:2) or Full-TAB (`1920x2160`, SAR 2:1) and encodes
the stacked frame with the normal closed-loop AV1 pipeline, propagating the `stereo_mode`
tag and the display aspect ratio into the output container.

### Building the bundled reference decoder

`ldecod` is the official open-source ITU-T H.264/MVC reference decoder (JM, Fraunhofer
HHI). Rebuild both platforms with:

```
wsl -d Debian -- bash /path/to/chunkencoder/vendor/build_mvc_decoder.sh
```

The script downloads nothing (the sources are in `vendor/jm-src.zip`, mirrored from the
official Fraunhofer HHI repository), patches two mingw/ GCC-14 compatibility issues
(`-fcommon` for duplicate symbols, the `intptr_t` typedef guard in `win32.h`, and a
`Winsock2.h` case-alias shim), then compiles:

- `vendor/ldecod` — native Linux ELF (Debian gcc),
- `vendor/ldecod.exe` — Windows PE (mingw-w64 cross-compiler).

Verify with `vendor/ldecod.exe` (or `./vendor/ldecod`): it prints its parameter banner
and looks for `decoder.cfg` in the working directory.

### Licenses

- **JM reference software (ldecod/lencod)**: ITU-T/ISO reference license as documented in
  `COPYRIGHT_ITU.txt` / `COPYRIGHT_ISO_IEC.txt` inside the JM sources (`vendor/jm-src.zip`).
  Free to use and redistribute for research, development and conformance purposes.
- **FRIM decoders** (optional drop-ins): FRIM (Fraunhofer HHI real-time IMplementations)
  license; not bundled by default.
- **Intel sample_decode** (optional drop-in): MIT-style Intel VPL sample license.

## Other bundled binaries

- `ffmpeg.exe` / `ffprobe.exe` (Windows) and `ffmpeg` / `ffprobe` (Linux): custom FFmpeg
  build used for probing, chunk extraction, stacking and the final remux.
- `vmaf.exe` / `vmaf`: Netflix VMAF CLI (v3.2.1) used for closed-loop quality verification,
  with its model JSONs in `models/` (BSD-2-Clause-Patent, full text in `LICENSE.vmaf.txt`).
- `icon.ico`: application window icon.
- `build_mvc_decoder.sh`: reproducible builder for the two `ldecod` binaries.
- `jm-src.zip`: JM 19.0 reference source archive (mirror of the Fraunhofer HHI repository).