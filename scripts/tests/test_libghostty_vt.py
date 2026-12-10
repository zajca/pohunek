"""libghostty-vt build infrastructure (issue #2538): pins, the action, the lane guard.

The action scenarios run the real `.github/actions/libghostty-vt` steps and the
real `scripts/build-libghostty-vt` through `composite_harness`, with a fake Zig
that writes the files a real build writes: a miss builds and saves, a later hit
restores with no Zig and no download, and a forced rebuild runs from the cached
Zig and tarballs alone.
"""

import hashlib
import io
import json
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import unittest
from pathlib import Path
from urllib.parse import urlparse

import composite_harness as harness

ROOT = harness.ROOT
WORKFLOWS = ROOT / ".github" / "workflows"
ACTIONS = ROOT / ".github" / "actions"
SCRIPTS = ROOT / "scripts"
PIN = SCRIPTS / "libghostty-vt.pin.toml"
LIBRARY_ACTION = "./.github/actions/libghostty-vt"
MACOS_ACTION = "./.github/actions/libghostty-vt-macos"
ARM_ACTION = "./.github/actions/libghostty-vt-linux-arm"
# The plugin workflows build the core checkout of a plugin repository, so
# there the same actions run from `core/.github/actions/...`.
ACTIONS_USED = (
    LIBRARY_ACTION,
    MACOS_ACTION,
    ARM_ACTION,
    "./core/" + LIBRARY_ACTION[2:],
    "./core/" + MACOS_ACTION[2:],
    "./core/" + ARM_ACTION[2:],
)
CARGO_LANE = re.compile(
    r"\bcargo\s+(build|check|clippy|test|nextest|run|hack|udeps|xtask|install|doc|bench|llvm-cov|fuzz|zigbuild)\b"
    r"|packaging/macos/build-release|scripts/darwin-check|\bxtask\b"
)

# Jobs that compile a crate which will link the library and already provide it.
# The ci.yml lanes below run `--all-features` / the feature powerset, so the
# `libghostty` feature of pohunek-terminal-ghostty-sys is among their builds
# and their build script needs LIBGHOSTTY_VT_DIR (issue #2538 M1).
WIRED_LANES = {
    "libghostty-spike.yml:spike-libghostty-linux",
    "libghostty-spike.yml:spike-libghostty-macos",
    "release-build.yml:binaries",
    "release-build.yml:binaries-arm",
    "release-build.yml:kit-linux",
    "release-build.yml:kit-macos",
    "release-build.yml:rehearsal-macos",
    "release.yml:stage-macos",
    "ci.yml:test",
    "ci.yml:darwin-check",
    "ci.yml:build-tests",
    "ci.yml:doctests",
    "ci.yml:feature-matrix",
    "ci.yml:udeps",
    "gate-tests.yml:tests",
    "ci.yml:platform-contracts",
    "ci.yml:worker-contracts-arm",
    "ci.yml:macos-tier",
    "ci.yml:macos-release-build",
    "ci.yml:macos-package",
    "ci.yml:test-selection",
    "ci.yml:systemd-supervision",
    "ci.yml:test-selection-audit",
    "ci.yml:release-build",
    "ci.yml:ts-drift",
    "ci.yml:hermes-package",
    "ci.yml:pi-package",
    "ci.yml:codex-package",
    "ci.yml:claude-package",
    "ci.yml:hermes-compatibility-macos",
    "ci.yml:build-bins",
    "ci.yml:build-xtask",
    "ci.yml:sdk-macos",
    # Both build the core checkout of a plugin repository; the action lives in
    # that checkout (`core/.github/actions/...`).
    "plugin-ci.yml:check",
    "release-evidence.yml:rows",
    "release.yml:docs-gate",
    "release.yml:sdk-gate",
    "release.yml:verify-macos",
}
# Jobs that never link the library.
EXEMPT_LANES = {
    "libghostty-spike.yml:spike-linux",
    # These build xtask with `--no-default-features` (the vt100 product), so
    # they never link the library and must not restore its cache entry either:
    # `assemble` holds the signing secret and plugin-release's rule is "no
    # cache is restored" (issue #2538 P3b).
    "release-evidence.yml:assemble",
    "release-evidence.yml:assemble-rehearsal",
    "release-evidence.yml:plugin-lock",
    # These run the run's prebuilt, library-free `xtask-bin-<runner>` of
    # release-build.yml's `xtask` job, which builds it without the default
    # features (issue #2786): none of them links the library or restores its
    # cache entry (`packages` packs the SDK tarballs with Bun, `smoke` only
    # runs the archives).
    "release-build.yml:packages",
    "release-build.yml:xtask",
    "release-evidence.yml:smoke",
    "plugin-release.yml:build",
    # These compile nothing: they run the prebuilt `xtask-bin` of
    # `build-xtask`, which links the library statically (issue #2756).
    "ci.yml:docs",
    "ci.yml:package-selection",
    "ci.yml:package-version-bump",
}
# The vt100 fallback lane builds `--no-default-features` on purpose: it must
# NOT have the action step, it proves the no-Zig, no-C-library product.
FALLBACK_LANES = {
    "ci.yml:terminal-vt100-fallback",
}
# Jobs that compile pohunek crates and get the library when `pohunek-terminal`
# links it (the default screen model switch of issue #2538). Moving a job to
# WIRED_LANES is the same change that adds the action to it; the list is empty
# because the library is the default model now.
PENDING_LANES = set()

