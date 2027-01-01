// KRYOS_CHECK=1 makes `kryos build` stop after every check (parse, types,
// capabilities, MIR ownership verifier) and before code generation: it prints
// `checked` and exits 0, writes no artifact, and still fails on any error.
use std::path::{Path, PathBuf};
use std::process::Command;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kryos_check_env_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn build_checked(args: &[&str], cwd: &Path, check: Option<&str>) -> (String, String, i32) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kryos"));
    cmd.arg("build").args(args).current_dir(cwd).env("NO_COLOR", "1").env_remove("KRYOS_CHECK");
    if let Some(v) = check {
        cmd.env("KRYOS_CHECK", v);
    }
    let out = cmd.output().expect("spawn kryos");
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
        out.status.code().unwrap_or(-1),
    )
}

const CLEAN: &str = "fn main() {\n    println(\"hi\")\n}\n";

#[test]
fn clean_program_prints_checked_and_writes_nothing() {
    let dir = temp_dir("clean");
    std::fs::write(dir.join("ok.kry"), CLEAN).unwrap();
    for mode in [&["ok.kry", "--release", "-o", "ok.exe"][..], &["ok.kry", "-o", "ok.exe"][..]] {
        let (out, err, rc) = build_checked(mode, &dir, Some("1"));
        assert_eq!(rc, 0, "stderr: {err}");
        assert_eq!(out.trim(), "checked", "stdout: {out}");
        assert!(!err.contains("error"), "stderr: {err}");
        assert!(!dir.join("ok.exe").exists(), "KRYOS_CHECK=1 must not write the binary");
    }
}

#[test]
fn project_directory_is_checked() {
    let dir = temp_dir("proj");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("kryos.toml"), "[package]\nname = \"p\"\nversion = \"0.1.0\"\n").unwrap();
    std::fs::write(dir.join("src").join("main.kry"), CLEAN).unwrap();
    let (out, err, rc) = build_checked(&[".", "--release", "-o", "p.exe"], &dir, Some("1"));
    assert_eq!(rc, 0, "stderr: {err}");
    assert_eq!(out.trim(), "checked");
    assert!(!dir.join("p.exe").exists());
}

#[test]
fn type_error_still_fails_without_checked() {
    let dir = temp_dir("type");
    std::fs::write(dir.join("bad.kry"), "fn main() {\n    let x: i64 = \"s\"\n}\n").unwrap();
    let (out, err, rc) = build_checked(&["bad.kry", "--release"], &dir, Some("1"));
    assert_ne!(rc, 0);
    assert!(err.contains("error[E"), "stderr: {err}");
    assert!(!out.contains("checked"), "stdout: {out}");
}

#[test]
fn capability_error_is_e05xx_without_checked() {
    let dir = temp_dir("cap");
    let src = "@capabilities(compute)\nfn main() {\n    file_write(\"x.txt\", \"y\")\n}\n";
    std::fs::write(dir.join("cap.kry"), src).unwrap();
    let (out, err, rc) = build_checked(&["cap.kry", "--release"], &dir, Some("1"));
    assert_ne!(rc, 0);
    assert!(err.contains("error[E05"), "stderr: {err}");
    assert!(err.contains("requires"), "stderr: {err}");
    assert!(!out.contains("checked"));
    assert!(!dir.join("x.txt").exists());
}

#[test]
fn other_values_are_rejected_not_ignored() {
    let dir = temp_dir("val");
    std::fs::write(dir.join("ok.kry"), CLEAN).unwrap();
    let (out, err, rc) = build_checked(&["ok.kry", "--release", "-o", "ok.exe"], &dir, Some("yes"));
    assert_ne!(rc, 0);
    assert!(err.contains("KRYOS_CHECK"), "stderr: {err}");
    assert!(!out.contains("checked"));
    assert!(!dir.join("ok.exe").exists());
}
