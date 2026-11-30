## Unreleased (2026-11-29, ratchets, #2181)

The fourth timing ratchet, `crates/xtask/tests/production_deadline_ratchet.rs`,
flags a test that arms a named production deadline on the real clock. Its
registry holds the budget-named `Duration`/`_ms` constants of `crates/*/src`
below the hang guard (harvested automatically, never `crates/test-support`)
plus every item a `// production-deadline: #<issue> <reason>` comment marks: a
constant the harvest cannot see, or a carrier `fn` that takes a marked
deadline to the ambient clock, so a test that calls the carrier runs it. A valid
marker that names no item (a doc comment or an attribute line in between) is
itself a failure, like a malformed one. A finding is a registered constant in a
`tokio::time::timeout` first argument, in a `sleep(..)`/`sleep_until(..)`
argument, on the right-hand side of a budget-named field, assignment,
`const`/`static` or `let` binding, in the argument position of a budget-named
parameter of a call to a same-file `fn` (the `capabilities.rs` probe shape
`run_semver_probe(&tool, VERSION_PROBE_TIMEOUT, .., &Instant::now)`; exempted by
`start_paused` unless the call also hands that fn's clock parameter the ambient
`Instant::now`, and not a finding at all when it hands an injected clock), or a
registered carrier in call position — plus every call in test code of a
test-local `fn` whose own body holds such a finding, chains included (the call
inherits the helper's clock: only an all-tokio-timer helper body is virtualized
by the caller's `start_paused`). A budget-named field, parameter or argument
counts only where the same file arms a clock (`Duration::from_*`, an `Instant`,
`tokio::time::timeout`/`sleep`, `sleep_until`, `thread::sleep`); a config-only
budget a test only serializes or validates, in a file that never arms a clock,
is not a finding (the fixture
`a_config_only_budget_field_is_not_flagged_but_the_armed_one_is`).
A `start_paused = true` item exempts tokio
timers and such deadline arguments, but never a carrier (the real carrier runs
on the std clock with a blocking run) and never `thread::sleep`.
The per-file baseline may only go down; a test that legitimately arms a
production deadline on the real clock takes the usual
`// timing-allowed: #<issue> <reason>` escape.

Inside test code the marker still registers the `const`/`static` it names, but
never an `fn`. That is what makes the named-constant timer shape governable:
the record-only `RECORD_WINDOW` of `crates/cli/tests/claude_package.rs` — the
constant that slipped past the literal deadline ratchets because a timer
argument names no literal — opts itself into the registry by marker, and its
one real-clock arming takes the `timing-allowed` escape (#495). An unmarked
test-defined budget stays outside the registry: the test chose that budget,
and marking it is the deliberate step that puts its timer and budget uses
under the ratchet.

Names and calls resolve to what the file itself defines, so a lexical scan
does not count a namesake: a name the file defines itself (a `const`/`static`/`fn`
anywhere in it) shadows the cross-file registry unless that same file
registers the name (its own marker, or its own production harvest) — the local
`SWEEP_GRACE` of `crates/daemon/tests/systemd_durable_worker.rs` is not the
`SWEEP_GRACE` of `crates/cli/src/service/settings.rs`. A call resolves to the
defining item: an associated `fn` counts only through its own impl block
(`Fixture::new` never makes `Vec::new`/`Command::new` count), and a method
call `.name(` only when the file defines or imports no other item of that name.

What the ratchet flags and what it does not, per the two #2181 shapes. A
test-local `fn` whose body arms a real-clock deadline is a helper and its
callers are flagged (chains included, the call inheriting the helper's clock;
the `Rig::start` -> `Rig::start_with` fixture mirrors the chain of
`crates/daemon/tests/health_socket/project_candidates.rs`). The pre-existing
call sites are flagged: a test that calls the marked carrier by name (the
`validate_definition_launch` call sites, from daaf6049a) and one that hands the
constant to a budget-named parameter of a same-file `fn` (the
`capabilities.rs:1576` probe call, from b26d8edf1). The #2111 shape — the
indirect reach through `session.new` — is not flagged.
Not flagged, as known gaps filed as design questions on #2181: the #2169
shape, where the deadline reaches the test through a `Default` config
(`..SessionRegistryConfig::default()` -> `CandidateConfig::default()` ->
`DEFAULT_DEADLINE`, the real pre-fix `Rig::start_with`) and the test file names
no registered constant — no lexical rule follows the `..T::default()` reach —
and the indirect RPC reach of #2111, where `package_methods.rs` sends
`session.new` over a real socket and the daemon's handler reaches the carrier.
Flagging either needs syn/rust-analyzer resolution or an opt-in carrier marker.

Test-code classification is the layer that decides whether a line is test code
at all, and a defect there misclassifies production lines as test-code hits: a
field-level `#[cfg(test)]` inside a struct literal must not extend the test span
over the following production fields. The classifier rejects a path prefix (`::`)
when it reads a field (`pohunek_test_support::hold_image!();` is not an
`ident :` field) and terminates the span at a depth-0 `;` as a safety net
(`a_cfg_test_field_does_not_extend_over_the_following_struct_fields`); the two
production lines in `crates/daemon/src/session/mod.rs` that the defect had
counted are no longer findings.
