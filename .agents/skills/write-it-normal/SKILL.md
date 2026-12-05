---
name: write-it-normal
description: Write Rust code, comments, doc comments, log messages, and error text that read like a careful human engineer wrote them, instead of compressed, clever, or oddly-phrased agent output. Distilled from Eliza Weisman's review feedback on Oxide PRs. Use whenever writing, revising, or self-reviewing code for Eliza, and before handing any change back for review.
---

# Write it normal

> "okay, i understand what this is doing but i feel like the fact that it's all
> written as a one-liner makes it feel kind of incomprehensible. what if we
> wrote it normal, like:"
> — @hawkw, libnvme#12

This skill distills Eliza Weisman's (`@hawkw`) review comments on nine Oxide
pull requests, most of which were written with Claude's help. Her most frequent
objection was not that the code was wrong. It was that correct code was
*strange*: "claude gibberish", "claudespeak", "claudebabble", "a weird
claude-ism", "uncomfortably clever", "needlessly complex", and "the kind of
weird thing that i cannot really imagine anyone other than claude writing".
Each of those comments cost a review round that a normal first draft would
have saved.

`sources.md` in this directory maps each rule to the review threads it came
from. For rustdoc structure (summary lines, `# Errors` and `# Safety` sections,
layering), see the Rust documentation skill. This skill governs the shape of
code and the register of prose.

## The test

Before writing a line, ask: would a careful, experienced engineer on this team
write it this way, for a colleague who reads the file top to bottom with no
other context? If the answer is "no, but mine is shorter," "no, but mine is
more general," or "no, but mine is symmetrical," write the normal version.

Normal code is boring in specific ways. Each statement does one thing. Each
value has its own name. Behavior lives in methods on the types it concerns,
uses the standard traits, and reuses what the codebase already has. Comments
are complete English sentences that say what is happening and why, in words
the team already uses.

## Why agent-written code goes wrong

Nearly every complaint was about one of five habits. If you know the habits,
you can catch cases this file doesn't list.

1. **Compression.** Packing several steps into one expression, several values
   into one tuple, or several clauses into one sentence. A model reads
   compactness as competence. A reviewer has to decode it like a puzzle.
2. **Invention.** Writing a local closure, a helper, a `render()` method, a
   verb ("the bay *keeps* the disk"), or a term ("*rotates* the fact") when an
   existing type, trait, helper, or word already does the job.
3. **Context-dependence.** Writing each comment or block as if the reader just
   read the previous one: "same reconciliation", "the advance's
   compare-and-swap", "at creation". The author of omicron#10592 put it this
   way: the comments assumed the reader was "lugging around context from the
   prior code blocks."
4. **Copying stale patterns.** Reproducing the idiom from nearby older code,
   such as `Error::internal_error(&format!(...))` or a `Result<Option<T>>`
   helper that its only caller immediately `.transpose()`s, without checking
   whether the API has changed or whether the old code is worth copying.
5. **Defensive sprawl.** Listing every impossible variant, re-checking a lower
   layer's contract at every call site, building validating collections that
   nothing reads, and logging events the callee already logged.

---

## Code shape

### One step per statement

Don't chain several fallible operations into one expression. Bind each
intermediate value with `let`. Name the target type of a conversion instead of
leaving `try_into()` to inference. Put a short comment on any step whose
behavior or purpose isn't obvious.

```rust
// Before
fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

// After
fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    const LEN: usize = std::mem::size_of::<u32>();
    // Returns `None` if `off` is out of range.
    let bytes = b.get(off..off + LEN)?;
    // This conversion can't fail, because `bytes` is exactly `LEN` bytes
    // long. We use `ok()?` rather than `unwrap()` so that there is no panic
    // site.
    let bytes = <[u8; LEN]>::try_from(bytes).ok()?;
    Some(u32::from_le_bytes(bytes))
}
```

Arithmetic inside range expressions gets the same treatment:
`data.get(4..4usize.checked_add(len)?)` becomes named `base` and `end`
bindings, and the magic `4` becomes `size_of::<u32>()`.

One `?` or one conversion nested inside an argument is fine; Eliza's own
suggestions contain `usize::try_from(u32_at(data, 0)?).ok()?`. The problem is
a *chain* of steps that the reader has to unwind from the inside out.

### Don't build a tuple just to take it apart

She attributed this construction to Claude twice.

```rust
// Before: "this is the kind of weird thing that i cannot really imagine
// anyone other than claude writing..."
let (policy, state) = (sled.policy(), sled.state().into());

// After
let policy = sled.policy();
let state = sled.state().into();
```

```rust
// Before: "needlessly complex"
let (Some(total), Some(version)) = (u32_at(buf, 0), u32_at(buf, 4)) else {
    return Err(malformed("truncated log header"));
};

// After: separate reads, so each failure gets its own error.
let Some(total) = u32_at(buf, 0) else {
    return Err(malformed("truncated log length"));
};
let Some(version) = u32_at(buf, 4) else {
    return Err(malformed("truncated log version"));
};
```

If the check binds nothing, use a boolean condition instead of
`let (None, None) = (a, b) else { return None };`:

```rust
if a.is_some() || b.is_some() {
    return None;
}
```

