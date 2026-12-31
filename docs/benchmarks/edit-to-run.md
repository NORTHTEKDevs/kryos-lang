# Edit-to-run benchmark

How long a small edit takes to show up: `kryos check` (diagnostics) and
`kryos run` (compile, link, execute), cold and after an edit. Reproduce with:

```bash
bash tools/bench/edit_to_run.sh compiler/target/release/kryos.exe 9
```

The script runs every measurement serially, reports the median, and also
prints the in-process time of every compiler stage
(`KRYOS_TIME_STAGES=1 kryos check|run file.kry` prints
`kryos-time: <stage> <ms>ms` lines on stderr; unset, nothing is printed).
Fixtures are in `tools/bench/fixtures/`: `hello` (4 lines), `medium` (111
lines of user code, no imports) and `stdlib_heavy` (36 lines importing five
stdlib modules). "Edit" appends a comment line before each repetition.

## Baseline (v1.5 P6 start, before any caching)

- commit: 0e21e8f1
- machine: Windows 11, x86_64, 32 logical CPUs (Git Bash)
- binary: release `kryos.exe`
- reps: 9 (median), serial
- process floor (`kryos --version`, wall ms): 89

Wall time, ms:

| fixture | lines | cold check | edit+check | cold run | edit+run |
|---|---:|---:|---:|---:|---:|
| hello | 4 | 97 | 97 | 403 | 372 |
| medium | 111 | 110 | 105 | 395 | 1175 |
| stdlib_heavy | 36 | 136 | 139 | 508 | 1233 |

In-process stage breakdown of a cold compile (median ms; `resolve` includes
lexing and parsing the imported stdlib modules; `-` = stage not run):

| fixture | lex | parse | resolve | types | ownership | capabilities | mir | verify_own | codegen | link | exec | total |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| hello check | 0.02 | 0.36 | 1.51 | 0.51 | 0.07 | 0.27 | - | - | - | - | - | 2.75 |
| hello run | 0.03 | 0.37 | 1.52 | 0.56 | 0.08 | 0.28 | 0.67 | 0.08 | 1.15 | 189.01 | 69.40 | 276.22 |
| medium check | 0.08 | 0.55 | 2.17 | 1.32 | 0.17 | 0.45 | - | - | - | - | - | 4.88 |
| medium run | 0.09 | 0.63 | 2.16 | 1.37 | 0.18 | 0.57 | 2.62 | 0.37 | 6.58 | 194.83 | 80.47 | 288.48 |
| stdlib_heavy check | 0.06 | 0.52 | 32.07 | 4.46 | 0.39 | 1.42 | - | - | - | - | - | 38.85 |
| stdlib_heavy run | 0.06 | 0.50 | 27.95 | 4.30 | 0.38 | 1.39 | 9.20 | 1.98 | 37.60 | 198.42 | 86.80 | 405.10 |

## What the numbers say

- **Starting a process is the largest cost of a `check`.** The compiler's
  own work for `hello` is 2.75 ms; the rest of its ~97 ms is process
  start-up (89 ms for `kryos --version` alone, and `/usr/bin/true` takes
  about as long from this shell). A long-lived `kryos watch` or LSP
  session never pays it.
- **Importing the stdlib is the largest compiler cost.** `resolve` (lexing
  and parsing the imported modules) is 28-32 ms of `stdlib_heavy`'s 39 ms
  `check`; every compile redoes it from scratch. Keeping parsed modules
  across edits removes it.
- **`codegen` grows with what is imported**: 38 ms for `stdlib_heavy`
  against 1 ms for `hello`, because the imported stdlib functions are
  lowered and compiled on every build.
- **`run` has a floor no compiler cache removes**: linking against the
  runtime (189-198 ms with the MSVC linker) and starting the produced
  program (69-87 ms, Windows process creation and Defender's first scan of
  a new executable).
- The `edit+run` medians of 1.2 s for `medium` and `stdlib_heavy` came from
  repeated multi-second outliers: Defender rescanning a freshly linked
  executable. The noise is real on this machine and is reported as
  measured.

## Target (ruling)

The v1.5 goal is a sub-100 ms edit loop. Link plus process start alone
exceed 100 ms here, so the target applies to the work the compiler
controls:

