//! Warm-session reuse of lowered declarations (v1.5 P6b).
//!
//! Lowering is registration (every declaration) -> the body loop, which lowers
//! the declarations in order (imported modules first, the root file last) ->
//! whole-module passes. A [`LowerCache`] remembers, from the last compile on a
//! `CompileSession`, every declaration's exact AST, the functions the body loop
//! produced, and a snapshot of the complete lowering state (the context, the
//! lowering thread-locals and the owned-type registries) at each point where
//! the body loop moves on to another file.
//!
//! Replay is exact, never approximate. A compile always runs registration,
//! then compares its complete result with the cached one; any difference (a
//! signature, a struct or enum, a generic or trait-default body, a capability
//! annotation, a whole-program summary such as which parameters a function
//! writes) discards the cache. Otherwise the longest prefix of declarations
//! that are equal to the cached ones is found, where a declaration also counts
//! as changed when an entry of a type-checker table (keyed by source span) of
//! any file it read differs; the state snapshot at the last file boundary
//! inside that prefix is restored and lowering continues from there. Lowering
//! is a deterministic function of exactly these inputs, so the result is the
//! one a cold compile produces. Everything after the body loop, the ownership
//! verifier and every check run on the whole program on every compile.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::Hash;

use kryos_ast as ast;
use kryos_errors::Span;

use super::{LoweringContext, GLOBAL_WRITES, KNOWN_METHODS, LOCAL_FN_CAPW, LOCAL_FN_WRITES, MUT_BORROWED, PARAM_WRITES};
use crate::ir::{owned_registries, set_owned_registries, MirFunction, OwnedRegistries};

/// A key of a type-checker table: the source position it describes.
pub(crate) trait SpanKey {
    fn span_of(&self) -> Span;
}

impl SpanKey for Span {
    fn span_of(&self) -> Span {
        *self
    }
}

impl SpanKey for (Span, String, usize) {
    fn span_of(&self) -> Span {
        self.0
    }
}

/// A type-checker table handed to lowering, keyed by source span. Every lookup
/// records the file of the span it asked about, so the cache knows which
/// files' entries a declaration's lowering depended on (an absent entry
/// included).
pub(crate) struct SpanTable<K, V> {
    map: HashMap<K, V>,
    reads: RefCell<BTreeSet<u32>>,
}

impl<K, V> Default for SpanTable<K, V> {
    fn default() -> Self {
        Self { map: HashMap::new(), reads: RefCell::new(BTreeSet::new()) }
    }
}

impl<K: Clone, V: Clone> Clone for SpanTable<K, V> {
    fn clone(&self) -> Self {
        Self { map: self.map.clone(), reads: RefCell::new(BTreeSet::new()) }
    }
}

impl<K: Eq + Hash, V: PartialEq> PartialEq for SpanTable<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.map == other.map
    }
}

impl<K: Eq + Hash + Clone + SpanKey, V: Clone + PartialEq> SpanTable<K, V> {
    pub(crate) fn new(map: HashMap<K, V>) -> Self {
        Self { map, reads: RefCell::new(BTreeSet::new()) }
    }

    pub(crate) fn get(&self, key: &K) -> Option<&V> {
        self.reads.borrow_mut().insert(key.span_of().file_id);
        self.map.get(key)
    }

    pub(crate) fn contains_key(&self, key: &K) -> bool {
        self.get(key).is_some()
    }

    fn take_reads(&self) -> BTreeSet<u32> {
        std::mem::take(&mut *self.reads.borrow_mut())
    }

    fn part(&self, file: u32) -> HashMap<K, V> {
        self.map.iter().filter(|(k, _)| k.span_of().file_id == file).map(|(k, v)| (k.clone(), v.clone())).collect()
    }
}

