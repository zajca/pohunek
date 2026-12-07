//! Scenarios for the official plugin snapshot (`plugin sync-lock`,
//! `plugin lock-check`) driven through the real `xtask` binary in a hermetic
//! environment.
//!
//! The expected lock is derived outside the code under test: the entries are
//! written here, the index is signed by `index throwaway` into a throwaway
//! trust, and every expected field is restated from the entry files and the
//! signed document (the source of an entry comes from the entries tree, the
//! digest and platforms from the signed entry, the sequence from the document).
//!
//! - the snapshot records the newest runtime entry of every package id, keeps
//!   a context entry out, and records the source of each entry;
//! - a second run reports the lock unchanged and leaves the file in place;
//! - source metadata that disagrees with the signed release URL, and a tree
//!   file whose digest the signed entry does not name, are refused without
//!   writing a lock;
//! - a lock the index no longer authorizes fails the check, an index that
//!   admits a newer version only warns, and a lock of another schema is
//!   refused;
//! - a pin resolves to the version the current index still lists with the
//!   locked digest, and a withdrawn version or a revoked digest fails by
//!   name;
//! - an empty lock passes only when its exclusions cover every runtime
//!   package the index publishes;
//! - the committed snapshot is schema 1, sorted, and records a source and a
//!   digest for every entry.

// Rust guideline compliant 2026-11-16

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::Output;

use pohunek_test_support::env::TestEnv;
use serde_json::{json, Value};

/// Commit a fixture entry names as its source commit; the reader only requires
/// 40 lowercase hex characters.
const COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// Digest of a fixture archive: the reader only requires `sha256:<64 hex>`.
fn digest(byte: char) -> String {
    format!("sha256:{}", byte.to_string().repeat(64))
}

/// One fixture entry of the entries tree.
struct Entry {
    package_id: &'static str,
    kind: Option<&'static str>,
    runtime_id: Option<&'static str>,
    version: &'static str,
    digest_byte: char,
    repo: &'static str,
    repo_id: u64,
    platforms: [&'static str; 2],
}

impl Entry {
    /// The entry file document.
    fn toml(&self) -> String {
        let tag = format!("v{}", self.version);
        let url = format!(
            "https://github.com/{}/releases/download/{tag}/{}-{}.tar.zst",
            self.repo, self.package_id, self.version
        );
        let kind = self
            .kind
            .map(|kind| format!("kind = \"{kind}\"\n"))
            .unwrap_or_default();
        let runtime = self
            .runtime_id
            .map(|runtime| format!("runtime_id = \"{runtime}\"\n"))
            .unwrap_or_default();
        format!(
            "package_id = \"{}\"\n{kind}{runtime}version = \"{}\"\ndigest = \"{}\"\nurl = \"{url}\"\nplatforms = [\"{}\", \"{}\"]\ncore = \">=0.40.0\"\n\n[source]\nrepo = \"{}\"\nrepo_id = {}\ntag = \"{tag}\"\ncommit = \"{COMMIT}\"\nbuilt_with = \"v0.44.0\"\n",
            self.package_id,
            self.version,
            digest(self.digest_byte),
            self.platforms[0],
            self.platforms[1],
            self.repo,
            self.repo_id,
        )
    }

