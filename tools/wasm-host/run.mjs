#!/usr/bin/env node
// Kryos WASM host harness for Node (CI smoke + local runs).
//
// The Kryos `--backend wasm` modules import their runtime from the `env`
// host module (see examples/wasm_web_runner.html for the browser version
// of this contract). They are NOT WASI modules - `options.wasi` in
// kryos-codegen-wasm is unimplemented scaffolding - so wasmtime cannot run
// them ("unknown import: env::kryos_print_i64"). This harness provides the
// full env import surface in Node: prints go to stdout, browser-only
// functions (DOM / canvas / alert) are no-ops, and http/fetch return "".
//
// Usage: node tools/wasm-host/run.mjs <module.wasm>
//
// Conventions (mirroring the web runner):
//   - strings are (offset, len) pairs in linear memory
//   - a packed string/array handle is (BigInt(len) << 32n) | BigInt(offset)
//   - data segment at 0..N holds string literals; bump allocator above 16KB

import { readFileSync } from "node:fs";

const file = process.argv[2];
if (!file) {
  console.error("usage: node tools/wasm-host/run.mjs <module.wasm>");
  process.exit(2);
}

let memory;
let bumpPtr = 1 << 14;
// Host-side map storage: handle N -> maps[N-1] (a JS Map<string, bigint>).
const maps = [];
// Host-side array storage: handle N -> arrays[N-1] (a JS array of BigInt).
// Host-backed so push/pop mutate in place, matching the native backends.
const arrays = [];

function bumpAlloc(bytes) {
  const pageBytes = 65536;
  while (bumpPtr + bytes > (memory.buffer.byteLength / pageBytes) * pageBytes) {
    memory.grow(1);
  }
  const p = bumpPtr;
  bumpPtr = (bumpPtr + bytes + 7) & ~7;
  return p;
}

const asNum = (v) => (typeof v === "bigint" ? Number(v) : v);

function pack(offset, len) {
  return (BigInt(len) << 32n) | BigInt(offset);
}

function unpack(packed) {
  const p = BigInt(packed);
  return [Number(p & 0xffffffffn), Number(p >> 32n)];
}

function readStr(off, len) {
  return new TextDecoder("utf-8").decode(
    new Uint8Array(memory.buffer, asNum(off), asNum(len)),
  );
}

function readPacked(packed) {
  const [off, len] = unpack(packed);
  return readStr(off, len);
}

// ---- Owner ledger (KRYOS_WASM_OWN_LEDGER=1, module built with the same) ----
// The module reports retains and releases; the host keeps a reference count
// per handle and, on the last release, releases what the value holds (struct
// fields and tuple slots by the layout mask the module sent, array elements by
// the element code). At exit it prints the native `[alloc-stats]` lines.
// Tables: 1 = strings (packed handle), 2 = arrays / structs / tuples.
// Slot codes: 0 plain, 1 str, 2 array-table handle (2 bits per slot).
const LEDGER = process.env.KRYOS_WASM_OWN_LEDGER === "1";
const LAYOUT_ARRAY = 0, LAYOUT_STRUCT = 1;
const ledger = {
  entries: new Map(), // "table:handle" -> { rc, kind, tag, mask }
  counts: { box: [0, 0], str: [0, 0], arr: [0, 0] }, // [allocs, frees]
  overfree: 0, // a release or retain of a value already freed
  untracked: 0, // a release or retain of a heap handle the ledger never saw
};
const staticStrs = new Set(); // host-interned strings that are never freed

function ledgerAlloc(table, handle, kind, tag = LAYOUT_ARRAY, mask = 0n) {
  ledger.entries.set(`${table}:${BigInt(handle)}`, { rc: 1, kind, tag, mask: BigInt(mask) });
  ledger.counts[kind][0] += 1;
}

// The argument shape a ledger import must receive: `b` an i64 (BigInt), `n` an
// i32 (an integer Number; an integral f64 is indistinguishable and passes). A
// mismatch exits 3 with a `harness-error` line, which run_memdiff.py reports
// as `harness-error` instead of reading the crash as a missing report.
function ledgerShape(name, sig, args, kinds) {
  const ok = args.length === kinds.length && [...kinds].every((k, i) =>
    k === "b" ? typeof args[i] === "bigint" : Number.isInteger(args[i]));
  if (ok) return;
  console.error(`wasm-host: harness-error: ${name} expects ${sig}, got (${args.map((a) => typeof a).join(", ")}); not a ledger build`);
  process.exit(3);
}

