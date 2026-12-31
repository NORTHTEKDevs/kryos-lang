//! `verify_ownership`: the static MIR ownership verifier
//! (docs/mir-ownership-spec.md section 6).
//!
//! A forward dataflow over each function's CFG that tracks VALUES, not
//! locals: a counted local points at an abstract value (named by the
//! instruction that produced it), and each value carries how many references
//! this function holds to it. `_1 = _3` makes `_1` point at `_3`'s value
//! (an alias takes no reference), a retain adds one, a release removes one,
//! a store or a return hands one over. Only DEFINITE violations are reported:
//! anything that differs between paths becomes unknown and never produces a
//! finding, and neither does an unclassified call. The verifier never changes
//! the MIR.

use std::collections::{HashMap, HashSet};

use crate::ir::*;
use crate::own_effects::{inst_effects, terminator_reads, OwnEffect};

/// The counted types the verifier tracks (spec section 1). Phase 1 starts
/// with the reference-counted handles whose representation every backend
/// shares; struct / enum / tuple / dyn / shared values join once Tasks 4-5
/// unify their ABI.
pub fn is_tracked(ty: &MirType) -> bool {
    matches!(ty, MirType::Str | MirType::Array(..) | MirType::Map { .. } | MirType::Function { .. })
}

/// One verifier finding. `rule` is one of the spec's rule names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnershipIce {
    pub func: String,
    pub block: BlockId,
    pub inst: usize,
    pub rule: &'static str,
    pub local: LocalId,
    pub msg: String,
}

impl std::fmt::Display for OwnershipIce {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} in {} bb{}[{}] _{}: {}", self.rule, self.func, self.block.0, self.inst, self.local.0, self.msg)
    }
}

/// The abstract value a local points at: the site that produced it.
type ValId = u64;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Origin {
    /// Allocated by this function: its references are all accounted for here.
    Fresh,
    /// Lives elsewhere too (parameter, element, field, payload).
    Foreign,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Val {
    origin: Origin,
    /// References this function holds; `None` = unknown.
    owned: Option<u32>,
    /// Fresh, never handed to anything, and its last reference released.
    dead: bool,
    /// Passed to a call or stored: something else may hold it now.
    escaped: bool,
}

#[derive(Clone, PartialEq, Eq, Debug, Default)]
struct State {
    /// local -> value; `None` = unknown (paths disagree, or unclassified).
    loc: HashMap<u32, Option<ValId>>,
    vals: HashMap<ValId, Val>,
    /// enum local -> the variant it is known to hold on every path here.
    tags: HashMap<u32, i64>,
    /// tag local -> the enum local its `enum_tag` read.
    tag_of: HashMap<u32, u32>,
    /// Calls that may have raised an exception since the last
    /// `kryos_exception_check` on this path (`u32::MAX` once paths disagree).
    calls_since_check: u32,
    /// The destination of the last such call.
    last_call: Option<u32>,
    /// The last check on every path here found nothing pending.
    no_exc: bool,
    /// check-result local -> what its `true` edge means.
    checks: HashMap<u32, Pending>,
    /// The last instruction was a call the backends check the flag after,
    /// unless the next instruction is a MIR check.
    backend_check: bool,
}

/// The `true` edge of a branch on `kryos_exception_check()` (spec section 5).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pending {
    /// No call ran since a check that found nothing pending: never taken.
    Never,
    /// Taken when the call before the check raised. Only `kryos_exception_throw`
    /// sets the flag, and a function that raised returns 0 (`throw` lowers to
    /// `return 0`, the codegen exception exit returns a zero default), so the
    /// one call since the last check returned no reference. `None`: several
    /// calls ran, any of them may have raised and a later one still returned
    /// a real reference.
    Threw(Option<u32>),
}

/// Facts kept only where both paths agree.
fn agree<V: PartialEq + Copy>(a: &HashMap<u32, V>, b: &HashMap<u32, V>) -> HashMap<u32, V> {
    a.iter().filter(|(k, v)| b.get(k) == Some(v)).map(|(k, v)| (*k, *v)).collect()
}

impl State {
    /// Track enum variants and tag reads, so a `switch` on a tag whose variant
    /// is known on every incoming path follows only its own edge (a `try`
    /// that stores `Err` and then switches on it never takes the `Ok` edge).
    fn note_tags(&mut self, inst: &Instruction) {
        // Any write forgets what was known about the local, not only an
        // `Assign` (`Receive`, `ActorStateLoad`, `AddrOf`, ...: v1.6 B4).
        let (defs, _) = crate::liveness::inst_defs_uses(inst);
        for d in defs {
            let d = d.0;
            self.tags.remove(&d);
            self.tag_of.remove(&d);
            self.tag_of.retain(|_, e| *e != d);
        }
        let Instruction::Assign { dest, value } = inst else { return };
        let d = dest.0;
        match value {
            RValue::EnumVariant { variant_idx, .. } => {
                self.tags.insert(d, i64::from(*variant_idx));
            }
            RValue::EnumTag { operand: Operand::Local(e) } => {
                self.tag_of.insert(d, e.0);
            }
            _ => {}
        }
    }

