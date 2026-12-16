use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn with_watch(name: &str, args: &[&str], test: impl FnOnce(&Path, &mpsc::Receiver<String>)) -> PathBuf {
    let root = std::env::temp_dir().join(format!("qfind-watch-{name}-{}", std::process::id()));
    assert!(root.to_string_lossy().to_ascii_lowercase().starts_with("c:\\"));
    std::fs::create_dir(&root).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_qfind-watch-worker"))
        .arg(&root)
        .args(args)
        .stdout(Stdio::piped())
        .spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() { break }
        }
    });
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(&root, &rx)));
    let _ = child.kill();
    child.wait().unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    if let Err(e) = result { std::panic::resume_unwind(e) }
    root
}

fn wait_for(rx: &mpsc::Receiver<String>, prefix: &str, suffix: &str) {
    let start = Instant::now();
    loop {
        let left = Duration::from_secs(8).saturating_sub(start.elapsed());
        let line = rx.recv_timeout(left).unwrap_or_else(|_| panic!("missing {prefix} ... {suffix}"));
        if line.starts_with(prefix) && line.ends_with(suffix) { break }
    }
}

#[test]
fn recursive_notifications() {
    let root = with_watch("recursive", &[], |root, rx| {
        let wait = |prefix, suffix| wait_for(rx, prefix, suffix);
        wait("H", "");
        wait("H", ""); // Idle timeout must keep the original request armed.
        let dir = root.join("nested");
        std::fs::create_dir(&dir).unwrap();
        wait("A\td\t", "\tnested");
        let a = dir.join("a");
        let b = dir.join("b");
        std::fs::File::create(&a).unwrap();
        wait("A\tf\t", "\tnested\\a");
        std::fs::write(&a, b"abcd").unwrap();
        wait("M\t4\t", "\tnested\\a");
        std::fs::rename(&a, &b).unwrap();
        wait("N\tnested\\a\tnested\\b", "");
        std::fs::remove_file(&b).unwrap();
        wait("D\tnested\\b", "");
        std::fs::remove_dir(&dir).unwrap();
        wait("D\tnested", "");
    });
    let status = Command::new(env!("CARGO_BIN_EXE_qfind-watch-worker"))
        .arg(&root).status().unwrap();
    assert_eq!(status.code(), Some(2));
}

#[test]
fn restat_reports_growth_without_modified_notifications() {
    with_watch("restat", &["--names-only"], |root, rx| {
        wait_for(rx, "H", "");
        let file = root.join("upload");
        std::fs::File::create(&file).unwrap();
        wait_for(rx, "A\tf\t0\t", "\tupload");
        std::fs::write(&file, b"abcd").unwrap();
        wait_for(rx, "M\t4\t", "\tupload");
    });
}
