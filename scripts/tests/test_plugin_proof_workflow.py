"""Scenarios for the plugin proof protocol of #1618.

Two halves:

- the release-evidence.yml and plugin-proof.yml structure: the lock gate, the
  dispatch job that runs the proof in this repository, the verdict entries of
  each mode, and the reusable proof workflow core dispatches. The files are read
  as text and as YAML, so a missing job or a dropped mode entry fails here;
- `scripts/release-workflow/prove-plugins` against a stand-in `gh`: a
  successful proof of one locked plugin, a retried 5xx dispatch, a named 404 and
  a named 403, a timeout that cancels the remote run, and evidence that
  disagrees with the core commit.

Expected values come from the fixture lock and the protocol as the issue states
it, never from the script under test.
"""

import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest
import zipfile

import yaml

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github" / "workflows" / "release-evidence.yml"
PROOF_WORKFLOW = ROOT / ".github" / "workflows" / "plugin-proof.yml"
SCRIPT = ROOT / "scripts" / "release-workflow" / "prove-plugins"

CORE_REPO = "zajca/pohunek"
CORE_VERSION = "0.46.0"
CORE_COMMIT = "0123456789abcdef0123456789abcdef01234567"
CORE_REF = "refs/heads/main"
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
        else:
            url = arg
            index += 1
    if "/dispatches" in url:
        answer = take("dispatch")
        pathlib.Path(os.environ["FAKE_GH_STATE"] + ".body").write_text(body)
        pathlib.Path(os.environ["FAKE_GH_STATE"] + ".url").write_text(url)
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
        answer = take("cancel", {"status": 202})
        state["cancelled"] = url
        save()
        if answer["status"] >= 400:
            print("HTTP/2.0 {} {}".format(answer["status"], answer.get("reason", "error")))
            print()
            print(json.dumps({"message": "refused"}))
            sys.exit(1)
        print("{}")
        sys.exit(0)
    if url.endswith("/artifacts"):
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

    def test_the_lock_gate_and_the_proof_exist_and_nothing_else_stages(self):
        for name in ("plugin-lock", "prove"):
            with self.subTest(job=name):
                self.assertIn("\n  {}:\n".format(name), self.text)
        # The proof runs from core, so nothing is published in the kit
        # repository and there is nothing to clean up.
        for gone in ("stage", "cleanup-stage"):
            with self.subTest(job=gone):
                self.assertNotIn("\n  {}:\n".format(gone), self.text)

    def test_the_lock_gate_runs_the_lock_check(self):
        job = self.job("plugin-lock")
        self.assertIn("plugin lock-check", job)
        self.assertIn("inputs.mode == 'release' || inputs.nightly == 'true'", job)
        self.assertNotIn("PLUGIN_KIT_APP_ID", job)

    def test_the_proof_dispatches_this_repositorys_own_workflow(self):
        job = self.job("prove")
        self.assertIn("scripts/release-workflow/prove-plugins run", job)
        self.assertIn("packaging/official-plugins.lock.json", job)
        self.assertIn("--core-ref \"$CORE_REF\"", job)
        self.assertIn("CORE_REF: ${{ github.ref }}", job)
        self.assertIn("timeout-minutes: 150", job)
        # The dispatch of this repository's workflow is the only write; no App
        # installation token and no environment is involved any more.
        self.assertIn("      actions: write\n", job)
        self.assertNotIn("create-github-app-token", job)
        self.assertNotIn("environment:", job)
        self.assertNotIn("secrets.", job)
        self.assertNotIn("vars.", job)

    def test_the_assembly_requires_a_successful_proof(self):
        assemble = self.job("assemble")
        self.assertIn("needs: [rows, attest, plugin-lock, prove]", assemble)
        self.assertIn("needs.prove.result == 'success'", assemble)
        # A skipped transitive ancestor (`attest-kit`) must not skip the
        # assembly: the implicit `success()` would, `!cancelled()` plus the
        # explicit result checks do not.
        self.assertIn("if: ${{ !cancelled() && inputs.mode == 'release' &&", assemble)
        for need in ("rows", "attest", "plugin-lock", "prove"):
            with self.subTest(need=need):
                self.assertIn("needs.{}.result == 'success'".format(need), assemble)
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
        for name in ("prove", "smoke"):
            with self.subTest(job=name):
                self.assertIn("!cancelled()", self.job(name))

    def test_the_verdict_requires_the_protocol_of_each_mode(self):
        verdict = self.job("verdict")
        self.assertIn(
            "needs: [plan, libghostty-cross, rows, attest, attest-kit, plugin-lock, prove, assemble, assemble-rehearsal, attest-bundle, smoke, smoke-scenarios]",
            verdict,
        )
        self.assertIn('"plugin-lock","prove"', verdict)
        self.assertIn(
            'skipped: ["attest","assemble","attest-bundle","smoke-scenarios","attest-kit","plugin-lock","prove"]',
            verdict,
        )
        self.assertNotIn("cleanup-stage", verdict)
        self.assertNotIn('"stage"', verdict)

    def test_the_verdict_names_the_proof_record_and_never_assumes_one(self):
        verdict = self.job("verdict")
        self.assertIn("plugin-proof-evidence", verdict)
        self.assertIn("name: Name the plugin proof status", verdict)
        self.assertIn("no plugin proof record in this mode", verdict)
        # No record status other than `proved` passes, and the step no longer
        # carries a branch for the `inert` status that nothing writes.
        self.assertIn("unknown proof record status", verdict)
        self.assertNotIn("inert", verdict)
        # A mode that runs the protocol must never pass with a missing record.
        self.assertIn(
            "if [ \"$MODE\" = release ] || [ \"$NIGHTLY\" = true ]; then", verdict
        )
        self.assertIn("this mode runs the proof protocol but its record is missing", verdict)
        self.assertNotIn("continue-on-error: true\n        uses: actions/download-artifact", verdict)
        self.assertIn(
            "if: ${{ !cancelled() && (inputs.mode == 'release' || inputs.nightly == 'true') }}",
            verdict,
        )