She conceded one exception herself: if sibling arms in the same function use
`let ... else` to bind `Some` values, the arm where everything is `None` may
use the same shape for consistency.

### Keep control flow flat and sequential

- Don't put a fallible `match` inside another `match`'s arm. Use one `match`
  to get the intermediate value and return early on failure, then a second
  `match` for the next fallible step. "the nested match is harder to follow
  than the straight-line code".
- Do branch-specific work inside the branch. Don't wrap a value in `Option`
  just so code twenty lines later can tell which branch produced it.
- Declare a variable right before the code that uses it, not inside an earlier
  tuple destructure.

### Prefer a plain loop when it's about as long and easier to read

If a `for` loop with an early return is about as long as an iterator chain,
write the loop.

```rust
// Before
if let Some(error) = props.iter().find_map(|(prop, _)| prop.as_ref().err()) {
    self.record_problem(topology_problem(&node.key, error));
    return;
}

// After ("yeah, this is way better!")
// If any of these properties could not be read, mark the bay as
// unreadable. This takes priority over the error we will report
// in the next step if a property is readable but unset.
for prop in [manufacturer, model, serial, devfs_path, logical_disk] {
    if let Err(error) = prop {
        self.record_problem(topology_problem(&node.key, error));
        return;
    }
}
```

If you're already writing into a `String` or `Formatter`, write the elements
in a loop, and write the separator before every element except the first.
Don't use `.map(ToString::to_string).collect::<Vec<_>>().join(", ")`, which
allocates a string per element and then throws them all away.

Iterator adapters that fit the job are fine. She said she doesn't care that
`filter().map()` could be `filter_map`. Don't add `itertools` just to avoid
writing a loop.

### Don't hide meaning in positions, slices, or anonymous booleans

- `props[..4]`, which relies on the optional property being the last array
  element, is "uncomfortably clever". Name the subsets separately
  (`required_props` and `logical_disk`).
- `for carried_pass in [false, true]` over a
  `Vec<(DiskBay, Option<UnparsedDisk>, bool)>` drew "what is going on here?"
  Use a named struct, an enum field (`DiskSource::{ThisPoll, PreviousPoll}`),
  an explicit sort, and a comment stating the priority rule.
- `fn version(&self) -> (u16, u16)`, documented "as `(major, minor)`", should
  return `NvmeVersion { major, minor }`. In her words: "The names fields are
  much harder to get wrong or misinterpret."
- Name magic numbers. `4` should be `size_of::<u32>()`. A hardcoded threshold
  is a named `const` whose doc comment says what depends on it.

---

## Functions, closures, and where code lives

### Inline single-use helpers so the reader can read top to bottom

> "I really feel like this would all be a lot more understandable if we didn't
> jam all this stuff into tiny little functions and instead allowed the reader
> to read the whole thing top-to-bottom, with comments."

A private function with only one caller has to earn its place. These are
good reasons to keep one:

- It names a concept that the reader would otherwise have to work out.
- Its body uses `?`, so the caller handles errors in one place.
- It wraps an `unsafe` operation together with its safety argument.
- It has its own tests.

