"""Scenarios for the plugin proof protocol of #1618.

Two halves:

- the release-evidence.yml structure: the lock gate, the staged candidate
  prerelease, the dispatch job with the App token, the wait and collect step,
  the `if: always()` cleanup and the verdict entries of each mode. The file is
  read as text, so a missing job or a dropped mode entry fails here;
- `scripts/release-workflow/prove-plugins` against a stand-in `gh`: a
  successful proof of one locked plugin, a retried 5xx dispatch, a named 404
  and a named 403, a timeout that cancels the remote run, and evidence that
  disagrees with the core commit.

Expected values come from the fixture lock, the fixture kit digests and the
protocol as the issue states it, never from the script under test.
"""

import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest
import zipfile

import yaml

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github" / "workflows" / "release-evidence.yml"
SCRIPT = ROOT / "scripts" / "release-workflow" / "prove-plugins"

CORE_VERSION = "0.46.0"
CORE_COMMIT = "0123456789abcdef0123456789abcdef01234567"
KIT_TAG = "rc-v0.46.0-1234-1"
KIT_SHA_LINUX = "a" * 64
KIT_SHA_MACOS = "b" * 64
PACKAGE = "pohunek.runtime.muse"
PLATFORMS = ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"]

FAKE_GH = r'''#!/usr/bin/env python3
import json, os, pathlib, sys

plan = json.load(open(os.environ["FAKE_GH_PLAN"]))
with open(os.environ["FAKE_GH_LOG"], "a") as log:
    log.write(json.dumps(sys.argv[1:]) + "\n")
with open(os.environ["FAKE_GH_LOG"] + ".tokens", "a") as tokens:
    tokens.write(json.dumps([sys.argv[1], os.environ.get("GH_TOKEN")]) + "\n")
state_path = pathlib.Path(os.environ["FAKE_GH_STATE"])
state = json.loads(state_path.read_text()) if state_path.exists() else {}


def save():
    state_path.write_text(json.dumps(state))


def take(name, default=None):
    queue = plan.get(name, [])
    if not isinstance(queue, list) or not queue:
        return default
    entry = state.get(name, 0)
    value = queue[min(entry, len(queue) - 1)]
    state[name] = entry + 1
    save()
    return value


args = sys.argv[1:]
if not args:
    sys.exit(2)

if args[0] == "api":
    method = "GET"
    url = ""
    body = ""
    index = 1
    while index < len(args):
        arg = args[index]
        if arg == "--method":
            method = args[index + 1]
            index += 2
        elif arg == "--input":
            body = sys.stdin.read()
            index += 2
        elif arg in ("--include", "--jq"):
            index += 1 if arg == "--include" else 2
            if arg == "--jq":
                query = args[index - 1]
        else:
            url = arg
            index += 1
    if "/dispatches" in url:
        answer = take("dispatch")
        pathlib.Path(os.environ["FAKE_GH_STATE"] + ".body").write_text(body)
        if answer["status"] == 200:
            print("HTTP/2.0 200 OK")
            print()
            print(json.dumps(answer.get("body", {})))
            sys.exit(0)
        print("HTTP/2.0 {} {}".format(answer["status"], answer.get("reason", "error")))
        print()
        print(json.dumps(answer.get("body", {"message": "failed"})))
        sys.exit(1)
    if url.endswith("/cancel"):
        state["cancelled"] = url
        save()
        print("{}")
        sys.exit(0)
    if "/contents/" in url:
        answer = take("contents", {"status": 404})
        print("HTTP/2.0 {} {}".format(answer["status"], answer.get("reason", "")))
        print()
        print(json.dumps(answer.get("body", {"message": "Not Found"})))
        sys.exit(0 if answer["status"] == 200 else 1)
    if "/actions/runs/" in url and url.endswith("/artifacts"):
        print(json.dumps(plan.get("artifacts", {"artifacts": []})))
        sys.exit(0)
    if "/actions/artifacts/" in url and url.endswith("/zip"):
        sys.stdout.buffer.write(pathlib.Path(plan["artifact_zip"]).read_bytes())
        sys.stdout.buffer.flush()
        sys.exit(0)
    if "/actions/runs/" in url:
        answer = take("runs", {"status": "completed", "conclusion": "success"})
        print(json.dumps(answer))
        sys.exit(0)
    print("{}")
    sys.exit(0)

if args[0] == "attestation":
    sys.exit(take("attestation", 0))

if args[0] == "release":
    target = args[args.index("--dir") + 1]
    pattern = args[args.index("--pattern") + 1]
    pathlib.Path(target, pattern).write_bytes(plan["asset"].encode())
    sys.exit(0)

sys.exit(2)
'''


