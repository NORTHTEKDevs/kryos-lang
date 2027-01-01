# Kryos CLI command reference

Every `kryos` subcommand at a glance. For full options, run `kryos <command> --help`.

## Build & run

| Command | Purpose | Example |
| --- | --- | --- |
| `kryos run <file>` | JIT-compile (Cranelift) + execute | `kryos run hello.kry` |
| `kryos run <file> --time` | Run with compile/exec/total timing | `kryos run hello.kry --time` |
| `kryos build <file>` | AOT compile to a native binary (Cranelift) | `kryos build hello.kry` |
| `kryos build <file> --release` | AOT compile with LLVM optimization | `kryos build hello.kry --release` |
| `kryos build <file> --backend wasm` | AOT compile to WebAssembly | `kryos build hello.kry --backend wasm` |
| `kryos build <file> -g` | Include debug info (DWARF / PDB) | `kryos build hello.kry -g` |
| `kryos eval "<expr>"` | One-liner: wraps expression in `fn main()` | `kryos eval 'println(to_string(42))'` |

## Type-check & format

| Command | Purpose |
| --- | --- |
| `kryos check [path]` | Fast type-check without codegen |
| `kryos check [path] --watch` | Re-type-check on every save (mtime poll) |
| `kryos check [path] --verify` | Also prove `@requires` / `@ensures` / `@invariant` with Z3 (`KRYOS_Z3` or `z3` on PATH); refuted is E0560 + exit 1, unknown is W0560. `--verify-timeout=MS` (default 5000), `--verify-json` for one JSON array. See `docs/21-contracts.md` |
| `kryos fmt [files]` | Format source in-place (or `--check` for CI) |
| `kryos lint [path]` | AST-driven lints (L001 large-fn, L003 magic numbers, L005 shadow, L006 todo) |
| `kryos audit [path]` | Capability inventory + extern blocks + 13 secret-pattern scan |

## Tests, benches, profiling

| Command | Purpose |
| --- | --- |
| `kryos test [filter]` | Discover + run `@test` functions; supports `--exact`, `--list`, `--format=json` |
| `kryos bench [filter]` | Run `@bench` functions; reports min/median/mean/p95/max |
| `kryos coverage` | Run tests with profile mode on; reports covered / uncovered functions |
| `kryos profile <file>` | Run with call-count profiling; top-20 hot-list at exit |
| `kryos trace <file>` | Run with depth-indented function entry/exit logging on stderr |

## Project lifecycle

| Command | Purpose | Templates |
| --- | --- | --- |
| `kryos new <name> [--template]` | Create a fresh project from a template | `cli`, `http`, `lib`, `agent` |
| `kryos pkg init [name]` | Add a `kryos.toml` to the current dir | |
| `kryos pkg add <spec>` | Add a dependency | |
| `kryos pkg remove <name>` | Remove a dependency | |
| `kryos pkg list-local [--root]` | List first-party packages discovered on disk | |
| `kryos pkg install` | Resolve + fetch all dependencies | |
| `kryos pkg search <query>` | Search the registry | |
| `kryos pkg publish` | Package and publish to the registry | |
| `kryos tree [--transitive]` | Print the dependency tree | |
| `kryos clean [--dry-run]` | Remove `target/`, root-level build artifacts, lock files | |

## Editor + docs

| Command | Purpose |
| --- | --- |
| `kryos lsp` | Start the language server on stdin/stdout (point your editor at it) |
| `kryos doc [files]` | Generate markdown or HTML docs from `///` comments |
| `kryos doc-serve [files]` | Generate HTML docs and serve them on http://127.0.0.1:8088 (separate top-level command, NOT `kryos doc serve`) |
| `kryos explain <Exxx>` | rustc-style long-form explanation for any diagnostic code |
| `kryos bindgen <header.h>` | Generate Kryos `extern` declarations from a C header |
| `kryos repl [--allow <caps>]` | Interactive REPL with persistent `~/.kryos_history`. Capability-checked: a session starts with none; `--allow fs:read,...` or `:allow <cap>` grants, `:caps` shows the grant |

