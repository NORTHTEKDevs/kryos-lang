//! `kryos test` keeps a test file that does not compile visible as one
//! `<stem> (does not compile)` entry in every mode: a filter never selects it
//! away, `--list` shows it, and a run reports it as failed (v1.6 F1, F2).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PLACEHOLDER: &str = "broken (does not compile)";

fn suite(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kryos_testcmd_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("good.kry"), "@test\nfn t_good() {\n    assert(1 + 1 == 2)\n}\n").unwrap();
    std::fs::write(dir.join("broken.kry"), "@test\nfn t_broken() {\n    let x: i64 = \"no\"\n}\n").unwrap();
    dir
}

fn kryos(args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kryos"));
    cmd.args(args);
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
    for (var, lib) in [("KRYOS_RT_LIB", "kryos_rt"), ("KRYOS_STDLIB_NATIVE_LIB", "kryos_stdlib_native")] {
        let name = if cfg!(windows) { format!("{lib}.lib") } else { format!("lib{lib}.a") };
        if let Some(p) = ["debug", "release"].iter().map(|p| target.join(p).join(&name)).find(|p| p.is_file()) {
            cmd.env(var, p);
        }
    }
    cmd.output().expect("run kryos")
}

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

#[test]
fn list_shows_the_placeholder_with_and_without_a_filter() {
    let dir = suite("list");
    let d = dir.to_string_lossy();
    for args in [vec!["test", "--list", "--path", &d], vec!["test", "--list", "--path", &d, "--filter", "t_good"]] {
        let o = kryos(&args);
        let out = String::from_utf8_lossy(&o.stdout).to_string();
        assert!(out.lines().any(|l| l == PLACEHOLDER), "{args:?}: {}", text(&o));
    }
}

#[test]
fn a_filtered_run_still_fails_on_the_placeholder() {
    let dir = suite("filter");
    let o = kryos(&["test", "--path", &dir.to_string_lossy(), "--filter", "t_good"]);
    let all = text(&o);
    assert_eq!(o.status.code(), Some(1), "{all}");
    assert!(all.contains(PLACEHOLDER), "{all}");
    assert!(all.contains("t_good"), "{all}");
}

#[test]
fn json_reports_the_placeholder_as_failed() {
    let dir = suite("json");
    for extra in [vec![], vec!["--filter", "t_good"]] {
        let d = dir.to_string_lossy();
        let mut args = vec!["test", "--path", &d, "--format", "json"];
        args.extend(extra.iter());
        let o = kryos(&args);
        assert_eq!(o.status.code(), Some(1), "{}", text(&o));
        let out = String::from_utf8_lossy(&o.stdout).to_string();
        let events: Vec<&str> = out.lines().filter(|l| l.contains(PLACEHOLDER)).collect();
        assert!(events.iter().any(|l| l.contains("\"failed\"")), "{args:?}: {events:?}\n{}", text(&o));
    }
}
