#!/usr/bin/env python3
"""Ownership matrix generator (v1.4 ownership model, Task 1).

python tools/ownership_matrix/gen.py <outdir>  writes <row>.kry + <row>.expect
for every (producer, shape) row (row = "<producer>-<shape>"). Each program
evaluates the shaped producer once per consumer inside `body`, which main calls
ITERS times (ITERS = the program's last argument, default 200), and prints a
checksum plus the caller-held sources. The .expect line is this script's own
evaluation at ITERS = 200 under the language's value semantics: a kept array
written through never changes its source (A20), `push` grows its array in
place (CLAUDE.md #22).
"""
import os
import sys

ITERS = 200

ARR, STR, MAP = "[i64]", "str", "map<str, i64>"

# name: (type, setup lines (local to body / rh), expression, model value, in-body source check)
# The source check is (kryos expression, its value); None when the source lives in main / globals.
# "call", "push_local" are modelled in expect().
PRODUCERS = {
    "str_lit": (STR, [], '"lit"', "lit", None),
    "arr_lit": (ARR, [], "[7, 8, 9]", [7, 8, 9], None),
    "map_lit": (MAP, [], '{"k": 3, "j": 4}', {"k": 3, "j": 4}, None),
    "call": (ARR, [], "mk(n)", None, None),
    "local": (ARR, ["let loc: [i64] = [5, 6, 7]"], "loc", [5, 6, 7], ("loc[0] + len(loc)", 8)),
    "param": (ARR, [], "p", [21, 22, 23], None),
    "global": (ARR, [], "G", [11, 12], None),
    "field_local": (ARR, ["let sl = S { items: [41, 42] }"], "sl.items", [41, 42],
                    ("sl.items[0] + len(sl.items)", 43)),
    "field_param": (ARR, [], "ps.items", [31, 32], None),
    "nested_field": (ARR, [], "pq.s.items", [51, 52, 53], None),
    "elem_str": (STR, ['let ws: [str] = ["ab", "cde"]'], "ws[1]", "cde", ("len(ws[1]) + len(ws)", 5)),
    "elem_arr": (ARR, ["let wa: [[i64]] = [[4, 5], [6]]"], "wa[0]", [4, 5],
                 ("wa[0][0] + len(wa[0]) + len(wa)", 8)),
    "tuple_field": (ARR, ["let tp: ([i64], i64) = ([1, 2], 3)"], "tp.0", [1, 2],
                    ("tp.0[0] + len(tp.0) + tp.1", 6)),
    "map_get": (ARR, ['let mg: map<str, [i64]> = {"k": [3, 4]}'], 'mg["k"]', [3, 4],
                ('mg["k"][0] + len(mg["k"])', 5)),
    "push_local": (ARR, ["let mut pl: [i64] = [5, 6]"], "push(pl, 3)", None, None),
    "push_temp": (ARR, [], "push([5, 6], 3)", [5, 6, 3], None),
    "capture": (ARR, ["let cap: [i64] = [61, 62]", "let f = || cap"], "f()", [61, 62],
                ("cap[0] + len(cap)", 63)),
    "payload": (ARR, ["let o: Option<[i64]> = Some([8, 9])"], "match o { Some(y) => y, None() => [0] }",
                [8, 9], ("match o { Some(y) => y[0] + len(y), None() => 0 }", 10)),
    # round 52 F2: field reads rooted in something other than a local
    "field_global": (ARR, [], "GS.items", [71, 72], None),
    "field_call": (ARR, [], "mks().items", [81, 82], None),
    "field_elem": (ARR, ["let sa: [S] = [S { items: [91, 92] }]"], "sa[0].items", [91, 92],
                   ("sa[0].items[0] + len(sa[0].items)", 93)),
    "field_tuple": (ARR, ["let ts: (S, i64) = (S { items: [95, 96] }, 1)"], "ts.0.items", [95, 96],
                    ("ts.0.items[0] + len(ts.0.items) + ts.1", 98)),
}

FRESH = {ARR: "[n, 1, 2]", STR: '"g" + to_string(n)', MAP: '{"k": n, "j": 1}'}
HOLDER = {ARR: "HA", STR: "HS", MAP: "HM"}

SHAPES = ["bare", "if_fresh", "if_both", "match_arm", "nested_if", "match_in_if", "block", "if_let_side"]

# `while false { }` ends the block-local statement so a producer that starts with `[`
# cannot continue it as an index (CLAUDE.md hard rule 1).
SEP = "while false {\n}"


def shape_src(shape, P, F):
    if shape == "bare":
        return P
    if shape == "if_fresh":
        return f"if c {{ {P} }} else {{ {F} }}"
    if shape == "if_both":
        return f"if c {{ {P} }} else {{ {P} }}"
    if shape == "match_arm":
        return f"match n % 3 {{ 0 => {F}, 1 => {P}, _ => {F} }}"
    if shape == "nested_if":
        return f"if c {{ if d {{ {P} }} else {{ {F} }} }} else {{ {F} }}"
    if shape == "match_in_if":
        return f"if c {{ match n % 3 {{ 0 => {F}, _ => {P} }} }} else {{ {F} }}"
    if shape == "block":
        return "{\nlet t = 1\n" + SEP + "\n" + P + "\n}"
    if shape == "if_let_side":
        return "if c {\nlet t = [1, 2]\n" + SEP + "\n" + P + "\n} else { " + F + " }"
    raise ValueError(shape)


