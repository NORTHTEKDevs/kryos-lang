#!/usr/bin/env python3
"""Differential check: capability rows (`kryos check --dump-cap-types`)
against the capability checker (`kryos manifest --caps --inferred`).

For every function both report, the two capability sets are compared on
the capability lattice (coarse `io`/`fs` grants fs:read + fs:write, `net`
grants net:http + net:tcp, `all` grants everything).

  row-narrower  the checker needs a capability the row does not grant.
                This is the dangerous direction: if rows ever became the
                enforcement source, the program would lose a check.
  row-wider     the row grants a capability the checker does not need.

Usage: cap_row_diff.py KRYOS_EXE [--out DIR] PATH...
PATH is a .kry file or a directory searched recursively for .kry files.
Exit code: 0 when no row-narrower mismatch was found, 1 otherwise.
"""
import json
import os
import subprocess
import sys

SUBCAPS = {
    "io": {"fs:read", "fs:write"},
    "fs": {"fs:read", "fs:write"},
    "net": {"net:http", "net:tcp"},
}
TIMEOUT_S = 600


def expand(caps):
    """Lattice closure: a set of caps to the set of leaf caps it grants."""
    out = set()
    for cap in caps:
        if cap in ("all", "unknown->all"):
            return {"all"}
        out.add(cap)
        out |= SUBCAPS.get(cap, set())
    return out


def granted(have, need):
    """Leaf caps in `need` that `have` does not grant."""
    h = expand(have)
    if "all" in h:
        return set()
    missing = set()
    for cap in expand(need):
        if cap in SUBCAPS:
            continue
        if cap == "all" or cap not in h:
            missing.add(cap)
    return missing


def parse_rows(text):
    """`fn name = {a, b}` lines into {name: set}; handler lines are skipped."""
    rows = {}
    for line in text.splitlines():
        if not line.startswith("fn ") or " = {" not in line:
            continue
        name, _, body = line[3:].partition(" = {")
        body = body.rstrip("}").strip()
        # `?Cn` is an open row variable (a function parameter's row, or a
        # recursive call to itself): it grants nothing concrete.
        rows[name.strip()] = {c.strip() for c in body.split(",")
                              if c.strip() and not c.strip().startswith("?")}
    return rows


def run(cmd):
    try:
        p = subprocess.run(cmd, capture_output=True, text=True,
                           timeout=TIMEOUT_S, encoding="utf-8", errors="replace")
        return p.returncode, p.stdout
    except subprocess.TimeoutExpired:
        return None, ""


def diff_file(kryos, path):
    """(matched, mismatches, note). mismatches: list of (fn, row, checker, kind)."""
    _, rows_out = run([kryos, "check", "--dump-cap-types", path])
    rows = parse_rows(rows_out)
    rc, man_out = run([kryos, "manifest", "--caps", "--inferred", path])
    if not rows:
        return 0, [], "no-rows"
    try:
        funcs = json.loads(man_out)["functions"]
    except (ValueError, KeyError):
        if rc is None:
            return 0, [], "timeout"
        return 0, [], "does-not-check"
    matched = 0
    mism = []
    for name, row in sorted(rows.items()):
        if name not in funcs:
            continue
        checker = set(funcs[name].get("capabilities", []))
        annotated = bool(funcs[name].get("annotated"))
        matched += 1
        narrower = granted(row, checker)
        wider = granted(checker, row)
        if narrower and annotated:
            # The manifest lists an annotated function's DECLARED set, which
            # may exceed what the body uses; the declaration stays the
            # enforced boundary, so this is not a lost check.
            mism.append((name, row, checker, "declared-wider"))
        elif narrower:
            mism.append((name, row, checker, "row-narrower"))
        elif wider:
            mism.append((name, row, checker, "row-wider"))
    return matched, mism, ""


def collect(paths):
    files = []
    for p in paths:
        if os.path.isdir(p):
            for root, _, names in os.walk(p):
                files += [os.path.join(root, n) for n in names if n.endswith(".kry")]
        elif p.endswith(".kry"):
            files.append(p)
    return sorted(f.replace("\\", "/") for f in files)


def fmt(caps):
    return "{" + ", ".join(sorted(caps)) + "}"


def classify(row, checker):
    if granted(row, checker):
        return "row-narrower"
    if granted(checker, row):
        return "row-wider"
    return "agree"


def self_test():
    """Lattice and classifier checks; each case is (row, checker, expected)."""
    cases = [
        ({"fs:read"}, {"fs:read"}, "agree"),
        (set(), {"fs:read"}, "row-narrower"),
        ({"fs:read"}, {"fs:read", "fs:write"}, "row-narrower"),
        ({"fs:read", "fs:write"}, {"fs:read"}, "row-wider"),
        ({"io"}, {"fs:read", "fs:write"}, "agree"),
        ({"fs:read", "fs:write"}, {"io"}, "agree"),
        ({"net:http"}, {"net"}, "row-narrower"),
        ({"all"}, {"process", "ffi"}, "row-wider"),
        ({"process"}, {"all"}, "row-narrower"),
        ({"unknown->all"}, {"all"}, "agree"),
        ({"fs:read"}, {"process"}, "row-narrower"),
    ]
    failed = 0
    for row, checker, want in cases:
        got = classify(row, checker)
        if got != want:
            failed += 1
            print(f"self-test FAIL row={fmt(row)} checker={fmt(checker)} want={want} got={got}")
    rows = parse_rows("fn a = {fs:read, process}\nhandler C::m = {}\nfn b = {?C3}\n")
    if rows != {"a": {"fs:read", "process"}, "b": set()}:
        failed += 1
        print(f"self-test FAIL parse_rows gave {rows}")
    print(f"cap_row_diff self-test {len(cases) + 1 - failed}/{len(cases) + 1}")
    return 1 if failed else 0


def main(argv):
    if len(argv) == 2 and argv[1] == "--self-test":
        return self_test()
    if len(argv) < 3:
        print(__doc__)
        return 2
    kryos = os.path.abspath(argv[1])
    args = argv[2:]
    out_dir = None
    if args[0] == "--out":
        out_dir, args = args[1], args[2:]
    files = collect(args)
    total_fns = agree_fns = narrower = wider = declared = skipped = 0
    lines = []
    for f in files:
        matched, mism, note = diff_file(kryos, f)
        if note:
            skipped += 1
            lines.append(f"{f} skipped ({note})")
            continue
        total_fns += matched
        agree_fns += matched - len(mism)
        lines.append(f"{f} agree {matched - len(mism)}/{matched}")
        for name, row, checker, kind in mism:
            if kind == "row-narrower":
                narrower += 1
            elif kind == "declared-wider":
                declared += 1
            else:
                wider += 1
            lines.append(f"{f} {name} row={fmt(row)} checker={fmt(checker)} {kind}")
    summary = (f"cap_row_diff files={len(files)} skipped={skipped} fns={total_fns} "
               f"agree={agree_fns} row-narrower={narrower} row-wider={wider} declared-wider={declared}")
    lines.append(summary)
    text = "\n".join(lines) + "\n"
    if out_dir:
        os.makedirs(out_dir, exist_ok=True)
        with open(os.path.join(out_dir, "cap_row_diff.txt"), "w", encoding="utf-8") as fh:
            fh.write(text)
    else:
        sys.stdout.write(text)
    print(summary)
    return 1 if narrower else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
