//! Wire shape of `session.claim_ownership`.
//!
//! The method promotes an already redeemed attach stream to the session owner,
//! so its params name only that stream and its result reports the role only:
//! an unknown stream and a refused claim answer the same `{"is_owner": false}`,
//! which is what a caller guessing stream ids must not be able to tell apart.

// Rust guideline compliant 2026-12-14

use protocol::{SessionClaimOwnershipParams, SessionClaimOwnershipResult};
use serde_json::json;

/// Round-trips `value` through the newline-delimited wire form.
fn line_roundtrip<T>(value: &T) -> T
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    let line = serde_json::to_string(value).expect("serialize");
    assert!(
        !line.contains('\n'),
        "wire form must be a single line (newline-delimited framing): {line}"
    );
    serde_json::from_str(&line).expect("deserialize")
}

#[test]
fn session_claim_ownership_params_json_shape_roundtrips() {
    let params = SessionClaimOwnershipParams {
        stream_id: "stream-1".to_owned(),
    };

    let value = serde_json::to_value(&params).expect("serialize claim ownership params");
    assert_eq!(value, json!({ "stream_id": "stream-1" }));

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
}

#[test]
fn session_claim_ownership_result_json_shape_roundtrips() {
    let result = SessionClaimOwnershipResult { is_owner: true };

    let value = serde_json::to_value(&result).expect("serialize claim ownership result");
    assert_eq!(value, json!({ "is_owner": true }));

    let back = line_roundtrip(&result);
    assert_eq!(back, result);

    let refused = SessionClaimOwnershipResult { is_owner: false };
    let value = serde_json::to_value(&refused).expect("serialize refused claim result");
    assert_eq!(value, json!({ "is_owner": false }));

    let back = line_roundtrip(&refused);
    assert_eq!(back, refused);
}
