//! Schema-25 store migration through the public daemon store boundary.
//!
//! A schema-25 project record requires no sandbox, and a rewrite keeps a
//! recorded requirement.

// Rust guideline compliant 2026-12-22

use pohunek_daemon::store::{ProjectSandbox, SchemaMigration, Store, STORE_SCHEMA_VERSION};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

const SCHEMA_25: &str = concat!(
    r#"{"added_at":"2026-01-01T00:00:00Z","git_common_dir":"/repo/.git","is_bare":false,"#,
    r#""kind":"project","last_used_at":"2026-01-01T00:00:01Z","repo_root":"/repo","#,
    r#""schema_version":25,"source":"manual"}"#,
    "\n",
);

#[test]
fn a_project_of_the_previous_schema_requires_no_sandbox() {
    let root = pohunek_test_support::tempdir().expect("private fixture root");
    let path = root.path().join("metadata.jsonl");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .expect("create owner-private store")
        .write_all(SCHEMA_25.as_bytes())
        .expect("write frozen store");
    let store = Store::new(path.clone());

    let migrated = store.migrate_to_current().expect("migrate previous schema");
    let SchemaMigration::Migrated { from, to, .. } = migrated else {
        panic!("schema-25 store must migrate");
    };
    assert_eq!((from, to), (25, STORE_SCHEMA_VERSION));
    assert_eq!(
        store.load_projects().expect("load projects")[0].sandbox,
        None
    );

    store
        .mutate_project(Path::new("/repo/.git"), |current| {
            current.map(|mut record| {
                record.sandbox = Some(ProjectSandbox::Required);
                record
            })
        })
        .expect("record the requirement");
    let reloaded = Store::new(path).load_projects().expect("reload");
    assert_eq!(reloaded[0].sandbox, Some(ProjectSandbox::Required));
}
