use std::process::Command;

const PROGRAM: &str = "actor Counter {\n    n: i64,\n\n    fn bump() {\n        n = n + 1\n    }\n}\n\nfn helper() -> str {\n    return file_read(\"x\")\n}\n\nfn pure() -> i64 {\n    return 1\n}\n\n@capabilities(fs:read)\nfn main() {\n    let c = Counter()\n    c.bump()\n    println(helper())\n    println(to_string(pure()))\n}\n";

fn temp_program(tag: &str, src: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("kryos_dump_cap_{tag}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("p.kry");
    std::fs::write(&path, src).expect("write program");
    path
}

fn kryos(args: &[&str]) -> (String, String, i32) {
    let out = Command::new(env!("CARGO_BIN_EXE_kryos"))
        .args(args)
        .env_remove("KRYOS_ROW_TRACE")
        .output()
        .expect("spawn kryos");
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
        out.status.code().unwrap_or(-1),
    )
}

#[test]
fn dump_cap_types_prints_one_sorted_line_per_function_and_handler() {
    let p = temp_program("ok", PROGRAM);
    let (stdout, stderr, code) = kryos(&["check", "--dump-cap-types", p.to_str().unwrap()]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        vec![
            "fn helper = {fs:read}",
            "fn main = {fs:read}",
            "fn pure = {}",
            "handler Counter::bump = {}",
        ],
        "stderr: {stderr}"
    );
}

#[test]
fn dump_cap_types_keeps_the_checks_exit_code() {
    let bad = "fn main() {\n    println(file_read(\"x\"))\n}\n";
    let p = temp_program("bad", bad);
    let (stdout, _stderr, code) = kryos(&["check", "--dump-cap-types", p.to_str().unwrap()]);
    assert_ne!(code, 0);
    assert!(stdout.contains("fn main = {fs:read}"), "stdout: {stdout}");
}

#[test]
fn without_the_flag_nothing_is_printed_to_stdout() {
    let p = temp_program("quiet", PROGRAM);
    let (stdout, _stderr, code) = kryos(&["check", p.to_str().unwrap()]);
    assert_eq!(code, 0);
    assert_eq!(stdout, "");
}

#[test]
fn a_stdlib_callee_row_is_resolved_and_stdlib_functions_are_left_out() {
    let src = "use std::fs::{read_file}\nuse std::string::{repeat}\n\n@capabilities(fs:read)\nfn main() {\n    println(read_file(\"x\"))\n}\n\nfn pure() -> str {\n    return repeat(\"a\", 2)\n}\n";
    let p = temp_program("std", src);
    let (stdout, stderr, code) = kryos(&["check", "--dump-cap-types", p.to_str().unwrap()]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout.lines().collect::<Vec<_>>(), vec!["fn main = {fs:read}", "fn pure = {}"]);
}

#[test]
fn a_call_through_an_any_value_is_charged_unknown() {
    let src = "fn id(a: any) -> any { return a }\n\nfn app(f: any) {\n    let r = f(4)\n    println(to_string(r))\n}\n\n@capabilities(all)\nfn main() { app(id) }\n";
    let p = temp_program("any", src);
    let (stdout, stderr, code) = kryos(&["check", "--dump-cap-types", p.to_str().unwrap()]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.lines().any(|l| l == "fn app = {unknown->all}"), "stdout: {stdout}");
}
