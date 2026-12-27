"""Integration scenarios for the test-partitions CLI (stdlib only).

Every scenario runs `scripts/test-partitions` as a program, as CI runs it,
with its nextest side represented by a private fake `cargo`/`cargo-nextest`
executable and a fixture inventory: the CLI keeps talking to the nextest
service it selects on PATH, and the fake answers each `nextest list` with the
fixture's JSON and records its invocation. Nothing is compiled and nothing of
the real checkout is touched, so an `--archive-file` run proves the no-build
path without a real archive.

The process-cleanup scenarios at the bottom (LeakedWorkerTests) keep real
fixture processes: their workers and workloads are spawned, recognised in the
real process table, and reaped; the scenarios never signal a process outside
their own fixture root.
"""

import contextlib
import hashlib
import importlib.machinery
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import tomllib
import unittest

import hermetic_git  # noqa: F401  (isolates git from the developer's configuration)

SCRIPT = Path(__file__).resolve().parents[1] / "test-partitions"
REPO_ROOT = SCRIPT.parent.parent
LOADER = importlib.machinery.SourceFileLoader("partitions", str(SCRIPT))
SPEC = importlib.util.spec_from_loader(LOADER.name, LOADER)
partitions = importlib.util.module_from_spec(SPEC)
LOADER.exec_module(partitions)

# The CLI's shard arguments, as the operations they name are documented (the
# per-package fast shards and the heavy complement): the inventory every check run must split exactly once.
SHARD_NAMES = ("core", "daemon", "cli", "heavy")

# How long one scenario lets the script + its fake run before the scenario
# fails instead of hanging CI; a scenario finishes well under a second.
SCRIPT_TIMEOUT_SECONDS = 120

# A test function of a Rust test module, as the source-reading scenarios find it.
TEST_FUNCTION = re.compile(r"^\s*(?:pub\s+)?(?:async\s+)?fn\s+([a-z0-9_]+)\s*\(")


def shard_expressions(fast):
    """The four shard selections, composed from the repository's own decisions.

    Not a copy of the script's code, but of its documented composition: the
    fast filter from `.config/nextest.toml` bounds the per-package shards, and
    the fast complement is heavy. `filters()` must keep producing
    exactly these strings.
    """
    daemon = ("package(=pohunek-daemon) or package(=pohunek-session-worker) "
              "or package(=pohunek-client)")
    cli = "package(=pohunek-cli) or package(=pohunek-cli-daemon-tests)"
    return {
        "daemon": f"({fast}) and ({daemon})",
        "cli": f"({fast}) and ({cli})",
        "core": f"({fast}) and (not (({daemon}) or ({cli})))",
        "heavy": f"not ({fast})",
    }


FAKE_NEXTEST = '''#!/usr/bin/env python3
"""A private cargo/nextest stand-in for the test-partitions scenarios.

It records every invocation it sees and answers a `nextest list` from the
fixture inventory ($PARTITIONS_FIXTURE, written by the scenario). It writes
nothing else, so an `--archive-file` run extracts nothing into any checkout
and only the fixture decides what the script's coverage guard observes.

Which fixture tests a filter selects is the fixture's business; the fake only
recognizes which shard a selection denotes, judged from the markers the
script's composition leaves in the expression itself, so a future edit that
breaks the composition makes the fake report the wrong shard and the check
fail loudly instead of passing on a shape the fixture agrees with anyway.

A test selection's filterset ($PARTITIONS_FILTERSET) narrows a shard as
`(shard) and (filterset)`; on its own it lists the whole selection. Either
way only the fixture tests marked `selected` match.

A run of `(shard) and (package(=NAME))`, as `audit-sparse` composes it, runs
that package's non-ignored fixture tests of the shard in the working tree
and writes the profile's JUnit report. A test with `reads` fails when that
file is absent, and a test with `binary_dir` is not run at all when that
directory is absent, as nextest skips the binary of a package it cannot find.
"""

import hashlib
import json
import os
from pathlib import Path
import sys


def part_member(binary_id, name, partition):
    """Whether a fixture test belongs to the `--partition hash:K/N` part.

    The deterministic slice stands in for nextest's own hash partition:
    every test lands in exactly one of the N parts, so the union of the
    parts is the whole list. `$PARTITIONS_DROP_PART_TEST` names a test the
    part lists omit, for the union-proof failure case.
    """
    kind, fraction = partition.split(":", 1)
    if kind != "hash":
        raise SystemExit("fake nextest: unexpected partition " + repr(partition))
    index_text, total_text = fraction.split("/")
    index, total = int(index_text), int(total_text)
    if os.environ.get("PARTITIONS_DROP_PART_TEST") == name:
        return False
    digest = hashlib.sha256(f"{binary_id}::{name}".encode()).digest()
    return int.from_bytes(digest[:8], "big") % total == index - 1


def shard_of(expression, fast):
    """The shard the filter expression denotes, or exit non-zero.

    The expression must be the fast filter with the wrap the script composes
    it in: `(fast) and (owner)` for the owned shards, `not ((owners))` for
    core, and the fast complement `not (fast)` for heavy.
    """
    if expression == f"not ({fast})":
        return "heavy"
    if expression.startswith("(not ("):
        # An owned shard composes `(fast) and (owner)`, and a fast filter
        # starting with `not (` makes that expression start `(not (` too.
        rest = expression.removeprefix(f"({fast}) and (")
        if rest.startswith("not ((package(=pohunek-daemon"):
            return "core"
    else:
        rest = expression.removeprefix(f"({fast}) and (")
    for name in ("daemon", "cli"):
        if rest.startswith(f"package(=pohunek-{name}"):
            return name
    raise SystemExit(
        "fake nextest: unrecognized filter expression " + repr(expression))


def macos_member(kind, scope, test):
    """Whether a fixture test of the macOS set belongs to the selection `kind`.

    `scope` restricts the selection to the lane packages (`lane`) or to all of
    them (`all`), as the script's scope set does.
    """
    if not test.get("macos", False):
        return False
    if scope == "lane" and test.get("set") != "lane" and not test.get("lane_too", False):
        return False
    if kind == "universe":
        return True
    if kind == "lane":
        return test.get("set") == "lane" or test.get("lane_too", False)
    if kind == "tier":
        return test.get("set") == "tier"
    if kind == "linux-only":
        return test.get("linux_only", False)
    return kind in test.get("buckets", [])


def package_of(binary_id):
    """The package of a fixture binary id `<package>-<hash>`."""
    return binary_id.rsplit("-", 1)[0]


def audit_run(argv, expression):
    """Runs an `audit-sparse` package run; returns its exit status, 0 when it
    passes, or None when `expression` is not one."""
    marker = ") and (package(="
    if not expression.startswith("(") or marker not in expression or not expression.endswith("))"):
        return None
    shard_expression, package = expression[1:-2].rsplit(marker, 1)
    if not package.replace("-", "").replace("_", "").isalnum():
        return None
    try:
        shard = shard_of(shard_expression, os.environ["PARTITIONS_FAST"])
    except SystemExit:
        return None
    profile = argv[argv.index("--profile") + 1]
    fixture = json.loads(Path(os.environ["PARTITIONS_FIXTURE"]).read_text())
    cases, failed = [], False
    for entry in fixture["binaries"]:
        if package_of(entry["id"]) != package:
            continue
        for name, test in entry["tests"].items():
            if shard not in test["matches"] or test.get("ignored", False):
                continue
            if "binary_dir" in test and not Path(test["binary_dir"]).is_dir():
                continue
            missing = "reads" in test and not Path(test["reads"]).is_file()
            failed = failed or missing
            failure = '<failure message="file not found"/>' if missing else ""
            cases.append(f'<testcase classname="{entry["id"]}" name="{name}">{failure}</testcase>')
    report = Path("target") / "nextest" / profile / "junit.xml"
    report.parent.mkdir(parents=True, exist_ok=True)
    report.write_text(
        f'<testsuites><testsuite name="{package}">{"".join(cases)}</testsuite></testsuites>'
    )
    return 100 if failed else 0


def main():
    argv = sys.argv[1:]
    if argv[:2] not in (["nextest", "list"], ["nextest", "run"]):
        raise SystemExit("fake nextest: unexpected invocation " + repr(sys.argv))
    with open(os.environ["PARTITIONS_LOG"], "a") as log:
        stale_report = os.environ.get("PARTITIONS_STALE_REPORT")
        log.write(json.dumps({
            "name": Path(sys.argv[0]).name,
            "pid": os.getpid(),
            "argv": argv,
            "stale_report_exists": Path(stale_report).exists() if stale_report else None,
            "tmpdir": os.environ.get("TMPDIR"),
            "tmpdir_mode": Path(os.environ["TMPDIR"]).stat().st_mode & 0o777
                if argv[1] == "run" and os.environ.get("TMPDIR") else None,
        }) + "\\n")
    if "--archive-file" in argv and os.environ.get("PARTITIONS_FAIL_EXTRACT"):
        raise SystemExit("fake nextest: the archive failed to extract")
    if "--extract-to" in argv:
        # An extraction leaves the metadata files a later call reads; they
        # carry the archive's bytes, so two archives never extract alike.
        archive = Path(argv[argv.index("--archive-file") + 1]).read_bytes().decode("latin-1")
        target = Path(argv[argv.index("--extract-to") + 1]) / "target"
        store = target / "nextest"
        store.mkdir(parents=True, exist_ok=True)
        (target / "debug" / "deps").mkdir(parents=True, exist_ok=True)
        for name in ("pohunek-sessiond", "pohunek-test-reaper", "deps/test-binary"):
            (target / "debug" / name).write_text("binary " + name + " of " + archive)
        (store / "cargo-metadata.json").write_text(json.dumps({"archive": archive}))
        (store / "binaries-metadata.json").write_text(json.dumps({
            "archive": archive,
            "rust-build-meta": {
                "target-directory": "/built/elsewhere/target",
                "base-output-directories": ["debug"],
                "non-test-binaries": {"pkg": [{"name": "pohunek-sessiond", "path": "debug/pohunek-sessiond"}]},
            },
            "rust-binaries": {"test-binary": {"binary-path": "debug/deps/test-binary"}},
        }))
    for option in ("--binaries-metadata", "--cargo-metadata"):
        if option in argv and not Path(argv[argv.index(option) + 1]).is_file():
            raise SystemExit("fake nextest: no extracted metadata at " + argv[argv.index(option) + 1])
    if argv[1] != "list":
        if os.environ.get("PARTITIONS_LOCKED_TREE"):
            locked = Path(os.environ["TMPDIR"]) / "locked" / "inside"
            locked.mkdir(parents=True)
            (locked / "artifact").write_text("build output")
            locked.chmod(0)
            locked.parent.chmod(0)
        if pid_file := os.environ.get("PARTITIONS_SPAWN_WORKER_PID_FILE"):
            import subprocess

            base = Path(os.environ["TMPDIR"])
            worker_dir = base / os.environ.get("PARTITIONS_WORKER_SUBDIR", "")
            worker_dir.mkdir(exist_ok=True)
            executable = worker_dir / "pohunek-sessiond"
            deleted_executable = bool(os.environ.get("PARTITIONS_DELETED_WORKER_EXE"))
            weird_stat_name = bool(os.environ.get("PARTITIONS_WEIRD_STAT_NAME"))
            if weird_stat_name:
                worker_code = (
                    "import ctypes, os, subprocess; "
                    "ctypes.CDLL(None).prctl(15, b'we ird) name', 0, 0, 0); "
                    "child = subprocess.Popen(['/bin/sleep', '30']); "
                    "print(os.getpid(), child.pid, flush=True); child.wait()"
                )
                worker_args = ["pohunek-sessiond", "-c", worker_code]
                worker_binary = sys.executable
            elif deleted_executable:
                import shutil
                shutil.copyfile("/bin/sh", executable)
                executable.chmod(0o755)
                worker_args = ["renamed", "-c", "sleep 30 & echo $$ $!; wait"]
                worker_binary = str(executable)
            else:
                executable.symlink_to("/bin/sh")
                worker_args = [str(executable), "-c", "sleep 30 & echo $$ $!; wait"]
                worker_binary = str(executable)
            if not os.environ.get("PARTITIONS_WORKER_NO_SOCKET"):
                worker_args.extend([
                    "--daemon-socket-path", str(worker_dir / "d.sock"),
                ])
            worker = subprocess.Popen(
                worker_args,
                executable=worker_binary,
                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                start_new_session=True,
            )
            ready = worker.stdout.readline().strip().split()
            if len(ready) != 2 or int(ready[0]) != worker.pid:
                raise SystemExit("fake nextest: worker did not become ready")
            worker.stdout.close()
            if deleted_executable:
                executable.unlink()
            pid_record = Path(pid_file)
            temporary = pid_record.with_suffix(".tmp")
            record = {
                "worker": worker.pid, "workload": int(ready[1]),
            }
            if deleted_executable:
                record["argv0"] = os.fsdecode(
                    Path(f"/proc/{worker.pid}/cmdline").read_bytes().split(b"\\0")[0]
                )
                record["executable"] = os.readlink(f"/proc/{worker.pid}/exe")
            if weird_stat_name:
                record["stat"] = Path(f"/proc/{worker.pid}/stat").read_text()
            temporary.write_text(json.dumps(record))
            os.replace(temporary, pid_record)
        expression = argv[argv.index("-E") + 1] if "-E" in argv else ""
        if audited := audit_run(argv, expression):
            raise SystemExit(audited)
        if status := os.environ.get("PARTITIONS_FAKE_RUN_STATUS"):
            raise SystemExit(int(status))
        if os.environ.get("PARTITIONS_HOLD_RUN"):
            import signal
            signal.pause()
        return

    fixture = json.loads(Path(os.environ["PARTITIONS_FIXTURE"]).read_text())
    if os.environ.get("PARTITIONS_FAIL_EXTRACT") and "--archive-file" in argv:
        raise SystemExit("fake nextest: the archive failed to extract")
    expression = argv[argv.index("-E") + 1] if "-E" in argv else None
    macos_expressions = fixture.get("macos_expressions", {})
    if expression in macos_expressions:
        mode = argv[argv.index("--run-ignored") + 1] if "--run-ignored" in argv else "default"
        partition = argv[argv.index("--partition") + 1] if "--partition" in argv else None
        kind, scope = macos_expressions[expression]
        suites = {}
        for entry in fixture["binaries"]:
            cases = {}
            for name, test in entry["tests"].items():
                in_set = macos_member(kind, scope, test)
                ignored = bool(test.get("ignored", False))
                wanted = mode == "all" or (mode == "only") == ignored
                status = "matches" if in_set and wanted else "mismatch"
                if status == "matches" and partition is not None:
                    status = "matches" if part_member(entry["id"], name, partition) else "mismatch"
                cases[name] = {
                    "ignored": ignored,
                    "filter-match": {"status": status},
                }
            suites[entry["id"]] = {"testcases": cases}
        print(json.dumps({"rust-suites": suites}))
        return
    fast = os.environ["PARTITIONS_FAST"]
    run_ignored = argv[argv.index("--run-ignored") + 1] if "--run-ignored" in argv else "default"
    partition = argv[argv.index("--partition") + 1] if "--partition" in argv else None
    filterset = os.environ.get("PARTITIONS_FILTERSET")
    narrowed = False
    if expression is not None and filterset:
        suffix = f") and ({filterset})"
        if expression == filterset:
            expression, narrowed = None, True
        elif expression.startswith("(") and expression.endswith(suffix):
            expression, narrowed = expression[1:-len(suffix)], True
    selected = None if expression is None else shard_of(expression, fast)
    suites = {}
    for entry in fixture["binaries"]:
        cases = {}
        for name, test in entry["tests"].items():
            ignored = bool(test.get("ignored", False))
            if run_ignored != "all" and (run_ignored == "only") != ignored:
                status = "mismatch"
            elif narrowed and not test.get("selected", False):
                status = "mismatch"
            elif selected is None:
                status = "matches" if test.get("listed", True) else "mismatch"
            elif selected in test["matches"]:
                status = "matches"
            else:
                status = "mismatch"
            if status == "matches" and partition is not None:
                status = "matches" if part_member(entry["id"], name, partition) else "mismatch"
            cases[name] = {
                "ignored": bool(test.get("ignored", False)),
                "filter-match": {"status": status},
            }
        suites[entry["id"]] = {"package-name": package_of(entry["id"]), "testcases": cases}
    print(json.dumps({"rust-suites": suites}))


main()
'''


