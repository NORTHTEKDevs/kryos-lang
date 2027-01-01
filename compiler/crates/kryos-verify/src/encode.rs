//! MIR -> SMT-LIB2 obligations for `kryos check --verify` (v1.6 P2).
//!
//! Model: partial correctness over `i64` (64-bit bit-vectors) and `bool`.
//! Every trapping step (`+ - *` and unary `-` leaving i64, `/` or `%` by
//! zero or `MIN / -1`, a shift amount outside 0..=63, `abs(MIN)`) is
//! assumed not to happen: its no-trap condition joins the path condition.
//!
//! The CFG is cut at each loop header (the target of a DFS back edge).
//! One region runs from the entry and one from each header; a region is
//! executed symbolically in topological order, merging locals with `ite`
//! and path conditions with `or`. Reaching a header checks its invariants
//! (`InvariantEntry` from a forward edge, `InvariantPreserved` from a back
//! edge); the header's own region starts from the entry state with every
//! local the loop writes havocked and assumes the invariants. A call to a
//! contracted function checks its `@requires` and assumes its `@ensures`;
//! any other call returns a fresh value.
//!
//! A function with no contracts of its own is encoded leniently, so the
//! `@requires` of the calls it makes are still checked: a value or
//! statement the model does not cover becomes an opaque fresh value, and an
//! obligation that depends on one is marked `approximate`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use kryos_ast::{ghost_target, LOOP_INV_FN};
use kryos_mir::ir::{
    BasicBlock, Instruction, MirBinOp, MirFunction, MirModule, MirType, MirUnOp, Operand, Constant, RValue, Terminator,
};

use crate::smt::{self, Sort};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObligationKind {
    RequiresAtCall,
    Ensures,
    InvariantEntry,
    InvariantPreserved,
}

/// One query: `unsat` proves it, `sat` refutes it with a model of
/// `model_vars`.
#[derive(Debug, Clone, PartialEq)]
pub struct Obligation {
    pub kind: ObligationKind,
    /// Index of the contract: the callee's `@requires` for `RequiresAtCall`,
    /// the function's `@ensures` for `Ensures`, and for the invariant kinds
    /// the invariant's position among all of the function's `@invariant`s
    /// in source order.
    pub contract_index: usize,
    pub callee: Option<String>,
    pub query: String,
    /// (source parameter name, SMT symbol).
    pub model_vars: Vec<(String, String)>,
    /// Source line of the statement the obligation comes from, when the
    /// MIR carries line markers (the call for `RequiresAtCall`, the
    /// `return` for `Ensures`).
    pub line: Option<u32>,
    /// The query depends on a value the encoder does not model (an opaque
    /// value in a function without contracts of its own), so a
    /// counterexample may not be real: `sat` means unknown, `unsat` still
    /// proves the obligation.
    pub approximate: bool,
    /// The query depends on a value cut at a loop head or returned by a
    /// call: a counterexample is a state the invariants and callee
    /// contracts allow, not necessarily a run. Such values are in
    /// `model_vars` under a descriptive label.
    pub relative: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FnObligations {
    pub function: String,
    /// Why the function could not be encoded; `items` is then empty.
    pub unknown: Option<String>,
    pub items: Vec<Obligation>,
    /// The function has contracts or invariants of its own (not only
    /// calls to contracted functions).
    pub has_own: bool,
}

type Fail = String;

#[derive(Default)]
struct Ghosts<'m> {
    requires: Vec<&'m MirFunction>,
    ensures: Vec<&'m MirFunction>,
}

/// A function's ghost bodies, each with its position in the source order.
type Indexed<'m> = Vec<(usize, &'m MirFunction)>;

fn ghost_table(module: &MirModule) -> HashMap<&str, Ghosts<'_>> {
    let mut idx: HashMap<&str, (Indexed<'_>, Indexed<'_>)> = HashMap::new();
    for f in &module.functions {
        if let Some((target, is_req, i)) = ghost_target(&f.name) {
            let e = idx.entry(target).or_default();
            if is_req { e.0.push((i, f)) } else { e.1.push((i, f)) }
        }
    }
    idx.into_iter()
        .map(|(k, (mut r, mut e))| {
            r.sort_by_key(|p| p.0);
            e.sort_by_key(|p| p.0);
            (k, Ghosts { requires: r.into_iter().map(|p| p.1).collect(), ensures: e.into_iter().map(|p| p.1).collect() })
        })
        .collect()
}

fn is_marker(ins: &Instruction) -> bool {
    matches!(ins, Instruction::Assign { value: RValue::Call { func, .. }, .. } if func == LOOP_INV_FN)
}

fn calls_any(f: &MirFunction, names: &HashMap<&str, Ghosts<'_>>) -> bool {
    f.blocks.iter().flat_map(|b| &b.instructions).any(|ins| match ins {
        Instruction::Assign { value: RValue::Call { func, .. }, .. } => func == LOOP_INV_FN || names.contains_key(func.as_str()),
        _ => false,
    })
}

