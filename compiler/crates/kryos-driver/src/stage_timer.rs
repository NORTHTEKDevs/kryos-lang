//! Per-stage wall-clock timing (`KRYOS_TIME_STAGES=1`); see
//! `kryos_errors::stage`, where the timer lives so every pass can use it.

pub use kryos_errors::stage::{mark, report, start, total};
