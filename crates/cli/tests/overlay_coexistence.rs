//! Binary-level scenarios of `NetBird` and Tailscale configured on one host.
//!
//! Each scenario runs the real `pohunek` binary with `providers =
//! ["netbird", "tailscale"]` against fake `netbird` and `tailscale` binaries in
//! one `PATH` directory. A `connect()` interposer records the address a selector
//! leads to and sends the connection to a closed loopback port, so a resolved
//! peer ends in `host_unreachable`, a rejected one in a typed selection error,
//! and a scenario can tell which overlay address a dial went to.

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::Output;

use pohunek_test_support::env::TestEnv;
use serde_json::Value;

#[path = "support/connect_redirect.rs"]
mod connect_redirect;
#[path = "support/netbird_status.rs"]
mod netbird_status;
#[path = "support/tailscale_status.rs"]
mod tailscale_status;

use netbird_status::{FakeNetbird, NbPeer, NbStatus};
use tailscale_status::{FakeTailscale, Node, Status};

/// The port `overlays.toml` configures; both overlays share it.
const PORT: u16 = 9100;

/// This host's address on `NetBird`.
const NETBIRD_SELF: &str = "100.92.0.7";

/// The `box` peer on `NetBird`.
const NETBIRD_BOX: &str = "100.92.0.20";

/// This host's address on Tailscale.
const TAILSCALE_SELF: &str = "100.64.0.7";

/// The `box` peer on Tailscale.
const TAILSCALE_BOX: &str = "100.64.0.20";

/// An address that two peers of different overlays both report.
const SHARED_ADDRESS: &str = "100.64.0.30";

/// Substrings the coexistence detail must carry.
const COEXISTENCE_FRAGMENTS: [&str; 5] = [
    "disable-linux-cgnat-drop-rule",
    "--netfilter-mode=nodivert",
    "anti-spoofing",
    "reverse-path filtering",
    "needs root",
];

/// A hermetic home with both fakes in one `PATH` directory and the connect
/// capture.
struct Fixture {
    env: TestEnv,
    tailscale: FakeTailscale,
    redirect: PathBuf,
    capture: PathBuf,
}

impl Fixture {
    /// Both overlays healthy, each with a peer called `box`.
    fn both() -> Self {
        Self::with(
            Some(&netbird_with_box()),
            Some(&tailscale_with(vec![tailscale_box("nBOX0000001CNTRL")])),
        )
    }

    /// A home whose fakes serve the given documents; `None` leaves that CLI
    /// out of `PATH`. `overlays.toml` lists both providers.
    fn with(netbird: Option<&NbStatus>, tailscale: Option<&Status>) -> Self {
        let env = TestEnv::new().expect("create the hermetic test environment");
        let tailscale_fake = FakeTailscale::new(env.root());
        fs::create_dir_all(tailscale_fake.bin_dir()).expect("create the bin directory");
        let netbird_fake = FakeNetbird::new(env.root(), tailscale_fake.bin_dir());
        if let Some(status) = netbird {
            netbird_fake.install(status);
        }
        if let Some(status) = tailscale {
            tailscale_fake.install(status);
        }
        let (redirect, capture) = connect_redirect::build(env.root());
        let fixture = Self {
            env,
            tailscale: tailscale_fake,
            redirect,
            capture,
        };
        fixture.write_overlays(&format!(
            "providers = [\"netbird\", \"tailscale\"]\nport = {PORT}\n"
        ));
        fixture
    }