/// The obligations of each target function. With no targets, every
/// function that has a contract, an invariant or a call to a contracted
/// function.
pub fn obligations(module: &MirModule, targets: &[String]) -> Vec<FnObligations> {
    let ghosts = ghost_table(module);
    let by_name: HashMap<&str, &MirFunction> = module.functions.iter().map(|f| (f.name.as_str(), f)).collect();
    let chosen: Vec<&MirFunction> = if targets.is_empty() {
        module
            .functions
            .iter()
            .filter(|f| ghost_target(&f.name).is_none() && (ghosts.contains_key(f.name.as_str()) || calls_any(f, &ghosts)))
            .collect()
    } else {
        targets.iter().filter_map(|t| by_name.get(t.as_str()).copied()).collect()
    };
    chosen
        .into_iter()
        .map(|f| {
            let mut enc = Encoder {
                by_name: &by_name,
                ghosts: &ghosts,
                lines: Vec::new(),
                next: 0,
                items: Vec::new(),
                model_vars: Vec::new(),
                lenient: false,
                tainted: HashSet::new(),
                cut: HashSet::new(),
                check_base: None,
            };
            let has_own = ghosts.contains_key(f.name.as_str()) || f.blocks.iter().flat_map(|b| &b.instructions).any(is_marker);
            match enc.function(f) {
                Ok(()) => FnObligations { function: f.name.clone(), unknown: None, items: enc.items, has_own },
                Err(why) => FnObligations { function: f.name.clone(), unknown: Some(why), items: Vec::new(), has_own },
            }
        })
        .collect()
}

fn sort_of(ty: &MirType) -> Result<Option<Sort>, ()> {
    match ty {
        MirType::I64 => Ok(Some(Sort::Bv)),
        MirType::Bool => Ok(Some(Sort::Bool)),
        MirType::Void => Ok(None),
        _ => Err(()),
    }
}

fn check_types(f: &MirFunction) -> Result<(), Fail> {
    for l in &f.locals {
        if sort_of(&l.ty).is_err() {
            let who = match &l.name {
                Some(n) => format!("`{n}`"),
                None => "a temporary".to_string(),
            };
            return Err(format!("{who} has type `{}`, which --verify does not model (only i64 and bool)", l.ty));
        }
    }
    if sort_of(&f.ret_ty).is_err() {
        return Err(format!("`{}` returns `{}`, which --verify does not model (only i64 and bool)", f.name, f.ret_ty));
    }
    Ok(())
}

fn local_sort(f: &MirFunction, id: u32) -> Result<Option<Sort>, Fail> {
    let l = f.locals.iter().find(|l| l.id.0 == id).ok_or_else(|| format!("local _{id} is not declared"))?;
    sort_of(&l.ty).map_err(|_| format!("local _{id} has type `{}`, which --verify does not model", l.ty))
}

fn successors(t: &Terminator) -> Vec<u32> {
    match t {
        Terminator::Goto(b) => vec![b.0],
        Terminator::Branch { then_block, else_block, .. } => vec![then_block.0, else_block.0],
        Terminator::Switch { targets, default, .. } => targets.iter().map(|p| p.1 .0).chain(std::iter::once(default.0)).collect(),
        Terminator::Return(_) | Terminator::Unreachable => Vec::new(),
    }
}

struct Cfg<'f> {
    blocks: HashMap<u32, &'f BasicBlock>,
    entry: u32,
    back: HashSet<(u32, u32)>,
    headers: HashSet<u32>,
}

impl<'f> Cfg<'f> {
    fn new(f: &'f MirFunction) -> Result<Self, Fail> {
        let blocks: HashMap<u32, &BasicBlock> = f.blocks.iter().map(|b| (b.id.0, b)).collect();
        let entry = f.blocks.first().ok_or_else(|| format!("`{}` has no body", f.name))?.id.0;
        let mut back = HashSet::new();
        let mut state: HashMap<u32, u8> = HashMap::new(); // 1 on stack, 2 done
        let mut stack: Vec<(u32, usize)> = vec![(entry, 0)];
        state.insert(entry, 1);
        while let Some((b, i)) = stack.pop() {
            let succ = successors(&blocks.get(&b).ok_or_else(|| format!("bb{b} is missing"))?.terminator);
            if i < succ.len() {
                stack.push((b, i + 1));
                let t = succ[i];
                match state.get(&t) {
                    Some(1) => {
                        back.insert((b, t));
                    }
                    Some(_) => {}
                    None => {
                        state.insert(t, 1);
                        stack.push((t, 0));
                    }
                }
            } else {
                state.insert(b, 2);
            }
        }
        let headers = back.iter().map(|e| e.1).collect();
        Ok(Cfg { blocks, entry, back, headers })
    }

    fn succ(&self, b: u32) -> Vec<u32> {
        self.blocks.get(&b).map(|bb| successors(&bb.terminator)).unwrap_or_default()
    }