def nextest_inventory():
    """A fixture inventory where each test matches exactly one shard.

    Recorded per test as the shards whose filter matches it. The names mirror
    the repository's package split: fast daemon tests belong to the daemon
    shard, their compiled companions without the fast filter to the heavy
    complement (which keeps ignored tests), and the remaining fast tests to
    their own shards.
    """
    return [
        {"id": "pohunek-daemon-111111", "tests": {
            "store::migrate": {"matches": ["daemon"], "ignored": False},
            "reconcile::worker_leak": {"matches": ["heavy"], "ignored": False},
            "upgrade_preflight::refuse": {"matches": ["heavy"], "ignored": True},
        }},
        {"id": "pohunek-cli-333333", "tests": {
            "service::upgrade": {"matches": ["cli"], "ignored": False},
        }},
        {"id": "pohunek-knowledge-444444", "tests": {
            "bundle::materialize": {"matches": ["core"], "ignored": False},
            "source_map::drift": {"matches": ["heavy"], "ignored": False},
        }},
    ]


class ScriptScenario(unittest.TestCase):
    """Runs scripts/test-partitions as a program, with cargo/nextest faked.

    The script runs from a private checkout: its own file, copied
    byte-identical, with the repository's nextest.toml beside it, so whatever
    the script writes (its ROOT) stays in the fixture and a later scenario can
    also exercise the run mode safely. The private bin directory holds both
    `cargo` and `cargo-nextest`, the script's PATH lookup finds the fake
    either way, and the recorded invocations say which one it picked.
    """

    timeout_seconds = SCRIPT_TIMEOUT_SECONDS

    def setUp(self):
        root = tempfile.TemporaryDirectory(prefix="pohunek-partitions-")
        # The fixture root must live for the whole test: creating it inside a
        # `with` block removes it before the script runs, and the script's
        # own mkdir(parents=True) would then recreate an unmanaged root.
        self.addCleanup(root.cleanup)
        self.root = Path(root.name).resolve()
        self.script = self.root / "scripts" / "test-partitions"
        self.script.parent.mkdir(parents=True)
        # The actual CLI, byte-identical to the checkout's own file.
        self.script.write_bytes(SCRIPT.read_bytes())
        self.assertEqual(self.script.read_bytes(), SCRIPT.read_bytes())
        self.config = self.root / ".config" / "nextest.toml"
        self.config.parent.mkdir(parents=True)
        shutil.copyfile(REPO_ROOT / ".config" / "nextest.toml", self.config)
        self.bin = self.root / "bin"
        self.calls_log = self.root / "nextest-calls.jsonl"
        self.inventory = self.root / "inventory.json"
        self.bin.mkdir()
        for name in ("cargo", "cargo-nextest"):
            fake = self.bin / name
            fake.write_text(FAKE_NEXTEST, encoding="utf-8")
            fake.chmod(0o755)
        self.set_inventory([])

    def set_inventory(self, binaries):
        self.inventory.write_text(json.dumps({"binaries": binaries}))

    def set_macos_inventory(self, binaries):
        self.inventory.write_text(json.dumps({
            "binaries": binaries, "macos_expressions": MACOS_EXPRESSIONS,
        }))

    def script_environment(self, extra_env=None):
        environment = {**os.environ}
        for name in (
            "PARTITIONS_SPAWN_WORKER_PID_FILE",
            "PARTITIONS_WORKER_SUBDIR",
            "PARTITIONS_WORKER_NO_SOCKET",
            "PARTITIONS_DELETED_WORKER_EXE",
            "PARTITIONS_WEIRD_STAT_NAME",
            "PARTITIONS_FAKE_RUN_STATUS",
            "PARTITIONS_HOLD_RUN",
            "PARTITIONS_LOCKED_TREE",
            "PARTITIONS_FILTERSET",
            "PARTITIONS_DROP_PART_TEST",
            "PARTITIONS_FAIL_EXTRACT",
        ):
            environment.pop(name, None)
        environment.update(extra_env or {})
        # Our bin first: `which cargo-nextest` and every bare `cargo` lookup
        # find the fake, while the rest of PATH still resolves python3 for the
        # fake's shebang.
        environment["PATH"] = os.pathsep.join(
            (str(self.bin), environment.get("PATH", "")))
        environment["PARTITIONS_LOG"] = str(self.calls_log)
        environment["PARTITIONS_FIXTURE"] = str(self.inventory)
        # The fast filter the fake must strip from the shard expressions.
        environment["PARTITIONS_FAST"] = self.config_fast_filter()
        return environment

    def run_script(self, *arguments, extra_env=None):
        command = [sys.executable, str(self.script), *arguments]
        process = subprocess.Popen(
            command, cwd=self.root, env=self.script_environment(extra_env), text=True,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            start_new_session=True,
        )
        try:
            stdout, stderr = process.communicate(timeout=self.timeout_seconds)
        except subprocess.TimeoutExpired:
            # The CLI can have a fake nextest child. Kill the whole private
            # process group before reaping it, so a hung child cannot leak.
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            _, stderr = process.communicate()
            self.fail(
                f"the script did not finish within {self.timeout_seconds} s: "
                f"{stderr[-500:]}")
        return subprocess.CompletedProcess(command, process.returncode, stdout, stderr)

    def nextest_calls(self):
        if not self.calls_log.exists():
            return []
        return [json.loads(line) for line in self.calls_log.read_text().splitlines()]

    def config_fast_filter(self):
        """The fixture checkout's nextest.toml is what the script reads."""
        with self.config.open("rb") as config:
            return tomllib.load(config)["profile"]["fast"]["default-filter"]


class CheckActionTests(ScriptScenario):
    """`check` verifies the whole partition through nextest itself."""

    def test_a_covering_partition_is_reported_test_by_test(self):
        # The numbers pin the ignored case: heavy's three include the one
        # ignored fixture test, and the six are only exact with it.
        self.set_inventory(nextest_inventory())
        result = self.run_script("check")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("core: 1 tests", result.stdout)
        self.assertIn("daemon: 1 tests", result.stdout)
        self.assertIn("cli: 1 tests", result.stdout)
        self.assertIn("heavy: 3 tests", result.stdout)
        self.assertIn(
            "Coverage OK: 6 tests selected exactly once (including ignored tests)",
            result.stdout,
        )

    def test_the_build_mode_asks_nextest_for_the_compiled_workspace(self):
        self.set_inventory(nextest_inventory())
        self.assertEqual(self.run_script("check").returncode, 0)
        calls = self.nextest_calls()
        # Without an archive the script asks for the workspace build: the full
        # inventory plus one list per shard.
        self.assertEqual([call["name"] for call in calls], ["cargo"] * 5)
        argvs = [call["argv"] for call in calls]
        first, rest = argvs[0], argvs[1:]
        self.assertEqual(first[:4], ["nextest", "list", "--profile", "ci"])
        self.assertIn("--workspace", first)
        self.assertIn("--all-features", first)
        self.assertNotIn("-E", first)
        for argv in rest:
            self.assertIn("--workspace", argv)
            self.assertIn("--all-features", argv)
            self.assertIn("-E", argv)
        # Every list, base inventory or shard selection, runs with nextest's
        # ignored tests included: the coverage check counts them.
        for argv in argvs:
            self.assertEqual(argv[argv.index("--run-ignored") + 1], "all")
            self.assertEqual(argv[argv.index("--message-format") + 1], "json")
        self.assertEqual(len({argv[argv.index("-E") + 1] for argv in rest}), 4)

    def test_a_test_two_shards_match_is_rejected_as_an_overlap(self):
        # A nextest whose daemon filter also swallowed a cli test: the guard
        # must catch selections that stop partitioning.
        inventory = nextest_inventory()
        inventory[1]["tests"]["service::upgrade"]["matches"] = ["cli", "daemon"]
        self.set_inventory(inventory)
        result = self.run_script("check")
        self.assertEqual(result.returncode, 1)
        self.assertIn("partition coverage failed", result.stderr)
        self.assertIn("overlap=", result.stderr)
        self.assertIn("service::upgrade", result.stderr)

    def test_a_test_no_shard_matches_is_reported_missing(self):
        inventory = nextest_inventory()
        inventory[2]["tests"]["source_map::drift"]["matches"] = []
        self.set_inventory(inventory)
        result = self.run_script("check")
        self.assertEqual(result.returncode, 1)
        self.assertIn("partition coverage failed", result.stderr)
        self.assertIn("missing=", result.stderr)
        self.assertIn("source_map::drift", result.stderr)

    def test_a_selection_outside_the_inventory_is_rejected_as_extra(self):
        # A nextest whose shard selection reports a test its full inventory
        # omitted: the guard must refuse the inconsistent inventory.
        inventory = nextest_inventory()
        inventory[2]["tests"]["source_map::drift"] = {
            "matches": ["heavy"], "ignored": False, "listed": False,
        }
        self.set_inventory(inventory)
        result = self.run_script("check")
        self.assertEqual(result.returncode, 1)
        self.assertIn("partition coverage failed", result.stderr)
        self.assertIn("extra=", result.stderr)
        self.assertIn("source_map::drift", result.stderr)

    def test_an_empty_shard_selection_is_rejected(self):
        # A fast-filter edit that cut the daemon shard's whole selection.
        inventory = nextest_inventory()
        inventory[0]["tests"]["store::migrate"]["matches"] = ["heavy"]
        self.set_inventory(inventory)
        result = self.run_script("check")
        self.assertEqual(result.returncode, 1)
        self.assertIn("partition coverage failed", result.stderr)
        self.assertIn("empty=['daemon']", result.stderr)

    def test_an_empty_workspace_inventory_is_rejected(self):
        # The default fixture: a nextest that lists no compiled test at all.
        result = self.run_script("check")
        self.assertEqual(result.returncode, 1)
        self.assertIn("empty workspace test inventory", result.stderr)
        self.assertEqual(len(self.nextest_calls()), 5)