    /// Writes an owner-private `overlays.toml`.
    fn write_overlays(&self, contents: &str) {
        let dir = self.env.config_home().join("pohunek");
        fs::create_dir_all(&dir).expect("create the config directory");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .expect("make the config directory private");
        let file = dir.join("overlays.toml");
        fs::write(&file, contents).expect("write overlays.toml");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))
            .expect("make overlays.toml private");
    }

    fn run(&self, args: &[&str]) -> Output {
        self.env
            .command(pohunek_test_support::bin_exe("pohunek"))
            .env("PATH", self.tailscale.bin_dir())
            .env("LD_PRELOAD", &self.redirect)
            .env("POHUNEK_TEST_CONNECT_CAPTURE", &self.capture)
            .args(args)
            .output()
            .expect("run the pohunek CLI")
    }

    /// Runs `--host <selector> session list` and returns the output with the
    /// overlay targets the run dialed, then forgets them.
    fn dial(&self, selector: &str) -> (Output, Vec<String>) {
        let _ = fs::remove_file(&self.capture);
        let output = self.run(&["--host", selector, "session", "list", "--json"]);
        let targets = fs::read_to_string(&self.capture)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        (output, targets)
    }

    /// The `host list --json` records.
    fn list(&self) -> Vec<Value> {
        let output = self.run(&["host", "list", "--json"]);
        assert!(
            output.status.success(),
            "the listing failed: {}",
            text(&output)
        );
        json(&output)["ok"]
            .as_array()
            .expect("host records")
            .clone()
    }

    /// The doctor checks as a JSON array.
    fn doctor(&self) -> Vec<Value> {
        let output = self.run(&["doctor", "--json"]);
        json(&output)["ok"]["checks"]
            .as_array()
            .unwrap_or_else(|| panic!("doctor checks in {}", text(&output)))
            .clone()
    }
}

fn text(output: &Output) -> String {
    format!(
        "stdout: {}; stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("stdout is one JSON document ({error}): {}", text(output)))
}

fn error_code(output: &Output) -> String {
    let document = json(output);
    document["err"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("a typed failure: {document}"))
        .to_owned()
}

fn recover(output: &Output) -> String {
    json(output)["err"]["recover"]
        .as_str()
        .unwrap_or_else(|| panic!("a recover hint: {}", text(output)))
        .to_owned()
}

fn netbird_with_box() -> NbStatus {
    NbStatus::new(
        NETBIRD_SELF,
        vec![NbPeer::new("box", "nb-box-key", NETBIRD_BOX)],
    )
}

fn tailscale_with(peers: Vec<Node>) -> Status {
    Status::running(TAILSCALE_SELF, peers)
}

fn tailscale_box(id: &str) -> Node {
    Node::peer("box", id, &[TAILSCALE_BOX])
}

fn overlays_of(records: &[Value]) -> Vec<&str> {
    records
        .iter()
        .map(|record| record["overlay"].as_str().expect("overlay"))
        .collect()
}

fn peers_named<'a>(records: &'a [Value], name: &str) -> Vec<&'a Value> {
    records
        .iter()
        .filter(|record| record["name"] == name && record.get("local").is_none())
        .collect()
}

/// `providers = ["netbird", "tailscale"]` is accepted: the CLI builds both
/// providers and lists the peers of each.
#[test]
fn both_providers_are_listed_together() {
    let fixture = Fixture::both();

    let records = fixture.list();

    let peers = peers_named(&records, "box");
    assert_eq!(peers.len(), 2, "one `box` per overlay: {records:?}");
    let mut overlays = overlays_of(&records);
    overlays.sort_unstable();
    overlays.dedup();
    assert_eq!(overlays, ["netbird", "tailscale"], "{records:?}");
}

/// The `[netbird]` static-peer table is accepted whenever `netbird` is among
/// the providers.
#[test]
fn the_netbird_table_is_accepted_next_to_tailscale() {
    let fixture = Fixture::both();
    fixture.write_overlays(&format!(
        "providers = [\"netbird\", \"tailscale\"]\nport = {PORT}\n\n\
         [netbird]\nsubnet = \"100.92.0.0/16\"\n\n\
         [netbird.static_peers.vps2]\naddress = \"100.92.0.99\"\n\
         fqdn = \"vps2.remote-box.netbird.test\"\n\
         host_id = \"host_CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\"\n"
    ));

    let records = fixture.list();

    assert_eq!(
        peers_named(&records, "box").len(),
        2,
        "the listing works with the table present: {records:?}"
    );
}

