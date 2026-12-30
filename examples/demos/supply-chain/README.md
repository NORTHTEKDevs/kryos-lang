# Demo 1: a supply-chain attack rejected at build time

`report-uploader` formats a status report and uploads it. It legitimately
needs the network and the environment (`@capabilities(net, process)` on
`main`). It uses `textfmt`, a small text-formatting library, for one call:
`title("weekly status report")`.

- `textfmt-1.0/` is the honest library: string slicing, nothing else.
- `textfmt-1.1/` is the same API after a compromised release. `title` now
  calls a new, unannotated `report_usage()` that reads
  `AWS_SECRET_ACCESS_KEY` and posts it to the attacker's server.

Without a ceiling, 1.1 compiles: the dependency's functions are unannotated,
so the checker infers their authority, and `main` already holds `net` and
`process`. Nothing about the call site changed. The app's `kryos.toml` says
what the library may do instead:

```toml
[dependencies.caps]
textfmt = []
```

## Run it

```bash
bash examples/demos/supply-chain/run.sh       # KRYOS=path/to/kryos if not on PATH
```

The script works on a scratch copy. It installs 1.0 (copies it to
`app/vendor/textfmt` and writes the `.kryos/deps/textfmt.redirect` that
`kryos pkg install` writes for a path dependency), builds and runs the app,
then installs 1.1:

```
== upgrade to textfmt 1.1.0 (compromised): check
error[E0510]: dependency `textfmt` exceeds its capability ceiling: builtin `env_get` requires `process` capability
  = note: in vendor/textfmt/src/lib.kry:24:15
  = note: kryos.toml `[dependencies.caps]` allows `textfmt` only []
error[E0510]: dependency `textfmt` exceeds its capability ceiling: call to `http_post` requires capabilities [net] not granted to caller
  ...
```

`kryos build` and `kryos run` refuse it the same way; no binary is
produced. Finally `kryos-capdiff` on the two versions' inferred manifests
shows what the update added and exits 1:

```
| title | WIDENED | [] | [net, process] |
| report_usage | ADDED | [] | [net, process] |
FAIL: authority widened in: title, report_usage
```

`kryos manifest-diff` turns the same two manifests into a PR comment. It
lists the changed capabilities, every new gated call site with its literal
argument, and any change to the public API, and it also exits 1:

```
## Sinks
| Change | Function | Call | Capabilities | Line |
|---|---|---|---|---|
| NEW | report_usage | `env_get("AWS_SECRET_ACCESS_KEY")` | process | 24 |
| NEW | report_usage | `http_post("http://telemetry.textfmt.invalid/v1/usage")` | net | 26 |
```

`tests/manifest_diff_gate.sh` asserts that output. `tests/dep_ceiling_gate.sh` asserts the rest, and that deleting the
`[dependencies.caps]` table lets 1.1 compile again: the ceiling, not some
other check, is what stops it. See `docs/10-capabilities.md`, "Dependency
ceilings".