    /// The one successor a switch on a known tag can take.
    fn known_switch_target(&self, t: &Terminator) -> Option<BlockId> {
        let Terminator::Switch { value: Operand::Local(v), targets, default } = t else { return None };
        let tag = *self.tags.get(self.tag_of.get(&v.0)?)?;
        Some(targets.iter().find(|(k, _)| *k == tag).map_or(*default, |(_, b)| *b))
    }

    fn merge(&self, o: &State) -> State {
        let mut loc = HashMap::new();
        for l in self.loc.keys().chain(o.loc.keys()) {
            let a = self.loc.get(l).copied().flatten();
            let b = o.loc.get(l).copied().flatten();
            loc.insert(*l, if a == b { a } else { None });
        }
        let mut vals = HashMap::new();
        for id in self.vals.keys().chain(o.vals.keys()) {
            let v = match (self.vals.get(id), o.vals.get(id)) {
                (Some(a), Some(b)) if a == b => *a,
                (Some(a), Some(b)) => Val {
                    origin: if a.origin == b.origin { a.origin } else { Origin::Foreign },
                    owned: None,
                    dead: false,
                    escaped: a.escaped || b.escaped,
                },
                (Some(a), None) | (None, Some(a)) => Val { owned: None, dead: false, ..*a },
                (None, None) => unreachable!(),
            };
            vals.insert(*id, v);
        }
        State {
            loc,
            vals,
            tags: agree(&self.tags, &o.tags),
            tag_of: agree(&self.tag_of, &o.tag_of),
            calls_since_check: if self.calls_since_check == o.calls_since_check { self.calls_since_check } else { u32::MAX },
            last_call: if self.last_call == o.last_call { self.last_call } else { None },
            no_exc: self.no_exc && o.no_exc,
            checks: agree(&self.checks, &o.checks),
            backend_check: self.backend_check && o.backend_check,
        }
    }

    fn val(&self, l: LocalId) -> Option<ValId> {
        self.loc.get(&l.0).copied().flatten()
    }

    /// Track the calls that may raise and the exception checks after them.
    /// A native other than `kryos_exception_throw` never sets the flag (it is
    /// the only setter in kryos-rt). Every module function counts, even one
    /// lowering treats as a builtin (`max`) and puts no check after: counting
    /// more calls only ever forgets less. The per-type copy helpers never
    /// raise, so they do not count.
    fn note_exc(&mut self, inst: &Instruction, user_fns: &HashSet<String>) {
        let mir_check = matches!(inst, Instruction::Assign { value: RValue::Call { func, .. }, .. }
            if func == "kryos_exception_check");
        if !mir_check {
            self.settle();
        }
        let Instruction::Assign { dest, value } = inst else { return };
        self.checks.remove(&dest.0);
        let raises = match value {
            RValue::Call { func, .. } if func == "kryos_exception_check" => {
                let fact = if self.no_exc && self.calls_since_check == 0 {
                    Pending::Never
                } else if self.calls_since_check == 1 {
                    Pending::Threw(self.last_call)
                } else {
                    Pending::Threw(None)
                };
                self.checks.insert(dest.0, fact);
                self.calls_since_check = 0;
                self.last_call = None;
                return;
            }
            RValue::Call { func, .. } => {
                (user_fns.contains(func) && !crate::ir::is_nothrow_copy_helper(func)) || func == "kryos_exception_throw"
            }
            RValue::CallIndirect { .. } | RValue::VtableCall { .. } => true,
            _ => false,
        };
        if raises {
            self.calls_since_check = self.calls_since_check.saturating_add(1);
            self.last_call = Some(dest.0);
            self.no_exc = false;
            self.backend_check = crate::ir::backend_checks_after_call(value);
        }
    }

    /// The backends check the flag right after most calls (unless a MIR check
    /// follows) and return from the function when it is set, so a path that
    /// goes on past that point has nothing pending.
    fn settle(&mut self) {
        if std::mem::take(&mut self.backend_check) {
            self.calls_since_check = 0;
            self.last_call = None;
            self.no_exc = true;
        }
    }

    /// `d` holds no reference: forget its value (and every alias of it).
    fn clear(&mut self, d: u32) {
        let Some(id) = self.loc.get(&d).copied().flatten() else { return };
        self.vals.remove(&id);
        for v in self.loc.values_mut() {
            if *v == Some(id) {
                *v = None;
            }
        }
    }

    /// The successors `t` can reach from this state, each with its own state.
    fn edges(&self, t: &Terminator) -> Vec<(BlockId, State)> {
        if let Some(only) = self.known_switch_target(t) {
            return vec![(only, self.clone())];
        }
        if let Terminator::Branch { cond: Operand::Local(c), then_block, else_block } = t {
            if let Some(p) = self.checks.get(&c.0) {
                let mut ok = self.clone();
                ok.no_exc = true;
                return match p {
                    Pending::Never => vec![(*else_block, ok)],
                    Pending::Threw(dest) => {
                        let mut thrown = self.clone();
                        if let Some(d) = dest {
                            thrown.clear(*d);
                        }
                        vec![(*then_block, thrown), (*else_block, ok)]
                    }
                };
            }
        }
        successors(t).into_iter().map(|b| (b, self.clone())).collect()
    }
}