    /// The lock entry `sync-lock` must record for this entry.
    fn expected(&self, sequence: u64) -> Value {
        let mut platforms = self.platforms.to_vec();
        platforms.sort_unstable();
        json!({
            "repo": self.repo,
            "repo_id": self.repo_id,
            "tag": format!("v{}", self.version),
            "package_id": self.package_id,
            "runtime_id": self.runtime_id.expect("a locked entry has a runtime id"),
            "version": self.version,
            "sha256": digest(self.digest_byte),
            "platforms": platforms,
            "index_sequence": sequence,
        })
    }
}

const MUSE_OLD: Entry = Entry {
    package_id: "pohunek.runtime.muse",
    kind: None,
    runtime_id: Some("muse"),
    version: "0.1.0",
    digest_byte: '1',
    repo: "pohunekd/plugin-muse-code",
    repo_id: 1001,
    platforms: ["x86_64-unknown-linux-gnu", "aarch64-apple-darwin"],
};

const MUSE: Entry = Entry {
    package_id: "pohunek.runtime.muse",
    kind: None,
    runtime_id: Some("muse"),
    version: "0.2.0",
    digest_byte: '2',
    repo: "pohunekd/plugin-muse-code",
    repo_id: 1001,
    platforms: ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"],
};

const MUSE_NEWER: Entry = Entry {
    package_id: "pohunek.runtime.muse",
    kind: None,
    runtime_id: Some("muse"),
    version: "0.3.0",
    digest_byte: '3',
    repo: "pohunekd/plugin-muse-code",
    repo_id: 1001,
    platforms: ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"],
};

/// The same version as [`MUSE_OLD`] with another digest: the index revoked the
/// archive it first admitted under that version.
const MUSE_OLD_REVOKED: Entry = Entry {
    package_id: "pohunek.runtime.muse",
    kind: None,
    runtime_id: Some("muse"),
    version: "0.1.0",
    digest_byte: '9',
    repo: "pohunekd/plugin-muse-code",
    repo_id: 1001,
    platforms: ["x86_64-unknown-linux-gnu", "aarch64-apple-darwin"],
};

const AURORA: Entry = Entry {
    package_id: "pohunek.runtime.aurora",
    kind: None,
    runtime_id: Some("aurora"),
    version: "0.1.0",
    digest_byte: '4',
    repo: "pohunekd/plugin-aurora",
    repo_id: 1002,
    platforms: ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"],
};

const NOTES: Entry = Entry {
    package_id: "pohunek.context.notes",
    kind: Some("context"),
    runtime_id: None,
    version: "0.1.0",
    digest_byte: '5',
    repo: "pohunekd/plugin-notes",
    repo_id: 1003,
    platforms: ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"],
};

/// A hermetic checkout with an entries tree and a throwaway index trust.
struct Fixture {
    env: TestEnv,
}

fn s(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

impl Fixture {
    fn new() -> Self {
        let env = TestEnv::new().expect("hermetic test environment");
        let marker = env.cwd().join("crates/xtask/Cargo.toml");
        std::fs::create_dir_all(marker.parent().expect("parent")).expect("mkdir");
        std::fs::write(marker, "").expect("marker");
        let fixture = Self { env };
        fixture.write_exclusions(&[]);
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.env.root().join(name)
    }

    /// Writes the reviewed exclusion file the checkout carries.
    fn write_exclusions(&self, entries: &[Value]) {
        let path = self
            .env
            .cwd()
            .join("packaging/official-plugins.exclusions.json");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        let document = json!({ "schema_version": 1, "entries": entries });
        std::fs::write(
            path,
            serde_json::to_vec_pretty(&document).expect("exclusions json"),
        )
        .expect("write exclusions");
    }

    /// Writes an entries tree holding `entries` and returns its root.
    fn tree(&self, name: &str, entries: &[&Entry]) -> PathBuf {
        let tree = self.path(name);
        for entry in entries {
            let path = tree
                .join("official")
                .join(entry.package_id)
                .join(format!("{}.toml", entry.version));
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(&path, entry.toml()).expect("write entry");
        }
        tree
    }

    /// Signs the entries tree `tree` into a throwaway trust and returns the
    /// anchor, the channel and the signed index.
    fn trust(&self, name: &str, tree: &Path) -> Trust {
        let output = self.path(name);
        std::fs::create_dir(&output).expect("mkdir");
        self.xtask_ok(&[
            "index",
            "throwaway",
            "--entries",
            s(tree),
            "--output",
            s(&output),
            "--schema-version",
            "2",
        ]);
        Trust {
            anchor: output.join("runtime-catalog-anchor.json"),
            channel: output.join("plugin-index-channel.json"),
            index: output.join("official-index-v2.json"),
        }
    }

    fn xtask(&self, args: &[&str]) -> Output {
        self.env
            .command(pohunek_test_support::bin_exe("xtask"))
            .current_dir(self.env.cwd())
            .args(args)
            .output()
            .expect("run xtask")
    }

    fn xtask_ok(&self, args: &[&str]) -> String {
        let output = self.xtask(args);
        assert!(
            output.status.success(),
            "xtask {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("utf-8 stdout")
    }

    /// Runs the command and requires the process `code`, the stderr `reason`,
    /// and an unchanged `output` path.
    fn assert_refused(&self, args: &[&str], code: i32, output: &Path, reason: &str) {
        let existed = output.exists();
        let result = self.xtask(args);
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(code), "{args:?}: {stderr}");
        assert!(stderr.contains(reason), "expected {reason:?} in: {stderr}");
        assert_eq!(output.exists(), existed, "a refusal changed the output");
    }

    /// Runs `plugin sync-lock` for `trust` and `tree`, writing `lock`.
    fn sync(&self, trust: &Trust, tree: &Path, lock: &Path) -> String {
        self.xtask_ok(&[
            "plugin",
            "sync-lock",
            "--index",
            s(&trust.index),
            "--tree",
            s(tree),
            "--anchor",
            s(&trust.anchor),
            "--channel",
            s(&trust.channel),
            "--output",
            s(lock),
        ])
    }

    /// Runs `plugin lock-check` for `trust` and `lock`.
    fn check(&self, trust: &Trust, lock: &Path) -> Output {
        self.xtask(&[
            "plugin",
            "lock-check",
            "--index",
            s(&trust.index),
            "--anchor",
            s(&trust.anchor),
            "--channel",
            s(&trust.channel),
            "--lock",
            s(lock),
        ])
    }
}

/// The three documents of one throwaway trust.
struct Trust {
    anchor: PathBuf,
    channel: PathBuf,
    index: PathBuf,
}

/// The sequence of the signed index at `path`.
fn sequence_of(index: &Path) -> u64 {
    let document: Value =
        serde_json::from_slice(&std::fs::read(index).expect("read the index")).expect("index json");
    document["index"]["sequence"]
        .as_u64()
        .expect("the index carries a sequence")
}

#[test]
fn the_snapshot_records_the_newest_runtime_entry_of_the_signed_index() {
    let fixture = Fixture::new();
    let tree = fixture.tree("tree", &[&MUSE_OLD, &MUSE, &AURORA, &NOTES]);
    let trust = fixture.trust("trust", &tree);
    let sequence = sequence_of(&trust.index);
    let lock = fixture.path("official-plugins.lock.json");

    let stdout = fixture.sync(&trust, &tree, &lock);
    assert_eq!(
        stdout,
        format!("plugin sync-lock ok: 2 entries from index sequence {sequence}, rewritten\n")
    );

    let document: Value =
        serde_json::from_slice(&std::fs::read(&lock).expect("read the lock")).expect("lock json");
    // The context entry serves no runtime and stays out; the older muse
    // version loses to the newest one; the entries are sorted by package id.
    assert_eq!(
        document,
        json!({
            "schema_version": 1,
            "entries": [AURORA.expected(sequence), MUSE.expected(sequence)],
        })
    );
    let text = std::fs::read_to_string(&lock).expect("read the lock text");
    assert!(text.ends_with("}\n"), "the lock ends with one newline");
}

#[test]
fn a_second_run_reports_the_lock_unchanged_and_leaves_the_file_in_place() {
    let fixture = Fixture::new();
    let tree = fixture.tree("tree", &[&MUSE, &AURORA]);
    let trust = fixture.trust("trust", &tree);
    let lock = fixture.path("official-plugins.lock.json");
    fixture.sync(&trust, &tree, &lock);
    let inode = std::fs::metadata(&lock).expect("metadata").ino();

    let stdout = fixture.sync(&trust, &tree, &lock);
    assert!(stdout.ends_with(", unchanged\n"), "{stdout}");
    assert_eq!(std::fs::metadata(&lock).expect("metadata").ino(), inode);
}

#[test]
fn source_metadata_that_disagrees_with_the_signed_release_url_is_refused() {
    let fixture = Fixture::new();
    let tree = fixture.tree("tree", &[&MUSE, &AURORA]);
    let trust = fixture.trust("trust", &tree);
    // The `[source]` table is admission metadata: it never enters the signed
    // document, so the client pins it against the release URL the signed entry
    // names. A tree edited to point the dispatch at another repository is
    // refused.
    let entry = tree.join("official/pohunek.runtime.muse/0.2.0.toml");
    let text = std::fs::read_to_string(&entry).expect("read entry");
    let replaced = text.replace(
        "repo = \"pohunekd/plugin-muse-code\"",
        "repo = \"pohunekd/plugin-other\"",
    );
    assert_ne!(text, replaced);
    std::fs::write(&entry, replaced).expect("write entry");
    let lock = fixture.path("official-plugins.lock.json");

    fixture.assert_refused(
        &[
            "plugin",
            "sync-lock",
            "--index",
            s(&trust.index),
            "--tree",
            s(&tree),
            "--anchor",
            s(&trust.anchor),
            "--channel",
            s(&trust.channel),
            "--output",
            s(&lock),
        ],
        1,
        &lock,
        "is released from `pohunekd/plugin-muse-code` but its source names `pohunekd/plugin-other`",
    );
}

#[test]
fn a_tree_file_whose_digest_the_signed_entry_does_not_name_is_refused() {
    let fixture = Fixture::new();
    let tree = fixture.tree("tree", &[&MUSE, &AURORA]);
    let trust = fixture.trust("trust", &tree);
    let entry = tree.join("official/pohunek.runtime.aurora/0.1.0.toml");
    let text = std::fs::read_to_string(&entry).expect("read entry");
    let replaced = text.replace(&digest('4'), &digest('f'));
    assert_ne!(text, replaced);
    std::fs::write(&entry, replaced).expect("write entry");
    let lock = fixture.path("official-plugins.lock.json");

    fixture.assert_refused(
        &[
            "plugin",
            "sync-lock",
            "--index",
            s(&trust.index),
            "--tree",
            s(&tree),
            "--anchor",
            s(&trust.anchor),
            "--channel",
            s(&trust.channel),
            "--output",
            s(&lock),
        ],
        1,
        &lock,
        "the entries tree of index",
    );
}

#[test]
fn lock_check_fails_when_the_index_no_longer_authorizes_a_locked_archive() {
    let fixture = Fixture::new();
    let tree = fixture.tree("tree", &[&MUSE_OLD, &MUSE]);
    let trust = fixture.trust("trust", &tree);
    let lock = fixture.path("official-plugins.lock.json");
    fixture.sync(&trust, &tree, &lock);

    // The index drops muse 0.2.0 (its digest was revoked): the locked archive
    // is no longer authorized anywhere.
    let dropped = fixture.tree("dropped", &[&MUSE_OLD]);
    let dropped_trust = fixture.trust("dropped-trust", &dropped);
    let result = fixture.check(&dropped_trust, &lock);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("`pohunek.runtime.muse` `0.2.0` is no longer listed"),
        "{stderr}"
    );
}

#[test]
fn lock_check_warns_when_the_index_admits_a_newer_version() {
    let fixture = Fixture::new();
    let tree = fixture.tree("tree", &[&MUSE_OLD, &MUSE]);
    let trust = fixture.trust("trust", &tree);
    let lock = fixture.path("official-plugins.lock.json");
    fixture.sync(&trust, &tree, &lock);

    let newer = fixture.tree("newer", &[&MUSE_OLD, &MUSE, &MUSE_NEWER, &AURORA]);
    let newer_trust = fixture.trust("newer-trust", &newer);
    let result = fixture.check(&newer_trust, &lock);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("warn: the official index admits `pohunek.runtime.muse` `0.3.0`"),
        "{stderr}"
    );
    assert!(
        stderr.contains("warn: the official index admits `pohunek.runtime.aurora` `0.1.0`, which the lock does not list"),
        "{stderr}"
    );
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        stdout.starts_with("plugin lock-check ok: 1 entries against index sequence "),
        "{stdout}"
    );
}