class ArchiveActionTests(ScriptScenario):
    """The archive keeps CI's shared-build rules: extract once, never build."""

    def setUp(self):
        super().setUp()
        self.archive = self.root / "built-elsewhere.tar.zst"
        self.archive.write_bytes(b"cargo nextest archive built at another path")

    def test_check_extracts_once_and_lists_without_building(self):
        self.set_inventory(nextest_inventory())
        result = self.run_script("check", "--archive-file", str(self.archive))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(
            "Coverage OK: 6 tests selected exactly once (including ignored tests)",
            result.stdout,
        )
        calls = self.nextest_calls()
        # One extraction for the whole check, then only the extracted state's
        # metadata: no `cargo` run, no workspace or feature selection.
        self.assertEqual([call["name"] for call in calls], ["cargo-nextest"] * 5)
        argvs = [call["argv"] for call in calls]
        first, rest = argvs[0], argvs[1:]
        self.assertEqual(first[:4], ["nextest", "list", "--profile", "ci"])
        self.assertEqual(first[first.index("--archive-file") + 1], str(self.archive))
        self.assertIn("--extract-overwrite", first)
        self.assertEqual(first[first.index("--extract-to") + 1], str(self.root))
        self.assertEqual(first[first.index("--workspace-remap") + 1], str(self.root))
        self.assertNotIn("--binaries-metadata", first)
        self.assertEqual(["--extract-to" in argv for argv in argvs].count(True), 1)
        store = self.root / "target" / "nextest"
        for argv in rest:
            self.assertEqual(
                argv[argv.index("--binaries-metadata") + 1],
                str(store / "binaries-metadata.json"))
            self.assertEqual(
                argv[argv.index("--cargo-metadata") + 1],
                str(store / "cargo-metadata.json"))
            self.assertEqual(argv[argv.index("--workspace-remap") + 1], str(self.root))
            self.assertEqual(argv[argv.index("--target-dir-remap") + 1], str(store.parent))
            self.assertNotIn("--archive-file", argv)
            self.assertNotIn("--extract-to", argv)
            self.assertIn("-E", argv)
        self.assertEqual(len({argv[argv.index("-E") + 1] for argv in rest}), 4)

    def test_the_archive_mode_still_fails_an_overlapping_partition(self):
        inventory = nextest_inventory()
        inventory[1]["tests"]["service::upgrade"]["matches"] = ["cli", "daemon"]
        self.set_inventory(inventory)
        result = self.run_script("check", "--archive-file", str(self.archive))
        self.assertEqual(result.returncode, 1)
        self.assertIn("partition coverage failed", result.stderr)
        self.assertIn("overlap=", result.stderr)
        self.assertEqual(len(self.nextest_calls()), 5)

    def test_a_missing_archive_is_refused_without_calling_nextest(self):
        result = self.run_script(
            "check", "--archive-file", str(self.root / "absent.tar.zst"))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("nextest archive not found", result.stderr)
        self.assertEqual(self.nextest_calls(), [])


class SharedExtractionTests(ScriptScenario):
    """Separate invocations on one checkout extract one archive once.

    CI proves the partition (`check --parts`) and then runs the heavy part in
    another process; the second reuses the first's extraction only while a
    provenance record proves it came from that very archive.
    """

    def setUp(self):
        super().setUp()
        self.archive = self.root / "built-elsewhere.tar.zst"
        self.archive.write_bytes(b"cargo nextest archive built at another path")
        self.set_inventory(nextest_inventory())
        self.provenance = self.root / "target" / "nextest" / "extraction-provenance.json"

    def check_parts(self, extra_env=None):
        return self.run_script(
            "check", "--archive-file", str(self.archive), "--parts", "3",
            extra_env=extra_env)

    def run_heavy(self, extra_env=None):
        return self.run_script(
            "run", "heavy", "--archive-file", str(self.archive), "--part", "1/3",
            extra_env=extra_env)

    def extractions(self):
        return [call for call in self.nextest_calls() if "--extract-to" in call["argv"]]

    def test_check_then_run_extracts_once_and_the_run_uses_the_extracted_metadata(self):
        self.assertEqual(self.check_parts().returncode, 0)
        result = self.run_heavy()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("reusing the extraction of this archive", result.stderr)
        self.assertEqual(len(self.extractions()), 1)
        run = self.nextest_calls()[-1]["argv"]
        self.assertEqual(run[1], "run")
        self.assertNotIn("--archive-file", run)
        store = self.root / "target" / "nextest"
        self.assertEqual(
            run[run.index("--binaries-metadata") + 1], str(store / "binaries-metadata.json"))
        self.assertEqual(run[run.index("--partition") + 1], "hash:1/3")

    def test_a_different_archive_is_extracted_again(self):
        self.assertEqual(self.check_parts().returncode, 0)
        self.archive.write_bytes(b"another archive at the same path")
        self.assertEqual(self.check_parts().returncode, 0)
        self.assertEqual(len(self.extractions()), 2)
        record = json.loads(self.provenance.read_text())
        self.assertEqual(record["archive_sha256"], hashlib.sha256(self.archive.read_bytes()).hexdigest())

    def test_changed_extracted_metadata_is_extracted_again(self):
        self.assertEqual(self.check_parts().returncode, 0)
        (self.root / "target" / "nextest" / "binaries-metadata.json").write_text("{}")
        self.assertEqual(self.run_heavy().returncode, 0)
        self.assertEqual(len(self.extractions()), 2)

    def test_a_missing_or_unreadable_record_is_extracted_again(self):
        self.assertEqual(self.check_parts().returncode, 0)
        def altered(**changes):
            # A complete record with one field changed: only that field can refuse it.
            def write():
                self.provenance.write_text(json.dumps({**json.loads(self.provenance.read_text()), **changes}))
            return write

        for name, damage in (
            ("not json", lambda: self.provenance.write_text("not json")),
            ("missing keys", lambda: self.provenance.write_text(json.dumps({"version": 1}))),
            ("another root", altered(root=str(self.root / "elsewhere"))),
            ("another version", altered(version=0)),
            ("no binaries", altered(binaries={})),
            ("another archive digest", altered(archive_sha256="0" * 64)),
            ("removed", lambda: self.provenance.unlink()),
        ):
            with self.subTest(damage=name):
                if name != "removed" and not self.provenance.exists():
                    self.assertEqual(self.check_parts().returncode, 0)
                damage()
                before = len(self.extractions())
                self.assertEqual(self.check_parts().returncode, 0)
                self.assertEqual(len(self.extractions()), before + 1)

    def test_a_rewritten_extracted_binary_is_extracted_again(self):
        # A cargo build between two invocations rewrites the binaries the
        # extraction wrote: a test binary, a non-test one, and an include file
        # that only the output directory listing names.
        debug = self.root / "target" / "debug"
        for name in ("deps/test-binary", "pohunek-sessiond", "pohunek-test-reaper"):
            with self.subTest(binary=name):
                self.assertEqual(self.check_parts().returncode, 0)
                before = len(self.extractions())
                (debug / name).write_text("rebuilt by cargo")
                self.assertEqual(self.check_parts().returncode, 0)
                self.assertEqual(len(self.extractions()), before + 1)
                self.assertNotEqual((debug / name).read_text(), "rebuilt by cargo")

    def test_a_same_size_rewrite_that_restores_the_mtime_is_extracted_again(self):
        # The ctime moves on any write and cannot be set back from user space.
        binary = self.root / "target" / "debug" / "deps" / "test-binary"
        self.assertEqual(self.check_parts().returncode, 0)
        original = binary.read_bytes()
        status = binary.stat()
        binary.write_bytes(b"x" * len(original))
        os.utime(binary, ns=(status.st_atime_ns, status.st_mtime_ns))
        self.assertEqual(binary.stat().st_size, status.st_size)
        self.assertEqual(binary.stat().st_mtime_ns, status.st_mtime_ns)
        self.assertEqual(self.check_parts().returncode, 0)
        self.assertEqual(len(self.extractions()), 2)

    def test_a_removed_extracted_binary_is_extracted_again(self):
        self.assertEqual(self.check_parts().returncode, 0)
        (self.root / "target" / "debug" / "pohunek-test-reaper").unlink()
        self.assertEqual(self.check_parts().returncode, 0)
        self.assertEqual(len(self.extractions()), 2)

    def test_an_untouched_extraction_is_reused_across_many_invocations(self):
        for _ in range(3):
            self.assertEqual(self.check_parts().returncode, 0)
        self.assertEqual(len(self.extractions()), 1)

    def test_a_completed_run_records_the_extraction_for_the_next_shard(self):
        # The one fast job runs its selected shards in sequence (#2755): the
        # first run extracts the archive and records it, so the next shard
        # reuses the extraction instead of extracting it again.
        first = self.run_script("run", "core", "--archive-file", str(self.archive))
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertTrue(self.provenance.exists())
        second = self.run_script("run", "cli", "--archive-file", str(self.archive))
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertIn("reusing the extraction of this archive", second.stderr)
        self.assertEqual(len(self.extractions()), 1)
        run = self.nextest_calls()[-1]["argv"]
        self.assertEqual(run[1], "run")
        self.assertNotIn("--archive-file", run)

    def test_a_failed_run_leaves_no_record_for_the_next_shard(self):
        # A run that did not complete proves nothing about the extraction.
        result = self.run_script(
            "run", "core", "--archive-file", str(self.archive),
            extra_env={"PARTITIONS_FAKE_RUN_STATUS": "100"})
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.provenance.exists())

    def test_a_failed_extraction_leaves_nothing_to_reuse(self):
        self.assertEqual(self.check_parts().returncode, 0)
        self.archive.write_bytes(b"a corrupt archive")
        self.assertNotEqual(self.check_parts({"PARTITIONS_FAIL_EXTRACT": "1"}).returncode, 0)
        self.assertFalse(self.provenance.exists())
        self.assertEqual(self.run_heavy().returncode, 0)
        self.assertEqual(len(self.extractions()), 3)

    def test_a_failed_proof_runs_no_test_and_the_extraction_stays_valid(self):
        result = self.check_parts({"PARTITIONS_DROP_PART_TEST": "source_map::drift"})
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(all(call["argv"][1] == "list" for call in self.nextest_calls()))
        self.assertEqual(self.run_heavy().returncode, 0)
        self.assertEqual(len(self.extractions()), 1)

    def test_a_leaked_worker_after_a_reused_extraction_fails_and_is_reaped(self):
        self.assertEqual(self.check_parts().returncode, 0)
        pid_file = self.root / "worker.pid"
        result = self.run_heavy({"PARTITIONS_SPAWN_WORKER_PID_FILE": str(pid_file)})
        self.assertEqual(result.returncode, 1, result.stderr)
        pids = json.loads(pid_file.read_text())
        self.assertIn(f"leaked pohunek-sessiond worker: pid {pids['worker']}", result.stderr)
        wait_for(lambda: gone_or_zombie(pids["worker"]))
        self.assertEqual(len(self.extractions()), 1)


class PartActionTests(ScriptScenario):
    """`run heavy --part K/N` runs one part; `check --parts N` proves the parts.

    Every part runs its tests alone. The proof checks the whole partition and
    the N parts' union in its own process, which CI runs before the heavy
    job narrows its tree.
    """

    def setUp(self):
        super().setUp()
        self.archive = self.root / "built-elsewhere.tar.zst"
        self.archive.write_bytes(b"cargo nextest archive built at another path")
        self.set_inventory(nextest_inventory())

    def run_part(self, *arguments, extra_env=None):
        return self.run_script(
            "run", "heavy", "--archive-file", str(self.archive),
            *arguments, extra_env=extra_env)

    def check_parts(self, *arguments, extra_env=None):
        return self.run_script(
            "check", "--archive-file", str(self.archive), "--parts", "3",
            *arguments, extra_env=extra_env)

    def test_each_part_runs_only_its_partition_without_listing(self):
        for index in (1, 2, 3):
            with self.subTest(part=index):
                self.calls_log.unlink(missing_ok=True)
                result = self.run_part("--part", f"{index}/3")
                self.assertEqual(result.returncode, 0, result.stderr)
                calls = self.nextest_calls()
                # The part's single run is the only nextest call: the first
                # part extracts the archive, and the later parts on the same
                # checkout reuse that extraction.
                self.assertEqual(len(calls), 1)
                argv = calls[0]["argv"]
                self.assertEqual(argv[1], "run")
                self.assertEqual(argv[argv.index("--partition") + 1], f"hash:{index}/3")
                self.assertEqual("--extract-to" in argv, index == 1)
                self.assertNotIn("Coverage OK", result.stdout)

    def test_check_with_parts_proves_the_partition_and_the_part_union(self):
        result = self.check_parts()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(
            "Coverage OK: 6 tests selected exactly once (including ignored tests)",
            result.stdout)
        self.assertIn("heavy parts OK: 3 parts hold 3 tests exactly once", result.stdout)
        calls = self.nextest_calls()
        # The full partition (universe plus one list per shard) plus one
        # list per heavy part; the proof runs no test.
        self.assertEqual([call["argv"][1] for call in calls], ["list"] * 8)
        partitions = [
            call["argv"][call["argv"].index("--partition") + 1]
            for call in calls if "--partition" in call["argv"]
        ]
        self.assertEqual(partitions, ["hash:1/3", "hash:2/3", "hash:3/3"])
        extracts = [call for call in calls if "--extract-to" in call["argv"]]
        self.assertEqual(len(extracts), 1, "the proof extracts the archive once")
        self.assertIs(extracts[0], calls[0], "extraction happens on the first list")

    def test_a_part_union_that_loses_a_test_fails(self):
        result = self.check_parts(extra_env={"PARTITIONS_DROP_PART_TEST": "source_map::drift"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("heavy partition failed", result.stderr)
        self.assertIn("source_map::drift", result.stderr)
        self.assertIn("missing=", result.stderr)
        self.assertNotIn("heavy parts OK", result.stdout)
        self.assertTrue(self.nextest_calls(), "the proof lists before it fails")

    def test_a_corrupt_archive_fails_the_proof_on_its_first_list(self):
        result = self.check_parts(extra_env={"PARTITIONS_FAIL_EXTRACT": "1"})
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(len(self.nextest_calls()), 1,
                         "the first list already fails the extraction")

    def test_part_and_parts_reject_anything_but_their_action(self):
        archive = ["--archive-file", str(self.archive)]
        selection = self.root / "selection.json"
        selection.write_text(json.dumps({
            "schema_version": 1, "mode": "full", "script_tests": True,
            "filterset": None, "packages": [],
        }))
        # The same plan without the flag passes, so a refusal below is the flag's.
        self.assertEqual(
            self.run_script("plan", "--selection", str(selection)).returncode, 0)
        for arguments in (
            ("plan", "--selection", str(selection), "--parts", "3"),
            ("plan", "--selection", str(selection), "--part", "1/3"),
            ("run", "core", "--part", "1/3", *archive),
            ("run", "heavy", *archive, "--part", "bogus"),
            ("run", "heavy", *archive, "--part", "0/3"),
            ("run", "heavy", *archive, "--part", "4/3"),
            ("run", "heavy", *archive, "--part", "1/3", "--parts", "3"),
            ("check", "--part", "1/3", *archive),
            ("check", *archive, "--parts", "0"),
            ("check", *archive, "--parts", "three"),
        ):
            with self.subTest(arguments=arguments):
                result = self.run_script(*arguments)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertEqual(self.nextest_calls(), [])

    def test_run_heavy_without_a_part_runs_whole(self):
        result = self.run_script("run", "heavy", "--archive-file", str(self.archive))
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = self.nextest_calls()
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0]["argv"][1], "run")
        self.assertNotIn("--partition", calls[0]["argv"])