/// The four span-keyed tables, out of a context.
struct Tables {
    lambda: SpanTable<Span, Vec<Option<ast::TypeExpr>>>,
    budget: SpanTable<Span, Vec<ast::Annotation>>,
    lets: SpanTable<Span, ast::TypeExpr>,
    actors: SpanTable<(Span, String, usize), String>,
}

fn take_tables(ctx: &mut LoweringContext) -> Tables {
    Tables {
        lambda: std::mem::take(&mut ctx.lambda_param_types),
        budget: std::mem::take(&mut ctx.budget_bodies),
        lets: std::mem::take(&mut ctx.let_types),
        actors: std::mem::take(&mut ctx.actor_receivers),
    }
}

fn put_tables(ctx: &mut LoweringContext, t: Tables) {
    ctx.lambda_param_types = t.lambda;
    ctx.budget_bodies = t.budget;
    ctx.let_types = t.lets;
    ctx.actor_receivers = t.actors;
}

/// The files whose table entries were looked up since the last call.
fn take_reads(ctx: &LoweringContext) -> BTreeSet<u32> {
    let mut r = ctx.lambda_param_types.take_reads();
    r.extend(ctx.budget_bodies.take_reads());
    r.extend(ctx.let_types.take_reads());
    r.extend(ctx.actor_receivers.take_reads());
    r
}

/// One file's entries of every table.
#[derive(PartialEq)]
struct Parts {
    lambda: HashMap<Span, Vec<Option<ast::TypeExpr>>>,
    budget: HashMap<Span, Vec<ast::Annotation>>,
    lets: HashMap<Span, ast::TypeExpr>,
    actors: HashMap<(Span, String, usize), String>,
}

fn parts(ctx: &LoweringContext, file: u32) -> Parts {
    Parts {
        lambda: ctx.lambda_param_types.part(file),
        budget: ctx.budget_bodies.part(file),
        lets: ctx.let_types.part(file),
        actors: ctx.actor_receivers.part(file),
    }
}

/// Every lowering thread-local.
#[derive(Clone, PartialEq)]
struct Tls {
    param_writes: HashMap<String, Vec<usize>>,
    local_fn_writes: HashMap<String, Option<Vec<usize>>>,
    local_fn_capw: HashMap<String, HashSet<String>>,
    mut_borrowed: HashSet<String>,
    known_methods: HashSet<String>,
    global_writes: HashMap<String, HashSet<String>>,
}

impl Tls {
    fn capture() -> Self {
        Self {
            param_writes: PARAM_WRITES.with(|c| c.borrow().clone()),
            local_fn_writes: LOCAL_FN_WRITES.with(|c| c.borrow().clone()),
            local_fn_capw: LOCAL_FN_CAPW.with(|c| c.borrow().clone()),
            mut_borrowed: MUT_BORROWED.with(|c| c.borrow().clone()),
            known_methods: KNOWN_METHODS.with(|c| c.borrow().clone()),
            global_writes: GLOBAL_WRITES.with(|c| c.borrow().clone()),
        }
    }

    fn restore(&self) {
        PARAM_WRITES.with(|c| *c.borrow_mut() = self.param_writes.clone());
        LOCAL_FN_WRITES.with(|c| *c.borrow_mut() = self.local_fn_writes.clone());
        LOCAL_FN_CAPW.with(|c| *c.borrow_mut() = self.local_fn_capw.clone());
        MUT_BORROWED.with(|c| *c.borrow_mut() = self.mut_borrowed.clone());
        KNOWN_METHODS.with(|c| *c.borrow_mut() = self.known_methods.clone());
        GLOBAL_WRITES.with(|c| *c.borrow_mut() = self.global_writes.clone());
    }
}

/// The complete lowering state (the span tables excepted: they are this
/// compile's own, compared per file).
#[derive(Clone, PartialEq)]
struct State {
    ctx: LoweringContext,
    tls: Tls,
    owned: OwnedRegistries,
}

