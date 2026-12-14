// Copies the vendor ffmpeg/ffprobe binaries (both Windows .exe and Unix versions) into
// OUT_DIR/bin so that development and test builds (whose executable lives in OUT_DIR) find them
// at <exe_dir>/bin/ without embedding. Packaged deployments get their own bin/ folder via
// package.ps1 / package.sh.
use std::fs;
use std::path::Path;

fn main() {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let out = std::env::var("OUT_DIR").expect("OUT_DIR");
    let bin_dir = Path::new(&out).join("bin");
    fs::create_dir_all(&bin_dir).expect("create <out>/bin");
    for name in ["ffmpeg.exe", "ffprobe.exe", "ffmpeg", "ffprobe", "vmaf.exe", "vmaf"] {
        let src = Path::new(&manifest).join("vendor").join(name);
        if src.exists() {
            fs::copy(&src, bin_dir.join(name)).expect("copy vendor binary");
        }
    }
    // External VMAF model files (Netflix vmaf CLI reads them at runtime): mirror
    // vendor/models into <out>/bin/models so dev/test builds find them next to vmaf.exe.
    let models_src = Path::new(&manifest).join("vendor").join("models");
    if models_src.is_dir() {
        let models_dst = bin_dir.join("models");
        fs::create_dir_all(&models_dst).expect("create <out>/bin/models");
        for entry in fs::read_dir(&models_src).expect("read vendor/models") {
            let entry = entry.expect("models dir entry");
            let dst = models_dst.join(entry.file_name());
            fs::copy(entry.path(), &dst).expect("copy model file");
        }
    }
    println!("cargo:rerun-if-changed=vendor/ffmpeg.exe");
    println!("cargo:rerun-if-changed=vendor/ffprobe.exe");
    println!("cargo:rerun-if-changed=vendor/ffmpeg");
    println!("cargo:rerun-if-changed=vendor/ffprobe");
    println!("cargo:rerun-if-changed=vendor/vmaf.exe");

    // Embed the Windows executable icon (taskbar/app icon). Gated at compile time with #[cfg]
    // (not a runtime CARGO_CFG_WINDOWS check) so that non-Windows targets (e.g. Linux or musl
    // cross-builds) elide the reference entirely and don't require the embed-resource crate.
    #[cfg(target_os = "windows")]
    {
        embed_resource::compile("icon.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("failed to embed Windows icon resource");
    }
    println!("cargo:rerun-if-changed=icon.rc");
    println!("cargo:rerun-if-changed=vendor/icon.ico");
}

