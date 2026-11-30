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
        Encoder { name: "libsvtav1",   kind: EncKind::Software, label: "SVT-AV1 (software)",       desc: "Reference-quality software AV1 encoder; best quality per bit" },
        Encoder { name: "librav1e",    kind: EncKind::Software, label: "RaV1e (software)",         desc: "Rust-based software AV1 encoder; fast, good quality" },
        Encoder { name: "libaom-av1",  kind: EncKind::Software, label: "AOM AV1 (software)",       desc: "Official AOM reference encoder; very high quality but slow" },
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

/// CLI flags implementing one speed tier (0 = Slow/Best, 1 = Balanced, 2 = Fast) for the given encoder id. For encoders without a known preset scale nothing is returned, leaving behaviour unchanged.
pub fn preset_args(encoder: &str, tier: usize) -> Vec<String> {
    match encoder {
        "libsvtav1" => {
            let v = match tier { 0 => "4", 1 => "6", _ => "8" };
            vec!["-preset".into(), v.into()]
        }
        "libaom-av1" => {
            let v = match tier { 0 => "2", 1 => "4", _ => "8" };
            vec!["-cpu-used".into(), v.into()]
        }
        "av1_qsv" => {
            let v = match tier { 0 => "p1", 1 => "p4", _ => "p7" };
            vec!["-preset".into(), v.into()]
        }
        "av1_nvenc" => {
            let v = match tier { 0 => "p4", 1 => "p6", _ => "p7" };
            vec!["-preset".into(), v.into()]
        }
        _ => Vec::new(),
    }
}

impl std::fmt::Display for Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} [{}]", self.label, self.kind)
    }
}

/// Query the bundled ffmpeg build and return the list of AV1 encoder names it actually supports.
pub fn detect_available(ffmpeg: &str, log: &crate::ffmpeg::CmdLog) -> Vec<String> {
    let out = crate::ffmpeg::run_cmd(&[ffmpeg.to_string(), "-hide_banner".to_string(), "-encoders".to_string()], log);
    if !out.0 {
        // Can't query the build; assume all catalogued encoders are present.
        return encoders().iter().map(|e| e.name.to_string()).collect();
    }
    let mut found: Vec<String> = Vec::new();
    for e in encoders() {
        if has_encoder_id(&out.1, &e.name) {
            found.push(e.name.to_string());
        }
    }
    if found.is_empty() {
        encoders().iter().map(|e| e.name.to_string()).collect::<Vec<String>>()
    } else {
        found
    }
}

/// Does the ffmpeg -encoders output contain this encoder id as a distinct token?
fn has_encoder_id(text: &str, id: &str) -> bool {
    text.split_whitespace()
        .any(|tok| tok == id)
        || text.lines().any(|l| {
            l.split_whitespace().any(|t| t == id)
                || l.trim_end_matches(|c: char| c.is_ascii_alphanumeric() == false).contains(&format!("{} ", id))
        })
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