#[test]
fn lock_check_refuses_a_lock_document_of_another_schema() {
    let fixture = Fixture::new();
    let tree = fixture.tree("tree", &[&MUSE]);
    let trust = fixture.trust("trust", &tree);
    let lock = fixture.path("official-plugins.lock.json");
    std::fs::write(&lock, br#"{"schema_version":2,"entries":[]}"#).expect("write lock");

    let result = fixture.check(&trust, &lock);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("the official plugin lock is schema 2, not 1"),
        "{stderr}"
    );
}

#[test]
fn a_dropped_package_stays_out_across_a_sync_lock_run() {
    let fixture = Fixture::new();
    let tree = fixture.tree("tree", &[&MUSE, &AURORA]);
    let trust = fixture.trust("trust", &tree);
    let sequence = sequence_of(&trust.index);
    let lock = fixture.path("official-plugins.lock.json");
    fixture.sync(&trust, &tree, &lock);

    let exclusion = json!({
        "action": "exclude",
        "package_id": "pohunek.runtime.aurora",
        "reason": "owner-approved drop while the plugin catches up with the core fix",
    });
    fixture.write_exclusions(std::slice::from_ref(&exclusion));
    let stdout = fixture.sync(&trust, &tree, &lock);
    assert_eq!(
        stdout,
        format!("plugin sync-lock ok: 1 entries from index sequence {sequence}, rewritten\n")
    );

    let document: Value =
        serde_json::from_slice(&std::fs::read(&lock).expect("read the lock")).expect("lock json");
    assert_eq!(
        document,
        json!({
            "schema_version": 1,
            "exclusions": [exclusion],
            "entries": [MUSE.expected(sequence)],
        })
    );
}

