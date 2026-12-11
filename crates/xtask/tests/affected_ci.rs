//! Scenarios for `cargo xtask affected ci`, `affected guard` and `affected
//! sparse`, driven through the real binary.
//!
//! Each scenario builds its own Git repository holding a Cargo workspace with
//! the package names the selection rules name, a vendored registry crate, and
//! the non-Rust paths the rules classify. It commits a change on a topic
//! branch and runs the `xtask` binary inside it. The expected selections are
//! written out from the selection rules and the fixture's dependency graph,
//! never computed by the code under test:
//!
//! ```text
//! pohunek-protocol      <- pohunek-client (+ registry crate leftpad)
//!                       <- pohunek-knowledge (dev: pohunek-test-support) <- xtask
//! pohunek-client        <- pohunek-daemon (dev: pohunek-test-support) <- pohunek-cli
//!                                                (+ registry crate rightpad)
//! pohunek-netbird       <- pohunek-relay (dev only) <- pohunek-relay-client
//! ```
//!
//! - a changed member selects itself and every member whose library depends on
//!   it, transitively; a dev-dependency selects its dependent for one hop only;
//! - a lockfile change selects the members that resolve the changed crate;
//! - a change to `pohunek-cli` also selects the daemon test that runs the
//!   `pohunek` binary, with no Cargo edge from the daemon to the CLI;
//! - a path of the runtime-edge map selects the tests it names;
//! - an unmapped path, the CI configuration and the scripts of the CI test
//!   jobs select every test;
//! - prose selects no Rust test and marks the change docs-only, as does an
//!   empty change;
//! - the macOS lane part leaves the knowledge bundle out, which the Linux
//!   selection still closes over, and runs in full on a dependency input;
//! - a failure exits non-zero and writes no selection;
//! - the guard fails on a test read of a path that does not select the reader.
//! - the sparse tree of a package set holds exactly the files whose change
//!   selects one of the packages, every-test paths and the dependency inputs.

// Rust guideline compliant 2026-10-16

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Output;

use pohunek_test_support::env::TestEnv;
use serde_json::Value;

/// Registry crates of the fixture and the member that depends on each.
const VENDORED: [(&str, &str); 2] = [("leftpad", "pohunek-client"), ("rightpad", "pohunek-cli")];

/// Versions of each registry crate that the vendored directory source holds.
const VENDORED_VERSIONS: [&str; 2] = ["1.0.0", "1.0.1"];

/// Package checksum of every vendored crate; a directory source compares it
/// with the lockfile only, so any 64 hex digits serve.
const VENDORED_CHECKSUM: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// `(directory, package, dependencies, dev-dependencies)` of the fixture's members.
const MEMBERS: &[(&str, &str, &[&str], &[&str])] = &[
    ("crates/protocol", "pohunek-protocol", &[], &[]),
    ("crates/test-support", "pohunek-test-support", &[], &[]),
    ("crates/netbird", "pohunek-netbird", &[], &[]),
    (
        "crates/client",
        "pohunek-client",
        &["pohunek-protocol"],
        &[],
    ),
    (
        "crates/knowledge",
        "pohunek-knowledge",
        &["pohunek-protocol"],
        &["pohunek-test-support"],
    ),
    (
        "crates/daemon",
        "pohunek-daemon",
        &["pohunek-client"],
        &["pohunek-test-support"],
    ),
    ("crates/session-worker", "pohunek-session-worker", &[], &[]),
    ("crates/cli", "pohunek-cli", &["pohunek-daemon"], &[]),
    (
        "crates/cli-daemon-tests",
        "pohunek-cli-daemon-tests",
        &[],
        &["pohunek-cli", "pohunek-daemon"],
    ),
    ("crates/plugin-kit", "pohunek-plugin-kit", &[], &[]),
    ("crates/xtask", "xtask", &["pohunek-knowledge"], &[]),
    ("crates/relay", "pohunek-relay", &[], &["pohunek-netbird"]),
    (
        "crates/relay-client",
        "pohunek-relay-client",
        &["pohunek-relay"],
        &[],
    ),
];

/// Non-Rust files of the fixture's base commit.
const OTHER_FILES: &[(&str, &str)] = &[
    ("README.md", "# fixture\n"),
    ("docs/guide.md", "guide\n"),
    ("docs/public-api.md", "| code |\n"),
    (".github/workflows/ci.yml", "name: CI\n"),
    ("scripts/test-partitions", "#!/bin/sh\n"),
    ("scripts/gate-receipt", "#!/usr/bin/env python3\n"),
    ("compat/codex/subagent-hooks.json", "{}\n"),
    (
        ".cargo/config.toml",
        "[source.crates-io]\nreplace-with = \"vendored\"\n\n[source.vendored]\ndirectory = \"vendor\"\n",
    ),
];

/// Fixture repository on branch `topic`, forked from a `main` with the workspace.
struct Repo {
    env: TestEnv,
}

impl Repo {
    fn new() -> Self {
        let repo = Self {
            env: TestEnv::new().expect("hermetic test environment"),
        };
        repo.git(&["init", "--quiet", "--initial-branch=main"]);
        repo.git(&["config", "user.email", "test@example.invalid"]);
        repo.git(&["config", "user.name", "test"]);
        repo.write(
            "Cargo.toml",
            "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n\n\
             [workspace.dependencies]\nleftpad = \"1\"\nrightpad = \"1\"\n",
        );
        let toolchain = std::fs::read_to_string(
            pohunek_test_support::workspace_root().join("rust-toolchain.toml"),
        )
        .expect("read the repository's toolchain pin");
        repo.write("rust-toolchain.toml", &toolchain);
        for (dir, name, deps, dev) in MEMBERS {
            repo.write(&format!("{dir}/Cargo.toml"), &manifest(name, deps, dev));
            repo.write(&format!("{dir}/src/lib.rs"), "pub fn f() {}\n");
        }
        repo.write("crates/cli/src/bin/pohunek.rs", "fn main() {}\n");
        repo.write("crates/daemon/src/bin/pohunekd.rs", "fn main() {}\n");
        repo.write(
            "crates/session-worker/src/bin/pohunek-sessiond.rs",
            "fn main() {}\n",
        );
        repo.write(
            "crates/plugin-kit/src/bin/pohunek-plugin-kit.rs",
            "fn main() {}\n",
        );
        for (krate, _) in VENDORED {
            for version in VENDORED_VERSIONS {
                let dir = format!("vendor/{krate}-{version}");
                repo.write(
                    &format!("{dir}/Cargo.toml"),
                    &format!(
                        "[package]\nname = \"{krate}\"\nversion = \"{version}\"\nedition = \"2021\"\n"
                    ),
                );
                repo.write(&format!("{dir}/src/lib.rs"), "pub fn pad() {}\n");
                repo.write(
                    &format!("{dir}/.cargo-checksum.json"),
                    &format!("{{\"files\":{{}},\"package\":\"{VENDORED_CHECKSUM}\"}}"),
                );
            }
        }
        for (path, content) in OTHER_FILES {
            repo.write(path, content);
        }
        repo.cargo(&["generate-lockfile", "--offline"]);
        repo.commit("base");
        repo.git(&["checkout", "--quiet", "-b", "topic"]);
        repo
    }

    fn dir(&self) -> &Path {
        self.env.cwd()
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.dir().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
        std::fs::write(path, content).expect("write file");
    }

