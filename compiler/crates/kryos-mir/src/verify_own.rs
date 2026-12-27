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
        let Instruction::Assign { dest, value } = inst else { return };
        let d = dest.0;
        self.tags.remove(&d);
        self.tag_of.remove(&d);
        self.tag_of.retain(|_, e| *e != d);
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
        State { loc, vals, tags: agree(&self.tags, &o.tags), tag_of: agree(&self.tag_of, &o.tag_of) }
    }

    fn val(&self, l: LocalId) -> Option<ValId> {
        self.loc.get(&l.0).copied().flatten()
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

/// Verify one function. Returns every definite violation, in block order.
pub fn verify_ownership(
    f: &MirFunction,
    user_fns: &HashSet<String>,
    enums: &HashMap<String, Vec<EnumVariantDef>>,
) -> Vec<OwnershipIce> {
    let tracked: HashSet<u32> = f.locals.iter().filter(|l| is_tracked(&l.ty)).map(|l| l.id.0).collect();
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
        for (i, inst) in b.instructions.iter().enumerate() {
            ctx.step(&mut st, inst, (bi, i), &mut scratch);
            st.note_tags(inst);
        }
        scratch.clear();
        let succs = match st.known_switch_target(&b.terminator) {
            Some(only) => vec![only],
            None => successors(&b.terminator),
        };
        for s in succs {
            let Some(&si) = index.get(&s.0) else { continue };
            let merged = match &entry[si] {
                None => st.clone(),
                Some(old) => old.merge(&st),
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
        for (i, inst) in b.instructions.iter().enumerate() {
            let before = found.len();
            ctx.step(&mut st, inst, (bi, i), &mut found);
            st.note_tags(inst);
            for (rule, local, msg) in found.drain(before..).collect::<Vec<_>>() {
                out.push(OwnershipIce { func: f.name.clone(), block: b.id, inst: i, rule, local, msg: msg.into() });
            }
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

/// `KRYOS_VERIFY_OWNERSHIP`: `off` (default), `report`, `deny`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VerifyMode {
    Off,
    Report,
    Deny,
}

pub fn verify_mode() -> VerifyMode {
    match std::env::var("KRYOS_VERIFY_OWNERSHIP").as_deref() {
        Ok("report") => VerifyMode::Report,
        Ok("deny") => VerifyMode::Deny,
        _ => VerifyMode::Off,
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
}