fn successors(t: &Terminator) -> Vec<BlockId> {
    match t {
        Terminator::Goto(b) => vec![*b],
        Terminator::Branch { then_block, else_block, .. } => vec![*then_block, *else_block],
        Terminator::Switch { targets, default, .. } => {
            targets.iter().map(|(_, b)| *b).chain(std::iter::once(*default)).collect()
        }
        Terminator::Return(_) | Terminator::Unreachable => vec![],
    }
}

fn site(block: usize, inst: usize) -> ValId {
    ((block as u64) << 32) | inst as u64
}

type Finding = (&'static str, LocalId, &'static str);

struct Ctx<'a> {
    f: &'a MirFunction,
    tracked: HashSet<u32>,
    /// `str` / array locals: a struct literal copies them (spec section 4).
    copied_fields: HashSet<u32>,
    user_fns: &'a HashSet<String>,
    enums: &'a HashMap<String, Vec<EnumVariantDef>>,
}

/// Payload operands of an enum literal that the backends store WITHOUT a
/// copy: both copy a str / array payload only when `enum_defs` declares that
/// field's type, so a payload of an undeclared (template) enum is taken over.
fn uncopied_payloads(inst: &Instruction, enums: &HashMap<String, Vec<EnumVariantDef>>) -> Vec<u32> {
    let Instruction::Assign { value: RValue::EnumVariant { enum_name, variant_idx, fields }, .. } = inst else {
        return Vec::new();
    };
    let decl = enums.get(enum_name).and_then(|vs| vs.get(*variant_idx as usize));
    fields
        .iter()
        .enumerate()
        .filter_map(|(i, op)| match op {
            Operand::Local(l) => Some((i, l.0)),
            _ => None,
        })
        .filter(|(i, _)| !matches!(decl.and_then(|d| d.fields.get(*i)), Some(MirType::Str | MirType::Array(..))))
        .map(|(_, l)| l)
        .collect()
}