#[test]
fn a_pinned_version_resolves_against_the_current_index() {
    let fixture = Fixture::new();
    let old_tree = fixture.tree("old", &[&MUSE_OLD, &AURORA]);
    let old_trust = fixture.trust("old-trust", &old_tree);
    let lock = fixture.path("official-plugins.lock.json");
    fixture.sync(&old_trust, &old_tree, &lock);

    let newer_tree = fixture.tree("newer", &[&MUSE_OLD, &MUSE, &AURORA]);
    let newer_trust = fixture.trust("newer-trust", &newer_tree);
    let newer_sequence = sequence_of(&newer_trust.index);
    let exclusion = json!({
        "action": "pin",
        "package_id": "pohunek.runtime.muse",
        "version": "0.1.0",
        "reason": "0.2.0 cannot pass the proof; hold the previous version until it is withdrawn",
    });
    fixture.write_exclusions(std::slice::from_ref(&exclusion));
    fixture.sync(&newer_trust, &newer_tree, &lock);

    // The pin holds 0.1.0, but the entry comes from the index that still
    // authorizes it, not from the previous lock: the hold never freezes an
    // archive the index has not confirmed.
    let document: Value =
        serde_json::from_slice(&std::fs::read(&lock).expect("read the lock")).expect("lock json");
    assert_eq!(
        document,
        json!({
            "schema_version": 1,
            "exclusions": [exclusion],
            "entries": [AURORA.expected(newer_sequence), MUSE_OLD.expected(newer_sequence)],
        })
    );

    // The index admits 0.2.0 above the pinned version: holding it is the
    // reason the pin exists, so the drift warning stays out of it.
    let result = fixture.check(&newer_trust, &lock);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(0), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");

    // The index withdraws the pinned version: a pin no longer exempts it from
    // the revocation check, and a sync cannot hold a version the index is
    // done with. Both fail by name.
    let withdrawn = fixture.tree("withdrawn", &[&MUSE, &AURORA]);
    let withdrawn_trust = fixture.trust("withdrawn-trust", &withdrawn);
    let result = fixture.check(&withdrawn_trust, &lock);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("`pohunek.runtime.muse` `0.1.0` is no longer listed by the official index"),
        "{stderr}"
    );

    fixture.assert_refused(
        &[
            "plugin",
            "sync-lock",
            "--index",
            s(&withdrawn_trust.index),
            "--tree",
            s(&withdrawn),
            "--anchor",
            s(&withdrawn_trust.anchor),
            "--channel",
            s(&withdrawn_trust.channel),
            "--output",
            s(&lock),
        ],
        1,
        &lock,
        "the official plugin exclusion pins `pohunek.runtime.muse` `0.1.0`, which the official index does not list",
    );

    let missing = fixture.tree("missing", &[&MUSE]);
    let missing_trust = fixture.trust("missing-trust", &missing);
    let result = fixture.check(&missing_trust, &lock);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("`pohunek.runtime.aurora` `0.1.0` is no longer listed"),
        "{stderr}"
    );
}

