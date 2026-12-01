"""Structural and shell checks on the plugin kit publish workflow.

`plugin-kit-publish.yml` publishes the attested kit bundles (`build-kit-*`
artifacts of the Release and nightly CI runs) as releases of the kit
repository `pohunekd/pohunek-plugin-kit` (issue #1613). The checks pin its
security model:

- the trigger is `workflow_run` on `CI` and `Release`, `completed` only;
- one job only, holding exactly `actions: read` and `attestations: read`;
- the job skips while the owner-side `PLUGIN_KIT_APP_ID` variable is empty
  (D3: the kit repository, its App and its secrets do not exist yet);
- the job runs for a successful Release push run or a successful scheduled
  CI run only, never for a pull request or a push run;
- the Release path requires that the `HEAD_BRANCH` release exists in
  `zajca/pohunek`, is published (no draft, no prerelease), and that its tag
  commit equals `HEAD_SHA`;
- the job verifies the bundle provenance with `gh attestation verify`
  before the App token is minted, with the `release-evidence.yml` signer
  workflow; nightlies verify with `--source-ref refs/heads/main`;
- the job checks out nothing and restores no cache;
- Linux runs on `ubuntu-24.04`;
- every third-party action is pinned to a full commit sha;
- a tag Release run publishes `core-vX.Y.Z`, a scheduled CI run the
  prerelease `nightly-YYYYMMDD-<sha12>`;
- the two kit bundles must agree on one X.Y.Z version, which a tag release
  must match; the release is created as a draft, uploaded, then undrafted;
- nightlies older than 30 days are pruned, selected by the date in the
  `nightly-YYYYMMDD-` tag, never by a release's `createdAt` (the date of
  the release's target commit, which never moves in the kit repository,
  #2619); the prune never deletes the release the same run published.

The `run:` bodies of the tag selection, the bundle check and the prune
also run against fixtures, so a shell regression fails here instead of
at publish time. Fixtures fake `gh` and `date` on `PATH`; the bodies
under test may call only those two plus the standard POSIX tools.
"""

import json
import os
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github" / "workflows" / "plugin-kit-publish.yml"

USES = re.compile(r"^\s+(?:- )?uses:\s*(\S+)", re.M)
PINNED = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+@[0-9a-f]{40}$")


def canonical_action(use: str) -> str:
    ref = use.split("@", 1)[1].split()[0] if "@" in use else ""
    repo = use.split("@", 1)[0]
    return f"{repo}@{ref}" if ref else repo


class PluginKitPublishWorkflowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.text = WORKFLOW.read_text()
        cls.jobs = cls.text.partition("\njobs:\n")[2]

    def test_the_workflow_exists(self):
        self.assertTrue(WORKFLOW.is_file(), "plugin-kit-publish.yml exists")

    def test_the_trigger_is_workflow_run_completed_on_ci_and_release(self):
        header = self.text.partition("\njobs:\n")[0]
        self.assertIn("workflow_run:", header)
        self.assertIn("workflows: [CI, Release]", header)
        self.assertIn("types: [completed]", header)
        for trigger in ("push:", "pull_request", "schedule:", "workflow_dispatch:", "workflow_call:"):
            self.assertNotIn(trigger, header)

    def test_exactly_one_job_holds_a_read_only_token(self):
        permissions = re.findall(r"(?m)^    permissions:\n(?:      \S+: \S+\n)+", self.jobs)
        self.assertEqual(len(permissions), 1, "exactly one job declares permissions")
        scopes = dict(re.findall(r"(?m)^      (\S+): (\S+)$", permissions[0]))
        self.assertEqual(scopes, {"actions": "read", "attestations": "read"})

    EXPECTED_IF = (
        "vars.PLUGIN_KIT_APP_ID != ''"
        " && github.event.workflow_run.conclusion == 'success'"
        " && ((github.event.workflow_run.name == 'Release' && github.event.workflow_run.event == 'push')"
        " || (github.event.workflow_run.name == 'CI' && github.event.workflow_run.event == 'schedule'))"
    )

    def job_if(self):
        condition = re.search(r"(?m)^    if: \$\{\{ (.+) \}\}$", self.jobs)
        self.assertIsNotNone(condition, "the publish job carries an if gate")
        assert condition is not None
        return condition.group(1)

    def evaluate_if(self, expression, app, conclusion, name, event):
        namespace = {
            "vars": {"PLUGIN_KIT_APP_ID": app},
            "github": {"event": {"workflow_run": {
                "conclusion": conclusion, "name": name, "event": event,
            }}},
        }
        python = re.sub(r"vars\.([A-Za-z_]+)", r"vars['\1']", expression)
        python = re.sub(
            r"github\.event\.workflow_run\.([a-z]+)",
            r"github['event']['workflow_run']['\1']", python,
        )
        python = python.replace("&&", " and ").replace("||", " or ")
        python = python.replace("!= ''", ".strip() != ''")
        python = re.sub(r"== '(.*?)'", r"== '\1'", python)
        return eval(python, {"__builtins__": {}}, namespace)  # noqa: S307 - fixture table

    def test_the_job_is_gated_on_the_owner_side_app(self):
        expression = self.job_if()
        self.assertEqual(expression, self.EXPECTED_IF)
        self.assertIn("vars.PLUGIN_KIT_APP_ID != ''", expression)
        self.assertIn("github.event.workflow_run.conclusion == 'success'", expression)
        self.assertIn("github.event.workflow_run.name == 'Release'", expression)
        self.assertIn("github.event.workflow_run.event == 'push'", expression)
        self.assertIn("github.event.workflow_run.name == 'CI'", expression)
        self.assertIn("github.event.workflow_run.event == 'schedule'", expression)

    def test_the_job_gate_admits_only_successful_release_and_nightly_runs(self):
        expression = self.job_if()
        cases = (
            # (app, conclusion, name, event, expected)
            ("123", "success", "Release", "push", True),
            ("123", "success", "CI", "schedule", True),
            ("", "success", "Release", "push", False),
            ("123", "failure", "Release", "push", False),
            ("123", "success", "Release", "schedule", False),
            ("123", "success", "CI", "push", False),
            ("123", "success", "Release", "pull_request", False),
            ("123", "success", "CI", "pull_request", False),
            ("123", "success", "CI", "workflow_dispatch", False),
        )
        for app, conclusion, name, event, expected in cases:
            with self.subTest(conclusion=conclusion, name=name, event=event):
                self.assertEqual(
                    bool(self.evaluate_if(expression, app, conclusion, name, event)),
                    expected,
                )

    def test_no_checkout_and_no_cache(self):
        self.assertNotIn("actions/checkout", self.text)
        self.assertNotIn("rust-cache", self.text)
        self.assertNotIn("actions/cache", self.text)

    def test_the_app_token_uses_the_first_party_action(self):
        mint = self.text.partition("- name: Mint the kit repository token")[2]
        self.assertIn("actions/create-github-app-token@", mint)
        self.assertNotIn("peter-evans/", mint)
        self.assertIn("client-id: ${{ vars.PLUGIN_KIT_APP_ID }}", mint)
        self.assertIn("private-key: ${{ secrets.PLUGIN_KIT_APP_PRIVATE_KEY }}", mint)
        self.assertIn("owner: pohunekd", mint)
        self.assertIn("repositories: pohunek-plugin-kit", mint)
        self.assertIn("permission-contents: write", mint)

    def test_no_secret_leaves_the_job_as_an_input(self):
        for use in USES.findall(self.text):
            if use.startswith("./"):
                continue
            with self.subTest(action=use):
                self.assertRegex(canonical_action(use), PINNED)
        self.assertNotIn("secrets.GITHUB_TOKEN", self.text)

    def test_linux_runs_on_the_pinned_runner(self):
        self.assertEqual(
            set(re.findall(r"(?m)^\s+(?:runs-on|os): (ubuntu-\S+)", self.text)),
            {"ubuntu-24.04"},
        )

    def test_the_download_reads_the_finished_run(self):
        download = re.search(
            r"(?m)^      - name: Download the kit bundles\n(?:.*\n)*?          github-token: (.+)$",
            self.text,
        )
        self.assertIsNotNone(download, "the kit download names its token")
        assert download is not None
        self.assertEqual(download.group(1).strip(), "${{ github.token }}")
        self.assertIn("run-id: ${{ env.RUN_ID }}", self.text)
        self.assertIn("pattern: build-kit-*", self.text)

    def test_the_release_path_is_pinned_to_the_tag_release(self):
        # High-1: the workflow matches by name, so the run must be tied to
        # the real published tag release in zajca/pohunek.
        select = self.text.partition("- name: Select the release tag")[2].partition("- name: Download")[0]
        self.assertIn(".github/workflows/release.yml", select)
        self.assertIn('HEAD_REPO" != "zajca/pohunek"', select)
        self.assertIn("gh release view", select)
        self.assertIn("is not published\"", select)
        self.assertIn("is a pre-release", select)

    def test_the_provenance_is_verified_before_the_token_is_minted(self):
        steps = self.verify_steps()
        self.assertEqual(
            [step["name"] for step in steps],
            ["Verify the bundle provenance", "Verify the nightly provenance"],
        )
        release, nightly = steps
        # The release bundle verifies against its tag; the nightly
        # bundle verifies against main. Each condition lives in its own
        # step block, so inverting one cannot hide behind the other.
        self.assertEqual(
            release["if"], "${{ steps.select.outputs.prerelease != 'true' }}"
        )
        self.assertIn("--source-ref \"refs/tags/$HEAD_BRANCH\"", release["run"])
        self.assertEqual(
            nightly["if"], "${{ steps.select.outputs.prerelease == 'true' }}"
        )
        self.assertIn("--source-ref refs/heads/main", nightly["run"])
        for step in steps:
            with self.subTest(step=step["name"]):
                self.assertIn("gh attestation verify", step["run"])
                self.assertIn(
                    "--signer-workflow \"zajca/pohunek/.github/workflows/release-evidence.yml\"",
                    step["run"],
                )
                self.assertIn("--deny-self-hosted-runners", step["run"])
                self.assertIn("GH_TOKEN", step["env"])
        mint_at = self.text.index("- name: Mint the kit repository token")
        for step in steps:
            self.assertLess(self.text.index(f"- name: {step['name']}"), mint_at)

    @classmethod
    def publish_steps(cls):
        jobs = cls.jobs.partition("  publish:\n")[2]
        block = jobs.split("\n    steps:\n", 1)[1]
        steps, current, mode = [], None, None
        for line in block.splitlines():
            if line.startswith("      - "):
                current = {"env": "", "if": "", "run": "", "name": ""}
                steps.append(current)
                mode = None
                rest = line[len("      - "):]
                if rest.startswith("name: "):
                    current["name"] = rest[len("name: "):]
                continue
            if current is None:
                continue
            if line.strip() == "":
                if mode:
                    current[mode] += "\n"
                continue
            if line.startswith("        env:"):
                mode = "env"
            elif line.startswith("        if: "):
                current["if"] = line.split("if: ", 1)[1]
                mode = None
            elif line.startswith("        run: |"):
                mode = "run"
            elif line.startswith("          ") and mode:
                current[mode] += line[10:] + "\n"
            elif line and not line.startswith(" "):
                break
            else:
                mode = None
        return [step for step in steps if step["name"]]

    @classmethod
    def verify_steps(cls):
        return [
            step for step in cls.publish_steps()
            if step["name"] in ("Verify the bundle provenance", "Verify the nightly provenance")
        ]

    @classmethod
    def action_env(cls, step):
        # The subprocess env comes from the step's own `env:` block. The
        # exact expression `${{ github.token }}` maps to a fixture value;
        # any other expression maps to the empty string, which is what
        # Actions gives for an unset secret or variable.
        def substitute(value):
            def resolve(match):
                expression = match.group(1).strip()
                if expression == "github.token":
                    return "step-fixture-token"
                if expression == "github.event.workflow_run.head_branch":
                    return "v0.44.0"
                return ""
            return re.sub(r"\$\{\{\s*(.*?)\s*\}\}", resolve, value)

        env = {}
        for line in step["env"].splitlines():
            if not line.strip():
                continue
            key, _, value = line.partition(": ")
            env[key] = substitute(value.strip())
        return env

    def run_verify(self, name, env_overrides, files):
        step = next(step for step in self.verify_steps() if step["name"] == name)
        body = step["run"]
        env = {**self.action_env(step), **env_overrides}
        root = Path(tempfile.mkdtemp(prefix="plugin-kit-verify-"))
        self.addCleanup(shutil.rmtree, root, ignore_errors=True)
        dist = root / "dist"
        dist.mkdir()
        for relative in files:
            (dist / relative).write_bytes(b"fixture")
        bindir = root / "bin"
        bindir.mkdir()
        (bindir / "gh").write_text("#!/bin/sh\n" + FAKE_GH_ATTESTATION_VERIFY)
        (bindir / "gh").chmod(0o755)
        call_log = root / "gh-calls.log"
        call_log.write_text("")
        env = {
            "PATH": f"{bindir}:/usr/bin:/bin",
            "HOME": str(root),
            "CORE_REPO": "zajca/pohunek",
            "GH_CALL_LOG": str(call_log),
            **env,
        }
        completed = subprocess.run(
            ["bash", "-euo", "pipefail", "-c", body],
            cwd=root, env=env, capture_output=True, text=True, timeout=60,
        )
        return completed, call_log

    def test_the_verify_steps_authenticate_gh(self):
        files = [
            "pohunek-plugin-kit-0.44.0-x86_64-unknown-linux-gnu.tar.zst",
            "pohunek-plugin-kit-0.44.0-aarch64-apple-darwin.tar.zst",
        ]
        for step in self.verify_steps():
            with self.subTest(step=step["name"]):
                self.assertIn("GH_TOKEN: ${{ github.token }}", step["env"])
                # The run below inherits the step's own env, so it proves
                # the step authenticates gh on its own.
                completed, call_log = self.run_verify(step["name"], {}, files)
                self.assertEqual(completed.returncode, 0, completed.stderr)
                # The security property is that every uploaded bundle is
                # verified against the pinned signer workflow and ref, so
                # the test checks each gh call's full argv, not just that
                # the flags appear somewhere in the script.
                calls = call_log.read_text().splitlines()
                expected_ref = (
                    "refs/tags/v0.44.0"
                    if step["name"] == "Verify the bundle provenance"
                    else "refs/heads/main"
                )
                expected = [
                    " ".join([
                        "attestation", "verify", bundle,
                        "--repo", "zajca/pohunek",
                        "--signer-workflow", "zajca/pohunek/.github/workflows/release-evidence.yml",
                        "--source-ref", expected_ref,
                        "--deny-self-hosted-runners",
                    ])
                    for bundle in sorted(files)
                ]
                self.assertEqual(calls, expected)
                # An unset secret or variable gives the step an empty
                # `GH_TOKEN`, which gh refuses (exit 4) instead of
                # verifying nothing.
                refused, _ = self.run_verify(
                    step["name"], {"GH_TOKEN": ""}, files
                )
                self.assertEqual(refused.returncode, 4)
                self.assertIn("GH_TOKEN", refused.stderr)

    def test_the_publish_is_draft_first(self):
        publish = self.text.partition("- name: Publish the release")[2]
        create = publish.index("gh release create")
        upload = publish.index("gh release upload")
        edit = publish.index("gh release edit")
        self.assertLess(create, upload)
        self.assertLess(upload, edit)
        self.assertIn("--draft", publish)
        self.assertIn("--draft=false", publish)
        self.assertNotIn("--verify-tag", publish)
        self.assertIn("--target main", publish)
        self.assertIn("dist/*.tar.zst dist/SHA256SUMS", publish)
        self.assertIn("--prerelease", publish)

    def test_the_prune_keeps_a_bounded_nightly_history(self):
        prune = self.text.partition("- name: Prune nightlies older than 30 days")[2]
        self.assertIn("30 days ago", prune)
        self.assertIn("gh release delete", prune)
        self.assertIn("--cleanup-tag", prune)
        # A release's createdAt is the date of its target commit, and the
        # kit repository's main never moves (#2619): the selection must
        # never read createdAt. The cutoff is a YYYYMMDD day, interpolated
        # into the --jq string after format validation.
        self.assertIn("+%Y%m%d", prune)
        self.assertNotIn(".createdAt", prune)
        self.assertIn("--json tagName,isPrerelease", prune)
        self.assertIn('test(\\"^nightly-[0-9]{8}-[0-9a-f]{12}\\$\\")', prune)
        self.assertIn('.tagName[8:16] < \\"$cutoff\\")', prune)
        # The release this run just published is never in the delete set.
        self.assertIn('.tagName != \\"$TAG\\")', prune)
        self.assertIn("TAG: ${{ steps.select.outputs.tag }}", prune)
        condition = re.search(r"(?m)^      - name: Prune nightlies older than 30 days\n        if: (.+)$", self.text)
        self.assertIsNotNone(condition, "the prune step runs for nightlies only")
        assert condition is not None
        self.assertIn("prerelease", condition.group(1))

    def test_concurrent_publishes_are_serialized(self):
        header = self.text.partition("\njobs:\n")[0]
        self.assertNotIn("concurrency:", header)
        publish = self.jobs.partition("  publish:\n")[2]
        self.assertIn("    concurrency:\n      group: plugin-kit-publish\n", publish)

    def test_the_publish_runs_in_the_gated_environment(self):
        publish = self.jobs.partition("  publish:\n")[2]
        self.assertIn("    environment: plugin-kit-publish\n", publish)