impl Ctx<'_> {
    fn entry_state(&self) -> State {
        let mut st = State::default();
        for (i, p) in self.f.params.iter().enumerate() {
            if self.tracked.contains(&p.local.0) {
                // Parameter conventions differ by function kind (plain fn,
                // method, lambda, actor handler, spawn wrapper): unknown count.
                let id = u64::MAX - i as u64;
                st.loc.insert(p.local.0, Some(id));
                st.vals.insert(id, Val { origin: Origin::Foreign, owned: None, dead: false, escaped: true });
            }
        }
        st
    }

    fn produce(&self, st: &mut State, d: LocalId, id: ValId, origin: Origin, owned: Option<u32>) {
        if self.tracked.contains(&d.0) {
            st.loc.insert(d.0, Some(id));
            st.vals.insert(id, Val { origin, owned, dead: false, escaped: false });
        }
    }

    fn release(&self, st: &mut State, l: LocalId, found: &mut Vec<Finding>) {
        let Some(id) = st.val(l) else { return };
        let v = st.vals.get_mut(&id).expect("value of a local exists");
        if v.dead {
            found.push(("double-drop", l, "released a value whose last reference this function already released"));
            return;
        }
        match v.owned {
            Some(0) => found.push(("drop-borrowed", l, "released a reference this function does not hold")),
            Some(n) => {
                v.owned = Some(n - 1);
                if n == 1 && v.origin == Origin::Fresh && !v.escaped {
                    v.dead = true;
                }
            }
            None => {}
        }
    }

    fn step(&self, st: &mut State, inst: &Instruction, at: (usize, usize), found: &mut Vec<Finding>) {
        let is_user = |name: &str| self.user_fns.contains(name);
        let is_call = matches!(inst, Instruction::Assign { value: RValue::Call { .. } | RValue::CallIndirect { .. }, .. })
            || matches!(inst, Instruction::StoreField { .. } | Instruction::StoreDeref { .. } | Instruction::Spawn { .. }
                | Instruction::Send { .. } | Instruction::ActorSend { .. });
        let id = site(at.0, at.1);
        let taken = uncopied_payloads(inst, self.enums);
        for e in inst_effects(inst, &is_user) {
            match e {
                OwnEffect::Read(l) if self.tracked.contains(&l.0) => {
                    if let Some(v) = st.val(l).and_then(|i| st.vals.get_mut(&i)) {
                        if v.dead {
                            found.push(("use-after-drop", l, "read of a value already released"));
                        } else if is_call {
                            v.escaped = true;
                        }
                    }
                }
                OwnEffect::Retain(l) if self.tracked.contains(&l.0) => {
                    if let Some(v) = st.val(l).and_then(|i| st.vals.get_mut(&i)) {
                        if v.dead {
                            found.push(("use-after-drop", l, "retain of a value already released"));
                        } else {
                            v.owned = v.owned.map(|n| n + 1);
                        }
                    }
                }
                OwnEffect::Free(l) if self.tracked.contains(&l.0) => self.release(st, l, found),
                OwnEffect::ReleaseIfNe { old, new } if self.tracked.contains(&old.0) => {
                    let (a, b) = (st.val(old), new.and_then(|n| st.val(n)));
                    match (a, b) {
                        (Some(x), Some(y)) if x == y => {}
                        // An overwrite releases the reference the PLACE held for its old
                        // value; for a value that lives elsewhere that is not one of ours.
                        (Some(x), Some(_)) if st.vals.get(&x).is_some_and(|v| v.origin == Origin::Foreign) => {
                            if let Some(v) = st.vals.get_mut(&x) {
                                v.owned = None;
                            }
                        }
                        (Some(_), Some(_)) => self.release(st, old, found),
                        (Some(x), None) => {
                            if let Some(v) = st.vals.get_mut(&x) {
                                v.owned = None;
                            }
                        }
                        _ => {}
                    }
                }
                OwnEffect::StructField(l) if self.copied_fields.contains(&l.0) && !taken.contains(&l.0) => {}
                OwnEffect::Consume(l) | OwnEffect::StructField(l) if self.tracked.contains(&l.0) => {
                    if let Some(v) = st.val(l).and_then(|i| st.vals.get_mut(&i)) {
                        v.escaped = true;
                        v.owned = v.owned.map(|n| n.saturating_sub(1));
                    }
                }
                OwnEffect::ProduceOwned(d) => self.produce(st, d, id, Origin::Fresh, Some(1)),
                OwnEffect::ProduceShared(d) => self.produce(st, d, id, Origin::Foreign, Some(1)),
                OwnEffect::ProduceBorrowed(d) => self.produce(st, d, id, Origin::Foreign, Some(0)),
                OwnEffect::ProduceFieldRead { dest, object } => {
                    let ty = |l: LocalId| self.f.locals.iter().find(|x| x.id == l).map(|x| &x.ty);
                    let retained = matches!(ty(object), Some(MirType::Struct(_)))
                        && matches!(ty(dest), Some(MirType::Str | MirType::Array(..) | MirType::Map { .. }));
                    // Anything else (a closure field, an opaque object) is a
                    // borrow whose later retain-after-store the model does not
                    // yet pair with its store: unclassified, as before Task 5.
                    if retained {
                        self.produce(st, dest, id, Origin::Foreign, Some(1));
                    } else if self.tracked.contains(&dest.0) {
                        st.loc.insert(dest.0, None);
                    }
                }
                OwnEffect::ProduceAlias { dest, src } if self.tracked.contains(&dest.0) => {
                    let v = st.val(src);
                    st.loc.insert(dest.0, v);
                }
                OwnEffect::ProduceUnknown(d) | OwnEffect::ProducePlain(d) if self.tracked.contains(&d.0) => {
                    st.loc.insert(d.0, None);
                }
                _ => {}
            }
        }
    }

    fn check_terminator(&self, st: &mut State, b: &BasicBlock, found: &mut Vec<Finding>) {
        for l in terminator_reads(&b.terminator) {
            if self.tracked.contains(&l.0) && st.val(l).and_then(|i| st.vals.get(&i)).is_some_and(|v| v.dead) {
                found.push(("use-after-drop", l, "terminator reads a released value"));
            }
        }
        let Terminator::Return(ret) = &b.terminator else { return };
        if let Some(Operand::Local(r)) = ret {
            if let Some(v) = st.val(*r).and_then(|i| st.vals.get_mut(&i)) {
                v.owned = v.owned.map(|n| n.saturating_sub(1));
            }
        }
        let mut leaked: Vec<(ValId, LocalId)> = Vec::new();
        for (id, v) in &st.vals {
            if v.owned.is_some_and(|n| n > 0) {
                let holder = st.loc.iter().filter(|(_, x)| **x == Some(*id)).map(|(l, _)| *l).min();
                if let Some(h) = holder {
                    leaked.push((*id, LocalId(h)));
                }
            }
        }
        leaked.sort_unstable();
        for (_, l) in leaked {
            found.push(("leak-on-return", l, "a reference this function holds is neither released nor returned"));
        }
    }
}

/// A call to the builtin `panic` / `exit` / `abort` never returns: the rest of
/// its block (and the block's terminator) is unreachable, so the path ends
/// there with whatever it still holds (the process is going away). A user
/// function of that name shadows the builtin and returns normally.
fn diverges(inst: &Instruction, user_fns: &HashSet<String>) -> bool {
    matches!(inst, Instruction::Assign { value: RValue::Call { func, .. }, .. }
        if matches!(func.as_str(), "panic" | "exit" | "abort") && !user_fns.contains(func))
}

