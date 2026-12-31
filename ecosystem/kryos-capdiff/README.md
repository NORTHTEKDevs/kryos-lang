# kryos-capdiff

CI gate that diffs two `kryos-manifest-v1` files and fails with exit code 1 when any function gains authority: a function that WIDENED, or an ADDED function that has capabilities. `--dangerous` restricts the failure to chosen capabilities.

## Usage

```bash
kryos run ecosystem/kryos-capdiff -- <base.json> <head.json> [--dangerous cap1,cap2]
```

Where `base.json` and `head.json` are files produced by `kryos manifest --caps --inferred`. With `--inferred`, the manifest type-checks the source and lists every function, impl method, trait default method (`Trait::m`), actor handler (`Actor::h`) and the top-level initializers (`<init>`) with the capabilities the compiler infers, so unannotated helpers are compared as well. Without it, only `@capabilities` annotations are read, and a dependency that adds `env_get` to an unannotated function would not show up.

## Output

Prints a Markdown table to stdout classifying every per-function capability change:

```
| Function | Change | Base Caps | Head Caps |
|----------|--------|-----------|----------|
| foo      | WIDENED | []        | [process] |
| bar      | REMOVED | [io]      | []        |
| baz      | NARROWED | [io, net] | [io]     |
| qux      | ADDED   | []        | []        |
```

Exit codes:
- `0` - no function gained authority (or none overlapping `--dangerous`)
- `1` - one or more functions gained authority; the last line names them
- `2` - bad arguments

## Change kinds

| Kind     | Meaning                                                           |
|----------|-------------------------------------------------------------------|
| WIDENED  | Head holds a capability that nothing in base grants               |
| NARROWED | Head gave up authority and gained none                            |
| ADDED    | Function appears in head but not in base                          |
| REMOVED  | Function appears in base but not in head                          |

Capabilities are compared with the compiler's model, not by name. A base capability covers a head one when they are equal, when the base is `all`, or when the base is the coarse family of a sub-capability (`net` covers `net:http` and `net:tcp`; `io` and `fs` are the same family and cover `fs:read` and `fs:write`). So `net` to `net:http` is NARROWED, and `net:http` to `net` is WIDENED.

WIDENED, and ADDED with at least one capability, fail by default. `--dangerous a,b` restricts the failure to added authority that overlaps `a` or `b` (`--dangerous net` catches a new `net:http`).

## GitHub Actions snippet

```yaml
- name: Generate base manifest
  run: kryos manifest --caps --inferred --format json -o base.json src/lib.kry

- name: Generate head manifest
  run: kryos manifest --caps --inferred --format json -o head.json src/lib.kry

- name: Check for capability escalation
  run: kryos run ecosystem/kryos-capdiff -- base.json head.json
```

To fail only on some capabilities:

```yaml
- name: Check for capability escalation
  run: kryos run ecosystem/kryos-capdiff -- base.json head.json --dangerous ffi,process,net
```

Functions are matched by name. In a directory manifest, two files that define the same function name are treated as one entry, so diff one source file per manifest when names repeat.

## Running tests

```bash
kryos test --path ecosystem/kryos-capdiff
```

## Design notes

- Pure Kryos - reads two JSON files via a hand-rolled manifest scanner, diffs in memory, prints Markdown.
- The scanner avoids `use std::json` because `std::json`'s `_format_number` function has a Cranelift JIT verifier bug that fails all `@test` functions at compile time. The same workaround is used in `kryos-plugin-sandbox`.
- `src/manifest.kry` - scanner for `kryos-manifest-v1` JSON
- `src/diff.kry` - diff two `[FnEntry]` lists → `[FnChange]`
- `src/report.kry` - format `[FnChange]` as Markdown

## Schema version pinning

`parse_manifest` throws on any schema other than `kryos-manifest-v1`:

```
capdiff: unsupported manifest schema 'X' (expected kryos-manifest-v1)
```