    /// Blocks reachable from `start` without entering a header, in
    /// topological order, restricted to `allowed`.
    fn topo(&self, start: u32, allowed: &dyn Fn(u32) -> bool) -> Vec<u32> {
        let mut seen = HashSet::from([start]);
        let mut post = Vec::new();
        let mut stack: Vec<(u32, usize)> = vec![(start, 0)];
        while let Some((b, i)) = stack.pop() {
            let succ = self.succ(b);
            if i < succ.len() {
                stack.push((b, i + 1));
                let t = succ[i];
                if !self.headers.contains(&t) && allowed(t) && seen.insert(t) {
                    stack.push((t, 0));
                }
            } else {
                post.push(b);
            }
        }
        post.reverse();
        post
    }
}

/// Loop structure of the function being verified.
struct Loops {
    /// (block, instruction index) of each invariant marker -> its position
    /// among the function's invariants.
    marks: HashMap<(u32, usize), usize>,
    /// Header -> blocks that evaluate its invariants.
    prefix: HashMap<u32, HashSet<u32>>,
    /// Header -> locals its loop assigns.
    written: HashMap<u32, BTreeSet<u32>>,
}

fn loops(f: &MirFunction, cfg: &Cfg<'_>, lenient: bool) -> Result<Loops, Fail> {
    let mut headers: Vec<u32> = cfg.headers.iter().copied().collect();
    headers.sort_unstable();
    let mut marks = HashMap::new();
    let mut prefix = HashMap::new();
    let mut written = HashMap::new();
    let mut preds: HashMap<u32, Vec<u32>> = HashMap::new();
    for b in &f.blocks {
        for s in successors(&b.terminator) {
            preds.entry(s).or_default().push(b.id.0);
        }
    }
    for &h in &headers {
        let order = cfg.topo(h, &|_| true);
        let has_marker = |b: u32| cfg.blocks[&b].instructions.iter().any(is_marker);
        let mut reach: HashSet<u32> = HashSet::new();
        for &b in order.iter().rev() {
            if has_marker(b) || cfg.succ(b).iter().any(|s| reach.contains(s)) {
                reach.insert(b);
            }
        }
        if reach.is_empty() && !lenient {
            return Err(format!("a loop in `{}` has no @invariant; --verify needs one on every loop", f.name));
        }
        for &b in &order {
            if reach.contains(&b) {
                for (i, ins) in cfg.blocks[&b].instructions.iter().enumerate() {
                    if is_marker(ins) {
                        let n = marks.len();
                        marks.insert((b, i), n);
                    }
                }
            }
        }
        prefix.insert(h, reach);
        let mut body = HashSet::from([h]);
        let mut work: Vec<u32> = cfg.back.iter().filter(|e| e.1 == h).map(|e| e.0).collect();
        while let Some(b) = work.pop() {
            if body.insert(b) {
                work.extend(preds.get(&b).into_iter().flatten().copied());
            }
        }
        let w: BTreeSet<u32> = body
            .iter()
            .flat_map(|b| &cfg.blocks[b].instructions)
            .filter_map(|ins| match ins {
                Instruction::Assign { dest, .. } => Some(dest.0),
                _ => None,
            })
            .collect();
        written.insert(h, w);
    }
    Ok(Loops { marks, prefix, written })
}

#[derive(Clone, Debug)]
struct State {
    pc: String,
    vals: HashMap<u32, String>,
    /// Last `DebugLine` seen on the way here.
    line: Option<u32>,
}

#[derive(Clone, Copy)]
enum Mode {
    /// Markers are assumed.
    Normal,
    /// Markers are checked as this kind of obligation.
    Check(ObligationKind),
}

#[derive(Default)]
struct Out {
    /// Header -> (states arriving by forward edges, by back edges).
    arrivals: BTreeMap<u32, (Vec<State>, Vec<State>)>,
    returns: Vec<(State, Option<String>)>,
}

struct Encoder<'a, 'm> {
    by_name: &'a HashMap<&'m str, &'m MirFunction>,
    ghosts: &'a HashMap<&'m str, Ghosts<'m>>,
    /// Declarations and definitions, in dependency order.
    lines: Vec<String>,
    next: usize,
    items: Vec<Obligation>,
    model_vars: Vec<(String, String)>,
    /// Encoding a function without contracts of its own.
    lenient: bool,
    /// Symbols that depend on an opaque value.
    tainted: HashSet<String>,
    /// Symbols that depend on a loop-head or call-result value.
    cut: HashSet<String>,
    /// While checking invariants: the path condition on arrival at the
    /// loop head, before the invariant expressions were evaluated.
    check_base: Option<String>,
}

impl<'a, 'm> Encoder<'a, 'm> {
    fn is_tainted(&self, term: &str) -> bool {
        mentions(&self.tainted, term)
    }

    fn is_cut(&self, term: &str) -> bool {
        mentions(&self.cut, term)
    }

    /// A value fixed only by invariants or callee contracts, shown in a
    /// counterexample under `label` when it has one.
    fn cut_value(&mut self, sort: Sort, label: Option<String>) -> String {
        let n = self.fresh(sort);
        self.cut.insert(n.clone());
        if let Some(label) = label {
            self.model_vars.push((label, n.clone()));
        }
        n
    }

