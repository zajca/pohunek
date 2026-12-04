# Triage of LOW and flaky findings

LOW review findings and flaky-test notes are the bulk of the issue backlog.
This process groups them by theme, collapses the ones already filed, and keeps
one path open for a finding that matters. It covers `zajca/pohunek` only.

Where the standing rules are stricter, they win and this file follows them:
the [github-workflow skill](../.agents/skills/github-workflow/SKILL.md)
(standing authorization, dedup, the no-trivial-issues rule, the Done bar),
[workflow](../.agents/instructions/workflow.md),
[verification](../.agents/instructions/verification.md),
`authorization` in `.github/agent-workflow.json`, and `milestone-review`.

## What counts

- **LOW finding:** a finding a review marker counts under `low=`, or an audit,
  round, or self-review note. The reviewer's label is only an input: every
  finding is tested against the ladder below.
- **Flaky finding:** a test that failed and passed on the same revision: a
  `FLKY-FL` line, a FLAKY result from `scripts/stress-run` or
  `scripts/stress-changed-tests`, a heavy-run failure that the rerun did not
  reproduce, or a CI job that went green on a rerun of unchanged code. A test
  that fails on every run is a bug, not a flake.

## Severity ladder

Test each rung against the evidence in hand; "plausible" answers no. The first
yes makes the finding a normal issue with the rung named in its body.

| Rung | Test (yes escapes) |
| --- | --- |
| 1 Security | A reachable path discloses a secret, bypasses an authorization or ownership check, or lets hostile input reach a process, path, or terminal (the security model in [architecture](architecture.md#security-model)). |
| 2 Durability | A named sequence loses, corrupts, or orphans persisted state, a live session, a worker, or a worktree, or recovery leaves it unrecoverable. |
| 3 Contract | Observable behavior differs from [public API](public-api.md), [CLI](cli.md), or the protocol window in [architecture](architecture.md#protocol-window-and-edge-adapters). |
| 4 Reproduced failure | Exact steps make an operator-visible command fail, hang, or report a wrong result, outside a test fixture. |
| 5 Gate blocker | It keeps `main` red or fails every pull request (a deterministic failure, an advisory `cargo-audit` reports). |

A flaky test escapes too when its failure shows a product race that passes a
rung (a hang in production code, a lost write), not only fixture timing.

## What happens to a LOW

- **L1 Fix it in the change.** A LOW inside the diff under review is fixed or
  rebutted in that pull request before merge.
- **L2 File it once, by theme.** A LOW outside the diff that is a verified
  defect or gap, and every LOW of a review marker, is filed as the standing
  rules require, after dedup: when an open issue covers the same file or
  theme, the finding is a checklist comment on that issue instead of a new
  one.
- **L3 Trivial notes are not issues.** Wording, naming, style, or a
  "consider" is not a defect or gap; under the no-trivial-issues rule it goes
  in the pull request body under `Deferred LOW findings` (one line: finding,
  `path:line`, reason) and nowhere else.

## What happens to a flaky test

- **F1 One issue per test.** The flaky-test policy in verification opens or
  reuses an issue for the test. Search first; a later occurrence of the same
  test is a comment on that issue, never a second issue.
- **F2 Fixed record per occurrence.** Each occurrence comment starts with the
  line ``Flaky: `<binary_id> <test_name>` `` and carries the lane or host, the
  run URL or exact local command, the revision, and at most 20 lines of
  failure output. Count occurrences with
  `gh issue view <N> --json comments --jq '.comments[].body' | grep -cxF 'Flaky: `<binary_id> <test_name>`'`.
- **F3 Third occurrence.** On the third counted occurrence the issue body gets
  the three excerpts and run links and the test is fixed at its root cause
  with `scripts/stress-run` evidence before any other `flaky-result` override.
- **F4 A test in the diff is fixed in the diff.** A flaky result from
  `scripts/stress-changed-tests` on a test the change adds or edits is fixed
  in that change, never recorded and merged.

The run stays red under the flaky-test policy; this file changes only what is
filed. A private repository keeps its flaky and sweep records inside itself;
they never go to a public issue.

## Sweeping the backlog

Closing an issue outside the Done bar is not covered by the standing
authorization (`notCovered`), so a sweep runs only on an explicit owner
instruction, and the sweep report names that instruction. Each closure carries
one comment naming the rule and its evidence; a sweep opens no issue.

- **S1 Completed** (reason `completed`). A merged pull request or commit
  delivered the work and the Done bar holds, or a later design or code that
  now behaves differently superseded it. The comment names the pull request or
  commit; a pull request that says the issue stays open is not evidence.
- **S2 Stale LOW or flaky** (reason `not planned`). A LOW or flaky issue with
  no reproducible CI failure and no activity since the cutoff the owner sets.
- **S3 Unreferenced** (reason `not planned`). An issue older than the owner's
  cutoff that no milestone, open pull request, or open task references.
- **S4 Same theme** (reason `duplicate`). The newer issue's checklist rows are
  copied as a comment to the older one, then the newer one closes as its
  duplicate.

Never closed by a sweep, and listed in its report with a one-line reason:

- a bug or security issue (by label or by content passing rung 1-4);
- an issue labelled `needs-decision` whose body names the decision;
- an issue an open pull request or an open milestone references;
- an issue whose number the tree cites as the tracker of a pending obligation,
  a known gap, or an allowance (`git grep -nE '#<N>\b'` in `docs/`,
  `.agents/`, code, and markers such as `timing-allowed: #<N>`);
- an epic with a sub-issue that stays open.

## Where the record lives

- A LOW: the issue it was deduplicated into, or the pull request body
  (`Deferred LOW findings`), and the review marker comment.
- A flaky occurrence: the comment on the test's issue.
- A sweep: the closing comment on each issue and the sweep report on the
  issue or pull request that ran it. Issue numbers in the report are written
  in code spans so the report creates no cross-references.

## Never file

A worker never files a second issue for a theme or test that has one, nor any trivial note.

Enforcement today is by convention; `scripts/junit-flaky-summary` printing
the `Flaky:` header line per flaky test would make F2 mechanical.
