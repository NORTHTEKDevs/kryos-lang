//! SMT-LIB2 spelling helpers for the 64-bit bit-vector model of `i64`.

/// Sort of a modeled MIR local.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sort {
    Bv,
    Bool,
}

impl Sort {
    pub(crate) fn smt(self) -> &'static str {
        match self {
            Sort::Bv => "(_ BitVec 64)",
            Sort::Bool => "Bool",
        }
    }
}

pub(crate) fn bv_const(v: i64) -> String {
    format!("#x{:016x}", v as u64)
}

pub(crate) fn bool_const(b: bool) -> String {
    if b { "true" } else { "false" }.to_string()
}

fn sext1(t: &str) -> String {
    format!("((_ sign_extend 1) {t})")
}

fn sext64(t: &str) -> String {
    format!("((_ sign_extend 64) {t})")
}

/// `a op b` stays inside i64: the 65-bit result equals the sign-extended
/// 64-bit one.
pub(crate) fn no_overflow_add_sub(op: &str, a: &str, b: &str) -> String {
    format!("(= ({op} {} {}) {})", sext1(a), sext1(b), sext1(&format!("({op} {a} {b})")))
}

pub(crate) fn no_overflow_mul(a: &str, b: &str) -> String {
    format!("(= (bvmul {} {}) {})", sext64(a), sext64(b), sext64(&format!("(bvmul {a} {b})")))
}

/// A plain SMT symbol for a parameter: source names are identifiers, but
/// keep only `[A-Za-z0-9_]` so a lowering-made name cannot break the query.
pub(crate) fn param_symbol(name: &str) -> String {
    let clean: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect();
    format!("p_{clean}")
}

pub(crate) fn and(parts: &[String]) -> String {
    match parts.len() {
        0 => "true".to_string(),
        1 => parts[0].clone(),
        _ => format!("(and {})", parts.join(" ")),
    }
}

pub(crate) fn or(parts: &[String]) -> String {
    match parts.len() {
        0 => "false".to_string(),
        1 => parts[0].clone(),
        _ => format!("(or {})", parts.join(" ")),
    }
}
