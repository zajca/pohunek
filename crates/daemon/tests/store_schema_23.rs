//! Schema-22 store migration through the public daemon store boundary, and the
//! loss stamp of a lost runtime in the current schema.
//!
//! The schema-22 fixture is a store in the shape a v0.46.1 daemon writes: a
//! lost session whose runtime records neither a detection time nor a loss
//! group. The migration leaves it unchanged, so it loads without a stamp and a
//! rewrite never invents one. A runtime that carries a stamp loads with it and
//! keeps it through a rewrite.

// Rust guideline compliant 2026-06-26

use pohunek_daemon::store::{SchemaMigration, Store, STORE_SCHEMA_VERSION};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;

const LOST_SCHEMA_22: &str =
    include_str!("../../daemon-store/src/fixtures/schema-22/lost-session.jsonl");
const STAMPED_LOSS: &str = "2026-12-10T11:16:00Z";
const STAMPED_GROUP: &str = "lg-01JFIXTUREFIXTUREFIXTURE00";

fn fixture_store(root: &std::path::Path, contents: &str) -> Store {
    let path = root.join("metadata.jsonl");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .expect("create owner-private store")
        .write_all(contents.as_bytes())
        .expect("write frozen store");
    Store::new(path)
}

#[test]
fn a_loss_recorded_before_loss_groups_loads_without_a_stamp_and_keeps_none() {
    let root = pohunek_test_support::tempdir().expect("private fixture root");
    let store = fixture_store(root.path(), LOST_SCHEMA_22);

    let migrated = store.migrate_to_current().expect("migrate previous schema");
    let SchemaMigration::Migrated {
        from,
        to,
        records,
        backup,
    } = migrated
    else {
        panic!("schema-22 store must migrate");
    };
    assert_eq!((from, to, records), (22, STORE_SCHEMA_VERSION, 1));
    assert_eq!(
        std::fs::read_to_string(backup).expect("read backup"),
        LOST_SCHEMA_22
    );

    let mut session = store
        .load_sessions()
        .expect("load migrated sessions")
        .remove(0);
    let runtime = session.info.runtime.clone().expect("the lost runtime");
    assert_eq!(runtime.loss_detected_at, None);
    assert_eq!(runtime.loss_group, None);
    "2026-12-10T00:00:00Z".clone_into(&mut session.info.updated_at);
    store.record_session(&session).expect("rewrite the record");
    let rewritten = std::fs::read_to_string(root.path().join("metadata.jsonl"))
        .expect("read the migrated store");
    assert!(
        !rewritten.contains("loss_group") && !rewritten.contains("loss_detected_at"),
        "a rewrite never invents a loss time or group"
    );
}

#[test]
fn a_recorded_loss_stamp_loads_and_survives_a_rewrite() {
    let root = pohunek_test_support::tempdir().expect("private fixture root");
    let mut record: serde_json::Value =
        serde_json::from_str(LOST_SCHEMA_22.trim()).expect("the fixture is one JSON line");
    record["schema_version"] = STORE_SCHEMA_VERSION.into();
    record["info"]["runtime"]["loss_detected_at"] = STAMPED_LOSS.into();
    record["info"]["runtime"]["loss_group"] = STAMPED_GROUP.into();
    let store = fixture_store(
        root.path(),
        &format!("{}\n", serde_json::to_string(&record).expect("encode")),
    );

    let mut session = store.load_sessions().expect("load the session").remove(0);
    let runtime = session.info.runtime.clone().expect("the lost runtime");
    assert_eq!(runtime.loss_detected_at.as_deref(), Some(STAMPED_LOSS));
    assert_eq!(runtime.loss_group.as_deref(), Some(STAMPED_GROUP));
    "2026-12-10T00:00:00Z".clone_into(&mut session.info.updated_at);
    store.record_session(&session).expect("rewrite the record");

    let reloaded = store.load_sessions().expect("reload the session").remove(0);
    let runtime = reloaded.info.runtime.expect("the lost runtime");
    assert_eq!(runtime.loss_detected_at.as_deref(), Some(STAMPED_LOSS));
    assert_eq!(runtime.loss_group.as_deref(), Some(STAMPED_GROUP));
}
