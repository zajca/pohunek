---
name: release
description: >-
  Cut a pohunek release with scripts/release — bump the workspace version, tag
  vX.Y.Z, push, verify the GitHub Actions Release workflow builds and
  publishes the glibc + MUSL x86_64 and aarch64 Linux binaries, publish the
  reviewed release post, and drive the downstream updates. Use when the user
  asks to cut or publish a new version.
---

# release — cut and publish a release

Wraps `scripts/release` and the `Release` GitHub Actions workflow
(`.github/workflows/release.yml`). Do the version bump through the script — never
hand-edit `Cargo.toml`/`Cargo.lock` versions or hand-craft the tag.

## Preconditions (the script enforces these; check them first)

- On the release branch — `main` by default (override with
  `POHUNEK_RELEASE_BRANCH`). The script aborts if you are on another branch.
- Working tree is clean. Commit or stash first; the script aborts on a dirty
  tree.
- The gates pass on the commit being released. The Release workflow re-runs
  fmt/clippy/test (the nextest shards CI runs, plus doctests) + `docs check` on
  the tag, so a red commit publishes nothing — run the `gates` skill before
  tagging to fail fast locally.
- The target tag does not already exist.
- `LIBGHOSTTY_VT_DIR` names a **prebuilt libghostty-vt for the host target**.
  `scripts/release` calls `cargo xtask` (`:338`, `:386`, `:395`, `:412`), and `xtask`
  carries `default = ["libghostty"]` and reaches `pohunek-terminal-ghostty-sys`
  through `pohunek-terminal` and `pohunek-cli`, so the host build compiles it. An
  unset variable fails with ``the `libghostty` feature needs LIBGHOSTTY_VT_DIR``
  (`crates/terminal-ghostty-sys/build.rs:59-63`); a directory built for another
  target fails with `... was built for target Some("x86_64-unknown-linux-musl")
  but cargo builds for x86_64-unknown-linux-gnu` (`:79`). The musl directory is the
  wrong one to point at while building for the host. Check it with
  `grep rust_target "$LIBGHOSTTY_VT_DIR/BUILD_INFO"` (the key
  `scripts/build-libghostty-vt:328` writes) before starting.

## Steps

1. **Compare the compatibility constants.** The script diffs these constants
   between the previous tag and `HEAD`: `STORE_SCHEMA_VERSION`
   (`crates/service-config/src/lib.rs`), `PROTOCOL_VERSION` and
   `MIN_PROTOCOL_VERSION`
   (`crates/protocol/src/version.rs`), the worker protocol `CURRENT_VERSION` and
   `PREVIOUS_VERSION` (`crates/worker-protocol/src/version.rs`),
   `WORKER_JOURNAL_SCHEMA_VERSION` (`crates/daemon/src/runtime/lifecycle.rs`),
   `EXPECTED_INTEGRATION_VERSION` (`crates/protocol/src/integration.rs`), and
   the plugin-facing `SUPPORTED_SCHEMA` and `SUPPORTED_RUNTIME_API`
   (`crates/daemon/src/agent/host/definition.rs`). A change to one of the
   upgrade-contract constants alters the upgrade contract in
   `.agents/instructions/project.md` ("Upgrade window"); a change to one of
   the plugin-facing two does not, but means published plugins no longer
   load and a plugin release is required (step 9). Either way the release
   needs a notes file with one line naming each changed constant and what
   an operator must do. Write it before the dry run and pass it as
   `--notes FILE`; the script aborts when a changed constant has no line.
   The script's constant list is `compat_constants` in `scripts/release`;
   add a constant there in the same change that introduces it.

2. **Confirm the bump.** Determine `patch`, `minor`, `major`, or an explicit
   `X.Y.Z` from the user's request ("minor release" → `minor`).

3. **Dry-run first.** Show what will happen without changing anything:

   ```bash
   scripts/release <patch|minor|major|X.Y.Z> [--notes FILE] --dry-run
   ```

   This prints the current and next version, the tag, the knowledge-log
   fragments the release would file, the folded `CHANGELOG.md` section that
   becomes the release body, and whether the release notes cover any changed
   compatibility constants. It also describes the commit, evidence checks, and
   pushes it would perform. Confirm that matches intent.

