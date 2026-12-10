//! Synthetic `netbird status --json` documents and a fake `netbird`.
//!
//! The documents use the root-level shape the provider parses first: the
//! `netbirdIp` and `fqdn` of this host and `peers.details[]` with `publicKey`,
//! `fqdn`, `netbirdIp` and `status`. The values are synthetic.

// Rust guideline compliant 2026-12-10

#![allow(
    dead_code,
    reason = "each test binary uses a different subset of these helpers"
)]

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

/// `NetBird` DNS suffix of the synthetic network.
pub(crate) const SUFFIX: &str = "netbird.test";

/// One `NetBird` peer of a status document.
#[derive(Clone)]
pub(crate) struct NbPeer {
    pub(crate) key: String,
    pub(crate) name: String,
    pub(crate) address: String,
    pub(crate) connected: bool,
}

impl NbPeer {
    /// A connected peer named `name` (`<name>.netbird.test`) with the public
    /// key `key`.
    pub(crate) fn new(name: &str, key: &str, address: &str) -> Self {
        Self {
            key: key.to_owned(),
            name: name.to_owned(),
            address: address.to_owned(),
            connected: true,
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "publicKey": self.key,
            "fqdn": format!("{}.{SUFFIX}", self.name),
            "netbirdIp": self.address,
            "status": if self.connected { "Connected" } else { "Idle" },
        })
    }
}

/// A status document: this host and its peers.
pub(crate) struct NbStatus {
    pub(crate) this_name: String,
    pub(crate) this_address: String,
    pub(crate) peers: Vec<NbPeer>,
}

impl NbStatus {
    /// This host (`nb-self`) at `address` with `peers`.
    pub(crate) fn new(address: &str, peers: Vec<NbPeer>) -> Self {
        Self {
            this_name: "nb-self".to_owned(),
            this_address: address.to_owned(),
            peers,
        }
    }

    /// The one-line JSON text.
    pub(crate) fn render(&self) -> String {
        let details = if self.peers.is_empty() {
            Value::Null
        } else {
            Value::Array(self.peers.iter().map(NbPeer::to_json).collect())
        };
        json!({
            "daemonStatus": "Connected",
            "netbirdIp": self.this_address,
            "fqdn": format!("{}.{SUFFIX}", self.this_name),
            "peers": { "details": details },
        })
        .to_string()
    }
}

/// A fake `netbird` that shares one bin directory with the other fakes.
///
/// The executable reads one line of its status file and prints it, using shell
/// builtins only, because a scenario runs it with a `PATH` that holds nothing
/// else. A scenario can rewrite the status between invocations.
pub(crate) struct FakeNetbird {
    bin: PathBuf,
    status: PathBuf,
    calls: PathBuf,
}

impl FakeNetbird {
    /// Describes a fake whose executable lives in `bin`, with its files under
    /// `root`.
    pub(crate) fn new(root: &Path, bin: &Path) -> Self {
        Self {
            bin: bin.to_owned(),
            status: root.join("netbird-status.json"),
            calls: root.join("netbird-calls.log"),
        }
    }

    /// Publishes `status` and installs the executable.
    pub(crate) fn install(&self, status: &NbStatus) {
        self.set_status_text(&status.render());
        fs::create_dir_all(&self.bin).expect("create the fake bin directory");
        pohunek_test_support::fs::write_executable(
            self.bin.join("netbird"),
            format!(
                "#!/bin/sh\nIFS= read -r document < '{}'\nprintf 'invoked\\n' >> '{}'\nprintf '%s\\n' \"$document\"\n",
                self.status.display(),
                self.calls.display()
            ),
        )
        .expect("write the fake netbird");
    }

    /// Installs an executable that fails with `exit_code` and no document.
    pub(crate) fn fail(&self, exit_code: i32) {
        fs::create_dir_all(&self.bin).expect("create the fake bin directory");
        pohunek_test_support::fs::write_executable(
            self.bin.join("netbird"),
            format!(
                "#!/bin/sh\nprintf 'invoked\\n' >> '{}'\nexit {exit_code}\n",
                self.calls.display()
            ),
        )
        .expect("write the failing netbird");
    }

    /// Removes the executable, so the CLI is not found on `PATH`.
    pub(crate) fn remove(&self) {
        let _ = fs::remove_file(self.bin.join("netbird"));
    }

    /// Replaces the document the next invocation prints.
    pub(crate) fn set_status(&self, status: &NbStatus) {
        self.set_status_text(&status.render());
    }

    fn set_status_text(&self, text: &str) {
        let staging = self.status.with_extension("json.new");
        fs::write(&staging, text).expect("write the staged status");
        fs::rename(&staging, &self.status).expect("publish the status atomically");
    }

    /// How many times the CLI ran.
    pub(crate) fn invocations(&self) -> usize {
        fs::read_to_string(&self.calls).map_or(0, |text| text.lines().count())
    }
}