    /// A value the model does not cover.
    fn opaque(&mut self, sort: Sort) -> String {
        let n = self.fresh(sort);
        self.tainted.insert(n.clone());
        n
    }

    /// In a lenient function, something unmodeled yields an opaque value
    /// (or nothing for a void or unmodeled destination); otherwise it makes
    /// the function unknown.
    fn unmodeled(&mut self, dsort: Option<Sort>, why: String) -> Result<Option<String>, Fail> {
        if self.lenient {
            Ok(dsort.map(|s| self.opaque(s)))
        } else {
            Err(why)
        }
    }

    fn sort(&self, f: &MirFunction, id: u32) -> Result<Option<Sort>, Fail> {
        match local_sort(f, id) {
            Err(_) if self.lenient => Ok(None),
            r => r,
        }
    }

    fn fresh(&mut self, sort: Sort) -> String {
        let n = format!("h_{}", self.next);
        self.next += 1;
        self.lines.push(format!("(declare-const {n} {})", sort.smt()));
        n
    }

    /// A name for `term` (kept as is when it is already atomic), so shared
    /// subterms are written once.
    fn bind(&mut self, sort: Sort, term: &str) -> String {
        if !term.contains(' ') {
            return term.to_string();
        }
        let n = format!("t_{}", self.next);
        self.next += 1;
        self.lines.push(format!("(define-fun {n} () {} {term})", sort.smt()));
        if self.is_tainted(term) {
            self.tainted.insert(n.clone());
        }
        if self.is_cut(term) {
            self.cut.insert(n.clone());
        }
        n
    }

    fn assume(&mut self, st: &mut State, fact: &str) {
        st.pc = self.bind(Sort::Bool, &smt::and(&[st.pc.clone(), fact.to_string()]));
    }

    #[allow(clippy::too_many_arguments)]
    fn oblige(&mut self, kind: ObligationKind, contract_index: usize, callee: Option<&str>, line: Option<u32>, pc: &str, goal: &str) {
        let mut q = String::from("(set-option :produce-models true)\n(set-logic QF_BV)\n");
        for l in &self.lines {
            q.push_str(l);
            q.push('\n');
        }
        q.push_str(&format!("(assert {pc})\n(assert (not {goal}))\n(check-sat)\n"));
        if !self.model_vars.is_empty() {
            let syms: Vec<&str> = self.model_vars.iter().map(|v| v.1.as_str()).collect();
            q.push_str(&format!("(get-value ({}))\n", syms.join(" ")));
        }
        self.items.push(Obligation {
            kind,
            contract_index,
            callee: callee.map(str::to_string),
            query: q,
            model_vars: self.model_vars.clone(),
            line,
            approximate: self.is_tainted(pc) || self.is_tainted(goal),
            relative: self.is_cut(pc) || self.is_cut(goal),
        });
    }

    fn function(&mut self, f: &'m MirFunction) -> Result<(), Fail> {
        let own = self.ghosts.contains_key(f.name.as_str()) || f.blocks.iter().flat_map(|b| &b.instructions).any(is_marker);
        self.lenient = !own;
        if own {
            check_types(f)?;
        }
        let cfg = Cfg::new(f)?;
        let lp = loops(f, &cfg, self.lenient)?;
        let mut st = State { pc: "true".to_string(), vals: HashMap::new(), line: None };
        let mut params = Vec::new();
        for p in &f.params {
            let Some(sort) = sort_of(&p.ty).ok().flatten() else {
                if self.lenient {
                    continue;
                }
                return Err(format!("a parameter of `{}` has type `{}`", f.name, p.ty));
            };
            let name = f.locals.iter().find(|l| l.id == p.local).and_then(|l| l.name.clone()).unwrap_or_else(|| format!("arg{}", p.local.0));
            let sym = smt::param_symbol(&name);
            self.lines.push(format!("(declare-const {sym} {})", sort.smt()));
            st.vals.insert(p.local.0, sym.clone());
            self.model_vars.push((name, sym.clone()));
            params.push(sym);
        }
        if let Some(g) = self.ghosts.get(f.name.as_str()) {
            for req in &g.requires {
                let (def, val) = self.inline(req, &params)?;
                self.assume(&mut st, &format!("(=> {def} {val})"));
            }
        }
        self.region(f, &cfg, &lp, &params, cfg.entry, st)
    }

