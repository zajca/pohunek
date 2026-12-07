"""Registration and mapping checks of `scripts/affected` (`cargo ta`), stdlib only.

The script is loaded by path, like `scripts/ci-timings` in
`test_ci_timings.py`, so these tests run without installing anything. The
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


class MemberTest(unittest.TestCase):
    def test_the_longest_member_directory_wins(self):
        self.assertEqual(
            affected.member_of("crates/protocol/tests/adapter.rs", FIXTURE)["name"],
            "pohunek-protocol",
        )

    def test_a_path_outside_every_member_has_no_owner(self):
        for path in ("docs/ROADMAP.md", "Cargo.toml", "crates/README.md", "scripts/affected"):
            self.assertIsNone(affected.member_of(path, FIXTURE), path)

    def test_a_member_directory_matches_only_whole_components(self):
        self.assertIsNone(affected.member_of("crates/client-ish/src/lib.rs", FIXTURE))


class ManifestTest(unittest.TestCase):
    def test_the_lockfile_and_every_manifest_ask_for_the_dependency_diff(self):
        for path in ("Cargo.toml", "Cargo.lock", "crates/cli/Cargo.toml"):
            self.assertTrue(affected.is_manifest(path), path)

    def test_a_source_file_is_not_a_manifest(self):
        for path in ("crates/cli/src/lib.rs", "docs/Cargo.toml.md"):
            self.assertFalse(affected.is_manifest(path), path)


class AllowlistTest(unittest.TestCase):
    def test_reviewed_non_rust_paths_select_no_rust_test(self):
        for path in (
            "changelog.d/2750.added.md",
            "docs/ROADMAP.md",
            ".github/workflows/ci.yml",
            ".agents/rust-guidelines/SKILL.md",
            "assets/pohunek_icon_mark.png",
            "README.md",
            "LICENSE",
            "bacon.toml",
            "package.json",
            "bun.lock",
            ".bun-version",
            "eslint.config.js",
            "tsconfig.base.json",
        ):
            self.assertTrue(affected.no_rust_tests(path), path)

    def test_a_path_the_allowlist_does_not_cover_is_not_allowlisted(self):
        for path in (
            "scripts/affected",
            "compat/hermes/compatibility-lock.json",
            "packaging/linux/x.service",
            "crates/README.md",
        ):
            self.assertFalse(affected.no_rust_tests(path), path)


class OutOfPackageRuleTest(unittest.TestCase):
    def test_a_reviewed_rule_selects_its_members(self):
        self.assertEqual(
            affected.out_of_package_rule("docs/knowledge/concepts/storage.md"),
            {"pohunek-knowledge", "xtask"},
        )
        self.assertEqual(
            affected.out_of_package_rule("docs/public-api.md"),
            {"pohunek-protocol"},
        )

    def test_a_reviewed_rule_can_escalate(self):
        for path in ("packaging/linux/x.service", "compat/hermes/lock.json"):
            self.assertIs(affected.out_of_package_rule(path), True, path)

    def test_a_path_without_a_rule_reports_none(self):
        for path in ("docs/ROADMAP.md", "crates/cli/src/lib.rs", "idea.txt"):
            self.assertIsNone(affected.out_of_package_rule(path), path)


class ClassifyTest(unittest.TestCase):
    def test_a_member_file_selects_its_member_and_xtask(self):
        seeds, reasons = affected.classify(["crates/paths/src/lib.rs"], FIXTURE)
        self.assertEqual(seeds, {"pohunek-paths", "xtask"})
        self.assertEqual(len(reasons), 2)

    def test_an_allowlisted_path_selects_nothing(self):
        seeds, _ = affected.classify(["docs/ROADMAP.md", "changelog.d/x.md"], FIXTURE)
        self.assertEqual(seeds, set())

    def test_a_manifest_selects_every_test(self):
        self.assertIsNone(affected.classify(["crates/cli/Cargo.toml"], FIXTURE)[0])

    def test_an_unmapped_path_selects_every_test(self):
        for path in (".cargo/config.toml", "compat/other/x.json", "idea.txt"):
            self.assertIsNone(affected.classify([path], FIXTURE)[0], path)

    def test_no_changed_path_selects_nothing(self):
        self.assertEqual(affected.classify([], FIXTURE)[0], set())

    def test_a_reviewed_rule_and_a_member_both_select(self):
        seeds, _ = affected.classify(
            ["docs/knowledge/concepts/storage.md", "crates/paths/src/lib.rs"], FIXTURE
        )
        self.assertEqual(
            seeds, {"pohunek-knowledge", "xtask", "pohunek-paths"}
        )


class CloseTest(unittest.TestCase):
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


class CommandTest(unittest.TestCase):
    def test_packages_are_sorted_and_extra_arguments_are_appended(self):
        self.assertEqual(
            affected.nextest_command({"pohunek-cli", "xtask"}, ["--no-fail-fast"]),
            [
                "cargo",
                "nextest",
                "run",
                "--profile",
                "fast",
                "-p",
                "pohunek-cli",
                "-p",
                "xtask",
                "--no-fail-fast",
            ],
        )

    def test_no_package_means_the_whole_workspace(self):
        self.assertEqual(
            affected.nextest_command(set(), []),
            ["cargo", "nextest", "run", "--profile", "fast"],
        )

    def test_a_narrowed_run_places_the_binaries_of_the_members_it_does_not_build(self):
        placed = affected.placed_binaries({"pohunek-cli"}, FIXTURE)
        names = [binary for _, binary, _ in placed]
        self.assertEqual(
            names, ["pohunekd", "pohunek-sessiond", "pohunek-test-reaper"]
        )

    def test_a_selected_member_builds_its_own_binaries(self):
        selected = {name for name, _, _ in affected.SPAWNED_BINARIES}
        self.assertEqual(affected.placed_binaries(selected, FIXTURE), [])

    def test_a_package_the_workspace_does_not_have_places_nothing(self):
        self.assertEqual(
            affected.placed_binaries(set(), [{"name": "only-member", "dir": "x", "deps": []}]),
            [],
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


class ParseTest(unittest.TestCase):
    def test_nul_lists_drop_the_empty_trailer(self):
        self.assertEqual(
            affected.nul_paths(b"a\0b/c\0\0"), ["a", "b/c"]
        )

    def test_nul_lists_keep_a_non_utf8_path_lossily(self):
        self.assertEqual(affected.nul_paths(b"a\xff\0"), ["a\ufffd"])


if __name__ == "__main__":
    unittest.main()