fn capture_state(ctx: &mut LoweringContext) -> State {
    let tables = take_tables(ctx);
    let state = State { ctx: ctx.clone(), tls: Tls::capture(), owned: owned_registries() };
    put_tables(ctx, tables);
    state
}

fn restore_state(ctx: &mut LoweringContext, state: &State) {
    let tables = take_tables(ctx);
    *ctx = state.ctx.clone();
    put_tables(ctx, tables);
    state.tls.restore();
    set_owned_registries(state.owned.clone());
}

struct DeclEntry {
    decl: ast::Decl,
    /// Files whose table entries lowering this declaration looked up.
    reads: BTreeSet<u32>,
}

/// The state after the first `decls` declarations (the next one is in
/// another file), and how many body-loop functions existed then.
struct Boundary {
    decls: usize,
    state: State,
    funcs: usize,
}

/// What a warm `CompileSession` keeps between compiles for lowering.
#[derive(Default)]
pub struct LowerCache {
    reg: Option<State>,
    decls: Vec<DeclEntry>,
    parts: HashMap<u32, Parts>,
    boundaries: Vec<Boundary>,
    functions: Vec<MirFunction>,
    replayed: u64,
    lowered: u64,
}

impl LowerCache {
    /// Declarations replayed from the cache and declarations lowered, over the
    /// life of this cache.
    pub fn stats(&self) -> (u64, u64) {
        (self.replayed, self.lowered)
    }

    /// An empty cache that carries `stats` forward: what a session keeps
    /// after a compile that panicked (its entries may be half done, its
    /// counters are still this session's history).
    pub fn cold_with_stats(stats: (u64, u64)) -> LowerCache {
        LowerCache { replayed: stats.0, lowered: stats.1, ..LowerCache::default() }
    }
}

thread_local! {
    static LOWER_CACHE: RefCell<Option<LowerCache>> = const { RefCell::new(None) };
}

/// Use `cache` for the lowerings on this thread until [`take_lower_cache`].
pub fn install_lower_cache(cache: LowerCache) {
    LOWER_CACHE.with(|c| *c.borrow_mut() = Some(cache));
}

/// Remove the installed cache (empty if none, or if a lowering panicked).
pub fn take_lower_cache() -> LowerCache {
    LOWER_CACHE.with(|c| c.borrow_mut().take()).unwrap_or_default()
}

/// Lowering reads these outside its inputs: never reuse across them.
fn bypassed() -> bool {
    std::env::var_os("KRYOS_MIR_DROP_TAGS").is_some()
        || std::env::var_os("KRYOS_NO_TEMP_DROPS").is_some()
        || crate::debug_lines::debug_instrument_requested()
        || crate::debug_lines::debug_lines_active()
}

/// One body loop's use of the installed cache.
pub(crate) struct Replay {
    cache: Option<LowerCache>,
    resume: usize,
    reg: Option<State>,
    decls: Vec<DeclEntry>,
    boundaries: Vec<Boundary>,
}