class WorkflowTests(unittest.TestCase):
    """The protocol as release-evidence.yml states it."""

    @classmethod
    def setUpClass(cls):
        cls.text = WORKFLOW.read_text()

    def job(self, name):
        """The block of one job, from its name to the next job at that indent."""
        start = self.text.index("\n  {}:\n".format(name))
        match = re.search(r"\n  [a-z-]+:\n", self.text[start + 1 :])
        end = start + 1 + match.start() if match else len(self.text)
        return self.text[start:end]

    def test_the_lock_gate_the_stage_the_proof_and_the_cleanup_exist(self):
        for name in ("plugin-lock", "stage", "prove", "cleanup-stage"):
            with self.subTest(job=name):
                self.assertIn("\n  {}:\n".format(name), self.text)

    def test_the_lock_gate_runs_the_lock_check_and_fails_without_the_kit_app(self):
        job = self.job("plugin-lock")
        self.assertIn("plugin lock-check", job)
        self.assertIn("PLUGIN_KIT_APP_ID", job)
        self.assertIn("set -euo pipefail", job)
        self.assertIn("exit 1", job)
        # The gate runs in a release and in the nightly rehearsal alike, so the
        # missing owner-side setup fails by name in both, not only in a release
        # (a nightly rehearsal proves nothing without the App either).
        self.assertNotIn("        if: ${{ inputs.mode == 'release' }}\n", job)
        self.assertIn("inputs.mode == 'release' || inputs.nightly == 'true'", job)

    def test_the_prover_app_is_read_where_its_environment_is_visible(self):
        # `RELEASE_PROVER_APP_ID` and its key are values of the
        # `plugin-release-prove` environment (owner setup, #1610). A job-level
        # `if:` is evaluated before the environment is applied and a job without
        # an environment cannot see it at all, so the names belong in the `prove`
        # job's steps and nowhere else: a gate that cannot see its variable is a
        # gate that is always false.
        prove = self.job("prove")
        self.assertIn("environment: plugin-release-prove", prove)
        self.assertIn("vars.RELEASE_PROVER_APP_ID", prove)
        self.assertIn("secrets.RELEASE_PROVER_APP_PRIVATE_KEY", prove)
        for name in ("plugin-lock", "stage", "cleanup-stage"):
            with self.subTest(job=name):
                self.assertNotIn("RELEASE_PROVER_APP", self.job(name))
        self.assertNotIn("PLUGIN_RELEASE_PROVER", self.text)
        # The stage gate reads only the repository variable, which a job-level
        # `if:` can see.
        self.assertIn(
            "needs.plugin-lock.result == 'success' && vars.PLUGIN_KIT_APP_ID != ''",
            self.job("stage"),
        )

    def test_the_stage_publishes_a_digest_pinned_attested_prerelease(self):
        job = self.job("stage")
        self.assertIn("environment: plugin-kit-publish", job)
        self.assertIn('tag="rc-v$VERSION-$RUN_ID-$RUN_ATTEMPT"', job)
        self.assertIn('tag="rc-rehearsal-$RUN_ID-$RUN_ATTEMPT"', job)
        self.assertIn("--prerelease", job)
        self.assertIn("--draft", job)
        self.assertIn("gh attestation verify", job)
        self.assertIn("release-evidence.yml", job)
        self.assertIn("--deny-self-hosted-runners", job)
        self.assertIn("SHA256SUMS", job)
        self.assertIn("kit_sha256_linux=", job)
        self.assertIn("kit_sha256_macos=", job)

    def test_the_proof_dispatches_every_locked_repository_at_its_locked_tag(self):
        job = self.job("prove")
        self.assertIn("environment: plugin-release-prove", job)
        self.assertIn("permission-actions: write", job)
        self.assertIn("owner: pohunekd", job)
        self.assertIn("scripts/release-workflow/prove-plugins run", job)
        self.assertIn("timeout-minutes: 150", job)
        self.assertIn("packaging/official-plugins.lock.json", job)

    def test_the_cleanup_deletes_the_staged_prerelease_after_either_outcome(self):
        job = self.job("cleanup-stage")
        self.assertIn("if: ${{ always()", job)
        self.assertIn("gh release delete", job)
        self.assertIn("--cleanup-tag", job)
        # Only a 404 means the revision is gone; any other read error must fail
        # the job instead of leaving an `rc-*` prerelease published.
        self.assertIn("404)", job)
        self.assertIn("so it may still be published", job)
        self.assertNotIn("gh release view", job)

    def test_the_assembly_requires_a_successful_proof(self):
        assemble = self.job("assemble")
        self.assertIn("needs: [rows, attest, plugin-lock, prove]", assemble)
        self.assertIn("needs.prove.result == 'success'", assemble)
        rehearsal = self.job("assemble-rehearsal")
        self.assertIn("needs: [rows, plugin-lock, prove]", rehearsal)

    def test_a_rehearsal_that_skips_the_protocol_still_assembles(self):
        # A job-level `if:` is never evaluated when a job it needs was skipped,
        # so a rehearsal whose `plugin-lock`/`prove` jobs do not run (a
        # main-tier or pull-request rehearsal) would skip the assembly the
        # verdict requires. `!cancelled()` breaks that cascade; the nightly
        # still needs a successful proof.
        rehearsal = self.job("assemble-rehearsal")
        self.assertIn(
            "if: ${{ !cancelled() && !contains(needs.*.result, 'failure') &&", rehearsal
        )
        self.assertIn(
            "inputs.mode == 'rehearsal' && (inputs.nightly != 'true' || needs.prove.result == 'success')",
            rehearsal,
        )
        # Every job that depends on a job it needs only conditionally must
        # guard against the skip cascade the same way.
        for name in ("stage", "prove", "smoke"):
            with self.subTest(job=name):
                self.assertIn("!cancelled()", self.job(name))

    def test_public_reads_of_a_plugin_repository_use_the_runs_own_token(self):
        # The prover App holds Actions only, so the two contents reads run under
        # the run's own token and the App token stays for dispatch, poll and
        # cancel (finding 15).
        prove = self.job("prove")
        self.assertIn("READ_TOKEN: ${{ github.token }}", prove)
        self.assertIn("steps.app.outcome != 'success'", prove)
        self.assertIn(
            "the pohunek-release-prover App must be installed here with Actions write",
            prove,
        )
        script = (ROOT / "scripts" / "release-workflow" / "prove-plugins").read_text()
        self.assertIn('GH_TOKEN="$(read_token)"', script)
        self.assertIn("with_read_token gh release download", script)
        self.assertIn("with_read_token gh attestation verify", script)

    def test_the_verdict_requires_the_protocol_of_each_mode(self):
        verdict = self.job("verdict")
        self.assertIn('"plugin-lock","stage","prove","cleanup-stage"', verdict)
        self.assertIn(
            'skipped: ["attest","assemble","attest-bundle","smoke-scenarios","attest-kit","plugin-lock","stage","prove","cleanup-stage"]',
            verdict,
        )

    def test_the_proof_is_inert_by_name_until_the_plugin_side_lands(self):
        # No locked plugin tag carries `release-proof.yml`, and a plugin tag is
        # immutable, so the protocol must say so instead of dispatching a run
        # that 404s. A release stops; a rehearsal records the protocol as inert.
        prove = self.job("prove")
        self.assertIn("prove-plugins check", prove)
        self.assertIn("packaging/official-plugins.lock.json", prove)
        self.assertIn('inert=true', prove)
        self.assertIn("steps.plugin_side.outputs.inert != 'true'", prove)
        self.assertIn("steps.plugin_side.outputs.inert == 'true'", prove)
        self.assertIn('status: "inert"', prove)
        self.assertIn("a release never publishes with an unproven locked plugin", prove)
        # The mint must not run when nothing is dispatched, and the App check
        # belongs to the same branch.
        self.assertIn(
            "- name: Mint the release prover token\n        id: app\n        if: ${{ steps.plugin_side.outputs.inert != 'true' }}",
            prove,
        )

    def test_the_verdict_names_the_proof_record_and_never_assumes_one(self):
        verdict = self.job("verdict")
        self.assertIn("plugin-proof-evidence", verdict)
        self.assertIn("name: Name the plugin proof status", verdict)
        self.assertIn("no plugin proof record in this mode", verdict)
        self.assertIn("nothing was dispatched and no plugin is claimed as proved", verdict)
        self.assertIn("a release never publishes with an unproven locked plugin", verdict)
        self.assertIn("unknown proof record status", verdict)
        # A mode that runs the protocol must never pass with a missing record:
        # the absence is a notice only where the protocol does not run.
        self.assertIn(
            "if [ \"$MODE\" = release ] || [ \"$NIGHTLY\" = true ]; then", verdict
        )
        self.assertIn("this mode runs the proof protocol but its record is missing", verdict)
        # And the download is attempted only where the record can exist, so a
        # pull-request rehearsal shows no failed download.
        self.assertNotIn("continue-on-error: true\n        uses: actions/download-artifact", verdict)
        self.assertIn(
            "if: ${{ !cancelled() && (inputs.mode == 'release' || inputs.nightly == 'true') }}",
            verdict,
        )


