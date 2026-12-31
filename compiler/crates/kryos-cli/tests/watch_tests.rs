//! `kryos watch`, driven for a bounded number of iterations through the
//! `KRYOS_WATCH_MAX_ITERATIONS` test hook.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kryos_watch_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Start `kryos watch` on `file`, stopping after `iterations` compiles.
fn spawn_watch(file: &Path, action: &str, iterations: u32) -> (Child, Receiver<String>) {
    let file = file.to_string_lossy();
    spawn_kryos(&["watch", "--interval", "50", "--run", action, &file], iterations)
}

fn spawn_kryos(args: &[&str], iterations: u32) -> (Child, Receiver<String>) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kryos"));
    cmd.args(args)
        .env("KRYOS_WATCH_MAX_ITERATIONS", iterations.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // Test binaries are built without the runtime staticlibs `run` links
    // against; use the workspace's (a release build makes them).
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
    for (var, lib) in [("KRYOS_RT_LIB", "kryos_rt"), ("KRYOS_STDLIB_NATIVE_LIB", "kryos_stdlib_native")] {
        let name = if cfg!(windows) { format!("{lib}.lib") } else { format!("lib{lib}.a") };
        if let Some(p) = ["debug", "release"].iter().map(|p| target.join(p).join(&name)).find(|p| p.is_file()) {
            cmd.env(var, p);
        }
    }
    let mut child = cmd.spawn().expect("spawn kryos watch");
    let stderr = child.stderr.take().expect("stderr");
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    (child, rx)
}

/// Collect stderr lines until one is the result of an iteration
/// (`watch: ok` or `watch: <error>`); returns everything read.
fn until_iteration_done(rx: &Receiver<String>, seen: &mut Vec<String>) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if let Ok(line) = rx.recv_timeout(Duration::from_millis(200)) {
            let done = line.contains("watch:") && !line.contains("change detected");
            seen.push(line);
            if done {
                return;
            }
        }
    }
    panic!("watch produced no iteration result in 60s; stderr so far:\n{}", seen.join("\n"));
}