// A string handle the ledger does not count: 0, a literal in the data
// segment (below the bump base), or a host-interned string.
function staticStr(h) {
  const [off] = unpack(h);
  return h === 0n || off < 1 << 14 || staticStrs.has(h);
}

function ledgerEntry(table, handle) {
  const h = BigInt(handle);
  if (h === 0n || (table === 1 && staticStr(h))) return null;
  const e = ledger.entries.get(`${table}:${h}`);
  if (!e) ledger.untracked += 1;
  return e ?? null;
}

function ledgerRetain(table, handle) {
  const e = ledgerEntry(table, handle);
  if (!e) return;
  if (e.rc <= 0) ledger.overfree += 1;
  else e.rc += 1;
}

function releaseSlot(code, v) {
  if (code === 1n) ledgerRelease(1, v);
  else if (code === 2n) ledgerRelease(2, v);
}

function ledgerRelease(table, handle) {
  const e = ledgerEntry(table, handle);
  if (!e) return;
  if (e.rc <= 0) {
    ledger.overfree += 1;
    return;
  }
  e.rc -= 1;
  if (e.rc > 0) return;
  ledger.counts[e.kind][1] += 1;
  if (table !== 2) return;
  const slots = arrays[asNum(handle) - 1];
  if (e.tag === LAYOUT_ARRAY) {
    if (e.mask !== 0n) for (const v of slots) releaseSlot(e.mask, v);
  } else {
    slots.forEach((v, i) => releaseSlot((e.mask >> BigInt(2 * i)) & 3n, v));
  }
}

function ledgerReport() {
  for (const kind of ["box", "str", "arr"]) {
    const [a, f] = ledger.counts[kind];
    process.stderr.write(`[alloc-stats] ${kind} allocs=${a} frees=${f} live=${a - f}\n`);
  }
  process.stderr.write(`[alloc-stats] overfree=${ledger.overfree}\n`);
  process.stderr.write(`[alloc-stats] untracked=${ledger.untracked}\n`);
}

function writeStr(s, isStatic = false) {
  const enc = new TextEncoder().encode(String(s));
  // At least one byte: an empty string must not share its packed handle
  // with the next allocation (the ledger keys entries by handle).
  const off = bumpAlloc(Math.max(1, enc.length));
  new Uint8Array(memory.buffer, off, enc.length).set(enc);
  const h = pack(off, enc.length);
  if (isStatic) staticStrs.add(h);
  else if (LEDGER) ledgerAlloc(1, h, "str");
  return h;
}

const out = (line) => process.stdout.write(line + "\n");

// JSON handles: parsed values live host-side in a table keyed by id.
const jsonTable = new Map();
let nextJsonId = 1n;

// Character interning: ensures kryos_string_char_at returns the same packed
// handle for the same byte value, so packed-i64 equality (used for string
// char comparison in split/contains) works correctly.
const charHandles = new Map();

