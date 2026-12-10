// Encoder catalog + availability detection. Supports all AV1 software and GPU encoders.

#[derive(Clone, Copy, PartialEq)]
pub enum EncKind {
    Software,
    Gpu,
}

impl std::fmt::Display for EncKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EncKind::Software => write!(f, "Software"),
            EncKind::Gpu => write!(f, "GPU"),
        }
    }
}

#[derive(Clone, Copy)]
pub struct Encoder {
    pub name: &'static str,   // ffmpeg encoder id used in -c:v
    pub kind: EncKind,
    pub label: &'static str,  // human readable display name
    #[allow(dead_code)]
    pub desc: &'static str,   // short description shown next to each menu item
}

/// Get the encoder catalog (software fast first, then GPU options). libsvtav1 is preferred default.
pub fn encoders() -> &'static [Encoder] {
    static ENCODERS: &[Encoder; 10] = &[
        Encoder { name: "libsvtav1",   kind: EncKind::Software, label: "SVT-AV1 (SW)",             desc: "Reference-quality software AV1 encoder; best quality per bit" },
        Encoder { name: "librav1e",    kind: EncKind::Software, label: "RaV1e (SW)",               desc: "Rust-based software AV1 encoder; fast, good quality" },
        Encoder { name: "libaom-av1",  kind: EncKind::Software, label: "AOM AV1 (SW)",             desc: "Official AOM reference encoder; very high quality but slow" },
        Encoder { name: "av1_nvenc",   kind: EncKind::Gpu,      label: "NVENC (NVIDIA GPU)",       desc: "NVIDIA hardware AV1 encode; fastest on RTX GPUs" },
        Encoder { name: "av1_qsv",     kind: EncKind::Gpu,      label: "QSV (Intel GPU/CPU)",      desc: "Intel Quick Sync hardware AV1 encode" },
        Encoder { name: "av1_amf",     kind: EncKind::Gpu,      label: "AMF (AMD GPU)",            desc: "AMD Advanced Media Framework hardware AV1 encode" },
        Encoder { name: "av1_d3d12va", kind: EncKind::Gpu,      label: "D3D12VA (GPU)",            desc: "Windows D3D12 Video hardware decode/encode path" },
        Encoder { name: "av1_mf",      kind: EncKind::Gpu,      label: "MediaFoundation",          desc: "Windows Media Foundation AV1 hardware encode" },
        Encoder { name: "av1_vaapi",   kind: EncKind::Gpu,      label: "VAAPI (GPU)",              desc: "Linux VAAPI hardware AV1 encode" },
        Encoder { name: "av1_vulkan",  kind: EncKind::Gpu,      label: "Vulkan (GPU)",             desc: "Cross-platform Vulkan video encode" },
    ];
    ENCODERS
}

/// Human-readable labels for the 8 speed tiers (index = tier). 0 = Slow/Best, 7 = Ultra Fast.
/// Tier 3 (`Balanced+`) is the default.
pub const PRESET_LABELS: [&str; 8] = ["Slow", "Quality", "Balanced", "Balanced+", "Medium", "Fast", "Very Fast", "Ultra Fast"];

/// Default speed tier applied when no setting overrides it: `Balanced+` (tier 3).
pub const DEFAULT_PRESET_IDX: usize = 3;

/// Label for a speed tier (clamped to the last entry when out of range).
pub fn preset_label(tier: usize) -> &'static str {
    PRESET_LABELS[tier.min(7)]
}

