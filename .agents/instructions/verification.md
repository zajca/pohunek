# Verification

CI runs with `RUSTFLAGS=-D warnings` (warnings are errors). Run these before
considering work done; they mirror CI exactly:

```bash
cargo fmt --all --check
scripts/check-rust-toolchain-pin                        # no floating Rust channel in CI
cargo clippy --workspace --all-targets --all-features   # must be clean under -D warnings
cargo build -p pohunek-session-worker --bin pohunek-sessiond  # daemon tests spawn it by path
cargo build -p pohunek-test-support --bin pohunek-test-reaper  # TestEnv arms it for every fixture root
scripts/heavy-run cargo nextest run --profile ci --test-threads 16 --workspace --all-features
# Sixteen threads through scripts/heavy-run (see docs/development.md, "Heavy
# runs"): measured ~150 s for the full workspace suite (7764 tests) on the
# 24-CPU host, against ~686 s at 4 threads. Twenty threads averaged slower
# (173 s) and flaked under load (#2267, #2268; #2269 at sixteen).
cargo test --doc --workspace --all-features              # nextest excludes doctests
cargo build --workspace --release                        # release profile must build (CI: see below)
cargo xtask docs check                                   # schema/log fragments/drift/source-map/prompt contract shape/verifier/secrets/runbooks/doc commands/crate table/package lists/doc index/onboarding floor/numeric facts/plugin directories/feature table (the drift facts are the open list in crates/xtask/src/doc_drift.rs and doc_drift/)
scripts/build-hermes-package /abs/hermes.tar.zst        # Hermes runtime package for the gate
cargo xtask hermes compatibility --bin-dir ABS --package /abs/hermes.tar.zst  # pinned, model-free Hermes CLI/golden gate
```

Start this command only when no earlier run of it is live (the slot locks and
`pgrep -af 'cargo nextest run'` show one); a retry beside a live run is not
evidence. The rule and why are in `docs/development.md`, "Heavy runs".

