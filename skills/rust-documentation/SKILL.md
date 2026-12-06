---
name: rust-documentation
description: How to write documentation and comments for Rust code
disable-model-invocation: false
---

# Rust documentation style

Synthesized (June 2026) from primary-source readings of Rust std (`Vec`,
`option`, `pin`, `mpsc`, slice methods), Tokio (crate root, `sync`, `select!`,
`task`, `runtime`, `Mutex`), Eliza Weisman's crates (`tracing`, `sharded-slab`,
`thingbuf`), and Rain Paharia's / Oxide's crates (`camino`, `guppy`, `iddqd`,
`dropshot`, `steno`, `typify`). 

Calibrated (Aug 2026) against Eliza's line-by-line rewrite of generated docs in
omicron (`nexus-types` fm config). Apply when writing or revising rustdoc and
code comments in Rust projects.

## The mindset

Documentation is the specification, the argument, and the map of the negative
space — not a description of the code. Write from the reader's *next
question*, including the questions whose answers are "no," "don't," and "use
something else."

## Altitude and omission

- Write each layer at its reader's level of access: name only concepts reachable
  from the API the reader is holding. An implementation concept — an internal
  type, an algorithm, a data structure — appears at the layer that owns it,
  never above it. (Tokio's crate root does not mention its intrusive wait lists;
  a crate root that names an internal identity type its API never exposes is
  leaking.)
- Motivation outranks mechanism. At the public layer, say what the reader can
  rely on and why it matters *to them*; push the how down to the design docs and
  link. "Why" that doesn't change what the reader does is trivia.
- Never document what the types already prevent. A rule the compiler enforces is
  stated by the compiler; prose restating it is noise, and prose warning against
  the impossible ("never do X" where X cannot be written) actively misleads.
  Document only the rules left to the reader.
- The measure of documentation is also what it *omits*: every sentence competes
  with the contract the reader came for. Cut superfluity before polishing it.
