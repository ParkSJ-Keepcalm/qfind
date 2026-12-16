use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[test]
fn recursive_notifications() {
    let root = std::env::temp_dir().join(format!("qfind-watch-{}", std::process::id()));
    assert!(root.to_string_lossy().to_ascii_lowercase().starts_with("c:\\"));
    std::fs::create_dir(&root).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_qfind-watch-worker"))
        .arg(&root)
        .stdout(Stdio::piped())
        .spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() { break }
        }
    });
    let wait = |prefix: &str, suffix: &str| {
        let start = Instant::now();
        loop {
            let left = Duration::from_secs(8).saturating_sub(start.elapsed());
            let line = rx.recv_timeout(left).unwrap_or_else(|_| panic!("missing {prefix} ... {suffix}"));
            if line.starts_with(prefix) && line.ends_with(suffix) { break }
        }
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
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
    }));
    let _ = child.kill();
    child.wait().unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_qfind-watch-worker"))
        .arg(&root).status().unwrap();
    assert_eq!(status.code(), Some(2));
    if let Err(e) = result { std::panic::resume_unwind(e) }
}
