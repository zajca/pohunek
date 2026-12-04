---
type: research
status: final
summary: >-
  The three heavy CI shards held 3689 tests and 2762.9 s of test time in the
  profiling run; the seven named groups held 78.6 %. Four measured fixes were
  implemented in pull request #2671 (detector startup grace, popup grace,
  Hermes smoke log bound, socket-limit binary search); the restart handoff was
  withdrawn to issue #2675. Across the seven after samples the total falls by
  240.8-598.7 s (8.6-21.5 %); the four samples of the shipped code sit on the
  budget line (median walls 4m36s / 3m58s / 4m20s against 4m28s / 4m15s /
  4m44s).
  Nine causes are kept with a recorded reason. The shard medians are
  re-measured by scripts/ci-budgets only after the merge.
---

# Heavy test parts: profile for [#2642](https://github.com/zajca/pohunek/issues/2642)

Profile of the three heavy CI shards (`tests (heavy 1/3, PTY + Hermes)`,
`2/3`, `3/3`) requested by issue
[#2642](https://github.com/zajca/pohunek/issues/2642): per-test time distribution
for the
named groups, the slowest 20 tests with what each one waits on, and a
disposition (measured fix or recorded reason to keep) for every slow cause.

The four fixes are implemented in
[pull request #2671](https://github.com/zajca/pohunek/pull/2671) (one commit per
cause); the restart handoff (C3) was withdrawn to
[issue #2675](https://github.com/zajca/pohunek/issues/2675). This document
carries the profiling data, the measured before/after samples, and the reasons
for the nine causes that are kept. Every number is labelled **CI** or
**local**.

## Summary

* The three heavy shards held 3689 tests and 2762.9 s of CI test time in the
  profiling run; the seven named groups hold 2173.0 s (78.6 %). The 20 slowest
  tests hold 543.6 s (19.7 %).
* The budget gap at profiling time (CI, `scripts/ci-budgets`, 2026-12-02) was
  40 s / 25 s / 31 s of step wall on heavy 1/3, 2/3, 3/3; the issue's 12/22/4 s
  is an older window.
* Four causes were measured and are implemented: a 3 s detector startup grace
  paid by ~110 tests, an 8 s popup grace paid by 27 dialog tests, a 30 s
  Hermes-smoke log bound, and a linear ~90-spawn socket sweep. Measured local
  deltas: −16.05 s, −9.46 s, −28.3 s (smoke self-test 33.5 s→5.2 s) and
  −2.91 s on the representative tests. A fifth cause, the restart that paid the
  whole worker connect deadline, was withdrawn: its test-side release did not
  remove the wait (C3, issue #2675).
* Nine causes are recorded as keep: the restart lease (C3, withdrawn to its own
  issue), the forced-close worker timeouts (10 s
  commit, 30 s drain; no worker config shortens them), the overlay reconcile
  interval, the canary scenario bounds, the ensure_runtimes cells, the daemon
  lib long tail, health_socket's git/session base, the 8 s negative turn wait
  (it must outlast the 5 s debounce), and the four-kind program-status loop
  (already fast after the startup-grace fix).
* Against base-commit run 46935227922 the six after samples of the branch
  measure 2787.1 → 2271.0 s (run 47055204354), 2787.1 → 2370.4 s (run
  47062151484), 2787.1 → 2546.3 s (run 47067823404), 2787.1 → 2188.4 s (run
  47107398612), 2787.1 → 2296.5 s (run 47113348930) and 2787.1 → 2249.3 s
  (run 47118772153): **−240.8 s to −598.7 s, −8.6 % to −21.5 %**. Their step
  walls are
  4m49s / 3m54s / 4m21s, 4m34s / 4m23s / 4m36s, 4m44s / 4m03s / 6m04s,
  4m29s / 3m59s / 4m11s, 4m06s / 3m57s / 4m51s and 4m59s / 4m25s / 4m01s
  against budgets 4m28s / 4m15s / 4m44s. The first three samples still carried
  the withdrawn restart handoff; the last three are the shipped code, which
  does not. Their median is 4m29s / 3m59s / 4m11s: heavy 1/3 1 s over,
  2/3 16 s under, 3/3 33 s under. Each single sample is over on one or two
  shards, so the shipped head is on the budget line, not clearly inside it. The
  branch run has 3783 cases to the base run's 3775 (`main` advanced by eight
  tests, about 1.1 s, split 3/2/3). Two consecutive base runs differ by 175 s
  on heavy 1/3, so one sample cannot attribute a shard; the post-merge
  `ci-budgets` median decides.

Numbers are labelled **CI** or **local** throughout. They are not
interchangeable: CI runs the debug nextest archive on 4-vCPU `ubuntu-26.04`
runners with the `heavy` nextest profile (4 test threads), while the local
numbers come from one developer host with a different CPU count and a
different filesystem.

## Measurement sources

* **CI per-test times**: the `nextest-junit-heavy-{1,2,3}` artifacts of
  `ci.yml` run [46490277937](https://github.com/zajca/pohunek/actions/runs/46490277937)
  (push, head `660a04d39`, 2026-11-30), the same run the
[#2640](https://github.com/zajca/pohunek/issues/2640) plan measured.
  The three reports hold 3689 test cases and 2762.9 s of test time
  (3689 = 1237 + 1245 + 1207; nextest `time` attributes summed).
  The heavy shards are `--partition hash:K/3` of the heavy list
  (`scripts/test-partitions`), so a group's time is split across the shards by
  test-name hash, not by cost.
* **CI before/after pair**: the base-commit push run
  [46935227922](https://github.com/zajca/pohunek/actions/runs/46935227922)
  (head `19bd06c67`, the branch base before it was rebased onto `7041cbfa0`,
  the Pi launch-hook commit) and seven after samples: runs
  [47055204354](https://github.com/zajca/pohunek/actions/runs/47055204354),
  [47062151484](https://github.com/zajca/pohunek/actions/runs/47062151484),
  [47067823404](https://github.com/zajca/pohunek/actions/runs/47067823404),
  [47107398612](https://github.com/zajca/pohunek/actions/runs/47107398612),
  [47113348930](https://github.com/zajca/pohunek/actions/runs/47113348930) and
  [47118772153](https://github.com/zajca/pohunek/actions/runs/47118772153) and
  [47183667267](https://github.com/zajca/pohunek/actions/runs/47183667267);
  the last four are the shipped code.
  The base run holds 3775 cases in that partition and the branch runs 3783,
  because `main` advanced by eight tests since the base; the After section
  below compares them as a range. The profiling run 46490277937
  is 102 commits older and is used only for the distribution and slowest-test
  sections above.
* **CI budget state**: `python3 scripts/ci-budgets` on 2026-12-02
  (live window: newest 30 green push runs of `ci.yml`). Its output is quoted
  verbatim in "Budget state".
* **Local per-test times**: this worktree on 2026-12-02, AMD Ryzen 9 9900X
  (24 CPUs), Linux 7.3.6, debug build with the pinned libghostty-vt 1.0.2
  (`scripts/build-libghostty-vt`, Zig 0.17.0). Each A/B pair runs the same five
  representative tests sequentially (`--profile ci --test-threads 1`) with
  `TMPDIR` short enough for the worker sockets (the data disk; `/r/p2642` for
  the socket-limit test) and `POHUNEK_WORKER_BIN`/`POHUNEK_REAPER_BIN` named
  explicitly, because this worktree's test binaries land outside a `deps`
  directory. The host is shared with other agent worktrees and carried a load
  average of 8–27 during the runs, so the absolute local times are inflated and
  noisy; the A/B deltas are reported because the patched waits are fixed
  durations that load does not stretch. The local filesystem is btrfs with
  reflink, so local file copies understate CI.

The named groups are nextest suites (test binaries) selected into the heavy
shards by `scripts/test-partitions`:

| Group | Heavy-shard share | Full suite |
| --- | --- | --- |
| `pohunek-daemon::health_socket` | 341 tests | 341 tests (whole binary is heavy) |
| `pohunek-daemon` | 1609 tests | 2815 lib unit tests (1206 run in the fast daemon shard) |
| `pohunek-daemon::ensure_runtimes` | 163 tests | whole binary |
| `pohunek-daemon::program_status_session` | 41 tests | whole binary |
| `pohunek-cli::all` | 113 tests | 1002 tests in the binary (the rest run in the fast CLI shard) |
| `xtask::claude_canary_capture` | 19 tests | whole binary |
| `pohunek-daemon::forced_close_stop` | 5 tests | whole binary |

## Per-test time distribution (CI)

Test time is the sum of nextest JUnit `time` attributes, not the shard wall.
`topN` is the share the N slowest cases of that group hold.

| Group | Tests | Test time | h1 | h2 | h3 | median | p75 | p90 | p95 | p99 | max | top10 | top20 | top50 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `pohunek-daemon::health_socket` | 341 | 697.2 s | 159.1 | 352.7 | 185.5 | 0.53 s | 1.28 s | 5.08 s | 11.59 s | 15.34 s | 41.86 s | 187.5 s | 303.7 s | 510.5 s |
| `pohunek-daemon` | 1609 | 474.9 s | 146.2 | 160.0 | 168.6 | 0.13 s | 0.29 s | 0.67 s | 0.99 s | 3.10 s | 9.54 s | 64.0 s | 97.2 s | 142.6 s |
| `pohunek-daemon::ensure_runtimes` | 163 | 263.0 s | 63.1 | 71.2 | 128.6 | 0.76 s | 1.49 s | 4.96 s | 6.19 s | 15.22 s | 15.73 s | 91.9 s | 144.8 s | 205.4 s |
| `pohunek-daemon::program_status_session` | 41 | 227.8 s | 73.7 | 74.5 | 79.5 | 4.76 s | 6.77 s | 7.59 s | 11.91 s | 18.93 s | 18.93 s | 94.6 s | 150.9 s | 227.8 s |
| `pohunek-cli::all` | 113 | 200.4 s | 85.2 | 84.5 | 30.7 | 0.61 s | 1.68 s | 2.62 s | 5.88 s | 35.94 s | 37.09 s | 121.2 s | 145.1 s | 187.3 s |
| `xtask::claude_canary_capture` | 19 | 200.3 s | 111.7 | 26.4 | 62.2 | 7.93 s | 16.79 s | 31.79 s | 39.20 s | 39.20 s | 39.20 s | 182.8 s | 200.3 s | 200.3 s |
| `pohunek-daemon::forced_close_stop` | 5 | 109.5 s | 35.0 | 2.2 | 72.3 | 2.21 s | 31.80 s | 72.32 s | 72.32 s | 72.32 s | 72.32 s | 109.5 s | 109.5 s | 109.5 s |

The seven groups hold 2173.0 s, **78.6 %** of the heavy test time.

The same data as a bucket histogram (number of cases per bucket, CI):

| Group | <0.1 s | 0.1–0.5 s | 0.5–1 s | 1–2 s | 2–5 s | 5–10 s | 10–30 s | 30 s+ |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `pohunek-daemon::health_socket` | 42 | 125 | 72 | 33 | 34 | 4 | 29 | 2 |
| `pohunek-daemon` | 629 | 760 | 140 | 57 | 14 | 9 | 0 | 0 |
| `pohunek-daemon::ensure_runtimes` | 2 | 60 | 44 | 27 | 14 | 14 | 2 | 0 |
| `pohunek-daemon::program_status_session` | 0 | 0 | 3 | 1 | 21 | 13 | 3 | 0 |
| `pohunek-cli::all` | 31 | 24 | 15 | 22 | 13 | 5 | 1 | 2 |
| `xtask::claude_canary_capture` | 5 | 0 | 1 | 0 | 1 | 5 | 5 | 2 |
| `pohunek-daemon::forced_close_stop` | 0 | 0 | 0 | 2 | 1 | 0 | 0 | 2 |

Distribution shape per group:

* `health_socket` — bimodal. 42 cases < 0.1 s and 239 cases < 1 s (real git and
  session fixtures), then 29 cases at 10–30 s and 2 above 30 s. The 11.4–12 s
  band alone holds 26 cases (301.5 s, 43 % of the group): the captured Codex
  dialog matrix plus four kept-Claude dialog tests.
* `pohunek-daemon` (lib) — a long tail. Median 0.13 s, p90 0.67 s, and the 20
  slowest cases hold only 97.2 s of 474.9 s. No fixed wait dominates; the cost
  is 1609 in-process fixtures.
* `ensure_runtimes` — 61 cases between 0.5 and 1.5 s and 7 cases at 5.5–6.2 s,
  but the bulk is the holder-contract table halves (27 cells in the Claude first half)
  whose per-cell `pohunekd` runs cost ~0.5–0.8 s each.
* `program_status_session` — flat 4–7 s: 13 cases at ~4 s, 10 at ~5 s, 8 at
  ~7 s. This is the 3 s detector startup grace plus one session start, repeated
  by tests that create several sessions.
* `pohunek-cli::all` (heavy share) — 25 cases at ~0.5 s and 21 at ~1.5–2 s
  (one CLI process each), plus two 36–37 s outliers (Hermes smoke self test,
  Tailscale overlay retry/reconcile).
* `claude_canary_capture` — 19 cases, 10 of them 5 s or more; every capture
  case starts a real daemon, installs the runtime package, and drives the real
  `xtask`/`pohunek` binaries.
* `forced_close_stop` — 5 cases, two of them bounded by fixed worker timeouts
  (31.8 s and 72.3 s).

## Slowest 20 tests (CI) and what they wait on

Wait classes, in the order they dominate each row: **real time** (labelled
`sleep/timeout`: a fixed duration elapses), **process start** (a real binary is
spawned), **PTY/session** (worker, PTY and session creation), **I/O** (file
copies, package extraction, git subprocesses). No test in this list waits on a
Rust build: the Hermes smoke self-test drives a controlled stand-in and
compiles nothing.

| # | Test | Shard | Time | What it waits on |
| ---: | --- | --- | ---: | --- |
| 1 | `forced_close_stop::a_late_exit_after_the_stop_gave_up_honours_the_stop_intent` | h3 | 72.32 s | sleep/timeout: three ~24 s waits (a 24 s stop grace, a 24 s kill-reap deadline, and the late commit/sweep), bounded by the worker's fixed 10 s terminal-commit timeout. PTY/session: escaped holder keeps the PTY open. |
| 2 | `health_socket::claude_kept_session_restart_drops_the_deferred_prompt` | h2 | 41.86 s | sleep/timeout: 8 s popup grace + 3 s detector startup grace + the 30 s `worker_connect_deadline` the restart consumes; PTY/session: two daemon instances adopt one live worker. |
| 3 | `health_socket::claude_kept_session_restart_after_answer_drops_the_deferred_prompt` | h2 | 41.72 s | Same path as row 2 (answered variant). |
| 4 | `claude_canary_capture::every_scenario_matches_the_expected_table` | h3 | 39.20 s | sleep/timeout: scripted 1–2 s stand-in delays and the 3 s startup grace per scenario; PTY/session: five sessions (worker + PTY + daemon) with one `xtask`/CLI step each. |
| 5 | `cli::all::hermes_plugin_suites::release_plugin_smoke_self_test_passes` | h1 | 37.09 s | sleep/timeout: 30 s of it is the `ignores-local-only` case polling the daemon log to its 30 s readiness bound (measured: the self-test drops to 5.2 s (local) when that bound is 2 s); process start: the other ~10 smoke runs each start and stop a daemon. |
| 6 | `cli::all::overlay_tailscale_daemon::a_listed_overlay_retries_for_its_cli_and_follows_an_address_change` | h2 | 35.94 s | sleep/timeout: 5 s bind retry plus the 30 s listener reconcile interval (both production constants). process start: `pohunekd` and the fake CLI. |
| 7 | `forced_close_stop::an_exited_worker_still_answering_after_a_restart_honours_the_stop_intent` | h1 | 31.80 s | sleep/timeout: the worker's fixed 30 s post-exit drain before the forced close; PTY/session: escaped holder. |
| 8 | `claude_canary_capture::silent_agent_stops_with_the_partial_capture` | h1 | 31.79 s | sleep/timeout: 5 s `slower-start` stand-in delay + 3 s silent step bound, then a second capture run; process start: a daemon and CLI step per scenario. |
| 9 | `claude_canary_capture::a_record_before_the_theme_picker_is_not_the_login_final_record` | h1 | 21.17 s | sleep/timeout: 2 s `slow-start` + the login-screen poll steps; PTY/session: one daemon, worker and session driven by `xtask`/CLI steps. |
| 10 | `claude_canary_capture::a_startup_idle_before_the_theme_picker_is_not_a_prompt` | h1 | 21.07 s | sleep/timeout: 1 s `startup-idle` + the 3 s startup grace before `blocked` can publish; PTY/session: one capture session. |
| 11 | `program_status_session::a_blocked_records_kind_chooses_the_attention_record` | h2 | 18.93 s | PTY/session: four `fixture.start` calls in one loop; sleep/timeout: each first idle waits the 3 s startup grace. |
| 12 | `pi_program_status::a_pi_turn_armed_by_input_completes_once_through_the_records` | h3 | 17.82 s | sleep/timeout: the 8 s `NO_TURN_WAIT_MS` negative wait + the 3 s startup grace; PTY/session: one session. |
| 13 | `codex_program_status_session::codex_reports_turns_through_program_status` | h3 | 17.74 s | Same as row 12 (Codex fixture). |
| 14 | `codex_program_status_session::a_working_record_followed_by_done_in_one_chunk_satisfies_a_working_wait` | h1 | 17.35 s | Same as row 12. |
| 15 | `pi_program_status::a_pi_turn_shorter_than_one_sample_is_latched_working` | h2 | 17.25 s | Same as row 12. |
| 16 | `claude_canary_capture::login_screen_blocked_dialog_is_a_timeout` | h1 | 16.79 s | sleep/timeout: the 8 s first-screen bound is the behaviour under test; PTY/session: one captured session. |
| 17 | `health_socket::native_recovery::a_flagged_parent_still_isolates_its_child_after_session_resume` | h2 | 16.77 s | PTY/session: three sessions created, one stopped and resumed; sleep/timeout: the 3 s startup grace per created session plus attention debounce windows. |
| 18 | `claude_canary_capture::scratch_parent_at_the_socket_limit_runs_and_one_byte_more_is_refused` | h2 | 15.93 s | PTY/session: one full capture (daemon + worker + session) at the accepted limit (~11 s); process start: about 90 `xtask` spawns for the linear length sweep (~3 s, measured). |
| 19 | `ensure_runtimes::the_holder_contract_table_holds_for_claude_first_half` | h3 | 15.73 s | process start: one to three `pohunekd ensure-runtimes` runs per table cell (27 cells); I/O: package extraction per cell; the 168 MB `pohunekd` copy is only 24–30 ms (local). |
| 20 | `health_socket::claude_kept_session_with_ack_timeout_defers_the_prompt_once` | h2 | 15.34 s | sleep/timeout: 8 s grace + 2 s input-ack timeout; PTY/session: kept session. |

The 20 slowest tests hold 543.6 s, 19.7 % of the heavy test time; the 78.6 %
group share above shows the rest of the budget sits in the group tails, not in
these individual tests.

## Budget state (CI)

`python3 scripts/ci-budgets` on 2026-12-02, verbatim:

```text
ci-budgets: over budget: push build tests (nextest archive) (job wall): median 5m46s vs budget 5m13s
ci-budgets: over budget: push platform contracts (arm64) Run macOS lane tests: median 22m00s vs budget 19m58s
ci-budgets: within budget: push tests (core, fast) (job wall): median 2m50s vs budget 3m54s
ci-budgets: over budget: push tests (heavy 1/3, PTY + Hermes) Heavy tests (bounded nextest concurrency): median 5m08s vs budget 4m28s
ci-budgets: over budget: push tests (heavy 2/3, PTY + Hermes) Heavy tests (bounded nextest concurrency): median 4m40s vs budget 4m15s
ci-budgets: over budget: push tests (heavy 3/3, PTY + Hermes) Heavy tests (bounded nextest concurrency): median 5m15s vs budget 4m44s
ci-budgets: within budget: push script regressions Run script regressions: median 7m26s vs budget 7m38s
ci-budgets: within budget: pull_request (run wall) (job wall): median 15m42s vs budget 31m21s
```

So the gap the heavy parts must close today is **40 s (h1), 25 s (h2), 31 s
(h3)** of step wall. The issue's 12/22/4 s came from an earlier window; the
direction is the same but the numbers moved. The same run's step durations
(303 s / 307 s / 287 s) against the JUnit test-time sums (849.5 s / 969.3 s /
944.2 s) pack at **2.80 / 3.16 / 3.29 effective threads**, not 4, so one
step-second costs 2.8–3.3 test-seconds. Closing 25–40 s per shard therefore
needs roughly 80–130 s less test time in each shard; because the heavy list is
hash-partitioned, a global reduction lands in all three shards.

### After (CI, pull request #2671)

The base-commit run 46935227922 and the after samples hold the same partition;
the branch runs have 3783 to 3786 cases to the base run's 3775 because `main`
advanced by eight to eleven tests since the base (session, pi launch-hook and
ensure_runtimes cases, about 1.1-1.4 s, split 3/2/3). Seven after samples exist
for the branch, and they differ by more than the fixes: **no single sample is
the result**.

| Sample | Head | After test time | Step walls (budget 4m28s / 4m15s / 4m44s) |
| --- | --- | ---: | --- |
| run 47055204354 | `530ce56c1` | 2271.0 s | 4m49s / 3m54s / 4m21s |
| run 47062151484 | `6fe9a2fef` | 2370.4 s | 4m34s / 4m23s / 4m36s |
| run 47067823404 | `c49109750` | 2546.3 s | 4m44s / 4m03s / 6m04s |
| run 47107398612 | `cfb219bd7` | 2188.4 s | 4m29s / 3m59s / 4m11s |
| run 47113348930 | `a66e3e44b` | 2296.5 s | 4m06s / 3m57s / 4m51s |
| run 47118772153 | `b3a9d3012` | 2249.3 s | 4m59s / 4m25s / 4m01s |
| run 47183667267 | `fc11cbc25` | 2447.3 s | 4m42s / 3m57s / 4m28s |

Against the base run's 2787.1 s the range is **−240.8 s to −598.7 s
(−8.6 % to −21.5 %)**. Per shard the samples give heavy 1/3 31 s over to 22 s
under, heavy 2/3 21 s under to 10 s over, and heavy 3/3 43 s under to 80 s
over.

The last four samples are the shipped code; they differ only by the doc text of
the later commits and by the runner, and they move by 259 s of test time and by
53 s / 28 s / 50 s of wall anyway. Their median walls are 4m36s / 3m58s / 4m20s
against the budget 4m28s / 4m15s / 4m44s: heavy 1/3 8 s over, heavy 2/3 17 s
under and heavy 3/3 25 s under. Three of the four are over on one shard and the
fourth on two, so the shipped head is on the budget line, not clearly inside
it.

The first three samples still carried the withdrawn restart handoff (C3); the
last four do not, and their two live restarts measure 34.06 s / 34.11 s,
34.16 s / 34.18 s, 34.00 s / 34.03 s and 33.84 s / 33.85 s against the base
run's 41.79 s and 41.69 s, so removing the handoff costs about 61 s of test
time.

Among the fixed groups, the samples agree on the direction: `health_socket`
falls 702.7 → 393.0 s (47062151484) and 702.7 → 425.2 s / 432.5 s / 424.2 s /
437.7 s, `program_status_session` 228.7 → 105.1 s and 228.7 → 95.5 s / 99.3 s /
97.6 s / 106.7 s, `pi_program_status` 96.6 → 68.4 s and 96.6 → 68.7 s / 68.4 s /
67.2 s / 68.2 s, `codex_program_status_session` 55.8 → 37.2 s and 55.8 → 36.4 s
/ 37.1 s / 36.7 s / 37.2 s, `cli::all` 206.4 → 174.3 s and 206.4 → 168.7 s /
183.5 s / 189.3 s / 184.4 s; the canary group (179.4 → 188.5 s, 185.1 s,
181.9 s, 181.9 s and 185.4 s) and `ensure_runtimes` (246.2 → 272.7 s, 233.4 s,
257.6 s, 231.5 s and 298.7 s) measure the run-to-run spread.

Two consecutive base runs differ by **175 s** on heavy 1/3, so a sample cannot
attribute a shard; the spread between the after samples (358 s of total test
time) says the same. `scripts/ci-budgets` reads push runs on `main`, so the
branch cannot enter its window; only the 30-run median after the merge
decides.

## Local A/B of the candidate fixes (local, not CI)

The profiling pass applied the candidate fixes to this worktree only, measured
them, and reverted them; the shipped change is
[pull request #2671](https://github.com/zajca/pohunek/pull/2671). Each pair runs
the same test sequentially on the same host, so the delta is the worth of the
wait, not CI wall time. The restart row below is the profiling patch
(`worker_connect_deadline` 30 s→7 s); no version of it shipped, because the
release it pointed at cannot hold (C3, issue #2675).

| Test | Local baseline | Local with fix | Delta | Fix applied |
| --- | ---: | ---: | ---: | --- |
| `health_socket::claude_kept_session_restart_drops_the_deferred_prompt` | 42.54 s | 10.72 s | **−31.82 s** | detector startup grace 3 s→0, popup grace 8 s→3 s, and the profiling `worker_connect_deadline` 30 s→7 s (withdrawn, C3) |
| `program_status_session::a_blocked_records_kind_chooses_the_attention_record` | 21.32 s | 5.27 s | **−16.05 s** | detector startup grace 3 s→0 |
| `pi_program_status::a_pi_turn_armed_by_input_completes_once_through_the_records` | 18.33 s | 8.79 s | **−9.55 s** | startup grace 3 s→0 (−3 s) and `NO_TURN_WAIT_MS` 8 s→2 s (−6 s, not a valid fix, see C4) |
| `health_socket::codex_captured_login_160_holds_initial_input_under_a_stale_title` | 13.06 s | 3.60 s | **−9.46 s** | startup grace 3 s→0 and popup grace 8 s→3 s |
| `claude_canary_capture::scratch_parent_at_the_socket_limit_runs_and_one_byte_more_is_refused` | 14.40 s | 11.49 s | **−2.91 s** | linear length sweep replaced by a binary search |

The restart test's profiling delta decomposes exactly: the
`worker_connect_deadline` 30 s→7 s cut accounts for 23.0 s, the popup grace
8 s→3 s for 5 s and the startup grace for 3 s. That measurement also showed
the mechanism: the worker's `LEASE_PEER_RECHECK` never frees the lease (it
re-verifies the still-running test process), so the restart waited out the
deadline and only then passed. Shortening the deadline only hides that wait,
and a test-side release is re-acquired by a stale runtime watcher (C3), so
neither shipped; the restart tests keep the base configuration.

All five patched tests passed. `NO_TURN_WAIT_MS` 8 s→2 s is reported only to
price the wait; it must not be applied (C4).

## Slow causes and dispositions

Each cause names the tests it holds, its measured price and either the measured
fix or the recorded reason to keep it. `CI` marks the test-time price from the
JUnit artifacts; `local` marks an A/B or microbenchmark measurement.

### C1 — detector startup grace of 3 s (fix, implemented in #2671)

`DetectionConfig::default().startup_grace` is 3 s
(`crates/daemon/src/detect/machine.rs`) and holds back every first
idle/blocked publication. Every test that waits for the first classification
pays it. Measured: −16.05 s on a four-session program-status test (one grace
per session) and 3 s of the −9.46 s and −9.55 s deltas above. CI exposure:
41 program_status tests, ~38 `health_socket` tests in the 3.5–8 s band, the
21 captured Codex dialogs, the 8 kept-Claude dialog tests, and the pi/codex
turn tests — about 110 tests, so roughly **330 s of CI test time** (projected
from the measured 3 s each).

Implemented in #2671: a `test-util` override on `SessionRegistryConfig` and on
`SessionEntry`, applied to the initial detector channel and to every
`send_detector_config` reconfigure (procwatch, active-agent reports, package
pins, the default restore and reconcile), so a reconfigure also restarts the
wait at zero; production keeps 3 s. CI (base pair, sample 47062151484):
`program_status_session` 228.7 → 105.1 s, and the three nested-agent tests that
reconfigure their detector fall 4.28 → 2.27 s, 4.14 → 1.44 s and
3.75 → 1.01 s. Locally they run 1.19 s / 1.07 s / 0.71 s.

### C2 — 8 s `CODEX_POPUP_GRACE` in the captured-dialog tests (fix, implemented in #2671)

The captured-dialog matrix is 20 `codex_captured_*` tests, the popup refusal
test, and the 6 kept-Claude dialog tests — 27 tests that set
`initial_input_startup_grace: CODEX_POPUP_GRACE` = 8 s. Measured −5 s per test
(part of the −9.46 s above). The constant's own comment explains it must outlast
the 3 s startup grace plus the confirmation windows. With C1 in place in the
test (grace near zero), 3 s still leaves margin over the 700 ms debounce cap:
measured, and the test still holds the dialog for the whole grace and refuses
the create as intended. CI (base pair):
`codex_captured_login_160_holds_initial_input_under_a_stale_title`
11.77 → 3.71 s; the `health_socket` group falls 702.7 → 393.0 s together with
C1 and C3. Projected **−135 s of CI test time** (27 tests × 5 s).

### C3 — the restart pays the worker lease (withdrawn to issue #2675, keep for now)

`health_socket.rs` configures `worker_connect_deadline: 30 s` in four restart
tests. The two live-worker restarts (41.7 s and 41.8 s CI in the profiling run)
consume it end to end: dropping the first registry does not close the daemon
side of the worker control connection, a runtime watcher survives the drop, the
worker's `LEASE_PEER_RECHECK` only re-verifies the peer's pid and start
identity (the still-running test process), so the lease never expires and
discovery retries `ControllerBusy` until the deadline.

A test-side release (`SessionRegistry::release_worker_controllers`, awaiting the
worker's `ControllerReleased` acknowledgement) did not settle it: after the
released connection closes, the stale watcher reconnects through
`reconnect_worker_attempts` and re-acquires the lease. 12 of 26 local live
restarts took base plus the 10 s registry default with `reconnect connected` in
the first daemon's log exactly in those runs, CI run 47062151484 measured the
same 14.08 s for one of them, deleting the release does not fail the test, and
stopping the registry's watchers first fails both tests 10 of 10 times. A
speed-up that rests on a stale watcher is not a speed-up, so the release is
**withdrawn from pull request #2671** and filed as
[issue #2675](https://github.com/zajca/pohunek/issues/2675); the four tests keep
the base `worker_connect_deadline` and their `timing-allowed: #2406` markers.

### C4 — 8 s `NO_TURN_WAIT_MS` in the turn tests (keep, reason recorded)

The constant's doc says a turn event follows the attention debounce (5 s by
default), so the absence of a second event is only proved by a wait that
outlasts it. The measured −6 s from 8 s→2 s is therefore **not** a fix: at 2 s
the assertion "one turn, one event" would pass vacuously while a debounced
second event could still arrive. Keep 8 s; the 6 s per test (4 tests, ~24 s of
CI test time) is the price of a real negative assertion.

### C5 — the Hermes smoke self-test's 30 s log bound (fix, implemented in #2671)

`cli::all::hermes_plugin_suites::release_plugin_smoke_self_test_passes` costs
37.09 s (CI). A standalone local run takes 33.5 s, and an xtrace shows 30 s of it in
one negative case, `ignores-local-only`: the controlled daemon starts and stays
up but never writes the `--local-only` line, so the smoke polls its log for the
full `DAEMON_READY_ATTEMPTS` bound (150 × 0.2 s). With that bound at 10 polls
the whole self-test takes **5.2 s** (local, measured). Implemented as a separate
`--daemon-log-attempts` bound, so only the log wait is shortened and the
accept-connections loop keeps the production 150 polls; the production log
bound also stays 30 s. CI (base pair):
`release_plugin_smoke_self_test_passes` 35.42 → 7.31 s; the profiling run
measured 37.09 s.

### C6 — the socket-limit sweep spawns one `xtask` per length (fix, implemented in #2671)

`scratch_parent_at_the_socket_limit_runs_and_one_byte_more_is_refused` walks
every parent length from `shortest` to `longest`, spawning a full `xtask` per
length (about 90 spawns) to find one monotone boundary. A binary search
(2 + ⌈log₂ 255⌉ ≈ 10 spawns) measured **14.40 s → 11.49 s (−2.91 s) locally**.
CI: three runs without the change measured 15.93 s, 16.79 s and 15.55 s, and
the runs with it 14.93 s and 15.56 s (16.79 → 15.56 s on the base pair), so
the gain sits inside the run-to-run noise of that test (the canary group moved
+19.0 s on the base pair, which is runner spread, not this
fix).

### C7 — forced-close scenarios (keep, reason recorded)

`a_late_exit_after_the_stop_gave_up_honours_the_stop_intent` (72.32 s CI) and
`an_exited_worker_still_answering_after_a_restart_honours_the_stop_intent`
(31.80 s CI) are bounded by the worker's compiled 10 s terminal-commit wait and
30 s post-exit drain. The first test's doc comment records that its grace must
outlast both 10 s commit waits, and that `pohunek-sessiond` reads no
configuration that can shorten them; the second records the same for the 30 s
drain. Shortening the test side alone would change what the test proves (the
late commit would no longer land after the stop gave up) and would make the
scenario racy on a loaded host. A real fix is a worker-config deadline for
`terminal_commit_wait_timeout` and `post_exit_drain_timeout`, which is product
work outside this profiling pass; it would be worth about 90 s of CI test time.

### C8 — canary scenario waits (keep, reason recorded)

The canary capture cases assert the bounds themselves: the 8 s first-screen
timeout (`login_screen_blocked_dialog_is_a_timeout`), the 3 s step bound with a
5 s `slower-start` (`silent_agent_stops_with_the_partial_capture`), and the
scripted 1–2 s stand-in delays that put a record before or after the theme
picker. These durations are the observed behaviour, not harness overhead. The
remaining canary cost is the per-test `xtask release test-runtime` run (77 ms
measured) and the 302 MB copy of `pohunek`/`pohunekd`/`pohunek-sessiond` (34 ms
measured on this btrfs worktree, 321 ms with `--reflink=never`); both are small
compared with the scenario waits and are kept.

### C9 — Tailscale overlay retry and reconcile (keep, reason recorded)

`overlay_tailscale_daemon::a_listed_overlay_retries_for_its_cli_and_follows_an_address_change`
(35.94 s CI) waits the production 5 s `REMOTE_BIND_INITIAL_RETRY_INTERVAL` and
then the 30 s `REMOTE_LISTENER_RECONCILE_INTERVAL`. The 30 s reconcile is the
behaviour under test — it bounds stale listener exposure — and the test runs
the real daemon binary, so a seam would have to be a product environment read.
Keep; the test is the evidence that the real interval works.

### C10 — ensure_runtimes table cells (keep, reason recorded)

`the_holder_contract_table_holds_for_*` runs about 27 cells per half for the
reserved runtimes (measured 15.73 s / 15.22 s CI for the Claude halves). Each
cell is one `Host::new` plus one to three real `pohunekd ensure-runtimes`
processes and package installs; a 168 MB `pohunekd` copy measured 24–30 ms, so
the copy is not the cost — the `pohunekd` steps are, and they are the behaviour
under test. The table is already split into halves and the disabled-selection
matrix into three parts. Keep; no measured fix that does not remove coverage.

### C11 — the daemon lib long tail (keep, reason recorded)

`pohunek-daemon` is 1609 in-process tests, median 0.13 s, p90 0.67 s; the 20
slowest hold 97.2 s of 474.9 s. There is no fixed wait to remove: the group is
in-process registries, stores and detectors with a few real-CPU cases
(`managed_search_bounds_fifty_full_rings_under_a_short_deadline` 9.54 s is the
acceptance row for bounded search CPU). Keep; shrinking it means fewer
scenarios or cheaper fixtures, not a measured wait fix.

### C12 — health_socket's git/session base (keep, reason recorded)

The 0.4–0.5 s median band is real git repositories (several `git` subprocesses)
plus a session create; process starts are not the cost (a warm binary start
measured 1–3 ms with `--version` on this host). Keep.

### C13 — the program-status four-kind loop (keep after C1, optional split)

`a_blocked_records_kind_chooses_the_attention_record` loops four permission
kinds over one fixture. After C1 it measures 5.27 s instead of 21.32 s, so the
loop is no longer a budget item. Splitting it into four tests would parallelise
another ~4 s of shard wall but changes the test identity; not needed.

## Outcome (CI, pull request #2671)

The seven after samples in "Budget state" are the measured outcome: against
base-commit run 46935227922 they range from 2787.1 → 2546.3 s to
2787.1 → 2188.4 s (**−240.8 s to −598.7 s, −8.6 % to −21.5 %**), with step
walls from 4m06s to 4m59s on heavy 1/3, 3m54s to 4m25s on 2/3 and 4m01s to
6m04s on 3/3. The four samples of the shipped code (runs 47107398612,
47113348930, 47118772153 and 47183667267) have walls 4m29s / 3m59s / 4m11s,
4m06s / 3m57s / 4m51s, 4m59s / 4m25s / 4m01s and 4m42s / 3m57s / 4m28s; their
median is 4m36s / 3m58s / 4m20s, so heavy 1/3 is 8 s over, 2/3 17 s under and
3/3 25 s under. Because two consecutive base
runs differ by 175 s on heavy 1/3 and the after samples differ by 358 s of
test time, one sample cannot attribute a shard; the group deltas are the
measurable part, and on the shipped head the fixed groups lose 277.5 s /
270.2 s / 278.5 s / 265.0 s
(`health_socket`), 133.2 s / 129.3 s / 131.1 s / 122.0 s
(`program_status_session`), 19.5 s / 18.7 s / 19.1 s / 18.6 s
(`codex_program_status_session`), 27.9 s / 28.2 s / 29.5 s / 28.4 s
(`pi_program_status`) and 37.7 s / 22.9 s / 17.1 s / 22.0 s
(`cli::all`) — without the withdrawn restart handoff, which those samples do
not contain. The budget verdict belongs to the 30-run
`scripts/ci-budgets` median after the merge.

If more margin is needed later, the next measured candidates are splitting the
program-status four-kind loop into four tests (~4 s of shard wall) and the
worker-config deadline seam of C7 (~90 s of test time, but product work).

## Red on the old code

The Pi reload case is the only change here with a failing test on the old code.
C1 is listed for its reproduced measurement and is marked not red; the two live
restart tests are not listed as a red row, because their assertion is identical
on both sides. C2, C5 and C6 change a wait and no assertion, and the docs commit
is documentation, so a row for them would be invented; there is none.

| row | scenario | old code | new code |
| --- | --- | --- | --- |
| Pi reload (red) | `pohunek-cli::all pi_package::a_real_pi_loads_the_user_extension_beside_the_injected_one` | it waited for the injected extension's second accepted identity report and then read the user extension's marker once; Pi writes `session_start reload` from a different extension after that report, so the single read wins only by luck. It failed in pull-request run 47059551141 at head `2107dd101`, job 144092051718: `the user extension saw the reload startup: session_start startup / input interactive` at `crates/cli/tests/pi_package.rs:2264`. An earlier draft of this section cited run 47040842464 on `main`; that run's Pi job passed (its failures were heavy 3/3 and the selection audit), so the citation was wrong | it waits for the asserted `session_start reload` line: green locally against pinned Pi 1.4.0 in 7.7 s and green in every run of the branch since |
| C1 (not red) | a registered session whose detector config is re-sent after the `test-util` grace is set: procwatch report, active-agent report, package pin, default restore, reconcile | the override lives on `SessionRegistryConfig` only, so `send_detector_config` writes the production 3 s grace and every reconfigure undoes the seam. The old code passes the three tests that reconfigure their detector; the wait is the only observable: 4.28 / 4.14 / 3.75 s on base run 46935227922 (`codex_program_status_session::a_held_working_record_ends_with_the_nested_codex`, `program_status_session::a_claude_started_below_a_shell_is_answered_and_its_records_drive_the_activity`, `pi_program_status::a_nested_pis_held_record_does_not_outlive_the_pi`), and 3.70-4.74 s locally | the override travels on `SessionEntry` and is applied at the top of `send_detector_config`, so the grace restarts at zero on every reconfigure: 2.27 / 1.44 / 1.01 s for the same three tests on run 47062151484, and 1.19 / 1.07 / 0.71 s locally |

The two live restart tests are absent from the table on purpose: their
assertion does not change and they still pass on the old code. Their wait is
41.79 s and 41.69 s on base run 46935227922 and 33.84 s and 33.85 s on run
47183667267 at head `fc11cbc25` (the later heads change documentation only).
The release that would shorten them is deferred to
[#2675](https://github.com/zajca/pohunek/issues/2675) because a stale runtime
watcher re-acquires the lease, so any speed-up there would rest on a flake.

Both rows can be re-run: C1 with the three tests named above and the selection
`-p pohunek-daemon -E 'test(=a_held_working_record_ends_with_the_nested_codex) or test(=a_claude_started_below_a_shell_is_answered_and_its_records_drive_the_activity) or test(=a_nested_pis_held_record_does_not_outlive_the_pi)'`,
and the Pi row with `POHUNEK_PI_E2E=1 cargo nextest run --profile package
--run-ignored all --test-threads 1 -p pohunek-cli
-E 'test(=a_real_pi_loads_the_user_extension_beside_the_injected_one)'`.

Not tried: a failing assertion for C1, because none exists - the override is a
`test-util` timing seam and the tests that use it assert behaviour, not the
wait; the reproducible evidence is the measured penalty above. Not tried: a red
row for the restart tests, because their assertion is identical on both sides.
Not tried: a red row for C2, C5, C6 or the docs commit, for the same reason.

## Reproduction

CI per-test data, the base-commit pair (the base run 46935227922 has 3775
cases and the branch runs 3783, because `main` advanced by eight tests):

```bash
gh run download 46935227922 -R zajca/pohunek -n nextest-junit-heavy-1 -D junit/base-1
gh run download 47107398612 -R zajca/pohunek -n nextest-junit-heavy-1 -D junit/after-4
# 47055204354, 47062151484, 47067823404, 47113348930 and 47118772153 likewise;
# sum the <testcase time> attributes per <testsuite name>
python3 scripts/ci-budgets   # live window of the newest 30 green push runs on main
```

The local A/B used this selection, one test at a time
(`POHUNEK_WORKER_BIN`/`POHUNEK_REAPER_BIN` named because this worktree's test
binaries land outside `target/debug/deps`; `TMPDIR` short enough for the worker
sockets):

```bash
cargo nextest run --profile ci --test-threads 1 --all-features -p pohunek-daemon -p xtask -E '
  (package(=pohunek-daemon) and binary(=program_status_session) and test(=a_blocked_records_kind_chooses_the_attention_record))
  or (package(=pohunek-daemon) and binary(=health_socket) and test(/codex_captured_login_160_holds_initial_input_under_a_stale_title|claude_kept_session_restart_drops_the_deferred_prompt/))
  or (package(=pohunek-daemon) and binary(=pi_program_status) and test(=a_pi_turn_armed_by_input_completes_once_through_the_records))
  or (package(=xtask) and binary(=claude_canary_capture) and test(=scratch_parent_at_the_socket_limit_runs_and_one_byte_more_is_refused))'
```

The measurement patches used during profiling were reverted; the shipped fixes
are the four commits of pull request #2671 (one per cause) and the restart
handoff is withdrawn to issue #2675. `scripts/ci-budgets`
reads push runs on `main`, so the branch is measured through the pull-request
samples above until the merge.