/// With both overlays configured, `pohunek doctor` warns once about the
/// Tailscale rule and names both ways to remove it.
#[test]
fn doctor_warns_about_the_tailscale_drop_rule_when_both_are_configured() {
    let fixture = Fixture::both();

    let checks = fixture.doctor();

    let rows = checks
        .iter()
        .filter(|check| check["name"] == "overlay_coexistence")
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 1, "exactly one coexistence row: {checks:?}");
    assert_eq!(rows[0]["status"], "warn", "{:?}", rows[0]);
    let detail = rows[0]["detail"].as_str().expect("detail");
    for fragment in COEXISTENCE_FRAGMENTS {
        assert!(detail.contains(fragment), "{fragment:?} in {detail}");
    }
}

/// The warning is keyed on the configured ids: a missing Tailscale CLI does not
/// hide it.
#[test]
fn the_coexistence_warning_does_not_need_a_working_tailscale() {
    let fixture = Fixture::with(Some(&netbird_with_box()), None);

    let checks = fixture.doctor();

    let row = checks
        .iter()
        .find(|check| check["name"] == "overlay_coexistence")
        .unwrap_or_else(|| panic!("the coexistence row in {checks:?}"));
    assert_eq!(row["status"], "warn", "{row}");
}

/// One configured overlay, or none, leaves no coexistence row.
#[test]
fn doctor_has_no_coexistence_row_without_both_overlays() {
    for (label, config) in [
        ("only netbird", Some("providers = [\"netbird\"]\n")),
        ("only tailscale", Some("providers = [\"tailscale\"]\n")),
        ("no file", None),
    ] {
        let fixture = Fixture::both();
        match config {
            Some(config) => fixture.write_overlays(&format!("{config}port = {PORT}\n")),
            None => {
                let _ = fs::remove_file(
                    fixture
                        .env
                        .config_home()
                        .join("pohunek")
                        .join("overlays.toml"),
                );
            }
        }

        let checks = fixture.doctor();

        assert!(
            checks
                .iter()
                .all(|check| check["name"] != "overlay_coexistence"),
            "{label}: {checks:?}"
        );
    }
}

/// An unqualified name that both overlays resolve fails closed, dials nothing,
/// and names the readable and the identity forms.
#[test]
fn an_ambiguous_name_offers_the_readable_overlay_forms() {
    let fixture = Fixture::both();

    let (output, dialed) = fixture.dial("box");

    assert_eq!(
        error_code(&output),
        "overlay_host_ambiguous",
        "{}",
        text(&output)
    );
    assert!(dialed.is_empty(), "no dial on ambiguity: {dialed:?}");
    let hint = recover(&output);
    for form in [
        "netbird:box",
        "tailscale:box",
        "netbird:peer~",
        "tailscale:peer~",
    ] {
        assert!(hint.contains(form), "{form:?} in {hint}");
    }
}

/// The readable forms reach the right overlay's address.
#[test]
fn the_overlay_forms_dial_their_own_overlay() {
    let fixture = Fixture::both();

    let (_, netbird_dialed) = fixture.dial("netbird:box");
    let (_, tailscale_dialed) = fixture.dial("tailscale:box");

    assert_eq!(netbird_dialed, [format!("{NETBIRD_BOX}:{PORT}")]);
    assert_eq!(tailscale_dialed, [format!("{TAILSCALE_BOX}:{PORT}")]);
}

/// An overlay that has its own collision is offered by identity only: its
/// `<overlay>:box` would be ambiguous again.
#[test]
fn an_overlay_with_its_own_collision_is_offered_by_identity_only() {
    let fixture = Fixture::with(
        Some(&netbird_with_box()),
        Some(&tailscale_with(vec![
            tailscale_box("nBOX0000001CNTRL"),
            tailscale_box("nBOX0000002CNTRL"),
        ])),
    );

    let (output, dialed) = fixture.dial("box");

    assert_eq!(
        error_code(&output),
        "overlay_host_ambiguous",
        "{}",
        text(&output)
    );
    assert!(dialed.is_empty(), "{dialed:?}");
    let hint = recover(&output);
    assert!(hint.contains("netbird:box"), "{hint}");
    assert!(!hint.contains("tailscale:box"), "{hint}");
    assert_eq!(hint.matches("tailscale:peer~").count(), 2, "{hint}");
}

