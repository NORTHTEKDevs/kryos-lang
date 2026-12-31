//! `kryos watch <file>` - auto-rebuild + re-run on source change.
//!
//! Polls, every 250ms, the file and every module the last compile read
//! (imported modules and the stdlib included): its mtime and size, and its
//! content when the mtime is too recent to trust (see [`Stamp`]). On change:
//! type-check (`kryos check`) or compile and run, in the default capability
//! mode (`inferred`), exactly as the one-shot commands do. Designed to avoid
//! an external `notify` crate dependency, so the dev-loop works on every
//! supported platform without extra deps.
//!
//! `KRYOS_WATCH_MAX_ITERATIONS=N` (a test hook) stops after N compiles.

use std::hash::{Hash, Hasher};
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

/// A file's state when it was last compiled.
///
/// mtime and size are compared on every poll. A filesystem with coarse
/// timestamps (1 s, 2 s on FAT) gives an edit made in the same tick as the
/// snapshot the same mtime, so a file whose mtime lies within
/// [`RECENT`] of the snapshot also keeps a hash of its content, compared
/// when mtime and size match (v1.6 E6).
#[derive(Debug, Clone, PartialEq)]
struct Stamp {
    mtime: SystemTime,
    len: u64,
    hash: Option<u64>,
}

const RECENT: Duration = Duration::from_secs(3);

/// The watched files with the stamp each had when last compiled (`None`: it
/// did not exist).
type Snapshot = Vec<(PathBuf, Option<Stamp>)>;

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
    let mut snapshot = compile_and_snapshot(path, &mut compile, &[(path.to_path_buf(), stamp(path))]);
    let mut iterations = 1;

    loop {
        if max_iterations.is_some_and(|max| iterations >= max) {
            return Ok(());
        }
        std::thread::sleep(interval);
        if snapshot.iter().any(|(p, s)| changed(p, s.as_ref())) {
            let current: Snapshot = snapshot.iter().map(|(p, _)| (p.clone(), stamp(p))).collect();
            eprintln!();
            eprintln!("\x1b[1m\x1b[33mwatch:\x1b[0m change detected at {}", format_clock());
            snapshot = compile_and_snapshot(path, &mut compile, &current);
            iterations += 1;
        }
    }
}

/// Compile `path`, then return what to watch next: the root and every module
/// that compile read. A file already in `before` keeps the stamp it had
/// before the compile started, so an edit made during the compile is still
/// seen as a change.
fn compile_and_snapshot(path: &Path, compile: &mut impl FnMut(&Path), before: &[(PathBuf, Option<Stamp>)]) -> Snapshot {
    compile(path);
    let mut files = vec![path.to_path_buf()];
    // A project directory: its own mtime changes only when entries come and
    // go, so watch the manifest, `src/` and each source file in it (E4).
    if path.is_dir() {
        files.push(path.join("kryos.toml"));
        project_sources(&path.join("src"), &mut files);
    }
    // Also every path a missing import was looked for at: creating the file
    // (no stamp -> a stamp) is a change.
    let read = kryos_driver::resolve::read_source_paths();
    for p in read.into_iter().chain(kryos_driver::resolve::missing_source_paths()) {
        if !files.iter().any(|f| same_file(f, &p)) {
            files.push(p);
        }
    }
    files
        .into_iter()
        .map(|f| {
            let known = before.iter().find(|(b, _)| same_file(b, &f)).map(|(_, s)| s.clone());
            let s = known.unwrap_or_else(|| stamp(&f));
            (f, s)
        })
        .collect()
}

/// `dir` and, recursively, every directory and `.kry` file under it.
fn project_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    out.push(dir.to_path_buf());
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for p in paths {
        if p.is_dir() {
            project_sources(&p, out);
        } else if p.extension().is_some_and(|e| e == "kry") {
            out.push(p);
        }
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    a == b || matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
}

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?;
    let recent = SystemTime::now().duration_since(mtime).map_or(true, |age| age < RECENT);
    let hash = if recent && meta.is_file() { content_hash(path) } else { None };
    Some(Stamp { mtime, len: meta.len(), hash })
}

/// Whether `path` differs from `old`: existence, mtime or size, or (for a
/// stamp that kept one) the content.
fn changed(path: &Path, old: Option<&Stamp>) -> bool {
    let meta = std::fs::metadata(path).ok();
    match (old, meta) {
        (None, None) => false,
        (None, Some(_)) | (Some(_), None) => true,
        (Some(old), Some(meta)) => {
            meta.modified().ok() != Some(old.mtime)
                || meta.len() != old.len
                || old.hash.is_some_and(|h| content_hash(path) != Some(h))
        }
    }
}

fn content_hash(path: &Path) -> Option<u64> {
    let bytes = std::fs::read(path).ok()?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    Some(h.finish())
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
