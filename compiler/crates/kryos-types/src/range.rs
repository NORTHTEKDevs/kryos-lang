//! The ONE integer range rule of the checker.
//!
//! For every expression the checker records an [`RVal`]: the values the expression can produce that
//! come from integer literals (a literal is its value; `if` / `match` / block join their arms;
//! arithmetic is computed under the D1 typing rule; a generic call passes its arguments through;
//! containers keep their elements). Anything else (a variable, a call, a field, an `as` cast) is
//! `Unk`: "any value of its type", which the slot check does not judge. A store into a slot compares
//! the recorded range to the slot type (`TypeChecker::flow_lit`).
//!
//! Everything here is a pure function of the recorded values, bottom-up and non-recursive in the
//! depth of the source expression (joining two values is O(1) for integers), so an `else if` chain
//! or a nest of blocks of any depth costs the same as a flat one and can never be skipped.

use kryos_errors::Span;

use crate::ty::Type;

/// The literal-derived values of an integer-typed expression: every value in `lo..=hi` may be
/// produced. `lo_sp` / `hi_sp` are the sources of the two extremes (for the diagnostic label).
#[derive(Clone, Debug)]
pub struct Iv {
    pub lo: i128,
    pub hi: i128,
    pub lo_sp: Span,
    pub hi_sp: Span,
    /// Plain literal tokens only (no arithmetic): worded as "integer literal" in the diagnostic.
    pub direct: bool,
    /// The expression may ALSO produce an arbitrary value of its own type (`if c { 300 } else { x }`).
    pub any: bool,
    /// The full range of that arbitrary part when its integer type is known (`x: u8` is 0..=255):
    /// arithmetic on the expression includes it (the literal arm widens the value, D1), the slot
    /// check never judges it (a variable cannot be range-checked).
    pub urange: Option<(i128, i128)>,
    /// A unary minus was applied to a constant in it (`-5`, `-(3 + 4)`): the expression is never
    /// a u64 operation (see `Konst`).
    pub neg: bool,
    /// The result of a constant OPERATION (every operand a known constant): its exact value in each
    /// type the generated code can compute it in, chosen where the value lands. `lo` / `hi` hold
    /// the i64 value (or the u64 one when only that exists) until then.
    pub k: Option<Konst>,
    /// The value is (or was computed from) a top-level constant of a declared 64-bit type, so every
    /// operation on it computes in that type whatever context it lands in: Some(true) is u64,
    /// Some(false) is i64 (`let K: u64 = ..` then `K + 1` is checked u64 arithmetic).
    pub fix: Option<bool>,
    /// A literal above i64::MAX (a u64 by its own value) is in it: the expression is a u64, not an
    /// i64, wherever it lands (an i64 or narrower slot is a type mismatch).
    pub big: bool,
}

/// A constant operation, folded both ways: `i` with checked i64 arithmetic (the default literal
/// type, and the 64-bit slot every narrower integer computes in), `u` with checked u64 arithmetic.
/// The context picks one (`TypeChecker::resolve_konst`): a u64 slot / operand / comparison picks
/// `u` unless a constant in it is negated; anything else picks `i`. A reading is the exact value
/// or the first step that has none in that type.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Konst {
    pub i: Reading,
    pub u: Reading,
    pub neg: bool,
    /// The outermost operation (the expression whose value this is).
    pub root: Span,
    /// See `Iv::fix`: a fixed operation has one reading, held in both `i` and `u`.
    pub fix: Option<bool>,
    /// See `Iv::big`.
    pub big: bool,
}

pub type Reading = Result<i128, KErr>;