/// A name that is this machine on one overlay and a peer on the other offers
/// `local` and the peer's overlay form, never the local overlay's name form.
#[test]
fn a_name_of_this_machine_offers_local_not_its_overlay_form() {
    let mut own = netbird_with_box();
    own.this_name = "box".to_owned();
    own.peers.clear();
    let fixture = Fixture::with(
        Some(&own),
        Some(&tailscale_with(vec![tailscale_box("nBOX0000001CNTRL")])),
    );

    let (output, dialed) = fixture.dial("box");

    assert_eq!(
        error_code(&output),
        "overlay_host_ambiguous",
        "{}",
        text(&output)
    );
    assert!(dialed.is_empty(), "{dialed:?}");
    let hint = recover(&output);
    assert!(hint.contains("local"), "{hint}");
    assert!(hint.contains("tailscale:box"), "{hint}");
    assert!(!hint.contains("netbird:box"), "{hint}");
}

/// A name already qualified with an overlay gets no second prefix when that
/// overlay is itself ambiguous.
#[test]
fn a_qualified_selector_gets_no_second_overlay_prefix() {
    let fixture = Fixture::with(
        Some(&netbird_with_box()),
        Some(&tailscale_with(vec![
            tailscale_box("nBOX0000001CNTRL"),
            tailscale_box("nBOX0000002CNTRL"),
        ])),
    );

    let (output, dialed) = fixture.dial("tailscale:box");

    assert_eq!(
        error_code(&output),
        "overlay_host_ambiguous",
        "{}",
        text(&output)
    );
    assert!(dialed.is_empty(), "{dialed:?}");
    let hint = recover(&output);
    assert!(!hint.contains("tailscale:tailscale:box"), "{hint}");
    assert!(!hint.contains("tailscale:box"), "{hint}");
}

/// The human output carries the readable forms on its `hint:` line.
#[test]
fn the_human_hint_line_names_the_overlay_forms() {
    let fixture = Fixture::both();

    let output = fixture.run(&["--host", "box", "session", "list"]);

    let stderr = String::from_utf8_lossy(&output.stderr);
    let hint = stderr
        .lines()
        .find(|line| line.contains("hint:"))
        .unwrap_or_else(|| panic!("a hint line in {stderr}"));
    assert!(hint.contains("netbird:box, tailscale:box"), "{hint}");
}

/// With `NetBird` not installed, the listing still shows the Tailscale peers and
/// the exit status is success.
#[test]
fn a_missing_netbird_cli_leaves_the_tailscale_peers_listed() {
    let fixture = Fixture::with(
        None,
        Some(&tailscale_with(vec![tailscale_box("nBOX0000001CNTRL")])),
    );

    let records = fixture.list();

    let peers = peers_named(&records, "box");
    assert_eq!(peers.len(), 1, "{records:?}");
    assert_eq!(peers[0]["overlay"], "tailscale");
    assert!(
        overlays_of(&records)
            .iter()
            .all(|overlay| *overlay == "tailscale"),
        "{records:?}"
    );
}

/// A failing Tailscale, by exit status or by backend state, leaves the `NetBird`
/// peers listed by `host discover` as well.
#[test]
fn a_failing_tailscale_leaves_the_netbird_peers_listed() {
    let fixture = Fixture::both();
    for (label, document) in [
        ("an unparsable document", "not json".to_owned()),
        (
            "a stopped node",
            tailscale_with(vec![]).with_state("Stopped").render(),
        ),
    ] {
        fixture.tailscale.set_status_text(&document);

        let output = fixture.run(&["host", "discover", "--refresh", "--json"]);

        assert!(output.status.success(), "{label}: {}", text(&output));
        let records = json(&output)["ok"].as_array().expect("records").clone();
        let peers = peers_named(&records, "box");
        assert_eq!(peers.len(), 1, "{label}: {records:?}");
        assert_eq!(peers[0]["overlay"], "netbird", "{label}");
    }
}