class PluginProofWorkflowTests(unittest.TestCase):
    """The reusable plugin-side workflow this repository ships (#1618 step 3)."""

    TEXT = (ROOT / ".github" / "workflows" / "plugin-proof.yml").read_text()
    DOCUMENT = yaml.safe_load(TEXT)

    def test_it_is_a_reusable_workflow_with_the_dispatched_inputs(self):
        # `on: workflow_call` with exactly the inputs the dispatch sends, so the
        # plugin repository's caller can pass them straight through.
        self.assertEqual(list(self.DOCUMENT[True]), ["workflow_call"])
        inputs = self.DOCUMENT[True]["workflow_call"]["inputs"]
        self.assertEqual(
            sorted(inputs),
            [
                "core_commit",
                "core_version",
                "correlation_id",
                "kit_sha256_linux",
                "kit_sha256_macos",
                "kit_tag",
                "package_sha256",
            ],
        )
        for name, spec in inputs.items():
            with self.subTest(input=name):
                self.assertTrue(spec["required"], name)

    def test_it_proves_both_locked_platforms_on_their_own_runners(self):
        job = self.DOCUMENT["jobs"]["prove"]
        platforms = {entry["platform"]: entry["runner"] for entry in job["strategy"]["matrix"]["include"]}
        self.assertEqual(
            platforms,
            {"x86_64-unknown-linux-gnu": "ubuntu-24.04", "aarch64-apple-darwin": "macos-15"},
        )
        self.assertFalse(job["strategy"]["fail-fast"])

    def test_it_checks_the_kit_by_digest_and_by_attestation(self):
        prove = self.DOCUMENT["jobs"]["prove"]
        steps = "\n".join(step.get("run", "") for step in prove["steps"])
        self.assertIn("gh release download", steps)
        self.assertIn('--repo "$KIT_REPO"', steps)
        self.assertIn("gh attestation verify", steps)
        self.assertIn("$CORE_REPO/.github/workflows/release-evidence.yml", steps)
        self.assertIn("--deny-self-hosted-runners", steps)
        self.assertIn("the kit bundle of $KIT_HOST has digest", steps)
        self.assertIn("the release asset has digest", steps)

    def test_the_merged_evidence_carries_what_core_verifies(self):
        job = self.DOCUMENT["jobs"]["evidence"]
        merge = next(step for step in job["steps"] if step.get("name") == "Merge the evidence")
        for key in (
            "correlation_id",
            "core_version",
            "core_commit",
            "kit_tag",
            "kit_sha256_linux",
            "kit_sha256_macos",
            "package_sha256",
            "platforms",
        ):
            with self.subTest(key=key):
                self.assertIn(key, merge["run"])
        upload = next(step for step in job["steps"] if step.get("name") == "Upload the release proof")
        self.assertEqual(upload["with"]["name"], "release-proof-${{ inputs.correlation_id }}")
        attest = next(step for step in job["steps"] if step.get("name") == "Attest the evidence")
        self.assertIn("attest-build-provenance", attest["uses"])

    def test_the_evidence_signer_is_this_repositorys_own_workflow(self):
        # Core verifies with `--signer-workflow <repo>/.github/workflows/release-proof.yml`
        # and `--source-ref refs/tags/<tag>`, so the merged evidence must be
        # attested by the plugin repository's caller, which this file documents.
        self.assertIn("release-proof.yml", self.TEXT)
        self.assertIn("uses: zajca/pohunek/.github/workflows/plugin-proof.yml@vX.Y.Z", self.TEXT)


