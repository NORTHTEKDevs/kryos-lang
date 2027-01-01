//! Kryos Mid-Level Intermediate Representation (MIR).
//!
//! The MIR sits between the AST and codegen backends (Cranelift / LLVM).
//! It represents programs as a control-flow graph of basic blocks, where
//! each block contains a sequence of instructions and ends with a single
//! terminator (branch, return, switch, etc.).
//!
//! **Key types:**
//! - [`ir::MirModule`] - a lowered module containing functions
//! - [`ir::MirFunction`] - a function's CFG, locals, and parameters
//! - [`ir::BasicBlock`] - straight-line instructions + terminator
//! - [`ir::Instruction`] - assignments, ARC ops, drops
//! - [`ir::Terminator`] - branches, returns, switches
//!
//! **Passes:**
//! - [`lower::lower_module`] - AST -> MIR lowering

pub mod async_lower;
pub mod consteval;
pub mod contracts;
pub mod copy_own;
pub mod debug_lines;
pub mod display;
pub mod dyn_own;
pub mod ir;
pub mod liveness;
pub mod lower;
pub mod optimize;
pub mod own_effects;
pub mod ownership;
pub mod verify_own;
pub mod shared_own;

// Re-export key types for convenience.
pub use contracts::{set_verify_contracts, verify_contracts};
pub use debug_lines::{set_debug_line_resolver, DebugLineResolver};
pub use ir::*;
pub use lower::{
    install_lower_cache, lower_function, lower_module, take_lower_cache, LowerCache, lower_module_with_lambda_params, lower_module_with_receivers,
    lower_resolved_type, lower_type_expr,
};