#[test]
fn a_pin_of_a_revoked_digest_is_refused() {
    let fixture = Fixture::new();
    let tree = fixture.tree("tree", &[&MUSE_OLD, &AURORA]);
    let trust = fixture.trust("trust", &tree);
    let lock = fixture.path("official-plugins.lock.json");
    let exclusion = json!({
        "action": "pin",
        "package_id": "pohunek.runtime.muse",
        "version": "0.1.0",
        "reason": "hold the working version while 0.2.0 is fixed",
    });
    fixture.write_exclusions(std::slice::from_ref(&exclusion));
    fixture.sync(&trust, &tree, &lock);

    // The index keeps listing 0.1.0 but under another digest, which is how it
    // revokes an archive: the pin must not carry the old digest across.
    let revoked = fixture.tree("revoked", &[&MUSE_OLD_REVOKED, &AURORA]);
    let revoked_trust = fixture.trust("revoked-trust", &revoked);
    fixture.assert_refused(
        &[
            "plugin",
            "sync-lock",
            "--index",
            s(&revoked_trust.index),
            "--tree",
            s(&revoked),
            "--anchor",
            s(&revoked_trust.anchor),
            "--channel",
            s(&revoked_trust.channel),
            "--output",
            s(&lock),
        ],
        1,
        &lock,
        "the official plugin exclusion pins `pohunek.runtime.muse` `0.1.0`, but the official index lists it with digest",
    );

    // The same lock checked against that index fails the revocation arm the
    // pin used to be exempt from.
    let result = fixture.check(&revoked_trust, &lock);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("`pohunek.runtime.muse` `0.1.0` is listed with digest"),
        "{stderr}"
    );
}

