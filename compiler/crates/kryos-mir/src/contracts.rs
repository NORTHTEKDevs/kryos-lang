//! Contracts in lowering (v1.6 P2). A normal build drops the `@requires` /
//! `@ensures` ghosts and ignores `@invariant`s; `kryos check --verify` turns
//! the verify lowering on around its `lower_module` call so the contracts
//! reach MIR for the SMT encoder, and turns it off again.

use std::cell::Cell;

thread_local! {
    static VERIFY_CONTRACTS: Cell<bool> = const { Cell::new(false) };
}

/// Keep contracts in the MIR lowered on this thread (`true`) or erase them.
pub fn set_verify_contracts(on: bool) {
    VERIFY_CONTRACTS.with(|c| c.set(on));
}

/// True while the verify lowering is on for this thread.
pub fn verify_contracts() -> bool {
    VERIFY_CONTRACTS.with(|c| c.get())
}