fn wait_exit(child: &mut Child, rx: &Receiver<String>, seen: &mut Vec<String>) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        while let Ok(line) = rx.try_recv() {
            seen.push(line);
        }
        if let Some(status) = child.try_wait().expect("try_wait") {
            std::thread::sleep(Duration::from_millis(100));
            while let Ok(line) = rx.try_recv() {
                seen.push(line);
            }
            return status.code().unwrap_or(-1);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("watch did not stop after its iteration limit; stderr:\n{}", seen.join("\n"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn watch_check_uses_default_capability_mode() {
    let dir = temp_dir("caps");
    let main = dir.join("main.kry");
    std::fs::write(&main, "fn main() {\n    println(env_get(\"HOME\"))\n}\n").unwrap();
    let (mut child, rx) = spawn_watch(&main, "check", 1);
    let mut seen = Vec::new();
    let code = wait_exit(&mut child, &rx, &mut seen);
    let all = seen.join("\n");
    assert_eq!(code, 0, "watch exit code; stderr:\n{all}");
    assert!(
        all.contains("E0505") && all.contains("requires `process`"),
        "an unannotated main reading the environment must be rejected as in `kryos check`; stderr:\n{all}"
    );
}

#[test]
fn watch_sees_imported_module_edit() {
    let dir = temp_dir("import");
    let main = dir.join("main.kry");
    let util = dir.join("util.kry");
    std::fs::write(&util, "fn answer() -> i64 {\n    return 1\n}\n").unwrap();
    std::fs::write(&main, "use util::{answer}\n\nfn main() {\n    println(to_string(answer()))\n}\n").unwrap();
    let (mut child, rx) = spawn_watch(&main, "check", 2);
    let mut seen = Vec::new();
    until_iteration_done(&rx, &mut seen);
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(&util, "fn answer() -> i64 {\n    return \"two\"\n}\n").unwrap();
    let code = wait_exit(&mut child, &rx, &mut seen);
    let all = seen.join("\n");
    assert_eq!(code, 0, "watch exit code; stderr:\n{all}");
    assert!(all.contains("change detected"), "an edit to an imported module must trigger a re-check; stderr:\n{all}");
    assert!(all.contains("error"), "the re-check must see the imported module's new (ill-typed) text; stderr:\n{all}");
}

#[test]
fn check_watch_sees_imported_module_edit() {
    let dir = temp_dir("check_import");
    let main = dir.join("main.kry");
    let util = dir.join("util.kry");
    std::fs::write(&util, "fn answer() -> i64 {\n    return 1\n}\n").unwrap();
    std::fs::write(&main, "use util::{answer}\n\nfn main() {\n    println(to_string(answer()))\n}\n").unwrap();
    let (mut child, rx) = spawn_kryos(&["check", "--watch", &main.to_string_lossy()], 2);
    let mut seen = Vec::new();
    until_iteration_done(&rx, &mut seen);
    std::thread::sleep(Duration::from_millis(400));
    std::fs::write(&util, "fn answer() -> i64 {\n    return \"two\"\n}\n").unwrap();
    let code = wait_exit(&mut child, &rx, &mut seen);
    let all = seen.join("\n");
    assert_eq!(code, 0, "check --watch exit code; stderr:\n{all}");
    assert!(all.contains("change detected"), "an edit to an imported module must trigger a re-check; stderr:\n{all}");
    assert!(all.contains("error"), "the re-check must see the imported module's new text; stderr:\n{all}");
}

/// v1.6 E4: `check --watch <project dir>` sees an edit to a source file in
/// place (a directory's own mtime changes only when entries come and go).
#[test]
fn check_watch_on_a_project_sees_a_source_edit() {
    let dir = temp_dir("check_project");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(dir.join("kryos.toml"), "[package]\nname = \"w\"\nversion = \"0.1.0\"\n").unwrap();
    std::fs::write(src.join("main.kry"), "fn main() {\n    println(\"a\")\n}\n").unwrap();
    std::fs::write(src.join("zz.kry"), "fn helper() -> i64 {\n    return 1\n}\n").unwrap();
    let (mut child, rx) = spawn_kryos(&["check", "--watch", &dir.to_string_lossy()], 2);
    let mut seen = Vec::new();
    until_iteration_done(&rx, &mut seen);
    std::thread::sleep(Duration::from_millis(400));
    std::fs::write(src.join("main.kry"), "fn main() {\n    let x: i64 = \"no\"\n}\n").unwrap();
    let code = wait_exit(&mut child, &rx, &mut seen);
    let all = seen.join("\n");
    assert_eq!(code, 0, "check --watch exit code; stderr:\n{all}");
    assert!(all.contains("change detected"), "an edit to src/main.kry must trigger a re-check; stderr:\n{all}");
    assert!(all.contains("E0100") || all.contains("mismatch"), "the re-check must read the new text; stderr:\n{all}");
}

/// v1.6 E6: an edit that leaves the mtime as it was (a 1 s filesystem, or a
/// tool restoring it) is still a change: the content is compared.
#[test]
fn watch_sees_an_edit_that_keeps_the_mtime() {
    let dir = temp_dir("same_mtime");
    let main = dir.join("main.kry");
    let util = dir.join("util.kry");
    std::fs::write(&util, "fn answer() -> i64 {\n    return 1\n}\n").unwrap();
    std::fs::write(&main, "use util::{answer}\n\nfn main() {\n    println(to_string(answer()))\n}\n").unwrap();
    let mtime = std::fs::metadata(&util).unwrap().modified().unwrap();
    let (mut child, rx) = spawn_watch(&main, "check", 2);
    let mut seen = Vec::new();
    until_iteration_done(&rx, &mut seen);
    std::thread::sleep(Duration::from_millis(300));
    // Same length, different text, old mtime.
    std::fs::write(&util, "fn answer() -> i64 {\n    return x\n}\n").unwrap();
    std::fs::File::options().write(true).open(&util).unwrap().set_modified(mtime).unwrap();
    let code = wait_exit(&mut child, &rx, &mut seen);
    let all = seen.join("\n");
    assert_eq!(code, 0, "watch exit code; stderr:\n{all}");
    assert!(all.contains("change detected"), "an edit keeping the mtime must trigger a re-check; stderr:\n{all}");
    assert!(all.contains("E0102") || all.contains("undefined"), "the re-check must read the new text; stderr:\n{all}");
}

#[test]
fn watch_survives_failing_program() {
    let dir = temp_dir("exit");
    let main = dir.join("main.kry");
    std::fs::write(&main, "fn main() {\n    exit(3)\n}\n").unwrap();
    let (mut child, rx) = spawn_watch(&main, "run", 2);
    let mut seen = Vec::new();
    until_iteration_done(&rx, &mut seen);
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(&main, "fn main() {\n    exit(4)\n}\n").unwrap();
    let code = wait_exit(&mut child, &rx, &mut seen);
    let all = seen.join("\n");
    assert_eq!(code, 0, "a program's exit code must not end the watcher; stderr:\n{all}");
    assert!(all.contains("change detected"), "second iteration missing; stderr:\n{all}");
    assert!(all.contains("exited with code 4"), "the program's exit code must be reported; stderr:\n{all}");
}

#[test]
fn watch_sees_import_created_after_failed_import() {
    let dir = temp_dir("missing_import");
    let main = dir.join("main.kry");
    let util = dir.join("util.kry");
    let _ = std::fs::remove_file(&util);
    std::fs::write(&main, "use util::{answer}\n\nfn main() {\n    println(to_string(answer()))\n}\n").unwrap();
    let (mut child, rx) = spawn_watch(&main, "check", 2);
    let mut seen = Vec::new();
    until_iteration_done(&rx, &mut seen);
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(&util, "fn answer() -> i64 {\n    return \"two\"\n}\n").unwrap();
    let code = wait_exit(&mut child, &rx, &mut seen);
    let all = seen.join("\n");
    assert_eq!(code, 0, "watch exit code; stderr:\n{all}");
    assert!(all.contains("change detected"), "creating the missing imported module must trigger a re-check; stderr:\n{all}");
    assert!(all.contains("mismatch") || all.contains("E0100"), "the re-check must read the new module; stderr:\n{all}");
}