4. **Cut the release.** Run the real thing:

   ```bash
   scripts/release <patch|minor|major|X.Y.Z> [--notes FILE]
   ```

   Before it writes anything, review the official plugin snapshot the release
   takes. The script runs `cargo xtask plugin sync-lock` on the release tree
   and commits the rewritten `packaging/official-plugins.lock.json` with the
   version bump, so the release records the official set of its day. Run the
   same command yourself first to see the diff: it reads the published signed
   index, verifies it, and records one entry per official plugin at its highest
   admitted version. `cargo xtask plugin lock-check` prints the drift without
   writing (it fails when the index no longer authorizes a locked archive, and
   warns when the index admits a newer one). `--skip-plugin-lock` keeps the
   committed snapshot when the release must run offline; the check still runs.
   A plugin that cannot pass the release proof is not deleted by a flag here:
   the index revokes or re-admits it, and a core pull request updates the lock
   (see [Release snapshot](../../docs/knowledge/guides/plugin-repositories.md#release-snapshot)).
   The script also refreshes the lock of the standalone measurement spike
   (`spikes/libghostty-vt/Cargo.lock`) with a targeted `cargo update` of its two
   path crates and runs `cargo metadata --locked` on it, because the `docs` job
   of `ci.yml` fails a candidate whose spike lock is one version behind
   (#2764). Nothing to do by hand, but if that check refuses the tree, run the
   refresh it prints and commit the result before releasing.
   A hotfix that must leave a plugin out, or hold it at one version, edits the
   reviewed `packaging/official-plugins.exclusions.json` instead of the lock:
   `sync-lock` applies it, records the applied exceptions in the lock, and
   refuses an unknown package id or a malformed entry by name. A pin resolves
   only to a version the current index still lists with the digest the previous
   lock records, so a version the index revoked is refused by name instead of
   being copied across; `lock-check` exempts the pin from the drift warning
   alone and keeps its revocation check. When every official runtime package is
   excluded, the lock is empty and the release proves zero plugins, so it ships
   core only and is not blocked by the proof; `lock-check` fails an empty lock
   whose exclusions do not cover every package the index publishes, because
   such a lock was truncated rather than reviewed.

   The script files the `docs/knowledge/log.d/` fragments under `## X.Y.Z` in
   `docs/knowledge/log.md` and removes them (`cargo xtask docs log fold`),
   folds the `changelog.d/` fragments into a `## X.Y.Z - <UTC date>` section of
   the committed `CHANGELOG.md` and removes them (`scripts/changelog fold`),
   bumps `version` in `[workspace.package]` in `Cargo.toml`, refreshes
   `Cargo.lock`, commits all of it as `Release vX.Y.Z`, and requires successful main and
   nightly CI evidence for that commit before creating an annotated tag
   `vX.Y.Z`. Evidence is a run on the commit itself or a `workflow_dispatch`
   run that tested the same git tree; `scripts/ci-evidence` prints which run
   matched and whether by `sha` or by `tree`. A `main` push reuses the newest
   green same-tree legs while `CI_REUSE_PUSH` is `true` (`scripts/ci-reuse`);
   the evidence union names every per-job source run (`run_ids`). By default it pushes the release
   branch before waiting for evidence and pushes the tag after verification.
   With `--no-push`, it checks only already-existing evidence and leaves the
   commit and tag local;
   it does not dispatch CI or push either ref. After local tagging, the script
   reminds you to push the release branch and tag manually. If the evidence
   check fails or times out, resolve the CI issue and rerun with the same
   explicit `X.Y.Z`; the workspace is already bumped, so do not request another
   relative bump such as `patch`.

   **Release from a maintenance branch (`POHUNEK_RELEASE_BRANCH=release/X.Y`).**
   The release commit holds the version bump, the `## X.Y.Z` section of
   `docs/knowledge/log.md` and the deletion of the folded `log.d` fragments on
   that branch only. A `main` below the tag derives a runtime catalog sequence
   below the published one and fails the upgrade job of every PR (v0.37.1,
   2026-10-27), and fragments left on `main` are folded a second time. After
   tagging, the script runs `scripts/release --check-forward-port vX.Y.Z`
   against `origin/main` (`POHUNEK_MAIN_REF` overrides the ref; no network, so
   `git fetch origin main` first) and exits non-zero while `main` lacks any of
   them. The release is not done until it passes. Open a PR to `main` that
   does only what the check names as missing:
   - only when the check reports `main` below the tag: set the `version` of
     `[workspace.package]` in `Cargo.toml` to `X.Y.Z` and run
     `cargo update --workspace --offline` (never check out the tag's
     `Cargo.toml` or `Cargo.lock`: that reverts the members and dependencies
     `main` gained since the branch was cut), then refresh the spike
     workspace's lock, which that update never reaches:
     `cargo update --manifest-path spikes/libghostty-vt/Cargo.toml -p pohunek-terminal -p pohunek-terminal-ghostty-sys`.
     The `docs` job of `ci.yml` resolves that lock with `--locked`, so one
     version behind fails `main` as well (the check names it). When `main` is
     already at or above `X.Y.Z` (for example v0.43.2 cut after 0.44.0
     shipped) leave the version alone: setting it would downgrade `main` below
     a published tag.
   - only when the log section is missing: copy the `## X.Y.Z` section of
     `docs/knowledge/log.md` into `main`'s log in version order.
   - only for fragments the check names: `git rm` exactly those (never the whole
     `log.d`, which holds unreleased fragments).
   - only when the check reports a stale spike lock: run the
     `cargo update --manifest-path spikes/libghostty-vt/Cargo.toml -p pohunek-terminal -p pohunek-terminal-ghostty-sys`
     it prints, which leaves the workspace lock alone.

   Merge it, fetch, and rerun the check. The next release from `main` also
   refuses while its workspace version is below the highest published tag.

5. **Publish the notes.** The compatibility notes of step 1 are published with
   the release post: step 8 puts them after the end marker and sets the whole
   body in one edit. Do not edit the body with the notes file alone.

6. **Record the release.** Via the `github-workflow` skill, comment the
   version/tag and release URL on any issue whose delivery this release
   completes (or opens a dedicated tracking issue beforehand when the release
   itself is planned work), and update the project status accordingly. Verify
   the writes from the API response.

7. **Verify the Release workflow — do not trust, confirm.** Pushing the `vX.Y.Z`
   tag triggers `.github/workflows/release.yml`, which runs the fmt/clippy/test
   gate + docs-gate, then builds `pohunek` and `pohunekd` for
   `x86_64-unknown-linux-gnu` (dynamic glibc, primary),
   `x86_64-unknown-linux-musl` (fully static, runs on any x86_64 Linux),
   `aarch64-unknown-linux-gnu` and `aarch64-unknown-linux-musl` (native
   `ubuntu-24.04-arm` build), and `aarch64-apple-darwin`,
   packages per-component tarballs with sha256 checksums in read-only build jobs
   (`release-build.yml`), builds the official runtime package archives, runs the
   compatibility rows, assembles and signs the runtime catalog and rebuilds the
   daemon archives with a `runtime/` directory (`release-evidence.yml`), runs the
   network-isolated archive smoke, and only then the single `publish` job (the
   only job with a write token, no checkout) verifies the complete inventory,
   creates a draft release, uploads and checks it, and publishes it. The
   TypeScript SDK tarballs `pohunek-ts-{protocol,sdk,testkit}-X.Y.Z.tgz`, each
   with a `.sha256`, are part of the same inventory. Watch it to completion:

   ```bash
   gh run watch "$(gh run list --workflow=release.yml --limit 1 --json databaseId --jq '.[0].databaseId')"
   gh release view "vX.Y.Z"   # confirm the tarballs + .sha256 (incl. the three pohunek-ts-*.tgz) are attached
   ```

   Note for Arm64 Linux: the `binaries-arm` Hermes steps (setup-python, setup-uv,
   `provision-hermes-compat`, `xtask hermes compatibility`,
   `smoke-hermes-plugin-release`) run when `mode == 'release'` or on the nightly
   tier (`inputs.nightly == 'true'`), so a pull-request rehearsal never
   exercises them but the nightly rehearsal does (#2768). A failure there stops
   the release before `publish`, so it is safe.

   **Also confirm the tap CI of the bump.** The published release dispatches
   `zajca/homebrew-pohunek`, whose `bump.yml` rewrites the formula, pushes to
   `main` and now starts the tap CI for that commit itself — a `GITHUB_TOKEN`
   push starts no workflow, so the tap dispatches `ci.yml` explicitly, once per
   bump run and only when a formula changed. Do not look for the newest tap run,
   and do not take the newest commit that touches `Formula/pohunek.rb` either: at
   this point in the procedure the `notify-tap` → `bump` → `ci` chain is still
   running, so the newest formula commit is the *previous* release's bump — and
   that one has a dispatch run of its own, so "a run exists" proves nothing.
   Wait for this release's bump and select it by the message it writes
   (`Update pohunek to X.Y.Z`). An empty result means the tap has not bumped yet:
   watch the `bump.yml` run instead of concluding anything — and do not run the
   `ci.yml` lookup with an empty value, because `--commit ""` drops the filter
   and lists the previous release's runs:

   ```bash
   gh run list --repo zajca/homebrew-pohunek --workflow=bump.yml --limit 3 \
     --json databaseId,status,conclusion,createdAt
   bump=$(gh api 'repos/zajca/homebrew-pohunek/commits?path=Formula/pohunek.rb&per_page=10' \
     --jq '[.[] | select(.commit.message | startswith("Update pohunek to X.Y.Z"))][0].sha')
   if [ -z "$bump" ]; then
     echo "the tap has not bumped to X.Y.Z yet: watch its bump.yml run"
   else
     gh run list --repo zajca/homebrew-pohunek --workflow=ci.yml \
       --event workflow_dispatch --limit 10 \
       --json databaseId,status,conclusion,headSha,createdAt,url
   fi
   ```

   Substitute the version being released for `X.Y.Z` in both places. Pick the run
   whose `headSha` **is** `$bump` or a descendant of it — the tap dispatches with
   `--ref main`, so the run carries tap `main`'s tip at dispatch time, which is
   normally the bump commit but not always (a second formula bump or a hand-made
   push in between moves it). Settle a candidate with:

   ```bash
   gh api "repos/zajca/homebrew-pohunek/compare/$bump...<headSha>" --jq .status
   # identical or ahead: this run includes the bump. behind or diverged: it does not.
   ```

   Only when no dispatch run from this window includes the bump is the dispatch
   itself the thing that did not happen: read the `bump` run's conclusion before
   going further. Do not filter with `--commit "$bump"` — a run that includes the
   bump as an ancestor does not match it exactly, and you would discard the run
   that actually tested this release.

   A red tap run blocks nothing in this repository, but it means brew users
   install what the tap CI could not verify, so read the run's jobs **and the
   steps that failed in them** rather than its overall conclusion:

   ```bash
   gh run view <id> --repo zajca/homebrew-pohunek --json jobs \
     --jq '.jobs[] | "\(.conclusion)\t\(.name)\t\([.steps[] | select(.conclusion == "failure") | .name] | join(", "))"'
   ```

   `formula (pohunek)` and `formula (pohunek-companion)` passing is the bar: those
   are the formulae this release actually moves. A red surface leg
   (`formula (pohunek-gui)`, `formula (pohunek-web)`) is the known protocol drift
   only when the failed step is **Check that the installed core supports the
   surface protocol** (the step that runs `scripts/check-compatible`); a surface
   leg that failed at Audit, Install, Test or the attestation is a real defect,
   and so is any red core leg. Those get fixed or hotfixed rather than noted.

   `SURFACE_PROTOCOL` in the tap `ci.yml` records what the released surface
   formulae speak, and `scripts/check-compatible` checks the installed core
   against exactly that number. It is raised in the same change that bumps those
   formulae to releases speaking the new protocol — raising it before such a
   release would make the check pass for binaries that still speak the old one.
   While it says 3 and the core speaks 5..5, the surface legs fail and that is
   the truth about the tap, not a misconfiguration (#1922).

8. **Release post (required).** pohunek.dev shows only the part of the release
   body between `<!-- pohunek-changelog:start -->` and
   `<!-- pohunek-changelog:end -->` (ecosystem changelog contract, #1588), so
   that block is a post written for people, with the folded changelog section
   under it. Every release gets one, a patch release included.

   - **Draft.** As soon as step 4 has made the `Release vX.Y.Z` commit (the
     script then waits for CI evidence, which leaves time to write and review),
     print the skeleton from the release tree; before that, write from the
     section the step 3 dry run prints:

     ```bash
     POST=$(mktemp -t pohunek-vX.Y.Z-post.XXXXXX)   # outside the checkout; keep the path
     scripts/changelog notes X.Y.Z --post > "$POST"
     ```

     The file stays outside the release checkout: an untracked file there makes
     a rerun of `scripts/release` (step 4) refuse the dirty tree.

     It holds the markers, the parts to write (each carries
     `TODO(release-post)`) and `### Full changelog` with the folded section, its
     kind headings moved one level down. Do not edit the full changelog; a wrong
     entry is fixed in `CHANGELOG.md` of a later release.
   - **Write** to this shape (the prose is an example of the tone, not text to
     reuse):

     ```markdown
     <!-- pohunek-changelog:start -->
     Two or three sentences: what this release is about and who notices it.

     ### What's new

     **Sessions keep their profile when you resume them.** You can stop a
     session and pick it up later with the same agent and options, so long work
     survives a reboot without setting it up again.

     ### Upgrading

     Restart the daemon after installing; existing sessions are kept. Nothing
     else to do.

     ### Full changelog

     #### Added
     ...
     <!-- pohunek-changelog:end -->

     ## Compatibility notes

     One line per changed compatibility constant (the step 1 notes file);
     no section when none changed.
     ```

     Style: each highlight says what a user can now do and why it matters, in
     plain words, naming only the commands, flags and settings a user types.
     No internal jargon: no crate, module, constant, job or test names, no
     agent or CI process terms, no issue numbers in the prose (the full
     changelog links them). Two to five highlights for a minor release, one or
     two for a patch. Every breaking entry and every action an operator must
     take (restart, re-pair, package upgrade, changed compatibility constant)
     appears under `Upgrading`; write "Nothing to do" when that is true.
   - **After the end marker** goes only what the website must not show: the
     compatibility notes of step 1 (step 5 publishes them only through this
     body) and the assistant digest of step 9.
   - **Review.** Send the full body to the release coordinator or the owner and
     publish only after their explicit approval of that text. Before
     publishing, each check prints the value after it:

     ```bash
     grep -c 'TODO(release-post)' "$POST"                      # 0
     grep -cx '<!-- pohunek-changelog:start -->' "$POST"        # 1
     grep -cx '<!-- pohunek-changelog:end -->' "$POST"          # 1
     ```

   - **Publish** right after step 7 shows the release published. The Release
     workflow publishes the release without the markers, so the body has none
     from publication until this edit, and a site run inside that window
     records the release without the post (the website check below catches
     it). This edit sets the whole body, compatibility notes included (step 5).
     Confirm:

     ```bash
     gh release edit "vX.Y.Z" --notes-file "$POST"
     gh release view "vX.Y.Z" --json body --jq .body | grep -c 'TODO(release-post)'   # 0
     ```

   - **Website.** pohunek.dev `follow-release` (every 3 hours, or a manual
     dispatch, see step 10b.1; the core Release workflow does not notify it) records a
     release's body the first time it sees the release and keeps that record
     when the body changes later: the marked block as `source:
     "release-notes"`, or, for a body without markers, a list of pull request
     titles as `source: "generated"`. Check the recorded entry after the site
     has followed the release:

     ```bash
     gh api -H 'Accept: application/vnd.github.raw' \
       repos/pohunekd/pohunek.dev/contents/src/data/changelog/pohunek.json \
       | jq -r '.releases[] | select(.tag == "vX.Y.Z") | .source, .markdown' | head -4
     ```

     It prints `release-notes` and the post's intro. When the site recorded an
     earlier body, open a pohunek.dev pull request that sets that entry's
     `source` to `"release-notes"` and its `markdown` to the text between the
     markers of the published body, trimmed.
   - **X.com thread (required).** The owner announces each release on X.com.
     Draft the thread from the approved release post (the text between the
     markers) as sent for review, so the owner reviews both together; redraft
     it when the review changes the post. The skill never posts to X.com and never asks for X credentials:
     publishing is the owner's action.
     - **Shape.** English, 3 to 5 posts for every release, a patch included,
       each at most 280 characters. A URL counts as 23 characters
       whatever its length. The first post says what the release is and links
       `https://github.com/zajca/pohunek/releases/tag/vX.Y.Z`; the following
       posts each carry one highlight of the release post, in plain words and
       in the post's order; the last post may link `https://pohunek.dev`. Name
       only commands, flags and settings that the published release post names.
       Make no claim the release post does not make: no performance numbers,
       platform support or "now works everywhere" that the post does not state.
       Follow the post's `Upgrading` section when a highlight needs an operator
       action. No emoji, no hashtags.
     - **Plugin releases.** A plugin release that ships in the same cycle
       (`pohunekd/plugin-assistant` of step 9 included) is never part of the
       thread. Once its release is verified (attestation checked) and the
       plugin is admitted to the official plugin index, it gets a separate
       single-post file, checked like the thread. Until then it is only a note
       to the owner that it is not yet postable.
     - **Draft file.** Write the posts to a file outside the checkout, in order,
       separated by a line holding only `---`, with no numbering inside the
       text. The file holds posts only; notes for the owner (a pending plugin
       post, a link to confirm) go in the artifact or report next to it.
     - **Length check.** Print each post's length; every value must be at most
       280:

       ```bash
       X=$(mktemp -t pohunek-vX.Y.Z-x.XXXXXX)   # outside the checkout; keep the path
       python3 -I -c 'import re,sys; ps=open(sys.argv[1]).read().split("\n---\n"); print([(i,len(re.sub(r"https?://\S+","x"*23,p.strip()))) for i,p in enumerate(ps,1)])' "$X"
       ```

       A post over 280 is shortened, not split into more posts than the
       thread allows.
     - **Review.** Hand the draft to the owner: for a manager session a board
       artifact (`board.sh artifact`), otherwise the file path in the report of
       step 11. State that nothing was published. The thread is posted only
       after the release post is published and the website entry is checked.

9. **Release `pohunekd/plugin-assistant`.** A plugin release is **required**
   when a trigger below fires; otherwise it is **optional** and decided at
   release time (for example to ship refreshed knowledge or CLI text), with
   the decision recorded in the release record either way. When no trigger
   fires and no optional release is decided, skip steps 9 and 9b: a published
   plugin stays installable on later core releases of the same major while
   its index `core` range admits them (step 9b). A decided release, required
   or optional, runs after the core release is verified, because the plugin
   release workflow builds the package with the `xtask` of a published core
   tag. In a clone of `pohunekd/plugin-assistant`:

   ```bash
   scripts/assemble-bundle <checkout of the vX.Y.Z tag>   # refreshes package/bundle
   # package/runtime.toml: version = "X.Y.Z"
   # .github/workflows/release.yml: uses ...plugin-release.yml@vX.Y.Z and core-tag: vX.Y.Z
   git add -A package .github && git commit -m "Release X.Y.Z"   # new bundle pages are untracked: no `-a`
   test -z "$(git status --porcelain)"                           # nothing may stay out of the tag
   git push origin main
   git tag vX.Y.Z && git push origin vX.Y.Z
   gh run watch "$(gh run list --repo pohunekd/plugin-assistant --workflow=release.yml --limit 1 --json databaseId --jq '.[0].databaseId')"
   gh release view vX.Y.Z --repo pohunekd/plugin-assistant   # archive + SHA256SUMS attached
   ```

   Verify the attestation (`gh attestation verify <archive> --repo
   pohunekd/plugin-assistant --signer-workflow
   zajca/pohunek/.github/workflows/plugin-release.yml`; the archive is signed by
   the core reusable workflow, so the bare form fails), then append the
   archive's sha256 to the core release notes of `zajca/pohunek` (these commands run in the plugin clone, so each names
   the repository): fetch the body first (`gh release view "vX.Y.Z" --repo
   zajca/pohunek --json body --jq .body > FILE`), add the digest line after the
   end marker, and
   `gh release edit "vX.Y.Z" --repo zajca/pohunek --notes-file FILE`, so the
   release post stays. The notes are where
   `docs/install.md` ("Install the assistant package") sends operators for the
   digest. Without an admitted entry whose `core` range admits the host,
   `pohunek assistant` answers `assistant_package_missing` on that host;
   an already admitted entry with a forward range covers later core minors
   with no new plugin release.

   **When a plugin release is required.** A new plugin release is required
   when a compatibility constant or shape the published packages depend on
   changes, and at every core **major** bump. Name the check that detects
   each case at release time:

   - **Core major:** step 2's bump is `major` (or an explicit `X.Y.Z` whose
     major differs from the previous tag). The published entry's range
     (floor to the next major, step 9b) never admits the new major, so a
     plugin release **is required**: build and admit an entry whose range
     admits it before the major release ships, or hosts answer
     `assistant_package_missing`.
   - **Runtime API:** `SUPPORTED_RUNTIME_API` (`crates/daemon/src/agent/host/definition.rs`)
     changes value, or a runtime feature the descriptor requires is removed
     or renamed (the append-only feature table in `crates/daemon/src/agent/host/fixtures/features.txt`,
     guarded by `cargo xtask plugin features-check`). A published descriptor
     whose `runtime_api` or `requires` the new core no longer accepts is
     refused at install, so the plugin needs a release built and admitted
     against the new core.
   - **Descriptor/bundle schema:** `SUPPORTED_SCHEMA`
     (`crates/daemon/src/agent/host/definition.rs`) changes value, the
     context descriptor shape the loader parses changes (`RawContextDocument`
     in `crates/daemon/src/agent/host/commands.rs`, snapshot-guarded by the
     `host::descriptor_keys` test against `crates/daemon/src/agent/host/fixtures/descriptor-keys.txt`),
     or the context reader's expected bundle shape changes (the knowledge
     bundle index and prompt contract in `crates/knowledge/src/index.rs` and
     `crates/knowledge/src/prompt_contract.rs`: frontmatter fields, file
     layout, `assistant/system.md` sections). The detector is the
     published-shape bundle test in `crates/knowledge/tests/`
     (`published_assistant_bundle_reads_with_the_current_reader`): it reads
     a frozen minimal copy of the oldest admitted bundle shape with the
     current reader, so a reader change that breaks published bundles goes
     red. `cargo xtask docs check` validates only the in-tree bundle and
     does not detect this. A published bundle that the new reader cannot
     parse needs a rebuild.
   - **Protocol:** affects runtime plugins, not the assistant context
     package (markdown, no wire speech) or other context packages. A changed
     `PROTOCOL_VERSION`/`MIN_PROTOCOL_VERSION` (`crates/protocol/src/version.rs`)
     is already flagged by the `scripts/release` compatibility check
     (step 1); `cargo xtask ts check` is generated-types drift only. A
     semantic wire break raises `MIN_PROTOCOL_VERSION`, and runtime
     plugins whose wire contract moved need a release against the new
     window; context packages need none for a protocol change alone.

   A core release that fires none of these needs no plugin release unless
   one is optionally decided above; the published entry's `core` range
   (floor to the next major, step 9b) then already admits the new core.

9b. **Admit the assistant to the official plugin index, when step 9 released
    it.** Each such release needs one index pull request adding the entry
    (step 2 below), plus a `CORE_TAG` move pull request beforehand
    (step 1) only when the new entry's `core` range would exclude the
    pinned core: the core-range admission stage refuses a range that
    excludes `CORE_TAG` (see
    [Admission through the index](../../docs/knowledge/guides/plugin-repositories.md#admission-through-the-index)).
    The range of step 2 starts at the released core tag's minor, so a
    `CORE_TAG` on an older minor excludes the pinned core and the move to
    the released tag runs first; when step 9 released nothing, neither
    pull request runs. This happens only when a plugin release is
    decided, never because of a core release alone: a later core release
    without a plugin release keeps selecting the newest older bundle.

    1. Only when step 2's range would exclude the pinned core: a pull
       request moving `CORE_TAG` of `pohunekd/pohunek-plugin-index` to
       `vX.Y.Z`, the released core tag. `scripts/admit` checks the entry's
       `core` range against the version `CORE_TAG` names. Owner GO to
       merge; the merge publishes, because the sign job signs on merge.
       Before asking for the GO for the move:

       - The index builds the core's `xtask` with
         `cargo build --locked -p xtask --no-default-features` (the default
         `libghostty` feature needs `LIBGHOSTTY_VT_DIR`, which a fresh core
         checkout does not have). Build `vX.Y.Z` that way in a fresh checkout
         first: the pull request's own `admission` run executes only `plan`
         and `verdict`, so the first build of the new core at `CORE_TAG` is
         the `sign` run the merge starts, and that run publishes.
       - If the release changed the `xtask index` commands the index calls
         (a flag, a default, a refusal), the wrapper change lands in the
         same pull request as the `CORE_TAG` move, as `--scope` did with
         `v0.46.1`.
       - Show that the official documents do not change: run
         `scripts/sign-build official official <work> <sequence>` on `main`
         and on the branch with the same sequence and `cmp` the two
         `unsigned-v*.json` and `message-v*.bin` pairs under
         `<work>/sign-input/`. The script needs `INDEX_PUBLISH_ENABLED=true`,
         `GITHUB_REPOSITORY=pohunekd/pohunek-plugin-index` and a `GH_TOKEN`
         in its environment, an empty `<work>` per run, and a `<sequence>`
         above the latest `index-N` release; without the variable it prints
         `publish=false` and builds nothing. Set locally, the variable only
         opens the script's own gate: the script reads GitHub and writes
         `<work>`, it signs and publishes nothing.
    2. After it merges (or, when step 1 was skipped, directly), a pull
       request adding `official/pohunek.context.assistant/X.Y.Z.toml` with
       `kind = "context"`, the release URL, the `SHA256SUMS` digest, both
       platforms, `core = ">=X.Y.0, <1.0.0"` (the content floor from
       [Choosing the core floor of an index entry](../../docs/knowledge/guides/runtime-packages.md#choosing-the-core-floor-of-an-index-entry):
       for a context entry the lower bound is the minor of `vX.Y.Z`, the
       released core tag of step 9, up to the next major: `<1.0.0` while
       core is 0.x) and `[source]` with `built_with = "vX.Y.Z"`, equal to
       the released core tag, the `assemble-bundle` checkout and the
       `core-tag` of the plugin's `release.yml`. Owner GO to merge. The
       upper bound is the next major, never the next minor: the 1.0.0 cliff
       is intended, and at a major core release a new plugin release is
       required (step 9).
    3. Verify that the next signed `official-index-v2.json` lists the entry
       (and that `official-index-v1.json` does not: schema 1 carries runtime
       entries only).
    4. The X.com single post for a plugin release (step 8) waits for that
       listing: it is drafted only after the entry is signed.

10. **Downstream updates (required).** Other repositories build on, pin or
    show the core release. For each consumer the release coordinator tells its
    owner (the repository's maintainer or agent session) the version, the
    changed compatibility constants of step 1 and which waiting work this
    release unblocks; each change goes through that repository's own pull
    requests and release process, and the coordinator tracks it to the done
    check.

    | Consumer | After a core tag | Done when |
    | --- | --- | --- |
    | `pohunekd/pohunek-companion` | A pull request moving `tag = "vX.Y.Z"` of `pohunek-client` and `pohunek-assistant` in `Cargo.toml` (with `Cargo.lock`), then the feature pull requests that waited for this release, then a companion release. | The companion release names core vX.Y.Z. |
    | `pohunekd/pohunek-companion-android` | The pin (`pohunek_protocol_tag` in `app/src/main/res/values/config.xml`, `POHUNEK_VERSION` and the sha256 args in `container/Containerfile`, the tag in `docs/architecture.md`) moves when the release changes `PROTOCOL_VERSION` or `MIN_PROTOCOL_VERSION`, or when the app needs a feature of it; then an app release. | The app release names core vX.Y.Z, or the coordinator records why the pin stays. |
    | `pohunekd/omarchy` | No pin: `tools/verified-download.bash` installs the newest core release. Check that what the widget reads (`pohunek session list --json`) stays compatible; change and release only when it does not. | The check result is recorded; a needed change is released. |
    | `pohunekd/plugin-assistant` | Step 9: required when a trigger fires (major bump, runtime API, descriptor/bundle schema, protocol for runtime plugins); otherwise optional, decided at release. | The decision is recorded either way; when a release ships, its digest is in the core notes and the signed index lists an entry whose `core` range admits vX.Y.Z. |
    | `pohunekd/pohunek-plugin-index` | Step 9b, only when step 9 released: the `CORE_TAG` move when the pinned core would otherwise be excluded, then the `pohunek.context.assistant/X.Y.Z` entry PR. | The signed `official-index-v2.json` lists an assistant entry that admits vX.Y.Z (`CORE_TAG` names vX.Y.Z only when step 9b.1 ran). |
    | `zajca/homebrew-pohunek` | Nothing to change: the published tag dispatches `bump.yml`, which rewrites the formula and pushes `main`. | Step 7's tap check passed for this release's bump. |
    | Hosts that run pohunek for other services (the `pohunekd/autoreview` review hosts) | Their operator gets the version and whether the protocol window requires an upgrade; upgrade on their schedule. | The operator acknowledged. |
    | pohunek.dev | `follow-release` moves the `pohunek` pin in `releases.config.json` and records the post (step 8); a manual run is `gh workflow run follow-release.yml --repo pohunekd/pohunek.dev -f product=pohunek`. The roadmap is hand-written and is reconciled in step 10b. | The site shows vX.Y.Z with the post, the roadmap names vX.Y.Z as released (step 10b), and each downstream release above once it is out. |

10b. **Website: changelog and roadmap.** Start with 10b.1 once step 8 has
    published the approved post (the Website check of step 8 needs it), because
    the site records a release body the first time it sees it. The core
    Release workflow does not notify the site.

    1. **Follow the release.** Dispatch the site's follow workflow for the new
       version and wait for it:

       ```bash
       START=$(date -u +%Y-%m-%dT%H:%M:%SZ)
       gh workflow run follow-release.yml --repo pohunekd/pohunek.dev -f product=pohunek -f version=X.Y.Z
       RUN=$(gh run list --repo pohunekd/pohunek.dev --workflow=follow-release.yml --event workflow_dispatch --json databaseId,createdAt --jq "map(select(.createdAt >= \"$START\")) | first | .databaseId")
       gh run watch --repo pohunekd/pohunek.dev --exit-status "$RUN"
       ```

       The run is picked by event and creation time, so an earlier scheduled
       run is never watched; rerun the `RUN=` line when it prints `null`, which
       means the dispatched run is not listed yet. Without `-f version` the
       run follows the newest release of the product named by `-f product`;
       without `-f product` it follows every product. A failed run is reported
       with its failing job; do not retry it blindly.
    2. **Verify the changelog page.** Re-query the live site, not the run:
       the recorded entry (`source` must be `release-notes`, see the Website
       check of step 8) and the rendered page:

       ```bash
       curl -fsS https://pohunek.dev/changelog/pohunek/ | grep -c 'id="pohunek-X.Y.Z"'   # 1
       ```

       The count stays 0 until the deploy that follows the run has finished;
       check the deploy run before reporting a missing page.
    3. **Update the roadmap.** `src/data/roadmap.ts` of `pohunekd/pohunek.dev`
       is hand-written. In one pull request there, move `roadmapRelease` to
       `vX.Y.Z` and `roadmapAsOf` to today, then reconcile against GitHub:
       - each track in `roadmapTracks`: its status, status note, progress and
         issue links follow the epic's state and child counts in
         `zajca/pohunek`; remove a track whose work is gone and add one for a
         new epic of the shipped milestone;
       - `nextMilestone`: the open milestone of the next release (number from
         its URL, title such as `0.46`, closed and total issue counts, and the
         epics that define it).

       The "Recent core releases" table of `/roadmap/` is derived from the
       recorded changelog and needs no edit; it shows vX.Y.Z without a roadmap
       update, so it proves nothing about this step. After the pull request is
       merged, check the file on `main`:

       ```bash
       gh api -H 'Accept: application/vnd.github.raw' \
         repos/pohunekd/pohunek.dev/contents/src/data/roadmap.ts \
         | grep -c "roadmapRelease = 'vX.Y.Z'"   # 1
       ```

       The roadmap page carries the change once the deploy that follows the
       merge has finished.

11. **Report.** State the published version/tag, the workflow conclusion
   (success/failure with the failing job if any), and the attached artifacts. If
   the workflow failed, report why with output — a failed gate means no binary
   was published. Include the release post URL and who approved it, the path or
   board artifact of the X.com thread draft (not posted), the
   plugin-assistant release and its digest, and the state of each downstream
   consumer of step 10.

## Release-only gates

Part of the release path is reached by no PR, no `main` push and no rehearsal, so the
tag's run is its first run. The category is **jobs a tag run reaches and nothing else
reaches**, which is narrower than "`mode == 'release'`" and has two shapes:

- **Release-only by condition:** `attest` (`release-evidence.yml:377`), `assemble`
  (`:583`), `attest-bundle` (`:797`), `smoke-scenarios` (`:833`). `smoke-scenarios`' scenarios are rehearsed through
  `ci.yml:2907`, but that job's wiring is not. The Hermes steps of both binaries jobs
  (`release-build.yml:221-227`, `:356-375`, `:473-479`, `:592-611`) also run on the
  nightly tier, so they are not release-only.
- **Release-only by trigger:** the inline jobs of `release.yml`, whose only trigger is the tag
  push (`:37-40`) - `publish`, `tier-evidence`, `stage-macos`, `package-macos`,
  `verify-macos`, `docs-gate` (`:114`), `sdk-gate` (`:162`) and `libghostty-darwin` (`:303`).
  `gate`, `upgrade-test`, `build` and `evidence` are callers of reusable workflows that other
  events also run, so they are not in the category.

**Not in the category: the plugin-index proof.** `plugin-lock` runs on
`inputs.mode == 'release' || inputs.nightly == 'true'` (`release-evidence.yml:500`), and
`prove` accepts `attest-kit`, which is `mode == 'rehearsal' && nightly == 'true'`
(`:459`, `:531`); `kit-linux` and `kit-macos` use the same `release || nightly` condition
(`release-build.yml:682`, `:764`). A `tier=nightly` dispatch exercises it on the exact
candidate - `scripts/release` requires that nightly-tier evidence before it tags - so use
that dispatch, not a tag, to prove a change there.

Two consequences for the steps that really are release-only:

- **A change to such a step cannot be validated by a green PR.** Add a static check under
  `scripts/tests/` that asserts the workflow file's shape, run it in CI, and treat the tag
  run as the proof. Never merge a release-only fix on the strength of a rehearsal that
  skipped it.
- **A skip propagates down the whole `needs` chain**, and a job whose `if:` has no status
  function is skipped *without its condition being consulted*. A guard under
  `scripts/tests/` must therefore test the *effect* of a status function
  (`!cancelled() && ...` plus the `needs.X.result == 'success'` conjunct), not its
  presence: `success()` is a job's default condition and does not defeat an inherited skip.

## A run that fails before publish

The release is not published until the `publish` job succeeds - it is the only job with
`contents: write`, and on failure it deletes its own draft - so a failure before it leaves
a tag with no release. Recover by re-cutting, never by hand:

1. Delete the tag **locally and on the remote**:
   `git tag -d vX.Y.Z` then `git push origin :refs/tags/vX.Y.Z`. This deletion is the one
   allowed exception to the constraint below, which otherwise forbids pushing a tag outside
   `scripts/release`; nothing waits on the failed run (`notify-tap` and
   `plugin-kit-publish` both require a `success` conclusion), and the repository permits it
   (no ruleset, no protected `main`, immutable releases off).
2. Fix the cause on the release branch as its own commit, so the release commit still holds
   only the version bump and the log fold.
3. **Check the candidate for pending fragments, after that fix commit:**
   `git diff --name-only <release-commit>..HEAD -- docs/knowledge/log.d changelog.d` must be
   empty. The `version_already_bumped` path runs `pohunek_require_folded_candidate`
   (`scripts/release:488-492`, `:403-409`), which fails on a non-empty `log.d` **and** on
   `scripts/changelog notes`, which refuses while any `changelog.d` fragment remains
   (`scripts/changelog:356-359`). The fix commit itself adds a fragment whenever it touches
   product code, and so does every unrelated PR merged in the window, so this is the state
   that actually bites - and the two fragments arrive together, because a `log.d` fragment
   triggers the changelog guard (`.github/changelog.json`).
4. **If fragments did land, fold both by hand, then `git rm` them.** The tool's own errors
   suggest remedies that refuse once the section exists (`scripts/changelog:317-318`,
   `crates/knowledge/src/log.rs:371-384`), so this is the one place a hand-edit is correct:
   - **Knowledge log:** copy the fragment's body into `## X.Y.Z` as a `### <label>` entry
     (`crates/knowledge/src/log.rs:93-95`: `### ` plus the fragment's label, a blank line,
     the body; the label is the text inside `## Unreleased (...)` of the fragment,
     `log.rs:149`). With every fragment's entry present `fold` returns the log unchanged
     (`log.rs:371-377`), so removing the fragment completes the fold instead of filing it
     twice.
   - **Changelog:** add a `- <text> ([#N](...))` bullet under the fragment's kind heading
     inside `## X.Y.Z - <date>` of `CHANGELOG.md`, where the heading is
     `added`, `changed`, `deprecated`, `removed`, `fixed` or `security` rendered as
     `### Added` and so on, and the bullet carries the fragment's text plus its issue link
     (`scripts/changelog:289-306`, heading at `:362`). The log's entry shape cannot be
     carried over: the two files have different sections and different entry shapes.

   **Do not delete a fragment whose entry you have not written** - in either file. The
   knowledge-log fold refuses an absent entry, but `scripts/changelog notes` only checks
   that no fragment remains, so a deleted `changelog.d` fragment whose bullet was never
   added is lost silently and nothing catches it.
5. Rerun `scripts/release X.Y.Z` on that branch. The workspace is already bumped, so the
   script takes the `version_already_bumped` path: it verifies the evidence for the new head
   and creates the tag again.

Never move a published tag. If the `publish` job itself failed after uploading assets, say
so and ask before touching the release object.

## Constraints

- Never publish from a red commit; the workflow will block it, so catch it
  locally.
- The release runs `cargo xtask plugin sync-lock` and commits the rewritten
  official plugin snapshot; do not hand-edit
  `packaging/official-plugins.lock.json`. An exception goes in
  `packaging/official-plugins.exclusions.json`, the reviewed input `sync-lock`
  validates, so the tool stays the only writer of the lock. A failing `plugin
  lock-check` (the index revoked a locked archive) stops the release: sync the
  lock, review the diff and release from a commit that carries it. A pin does
  not exempt an archive from that check.
- Do not hand-edit versions or push a tag of this repository outside
  `scripts/release`. Step 9 edits and tags `pohunekd/plugin-assistant`, a
  separate repository; steps 10 and 10b change other repositories only through their
  own pull requests and releases.
- Never publish a release post that still holds `TODO(release-post)` or that
  the coordinator or owner has not approved.
- **`gh release edit --notes-file` replaces the whole body.** The body is the
  generated post from `scripts/changelog notes X.Y.Z --post`; a notes file that
  holds only the compatibility constants destroys it, and the
  `pohunek-changelog:start`/`end` markers with it. Regenerate the post, edit that
  one file, pass that one file, and confirm afterwards with
  `gh release view "vX.Y.Z" --json body` that the body is the post and holds
  exactly one of each marker.
- Never post to X.com and never ask for X credentials: step 8 only drafts the
  thread for the owner.
- Verify the release actually published; never report "released" from the tag
  push alone without checking the workflow and the GitHub Release.