## Diagnostics

| Command | Purpose |
| --- | --- |
| `kryos doctor [--verbose]` | Diagnose toolchain installation (linker, rt-libs, env, optional tools) |
| `kryos watch <file> [--interval=N] [--run=run|check]` | Mtime-poll watch + auto-rerun when the file or any module it imports changes; checks in the default (`inferred`) capability mode; a program's non-zero exit is reported, not fatal |
| `kryos version` | Detailed version + build info |
| `kryos manifest --caps [--inferred] [path]` | Per-function capability manifest (`kryos-manifest-v1` JSON, or `--format pretty`). `--inferred` type-checks and capability-checks each file and lists every function and impl method with the capabilities the checker infers, unannotated ones included (a file that does not check, or fails the inferred capability check, is an error); diff two with `ecosystem/kryos-capdiff`, which exits 1 when authority is added. With `--inferred` each function also lists its `sinks` (gated call sites and raw pointer casts: callee, `requires`, literal first `arg`, the text of all arguments `arg_expr` unless that literal is the only one, `line`, `col`; calls outside every declaration under `<module>`) and the file a `public` map of `pub` signatures. `--deny cap,..` exits 1 if any function holds one |
| `kryos manifest-diff BASE HEAD [--format markdown\|json]` | Semantic diff of two manifests for a PR comment: changed capabilities, new, removed or changed sinks, and changed public signatures. Exits 1 if a function widened, a new function holds capabilities, a function gained a sink, a sink's dynamic argument changed, or a call now requires more authority. Exits 2 on bad input, including an `--inferred` manifest compared with a plain one. Signature changes are reported only |

## Machine-readable diagnostics