    fn region(&mut self, f: &'m MirFunction, cfg: &Cfg<'m>, lp: &Loops, params: &[String], start: u32, st: State) -> Result<(), Fail> {
        let allowed: HashSet<u32> = cfg.topo(start, &|_| true).into_iter().collect();
        let out = self.run(f, cfg, lp, start, st, Mode::Normal, &allowed)?;
        for (rs, ret) in out.returns {
            let ens = self.ghosts.get(f.name.as_str()).map(|g| g.ensures.clone()).unwrap_or_default();
            for (j, e) in ens.iter().enumerate() {
                let mut args = params.to_vec();
                if sort_of(&f.ret_ty).ok().flatten().is_some() {
                    args.push(ret.clone().ok_or_else(|| format!("`{}` returns without a value", f.name))?);
                }
                // A contract that traps does not hold: oblige its no-trap
                // condition with its value (assuming it would make the
                // obligation vacuous).
                let (def, val) = self.inline(e, &args)?;
                let goal = self.bind(Sort::Bool, &smt::and(&[def, val]));
                let pc = rs.pc.clone();
                self.oblige(ObligationKind::Ensures, j, None, rs.line, &pc, &goal);
            }
        }
        for (h, (entries, backs)) in out.arrivals {
            if !backs.is_empty() {
                let s = self.merge(f, backs)?;
                self.check(f, cfg, lp, h, s, ObligationKind::InvariantPreserved)?;
            }
            if !entries.is_empty() {
                let s = self.merge(f, entries)?;
                self.check(f, cfg, lp, h, s.clone(), ObligationKind::InvariantEntry)?;
                let mut hs = s;
                let no_inv = lp.prefix[&h].is_empty();
                for &l in &lp.written[&h] {
                    if let Some(sort) = self.sort(f, l)? {
                        let v = if no_inv { self.opaque(sort) } else { self.cut_value(sort, local_label(f, l).map(|n| format!("{n} at the loop head"))) };
                        hs.vals.insert(l, v);
                    }
                }
                self.region(f, cfg, lp, params, h, hs)?;
            }
        }
        Ok(())
    }

    fn check(&mut self, f: &'m MirFunction, cfg: &Cfg<'m>, lp: &Loops, h: u32, st: State, kind: ObligationKind) -> Result<(), Fail> {
        let allowed = lp.prefix[&h].clone();
        if allowed.is_empty() {
            return Ok(());
        }
        let saved = self.check_base.replace(st.pc.clone());
        let r = self.run(f, cfg, lp, h, st, Mode::Check(kind), &allowed).map(|_| ());
        self.check_base = saved;
        r
    }

    /// The (no-trap condition, value) of a `@requires` / `@ensures` ghost
    /// applied to `args`.
    fn inline(&mut self, g: &'m MirFunction, args: &[String]) -> Result<(String, String), Fail> {
        check_types(g).map_err(|e| format!("a contract of `{}`: {e}", ghost_target(&g.name).map(|t| t.0).unwrap_or("?")))?;
        let cfg = Cfg::new(g)?;
        if !cfg.back.is_empty() || g.params.len() != args.len() {
            return Err(format!("contract `{}` has a shape --verify does not model", g.name));
        }
        let lp = Loops { marks: HashMap::new(), prefix: HashMap::new(), written: HashMap::new() };
        let mut st = State { pc: "true".to_string(), vals: HashMap::new(), line: None };
        for (p, a) in g.params.iter().zip(args) {
            st.vals.insert(p.local.0, a.clone());
        }
        let allowed: HashSet<u32> = g.blocks.iter().map(|b| b.id.0).collect();
        let out = self.run(g, &cfg, &lp, cfg.entry, st, Mode::Normal, &allowed)?;
        let rets: Vec<(String, String)> = out.returns.into_iter().map(|(s, v)| (s.pc, v.unwrap_or_else(|| "true".to_string()))).collect();
        let def = self.bind(Sort::Bool, &smt::or(&rets.iter().map(|r| r.0.clone()).collect::<Vec<_>>()));
        let val = match rets.split_last() {
            None => "true".to_string(),
            Some((last, rest)) => {
                let mut acc = last.1.clone();
                for (p, v) in rest.iter().rev() {
                    acc = format!("(ite {p} {v} {acc})");
                }
                self.bind(Sort::Bool, &acc)
            }
        };
        Ok((def, val))
    }

