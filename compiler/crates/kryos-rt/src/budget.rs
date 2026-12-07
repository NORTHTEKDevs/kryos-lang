//! Budget frames for the `@budget` function attribute.
//!
//! A function annotated `@budget(tokens = N, calls = M)` pushes a frame on
//! entry and pops back to its depth on every return. `std::llm` charges the
//! active frames around each model call: one call pre-charged before the
//! request, actual token usage after. Charging decrements EVERY active
//! frame, so an outer budget constrains everything nested under it.
//!
//! Frames are popped by depth (`kryos_budget_pop_to`), which makes unwinding
//! self-healing: if an exception skips an inner pop, the next outer pop
//! truncates past the leaked frames.
//!
//! G4 round 33: the frame STACK is per thread, but each frame's counters are
//! shared. A thread started under a budget (`spawn`, `parallel for`, a coop
//! task, an actor) inherits its creator's frames (`snapshot` / `install`), so
//! its charges count against the same limits - before, a worker thread started
//! with no frame and every charge was approved. Charges are serialized by one
//! lock so a check-then-decrement over several frames is atomic.

use std::cell::RefCell;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

struct Counters {
    tokens_left: AtomicI64,
    calls_left: AtomicI64,
    /// USD ceiling in micro-dollars (1 USD = 1_000_000). `i64::MAX` = unlimited.
    usd_micros_left: AtomicI64,
}

#[derive(Clone)]
pub(crate) struct Frame {
    /// Pushed by a user `extern` call of `kryos_budget_push*` (an ecosystem
    /// package managing its own frame), not by an `@budget` function. User
    /// code may pop only these (G4 round 5: `kryos_budget_pop_to(0)` from a
    /// user `extern` deleted the enclosing `@budget` limit).
    user: bool,
    c: Arc<Counters>,
}

thread_local! {
    static FRAMES: RefCell<Vec<Frame>> = const { RefCell::new(Vec::new()) };
}

/// Serializes every charge (check every frame, then decrement every frame).
static CHARGE: Mutex<()> = Mutex::new(());

fn charge_lock() -> std::sync::MutexGuard<'static, ()> {
    match CHARGE.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

/// The current thread's frames, for a thread it starts (G4 round 33).
pub(crate) fn snapshot() -> Vec<Frame> {
    FRAMES.with(|f| f.borrow().clone())
}

/// Install inherited frames as a new thread's own (G4 round 33).
pub(crate) fn install(frames: Vec<Frame>) {
    FRAMES.with(|f| *f.borrow_mut() = frames);
}

/// Push a budget frame. Negative limits mean "unlimited" for that axis.
/// Returns the depth BEFORE the push, for `kryos_budget_pop_to`.
/// (USD axis unlimited; see `kryos_budget_push_usd`.)
#[no_mangle]
pub extern "C" fn kryos_budget_push(tokens: i64, calls: i64) -> i64 {
    kryos_budget_push_usd(tokens, calls, -1)
}

/// Push a budget frame with a USD spend ceiling, in micro-dollars
/// (`@budget(usd=0.05)` lowers to `usd_micros = 50_000`). Negative limits mean
/// "unlimited" for that axis. Returns the depth BEFORE the push.
#[no_mangle]
pub extern "C" fn kryos_budget_push_usd(tokens: i64, calls: i64, usd_micros: i64) -> i64 {
    push_frame(tokens, calls, usd_micros, true)
}

/// The frame an `@budget` function pushes on entry (compiler-emitted only;
/// not declarable from user code without `ffi`).
#[no_mangle]
pub extern "C" fn kryos_budget_frame_push(tokens: i64, calls: i64, usd_micros: i64) -> i64 {
    push_frame(tokens, calls, usd_micros, false)
}

/// Truncate to `depth` on an `@budget` function's return (compiler-emitted
/// only). Pops every frame above `depth`, so unwinding stays self-healing.
#[no_mangle]
pub extern "C" fn kryos_budget_frame_pop(depth: i64) {
    FRAMES.with(|f| {
        let mut f = f.borrow_mut();
        let d = depth.max(0) as usize;
        if d < f.len() {
            f.truncate(d);
        }
    })
}