ZIG_VERSION = "9.9.9"


def pin():
    return tomllib.loads(PIN.read_text())


def workflow_jobs():
    """{"workflow.yml:job": parsed steps} for every workflow job that has steps."""
    found = {}
    for path in sorted(WORKFLOWS.glob("*.yml")):
        text = path.read_text()
        if "jobs:\n" not in text:
            continue
        for name in re.findall(r"(?m)^  ([A-Za-z0-9_-]+):\n", text.split("jobs:\n", 1)[1]):
            try:
                found[f"{path.name}:{name}"] = harness.job_steps(text, name)
            except AssertionError:
                continue
    return found


class PinTests(unittest.TestCase):
    def test_zig_version_and_sha256_equal_the_workflow_pins(self):
        zig = pin()["zig"]
        for name in ("ci.yml", "pinned-cache-offline.yml"):
            env = harness.workflow_env((WORKFLOWS / name).read_text())
            with self.subTest(workflow=name):
                self.assertEqual(env["ZIG_VERSION"], zig["version"])
                self.assertEqual(env["ZIG_SHA256"], zig["linux_x86_64_sha256"])

    def test_every_release_target_has_a_zig_target(self):
        release = (WORKFLOWS / "release-build.yml").read_text()
        wanted = set(re.findall(r"(?m)^\s+- target: (\S+)$", release)) | {"aarch64-apple-darwin"}
        self.assertTrue({"x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl"} <= wanted, wanted)
        self.assertLessEqual(wanted, set(pin()["targets"]))

    def test_the_macos_zig_target_carries_the_release_deployment_target(self):
        deployment = (ROOT / "packaging" / "macos" / "DEPLOYMENT_TARGET").read_text().strip()
        self.assertTrue(pin()["targets"]["aarch64-apple-darwin"].endswith(f"macos.{deployment}"))

    def test_the_download_hosts_of_the_pin_are_offline_in_the_proof(self):
        env = harness.workflow_env((WORKFLOWS / "pinned-cache-offline.yml").read_text())
        offline = set(env["OFFLINE_HOSTS"].split())
        for section in ("source", "deps"):
            self.assertIn(urlparse(pin()[section]["url"]).hostname, offline)

    def test_the_size_limit_is_three_mebibytes(self):
        self.assertEqual(pin()["limits"]["max_stripped_size_delta_bytes"], 3 << 20)

    def test_the_scripts_read_the_pin_next_to_them(self):
        for name in ("libghostty-vt-size-gate", "build-libghostty-vt"):
            self.assertIn('"libghostty-vt.pin.toml"', (SCRIPTS / name).read_text())


