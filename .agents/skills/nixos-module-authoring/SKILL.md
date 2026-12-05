---
name: nixos-module-authoring
description: Patterns and verification techniques for writing NixOS modules in Eliza's flake — module-system hazards (fixpoint, eval cycles), freeform+typed option design, systemd unit architecture for stateful services, generated-shell discipline, and the mechanical verification playbook (drv-hash equivalence, extendModules testing). Use when writing or reviewing NixOS modules, nix option design, or generated systemd units/shell scripts.
---

# NixOS Module Authoring

Distilled from building a declarative ZFS dataset-management module
(`modules/nixos/profiles/zfs/datasets.nix` in Eliza's flake — read its
theory-of-operation header for a worked example of most patterns below).

## Module-system hazards

- **Top-level config keys must be static.** A config attrset key (or a
  `mkMerge` list length) that depends on an option value forces that option
  during the module fixpoint and deadlocks: `_module.check` → your config →
  the option → `_module.check`. Compute dynamic *names* only inside nested
  values (`systemd.services = listToAttrs (map ...)` is fine when the
  top-level key `systemd.services` itself is unconditional).
- **Control what you force.** `x != null` on a submodule option forces only
  WHNF, not the fields inside — deliberately exploit this when fields contain
  values like `config.age.secrets.*.path` whose forcing would create cycles.
  Leave a comment at the site; this invariant is invisible and easy to break.
- **Extending `systemd.services.<name>`** with new per-service options:
  declare `options.systemd.services = mkOption { type = attrsOf (submodule
  ({ name, config, ... }: { options.myOption = ...; config = mkIf ... })); }`
  — submodule types merge with the upstream declaration. Precedent:
  `systemd-confinement` in nixpkgs. Use the `name` arg in error messages;
  prefer eval-time `throw` with actionable text (list the valid values) for
  resolution failures — typo-catching at eval is a feature worth designing for.

## Option design (RFC 42, adapted)

- Freeform attrset (`freeformType` submodule) + typed options for the subset
  that is commonly used and dangerous to spell freehand. Generate the typed
  options and their render functions from a single table (`{ property;
  render; type; description; }`) so option docs and behavior can't drift.
- **When declaring a value is itself semantically loaded** (e.g. declared
  properties become config-owned and reconciled), typed options must default
  to `null` = "not declared" — a non-null default silently takes ownership
  fleet-wide. This inverts the usual settings-module habit of harmless
  defaults; call it out in comments.
- Assert against defining the same underlying key via both the typed option
  and the freeform spelling (`builtins.intersectAttrs` on the rendered set).
- Encode per-value spelling gotchas in the render layer (ZFS: `atime` wants
  on/off, `com.sun:auto-snapshot` wants true/false) so authors never have to
  remember them.
- Validate cheap invariants in types: `strMatching "[0-7]{3,4}"` for modes,
  absolute-path patterns for mountpoints. nixpkgs lib has no shared type for
  most of these (verified: only `homeMode` validates modes, inline) — inline
  `strMatching` matches in-tree best practice.
- `mkDefault` on a *list* option means a plain user assignment replaces the
  whole list. If your entries are load-bearing (e.g. safety-critical ignore
  lists), omit the priority so user additions concatenate.

## systemd architecture for stateful/late services

- **Fail-open boot, fail-closed consumers**: gate consumers on a target that
  is `requiredBy` (not wanted by) the worker service and only `wantedBy`
  multi-user.target. Consumers need `requires` + `after` on the target;
  `after` alone lets them start against missing state. Provide per-service
  sugar (an option that resolves paths → units) rather than documenting the
  discipline and hoping.
- **Reload, don't restart, on switch**: `nixos-rebuild switch` stops-then-
  starts changed units; the stop propagates through `Requires` and unchanged
  consumers are never started again. If the worker is idempotent, set
  `reloadIfChanged = true` with `ExecReload = ExecStart` (precedent: NixOS
  firewall). Reload failure leaves the previous good state active — usually
  the right semantics for incremental changes.
- `after` on a nonexistent unit is harmless (ordering is ignored);
  `requires` on one breaks activation. Make conditional dependencies
  conditional only on the `requires` side.