FAKE_GH_ATTESTATION_VERIFY = """\
# The real gh refuses to run in Actions without a token:
# "gh: To use GitHub CLI in a GitHub Actions workflow, set the GH_TOKEN
# environment variable" (exit 4). The fake fails the same way so a
# verify step without the token cannot regress to green.
if [ "$1 $2" = "attestation verify" ]; then
  if [ -z "${GH_TOKEN:-}" ]; then
    echo "gh: To use GitHub CLI in a GitHub Actions workflow, set the GH_TOKEN environment variable" >&2
    exit 4
  fi
  printf '%s\n' "$*" >> "${GH_CALL_LOG:?the verify harness sets GH_CALL_LOG}"
  exit 0
fi
"""


FAKE_GH_RELEASE_VIEW = """\
# The gh 2.x `release view --json` fields: an unknown field
# exits nonzero, so a workflow that asks for one fails instead of
# publishing on empty data.
if [ "$1 $2" = "release view" ]; then
  shift 2
  fields=""
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --json) fields="$2"; shift 2 ;;
      *) shift ;;
    esac
  done
  allowed=",apiUrl,assets,author,body,createdAt,databaseId,id,isDraft,isImmutable,isPrerelease,name,publishedAt,tagName,tarballUrl,targetCommitish,uploadUrl,url,zipballUrl,"
  old="$IFS"; IFS=','; set -- $fields; IFS="$old"
  for field in "$@"; do
    case "$allowed" in
      *",$field,"*) ;;
      *) echo "Unknown JSON field: '$field'" >&2; exit 1 ;;
    esac
  done
  printf '%s' "$PLUGIN_KIT_VIEW"
  exit 0
fi
case "$*" in
  *"api repos/"*"/git/ref/tags/"*)
    case "$*" in
      *"--jq ".object.sha*) printf '%s' "$PLUGIN_KIT_REF" ;;
      *"--jq ".object.type*) printf '%s' "$PLUGIN_KIT_KIND" ;;
      *) echo "unexpected gh api call: $*" >&2; exit 99 ;;
    esac
    ;;
  *"api repos/"*"/git/tags/"*)
    printf '%s' "$PLUGIN_KIT_TAG"
    ;;
  *)
    echo "unexpected gh call: $*" >&2
    exit 99
    ;;
esac
"""