#[test]
fn an_unknown_package_id_is_refused_by_name() {
    let fixture = Fixture::new();
    let tree = fixture.tree("tree", &[&MUSE]);
    let trust = fixture.trust("trust", &tree);
    let lock = fixture.path("official-plugins.lock.json");
    fixture.write_exclusions(&[json!({
        "action": "exclude",
        "package_id": "pohunek.runtime.unknown",
        "reason": "a typo must be refused before it silently excludes nothing",
    })]);

    fixture.assert_refused(
        &[
            "plugin",
            "sync-lock",
            "--index",
            s(&trust.index),
            "--tree",
            s(&tree),
            "--anchor",
            s(&trust.anchor),
            "--channel",
            s(&trust.channel),
            "--output",
            s(&lock),
        ],
        1,
        &lock,
        "the official plugin exclusion names `pohunek.runtime.unknown`, which is not a runtime package in the official index or the committed lock",
    );
}

#[test]
fn an_empty_lock_records_a_reviewed_all_package_exclusion() {
    let fixture = Fixture::new();
    let tree = fixture.tree("tree", &[&MUSE, &AURORA]);
    let trust = fixture.trust("trust", &tree);
    let lock = fixture.path("official-plugins.lock.json");
    let exclusions = [
        json!({
            "action": "exclude",
            "package_id": "pohunek.runtime.aurora",
            "reason": "all official plugins are held back for this core-only hotfix",
        }),
        json!({
            "action": "exclude",
            "package_id": "pohunek.runtime.muse",
            "reason": "all official plugins are held back for this core-only hotfix",
        }),
    ];
    fixture.write_exclusions(&exclusions);

    let stdout = fixture.sync(&trust, &tree, &lock);
    assert_eq!(
        stdout,
        format!(
            "plugin sync-lock ok: 0 entries from index sequence {}, rewritten\n",
            sequence_of(&trust.index)
        )
    );
    let document: Value =
        serde_json::from_slice(&std::fs::read(&lock).expect("read the lock")).expect("lock json");
    assert_eq!(
        document,
        json!({
            "schema_version": 1,
            "exclusions": exclusions,
            "entries": [],
        })
    );

    let result = fixture.check(&trust, &lock);
    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(0), "{stderr}");
    assert!(
        stdout.starts_with("plugin lock-check ok: 0 entries"),
        "{stdout}"
    );
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn an_empty_lock_must_exclude_every_runtime_package_of_the_index() {
    let fixture = Fixture::new();
    let tree = fixture.tree("tree", &[&MUSE, &AURORA]);
    let trust = fixture.trust("trust", &tree);
    // One reviewed exclusion plus an entries list emptied by hand: the lock
    // says "core only" while the index still publishes muse, and a proof of
    // nothing would be recorded as the proof of the official set.
    let exclusion = json!({
        "action": "exclude",
        "package_id": "pohunek.runtime.aurora",
        "reason": "owner-approved drop while the plugin catches up with the core fix",
    });
    fixture.write_exclusions(std::slice::from_ref(&exclusion));
    let lock = fixture.path("official-plugins.lock.json");
    std::fs::write(
        &lock,
        serde_json::to_vec_pretty(&json!({
            "schema_version": 1,
            "exclusions": [exclusion],
            "entries": [],
        }))
        .expect("lock json"),
    )
    .expect("write lock");

    let result = fixture.check(&trust, &lock);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(
            "the official plugin lock lists no entry, but the official index publishes `pohunek.runtime.muse` `0.2.0`"
        ),
        "{stderr}"
    );
}