`kryos check`, `kryos build` and `kryos run` take `--message-format=json` (or
`--json`). Diagnostics are then printed to **stdout**, one JSON object per line,
followed by one summary line; nothing else on stdout comes before the summary.
The exit code is unchanged (`1` when compilation fails; for `run`, the
program's own exit code). `kryos run` prints its summary before the program
starts, so the program's stdout follows it. Under `build --emit-mir` /
`--emit-llvm` the emitted text follows the summary. Without the flag the human
output on stderr is unchanged. An unknown format exits `2`.

Schema version 1. A diagnostic line:

```json
{"type":"diagnostic","schema":1,"level":"error","code":"E0507",
 "message":"call to `helper` requires capabilities [fs:read] not granted to caller",
 "rule":"capability propagation violation","explain":"kryos explain E0507",
 "span":{"file":"app.kry","line":6,"column":13,"end_line":6,"end_column":21,"byte_start":78,"byte_end":86},
 "labels":[{"span":{...},"message":"callee requires more capabilities","primary":true}],
 "notes":["function `helper` has @capabilities(fs:read) but caller lacks [fs:read]"],
 "inferred_caps":["fs:read"],"missing_caps":["fs:read"],
 "suggested_fixes":[{"message":"add `@capabilities(fs:read)` to the enclosing declaration",
   "span":{"file":"app.kry","line":5,"column":1,"end_line":5,"end_column":1,"byte_start":54,"byte_end":54},
   "replacement":"@capabilities(fs:read) "}]}
```

(Shown wrapped and in a readable key order; each object is one line, keys sorted alphabetically.) The summary line:
`{"type":"summary","schema":1,"success":false,"errors":1,"warnings":0,"shown":1}`.

| Field | Meaning |
| --- | --- |
| `level` | `error`, `warning`, `info` or `help` |
| `code` | The diagnostic code (`E0100`, `W0001`, ...), or `null` |
| `rule` / `explain` | The code's one-line title and the command that prints its long explanation; `null` for a code without an article |
| `span` | The primary location. `line` and `column` are 1-based; columns count bytes, like the human output. `byte_start..byte_end` are byte offsets into the file. `null` when the location cannot be mapped to a file (today: a location inside an imported user module, which the human output does not locate either) |
| `labels` | Every labelled location, with its message and whether it is the primary one |
| `inferred_caps` | Capability diagnostics: the full set the enclosing function, method or actor must declare for the error to go away (what it declares now plus `missing_caps`), sorted. Empty otherwise, and empty for a function value of unproven authority |
| `missing_caps` | Capability diagnostics: what the site lacks (`["all"]` for a function value of unproven authority) |
| `suggested_fixes` | Each fix has a `message`. With a `span` and a `replacement` it is a mechanical edit: replace bytes `byte_start..byte_end` with `replacement` (an empty range inserts). A capability fix inserts `@capabilities(..)` before the declaration (before `pub` / `async`) or rewrites its existing annotation; a `did you mean` note becomes a replacement of the misspelled name only. A fix whose location cannot be mapped has `span` and `replacement` `null` (advice) |
| `shown` (summary) | Diagnostic lines printed (at most 100); `errors` and `warnings` count all of them |

A fix declares authority; it never removes a check. Review a capability fix
before applying it: it widens what the function may do. There is no edit for a
function value of unproven authority (never one that declares `all`), for a
site whose function already declares what is missing (inside `deny!(..)`),
or for a trait default method (it takes no annotation). Each fix is computed
for its own diagnostic: apply one, then re-check, rather than applying several
fixes for the same declaration at once.

A command that fails before compiling (missing file, no `kryos.toml`) still
ends the stream: one diagnostic with `code` and `span` `null`, then the
summary.

## v3.x release notes

The full per-release detail lives in [`CHANGELOG.md`](../CHANGELOG.md). The highlights:

| Tag | Theme |
| --- | --- |
| v3.0 | Production hardening - 34/34 LLVM↔Cranelift parity, GPG-attested releases, tier-1 macOS-14 + Windows |
| v3.1 | LSP depth - document symbols, references, rename, signature help, inlay hints, code actions, semantic tokens |
| v3.2 | Stdlib breadth - datetime full UTC math + RFC3339, re find/capture/replace, base64 (new), uuid v4 (new) |
| v3.3 | Learn-Kryos - 4 cookbook recipes, common-errors reference, cheatsheet |
| v3.4 | `kryos bench` + `@bench` attribute |
| v3.5 | `kryos lint` (4 lints) + `kryos audit` (capability + extern + 13 secret patterns) |
| v3.6 | `kryos new` scaffolder with 4 templates |
| v3.7 | `kryos trace` execution tracing |
| v3.8 | Perf - 0-alloc TraceFrame, ~13.3ns/fn-call median |
| v3.9 | `kryos watch` + `kryos clean` + REPL persistent history |
| v3.10 | 5 first-party packages under `packages/` + `kryos pkg list-local` |
| v3.11 | `kryos profile` + 3 showcase examples |
| v3.12 | `kryos doctor` + `kryos tree` + LSP `codeAction` |
| v3.13 | `where`-clauses on functions + `kryos coverage` |
| v3.14 | LSP semantic tokens + `kryos run --time` |
| v3.15 | `kryos doc-serve` + LSP member-access completion |
| v3.16 | `kryos check --watch` + `kryos eval` |
| v3.17 | This command reference + polish |

## Cookbook & learning path

- [docs/learn/README.md](./learn/README.md) - the 30-minute tour
- [docs/learn/cookbook/](./learn/cookbook) - 10 task-oriented recipes
- [docs/learn/common-errors.md](./learn/common-errors.md) - top-20 errors and fixes
- [docs/learn/cheatsheet.md](./learn/cheatsheet.md) - syntax at a glance
- [docs/19-language-reference.md](./19-language-reference.md) - the spec