    fn merge(&mut self, f: &MirFunction, mut states: Vec<State>) -> Result<State, Fail> {
        if states.len() == 1 {
            return Ok(states.pop().expect("one state"));
        }
        let pc = self.bind(Sort::Bool, &smt::or(&states.iter().map(|s| s.pc.clone()).collect::<Vec<_>>()));
        let keys: BTreeSet<u32> = states.iter().flat_map(|s| s.vals.keys().copied()).collect();
        let mut vals = HashMap::new();
        for k in keys {
            let present: Vec<(&str, &str)> = states.iter().filter_map(|s| s.vals.get(&k).map(|v| (s.pc.as_str(), v.as_str()))).collect();
            let (last, rest) = present.split_last().expect("key present");
            let v = if rest.iter().all(|p| p.1 == last.1) {
                last.1.to_string()
            } else {
                let mut acc = last.1.to_string();
                for (p, t) in rest.iter().rev() {
                    acc = format!("(ite {p} {t} {acc})");
                }
                let sort = local_sort(f, k)?.ok_or_else(|| format!("local _{k} is void"))?;
                self.bind(sort, &acc)
            };
            vals.insert(k, v);
        }
        let line = states.iter().find_map(|s| s.line);
        Ok(State { pc, vals, line })
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        &mut self,
        f: &'m MirFunction,
        cfg: &Cfg<'m>,
        lp: &Loops,
        start: u32,
        init: State,
        mode: Mode,
        allowed: &HashSet<u32>,
    ) -> Result<Out, Fail> {
        let mut out = Out::default();
        let mut incoming: HashMap<u32, Vec<State>> = HashMap::from([(start, vec![init])]);
        for b in cfg.topo(start, &|t| allowed.contains(&t)) {
            let Some(states) = incoming.remove(&b) else { continue };
            let mut st = self.merge(f, states)?;
            let block = cfg.blocks[&b];
            for (i, ins) in block.instructions.iter().enumerate() {
                self.instr(f, lp, b, i, ins, &mut st, mode)?;
            }
            let mut edges: Vec<(u32, String)> = Vec::new();
            match &block.terminator {
                Terminator::Return(v) => {
                    if matches!(mode, Mode::Normal) {
                        let v = match v {
                            Some(o) if self.operand_sort(f, o).is_ok() => Some(self.operand(f, o, &st)?),
                            _ => None,
                        };
                        out.returns.push((st.clone(), v));
                    }
                }
                Terminator::Goto(t) => edges.push((t.0, st.pc.clone())),
                Terminator::Branch { cond, then_block, else_block } => {
                    let c = self.operand(f, cond, &st)?;
                    let yes = self.bind(Sort::Bool, &smt::and(&[st.pc.clone(), c.clone()]));
                    let no = self.bind(Sort::Bool, &smt::and(&[st.pc.clone(), format!("(not {c})")]));
                    edges.push((then_block.0, yes));
                    edges.push((else_block.0, no));
                }
                Terminator::Switch { value, targets, default } => {
                    let v = self.operand(f, value, &st)?;
                    let mut others = Vec::new();
                    for (k, t) in targets {
                        let eq = format!("(= {v} {})", smt::bv_const(*k));
                        let pc = self.bind(Sort::Bool, &smt::and(&[st.pc.clone(), eq.clone()]));
                        edges.push((t.0, pc));
                        others.push(format!("(not {eq})"));
                    }
                    others.insert(0, st.pc.clone());
                    let pc = self.bind(Sort::Bool, &smt::and(&others));
                    edges.push((default.0, pc));
                }
                Terminator::Unreachable => {}
            }
            for (t, pc) in edges {
                let s = State { pc, vals: st.vals.clone(), line: st.line };
                if cfg.headers.contains(&t) {
                    if matches!(mode, Mode::Normal) {
                        let slot = out.arrivals.entry(t).or_default();
                        if cfg.back.contains(&(b, t)) { slot.1.push(s) } else { slot.0.push(s) }
                    }
                } else if allowed.contains(&t) {
                    incoming.entry(t).or_default().push(s);
                }
            }
        }
        Ok(out)
    }

    fn operand_sort(&self, f: &MirFunction, o: &Operand) -> Result<Sort, Fail> {
        match o {
            Operand::Local(l) => local_sort(f, l.0)?.ok_or_else(|| "a void value is used".to_string()),
            Operand::Constant(Constant::Int(_)) => Ok(Sort::Bv),
            Operand::Constant(Constant::Bool(_)) => Ok(Sort::Bool),
            Operand::Constant(_) => Err("a constant that is not i64 or bool".to_string()),
        }
    }