/// Why a reading has no value.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KErr {
    /// An operand is not a value of the reading's type (`18446744073709551615` in i64, `-5` in u64): E0111.
    Lit { v: i128, span: Span, direct: bool },
    /// The operation itself fails in the reading's type: E0115.
    Op { op: KOp, a: i128, b: i128, why: FoldErr, span: Span },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KOp {
    Bin(Arith),
    Neg,
    Abs,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FoldErr {
    DivZero,
    /// Overflow or underflow of the reading's type.
    Overflow,
    /// A shift amount outside `0..=63`.
    BadShift,
}

pub const U64_RANGE: (i128, i128) = (0, u64::MAX as i128);

impl Iv {
    pub fn lit(v: i128, sp: Span) -> Iv {
        // A literal above i64::MAX is a u64 by its own value: fixed to u64 like a top-level u64 constant.
        let fix = if v > i64::MAX as i128 { Some(true) } else { None };
        Iv { lo: v, hi: v, lo_sp: sp, hi_sp: sp, direct: true, any: false, urange: None, neg: false, k: None, fix, big: fix.is_some() }
    }

    /// A top-level constant of the declared 64-bit type (`unsigned`: u64, else i64) holding `v`.
    pub fn of_const(v: i128, unsigned: bool, sp: Span) -> Iv {
        Iv { lo: v, hi: v, lo_sp: sp, hi_sp: sp, direct: false, any: false, urange: None, neg: false, k: None, fix: Some(unsigned), big: false }
    }

    /// The value of a constant operation, before its context picks a reading.
    pub fn of_konst(k: Konst) -> Iv {
        let v = k.i.ok().or(k.u.ok()).unwrap_or(0);
        Iv { lo: v, hi: v, lo_sp: k.root, hi_sp: k.root, direct: false, any: false, urange: None, neg: k.neg, k: Some(k), fix: k.fix, big: k.big }
    }

    /// Both readings of a constant (an operation's own, or a literal value's: an operand that is
    /// not a value of a type has no reading in it). None when the value is not one constant.
    pub fn readings(&self) -> Option<(Reading, Reading, bool)> {
        if let Some(k) = self.k {
            return Some((k.i, k.u, k.neg));
        }
        let v = self.konst()?;
        if self.fix.is_some() {
            return Some((Ok(v), Ok(v), self.neg));
        }
        let lit = KErr::Lit { v, span: self.lo_sp, direct: self.direct };
        let i = if fits(I64_RANGE, (v, v)) { Ok(v) } else { Err(lit) };
        let u = if fits(U64_RANGE, (v, v)) { Ok(v) } else { Err(lit) };
        Some((i, u, self.neg))
    }

    /// The exact value when every value this expression can produce is one known constant.
    pub fn konst(&self) -> Option<i128> {
        if self.lo == self.hi && !self.any && self.urange.is_none() { Some(self.lo) } else { None }
    }
}

#[derive(Clone, Debug)]
pub enum RVal {
    /// No literal-derived information: any value of the expression's type.
    Unk,
    /// No literal-derived information, but the expression is an integer of a known type: any
    /// value of that range (a variable arm of an `if` / `match`, a call result).
    UnkInt((i128, i128)),
    Int(Iv),
    /// An array / set literal, or a container built from one: the join of its elements.
    Arr(Box<RVal>),
    Tup(Vec<RVal>),
    Map(Box<RVal>, Box<RVal>),
    Struct(String, Vec<(String, RVal)>),
    /// `Some(x)` / `Ok(x)` / `Err(x)` / `Variant(x)`: the constructor name and its arguments.
    Ctor(String, Vec<RVal>),
    /// A join of values of different shapes: every alternative is judged.
    Alt(Vec<RVal>),
    /// A closure literal: the range of the value its body produces (a generic call passes it
    /// through to the result: `ap(fn() { 300 })`).
    Closure(Box<RVal>),
}

/// Nesting depth past which two container values are kept side by side (`Alt`) instead of merged
/// recursively: bounds the native recursion of `join`; the values stay fully judged.
const MERGE_DEPTH: u32 = 64;

pub fn join(a: RVal, b: RVal) -> RVal {
    join_d(a, b, 0)
}

fn hull_opt(a: Option<(i128, i128)>, b: Option<(i128, i128)>) -> Option<(i128, i128)> {
    match (a, b) {
        (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
        (a, None) => a,
        (None, b) => b,
    }
}

fn join_d(a: RVal, b: RVal, d: u32) -> RVal {
    match (a, b) {
        (RVal::Unk, RVal::Unk) => RVal::Unk,
        (RVal::UnkInt(a), RVal::UnkInt(b)) => RVal::UnkInt((a.0.min(b.0), a.1.max(b.1))),
        (RVal::Unk, RVal::UnkInt(r)) | (RVal::UnkInt(r), RVal::Unk) => RVal::UnkInt(r),
        (RVal::Unk, RVal::Int(mut i)) | (RVal::Int(mut i), RVal::Unk) => {
            i.any = true;
            RVal::Int(i)
        }
        (RVal::UnkInt(r), RVal::Int(mut i)) | (RVal::Int(mut i), RVal::UnkInt(r)) => {
            i.any = true;
            i.urange = hull_opt(i.urange, Some(r));
            RVal::Int(i)
        }
        (RVal::Unk | RVal::UnkInt(_), x) | (x, RVal::Unk | RVal::UnkInt(_)) => x,
        // A constant operation keeps its own value side by side with the other arm, so the slot
        // judges (and picks the type of) each operation on its own.
        (RVal::Int(a), RVal::Int(b)) if a.k.is_some() || b.k.is_some() => RVal::Alt(vec![RVal::Int(a), RVal::Int(b)]),
        (RVal::Int(a), RVal::Int(b)) => {
            let (lo, lo_sp) = if b.lo < a.lo { (b.lo, b.lo_sp) } else { (a.lo, a.lo_sp) };
            let (hi, hi_sp) = if b.hi > a.hi { (b.hi, b.hi_sp) } else { (a.hi, a.hi_sp) };
            RVal::Int(Iv {
                lo,
                hi,
                lo_sp,
                hi_sp,
                direct: a.direct && b.direct,
                any: a.any || b.any,
                urange: hull_opt(a.urange, b.urange),
                neg: a.neg || b.neg,
                k: None,
                fix: None,
                big: a.big || b.big,
            })
        }
        (RVal::Alt(mut v), RVal::Alt(w)) => {
            v.extend(w);
            RVal::Alt(v)
        }
        (RVal::Alt(mut v), x) | (x, RVal::Alt(mut v)) => {
            v.push(x);
            RVal::Alt(v)
        }
        (RVal::Arr(a), RVal::Arr(b)) if d < MERGE_DEPTH => RVal::Arr(Box::new(join_d(*a, *b, d + 1))),
        (RVal::Tup(a), RVal::Tup(b)) if a.len() == b.len() && d < MERGE_DEPTH => {
            RVal::Tup(a.into_iter().zip(b).map(|(x, y)| join_d(x, y, d + 1)).collect())
        }
        (RVal::Closure(a), RVal::Closure(b)) if d < MERGE_DEPTH => RVal::Closure(Box::new(join_d(*a, *b, d + 1))),
        (RVal::Map(ak, av), RVal::Map(bk, bv)) if d < MERGE_DEPTH => {
            RVal::Map(Box::new(join_d(*ak, *bk, d + 1)), Box::new(join_d(*av, *bv, d + 1)))
        }
        (RVal::Struct(an, af), RVal::Struct(bn, bf))
            if an == bn && af.len() == bf.len() && af.iter().zip(&bf).all(|(x, y)| x.0 == y.0) && d < MERGE_DEPTH =>
        {
            RVal::Struct(an, af.into_iter().zip(bf).map(|((n, x), (_, y))| (n, join_d(x, y, d + 1))).collect())
        }
        (RVal::Ctor(an, aa), RVal::Ctor(bn, ba)) if an == bn && aa.len() == ba.len() && d < MERGE_DEPTH => {
            RVal::Ctor(an, aa.into_iter().zip(ba).map(|(x, y)| join_d(x, y, d + 1)).collect())
        }
        (a, b) => RVal::Alt(vec![a, b]),
    }
}

/// Does the value carry a literal above i64::MAX (a u64 by its own value) anywhere in it?
pub fn has_big(rv: &RVal) -> bool {
    match rv {
        RVal::Int(iv) => iv.big,
        RVal::Arr(x) => has_big(x),
        RVal::Tup(v) | RVal::Ctor(_, v) | RVal::Alt(v) => v.iter().any(has_big),
        RVal::Map(k, v) => has_big(k) || has_big(v),
        RVal::Struct(_, f) => f.iter().any(|(_, x)| has_big(x)),
        _ => false,
    }
}

/// Is a negative constant joined, at ONE position (array element, `if` / `match` arm), with a
/// literal above i64::MAX? No integer type holds both, so the join is an error.
pub fn mixes_neg_big(rv: &RVal) -> bool {
    match rv {
        RVal::Int(iv) => iv.lo < 0 && iv.big,
        RVal::Alt(v) => {
            let neg = v.iter().any(|x| matches!(x, RVal::Int(iv) if iv.lo < 0));
            let big = v.iter().any(|x| matches!(x, RVal::Int(iv) if iv.big));
            (neg && big) || v.iter().any(mixes_neg_big)
        }
        RVal::Arr(x) => mixes_neg_big(x),
        RVal::Tup(v) | RVal::Ctor(_, v) => v.iter().any(mixes_neg_big),
        RVal::Map(k, v) => mixes_neg_big(k) || mixes_neg_big(v),
        RVal::Struct(_, f) => f.iter().any(|(_, x)| mixes_neg_big(x)),
        _ => false,
    }
}

/// `min..=max` of a standard fixed-width integer type (the slots the range rule judges).
pub fn int_range(t: &Type) -> Option<(i128, i128)> {
    Some(match t {
        Type::I8 => (i8::MIN as i128, i8::MAX as i128),
        Type::I16 => (i16::MIN as i128, i16::MAX as i128),
        Type::I32 => (i32::MIN as i128, i32::MAX as i128),
        Type::I64 => (i64::MIN as i128, i64::MAX as i128),
        Type::U8 => (0, u8::MAX as i128),
        Type::U16 => (0, u16::MAX as i128),
        Type::U32 => (0, u32::MAX as i128),
        Type::U64 => (0, u64::MAX as i128),
        _ => return None,
    })
}

/// A type narrower than 64 bits: a literal that does not fit it WIDENS arithmetic (D1).
pub fn is_narrow(t: &Type) -> bool {
    matches!(t, Type::I8 | Type::I16 | Type::I32 | Type::U8 | Type::U16 | Type::U32)
}

pub fn fits(r: (i128, i128), v: (i128, i128)) -> bool {
    v.0 >= r.0 && v.1 <= r.1
}

pub const I64_RANGE: (i128, i128) = (i64::MIN as i128, i64::MAX as i128);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Arith {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    And,
    Or,
    Xor,
    Shl,
    Shr,
}

/// The interval of `a op b` (mathematical values). `None` when it cannot be bounded (division by
/// exactly zero, a bitwise op on non-constants, a result no `i64` holds: that is ordinary overflow
/// of the 64-bit operation, not a literal range).
pub fn interval(op: Arith, a: (i128, i128), b: (i128, i128)) -> Option<(i128, i128)> {
    let r = match op {
        Arith::Add => (a.0.checked_add(b.0)?, a.1.checked_add(b.1)?),
        Arith::Sub => (a.0.checked_sub(b.1)?, a.1.checked_sub(b.0)?),
        Arith::Mul => {
            let c = [a.0.checked_mul(b.0)?, a.0.checked_mul(b.1)?, a.1.checked_mul(b.0)?, a.1.checked_mul(b.1)?];
            (*c.iter().min()?, *c.iter().max()?)
        }
        Arith::Div => {
            if b == (0, 0) {
                return None;
            }
            if b.0 <= 0 && b.1 >= 0 {
                let m = a.0.abs().max(a.1.abs());
                (-m, m)
            } else {
                let c = [a.0 / b.0, a.0 / b.1, a.1 / b.0, a.1 / b.1];
                (*c.iter().min()?, *c.iter().max()?)
            }
        }
        Arith::Mod => {
            if b == (0, 0) {
                return None;
            }
            let dm = b.0.abs().max(b.1.abs()) - 1;
            // |a| < |b| for every pair: the remainder is the dividend itself.
            let bmin = if b.0 <= 0 && b.1 >= 0 { 1 } else { b.0.abs().min(b.1.abs()) };
            if a.0 > -bmin && a.1 < bmin {
                return Some(a);
            }
            // A constant divisor and a non-negative dividend range inside one period: exact.
            if b.0 == b.1 && a.0 >= 0 && a.0 / b.0.abs() == a.1 / b.0.abs() {
                return Some((a.0 % b.0.abs(), a.1 % b.0.abs()));
            }
            let lo = if a.0 < 0 { a.0.max(-dm) } else { 0 };
            let hi = if a.1 > 0 { a.1.min(dm) } else { 0 };
            (lo, hi)
        }
        Arith::Shl | Arith::Shr => return None,
        Arith::And | Arith::Or | Arith::Xor => {
            if a.0 != a.1 || b.0 != b.1 {
                return None;
            }
            let v = match op {
                Arith::And => a.0 & b.0,
                Arith::Or => a.0 | b.0,
                _ => a.0 ^ b.0,
            };
            (v, v)
        }
    };
    if fits(I64_RANGE, r) { Some(r) } else { None }
}

/// `a op b` for two constants of one 64-bit type, exactly as the generated code computes it, with
/// checked arithmetic: `unsigned` is u64 (operands in `0..=u64::MAX`), else i64. Division truncates
/// toward zero, the remainder takes the sign of the dividend, `>>` is arithmetic in i64 and logical
/// in u64. `i64::MIN / -1` and `i64::MIN % -1` overflow (as Rust's `checked_div` / `checked_rem`).
/// A shift checks its amount (`0..=63`) and that no set bit leaves the 64-bit word: `1 << 63` is
/// i64::MIN (u64 `2^63`), `3 << 62` is a 64-bit pattern, `5 << 62` drops a set bit (overflow).
pub fn fold_in(op: Arith, a: i128, b: i128, unsigned: bool) -> Result<i128, FoldErr> {
    let dom = if unsigned { U64_RANGE } else { I64_RANGE };
    let r = match op {
        Arith::Add => a.checked_add(b),
        Arith::Sub => a.checked_sub(b),
        Arith::Mul => a.checked_mul(b),
        Arith::Div | Arith::Mod if b == 0 => return Err(FoldErr::DivZero),
        Arith::Div => Some(a / b),
        // i64::MIN % -1 is 0 mathematically, but the operation overflows (checked_rem is None).
        Arith::Mod if !unsigned && a == i64::MIN as i128 && b == -1 => return Err(FoldErr::Overflow),
        Arith::Mod => Some(a % b),
        Arith::Shl | Arith::Shr if !(0..64).contains(&b) => return Err(FoldErr::BadShift),
        Arith::Shl => {
            let m = a.checked_mul(1i128 << b).ok_or(FoldErr::Overflow)?;
            let word = if unsigned { U64_RANGE } else { (i64::MIN as i128, u64::MAX as i128) };
            if !fits(word, (m, m)) {
                return Err(FoldErr::Overflow);
            }
            // The 64-bit pattern read in the reading's type (`1 << 63` is i64::MIN).
            Some(if !unsigned && m > i64::MAX as i128 { m - (1i128 << 64) } else { m })
        }
        Arith::Shr => Some(a >> b),
        Arith::And => Some(a & b),
        Arith::Or => Some(a | b),
        Arith::Xor => Some(a ^ b),
    };
    match r {
        Some(v) if fits(dom, (v, v)) => Ok(v),
        _ => Err(FoldErr::Overflow),
    }
}

/// `a op b` for two constant operands, in both readings.
pub fn fold_konst(op: Arith, a: &Iv, b: &Iv, span: Span) -> Option<Konst> {
    let (ai, au, an) = a.readings()?;
    let (bi, bu, bn) = b.readings()?;
    let one = |x: Reading, y: Reading, unsigned: bool| -> Reading {
        let (x, y) = (x?, y?);
        fold_in(op, x, y, unsigned).map_err(|why| KErr::Op { op: KOp::Bin(op), a: x, b: y, why, span })
    };
    let fix = a.fix.or(b.fix);
    match fix {
        Some(unsigned) => {
            let r = if unsigned { one(au, bu, true) } else { one(ai, bi, false) };
            Some(Konst { i: r, u: r, neg: an || bn, root: span, fix, big: a.big || b.big })
        }
        None => Some(Konst { i: one(ai, bi, false), u: one(au, bu, true), neg: an || bn, root: span, fix, big: a.big || b.big }),
    }
}

/// `-a` / `abs(a)` of a constant operand, in both readings (a negation is never a u64 operation;
/// its u reading is unused). `abs(i64::MIN)` and `-i64::MIN` overflow.
pub fn fold_unary(op: KOp, a: &Iv, span: Span) -> Option<Konst> {
    let (ai, au, an) = a.readings()?;
    let i = ai.and_then(|x| {
        let r = if op == KOp::Neg { -x } else { x.abs() };
        if fits(I64_RANGE, (r, r)) { Ok(r) } else { Err(KErr::Op { op, a: x, b: 0, why: FoldErr::Overflow, span }) }
    });
    let (u, neg) = if op == KOp::Neg { (i, true) } else { (au, an) };
    match a.fix {
        // A u64 constant has no negation; abs of one is itself; an i64 constant folds as i64.
        Some(true) => {
            let r = match au {
                Ok(x) if op == KOp::Neg && x != 0 => Err(KErr::Op { op, a: x, b: 0, why: FoldErr::Overflow, span }),
                other => other,
            };
            Some(Konst { i: r, u: r, neg: an, root: span, fix: a.fix, big: a.big })
        }
        Some(false) => Some(Konst { i, u: i, neg, root: span, fix: a.fix, big: a.big }),
        None => Some(Konst { i, u, neg, root: span, fix: None, big: a.big }),
    }
}

/// `min` / `max` of two constant operands, in both readings.
pub fn fold_minmax(is_min: bool, a: &Iv, b: &Iv, span: Span) -> Option<Konst> {
    let (ai, au, an) = a.readings()?;
    let (bi, bu, bn) = b.readings()?;
    let pick = |x: Reading, y: Reading| -> Reading {
        let (x, y) = (x?, y?);
        Ok(if is_min { x.min(y) } else { x.max(y) })
    };
    let fix = a.fix.or(b.fix);
    match fix {
        Some(true) => {
            let r = pick(au, bu);
            Some(Konst { i: r, u: r, neg: an || bn, root: span, fix, big: a.big || b.big })
        }
        Some(false) => {
            let r = pick(ai, bi);
            Some(Konst { i: r, u: r, neg: an || bn, root: span, fix, big: a.big || b.big })
        }
        None => Some(Konst { i: pick(ai, bi), u: pick(au, bu), neg: an || bn, root: span, fix, big: a.big || b.big }),
    }
}

/// `abs` of an integer range (exact for a constant).
pub fn abs_iv(iv: &Iv) -> Iv {
    let (lo, hi) = (iv.lo, iv.hi);
    let (nlo, nhi, nlo_sp, nhi_sp) = if lo >= 0 {
        (lo, hi, iv.lo_sp, iv.hi_sp)
    } else if hi <= 0 {
        (-hi, -lo, iv.hi_sp, iv.lo_sp)
    } else if -lo > hi {
        (0, -lo, iv.lo_sp, iv.lo_sp)
    } else {
        (0, hi, iv.hi_sp, iv.hi_sp)
    };
    Iv {
        lo: nlo,
        hi: nhi,
        lo_sp: nlo_sp,
        hi_sp: nhi_sp,
        direct: false,
        any: iv.any,
        urange: iv.urange.map(|(l, h)| (0, h.max(-l))),
        neg: iv.neg,
        k: None,
        fix: iv.fix,
        big: iv.big,
    }
}

/// `min` / `max` of two purely literal-derived ranges (no arbitrary part): the exact range of the
/// result, which is the exact value when both are constants.
pub fn minmax_iv(is_min: bool, a: &Iv, b: &Iv) -> Option<Iv> {
    if a.any || b.any {
        return None;
    }
    let pick = |x: (i128, Span), y: (i128, Span)| if (x.0 <= y.0) == is_min { x } else { y };
    let lo = pick((a.lo, a.lo_sp), (b.lo, b.lo_sp));
    let hi = pick((a.hi, a.hi_sp), (b.hi, b.hi_sp));
    Some(Iv { lo: lo.0, hi: hi.0, lo_sp: lo.1, hi_sp: hi.1, direct: false, any: false, urange: None, neg: a.neg || b.neg, k: None, fix: a.fix.or(b.fix), big: a.big || b.big })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sp() -> Span {
        Span::DUMMY
    }

    fn iv(lo: i128, hi: i128) -> RVal {
        RVal::Int(Iv { lo, hi, lo_sp: sp(), hi_sp: sp(), direct: true, any: false, urange: None, neg: false, k: None, fix: None, big: false })
    }

    #[test]
    fn join_hulls_integers() {
        let RVal::Int(i) = join(iv(1, 1), iv(300, 300)) else { panic!() };
        assert_eq!((i.lo, i.hi), (1, 300));
    }

    #[test]
    fn join_unknown_marks_any() {
        let RVal::Int(i) = join(RVal::Unk, iv(5, 5)) else { panic!() };
        assert!(i.any);
    }

    #[test]
    fn join_a_thousand_arms_stays_flat() {
        let mut v = iv(0, 0);
        for i in 0..5000 {
            v = join(v, iv(i, i));
        }
        let RVal::Int(i) = v else { panic!() };
        assert_eq!(i.hi, 4999);
    }

    #[test]
    fn deep_container_join_does_not_recurse_without_bound() {
        let mut a = iv(1, 1);
        let mut b = iv(300, 300);
        for _ in 0..3000 {
            a = RVal::Arr(Box::new(a));
            b = RVal::Arr(Box::new(b));
        }
        assert!(matches!(join(a, b), RVal::Arr(_)));
    }

    #[test]
    fn intervals() {
        assert_eq!(interval(Arith::Add, (0, 255), (300, 300)), Some((300, 555)));
        assert_eq!(interval(Arith::Sub, (3, 3), (5, 5)), Some((-2, -2)));
        assert_eq!(interval(Arith::Mul, (-2, 3), (4, 5)), Some((-10, 15)));
        assert_eq!(interval(Arith::Div, (0, 255), (300, 300)), Some((0, 0)));
        assert_eq!(interval(Arith::Mod, (0, 255), (300, 300)), Some((0, 255)));
        assert_eq!(interval(Arith::Mul, (1 << 40, 1 << 40), (1 << 40, 1 << 40)), None);
        assert_eq!(interval(Arith::Div, (1, 1), (0, 0)), None);
        // a varying dividend: the remainder is bounded by the dividend's own range when smaller
        assert_eq!(interval(Arith::Mod, (0, 255), (300, 300)), Some((0, 255)));
        assert_eq!(interval(Arith::Mod, (10, 20), (300, 300)), Some((10, 20)));
        assert_eq!(interval(Arith::Mod, (-5, 20), (300, 300)), Some((-5, 20)));
        assert_eq!(interval(Arith::Mod, (0, 1000), (300, 300)), Some((0, 299)));
        assert_eq!(interval(Arith::Mod, (-1000, 1000), (-300, 300)), Some((-299, 299)));
        assert_eq!(interval(Arith::Mod, (300, 555), (300, 300)), Some((0, 255)));
        assert_eq!(interval(Arith::Mod, (300, 655), (300, 300)), Some((0, 299)));
    }

    #[test]
    fn folds_exactly() {
        let i = |op, a, b| fold_in(op, a, b, false);
        let u = |op, a, b| fold_in(op, a, b, true);
        let (min, max, umax) = (i64::MIN as i128, i64::MAX as i128, u64::MAX as i128);
        assert_eq!(i(Arith::Mod, 1000, 300), Ok(100));
        assert_eq!(i(Arith::Mod, -1000, 300), Ok(-100));
        assert_eq!(i(Arith::Mod, 1000, -300), Ok(100));
        assert_eq!(i(Arith::Mod, -7, 3), Ok(-1));
        assert_eq!(i(Arith::Div, -7, 2), Ok(-3));
        assert_eq!(i(Arith::Shr, -8, 1), Ok(-4));
        assert_eq!(i(Arith::Shl, 1, 8), Ok(256));
        // i64: `1 << 63` is i64::MIN and `>>` is arithmetic; u64: 2^63 and logical.
        assert_eq!(i(Arith::Shl, 1, 63), Ok(min));
        assert_eq!(u(Arith::Shl, 1, 63), Ok(1 << 63));
        assert_eq!(i(Arith::Shr, min, 60), Ok(-8));
        assert_eq!(u(Arith::Shr, 1 << 63, 60), Ok(8));
        assert_eq!(i(Arith::Shl, 3, 62), Ok(-(1 << 62)));
        assert_eq!(i(Arith::Shl, -1, 63), Ok(min));
        assert_eq!(i(Arith::Shl, -2, 63), Err(FoldErr::Overflow));
        assert_eq!(i(Arith::Shl, 5, 62), Err(FoldErr::Overflow));
        assert_eq!(u(Arith::Shl, 3, 63), Err(FoldErr::Overflow));
        assert_eq!(i(Arith::Shl, 1, 64), Err(FoldErr::BadShift));
        assert_eq!(i(Arith::Shr, 1, -1), Err(FoldErr::BadShift));
        assert_eq!(u(Arith::Shr, 8, 64), Err(FoldErr::BadShift));
        assert_eq!(i(Arith::Div, 5, 0), Err(FoldErr::DivZero));
        assert_eq!(u(Arith::Mod, 5, 0), Err(FoldErr::DivZero));
        // checked i64: every step that leaves i64 is an overflow, never a wrap.
        assert_eq!(i(Arith::Add, max, 1), Err(FoldErr::Overflow));
        assert_eq!(i(Arith::Sub, min, 1), Err(FoldErr::Overflow));
        assert_eq!(i(Arith::Mul, 1 << 62, 2), Err(FoldErr::Overflow));
        assert_eq!(i(Arith::Div, min, -1), Err(FoldErr::Overflow));
        assert_eq!(i(Arith::Mod, min, -1), Err(FoldErr::Overflow));
        assert_eq!(i(Arith::Div, min, 2), Ok(-(1 << 62)));
        // checked u64
        assert_eq!(u(Arith::Add, max, 1), Ok(1 << 63));
        assert_eq!(u(Arith::Add, umax, 1), Err(FoldErr::Overflow));
        assert_eq!(u(Arith::Sub, 0, 1), Err(FoldErr::Overflow));
        assert_eq!(u(Arith::Div, umax, 2), Ok(max));
        assert_eq!(u(Arith::Mod, umax, 10), Ok(5));
        assert_eq!(u(Arith::Shr, umax, 60), Ok(15));
        assert_eq!(u(Arith::Mul, umax, umax), Err(FoldErr::Overflow));
        assert_eq!(i(Arith::And, 1000, 255), Ok(232));
        assert_eq!(u(Arith::Xor, umax, 1), Ok(umax - 1));
    }

    #[test]
    fn konst_readings() {
        let k = |v: i128| Iv::lit(v, sp());
        let big = k(u64::MAX as i128);
        let f = fold_konst(Arith::Div, &big, &k(2), sp()).unwrap();
        // a literal above i64::MAX is a u64 by its own value: one reading, never an i64 operation
        assert_eq!(f.i, f.u);
        assert!(f.big);
        assert_eq!(f.u, Ok(i64::MAX as i128));
        assert!(!f.neg);
        let mut m = k(-(1 << 63));
        m.neg = true;
        let f = fold_konst(Arith::Div, &m, &k(2), sp()).unwrap();
        assert_eq!(f.i, Ok(-(1 << 62)));
        assert!(f.neg);
        let a = fold_unary(KOp::Abs, &m, sp()).unwrap();
        assert!(matches!(a.i, Err(KErr::Op { why: FoldErr::Overflow, .. })));
        let n = fold_unary(KOp::Neg, &Iv::of_konst(fold_konst(Arith::Add, &k(3), &k(4), sp()).unwrap()), sp()).unwrap();
        assert_eq!(n.i, Ok(-7));
        assert!(n.neg);
        let mx = fold_minmax(false, &big, &k(7), sp()).unwrap();
        assert_eq!(mx.u, Ok(u64::MAX as i128));
    }

    #[test]
    fn fixed_constants_fold_in_their_declared_type() {
        let umax = Iv::of_const(u64::MAX as i128, true, sp());
        let one = Iv::lit(1, sp());
        let f = fold_konst(Arith::Add, &umax, &one, sp()).unwrap();
        assert!(matches!(f.u, Err(KErr::Op { why: FoldErr::Overflow, .. })));
        assert_eq!(f.i, f.u);
        let f = fold_konst(Arith::Sub, &umax, &one, sp()).unwrap();
        assert_eq!(f.i, Ok(u64::MAX as i128 - 1));
        let zero = Iv::of_const(0, true, sp());
        let f = fold_konst(Arith::Sub, &zero, &one, sp()).unwrap();
        assert!(f.u.is_err() && f.i.is_err());
        let imax = Iv::of_const(i64::MAX as i128, false, sp());
        let f = fold_konst(Arith::Add, &imax, &one, sp()).unwrap();
        assert!(f.i.is_err() && f.u.is_err());
        let n = fold_unary(KOp::Neg, &Iv::of_const(5, true, sp()), sp()).unwrap();
        assert!(n.u.is_err());
        assert_eq!(fold_unary(KOp::Neg, &Iv::of_const(0, true, sp()), sp()).unwrap().u, Ok(0));
    }

    #[test]
    fn abs_and_minmax_are_exact_for_constants() {
        let k = |v: i128| Iv::lit(v, sp());
        let a = abs_iv(&k(-100));
        assert_eq!((a.lo, a.hi), (100, 100));
        let m = minmax_iv(true, &k(200), &k(300)).unwrap();
        assert_eq!((m.lo, m.hi), (200, 200));
        let m = minmax_iv(false, &k(250), &k(100)).unwrap();
        assert_eq!((m.lo, m.hi), (250, 250));
        let mut any = k(1);
        any.any = true;
        assert!(minmax_iv(true, &any, &k(2)).is_none());
    }
}