def taken(shape, n):
    c, d = n % 2 == 0, n % 3 == 0
    return {
        "bare": True, "if_both": True, "block": True, "if_fresh": c, "if_let_side": c,
        "match_arm": n % 3 == 1, "nested_if": c and d, "match_in_if": c and n % 3 != 0,
    }[shape]


def ck_src(ty, x):
    if ty == ARR:
        return f"{x}[0] + len({x})"
    if ty == STR:
        return f"len({x})"
    return f'{x}["k"] + len({x})'


def ck_val(ty, v):
    if ty == ARR:
        return v[0] + len(v)
    if ty == STR:
        return len(v)
    return v["k"] + len(v)


def fmt(ty, v):
    if ty == ARR:
        return "[" + ", ".join(str(e) for e in v) + "]"
    if ty == STR:
        return v
    return "{" + ", ".join(f'"{k}": {e}' for k, e in v.items()) + "}"


def wt(ty, prod):
    """Write-through after keeping: arrays only (map values are outside A20, str is immutable,
    a kept `push` on a caller-held array aliases it by definition, CLAUDE.md #22)."""
    return ty == ARR and prod != "push_local"


def program(prod, shape):
    ty, setup, P, _, src = PRODUCERS[prod]
    F = FRESH[ty]
    S1 = shape_src(shape, P, F)
    prolog = ["let c = n % 2 == 0", "let d = n % 3 == 0"] + setup
    sig = "n: i64, p: [i64], ps: S, pq: Q"
    w = wt(ty, prod)
    b = prolog + ["let mut acc = 0"]

    def keep(name):
        if w:
            b.append(f"{name}[0] = {name}[0] + 7")
        b.append(f"acc = acc + {ck_src(ty, name)}")

    # `// consumer: <name>` opens each consumer unit (tools/ownership_matrix/isolate.py splits on it).
    def unit(name):
        b.append(f"// consumer: {name}")

    unit("let")
    b.append(f"let mut v1 = {S1}")
    keep("v1")
    unit("assign")
    b.append(f"let mut v2 = {F}")
    b.append(f"v2 = {S1}")
    keep("v2")
    unit("return")
    b.append("let mut v3 = rh(n, p, ps, pq)")
    keep("v3")
    unit("fn_arg")
    b.append(f"acc = acc + ua({S1})")
    unit("builtin_len")
    b.append(f"acc = acc + len({S1})")
    unit("push_value")
    b.append(f"let mut bag: [{ty}] = []")
    b.append(f"bag = push(bag, {S1})")
    b.append(f"acc = acc + {ck_src(ty, 'bag[0]')}")
    unit("index_store")
    b.append(f"let mut slot: [{ty}] = [{F}]")
    b.append(f"slot[0] = {S1}")
    b.append(f"acc = acc + {ck_src(ty, 'slot[0]')}")
    unit("struct_field")
    b.append(f"let h = {HOLDER[ty]} {{ v: {S1} }}")
    b.append(f"acc = acc + {ck_src(ty, 'h.v')}")
    unit("map_value")
    b.append(f'let mm = {{"q": {S1}}}')
    b.append(f"acc = acc + {ck_src(ty, 'mm[\"q\"]')}")
    unit("interp")
    b.append(f'let s = "<{{ {S1} }}>"')
    b.append("acc = acc + len(s)")
    unit("method")
    b.append(f"acc = acc + ({S1}).len()")
    if ty == ARR:
        unit("for_iter")
        b.append(f"for e in {S1} {{\nacc = acc + e\n}}")
        unit("index_base")
        b.append(f"acc = acc + ({S1})[0]")
    if ty == MAP:
        unit("index_base")
        b.append(f'acc = acc + ({S1})["k"]')
    unit("push_temp_base")
    b.append(f"let hs = push([{F}], {S1})")
    b.append(f"acc = acc + len(hs) + {ck_src(ty, 'hs[1]')}")
    unit("end")
    if src:
        b.append(f"acc = acc + {src[0]}")
    if prod == "push_local":
        b.append("acc = acc + len(pl)")
    b.append("return acc")

    out = [
        "use std::option::{Option, Some, None}",
        "struct S { items: [i64] }",
        "struct Q { s: S }",
        "struct HA { v: [i64] }",
        "struct HS { v: str }",
        "struct HM { v: map<str, i64> }",
        "let G: [i64] = [11, 12]",
        "let GS = S { items: [71, 72] }",
        "fn mk(n: i64) -> [i64] {", "return [n, 4, 5]", "}",
        "fn mks() -> S {", "return S { items: [81, 82] }", "}",
        f"fn ua(x: {ty}) -> i64 {{", f"return {ck_src(ty, 'x')}", "}",
        f"fn rh({sig}) -> {ty} {{", *prolog, f"return {S1}", "}",
        f"fn body({sig}) -> i64 {{", *b, "}",
        "fn main() {",
        "let a = args()",
        "let mut it = 200",
        "if len(a) > 1 {",
        "it = parse_int(a[len(a) - 1])",
        "}",
        "let pa: [i64] = [21, 22, 23]",
        "let psv = S { items: [31, 32] }",
        "let pqv = Q { s: S { items: [51, 52, 53] } }",
        "let mut total = 0",
        "let mut n = 0",
        "while n < it {",
        "total = total + body(n, pa, psv, pqv)",
        "n = n + 1",
        "}",
        'println("{total} {pa[0]} {len(pa)} {psv.items[0]} {pqv.s.items[0]} {G[0]} {GS.items[0]}")',
        "}",
    ]
    return indent("\n".join(out)) + "\n"


