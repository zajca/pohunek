"""Regression checks for the release packaging scripts (stdlib only).

The scripts are POSIX sh and run on Linux and macOS, so everything here runs on
any host: staging, the archive manifest, and the deterministic archive.
"""

import hashlib
import os
import re
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
PACKAGING = ROOT / "packaging"
EPOCH = "1700000000"
TARGET = "x86_64-unknown-linux-gnu"
VERSION = "1.2.3"
SANDBOX_HELPERS = ("pohunek-sandbox", "pohunek-sandbox-guest")
# The repository documents stage-archive copies next to the README and license.
RELEASE_PAGES = (
    "docs/features.md",
    "docs/install.md",
    "docs/cli.md",
    "docs/sdk.md",
    "docs/development.md",
)

FAKE_POHUNEK = """#!/bin/sh
if [ "$1" = completions ]; then
  printf 'completion for %s\\n' "$2"
fi
"""


def run(args, cwd=None, env=None, check=True):
    merged = dict(os.environ)
    if env:
        merged.update(env)
    result = subprocess.run(
        [str(a) for a in args],
        cwd=cwd,
        env=merged,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    if check and result.returncode != 0:
        raise AssertionError(f"{args} failed: {result.stdout}{result.stderr}")
    return result


ANCHOR_BYTES = b'{"anchor":"fixture"}\n'
ANCHOR_NAME = "runtime-catalog-anchor.json"
CHANNEL_BYTES = b'{"channel":"fixture"}\n'
CHANNEL_NAME = "plugin-index-channel.json"


class Workspace:
    """A repository-root-like directory with built binaries and docs."""

    def __init__(self, test):
        self.root = Path(tempfile.mkdtemp(prefix="pohunek-packaging-"))
        test.addCleanup(shutil.rmtree, self.root, ignore_errors=True)
        self.bindir = self.root / "bin"
        self.docs = self.root / "docs-site"
        self.out = self.root / "dist"
        for directory in (self.bindir, self.docs / "offline", self.out):
            directory.mkdir(parents=True)
        (self.docs / "offline" / "index.html").write_text("<html></html>\n")
        (self.docs / "manifest.json").write_text("{}\n")
        for name in ("pohunekd", "pohunek-sessiond", *SANDBOX_HELPERS):
            self.executable(name, "#!/bin/sh\nexit 0\n")
        self.executable("pohunek", FAKE_POHUNEK)
        (self.root / "README.md").write_text("readme\n")
        (self.root / "LICENSE").write_text("license\n")
        (self.root / "docs").mkdir()
        for page in RELEASE_PAGES:
            (self.root / page).write_text("%s\n" % page)
        (self.root / "packaging").mkdir()
        # Stand-in for the checked-in anchor; the staging tests only need bytes
        # that survive unchanged, and the executable bit proves staging fixes the mode.
        self.anchor = self.root / "packaging" / "runtime-catalog-anchor.json"
        self.anchor.write_bytes(ANCHOR_BYTES)
        self.anchor.chmod(0o755)
        # Stand-in for the checked-in plugin index channel file, with the same
        # executable bit that staging must clear.
        self.channel = self.root / "packaging" / CHANNEL_NAME
        self.channel.write_bytes(CHANNEL_BYTES)
        self.channel.chmod(0o755)
        shutil.copy(PACKAGING / "install-daemon.sh", self.root / "packaging")
        shutil.copy(PACKAGING / "verify-archive", self.root / "packaging")
        (self.root / "scripts").mkdir()
        (self.root / "scripts" / "smoke-hermes-plugin-release").write_text("#!/bin/sh\n")

    def executable(self, name, text):
        path = self.bindir / name
        path.write_text(text)
        path.chmod(0o755)

    def stage(self, component, target=TARGET):
        result = run(
            [
                PACKAGING / "stage-archive",
                component,
                VERSION,
                target,
                self.bindir,
                self.docs,
                self.out,
            ],
            cwd=self.root,
        )
        return result.stdout.strip()


class VerifyArchiveIdTest(unittest.TestCase):
    """`verify-archive` finds `id` in a fixed list of system directories, not on PATH (#1682)."""

    LIST_LINE = 'trusted_id_dirs="/usr/bin /bin /run/current-system/sw/bin"'

    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix="pohunek-verify-id-"))
        self.addCleanup(shutil.rmtree, self.root, ignore_errors=True)
        self.archive = self.root / "archive"
        self.archive.mkdir()
        # A MANIFEST that is not a manifest: the verifier reaches the header
        # check only after it resolved `id` and judged the directories.
        (self.archive / "MANIFEST").write_text("not a manifest\n")
        self.archive.chmod(0o755)
        self.root.chmod(0o755)
        self.script = (PACKAGING / "verify-archive").read_text()

    def verify(self, trusted, path="/usr/bin:/bin", script=None):
        """Runs a copy of the script whose trusted list is `trusted`."""
        text = (script or self.script).replace(self.LIST_LINE, f'trusted_id_dirs="{trusted}"')
        copy = self.root / "verify-archive"
        copy.write_text(text)
        return run(
            ["sh", copy, self.archive, "daemon", "pohunek"],
            env={"PATH": path},
            check=False,
        )

    def system_id(self):
        for candidate in ("/usr/bin/id", "/bin/id"):
            if os.path.exists(candidate):
                return candidate
        self.skipTest("no system id to link")

    def test_the_shipped_list_names_the_nixos_system_profile(self):
        self.assertIn(self.LIST_LINE, self.script)
        self.assertIn("/run/current-system/sw/bin", self.LIST_LINE)

    def test_id_is_found_in_a_nixos_style_profile_without_usr_bin_id(self):
        profile = self.root / "run" / "current-system" / "sw" / "bin"
        profile.mkdir(parents=True)
        profile.chmod(0o755)
        (profile / "id").symlink_to(self.system_id())
        result = self.verify(f"/nonexistent/bin {profile}")
        self.assertNotIn("no trusted id", result.stderr)
        self.assertIn("MANIFEST is not a pohunek archive manifest", result.stderr)

    def test_no_trusted_id_is_a_refusal_that_changes_nothing(self):
        result = self.verify("/nonexistent/bin")
        self.assertEqual(result.returncode, 1)
        self.assertIn("no trusted id found in /nonexistent/bin", result.stderr)
        self.assertIn("nothing was changed", result.stderr)

    def test_no_trusted_id_names_the_host_requirement_not_the_archive(self):
        result = self.verify("/nonexistent/bin")
        self.assertIn("owned by root or by you", result.stderr)
        self.assertIn("problem of the host, not of the archive", result.stderr)
        self.assertNotIn("download and extract it again", result.stderr)

    def test_a_directory_writable_by_others_is_not_trusted(self):
        profile = self.root / "open"
        profile.mkdir()
        (profile / "id").symlink_to(self.system_id())
        profile.chmod(0o777)
        result = self.verify(str(profile))
        self.assertIn("no trusted id found", result.stderr)

    def test_an_id_earlier_on_path_is_ignored(self):
        shadow = self.root / "shadow"
        shadow.mkdir()
        (shadow / "id").write_text("#!/bin/sh\necho 4242\n")
        (shadow / "id").chmod(0o755)
        profile = self.root / "sys"
        profile.mkdir()
        profile.chmod(0o755)
        (profile / "id").symlink_to(self.system_id())
        result = self.verify(str(profile), path=f"{shadow}:/usr/bin:/bin")
        # With the real uid the directories above the archive pass and the run
        # reaches the manifest header; a shadow uid of 4242 would refuse them.
        self.assertNotIn("owned by another user", result.stderr)
        self.assertIn("MANIFEST is not a pohunek archive manifest", result.stderr)


