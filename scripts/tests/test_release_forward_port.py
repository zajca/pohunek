"""Release forward-port check: main must carry a maintenance release.

A release cut from a maintenance branch bumps the version, files the
`docs/knowledge/log.md` section and deletes the folded `log.d` fragments on that
branch only. `scripts/release --check-forward-port TAG` refuses while the main
ref lacks any of the three, and a release from main refuses while its workspace
version is below a published tag. The tests run the real script against a
throwaway repository whose local `main` ref stands in for `origin/main`; nothing
touches the network.
"""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

import hermetic_git  # noqa: F401  (isolates git from the developer's configuration)

SCRIPT = Path(__file__).resolve().parents[1] / "release"
CHANGELOG_TOOL = Path(__file__).resolve().parents[1] / "changelog"

FRAGMENT = "docs/knowledge/log.d/1-fragment.md"


def manifest(version):
    return f'[workspace.package]\nversion = "{version}"\n'


def log(*versions):
    return "# Log\n\n" + "".join(f"## {v}\n\n- entry\n\n" for v in versions)


class ReleaseForwardPortTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="release-forward-port-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.repo = self.tmp / "repo"
        (self.repo / "scripts").mkdir(parents=True)
        shutil.copy(SCRIPT, self.repo / "scripts" / "release")
        shutil.copy(CHANGELOG_TOOL, self.repo / "scripts" / "changelog")
        stub_bin = self.tmp / "bin"
        stub_bin.mkdir()
        cargo = stub_bin / "cargo"
        cargo.write_text("#!/bin/sh\nexit 0\n")
        cargo.chmod(0o755)
        self.env = dict(os.environ, PATH=f"{stub_bin}:{os.environ['PATH']}")
        self.env.update({
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_SYSTEM": os.devnull,
            "POHUNEK_MAIN_REF": "main",
            "GIT_CONFIG_COUNT": "2",
            "GIT_CONFIG_KEY_0": "maintenance.auto", "GIT_CONFIG_VALUE_0": "false",
            "GIT_CONFIG_KEY_1": "gc.auto", "GIT_CONFIG_VALUE_1": "0",
        })
        for role in ("AUTHOR", "COMMITTER"):
            self.env[f"GIT_{role}_NAME"] = "test"
            self.env[f"GIT_{role}_EMAIL"] = "test@example.invalid"
        self.write(".github/changelog.json", '{"repository": "example/pohunek", "changelog": "CHANGELOG.md"}\n')
        self.write("CHANGELOG.md", "# Changelog\n\nUser-facing changes of pohunek.\n")
        self.write("changelog.d/.gitkeep", "")
        self.write("Cargo.toml", manifest("0.1.0"))
        self.write("Cargo.lock", "# lock 0.1.0\n")
        self.write("docs/knowledge/log.md", log("0.1.0"))
        self.write(FRAGMENT, "- unreleased\n")
        self.git("init", "-q", "-b", "main")
        self.commit_all("initial")
        self.git("tag", "-a", "v0.1.0", "-m", "v0.1.0")
        self.cut_maintenance_release("0.1.1")

    def write(self, relative, text):
        path = self.repo / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def git(self, *args):
        return subprocess.run(
            ["git", "-C", str(self.repo), *args], check=True, env=self.env,
            capture_output=True, text=True,
        ).stdout

    def commit_all(self, message):
        self.git("add", "-A")
        self.git("-c", "commit.gpgsign=false", "commit", "-q", "-m", message)

    def cut_maintenance_release(self, version):
        """The release commit scripts/release makes on a maintenance branch."""
        self.git("checkout", "-q", "-b", "release/0.1")
        self.write("Cargo.toml", manifest(version))
        self.write("Cargo.lock", f"# lock {version}\n")
        self.write("docs/knowledge/log.md", log(version, "0.1.0"))
        self.git("rm", "-q", FRAGMENT)
        self.commit_all(f"Release v{version}")
        self.git("tag", "-a", f"v{version}", "-m", f"v{version}")
        self.git("checkout", "-q", "main")

    def carry_release_on_main(self, version, bump=True, log_section=True, drop_fragment=True):
        if bump:
            self.write("Cargo.toml", manifest(version))
            self.write("Cargo.lock", f"# lock {version}\n")
        if log_section:
            self.write("docs/knowledge/log.md", log(version, "0.1.0"))
        if drop_fragment:
            self.git("rm", "-q", FRAGMENT)
        self.commit_all(f"Forward-port v{version}")

    def script(self, *args):
        return subprocess.run(
            ["sh", str(self.repo / "scripts" / "release"), *args],
            cwd=self.repo, env=self.env, capture_output=True, text=True, check=False,
        )

    def test_main_below_the_tag_is_refused_with_the_steps_to_fix_it(self):
        result = self.script("--check-forward-port", "v0.1.1")

        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("main is at workspace version 0.1.0, below 0.1.1", result.stderr)
        self.assertIn("no '## 0.1.1' section", result.stderr)
        self.assertIn(FRAGMENT, result.stderr)
        self.assertIn("set only the version of [workspace.package] in Cargo.toml to 0.1.1", result.stderr)
        self.assertIn("cargo update --workspace --offline", result.stderr)
        self.assertIn("never check out the tag's Cargo.toml or Cargo.lock", result.stderr)
        self.assertNotIn("git checkout v0.1.1", result.stderr)

    def test_main_carrying_the_bump_the_section_and_the_deletions_passes(self):
        self.carry_release_on_main("0.1.1")

        result = self.script("--check-forward-port", "v0.1.1")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("main carries v0.1.1", result.stdout)

    def test_main_above_the_tag_passes_the_version_part(self):
        self.carry_release_on_main("0.2.0", log_section=False)
        self.write("docs/knowledge/log.md", log("0.2.0", "0.1.1", "0.1.0"))
        self.commit_all("log")

        result = self.script("--check-forward-port", "v0.1.1")

        self.assertEqual(result.returncode, 0, result.stderr)

    def test_main_above_the_tag_with_a_missing_section_gets_a_remedy_without_the_version(self):
        # v0.1.1 cut from a maintenance branch after main moved on to 0.2.0.
        self.carry_release_on_main("0.2.0", log_section=False, drop_fragment=False)

        result = self.script("--check-forward-port", "v0.1.1")

        self.assertEqual(result.returncode, 1)
        self.assertIn("no '## 0.1.1' section", result.stderr)
        self.assertIn(FRAGMENT, result.stderr)
        remedy = result.stderr[result.stderr.index("do only what is missing"):]
        self.assertIn('copy the "## 0.1.1" section', remedy)
        self.assertIn("git rm only the fragments", remedy)
        self.assertNotIn("version", remedy.replace("version order", ""))
        self.assertNotIn("Cargo", remedy)
        self.assertNotIn("below 0.1.1", result.stderr)

    def test_a_bump_without_the_log_section_is_refused(self):
        self.carry_release_on_main("0.1.1", log_section=False)

        result = self.script("--check-forward-port", "v0.1.1")

        self.assertEqual(result.returncode, 1)
        self.assertIn("no '## 0.1.1' section", result.stderr)
        self.assertNotIn("below 0.1.1", result.stderr)

    def test_a_tag_without_a_parent_commit_is_refused_instead_of_passing_unchecked(self):
        # v0.1.0 is the root commit: `v0.1.0^` does not resolve, as in a shallow clone.
        result = self.script("--check-forward-port", "v0.1.0")

        self.assertEqual(result.returncode, 1)
        self.assertIn("cannot diff v0.1.0 against its parent", result.stderr)

    def test_a_fragment_left_on_main_is_refused(self):
        self.carry_release_on_main("0.1.1", drop_fragment=False)

        result = self.script("--check-forward-port", "v0.1.1")

        self.assertEqual(result.returncode, 1)
        self.assertIn("would duplicate them", result.stderr)
        self.assertIn(FRAGMENT, result.stderr)

    def test_a_release_from_main_refuses_while_main_is_below_a_published_tag(self):
        result = self.script("patch", "--dry-run")

        self.assertEqual(result.returncode, 1)
        self.assertIn("below the published tag v0.1.1", result.stderr)

    def test_a_release_from_main_proceeds_once_main_carries_the_tag(self):
        self.carry_release_on_main("0.1.1")

        result = self.script("patch", "--dry-run")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("next version:    0.1.2", result.stdout)


if __name__ == "__main__":
    unittest.main()
