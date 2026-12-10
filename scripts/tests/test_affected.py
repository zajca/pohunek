"""The change-to-selection flow of `scripts/affected` (`cargo ta`), stdlib only.

The script is loaded by path, so these tests run without installing anything. The
repository-level assertion that the script's selection is a superset of
`cargo xtask affected`'s lives in `crates/xtask/src/affected/mod.rs`
(`the_script_selects_a_superset_of_the_reviewed_rules`), because the reviewed
rules it compares against are Rust.
"""

import contextlib
import importlib.machinery
import importlib.util
import io
import pathlib
import unittest
import unittest.mock

SCRIPT = pathlib.Path(__file__).resolve().parents[1] / "affected"

LOADER = importlib.machinery.SourceFileLoader("affected", str(SCRIPT))
SPEC = importlib.util.spec_from_loader(LOADER.name, LOADER)
affected = importlib.util.module_from_spec(SPEC)
LOADER.exec_module(affected)


def members(*entries):
    """Workspace members from `(name, dir, deps)` tuples."""
    return [
        {"name": name, "dir": directory, "deps": list(deps)}
        for name, directory, deps in entries
    ]


FIXTURE = members(
    ("pohunek-paths", "crates/paths", []),
    ("pohunek-protocol", "crates/protocol", [("pohunek-test-support", "dev")]),
    ("pohunek-client", "crates/client", [("pohunek-paths", None)]),
    ("pohunek-cli", "crates/cli", [("pohunek-client", None), ("pohunek-paths", None)]),
    ("pohunek-daemon", "crates/daemon", [("pohunek-client", None), ("pohunek-paths", None)]),
    ("pohunek-session-worker", "crates/session-worker", [("pohunek-client", None)]),
    ("xtask", "crates/xtask", [("pohunek-cli", None)]),
    ("pohunek-test-support", "crates/test-support", []),
)


class MainTest(unittest.TestCase):
    """`main` end to end: the paths a change takes, without building anything.

    The every-test path once read `selected` before it was assigned and died
    with `UnboundLocalError` having run nothing, which no unit test saw because
    nothing called `main`. These drive both branches of the report and the run.
    """

    def run_main(self, changed, status=0):
        calls = []

        class Completed:
            def __init__(self, returncode):
                self.returncode = returncode

        def fake_run(command, cwd, **_kwargs):
            calls.append(list(command))
            return Completed(status)

        with unittest.mock.patch.object(
            affected, "workspace", return_value=(pathlib.Path("."), FIXTURE)
        ), unittest.mock.patch.object(
            affected, "resolve_base", return_value="reviewed-base"
        ), unittest.mock.patch.object(
            affected, "changed_files", return_value=list(changed)
        ), unittest.mock.patch.object(
            affected.subprocess, "run", side_effect=fake_run
        ), contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(
            io.StringIO()
        ) as errors:
            code = affected.main([])
        return code, calls, errors.getvalue()

    def test_the_every_test_path_runs_the_workspace_and_places_nothing(self):
        code, calls, report = self.run_main([".cargo/config.toml"], status=7)
        self.assertEqual(code, 7)
        self.assertIn("selection: every test", report)
        self.assertEqual(len(calls), 1, calls)
        self.assertEqual(
            calls[0], ["cargo", "nextest", "run", "--profile", "fast"]
        )

    def test_the_every_test_path_a_manifest_selects_places_nothing(self):
        _, calls, report = self.run_main(["Cargo.lock"])
        self.assertIn("selection: every test", report)
        self.assertEqual(
            [command for command in calls if command[:2] == ["cargo", "build"]],
            [],
        )

    def test_a_narrowed_run_places_the_binaries_it_does_not_build(self):
        code, calls, report = self.run_main(["crates/cli/src/lib.rs"])
        self.assertEqual(code, 0)
        self.assertIn("selection: pohunek-cli", report)
        placed = [command for command in calls if command[:2] == ["cargo", "build"]]
        self.assertTrue(placed, calls)
        self.assertEqual(
            placed[0][:5], ["cargo", "build", "-p", "pohunek-daemon", "--bin"]
        )
        self.assertEqual(
            calls[-1][:6], ["cargo", "nextest", "run", "--profile", "fast", "-p"]
        )

    def test_a_change_no_rust_test_covers_runs_nothing(self):
        code, calls, report = self.run_main(["docs/ROADMAP.md"])
        self.assertEqual(code, 0)
        self.assertIn("selection: no Rust test is affected", report)
        self.assertEqual(calls, [])


if __name__ == "__main__":
    unittest.main()
