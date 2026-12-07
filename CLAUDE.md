# CLAUDE.md

This is the lean core. The complete, verified gotcha encyclopedia -- full histories, root causes, commit hashes, resolved-bug narratives, and every edge case -- lives at `docs/claude/FULL-REFERENCE.md`. Grep it by topic (closures, strings/UTF-8, FFI/extern, AOT vs JIT divergence, memory/ARC, generics, `dyn Trait`, capabilities) **before** fighting any weird behavior. Record new findings THERE, not here.

## What Kryos is

A capability-safe, ownership-aware systems language with two backends:

- **Cranelift** (`kryos run`) - debug JIT, fast compile, no external linker
- **LLVM** (`kryos build --release`) - release AOT, full optimization, links via `cc`/`clang`/`link.exe`

Targets Linux x86_64, Windows x86_64 MSVC, macOS x86_64/aarch64, and `wasm32-unknown-unknown` (JS host contract - browser or `node tools/wasm-host/run.mjs`; WASI is not supported). The same `.kry` source runs on every target - the only platform-conditional code you should write is filesystem-path handling.

## Hard rules (these cause compile errors)

1. **No semicolons.** Line breaks terminate statements. To wrap a long expression, end the line with `(`, `[`, `{`, `,`, or a binary operator. **The converse trap: a NEW line that STARTS with `-`, `(`, or `[` CONTINUES the previous expression** (JS-ASI-class grammar): `let a = 5` followed by a line `-1` parses as `let a = 5 - 1` (a is 4, silently); `println("hi")` followed by `(x, y)` parses as a call continuation; and `let x = arr` followed by `[0]` parses as `let x = arr[0]` (indexing). Never begin a statement line with unary `-`, a parenthesized expression, or a `[`-literal - bind it (`let n = -1`) or restructure. As of LEDGER item 9's W0001 diagnostic (extended to `-`/`[`/`(` in the W0001-extension wave), the `||`, `-`, `[`, and `(` cases are no longer fully silent: `kryos check`/`run`/`build` now warn (not error -- the merge still happens, unchanged, for backward compat) when a fresh `||`/`-`/`[`/`(` right after a newline is the FIRST occurrence of that token while building an expression (the dangerous shape); an established multi-line chain (the SAME token already appeared earlier in the same statement, e.g. an `is_digit`-style `||` predicate, `matrix[0]` then `[1]`, or an operator-TRAILING `a -` / `b` subtraction chain) does not warn. `kryos fmt` refuses to format (skips, leaves the file untouched) any file carrying a live W0001 rather than silently baking the merged reading into clean, warning-free source. A newline-led `+`, `*` or single `|` also warns W0001, but only when it sits at the SAME indent as (or left of) the first line of the statement it would continue - an indented bit-packing or concat chain (a real corpus sweep found these are common and legitimate) stays silent. `&` (same unary-vs-infix grammar collision) still has no diagnostic at all. **This list is not exhaustive: the parser has NO newline-awareness at all** (verified by reading `kryos-parser`/`kryos-lexer` - tokens carry only byte-offset spans, no line numbers, and the Pratt expression loop keeps consuming any token with infix binding power regardless of a line break). ANY line that starts with a token usable as a binary operator continues the previous statement, silently, with zero diagnostic when the types happen to align. This bites the **closure literal opener `||` and `|`** in particular, since they double as the empty-/single-param closure prefix AND as boolean-or / bitwise-or infix operators: `let ready: bool = check_a()` followed on the next line by `|| check_b()` parses as `check_a() || check_b()` (one boolean-or expression, not two statements) - if both sides are `bool`, this compiles clean and runs, silently short-circuiting/dropping the second statement instead of defining a closure (see gotcha #11's mutated-capture note for the closure-specific fallout; a bare leading `+` continues the same way, since Kryos has no unary `+`). Workaround: never let a fresh statement's first token be one of `-`, `(`, `[`, `|`, `||`, or (by the same mechanism) any other binary-operator token; assign a closure literal via its OWN `let name = || ...` (a fresh expression position, nothing to merge with) rather than leaving it as a bare tail/standalone statement.
2. **Block comments `/* ... */` work and nest.** Line comments are `//`, doc comments `///`. (The self-host compiler source under `compiler/self-host/` avoids block comments by convention, but the language supports them.)
3. **No `null` / `nil` keyword.** Use `Option<T>` from `std::option` for nullable values.
4. **String interpolation works in EVERY string literal:** `"hello {name}"` (delimiter is `{ }`, NOT `${ }`). Unlike Python/Rust where only an `f"..."`/`format!` string interpolates, **ALL Kryos strings interpolate**, so a bare `{` in any string opens an interpolation. To put a **literal brace** in a string you MUST double it (`{{`, `}}`) or backslash-escape it (`\{`, `\}`). This bites JSON, code-gen, and set notation: `"{\"a\":1}"` FAILS to parse (the `{` opens an interpolation) - write `"{{\"a\":1}}"`, or build the string with `+` (`"{" + "\"a\":1" + "}"`). `+` concatenation also works generally; cast numerics with `to_string(x)` when concatenating. **An interpolation cannot START with a string literal directly** (`"{"lit" + x}"` fails): the lexer reads `{"` as a literal brace before a closing quote - a deliberate ambiguity guard (it protects `"{"` and `["{", "}"]` from silent cross-element corruption). Put a space after the brace (`"{ "lit" + x}"`) or bind the string to a variable first.
5. **`let` is immutable, `let mut` is mutable.** Same as Rust.
6. **Type annotations are optional on top-level `let`, and on function params whose type the body pins down by use** (`let count = 5` is an `i64`; `fn add(a, b) -> i64 { return a + b }` and `len(s)`, indexing or conditions on a param all infer). A param used for field or method access needs its annotation (`fn getx(p) -> i64 { return p.x }` is E0110 `cannot access field x on type ?T`; write `p: P`). A top-level `let` initialised with a struct literal must come after the `struct` declaration, annotated or not. Annotating is still the house style for readability. A function that returns a value does need its `-> T` return type (without it the body is rejected as `void`). Local `let` inside a function infers too.
7. **Functions return the last expression** only if there's no trailing newline after it. Prefer explicit `return`.
8. **Top-level `let mut` cannot call functions** that touch the FFI surface directly (use `env_get`, `args`, etc. which are builtins - see "Builtins available everywhere" below). Move complex initialization into `main()`.

## Minimal program

```kryos
fn main() {
    let name: str = "World"
    println("Hello, " + name + "!")
}
```

Compile and run:

```bash
kryos run hello.kry              # Cranelift JIT, no binary produced
kryos build --release hello.kry  # LLVM AOT, produces ./hello (or hello.exe on Windows)
kryos build --release -g hello.kry -o hello  # with debug info (.pdb on Windows, DWARF elsewhere)
```

## Types

| Type        | Notes                                                              |
| ----------- | ------------------------------------------------------------------ |
| `i64`       | Default integer. Overflow wraps modulo 2^64 on both backends.      |
| `f64`       | Default float. IEEE 754.                                           |
| `bool`      | `true` / `false`. No truthy coercion.                              |
| `str`       | UTF-8 owned string. `+` concatenates. `len(s)` returns byte count. |
| `[T]`       | Owned dynamic array. `len`, `push`, `pop`, `arr[i]`.                |
| `map<K, V>` | Hash map. `m[k]`, `m[k] = v`, `contains(m, k)`.                    |
| `(A, B, C)` | Tuple.                                                              |
| `Option<T>` | From `std::option`. `Some(x)` / `None()`.                          |
| `Result<T, E>` | From `std::result`. `Ok(x)` / `Err(e)`.                          |
| `*T`        | Raw pointer. Only inside `unsafe` or `extern` blocks.               |

Casting uses `as`: `let x: f64 = (n as f64)`. Booleans cast to integers as `0`/`1`. Strings to numbers go through `parse_int` / `parse_float`.

## Functions

```kryos
fn add(a: i64, b: i64) -> i64 {
    return a + b
}

/// Doc comment. Picked up by `kryos doc`.
fn greet(name: str) -> str {
    return "Hello, " + name
}

fn no_return() {       // unit return is implicit
    println("side effect")
}
```

## Control flow

<!-- docs-example: skip -->
```kryos
if x > 0 {
    println("positive")
} elif x == 0 {       // note: `elif`, not `else if`
    println("zero")
} else {
    println("negative")
}

while i < 10 {
    i = i + 1
}

for x in arr {        // iterates over [T]
    println(to_string(x))
}

loop {                // infinite, break to exit (desugars to `while true`)
    if done() { break }
}

match v {
    Some(x) => println("got " + to_string(x)),
    None()  => println("nothing"),
}
```

## Value semantics (ARC-backed - reuse-after-pass is safe)