class LaneGuardTests(unittest.TestCase):
    """Every job that compiles pohunek crates provides the library, or is a
    listed lane that does not yet."""

    def lanes(self):
        lanes = {}
        for job, steps in workflow_jobs().items():
            body = "\n".join(str(step.get("run", "")) for step in steps)
            if CARGO_LANE.search(body):
                lanes[job] = any(step.get("uses") in ACTIONS_USED for step in steps)
        return lanes

    def test_every_cargo_lane_is_classified(self):
        lanes = self.lanes()
        classified = WIRED_LANES | EXEMPT_LANES | FALLBACK_LANES | PENDING_LANES
        self.assertEqual(set(lanes) - classified, set(), "a new cargo lane: add the libghostty-vt action or list it")
        self.assertEqual(classified - set(lanes), set(), "a listed lane that no longer exists")

    def test_wired_lanes_use_the_action_and_the_others_do_not(self):
        lanes = self.lanes()
        for job in sorted(WIRED_LANES):
            with self.subTest(job=job):
                self.assertTrue(lanes[job], f"{job} does not use a libghostty-vt action")
        for job in sorted(EXEMPT_LANES | FALLBACK_LANES | PENDING_LANES):
            with self.subTest(job=job):
                self.assertFalse(lanes[job], f"{job} uses the action: move it to WIRED_LANES")

    def test_the_action_runs_before_the_first_all_features_cargo_command(self):
        # A lane whose cargo commands pass --all-features compile
        # pohunek-terminal-ghostty-sys's build script, which fails without
        # LIBGHOSTTY_VT_DIR, so the action step must precede the first such
        # command (issue #2602).
        jobs = workflow_jobs()
        for job in sorted(WIRED_LANES):
            steps = jobs[job]
            action = [i for i, step in enumerate(steps) if step.get("uses") in ACTIONS_USED]
            all_features = [
                i
                for i, step in enumerate(steps)
                if CARGO_LANE.search(str(step.get("run", "")))
                and "--all-features" in str(step.get("run", ""))
            ]
            with self.subTest(job=job):
                self.assertTrue(action, f"{job} has no libghostty-vt action step")
                if all_features:
                    self.assertLess(
                        min(action),
                        min(all_features),
                        f"{job} provides the library after its first --all-features cargo command",
                    )

    def test_the_linux_lanes_build_the_target_they_link(self):
        jobs = workflow_jobs()
        expected = {
            "release-build.yml:binaries": "${{ matrix.target }}",
            "release-build.yml:kit-linux": "${{ env.TARGET }}",
        }
        for job, target in expected.items():
            steps = [step for step in jobs[job] if step.get("uses") == LIBRARY_ACTION]
            with self.subTest(job=job):
                self.assertEqual([step["with"]["target"] for step in steps], [target])
                self.assertRegex(str(steps[0].get("timeout-minutes")), r"^\d+$")

        # The arm64 lanes download the cross-built library of the matrix
        # target through the arm64 action (issue #2557).
        arm_expected = {
            "release-build.yml:binaries-arm": (
                "libghostty-vt-${{ matrix.target }}-release-build", "${{ matrix.target }}"
            ),
            "ci.yml:worker-contracts-arm": (
                "libghostty-vt-aarch64-unknown-linux-gnu-ci", "aarch64-unknown-linux-gnu"
            ),
        }
        for job, (artifact, target) in arm_expected.items():
            steps = [step for step in jobs[job] if step.get("uses") == ARM_ACTION]
            with self.subTest(job=job):
                self.assertEqual(
                    [(step["with"]["artifact"], step["with"]["target"]) for step in steps],
                    [(artifact, target)],
                )
                self.assertRegex(str(steps[0].get("timeout-minutes")) or "", r"^\d+$")

    def test_the_release_gate_provides_the_library_before_its_first_cargo_step(self):
        # Closes #2602: gate-tests.yml (the release gate and the nightly) runs
        # `--all-features`, whose pohunek-terminal-ghostty-sys build script
        # needs LIBGHOSTTY_VT_DIR, so the action must sit between the checkout
        # and the first cargo command.
        steps = workflow_jobs()["gate-tests.yml:tests"]
        checkouts = [i for i, s in enumerate(steps) if str(s.get("uses", "")).startswith("actions/checkout@")]
        provides = [i for i, s in enumerate(steps) if s.get("uses") == LIBRARY_ACTION]
        cargo = [i for i, s in enumerate(steps) if CARGO_LANE.search(str(s.get("run", "")))]
        self.assertEqual(len(provides), 1, "gate-tests.yml:tests must run the libghostty-vt action")
        self.assertTrue(checkouts, "no checkout step")
        self.assertTrue(cargo, "no cargo step")
        self.assertLess(max(checkouts), provides[0])
        self.assertLess(provides[0], min(cargo))
        step = steps[provides[0]]
        self.assertEqual(step["with"]["target"], "x86_64-unknown-linux-gnu")
        self.assertRegex(str(step.get("timeout-minutes")), r"^\d+$")

    def test_the_macos_lanes_download_the_cross_built_library_of_their_workflow(self):
        jobs = workflow_jobs()
        artifacts = {
            "release-build.yml:kit-macos": "libghostty-vt-darwin-release-build",
            "release-build.yml:rehearsal-macos": "libghostty-vt-darwin-release-build",
            "release.yml:stage-macos": "libghostty-vt-darwin-release",
        }
        producers = {"release-build.yml": "libghostty-cross", "release.yml": "libghostty-darwin"}
        for job, artifact in artifacts.items():
            steps = [step for step in jobs[job] if step.get("uses") == MACOS_ACTION]
            with self.subTest(job=job):
                self.assertEqual([step["with"]["artifact"] for step in steps], [artifact])
                producer = f"{job.split(':')[0]}:{producers[job.split(':')[0]]}"
                uploads = [
                    step for step in jobs[producer]
                    if str(step.get("uses", "")).startswith("actions/upload-artifact@")
                    and (step.get("with") or {}).get("name") == artifact
                ]
                self.assertEqual(len(uploads), 1)

    def test_the_macos_jobs_need_their_producer(self):
        for name, producer, jobs in (
            ("release-build.yml", "libghostty-cross", ("kit-macos", "rehearsal-macos")),
            ("release.yml", "libghostty-darwin", ("stage-macos",)),
        ):
            text = (WORKFLOWS / name).read_text()
            for job in jobs:
                block = re.search(rf"(?ms)^  {job}:\n(.*?)(?=^  [A-Za-z0-9_-]+:\n|\Z)", text).group(1)
                with self.subTest(workflow=name, job=job):
                    self.assertRegex(block, rf"(?m)^    needs: \[[^\]]*\b{producer}\b")


