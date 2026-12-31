//! A warm compiler for `kryos watch` and the language server.
//!
//! A `CompileSession` keeps what a compile derives from unchanged input and
//! reuses it on the next compile. Today that is the parsed AST of every
//! imported module, keyed by its canonical path and the hash of its text; the
//! analysis passes (types, ownership, capabilities, ceilings) still run over
//! the whole program on every call, so a warm compile reports exactly what a
//! cold one does (`tests/session.rs` pins it).

use std::path::Path;

use kryos_capabilities::CapabilityMode;
use kryos_errors::{Diagnostic, SourceMap};

use crate::config::BuildConfig;
use crate::pipeline::{Backend, CompileResult};
use crate::code_cache;
use crate::resolve::{self, ParseCache};

#[derive(Default)]
pub struct CompileSession {
    parsed: ParseCache,
    module_parses: u64,
    lowered: kryos_mir::LowerCache,
    code: code_cache::CodeCache,
}

impl CompileSession {
    pub fn new() -> Self {
        Self::default()
    }

    /// `kryos check` of `path` in `mode`, reusing unchanged imported modules.
    pub fn check(&mut self, path: &Path, mode: CapabilityMode) -> (Vec<Diagnostic>, SourceMap) {
        self.warm(|| crate::pipeline::check_file_with_options_full(path, false, mode))
    }

    /// `kryos check` of `source` as the text of `path` (an editor's unsaved
    /// buffer), reusing unchanged imported modules.
    pub fn check_text(&mut self, source: &str, path: &Path, mode: CapabilityMode) -> (Vec<Diagnostic>, SourceMap) {
        self.warm(|| crate::pipeline::check_text_with_options_full(source, path, false, mode))
    }

    /// Compile `path` as [`crate::compile_file_with_backend`] does, reusing
    /// unchanged imported modules.
    pub fn compile(&mut self, path: &Path, config: &BuildConfig, backend: Option<&dyn Backend>) -> CompileResult {
        self.warm(|| crate::pipeline::compile_file_with_backend(path, config, backend))
    }

    /// Imported modules this session has lexed and parsed (cache misses).
    pub fn module_parses(&self) -> u64 {
        self.module_parses
    }

    /// Declarations replayed from the lowering cache and declarations
    /// lowered, over this session's compiles.
    pub fn lowering_stats(&self) -> (u64, u64) {
        self.lowered.stats()
    }

    /// Functions whose machine code was reused and functions compiled, over
    /// this session's compiles.
    pub fn codegen_stats(&self) -> (u64, u64) {
        self.code.stats()
    }

    /// Imported modules currently held.
    pub fn cached_modules(&self) -> usize {
        self.parsed.len()
    }

    /// Run `compile` with this session's caches installed (tests use it to
    /// run a compile that panics).
    #[doc(hidden)]
    pub fn run_warm<R>(&mut self, compile: impl FnOnce() -> R) -> R {
        self.warm(compile)
    }

    fn warm<R>(&mut self, compile: impl FnOnce() -> R) -> R {
        /// Takes the caches back off the thread when the compile ends, also
        /// when it panics: a cache left installed would be read by the next
        /// compile on this thread, warm or not.
        struct Installed<'a>(&'a mut CompileSession, (u64, u64));
        impl Drop for Installed<'_> {
            fn drop(&mut self) {
                let (mut parsed, parses) = resolve::take_parse_cache();
                // Keep only what this compile read: a module the program stopped
                // importing (or a deleted file) leaves the session. A compile
                // that panicked read an unknown part of the program, and one
                // whose root failed to parse read none of it (E3), so neither
                // evicts anything.
                if !std::thread::panicking() && resolve::imports_resolved() {
                    let read: std::collections::HashSet<_> = resolve::read_source_paths().into_iter().collect();
                    parsed.retain(|path, _| read.contains(path));
                }
                self.0.parsed = parsed;
                self.0.module_parses += parses;
                // A compile that panicked may have left lowering half done:
                // the next compile starts cold, keeping the session's counters
                // (a lowering that panicked took the cache with it, so the
                // counters come from before the compile at least; P6b M3).
                let lowered = kryos_mir::take_lower_cache();
                self.0.lowered = if std::thread::panicking() {
                    let (r, l) = lowered.stats();
                    kryos_mir::LowerCache::cold_with_stats((r.max(self.1 .0), l.max(self.1 .1)))
                } else {
                    lowered
                };
                // Each entry is complete when stored and keyed by its whole
                // input, so a panic leaves the entries valid; it only skips
                // the eviction.
                self.0.code = code_cache::take(!std::thread::panicking());
            }
        }
        resolve::install_parse_cache(std::mem::take(&mut self.parsed));
        let stats_before = self.lowered.stats();
        kryos_mir::install_lower_cache(std::mem::take(&mut self.lowered));
        code_cache::install(std::mem::take(&mut self.code));
        let _installed = Installed(self, stats_before);
        compile()
    }
}
