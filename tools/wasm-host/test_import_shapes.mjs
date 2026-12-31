// Host checks no compiler can produce on demand: a hand-assembled module that
// imports the owner-ledger functions with a given signature (memdiff M6, M7).
// Run: node tools/wasm-host/test_import_shapes.mjs  (exit 0 = pass)
import { spawnSync } from "node:child_process";
import { mkdtempSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..", "..");
const HOST = join(ROOT, "tools", "wasm-host", "run.mjs");
const RUNNER = join(ROOT, "examples", "wasm_runner.js");
const T = { i32: 0x7f, i64: 0x7e, f64: 0x7c };

const uleb = (n) => { const o = []; do { let b = n & 0x7f; n >>>= 7; if (n) b |= 0x80; o.push(b); } while (n); return o; };
const sleb = (n) => { const o = []; for (;;) { const b = n & 0x7f; n >>= 7; if ((n === 0 && !(b & 0x40)) || (n === -1 && (b & 0x40))) { o.push(b); return o; } o.push(b | 0x80); } };
const str = (s) => [...uleb(s.length), ...Buffer.from(s)];
const section = (id, body) => [id, ...uleb(body.length), ...body];
const vec = (items) => [...uleb(items.length), ...items.flat()];
const konst = (t, v) => t === "i32" ? [0x41, ...sleb(v)] : t === "i64" ? [0x42, ...sleb(v)]
  : [0x44, ...new Uint8Array(new Float64Array([v]).buffer)];

// `calls`: [[name, [[type, value], ...]], ...]; main calls each import once, in order.
function module(calls) {
  const types = calls.map(([, args]) => [0x60, ...vec(args.map(([t]) => [T[t]])), 0]);
  types.push([0x60, 0, 0]);
  const imports = calls.map(([name], i) => [...str("env"), ...str(name), 0, ...uleb(i)]);
  const code = [0, ...calls.flatMap(([, args], i) => [...args.flatMap(([t, v]) => konst(t, v)), 0x10, ...uleb(i)]), 0x0b];
  return Uint8Array.from([0, 0x61, 0x73, 0x6d, 1, 0, 0, 0,
    ...section(1, vec(types)), ...section(2, vec(imports)),
    ...section(3, vec([uleb(calls.length)])), ...section(5, vec([[0, 1]])),
    ...section(7, vec([[...str("memory"), 2, 0], [...str("main"), 0, ...uleb(calls.length)]])),
    ...section(10, vec([[...uleb(code.length), ...code]]))]);
}

const dir = mkdtempSync(join(tmpdir(), "kryos_shapes_"));
let fail = 0;
function check(name, script, calls, want) {
  const f = join(dir, `${name}.wasm`);
  writeFileSync(f, module(calls));
  const r = spawnSync(process.execPath, [script, f], { encoding: "utf8", env: { ...process.env, KRYOS_WASM_OWN_LEDGER: "1" } });
  const ok = r.status === want.rc && want.err.test(r.stderr);
  fail += !ok;
  console.log(`  ${ok ? "ok  " : "FAIL"}  ${name}: rc=${r.status}` + (ok ? "" : ` stderr=${JSON.stringify(r.stderr.slice(0, 300))}`));
}

const LAYOUT_OK = ["kryos_own_layout", [["i64", 70000], ["i32", 0], ["i64", 0]]];
const RELEASE_OK = ["kryos_own_release", [["i32", 2], ["i64", 70000]]];
// M6: a module whose ledger imports have the wrong shape is a harness error, never a crash.
check("layout-f64", HOST, [["kryos_own_layout", [["f64", 1.5], ["i32", 0], ["f64", 0.5]]]],
  { rc: 3, err: /wasm-host: harness-error: kryos_own_layout/ });
check("release-i32-handle", HOST, [["kryos_own_release", [["i32", 2], ["i32", 7]]]],
  { rc: 3, err: /wasm-host: harness-error: kryos_own_release/ });
check("layout-ok", HOST, [LAYOUT_OK, RELEASE_OK], { rc: 0, err: /\[alloc-stats\] arr allocs=1 frees=1 live=0/ });
// M7: a ledger build links in the example runner (the ledger imports are no-ops there).
check("runner-links-ledger", RUNNER, [LAYOUT_OK, RELEASE_OK], { rc: 0, err: /^$/ });

rmSync(dir, { recursive: true, force: true });
console.log(`wasm-host import shapes: ${fail ? "FAIL" : "PASS"} -- ${4 - fail}/4`);
process.exit(fail ? 1 : 0);