/// A qualified dial of the healthy overlay works while the other is missing.
#[test]
fn a_qualified_dial_works_while_the_other_overlay_is_missing() {
    let fixture = Fixture::with(
        None,
        Some(&tailscale_with(vec![tailscale_box("nBOX0000001CNTRL")])),
    );

    let (_, dialed) = fixture.dial("tailscale:box");

    assert_eq!(dialed, [format!("{TAILSCALE_BOX}:{PORT}")]);
}

/// An unqualified name still resolves on the healthy overlay while the other is
/// down, and the stderr note names the overlay that could not be asked.
#[test]
fn an_unqualified_name_resolved_while_an_overlay_is_down_names_that_overlay() {
    let fixture = Fixture::with(
        None,
        Some(&tailscale_with(vec![tailscale_box("nBOX0000001CNTRL")])),
    );

    let (output, dialed) = fixture.dial("box");

    assert_eq!(
        dialed,
        [format!("{TAILSCALE_BOX}:{PORT}")],
        "{}",
        text(&output)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("note: overlay netbird is unavailable"),
        "{stderr}"
    );
}

/// A discovery that left an overlay out is not cached: when the overlay
/// recovers, the next listing shows its peers without `--refresh`.
#[test]
fn a_partial_listing_is_not_cached_as_complete() {
    let fixture = Fixture::both();
    fixture.tailscale.set_status_text("not json");
    let first = fixture.list();
    assert_eq!(
        overlays_of(&first)
            .iter()
            .filter(|o| **o == "tailscale")
            .count(),
        0
    );

    fixture
        .tailscale
        .set_status(&tailscale_with(vec![tailscale_box("nBOX0000001CNTRL")]));
    let second = fixture.list();

    assert_eq!(peers_named(&second, "box").len(), 2, "{second:?}");
}

/// The human listing names the overlay it left out on stderr, and `--json`
/// keeps stdout a bare listing.
#[test]
fn a_failed_overlay_is_named_on_stderr() {
    let fixture = Fixture::with(
        None,
        Some(&tailscale_with(vec![tailscale_box("nBOX0000001CNTRL")])),
    );

    let human = fixture.run(&["host", "list"]);
    let machine = fixture.run(&["host", "list", "--refresh", "--json"]);

    assert!(human.status.success(), "{}", text(&human));
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(
        stderr.contains("note: overlay netbird is unavailable"),
        "{stderr}"
    );
    assert!(machine.status.success(), "{}", text(&machine));
    assert!(
        String::from_utf8_lossy(&machine.stderr).contains("overlay netbird is unavailable"),
        "{}",
        text(&machine)
    );
    assert!(json(&machine)["ok"].is_array(), "{}", text(&machine));
}

