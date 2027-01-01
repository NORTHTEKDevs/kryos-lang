# Contracts and `kryos check --verify`

Kryos functions can state what they expect and what they promise, and
`kryos check --verify` asks the Z3 SMT solver to prove it. Contracts are
checked only by `--verify`: every other command type-checks them and then
erases them, so they never change what a program does or costs.

## Writing contracts

Three annotations, each taking one boolean expression:

| Annotation | Where | Meaning |
| --- | --- | --- |
| `@requires(e)` | before a free `fn` | callers must make `e` true; the body may assume it |
| `@ensures(e)` | before a free `fn` | the body makes `e` true on every return; `result` names the return value |
| `@invariant(e)` | on the line directly before a `while` | `e` holds on entry to the loop and after every iteration |

```kryos
@requires(n >= 0)
@requires(n < 1000)
@ensures(result == n)
fn count_up(n: i64) -> i64 {
    let mut i = 0
    @invariant(i >= 0)
    @invariant(i <= n)
    while i < n {
        i = i + 1
    }
    return i
}

@capabilities(io)
fn main() {
    println(to_string(count_up(10)))
}
```

A function may carry any number of each. A contract expression is ordinary
Kryos: it is type-checked against the function's parameters (and `result`
for `@ensures`), it must be `bool`, and it may use no capability. It may
call other functions that need none.

Contracts go only on free functions. On a method, trait item, extern,
actor handler or statement, and `@invariant` anywhere but directly before a
`while`, they are `E0110`. The compiler implements each contract as a
hidden function; those names are reserved (`E0509`) and are hidden from
`kryos manifest`, `audit`, `info`, `lint`, `coverage`, `diff` and the caps
badge.

## Running the verifier

```bash
kryos check --verify file.kry
kryos check --verify --verify-timeout=10000 file.kry   # ms per query, default 5000
kryos check --verify-json file.kry                     # implies --verify
```

`--verify` runs after a clean type and capability check. It needs Z3:
set `KRYOS_Z3` to the solver binary's absolute path, or put `z3` in a
directory named by an absolute `PATH` entry. A relative `KRYOS_Z3`, and a
relative or empty `PATH` entry (`.`, or what a trailing `;` makes), are
ignored, so a `z3` planted in the project is never run. Every contract gets
one of three verdicts:

| Verdict | Output | Exit code |
| --- | --- | --- |
| proved | counted in the summary | 0 |
| refuted | `error[E0560]`, the source line and a counterexample | 1 |
| unknown | `warning[W0560]` with the reason | 0 |

```
error[E0560]: `@ensures(result > x)` of `off_by_one` does not hold
  --> examples/contracts/refuted.kry:4
  = counterexample: x = 101
warning[W0560]: could not verify `@ensures(result >= 0)` of `spin`: a loop in `spin` has no @invariant; --verify needs one on every loop
  --> examples/contracts/refuted.kry:14
verify: 0 proved, 1 refuted, 1 unknown
```

A `@requires` is checked at every call site (the message names the calling
function), and an `@invariant` twice: on entry to the loop and after an
iteration. When the counterexample is a state that only the loop invariants
or a callee's `@ensures` allow (its values include `` `i` at the loop head ``
or `` `f(..)` result ``), the message says the contract "is not proved"
instead of "does not hold", with a note: the code may be right and the
invariants or callee contracts too weak to show it.

`--verify` checks the contracts of the top-level functions of the file it
is given, and the `@requires` at every call it lowers, including calls
inside methods and closures. A contracted function it does not check this
way (imported from another module, or generic, so no code of it is
generated for this file) gets one `unknown` row naming it. Without Z3 every contract is `unknown` (W0560) and the exit code
is 0, so `--verify` never breaks a build machine that lacks the solver.

`--verify-json` prints one JSON array to stdout, one object per contract
check: `function`, `kind` (`ensures`, `requires-at-call`,
`invariant-entry`, `invariant-preserved`), `contract` (its source text),
`file`, `line`, `status` (`proved` / `refuted` / `unknown`),
`counterexample` (an object of parameter values when refuted, else `null`)
and `reason` (why a check is unknown, else `null`).

## What the verifier models

- Values: `i64` as 64-bit two's-complement integers, and `bool`. A function
  whose contracts touch any other type (parameters, locals or return) is
  reported `unknown` with the type named.
- Arithmetic, comparisons, `&&` / `||` / `!`, `if` / `elif` / `else`,
  `while` and `return`. An operation that would trap at run time (overflow,
  division by zero, a shift by 64 or more) is assumed not to happen: Kryos
  stops the program there, so no contract is reached with a wrapped value.
  A contract expression that can itself trap (`x / (x - x) == 1`) must
  also be shown not to trap where it is checked; where it is assumed (a
  `@requires` in the body, a callee's `@ensures` at a call) it is assumed
  only for the inputs on which it is defined, so it never proves anything
  by being false.
- Loops are cut at their invariants. After a loop the verifier knows only
  the invariants and the exit condition, so a contracted function needs an
  `@invariant` on every loop (else `unknown`).
- A call to a function with contracts checks its `@requires` and then
  assumes its `@ensures`; a call to one without contracts, and the
  builtins other than `abs` / `min` / `max`, returns an unknown value.
- A function with no contracts (usually `main`) is checked only at its calls
  to contracted functions, and anything it does that the verifier does not
  model becomes an unknown value. A counterexample that depends on such a
  value is reported `unknown` rather than refuted.

## The proof cache

Solver answers are cached by a SHA-256 of the Z3 version and the exact
query, in the per-user cache root (the `smt` directory next to the build
cache; `KRYOS_CACHE_DIR` moves it). It is never inside the project, and
every entry carries an HMAC-SHA-256 tag made with the build cache's
per-user key: an entry whose tag does not verify (written by hand, copied
from another machine, or edited) is deleted and the query is asked again,
so a forged `unsat` cannot turn into a proof. Only `sat` / `unsat` answers
are cached; a timeout is asked again.

## Examples

`examples/contracts/` holds `abs_max.kry` and `sum_loop.kry` (everything
proved) and `refuted.kry` (one refuted contract and one unknown).
`tests/smt_verify_gate.sh` runs them.
