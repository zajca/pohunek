---
type: Concept
id: concept/runtime-catalog
title: Runtime catalog
description: The signed catalog that authorizes official runtime packages, its canonical bytes, key rotation and revocation rules, and the local explicit-digest trust that can never authorize an official runtime.
source_kind: manual
intents: [debug, help, project]
---

# Runtime catalog

Official runtime packages are authorized by a signed catalog that binds each
package archive digest (see the
[runtime package archive](runtime-package-archive.md)) to a package id, runtime
id, version, runtime API version, platforms, one attestation digest per
platform and a core version range. A release block names the core release
(version, source commit and the binary set digest of every target) the catalog
belongs to. A third-party archive is trusted only by an explicit owner-supplied
digest. Packages carry no signature
of their own. Implemented in `crates/package` (`catalog.rs`,
`canonical_json.rs`); the crate verifies catalogs, while installing,
the registry and the CLI are separate layers.

## Trust model

- The **trust anchor** is supplied by the caller: root Ed25519 public keys with
  a validity window (`not_before <= now < not_after`, Unix seconds) and the
  key ids revoked so far. The crate embeds no production key; the daemon reads
  the anchor from the file the release bundle ships beside it (see
  [Trust anchor file](#trust-anchor-file)).
- A **key id** is the lowercase hex SHA-256 of the 32 raw public key bytes.
- A catalog may carry a `key_chain` of key records. Each record names a new key
  (id, public key, window) and the earlier key that endorses it
  (`endorsed_by`), with the endorser's signature over the record. Records must
  appear after their endorser, so a chain starts at a root. This is how
  signing keys rotate without shipping a new anchor.
- A catalog is accepted when at least one of its detached signatures verifies
  (`verify_strict`) from a key that is valid at `now`, whose whole lineage up to
  the root is valid at `now`, and none of whose lineage is revoked. An expired
  root therefore ends the life of every key chained from it.
- **Revocation**: a key id is revoked by the anchor's list or by the catalog's
  own `revoked_key_ids`, which applies to the signer and its lineage (a catalog
  that revokes its own signer is rejected). The caller adds
  `VerifiedCatalog::revoked_key_ids()` to the anchor's list for later checks.
  `revoked_digests` are never authorized, and an entry whose digest is revoked
  makes the catalog invalid.
- **Anti-rollback**: `sequence` is a signed, monotonically increasing counter.
  The caller persists the highest accepted sequence and passes it as the
  high-water mark (`Registry::record_catalog` persists it together with the
  accumulated revoked key ids in `catalog-state.json`, and
  `Registry::catalog_state` reads them back); a lower sequence is rejected, an equal one is accepted so an
  installed catalog can be re-verified. The catalog's `revoked_digests` are
  persisted in `revoked-digests.json` by the same call, so an installed
  official package a later catalog revokes is refused at launch, resume,
  select and pin (`package_revoked`) while running sessions keep running. `expires_at` bounds how long a frozen
  catalog is honored.

## Document format

`runtime-catalog.json` is one JSON object:

```json
{
  "schema_version": 2,
  "catalog": {
    "schema_version": 2,
    "sequence": 7,
    "expires_at": 1790000000,
    "release": {
      "version": "0.35.0",
      "commit": "<40 hex>",
      "binary_sets": [
        { "target": "x86_64-unknown-linux-gnu", "digest": "sha256:<64 hex>" }
      ]
    },
    "revoked_key_ids": [],
    "revoked_digests": [],
    "entries": [
      {
        "package_id": "pohunek.runtime.codex",
        "runtime_id": "codex",
        "version": "1.0.0",
        "digest": "sha256:<64 hex>",
        "runtime_api": 1,
        "platforms": ["x86_64-unknown-linux-gnu"],
        "attestations": [
          { "platform": "x86_64-unknown-linux-gnu", "digest": "sha256:<64 hex>" }
        ],
        "core": ">=0.33.0, <0.40.0"
      }
    ]
  },
  "key_chain": [],
  "signatures": [{ "key_id": "<64 hex>", "signature": "<128 hex>" }]
}
```

Every object rejects unknown fields. Numbers are non-negative integers only.
Hex is lowercase. `core` is a semver range that must constrain the version.
Only schema 2 is read: a document declaring another `schema_version` is refused
with `UnsupportedSchemaVersion` before its shape is judged, and there is no
compatibility path for schema 1.

- `release.version` is plain `X.Y.Z` (no pre-release or build part) and
  `release.commit` is 40 lowercase hex characters. `release.binary_sets` lists
  one `{target, digest}` per target, at least one, targets unique, each a
  `[a-z0-9._-]` name. `digest` is `sha256:<64 hex>` of the canonical set of
  CLI, daemon and session worker binaries for that target; the catalog treats it
  as opaque. The release tooling writes the list in ascending target order.
- `runtime_api` is the package's runtime API version, at least 1; the tooling
  reads it from the archive's `runtime.toml`.
- `attestations` holds one `{platform, digest}` per entry platform, with
  `digest` = `sha256:<64 hex>` of the attestation file bytes; the tooling writes
  them in ascending platform order.

The daemon does not enforce the release block, `runtime_api` or the
attestations yet: they are verified, signed and exposed (`VerifiedCatalog::release()`,
`VerifiedEntry::runtime_api()` and `VerifiedEntry::attestations()`), and the
authorization decision is unchanged.

## Canonical signed bytes

The signature covers `pohunek-runtime-catalog-v2\n` followed by the canonical
JSON of the `catalog` member: object keys in ascending byte order, no
insignificant whitespace, strings escaped by `serde_json`. A key record
endorsement covers `pohunek-catalog-key-record-v1\n` plus the canonical JSON of
the record without its `signature`. The separators keep a signature from being
replayed as another kind of signature; the catalog separator carries the schema
version, so a signature over a schema 1 document never verifies a schema 2
document and the reverse. Whitespace and key order of the file do
not matter; the verifier recomputes the canonical bytes. Input with duplicate
object keys, trailing data, floats, negative numbers or more than 1 MiB is
rejected before any signature is considered.

## Entry rules

- `shell` is never a valid `runtime_id` in a catalog and is never authorized.
- A catalog is the only way to authorize `codex`, `claude` or `hermes`; the
  daemon records such a package as `official` and lets only an `official` record
  serve the id (see the runtime packages guide):
  `VerifiedCatalog::authorize(package_id, runtime_id, digest)` returns
  `Official` only for an entry matching all three, and `NotAuthorized`
  otherwise (including revoked digests). The package and runtime ids come from
  the descriptor inside the archive, so the daemon first requires an
  unrevoked entry with the raw archive digest (`package_untrusted` otherwise)
  and only then decompresses the archive and makes this decision.
- A runtime id maps to exactly one package id and the reverse. `(package_id,
  version)` and `digest` are each unique. Platforms are a non-empty set of
  `[a-z0-9._-]` names.
- Every entry platform has exactly one attestation, and every attestation
  platform is an entry platform (`MissingAttestation`, `AttestationPlatform`;
  an empty, oversized, repeated or badly named list is `Attestations`).
- Every entry platform is a `release.binary_sets` target (`NoBinarySet`). The
  platform string is the core target triple the daemon reports for its host,
  such as `x86_64-unknown-linux-gnu` or `aarch64-apple-darwin`.
- Every entry's `core` range admits `release.version`
  (`CoreExcludesRelease`) and `runtime_api` is at least 1 (`RuntimeApi`).
- The release block itself is refused with `CatalogError::Release` for a bad
  version or commit, an empty or badly named binary set list, or a repeated
  target. A malformed digest (not `sha256:` plus 64 lowercase hex) is a
  `Schema` error.
- `LocalTrust::ExplicitDigest(digest)` authorizes an archive only when its
  digest equals the owner-supplied one and its runtime id is not `shell`,
  `codex`, `claude` or `hermes`. Its result type is `LocalAuthorization::Local`,
  which cannot be confused with `Authorization::Official`.

## Trust anchor file

The daemon reads its anchor once at startup from `runtime-catalog-anchor.json`
in the directory of its own executable (`<prefix>/libexec/pohunek/<version>/`
of an installed layout). No environment variable or option selects another
file, and no key is compiled in. The file holds public keys only:

```json
{
  "schema_version": 1,
  "roots": [
    {
      "key_id": "<64 hex>",
      "public_key": "<64 hex>",
      "not_before": 1,
      "not_after": 4102444800
    }
  ],
  "revoked_key_ids": []
}
```

A release lists two roots with distinct custody: an offline primary root held
by the owner, valid for the long term, and a CI secondary root that signs
catalogs from the release pipeline, valid for a shorter window and revocable
through `revoked_key_ids` without touching the primary. A catalog verifies when
either listed root signed it inside that root's window; revoking the CI key id
refuses the catalogs it signed while the primary root keeps verifying:

```json
{
  "schema_version": 1,
  "roots": [
    { "key_id": "<64 hex, CI>", "public_key": "<64 hex>", "not_before": 1790000000, "not_after": 1810000000 },
    { "key_id": "<64 hex, primary>", "public_key": "<64 hex>", "not_before": 1, "not_after": 4102444800 }
  ],
  "revoked_key_ids": []
}
```

(roots appear in ascending `key_id` order; the example values are illustrative.)

Every object rejects unknown fields; the strict JSON subset of the catalog
applies and the file is at most 16 KiB. `key_id` is a cross-check: it must equal
the SHA-256 of `public_key`, otherwise the whole anchor is refused. Up to 8
roots and 64 revoked key ids.

The daemon distinguishes three states, reported by `daemon.doctor` as the
`catalog_trust_anchor` check:

- **Absent** (no file): `plugin install --catalog` answers
  `official_trust_unavailable`; the doctor check is `warn`. Development builds
  and any install without a bundled anchor are here.
- **Invalid** (the file or its location cannot be trusted): `--catalog` answers
  `official_trust_anchor_invalid`, the doctor check is `fail`, and the rest of
  the daemon keeps running, including installs trusted by explicit digest. An
  anchor is never partly used and never treated as absent. Causes: the daemon
  executable location is unknown, the file or directory cannot be read, a
  directory on the executable's path or the file is writable by another
  account or owned by one (only the daemon's user and root are accepted, and
  directories must not be group or world writable), the file is a symbolic
  link, not a regular file, hard-linked, group or world writable, carrying a
  macOS extended ACL entry that lets another principal change it (an ACL that
  cannot be read counts as unreadable), larger than the limit, malformed, has a key id that does not match its key, an empty
  validity window or repeated roots.
- **Loaded**: the check is `ok`.

The integrity bar equals the daemon binary's: whoever can rewrite the anchor
can replace `pohunekd`. The file is public, so unlike the owner-private stores
it may be `0644` or `0444`; only group or other write permission is refused,
and on macOS an allow ACL entry carrying a write, delete, append, attribute,
security or ownership permission counts as write permission (read-only allow
entries and deny entries are accepted).
The anchor is read at startup, so changing it requires a daemon restart.

## Release tooling

`cargo xtask catalog` builds, signs and verifies catalogs; it embeds no key and
the signing key never appears in a command line, an environment variable, a
log or an output:

- `catalog build --spec <file> --output <file>` turns a spec (`schema_version`
  2, `sequence`, `expires_at`, `release` `{version, commit, binary_sets}`,
  `revoked_key_ids`, `revoked_digests` and `packages`, each `{archive,
  platforms, attestations, core}` with `archive` relative to the spec) into the
  unsigned catalog body. Digest, package id, runtime id, version and
  `runtime_api` are read from the archive and its `runtime.toml`; the spec
  cannot supply them. `core` is mandatory in the spec. The body is checked
  with the rules the verifier applies (`package::check_catalog`) before it is
  written, so a catalog the daemon would refuse is not produced. Entries are
  sorted by package id and version, and platforms, binary sets and attestations
  by name, so the output is deterministic.
- `catalog sign --catalog <file> --key-file <file> --key-id <hex> --output
  <file>` signs the body. The key file holds the 32-byte Ed25519 seed as 64
  lowercase hex characters; it must be a regular file owned by the caller with
  no group or other permission bits, one link and no symlink, and on macOS no
  extended ACL beyond deny entries, judged on the opened handle, or the command
  refuses it (an unreadable ACL is refused too). `--key-id` must equal the id
  derived from the key. The result is verified against an anchor of the
  signer's own key before it is written, so an expired catalog or an invalid
  entry is refused instead of emitted. Signatures are deterministic.
- `catalog verify --catalog <file> --anchor <file> [--high-water N]` checks a
  catalog against an anchor file exactly as the daemon does and lists its
  entries.
- `catalog anchor --root <public-key-file>:<not-before>:<not-after>...
  [--revoked-key-id <hex>]... --output <file>` writes the anchor file for one
  or more roots. Each `--root` keeps one root's three values together: the file
  holding its 64-hex public key, the first Unix second it may sign
  (inclusive) and the Unix second from which it may no longer sign
  (exclusive). The window is mandatory; there is no default. The window values
  are split off from the right, so the path may contain colons. The root count
  (1 to 8), repeated keys, empty windows and the revoked-id limit are judged by
  the same anchor validation the daemon applies, and a refused anchor writes no
  file. The roots are written in ascending key id order, so the argument order
  does not change the bytes.
- `catalog public-key --key-file <file>` prints the key id and public key.
- `catalog keygen --output <file>` writes a new random Ed25519 seed as a
  `0600` key file that must not exist yet and prints the key id and public
  key. The plugin index owner ceremony (`index endorse|revoke|channel`) is in
  the [key ceremony runbook](../runbooks/plugin-index-keys.md).

`cargo xtask release assemble` builds the release catalog from the producer
artifacts with the same build, sign and verify code: the sequence is derived
from the version (`major << 40 | minor << 20 | patch`, each component below
`2^20`), `expires_at` is the commit time plus `catalog_validity_days` from
`packaging/release-policy.json`, every entry's `core` is `=<version>`, an
entry's platforms are the targets with an attested matrix row, and each
digest is recomputed from bytes. `cargo xtask release
verify-inventory` re-verifies a finished bundle. See
[release bundle](release-bundle.md).

A catalog has no per-entry expiry: `expires_at` covers the whole document, and a
catalog that lists a digest it also revokes is invalid as a whole. Signing-key
custody is the owner's; the tooling holds no key. The production anchor and its
roots are fixed by the next section.

## Production trust anchor

`packaging/runtime-catalog-anchor.json` is the anchor every release ships. It
lists two roots and no revoked key ids:

| Role | Key id | Valid from (inclusive) | Valid until (exclusive) |
| --- | --- | --- | --- |
| CI secondary, signs routine release catalogs | `e68204fe73c49ca6df7892bda5bdbb9a1694bf240e0e2d8ed80268574c8cd771` | 1791417600 (2026-10-08T00:00:00Z) | 1854576000 (2028-10-08T00:00:00Z) |
| Offline primary, held by the owner | `f52cf66e089130ee817e18db5b52db21ee6b002c29615f47d80b168931ba89fe` | 1791417600 (2026-10-08T00:00:00Z) | 2107036800 (2036-10-08T00:00:00Z) |

The inputs are public only: `packaging/catalog-trust/primary.pub` and `ci.pub`
(64 lowercase hex characters and a newline each) and
`packaging/catalog-trust/roots.txt` (one `<key-file>:<not-before>:<not-after>`
line per root, the key file relative to `roots.txt`). The finished anchor is
checked in and a test in `crates/xtask/src/catalog.rs` regenerates it with the
`catalog anchor` code path and requires byte equality, so the file cannot drift
from its inputs.

Rotation rule: the CI root is rotated before its `not_after` by a `key_chain`
record endorsed by the primary, and a new anchor is shipped with the next
release. The CI root signs routine release catalogs; the primary signs only
CI-key endorsement and CI-revoking catalogs.

Daemon archives (`pohunek-daemon-*` for glibc, musl and macOS arm64, the only
archives holding `pohunekd`) carry `runtime-catalog-anchor.json` at the archive
root, beside the `pohunekd` executable, with mode `0644`; `packaging/stage-archive`
refuses to stage a daemon archive without it. The CLI archive carries no
anchor. Daemon archives also carry `plugin-index-channel.json` at the archive
root beside the anchor, with mode `0644`; `packaging/stage-archive` refuses to
stage a daemon archive without it, and `release assemble` refuses a daemon
archive whose channel bytes differ from the committed
`packaging/plugin-index-channel.json`.

`pohunek service install` and `upgrade` copy the staged anchor into the version
directory next to the daemon (`<prefix>/libexec/pohunek/<version>/`, mode `0644`)
so the `catalog_trust_anchor` doctor check is `ok` for an installed release
layout. An anchor that is not a valid trust anchor is refused with
`service_staged_anchor_invalid` and nothing is published; a build without one
installs and the daemon stays in the absent state. A version directory is
immutable, so republishing it with a different or missing anchor is
`service_version_conflict`.

The same commands copy the staged `plugin-index-channel.json` next to the
anchor (mode `0644`, one link) and treat it like the anchor: a channel file that
does not parse is refused with `service_staged_index_channel_invalid` before any
binary is copied, a build without one installs and the daemon refuses installs
by id, and republishing a version with other channel bytes is
`service_version_conflict`. When the only difference is a channel file that the
staged build ships and the existing version directory lacks, the error is
`service_version_lacks_index_channel` instead: an older CLI published that
directory (a manual `pohunek service upgrade --from <archive>` runs the
installed CLI, not the archive's), and installs by id stay off for that version.
The next release restores them, or `pohunek service uninstall` followed by an
install from `<archive>/packaging/install-daemon.sh` does.

## Limits

Named constants in `crates/package/src/catalog.rs` and `release.rs`: catalog 1
MiB, 256 entries, 16 platforms per entry (64 bytes each), 16 attestations per
entry (one per platform), 16 binary sets per release, core range 128 bytes,
16 key records,
8 signatures, 64 revoked key ids, 1024 revoked digests, 8 anchor roots.
Errors are typed (`CatalogError`) and never carry catalog content.

## Plugin index

A plugin package is authorized by a signed **plugin index**, a document family
separate from the catalog: file name `official-index-v1.json` (schema 1) or
`official-index-v2.json` (schema 2, below), its own
signature domains and its own verifier (`verify_index` in
`crates/package/src/plugin_index.rs`). `verify_index` never calls the catalog
key-set builder, so a catalog signature or key record never counts as an index
one and the reverse. The module is pure: `now`, the persisted marks
(`IndexVerifierState`) and the revoked key ids are inputs.

**Trust is two levels deep.** The caller passes one `endorser` root. That root
alone endorses index key records (scope `official` or `verified`, window at most
366 days) and signs the revocation list embedded in every document. An index
signature counts only when it comes from such a record; a root key, the
endorser included, is an unknown signer. A record endorsed by another record or
by any other root, the release CI root included, is `UnknownEndorser`.

**Tiers and the expected scope.** The index has two tiers, `official` and
`verified` (`IndexScope`, `OFFICIAL_SCOPE` and `VERIFIED_SCOPE` in
`crates/package/src/plugin_index.rs`). They share the document family, the key
record type, the signature domains and the revocation list; the tier lives in
two signed places, the body's `scope` and each key record's `scope`, and the
verifier takes the tier it requires as an explicit input beside the endorser,
the marks and the clock. `verify_index` requires the body to carry exactly the
expected scope (`check_body`) and every key record to carry it (`check_key_record`),
which is what separates the tiers in both directions: a verified key record
never satisfies an official document, and an official key record never
satisfies a verified document. Both scope fields are inside the message their
signature covers, so a record or a body cannot be relabelled to the other tier
without breaking that signature. A tier mismatch is `ScopeMismatch`, which
reports the tier the document names, or `None` when its `scope` names no tier:
the check runs before a key record's endorsement is verified, so the document's
own text is never echoed into the caller's log. One key signs one tier, and
`cargo xtask index endorse` refuses a key id the other tier already endorses;
nothing in a document can show that, because an official document carries only
official records. The check needs nothing from the caller: the two records are
published side by side as `keys/official.record.json` and
`keys/verified.record.json`, so the command reads the other tier's record beside
its `--output` and refuses a key id that record endorses
(`crates/xtask/src/plugin_index.rs`, `refuse_double_endorsement`).
`--other-tier-record` only adds a record published outside that directory. The
file name of `--output` is part of the rule, because it is what the derivation
reads: `index endorse` refuses a name other than `<tier>.record.json`, or a
derived sibling that would be the output itself (`refuse_unpublished_output`),
so a record never carries the other tier's name. The command cannot tell the
index repository from any other directory, though: a record written outside the
repository as `<tier>.record.json` leaves the derived sibling absent, and an
absent sibling passes, so writing a record outside the index repository skips
the cross-tier check. A host
reads the official tier only: the
install path verifies `official-index-v1.json`/`official-index-v2.json` and the
stored `official-v1.json`/`official-v2.json` copies as `IndexScope::Official`
(`crates/daemon/src/packages/mod.rs`, `doctor.rs`), so a verified-tier document
never authorizes a package on a host, whatever it lists. The verified tier
exists for the index repository's second key hierarchy (`keys/verified.record.json`,
`verified-index-v1.json`/`verified-index-v2.json`, environment
`index-sign-verified`); it is created and signed with the same ceremony under
`--scope verified` (see the [key ceremony runbook](../runbooks/plugin-index-keys.md)).
Both tiers share the primary endorsing root and the anchor/channel path, whose
bytes do not change.

**Document.** `{schema_version, index, key_records, signatures, revocations}`,
every object `deny_unknown_fields`, 1 MiB, parsed with the strict JSON subset
of the catalog. `index` is `{schema_version, scope, sequence, expires_at,
entries}`; a schema 1 entry is `{package_id, runtime_id, version, digest, url,
platforms, core}`, and `scope` is the tier `official` or `verified`. `revocations` is `{revocations: {schema_version, sequence,
revoked_key_ids}, signature}` and is required, so a revocation cannot be
withheld separately from the index. Signatures cover the domain prefix plus
the canonical bytes of the member as parsed:

| Signs | Prefix |
|---|---|
| `index` (schema 1) | `pohunek-plugin-index-v1\n` |
| `index` (schema 2) | `pohunek-plugin-index-v2\n` |
| key record without `signature` | `pohunek-plugin-index-key-record-v1\n` |
| `revocations.revocations` | `pohunek-plugin-index-revocations-v1\n` |

**Schema 2 and the `context` entry kind.** A client that reads only schema 1
(`deny_unknown_fields`, one schema version) refuses a document with a new field
as a whole, so an additive field would break runtime installs on every shipped
host. Schema 2 is therefore a new schema version published under its own file
name, `official-index-v2.json`, beside the unchanged schema 1 document: the
index repository publishes both from the same entries tree (`cargo xtask index
build --schema-version 1|2`), and a host that reads only schema 1 keeps
resolving runtime plugins from `official-index-v1.json` and never sees a
context entry. Both documents are built at the same `--sequence`: a daemon
keeps one index high-water mark for both, so a document built at a lower
sequence than the other is refused as stale once the other was installed from.
The schema 2 body is signed under its own domain prefix, so a
schema 1 signature never verifies a schema 2 body; the key records, the
endorser root, the channel file and the embedded revocation list (still
`schema_version` 1, signed as before) are the same in both. A schema 2 entry
has a `kind`:

- `runtime`: the schema 1 entry plus `"kind": "runtime"`, with a `runtime_id`.
  Its package id is `pohunek.runtime.` plus the runtime id and never starts
  with `pohunek.context.`.
- `context`: `{package_id, kind: "context", version, digest, url, platforms,
  core}` with no `runtime_id`. Its package id is `pohunek.context.` plus a
  non-empty name. A context package exports a directory of files and no
  runtime or commands (for example `pohunek.context.assistant`).

A schema 1 entry has no `kind` and is a `runtime` entry; a `kind` in a schema 1
document, a schema 2 entry without one, a `context` entry with a `runtime_id` or
a `runtime` entry without one is an invalid entry (`IndexEntryRejection::Kind`),
and a package id under the other kind's prefix is
`IndexEntryRejection::PackageIdKind`. The kinds never authorize each other:
`VerifiedIndex::authorize` (runtime) and `VerifiedIndex::authorize_context`
(context) return `KindMismatch` for an entry of the other kind, and the daemon
reaches the context rule only for a descriptor with no runtime and no commands.
`authorize_context` checks, first failure wins: listed, kind `context`, identity
equal, `pohunek.` namespace, package id `pohunek.context.` plus a name, core
range, platform. A daemon that reads schema 2 reports
`package_install_index_context_supported`; the CLI resolves a
`pohunek.context.*` reference from `official-index-v2.json` only, and every
runtime reference from `official-index-v1.json`, with no fallback: a daemon that
predates schema 2 cannot read the schema 2 document, so a runtime install keeps
needing the schema 1 file.

**Residual risk of the single key scope per tier.** One key signs every entry of
its tier, runtime and context alike; the separation of the kinds lives in the
verifier rules above, not in a per-kind key hierarchy. The same index key could
already list
a runtime package that executes code, so a context entry does not widen what a
stolen index key can do, but it is a second thing it can do: a stolen key could
list a malicious `pohunek.context.assistant`, which changes the knowledge an
assistant session reads and so influences a capable agent at the prompt level,
until the revocation list names the key. Revoking the digest of such a package
stops it from being served too: the assistant refuses a revoked context package
like a revoked runtime. The bounds are the same as for runtime
entries: a document lives at most 14 days (`LifetimeTooLong`, `Expired`), the
sequence cannot lead the host clock by more than a day, the endorser root can
revoke the key at any time, and every install shows the resolved package, version
and digest before it writes. Per-kind key scopes (a `kinds` allow-list on the key
record) are the next step if that risk is not acceptable. The tier separation
itself is enforced, not deferred: a verified key cannot sign an official
document and the reverse (see "Tiers and the expected scope" above and
[Admission through the index](../guides/plugin-repositories.md#admission-through-the-index)).

**Freshness.** `sequence` is the Unix second of signing. A sequence below the
persisted high-water mark is `StaleSequence` (an equal one is accepted); one
more than a day ahead of `now` is `SequenceInFuture`, which bounds how far a
stolen index key can raise a host's mark. `expires_at - sequence` must be in
`1..=14 days` (`LifetimeTooLong`), and `now >= expires_at` is `Expired`. The
revocation list has its own sequence and mark (`StaleRevocation`).

**Revocation.** The revoked set is the caller's `base_revoked`, the state's
accumulated ids and the document's list. The endorser or a signing key in it
is `SignerRevoked`.

**Verification order** (first failure wins): size, strict parse, schema
version, typed decode, limits (256 entries, 4 key records, 4 signatures, 64
revoked ids); endorser window; revocation signature and sequence; revoked set;
key records (each one's scope against the expected tier); signatures; body
scope against the expected tier, sequence, lifetime, expiry; entry
structure (platforms, URL of printable ASCII up to 512 bytes, core string of
1..=128 bytes that is not parsed, no duplicate `(package_id, version)` or
digest, one-to-one package and runtime ids). `parse_index_envelope` runs only
the first five checks for untrusted version selection.

**Stored copy.** The daemon persists the verified document byte-exact under
`<plugins>/index/` (`official-v1.json`/`official-v2.json` with a `stored.json`
sidecar recording `stored_at` per schema) and accumulates `reserved_runtime_ids`
in `index-state.json`: the declared runtime ids of every verified document ever
stored. `plugin.index.apply` (the CLI's `plugin index refresh`) verifies and
stores; a by-id install stores the verified document whenever it raises the
index marks, and a failed store is only logged, so the next refresh or doctor
reports a missing or older copy. The CLI refreshes on demand only: it uses the
stored copy when it is unexpired, younger than 24h, not below the index marks
and of the schema the package needs (a context package needs the schema 2
copy), and refreshes first otherwise. A failed refresh falls back to an
unexpired stored copy with a warning, and without one returns the refresh
error; a fresh copy that does not list the package triggers one refresh.
`--index-url` bypasses the stored copy for that install. A local
(`--sha256`/`link`) install of any `pohunek.` package id is refused with
`package_id_reserved` before the runtime-id check; one whose declared runtime
id is in `reserved_runtime_ids` is refused with `package_runtime_not_claimable`.
An `index-state.json` that is
damaged, of an unsupported schema or has the wrong mode or owner refuses local
installs, links and refreshes with `package_index_state_unreadable`.
`pohunek plugin index refresh --repair-state` repairs a damaged or
unsupported-schema file: it verifies the fetched document against the stored
verified copy (a lower sequence is `package_index_rollback`), commits the new
state first, and keeps the damaged bytes as `index-state.json.damaged-<unix-ts>`
with the same mode. A wrong mode or owner is never repaired.
Doctor verifies the stored copy: `current`, `stale`, `package_index_expired`,
`package_index_invalid`, `package_index_state_unreadable`, `not_refreshed` (an index-origin
package and no stored copy), `package_revoked` (index-provenance delisting only: fail for the selected
version of an id, warn for an unselected one a profile pin or session still references, silent for
an unreferenced one; when the selected version is revoked and the verified index admits only
lower versions for this host's core and platform, the fail detail names
`pohunek plugin install <id>@<highest admitted> --yes` followed by
`pohunek plugin select <id> --version <highest admitted>` (by digest when that admitted
digest is already installed) instead of `pohunek plugin update`,
which refuses a downgrade; when the admitted version is installed under an older digest
the index no longer admits (it republished that version), either branch names
`pohunek plugin uninstall <id> --digest <older digest> --yes` first, because the install
is refused while that digest stays installed; when it admits a higher version, the detail names
`pohunek plugin install <id> --yes` followed by `pohunek plugin select <id> --version <highest
admitted>` (when that admitted digest is already installed, the select names the digest,
because selecting by version is refused as ambiguous whenever another digest of the same
version is installed; an equal admitted version under another digest names
`pohunek plugin uninstall <id> --digest <delisted digest> --yes` first, because the registry
refuses a second digest of an installed id and version; a detail naming uninstalling a
delisted digest a session or profile still references adds that the profile pin or the
session using it must be removed first); when it admits no version for this
host, the detail names uninstalling the delisted version by version, or selecting another
installed admitted version by its digest; catalog-provenance bundled runtimes are never
checked here), or
`runtime_id_reserved_by_official` (local-provenance holder of a reserved id).

**Install-time authorization.** `VerifiedIndex::authorize` takes the entry
with the given digest and checks, first failure wins: listed (`NotListed`),
kind `runtime` (`KindMismatch`), identity equal (`IdentityMismatch`), `pohunek.` namespace (`Namespace`),
runtime id not one of `shell`, `codex`, `claude`, `hermes`, `pi`
(`RuntimeRefused`), package id exactly `pohunek.runtime.` plus the runtime id
(`PackageIdBinding`, which keeps an entry from claiming a release package id),
core range that parses with at least one comparator (`CoreRange`), range that
matches the running core (`CoreExcluded`), platform listed (`Platform`). Core
range, platform, namespace and refused runtime ids are per-entry refusals, so
one unusable entry never invalidates the index for the others. With the
`semver` crate a pre-release core such as `0.41.0-rc.1` does not match
`>=0.40.0`, so a release-candidate daemon refuses those entries with
`CoreExcluded`.

**Entries tree and tooling.** The index repository holds one TOML file per
admitted version at `official/<package_id>/<version>.toml`, and
`cargo xtask index build` accepts no other file, directory, depth or symbolic
link. The directory name equals `package_id` and the file stem equals
`version`. The file is `deny_unknown_fields`:

```toml
package_id = "pohunek.runtime.muse"
runtime_id = "muse"
version = "0.2.0"
digest = "sha256:<64 hex>"
url = "https://github.com/<owner>/<repo>/releases/download/v0.2.0/<package_id>-0.2.0.tar.zst"
platforms = ["x86_64-unknown-linux-gnu", "aarch64-apple-darwin"]
core = ">=0.40.0"

[source]
repo = "<owner>/<repo>"
repo_id = 1            # numeric GitHub repository id, greater than 0
tag = "v0.2.0"         # `v` plus version
commit = "<40 lowercase hex>"
built_with = "v0.40.0" # release tag of the workflow that built it, never a sha
```

The seven fields before `[source]` are the signed entry. A context entry sets
`kind = "context"`, omits `runtime_id` and uses a package id of the form
`pohunek.context.<name>` with `core = ">=M.m.0, <(M+1).0.0"` for
`built_with = "vM.m.p"` (the content floor to the next major; admission
refuses a context entry whose range admits a core below the higher of the
first core that reads schema 2 and the `built_with` minor, whose package
version's major.minor differs from `built_with`'s, or which admits the next
major after `built_with`);
`kind = "runtime"` is the default. `index build --schema-version 1` (the
default) leaves the context entries of the tree out, because schema 1 cannot
list them, and `--schema-version 2` writes the `kind` of every entry. `[source]` is
admission metadata: it is validated (`repo` is `owner/name` over letters,
digits, `-`, `.` and `_`, never `.` or `..` as the name), and never copied into
the document. `index build --entries <dir> --print-source` prints it as
`key=value` lines for a tree that holds exactly one entry. Entries are sorted
by `(package_id, version)`, and the result must pass the daemon's body rules
(freshness, lifetime, entry structure) before it is written.

`index check-entry --entries <tree of one entry> --existing <admitted tree>
--core-version <X.Y.Z> --stage schema|core-range` runs the admission predicates
that need the daemon's own definitions: package-id binding, refused runtime
ids, identity and digest uniqueness against the admitted tree, release-semver
version order, and the core range (parsed with the daemon's parser, a lower
bound of at least 0.40.0 that admits the pinned core). A refusal exits 1 with
`predicate=<name>: <detail>` with `<name>` one of `schema`, `existing-tree`, `package-id-binding`, `refused-runtime-id`, `url-charset`, `identity-conflict`, `duplicate-digest`, `version-not-semver`, `version-not-release`, `duplicate-version`, `version-not-greater`, `core-range-unparsed`, `core-prerelease`, `core-excludes-core-tag`, `core-lower-bound` (the `Predicate` enum of
`crates/xtask/src/plugin_index/admit.rs`); success of stage `schema` prints the
validated entry fields as `key=value` lines.

Signing never happens in an xtask process. `index message` writes the file a
signature covers (the index domain prefix and the canonical bytes of the
`index` member as parsed), `index attach` inserts a signature made over that
file elsewhere (128 lowercase hex characters, one optional newline) and writes
the document only if `verify_index` accepts it with the signer named by
`--key-id`, and `index verify` runs the same verifier at the current time with
the anchor's revoked ids and optional high-water marks. `index verify --record
--revocations [--previous-revocations]` checks key material for a change to
the index repository with `verify_key_record_document` and
`verify_revocation_document`, the functions `verify_index` itself calls per
record and for the embedded list; a verification failure exits 1 with the
error text. `index throwaway --entries <dir> --output <dir>` writes an anchor
that trusts one random root, the channel naming it and an index signed by a
random key endorsed by that root (valid for a day, seeds never written), into
an empty directory outside the checkout; no release anchor trusts it.

**Channel file.** The endorser root is named by `plugin-index-channel.json`
beside the trust anchor: `{"schema_version": 1, "index_endorser_key_id": "<64
hex>"}`, `deny_unknown_fields`, at most 4 KiB, parsed with the strict JSON
subset (`parse_index_channel`, typed `IndexChannelError`). The file holds no key
material: `IndexChannel::endorser(&anchor)` returns the anchor root with that id
and fails with `EndorserNotInAnchor` when there is none. There is no compiled
fallback, so a missing channel file leaves index installs refused (the reader of
the file owns that refusal). The official document URLs, in contrast, are
compiled into the CLI (`OFFICIAL_INDEX_URL`, `OFFICIAL_INDEX_URL_V2`,
`crates/cli/src/commands/plugin_index.rs:32`, `:52`): those URLs are a fetch
address the daemon still verifies, while the channel file names the endorser
root that trust decision rests on. Both are the accepted design (see
[Admission through the index](../guides/plugin-repositories.md#admission-through-the-index)).

The daemon reads the channel file in the anchor's directory, after a loaded
anchor only, under the anchor's file policy (regular, size-bounded, owned by
the daemon user or root, not writable by others, one link, safe directory
chain). A missing file leaves index installs refused with
`official_trust_unavailable`; a file the policy or the parser refuses, or one
naming an endorser the anchor lacks, refuses them with
`official_trust_anchor_invalid`. Neither affects catalog installs. `host.inspect`
reports `package_install_index_supported` only for a loaded channel, and
`pohunek doctor` reports the `plugin_index_channel` check (`ok`, `warn`,
`fail`) only beside a loaded anchor.