impl Replay {
    /// Call right before the body loop: replays what it can into `ctx` and
    /// `functions`, and returns how to go on.
    pub(crate) fn begin(ctx: &mut LoweringContext, decls: &[ast::Decl], functions: &mut Vec<MirFunction>) -> Self {
        let off = Self { cache: None, resume: 0, reg: None, decls: Vec::new(), boundaries: Vec::new() };
        let Some(mut cache) = LOWER_CACHE.with(|c| c.borrow_mut().take()) else { return off };
        // Cached function indices count from an empty list.
        if bypassed() || !functions.is_empty() {
            let counters = LowerCache { replayed: cache.replayed, lowered: cache.lowered, ..Default::default() };
            install_lower_cache(counters);
            return off;
        }
        take_reads(ctx);
        let reg = capture_state(ctx);
        let mut resume = 0;
        let mut kept_decls = Vec::new();
        let mut kept_bounds = Vec::new();
        if std::env::var_os("KRYOS_LOWER_CACHE_DEBUG").is_some() {
            if let Some(old) = cache.reg.as_ref() {
                let t = (&old.tls, &reg.tls);
                let diff = [
                    ("ctx", old.ctx == reg.ctx),
                    ("owned", old.owned == reg.owned),
                    ("tls.param_writes", t.0.param_writes == t.1.param_writes),
                    ("tls.local_fn_writes", t.0.local_fn_writes == t.1.local_fn_writes),
                    ("tls.local_fn_capw", t.0.local_fn_capw == t.1.local_fn_capw),
                    ("tls.mut_borrowed", t.0.mut_borrowed == t.1.mut_borrowed),
                    ("tls.known_methods", t.0.known_methods == t.1.known_methods),
                    ("tls.global_writes", t.0.global_writes == t.1.global_writes),
                ];
                let differ: Vec<&str> = diff.iter().filter(|d| !d.1).map(|d| d.0).collect();
                if !differ.is_empty() {
                    eprintln!("kryos lower cache: full miss, registration differs in {differ:?}");
                }
            }
        }
        if cache.reg.as_ref() == Some(&reg) {
            let mut same_file: HashMap<u32, bool> = HashMap::new();
            let mut equal = 0;
            while equal < decls.len() && equal < cache.decls.len() {
                let e = &cache.decls[equal];
                let reads_same = e.reads.iter().all(|f| {
                    *same_file.entry(*f).or_insert_with(|| cache.parts.get(f) == Some(&parts(ctx, *f)))
                });
                if !reads_same || e.decl != decls[equal] {
                    break;
                }
                equal += 1;
            }
            if let Some(b) = cache.boundaries.iter().rposition(|b| b.decls <= equal) {
                let (b_decls, b_funcs) = (cache.boundaries[b].decls, cache.boundaries[b].funcs);
                restore_state(ctx, &cache.boundaries[b].state);
                functions.extend(cache.functions[..b_funcs].iter().cloned());
                resume = b_decls;
                kept_bounds = cache.boundaries.drain(..=b).collect();
                kept_decls = cache.decls.drain(..b_decls).collect();
                cache.replayed += b_decls as u64;
            }
        }
        Self { cache: Some(cache), resume, reg: Some(reg), decls: kept_decls, boundaries: kept_bounds }
    }

    /// The first declaration the body loop must lower.
    pub(crate) fn resume(&self) -> usize {
        self.resume
    }

    pub(crate) fn before_decl(&self, ctx: &LoweringContext) {
        if self.cache.is_some() {
            take_reads(ctx);
        }
    }

    pub(crate) fn after_decl(&mut self, ctx: &mut LoweringContext, i: usize, decls: &[ast::Decl], functions: &[MirFunction]) {
        let Some(cache) = self.cache.as_mut() else { return };
        cache.lowered += 1;
        self.decls.push(DeclEntry { decl: decls[i].clone(), reads: take_reads(ctx) });
        let file = decls[i].span().file_id;
        if decls.get(i + 1).is_some_and(|next| next.span().file_id != file) {
            self.boundaries.push(Boundary { decls: i + 1, state: capture_state(ctx), funcs: functions.len() });
        }
    }

    /// Call right after the body loop, with the functions it produced.
    pub(crate) fn finish(self, ctx: &LoweringContext, functions: &[MirFunction]) {
        let Some(mut cache) = self.cache else { return };
        let files: BTreeSet<u32> = self.decls.iter().flat_map(|d| d.reads.iter().copied()).collect();
        cache.parts = files.into_iter().map(|f| (f, parts(ctx, f))).collect();
        let keep = self.boundaries.last().map_or(0, |b| b.funcs);
        cache.functions = functions[..keep].to_vec();
        cache.reg = self.reg;
        cache.decls = self.decls;
        cache.boundaries = self.boundaries;
        install_lower_cache(cache);
    }
}
