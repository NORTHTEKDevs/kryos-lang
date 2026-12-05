//! Registries of live runtime handles (ledger G4-N2).
//!
//! Mutex, channel and regex handles reach Kryos programs as plain `i64`
//! values, so a program could pass any integer (or a handle it already freed)
//! and the native side dereferenced it. Each constructor now registers the
//! address, each destructor unregisters it, and every use checks membership
//! first: a forged or stale handle panics instead of reading memory.

use std::collections::HashSet;
use std::sync::{OnceLock, RwLock};

pub struct LiveHandles {
    kind: &'static str,
    set: OnceLock<RwLock<HashSet<usize>>>,
}

impl LiveHandles {
    pub const fn new(kind: &'static str) -> Self {
        LiveHandles { kind, set: OnceLock::new() }
    }

    fn set(&self) -> &RwLock<HashSet<usize>> {
        self.set.get_or_init(Default::default)
    }

    pub fn insert(&self, handle: usize) {
        self.set().write().unwrap_or_else(|e| e.into_inner()).insert(handle);
    }

    /// Removes `handle`; false when it was not live.
    pub fn remove(&self, handle: usize) -> bool {
        self.set().write().unwrap_or_else(|e| e.into_inner()).remove(&handle)
    }

    pub fn contains(&self, handle: usize) -> bool {
        self.set().read().unwrap_or_else(|e| e.into_inner()).contains(&handle)
    }

    /// Panics unless `handle` is live.
    pub fn require(&self, handle: usize) {
        if !self.contains(handle) {
            self.invalid(handle)
        }
    }

    /// Removes `handle`, panicking when it was not live (forged, or freed twice).
    pub fn take(&self, handle: usize) {
        if !self.remove(handle) {
            self.invalid(handle)
        }
    }

    fn invalid(&self, handle: usize) -> ! {
        let msg = format!(
            "{handle} is not a live {} handle (never created, or already freed)",
            self.kind
        );
        crate::panic::kryos_panic(msg.as_ptr(), msg.len())
    }
}
