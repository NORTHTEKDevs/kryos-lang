use std::process::Command;

const PROGRAM: &str = "fn helper() -> str {\n    return file_read(\"x\")\n}\n\nfn pure() -> i64 {\n    return 1\n}\n\n@capabilities(fs:read)\nfn main() {\n    if pure() == 2 {\n        println(helper())\n    }\n}\n";

fn temp_program(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("kryos_cap_dual_{tag}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("p.kry");
    std::fs::write(&path, PROGRAM).expect("write program");
    path
}

fn kryos(args: &[&str], envs: &[(&str, &str)]) -> (String, i32) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kryos"));
    cmd.args(args)
        .env_remove("KRYOS_CAP_DUAL_RUN")
        .env_remove("KRYOS_CAP_DUAL_RUN_DROP")
        .env_remove("KRYOS_ROW_TRACE");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn kryos");
    (
        String::from_utf8_lossy(&out.stderr).to_string(),
        out.status.code().unwrap_or(-1),
    )
}

#[test]
fn layers_that_agree_check_clean_under_dual_run() {
    let p = temp_program("agree");
    let (stderr, code) = kryos(&["check", p.to_str().unwrap()], &[("KRYOS_CAP_DUAL_RUN", "1")]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(!stderr.contains("internal compiler error"), "stderr: {stderr}");
}

#[test]
fn a_forced_disagreement_is_an_internal_compiler_error_on_check() {
    let p = temp_program("force_check");
    let (stderr, code) = kryos(
        &["check", p.to_str().unwrap()],
        &[("KRYOS_CAP_DUAL_RUN", "1"), ("KRYOS_CAP_DUAL_RUN_DROP", "helper")],
    );
    assert_ne!(code, 0, "stderr: {stderr}");
    assert!(
        stderr.contains("internal compiler error: capability layers disagree: fn helper row={} checker={fs:read}"),
        "stderr: {stderr}"
    );
}

#[test]
fn a_forced_disagreement_is_an_internal_compiler_error_on_build() {
    let p = temp_program("force_build");
    let out = p.with_extension("out");
    let (stderr, code) = kryos(
        &["build", p.to_str().unwrap(), "-o", out.to_str().unwrap()],
        &[("KRYOS_CAP_DUAL_RUN", "1"), ("KRYOS_CAP_DUAL_RUN_DROP", "helper")],
    );
    assert_ne!(code, 0, "stderr: {stderr}");
    assert!(stderr.contains("internal compiler error: capability layers disagree: fn helper"), "stderr: {stderr}");
}

#[test]
fn the_drop_hook_is_inert_without_dual_run() {
    let p = temp_program("inert");
    let (stderr, code) = kryos(&["check", p.to_str().unwrap()], &[("KRYOS_CAP_DUAL_RUN_DROP", "helper")]);
    assert_eq!(code, 0, "stderr: {stderr}");
}
