# Development

Workspace layout, the CI gate set, fast test loops, and the release pipeline.
[AGENTS.md](../AGENTS.md) is the canonical instruction entry point; detailed
policy lives in its linked scoped guides.

The workspace is a Cargo monorepo (edition 2021, MSRV 1.96; CI and local
runs use the exact stable release pinned in `rust-toolchain.toml`, bumped with
`scripts/bump-rust-toolchain`) plus a Bun
workspace (rooted at the repository root, spanning `sdk/ts/*`) for the TypeScript packages.

| Crate | Role |
|-------|------|
| `crates/protocol` | Wire contract: envelopes, methods, events, version negotiation. |
| `crates/package`| Canonical runtime package archive: deterministic `tar.zst` builder, strict reader, size limits, package digest, and the signed runtime catalog verifier. Also the one grammar of a runtime descriptor's `version_probe` (`version_probe.rs`), shared by the daemon's launch gate and the CLI's Hermes integration gate. |
| `crates/client` | Rust SDK: typed errors, transports, attach helpers. |
| `crates/daemon` | `pohunekd`: public control plane, logical session registry, reconciliation, detection, notifications. |
| `crates/host-state` | `pohunek-host-state`: owner-private durable host-state filesystem primitives and the strict identity, approval-key and governance record codecs (internal, `publish = false`). |
| `crates/native-session` | `pohunek-native-session`: native session references, launch templates, and reference strategies and existence checks (internal, `publish = false`). |
| `crates/daemon-store` | `pohunek-daemon-store`: the JSON-lines metadata store - session resume, worktree, and project records with startup schema migration (internal, `publish = false`). |
| `crates/sandbox` | `pohunek-sandbox`: the provider contract of sandboxed sessions, the machine plan and the bubblewrap jail of the sandbox's host processes (internal, `publish = false`). |
| `crates/worker-protocol` | Versioned owner-private daemon-to-worker protocol and framing. |
| `crates/session-worker` | `pohunek-sessiond`: one durable PTY runtime owner per live session. |
| `crates/cli` | `pohunek`: every command over the control protocol; its `prompt` module is the shared prompt rendering and `link.*` metadata schema. |
| `crates/cli-daemon-tests` | the daemon-coupled integration suites of `pohunek-cli` (test-only, `publish = false`): they drive the real daemon and the real CLI, so `pohunek-cli` carries no dev-dependency on `pohunek-daemon`; see issue #2762. |
| `crates/knowledge` | Knowledge-bundle primitives for the assistant and offline docs. |
| `crates/terminal` | VT screen tracking and attach compositing. |
| `crates/terminal-ghostty-sys` | Safe Rust bindings to the pinned libghostty-vt static library (issue #2538); the only crate allowed `unsafe`, linked by `crates/terminal`'s `libghostty` feature. |
| `crates/netbird` | NetBird status parsing, host resolution, bind validation, and overlay adapter. |
| `crates/overlay-tailscale` | Tailscale status parsing, peer selection, bind validation, and overlay adapter. |
| `crates/overlay` | Provider-neutral overlay contract, configured registry, and per-overlay routing. |
| `crates/hostcheck` | Host environment probes. |
| `crates/xtask` | Workspace automation: docs build/check, TS type generation. `plugin build` is a thin wrapper over the kit crate. |
| `crates/plugin-kit` | `pohunek-plugin-kit`: owner-side plugin kit for plugin repositories: `lint`, `build`, `verify`, `detect-check`, `smoke` and `prove` over one package directory, sharing the isolated-daemon host the `xtask` wrappers use. |
| `crates/assistant` | Assistant launch orchestration: selects a runtime, reads the knowledge bundle from the assistant context package and sends a launch snapshot (launch metadata only), and calls `session.new` over ordinary protocol requests. |
| `crates/platform` | Narrow operating-system contracts shared by the daemon and the session worker: process facts and kernel peer identity, the XDG/socket path contract (`paths`), and bounded owner-private JSON-lines file logging with rotation shared by the processes of one family (`logging`). |
| `crates/service-config` | Typed owner-private `service.toml` and the upgrade preflight and runtime-plan reports shared by the installer, daemon, and worker. |
| `crates/shape-guard` | Dev-dependency-only helpers of the persisted-shape guard tests: key and string-leaf collection, enum registry classification, snapshot comparison, and the `unit_values!`/`data_values!` macros. |
| `crates/test-support` | Test-only helpers: trusted-filesystem fixture roots, hermetic per-test environment, test binary resolution, and bounded readiness waits. |
| `sdk/ts/` | `@pohunek/protocol` (`sdk/ts/protocol`), `@pohunek/sdk` (`sdk/ts/sdk`), `@pohunek/testkit` (`sdk/ts/testkit`). |

### libghostty-vt spike

`spikes/libghostty-vt/` is a measurement spike (issue #2538), not a workspace
member and not in the crate table. It has its own `[workspace]` and
`Cargo.lock`, so no `--all-features` gate of the root workspace builds it, and
nothing in it ships. It answers one question: do the PTY traces Pohunek cares
about replay the same through the current model (`vt100`, as `TerminalTracker`
uses it) and through libghostty-vt?

- **Record.** `record-trace` runs a command in a real PTY in an isolated
  `HOME` and writes a versioned `*.trace` (`src/trace.rs`): one `Output`
  record per PTY read, plus `Resize` records. Scripted sources and the real
  Claude Code recording are in `fixtures/sources/` (`record-all.sh`,
  `record-claude.sh`). Each trace has a `*.expect.toml` of spec-derived
  assertions, each with its source.
  `record-trace --out FILE --rows N --cols N --home DIR [--resize ROWSxCOLS]...
  [--on PATTERN=INPUT]... [--env KEY=VALUE]... [--cwd DIR] [--config FILE] -- COMMAND ...`
  gives the child an empty environment plus `HOME`, the XDG directories under
  `--home`, `TERM`, `LANG`, `PATH` and the `--env` entries. A script that
  prints the config's resize marker and reads a line gets the next `--resize`
  applied and recorded; `--on` writes INPUT (escapes `\r \n \t \e \\`) once
  PATTERN appears in the output since the previous step. The recording fails
  when the child exits non-zero, outlives `record_timeout_seconds`, or leaves a
  `--resize` or `--on` step unused. Every bound and setting is a required key
  of `spikes/libghostty-vt/config/model.toml`.
- **Compare.** `cargo run --manifest-path spikes/libghostty-vt/Cargo.toml --bin spike-report -- --models vt100 --out DIR`
  replays every fixture and writes `report.json` and `report.md`. The report
  (also `--fixtures DIR`, `--config FILE`; `--models vt100,libghostty` needs the
  feature) lists each assertion per model, every cell, row and metadata difference
  between each model pair (trace, record index, row, column), and a repaint
  round trip per model: the model's repaint is fed to a fresh instance of the
  same model and the two screens are diffed. Assertions whose width depends on
  a method and the mode 2027 state are a separate group, and `pohunek-contract`
  assertions cite Pohunek's own code instead of a public specification.
- **Build with libghostty.** The `libghostty` cargo feature of `pohunek-terminal`
  (issue #2538) links a prebuilt static library through
  `crates/terminal-ghostty-sys`, the crate that owns the unsafe FFI, and is off
  by default (no Zig, no C library): `TerminalTracker::new` keeps the vt100
  model, and `TerminalTracker::with_model(ModelKind::Libghostty, ..)` selects
  libghostty explicitly so one build can run both. The library is built as
  described in [libghostty-vt library](#libghostty-vt-library) below;
  `LIBGHOSTTY_VT_DIR=<out-dir> cargo build --features libghostty` links it, and
  the sys crate's `build.rs` never downloads anything and never runs Zig. Kitty
  graphics are compiled out, and the headless terminal installs no reply
  callback. The spike depends on the sys crate instead of its own FFI copy.
- **Measure.** `vt100-scrollback` (`--models vt100,vt100-scrollback,libghostty`)
  is the same parser with the scrollback rows of `config/model.toml`.
  `scripts/measure --target T --ghostty-dir DIR --runner LABEL --scratch DIR --out FILE`
  builds `size-probe` and `throughput` cold in release mode with and without
  the feature, records build wall time, unstripped and stripped sizes, link
  checks (no C++ runtime symbol, static musl, glibc ceiling, macOS `minos`) and
  the median of the configured runs of `throughput` per model and workload (the
  recorded agent trace replayed back to back, and a seeded synthetic flood), with
  the resident memory of the first run. It writes nothing and prints no table
  unless every step succeeded; `--merge` combines per-target files. Its
  settings are in `config/measure.toml`. `throughput --model
  vt100|vt100-parser|vt100-scrollback|libghostty --workload agent|flood
  [--fixtures DIR] [--config FILE]` prints one JSON line; `size-probe [--config
  FILE]` prints one checksum line per linked model. The numbers describe the named runner
  and are indicative.
- **Report.** [libghostty-vt spike report](design/libghostty-vt-spike.md) holds
  the method, the results, the adoption criteria and the recommendation; the
  generated `report.json`, `measurements.json` and `sessiond.json` it cites are
  in `spikes/libghostty-vt/report/`.
- **CI.** `.github/workflows/libghostty-spike.yml` runs on manual dispatch only
  (`gh workflow run libghostty-spike.yml`); a pull request never starts it. It
  builds the library through the shared action below and is not part of
  `ci.yml`.

### libghostty-vt library

The pinned static library (libghostty-vt 1.0.2, issue #2538) is built outside
cargo, by one script from one pin file, so a cargo build never downloads a
tarball or runs a compiler:

- `scripts/libghostty-vt.pin.toml` pins the library version and commit, the
  two tarballs with their sha256 (the source and the dependency bundle), the
  Zig version and its sha256, the signing key, the build flags, the Zig target
  of each Rust target and the size limit of the macOS job. `ZIG_VERSION` and
  `ZIG_SHA256` in `ci.yml` and `pinned-cache-offline.yml` must equal its
  `[zig]` table; `scripts/tests/test_libghostty_vt.py` fails otherwise.
- `scripts/build-libghostty-vt` is the only code that fetches or compiles the
  library. `python3 -I scripts/build-libghostty-vt <rust-target> <out-dir> --tarball-dir <dir>`
  (or `--fetch`) checks `zig version` against the pin, verifies both tarballs,
  and runs an offline `zig build` with a fresh `ZIG_GLOBAL_CACHE_DIR`;
  `--download-tarballs <dir>` only fetches them, `--verify` checks a built
  directory against the pin (version, target, archive size and sha256),
  `--probe-native` rewrites `abi-layout.txt` with the host C compiler for a
  library cross-built on a host that cannot run the target, `--print-pin
  SECTION.KEY` prints one pin value and `--evidence <file>` writes the pin as
  JSON. Locally, install the pinned Zig (the `[zig]` table names its version and
  sha256) and build the target you need into a directory outside the worktree;
  a cold build takes about four minutes.
- `.github/actions/libghostty-vt` (Linux x86_64 runners) is the CI
  entry point: it restores the built library from its cache entry, keyed by
  the pin file, the script, the ABI probe and the target, and on a miss installs
  Zig through `setup-zig`, restores or downloads the two tarballs (their own
  entry), builds, verifies and saves. It exports `LIBGHOSTTY_VT_DIR`. The
  `aarch64-apple-darwin` and `aarch64-unknown-linux-*` libraries are
  cross-built there (the Zig release is an x86_64 Linux binary); the Darwin
  library reaches the macOS jobs as a run artifact through
  `.github/actions/libghostty-vt-macos`, which records the layout of the
  mirrored types natively and verifies the directory, and the Arm64 Linux
  libraries reach the arm runners through
  `.github/actions/libghostty-vt-linux-arm`, which downloads them from the
  producer's evidence artifact and verifies the directory natively.
- **Default build and the vt100 fallback (issue #2538 P3b).** The default build
  of every product crate links the library: `crates/terminal` has
  `default = ["libghostty"]` and `crates/cli`, `crates/daemon`,
  `crates/session-worker`, `crates/xtask` and `crates/plugin-kit` forward it in
  their own `default` (the kit through its own `libghostty` feature, so its
  `daemon` feature alone is the vt100 kit), so locally
  `LIBGHOSTTY_VT_DIR=<out-dir> cargo build` (build the pinned library into
  `<out-dir>` first, as above) links it, and CI provides it through the action.
  The vt100 fallback runs `vt100` 0.18.1: a resize that shrinks the screen
  keeps the cursor row and moves excess top rows into scrollback, `IL`/`DL`
  with the cursor outside the scroll region are no-ops, and dimensions are
  non-zero (`crates/terminal/src/vt100_size.rs` clamps a zero request to one).
  The vt100 product builds with **no Zig and no C library**: `--no-default-features`
  on the whole workspace is the library-free compile, and the shipped fallback
  binaries keep everything that is not the screen model — the
  `terminal-vt100-fallback` lane of `ci.yml` proves
  `cargo build -p pohunek-cli --no-default-features --features embed-agent-skill`
  (the embedded agent skill is not tied to the screen model),
  `cargo build -p pohunek-daemon --no-default-features` and
  `cargo build -p pohunek-plugin-kit --no-default-features --features daemon`,
  plus the dependency trees of `pohunek-session-worker`, `pohunek-cli`,
  `pohunek-daemon` and `pohunek-plugin-kit` holding no ghostty crate.
  Rollback of the default switch is six manifest lines, not one: drop
  `"libghostty"` from `default` in `crates/terminal/Cargo.toml` and in
  `crates/cli`, `crates/daemon`, `crates/session-worker`, `crates/xtask` and
  `crates/plugin-kit` (each consumer forwards the feature in its own `default`,
  so flipping the library crate alone leaves the product — `pohunek-sessiond`
  and the kit's daemon included — on libghostty). The P3a
  `screen_model`/`format_version` wire fields stay and are harmless.
- `.github/workflows/libghostty-vt.yml` (dispatch, pull requests that touch the
  build inputs, and pushes to main, which save the cache entries) runs
  `library (<target>)` for the glibc, musl and macOS targets,
  `offline rebuild (glibc)` (after `library`, in the same run: an online
  forced build first restores the Zig and tarball entries or downloads and
  saves them in the job itself, so the proof does not depend on the cache
  state; then the built library restores, and a forced rebuild runs from
  the cached Zig and tarballs with every download host refused), and
  `macos arm64 (link, minos, size)`, which links the spike's size probe on
  `macos-15` with the release deployment target, checks `minos 14.0` and fails
  when the stripped binary grows by more than `max_stripped_size_delta_bytes`
  of the pin (3 MiB). Since the P3b flip `pohunek-sessiond` itself links the
  library, so the size probe is now only the producer workflow's standalone
  check: on Linux its growth (+1.90 MiB) is slightly above the one measured
  for `pohunek-sessiond` (+1.82 MiB, `report/sessiond.json`).
- Release: `release-build.yml` runs the action in `binaries` and `kit-linux`
  and builds the macOS and Arm64 Linux libraries in `libghostty-cross` for
  `kit-macos`, `rehearsal-macos` and the `binaries-arm` job; `packages` builds
  no Rust at all, because the shared `xtask` of issue #2786 is compiled
  `--no-default-features` once per run. `ci.yml` keeps the `libghostty-darwin`
  id (the reuse machinery pins it) and `release.yml` does the same for
  `stage-macos`. `libghostty-cross` also uploads `libghostty-vt-evidence`, the
  pin as JSON, which `release-evidence.yml` attests with the archives: the
  supply-chain record of the C library, which `cargo audit` does not see.
- `pinned-cache-offline.yml` has a `libghostty-vt` job with the same two
  steps, for `workflow_dispatch` (it is skipped on a pull request, where
  `libghostty-vt.yml` proves the same thing in its own run, after the job
  that saved the entries). `release.files.ghostty.org` is one of its
  refused hosts.
- `scripts/tests/test_libghostty_vt.py` runs the action's miss, hit and forced
  rebuild, and keeps a list of the workflow jobs that run cargo: each one either
  uses the action or is listed as exempt (`EXEMPT_LANES`) or as the vt100
  fallback (`FALLBACK_LANES`, which must NOT use it), so a new lane cannot be
  added without a decision.

Read **[AGENTS.md](../AGENTS.md)** first, then follow its task-specific
instruction routes.
Authoritative design lives in [docs/architecture.md](architecture.md);
the protocol contract in [docs/public-api.md](public-api.md).

## Contributor readiness

A fresh clone needs no maintainer caches and no host changes. Check the tools
of your contribution path and run the fixes it prints:

```bash
git clone https://github.com/zajca/pohunek.git && cd pohunek
scripts/dev-bootstrap --path rust          # docs, rust, sdk, scripts, macos-lint, native; repeatable
scripts/dev-bootstrap --json --path sdk    # one versioned JSON document, for agents
```

The script installs nothing: every failing row names the exact command or
step that fixes it. It needs `python3` >= 3.11 itself (`tomllib`). With an
explicit `--path`, the report also lists that path's focused checks, a
pointer to the final gates, and the CI jobs that hold the evidence this host
cannot produce (`checks` in `--json`).

A documentation, skill or knowledge-source change has its own path:
`scripts/dev-bootstrap --path docs` checks only the Rust toolchain that
`cargo xtask docs check` builds and runs with, so it needs no nextest and no
Hermes interpreter.

Worktrees: `scripts/worktree-new <slug>` creates `pohunek-worktrees/<slug>`
beside the primary checkout on the branch `zajca/<slug>` (`--branch NAME`
picks another). It seeds `target/debug` from the main checkout by reflink
(btrfs/XFS) or not at all: it never falls back to a copy, so on a fresh clone
without a built main `target/`, or on a filesystem without reflinks, it fails
closed and says why. `scripts/worktree-new --no-seed <slug>` accepts a cold
first build instead; a plain clone works as well.

Focused checks per path (`scripts/dev-bootstrap --path NAME` is the source of
this table and prints a note per check):

| Path | Focused checks | CI-only evidence |
|------|----------------|------------------|
| `docs` | `cargo xtask docs check` | — |
| `rust` | `scripts/affected`, `cargo t -p <crate>` | — |
| `sdk` | `bun install --frozen-lockfile`, `bun run typecheck`, `bun run lint`, `bun test`, `bun test sdk/ts/scripts` | `SDK workspace (macOS arm64)`, off macOS |
| `scripts` | `python3 -m unittest discover -s scripts/tests -p 'test_*.py'` (one file: `-p test_<name>.py`); `test_claude_accounts.py` runs the Linux-only shell scenario `scripts/tests/claude-accounts-scenario.sh` against the Claude package's `claude-accounts` and its wrapper | — |
| `macos-lint` | `scripts/darwin-check` | `platform contracts (1/3..3/3, arm64)` |
| `native` | `cargo build --locked -p pohunek-daemon -p pohunek-session-worker -p pohunek-cli --bins -p pohunek-test-support --bin pohunek-test-reaper`, then on Linux `POHUNEK_SYSTEMD_E2E=1 cargo test <suite> --ignored --test-threads 1 --skip privileged_` for each `<suite>` of `-p pohunek-platform --test all -- systemd::`, `-p pohunek-daemon --test all -- systemd_durable_worker::`, `-p pohunek-cli --test all -- service_systemd::`, `-p pohunek-cli-daemon-tests --test all -- setup_host_native::`, `-p pohunek-cli-daemon-tests --test all -- setup_host::`, `-p pohunek-daemon --test all -- supervised_lifecycle::`, `-p pohunek-cli --test all -- service_upgrade::`, then `POHUNEK_SYSTEMD_E2E=1 cargo test -p pohunek-cli --test all -- --test-threads 1 service_config_migration::` (no `--ignored`: its tests run in every lane, and here they get the real bus); on macOS `cargo test --locked -p` each of `pohunek-platform`, `pohunek-daemon`, `pohunek-cli`, `pohunek-cli-daemon-tests` | the other OS's suites, as a `ci-only` row: `platform contracts (1/3..3/3, arm64)` or `real systemd supervision` |

Final gates: run the applicable set once, on the final revision, before
calling the change done: the "Core gate set" of the
[gates skill](../.agents/skills/gates/SKILL.md) (plus its SDK section for SDK
changes), with the [verification guide](../.agents/instructions/verification.md)
as the full inventory.

A check this host cannot run stays unverified. `dev-bootstrap` reports it as
`ci-only` or `unavailable`, never `ok`, and names the CI job whose run is the
evidence; report it the same way, never as a green skip.

macOS: put the rustup proxies (`$CARGO_HOME/bin`, by default `~/.cargo/bin`)
first on PATH so rustup selects the `rust-toolchain.toml` pin, and install bun
at the `.bun-version` pin (`--path sdk` prints the installer). The system
`/usr/bin/python3` is too old for `tomllib`; put a Homebrew or uv-managed
`python3` >= 3.11 first on PATH. `scripts/dev-bootstrap --path native` reports
the launchd `gui/<uid>` domain as `launchd-gui-domain`; run it, and the
launchd suites, from the logged-in GUI session, because an SSH-only session
has no such domain. The `macos-lint` rows are `not-applicable` there:
`scripts/darwin-check` lints natively. The `build macOS tests (arm64)` CI job
runs the `dev-bootstrap` scenarios and this native check on the macOS runner,
and the three `platform contracts (1/3..3/3, arm64)` shard jobs run the lane
tests from its archive.
The `macOS tier packages (arm64)` job runs the macOS tests of the packages the
lane does not, on main and nightly only; `scripts/test-partitions` documents
the selections. The `worker + platform contracts (aarch64-linux)` job
(`worker-contracts-arm`) runs clippy and the nextest suites of
`pohunek-platform`, `pohunek-worker-protocol` and
`pohunek-session-worker`, plus `-p pohunek-cli --test all daemon_packaging` (the daemon-coupled package suites, `hermes_package`, `pi_package`, `codex_package`, `claude_package`, live in `pohunek-cli-daemon-tests`),
natively on an `ubuntu-24.04-arm` runner; the `test selection verdict` gates it
and it skips only on the docs-only path.

## Required checks

The repository has no branch ruleset, so the required set is what CI itself
decides, listed here by the check names of `.github/workflows/ci.yml`. A pull
request head is ready when every check on it is green: a check the workflow
skips by its own paths filter, narrowed selection or docs-only path counts as
passed, and a failing, cancelled or still pending check does not. On the
docs-only path `build tests (nextest archive)` and `real systemd supervision`
skip through the `changes` job's `docs_only` output, without waiting for
`test selection`; the verdict fails the run if the selection does not take
that path too.

- `test selection verdict` is the aggregate. It fails when a test job, a gate
  job, the macOS lane or the Hermes macOS job that the selection requires did
  not pass. It also runs the same-OS duplicate check of the run (see the test
  duplicates paragraph in the verification guide, which is why the tier
  producers `macOS tier packages (arm64)` and the runtime package jobs are
  among its `needs`). Its `needs` are `required jobs (paths filter)`,
  `test selection`, `build tests (nextest archive)`,
  the one fast job (`tests (fast)`, which runs every selected shard and, on a
  narrowed selection, proves that the planned shards hold every selected test),
  the heavy parts (`tests (heavy 1/3, PTY + Hermes)`, `tests (heavy 2/3, PTY + Hermes)`,
  `tests (heavy 3/3, PTY + Hermes)`), `script regressions`,
  `fmt + clippy`, `docs check (schema + drift + source-map + runbooks + secrets +
  release)` (which also runs the file-size ratchet and the snapshot
  append-only check against the merge base),
  `macOS lint from Linux (aarch64-apple-darwin clippy)`,
  `doctests`, `build bins (pohunekd + pohunek-sessiond + pohunek)`,
  `SDK workspace checks (typecheck, lint, unit tests, pack contract)`,
  `SDK workspace`, `cargo-audit (RustSec advisories)`,
  `cargo-shear (unused dependencies)`, `build macOS tests (arm64)`,
  `platform contracts (1/3..3/3, arm64)`,
  `worker + platform contracts (aarch64-linux)`, `macOS tier packages (arm64)`,
  `macOS release daemon build (macos-15)`,
  `pinned Hermes compatibility (macOS arm64, model-free)`, and the
  `pinned Hermes compatibility (model-free)`, Pi, Codex and Claude Code runtime
  package jobs (for their JUnit reports only).
- These jobs decide the pull request by their own result, outside the
  verdict: `package version bump`, `runtime package selection` with
  `pinned Hermes compatibility (model-free)` and the Pi, Codex and Claude Code
  runtime package jobs, `real systemd supervision`, and the paths-filtered
  `TS binding drift (xs check)`, `upgrade from the previous release`,
  `release build`, `cargo-hack (feature powerset)`, `release gate (full test
  set)` (the reusable `gate-tests.yml`, on a pull request that changes the
  gate's own inputs, and nightly), the `release rehearsal`
  jobs, `SDK workspace (macOS arm64)` and
  `macOS package install and upgrade (macos-15)`. The `release rehearsal`
  jobs also skip every pull request from a fork and from Dependabot, so an
  outside contribution that touches the release paths never shows that
  evidence. Workflow YAML supplied by a fork runs only as the approved
  `pull_request` run with a read-only token and no repository secrets. A fork
  head is never dispatched, run through a ref such as `refs/pull/<N>/head`
  or through `pull_request_target` or `workflow_run`, or rerun by an agent in
  this repository. The maintainer reviews the full diff, workflow files
  included, then re-creates the change on a maintainer branch and runs the
  release evidence there (a `tier=nightly` dispatch for the release rehearsal),
  or relies on a later run on `main`: the post-merge `main` run is the main
  tier, while the release rehearsal, the release gate and the other
  nightly-only jobs (`test selection audit (G3)`) get their evidence only from the scheduled nightly run or a
  `tier=nightly` dispatch of `main` or of a maintainer branch. Before a release,
  `scripts/release` requires that evidence on the release commit and, when it
  pushes the candidate, dispatches the missing tier itself.
  The nightly `release rehearsal` also runs `Verify packaged daemon against
  pinned Hermes` on all four Linux daemon archives (gnu and musl, x86_64 and
  Arm64), so a regression in that gate surfaces before the tag. It provisions
  Python, uv and the pinned Hermes source, which is why an ordinary pull-request
  rehearsal skips it; it builds a throwaway catalog and trust anchor, so it does
  not need the signed release catalog, and the tag-triggered Release keeps the
  same gate.

### CI workflow layout

`ci.yml` runs on every push to `main`, every pull request, a daily schedule
(05:00 UTC) and a manual `main`/`nightly` dispatch. A pull request runs the
whole tier unless its diff narrows the test selection; the docs-only path, the
macOS lane gating and the paths filters are described below. Nothing uses
`pull_request_target`, and the `pull_request` activity types are pinned to
`opened`, `synchronize` and `reopened`, so a label edit never restarts a run.

The jobs form one graph:

- `required jobs (paths filter)` (`changes`) classifies the diff: the
  `docs_only` output, the `release` and `release_rehearsal` filters and the
  per-job path filters that every later job reads.
- `test selection` picks the tests the diff can affect and `reuse` looks for
  green legs of a same-tree run; both fail open, so a failed selection or reuse
  runs everything.
- `build tests (nextest archive)` compiles the workspace test binaries once
  into a relocatable archive; `build bins (pohunekd + pohunek-sessiond +
  pohunek)` builds the shipped binaries for the SDK e2e and `hermes-package`,
  and `build xtask` builds the head's `xtask` once.
- The Rust test jobs download that archive instead of compiling:
  `tests (fast)` runs every selected fast shard in one job (and, on a narrowed
  selection, first proves with `scripts/test-partitions check --selection` that
  the planned shards hold every selected test), and the three
  `tests (heavy N/3, PTY + Hermes)` jobs run one part each.
- Every remaining test, lint, doc and package job runs beside them, and
  `test selection verdict` aggregates the run.
- `sandbox VM scenarios` boots the sandbox's machines on an `ubuntu-24.04`
  runner with KVM. A pull request runs it when its diff selects the
  `sandbox_vm` paths filter; pushes, schedules and dispatches always run it. It
  boots the files `scripts/sandbox-vm.pin.toml` pins, uses the distribution's
  bubblewrap for the machines, first requires the provider to report the image's `AppArmor`
  restriction, then loads `crates/sandbox/apparmor/bwrap` and runs the
  provider's scenarios and those of every daemon module that boots a machine
  (an `xtask` scenario holds its filter to them) with `POHUNEK_SANDBOX_E2E=1`, so a scenario that cannot run fails.
  One scenario mounts a file system that never answers, so the job installs
  `fuse3` and checks `/dev/fuse`.
  Ubuntu 24.04 uses the way that binds an opened file: its security update of
  bubblewrap 0.9.0 has `--ro-bind-fd`. The jail scenarios also run the
  path-bound way, with the pinned package the release shipped with and an
  `AppArmor` profile the job writes for that file alone. The machine scenarios
  do not run path-bound there.

A narrowed pull request therefore starts two test-selection jobs (`test
selection` and the verdict) and no separate coverage-check job: the check lives
in `tests (fast)`, where the archive and the selection are already local. The
nightly `test selection audit (G3)` job stays its own job on the nightly tier.

Runner images are pinned (#1731), never `ubuntu-latest`. The archive producer
and every job that consumes its archive run on `ubuntu-26.04`, together, so
they share one glibc; jobs that build or run the shipped binaries stay on
`ubuntu-24.04`, because the acceptance guests carry glibc 2.41 and
`glibc-check` rejects binaries built against 26.04's glibc 2.43. Every other
job stays on `ubuntu-24.04` until a run on 26.04 covers it (a `# not yet run on
ubuntu-26.04` pin marks those jobs).

### When the macOS lanes run

The macOS jobs of `ci.yml` — `build macOS tests (arm64)`,
`platform contracts (1/3..3/3, arm64)`, `macOS release
daemon build (macos-15)`, `macOS package install and upgrade (macos-15)`,
`pinned Hermes compatibility (macOS arm64, model-free)` and
`SDK workspace (macOS arm64)` — run on every push to `main`, every nightly
schedule and every `main`/`nightly` dispatch, and on a pull request only when
the head carries the `macos-gate` label **and** its diff selects the job's
paths filter. The label is necessary, never sufficient: a labelled PR whose
diff matches no macOS path still skips the lanes. The coordinator applies the
label to every PR that touches `crates/terminal`, `crates/session-worker`,
`crates/daemon`, `crates/test-support/src`, `crates/platform`,
`runtime-packages/`, `packaging/` or `.github/`, so the platform-sensitive
work keeps its lane. Independently of the label, a diff that touches only
`crates/*/tests/**` of a lane-owned crate — no `src/` file, manifest, script,
workflow or toolchain file in the same diff — never selects the lane. The
trade: a macOS-only defect in an unlabelled or tests-only PR is found by the
post-merge `main` run, never at the PR gate, and a red `main` keeps priority
one. ([#2599](https://github.com/zajca/pohunek/issues/2599))

The coordinator labels the PR with `macos-gate` **before the first push** (or
right after it and re-pushes): the `pull_request` trigger deliberately excludes
the `labeled`/`unlabeled` activity types, because a label event would cancel
and restart every pull request's full CI on every label edit — that cost is
why the label event is not used. Escape hatch for a PR that already ran
unlabelled: push again (an empty commit or a rebase), or dispatch the `main`
tier for the PR's head. A re-pushed PR run is a full run — pull requests are
not reuse consumers (reuse is push and delta-dispatch only) — so it costs the
whole sweep minus the paths-filtered jobs, and the macOS lane runs in it
because the label is now present.

The `libghostty-vt` workflow (`.github/workflows/libghostty-vt.yml`) is outside
`ci.yml` and outside the verdict. Its checks `library (x86_64-unknown-linux-gnu)`,
`library (x86_64-unknown-linux-musl)`, `library (aarch64-unknown-linux-gnu)`,
`library (aarch64-unknown-linux-musl)`, `library (aarch64-apple-darwin)`,
`offline rebuild (glibc)` and `macos arm64 (link, minos, size)` run on a pull
request that touches the library build inputs (see
[libghostty-vt library](#libghostty-vt-library)) and decide that pull request by
their own result. The release jobs `libghostty-vt for the cross-built targets`
(`release-build.yml`, covering the Arm64 Linux and Apple Silicon libraries) and
`libghostty-vt for aarch64-apple-darwin` (`release.yml`) belong to the release
run.

The nightly `CI budgets` workflow checks per-step and per-job medians over the
newest 30 green `ci.yml` runs per event against `scripts/ci-budgets.json`:
with `--report-issue` it keeps one `ci-budget`-labelled issue per regression
episode current, an exceedance writes the table and adds a comment, while a
recovered night rewrites the body and closes the issue, so the next regression
opens a new issue and comments again. A pull request that makes a budgeted step
faster lowers its budget in the same pull request; raising a budget needs a reason
in its entry.

**Fail fast.** When a cancelling-set job of a pull request run or a
`workflow_dispatch` run of `ci.yml` fails for a deterministic cause, its
`Cancel the run (fail fast)` step (the composite `.github/actions/cancel-run`)
cancels the run, so the jobs that are still running free their runners for
other work. The cancelling set is the jobs in the `test-selection-verdict`
`needs:` list minus the advisory `cargo-audit` and the fail-open
`test-selection` and `reuse` decisions, plus `package-version-bump` and `docs`;
every other job never cancels, and a called workflow never cancels either:
its failure shows as `failure` on the run page. Push runs (`main` drains),
scheduled runs, the advisory `cargo-audit` job and a job that was itself
cancelled never trigger it. An infrastructure failure never cancels either
(issue #2205): a network `uses:` step (`taiki-e/install-action`,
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
annotation (`Fail fast`) names the job that failed first. The annotation
and the job summary sit on the failed job's check run (not on the run page)
and give the job's display name, its job id, a link by check run id and the
step that failed. The name and step come from the jobs API on a best-effort
basis, bounded by `LOOKUP_TIMEOUT_SECONDS` and cut off by a bash watchdog
(the macOS callers have no GNU `timeout`); without them the message falls
back to the job id and the link, and with an empty `job.check_run_id` the
lookup and the job link are skipped (the run link stays). The cancel happens
in every case. The jobs with a relocated checkout copy the `cancel-run`
action out of the checkout first, so every job uses the same script. So a
cancelled job in a pull request run can mean that another job failed first:
open the cancelled jobs and look for the one whose step list has a red step
followed by the executed `Cancel the run (fail fast)` step. The
`test selection verdict` check still runs after the cancel and is red when
a job it waits for failed or was cancelled. A job that hits its
`timeout-minutes` is cancelled by GitHub and does not trigger the step, and
the two selector jobs (`test selection`, `runtime package selection`) do not
carry it, because a failed selection runs everything instead of ending the
run. A fork or Dependabot pull request has a read-only token, so the cancel
call is refused and the run keeps its real failure.

**Delta dispatch and push reuse.** A `workflow_dispatch` run of
`ci.yml` with `tier=main` accepts `delta: true`, and a `main` push reuses green
jobs while the workflow-level
`CI_REUSE_PUSH` kill switch is `"true"` (issue #2204; set it to `"false"` to turn
push reuse off — a tier=main delta dispatch is unaffected). Pull requests are
not reuse consumers: a PR run is always a full run (#2599). The `reuse` job
finds the newest green legs of the previous runs of the same tree from this
repository — pull request runs, prior main pushes, and tier=main delta dispatches,
each within 24 hours, fork runs never — and reuses those green legs (per job, the
newest green leg; a skipped or failed leg is never reused); the reusable jobs those legs name skip instead of running again. A delta dispatch only accepts a source on the same commit (`head_sha == GITHUB_SHA`); a `main` push may
match by recorded tested tree. A failed `reuse` run fails
the verdict, so no job is wrongly skipped. The record names only legs that were green in their source run, and a fail-open run writes an empty record. Reused legs must be
`success` in the source run (a skipped or failed leg is never reused) and
they are looked up by job name with the same `tested-tree-*` record the
evidence script uses, so a renamed job cannot be silently skipped and a
renamed matrix leg falls back to running. The list query is bounded in time
(`created>=now-24h` in the API filter, `per_page=100`); `--dry-run` prints the
consumer event and the decision without writing outputs or a record, for
manual proof. `scripts/ci-reuse`
decides the skip list from `scripts/ci-reuse.json` (the allowlist); the source selection must be `mode == "full"`,
and an ambiguous source runs everything. A full
dispatch (`delta: false`) stays the default, and `scripts/release` keeps
dispatching full runs. A job that `needs:` a reusable
job but that can never run on a tier=main dispatch is not a reuse consumer:
such jobs are listed in `not_dispatch_consumers` with the reason; each such job's own
`if:` restricts it to events that cannot run the dispatch.
`pairs` names a job pair that is reused only together, in either direction:
platform-contracts and hermes-compatibility-macos (see
`scripts/ci-reuse.json`); `scripts/ci-evidence` accepts the union of the evidence
run and the recorded source runs (one per reused job) as evidence for the commit,
and names all of them in its report. `scripts/ci-evidence` re-verifies age against
the evidence run (per source leg) and requires each reused job to be `success`
in its own source run. A nightly or schedule run never reuses;
`cargo-audit` is never allowlisted, because the advisory database changes
independently of the tree. The `docs` job carries the file-size ratchet
and the snapshot append-only check, whose bases are the base commit's and
not the tree's, so it is not
allowlisted either: a push compares against a different base than the reused
pull request did. For the `fast-tests` job the allowlist names the one job
(`tests (fast)`) that runs every shard of a full selection, planned into
`FAST_SHARDS` from the selection's `fast_shards`; such a job is
`selection_dependent`, so a narrowed source never reuses it.

**The push paths filter.** `dorny/paths-filter` on a `push` diffs the event,
`github.event.before..after`, which holds only that push's own commits. GitHub
keeps only the newest pending `main` run (#1209), so a merge whose run a later
push replaced never has a run of its own, and the surviving push's diff can be
missing its files — a docs-only merge replacing a crate-changing one would
filter as docs-only and skip the job the replaced merge required. The `changes`
job therefore bases the filter on the head of the newest usable `main` push
run, chosen by `scripts/ci-push-base` from the run history; that commit is an
ancestor of the event's parent, so the diff covers everything merged since CI
last ran. A run is usable only when it is green (`conclusion: success` — a run
whose `changes` job failed never evaluated the job the filter selects) and
older than the run asking (`run_number` lower, so re-running an older run never
diffs backwards from a newer commit). When the chosen run is this push's own
parent the event diff is already complete and nothing changes. With no usable
run, or an unreadable run history, the filter widens and the powerset is forced
on rather than skipped: running a job that was not required is safe, skipping
one that was required is not. A pull request, the schedule and a dispatch never
take this path.

**Step bounds.** Every step that waits on a network or a local archive has an
upper bound that fails the job with an error. The mold install is always the
`.github/actions/setup-mold` composite (never an inline `apt-get`): curl has
transfer limits, `sha256sum`, `tar` and `mold --version` run under `timeout`,
and each caller sets `timeout-minutes` on the `uses:` step, because composite
steps accept no `timeout-minutes` of their own. Every other `apt-get` step
in a workflow has a step `timeout-minutes` and apt network timeouts.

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
cache quota is shared with rust-cache.

**Offline proof of the pinned cache.** `.github/workflows/pinned-cache-offline.yml`
proves that a pinned item installs from its entry alone: each of its jobs
first puts its entries in place online — it restores every pinned item
exactly like its `ci.yml` site, on the image and Node its key names, and a
miss installs from the real hosts and saves — so the proof never depends on
an entry a previous run saved; the repository cache evicts the oldest
entries under the shared quota, and a proof that read a main-scope entry
went red on a correct pull request when eviction removed it (#2576). The
job then runs `.github/scripts/pinned-cache-offline apply`, which points
every miss-path host (`OFFLINE_HOSTS` in the workflow, the host of every
apt source of the image, and the npm registry of the locked trees) at
loopback in `/etc/hosts` and fails unless each one then refuses a
connection. The items then run again, and the last step requires the `hit`
output of every offline restore (setup-mold, setup-zig and setup-uv forward
the one of their pinned restore); with every miss-path host refused, a miss
fails its install anyway. The `libghostty-vt` job — `workflow_dispatch`
only, skipped on a pull request, where `libghostty-vt.yml` proves the same
thing in its own run — runs the
[libghostty-vt action](#libghostty-vt-library) twice instead: a restore of the
built library, and a forced rebuild from the cached Zig and tarballs. The cache service and `api.github.com`/`codeload.github.com`,
through which the runner fetches the actions nested in the composites, stay
reachable. Run it with `gh workflow run pinned-cache-offline.yml`; on a
pull request it runs only when the workflow or the script changes. The
proof's items, inputs, pins, images, Node source, host list and required hits
stay in step with `ci.yml` and the actions.

Green CI is half of the gate. The other half is the `opus-pr-review:v1` marker
comment authored by `zajca` at the exact head (`high=0` and `medium=0`; the
route is in the [contribution workflow](../.agents/skills/contribute/SKILL.md)),
and an outside contribution is merged only with the maintainer's explicit
approval on top of both.

## Gates

CI treats warnings as errors. This list is the core of the set; the gates
skill and the verification guide linked above are the full, authoritative set.
Run the full set before calling anything done:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features
cargo build -p pohunek-session-worker --bin pohunek-sessiond  # daemon tests spawn it by path
cargo build -p pohunek-test-support --bin pohunek-test-reaper  # TestEnv arms it for every fixture root
scripts/heavy-run cargo nextest run --profile ci --test-threads 16 --workspace --all-features  # the only 16-thread command; never plain cargo tw
cargo test --doc --workspace --all-features  # nextest excludes doctests
cargo build --workspace --release
cargo xtask docs check          # knowledge bundle: schema/drift/secrets/runbooks/prompt-contract shape, doc commands vs the clap tree, crate table, package lists, numeric protocol/schema facts, doc index
```

Before the push, `scripts/guard-pack --base origin/main` runs the pull-request
gates the list above lacks (changelog fragment, package version bump, macOS
test selection for an added `#[ignore`, docs check) and names each failing gate;
an `UNDECIDED` line is a gate only CI can decide (see the gates skill). A diff
that changes a file under `crates/` also carries the table of
`scripts/red-on-old` in the PR body: each regression scenario run on the old
code (the changed non-test files restored to the merge base, in a scratch
worktree) and on the new code (see the `pr-handoff` skill). Each tree
builds every binary a test of another package can start (the test reaper
`pohunek-test-reaper`, `pohunekd`, `pohunek` and `pohunek-sessiond`) whatever
package the scenario runs in, and points `POHUNEK_REAPER_BIN`,
`POHUNEK_DAEMON_BIN`, `POHUNEK_WORKER_BIN` and `POHUNEK_CLI_BIN` at that
tree's own builds, overriding any value the caller exported, so a scenario
on the old tree fails for the behaviour under test, not for a missing
reaper, an unbuilt override or a leaked caller binary. The spawned binaries
are built with the `test-util` feature, the test seams their integration
scenarios drive; a plain build would overwrite them and fail the scenario on
the missing seams. The own-package binaries (`xtask`, `pohunek-plugin-kit`)
are spawned only by their own package's tests, where Cargo sets
`CARGO_BIN_EXE_<name>`, so the script does not build them ahead; it removes
their derived overrides (`POHUNEK_XTASK_BIN`, `POHUNEK_PLUGIN_KIT_BIN` and
the doubled form `bin_exe` derives from the file name) from each tree's
environment, so a caller-exported value cannot outrank
`CARGO_BIN_EXE_<name>` and reach both trees. One table
(`scripts/spawned_binaries.py`) defines the spawned binaries, their features
and override variables for `scripts/red-on-old` and `scripts/affected`,
pinned against `BINARY_OVERRIDE_VARS` in `crates/test-support` by
`scripts/tests/test_spawned_binaries.py`. The table is a property of the
harness, not of the code under test: `red-on-old` loads it once from the
new tree beside the script and builds its rows from each tree's own
sources, so a pull request that adds or changes the table still runs and a
tree without such a binary fails its build step instead of going red.
Every build the script runs is for
the host target only (no `--target` triple).

Routine loops (cargo-nextest profiles live in `.config/nextest.toml`; see the
[verification guide](../.agents/instructions/verification.md) for watcher and
CI-timing variants):

```bash
cargo t                        # all fast tests, no PTY/DB fixtures
cargo t -p pohunek-daemon       # fast tests in one crate
cargo ti                       # fast daemon/client/session-worker surface
cargo tw                       # unfiltered full suite, four test processes
scripts/affected             # the fast loop for the changed crates and their dependents
scripts/affected --print     # its per-file reasons and command; runs nothing
bun test sdk/ts/sdk/test/config.test.ts -t "one case"  # one TypeScript test file, name pattern
bacon                          # watcher: profile-fast nextest loop (bacon.toml)
python3 scripts/test-partitions run cli    # exact CI shard (core/daemon/cli/heavy)
python3 scripts/test-partitions run heavy --part 1/3  # one heavy part: the only K/N form CI runs
python3 scripts/test-partitions check      # verify all tests belong to exactly one shard
python3 scripts/test-partitions check --parts 3  # also prove the 3 heavy parts hold the heavy list once
# macOS only, from a nextest archive: `check-macos` (`--scope lane` for the PR lane archive) and `run-macos` (PR lane), `run-macos-tier` (main/nightly); see verification.md, Fast loops
scripts/ci-timings compare --baseline 2026-09-14..2026-09-16 --current 2026-09-20..2026-09-21 \
    --event pull_request --conclusion success   # reproduce CI timing evidence
scripts/stress-run --deadline 45m -- cargo nextest run -p pohunek-daemon --stress-count 100 -E 'test(/profile_freeze_tests/)'  # reproduce a timing failure under pinned CPU load (build first with --no-run)
scripts/stress-changed-tests --base origin/main --count 50 --deadline 45m --profile heavy  # stress the tests this diff adds or changes
scripts/stress-changed-tests --base origin/main --count 50 --deadline 45m --profile heavy --slow-runner  # plus the slower macOS runner: 3 pinned CPUs, every fsync/fdatasync delayed by 8.3 ms (ptrace-sensitive tests from scripts/stress-slow-runner-untraced.json run pinned but untraced, reported as NOT SLOWED <binary_id> <name>)
```

The local aliases build no `--all-features`: the loop needs the default
features plus the ones each crate's own dev-dependency enables (`test-util` of
the cli, the daemon and the session worker, `protocol` and `agent-skill` of the
knowledge crate, `libghostty` and `fault-injection` of the ghostty bindings,
`catalog` of the test support), because a narrowed `-p` run would otherwise be
green with its feature-gated tests not compiled. The flag added
`pohunek-protocol/ts`, whose export tests write unformatted copies of the
TypeScript bindings into the git-ignored `crates/protocol/bindings` on every
run; the committed bindings belong to `cargo xtask ts generate`, which formats
them through Bun, and CI keeps building every feature.

On Linux the link needs no repository configuration: rustc's default linker for
`x86_64-unknown-linux-gnu` is already its bundled `rust-lld`. CI passes
`-C link-arg=-fuse-ld=mold` in its own `RUSTFLAGS`; linking the same incremental
CLI test build through mold on a development host measured slower (8.4-9.2 s
against 7.4-7.9 s), so the local loop leaves the choice to the toolchain and a
machine without mold needs no change.

### Deterministic transport simulation

Protocol-level races between `pohunekd` and `pohunek-sessiond` are exercised over an in-memory duplex transport (`pohunek_worker_protocol::sim`, gated behind `test-util` and compiled out of release binaries). All simulation scenarios run with `retries = 0` under a paused current-thread Tokio runtime and verify double-run determinism of the normalized `FrameTrace`.

- Fast protocol scenarios (`runtime::sim_tests::`, no PTY children) run in `profile.fast`:
  ```bash
  cargo nextest run -p pohunek-daemon --lib -E 'test(/^runtime::sim_tests::/) and not test(/^runtime::sim_tests::adoption::/)'
  ```
- Adoption and reconnect scenarios (`runtime::sim_tests::adoption::`, real idle `hold` PTY child) run in `profile.heavy` with `retries = 0`:
  ```bash
  cargo nextest run --profile heavy -p pohunek-daemon --lib -E 'test(/^runtime::sim_tests::adoption::/)'
  ```
- Reproducing a failure: every failure prints `PHSIM_SEED=0x...` (also accepted via the `SEED=` alias), the serialized JSON `FaultPlan`, and the tail of the normalized `FrameTrace`:
  ```bash
  PHSIM_SEED=0x2640cafe cargo nextest run -p pohunek-daemon --lib -E 'test(=runtime::sim_tests::lease_is_released_after_mid_frame_controller_cut)'
  ```
- Manual seed exploration (not run in PR CI): set `PHSIM_SEEDS=<N>` to sweep `N` derived seeds.

A seed guarantees the same `FaultPlan`, the same frame-indexed chunking and scheduling decisions (`step_hash`), the same normalized `FrameTrace`, and the same pass/fail verdict. Real kernel socket buffers, `SIGSTOP`/`SIGCONT` process stops, cross-version N-1 worker binaries, OS process-identity proofs (`/proc`, `SO_PEERCRED`), and systemd/launchd supervision remain on real processes and sockets outside `SimNetwork`.

### Heavy runs

The full-suite nextest gate above runs through `scripts/heavy-run`, a
slot-scoped wrapper: `slots` flock slots, the slot directory itself as the
per-run `TMPDIR`, the command as a named `systemd-run --user` scope with
`MemoryMax`, then a scope stop, a slot sweep and the lock release. The
fixture root must be a size-limited tmpfs, or this load pattern lands on
disk (the 2026-10-13 metadata incident): the `/r` host mount is a tmpfs with
`size=8G,mode=0700,uid=1000` (`/etc/fstab`, every `<tmpfs_root>/<slot>` at
most 9 bytes per `scripts/test-partitions` `RUN_BASE_MAX_LENGTH`). Without
the wrapper and
the mount, 16 threads were never measured: do not raise the count on plain
`TMPDIR`. 16 is sized for that host fixture root; CI shards still run on 4
vCPUs with their profile defaults.

**One run of a heavy command at a time.** Start a heavy command only when no
earlier run of the same tests is still live. The wrapper bounds one run (a
slot, a cgroup `MemoryMax`, a per-run `TMPDIR`), not two: a second full-suite
run doubles the worker, session and memory load the same host must carry, and a
hung first run keeps every test daemon and session it started until nextest
terminates it. Before a retry, check for a live run -- `pgrep -af 'cargo
nextest run'`, and a slot is free when `flock -n
"$lock_dir/pohunek-heavy-slot-<n>.lock" true` succeeds -- and read the earlier
run's result or wait for it to end. A retry started beside a live run is never
evidence: its result says nothing about a clean host ([issue 2581](https://github.com/zajca/pohunek/issues/2581)).

The wrapper takes no defaults; it reads the required config file
`${XDG_CONFIG_HOME:-$HOME/.config}/pohunek/heavy-run.conf` with one
`key=value` per line:

```ini
slots=2
lock_dir=/var/tmp
memory_max=8G
tmpfs_root=/r
poll_seconds=10
require_tmpfs=true
```

`slots` is the number of flock slots; `lock_dir` holds the
`pohunek-heavy-slot-<n>.lock` files; `memory_max` is the `MemoryMax` of the
per-run scope; `tmpfs_root` parents the per-slot `TMPDIR` as
`<tmpfs_root>/<slot>`; `poll_seconds` is the wait between slot acquisition
attempts; `require_tmpfs=true` fails when `tmpfs_root` is not a tmpfs mount.

Requires cargo-nextest >= 0.9.131 (`flaky-result`) and Python >= 3.11
for the shard helper. `profile.fast.default-filter` is the cost boundary;
`scripts/test-partitions` subdivides it by package ownership, with an exact
complement for heavy tests. Whole fixture-owning modules stay heavy: real
PTY/worker lifecycle, PostgreSQL, Hermes subprocess suites,
and nested Cargo integration checks. Fast includes short filesystem, mock-socket,
and CLI integration tests; `--lib` alone is **not** a cost boundary.

A repeated gate run on an unchanged tree can skip the command through
`scripts/gate-receipt run` (see the "Receipts" section of the gates
skill); the receipt is local convenience, never CI evidence.

The `pohunek-cli` Hermes tests also need a test interpreter that stands in for
the pinned Hermes runtime: a canonical Python >= 3.10 that imports `yaml`, owned
by you or root with no group/other write bit on the file or any parent
directory. A distribution interpreter qualifies once PyYAML is
installed; the stock macOS `/usr/bin/python3` (3.9) and shared-tree Homebrew or
framework Pythons do not. Without it those tests fail with "no usable test interpreter",
never skip. Run `scripts/dev-bootstrap`: it checks `POHUNEK_PYTHON_BIN` (or, when
unset, `python3` on `PATH` and `/usr/bin/python3`) and prints the uv commands,
mirroring the CI step in `.github/workflows/ci.yml`, that install a private
CPython 3.12 with PyYAML and the `export POHUNEK_PYTHON_BIN=...` line to keep in
your shell profile.

CI installs uv only through `.github/actions/setup-uv`. The composite downloads
the pinned uv release archive from its GitHub release, checks it against the
SHA-256 committed in the action before extracting, and puts it in the runner
tool cache; `astral-sh/setup-uv` then finds that exact version there, so no job
fetches the uv version manifest. Raising the pin means changing `UV_VERSION`
and the four checksums of `uv-<target>.tar.gz.sha256` together.

CI runs one fast-tests job that runs every selected fast shard, three heavy
matrix parts and a separate
script-regressions job without waiting for
Clippy or release builds. The fast job downloads the archive once, runs the
shards one after another from that extract and reports every shard that failed
at the end; the subsequent shards reuse the extraction through the provenance
record of `scripts/test-partitions`. Each heavy part runs its `hash:K/N`
partition from
the archive. Before that, part 1 proves on the whole tree, ahead of any
narrowing, that every discovered test is in exactly one shard and that the
union of the parts is the heavy shard (`check --parts N`); heavy parts use
four test processes and the real worker binary. The full `ci`/`local` profiles remain unfiltered. Existing ignored tests retain
their opt-in status. The fast job uploads one JUnit artifact holding a report
per shard, so a report always names the shard that wrote it; sequential local
fast shards overwrite `target/nextest/ci/junit.xml`, while heavy
writes `target/nextest/heavy/junit.xml`. The runtime package jobs run their
`<runtime>_package` binary with `--run-ignored all` under the `package` profile
(one test at a time, no retries, no fail-fast, a hung test killed after two
minutes) and upload `target/nextest/package/junit.xml` as
`package-junit-<runtime>`, also when the tests fail. Each release evidence row
writes the wall clock and outcome of its consumer run as a one-testcase JUnit
report, `junit-<runtime>-<target>.xml`; the row job of each runner uploads its
rows' reports as `matrix-junit-<runner>`. `scripts/ci-timings junit` reads all of
them.

The official runtime package jobs (`pi-package`, `codex-package`,
`claude-package`, `hermes-package`) take their pull-request selection from
`cargo xtask package affected [--base REF] [--json]`, which the
`package-selection` CI job runs against the pull request's base commit. It
collects changed files like `cargo xtask affected` (committed diff against the
merge base, staged, unstaged, untracked) in the Git repository of the working
directory. A file below `runtime-packages/<p>/` or `compat/<p>/` selects package
`<p>`; prose (`docs/` outside `docs/knowledge`, `changelog.d/` fragments, root `*.md`, the GitHub issue
forms and pull request template) selects nothing; every other file (including
`compat/<d>/` of a `<d>` without a package directory) and every file a Rust source
embeds with `include_str!`/`include_bytes!` (for example
`compat/codex/subagent-hooks.json`) is a core change that selects every package.
The official packages are the directories under `runtime-packages/`. `--json`
prints `{"core_changed": bool, "packages": [...]}` on stdout and the per-file
reasons on stderr; any Git or file-system failure exits non-zero with nothing on
stdout. The selector then downloads the signed runtime catalog, the
attestations and the package archives of the GitHub Release `v<workspace
version>` (never "latest") with `gh release download` and the run's read-only
token into `$RUNNER_TEMP`, outside the checkout (the step holding the token runs
no checkout code; the workspace version is read in the step before), and runs `cargo xtask package
baseline --anchor packaging/runtime-catalog-anchor.json --json` on them (see
"Release baseline" in
[runtime package archive](knowledge/concepts/runtime-package-archive.md)). A
package is selected when the core changed, the package changed, or its
baseline is not `verified`; so a pull request skips a package only when the
package and the core are unchanged and the signed release proves the package's
bytes, lock and fixtures. A failed download, or one that runs longer than
the workflow's `PACKAGE_BASELINE_FETCH_TIMEOUT`, leaves the directory empty, every
package is `missing` and every package job runs, while the selector stays
green; only an unreadable checkout (the verifier exits non-zero, or verdicts of
another release or of an unknown shape) fails the selector. Between a version
bump and its release no baseline exists, so every package job runs. A package
job skips only when the selector succeeded and reported its package as `false`;
a failed selection, and push, schedule and dispatch runs, run every package
job. Cache state never enters a package job's condition.
Each package job builds its archive with `cargo xtask package build
--evidence-dir` and uploads the builder evidence (checksum, manifest projection,
provenance input, compatibility vector; see
[runtime package archive](knowledge/concepts/runtime-package-archive.md)) as
`package-evidence-<runtime>` right after the build, so it survives a failing
test run. When the selector verified the package's baseline, the job then
requires the SHA-256 of the archive it rebuilt to equal the baseline digest
(`<p>_baseline_digest`); the selector rebuilt the same commit with the same
builder and found the released digest, so a difference means the package build
is not reproducible and fails the job. The release build passes `build-packages` a separate evidence
directory and uploads it as `package-evidence`, which no release job downloads.

The target is fast feedback in about two minutes for routine changes, not a
promise for cold builds or the complete required CI suite. Review JUnit execution
times separately from compile/setup time; validating the 90%-of-changes target
requires representative CI history. When adding a costly fixture, update the
cost filter, run the partition coverage check, and measure the fast loop again.

SDK workspace:

```bash
bun install --frozen-lockfile
bun run typecheck && bun run lint && bun test
```

`bun run typecheck` is one command: `tsc -b` over the composite (source-only)
`protocol → sdk → testkit` graph (incremental via
`.tsbuildinfo` in each `dist-types/`), then the standalone checks — the SDK
release scripts and the per-package `test/tsconfig.json`
projects — run concurrently. Tests stay out of the composite graph because
their imports of sibling packages resolve to `.ts` sources and would otherwise
be pulled into non-referenced projects (and form reference cycles). Each
package also supports `tsc -b` on its own (`cd sdk/ts/sdk && bun run typecheck`,
which also typechecks that package's tests). Per-package `dist-types/` output
is git-ignored.

Stale per-branch Cargo target isolation directories (`target/<name>` shaped
like a Cargo target dir, untouched for 30+ days) are removed with:

```bash
scripts/cargo-sweep-targets --dry-run   # preview
scripts/cargo-sweep-targets --days 30   # delete; --cron prints a monthly line
```

Only entries shaped like Cargo target dirs are deleted. `target/debug`,
`target/release`, nextest/doc scratch dirs, manual `pohunek-eval`
transcripts, `doc`/`package` output, and cross-compile triples are kept, and
a `--target-dir` that is not a Cargo target dir refuses to run.

A protocol change is not done until the generated TypeScript types match. The
generator formats what it emits, so generation needs the Bun workspace
installed (`bun install --frozen-lockfile` once in the repository root, as for
every SDK command):

```bash
cargo xtask ts generate   # regenerate sdk/ts/protocol/src/generated/**
cargo xtask ts check      # CI gate
```

`cargo xtask ts generate` runs `ts-rs` over the protocol types, writes the SDK
scaffolding (method map, event union, constants) itself, and then formats the
directory through `sdk/ts/scripts/format-generated.ts`, which applies
`.prettierrc.json` with the `prettier` pin of the root `package.json`. That step
is the only source of the committed layout, so the Rust emitter's own spacing
is not authoritative and the generated files are never hand-edited. `cargo xtask
ts check` formats its scratch copy the same way, so a changed Prettier pin or
configuration fails the gate like a stale binding does.

## Release consumer suite

`crates/cli-daemon-tests/tests/release_consumer.rs` drives ONE runtime per invocation,
entirely out of process, through the exact released binaries. It is what a
release row and the archive smoke run, and it produces the consumer report that
`cargo xtask compat attest` consumes. It never links the daemon and never looks
at `target/` or the source tree, so it runs as a prebuilt executable
(`cargo test -p pohunek-cli-daemon-tests --test release_consumer --no-run`).

Four inputs are mandatory and absolute, with no fallback to `CARGO_BIN_EXE_*`;
the smoke inputs are required only in smoke mode. A missing, empty, relative or
non-regular value (a link counts as non-regular) fails naming the variable:

| Variable | Meaning |
| --- | --- |
| `POHUNEK_CONSUMER_BIN_DIR` | directory with `pohunek`, `pohunekd`, `pohunek-sessiond` (and `runtime-catalog-anchor.json` in smoke mode) |
| `POHUNEK_CONSUMER_RUNTIME` | runtime id to exercise (`pi`, `codex`, `claude`, `hermes`, ...) |
| `POHUNEK_CONSUMER_PACKAGE` | package archive from `cargo xtask package build` |
| `POHUNEK_CONSUMER_REPORT` | where the report is written after success |
| `POHUNEK_CONSUMER_CATALOG` | optional; selects smoke mode |
| `POHUNEK_CONSUMER_STAGE_BIN` | required in smoke mode; verified stage's `bin` directory, also first on `PATH` |

With no `POHUNEK_CONSUMER_*` variable set the test skips, which keeps a plain
`cargo test` green. Once any is set, every missing prerequisite (an input, the
upstream on `PATH`, a driver) is a failure, never a skip. A stale report is
removed first, and a failed run leaves none. A report path that is, or aliases
(same path, hard link, symlink, parent-directory symlink), the package, catalog,
anchor or a release binary, or whose `.partial` temporary file does, is refused
before anything is deleted or written; a relative input is resolved against the
working directory for this check, so an input that validation will reject is
protected too. The stale report is removed after that check and before the
inputs are validated, so a run that fails early never leaves the report of an
earlier run behind. Executables are staged through
`pohunek_test_support::fs`, which keeps a write descriptor out of sibling
threads' children (no `ETXTBSY`). Every subprocess the suite waits on (the upstream
and staged `--version` reads, each CLI call) runs in its own process group with
a deadline and a bounded output collection; an overrun kills the group and
fails naming the program, so a hung upstream or a background child holding the
pipes cannot stall a prebuilt executable.

- **Row mode** (no catalog): the harness generates a throwaway Ed25519 root,
  places its anchor beside the copied daemon and signs a schema 2 catalog
  authorizing exactly the given archive for the daemon's own release version.
  The release block and attestation digests of that catalog are placeholders,
  because the real attestation does not exist until this run has produced its
  report. A release row calls it with the binaries extracted from the just-built
  daemon archive, the archive from `cargo xtask package build`, and the locked
  upstream on `PATH`.
- **Smoke mode** (`POHUNEK_CONSUMER_CATALOG` set): nothing is generated. The
  signed catalog is used as given and the archive's own anchor is copied
  byte for byte beside the daemon, so the official install is judged by the
  bundle's real trust. The network-isolated archive smoke calls it this way.

What a run does: copies the three binaries into
`<tmp>/prefix/libexec/pohunek/<version>/` (the installer layout; the version is
what `pohunekd --version` and `pohunek --version` both report) and hashes them;
starts `pohunekd` as a subprocess (worker supervision as direct children) in a
hermetic XDG environment with the upstream's directory in front of `PATH`;
verifies that the daemon and the worker execute the layout copies and that the
executed image hashes to the installed bytes (on Linux through `/proc/<pid>/exe`,
on macOS through the host process inspector); runs
every command as the layout's `pohunek` subprocess: `plugin install --catalog`,
`plugin list`/`inspect` (official, enabled, selected), the driver's
`integration install` when it has one, `host inspect local`
(the daemon's version probe must report a supported release equal to a direct
`<upstream> --version` read with the package's own probe grammar), one session
against a loopback model stub through ready, input, working, idle, stop and
resume (after the resume a second prompt is sent and the model stub must see
the first prompt and its reply in that turn's request, which proves the
upstream restored the conversation; where the runtime re-reports through its
hook, a new reporter must appear), then removes the sessions, stops the daemon with SIGTERM and requires
a clean exit and no remaining pohunek process. The bin dir and the layout are
re-hashed before the report is written.

The report (`schema`, `runtime`, `package_digest`, `upstream_version`,
`suite_version`, `executables`) carries the version the daemon actually probed,
the suite version of the `compat/matrix.json` this executable was built with
and the SHA-256 of the three executed images, not strings from the lock.

Prerequisite of the guard scenarios: this build's `pohunekd`, `pohunek-sessiond`,
`pohunek` and `pohunek-test-reaper` must exist beside the test profile, as for the other
daemon-backed tests (`cargo build -p pohunek-daemon --bin pohunekd`, `cargo
build -p pohunek-session-worker --bin pohunek-sessiond`, `cargo build -p
pohunek-cli --bin pohunek --features pohunek-cli/test-util` and `cargo build -p
pohunek-test-support --bin pohunek-test-reaper`; CI builds every binary first,
and the failure message names these commands). They fail rather than skip when
a binary is missing.

Guard scenarios (`guards::*`) run in the default test run without an upstream or
a model: the input contract, a swapped binary or bin dir, an executable outside
the layout, an archive the catalog does not name (typed `package_untrusted`), an
upstream version outside the package's range, smoke-mode anchor handling. They
use this build's binaries through an explicit `target_bin_dir` helper, so a run
that executes a prebuilt test executable on a machine without that build
selects the suite by name (`the_release_binaries_serve_the_runtime_out_of_process`).

Adding a driver (for one of the four official runtimes; a new plugin lives
outside this repository): a `runtime-packages/<runtime>/` directory without an
entry in `DRIVERS` (`crates/cli-daemon-tests/tests/support/release_drivers.rs`) makes the
suite fail with a message saying so. An entry names the runtime id, how its
screen shows readiness, the marker that makes the model stub hold a reply (none
when the stub holds every reply until the gate opens), which integration reports
the conversation id (none, a hook that `integration install --profile` registers
in the profile's config home, or the Hermes operator plugin), whether the
resumed process reports itself again, a `prepare` function that writes the
upstream's hermetic configuration (throwaway home or config directory, the
loopback stub as its only model endpoint, every update, telemetry and
marketplace switch off) and returns the profile `[env]`, and the text of the
reply as it appears on screen. Reuse a stub from
`crates/cli-daemon-tests/tests/support/` (the per-runtime drivers and their
model stubs) or `crates/cli/tests/support/` (the supports shared with the CLI
suites, cross-included from there), or add one beside them. Drivers exist for
`pi`, `codex`, `claude` and `hermes`.

The Hermes driver writes a private Hermes home whose only model provider is
the loopback endpoint of `crates/cli-daemon-tests/tests/support/hermes_provider.rs` (the
one the Hermes package tests use), with every other request going to that
endpoint as a fail-closed proxy, and sets `PYTHONDONTWRITEBYTECODE=1` and
`HERMES_DISABLE_LAZY_INSTALLS=1` in the profile. The endpoint accepts at most two
discovery rounds in total (the pinned release sends one per process) and at
most two turns, and holds every completion until the gate opens. After the package install the scenario runs
`integration install --agent hermes --hermes-home <home> --hermes-bin
<resolved upstream>` (the CLI refuses a path with a link component, so the
stage's `bin/hermes` link is resolved) and requires the install and `integration
status` results to report `provenance` `source=package` with the archive's
package id and digest, so the operator plugin comes from the installed
package. The plugin hook reports the conversation id, the session resumes by
it, and the resumed process reports itself again. The upstream is a
provisioned stage (`cargo xtask compat stage-upstream --runtime hermes`); a
used stage is not stable, so every run starts from a pristine copy that
`compat verify-stage` accepted.

CI runs the Hermes driver in row mode in the `hermes-package` job, after the
real Hermes session test: it restores and verifies the pristine stage, builds
the consumer with `scripts/release-workflow/build-consumer`, and runs it the
way `run-row` does (a scrubbed environment, the stage's `bin` first on `PATH`,
a short root outside any Git checkout) against the default-feature binaries the
job built, copied aside before a later cargo step rebuilds `target/debug`, and
the archive the job built from `runtime-packages/hermes`; the report must name
that archive's digest. The release rows and the archive smoke run the same
driver on the release binaries and the released Hermes package.

## Archive smoke

`packaging/smoke-archive` proves that a final daemon archive from `cargo xtask
release assemble` serves every official runtime with no network and no source
tree. It runs the prebuilt consumer executable in smoke mode, once per runtime:

```sh
scripts/release-workflow/build-consumer "$RUNNER_TEMP/consumer"   # consumer + reaper
packaging/smoke-archive \
  --archive <bundle>/pohunek-daemon-<v>-<target>.tar.gz \
  --stage <stage-dir> \
  --consumer "$RUNNER_TEMP/consumer/release_consumer" \
  [--runtime <id>]... [--isolation auto|userns|sudo|sandbox]
```

The consumer's `TestEnv` arms the test-owner reaper and resolves it beside the
test executable, so `pohunek-test-reaper` must sit beside the `--consumer`
executable (`build-consumer` copies it there); `smoke-archive` fails when it is
missing and carries it beside every consumer copy (`$work/consumer` and, in the
sandbox leg, `$inputs/consumer`). A bare `cargo test --no-run` path does not
work: the reaper is not next to that executable.

`<stage-dir>/<runtime>/` is the staged upstream of each runtime: an npm prefix
with `bin/<binary>` and a `STAGE.sha256` digest list. The runtime set is data:
it is the `runtime/packages/*.tar.zst` the archive ships, and a shipped package
without a staged upstream is a failure, not a skip (`--runtime` only restricts
the set). Steps, each fail-closed:

1. Refuse an archive with absolute, `..`, link or special members, extract it
   into a private temp directory, run the archive's own
   `packaging/verify-archive`, and require the catalog and every package to be
   covered by `MANIFEST` and every package to match its catalog digest.
2. Enter a fresh network and PID namespace, bring loopback up and assert that
   loopback is the only interface and that no default route exists. A process
   that outlives a consumer run fails the run and dies with the namespace.
3. Inside the namespace verify each stage with `sha256sum -c STAGE.sha256`
   (every file listed, no link leaving the stage).
4. Run the consumer copy from a temp working directory with `PATH` =
   `<stage>/<runtime>/bin` + the system node directory, a hermetic
   `HOME`/`XDG_*`, and only the `POHUNEK_CONSUMER_*` variables, pointing into
   the extracted archive (`POHUNEK_CONSUMER_CATALOG` is the archive's signed
   catalog, so its own anchor is the trust). The consumer requires its resolved
   upstream executable to be the entry from `POHUNEK_CONSUMER_STAGE_BIN` and
   to remain inside that verified stage.
5. Require each report's `package_digest` to equal the catalog entry's digest
   and its `executables` to equal the SHA-256 of the archive's binaries.

Isolation strategies, chosen at run time (`--isolation` forces one): `userns`
(`unshare --user --map-root-user --net --pid`, needs unprivileged user
namespaces, which Ubuntu 24.04 blocks through AppArmor unless
`kernel.apparmor_restrict_unprivileged_userns=0`) and `sudo` (`sudo -n unshare
--net --pid`, loopback raised as root, then the invoking uid/gid is restored
with `setpriv` and all capabilities dropped). If neither works the script
fails; there is no un-isolated fallback. It needs Linux, util-linux `unshare`,
iproute2 `ip`, `jq` and `node` on `PATH`.

On macOS, the `aarch64-apple-darwin` daemon archive runs the consumer under
`sandbox-exec` as a throwaway local user, created per run with a random uid
40000-59999 via `dscl` and deleted afterwards. Passwordless `sudo -n` is
required; without it the smoke fails closed after archive and stage validation,
with no same-user fallback. The sandbox profile denies network
egress except loopback IP and unix sockets under the run's own work root, socket
root and the throwaway user's Codex socket directory. A positive probe proves
TCP/HTTPS egress fails, loopback works, and both a permission-protected and a
world-connectable host socket are unreachable. The leftover-process check is
weaker than a PID namespace (#1010).

What it proves: the released bytes, catalog and anchor, the staged upstream
and the packages work together offline, and the consumer saw no path of the
checkout (stage and temp paths inside the checkout are refused, the consumer
executable is copied out of `target/`). The script itself comes from the
checkout and runs outside the namespace until step 2. Linux archives run in a
namespace, the Apple Silicon archive in the sandbox above, and other targets
are not covered. The consumer's temp root is kept short (`/tmp/pks.XXXXXX/t`)
because the suite refuses a `TMPDIR` that makes its socket paths too long.

Scenarios: `python3 -m unittest scripts.tests.test_smoke_archive` (synthetic
archive and stub consumers; the `sudo` scenario is skipped where `sudo -n` is
unavailable; on macOS the scenarios that need the isolated run are skipped
without passwordless sudo, and the rehearsal's macOS scenario job
(`release-smoke-scenarios.yml`, called by `ci.yml` before the rehearsal build,
so it never waits for the bundle) runs them with
`POHUNEK_SMOKE_TESTS_REQUIRE_ISOLATED_RUN=1`, so they cannot skip there).

## Benchmarks

The hot paths named by the Rust guideline M-HOTPATH (`.agents/rust-guidelines/08_performance_guidelines.md`)
are measured with Criterion harnesses under the owning crate's `benches/`
directory. The first harness is `crates/session-worker/benches/output_push.rs`
for `OutputHub::push`, the per-PTY-read hot path of the worker output relay
(issue #2247). The harness was added as a Criterion `benches/` target instead
of an `xtask` command because Criterion owns the warm-up, sampling and
outlier-aware statistics that make a per-read cost stable and comparable
across runs, while an `xtask` command would only re-implement them; plain
`cargo bench` runs it with no daemon or fixture environment.

```bash
cargo bench -p pohunek-session-worker --bench output_push
```

The default build links the `libghostty` screen model, so export
`LIBGHOSTTY_VT_DIR` for the build exactly as for a test build. The result is
only comparable on the same machine: record the host (CPU model, core count),
the commit and the command with every number. CI never gates on timings —
benchmarks are local evidence.

A change that touches a measured hot path attaches a before/after run of the
relevant harness to its pull request (after `main` and after the change, same
machine); a run the author cannot reproduce is not attached. The allocator
and CPU-time view of the same output path stays in the ad hoc measurement
binary `crates/session-worker/tests/output_path_cost.rs`, run by hand with
`cargo nextest run --release -p pohunek-session-worker --test all -E
'test(/^output_path_cost::/)' --run-ignored only --no-capture`.

The keystroke echo latency of a remote attach under an output flood (issue
#2537) is measured by a hand-run scenario in the daemon suite:

```bash
cargo nextest run --release -p pohunek-daemon --test all -E 'test(/^remote_echo_latency::/)' --run-ignored only --no-capture
```

It drives the real remote-attach path of the daemon through a user-space
throttling proxy (a token-bucket bandwidth cap plus a fixed per-chunk delay,
the unprivileged equivalent of `tc netem`), floods one session with output,
types into it and prints the keystroke-to-echo latency next to the idle
baseline. It needs the built worker binary (`cargo build -p
pohunek-session-worker --bin pohunek-sessiond`) and runs on loopback only.

Recorded in three full runs at 124466eb5 on an idle AMD Ryzen 9 9900X
(Linux 7.3.6-arch1 x86_64, rustc 1.99.0) over the 1 MiB/s-per-direction,
20 ms-per-chunk link (30 idle and 10 flood marker keystrokes after an 8 MiB
flood warm-up): the idle baseline echoes in 43-46 ms (per-run minimum 43-44
ms, median 44 ms); under the flood the per-sample minimum was 7723-7781 ms,
the per-run medians 8260-8758 ms and the per-run maxima 11232-11652 ms
(11.2-11.7 s). Each timed keystroke is a nonce-indexed per-sample marker
token `Q<run nonce>-<sample index>Z` matched contiguously in the bytes
received after the send, and a sample below the 2 x LINK_DELAY floor fails
the run, so a repaint carrying an earlier sample's echo can never end a
sample early; earlier runs that posted 39-671 ms (or a 244 ms minimum) flood
values matched such stale bytes and under-reported. Only a wedged attach is
bounded (120 s); no per-keystroke latency bound is asserted.

## Conventions that matter here

- **Rust guidelines are mandatory.** The Microsoft Pragmatic Rust Guidelines
  are vendored at `.agents/rust-guidelines/`; read the relevant files before
  touching any `.rs` file (`SKILL.md` is the index).
- **Typed errors** (`thiserror`) per crate; no bare catch-alls. Library crates
  `#![forbid(unsafe_code)]`.
- **Config fails fast** — required values are validated at load; no silent
  defaults. No hardcoded magic values.
- **Secrets never enter code, logs, errors, or agent context.** Keyring
  references only; `gh` output is redacted before it can reach an error.
- **Protocol ripples**: touching `crates/protocol` means updating `client`,
  `daemon`, `cli`, the generated TS types, `docs/public-api.md`,
  and the `docs/knowledge/` bundle in the same change.
- **Integration/E2E tests, not unit tests** ([testing policy](../.agents/instructions/verification.md#testing-policy)): a
  test drives cooperating production components through a supported boundary,
  or the real product processes — never a unit test. Extending an existing
  suite does not exempt an added test from that boundary; the unit-tier
  tests still in the suite are #671 migration work, not everyday additions.
  The protocol and state machines have rich suites — extend them first.

## Changelog

User-facing changes are recorded as fragments, not in the knowledge log. A pull
request with a user-visible effect adds one `changelog.d/<issue>-<slug>.md` per
change; a pull request with none carries the `no-changelog` label.

The `Changelog guard` workflow (`.github/workflows/changelog-guard.yml`)
enforces this for the changes that document a behavior: a pull request that adds
or edits a knowledge-log fragment (`docs/knowledge/log.d/*.md`), `docs/cli.md`,
or `docs/public-api.md` fails unless it adds a new
`changelog.d/` fragment (a fragment only edited or renamed does not count),
edits `CHANGELOG.md`, or carries the `no-changelog` label. Adding or removing the
label re-runs only that workflow. The trigger paths and the label name are the
`guard` key of `.github/changelog.json`; `scripts/changelog guard --base REV
[--head REV] [--labels-json JSON]` runs the same check locally.

The guard is advisory. It runs on `pull_request` with the scripts and the
`guard` configuration of the pull request head (never `pull_request_target`, so a
pull request from a fork gets no write token or secret), which means a pull
request can change its own guard configuration, and anyone who can label a pull
request can bypass it. It catches a forgotten fragment; review decides whether
the change needs one.

A pull request that is opened with a label, or labeled right after opening,
starts one run per event. The concurrency group of the workflow cancels the
earlier run, so the pull request shows one cancelled run next to the run that
decides; the run of the last event is always the one that survives.

A fragment starts with a header and then one paragraph written for users:

```
---
kind: changed
breaking: true
---
`pohunek attach` attaches read-only by default.
```

`kind` is one of `added`, `changed`, `deprecated`, `removed`, `fixed`,
`security`; `breaking` is optional. `surfaces: web, plugin` is required only in
a multi-surface repository. `scripts/changelog check` validates the fragments,
`fold VERSION [--surface S] [--date YYYY-MM-DD]` writes the version section into
the committed `CHANGELOG.md` and deletes the released fragments, and
`notes VERSION [--surface S]` prints the marked release-notes block for a folded
version. A folded entry carries its own issue link exactly once: the fold
appends `([#N](..))` only when the entry text does not already contain it, so
a fragment that ends with its own link is not printed with the link twice. `notes VERSION --post` prints the same block with a release-post skeleton
above the section (intro, `What's new`, `Upgrading`, then `Full changelog` with
the kind headings one level down); every part still to be written carries
`TODO(release-post)`, and the `release` skill ("Release post") turns it into the
published post. A fragment alone does not widen test or package selection: it selects no Rust
test and no runtime package. The repository layout is declared in `.github/changelog.json`; the
contract fixtures in `scripts/tests/fixtures/changelog` pin the byte-exact output.

## Release

The `release` skill also drafts the owner's X.com thread from the approved release
post (3 to 5 posts of at most 280 characters, a URL counting 23, with a length
check) and hands it over for review; the thread is never posted by the skill.

`scripts/release` bumps the workspace version and refreshes the lockfile, folds the
changelog fragments into `CHANGELOG.md`, then requires successful main and nightly
CI evidence for the exact release commit before tagging `vX.Y.Z`. By default it pushes the release branch before waiting
for that evidence and pushes the tag after verification. `--no-push` checks
already-existing evidence and leaves the commit and tag local; it does not
dispatch CI or push either ref. The Release workflow
(`.github/workflows/release.yml`) re-runs the gates on the tag and then builds,
assembles and publishes the release in one fixed flow.

The `gate` job calls the reusable workflow `.github/workflows/gate-tests.yml`
and tests the way CI does: it builds the `cargo nextest archive
--profile ci --workspace --all-features` archive, proves the shards of
`scripts/test-partitions` exhaustive and disjoint, runs every shard (`heavy`
under its bounded profile), and runs the doctests with `cargo test --doc --workspace
--all-features`, because nextest runs none. Every shard runs before the step
fails, so one red shard does not hide another. The same workflow runs in CI as
the job `release gate (full test set)`: in the nightly tier (schedule or a
`tier=nightly` dispatch) and on a pull request that changes one of its inputs
(`release.yml`, `gate-tests.yml`, `.config/nextest.toml`,
`scripts/test-partitions`, `scripts/junit-flaky-summary`, the toolchain pin and
its setup action), so a break in the gate shows between releases, and the nightly evidence the tag requires includes
it. Other pull requests do not run it. The workflow takes no input, holds only
`contents: read`, and runs on ubuntu-24.04. It differs from a PR run in these
ways: it runs the full set (no selection, no sparse tree), it runs in the
checkout that built the archive, it builds with the job's `-C
link-arg=-fuse-ld=mold` and sccache, and it uploads no artifact: the step
summary holds only the flaky and failed tests of each shard (`target/nextest` is
removed before each shard). It starts by removing the preinstalled Android SDK,
.NET, GHC and CodeQL trees and logs `df` under `disk:` lines at each stage, so a
run shows its disk headroom. It does not run the script regressions or the
toolchain-pin check, which the `core` shard job runs, nor CI's ignored-test
jobs (real systemd supervision, the four `*-package` jobs with
`--run-ignored all`, the macOS lane and tier, the test selection audit); the
main and nightly evidence of the release commit covers those.

1. **Producers** upload workflow artifacts only: `release-build.yml` (reusable)
   builds the glibc and MUSL x86_64 and aarch64 Linux CLI and daemon archives
   in one job per target (`binaries`, and the native `binaries-arm` job on
   `ubuntu-24.04-arm` for both Arm64 Linux ones), each component with its own
   `cargo build` and archived before the next one builds (artifacts
   `build-<component>-<target>`). One job builds the official runtime package
   archives (every `runtime-packages/*` directory: `package verify`, then
   `package build`, named `pohunek-runtime-<runtime>-<version>.tar.zst` with a
   `.sha256`; the builder evidence goes to the separate `package-evidence`
   artifact), uploads them, and then packs the SDK tarballs. The macOS jobs
   build, ad-hoc sign and verify the Apple Silicon archives; a rehearsal builds
   both macOS components in one job. No macOS job uses secrets or a protected
   environment. One matrix job per runner image (`xtask` on `ubuntu-24.04`,
   `ubuntu-24.04-arm` and `macos-15`) compiles `xtask` once per run,
   `--no-default-features`, and uploads `xtask-bin-<runner>`; every job that
   runs `xtask` — `binaries`, `binaries-arm`, `packages` and `rehearsal-macos`
   here, `rows`, `plugin-lock`, `assemble-rehearsal` and `smoke` in the evidence
   workflow — runs the binary of its own runner image instead of compiling its
   own (issue #2786). The signing job `assemble` is the exception: it builds its
   own, because it restores no input and no attestation covers a shared binary.
   Two more jobs (`kit-linux`, `kit-macos`, issue #1613) build the owner-side
   plugin kit bundles (`build-kit-<target>`,
   `pohunek-plugin-kit-<version>-<target>.tar.zst` holding `pohunek`,
   `pohunekd`, `pohunek-sessiond` and `pohunek-plugin-kit`) on a tag release
   and on the nightly tier only (the schedule, or a `tier=nightly` dispatch
   passing `nightly: 'true'` — never a pull request, a push run or any other
   rehearsal); `kit-macos` builds through `packaging/macos/build-release kit`
   and runs `audit-macho` on the staged tree, which fails the job (the bundle
   is attested, not signed, so `verify-signed` does not apply); the attest job attests them with the other producer artifacts
   in a release, and the `attest-kit` job attests them on the nightly tier,
   and they never enter the release bundle.
2. **Evidence** (`release-evidence.yml`, reusable): one job per runner
   (`Rows on ubuntu-24.04`, `Rows on ubuntu-24.04-arm`, `Rows on macos-15`)
   downloads the run's prebuilt `xtask` for its image, builds the release
   consumer executable once, uploads it for the smoke, then runs the runner's
   (runtime x target) rows of `compat/matrix.json` in sequence through
   `scripts/release-workflow/run-rows`. Each row extracts the binaries from the
   daemon ARCHIVE, stages the pinned upstream (npm, or a provisioner script, for
   which the job installs Python and uv), runs the out-of-process consumer suite
   and emits `attestation-<runtime>-<target>.json`, plus
   `junit-<runtime>-<target>.xml` with the timed consumer run (written also when
   the consumer fails, never a release input). The job uploads them as
   `attestation-<runner>` (only rows that passed) and `matrix-junit-<runner>`, and one
   result line per row as `row-results-<runner>`. Every row gets a fresh,
   owner-only root for its `HOME`, XDG directories, `TMPDIR` and staged upstream,
   and after each row `run-rows` fails the row for a process, root, user
   service, launchd job or keychain item it left behind, and stops the job when
   anything a later row trusts changed (xtask, the consumer, the scripts, the
   archives, earlier attestations, the Node, uv and Python installs, the
   checkout). A failing row stops the job only when it changed the account
   or what later rows trust, or the guards could not check it; a row over its limit
   (`row-matrix`, 15 minutes) has its process group killed. The download-only
   `attest` job creates build provenance for every producer artifact;
   `assemble` (environment `release`) verifies that provenance with `gh
   attestation verify`, then `cargo xtask release assemble` signs the catalog
   with the CI root key and writes the bundle; `attest-bundle` attests the
   bundle; `smoke` runs `packaging/smoke-archive` on every Linux daemon archive
   in a network namespace and on the Apple Silicon archive under `sandbox-exec`
   on macos-15; `smoke-scenarios` calls `release-smoke-scenarios.yml` for the
   synthetic-archive scenario suite on macos-15 (a release only: a rehearsal
   runs that workflow from `ci.yml` and passes the result to the evidence verdict); and
   `verdict` requires all of them and names every planned row that
   did not pass, or for which no result arrived.
3. **Publish**: the single job with `contents: write`. It checks out nothing and
   runs no repository or downloaded code. It downloads the `release-bundle`
   artifact, checks it against `release-inventory.sha256` (the only list of
   files), verifies provenance, refuses a moved tag or any existing release of
   the tag (drafts included), creates a DRAFT with `gh release create --draft
   --verify-tag`, uploads exactly the inventory, compares the draft's asset
   names, digests and sizes with it, and only then publishes
   (`gh release edit --draft=false`) and reads the result back. A failed run
   deletes the draft it created. A visible release is therefore complete or
   absent; if a draft is ever left behind (the runner was killed), delete it in
   the GitHub UI or with `gh release delete vX.Y.Z --yes`, then rerun the
   failed workflow.

Every asset (Linux, macOS, SDK, package archives, the signed catalog, the
attestation documents, the rebuilt daemon archives, and the `.sha256` files)
has a build-provenance attestation from `release-evidence.yml`; the two jobs
that hold `id-token: write` and `attestations: write` (`attest`,
`attest-bundle`) download and attest only. A job-level `if:` in that workflow is
not a local decision, so it is not written as one: GitHub applies a skipped job
to every job in the dependency chain from it onwards ("a failure or skip applies
to all jobs in the dependency chain from the point of failure or skip onwards",
workflow syntax, `jobs.<job_id>.needs`), and a job whose `if:` carries no status
function is then skipped without its condition being consulted. `attest-kit` is
always skipped in a release, so every job that waits for it — `prove`,
`assemble`, `attest-bundle` — carries `!cancelled()` and an explicit
`needs.<job>.result == 'success'`. v0.46.0 could not publish because
`attest-bundle` did not (its `if:` was the plain mode test), and
`scripts/tests/test_release_workflow.py` now holds the verdict's three mode
lists to the job graph and refuses a job that must succeed while it inherits a
skipped ancestor. Only the signing step of `assemble`
reads the secret `CATALOG_SIGNING_KEY_CI` of the environment `release`
(deployment policy: tags `v*`), passed by name from the caller to the reusable
workflow; it writes the seed to a 0700 tmpfs directory
with mode 0600, removes it from the environment before any program starts, and
shreds it afterwards. Developer ID signing and notarization are not part of the
pipeline. The offline docs, the README, and the reference
pages under `docs/` are bundled into every native component archive. Daemon archives also contain
`packaging/smoke-hermes-plugin-release`. Release automation provisions the
source-locked Hermes runtime without provider credentials, extracts each daemon
archive, builds the Hermes runtime package from `runtime-packages/hermes` with
`scripts/build-hermes-package`, runs the model-free compatibility gate against
the extracted binaries and that package, and executes the packaged smoke
script (the `--no-daemon <sealed release dir> <hermes>` form instead smokes the
CLI-only install of a sealed archive that carries its own `runtime/`). The smoke
takes the extracted daemon archive, the package archive, a
signed catalog that authorizes it, and the anchor that trusts the catalog's
signer; these archives are smoked before assembly adds the signed release
catalog and the packages, so `cargo xtask hermes
throwaway-catalog` writes that catalog and anchor with a random signing key
that is never stored. Operators can repeat the same
script with an explicitly supplied, preinstalled pinned Hermes executable. It
copies the binaries into a private prefix with the anchor beside the daemon,
starts the daemon in an isolated temporary profile/state, installs the package
with `pohunek plugin install --catalog`, requires the Hermes executable rather
than downloading it, and fails if install, status, doctor, or uninstall fails
or an installed-state result does not report the package and its digest as the
plugin's provenance.

`cargo xtask release test-runtime --output <dir> --runtime <id>` (repeat
`--runtime`) is TEST-ONLY. It builds the official runtime packages from
`runtime-packages/<id>` into the release layout (`runtime-catalog-anchor.json`
and `runtime/`) with a random signing key that is never stored, so its catalog
is not a release. `scripts/upgrade-test` runs it for the head binaries. Never
publish its output or feed it to `release assemble`.

`cargo xtask claude canary compare` diffs a canary capture against the
expected table in `compat/claude/canary/expected.json`; the runbook
`docs/runbooks/claude-canary.md` documents the `capture` and `compare`
commands, the exit codes and how a difference is handled.

### Release rehearsal

`ci.yml` calls the build and evidence workflows with `mode: rehearsal`
(`release-rehearsal-build`, `release-rehearsal`) and starts the separate
`release-rehearsal-scenarios` call alongside the build in the nightly tier (the daily
schedule and a `tier=nightly` dispatch) and on pull requests that change the
release workflows, `packaging/**`, `scripts/release-workflow/**`, the xtask
files its xtask runs can execute (the manifest, `main.rs`, `lib.rs` and the
module closure of each command), `compat/**`, `runtime-packages/**`, the consumer suite, the
release workflow tests, or another input of its `release_rehearsal` filter.
Push to main and a `tier=main` dispatch do not run it; the release gate takes
it from the nightly evidence of the release commit. It
builds the Linux archives, packages and SDK tarballs from the PR commit, runs
every matrix row, assembles a bundle and runs the archive smoke. It uses no
secret and no environment: the daemon archives are staged with a throwaway trust
anchor and the bundle is signed with a key derived from
`sha256("rehearsal <run id> <commit>")`, so the key signs only a bundle that is
never published, and no provenance is created. It does not run for fork or
Dependabot pull requests. The rehearsal cannot prove what needs the real tag:
signing with the production key against `packaging/runtime-catalog-anchor.json`,
`gh attestation verify` against real attestations, the macOS archives, and the
draft/publish semantics of the `publish` job. The rehearsal, like a release,
builds and tests every official package from its own commit: no release
workflow or script reads the per-pull-request selection or a release baseline
(`scripts/tests/test_release_workflow.py` pins this).

### Adding a runtime package or row

This section covers the four official runtimes that still live in this
repository. A new plugin is never added here: it lives in its own repository and
is admitted through the plugin index
([plugin repositories](knowledge/guides/plugin-repositories.md)), and
`cargo xtask docs check` fails a new directory under `runtime-packages/` or
`compat/`.

Add `runtime-packages/<runtime>/`, `compat/<runtime>/` (lock and npm project) and
the rows to `compat/matrix.json` (`cargo xtask compat matrix-check`), and a driver
entry for the consumer suite. The builder evidence that `build-packages` and the
package job write copies the lock's `upstream` object whole, whatever its kind
(npm package, provisioned runtime), and needs only `upstream.release` in it.
Nothing in `release.yml`, `release-build.yml` or `release-evidence.yml` names a
runtime: the package job, the row matrix and the smoke derive them from those
directories and files. A new target needs a runner
mapping in `scripts/release-workflow/row-matrix`, a matrix entry (target and
components) in the `binaries` job (or `binaries-arm` for an Arm64 Linux target)
of `release-build.yml` and the policy entries in
`packaging/release-policy.json`.
The per-pull-request package job in `ci.yml` needs the runtime in the
`package-selection` loop, the selector outputs `<runtime>` and
`<runtime>_baseline_digest`, a "Match the release baseline" step after its
evidence upload, and an entry in the job list of every
`runtime-packages/` directory. The `package-version-bump` job needs nothing per
runtime: it checks every official package against the last published release.

The structure of the workflows (one writer, the OIDC jobs, the secret, pinned
actions, asset names against the policy) is pinned by
`scripts/tests/test_release_workflow.py`; the helper scripts under
`scripts/release-workflow/` by `scripts/tests/test_release_workflow_scripts.py`.
Check workflow edits with `actionlint` (with `shellcheck` on `PATH`) before
pushing.

Runtime package compatibility is attested per package and target:
`cargo xtask compat attest` turns a consumer-suite report into an attestation
recomputed from the artifact bytes, `cargo xtask compat verify` re-checks one,
and `cargo xtask compat matrix-check` keeps `compat/matrix.json` equal to the
`runtime-packages/` directories times the declared targets (bump its
`suite_version` when the consumer suite's semantics change). See the knowledge
page `concepts/release-attestation.md`.

`cargo xtask compat stage-upstream --runtime <rt> --out <dir>` installs the upstream release a runtime's lock pins (network needed), from the committed `compat/<rt>/npm/package-lock.json` with `npm ci` or, for an `upstream.kind` `provisioner` lock (Hermes), with the repository script it names, run in place (a provisioned stage is never moved, and is verified from a pristine copy before each use because Hermes writes into its own checkout), and writes `STAGE.sha256` and `STAGE.links`; `cargo xtask compat verify-stage --runtime <rt> --dir <dir>` re-checks the tree offline. A lock edit changes attestation digests. See the knowledge page `concepts/upstream-staging.md`.

`cargo xtask release assemble` turns the producer artifacts into the release bundle: it requires exactly the inventory that `packaging/release-policy.json` and `compat/matrix.json` imply, recomputes every checksum, binary-set digest and attestation from bytes, signs the catalog, rebuilds the daemon archives with the catalog and packages and writes `release-inventory.sha256`; `cargo xtask release verify-inventory --dir <bundle> --anchor <file>` re-checks a bundle against the pinned trust anchor. See the knowledge page `concepts/release-bundle.md`.

Plugin repositories release through `.github/workflows/plugin-release.yml`
(reusable, `workflow_call` only; inputs `core-tag` and `package-dir`). It runs on
the caller's version tag. A `build` job with read-only permissions builds the
archive with the `xtask` of the checked-out core tag (`cargo xtask plugin
build`); a second `release` job, which runs no build code and holds the write,
attestation and OIDC permissions, checks the checksums, attests the archive and
publishes the GitHub release of the plugin repository. Every external action is pinned by
commit sha, the toolchain install is the core tag's own `setup-rust` action, no cache is restored, and neither job has a secret or a path to the
plugin index. The
`plugin_release` scenarios of `xtask` cover `cargo xtask plugin build` and
`plugin prove` against the workspace binaries; they never run the workflow's
shell (the tag check, the artifact hand-off, the checksum check, the
attestation, the publish). The workflow first runs for the first plugin
release.

`cargo xtask plugin features-check` is the feature-removal check of #1659
D4: a runtime feature may be removed from the registry only when no package
requires it anymore. It collects `requires` from `runtime-packages/*/runtime.toml`
and from every `runtime` entry of an index document, whose archive is fetched
from the entry's `url`, verified against the entry's digest and read for its
descriptor (a digest mismatch fails; a context entry has no runtime descriptor
and is skipped; the index signature is not verified, the check reads
requirements and authorizes nothing). Without `--index <file>` the official
index v2 is fetched; a failed fetch (of the index or of an entry archive)
prints a `warn` line naming the URL and the check continues with the other
sources, so it never fails on the network alone and never depends on it. The
`plugin_features_check` scenarios of `xtask` cover the failure (missing
feature naming the feature and the package), the digest mismatch, the skipped
context entry, the descriptor identity the entry does not list, a malformed
fetched document, an oversized file archive, and the warn-and-continue fetch
against the real binary with `file://` fixture archives (honoured only for a
`--index` document, never for a fetched official index), plus the real tree
with an empty fixture index; the
`docs` job of CI runs the check against the real tree and the official index.
Exit statuses: `0` on a pass; `1` when a required feature is missing or when
content is refused (a malformed index document, an archive whose digest
differs from the entry, an archive over a size cap, or a descriptor whose
identity the entry does not list); `2` on a refused invocation: an unreadable
or oversized local-tree file (the registry snapshot, a local descriptor, or
the `--index` file) or a malformed snapshot or local descriptor. The content
of the `--index` document is judged like fetched index content, so a malformed
`--index` document exits 1. A fetch that
fails prints a `warn` line (plus a `::warning` run annotation on GitHub
Actions) and the check continues, rc 0.

After a published stable release, `.github/workflows/notify-tap.yml` (a `workflow_run` of `Release`, the only workflow with a secret, `TAP_DISPATCH_PAT`) sends the Homebrew tap `zajca/homebrew-pohunek` a `pohunek-work-release` repository dispatch for the `pohunek` formula and the tag, and the tap bumps it; pre-releases are skipped. `scripts/tests/test_notify_tap_workflow.py` pins it.
