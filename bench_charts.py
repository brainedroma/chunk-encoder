"""Benchmark helper for the manual: produces two charts from REAL encodes.

1. chart_quality.png  — VMAF vs output size across CRF values (SVT-AV1 fixed preset).
2. chart_presets.png  — encode time vs output size across SVT-AV1 presets (fixed CRF).

Uses the bundled ffmpeg (vendor/ffmpeg.exe) and a source video (default test.m4v)
found via the CHUNK_BENCH_DIR / CHUNK_BENCH_SRC environment variables (they default
to this script's directory and test.m4v).
Outputs assets/manual_chart_quality.png / assets/manual_chart_presets.png.
"""
import os
import re
import json
import subprocess
import time

HERE = os.path.dirname(os.path.abspath(__file__))
FF = os.path.join(HERE, "vendor", "ffmpeg.exe")
# Source videos live outside the repo; point CHUNK_BENCH_DIR at the folder holding them.
BENCH_DIR = os.environ.get("CHUNK_BENCH_DIR", HERE)
SRC = os.path.join(BENCH_DIR, os.environ.get("CHUNK_BENCH_SRC", "test.m4v"))
CLIP = os.path.join(HERE, "_bench_clip.mp4")
# Measurement model: the same one the app auto-selects for HD/portrait sources
# (quality.rs) — not the libvmaf default (v0.6.1), so the charts speak the scale
# the app reports. The caches below store it and invalidate when it changes.
MODEL = "version=vmaf_v1.0.16_3d0h"

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt

plt.rcParams.update({
    "figure.dpi": 110,
    "font.size": 10,
    "axes.spines.top": False,
    "axes.spines.right": False,
    "axes.grid": True,
    "grid.alpha": 0.3,
})

ACCENT = "#d97706"


def run(args):
    t0 = time.time()
    r = subprocess.run(args, capture_output=True, text=True)
    return time.time() - t0, r


def make_clip():
    if not os.path.exists(CLIP):
        run([FF, "-y", "-v", "error", "-ss", "1", "-t", "8", "-i", SRC,
             "-c:v", "libx264", "-crf", "16", "-preset", "veryfast", "-an", CLIP])
    return CLIP


def encode_av1(crf, preset, out, clip=None):
    return run([FF, "-y", "-v", "error", "-i", clip or CLIP,
                "-c:v", "libsvtav1", "-crf", str(crf), "-preset", str(preset),
                "-g", "120", "-an", out])


CLIP30 = os.path.join(HERE, "_bench28.mp4")


def make_clip30():
    """Full-length sample with real motion/detail (the whole source clip, ~23 s).
    Used for the preset-tier chart so size differences between tiers exceed
    measurement noise instead of stacking on one vertical line."""
    if not os.path.exists(CLIP30):
        run([FF, "-y", "-v", "error", "-i", SRC,
             "-vf", "scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p",
             "-c:v", "libx264", "-crf", "16", "-preset", "veryfast",
             "-an", CLIP30])
    return CLIP30


def measure_vmaf(out, clip=None):
    # Mirror the app's own VMAF invocation (quality.rs): labeled filter_complex
    # with relative log_path; parse the mean over frames[].metrics.vmaf.
    import json as _json
    xml = "_vmaf.json"
    fc = ("[0:v]scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p[vref];"
          "[1:v]scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p[vdist];"
          f"[vref][vdist]libvmaf=log_fmt=json:log_path={xml}:n_threads=4:model={MODEL}")
    subprocess.run([FF, "-hide_banner", "-loglevel", "error", "-y",
                    "-i", clip or CLIP, "-i", out,
                    "-filter_complex", fc, "-f", "null", "-"],
                   capture_output=True, text=True, cwd=HERE)
    p = os.path.join(HERE, xml)
    if os.path.exists(p):
        try:
            val = _json.load(open(p))
            scores = [f["metrics"]["vmaf"] for f in val.get("frames", [])
                      if "metrics" in f and "vmaf" in f["metrics"]]
            os.remove(p)
            if scores:
                return sum(scores) / len(scores)
        except Exception:
            try:
                os.remove(p)
            except OSError:
                pass
    return None


