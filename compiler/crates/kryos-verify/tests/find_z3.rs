//! P2 security review B: `find_z3` must never resolve the solver through a
//! relative PATH entry (`.` or an empty entry), which names the current,
//! possibly untrusted, directory. Its own test binary: it changes the
//! process environment and working directory.

use kryos_verify::find_z3;

#[test]
fn relative_path_entries_and_relative_kryos_z3_are_ignored() {
    let dir = std::env::temp_dir().join(format!("kryos_find_z3_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let exe = if cfg!(windows) { "z3.exe" } else { "z3" };
    std::fs::write(dir.join(exe), b"planted").expect("plant");
    std::env::set_current_dir(&dir).expect("cd");
    std::env::remove_var("KRYOS_Z3");
    let path = std::env::join_paths([std::path::PathBuf::from("."), std::path::PathBuf::from("")]).expect("join");
    std::env::set_var("PATH", &path);
    assert_eq!(find_z3(), None, "resolved through a relative PATH entry");
    std::env::set_var("KRYOS_Z3", exe);
    assert_eq!(find_z3(), None, "a relative KRYOS_Z3 resolves against the current directory");
    let abs = dir.join(exe);
    std::env::set_var("KRYOS_Z3", &abs);
    assert_eq!(find_z3(), Some(abs));
}