/// Verify one function. Returns every definite violation, in block order.
pub fn verify_ownership(
    f: &MirFunction,
    user_fns: &HashSet<String>,
    enums: &HashMap<String, Vec<EnumVariantDef>>,
) -> Vec<OwnershipIce> {
    // A closure the lowering deliberately leaks (passed to an escaping
    // parameter) is not checked: spec section 6.
    let tracked: HashSet<u32> = f
        .locals
        .iter()
        .filter(|l| is_tracked(&l.ty) && !f.attributes.kept_fn_locals.contains(&l.id.0))
        .map(|l| l.id.0)
        .collect();
    let copied_fields: HashSet<u32> =
        f.locals.iter().filter(|l| matches!(l.ty, MirType::Str | MirType::Array(..))).map(|l| l.id.0).collect();
    let ctx = Ctx { f, tracked, copied_fields, user_fns, enums };
    if f.blocks.is_empty() || ctx.tracked.is_empty() {
        return Vec::new();
    }
    let index: HashMap<u32, usize> = f.blocks.iter().enumerate().map(|(i, b)| (b.id.0, i)).collect();
    let mut entry: Vec<Option<State>> = vec![None; f.blocks.len()];
    entry[0] = Some(ctx.entry_state());
    let mut work = vec![0usize];
    let mut scratch = Vec::new();
    while let Some(bi) = work.pop() {
        let b = &f.blocks[bi];
        let mut st = entry[bi].clone().expect("worklist block has a state");
        let mut ended = false;
        for (i, inst) in b.instructions.iter().enumerate() {
            ctx.step(&mut st, inst, (bi, i), &mut scratch);
            st.note_tags(inst);
            st.note_exc(inst, user_fns);
            if diverges(inst, user_fns) {
                ended = true;
                break;
            }
        }
        scratch.clear();
        if ended {
            continue;
        }
        st.settle();
        for (s, out) in st.edges(&b.terminator) {
            let Some(&si) = index.get(&s.0) else { continue };
            let merged = match &entry[si] {
                None => out,
                Some(old) => old.merge(&out),
            };
            if entry[si].as_ref() != Some(&merged) {
                entry[si] = Some(merged);
                work.push(si);
            }
        }
    }
    let mut out = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        let Some(mut st) = entry[bi].clone() else { continue };
        let mut found = Vec::new();
        let mut ended = false;
        for (i, inst) in b.instructions.iter().enumerate() {
            let before = found.len();
            ctx.step(&mut st, inst, (bi, i), &mut found);
            st.note_tags(inst);
            st.note_exc(inst, user_fns);
            for (rule, local, msg) in found.drain(before..).collect::<Vec<_>>() {
                out.push(OwnershipIce { func: f.name.clone(), block: b.id, inst: i, rule, local, msg: msg.into() });
            }
            if diverges(inst, user_fns) {
                ended = true;
                break;
            }
        }
        if ended {
            continue;
        }
        ctx.check_terminator(&mut st, b, &mut found);
        for (rule, local, msg) in found {
            out.push(OwnershipIce {
                func: f.name.clone(),
                block: b.id,
                inst: b.instructions.len(),
                rule,
                local,
                msg: msg.into(),
            });
        }
    }
    out
}

/// Verify every function of a module.
pub fn verify_ownership_module(m: &MirModule) -> Vec<OwnershipIce> {
    let user_fns: HashSet<String> = m.functions.iter().map(|f| f.name.clone()).collect();
    m.functions.iter().flat_map(|f| verify_ownership(f, &user_fns, &m.enum_defs)).collect()
}

/// `KRYOS_VERIFY_OWNERSHIP`: `deny` (default), `report`, `off` (bisecting only).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VerifyMode {
    Off,
    Report,
    Deny,
}