/// CLI flags implementing one speed tier for the given encoder id.
/// Tier 0 = Slow/Best, tier 7 = Ultra Fast. For encoders without a known preset scale nothing is returned, leaving behaviour unchanged.
pub fn preset_args(encoder: &str, tier: usize) -> Vec<String> {
    let t = tier.min(7);
    match encoder {
        "libsvtav1" => {
            // -preset: higher = faster (0 = slowest, 13 = fastest)
            let v = ["0", "2", "4", "5", "6", "8", "10", "12"][t];
            vec!["-preset".into(), v.into()]
        }
        "librav1e" => {
            // -speed: higher = faster (0 = slowest, 10 = fastest)
            let v = ["0", "1", "2", "3", "4", "6", "8", "10"][t];
            vec!["-speed".into(), v.into()]
        }
        "libaom-av1" => {
            // -cpu-used: lower = faster (0 = fastest, 8 = slowest/best)
            let v = ["8", "6", "5", "4", "4", "3", "2", "0"][t];
            vec!["-cpu-used".into(), v.into()]
        }
        "av1_nvenc" => {
            // -preset: p1 = fastest, p7 = slowest/best
            let v = ["p7", "p6", "p5", "p4", "p4", "p3", "p2", "p1"][t];
            vec!["-preset".into(), v.into()]
        }
        "av1_qsv" => {
            // -preset: p1 = slowest/best, p7 = fastest
            let v = ["p1", "p2", "p3", "p4", "p4", "p5", "p6", "p7"][t];
            vec!["-preset".into(), v.into()]
        }
        "av1_amf" => {
            // -preset: higher = faster (-1..100)
            let v = ["0", "17", "33", "42", "50", "67", "83", "100"][t];
            vec!["-preset".into(), v.into()]
        }
        "av1_d3d12va" => {
            // -me_precision: 0 = slowest, 4 = fastest (clamped range)
            let v = ["0", "0", "1", "1", "2", "3", "4", "4"][t];
            vec!["-me_precision".into(), v.into()]
        }
        "av1_mf" => {
            // -quality: higher = slower (0 = fastest, 100 = slowest)
            let v = ["100", "80", "60", "50", "40", "20", "10", "0"][t];
            vec!["-quality".into(), v.into()]
        }
        "av1_vaapi" => {
            // -rc_mode (best-effort mapping across the 8 tiers)
            let v = ["1", "1", "1", "2", "4", "3", "5", "6"][t];
            vec!["-rc_mode".into(), v.into()]
        }
        "av1_vulkan" => {
            // -quality: higher = slower (0 = fastest)
            let v = ["6", "5", "4", "3", "3", "2", "1", "0"][t];
            vec!["-quality".into(), v.into()]
        }
        _ => Vec::new(),
    }
}

impl std::fmt::Display for Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} [{}]", self.label, self.kind)
    }
}

/// Query the bundled ffmpeg build and return the list of AV1 encoders it can actually USE.
///
/// `ffmpeg -encoders` lists every wrapper compiled into the binary (`av1_nvenc`, `av1_qsv`,
/// `av1_amf`, `av1_d3d12va`, `av1_mf`, `av1_vulkan`, ...) even when the system lacks the
/// corresponding GPU or driver, so a listed encoder is only a candidate. Each candidate is
/// verified with a fast 1-frame null-sink test encode (3 s timeout); encoders whose probe
/// fails or hangs are reported as unavailable. When `-encoders` itself cannot be run, or no
/// candidate survives, the full catalogue is returned (the legacy optimistic behaviour).
pub fn detect_available(ffmpeg: &str, log: &crate::ffmpeg::CmdLog) -> Vec<String> {
    let out = crate::ffmpeg::run_cmd(&[ffmpeg.to_string(), "-hide_banner".to_string(), "-encoders".to_string()], log);
    if !out.0 {
        // Can't query the build; assume all catalogued encoders are present.
        return encoders().iter().map(|e| e.name.to_string()).collect();
    }
    let candidates: Vec<&'static str> = encoders()
        .iter()
        .filter(|e| has_encoder_id(&out.1, e.name))
        .map(|e| e.name)
        .collect();
    if candidates.is_empty() {
        encoders().iter().map(|e| e.name.to_string()).collect()
    } else {
        // Probe every candidate in parallel (each spawns its own ffmpeg, 3 s cap).
        let results = std::sync::Mutex::new(Vec::<(String, bool)>::new());
        std::thread::scope(|s| {
            for name in candidates {
                let results = &results;
                s.spawn(move || {
                    let ok = probe_encoder_runs(ffmpeg, name);
                    results.lock().unwrap().push((name.to_string(), ok));
                });
            }
        });
        let mut results = results.into_inner().unwrap_or_default();
        // Deterministic order: follow the catalogue, not the probe completion order.
        results.sort_by_key(|(name, _)| encoders().iter().position(|e| e.name == name.as_str()).unwrap_or(usize::MAX));
        let mut found: Vec<String> = Vec::new();
        let mut missing: Vec<String> = Vec::new();
        for (name, ok) in &results {
            if *ok {
                found.push(name.clone());
            } else {
                missing.push(name.clone());
            }
        }
        if found.is_empty() {
            return encoders().iter().map(|e| e.name.to_string()).collect::<Vec<String>>();
        }
        // Clean, reassuring startup summary: one green "Available" line plus a single muted
        // gray line listing the probed-but-unavailable encoders (instead of one orange
        // warning line per encoder). The saved-encoder fallback stays an orange GUI warning.
        let (avail_line, missing_line) = encoder_availability_summary(&found, &missing);
        crate::ffmpeg::log_success(log, avail_line);
        if let Some(line) = missing_line {
            crate::ffmpeg::log_push(log, line);
        }
        found
    }
}