#[test]
fn the_committed_snapshot_records_a_source_and_a_digest_for_every_entry() {
    let path = pohunek_test_support::workspace_root().join("packaging/official-plugins.lock.json");
    let document: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read the committed lock"))
            .expect("the committed lock is JSON");
    assert_eq!(document["schema_version"], json!(1), "{document}");
    let entries = document["entries"].as_array().expect("entries");
    let mut previous: Option<&str> = None;
    for entry in entries {
        let package_id = entry["package_id"].as_str().expect("package id");
        if let Some(before) = previous {
            assert!(before < package_id, "the lock is sorted by package id");
        }
        previous = Some(package_id);
        let repo = entry["repo"].as_str().expect("repo");
        assert_eq!(repo.split('/').count(), 2, "{repo} is `owner/name`");
        assert!(
            entry["repo_id"].as_u64().is_some_and(|id| id > 0),
            "{entry}"
        );
        let version = entry["version"].as_str().expect("version");
        assert_eq!(entry["tag"], json!(format!("v{version}")), "{entry}");
        assert!(
            entry["runtime_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty()),
            "{entry}"
        );
        let sha256 = entry["sha256"].as_str().expect("digest");
        assert!(
            sha256
                .strip_prefix("sha256:")
                .is_some_and(|hex| hex.len() == 64),
            "{entry}"
        );
        let platforms = entry["platforms"].as_array().expect("platforms");
        assert!(!platforms.is_empty(), "{entry}");
        assert!(
            entry["index_sequence"]
                .as_u64()
                .is_some_and(|value| value > 0),
            "{entry}"
        );
    }
}
