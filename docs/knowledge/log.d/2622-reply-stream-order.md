## Unreleased (2026-11-30, detached reply order is a contract, #2622)

- While detached, the worker writes every reply it owes the program — the OSC
  7501 probe reply and the basic-query replies (DA1/DSR 5/CPR, #2535) — in
  the order the requests arrived in the output stream, from one queue and one
  writer task. A real terminal answers in arrival order; the order matters to
  real programs.
- The measured case: pi 1.4.0 sends `ESC]7501;? ESC\` and `ESC[c` in one
  startup burst, and never announces `OSC 7501;state=idle` when the DA1 reply
  is processed before the probe reply (raw-PTY trace, 3/3 runs, 30 s window;
  probe-first or probe-only announces at ~0.2 s). With the old
  queries-first queue the DA1 reply always overtook the probe reply, pi
  skipped the announcement, and the detached session's first idle was decided
  by screen heuristics (`state_source=screen`) instead of `osc_progress` —
  the red Pi/Claude locked-release package jobs on the first push of #2622.
- Regression coverage without the real agent: one input chunk with probe+DA1,
  DA1+probe, and probe+DSR5+DA1 must produce replies in request order
  (`crates/session-worker/tests/terminal_queries.rs`); the probe-first rows
  fail on the pre-fix head, the DA1-first row passes on both.