    /// Writes `tests/<file>.rs` of `package` as a module of the package's one
    /// `all` test target, the layout every crate of the workspace uses.
    fn test_module(&self, package: &str, file: &str, content: &str) {
        self.write(&format!("{package}/tests/{file}.rs"), content);
        let target = format!("{package}/tests/all.rs");
        let mut text = std::fs::read_to_string(self.dir().join(&target)).unwrap_or_default();
        let _ = write!(text, "#[path = \"{file}.rs\"]\nmod {file};\n");
        self.write(&target, &text);
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.dir().join(path)).expect("read file")
    }

    /// Commits a lockfile that resolves registry crate `krate` to 1.0.0
    /// instead of 1.0.1, with no manifest change.
    fn downgrade(&self, krate: &str) {
        let lock = self.read("Cargo.lock");
        let resolved = format!("name = \"{krate}\"\nversion = \"1.0.1\"");
        assert!(lock.contains(&resolved), "{lock}");
        self.write(
            "Cargo.lock",
            &lock.replace(
                &resolved,
                &format!("name = \"{krate}\"\nversion = \"1.0.0\""),
            ),
        );
        self.commit(&format!("downgrade {krate}"));
    }

    /// Appends a line to `path` (creating it), so every call is a change.
    fn touch(&self, path: &str) {
        let full = self.dir().join(path);
        let mut content = std::fs::read_to_string(&full).unwrap_or_default();
        content.push_str("// changed\n");
        self.write(path, &content);
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "-m", message]);
    }

    /// Commits a change to each of `paths` on the topic branch.
    fn change(&self, paths: &[&str]) {
        for path in paths {
            self.touch(path);
        }
        self.commit("change");
    }

    /// Runs git with system and global configuration disabled, so the
    /// developer's identity, hooks and signing settings never apply.
    fn git(&self, args: &[&str]) {
        let output = self
            .env
            .git_command()
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn cargo(&self, args: &[&str]) {
        let output = toolchain(self.env.command("cargo"))
            .args(args)
            .output()
            .expect("run cargo");
        assert!(
            output.status.success(),
            "cargo {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Runs the real `xtask affected <args>` in the repository.
    fn xtask(&self, args: &[&str]) -> Output {
        toolchain(self.env.command(pohunek_test_support::bin_exe("xtask")))
            .arg("affected")
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("run xtask")
    }

    fn out_dir(&self) -> PathBuf {
        self.env.root().join("selection")
    }

    /// Runs `affected ci --base main` and returns `selection.json`.
    fn select(&self) -> Value {
        let out = self.out_dir();
        let output = self.xtask(&[
            "ci",
            "--base",
            "main",
            "--out",
            out.to_str().expect("utf-8"),
        ]);
        assert!(
            output.status.success(),
            "xtask affected ci failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = std::fs::read_to_string(out.join("selection.json")).expect("selection.json");
        serde_json::from_str(&text).expect("selection JSON")
    }
}

/// `command` with the toolchain of the test process: the rustup home and the
/// selected toolchain pass through the scrubbed environment; the Cargo home is
/// the environment's own, so the fixture never touches the developer's registry.
fn toolchain(mut command: std::process::Command) -> std::process::Command {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let rustup = std::env::var_os("RUSTUP_HOME")
        .or_else(|| home.map(|home| home.join(".rustup").into_os_string()));
    if let Some(rustup) = rustup {
        command.env("RUSTUP_HOME", rustup);
    }
    if let Some(selected) = std::env::var_os("RUSTUP_TOOLCHAIN") {
        command.env("RUSTUP_TOOLCHAIN", selected);
    }
    command
}

/// The manifest of member `name` with path dependencies on the named members.
fn manifest(name: &str, deps: &[&str], dev: &[&str]) -> String {
    let dir_of = |dep: &str| {
        MEMBERS
            .iter()
            .find(|(_, member, ..)| *member == dep)
            .map(|(dir, ..)| dir.trim_start_matches("crates/"))
            .expect("dependency is a member")
    };
    let mut text = format!(
        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n"
    );
    for (krate, consumer) in VENDORED {
        if name == consumer {
            let _ = writeln!(text, "{krate} = {{ workspace = true }}");
        }
    }
    for dep in deps {
        let _ = writeln!(text, "{dep} = {{ path = \"../{}\" }}", dir_of(dep));
    }
    text.push_str("\n[dev-dependencies]\n");
    for dep in dev {
        let _ = writeln!(text, "{dep} = {{ path = \"../{}\" }}", dir_of(dep));
    }
    text
}

/// Tests of xtask that scan every crate, which any change below `crates/` selects.
const XTASK_SCANNERS: &str = "test(/^hermetic_scan::/)";

/// The selected packages of `selection` as `(name, tests)`, sorted, without
/// the xtask scanners that every crate change selects.
fn packages(selection: &Value) -> Vec<(String, String)> {
    all_packages(selection)
        .into_iter()
        .filter(|(name, tests)| !(name == "xtask" && tests.contains(XTASK_SCANNERS)))
        .collect()
}

/// Whether `selection` runs the xtask scanners of every crate.
fn scans_crates(selection: &Value) -> bool {
    all_packages(selection)
        .iter()
        .any(|(name, tests)| name == "xtask" && (tests == "all" || tests.contains(XTASK_SCANNERS)))
}

/// The selected packages of `selection` as `(name, tests)`, sorted.
fn all_packages(selection: &Value) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = selection["packages"]
        .as_array()
        .expect("packages array")
        .iter()
        .map(|package| {
            (
                package["name"].as_str().expect("name").to_owned(),
                package["tests"].as_str().expect("tests").to_owned(),
            )
        })
        .collect();
    found.sort();
    found
}

fn whole(names: &[&str]) -> Vec<(String, String)> {
    let mut expected: Vec<(String, String)> = names
        .iter()
        .map(|name| ((*name).to_owned(), "all".to_owned()))
        .collect();
    expected.sort();
    expected
}

/// Reasons recorded for package `name`.
fn reasons(selection: &Value, name: &str) -> Vec<String> {
    selection["packages"]
        .as_array()
        .expect("packages array")
        .iter()
        .find(|package| package["name"] == name)
        .unwrap_or_else(|| panic!("{name} is selected"))["reasons"]
        .as_array()
        .expect("reasons")
        .iter()
        .map(|reason| reason.as_str().expect("reason").to_owned())
        .collect()
}

fn assert_full(selection: &Value, cause: &str) {
    assert_eq!(selection["mode"], "full", "{selection:#}");
    assert!(selection["filterset"].is_null(), "{selection:#}");
    let causes = selection["full_causes"].to_string();
    assert!(causes.contains(cause), "cause {cause:?} in {causes}");
}

#[test]
fn a_change_to_a_crate_without_dependents_selects_only_that_crate() {
    let repo = Repo::new();
    repo.change(&["crates/relay-client/src/lib.rs"]);
    let selection = repo.select();
    assert_eq!(selection["mode"], "packages");
    assert_eq!(packages(&selection), whole(&["pohunek-relay-client"]));
    assert!(scans_crates(&selection), "{selection:#}");
    let filterset = selection["filterset"].as_str().expect("filterset");
    assert!(
        filterset.starts_with("package(=pohunek-relay-client) | (package(=xtask) and (("),
        "{filterset}"
    );
    assert_eq!(selection["docs_only"], false);
    let outputs = std::fs::read_to_string(repo.out_dir().join("outputs.env")).expect("outputs");
    assert_eq!(
        outputs,
        format!(
            "mode=packages\ndocs_only=false\nscript_tests=false\nsdk_gates=false\n\
             filterset={filterset}\n"
        )
    );
    let summary = std::fs::read_to_string(repo.out_dir().join("summary.md")).expect("summary");
    assert!(
        summary.contains(
            "| pohunek-relay-client | all | crates/relay-client/src/lib.rs (package directory) |"
        ),
        "{summary}"
    );
}

#[test]
fn a_library_change_selects_its_reverse_dependencies_transitively() {
    let repo = Repo::new();
    repo.change(&["crates/protocol/src/lib.rs"]);
    let selection = repo.select();
    let mut expected = whole(&[
        "pohunek-protocol",
        "pohunek-client",
        "pohunek-knowledge",
        "pohunek-daemon",
        "pohunek-cli",
        "pohunek-cli-daemon-tests",
        "xtask",
    ]);
    // Rebuilding `pohunek` also selects the kit test that runs the CLI
    // binary (the BINARY_USES edge).
    expected.push(("pohunek-plugin-kit".to_owned(), "test(/^kit::/)".to_owned()));
    expected.sort();
    assert_eq!(packages(&selection), expected);
    assert_eq!(
        reasons(&selection, "pohunek-cli"),
        ["depends on pohunek-daemon"]
    );
}

#[test]
fn a_dev_dependency_selects_its_dependent_for_one_hop_only() {
    let repo = Repo::new();
    repo.change(&["crates/netbird/src/lib.rs"]);
    let selection = repo.select();
    // pohunek-relay-client depends on pohunek-relay's library, which a
    // dev-dependency never enters.
    assert_eq!(
        packages(&selection),
        whole(&["pohunek-netbird", "pohunek-relay"])
    );
    assert_eq!(
        reasons(&selection, "pohunek-relay"),
        ["dev-depends on pohunek-netbird"]
    );
}

#[test]
fn a_dependency_only_lockfile_change_selects_the_members_resolving_the_crate() {
    let repo = Repo::new();
    repo.downgrade("leftpad");
    let selection = repo.select();
    assert_eq!(selection["mode"], "packages", "{selection:#}");
    let mut expected = whole(&[
        "pohunek-client",
        "pohunek-daemon",
        "pohunek-cli",
        "pohunek-cli-daemon-tests",
    ]);
    expected.push((
        "xtask".to_owned(),
        "test(/^dependency_policy::/)".to_owned(),
    ));
    // Rebuilding `pohunek` also selects the kit test that runs the CLI
    // binary (the BINARY_USES edge).
    expected.push(("pohunek-plugin-kit".to_owned(), "test(/^kit::/)".to_owned()));
    expected.sort();
    assert_eq!(packages(&selection), expected);
    let client = reasons(&selection, "pohunek-client").join("; ");
    assert!(client.contains("leftpad@1.0.0"), "{client}");
}

#[test]
fn a_lockfile_change_rebuilding_the_cli_selects_the_daemon_test_that_runs_it() {
    let repo = Repo::new();
    repo.downgrade("rightpad");
    let selection = repo.select();
    assert_eq!(selection["mode"], "packages", "{selection:#}");
    let mut expected = whole(&["pohunek-cli", "pohunek-cli-daemon-tests"]);
    expected.push((
        "pohunek-daemon".to_owned(),
        "test(/^supervised_lifecycle::/)".to_owned(),
    ));
    // Rebuilding `pohunek` also selects the kit test that runs the CLI
    // binary (the BINARY_USES edge).
    expected.push(("pohunek-plugin-kit".to_owned(), "test(/^kit::/)".to_owned()));
    expected.push((
        "xtask".to_owned(),
        "test(/^dependency_policy::/)".to_owned(),
    ));
    expected.sort();
    assert_eq!(packages(&selection), expected);
    assert!(
        reasons(&selection, "pohunek-daemon")
            .iter()
            .any(|reason| reason.starts_with("the `pohunek` binary of pohunek-cli")),
        "{selection:#}"
    );
}

#[test]
fn a_root_dependency_entry_change_selects_its_inheritors_without_a_resolve_difference() {
    let repo = Repo::new();
    let manifest = repo.read("Cargo.toml");
    // `leftpad` has no default features, so the resolve does not change.
    repo.write(
        "Cargo.toml",
        &manifest.replace(
            "leftpad = \"1\"",
            "leftpad = { version = \"1\", default-features = false }",
        ),
    );
    repo.commit("leftpad without default features");
    let selection = repo.select();
    assert_eq!(selection["mode"], "packages", "{selection:#}");
    let selected = packages(&selection);
    for name in ["pohunek-client", "pohunek-daemon", "pohunek-cli"] {
        assert!(
            selected.contains(&(name.to_owned(), "all".to_owned())),
            "{name}: {selection:#}"
        );
    }
    assert!(
        !selected.iter().any(|(name, _)| name == "pohunek-relay"),
        "{selection:#}"
    );
    assert_eq!(
        reasons(&selection, "pohunek-client"),
        ["dependency diff: root [workspace.dependencies] entry `leftpad` changed"]
    );
}

/// Writes vendored registry crate `name` at `version` with `manifest_rest`
/// after its `[package]` table.
fn vendor(repo: &Repo, name: &str, version: &str, manifest_rest: &str) {
    let dir = format!("vendor/{name}-{version}");
    repo.write(
        &format!("{dir}/Cargo.toml"),
        &format!(
            "[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n\n{manifest_rest}"
        ),
    );
    repo.write(&format!("{dir}/src/lib.rs"), "pub fn f() {}\n");
    repo.write(
        &format!("{dir}/.cargo-checksum.json"),
        &format!("{{\"files\":{{}},\"package\":\"{VENDORED_CHECKSUM}\"}}"),
    );
}

#[test]
fn a_feature_change_of_one_build_hidden_by_the_merged_resolve_selects_its_consumers() {
    let repo = Repo::new();
    // `bar` 1.0.1 enables feature `f` of `foo`. pohunek-test-support builds
    // `foo` with `f` for the target, so the resolve, which merges host and
    // target features, lists `foo` with `f` before and after. Only the host
    // build of `foo`, a build-dependency of pohunek-netbird, gains `f` when the
    // lockfile moves `bar` (a build-dependency of pohunek-relay-client) to 1.0.1.
    repo.git(&["checkout", "--quiet", "main"]);
    vendor(&repo, "foo", "1.0.0", "[features]\nf = []\n");
    vendor(&repo, "bar", "1.0.0", "[dependencies]\nfoo = \"1\"\n");
    vendor(
        &repo,
        "bar",
        "1.0.1",
        "[dependencies]\nfoo = { version = \"1\", features = [\"f\"] }\n",
    );
    for (dir, build_dependency) in [("crates/relay-client", "bar"), ("crates/netbird", "foo")] {
        let manifest = repo.read(&format!("{dir}/Cargo.toml"));
        repo.write(
            &format!("{dir}/Cargo.toml"),
            &format!("{manifest}\n[build-dependencies]\n{build_dependency} = \"1\"\n"),
        );
        repo.write(&format!("{dir}/build.rs"), "fn main() {}\n");
    }
    let manifest = repo.read("crates/test-support/Cargo.toml");
    repo.write(
        "crates/test-support/Cargo.toml",
        &manifest.replacen(
            "[dependencies]\n",
            "[dependencies]\nfoo = { version = \"1\", features = [\"f\"] }\n",
            1,
        ),
    );
    repo.cargo(&["generate-lockfile", "--offline"]);
    let lock = repo.read("Cargo.lock");
    let (old, new) = (
        "name = \"bar\"\nversion = \"1.0.0\"",
        "name = \"bar\"\nversion = \"1.0.1\"",
    );
    assert!(lock.contains(new), "{lock}");
    repo.write("Cargo.lock", &lock.replace(new, old));
    repo.commit("bar 1.0.0 and the foo builds");
    repo.git(&["checkout", "--quiet", "topic"]);
    repo.git(&["reset", "--quiet", "--hard", "main"]);
    repo.write("Cargo.lock", &lock);
    repo.commit("upgrade bar");

    let selection = repo.select();
    assert_eq!(selection["mode"], "packages", "{selection:#}");
    let mut expected = whole(&["pohunek-netbird", "pohunek-relay", "pohunek-relay-client"]);
    expected.push((
        "xtask".to_owned(),
        "test(/^dependency_policy::/)".to_owned(),
    ));
    expected.sort();
    assert_eq!(packages(&selection), expected, "{selection:#}");
    let netbird = reasons(&selection, "pohunek-netbird").join("; ");
    assert!(
        netbird.contains(
            "dependency diff: the build resolves other units: +foo v1.0.0 f, -foo v1.0.0"
        ),
        "{netbird}"
    );
}

#[test]
fn a_root_manifest_change_outside_workspace_dependencies_selects_everything() {
    let repo = Repo::new();
    let manifest = repo.read("Cargo.toml");
    repo.write(
        "Cargo.toml",
        &format!("{manifest}\n[profile.dev]\nopt-level = 1\n"),
    );
    repo.commit("profile");
    assert_full(
        &repo.select(),
        "root manifest changed outside [workspace.dependencies]",
    );
}

#[test]
fn a_mapped_runtime_edge_selects_only_the_tests_it_names() {
    let repo = Repo::new();
    repo.change(&["docs/public-api.md"]);
    let selection = repo.select();
    assert_eq!(selection["mode"], "packages");
    assert_eq!(selection["docs_only"], false);
    assert_eq!(
        packages(&selection),
        [(
            "pohunek-protocol".to_owned(),
            "test(/^task_errors::/)".to_owned()
        )]
    );
    assert_eq!(
        selection["filterset"],
        "(package(=pohunek-protocol) and ((test(/^task_errors::/))))"
    );
    assert!(!scans_crates(&selection), "{selection:#}");

    let repo = Repo::new();
    repo.change(&["compat/codex/subagent-hooks.json"]);
    let mut expected = whole(&[
        "pohunek-daemon",
        "pohunek-cli",
        "pohunek-cli-daemon-tests",
        "xtask",
    ]);
    // Rebuilding `pohunek` also selects the kit test that runs the CLI
    // binary (the BINARY_USES edge).
    expected.push(("pohunek-plugin-kit".to_owned(), "test(/^kit::/)".to_owned()));
    expected.sort();
    assert_eq!(packages(&repo.select()), expected);
}

#[test]
fn an_unmapped_path_selects_everything() {
    let repo = Repo::new();
    repo.change(&["newdir/notes.txt", "crates/relay-client/src/lib.rs"]);
    assert_full(&repo.select(), "newdir/notes.txt");
}

#[test]
fn the_ci_configuration_and_the_test_job_scripts_select_everything() {
    for path in [".github/workflows/ci.yml", "scripts/test-partitions"] {
        let repo = Repo::new();
        repo.change(&[path]);
        let selection = repo.select();
        assert_full(&selection, path);
        assert_eq!(selection["script_tests"], true, "{path}");
    }
}

#[test]
fn the_reuse_wiring_selects_everything() {
    for (path, reason) in [
        (
            "scripts/ci-reuse",
            "decides the push and delta-dispatch reuse",
        ),
        (
            "scripts/ci-reuse.json",
            "allowlist of the push and delta-dispatch reuse",
        ),
        (
            "scripts/ci_eligibility.py",
            "eligibility rule shared by the push and delta-dispatch reuse gates",
        ),
        (
            "scripts/ci-reuse-junit",
            "downloads the JUnit reports of the reused CI test jobs",
        ),
    ] {
        let repo = Repo::new();
        repo.change(&[path]);
        let selection = repo.select();
        assert_full(&selection, path);
        let causes = selection["full_causes"].to_string();
        assert!(
            causes.contains(reason),
            "the reuse wiring names its reason for {path}: {causes}",
        );
    }
}

#[test]
fn a_docs_only_change_selects_no_rust_test() {
    let repo = Repo::new();
    repo.change(&["docs/guide.md", "README.md"]);
    let selection = repo.select();
    assert_eq!(selection["mode"], "none");
    assert_eq!(selection["docs_only"], true);
    assert!(selection["filterset"].is_null());
    assert_eq!(all_packages(&selection), Vec::<(String, String)>::new());
}

#[test]
fn a_docs_change_with_a_changelog_fragment_selects_no_rust_test() {
    let repo = Repo::new();
    repo.change(&["docs/guide.md", "changelog.d/7-thing.md"]);
    let selection = repo.select();
    assert_eq!(selection["mode"], "none");
    assert_eq!(selection["docs_only"], true);
    assert!(selection["filterset"].is_null());
    assert_eq!(all_packages(&selection), Vec::<(String, String)>::new());
}

#[test]
fn a_changelog_fragment_with_a_code_change_selects_what_the_code_alone_selects() {
    let repo = Repo::new();
    repo.change(&["crates/relay-client/src/lib.rs", "changelog.d/7-thing.md"]);
    let with_fragment = repo.select();
    let repo = Repo::new();
    repo.change(&["crates/relay-client/src/lib.rs"]);
    let code_alone = repo.select();
    assert_eq!(with_fragment["mode"], code_alone["mode"]);
    assert_eq!(with_fragment["filterset"], code_alone["filterset"]);
    assert_eq!(
        all_packages(&with_fragment),
        all_packages(&code_alone),
        "{with_fragment:#} vs {code_alone:#}"
    );
}

/// A head whose tree equals its merge base changes nothing a run could test,
/// so it takes the docs-only path.
#[test]
fn an_empty_change_is_docs_only() {
    let repo = Repo::new();
    repo.git(&["commit", "--quiet", "--allow-empty", "-m", "empty"]);
    let selection = repo.select();
    assert_eq!(selection["mode"], "none");
    assert_eq!(selection["docs_only"], true);
    assert_eq!(selection["files"], serde_json::json!([]));
}

/// The lane packages of `selection` (its `lane` part), sorted.
fn lane_packages(selection: &Value) -> Vec<String> {
    let mut names: Vec<String> = selection["lane"]["packages"]
        .as_array()
        .expect("lane packages array")
        .iter()
        .map(|package| package["name"].as_str().expect("name").to_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_knowledge_change_selects_its_dependents_but_no_lane_test() {
    let repo = Repo::new();
    repo.change(&["docs/knowledge/log.d/1225-fragment.md"]);
    let selection = repo.select();
    assert_eq!(selection["mode"], "packages", "{selection:#}");
    let linux: Vec<String> = all_packages(&selection)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert!(linux.contains(&"pohunek-knowledge".to_owned()), "{linux:?}");
    assert!(linux.contains(&"xtask".to_owned()), "{linux:?}");
    assert_eq!(selection["lane"]["mode"], "none", "{selection:#}");
    assert!(selection["lane"]["filterset"].is_null());
    assert_eq!(lane_packages(&selection), Vec::<String>::new());
    let summary = std::fs::read_to_string(repo.out_dir().join("summary.md")).expect("summary");
    assert!(summary.contains("macOS lane: no test"), "{summary}");
    let left_out = &selection["lane"]["left_out"][0];
    assert_eq!(left_out["path"], "docs/knowledge/log.d/1225-fragment.md");
    let readers = left_out["linux_readers"].to_string();
    assert!(readers.contains("pohunek-knowledge"), "{readers}");
}

#[test]
fn a_knowledge_change_beside_a_code_change_runs_only_the_code_in_the_lane() {
    let repo = Repo::new();
    repo.change(&["docs/knowledge/concepts/x.md", "crates/daemon/src/lib.rs"]);
    let selection = repo.select();
    let linux: Vec<String> = all_packages(&selection)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert!(linux.contains(&"pohunek-knowledge".to_owned()), "{linux:?}");
    assert_eq!(selection["lane"]["mode"], "packages", "{selection:#}");
    // The lane part is what the code change alone selects.
    let code = Repo::new();
    code.change(&["crates/daemon/src/lib.rs"]);
    let alone = code.select();
    assert_eq!(
        selection["lane"]["filterset"], alone["filterset"],
        "{selection:#}"
    );
    let names: Vec<String> = all_packages(&alone)
        .into_iter()
        .map(|(name, _)| name)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    assert_eq!(lane_packages(&selection), names);
    assert!(!lane_packages(&selection).contains(&"pohunek-knowledge".to_owned()));
}

#[test]
fn a_dependency_input_runs_the_whole_lane() {
    let repo = Repo::new();
    repo.downgrade("leftpad");
    let selection = repo.select();
    assert_eq!(selection["mode"], "packages", "{selection:#}");
    assert_eq!(selection["lane"]["mode"], "full", "{selection:#}");
    assert!(selection["lane"]["filterset"].is_null());
    let causes = selection["lane"]["full_causes"].to_string();
    assert!(causes.contains("covers the host platform only"), "{causes}");
}

#[test]
fn a_change_selecting_every_test_runs_the_whole_lane() {
    let repo = Repo::new();
    repo.change(&[".github/workflows/ci.yml"]);
    let selection = repo.select();
    assert_eq!(selection["mode"], "full");
    assert_eq!(selection["lane"]["mode"], "full", "{selection:#}");
}

#[test]
fn a_hostile_file_name_cannot_forge_summary_rows() {
    let repo = Repo::new();
    repo.change(&["docs/a|b`c\n| forged | all | x |.md"]);
    let selection = repo.select();
    assert_eq!(selection["docs_only"], true);
    let summary = std::fs::read_to_string(repo.out_dir().join("summary.md")).expect("summary");
    assert!(!summary.contains("\n| forged"), "{summary}");
    assert!(
        summary.contains(r"a\|b'c\n\| forged \| all \| x \|.md"),
        "{summary}"
    );
}

#[test]
fn a_failed_selection_exits_non_zero_and_writes_nothing() {
    let repo = Repo::new();
    repo.change(&["crates/relay-client/src/lib.rs"]);
    // An earlier run's outputs in a reused directory are not left behind.
    repo.select();
    let out = repo.out_dir();
    let output = repo.xtask(&[
        "ci",
        "--base",
        "no-such-ref",
        "--out",
        out.to_str().expect("utf-8"),
    ]);
    assert!(!output.status.success());
    for name in ["selection.json", "outputs.env", "summary.md"] {
        assert!(!out.join(name).exists(), "{name} is left");
    }
}

/// Runs the guard and returns `(success, stderr)`.
fn guard(repo: &Repo) -> (bool, String) {
    let output = repo.xtask(&["guard"]);
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn the_guard_fails_on_a_test_read_of_a_path_that_does_not_select_the_reader() {
    let repo = Repo::new();
    repo.write(
        "crates/daemon/tests/reads.rs",
        "#[test]\nfn reads() {\n    let text = std::fs::read_to_string(\n        \
         pohunek_test_support::workspace_root().join(\"docs/guide.md\"),\n    );\n    \
         drop(text);\n}\n",
    );
    repo.commit("planted read");
    let (success, stderr) = guard(&repo);
    assert!(!success, "{stderr}");
    assert!(
        stderr.contains("crates/daemon/tests/reads.rs:4: pohunek-daemon reads docs/guide.md"),
        "{stderr}"
    );
}

#[test]
fn the_guard_refuses_lane_neutral_reads_only_in_macos_lane_packages() {
    let repo = Repo::new();
    repo.write(
        "crates/cli/Cargo.toml",
        &manifest("pohunek-cli", &["pohunek-daemon", "pohunek-knowledge"], &[]),
    );
    repo.write("docs/knowledge/guide.md", "knowledge fixture\n");
    repo.commit("knowledge input");
    let (success, stderr) = guard(&repo);
    assert!(success, "{stderr}");

    for path in ["docs/knowledge/guide.md", "docs/knowledge"] {
        let source = format!(
            "#[test]\nfn reads() {{\n    drop(std::fs::read(\n        \
             pohunek_test_support::workspace_root().join({path:?}),\n    ));\n}}\n"
        );
        repo.write("crates/cli/tests/reads.rs", &source);
        repo.commit("planted lane read");
        let (success, stderr) = guard(&repo);
        assert!(!success, "{stderr}");
        assert!(
            stderr.contains(&format!(
                "crates/cli/tests/reads.rs:4: pohunek-cli reads {path}:"
            )),
            "{stderr}"
        );
        assert!(stderr.contains("the macOS lane omits changes"), "{stderr}");

        repo.git(&["rm", "crates/cli/tests/reads.rs"]);
        repo.write("crates/xtask/tests/reads.rs", &source);
        repo.commit("non-lane read");
        let (success, stderr) = guard(&repo);
        assert!(success, "{stderr}");
    }
}

#[test]
fn the_guard_accepts_a_mapped_read_and_refuses_an_undeclared_root_scan() {
    let repo = Repo::new();
    repo.write(
        "crates/daemon/tests/reads.rs",
        "const HOOKS: &str = \"compat/codex/subagent-hooks.json\";\n\
         #[test]\nfn reads() {\n    let root = pohunek_test_support::workspace_root();\n    \
         drop(std::fs::read(root.join(HOOKS)));\n}\n",
    );
    repo.commit("mapped read");
    let (success, stderr) = guard(&repo);
    assert!(success, "{stderr}");

    repo.write(
        "crates/daemon/tests/scan.rs",
        "#[test]\nfn scans() {\n    let root = pohunek_test_support::workspace_root();\n    \
         walk(&root);\n}\nfn walk(_: &std::path::Path) {}\n",
    );
    repo.commit("root scan");
    let (success, stderr) = guard(&repo);
    assert!(!success, "{stderr}");
    assert!(
        stderr.contains(
            "crates/daemon/tests/scan.rs:4: pohunek-daemon reads the repository root: \
             the file uses the repository root itself"
        ),
        "{stderr}"
    );
}

#[test]
fn every_repository_read_of_the_test_code_selects_its_reader() {
    let output = toolchain(std::process::Command::new(pohunek_test_support::bin_exe(
        "xtask",
    )))
    .args(["affected", "guard"])
    .current_dir(pohunek_test_support::workspace_root())
    .output()
    .expect("run xtask affected guard");
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Jobs of `.github/workflows/ci.yml` whose runs the selection narrows.
const SELECTED_JOBS: [&str; 5] = [
    "test-selection",
    "build-tests",
    "fast-tests",
    "integration",
    "systemd-supervision",
];

/// Script paths those jobs name that need not select every test, with the reason.
const SCRIPT_EXEMPTIONS: &[(&str, &str)] = &[(
    "scripts/tests",
    "the script regressions run whenever a script changes (the ScriptTests reminder)",
)];

/// The `scripts/...` paths named by the `run` steps of `SELECTED_JOBS`.
fn test_job_scripts() -> std::collections::BTreeSet<String> {
    let text = std::fs::read_to_string(
        pohunek_test_support::workspace_root().join(".github/workflows/ci.yml"),
    )
    .expect("read the CI workflow");
    let workflow: serde_json::Value = serde_saphyr::from_str(&text).expect("parse the CI workflow");
    let script = regex::Regex::new(
        r#"(?m)(?:^|[\s"'=(])(?:\$GITHUB_WORKSPACE(?:/[A-Za-z0-9_.-]+)*?/)?((?:\.github/)?scripts/[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)*)"#,
    )
    .expect("script pattern");
    let bare = regex::Regex::new(r"scripts/[A-Za-z0-9_.-]").expect("bare script pattern");
    let mut scripts = std::collections::BTreeSet::new();
    for job in SELECTED_JOBS {
        let steps = workflow["jobs"][job]["steps"]
            .as_array()
            .unwrap_or_else(|| panic!("job {job} has steps"));
        for step in steps {
            if let Some(run) = step["run"].as_str() {
                let captured: Vec<String> = script
                    .captures_iter(run)
                    .map(|capture| capture[1].to_owned())
                    .collect();
                assert_eq!(
                    captured.len(),
                    bare.find_iter(run).count(),
                    "job {job} step {run:?} names a script path the anchored pattern does not understand"
                );
                scripts.extend(captured);
            }
        }
    }
    scripts
}

#[test]
fn a_gate_receipt_change_selects_the_receipt_guard_the_cli_package_and_the_script_suite() {
    let repo = Repo::new();
    repo.change(&["scripts/gate-receipt"]);
    let selection = repo.select();
    assert_eq!(selection["mode"], "packages", "{selection:#}");
    let mut expected = whole(&["pohunek-cli", "pohunek-cli-daemon-tests"]);
    // Selecting pohunek-cli also selects the daemon test that runs the CLI
    // binary and the kit test that runs it (the BINARY_USES edges); the
    // scanners live in `all_packages`, which the assertion below compares
    // against the full package selection.
    expected.push((
        "pohunek-daemon".to_owned(),
        "test(/^supervised_lifecycle::/)".to_owned(),
    ));
    expected.push(("pohunek-plugin-kit".to_owned(), "test(/^kit::/)".to_owned()));
    expected.push((
        "pohunek-session-worker".to_owned(),
        "test(=server::receipt_guard_tests::receipt_class_one_matches_the_injected_session_environment)"
            .to_owned(),
    ));
    expected.sort();
    assert_eq!(all_packages(&selection), expected, "{selection:#}");
    assert_eq!(selection["script_tests"], true, "{selection:#}");
}

#[test]
fn every_script_the_ci_test_jobs_run_selects_everything() {
    let scripts = test_job_scripts();
    assert!(scripts.contains("scripts/test-partitions"), "{scripts:?}");
    for path in scripts {
        let exists = pohunek_test_support::workspace_root().join(&path).exists();
        assert!(
            exists,
            "CI test jobs run {path} but the path does not exist"
        );
        if SCRIPT_EXEMPTIONS.iter().any(|(exempt, _)| *exempt == path) {
            continue;
        }
        let repo = Repo::new();
        repo.change(&[path.as_str()]);
        assert_full(&repo.select(), &path);
    }
}

#[test]
fn a_narrowed_rule_covers_only_the_test_sources_it_names() {
    let repo = Repo::new();
    let read = "#[test]\nfn reads() {\n    drop(std::fs::read(\n        \
                pohunek_test_support::workspace_root().join(\"docs/public-api.md\"),\n    ));\n}\n";
    // The rule for docs/public-api.md selects pohunek-protocol's task_errors
    // binary, so a read there is covered.
    repo.test_module("crates/protocol", "task_errors", read);
    repo.commit("named reader");
    let (success, stderr) = guard(&repo);
    assert!(success, "{stderr}");

    // Another test file of the same package is not selected by that rule.
    repo.test_module("crates/protocol", "other", read);
    repo.commit("unnamed reader");
    let (success, stderr) = guard(&repo);
    assert!(!success, "{stderr}");
    assert!(
        stderr.contains(
            "crates/protocol/tests/other.rs:4: pohunek-protocol reads docs/public-api.md"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "no rule selects the test in crates/protocol/tests/other.rs that makes the read"
        ),
        "{stderr}"
    );
}

#[test]
fn a_cli_change_selects_the_daemon_test_that_runs_the_cli_binary() {
    let repo = Repo::new();
    repo.change(&["crates/cli/src/lib.rs"]);
    let selection = repo.select();
    assert_eq!(selection["mode"], "packages");
    assert!(
        packages(&selection).contains(&(
            "pohunek-daemon".to_owned(),
            "test(/^supervised_lifecycle::/)".to_owned()
        )),
        "{selection}"
    );
    assert!(
        reasons(&selection, "pohunek-daemon")
            .iter()
            .any(|reason| reason.starts_with("the `pohunek` binary of pohunek-cli")),
        "{selection}"
    );
}

#[test]
fn a_cli_change_selects_the_kit_test_that_runs_the_cli_binary() {
    let repo = Repo::new();
    repo.change(&["crates/cli/src/lib.rs"]);
    let selection = repo.select();
    assert_eq!(selection["mode"], "packages");
    assert!(
        packages(&selection)
            .contains(&("pohunek-plugin-kit".to_owned(), "test(/^kit::/)".to_owned())),
        "{selection}"
    );
    assert!(
        reasons(&selection, "pohunek-plugin-kit")
            .iter()
            .any(|reason| reason.starts_with("the `pohunek` binary of pohunek-cli")),
        "{selection}"
    );
}

#[test]
fn the_guard_requires_a_binary_use_for_a_binary_run_outside_cargo_edges() {
    let repo = Repo::new();
    let spawn = "#[test]\nfn spawns() {\n    let cli = pohunek_test_support::bin_exe(\"pohunekd\")\n        \
                 .with_file_name(\"pohunek\");\n    drop(cli);\n}\n";
    repo.test_module("crates/daemon", "supervised_lifecycle", spawn);
    repo.commit("declared binary run");
    let (success, stderr) = guard(&repo);
    assert!(success, "{stderr}");

    repo.test_module("crates/daemon", "spawns", spawn);
    repo.commit("undeclared binary run");
    let (success, stderr) = guard(&repo);
    assert!(!success, "{stderr}");
    assert!(
        stderr.contains(
            "crates/daemon/tests/spawns.rs:4: pohunek-daemon runs the `pohunek` binary of \
             pohunek-cli, but a change to pohunek-cli does not select it"
        ),
        "{stderr}"
    );
}

#[test]
fn a_narrowed_rule_covers_only_the_test_its_filter_selects() {
    let repo = Repo::new();
    let reader = |name: &str| {
        format!(
            "    #[test]\n    fn {name}() {{\n        drop(std::fs::read(\n            \
             pohunek_test_support::workspace_root().join(\"crates/xtask/src/affected/mod.rs\"),\n        \
             ));\n    }}\n"
        )
    };
    let selected = reader("the_allow_list_contains_no_variable_xtask_treats_as_redirecting");
    repo.write("crates/daemon/src/lib.rs", "pub fn f() {}\nmod git;\n");
    repo.write(
        "crates/daemon/src/git.rs",
        &format!("#[cfg(test)]\nmod tests {{\n{selected}}}\n"),
    );
    repo.commit("the selected reader");
    let (success, stderr) = guard(&repo);
    assert!(success, "{stderr}");

    let other = reader("another_reader_of_the_same_path");
    repo.write(
        "crates/daemon/src/git.rs",
        &format!("#[cfg(test)]\nmod tests {{\n{selected}{other}}}\n"),
    );
    repo.commit("a reader the filter does not select");
    let (success, stderr) = guard(&repo);
    assert!(!success, "{stderr}");
    assert!(
        stderr.contains(
            "crates/daemon/src/git.rs:12: pohunek-daemon reads crates/xtask/src/affected/mod.rs"
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("crates/daemon/src/git.rs:6:"), "{stderr}");
}

/// The daemon's git test that reads xtask's module, as the body of `name`.
fn git_reader(name: &str) -> String {
    format!(
        "    #[test]\n    fn {name}() {{\n        drop(std::fs::read(\n            \
         pohunek_test_support::workspace_root().join(\"crates/xtask/src/affected/mod.rs\"),\n        \
         ));\n    }}\n"
    )
}

/// The daemon git test the narrowed rule for xtask's module selects.
const GIT_TEST: &str = "the_allow_list_contains_no_variable_xtask_treats_as_redirecting";

#[test]
fn a_helper_read_is_not_covered_by_a_filter_that_names_another_module() {
    let repo = Repo::new();
    // The rule for runtime-packages selects xtask tests by name prefix
    // (`release_tests::` among them). A helper in `release_tests::tests` is
    // covered only by a filter naming exactly that module, so the ancestor
    // prefix says nothing about it.
    repo.write(
        "crates/xtask/src/lib.rs",
        "pub fn f() {}\nmod release_tests;\n",
    );
    let module = |body: &str| format!("#[cfg(test)]\nmod tests {{\n{body}}}\n");
    let read = "drop(std::fs::read(\n            \
                pohunek_test_support::workspace_root().join(\"runtime-packages/pi\"),\n        ));";
    repo.write(
        "crates/xtask/src/release_tests.rs",
        &module(&format!(
            "    #[test]\n    fn reads() {{\n        {read}\n    }}\n"
        )),
    );
    repo.commit("a test read");
    let (success, stderr) = guard(&repo);
    assert!(success, "{stderr}");

    repo.write(
        "crates/xtask/src/release_tests.rs",
        &module(&format!(
            "    fn read() {{\n        {read}\n    }}\n    #[test]\n    fn reads() {{\n        read();\n    }}\n"
        )),
    );
    repo.commit("a helper read");
    let (success, stderr) = guard(&repo);
    assert!(!success, "{stderr}");
    assert!(
        stderr.contains("crates/xtask/src/release_tests.rs:5: xtask reads runtime-packages/pi"),
        "{stderr}"
    );
}

#[test]
fn a_test_module_is_located_through_its_path_attribute_and_must_be_reachable() {
    let repo = Repo::new();
    repo.write(
        "crates/daemon/src/git.rs",
        "#[cfg(test)]\n#[path = \"git_tests.rs\"]\nmod tests;\n",
    );
    repo.write("crates/daemon/src/git_tests.rs", &git_reader(GIT_TEST));
    // Not declared by the library: no test of the daemon runs the read.
    repo.commit("an unreachable test module");
    let (success, stderr) = guard(&repo);
    assert!(!success, "{stderr}");
    assert!(
        stderr.contains("crates/daemon/src/git_tests.rs:4: pohunek-daemon reads"),
        "{stderr}"
    );

    repo.write("crates/daemon/src/lib.rs", "pub fn f() {}\nmod git;\n");
    repo.commit("declare the module");
    let (success, stderr) = guard(&repo);
    assert!(success, "{stderr}");
}

#[test]
fn a_binary_lookup_the_guard_cannot_resolve_fails() {
    let repo = Repo::new();
    repo.write(
        "crates/daemon/tests/lookups.rs",
        "fn binary(name: &str) -> std::ffi::OsString {\n    std::env::var_os(name).expect(\"set\")\n}\n\
         #[test]\nfn runs() {\n    drop(binary(\"POHUNEK_CLI_BIN\"));\n}\n",
    );
    repo.commit("an undecided lookup");
    let (success, stderr) = guard(&repo);
    assert!(!success, "{stderr}");
    assert!(
        stderr.contains(
            "crates/daemon/tests/lookups.rs:2: pohunek-daemon calls `var_os(..)` with an \
             argument that is neither a literal nor a constant of the package"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains("declare `binary` in LOOKUP_FUNCTIONS"),
        "{stderr}"
    );
}

#[test]
fn a_binary_named_by_another_file_s_constant_or_with_a_trailing_comma_is_found() {
    let repo = Repo::new();
    repo.write(
        "crates/daemon/tests/support/mod.rs",
        "pub const CLI: &str = \"pohunek\";\n",
    );
    repo.write(
        "crates/daemon/tests/spawns.rs",
        "mod support;\n#[test]\nfn spawns() {\n    let daemon = pohunek_test_support::bin_exe(\"pohunekd\");\n    \
         drop(daemon.with_file_name(support::CLI));\n    drop(daemon.with_file_name(\"pohunek\",));\n}\n",
    );
    repo.commit("binary runs through a constant and a trailing comma");
    let (success, stderr) = guard(&repo);
    assert!(!success, "{stderr}");
    for line in [5, 6] {
        assert!(
            stderr.contains(&format!(
                "crates/daemon/tests/spawns.rs:{line}: pohunek-daemon runs the `pohunek` binary"
            )),
            "{line}: {stderr}"
        );
    }
}

#[test]
fn a_constant_named_in_two_scopes_with_different_paths_reads_each_path() {
    let repo = Repo::new();
    // Each module reads through its own `DIR`, one of them several components
    // deep; a change to either file must select the reader.
    repo.write("docs/user/guide.md", "guide\n");
    repo.write("docs/operator/skills/guide.md", "guide\n");
    repo.write(
        "crates/daemon/tests/reads.rs",
        "mod user {\n    const DIR: &str = \"user\";\n    #[test]\n    fn reads() {\n        \
         drop(std::fs::read(\n            \
         pohunek_test_support::workspace_root().join(\"docs\").join(DIR).join(\"guide.md\"),\n        \
         ));\n    }\n}\n\
         mod operator {\n    const DIR: &str = \"operator/skills\";\n    #[test]\n    fn reads() {\n        \
         drop(std::fs::read(\n            \
         pohunek_test_support::workspace_root().join(\"docs\").join(DIR).join(\"guide.md\"),\n        \
         ));\n    }\n}\n",
    );
    repo.commit("two constants named DIR");
    let (success, stderr) = guard(&repo);
    assert!(!success, "{stderr}");
    for line in [6, 15] {
        for path in ["docs/user/guide.md", "docs/operator/skills/guide.md"] {
            assert!(
                stderr.contains(&format!(
                    "crates/daemon/tests/reads.rs:{line}: pohunek-daemon reads {path}"
                )),
                "{line} {path}: {stderr}"
            );
        }
    }
}

#[test]
fn a_binary_constant_named_in_two_scopes_with_different_binaries_runs_each_binary() {
    let repo = Repo::new();
    // Another file's `BIN` names the daemon's own binary; the file's two
    // modules name the CLI's and the daemon's, so each lookup may run either.
    repo.write(
        "crates/daemon/tests/support.rs",
        "pub const BIN: &str = \"pohunekd\";\n",
    );
    repo.write(
        "crates/daemon/tests/spawns.rs",
        "mod cli {\n    const BIN: &str = \"pohunek\";\n    #[test]\n    fn spawns() {\n        \
         drop(pohunek_test_support::bin_exe(BIN));\n    }\n}\n\
         mod daemon {\n    const BIN: &str = \"pohunekd\";\n    #[test]\n    fn spawns() {\n        \
         drop(pohunek_test_support::bin_exe(\"pohunekd\").with_file_name(BIN));\n    }\n}\n",
    );
    repo.commit("two constants named BIN");
    let (success, stderr) = guard(&repo);
    assert!(!success, "{stderr}");
    for line in [5, 12] {
        assert!(
            stderr.contains(&format!(
                "crates/daemon/tests/spawns.rs:{line}: pohunek-daemon runs the `pohunek` binary of \
                 pohunek-cli, but a change to pohunek-cli does not select it"
            )),
            "{line}: {stderr}"
        );
    }
}

#[test]
fn an_imported_constant_resolves_to_the_value_of_its_file() {
    let repo = Repo::new();
    // The file's own `BIN` and `DIR` name the daemon's binary and files the
    // daemon selects; the module that imports them from `support.rs` runs the
    // CLI and reads the docs.
    repo.write(
        "crates/daemon/tests/support.rs",
        "pub const BIN: &str = \"pohunek\";\npub const DIR: &str = \"docs\";\n",
    );
    repo.write(
        "crates/daemon/tests/spawns.rs",
        "mod support;\n\
         mod own {\n    const BIN: &str = \"pohunekd\";\n    const DIR: &str = \"compat/codex\";\n    \
         #[test]\n    fn spawns() {\n        drop(pohunek_test_support::bin_exe(BIN));\n        \
         drop(std::fs::read(pohunek_test_support::workspace_root().join(DIR)));\n    }\n}\n\
         mod imported {\n    use super::support::{BIN, DIR};\n    #[test]\n    fn spawns() {\n        \
         drop(pohunek_test_support::bin_exe(BIN));\n        \
         drop(std::fs::read(pohunek_test_support::workspace_root().join(DIR)));\n    }\n}\n",
    );
    repo.commit("constants imported from another file");
    let (success, stderr) = guard(&repo);
    assert!(!success, "{stderr}");
    for expected in [
        "crates/daemon/tests/spawns.rs:15: pohunek-daemon runs the `pohunek` binary of \
         pohunek-cli, but a change to pohunek-cli does not select it",
        "crates/daemon/tests/spawns.rs:16: pohunek-daemon reads docs:",
    ] {
        assert!(stderr.contains(expected), "{expected}: {stderr}");
    }
}

#[test]
fn a_constant_whose_value_is_not_a_literal_stays_unknown() {
    let repo = Repo::new();
    // `support.rs` builds its `DIR` and `BIN` with `concat!`; the file's own
    // literals of the same names cannot stand for them.
    repo.write(
        "crates/daemon/tests/support.rs",
        "pub const DIR: &str = concat!(\"docs\", \"/guide.md\");\n\
         pub const BIN: &str = concat!(\"pohu\", \"nek\");\n",
    );
    repo.write(
        "crates/daemon/tests/reads.rs",
        "mod support;\n\
         mod own {\n    const DIR: &str = \"crates/daemon/src/lib.rs\";\n    \
         const BIN: &str = \"pohunekd\";\n}\n\
         use support::{BIN, DIR};\n#[test]\nfn reads() {\n    \
         drop(std::fs::read(pohunek_test_support::workspace_root().join(DIR)));\n    \
         drop(pohunek_test_support::bin_exe(BIN));\n}\n",
    );
    repo.commit("constants that are not literals");
    let (success, stderr) = guard(&repo);
    assert!(!success, "{stderr}");
    for expected in [
        "crates/daemon/tests/reads.rs:9: pohunek-daemon reads the repository root",
        "crates/daemon/tests/reads.rs:10: pohunek-daemon calls `bin_exe(..)` with an argument",
    ] {
        assert!(stderr.contains(expected), "{expected}: {stderr}");
    }
}

#[test]
fn a_wrapper_defined_differently_in_two_files_reads_each_path() {
    let repo = Repo::new();
    // Two files define `root()` differently, one through a wrapper of its own;
    // a third file's call may reach either, so both paths must select the reader.
    repo.write("docs/user/guide.md", "guide\n");
    repo.write("docs/operator/skills/guide.md", "guide\n");
    repo.write(
        "crates/daemon/tests/user.rs",
        "pub fn root() -> std::path::PathBuf {\n    \
         pohunek_test_support::workspace_root().join(\"docs\").join(\"user\")\n}\n",
    );
    repo.write(
        "crates/daemon/tests/operator.rs",
        "fn docs() -> std::path::PathBuf {\n    pohunek_test_support::workspace_root().join(\"docs\")\n}\n\
         pub fn root() -> std::path::PathBuf {\n    docs().join(\"operator/skills\")\n}\n",
    );
    repo.write(
        "crates/daemon/tests/reads.rs",
        "mod user;\n#[test]\nfn reads() {\n    drop(std::fs::read(user::root().join(\"guide.md\")));\n}\n",
    );
    repo.commit("two wrappers named root");
    let (success, stderr) = guard(&repo);
    assert!(!success, "{stderr}");
    for path in ["docs/user/guide.md", "docs/operator/skills/guide.md"] {
        assert!(
            stderr.contains(&format!(
                "crates/daemon/tests/reads.rs:4: pohunek-daemon reads {path}"
            )),
            "{path}: {stderr}"
        );
    }
}

#[test]
fn wrappers_that_reach_each_other_stand_for_the_paths_of_their_cycle() {
    let repo = Repo::new();
    // Each file's `root()` call may reach every file's, so the paths grow
    // without end; the read covers everything below `docs`, the path the cycle
    // starts from.
    repo.write(
        "crates/daemon/tests/base.rs",
        "pub fn root() -> std::path::PathBuf {\n    pohunek_test_support::workspace_root().join(\"docs\")\n}\n",
    );
    for index in 0..8 {
        repo.write(
            &format!("crates/daemon/tests/part{index}.rs"),
            &format!(
                "mod base;\npub fn root() -> std::path::PathBuf {{\n    base::root().join(\"part{index}\")\n}}\n"
            ),
        );
    }
    repo.write(
        "crates/daemon/tests/reads.rs",
        "mod base;\n#[test]\nfn reads() {\n    drop(std::fs::read(base::root().join(\"guide.md\")));\n    \
         drop(std::fs::read(base::root().join(\"../..\").join(\"docs/guide.md\")));\n}\n",
    );
    repo.commit("wrappers that reach each other");
    let (success, stderr) = guard(&repo);
    assert!(!success, "{stderr}");
    assert!(
        stderr.contains("crates/daemon/tests/reads.rs:4: pohunek-daemon reads docs:"),
        "{stderr}"
    );
    // A join that climbs out of `docs` can lead anywhere.
    assert!(
        stderr.contains("crates/daemon/tests/reads.rs:5: pohunek-daemon reads the repository root"),
        "{stderr}"
    );

    // A definition that climbs can leave `docs`.
    repo.write(
        "crates/daemon/tests/up.rs",
        "mod base;\npub fn root() -> std::path::PathBuf {\n    base::root().join(\"..\")\n}\n",
    );
    repo.commit("a wrapper that climbs");
    let (success, stderr) = guard(&repo);
    assert!(!success, "{stderr}");
    assert!(
        stderr.contains("crates/daemon/tests/reads.rs:4: pohunek-daemon reads the repository root"),
        "{stderr}"
    );
}

#[test]
fn names_that_call_each_other_read_below_every_entry_of_their_cycle() {
    let repo = Repo::new();
    // `user()` and `operator()` call each other, so a read through `user()`
    // may continue below the path either of them starts from.
    repo.write("docs/user/guide.md", "guide\n");
    repo.write("docs/operator/skills/guide.md", "guide\n");
    repo.write(
        "crates/daemon/tests/user.rs",
        "pub fn user() -> std::path::PathBuf {\n    pohunek_test_support::workspace_root().join(\"docs/user\")\n}\n\
         pub fn operator() -> std::path::PathBuf {\n    user().join(\"skills\")\n}\n",
    );
    repo.write(
        "crates/daemon/tests/operator.rs",
        "pub fn operator() -> std::path::PathBuf {\n    \
         pohunek_test_support::workspace_root().join(\"docs/operator\")\n}\n\
         pub fn user() -> std::path::PathBuf {\n    operator().join(\"skills\")\n}\n",
    );
    repo.write(
        "crates/daemon/tests/reads.rs",
        "mod user;\n#[test]\nfn reads() {\n    drop(std::fs::read(user::user().join(\"guide.md\")));\n}\n",
    );
    repo.commit("names that call each other");
    let (success, stderr) = guard(&repo);
    assert!(!success, "{stderr}");
    for path in ["docs/user", "docs/operator"] {
        assert!(
            stderr.contains(&format!(
                "crates/daemon/tests/reads.rs:4: pohunek-daemon reads {path}:"
            )),
            "{path}: {stderr}"
        );
    }
}

#[test]
fn a_read_with_more_paths_than_the_guard_tracks_is_judged_like_the_root() {
    let repo = Repo::new();
    // Eight modules give `PART` eight values, so four joins through it make
    // 4,096 paths: past the guard's bound, the read may be any path.
    let mut modules = String::new();
    for index in 0..8 {
        write!(
            modules,
            "mod m{index} {{\n    const PART: &str = \"p{index}\";\n}}\n"
        )
        .expect("write to a String");
    }
    repo.write(
        "crates/daemon/tests/reads.rs",
        &format!(
            "{modules}const PART: &str = \"p0\";\n#[test]\nfn reads() {{\n    drop(std::fs::read(\n        \
             pohunek_test_support::workspace_root().join(PART).join(PART).join(PART).join(PART),\n    \
             ));\n}}\n"
        ),
    );
    repo.commit("a read with thousands of paths");
    let (success, stderr) = guard(&repo);
    assert!(!success, "{stderr}");
    assert!(
        stderr
            .contains("crates/daemon/tests/reads.rs:29: pohunek-daemon reads the repository root"),
        "{stderr}"
    );
}

/// Runs `affected sparse` for `packages` and checks the fixture out with its
/// patterns, as the CI test jobs do.
fn sparse_checkout(repo: &Repo, packages: &[&str]) -> Output {
    let mut args = vec!["sparse"];
    for package in packages {
        args.extend(["--package", package]);
    }
    let output = repo.xtask(&args);
    if output.status.success() {
        let mut child = repo
            .env
            .git_command()
            .args(["sparse-checkout", "set", "--no-cone", "--stdin"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("run git sparse-checkout");
        std::io::Write::write_all(&mut child.stdin.take().expect("git stdin"), &output.stdout)
            .expect("write the patterns");
        assert!(child.wait().expect("wait for git").success());
    }
    output
}

#[test]
fn a_sparse_tree_holds_exactly_the_files_whose_change_selects_its_packages() {
    let repo = Repo::new();
    // An unescaped wildcard character would make a pattern miss its own
    // file; gitignore syntax escapes a trailing space too.
    repo.write("crates/relay/data/odd[1]*?.txt", "odd\n");
    repo.write("crates/relay/data/trailing ", "space\n");
    // Workspace-wide inputs of the test jobs, which every package's tree needs.
    repo.write(".config/nextest.toml", "[profile.default]\n");
    repo.write("scripts/junit-flaky-summary", "#!/bin/sh\n");
    repo.commit("hostile file names");
    let output = sparse_checkout(&repo, &["pohunek-relay"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let present = |path: &str| repo.dir().join(path).is_file();
    for kept in [
        "crates/relay/src/lib.rs",
        "crates/relay/data/odd[1]*?.txt",
        "crates/relay/data/trailing ",
        // A change to the dev-dependency selects pohunek-relay.
        "crates/netbird/src/lib.rs",
        // Dependency inputs, which nextest also needs.
        "Cargo.toml",
        "Cargo.lock",
        "crates/cli/Cargo.toml",
        // Selects every test.
        ".github/workflows/ci.yml",
        // Read by the test jobs, so kept whichever package is selected.
        ".config/nextest.toml",
        "scripts/test-partitions",
        "scripts/junit-flaky-summary",
    ] {
        assert!(present(kept), "{kept} is missing from the sparse tree");
    }
    for dropped in [
        // A dependent's change does not select pohunek-relay.
        "crates/relay-client/src/lib.rs",
        "crates/cli/src/lib.rs",
        "docs/guide.md",
        "README.md",
    ] {
        assert!(!present(dropped), "{dropped} is in the sparse tree");
    }
}

#[test]
fn a_sparse_tree_of_an_unknown_package_is_refused() {
    let repo = Repo::new();
    let output = sparse_checkout(&repo, &["pohunek-relay", "nope"]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("affected sparse: `nope` is not a workspace package"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
