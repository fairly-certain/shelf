use std::env;
use std::path::Path;
use std::process::Command;

#[expect(
    clippy::disallowed_methods,
    reason = "build script queries clang for macOS compiler runtime library path"
)]
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let is_macos = env::var("CARGO_CFG_TARGET_OS").ok().as_deref() == Some("macos");
    let has_ort = env::var_os("CARGO_FEATURE_EMBED_ONNX").is_some()
        || env::var_os("CARGO_FEATURE_OAR_OCR").is_some();
    if !(is_macos && has_ort) {
        return;
    }

    // Prebuilt static `libort_sys` on macOS references `___isPlatformVersionAtLeast` from Apple's
    // clang compiler runtime (`libclang_rt.osx.a`), which `rustc` does not link by default.
    let Ok(output) = Command::new("clang").arg("--print-runtime-dir").output() else {
        return;
    };
    if !output.status.success() {
        return;
    }
    let dir = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !dir.is_empty() && Path::new(&dir).join("libclang_rt.osx.a").is_file() {
        println!("cargo:rustc-link-search=native={dir}");
        println!("cargo:rustc-link-lib=static=clang_rt.osx");
    }
}