class ReleaseHostToolTests(unittest.TestCase):
    """A release leg's host tools never link the matrix target's library.

    On a cross leg LIBGHOSTTY_VT_DIR names the matrix target (musl) while a host
    tool builds for the host, and the build script of
    pohunek-terminal-ghostty-sys refuses that mismatch. v0.46.0 failed exactly
    there: the `xtask` alias is `run -p xtask --`, so `cargo xtask package build`
    inside `scripts/build-hermes-package` enabled the product's default
    `libghostty` feature (issue #2765). The Hermes verification itself stays on
    every leg; only the host tool drops the feature.
    """

    # The release workflows whose legs run these scripts, as host tools.
    RELEASE_WORKFLOWS = {"release-build.yml", "release.yml"}
    SCRIPT_REFERENCE = re.compile(r"scripts/([A-Za-z0-9._-]+)")
    XTASK_BUILD = re.compile(r"\bcargo\s+(?:xtask|run\s+-p\s+xtask)\b[^\n]*")

    def scripts_run_by_a_release_workflow(self):
        """{path: name} for the `scripts/<name>` a release step runs.

        Comment lines are dropped, so a workflow prose mention of a script (for
        example `scripts/release` in the header) does not pull it in.
        """
        found = {}
        for job, steps in workflow_jobs().items():
            if job.split(":")[0] not in self.RELEASE_WORKFLOWS:
                continue
            for step in steps:
                body = "\n".join(
                    line
                    for line in str(step.get("run", "")).splitlines()
                    if not line.lstrip().startswith("#")
                )
                for name in self.SCRIPT_REFERENCE.findall(body):
                    path = SCRIPTS / name
                    if path.is_file():
                        found[path] = name
        return found

    def test_a_release_script_builds_its_host_xtask_without_the_library(self):
        scripts = self.scripts_run_by_a_release_workflow()
        self.assertIn(
            "build-hermes-package",
            scripts.values(),
            "the Hermes package builder is not among the scanned scripts: the guard would be vacuous",
        )
        invocations = 0
        for path, name in sorted(scripts.items()):
            for number, line in enumerate(path.read_text().splitlines(), start=1):
                if line.lstrip().startswith("#"):
                    continue
                for match in self.XTASK_BUILD.finditer(line):
                    invocations += 1
                    with self.subTest(script=name, line=number):
                        self.assertIn(
                            "--no-default-features",
                            match.group(0),
                            f"{name}:{number} builds xtask with the product's libghostty feature, "
                            "which fails on a cross release leg where LIBGHOSTTY_VT_DIR names the matrix target",
                        )
        self.assertGreater(invocations, 0, "no xtask invocation in the scripts a release workflow runs")