class ProofTests(unittest.TestCase):
    """The dispatch, wait and collect protocol against a stand-in `gh`."""

    def fixture(self, **plan_overrides):
        directory = Path(self.enterContext(tempfile.TemporaryDirectory()))
        asset = "fixture archive\n"
        asset_sha256 = hashlib.sha256(asset.encode()).hexdigest()
        lock = {
            "schema_version": 1,
            "entries": [
                {
                    "repo": "pohunekd/plugin-muse-code",
                    "repo_id": 1001,
                    "tag": "v0.2.0",
                    "package_id": PACKAGE,
                    "runtime_id": "muse",
                    "version": "0.2.0",
                    "sha256": "sha256:" + asset_sha256,
                    "platforms": PLATFORMS,
                    "index_sequence": 1796558076,
                }
            ],
        }
        (directory / "lock.json").write_text(json.dumps(lock))
        evidence = {
            "schema_version": 1,
            "correlation_id": "1234-1-" + PACKAGE,
            "core_version": CORE_VERSION,
            "core_commit": CORE_COMMIT,
            "kit_tag": KIT_TAG,
            "kit_sha256_linux": "sha256:" + KIT_SHA_LINUX,
            "kit_sha256_macos": "sha256:" + KIT_SHA_MACOS,
            "package_id": PACKAGE,
            "package_version": "0.2.0",
            "package_sha256": "sha256:" + asset_sha256,
            "platforms": {platform: {"status": "pass"} for platform in PLATFORMS},
        }
        evidence.update(plan_overrides.pop("evidence", {}))
        artifact = directory / "artifact.zip"
        with zipfile.ZipFile(artifact, "w") as archive:
            archive.writestr("evidence.json", json.dumps(evidence))
        plan = {
            "dispatch": [{"status": 200, "body": {"workflow_run_id": 4242}}],
            "runs": [{"status": "completed", "conclusion": "success"}],
            "artifacts": {"artifacts": [{"id": 7, "name": "release-proof-1234-1-" + PACKAGE}]},
            "attestation": 0,
            "artifact_zip": str(artifact),
            "asset": asset,
        }
        plan.update(plan_overrides)
        (directory / "plan.json").write_text(json.dumps(plan))
        bin_dir = directory / "bin"
        bin_dir.mkdir()
        gh = bin_dir / "gh"
        gh.write_text(FAKE_GH)
        gh.chmod(0o755)
        return directory, bin_dir

    def two_plugins(self, directory, plan_overrides):
        # A second locked plugin, so the parallel dispatch and the cancel-on-first
        # -failure policy are observable: the fixture lock has one entry.
        lock = json.loads((directory / "lock.json").read_text())
        second = dict(lock["entries"][0])
        second.update(
            {
                "repo": "pohunekd/plugin-two",
                "repo_id": 1002,
                "tag": "v0.3.0",
                "package_id": "pohunek.runtime.two",
                "runtime_id": "two",
                "version": "0.3.0",
            }
        )
        lock["entries"].append(second)
        (directory / "lock.json").write_text(json.dumps(lock))
        plan = json.loads((directory / "plan.json").read_text())
        plan.update(plan_overrides)
        (directory / "plan.json").write_text(json.dumps(plan))
        return directory, directory / "bin"

    def tokens(self, directory):
        path = directory / "gh.log.tokens"
        if not path.exists():
            return []
        return [json.loads(line) for line in path.read_text().splitlines()]

    def test_every_plugin_is_dispatched_before_any_of_them_is_waited_for(self):
        directory, bin_dir = self.fixture()
        directory, bin_dir = self.two_plugins(
            directory,
            {
                "dispatch": [
                    {"status": 200, "body": {"workflow_run_id": 4242}},
                    {"status": 403, "body": {"message": "Forbidden"}},
                ]
            },
        )
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 1)
        self.assertIn(
            "the pohunek-release-prover App is not installed on pohunekd/plugin-two",
            result.stderr,
        )
        calls = self.logs(directory)
        dispatches = [index for index, entry in enumerate(calls) if "/dispatches" in " ".join(entry)]
        waits = [
            index
            for index, entry in enumerate(calls)
            if "/actions/runs/" in " ".join(entry) and "dispatches" not in " ".join(entry)
        ]
        # Both dispatches happen before the first poll: the remote proofs overlap
        # instead of queuing behind one plugin's 120 minutes.
        self.assertEqual(len(dispatches), 2)
        self.assertEqual(waits, [])

    def test_the_first_failed_proof_cancels_the_runs_still_going(self):
        directory, bin_dir = self.fixture()
        directory, bin_dir = self.two_plugins(
            directory,
            {
                "dispatch": [
                    {"status": 200, "body": {"workflow_run_id": 4242}},
                    {"status": 200, "body": {"workflow_run_id": 4343}},
                ],
                "runs": [{"status": "completed", "conclusion": "failure"}],
            },
        )
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 1)
        self.assertIn("concluded failure", result.stderr)
        cancelled = [" ".join(entry) for entry in self.logs(directory) if "/cancel" in " ".join(entry)]
        # The run that is still going must not keep burning a remote runner.
        self.assertTrue(
            any("repos/pohunekd/plugin-two/actions/runs/4343/cancel" in entry for entry in cancelled),
            cancelled,
        )

    def test_a_secondary_rate_limit_403_is_retried(self):
        directory, bin_dir = self.fixture(
            dispatch=[
                {"status": 403, "body": {"message": "You have exceeded a secondary rate limit"}},
                {"status": 200, "body": {"workflow_run_id": 4242}},
            ]
        )
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 0, result.stderr)
        dispatches = [entry for entry in self.logs(directory) if "/dispatches" in " ".join(entry)]
        self.assertEqual(len(dispatches), 2)
        self.assertIn("secondary rate limit", result.stderr)

    def test_three_attempts_are_named_as_attempts(self):
        directory, bin_dir = self.fixture(
            dispatch=[
                {"status": 503, "body": {"message": "unavailable"}},
                {"status": 503, "body": {"message": "unavailable"}},
                {"status": 503, "body": {"message": "unavailable"}},
            ]
        )
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 1)
        self.assertIn("after 3 attempts (the first try and 2 retries)", result.stderr)

    def test_public_reads_use_the_runs_own_token_not_the_app_token(self):
        directory, bin_dir = self.fixture(dispatch=[{"status": 200, "body": {"workflow_run_id": 4242}}])
        result = self.run_proof(directory, bin_dir, READ_TOKEN="read-token")
        self.assertEqual(result.returncode, 0, result.stderr)
        tokens = self.tokens(directory)
        self.assertIn(["api", "test-token"], tokens)
        for command in ("attestation", "release"):
            with self.subTest(command=command):
                self.assertIn([command, "read-token"], tokens)

    def run_proof(self, directory, bin_dir, **env):
        base = {
            "PATH": "{}:{}".format(bin_dir, os.environ["PATH"]),
            "HOME": os.environ.get("HOME", "/"),
            "FAKE_GH_PLAN": str(directory / "plan.json"),
            "FAKE_GH_LOG": str(directory / "gh.log"),
            "FAKE_GH_STATE": str(directory / "state.json"),
            "GH_TOKEN": "test-token",
            "PROOF_POLL_SECONDS": "0",
            "PROOF_TIMEOUT_SECONDS": "0",
            "RETRY_BACKOFF_SECONDS": "0",
        }
        base.update(env)
        return subprocess.run(
            [
                str(SCRIPT),
                "run",
                "--lock",
                str(directory / "lock.json"),
                "--core-version",
                CORE_VERSION,
                "--core-commit",
                CORE_COMMIT,
                "--kit-tag",
                KIT_TAG,
                "--kit-sha-linux",
                KIT_SHA_LINUX,
                "--kit-sha-macos",
                KIT_SHA_MACOS,
                "--run-id",
                "1234",
                "--run-attempt",
                "1",
                "--out-dir",
                str(directory / "out"),
            ],
            capture_output=True,
            text=True,
            env=base,
            check=False,
        )

    def logs(self, directory):
        path = directory / "gh.log"
        if not path.exists():
            return []
        return [json.loads(line) for line in path.read_text().splitlines()]

    def run_check(self, directory, bin_dir):
        return subprocess.run(
            [
                str(SCRIPT),
                "check",
                "--lock",
                str(directory / "lock.json"),
            ],
            capture_output=True,
            text=True,
            env={
                "PATH": "{}:{}".format(bin_dir, os.environ["PATH"]),
                "HOME": os.environ.get("HOME", "/"),
                "FAKE_GH_PLAN": str(directory / "plan.json"),
                "FAKE_GH_LOG": str(directory / "gh.log"),
                "FAKE_GH_STATE": str(directory / "state.json"),
                "GH_TOKEN": "test-token",
            },
            check=False,
        )

    def test_check_names_every_locked_tag_that_carries_no_proof_workflow(self):
        directory, bin_dir = self.fixture(contents=[{"status": 404}])
        result = self.run_check(directory, bin_dir)
        # 3 is the inert code: the protocol has nothing to dispatch, and the
        # caller decides between a named release failure and a loud rehearsal.
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertIn(
            "pohunekd/plugin-muse-code at v0.2.0 has no release-proof.yml",
            result.stdout,
        )
        self.assertIn("1 of 1 locked tags", result.stderr)

    def test_check_passes_when_the_locked_tag_carries_the_workflow(self):
        directory, bin_dir = self.fixture(contents=[{"status": 200, "body": {}}])
        result = self.run_check(directory, bin_dir)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("all 1 locked tags carry release-proof.yml", result.stdout)

    def test_a_failed_plugin_side_read_is_a_named_failure_not_a_missing_one(self):
        directory, bin_dir = self.fixture(contents=[{"status": 500}])
        result = self.run_check(directory, bin_dir)
        self.assertEqual(result.returncode, 1)
        self.assertIn("could not be read (HTTP 500)", result.stderr)
        self.assertNotIn("has no release-proof.yml", result.stdout)

    def test_a_locked_plugin_is_dispatched_proved_and_recorded(self):
        directory, bin_dir = self.fixture()
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 0, result.stderr)
        dispatch = directory / "state.json.body"
        body = json.loads(dispatch.read_text())
        self.assertEqual(body["ref"], "v0.2.0")
        self.assertEqual(body["return_run_details"], True)
        self.assertEqual(
            body["inputs"],
            {
                "core_version": CORE_VERSION,
                "core_commit": CORE_COMMIT,
                "kit_tag": KIT_TAG,
                "kit_sha256_linux": KIT_SHA_LINUX,
                "kit_sha256_macos": KIT_SHA_MACOS,
                "package_sha256": json.loads((directory / "lock.json").read_text())["entries"][0]["sha256"],
                "correlation_id": "1234-1-" + PACKAGE,
            },
        )
        verify = [
            entry for entry in self.logs(directory) if entry[0] == "attestation"
        ]
        self.assertEqual(len(verify), 1)
        self.assertIn("pohunekd/plugin-muse-code/.github/workflows/release-proof.yml", verify[0])
        self.assertIn("refs/tags/v0.2.0", verify[0])
        self.assertIn("--deny-self-hosted-runners", verify[0])
        evidence = json.loads((directory / "out" / "plugin-proof-evidence.json").read_text())
        self.assertEqual(len(evidence["plugins"]), 1)
        record = evidence["plugins"][0]
        self.assertEqual(record["package_id"], PACKAGE)
        self.assertEqual(record["tag"], "v0.2.0")
        self.assertEqual(record["run_url"], "https://github.com/pohunekd/plugin-muse-code/actions/runs/4242")

    def test_a_server_error_is_retried_and_a_second_attempt_proves(self):
        directory, bin_dir = self.fixture(
            dispatch=[
                {"status": 503, "body": {"message": "unavailable"}},
                {"status": 200, "body": {"workflow_run_id": 4242}},
            ]
        )
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 0, result.stderr)
        dispatches = [entry for entry in self.logs(directory) if "/dispatches" in " ".join(entry)]
        self.assertEqual(len(dispatches), 2)
        self.assertIn("HTTP 503", result.stderr)

    def test_a_missing_workflow_fails_at_once_with_its_named_error(self):
        directory, bin_dir = self.fixture(dispatch=[{"status": 404, "body": {"message": "Not Found"}}])
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 1)
        self.assertIn(
            "the workflow release-proof.yml is missing at tag v0.2.0 in pohunekd/plugin-muse-code",
            result.stderr,
        )
        dispatches = [entry for entry in self.logs(directory) if "/dispatches" in " ".join(entry)]
        self.assertEqual(len(dispatches), 1)

    def test_an_uninstalled_app_is_named(self):
        directory, bin_dir = self.fixture(dispatch=[{"status": 403, "body": {"message": "Forbidden"}}])
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 1)
        self.assertIn(
            "the pohunek-release-prover App is not installed on pohunekd/plugin-muse-code",
            result.stderr,
        )

    def test_a_timeout_cancels_the_remote_run_and_fails(self):
        directory, bin_dir = self.fixture(runs=[{"status": "in_progress", "conclusion": None}])
        result = self.run_proof(directory, bin_dir, PROOF_TIMEOUT_SECONDS="0")
        self.assertEqual(result.returncode, 1)
        self.assertIn("did not finish within 0s; the run was cancelled", result.stderr)
        state = json.loads((directory / "state.json").read_text())
        self.assertIn("pohunekd/plugin-muse-code/actions/runs/4242/cancel", state["cancelled"])

    def test_evidence_of_another_core_commit_is_refused(self):
        directory, bin_dir = self.fixture(evidence={"core_commit": "f" * 40})
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 1)
        self.assertIn("does not match the lock, the kit, the core commit", result.stderr)

    def test_a_failed_proof_run_fails_with_its_conclusion(self):
        directory, bin_dir = self.fixture(
            runs=[{"status": "completed", "conclusion": "failure"}]
        )
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 1)
        self.assertIn("concluded failure", result.stderr)


if __name__ == "__main__":
    unittest.main()