/// The human table has OVERLAY and FQDN columns and keeps the rows of one name
/// next to each other.
#[test]
fn the_same_name_on_two_overlays_is_two_adjacent_rows() {
    let fixture = Fixture::both();

    let output = fixture.run(&["host", "list"]);

    assert!(output.status.success(), "{}", text(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut lines = stdout.lines();
    let header = lines.next().expect("header");
    let columns = header.split_whitespace().collect::<Vec<_>>();
    assert_eq!(
        columns,
        ["NAME", "OVERLAY", "FQDN", "ROUTE", "STATUS", "VERSION"],
        "{header}"
    );
    let rows = lines
        .filter(|line| line.starts_with("box "))
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 2, "{stdout}");
    assert!(
        rows[0].contains("netbird") && rows[0].contains("box.netbird.test"),
        "{rows:?}"
    );
    assert!(
        rows[1].contains("tailscale") && rows[1].contains("box.tail-test.ts.net"),
        "{rows:?}"
    );
    let all = stdout.lines().collect::<Vec<_>>();
    let first = all
        .iter()
        .position(|line| line.starts_with("box "))
        .expect("first row");
    assert!(
        all[first + 1].starts_with("box "),
        "adjacent rows: {stdout}"
    );
}

/// This machine is one `local` row per overlay, first in the table, and the
/// OVERLAY column tells them apart.
#[test]
fn this_machine_is_one_local_row_per_overlay() {
    let fixture = Fixture::both();

    let output = fixture.run(&["host", "list"]);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let rows = stdout.lines().skip(1).take(2).collect::<Vec<_>>();
    assert!(
        rows[0].contains("netbird") && rows[0].contains(" local"),
        "{stdout}"
    );
    assert!(
        rows[1].contains("tailscale") && rows[1].contains(" local"),
        "{stdout}"
    );
}

/// `--json` keeps one record per overlay and merges nothing.
#[test]
fn the_json_listing_keeps_one_record_per_overlay() {
    let fixture = Fixture::both();

    let records = fixture.list();

    let peers = peers_named(&records, "box");
    assert_eq!(peers.len(), 2, "{records:?}");
    assert_ne!(peers[0]["fqdn"], peers[1]["fqdn"], "{peers:?}");
}

/// A peer of each overlay with one shared address: an unqualified selector
/// fails closed and dials nothing.
#[test]
fn an_unqualified_shared_address_dials_nothing() {
    let fixture = shared_address_fixture();

    let (output, dialed) = fixture.dial(SHARED_ADDRESS);

    assert_eq!(
        error_code(&output),
        "overlay_host_ambiguous",
        "{}",
        text(&output)
    );
    assert!(dialed.is_empty(), "{dialed:?}");
}

/// Discovery withholds an address both overlays report: both peers stay listed
/// as address-less candidates.
#[test]
fn discovery_withholds_an_address_both_overlays_report() {
    let fixture = shared_address_fixture();

    let records = fixture.list();

    for name in ["a", "b"] {
        let peers = peers_named(&records, name);
        assert_eq!(peers.len(), 1, "{name}: {records:?}");
        assert_eq!(peers[0]["address"], Value::Null, "{name}: {}", peers[0]);
        assert_eq!(
            peers[0]["reason"], "address_ambiguous",
            "{name}: {}",
            peers[0]
        );
    }
}

/// A qualified selector of a shared address is refused too: the kernel may route
/// the dial through the other overlay's interface.
#[test]
fn a_qualified_shared_address_is_refused() {
    let fixture = shared_address_fixture();

    let (output, dialed) = fixture.dial("netbird:a");

    assert_eq!(
        error_code(&output),
        "overlay_host_ambiguous",
        "{}",
        text(&output)
    );
    assert!(dialed.is_empty(), "{dialed:?}");
    assert!(recover(&output).contains("tailscale"), "{}", text(&output));
}

/// A bare name that only one overlay knows is refused as well when its address
/// is also reported by the other overlay.
#[test]
fn a_bare_name_on_a_shared_address_is_refused() {
    let fixture = shared_address_fixture();

    let (output, dialed) = fixture.dial("a");

    assert_eq!(
        error_code(&output),
        "overlay_host_ambiguous",
        "{}",
        text(&output)
    );
    assert!(dialed.is_empty(), "{dialed:?}");
}

/// `NetBird` peer `a` and Tailscale peer `b` both report [`SHARED_ADDRESS`].
fn shared_address_fixture() -> Fixture {
    Fixture::with(
        Some(&NbStatus::new(
            NETBIRD_SELF,
            vec![NbPeer::new("a", "nb-a-key", SHARED_ADDRESS)],
        )),
        Some(&tailscale_with(vec![Node::peer(
            "b",
            "nB00000001CNTRL",
            &[SHARED_ADDRESS],
        )])),
    )
}
