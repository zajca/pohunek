//! The published-shape bundle guard (#2835).
//!
//! `fixtures/published-assistant-bundle/` is a frozen minimal copy of the
//! oldest admitted published assistant bundle shape (core 0.42.0,
//! `CONCEPT_SCHEMA_VERSION` 1). The test reads it with the current reader —
//! `bundle_index` and `read_prompt_contract`, the two readers the daemon
//! applies to an installed assistant bundle — so a reader change that
//! breaks an already-published bundle goes red here instead of silently
//! stranding installed hosts. It is the detector the release skill names
//! for the descriptor/bundle-schema case (step 9).
#![cfg(unix)]

use knowledge::{bundle_index, read_prompt_contract};
use pohunek_test_support::manifest_dir;

#[test]
fn published_assistant_bundle_reads_with_the_current_reader() {
    let root = manifest_dir().join("tests/fixtures/published-assistant-bundle");
    let concepts = bundle_index(&root).expect("the frozen published bundle indexes");
    let ids: Vec<&str> = concepts.iter().map(|concept| concept.id.as_str()).collect();
    assert_eq!(
        ids,
        ["assistant/system", "concept-overview", "guide-setup"],
        "the frozen bundle keeps its published concept set"
    );
    let contract = read_prompt_contract(&root)
        .expect("the frozen published bundle keeps a readable prompt contract");
    assert!(
        contract.contains("## Safety") && contract.contains("## Navigation"),
        "the contract keeps its safety and navigation sections: {contract:?}"
    );
}