FAKE_GH_PRUNE = """\
# The real gh refuses to run in Actions without a token:
# "gh: To use GitHub CLI in a GitHub Actions workflow, set the GH_TOKEN
# environment variable" (exit 4). The fake fails the same way so the
# prune step without the App token cannot regress to green.
if [ -z "${GH_TOKEN:-}" ]; then
  echo "gh: To use GitHub CLI in a GitHub Actions workflow, set the GH_TOKEN environment variable" >&2
  exit 4
fi
# The prune asks only for the two fields it selects on: tagName and
# isPrerelease. Asking for createdAt would regress to #2619, where the
# fixed target-commit date of the kit repository deleted every nightly.
# The canned releases run through the real `jq` with the --jq program
# the step passes, so the test exercises the actual selection.
if [ "$1 $2" = "release list" ]; then
  fields=""
  program=""
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --json) fields="$2"; shift 2 ;;
      --jq) program="$2"; shift 2 ;;
      *) shift ;;
    esac
  done
  if [ "$fields" != "tagName,isPrerelease" ]; then
    echo "unexpected --json fields: $fields" >&2
    exit 99
  fi
  if [ -z "$program" ]; then
    echo "the release list call carries no --jq program" >&2
    exit 99
  fi
  printf '%s\n' "release list $fields" >> "${GH_CALL_LOG:?the prune harness sets GH_CALL_LOG}"
  # gh prints a top-level string result raw, like jq's -r flag.
  printf '%s' "$PLUGIN_KIT_RELEASES" | jq -r "$program"
  exit $?
fi
case "$1 $2" in
  "release delete")
    printf '%s\n' "release delete $3" >> "${GH_CALL_LOG:?the prune harness sets GH_CALL_LOG}"
    exit 0
    ;;
esac
echo "unexpected gh call: $*" >&2
exit 99
"""