/// Display brand without the parenthesised qualifier: "NVENC (NVIDIA GPU)" -> "NVENC".
fn short_label(label: &str) -> &str {
    label.split(" (").next().unwrap_or(label)
}

/// Format the startup encoder-availability summary from the probe results:
/// - green line `[ENCODERS] Available: SVT-AV1 (libsvtav1), RaV1e (librav1e), ...`
///   (display brand + the ffmpeg encoder id);
/// - single muted line `[ENCODERS] Not available on this system: NVENC, QSV, ...`
///   (`None` when nothing is missing).
pub fn encoder_availability_summary(available: &[String], unavailable: &[String]) -> (String, Option<String>) {
    let entry = |name: &str| encoders().iter().find(|e| e.name == name);
    let avail = available
        .iter()
        .map(|n| match entry(n) {
            Some(e) => format!("{} ({})", short_label(e.label), e.name),
            None => n.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let missing = if unavailable.is_empty() {
        None
    } else {
        let miss = unavailable
            .iter()
            .map(|n| match entry(n) {
                Some(e) => short_label(e.label).to_string(),
                None => n.clone(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!("[ENCODERS] Not available on this system: {}", miss))
    };
    (format!("[ENCODERS] Available: {}", avail), missing)
}

/// 1-frame null-sink test encode used to verify an encoder actually works on this system
/// (GPU encoders fail to initialise — or hang — without their GPU/driver). Returns true on
/// exit status 0, false on a failed probe, on the 3 s timeout, or when the process cannot
/// even be spawned (in which case the encoder is assumed usable, matching the legacy
/// optimistic behaviour).
fn probe_encoder_runs(ffmpeg: &str, encoder: &str) -> bool {
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    #[cfg(windows)]
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new(ffmpeg);
    cmd.args([
        "-hide_banner", "-loglevel", "error",
        "-f", "lavfi", "-i", "color=black:s=128x128:d=0.04",
        "-frames:v", "1", "-c:v", encoder, "-f", "null", "-",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    // CREATE_NO_WINDOW: the GUI is a windowed app, so every spawned child would otherwise
    // flash its own console window during the startup probe sweep.
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => return true,
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return true,
        }
    }
}

/// Does the ffmpeg -encoders output contain this encoder id as a distinct token?
/// Only exact whitespace-delimited tokens count: a substring match would false-positive on
/// longer names that end with this id (e.g. searching "av1_mf" matching "libav1_mf").
fn has_encoder_id(text: &str, id: &str) -> bool {
    text.split_whitespace().any(|tok| tok == id)
}

/// Pick a sensible default encoder: prefer SVT-AV1 (software reference); fall back to the first
/// available software encoder, then any available encoder.
pub fn default_encoder(available: &[String]) -> String {
    // 1) Prefer libsvtav1 when present.
    if available.iter().any(|a| a == "libsvtav1") {
        return "libsvtav1".to_string();
    }
    // 2) Otherwise prefer other software encoders (they keep quality high without GPU deps).
    for e in encoders() {
        if e.kind == EncKind::Software && available.iter().any(|a| a == &e.name) {
            return e.name.to_string();
        }
    }
    // 3) Fall back to whatever is available; last resort returns libsvtav1 (catalogue default).
    if let Some(first) = available.first() {
        return first.clone();
    }
    "libsvtav1".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_args_returns_expected_flags_for_all_encoders_and_tiers() {
        // (encoder, expected flag, expected value per tier 0..=7)
        let cases: &[(&str, &str, &[&str])] = &[
            ("libsvtav1", "-preset", &["0", "2", "4", "5", "6", "8", "10", "12"]),
            ("librav1e", "-speed", &["0", "1", "2", "3", "4", "6", "8", "10"]),
            ("libaom-av1", "-cpu-used", &["8", "6", "5", "4", "4", "3", "2", "0"]),
            ("av1_nvenc", "-preset", &["p7", "p6", "p5", "p4", "p4", "p3", "p2", "p1"]),
            ("av1_qsv", "-preset", &["p1", "p2", "p3", "p4", "p4", "p5", "p6", "p7"]),
            ("av1_amf", "-preset", &["0", "17", "33", "42", "50", "67", "83", "100"]),
            ("av1_d3d12va", "-me_precision", &["0", "0", "1", "1", "2", "3", "4", "4"]),
            ("av1_mf", "-quality", &["100", "80", "60", "50", "40", "20", "10", "0"]),
            ("av1_vaapi", "-rc_mode", &["1", "1", "1", "2", "4", "3", "5", "6"]),
            ("av1_vulkan", "-quality", &["6", "5", "4", "3", "3", "2", "1", "0"]),
        ];
        for &(encoder, flag, expected) in cases {
            for tier in 0..=7usize {
                let args = preset_args(encoder, tier);
                assert_eq!(args.len(), 2, "{} tier {}: expected 2 args, got {:?}", encoder, tier, args);
                assert_eq!(args[0].as_str(), flag, "{} tier {}: flag mismatch", encoder, tier);
                assert_eq!(args[1].as_str(), expected[tier], "{} tier {}: expected {}, got {}", encoder, tier, expected[tier], args[1]);
            }
        }
    }

    #[test]
    fn preset_args_clamps_tier_above_max() {
        // Tier beyond the last clamps to the fastest tier.
        let args = preset_args("libsvtav1", 99);
        assert_eq!(args, vec!["-preset".to_string(), "12".to_string()]);
    }

    #[test]
    fn preset_args_unknown_encoder_returns_empty() {
        assert!(preset_args("some_unknown_encoder", 0).is_empty());
        assert!(preset_args("some_unknown_encoder", 5).is_empty());
    }

    #[test]
    fn detect_available_probes_the_bundled_build_and_keeps_working_encoders() {
        let log: crate::ffmpeg::CmdLog = std::sync::Arc::new(std::sync::Mutex::new(crate::ffmpeg::LogStore::default()));
        let ff = crate::embed::ffmpeg_path();
        let available = detect_available(&ff.to_string_lossy(), &log);
        // The bundled build always carries the software reference encoder...
        assert!(available.iter().any(|a| a == "libsvtav1"), "libsvtav1 must be detected: {:?}", available);
        // ...and every reported encoder is a catalogue entry (no stray names).
        for a in &available {
            assert!(encoders().iter().any(|e| e.name == a), "unknown encoder reported: {}", a);
        }
        // The startup console gets the clean summary: one green "Available" line and NO
        // per-encoder orange warning lines.
        let entries = crate::ffmpeg::take_entries(&log);
        assert!(
            entries.iter().any(|e| e.msg.starts_with("[ENCODERS] Available:")),
            "green availability summary missing from the log: {:?}",
            entries.iter().map(|e| &e.msg).collect::<Vec<_>>()
        );
        assert!(
            !entries.iter().any(|e| e.msg.contains("1-frame probe failed")),
            "per-encoder warning lines must be gone: {:?}",
            entries.iter().map(|e| &e.msg).collect::<Vec<_>>()
        );
    }

    #[test]
    fn software_encoder_labels_use_the_short_sw_suffix() {
        // The closed dropdown button is width-capped, so the software labels carry the short
        // "(SW)" suffix instead of "(software)" and never truncate.
        let labels: Vec<&str> = encoders().iter().filter(|e| e.kind == EncKind::Software).map(|e| e.label).collect();
        assert!(labels.contains(&"SVT-AV1 (SW)"), "missing shortened label: {:?}", labels);
        assert!(labels.contains(&"RaV1e (SW)"), "missing shortened label: {:?}", labels);
        assert!(labels.contains(&"AOM AV1 (SW)"), "missing shortened label: {:?}", labels);
        assert!(!labels.iter().any(|l| l.contains("(software)")), "stale (software) label: {:?}", labels);
    }

    #[test]
    fn encoder_availability_summary_formats_green_and_muted_lines() {
        let av = vec!["libsvtav1".to_string(), "librav1e".to_string()];
        let miss = vec!["av1_nvenc".to_string(), "av1_qsv".to_string()];
        let (avail, missing) = encoder_availability_summary(&av, &miss);
        assert_eq!(avail, "[ENCODERS] Available: SVT-AV1 (libsvtav1), RaV1e (librav1e)");
        assert_eq!(
            missing.as_deref(),
            Some("[ENCODERS] Not available on this system: NVENC, QSV")
        );
        // An empty unavailable list produces no muted line at all.
        let (_, none) = encoder_availability_summary(&av, &[]);
        assert!(none.is_none());
    }

    #[test]
    fn probe_encoder_runs_accepts_working_and_rejects_bogus_encoders() {
        let ff = crate::embed::ffmpeg_path().to_string_lossy().into_owned();
        // A compiled-in software encoder completes the 1-frame probe...
        assert!(probe_encoder_runs(&ff, "libsvtav1"));
        // ...while an unknown id fails fast with a non-zero exit status.
        assert!(!probe_encoder_runs(&ff, "av1_does_not_exist"));
    }

    #[test]
    fn preset_labels_have_eight_tiers_and_default_is_balanced_plus() {
        assert_eq!(PRESET_LABELS.len(), 8);
        assert_eq!(preset_label(0), "Slow");
        assert_eq!(preset_label(1), "Quality");
        assert_eq!(preset_label(2), "Balanced");
        assert_eq!(preset_label(3), "Balanced+");
        assert_eq!(preset_label(4), "Medium");
        assert_eq!(preset_label(7), "Ultra Fast");
        assert_eq!(preset_label(99), "Ultra Fast");
        // The new default tier is Balanced+ (3) for every encoder.
        assert_eq!(DEFAULT_PRESET_IDX, 3);
        assert_eq!(preset_args("libsvtav1", DEFAULT_PRESET_IDX), vec!["-preset".to_string(), "5".to_string()]);
        assert_eq!(preset_args("librav1e", DEFAULT_PRESET_IDX), vec!["-speed".to_string(), "3".to_string()]);
        assert_eq!(preset_args("libaom-av1", DEFAULT_PRESET_IDX), vec!["-cpu-used".to_string(), "4".to_string()]);
        assert_eq!(preset_args("av1_nvenc", DEFAULT_PRESET_IDX), vec!["-preset".to_string(), "p4".to_string()]);
        assert_eq!(preset_args("av1_qsv", DEFAULT_PRESET_IDX), vec!["-preset".to_string(), "p4".to_string()]);
        assert_eq!(preset_args("av1_amf", DEFAULT_PRESET_IDX), vec!["-preset".to_string(), "42".to_string()]);
        assert_eq!(preset_args("av1_d3d12va", DEFAULT_PRESET_IDX), vec!["-me_precision".to_string(), "1".to_string()]);
        assert_eq!(preset_args("av1_mf", DEFAULT_PRESET_IDX), vec!["-quality".to_string(), "50".to_string()]);
        assert_eq!(preset_args("av1_vaapi", DEFAULT_PRESET_IDX), vec!["-rc_mode".to_string(), "2".to_string()]);
        assert_eq!(preset_args("av1_vulkan", DEFAULT_PRESET_IDX), vec!["-quality".to_string(), "3".to_string()]);
    }
}