A helper doesn't earn its place if its return type exists only to carry
control flow back to the caller, for example
`Result<Option<(DiskVariant, &BayProps)>, Error>` so the caller can choose
between `continue` and `return`. Eliza rewrote one of these herself
(omicron#11867):

```rust
for node in nodes {
    // First, does this node represent a disk bay at all, and can we read
    // the properties of the node?
    let (kind, props) = match &node.kind {
        // Any "bay" topo node represents a U.2 bay,
        TopoNodeKind::Bay(props) => (DiskVariant::U2, props),
        // A "slot" topo node may represent a number of kinds of slots. It's
        // only a disk if it has the M.2 slot type.
        TopoNodeKind::Slot { slot_type, props } => match slot_type {
            Ok(Some(TOPO_SLOT_TYPE_M2)) => (DiskVariant::M2, props),
            // Not a disk, so skip this node entirely.
            Ok(_) => continue,
            // If we couldn't identify this node at all, return an error, so
            // that we don't incorrectly claim that a previously-identified
            // disk is missing.
            Err(error) => {
                return Err(BayIdentError::SlotType {
                    node: node.key.to_string(),
                    error: error.clone(),
                });
            }
        },
        // Any other topo node kind is not a disk, so skip it.
        _ => continue,
    };
    // ...
```

This is the shape to aim for. The `match` sits where `continue` and `return`
work directly, and each arm has a comment saying what that case *means*.

These comments don't break the rule against comments that restate the code.
"Any other topo node kind is not a disk, so skip it" gives the domain
meaning of `_ => continue`, which the code alone doesn't show. A comment
that restates the code would say "Continue the loop." When a function reads
top to bottom, a short comment before each step tells the reader which part
of the algorithm they're in.

Similarly, a private `internal_step() -> Result<Option<T>, E>` that is only
ever called as `self.internal_step().transpose()` from `Iterator::next`
belongs inside `next`.

Keep a helper when it has several call sites (she withdrew an objection to a
closure once she saw it was "used enough times"), or when its other callers
come later in a PR stack. In the stack case, mention this in the PR
description, because the reviewer can't see those callers yet.

### Don't use local closures as constructors

```rust
// Before: "another of the weird little closures I find kind of hard to
// understand"
let describe = |occupant| DiskBay {
    location: bay.location.clone(),
    kind: bay.kind,
    occupant,
};
return Ok((describe(device), None));

// After: more like "normal rust code"
impl DiskBay {
    fn new(bay: &ObservedBay, occupant: DiskBayOccupant) -> Self { ... }
}
return Ok((DiskBay::new(&bay, device), None));
```

### A function that produces or operates on a `T` belongs to `T`

- If a function builds a `T` purely from its arguments, it should be
  `T::new`, `T::for_x`, or `T::from_x`. `decide_tq(...) -> TqDecision` became
  `TqDecision::for_status(...)`, `request_status(...)` became
  `SledExpungeRequestStatus::new(...)`, and `describe_bay_from_topology(...)`
  became `BayDescription::from_topology(...)`. In her words: "it makes it a
  little more obvious that it's returning `TqDecision` at the callsite."
- Free functions that all take `bay: &mut ObservedBay` as their first argument
  should be methods in `impl ObservedBay`. Give them one verb family
  (`record_occupant`, `record_namespace`, `record_problem`), not `add_nvme`,
  `occupy`, and `set_problem`.
- If a function does I/O through a client or handle, make it a method on
  that client, not on the type it returns.
  `SledCubbyReading::read(log, &gateway, slot)` became
  `GatewayClient::read_sled_cubby(log, slot)`.
- If the type is defined in this crate, add the method there instead of
  writing a free function that works around it.

She named two exceptions herself: the type is defined in another crate, or
the "constructor" has side effects such as logging ("I find it a bit weird
that a 'constructor' also logs"). In those cases, a free function is fine if
its name says what it returns.

### Use the standard traits and existing derives

- If a type has one canonical text form, a method that formats `self` into a
  `String` (`render()`, `to_message()`, `format_*()`) should be an
  `impl fmt::Display`: "this feels like it's reinventing `fmt::Display`."
  Callers can then interpolate the value directly, with no intermediate
  `String` and no special method name to remember.
- A fieldless copy of a data-bearing enum, plus a hand-written `kind()` match,
  should be `#[derive(strum::EnumDiscriminants)]`. That derive "ensures that
  the variants of the empty enum and the variants of the data-bearing enum are
  always kept in sync automatically."
- If you need a list of every variant to mean "any state", derive it. A
  hand-written list silently narrows the query when a new variant is added.
- If a type has the shape of an existing house abstraction, use that
  derive. In omicron, `id`, `time_created`, and `time_modified` make an
  `identity::Asset`.
- The reverse also holds. Don't use a std conversion trait when the meaning of
  the conversion depends on where the value came from. `TryFrom<i32>` and
  `TryFrom<u32>`, meaning "from devinfo" and "from libtopo", became
  `NvmeInstance::from_devinfo` and `NvmeInstance::from_topo`.

### Reuse before writing, and fix shared code instead of working around it

- Search before you add a helper, type alias, collection wrapper, or test
  utility. These PRs re-implemented `GatewaysByRack`, duplicated a private
  type alias from a sibling module, wrote an SP error classifier that
  `instance_watcher` also needed, and rewrote a CockroachDB timestamp test
  helper that "Claude _loves_ writing".
- If an existing API doesn't fit your case, change the API, or explain at the
  site why your case is different: "perhaps we should revisit whether that API
  is correct, rather than just doing an end-run around it." When existing code
  makes an unusual choice (for example, deliberately randomized iteration
  order), assume it's deliberate until you've read the reason.
- Check the current signature of each function you call instead of copying
  older call sites. She pointed out that `Error::internal_error` now takes
  `impl ToString`, so the `&format!(...)` pattern copied from older code is a
  stale idiom.
- Put a shared helper in the module of the thing it operates on, not the
  feature module that needed it first. An `insert_hw_baseboard_id` test helper
  belongs with the baseboard code. Generic test helpers go in the shared
  test-utils crate.
- Reusing existing code and generalizing over parallel implementations are
  different situations. If code that does what you need already exists (a
  helper, an alias, an error classifier), reuse it, even as its second
  caller. Cheap generalization of something every caller will plausibly
  share is also welcome at the first caller. In omicron#12028 she asked for
  a slot-reading helper to take `SpType` as a parameter instead of
  hard-coding `SpType::Sled`, and for its error classification to become a
  type that all MGS callers could use. What should wait is a framework built
  over the shared shape of parallel implementations: she suggested holding
  off until there are "more than 2" of them. The exception she endorsed is
  an abstraction that encodes a convention future code should follow, such
  as an `Input::reference_time()` accessor so diagnosis code stops reading
  the wall clock.

### Keep things in sync by construction, not with a test

> "the way you keep `is_finished` in sync with `UNFINISHED` is just 'it always
> is', instead of 'a test fails, and then you have to remember to change
> another thing'."

Derive one definition from the other, and make the side with the compiler's
exhaustiveness check the source of truth. Don't add a field that always equals
another field (`time_completed` was always equal to `time_state_updated`).

### Delete code that has no consumer

- An intermediate `IdOrdMap` built and then drained straight into another
  collection: "I don't really get what, if anything, the temporary `IdOrdMap`
  was getting us." Return the simplest type the caller needs.
- An enum constructed in one place and immediately converted into
  `external::Error`. It's fine if tests match on its variants (she conceded on
  exactly that point), but then say so in its docs.
- Re-checking a lower layer's contract at every call site, such as "the
  compare-and-swap really wrote the state I asked for." Trust the layer, or
  check once in a shared helper. Copies at every call site end up "obscuring
  the actual state machine logic." She suggested the shared helper. When the
  author deleted the check entirely, she replied: "i also think that, but i
  didn't want to say it :)"
- An exhaustive `match` listing every impossible variant, when any new variant
  would be impossible too. The list only forces edits and tells the reader
  nothing, so a wildcard is more correct. Keep the match exhaustive when a
  new variant would need a decision, as when you classify an upstream
  error's variants.
- A log line for an event the callee already logs through the `Logger` you
  passed it.
- Two passes over a collection when one would do.
- Leftovers from plans you abandoned.

### File and module organization

- Put all of a type's inherent methods in one `impl` block (separate blocks
  are fine where trait bounds or `cfg` attributes differ), followed by any
  private helper types and their impls. Never split a type's `impl` with
  another type's, least of all one with a similar name.
