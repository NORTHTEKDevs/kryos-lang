# Integer Overflow Policy

This document defines Kryos' semantics for integer overflow and the
overflow-aware arithmetic builtins. It changed in 1.4 (v1.4 language
decision 2); 1.3 and earlier wrapped silently.

## Default behavior (1.4)

On every integer type (`i8`, `i16`, `i32`, `i64`, `u8`, `u16`, `u32`, `u64`)
`+`, `-`, `*`, `**`, unary `-` and `abs` **trap** when the result does not
fit the type, and `<<` / `>>` trap when the shift amount is the operand's
width or more (or negative). The trap is a runtime panic with exit code 98
and a stack trace, identical on the JIT (`kryos run`), Cranelift AOT
(`kryos build`) and LLVM AOT (`kryos build --release`):

```kryos
fn id(x: i64) -> i64 { return x }
fn main() {
    let imax = id(9223372036854775807)
    let x = imax + 1
    // kryos panic: integer overflow: `+` on i64 (use wrapping_add,
    //   saturating_add or std::num::checked_add for intended wrap-around)
}
```

The check is made in the type the operation computes in: `a + b` with
`a, b: u8` and `a = 200`, `b = 100` traps (`+` on u8); it does not widen to
`i64`. When the result lands in a narrower slot the value must also fit the
slot.

Arithmetic whose operands are all constants is computed exactly at compile
time instead, and an overflow there is a compile error, `E0115`
(`let k = 9223372036854775807 + 1`). Casts (`as`) never trap: they truncate
or extend by design. Overflow is never undefined behavior.

## Why trap by default?

- **No silent wrong values.** A wrap that nobody asked for is a wrong
  answer that keeps running (a balance that goes negative, a length that
  becomes small). Trapping turns it into a loud, located failure.
- **Same answer on every backend.** The checks are emitted by both code
  generators and pinned by `tests/zero_holes/ovf_*.kry` on all three.
- **Wrap stays available.** Code that wants modular arithmetic (hashes,
  PRNGs, checksums) says so with `wrapping_*`; the compiler's own hashes
  and the stdlib were moved to it.

Cost: measured against 1.3 on the benchmark set, every benchmark is
within run-to-run spread except LLVM `fib`, 1.65x slower: the checked
`fib(n-1) + fib(n-2)` stops LLVM's accumulator-recursion rewrite, the same
cost Rust pays with overflow checks on. Hot pure-integer recursion can use
`wrapping_add` where wrap-around is impossible or intended.

## Explicit overflow-aware operations

Each works at every integer width; both operands are one type.

| Name                        | On overflow                                         |
| --------------------------- | --------------------------------------------------- |
| `wrapping_add/sub/mul(a,b)` | Wrap modulo 2^N (global builtins).                  |
| `saturating_add/sub/mul`    | Clamp to the type's range (global builtins).        |
| `add/sub/mul_overflows`     | `true` if the plain operation would trap (global).  |
| `std::num::checked_add/sub/mul` | `None()` on overflow, `Some(result)` otherwise. |

`checked_*` are no longer global builtins: import them
(`use std::num::{checked_add}`). In 1.3 they were global, took `i64` and
panicked; in 1.4 they return `Option<T>`.

```kryos
use std::num::{checked_add}
use std::option::{Option, Some, None}

fn main() {
    let a: u8 = 200
    println(wrapping_add(a, 100))    // 44
    println(saturating_add(a, 100))  // 255
    match checked_add(a, 100) {
        Some(v) => println(v),
        None() => println("overflow"),   // printed
    }
}
```

## Division and remainder

Integer division and remainder by zero panic (`integer division by zero`).
`INT64_MIN / -1` and `INT64_MIN % -1` panic with `integer division
overflow` on every backend, because the quotient (2^63) is not
representable in `i64`.

## Float overflow

IEEE-754 floats (`f32`, `f64`) follow IEEE rules: overflow produces
`+inf` / `-inf`, divide-by-zero produces `inf` / `nan`. No panic.

## Roadmap

- `checked_div`, `wrapping_div`, `saturating_div` (and `_rem`).