    fn operand(&mut self, f: &MirFunction, o: &Operand, st: &State) -> Result<String, Fail> {
        match o {
            Operand::Local(l) => match st.vals.get(&l.0) {
                Some(v) => Ok(v.clone()),
                None => {
                    let sort = local_sort(f, l.0)?.ok_or_else(|| "a void value is used".to_string())?;
                    Ok(self.fresh(sort))
                }
            },
            Operand::Constant(Constant::Int(v)) => Ok(smt::bv_const(*v)),
            Operand::Constant(Constant::Bool(b)) => Ok(smt::bool_const(*b)),
            Operand::Constant(_) => Err("a constant that is not i64 or bool".to_string()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn instr(&mut self, f: &'m MirFunction, lp: &Loops, b: u32, i: usize, ins: &Instruction, st: &mut State, mode: Mode) -> Result<(), Fail> {
        match ins {
            Instruction::Assign { dest, value } => {
                let dsort = self.sort(f, dest.0)?;
                if dsort.is_none() && !matches!(value, RValue::Call { .. }) {
                    return Ok(());
                }
                let term = if is_marker(ins) {
                    let RValue::Call { args, .. } = value else { unreachable!("marker is a call") };
                    let x = self.operand(f, args.first().ok_or("an @invariant marker without its expression")?, st)?;
                    let ord = *lp.marks.get(&(b, i)).ok_or("an @invariant outside a loop header")?;
                    match mode {
                        Mode::Normal => self.assume(st, &x),
                        Mode::Check(kind) => {
                            // st.pc carries the no-trap conditions of the
                            // invariant's evaluation: they are part of the
                            // goal, not assumptions.
                            let base = self.check_base.clone().unwrap_or_else(|| "true".to_string());
                            let goal = self.bind(Sort::Bool, &smt::and(&[st.pc.clone(), x.clone()]));
                            self.oblige(kind, ord, None, st.line, &base, &goal);
                        }
                    }
                    // The marker's MIR destination is typed `i64` (the call is
                    // known to no checker); its value is "true" either way.
                    Some(if dsort == Some(Sort::Bv) { smt::bv_const(1) } else { "true".to_string() })
                } else {
                    self.rvalue(f, value, st, dsort)?
                };
                if let (Some(sort), Some(t)) = (dsort, term) {
                    let v = self.bind(sort, &t);
                    st.vals.insert(dest.0, v);
                }
                Ok(())
            }
            Instruction::Drop { .. }
            | Instruction::DropIfNe { .. }
            | Instruction::ArcRetain { .. }
            | Instruction::ArcRelease { .. }
            | Instruction::Nop => Ok(()),
            Instruction::DebugLine(n) => {
                st.line = Some(*n);
                Ok(())
            }
            _ if self.lenient => Ok(()),
            _ => Err(format!("`{}` uses a statement --verify does not model", f.name)),
        }
    }

    fn rvalue(&mut self, f: &'m MirFunction, value: &RValue, st: &mut State, dsort: Option<Sort>) -> Result<Option<String>, Fail> {
        const MIN: &str = "#x8000000000000000";
        Ok(Some(match value {
            RValue::Use(o) => {
                let t = self.operand(f, o, st)?;
                // Lowering can copy a bool through an i64-typed temporary
                // (the invariant marker); keep the sorts apart.
                match (self.operand_sort(f, o), dsort) {
                    (Ok(Sort::Bv), Some(Sort::Bool)) => format!("(distinct {t} #x0000000000000000)"),
                    (Ok(Sort::Bool), Some(Sort::Bv)) => format!("(ite {t} #x0000000000000001 #x0000000000000000)"),
                    _ => t,
                }
            }
            RValue::ConstInt(v) => smt::bv_const(*v),
            RValue::ConstBool(b) => smt::bool_const(*b),
            RValue::BinOp { op, left, right } => {
                let sort = match self.operand_sort(f, left) {
                    Ok(s) => s,
                    Err(e) => return self.unmodeled(dsort, e),
                };
                let a = self.operand(f, left, st)?;
                let c = self.operand(f, right, st)?;
                match sort {
                    Sort::Bool => match op {
                        MirBinOp::Eq => format!("(= {a} {c})"),
                        MirBinOp::Neq => format!("(distinct {a} {c})"),
                        MirBinOp::And | MirBinOp::BitAnd => format!("(and {a} {c})"),
                        MirBinOp::Or | MirBinOp::BitOr => format!("(or {a} {c})"),
                        MirBinOp::BitXor => format!("(xor {a} {c})"),
                        _ => return self.unmodeled(dsort, format!("`{op:?}` on bool is not modeled")),
                    },
                    Sort::Bv => match op {
                        MirBinOp::Add | MirBinOp::Sub => {
                            let o = if matches!(op, MirBinOp::Add) { "bvadd" } else { "bvsub" };
                            self.assume(st, &smt::no_overflow_add_sub(o, &a, &c));
                            format!("({o} {a} {c})")
                        }
                        MirBinOp::Mul => {
                            self.assume(st, &smt::no_overflow_mul(&a, &c));
                            format!("(bvmul {a} {c})")
                        }
                        MirBinOp::Div | MirBinOp::Mod => {
                            self.assume(st, &format!("(and (distinct {c} #x0000000000000000) (not (and (= {a} {MIN}) (= {c} #xffffffffffffffff))))"));
                            let o = if matches!(op, MirBinOp::Div) { "bvsdiv" } else { "bvsrem" };
                            format!("({o} {a} {c})")
                        }
                        MirBinOp::Shl | MirBinOp::Shr => {
                            self.assume(st, &format!("(bvule {c} #x000000000000003f)"));
                            let o = if matches!(op, MirBinOp::Shl) { "bvshl" } else { "bvashr" };
                            format!("({o} {a} {c})")
                        }
                        MirBinOp::Eq => format!("(= {a} {c})"),
                        MirBinOp::Neq => format!("(distinct {a} {c})"),
                        MirBinOp::Lt => format!("(bvslt {a} {c})"),
                        MirBinOp::Gt => format!("(bvsgt {a} {c})"),
                        MirBinOp::LtEq => format!("(bvsle {a} {c})"),
                        MirBinOp::GtEq => format!("(bvsge {a} {c})"),
                        MirBinOp::BitAnd => format!("(bvand {a} {c})"),
                        MirBinOp::BitOr => format!("(bvor {a} {c})"),
                        MirBinOp::BitXor => format!("(bvxor {a} {c})"),
                        MirBinOp::Pow | MirBinOp::And | MirBinOp::Or => return self.unmodeled(dsort, format!("`{op:?}` on i64 is not modeled")),
                    },
                }
            }
            RValue::UnOp { op, operand } => {
                let sort = match self.operand_sort(f, operand) {
                    Ok(s) => s,
                    Err(e) => return self.unmodeled(dsort, e),
                };
                let a = self.operand(f, operand, st)?;
                match (op, sort) {
                    (MirUnOp::Not, Sort::Bool) => format!("(not {a})"),
                    (MirUnOp::Neg, Sort::Bv) => {
                        self.assume(st, &format!("(distinct {a} {MIN})"));
                        format!("(bvneg {a})")
                    }
                    (MirUnOp::Not | MirUnOp::BitNot, Sort::Bv) => format!("(bvnot {a})"),
                    _ => return self.unmodeled(dsort, format!("`{op:?}` on {sort:?} is not modeled")),
                }
            }
            RValue::Cast { operand, ty } => {
                let (Ok(from), Some(to)) = (self.operand_sort(f, operand), sort_of(ty).ok().flatten()) else {
                    return self.unmodeled(dsort, format!("a cast to `{ty}` is not modeled"));
                };
                let a = self.operand(f, operand, st)?;
                match (from, to) {
                    (x, y) if x == y => a,
                    (Sort::Bool, Sort::Bv) => format!("(ite {a} #x0000000000000001 #x0000000000000000)"),
                    _ => return self.unmodeled(dsort, format!("a cast to `{ty}` is not modeled")),
                }
            }
            RValue::Call { func, args } => return self.call(f, func, args, st, dsort),
            _ => return self.unmodeled(dsort, format!("`{}` uses an expression --verify does not model (only i64 and bool arithmetic, comparisons and calls)", f.name)),
        }))
    }

    fn call(&mut self, f: &'m MirFunction, func: &str, args: &[Operand], st: &mut State, dsort: Option<Sort>) -> Result<Option<String>, Fail> {
        let mut argv = Vec::new();
        let mut sorts = Vec::new();
        let mut opaque_arg = false;
        for a in args {
            match self.operand_sort(f, a) {
                Ok(s) => {
                    sorts.push(s);
                    argv.push(self.operand(f, a, st)?);
                }
                Err(_) if self.lenient => opaque_arg = true,
                Err(e) => return Err(e),
            }
        }
        if let Some(callee) = self.by_name.get(func).copied() {
            if ghost_target(func).is_some() {
                return Err(format!("`{}` calls contract `{func}`", f.name));
            }
            let contracted = self.ghosts.contains_key(func);
            if !contracted && self.lenient {
                return Ok(dsort.map(|s| self.opaque(s)));
            }
            if opaque_arg {
                return Err(format!("calls `{func}` with a value --verify does not model"));
            }
            for p in &callee.params {
                if sort_of(&p.ty).ok().flatten().is_none() {
                    return Err(format!("calls `{func}`, whose parameter type `{}` --verify does not model", p.ty));
                }
            }
            let rsort = sort_of(&callee.ret_ty).map_err(|_| format!("calls `{func}`, whose return type `{}` --verify does not model", callee.ret_ty))?;
            let (reqs, enss) = match self.ghosts.get(func) {
                Some(g) => (g.requires.clone(), g.ensures.clone()),
                None => (Vec::new(), Vec::new()),
            };
            for (i, r) in reqs.iter().enumerate() {
                let (def, val) = self.inline(r, &argv)?;
                let goal = self.bind(Sort::Bool, &smt::and(&[def, val]));
                let pc = st.pc.clone();
                self.oblige(ObligationKind::RequiresAtCall, i, Some(func), st.line, &pc, &goal);
            }
            let result = rsort.map(|s| self.cut_value(s, Some(format!("`{func}(..)` result"))));
            for e in &enss {
                let mut a = argv.clone();
                a.extend(result.clone());
                let (def, val) = self.inline(e, &a)?;
                self.assume(st, &format!("(=> {def} {val})"));
            }
            return Ok(result);
        }
        const MIN: &str = "#x8000000000000000";
        let all_bv = sorts.iter().all(|s| *s == Sort::Bv);
        Ok(Some(match (func, argv.as_slice()) {
            ("abs", [a]) if all_bv => {
                self.assume(st, &format!("(distinct {a} {MIN})"));
                format!("(ite (bvslt {a} #x0000000000000000) (bvneg {a}) {a})")
            }
            ("min", [a, b]) if all_bv => format!("(ite (bvsle {a} {b}) {a} {b})"),
            ("max", [a, b]) if all_bv => format!("(ite (bvsge {a} {b}) {a} {b})"),
            _ => return self.unmodeled(dsort, format!("calls `{func}`, which --verify does not model")),
        }))
    }
}

fn mentions(set: &HashSet<String>, term: &str) -> bool {
    !set.is_empty() && term.split(|c: char| c.is_whitespace() || c == '(' || c == ')').any(|t| set.contains(t))
}

/// A local's source name, `None` for a compiler temporary.
fn local_label(f: &MirFunction, id: u32) -> Option<String> {
    f.locals.iter().find(|l| l.id.0 == id).and_then(|l| l.name.clone()).map(|n| format!("`{n}`"))
}
