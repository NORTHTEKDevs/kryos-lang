//! v1.6 P2: `kryos check --verify`. Encodes contracted MIR functions as
//! SMT-LIB2 obligations (`encode`) for an external Z3.

pub mod encode;
mod smt;

pub use encode::{obligations, FnObligations, Obligation, ObligationKind};
