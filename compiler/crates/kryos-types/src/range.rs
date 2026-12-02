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
    /// The value is a 64-bit PATTERN from a constant shift with the top bit set (`1 << 63`): it is
    /// `v` in a `u64` slot and `v - 2^64` (negative) in an `i64` slot, as in Rust.
    pub bits64: bool,
}

impl Iv {
    pub fn lit(v: i128, sp: Span) -> Iv {
        Iv { lo: v, hi: v, lo_sp: sp, hi_sp: sp, direct: true, any: false, urange: None, bits64: false }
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
                bits64: a.bits64 || b.bits64,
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

/// Every constant fits one of these: `i64::MIN..=u64::MAX` (a constant result outside it is an
/// overflow, never wrapped).
pub const WORD_RANGE: (i128, i128) = (i64::MIN as i128, u64::MAX as i128);

/// The result of folding one operation whose operands are both known constants.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fold {
    /// The exact value; the flag is `Iv::bits64` (a shift with the top bit set).
    Val(i128, bool),
    DivZero,
    Overflow,
    /// A shift amount outside `0..=63`.
    BadShift,
    /// A bitwise result no 64-bit reading holds (a huge `u64` mixed with a negative): not folded.
    Unknown,
}

/// `a op b` for two constants, exactly, with the language semantics: division truncates toward
/// zero, the remainder takes the sign of the dividend, `>>` is arithmetic, a shift only errors on
/// its amount (and on set bits shifted out of 64). Checked i128 arithmetic: it cannot overflow or
/// panic, and every result is bounded by `WORD_RANGE`, so a chain of any length stays bounded.
pub fn fold(op: Arith, a: i128, b: i128) -> Fold {
    let r = match op {
        Arith::Add => a.checked_add(b),
        Arith::Sub => a.checked_sub(b),
        Arith::Mul => a.checked_mul(b),
        Arith::Div | Arith::Mod if b == 0 => return Fold::DivZero,
        Arith::Div => a.checked_div(b),
        Arith::Mod => a.checked_rem(b),
        Arith::Shl | Arith::Shr if !(0..64).contains(&b) => return Fold::BadShift,
        Arith::Shl => a.checked_mul(1i128 << b),
        Arith::Shr => Some(a >> b),
        Arith::And => Some(a & b),
        Arith::Or => Some(a | b),
        Arith::Xor => Some(a ^ b),
    };
    match r {
        Some(v) if fits(WORD_RANGE, (v, v)) => Fold::Val(v, op == Arith::Shl && v > i64::MAX as i128),
        _ if matches!(op, Arith::And | Arith::Or | Arith::Xor) => Fold::Unknown,
        _ => Fold::Overflow,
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
        bits64: false,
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
    Some(Iv { lo: lo.0, hi: hi.0, lo_sp: lo.1, hi_sp: hi.1, direct: false, any: false, urange: None, bits64: false })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sp() -> Span {
        Span::DUMMY
    }

    fn iv(lo: i128, hi: i128) -> RVal {
        RVal::Int(Iv { lo, hi, lo_sp: sp(), hi_sp: sp(), direct: true, any: false, urange: None, bits64: false })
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
        let v = |x: i128| Fold::Val(x, false);
        assert_eq!(fold(Arith::Mod, 1000, 300), v(100));
        assert_eq!(fold(Arith::Mod, -1000, 300), v(-100));
        assert_eq!(fold(Arith::Mod, 1000, -300), v(100));
        assert_eq!(fold(Arith::Div, -7, 2), v(-3));
        assert_eq!(fold(Arith::Shr, -8, 1), v(-4));
        assert_eq!(fold(Arith::Shl, 1, 8), v(256));
        assert_eq!(fold(Arith::Shl, 1, 63), Fold::Val(1 << 63, true));
        assert_eq!(fold(Arith::Shl, 3, 62), Fold::Val(3 << 62, true));
        assert_eq!(fold(Arith::Shl, 5, 62), Fold::Overflow);
        assert_eq!(fold(Arith::Shl, 1, 64), Fold::BadShift);
        assert_eq!(fold(Arith::Shr, 1, -1), Fold::BadShift);
        assert_eq!(fold(Arith::Div, 5, 0), Fold::DivZero);
        assert_eq!(fold(Arith::Mod, 5, 0), Fold::DivZero);
        assert_eq!(fold(Arith::Add, i64::MAX as i128, 1), Fold::Val(1 << 63, false));
        assert_eq!(fold(Arith::Add, u64::MAX as i128, 1), Fold::Overflow);
        assert_eq!(fold(Arith::Sub, i64::MIN as i128, 1), Fold::Overflow);
        assert_eq!(fold(Arith::Mul, 1 << 62, 2), Fold::Val(1 << 63, false));
        assert_eq!(fold(Arith::Mul, 1 << 100, 1 << 100), Fold::Overflow);
        assert_eq!(fold(Arith::Mul, u64::MAX as i128, u64::MAX as i128), Fold::Overflow);
        assert_eq!(fold(Arith::And, 1000, 255), v(232));
        assert_eq!(fold(Arith::Xor, u64::MAX as i128, -1), Fold::Unknown);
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
