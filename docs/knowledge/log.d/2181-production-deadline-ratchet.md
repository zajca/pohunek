## Unreleased (2026-11-29, ratchets, #2181)

The fourth timing ratchet, `crates/xtask/tests/production_deadline_ratchet.rs`,
flags a test that arms a named production deadline on the real clock. Its
registry holds the budget-named `Duration`/`_ms` constants of `crates/*/src`
below the hang guard (harvested automatically, never `crates/test-support`)
plus every item a `// production-deadline: #<issue> <reason>` comment marks: a
constant the harvest cannot see, or a carrier `fn` that takes a marked
deadline to the ambient clock, so a test that calls the carrier runs it (#2111
reached `VERSION_PROBE_TIMEOUT` through `validate_definition_launch`, the
marked real carrier). A finding is a registered constant in a
`tokio::time::timeout` first argument, in a `sleep(..)`/`sleep_until(..)`
argument (a `thread::sleep` too, never exempted by `start_paused`), or on the
right-hand side of a budget-named field, assignment, `const`/`static` or `let`
binding — or a registered carrier in call position — in test code outside a
`start_paused = true` item. The per-file baseline may only go down; a test
that legitimately arms a production deadline on the real clock takes the usual
`// timing-allowed: #<issue> <reason>` escape, and a malformed
`production-deadline` marker is itself a failure.

Inside test code the marker still registers the `const`/`static` it names, but
never an `fn`. That is what makes the named-constant timer shape governable:
the record-only `RECORD_WINDOW` of `crates/cli/tests/claude_package.rs` — the
constant that slipped past the literal deadline ratchets because a timer
argument names no literal — opts itself into the registry by marker, and its
one real-clock arming takes the `timing-allowed` escape (#495). An unmarked
test-defined budget stays outside the registry: the test chose that budget,
and marking it is the deliberate step that puts its timer and budget uses
under the ratchet. The #2169 reach, by contrast, ran through the test-local
`Rig::start_with` helper; it is not production code, and no marker can
register a test-defined function as a carrier, so the registry holds no #2169
carrier — the production side of that reach (the `project.candidates`
handler) is reached through the daemon API, never called by name in tests.
