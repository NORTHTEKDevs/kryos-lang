# kryos-tool-broker

A capability-checked tool dispatcher for agents. The broker stores, for every
agent identity, the capability set it was delegated and the parent that
delegated it. A tool runs only when its declared capabilities fall within the
calling identity's **stored** grant and every link of that identity's
delegation chain is intact. Every decision (granted, refused or narrowed) is
written to a persistent, hash-chained audit log before it takes effect, and
the log carries Ed25519-signed checkpoints that an external verifier checks
against a pinned public key.

## Model

- **Principals.** `register_root(b, id, grant)` creates a root identity.
  `delegate(b, parent, child, requested, mode)` creates `child` with part of
  `parent`'s stored grant. A caller never supplies a grant at dispatch time; it
  names an identity.
- **Refusal by default.** `DelegateMode.Strict` refuses a request that exceeds
  the parent's stored grant, and the decision names the excess.
  `DelegateMode.Narrow` is the explicit opt-in that drops the excess and reports
  the decision as `narrowed`, with both the requested and the effective scope.
- **No widening.** An identity is never reissued (re-delegating it, or
  re-registering it as a root, is refused), a tool name is never re-registered,
  and a revoked identity stays reserved. `revoke(b, id)` refuses `id` and every
  identity delegated from it, transitively.
- **Fail closed.** Unknown identities, unknown capabilities (in a grant, a
  request or a tool declaration), invalid names (outside `[A-Za-z0-9_.:-]`,
  1-64 characters), self-delegation, a dangling parent, a cycle, a revoked
  ancestor, and a stored grant wider than its parent's are all refused.
  `chain_check` re-walks the whole chain on every dispatch and delegation.
- **Decisions.** Every operation returns a `Decision` with `kind`
  (`Refused`/`Granted`/`Narrowed`), `op`, `parent`, `child`, `parent_grant`,
  `delegated`, `requested`, `effective`, `tool` and `reason`.
- **Write-ahead audit.** The record of a decision is appended before the
  decision takes effect; a dispatch handler runs only after its record has
  been appended, synced to the device (`std::fs::append_file_sync`, an
  fsync of the data on every record) and the file has the expected size, so
  a power loss after a decision took effect cannot lose its record. If the
  record cannot be
  written, the decision comes back refused (`DispatchError.AuditFailed`) and
  the returned broker refuses everything after it (the failure is sticky in
  that value). Before each append the broker checks the file is exactly the
  size it left it, so a log changed underneath it, or a stale copy of the
  broker value, fails closed instead of forking the chain.
- **State survives a restart.** Reopening a log replays its verified records:
  identities, their grants and parents, revocations and tool registrations
  come back, so an identity or tool name is never reissued across sessions
  either. A tool's handler is a function of the host program, so a replayed
  tool comes back unbound (dispatching it is refused) until the host calls
  `register_tool` again with exactly the declared capabilities in the log.

The broker is a value: every operation takes it and returns the next one
(`BrokerStep.broker`, `DispatchResult.broker`). Always continue with the
returned value. Reusing an older copy after a newer one has logged a decision
trips the size fence and fails that copy closed. One exception: an old copy
of a broker whose append failed before writing any byte still passes the
fence, so drop every copy but the newest.

### Capabilities

The names and hierarchy match the compiler (`Capability::satisfies` in
`compiler/crates/kryos-capabilities/src/model.rs`):

```
coarse:   net io compute crypto process env term db time ffi   (fs = io)
sub-caps: net:http net:tcp   (under net)
          fs:read fs:write   (under io)
wildcard: all
```

A coarse capability grants its sub-capabilities (`io` covers `fs:write`); a
sub-capability never grants its family (`fs:read` + `fs:write` do not satisfy
a request for `io`). Unknown names never match anything. Names are normalized
(lower case, whitespace removed, `fs` read as `io`). `tests/broker_caps_parity_gate.sh`
checks 105 held/required pairs against the compiler itself
(`kryos check --strict-capabilities`) and fails on any disagreement.

## API

```kryos
use broker   // ToolBroker, broker_open, register_root, register_tool,
             // delegate, revoke, checkpoint, dispatch, grant_of
use delegation   // Decision, DecisionKind, DelegateMode
use audit_log    // audit_verify, VerifyReport

let b0 = broker_open(log_path, ed25519_generate(), 0)   // Result<ToolBroker, str>
```

- `broker_open(path, signing_key_pkcs8_hex, checkpoint_every)`: opens a new
  log, or continues an existing one after verifying it against the key and
  replaying it. An existing log that does not verify is refused, and so is one
  that ends in records after its last signed checkpoint: anyone who can write
  the file can append well-formed unsigned records, and continuing would sign
  them at the next checkpoint. Call `checkpoint(b)` before you stop using a
  broker. `checkpoint_every > 0` signs a checkpoint after that many
  decisions; `0` signs only on `checkpoint(b)`.
- `broker_open_adopt(path, key, checkpoint_every, n)`: continue a log whose
  unsigned tail you have checked, naming exactly how many records it has (any
  other count is refused). The new `open` record says how many records it
  adopted and the hash they end at.
- `register_tool(b, name, declared, handler: fn(str) -> str)`; for a tool
  replayed from the log, the same call with identical `declared` rebinds it.