fn push_frame(tokens: i64, calls: i64, usd_micros: i64, user: bool) -> i64 {
    FRAMES.with(|f| {
        let mut f = f.borrow_mut();
        let depth = f.len() as i64;
        f.push(Frame {
            user,
            c: Arc::new(Counters {
                tokens_left: AtomicI64::new(if tokens < 0 { i64::MAX } else { tokens }),
                calls_left: AtomicI64::new(if calls < 0 { i64::MAX } else { calls }),
                usd_micros_left: AtomicI64::new(if usd_micros < 0 { i64::MAX } else { usd_micros }),
            }),
        });
        depth
    })
}

/// Pop user-pushed frames back to `depth` (idempotent; tolerates depths
/// above the current length, which arise after exception unwinds). Stops at
/// the first `@budget` frame: user code cannot lift a limit it is under.
#[no_mangle]
pub extern "C" fn kryos_budget_pop_to(depth: i64) {
    FRAMES.with(|f| {
        let mut f = f.borrow_mut();
        let d = depth.max(0) as usize;
        while f.len() > d && f.last().is_some_and(|fr| fr.user) {
            f.pop();
        }
    })
}

/// 1 when at least one budget frame is active on this thread.
#[no_mangle]
pub extern "C" fn kryos_budget_active() -> i64 {
    FRAMES.with(|f| if f.borrow().is_empty() { 0 } else { 1 })
}

/// Reserve one model call. Returns 0 and decrements every frame when all
/// frames have a call left; returns 1 (and charges nothing) when any frame
/// is out of calls.
#[no_mangle]
pub extern "C" fn kryos_budget_try_call() -> i64 {
    FRAMES.with(|f| {
        let f = f.borrow();
        let _g = charge_lock();
        if f.iter().any(|fr| fr.c.calls_left.load(Ordering::SeqCst) <= 0) {
            return 1;
        }
        for fr in f.iter() {
            fr.c.calls_left.fetch_sub(1, Ordering::SeqCst);
        }
        0
    })
}

/// Charge actual token usage against every active frame. Returns 1 when any
/// frame went negative (the budget is now exceeded — callers should throw so
/// agent loops stop), else 0. Usage is recorded either way: post-hoc charges
/// reflect tokens that were genuinely consumed.
#[no_mangle]
pub extern "C" fn kryos_budget_charge_tokens(tokens: i64) -> i64 {
    FRAMES.with(|f| {
        let f = f.borrow();
        let _g = charge_lock();
        let mut exceeded = 0;
        for fr in f.iter() {
            let left = fr.c.tokens_left.load(Ordering::SeqCst).saturating_sub(tokens.max(0));
            fr.c.tokens_left.store(left, Ordering::SeqCst);
            if left < 0 {
                exceeded = 1;
            }
        }
        exceeded
    })
}

/// Remaining (tokens, calls) of the tightest active frame, for
/// introspection from Kryos. Returns -1 axes when no frame is active.
#[no_mangle]
pub extern "C" fn kryos_budget_remaining_tokens() -> i64 {
    FRAMES.with(|f| f.borrow().iter().map(|fr| fr.c.tokens_left.load(Ordering::SeqCst)).min().unwrap_or(-1))
}

#[no_mangle]
pub extern "C" fn kryos_budget_remaining_calls() -> i64 {
    FRAMES.with(|f| f.borrow().iter().map(|fr| fr.c.calls_left.load(Ordering::SeqCst)).min().unwrap_or(-1))
}

/// Reserve a USD spend (micro-dollars) against every active frame.
/// REFUSE-BEFORE-SPEND: if charging `amount_micros` would push ANY active frame
/// below zero, returns 1 and charges NOTHING — the over-budget spend is refused
/// before it happens (the marquee "cap your cloud spend in dollars" guarantee).
/// Otherwise decrements every frame and returns 0.
#[no_mangle]
pub extern "C" fn kryos_budget_charge_usd_micros(amount_micros: i64) -> i64 {
    let amount = amount_micros.max(0);
    FRAMES.with(|f| {
        let f = f.borrow();
        let _g = charge_lock();
        if f.iter().any(|fr| fr.c.usd_micros_left.load(Ordering::SeqCst) < amount) {
            return 1;
        }
        for fr in f.iter() {
            fr.c.usd_micros_left.fetch_sub(amount, Ordering::SeqCst);
        }
        0
    })
}

