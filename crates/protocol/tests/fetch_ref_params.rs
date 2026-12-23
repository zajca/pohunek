//! The wire form of `session.new` with `fetch_ref`.

use std::{collections::BTreeMap, path::PathBuf};

use protocol::SessionNewParams;
use serde_json::json;

#[test]
fn session_new_params_roundtrips_with_fetch_ref() {
    let params = SessionNewParams {
        client_request_id: None,
        agent: "claude".to_owned(),
        name: None,
        cwd: None,
        cols: 80,
        rows: 24,
        project: None,
        repo: Some(PathBuf::from("/workspace/project")),
        branch: Some("feature/pr-42".to_owned()),
        base_branch: None,
        input: None,
        extended_input_ready_wait: None,
        branch_source: None,
        on_diverged: None,
        input_ack_timeout_ms: None,
        metadata: BTreeMap::new(),
        secret_env: protocol::SessionSecretEnv::default(),
        context_package_digest: None,
        fetch_ref: Some(protocol::FetchRefRequest {
            source_ref: "refs/pull/42/head".to_owned(),
            commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        }),
        agent_options: std::collections::BTreeMap::new(),
        skip_repo_hooks: false,
        sandbox: false,
    };

    let value = serde_json::to_value(&params).expect("serialize params");
    assert_eq!(
        value,
        json!({
            "agent": "claude",
            "cols": 80,
            "rows": 24,
            "repo": "/workspace/project",
            "branch": "feature/pr-42",
            "fetch_ref": {
                "source_ref": "refs/pull/42/head",
                "commit": "0123456789abcdef0123456789abcdef01234567"
            }
        })
    );

    let back = serde_json::from_value::<SessionNewParams>(value).expect("parse");
    assert_eq!(back, params);
}
