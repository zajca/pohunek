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
import tempfile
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


class CloseTest(unittest.TestCase):
    """The reverse-dependency closure, which the Rust superset test does not model.

    `crates/xtask/src/affected/mod.rs` compares the script's closed selection with
    its own `classify(...).0`, which never adds reverse dependents, so only these
    fixtures keep the frontier loop and the single dev hop honest.
    """

    def test_reverse_library_dependencies_are_added_transitively(self):
        selected = affected.close({"pohunek-paths"}, FIXTURE)
        self.assertEqual(
            selected,
            {
                "pohunek-paths",
                "pohunek-client",
                "pohunek-cli",
                "pohunek-daemon",
                "pohunek-session-worker",
                "xtask",
            },
        )

    def test_one_dev_dependency_hop_is_added_without_expanding_it(self):
        selected = affected.close({"pohunek-test-support"}, FIXTURE)
        self.assertEqual(selected, {"pohunek-test-support", "pohunek-protocol"})

    def test_an_empty_selection_stays_empty(self):
        self.assertEqual(affected.close(set(), FIXTURE), set())

    def test_an_unknown_seed_is_dropped(self):
        self.assertEqual(affected.close({"not-a-member"}, FIXTURE), set())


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

    def test_a_shared_crate_selection_carries_its_reverse_dependents(self):
        # `crates/paths` is everyone's dependency, so a change there must select
        # every dependent package in the nextest command, not only the seed and
        # `xtask`. The prefix assertion above cannot see that.
        _, calls, report = self.run_main(["crates/paths/src/lib.rs"])
        self.assertIn(
            "selection: pohunek-cli, pohunek-client, pohunek-daemon, "
            "pohunek-paths, pohunek-session-worker, xtask",
            report,
        )
        selected = calls[-1][calls[-1].index("-p") :]
        self.assertEqual(
            selected,
            [
                "-p",
                "pohunek-cli",
                "-p",
                "pohunek-client",
                "-p",
                "pohunek-daemon",
                "-p",
                "pohunek-paths",
                "-p",
                "pohunek-session-worker",
                "-p",
                "xtask",
            ],
        )

    def test_a_change_no_rust_test_covers_runs_nothing(self):
        code, calls, report = self.run_main(["docs/ROADMAP.md"])
        self.assertEqual(code, 0)
        self.assertIn("selection: no Rust test is affected", report)
        self.assertEqual(calls, [])


class PlaceBinariesTest(unittest.TestCase):
    """A failed placed-binary build raises AffectedError with its message.

    `place_binaries` runs a real `cargo build` through a fake cargo on
    PATH that exits non-zero; the failure must surface as an
    `AffectedError` naming the binary and the build command.
    """

    def test_a_failing_build_raises_affected_error_with_the_command(self):
        with tempfile.TemporaryDirectory(prefix="affected-fake-cargo-") as tmp:
            fake = pathlib.Path(tmp) / "cargo"
            fake.write_text("#!/bin/sh\nexit 7\n")
            fake.chmod(0o755)
            with unittest.mock.patch.dict(
                "os.environ", {"PATH": str(pathlib.Path(tmp))}
            ):
                with self.assertRaises(affected.AffectedError) as raised:
                    affected.place_binaries(
                        [("pohunek-daemon", "pohunekd", ("test-util",))]
                    )
        message = str(raised.exception)
        self.assertIn("cannot build pohunekd:", message)
        self.assertIn(
            "cargo build -p pohunek-daemon --bin pohunekd --features test-util",
            message,
        )


class ParseTest(unittest.TestCase):
    def test_nul_lists_drop_the_empty_trailer(self):
        self.assertEqual(affected.nul_paths(b"a\0b/c\0\0"), ["a", "b/c"])

    def test_nul_lists_keep_a_non_utf8_path_lossily(self):
        self.assertEqual(affected.nul_paths(b"a\xff\0"), ["a\ufffd"])


if __name__ == "__main__":
    unittest.main()
