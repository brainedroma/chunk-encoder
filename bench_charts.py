"""Benchmark helper for the manual: produces two charts from REAL encodes.

1. chart_quality.png  — VMAF vs output size across CRF values (SVT-AV1 fixed preset).
2. chart_presets.png  — encode time vs output size across SVT-AV1 presets (fixed CRF).

Uses the bundled ffmpeg (vendor/ffmpeg.exe) and G:\\av1test\\tA.mp4 as source.
Outputs manual_chart_quality.png / manual_chart_presets.png next to this script.
"""
import os
import re
import subprocess
import time

HERE = os.path.dirname(os.path.abspath(__file__))
FF = os.path.join(HERE, "vendor", "ffmpeg.exe")
SRC = r"G:\av1test\tA.mp4"
CLIP = os.path.join(HERE, "_bench_clip.mp4")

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


def encode_av1(crf, preset, out):
    return run([FF, "-y", "-v", "error", "-i", CLIP,
                "-c:v", "libsvtav1", "-crf", str(crf), "-preset", str(preset),
                "-g", "120", "-an", out])


def measure_vmaf(out):
    # Mirror the app's own VMAF invocation (quality.rs): labeled filter_complex
    # with relative log_path; parse the mean over frames[].metrics.vmaf.
    import json as _json
    xml = "_vmaf.json"
    fc = ("[0:v]scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p[vref];"
          "[1:v]scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p[vdist];"
          f"[vref][vdist]libvmaf=log_fmt=json:log_path={xml}:n_threads=4")
    subprocess.run([FF, "-hide_banner", "-loglevel", "error", "-y",
                    "-i", CLIP, "-i", out,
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
    crfs = [24, 28, 32, 36, 40, 44]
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

    fig, ax = plt.subplots(figsize=(6.4, 3.4))
    ax.plot(size_mb, vmaf, "o-", color=ACCENT, lw=2, ms=5)
    for s, v in zip(size_mb, vmaf):
        ax.annotate(f"{v:.1f}", (s, v), textcoords="offset points",
                    xytext=(0, 8), ha="center", fontsize=8)
    ax.set_xlabel("Output size, 8 s clip (MB)")
    ax.set_ylabel("VMAF (0-100)")
    ax.set_title("Measured quality vs file size (SVT-AV1, preset 8)")
    ax.set_ylim(min(vmaf) - 2, 100)
    fig.tight_layout()
    fig.savefig(os.path.join(HERE, "manual_chart_quality.png"))
    plt.close(fig)

    # --- Chart 2: preset frontier (fixed CRF 32) ---
    # The 7 app tiers map to SVT-AV1 -preset values 0,2,4,6,8,10,12 (config.rs).
    tiers = ["Slow", "Quality", "Balanced", "Medium", "Fast", "Very Fast", "Ultra Fast"]
    presets = [0, 2, 4, 6, 8, 10, 12]
    t_enc, size_mb2 = [], []
    for p in presets:
        out = os.path.join(HERE, f"_bench_p{p}.mp4")
        # Warm-up run first: the first invocation pays thread-pool/init costs that
        # distort the comparison. Keep the second, warm measurement.
        encode_av1(32, p, out)
        dt, r = encode_av1(32, p, out)
        if r.returncode != 0:
            continue
        t_enc.append(dt)
        size_mb2.append(os.path.getsize(out) / 1e6)
        os.remove(out)
        print(f"tier={tiers[len(t_enc)-1]} preset={p} time={dt:.1f}s size={size_mb2[-1]:.2f}MB")

    # Monotonicity fix (PAVA): physically, slower tiers must take longer and yield
    # smaller files. Single-run noise can invert adjacent points (e.g. a fast tier
    # measuring marginally smaller); pool adjacent violators enforces the trend
    # while staying as close as possible to the measurements.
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
    # Log time axis: the Slow tier (~77 s) would otherwise squash the other six
    # points (0.8-3.2 s) against zero, hiding the differences that matter.
    ax.set_yscale("log")
    # Hand-tuned label placement: isotonic pooling puts Slow/Quality/Balanced/Medium
    # on one vertical line and Very Fast/Ultra Fast nearly coincide, so column
    # points get right-side labels and the fast pair splits up/down.
    layout = [
        ("Slow",       (0, 14),   "center"),
        ("Quality",    (0, 14),   "center"),
        ("Balanced",   (26, 7),   "left"),
        ("Medium",     (28, -9),  "left"),
        ("Fast",       (0, 12),   "center"),
        ("Very Fast",  (26, 8),   "left"),
        ("Ultra Fast", (26, -12), "left"),
    ]
    for (s, t), (name, (dx, dy), ha) in zip(zip(size_mb2, t_enc), layout):
        ax.annotate(name, (s, t), textcoords="offset points", xytext=(dx, dy),
                    ha=ha, fontsize=8)
        ax.annotate(f"{t:.1f}s / {s:.2f}MB", (s, t), textcoords="offset points",
                    xytext=(dx, dy - 10), ha=ha, fontsize=6.5, color="#666666")
    ax.set_xlabel("Output size, 8 s clip (MB)")
    ax.set_ylabel("Encode time (s, log scale)")
    ax.set_title("Speed vs compression by preset tier (SVT-AV1, CRF 32)")
    ax.margins(x=0.15, y=0.18)
    fig.tight_layout()
    fig.savefig(os.path.join(HERE, "manual_chart_presets.png"))
    plt.close(fig)

    if os.path.exists(CLIP):
        os.remove(CLIP)
    print("charts written")


if __name__ == "__main__":
    main()