- Put public items before the private helpers they call, so the file reads top
  down. She calls this a personal preference.
- Arrange modules and enums along the domain's real hierarchy. A prefix shared
  by several variant or type names is a missing level of hierarchy:
  `WdcSn840DevMgmt` should be `Wdc(WdcLogPage::Sn840(...))`, `wdc_devmgmt.rs`
  should be `wdc/sn840/devmgmt.rs`, and DE-prefixed fact types should move
  into per-DE submodules. Don't flatten device-specific types into a shared
  module and cover the mismatch with `#[non_exhaustive]`.
- Do refactors in separate PRs from features.

---

## Types

- When a doc comment states a constraint, make the type enforce it. "Sensor
  number, 1 through 8" became `[Option<Temperature>; 8]`. "Non-null once
  constructed" became `NonNull`. "Never negative" became a database CHECK
  constraint, plus a TODO for a range-checked Rust type. She doesn't mind
  which encoding you choose ("sure, that also works!"). What she objects to
  is a constraint that is documented but not enforced.
- Give distinct outcomes their own variants. "The operator aborted it" and
  "it failed because of an internal problem" are separate states, not
  `state: "failed", failure_reason: "you clicked the cancel button on
  purpose"`.
- A safe `fn` that dereferences a raw pointer it cannot validate is unsound,
  even with a null check first. Make it an `unsafe fn` with a `# Safety`
  section. If a `Drop` impl or other unsafe code relies on an invariant that
  only holds by construction, put that invariant in the type so a refactor
  can't silently break it. Give every `unsafe` block a `// SAFETY:` comment.
  Her words: "I don't like that this is all un-documented and there's nothing
  that guarantees it stays this way."
- Point out lossy conversions (saturating, truncating). Either keep the raw
  value and offer a fallible conversion, or be ready to show the loss can't
  happen. She was overruled once, when overflow would have taken ten
  quintillion years.

---

## Errors

- **Say who failed to do what.** "libnvme was not consulted about it" drew:
  "are we the ones who are responsible for 'consulting' libnvme? if so, does
  this mean we just...decided not to 'consult' it, or does this indicate that
  there was an error?" A passive or actorless error message hides whether the
  cause is a runtime fault, a deliberate skip, or a programming error. If the
  cause is a caller misusing your API, change the types so the misuse can't
  be written.
- **When two sources disagree, name both sources and both values:** "libnvme
  reports {n} usable namespace(s) on {instance}, but the hardware topology
  describes none".
- **Give "impossible" errors identifying detail too.** Include both colliding
  objects, not only their shared key. Before propagating a per-row conversion
  error with `?`, attach the row's ID and its parent's ID as context.
- **Print the cause chain exactly once.** A variant that only wraps another
  error with `#[from]` gets `#[error(transparent)]`, not
  `#[error("libnvme error: {0}")]`. If the variant adds context, give it a
  message without `{0}`. If callers print chains with `InlineErrorChain`,
  don't also interpolate `{0}`. Use one convention per enum.
- **Pick an error type that fixes the meaning.** If the only caller of a
  `TryFrom` converts its `anyhow::Error` into a 500, return the concrete API
  error type (in omicron, `omicron_common::api::Error`) directly and delete
  the wrapper. If every
  caller turns an accessor's `None` into the same error, have the accessor
  return `Result<_, SpecificError>` and let callers `#[from]` and `?` it.