- `check` inside a warm `watch` / LSP session: under 100 ms for these
  fixtures, measured in-process (`total`).
- compile-to-object inside a warm session: under 100 ms, measured
  in-process up to and including `codegen`.

`run` reports its floor (`link` + `exec`) honestly instead of claiming the
target.

## Warm session (`kryos watch`, `check --watch`, LSP)

```bash
cd compiler
cargo run --release -p kryos-driver --example warm_bench -- 21 \
  ../tools/bench/fixtures/hello.kry ../tools/bench/fixtures/medium.kry \
  ../tools/bench/fixtures/stdlib_heavy.kry
```

In-process medians of 21 reps (ms). Before every compile the bench appends
a comment to a temp copy of the fixture, so each one sees an edited root
file. Cold starts with an empty parse cache; warm reuses one
`CompileSession`. Cold and warm alternate rep by rep so machine load hits
both alike. Two runs, back to back, at the Task 5 commit:

| fixture | cold check | warm check | cold object | warm object |
|---|---|---|---|---|
| hello | 10.04 / 2.78 | 10.64 / 2.97 | 13.01 / 4.81 | 12.69 / 4.62 |
| medium | 13.52 / 5.02 | 13.46 / 5.05 | 25.61 / 17.23 | 25.64 / 16.90 |
| stdlib_heavy | 55.32 / 49.63 | 45.02 / 39.21 | 131.10 / 114.31 | 114.71 / 104.79 |

"object" is compile-to-object with the Cranelift backend (no link).

- The session only saves the lexing and parsing of unchanged imported
  modules, so files without imports (`hello`, `medium`) gain nothing. On
  `stdlib_heavy` warm `check` is 19-21% faster.
- Warm `check` meets the target on every fixture (under 50 ms).
- Warm compile-to-object meets it on `hello` and `medium`. On
  `stdlib_heavy` it is 105-115 ms, just over. A warm stage breakdown
  (`KRYOS_TIME_STAGES=1`) shows where: codegen ~51 ms, resolve ~27 ms,
  mir ~13 ms, types ~5.5 ms, verify_own ~3 ms.
- What warm resolve still costs: reading and hashing every module to
  validate the cache (~2 ms), cloning cached ASTs (~3.4 ms), the
  user-module scan of the import graph (~5 ms), and import resolution
  itself (renames, selection closure, canonical paths; ~12 ms).
- The remaining large cost is codegen of the whole program on every
  compile. That is the work the per-function MIR cache in the v1.5 plan
  aimed at. It was deferred at P6 and is done in P6b, below.

## Warm session with lowering and codegen reuse (v1.5 P6b)

P6b adds three kinds of reuse inside a `CompileSession`:

- **Lowering replay.** Declarations are lowered in a fixed order (imported
  modules first, the root file last). A warm compile replays the lowered
  output of the longest unchanged prefix of that order, restoring the
  lowering state exactly as a cold compile would leave it. Any difference
  in the registration state or in the source spans of a file the prefix
  read ends the prefix: from there on, everything is lowered fresh.
- **Per-function machine code.** Each function's Cranelift output is
  cached under a SHA-256 of its final IR and the target ISA, and reused
  only when that key matches exactly.
- **One read per module per compile.** The import passes used to read and
  parse every imported module up to three times per compile. Now each
  module is read once (this applies to cold compiles too).

Warm output must equal cold output: the same MIR, diagnostics, ownership
and capability results, and byte-identical objects.
`tests/warm_corpus_gate.sh` checks this. It compiles every corpus file cold
and warm, with Cranelift's cache self-check on, and compares the results.
That gate also found and fixed four sources of cold nondeterminism
(declaration order of drop helpers, borrow-slot order, the tie-break
between suggestions, and the start node of struct-cycle detection). They
had made two cold builds of one file differ.

The new fixture `tests/bench/edit_to_run/multi_file/` has a root file plus
six user modules (`geom`, `text`, `stats`, `store`, `parse`, `report`;
`report` imports two of its siblings) and five stdlib modules (`string`,
`iter`, `option`, `result`, `json`). The bench appends a comment to the
root file before every compile, as for the single-file fixtures.

