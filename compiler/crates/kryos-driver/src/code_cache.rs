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
    /// This compile's codegen returned `Ok` (see `mark_codegen_finished`).
    finished: bool,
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
    if completed && cache.finished {
        cache.evict_unused();
    }
    // The next compile starts with nothing used and codegen not finished.
    cache.used.get_mut().clear();
    cache.finished = false;
    cache
}

/// Record that this compile's codegen returned `Ok`: only then is every
/// function it did not use known to be stale. A codegen that returned
/// `Err` part-way never reached the rest of the program (P6b M2).
pub fn mark_codegen_finished() {
    with_code_cache(|c| {
        if let Some(c) = c {
            c.finished = true;
        }
    });
}

/// Run `f` with the installed cache, or with `None` outside a warm session.
pub fn with_code_cache<R>(f: impl FnOnce(Option<&mut CodeCache>) -> R) -> R {
    CODE_CACHE.with(|c| f(c.borrow_mut().as_mut()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn warm_cache() -> CodeCache {
        let mut c = CodeCache::default();
        c.insert(b"a", vec![1]);
        c.insert(b"b", vec![2]);
        c.used.get_mut().clear();
        c
    }

    /// P6b M2: a codegen that returned `Err` after compiling `a` never
    /// reached `b`; `b` is not stale and must stay for the next compile.
    #[test]
    fn a_codegen_error_evicts_nothing() {
        install(warm_cache());
        with_code_cache(|c| assert!(c.unwrap().get(b"a").is_some()));
        let kept = take(true);
        assert!(kept.map.contains_key(b"b".as_slice()), "codegen Err evicted b");
    }

    #[test]
    fn a_finished_codegen_evicts_what_it_did_not_use() {
        install(warm_cache());
        with_code_cache(|c| assert!(c.unwrap().get(b"a").is_some()));
        mark_codegen_finished();
        let kept = take(true);
        assert!(!kept.map.contains_key(b"b".as_slice()), "finished codegen kept stale b");
        assert!(kept.map.contains_key(b"a".as_slice()));
    }
}
