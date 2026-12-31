"""Assertions for tests/json_diagnostics_gate.sh (v1.5 P3).

Usage: python check_json.py <case> <stdout-file> <rc> [extra...]
Each case checks one `kryos ... --message-format=json` stream. Exit 0 = pass;
otherwise prints why and exits 1.
"""
import json
import sys

case, path, rc = sys.argv[1], sys.argv[2], int(sys.argv[3])
extra = sys.argv[4:]
raw = open(path, encoding="utf-8").read()


def fail(msg):
    print(f"FAIL {case}: {msg}\n--- stream ---\n{raw[:2000]}")
    sys.exit(1)


lines = raw.splitlines()
objs = []
prog_out = []
seen_summary = False
for ln in lines:
    if seen_summary:
        prog_out.append(ln)
        continue
    try:
        o = json.loads(ln)
    except ValueError:
        fail(f"not JSON before the summary: {ln!r}")
    if o.get("schema") != 1:
        fail(f"schema != 1: {ln}")
    objs.append(o)
    if o.get("type") == "summary":
        seen_summary = True
if not seen_summary:
    fail("no summary line")
summary = objs[-1]
diags = [o for o in objs if o.get("type") == "diagnostic"]
if summary["shown"] != len(diags):
    fail(f"summary.shown {summary['shown']} != {len(diags)} diagnostic lines")
for d in diags:
    for key in ("level", "code", "message", "rule", "span", "labels", "notes",
                "inferred_caps", "missing_caps", "suggested_fixes"):
        if key not in d:
            fail(f"diagnostic lacks {key}: {d}")


def one(code):
    hits = [d for d in diags if d["code"] == code]
    if len(hits) != 1:
        fail(f"expected one {code}, got {[d['code'] for d in diags]}")
    return hits[0]


if case == "type_err":
    if rc != 1 or summary["success"] or summary["errors"] != 1:
        fail(f"rc={rc} summary={summary}")
    d = one("E0100")
    sp = d["span"]
    if (sp["file"].replace("\\", "/").split("/")[-1], sp["line"], sp["column"]) != ("type_err.kry", 2, 5):
        fail(f"span {sp}")
    if d["rule"] != "type mismatch" or d["explain"] != "kryos explain E0100":
        fail(f"rule/explain {d['rule']} {d['explain']}")
    if not d["labels"] or not d["labels"][0]["primary"]:
        fail("labels")
elif case == "typo":
    d = one("E0102")
    fixes = [f for f in d["suggested_fixes"] if f["replacement"] == "to_string"]
    if not fixes or fixes[0]["span"]["line"] != 3:
        fail(f"no to_string fix on line 3: {d['suggested_fixes']}")
elif case == "cap_missing":
    d = one("E0507")
    if d["inferred_caps"] != ["fs:read"] or d["missing_caps"] != ["fs:read"]:
        fail(f"caps {d['inferred_caps']} {d['missing_caps']}")
    fx = d["suggested_fixes"]
    if len(fx) != 1 or fx[0]["replacement"] != "@capabilities(fs:read) ":
        fail(f"fixes {fx}")
    # Apply the fix to the source given as extra[0], write extra[1].
    src = open(extra[0], encoding="utf-8", newline="").read().encode("utf-8")
    sp = fx[0]["span"]
    out = src[: sp["byte_start"]] + fx[0]["replacement"].encode() + src[sp["byte_end"]:]
    open(extra[1], "wb").write(out)
elif case == "cap_annotated":
    d = one("E0505")
    if d["inferred_caps"] != ["fs:read", "net:http"] or d["missing_caps"] != ["fs:read"]:
        fail(f"caps {d['inferred_caps']} {d['missing_caps']}")
    if d["suggested_fixes"][0]["replacement"] != "@capabilities(fs:read, net:http)":
        fail(f"fixes {d['suggested_fixes']}")
elif case == "clean":
    if rc != 0 or diags or not summary["success"]:
        fail(f"rc={rc} diags={len(diags)} summary={summary}")
elif case == "run_ok":
    if rc != 3 or not summary["success"] or diags:
        fail(f"rc={rc} summary={summary}")
    if prog_out != ['ok "quoted" é']:
        fail(f"program output after the summary: {prog_out}")
elif case == "same_diags":
    # extra[0]: another stream; its diagnostic lines must equal these.
    other = [json.loads(l) for l in open(extra[0], encoding="utf-8").read().splitlines()]
    od = [o for o in other if o.get("type") == "diagnostic"]
    if [(d["code"], d["span"]) for d in od] != [(d["code"], d["span"]) for d in diags]:
        fail(f"diagnostics differ from {extra[0]}")
elif case == "apply_fix":
    # extra: <source> <out> <code-prefix>. Apply the first edit of the first
    # diagnostic with that code; it must have one.
    d = next((d for d in diags if (d["code"] or "").startswith(extra[2])), None)
    edits = [f for f in (d or {}).get("suggested_fixes", []) if f["span"] and f["replacement"] is not None]
    if not edits:
        fail(f"no edit for {extra[2]}")
    src = open(extra[0], encoding="utf-8", newline="").read().encode("utf-8")
    sp = edits[0]["span"]
    out = src[: sp["byte_start"]] + edits[0]["replacement"].encode() + src[sp["byte_end"]:]
    open(extra[1], "wb").write(out)
elif case == "no_edit":
    # extra: <code>. That diagnostic exists and offers no mechanical edit,
    # and inferred_caps never contains `all`.
    d = one(extra[0])
    if any(f["replacement"] is not None for f in d["suggested_fixes"]):
        fail(f"unexpected edit {d['suggested_fixes']}")
    if "all" in d["inferred_caps"]:
        fail(f"inferred_caps contains all: {d['inferred_caps']}")
elif case == "early_err":
    if rc == 0 or summary["success"] or summary["errors"] != 1 or len(diags) != 1:
        fail(f"rc={rc} summary={summary} diags={len(diags)}")
else:
    fail("unknown case")
print(f"ok {case}")
