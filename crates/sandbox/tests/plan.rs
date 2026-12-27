//! A plan that asks for something a sandbox never does is refused.

use pohunek_sandbox::control::Program;
use pohunek_sandbox::{Plan, PlanError, VsockPort};
use serde_json::{json, Value};

fn plan() -> Value {
    let artifact =
        |name: &str| json!({"path": format!("/images/{name}"), "sha256": "a".repeat(64)});
    json!({
        "instance": "s-01EXAMPLE",
        "kernel": artifact("vmlinux"),
        "initrd": artifact("initrd"),
        "read_only_disks": [artifact("root.ext4")],
        "session_disk": "/instances/s-01EXAMPLE/session.ext4",
        "session_disk_mib": 1024,
        "network": null,
        "vsock": ["control", "terminal", "hooks"],
        "cpus": 2,
        "memory_mib": 2048,
    })
}

/// `plan()` with the value at `pointer` replaced.
fn with(pointer: &str, value: Value) -> Value {
    let mut changed = plan();
    *changed.pointer_mut(pointer).expect("field of the plan") = value;
    changed
}

fn parse(value: Value) -> Result<Plan, serde_json::Error> {
    serde_json::from_value(value)
}

#[test]
fn a_plan_cannot_name_what_a_sandbox_never_has() {
    parse(plan())
        .expect("the base plan parses")
        .validate()
        .expect("the base plan is accepted");

    for field in ["network_interfaces", "shared_directories", "snapshot"] {
        let mut extended = plan();
        extended[field] = json!(["/anything"]);
        parse(extended).expect_err(field);
    }
    for (case, value) in [
        ("an id that walks upwards", with("/instance", json!("../x"))),
        (
            "an id that reads as an option",
            with("/instance", json!("-x")),
        ),
        ("an empty id", with("/instance", json!(""))),
        ("a short digest", with("/kernel/sha256", json!("abc"))),
    ] {
        parse(value).expect_err(case);
    }
}

#[test]
fn a_plan_outside_its_rules_is_refused() {
    let root = plan()["read_only_disks"][0].clone();
    let cases = [
        with("/kernel/path", json!("vmlinux")),
        with("/initrd/path", json!("/images/../initrd")),
        with("/session_disk", json!("session.ext4")),
        with("/session_disk", json!("/images/root.ext4")),
        with("/session_disk_mib", json!(0)),
        with("/read_only_disks", json!([])),
        with("/read_only_disks", Value::Array(vec![root.clone(); 3])),
        // A second read-only disk is the seed of a checkout the plan must name.
        with("/read_only_disks", Value::Array(vec![root; 2])),
        with("/vsock", json!(["terminal"])),
        with("/vsock", json!(["control", "hooks"])),
        with("/vsock", json!(["control", "terminal", "hooks", "hooks"])),
        with("/vsock", json!(["control", "terminal", "net"])),
        with("/cpus", json!(0)),
        with("/memory_mib", json!(16)),
    ];
    let errors: Vec<PlanError> = cases
        .into_iter()
        .map(|case| {
            parse(case.clone())
                .expect("the case parses")
                .validate()
                .expect_err(&case.to_string())
        })
        .collect();
    assert!(matches!(
        errors.as_slice(),
        [
            PlanError::Path(_),
            PlanError::Path(_),
            PlanError::Path(_),
            PlanError::SharedDisk,
            PlanError::DiskSize,
            PlanError::DiskCount(0),
            PlanError::DiskCount(3),
            PlanError::Checkout,
            PlanError::NoControlPort,
            PlanError::NoTerminalPort,
            PlanError::RepeatedPort(VsockPort::Hooks),
            PlanError::NetworkPort,
            PlanError::Cpus(0),
            PlanError::Memory(16),
        ]
    ));
}

#[test]
fn a_program_is_checked_and_never_printed() {
    let program = |argv: &[&str], cwd: &str| Program {
        argv: argv.iter().map(|&part| part.to_owned()).collect(),
        env: vec![("TOKEN".to_owned(), "synthetic-secret".to_owned())],
        cwd: cwd.to_owned(),
    };
    let accepted = program(&["/bin/sh", "-c", "synthetic-argument"], "/work");
    accepted.validate().expect("an absolute directory");
    let shown = format!("{accepted:?}");
    assert!(!shown.contains("synthetic"), "{shown}");
    assert!(matches!(
        program(&[], "/work").validate(),
        Err(PlanError::NoProgram)
    ));
    assert!(matches!(
        program(&["/bin/sh"], "relative").validate(),
        Err(PlanError::Path(_))
    ));
    // What the guest could not be sent is refused like any other bad program.
    let large = Program {
        argv: vec!["/bin/true".into()],
        env: vec![("LARGE".into(), "x".repeat(300 * 1024))],
        cwd: "/".into(),
    };
    assert_eq!(large.validate(), Err(PlanError::ProgramSize(256 * 1024)));
}

#[test]
fn seven_tool_disks_validate_and_an_eighth_is_refused() {
    let tool_disk = |index: usize| {
        json!({
            "path": format!("/tools/disk-{index}.ext4"),
            "mounts": {
                "folders": [format!("/opt/tool-{index}")],
                "bins": [format!("/opt/tool-{index}/bin")],
            }
        })
    };
    let seven: Vec<Value> = (0..7).map(tool_disk).collect();
    let mut with_seven = plan();
    with_seven["tool_disks"] = Value::Array(seven);
    parse(with_seven)
        .expect("seven tool disks parse")
        .validate()
        .expect("A19: seven tool disks validate");

    let eight: Vec<Value> = (0..8).map(tool_disk).collect();
    let mut with_eight = plan();
    with_eight["tool_disks"] = Value::Array(eight);
    let error = parse(with_eight)
        .expect("eight tool disks parse")
        .validate()
        .expect_err("A19: an eighth tool disk must be refused");
    assert_eq!(error, PlanError::DiskCount(8));
}