class WorkflowWiringTests(unittest.TestCase):
    def test_the_spike_builds_through_the_shared_action_only(self):
        text = (WORKFLOWS / "libghostty-spike.yml").read_text()
        self.assertNotIn("ZIG_VERSION", text)
        self.assertNotIn("setup-zig", text)
        self.assertNotIn("--fetch", text)
        self.assertNotIn("spikes/libghostty-vt/libghostty-vt.pin.toml", text)
        steps = harness.job_steps(text, "spike-libghostty-linux")
        targets = [step["with"]["target"] for step in steps if step.get("uses") == LIBRARY_ACTION]
        self.assertEqual(targets, ["x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl", "aarch64-apple-darwin"])

    def test_the_producer_workflow_saves_the_entries_on_main(self):
        text = (WORKFLOWS / "libghostty-vt.yml").read_text()
        self.assertRegex(text, r"(?m)^  push:\n    branches: \[main\]$")
        library = harness.job_steps(text, "library")
        self.assertEqual([step["with"]["target"] for step in library if step.get("uses") == LIBRARY_ACTION], ["${{ matrix.target }}"])
        matrix = set(re.findall(r"(?m)^          - (\S+)$", text.split("  macos:", 1)[0]))
        self.assertEqual(matrix, set(pin()["targets"]))
        macos = harness.job_steps(text, "macos")
        self.assertTrue(any(step.get("uses") == MACOS_ACTION for step in macos))
        self.assertTrue(any("libghostty-vt-size-gate" in str(step.get("run", "")) for step in macos))

    def test_the_offline_proof_runs_in_both_workflows(self):
        proof = (WORKFLOWS / "pinned-cache-offline.yml").read_text()
        producer = (WORKFLOWS / "libghostty-vt.yml").read_text()
        self.check_offline_job(proof, "libghostty-vt")
        self.check_offline_job(producer, "offline", populate=True)
        # On a pull request the proof of pinned-cache-offline.yml would read
        # entries no main run has saved; the producer workflow proves it in
        # its own run, after the job that saved them.
        block = re.search(r"(?ms)^  libghostty-vt:\n(.*?)(?=^  [A-Za-z0-9_-]+:\n|\Z)", proof).group(1)
        self.assertRegex(block, r"(?m)^    if: \$\{\{ github\.event_name != 'pull_request' \}\}$")
        block = re.search(r"(?ms)^  offline:\n(.*?)(?=^  [A-Za-z0-9_-]+:\n|\Z)", producer).group(1)
        self.assertRegex(block, r"(?m)^    needs: library$")
        self.assertEqual(
            harness.workflow_env(producer)["OFFLINE_HOSTS"], harness.workflow_env(proof)["OFFLINE_HOSTS"]
        )

    def test_the_producer_and_the_spike_gate_watch_every_build_input(self):
        producer = (WORKFLOWS / "libghostty-vt.yml").read_text()
        for path in (
            ".github/actions/libghostty-vt-macos/**",
            "spikes/libghostty-vt/scripts/measure",
            "scripts/libghostty-vt.pin.toml",
        ):
            self.assertEqual(producer.count(f"      - {path}\n"), 2, path)
        spike = (WORKFLOWS / "libghostty-spike.yml").read_text()
        # The macOS action is a build input of the macOS jobs: a pull request
        # that touches only it must start the workflow (issue #2578). The
        # gate regex above checks the job bodies; this checks the trigger.
        paths = re.search(r"(?ms)^  pull_request:\n    paths:\n((?:      (?:- \S+|#).*\n)+)", spike)
        self.assertIsNotNone(paths, spike)
        self.assertIn("- .github/actions/libghostty-vt-macos/**\n", paths.group(1))
        gate = re.search(r"grep -Eq '(.*)'; then", spike).group(1)
        for path in (
            "scripts/libghostty-vt.pin.toml",
            "scripts/build-libghostty-vt",
            "scripts/libghostty-vt-abi-probe.c",
            ".github/actions/libghostty-vt/action.yml",
            ".github/actions/libghostty-vt-macos/action.yml",
        ):
            self.assertRegex(path, gate)

    def check_offline_job(self, text, job, populate=False):
        steps = harness.job_steps(text, job)
        offline = [i for i, step in enumerate(steps) if "pinned-cache-offline apply" in str(step.get("run", ""))]
        calls = [i for i, step in enumerate(steps) if step.get("uses") == LIBRARY_ACTION]
        self.assertEqual(len(offline), 1)
        if populate:
            # An online forced build before the hosts go offline puts the Zig
            # and tarball entries in place under every cache state of `library`.
            self.assertEqual(len(calls), 3)
            self.assertLess(calls[0], offline[0])
            self.assertEqual(steps[calls[0]]["with"]["force-build"], "true")
            calls = calls[1:]
        self.assertEqual(len(calls), 2)
        self.assertLess(offline[0], min(calls))
        restore, rebuild = (steps[i] for i in calls)
        self.assertNotIn("force-build", restore["with"])
        self.assertEqual(rebuild["with"]["force-build"], "true")
        last = steps[-1]
        self.assertEqual(last["name"], "Require a hit for every restore")
        self.assertNotIn("if", last)
        self.assertEqual(
            last["env"]["HITS"],
            f"library=${{{{ steps.{restore['id']}.outputs.hit }}}} "
            f"zig=${{{{ steps.{rebuild['id']}.outputs.zig-hit }}}} "
            f"tarballs=${{{{ steps.{rebuild['id']}.outputs.tarballs-hit }}}}",
        )

    def test_the_release_attests_the_pin_record(self):
        build = (WORKFLOWS / "release-build.yml").read_text()
        steps = harness.job_steps(build, "libghostty-cross")
        uploads = [
            step["with"]["name"] for step in steps if str(step.get("uses", "")).startswith("actions/upload-artifact@")
        ]
        self.assertIn("libghostty-vt-evidence", uploads)
        self.assertTrue(any("--evidence" in str(step.get("run", "")) for step in steps))
        evidence = (WORKFLOWS / "release-evidence.yml").read_text()
        attest = harness.job_steps(evidence, "attest")
        downloads = [
            (step.get("with") or {}).get("name") for step in attest
            if str(step.get("uses", "")).startswith("actions/download-artifact@")
        ]
        self.assertIn("libghostty-vt-evidence", downloads)


