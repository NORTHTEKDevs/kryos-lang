# Kryos benchmark results

> **Canonical source:** [`../BENCHMARKS.md`](../BENCHMARKS.md), which records
> the commit, machine and toolchains of the run, and whose tables come from
> `benchmarks/results.json`. The table below is a copy of its numbers; if the
> two ever disagree, `../BENCHMARKS.md` wins.

Medians of 5 runs, seconds (lower is better). Last refresh: **1.3.0,
2026-11-22**, at commit `60071762`, Windows 11 x64 (rustc 1.95.0, clang/clang++
21.1.8 -O2, go 1.25.7, CPython 3.14.2).

| Benchmark | Kryos LLVM | Rust -O | ratio vs Rust |
| --- | --- | --- | --- |
| hashmap 1M+1M | 0.084 | 0.144 | 0.58x (beats Rust) |
| matmul 512^2 | 0.622 | 0.697 | 0.89x |
| mandelbrot 1000^2 x1000 | 0.385 | 0.373 | 1.03x |
| fib(40) | 0.357 | 0.348 | 1.02x |
| fannkuch-redux(10) | 0.194 | 0.200 | 0.97x |
| nbody 2M steps | 0.152 | 0.109 | 1.39x |
| binary_trees d16 | 1.463 | 0.795 | 1.84x |

Kryos is level with Rust (0.89x to 1.03x, inside the spreads of this noisy run)
on four of the 7 benchmarks and beats it outright on hashmap. It trails on
nbody (1.39x) and binary_trees (1.84x).
binary_trees was 1.42x at 1.0.0-rc.2: most of the slowdown is a memory leak,
because its `shared` nodes are never freed (LEDGER item 137).

**fib since 1.4 (overflow traps).** From 1.4, `+ - *` trap on overflow, and
fib(40) on LLVM is 1.6x to 1.7x Rust's default release build (1.4.1 re-measure,
2026-12-14, 5 runs each, same machine: Kryos 0.378-0.401s, `rustc -O` 0.243-0.256s).
The cost is the check itself, not Kryos codegen. `rustc -O -C overflow-checks=on`
runs the same program in 0.381-0.398s, level with Kryos. With the checked add,
LLVM can no longer turn the second recursive call into an accumulator loop.
Kryos keeps the trap. The explicit opt-out is `wrapping_add`, and since 1.4.1 a
64-bit wrapping add, sub or mul compiles to the plain LLVM instruction instead
of a runtime call. fib written with `wrapping_add` / `wrapping_sub` takes
0.249-0.257s, level with `rustc -O`; before 1.4.1 it took 1.69-1.73s.

See [`../BENCHMARKS.md`](../BENCHMARKS.md) for full methodology, per-benchmark
analysis, spreads, the Cranelift column, and startup floors.
