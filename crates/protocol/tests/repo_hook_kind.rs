//! The wire names of hook events, and how each side decodes an unknown one.

// Rust guideline compliant 2026-06-26

use protocol::RepoHookKind;
use serde_json::json;

#[test]
fn an_unknown_hook_event_decodes_only_on_the_client() {
    for kind in RepoHookKind::ALL {
        assert_eq!(
            serde_json::to_value(kind).expect("serialize"),
            kind.as_str()
        );
    }
    let unknown = json!("pre-merge");
    serde_json::from_value::<RepoHookKind>(unknown.clone()).expect_err("a strict decode");
    let decoded: RepoHookKind = protocol::tolerant::from_value(unknown).expect("the client decode");
    assert_eq!(decoded, RepoHookKind::Unknown);
}