class EntrypointTests(ScriptScenario):
    """The script run as a program, as CI runs it."""

    def test_an_invalid_shard_or_action_fails(self):
        for arguments in (("run", "bogus"), ("bogus", "core"), ("run",), ()):
            with self.subTest(arguments=arguments):
                self.assertNotEqual(self.run_script(*arguments).returncode, 0)


def wait_for(condition, seconds=30):
    """Poll `condition` until it holds; fail the test after `seconds`."""
    deadline = time.monotonic() + seconds
    while not condition():
        if time.monotonic() > deadline:
            raise AssertionError("condition not reached before the deadline")
        time.sleep(0.01)


def gone_or_zombie(pid):
    """True once `pid` was reaped or is a zombie.

    One read, not exists-then-read: the process can be reaped between two
    calls, and reading the stat of an exiting process can also fail with ESRCH.
    """
    try:
        stat = Path(f"/proc/{pid}/stat").read_text()
    except (FileNotFoundError, ProcessLookupError):
        return True
    return ") Z " in stat


@unittest.skipUnless(sys.platform == "linux", "reads /proc and uses process groups")
class PlanActionTests(ScriptScenario):
    """`plan` turns a selection into the CI test jobs to start, without nextest."""

    def plan(self, selection):
        path = self.root / "selection.json"
        path.write_text(json.dumps({"schema_version": 1, **selection}))
        result = self.run_script("plan", "--selection", str(path))
        self.assertEqual(self.nextest_calls(), [])
        return result

    def assert_plan(self, selection, fast_shards, heavy, lane=True):
        result = self.plan(selection)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout,
            f"fast_shards={json.dumps(fast_shards)}\nheavy={str(heavy).lower()}\n"
            f"lane={str(lane).lower()}\n",
        )

    def packages(self, *names, script_tests=False):
        return {
            "mode": "packages", "script_tests": script_tests,
            "filterset": " | ".join(f"package(={name})" for name in names),
            "packages": [{"name": name, "tests": "all"} for name in names],
        }

    def test_a_full_selection_runs_every_job(self):
        self.assert_plan({"mode": "full", "script_tests": True},
                         ["core", "daemon", "cli"], True)

    def test_each_selected_package_starts_the_shard_that_owns_it(self):
        self.assert_plan(self.packages("pohunek-session-worker", "pohunek-cli"),
                         ["daemon", "cli"], True)
        self.assert_plan(self.packages("pohunek-protocol"), ["core"], True)

    def test_the_script_regressions_start_no_fast_shard(self):
        # `script_tests` is the script-tests job's own flag: the fast-shard
        # plan stays about Rust tests, so a selection with no Rust test
        # starts no shard however `script_tests` reads.
        self.assert_plan({"mode": "none", "script_tests": True, "packages": []},
                         [], False)
        self.assert_plan(self.packages("pohunek-cli", script_tests=True),
                         ["cli"], True)

    def test_a_selection_of_nothing_starts_no_test_job(self):
        self.assert_plan({"mode": "none", "script_tests": False, "packages": []},
                         [], False)

    def lane(self, mode, *names):
        return {
            "mode": mode,
            "filterset": " | ".join(f"package(={name})" for name in names) or None,
            "packages": [{"name": name} for name in names],
        }

    def test_the_lane_runs_unless_its_part_selects_no_lane_package(self):
        cli = self.packages("pohunek-cli")
        # A selector without the lane part runs the whole lane.
        self.assert_plan(cli, ["cli"], True, lane=True)
        self.assert_plan({"mode": "none", "script_tests": False, "packages": []},
                         [], False, lane=True)
        self.assert_plan({**cli, "lane": self.lane("packages", "pohunek-cli")},
                         ["cli"], True, lane=True)
        self.assert_plan({**cli, "lane": self.lane("full")}, ["cli"], True, lane=True)
        self.assert_plan({**cli, "lane": self.lane("none")}, ["cli"], True, lane=False)
        knowledge = self.packages("pohunek-knowledge", "xtask")
        self.assert_plan({**knowledge, "lane": self.lane("packages", "xtask")},
                         ["core"], True, lane=False)
        # A full selection runs the whole lane whatever its lane part says.
        self.assert_plan({"mode": "full", "script_tests": True, "lane": self.lane("none")},
                         ["core", "daemon", "cli"], True, lane=True)

    def test_a_lane_part_the_plan_cannot_trust_fails(self):
        cli = self.packages("pohunek-cli")
        for lane in (
            "none",
            {"mode": "subset", "packages": []},
            {"mode": "packages", "filterset": None, "packages": [{"name": "pohunek-cli"}]},
            {"mode": "packages", "filterset": "package(=pohunek-cli)", "packages": []},
            {"mode": "none", "filterset": "package(=pohunek-cli)", "packages": []},
            {"mode": "none", "filterset": None, "packages": [{"name": "pohunek-cli"}]},
        ):
            with self.subTest(lane=lane):
                result = self.plan({**cli, "lane": lane})
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "")

    def test_a_selection_the_plan_cannot_trust_fails(self):
        for selection in (
            {"schema_version": 2, "mode": "full"},
            {"mode": "subset"},
            {"mode": "packages", "packages": []},
            {"mode": "packages", "filterset": "", "packages": [{"name": "pohunek-cli"}]},
            {"mode": "none", "packages": [{"name": "pohunek-cli"}]},
        ):
            with self.subTest(selection=selection):
                result = self.plan(selection)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "")

    def test_selection_is_refused_outside_plan_run_and_check(self):
        result = self.run_script("check-macos", "--archive-file", "a.tar.zst",
                                 "--selection", "selection.json")
        self.assertEqual(result.returncode, 2)
        self.assertIn("--selection applies to plan, run, check and run-macos only", result.stderr)
        result = self.run_script("run-macos-tier", "--archive-file", "a.tar.zst",
                                 "--selection", "selection.json")
        self.assertEqual(result.returncode, 2)
        self.assertIn("--selection applies to plan, run, check and run-macos only", result.stderr)