`str`, `[T]`, `map<K, V>`, and structs/enums are reference-counted heap handles; primitives (`i64`, `f64`, `bool`) are `Copy`. Passing a value to a function **shares** the underlying data (a cheap refcount bump), so **reusing the original variable afterward is safe and allowed** - there is no destructive move, and you do **not** need `.clone()` to keep using a value after passing it:

```kryos
fn main() {
    let s: str = "hello"
    consume(s)
    println(s)   // OK — `s` is still valid; the data is shared, not consumed
}

fn consume(x: str) {
    println(x)
}
```

## Error handling

Kryos uses `Result<T, E>` plus `throw` for unrecoverable failures.

```kryos
use std::result::{Result, Ok, Err}

fn divide(a: i64, b: i64) -> Result<i64, str> {
    if b == 0 {
        return Err("division by zero")
    }
    return Ok(a / b)
}

fn main() {
    match divide(10, 2) {
        Ok(v)  => println("result: " + to_string(v)),
        Err(e) => println("error: " + e),
    }
}
```

`throw "message"` raises an exception that unwinds to the nearest enclosing `try`/`catch`. The thrown value is stringified at the throw site, so the catch variable is always a `str`. If nothing catches it, the program prints `kryos: uncaught exception: <msg>` to stderr and exits with code 101 (both backends).

## Capabilities (Kryos's defining feature)

Every function has a capability set inferred from the builtins it calls. If your function calls `file_write`, it needs `fs:write`. If you `spawn`/`exec` a process **or read the environment** (`env_get`/`env_set` - reading env can exfiltrate secrets), you need `process`. Network needs `net:http` / `net:tcp`. `crypto` for `sha256`/`hmac`. `exit`/`abort`, clock reads, and `sleep` are ambient (not gated). The compiler tracks these through the call graph.

Three enforcement modes, via `--capabilities-mode=<mode>` or `[capabilities] mode` in `kryos.toml`:
- **`inferred`** (THE DEFAULT for `kryos run`, `check`, and `build`): deny-by-default at the boundary. Declare `@capabilities(...)` on `main` (and any `pub` fn); interior helpers are inferred. An unannotated `main` that transitively uses a gated builtin is rejected - the error names the exact set to add.
- **`strict`** (`--strict-capabilities`): every function must declare its own caps.
- **`permissive`**: only annotated functions are checked. Opt in per-invocation with `--capabilities-mode=permissive` (works on `run` too) for scratch files.

When writing Kryos for a `kryos new` project, put `@capabilities(...)` on `main` listing what the program needs; leave helpers unannotated. See `docs/10-capabilities.md` for the full model.

**Extern calls are capability-gated too (E0506):** calling a function declared in an `extern { }` block requires the capability of what the native does when the name is `kryos_*` (`kryos_env_get` needs `process`, `kryos_db_*` needs `db`, `kryos_tls_connect` needs `net:tcp`, `kryos_file_open` needs `fs:write` unless its mode argument is the literal `0`, which needs `fs:read`, and the `kryos_ffi_*` / `kryos_ptr_*` / raw-allocator natives need `ffi`), and `ffi` for any other extern name (C libraries) - including a `kryos_*` name that `kryos-capabilities/src/native_symbols.rs` does not classify: that table fails closed, and `kryos-capabilities/tests/native_symbols.rs` fails if a symbol the runtime exports is missing from it. Declaring the extern is free; calling it demands authority. The `kryos_ffi_*` natives and every `std::ffi` export need `ffi` in every mode, permissive included.

### Sub-capabilities (least-privilege)

Capabilities come in coarse families and finer **sub-capabilities** written `family:scope`:

- `net:http` (HTTP[S] clients/servers) and `net:tcp` (raw TCP/TLS/unix sockets) under coarse `net`.
- `fs:read` (read/stat) and `fs:write` (write/create/mutate) under coarse `io`/`fs` (both spellings mean the same coarse filesystem cap; `io` is the legacy name).

**Coarse grants all its sub-caps** (back-compat): a function declaring `@capabilities(net)` may call `http_get` (needs `net:http`) and `tcp_connect` (needs `net:tcp`); `@capabilities(io)` may call both `file_read` and `file_write`; `all` grants everything. The reverse does NOT hold: a function declaring only `@capabilities(fs:read)` that calls `file_write` is **rejected** under `--strict-capabilities` (`error[E0505]: builtin \`file_write\` requires \`fs:write\` capability`) - declare `fs:write` (or coarse `io`) instead. Likewise `net:http` does not grant `net:tcp`. Declaring the precise sub-cap is the least-privilege default; declaring the coarse family is the broad escape hatch. Builtin → required cap: `file_read`/`list_dir`/`path_exists` → `fs:read`; `file_write`/`create_dir`/`remove_file` → `fs:write`; `http_get`/`http_post`/`http2_*` → `net:http`; `tcp_*`/`tls_*`/`uds_*` → `net:tcp`. NOTE: `file_read`/`file_write`/`env_get` and the raw `tcp_*`/`tls_*`/`uds_*` functions are true global builtins (no import; `use std::net::{tcp_listen}` is an error -- std::net does not export them, it wraps them in `TcpListener`/`TcpStream`). The higher-level HTTP helpers (`http_get`, `http_post`, ...) live in `std::net` and are imported: `use std::net::{http_get}`. The cap a function requires is the same whether or not you import it.

## Builtins available everywhere

You do not need to `use` these - they're in the global namespace:

| Builtin                             | Purpose                                        |
| ------------------------------------ | ----------------------------------------------- |
| `println(s: str)` / `print(s: str)` | Stdout. `println` adds `\n`.                   |
| `len(x)`                            | Length of str / array / map.                   |
| `to_string(x)`                      | Convert i64/f64/bool to str.                   |
| `parse_int(s) -> i64`               | Parse integer.                                 |
| `parse_float(s) -> f64`             | Parse float.                                   |
| `args() -> [str]`                   | Command-line arguments.                        |
| `env_get(key: str) -> str`          | Environment variable (`""` if unset).          |
| `file_read(path: str) -> str`       | Read entire file as UTF-8. PANICS if missing/unreadable - probe with `file_exists` or use `std::fs::read_file` (throws). |
| `file_write(path, content)`         | Write file (creates missing parent dirs); `0` ok, `-1` error. |
| `file_exists(path) -> i64`          | `1` if exists, `0` otherwise.                  |
| `create_dir(path)`                  | Create directory (idempotent).                 |
| `push(arr, item) -> [T]`            | Append in place, return the array handle. See the aliasing note below -- always write `arr = push(arr, item)`. |
| `sort(arr)` / `reverse(arr)`        | Sort / reverse an array IN PLACE (void). Array-only; write `sort(arr)` as a statement, NOT `arr = sort(arr)`. For a string use `std::string::reverse(s)`. |
| `substr(s, start, end) -> str`      | Byte-indexed substring.                        |
| `char_code(s) -> i64`               | First Unicode CODEPOINT of `s` as an integer (`char_code("é")` = 233, not the byte 195). Inverse of `char_from`. |
| `byte_at(s, i) -> i64`              | CODEPOINT of the i-th CHARACTER (not the i-th raw UTF-8 byte): `byte_at("é", 0)` = 233. For latin-1 byte buffers (codepoints 0-255, per gotcha #22) codepoint == byte. A byte that is not part of valid UTF-8 is read raw (0-255) as its own unit instead of poisoning every index to -1; out of range is -1. For strict byte offsets use `char_code(substr(s, i, i + 1))`. |
| `contains(haystack, needle)`        | Substring search.                              |
| `sqrt`, `pow`, `sin`, `cos`         | Math (also in `std::math`).                    |
| `xs.len()`, `s.trim()`, `xs.push(v)` | `len`, `push`, `pop`, `contains`, `starts_with`, `ends_with`, `trim`, `to_upper`, `to_lower`, `replace`, `split`, `join`, `substr`, `sort`, `reverse`, `abs` and `to_string` also work as METHODS of a builtin receiver (`str`, `[T]`, `map`, a number): `x.f(a)` is `f(x, a)`. See the method-spelling gotcha under #22. |

## Standard library

Imported with `use std::<module>::{symbol1, symbol2}`. The stdlib ships 66 `.kry` modules. Commonly used ones:

`agent`, `agent_bridge`, `backoff`, `bloom`, `bytes`, `chan`, `circuit`, `collections`, `cost`, `crypto`, `csv`, `datetime`, `db`, `deque`, `diff_ops`, `duration`, `ffi`, `fmt`, `fs`, `fuzzy`, `hash`, `heap`, `histogram`, `http`, `interval`, `io`, `iter`, `json`, `jwt`, `llm`, `log`, `lru`, `math`, `mathx`, `matrix`, `net`, `numfmt`, `option`, `os`, `path`, `pathext`, `probable`, `process`, `queue`, `random`, `ratelimit`, `re`, `result`, `semaphore`, `semver`, `set`, `slice_ops`, `smtp`, `stack`, `stat`, `stream`, `strext`, `string`, `sync`, `tensor`, `term`, `test`, `tracked`, `trie`, `utf8`, `wasm`.

> **Import namespace gotcha:** imports share ONE flat namespace and there is **no import aliasing** (`use m::{parse as p}` is a parse error). Two modules exporting the same name (`std::csv::parse` vs `std::json::parse`) cannot both be imported; the compiler errors at the import, and a module-qualified call (`json::parse(..)`) is only sugar for the flat name -- the compiler validates it against the import's ORIGIN and errors if it came from a different module. Resolve collisions by importing disjoint names selectively. (The resolver ALSO pulls every STRUCT of an imported module regardless of the selective list, so two modules DEFINING a same-named struct collide even when your imports are disjoint -- `std::chan`'s concurrency types are prefixed `ChanWaitGroup`/`ChanOnce` for exactly this reason, so chan + sync co-import cleanly; type-reachability import is backlogged.) **Actors are constructed with `Name()`** (state is private, zero-initialized) -- the struct-literal form `Name { field: v }` is rejected. **`json_object(keys: [str], values: [JsonValue])` takes two arrays**, not zero args.