def tar_xz(members):
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w:xz") as archive:
        for name, body in members.items():
            info = tarfile.TarInfo(name)
            info.size = len(body)
            info.mode = 0o755
            archive.addfile(info, io.BytesIO(body))
    return buffer.getvalue()


def source_tarball(version, suffix):
    """A gzip tarball that unpacks to `libghostty-vt-<version><suffix>/`."""
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w:gz") as archive:
        directory = tarfile.TarInfo(f"libghostty-vt-{version}{suffix}")
        directory.type = tarfile.DIRTYPE
        directory.mode = 0o755
        archive.addfile(directory)
        body = b"content\n"
        info = tarfile.TarInfo(f"libghostty-vt-{version}{suffix}/build.zig")
        info.size = len(body)
        archive.addfile(info, io.BytesIO(body))
    return buffer.getvalue()


def fake_zig(state):
    """A zig that prints the test version and writes the files a real build writes."""
    return f"""#!/bin/sh
echo "zig $1" >> "{state}/zig-calls.log"
case "$1" in
  version) echo {ZIG_VERSION} ;;
  build)
    prefix=""
    while [ $# -gt 0 ]; do case "$1" in --prefix) prefix="$2"; shift 2 ;; *) shift ;; esac; done
    mkdir -p "$prefix/lib" "$prefix/include/ghostty"
    echo "!<arch>" > "$prefix/lib/libghostty-vt.a"
    echo "/* header */" > "$prefix/include/ghostty/vt.h" ;;
  cc)
    out=""
    while [ $# -gt 0 ]; do case "$1" in -o) out="$2"; shift 2 ;; *) shift ;; esac; done
    printf '#!/bin/sh\\necho GHOSTTY_CELL_SIZE=16\\n' > "$out"
    chmod +x "$out" ;;
  *) exit 2 ;;
esac
"""