- `RuntimeDirectory` persists across reloads within one activation —
  truncate per-run state files (`: > file`), never `touch`, or state leaks
  between ExecStart and later ExecReloads.
- For anything mounted outside systemd mount units, `RequiresMountsFor`
  doesn't work; a custom target is the only gate handle.

## Generated shell discipline

Applies to any Nix-generated shell script:

- `writeShellApplication`: shellcheck at build time is free validation —
  build the script's derivation as a check.
- Bind `escapeShellArg` results in per-item `let`s when used ≥2 times, with
  the convention *bindings hold the escaped form*; raw `${d.name}` appears
  only inside quoted message text. State the convention in a comment.
- Rationale comments live in Nix (above the generator, once); the generated
  script keeps only short step markers — the script is what an operator
  reads during an incident, and per-item comments would repeat N times.
- Watch tool auto-behavior interacting with idempotency: e.g. `zfs create`
  auto-mounts, silently bypassing your mount step exactly once — prefer
  explicit two-phase (`zfs create -u`, then your mount path).

Only when the script runs as a systemd unit (ExecStart/ExecReload/etc.):

- Log with sd-daemon `<N>` priority prefixes on stdout/stderr — journald
  parses them per line for unit streams (`SyslogLevelPrefix=`, default on),
  so messages get real priorities with no extra processes. Outside a unit
  the prefixes are meaningless (they print literally in a terminal; note
  that in the script if it's ever run by hand). `systemd-cat` is the tool
  for getting *non-unit* output into the journal, not for unit scripts.
- Per-run state files belong in `$RUNTIME_DIRECTORY` — but see the systemd
  section: it persists across reloads within an activation, so truncate
  (`: >`), never `touch`.

## Verification playbook (do these, don't assert)

- **Refactor equivalence**: identical drv hash proves byte-identical output
  (content addressing as proof — strongest available). For comment-only
  passes, diff generated artifacts with comment/blank lines stripped.
- **Test options non-destructively** with `extendModules`:
  `nix eval --impure --expr 'let f = builtins.getFlake "git+file:///path"; in (f.nixosConfigurations.host.extendModules { modules = [ {...} ]; }).config...'`
  Test the *negative* case too (expected throws with good messages).
- **Assertions without building**: `nix eval '.#nixosConfigurations.<h>.config.assertions' --apply 'as: map (a: a.message) (builtins.filter (a: !a.assertion) as)'` — expect `[]`.
- **Build one unit's script**: get the drv via
  `--apply 'e: builtins.attrNames (builtins.getContext e)'` on ExecStart,
  `nix-store --realise` it, read the result.
- **Verify upstream behavior from source, not recall** — fetch the pinned
  dependency's actual code (check the locked rev). Multiple review claims in
  the source session died on verification, in both directions. Grep the
  pinned nixpkgs (`nix eval --raw '.#...pkgs.path'`) for prior art before
  inventing types or patterns.
- Fleet regression: eval every host's `toplevel.drvPath` after touching
  shared modules; distinguish new failures from pre-existing ones by
  grepping traces for your module's names.

## Working with Eliza on modules

- **She edits concurrently while you work.** Re-read a region immediately
  before every edit; stale anchors and mid-air collisions are routine, and a
  fuzzy-matched edit against drifted text can splice blocks into the wrong
  nesting (this happened). Her interleaved edits (renames, comment rewrites,
  let-refactors) are improvements — preserve them, match their style, never
  revert them; if a diff looks like it undid her work, verify with
  `git diff` and show the evidence.
- **Cadence**: design questions ("is X a good idea?", "pros/cons?") get an
  answer first, implementation after her ack — unless she asked in
  implementation mode or the change is small and clearly blessed. "Explain,
  don't change" is literal.
- **Docs layering**: module docs (header + option descriptions) own
  mechanism and invariants; host READMEs own system-specific config and the
  irreducibly manual operations only. When docs duplicate, move generic
  content into the module and leave a pointer.
- Fidelity is production-intent: theory-of-operation headers, invariants
  stated where they're maintained, silent failure treated as the worst bug
  class (prefer loud eval errors > loud runtime errors > warnings >>
  silence). New mechanisms should carry their own verification, and known
  gaps get flagged explicitly rather than papered over.