In-process medians of 21 reps (ms), cold and warm alternating rep by rep.
The two runs were back to back at commit 3e358ee6, shown as
`run 1 / run 2`:

| fixture | cold check | warm check | cold object | warm object |
|---|---|---|---|---|
| hello | 11.63 / 3.53 | 11.53 / 3.40 | 13.73 / 4.74 | 13.69 / 5.12 |
| medium | 15.83 / 6.07 | 15.82 / 5.82 | 26.74 / 18.70 | 21.82 / 11.87 |
| stdlib_heavy | 44.31 / 42.84 | 34.28 / 34.87 | 120.53 / 116.58 | 63.94 / 56.83 |
| multi_file | 68.15 / 59.29 | 55.50 / 47.63 | 157.45 / 146.04 | 81.98 / 72.37 |

Reuse counters over all 22 compiles of each fixture's object phase (from
the bench's `warm_bench:` line):

| fixture | functions reused / compiled | declarations replayed / lowered |
|---|---|---|
| hello | 21 / 1 | 0 / 22 |
| medium | 189 / 9 | 0 / 198 |
| stdlib_heavy | 1050 / 50 | 920 / 246 |
| multi_file | 1596 / 76 | 1500 / 304 |

The first compile fills the caches, which is where every "compiled"
function comes from. After that every warm compile reuses all of its
functions' machine code. The lowering counters fit exactly one pattern.
In 20 of the 21 timed warm compiles, every declaration except the root
file's 7 is replayed: the root is lowered last, so an edit to it never
stops the replay of the modules before it. In the remaining warm compile
nothing is replayed. That works out to 53 declarations per compile for
`stdlib_heavy` and 82 for `multi_file`. The cause of the one full miss is
not pinned down yet. A miss lowers from scratch, so it costs time but
cannot change the output. `hello` and `medium` have no imports, so
nothing comes before the root and nothing is replayed.

A warm stage breakdown of `multi_file` (`KRYOS_TIME_STAGES=1`, 9 reps,
medians, ms):

| | resolve | types | capabilities | mir | verify_own | codegen |
|---|---:|---:|---:|---:|---:|---:|
| cold | 47.83 | 7.30 | 2.38 | 18.06 | 3.36 | 66.64 |
| warm | 35.44 | 7.35 | 2.33 | 10.86 | 3.67 | 10.54 |

- **Warm compile-to-object now meets the target on every fixture**:
  57-64 ms for `stdlib_heavy`, down from 105-115 ms at P6, and 72-82 ms
  for `multi_file`, against 146-157 ms cold. A single 21-rep re-run at
  b9862f95 (after the per-thread registry fix and the dependency bumps)
  gave warm object 43.28 ms for `stdlib_heavy` and 52.33 ms for
  `multi_file` (cold 79.66 / 106.56 ms), with the same reuse counters as
  the table above. Machine load differs between runs, so read this as
  "still under target", not as a speed-up.
- Codegen falls from 67 ms to 11 ms warm. What remains is building the
  Cranelift module, hashing each function's IR for its cache key, and
  emitting the object.
- `resolve` is now the largest warm stage. It still re-runs
  import resolution (renames, the selection closure, canonical paths), the
  user-module scan for the raw-memory and reserved-name gates, and the
  builtin-shadow isolation over the merged declarations. None of that is
  cached. A resolve cache would have to reproduce stdlib-trust marking (the
  stdlib's right to touch `@opaque` handle fields) exactly. The target was
  met without one, so there is none.
  `tests/resolve_reuse.rs` pins that trust marking is the same warm as cold,
  across edits that add and remove a forged `@opaque` field access in both
  the root file and a user module.
- `types`, `capabilities` and `verify_own` run in full on every compile,
  warm or not: every check sees the whole program each time.
- On `hello` and `medium` warm and cold are within noise (no imports to
  reuse). `medium`'s warm object is faster because its functions' machine
  code is reused.
- Run 1 is slower than run 2 across the board: the machine was thermally
  throttled during run 1 (the guardian cut CPU boost at 96 C). The
  cold-vs-warm ratio holds in both runs.