/// Remaining USD (micro-dollars) of the tightest active frame; -1 when no
/// frame is active.
#[no_mangle]
pub extern "C" fn kryos_budget_remaining_usd_micros() -> i64 {
    FRAMES.with(|f| f.borrow().iter().map(|fr| fr.c.usd_micros_left.load(Ordering::SeqCst)).min().unwrap_or(-1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_charge_pop() {
        let d = kryos_budget_push(100, 2);
        assert_eq!(d, 0);
        assert_eq!(kryos_budget_active(), 1);
        assert_eq!(kryos_budget_try_call(), 0);
        assert_eq!(kryos_budget_charge_tokens(60), 0);
        assert_eq!(kryos_budget_try_call(), 0);
        assert_eq!(kryos_budget_charge_tokens(60), 1); // 120 > 100
        assert_eq!(kryos_budget_try_call(), 1); // calls exhausted
        kryos_budget_pop_to(d);
        assert_eq!(kryos_budget_active(), 0);
    }

    #[test]
    fn nested_outer_constrains_inner() {
        let d0 = kryos_budget_push(50, 10);
        let d1 = kryos_budget_push(1000, 10);
        assert_eq!(kryos_budget_charge_tokens(60), 1); // outer frame exceeded
        kryos_budget_pop_to(d1);
        kryos_budget_pop_to(d0);
        assert_eq!(kryos_budget_active(), 0);
    }

    #[test]
    fn pop_to_self_heals_after_unwind() {
        let d0 = kryos_budget_push(100, 5);
        let _leaked = kryos_budget_push(10, 1); // imagine a throw skipped this pop
        kryos_budget_pop_to(d0); // outer pop truncates past the leak
        assert_eq!(kryos_budget_active(), 0);
        kryos_budget_pop_to(d0); // idempotent
        assert_eq!(kryos_budget_active(), 0);
    }

    #[test]
    fn user_pop_cannot_lift_budget_frame() {
        let d0 = kryos_budget_frame_push(-1, 1, -1);
        let d1 = kryos_budget_push(-1, -1);
        kryos_budget_pop_to(0); // user pop: removes its own frame, stops at @budget
        assert_eq!(kryos_budget_active(), 1);
        assert_eq!(kryos_budget_remaining_calls(), 1);
        let _ = d1;
        kryos_budget_frame_pop(d0);
        assert_eq!(kryos_budget_active(), 0);
    }

    #[test]
    fn unlimited_axes() {
        let d = kryos_budget_push(-1, -1);
        assert_eq!(kryos_budget_try_call(), 0);
        assert_eq!(kryos_budget_charge_tokens(1_000_000_000), 0);
        kryos_budget_pop_to(d);
    }

    #[test]
    fn usd_refuse_before_spend() {
        let d = kryos_budget_push_usd(-1, -1, 50_000); // $0.05 ceiling
        assert_eq!(kryos_budget_charge_usd_micros(30_000), 0); // $0.03 ok
        assert_eq!(kryos_budget_remaining_usd_micros(), 20_000);
        // $0.04 would exceed the remaining $0.02 -> refused, nothing charged.
        assert_eq!(kryos_budget_charge_usd_micros(40_000), 1);
        assert_eq!(kryos_budget_remaining_usd_micros(), 20_000); // unchanged
        // Exactly the remaining amount is allowed.
        assert_eq!(kryos_budget_charge_usd_micros(20_000), 0);
        assert_eq!(kryos_budget_remaining_usd_micros(), 0);
        kryos_budget_pop_to(d);
        assert_eq!(kryos_budget_remaining_usd_micros(), -1); // no frame
    }

    #[test]
    fn spawned_thread_inherits_budget() {
        let d = kryos_budget_push_usd(-1, -1, 1_000_000); // $1
        let frames = snapshot();
        let h = std::thread::spawn(move || {
            install(frames);
            kryos_budget_charge_usd_micros(900_000)
        });
        assert_eq!(h.join().unwrap(), 0);
        // The worker's $0.90 counted against this thread's $1 frame.
        assert_eq!(kryos_budget_charge_usd_micros(900_000), 1);
        assert_eq!(kryos_budget_remaining_usd_micros(), 100_000);
        kryos_budget_pop_to(d);
    }

    #[test]
    fn usd_unlimited_when_absent() {
        let d = kryos_budget_push(100, 2); // routes through push_usd, usd unlimited
        assert_eq!(kryos_budget_charge_usd_micros(999_000_000), 0);
        kryos_budget_pop_to(d);
    }
}
