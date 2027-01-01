//! Names and shapes shared by every stage that handles contracts (v1.6 P2).
//!
//! The parser turns `@requires(e)` / `@ensures(e)` on `fn f` into ghost
//! functions named `__kryos_contract_req_f_<i>` / `__kryos_contract_ens_f_<i>`
//! and keeps `@invariant(e)` on its loop (`Stmt::While::invariants`);
//! `--verify` lowering marks each as a `__kryos_loop_inv(e)` MIR call at the
//! loop header. User code may not spell either name (E0509).

use crate::decl::Decl;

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

/// True for a name user code may not write: anything containing the ghost
/// prefix or the marker, so no real function can pass for a ghost where a
/// report or diagnostic recognizes ghosts by name.
pub fn is_reserved_contract_name(name: &str) -> bool {
    name.contains(CONTRACT_PREFIX) || name.contains(LOOP_INV_FN)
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