class ActionScenarioTests(unittest.TestCase):
    TARGET = "x86_64-unknown-linux-gnu"

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.cache = harness.FakeCache()
        root = Path(self.tmp.name)
        self.sources = root / "sources"
        self.sources.mkdir()
        version = pin()["library"]["version"]
        source = source_tarball(version, "")
        deps = source_tarball(version, "-deps")
        self.source_path = self.sources / f"libghostty-vt-{version}.tar.gz"
        self.deps_path = self.sources / f"libghostty-vt-{version}-deps.tar.gz"
        self.source_path.write_bytes(source)
        self.deps_path.write_bytes(deps)
        self.pin_text = self.fixture_pin(source, deps)

    def fixture_pin(self, source, deps):
        """The real pin with the Zig version, the tarball URLs and their hashes of the fixtures.

        The Zig archive hash is patched per runner in `prepare`: the fake zig
        embeds the runner's state directory.
        """
        real = pin()
        text = PIN.read_text()
        replacements = [
            (f'version = "{real["zig"]["version"]}"', f'version = "{ZIG_VERSION}"'),
            (real["source"]["url"], self.source_path.as_uri()),
            (real["source"]["sha256"], hashlib.sha256(source).hexdigest()),
            (real["deps"]["url"], self.deps_path.as_uri()),
            (real["deps"]["sha256"], hashlib.sha256(deps).hexdigest()),
        ]
        for old, new in replacements:
            self.assertIn(old, text)
            text = text.replace(old, new)
        return text

    def runner(self):
        return harness.Harness(self.tmp.name, self.cache, {"TMPDIR": str(Path(self.tmp.name) / "tmp")})

    def prepare(self, runner):
        """Put the scripts, the test pin and the fake Zig release on a fresh runner."""
        (Path(self.tmp.name) / "tmp").mkdir(exist_ok=True)
        scripts = runner.workspace / "scripts"
        scripts.mkdir()
        for name in ("build-libghostty-vt", "libghostty-vt-abi-probe.c"):
            shutil.copy2(SCRIPTS / name, scripts / name)
        archive = tar_xz({f"zig-x86_64-linux-{ZIG_VERSION}/zig": fake_zig(runner.state).encode()})
        (runner.state / "downloads" / f"zig-x86_64-linux-{ZIG_VERSION}.tar.xz").write_bytes(archive)
        text = self.pin_text.replace(
            pin()["zig"]["linux_x86_64_sha256"], hashlib.sha256(archive).hexdigest()
        )
        (scripts / "libghostty-vt.pin.toml").write_text(text)

    def provide(self, runner, **inputs):
        return runner.run_action(".github/actions/libghostty-vt", {"target": self.TARGET, **inputs})

    def zig_calls(self, runner):
        log = runner.state / "zig-calls.log"
        return log.read_text().splitlines() if log.exists() else []

    def populate(self):
        miss = self.runner()
        self.prepare(miss)
        outputs = self.provide(miss)
        return miss, outputs

    def test_a_miss_builds_and_saves_and_a_later_hit_restores_without_zig_or_a_download(self):
        miss, outputs = self.populate()
        self.assertEqual((outputs["hit"], outputs["zig-hit"], outputs["tarballs-hit"]), ("false", "false", "false"))
        self.assertIn("zig build", self.zig_calls(miss))
        keys = sorted(key for key, _ in self.cache.saves)
        self.assertEqual(len(keys), 3, keys)
        self.assertTrue(any(key.startswith("pinned-zig-") for key in keys))
        self.assertTrue(any(key.startswith("libghostty-vt-tarballs-") for key in keys))
        self.assertTrue(any(key.startswith(f"libghostty-vt-Linux-{self.TARGET}-") for key in keys))
        directory = Path(outputs["dir"])
        info = (directory / "BUILD_INFO").read_text()
        self.assertIn(f"rust_target={self.TARGET}", info)
        self.assertIn("archive_sha256=", info)
        self.assertIn(f"LIBGHOSTTY_VT_DIR={directory}", miss.github_env.read_text())

        # Both tarball sources are gone and the network is off: the hit needs neither.
        self.source_path.unlink()
        self.deps_path.unlink()
        hit = self.runner()
        hit.offline()
        self.prepare(hit)
        again = self.provide(hit)
        self.assertEqual(again["hit"], "true")
        self.assertEqual(again["dir"], outputs["dir"])
        self.assertEqual(self.zig_calls(hit), [])
        self.assertEqual(hit.calls("curl"), [])
        self.assertEqual(len(self.cache.saves), 3)
        self.assertIn("verified", hit.output())

    def test_a_forced_rebuild_runs_from_the_cached_zig_and_tarballs_alone(self):
        self.populate()
        saved = len(self.cache.saves)
        self.source_path.unlink()
        self.deps_path.unlink()
        offline = self.runner()
        offline.offline()
        self.prepare(offline)
        outputs = self.provide(offline, **{"force-build": "true"})
        self.assertEqual((outputs["hit"], outputs["zig-hit"], outputs["tarballs-hit"]), ("false", "true", "true"))
        self.assertEqual(offline.calls("curl"), [])
        self.assertTrue(any(call.startswith("zig build") for call in self.zig_calls(offline)))
        self.assertEqual(len(self.cache.saves), saved)

    def test_a_cached_library_that_differs_from_its_build_info_fails_the_step(self):
        self.populate()
        key, path = next(entry for entry in self.cache.saves if entry[0].startswith("libghostty-vt-Linux-"))
        files = {}
        with tarfile.open(fileobj=io.BytesIO(self.cache.entries[(key, path)])) as archive:
            for member in archive.getmembers():
                if member.isfile():
                    files[member.name] = archive.extractfile(member).read()
        files["lib/libghostty-vt.a"] = b"not the built archive"
        self.cache.replace(key, path, files)
        hit = self.runner()
        hit.offline()
        self.prepare(hit)
        with self.assertRaises(harness.StepFailed) as raised:
            self.provide(hit)
        self.assertIn("libghostty-vt.a", raised.exception.output)

    def test_a_target_without_a_pinned_zig_target_fails_before_any_cache_access(self):
        runner = self.runner()
        self.prepare(runner)
        with self.assertRaises(harness.StepFailed) as raised:
            runner.run_action(".github/actions/libghostty-vt", {"target": "riscv64-unknown-linux-gnu"})
        self.assertIn("no Zig target", raised.exception.output)
        self.assertEqual(self.cache.restores, [])

    def test_a_tarball_with_the_wrong_hash_fails_the_download(self):
        self.source_path.write_bytes(b"tampered")
        runner = self.runner()
        self.prepare(runner)
        with self.assertRaises(harness.StepFailed) as raised:
            self.provide(runner)
        self.assertIn("sha256 mismatch", raised.exception.output)
        self.assertEqual([key for key, _ in self.cache.saves if "tarballs" in key], [])


