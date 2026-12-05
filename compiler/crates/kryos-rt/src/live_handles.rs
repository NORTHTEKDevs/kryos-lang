//! Handle tables for runtime objects (ledger G4-N2, G4-V4).
//!
//! Mutex, channel and regex handles reach Kryos programs as plain `i64`
//! values, so a program could pass any integer (or a handle it already freed)
//! and the native side dereferenced it. A handle is now an ID, never an
//! address: each constructor registers the object's address under a fresh ID
//! from one process-wide counter, each use looks the ID up, and each
//! destructor removes it. A forged or stale ID panics. IDs are never reused,
//! so a freed handle cannot alias a later object at a recycled address (the
//! G4-N2 address sets could: a stale regex matched with the next regex
//! allocated at the same address), and IDs of different kinds never collide.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{OnceLock, RwLock};

/// Next handle ID, shared by every table. Starts well above small integers a
/// program might pass by mistake.
static NEXT_ID: AtomicUsize = AtomicUsize::new(0x1_0000);

pub struct LiveHandles {
    kind: &'static str,
    map: OnceLock<RwLock<HashMap<usize, usize>>>,
}

impl LiveHandles {
    pub const fn new(kind: &'static str) -> Self {
        LiveHandles { kind, map: OnceLock::new() }
    }

    fn map(&self) -> &RwLock<HashMap<usize, usize>> {
        self.map.get_or_init(Default::default)
    }

    /// Registers the object at `addr` and returns its new handle ID.
    pub fn insert(&self, addr: usize) -> usize {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        self.map().write().unwrap_or_else(|e| e.into_inner()).insert(id, addr);
        id
    }

    /// Removes `id`, returning the address it named; `None` when it was not live.
    pub fn remove(&self, id: usize) -> Option<usize> {
        self.map().write().unwrap_or_else(|e| e.into_inner()).remove(&id)
    }

    /// The address behind `id`; panics unless `id` is live.
    pub fn require(&self, id: usize) -> usize {
        let addr = self.map().read().unwrap_or_else(|e| e.into_inner()).get(&id).copied();
        addr.unwrap_or_else(|| self.invalid(id))
    }

    /// Removes `id` and returns its address, panicking when it was not live
    /// (forged, or freed twice).
    pub fn take(&self, id: usize) -> usize {
        self.remove(id).unwrap_or_else(|| self.invalid(id))
    }

    fn invalid(&self, id: usize) -> ! {
        let msg = format!(
            "{id} is not a live {} handle (never created, or already freed)",
            self.kind
        );
        crate::panic::kryos_panic(msg.as_ptr(), msg.len())
    }
}
