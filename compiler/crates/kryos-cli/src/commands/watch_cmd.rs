//! `kryos watch <file>` - auto-rebuild + re-run on source change.
//!
//! Polls, every 250ms, the mtime of the file and of every module the last
//! compile read (imported modules and the stdlib included). On change:
//! type-check (`kryos check`) or compile and run, in the default capability
//! mode (`inferred`), exactly as the one-shot commands do. Designed to avoid
//! an external `notify` crate dependency, so the dev-loop works on every
//! supported platform without extra deps.
//!
//! `KRYOS_WATCH_MAX_ITERATIONS=N` (a test hook) stops after N compiles.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone)]
pub struct WatchOptions {
    pub file: String,
    /// Poll interval in milliseconds. Default 250.
    pub interval_ms: Option<u64>,
    /// Run command: "run" (default) or "check" (skip execution).
    pub run: String,
}

/// The watched files with the mtime each had when last compiled.
type Snapshot = Vec<(PathBuf, Option<SystemTime>)>;

pub fn execute(opts: WatchOptions) -> Result<(), String> {
    let path = PathBuf::from(&opts.file);
    if !path.exists() {
        return Err(format!("kryos watch: '{}' does not exist", path.display()));
    }
    let interval = Duration::from_millis(opts.interval_ms.unwrap_or(250));

    eprintln!(
        "\x1b[1mkryos watch\x1b[0m {} (interval={}ms, action={})",
        path.display(),
        interval.as_millis(),
        opts.run
    );
    eprintln!("press Ctrl-C to exit");
    eprintln!();

    let mut session = kryos_driver::CompileSession::new();
    poll_loop(&path, interval, |p| invoke(p, &opts.run, &mut session))
}

/// Run `compile` on `path` now (so the user sees the current state), then
/// again whenever `path` or a module the last compile read changes. Loops
/// until Ctrl-C, or `KRYOS_WATCH_MAX_ITERATIONS` compiles.
pub fn poll_loop(path: &Path, interval: Duration, mut compile: impl FnMut(&Path)) -> Result<(), String> {
    let max_iterations: Option<u64> = std::env::var("KRYOS_WATCH_MAX_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok());
    let mut snapshot = compile_and_snapshot(path, &mut compile, &[(path.to_path_buf(), read_mtime(path))]);
    let mut iterations = 1;

    loop {
        if max_iterations.is_some_and(|max| iterations >= max) {
            return Ok(());
        }
        std::thread::sleep(interval);
        let current: Snapshot = snapshot.iter().map(|(p, _)| (p.clone(), read_mtime(p))).collect();
        if current != snapshot {
            eprintln!();
            eprintln!("\x1b[1m\x1b[33mwatch:\x1b[0m change detected at {}", format_clock());
            snapshot = compile_and_snapshot(path, &mut compile, &current);
            iterations += 1;
        }
    }
}

/// Compile `path`, then return what to watch next: the root and every module
/// that compile read. A file already in `before` keeps the mtime it had
/// before the compile started, so an edit made during the compile is still
/// seen as a change.
fn compile_and_snapshot(
    path: &Path,
    compile: &mut impl FnMut(&Path),
    before: &[(PathBuf, Option<SystemTime>)],
) -> Snapshot {
    compile(path);
    let mut files = vec![path.to_path_buf()];
    // Also every path a missing import was looked for at: creating the file
    // (no mtime -> an mtime) is a change.
    let read = kryos_driver::resolve::read_source_paths();
    for p in read.into_iter().chain(kryos_driver::resolve::missing_source_paths()) {
        if !files.iter().any(|f| same_file(f, &p)) {
            files.push(p);
        }
    }
    files
        .into_iter()
        .map(|f| {
            let known = before.iter().find(|(b, _)| same_file(b, &f)).map(|(_, m)| *m);
            let mtime = known.unwrap_or_else(|| read_mtime(&f));
            (f, mtime)
        })
        .collect()
}

fn same_file(a: &Path, b: &Path) -> bool {
    a == b || matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
}

fn read_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn invoke(path: &Path, action: &str, session: &mut kryos_driver::CompileSession) {
    let mode = kryos_driver::CapabilityMode::Inferred;
    let result = match action {
        "check" => super::check::execute_warm(&path.to_string_lossy(), mode, session),
        _ => super::run::execute_for_watch(&path.to_string_lossy(), mode, session),
    };
    match result {
        Ok(()) => eprintln!("\x1b[32mwatch:\x1b[0m ok"),
        Err(e) => eprintln!("\x1b[31mwatch:\x1b[0m {e}"),
    }
}

fn format_clock() -> String {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let secs_of_day = (now % 86_400) as i64;
    let h = secs_of_day / 3600;
    let mi = (secs_of_day % 3600) / 60;
    let s = secs_of_day % 60;
    format!("{h:02}:{mi:02}:{s:02} UTC")
}
