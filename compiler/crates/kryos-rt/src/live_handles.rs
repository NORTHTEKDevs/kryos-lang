//! Handle tables for runtime objects (ledger G4-N2, G4-V4).
//!
//! Mutex, channel, regex and tensor handles reach Kryos programs as plain
//! `i64` values, so a program could pass any integer (or a handle it already
//! freed) and the native side dereferenced it. A handle is now an ID, never an
//! address: each constructor registers the object's address under a fresh ID
//! from one process-wide counter, each use looks the ID up, and each
//! destructor removes it. A forged or stale ID panics. IDs are never reused,
//! so a freed handle cannot alias a later object at a recycled address, and
//! IDs of different kinds never collide.
//!
//! A use PINS the handle for as long as the native holds the object
//! ([`LiveHandles::pin`]); a free that arrives while another thread has it
//! pinned is deferred until the last pin is released, so a `spawn`ed task
//! freeing a tensor cannot pull it out from under a running `tensor_sum`
//! (G4 round 2: that freed the data mid-loop, rc 139).

use std::collections::HashMap;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

/// Next handle ID, shared by every table. Starts well above small integers a
/// program might pass by mistake.
static NEXT_ID: AtomicUsize = AtomicUsize::new(0x1_0000);

struct Entry {
    addr: usize,
    /// Pins currently held.
    users: usize,
    /// Set by a free that found the handle pinned: the handle is already
    /// invalid for new uses, and the last unpin runs this destructor.
    pending_free: Option<fn(usize)>,
}

pub struct LiveHandles {
    kind: &'static str,
    map: OnceLock<Mutex<HashMap<usize, Entry>>>,
}

impl LiveHandles {
    pub const fn new(kind: &'static str) -> Self {
        LiveHandles { kind, map: OnceLock::new() }
    }

    fn map(&self) -> MutexGuard<'_, HashMap<usize, Entry>> {
        self.map
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Registers the object at `addr` and returns its new handle ID.
    pub fn insert(&self, addr: usize) -> usize {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        self.map().insert(id, Entry { addr, users: 0, pending_free: None });
        id
    }

    /// The address behind a live `id`, pinned until the returned guard drops.
    /// Panics on a forged, freed, or free-pending handle.
    pub fn pin<T>(&'static self, id: usize) -> Pinned<T> {
        let addr = {
            let mut map = self.map();
            match map.get_mut(&id) {
                Some(e) if e.pending_free.is_none() => {
                    e.users += 1;
                    e.addr
                }
                _ => {
                    drop(map);
                    self.invalid(id)
                }
            }
        };
        Pinned { table: self, id, addr, _t: PhantomData }
    }

    /// Frees `id`: runs `destroy(addr)` now, or when the last pin is released
    /// if another use holds it. Panics when `id` is not live (forged, or freed
    /// twice).
    pub fn free(&self, id: usize, destroy: fn(usize)) {
        let run_now = {
            let mut map = self.map();
            match map.get_mut(&id) {
                Some(e) if e.pending_free.is_none() => {
                    if e.users == 0 {
                        map.remove(&id).map(|e| e.addr)
                    } else {
                        e.pending_free = Some(destroy);
                        None
                    }
                }
                _ => {
                    drop(map);
                    self.invalid(id)
                }
            }
        };
        if let Some(addr) = run_now {
            destroy(addr);
        }
    }

    /// Whether `id` is live and not free-pending. Never panics.
    pub fn is_live(&self, id: usize) -> bool {
        matches!(self.map().get(&id), Some(e) if e.pending_free.is_none())
    }

    /// Like `pin`, but `None` (instead of a panic) for a handle that is not
    /// live.
    pub fn try_pin<T>(&'static self, id: usize) -> Option<Pinned<T>> {
        let addr = {
            let mut map = self.map();
            match map.get_mut(&id) {
                Some(e) if e.pending_free.is_none() => {
                    e.users += 1;
                    e.addr
                }
                _ => return None,
            }
        };
        Some(Pinned { table: self, id, addr, _t: PhantomData })
    }

    /// Like `free`, but a handle that is not live (already freed, or freed
    /// by another thread meanwhile) is left alone and reported as `false`.
    pub fn try_free(&self, id: usize, destroy: fn(usize)) -> bool {
        let run_now = {
            let mut map = self.map();
            match map.get_mut(&id) {
                Some(e) if e.pending_free.is_none() => {
                    if e.users == 0 {
                        map.remove(&id).map(|e| e.addr)
                    } else {
                        e.pending_free = Some(destroy);
                        None
                    }
                }
                _ => return false,
            }
        };
        if let Some(addr) = run_now {
            destroy(addr);
        }
        true
    }

    fn unpin(&self, id: usize) {
        let deferred = {
            let mut map = self.map();
            let Some(e) = map.get_mut(&id) else { return };
            e.users -= 1;
            match e.pending_free {
                Some(destroy) if e.users == 0 => map.remove(&id).map(|e| (destroy, e.addr)),
                _ => None,
            }
        };
        if let Some((destroy, addr)) = deferred {
            destroy(addr);
        }
    }

    fn invalid(&self, id: usize) -> ! {
        let msg = format!(
            "{id} is not a live {} handle (never created, or already freed)",
            self.kind
        );
        crate::panic::kryos_panic(msg.as_ptr(), msg.len())
    }
}

/// A pinned handle: the object stays allocated while this lives. Derefs to the
/// object. Not `Send`: a pin belongs to the native call that took it.
pub struct Pinned<T> {
    table: &'static LiveHandles,
    id: usize,
    addr: usize,
    _t: PhantomData<*mut T>,
}

impl<T> Pinned<T> {
    pub fn addr(&self) -> usize {
        self.addr
    }

    pub fn as_ptr(&self) -> *mut T {
        self.addr as *mut T
    }
}

impl<T> Deref for Pinned<T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the address was registered for a live `T`, and the pin keeps
        // the table from destroying it until this guard drops.
        unsafe { &*(self.addr as *const T) }
    }
}

impl<T> DerefMut for Pinned<T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as for `deref`; the runtime's objects are mutated through
        // their handles exactly as they were through the raw address before.
        unsafe { &mut *(self.addr as *mut T) }
    }
}

impl<T> Drop for Pinned<T> {
    fn drop(&mut self) {
        self.table.unpin(self.id);
    }
}