const env = {
  // ---- printing ----
  kryos_print_i64: (v) => out(typeof v === "bigint" ? v.toString() : String(v)),
  kryos_print_f64: (v) => out(String(v)),
  kryos_print_str: (off, len) => out(readStr(off, len)),

  // ---- strings ----
  kryos_string_concat: (o1, l1, o2, l2) =>
    writeStr(readStr(o1, l1) + readStr(o2, l2)),
  kryos_string_length: (packed) => unpack(packed)[1],
  kryos_string_slice: (packed, start, end) => {
    const [off, len] = unpack(packed);
    const s = readStr(off, len);
    return writeStr(s.slice(asNum(start), asNum(end)));
  },
  kryos_string_char_at: (packed, idx) => {
    const [off, len] = unpack(packed);
    const i = asNum(idx);
    if (i < 0 || i >= len) return writeStr("");
    const byte = new Uint8Array(memory.buffer)[off + i];
    if (!charHandles.has(byte)) {
      charHandles.set(byte, writeStr(String.fromCharCode(byte), true));
    }
    return charHandles.get(byte);
  },
  kryos_string_retain: (packed) => packed,
  kryos_string_char_code: (packed) => {
    const [off, len] = unpack(packed);
    if (len === 0) return 0n;
    return BigInt(new Uint8Array(memory.buffer)[off]);
  },
  kryos_string_contains: (hay, needle) => {
    return readPacked(hay).includes(readPacked(needle)) ? 1n : 0n;
  },
  // Content equality, NOT packed-handle (offset,len) equality -- two
  // independently-built strings with the same bytes can live at different
  // offsets (only source-identical literals happen to intern to the same
  // offset), so a raw I64Eq on the packed value is a P0 silent-wrong-answer.
  kryos_string_eq: (a, b) => (readPacked(a) === readPacked(b) ? 1n : 0n),
  kryos_string_to_upper: (off, len) => writeStr(readStr(off, len).toUpperCase()),
  kryos_string_to_lower: (off, len) => writeStr(readStr(off, len).toLowerCase()),
  kryos_string_trim: (off, len) => writeStr(readStr(off, len).trim()),
  kryos_string_index_of: (ho, hl, no, nl) =>
    BigInt(readStr(ho, hl).indexOf(readStr(no, nl))),
  kryos_string_parse_int: (packed) => {
    const [off, len] = unpack(packed);
    const n = parseInt(readStr(off, len), 10);
    return BigInt(Number.isFinite(n) ? n : 0);
  },
  kryos_string_parse_float: (packed) => {
    const [off, len] = unpack(packed);
    const n = parseFloat(readStr(off, len));
    return Number.isFinite(n) ? n : 0;
  },

  // ---- arrays (8-byte i64 slots in linear memory) ----
  // ---- Arrays: host-backed (a JS array of BigInt per handle), so push/pop
  // MUTATE IN PLACE -- matching the native backends, where `push(arr, x)` with
  // the result discarded grows arr. Handle = 1-based index into `arrays`. ----
  kryos_array_new: (count) => {
    arrays.push(new Array(asNum(count)).fill(0n));
    return BigInt(arrays.length); // 1-based, nonzero
  },
  kryos_array_get: (handle, index) => arrays[asNum(handle) - 1][asNum(index)],
  kryos_array_set: (handle, index, value) => {
    arrays[asNum(handle) - 1][asNum(index)] = BigInt(value);
  },
  kryos_array_length: (handle) => arrays[asNum(handle) - 1].length,
  // ---- Maps (str-keyed, i64-valued). Handle = 1-based index into `maps`. ----
  kryos_map_new: () => {
    maps.push(new Map());
    return BigInt(maps.length); // 1-based, nonzero
  },
  kryos_map_insert_str: (handle, keyPacked, value) => {
    const m = maps[asNum(handle) - 1];
    const [off, len] = unpack(keyPacked);
    m.set(readStr(off, len), BigInt(value));
    return handle; // passthrough
  },
  kryos_map_get_str: (handle, keyPacked) => {
    const m = maps[asNum(handle) - 1];
    const [off, len] = unpack(keyPacked);
    const v = m.get(readStr(off, len));
    return v === undefined ? 0n : v;
  },
  kryos_map_has_str: (handle, keyPacked) => {
    const m = maps[asNum(handle) - 1];
    const [off, len] = unpack(keyPacked);
    return m.has(readStr(off, len)) ? 1n : 0n;
  },
  kryos_map_len: (handle) => maps[asNum(handle) - 1].size,
  // Integer-keyed map family (map<i64, V>). Keys normalized to BigInt so
  // insert/get/has agree on identity.
  kryos_map_insert: (handle, key, value) => {
    maps[asNum(handle) - 1].set(BigInt(key), BigInt(value));
    return handle; // passthrough (MIR assigns the call result to a temp)
  },
  kryos_map_get: (handle, key) => {
    const v = maps[asNum(handle) - 1].get(BigInt(key));
    return v === undefined ? 0n : v;
  },
  kryos_map_has: (handle, key) => (maps[asNum(handle) - 1].has(BigInt(key)) ? 1n : 0n),
  kryos_array_push: (handle, value) => {
    // In-place append (mutates the existing array), returns the SAME handle so
    // both `push(a, x)` (discarded) and `a = push(a, x)` (reassigned) work.
    arrays[asNum(handle) - 1].push(BigInt(value));
    return handle;
  },
  kryos_array_pop: (handle) => {
    const a = arrays[asNum(handle) - 1];
    return a.length === 0 ? 0n : a.pop();
  },

  // ---- JSON ----
  kryos_json_parse: (off, len) => {
    try {
      const id = nextJsonId++;
      jsonTable.set(id, JSON.parse(readStr(off, len)));
      return id;
    } catch {
      return 0n;
    }
  },
  kryos_json_stringify: (handle) => {
    const v = jsonTable.get(BigInt(handle));
    return writeStr(v === undefined ? "null" : JSON.stringify(v));
  },
  kryos_json_get_int: (handle, ko, kl) => {
    const v = jsonTable.get(BigInt(handle));
    const x = v ? v[readStr(ko, kl)] : 0;
    return BigInt(Number.isFinite(Number(x)) ? Math.trunc(Number(x)) : 0);
  },
  kryos_json_get_str: (handle, ko, kl) => {
    const v = jsonTable.get(BigInt(handle));
    const x = v ? v[readStr(ko, kl)] : "";
    return writeStr(x === undefined || x === null ? "" : String(x));
  },

  // ---- regex ----
  kryos_regex_test: (po, pl, so, sl) => {
    try {
      return new RegExp(readStr(po, pl)).test(readStr(so, sl)) ? 1n : 0n;
    } catch {
      return 0n;
    }
  },
  kryos_regex_replace: (po, pl, so, sl, ro, rl) => {
    try {
      return writeStr(
        readStr(so, sl).replace(new RegExp(readStr(po, pl), "g"), readStr(ro, rl)),
      );
    } catch {
      return writeStr(readStr(so, sl));
    }
  },

  // ---- to_string: convert i64/f64 to their decimal string representations ----
  kryos_to_string_i64: (v) => writeStr(typeof v === "bigint" ? v.toString() : String(Math.trunc(Number(v)))),
  kryos_to_string_f64: (v) => writeStr(String(v)),

  // ---- browser-only surface: no-ops / empty results under Node ----
  kryos_dom_set_text: () => {},
  kryos_dom_get_value: () => writeStr(""),
  kryos_alert: () => {},
  kryos_canvas_fill_rect: () => {},
  kryos_canvas_clear: () => {},
  kryos_fetch_text: () => writeStr(""),
  kryos_http_fetch: () => writeStr(""),

  // ---- owner ledger (imported only by a KRYOS_WASM_OWN_LEDGER=1 build) ----
  // Each import checks its argument shape first: a module that declares one
  // with other types is not a ledger build, and its counts would mean nothing.
  kryos_own_retain: (table, handle) => {
    ledgerShape("kryos_own_retain", "(i32, i64)", [table, handle], "nb");
    ledgerRetain(table, handle);
  },
  kryos_own_release: (table, handle) => {
    ledgerShape("kryos_own_release", "(i32, i64)", [table, handle], "nb");
    ledgerRelease(table, handle);
  },
  kryos_own_release_ne: (table, oldH, newH) => {
    ledgerShape("kryos_own_release_ne", "(i32, i64, i64)", [table, oldH, newH], "nbb");
    if (oldH !== newH) ledgerRelease(table, oldH);
  },
  // A fresh array / struct / tuple (an `array_new` the module now owns).
  kryos_own_layout: (handle, tag, mask) => {
    ledgerShape("kryos_own_layout", "(i64, i32, i64)", [handle, tag, mask], "bnb");
    const key = `2:${BigInt(handle)}`;
    const e = ledger.entries.get(key);
    if (e) {
      e.tag = tag;
      e.mask = BigInt(mask);
      return;
    }
    ledgerAlloc(2, handle, tag === LAYOUT_STRUCT ? "box" : "arr", tag, mask);
  },
};

const bytes = readFileSync(file);
const { instance } = await WebAssembly.instantiate(bytes, { env });
memory = instance.exports.memory;
bumpPtr = Math.max(bumpPtr, 1 << 14);

if (typeof instance.exports.main !== "function") {
  console.error("wasm-host: module exports no main()");
  process.exit(1);
}
instance.exports.main();
// Only after a normal return: a trap prints no report, which the memory
// differential reads as `nostats`, never as a clean run.
if (LEDGER) ledgerReport();
