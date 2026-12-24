//! Every daemon module whose scenarios boot a machine is selected by the lane
//! that has machines, and by the group that boots them one at a time. A module
//! that is not passes as skipped everywhere.

// Rust guideline compliant 2026-12-23

use std::fs;

/// The files that list the modules, each as `sandbox_(<name>|<name>)`.
const LISTS: [(&str, usize); 2] = [(".github/workflows/ci.yml", 1), (".config/nextest.toml", 2)];

#[test]
fn every_module_that_boots_a_machine_is_in_the_sandbox_lane() {
    let root = pohunek_test_support::workspace_root();
    let mut needing = Vec::new();
    for entry in fs::read_dir(root.join("crates/daemon/tests")).expect("read the daemon tests") {
        let path = entry.expect("an entry").path();
        let Some(name) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("sandbox_"))
            .and_then(|name| name.strip_suffix(".rs"))
        else {
            continue;
        };
        let text = fs::read_to_string(&path).expect("read a test module");
        let boots = text.contains("machine_files()") || text.contains("POHUNEK_SANDBOX_");
        let runs = text.contains("#[test]") || text.contains("#[tokio::test");
        if boots && runs {
            needing.push(name.to_owned());
        }
    }
    assert!(needing.len() > 1, "no module boots a machine: {needing:?}");
    for (file, lists) in LISTS {
        let text = fs::read_to_string(root.join(file)).expect("read a list");
        let listed: Vec<&str> = text
            .split("sandbox_(")
            .skip(1)
            .filter_map(|rest| rest.split_once(')').map(|(names, _)| names))
            .collect();
        assert_eq!(listed.len(), lists, "{file}: {listed:?}");
        for names in listed {
            for module in &needing {
                assert!(
                    names.split('|').any(|name| name == module),
                    "{file} does not select sandbox_{module}"
                );
            }
        }
    }
}