class InstallDaemonWarningTest(unittest.TestCase):
    """The wrapper's stale-path hint matches the text the CLI warning starts with (#1683)."""

    def test_the_wrapper_greps_the_cli_warning_prefix(self):
        source = (ROOT / "crates/cli/src/service/preflight.rs").read_text()
        match = re.search(r'STALE_PATH_WARNING: &str =\s*"([^"]+)";', source)
        self.assertIsNotNone(match, "STALE_PATH_WARNING not found in preflight.rs")
        wrapper = (PACKAGING / "install-daemon.sh").read_text()
        self.assertIn(f"grep -q '{match.group(1)}'", wrapper)


    def test_the_wrapper_names_the_refresh_before_the_loss_acceptance(self):
        wrapper = (PACKAGING / "install-daemon.sh").read_text()
        order = [
            "service refresh-path --dry-run",
            "then $archive_dir/pohunek service refresh-path",
            "re-run $rerun without --accept-runtime-loss",
            "otherwise re-run $rerun --accept-runtime-loss",
        ]
        position = -1
        for step in order:
            found = wrapper.find(step, position + 1)
            self.assertGreater(found, position, f"{step!r} missing or out of order")
            position = found


class InstallDaemonRefreshEchoTest(unittest.TestCase):
    """The echo lines of the stale-path refusal walk the operator in the order the commands run."""

    def echo_lines(self):
        wrapper = (PACKAGING / "install-daemon.sh").read_text()
        return [line.strip() for line in wrapper.splitlines() if line.strip().startswith("echo ")]

    def test_the_refresh_echo_lines_come_in_the_order_the_operator_runs_them(self):
        lines = self.echo_lines()
        steps = [
            "the refusal names the recorded search path",
            "service refresh-path --dry-run",
            "otherwise re-run $rerun --accept-runtime-loss",
        ]
        positions = []
        for step in steps:
            matching = [index for index, line in enumerate(lines) if step in line]
            self.assertEqual(len(matching), 1, f"{step!r} is not on exactly one echo line")
            positions.append(matching[0])
        self.assertEqual(positions, sorted(positions))
        self.assertEqual(positions[1] - positions[0], 1)
        self.assertEqual(positions[2] - positions[1], 1)

    def test_one_echo_line_orders_dry_run_then_refresh_then_rerun_without_the_flag(self):
        (line,) = [line for line in self.echo_lines() if "service refresh-path --dry-run" in line]
        order = [
            "service refresh-path --dry-run",
            "then $archive_dir/pohunek service refresh-path",
            "then re-run $rerun without --accept-runtime-loss",
        ]
        position = -1
        for step in order:
            found = line.find(step, position + 1)
            self.assertGreater(found, position, f"{step!r} missing or out of order in {line!r}")
            position = found


    def test_a_pending_refresh_is_finished_without_a_dry_run_before_the_rerun(self):
        wrapper = (PACKAGING / "install-daemon.sh").read_text()
        restored = wrapper.index("grep -q 'the path a pending search-path refresh'")
        installed = wrapper.index("grep -q 'the search path this upgrade judged with is:'")
        self.assertLess(restored, installed)
        lines = [
            line
            for line in self.echo_lines()
            if "a search-path refresh is pending" in line or "service refresh-path (without a dry run)" in line
        ]
        self.assertEqual(len(lines), 2)
        self.assertIn("pending", lines[0])
        order = [
            "run the same pohunek that started the refresh",
            "service refresh-path (without a dry run) to finish it",
            "then re-run $rerun without --accept-runtime-loss",
        ]
        position = -1
        for step in order:
            found = lines[1].find(step, position + 1)
            self.assertGreater(found, position, f"{step!r} missing or out of order in {lines[1]!r}")
            position = found
        for line in lines:
            self.assertNotIn("--dry-run", line)
            self.assertNotIn("recorded search path", line)


