---
type: SourceMap
id: assistant/source-map
title: Assistant source map
description: Existing repository paths that matter when verifying assistant behavior, client behavior, daemon behavior, project handling, and protocol contracts.
source_kind: manual
intents: [setup, project, update, debug, help]
---

# Assistant Source Map

Use this map when the knowledge bundle is not precise enough and exact current
implementation behavior must be verified against the source tree.

Current CLI and command surface:

- `crates/cli/src/lib.rs`
- `crates/cli/src/main.rs`
- `crates/cli/src/completion.rs`
- `docs/cli.md` — human CLI reference: command table and examples.
- `crates/cli/src/commands/mod.rs`
- `crates/cli/src/commands/agent_skill.rs`
- `crates/cli/src/commands/assistant/mod.rs`
- `crates/cli/src/commands/assistant/bootstrap.rs`
- `crates/cli/src/commands/doctor.rs`
- `crates/hostcheck/src/lib.rs` — shared doctor probe list (Linux) and platform dispatch.
- `crates/hostcheck/src/macos.rs` — macOS doctor checks and the bounded `launchctl` domain probe.
- `crates/hostcheck/src/executable.rs` — exec-bit-aware executable resolution.
- `crates/cli/src/commands/daemon.rs`
- `crates/cli/src/commands/service.rs` — `pohunek service install|upgrade|uninstall|status|check|lock`; after a committed upgrade it hands the report to `crates/cli/src/commands/upgrade_assistant.rs`, which installs the assistant package the plugin index lists for the new core and reports it (`assistant`, with `install.result`; `--no-assistant-package` skips it).
- `crates/cli/src/service/` — the service transactions: install journal and
  transaction lock with the holder record `pohunek service lock` publishes
  (`record.rs`), the holder token its command adopts the lock with through
  `POHUNEK_SERVICE_LOCK_TOKEN` (`inherited.rs`), versioned
  layout and GC (`layout.rs`, `usage.rs`), installer values written to
  `service.toml` (`settings.rs`), the preflight `service check` shares with
  install and upgrade (`engine.rs`, `mod.rs`), and the stable `--json` shapes
  (`report.rs`).
- `crates/cli/src/commands/attach.rs`
- `crates/cli/src/commands/health.rs`
- `crates/cli/src/commands/session.rs`
- `crates/cli/src/commands/session_recover.rs` — `session lost` and `session recover`:
  the selectors, the preflight-driven plan, the sequential resume loop and the
  exit status.
- `crates/cli/src/commands/project.rs`
- `crates/cli/src/commands/notifications.rs`
- `crates/cli/src/commands/host_fanout.rs`
- `crates/cli/src/commands/discovery_cache.rs`
- `crates/cli/src/commands/setup.rs`
- `crates/cli/src/commands/setup_host.rs`
- `crates/cli/src/commands/setup_assistant.rs`
- `crates/cli/src/commands/upgrade_assistant.rs` — the assistant package step of
  `pohunek service upgrade`: gate, owner hold, the one listed-digest decision
  of `setup_assistant.rs` (`decide`), install through its index path, and the
  `assistant.install` outcome.
- `crates/cli/src/commands/assistant/mod.rs` — the `assistant_package_missing`
  recovery: a local launch plans through `setup_assistant.rs` against the
  daemon's core version, installs through the daemon's signed plugin index
  verification and retries once; the returned error carries the plan's
  runnable remedy as its recovery hint. A remote launch names
  `pohunek assistant setup` for that host and installs nothing.
- `crates/cli/src/commands/setup_hooks.rs`
- `crates/cli/src/commands/host.rs`
- `crates/cli/src/commands/integration.rs`
- `crates/cli/src/commands/prompt.rs`
- `crates/cli/src/commands/sandbox.rs`
- `crates/cli/src/commands/sandbox_take.rs`
- `crates/cli/src/commands/sandbox_login.rs`
- `crates/cli/src/client.rs`
- `crates/cli/src/target.rs`
- `crates/cli/src/paths.rs`
- `crates/cli/src/error.rs`
- `crates/cli/tests/agent_skill.rs`
- `crates/cli/tests/prompt_link.rs`
- `crates/cli/tests/standalone_discovery.rs`
- `crates/cli/tests/session_process_api.rs`
- `crates/cli-daemon-tests/tests/session_wait_turn.rs` — `session wait` turn mode against a real daemon.

Assistant launch and prompt rendering:

- `crates/assistant/src/lib.rs`
- `crates/assistant/src/host.rs`
- `crates/assistant/src/error.rs`
- `crates/assistant/src/launch.rs` — launch orchestration, the launch snapshot
  (launch metadata only), and prompt composition. The prompt's safety rules and
  navigation steps are rendered from `docs/knowledge/assistant/system.md`.
- `crates/assistant/tests/select_agent.rs`
- `crates/assistant/tests/materialize_newer_daemon.rs`
- `crates/assistant/tests/prompt_contract.rs` — the launched prompt carries every
  safety rule and navigation step of `system.md`.
- `crates/cli/src/prompt/mod.rs`
- `crates/cli/src/prompt/link.rs`

Knowledge bundle validation, indexing, and launch ids (the bundle itself ships in the
assistant context package):

- `crates/knowledge/src/schema.rs` — concept types and frontmatter fields.
- `crates/knowledge/src/validation.rs` — bundle validation (frontmatter, ids,
  links, reserved files).
- `crates/knowledge/src/prompt_contract.rs` — shape of the `## Safety` and
  `## Navigation` sections of `assistant/system.md`, shared by validation and launch.
- `crates/knowledge/src/index.rs` — the concept index of a bundle directory the
  prompt's table of contents is built from.
- `crates/knowledge/src/protocol_conversions.rs` — concept metadata as it crosses
  the `assistant.materialize` wire.
- `crates/knowledge/src/assistant.rs` — launch ids.
- `docs/knowledge/concepts/host-governance.md`

TypeScript SDK and test relay (the web control center is an external client in
`zajca/pohunek-work`):

- `sdk/ts/sdk/src/index.browser.ts`
- `sdk/ts/sdk/README.md`
- `sdk/ts/sdk/src/client.ts`
- `sdk/ts/sdk/src/envelope.ts`
- `sdk/ts/sdk/src/origin.ts`
- `sdk/ts/sdk/src/transport.ts`
- `sdk/ts/sdk/src/runtime-paths.ts`
- `sdk/ts/testkit/src/runtime-root.ts`
- `sdk/ts/testkit/src/fixture-daemon.ts` — the stateful fixture daemon, including
  its `session.wait_turn` model (scenario turn signals, `exited` on stop,
  cursor placement, progress) and the fidelity limits it documents.
- `sdk/ts/testkit/src/bun-relay.ts` — Bun-only loopback WebSocket relay that the
  SDK transport tests run against over real sockets.
- `sdk/ts/scripts/typecheck.ts` — one-command typecheck: incremental `tsc -b`
  over the composite source-only project graph (`protocol`/`sdk`/`testkit`) in
  the root `tsconfig.json`, then the standalone `sdk-release` check and the
  per-package `test/tsconfig.json` projects; tests stay out of the composite
  graph because their sibling-package imports resolve to `.ts` sources.
- `docs/knowledge/guides/ts-sdk.md`
- `docs/phases/04-browser-control-center.md`

