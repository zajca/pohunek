## Unreleased (2026-11-28, Linux Arm64 release archives, #2557)

- The release publishes `pohunek-cli-*` and `pohunek-daemon-*` archives for
  `aarch64-unknown-linux-gnu` and `aarch64-unknown-linux-musl`, alongside the
  x86_64 and Apple Silicon ones. The Arm64 builds run natively on the
  `ubuntu-24.04-arm` image (still the glibc floor of the shipped binaries, so
  the `glibc-check` reasoning is unchanged) in a new `binaries-arm` job of
  `release-build.yml`, kept separate from `binaries` because a job whose
  `runs-on` is an expression may not use the rust cache and because the arm
  cache must never restore the x86_64 `ci-` entry. mold and sccache ship
  x86_64 binaries only, so the arm job links with the default linker and
  builds without sccache; the rust cache key `release-linux-arm` covers it.
- The libghostty-vt pin gains the `aarch64-linux-gnu.2.39` and
  `aarch64-linux-musl` Zig targets. Each workflow's cross-build producer job
  (`libghostty-cross`, renamed from `libghostty-darwin` in `release-build.yml`
  and `release-evidence.yml`) cross-builds the Arm64 Linux libraries with the
  pinned x86_64 Zig and hands them to the arm64 jobs through the new
  `.github/actions/libghostty-vt-linux-arm` action, which mirrors
  `libghostty-vt-macos`: download, native `--probe-native`, `--verify`, export
  `LIBGHOSTTY_VT_DIR`. The ci.yml producer keeps its `libghostty-darwin` id
  (the reuse machinery pins it) and now runs on every pull request, so the
  Arm64 lane always has its library.
- The compatibility machinery declares the two targets: `DECLARED_TARGETS`
  gains them (`crates/xtask/src/attestation.rs`), `compat/matrix.json` gains
  the eight rows (four runtimes × two targets), and
  `scripts/release-workflow/row-matrix` maps them to `ubuntu-24.04-arm` with
  per-architecture daemon patterns. The row and smoke artifacts carry the
  runner in the name (`attestation-<runner>`, `release-consumer-<runner>`,
  `row-results-<runner>`, `matrix-junit-<runner>`) because two Linux runners
  of different architectures now upload to one run and an artifact name
  collision fails the upload. The archive smoke runs one leg per daemon
  architecture, with explicit selectors, so no leg ever runs the other
  architecture's archive.
- The release policy (`packaging/release-policy.json`) lists the four new
  archive slots; everything downstream (assembly, catalog, inventory,
  attestation) is data-driven from it.
- CI runs the worker and platform contract tests on an Arm64 Linux runner: the
  new `worker-contracts-arm` lane runs clippy and nextest for
  `pohunek-platform`, `pohunek-paths`, `pohunek-worker-protocol` and
  `pohunek-session-worker`, plus `-p pohunek-cli --test all daemon_packaging` (the
  `install-daemon.sh` acceptance, exercised natively on the target
  architecture). It uploads no JUnit report: the same tests already report
  from the x86_64 lanes, and the duplicate check reads those. The
  `test-selection-verdict` gates the lane; it never skips but on the docs-only
  path, and it is not a reuse consumer.
- `scripts/provision-hermes-compat` gains the pinned CPython
  (`3.12.13+20260807`, `install_only_stripped`) for `Linux/aarch64`, so the
  release-mode Hermes verification of the Arm64 archives runs on the arm64
  builder.
- The Hermes operator guide (and with it the operator skill of
  `pohunek.runtime.hermes`, bumped to 1.3.1 so the version gate accepts the
  changed payload) names the Arm64 Linux attestation targets next to Linux
  x86_64 and Apple Silicon.
- The Linux plugin kit bundle stays x86_64-only (`kit-linux`); the tap and
  Homebrew side is untouched (the issue does not name it).
