//! Kryos type system - Hindley-Milner inference, type checking, and generics.
//!
//! This crate provides:
//! - `ty::Type` - internal type representation (distinct from AST `TypeExpr`)
//! - `env::TypeEnv` - scope-based symbol table for type lookups
//! - `infer::InferenceEngine` - unification-based type inference
//! - `check::TypeChecker` - AST type-checking pass

// The checker's side tables (per-span maps of nested tuples) are
// inherently wide; naming each one would add aliases used once.
#![allow(clippy::type_complexity)]

pub mod actor_qualify;
pub mod builtin_methods;
pub mod check;
pub mod env;
pub mod exhaustive;
pub mod infer;
pub mod range;
pub mod suggest;
pub mod ty;

pub use builtin_methods::{
    builtin_accepts_receiver, elaborate_builtin_methods, is_builtin_method_name,
    BuiltinMethodSugar, BUILTIN_METHOD_SUGAR,
};
pub use check::{
    builtin_function_names, is_stdlib_file, is_stdlib_fn, mark_shadowed_builtin, mark_stdlib_file, mark_stdlib_fn, reserved_name_diagnostics,
    reset_shadowed_builtins, reset_stdlib_fns, type_check, type_check_elaborated,
    request_cap_type_report, take_cap_type_report, type_check_elaborated_receivers, type_check_with_lambda_params, TypeChecker,
};
pub use actor_qualify::{
    check_capabilities_qualified, check_dependency_ceilings_qualified, MethodReceivers,
};
pub use env::TypeEnv;
pub use infer::InferenceEngine;
pub use ty::Type;