FAKE_DATE_PRUNE = """\
# The paused clock: the prune body computes the cutoff from `now - 30
# days`, so the fixture answers that one invocation with the fixed
# cutoff day from the environment. A real clock would age the fixture
# releases and flip the expected delete set.
if [ "$*" = "-u -d 30 days ago +%Y%m%d" ]; then
  printf '%s\n' "$PLUGIN_KIT_CUTOFF"
  exit 0
fi
echo "unexpected date call: $*" >&2
exit 99
"""


class PluginKitPublishShellTests(unittest.TestCase):
    """The tag-selection and bundle-check `run:` bodies against fixtures."""

    @classmethod
    def step(cls, name):
        lines = WORKFLOW.read_text().splitlines()
        start = next(i for i, line in enumerate(lines) if line.strip() == f"- name: {name}")
        run_at = next(i for i in range(start, len(lines)) if lines[i].strip() == "run: |")
        indent = len(lines[run_at]) - len(lines[run_at].lstrip()) + 2
        body = []
        for line in lines[run_at + 1:]:
            if line.strip() == "" or len(line) - len(line.lstrip()) >= indent:
                body.append(line[indent:] if len(line) >= indent else "")
            elif line.strip().startswith("-"):
                break
            else:
                body.append(line)
        return "\n".join(body)

    def run_select(self, env, view="false false", ref="deadbeef", kind="commit", tag="deadbeef"):
        root = Path(tempfile.mkdtemp(prefix="plugin-kit-select-"))
        self.addCleanup(shutil.rmtree, root, ignore_errors=True)
        out = root / "GITHUB_OUTPUT"
        out.write_text("")
        bindir = root / "bin"
        bindir.mkdir()
        (bindir / "gh").write_text("#!/bin/sh\n" + FAKE_GH_RELEASE_VIEW)
        (bindir / "gh").chmod(0o755)
        env = {
            "PATH": f"{bindir}:/usr/bin:/bin",
            "HOME": str(root),
            "GITHUB_OUTPUT": str(out),
            "GH_TOKEN": "fixture",
            "CORE_REPO": "zajca/pohunek",
            "WORKFLOW_PATH": ".github/workflows/release.yml",
            "HEAD_REPO": "zajca/pohunek",
            "PLUGIN_KIT_VIEW": view,
            "PLUGIN_KIT_REF": ref,
            "PLUGIN_KIT_KIND": kind,
            "PLUGIN_KIT_TAG": tag,
            **env,
        }
        completed = subprocess.run(
            ["bash", "-euo", "pipefail", "-c", self.step("Select the release tag")],
            cwd=root, env=env, capture_output=True, text=True, timeout=60,
        )
        return completed, out

    def release_env(self, branch="v0.44.0", sha="394a7a440abc1234567890abcdef1234567890ab", **extra):
        return {
            "WORKFLOW_NAME": "Release",
            "HEAD_BRANCH": branch,
            "HEAD_SHA": sha,
            **extra,
        }

    def run_body(self, name, env, files=(), checksums=True):
        root = Path(tempfile.mkdtemp(prefix="plugin-kit-publish-"))
        self.addCleanup(shutil.rmtree, root, ignore_errors=True)
        for relative in files:
            path = root / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"fixture")
        if checksums:
            dist = root / "dist"
            lines = []
            for bundle in sorted(dist.glob("pohunek-plugin-kit-*.tar.zst")):
                digest = subprocess.run(
                    ["sha256sum", str(bundle)], capture_output=True, text=True, check=True
                ).stdout.split()[0]
                lines.append(f"{digest}  {bundle.name}")
            (dist / "kit.tar.zst.sha256").write_text("\n".join(lines) + "\n")
        env = {"PATH": "/usr/bin:/bin", "HOME": str(root), **env}
        completed = subprocess.run(
            ["bash", "-euo", "pipefail", "-c", self.step(name)],
            cwd=root, env=env, capture_output=True, text=True, timeout=60,
        )
        return completed, root

    def outputs(self, out):
        values = {}
        for line in out.read_text().splitlines():
            key, _, value = line.partition("=")
            values[key] = value
        return values

    def test_the_select_maps_a_release_tag(self):
        sha = "394a7a440abc1234567890abcdef1234567890ab"
        completed, out = self.run_select(
            self.release_env(sha=sha), view="false false", ref=sha,
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertEqual(
            self.outputs(out), {"tag": "core-v0.44.0", "prerelease": "false"}
        )

    def test_the_select_maps_an_annotated_tag(self):
        sha = "394a7a440abc1234567890abcdef1234567890ab"
        tag_object = "aaaaaaaabbbbccccddddeeeeffff000011112222"
        completed, out = self.run_select(
            self.release_env(sha=sha), view="false false", ref=tag_object,
            kind="tag", tag=sha,
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertEqual(
            self.outputs(out), {"tag": "core-v0.44.0", "prerelease": "false"}
        )

    def test_the_select_refuses_a_non_tag_release_run(self):
        for branch in ("main", "v0.44", "0.44.0"):
            with self.subTest(branch=branch):
                completed, _ = self.run_select(self.release_env(branch=branch))
                self.assertNotEqual(completed.returncode, 0)
                self.assertIn("must come from a vX.Y.Z tag", completed.stdout)

    def test_the_select_refuses_an_unpublished_release(self):
        sha = "394a7a440abc1234567890abcdef1234567890ab"
        for view, message in (
            ("true false", "is not published"),
            ("false true", "is a pre-release"),
        ):
            with self.subTest(view=view):
                completed, _ = self.run_select(self.release_env(sha=sha), view=view, ref=sha)
                self.assertNotEqual(completed.returncode, 0)
                self.assertIn(message, completed.stdout + completed.stderr)

    def test_the_select_refuses_a_tag_commit_mismatch(self):
        sha = "394a7a440abc1234567890abcdef1234567890ab"
        completed, _ = self.run_select(
            self.release_env(sha=sha), view="false false", ref="0" * 40,
        )
        self.assertNotEqual(completed.returncode, 0)
        self.assertIn("points at", completed.stdout + completed.stderr)

    def test_the_select_refuses_a_wrong_release_workflow(self):
        completed, _ = self.run_select(
            {**self.release_env(), "WORKFLOW_PATH": ".github/workflows/ci.yml"},
        )
        self.assertNotEqual(completed.returncode, 0)
        self.assertIn("must come from release.yml", completed.stdout)

    def test_the_select_refuses_a_forked_release_run(self):
        completed, _ = self.run_select(
            {**self.release_env(), "HEAD_REPO": "someone/pohunek"},
        )
        self.assertNotEqual(completed.returncode, 0)
        self.assertIn("must come from zajca/pohunek", completed.stdout)

    def test_the_select_maps_a_nightly_run(self):
        completed, out = self.run_select(
            {
                "WORKFLOW_NAME": "CI",
                "WORKFLOW_PATH": ".github/workflows/ci.yml",
                "HEAD_BRANCH": "main",
                "HEAD_SHA": "394a7a440abc1234567890abcdef1234567890ab",
            },
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        outputs = self.outputs(out)
        self.assertEqual(outputs["prerelease"], "true")
        self.assertRegex(outputs["tag"], r"^nightly-20[0-9]{6}-394a7a440abc$")

    def test_the_select_refuses_a_short_sha(self):
        completed, _ = self.run_select(
            {
                "WORKFLOW_NAME": "CI",
                "WORKFLOW_PATH": ".github/workflows/ci.yml",
                "HEAD_BRANCH": "main",
                "HEAD_SHA": "xyz",
            },
        )
        self.assertNotEqual(completed.returncode, 0)
        self.assertIn("must carry a commit sha", completed.stdout)

    def test_the_select_refuses_an_unexpected_workflow(self):
        completed, _ = self.run_select(
            {
                "WORKFLOW_NAME": "Docs",
                "HEAD_BRANCH": "main",
                "HEAD_SHA": "394a7a440abc1234567890abcdef1234567890ab",
            },
        )
        self.assertNotEqual(completed.returncode, 0)
        self.assertIn("unexpected workflow run", completed.stdout)

    def kit_files(self, *versions):
        files = []
        for version, target in versions:
            name = f"pohunek-plugin-kit-{version}-{target}.tar.zst"
            files.append(f"dist/{name}")
        return files

    def test_the_check_accepts_matching_bundles_for_a_release(self):
        files = self.kit_files(
            ("0.44.0", "x86_64-unknown-linux-gnu"),
            ("0.44.0", "aarch64-apple-darwin"),
        )
        completed, root = self.run_body(
            "Check the bundle checksums and version",
            {"TAG": "core-v0.44.0"},
            files=files,
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertTrue((root / "dist" / "SHA256SUMS").is_file())

    def test_the_check_accepts_matching_bundles_for_a_nightly(self):
        files = self.kit_files(
            ("0.44.0", "x86_64-unknown-linux-gnu"),
            ("0.44.0", "aarch64-apple-darwin"),
        )
        completed, _ = self.run_body(
            "Check the bundle checksums and version",
            {"TAG": "nightly-20261118-394a7a440abc"},
            files=files,
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)

    def test_the_check_rejects_a_version_mismatch(self):
        files = self.kit_files(
            ("0.44.0", "x86_64-unknown-linux-gnu"),
            ("0.44.0", "aarch64-apple-darwin"),
        )
        completed, _ = self.run_body(
            "Check the bundle checksums and version",
            {"TAG": "core-v0.43.0"},
            files=files,
        )
        self.assertNotEqual(completed.returncode, 0)
        self.assertIn("does not match the bundle version", completed.stdout + completed.stderr)

    def test_the_check_rejects_disagreeing_bundles(self):
        files = self.kit_files(
            ("0.44.0", "x86_64-unknown-linux-gnu"),
            ("0.43.0", "aarch64-apple-darwin"),
        )
        completed, _ = self.run_body(
            "Check the bundle checksums and version",
            {"TAG": "nightly-20261118-394a7a440abc"},
            files=files,
        )
        self.assertNotEqual(completed.returncode, 0)
        self.assertIn("disagree on the version", completed.stdout + completed.stderr)

    def test_the_check_rejects_a_single_bundle(self):
        files = self.kit_files(("0.44.0", "x86_64-unknown-linux-gnu"))
        completed, _ = self.run_body(
            "Check the bundle checksums and version",
            {"TAG": "core-v0.44.0"},
            files=files,
        )
        self.assertNotEqual(completed.returncode, 0)
        self.assertIn("expected the gnu and darwin kit bundles", completed.stdout + completed.stderr)

    def test_the_check_rejects_a_bad_checksum(self):
        files = self.kit_files(
            ("0.44.0", "x86_64-unknown-linux-gnu"),
            ("0.44.0", "aarch64-apple-darwin"),
        )
        root = Path(tempfile.mkdtemp(prefix="plugin-kit-publish-"))
        self.addCleanup(shutil.rmtree, root, ignore_errors=True)
        for relative in files:
            path = root / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"fixture")
        (root / "dist" / "kit.tar.zst.sha256").write_text(
            "0" * 64 + "  pohunek-plugin-kit-0.44.0-x86_64-unknown-linux-gnu.tar.zst\n"
        )
        completed = subprocess.run(
            ["bash", "-euo", "pipefail", "-c", self.step("Check the bundle checksums and version")],
            cwd=root,
            env={"PATH": "/usr/bin:/bin", "HOME": str(root), "TAG": "core-v0.44.0"},
            capture_output=True, text=True, timeout=60,
        )
        self.assertNotEqual(completed.returncode, 0)

    # The release fixture the prune tests share. Every `createdAt` carries
    # the date of the kit repository's one fixed `main` commit, the exact
    # shape that made the createdAt-based prune delete every nightly from
    # 2026-12-26 on (#2619). The expected delete set must therefore depend
    # on the date in the nightly tag alone. The paused clock answers the
    # cutoff with 20261126, so: nightly-20261225 is recent, nightly-20261126
    # is exactly 30 days old (kept: the step prunes tags *older* than 30
    # days), nightly-20261125 and nightly-20261119 are older, and two tags
    # with old dates carry a malformed shape the selection must not touch.
    PRUNE_RELEASES = [
        {"tagName": "core-v0.44.0", "isPrerelease": False, "createdAt": "2026-11-26T11:43:47Z"},
        {"tagName": "nightly-20261225-1a2b3c4d5e6f", "isPrerelease": True, "createdAt": "2026-11-26T11:43:47Z"},
        {"tagName": "nightly-20261126-2b3c4d5e6f70", "isPrerelease": True, "createdAt": "2026-11-26T11:43:47Z"},
        {"tagName": "nightly-20261125-3c4d5e6f7081", "isPrerelease": True, "createdAt": "2026-11-26T11:43:47Z"},
        {"tagName": "nightly-20261119-4d5e6f708192", "isPrerelease": True, "createdAt": "2026-11-26T11:43:47Z"},
        {"tagName": "nightly-20261125-5e6f7081", "isPrerelease": True, "createdAt": "2026-11-26T11:43:47Z"},
        {"tagName": "nightly-20261125-x", "isPrerelease": True, "createdAt": "2026-11-26T11:43:47Z"},
        {"tagName": "nightly-20261110-6f708192a3b4", "isPrerelease": False, "createdAt": "2026-11-26T11:43:47Z"},
    ]

    def run_prune(self, tag, cutoff="20261126", releases=PRUNE_RELEASES, gh_token="fixture"):
        root = Path(tempfile.mkdtemp(prefix="plugin-kit-prune-"))
        self.addCleanup(shutil.rmtree, root, ignore_errors=True)
        call_log = root / "gh-calls.log"
        call_log.write_text("")
        bindir = root / "bin"
        bindir.mkdir()
        for name, body in (("gh", FAKE_GH_PRUNE), ("date", FAKE_DATE_PRUNE)):
            path = bindir / name
            path.write_text("#!/bin/sh\n" + body)
            path.chmod(0o755)
        env = {
            "PATH": f"{bindir}:/usr/bin:/bin",
            "HOME": str(root),
            "GH_TOKEN": gh_token,
            "GH_CALL_LOG": str(call_log),
            "KIT_REPO": "pohunekd/pohunek-plugin-kit",
            "TAG": tag,
            "PLUGIN_KIT_CUTOFF": cutoff,
            "PLUGIN_KIT_RELEASES": json.dumps(releases),
        }
        completed = subprocess.run(
            ["bash", "-euo", "pipefail", "-c", self.step("Prune nightlies older than 30 days")],
            cwd=root, env=env, capture_output=True, text=True, timeout=60,
        )
        deletions = [
            line.split()[2]
            for line in call_log.read_text().splitlines()
            if line.startswith("release delete ")
        ]
        return completed, deletions, call_log.read_text().splitlines()

    def test_the_prune_selects_by_the_tag_date_not_createdat(self):
        # The defect (#2619): with a createdAt-based selection and the kit
        # repository's fixed main-commit date, every nightly including the
        # one this run just published would be deleted once the wall clock
        # passed 2026-12-26. Here every createdAt is that old date, yet
        # only the two nightlies whose tag dates are older than the cutoff
        # are deleted.
        completed, deletions, calls = self.run_prune(
            "nightly-20261226-9a8b7c6d5e4f",
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertEqual(
            deletions,
            ["nightly-20261125-3c4d5e6f7081", "nightly-20261119-4d5e6f708192"],
        )
        list_calls = [line for line in calls if line.startswith("release list")]
        self.assertEqual(list_calls, ["release list tagName,isPrerelease"])

    def test_the_prune_never_deletes_the_release_the_same_run_published(self):
        # Even a just-published tag whose date is older than the cutoff
        # stays: the exclusion is the tag, not the date.
        published = "nightly-20261125-3c4d5e6f7081"
        completed, deletions, _ = self.run_prune(published)
        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertEqual(deletions, ["nightly-20261119-4d5e6f708192"])

    def test_the_prune_refuses_to_run_without_a_token(self):
        # An unset secret or variable gives the step an empty `GH_TOKEN`,
        # which gh refuses (exit 4) instead of pruning anything.
        completed, deletions, _ = self.run_prune(
            "nightly-20261226-9a8b7c6d5e4f", gh_token="",
        )
        self.assertNotEqual(completed.returncode, 0)
        self.assertIn("GH_TOKEN", completed.stderr)
        self.assertEqual(deletions, [])

    def test_the_prune_keeps_malformed_nightly_tags(self):
        # Only a well-shaped nightly-YYYYMMDD-<sha12> tag is a prune
        # candidate; anything else in the kit repository is left alone.
        releases = [
            {"tagName": "nightly-20261125-3c4d5e6f7081", "isPrerelease": True, "createdAt": "2026-11-26T11:43:47Z"},
            {"tagName": "nightly-20261125-5e6f7081", "isPrerelease": True, "createdAt": "2026-11-26T11:43:47Z"},
            {"tagName": "nightly-20261125-x", "isPrerelease": True, "createdAt": "2026-11-26T11:43:47Z"},
            {"tagName": "nightly-20261119-4d5e6f708192", "isPrerelease": True, "createdAt": "2026-11-26T11:43:47Z"},
        ]
        completed, deletions, _ = self.run_prune(
            "nightly-20261226-9a8b7c6d5e4f", releases=releases,
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertEqual(
            deletions,
            ["nightly-20261125-3c4d5e6f7081", "nightly-20261119-4d5e6f708192"],
        )


if __name__ == "__main__":
    unittest.main()
