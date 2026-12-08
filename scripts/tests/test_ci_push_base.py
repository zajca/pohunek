"""Scenarios for the push diff base of the paths filter (`scripts/ci-push-base`, #2755).

A push run's own diff is `github.event.before..after`, and a newer push to
`main` replaces a still-pending older run (#1209). These scenarios cover the
base the script returns for a replaced push, an ordinary push, a run that
never completed, and a payload it cannot read; the last one must widen the
filter (`ALL`), never narrow it.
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


def run(before, head):
    return {
        "head_sha": head,
        "conclusion": "success",
        "created_at": "2026-12-07T10:00:00Z",
    }


def payload(*runs):
    return json.dumps({"total_count": len(runs), "workflow_runs": list(runs)})


class PushBaseTests(unittest.TestCase):
    def choose(self, text, before=BEFORE, head=HEAD):
        result = subprocess.run(
            [str(SCRIPT), "--before", before, "--head", head],
            input=text, capture_output=True, text=True, check=True)
        return result.stdout.strip(), result.stderr

    def test_an_ordinary_push_keeps_the_event_diff(self):
        # The newest completed run is exactly this push's parent.
        base, stderr = self.choose(payload(
            {"head_sha": HEAD, "conclusion": None, "created_at": "2026-12-07T11:00:00Z"},
            run(BEFORE, BEFORE),
        ))
        self.assertEqual(base, "")
        self.assertEqual(stderr, "")

    def test_a_replaced_pending_run_widens_the_diff_to_the_last_completed_run(self):
        # Merge A (feature/crate files) was still pending when merge B (docs
        # only) replaced it: B's event diff never mentions A, so the base has
        # to be A's parent, not B's parent.
        base, stderr = self.choose(payload(
            {"head_sha": HEAD, "conclusion": None, "created_at": "2026-12-07T11:00:00Z"},
            run(BEFORE, BEFORE),
        ), before=OLDER)
        self.assertEqual(base, str(BEFORE))
        self.assertIn("a pending run was replaced", stderr)

    def test_a_cancelled_run_is_not_a_base(self):
        # The replaced run shows up as cancelled; the base is the newest run
        # that actually completed, so nothing merged in between is lost.
        base, _ = self.choose(payload(
            {"head_sha": HEAD, "conclusion": "cancelled", "created_at": "2026-12-07T11:00:00Z"},
            run(OLDER, OLDER),
        ), before=OLDER_STILL)
        self.assertEqual(base, OLDER)

    def test_the_newest_completed_run_wins_regardless_of_the_payload_order(self):
        base, _ = self.choose(payload(
            dict(run(OLDER_STILL, OLDER_STILL), created_at="2026-12-07T08:00:00Z"),
            dict(run(OLDER, OLDER), created_at="2026-12-07T09:00:00Z"),
        ), before=BEFORE)
        self.assertEqual(base, OLDER)

    def test_this_runs_own_in_progress_entry_is_ignored(self):
        base, _ = self.choose(payload(
            {"head_sha": HEAD, "conclusion": None, "created_at": "2026-12-07T11:00:00Z"},
        ))
        self.assertEqual(base, "")

    def test_no_completed_run_falls_back_to_the_event_diff(self):
        base, stderr = self.choose(payload())
        self.assertEqual(base, "")
        self.assertIn("no completed main push run", stderr)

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


if __name__ == "__main__":
    unittest.main()