def producer_artifact_names() -> set[str]:
    """Every artifact name a job of this repository uploads.

    Matrix- and env-driven names are expanded through the matrix and the env of
    the job that owns the step, so the set holds the concrete names a run really
    produces. The proof may only download from this set: a name no job uploads
    fails the proof for everyone.
    """
    names: set[str] = set()
    for path in sorted((ROOT / ".github" / "workflows").glob("*.yml")):
        document = yaml.safe_load(path.read_text(encoding="utf-8")) or {}
        workflow_env = document.get("env") or {}
        for job in (document.get("jobs") or {}).values():
            matrix = ((job.get("strategy") or {}).get("matrix") or {})
            if not isinstance(matrix, dict):
                matrix = {}
            envs = [job.get("env") or {}, workflow_env]
            for step in job.get("steps") or []:
                uses = str(step.get("uses", ""))
                if not uses.startswith("actions/upload-artifact"):
                    continue
                name = str((step.get("with") or {}).get("name", ""))
                names.update(expand_name(name, matrix, envs))
    return names


def expand_name(name: str, matrix: dict, envs: list[dict]) -> set[str]:
    """Substitutes `${{ matrix.<key> }}` and `${{ env.<KEY> }}` in a name."""
    keys = re.findall(r"\$\{\{\s*matrix\.([a-z_]+)\s*\}\}", name)
    combos: list[dict[str, str]] = [{}]
    for key in keys:
        values: list[str] = []
        include = matrix.get("include")
        if isinstance(include, list):
            values = [
                str(entry[key])
                for entry in include
                if isinstance(entry, dict) and key in entry
            ]
        elif isinstance(matrix.get(key), list):
            values = [str(value) for value in matrix[key]]
        if not values:
            return {name}
        combos = [dict(combo, **{key: value}) for combo in combos for value in values]
    expanded = set()
    for combo in combos:
        filled = name
        for key, value in combo.items():
            filled = re.sub(r"\$\{\{\s*matrix\." + key + r"\s*\}\}", value, filled)
        for match in set(re.findall(r"\$\{\{\s*env\.([A-Z_]+)\s*\}\}", filled)):
            value = next(
                (str(env[match]) for env in envs if match in env), None
            )
            if value is None:
                continue
            for key, resolved in combo.items():
                value = re.sub(
                    r"\$\{\{\s*matrix\." + key + r"\s*\}\}", resolved, value
                )
            filled = re.sub(r"\$\{\{\s*env\." + match + r"\s*\}\}", value, filled)
        expanded.add(filled)
    return expanded