def indent(src):
    """Re-indent by brace depth (cosmetic: the generated source is read by people triaging a red row)."""
    res, stack = [], ["code"]  # modes: code / str / interp (code inside a string)
    for ln in src.split("\n"):
        s = ln.strip()
        depth = sum(1 for m in stack if m in ("brace", "interp"))
        lead = depth - (1 if s.startswith("}") and stack[-1] != "str" else 0)
        res.append("    " * max(lead, 0) + s)
        i = 0
        while i < len(s):
            ch, top = s[i], stack[-1]
            if top == "str":
                if ch == "\\":
                    i += 1
                elif ch == "{" and s[i + 1:i + 2] == "{":
                    i += 1
                elif ch == "{":
                    stack.append("interp")
                elif ch == '"':
                    stack.pop()
            elif ch == '"':
                stack.append("str")
            elif ch == "{":
                stack.append("brace")
            elif ch == "}" and len(stack) > 1:
                stack.pop()
            i += 1
    return "\n".join(res)


def expect(prod, shape):
    ty, _, _, val, src = PRODUCERS[prod]
    w = wt(ty, prod)
    total = 0
    for n in range(ITERS):
        pl = [5, 6]

        def ev(own_pl=None):
            if not taken(shape, n):
                return {ARR: [n, 1, 2], STR: "g" + str(n), MAP: {"k": n, "j": 1}}[ty]
            if prod == "call":
                return [n, 4, 5]
            if prod == "push_local":
                tgt = pl if own_pl is None else own_pl
                tgt.append(3)
                return list(tgt)
            return val.copy() if isinstance(val, (list, dict)) else val

        def kept(v):
            if w:
                v = list(v)
                v[0] += 7
            return ck_val(ty, v)

        acc = 0
        acc += kept(ev())                 # let
        acc += kept(ev())                 # assignment
        acc += kept(ev(own_pl=[5, 6]))    # return from helper (its own setup)
        acc += ck_val(ty, ev())           # user fn arg
        acc += len(ev())                  # builtin len
        acc += ck_val(ty, ev())           # push value
        acc += ck_val(ty, ev())           # index store
        acc += ck_val(ty, ev())           # struct literal field
        acc += ck_val(ty, ev())           # map literal value
        acc += len("<" + fmt(ty, ev()) + ">")  # interpolation
        acc += len(ev())                  # method receiver
        if ty == ARR:
            acc += sum(ev())              # for iterable
            acc += ev()[0]                # index base
        if ty == MAP:
            acc += ev()["k"]              # index base
        acc += 2 + ck_val(ty, ev())       # push onto a temporary literal
        if src:
            acc += src[1]
        if prod == "push_local":
            acc += len(pl)
        total += acc
    return f"{total} 21 3 31 51 11 71"


EXTRA = os.path.join(os.path.dirname(os.path.abspath(__file__)), "extra")


def main():
    out = sys.argv[1]
    os.makedirs(out, exist_ok=True)
    n = 0
    for prod in PRODUCERS:
        for shape in SHAPES:
            row = f"{prod}-{shape}"
            with open(os.path.join(out, row + ".kry"), "w", newline="\n") as fh:
                fh.write(program(prod, shape))
            with open(os.path.join(out, row + ".expect"), "w", newline="\n") as fh:
                fh.write(expect(prod, shape) + "\n")
            n += 1
    # Hand-written rows (extra/<row>.kry + <row>.expect): verifier findings outside the generated
    # axes (value-type branch slots, `for` tuple patterns, shadowed parameters). Same contract:
    # ITERS is the last argument, the .expect line is the output at ITERS = 200.
    for name in sorted(os.listdir(EXTRA)) if os.path.isdir(EXTRA) else []:
        if name.endswith(".kry"):
            row = name[:-4]
            for ext in (".kry", ".expect"):
                with open(os.path.join(EXTRA, row + ext), encoding="utf-8") as src:
                    text = src.read().replace("\r\n", "\n")
                with open(os.path.join(out, row + ext), "w", newline="\n") as fh:
                    fh.write(text)
            n += 1
    print(f"{n} rows")


if __name__ == "__main__":
    main()
