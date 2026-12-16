use qfind_core::{segment::flag, store};
use qfind_scan::scan;
use std::{fs, process::Command, sync::atomic::{AtomicBool, Ordering}};
use windows_sys::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN};

#[test]
fn local_tree_and_worker() {
    let temp = std::env::temp_dir();
    assert!(temp.to_str().unwrap().to_ascii_uppercase().starts_with("C:\\"));
    let base = temp.join(format!("qfind-scan-{}", std::process::id()));
    fs::create_dir(&base).unwrap();
    let root = base.join("tree");
    let nested = root.join("Docs").join("sub");
    fs::create_dir_all(&nested).unwrap();
    let korean = nested.join("문서.txt");
    fs::write(&korean, b"hello").unwrap();
    let hidden = root.join("hidden");
    fs::write(&hidden, b"x").unwrap();
    let wide: Vec<_> = hidden.to_str().unwrap().encode_utf16().chain([0]).collect();
    assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_HIDDEN) }, 0);
    let link = root.join("junction");
    let junction = Command::new("cmd.exe").args(["/d", "/c", "mklink", "/J", "junction", "Docs"])
        .current_dir(&root).output().is_ok_and(|o| o.status.success());
    eprintln!("junction created = {junction}");
    let path = root.to_str().unwrap();
    let prefix = root.components().count() - 2;
    let cancel = AtomicBool::new(false);
    let (seg, r) = scan(path, &cancel, |_| {}).unwrap();
    assert_eq!(r.items, (prefix + 4 + junction as usize) as u64);
    assert_eq!(r.dir_errors, 0);
    assert!(!r.cancelled);
    let find = |p: &std::path::Path| (0..seg.len() as u32)
        .find(|&i| seg.display_path(i).as_deref() == p.to_str()).unwrap();
    assert_eq!(seg.size(find(&korean)), 5);
    assert!(seg.mtime(find(&korean)) > 0);
    assert_eq!(seg.flags(find(&hidden)) & flag::HIDDEN, flag::HIDDEN);
    assert!(seg.is_dir(find(&nested)));
    assert!(find(&hidden) < find(&nested));
    if junction {
        assert!(seg.is_dir(find(&link)));
        assert!(scan(link.to_str().unwrap(), &cancel, |_| {}).is_err());
        fs::remove_dir(link).unwrap();
    }
    let (_, partial) = scan(path, &cancel, |n| {
        if n > prefix as u64 { cancel.store(true, Ordering::Relaxed); }
    }).unwrap();
    assert!(partial.cancelled && partial.items < r.items);

    let extra = root.join("extra");
    fs::create_dir(&extra).unwrap();
    for i in 0..30 { fs::write(extra.join(i.to_string()), b"x").unwrap(); }
    let out = base.join("tree.idx");
    let side = base.join("tree.idx.suspect");
    let worker = |dir: &std::path::Path| Command::new(env!("CARGO_BIN_EXE_qfind-scan-worker"))
        .arg(dir).arg(&out).output().unwrap();
    let run = || {
        let result = worker(&root);
        assert!(result.status.success(), "{:?}", result);
        let text = String::from_utf8(result.stdout).unwrap();
        assert!(text.starts_with("P ") && text.lines().last().unwrap().starts_with("D "));
        text.contains("S item_count")
    };
    assert!(!run());
    let original = fs::read(&out).unwrap();
    fs::remove_dir_all(&extra).unwrap();
    assert_eq!(worker(&extra).status.code(), Some(2));
    assert!(run() && side.exists());
    assert_eq!(fs::read(&out).unwrap(), original);
    assert!(!run() && !side.exists());
    let (vol, h) = store::load(&out).unwrap().unwrap();
    assert_eq!(vol.seg.len(), prefix + 4);
    assert_eq!(vol.frns.entries().count(), 0);
    assert_eq!((h.journal_id, h.next_usn, h.event_seq), (0, 0, 0));
    assert!(h.generation > 0);
    fs::remove_dir_all(base).unwrap();
}