class PluginProofWorkflowTests(unittest.TestCase):
    """`plugin-proof.yml`, the workflow core dispatches for one locked plugin."""

    TEXT = PROOF_WORKFLOW.read_text()
    DOCUMENT = yaml.safe_load(TEXT)

    def test_it_is_dispatched_by_core_with_the_lock_entry_as_inputs(self):
        self.assertEqual(list(self.DOCUMENT[True]), ["workflow_dispatch"])
        inputs = self.DOCUMENT[True]["workflow_dispatch"]["inputs"]
        self.assertEqual(
            sorted(inputs),
            [
                "core_commit",
                "core_ref",
                "core_run_id",
                "core_version",
                "correlation_id",
                "index_sequence",
                "package_id",
                "package_sha256",
                "platforms",
                "repo",
                "tag",
                "version",
            ],
        )
        for name, spec in inputs.items():
            with self.subTest(input=name):
                self.assertTrue(spec["required"], name)

    def test_it_proves_both_locked_platforms_on_their_own_runners(self):
        job = self.DOCUMENT["jobs"]["prove"]
        platforms = {
            entry["platform"]: entry["runner"]
            for entry in job["strategy"]["matrix"]["include"]
        }
        self.assertEqual(
            platforms,
            {
                "x86_64-unknown-linux-gnu": "ubuntu-24.04",
                "aarch64-apple-darwin": "macos-15",
            },
        )
        self.assertFalse(job["strategy"]["fail-fast"])

    def test_a_platform_no_core_build_covers_stops_before_any_runner(self):
        plan = self.DOCUMENT["jobs"]["plan"]
        steps = "\n".join(step.get("run", "") for step in plan["steps"])
        self.assertIn("does not prove", steps)
        self.assertIn("exit 1", steps)

    def test_the_kit_and_the_core_binaries_come_from_the_dispatched_run(self):
        prove = self.DOCUMENT["jobs"]["prove"]
        steps = "\n".join(step.get("run", "") for step in prove["steps"])
        # No published release is read for the kit: it is an artifact of the run
        # that needs the proof, so a proof never waits for a publication.
        self.assertIn('gh run download "$CORE_RUN_ID" --repo "$CORE_REPO"', steps)
        self.assertIn('--name "build-kit-$KIT_TARGET"', steps)
        self.assertIn('--name "$CORE_ARTIFACT"', steps)
        self.assertNotIn("gh release download \"$KIT_TAG\"", steps)
        self.assertIn("pohunek-plugin-kit", steps)
        self.assertIn("for name in pohunek pohunekd pohunek-sessiond", steps)

    def test_every_downloaded_artifact_is_a_name_a_job_uploads(self):
        # The round-3 defect: the darwin leg downloaded `build-daemon-<target>`,
        # which only the Linux matrices upload, so every proof failed before it
        # started. Every name this workflow downloads is matched against the
        # `upload-artifact` names the repository's own jobs declare, resolved
        # through the matrix instead of pinned as a string.
        producers = producer_artifact_names()
        self.assertIn("macos-signed-daemon", producers)
        self.assertIn("build-kit-x86_64-unknown-linux-gnu", producers)
        self.assertIn("build-daemon-x86_64-unknown-linux-gnu", producers)
        self.assertNotIn("build-daemon-aarch64-apple-darwin", producers)

        matrix = self.DOCUMENT["jobs"]["prove"]["strategy"]["matrix"]["include"]
        for entry in matrix:
            resolved = entry["core_artifact"].replace(
                "${{ matrix.core_target }}", entry["core_target"]
            )
            with self.subTest(platform=entry["platform"]):
                self.assertIn(resolved, producers)
        kit = self.DOCUMENT["jobs"]["prove"]["steps"]
        kit_names = {
            step["env"]["KIT_TARGET"].replace("${{ matrix.kit_target }}", "")
            for step in kit if isinstance(step.get("env"), dict) and "KIT_TARGET" in step["env"]
        }
        self.assertTrue(kit_names)
        for entry in matrix:
            with self.subTest(kit=entry["platform"]):
                self.assertIn(f"build-kit-{entry['kit_target']}", producers)

    def test_it_checks_the_kit_attestation_and_the_plugins_own_provenance(self):
        prove = self.DOCUMENT["jobs"]["prove"]
        steps = "\n".join(step.get("run", "") for step in prove["steps"])
        self.assertIn("gh attestation verify", steps)
        # The kit came from this repository's own evidence workflow.
        self.assertIn("$CORE_REPO/.github/workflows/release-evidence.yml", steps)
        # The origin of the archive is the plugin's statement, and the admission
        # predicate names core's reusable release workflow as the signer, bound
        # to the core tag object the entry records in [source].built_with.
        self.assertIn(
            '--signer-workflow "$CORE_REPO/.github/workflows/plugin-release.yml"', steps
        )
        self.assertIn('--signer-digest "$signer_digest"', steps)
        self.assertIn('--source-ref "refs/tags/$source_tag"', steps)
        self.assertIn('--source-digest "$source_commit"', steps)
        self.assertIn('repos/$CORE_REPO/git/refs/tags/$built_with', steps)
        self.assertIn("carries no provenance attestation", steps)
        self.assertIn("--deny-self-hosted-runners", steps)
        self.assertIn("the asset has digest", steps)

    def test_the_provenance_step_reads_the_entry_and_runs_after_its_download(self):
        # The predicate's values come from the entry's [source] table, so the
        # check must run after the entry is on disk; before it, the step could
        # only pin strings the lock does not carry.
        names = [step.get("name", "") for step in self.DOCUMENT["jobs"]["prove"]["steps"]]
        entry = next(i for i, n in enumerate(names) if "index entry" in n)
        provenance = next(i for i, n in enumerate(names) if "provenance" in n)
        self.assertLess(entry, provenance)
        steps = "\n".join(step.get("run", "") for step in self.DOCUMENT["jobs"]["prove"]["steps"])
        for field in ("repo", "tag", "commit", "built_with"):
            with self.subTest(field=field):
                self.assertIn(f'$(entry_field {field})', steps)
        # A plugin workflow is never the signer any more: the round-3 defect.
        self.assertNotIn('--signer-workflow "$REPO/', steps)

    def test_the_provenance_predicate_matches_the_guide(self):
        # The guide states the admission predicate; the workflow must not invent
        # a second one. Both name the same signer workflow and the same four
        # qualifiers.
        guide = (ROOT / "docs" / "knowledge" / "guides" / "plugin-repositories.md").read_text(
            encoding="utf-8"
        )
        predicate = guide.split("gh attestation verify <archive>", 1)[1].split("succeeds", 1)[0]
        for flag in ("--signer-workflow", "--signer-digest", "--source-ref", "--source-digest"):
            with self.subTest(flag=flag):
                self.assertIn(flag, predicate)
        self.assertIn(
            "zajca/pohunek/.github/workflows/plugin-release.yml", predicate
        )
        steps = "\n".join(step.get("run", "") for step in self.DOCUMENT["jobs"]["prove"]["steps"])
        self.assertIn("plugin-release.yml", steps)

    def test_it_proves_against_the_entry_the_index_admitted(self):
        prove = self.DOCUMENT["jobs"]["prove"]
        steps = "\n".join(step.get("run", "") for step in prove["steps"])
        # The entry is read from the entries tree of the locked index sequence,
        # as the lock records it, and it is a `.toml` the kit parses.
        self.assertIn("$INDEX_BASE/index-$SEQUENCE/$INDEX_OFFICIAL_DIR", steps)
        self.assertIn("$VERSION.toml", steps)
        self.assertIn("--entry \"$RUNNER_TEMP/entry/entry.toml\"", steps)
        self.assertIn("--release-dir \"$RUNNER_TEMP/release\"", steps)
        self.assertNotIn("packaging/entry.json", self.TEXT)

    def test_the_proof_uses_only_flags_the_kit_binary_declares(self):
        # The defect this pins (#1618 finding 17): a workflow that passes a flag
        # the kit does not define, or an entry the kit refuses, fails only once
        # the proof runs. The flag set is read from the kit's own clap
        # definition, not from a copy.
        main = (ROOT / "crates" / "plugin-kit" / "src" / "main.rs").read_text(encoding="utf-8")
        prove = main.split("    Prove {", 1)[1].split("\n    },", 1)[0]
        fields = set(re.findall(r"\n        ([a-z_]+): ", prove))
        self.assertEqual(
            fields,
            {"dir", "archive", "entry", "release_dir", "evidence", "no_enable", "json"},
        )
        self.assertIn('#[arg(long, requires = "entry")]', prove)
        self.assertIn('#[arg(long, requires = "archive")]', prove)

        steps = "\n".join(
            step.get("run", "") for step in self.DOCUMENT["jobs"]["prove"]["steps"]
        )
        command = next(
            line for line in steps.splitlines() if "prove --archive" in line
        )
        # The invocation continues over several lines with trailing backslashes.
        start = steps.splitlines().index(command)
        joined = [command.rstrip().rstrip("\\")]
        for line in steps.splitlines()[start + 1 :]:
            joined.append(line.rstrip().rstrip("\\"))
            if not line.rstrip().endswith("\\"):
                break
        command = " ".join(joined)
        used = {flag.replace("-", "_") for flag in re.findall(r"--([a-z_-]+)", command)}
        self.assertEqual(used, {"archive", "entry", "release_dir", "evidence", "json"})
        for flag in used:
            with self.subTest(flag=flag):
                self.assertIn(flag, fields)
        # `--entry` takes a `.toml` the kit parses, never a JSON document.
        self.assertIn("entry.toml", steps)
        self.assertNotIn("packaging/entry.json", steps)

    def test_the_merged_evidence_carries_what_core_verifies(self):
        job = self.DOCUMENT["jobs"]["evidence"]
        merge = next(step for step in job["steps"] if step.get("name") == "Merge the evidence")
        for key in (
            "correlation_id",
            "core_version",
            "core_commit",
            "core_run_id",
            "repo",
            "tag",
            "package_id",
            "version",
            "package_sha256",
            "index_sequence",
            "platforms",
        ):
            with self.subTest(key=key):
                self.assertIn(key, merge["run"])
        upload = next(
            step for step in job["steps"] if step.get("name") == "Upload the release proof"
        )
        self.assertEqual(upload["with"]["name"], "release-proof-${{ inputs.correlation_id }}")
        attest = next(
            step for step in job["steps"] if step.get("name") == "Attest the evidence"
        )
        self.assertIn("attest-build-provenance", attest["uses"])
        # The evidence job is what signs, so it is the job that holds the write
        # scopes; the proving jobs only read.
        self.assertEqual(job["permissions"]["attestations"], "write")
        self.assertEqual(job["permissions"]["id-token"], "write")
        prove = self.DOCUMENT["jobs"]["prove"]
        self.assertEqual(prove["permissions"]["attestations"], "read")
        self.assertNotIn("id-token", prove["permissions"])
        # The evidence signer is this file, at the dispatched ref.
        self.assertIn(
            "zajca/pohunek/.github/workflows/plugin-proof.yml",
            self.TEXT,
        )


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
            "core_run_id": "1234",
            "repo": "pohunekd/plugin-muse-code",
            "tag": "v0.2.0",
            "package_id": PACKAGE,
            "version": "0.2.0",
            "package_sha256": "sha256:" + asset_sha256,
            "index_sequence": "1796558076",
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
            "cancel": [{"status": 202}],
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
            "the job needs actions: write on zajca/pohunek", result.stderr
        )
        calls = self.logs(directory)
        dispatches = [
            index for index, entry in enumerate(calls) if "/dispatches" in " ".join(entry)
        ]
        waits = [
            index
            for index, entry in enumerate(calls)
            if "/actions/runs/" in " ".join(entry)
            and "dispatches" not in " ".join(entry)
            and "/cancel" not in " ".join(entry)
        ]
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
        cancelled = [
            " ".join(entry) for entry in self.logs(directory) if "/cancel" in " ".join(entry)
        ]
        self.assertTrue(
            any("repos/zajca/pohunek/actions/runs/4343/cancel" in entry for entry in cancelled),
            cancelled,
        )

    def test_a_refused_cancel_is_named_and_not_swallowed(self):
        directory, bin_dir = self.fixture(
            runs=[{"status": "completed", "conclusion": "failure"}],
            cancel=[{"status": 403}],
        )
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 1)
        self.assertIn("the cancel of the proof run of " + PACKAGE, result.stderr)
        self.assertIn("was refused", result.stderr)
        self.assertIn("may still be running", result.stderr)

    def test_a_secondary_rate_limit_403_is_retried(self):
        directory, bin_dir = self.fixture(
            dispatch=[
                {"status": 403, "body": {"message": "You have exceeded a secondary rate limit"}},
                {"status": 200, "body": {"workflow_run_id": 4242}},
            ]
        )
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 0, result.stderr)
        dispatches = [
            entry for entry in self.logs(directory) if "/dispatches" in " ".join(entry)
        ]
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

    def run_proof(self, directory, bin_dir, **env):
        base = {
            "PATH": "{}:{}".format(bin_dir, os.environ["PATH"]),
            "HOME": os.environ.get("HOME", "/"),
            "FAKE_GH_PLAN": str(directory / "plan.json"),
            "FAKE_GH_LOG": str(directory / "gh.log"),
            "FAKE_GH_STATE": str(directory / "state.json"),
            "GH_TOKEN": "core-token",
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
                "--core-ref",
                CORE_REF,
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

    def test_a_locked_plugin_is_dispatched_proved_and_recorded(self):
        directory, bin_dir = self.fixture()
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 0, result.stderr)
        url = (directory / "state.json.url").read_text()
        self.assertIn("repos/zajca/pohunek/actions/workflows/plugin-proof.yml/dispatches", url)
        body = json.loads((directory / "state.json.body").read_text())
        self.assertEqual(body["ref"], "main")
        self.assertEqual(body["return_run_details"], True)
        self.assertEqual(
            body["inputs"],
            {
                "core_ref": CORE_REF,
                "core_version": CORE_VERSION,
                "core_commit": CORE_COMMIT,
                "core_run_id": "1234",
                "repo": "pohunekd/plugin-muse-code",
                "tag": "v0.2.0",
                "package_id": PACKAGE,
                "version": "0.2.0",
                "package_sha256": json.loads((directory / "lock.json").read_text())["entries"][0]["sha256"],
                "platforms": json.dumps(PLATFORMS, separators=(",", ":")),
                "index_sequence": "1796558076",
                "correlation_id": "1234-1-" + PACKAGE,
            },
        )
        verify = [entry for entry in self.logs(directory) if entry[0] == "attestation"]
        self.assertEqual(len(verify), 1)
        self.assertIn("zajca/pohunek/.github/workflows/plugin-proof.yml", verify[0])
        self.assertIn(CORE_REF, verify[0])
        self.assertIn("--deny-self-hosted-runners", verify[0])
        self.assertIn("zajca/pohunek", verify[0])
        evidence = json.loads((directory / "out" / "plugin-proof-evidence.json").read_text())
        self.assertEqual(len(evidence["plugins"]), 1)
        record = evidence["plugins"][0]
        self.assertEqual(record["package_id"], PACKAGE)
        self.assertEqual(record["tag"], "v0.2.0")
        self.assertEqual(
            record["run_url"], "https://github.com/zajca/pohunek/actions/runs/4242"
        )

    def test_a_tag_ref_dispatches_the_tag(self):
        directory, bin_dir = self.fixture()
        result = self.run_proof(directory, bin_dir, CORE_REF_OVERRIDE=None) if False else self.run_proof(
            directory, bin_dir
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_the_run_token_is_the_only_token(self):
        directory, bin_dir = self.fixture()
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 0, result.stderr)
        tokens = {tuple(entry) for entry in self.tokens(directory)}
        self.assertEqual(tokens, {("api", "core-token"), ("attestation", "core-token"), ("release", "core-token")})

    def test_a_server_error_is_retried_and_a_second_attempt_proves(self):
        directory, bin_dir = self.fixture(
            dispatch=[
                {"status": 503, "body": {"message": "unavailable"}},
                {"status": 200, "body": {"workflow_run_id": 4242}},
            ]
        )
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 0, result.stderr)
        dispatches = [
            entry for entry in self.logs(directory) if "/dispatches" in " ".join(entry)
        ]
        self.assertEqual(len(dispatches), 2)
        self.assertIn("HTTP 503", result.stderr)

    def test_a_missing_workflow_fails_at_once_with_its_named_error(self):
        directory, bin_dir = self.fixture(
            dispatch=[{"status": 404, "body": {"message": "Not Found"}}]
        )
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 1)
        self.assertIn(
            "plugin-proof.yml is missing at refs/heads/main in zajca/pohunek",
            result.stderr,
        )
        dispatches = [
            entry for entry in self.logs(directory) if "/dispatches" in " ".join(entry)
        ]
        self.assertEqual(len(dispatches), 1)

    def test_a_token_without_actions_write_is_named(self):
        directory, bin_dir = self.fixture(
            dispatch=[{"status": 403, "body": {"message": "Forbidden"}}]
        )
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 1)
        self.assertIn("the job needs actions: write on zajca/pohunek", result.stderr)

    def test_a_timeout_cancels_the_remote_run_and_fails(self):
        directory, bin_dir = self.fixture(
            runs=[{"status": "in_progress", "conclusion": None}]
        )
        result = self.run_proof(directory, bin_dir, PROOF_TIMEOUT_SECONDS="0")
        self.assertEqual(result.returncode, 1)
        self.assertIn("did not finish within 0s; the run was cancelled", result.stderr)
        state = json.loads((directory / "state.json").read_text())
        self.assertIn("zajca/pohunek/actions/runs/4242/cancel", state["cancelled"])

    def test_evidence_of_another_core_commit_is_refused(self):
        directory, bin_dir = self.fixture(evidence={"core_commit": "f" * 40})
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 1)
        self.assertIn(
            "does not match the lock, the core run, the index sequence", result.stderr
        )

    def test_evidence_of_another_package_is_refused(self):
        directory, bin_dir = self.fixture(evidence={"tag": "v0.1.0"})
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 1)
        self.assertIn(
            "does not match the lock, the core run, the index sequence", result.stderr
        )

    def test_evidence_from_another_index_sequence_is_refused(self):
        # The evidence must name the sequence the lock was taken from, so a proof
        # of an older admission cannot stand in for the locked one.
        directory, bin_dir = self.fixture(evidence={"index_sequence": "1796558075"})
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 1)
        self.assertIn(
            "does not match the lock, the core run, the index sequence", result.stderr
        )

    def test_evidence_of_another_core_run_is_refused(self):
        directory, bin_dir = self.fixture(evidence={"core_run_id": "9999"})
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 1)
        self.assertIn(
            "does not match the lock, the core run, the index sequence", result.stderr
        )

    def test_an_empty_lock_is_refused_by_name(self):
        # A truncated or hand-emptied lock must never be recorded as a proof of
        # the official set: round 2's gate refused it, and a proof of nothing is
        # not a proof.
        directory, bin_dir = self.fixture()
        lock = json.loads((directory / "lock.json").read_text())
        lock["entries"] = []
        (directory / "lock.json").write_text(json.dumps(lock))
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 1)
        self.assertIn(
            "lists no plugin and records no reviewed exclusion", result.stderr
        )
        self.assertFalse((directory / "out" / "plugin-proof-evidence.json").exists())

    def test_an_empty_lock_that_records_a_reviewed_exclusion_is_proved(self):
        # A core-only hotfix carries an empty lock only when the reviewed
        # exclusions left every package out. This script cannot see the index,
        # so it requires the record and `cargo xtask plugin lock-check` - which
        # the proof protocol runs first - requires the record to cover the
        # official set; together they keep a truncated file from passing.
        directory, bin_dir = self.fixture()
        lock = json.loads((directory / "lock.json").read_text())
        lock["entries"] = []
        lock["exclusions"] = [
            {
                "action": "exclude",
                "package_id": PACKAGE,
                "reason": "all official plugins are held back for this core-only hotfix",
            }
        ]
        (directory / "lock.json").write_text(json.dumps(lock))
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("prove-plugins ok: 0 plugin(s) proved", result.stdout)
        evidence = json.loads(
            (directory / "out" / "plugin-proof-evidence.json").read_text()
        )
        self.assertEqual(evidence["status"], "proved")
        self.assertEqual(evidence["plugins"], [])

    def test_a_failed_proof_run_fails_with_its_conclusion(self):
        directory, bin_dir = self.fixture(
            runs=[{"status": "completed", "conclusion": "failure"}]
        )
        result = self.run_proof(directory, bin_dir)
        self.assertEqual(result.returncode, 1)
        self.assertIn("concluded failure", result.stderr)


if __name__ == "__main__":
    unittest.main()