class StageArchiveTest(unittest.TestCase):
    def test_daemon_archive_holds_the_binaries_installer_completions_and_docs(self):
        ws = Workspace(self)
        name = ws.stage("daemon")
        self.assertEqual(name, f"pohunek-daemon-{VERSION}-{TARGET}")
        staging = ws.out / name
        for member in (
            "pohunek",
            "pohunekd",
            "pohunek-sessiond",
            *SANDBOX_HELPERS,
            "packaging/install-daemon.sh",
            "packaging/verify-archive",
            "packaging/smoke-hermes-plugin-release",
            "completions/pohunek.bash",
            "completions/_pohunek",
            "completions/pohunek.fish",
            "docs/offline/index.html",
            "docs/manifest.json",
            "README.md",
            "LICENSE",
            *RELEASE_PAGES,
        ):
            self.assertTrue((staging / member).is_file(), member)
        for page in RELEASE_PAGES:
            self.assertEqual((staging / page).read_text(), "%s\n" % page)
        self.assertEqual((staging / "completions/_pohunek").read_text(), "completion for zsh\n")

    def test_sandbox_helpers_are_required_on_x86_64_linux_and_absent_elsewhere(self):
        ws = Workspace(self)
        name = ws.stage("daemon", target="x86_64-unknown-linux-musl")
        for helper in SANDBOX_HELPERS:
            self.assertTrue((ws.out / name / helper).is_file(), helper)
        name = ws.stage("daemon", target="aarch64-unknown-linux-musl")
        for helper in SANDBOX_HELPERS:
            self.assertFalse((ws.out / name / helper).exists(), helper)

        (ws.bindir / "pohunek-sandbox-guest").unlink()
        refused = run(
            [PACKAGING / "stage-archive", "daemon", VERSION, TARGET, ws.bindir, ws.docs, ws.out],
            cwd=ws.root,
            check=False,
        )
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("built binary is missing", refused.stderr)

    def test_daemon_archive_carries_the_catalog_anchor_unmodified_and_not_executable(self):
        ws = Workspace(self)
        staged = ws.out / ws.stage("daemon") / ANCHOR_NAME
        self.assertEqual(staged.read_bytes(), ANCHOR_BYTES)
        self.assertEqual(staged.stat().st_mode & 0o777, 0o644)

    def test_cli_archive_carries_no_catalog_anchor(self):
        ws = Workspace(self)
        staging = ws.out / ws.stage("cli")
        self.assertFalse(list(staging.rglob(ANCHOR_NAME)))

    def test_daemon_archive_carries_the_index_channel_unmodified_and_not_executable(self):
        ws = Workspace(self)
        staged = ws.out / ws.stage("daemon") / CHANNEL_NAME
        self.assertEqual(staged.read_bytes(), CHANNEL_BYTES)
        self.assertEqual(staged.stat().st_mode & 0o777, 0o644)

    def test_cli_archive_carries_no_index_channel(self):
        ws = Workspace(self)
        staging = ws.out / ws.stage("cli")
        self.assertFalse(list(staging.rglob(CHANNEL_NAME)))

    def test_a_daemon_archive_without_the_index_channel_is_refused_before_staging(self):
        ws = Workspace(self)
        ws.channel.unlink()
        result = run(
            [PACKAGING / "stage-archive", "daemon", VERSION, TARGET, ws.bindir, ws.docs, ws.out],
            cwd=ws.root,
            check=False,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("plugin index channel file is missing", result.stderr)
        self.assertEqual(list(ws.out.iterdir()), [])
        # Archives that never carry the channel do not need it.
        ws.stage("cli")

    def test_a_daemon_archive_without_the_anchor_is_refused_before_staging(self):
        ws = Workspace(self)
        ws.anchor.unlink()
        result = run(
            [PACKAGING / "stage-archive", "daemon", VERSION, TARGET, ws.bindir, ws.docs, ws.out],
            cwd=ws.root,
            check=False,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("catalog trust anchor is missing", result.stderr)
        self.assertEqual(list(ws.out.iterdir()), [])
        # Archives that never carry the anchor do not need it.
        ws.stage("cli")

    def test_cli_archive_carries_no_daemon_and_no_daemon_smoke(self):
        ws = Workspace(self)
        staging = ws.out / ws.stage("cli")
        self.assertFalse((staging / "pohunekd").exists())
        self.assertFalse((staging / "packaging").exists())

    def test_every_archive_carries_the_release_pages(self):
        for component in ("cli", "daemon"):
            ws = Workspace(self)
            staging = ws.out / ws.stage(component)
            for page in RELEASE_PAGES:
                self.assertTrue((staging / page).is_file(), (component, page))

    def test_a_missing_release_page_is_refused_before_staging(self):
        ws = Workspace(self)
        (ws.root / "docs" / "cli.md").unlink()
        result = run(
            [PACKAGING / "stage-archive", "cli", VERSION, TARGET, ws.bindir, ws.docs, ws.out],
            cwd=ws.root,
            check=False,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("required release file is missing: docs/cli.md", result.stderr)
        self.assertEqual(list(ws.out.iterdir()), [])

    def test_the_output_directory_is_created_when_missing(self):
        ws = Workspace(self)
        out = ws.root / "fresh" / "dist"
        run(
            [PACKAGING / "stage-archive", "cli", VERSION, TARGET, ws.bindir, ws.docs, out],
            cwd=ws.root,
        )
        self.assertTrue((out / ("pohunek-cli-%s-%s" % (VERSION, TARGET)) / "pohunek").is_file())

    def test_a_missing_binary_or_bad_argument_is_refused(self):
        ws = Workspace(self)
        (ws.bindir / "pohunekd").unlink()
        result = run(
            [PACKAGING / "stage-archive", "daemon", VERSION, TARGET, ws.bindir, ws.docs, ws.out],
            cwd=ws.root,
            check=False,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("built binary is missing", result.stderr)
        for args in (("nope", VERSION, TARGET), ("cli", "1.2", TARGET), ("cli", VERSION, "X/Y")):
            result = run(
                [PACKAGING / "stage-archive", *args, ws.bindir, ws.docs, ws.out],
                cwd=ws.root,
                check=False,
            )
            self.assertNotEqual(result.returncode, 0, args)


class WriteManifestTest(unittest.TestCase):
    def manifest(self, ws, name, *args, check=True):
        return run(
            [PACKAGING / "write-manifest", ws.out / name, *args],
            check=check,
        )

    def test_manifest_lists_every_file_with_its_digest(self):
        ws = Workspace(self)
        name = ws.stage("daemon")
        self.manifest(ws, name, "daemon", VERSION, TARGET, "none")
        lines = (ws.out / name / "MANIFEST").read_text().splitlines()
        self.assertEqual(
            lines[:5],
            [
                "pohunek-archive-manifest 1",
                "component daemon",
                f"version {VERSION}",
                f"target {TARGET}",
                "signing none",
            ],
        )
        entries = {}
        for line in lines[5:]:
            tag, digest, path = line.split(" ", 2)
            self.assertEqual(tag, "sha256")
            entries[path] = digest
        paths = list(entries)
        self.assertEqual(paths, sorted(paths))
        self.assertNotIn("MANIFEST", entries)
        for path, digest in entries.items():
            data = (ws.out / name / path).read_bytes()
            self.assertEqual(hashlib.sha256(data).hexdigest(), digest, path)
        self.assertIn("pohunekd", entries)
        self.assertEqual(entries[ANCHOR_NAME], hashlib.sha256(ANCHOR_BYTES).hexdigest())
        self.assertEqual(entries[CHANNEL_NAME], hashlib.sha256(CHANNEL_BYTES).hexdigest())

    def test_darwin_manifest_records_the_minimum_os(self):
        ws = Workspace(self)
        name = ws.stage("daemon")
        self.manifest(ws, name, "daemon", VERSION, "aarch64-apple-darwin", "unsigned-development", "14.0")
        text = (ws.out / name / "MANIFEST").read_text()
        self.assertIn("signing unsigned-development\n", text)
        self.assertIn("minimum-macos 14.0\n", text)

    def test_the_developer_id_signing_state_is_refused(self):
        ws = Workspace(self)
        name = ws.stage("daemon")
        result = self.manifest(ws, name, "daemon", VERSION, "aarch64-apple-darwin", "developer-id", "14.0", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unsupported signing state", result.stderr)

    def test_invalid_input_is_refused_and_leaves_no_manifest(self):
        ws = Workspace(self)
        name = ws.stage("daemon")
        for args, message in (
            (("daemon", VERSION, "aarch64-apple-darwin", "none"), "needs <minimum-macos>"),
            (("daemon", VERSION, TARGET, "none", "14.0"), "applies only to an apple-darwin"),
            (("daemon", "1.2", TARGET, "none"), "version must be"),
            (("daemon", VERSION, TARGET, "signed"), "unsupported signing state"),
            (("nope", VERSION, TARGET, "none"), "unsupported component"),
        ):
            result = self.manifest(ws, name, *args, check=False)
            self.assertNotEqual(result.returncode, 0, args)
            self.assertIn(message, result.stderr)
        self.assertFalse((ws.out / name / "MANIFEST").exists())
        self.assertFalse((ws.out / name / "MANIFEST.tmp").exists())

    def test_symlinks_and_unsafe_names_are_refused(self):
        ws = Workspace(self)
        name = ws.stage("daemon")
        link = ws.out / name / "link"
        link.symlink_to("pohunek")
        result = self.manifest(ws, name, "daemon", VERSION, TARGET, "none", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("symbolic link", result.stderr)
        link.unlink()
        (ws.out / name / "bad name").write_text("x")
        result = self.manifest(ws, name, "daemon", VERSION, TARGET, "none", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unsupported character", result.stderr)

    def test_rewriting_replaces_the_previous_manifest(self):
        ws = Workspace(self)
        name = ws.stage("daemon")
        self.manifest(ws, name, "daemon", VERSION, TARGET, "none")
        first = (ws.out / name / "MANIFEST").read_text()
        self.manifest(ws, name, "daemon", VERSION, TARGET, "none")
        self.assertEqual((ws.out / name / "MANIFEST").read_text(), first)


class HashFailureTest(unittest.TestCase):
    """A hashing tool that fails or prints garbage never yields an entry."""

    def shims(self, body):
        root = Path(tempfile.mkdtemp(prefix="pohunek-hash-"))
        self.addCleanup(shutil.rmtree, root, ignore_errors=True)
        for name in ("sha256sum", "shasum"):
            path = root / name
            path.write_text("#!/bin/sh\n" + body)
            path.chmod(0o755)
        return {"PATH": "%s:%s" % (root, os.environ["PATH"])}

    def test_a_failing_hash_tool_fails_the_manifest_and_the_archive(self):
        ws = Workspace(self)
        name = ws.stage("daemon")
        for body in ("exit 3\n", "echo not-a-digest file\n"):
            env = self.shims(body)
            result = run(
                [PACKAGING / "write-manifest", ws.out / name, "daemon", VERSION, TARGET, "none"],
                env=env,
                check=False,
            )
            self.assertNotEqual(result.returncode, 0, body)
            self.assertFalse((ws.out / name / "MANIFEST").exists())
        run([PACKAGING / "write-manifest", ws.out / name, "daemon", VERSION, TARGET, "none"])
        result = run(
            [PACKAGING / "archive", ws.out, name, ws.out],
            env=dict(self.shims("exit 3\n"), SOURCE_DATE_EPOCH=EPOCH),
            check=False,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse((ws.out / (name + ".tar.gz.sha256")).exists())


class ArchiveTest(unittest.TestCase):
    def build(self, ws, name, out, umask=0o022, epoch=EPOCH):
        out.mkdir(exist_ok=True)
        previous = os.umask(umask)
        try:
            run(
                [PACKAGING / "archive", ws.out, name, out],
                env={"SOURCE_DATE_EPOCH": epoch},
            )
        finally:
            os.umask(previous)
        return out / f"{name}.tar.gz"

    def test_equal_trees_give_byte_identical_archives_whatever_the_host_state(self):
        first = Workspace(self)
        name = first.stage("daemon")
        run([PACKAGING / "write-manifest", first.out / name, "daemon", VERSION, TARGET, "none"])
        second = Workspace(self)
        second.stage("daemon")
        run([PACKAGING / "write-manifest", second.out / name, "daemon", VERSION, TARGET, "none"])
        # Different file times and modes on the way in must not show.
        for path in (second.out / name).rglob("*"):
            os.utime(path, (1_000_000_000, 1_000_000_000))
        (second.out / name / "README.md").chmod(0o600)
        a = self.build(first, name, first.root / "a", umask=0o022)
        b = self.build(second, name, second.root / "b", umask=0o077)
        self.assertEqual(a.read_bytes(), b.read_bytes())
        self.assertEqual(
            (a.parent / f"{name}.tar.gz.sha256").read_text(),
            f"{hashlib.sha256(a.read_bytes()).hexdigest()}  {name}.tar.gz\n",
        )

    def test_members_are_sorted_root_owned_dated_and_mode_normalized(self):
        ws = Workspace(self)
        name = ws.stage("daemon")
        archive = self.build(ws, name, ws.root / "o")
        with tarfile.open(archive) as tar:
            members = tar.getmembers()
        names = [m.name for m in members]
        self.assertEqual(names, sorted(names))
        self.assertEqual(names[0], name)
        for member in members:
            self.assertEqual((member.uid, member.gid), (0, 0), member.name)
            self.assertEqual(member.mtime, int(EPOCH), member.name)
            if member.isdir():
                self.assertEqual(member.mode, 0o755, member.name)
        modes = {m.name.rsplit("/", 1)[-1]: m.mode for m in members if m.isfile()}
        self.assertEqual(modes["pohunekd"], 0o755)
        self.assertEqual(modes["README.md"], 0o644)
        self.assertEqual(modes[ANCHOR_NAME], 0o644)
        self.assertEqual(modes[CHANNEL_NAME], 0o644)
        # No AppleDouble or extended-header members.
        self.assertFalse([n for n in names if "/._" in n or "PaxHeaders" in n])

    def test_relative_arguments_mean_the_callers_directory(self):
        # The release workflow calls `archive dist "$name" dist` from the
        # repository root.
        ws = Workspace(self)
        name = ws.stage("daemon")
        run([PACKAGING / "write-manifest", ws.out / name, "daemon", VERSION, TARGET, "none"])
        run(
            [PACKAGING / "archive", "dist", name, "dist"],
            cwd=ws.root,
            env={"SOURCE_DATE_EPOCH": EPOCH},
        )
        self.assertTrue((ws.root / "dist" / (name + ".tar.gz")).is_file())
        self.assertTrue((ws.root / "dist" / (name + ".tar.gz.sha256")).is_file())
        self.assertFalse((ws.root / "dist" / "dist").exists())

    def test_the_output_directory_is_created_when_missing(self):
        ws = Workspace(self)
        name = ws.stage("daemon")
        out = ws.root / "new" / "out"
        run([PACKAGING / "archive", ws.out, name, out], env={"SOURCE_DATE_EPOCH": EPOCH})
        self.assertTrue((out / (name + ".tar.gz")).is_file())

    def test_a_different_commit_time_changes_the_archive(self):
        ws = Workspace(self)
        name = ws.stage("daemon")
        a = self.build(ws, name, ws.root / "a").read_bytes()
        b = self.build(ws, name, ws.root / "b", epoch="1700000001").read_bytes()
        self.assertNotEqual(a, b)

    def test_a_missing_epoch_or_bad_name_is_refused(self):
        ws = Workspace(self)
        name = ws.stage("daemon")
        env = {k: v for k, v in os.environ.items() if k != "SOURCE_DATE_EPOCH"}
        result = subprocess.run(
            [str(PACKAGING / "archive"), str(ws.out), name, str(ws.out)],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("SOURCE_DATE_EPOCH", result.stderr)
        result = run(
            [PACKAGING / "archive", ws.out, "../x", ws.out],
            env={"SOURCE_DATE_EPOCH": EPOCH},
            check=False,
        )
        self.assertNotEqual(result.returncode, 0)


class EmbeddedKnowledgeTest(unittest.TestCase):
    """The release binaries must not carry the assistant knowledge bundle."""

    CONTRACT = "# Contract\n\n## Mission\n\nYou are the fixture assistant. More.\n\n## Safety\n"

    def check(self, binary_bytes):
        with tempfile.TemporaryDirectory() as tmp:
            contract = Path(tmp) / "system.md"
            contract.write_text(self.CONTRACT)
            binary = Path(tmp) / "pohunekd"
            binary.write_bytes(binary_bytes)
            return run(
                [PACKAGING / "check-no-embedded-knowledge", contract, binary],
                check=False,
            )

    def test_a_binary_with_the_mission_sentence_is_refused(self):
        result = self.check(b"\x00\x01You are the fixture assistant. More.\x00")
        self.assertEqual(result.returncode, 1)
        self.assertIn("embeds the assistant knowledge bundle", result.stderr)

    def test_a_binary_without_it_passes(self):
        result = self.check(b"\x00\x01unrelated bytes\x00")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_the_repository_contract_has_a_mission_marker(self):
        result = run(
            [
                PACKAGING / "check-no-embedded-knowledge",
                ROOT / "docs/knowledge/assistant/system.md",
                PACKAGING / "check-no-embedded-knowledge",
            ]
        )
        self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == "__main__":
    unittest.main()
