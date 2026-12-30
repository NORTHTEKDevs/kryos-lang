//! Per-stage wall-clock timing for the edit-to-run benchmarks
//! (`docs/benchmarks/edit-to-run.md`). Off unless `KRYOS_TIME_STAGES=1`;
//! when on, each stage prints `kryos-time: <stage> <ms>ms` to stderr.

use std::cell::Cell;
use std::sync::OnceLock;
use std::time::Instant;

thread_local! {
    static START: Cell<Option<Instant>> = const { Cell::new(None) };
    static LAST: Cell<Option<Instant>> = const { Cell::new(None) };
}

fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("KRYOS_TIME_STAGES").is_ok_and(|v| v == "1"))
}

/// Begin a timed compile on this thread: later `mark`s measure from here.
pub fn start() {
    if enabled() {
        let now = Instant::now();
        START.with(|s| s.set(Some(now)));
        LAST.with(|l| l.set(Some(now)));
    }
}

/// Print the time since the previous mark (or `start`) under `stage`.
pub fn mark(stage: &str) {
    if !enabled() {
        return;
    }
    let now = Instant::now();
    let since = LAST.with(|l| l.replace(Some(now))).unwrap_or(now);
    eprintln!("kryos-time: {stage} {:.2}ms", ms(now - since));
}

/// Print the time since `start` as the `total` stage.
pub fn total() {
    if !enabled() {
        return;
    }
    let now = Instant::now();
    let since = START.with(|s| s.get()).unwrap_or(now);
    eprintln!("kryos-time: total {:.2}ms", ms(now - since));
}

fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}
