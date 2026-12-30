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