class SelectionActionTests(ScriptScenario):
    """`run` and `check` with `--selection` narrow the shards to a selection."""

    FILTERSET = "package(=pohunek-daemon) | (package(=pohunek-knowledge) and (binary(=bundle)))"
    PACKAGES = ("pohunek-daemon", "pohunek-knowledge")

    def setUp(self):
        super().setUp()
        self.archive = self.root / "built-elsewhere.tar.zst"
        self.archive.write_bytes(b"cargo nextest archive built at another path")

    def write_selection(self, mode, names=(), filterset=FILTERSET):
        path = self.root / "selection.json"
        path.write_text(json.dumps({
            "schema_version": 1, "mode": mode, "script_tests": False,
            "filterset": filterset if mode == "packages" else None,
            "packages": [{"name": name, "tests": "all"} for name in names],
        }))
        return str(path)

    def run_calls(self):
        return [call["argv"] for call in self.nextest_calls() if call["argv"][1] == "run"]

    def selected_inventory(self, selected):
        """The fixture inventory with the tests of `selected` marked selected."""
        binaries = nextest_inventory()
        for entry in binaries:
            for name, test in entry["tests"].items():
                test["selected"] = (entry["id"], name) in selected
        return binaries

    def test_check_with_parts_proves_the_whole_tree_before_the_narrowed_check(self):
        # The narrowed PR path: `check --parts N --selection` checks the whole
        # discovered list and proves the part union before the narrowed
        # check, so the first `Coverage OK` line is the unnarrowed one.
        selection = self.write_selection("packages", self.PACKAGES)
        self.set_inventory(self.selected_inventory({
            ("pohunek-daemon-111111", "store::migrate"),
            ("pohunek-daemon-111111", "reconcile::worker_leak"),
            ("pohunek-knowledge-444444", "bundle::materialize"),
        }))
        result = self.run_script(
            "check", "--archive-file", str(self.archive),
            "--parts", "3", "--selection", selection,
            extra_env={"PARTITIONS_FILTERSET": self.FILTERSET},
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        lines = result.stdout.splitlines()
        coverage = [line for line in lines if line.startswith("Coverage OK:")]
        self.assertEqual(coverage, [
            "Coverage OK: 6 tests selected exactly once (including ignored tests)",
            "Coverage OK: 3 tests selected exactly once (including ignored tests)",
        ])
        parts = lines.index("heavy parts OK: 3 parts hold 3 tests exactly once")
        self.assertLess(lines.index(coverage[0]), parts)
        self.assertLess(parts, lines.index(coverage[1]))
        calls = [call["argv"] for call in self.nextest_calls()]
        self.assertEqual({argv[1] for argv in calls}, {"list"}, "the proof runs no test")

        def expression(argv):
            return argv[argv.index("-E") + 1] if "-E" in argv else None

        narrowed = [
            index for index, argv in enumerate(calls)
            if expression(argv) is not None and self.FILTERSET in expression(argv)
        ]
        # The whole tree first: its universe (no filter), one list per shard
        # and one per heavy part, none of them carrying the selection; then
        # the narrowed universe and its shard lists.
        self.assertIsNone(expression(calls[0]), "the first list is the whole universe")
        self.assertEqual(narrowed, list(range(8, 8 + 1 + len(SHARD_NAMES))))
        self.assertEqual(len(calls), 8 + 1 + len(SHARD_NAMES))

    def test_a_shard_runs_only_the_selected_tests_and_passes_when_it_has_none(self):
        selection = self.write_selection("packages", ["pohunek-daemon", "pohunek-knowledge"])
        result = self.run_script("run", "heavy", "--selection", selection)
        self.assertEqual(result.returncode, 0, result.stderr)
        [argv] = self.run_calls()
        heavy = shard_expressions(self.config_fast_filter())["heavy"]
        self.assertEqual(argv[argv.index("-E") + 1], f"({heavy}) and ({self.FILTERSET})")
        self.assertEqual(argv[argv.index("--no-tests") + 1], "pass")
        self.assertEqual(argv[argv.index("--profile") + 1], "heavy")

    def test_a_full_selection_runs_the_whole_shard(self):
        result = self.run_script("run", "core", "--selection", self.write_selection("full"))
        self.assertEqual(result.returncode, 0, result.stderr)
        [argv] = self.run_calls()
        core = shard_expressions(self.config_fast_filter())["core"]
        self.assertEqual(argv[argv.index("-E") + 1], core)
        self.assertNotIn("--no-tests", argv)

    def test_a_selection_of_no_rust_test_runs_nothing(self):
        result = self.run_script("run", "core", "--selection", self.write_selection("none"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.nextest_calls(), [])
        self.assertIn("the selection runs no Rust test of core", result.stdout)

    def test_check_accepts_a_plan_whose_shards_hold_every_selected_test(self):
        self.set_inventory(self.selected_inventory({
            ("pohunek-daemon-111111", "store::migrate"),
            ("pohunek-daemon-111111", "reconcile::worker_leak"),
            ("pohunek-knowledge-444444", "bundle::materialize"),
        }))
        selection = self.write_selection("packages", ["pohunek-daemon", "pohunek-knowledge"])
        result = self.run_script(
            "check", "--selection", selection,
            extra_env={"PARTITIONS_FILTERSET": self.FILTERSET},
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("daemon: 1 tests", result.stdout)
        self.assertIn("cli: 0 tests", result.stdout)
        self.assertIn("Coverage OK: 3 tests selected exactly once", result.stdout)

    def test_check_fails_a_selected_test_in_a_shard_the_plan_does_not_start(self):
        # A pohunek-cli selection starts cli and heavy, never core.
        self.set_inventory(self.selected_inventory({
            ("pohunek-cli-333333", "service::upgrade"),
            ("pohunek-knowledge-444444", "bundle::materialize"),
        }))
        selection = self.write_selection("packages", ["pohunek-cli"])
        result = self.run_script(
            "check", "--selection", selection,
            extra_env={"PARTITIONS_FILTERSET": self.FILTERSET},
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("the plan does not start the shards ['core']", result.stderr)

    def test_a_selection_without_its_filterset_is_refused(self):
        selection = self.write_selection("packages", ["pohunek-daemon"], filterset="")
        for action in (("run", "core"), ("check",)):
            with self.subTest(action=action):
                result = self.run_script(*action, "--selection", selection)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("a packages selection has no filterset", result.stderr)
        self.assertEqual(self.nextest_calls(), [])


class WorkerRunActionTests(ScriptScenario):
    """The real run command owns a private base and reaps leaked workers."""

    def test_a_leaked_worker_fails_a_successful_run_and_is_reaped(self):
        pid_file = self.root / "worker.pid"
        result = self.run_script(
            "run", "core",
            extra_env={
                "PARTITIONS_SPAWN_WORKER_PID_FILE": str(pid_file),
                "PARTITIONS_WORKER_SUBDIR": "worker with spaces",
            },
        )
        self.assertEqual(result.returncode, 1, result.stderr)
        pids = json.loads(pid_file.read_text())
        pid = pids["worker"]
        self.assertIn(f"leaked pohunek-sessiond worker: pid {pid}", result.stderr)
        self.assertIn("the test run left pohunek-sessiond workers running", result.stderr)
        wait_for(lambda: gone_or_zombie(pid))
        wait_for(lambda: gone_or_zombie(pids["workload"]))
        call = self.nextest_calls()[-1]
        base = Path(call["tmpdir"])
        self.assertIn(str(base / "worker with spaces" / "d.sock"), result.stderr)
        self.assertLessEqual(len(str(base)), 9)
        self.assertEqual(call["tmpdir_mode"], 0o700)
        self.assertFalse(base.exists(), "the private run base is removed after cleanup")

    def test_a_deleted_worker_executable_is_found_by_its_proc_link(self):
        pid_file = self.root / "worker.pid"
        pids = None
        try:
            result = self.run_script(
                "run", "core", extra_env={
                    "PARTITIONS_SPAWN_WORKER_PID_FILE": str(pid_file),
                    "PARTITIONS_DELETED_WORKER_EXE": "1",
                },
            )
            pids = json.loads(pid_file.read_text())
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertEqual(pids["argv0"], "renamed")
            self.assertTrue(
                pids["executable"].endswith("/pohunek-sessiond (deleted)"),
                pids["executable"],
            )
            self.assertIn(f"leaked pohunek-sessiond worker: pid {pids['worker']}", result.stderr)
            wait_for(lambda: gone_or_zombie(pids["worker"]))
            wait_for(lambda: gone_or_zombie(pids["workload"]))
        finally:
            if pids is not None:
                try:
                    os.killpg(pids["worker"], signal.SIGKILL)
                except ProcessLookupError:
                    pass

    def test_a_worker_with_parentheses_in_proc_stat_is_reaped(self):
        pid_file = self.root / "worker.pid"
        pids = None
        try:
            result = self.run_script(
                "run", "core", extra_env={
                    "PARTITIONS_SPAWN_WORKER_PID_FILE": str(pid_file),
                    "PARTITIONS_WEIRD_STAT_NAME": "1",
                },
            )
            pids = json.loads(pid_file.read_text())
            self.assertIn("(we ird) name)", pids["stat"])
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertIn(f"leaked pohunek-sessiond worker: pid {pids['worker']}", result.stderr)
            wait_for(lambda: gone_or_zombie(pids["worker"]))
            wait_for(lambda: gone_or_zombie(pids["workload"]))
        finally:
            if pids is not None:
                try:
                    os.killpg(pids["worker"], signal.SIGKILL)
                except ProcessLookupError:
                    pass

    def test_a_clean_failing_run_keeps_its_status_and_removes_its_base(self):
        result = self.run_script(
            "run", "core", extra_env={"PARTITIONS_FAKE_RUN_STATUS": "3"}
        )
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertNotIn("leaked pohunek-sessiond worker", result.stderr)
        call = self.nextest_calls()[-1]
        self.assertEqual(call["tmpdir_mode"], 0o700)
        self.assertFalse(Path(call["tmpdir"]).exists())

    def test_run_removes_a_fixture_tree_with_unreadable_directories(self):
        result = self.run_script(
            "run", "core", extra_env={"PARTITIONS_LOCKED_TREE": "1"}
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        base = Path(self.nextest_calls()[-1]["tmpdir"])
        self.assertFalse(base.exists())

    def test_a_worker_outside_the_run_base_is_left_running(self):
        foreign = self.root / "other run with spaces"
        foreign.mkdir()
        executable = foreign / "pohunek-sessiond"
        executable.symlink_to("/bin/sh")
        worker = subprocess.Popen(
            [str(executable), "-c", "sleep 30 & echo ready; wait",
             "--daemon-socket-path", str(foreign / "d.sock")],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
        try:
            self.assertEqual(worker.stdout.readline().strip(), b"ready")
            worker.stdout.close()
            result = self.run_script("run", "core")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertNotIn("leaked pohunek-sessiond worker", result.stderr)
            self.assertIsNone(worker.poll(), "another run's worker remains live")
        finally:
            try:
                os.killpg(worker.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            worker.wait()

    def test_a_worker_without_a_socket_argument_is_not_taken(self):
        pid_file = self.root / "worker.pid"
        pids = None
        try:
            result = self.run_script(
                "run", "core", extra_env={
                    "PARTITIONS_SPAWN_WORKER_PID_FILE": str(pid_file),
                    "PARTITIONS_WORKER_NO_SOCKET": "1",
                },
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertNotIn("leaked pohunek-sessiond worker", result.stderr)
            pids = json.loads(pid_file.read_text())
            self.assertFalse(gone_or_zombie(pids["worker"]))
            self.assertFalse(gone_or_zombie(pids["workload"]))
            self.assertFalse(Path(self.nextest_calls()[-1]["tmpdir"]).exists())
        finally:
            if pids is not None:
                try:
                    os.killpg(pids["worker"], signal.SIGKILL)
                except ProcessLookupError:
                    pass

    def test_cancellation_stops_the_runner_and_cleans_the_worker(self):
        pid_file = self.root / "worker.pid"
        command = [sys.executable, str(self.script), "run", "core"]
        process = subprocess.Popen(
            command, cwd=self.root,
            env=self.script_environment({
                "PARTITIONS_SPAWN_WORKER_PID_FILE": str(pid_file),
                "PARTITIONS_HOLD_RUN": "1",
            }),
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            start_new_session=True,
        )
        pids = None
        try:
            wait_for(pid_file.exists)
            pids = json.loads(pid_file.read_text())
            self.assertIsNone(process.poll(), "the run is still active before cancellation")
            process.send_signal(signal.SIGTERM)
            _, stderr = process.communicate(timeout=self.timeout_seconds)
            self.assertNotEqual(process.returncode, 0)
            self.assertIn("leaked pohunek-sessiond worker", stderr)
            call = self.nextest_calls()[-1]
            wait_for(lambda: gone_or_zombie(call["pid"]))
            wait_for(lambda: gone_or_zombie(pids["worker"]))
            wait_for(lambda: gone_or_zombie(pids["workload"]))
            self.assertFalse(Path(call["tmpdir"]).exists())
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
            process.communicate()
            if pids is not None:
                try:
                    os.killpg(pids["worker"], signal.SIGKILL)
                except ProcessLookupError:
                    pass


def expression_kinds():
    """The fake's answer for each selection the script builds: kind and scope."""
    kinds = {
        partitions.MACOS_SET: ["universe", "all"],
        partitions.LANE_SET: ["lane", "all"],
        partitions.TIER_SET: ["tier", "all"],
        f"({partitions.MACOS_SET}) and ({partitions.LINUX_ONLY_IGNORED})": ["linux-only", "all"],
    }
    for packages, scope_set in partitions.MACOS_SCOPES.values():
        for name in partitions.MACOS_BUCKETS:
            scope = "lane" if scope_set == partitions.LANE_SET else "all"
            kinds[partitions.bucket_expression(scope_set, name)] = [name, scope]
    return kinds


MACOS_EXPRESSIONS = expression_kinds()


def macos_test(set_name, ignored=False, buckets=(), **extra):
    """A fixture test of the macOS set in the package group `set_name`."""
    return {"macos": True, "set": set_name, "ignored": ignored,
            "buckets": list(buckets), **extra}


def macos_inventory():
    """One binary per macOS package, each with a lane probe, plus one test per bucket.

    The five ignored tests are the real ones the buckets name: the APFS root
    test, a fixture image, a daemon git child, a maintenance tool and a
    real-upstream claude test. The tier packages carry one probe each too.
    """
    def group_of(name):
        return "tier" if name in partitions.TIER_PACKAGES else "lane"

    binaries = [
        {"id": name, "tests": {
            f"{name.removeprefix('pohunek-')}_tests::lane_probe": macos_test(group_of(name)),
        }}
        for name in partitions.MACOS_PACKAGES
    ]
    binaries[0]["tests"].update({
        "filesystem::tests::apfs_foreign_owned_private_directory_is_rejected": {
            "macos": True, "set": "lane", "ignored": True, "buckets": ["root"]},
        "process::hold::hold": {"macos": True, "set": "lane", "ignored": True, "buckets": ["fixture"]},
    })
    binaries[partitions.MACOS_PACKAGES.index("pohunek-daemon")]["tests"][
        "worktree::git_env_tests::daemon_git_under_config_entries"] = {
            "macos": True, "set": "lane", "ignored": True, "buckets": ["fixture"]}
    binaries[partitions.MACOS_PACKAGES.index("pohunek-cli")]["tests"][
        "a_real_claude_session_launches"] = {
            "macos": True, "set": "lane", "ignored": True, "buckets": ["owned-elsewhere"]}
    binaries[partitions.MACOS_PACKAGES.index("pohunek-cli")]["tests"][
        "capture_the_real_claude_screens"] = {
            "macos": True, "set": "lane", "ignored": True, "buckets": ["manual"]}
    binaries[partitions.MACOS_PACKAGES.index("pohunek-cli")]["id"] = "pohunek-cli::claude_package"
    binaries[partitions.MACOS_PACKAGES.index("xtask")]["tests"][
        "regenerate_allow_list"] = {
            "macos": True, "set": "tier", "ignored": True, "buckets": ["manual"]}
    return binaries


def fixture_test(binaries, binary, name):
    """The fixture entry of one test, so a scenario can edit it in place."""
    entry = next(b for b in binaries if b["id"] == binary)
    return entry["tests"][name]


def module_prefixed_groups(expression):
    """Each `(test(/^module::/) and ...)` group of an expression, with its module.

    The scan counts parentheses, which is exact for the bucket expressions: no
    regex in them holds an escaped parenthesis, and a regex group is balanced.
    """
    groups = []
    for match in re.finditer(r"test\(/\^([A-Za-z0-9_]+)::/\)", expression):
        opening = expression.rfind("(", 0, match.start())
        depth = 0
        for index in range(opening, len(expression)):
            character = expression[index]
            if character == "(":
                depth += 1
            elif character == ")":
                depth -= 1
                if depth == 0:
                    groups.append((match.group(1), expression[opening:index + 1]))
                    break
    return groups


class MacosLaneTests(ScriptScenario):
    """`check-macos` proves the lane partition; `run-macos` runs it from the archive."""

    def setUp(self):
        super().setUp()
        self.archive = self.root / "macos-built-elsewhere.tar.zst"
        self.archive.write_bytes(b"cargo nextest archive built on macOS")
        self.binaries = macos_inventory()
        self.set_macos_inventory(self.binaries)

    def check(self, *extra):
        return self.run_script("check-macos", "--archive-file", str(self.archive), *extra)

    def test_a_bucket_expression_is_balanced(self):
        """A bucket expression that does not parse fails the heavy shard's check.

        The expression is split across string literals, so a missing parenthesis
        is a real risk: nextest then refuses the whole listing with
        `expected close parenthesis`. The unit tests use a fake lister, so the
        balance is checked here.
        """
        for bucket_name, bucket in partitions.MACOS_BUCKETS.items():
            self.assertEqual(
                bucket.expression.count("("), bucket.expression.count(")"),
                f"bucket {bucket_name!r} has unbalanced parentheses: {bucket.expression}",
            )

    def test_an_equality_atom_a_module_prefix_excludes_is_refused(self):
        """`test(=name)` is a whole-name equality, so a bare name never matches.

        A module prefix and an equality in one group (`test(/^file::/) and
        test(=name)`) can only match when the name carries that prefix. The
        root bucket named its three trust tests bare beside the
        `test(/^executable_trust_root::/)` conjunct, so the conjunction was
        empty and the macOS lane reported the three as unbucketed; only a
        macOS-built archive shows that, so the invariant is checked here.
        """
        for bucket_name, bucket in partitions.MACOS_BUCKETS.items():
            for module, group in module_prefixed_groups(bucket.expression):
                for atom in re.findall(r"test\(=([^)\s]+)\)", group):
                    self.assertTrue(
                        atom.startswith(module + "::"),
                        f"bucket {bucket_name!r} conjoins test(/^{module}::/) with "
                        f"test(={atom}), which no test can satisfy",
                    )

    def test_a_covering_macos_partition_is_reported_bucket_by_bucket(self):
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("lane: 12 tests", result.stdout)
        self.assertIn("tier: 5 tests", result.stdout)
        self.assertIn("root: 1 tests", result.stdout)
        self.assertIn("fixture: 2 tests", result.stdout)
        self.assertIn("owned-elsewhere: 1 tests", result.stdout)
        self.assertIn("manual: 2 tests", result.stdout)
        self.assertIn(
            "macOS coverage OK: 23 tests selected exactly once (including ignored tests)",
            result.stdout,
        )

    def test_check_lists_the_archive_once_per_selection_under_the_macos_profile(self):
        self.assertEqual(self.check().returncode, 0)
        calls = self.nextest_calls()
        self.assertEqual([call["name"] for call in calls], ["cargo-nextest"] * 7)
        argvs = [call["argv"] for call in calls]
        self.assertEqual(argvs[0][:4], ["nextest", "list", "--profile", "macos"])
        self.assertEqual(argvs[0][argvs[0].index("--archive-file") + 1], str(self.archive))
        self.assertEqual(
            [argv[argv.index("--run-ignored") + 1] for argv in argvs],
            ["all", "default", "default", "only", "only", "only", "only"],
        )
        self.assertEqual(argvs[0][argvs[0].index("-E") + 1], partitions.MACOS_SET)
        self.assertNotIn("--workspace", argvs[0])
        self.assertNotIn("--all-features", argvs[0])

    def test_an_ignored_test_in_no_bucket_fails_the_check(self):
        self.binaries[0]["tests"]["new_real_probe"] = {
            "macos": True, "ignored": True, "buckets": []}
        self.set_macos_inventory(self.binaries)
        result = self.check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("macOS partition coverage failed", result.stderr)
        self.assertIn("missing=[('pohunek-platform', 'new_real_probe')]", result.stderr)

    def test_a_test_in_two_buckets_is_reported_as_an_overlap(self):
        fixture_test(self.binaries, "pohunek-platform",
                "filesystem::tests::apfs_foreign_owned_private_directory_is_rejected"
                )["buckets"] = ["root", "fixture"]
        self.set_macos_inventory(self.binaries)
        result = self.check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("overlap=", result.stderr)
        self.assertIn("filesystem::tests::apfs_foreign_owned_private_directory_is_rejected", result.stderr)
        self.assertIn("'fixture'", result.stderr)

    def test_a_package_absent_from_the_archive_fails_the_check(self):
        self.binaries = [b for b in self.binaries if b["id"] != "pohunek-worker-protocol"]
        self.set_macos_inventory(self.binaries)
        result = self.check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("absent packages=['pohunek-worker-protocol']", result.stderr)

    def test_a_bucket_matching_no_test_is_reported_empty(self):
        fixture_test(self.binaries, "pohunek-platform",
                "filesystem::tests::apfs_foreign_owned_private_directory_is_rejected"
                )["buckets"] = []
        self.set_macos_inventory(self.binaries)
        result = self.check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("empty buckets=['root']", result.stderr)

    def lane_only(self):
        """The fixture inventory of an archive built for the lane packages only."""
        return [b for b in self.binaries if b["id"].split("::")[0] in partitions.LANE_PACKAGES]

    def test_lane_scope_passes_with_only_the_lane_packages_in_the_archive(self):
        self.set_macos_inventory(self.lane_only())
        result = self.check("--scope", "lane")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("lane: 12 tests", result.stdout)
        self.assertIn("root: 1 tests", result.stdout)
        self.assertIn("fixture: 2 tests", result.stdout)
        self.assertIn("owned-elsewhere: 1 tests", result.stdout)
        self.assertIn("manual: 1 tests", result.stdout)
        self.assertNotIn("tier:", result.stdout)
        self.assertIn("macOS coverage OK: 17 tests", result.stdout)

    def test_lane_scope_lists_only_the_lane_set_and_its_buckets(self):
        self.set_macos_inventory(self.lane_only())
        self.assertEqual(self.check("--scope", "lane").returncode, 0)
        calls = self.nextest_calls()
        # Universe, lane, then every bucket that has a lane package, each
        # intersected with the lane set; the tier set is never listed.
        in_scope = [
            name for name, bucket in partitions.MACOS_BUCKETS.items()
            if set(bucket.packages) & set(partitions.LANE_PACKAGES)
        ]
        self.assertEqual(len(calls), 2 + len(in_scope))
        expressions = [call["argv"][call["argv"].index("-E") + 1] for call in calls]
        self.assertEqual(expressions[0], partitions.LANE_SET)
        self.assertEqual(expressions[1], partitions.LANE_SET)
        self.assertNotIn(partitions.TIER_SET, expressions)
        for expression in expressions[2:]:
            self.assertTrue(expression.startswith(f"({partitions.LANE_SET}) and ("))

    def test_lane_scope_still_fails_on_an_unbucketed_ignored_lane_test(self):
        self.binaries[0]["tests"]["new_real_probe"] = macos_test("lane", ignored=True)
        self.set_macos_inventory(self.lane_only())
        result = self.check("--scope", "lane")
        self.assertEqual(result.returncode, 1)
        self.assertIn("missing=[('pohunek-platform', 'new_real_probe')]", result.stderr)

    def test_lane_scope_fails_an_in_scope_bucket_that_matches_nothing(self):
        fixture_test(self.binaries, "pohunek-platform",
                     "filesystem::tests::apfs_foreign_owned_private_directory_is_rejected"
                     )["buckets"] = []
        self.set_macos_inventory(self.lane_only())
        result = self.check("--scope", "lane")
        self.assertEqual(result.returncode, 1)
        self.assertIn("empty buckets=['root']", result.stderr)

    def test_all_scope_requires_every_package_of_the_fourteen(self):
        self.set_macos_inventory(self.lane_only())
        result = self.check()
        self.assertEqual(result.returncode, 1)
        self.assertIn(
            "absent packages=['pohunek-client', 'pohunek-netbird', 'pohunek-overlay-tailscale', 'pohunek-package', 'xtask']",
            result.stderr,
        )

    def test_scope_is_refused_for_the_run_actions(self):
        result = self.run_script("run-macos", "--archive-file", str(self.archive), "--scope", "lane")
        self.assertEqual(result.returncode, 2)
        self.assertIn("--scope applies to check-macos only", result.stderr)
        self.assertEqual(self.nextest_calls(), [])

    def test_run_macos_runs_the_lane_from_the_archive_and_removes_a_stale_report(self):
        stale = self.root / "target" / "nextest" / "macos" / "junit.xml"
        stale.parent.mkdir(parents=True)
        stale.write_text("<testsuites/>")
        result = self.run_script(
            "run-macos", "--archive-file", str(self.archive),
            extra_env={"PARTITIONS_STALE_REPORT": str(stale)},
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(stale.exists())
        calls = self.nextest_calls()
        self.assertEqual(len(calls), 1)
        argv = calls[0]["argv"]
        self.assertEqual(argv[1:4], ["run", "--profile", "macos"])
        self.assertEqual(argv[argv.index("--archive-file") + 1], str(self.archive))
        self.assertEqual(argv[argv.index("-E") + 1], partitions.LANE_SET)
        self.assertFalse(calls[0]["stale_report_exists"])

    def test_run_macos_tier_runs_only_the_tier_packages_under_the_macos_profile(self):
        stale = self.root / "target" / "nextest" / "macos" / "junit.xml"
        stale.parent.mkdir(parents=True)
        stale.write_text("<testsuites/>")
        result = self.run_script(
            "run-macos-tier", "--archive-file", str(self.archive),
            extra_env={"PARTITIONS_STALE_REPORT": str(stale)},
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(stale.exists())
        calls = self.nextest_calls()
        self.assertEqual(len(calls), 1)
        argv = calls[0]["argv"]
        self.assertEqual(argv[1:4], ["run", "--profile", "macos"])
        self.assertEqual(argv[argv.index("--archive-file") + 1], str(self.archive))
        expression = argv[argv.index("-E") + 1]
        self.assertEqual(expression, partitions.TIER_SET)
        for package in partitions.TIER_PACKAGES:
            self.assertIn(f"package(={package})", expression)
        for package in partitions.LANE_PACKAGES:
            self.assertNotIn(f"package(={package})", expression)
        self.assertFalse(calls[0]["stale_report_exists"])

    def test_skip_owned_by_leaves_the_hermes_macos_tests_out_of_both_macos_runs(self):
        owned = partitions.OWNED_ELSEWHERE["hermes-macos"]
        for action, package_set in (("run-macos", partitions.LANE_SET), ("run-macos-tier", partitions.TIER_SET)):
            with self.subTest(action=action):
                self.calls_log.write_text("")
                result = self.run_script(
                    action, "--archive-file", str(self.archive), "--skip-owned-by", "hermes-macos",
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                calls = self.nextest_calls()
                self.assertEqual(len(calls), 1)
                argv = calls[0]["argv"]
                self.assertEqual(argv[argv.index("-E") + 1], f"({package_set}) and not ({owned})")

    def test_skip_owned_by_is_refused_outside_the_macos_runs(self):
        for arguments in (("run", "core"), ("check",), ("check-macos", "--archive-file", str(self.archive))):
            with self.subTest(arguments=arguments):
                result = self.run_script(*arguments, "--skip-owned-by", "hermes-macos")
                self.assertEqual(result.returncode, 2)
                self.assertIn("--skip-owned-by applies to run-macos and run-macos-tier only", result.stderr)
        result = self.run_script("run-macos", "--archive-file", str(self.archive), "--skip-owned-by", "linux-job")
        self.assertEqual(result.returncode, 2)
        self.assertIn("invalid choice", result.stderr)
        self.assertEqual(self.nextest_calls(), [])

    def test_a_tier_test_that_the_lane_selects_is_reported_as_an_overlap(self):
        fixture_test(self.binaries, "pohunek-netbird", "netbird_tests::lane_probe")["lane_too"] = True
        self.set_macos_inventory(self.binaries)
        result = self.check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("overlap=", result.stderr)
        self.assertIn("'lane', 'tier'", result.stderr)
        self.assertIn("netbird_tests::lane_probe", result.stderr)

    def test_an_ignored_tier_test_in_no_bucket_fails_the_check(self):
        self.binaries[partitions.MACOS_PACKAGES.index("pohunek-client")]["tests"][
            "new_real_probe"] = macos_test("tier", ignored=True)
        self.set_macos_inventory(self.binaries)
        result = self.check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("macOS partition coverage failed", result.stderr)
        self.assertIn("missing=[('pohunek-client', 'new_real_probe')]", result.stderr)

    def lane_selection(self, lane):
        path = self.root / "selection.json"
        selection = {
            "schema_version": 1, "mode": "packages", "script_tests": False,
            "filterset": "package(=pohunek-cli) | package(=pohunek-knowledge)",
            "packages": [{"name": "pohunek-cli", "tests": "all"},
                         {"name": "pohunek-knowledge", "tests": "all"}],
        }
        if lane is not None:
            selection["lane"] = lane
        path.write_text(json.dumps(selection))
        return str(path)

    def run_macos(self, lane):
        return self.run_script("run-macos", "--archive-file", str(self.archive),
                               "--selection", self.lane_selection(lane))

    def test_run_macos_narrows_the_lane_to_its_selected_packages(self):
        filterset = "package(=pohunek-cli)"
        result = self.run_macos(
            {"mode": "packages", "filterset": filterset, "packages": [{"name": "pohunek-cli"}]})
        self.assertEqual(result.returncode, 0, result.stderr)
        [call] = self.nextest_calls()
        argv = call["argv"]
        self.assertEqual(argv[argv.index("-E") + 1], f"({partitions.LANE_SET}) and ({filterset})")
        self.assertEqual(argv[argv.index("--no-tests") + 1], "pass")

    def test_a_narrowed_lane_still_leaves_out_what_the_hermes_job_runs(self):
        filterset = "package(=pohunek-cli)"
        lane = {"mode": "packages", "filterset": filterset, "packages": [{"name": "pohunek-cli"}]}
        result = self.run_script("run-macos", "--archive-file", str(self.archive),
                                 "--selection", self.lane_selection(lane),
                                 "--skip-owned-by", "hermes-macos")
        self.assertEqual(result.returncode, 0, result.stderr)
        [call] = self.nextest_calls()
        argv = call["argv"]
        owned = partitions.OWNED_ELSEWHERE["hermes-macos"]
        self.assertEqual(argv[argv.index("-E") + 1],
                         f"(({partitions.LANE_SET}) and not ({owned})) and ({filterset})")
        # A selection of only `hermes_package` leaves the narrowed lane empty.
        self.assertEqual(argv[argv.index("--no-tests") + 1], "pass")

    def test_run_macos_runs_nothing_for_a_lane_part_without_lane_packages(self):
        for lane in ({"mode": "none", "filterset": None, "packages": []},
                     {"mode": "packages", "filterset": "package(=xtask)",
                      "packages": [{"name": "xtask"}]}):
            with self.subTest(lane=lane):
                result = self.run_macos(lane)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("runs no test of the macOS lane", result.stdout)
                self.assertEqual(self.nextest_calls(), [])

    def test_run_macos_runs_the_whole_lane_without_a_narrowing_lane_part(self):
        for lane in (None, {"mode": "full", "filterset": None, "packages": []}):
            with self.subTest(lane=lane):
                result = self.run_macos(lane)
                self.assertEqual(result.returncode, 0, result.stderr)
                [call] = self.nextest_calls()[-1:]
                argv = call["argv"]
                self.assertEqual(argv[argv.index("-E") + 1], partitions.LANE_SET)
                self.assertNotIn("--no-tests", argv)

    def test_run_macos_status_is_the_runner_status(self):
        result = self.run_script(
            "run-macos", "--archive-file", str(self.archive),
            extra_env={"PARTITIONS_FAKE_RUN_STATUS": "3"},
        )
        self.assertEqual(result.returncode, 3, result.stderr)

    def test_check_macos_with_parts_proves_the_lane_part_union(self):
        result = self.check("--parts", "3")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("macOS lane parts OK: 3 parts hold 12 tests exactly once", result.stdout)
        calls = self.nextest_calls()
        part_args = [
            call["argv"][call["argv"].index("--partition") + 1]
            for call in calls if "--partition" in call["argv"]
        ]
        self.assertEqual(part_args, ["hash:1/3", "hash:2/3", "hash:3/3"])

    def test_run_macos_part_passes_partition_to_nextest(self):
        result = self.run_script(
            "run-macos", "--archive-file", str(self.archive), "--part", "2/3",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = self.nextest_calls()
        self.assertEqual(len(calls), 1)
        argv = calls[0]["argv"]
        self.assertEqual(argv[argv.index("--partition") + 1], "hash:2/3")
        self.assertEqual(argv[argv.index("-E") + 1], partitions.LANE_SET)
        self.assertNotIn("--no-tests", argv)

    def test_run_macos_tier_refuses_part_and_check_refuses_zero_parts(self):
        result = self.run_script(
            "run-macos-tier", "--archive-file", str(self.archive), "--part", "1/3",
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn("--part applies to run heavy and run-macos only", result.stderr)
        result = self.check("--parts", "0")
        self.assertEqual(result.returncode, 2)
        self.assertIn("--parts is not a positive number of parts", result.stderr)

    def test_the_macos_actions_refuse_a_build_and_a_shard(self):
        for arguments in (("check-macos",), ("run-macos",), ("run-macos-tier",)):
            with self.subTest(arguments=arguments):
                result = self.run_script(*arguments)
                self.assertEqual(result.returncode, 2)
                self.assertIn("--archive-file", result.stderr)
        result = self.run_script("run-macos", "core", "--archive-file", str(self.archive))
        self.assertEqual(result.returncode, 2)
        self.assertIn("takes no shard", result.stderr)
        self.assertEqual(self.nextest_calls(), [])


FAKE_SELECTOR = """#!/usr/bin/env python3
import json, os, sys
trees = json.load(open(os.environ["PARTITIONS_SPARSE_TREES"]))
package = sys.argv[sys.argv.index("--package") + 1]
if package not in trees:
    sys.exit("selector: unknown package " + package)
for path in trees[package]:
    print("/" + path)
"""


class AuditSparseTests(ScriptScenario):
    """`audit-sparse` (G3 of #1218) runs each package from its own sparse tree.

    The fixture checkout is a real git repository, so `git sparse-checkout`
    really removes the files outside a package's tree. The selector is a fake
    `xtask` printing each package's tree from a fixture, and the fake nextest
    runs a fixture test against the files present in the working tree.
    """

    TRACKED = (
        ".config/nextest.toml",
        "crates/daemon/src/lib.rs",
        "crates/cli/src/lib.rs",
        "crates/knowledge/src/lib.rs",
        "docs/guide.md",
    )

    def setUp(self):
        super().setUp()
        for path in self.TRACKED[1:]:
            target = self.root / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(path)
        (self.root / ".gitignore").write_text("/bin/\n/target/\n/*.json\n/*.jsonl\n/reports/\n/archive.tar.zst\n/selector\n")
        # A commit starts `git maintenance run --auto --detach`, which can still be
        # writing into .git while the fixture repository is removed. The fixture
        # commit must not depend on the user's signing setup.
        for command in (
            ["init", "-q"],
            ["config", "maintenance.auto", "false"],
            ["config", "gc.auto", "0"],
            ["config", "commit.gpgsign", "false"],
            ["add", ".gitignore", "scripts", *self.TRACKED],
            ["-c", "user.name=fixture", "-c", "user.email=fixture@invalid",
             "commit", "-q", "-m", "fixture"],
        ):
            subprocess.run(["git", *command], cwd=self.root, check=True)
        self.archive = self.root / "archive.tar.zst"
        self.archive.write_bytes(b"fixture archive")
        self.selector = self.root / "selector"
        self.selector.write_text(FAKE_SELECTOR)
        self.selector.chmod(0o755)
        self.trees = self.root / "trees.json"
        own = lambda name: [".config/nextest.toml", "scripts/test-partitions", f"crates/{name}/src/lib.rs"]
        self.trees.write_text(json.dumps({
            "pohunek-daemon": own("daemon"),
            "pohunek-cli": own("cli"),
            "pohunek-knowledge": own("knowledge"),
        }))
        self.reports = self.root / "reports"

    def audit(self, binaries, extra_env=None):
        self.set_inventory(binaries)
        return self.run_script(
            "--archive-file", str(self.archive), "audit-sparse",
            "--selector", str(self.selector), "--report-dir", str(self.reports),
            extra_env={"PARTITIONS_SPARSE_TREES": str(self.trees), **(extra_env or {})},
        )

    def assert_full_tree(self):
        for path in self.TRACKED:
            self.assertTrue((self.root / path).is_file(), f"{path} is missing after the audit")

    def runs(self):
        return [call["argv"] for call in self.nextest_calls() if call["argv"][1] == "run"]

    def test_every_package_passing_from_its_own_tree_passes_the_audit(self):
        result = self.audit(nextest_inventory())

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("5 of 5 package runs passed, each with exactly the tests of the full tree", result.stdout)
        self.assertIn("| pohunek-daemon | heavy | 3 | 1 / 1 | 0 | passed |", result.stdout)
        self.assertEqual(
            (self.reports / "summary.md").read_text().splitlines()[0],
            result.stdout.splitlines()[0],
        )
        self.assertTrue((self.reports / "pohunek-knowledge.heavy.xml").is_file())
        self.assert_full_tree()

    def test_each_shard_runs_under_its_own_profile(self):
        result = self.audit(nextest_inventory())

        self.assertEqual(result.returncode, 0, result.stderr)
        profiles = {}
        for argv in self.runs():
            expression = argv[argv.index("-E") + 1]
            package = expression.rsplit("package(=", 1)[1].rstrip(")")
            profiles.setdefault(package, set()).add(argv[argv.index("--profile") + 1])
        self.assertEqual(profiles["pohunek-daemon"], {"ci", "heavy"})
        self.assertEqual(profiles["pohunek-cli"], {"ci"})

    def test_a_test_reading_a_file_outside_its_tree_fails_the_audit(self):
        binaries = nextest_inventory()
        binaries[2]["tests"]["bundle::materialize"]["reads"] = "docs/guide.md"

        result = self.audit(binaries)

        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("| pohunek-knowledge | core | 3 | 1 / 1 | 100 | failed |", result.stdout)
        self.assertIn("4 of 5 package runs passed", result.stdout)
        self.assert_full_tree()

    def test_a_test_the_sparse_tree_skips_fails_the_audit_although_nextest_passes(self):
        binaries = nextest_inventory()
        binaries[0]["tests"]["store::migrate"]["binary_dir"] = "docs"

        result = self.audit(binaries)

        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("| pohunek-daemon | daemon | 3 | 0 / 1 | 0 | count mismatch |", result.stdout)
        self.assert_full_tree()

    def test_the_expected_counts_leave_out_ignored_tests(self):
        result = self.audit(nextest_inventory())

        self.assertEqual(result.returncode, 0, result.stderr)
        lists = [call["argv"] for call in self.nextest_calls() if call["argv"][1] == "list"]
        self.assertTrue(lists)
        for argv in lists:
            self.assertEqual(argv[argv.index("--run-ignored") + 1], "default")

    def test_a_selector_without_a_tree_fails_before_any_run(self):
        trees = json.loads(self.trees.read_text())
        del trees["pohunek-cli"]
        self.trees.write_text(json.dumps(trees))

        result = self.audit(nextest_inventory())

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("the selector gave no sparse tree for pohunek-cli", result.stderr)
        self.assertEqual(self.runs(), [])
        self.assert_full_tree()

    def test_a_failing_run_still_returns_the_full_tree(self):
        result = self.audit(nextest_inventory(), extra_env={"PARTITIONS_FAKE_RUN_STATUS": "3"})

        self.assertEqual(result.returncode, 1, result.stdout)
        self.assert_full_tree()

    def test_a_checkout_left_sparse_refuses_the_audit_before_any_test_runs(self):
        trees = json.loads(self.trees.read_text())
        subprocess.run(["git", "sparse-checkout", "set", "--no-cone", "--stdin"], cwd=self.root,
                       input="\n".join("/" + path for path in trees["pohunek-cli"]), text=True,
                       check=True)

        result = self.audit(nextest_inventory())

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("the checkout is sparse", result.stderr)
        self.assertEqual(self.nextest_calls(), [])

    def test_audit_sparse_needs_its_archive_selector_and_report_dir(self):
        self.set_inventory(nextest_inventory())
        for arguments in (
            ("audit-sparse", "--selector", str(self.selector), "--report-dir", str(self.reports)),
            ("--archive-file", str(self.archive), "audit-sparse", "--report-dir", str(self.reports)),
            ("--archive-file", str(self.archive), "audit-sparse", "--selector", str(self.selector)),
            ("--archive-file", str(self.archive), "run", "core", "--selector", str(self.selector)),
        ):
            with self.subTest(arguments=arguments):
                result = self.run_script(*arguments)
                self.assertEqual(result.returncode, 2, result.stderr)
        self.assertEqual(self.nextest_calls(), [])


def linux_ignored_tests(path):
    """The attributes of every `#[ignore]`d test of the Rust test module `path`, by name.

    A test's attributes are the `#[...]` items immediately before its `fn`, as
    one text, so a scenario can read the `cfg` beside the `ignore` that makes
    the test Linux-only. Only these checkout files are read; nothing is built.
    """
    found = {}
    pending, parens = [], 0
    for line in Path(path).read_text(encoding="utf-8").splitlines():
        stripped = line.strip()
        if parens == 0 and (not stripped or stripped.startswith("//")):
            continue
        if parens == 0 and (match := TEST_FUNCTION.match(line)):
            attributes = " ".join(pending)
            if "ignore" in attributes:
                found[match.group(1)] = attributes
            pending = []
            continue
        if stripped.startswith("#[") or parens > 0:
            pending.append(stripped)
            parens = max(0, parens + stripped.count("(") - stripped.count(")"))
            continue
        pending, parens = [], 0
    return found


class LinuxOnlySelectorTests(unittest.TestCase):
    """`LINUX_ONLY_IGNORED` excuses only what the Linux build alone holds.

    The check itself runs on a Linux archive, where a test's `cfg` is invisible:
    the source is what proves that a selector excuses a test that no macOS run
    has. So a whole-module selector must name a module whose file is
    `cfg(target_os = "linux")`, and every named test must be an ignored test
    whose own `cfg` is Linux-only, with none left out.
    """

    TESTS = REPO_ROOT / "crates" / "cli" / "tests"
    DAEMON_TESTS = REPO_ROOT / "crates" / "cli-daemon-tests" / "tests"
    CRATES = REPO_ROOT / "crates"

    def whole_module_selectors(self):
        """Every module a `test(/^<module>::/)` selector of the guard names whole."""
        return {
            module
            for alternatives in re.findall(
                r"test\(/\^\(?([a-z_|]+)\)?::/\)", partitions.LINUX_ONLY_IGNORED)
            for module in alternatives.split("|")
        }

    def module_file(self, module):
        """The test file of `module`, wherever the package that owns it lives."""
        for package in sorted(self.CRATES.iterdir()):
            candidate = package / "tests" / f"{module}.rs"
            if candidate.is_file():
                return candidate
        self.fail(f"no test file declares module {module}")

    def file_cfg(self, module):
        """The file-level `#![cfg(...)]` of `module`, or None without one."""
        for line in self.module_file(module).read_text(encoding="utf-8").splitlines():
            if line.startswith("#![cfg("):
                return line.strip()
        return None

    def named_tests(self):
        """The exact test names of CLI_ALL_LINUX_IGNORED, keyed by the module they name."""
        named = {}
        for entry in list(partitions.CLI_ALL_LINUX_IGNORED) + list(partitions.CLI_DAEMON_ALL_LINUX_IGNORED):
            module, _separator, name = entry.partition("::")
            self.assertTrue(name, f"{entry} is not a module-qualified test name")
            named.setdefault(module, set()).add(name)
        return named

    def test_a_whole_module_selector_takes_a_module_that_is_linux_only(self):
        selectors = self.whole_module_selectors()
        self.assertIn("service_systemd", selectors, "the guard selects no whole module")
        for module in sorted(selectors):
            with self.subTest(module=module):
                self.assertEqual(
                    self.file_cfg(module), '#![cfg(target_os = "linux")]',
                    f"{module} also builds on macOS: select its Linux-only ignored tests by "
                    "exact name, or a later ignored test in it needs no bucket",
                )

    def test_every_named_test_is_linux_only_and_none_is_left_out(self):
        named = self.named_tests()
        self.assertTrue(named, "CLI_ALL_LINUX_IGNORED names no test")
        for module, names in sorted(named.items()):
            with self.subTest(module=module):
                ignored = linux_ignored_tests(self.module_file(module))
                linux_only = {
                    name for name, attributes in ignored.items()
                    if 'target_os = "linux"' in attributes
                }
                self.assertEqual(
                    sorted(linux_only - names), [],
                    f"{module}: add these ignored Linux-only tests to CLI_ALL_LINUX_IGNORED",
                )
                self.assertEqual(
                    sorted(names - linux_only), [],
                    f"{module}: CLI_ALL_LINUX_IGNORED names tests that are not ignored Linux-only tests",
                )


class IgnoredBucketTests(ScriptScenario):
    """`check-ignored-buckets` runs on a Linux archive and names each ignored test not in exactly one bucket."""

    LINUX_ONLY = "systemd_unit_scenario"

    def setUp(self):
        super().setUp()
        self.archive = self.root / "linux-archive.tar.zst"
        self.archive.write_bytes(b"cargo nextest archive built on Linux")
        self.binaries = macos_inventory()
        self.binaries[0]["tests"][self.LINUX_ONLY] = {
            "macos": True, "set": "lane", "ignored": True, "buckets": [], "linux_only": True}
        self.set_macos_inventory(self.binaries)

    def check(self):
        return self.run_script("check-ignored-buckets", "--archive-file", str(self.archive))

    def test_every_ignored_test_in_one_bucket_or_linux_only_passes(self):
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(
            "Ignored tests OK: 7 ignored tests of the macOS packages, each in exactly one bucket",
            result.stdout,
        )

    def test_the_archive_is_listed_for_the_ignored_set_each_bucket_and_the_linux_only_set(self):
        self.assertEqual(self.check().returncode, 0)
        argvs = [call["argv"] for call in self.nextest_calls()]
        self.assertEqual(len(argvs), 1 + len(partitions.MACOS_BUCKETS) + 1)
        self.assertEqual(
            {argv[argv.index("--run-ignored") + 1] for argv in argvs}, {"only"})
        self.assertEqual(argvs[0][argvs[0].index("-E") + 1], partitions.MACOS_SET)
        self.assertEqual(
            argvs[-1][argvs[-1].index("-E") + 1],
            f"({partitions.MACOS_SET}) and ({partitions.LINUX_ONLY_IGNORED})",
        )

    def test_an_ignored_test_in_no_bucket_is_named_with_its_package_and_the_buckets(self):
        self.binaries[0]["tests"]["new_real_probe"] = {
            "macos": True, "set": "lane", "ignored": True, "buckets": []}
        self.set_macos_inventory(self.binaries)
        result = self.check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("new_real_probe (pohunek-platform)", result.stderr)
        self.assertIn("matches no MACOS_BUCKETS bucket", result.stderr)
        self.assertIn("root, fixture, manual, owned-elsewhere", result.stderr)
        self.assertNotIn("Ignored tests OK", result.stdout)

    def test_an_ignored_test_in_two_buckets_is_named_with_both(self):
        fixture_test(self.binaries, "pohunek-platform",
                "filesystem::tests::apfs_foreign_owned_private_directory_is_rejected"
                )["buckets"] = ["root", "fixture"]
        self.set_macos_inventory(self.binaries)
        result = self.check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("(pohunek-platform) matches 2 buckets (root, fixture)", result.stderr)

    def test_a_linux_only_test_that_a_bucket_also_selects_fails(self):
        self.binaries[0]["tests"][self.LINUX_ONLY]["buckets"] = ["fixture"]
        self.set_macos_inventory(self.binaries)
        result = self.check()
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"{self.LINUX_ONLY} (pohunek-platform) is selected by LINUX_ONLY_IGNORED", result.stderr)
        self.assertIn("also matches bucket fixture", result.stderr)

    def test_a_later_ignored_test_in_a_module_that_builds_on_macos_fails(self):
        self.binaries[partitions.MACOS_PACKAGES.index("pohunek-cli")]["tests"][
            "setup_host::a_later_setup_probe"] = {
                "macos": True, "set": "lane", "ignored": True, "buckets": []}
        self.set_macos_inventory(self.binaries)
        result = self.check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("a_later_setup_probe (pohunek-cli)", result.stderr)
        self.assertIn("matches no MACOS_BUCKETS bucket", result.stderr)

    def test_the_fixture_bucket_selects_the_spawned_daemon_isolation_holder(self):
        # The daemon alternative of the fixture bucket, as nextest reads it: a
        # regex over the test name inside the pohunek-daemon package.
        alternative = re.compile(
            r"\(package\(=pohunek-daemon\) and test\(/(?P<regex>[^/]+)/\)\)")
        regexes = [
            match["regex"]
            for match in alternative.finditer(partitions.MACOS_BUCKETS["fixture"].expression)
        ]
        self.assertTrue(regexes, "the fixture bucket has no daemon test-name alternative")
        for name in ("hold", "unreadable_holder"):
            with self.subTest(name=name):
                self.assertTrue(
                    any(re.search(regex, name) for regex in regexes),
                    f"no daemon alternative of the fixture bucket selects {name}",
                )
        # The alternative that only named `hold` rejects the holder.
        self.assertIsNone(re.search(r"(^|::)hold$", "unreadable_holder"))

    def test_the_check_needs_an_archive(self):
        result = self.run_script("check-ignored-buckets")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("check-ignored-buckets needs --archive-file", result.stderr)
        self.assertEqual(self.nextest_calls(), [])


class LeakedWorkerTests(unittest.TestCase):
    def test_the_workload_is_the_descendants_and_the_sessions_they_lead(self):
        def proc(pid, parent, session):
            return partitions.Process(pid, f"s{pid}", [], None, parent, session)

        worker = proc(100, 1, 50)
        processes = [
            worker,
            proc(101, 100, 50),
            proc(102, 100, 102),   # PTY child leading its own session
            proc(103, 102, 102),
            proc(104, 1, 102),     # straggler reparented to init, same session
            proc(105, 101, 50),    # descendant of a descendant
            proc(106, 1, 50),      # shares only the worker's session
            proc(107, 1, 107),     # unrelated
        ]
        self.assertEqual(
            sorted(p.pid for p in partitions.workload_of(processes, worker)),
            [101, 102, 103, 104, 105],
        )

    @unittest.skipUnless(sys.platform == "linux", "reads /proc and uses setsid")
    def test_a_signal_resistant_workload_is_killed_with_its_leaked_worker(self):
        with tempfile.TemporaryDirectory() as root, contextlib.ExitStack() as scope:
            base = Path(root)
            pid_file = base / "workload.pid"
            executable = base / "pohunek-sessiond"
            executable.symlink_to("/bin/sh")
            script = (
                f"setsid -w sh -c 'trap \"\" HUP TERM; echo $$ > {pid_file}; sleep 613; true' & wait"
            )
            worker = subprocess.Popen(
                [str(executable), "-c", script, "--daemon-socket-path", str(base / "d.sock")],
                start_new_session=True,
            )
            # The scope exits before the temporary directory is removed, so the
            # recorded PID file still exists when the workload is killed, also
            # when an assertion fails early.
            scope.callback(worker.wait)
            scope.callback(self.kill_group, worker)
            scope.callback(self.kill_recorded_workload, pid_file)
            wait_for(lambda: pid_file.exists() and pid_file.read_text().strip())
            workload = int(pid_file.read_text())
            self.assertTrue(Path(f"/proc/{workload}").exists())
            self.assertFalse(partitions.check_no_leaked_workers(base))
            worker.wait()
            wait_for(lambda: gone_or_zombie(workload))

    def test_a_retained_session_is_followed_after_its_leader_was_reparented(self):
        def proc(pid, parent, session):
            return partitions.Process(pid, f"s{pid}", [], None, parent, session)

        worker = proc(100, 1, 50)
        processes = [worker, proc(102, 1, 102), proc(103, 102, 102)]
        self.assertEqual(partitions.workload_of(processes, worker), [])
        found = partitions.workload_of(processes, worker, {(102, "s102")})
        self.assertEqual(sorted(p.pid for p in found), [102, 103])
        recycled = partitions.workload_of(processes, worker, {(102, "other")})
        self.assertEqual(recycled, [])

    @unittest.skipUnless(sys.platform == "linux", "reads /proc and uses setsid")
    def test_a_workload_whose_intermediate_parent_exited_is_still_killed(self):
        with tempfile.TemporaryDirectory() as root, contextlib.ExitStack() as scope:
            base = Path(root)
            pid_file = base / "workload.pid"
            inner = base / "inner.sh"
            inner.write_text(f"trap '' HUP TERM; echo $$ > {pid_file}; sleep 613; true")
            executable = base / "pohunek-sessiond"
            executable.symlink_to("/bin/sh")
            script = f"sleep 613 & sh -c 'setsid sh {inner}; true' & wait"
            worker = subprocess.Popen(
                [str(executable), "-c", script, "--daemon-socket-path", str(base / "d.sock")],
                start_new_session=True,
            )
            # The scope exits before the temporary directory is removed, so the
            # recorded PID file still exists when the workload is killed, also
            # when an assertion fails early.
            scope.callback(worker.wait)
            scope.callback(self.kill_group, worker)
            scope.callback(self.kill_recorded_workload, pid_file)
            wait_for(lambda: pid_file.exists() and pid_file.read_text().strip())
            leader = int(pid_file.read_text())

            retained = set()
            partitions.retain_sessions(partitions.read_processes(), base, retained)
            self.assertEqual({session for session, _ in retained}, {leader})

            def parent_of(pid):
                stat = Path(f"/proc/{pid}/stat").read_text()
                return partitions.stat_fields(stat)[0]

            intermediate = parent_of(leader)
            self.assertNotEqual(intermediate, worker.pid)
            os.kill(intermediate, signal.SIGKILL)
            wait_for(lambda: parent_of(leader) != intermediate)

            processes = partitions.read_processes()
            found = partitions.leaked_workers(partitions.read_processes(), base)
            self.assertNotIn(leader, [p.pid for p in partitions.workload_of(processes, found[0][0])])

            self.assertFalse(partitions.check_no_leaked_workers(base, retained))
            wait_for(lambda: gone_or_zombie(leader))

    @unittest.skipUnless(sys.platform == "linux", "reads /proc and uses setsid")
    def test_the_workload_dies_even_when_the_test_fails_early(self):
        pid_file_seen = []

        class Failing(unittest.TestCase):
            def runTest(inner):
                with tempfile.TemporaryDirectory() as root, contextlib.ExitStack() as scope:
                    pid_file = Path(root) / "workload.pid"
                    worker = subprocess.Popen(
                        ["/bin/sh", "-c",
                         f"setsid -w sh -c 'echo $$ > {pid_file}; sleep 613; true' & wait"],
                        start_new_session=True,
                    )
                    scope.callback(worker.wait)
                    scope.callback(self.kill_group, worker)
                    scope.callback(self.kill_recorded_workload, pid_file)
                    wait_for(lambda: pid_file.exists() and pid_file.read_text().strip())
                    pid_file_seen.append(int(pid_file.read_text()))
                    inner.fail("early assertion failure")

        result = unittest.TestResult()
        Failing().run(result)
        self.assertEqual(len(result.failures), 1)
        wait_for(lambda: gone_or_zombie(pid_file_seen[0]))

    @staticmethod
    def kill_group(child):
        """SIGKILL the stand-in and the `sleep` it started, which share its group."""
        try:
            os.killpg(child.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass

    @staticmethod
    def kill_recorded_workload(pid_file):
        """SIGKILL the session the stand-in recorded: its leader and the `sleep` it started."""
        try:
            os.killpg(int(pid_file.read_text()), signal.SIGKILL)
        except (OSError, ValueError):
            pass

    def spawn_stand_in(self, base, scope, name="pohunek-sessiond"):
        """A real process whose argv names a worker below `base`, and its Process."""
        executable = base / name
        executable.symlink_to("/bin/sh")
        child = subprocess.Popen(
            [str(executable), "-c", "sleep 30; true", "--daemon-socket-path", str(base / "d.sock")],
            start_new_session=True,
        )
        scope.callback(child.wait)
        scope.callback(self.kill_group, child)
        found = None
        while found is None:
            found = next(
                (p for p in partitions.read_processes() if p.pid == child.pid
                 and partitions.SOCKET_PATH_ARGUMENT in p.argv),
                None,
            )
        return found

    @unittest.skipUnless(sys.platform == "linux", "reads /proc")
    def test_a_recycled_pid_is_not_killed_and_a_matching_process_is(self):
        with tempfile.TemporaryDirectory() as root, contextlib.ExitStack() as scope:
            process = self.spawn_stand_in(Path(root), scope)
            recycled = partitions.Process(process.pid, process.start + "1", process.argv)
            self.assertFalse(partitions.kill_if_unchanged(recycled))
            self.assertIn(process.pid, [p.pid for p in partitions.read_processes()])
            self.assertTrue(partitions.kill_if_unchanged(process))


class JunitReportActionTests(ScriptScenario):
    """The run command discards only the previous report for its nextest profile."""

    def stale_report(self, profile, store="target/nextest"):
        report = self.root / store / profile / "junit.xml"
        report.parent.mkdir(parents=True, exist_ok=True)
        report.write_text("<testsuites/>")
        return report

    def test_run_removes_the_effective_profiles_report_before_nextest(self):
        profiles = (("core", "ci"), ("heavy", "heavy"))
        for shard, profile in profiles:
            with self.subTest(shard=shard):
                stale = self.stale_report(profile)
                unrelated = self.stale_report("local")
                result = self.run_script(
                    "run", shard,
                    extra_env={
                        "CARGO_TARGET_DIR": str(self.root / "elsewhere"),
                        "PARTITIONS_STALE_REPORT": str(stale),
                    },
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertFalse(stale.exists())
                self.assertTrue(unrelated.exists())
                self.assertEqual(
                    self.nextest_calls()[-1]["argv"][1:4],
                    ["run", "--profile", profile],
                )
                self.assertFalse(self.nextest_calls()[-1]["stale_report_exists"])

    def test_run_honors_configured_nextest_store_dir(self):
        with self.config.open("a") as config:
            config.write('\n[store]\ndir = "out/nx"\n')
        stale = self.stale_report("ci", store="out/nx")
        result = self.run_script(
            "run", "core", extra_env={"PARTITIONS_STALE_REPORT": str(stale)})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(stale.exists())
        self.assertFalse(self.nextest_calls()[-1]["stale_report_exists"])

    def test_cyclic_profile_inheritance_terminates_without_deleting_report(self):
        config = self.config.read_text()
        config = config.replace(
            '[profile.heavy]\ninherits = "ci"',
            '[profile.heavy]\ninherits = "a"',
        )
        config += '\n[profile.a]\ninherits = "b"\n[profile.b]\ninherits = "a"\n'
        self.config.write_text(config)
        stale = self.stale_report("heavy")
        result = self.run_script("run", "heavy")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(stale.exists())


if __name__ == "__main__":
    unittest.main()