The `platform contracts (arm64)` CI job runs natively on Apple Silicon macOS
with `MACOSX_DEPLOYMENT_TARGET=14.0`. It lints nine packages with one clippy
run: `pohunek-platform` (including the real-launchd suite `tests/launchd.rs`),
`pohunek-paths`, `pohunek-worker-protocol`, `pohunek-session-worker`,
`pohunek-service-config`, `pohunek-test-support`, `pohunek-daemon`,
`pohunek-cli`, and `pohunek-hostcheck`. Their tests come from one nextest
archive built with `--profile macos`: `scripts/test-partitions --archive-file
<archive> check-macos --scope lane` proves each test is selected exactly once,
and `run-macos` runs them. The `macos` profile in `.config/nextest.toml` runs
five threads, retries twice for diagnosis (a flaky result still fails the run),
and serializes the tests that drive the shared `gui/<uid>` launchd domain. The
job runs the lane packages' doctests natively (nextest runs none), runs the
APFS foreign-owner test and the root admin-group lookup test as root from
the extracted archive, and fails hard when
the runner's `gui/<uid>` launchd domain is absent. It also runs the macOS
contributor path first: the `scripts/tests/test_dev_bootstrap.py` scenarios under the runner's
`python3` (>= 3.11, checked) and `scripts/dev-bootstrap --json --path native`,
which must report `launchd-gui-domain` as `ok`. Linux clippy never compiles the
launchd backend or any other `cfg(target_os = "macos")` code, so lint it from
Linux with `scripts/darwin-check` before pushing (`scripts/darwin-check -p
<crate>` narrows it; `bacon darwin-check` re-runs it on save). It runs
`cargo clippy --target aarch64-apple-darwin --all-targets --all-features -- -D
warnings` over the workspace and needs `rustup target add aarch64-apple-darwin`
plus `zig` on PATH: `ring` and `psm` compile C in their build scripts, and `zig
cc` supplies the macOS libc headers a Linux host lacks. It only checks, so a
green run says the macOS code compiles and lints, not that it behaves; the CI
job `macOS lint from Linux (aarch64-apple-darwin clippy)` runs the same
script on every pull request, and the native jobs stay the behavior evidence.
The `macOS tier packages (arm64)` job covers the other macOS packages,
`pohunek-client`, `pohunek-netbird`, `pohunek-overlay-tailscale`,
`pohunek-package`, and `xtask`, with `run-macos-tier` from a 14-package archive. `check-macos --scope all` checks
the full set. It never runs on a pull request: only pushes, the daily schedule,
and `main` or `nightly` dispatches start it.
The Hermes macOS job (`hermes-compatibility-macos`) runs the xtask Hermes
harness tests and the real-Hermes `hermes_package` scenario with `cargo nextest
run --profile macos`, and packages the daemon archive it checks from the
binaries of `macos-release-build`. Each test runs at most once per OS in a CI
run (#1226): `run-macos-tier` always passes `--skip-owned-by hermes-macos`,
because the Hermes macOS job runs in every run that starts the tier, and the
lane passes it under the Hermes macOS job's own condition, so neither repeats
what that job runs. Whenever the lane leaves those tests out, the `test
selection verdict` fails a run whose Hermes macOS job did not pass. The `test
selection verdict` job also runs the same-OS duplicate check in the main and
nightly tiers: it reads the JUnit
report of every `ci.yml` test job with `scripts/test-duplicates` and fails on
a test that two jobs of the same OS ran, unless `scripts/test-duplicates.json`
allows it with a reason. A new JUnit artifact must be named there with its OS
and matched by the job's download pattern, or the check fails. The release
rehearsal's reports come from a called workflow and are not read. The G3 audit's
reports are separate evidence: it deliberately repeats the shards in sparse
trees, so its `test-selection-audit` artifact is excluded from this duplicate
check. Under that profile the tests of xtask's `hermes::tests`
run one at a time (test group `hermes-pty`), because its PTY scenarios take
turns on an in-process mutex that a process per test cannot share.

The nightly `ci-budgets` workflow checks per-step and per-job medians
over the newest 30 green `ci.yml` runs per event against
`scripts/ci-budgets.json`. With `--report-issue` it keeps one
`ci-budget`-labelled issue per regression episode current: an exceedance
writes the table and adds a comment, while a recovered night rewrites the
body and closes the issue, so the next regression opens a new issue and
comments again. A pull request that makes a
budgeted step faster lowers its budget in the same pull request; raising
a budget needs a reason in its entry.

The real-systemd suites (`crates/platform/tests/systemd.rs`,
`crates/daemon/tests/systemd_durable_worker.rs`,
`crates/cli/tests/service_systemd.rs`,
`crates/cli/tests/setup_host_native.rs`,
`crates/cli/tests/setup_host.rs`,
`crates/daemon/tests/supervised_lifecycle.rs`,
`crates/cli/tests/service_upgrade.rs`) have their real-systemd scenarios
`#[ignore]`d on Linux, and those need
`POHUNEK_SYSTEMD_E2E=1` plus a running user manager; the Linux CI job
`real systemd supervision` runs every listed suite with `--ignored --test-threads 1`
after building the daemon, worker, and CLI binaries. Run them locally the same
way (`POHUNEK_DAEMON_BIN`, `POHUNEK_WORKER_BIN`, and `POHUNEK_CLI_BIN` point the
suites at the built binaries). The `privileged_` scenarios of
`supervised_lifecycle.rs` start a bystander through
`sudo systemd-run --scope` and need `POHUNEK_PRIVILEGED_E2E=1` plus passwordless
`sudo`, which only the CI job provides; a local run adds `--skip privileged_`.
The `privileged_` scenario of `systemd_durable_worker.rs` kills and restarts the
runner's own user manager, so the CI job runs it alone in its last step and every
other run of that suite skips it (`--skip privileged_`); never run it on a
developer host. The `upgrade from the previous release` CI job (`.github/workflows/upgrade.yml`,
called by `ci.yml` when the daemon, worker, protocol, or CLI crates change, and
by `release.yml` before any publishable binary is built) installs the previous
release's published Linux binaries (checksum verified, never rebuilt), runs
it on the built-in Claude Code and Codex runtimes, with no package installed and
no profile pinned. It installs its managed Claude hooks and starts a stopped and
a live session of Claude profiles, each launched by a fake agent that runs those
hooks (`crates/cli/tests/release_upgrade.rs`). This build then runs
`pohunek service check` and one `pohunek service upgrade` without
`--accept-runtime-loss`, and the test asserts that both preflights judge the live
and the stopped session `adoptable`, that the plan installs the claude and codex
packages and binds every profile, and that the applied step pins every host
profile to the head's package digests and reinstalls the hooks. The live session
is adopted by the same worker and keeps `screen`, `input`, hooks and
notifications working, and the store keeps its built-in binding until a
relaunch. The stopped session resumes with a plain `resume`, which must succeed,
and its new run is pinned to the package digest; the adopted live session then
stops and resumes through the package too. The head links a probe package
directory (so its daemon installs an archive of this build's package format),
new Claude and Codex sessions launch through the packages, and the previous
release's CLI still talks to the new daemon. The head's `runtime/` tree and its
anchor are staged by `cargo xtask release test-runtime` (a test-only catalog
with a discarded key), so the step runs against the head's own packages. The
fake agents are scripts whose interpreters are copies of `/bin/sh` named
`fake-claude-sh` and `fake-codex-sh` (the worker accepts a launch process only by
an executable name containing its provider), and they answer `--version` with the
lowest release the head package's descriptor accepts. The previous release must ship a
built-in Claude and Codex runtime with the daemon archive it installs from, so
v0.34.2 is the oldest usable previous release; `scripts/upgrade-test` refuses an
older one before downloading or building anything. It uploads the previous release's store
and protocol outputs as the `upgrade-goldens-<tag>` artifact. Run it on any pair
with `gh workflow run upgrade.yml -f previous_tag=v0.34.2 -f head_ref=<ref>`
(the harness comes from the dispatched ref; `head_ref` is only the source built
as the target, and it is a branch, tag or commit of this repository, never
`refs/pull/*` or a fork commit; see Fork heads below). Run it locally on a Linux x86_64 host with systemd, passwordless
sudo, `gh`, and `jq`:

```bash
scripts/upgrade-test --previous latest --repo zajca/pohunek --head-dir . \
  --cache-dir ~/.cache/pohunek-upgrade --artifacts-dir /var/tmp/pohunek-upgrade-out \
  --create-account
```

CI runs it with `--current-user` instead, as the runner user against the
runner's own user manager; that mode refuses to run unless `CI=true` and
`GITHUB_ACTIONS=true`. On failure the script leaves the unit status, journals,
`service.toml`, the transaction journal, and every CLI call's output under the
artifacts directory (`diagnostics/`, and `test-output/calls/`).

Released binaries use the default `$HOME` layout and the user's systemd manager,
so the script never touches your own installation: it creates a throwaway local
account (`--create-account` is the explicit consent), starts that account's user
manager, runs the test there with a minimal environment, and deletes the account
and its home afterwards. When the target has the previous release's version the
script builds it with a `+upgrade.<commit>` version suffix (`Cargo.toml` and
`Cargo.lock` are restored). Never run the `release_upgrade` test directly in
your own account.
The `macOS release daemon build (macos-15)` CI job (`macos-release-build`)
builds the release daemon binaries with `packaging/macos/build-release` once per
run and uploads them; it runs whenever the package job or the Hermes macOS job
runs, and neither of them compiles those binaries (#1210). The `macOS package
install and upgrade (macos-15)` CI job packages version A of the daemon archive
from them and builds version B, a bumped version of the same tree, itself. Both
archives take the release path (`packaging/macos/package --stage-release`, then
`--adhoc-release`), pass `packaging/macos/audit-macho`, and are checked with
`verify-signed --adhoc`. In the nightly tier the job also rebuilds version A
from a cold release directory and requires the builder's binaries and the same
archive byte for byte. It then installs, upgrades with live sessions, refuses
corrupt archives, and uninstalls from the extracted archives against real
launchd (`scripts/acceptance/macos-package-install`). Intel Macs are outside the
current release scope. This gate does not mean complete macOS host support;
delivery scope, order, and status are tracked by the
[`Complete macOS support` milestone](https://github.com/zajca/pohunek/milestone/2),
the [macOS project](https://github.com/users/zajca/projects/4), and the issue
hierarchy rooted at #94. `docs/design/macos-support-rfc.md` records design
constraints and rationale, not live delivery state.

CI uses three execution tiers (issue #477). Pull requests always run the
required Linux checks. On PRs, the macOS jobs (platform contracts, the macOS
release daemon build, the package, Hermes and SDK macOS jobs) run only when
the head carries the `macos-gate` label AND their input filter matches
(issue #2599; a tests-only diff — only `crates/*/tests/**` of a lane-owned
crate — never selects the lane, and the coordinator labels every PR that
touches the platform-sensitive trees before its first push). On `main`, the
nightly schedule and `main`/`nightly` dispatches the macOS jobs run as
before, whatever the label. On a labelled PR whose filter matches, platform
contracts run, and the lane tests follow the `lane` part of the test
selection (#1225): it classifies the change without `docs/knowledge/`, the
platform-neutral bundle whose every reader also runs on Linux, and selects
every lane test on any dependency input, because the dependency diff covers
the host platform only. A narrowed selection whose lane part holds no lane
package skips the job, and `run-macos --selection` runs only the selected lane
tests; the lane's lint and doctests stay whole. The bundle is not in the lane
filter, so the mandatory `log.d` fragment alone starts no macOS job. Every
lane trigger outside the crates is in the test pipeline or selects every lane
test, so the job's non-test steps run whenever their inputs change. The
package job runs on `macos-15` only for packaging,
install-acceptance, launchd-service, or relevant workflow inputs; the Hermes
macOS job runs only for its narrow input filter, never because the runtime
package selection picked Hermes; and the SDK macOS job runs for its own narrow
input filter. The Linux `hermes-package` job follows the package selection like
the other runtime package jobs. A change to
`.github/workflows/ci.yml` matches all four pull-request macOS jobs' filters,
so a `macos-gate`-labelled PR runs them all, and the
release daemon build runs with the package or Hermes macOS job. The
release rehearsal, which a pull request starts through its `release_rehearsal`
filter, adds macOS jobs from the workflows it calls: the signed
`aarch64-apple-darwin` CLI and daemon builds (`rehearsal-macos`), the macOS
leg of the release consumer build, and the `aarch64-apple-darwin` release rows
of the Claude, Codex, Hermes, and Pi packages. A push to
`main` runs the main tier: platform contracts, the macOS tier packages, the
macOS release daemon build, the `macos-15` package job, Hermes macOS, and SDK
macOS, alongside the Linux jobs
selected on main. One heavy non-default job is path-filtered on that push as
it already is on a pull request (#2755): `cargo-hack (feature powerset)` runs
when the dependency graph, the feature set, a crate source or the CI workflow
changed, so a routine merge waits for the nightly run, which starts it
unconditionally. Because a merge whose pending run a later push replaced gets
no run of its own (see below), that paths decision is taken against the head
of the last completed main push run rather than against the event's own
parent: `scripts/ci-push-base` names that commit, taking only an older green
run as the base (a failed run never reached the job, and a re-run never diffs
from a newer commit), and a push with no such run or an unreadable history
runs the powerset instead of skipping it. The main tier never
runs the release rehearsal (#1207): push
to `main` and a `tier=main` dispatch skip it whatever their paths filter
computed. A new PR push cancels that PR's run in progress. Pushes to `main`
drain instead (#1209): the running main run always completes, and only the
newest push waits behind it. Merges that land during a run share the next run,
which tests the newest of them, so `main` gets a verdict without merge pauses;
a merge that a later push replaced while pending gets no run of its own. A
daily 05:00 UTC nightly run includes the main tier, the release rehearsal, the
cold rebuild comparison in the `macos-15` package job. Nightly CI evidence requires that job's install, upgrade,
and uninstall step and its cold rebuild step. macOS 15 is the only macOS version
CI runs; macOS 14 is a supported build target (deployment target 14.0) without
CI acceptance (#1224). Manual
dispatch requires the `main` or `nightly` choice; nightly adds the nightly-only
checks to main. Schedule and manual runs do not cancel PR or main runs.

On pull requests the Linux test jobs run only the tests the change can
affect (#1218). The `test selection` job builds `xtask` at the merge base and
runs its `cargo xtask affected ci` against the head
(`scripts/ci-test-selection`), so a change to the selector, its rules, or the
lockfile judges only the pull requests after it lands, and a path the base
rules do not know selects every test. `scripts/test-partitions plan
--selection` turns the selection into the fast shards to start and whether
the heavy job runs. The archive stays the whole workspace; each
job runs its shard narrowed to the selection (`run <shard> --selection`, which
is `-E '(<shard>) and (<filterset>)'`), and the `test selection check` job
proves with `check --selection` that the planned shards hold every selected
test.

A selection narrows the run only when it is `narrowed`: the run is a pull
request, its selection is `packages` or `none`, and the test pipeline equals
its merge-base copy. The pipeline is `.github/`, `.config/nextest.toml` and
all of `scripts/`, so the head scripts that narrow a run, and every module
next to them, are the merge base's; `PYTHONSAFEPATH=1` keeps a script from
importing a file from its own directory either way. A step of `ci.yml`
decides it, never a script's output. Every test runs on push, schedule, and
dispatch runs, and on a pull request that changes the pipeline, `.cargo/`,
`rust-toolchain*`, the root `Cargo.toml` outside `[workspace.dependencies]`,
or an unmapped path, or whose selector fails, times out, or writes another
schema. A pull request that rewrites `ci.yml` can remove any check, as in any
design; it changes the pipeline, so it runs every test, and the review of
workflow changes protects it. A test job narrows or skips only on a narrowed
selection, and the `test selection verdict` job fails a run whose test job or
selection check failed, was cancelled, or was skipped without one. The script
regressions run in the `script-tests` job unless a narrowed selection needs none.

A narrowed selection whose every changed file has no Rust tests and no gate
but `docs check` (`docs_only`, mode `none`; for example `docs/` outside the
mapped `docs/knowledge/` and `docs/public-api.md`, `changelog.d/` fragments validated
by the changelog guard's `scripts/changelog check`, root `*.md`, `.agents/`,
`.claude/` or `assets/`) takes the docs-only path. It skips `fmt + clippy`,
`darwin-check`, `doctests`, `build bins`, `SDK workspace checks`,
`SDK workspace`, `cargo-audit` and `cargo-shear`; push, schedule and dispatch runs still run them. No such file
reaches a build: the `every_escaping_include_is_covered` test of `xtask`
requires every `include_str!` or `include_bytes!` path outside its package
to select that package. `build tests` and `real systemd supervision` do not
wait for the selection: the `changes` paths filter decides the same path in
seconds (its `docs_only` output, from the `docs_only_*` filters that
`scripts/tests/test_ci_tiers.py` derives from the selector's rules), and a
pull request on it skips both, and with `build tests` also `test selection
check`. The verdict fails a run where one of the skipped jobs failed, was
cancelled, or was skipped by anything but that path, and a run where the
paths filter skipped `build tests` but the selection does not take the
docs-only path.

G2, running the tests from a sparse checkout that holds only the files whose
change selects a selected package (`cargo xtask affected sparse`), is wired
behind the `TEST_SELECTION_SPARSE` switch of `ci.yml`. It stays off until three
consecutive nightly runs of G3 on `main` are green.

G3, the `test selection audit (G3)` job of the nightly tier, runs
`scripts/test-partitions audit-sparse`. For each package it runs that
package's tests from the archive in the package's own sparse tree, and fails
when a run fails or runs fewer tests than the full tree lists for the package.
A red G3 usually means a test reads a path that its package's selector does
not cover: fix that by adding the path to the package's `RULES` entry, never by
relaxing the test. It can also mean the run failed for a reason no selector
covers — #2518 was the attach liveness kernel row of the `cli` shard failing
because the job never lifted
`kernel.apparmor_restrict_unprivileged_userns` as `fast-tests` and the gate's
`tests` job do — so read the failing row before touching `RULES`.

Before the final head of a pull request from this repository merges, dispatch
`ci.yml` once with `tier=main` on the branch (`gh workflow run ci.yml --ref
<branch> -f tier=main`; after a green pull request run of the same tree pass
`-f delta=true` to reuse its green jobs instead of running them again;
`scripts/release` always dispatches full runs; fork heads: see Fork heads below)
only when the diff touches a release workflow or release xtask code, the runtime
packages or packaging, the TypeScript SDK, Cargo dependencies, the protocol
version window, or what the main and nightly tiers run (their jobs in `ci.yml`,
`scripts/test-partitions`, `.config/nextest.toml`). The dispatch does not run
the release rehearsal: a pull request that changes a `release_rehearsal` input
already ran it, and a rehearsal-only failure in the product crates, docs or SDK
sources, which the filter leaves out, surfaces in the nightly tier. Ordinary
worker, PTY, hook, daemon, and CLI changes need no dispatch: the coordinator
labels those PRs with `macos-gate` before the first push, so pull-request CI
runs the macOS lanes on them; a macOS-only defect in an unlabelled PR
surfaces on `main` after merge instead.

The `release` mode of `release-evidence.yml` is an execution path no pull
request reaches: `ci.yml` calls that workflow in `rehearsal` mode only, so
`attest`, `assemble`, `attest-bundle` and `smoke-scenarios` are skipped by their
mode condition on every pull request, `main` push and nightly run, and the
release dependency chain is never walked. That is where v0.46.0 lost its
release: `attest-kit` is always skipped in a release, GitHub applies a skipped
job to every job in the dependency chain from it onwards (workflow syntax,
`jobs.<job_id>.needs`), and `attest-bundle`'s plain `if:` was therefore never
evaluated, so `publish` never ran. A `mode: release` dispatch on a scratch ref
cannot close that gap: `assemble` holds the `release` environment (deployment
policy: tags `v*`) and reads the signing seed, so only a `v*` tag reaches it.
The cheap path is the graph itself: `scripts/tests/test_release_workflow.py`
reads the verdict's three mode lists, holds them to the job set of the
workflow, and fails a job that must succeed while it inherits a skipped
ancestor (`test_a_job_that_must_run_never_inherits_a_skipped_ancestor`). It runs
in `script-tests` on every pull request. When you edit a job-level `if:` of a
release workflow, copy the guarded shape — `!cancelled()`, the mode test, and an
explicit `needs.<job>.result == 'success'` — instead of a plain condition. Only
`!cancelled()` and `always()` survive a skipped ancestor, and only unnegated;
`success()` is the default condition of a job, so `if: success() && …` is skipped
exactly like a job with no `if:`, and conjoining `success()` or `failure()` with
an accepted function leaves the whole condition false below the skip, so the
check rejects that too
(`test_the_default_condition_does_not_rescue_a_skipped_ancestor`).

**Fail fast.** When a cancelling-set job of a pull request run or a
`workflow_dispatch` run of `ci.yml` fails for a deterministic cause, its
`Cancel the run (fail fast)` step (the composite `.github/actions/cancel-run`)
cancels the run, so the jobs that are still running free their runners for
other work. The cancelling set is the jobs in the `test-selection-verdict`
`needs:` list minus the advisory `cargo-audit` and the fail-open
`test-selection` and `reuse` decisions, plus `package-version-bump`, `docs` and
`build-xtask` (whose consumers would only see a missing artifact);
every other job never cancels, and a called workflow never cancels either:
its failure shows as `failure` on the run page. Push runs (`main` drains),
scheduled runs, the advisory `cargo-audit` job and a job that was itself
cancelled never trigger it. An infrastructure failure never cancels either
(issue #2205): a network `uses:` step of the `is_network_step` list in
`scripts/tests/test_ci_tiers.py` (`taiki-e/install-action`,
`actions/download-artifact` and `upload-artifact`, `actions/setup-node`,
`actions/cache` restore, `oven-sh/setup-bun`, `actions/checkout`) carries an
`infra-` `id:`, and a `ci-retry` run whose retries are exhausted sets
`env.CI_INFRA_FAILURE`; the fail-fast step's `if:` requires all of them to
be clear, and the following `Note the infrastructure failure (no cancel)`
step writes a `::notice` instead, so the run continues. A failure tagged as
infrastructure (an exhausted retry or a failed network step) is only the
infra class: a deterministic failure of a retried command is tagged too, so
check the step log first — rerunning the failed job alone recovers only
from a flaky download. Read such a run accordingly: when a deterministic
failure cancels, the job that failed and the run end as `cancelled`, while
the failed step stays red in the job log and the step's `::error`
annotation (`Fail fast`) names the job that failed first. So a cancelled
job in a pull request run can mean that another job failed first. The
`test selection verdict` check still runs after the cancel and is red when
a job it waits for failed or was cancelled. A job that hits its
`timeout-minutes` is cancelled by GitHub and does not trigger the step, and
the two selector jobs (`test selection`, `runtime package selection`) do not
carry it, because a failed selection runs everything instead of ending the
run. A fork or Dependabot pull request has a read-only token, so the cancel
call is refused and the run keeps its real failure.

**Network retries.** Every network install step (apt-get, npm ci, bun install,
rustup, uv, cargo fetch) runs through `.github/scripts/ci-retry`, with
bounded attempts and per-attempt timeouts from the workflow `env` (or from
the setup-rust action's own defaulted `retry-*` inputs, calibrated to the
same ci.yml values). `scripts/provision-hermes-compat` runs its `uv sync`
through the helper too (`ci-retry: uv-sync-hermes`, under the uv-class
bounds); an exhausted retry fails that step with the helper's `::error`
annotation but does not set the marker, because the provisioner runs with
GITHUB_ENV cleared. An exhausted helper retry marks the job with
`CI_INFRA_FAILURE`.

**Compile cache.** `Swatinem/rust-cache` is the only compile-cache layer, and
its `shared-key` buckets are capped at eight by the reviewed scheme in
`ci.yml` (#2756): `linux-tests` (debug test builds on ubuntu-26.04: nextest
archive, doctests, the systemd acceptance tests, plus the
aarch64-linux contract tests, which save under the same name on
ubuntu-24.04-arm where the appended architecture keeps their entry apart),
`linux-clippy` (check-mode units only: `cargo clippy` and the `cargo hack`
powerset clippy), `linux-bins` (debug
default-feature binaries, xtask, the runtime packages and the `ts`-feature
binding test, on the ubuntu-24.04 glibc floor), `linux-release` (the workspace
release build), `linux-darwin` (the `aarch64-apple-darwin` cross-lint, alone
because the target triple is not part of the key), `macos-dev`
(the macOS lint, test archive and doctests, the dev binaries and the SDK e2e),
`macos-release` (the signed macOS release build and its packaging) and
`nightly-udeps` (the nightly `cargo-udeps` build).

**Shared build artifacts (#2756).** `build-xtask` builds the head's `xtask` once
per run (restoring `linux-bins`) and uploads it as `xtask-bin`. `docs`,
`package-selection`, `package-version-bump`, `ts-drift`, `hermes-package` and the
nightly `test-selection-audit` download it and run it as `"$XTASK"`; xtask finds
its checkout from the working directory, so the binary is relocatable. The first
three compile nothing and restore no compile cache (`docs` keeps cargo only for
the spike's `cargo metadata --locked`); the other three keep the toolchain for
the cargo commands they still run (`ts check`'s binding export test, the
package job's tests, the audit's `cargo fetch`/`cargo metadata`). `test-selection`
builds its selector from the merge base and never takes the head's binary: a
pull request does not judge itself. `hermes-package` runs its compatibility gate
and release consumer on the `pohunek-bins` artifact of `build-bins`, which
repeats `hermes-package`'s condition so it runs whenever that job does.
`systemd-supervision` and `upgrade-test` still build their binaries: the first
runs `cargo test` of the daemon and the cli, and cargo builds a package's
binaries for its integration tests with that invocation's features (the
`test-util` self dev-dependency), so the job compiles them either way and its
`POHUNEK_*_BIN` paths name that build; the second stamps the head version
(`X+upgrade.<commit>`) when it equals the previous release, so the shipped build
cannot pass its version check. Every consumer runs under `!cancelled()`, so a
failed producer fails its download instead of skipping the consumer. The SDK
workspace is two jobs: `sdk-fast` (`SDK workspace checks`: typecheck, lint,
`bun test` and the Node 20/22 pack contracts) needs only `test-selection` and
starts beside `build bins`; `sdk` (`SDK workspace`) runs the SDK and Hermes
plugin e2e suites on the `pohunek-bins` artifact. The verdict gates both.
`SharedBuildArtifactTests` in `scripts/tests/test_ci_tiers.py` pins this.

Three properties decide membership (#2774), and a guard test pins each:

- **The hashed environment.** `rust-cache` hashes every environment variable
  whose name starts with `CARGO`, `CC`, `CFLAGS`, `CXX`, `CMAKE` or `RUST` into
  its key, so every member of a bucket must set the same values. The mold
  `-C link-arg=-fuse-ld=mold` therefore splits a key by itself: the lint bucket
  runs without it (check mode links nothing) and every `linux-bins` member sets
  it like the saver. A pin named with a `CARGO_` prefix leaks into every
  key of the workflow, which is why the cargo-hack and cargo-udeps pins are
  `HACK_VERSION` and `UDEPS_VERSION`.
- **The compile mode and feature set.** Cargo hashes both into every unit, so a
  build-mode saver never warms a lint lane: `feature-matrix` saves the check
  units its `cargo hack --feature-powerset` runs *and* one
  `cargo clippy --workspace --all-targets --all-features` produce, because cargo
  unifies dependency features differently in the two, and the `fmt + clippy`
  lane restores the second. The binaries saver builds the `--features ts` test
  units that `ts-drift` compiles. The guard behind this property is two regexes
  over the job text - a member that runs `cargo clippy` needs a saver that runs
  `cargo clippy`, a member that builds `--features ts` needs a saver that builds
  those units - so it checks the compile mode and the `ts` feature, never the
  unit set. No saver is therefore a superset of its members; the measured gaps
  are below.
- **The profile argument names a profile of its tool.** `cargo nextest` reads
  `.config/nextest.toml`; every other cargo command reads the `[profile.*]`
  tables of `Cargo.toml`. `--profile macos` on a `cargo test` fails the step on
  every run, and since rust-cache saves in `post-if: success()`, the bucket that
  step was meant to write stays empty. `CommandProfileTests` in
  `scripts/tests/test_ci_tiers.py` pins it.

**Known gaps (#2774).** Cargo unifies dependency features per invocation, so a
member whose command selects a narrower `-p` set than its saver's commands
compiles third-party units that no saver builds. One `--unit-graph` model of
cargo's unit identity (clippy as `check`, nextest as `test --no-run`, `cargo
xtask` as `build -p xtask`) counts them per restore-only member:

| bucket | member | third-party units in no saver command |
|---|---|---|
| `linux-tests` | `systemd-supervision` | ~120 of 385 |
| `linux-tests` | `doctests` | ~40 of 460 |
| `linux-bins` | `hermes-package` | ~60 of 375 (an upper bound: the model counts the `xtask` and default-feature binary builds, which the job takes as artifacts) |
| `linux-bins` | `pi-package`, `codex-package`, `claude-package` | ~50 of 375 each |
| `linux-bins` | `upgrade` (`upgrade.yml`) | ~10 of 320 |
| `macos-dev` | `hermes-compatibility-macos` | ~85 of 380 |
| `macos-dev` | `sdk-macos` | ~15 of 285 |
| `macos-dev` | `macos-tier` | 1 of 320 |
| `macos-release` | `macos-package` | ~300 of 585 |

The figures are magnitudes from one unit-graph model of this head, not exact
counts: an independent count of the worst case's debug `xtask` closure on the
same lock gives 284 third-party units with `--target aarch64-apple-darwin` and
300 for the host target, and the macOS rows are modelled from a Linux host. The
worst case is nevertheless structural rather than a modelling artefact:
`macos-package` runs `cargo xtask docs site`, a debug build of the whole `xtask`
closure, and the saver of its bucket is a release build.

These gaps are an accepted trade-off, not coverage. Closing them would make each
saver replay its members' `-p` selections, and for `macos-package` it would put a
debug closure into the release bucket, which the profile rule below forbids. The
bucket count stays eight either way, so the price would be main-only compile
time that no guard can hold. A miss costs compile time, never a wrong artifact.
Every one of these lanes except `doctests` and `upgrade` saves its own tree on
`main` today, so the gaps are what this change trades for the smaller bucket
count. The follow-up is named `bucket-members-feature-unification` and is not
filed here.

A bucket never mixes a debug lane with a release lane, a stable lane with the
nightly toolchain, or two architectures or target triples: the oldest writer
wins, and rust-cache appends the runner OS and architecture to the key, so an
arm64 job cannot read an x86_64 tree. Each bucket has exactly one designated
saver per runner OS and architecture, the only job that writes the key, and
every other member sets `save-if: false`, so two jobs never race on one key.
Which job saves is a choice of one writer, not a claim that it builds its
members' units; the gaps are under "Known gaps" above. A new job joins an
existing bucket instead:
`test_the_ci_compile_cache_stays_within_its
_eight_buckets` fails on a ninth key, a renamed bucket, a second saver of one
identity or a bucket whose membership changed,
`test_every_member_of_a_bucket_hashes_the_same_environment` fails when a member
computes a different key, `test_every_bucket_saver_builds_the_mode_and_features
_of_its_members` fails when a member lints and its saver does not, or a member
builds `--features ts` and its saver does not, and
`test_a_cache_is_never_restored_on_an_older_image_than_the_one_that_saved_it`
holds the image ordering. All four live in `scripts/tests/test_ci_tiers.py`.

**Pinned download cache.** Pinned third-party bytes come from
`.github/actions/pinned-cache` (#2202) first, with the network as the
retried fallback: mold, zig and uv through their setup actions, nextest and
`systemd-oomd` by one step each, and each locked npm tree by a restore step
before and a save step after its release check. One `actions/cache` entry
per item is keyed by the OS, the arch and that item's pins (version and
sha256; the runner image for `systemd-oomd`; the lock hash, Node major and
scripts mode of an npm tree). The save runs only on a miss and only after the
verified install; the mold, zig and uv entries hold the release archive
alone, and its sha256 is checked on a hit too. To bump a pin, change its
`env` value (`NEXTEST_VERSION`, `HACK_VERSION`, `UDEPS_VERSION`,
`MOLD_*`, `ZIG_*`) or the action's pin; the next run misses and saves the new
entry. Keep the total of the `pinned-*` entries under 1 GB: the repository
cache quota is shared with rust-cache. `scripts/tests/test_pinned_cache.py`
runs every item's miss and hit. `.github/workflows/pinned-cache-offline.yml`
proves the hits need no download host: it takes every miss-path host offline,
installs each item like its `ci.yml` site and requires each item's `hit`.
A new pinned item or a changed site goes into that workflow too (its guard in
`test_pinned_cache.py` fails otherwise). Dispatch it with
`gh workflow run pinned-cache-offline.yml` only after a main run has saved
the entries: before that, a bumped pin misses and the proof fails by design.

**Fork heads.** This applies to every dispatch, rerun and `head_ref` rule in
this repository's agent instructions. A fork head is never dispatched, never run
through a ref such as `refs/pull/<N>/head`, and its jobs are never rerun by an
agent. For an outside pull request the maintainer reviews the full diff,
workflow files included, then re-creates the change on a maintainer branch and
dispatches that branch (`tier=nightly` for the release rehearsal and the other
nightly-only jobs, `tier=main` for the rest), or relies on a later run on
`main`. The post-merge `main` run is the main tier and includes `cargo-udeps`;
the release rehearsal, the release gate and `test selection audit (G3)`
get their evidence only from the scheduled
nightly run or a `tier=nightly` dispatch of `main` or of a maintainer branch.
`scripts/release` requires that evidence on the release commit and, when it
pushes the candidate, dispatches the missing tier itself. Fork-provided workflow YAML runs only in the approved, read-only
`pull_request` run.

The automatic red-main issue reporter remains pending under #477 S3. The S4
release evidence gate is implemented: `scripts/release` requires successful
main and nightly CI evidence for the release commit before tagging. The
script dispatches those tiers when it pushes the candidate; `--no-push` checks
existing evidence only. Evidence is a run on the commit itself, or a
`workflow_dispatch` run of `ci.yml` in this repository that tested the same git
tree (#1215): every `ci.yml` run uploads a `tested-tree-<tree>` record from its
`required jobs (paths filter)` job, and `scripts/ci-evidence` accepts a dispatch
run whose head commit has the candidate's tree, whose record names that tree,
and whose required jobs and steps passed, within `tree_match_max_age_days`; the
newest dispatch run of that tree decides, pass or fail, and while it is still
running nothing matches by tree. The candidate's tree comes from the local checkout when it holds the commit (an
unpushed `--no-push` candidate), otherwise from the git commits API. Once any
run or run attempt of the tier on the commit itself has completed, the runs on
the commit decide, so a tree match never hides a failure there; pull-request, push, and
schedule runs never match by tree. The report names the run and whether it
matched by `sha` or by `tree`; a delta dispatch (`delta: true`) additionally
names the recorded source runs (one per reused job: pull request, push or
dispatch runs) whose green legs it reuses, and the union of the runs decides. A `main` push (`push` event) likewise reuses
the newest green legs of the previous same-tree runs (PR, push, tier=main
dispatch) within 24h while the workflow-level `CI_REUSE_PUSH` kill switch is
`true`; `scripts/ci-reuse` decides per job and `scripts/ci-evidence` verifies
the union by the recorded tested tree (`pull_request` sources match by their
recorded tree, push sources by the merge tree); the kill switch is read only
in a step, never in a `jobs.<id>.if` (`env` is not available there). The required jobs and steps come from
`scripts/ci-evidence.json` in the candidate commit's own tree, read from the
local checkout when it holds the commit and otherwise from the contents API,
never from the checkout that runs the script (#1243); a commit whose config
cannot be read refuses the evidence, and `--config` names a file to use
instead.

SDK workspace gates (one Bun workspace root at the repository root spans `sdk/ts/*`):

```bash
bun install --frozen-lockfile
bun run typecheck   # one command: tsc -b source graph + test and release-script checks
bun run lint
bun test
bun test sdk/ts/scripts   # SDK release pack contract
```

Stale per-branch Cargo isolation dirs: `scripts/cargo-sweep-targets --dry-run`
(preview) / `--days 30` (delete, 30-day retention; `--cron` prints the monthly
line). `target/debug`, `target/release`, nextest/doc scratch dirs, manual
`pohunek-eval` transcripts, and standard Cargo outputs (`doc`, `package`,
cross-compile triples) are kept; only entries shaped like Cargo target dirs
are deleted, and a non-target `--target-dir` refuses to run.

The real-daemon suites are opt-in locally and mandatory in CI after building
`pohunekd`, `pohunek-sessiond`, and `pohunek` (the suites run the daemon in
subprocess worker mode, which spawns `pohunek-sessiond` from beside `pohunekd`).
The Hermes plugin e2e lives in the SDK workspace
(`sdk/ts/sdk/test/hermes-plugin.e2e.test.ts`), depends on no client package, and
drives the real CLI. The daemon serves `hermes` only from the official Hermes
package, so the e2e installs the archive built from `runtime-packages/hermes`
through a throwaway signed catalog whose trust anchor it places beside a private
copy of the daemon:

```bash
cargo build -p pohunek-daemon -p pohunek-session-worker -p pohunek-cli
scripts/build-hermes-package target/hermes-e2e/hermes.tar.zst
cargo xtask hermes throwaway-catalog --package target/hermes-e2e/hermes.tar.zst \
  --output-dir target/hermes-e2e/catalog
POHUNEK_E2E=1 POHUNEK_DAEMON_BIN=/absolute/path/to/target/debug/pohunekd \
  POHUNEK_CLI_BIN=/absolute/path/to/target/debug/pohunek \
  POHUNEK_PYTHON_BIN=/usr/bin/python3 \
  POHUNEK_HERMES_PACKAGE=/absolute/path/to/target/hermes-e2e/hermes.tar.zst \
  POHUNEK_HERMES_CATALOG_DIR=/absolute/path/to/target/hermes-e2e/catalog \
  bun test sdk/ts/sdk/test/e2e.test.ts sdk/ts/sdk/test/hermes-plugin.e2e.test.ts
```

The throwaway catalog expires a day after `throwaway-catalog` writes it.

The official Pi runtime package (`runtime-packages/pi`, lock in `compat/pi/`) has
always-running tests in `crates/cli/tests/pi_package.rs` (descriptor, supported
range against the lock, manifest on real screens, existence check on Pi's real
file layout) and `#[ignore]`d tests that drive a real `pi` through the
installed package against a loopback model stub. The `pi-package` CI job
installs the locked release from npm and runs them; locally:

```bash
cargo xtask package build runtime-packages/pi --output ABS/pi.tar.zst
POHUNEK_PI_E2E=1 POHUNEK_PI_PACKAGE_ARCHIVE=ABS/pi.tar.zst \
  cargo test -p pohunek-cli --test all -- --include-ignored --test-threads 1 pi_package::
```

Moving the supported Pi range means changing the descriptor's `min`/`below`
and the lock together; the pure test fails when they differ.

The Codex runtime package source (`runtime-packages/codex`, lock and captured
screens in `compat/codex/`) has the same shape in
`crates/cli/tests/codex_package.rs`: always-running descriptor and manifest
parity with the frozen v0.34.2 goldens in `compat/codex/builtin-v0.34/`, the
supported range against the lock, and the manifest on real screens, plus
`#[ignore]`d tests that drive a real `codex`
with a loopback Responses stub and a fresh `CODEX_HOME`. The daemon-backed
tests install the built archive through a signed catalog with a throwaway key
and trust anchor, so the real-Codex tests launch through the installed package
and its version probe; the fixture kills every process it started, also when a
test fails. Run them with
`POHUNEK_CODEX_E2E=1 cargo test -p pohunek-cli --test all --
--include-ignored --test-threads 1 codex_package::`; the `codex-package` CI job installs the
locked release from npm and also runs `crates/cli/tests/codex_subagent_sequences.rs`
(`... codex_subagent_sequences::`), the capture of the subagent hook sequences against
`compat/codex/subagent-hook-sequences.json`; it fails when the `codex` on `PATH` is not the
locked release. Never point a manual run at the operator's real Codex home.

The TypeScript SDK is released as three npm-pack tarballs
(`pohunek-ts-protocol-X.Y.Z.tgz`, `pohunek-ts-sdk-X.Y.Z.tgz`,
`pohunek-ts-testkit-X.Y.Z.tgz`, each with a `.sha256`) built by
`sdk/ts/scripts/pack-release.ts` in the Release workflow's read-only `sdk-pack`
job, which needs `sdk-gate`; the single `publish` job of the Release workflow uploads them
with the rest of the verified release inventory. `bun test sdk/ts/scripts` is the pack contract: it
packs, serves the tarballs from a local HTTP server and runs a real
`bun install` of a consumer that pins them by URL against an unreachable
registry. Run it after touching an SDK package manifest, export map or file
layout. Manual pack:

```bash
SOURCE_DATE_EPOCH="$(git log -1 --format=%ct)" bun sdk/ts/scripts/pack-release.ts \
  --version 0.0.0-test --base-url http://127.0.0.1:8765/rel --out /path/to/out
```

A protocol change is not done until `cargo xtask ts check` passes; regenerate
with `cargo xtask ts generate`.

## Fast loops

Start from a fast loop, not from the full gate set; run the applicable full
gate set once, on the final revision, before declaring work done (see "Testing
policy"). A warm local timing is not CI evidence: per-shard
JUnit artifacts and `scripts/ci-timings` (which also derives job wall clock,
JUnit execution time, and sccache/rust-cache hit rates from `gh` run data) are
the measurement path behind
`docs/design/test-performance-report.md`.

The local aliases (`cargo t`, `cargo ti`, `cargo tw`) build no `--all-features`.
For these runs the flag added `pohunek-protocol/ts`, whose export tests write
the committed TypeScript bindings into the tree and format them through dprint's
parser chain on every run; they belong to `cargo xtask ts generate`. For a
narrowed `-p <crate>` run it also enabled features no dev-dependency of that
crate turned on, so each crate whose own tests need one declares a self
dev-dependency for it: `test-util` of the cli, the daemon and the session
worker, `protocol` and `agent-skill` of the knowledge crate, `libghostty` and
`fault-injection` of the ghostty bindings, `catalog` of the test support.
Without those a `-p` run is green with its feature-gated tests not compiled.
Every feature is still built by CI: `build-tests` archives the workspace with
`--all-features`, the clippy gate lints that build, and the `ts-drift` job runs
`cargo xtask ts check`.

The loop cost boundary (nextest >= 0.9.131; profiles in `.config/nextest.toml`,
shard helper requires Python >= 3.11). CI compiles the workspace test binaries
once in `build-tests` (`cargo nextest archive --workspace --all-features`) and
runs three fast matrix shards and three heavy matrix parts from that archive,
and the script-regressions job without it, independently of lint/release
jobs. The cost boundary is
`profile.fast.default-filter`; update it when adding a PTY, DB, Hermes, or other
costly fixture. The helper takes its exact complement for heavy and verifies
all discovered tests, including ignored ones, are assigned exactly once.
`cargo tw` remains unfiltered at four test processes. Archive jobs install only
`cargo-nextest` (no rust-cache; the heavy job adds a Clippy toolchain and
`cargo fetch --locked` for `xtask::dependency_policy`) and call
`python3 scripts/test-partitions --archive-file A run|check ...`, which
extracts `A` into the checkout's `target/` and lists or runs without compiling.
Tests resolve binaries and sources at run time through `pohunek-test-support`
(`CARGO_BIN_EXE_*`, `CARGO_MANIFEST_DIR`, the worker beside the test binaries),
so an archive runs from any absolute path (the CI test jobs check out into
`relocated/`); never reintroduce `env!("CARGO_BIN_EXE_*")` or
`env!("CARGO_MANIFEST_DIR")` in test code (an xtask scan test enforces it).
`archive.include` in `.config/nextest.toml` makes archive creation fail when
`pohunek-sessiond` is missing, so daemon tests never run without their worker.
`build-bins` remains a separate default-feature build for the SDK job and
`hermes-package`, because the archive's `--all-features` build enables cli's
`test-util`.

The CI workflow's PR/macOS path ownership and tier conditions are guarded by
`scripts/tests/test_ci_tiers.py`; run
`python3 -m unittest discover -s scripts/tests -p test_ci_tiers.py` when changing the workflow.
The inventory distinguishes PR-triggering inputs from inputs covered by the
post-merge main tier, so narrowing a filter cannot silently drop coverage.
Because only the nightly tier runs the release rehearsal after merge, the same
file guards the `release_rehearsal` filter: every path the rehearsal workflows
and the scripts they run read must match the filter or be named, with its
reason, in `REHEARSAL_FILTER_EXCEPTIONS`. Of `crates/xtask` the inputs are the
files the rehearsal's xtask runs can execute: the guard reads each
`cargo xtask <command> <action>` and `"$XTASK" <command> <action>`, follows its
dispatch arm in `lib.rs` and the module references from there, and requires
the filter to list exactly that closure (no other xtask file, so a change to
an xtask test or an unrelated module does not start the rehearsal).
Manual runs use `workflow_dispatch` input `tier=main|nightly`; the daily
schedule selects nightly. Pushes to `main` drain: each started main run
completes, and a newer push replaces only the pending one. PR runs are
latest-wins per pull request. S3's automatic red-main issue
reporter remains pending. The S4 release evidence gate is enforced by
`scripts/release`, which accepts only successful main and nightly evidence for
the candidate commit (a run on it, or a dispatch run of the same tree, as
described above); `--no-push` requires those runs to exist already.

Doctests and the release build: the `doctests` job runs on
every pull request. The release build (`release-build` job) runs on push to
`main`, the daily schedule, and manual dispatch, and on a pull request only
when it touches a `release` filter input in `ci.yml` (`Cargo.toml`,
`crates/**/Cargo.toml`, `Cargo.lock`, `.cargo/**`, toolchain pins, the CI and
release workflows, `scripts/release`, `packaging/**`); run the release build
locally before declaring such a change done.

Timing in tests: a test never asserts a duration against real time or uses a
sleep as synchronization. When the deadline is the behavior under test, run on
virtual time (`#[tokio::test(start_paused = true)]` or an injected clock); when
it is incidental, wait on a readiness signal with `pohunek_test_support::wait`,
bounded by `HANG_GUARD`. `crates/xtask/tests/timing_ratchet.rs` counts sleeps
and `.elapsed()` literal assertions in test code per file against
`timing_ratchet_baseline.txt`, which may only go down (lower it with the
ignored `regenerate_timing_baseline` test). Paused-time tests exempt only
tokio timers (and `.elapsed()` when the file uses `tokio::time::Instant`
alone); `thread::sleep` and `Timer::after` stay counted. An unavoidable real-time wait
carries `// timing-allowed: #<issue> <reason>` on or directly above its line.

A wall-clock budget handed to the code under test races the host like a sleep
does, and lengthening it never held (#494, #590). Three more ratchets count them,
each per file against its own baseline that may only go down:

- `crates/xtask/tests/timing_deadline_ratchet.rs` (Rust,
  `timing_deadline_baseline.txt`) counts a
  `Duration::from_{nanos,micros,millis,secs}(<literal>)` below `HANG_GUARD`, or
  an integer literal below `HANG_GUARD` in milliseconds given to a name ending
  `_ms`/`_MS`, in test code when it is the first argument of
  `tokio::time::timeout`, or the value of a struct field (in a struct literal or
  as `x.field = value`) or of a `const`/`static` whose name contains `timeout`,
  `deadline`, `grace`, `budget`, `wait`, `bound`, `stall` or `limit`. A
  budget-named `const`/`static` ending `_ms`/`_MS` also counts when its value is a string
  literal of decimal digits below `HANG_GUARD` (`const REQUEST_TIMEOUT_MS: &str =
  "200"`, a CLI argument). Zero is not counted. A `start_paused = true` test is
  exempt.
- `crates/xtask/tests/sdk_timing_ratchet.rs` (TypeScript,
  `sdk_timing_baseline.txt`) counts, in `sdk/ts/**/test/**/*.ts`, an integer
  literal below `HANG_GUARD` in milliseconds (directly or through a
  module-level `const NAME = <integer>`) that is the value of
  `requestTimeoutMs:` or `timeoutMs:`, the `ms:` of an object holding
  `kind: "delay"` (a mock-daemon delayed reply), or the second argument of
  `setTimeout`. Only the stretch of a `test`/`it` callback from
  `jest.useFakeTimers()` to the next `jest.useRealTimers()` (or the end of the
  callback) is exempt; a budget given before the call or after the restore is
  counted.
- `crates/xtask/tests/production_deadline_ratchet.rs` (Rust,
  `production_deadline_baseline.txt`) counts a *named production deadline* a
  test arms on the real clock: the registry holds the budget-named
  `Duration`/`_ms` constants of `crates/*/src` below `HANG_GUARD` (harvested,
  not listed) plus every item a `// production-deadline: #<issue> <reason>`
  comment marks — a `const`/`static` the harvest cannot see, or a carrier
  `fn` that takes a marked deadline to the ambient clock (a test that calls
  the carrier runs it); a valid marker that names no item is itself a
  failure. A finding is a registered constant in the first argument of
  `tokio::time::timeout`, in the argument of a `sleep(..)`/`sleep_until(..)`,
  on the right-hand side of a budget-named field, assignment,
  `const`/`static` or `let` binding, in the argument position of a
  budget-named parameter of a call to a same-file `fn` (the
  `capabilities.rs` probe shape; exempted by `start_paused` unless the call
  also hands that fn's clock parameter the ambient `Instant::now`, and not a
  finding at all when it hands an injected clock), or a registered carrier in
  call position —
  plus every call in test code of a test-local `fn` whose own body holds such
  a finding (chains included; the call inherits the helper's clock — only an
  all-tokio-timer helper body is virtualized by the caller's
  `start_paused`). Names and calls resolve to what the file itself defines:
  a name the file defines itself (a `const`/`static`/`fn` anywhere in it)
  shadows the cross-file registry unless that same file registers it, an
  associated `fn` counts only through its own impl block (`Fixture::new`
  never makes `Vec::new`/`Command::new` count), and a method call `.name(`
  only when the file defines or imports no other item of that name. A
  `start_paused = true` test
  item exempts tokio timers and such deadline arguments, but never a carrier
  (the real carrier runs on the std clock) and never `thread::sleep`. A test that
  only reads a constant is not a finding. A
  budget-named field, parameter or argument counts only when its own item
  arms a clock: an `Instant`, `tokio::time::timeout`/`sleep`, `sleep_until` or
  `thread::sleep` (qualified or imported bare) in the enclosing `fn`, in a
  same-file helper it calls, or in a same-file caller of it. A
  `Duration::from_*` constructor alone arms nothing, and a clock in another
  test of the file does not count. A helper that a same-file item calls counts
  when the file holds a clock token anywhere, a `Duration::from_*` constructor
  included (the #2169 shape; a file with no clock token is a known gap), and a module-level `const` alias of a registered
  constant counts once when a fn that names it is not on a paused clock. A
  config-only budget a test only serializes or validates is not a finding.
  A marker inside test code still registers the `const`/`static` it names (a
  marked test-defined budget opts itself into the registry) but never a `fn`:
  carriers are production-only. Not flagged, as known gaps filed as design
  questions on #2181 (syn/rust-analyzer resolution or an opt-in carrier
  marker): the indirect RPC reach of #2111 (`session.new` over a socket whose
  handler reaches the carrier) and the #2169 default-config reach (a deadline
  coming in through `..T::default()`, where the test file names no registered
  constant); the direct carrier calls a test makes are pre-existing calls,
  and they are flagged.
  `crates/test-support` constants are test infrastructure and never
  registered.

All three accept `// timing-allowed: #<issue> <reason>` on or directly above
the line, and a malformed marker is a failure (reported by `timing_ratchet`
for Rust, except the `production-deadline` markers, which
`production_deadline_ratchet` reports itself, including a valid marker that
names no item). Lowering a count means
removing the budget, then rewriting the baseline with the ignored
`regenerate_timing_deadline_baseline`, `regenerate_production_deadline_baseline`
or `regenerate_sdk_timing_baseline` test
(`cargo nextest run -p xtask --run-ignored only -E 'test(<name>)'`); neither
raises a count. Remove a budget instead of widening it: virtual time (add
`pohunek_test_support::time::AutoAdvanceInhibitor` when the test also awaits
real I/O), a gate or barrier the fixture holds (the mock daemon's `gate` step
holds a reply until the test releases it), or, for an incidental bound,
`HANG_GUARD`.

Quiescence in tests: an assertion reads a state that a product-provided
happens-before edge has made final, which is the checked result of the call that
caused it, an awaited event, or a quiescence barrier. Polling is for a positive
state the product will reach; a test that asserts something has *not* happened,
or that a value is final, needs a barrier. A test never discards the result of a
lifecycle call (`stop`, `remove`, `resume`, `restart`, `kill`, `shutdown`,
`retire`): it checks it, and a stop leaves its terminal acknowledgement to a
background transaction that `SessionRegistry::settle_transactions` waits for. A
test that opens a second registry over the same store or workers calls
`SessionRegistry::shutdown` on the first one before it does, instead of holding
`persist_lock` or waiting for the registry to drop; after `shutdown` a store
write through the old registry aborts the test process in the daemon's unit
tests (SIGABRT in nextest; integration tests under `crates/daemon/tests` get the
`registry_shut_down` error instead), and a write over a sealed terminal worker
journal aborts a debug worker, so a late writer fails every run instead of some.
A helper asserts `shutdown().is_quiescent()` on the report it gets.
A test that reads a live snapshot, counts events or scans, or asserts that nothing
else happened while watchers run first awaits `registry.settled(&id)`: it returns
once the session's watchers applied every input they were handed (a rescan
request, a detector chunk, a worker snapshot or loss, a delivered exit, a due retry) and
no transaction is in flight, and it parks on counters, so a paused clock does not
move. It does not see input still on its way from a worker or the OS, so the test
awaits a positive signal for such an event first (the mock inspector's
`fire_exit_watch_delivered` reports that an exit watcher received its signal).
An assertion about events selects them by predicate (the first event of the
session and kind), never by position, unless the product promises that order. A
fixed number of yields, a quiet period or polling an absence is not a barrier;
`SessionRegistry::hold_next_input` parks the next input of a watcher inside the
counted region for a forced-interleaving scenario. `crates/xtask/tests/lifecycle_result_ratchet.rs`
counts `let _ = <x>.stop|remove|resume|restart|kill|shutdown|retire(..).await;`
in test code per file against `lifecycle_result_ratchet_baseline.txt`, and
`crates/xtask/tests/detached_spawn_ratchet.rs` counts bare `tokio::spawn` in the
production code of `crates/daemon` and `crates/session-worker` against
`detached_spawn_ratchet_baseline.txt`. Both baselines may only go down (lower
them with the ignored `regenerate_lifecycle_result_baseline` and
`regenerate_detached_spawn_baseline` tests).
`crates/xtask/tests/file_size_ratchet.rs` records every Rust source file above
3,000 lines in `file_size_ratchet_baseline.txt`; a listed file may only shrink
and a new file may not cross the limit (lower the baseline with the ignored
`regenerate_file_size_baseline` test). The committed baseline cannot tell a
split from an entry that was raised by hand, so the `docs check` job runs
`cargo xtask file-size --base <the base commit>` beside the docs check on every
event: no entry may exceed the count the baseline held at the merge base, and
the hermetic test of the committed baseline runs beside it. A file that
genuinely cannot be split declares the raise with
`# raised: <path> <count> #<issue> <reason>` in the baseline, which admits
exactly that count and which the regenerating test drops once the file is
back below the entry. A discard that cannot be avoided
carries `// lifecycle-result-allowed: #<issue> <reason>` on or directly above its
line; new background work of the registry goes through its tracker
(`spawn_background`, `spawn_cooperative` or `spawn_transaction`).

Test binary layout: the integration tests of every crate are modules of one
test binary, `all` (`crates/<crate>/tests/all.rs`, with `autotests = false` and
one `[[test]]` block), so the dependency graph links once for the crate
(#1228, #2757). A new test file gets a `#[path] mod` line in `all.rs`; its
tests are named `<file>::<test>` and a run selects them with `--test all -E
'test(/^<file>::/)'` (nextest) or `--test all -- <file>::` (cargo test). A
file included with `#[path = "<file>.rs"]` keeps its own directory for `mod`
lookups, so a plain `mod support;` in it still finds `tests/support/mod.rs`. A fixture that re-runs the test binary for its
holding image declares `pohunek_test_support::hold_image!()` once, at the
aggregator's crate root, because `hold::ARGUMENTS` selects the crate-root name
`hold_image::hold`. `crates/cli/tests/release_consumer.rs`,
`release_upgrade.rs` and `session_owner_death.rs` stay test targets of their
own, because other workflows build and run those binaries directly and the
owner-death child must stay small. A test that re-runs its own binary builds
the libtest filter with
`pohunek_test_support::exact_test_filter(module_path!(), "<test>")`, which is
right in both layouts, and a fixture image that recognises itself in its own
argv compares against that same helper's name, never the bare leaf (the
consolidated layout passes `<file>::<test>`).
`crates/xtask/tests/exact_filter_guard.rs` refuses a literal `--exact` in
integration test code.

Flaky tests: `.config/nextest.toml` sets `flaky-result = "fail"` in
`profile.default`, so every profile inherits it. Only `heavy`
retries (`count = 2`, fixed 1s delay): PTY, socket, and worker-process
fixtures. `ci`/`fast` never retry, because a fast test that fails
intermittently is a bug; `package` (the runtime package jobs' real-upstream
tests) never retries either, because a failure there is a behavior change of
the locked release or a bug. A test that passes only on a retry is reported as
`FLKY-FL` in the log and stays a `<failure>` in `junit.xml`, and the run still
fails. Retries only tell "fails every time" apart from "fails sometimes". Each
CI test job runs `scripts/junit-flaky-summary` with `if: always()`, which lists
flaky and failed tests in the job summary. A FLAKY result means opening a bug issue with
the root cause (one issue per test, reused for later occurrences; see
[the LOW and flaky triage](../../docs/triage-low-and-flaky.md)). A per-test `flaky-result = "pass"` override is allowed only
with a linked issue and a reason in a comment next to it.

Reproducing a timing failure: `scripts/stress-run` is the only sanctioned way
to put a test under CPU contention. It pins the command and a self-terminating
load to 4 CPUs (CI's Linux runner width), enforces a mandatory `--deadline`,
and leaves no load behind even when it is killed. Build first
(`cargo nextest run ... --no-run`), then wrap only the run:
`scripts/stress-run --deadline 45m -- cargo nextest run ... --stress-count N`.
Never start a detached load or test process (`nohup`, a trailing `&`, `setsid`,
`disown`) and never load every host CPU; a process you started is yours to stop
before you finish. Before push, `scripts/stress-changed-tests` stress-runs the
tests a diff adds or changes in the heavy and macOS lanes (the
"Stress the changed tests" step of the gates skill); a failure there is a FLAKY
result, never retried to green. Add `--slow-runner` when a changed test in a
heavy or macOS-lane package persists state, or when any test was reported flaky
only on the macOS runner: the run is pinned to 3 CPUs and every
`fsync`/`fdatasync` is delayed by 8.3 ms, while the tests listed in
`scripts/stress-slow-runner-untraced.json` run pinned but untraced and are
reported as `NOT SLOWED <binary_id> <name>` (traced ones as `SLOWED <binary_id>
<name>`). Each of the two slow-runner runs gets the full
`--deadline`, so wall time can reach twice the deadline.

Hermetic tests: a test owns its fixtures and never touches host state.
Directories come from `pohunek_test_support::tempdir()` or
`pohunek_test_support::env::TestEnv` (private root, cwd, HOME/XDG/TMPDIR, scrubbed
child environment), never from `std::env::temp_dir()`, a host `/tmp` path or the
`tempfile` constructors, and a socket stays bound instead of "bind port 0, drop,
reuse the number". A test never calls `std::env::set_var`/`remove_var`: it passes the
value to the code under test, or, where reading the process environment is the
subject, changes it through `pohunek_test_support::process_env::ProcessEnv` (one
binary-wide lock, restored on drop and on unwind; tests that only read
environment-derived values hold `ProcessEnv::lock()` too, and a command that must not
see another test's `PATH` is built with `process_env::command`). A test never calls
`std::env::set_current_dir` either: the working directory is inherited by every child
spawned without `current_dir`, and a scenario's processes are told apart by it. A test
of its own process that must move it uses
`pohunek_test_support::process_env::set_current_dir`, and `ScopeReaper::new` panics when
the process working directory lies inside the scope. Every `git` in Rust test code is built with
`pohunek_test_support::git::command()` (or `TestEnv::git_command()`): no global or
system Git configuration, a `HOME` no account owns (a `TestEnv` keeps its private one), a
fixed identity, no prompt; only a scenario whose subject is how `git` reacts to settings it
puts in place uses `git::command_with_inherited_environment()`. A test that installs a
native hook in a repository that product `git` then runs in calls
`pohunek_test_support::git::pin_hooks`, because product `git` inherits the developer's
Git files and a global `core.hooksPath` would replace the repository's hooks. Every Python
test module that runs `git` imports `hermetic_git` (`scripts/tests/hermetic_git.py`)
before its first statement that is not an import (enforced by
`scripts/tests/test_hermetic_git.py`), which isolates the whole test process from the
developer's Git files and gives it a private `HOME` (`CARGO_HOME` and `RUSTUP_HOME` keep the
real toolchain); script tests run with
`python3 -m unittest discover -s scripts/tests`, which puts the helper on the import path. The hermetic scan does not check the Rust
rule; review does.

No test leaves a session worker running. A real daemon starts each
`pohunek-sessiond` in its own process group and lets it outlive the daemon, and a
stopped session keeps its worker until `session.remove`, so a test that kills the
daemon child must remove every session it created first. `TestEnv` carries a
`pohunek_test_support::workers::WorkerGuard` for its root; a test that builds its
own root (for example `tempdir_with_prefix`) wraps it with `WorkerGuard::watch`,
declared after the root so it drops first. On drop, on success and on unwind, the
guard terminates every worker whose `--daemon-socket-path` is below the root and
fails the test that left it. A worker that is a direct child of the test process
(an in-process daemon's) is terminated with its workload too, without failing the
test: a test that fails or times out before it stops its sessions must not leave
the worker and its agent running after the process exits. The worker's argv is the only marker it carries (the
launcher clears its environment), so the match is by root path and never touches
workers of the host or of another run. `scripts/test-partitions run` adds a run-level
check on Linux: the run gets a private `TMPDIR` base (at most 9 bytes, the budget of the
deepest nested test root; derived next to `RUN_BASE_MAX_LENGTH`), and any worker below
it after nextest exits, or after the run is cancelled, is terminated and fails the run.
Both checks read the process table from `/proc` (never through `PATH`), kill the
worker's workload (descendants and the sessions they lead, which outlive a terminated
worker) before the worker, and signal each process only after re-verifying its start time. Plain `cargo nextest run` relies on
the guards alone.
A fixture that stops its daemon with `SIGTERM` calls `WorkerGuard::wait_for_exit` (bounded by `HANG_GUARD`) after the
daemon's exit and before the guard drops, because the daemon signals its workers as it exits and the kernel may still be
tearing them down; a worker still listed after the wait fails the test as before.
The daemon crate's fixtures end every other process a failing fixture started the same
way: its `ScopedDir` and thread-scoped roots and the supervised-lifecycle `Installation`
carry a `ScopeReaper` (`procwatch::scoped_host`) that, on drop and on unwind, kills every
same-user process whose working directory is at or below the root, read through the
`pohunek_platform` `HostInspector` (libproc on macOS, `/proc` on Linux); the `Installation`
reaper spares `pohunek-sessiond` so its `WorkerGuard` still fails the test that leaks a
worker, and a reaper never panics, because it can drop at thread exit. A test that starts
the real `pohunekd` for a session removal opts into the daemon's test-host process view
through `pohunek_test_support::spawned_daemon::use_test_host_view`, so a non-dumpable
fixture process of another test cannot refuse its removal; the view is a `test-util`
switch the release daemon does not compile, and a scenario whose subject is an
unreadable-marker decision must not set it. The shared CLI daemon harnesses
(`support/background_host.rs`, `plugin_catalog_install.rs`) set it and assert the daemon's
`daemon.test_host_view` log line at startup. A test that itself starts a long-lived
non-dumpable holder (`spawned_daemon_isolation`) joins the `unreadable-holders` group and
takes the host lock exclusively (`HostLock::acquire`). A registry that sweeps the real
process table (`SessionRegistry::new_production`, so also a spawned `pohunekd` without the
test-host view) takes the same lock shared for its process lifetime, on a background thread
so readiness does not wait for it; only a read of process ownership markers waits, so a
daemon is ready beside a holder but a restart over an ended journaled worker, which reads
markers before the control socket is bound, waits for it. Consumers run beside each other
and never beside a holder; a scenario that restarts over such a worker belongs in the
`unreadable-holders` group. A test that holds the lock and spawns a daemon calls
`spawned_daemon::daemon_under_held_host_lock*` on the command (`host_lock_readiness`
leaves it off on purpose to prove readiness behind a holder).
`crates/xtask/tests/host_lock_guard.rs` fails a producer without the exclusive lock, a
holder-spawning test without that call, and a `new_production` that does not take
`production_host` (whose view must begin the shared lock and wait for it in
`ownership_markers`); it
does not cover a direct `HostInspector` sweep or the in-process worker's own sweep. A fixture process
whose ownership markers the product must read runs the test binary as the holding image
(`pohunek_test_support::hold`, declared with `hold_image!`; it returns at once under a
plain `--ignored` run) instead of a platform binary, because macOS 27 withholds the
environment of `/bin/sh`, `/bin/cat` and `/bin/sleep`.
The same holds for any fixture process that must run under another program's name
(`hold::link_as`, `hold::install_at`): a copy or link of a coreutils binary under a new name
breaks on a multicall userland (uutils on ubuntu-26.04), which picks the applet from `argv[0]`
and exits "unknown program".
A copy of a shell image used as a fixture interpreter goes through
`pohunek_test_support::fs::copy_shell_image`, because macOS 27 kills a copy of a platform binary on
launch; the helper re-signs the copy ad hoc only when the kernel killed it.
`crates/xtask/tests/hermetic_scan.rs` enforces all of this in test code with no
baseline. A case where the host state is the subject carries
`// hermetic-allowed: #<issue> <reason>` on or directly above its line; the
environment-mutation rule (`set_var`, `remove_var`, `set_current_dir`) takes no marker,
because `ProcessEnv` and `process_env::set_current_dir` are the sanctioned mechanisms.

Rust:

```bash
cargo t                                       # default inner loop: cost-filtered fast tests
scripts/affected                              # CPU-saving loop: fast tests of changed crates + dependents
scripts/affected --print                      # per-file reasons and the command; runs nothing
cargo xtask package affected --json          # official runtime packages a change selects (CI package jobs)
cargo t -p pohunek-daemon                     # fast tests in one crate (alias takes -p)
cargo nextest run --profile local -p pohunek-cli some_test_name  # one test
cargo clippy -p pohunek-daemon --all-targets  # lint one crate
python3 scripts/test-partitions run cli       # exact CI shard: core/daemon/cli/heavy
python3 scripts/test-partitions run heavy --part 1/3  # one heavy part: the only K/N form CI runs
python3 scripts/test-partitions check         # exhaustive, disjoint nextest inventory check
python3 scripts/test-partitions check --parts 3  # plus the heavy part union, as heavy part 1 proves it in CI
python3 scripts/test-partitions --archive-file nextest-archive.tar.zst run heavy --part 1/3  # CI mode: no compile, one leg
python3 scripts/test-partitions --archive-file A check-macos   # 14-package macOS set: exact lane/tier/bucket partition
python3 scripts/test-partitions --archive-file A check-macos --scope lane  # PR lane archive: its 9 packages only
python3 scripts/test-partitions --archive-file A run-macos     # PR macOS lane: 9 packages, profile macos
python3 scripts/test-partitions --archive-file A run-macos-tier  # main/nightly macOS tier: client, netbird, overlay-tailscale, package, xtask
python3 scripts/test-partitions --archive-file A audit-sparse --selector target/debug/xtask --report-dir R  # nightly G3: each package from its own sparse tree
```

`scripts/affected [--base REF] [--print] [-- NEXTEST_ARGS]` is the CPU-saving
alternative to `cargo t`. It compiles no classifier, and it is not a cargo
alias because a cargo alias cannot run a program. `cargo xtask affected` links
`pohunek-cli`, so running it rebuilt cli, the daemon chain and xtask itself
whenever the previous build had unified their features differently — which
`cargo t` (the whole workspace) always does. The reviewed
classification stays in `cargo xtask affected`, and it is still the selector
CI uses (`cargo xtask affected ci`) and the one the read guard checks.
It diffs against the merge base with `origin/main` (else `main`, else it
fails; `--base` overrides) and adds staged, unstaged, and untracked files.
Each file selects the package whose directory contains it, plus `xtask`, whose
repository ratchet and guard tests scan `crates/`; a manifest or the lockfile
selects every test (the dependency diff decides there); the reviewed non-Rust
allowlist (`docs/` prose, `changelog.d/`, `.github/`, `.agents/`, `assets/`,
the SDK, root prose) selects nothing; and the reviewed paths that map to
members although no package directory holds them (the knowledge bundle, the
public API reference, the SDK fixtures, the CI value checks, the script suite,
the official package and compatibility trees) are listed in
`OUT_OF_PACKAGE_RULES`. Any other path runs everything, the same fail-safe
escalation as `cargo xtask affected`. The selected packages are closed over
their reverse dependencies (a dev-dependency counts for one hop) and it runs
`cargo nextest run --profile fast -p <package>...`, so cargo builds those
packages' test binaries instead of the whole workspace; the four packages
whose binaries the fixtures spawn (`pohunek`, `pohunekd`, `pohunek-sessiond`,
`pohunek-test-reaper`) are always in that set. A narrowed build unifies
features over the selected packages only, so alternating it with a
whole-workspace run can recompile a dependency whose features differ; `cargo t`
is the loop that shares its build with the gates.
The script may select more than the reviewed rules, never less: the xtask unit
test `the_script_selects_a_superset_of_the_reviewed_rules` compares both over
every tracked path, so a new rule the script does not know fails there instead
of silently dropping tests from the loop. Its own unit tests are
`scripts/tests/test_affected.py`.
`cargo xtask affected guard` checks that every repository path the test code
reads through `pohunek_test_support::workspace_root()` or `manifest_dir()`
selects that test; a test that uses the repository root itself declares the
paths it reads, per test in `TEST_SCANS` or per file in `SCANS`
(`crates/xtask/src/affected/guard.rs`), and each declared path must select it
too. `cargo xtask affected ci --base REV --out DIR` writes the
selection for a pull request's CI jobs. Only a reviewed allowlist in `crates/xtask/src/affected/mod.rs` (other paths:
`sdk/ts/`, the root Bun workspace files, `docs/`, `changelog.d/`, `.github/` (except `.github/scripts/`, which selects the xtask scenario that checks the CI test jobs' scripts exist), `.claude/`, `.agents/`, `assets/`, root `*.md`,
`LICENSE`, `bacon.toml`) selects no Rust tests; when nothing else changed it
exits 0 without running nextest and names the follow-up checks (`cargo xtask
docs check`, the `scripts/` unittests, the Bun gates). It narrows only which
tests run and never replaces the full gate set.

New worktree: `scripts/worktree-new <slug> [<base-ref>]` creates
`pohunek-worktrees/<slug>` beside the primary checkout, whichever checkout
it runs from (the primary checkout is the parent of `git rev-parse
--path-format=absolute --git-common-dir`), prints that absolute path, puts it
on `zajca/<slug>` (base: `origin/main` after a fetch), and seeds its own
`target/debug` caches from the main checkout with `cp --reflink=always`, so the first build recompiles only the workspace
crates that differ, not every registry dependency. It needs the main
checkout's `target/` and the worktree on one reflink-capable filesystem
(btrfs/XFS; never `/tmp`), fails closed otherwise, while a Cargo build holds
the main checkout's lock, while another `worktree-new` run is in progress, or
when any entry of the seeded source trees is a symlink, and never falls back to
a full copy; `--no-seed` accepts a cold build. It builds the worktree at a
temporary sibling path on a temporary branch, both named with a random token,
then `git worktree move`s it into place and renames the branch last, so a
failed run rolls back only what it provably created and never touches work
another process made under the final names. If only that last rename fails,
the finished worktree is kept on its temporary branch and both are reported.
The seed helps in proportion to how recently the main checkout was built at a
similar `Cargo.lock`, so a stale seed is skipped automatically: when the base's `Cargo.lock`
differs from the main checkout's (an explicit `<base-ref>` can carry another
dependency set), or the last `Cargo.lock` change landed on the base's mainline
after the newest mtime of the seed's `.fingerprint` and `deps` dirs, a seeded
first build would rebuild the changed dependencies anyway, so the script seeds nothing and prints `not seeded
(stale seed ...)` with the reason. `--force-seed` seeds anyway (mutually
exclusive with `--no-seed`), and a staleness signal that cannot be read keeps
the seed. Refreshing the main checkout's `target/` is a plain `cargo build
--workspace --all-targets --all-features` there.

SDK TypeScript (run from the repository root):

```bash
bun test sdk/ts/sdk/test/e2e.test.ts                 # one test file
bun test -t "notifications"                          # only tests matching the name pattern
bun test sdk/ts/sdk/test/config.test.ts -t "one case" # file plus name pattern
cd sdk/ts/sdk && bun run typecheck                   # one package's tsc -b graph
```

Rust toolchain pin: `rust-toolchain.toml` pins the exact stable release
(`channel`, with `clippy` and `rustfmt`) that every CI job installs through
`.github/actions/setup-rust` and that local runs use. The MSRV
(`rust-version = "1.96"` in `Cargo.toml`) stays the declared floor; nothing
builds at it in CI. Local runs follow the pin only through the rustup proxies:
put `$CARGO_HOME/bin` (default `~/.cargo/bin`) first on PATH and run `rustup
toolchain install` once in the repository root (with no argument it installs
the toolchain `rust-toolchain.toml` names). A distribution `cargo`/`rustc`
earlier on PATH (`/usr/bin`) ignores the file. `RUSTUP_TOOLCHAIN` and `rustup
override` win over it. Inside the repository a missing pinned toolchain is
auto-installed by the proxies and by most `rustup` subcommands; set
`RUSTUP_AUTO_INSTALL=0` to prevent that. The one other toolchain is the dated
nightly of the `cargo-udeps` job: its `toolchain: nightly-YYYY-MM-DD` input in
`.github/workflows/ci.yml` is the only place a dated nightly is named.
`scripts/check-rust-toolchain-pin` rejects a floating channel (`stable`, an
undated `nightly`, a non-exact `channel`) and any direct
`dtolnay/rust-toolchain` use outside the composite action.

Bumping the pin is one pull request per bump:

```bash
scripts/bump-rust-toolchain --stable X.Y.Z           # rewrites rust-toolchain.toml
scripts/bump-rust-toolchain --nightly YYYY-MM-DD     # rewrites every dated nightly input in the workflows
```

Either flag or both; it validates the formats, rewrites only the pins,
reports a second identical run as no change, prints the follow-up commands,
and never installs anything. In the same PR, install the new toolchain, fix
every new clippy lint and `cargo fmt` change it brings, run the gate set, and
make sure `scripts/check-rust-toolchain-pin` passes. Pull-request CI does not
run the `cargo-udeps` job, so a nightly bump is verified before merge by a
manual nightly-tier run of the maintainer's bump branch
(`gh workflow run ci.yml --ref <branch> -f tier=nightly`; never a fork head,
see Fork heads above).

Local toolchain: `scripts/dev-bootstrap` checks the tools these loops need
against their minimum versions and prints the exact install command for each
missing or too-old one. `rustc` (the workspace `rust-version`), `cargo-nextest` (minimum from `.config/nextest.toml`),
`python3` >= 3.11, and the Hermes test interpreter (`POHUNEK_PYTHON_BIN` or the
`test_python.rs` candidates: Python >= 3.10 with `yaml` that passes the runtime
file policy; the `pohunek-cli` Hermes tests fail without it, and the printed
fix mirrors the uv step of the `hermes-test-python` composite action CI calls,
whose pins it reads; unreadable pins fail that row with `config-error` and
nothing else) are required; `bacon`, `hyperfine`
(`scripts/measure-dev-loop`), and `mold` (CI linker only; checked on Linux only) fail only with
`--strict`. The `rustc-pin` row compares the active `rustc` (first on PATH)
with the `rust-toolchain.toml` pin and prints the PATH and `rustup toolchain
install` fix on a mismatch. A mismatch fails only with `--strict`: the
workspace builds and tests on any `rustc` at or above the MSRV, a mismatch
changes only what clippy and rustfmt report (CI enforces both on the pin), and
a distribution `rustc` without rustup cannot follow the pin. The row checks
`rustc` only; a local clippy or fmt result is gate evidence when the rustup
proxies are first on PATH, because only then do `clippy` and `rustfmt` come
from the pinned toolchain too. A missing or
malformed `rust-toolchain.toml` is a configuration error (exit 2). Version
commands run in the repository root with `RUSTUP_AUTO_INSTALL=0`, so when the
rustup proxies are first and the pinned toolchain is not installed yet (right
after a bump), the `rustc` and `cargo-nextest` rows report
`toolchain-not-installed` with `rustup toolchain install` (in the repository
root) as the fix, and the pin row is not compared. That fails the run without
`--strict`: until the toolchain exists, every `cargo`/`rustc` call in the
repository fails or downloads it first. It never
installs anything and never changes host configuration; run the printed fixes
yourself.

Those rows are the `rust` contribution path, the default. `--path NAME`
(repeatable) selects others: `docs` (a documentation, skill or knowledge-source
change: `rustc` and its pin row, the toolchain `cargo xtask docs check` builds
with; no nextest, no Hermes interpreter), `sdk` (`bun` at or above the `.bun-version` pin,
which must agree with `packageManager` in `package.json`, plus a `bun-pin` row
that, like `rustc-pin`, fails only with `--strict`; the fix is the official
installer for the pin), `scripts` (`python3`; optional `shellcheck` and, on
Linux, `dash`, checked by presence only because it has no version flag),
`macos-lint` (the `aarch64-apple-darwin` rustup target and `zig` for
`scripts/darwin-check`; `not-applicable` on macOS, which lints natively),
and `native` (on Linux a systemd user manager in `running` or
`degraded` state, whose row names the per-command `POHUNEK_SYSTEMD_E2E=1`
opt-in the suites run with; on macOS the launchd `gui/<uid>` domain; a suite
the host cannot run is `unavailable`, or `ci-only` with the CI job that runs
it, and never `ok`). A tool shared by two paths is
reported once, under the first selected path. Each path also names its
checks, which the script lists and never runs: `focused` commands for the
inner loop (docs `cargo xtask docs check`; rust `cargo xtask affected` and `cargo t -p <crate>`; sdk the Bun
gates; scripts the `scripts/tests` unittests; macos-lint
`scripts/darwin-check`; native the binary build, then the six real-systemd suites on
Linux, or the `pohunek-platform`, `pohunek-daemon` and `pohunek-cli` tests
that drive launchd on macOS), a `final` pointer to the gate set in
`.agents/skills/gates/SKILL.md` and this guide (never a copy), and `ci-only`
CI jobs whose run is evidence those focused checks do not produce (the other
OS's native suites stay a `ci-only` row). The report prints them under each
path's rows only with an explicit `--path`; the default invocation prints the
rows alone. `--json` prints one document on
stdout (`schema` `pohunek.dev-bootstrap`, `version` 1, `paths`, `strict`, `os`,
`rows` with `path`/`name`/`category`/`status`/`version`/`minimum`/`location`/
`detail`/`fix`, `checks` with `path`/`kind`/`command`/`note` (`command` is null
except for a `focused` check; `[]` in an error document), `failing`, `result`
`ready`/`not-ready`/`error`; keys and new enumerated values (statuses,
categories, check kinds, error codes) are only added within a version, a
consumer treats an unknown value as not ok, and a removed or renamed key
bumps the version); the status
codes and the `unsupported-path` / `config-error` / `internal-error` error
codes are stable and listed in the script's docstring; every outcome, an
unexpected exception included, prints exactly one document. Exit status: 0
ready, 1 not ready, 2 for an unknown `--path`, a configuration error, or an
internal error under `--json` (without `--json`, the script's exit-2 messages
go to stdout).

```bash
scripts/dev-bootstrap                          # rust path; non-zero if a required tool fails
scripts/dev-bootstrap --strict                 # optional tools and a pin mismatch fail the run too
scripts/dev-bootstrap --path docs              # documentation-only change
scripts/dev-bootstrap --path rust --path sdk   # several contribution paths
scripts/dev-bootstrap --json --path native     # machine-readable report on stdout
```

Watcher (`bacon.toml` at the repo root; optional tool, no gate depends on it —
install with `cargo install --locked bacon`). Inside bacon, `e` switches to
`check`, `n`/`t` to `nextest-fast`, `a` to `affected`, and `c` to `clippy-fast`:

```bash
bacon                      # default job `nextest-fast`: profile-fast nextest loop
bacon check                # `cargo check` over all targets and features only
bacon clippy-fast          # CI lint command
bacon affected             # `cargo xtask affected` on every save
bacon nextest-fast -- -p pohunek-daemon    # narrow the loop to one crate
```

Full debuginfo: the `dev`/`test` profiles emit line tables only for workspace
crates and no debuginfo for dependencies (root `Cargo.toml`), which keeps
file:line panic and `RUST_BACKTRACE` frames but not the variables and types a
step debugger needs. Opt in per invocation; the dependency override in
`[profile.dev.package."*"]` outranks `CARGO_PROFILE_DEV_DEBUG`, and Cargo has
no environment variable for a `"*"` package override, so dependencies need
`--config`. The opt-in compiles separate artifacts, so its first build is cold:

```bash
CARGO_PROFILE_DEV_DEBUG=true cargo build -p pohunek-daemon      # workspace crates only
cargo build -p pohunek-daemon --config 'profile.dev.debug=true' \
    --config 'profile.dev.package."*".debug=true'               # dependencies too
```

Optimized test dependencies: the root `Cargo.toml` compiles `regex-automata`,
`curve25519-dalek`, `ed25519-dalek`, `sha2` and `vt100` at `opt-level = 3` in the
`dev`/`test` profile, one `[profile.dev.package.<crate>]` block each; dependency
debuginfo stays off through `"*"`. The hot loops of the slowest fast tests run
inside these crates (lazy-DFA determinization for every pi detector case,
ed25519 and SHA-256 on every signed relay append, `vt100` parsing for the
~3500-screen Pi hostile-text sweeps: about 12 s at `opt-level = 3`, about 32 s at 0), and at `opt-level = 0` they
dominate fast-loop time. Add a crate only when a profile of a slow test (for
example `valgrind --tool=callgrind` on its test binary) puts most of the time in
that dependency's own functions. Generic code is instantiated in the calling
crate and keeps that crate's opt-level, so the override does not reach it. Each
entry costs one optimized compile of the crate per cold build. Measure the fast
loop and `scripts/measure-dev-loop` before and after the addition.

Reproduce CI timing evidence from `gh` run data. Every fetch accumulates into
the snapshot `target/ci-timings/ci-runs.json`; passing that file as `--input`
re-measures from it with no network calls, while the plain commands always
query `gh` first. A measurement covers exactly the runs its own query named,
so a fuller snapshot never widens it. `--limit` applies per window, and a
window that fills it is reported as possibly truncated -- raise it until the
run count stops growing:

```bash
scripts/ci-timings runs --limit 60 --window 2026-09-14..2026-09-16 \
    --event pull_request --conclusion success      # fetch + snapshot + per-run table
scripts/ci-timings compare --baseline 2026-09-14..2026-09-16 \
    --current 2026-09-20..2026-09-21 --event pull_request --conclusion success
scripts/ci-timings compare --input target/ci-timings/ci-runs.json \
    --baseline 2026-09-14..2026-09-16 --current 2026-09-20..2026-09-21 \
    --event pull_request --conclusion success      # same tables, no network
scripts/ci-timings junit --label "tests (fast)" --run RUN_ID core.xml daemon.xml cli.xml
                                  # the merged fast job runs every shard in one
                                  # step: pass the artifact's report per shard
                                  # (or: --job-seconds N to supply the job wall
                                  # by hand; --job NAME picks the paired CI job)
scripts/ci-timings cache --run RUN_ID             # rust-cache restores per job, plus sccache
                                  # JSON where a job runs sccache (release.yml)
scripts/ci-timings tiers --window 2026-10-15T06:39Z..2026-10-16T13:42Z \
    --limit 500 --json            # per trigger tier: completion, wall clock,
                                  # jobs and macOS jobs per run, job queue
```

Record the local baseline before and after a change to the dev loop, and
reproduce CI timing evidence beside it -- this is the before/after
procedure for the dev-workflow performance project
([#163](https://github.com/zajca/pohunek/issues/163)). The local tool
measures cold/warm/incremental build + test cases into a dedicated target
dir and records metadata, sizes, and stripped environment variables in
`baseline.json`; `ci-timings` reports per-run and per-job wall clock, per-step
medians, and runner minutes from the same run data:

```bash
python3 scripts/measure-dev-loop run --dry-run    # print the exact commands, run nothing
python3 scripts/measure-dev-loop run              # cold, warm, incremental, size
python3 scripts/measure-dev-loop report target/measure-dev-loop-results/<ts>/baseline.json
python3 scripts/measure-dev-loop compare BEFORE.json AFTER.json
scripts/ci-timings runs --limit 3 --branch main --event push   # per-run + runner minutes
scripts/ci-timings steps --input target/ci-timings/ci-runs.json
scripts/ci-timings compare --baseline 2026-09-14..2026-09-16 \
    --current 2026-09-20..2026-09-21 --event pull_request
```

The real measurements are not part of any test or gate; run them
deliberately, one at a time, and keep the emitted `baseline.json` files
in the issue's evidence.

Hermes M3 supports the local interactive Hermes Agent runtime in the range its
package declares (`[0.20.0, 1.0.0)`), verified on the pinned `0.20.0`, and its
explicit profile-owned Pohunek operator plugin. The stable
model-free compatibility gate (`cargo xtask hermes compatibility
--bin-dir ABS --package ARCHIVE`, with the binary directory holding `pohunek`,
`pohunekd`, and `pohunek-sessiond`) exercises the pinned CLI and plugin surface:
list/enable/disable, supported tool/skill/hook registration, profile/home target
resolution, and Hermes integration install/status/doctor/uninstall. It installs
the Hermes runtime package `ARCHIVE` (built from `runtime-packages/hermes` by
`scripts/build-hermes-package`)
through the copied daemon with a throwaway signed catalog, and fails unless
every installed-state lifecycle result reports that package's digest as its
provenance (`source=embedded` fails). It must use
an isolated profile and must never start a model turn, access an operator profile
or `state.db`, read credentials, or download a runtime. A missing pinned
executable is a failure, never a green skip. Release-archive verification uses
`packaging/smoke-hermes-plugin-release` from the daemon archive with an
explicitly supplied preinstalled pinned executable, the package archive, and a
catalog and anchor that authorize it; it proves the extracted daemon installs
the package and the CLI installs the plugin and generated skill from it without
a source-tree asset path. Hermes PTY goldens are refreshed
explicitly and are never regenerated by CI. The compatibility gate is expected
to fail while any checked-in golden remains `pending`; do not report that gate
green until all required captures or a legitimate alternate-TUI `unsupported`
diagnosis are committed. The executable path must be absolute.
Refresh the evidence with the real pinned Hermes process and PTY against the
repository-owned deterministic model mock:

```bash
cargo xtask hermes refresh-goldens --hermes-bin ABS
```

The mock model endpoint binds only to IPv4 loopback.
It requires no provider credentials and incurs no provider cost. Each of the six
model-bearing classic scenarios starts a new Hermes process and must issue this
exact localhost sequence: five ordered detection GETs to `/api/v1/models`,
`/api/tags`, `/v1/props`, `/props`, and `/version`, each receiving a
deterministic HTTP 404; then exactly one `POST /v1/chat/completions`. Discovery
is not cached across those processes. The isolated config statically pins
`pohunek-compat-v1`, `context_length: 64000`, and `discover_models: false`, so
Hermes does not request `/v1/models` and the mock does not permit that path.
Each isolated home is seeded with a fresh nonempty `models_dev_cache.json`, so
Hermes satisfies that remote metadata lookup locally. Harness-owned proxy
variables route any other HTTP(S) attempt to the loopback mock, which rejects
proxy `CONNECT` and absolute-form external requests fail closed; this remains
an application-level defense, not OS-level network containment. Model-response
evidence follows the pinned streaming response frame as ordered rounded header,
exact content, and rounded footer events across prompt-toolkit redraws.
The `prompt-ready` and `exit` classic scenarios issue no model API requests.
The mock also checks the POST model identifier and last user prompt, plus the
terminal tool for terminal scenarios.
The refresh uses isolated temporary `HOME`, `HERMES_HOME`, XDG, and Python
locations, bounded semantic state waits, and process-group cleanup. Never point
it at or copy from the operator's real Hermes home, and review every refreshed
fixture before committing it.

Extra CI jobs (run if your change touches deps/features): `cargo audit`,
`cargo hack --feature-powerset --workspace clippy --all-targets`,
`cargo shear --locked --deny-warnings` (stable, seconds; the unused-dependency
gate on every PR), and
optionally `cargo +nightly-YYYY-MM-DD udeps --workspace --all-targets
--all-features` on the pinned dated nightly (the date is the `toolchain:` input
of the `cargo-udeps` job in `.github/workflows/ci.yml`; install it with `rustup
toolchain install nightly-YYYY-MM-DD`)
(CI runs it only on `main`, the nightly sweep and manual dispatch, as the
backstop for a dependency referenced only in code compiled out for the host).
Suppress a verified `cargo shear` false positive with
`[package.metadata.cargo-shear] ignored = ["<crate>"]` and a reason comment.
Note `knowledge` gates its protocol bridge behind a `protocol`
feature — `--all-features` only covers the everything-on case.

## Testing policy

Every test is an **integration scenario** or an **E2E scenario** — in the Rust and
TypeScript workspaces, the Python script tests, and each suite, with no unit-test
tier: writing a new unit test is prohibited. This project rule takes precedence over host-level instructions that ask for
tests for all new code; the durability, security, compatibility, timing,
flaky, and hermetic obligations in this guide still apply.

- **Integration** drives two or more production components through a boundary they
  already expose to callers — the CLI against a daemon API, a public RPC exercising
  the registry, store, and reconciliation behind it, or the SDK client against the
  testkit fixture daemon and loopback relay — with hermetic dependencies where
  possible. A scenario pinning one function, helper, or module in isolation through
  an in-process seam is a unit test, whatever its file.
- **E2E** starts the actual binaries (`pohunekd`, `pohunek-sessiond`, `pohunek`) or
  drives the released artifacts (the runtime packages driving the pinned real agents)
  over real infrastructure (real PTYs, real supervisor, disposable PostgreSQL),
  asserting what an operator observes. The product is always real; only a
  product-external service (a loopback model stub) may be stubbed, and a product
  stand-in (testkit fixture daemon, loopback relay) makes it integration.
- **Expected results are independent of the code under test:** from a
  specification, an independent fixture, a published recording, or a demonstrated
  regression — never regenerated from the change under test.
- **Always keep integration/E2E evidence for** recovery and concurrency, data
  migration and persisted-schema guards, protocol compatibility (the N/N-1 window),
  authorization, hostile input, secret redaction, filesystem and process ownership,
  and native platform lifecycle; scenario size alone never justifies keeping or
  deleting a test.
- **When a change needs a scenario:** a bug or
  lifecycle/durability/concurrency/security fix gets a regression scenario that fails
  without the fix and passes with it (the `scripts/red-on-old` table in the PR body is
  that evidence) — extend an existing integration/E2E scenario
  when one fits; new observable behavior (a command, flag, protocol method/event,
  error contract) is exercised through its callers' supported boundary; a trivial
  helper change or an already-covered refactor needs no new test.
- **Removing tests.** Delete a low-value test (a repeated assertion,
  self-roundtrip, or wrapper) when no meaningful integration/E2E scenario is lost;
  never shrink the suite by ignoring, filtering, renaming, or moving tests, weakening
  assertions, dropping negative cases, or adding retries; never fold independently
  diagnosable behaviors into one giant scenario. Coverage and mutation tooling stay
  out of the process; historical plan/RFC test lists are history, not mandates.
- **Existing unit-tier tests.** Isolated component and per-helper scenarios (mostly
  inline `#[cfg(test)]`) from earlier policies still exist, running and gating until
  replaced — epic #601 removed 617 declarations with no measured speed gain and left
  the tier. Auditing them (replace at a supported boundary or delete) is the
  follow-up PR sequence on [#671](https://github.com/zajca/pohunek/issues/671); until
  then this policy governs every new and touched test.

Validation: while iterating, run the checks the change affects (`cargo t -p <crate>`,
`scripts/affected`, one test file, the relevant Bun, script, or docs check); before declaring
work done, run the applicable gate set listed above once, on the final
revision — a later fix re-runs the checks whose inputs it changed, unchanged checks
keep their evidence, and CI is the final landing evidence (a gate that cannot run
locally is CI-only, never green). To skip a repeated gate run on an unchanged
tree, wrap the canonical gate line with `scripts/gate-receipt run` as
documented in the "Receipts" section of the gates skill; a receipt is local
convenience, never CI evidence.
