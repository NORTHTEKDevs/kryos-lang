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
}

impl Iv {
    pub fn lit(v: i128, sp: Span) -> Iv {
        Iv { lo: v, hi: v, lo_sp: sp, hi_sp: sp, direct: true, any: false, urange: None }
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
            let lo = if a.0 < 0 { a.0.max(-dm) } else { 0 };
            let hi = if a.1 > 0 { a.1.min(dm) } else { 0 };
            (lo, hi)
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sp() -> Span {
        Span::DUMMY
    }

    fn iv(lo: i128, hi: i128) -> RVal {
        RVal::Int(Iv { lo, hi, lo_sp: sp(), hi_sp: sp(), direct: true, any: false, urange: None })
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
    }
}
