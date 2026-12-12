---
type: Guide
id: guide/plugin-repositories
title: Plugin repositories
description: Where a new runtime package lives, how its repository and package id are named, the CI and compatibility declaration it carries, how the plugin index admits it, how a core release snapshots the official set, and where its documentation lives.
source_kind: manual
intents: [setup, update, help]
---

# Plugin repositories

A plugin is a runtime package. A new plugin is never added
to the core repository `zajca/pohunek`: it lives in its own repository and
becomes installable by id through the plugin index. This page is the rule and
its details. The mechanics of installing a package are in the
[runtime packages guide](runtime-packages.md).

## What is available when

The plugin kit, the repository template, the plugin index, the runtime features
and the official plugin snapshot arrive in a later release than the one that
introduced this rule. Until they exist, the steps below that name them describe
the target workflow, and a plugin installs as today: an official package from
the signed release catalog, any other archive by the owner's digest
(`--sha256`) or from a developer directory. The four official
runtimes (Pi, Codex, Claude Code and Hermes) stay under `runtime-packages/` and
`compat/` and are changed in place until they move to their own repositories;
no other directory is added there. `cargo xtask docs check` fails a change that
adds one (`plugin-directories`).

## Where a plugin lives

| Tier | Repository | Package id | Created by |
|---|---|---|---|
| Official | `pohunekd/plugin-<name>` | `pohunek.runtime.<runtime_id>`, or `pohunek.context.<name>` for a context package (index schema 2) | The owner, from `pohunekd/pohunek-plugin-template` |
| Third party | `<owner>/pohunek-plugin-<name>` in the author's account | Outside `pohunek.*`, for example `<owner>.runtime.<id>` | The author, from the template |