- **Make error classification a reusable type.** A one-off helper that
  matches on a client error, decides which category it belongs to (say, "SP
  unreachable" versus "MGS request failed"), logs it, and returns a
  stringified variant can't be reused by the next caller. That caller will
  either copy the helper or forget it exists. Write an error enum that keeps
  the original error as its `#[source]` and implements
  `From<UpstreamError>`, and do the use-case-specific logging in the caller.
  Keep the source error as a typed value; don't convert it to a `String`
  unless a crate boundary forces you to.
- **Build each message once.** Construct the variant directly from the owned
  `String`, or pass `format!(...)` by value to a parameter that takes
  `impl ToString` or `String`. Don't pass `&format!(...)` there; the callee
  copies the borrowed string into a new allocation. If the same
  failure is both logged and returned, build the message and the error chain
  wrapper once and use them in both places.
- **Choose HTTP status codes by what the client should do next.** 409 means
  "re-fetch and reconsider". An error whose remedy is "just retry" is a 503.
  If the house error type forces a compromise, don't present the compromise
  as the correct code.
- **Format byte offsets in hex** (`{offset:#x}`).
- **Make message text match the variant name, and spell out overloaded
  terms.** For the variant `NoPcieSlot`, "no binding/slot" became "no PCIe
  slot".

---

## Logs and operator-facing output

- **Match the level and the message to what happened.** Use `error!` for a
  bug, corruption, or something an operator must act on, even if the process
  carries on. Use `warn!` for degraded paths the code expects and recovers
  from. An `error!` line names the error condition and
  what it means ("sled expunge request cannot complete due to an invariant
  violation"), not the bookkeeping step that recorded it ("recorded an
  invariant violation", which is `info!` wording). If the `Ok` arm logs
  `error!` and the `Err` arm is silent, the code reads backwards ("it is
  nonetheless _funny_ to me"). Replace a `Result` whose `Err` isn't actually
  an error with a domain enum such as `WriteOutcome::{Updated, Stopped}`.
- **Warn on unexpected recovery paths.** When code discards a record it
  can't interpret, or finds a duplicate map key, it should warn as well as
  recover. For duplicate keys, use the `Entry` API and log both values. If
  the artifact being built has its own warning facility (in omicron's fault
  management code, the sitrep builder's `log_warning`), use it as well as the
  process log.
- **Include when the condition started in repeated "still X" messages**
  (`time_modified`, or the elapsed duration).
- **Use the house idioms.** In omicron, log errors with `InlineErrorChain`
  unless the error type already derives `SlogInlineError`. Use slog's `%` and
  `?` sigils instead of `.to_string()`. Choose the level knowing what
  production keeps; she recalls that sled-agent's production builds drop
  `debug!`.
- **Never print a status that misstates what the system did.** "nothing sent"
  was false, because a request had been sent.
- **Write status lines that read left to right as `what failed: why`.**
  "baseboard not identified (MGS request failed: ...); nothing sent" needed
  "the spiral rule" to parse. It became "could not identify the baseboard:
  MGS request failed: ...".
- **Make each label say which moment or source it describes:** `state
  before`, `state after`, `moved concurrently to`, rather than `state`,
  `state after`, `current_state`. Format labels consistently, with no stray
  `snake_case` key among prose labels. Label words need everyday meanings
  that fit their scope (see Naming).
- **In multi-line reports (omdb output, status dumps), put one labeled field
  per line, within 80 columns.** Don't tack a new
  field onto an old format. Redesign the line so the most important value
  comes first, and print unknowns explicitly ("unknown location") instead of
  leaving them out.
- **Leave internal addressing out of operator messages** unless it helps the
  reader act. "this sled in cubby 16" became "this sled".
- **Carry a rename through every string.** When `slot` became `pcie_slot`, the
  log messages had to change too.

---

## Prose: comments, doc comments, and messages

Most of her rewrites were prose, and they follow one consistent register:
plain, literal, complete sentences in ordinary technical English. Everything
in this section applies equally to doc comments, code comments, log messages,
error messages, test-case descriptions, and module docs.

### Don't drop the verb

"Weird lack of verbs here..."

```rust
// Before
/// The driver instance of an `nvme` node, from its `io/instance` property.
/// `None`, with a log line, if the node has no such property or it is not the
/// uint32 topo documents it as.

// After
/// Returns the driver instance of an `nvme` node, from its `io/instance`
/// property.
///
/// If the node has no such property, if that property is not a `uint32`
/// (which is the documented type in libtopo), or if the property cannot
/// be read, this function returns `None` and logs a message.
```

A function's summary starts with a third-person verb ("Returns", "Records").
A type's or field's summary may be a noun phrase that says what the thing
*is*: "The contents of a disk bay, as reported by the hardware topology," not
"What the hardware topology found behind a bay"; "The number of namespaces
considered usable by the nvme driver." Every explanatory sentence after the
summary needs a subject and a finite verb. Fragments like "`None`, with a log
line, if ..." and "Unrelated to the PCIe slot number" are what drew "weird
lack of verbs".

### Say literally what happens

Don't use aphorisms, rhythmic antithesis ("costs only X, never Y"), or
spatial metaphors. These are the comments she called "claudespeak" and "a
_very_ weird way" to say something:

| Before | After |
|---|---|
| A failure to read the topology costs only the locations, never the disks. | If the topology cannot be read, the disks are still reported, without locations. |
| ...the source of truth for which bays exist and what sits behind each one. | ...the source of truth for which bays exist, and for what disks are in each bay. |
| One topology snapshot per poll, shared by everything that reads it. | Each poll takes a single topology snapshot, which is used for all data gathered from libtopo in that poll. |
| Nothing is behind this bay. | The bay is empty. |
| WDC devices. What they have in common is here; what is specific to one device is in a module named for it. | APIs in this module are common to all WDC NVMe devices. APIs specific to a particular model of device are provided by submodules named for that device. |

### Don't give data invented verbs

The most recognizable failure is a sentence where a data object or an
abstraction does something it doesn't literally do. Prefer the real actor,
including "we" for what the code does. Use the passive when the actor is
obvious or doesn't matter to the reader; her rewrites do this often. Never
use the passive in an error message, where who failed is the information
(see Errors). A value may be the subject only when the verb is literally
what the code does with it ("the map stores", "the iterator yields").

| Before | After |
|---|---|
| This bay does not keep the disk. If it read the disk on this poll, report the duplicate; an unreadable bay stays unreadable. | This disk was already reported in another bay. If we read the disk in this bay on this poll, report the duplicate. A previously unreadable bay stays unreadable. |
| failed to discover any MGS; requests see no MGS for their rack | cannot power off any expunged sleds, because MGS clients could not be discovered |
| driving sled expunge request timed out; the next activation retries it | driving sled expunge request timed out (it will be retried on the next activation) |
| When `<serial>` is an integer it also picks the disk's chassis location ... Otherwise `pcie_slot` picks the location. | When `<serial>` is an integer, it also determines the disk's chassis location. ... Otherwise, the location is determined by `pcie_slot`. |

Don't follow a noun directly with a clause whose subject is a bare name
("the range devinfo uses", "an identifier illumos doesn't define"). The two
names run together into a stack of nouns that the reader has to backtrack
through. Write "the range used by devinfo" or "the range that devinfo uses".
A clause whose subject is a pronoun or has a determiner reads fine; her own
rewrite below uses "the rack this sled is in". She rewrote each of these:

| Before | After |
|---|---|
| An entry with an identifier illumos doesn't define. | An entry with an identifier not defined by illumos. |
| An instance number outside the range devinfo and libnvme use | An instance number outside the range used by devinfo and libnvme |
| That shared key is how sled-hardware attaches the chassis location topo reports to the controller devinfo found. | Therefore, sled-hardware uses instance numbers as a shared key to associate the chassis locations reported by libtopo to the controller reported by devinfo. |

### Check every possessive and every direction

A possessive asserts ownership, so make sure the ownership is real.

- "a sled cubby's SP state": "the cubby itself does not have a SP." The SP
  belongs to the sled. The cubby is just how the code addresses the sled.
- "a management gateway's request": "it's not 'a management gateway's
  request', it's 'a request to the management gateway'." With the
  possessive, the message described the gateway's own request to the SP,
  which is a different failure with its own error variant.
- "this sled's rack" became "the rack this sled is in".

### Don't coin terms. Use the established word.

Agents invent vocabulary and then use it as though it had been defined:
"rotates the fact", "the request *settles*", "*consulted*", bays that
"*claim*" disks, "*carried*" entries. Use the team's existing terms instead.
Name the concrete mechanism and the component that does the work. "a live
scan of the powered sled cubbies" became "a live scan of the powered sled SPs
via MGS". "waiting for trust quorum to complete" became "waiting for trust
quorum to move past `Preparing`". If you can't name the mechanism, you don't
understand it well enough to write a comment about it yet.

If a concept is new and will come up again, define it once where it is
introduced (see the Rust documentation skill). Never coin a term for a
one-off explanation.

### No negation puzzles or compressed comparatives

Describe a thing by what it is, not by what something else doesn't do to it.
If one condition takes priority over another, say so in its own sentence.

| Before | After |
|---|---|
| Asks libnvme for what the topology does not record about a controller | Asks libnvme for additional information about a controller not reported by the topology |
| Namespaces the nvme driver does not ignore. | The number of namespaces considered usable by the nvme driver. |
| A property that cannot be read makes the bay unreadable before one that is missing does. | If any of these properties could not be read, mark the bay as unreadable. This takes priority over the error we will report in the next step if a property is readable but unset. |

### One idea per sentence, with explicit connectives

Split run-on sentences. Replace colon splices, semicolon chains, and pronoun
chains ("devinfo exposes it ..., libnvme opens controllers by it, and libtopo
records it ...") with short sentences, each with a noun subject. Join
reasoning with "Therefore," "because," "since," and "For example," not with a
trailing ", so X" clause or a colon. Give each distinct idea its own
paragraph.

### Each comment must make sense on its own

A reader who jumps straight to a comment must be able to understand it. This
comment drew "did claude write it?":

> Abandoned: same reconciliation. The payload has no fields that can change,
> so it only ever drops when the condition clears.

The rewrite states what the block does and why, with no reference to earlier
blocks:

```rust
// Ensure we have attached "saga has been abandoned" facts to
// cases which need them.
//
// Note that we don't try to replace abandonment facts with newer ones:
// these facts only include the saga ID, so they can't change for the
// duration of the case. That said, we still need to add/remove them in
// their entirety if the state changes.
```

Name what you are referring to: "at creation" should be "at expunge request
creation". Finish sentences: "Sends an ignition power-off to one sled cubby
through one" drew "through one...?"

### Layer doc comments

Start with a one-sentence summary, then a blank line, then details in separate
paragraphs. Put secondary caveats in a later paragraph beginning "Note:".
Hazards still go in the summary sentence or in a `# Panics` or `# Safety`
section, as the Rust documentation skill describes. Document a
field on the field itself, not in the enclosing type's summary. Document a
type's semantics on the type, not in the module's `//!` docs. A module doc
should describe the scope the module's name implies, not only the first thing
that motivated creating it.

### Say each thing once, and only if it's useful

- Don't follow a summary with a sentence that rephrases it ("Maximum
  concurrency for requests driven at once. / Requests are driven concurrently
  up to this limit.").
- Don't write a bare `/// See [`Other::field`].` pointer that adds no
  information: "i'd prefer we either have a comment that's useful ... or not
  have comment at all." A pointer to the one place where a contract or hazard
  is fully stated is fine.
- Don't grade your own code ("`None` is exactly right"). State the fact and
  the reason: "Older serialized state had no such field. We treat its absence
  as `None`, because nothing recorded a location then."
- An imperative that says what the next block does is fine ("If any of these
  properties could not be read, mark the bay as unreadable"). An imperative
  used as a justification, with a trailing "so" clause, reads like a note to
  yourself. "Accept that name too so those files still load" should be "We
  also accept that name, so that we can still load those files."
- State facts rather than alluding to them. "the column keeps its original
  name" should be "The database column was originally named `slot`".

### Don't overclaim

A comment must not present a heuristic as a guarantee ("does it _actually_
tell us that?"). Don't use "unsafe" loosely when a wrapper already prevents
the misuse. Don't name an unverified cause as *the* cause. Don't promise a
future fix ("until the host OS gains presence detection") without linking an
issue. Never make up a rationale: if you don't know why something is the way
it is, say what the code does and stop there.

### Comments she asks for

She asked for more comments where code was surprising, long, or sensitive to
ordering. She asked for comments to be deleted when they restated the code
or pointed elsewhere without adding anything. Obvious code gets no comment.
These are the kinds she requested or praised:

- **Signposts in long top-to-bottom code**, especially one per `match` arm
  saying what that case means. The inlined loop above is the example.
- **A summary for a function that does many things**: numbered steps in the
  doc comment, the same numbers repeated as inline `// 1.` comments, then
  "Does the order matter?" and the name of the test that checks the ordering.
  Her response: "yeah, love it!"
- **"Why this structure and not the obvious one"**: "Why is this structured
  as a set of passes as opposed to a single actor per request? For a couple
  of different reasons: ..." Her response: "thanks, this is great!"
- **Disambiguation between concepts that share a word**: "Note that PCIe
  slots are specific to the board topology, and are unrelated to NVMe
  firmware slots." Her response: "thanks for adding this, i found the
  preexisting naming here very upsetting..."
- **Warnings at the spot where the next mistake would happen**, such as a
  comment on a serialized struct saying that new fields need
  `#[serde(default)]`. Her response: "<3 thanks for adding the warning".
- **Every `None` and `Err` condition** of a public item, stated explicitly
  rather than in shorthand like "(1.4)". Defensive can't-happen error paths
  and standard trait impls are exempt.
- **Anything surprising**: a deferred `let x;` that keeps a borrowed-from
  value alive, a `BTreeSet` used to dedupe rather than to sort, deterministic
  ordering chosen for tests, an external system that behaves
  counterintuitively, or code that fabricates placeholder records.
- **Anything you had to explain in a review reply.** If the reviewer needed
  the explanation, the next reader needs it too.
- **Links**: an issue for every TODO that describes a systemic problem ("This
  feels like it deserves an issue..."), and the source of an external
  component's behavior, even when that source is a C file in illumos-gate.

### Proofread

After any rename or refactor, re-read every comment you wrote or touched. A
doc comment that says "Runs one activation's trust quorum pass" on a function
named `run_passes` is "weird". Check `\`-continued string literals after
re-indenting code, because rustfmt doesn't realign them.

---

## Naming

- **A name's everyday meaning should match its scope.** "Outcome" implies the
  final result of the whole request, not what a single activation did; that
  field became "activity". Avoid a near-synonym of another name in the same
  scope (`status` beside `state`).
- **A name shouldn't suggest a runtime condition that isn't happening.**
  `NotDrivenYet` sounds like the code is waiting on something. "We currently
  do not have any code that does this" is `Unimplemented`.
- **Don't use ambiguous abbreviations**, even ones inherited from the C API
  you're wrapping: "is this supposed to be 'Disc' or 'Desc(ription)'?" The
  type was renamed `DiscoveredLogPage`.
- **Disambiguate overloaded words everywhere**: identifiers, docs, log text,
  and error messages ("'slot', as we have learnt, could mean any number of
  things").
- **Sibling names share a verb** (`poll_bays` and `poll_bay`). **Siblings that
  behave differently have names that show the difference**: of two list
  functions that paginate differently, one gets a `_batched` suffix.
- **Names matter less than structure.** She accepted "parse" for validating
  structured data into a refined type, and accepted
  `update_mutable_properties` because nobody had a better name. Don't rename
  things unless the new name is concretely better.

---

## Tests and fixtures

- Give new fields realistic values in fixtures, not `None`: "real disks are
  much likelier to report them than not". Fields that are correlated in
  reality must agree in fixtures; the M.2 West example disk needed
  `pcie_slot: 18`.
- A test checks what its name says. Put unrelated assertions in their own
  test.
- In table-driven tests, write each case description as a full sentence
  stating the condition and the expected behavior. "another baseboard in the
  cubby waits, with the other baseboard in the attempts" drew "what does this
  mean".
- A property test (idempotence, round-trip) needs inputs that actually
  exercise the behavior.
- If an invariant applies to every implementation, test it once across all of
  them, rather than copying the test into each implementation.
- Before writing a test helper, look in the shared test-utils crate. If the
  helper is general, put it there.
- Take "now" from the inputs, not the wall clock, so runs are deterministic:
  "this is such a good call that I think we maybe ought to enshrine it in
  convention".

---

## Calibration: don't over-correct

She hedges almost everything ("take it or leave it", "nit", "feel free to
ignore me", "considered pedantic"), and authors adopted nearly all of her
hedged suggestions anyway. So treat the preferences in this file as defaults.
She also concedes readily when given a concrete reason: the expected scale
("1-3 outstanding requests"), a type that lives in another crate, a test that
consumes the type, a const-eval limitation, or a schema migration. When you
depart from a default here, write the reason at the site. A reason she can
read settles the question; a departure with no reason gets flagged.

None of these drew an objection, so don't contort code to avoid them:

- Long doc comments that explain *why*.
- `let ... else` that binds values, `?` on `Option`, and `.ok()?` instead of
  `.unwrap()` to avoid a panic site.
- `bool::then_some`.
- An explicit `sort_by_key` instead of a derived `Ord` ("maybe this is more
  explicit?").
- A manual `match` in a `const fn` where `Option::map` would be shorter.
  `Option::map` isn't const, and her own suggestion to use it there broke the
  build.
- `unreachable!` and `expect` with messages that state the invariant, and
  panicking when an FFI call violates its own contract.
- Deferred initialization for lifetimes ("that's cool and i didn't know you
  could do that!").
- Simple list-then-process designs at small scale, and saturating arithmetic
  where overflow is physically impossible.
- Larger cleanups deferred to follow-up PRs.
- An arbitrary tie-break, as long as it is deterministic and has a comment
  explaining it.

Readable doesn't mean minimal. Several accepted fixes made the code *longer*:
explicit `let`s, separate `let ... else` statements with separate errors,
named constants, and property lists written out in full. Choose the version a
reader understands on the first pass, even if it takes more lines.

---

## Before you hand it back

Re-read the diff against this list. She flagged each of these patterns at
least once. Most items have exceptions, listed in the sections above; a
departure is fine if the reason is written at the site.

**Code**

- [ ] No expression chains several fallible steps or conversions. Split it
      into `let`s.
- [ ] No `let (a, b) = (x, y)`, and no `let (Some(..), Some(..)) = (..) else`.
- [ ] No `let f = |..| ...` closure used as a constructor or called only once.
- [ ] Every private function with one caller earns its place (it names a
      concept, scopes `?`, wraps `unsafe`, or has tests). If it doesn't,
      it's inlined.
- [ ] No free function that builds a type defined in this crate, or does I/O
      through a client defined in this crate. Those are constructors or
      methods, unless the type lives in another crate or the function has
      side effects such as logging.
- [ ] No `fn ...(&self) -> String` that produces the type's canonical text.
      That's `Display`.
- [ ] No `&format!(` passed where an owned `String` would do, and no
      `.to_string()` in slog key-value pairs.
- [ ] No meaning carried by slice bounds, tuple positions, unnamed `bool`
      tuple elements, or `bool` arguments at call sites like `f(true, false)`.
- [ ] No collection that is built and immediately drained. No repeated
      defensive check for something a lower layer already guarantees.
- [ ] I searched for an existing helper, type, trait, or derive before writing
      a new one, and I checked the current signature of every API I called.
- [ ] Each type's inherent methods are in one `impl` block.

**Prose** (read each comment and message aloud)

- [ ] No dropped verbs. Function summaries start with a verb, and every
      sentence after a summary has a subject and a finite verb.
- [ ] No data object or abstraction performs an action it doesn't literally
      perform.
- [ ] No noun followed directly by a clause whose subject is a bare name,
      like "an identifier illumos doesn't define" or "the range devinfo
      uses".
- [ ] Every possessive is accurate, and every request goes in the right
      direction.
- [ ] No terms I made up. Every term is one the codebase already uses, or one
      I define.
- [ ] Every comment makes sense on its own, with no "same as above" and no
      "the X" that refers back to an earlier block.
- [ ] No comment says the same thing twice, and no "See [X]" pointer adds
      nothing.
- [ ] Every `Option` and `Err` in a public signature has its conditions
      documented, apart from can't-happen paths and standard trait impls.
- [ ] Everything surprising or non-obvious, and everything I explained in
      conversation, now has a comment.
- [ ] After every rename, the docs, log text, error text, and test names
      match.

**Logs and errors**

- [ ] The log level matches what the code does next, and each `error!` names
      the error rather than the bookkeeping.
- [ ] Messages say who failed to do what, include identifiers, and print the
      cause chain exactly once.
- [ ] Operator-facing text accurately describes what the system did, reads
      left to right, and leaves out internal addressing the operator can't
      act on.
