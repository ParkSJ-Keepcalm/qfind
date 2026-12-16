use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-env-changed=QFIND_PAYLOAD_DIR");
    let dir = PathBuf::from(
        env::var_os("QFIND_PAYLOAD_DIR").unwrap_or_else(|| "../../target/release".into()),
    );
    let dir = env::current_dir().unwrap().join(dir);
    for name in [
        "qfind",
        "qfind-svc",
        "qfind-scan-worker",
        "qfind-watch-worker",
        "qfind-content-worker",
    ] {
        let path = dir.join(format!("{name}.exe"));
        assert!(path.is_file(),"Missing {}. Run cargo build --release --workspace --exclude qfind-setup first or set QFIND_PAYLOAD_DIR.",path.display());
        println!("cargo:rerun-if-changed={}", path.display());
    }
    println!("cargo:rustc-env=QFIND_PAYLOAD_DIR={}", dir.display());
    for resource in ["setup.rc", "setup.manifest", "../app/qfind.ico"] {
        println!("cargo:rerun-if-changed={resource}");
    }
    let mut kits: Vec<_> = fs::read_dir(r"C:\Program Files (x86)\Windows Kits\10\bin")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path().join(r"x64\rc.exe"))
        .filter(|p| p.is_file())
        .collect();
    kits.sort();
    let res = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("setup.res");
    assert!(
        Command::new(kits.pop().unwrap_or_else(|| "rc.exe".into()))
            .args(["/nologo", "/fo"])
            .arg(&res)
            .arg("setup.rc")
            .status()
            .expect("Windows SDK rc.exe required")
            .success(),
        "setup.rc compilation failed"
    );
    println!("cargo:rustc-link-arg-bins=/MANIFEST:NO");
    println!("cargo:rustc-link-arg-bins={}", res.display());
}
