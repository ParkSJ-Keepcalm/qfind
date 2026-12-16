// Embed the manifest (common controls v6, per-monitor DPI, asInvoker) and
// the app icon (qfind.rc -> qfind.res, compiled with the SDK's rc.exe).
use std::path::PathBuf;
use std::process::Command;

fn rc_exe() -> Option<PathBuf> {
    let kits = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut found: Vec<PathBuf> = std::fs::read_dir(&kits)
        .ok()?
        .flatten()
        .map(|e| e.path().join("x64").join("rc.exe"))
        .filter(|p| p.exists())
        .collect();
    found.sort();
    found.pop()
}

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let out = std::env::var("OUT_DIR").unwrap();
    println!("cargo:rerun-if-changed=qfind.manifest");
    println!("cargo:rerun-if-changed=qfind.rc");
    println!("cargo:rerun-if-changed=qfind.ico");
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{dir}\\qfind.manifest");
    // Without rc.exe the app still builds, just with the default icon.
    if let Some(rc) = rc_exe() {
        let res = format!("{out}\\qfind.res");
        let ok = Command::new(rc)
            .args(["/nologo", "/fo", &res, "qfind.rc"])
            .current_dir(&dir)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            println!("cargo:rustc-link-arg-bins={res}");
        } else {
            println!("cargo:warning=rc.exe failed; building without the app icon");
        }
    }
}
