//! The published-shape bundle guard (#2835).
//!
//! `fixtures/published-assistant-bundle/` holds files copied verbatim from
//! the real published assistant bundle `docs/knowledge` at tag `v0.46.1`
//! — the tree the uncapped admitted assistant (0.46) entry was built
//! from: one file per concept type (`PromptTemplate`, `SourceMap`,
//! `SafetyPolicy`, `Concept`, `Guide`, `Runbook`), all five intents, and
//! every frontmatter field the published files use (`type`, `id`,
//! `title`, `description`, `source_kind`, `intents`, `since`). The test
//! reads the fixture with the current reader — `bundle_index` and
//! `read_prompt_contract`, the two readers the daemon applies to an
//! installed assistant bundle — so a reader change that breaks an
//! already-published bundle goes red here instead of silently stranding
//! installed hosts. It is the detector the release skill names for the
//! descriptor/bundle-schema case (step 9).
#![cfg(unix)]

use knowledge::{bundle_index, read_prompt_contract, Intent};
use pohunek_test_support::manifest_dir;
use std::collections::HashSet;

/// The frozen fixture's concept ids: one per published concept type.
const EXPECTED_IDS: [&str; 6] = [
    "assistant/source-map",
    "assistant/system",
    "concept/runtime-catalog",
    "guide/runtime-packages",
    "runbook/update-after-release",
    "safety/repo-pohunek",
];

#[test]
fn published_assistant_bundle_reads_with_the_current_reader() {
    let root = manifest_dir().join("tests/fixtures/published-assistant-bundle");
    let concepts = bundle_index(&root).expect("the frozen published bundle indexes");
    let ids: Vec<&str> = concepts.iter().map(|concept| concept.id.as_str()).collect();
    assert_eq!(
        ids, EXPECTED_IDS,
        "the frozen bundle keeps its published set"
    );

    // Every published intent is exercised by at least one frozen file.
    let intents: HashSet<Intent> = concepts
        .iter()
        .flat_map(|concept| concept.intents.clone().unwrap_or_default())
        .collect();
    for intent in [
        Intent::Setup,
        Intent::Project,
        Intent::Update,
        Intent::Debug,
        Intent::Help,
    ] {
        assert!(intents.contains(&intent), "intent {intent:?} is covered");
    }

    // The frozen `since` field (only the runbook carries one) parses.
    let runbook = concepts
        .iter()
        .find(|concept| concept.id == "runbook/update-after-release")
        .expect("the runbook is in the frozen bundle");
    assert_eq!(runbook.since.as_deref(), Some("0.3.3"));

    let contract = read_prompt_contract(&root)
        .expect("the frozen published bundle keeps a readable prompt contract");
    assert!(
        contract.contains("## Safety") && contract.contains("## Navigation"),
        "the contract keeps its safety and navigation sections: {contract:?}"
    );
}
