//! Schema-26 store migration through the public daemon store boundary.
//!
//! Schema 27 adds session custody and the `move` record kind. A schema-26
//! store holds neither, so every one of its sessions stays owned by this host.

// Rust guideline compliant 2026-12-24

use pohunek_daemon::store::{SchemaMigration, Store, STORE_SCHEMA_VERSION};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;

const SCHEMA_26: &str = include_str!("../../daemon-store/src/fixtures/schema-26/metadata.jsonl");

#[test]
fn a_schema_26_store_migrates_with_every_session_owned_here() {
    let root = pohunek_test_support::tempdir().expect("private fixture root");
    let path = root.path().join("metadata.jsonl");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .expect("create owner-private store")
        .write_all(SCHEMA_26.as_bytes())
        .expect("write frozen store");
    let store = Store::new(path);

    let migrated = store.migrate_to_current().expect("migrate previous schema");
    let SchemaMigration::Migrated {
        from, to, backup, ..
    } = migrated
    else {
        panic!("schema-26 store must migrate");
    };
    assert_eq!((from, to), (26, STORE_SCHEMA_VERSION));
    assert_eq!(
        std::fs::read_to_string(backup).expect("read backup"),
        SCHEMA_26
    );

    let sessions = store.load_sessions().expect("load migrated sessions");
    assert!(!sessions.is_empty(), "the fixture holds sessions");
    assert!(sessions.iter().all(|record| record.custody.is_none()));
    assert!(store.load_moves().expect("load moves").is_empty());
    assert!(store.load_rejected().expect("load rejected").is_empty());
}
