## Unreleased (2026-11-29, ratchets, #2181)

The fourth timing ratchet, `crates/xtask/tests/production_deadline_ratchet.rs`,
flags a test that arms a named production deadline on the real clock. Its
registry holds the budget-named `Duration`/`_ms` constants of `crates/*/src`
below the hang guard (harvested automatically, never `crates/test-support`)
plus every item a `// production-deadline: #<issue> <reason>` comment marks: a
constant the harvest cannot see, or a carrier `fn` that takes a marked
deadline to the ambient clock, so a test that calls the carrier runs it
(#2169 reached `DEFAULT_DEADLINE` through `Rig::start_with`, #2111 reached
`VERSION_PROBE_TIMEOUT` through `validate_definition_launch`). A finding is a
registered constant in a `tokio::time::timeout` first argument, in a
`sleep(..)`/`sleep_until(..)` argument (a `thread::sleep` too, never exempted
by `start_paused`), or on the right-hand side of a budget-named field,
assignment, `const`/`static` or `let` binding — or a registered carrier in
call position — in test code outside a `start_paused = true` item. The
per-file baseline may only go down; a test that legitimately arms a
production deadline on the real clock takes the usual
`// timing-allowed: #<issue> <reason>` escape, and a malformed
`production-deadline` marker is itself a failure. The named-constant timer
shape it also covers is what let
`crates/cli/tests/claude_package.rs` slip past the literal deadline ratchet.
