# Triage of LOW and flaky findings

LOW review findings and flaky-test notes are the bulk of the issue backlog and
almost none of them is ever worked one by one. This process stops filing them,
collapses the ones already filed, and keeps one path open for a finding that
matters. An agent applies every rule below without asking. It covers
`zajca/pohunek` and `zajca/model-rotator`; the issue rules of the
[github-workflow skill](../.agents/skills/github-workflow/SKILL.md) still apply
where this file says nothing.

## What counts

- **LOW finding:** a finding a review marker counts under `low=`, or an audit,
  round, or self-review note that fails every rung of the ladder below:
  wording, naming, a missing extra assertion, test hygiene, a hardening with
  no reachable attacker path, a "consider".
- **Flaky finding:** a test that failed and passed on the same revision: a
  `FLKY-FL` line, a FLAKY result from `scripts/stress-run` or
  `scripts/stress-changed-tests`, a heavy-run failure that the rerun did not
  reproduce, or a CI job that went green on a rerun of unchanged code. A test
  that fails on every run is a bug, not a flake.

## Severity ladder: how a finding escapes

Test each rung against the evidence in hand; "plausible" answers no. The first
yes makes it a normal issue, labelled and filed per `github-workflow`, with
the rung named in its body. All noes make it LOW or flaky.

| Rung | Test (yes escapes) |
| --- | --- |
| 1 Security | A reachable path discloses a secret, bypasses an authorization or ownership check, or lets hostile input reach a process, path, or terminal (the security model in [architecture](architecture.md#security-model)). |
| 2 Durability | A named sequence loses, corrupts, or orphans persisted state, a live session, a worker, or a worktree, or recovery leaves it unrecoverable. |
| 3 Contract | Observable behavior differs from [public API](public-api.md), [CLI](cli.md), or the protocol window in [architecture](architecture.md#protocol-window-and-edge-adapters). |
| 4 Reproduced failure | Exact steps make an operator-visible command fail, hang, or report a wrong result, outside a test fixture. |
| 5 Gate blocker | It keeps `main` red or fails every pull request (a deterministic failure, an advisory `cargo-audit` reports). |

A flaky test escapes too when its failure shows a product race that passes a
rung (a hang in production code, a lost write), not only a fixture timing
problem.

## What happens to a LOW

- **L1 Fix it in the change.** A LOW inside the diff under review is fixed or
  rebutted in that pull request, like a MEDIUM, before merge.
- **L2 Record it, do not file it.** A LOW outside the diff, or one the author
  declines, goes in the pull request body under `Deferred LOW findings`: one
  line with the finding, `path:line`, and the reason. That line is the whole
  record; the finding is closed as not worth a work item.
- **L3 Repeat offender.** When a sweep finds the same LOW shape (same file
  and same rule) recorded in three merged pull requests, it becomes one item:
  a checklist comment on the epic that owns the area, or one new issue when
  no epic does, with the three pull request links.

## What happens to a flaky test

- **F1 Record the occurrence.** Add one comment to the flaky ledger, the
  test-stability epic [#359](https://github.com/zajca/pohunek/issues/359), which
  serves both repositories: the repository, `binary_id test_name` (the test
  file and name for a Bun test), lane or host, run URL or exact local command,
  revision, and at most 20 lines of failure output. The
  run stays red under the flaky-test policy in
  [verification](../.agents/instructions/verification.md); the ledger changes
  only what is filed.
- **F2 Third occurrence escalates.** Before recording, count the test's
  earlier ledger comments (`gh issue view 359 --comments | grep -c
  '<test_name>'`). The third occurrence opens one issue for that test, or
  reuses the open one, carrying the three failure excerpts and their run
  links; its fix needs the root cause and the `scripts/stress-run` evidence
  the verification guide asks for. The count restarts after that issue closes.
- **F3 A test in the diff is fixed in the diff.** A flaky result from
  `scripts/stress-changed-tests` on a test the change adds or edits is fixed
  in that change, never recorded and merged.

## Sweeping the backlog

A sweep applies these rules in order, closes with one comment carrying the
evidence, and opens no issue (L3 and F2 may reuse an existing one).

- **S1 Landed.** Close an issue whose work is on `main`, naming the merged
  pull request or commit and the file that shows the guarantee holds. A
  pull request that mentions the issue is evidence only after its body is read
  and it does not say the issue stays open.
- **S2 LOW.** Close an issue whose content is LOW on the ladder, citing L2 and
  the source review; its text stays as the record.
- **S3 Flaky below three.** Close a flaky issue with fewer than three recorded
  occurrences after copying its evidence to the ledger as F1 comments.
- **S4 Same theme.** Fold several open issues on one subject into the oldest
  one or the owning epic: one checklist comment there links each folded issue,
  then the others close as duplicates.

Never closed by a sweep, and listed in its report with a one-line reason: an
issue labelled `needs-decision`, one an open pull request references, one
whose body names a decision that has not been recorded, and an epic with
open sub-issues. A closed issue that sat in an open milestone is named in the
report, so the milestone's change of scope is visible. `needs-decision`
carries the question in a comment and is never applied in bulk.

## Where the record lives

- A LOW: the pull request body (`Deferred LOW findings`) and the review marker
  comment. Find earlier ones with `gh search prs --repo zajca/pohunek
  "Deferred LOW findings" <path>`.
- A flaky occurrence: the ledger comment on #359.
- A sweep: the closing comment on each issue and the sweep report on the
  issue or pull request that ran it.

## Never file

A worker never files a new issue for a LOW finding or a single flaky
occurrence: it fixes it, records it in the pull request, or comments on the
ledger.

Enforcement today is by convention; a check in `scripts/junit-flaky-summary`
that prints the ledger count per flaky test, and a guard in the review-filing
step that refuses an issue citing only a `low=` finding, would make it
mechanical.
