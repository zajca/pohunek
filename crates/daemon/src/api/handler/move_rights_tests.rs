//! A session cannot widen where sessions move or who may send them.

// Rust guideline compliant 2026-06-26

use std::sync::Arc;

use protocol::{method, Request, SessionId};
use serde_json::json;

use super::{handle_request, DaemonState, HealthInfo};
use crate::procwatch::{HostInspector, ProcessInspector as _};
use crate::session::rights::CallerClass;
use crate::session::{ControlPeer, SessionRegistry, SessionRegistryConfig};

/// State whose caller is classified as a process of one managed session.
fn state_of_a_session(config_dir: &std::path::Path) -> DaemonState {
    let mut state = super::tests::daemon_state(
        HealthInfo::new("test"),
        SessionRegistry::new(SessionRegistryConfig::default()),
    )
    .with_move_config_dir(config_dir.to_path_buf());
    let identity = HostInspector::new()
        .identity(std::process::id())
        .expect("read this process's identity")
        .expect("this process is live");
    state.control_peer = Some(Arc::new(ControlPeer::for_test(identity)));
    state
        .rights_class
        .set(CallerClass::Session(SessionId("s-inside".to_owned())))
        .expect("a fresh state has no class");
    state
}

#[tokio::test]
async fn the_move_allow_list_is_owner_only() {
    let config = pohunek_test_support::tempdir().expect("config dir");
    let state = state_of_a_session(config.path());
    let peer = json!({"host_id": "host-a", "overlay": "netbird", "peer_id": "peer-a"});

    for (name, params) in [
        (
            method::MOVE_ALLOW_TARGET,
            json!({"peer": peer, "projects": ["github.com/acme/app"]}),
        ),
        (method::MOVE_ALLOW_SOURCE, json!({"peer": peer})),
    ] {
        let request = Request::new("r-1", name, params).expect("request");
        let error = handle_request(&request, &state)
            .await
            .into_result()
            .expect_err("a session is refused");
        assert_eq!(error.code, "session_right_denied", "{}", error.msg);
        assert!(error.msg.contains("reason=owner_only"), "{}", error.msg);
    }
    assert!(!config.path().join("move.toml").exists());
}

#[tokio::test]
async fn a_session_may_ask_about_its_own_move_and_no_other() {
    let config = pohunek_test_support::tempdir().expect("config dir");
    let state = state_of_a_session(config.path());
    for name in [method::SESSION_MOVE, method::SESSION_MOVE_CANCEL] {
        let params = |id: &str| {
            if name == method::SESSION_MOVE {
                json!({"session_id": id, "to": "laptop"})
            } else {
                json!({"session_id": id})
            }
        };
        let other = Request::new("r-1", name, params("s-other")).expect("request");
        let error = handle_request(&other, &state)
            .await
            .into_result()
            .expect_err("another session is refused");
        assert_eq!(error.code, "session_right_denied", "{}", error.msg);
        // Its own passes the rule and meets what any caller would.
        let own = Request::new("r-2", name, params("s-inside")).expect("request");
        let error = handle_request(&own, &state)
            .await
            .into_result()
            .expect_err("this daemon has no such session");
        assert_ne!(error.code, "session_right_denied", "{}", error.msg);
    }
}
