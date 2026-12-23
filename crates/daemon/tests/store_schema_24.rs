//! Schema-24 store migration through the public daemon store boundary.
//!
//! A schema-24 project record holds no repository hook permission, so the
//! migrated project is marked for the takeover of the scripts it uses, and a
//! rewrite keeps a recorded permission.

// Rust guideline compliant 2026-06-26

use pohunek_daemon::store::{SchemaMigration, Store, STORE_SCHEMA_VERSION};
use protocol::{RepoHookKind, RepoHookScript};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

const SCHEMA_24: &str = concat!(
    r#"{"added_at":"2026-01-01T00:00:00Z","git_common_dir":"/repo/.git","is_bare":false,"#,
    r#""kind":"project","last_used_at":"2026-01-01T00:00:01Z","repo_root":"/repo","#,
    r#""schema_version":24,"source":"manual"}"#,
    "\n",
);

#[test]
fn a_project_of_the_previous_schema_is_marked_for_takeover() {
    let root = pohunek_test_support::tempdir().expect("private fixture root");
    let path = root.path().join("metadata.jsonl");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .expect("create owner-private store")
        .write_all(SCHEMA_24.as_bytes())
        .expect("write frozen store");
    let store = Store::new(path.clone());

    let migrated = store.migrate_to_current().expect("migrate previous schema");
    let SchemaMigration::Migrated {
        from,
        to,
        records,
        backup,
    } = migrated
    else {
        panic!("schema-24 store must migrate");
    };
    assert_eq!((from, to, records), (24, STORE_SCHEMA_VERSION, 1));
    assert_eq!(
        std::fs::read_to_string(backup).expect("read backup"),
        SCHEMA_24
    );
    let project = store.load_projects().expect("load projects").remove(0);
    assert!(project.allowed_hooks.is_empty());
    assert!(project.declined_hooks.is_empty());
    assert!(project.hooks_takeover);

    let allowed = RepoHookScript {
        event: RepoHookKind::PostCreate,
        sha256: "a".repeat(64),
    };
    store
        .mutate_project(Path::new("/repo/.git"), |current| {
            current.map(|mut record| {
                record.allowed_hooks.push(allowed.clone());
                record
            })
        })
        .expect("record a permission");
    let reread = Store::new(path)
        .load_projects()
        .expect("reload projects")
        .remove(0);
    assert_eq!(reread.allowed_hooks, [allowed]);
}
