# Kryos

[![License: Apache 2.0](https://img.shields.io/badge/license-Apache_2.0-blue.svg)](LICENSE)
[![Version](https://img.shields.io/badge/version-1.4.0--preview-orange.svg)](CHANGELOG.md)
[![Targets](https://img.shields.io/badge/targets-native%20%7C%20wasm-purple.svg)](#what-it-targets)
[![Parity](https://img.shields.io/badge/Cranelift_vs_LLVM-110%2F110-brightgreen.svg)](tests/parity/run_parity.sh)
[![Diff-fuzz](https://img.shields.io/badge/differential_fuzz-14k%2B_programs%2C_0_divergences-brightgreen.svg)](tools/diff-fuzz/)
[![Self-host](https://img.shields.io/badge/bootstrap-stage3%3D%3D4_byte--identical-brightgreen.svg)](compiler/self-host/bootstrap-win.sh)
[![Ecosystem check](https://img.shields.io/badge/ecosystem_deny--by--default-259%2F259-brightgreen.svg)](tests/ecosystem_check.sh)
[![VS Code](https://img.shields.io/badge/VS_Code-marketplace-blue.svg)](https://marketplace.visualstudio.com/items?itemName=northtekdevs.kryos)

## Why Kryos?

**Short answer:** when an AI agent writes or runs code, you need to know what that code is allowed to touch. No mainstream language tells you.

In most languages, any function can read your files, open a network connection, or run a shell command, and nothing in the code says so. The only way to find out is to read every line. That was manageable when people wrote all the code. It stops being manageable when an AI agent writes the code and runs it.

Kryos puts that permission into the code itself. A function says what it needs, for example `@capabilities(net, io)`, and the compiler refuses to build the program if anything reaches for more than it declared. You can see what a program is allowed to do before you run it.

**Why not use a language that already exists?**

- **Rust** is safe and fast, but hard to learn, and it does not track what a function is allowed to do.
- **Go and Python** are easy to read, but any line can touch the file system or the network without saying so.
- **A permission library added to an existing language** only covers the calls it knows about, and code can route around it. Following authority through every call, closure and data structure takes the compiler.

So Kryos aims for the middle: memory-safe without Rust's learning curve, readable like Go, compiled to fast native binaries, plus the permission tracking none of them have.

**Honest caveat:** today this is a strong check while you develop, not a security sandbox. Do not run code you do not trust behind it alone. [docs/THREAT-MODEL.md](docs/THREAT-MODEL.md) lists the known gaps, and [docs/WHY_KRYOS.md](docs/WHY_KRYOS.md) has the longer design story.

---

**Kryos is a compiled, general-purpose programming language: memory-safe without lifetime annotations (ARC + move semantics - a Swift-like trade-off, not Rust's borrow checker), with native binaries and the clarity of Go.** It ships a complete toolchain: compiler, formatter, LSP, package manager, debug info, and editor extensions - 30+ subcommands, 15 LSP capabilities, 60+ stdlib modules, and a cookbook of recipes.

```kryos
fn main() {
    println("Hello, Kryos!")
}
```

```bash
kryos run hello.kry
```

---

## In one minute

- **It's fast.** Native binaries via LLVM. On 1.4.0 Kryos takes 0.54x to 1.08x of Rust's time on four of seven benchmarks and 1.31x to 1.72x on the other three, and is 23x to 231x faster than Python on five of them. Measured medians, methodology, and where Kryos loses (and why) in [BENCHMARKS.md](BENCHMARKS.md).
- **It's safe.** Memory safety by construction (ARC + move semantics), no `'a` lifetime annotations, no GC pauses. This is a Swift-like ownership model - simpler than Rust's borrow checker, and not equivalent to its compile-time guarantees (no data-race freedom proofs). 1.4.0 is a public preview: its open leaks and silent-wrong-value limits (none of them memory-unsafe) are listed, each with a repro, under [Known issues](#known-issues-140-public-preview). Capability-typed effects catch I/O leaks at compile time.
- **It's small.** One binary, no LLVM dependency for development, ~20 MB compiler, ~700 MB to build from source.
- **It runs anywhere.** Native (Linux / macOS / Windows / Intel / Apple Silicon) from the same source, plus an explicit-subset WebAssembly target (scalars, strings, closures, host-import I/O - anything outside the subset is a clear compile error, never a miscompile; see [docs/wasm-contract.md](docs/wasm-contract.md)).
- **Both backends are held to the same answer.** A differential fuzzer generates random type-correct programs (structs, enums, closures, loops, containers, exception paths) and diffs the JIT's output against the AOT binary's - 14,000+ programs, zero divergences, and a smoke run repeats on every CI push. An ICE-hunt harness additionally mutates valid programs into garbage and requires diagnostics, never a compiler panic - 1,168 mutants, zero ICEs ([tools/diff-fuzz/](tools/diff-fuzz/)).
- **It self-hosts.** The compiler is written in Kryos and reaches a byte-identical self-hosting fixed point - a self-host-compiled compiler recompiling its own source produces a bit-identical compiler (stage-3 == stage-4, SHA-256-verified). The self-host source **type-checks clean** (all 16 modules) and **ownership-checks with zero errors**; the reproduction bootstrap passes `--skip-ownership` for byte-determinism (a codegen-determinism concern, not a checker failure). Stage-1 is Cranelift-compiled (a different backend), so it is not byte-identical to later stages. The per-module standalone compile check (`test_bootstrap.sh`) passes 16/16 modules. See [`compiler/self-host/bootstrap-win.sh`](compiler/self-host/bootstrap-win.sh).
- **The toolchain is done.** 30+ subcommands including `run`, `build`, `check`, `test`, `bench`, `fmt`, `lint`, `audit`, `coverage`, `profile`, `trace`, `new`, `watch`, `clean`, `eval`, `doc serve`, `doctor`, `tree`, `pack`, `diff`, `info`, `workspace`, `config`, `welcome`, `cheat`, `changelog` - the CLI surface is frozen for 1.x (see VERSIONING.md).
- **Stdlib is broad.** 66 modules: fs, net, http, json, regex, datetime, duration, base64, uuid, hash, sort, collections, queue, stack, set, random, log, bytes, pathext, numfmt, strext, cmd, iter, and more.
- **It governs AI agents at compile time for direct authority AND closure/fn-value indirection, including through containers - and they embed anywhere.** `@capabilities(...)` is authority the compiler tracks through the call graph and verifies (`E05xx` on violation). Three enforcement modes - `permissive`, `inferred` (deny-by-default with interior inference), and `strict` (`--strict-capabilities`; `tests/strict_caps_examples.sh` requires every example under `examples/`, `examples/showcase/` and `examples/showcase/extra/` that has a `fn main` to pass it, except the deliberately rejected `*_overreach` demos). **Deny-by-default is the default.** A loose `kryos run foo.kry` - no flag, no project file - rejects any undeclared authority at compile time; you declare it once on `main` and the compiler infers every helper, catching it through direct calls, method dispatch, a builtin passed as a value BY NAME, or a closure/fn-value flowing through a parameter, local, return value, passthrough chain, actor message, `spawn`, generic, `dyn Trait` dispatch, or a CONTAINER (a struct field, array element, or map value that holds a closure, including nested combinations). `--capabilities-mode=permissive` opts out. `kryos new` scaffolds this posture. The compiler, examples, self-host compiler, and every ecosystem package are all deny-by-default (details in [docs/capability-roadmap.md](docs/capability-roadmap.md)). See [docs/10-capabilities.md](docs/10-capabilities.md) for the checked surface - and read [docs/THREAT-MODEL.md](docs/THREAT-MODEL.md) before treating any of this as a hard security boundary: as of 2026-11-26 (branch `closeout/lane-cap`, which closes the 57 select-arm and spawn rows of items 126 to 134, the coarse-family `deny!` row of item 121, the trait default body of item 122, the forward-reference rows of items 124 and 125, the trait-dispatch rows 123b and 123c, the container-in-a-wrapper rows 119a to 119e and the factory row 123a on top of master `dd637a90`, release 1.3.0) **0 of the 260 known capability-escape repros under `tests/security/` still escape and 260 are rejected**, none accepted in the default-inferred mode or under `--strict-capabilities` (`bash tools/loop/escape_status.sh` re-measures this on demand; docs/THREAT-MODEL.md section 4.1 lists none; `tools/loop/check-docs-truth.sh`, the acceptance of the `docs-truth` node of [tools/loop/GRAPH.md](tools/loop/GRAPH.md), fails if these counts, or the ones in the Status paragraph below, drift from the measurement; it is not a CI job). The early escapes shared one root: enforcement resolved the callee by pattern-matching the *syntactic shape* of the call expression, so shapes it did not enumerate were not gated at all; capability-ROW enforcement (type-directed, added 2026-08-12) is applied to every call in the code the type checker walks, which walks every arm of a `select`, every spawned lambda and the body of a trait default method. In the code it walks it misses no shape of that corpus, and 54 of its repros are mis-charged by the shape layer and rejected only because the row layer judges the block. **Zero KNOWN escapes is not zero escapes** - that corpus is 260 adversarial shapes found by directed search, not a proof of soundness. Capabilities are a strong DEVELOPMENT-TIME discipline today; they are not yet a boundary to run untrusted code behind. Alongside it, `@budget` refuses before spending and `Tracked<T>` carries provenance in the type. The same governed agent runs as a native binary, compiles to WebAssembly, and loads into Python / Go / Node / C# hosts through the C ABI with a machine-readable authority manifest - see [`ecosystem/kryos-embed/`](ecosystem/kryos-embed/README.md).

> **Status:** Kryos is **1.4.0, a public preview** (the last final release is 1.3.0; see [Known issues](#known-issues-140-public-preview)) - feature-complete, self-hosting, and usable. Conformance is 129/129 on both backends (Cranelift `kryos run` and LLVM `kryos build --release`; the Cranelift AOT `kryos build` is covered by `tests/zero_holes/` and the ownership matrix, not by this suite) (`bash tests/conformance/run_conformance.sh`; this count grows as tests are added -- `tests/docs_status_gate.sh`, a tier-1 gate of `tools/loop/kryos-loop.sh`, fails if this number drifts from the live file count). The CLI surface, LSP method set, stdlib symbol table, and ABI symbols are **frozen** as of 1.0 under semver; see [STABILITY.md](STABILITY.md) for the contract and [§5 Known limitations](STABILITY.md#5-known-limitations-v100) for what is measured, open, and deliberately shipped. One of those is worth reading before you adopt: **1.0 was cut without the external-workload soak** [VERSIONING.md](VERSIONING.md) originally required - the owner waived that precondition, and the waiver is recorded there rather than quietly dropped.

**Capabilities are a compile-time check, not a sandbox.** [docs/THREAT-MODEL.md](docs/THREAT-MODEL.md) states what `@capabilities`, `deny!` and `@pure` guarantee, what they do not, and lists the capability escapes in the 260-repro corpus that are still accepted (none: 0 of 260 on `closeout/lane-cap`, `bash tools/loop/escape_status.sh`), plus three accepted zero-authority shapes outside it (B5, B6 and B7, by design or scope; a fourth, B9, was a defect and is closed in v1.4), each with a committed repro. The lists are not exhaustive. `bash tools/loop/check-escapes-documented.sh` fails if they and the measurement disagree. Do not run code you do not trust behind them alone.

---

## Start here

| If you want to... | Go to |
|---|---|
| Install and verify in 5 minutes | [QUICKSTART.md](QUICKSTART.md) |
| Learn the language cover-to-cover | [the book](docs/learn/book/README.md) |
| Guided path: install, tour, cookbook, deep dives | [docs/learn/](docs/learn/README.md) |
| Browse the full docs | [docs/README.md](docs/README.md) |
| Build an MCP server in 60 seconds | [kryos-mcp-template](https://github.com/NORTHTEKDevs/kryos-mcp-template) |
| Embed a governed agent in your Python/Go/Node app | [ecosystem/kryos-embed](ecosystem/kryos-embed/README.md) |
| See what's verified working (apps, demos, probes) | [SHOWCASE.md](SHOWCASE.md) |
| Understand how it was built (and verified) | [docs/HOW_THIS_WAS_BUILT.md](docs/HOW_THIS_WAS_BUILT.md) |
| See real benchmark numbers | [BENCHMARKS.md](BENCHMARKS.md) |
| Contribute | [CONTRIBUTING.md](CONTRIBUTING.md) |
| Understand the design philosophy | [docs/WHY_KRYOS.md](docs/WHY_KRYOS.md) |

---

## Install

### Linux / macOS

```bash
curl -fsSL https://raw.githubusercontent.com/NORTHTEKDevs/kryos-lang/master/install.sh | bash
```

### Windows (PowerShell)

```powershell
irm https://raw.githubusercontent.com/NORTHTEKDevs/kryos-lang/master/install.ps1 | iex
```

After installing, verify the toolchain and take the tour:

```bash
kryos doctor    # checks linker, stdlib, runtime libs
kryos welcome   # first-run banner with an example workflow
kryos new hello && cd hello && kryos run
```

### From source

```bash
git clone https://github.com/NORTHTEKDevs/kryos-lang.git
cd kryos-lang/compiler
cargo build --release -j 2
./target/release/kryos --version   # → kryos 1.4.0
```

Requirements: Rust 1.75+, a C compiler (`cc`/`clang`/MSVC) for linking. **LLVM is not required for development** - the LLVM backend emits IR as text. You only need `clang` or `llc` on PATH if you want optimized release binaries.

For a full walkthrough including build footprint and troubleshooting, see [QUICKSTART.md](QUICKSTART.md).

---

## What it looks like

### Functions, types, control flow

```kryos
fn fizzbuzz(n: i64) {
    for i in 1..=n {
        if i % 15 == 0      { println("FizzBuzz") }
        else if i % 3 == 0  { println("Fizz") }
        else if i % 5 == 0  { println("Buzz") }
        else                { println(to_string(i)) }
    }
}

fn main() { fizzbuzz(20) }
```

### Enums and pattern matching

```kryos
enum Shape {
    Circle(f64),
    Rectangle(f64, f64),
    Point,
}

fn area(s: Shape) -> f64 {
    match s {
        Shape::Circle(r)       => 3.14159 * r * r,
        Shape::Rectangle(w, h) => w * h,
        Shape::Point           => 0.0,
    }
}
```

### Concurrency with channels

```kryos
fn main() {
    let ch = chan()
    spawn {
        let mut sum = 0
        for i in 1..=10 { sum = sum + i }
        send(ch, sum)
    }
    println("sum = " + to_string(recv(ch)))
}
```

### Async/await (cooperative executor)

```kryos
async fn worker(name: str, n: i64) {
    let mut i = 0
    while i < n {
        coop_record(name + to_string(i))
        await 0                 // yields to the scheduler
        i = i + 1
    }
}

fn main() {
    coop_spawn(worker("A", 3))
    coop_spawn(worker("B", 3))
    coop_run()
    println(coop_order())       // → A0 B0 A1 B1 A2 B2 (genuinely interleaved)
}
```

> **Status:** `await` is a real cooperative suspension point - it hands control
> to the scheduler so another ready task runs, and tasks genuinely interleave
> under `coop_run()` (verified on both backends). What is **not** yet shipped
> is a non-blocking *I/O* runtime: `await http_get(url)` yields cooperatively
> but the underlying socket read is still blocking. So `async`/`await` gives
> you cooperative concurrency today, not async I/O. See
> [docs/09-concurrency.md](docs/09-concurrency.md).

### Capability-typed effects (compile-time enforcement)

```kryos
@pure
fn hash(data: str) -> i64 {
    // compile error if this calls io/net/process
    compute_hash(data)
}

@capabilities(io)
fn read_config(path: str) -> str {
    file_read(path)
}
```

---

## What it targets

One CLI, three backends:

| Backend | Use when | Speed |
|---|---|---|
| `cranelift` (default) | Dev loop, quick rebuilds | ~500ms cold |
| `llvm` | Release binaries, max throughput | Matches Rust `--release` |
| `wasm` | Browser, WASI, edge sandboxes | Portable bytecode |

```bash
kryos build hello.kry                     # Cranelift (fast)
kryos build --release hello.kry           # LLVM (optimized)
kryos build --backend wasm hello.kry      # WebAssembly
```

---

## How it compares

Medians of 5 runs on Kryos 1.4.0, in seconds (lower is better). [BENCHMARKS.md](BENCHMARKS.md) records the commit, machine and toolchains, the spreads, the Cranelift column and the startup floors; every port printed the same output.

| Benchmark | Kryos (LLVM) | Rust -O | clang -O2 | clang++ -O2 | Go | Python | Kryos / Rust |
|---|---|---|---|---|---|---|---|
| fib | 0.347 | 0.202 | 0.201 | 0.203 | 0.404 | 9.672 | 1.72x |
| mandelbrot | 0.334 | 0.310 | 0.311 | 0.327 | 0.311 | 12.209 | 1.08x |
| nbody | 0.118 | 0.089 | 0.119 | 0.119 | 0.212 | 27.229 | 1.32x |
| binary_trees | 0.624 | 0.478 | 0.445 | 0.463 | 0.327 | 1.330 | 1.31x |
| fannkuch | 0.156 | 0.162 | 0.150 | 0.149 | 0.157 | 3.653 | 0.96x |
| matmul | 0.557 | 0.630 | 0.630 | 0.629 | 0.526 | 20.404 | 0.88x |
| hashmap | 0.055 | 0.102 | n/a | 0.274 | 0.085 | 0.336 | 0.54x |

Kryos is level with Rust on floating-point and integer loops (mandelbrot, fannkuch) and faster on matmul and map-heavy code (hashmap). It trails on nbody (1.32x), on allocation-heavy recursion (binary_trees, 1.31x, down from 1.84x on 1.3.0 now that its `shared` nodes are freed again, LEDGER item 137) and on fib (1.72x: Kryos's fib time is unchanged from 1.3.0 while the other ports ran faster on this quieter host; the cause is open). The per-benchmark analysis, "where we lose and why", is in [BENCHMARKS.md](BENCHMARKS.md).

---

## Known issues (1.4.0 public preview)

1.4.0 is a **public preview**. Every memory-safety and capability hole on the
v1.4 list is closed, but the ownership model's finish line (two consecutive
independent adversarial verification rounds with zero memory-safety or
silent-wrong-value findings) was not reached, so verification continues toward
1.4.1. What is still known to be wrong, each with a minimal repro re-run on all
three backends, is in [tests/known_failures/README.md](tests/known_failures/README.md)
and the [CHANGELOG](CHANGELOG.md). None of it is a memory-safety bug or a
capability escape:

- **4 silent wrong values:** map values alias (`let mut m2 = m; m2["k"] = v`
  writes `m`); a parameter stored into a literal that a named function returns
  shares the caller's arrays; a closure's whole reassignment of a captured
  struct behaves differently on Cranelift and LLVM; `0.0` and `-0.0` are
  different map keys.
- **18 leaks** (memory not released, no unsafety): temporaries on `?` and on a
  throw out of `try`, `map_delete`, `shared` payloads that are not structs,
  closures inside enum payloads (Cranelift), a `@copy` struct with a `str`
  field passed to a call, and twelve narrower shapes.
- **7 valid programs that fail loudly:** three link errors after a clean
  `kryos check`, one LLVM-only build failure, a `panic(..)` match arm typed
  `void`, the stack guard on 1,000,000-deep structural `==`, and a function
  value forwarded through two actor messages inside `deny!` being charged every
  capability (fail-closed).

## What ships in 1.4.0 (public preview)

The full toolchain. Not a roadmap - actually built and tested:

- **Compiler** - three backends (Cranelift / LLVM / WASM), zero cargo warnings, 670+ workspace tests passing
- **Self-host** - bootstrap reaches a byte-identical fixed point (stage-3 == stage-4); the self-host source type-checks and ownership-checks clean, and the per-module standalone compile check passes 16/16 modules. See [docs/20-self-hosting.md](docs/20-self-hosting.md)
- **Language** - ownership, traits with `Self`, generics, pattern matching, closures, capabilities, FFI (async/await parse but lower synchronously - see Status). `comptime` also parses and runs, but not at compile time yet - see [docs/11-comptime.md](docs/11-comptime.md).
- **Standard library** - 66 modules covering strings, math, collections, JSON, HTTP, regex, datetime, crypto, files, processes, channels, tensors, AI primitives
- **Debug info** - LLVM DWARF emission; `addr2line` resolves Kryos source lines in optimized binaries
- **Concurrency** - real OS-thread parallelism with `spawn` + channels (`chan<T>` MPMC, `select`), `actor` message-passing (private state, in-order handling, threads joined at exit), and **non-blocking `async`/`await`**: a blocking I/O op (`sleep`, `http_get`, `tcp_*`) inside an `async` task yields the scheduler, so `coop_spawn` N tasks and their I/O overlaps - 4 × 300 ms of I/O finishes in ~300 ms, not 1.2 s (verified concurrent on both backends). `await` also interleaves CPU-bound tasks cooperatively.
- **WASM stdlib parity** - strings, arrays, JSON, regex, HTTP all callable from Kryos compiled to WebAssembly
- **Package manager** - `kryos pkg init / add / remove / install / publish / search / outdated`. Lockfile, semver resolution, content-addressed checksums
- **Editor extensions** - [VS Code (live on the marketplace)](https://marketplace.visualstudio.com/items?itemName=northtekdevs.kryos) and Zed (dev-extension)
- **REPL, formatter, doc generator, test runner, LSP, C-header bindgen**
- **Package registry** - full spec + dependency-free reference HTTP server in [tools/registry/](tools/registry/)

Detailed release notes: [CHANGELOG.md](CHANGELOG.md).

---

## What it means for languages

Kryos is built on a thesis: **memory safety without lifetime annotations is achievable**, and the "complexity tax" Rust imposes for safety is mostly avoidable if you accept ARC + move-semantics over borrow-checking. The trade is small: a tiny ARC overhead in exchange for code that looks closer to Go or Python than to Rust.

Kryos also takes seriously the idea that **a language should ship with everything needed to finish a project**. Stdlib, concurrency (spawn/channels/async), HTTP, JSON, regex, crypto, package manager - all in the box. You should be able to write a real program without picking 14 third-party crates and praying their version ranges align.

The third thesis is **capability typing as a first-class compile-time check**. `@pure` and `@capabilities(io, net)` aren't lint hints - they're enforced. A function annotated `@pure` that secretly calls `file_read` is a compile error, not a runtime surprise. This is the foundation for trustworthy plugin systems, sandboxed execution, and auditability.

---

## Toolchain

```
kryos run [file|dir]          Compile and execute (defaults to the current project)
kryos check <file.kry>        Type-check without running
kryos build <file.kry>        Compile to native (Cranelift default)
kryos build --release         Compile via LLVM backend
kryos build --backend wasm    Compile to WebAssembly
kryos fmt <file.kry>          Format in place
kryos test                    Discover + run @test functions
kryos doc <file.kry>          Generate HTML documentation
kryos repl                    Interactive REPL with persistent state
kryos pkg <subcommand>        Package manager (init / add / install / publish / ...)
kryos bindgen <header.h>      Generate Kryos bindings from C headers
kryos lsp                     Language server (used by VS Code / Zed extensions)
```

---

## Status

Kryos is **1.4.0 (public preview)**. `docs/BUGS.md` tracks fixed regressions as a changelog; the live, ranked list of everything still open is [tools/loop/LEDGER.md](tools/loop/LEDGER.md). The package-registry supply-chain gap (`kryos pkg install`/`add` verifies a real `sha256:<hex>` content hash of the fetched package against the registry index before trusting it, rejects a mismatch or a missing checksum, and re-verifies even a cache hit) and the container-shaped closure/fn-value capability-laundering gap (a struct field, array element, or map value holding a closure is traced by capability checking in every mode, including `--strict-capabilities`) are both CLOSED. **UPDATE (2026-11-02, re-measured): that claim was measured again against a wider corpus and it was wrong.** `bash tools/loop/escape_status.sh` reported 80 escaping on 1.3.0 and reports 0 escaping, 260 rejected (260 repros) on `closeout/lane-cap` as of 2026-11-26. "0 escaping" had been true of the 19 repros the script listed while eighteen other shapes escaped: ten were already committed under `tests/security/`, each with a header saying it leaked, wired into no gate, and eight more were found by following their routing. All of them are in the script now, and all of items 55-72 are fixed: 59 and 65-71 by the R2 wave of 2026-11-01 (a closure stored into a slot widens the slot's row), 64 and 72 by the R3 wave of 2026-11-02 (the `deny!` verdict is taken when the whole module has been checked, and again at every reference to the function that holds the block), item 58, the `spawn` lambda shadow, by the full expression walk, and the rest earlier. The R3 wave also closed items 77 (row layer), 114, 115, 116 and 120 and four of the seven repros of item 118; their measured routing is in [tools/loop/ESCAPE-ROUTING.md](tools/loop/ESCAPE-ROUTING.md) and the history in [tools/loop/LEDGER.md](tools/loop/LEDGER.md). The last six repros were accepted by `kryos check` in the default mode and under `--strict-capabilities`, all of them leaked when run, and in every one `main` declares `fs:read` and what failed was the narrowing of a `deny!` block: (119, five repros) a callee that stores a closure into a container it was handed, where the container sits inside a tuple, `Option`, `Result` or enum parameter; (123, one repro) the same store, reached through a factory result. They are rejected now (E0110), and so is every other repro of the corpus. The residual waves of 2026-11-26 closed what was open here: the type checker checks the body of a trait default method (122), a `deny!` verdict no longer depends on the order in which a function and the callee it hands a closure to are declared (124 and 125, thirteen repros), a call through a generic bound, a `dyn` or `self` in a default body references every method it can reach (123, two repros), a container inside a tuple, `Option`, `Result` or enum parameter is the caller's container (119), and the container parameters of a function value that a declaration hands out (a factory result, a lambda it returns, a function it names) are that declaration's own input storage, so a store made through the value is replayed at every reference (123a). The 57 repros of items 126 to 134 (a `deny!` inside a `select` arm, a `timeout` arm or a spawned lambda, and the shape-layer shapes that were observable only there) were accepted on 1.3.0 and are now rejected (E0110) because the row layer walks every select arm and spawn body; the shape layer itself is unchanged and its defects (items 127 to 134) remain as imprecision that the row layer covers wherever it judges the `deny!` block. A reassignment of a fn-typed local that sits inside any other expression form (an `unsafe` or `quantum` block, a `match` or `if` used as an argument or operand, a loop or `if` condition, a scrutinee or guard, a string interpolation, a collection literal) is now rejected, and so is the same hiding place for a closure written into a map element, array element or struct field: 26 forms of the first and 8 of the second are pinned in `tests/security/`. `tests/capability_matrix_gate.sh`'s combinatorial enumeration still reports **75/75 attacks rejected** in both modes across SOURCE x CONTAINER x TRANSPORT, which is exactly the point: that corpus does not contain these shapes. **A green escape count is not a soundness proof** - the corpus is adversarial shapes found by directed search, not an exhaustive argument, and the next shape nobody has thought of is the one that matters; see [`docs/LAUNCH-READINESS.md`](docs/LAUNCH-READINESS.md) for the full, honest verdict including what remains a documented (not a bug) cost: enforcing fail-closed on every unresolved closure provenance means 41 of 75 enumerated *legitimate* pure-closure shapes currently require `@capabilities(all)` to compile (LEDGER item 41, precision cost, deliberate - soundness was prioritized over convenience). Everything else in the toolchain (type system, ownership/ARC, generics, concurrency, both native backends, self-hosting) is feature-complete and gated green; `tools/loop/LEDGER.md`'s OPEN section is the authoritative current queue. Self-hosting compiler: bootstrap fixed point stage-3 == stage-4, byte-identical; the self-host source type-checks and ownership-checks clean, with `--skip-ownership` used in the reproduction bootstrap for byte-determinism.

> **What happened to v4?** During the project's bring-up, version numbers
> tracked development sprints, not conventional semver maturity - the repo
> reached an internal "v4.46" within months, which would mislead newcomers
> about field maturity. Before public release the scheme was recalibrated
> down to a 0.x/1.0 line. Historical tags (v0.x-v4.46) are preserved; the
> mapping is in [VERSIONING.md](VERSIONING.md). Tags of that abandoned scheme
> stay local-only and are never pushed; every version tag on GitHub (`v0.9.0`
> onward, including `v1.1.0` and `v1.2.0`) belongs to the current line.
>
> **1.0.0 shipped 2026-08-31** (tag `v1.0.0`, commit `17afa1a1`, published
> as the repo's Latest release, superseding v0.9.0). VERSIONING.md
> originally required an external-workload soak before 1.0.0 final; that
> precondition was **waived by the project owner** rather than met, and the
> waiver - including what it does and does not claim - is recorded in
> [VERSIONING.md](VERSIONING.md). Read it before you adopt.

| Feature | Status |
|---|---|
| Type system + inference | Complete |
| Ownership / ARC + move semantics | Complete |
| Generics + monomorphization | Complete |
| Traits with `Self` type | Complete |
| Pattern matching + enums | Complete |
| Closures (ARC-captured) | Complete |
| Channels + `spawn` + `select` | Complete |
| Actors (message-passing) | Complete (JIT + AOT) |
| Async / await | Complete - non-blocking I/O (blocking ops yield the scheduler; async tasks overlap I/O) + cooperative CPU interleaving; both backends |
| Capability enforcement (`@pure`, `@capabilities`) | Complete |
| `@test` runner, `@copy`, `@pure` CSE | Complete |
| Cranelift backend | Complete |
| LLVM backend (native + DWARF) | Complete |
| WebAssembly backend | Complete (v0.1 - assumes i64 array indices) |
| Module system + package manager | Complete |
| LSP, REPL, formatter, doc generator | Complete |
| Editor extensions (VS Code, Zed) | Complete |
| Package registry (spec + reference server) | Functional; install-time content-hash verification implemented |

**Quality bar (every release):**

- Workspace lib tests: **670+ passing** (70 suites, zero failures)
- MIR lib tests: **79/79**
- Build warnings: **0**
- Self-host bootstrap: byte-identical fixed point (stage-3 == stage-4, SHA-256); standalone per-module compile check passes **16/16 modules**

### Self-host status

The Kryos compiler is written in Kryos. Stage-0 is the Rust-implemented `kryos.exe`. Stage-1 is the Kryos-compiled compiler that stage-0 produces from `compiler/self-host/*.kry` (~22,300 lines of Kryos source). Because stage-1 is built by the Cranelift backend (a different backend), it is **not** byte-identical to later stages. The canonical bootstrap criterion is the **fixed point**: stage-3 == stage-4, SHA-256-verified (stage-2 is produced by the Cranelift-built stage-1, so it converges one stage later). The self-host source type-checks clean and ownership-checks with zero errors; the reproduction bootstrap passes `--skip-ownership` for byte-determinism (not because ownership checking fails). The 16 modules are `token`, `lexer`, `ast`, `parser`, `types`, `mir`, `lower`, `optimize`, `regalloc`, `x86`, `codegen`, `elf`, `coff`, `linker`, `runtime`, `main`; the standalone per-module compile check (`test_bootstrap.sh`) passes 16/16.

Verify yourself:

```bash
cd compiler
cargo build --release -j 2
# Byte-identical fixed point (the canonical criterion):
bash self-host/bootstrap-win.sh    # → stage-3 == stage-4 (SHA-256)
# Per-module standalone compile check:
bash self-host/test_bootstrap.sh   # → PASS: 16 / 16
```

---

## Project layout

```
kryos-lang/
  compiler/
    crates/          22 Rust crates (~115k lines) — the toolchain
    stdlib/          66 stdlib modules (.kry sources)
  examples/          59 runnable example programs (repo root)
  docs/              20-chapter manual + grammar + learn/
  editors/
    vscode/          Marketplace-ready VS Code extension
    zed/             Zed extension scaffold
  benchmarks/        Benchmark suite (Kryos vs Rust/gcc/clang/Go/Python)
  tools/
    registry/        Reference Kryos package registry HTTP server
  install.sh         Linux/macOS installer
  install.ps1        Windows installer
```

---

## Where you can help

Kryos is a real working language but it has one user. Things that move the needle right now:

1. **Try it.** Write a small program. File an issue on anything that surprises you.
2. **Write a package.** Anything reusable - a database driver, a CLI parser, a logging library, a date library. Tagged `good-first-package` in Discussions.
3. **Port a benchmark.** If you know another language well, port a real benchmark from it and tell us where Kryos surprises you (in either direction).
4. **Pick a starter task.** [`.github/STARTER_TASKS.md`](.github/STARTER_TASKS.md) lists scoped first-PR-sized tasks (cookbook recipes, stdlib additions, example programs, diagnostic polish, editor work). Issues tagged `good first issue` on the tracker are also fair game.
5. **Write a tutorial.** Even a short blog post saying "here's how I built X in Kryos" is enormously valuable for adoption.

[CONTRIBUTING.md](CONTRIBUTING.md) has the full development setup. [Discussions](https://github.com/NORTHTEKDevs/kryos-lang/discussions) is the right place to ask anything open-ended.

---

## Community & contact

- **Discussions** - [github.com/NORTHTEKDevs/kryos-lang/discussions](https://github.com/NORTHTEKDevs/kryos-lang/discussions) for questions, ideas, show-and-tell
- **Issues** - [github.com/NORTHTEKDevs/kryos-lang/issues](https://github.com/NORTHTEKDevs/kryos-lang/issues) for bugs and feature requests
- **Security** - see [SECURITY.md](SECURITY.md) for private disclosure
- **Email** - [info@northtek.io](mailto:info@northtek.io) for direct contact

---

## License

Apache License 2.0. See [LICENSE](LICENSE).

Built by [NORTHTEKDevs](https://github.com/NORTHTEKDevs) with heavy AI-assisted development. If you build something with Kryos, open a Discussion - I want to see it.