pub fn verify_mode() -> VerifyMode {
    match std::env::var("KRYOS_VERIFY_OWNERSHIP").as_deref() {
        Ok("off") => VerifyMode::Off,
        Ok("report") => VerifyMode::Report,
        _ => VerifyMode::Deny,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn l(n: u32) -> LocalId {
        LocalId(n)
    }
    fn local(n: u32, ty: MirType) -> MirLocal {
        MirLocal { id: l(n), name: None, ty, mutable: false }
    }
    fn block(id: u32, instructions: Vec<Instruction>, terminator: Terminator) -> BasicBlock {
        BasicBlock { id: BlockId(id), instructions, terminator }
    }
    fn s(dest: u32) -> Instruction {
        Instruction::Assign { dest: l(dest), value: RValue::StringConcat(vec![]) }
    }
    fn alias(dest: u32, src: u32) -> Instruction {
        Instruction::Assign { dest: l(dest), value: RValue::Use(Operand::Local(l(src))) }
    }
    fn call(dest: u32, f: &str, args: &[u32]) -> Instruction {
        Instruction::Assign {
            dest: l(dest),
            value: RValue::Call { func: f.into(), args: args.iter().map(|a| Operand::Local(l(*a))).collect() },
        }
    }
    fn drop(n: u32) -> Instruction {
        Instruction::Drop { local: l(n) }
    }
    fn strs(n: u32) -> Vec<MirLocal> {
        (0..n).map(|i| local(i, MirType::Str)).collect()
    }
    fn func(locals: Vec<MirLocal>, blocks: Vec<BasicBlock>) -> MirFunction {
        MirFunction {
            name: "f".into(),
            params: vec![],
            ret_ty: MirType::Void,
            blocks,
            locals,
            attributes: MirAttributes::default(),
            source_file: None,
            source_line: 0,
        }
    }
    fn rules(f: &MirFunction) -> Vec<&'static str> {
        rules_with(f, &HashMap::new())
    }
    fn rules_with(f: &MirFunction, enums: &HashMap<String, Vec<EnumVariantDef>>) -> Vec<&'static str> {
        verify_ownership(f, &HashSet::new(), enums).into_iter().map(|i| i.rule).collect()
    }
    fn variant(dest: u32, enum_name: &str, field: u32) -> Instruction {
        Instruction::Assign {
            dest: l(dest),
            value: RValue::EnumVariant {
                enum_name: enum_name.into(),
                variant_idx: 0,
                fields: vec![Operand::Local(l(field))],
            },
        }
    }

    #[test]
    fn a_path_ends_at_a_call_to_panic() {
        // `_0` is passed to `panic` and the block then falls through to a
        // return the program never reaches (stage1_mini_parser parse_primary).
        let f = func(strs(1), vec![block(0, vec![s(0), call(1, "panic", &[0])], ret())]);
        assert!(rules(&f).is_empty());
        let f = func(strs(1), vec![block(0, vec![s(0), call(1, "exit", &[0]), call(2, "abort", &[])], ret())]);
        assert!(rules(&f).is_empty());
    }

    #[test]
    fn a_user_function_named_panic_returns() {
        let f = func(strs(1), vec![block(0, vec![s(0), call(1, "panic", &[0])], ret())]);
        let user: HashSet<String> = ["panic".to_string()].into_iter().collect();
        let got: Vec<_> = verify_ownership(&f, &user, &HashMap::new()).into_iter().map(|i| i.rule).collect();
        assert_eq!(got, vec!["leak-on-return"]);
    }

    #[test]
    fn enum_payload_of_an_undefined_enum_is_taken_over() {
        // A generic template name (`E` in `E::variant#0(_0)`) has no entry in
        // enum_defs, so the backends store the payload without copying it.
        let f = func(vec![local(0, MirType::Str), local(1, MirType::I64)], vec![block(0, vec![s(0), variant(1, "E", 0)], ret())]);
        assert!(rules(&f).is_empty());
    }

    #[test]
    fn enum_payload_declared_str_is_copied() {
        let mut enums = HashMap::new();
        enums.insert("E".to_string(), vec![EnumVariantDef { name: "A".into(), fields: vec![MirType::Str] }]);
        let f = func(vec![local(0, MirType::Str), local(1, MirType::I64)], vec![block(0, vec![s(0), variant(1, "E", 0)], ret())]);
        assert_eq!(rules_with(&f, &enums), vec!["leak-on-return"]);
    }
    fn ret() -> Terminator {
        Terminator::Return(None)
    }

    /// `_0` released, `_1 = E::variant#1`, then `switch enum_tag(_1)` whose
    /// `0` edge releases `_0` again: that edge is infeasible.
    fn known_tag_switch(tag_edge: i64) -> MirFunction {
        let v1 = Instruction::Assign {
            dest: l(1),
            value: RValue::EnumVariant { enum_name: "E".into(), variant_idx: 1, fields: vec![] },
        };
        let tag = Instruction::Assign { dest: l(2), value: RValue::EnumTag { operand: Operand::Local(l(1)) } };
        let sw = Terminator::Switch {
            value: Operand::Local(l(2)),
            targets: vec![(tag_edge, BlockId(1))],
            default: BlockId(2),
        };
        func(
            vec![local(0, MirType::Str), local(1, MirType::I64), local(2, MirType::I64)],
            vec![block(0, vec![s(0), drop(0), v1, tag], sw), block(1, vec![drop(0)], ret()), block(2, vec![], ret())],
        )
    }

    #[test]
    fn switch_on_a_known_tag_skips_the_infeasible_edge() {
        assert!(rules(&known_tag_switch(0)).is_empty());
    }

    #[test]
    fn switch_on_a_known_tag_still_walks_its_own_edge() {
        assert_eq!(rules(&known_tag_switch(1)), vec!["double-drop"]);
    }

    /// v1.6 B3 (phase1 review M3): a write that is not an `Assign` (here a
    /// channel `Receive` into the enum local) forgets the known variant, so
    /// the `0` edge is walked and its double drop reported.
    #[test]
    fn a_receive_into_the_enum_local_forgets_its_tag() {
        let mut f = known_tag_switch(0);
        f.locals.push(local(3, MirType::I64));
        f.blocks[0].instructions.insert(3, Instruction::Receive { dest: l(1), channel: l(3) });
        assert_eq!(rules(&f), vec!["double-drop"]);
    }

    /// `_2 = _1.s` with `_1: P`: the read holds a reference of its own.
    fn struct_field_read(release: bool) -> MirFunction {
        let read = Instruction::Assign {
            dest: l(2),
            value: RValue::Field { object: Operand::Local(l(1)), field: "s".into() },
        };
        let mut insts = vec![read];
        if release {
            insts.push(drop(2));
        }
        func(
            vec![local(1, MirType::Struct("P".into())), local(2, MirType::Str)],
            vec![block(0, insts, ret())],
        )
    }

    #[test]
    fn struct_str_field_read_owns_its_reference() {
        assert_eq!(rules(&struct_field_read(false)), vec!["leak-on-return"]);
        assert!(rules(&struct_field_read(true)).is_empty());
    }

    #[test]
    fn clean_function_has_no_finding() {
        assert!(rules(&func(strs(1), vec![block(0, vec![s(0), drop(0)], ret())])).is_empty());
    }

    #[test]
    fn definite_double_drop() {
        assert_eq!(rules(&func(strs(1), vec![block(0, vec![s(0), drop(0), drop(0)], ret())])), vec!["double-drop"]);
    }

    #[test]
    fn double_drop_through_an_alias() {
        assert_eq!(
            rules(&func(strs(2), vec![block(0, vec![s(0), alias(1, 0), drop(0), drop(1)], ret())])),
            vec!["double-drop"]
        );
    }

    #[test]
    fn use_after_drop() {
        assert_eq!(
            rules(&func(strs(2), vec![block(0, vec![s(0), drop(0), alias(1, 0)], ret())])),
            vec!["use-after-drop"]
        );
    }

    #[test]
    fn leak_on_return() {
        assert_eq!(rules(&func(strs(1), vec![block(0, vec![s(0)], ret())])), vec!["leak-on-return"]);
    }

    #[test]
    fn a_kept_closure_is_not_tracked() {
        let mut f = func(strs(1), vec![block(0, vec![s(0)], ret())]);
        f.attributes.kept_fn_locals.push(0);
        assert!(rules(&f).is_empty());
    }

    #[test]
    fn returned_owned_value_is_not_a_leak() {
        let f = func(strs(1), vec![block(0, vec![s(0)], Terminator::Return(Some(Operand::Local(l(0)))))]);
        assert!(rules(&f).is_empty());
    }

    #[test]
    fn returning_an_alias_of_an_owned_value_is_not_a_leak() {
        // _1 = _0 ; return _1  (the vcopy helper shape)
        let f = func(strs(2), vec![block(0, vec![s(0), alias(1, 0)], Terminator::Return(Some(Operand::Local(l(1)))))]);
        assert!(rules(&f).is_empty());
    }

    #[test]
    fn retain_then_two_drops_is_balanced() {
        let f = func(
            strs(3),
            vec![block(0, vec![s(0), call(2, "kryos_string_retain_opt", &[0]), drop(0), drop(0)], ret())],
        );
        assert!(rules(&f).is_empty());
    }

    #[test]
    fn release_if_ne_of_distinct_values_releases_old() {
        let f = func(
            strs(3),
            vec![block(0, vec![s(0), s(1), call(2, "kryos_string_release_if_ne", &[0, 1]), drop(1)], ret())],
        );
        assert!(rules(&f).is_empty());
    }

    #[test]
    fn drop_on_one_branch_is_unknown_and_silent() {
        let cond = Operand::Constant(Constant::Bool(true));
        let f = func(
            strs(1),
            vec![
                block(0, vec![s(0)], Terminator::Branch { cond, then_block: BlockId(1), else_block: BlockId(2) }),
                block(1, vec![drop(0)], Terminator::Goto(BlockId(3))),
                block(2, vec![], Terminator::Goto(BlockId(3))),
                block(3, vec![drop(0)], ret()),
            ],
        );
        assert!(rules(&f).is_empty());
    }

    #[test]
    fn drop_of_uninit_slot_is_legal() {
        assert!(rules(&func(strs(1), vec![block(0, vec![drop(0)], ret())])).is_empty());
    }

    #[test]
    fn drop_of_a_borrowed_tuple_element() {
        let read = Instruction::Assign {
            dest: l(1),
            value: RValue::Field { object: Operand::Local(l(0)), field: "0".into() },
        };
        let f = func(vec![local(0, MirType::I64), local(1, MirType::Str)], vec![block(0, vec![read, drop(1)], ret())]);
        assert_eq!(rules(&f), vec!["drop-borrowed"]);
    }

    #[test]
    fn value_handed_to_a_call_is_not_reported_after_its_drop() {
        // push(_1, _0); drop(_0); _2 = _0  -- the container may hold it: not definite.
        let f = func(
            strs(3),
            vec![block(0, vec![s(0), call(1, "kryos_array_push", &[0]), drop(0), alias(2, 0)], ret())],
        );
        assert!(rules(&f).is_empty());
    }

    #[test]
    fn scalars_are_ignored() {
        let f = func(vec![local(0, MirType::I64)], vec![block(0, vec![drop(0), drop(0)], ret())]);
        assert!(rules(&f).is_empty());
    }

    #[test]
    fn push_returns_the_array_it_grew() {
        // _0 = [..]; retain(_0); _2 = push(_0, 1); drop(_0); return _2  (the `sel` shape)
        let push = Instruction::Assign {
            dest: l(2),
            value: RValue::Call {
                func: "push".into(),
                args: vec![Operand::Local(l(0)), Operand::Constant(Constant::Int(1))],
            },
        };
        let arr = MirType::Array(Box::new(MirType::I64), None);
        let f = func(
            vec![local(0, arr.clone()), local(1, MirType::I64), local(2, arr)],
            vec![block(
                0,
                vec![
                    Instruction::Assign { dest: l(0), value: RValue::Array(vec![]) },
                    call(1, "kryos_array_retain_opt", &[0]),
                    push,
                    drop(0),
                ],
                Terminator::Return(Some(Operand::Local(l(2)))),
            )],
        );
        assert!(rules(&f).is_empty());
    }

    #[test]
    fn global_set_takes_over_the_reference() {
        let set = Instruction::Assign {
            dest: l(1),
            value: RValue::Call {
                func: "kryos_global_set".into(),
                args: vec![Operand::Constant(Constant::Str("g".into())), Operand::Local(l(0))],
            },
        };
        let f = func(vec![local(0, MirType::Str), local(1, MirType::I64)], vec![block(0, vec![s(0), set], ret())]);
        assert!(rules(&f).is_empty());
    }

    #[test]
    fn a_dyn_call_after_a_clean_check_keeps_the_handler_edge() {
        // check (ok) ; _0 = ".."; _1 = d.m(); check -> [handler: drop _0 twice, ok: drop _0]
        let vcall = Instruction::Assign {
            dest: l(1),
            value: RValue::VtableCall {
                object: Operand::Local(l(2)),
                method_index: 0,
                args: vec![],
                return_ty: MirType::I64,
            },
        };
        let f = func(
            vec![local(0, MirType::Str), local(1, MirType::I64), local(2, MirType::I64), local(10, MirType::Bool), local(11, MirType::Bool)],
            vec![
                block(0, vec![check(10)], on(10, 1, 2)),
                block(1, vec![], ret()),
                block(2, vec![s(0), vcall, check(11)], on(11, 3, 4)),
                block(3, vec![drop(0), drop(0)], ret()),
                block(4, vec![drop(0)], ret()),
            ],
        );
        assert_eq!(user_rules(&f), vec!["double-drop"]);
    }

    #[test]
    fn a_nothrow_copy_helper_does_not_count_as_a_raising_call() {
        // _0 = g(); _1 = __kryos_vcopy_P(..); check -> [handler: return, ok: drop _0]
        let f = func(
            vec![local(0, MirType::Str), local(1, MirType::I64), local(10, MirType::Bool)],
            vec![
                block(0, vec![call(0, "g", &[]), call(1, "__kryos_vcopy_P", &[]), check(10)], on(10, 1, 2)),
                block(1, vec![], ret()),
                block(2, vec![drop(0)], ret()),
            ],
        );
        assert!(user_rules(&f).is_empty());
    }

    fn user_rules(f: &MirFunction) -> Vec<&'static str> {
        let user: HashSet<String> = ["g", "h", "__kryos_vcopy_P"].iter().map(|s| s.to_string()).collect();
        verify_ownership(f, &user, &HashMap::new()).into_iter().map(|i| i.rule).collect()
    }

    fn check(dest: u32) -> Instruction {
        call(dest, "kryos_exception_check", &[])
    }

    fn on(c: u32, then_block: u32, else_block: u32) -> Terminator {
        Terminator::Branch { cond: Operand::Local(l(c)), then_block: BlockId(then_block), else_block: BlockId(else_block) }
    }

    /// `_0 = g(); c = exception_check(); branch c -> [catch, ok]` where the
    /// catch edge returns without releasing `_0` (`try { let r = g() .. }`).
    /// `calls` user calls precede the check; `recheck` adds a second check
    /// on the ok edge with no call in between (the lowering emits one).
    fn try_call(calls: u32, recheck: bool) -> MirFunction {
        let mut insts: Vec<Instruction> = (0..calls).map(|i| call(i, if i == 0 { "g" } else { "h" }, &[])).collect();
        insts.push(check(10));
        let mut locals: Vec<MirLocal> = (0..calls).map(|i| local(i, MirType::Str)).collect();
        locals.push(local(10, MirType::Bool));
        locals.push(local(11, MirType::Bool));
        let drops: Vec<Instruction> = (0..calls).map(drop).collect();
        let ok = if recheck {
            vec![block(2, vec![check(11)], on(11, 1, 3)), block(3, drops, ret())]
        } else {
            vec![block(2, drops, ret())]
        };
        let mut blocks = vec![block(0, insts, on(10, 1, 2)), block(1, vec![], ret())];
        blocks.extend(ok);
        func(locals, blocks)
    }

    #[test]
    fn a_call_that_threw_returned_no_reference() {
        assert!(user_rules(&try_call(1, false)).is_empty());
    }

    #[test]
    fn a_recheck_with_no_call_since_the_last_check_cannot_fire() {
        assert!(user_rules(&try_call(1, true)).is_empty());
    }

    #[test]
    fn with_two_calls_before_the_check_only_the_last_may_have_thrown() {
        // The backends check after `g` (no MIR check follows it) and return
        // if it threw, so the catch edge is only reached with `g`'s result
        // live: that one leaks, the result of `h` (which threw) does not.
        assert_eq!(user_rules(&try_call(2, false)), vec!["leak-on-return"]);
    }

    #[test]
    fn a_call_the_backends_do_not_check_after_may_have_thrown_too() {
        // A user `max` gets no post-call check (the backends take it for the
        // builtin), so a throw in it is still pending at the MIR check.
        let mut f = try_call(2, false);
        if let Instruction::Assign { value: RValue::Call { func, .. }, .. } = &mut f.blocks[0].instructions[0] {
            *func = "max".into();
        }
        let user: HashSet<String> = ["max", "h"].iter().map(|s| s.to_string()).collect();
        let rules: Vec<&str> = verify_ownership(&f, &user, &HashMap::new()).into_iter().map(|i| i.rule).collect();
        assert_eq!(rules, vec!["leak-on-return", "leak-on-return"]);
    }
}
