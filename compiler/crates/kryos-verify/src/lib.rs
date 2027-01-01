//! v1.6 P2: `kryos check --verify`. Encodes contracted MIR functions as
//! SMT-LIB2 obligations (`encode`) and answers them with an external Z3
//! (`solver`), caching definite answers (`cache`).

mod cache;
pub mod encode;
mod smt;
pub mod solver;

pub use cache::ProofCache;
pub use encode::{obligations, FnObligations, Obligation, ObligationKind};
pub use solver::{find_z3, run_obligation, ModelValue, SolverConfig, Verdict};