Only the owner creates `pohunekd/*` repositories. An agent proposes one in an
issue and waits for the grant. The `pohunek.` namespace and the
`pohunekd/plugin-*` names are reserved to the official tier. The index admits
only official entries under the `pohunek.` namespace, and the daemon refuses a
`pohunek.*` package id on a local install by digest or link with
`package_id_reserved` (see the
[trust model](runtime-packages.md#trust-model)), so a `pohunek.*` package is
installable only through the release catalog or the official index.

## Naming

- An official plugin repository is `pohunekd/plugin-<name>`.
  - `<name>` matches `^[a-z][a-z0-9]*(-[a-z0-9]+)*$` and is 2-32 characters
    long.
  - `<name>` is the upstream product's name in kebab-case:
    `plugin-claude-code`, `plugin-codex`, `plugin-pi`, `plugin-hermes`.
  - `<name>` never contains `pohunek`, `plugin` or `runtime`.
- One repository holds one plugin and builds one package id. A release is
  tagged `v<package version>` (semver).
- The package id is `pohunek.runtime.<runtime_id>`. The runtime id is the `--agent` value and may
  differ from `<name>`: `plugin-claude-code` builds `pohunek.runtime.claude`.
  The README's first table maps the repository, the package id, the runtime id
  and the upstream.
- Topics: `pohunek-plugin` and `pohunek-runtime`.
- Supporting repositories use the `pohunek-plugin-` prefix:
  `pohunekd/pohunek-plugin-template`, `pohunekd/pohunek-plugin-kit` and
  `pohunekd/pohunek-plugin-index`.
- A third-party plugin is `<owner>/pohunek-plugin-<name>`, with a package id
  outside `pohunek.*`.

## Repository layout

A plugin repository created from the template holds:

- the descriptor (`runtime.toml` and `detect.toml`) of the runtime package;
- the upstream lock for a runtime package, which pins the upstream release the
  package is proven against;
- a README whose first table maps the repository, the package id, the runtime
  id and the upstream;
- the template's CI and release workflows, which call the reusable workflows of
  `zajca/pohunek` pinned to a core release tag.

## Required CI

The template's CI is required on every pull request and is not edited away.
It calls the reusable
`zajca/pohunek/.github/workflows/plugin-ci.yml@<core tag>`:

| Input | Meaning |
|---|---|
| `core-tag` (required) | The core release tag the `release` row builds the kit from; it equals the tag in the caller's `uses:`. The workflow checks out that tag only, never a branch or a commit sha. |
| `rows` (default `["release", "nightly"]`) | JSON list of rows to run: `release` (the kit from `core-tag`, smoked against that tag's attested daemon archive), `previous-minor` (the kit from the newest release of the previous minor, usable from core 0.45) and `nightly` (the kit from `main`). |
| `platforms` (default `["x86_64-unknown-linux-gnu"]`) | JSON list of Rust target triples to smoke against: exactly `x86_64-unknown-linux-gnu` (Linux, runs on `ubuntu-24.04`) or `aarch64-apple-darwin` (macOS, runs on the pinned `macos-15` label). Any other value fails the job. The `release` row fetches the attested daemon archive per target; other rows build the daemon binaries from their own ref. |
| `package-dir` (default `package`) | The package directory, a path below the repository root. A package submitted to the official index (`pohunekd/pohunek-plugin-index`) must live in `package/`: index admission rebuilds the archive from the `package` directory and refuses any other layout. Other repositories may set `package-dir` freely. |
| `corpus-dir` (default empty) | The detection corpus directory, a path below the repository root holding `cases.toml`; empty skips `detect-check`. |
| `upstream-install` (default empty) | A script, a path below the repository root, that installs the locked upstream into `$UPSTREAM_BIN` (an absolute directory the workflow creates and exports); the script must leave the directory existing and non-empty; empty skips the upstream install the smoke puts on `PATH`. |
| `smoke-script` (default empty) | An executable, a path below the repository root, run once by the generic smoke after every generic check passed, inside the same live isolated root: bare `pohunek` reaches the isolated daemon through the isolated `XDG_RUNTIME_DIR` (the isolated prefix is first on the script's `PATH`), the live session id is under `POHUNEK_SMOKE_SESSION` (`POHUNEK_SOCKET_PATH` is exported only as information for hook-style clients), the isolated environment, the repository root as cwd (the smoke step runs with the plugin repository as its working directory); a non-zero exit fails the smoke; empty skips it. |
| `smoke-script-timeout` (default empty) | The smoke-script bound in whole seconds, passed as `--script-timeout` when set: integer `1..=900`, absent keeps the kit default of 60 s. At most 900 s so the bound still fits the smoke step's `timeout-minutes: 30` (inside the `check` job's 60) with setup headroom. Refused for a context or commands-only package like `smoke-script`. |

Every row and target runs one job with `contents: read`, no secret and no
cache restore (Linux on `ubuntu-24.04`, macOS on the pinned `macos-15` label):

- lint of the descriptor or manifest against the core schema and the runtime
  features it requires; every kind lints through the same install-time
  descriptor loader, and the lint line names the kind it saw: a runtime
  package passes with `plugin lint ok: <package_id> <version> <runtime_id>`,
  a context package with `... context` and a commands-only package with
  `... commands`;
- a reproducible double build of the archive with a byte compare, then
  verification;
- the screen detection corpus for a runtime package (only when `corpus-dir`
  is set; never for a context or commands-only package: a caller that sets
  `corpus-dir` for one fails);
- a smoke run of the built package from the plugin kit, in an isolated root.
  For a runtime package the generic smoke stops after the screen check and
  runs the optional `smoke-script` on the same live isolated root only after
  every generic check passed, so the plugin's own input and hook-event checks
  see the exact host the generic smoke passed on. For a commands-only package
  the smoke installs the archive on the isolated daemon by its digest and runs
  every exported command once (`pohunek host command run local`); a command
  that exits non-zero fails the smoke. A context package serves no runtime and
  exports no command, so no smoke runs for it. A caller that sets
  `smoke-script` or `upstream-install` for a context or commands-only package
  fails with a named reason before the build, never a silent skip;
- a version-bump check, so a changed archive carries a new version.

What runs per kind:

| Check | Runtime | Commands-only | Context |
|---|---|---|---|
| lint, double build, verify, version bump | runs | runs | runs |
| detect-check (`corpus-dir`) | runs when set | input refused | input refused |
| smoke | session start, screen check, `smoke-script` | install, every command run once | does not run |
| `upstream-install`, `smoke-script` | run when set | input refused | input refused |

A release is published on a version tag `vX.Y.Z` by the template's release
workflow, which calls the reusable
`zajca/pohunek/.github/workflows/plugin-release.yml@<core tag>`:

| Input | Meaning |
|---|---|
| `core-tag` (required) | The core release tag whose `xtask` builds the archive; it equals the tag in the caller's `uses:`. The workflow checks out that tag only, never a branch or a commit sha. |
| `package-dir` (default `package`) | The package directory, a path below the repository root. A package submitted to the official index (`pohunekd/pohunek-plugin-index`) must live in `package/`: index admission rebuilds the archive from the `package` directory and refuses any other layout. Other repositories may set `package-dir` freely. |

The workflow builds the archive with `cargo xtask plugin build` of that core
tag in a job with read-only permissions, and requires the pushed tag to equal
`v` plus the archive's version. The publishing job declares
`environment: release`, so the caller repository's environment protection
(tag rules, reviewers) gates every plugin release. A second job, which runs no build code, checks
the checksums, attests `<package_id>-<version>.tar.zst`, and publishes it with
`SHA256SUMS` as a GitHub release of the plugin repository; only that job has
write access to `contents` and `attestations` and the OIDC `id-token`
permission. The workflow restores no cache, uses no secret and has no access to
the plugin index.

The same two commands run locally:

- `cargo xtask plugin build --dir <package dir> --output-dir <dir>` writes the
  canonical archive and prints
  `plugin build ok: <package_id> <version> <digest> <path>`. Two builds of one
  directory are byte-identical, and an existing archive is never replaced.
- `cargo xtask plugin prove --archive <file> --entry <entry.toml> --release-dir
  <dir> --evidence <file>` installs the archive through the index path on an
  isolated daemon started from the `pohunek`, `pohunekd` and `pohunek-sessiond`
  in `--release-dir`, and writes the verdict as evidence JSON. It never launches
  the runtime program and never talks to your own daemon. A context entry
  (`kind = "context"`) proves a context package with no runtime: the install
  must report it official with the entry's digest, and enabled and selected
  on the default path, while the inspect must report it enabled and selected
  and read the package back
  (for `pohunek.context.assistant` it also renders the assistant prompt
  for the explicit `--agent prove-assistant` name, which skips auto selection
  (the host reports no such agent), so the readback touches the installed
  package; --print-prompt starts no session). The digest step refuses a
  descriptor that carries a `[runtime]` table or no `[context]` table.
  A `prove --no-enable` install stages a disabled install the inspect
  predicate must refuse for being disabled, and a `prove --pre-install`
  archive must name the entry's package id: any other installed version of
  the same id leaves the proved version unselected, so the install check
  refuses it on the default path and the inspect digest check refuses the
  other, selected version under `--no-enable` (the inspect `selected`
  check is defense in depth). The evidence of a
  context proof carries
  `"kind": "context"`. The
  [index runbook](../runbooks/plugin-index-keys.md#6-build-and-prove-a-plugin-archive)
  lists the steps, the evidence fields and the exit statuses.
- `cargo xtask plugin features-check [--index <file>]` fails when a required
  runtime feature is missing from the registry
  (`crates/daemon/src/agent/host/fixtures/features.txt`, the same snapshot
  the append-only guard compares `RUNTIME_FEATURES` against). The descriptor
  key set is guarded the same way from the other side: the daemon test in
  `host::descriptor_keys` derives every accepted descriptor and
  detection-manifest key path from the `Raw*` types and compares it with
  `crates/daemon/src/agent/host/fixtures/descriptor-keys.txt`, so a key,
  variant or shape change lands only with the feature that owns it. The
  guard is test-only and never refuses a published descriptor at load. It collects
  `requires` from `runtime-packages/*/runtime.toml` and from every `runtime`
  entry of an index document (the archive each entry lists is fetched from
  its `url`, verified against the entry's digest and read for its descriptor;
  a context entry is skipped). Without `--index` the official index v2 is
  fetched; a failed fetch prints a `warn` naming the URL and the check
  continues, so it never fails on the network alone.

The `pohunek-plugin-kit` binary (`crates/plugin-kit`) offers the same
operations for plugin repositories directly, one package directory at a time;
every subcommand takes `--dir <package dir>` and reports through a
`plugin <command> ok: ...` stdout line (`--json` switches to a single JSON
document). Exit status is 0 for a pass, 1 for a failed proof or a refused
index write, and 2 for every other refusal:

- `lint` loads the descriptor through the same parser an install runs: a
  runtime package passes with
  `plugin lint ok: <package_id> <version> <runtime_id>`, a context package
  with `plugin lint ok: <package_id> <version> context` and a commands-only
  package with `plugin lint ok: <package_id> <version> commands` (`--json`
  carries `"kind": "runtime"`, `"kind": "context"` or `"kind": "commands"`,
  with no `runtime_id` for the last two). The kind is the export the
  descriptor carries, never merely the absence of a runtime: a package that
  exports a context is `context`, one that exports commands without a runtime
  or a context is `commands`, and one that exports none fails with a named
  reason.
- `build` writes the canonical archive like `xtask plugin build`.
- `verify --archive <file> [--dir <package dir>] [--sha256 <digest>]`
  checks the archive rebuilds from the directory, twice, and matches the
  digest; without `--dir` it only re-reads the archive, without `--sha256`
  it only reports the digest.
- `detect-check --corpus <dir>` replays every committed screen of the
  corpus through the detector: `cases.toml` holds `[[case]]` tables with a
  `screen` file under `screens/`, a `width`, and the expected `working`,
  `blocked`, `idle` or `unknown` activity.
- `smoke --release-dir <dir> [--upstream <path>] [--script <path>] [--script-timeout <seconds>] [--detection-timeout <seconds>]`
  installs the built package on an isolated daemon through a throwaway
  index, starts it, waits for detection past `unknown`, and requires a
  non-empty screen; then it stops and removes the session. The generic
  smoke stops after the screen check: no full agent run. A commands-only
  package starts no session: the smoke installs its archive with
  `pohunek plugin install --sha256`, runs every exported command once with
  `pohunek host command run local`, requires exit 0 from each, and reports
  `plugin smoke ok: <package_id> <version> commands <n> commands run`
  (`--json` carries `commands` instead of `activity` and `screen_lines`);
  `--upstream`, `--script`, `--script-timeout` and `--detection-timeout` are
  refused for it. `--upstream` puts
  a directory (or the directory of an executable) in front of the isolated
  daemon's `PATH`, so the runtime program resolves to the locked upstream
  install there. `--script` runs a plugin-owned executable once after every
  generic check passed, inside the same live isolated root: a bare `pohunek`
  reaches the isolated daemon through the isolated `XDG_RUNTIME_DIR` (the
  isolated prefix holding `pohunek` is first on the script's `PATH`), the
  live session id is under `POHUNEK_SMOKE_SESSION` (`POHUNEK_SOCKET_PATH` is
  exported only as information for hook-style clients), and its stdout and
  stderr both go to the kit's stderr, so `--json` stdout stays one JSON
  document. The script runs in the kit's own cwd (the plugin repository the
  caller starts the kit in), its process group is killed after it exits on
  every path, and a non-zero exit fails the smoke naming the script and the
  exit code. `--script-timeout` bounds the script in whole seconds
  (`1..=900`, absent keeps the 60 s default); a script that outlives its
  bound fails the smoke with an error naming the script and the bound, and
  the passing `--json` report carries the effective bound as
  `script_timeout_s`. `--detection-timeout` bounds the wait for the
  detector to leave `unknown` in whole seconds (`1..=60`, absent keeps the
  60 s default); it can only tighten the bound, so a value above 60 is
  refused before the rig starts. A runtime that stays `unknown` past the
  bound fails the smoke with an error naming the bound, and the passing
  `--json` report carries the effective bound as `detection_timeout_s`.
- `prove --release-dir <dir> --evidence <file> [--no-enable]` runs the same
  install path as `xtask plugin prove` from the package directory and writes
  the verdict as evidence JSON, plus the kit digest (`kit_sha256`); with
  `--archive <file> --entry <entry.toml>` instead of `--dir` it proves the
  admitted release asset against its real entry. `--json` reports the used
  isolation root alongside the line, so a scenario can assert the root is
  gone; a failed run names its isolation root on stderr as
  `isolation root: <path>`: the kit has removed the root unless the
  failure is the removal itself. A refusal before the root exists, or the
  failure to write the evidence after the run, names no root.

## Kit bundle

Every core release and every nightly also ships the owner-side plugin kit
bundle `pohunek-plugin-kit-<X.Y.Z>-<target>.tar.zst` for
`x86_64-unknown-linux-gnu` and `aarch64-apple-darwin`. The bundle holds
`pohunek`, `pohunekd`, `pohunek-sessiond` and `pohunek-plugin-kit` plus the
descriptor schema note; it carries no release MANIFEST and never enters the
core release bundle. A release bundle is attested with the other release
assets; a nightly bundle is attested by the `attest-kit` job of
`release-evidence.yml`. Verify a downloaded bundle with the same signer
workflow the `plugin-kit-publish` job uses — the release bundle against
its tag, a nightly bundle against `main`:

```sh
gh attestation verify <bundle> --repo zajca/pohunek \
  --signer-workflow "zajca/pohunek/.github/workflows/release-evidence.yml" \
  --source-ref refs/tags/vX.Y.Z --deny-self-hosted-runners
gh attestation verify <bundle> --repo zajca/pohunek \
  --signer-workflow "zajca/pohunek/.github/workflows/release-evidence.yml" \
  --source-ref refs/heads/main --deny-self-hosted-runners
```

A bundle attested from any other ref — for example a `tier=nightly`
dispatch on a branch — is not a kit release and must be refused.

The `plugin-kit-publish` workflow publishes the bundles as releases of
`pohunekd/pohunek-plugin-kit`: a core release tag `vX.Y.Z` becomes
`core-vX.Y.Z` once the tag release is published (never a draft or a
prerelease), a scheduled nightly CI run becomes the prerelease
`nightly-YYYYMMDD-<sha12>` (nightlies older than 30 days are pruned,
selected by the date in the nightly tag, never by a release's
`createdAt`, which is the date of the kit repository's fixed `main`
commit, #2619). The
provenance of every published bundle verifies with `gh attestation verify`
against the `release-evidence.yml` signer workflow before the publishing
token is minted. The job is gated on `vars.PLUGIN_KIT_APP_ID`: it skips
while that variable is empty, and runs once the owner-side setup below
exists (finished 2026-11-26; the first published nightly is the
prerelease `nightly-20261127-fb689975ea89` of the kit repository).

Owner setup (finished 2026-11-26):

- the `plugin-kit-publish` environment's deployment branch policy allows
  `main` (the publishing job runs on the default branch even though the
  environment gates the token step);
- the kit repository's default branch is `main` and it carries an initial
  commit (the tag is created with `--target main`);
- `PLUGIN_KIT_APP_ID` is a repository or organization variable, not an
  environment variable: the job `if:` is evaluated before the environment
  applies, so an environment variable would skip the job silently;
- the App private key is an environment secret of `plugin-kit-publish`.

## Compatibility declaration

A plugin declares what it needs from core, and core refuses an install that
does not fit once these checks ship:

- `runtime_api`, the major number of the runtime contract;
- the runtime features it requires, each an append-only core id;
- a core version range.

A plugin that needs a core capability that does not exist gets it in a core pull
request first, behind a runtime feature, and adopts it against the nightly kit.
There is no paired core-and-plugin merge, and no plugin-specific patch to core.

Two range rules follow from the declaration:

- The supported upstream range (`version_probe.min`/`below`) runs to the
  next major release of `min`, never to the next minor, and an official
  package always declares `below`: a missing `below` would admit a new
  upstream major without a package release reviewing it. See
  [Declaring a version probe](runtime-packages.md#declaring-a-version-probe).
- The index entry's `core` floor is the highest of the required features'
  `since` versions, the first core accepting the descriptor's `runtime_api`,
  and the first core whose descriptor schema parses the descriptor; never
  `built_with`, which records only the admission rebuild tag. A context
  entry has no descriptor, so its floor is the higher of the first schema 2
  core and the minor of `built_with`, which for a context entry states the
  core its content describes. See
  [Choosing the core floor of an index entry](runtime-packages.md#choosing-the-core-floor-of-an-index-entry).

A plugin release is forward compatible: it keeps working on later core
releases of the same major until a new plugin release is required. The
index entry's `core` range runs from that computed floor to the next
major (`>=<floor>, <1.0.0` while core is 0.x), never to the next minor.
For a context package the forward rule is the newest older bundle:
selection stays the highest admitted entry the host supports, the range
starts at the `built_with` minor and excludes the next major, and the
package version's major.minor equals `built_with`'s, so a host on a later
core minor with no newer bundle keeps the nearest older one and a host
older than every build gets none:
the 1.0.0 cliff is intended, and at a major core release a new plugin
release is required (the range never admits the new major). A same-major
core release by itself therefore does not require a plugin release; the
published entry already admits the new core. A new plugin release is
required when the runtime API changes (`SUPPORTED_RUNTIME_API` or a
required runtime feature), when the descriptor/bundle schema changes
(`SUPPORTED_SCHEMA`, the context descriptor shape, or the context
reader's expected bundle shape), or, for runtime plugins, when the
protocol changes (`PROTOCOL_VERSION`/`MIN_PROTOCOL_VERSION`, or a wire
method, event or error a plugin depends on); otherwise it is optional
and decided at release time. Each case names its detecting check in the
release skill (step 9).

## Admission through the index

The plugin index `pohunekd/pohunek-plugin-index` is the list of plugins that
install by id.

- A plugin is admitted, updated or revoked by a reviewed pull request to the
  index repository. No core release is needed for that.
- The pull request adds one entry file for the package id, version, archive
  digest, release URL, platforms and core range, plus a `[source]` table
  (source repository, its numeric `repo_id`, tag, commit and `built_with`).
  The signed entry (`IndexEntry`, `crates/package/src/plugin_index.rs:150`)
  carries no `repo`, `repo_id`, `tag`, `signer_workflow`, `runtime_api` or
  `requires`: `[source]` is admission metadata that `cargo xtask index build`
  never copies into the document
  (`docs/knowledge/concepts/runtime-catalog.md` "Entries tree and tooling").
  `runtime_api` and the required features stay admission-only: the package
  descriptor already declares them, and the install path refuses a
  package the core does not accept with `runtime_feature_unsupported`, while
  `pohunek plugin compat` lets an owner check first (PR 2481; see the
  [runtime packages guide](runtime-packages.md#compatibility-report)).
- The index CI checks that the submitter controls the source repository, the
  archive digest, the release attestation, and runs the kit proof against the
  current core release and the nightly core. A named reviewer approves.
- An official entry (a `pohunek.*` id) is admitted to the official scope. The
  index now has a second, `verified`, key tier (`keys/verified.record.json`,
  `verified-index-v1.json`/`verified-index-v2.json`, environment
  `index-sign-verified`), and a key of one tier can never sign the other tier's
  documents; a host, however, reads the official tier only, so a non-`pohunek.*`
  package id still installs by nothing but its digest: a verified-tier admission
  has no consumer in a shipped daemon yet (the [trust
  model](runtime-packages.md#trust-model), the
  [key ceremony runbook](../runbooks/plugin-index-keys.md)).
- A plugin archive is accepted only when both of these hold:
  - `gh attestation verify <archive> --repo <source.repo> --signer-workflow
    zajca/pohunek/.github/workflows/plugin-release.yml --signer-digest <object
    of the zajca/pohunek tag source.built_with> --source-ref
    refs/tags/<source.tag> --source-digest <source.commit>
    --deny-self-hosted-runners` succeeds. The signer digest is the object that
    the qualified tag ref `refs/tags/<source.built_with>` of `zajca/pohunek`
    points to: for an annotated tag it is the tag object, not the commit the
    tag points to, and the commit is refused with `expected BuildSignerDigest`.
    `gh api repos/zajca/pohunek/git/refs/tags/<tag> --jq .object.sha` prints
    it. The tag is resolved only through that qualified ref of `zajca/pohunek`
    itself, never through a bare sha, so a commit of a fork network cannot
    satisfy it. Admission passes this check for a plugin built with a core
    release tag: the `pohunek.runtime.muse` 0.1.0 entry (built with `v0.43.1`)
    passed it in the index admission run for
    `pohunekd/pohunek-plugin-index#10` (run 44729152089).
  - `cargo xtask plugin build` at `zajca/pohunek` tag `source.built_with`, run on
    `source.commit`, reproduces the entry digest. A build by other code cannot
    match this rebuild, so the `core-tag` input and the workflow commit do not
    decide integrity.
- The pure predicates of an added entry are `cargo xtask index check-entry
  --entries <tree of the entry> --existing <admitted tree> --core-version
  <X.Y.Z> --stage schema|core-range|core-floor`, built at the pinned core
  tag. Stage `core-floor` additionally takes `--archive <FILE>` (accepted
  only with that stage): it verifies the archive against the entry's digest
  before parsing, computes the floor from the descriptor's `requires`, its
  `runtime_api` and `fixtures/floor-rules.txt`, and refuses with
  `predicate=core-floor` when the range admits a core below that floor. On
  success it prints `lower_bound=` and `computed_floor=`; a declared floor
  above the computed one passes, and the admission workflow warns on the
  gap. A context entry opens no archive: it prints the higher of `0.42.0`
  and the `built_with` minor as `computed_floor=` with the note `no
  descriptor rules`, and the stage also refuses a context entry whose
  package version's major.minor differs from `built_with`'s or whose range
  admits the next major after `built_with`. Stage
  `schema` enforces the identity binding (`check_identity_binding` in
  `crates/xtask/src/plugin_index/admit.rs`): a runtime entry's package id is
  `pohunek.runtime.` plus the runtime id, a context entry's is
  `pohunek.context.` plus a non-empty name, and any other kind/`runtime_id`
  combination is refused. It also refuses a refused runtime id, an identity
  or digest already admitted, a version that is not a release semver above
  every admitted version of the package id, an entry that would take the
  index past its entry or size limit, and a `url` outside letters, digits and
  `:/._+-`, and prints the validated fields as `key=value` lines for `IFS==
  read -r`, never for `eval`. Stage `core-range`
  refuses a range that does not parse, names a pre-release, does not admit the
  pinned core or admits a core below `0.40.0`. A refusal exits 1 and prints
  `predicate=<name>: <detail>`, where `<name>` is one of `schema`, `existing-tree`, `package-id-binding`, `refused-runtime-id`, `url-charset`, `identity-conflict`, `duplicate-digest`, `version-not-semver`, `version-not-release`, `duplicate-version`, `version-not-greater`, `core-range-unparsed`, `core-prerelease`, `core-excludes-core-tag`, `core-lower-bound`, `core-floor` (the `Predicate` enum in
  `crates/xtask/src/plugin_index/admit.rs`).
- Without admission, an owner can still install a published archive by its
  digest (community tier); such an install is refused a runtime id the daemon
  reserves (see the [trust model](runtime-packages.md#trust-model)).

## Accepted index design

The remaining open items of #2467 are the accepted design, recorded here so
every checkbox links one doc line:

- Verified scope: the index has two tiers, `official` and `verified`
  (`IndexScope`, `OFFICIAL_SCOPE` and `VERIFIED_SCOPE` in
  `crates/package/src/plugin_index.rs`). `verify_index` takes the tier it
  expects as an explicit input and requires the body's `scope`
  (`check_body`) and every key record's `scope` (`check_key_record`) to carry
  it, so a verified key cannot sign an official document and an official key
  cannot satisfy a verified one; both fields are inside the signature that
  covers them, so neither can be relabelled. A host reads the official tier
  only. The separation of runtime and context entries still lives in the
  verifier rules, and per-kind key scopes remain the next step if the residual
  risk is not acceptable (see the
  [plugin index](../concepts/runtime-catalog.md#plugin-index)).
  The index repository's `sign.yml` holds the jobs of a second tier but signs
  nothing yet: `build-verified`, `sign-verified` in the `index-sign-verified`
  environment and `attach-verified` are wired to publish
  `verified-index-v1.json` and `verified-index-v2.json` beside the official
  pair, and the tier is inert while `keys/verified.record.json` is not admitted
  or the environment holds no `INDEX_SIGNING_KEY_VERIFIED`. That owner half is
  all the tier waits for: the workflow runs `xtask` at its `CORE_TAG` of
  `v0.46.1`, whose `index build`, `index attach` and `index verify` take
  `--scope`, and the index repository passes `--scope verified` to all three
  for that tier. They default to `official`, and `index build` refuses a key
  record of the other tier
  (`crates/xtask/src/plugin_index/build.rs:223`), so the official documents
  are built as before. No verified signature has been produced yet: the
  verified chain has run only as far as `index build` with a throwaway key
  record. The index repository builds that `xtask` with
  `--no-default-features`, because from core `v0.46.0` on its default
  `libghostty` feature links a prebuilt library (`LIBGHOSTTY_VT_DIR`) that a
  fresh core checkout does not have. When it does publish, the tier
  signs the same `official/` entries, so it is a second signature rather than
  a second package list. The `verified/<package_id>/<version>.toml` tree, its
  admission and the host-side resolution of the verified documents stay in
  #1619.
- Key records are their own type: `IndexKeyRecord` (`plugin_index.rs:210`)
  under its own signature domain `pohunek-plugin-index-key-record-v1`
  (`plugin_index.rs:128`), never a catalog key record.
- Entry fields: the signed entry carries no `repo`, `repo_id`, `tag`,
  `signer_workflow`, `runtime_api` or `requires`. `[source]` holds `repo`,
  `repo_id`, `tag`, `commit` and `built_with`; it is checked at admission
  and never copied into the signed document. The signer workflow is fixed
  by admission (`plugin-release.yml`), not entry data. `runtime_api` and
  required features stay in the package descriptor, checked by the install
  path and previewed with `pohunek plugin compat`.
- Core cap: there is no "last proved core" upper cap on an entry range:
  the range runs from the computed floor to the next major (see
  [Compatibility declaration](#compatibility-declaration)), never to the
  next minor. Admission already refuses a range that excludes the pinned
  core tag (`core-excludes-core-tag`, `crates/xtask/src/plugin_index/admit.rs:425`);
  runtime plugins are re-proved per core release (the release plugin
  proof is runtime-only), and the fix for a failed re-proof is
  de-admission. A context package such as the assistant is not re-proved
  per core release: the published-shape bundle test in
  `crates/knowledge/tests/` keeps its reader honest against the oldest
  admitted bundle shape.
- Default URLs and the channel file: the official index URLs are compiled into
  the CLI (`crates/cli/src/commands/plugin_index.rs:32`, `:52`), and the
  channel file (`plugin-index-channel.json`) names only the endorser key id
  (`IndexChannel`, `crates/package/src/index_channel.rs:86`).
- Mirror: a mirror is available only through `--index-url`, which replaces
  the transport, never the trust root: the daemon still verifies the fetched
  document (see the [trust model](runtime-packages.md#trust-model)). This
  stands until a user asks for a configured mirror.

## Release snapshot

From the release that ships the snapshot, a core release takes the official set
of its day from `packaging/official-plugins.lock.json`, a snapshot of the
official tier of the index, and proves every locked plugin against its exact
artifacts before it ships, from its own CI. The plugin archives themselves are not bundled into
the core release archive or its signed catalog yet: a host installs a locked
plugin from the plugin's own release through the index, exactly as it installs
one admitted after the snapshot. What the release does with the lock is refuse
to publish while a locked plugin is unproven.

**The lock.** `packaging/official-plugins.lock.json` (schema 1) is the
release's reproducible input. One entry per official runtime package, sorted by
package id and at the highest admitted version unless the reviewed exclusion
file pins it, with `repo`, `repo_id`, `tag`, `package_id`, `runtime_id`,
`version`, `sha256`, `platforms` and `index_sequence` (the official index the
entry was taken from). A context package serves no runtime and stays out of the
lock.

`cargo xtask plugin sync-lock` reads the published signed index, verifies it
with the daemon's own verifier against the committed trust anchor
(`packaging/runtime-catalog-anchor.json`) and channel file
(`packaging/plugin-index-channel.json`), and rewrites the lock. The signed entry
carries no source metadata: `[source]` is admission-only. The command therefore
reads the source of every entry from the entries tree of the same index
release, the tag `index-<sequence>` the index repository publishes with the
document, and cross-checks it: the repository and the tag must be the ones the
signed release URL names, the digest, platforms and URL must equal the signed
entry, and the archive must be `<package_id>-<version>.tar.zst` in that
release. No credential is involved; the lock is a committed file, so a change
of the official set is a reviewed core pull request. An unchanged lock is not
rewritten.

`cargo xtask plugin lock-check` compares the committed lock with the live
index. A locked archive the index no longer authorizes (its version dropped, or
another digest admitted under it, which is how a withdrawn release is
revoked) fails with exit 1; an index that admits a newer version than the lock
carries only warns. The nightly CI tier runs the check, so the drift is visible
every day, and the release refuses a revoked lock.

**Reviewed exclusions and pins.**
`packaging/official-plugins.exclusions.json` (schema 1) is the reviewed input
for a hotfix that must leave an official package out or hold it at one
version. `sync-lock` reads it, never the other way around, and stays the only
writer of the lock. Each entry names `action` (`exclude` or `pin`), the
`package_id`, a `reason`, and for a pin the `version`:

```json
{
  "schema_version": 1,
  "entries": [
    {
      "action": "pin",
      "package_id": "pohunek.runtime.muse",
      "version": "0.2.0",
      "reason": "0.3.0 cannot pass the proof; hold the previous version"
    },
    {
      "action": "exclude",
      "package_id": "pohunek.runtime.cline",
      "reason": "owner-approved drop while the plugin catches up with the core fix"
    }
  ]
}
```

`sync-lock` refuses an unknown package id, a malformed entry, a duplicate, an
unsorted list or a missing file by name before it writes anything. It records
the applied exceptions in the lock's `exclusions` array, so the snapshot shows
why an entry is absent or held. An `exclude` removes the package from the lock;
a `pin` writes the index entry of that exact version, and only while the
current index still lists it with the digest the previous lock records. A pin
holds a version, never an archive the index revoked: a version the index
dropped, or one it now lists with another digest, is refused by name.
`lock-check` exempts the pin from the drift warning that the index admits a
newer version above it, because holding that version is the reason the pin
exists; its revocation check stays, like every other entry's. When every
official package is excluded, the lock has no entries and records all the
exclusions; the proof protocol then proves zero plugins and a core-only hotfix
can ship. An empty lock whose exclusions do not cover every runtime package the
index publishes fails `lock-check`: that file was truncated or emptied by hand,
not reviewed. The proof step itself cannot see the index, so it only requires a
reviewed exclusion record, and for an empty lock that also had no exclusion it
is refused as a truncated file.

**Release prep.** `scripts/release` runs `sync-lock` on the release tree and
commits the result with the version bump (a rerun of an already bumped
tree runs `lock-check` instead). `--skip-plugin-lock` keeps the committed
snapshot for an offline release; the check still runs.

**Protocol (release and nightly rehearsal).** `.github/workflows/release-evidence.yml`
runs it for a release and for the nightly tier. The proof runs in this
repository, not in the plugin's, and that is a deliberate trade-off:

1. **Lock gate.** `cargo xtask plugin lock-check` fails when the published index
   no longer authorizes a locked archive, before anything is proved.
2. **Dispatch.** `scripts/release-workflow/prove-plugins` calls
   `POST /repos/zajca/pohunek/actions/workflows/plugin-proof.yml/dispatches`
   once per lock entry, with `ref` = the ref of this run and the inputs
   `core_ref`, `core_version`, `core_commit`, `core_run_id`, the lock entry
   (`repo`, `tag`, `package_id`, `version`, `package_sha256`, `platforms`,
   `index_sequence`) and `correlation_id = <run id>-<attempt>-<package id>`.
   The job needs `actions: write` and nothing else; no App installation token
   is involved, and nothing is written outside this repository.
3. **Proof.** `plugin-proof.yml` runs per locked platform on its own runner. It
   takes the kit bundle and the core daemon archive from `core_run_id` as
   ordinary workflow artifacts of this repository (so a proof never waits for a
   publication), checks the kit bundle's digest and its attestation from
   `zajca/pohunek/.github/workflows/release-evidence.yml`, downloads the locked
   release asset and checks `package_sha256`, reads the entry from
   `index-<sequence>/official/<package_id>/<version>.toml`, verifies the asset's
   own provenance with the admission predicate above - the signer is core's
   reusable `zajca/pohunek/.github/workflows/plugin-release.yml`, the signer
   digest is the object of the `zajca/pohunek` tag `[source].built_with`, and
   `--source-ref refs/tags/<source.tag>` with `--source-digest <source.commit>`
   qualify it - and runs `pohunek-plugin-kit prove` with the three core binaries
   extracted from the daemon archive. The provenance step runs after the entry
   download because its four values come from that entry, never from a string
   the lock does not carry. The runtime program of the package never runs. The
   proof merges the per-platform evidence, attests `evidence.json` and uploads
   `release-proof-<correlation_id>`. The merged document is
   `{schema_version: 1, correlation_id, core_version, core_commit, core_run_id,
   repo, tag, package_id, version, package_sha256, index_sequence, platforms}`,
   where `platforms` maps every locked platform to `{"status": "pass"}`.
   The job waits for the job that attests the kit (`attest` in a release,
   `attest-kit` on the nightly tier, exactly one of which always runs), because
   the kit's attestation is one of the two checks the proof performs.
4. **Wait.** One core job polls every run every 60 s, with a 120-minute budget
   per plugin measured as wall time (the proofs run at the same time); the first
   failure or timeout cancels every run still going, and a cancel that is
   refused is reported, never swallowed.
5. **Collect.** The job downloads the artifact and runs `gh attestation verify
   evidence.json --repo zajca/pohunek --signer-workflow
   zajca/pohunek/.github/workflows/plugin-proof.yml --source-ref <the
   dispatched ref> --deny-self-hosted-runners`, then checks the content:
   `correlation_id`, `core_version`, `core_commit`, `core_run_id`, `repo`, `tag`,
   `package_id`, `version`, `package_sha256` equal to the lock entry and
   `index_sequence` equal to the lock, with a pass for every locked platform.
   It then checks the digest
   of the downloaded release asset. The evidence and the run URL become the
   release evidence.
6. **Failure.** A 5xx and a secondary rate limit are retried three times with
   backoff; a 404 (the workflow is missing at that ref) and any other 403 (the
   job lacks Actions write) fail at once with a named error. Any non-pass fails
   the job, `assemble` does not run and nothing is published. Release mode has no
   "skip this plugin" switch: when a plugin cannot pass, the index's revocation
   path is the answer, not a release flag.
7. **Rehearsal.** The same path on the nightly tier. A `main`-tier or
   pull-request rehearsal skips the protocol, because those runs build no kit
   bundle, and because GitHub serves the dispatch endpoint only for a workflow
   that exists on the default branch: the file this PR adds can be dispatched
   from the first nightly after it merges, not from a pull-request rehearsal of
   the branch that introduces it.

**Trust: which checks carry it.** Two checks inside the proof carry the trust,
and only one of them is a statement from outside core:

- the kit bundle's attestation, which is core's own statement about the bundle
  the proof executes;
- the plugin archive's provenance, signed by core's reusable
  `zajca/pohunek/.github/workflows/plugin-release.yml` when the plugin
  repository's release called it at the core tag the entry names, qualified by
  that tag object and by the entry's source commit. This is the only statement
  about the archive that does not come from core's own run.

The evidence attestation that core collects afterwards is a third thing, and it
is **weaker than it looks**: it is produced by
`zajca/pohunek/.github/workflows/plugin-proof.yml`, a workflow core dispatched
itself, over an artifact core reads back from the run id it dispatched. It
restates what collect already knows and adds no trust of its own; it is kept so
that the record is signed and portable, not because it proves anything about the
plugin. The evidence says "these exact release assets install and load with
these exact core binaries on these platforms", which is not a statement made by
the plugin's maintainers, and the guide does not present it as one. A plugin
release whose archive carries no such provenance fails the proof by name.

**Why not a caller in each plugin repository.** The earlier shape required
every plugin repository to carry `.github/workflows/release-proof.yml` at its
locked tag and dispatched it there. A plugin tag is immutable, so a locked tag
can never gain that file; the caller could only arrive with a new plugin release
that pins a core tag carrying the reusable workflow, which needs a core release
first. That ordering deadlocks every core release, a security hotfix included.
Running the proof from core removes the ordering entirely.

Owner setup for the protocol: nothing. The proof uses the run's own token with
`actions: write` granted by the calling job (`ci.yml`, `release.yml`), reads
public plugin releases, and writes nothing outside `zajca/pohunek`. The kit
publisher App and its `plugin-kit-publish` environment remain for the kit's own
publication path ("Kit bundle"), which this protocol does not use.

## Documentation split

- A plugin's own repository documents the plugin: what it integrates with, its
  install, configuration, limits, and what was verified against the real
  upstream.
- Core documents the contract plugins build on: the descriptor and manifest
  schemas, `runtime_api` and the runtime features, the integration handlers,
  the plugin kit, the reusable workflows, the index format and this page. Core
  adds no page for a new plugin.
- The existing pages for the four official runtimes ([Pi](pi-package.md),
  [Codex](codex-package.md), [Claude Code](claude-package.md) and
  [Hermes](hermes-package.md)) stay until each moves.

## Core boundary

Core owns the descriptor and manifest schemas, `runtime_api` and the runtime
features, the integration handlers, the plugin kit, the reusable plugin
workflows, the index format and verifier, and the release catalog. Change core
only for a core capability a plugin needs; do not add a directory under
`runtime-packages/` or `compat/`, a package job to
`.github/workflows/ci.yml`, or a test about one plugin to a core crate.