class SizeGateTests(unittest.TestCase):
    def gate(self, delta, limit=None):
        with tempfile.TemporaryDirectory() as tmp:
            measurements = Path(tmp) / "measurements.json"
            measurements.write_text(
                json.dumps({"target": "aarch64-apple-darwin", "size_probe": {"delta_stripped_bytes": delta}})
            )
            command = [sys.executable, "-I", str(SCRIPTS / "libghostty-vt-size-gate"), "--measurements", str(measurements)]
            if limit is not None:
                pin_file = Path(tmp) / "pin.toml"
                pin_file.write_text(f"[limits]\nmax_stripped_size_delta_bytes = {limit}\n")
                command += ["--pin", str(pin_file)]
            return subprocess.run(command, capture_output=True, text=True, timeout=60)

    def test_growth_up_to_the_pinned_limit_passes_and_above_it_fails(self):
        limit = pin()["limits"]["max_stripped_size_delta_bytes"]
        passed = self.gate(limit)
        self.assertEqual(passed.returncode, 0, passed.stderr)
        self.assertIn("limit 3145728 B", passed.stdout)
        failed = self.gate(limit + 1)
        self.assertEqual(failed.returncode, 1)
        self.assertIn(f"grows by {limit + 1} B", failed.stderr)

    def test_the_limit_comes_from_the_pin_file(self):
        self.assertEqual(self.gate(10, limit=10).returncode, 0)
        self.assertEqual(self.gate(11, limit=10).returncode, 1)


if __name__ == "__main__":
    unittest.main()
