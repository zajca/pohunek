"""Scenarios for the push diff base of the paths filter (`scripts/ci-push-base`, #2755).

A push run's own diff is `github.event.before..after`, and a newer push to
`main` replaces a still-pending older run (#1209). These scenarios cover the
base the script returns for a replaced push, an ordinary push, a run that
failed (its `changes` job never evaluated the job), a cancelled or in-flight
run, a re-run that must not diff backwards, and a payload it cannot read: the
last three must widen the filter (`ALL`), never narrow it.
"""

import json
import subprocess
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "ci-push-base"

BEFORE = "1" * 40
HEAD = "2" * 40
OLDER = "3" * 40
OLDER_STILL = "4" * 40
# A later push: its own commit, green, newer and created later than this run.
NEWER = "5" * 40
# This run's number; every base must be lower.
RUN_NUMBER = 1000


def run(head, number, conclusion="success", created="2026-12-07T10:00:00Z"):
    return {
        "head_sha": head,
        "run_number": number,
        "conclusion": conclusion,
        "created_at": created,
    }


def payload(*runs):
    return json.dumps({"total_count": len(runs), "workflow_runs": list(runs)})


class PushBaseTests(unittest.TestCase):
    def choose(self, text, before=BEFORE, head=HEAD, run_number=RUN_NUMBER):
        result = subprocess.run(
            [str(SCRIPT), "--before", before, "--head", head,
             "--run-number", str(run_number)],
            input=text, capture_output=True, text=True, check=True)
        return result.stdout.strip(), result.stderr

    def test_an_ordinary_push_keeps_the_event_diff(self):
        # The newest usable run is exactly this push's parent.
        base, stderr = self.choose(payload(
            run(HEAD, RUN_NUMBER, conclusion=None),
            run(BEFORE, RUN_NUMBER - 1),
        ))
        self.assertEqual(base, "")
        self.assertEqual(stderr, "")

    def test_a_replaced_pending_run_widens_the_diff_to_the_last_completed_run(self):
        # Merge A (feature/crate files) was still pending when merge B (docs
        # only) replaced it: B's event diff never mentions A, so the base has
        # to be A's parent, not B's parent.
        base, stderr = self.choose(payload(
            run(HEAD, RUN_NUMBER, conclusion=None),
            run(BEFORE, RUN_NUMBER - 1),
        ), before=OLDER)
        self.assertEqual(base, str(BEFORE))
        self.assertIn("a pending run was replaced", stderr)

    def test_a_cancelled_run_is_not_a_base(self):
        # The replaced run shows up as cancelled; the base is the newest run
        # that actually evaluated the job, so nothing merged in between is lost.
        base, _ = self.choose(payload(
            run(HEAD, RUN_NUMBER, conclusion="cancelled"),
            run(OLDER, RUN_NUMBER - 1),
        ), before=OLDER_STILL)
        self.assertEqual(base, OLDER)

    def test_a_failed_run_is_not_a_base(self):
        # feature-matrix needs `needs.changes.result == 'success'`, and a run
        # whose `changes` job failed never evaluated it: diffing from that head
        # would skip the very job the failed merge needed.
        base, _ = self.choose(payload(
            run(BEFORE, RUN_NUMBER - 1, conclusion="failure"),
            run(OLDER, RUN_NUMBER - 2, created="2026-12-07T09:00:00Z"),
        ), before=BEFORE)
        self.assertEqual(base, OLDER)

    def test_a_re_run_never_bases_on_a_newer_run(self):
        # A re-run keeps its `run_number`, so the runs newer than it are later
        # pushes with their own commits; diffing from one of them would compare
        # two-dot backwards. The newer run must carry its own head, otherwise
        # the `head_sha == head` skip hides the `run_number` rule under test.
        base, _ = self.choose(payload(
            run(NEWER, RUN_NUMBER + 5, created="2026-12-07T12:00:00Z"),
            run(OLDER, RUN_NUMBER - 1, created="2026-12-07T09:00:00Z"),
        ), before=BEFORE)
        self.assertEqual(base, OLDER)

    def test_a_re_run_with_only_newer_runs_widens_the_filter(self):
        base, stderr = self.choose(payload(
            run(NEWER, RUN_NUMBER + 5, created="2026-12-07T12:00:00Z"),
        ))
        self.assertEqual(base, "ALL")
        self.assertIn("no older green main push run", stderr)

    def test_the_newest_usable_run_wins_regardless_of_the_payload_order(self):
        base, _ = self.choose(payload(
            run(OLDER_STILL, RUN_NUMBER - 2, created="2026-12-07T08:00:00Z"),
            run(OLDER, RUN_NUMBER - 1, created="2026-12-07T09:00:00Z"),
        ), before=BEFORE)
        self.assertEqual(base, OLDER)

    def test_this_runs_own_entry_is_ignored(self):
        base, _ = self.choose(payload(run(HEAD, RUN_NUMBER, conclusion=None)))
        self.assertEqual(base, "ALL")

    def test_no_usable_run_widens_the_filter(self):
        # A readable payload with nothing usable must not fall back to the
        # event diff: that is exactly the replaced-push skip (#2755).
        for name, text in (
            ("empty", payload()),
            ("all pending", payload(run(HEAD, RUN_NUMBER, conclusion=None))),
            ("all cancelled", payload(run(BEFORE, RUN_NUMBER - 1, conclusion="cancelled"))),
            ("all failed", payload(run(BEFORE, RUN_NUMBER - 1, conclusion="failure"))),
        ):
            with self.subTest(name=name):
                base, stderr = self.choose(text)
                self.assertEqual(base, "ALL")
                self.assertIn("no older green main push run", stderr)

    def test_an_unreadable_payload_widens_the_filter(self):
        # Running a job that was not required is safe; skipping one that was
        # required is not, so a broken payload must not narrow the filter.
        for text in ("", "not json", '{"workflow_runs": "nope"}'):
            with self.subTest(text=text):
                base, stderr = self.choose(text)
                self.assertEqual(base, "ALL")
                self.assertIn("cannot read the run payload", stderr)

    def test_the_script_is_executable_and_documented(self):
        self.assertTrue(SCRIPT.is_file())
        self.assertTrue(SCRIPT.stat().st_mode & 0o111, "scripts/ci-push-base must be executable")
        result = subprocess.run([str(SCRIPT), "--help"], capture_output=True, text=True, check=True)
        self.assertIn("--before", result.stdout)
        self.assertIn("--head", result.stdout)
        self.assertIn("--run-number", result.stdout)

    def test_the_run_number_is_required(self):
        result = subprocess.run(
            [str(SCRIPT), "--before", BEFORE, "--head", HEAD],
            input=payload(run(BEFORE, RUN_NUMBER - 1)),
            capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--run-number", result.stderr)


if __name__ == "__main__":
    unittest.main()