Team relay status. The relay lives in its own repository,
`pohunekd/pohunek-relay`; this repository keeps only the host-local identity and
governance foundation (stable host identity #81, the direct-overlay foundation
#69) and the daemon seams the relay builds on. Relay sources, design documents,
and open relay issues are in that repository.

- `docs/architecture.md`
- `docs/ROADMAP.md`
- `docs/public-api.md`
- `docs/knowledge/concepts/team-relay.md`
- `docs/knowledge/safety/trust-model.md`
- `docs/knowledge/guides/remote-hosts.md`
- `docs/knowledge/guides/tailscale.md`
- `docs/knowledge/guides/ts-sdk.md`

Shipped host-local identity and governance:

- `crates/protocol/src/governance.rs`
- `crates/protocol/src/method.rs`
- `crates/daemon/src/governance.rs`
- `crates/host-state/src/` — `pohunek-host-state`: owner-private host-state persistence and record codecs.
- `crates/daemon/src/doctor.rs`
- `crates/daemon/src/api/handler/governance.rs` — strict null-only
  `host.governance.inspect` parameters, safe public projection, and the fixed
  redacted governance-unavailable response.
- `crates/daemon/src/api/handler/mod.rs` — central public method dispatch for
  the shared owner-transport governance service.
- `crates/client/src/transport.rs`
- `crates/cli/src/commands/host.rs`
- `crates/xtask/src/generators/protocol.rs`
- `sdk/ts/sdk/src/governance.ts` — strict TypeScript validation of the public
  `host.governance.inspect` response and its fixed redacted contract-mismatch
  error.
- `docs/knowledge/concepts/host-governance.md`

Release packaging and contributor verification:

- `.config/nextest.toml` — shared fast cost boundary, bounded heavy profile,
  the serial `package` profile of the runtime package jobs (no retries, a
  per-test timeout, JUnit report), and the flaky-test policy
  (`flaky-result = "fail"`; retries on `heavy` only).
- `.cargo/config.toml` — `cargo t`/`cargo ti` select fast unit and integration
  tests; `cargo tw` keeps the full suite. Fast loops build no `--all-features`
  and do not replace full gates; no linker is configured, since the toolchain
  already links this target with its bundled `rust-lld`.
- `scripts/affected` — the local loop's classifier (`cargo ta` used to be the
  `cargo xtask affected` alias, which had to compile xtask, cli and the daemon
  chain first). It maps a
  changed path to the member that holds it (and to `xtask`, whose ratchet and
  guard tests scan `crates/`), escalates a manifest, an unmapped path, and the
  official package and compatibility trees to every test, selects nothing for
  the reviewed non-Rust allowlist, lists the out-of-package paths of the
  reviewed rules that select members, closes the selection over the reverse
  dependencies plus one dev-dependency hop, and runs `cargo nextest run
  --profile fast -p <package>...`. It selects a superset of `cargo xtask
  affected`'s rules and a test in `crates/xtask/src/affected/mod.rs` proves it
  over every tracked path.
- `crates/xtask/src/affected/` — `cargo xtask affected`: maps changed,
  staged, unstaged, and untracked files to workspace packages, closes them over
  their reverse dependencies (a dev-dependency for one hop), and runs `cargo t`
  with an explicit `package(=..)` filterset; a manifest or lockfile change goes
  through a `cargo metadata` diff of both revisions, workspace-wide and unmapped
  paths run everything, and only a reviewed non-Rust allowlist selects no
  tests. `affected ci` writes the same selection for a pull request's CI jobs,
  and `affected guard` checks that every repository path a test reads selects
  that test.
- `crates/xtask/src/package_affected.rs` — `cargo xtask package affected`: maps
  changed files to the official runtime packages a change selects; a core
  change, an embedded file, or an unknown path selects every package. The
  per-PR package jobs also run every package without a verified release
  baseline (`package_baseline.rs`).
- `crates/xtask/src/package_bump.rs` — `cargo xtask package bump`: the version
  gate over the baseline verdicts; fails a changed package whose version is
  not above the released versions, and reports `undecided` for an absent
  catalog.
- `crates/daemon/src/checkpoint/` — the content of a session move: the git
  snapshot and bundle, the manifest, the staging directories and the
  `jsonl-file-v1` conversation handler behind `[transfer]`.
- `crates/knowledge/src/log.rs` — knowledge-log fragments, the files of the
  log.d directory next to `docs/knowledge/log.md`, which the release fold
  removes with its last fragment: the fragment rules, the entry order, the assembled
  log `docs build` ships,
  and the release fold.
- `crates/xtask/src/knowledge_log.rs` — `cargo xtask docs log fold|migrate` and
  the `knowledge-log` docs check.
- `scripts/test-partitions` — disjoint core/daemon/cli/heavy CI
  shards and exhaustive inventory check, and the macOS lane selections
  (`check-macos`, `run-macos`, `run-macos-tier`) that the `platform contracts
  (arm64)` and `macOS tier packages (arm64)` jobs run from one archive. Heavy is the exact complement of the
  fast filter. The shards run from
  one nextest archive built once by the `build-tests` CI job
  (`--archive-file`, extracted at any path) and
  retain per-shard JUnit timing evidence. Cold compilation
  is separate from the approximately two-minute fast-feedback target.
- `scripts/tests/test_partitions.py` — regression checks for coverage validation.
- `scripts/upgrade-test` — the upgrade test: downloads the previous release's
  Linux daemon archive (checksum verified), requires its
  `runtime/packages/claude.tar.zst` and an unexpired signed catalog (v0.34.2 or
  later), builds the target binaries, and runs
  `crates/cli/tests/release_upgrade.rs` as a throwaway local account with its
  own systemd user manager. The test installs the Claude package with the
  previous release, starts its session from the package, and checks the
  package pin survives the upgrade and `resume`. `.github/workflows/upgrade.yml` runs it from
  CI (pull requests touching the daemon, worker, protocol, or CLI crates),
  from `release.yml` before any publishable binary is built, and from
  `gh workflow run upgrade.yml -f previous_tag=<tag> -f head_ref=<ref>` with a
  branch, tag or commit of this repository, never `refs/pull/*` or a fork commit.
- `bacon.toml` — optional watcher jobs for the documented fast loops
  (`check`, `nextest-fast` on the `fast` profile, `affected`, `clippy-fast`)
  with explicit `e`/`n`/`a`/`c` job-switch keys; no gate depends on it.