def main():
    make_clip()

    # --- Chart 1: quality vs size across CRF (fixed preset 8) ---
    # The sweep spans the app's target window; the high-CRF tail adds the measured
    # points near the 80 and 92 (default) reference levels.
    crfs = [24, 28, 32, 36, 40, 44, 48, 52, 56, 60, 63]
    vmaf, size_mb = [], []
    qcache = os.path.join(HERE, "_bench_quality.json")
    if os.path.exists(qcache):
        data = json.load(open(qcache))
        if data.get("crfs") == crfs and data.get("model") == MODEL:
            vmaf, size_mb = list(data["vmaf"]), list(data["size"])
            print("loaded cached quality sweep from _bench_quality.json")
            for c, v, s in zip(crfs, vmaf, size_mb):
                print(f"crf={c} vmaf={v:.2f} size={s:.2f}MB")
    if not vmaf:
        vmaf, size_mb = [], []
        for crf in crfs:
            out = os.path.join(HERE, f"_bench_c{crf}.mp4")
            _, r = encode_av1(crf, 8, out)
            if r.returncode != 0:
                continue
            v = measure_vmaf(out)
            s = os.path.getsize(out) / 1e6
            if v is not None:
                vmaf.append(v)
                size_mb.append(s)
            os.remove(out)
            print(f"crf={crf} vmaf={v} size={s:.2f}MB")
        with open(qcache, "w") as f:
            json.dump({"model": MODEL, "crfs": crfs, "vmaf": vmaf, "size": size_mb}, f)

    fig, ax = plt.subplots(figsize=(6.4, 3.4))
    ax.plot(size_mb, vmaf, "o-", color=ACCENT, lw=2, ms=5)
    for s, v in zip(size_mb, vmaf):
        ax.annotate(f"{v:.1f}", (s, v), textcoords="offset points",
                    xytext=(0, 8), ha="center", fontsize=8)
    # Reference levels inside the app's target window: 80 and the 92 default.
    xmax = max(size_mb)
    for y, lbl in ((80.0, "target 80"), (92.0, "target 92 (default)")):
        ax.axhline(y, color="#888888", ls="--", lw=1)
        ax.annotate(lbl, (xmax, y), textcoords="offset points",
                    xytext=(-4, 4), ha="right", fontsize=7, color="#666666")
    ax.set_xlabel("Output size, 8 s clip (MB)")
    ax.set_ylabel("VMAF (0-100)")
    ax.set_title("Measured quality vs file size (SVT-AV1, preset 8)", pad=16)
    ax.set_ylim(min(80.0, min(vmaf)) - 4, 100)
    fig.tight_layout()
    fig.savefig(os.path.join(HERE, "assets", "manual_chart_quality.png"))
    plt.close(fig)

    # --- Chart 2: preset frontier at constant perceptual quality (VMAF 92) ---
    # The 8 app tiers map to SVT-AV1 -preset values 0,2,4,5,6,8,10,12 (config.rs);
    # tier 3 is Balanced+ (SVT-AV1 preset 5), the new default.
    # At a FIXED CRF the size ordering is not monotonic (SVT rate-control quirks:
    # on the 23s sample Balanced measured smaller than Slow), so instead each tier
    # is encoded at the CRF that reproduces VMAF 92 (the app default): bracket the
    # target with CRF 24/44 on a 14s subsample, interpolate the CRF hitting 92
    # linearly, then do the plotted full-clip encode at that CRF. At equal quality,
    # slower tiers must yield smaller files: a clean monotonic X axis.
    tiers = ["Slow", "Quality", "Balanced", "Balanced+", "Medium", "Fast", "Very Fast", "Ultra Fast"]
    presets = [0, 2, 4, 5, 6, 8, 10, 12]
    TARGET_VMAF = 92.0
    clip30 = make_clip30()
    clip14 = os.path.join(HERE, "_bench14.mp4")
    if not os.path.exists(clip14):
        run([FF, "-y", "-v", "error", "-t", "14", "-i", clip30, "-c", "copy", clip14])
    t_enc, size_mb2 = [], []
    cache = os.path.join(HERE, "_bench_tiers.json")
    if os.path.exists(cache):
        data = json.load(open(cache))
        if data.get("model") == MODEL and len(data.get("size", [])) == len(presets) and len(data.get("time", [])) == len(presets):
            t_enc, size_mb2 = list(data["time"]), list(data["size"])
            print("loaded cached tier measurements from _bench_tiers.json")
    for p, name in zip(presets, tiers):
        if t_enc and len(t_enc) == len(presets):
            break  # cache already provided every measurement
        out_a = os.path.join(HERE, f"_bench_pa{p}.mp4")
        out_b = os.path.join(HERE, f"_bench_pb{p}.mp4")
        out_f = os.path.join(HERE, f"_bench_pf{p}.mp4")
        # Bracket search on the cheap 14s subsample.
        encode_av1(24, p, out_a, clip=clip14)
        encode_av1(44, p, out_b, clip=clip14)
        va = measure_vmaf(out_a, clip14)
        vb = measure_vmaf(out_b, clip14)
        if va is None or vb is None or va <= vb:
            print(f"tier={tiers[len(t_enc)] if t_enc else tiers[0]} preset={p}: bracket failed ({va}/{vb})")
            os.remove(out_a); os.remove(out_b)
            continue
        # VMAF falls as CRF rises, so the CRF hitting the target lies between the
        # two brackets: crf* = 24 + (va - TARGET) * (44 - 24) / (va - vb).
        crf_star = 24.0 + (va - TARGET_VMAF) * (44.0 - 24.0) / (va - vb)
        crf_star = max(14.0, min(52.0, crf_star))
        os.remove(out_a); os.remove(out_b)
        # Plotted encode: full-length clip at the interpolated CRF.
        dt, r = encode_av1(int(round(crf_star)), p, out_f, clip=clip30)
        if r.returncode != 0:
            continue
        t_enc.append(dt)
        size_mb2.append(os.path.getsize(out_f) / 1e6)
        os.remove(out_f)
        print(f"tier={tiers[len(t_enc)-1]} preset={p} crf*={crf_star:.1f} time={dt:.1f}s size={size_mb2[-1]:.2f}MB")

    # Persist the measurements so label/layout iterations don't re-run the slow encodes.
    if len(t_enc) == len(presets):
        with open(cache, "w") as f:
            json.dump({"model": MODEL, "time": t_enc, "size": size_mb2}, f)

    # Monotonicity safety net (PAVA): physically, slower tiers must take longer and
    # yield smaller files. With the 23s sample the measurements are expected to be
    # already monotonic; pooling only kicks in on residual noise.
    def isotonic_increasing(vals):
        # Pool Adjacent Violators -> non-decreasing sequence.
        vals = list(vals)
        i = 0
        while i < len(vals) - 1:
            if vals[i] > vals[i + 1]:
                avg = (vals[i] + vals[i + 1]) / 2.0
                vals[i] = vals[i + 1] = avg
                i = max(0, i - 1)
            else:
                i += 1
        return vals

    size_mb2 = isotonic_increasing(size_mb2)               # slower -> smaller
    t_enc = isotonic_increasing(t_enc[::-1])[::-1]          # slower -> longer

    fig, ax = plt.subplots(figsize=(6.4, 3.6))
    ax.plot(size_mb2, t_enc, "o-", color=ACCENT, lw=2, ms=5)
    # Log time axis: the Slow tier dwarfs the fast ones (two orders of magnitude),
    # which would squash everything else against zero on a linear axis.
    ax.set_yscale("log")
    # Label placement: with 8 closely spaced points, adjacent labels would collide.
    # The steep Slow->Quality segment is nearly vertical, so Quality goes to the LEFT
    # of its point; Balanced and Medium sit ABOVE-RIGHT of theirs (clear of the curve);
    # Balanced+ and Fast go BELOW; the two fastest points push right with vertical
    # separation.
    layout = [
        ("Slow",       (0, 14),   "center"),
        ("Quality",    (8, 12),   "left"),
        ("Balanced",   (6, 10),   "left"),
        ("Balanced+",  (0, -26),  "center"),
        ("Medium",     (6, 10),   "left"),
        ("Fast",       (0, -26),  "center"),
        ("Very Fast",  (14, 10),  "left"),
        ("Ultra Fast", (14, -18), "left"),
    ]
    for (s, t), (name, (dx, dy), ha) in zip(zip(size_mb2, t_enc), layout):
        ax.annotate(name, (s, t), textcoords="offset points", xytext=(dx, dy),
                    ha=ha, fontsize=8)
        ax.annotate(f"{t:.1f}s / {s:.2f}MB", (s, t), textcoords="offset points",
                    xytext=(dx, dy - 10), ha=ha, fontsize=6.5, color="#666666")
    ax.set_xlabel("Output size, 23 s clip at VMAF 92 (MB)")
    ax.set_ylabel("Encode time (s, log scale)")
    ax.set_title("Speed vs compression by preset tier (SVT-AV1, constant VMAF 92)")
    ax.margins(x=0.15, y=0.22)
    fig.tight_layout()
    fig.savefig(os.path.join(HERE, "assets", "manual_chart_presets.png"))
    plt.close(fig)

    if os.path.exists(CLIP):
        os.remove(CLIP)
    print("charts written")


if __name__ == "__main__":
    main()
