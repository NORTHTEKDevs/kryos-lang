//! Machine code a warm `CompileSession` keeps between compiles (v1.5 P6b).
//!
//! The store is opaque here: a backend files its compiled functions under a
//! key that must determine the code completely (the Cranelift backend uses
//! Cranelift's incremental cache, keyed by a SHA-256 of the whole function
//! stencil and the target ISA). The session installs it on the compiling
//! thread for the length of one compile.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub struct CodeCache {
    map: HashMap<Vec<u8>, Vec<u8>>,
    // Looked up through `&self` (the backend's store interface).
    used: RefCell<HashSet<Vec<u8>>>,
    hits: u64,
    misses: u64,
}

impl CodeCache {
    pub fn get(&self, key: &[u8]) -> Option<&[u8]> {
        let hit = self.map.get(key)?;
        self.used.borrow_mut().insert(key.to_vec());
        Some(hit)
    }

    pub fn insert(&mut self, key: &[u8], value: Vec<u8>) {
        self.used.get_mut().insert(key.to_vec());
        self.map.insert(key.to_vec(), value);
    }

    /// Count one function: reused (`hit`) or compiled.
    pub fn record(&mut self, hit: bool) {
        if hit {
            self.hits += 1;
        } else {
            self.misses += 1;
        }
    }

    /// Functions reused and functions compiled, over the life of this cache.
    pub fn stats(&self) -> (u64, u64) {
        (self.hits, self.misses)
    }

    /// Drop what the last compile did not use: an edited function's old code
    /// would otherwise stay for the whole session. A compile that generated
    /// no code (a check, or one that failed before codegen) evicts nothing.
    fn evict_unused(&mut self) {
        let used = std::mem::take(self.used.get_mut());
        if used.is_empty() {
            return;
        }
        self.map.retain(|k, _| used.contains(k));
    }
}

thread_local! {
    static CODE_CACHE: RefCell<Option<CodeCache>> = const { RefCell::new(None) };
}

pub(crate) fn install(cache: CodeCache) {
    CODE_CACHE.with(|c| *c.borrow_mut() = Some(cache));
}

/// Remove the installed cache; `completed` says the compile finished (only
/// then is what it did not use known to be stale).
pub(crate) fn take(completed: bool) -> CodeCache {
    let mut cache = CODE_CACHE.with(|c| c.borrow_mut().take()).unwrap_or_default();
    if completed {
        cache.evict_unused();
    }
    cache
}

/// Run `f` with the installed cache, or with `None` outside a warm session.
pub fn with_code_cache<R>(f: impl FnOnce(Option<&mut CodeCache>) -> R) -> R {
    CODE_CACHE.with(|c| f(c.borrow_mut().as_mut()))
}
