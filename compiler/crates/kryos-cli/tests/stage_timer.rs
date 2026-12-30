use std::process::Command;

const PROGRAM: &str = "use std::string::{repeat}\n\nfn main() {\n    println(repeat(\"TIMED\", 1))\n}\n";

fn temp_program(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("kryos_stage_timer_{tag}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("timed.kry");
    std::fs::write(&path, PROGRAM).expect("write program");
    path
}

fn kryos_stderr(args: &[&str], timed: bool) -> (String, String, i32) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kryos"));
    cmd.args(args).env_remove("KRYOS_TIME_STAGES");
    // Test binaries are built without the runtime staticlibs `run` links
    // against; use the workspace's (a release build makes them).
    let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
    for (var, lib) in [("KRYOS_RT_LIB", "kryos_rt"), ("KRYOS_STDLIB_NATIVE_LIB", "kryos_stdlib_native")] {
        let file = if cfg!(windows) { format!("{lib}.lib") } else { format!("lib{lib}.a") };
        if let Some(p) = ["debug", "release"].iter().map(|p| target.join(p).join(&file)).find(|p| p.is_file()) {
            cmd.env(var, p);
        }
    }
    if timed {
        cmd.env("KRYOS_TIME_STAGES", "1");
    }
    let out = cmd.output().expect("spawn kryos");
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
        out.status.code().unwrap_or(-1),
    )
}

fn timed_stages(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .filter_map(|l| l.strip_prefix("kryos-time: "))
        .filter_map(|rest| rest.split_whitespace().next().map(str::to_string))
        .collect()
}

#[test]
fn stage_timer_lists_every_stage() {
    let path = temp_program("check");
    let p = path.to_str().unwrap();

    let (_, stderr, code) = kryos_stderr(&["check", p], true);
    assert_eq!(code, 0, "check failed: {stderr}");
    let stages = timed_stages(&stderr);
    for want in ["lex", "parse", "resolve", "types", "ownership", "capabilities", "total"] {
        assert!(stages.iter().any(|s| s == want), "check: no `{want}` stage in {stages:?}");
    }

    let (stdout, stderr, code) = kryos_stderr(&["run", p], true);
    assert_eq!(code, 0, "run failed: {stderr}");
    assert!(stdout.contains("TIMED"), "program output missing: {stdout}");
    let stages = timed_stages(&stderr);
    for want in [
        "lex", "parse", "resolve", "types", "ownership", "capabilities", "mir", "verify_own", "codegen",
        "link", "exec", "total",
    ] {
        assert!(stages.iter().any(|s| s == want), "run: no `{want}` stage in {stages:?}");
    }
    // Parts of a stage, reported inside it (their sum is part of the stage's own time).
    for want in ["mir.register", "mir.bodies", "mir.post", "codegen.translate", "codegen.define", "codegen.finish"] {
        assert!(stages.iter().any(|s| s == want), "run: no `{want}` part in {stages:?}");
    }
}

#[test]
fn stage_timer_is_silent_when_unset() {
    let path = temp_program("silent");
    let p = path.to_str().unwrap();
    for cmd in ["check", "run"] {
        let (_, stderr, code) = kryos_stderr(&[cmd, p], false);
        assert_eq!(code, 0, "{cmd} failed: {stderr}");
        assert!(!stderr.contains("kryos-time"), "{cmd} printed timings without the env var: {stderr}");
    }
}
