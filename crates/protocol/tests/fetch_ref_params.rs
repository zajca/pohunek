//! The wire form of `session.new` with `fetch_ref`.

use std::path::PathBuf;

use protocol::SessionNewParams;
use serde_json::json;

#[test]
fn session_new_params_roundtrips_with_fetch_ref() {
    let params = SessionNewParams {
        agent: "claude".to_owned(),
        cols: 80,
        rows: 24,
        repo: Some(PathBuf::from("/workspace/project")),
        branch: Some("feature/pr-42".to_owned()),
        fetch_ref: Some(protocol::FetchRefRequest {
            source_ref: "refs/pull/42/head".to_owned(),
            commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        }),
        ..Default::default()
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
