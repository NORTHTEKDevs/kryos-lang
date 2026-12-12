# Kryos Benchmarks

Measured medians from [`benchmarks/measure.py`](./benchmarks/measure.py); every
port's output is cross-checked by
[`benchmarks/check_outputs.py`](./benchmarks/check_outputs.py). Reproduce with
`python benchmarks/measure.py`, then `python benchmarks/check_outputs.py`. The
results table is [`benchmarks/results_table.md`](./benchmarks/results_table.md),
copied verbatim; it and the startup floors come from `benchmarks/results.json`,
written by the same run, and are not hand-edited.

Measured at commit: `7adfcf3bc9555b766fa47fb44c121c250510bec0` (Kryos 1.4.0 public preview)

- date: 2026-12-12, run ended 23:10 UTC
- machine: AMD RYZEN AI MAX+ 395 w/ Radeon 8060S (16 cores, 32 threads), 31.6 GB RAM, Windows 11 Home 10.0.26300
- toolchains: kryos 1.4.0 (the release build of this commit's compiler), rustc 1.100.1, clang and clang++ 21.1.8, go 1.25.7, CPython 3.14.2; no `mojo` on PATH
- load: the benchmark was the only measuring job on the host (no other build or test ran during it); CPU use was not sampled. 43 of the 48 cells vary by 10% or less between fastest and slowest run (9 of 48 on 2026-11-22), so this run is much quieter than the last one, and every toolchain's times are lower than there.
- outputs: `check_outputs.py` PASS, every port of every benchmark printed the same output

## Headline

On Kryos 1.4.0 the LLVM backend (`kryos build --release`) is level with Rust
on two of the seven benchmarks, faster than Rust on two, and behind on three.

- **Behind Rust:** fib **1.72x**, nbody **1.32x**, binary_trees **1.31x**.
- **fib's ratio moved, Kryos's time did not.** Kryos fib is 0.347 s here and
  0.357 s on 2026-11-22; Rust (0.348 s -> 0.202 s) and C (0.356 s -> 0.201 s)
  got 42% faster on the quieter host, Kryos did not. The cause is not
  established; the overflow checks 1.4.0 adds on `+` and `-` are the first
  suspect and are to be measured for 1.4.1.
- **binary_trees recovered** from 1.84x to 1.31x (1.463 s -> 0.624 s): the
  `shared` nodes are freed again (LEDGER item 137, fixed in 1.4.0). Go (0.327
  s) is still faster than every other port.
- **Level with Rust:** mandelbrot 1.08x, fannkuch 0.96x.
- **Faster than Rust:** matmul 0.88x (Go 0.526 s, Kryos 0.557 s) and hashmap
  0.54x (5.0x faster than clang++ with `std::unordered_map`).
- **Against Python:** 2.1x faster on binary_trees, 6.1x on hashmap, and 23x to
  231x on the other five.

## Results (medians of 5, seconds)

| Benchmark | kryos-llvm | kryos-cranelift | rust -O | clang -O2 | clang++ -O2 | mojo | go | python | kryos-llvm / rust |
|---|---|---|---|---|---|---|---|---|---|
| fib | 0.347s | 2.753s | 0.202s | 0.201s | 0.203s | n/a | 0.404s | 9.672s | 1.72x |
| mandelbrot | 0.334s | 0.353s | 0.310s | 0.311s | 0.327s | n/a | 0.311s | 12.209s | 1.08x |
| nbody | 0.118s | 0.534s | 0.089s | 0.119s | 0.119s | n/a | 0.212s | 27.229s | 1.32x |
| binary_trees | 0.624s | 1.733s | 0.478s | 0.445s | 0.463s | n/a | 0.327s | 1.330s | 1.31x |
| fannkuch | 0.156s | 0.560s | 0.162s | 0.150s | 0.149s | n/a | 0.157s | 3.653s | 0.96x |
| matmul | 0.557s | 0.474s | 0.630s | 0.630s | 0.629s | n/a | 0.526s | 20.404s | 0.88x |
| hashmap | 0.055s | 0.060s | 0.102s | n/a | 0.274s | n/a | 0.085s | 0.336s | 0.54x |

| Benchmark | Workload |
|---|---|
| fib | fib(40), recursive |
| mandelbrot | 1000x1000 points, up to 1000 iterations each |
| nbody | 5 bodies, 2,000,000 steps |
| binary_trees | trees of depth 16 |
| fannkuch | fannkuch-redux, n = 10 |
| matmul | 512x512 integer matrices |
| hashmap | 1,000,000 inserts, then 1,000,000 lookups |

Each cell is the median of 5 timed runs after one warmup run; the min..max of
every cell is in `results.json`. 43 of the 48 cells vary by 10% or less
between their fastest and slowest run (see the load note at the top).
Differences of a few percent between toolchains (fannkuch, mandelbrot) are
inside that spread: treat them as ties.

hashmap has no C port (n/a); the clang++ port uses `std::unordered_map`. The
outputs `check_outputs.py` compared: fib(40) = 102334155, mandelbrot checksum
172812923, nbody checksum -188027, binary_trees checksum 14723759, fannkuch
73196 / Pfannkuchen(10) = 38, matmul checksum 2013258329, hashmap
999999000000.

### On Mojo (not measured here)

Mojo is shown as `n/a`: there is no `mojo` binary on PATH on this host, and we
do not fabricate numbers. Reference ports of fib, mandelbrot and matmul and
harness support are in [`benchmarks/mojo/`](./benchmarks/mojo/); `measure.py`
builds and times them automatically when a `mojo` binary is on PATH. Published
positioning: Mojo lowers MLIR -> LLVM (same backend as clang/rustc), so on
tight numeric kernels optimized Mojo is expected in the same band as the other
LLVM languages here. Whether Kryos and Mojo are level on these kernels is not
measured; a head-to-head needs the ports run on a Mojo host.

### binary_trees: from 6.1x to 1.45x (the 2026-06 rewrite)

The original port stored each child as a single-element `[Tree]` array =
**three** heap allocations per child (array header + data buffer + boxed
struct). It is now `Tree { left: Option<Shared<Tree>>, right: Option<Shared<Tree>> }`
= **one** arc allocation per node (the new, completed `Shared<T>` heap pointer).
Recursive refcounted teardown is wired (each node's arc block carries a
`__kryos_arc_drop_<T>` drop function, so releasing a tree's root cascades), so
the run is **leak-free: 24 MB peak** (was 1.1 GB while the teardown was
missing), an apples-to-apples comparison against the freeing C/Rust/Go ports.
The residual 1.45x vs Rust is mostly Rc refcount traffic vs Rust's `Box`
unique-ownership; Go (0.488s) wins via its GC bump allocator. checksum
14723759, identical on both backends. (Measured 2026-06. From 1.1.0 to 1.3.0
the `shared` nodes were never freed, the run peaked at 1.1 GB and binary_trees
was 1.84x; LEDGER item 137 is fixed in 1.4.0 and it is 1.31x again.)

## Methodology

1. **Workloads sized** (table above) so that the LLVM, Rust, C, C++ and Go
   ports run for 0.09 s to 1.5 s, many times the ~10 ms process-start floor.
2. **Median of 5 runs** after a warmup; min..max spread in `results.json`.
3. **Startup floor measured separately** and not subtracted, so the numbers
   are honest wall-clock; see the table at the end.
4. **Same answer required**: `check_outputs.py` runs every measured port once
   and fails unless all ports of a benchmark print identical output.
5. **Broken/absent ports are labeled n/a, not buried, and never fabricated.**

## What changed (2026-12-12, 1.4.0 public preview)

The v1.4 ownership model, integer overflow checks and the memory-safety fixes
changed code generation, so the whole suite was re-run on a quiet host.

- Kryos/Rust ratios, 2026-11-22 -> 2026-12-12: fib 1.02x -> 1.72x, mandelbrot
  1.03x -> 1.08x, nbody 1.39x -> 1.32x, binary_trees 1.84x -> 1.31x, fannkuch
  0.97x -> 0.96x, matmul 0.89x -> 0.88x, hashmap 0.58x -> 0.54x.
- binary_trees: Kryos 1.463 s -> 0.624 s, from freeing the `shared` nodes
  again (item 137).
- fib: Kryos 0.357 s -> 0.347 s while Rust went 0.348 s -> 0.202 s; every
  other column moved with the quieter host and Kryos fib did not. Unexplained
  for now (overflow checks on `+` / `-` are the first suspect); a 1.4.1 item.

## What changed (2026-11-22, re-stamp after the Windows link-line fix)

The compiler changed once since the 2026-11-03 run: `kryos-driver` now links
`synchronization` on Windows (a link-line list and a unit test; no code
generation or runtime behavior). `tools/loop/check-bench-current.sh` fails on
any compiler change after the stamped commit, so the whole suite was re-run.

- Kryos/Rust ratios, 2026-11-03 -> 2026-11-22: fib 1.01x -> 1.02x, mandelbrot
  1.00x -> 1.03x, nbody 1.34x -> 1.39x, binary_trees 1.88x -> 1.84x, fannkuch
  1.04x -> 0.97x, matmul 0.96x -> 0.89x, hashmap 0.59x -> 0.58x. Every Kryos
  LLVM median is within 5% of the previous run; the ratio moves come mostly
  from the Rust column (matmul 0.645 s -> 0.697 s, nbody 0.112 s -> 0.109 s)
  and from fannkuch (Kryos 0.204 s -> 0.194 s, Rust 0.196 s -> 0.200 s).
- This run is noisier than the previous one (load note at the top), so no
  ratio change here is evidence of a compiler change.

## What changed (2026-11-03, 1.3.0 re-measure)

The first full re-run since rc.2; 0.9.0, 1.0.0, 1.0.1, 1.1.0 and 1.2.0 shipped
with the rc.2 table.

- Kryos/Rust ratios, rc.2 table -> 1.3.0: fib 1.03x -> 1.01x, mandelbrot
  1.00x -> 1.00x, nbody 1.31x -> 1.34x, binary_trees 1.42x -> 1.88x, fannkuch
  1.02x -> 1.04x, matmul 0.96x -> 0.96x, hashmap 0.65x -> 0.59x.
- Apart from binary_trees (1.097 s -> 1.455 s), every Kryos LLVM time is
  within 7% of the rc.2 table, and so is every Rust time except hashmap
  (0.127 s -> 0.147 s), which is why hashmap's ratio moved.
- binary_trees slowed in two steps of about 15% each, between rc.2 and 0.9.0
  and between 1.0.1 and 1.1.0 (side-by-side numbers in the headline). The rc.2
  build measured 1.065 s in that comparison, close to the 1.097 s of the rc.2
  table, so the comparison and the July sweep agree.
- New: `benchmarks/check_outputs.py`. `measure.py` never compared outputs, so
  the "same answer required" step had been a manual one.
- The README's comparison table now shows this run. It had shown figures from
  an older harness (best of 10 runs in a sandbox VM with a ~30 ms launch
  floor).

## What changed (2026-07-10, rc.2 re-measure)

Full re-run on the rc.2 binary after the memory-model overhaul (type-stable
`HeaderPool` header recycling, retain-on-read borrow fixes), the
value-semantics fixes (share-retain container let-bindings, independent-copy
array rebinds via `kryos_array_dup`), and the ~8,000-program differential
fuzz campaign. Every number is within run-to-run noise of the June sweep:
**the correctness work did not cost performance**: nbody 1.34x -> 1.31x,
binary_trees 1.45x -> 1.42x, matmul still beats Rust (0.96x), hashmap still
beats everything (0.65x of Rust). Same checksum cross-validation; all rows
output-identical across languages before timing.

## What changed (2026-06-14)

Cumulative this session, all gated on backend parity (58 smoke tests, both
backends, 0 divergences) + conformance 6/6 + examples 80/80 + the self-host
bootstrap (stage-2 == stage-3 == stage-4, fixed point held):

- **Reverted an unsound in-place string-concat fast path** (it corrupted every
  aliased `str` reference - interpolation / `let y=a+b` / fn args / container
  stores - and self-concat; the compiler's refcount does not track aliases).
- **TBAA on array element-vs-header accesses** -> fannkuch 1.10x -> 1.01x.
- **Map probe uses `& (cap-1)`** (power-of-two capacity) + added the hashmap
  benchmark (beats Rust and C++).
- **sqrt -> `@llvm.sqrt.f64`** intrinsic (fair; matches rustc/clang lowering).
- **Stack/SROA promotion of fixed-size non-escaping array literals** ->
  nbody 1.90x -> 1.34x. The codegen operand walker was completed to be
  exhaustive (Map/enum/closure/AddrOf/...) so the escape analysis is sound.
- **Completed the `Shared<T>` heap pointer** (type-checker + MIR auto-deref,
  LLVM inline-aggregate ArcAlloc, struct-indexed-GEP struct drop) and wired
  **recursive arc teardown** (`__kryos_arc_drop_<T>` registered via
  `kryos_arc_set_drop`) -> binary_trees 6.1x -> 1.45x, leak-free. This is a
  real language capability, not a benchmark hack; the self-host compiler does
  not use `shared`, so the fixed point is unaffected.
- **Added C++ ports** (clang++ -O2) for all 7 benchmarks and **Mojo reference
  ports + harness** (run when a Mojo toolchain is present).

## Still planned

- fib: find why Kryos fib did not speed up with the other ports (1.72x); the
  overflow checks are the first suspect.
- binary_trees (1.31x after the item 137 fix): a unique-ownership `Box` (no
  refcount) or an arena would close most of the remaining gap to Rust.
- nbody's residual 1.34x: fair loop unroll/vectorize hints (the trip count is a
  runtime `let n = 5`, blocking full unroll).
- A liveness-gated consuming string-append intrinsic (the sound version of the
  reverted fast path).
- The Cranelift column exists for honesty about `kryos run` (the dev backend);
  ship release binaries with `kryos build --release`.

## Startup floors (median of 5)

| Runtime | Floor |
|---|---|
| kryos native exe | 5.7ms |
| rust native exe | 5.0ms |
| python interpreter | 242.2ms |

Process start on Windows depends on antivirus scanning and file-cache state:
the rc.2 sweep (July) measured these floors at 6.0, 5.5 and 364.7 ms. Treat
them as indicative. The kryos and rust floors stay level with each other
across sweeps.
