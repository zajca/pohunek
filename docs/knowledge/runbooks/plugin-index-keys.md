---
type: Runbook
id: runbook/plugin-index-keys
title: Plugin index key ceremony and compromise procedure
description: Owner procedure to create, endorse, install and rotate the online keys that sign the official and the verified plugin index tiers, and to revoke them after a leak or loss, using the xtask ceremony commands that read every secret from a file.
source_kind: manual
intents: [update, help]
since: 0.40.0
---

# Plugin Index Key Ceremony

The plugin index has two tiers, `official` and `verified`. An index key of one
tier signs only documents of that tier, and a host reads the official tier.
Each tier has its own online index key `K` and its own document family; both
keys are trusted only through a record that the offline primary root `P` signed
(at most 366 days), and both are refused once a revocation list signed by `P`
names them. This runbook is for the owner. Agents and CI never run a real
ceremony: the commands below touch `P`, which stays offline, and create the
secrets that are installed into the signing environments. The trust model and
the scope separation are in [Plugin index](../concepts/runtime-catalog.md#plugin-index).

| Tier | Key record | Documents | Signing environment and secret |
|---|---|---|---|
| `official` | `keys/official.record.json` | `official-index-v1.json`, `official-index-v2.json` | `index-sign-official`, `INDEX_SIGNING_KEY_OFFICIAL` |
| `verified` | `keys/verified.record.json` | `verified-index-v1.json`, `verified-index-v2.json` | `index-sign-verified`, `INDEX_SIGNING_KEY_VERIFIED` |

A key record carries its tier in its `scope` field, inside the endorsement
signature, and an index body carries it in its `scope` field, inside the index
signature: neither can be relabelled without breaking the signature that covers
it. The verifier takes the tier it expects as an input and requires both
fields to carry it, so an official key never satisfies a verified document and
a verified key never signs an official one: both key directions are
`check_key_record` with the other tier expected, and the body is `check_body`,
in `crates/package/src/plugin_index.rs`. The install path of a host names the
official tier only.

One key signs one tier. `index endorse` refuses a key id the other tier already
endorses, which the verifier cannot see (an official document carries only
official records). It needs nothing from the caller: the other tier's record is
read from the directory `--output` writes into, because the two records are
published side by side as `keys/official.record.json` and
`keys/verified.record.json`. An official record therefore always reads
`keys/verified.record.json`, a verified record always reads
`keys/official.record.json`, and a key id either one endorses is refused by
name. `--other-tier-record` only adds a record published somewhere else; it
never replaces the one beside the output, so omitting it is not a way past the
check.

The file name is part of that rule, not only the directory: `index endorse`
refuses an `--output` that is not named `<tier>.record.json`, so a record never
carries the other tier's name. The command cannot tell the index repository
from any other directory, though. A record written as, say,
`$d/keys/official.record.json`, outside the index repository, leaves the check
reading `$d/keys/verified.record.json`, which does not exist, and an absent
record passes: **writing a record outside the index repository skips the
cross-tier check.** That is why every record in this runbook is written into
`$index/keys/`, the one directory where the file beside it can be the other
tier's published record.

All four commands are `cargo xtask` commands run from a checkout at the release
tag that shipped them:

| Command | Writes | Secret it reads |
|---|---|---|
| `catalog keygen --output <key-file>` | a new 0600 key file | none (OS randomness) |
| `index endorse --endorser-key-file <P> --key-file <K> --scope official-or-verified [--other-tier-record <other-record.json>] --not-before <s> --not-after <s> --output keys/<tier>.record.json` | the signed key record of `K` | the seeds of `P` and `K` |
| `index revoke --endorser-key-file <P> --sequence <n> [--key-id <id>]... [--previous <revocations.json>] --output <revocations.json>` | the signed revocation list | the seed of `P` |
| `index channel --anchor <anchor.json> --endorser-key-id <id> --output <channel.json>` | the channel file that names `P` | none |

`--scope` accepts exactly `official` and `verified`; any other name is refused
with the name that was given. `--other-tier-record` is an optional second
record of the other tier, for one that is published outside the output's
directory: a key id it endorses is refused too. A revocation list is shared by
both tiers: one list names the keys of both.

Rules every command follows:

- A seed is read only from a file: a regular file you own, mode `0600` or
  stricter, one hard link, not a symbolic link. Anything else is refused with
  the reason and the path, never the content. There is no flag, environment
  variable or prompt that takes a key, and no command prints a seed.
- Every output path must not exist yet. A refused input writes nothing, and a
  finished document is never overwritten; move or delete the old file
  deliberately.
- `index endorse` writes only `<tier>.record.json`: the file name says which
  tier the record belongs to, because the other tier's record is derived from
  it. The other tier's name and any third name are refused, as is an output
  whose derived sibling would be the output itself.
- Documents are verified with the daemon's rules before they are written. A
  window shorter than one index lifetime (14 days), longer than 366 days, empty
  or already over is refused.
- `index revoke` writes exactly the ids given with `--key-id`. With
  `--previous` it requires a higher sequence and every previously revoked id;
  a list never shrinks, so repeat the earlier ids on every rotation. Without
  `--previous` only `--sequence 1` is accepted. At most 64 ids. The primary
  cannot revoke itself: that is an anchor change in a core release.

## 1. Create and endorse the index key (O4)

Work on the owner's machine: keep the secrets in a private RAM-backed
directory, and run the commands from a checkout of this repository at the
release tag, with every public document written into the checkout of the index
repository:

```sh
umask 077; d=$(mktemp -d /dev/shm/pohunek-index-XXXXXX)
index=../pohunek-plugin-index
cargo xtask catalog keygen --output "$d/official-index.key"
```

It prints `key_id=<64 hex>` and `public_key=<64 hex>`. Stage the primary seed
as `$d/primary.key`, in the same RAM-backed directory and under the same
`umask 077`. An offline medium (a vfat or exFAT USB stick) normally fails the
reader's `0600`, own-uid and one-link rules, so copy the seed from it
(`cp <offline-medium>/<primary-seed> "$d/primary.key"`) rather than pointing a
command at the medium. Then:

```sh
now=$(date -u +%s)
cargo xtask index endorse --endorser-key-file "$d/primary.key" \
  --key-file "$d/official-index.key" --scope official \
  --not-before "$now" --not-after $((now + 31536000)) \
  --output "$index/keys/official.record.json"
cargo xtask index revoke --endorser-key-file "$d/primary.key" --sequence 1 \
  --output "$index/revocations/revocations.json"
shred -u "$d/primary.key"
```

Write the record where it is published. The command refuses any `--output` not
named `official.record.json` here (and `verified.record.json` in section 2b),
so a record always carries its own tier's name. It reads the other tier's
record beside `--output` and refuses a key id that record already endorses, so
`$index/keys/official.record.json` makes it read
`$index/keys/verified.record.json` with no flag at all. The directory matters
too, and only this one is right: a record written into another directory leaves
that check reading a file that does not exist there, which passes, so writing
outside the index repository skips the cross-tier check (see the introduction).
A fresh repository has no verified record
yet, which is why this first endorsement finds an absent sibling and passes.
`endorse` prints the record's `key_id` and `endorsed_by`; the second must be the
primary's key id. `shred -u` destroys the staged copy of the primary seed after
the last command that reads it; put the offline medium away. Commit
`keys/official.record.json` and `revocations/revocations.json` (both are public)
and open a pull request to the index repository. Keep `$d` for the next step.

## 2. Install the signing secret (O5)

Create the `index-sign-official` environment in the index repository (branch
`main` only, administrator bypass off), then store the seed from the file and
destroy the file:

```sh
gh secret set INDEX_SIGNING_KEY_OFFICIAL --env index-sign-official \
  --repo pohunekd/pohunek-plugin-index < "$d/official-index.key"
shred -u "$d/official-index.key"; rmdir "$d"
```

The signing secret never reaches a terminal, an issue, a chat or an agent
session. A lost key is replaced (sections 1 and 3), never restored.

## 2b. The verified tier (O5)

The verified tier is a second key hierarchy of the same index repository. Its
key signs the `verified-index-v*` documents and can never sign an official one:
its record carries `scope: "verified"` under the endorsement signature, and the
verifier of the official tier refuses it. Create and endorse it exactly like
the official key, with `--scope verified`:

```sh
umask 077; d=$(mktemp -d /dev/shm/pohunek-verified-XXXXXX)
index=../pohunek-plugin-index
cargo xtask catalog keygen --output "$d/verified-index.key"
cp <offline-medium>/<primary-seed> "$d/primary.key"
now=$(date -u +%s)
cargo xtask index endorse --endorser-key-file "$d/primary.key" \
  --key-file "$d/verified-index.key" --scope verified \
  --not-before "$now" --not-after $((now + 31536000)) \
  --output "$index/keys/verified.record.json"
shred -u "$d/primary.key"
```

No flag is needed to prove the verified key is not the official one:
`$index/keys/verified.record.json` names its directory, so the command reads
`$index/keys/official.record.json` beside it and refuses the key id that record
endorses, by name. `--other-tier-record` is only for a record published outside
that directory, and it never replaces the one beside the output.

One key id signs one tier, so the same seed can never be endorsed twice: a key
id that `$index/keys/official.record.json` endorses is refused here, and the
reverse is refused when the official record is made, both with no flag from the
caller.

Commit `keys/verified.record.json` in the same pull request as the official
record or one of its own. Install its secret into the `index-sign-verified`
environment (branch `main` only, administrator bypass off) and destroy the file:

```sh
gh secret set INDEX_SIGNING_KEY_VERIFIED --env index-sign-verified \
  --repo pohunekd/pohunek-plugin-index < "$d/verified-index.key"
shred -u "$d/verified-index.key"; rmdir "$d"
```

No release of this repository needs a new anchor or channel for the verified
tier: the anchor and the channel name the primary root, which endorses both
tiers' keys, and the tier lives in the documents.

This ceremony has not been run: no `keys/verified.record.json` is committed to
the index repository and `index-sign-verified` holds no
`INDEX_SIGNING_KEY_VERIFIED`. While either half is missing the verified jobs of
`sign.yml` are inert, `build-verified` printing `publish=false` and
`sign-verified` exiting 0 with one notice, so no run fails over the missing
half. The two halves are all the tier waits for: `sign.yml` runs `xtask` at its
`CORE_TAG`, `v0.46.1`, a core release whose `index build`, `index attach` and
`index verify` take `--scope`, and the index repository passes the tier
through. `scripts/sign-build` gives its tier to both `index build` calls,
`attach-verified` passes `--scope verified` to `index attach` and
`index verify`, and `verify-live` passes the scope of the tier it re-queries.
All three commands default to `official`, and `index build` refuses a key
record of the other tier (`crates/xtask/src/plugin_index/build.rs:223`), so
the official chain needs no flag and a verified record can never end up in an
official document. The verified chain has run only as far as `index build`
with a throwaway key record; its first run with a real verified signature,
through `attach-verified`, `publish` and `verify-live`, is the first run after
the ceremony.

The index repository builds the core's `xtask` with
`cargo build --locked -p xtask --no-default-features` in every workflow and
script (`sign.yml`, `admission.yml`, `reprove.yml`, `scripts/sign-build`,
`scripts/admit`). From core `v0.46.0` on, `xtask` enables the `libghostty`
feature by default, and that feature links the prebuilt library named by
`LIBGHOSTTY_VT_DIR`, which a fresh core checkout does not have; no `index` or
`plugin` command uses the terminal model the feature selects.

## 3. Rotate or revoke after a leak or loss

Revoke `K`, introduce its replacement `K'` and swap the secret in one step, so
there is no window in which the published index is signed by a revoked key.
Run the commands of section 1, from the checkout of this repository at the
release tag, with `index=../pohunek-plugin-index` naming the index repository
checkout. The record of `K'` replaces the record of `K` in place, so the old
record is deleted first: every output path must not exist yet, and a record of
a tier is always published under the tier's own name, never under a temporary
one.

1. Delete the record of `K` from the index repository checkout and create `K'`
   with its record, the commands of section 1 in the same order, writing the
   new record to the path the old one had:

   ```sh
   umask 077; d=$(mktemp -d /dev/shm/pohunek-index-XXXXXX)
   index=../pohunek-plugin-index
   ( cd "$index" && rm keys/official.record.json )
   cargo xtask catalog keygen --output "$d/official-index.key"
   cp <offline-medium>/<primary-seed> "$d/primary.key"
   now=$(date -u +%s)
   cargo xtask index endorse --endorser-key-file "$d/primary.key" \
     --key-file "$d/official-index.key" --scope official \
     --not-before "$now" --not-after $((now + 31536000)) \
     --output "$index/keys/official.record.json"
   ```

   The deletion is a working-tree change, not a change of its own in the
   repository: step 3 commits the record of `K'` at the path the record of `K`
   had, so the pull request replaces the record and the path keeps its name. It
   is a plain `rm`, not `git rm`: `git rm` also removes the `keys/` directory
   once it is empty, and the endorsement would then fail because the directory
   it writes into is gone. A refused endorsement leaves the record deleted and
   none in its place; `git -C "$index" checkout -- keys/official.record.json`
   restores the record of `K` before the retry, so a failed rotation leaves the
   repository as it was. The one-key-one-tier rule applies to `K'` exactly as
   in section 1: the command reads the record beside its output,
   `"$index/keys/verified.record.json"`, and refuses `K'` by name if the
   verified tier already endorses it, so a replacement is always a new key from
   `catalog keygen`, never a key of the other tier and never a copy of the
   leaked one. The verified tier rotates the same way, with
   `rm keys/verified.record.json` and `--scope verified` writing
   `"$index/keys/verified.record.json"`, which reads
   `"$index/keys/official.record.json"` beside it. Skip section 1's
   `index revoke` and `shred -u`: the primary seed stays staged until step 2
   has run.
2. Write the next revocation list with the primary, keeping every id of the
   previous list, then destroy the staged primary seed:

   ```sh
   cargo xtask index revoke --endorser-key-file "$d/primary.key" \
     --previous "$index/revocations/revocations.json" --sequence <n+1> \
     --key-id <K> [--key-id <earlier-revoked-id>]... \
     --output "$index/revocations/revocations.next.json"
   shred -u "$d/primary.key"
   ```

3. In one pull request to the index repository, commit the record of `K'` at
   `keys/official.record.json`, replacing the record of `K` deleted in step 1,
   and replace `revocations/revocations.json` with the new list written in
   step 2. The pull request carries the new record in place of the old one; the
   path keeps its name, so nothing is renamed.
4. Replace `INDEX_SIGNING_KEY_OFFICIAL` with the seed of `K'` (section 2) and
   dispatch the sign workflow.

Stopping part-way publishes nothing wrong: until both the record and the secret
match, the sign job refuses to publish and the previous index stays the latest
one until it expires. Every host that installs by id after the new document
refuses `K` permanently, because revoked ids accumulate in its index state.

The primary itself is replaced only by a trust anchor change in a core release.

## 4. The channel file

`packaging/plugin-index-channel.json` names the primary as the index endorser.
Regenerate it only when the anchor changes:

```sh
cargo xtask index channel --anchor packaging/runtime-catalog-anchor.json \
  --endorser-key-id <primary key id> --output <new-channel.json>
```

The command refuses an id that is not a root of the anchor.

## 5. Build, sign and verify an index

These commands read no key file; the online key is used only by a tool outside
the workspace, so code built from the workspace never holds it.

| Command | Writes | Checks |
|---|---|---|
| `index build --entries <dir> --revocations <file> --key-record <file>... --sequence <s> --expires-at <s> [--scope official-or-verified] --output <unsigned.json>` | the unsigned index | entry layout and `[source]`, then the daemon's body rules of that tier; every `--key-record` must carry the same scope |
| `index message --unsigned <unsigned.json> --output <message.bin>` | the bytes a signature covers | the key-free parse of the daemon |
| `index attach --unsigned <unsigned.json> --key-id <K> --signature <sig.hex> [--scope official-or-verified] --anchor <anchor.json> --channel <channel.json> --output <signed.json>` | the signed index | `verify_index` as that tier, with the signer `K` |
| `index verify --index <signed.json> [--scope official-or-verified] --anchor <anchor.json> --channel <channel.json> [--index-high-water <n>] [--revocation-high-water <n>]` | nothing | `verify_index` as that tier at the current time |
| `index verify --record <record.json> --revocations <revocations.json> [--scope official-or-verified] [--previous-revocations <file>] --anchor <anchor.json> --channel <channel.json>` | nothing | the record as that tier, the list signature and, with `--previous-revocations`, a higher sequence and a superset |
| `index throwaway --entries <dir> --output <dir> [--schema-version 2]` | an anchor, a channel and an index of a random root | the index under its own anchor |

`--scope` defaults to `official`, which is what a host reads, so the official
commands of this runbook stay unchanged. The verified tier is built, signed and
verified with `--scope verified`:

```sh
cargo xtask index build --entries . --revocations revocations/revocations.json \
  --key-record keys/verified.record.json --scope verified \
  --sequence "$(date -u +%s)" --expires-at <s> --output unsigned.verified.json
cargo xtask index message --unsigned unsigned.verified.json --output message.bin
# sign message.bin with the verified key outside the workspace, then:
cargo xtask index attach --unsigned unsigned.verified.json --key-id <K> \
  --signature signature.hex --scope verified --anchor packaging/runtime-catalog-anchor.json \
  --channel packaging/plugin-index-channel.json --output verified-index-v1.json
cargo xtask index verify --index verified-index-v1.json --scope verified \
  --anchor packaging/runtime-catalog-anchor.json \
  --channel packaging/plugin-index-channel.json
```

Dropping `--scope verified` from that last command is the check that the tiers
are separate: the same bytes are then refused because the scope the document
carries (`verified`) is not the scope the caller verifies for (`official`), and
the refusal names both.

The signer signs `message.bin` as a plain Ed25519 message and writes the
signature as 128 lowercase hex characters (one optional newline). A signature
over other bytes, a key id without a record, a signer the anchor or the
revocation list revokes, and a document that already carries signatures are
refused and leave no output. The `[source]` table of an entry file never
reaches the index; `index build --print-source` is how admission reads it.

`index throwaway` is for proofs only: its root and key exist for the run, its
output lies outside the checkout, and the committed anchor and channel do not
name its root, so `index verify` against them fails. It always writes an
official-tier document. The default schema 1
lists runtime entries only and names the document `official-index-v1.json`;
`--schema-version 2` also lists `context` entries and names the document
`official-index-v2.json`, which is what a context proof needs.

## 6. Build and prove a plugin archive

Neither command reads a key file or the network. They run from a checkout at a
core release tag, the way `plugin-release.yml` and the index admission run them.

| Command | Writes | Checks |
|---|---|---|
| `plugin build --dir <package dir> --output-dir <dir>` | `<dir>/<package_id>-<version>.tar.zst` (mode 0644, never replaces a file) | the canonical archive of the directory; the identity comes from its `runtime.toml` |
| `plugin prove --archive <file> --entry <entry.toml> --release-dir <dir> --evidence <file>` | the evidence JSON | the steps below |

`plugin prove` takes the entry file of the index repository (with its `[source]`
table) and runs these steps in a private root under `$TMPDIR`, or under `/tmp` when the
control socket path would not fit there (a stock macOS `$TMPDIR`); each failure
names its step in the evidence:

1. `digest`: the SHA-256 of the archive equals the entry's digest, the archive
   reads under the strict reader, and its descriptor has the entry's package id,
   runtime id and version. Nothing is created before this step passes.
2. `trust`: `index throwaway` signs an index of exactly this entry.
3. `host`: `pohunek`, `pohunekd` and `pohunek-sessiond` of `--release-dir` are
   copied beside the throwaway anchor and channel, and the daemon starts with a
   cleared environment, its own home, XDG directories and control socket.
4. `install`: `pohunek plugin install <archive> --index <index> --yes --json`
   reports `installed`, origin `official` and the entry's digest. Every
   entry must install enabled, and selected except for a context entry
   under `--no-enable`. A runtime entry also installs selected; a context
   entry installs against the schema 2 throwaway document
   (`official-index-v2.json`).
5. `inspect`: `pohunek plugin inspect <package_id> --json` reports the
   entry's runtime id and digest without a fault, and `pohunek plugin doctor
   <package_id>` finds
   nothing. A context entry has no runtime: the inspect reports the package
   enabled and selected without a `runtime_id` and without a fault, and a
   `pohunek.context.assistant` entry also renders the assistant prompt
   (`assistant help --agent prove-assistant --print-prompt --json`); the
   explicit agent name skips auto selection (the host reports no such agent),
   so the readback touches the installed package; a `prove --no-enable`
   install stages a disabled install the inspect predicate must refuse for
   being disabled, and a `prove --pre-install` archive must name the entry's
   package id: any other installed version of the same id leaves the
   proved version unselected, so the install check refuses it on the default
   path and the inspect digest check refuses the other, selected version
   under `--no-enable` (the inspect `selected` check is defense in depth).
6. `cleanup`: the daemon stops and the root is removed. A failure here is a
   failure of the proof, also when the earlier steps passed.

The root is removed on every path. The evidence is
`{"schema":1,"core_version":...,"package_id":...,"version":...,"digest":...,
"platform":...,"result":"pass"|"fail","failed_step":null|"<step>"}`
plus `"kind":"context"` for a context entry;
`core_version` is the first line of `pohunekd --version` and is `null` when the
proof ended before `pohunekd --version` ran. The exit status is 0 for a pass, 1 for a
failed step and 2 for a refused invocation (an unreadable input, or an evidence
file that exists); a refused invocation writes no evidence. The runtime program
of the package is never launched, so no model runs. A runtime id an index never
authorizes (`codex`, `claude`, `hermes`, `pi`, `shell`) fails at `install` with
`package_runtime_not_claimable`.

The kit binary (`pohunek-plugin-kit prove --release-dir <dir> --evidence <file>`)
adds `"kit_sha256":"sha256:<64 hex>"` to the evidence: the digest of the kit
binary that ran the proof, checked by the release proof workflow against its
own build (#1618). `--dir` builds the archive from the package directory
first; `--archive` with `--entry` proves the admitted release asset against
its real entry instead. `xtask plugin prove` evidence has no `kit_sha256`:
exactly the keys above.