- `dispatch(b, agent, tool, args) -> DispatchResult` with
  `outcome: Result<str, DispatchError>` (`UnknownTool`, `Refused`,
  `AuditFailed`). Neither `args` nor the handler's output is ever logged.
- `attenuate(parent, requested) -> Result<[str], [str]>` and
  `attenuate_narrow(parent, requested) -> Narrowing` are the pure set
  operations, for code that does its own bookkeeping.

## Audit log and verification

One JSON object per line, fields in a fixed order, each record hash-chained to
the one before it (`hash = sha256(prev + "\n" + body)`). The format is
documented at the top of `src/audit_log.kry`. Every string value is reduced to
printable ASCII without `"` or `\`, so a name can never break out of its field;
untrusted names longer than 64 characters are cut and marked with `~`. The
private key never reaches the log; the `open` and checkpoint records carry
only the public key.

Verify a log with a public key you obtained **outside** the log:

```
kryos run ecosystem/kryos-tool-broker/verify_log.kry <log> <public-key-hex> [--require-signed]
```

Exit 0 means it verifies; 1 means it does not (or, with `--require-signed`,
that records exist after the last signed checkpoint); 2 is a usage error.

What a pass proves:

- the log starts with its `open` record under the pinned key (an empty log,
  or one whose first records were cut away, fails);
- every record up to the last valid checkpoint was in the log, in this order
  and unmodified, when the key holder signed that checkpoint;
- records after it are hash-chained to it, so an edit or a deletion inside the
  file is detected;
- every record has exactly its fixed fields, nothing after them.

What it does **not** prove:

- **Truncation.** Whoever can write the file can cut off the unsigned tail or
  append well-formed records to it; these show up as `unsigned_tail`, not as an
  error (use `--require-signed` to refuse them; the broker itself refuses to
  continue such a log). A cut back to an earlier checkpoint is undetectable
  from the file alone: keep the latest checkpoint's record count and head hash
  somewhere else and compare.
- **Which log.** A checkpoint signs a record count and a head hash, not a log
  name. Two logs signed with the same key can be swapped for each other whole;
  use one key per log.
- The wall time (`ts` is the writer's clock), what a tool actually did, or
  anything after the signing key is compromised.

## Threat model and limits

The broker enforces policy for **identities named by the host program**: an
agent loop that calls `dispatch(b, "agent-a", tool, args)` on behalf of an
agent cannot get more than `agent-a`'s stored grant. It is not a sandbox
against code running in the same program: such code can hold the `ToolBroker`
value and rewrite its fields (the chain re-check catches a widened child grant,
a cycle or a dangling parent, but not a forged root or a forged tool
declaration), and it can read the signing key stored in the value. Printing
a broker (`to_string`, `"{b}"`, or a step or result that holds one) shows
`key: "<redacted>"`, so the key does not leak through logs or assertion
messages; reading the field directly still returns it. Run untrusted code in
another process and keep the broker in the host.

The two layers compose: the compiler is the static ceiling, the broker
narrows it per identity at run time. A handler is an ordinary Kryos function,
and referencing it as a value hands out its authority, so the function that
registers a tool needing `net:http` must itself hold `net:http` (`E0507`
otherwise). The broker then decides, per call, which identities may reach it.
A tool's declared capabilities are the host's statement about the handler;
the broker cannot check that a handler does not need more than it declares,
so declare at least what the handler's own `@capabilities` lists.

## Breaking changes in 0.2.0

- `broker_new()` and `dispatch(b, agent_grant, name, args)` are gone: a
  caller-supplied grant was the widening hole. Open a broker with
  `broker_open`, register roots and delegate, then `dispatch(b, agent, tool, args)`.
- `register(b, name, caps, handler)` is now `register_tool`, returns a
  `BrokerStep`, and refuses a duplicate name or an unknown capability.
- `attenuate_clamp` is removed (it narrowed silently). Use
  `delegate(.., DelegateMode.Narrow)` or `attenuate_narrow`, which report what
  was dropped.
- The in-memory `audit: [str]` field is replaced by the persistent log.
- Capability matching follows the compiler hierarchy, so `{io}` now satisfies
  `fs:read`; a grant containing an unknown name no longer satisfies a tool that
  declares the same unknown name.

## Layout

```
src/caps.kry           capability names, hierarchy, normalization, set operations
src/delegation.kry     Decision, DecisionKind, DelegateMode, identity validation
src/audit_log.kry      record encoding, hash chain, checkpoints, audit_verify
src/broker.kry         ToolBroker, the audit fence, delegation, dispatch
src/attenuate.kry      pure attenuate / attenuate_narrow
verify_log.kry         external verifier CLI
demo_broker.kry        end-to-end demo
tests/                 35 @test functions in four files, plus the drivers used by
                       tests/broker_gate.sh and tests/broker_caps_parity_gate.sh
```

## Run it

```
kryos test --path ecosystem/kryos-tool-broker
kryos run  ecosystem/kryos-tool-broker/demo_broker.kry
bash tests/broker_gate.sh               # ran-count check, AOT drivers, verifier
bash tests/broker_caps_parity_gate.sh   # broker vs compiler capability matching
```

## License

Apache-2.0. See `LICENSE`.
