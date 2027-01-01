# Kryos Language Reference

Authoritative spec of the Kryos language as implemented in the compiler at
this commit. Lighter than a formal standard, more rigorous than a tutorial.

> Numbered chapters (`01-...` through `15-...`) are tutorial-style; this
> file is the **reference**. When tutorials and reference disagree, the
> reference wins. When the reference and compiler disagree, that's a bug - 
> please file it.

## Table of contents

1. [Lexical structure](#1-lexical-structure)
2. [Types](#2-types)
3. [Expressions](#3-expressions)
4. [Statements & control flow](#4-statements--control-flow)
5. [Declarations](#5-declarations)
6. [Pattern matching](#6-pattern-matching)
7. [Ownership and drop order](#7-ownership-and-drop-order)
8. [Integer overflow](#8-integer-overflow)
9. [Concurrency](#9-concurrency)
10. [Unsafe code](#10-unsafe-code)
11. [Modules and visibility](#11-modules-and-visibility)
12. [Runtime panics](#12-runtime-panics)
13. [Conformance checklist](#13-conformance-checklist)

---

## 1. Lexical structure

### 1.1 Source encoding

Source files are UTF-8. The `.kry` extension is conventional; the compiler
accepts any text file passed as input.

### 1.2 Line breaks

Kryos has no semicolons. In practice you write **one statement per line**,
and that is the recommended style. Under the hood, though, statement
boundaries are **grammar-driven, not strictly line-based**: the parser
extends the current expression as far as the grammar allows, then starts a
new statement. Two consequences follow:

- **A trailing binary operator, comma, or open bracket (`(`, `[`, `{`)
  continues the expression onto the next line** - this is how you break a
  long expression across lines.
- **A new line that *begins* with an infix operator also continues the
  previous line** (the ASI-class trap): `let a = 5` followed by a line
  `+ 3` parses as `let a = 5 + 3`. Never begin a line with a binary
  operator, unary `-`, `(`, or `[` unless you intend continuation. Because
  boundaries are grammar-driven, a single space can also separate two
  complete statements on one physical line (`let a = 1  let b = 2`) - legal
  but avoid it for readability.

The lexer emits a hint if it sees a `;`:

```
note: Kryos does not use semicolons; line breaks terminate statements
```

### 1.3 Comments

<!-- docs-example: skip -->
```kryos
// single-line comment
/// doc comment, attached to the following declaration
/* block comment */
/* block comments /* nest */ correctly */
```

Block comments (`/* ... */`) are supported and nest. (The self-host compiler
source avoids them by convention, but the language accepts them.)

### 1.4 Identifiers

Identifiers match `[A-Za-z_][A-Za-z0-9_]*`. Identifiers starting with `_`
are still legal but suppress unused-variable warnings.

### 1.5 Keywords (reserved)

```
fn  let  mut  if  elif  else  while  for  in  loop  break  continue
return  match  struct  enum  trait  impl  actor  trait  pub  use  as
async  await  spawn  chan  send  recv  unsafe  extern  Self  self
true  false
```

### 1.6 Literals

| Form         | Type     | Examples                              |
| ------------ | -------- | ------------------------------------- |
| Integer      | `i64`    | `0`, `42`, `1_000_000`, `0x1f`, `0b101` |
| Float        | `f64`    | `1.0`, `3.14`, `1e6`, `1.5e-3`        |
| Bool         | `bool`   | `true`, `false`                       |
| String       | `str`    | `"hello"`, `"line\n"`                 |
| Char (i64)   | `i64`    | `'A'`, `'\n'`                         |
| Array        | `[T]`    | `[1, 2, 3]`, `[]`                     |
| Map          | `map<K,V>` | `{1: "a", 2: "b"}`                  |

String escapes: `\n`, `\r`, `\t`, `\\`, `\"`, `\0`, `\x{NN}`. Numeric
literals may contain `_` as a digit separator anywhere except the first
position.

---

## 2. Types

### 2.1 Primitive types

| Type | Width | Range |
| --- | --- | --- |
| `i8`, `i16`, `i32`, `i64` | 8/16/32/64 bits | signed two's complement |
| `u8`, `u16`, `u32`, `u64` | 8/16/32/64 bits | unsigned |
| `f32`, `f64` | 32/64 bits | IEEE 754 |
| `bool` | 1 bit (stored as 8) | `true` / `false` |
| `str` | heap object | UTF-8 byte sequence |
| `chan` | heap handle | MPMC channel |
| `()` | 0 bits | unit |

### 2.2 Compound types

- **Array**: `[T]` - heap-allocated, dynamically sized.
- **Map**: `map<K, V>` - hash map, K must be hashable. Reading a missing key
  `m[k]` gives V's default value (`0`, `""`, `false`, `[]`, `{}`, a struct of
  defaults, an enum's payload-free variant such as `None`) without inserting
  it; test presence with `contains(m, k)`. A field store through a missing
  key (`m[k].f = v`) inserts the default first, like `m[k] = ..`. Residual: a
  missing key of an array- or map-valued map reads a null handle, so writes
  to the value read (`let mut inner = mm[k]; inner[x] = 1`) are lost --
  check `contains` first.
- **Tuple**: `(T1, T2, ...)` - fixed-arity, heap-allocated. Destructured by
  `let (a, (b, c)) = t`, in `for (a, b) in xs`, and in match patterns, at any
  nesting depth.
- **Struct**: nominal record with named fields. Declared with `struct`.
- **Enum**: tagged union with named variants. Declared with `enum`.
- **Option<T>**: `Option::Some(T)` or `Option::None`.
- **Result<T, E>**: `Result::Ok(T)` or `Result::Err(E)`.

### 2.3 Function types

```kryos
fn(i64, i64) -> i64           // function pointer type
async fn(str) -> Result<str>  // async function
fn() -> str @ {fs:read}       // with a capability row (v1.6)
fn(i64) -> i64 @ {}           // a pure function value
```

```
fn_type  := "async"? "fn" "(" (type ("," type)*)? ")" ("->" type)? cap_row?
cap_row  := "@" "{" (capability ("," capability)*)? "}"
```

A capability row bounds what a value of the type may do: every value stored
into it must stay within the row (`E0507`), and calling it charges the row.
`capability` is any name `@capabilities(..)` accepts (`fs:read`, `io`, `net`,
...). Rows are erased after type checking. See `docs/10-capabilities.md`.

### 2.4 References

`&T` is a shared reference; `&mut T` is exclusive. There is no lifetime
syntax; instead a reference is held to the frame that made it. A reference
may be held only by a plain `let` initialized with `&name` (or with another
reference binding) and by a parameter declared `&T` / `&mut T`. A reference
in a return type, struct field, enum payload, module-level value, container,
tuple, `Option`, closure type (a closure's return type included) or generic
argument, produced by a block / `if` / `match`, or assigned to an existing
reference variable is `E0110`. A closure, `spawn` or `parallel for` body that
names a reference from outside it is `E0110`, and so is `&G` of a
module-level value (bind it to a local first). While a `let` reference to
`x` is in scope, or a call argument is `&x`, assigning `x` is `E0110`. A call
that passes `&mut x` may not pass `x` by reference in another argument (`f(&x,
&mut x)` is `E0110`).
`*r` gives an independent copy of the value, so a field or element store
through a reference (`r.f = v`, `(*r).f = v`, `(*r)[0] = v`) is `E0110`: copy
the value out, change the copy and store it back with `*r = c`. The copy is
shallow for arrays and maps, as for a struct parameter: an array or map
reached through a reference is the caller's own, so `push(r.xs, v)`, `pop`,
`map_delete(r.m, k)` and a function that writes the array it is passed change
the caller's value (through `&T` as well). A generic type parameter cannot
be a reference: a generic call whose `T` binds to a reference, or to a type
holding one, is `E0110` at the call (pass the value; parameters are borrows
already). `&mut` borrows only a variable by name: `&mut xs[0]`, `&mut p.f`
and `&mut m["k"]` are `E0110` (`&` of a place stays legal and reads a
snapshot). A reference cannot be printed or compared directly (`println(r)`,
`to_string(r)`, `assert_eq(r, s)`, `a == b` on references are `E0110`); use
the value, `*r`.

### 2.5 Generics

Generic parameters go in `<>` after the item name:

```kryos
fn first<T>(arr: [T]) -> T { return arr[0] }
struct Box<T> { value: T }
trait Show<T> { fn show(self) -> str }
```

Trait bounds use `: Trait`:

```kryos
fn print_all<T: Show>(items: [T]) { ... }
```

### 2.6 Type inference

Local `let` bindings infer from the initializer. Function parameters and
return types must be explicit. The inference algorithm is local
Hindley-Milner with no global constraint propagation.

---

## 3. Expressions

Operator precedence, lowest to highest. All operators are left-associative
except `**` (right) and the assignment `=` (right).

| Level | Operators |
| --- | --- |
| 1 | `=` (assign), `+=`, `-=`, `*=`, `/=`, `%=` |
| 2 | `or` |
| 3 | `and` |
| 4 | `not` (prefix) |
| 5 | `==`, `!=`, `<`, `<=`, `>`, `>=` |
| 6 | `|`, `^` (bitwise or, xor) |
| 7 | `&` (bitwise and) |
| 8 | `<<`, `>>` |
| 9 | `+`, `-` |
| 10 | `*`, `/`, `%` |
| 11 | `**` (power) |
| 12 | `as` (type cast), unary `-`, `+`, `!` |
| 13 | `.` (field), `[]` (index), `()` (call) |

### 3.0 Equality

`==` and `!=` compare by value for every type: numbers and `bool` by value,
`str` by content, structs, enums and tuples field by field, arrays element by
element (same length, pairwise `==`), and maps by size plus every key of the
left map present in the right with an `==` value. Nesting composes (`[[str]]`,
a struct with an array field, `map<str, [i64]>`). The ordering operators
`<`, `<=`, `>`, `>=` are defined only for numbers, `str`, `char` and `bool`.

### 3.1 Casts

`expr as T` for primitive numeric and pointer conversions. There are no
implicit conversions between other types, but the checker does accept an integer of one width
where another integer width is expected (`let w: i64 = u` with `u: u8`, an argument, a return, a field, a tuple element), and
converts the value at that point (one coercion step, whatever the position: `let`, assignment, argument including the
`min` / `max` builtins, `return`, closure result, struct / enum / `Option` / `Result` payload, array and map element, nested
tuple, a tuple that also holds floats, bools or strings): a narrower target truncates, a wider target extends by the SOURCE's
signedness (`u8` 200 is 200 as an `i64`, `i8` -1 is -1), on both backends. An integer LITERAL that does not fit the narrower
type it flows into is a compile error, `E0111`, in every one of those positions (`let t: (i32, i32) = (5000000000, 1)`,
`P { b: 70000 }` for a `u16` field, `return 300` from a `u8` function, `[1, 2, 256]` as `[u8]`, `E.A(300)` for a `u8`
payload, and a negative literal into an unsigned type); write `300 as u8` when
truncation is intended. An integer literal that is an operand of a comparison next to a narrow integer operand and does NOT fit that operand's type WIDENS the operation instead of truncating (decision D1): the narrow operand widens to 64 bits with it. In arithmetic (`+ - * / %`) such a literal is `E0111` (v1.4 G1b replaced D1 widening there): `a + 300` with `a: u8` is rejected whatever slot it lands in (`let c: i64 = a + 300`, `let d = a + 300`, `let c: u8 = a + 300`); write `(a as i64) + 300`. A comparison (`a == 300`, `b < 1000`) is evaluated at 64 bits, compares the mathematical values, and never errors (`a == 300` is `false` for any `u8` `a`). The one exception to "a comparison never errors": a comparison of a 64-bit operand against an integer literal that no value of that type can equal (an `i64` operand against a literal above `i64::MAX` or below `i64::MIN`; a `u64` operand against a negative literal or one above `u64::MAX`) is `E0111`, because a 64-bit comparison converts nothing and the answer would be a wrong constant; compare as the other 64-bit type (`x as i64`) or drop the comparison. A literal that FITS the operand's type keeps the operand's width as before (`b + 100` with `b: u8` is a `u8` add, which traps at run time if the sum leaves `u8`, section 8). Bitwise operators, shifts and compound assignment (`a += 300`) have no wider context and stay `E0111`, and so does a literal above `i64::MAX` next to a narrow operand (there is no wider type to widen into). The builtins `min` / `max` follow the same rule: `min(300, a)` and `max(a, 300)` both widen the call (they compare at 64 bits), and the result then flows into its slot with the normal checks (`let x: u8 = min(300, a)` is `E0111`, `let x: i64 = min(300, a)` is `7`). One range rule decides all of this: every integer expression carries the interval of values its literals give it (nested `if` / `match` / blocks of any depth and any `else if` chain length, chained arithmetic such as `a + 1 + 300` or `(a * 2) + 300`, a generic call through a container such as `lst([300, 1])`), and the slot check compares that interval to the slot type; an expression too deep to range-check is rejected, never passed. A literal reaching a slot through a block tail, an `if` / `match` arm or a generic call that returns its argument's type (`let x: u8 = if c { 300 } else { 1 }`, `{ 300 }`, `g(300)` with `fn g<T>(x: T) -> T`) is checked against that slot like any other. A literal above `i64::MAX` into an `i64` slot is `E0111` too (`-9223372036854775808` is `i64::MIN` and still compiles); nothing wraps silently. CONSTANT FOLDING (F1): when EVERY operand of an operation is a known constant (an integer literal, a negated literal, a nested constant operation, `abs` / `min` / `max` of constants, free or method form), the compiler computes the exact value with the language's runtime semantics instead of an interval: `+ - *`, `/` (truncates toward zero), `%` (the remainder takes the sign of the dividend: `-7 % 3` is `-1`, `7 % -3` is `1`), unary minus, `<<`, `>>` (arithmetic), `& | ^`, `abs`, `min`, `max`. Each operation is folded in the type the generated code computes it in, with checked arithmetic in that type, so the folded value is exactly what runs. In a u64 context - the value lands in a `u64` slot (`let`, parameter, return, struct field, array element), or the other operand of the operation or comparison it feeds is a varying `u64` - and with no negated constant in it, it is a u64 operation: checked u64 arithmetic (`/` and `%` unsigned, `>>` logical), and the compiler replaces the operation by its value, so every backend computes exactly that value (`let x: u64 = 18446744073709551615 / 2` is `9223372036854775807`, `18446744073709551615 % 10` is `5`, `18446744073709551615 >> 60` is `15`, `9223372036854775808 + 1` is `9223372036854775809`, and `x + 18446744073709551615 / 2` with `x: u64` adds `9223372036854775807`). Anywhere else it is an i64 operation, checked i64 arithmetic: an `i64` slot, a narrower slot (narrow integers compute constants in 64-bit slots, D1), an unannotated `let`, a `println` argument, and any constant expression with a negated constant in it (`let x: u64 = -(5) + 10` is the i64 value `5`). Every step is checked, so folding cannot panic or grow with the length of the expression. Only an operand that can actually vary is a range, and `%` by it is bounded by the dividend's own range when that is smaller (`x % 300` with `x: u8` is `0..=255`). So `let x: u8 = 1000 % 300` is `100`, `(1000 % 300) + 100` is `200`, `min(200, 300)` and `abs(-100)` into a `u8` compile, and `min(250, 100) + 100` is `200`. The exact value is judged where it lands, as above. Constants are never wrapped silently. `E0115` ("this arithmetic operation will overflow", "divides by zero", "shift amount out of range") is any step with no value in the operation's type: i64 overflow (`9223372036854775807 + 1`, `(9223372036854775807 + 9223372036854775807) / 2`, `let x: u8 = (9223372036854775807 + 1) % 10`, `4611686018427387904 * 2`, `-9223372036854775808 - 1`, `-9223372036854775808 / -1`, `-9223372036854775808 % -1`, `-(-9223372036854775807 - 1)`, `abs(-9223372036854775808)`), u64 overflow and underflow (`18446744073709551615 + 1`, `9223372036854775808 * 2`, `let x: u64 = 0 - 1`, `let x: u64 = 5 - 6 + 10`), a division or remainder by the constant zero (`5 / 0`, `100 / (3 - 3)`), a shift amount outside `0..=63` (`1 << 64`, `8 >> 64`) and a shift that pushes set bits out of the 64-bit word (`5 << 62`). `E0111` is an operand that is not a value of the operation's type (a literal above `i64::MAX` in an i64 operation: `let x: i64 = (18446744073709551615 - 1) / 2`, `let x: u8 = 9223372036854775808 % 10`, `let x = 18446744073709551615 / 2`) and a result that has a value but does not fit its slot (`let x: u8 = 1 << 8`, which is `256`; `let x: u8 = (1 << 63) % 10`, which is `-8`). Shifts check their amount as in Rust, and in addition no set bit may leave the 64-bit word; the result is the 64-bit pattern read in the operation's type, so Narrow constants follow the same rule in their own type (follow-up 10): `(255 as u8) + 1`, `(0 as u8) - 1`, `(16 as u8) * 16` and a top-level `let B: u8 = 200` then `B + 100` are E0115, in-range results keep their value, a left shift fails only when it drops a set bit (`(1 as i8) << 7` is `-128`, `(3 as i8) << 7` is E0115) and a chain such as `(1 as u8) << 4 << 4` folds step by step. `1 << 63` is `i64::MIN` as an i64 operation (`(1 << 63) >> 60` is `-8`, `((1 << 63) >> 60) + 9223372036854775800` is `9223372036854775792`, `let x: i32 = (1 << 63) / 4294967296` is `-2147483648`) and `9223372036854775808` as a u64 operation (`let x: u64 = (1 << 63) >> 60` is `8`), and `3 << 62` is a valid `i64` (`-4611686018427387904`); a shift amount literal outside the shifted operand's range (`a << 300` with `a: u8`) is `E0111` like any other literal operand. MATCH GUARDS, TOP-LEVEL CONSTANTS, GENERIC CALLS AND SHIFT AMOUNTS (finish item A5, follow-up 8). A match guard is an expression like any other: it is type-checked with the pattern's bindings in scope with their types, it must be `bool` (`n if n + 1 =>` is `E0100`), an undefined name in it is `E0102`, and these range and folding rules apply inside it (`n if n < 18446744073709551615 / 2` with `n: u64` folds as u64; `n if n < 9223372036854775807 + 1` with `n: i64` is `E0115`; `n if n < 18446744073709551615` with `n: i64` is `E0111`). A top-level constant keeps its declared type wherever it is used: with `let K: u64 = 18446744073709551615`, `K / 2` is `9223372036854775807`, `K % 10` is `5`, `K >> 60` is `15` and `K > 5` is `true`, exactly as for a local; arithmetic on such a constant is folded and checked exactly in its declared type (`K + 1` with `K = 18446744073709551615`, `I + 1` with `I = 9223372036854775807` and `Z - 1` with `let Z: u64 = 0` are `E0115`, `K - 1` and `K / 2` keep their values), negating a constant `u64` (`-K`, `-(5 as u64)`) is `E0115`, shifting a constant `u8` / `u16` / `u32` left so a set bit leaves its width (`(1 as u8) << 8`) is `E0115`, the `u64` slot reaches a constant through nested generic calls at any depth, and a narrow integer compared with a constant outside its range (`x < 300` with `x: u8`) is a compile-time warning that the result is always true or false; a `u8` / `i32` constant computes in its own width (`B + u` with `B: u8 = 200` and `u: u8 = 100` wraps to `44`), and its initializer is folded in the declared type (`let K: u64 = 9223372036854775808 + 7`). A constant argument of a generic parameter `T` is a u64 value when `T` is decided as u64 - by another argument (`pick(v, 18446744073709551615 / 2)` or `first(18446744073709551615 / 2, v)` with `v: u64`) or by the slot the call's result lands in (`let a: u64 = id(1 << 63)` is `9223372036854775808`; also through a `Bx<T>` or `Option<T>` result and an array literal of constants for a `[T]` parameter): it is folded as u64 and the call is instantiated at u64, so the body computes in u64 (`let h: u64 = half(18446744073709551615)` with `fn half<T>(x: T) -> T { x / 2 }` is `9223372036854775807`). When nothing decides `T` (an unannotated `let`, the inner call of `half(half(..))`) the constant is an i64 operation and is judged as one: `let z = id(9223372036854775809)` is `E0111`, never a wrapped value. A constant shift amount next to a `u64` value is folded as u64 (`x >> (18446744073709551615 % 64)` is `x >> 63`), and every constant shift amount - a literal or a folded one, beside a varying value of any width - must be within `0..=63`: `x >> 64`, `y << -1` and `a << 100` with `a: u8` are `E0115` (a VARIABLE amount of 64 or more is still hardware-dependent). An `as` cast does not change the type its constant operand is computed in: `(9223372036854775807 + 1) as u64` and `(9223372036854775807 * 2) as u64` are i64 operations and `E0115` (write `let x: u64 = 9223372036854775807 + 1`). A u64 subtraction that underflows at ANY intermediate step is `E0115` even when the final value fits (`let w: u64 = 3 - 5 + 10`; write `3 + 10 - 5`), and `abs` of a constant is an i64 operation (`let a: u64 = abs(9223372036854775808 + 0)` is `E0111`); Rust behaves the same. The `E0115` message names the exact step that failed and its type (`` `9223372036854775807 * 2` overflows `i64` ``) and the ways out: reorder the operations so no step leaves the type, compute in u64 (a `u64` slot) when no step is negative, or wrap on purpose with the i64 builtins `wrapping_add` / `wrapping_sub` / `wrapping_mul` or an `as` cast on a non-constant value. A constant that lives in a variable is not folded (`let d = 0; 5 / d` is a runtime panic), and a constant expression with no slot of a known width is an i64 operation like any other untyped integer (`let x = 9223372036854775807 + 1` is `E0115`). A closure's literal result carries its range through a generic call into the slot (`let x: u8 = ap(fn() -> i64 { 300 })` and `ap(fn() { 300 })` are `E0111`; `ap(fn() { 200 })` is `200`). Code that wants wrap-around on constants says so with `as` (`(14695981039346656037 as u64)`) or arithmetic on a variable; the rule is never weakened to accept it. A non-literal value (a variable, a call result) is converted silently, as above. The cast set is: LITERAL TYPE (follow-up 11): an integer literal is typed from its own value. Above `i64::MAX` it is a `u64` wherever it appears, so a generic `T`, a comparison with a `u64` and arithmetic beside a narrow operand all see `u64` (`id(id(18446744073709551615))`, `Option.Some(id(18446744073709551615))` into `Option<u64>` and `k < id(18446744073709551615)` with `k: u64` work); above `u64::MAX` it is a compile error; and putting it where an `i64` or a narrower type is expected is a type mismatch (`E0111`: the literal is above `i64::MAX`, so it is a `u64`; use a `u64` slot), never a silent conversion. A literal that fits `i64` still follows the wider of the operand type and the context. A cast of a negative literal to a narrow type (`-127 as i8`, which parses as `-(127 as i8)`) is a narrow constant like `let N: i8 = -127`, so `(-127 as i8) - 2`, `(-1 as i8) * -128` and `(-2 as i8) << 7` are `E0115` and `(-100 as i8) + 50` is `-50`; negating the MIN of a narrow type or of `i64` (`-N` with `N: i8 = -128`, `-(-128 as i8)`) is `E0115`. Constant casts still truncate by design (`(-129 as i8)` is `127`, `(300 as u8)` is `44`) and the truncated value is the constant.

- Integer ↔ integer (sign- or zero-extend / truncate).
- Integer → float (nearest representable value).
- Float → integer (**truncates toward zero**: `3.9 as i64` is `3`, `-3.9 as i64`
  is `-3`). An out-of-range or NaN value **saturates** (`1e300 as i64` is
  `i64::MAX`, `NaN as i64` is `0`) rather than being undefined.
- `bool` → integer (`false` = 0, `true` = 1).
- Reference → raw pointer (in `unsafe` contexts).

### 3.2 Method calls

`receiver.method(args)` resolves to one of:

1. A method defined on the inherent `impl` of the receiver's type.
2. A trait method, if the trait is in scope (`use mod { TraitName }`).
3. For a receiver of a builtin type, a global builtin written as a method
   (3.2.1).

A method of the receiver's own type (1 or 2) always wins. For a user struct or
enum that is the method called. A method declared on a builtin type itself
(`impl i64 { fn abs(self) -> i64 { .. } }`, `impl Meas for str { fn len(self)
-> i64 { .. } }`) cannot be called with method syntax yet (E0107, as for every
method name), and the builtin spelling never takes its place: `s.len()` stays
E0107 instead of silently calling the builtin `len`.

#### 3.2.1 Builtins as methods

The global builtins `len`, `push`, `pop`, `contains`, `starts_with`,
`ends_with`, `trim`, `to_upper`, `to_lower`, `replace`, `split`, `join`,
`substr`, `sort`, `reverse`, `abs` and `to_string` can also be written as
methods of a builtin receiver (`str`, `[T]`, `map<K, V>`, a number, `bool`)
that the builtin accepts as its first argument. `xs.len()` is `len(xs)`,
`xs.push(v)` is `push(xs, v)`, and `s.trim().to_upper()` is
`to_upper(trim(s))`:

```kryos
fn main() {
    let s: str = "  Hello, Kryos  "
    let words = s.trim().split(", ")
    println(words.len())
    let mut xs: [i64] = [3, 1, 2]
    xs.push(0)
    xs.sort()
    println(xs.to_string())
    println(xs.contains(2))
}
```

This is spelling only. After type checking, the compiler rewrites the call to
the global form, so type checking, ownership analysis, capability inference
and both backends see the same call either way: no capability, ownership or
`@pure` rule differs between `x.f(a)` and `f(x, a)`, and none of these
builtins requires a capability. `xs.push(v)` appends in place exactly as the
statement `push(xs, v)` does, with the same aliasing caveat.

The spelling stays an error (E0107, with a note that says why) when:

- the receiver is a type the builtin does not take: `5.len()` and
  `s.push(1)`, as `len(5)` and `push(s, 1)` are errors too;
- the receiver is a user struct or enum with no method of that name. A user
  type never gets the builtin spelling; define the method on the type;
- the receiver's type is not known where the call is made (`fn f(s) { s.len() }`
  needs `s: str`);
- the program declares a method of that name for the receiver's own builtin type
  (`impl Meas for str { fn len(self) -> i64 { .. } }`, `impl i64 { fn abs(self)
  -> i64 { .. } }`, also through `string`, `map` or a `type` alias such as
  `type Nums = [i64]`). That method is the type's own, method syntax cannot
  call a method declared on a builtin type yet, and the builtin is never used
  silently in its place. The note names the impl. Write the global form
  (`len(s)` is still the builtin) or rename the method. The check is per
  receiver type: `impl .. for i64` does not stop `x.abs()` on an `f64`;
- the builtin's name is shadowed: a variable (`let len = 3`) or a function
  declared or imported in the program with that name would capture the
  rewritten call, so rename it, or write the call in the global form. An enum
  variant named like the builtin (`enum Tok { len, other }`) captures a bare
  `len(..)` in the global form too, so rename the variant.

### 3.3 Closures (lambdas)

```kryos
let add = fn(a: i64, b: i64) -> i64 { return a + b }
```

Closures capture by **reference** if the captured binding is not mutated
inside the closure, otherwise by **move**. Explicit capture clauses are
not yet supported.

---

## 4. Statements & control flow

### 4.1 `if` / `elif` / `else`

```kryos
if cond1 {
    ...
} elif cond2 {
    ...
} else {
    ...
}
```

`if` is also an expression: every branch must produce the same type, and
the result is the value of the taken branch.

### 4.2 `while`

```kryos
while cond {
    ...
}
```

Conditions must be `bool`. `break` and `continue` work as in C/Rust.

### 4.3 `for ... in`

```kryos
for i in 0..n { ... }            // exclusive range
for x in collection { ... }      // any Iter<T>
```

### 4.4 `loop`

`loop { ... }` is an unconditional infinite loop, exited via `break`,
`return`, or an exception. It desugars to `while true` and works fully
on both backends.

### 4.5 `match`

See [§6](#6-pattern-matching).

### 4.6 `return`

Exits the enclosing function. The expression after `return` must match
the function's declared return type. A function with `-> ()` (or no
return type) may use a bare `return`.

---

## 5. Declarations

### 5.1 Functions

```kryos
fn name<G: Bound>(p1: T1, p2: T2) -> R {
    body
}
```

Functions are declared with `fn`. Parameters and the return type must
be explicitly typed. The body is a block expression; if the function
has a non-unit return type, every control-flow path must produce a
value via `return`.

**Parameter mutability is asymmetric, and the asymmetry is real (not a
documentation gap to be "fixed" -- this is current, intended behavior):** a
parameter is never declared `mut`, yet **mutating a field OF a struct/array/
map parameter compiles with no annotation** (`fn f(p: Point) { p.x = 99 }`).
Whether the caller sees the write follows the value rules in SS7.2: a write
to a struct or tuple parameter's own fields (`p.x = 99`, `t.0 = 5`, a nested
struct field) changes the callee's copy only, and the caller's value is
untouched on both backends; an in-place `push(a, v)` / `a[i] = v` on an
array, and a write to a map, ARE visible to the caller. **Reassigning the WHOLE parameter binding** (`p = Point { .. }`)
is rejected (`E0302: assignment to immutable variable`, "consider declaring
with `let mut`") -- a parameter name itself is always immutable. To reassign
the whole value, shadow it with a local first: `let mut p2 = p` then
reassign `p2`.

**Contracts (v1.6).** A free function may be preceded by any number of
`@requires(e)` and `@ensures(e)` annotations, and a `while` by any number of
`@invariant(e)` annotations on the lines directly before it:

```
contract  ::= ("@requires" | "@ensures") "(" expr ")" NEWLINE
invariant ::= "@invariant" "(" expr ")" NEWLINE
```

`e` must be a `bool` expression that needs no capability; inside
`@ensures`, `result` is the return value. Contracts have no run-time
effect: `kryos check --verify` proves them with Z3 and every other command
erases them after type checking. Anywhere else they are `E0110`. See
[Contracts](21-contracts.md).

### 5.2 Structs

```kryos
struct Point { x: i64, y: i64 }

impl Point {
    fn new(x: i64, y: i64) -> Point { return Point { x: x, y: y } }
    fn shift(self: Point, dx: i64) -> Point { return Point { x: self.x + dx, y: self.y } }
}
```

Struct names are **not required to be capitalized** -- `struct point { .. }`
declares and constructs (`point { x: 1, y: 2 }`) exactly like `Point` does.
The capitalized convention used throughout this reference and the stdlib is
a style choice, not a grammar rule. (Prior to this compiler version, a
lowercase struct name could not be constructed with struct-literal syntax at
all; this was an unintentional parser restriction, since fixed.)

### 5.3 Enums

```kryos
enum Color { Red, Green, Blue }
enum Shape { Circle(f64), Rect(f64, f64) }
```

**Constructing** an enum value uses dot syntax (`Color.Red`,
`Shape.Circle(1.0)`).

**Matching** against an enum pattern uses the path syntax (`Color::Red`,
`Shape::Circle(r)`). This split is unusual but is current behavior.

### 5.4 Traits and impls

```kryos
trait Describable {
    fn describe(self) -> str
}

impl Describable for Point {
    fn describe(self) -> str {
        return "(" + to_string(self.x) + ", " + to_string(self.y) + ")"
    }
}
```

### 5.5 Type aliases

```kryos
type UserId = i64
type Matrix = [[f64]]
```

### 5.6 Extern declarations (FFI)

Extern declarations name `kryos_*` runtime symbols. Arbitrary C-library FFI is
**not implemented**: declaring a non-`kryos_*` extern is rejected at check time
with `E0508` rather than failing at link time or misbehaving at runtime.

```kryos
extern "C" {
    fn kryos_env_get(key: i64) -> i64
}
```

Calling an extern is capability-gated (`E0506`): a `kryos_*` name requires the
capability of the builtin it backs, so declaring one is free but calling it
demands authority. Prefer the documented builtin (`env_get("PATH")`) - a
hand-declared `kryos_*` extern with a `str`/heap signature bypasses the
str-handle marshalling and will crash.

All `extern` functions are implicitly `unsafe` - calling them requires
an `unsafe` block.

---

## 6. Pattern matching

```kryos
fn classify(value: i64) -> str {
    match value {
        0           => "zero",
        1 | 2 | 3   => "small",
        n if n < 10 => "single-digit",
        _           => "other",
    }
}
```

### 6.1 Pattern kinds

| Pattern              | Example                  |
| -------------------- | ------------------------ |
| Literal              | `42`, `"yes"`, `-1`, `true` |
| Wildcard             | `_`                      |
| Variable bind        | `n`                      |
| Tuple                | `(a, b)`                 |
| Struct               | `Point { x: 0, y }`      |
| Enum variant         | `Color::Red`, `Some(x)`  |
| OR                   | `1 \| 2 \| 3`           |
| Guard                | `n if n > 0`             |

> Range patterns (`0..10`) are **not yet implemented** in `match`; the parser
> rejects `..` in pattern position. Use a guard instead: `n if n >= 0 and n < 10`.

### 6.2 Exhaustiveness

The compiler enforces exhaustiveness for enum and bool matches. A
non-exhaustive match is a hard error; use `_` as the fallback to silence
it.

---

## 7. Ownership and drop order

### 7.1 Ownership rules

1.  `str`, `[T]`, `map<K, V>`, and structs/enums are ARC-backed
    (reference-counted) heap handles. Primitives (`i8`-`i64`, `u8`-`u64`,
    `f32`, `f64`, `bool`, ...) are `Copy`.
2.  Passing a value to a function or assigning to another binding
    **shares** it for ARC-backed types (a refcount bump) or duplicates it
    for `Copy` types. Neither is a destructive move - the source binding
    stays valid and can be reused. Structs and tuples are VALUES, though:
    when a copy is written through, it is an independent deep copy (SS7.2).
3.  The compiler runs an advisory ownership/borrow analyzer after type
    checking. It may surface `E0300: use of moved value` as a
    diagnostic when a value is passed and then read again, but this is
    a **lint, not a hard error** - it does not block compilation, and
    programs that pass then reuse an ARC-backed value compile and run
    correctly on both backends.
4.  References (`&T`, `&mut T`) are parsed and type-checked, and tracked
    through MIR with mutability preserved. Full borrow-checker
    enforcement (any number of `&T` *or* exactly one `&mut T` at a time)
    is not yet implemented - ARC is what provides memory safety today.

### 7.2 Copy types

The following are `Copy`:

- All scalar primitives (`i8`-`i64`, `u8`-`u64`, `f32`, `f64`, `bool`).
- `()` (unit).
- Tuples of `Copy` types.
- `repr(C)` structs whose fields are all `Copy`.

Strings, arrays, maps, channels, and user-defined structs *not* marked
`repr(C)` (or containing non-Copy fields) are ARC-backed heap handles:
passing or assigning **shares** the handle rather than copying the
underlying data. `let b = a` deep-copies heap fields (see `CLAUDE.md`
gotcha #23), so `a` and `b` end up as independent values; there is no
`.clone()` method because assignment already does this. Neither passing
nor assigning invalidates the source binding.

**Struct and tuple values (finish item A20).** A struct or tuple read out of
a named place and bound to a new holder (`let b = a`, `x = y`, `let (p, q) =
t`, a `for` or `match` binding, `push(xs, s)`, `s.f = q`, a literal
component) behaves as an independent copy whenever the new holder, or the
place it was read from, is written through in that function. A binding that
nobody writes, taken from a source nobody writes, may share storage, which
cannot be observed. Precisely, on both backends:

- A callee's write to a struct or tuple PARAMETER is not visible to the
  caller: `fn f(p: Point) { p.x = 99 }`, a method's `self.x = v`, `t.0 = 5`
  on a tuple parameter, and `q.p.x = 5` through a nested struct all change
  the callee's copy only. Return the value to hand the change back
  (`fn f(p: Point) -> Point { p.x = 99; return p }`).
- An ARRAY is not copied when passed: `push(a, v)` and `a[i] = v` on an
  array parameter are visible to the caller, and so are `push(p.items, v)` /
  `p.items[i] = v` through an array FIELD of a struct parameter. (A tuple
  parameter is copied whole, array elements included.) A `map` argument is
  shared the same way.
- A copy taken with `let b = a` is independent through nested structs,
  tuples and arrays, and a copy taken before a write never sees it:
  `let c = h` then `push(h.t.1, 2)` leaves `c.t.1` unchanged.
- An enum or `Option` payload is its own value: after `let e = E.A(t)`,
  `Some(s)` or `o = Option.Some(t)`, a later write to `t` / `s` does not
  show through the payload (all constructor spellings: `Some(x)`,
  `E.A(x)`, `Option.Some(x)`, `E::A(x)`).
- A parameter the callee returns inside a struct, tuple, array or enum
  literal (`fn mk(t: (i64, [i64])) -> W { W { t: t } }`, `[t]`, `E.A(t)`,
  with or without `return`) is a copy: a later caller write to `t.1[0]`
  does not show through the returned value.
- An `Option`, `Result` or enum holding a struct, tuple or array that a
  callee returns out of a parameter (`fn pass(o: Option<S>) -> Option<S>
  { return o }`) is a copy too, and so is such an enum held inside a
  copied struct, tuple or array.
- `str` is immutable and shared. Map values are not covered by the copy
  rule.

### 7.3 Drop order

When a block exits, bindings are dropped in **reverse order of
declaration**. This applies to:

- `let` bindings inside a block.
- Function parameters (dropped after the last `let`).
- Temporaries (dropped at the end of the statement that created them).

Drop semantics for compound types:

- A struct is dropped by first running its `Drop` impl (if any), then
  dropping its fields in declaration order.
- An enum is dropped by running its `Drop` impl (if any), then dropping
  the data attached to the active variant.

### 7.4 Mutability

`let x = 0` is **immutable** - reassigning the BARE BINDING itself (`x = 1`)
is rejected with `E0302`. Use `let mut x = 0` for a mutable binding when you
need to reassign the variable itself.

**This does NOT extend to field or index mutation.** `E0302` only fires on a
bare-identifier reassignment target; mutating a field or element THROUGH an
immutable binding is deliberately allowed and is an established,
conformance-tested part of the language (regression: `conf_ownership
mutate_pair`) — `let p = Point{x: 1, y: 2}` then `p.x = 9` compiles and runs,
mutating `p` in place, with no `mut` on `p`. The same holds for a
struct-typed function PARAMETER's `self.field = v` inside a method or free
function - parameters are never `mut`-annotated in Kryos. The write changes
the callee's own copy of a struct or tuple parameter and is NOT visible to
the caller (SS7.2): a method that must hand a change back returns the value.
(An earlier draft of this
page claimed the opposite; it was aspirational and contradicted the
language's own tests. Do not extend `E0302` to compound targets - this is a
documentation correction, not a request to change the checker.)

---

## 8. Integer overflow

Since 1.4, integer `+`, `-`, `*`, `**`, unary `-` and `abs` **trap** at run
time when the result does not fit the type the operation computes in (its
operands' type, `u8 + u8` is checked as `u8`), and `<<` / `>>` trap on a
shift amount of the operand's width or more. The trap is a panic (exit code
98, `integer overflow: ...`) on every backend. Arithmetic on constants only
is computed exactly at compile time and an overflow there is `E0115`. Casts
never trap. 1.3 and earlier wrapped modulo 2^N silently.

For explicit overflow handling (every integer width, both operands one type):

| Operation                          | Behavior on overflow                 |
| ---------------------------------- | ------------------------------------ |
| `wrapping_add/sub/mul(a, b)`       | Wrap modulo 2^N.                     |
| `saturating_add/sub/mul(a, b)`     | Clamp to the type's range.           |
| `add/sub/mul_overflows(a, b)`      | `true` when the plain op would trap. |
| `std::num::checked_add/sub/mul`    | `None()`; else `Some(result)`.       |

`checked_*` must be imported from `std::num` and return `Option<T>` (in 1.3
they were global builtins that panicked).

Division by zero panics regardless of which form is used.
See [docs/16-integer-overflow.md](16-integer-overflow.md) for rationale.

---

## 9. Concurrency

### 9.1 Channels

```kryos
let c = chan()
spawn fn() { send(c, 42) }
let v = recv(c)
```

`chan()` constructs an MPMC channel (multi-producer, multi-consumer).
`send(c, v)` and `recv(c)` are free functions. Channels are typed by
inference from their first send/recv.

Channels are **unbounded** today (sends never block). Bounded channels
are on the roadmap.

### 9.2 `spawn`

`spawn fn() { ... }` runs the closure on a background thread. The
returned handle can be `join`ed to wait for completion.

### 9.3 `async` / `await`

```kryos
async fn fetch(url: str) -> Result<str> { ... }

fn main() {
    let body = await fetch("https://example.com")
}
```

`async`/`await` run on a **cooperative executor** (`coop_spawn` /
`coop_run`) with **non-blocking I/O**. A blocking I/O op (`sleep`,
`http_get`, `tcp_*`) inside an `async` task yields the scheduler for the
duration of the syscall, so sibling tasks run concurrently -- four async
tasks each doing 300ms of I/O finish in ~300ms, not 1.2s (verified on both
backends). `await` also suspends cooperatively for CPU-task interleaving:
`coop_spawn(task_a()) + coop_spawn(task_b()) + coop_run()` prints
`A0 B0 A1 B1 A2 B2`, not `A0 A1 A2 B0 B1 B2`. (Implemented as a
thread-per-task scheduler that releases the baton on blocking calls, not an
epoll/IOCP reactor; the observable behavior is concurrent async I/O.)

### 9.4 Actors

`ActorName()` spawns an actor on its own OS thread and returns a handle;
`handle.method(args)` sends a message. Handlers run one at a time, in order,
mutating private state via `self.field`. Fully working on both backends.

```kryos
actor Counter {
    count: i64,

    fn inc(self) { self.count = self.count + 1 }
    fn add(self, n: i64) { self.count = self.count + n }
}

fn main() {
    let c = Counter()
    c.inc()
    c.add(10)
}
```

Actors own their state and process one message at a time; the runtime
serializes messages. Handler return values are discarded (fire-and-forget) --
a request-response pattern needs a reply channel. Message arguments (`i64`,
`str`, arrays, ...) are transmitted through the mailbox. At `main` exit the
runtime drains and joins every actor, so all messages sent before `main`
returns are processed with no `sleep` needed. See `examples/actors.kry`.

---

## 10. Unsafe code

`unsafe { ... }` blocks let you perform operations the compiler can't
verify:

- Dereference raw pointers (`*const T`, `*mut T`).
- Call functions declared `extern "C"` or marked `unsafe fn`.
- Read or write `mut static` data.
- Use unions (when supported).

`unsafe` is a **promise**: you've personally verified the invariants of
each unsafe operation. The compiler still type-checks; `unsafe` doesn't
disable any check, it only enables the listed operations.

Using an unsafe operation outside `unsafe { ... }` is `E0500`. The
runtime's own unsafe code is catalogued in
[docs/17-unsafe-audit.md](17-unsafe-audit.md).

---

## 11. Modules and visibility

### 11.1 Module structure

Each `.kry` file is a module. A directory containing `mod.kry` is also a
module. Submodules are accessed with `::`:

<!-- docs-example: skip -->
```kryos
use net.http { HttpClient }
use math.linalg.Matrix
```

### 11.2 Visibility

By default, items are **private to their module**. Mark them `pub` to
export. Visibility applies to:

- Top-level declarations (`fn`, `struct`, `enum`, `trait`, `type`, and a
  top-level `let` -- **`const` is not a Kryos keyword**; a module-level
  constant is written `let NAME: TYPE = value`, per the cheatsheet's
  "Variables" section. `const NAME: TYPE = value` fails to parse
  (`E0001: unexpected token identifier`) -- there is no `const` token in
  the grammar at all.
- Struct fields and methods (each can be independently `pub` or private).

A `pub` item is reachable from any module that `use`s the containing module.

### 11.3 `use`

<!-- docs-example: skip -->
```kryos
use std.io                  // import the module
use net.http { HttpClient, get }   // selective import
use math.* { sin, cos, tan }       // group import
```

---

## 12. Runtime panics

A panic is an unrecoverable error that prints a message + stack trace
and exits with **status 98**. An uncaught `throw` or explicit `panic()`
exits with **status 101**. Causes:

- Array index out of bounds (exit 98).
- Division by zero (exit 98).
- `checked_*` overflow.
- Stack overflow - see note below.
- Explicit `panic("message")` (exit 101).

Each panic frame includes the source file and line.

**Stack overflow:** On the Cranelift (`kryos run`) backend, deeply
recursive programs currently trigger a Cranelift verifier error (a
compiler bug, not a clean runtime handler) rather than a graceful panic.
On the LLVM AOT backend the behaviour is OS-defined (SIGSEGV/stack
guard). A clean cross-backend stack-overflow handler is not yet
implemented. See
[docs/17-unsafe-audit.md §5](17-unsafe-audit.md#5-signal-handler-stack_guardrs)
for details.

---

## 13. Conformance checklist

What "implemented" means in v1.0.0:

| Feature                     | Status              |
| --------------------------- | ------------------- |
| Primitive types             | Implemented         |
| Generics                    | Monomorphized       |
| Traits + impls              | Implemented         |
| Pattern matching            | Implemented         |
| Ownership (ARC + advisory move/borrow lint) | Implemented - advisory, does not block reuse-after-pass |
| Borrow checking (`&T`/`&mut T` enforcement) | Not yet - references parse/type-check, exclusivity not enforced |
| Drop order                  | Reverse declaration |
| Integer overflow builtins   | Implemented         |
| Stack overflow detection    | Partial - Cranelift: compiler bug (no clean handler); LLVM: OS SIGSEGV |
| Channels (unbounded MPMC)   | Implemented         |
| `spawn` (OS threads)        | Implemented         |
| `async` / `await`           | Non-blocking I/O (blocking ops yield; async tasks overlap I/O) + cooperative CPU interleaving. Both backends. |
| Actors                      | Implemented (JIT + AOT) |
| `unsafe` blocks             | Implemented         |
| FFI (extern "C")            | Implemented         |
| Cross-compile (LLVM)        | Implemented         |
| `--explain` for errors      | 51 codes documented |
| Bounded channels            | Not yet             |
| Explicit lifetimes          | No (frame-local refs) |
| Closures with explicit capture | Not yet          |
| Const generics              | Not yet             |
| Procedural macros           | Not yet             |

This document is updated each release. The grammar lives in
[docs/grammar.md](grammar.md); tutorial chapters live in `docs/01-*` ...
`docs/15-*`.
