//! Tolerant decoding of a listing cause a newer daemon may add (#2863).
//!
//! `AssistantListing` is untagged, so a future
//! `AssistantListingUnavailable` string inside it is the case tolerant
//! decoding exists for: plain serde keeps rejecting it, while the
//! tolerant path maps it to the hidden `Unknown` cause.

// Rust guideline compliant 2026-12-12

use protocol::{AssistantListing, AssistantListingUnavailable, AssistantMaterializeResult};

#[test]
fn tolerant_decode_maps_an_unknown_future_listing_cause_to_unknown() {
    let future = serde_json::json!({
        "bundle_path": "/b", "snapshot_path": "/s", "version": "0.46.0",
        "content_hash": "sha256:x", "concepts": [],
        "listed": { "unavailable": "a_cause_from_a_newer_daemon" }
    });
    serde_json::from_value::<AssistantMaterializeResult>(future.clone())
        .expect_err("plain decoding rejects an unknown listing cause");
    let decoded: AssistantMaterializeResult =
        protocol::tolerant::from_value(future).expect("tolerant decode");
    assert_eq!(
        decoded.listed,
        Some(AssistantListing::Unavailable {
            unavailable: AssistantListingUnavailable::Unknown,
        })
    );
}
