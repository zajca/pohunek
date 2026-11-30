---
kind: added
---
The workspace has a benchmark harness for the hot paths the Rust guideline
M-HOTPATH names: Criterion targets under the owning crate's `benches/`
directory, run locally with `cargo bench -p pohunek-session-worker --bench
output_push` and documented in `docs/development.md`, "Benchmarks". The first
harness measures `OutputHub::push` per PTY read — alone, with drained output
subscribers, and with a subscriber that overflows into the terminal-snapshot
repaint recovery — so a hot-path change can attach a same-machine before/after
run to its pull request. CI never gates on the timings. A hand-run scenario in
the daemon suite, `cargo nextest run --release -p pohunek-daemon --test
remote_echo_latency --run-ignored only --no-capture`, measures keystroke echo
latency of a remote attach under an output flood through a user-space
throttling proxy, next to the idle baseline. ([#2247](https://github.com/zajca/pohunek/issues/2247), [#2537](https://github.com/zajca/pohunek/issues/2537))