- `rust-toolchain.toml` — the exact stable Rust that CI and local rustup
  proxies use (`channel`, clippy and rustfmt); the workspace `rust-version`
  stays the declared MSRV floor. `.github/actions/setup-rust` installs it (or a
  job's dated nightly) in every workflow job.
- `scripts/check-rust-toolchain-pin` — CI gate rejecting a floating channel
  (`stable`, `beta`, undated `nightly`) or a third-party Rust installer action
  used anywhere (setup-rust installs the toolchain with its own `rustup`
  invocation), in workflows and actions, and a non-exact pin; `scripts/tests/test_rust_toolchain_pin.py` runs it on
  fixture trees and the real tree.
- `scripts/bump-rust-toolchain` — moves the stable pin (`--stable X.Y.Z`)
  and the dated workflow nightly (`--nightly YYYY-MM-DD`) in one step; the
  bump PR also fixes new lints. `scripts/tests/test_bump_rust_toolchain.py`
  covers it.
- `scripts/dev-bootstrap` — local tool check: required `rustc` (the workspace `rust-version`), `cargo-nextest` (minimum
  read from `.config/nextest.toml`), `python3` >= 3.11 and the Hermes test
  interpreter (`POHUNEK_PYTHON_BIN` or the `test_python.rs` candidates: Python
  >= 3.10 with `yaml` passing the runtime file policy; the printed uv fix
  mirrors the `hermes-test-python` composite action and reads its pins, and
  unreadable pins fail only that row with `config-error`), optional `bacon`
  and on Linux `mold` (fail only with `--strict`); a `rustc-pin`
  row warns when the active `rustc` differs from `rust-toolchain.toml` (fails
  only with `--strict`); a rustup proxy whose pinned toolchain is not
  installed is reported as `toolchain-not-installed` on the `rustc` and
  `cargo-nextest` rows with `rustup toolchain install` as the fix (fails the
  run); version commands run in the repository root with
  `RUSTUP_AUTO_INSTALL=0`; prints the exact fix for
  each missing or too-old tool (a shadowed or off-PATH copy gets the
  shell-quoted `export PATH` fix) and never installs anything itself. Those
  rows are the default `rust` contribution path; `--path` (repeatable) adds
  `docs` (`rustc` and its pin row for `cargo xtask docs check`), `sdk` (bun at the `.bun-version`/`packageManager` pin), `scripts`
  (`python3`, `shellcheck`, Linux `dash`), `macos-lint` (the
  `aarch64-apple-darwin` target and `zig`) and `native` (the systemd user manager or the launchd `gui/<uid>`
  domain; the other platform's suites are `ci-only`). Each path also lists,
  never runs, its `focused` commands (e.g. `cargo xtask affected`, the Bun
  gates, `scripts/darwin-check`), a `final` pointer to the gate set in
  `.agents/skills/gates/SKILL.md` and `.agents/instructions/verification.md`,
  and its `ci-only` CI jobs; the report prints them only with an explicit
  `--path`. `--json` prints one versioned document (`pohunek.dev-bootstrap`,
  version 1; keys and new status, category, check-kind or error-code values
  are only added within a version, and a consumer treats an unknown value as
  not ok) with stable status and error codes and a `checks` array (`[]` in an error document); exit 2 on an unknown
  path, a configuration error, or (under `--json`) an unexpected internal
  error.
- `scripts/tests/test_dev_bootstrap.py` — integration scenarios that run the
  real script as a child process against a disposable repository copy with
  fake tools on `PATH`: version parsing, the config-derived nextest minimum,
  required vs. optional and `--strict` exit status, MSRV and missing-`cargo`
  handling, the `rust-toolchain.toml` pin row and malformed pins, shadowed
  copies, the Hermes test interpreter check (explicit, policy, version,
  `yaml`, action-derived fix, a pin problem failing only its row, the real CI files), the byte-exact default report, every contribution path, each
  path's focused checks and final-gate pointer (listed only with an explicit
  `--path`), the `--json` contract and its error codes. The `build macOS tests (arm64)` CI
  job runs it on macOS and asserts the real host's `launchd-gui-domain` row.
- `scripts/ci-timings` — reproduction of CI timing evidence from `gh` run
  data: per-job wall clock and workflow medians (`runs`, `compare`), per-shard
  nextest JUnit summaries (`junit`), sccache/rust-cache
  cache-hit extraction (`cache`), per-job step medians (`steps`), and
  per-tier CI timing (`tiers`): pull request, push to main, `tier=main`
  dispatch, schedule and `tier=nightly` dispatch, each with its completion
  share (only runs with a verdict count as complete), job counts per
  complete run, and job queue split by runner platform from the REST jobs'
  runner labels. Windows take dates or UTC timestamps; `gh` server errors and
  secondary rate limits are retried, and a fetch that fails part way keeps
  what it fetched. Every counted job's wall clock is also rounded up to a whole minute and
  summed into runner minutes, carried by `runs`, `steps`, `compare`, and
  every `--json` summary. A fetch accumulates run documents into
  `target/ci-timings/ci-runs.json` (`--cache` writes elsewhere), but a
  measurement covers only the runs its own query named, so a fuller snapshot
  never changes a median; `--input` reads a snapshot instead and makes no
  network calls at all, which is how the report is regenerated offline.
  `--limit` applies per window and a filled window is flagged as possibly
  truncated; run logs are cached per run *and* attempt. The before/after report lives in
  `docs/design/test-performance-report.md`.
- `scripts/junit-flaky-summary` — lists flaky (failed, then passed on a
  retry) and persistently failed tests from nextest JUnit reports as a
  Markdown table in `$GITHUB_STEP_SUMMARY` (or stdout with `--stdout`); a
  missing or unreadable report is written into the summary. CI runs it with
  `if: always()` after the fast and heavy nextest steps.
- `scripts/test-duplicates` — reads one CI run's downloaded JUnit artifacts and
  fails on a test that two jobs of the same OS ran, unless
  `scripts/test-duplicates.json` allows it with a reason; that file also names
  each artifact's OS, and an unnamed artifact fails the check. The `test
  duplicates (same OS)` job runs it in the main and nightly tiers (#1226).
- `scripts/tests/test_test_duplicates.py` — scenarios for that check.
- `scripts/tests/test_junit_flaky_summary.py` — regression checks for that
  summary against real nextest JUnit captures in
  `scripts/tests/fixtures/nextest-junit/`.
- `scripts/cargo-sweep-targets` — retention cleanup for per-branch isolated
  Cargo target dirs (`target/<name>`): canonicalizes and sentinel-verifies the
  target root, deletes only entries with Cargo target shape whose newest nested
  mtime exceeds the retention window, and keeps `debug`/`release`/`nextest`/
  `tmp`/`pohunek-docs`/`pohunek-eval`/`doc`/`package` plus cross-compile
  triples (`rustc --print target-list`).
- `scripts/tests/test_cargo_sweep_targets.py` — regression checks for that
  helper's destructive guards; the CI script-regression step runs
  `python3 -m unittest discover -s scripts/tests -p 'test_*.py'`.
- `scripts/worktree-new` — creates `pohunek-worktrees/<slug>` beside the
  primary checkout (whichever checkout it runs from) on
  `zajca/<slug>` and seeds the worktree's own `target/debug` caches
  (`.fingerprint`, `build`, `deps`, `incremental`, plus `CACHEDIR.TAG`) from
  the main checkout with `cp -a --reflink=always`; one run at a time holds
  an exclusive lock on `<git-common-dir>/worktree-new.lock` from the
  existence checks through any rollback, a real probe clone into a private
  `mkdtemp` directory must succeed first, the main checkout's three Cargo
  lock files are created if absent and held exclusively while the source
  is validated and copied, a symlink anywhere in the profile dir's seeded
  trees or as a target-root file fails closed, both checkouts must use the
  default target layout per `cargo metadata`, and uplifted binaries are not
  seeded. A temporary branch `zajca/worktree-new-tmp-<slug>-<pid>-<random>`
  is created with `git branch --no-track` at the resolved base commit and
  the worktree is added and seeded at the matching temporary sibling path,
  then `git worktree move`d to its slug, and the branch is renamed to its
  final name last with `git branch -m`; a failure before that rename
  removes only the worktree at the temporary path, only while git lists it
  on the temporary branch, and never with `--force` (so modified or
  untracked files survive), and deletes only the temporary branch by `git update-ref -d` against the commit it was created
  at, and only once no registered worktree still has it checked out, so
  plain-git work under the final names is never touched. Worktrees are
  read from `git worktree list --porcelain -z`, so any path parses intact. A failed
  final rename keeps the worktree on its temporary branch and reports both.
  `--no-seed` skips seeding. A stale seed is skipped too: when the base's
  `Cargo.lock` blob differs from the main checkout's own, or the last
  `Cargo.lock` change landed on the base's mainline after the seed profile's
  newest `.fingerprint`/`deps` mtime, the run seeds nothing, takes no Cargo
  locks or probe, and prints a line starting `not seeded (stale seed`;
  `--force-seed` seeds regardless and cannot be combined with `--no-seed`,
  and a staleness signal that cannot be read keeps the seed.
- `.github/workflows/ci.yml`
- `.github/workflows/release.yml`
- `sdk/ts/scripts/pack-release.ts` — deterministic per-package npm-pack tarballs
  of the TypeScript SDK (`pohunek-ts-{protocol,sdk,testkit}-X.Y.Z.tgz` plus
  `.sha256`) whose inner `@pohunek/*` dependencies are rewritten to the
  release-asset URLs.
- `sdk/ts/scripts/test/pack-contract.test.ts` — real tarballs, a local HTTP
  server and a real `bun install` of a URL-pinned consumer.
- `README.md`
- `docs/install.md` — manual install: release archives, login service, upgrades, quick start, and installing the official runtime packages from a release daemon archive with its signed catalog.
- `docs/development.md` — workspace layout, gates, fast loops, release pipeline.
- `packaging/install-daemon.sh` — release-archive wrapper that re-executes
  itself under `pohunek service lock`, refuses a legacy template-unit install or a
  pending migration manifest (naming release v0.40.1), runs `pohunek service check` for every check the
  final install or upgrade makes, then runs `pohunek service install|upgrade`:
  `install` while `pohunek service status --json` reports a pending install
  transaction or no `service.toml` exists, `upgrade` otherwise. Before any of
  that, and before running any archive binary, it supports only Linux x86_64,
  Linux aarch64 and native macOS arm64 hosts and verifies the archive `MANIFEST`: daemon
  component, target matching the host, macOS minimum version, every member
  present, a regular file, unmodified, and not writable by another account.
- `docs/knowledge/runbooks/install-on-macos.md` — macOS install (Homebrew and archive),
  provenance verification, upgrade, rollback, uninstall, logs, logout/reboot,
  and Gatekeeper and Keychain troubleshooting runbook.
- `packaging/write-manifest` — writes an archive's `MANIFEST` (component,
  version, target, signing state, minimum macOS, SHA-256 of every member) as the
  last assembly step; refuses symbolic links and member names outside a plain
  alphabet.
- `packaging/stage-archive` — assembles one component's archive staging
  directory (binaries, completions, offline docs, installer or
  smoke script, README, license, and the `docs/` reference pages) from the
  built binaries; it refuses to stage when one of those repository files is
  missing.
- `packaging/archive` — packs a staging directory into a byte-reproducible
  `.tar.gz` (sorted members, root ownership, `SOURCE_DATE_EPOCH` timestamps,
  normalized modes, `gzip -n`) with its `.sha256`.
- `scripts/tests/test_packaging.py` — regression checks for those three.
- `packaging/macos/DEPLOYMENT_TARGET` — the macOS deployment target (`14.0`)
  every native macOS build and audit uses.
- `packaging/macos/build-release` — locked, deployment-target-pinned,
  path-remapped native Apple Silicon release build of one component (`cli`,
  `daemon`, or the plugin `kit`).
- `packaging/macos/audit-macho` — fails a release tree unless every Mach-O file
  is thin arm64, within the deployment target, linked only against system
  libraries, with no runtime search path and no build-machine path.
- `packaging/macos/package` — stages, audits, seals, and archives built macOS
  binaries; `--adhoc-release` produces the ad-hoc signed release archive
  (`signing adhoc`), and `--development` produces the unsigned
  `-unsigned-development` archive that is never released.
- `scripts/acceptance/macos-package-install` — CI acceptance of installing,
  upgrading with live sessions, refusing bad archives, and uninstalling from
  the extracted macOS archives against real launchd.
- `packaging/verify-archive` — shared installer preflight: supported host,
  macOS minimum, MANIFEST component/target, and every member present, intact,
  and not writable by another account; run by `packaging/install-daemon.sh`
  before it runs or changes anything.
- `scripts/tests/test_macos_packaging.py` — regression checks for the audit
  (with `otool`/`lipo`/`strings` shims) and the packaging scripts.
- `packaging/macos/sign` — ad-hoc signs every Mach-O file
  (`codesign --force --sign -`) with the identifier
  `io.github.zajca.pohunek.<name>`.
- `packaging/macos/verify-signed` — verifies the signatures; `--adhoc` requires
  `Signature=adhoc` and `codesign --verify --strict`, and rejects Developer ID,
  unsigned, or broken signatures.
- `scripts/tests/test_macos_signing.py` — regression checks for the ad-hoc
  signing tooling and the release workflow's macOS and attestation jobs, against
  shims.
- `crates/cli/tests/daemon_packaging.rs`
- `crates/cli/tests/service_lock.rs` — `pohunek service lock` and the lock it
  hands down, through the real binary.
- `scripts/acceptance/macos-launchd-lifetime` — manual macOS logout/reboot
  lifetime procedure; `scripts/acceptance/launchd_lifetime_evidence.py`
  evaluates its observations (tested by
  `scripts/tests/test_launchd_lifetime_evidence.py`).
- `docs/acceptance/README.md` — manual acceptance evidence and its schema.
- `scripts/release` — release versioning, the knowledge-log fold and the
  changelog fold into the release commit, exact-commit main/nightly CI evidence
  gate, and local-only `--no-push` behavior.
- `scripts/changelog` — validates the `changelog.d/` fragments and folds them
  into the committed `CHANGELOG.md`; `notes` prints the release-body block.
- `scripts/ci-evidence` — verifies successful Actions jobs and steps for an
  exact commit, with optional dispatch; accepts the evidence run's union
  with every recorded source run.
- `scripts/ci-push-base` — picks the diff base of a `push` run's paths
  filter: the head of the newest older green `main` push run (a failed run
  never evaluated the job, a re-run never diffs from a newer commit), so a
  merge whose pending run a later push replaced (#1209) is still covered;
  widens (never narrows) when no such run exists or the history is unreadable.
- `scripts/ci-reuse` — decides which jobs a `tier=main` delta dispatch or a
  `main` push reuses from the newest green legs of same-tree runs of this
  repo (PR, push, tier=main dispatch, within 24h, fork never, recorded
  `tested-tree-*`); allowlist in `scripts/ci-reuse.json`; push reuse is
  gated by the `CI_REUSE_PUSH` kill switch (step-level, never `jobs.<id>.if`).
- `scripts/provision-hermes-compat`
- `scripts/tests/provision-hermes-compat.sh`
- `scripts/smoke-hermes-plugin-release`
- `scripts/build-hermes-package`
- `crates/xtask/src/hermes/package_host.rs`
- `docs/runbooks/hermes-operator-plugin.md`
- `docs/migrations/hermes-operator-plugin.md`

Daemon, sessions, integrations, and project state:

- `docs/design/macos-support-rfc.md`
- `crates/platform/src/lib.rs`
- `crates/platform/src/process/`
- `crates/platform/src/peer/`
- `crates/platform/src/supervisor/mod.rs` — `Supervisor`, `DaemonSupervisor`,
  `JobDefinition`, and the typed
  supervision errors.
- `crates/platform/src/supervisor/namespace.rs` — installation namespace,
  launchd labels and systemd unit names.
- `crates/platform/src/supervisor/launchd/` — launchd backend (`/bin/launchctl`
  status table, plist rendering, worker and daemon agents).
- `crates/platform/src/supervisor/systemd.rs` — systemd transient-unit backend,
  and the daemon unit/slice installer.
- `crates/platform/src/shell_env/` — executable search-path policy: bounded
  login-shell discovery, path validation, and executable resolution (see
  `docs/knowledge/guides/environment-resolution.md`).
- `crates/daemon/src/runtime/manager_path.rs` — the systemd user manager's
  `PATH` a daemon follows. Each `ManagerPath`, owned by one session registry,
  holds its own search path and the registry refreshes it where it resolves or
  launches an agent. An operation takes one `SearchPath` snapshot from that
  refresh and passes it to every resolver, `git` spawn and hook it reaches
  (`git`, the hook interpreter, the hook `PATH`, the checkout-trust `git`, the
  capability `git` probe); no process-wide copy exists. Work that starts no
  agent takes the registry's last read without a new one (see
  `docs/knowledge/guides/environment-resolution.md`).
- `docs/knowledge/guides/environment-resolution.md` — how the daemon and
  agents resolve `PATH` and executables.
- `crates/platform/src/process/sweep.rs` — ownership-marker sweep of a lost
  runtime generation, including the fork-lineage decision for processes whose
  environment the kernel withholds (the worker's journaled `worker_spawn_id`;
  a launchd creator number proves nothing), the coalition exclusion (the
  worker's journaled `worker_coalitions`; only a difference between both
  coalitions is evidence, and only of non-membership), the Linux cgroup
  exclusion (the worker's journaled `worker_control_group`; a process outside the
  worker's `user@<uid>.service` subtree, outside the sessions slice holding the worker, or in another session's worker unit is foreign; one in the worker's unit or beside it under the sessions slice proves nothing), the reboot proof (the worker's journaled `boot_session_id`, a canonical UUID; a host that names another boot holds no process of the runtime, so the sweep is complete without scanning), and the never-signalled
  skip of a worker child (`POHUNEK_WORKER_ID`) of the session without a
  worker-instance marker.
- `crates/service-config/src/lib.rs` — `service.toml` schema, trust, and
  validation, and `STORE_SCHEMA_VERSION`, the `metadata.jsonl` schema the
  installing CLI judges without linking the daemon.
- `crates/service-config/src/preflight.rs` — the upgrade preflight report
  (`PreflightReport`, verdicts, store state) and its reason-code constants,
  shared by `pohunek service` and `pohunekd upgrade-preflight`.
- `crates/worker-protocol/src/env.rs` — `BaseEnv`, the default environment
  allowlist, and the service-manager denylist.
- `crates/worker-protocol/src/hook_schema.rs` — the closed registry of hook
  schemas that worker and daemon validation read.
- `crates/platform/fixtures/runtime-paths.json`
- `crates/host-state/src/` — `pohunek-host-state`: owner-private host-state persistence and record codecs.
- `crates/daemon-store/src/lib.rs`
- `crates/daemon-store/src/schema.rs` — the `MIGRATIONS` table, the
  `.pre-schema-<old>` backup, and `StoreSchemaError` (the schema version itself
  is `pohunek-service-config`'s).
- `crates/daemon-store/src/dry_run.rs` — read-only in-memory run of the startup
  migration used by the upgrade preflight.
- `crates/daemon-store/src/shape_guard.rs` — persisted-shape guard test (keys and
  enum values) and its `fixtures/shape/schema-<N>.txt` snapshots.
- `crates/host-state/src/records/shape_guard.rs` — governance and identity
  record guard and its `crates/host-state/src/fixtures/` snapshots `governance-2.txt` and `identity-2.txt`.
- `crates/package/src/registry/shape_guard.rs` — `registry.json` guard (keys and
  `PackageSource` values) and its `registry/fixtures/registry-<N>.txt` snapshots,
  tied to `REGISTRY_SCHEMA`.
- `crates/shape-guard/src/lib.rs` — dev-only helpers shared by the guards:
  key and string-leaf collection, enum registry classification, snapshot
  comparison, and the `unit_values!`/`data_values!` macros.
- `crates/protocol/src/version.rs`
- `crates/worker-protocol/src/version.rs`
- `scripts/release` — compatibility-constant check against the previous tag.
- `crates/daemon-store/src/legacy_binding.rs`
- `crates/session-worker/src/journal.rs`
- `crates/cli/src/hermes_integration/lifecycle.rs`
- `sdk/ts/sdk/test/runtime-path-contract.test.ts`
- `.github/workflows/ci.yml`

- `crates/daemon/src/assistant.rs`
- `crates/daemon/src/main.rs`
- `crates/daemon/src/lib.rs`
- `crates/daemon/src/api/handler/mod.rs`
- `crates/daemon/src/api/handler/session.rs`
- `crates/daemon/src/session/mod.rs`
- `crates/daemon/src/session/observation.rs`
- `crates/daemon/src/session/rights.rs` — session rights: caller classification
  by kernel peer (ancestry, worker-unit control group) and the descendant target
  rule behind `session_right_denied`.
- `crates/daemon/src/api/handler/caller_rule.rs` — the caller rule of every
  control method and the gate that applies it.
- `crates/daemon/src/session/worktree_removal.rs` and
  `crates/daemon/src/worktree/removal.rs` — `project.remove` and
  `worktree.remove`, bound to the caller's own tree.
- `crates/daemon/src/session/adopt.rs` — `session.adopt`: the owner-only parent
  change and the cascade registration that refuses it inside a `remove_tree`.
- `crates/daemon/src/session/custody.rs` — which host owns a session: the guard
  behind `session_moving` and `session_moved`, the persisted source steps of a
  move, their startup rules and `session.take_back`.
- `crates/daemon-store/src/moves.rs` — the `move` record kind and the store
  writes that decide ownership.
- `crates/daemon/src/session/loss_group.rs` — the loss group a lost runtime
  joins: the startup pass, the live window and the first-classification stamp.
- `crates/daemon/src/session/recovery_preflight.rs` — the pre-launch checks of a
  native recovery, shared by `session.resume` and `session.loss_groups`
  (`preflight`); it writes and launches nothing.
- `crates/daemon/src/agent/profile/rights.rs` — the profile `[rights]` table
  (`owner_equivalent`, `spawn_profiles`).
- `crates/daemon/src/session/turn_wait.rs` — `session.wait_turn`: edge-triggered
  selection, `targets_ended`, `cursor_reset`, per-target progress.
- `crates/daemon/src/session/turn_events.rs` — the in-memory turn-event journal,
  cursor placement, `exited` edge detection, output and turn-start times, and
  the turn waiter pool.
- `crates/daemon/src/session/diff.rs`
- `crates/daemon/src/session/hooks.rs`
- `crates/daemon/src/session/detector.rs`
- `crates/daemon/src/session/reconcile.rs`
- `crates/daemon/src/session/reconcile/adoption.rs` — startup discovery,
  adoption of a live worker, and the classified record of one that cannot be
  adopted.
- `crates/daemon/src/session/reconcile/loss.rs` — loss classification and the
  running-loss compensation of an unfinished create.
- `crates/daemon/src/session/reconcile/recovery.rs` — importing a worker's
  identity and native reference into the durable recovery binding.
- `crates/daemon/src/session/reconcile/removal.rs` — removal intents, cleanup
  confirmation and terminal generation retirement.
- `crates/daemon/src/session/reconcile/tests.rs` — the reconciliation scenarios.
- `crates/daemon/src/session/reconcile/upgrade_preflight.rs` — per-session
  adoption verdicts from the store, journals and process table, without a
  worker socket.
- `crates/daemon/src/session/native_repair.rs`
- `crates/daemon/src/session/target.rs`
- `crates/daemon/src/session/resume.rs` — resume, the frozen profile revision check and the `ProfileChange` decision.
- `crates/daemon/src/session/procwatch.rs`
- `crates/daemon/src/runtime/`
- `crates/daemon/src/runtime/lifecycle.rs` — worker generation lifecycle
  engine: commit points, per-session locks, worker socket path refusal, an
  ended job ending the connect wait, post-timeout reconciliation.
- `crates/daemon/src/notify.rs`
- `crates/daemon/src/external/mod.rs`
- `crates/daemon/src/external/watch.rs`
- `crates/daemon/src/external/launch_roots_tests.rs` — observer roots derived from the host's config homes.
- `crates/daemon/src/external/inotify.rs`
- `crates/daemon/src/external/fsevents.rs`
- `crates/daemon/src/external/unsupported.rs`
- `crates/daemon/tests/procwatch.rs`
- `crates/daemon/src/procwatch/mod.rs`
- `crates/daemon/src/project/mod.rs`
- `crates/daemon/src/project/config.rs`
- `crates/daemon/src/project/detect.rs`
- `crates/daemon/src/project/candidates.rs` — `project.candidates` aggregation, bounds and path filters.
- `crates/daemon/src/external/history.rs` — the bounded, symlink-safe read of agent history heads for `project.candidates`.
- `crates/daemon/src/worktree/mod.rs`
- `crates/daemon/src/worktree/repo_hook_permission.rs` — whether a repository
  hook script runs.
- `crates/daemon/src/worktree/hook_gate.rs` — what a start does about
  unanswered scripts: the refusal that carries the question, and the line of a
  start that cannot ask.
- `crates/daemon/src/worktree/hook_review.rs` — reads repository scripts from
  a checkout or a commit, within a deadline.
- `crates/daemon/src/project/hook_takeover.rs` — allows the scripts in use at
  the first start over an older store.
- `crates/daemon/src/worktree/submodules.rs` — unsaved work of submodules for a
  session that skips its checkout's hooks.
- `crates/daemon/src/api/handler/project_hooks.rs` — the methods that show
  repository scripts and record the answers, and the check before a resume.
- `crates/service-config/src/repo_hooks.rs` — the reader of repository hook
  scripts shared by daemon and CLI.
- `crates/cli/src/commands/project_hooks.rs` — `project hooks`.
- `crates/cli/src/commands/hooks_question.rs` — the one-key question about
  repository scripts on a terminal.
- `crates/daemon/src/worktree/repo_hooks.rs` — hook layer selection for
  `skip_repo_hooks`, the `hook_required_skipped` check, the host-global
  script presence `host.inspect` reports as `host_hooks`, and git's own hooks
  and fsmonitor hook turned off for such a session (the `-c
  core.hooksPath=/dev/null -c core.fsmonitor=false` of every daemon git
  command, the listing of filter drivers and configured hooks and the pairs
  that turn them off, the `--no-textconv` of its session diff, the
  `GIT_CONFIG_COUNT` pairs of the agent and the host hook scripts with their
  own configured-hook listing, `git_hooks_env_conflict`).
- `crates/daemon-store/src/lib.rs`
- `crates/daemon/src/capabilities.rs`
- `crates/daemon/src/capabilities/dispatch.rs`
- `crates/daemon/src/integration/mod.rs`
- `crates/daemon/src/integration/commit.rs`
- `crates/daemon/src/integration/doctor.rs`
- `crates/daemon/src/integration/handler.rs`
- `crates/daemon/src/integration/homes.rs`
- `crates/daemon/src/integration/provider_handlers.rs`
- `crates/daemon/src/integration/codex_launch.rs` — `codex-launch-hook-v1`: the per-launch `--no-daemon -c hooks=<inline table>` override that registers the managed Codex hooks with their `SessionFlags` trust records, the `hooks` key conflict refusal, and the legacy-registration and `features.hooks = false` inspection behind `legacy_hooks_installed` and `codex_hooks_feature_disabled`.
- `crates/daemon/src/integration/claude_launch.rs` — `claude-launch-hook-v1`: the per-launch Claude hook document passed with `--settings`, the `--settings` conflict refusal, and the legacy-registration and `disableAllHooks` inspection behind `legacy_hooks_installed` and `claude_hooks_disabled`.
- `crates/daemon/src/integration/pi/mod.rs` — `pi-launch-hook-v1`: the per-launch Pi extension passed with `-e`, its install/status/uninstall shape, and the `RootInProcess` identity and prompt-acceptance contract it relies on.
- `crates/daemon/src/integration/pi/extension.js` — the Pi extension compiled into the daemon: root-process identity, release and prompt-acceptance reports with a bounded worker socket and hook trace.
- `crates/daemon/src/integration/reporter.rs`
- `crates/daemon/src/integration/uninstall.rs`
- `crates/daemon/src/integration/assets/codex/pohunek-agent-state.sh`
- `crates/daemon/src/integration/assets/codex/pohunek-agent-notify.sh`
- `crates/daemon/src/integration/assets/claude/pohunek-agent-state.sh`
- `crates/daemon/src/integration/assets/claude/pohunek-agent-notify.sh`
- `crates/daemon/src/notifications/mod.rs`
- `crates/daemon/src/notifications/store.rs`
- `crates/daemon/src/notifications/coordinator.rs`
- `crates/daemon/src/notifications/notice_sink.rs`
- `crates/daemon/src/notifications/projector.rs`
- `crates/daemon/src/paths.rs`
- `crates/daemon/src/logging.rs`
- `crates/platform/src/logging/config.rs`
- `crates/platform/src/logging/mod.rs`

Agent runtime and profile resolution:

- `crates/session-worker/`
- `crates/worker-protocol/`
- `crates/sandbox/` — the provider contract, machine plan and bubblewrap jail of sandboxed sessions.
- `crates/daemon/src/sandbox_host/` — the daemon-side sandbox host: configuration, setup, tool/image checks, login storage, and result import/export.
- `crates/daemon/src/agent/mod.rs`
- `crates/daemon/src/agent/launch_env.rs` — the redacting launch environment carrier.
- `crates/native-session/src/native_launch.rs`
- `crates/native-session/src/native_reference.rs`
- `crates/native-session/src/session_ref.rs` — the validated native session reference (`SessionRef`/`SessionRefKind`).
- `crates/daemon/src/agent/profile.rs`
- `crates/daemon/src/agent/credential.rs` — the daemon's path to the credential-literal detector of `crates/package/src/credential.rs`.
- `crates/daemon/src/agent/profile/compose.rs` — composes the text of a new profile.
- `crates/daemon/src/packages/create.rs` — `package.create_profile` (with `options_toml` and `program`) and `package.create_preset`.
- `crates/daemon/src/package_setup/mod.rs` — `package.setup_resolve`: the verified program and fixed arguments of a setup entry; the daemon never runs it.
- `crates/daemon/src/agent/host/setup.rs` — the `[setup.<name>]` descriptor table (`package-setup-v1`).
- `crates/protocol/src/setup.rs` — `SetupInfo`, `SetupResolveParams` and `SetupResolveResult`.
- `crates/cli/src/commands/plugin_run.rs` — `pohunek plugin run`: the terminal and environment rules, the argument bounds and the exit status of a setup program.
- `crates/daemon/src/packages/remove.rs` — `package.remove_profile`: the refusals and the inode-bound removal of a profile file.
- `crates/daemon/src/session/profile_use.rs` — which profiles running sessions use, and the create re-check under the launch guard.
- `crates/daemon/src/agent/host/`
- `crates/daemon/src/integration/agent_skill.rs` — the opt-in agent skill install, status and removal.
- `crates/xtask/tests/no_special_dispatch.rs`
- `crates/daemon/src/detect/mod.rs`
- `crates/daemon/src/detect/osc.rs`
- `crates/daemon/src/detect/manifest/mod.rs`
- `crates/daemon/src/detect/manifests/shell.toml`
- `crates/terminal/src/screen.rs`
- `crates/terminal/src/links.rs`

Runtime package archive format:

- `docs/knowledge/concepts/runtime-package-archive.md`
- `crates/package/src/lib.rs`
- `crates/package/src/archive.rs` — strict USTAR writer and reader.
- `crates/package/src/canonical.rs` — canonical header encoding.
- `crates/package/src/compression.rs` — single-frame zstd encode and bounded decode.
- `crates/package/src/limits.rs` — named size limits.
- `crates/package/src/error.rs` — typed rejections that never echo archive content.
- `crates/package/src/install.rs` — descriptor-relative extraction into a staging directory and atomic publication.
- `crates/package/src/verify.rs` — per-file re-verification of a package root and manifest-checked reads.
- `crates/package/src/manifest.rs` — per-file manifest schema and manifest digest.
- `crates/package/src/layout.rs` — package root names, modes and bounds.
- `crates/daemon/src/agent/host/package.rs` — package-backed runtime loading and pin resolution.
- `crates/daemon/src/agent/host/handle.rs` — runtime host snapshot, reload and launch verification.
- `crates/package/src/version_probe.rs` — the `semver-v1`, `semver-line-v1`, `semver-revision-line-v1` and `semver-prerelease-line-v1` data-driven version probe policy (probe argv, `[min, below)` release range, the `line` output template with its release, revision and pre-release tokens, and the out-of-range or unparseable refusal), shared by the daemon launch gate and the CLI Hermes integration gate.
- `crates/daemon/src/packages/retention.rs` — retention-checked uninstall; `crates/daemon/src/session/package_pins.rs` — the digests live sessions pin and the adopted-session refresh after a reload.
- `crates/package/src/hash.rs` — SHA-256 helpers.
- `crates/package/src/directory.rs` — directory-to-archive builder behind `plugin link` and `cargo xtask package build`.
- `crates/package/src/catalog_state.rs` — persisted catalog high-water mark and revoked key ids.
- `crates/daemon/src/packages/` — the package authority (`authority.rs`: lifecycle lock, trust, launch guard) and the `package.*` operations: validate from the verified archive, claim rules, catalog trust, record, reload, and the compatibility-gated selection (`selection.rs`).
- `crates/daemon/src/packages/trust.rs` — catalog verification against the host anchor and persisted high-water mark, and the official entry, core version and platform checks (`package_untrusted`, `package_incompatible`).
- `crates/daemon/src/packages/fault.rs` — the mapping of root and descriptor failures to the `plugin doctor` fault kinds.
- `crates/daemon/src/agent/host/claim.rs` — which package may serve which runtime id.
- `crates/daemon/src/agent/host/config_home.rs` — the `[config_home]` descriptor declaration and the one resolver of a runtime's config directory.
- `crates/daemon/src/agent/host/transcripts.rs` — the `[transcripts]` descriptor declaration: transcript tree below the config home or a root of its own (`root_env`/`root_home`), the walk depth and the compiled parser id.
- `crates/daemon/src/external/muse.rs` — the `muse-session-v1` parser: dated session logs, framed or bare records.
- `crates/daemon/src/external/cline.rs` — the `cline-session-v1` parser: `<id>/<id>.json` session manifests within the 64 KiB bound.
- `crates/native-session/src/native_reference/dir_name.rs` — the descriptor-only `dir_name` existence declaration of a hook runtime (not part of the persisted `ExistenceSpec`).
- `crates/daemon/src/agent/host/features.rs` — the append-only runtime feature table, the descriptor `requires` check and the feature-gated key rules.
- `crates/daemon/src/api/handler/package.rs` — `package.*` handlers and the local-only gate.
- `crates/daemon/src/agent/profile.rs` — profile `package`/`digest` pins and `pinned_digests`.
- `crates/protocol/src/package.rs` — `package.*` payloads and stable error codes.
- `crates/cli/src/commands/plugin.rs` — `pohunek plugin list|inspect|install|link|update|select|enable|disable|uninstall|doctor|compat`; `compat` reports the `runtime_api` and `runtime_features` of `host.inspect`.
- `crates/cli/src/commands/plugin_profile.rs` — `pohunek plugin profile list|migrate|create|show`, including `create --options-file` and `create --preset-of`.
- `crates/cli/src/commands/profile_fold.rs` — `pohunek plugin profile fold`: the proposal of a parent with options and one preset per input.
- `crates/package/src/credential.rs` — the credential-literal detector the daemon's profile checks and `plugin profile fold` share.
- `crates/daemon/src/agent/profile/preset.rs` — preset files: parsing, the parent read and the merged selection.
- `docs/knowledge/guides/runtime-packages.md`
- `docs/knowledge/guides/plugin-repositories.md` — the rule that new plugins live in their own repositories, naming, required CI, index admission and the release snapshot; the guard is `check_plugin_directories` in `crates/xtask/src/doc_drift.rs`.
- `docs/knowledge/runbooks/runtime-package-recovery.md` — recovery from failed package verification, refused official installs, and disabled, removed or damaged pinned packages.
- `docs/architecture.md` — "Runtime Packages and Trust": the package classes and the same-UID owner trust boundary.
- `docs/knowledge/guides/pi-package.md`
- `docs/knowledge/guides/codex-package.md`
- `docs/knowledge/guides/claude-package.md`
- `docs/knowledge/guides/hermes-package.md`
- `runtime-packages/README.md` — layout convention of the official package sources.
- `runtime-packages/pi/runtime.toml` — Pi runtime descriptor (assigned reference for launches, existence check with the session-dir variable and the refused flag and settings, version probe).
- `runtime-packages/pi/detect.toml` — Pi detection manifest verified against real screens.
- `compat/pi/compatibility-lock.json` — pinned Pi release, supported range and Node requirement.
- `compat/pi/screens/` — screens captured from a real Pi that the manifest test classifies; `overlays/` holds the dialog, login and selector screens.
- `scripts/pi-detect-regex` — generates the Pi frame, dialog and overlay regexes and checks their line classes.
- `crates/cli-daemon-tests/tests/pi_package.rs` — pure package tests and the opt-in real-Pi tests.
- `runtime-packages/codex/runtime.toml` — Codex runtime descriptor (hook native reference, `semver-prerelease-line-v1` version probe).
- `runtime-packages/codex/detect.toml` — Codex detection manifest, equal to the v0.34.2 built-in one; the daemon compiles no Codex in, so this package is the only source of `codex`.
- `compat/codex/compatibility-lock.json` — pinned Codex release and supported range.
- `compat/codex/screens/` — screens and terminal titles captured from a real Codex that the manifest test classifies.
- `compat/codex/builtin-v0.34/` — golden copies of the built-in Codex descriptor and detection manifest of release 0.34.2.
- `crates/cli-daemon-tests/tests/codex_package.rs` — pure package tests (descriptor and manifest parity with the v0.34.2 built-in goldens), catalog-installed package launch tests, the clean-host scenarios (bare `codex`, its integration and an unpinned `base = "codex"` profile refused with the install hint until the package is installed), and the opt-in real-Codex tests.
- `crates/cli-daemon-tests/tests/codex_version_probe.rs` — the supported range against the compatibility lock and what the version probe reads from a Codex banner.
- `crates/cli/tests/support/responses_stub.rs` — loopback Responses-API stub used instead of a model provider.
- `runtime-packages/claude/runtime.toml` — Claude Code runtime descriptor (hook native reference, resume argv, `semver-line-v1` version probe).
- `runtime-packages/claude/bin/claude-accounts` — the Claude account tool (`add`, `list`, `check-logs`, `version`), run by `pohunek plugin run pohunek.runtime.claude accounts`.
- `runtime-packages/claude/bin/claude-account-wrapper.sh` — the launch wrapper template the tool writes as `claude-account` in the accounts directory.
- `scripts/tests/claude-accounts-scenario.sh` — the Linux scenario of the account tool and wrapper, run by `scripts/tests/test_claude_accounts.py`.
- `runtime-packages/claude/detect.toml` — Claude Code detection manifest: the v0.34.2 built-in one plus the #613 rules (running-turn footer, wrapped selection forms, first-run and trust dialogs, the npm `claude.exe` process); the daemon compiles no Claude in, so this package is the only source of `claude`.
- `compat/claude/compatibility-lock.json` — pinned Claude Code release, native binary SHA-256 and supported range.
- `compat/claude/screens/` — screens and terminal titles captured from a real Claude Code that the manifest test classifies.
- `compat/claude/builtin-v0.34/` — golden copies of the built-in Claude descriptor and detection manifest of release 0.34.2.
- `crates/cli-daemon-tests/tests/claude_package.rs` — pure package tests (descriptor and manifest parity with the v0.34.2 built-in goldens up to the enumerated #613 rule changes), catalog-installed package launch and version-probe tests, the clean-host scenarios (bare `claude`, its integration and an unpinned `base = "claude"` profile refused with the install hint until the package is installed; Claude hooks removable without the package), the reporter-script golden check, the opt-in real-Claude tests and the screen capture.
- `crates/cli-daemon-tests/tests/support/messages_stub.rs` — loopback Messages-API stub used instead of a model provider.
- `runtime-packages/hermes/runtime.toml` — Hermes runtime descriptor (the v0.34.2 built-in Hermes descriptor with a `semver-line-v1` version probe and the package's own detection manifest).
- `runtime-packages/hermes/detect.toml` — Hermes detection manifest, equal to the v0.34.2 built-in one; the daemon compiles no Hermes in, so this package is the only source of `hermes`.
- `compat/hermes/builtin-v0.34/` — golden copies of the built-in Hermes descriptor and detection manifest of release 0.34.2.
- `runtime-packages/hermes/operator.toml` — closed sidecar of the Hermes operator plugin payload in `runtime-packages/hermes/operator/`.
- `crates/cli-daemon-tests/tests/hermes_package.rs` — catalog-installed Hermes package tests (descriptor and manifest parity with the v0.34.2 built-in goldens, the version probe, the clean-host scenario (bare `hermes` refused with the install hint and the assistant without a capable agent until the package is installed), operator installs from the selected package, the package-backed operator lifecycle, the source errors including a missing package, and installs with an `embedded` marker) and the opt-in real-Hermes session test.
- `crates/cli/tests/support/process_guard.rs` — process cleanup shared by the real-agent package tests.
- `crates/cli-daemon-tests/tests/support/plugin_harness.rs` — real-daemon harness shared by the package tests.
- `crates/test-support/src/catalog.rs` — throwaway signing key, trust anchor and signed catalog helpers (feature `catalog`) shared by the catalog install tests of the CLI and the daemon.
- `crates/daemon/tests/support/official_runtimes.rs` — installs the official Codex and Claude packages through a throwaway catalog for the daemon integration tests, and the `--version` answer their fake agents give.
- `crates/cli-daemon-tests/tests/support/model_stub.rs` — loopback chat-completions stub used instead of a model provider.
- `crates/package/src/registry.rs` — owner-private registry record, transactions, retention and uninstall.
- `crates/package/tests/archive.rs`
- `crates/package/tests/install.rs`
- `crates/package/tests/registry.rs`
- `crates/package/tests/catalog_state.rs`

Signed runtime catalog:

- `docs/knowledge/concepts/runtime-catalog.md`
- `crates/package/src/catalog.rs` — catalog schema, key chain, signature verification, authorization, local trust.
- `crates/package/src/canonical_json.rs` — strict JSON parsing and the canonical signed byte form.
- `crates/package/tests/catalog.rs`
- `crates/package/src/plugin_index.rs` — signed plugin index schema, depth-1 key records, embedded revocations, freshness caps and per-entry install authorization.
- `crates/package/tests/plugin_index.rs`
- `crates/package/src/index_state.rs` — persisted plugin index marks and accumulated revoked key ids (`index-state.json`).
- `crates/package/src/index_channel.rs` — the `plugin-index-channel.json` parser that names the index endorser root.
- `crates/package/tests/index_state.rs`
- `crates/package/src/release.rs` — the catalog release block, binary-set digests and per-entry attestation rules.
- `crates/package/src/release.rs` — the catalog release block, binary-set digests and per-entry attestation rules.
- `crates/package/src/release.rs` — the catalog release block, binary-set digests and per-entry attestation rules.
- `crates/xtask/src/runtime_package.rs` — `cargo xtask package build|verify`.
- `crates/xtask/src/package_baseline.rs` — `cargo xtask package baseline`: which official packages the signed release `v<version>` proves unchanged, with stable reason codes for the missing ones; `evaluate` is shared with `package bump`.
- `crates/xtask/src/package_evidence.rs` — `package build --evidence-dir`: the archive checksum, manifest projection, provenance input and compatibility vector, refused when the archived bytes, the lock or the matrix differ from the blobs of `HEAD`.
- `crates/package/src/anchor.rs` — the catalog trust anchor file format and its strict parser.
- `crates/package/src/sign.rs` — catalog signing for release tooling.
- `crates/daemon/src/catalog_anchor.rs` — reading the anchor and the plugin index channel file beside the daemon executable and their file-safety policy.
- `crates/daemon/src/doctor.rs` — the `catalog_trust_anchor` and `plugin_index_channel` doctor checks.
- `crates/daemon/src/packages/trust.rs` — index verification, listing and entry authorization for `package.install` with the `index` trust kind.
- `crates/xtask/src/catalog.rs` — `cargo xtask catalog build|sign|verify|anchor|public-key`.
- `crates/xtask/src/catalog_key.rs` — owner-private key file reader and new-key file writer.
- `crates/xtask/src/plugin_index.rs` — the plugin index owner ceremony commands (`catalog keygen`, `index endorse|revoke|channel`) and the shared document writer.
- `crates/xtask/src/plugin_index/admit.rs` — `index check-entry`: the pure admission predicates of one added index entry (schema, identity, version order, core range).
- `crates/xtask/src/plugin_index/build.rs` — `index build`: the entries tree reader, the typed `[source]` checks and `--print-source`.
- `crates/xtask/src/plugin_index/sign.rs` — `index message|attach|verify`: the signing message, the external-signature attach and the index and key-material verification.
- `crates/xtask/src/plugin_index/throwaway.rs` — `index throwaway`: a random root and index key for proofs.
- `crates/xtask/tests/plugin_index_ceremony.rs`
- `crates/xtask/tests/plugin_index_tooling.rs`
- `packaging/runtime-catalog-anchor.json` — the production trust anchor shipped beside `pohunekd`.
- `packaging/catalog-trust/roots.txt` — the production roots and windows (with the `primary.pub` and `ci.pub` public keys) the anchor is generated from.
- `crates/cli/tests/plugin_catalog_install.rs` — clean-environment official install through a real daemon with a test key.
- `crates/xtask/src/attestation.rs` — `cargo xtask compat attest|verify|matrix-check`, the binary-set digest and the compatibility attestation.
- `compat/matrix.json` — the required runtime x target rows and the suite version of the release compatibility matrix.
- `crates/xtask/src/release.rs` — `cargo xtask release assemble|verify-inventory`: input checks, catalog signing and bundle assembly.
- `crates/xtask/src/release_policy.rs` — the release policy file parser.
- `crates/xtask/src/release_tree.rs` — safe archive extraction and the rebuilt daemon archive trees.
- `crates/xtask/src/release_inventory.rs` — the release inventory and its verification.
- `packaging/release-policy.json` — the expected archives, SDK packages and catalog validity of a release.
- `packaging/smoke-archive` — the network-isolated archive smoke (with `scripts/tests/test_smoke_archive.py`).
- `.github/workflows/release-build.yml` — reusable producer workflow: archives, package archives and SDK tarballs as workflow artifacts.
- `.github/workflows/release-evidence.yml` — reusable workflow: compatibility rows, provenance, catalog signing, bundle assembly and the archive smoke.
- `.github/workflows/release-smoke-scenarios.yml` — reusable macOS synthetic-archive scenarios, started before the rehearsal build and required by the evidence verdict.
- `scripts/release-workflow/` — the helper scripts the release workflows call.
- `crates/xtask/src/upstream_stage.rs` — `cargo xtask compat stage-upstream|verify-stage`: npm or provisioner staging of the pinned upstream runtimes, selected by the lock's `upstream.kind`, and the stage verifier.
- `compat/pi/npm/package-lock.json` — the pinned npm dependency tree of the Pi upstream (with the codex and claude counterparts under `compat/`).
- `crates/cli-daemon-tests/tests/release_consumer.rs` — out-of-process consumer suite on the exact release binaries (inputs, layout, report); the per-runtime drivers (pi, codex, claude, hermes) are in `crates/cli-daemon-tests/tests/support/release_drivers.rs`.
- `crates/xtask/src/attestation.rs` — `cargo xtask compat attest|verify|matrix-check`, the binary-set digest and the compatibility attestation.
- `compat/matrix.json` — the required runtime x target rows and the suite version of the release compatibility matrix.

Hermes compatibility evidence:

- `compat/hermes/compatibility-lock.json`
- `compat/hermes/README.md`
- `compat/hermes/goldens/manifest.json`
- `crates/xtask/src/hermes.rs`
- `crates/xtask/src/hermes_mock.rs`
- `crates/xtask/src/eval.rs`
- `crates/xtask/src/hermes_skill.rs`
- `crates/cli-daemon-tests/tests/support/hermes_provider.rs` — the loopback Hermes model provider and private Hermes home of the Hermes package tests and the release consumer's Hermes driver.

Bundled agent skill:

- `docs/knowledge/guides/agent-skill.md`
- `crates/xtask/src/agent_skill.rs`
- `crates/knowledge/src/agent_skill/SKILL.md`

Hermes operator plugin and managed lifecycle:

- `crates/cli/src/hermes_integration/mod.rs`
- `crates/cli/src/hermes_integration/error.rs`
- `crates/cli/src/hermes_integration/target.rs`
- `crates/cli/src/hermes_integration/policy.rs`
- `crates/cli/src/hermes_integration/lifecycle.rs`
- `crates/cli/src/hermes_integration/runner.rs`
- `crates/cli/src/process/bounded.rs` — the bounded child lifecycle the Hermes runner spawns through: own process group, inherited descriptors closed, deadline kill, and capped output, buffered or streamed to a sink.
- `crates/cli/src/hermes_integration/assets.rs`
- `crates/cli/src/hermes_integration/doctor.rs`
- `crates/cli/src/hermes_integration/skill.rs`
- `runtime-packages/hermes/operator/plugin.yaml`
- `runtime-packages/hermes/operator/__init__.py`
- `runtime-packages/hermes/operator/cli.py`
- `runtime-packages/hermes/operator/hooks.py`
- `runtime-packages/hermes/operator/policy.py`
- `runtime-packages/hermes/operator/redact.py`
- `runtime-packages/hermes/operator/tools.py`
- `crates/cli/src/hermes_integration/assets/pohunek/_pohunek_reporter.py`
- `crates/cli/src/hermes_integration/assets/tests/test_plugin_runtime.py`
- `docs/knowledge/guides/hermes-operator.md`
- `docs/design/hermes-agent-integration.md`
- `docs/public-api.md`

Protocol contracts and transport:

- `crates/client/src/discovery.rs`

- `crates/client/src/lib.rs`
- `crates/client/src/recover.rs` — `Client::recover_sessions`, the sequential
  `session.resume` loop and its `recovered`, `refused`, `skipped` and
  `outcome_unknown` member outcomes.
- `crates/client/src/local_socket.rs` — `local_socket_path()` and its typed
  `LocalSocketUnresolvable`, `LocalSocketPathInvalid` and `LocalSocketUnsafe`
  errors, resolved and verified through `crates/platform/src/paths/mod.rs`.
- `crates/protocol/src/subscription.rs` — `SubscribeParams`, the
  `subscription_lagged` and `heartbeat` event payloads and the
  `subscribe_heartbeat` capability.
- `crates/daemon/src/api/handler/subscribe.rs` — `subscribe` params and the
  `heartbeat_ms` bounds check.
- `crates/client/src/overlay_config.rs`
- `crates/client/src/ssh.rs` — `hosts.toml`, the fixed `ssh` command line with
  its strict host key policy, the `ADMITTED_OPTION_KEYS` allowlist an entry's
  `options` is checked against, and the spawned `ssh <destination> pohunek
  bridge` stream.
- `crates/cli/src/hosts.rs` — the per-invocation `hosts.toml` cache and the SSH
  route lookup the CLI and its completion use.
- `crates/cli/src/commands/bridge.rs` — `pohunek bridge`, the remote half of an
  SSH host: the owner-only daemon socket forwarded to the process's standard
  streams.
- `crates/client/src/notifications.rs`
- `crates/client/src/transport.rs`
- `crates/client/src/error.rs`
- `sdk/ts/sdk/src/compat.ts`
- `crates/platform/src/paths/mod.rs`
- `crates/protocol/src/assistant.rs`
- `crates/protocol/src/compat/mod.rs`
- `crates/protocol/src/envelope.rs`
- `crates/protocol/src/decimal.rs`
- `crates/protocol/src/limits.rs`
- `crates/protocol/src/turn_wait.rs` — `session.wait_turn` params, result,
  cursor, and progress wire types.
- `crates/protocol/src/lib.rs`
- `crates/protocol/src/method.rs`
- `crates/protocol/src/notification.rs`
- `crates/protocol/src/runtime_id.rs`
- `crates/protocol/src/session.rs`
- `crates/protocol/src/project.rs`
- `crates/protocol/src/recovery.rs` — `session.loss_groups` params and result,
  `LossGroup`, `RecoveryCandidate`, `RecoveryOutcome` and `RecoveryRelaunch`.
- `crates/protocol/src/capabilities.rs`
- `crates/protocol/src/integration.rs`
- `crates/protocol/src/error.rs`
- `crates/protocol/src/version.rs`
- `crates/protocol/tests/roundtrip.rs`
- `crates/netbird/src/lib.rs`
- `crates/netbird/src/status.rs`
- `crates/netbird/src/transport.rs`
- `crates/overlay/src/lib.rs`
- `crates/overlay-tailscale/src/lib.rs`
- `crates/overlay-tailscale/src/status.rs`
- `crates/overlay-tailscale/src/transport.rs`
- `crates/overlay-tailscale/tests/provider.rs`
- `crates/overlay/tests/registry_contract.rs`

Assistant knowledge entry points:

- `crates/knowledge/src/lib.rs`
- `docs/knowledge/`

Workspace crates by role (every workspace crate has an entry in this map;
`cargo xtask docs check` fails when one is missing):

- `crates/session-worker/src/lib.rs` — `pohunek-sessiond`: one durable PTY runtime
  owner per live session (`pty.rs`, `journal.rs`, `lease.rs`, `server.rs`).
- `crates/worker-protocol/src/lib.rs` — the versioned owner-private
  daemon-to-worker protocol, framing, and environment contract.
- `crates/platform/src/lib.rs` — operating-system contracts shared by the daemon
  and the session worker: process facts, peer identity, the service supervisor.
- `crates/terminal/src/lib.rs` — VT screen tracking and attach compositing.
- `crates/terminal-ghostty-sys/src/lib.rs` — safe bindings to the pinned libghostty-vt C ABI (issue #2538); the only crate allowed `unsafe`, linked by `pohunek-terminal`'s `libghostty` feature.
- `crates/service-config/src/lib.rs` — typed `service.toml` and the upgrade
  preflight reports.
- `crates/shape-guard/src/lib.rs` — dev-only persisted-shape guard helpers.
- `crates/test-support/src/lib.rs` — test-only helpers: hermetic fixture roots
  and environments, binary resolution, bounded readiness waits.
- `crates/plugin-kit/src/lib.rs` — `pohunek-plugin-kit`: `lint`, `build`,
  `verify`, `detect-check`, `smoke` and `prove` for plugin repositories over
  one package directory, on an isolated `--local-only` daemon reached through
  a throwaway index (`isolated.rs`, `throwaway.rs`).

Design inputs:

- `docs/design/delegated-task-runs-rfc.md`
- `docs/design/ask-channel-rfc.md`
- `docs/design/universal-assistant.md`
- `docs/design/durable-session-workers-rfc.md`
- `docs/runbooks/durable-session-workers.md`
- `docs/public-api.md`