## Cross-platform path handling

Windows accepts forward slashes in paths, so you can write `dir + "/file.txt"` on both platforms. For canonical Windows-style paths, detect platform via `env_get("WINDIR")` (non-empty on Windows only) and pick `\\` vs `/`.

For temp directories:

```kryos
fn temp_dir() -> str {
    let t: str = env_get("TEMP")
    if len(t) > 0 { return t }
    let t2: str = env_get("TMP")
    if len(t2) > 0 { return t2 }
    let t3: str = env_get("TMPDIR")
    if len(t3) > 0 { return t3 }
    return "/tmp"
}
```

`examples/showcase/kvdb.kry` and `examples/showcase/ssg.kry` use this pattern.

## Project structure

A Kryos project is a directory with `kryos.toml`:

```toml
[package]
name = "myproject"
version = "0.1.0"

[dependencies]
http-router = "1.0"
```

Source lives in `src/`. Entry point is `src/main.kry`. Run with `kryos run` (from the project root) or `kryos build --release`.

Package registry: `NORTHTEKDevs/kryos-registry` on GitHub. **`kryos pkg install`/`add` now verifies a real content checksum before trusting a package (fixed; LEDGER item 1b CLOSED).** `kryos pkg install` still fetches a dependency by `git clone --depth 1` of the registry's current default-branch HEAD and copies out `packages/<name>/<version>/` -- it does not download a `.tar.gz` tarball -- but it now computes a canonical `sha256:<hex>` hash over that fetched directory's actual `kryos.toml` + `src/**.kry` (+ `stdlib/**.kry`) content, in deterministic sorted-path order (`kryos-package/src/registry.rs::content_checksum`), and compares it against the checksum recorded for that exact version in the registry index. A mismatch OR a missing checksum is rejected and the offending cache entry is deleted -- this verification runs on every install, including a cache hit, so a package mutated on disk after a previous install can never be silently reused. `kryos.lock` now records the verified checksum (previously always `None`). `pkg add` still writes a wildcard version constraint (`name = "*"`) into `kryos.toml` by default, so pinning a specific version still depends on committing `kryos.lock` -- but the CONTENT behind whatever version is locked is now cryptographically checked on every install, closing the "compromised/force-pushed registry silently changes an already-published version" hole. `kryos pkg info`/`show` still displays the checksum for humans. `copy_dir_all` also now refuses any symlink entry while copying a fetched package (defense against a malicious commit using a symlink to pull unrelated files into the local cache). See `tools/loop/LEDGER.md` item 1b (CLOSED table) for the live repro, fix, and evidence.

