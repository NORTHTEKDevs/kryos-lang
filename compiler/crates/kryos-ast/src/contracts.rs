//! Names and shapes shared by every stage that handles contracts (v1.6 P2).
//!
//! The parser turns `@requires(e)` / `@ensures(e)` on `fn f` into ghost
//! functions named `__kryos_contract_req_f_<i>` / `__kryos_contract_ens_f_<i>`
//! and folds `@invariant(e)` into its `while` condition as
//! `__kryos_loop_inv(e) && c`. User code may not spell either name (E0509).

use crate::decl::Decl;
use crate::expr::{BinOp, Expr};

pub const CONTRACT_PREFIX: &str = "__kryos_contract_";
pub const LOOP_INV_FN: &str = "__kryos_loop_inv";
pub const REQUIRES_PREFIX: &str = "__kryos_contract_req_";
pub const ENSURES_PREFIX: &str = "__kryos_contract_ens_";

impl Decl {
    /// A parser-made `@requires` / `@ensures` ghost: tooling that lists the
    /// user's functions (doc, LSP, reports) leaves it out.
    pub fn is_contract_ghost(&self) -> bool {
        matches!(self, Decl::Function { name, .. } if name.starts_with(CONTRACT_PREFIX))
    }
}

/// True for a name user code may not write.
pub fn is_reserved_contract_name(name: &str) -> bool {
    name.starts_with(CONTRACT_PREFIX) || name == LOOP_INV_FN
}

fn as_inv_call(e: &Expr) -> Option<&Expr> {
    match e {
        Expr::FnCall { callee, args, .. } if args.len() == 1 => match callee.as_ref() {
            Expr::Identifier { name, .. } if name == LOOP_INV_FN => Some(&args[0]),
            _ => None,
        },
        _ => None,
    }
}

fn collect_invs<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) -> bool {
    if let Some(inv) = as_inv_call(e) {
        out.push(inv);
        return true;
    }
    match e {
        Expr::BinaryOp { op: BinOp::And, left, right, .. } => {
            collect_invs(left, out) && collect_invs(right, out)
        }
        _ => false,
    }
}

/// Split a folded loop condition `inv(e1) && .. && inv(en) && c` (nested
/// left) into the invariant expressions and the written condition `c`.
/// `None` when the condition carries no invariant marker.
pub fn split_loop_invariants(cond: &Expr) -> Option<(Vec<&Expr>, &Expr)> {
    let Expr::BinaryOp { op: BinOp::And, left, right, .. } = cond else {
        return None;
    };
    let mut invs = Vec::new();
    if collect_invs(left, &mut invs) {
        Some((invs, right.as_ref()))
    } else {
        None
    }
}

/// Source function of a ghost name, with the contract kind: `("f", true)`
/// for `__kryos_contract_req_f_0`, `("f", false)` for an ensures ghost.
pub fn ghost_target(name: &str) -> Option<(&str, bool, usize)> {
    let (rest, is_req) = if let Some(r) = name.strip_prefix(REQUIRES_PREFIX) {
        (r, true)
    } else {
        (name.strip_prefix(ENSURES_PREFIX)?, false)
    };
    let (f, idx) = rest.rsplit_once('_')?;
    Some((f, is_req, idx.parse().ok()?))
}
