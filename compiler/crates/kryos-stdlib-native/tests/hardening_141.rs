//! 1.4.1 hardening pins (tests/known_failures/README.md, "Hardening deferred to 1.4.1").

use kryos_stdlib_native::process::kryos_dir_walk;

/// Make `link` a directory link to `target`: a symlink on Unix, a junction on
/// Windows (no privilege needed, and `path.is_dir()` follows it like a symlink).
fn dir_link(target: &std::path::Path, link: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .is_ok_and(|o| o.status.success())
    }
}

#[test]
fn dir_walk_does_not_follow_a_link_loop() {
    let root = std::env::temp_dir().join(format!("kryos_dirwalk_loop_{}", std::process::id()));
    let sub = root.join("a");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("f.txt"), b"x").unwrap();
    let link = sub.join("back");
    assert!(dir_link(&root, &link), "could not create a directory link");

    let p = root.to_string_lossy().into_owned();
    let n = kryos_dir_walk(p.as_ptr(), p.len() as i64, std::ptr::null_mut(), 0);

    // Remove the link itself first, never through it.
    #[cfg(windows)]
    let _ = std::fs::remove_dir(&link);
    #[cfg(unix)]
    let _ = std::fs::remove_file(&link);
    let _ = std::fs::remove_dir_all(&root);

    // a, a/f.txt, a/back: the link is listed, not walked.
    assert_eq!(n, 3, "dir_walk followed the link loop");
}
