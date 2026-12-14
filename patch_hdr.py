import io

def patch(path, edits):
    s = io.open(path, encoding="utf-8", newline="").read()
    crlf = "\r\n" in s
    for old, new in edits:
        if crlf:
            old = old.replace("\n", "\r\n")
            new = new.replace("\n", "\r\n")
        n = s.count(old)
        assert n >= 1, (path, old[:60], n)
        s = s.replace(old, new)
    io.open(path, "w", encoding="utf-8", newline="").write(s)
    print("patched", path)

patch("src/quality.rs", [
    ("""    vmaf_threads: usize,
    vmaf_model: Option<&str>,
) -> Result<ChunkScore, String> {
    match backend {
        // VMAF: parse per-frame scores from the JSON log so static frames don't mask action spikes.
        MetricBackend::VmaF => run_vmaf_compare(encoded, ref_path, ten_bit, log, cancelled, registry, cwd, vmaf_threads, vmaf_model),""",
     """    vmaf_threads: usize,
    vmaf_model: Option<&str>,
    /// Per-input colorimetry overrides (``-color_primaries`` etc.): the v1.1.8 HDR
    /// models refuse pictures without explicit primaries/transfer/matrix.
    color_flags: &[String],
) -> Result<ChunkScore, String> {
    match backend {
        // VMAF: parse per-frame scores from the JSON log so static frames don't mask action spikes.
        MetricBackend::VmaF => run_vmaf_compare(encoded, ref_path, ten_bit, log, cancelled, registry, cwd, vmaf_threads, vmaf_model, color_flags),"""),
    ("""fn run_vmaf_compare(encoded: &str, ref_path: &str, ten_bit: bool, log: &crate::ffmpeg::CmdLog, cancelled: Option<&std::sync::atomic::AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>, cwd: &std::path::Path, vmaf_threads: usize, vmaf_model: Option<&str>) -> Result<ChunkScore, String> {""",
     """fn run_vmaf_compare(encoded: &str, ref_path: &str, ten_bit: bool, log: &crate::ffmpeg::CmdLog, cancelled: Option<&std::sync::atomic::AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>, cwd: &std::path::Path, vmaf_threads: usize, vmaf_model: Option<&str>, color_flags: &[String]) -> Result<ChunkScore, String> {"""),
    ("""    let cmd: Vec<String> = vec![
        ff, "-hide_banner".into(), "-loglevel".into(), "error".into(), "-y".into(),
        "-threads".into(), vmaf_t.to_string(), "-filter_complex_threads".into(), vmaf_t.to_string(),
        "-i".into(), ref_path.into(), "-i".into(), encoded.into(),
        "-filter_complex".into(), fc.clone(), "-f".into(), "null".into(), "-".to_string(),
    ];""",
     """    let mut cmd: Vec<String> = vec![
        ff, "-hide_banner".into(), "-loglevel".into(), "error".into(), "-y".into(),
        "-threads".into(), vmaf_t.to_string(), "-filter_complex_threads".into(), vmaf_t.to_string(),
    ];
    // HDR models demand explicit colorimetry on both inputs: the flags precede each -i.
    for p in [ref_path, encoded] {
        cmd.extend(color_flags.iter().cloned());
        cmd.push("-i".into());
        cmd.push((*p).into());
    }
    cmd.extend(["-filter_complex".into(), fc.clone(), "-f".into(), "null".into(), "-".to_string()]);"""),
])

patch("src/ffmpeg.rs", [
    ("""    /// `-svtav1-params` fragments for this metadata (merged with `:` by the caller).""",
     """    /// Per-input colorimetry overrides for libvmaf: the v1.1.8 HDR models refuse pictures
    /// without explicit primaries/transfer/matrix, so force the source's own tags (with
    /// bt2020 fallbacks) on both compared inputs. Empty for SDR sources.
    pub fn vmaf_color_flags(&self) -> Vec<String> {
        if !self.is_hdr() { return Vec::new(); }
        let mut out = Vec::new();
        out.extend(["-color_primaries".to_string(), self.color_primaries.clone().unwrap_or_else(|| "bt2020".into())]);
        out.extend(["-color_trc".to_string(), self.color_transfer.clone().unwrap_or_else(|| "smpte2084".into())]);
        out.extend(["-colorspace".to_string(), self.color_space.clone().unwrap_or_else(|| "bt2020nc".into())]);
        out.extend(["-color_range".to_string(), self.color_range.clone().unwrap_or_else(|| "tv".into())]);
        out
    }

    /// `-svtav1-params` fragments for this metadata (merged with `:` by the caller)."""),
])

patch("src/chunk_encode.rs", [
    ("""vmaf_threads, vmaf_model) {""",
     """vmaf_threads, vmaf_model, &hdr.vmaf_color_flags()) {"""),
    ("""            1,
            None,
        ) {""",
     """            1,
            None,
            &[],
        ) {"""),
])

patch("src/engine.rs", [
    ("""    let hdr = ffmpeg::probe_hdr(input, log, cancelled, registry);""",
     """    let hdr = ffmpeg::probe_hdr(input, log, cancelled, registry);
    // HDR sources: the v1.1.8 HDR models (compiled into libvmaf) replace the SDR family;
    // they also require explicit colorimetry flags on the compared inputs (vmaf_color_flags).
    let vmaf_model = if hdr.is_hdr() && matches!(backend, crate::quality::MetricBackend::VmaF) {
        if src.as_ref().map(|s| s.height).unwrap_or(0) >= 2000 { Some("version=hdr_vmaf_v1.1.8_3d0h_2160") } else { Some("version=hdr_vmaf_v1.1.8_3d0h") }
    } else {
        vmaf_model
    };"""),
    ("""vcwd.as_path(), chunk_encode::physical_core_count().clamp(1, 4), vmaf_model)""",
     """vcwd.as_path(), chunk_encode::physical_core_count().clamp(1, 4), vmaf_model, &hdr.vmaf_color_flags())"""),
])
print("all ok")