**`kryos pkg install` now PINS to a committed `kryos.lock` instead of silently re-resolving it (fixed; LEDGER item 12 CLOSED).** If `kryos.lock` exists and already covers every dependency in `kryos.toml` (name present, and for a `Remote` dep its locked version still satisfies the manifest's requirement), `install` fetches EXACTLY what the lock says, checksum-verifies it, and does not touch the registry index or rewrite the lock at all -- matching `npm ci` / `cargo install --locked` semantics. A newly added manifest dependency the lock doesn't cover yet still triggers a fresh resolve for the whole graph (so `kryos pkg add` + `install` stays usable without a separate `update` step first), but any package that WAS already locked and drifts as a side effect of that resolve is reported with an explicit `warning: ... drifted from the committed kryos.lock` line rather than silently overwritten. `kryos pkg update` remains the explicit, deliberate re-resolve command.

**An explicit `git = "..."` source (or the `kryos pkg add github:org/repo@ver` CLI form) is now actually honored instead of being silently discarded in favor of a by-name registry lookup (fixed; LEDGER item 17 CLOSED).** `install`/`update` now check whether a `Remote` dependency's `source` field is non-empty; if so, they fetch that EXACT source (`kryos_package::fetch::fetch_explicit_source`) instead of ever calling the registry client for that dependency's name -- so a project pinning a private fork or a security-patched mirror under a name that also exists in the public registry gets its OWN declared source, not the official package. There is no registry index behind an explicit source, so there is no pre-published checksum to check the first fetch against -- trust is established on first fetch (the same model a `cargo` git dependency with no `rev` pin uses), and the computed checksum is written into `kryos.lock` so item 12's pinned-install path re-verifies it on every later install instead of re-trusting the source blindly. Fetching an explicit source that is unreachable, private, or simply wrong now fails FAST with a real git error naming the source, instead of a misleading "not found in registry". A live bug found WHILE fixing this and fixed alongside it: a git clone of an inaccessible repo could hang indefinitely waiting on an interactive credential/GUI-askpass prompt this headless tool can never answer -- every `git clone`/`git pull` this crate runs now passes `GIT_TERMINAL_PROMPT=0` plus `-c credential.helper=` plus `-c core.askpass=` together (all three were required; any one alone still hung on this machine) to fail fast instead.

## Tooling

| Command                       | Purpose                                                        |
| ------------------------------ | ---------------------------------------------------------------- |
| `kryos run <file-or-project>` | Compile + execute via Cranelift (AOT + subprocess, not an in-process JIT). |
| `kryos build --release`       | AOT via LLVM. Outputs native binary.                           |
| `kryos build -g`              | Add debug info (DWARF on Unix, CodeView `.pdb` on Windows) AND panic stack traces matching `kryos run`. |
| `kryos check`                 | Type-check, do not codegen. Fast.                              |
| `kryos fmt`                   | Auto-format `.kry` files in place.                             |
| `kryos test`                  | Run `@test` fns (file or `tests/` dir) in-process. Works with stdlib imports and `@capabilities`; failing tests exit 1. LIMITATION: a runtime PANIC (not a failed assert) inside one test aborts the whole run -- panics are process-fatal by design, so remaining tests don't execute. |
| `kryos repl`                  | Interactive shell. Capability-checked: starts with none; `--allow fs:read,...` / `:allow <cap>` grant. |
| `kryos doc`                   | Generate Markdown (stdout) from `///` doc comments; `--html` for HTML. |
| `kryos pkg add <name>`        | Resolve and install a registry package.                        |
| `kryos lsp`                   | Language server (stdio).                                       |
| `kryos explain <code>`        | rustc-style long-form error explanation. e.g. `kryos explain E0300`. 32 codes documented. |
| `kryos dap`                   | Start the source-level debugger (Debug Adapter Protocol, stdio). |
| `kryos audit [path]`          | Audit capability usage, extern surface, and secret patterns.   |
| `kryos bindgen <header.h>`    | Generate Kryos `extern` declarations from a C header.          |

## Common error codes

- `E0101` - unknown type. Did you misspell `i64` / `str` / etc.?
- `E0102` - undefined variable. Likely typo or missing `use` import.
- `E0300` - advisory move diagnostic. ARC-backed values (`str`, `[T]`, `map`, structs) may be reused after being passed; this is a lint, not a hard error, and does not block compilation of reuse-after-pass.
- `E0100` - type mismatch. Expected one type, found another.
- Capability violations use `E0501`-`E0507` (import/missing/attenuation/escalation/builtin/FFI/propagation); unsafe-block misuse is `E0500`. Ownership: moved value `E0300`, uninitialized `E0301`, immutable assign `E0302`, partial move `E0303`, conditional-move warning `W0300`. (`E0382` is a Rust code, not Kryos.) All are explainable via `kryos explain <code>`.

`kryos explain <code>` gives the full version with examples.

## Gotchas Claude needs to know (compressed index)

Full histories, root causes, commit hashes, and resolved-bug narratives for every item below live in `docs/claude/FULL-REFERENCE.md` - grep it by number or topic. This list states only the live rule/workaround, present tense, nothing else. Entries that were purely historical (RESOLVED with no remaining behavioral rule) are omitted here entirely; they still exist in the reference.

1. String interpolation: EVERY string literal interpolates (`"hi {x}"`, braces not `${}`); a literal brace needs `{{`/`}}` or `\{`/`\}` escaping; build JSON/set-notation strings with `+` instead. Map key lookup is `contains(m, k)` for both str- and int-keyed maps.
2. `if let` / `while let` / `let ... else` all work (desugar to `match`); `let ... else`'s pattern must be a refutable enum pattern, and the `else` block's bindings stay in scope after it.
3. Both `elif` and `else if` work (self-host source uses `elif`); a trailing `if`/`elif`/`else` is a block's VALUE, usable as a `let` initializer or a match-arm tail.
4. No `null`/`nil` - use `Option<T>` from `std::option`.
5. Tuple destructuring (`let (a, b) = ..`) and field access (`t.0`) work on both backends, mixed element types included.
6. `arr[i]` accepts any integer index type (i8..u64) on native backends; the experimental `--backend wasm` still needs an explicit `as i64`.
7. `file_write` creates missing parent directories; `append_file` does not (call `create_dir(parent)` first). Both return `0`/`-1` - check the status. `file_size` is `-1` for anything that is not a regular file.
8. Top-level `let mut` may only call pure builtins (`env_get`, `args`); move calls to user functions into `main()`.
9. Glob imports (`use std::os::*`) work and pull in every public symbol.
10. `kryos run` (Cranelift) supports fewer codegen paths than LLVM - if `run` fails but `build --release` works, prefer `build --release`.
11. Closures: `|x| ...` / `|x: i64| ...` only, never `(x) => ..`. A read-only capture is by reference (later outer mutations are visible); a captured var the closure ITSELF mutates is captured by move. A closure STORED in a struct field/array element (escaping) snapshots a heap (`[T]`/`map`/`str`) capture at store time - reassigning the source later does not update it. A self-referential closure built via reassignment (`fact = |n| .. fact(n-1) ..`) captures the OLD value; use a named recursive `fn` instead. Mutating a captured MAP by key, or a nested field reached through a captured array-of-structs, writes through to the outer value - only a whole-binding mutation (`x = ..`, `s.field = ..`, `arr[i] = ..`) isolates.
12. `?` works on both backends for `Result<T, E>`-returning functions.
13. Always annotate `Result<T, E>`/`Option<T>` on signatures - a bare `Result`/`Option` erases the payload to i64, so binding its payload (`match f() { Ok(v) => .. }`, a `?`, a `let (..)`) is `E0110`; `Ok(_)` / `is_ok` style use without binding is fine. A bare `Option`/`Result` value (including what `std::result::ok`/`err`/`collect` return) is treated as `Option<any>`/`Result<any, any>`: it may land in a typed slot only where an `any` may (`Result<i64, i64>` yes; `Option<str>`, `Result<[i64], str>`, `Result<i64, str>` are `E0110` - use the typed constructors `Ok(x)`/`Some(x)`). An actor cannot be a user enum payload or a generic struct field, nor be returned inside a container by a call (`some(A())`, a generic `wrap(A()) -> [T]`, a generic `map<str, T>`): `E0110`. A constructor used directly (`match Ok("v1") { Ok(p) => .. }`, `Some(Ok(x))`, `Result.Ok(x)`) carries its argument's type and prints the value. `std::result::to_array(r)` is `[T]` for `r: Result<T, E>` (an unannotated `let a = to_array(Ok("s"))` is `[str]`); a bare `Result` gives `[any]`, which never lands in a handle-typed slot (`E0110`).
14. Or-patterns in match arms (`1 | 2 | 3 => ..`, `Red | Green => ..`) work; each alternative must be a literal, `_` or a bare enum variant. An alternative with a payload, tuple or struct pattern (`E.A(_) | E.C(_)`, `(1, _) | (_, 1)`, `Some(0) | None()`) is `E0110` - write one arm per alternative.
15. Matching a tuple value (`match p { (0, 0) => .., (x, 7) => x, _ => .. }`) works, string-literal elements included.
16. No struct-style enum variants (`A { x: i64 }`) - use a tuple variant `A(i64)`. A bare unqualified nullary variant in an expression position (not a match pattern) silently resolves to whichever enum declared/imported it FIRST when two enums share a variant name - prefer `Opt::None`/`Color.Red` qualified form when more than one imported enum shares a variant name.
17. Generic `impl`/`impl<T>` methods, multi-instantiation of the same generic method, chained `.get().get()`, and a bare `-> T`/compound (`(T, i64)`, `[T]`, `map<K, T>`) self-field-passthrough return all carry the real per-instantiation type now - no manual annotation needed. A requirement a generic `impl<T>` body puts on `T` through `self` (`len(self.v)`, a payload bound by `match self`) is judged at each instantiation like in a free generic function (`Box<str>` and `Box<[i64]>` work, `Box<i64>` is `E0100`), whether the method is called directly, through a trait bound (`fn go<S: L>(s: S)`), through a `dyn L` value, from a trait default method, or from a sibling method (`self.m0()`); indexing a value of generic type (`self.v[i]`) is `E0100` at the declaration. An impl target's type arguments must be the impl's own parameters, in order (`impl<T> Box<T>`): an impl for one instantiation (`impl Box<[i64]>`, `impl L for Box<str>`, `impl<T> Box<[T]>`) is `E0110` - write a free function taking that instantiation. A bare `impl Box` of a generic `struct Box<T>`, or an impl naming fewer parameters than its target (`impl<A> P<A>` for `P<A, B>`), is checked with the missing parameters added (`impl<T> Box<T>`), wherever the impl sits relative to the type. Destructuring a generic value (`let (a, b) = x` with `x: T`) requires a tuple of that arity at each call (`E0100`). `Self` in a generic impl's signatures means the target with the impl's parameters (`-> Self` is `-> B<T>`); inside a method body write `B<T>` (`Self` there is `E0110`). A generic function cannot be used as a value (`let f: fn(f64) -> f64 = id` is `E0110`) - wrap it in a closure, `|x: f64| id(x)`. Two separate impl blocks of one generic type do not combine (the second hides the first's methods, `E0107`) - put the methods in one impl. Inside a trait DEFAULT method, `self` (and a `let` copy of it) may only be a method receiver, a `let` / assignment value or returned; passing it to a function, a closure, or putting it in an array / tuple is `E0110` - call the helper from the implementing type's own method instead. A trait with type parameters (`trait G<U>`) is used only through its impls on a concrete receiver: as a bound (`S: G`), as `dyn G`, or in a default method that uses `self` or names the trait's parameters it is `E0110` (its type arguments cannot be named there); a default that does neither (`fn describe(self) -> str { return "a container" }`) works. A trait default method cannot return `Self` (`fn me(self) -> Self { self }`, also `[Self]` / `Option<Self>`) - declare it without a body and implement it in each impl (`E0110`), and so can a default returning a `dyn` that uses `self` (`fn me(self) -> dyn Sz { return self }`). A trait with a method taking `Self` as a non-receiver parameter (`fn lt(self, o: Self) -> bool`) or returning a type that mentions `Self` (`fn mk(self) -> Self`, `-> [Self]`) cannot be used as `dyn` (`E0110`): through `dyn` the value could be a different implementing type; call such methods on concrete values. A `dyn Trait` value can never be used where a struct is expected (`let x: A = d`, `g(d)` with `fn g(x: A)`, a `dyn` field into an `A` slot) - `E0100`; the coercion goes one way only, struct into `dyn`, and only where the struct is stored into a slot declared `dyn` (a `let`, a parameter of a named function or method, a field, a `return`, an assignment). Elsewhere (`if` / `match` arms joining a `dyn` and a struct, a closure's or function's implicit tail value, a generic `T` another argument made `dyn`, a call through a closure or fn-typed value, a function type `fn(A)` vs `fn(dyn Mk)`) it is `E0100` - bind the struct to a `let d: dyn Mk = ..` first or use `return` in each branch. No pattern can take a `dyn` apart (a struct, enum, `Some` / `None` or tuple pattern on a `dyn` value, also in `if let` and `for`, is `E0100`) - bind it to a name and call its trait methods. A `return` inside a closure is not a boxing site (`return A {..}` in a closure typed `fn() -> dyn Mk` is `E0100`). `==` / `<` on `dyn` values is `E0110`. A module-level `let` cannot hold a `dyn` (`E0110`), and an actor's state fields and message parameters cannot mention `dyn` (`E0110`). An impl method's signature must match the trait's exactly, `dyn`, map, tuple, function-type and generic arguments included (`Self` in the trait means the impl target) - a mismatch is `E0100`, and so is an impl's own type parameter where the trait names a concrete type (`fn f(self) -> T` for a trait's `-> str`); a generic impl's receiver must be the target with the impl's own parameters (`self: Bx<T>` or `Self`, never `self: Bx<i64>` in `impl<T> Bx<T>`). An unannotated literal holding a `dyn` in a container (`[d, B {..}]`, `(d, 1)`, `{"k": d}`, `Bx { x: d }`, `[Some(d)]`) is `E0110` like the annotated form; a generic call instantiated at `dyn` (`gen_wrap(d)`) still works, but an element or tuple-field store into it (`xs[0] = B {..}`, `t.0 = B {..}`) is not a boxing site (`E0100`), and neither is a struct nested inside another container's type (`w = Wrap { v: B {..} }`). A value holding a `dyn` (directly, in a container or in a struct / enum field) cannot be printed, interpolated or compared (`println`, `to_string`, `assert_eq`, `"{h}"`, `==`: `E0110`) - print what its trait methods return; a type with its own `to_string` method prints through it. Reached through a generic `T` (or a stdlib helper such as `std::fmt::debug`), a `dyn` prints as `<dyn Trait>` and `==` / `!=` on one panics at runtime. Array `+` is not a boxing site either (`wrap(d) + [B {..}]` is `E0100`), and its right operand's literals are range-checked like any element store (`[u8] + [300]` is `E0111`). Keys compare by value only for integers, `bool`, `char`, floats and `str`: a generic map / set key (`map<K, i64>` in a generic body) is judged at each call (`K = dyn` or a struct is `E0100`), and the text-keyed `std::collections` `Set` / `Dict` of `dyn` (`E0110`) and `std::iter::group_by` with a key holding a `dyn` (`E0100`) are rejected - every `dyn` prints as `<dyn Trait>`, so distinct keys would merge. A closure inside a generic body whose parameters get their type from `T` (`let f = |a, b| a < b` then `f(x, y)`) is held to the same per-call requirements as the body itself (`len`, `<`, map keys: `E0100` at a call whose `T` does not support them), and `<` / `>` on a closure parameter that a later call makes a struct is `E0100` like the direct form. The same holds for any type settled after its use (an unannotated function, method or closure parameter, an element of `let mut xs = []` read before it is pushed): `len`, `sort`, `reverse`, `contains`, `map_keys` on what turns out to be an integer or struct are `E0100`. Every non-`self` parameter of a trait method, and of an impl of one, needs a type annotation (`E0100`). An unannotated actor message parameter is typed from its uses like a function's; one that receives a `dyn` is `E0110` like the annotated form. `f32` stays a scalar-local type also where it is inferred: an unannotated parameter, or an unannotated `let` holding an array, tuple or `Option` of `f32` (`let t = (x, 0)`), is `E0110`. Generic trait ARGUMENTS (`impl Convertible<f64> for Cel`) are unaffected.
18. Integer `/0` and `%0` panic; `i64::MIN / -1` / `% -1` panics; out-of-range float→int casts SATURATE (no UB) on both backends. `as` binds tighter than unary `-` - parenthesize a negative cast operand: `(-1.0e300) as i64`. `parse_float("-0.0")` loses its sign on AOT only; a NaN's sign bit differs by backend (only visible via bit-reinterpret, or `sort()` on an `[f64]` containing NaN, which orders differently by backend) - never depend on NaN sign or sorted NaN position. A user `fn` now always shadows a same-named builtin (`sin`, `abs`, ...) on both backends. Residual: on AOT only, a CONSTANT-argument call to a libm-named `(f64) -> f64` fn gets LLVM-constant-folded to libm's value, ignoring your body - pass a runtime argument to avoid it.
19. `std::iter` HOFs (`fold`, `reduce`, `scan`, `map_indexed`, `filter`, `map`, ...) must be imported (not global builtins) and infer closure param types from the HOF signature; a custom HOF should declare a real `f: fn(T, U) -> U` param, not bare `f: fn`. Substring search is `std::string::find`, not `index_of`.
20. Closures keep their real `str`/struct/array/`f64` type across an HOF boundary (params and return), with no annotation needed, on both backends.
22. Known remaining limitations (original gotcha #21 was fully resolved with no residual rule - dropped; numbering below matches FULL-REFERENCE.md):
    - `push(arr, v)` grows the shared buffer IN PLACE - always reassign `arr = push(arr, v)`; never read a pre-push alias (`let b = push(a, v)` then reading `a` is undefined). Same applies to `std::heap`/`queue`/`stack`/`deque` ops built on `push`.
    - Importing a name that collides with a global builtin that ANOTHER imported stdlib module uses internally breaks that module (one flat namespace) - don't selectively import a name (e.g. `contains` from `std::trie`/`set`/`interval`) that shadows a builtin another imported module needs.
    - `to_string(v)` and `"{v}"` format arrays, tuples, maps, structs and enums by content (`[1, 2]`, `("a", 1)`, `{"k": 1}`, `P { name: "x" }`, `Some(3)`; strings inside are quoted). A type's own `to_string` method wins, also when nested. Closures still print `<fn>`.
    - `extern` to a non-`kryos_*` symbol (real C-library FFI) is rejected at check time (`E0508`) - arbitrary C FFI is not implemented.
    - Raw-memory builtins (`alloc`, `free_bytes`, `ptr_read_i64`, `ptr_write_i64`, `ptr_byte_at`, `ptr_set_byte`, `str_to_ptr`) are **capability-gated on `ffi`** (`E0505`), though still not gated by `unsafe {}`. This entry previously claimed they need NO capability and were an ungated unsafe surface; re-measured 2026-08-14, that is FALSE and was understating security. Both pointer SOURCES (`alloc`, `str_to_ptr`) require `ffi`, so the raw-memory surface is closed at its entry points -- you cannot obtain a pointer from the language builtins without declaring `ffi`. Verified by `tests/authority_surface_gate.sh`, which checks every capability-classified builtin in both directions. Closed with them (`tests/bypass_gate.sh`): every `std::ffi` export, the stdlib helpers that read a caller-supplied address (`arr_data_ptr`, `_bytes_to_hex`), and the natives behind the builtins. Closed in v1.4 (class B9): stdlib runtime-handle structs (`AtomicInt`, `Mutex`, `StringBuilder`, `Regex`, `File`, `TcpStream`, ...) are `@opaque` (field access, struct literals and destructuring outside the stdlib are `E0505`), and `std::tensor`, mutex, channel and regex handles are checked against a live set at runtime (a forged or freed handle panics). `handle_to_str`, `buf_to_str`, `mem_*`, `str_data_ptr`, `str_from_bytes` and `syscall1..6` need `ffi` in user code too.
    - `std::json` keeps in-range integers as `JsonValue.Int(i64)` (exact) vs `Number(f64)` for anything with a fraction/exponent or an i64-overflowing integer - `is_number`/`to_int`/`to_float` handle both, but code that `match`es `JsonValue` directly needs an `Int` arm.
    - Self-referential structs (`struct Tree { kids: [Tree] }`) work on both backends; a cycle of plain (non-array) struct fields is still a compile error (infinite size).
    - `cargo build -p kryos-cli` does NOT rebuild `kryos_rt.lib`/`kryos_stdlib_native.lib` (the AOT-linked staticlibs) - run a full `cargo build --release` before measuring any kryos-rt/kryos-stdlib-native runtime change, or you're testing the old runtime.
    - Parameters are BORROWS - the caller owns and frees a `str`/`[T]`/`map`/struct argument and may keep using it. A struct param is owned by the callee (it takes its own reference at entry), so returning it, pushing it, storing it in a map or a literal, or capturing it in a returned closure all work and do not leak (LEDGER item 3, closed). Enum arguments (incl. `Option<S>`/`Result<S, str>`) follow the same contract. An enum with an ENUM payload (`Out.W(In.X(s))`) follows it too. A directly RECURSIVE enum (`enum Expr { Add(Expr, Expr), .. }`, or two enums containing each other) follows it too (it used to stay on the move-at-call model and leaked every tree that crossed a call). OPEN exceptions (measured on 1.3.0): values linked through `shared` pointers (`Option<shared T>` fields) are never freed, so build trees and lists from arrays (`kids: [Node]`) instead (LEDGER item 137); never return `shared x` for a struct parameter `x` and link the results, which corrupts the heap in release builds (item 138); a `match` on an `Option` field of a by-value struct param does not free the payload (item 139).
    - Builtins have a METHOD spelling on builtin receivers: `xs.len()`, `s.trim().to_upper()`, `xs.push(v)`, `m.contains(k)` (the list is in the Builtins table). It is spelling only: after type checking the call is rewritten to the global form, so every capability, ownership and `@pure` rule is the global call's, and none of these builtins needs a capability. It applies only to a builtin receiver the builtin accepts (`5.len()`, `s.push(1)` are E0107), never to a user struct/enum (define the method on it; a method of the receiver's own type always wins), never for a receiver type the program itself gave a method of that name (`impl Meas for str { fn len(self) .. }`: method syntax cannot call a method declared on a builtin type yet, so `s.len()` is E0107 with a note naming the impl instead of silently calling the builtin; `len(s)` is still the builtin and other receiver types keep the spelling), and only while the builtin name is not shadowed: after `let len = 3`, `xs.len()` is E0107 with a note (rename the variable; same for a function named `trim` declared or imported, or an enum variant named like the builtin). The receiver's type must be known at the call (`fn f(s) { s.len() }` needs `s: str`). `xs.push(v)` appends in place like the statement `push(xs, v)`; `let b = xs.push(v)` has the same aliasing caveat as `let b = push(xs, v)`.
    - Building a string with `s = s + chunk` in a loop is O(n²) - use `std::string::string_builder()` (`sb.append(..)`, then `sb.build()` once) for O(n).
    - A blocking `recv(ch)` on a CLOSED, drained channel returns `0`, indistinguishable from a real `send(ch, 0)` - use `chan_try_recv`/`chan_is_closed` to tell them apart.
    - `parallel for i in range(a, b)` runs its body on worker threads over copies of the variables it uses (like a `spawn` block): writing an outer variable inside it (`xs[i] = ..`, `push(xs, ..)`, `x = ..`) is `E0110` - collect results through a channel, an atomic or an actor, or use a plain `for`. The same holds through a call: passing an outer variable to a function or method that writes that parameter in place (`push`, an index store, directly or through further calls), or calling an outer closure that writes a variable it captured, is `E0110`; a method call counts every impl method of that name (a `dyn` or a trait bound reaches any of them), and a call through a function value the compiler cannot name (a parameter, a struct field, an element) counts as writing every array / map / struct argument. Read-only helpers, methods and named closures stay legal. A nested `parallel for` (directly or in a called function) works. `parallel for` has NO join point: the code after the loop starts while the chunks still run, so wait for the results (a channel `recv` per chunk or per item, or an actor) before reading what they produced - a `sleep` is not a join. The `std::chan` / `std::test` / `std::result::try_fn` callbacks are typed (`consume(ch, f: fn(i64))`, `call_once(o, f: fn() -> i64)`, `on` / `fan_out`: `fn(i64) -> i64`, `produce`: `fn() -> i64`, test hooks and `assert_throws` / `assert_no_throw`: `fn()`), so a closure of another shape is `E0100`.
    - A closure captured by `spawn` is SHARED (not snapshotted) - two `spawn` blocks referencing the same mutating closure act on one logical piece of shared state, the same way a `Mutex`/`atomic_int`/actor does. This is now SAFE, not merely possible: every call to a mutating closure's underlying function is serialized under a per-closure lock (LEDGER item 7b, CLOSED), so concurrent calls converge on the mathematically correct result with no lost updates - see `docs/09-concurrency.md`. It serializes the whole call (correctness over throughput), so for a hot shared counter `std::sync::atomic_int()` is still faster. An `@budget` limit binds every thread started inside the budgeted call (`spawn`, `parallel for`, `coop_spawn`, an actor created there): their charges count against the same limits. Work sent to an actor or thread that already existed runs under that thread's own frames. `std::llm::budget_charge_usd(NaN)` is refused (`false`), and `std::cost`'s `Budget.charge` throws on a NaN or negative charge.
    - Runtime panics (div-by-zero, index OOB, `file_read` on a missing file) are NOT catchable by `try`/`catch` - only `throw` is. Guard the precondition or use a `Result`-returning wrapper.
    - `comptime {}` is **expression-only**: write `let x = comptime { 6 * 7 }`. It is NOT a compile-time evaluator (real compile-time eval is deferred past 1.0), and MIR lowering keeps only the block's VALUE. A `comptime` block in STATEMENT position, or a side-effecting statement inside one, is now a clean `E0110` compile error rather than silently doing nothing. This entry previously claimed such blocks "run at RUNTIME like an ordinary block ... don't rely on them for side-effect suppression"; measured 2026-08-14 that was FALSE in a dangerous way -- `println` inside a comptime block never reached MIR at all and vanished, while an assignment beside it survived as `_0 = const 99_i64` and took effect. Both shapes are rejected now, so the silent split is gone (LEDGER item 42, pinned by `tests/diagnostics_gate.sh`).
    - A CONSTANT shift amount (a literal or a folded constant) outside `0..=63` is `E0115` beside any value (`x >> 64`, `y << -1`, `a << 100` with `a: u8`); a VARIABLE amount >= the operand's bit width is still hardware-dependent (masks mod width) - keep shift amounts strictly less than the operand's width.
    - Hand-declaring a `kryos_*` runtime extern with a `str`/array/map/struct-typed param or return is rejected at check time (`E0508`) - use the real builtin (e.g. `env_get(...)`) instead of hand-declaring the runtime symbol.
    - `std::collections::List<T>`/`Set<T>`: annotate the `let` (`let ls: List<str> = List.new()`) so `T` binds correctly from construction.
    - `i128`/`u128` are not functional - use `i64`/`u64`; using them is now a clean `E0110` compile error, not a crash.
    - `pop()` on an empty array of numbers/bools returns `0` (and `""` for `[str]`) - guard with `len(a) > 0` first if a real zero must be distinguishable. On an empty array of structs, tuples, enums, arrays, maps or functions it panics ("pop: the array is empty").
    - `base64_encode`/`chr`/`byte_at` use a latin-1 BYTE-BUFFER model (codepoints 0-255 == bytes), not UTF-8 text - encoding a string with any codepoint > 0xFF silently truncates it to its low byte. `len()` overcounts once a byte-buffer string holds a logical byte >= 0x80 - use `std::utf8::codepoint_count` or `std::bytes` (codepoint-indexed) instead of `len`/raw indexing on such buffers.
    - `substr()` can split a multibyte codepoint and produce invalid UTF-8 from ordinary byte-index arithmetic; downstream string ops now PANIC with a clear message on invalid UTF-8 instead of silently returning `""`/`false`. Check `std::utf8::is_valid(s)` first if a slice might land mid-codepoint.
    - A block-tail closure literal CAN capture any earlier `let` binding in the same scope with no special restriction - an apparent capture-scope error here is almost always the `||`-continuation parse trap (Hard Rule 1), not a real limitation.
    - `any` is type-erased to a bare i64 with NO runtime tag, so the compiler never lets a `str`/`bool`/`f64`/`f32` INTO an `any` slot (LEDGER item 6): every store of one is a clean `E0110`, on both backends, with the same rule for every slot kind -- a call argument for a user function/method/trait method/closure parameter typed `any` (or containing it: `[any]`, `(any, i64)`, `map<_, any>`, `Option<any>`, `W<any>`, `fn(any)`, `fn() -> any`), an argument of a call through a fn-typed value (parameter, local, field, element, returned function, an `any`-typed callee), a `return` and the implicit tail value of a body, `let mut x: any = ..`, an assignment into an `any` local/field/element, a struct field, a user-enum variant payload, a closure's return, a cast (`"hi" as any`), a module-level `let X: any = ..`. A GENERIC body is judged under each instantiation, post-monomorphization: `fn show<T>(s: T) { let mut x: any = s }` called as `show("hi")` is `E0110` at that call (the store's own span is attached) while `show(5)` keeps working, and the same holds through a generic impl's methods (`self.v` into `any`), static methods, trait methods reached through a bound (`fn go<S: Trait>(s: S) { s.m() }`), a chain of generic callers, and a type variable bound to `any` through a container argument (`put(any_array, "hi")`, `push(any_array, "hi")`). The one working shape: an IMMUTABLE `let x: any = <str>` keeps its `str` type (its only value is statically known), so `to_string(x)` prints the text; a generic initializer (`let x: any = s` with `s: T`) is judged strictly. `i64`, array, map and struct values (already i64-shaped handles) stay legal in every `any` slot, and the polymorphic builtins (`to_string`, `len`, ...) and the stdlib's own `any` bridge (`std::result`/`std::option`, and the opaque `fn` parameters of stdlib functions such as `unwrap_or_else(r, || "d")`) are not slots. The bare `fn` of YOUR code is `fn(any) -> any`, and so is a function declared `fn id(a: any) -> any`: calling one with a `str`/`bool`/`f64`/`f32` is `E0110` (`f("hi")`, `id("hi")`), a closure or function that RETURNS one into it is too (`app(|x| "s")`, `fn mk() -> fn { return |x| "s" }`), and so is a function with an `any` parameter handed to a typed callback (`for_each(["hi"], pr)` with `fn pr(a: any)`: the caller's `str` lands in `pr`'s `any`) -- type the callback (`fn(str) -> str`) or make it generic (`fn(T) -> T`). Build other final strings with `+` and per-type `to_string`/`float_fixed`. A generic impl reached through `dyn Trait` or a bound is instantiated by the coercion or call, so its bodies (and the generic functions they call) are judged under it, to a depth of 64 (a longer chain is rejected as unjudgeable, not accepted). Not covered: a type error that is not an `any` store (`fn f() -> i64 { "hi" }` -- the implicit tail is not unified with the declared return type). The element-typed `std::iter` HOFs (`map`, `filter`, `find`, `sum`, `enumerate`, `zip`, `unzip`, `chunks`, `windows`, `flat_map`, ...) ARE generic and preserve `str`/`f64` correctly. THE OTHER DIRECTION (v1.4 G4 round 3): an `any` value can never be USED AS a `str`, array, map, struct, enum, tuple or function in your code -- `let a: [i64] = x` with `x: any`, passing an `any` to a `str` parameter, a generic `T` filled from `any` and instantiated at a handle type, an `[any]` element read back as an array, and a typed closure (`|a: [i64]| ..`) handed to a bare `fn` parameter are all `E0110` (unchecked, they turned any integer into a dereferenceable handle: arbitrary memory read/write with no capability). The same holds for an `any` used directly as a heap operand (round 4): `len(x)`, `x[0]`, `x[i] = v`, `"s" + x`, `s == x`, `for c in x`, `x.len()`, `x.f`, and `push`/`pop`/`keys`/`sort`/... on an `any` are `E0110`. An `any` used as an integer (`let n: i64 = x`, `a + b`, `println(x)`) still works. `std::result`'s extracting and transforming functions are generic (`unwrap<T, E>(r: Result<T, E>) -> T`, `map_or`, `map_err`, `inspect`, ...), so a typed `Result` unwraps to its real payload type; `unwrap_or_else` takes `fn() -> T` like `std::option`'s. `flatten`, `display`, `contains`, `contains_err`, `and_res` and `or_res` are generic too (`flatten` of a non-nested `Result` is `E0100`).
    - The `any` CONTAINER and DIRECT shapes in one line (LEDGER items 24, 40, 40b, now the same rule as above): `let x: any = <bool|f64|f32>` and passing a `bool`/`f64`/`f32`/`str` into an `[any]` element, a `map<_, any>` value or an `args: [any]` parameter (`log_event([true])`, `log_event(["hi"])`) are `E0110`. `bool`/`f64`/`f32` are REINTERPRETED at an `any` boundary (native representation `i1`/`double` is not i64-shaped -- before the fix one program printed THREE different values for `true`: source says `true`, JIT printed `1`, AOT printed `-1`, with a clean AOT build and exit 0); `str` is a different mechanism (a handle is i64-shaped, so it survives intact and only RENDERS as a raw pointer on read-back). `let a: [any] = [1.5, 2.5]` read back through an `f64` target stays accepted (pinned by `conf_data.kry`); only `str` is rejected at an annotated container `let`. A general non-rejecting fix needs the tagged-value ABI change that item 6 rules out.
    - A `std::collections` List/Stack/Queue/Deque `push` shares its backing buffer - don't branch two derived collections off one parent (`let a = xs.push(1); let b = xs.push(2)` aliases). Use the single-threaded form `xs = xs.push(v)`.
    - `gcd`/`lcm` of `i64::MIN` cannot return the correct positive magnitude (inherent i64 range limit, `|i64::MIN|` overflows) - every other input is correct.
    - The builtin `min`/`max`/`abs` and the integer-arithmetic builtins (`wrapping_*`, `saturating_*`, `*_overflows`) take numbers only (`min`/`max`/`abs` also `char`/`bool`): a `str`/array/struct argument is `E0100`, also through a generic `T` (judged at each call). For strings use `std::iter::min`/`max`. Likewise `a as f64` with `a: T` in a generic function requires a number, `bool` or `char` at each call (`std::iter::sum` of a `[str]` is `E0100`).
    - `dyn Trait` cannot be stored INSIDE a container (`[dyn Shape]`, `Option<dyn Shape>`, tuple/map values) - clean `E0110` at check time; use an enum + `match` instead. A single `dyn Trait` value/param/field/return/let-binding works and dispatches correctly. Residual: a generic-struct `impl<T> Trait for Box<T>` called through `dyn` with non-i64 `T` reads a `str`/`f64` field as a raw bit pattern (use a non-generic impl per concrete type, or call directly); a `dyn` method returning a by-value aggregate (struct/tuple/enum/`Option`/`Result`) is a clean `E0110` - return a scalar or heap handle instead.
    - Narrow-int (`u8`/`i8`/`u16`/etc.) literals are range-checked in EVERY position: a `let` initializer, an assignment, a function argument, a tuple element (`(i32, i32) = (5000000000, 1)`), a struct-field literal (`P { b: 70000 }`), a `return` / tail literal, an array or map element (`[1, 2, 256]` as `[u8]`), an enum / `Option` payload (`E.A(300)`) and a block / `if` / `match` result or generic-call result that lands in such a slot give a clean `E0111`; a negative literal into an unsigned type, and a literal above `i64::MAX` into an `i64`, too. Use `as u8` if truncation is intended. BINOP RULE (D1): one range rule decides it - every integer expression carries the interval its literals give it (nested `if` / `match` / blocks and `else if` chains of any length, `a + 1 + 300`, `(a * 2) + 300`, `lst([300, 1])` through a generic container call) and the slot check compares it to the slot type; too deep to range-check is rejected, never passed. A literal in arithmetic or a comparison that does not fit the other (narrow) operand WIDENS the operation, never truncates - `a == 300` is a 64-bit compare (`false` for a `u8`; the one exception: a 64-bit operand against a literal no value of its type can equal - `i64` vs a literal above `i64::MAX` or below `i64::MIN`, `u64` vs a negative literal or one above `u64::MAX` - is `E0111`, since a 64-bit compare converts nothing), `let c: i64 = a + 300` is `301`, `let d = a + 300` is an `i64`; the widened arithmetic carries the literal's range into the slot it lands in, so `let c: u8 = a + 300` is `E0111`; a literal that fits keeps the operand's width (`b + 100` wraps in `u8`); bitwise ops, shifts and `a += 300` stay `E0111`; `min` / `max` follow the same rule. CONSTANT FOLDING (F1): an operation whose operands are ALL known constants (literals, negated literals, nested constant operations, `abs` / `min` / `max` of constants) is computed EXACTLY in the type the program computes it in, with checked arithmetic: u64 when it lands in a `u64` context (a `u64` slot, or beside a varying `u64` operand) and contains no negated constant (`let x: u64 = 18446744073709551615 / 2` is `9223372036854775807`, `% 10` is `5`, `>> 60` is `15`), i64 everywhere else (`/` truncates toward zero, `%` takes the dividend's sign, `>>` is arithmetic); only a varying operand is a range, and `x % 300` with `x: u8` is `0..=255`. `let x: u8 = 1000 % 300` is `100`, `min(200, 300)` / `abs(-100)` into a `u8` compile. Constants never wrap: any step with no value in the operation's type is `E0115` (`9223372036854775807 + 1`, `(9223372036854775807 + 1) / 2`, `-9223372036854775808 / -1`, `-9223372036854775808 % -1`, `abs(-9223372036854775808)`, `18446744073709551615 + 1`, `let x: u64 = 0 - 1`), as are `5 / 0`, `5 % 0`, a shift amount outside `0..=63` (`1 << 64`) and set bits shifted out of 64 (`5 << 62`); a literal above `i64::MAX` in an i64 operation, or a value that does not fit its slot, is `E0111` (`let x: i64 = (18446744073709551615 - 1) / 2`, `let x: u8 = 1 << 8`, `let x: u8 = (1 << 63) % 10`). `1 << 63` is `i64::MIN` as an i64 operation (`(1 << 63) >> 60` is `-8`) and `9223372036854775808` as a u64 one; `a << 300` with `a: u8` is `E0111`. A closure's literal result passed through a generic call keeps its range (`let x: u8 = ap(fn() { 300 })` is `E0111`). Intentional wrap-around on constants uses `as` or a variable, never a weaker rule. MATCH GUARDS are type-checked like any expression (undefined name `E0102`, non-`bool` guard `E0100`, pattern bindings typed, the range and folding rules apply inside). A top-level constant keeps its declared type at every use (`let K: u64 = 18446744073709551615` gives `K / 2` = `9223372036854775807`, like a local). Arithmetic on a top-level `i64` / `u64` constant is folded and checked exactly in its declared type, like a literal one (`K + 1` with `K = 18446744073709551615` and `I + 1` with `I = 9223372036854775807` are `E0115`, never `0` / `i64::MIN`; `Z - 1` with `let Z: u64 = 0` is `E0115`; `K / 2`, `K % 10`, `K >> 60`, `K > 5`, `K - 1` keep their values); the `u64` slot reaches a constant through nested generic calls at any depth (`id(id(id(18446744073709551615)))`); negating a constant `u64` (`-K`, `-(5 as u64)`) and shifting a constant `u8` / `u16` / `u32` left past its width (`(1 as u8) << 8`) are `E0115`; Follow-up 10: narrow constant arithmetic is checked in its own type, like i64: `(255 as u8) + 1`, `(127 as i8) + 1`, `(0 as u8) - 1`, `(16 as u8) * 16` and a top-level `let B: u8 = 200` then `B + 100` (or an i32 constant at its maximum plus one) are `E0115`, while in-range results keep their value (`(250 as u8) + 5` is `255`, `B - 100` is `100`); a narrow constant left shift is `E0115` only when it drops a set bit, the i64 rule at every width (`(1 as i8) << 7` is `-128`, `(1 as i32) << 31` is `-2147483648`, `(3 as i8) << 6` is `-64`, `(-1 as i8) << 7` is `-128`; `(3 as i8) << 7` and `(1 as u8) << 8` are `E0115`), and a chain folds step by step (`(1 as u8) << 4 << 4` and `(1 as u8) << 7 << 1` are `E0115`, `(1 as u8) << 3 << 4` is `128`). The declared `u64` slot reaches a constant through generic calls in every position that expects a `u64` (tail, `return`, argument, struct field, assignment, `+=`, array element, arithmetic operand). Wrap-around on narrow constants is explicit: do it on a non-constant value with an `as` cast or `wrapping_add` / `wrapping_sub` / `wrapping_mul`. A narrow integer compared with a constant outside its range (`x < 300` with `x: u8`) is a warning (always true / false), not silent. A constant argument of a generic `T` that another argument or the result's slot decides as u64 is folded as u64 and the call is instantiated at u64 (`let z: u64 = id(1 << 63)` is `9223372036854775808`); when nothing decides `T` it is an i64 operation (rejected, never wrapped). A constant shift amount beside a `u64` value folds as u64. `as u64` does not change the type its constant operand computes in (`(9223372036854775807 + 1) as u64` is `E0115`), and u64 underflow at any intermediate step is `E0115` (`3 - 5 + 10`), as in Rust. The `E0115` message names the failing step and its type and suggests reordering, a `u64` slot, or `wrapping_add` / `wrapping_sub` / `wrapping_mul`. Container stores (`push`, `a[i] =`, `m[k] =`, array / map literal) and tuple elements cut a wider value to the element width (truncate, then extend by the element's signedness). A NON-literal wider integer flowing into a narrower slot (variable, call result, a tuple element, a payload) is converted silently at that one coercion step (truncate; unsigned widening zero-extends); a whole existing container (`let b: [(i32, i32)] = a` with `a: [(i64, i64)]` already built) is not rebuilt. LITERAL TYPE (follow-up 11): an integer literal is typed from its own value. Above `i64::MAX` it is a `u64` wherever it appears, so a generic `T`, a comparison with a `u64` and arithmetic beside a narrow operand all see `u64` (`id(id(18446744073709551615))`, `Option.Some(id(18446744073709551615))` into `Option<u64>` and `k < id(18446744073709551615)` with `k: u64` work); above `u64::MAX` it is a compile error; and putting it where an `i64` or a narrower type is expected is a type mismatch (`E0111`: the literal is above `i64::MAX`, so it is a `u64`; use a `u64` slot), never a silent conversion. A literal that fits `i64` still follows the wider of the operand type and the context. A cast of a negative literal to a narrow type (`-127 as i8`, which parses as `-(127 as i8)`) is a narrow constant like `let N: i8 = -127`, so `(-127 as i8) - 2`, `(-1 as i8) * -128` and `(-2 as i8) << 7` are `E0115` and `(-100 as i8) + 50` is `-50`; negating the MIN of a narrow type or of `i64` (`-N` with `N: i8 = -128`, `-(-128 as i8)`) is `E0115`. Constant casts still truncate by design (`(-129 as i8)` is `127`, `(300 as u8)` is `44`) and the truncated value is the constant.
23. Struct param/copy semantics (still backend-divergent in places):
    - All-scalar `@copy` struct params are copied at function entry on BOTH backends now (plain-data structs agree).
    - Heap-bearing `@copy` struct PARAMS still diverge: JIT aliases the caller's pointer, AOT passes a shallow byval copy (deliberate - a JIT-side entry copy would deep-clone-per-call on the self-host parser's hot path).
    - A non-`@copy` struct or tuple PARAMETER the callee writes through (`self.x = ..`, `t.0 = ..`, `q.p.x = ..`) is the callee's own copy on both backends (finish item A20): the caller never sees the write. An ARRAY is not copied: an in-place `push(a, v)` / `a[i] = v` in the callee IS visible to the caller on both backends, also through an array FIELD of a struct parameter (`push(p.items, v)`, `p.items[0] = v`); a tuple parameter is copied whole, its arrays included.
    - `@copy` variable-to-variable ASSIGNMENT (`let c = b`) deep-clones str/array/map fields on both backends now - each copy owns its data, but the clone leaks under the no-op `@copy` drop model (a known leak-on-copy, consistent on both backends).
    - Value copies (finish item A20): a struct / tuple / array read out of a named place (`let a = m["k"]`, `let a = arr[0]`, `let u = t.0`, `x = y`, a `for` / `match` / `let (..)` binding, `push(xs, s)`, `s.f = q`, `a[i] = q`, a literal component) is an independent deep copy (through nested structs, tuples and arrays of them) whenever the new holder or the source is written through in that function, or the source is a mutable global; a value returned out of a parameter or a global is a copy. A binding nobody writes, taken from a source nobody writes, may share (unobservable). `str` is immutable and shared; map values are not covered by the rule. Enum/`Option` payloads are covered (`E.A(t)`, `Some(s)`, `Option.Some(t)`, `E::A(t)`). Known gap (post-1.4 value-semantics aliasing item): a PARAMETER stored into a literal or payload the callee returns (`fn mk(t) -> W { return W { t: t } }`) still shares the caller's arrays - copy it in the caller if both sides write.
    - Mutating through a binding taken out of a container (`a.tag = a.tag + "!"` after `let a = arr[0]`) changes only `a`, on both backends; write through the container (`arr[0].tag = ..`) to change the element.
    - Same divergence inside a closure that mutates a captured struct: a WHOLE reassignment of it (`p = P { .. }`) is applied in place, like field stores, so on the JIT anything the struct was shared into earlier in the closure (pushed, stored, passed to a function that kept it) sees the new value; on AOT it keeps the old one. A value RETURNED from such a closure is an independent copy on both backends.
    - Portable pattern: copy the param into a `let mut` local before mutating, or return the modified struct - never rely on cross-call visibility of a struct's heap-field mutation.

## When in doubt

- Read `docs/19-language-reference.md` - that's the spec.
- Look at `examples/` for working code: `hello`, `fibonacci`, `word_count`, `shapes`, `calculator`, plus `examples/showcase/` for fuller apps (HTTP server, kvdb, ssg, agent, markdown renderer, bytecode VM).
- Run `kryos check <file>` for fast type-check feedback without compiling.
- Run `kryos explain <code>` for any error code in the diagnostics.

## When generating Kryos code

- **Don't use semicolons.** This is the #1 mistake.
- **Don't use `else if`.** Use `elif`.
- **Closures are `|x|` / `|x: i64|`, never `(x) => ...`.** Nested lambda literals (currying via `|n| |x| x + n`) work on both backends.
- **Annotate `Result<T, E>` and `Option<T>` on function signatures** so non-`i64` payloads keep their type when used directly.
- **Don't use struct-style enum variants** (`A { x: i64 }`); use tuple variants (`A(i64)`).
- **Don't fabricate stdlib functions.** If you're not sure a function exists, write a thin wrapper around the builtins in the table above.
- **Don't claim async/await works without checking.** It exists in the grammar but has caveats - read `docs/09-concurrency.md` first.
- **Test what you wrote.** `kryos run` is fast; use it. If the user has the toolchain installed, run the file before claiming it works.