- (added Aug 2026) The leak runs both directions: naming a downstream consumer
  from a lower layer (a specific CLI tool in a types crate's docs) is the same
  violation as an internal type surfacing in the crate root. In general, prefer
  to say what the interface is *for* without naming who calls it.
- (added Aug 2026) Don't enumerate struct fields in prose except when the
  specific fields are relevant — the field list is visible directly below and
  the prose copy rots when fields change. Describe the *pattern* the fields
  share ("the config-setting fields are nullable; `NULL` means use the
  default"), not the roster.

## Where the effort goes

(added Aug 2026)

Documentation effort is proportional to how much the API's *shape*
under-explains itself — not uniform coverage. Review feedback shows the
characteristic generated-docs failure is **inversion**: terse on the
flagship abstraction, generous on the periphery.

- The type whose shape provokes a question ("why is this generic?", "why
  an enum and not an `Option`?") is where the paragraphs go. A reader
  arrives there confused; meet them with the full design story,
  conversationally, with a worked example. Compression is for reference
  material, not for rationale.
- Five obvious lines of code get zero lines of docs. If the body is
  shorter than the doc comment and says the same thing, delete the doc
  comment.
- Trait impl blocks (`From`, `TryFrom`, `FromStr`) rarely need doc
  comments, unless the conversion is particularly interesting. In RustDoc
  rendering, however, these doc comments are not always obvious to the reader;
  so if an impl encodes a convention worth stating (a parse keyword, a `NULL`
  mapping), prefer to state it on the type-level documentation where the reader
  is likelier to find it.
- The coverage bar varies by crate role. On a widely-consumed domain-types
  layer, every public method gets at least a one-sentence summary — even
  near-obvious accessors. In internal plumbing crates (db models,
  conversion layers) read only by maintainers who read the code anyway,
  obvious constructors and conversions go bare.
- Defensive can't-happen error paths don't need an `# Errors` section; the
  error message itself carries the story.



## First sentences

- Every doc comment opens with one complete, standalone sentence that survives
  extraction into a module listing. Verb-first, present tense, third person:
  "Removes the specified range from the deque in bulk, returning all removed
  elements as an iterator."
- If the item has dangerous or surprising semantics, the first sentence
  carries them. `select!`: "Waits on multiple concurrent branches, returning
  when the **first** branch completes, cancelling the remaining branches."

## Layering

- Each level answers a different question. Crate root: why this exists, plus a
  guided tour. Module: the concept, plus which-of-these-do-I-want. Type: the
  structure, plus its guarantees. Method: the precise contract, hazards,
  examples.
- Hand off between layers with explicit links; don't duplicate prose across
  layers — except hazards, which repeat (see Hazards).
- Split audience docs from design docs: end-user material at the crate root,
  design essays in module docs, with explicit cross-pointers each way ("end-user
  documentation lives in the crate docs; here we discuss the design choices").
- An empty `pub mod` whose only content is documentation is a legitimate way to
  give internals or design rationale its own linkable rustdoc page
  (`sharded_slab::implementation`).
- (added Aug 2026) - A contract has one canonical home; other surfaces point at
  it rather than elaborating a second version. A `validate` method under a type
  that already has a `# Validation` section stays a one-liner — extending it
  creates a competing copy that will drift.


## Vocabulary

- Mint each term once, in italics, at its definition site; define it by contrast
  with something the reader already knows ("Unlike a log line that represents a
  *moment in time*, a span represents a *period of time*"). Use the term with
  total consistency thereafter.
- Introduce new APIs as deltas from known ones, and enumerate the deltas
  exhaustively ("acts similarly to `std::sync::Mutex`, with two major
  differences: …").
- Avoid inventing jargon or metaphors except when absolutely necessary. Use
  established terminology whenever it exists. Avoid vague terms like "seams",
  "load-bearing", and "contours".
- (added Aug 2026) Mint a term **only if it will be used again**. For a one-shot
  explanation, narrate the mechanism with a concrete example instead of
  compressing it into vocabulary: "the default for a setting may change in a
  future release — 2500 today does not mean 2500 forever" teaches more than
  labeling the behavior "*floating*" and moving on. A minted term that never
  recurs is compression with no decompressor.
- (added Aug 2026) Anchor abstractions to the concrete thing the reader can see,
  such as other parts of the API: "a field on the [`FmConfig`] struct" beats
  "names a configuration setting"; a link to `Self::Value` beats prose
  describing an associated type.
- (added Aug 2026) Use the project's established vocabulary for its own concepts
  ("system-defined" vs. "software-defined" — check neighboring docs before
  coining a variant).


## Contracts

- State preconditions immediately after the summary sentence, with the
  consequence of violation classified precisely: panic, error, UB, or
  "unspecified and meaningless" — these are different promises.
- Enumerate every return arm ("If the value is found then … If not found
  then …").
- Separate guarantees from explicit non-guarantees. Announce deliberate
  non-specification rather than staying silent ("The order of these fields is
  completely unspecified").
- Give the reason for each guarantee ("`Vec` will never automatically shrink
  itself … This ensures no unnecessary allocations occur"). Where useful,
  state contracts at two rigor levels: informal sentence first, then "More
  formally: …".
- Document complexity when it routes a decision ("This does not preserve
  ordering, but is *O*(1). If you need to preserve the element order, use
  `remove` instead.").

## Negative space

- Document when *not* to use the thing, and name the better alternative with a
  link — including competitor crates, with the loss case admitted plainly.
- Steelman the alternative before arguing against it ("This is the right
  decision for the standard library… However, …").
- Answer anticipated-but-absent features as headed FAQ entries ("What about
  generic handlers? There's no mechanism for this. Instead, …").
- Known bugs and limitations get issue links and the mechanism behind them, plus
  the path out if one exists.
- (added Aug 2026) Consider a "why this design and not the obvious simpler one"
  paragraph for abstractions whose shape raises the question ("this may seem
  more complex than just a `Default` impl; however, …"). Reach for such a
  paragraph only when the design is meaningfully counterintuitive or unexpected.
  If it isn't, simply describe the design as it exists.
- (added Aug 2026) **Never fabricate design rationale.** A plausible-sounding
  wrong "why" is worse than none — it confidently misleads the next maintainer.
  Recover the real motivation from how the code is used, from history, or from
  asking the author; if unrecoverable, omit the rationale rather than inventing
  one.


## Decision guidance

- "Which one do I use?" is first-class content: bolded cardinalities as prose
  decision tables, decision trees, "Which kind of X should you use?" headings.
- Segment by persona where the advice differs (library author vs application
  author; prototyping vs production).
- Be unhedged in recommendations ("you should use `spawn_blocking`"). Reserve
  hedges for honest uncertainty ("behavior at the time of writing"; "this list
  is not exhaustive").
- (added Aug 2026) Cross-reference sibling methods by use case, not by algebra:
  "if you also need to transform the value, see `map_override`" routes a
  decision; "inverse of `From<Option>`" states a relation the reader cannot act
  on.
- (added Aug 2026) Frame methods by their consumer's role where a type serves
  several ("intended for use by consumers of the config setting" vs. the
  storage-conversion methods) — the role names which method the reader wants.


## Hazards

- Use named recurring sections, applied uniformly everywhere they're
  relevant: `# Panics`, `# Errors`, `# Safety`, `# Cancel safety`,
  `# Leaking` — whatever taxonomy the crate needs, kept consistent.
- Explain the mechanism, not just the prohibition. Pair every warning with
  ranked alternatives that each have runnable code.
- Repeat the hazard at every surface it is reachable from, linking to one
  canonical explanation.
- Teach the meta-skill where possible ("To determine whether your own methods
  are cancellation safe, look for the location of uses of `.await` …").

## Examples

- Asserts are the specification, and their looseness must mirror the
  contract's looseness: `assert!(matches!(r, Ok(1..=4)))` for an unspecified
  index, never a pinned value the contract doesn't promise.
- Error paths are labeled, first-class examples. Anti-examples are valuable:
  deliberately wrong code marked `should_panic` ("This example shows how not
  to do it!"), immediately followed by the corrected version with the failure
  mechanism narrated.
- Comments inside examples narrate state and invariants, never syntax
  ("// The `rx` half returns `None` once **all** `tx` clones drop").
- Escalate: minimal toy first, realistic architecture later. Label scenarios
  ("**Example:** sending data from many tasks over a single socket").
- Hide scaffolding with `#` lines so doctests compile and run while the
  rendered snippet stays focused.

## Trust signals

- Document the verification strategy as its own section (`# Testing`:
  proptests against an oracle, snapshot pins on wire formats, fuzzing,
  miri/loom for unsafe) — and invite contributions to gaps.
- State MSRV and stability as policy with rationale, not a bare number.

## Voice

- Present-tense indicative for behavior; second person for the reader's
  obligations and choices; "we" for pedagogy and design rationale.
- State opinions as opinions, then immediately supply the argument.
- Humor is fine but quarantined to informal zones and placed last (name
  etymology as the final section).
- Bold and italics carry normative weight ("**must be sorted**"); never decorate
  with them.
- Avoid vocabulary associated with the rationalist movement unless it is truly
  the best word for the job.
- Do not use jargon for jargon's sake. Prefer simple language, and apply
  technical terminology precisely.

## Code comments (non-doc)

- A comment states a constraint or invariant the code cannot show — never
  what the next line does, where the code came from, or that a change is
  correct.
- Narrate the why: the rejected simpler alternative, the ordering
  requirement, the failure mode being avoided.
- Tag TODOs with a category and the full reasoning (`TODO-cleanup: …`), not a
  bare `TODO`.
