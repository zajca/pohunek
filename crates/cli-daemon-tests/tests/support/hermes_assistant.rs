//! The assistant context package installed through a signed index, shared by
//! the Hermes end-to-end scenarios.
//!
//! The official namespace rule refuses an explicit-digest or linked install of
//! a `pohunek.*` id, so the fixture authorizes the assistant package the way
//! an official package is authorized: a throwaway index signed by the same
//! root the harness trusts.

use std::fs;
use std::path::Path;

use ed25519_dalek::SigningKey;
use package::ArchiveEntry;

use super::assistant_index;
use super::plugin_harness::{path_str, Harness};

/// Installs the assistant context package of `version` through a signed index;
/// with `update` it installs next to the selected version and selects the new
/// one, which `plugin install` plus `plugin select` does for an official
/// package whose version may not be semantic.
pub(crate) async fn install(
    harness: &Harness,
    dir: &Path,
    version: &str,
    update: bool,
    key: &SigningKey,
) {
    let manifest = format!("schema = 1\nid = \"pohunek.context.assistant\"\nversion = \"{version}\"\nruntime_api = 1\nrequires = [\"package-context-v1\"]\n\n[context]\ndir = \"bundle\"\n");
    let context = [
        ArchiveEntry {
            path: "runtime.toml".to_owned(),
            contents: manifest.into_bytes(),
            executable: false,
        },
        ArchiveEntry {
            path: "bundle/index.md".to_owned(),
            contents: b"# Index\n".to_vec(),
            executable: false,
        },
        ArchiveEntry {
            path: "bundle/assistant/system.md".to_owned(),
            contents: b"---\ntype: PromptTemplate\nid: assistant/system\ntitle: Contract\ndescription: Fixture contract.\nsource_kind: manual\nintents: [help]\n---\n\n## Safety\n\n- Never print secrets.\n\n## Navigation\n\n1. Start at the index.\n".to_vec(),
            executable: false,
        },
    ];
    let (context_bytes, context_digest) = super::archive_of(&context);
    let context_archive = dir.join(format!("assistant-context-{version}.tar.zst"));
    fs::write(&context_archive, context_bytes.clone()).expect("write the context archive");
    let archive = assistant_index::Archive {
        bytes: context_bytes,
        digest: context_digest.clone(),
    };
    let keys = assistant_index::Keys::with_root(key.clone());
    let entry = assistant_index::assistant_entry(
        &archive,
        version,
        "https://localhost/assistant.tar.zst".to_owned(),
    );
    let index = dir.join(format!("assistant-index-{version}.json"));
    fs::write(&index, keys.signed(vec![entry])).expect("write the assistant index");
    let arguments = [
        "plugin",
        "install",
        path_str(&context_archive),
        "--index",
        path_str(&index),
        "--yes",
    ];
    let (code, installed) = harness.json(&arguments).await;
    assert_eq!(code, 0, "{installed}");
    if update {
        let digest = context_digest.as_str().to_owned();
        let (code, selected) = harness
            .json(&[
                "plugin",
                "select",
                "pohunek.context.assistant",
                "--digest",
                &digest,
            ])
            .await;
        assert_eq!(code, 0, "{selected}");
    }
}
