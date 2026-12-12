//! Tests for runtime definitions, sources and the registry.

use std::sync::Arc;
use std::time::Duration;

use protocol::{
    BindingProvenance, PackageDigest, PackageId, PackageIdentity, PackageVersion, RuntimeId,
    RuntimeRef,
};

use super::features::{FeatureGate, FeatureTables, GateRule, RuntimeFeature};
use super::{
    check_pin, validate_launch_runtime, BuiltinSource, DefinitionError, DefinitionInvariant,
    DefinitionOrigin, DefinitionParts, HandlerId, Integration, LaunchPin, LaunchProgram,
    ProbeEnvironment, RegistryError, RuntimeDefinition, RuntimeHost, RuntimeRegistry,
    RuntimeSource, SourceTrust, Spawn, RESERVED_RUNTIME_IDS,
};
use crate::agent::{
    InputRules, NativeLaunchError, NativeReferenceError, NativeReferenceStrategy,
    NativeSessionLaunch, SessionRef,
};
use crate::detect::{generic_shell_manifest, Manifest};

const DIGEST: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";

fn shell_manifest() -> Arc<Manifest> {
    Arc::new(generic_shell_manifest().clone())
}

fn builtin_registry(shell: &str) -> RuntimeRegistry {
    RuntimeRegistry::from_sources(&[&BuiltinSource::new(shell)]).expect("built-in registry builds")
}

/// Registry of the built-in shell and the official Codex, Claude and Hermes
/// packages of the in-crate fixture.
fn served_registry() -> RuntimeRegistry {
    RuntimeRegistry::from_sources(&[
        &BuiltinSource::new("/bin/sh"),
        &super::fixture::OfficialFixtureSource,
    ])
    .expect("the fixture registry builds")
}

fn id(value: &str) -> RuntimeId {
    RuntimeId::parse(value).expect("valid test id")
}

fn package(id_value: &str) -> PackageIdentity {
    PackageIdentity {
        id: PackageId::parse(id_value).expect("valid package id"),
        version: PackageVersion::parse("1.0.0").expect("valid version"),
    }
}

/// A well-formed runtime document with the given `[resume]` and `[fork]`
/// tables and the `[native_reference]` strategy they imply: `none` next to an
/// unsupported resume, `hook` otherwise.
fn document(resume: &str, fork: &str) -> String {
    let strategy = if resume.starts_with("supported = false") {
        "strategy = \"none\""
    } else {
        "strategy = \"hook\""
    };
    document_with(resume, fork, strategy)
}

/// A well-formed runtime document with explicit `[resume]`, `[fork]` and
/// `[native_reference]` table bodies.
fn document_with(resume: &str, fork: &str, native_reference: &str) -> String {
    format!(
        r#"
schema = 1
id = "acme.runtime.demo"
version = "1.0.0"
runtime_api = 1

[runtime]
id = "demo"
name = "Demo"
program = "demo"
args = []
detect_manifest = "any"

[input]
bracketed_paste = false
submit_delay_ms = 0
text_policy = "unrestricted"

[resume]
{resume}

[fork]
{fork}

[native_reference]
{native_reference}
"#
    )
}

fn parse(source: &str) -> Result<RuntimeDefinition, DefinitionError> {
    RuntimeDefinition::from_toml(
        source,
        |package| DefinitionOrigin::Package {
            package,
            digest: PackageDigest::parse(DIGEST).expect("valid digest"),
        },
        |_name| Ok(shell_manifest()),
    )
}

fn parse_with(
    source: &str,
    features: &FeatureTables<'_>,
) -> Result<RuntimeDefinition, DefinitionError> {
    RuntimeDefinition::from_toml_with(
        source,
        features,
        |package| DefinitionOrigin::Package {
            package,
            digest: PackageDigest::parse(DIGEST).expect("valid digest"),
        },
        |_name| Ok(shell_manifest()),
    )
}

fn package_definition(runtime: &str) -> RuntimeDefinition {
    RuntimeDefinition::new(DefinitionParts {
        runtime_id: id(runtime),
        origin: DefinitionOrigin::Package {
            package: package("acme.runtime"),
            digest: PackageDigest::parse(DIGEST).expect("valid digest"),
        },
        display_name: "Acme".to_owned(),
        program: LaunchProgram::Fixed("acme".to_owned()),
        default_args: Vec::new(),
        input_rules: InputRules::unrestricted(false, Duration::ZERO),
        input_readiness: crate::agent::host::InputReadiness::BracketedPaste,
        submit_delay_configurable: false,
        manifest: shell_manifest(),
        native: None,
        prompt_arg: false,
        version_probe_parser: None,
        version_probe_policy: None,
        integration: None,
    })
    .expect("valid package definition")
}

#[derive(Debug)]
struct FixedSource {
    trust: SourceTrust,
    definitions: Vec<RuntimeDefinition>,
}

impl RuntimeSource for FixedSource {
    fn trust(&self) -> SourceTrust {
        self.trust
    }

    fn load(&self) -> Result<Vec<RuntimeDefinition>, DefinitionError> {
        Ok(self.definitions.clone())
    }
}

/// Expected launch facts of one built-in runtime, written out literally so the
/// descriptors are pinned to the behavior the daemon shipped with.
struct Expected {
    kind: RuntimeRef,
    program: &'static str,
    args: &'static [&'static str],
    input: InputRules,
    resume: &'static [&'static str],
    manifest: fn() -> &'static Manifest,
}

#[test]
fn builtin_definitions_match_the_compiled_behavior() {
    let expected = [Expected {
        kind: RuntimeRef::shell(),
        program: "/bin/sh",
        args: &[],
        input: InputRules::unrestricted(false, Duration::ZERO),
        resume: &[],
        manifest: generic_shell_manifest,
    }];
    let registry = builtin_registry("/bin/sh");
    for case in expected {
        let kind = &case.kind;
        let definition = registry
            .resolve(&id(kind.as_wire()))
            .expect("built-in resolves");

        assert_eq!(definition.runtime_id().as_str(), kind.as_wire());
        assert_eq!(definition.program().as_str(), case.program, "{kind:?}");
        assert_eq!(definition.default_args(), case.args, "{kind:?}");
        assert_eq!(definition.input_rules(), case.input, "{kind:?}");
        let native = if case.resume.is_empty() {
            None
        } else {
            Some(
                NativeSessionLaunch::from_templates(crate::agent::SessionRefKind::Id, case.resume)
                    .expect("expected templates are valid"),
            )
        };
        assert_eq!(definition.native(), native.as_ref(), "{kind:?}");
        assert_eq!(
            format!("{:?}", definition.manifest()),
            format!("{:?}", (case.manifest)()),
            "{kind:?}"
        );
    }
}

#[test]
fn builtin_session_behavior_flags_match_the_compiled_dispatch() {
    let registry = builtin_registry("/bin/sh");
    let flags = |name: &str| {
        let definition = registry.resolve(&id(name)).expect("built-in resolves");
        (
            definition.prompt_arg(),
            definition.submit_delay_configurable(),
            definition
                .version_probe_parser()
                .map(|parser| parser.as_str().to_owned()),
        )
    };
    // The shell takes no initial prompt as a launch argument, uses no
    // configured submit delay and has no version probe.
    assert_eq!(flags("shell"), (false, false, None));
}

#[test]
fn shell_is_the_only_definition_without_a_package_and_is_not_resumable() {
    let registry = builtin_registry("/bin/sh");
    for entry in registry.inventory() {
        let BindingProvenance::Builtin {
            package,
            descriptor_digest,
        } = &entry.binding.provenance
        else {
            panic!("built-in definitions carry built-in provenance");
        };
        let is_shell = entry.runtime_id.as_str() == RuntimeId::SHELL;
        assert_eq!(package.is_none(), is_shell, "{}", entry.runtime_id);
        assert!(descriptor_digest.as_str().starts_with("sha256:"));
    }
    let shell = registry.resolve(&id("shell")).expect("shell resolves");
    assert!(shell.native().is_none());
    assert!(matches!(shell.program(), LaunchProgram::HostShell(_)));
}

#[test]
fn descriptor_digest_tracks_structural_launch_fields_only() {
    let digest = |registry: &RuntimeRegistry, name: &str| {
        registry
            .resolve(&id(name))
            .expect("resolves")
            .binding()
            .provenance
            .clone()
    };
    // The v0.34.2 built-ins, so an embedded descriptor sits next to the shell.
    let first = super::fixture::compiled_in_registry("/bin/sh");
    let second = super::fixture::compiled_in_registry("/usr/bin/fish");
    for name in ["shell", "hermes"] {
        // The host login shell is not part of the descriptor.
        assert_eq!(digest(&first, name), digest(&second, name), "{name}");
    }
    assert_ne!(digest(&first, "shell"), digest(&first, "hermes"));
    // The digest persisted sessions record (`crates/daemon-store/src/fixtures/schema-8/
    // metadata.jsonl`): a runtime without `[launch_env]` hashes to it.
    let BindingProvenance::Builtin {
        descriptor_digest, ..
    } = digest(&first, "shell")
    else {
        panic!("the shell is a built-in");
    };
    assert_eq!(
        descriptor_digest.as_str(),
        "sha256:5d05952fb8bd48c7ffb202c2c2ba7e47971dc5b9dc9c44151e17c629dedde38a"
    );
}

#[test]
fn descriptor_digest_changes_with_launch_fields() {
    let build = |program: &str, args: Vec<String>, prompt_arg: bool, name: &str| {
        RuntimeDefinition::new(DefinitionParts {
            display_name: name.to_owned(),
            program: LaunchProgram::Fixed(program.to_owned()),
            default_args: args,
            prompt_arg,
            ..builtin_parts()
        })
        .expect("valid")
        .binding()
        .clone()
    };
    let base = build("demo", Vec::new(), false, "Demo");
    assert_eq!(base, build("demo", Vec::new(), false, "Demo"));
    assert_eq!(
        base,
        build("demo", Vec::new(), false, "Renamed"),
        "display text is not structural"
    );
    assert_ne!(base, build("other", Vec::new(), false, "Demo"));
    assert_ne!(base, build("demo", vec!["--x".to_owned()], false, "Demo"));
    assert_ne!(base, build("demo", Vec::new(), true, "Demo"));

    // `[launch_env]` joins the digest only when it holds a pair.
    let with_env = |pairs: &[(&str, &str)]| {
        let declared = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        RuntimeDefinition::new_with_env(
            builtin_parts(),
            super::DescriptorLaunchEnv::new("demo", declared).expect("valid pairs"),
        )
        .expect("valid")
        .binding()
        .clone()
    };
    let plain = RuntimeDefinition::new(builtin_parts())
        .expect("valid")
        .binding()
        .clone();
    assert_eq!(plain, with_env(&[]));
    assert_ne!(plain, with_env(&[("DEMO_FLAG", "1")]));
    assert_ne!(
        with_env(&[("DEMO_FLAG", "1")]),
        with_env(&[("DEMO_FLAG", "0")])
    );
}

#[test]
fn resume_templates_cover_id_and_path_references() {
    let by_id = parse(&document(
        "supported = true\nreference_kind = \"id\"\nargs = [\"resume\", \"{reference}\"]",
        "supported = false",
    ))
    .expect("valid");
    let native = by_id.native().expect("resumable");
    assert_eq!(
        native
            .resume_argv(&SessionRef::id("abc").expect("id"))
            .expect("renders"),
        ["resume", "abc"]
    );

    let by_path = parse(&document(
        "supported = true\nreference_kind = \"path\"\nargs = [\"--transcript\", \"{reference}\"]",
        "supported = false",
    ))
    .expect("valid");
    let native = by_path.native().expect("resumable");
    assert_eq!(
        native
            .resume_argv(&SessionRef::path("/work/t.jsonl").expect("path"))
            .expect("renders"),
        ["--transcript", "/work/t.jsonl"]
    );
    let mismatch = native
        .resume_argv(&SessionRef::id("abc").expect("id"))
        .expect_err("an id is not a path reference");
    assert_eq!(mismatch.code, "native_reference_kind_mismatch");
}

#[test]
fn reference_slot_must_be_one_whole_token() {
    let resume = |args: &str| {
        parse(&document(
            &format!("supported = true\nreference_kind = \"id\"\nargs = {args}"),
            "supported = false",
        ))
        .expect_err("invalid template")
    };
    assert_eq!(
        resume("[\"--session={reference}\"]"),
        DefinitionError::Native {
            field: "resume.args",
            source: NativeLaunchError::BracesInLiteral { index: 0 }
        }
    );
    assert_eq!(
        resume("[\"{reference}\", \"{reference}\"]"),
        DefinitionError::Native {
            field: "resume.args",
            source: NativeLaunchError::DuplicateReference
        }
    );
    assert_eq!(
        resume("[\"resume\"]"),
        DefinitionError::Native {
            field: "resume.args",
            source: NativeLaunchError::MissingReference
        }
    );
    assert_eq!(
        resume("[\"\", \"{reference}\"]"),
        DefinitionError::Native {
            field: "resume.args",
            source: NativeLaunchError::EmptyLiteral { index: 0 }
        }
    );
}

#[test]
fn resume_table_must_be_consistent() {
    let field = |resume: &str, fork: &str| match parse(&document(resume, fork)) {
        Err(DefinitionError::Field { field, .. }) => field,
        other => panic!("expected a field error, got {other:?}"),
    };
    assert_eq!(
        field(
            "supported = false\nargs = [\"resume\", \"{reference}\"]",
            "supported = false"
        ),
        "resume"
    );
    assert_eq!(
        field("supported = true", "supported = false"),
        "resume.reference_kind"
    );
    assert_eq!(
        field(
            "supported = true\nreference_kind = \"id\"",
            "supported = false"
        ),
        "resume.args"
    );
}

#[test]
fn documents_are_strict() {
    let base = document("supported = false", "supported = false");
    parse(&base).expect("baseline is valid");
    for (from, to) in [
        ("schema = 1", "schema = 1\nextra = true"),
        ("[input]", "[input]\nunknown = 1"),
        ("name = \"Demo\"", "name = \"Demo\"\nenv = {}"),
    ] {
        assert!(
            matches!(
                parse(&base.replace(from, to)),
                Err(DefinitionError::Malformed { .. })
            ),
            "{to}"
        );
    }
    assert_eq!(
        parse(&base.replace("schema = 1", "schema = 2")).expect_err("rejected"),
        DefinitionError::UnsupportedSchema { found: 2 }
    );
    assert_eq!(
        parse(&base.replace("runtime_api = 1", "runtime_api = 9")).expect_err("rejected"),
        DefinitionError::UnsupportedRuntimeApi { found: 9 }
    );
    assert!(matches!(
        parse(&base.replace("id = \"demo\"", "id = \"Demo\"")),
        Err(DefinitionError::Identifier {
            field: "runtime.id",
            ..
        })
    ));
    assert!(matches!(
        parse(&base.replace("program = \"demo\"", "program = \"\"")),
        Err(DefinitionError::Field {
            field: "runtime.program",
            ..
        })
    ));
    assert_eq!(
        parse(&" ".repeat(super::MAX_DEFINITION_BYTES + 1)).expect_err("rejected"),
        DefinitionError::TooLarge
    );
    assert_eq!(
        RuntimeDefinition::from_toml(
            &base,
            |package| DefinitionOrigin::Builtin {
                package: Some(package)
            },
            |_| Err(DefinitionError::UnknownManifest),
        )
        .map(|_| ()),
        Err(DefinitionError::UnknownManifest)
    );
}

#[test]
fn registry_resolves_installed_runtimes_and_reports_missing_ones() {
    let registry = served_registry();
    assert_eq!(
        registry
            .resolve(&id("hermes"))
            .expect("installed")
            .display_name(),
        "Hermes Agent"
    );
    let error = registry.resolve(&id("absent")).expect_err("not installed");
    assert_eq!(
        error,
        protocol::ProtocolError::runtime_not_installed(&id("absent"))
    );
}

#[test]
fn the_official_core_packages_that_use_the_gate_load() {
    // The core Pi, Claude and Codex packages declare `authority_from` (Pi and
    // Claude also set `below_authority`) and list `program-status-gate-v1`,
    // so the gate in `manifest_covered` accepts them as shipped.
    for runtime in ["pi", "claude", "codex"] {
        let (descriptor, detect) = super::fixture::official_package_sources(runtime);
        let manifest = Manifest::parse_str(detect).expect("the detection manifest parses");
        RuntimeDefinition::from_toml(
            descriptor,
            |package| DefinitionOrigin::Package {
                package,
                digest: PackageDigest::parse(DIGEST).expect("valid digest"),
            },
            |_name| Ok(Arc::new(manifest)),
        )
        .unwrap_or_else(|error| panic!("{runtime} still loads: {error:?}"));
    }
}

#[test]
fn inventory_is_ordered_and_complete() {
    let inventory = served_registry().inventory();
    let ids: Vec<_> = inventory
        .iter()
        .map(|entry| entry.runtime_id.as_str())
        .collect();
    assert_eq!(ids, ["claude", "codex", "hermes", "shell"]);
    let mut reserved = RESERVED_RUNTIME_IDS;
    reserved.sort_unstable();
    assert_eq!(ids, reserved);
}

#[test]
fn reserved_ids_cannot_be_claimed_by_other_sources() {
    for reserved in RESERVED_RUNTIME_IDS {
        if reserved == RuntimeId::SHELL {
            // The shell cannot even be constructed from a package.
            continue;
        }
        let source = FixedSource {
            trust: SourceTrust::External,
            definitions: vec![package_definition(reserved)],
        };
        assert_eq!(
            RuntimeRegistry::from_sources(&[&source]).expect_err("reserved"),
            RegistryError::Reserved {
                runtime_id: id(reserved)
            }
        );
    }
    let source = FixedSource {
        trust: SourceTrust::External,
        definitions: vec![package_definition("acme")],
    };
    let registry = RuntimeRegistry::from_sources(&[&BuiltinSource::new("/bin/sh"), &source])
        .expect("a non-reserved id registers");
    registry.resolve(&id("acme")).expect("acme is registered");
    registry.resolve(&id("shell")).expect("shell is registered");
}

#[test]
fn an_official_source_takes_an_official_alias_over_from_the_built_in_in_any_order() {
    let official = || FixedSource {
        trust: SourceTrust::Official,
        definitions: vec![package_definition("hermes")],
    };
    // The v0.34.2 built-ins, the last release that compiled Hermes in.
    let builtin = super::fixture::CompiledInSource(BuiltinSource::new("/bin/sh"));
    let builtins = super::fixture::compiled_in_registry("/bin/sh").inventory();
    for sources in [
        [&builtin as &dyn RuntimeSource, &official()],
        [&official() as &dyn RuntimeSource, &builtin],
    ] {
        let registry = RuntimeRegistry::from_sources(&sources).expect("official takeover");
        assert!(matches!(
            registry
                .resolve(&id("hermes"))
                .expect("hermes")
                .binding()
                .provenance,
            BindingProvenance::Package { .. }
        ));
        for untouched in builtins
            .iter()
            .filter(|entry| entry.runtime_id.as_str() != "hermes")
        {
            assert!(
                matches!(
                    registry
                        .resolve(&untouched.runtime_id)
                        .expect("kept")
                        .binding()
                        .provenance,
                    BindingProvenance::Builtin { .. }
                ),
                "{}",
                untouched.runtime_id
            );
        }
        assert_eq!(registry.inventory().len(), builtins.len());
    }
}

#[test]
fn an_official_source_never_doubles_an_id_or_replaces_a_package() {
    let twice = FixedSource {
        trust: SourceTrust::Official,
        definitions: vec![package_definition("codex"), package_definition("codex")],
    };
    assert_eq!(
        RuntimeRegistry::from_sources(&[&BuiltinSource::new("/bin/sh"), &twice])
            .expect_err("two packages for one alias"),
        RegistryError::Duplicate {
            runtime_id: id("codex")
        }
    );
    let external = FixedSource {
        trust: SourceTrust::External,
        definitions: vec![package_definition("acme")],
    };
    let ordinary = FixedSource {
        trust: SourceTrust::Official,
        definitions: vec![package_definition("acme")],
    };
    assert_eq!(
        RuntimeRegistry::from_sources(&[&external, &ordinary])
            .expect_err("an official package cannot replace a package"),
        RegistryError::Duplicate {
            runtime_id: id("acme")
        }
    );
}

#[test]
fn provenance_must_match_source_trust() {
    let builtin_definition = builtin_registry("/bin/sh")
        .resolve(&id("shell"))
        .expect("shell")
        .as_ref()
        .clone();
    let external = FixedSource {
        trust: SourceTrust::External,
        definitions: vec![builtin_definition],
    };
    assert_eq!(
        RuntimeRegistry::from_sources(&[&external]).expect_err("mismatch"),
        RegistryError::ProvenanceMismatch {
            runtime_id: id("shell")
        }
    );
    let builtin = FixedSource {
        trust: SourceTrust::Builtin,
        definitions: vec![package_definition("acme")],
    };
    assert_eq!(
        RuntimeRegistry::from_sources(&[&builtin]).expect_err("mismatch"),
        RegistryError::ProvenanceMismatch {
            runtime_id: id("acme")
        }
    );
}

#[test]
fn duplicate_ids_are_rejected() {
    let first = FixedSource {
        trust: SourceTrust::External,
        definitions: vec![package_definition("acme")],
    };
    let second = FixedSource {
        trust: SourceTrust::External,
        definitions: vec![package_definition("acme")],
    };
    assert_eq!(
        RuntimeRegistry::from_sources(&[&first, &second]).expect_err("duplicate"),
        RegistryError::Duplicate {
            runtime_id: id("acme")
        }
    );
}

#[test]
fn definitions_reject_unsafe_launch_text() {
    let build = |name: &str, args: Vec<String>| {
        RuntimeDefinition::new(DefinitionParts {
            runtime_id: id("demo"),
            origin: DefinitionOrigin::Builtin {
                package: Some(package("pohunek.runtime.demo")),
            },
            display_name: name.to_owned(),
            program: LaunchProgram::Fixed("demo".to_owned()),
            default_args: args,
            input_rules: InputRules::unrestricted(false, Duration::ZERO),
            input_readiness: crate::agent::host::InputReadiness::BracketedPaste,
            submit_delay_configurable: false,
            manifest: shell_manifest(),
            native: None,
            prompt_arg: false,
            version_probe_parser: None,
            version_probe_policy: None,
            integration: None,
        })
    };
    build("Demo", Vec::new()).expect("baseline is valid");
    assert!(matches!(
        build("", Vec::new()),
        Err(DefinitionError::Field {
            field: "runtime.name",
            ..
        })
    ));
    assert!(matches!(
        build("Demo", vec!["bad\0arg".to_owned()]),
        Err(DefinitionError::Field {
            field: "runtime.args",
            ..
        })
    ));
    assert!(matches!(
        build("Demo", vec![String::new()]),
        Err(DefinitionError::Field {
            field: "runtime.args",
            ..
        })
    ));
    assert!(matches!(
        build("Demo", vec!["x".to_owned(); super::MAX_LAUNCH_ARGS + 1]),
        Err(DefinitionError::Field {
            field: "runtime.args",
            ..
        })
    ));
}

fn builtin_parts() -> DefinitionParts {
    DefinitionParts {
        runtime_id: id("demo"),
        origin: DefinitionOrigin::Builtin {
            package: Some(package("pohunek.runtime.demo")),
        },
        display_name: "Demo".to_owned(),
        program: LaunchProgram::Fixed("demo".to_owned()),
        default_args: Vec::new(),
        input_rules: InputRules::unrestricted(false, Duration::ZERO),
        input_readiness: crate::agent::host::InputReadiness::BracketedPaste,
        submit_delay_configurable: false,
        manifest: shell_manifest(),
        native: None,
        prompt_arg: false,
        version_probe_parser: None,
        version_probe_policy: None,
        integration: None,
    }
}

fn field_of(result: Result<RuntimeDefinition, DefinitionError>) -> (&'static str, &'static str) {
    match result {
        Err(DefinitionError::Field { field, reason }) => (field, reason),
        other => panic!("expected a field error, got {other:?}"),
    }
}

#[test]
fn fixed_programs_are_bare_names_or_absolute_paths() {
    let with_program = |program: &str| {
        RuntimeDefinition::new(DefinitionParts {
            program: LaunchProgram::Fixed(program.to_owned()),
            ..builtin_parts()
        })
    };
    for accepted in ["demo", "/usr/bin/demo", "demo.sh"] {
        with_program(accepted).expect(accepted);
    }
    for rejected in ["./demo", "bin/demo", "../demo", "a/"] {
        assert_eq!(
            field_of(with_program(rejected)).0,
            "runtime.program",
            "{rejected}"
        );
    }
    let toml = document("supported = false", "supported = false");
    parse(&toml.replace("program = \"demo\"", "program = \"bin/demo\"")).expect_err("relative");
    parse(&toml.replace("program = \"demo\"", "program = \"/opt/demo\"")).expect("absolute");
}

#[test]
fn malformed_documents_never_reflect_their_text() {
    let base = document("supported = false", "supported = false");
    let sentinel = "sentinel-secret-value";
    let cases = [
        base.replace("unrestricted", sentinel),
        base.replace("schema = 1", &format!("schema = 1\n\"{sentinel}\" = 1")),
        base.replace("name = \"Demo\"", &format!("name = {sentinel}")),
    ];
    for source in cases {
        let error = parse(&source).expect_err("malformed");
        assert!(
            matches!(error, DefinitionError::Malformed { .. }),
            "{error}"
        );
        for rendered in [error.to_string(), format!("{error:?}")] {
            assert!(!rendered.contains(sentinel), "{rendered}");
        }
    }
    let error = parse(&base.replace("unrestricted", "bogus")).expect_err("malformed");
    assert!(error.to_string().contains("line"), "{error}");
}

#[test]
fn submit_delay_must_be_exactly_representable() {
    let with_delay = |delay: Duration| {
        RuntimeDefinition::new(DefinitionParts {
            input_rules: InputRules::unrestricted(false, delay),
            input_readiness: crate::agent::host::InputReadiness::BracketedPaste,
            ..builtin_parts()
        })
    };
    let digest = |delay: Duration| {
        with_delay(delay)
            .expect("representable")
            .binding()
            .provenance
            .clone()
    };
    assert_ne!(
        digest(Duration::from_millis(150)),
        digest(Duration::from_millis(151))
    );
    for rejected in [
        Duration::from_micros(1500),
        Duration::from_nanos(1),
        Duration::new(u64::MAX, 0),
        Duration::new(u64::MAX / 1000 + 1, 0),
    ] {
        assert_eq!(
            field_of(with_delay(rejected)).0,
            "input.submit_delay",
            "{rejected:?}"
        );
    }
}

#[test]
fn native_templates_are_bounded_on_every_path() {
    let template = |count: usize, size: usize| {
        let mut tokens = vec!["x".repeat(size); count - 1];
        tokens.push("{reference}".to_owned());
        tokens
    };
    let parts_with = |resume: Vec<String>| {
        let native = NativeSessionLaunch::from_templates(crate::agent::SessionRefKind::Id, &resume)
            .expect("structurally valid template");
        RuntimeDefinition::new(DefinitionParts {
            native: Some(native),
            ..builtin_parts()
        })
    };
    parts_with(template(super::MAX_LAUNCH_ARGS, super::MAX_ARG_BYTES))
        .expect("boundary is accepted");
    assert_eq!(
        field_of(parts_with(template(super::MAX_LAUNCH_ARGS + 1, 1))),
        ("resume.args", "has too many arguments")
    );
    assert_eq!(
        field_of(parts_with(template(2, super::MAX_ARG_BYTES + 1))),
        ("resume.args", "has a token over 1024 bytes")
    );

    let toml_args = |count: usize| {
        let tokens: Vec<String> = template(count, 1)
            .iter()
            .map(|token| format!("\"{token}\""))
            .collect();
        parse(&document(
            &format!(
                "supported = true\nreference_kind = \"id\"\nargs = [{}]",
                tokens.join(", ")
            ),
            "supported = false",
        ))
    };
    toml_args(super::MAX_LAUNCH_ARGS).expect("boundary is accepted");
    assert_eq!(
        field_of(toml_args(super::MAX_LAUNCH_ARGS + 1)).0,
        "resume.args"
    );
}

#[test]
fn shell_and_package_identity_invariants_are_enforced() {
    let invariant = |parts: DefinitionParts| match RuntimeDefinition::new(parts) {
        Err(DefinitionError::Invariant(invariant)) => invariant,
        other => panic!("expected an invariant error, got {other:?}"),
    };
    let host_shell = || LaunchProgram::HostShell("/bin/sh".to_owned());
    let shell = |program: LaunchProgram, origin: DefinitionOrigin| DefinitionParts {
        runtime_id: id("shell"),
        origin,
        program,
        ..builtin_parts()
    };
    let packageless = || DefinitionOrigin::Builtin { package: None };

    // The valid shell shape is accepted.
    RuntimeDefinition::new(shell(host_shell(), packageless())).expect("valid shell");

    assert_eq!(
        invariant(DefinitionParts {
            program: host_shell(),
            ..builtin_parts()
        }),
        DefinitionInvariant::HostShellOnlyForShell
    );
    assert_eq!(
        invariant(DefinitionParts {
            program: host_shell(),
            origin: package_origin(),
            ..builtin_parts()
        }),
        DefinitionInvariant::HostShellOnlyForShell
    );
    assert_eq!(
        invariant(DefinitionParts {
            origin: packageless(),
            ..builtin_parts()
        }),
        DefinitionInvariant::BuiltinRequiresPackage
    );
    assert_eq!(
        invariant(shell(LaunchProgram::Fixed("sh".to_owned()), packageless())),
        DefinitionInvariant::ShellRequiresHostShell
    );
    assert_eq!(
        invariant(shell(host_shell(), package_origin())),
        DefinitionInvariant::ShellIsPackageless
    );
    assert_eq!(
        invariant(shell(
            host_shell(),
            DefinitionOrigin::Builtin {
                package: Some(package("pohunek.runtime.shell"))
            }
        )),
        DefinitionInvariant::ShellIsPackageless
    );
}

fn package_origin() -> DefinitionOrigin {
    DefinitionOrigin::Package {
        package: package("acme.runtime"),
        digest: PackageDigest::parse(DIGEST).expect("valid digest"),
    }
}

/// The built-in `name` of release v0.34.2, the last release that compiled
/// Codex, Claude and Hermes in, so a pin can name a built-in another runtime
/// source replaces.
fn builtin_definition(name: &str) -> Arc<RuntimeDefinition> {
    Arc::clone(
        super::fixture::compiled_in_registry("/bin/sh")
            .resolve(&id(name))
            .expect("built-in resolves"),
    )
}

#[test]
fn the_host_answers_unlaunchable_kinds_with_stable_distinct_errors() {
    let host = super::fixture::official_host();
    for kind in [
        RuntimeRef::shell(),
        RuntimeRef::codex(),
        RuntimeRef::claude(),
        RuntimeRef::hermes(),
    ] {
        host.resolve_ref(&kind).expect("a served kind resolves");
    }
    // A valid runtime id nothing backs is not installed; a value outside the
    // grammar is presentation-only.
    let uninstalled = host
        .resolve_ref(&RuntimeRef::from_wire("acme"))
        .expect_err("uninstalled runtime");
    assert_eq!(uninstalled.code, "runtime_not_installed");
    assert!(uninstalled.msg.contains("acme"));
    for historical in ["Acme Agent", "", "a/b"] {
        let error = host
            .resolve_ref(&RuntimeRef::from_wire(historical))
            .expect_err("historical value");
        assert_eq!(error.code, "agent_kind_unsupported", "{historical:?}");
        assert!(!error.msg.contains(historical) || historical.is_empty());
    }
}

#[test]
fn only_a_host_shell_runtime_launches_with_the_host_shell_arguments() {
    let args = vec!["-c".to_owned(), "exit 0".to_owned()];
    let host = RuntimeHost::from_host_environment().with_shell_command("/bin/sh", args.clone());
    let registry = served_registry();
    let launch_args = |name: &str| host.launch_args(registry.resolve(&id(name)).expect("served"));
    assert_eq!(launch_args("shell"), args);
    assert_eq!(launch_args("hermes"), vec!["chat".to_owned()]);
    assert!(launch_args("codex").is_empty());
}

#[test]
fn a_launch_pin_round_trips_and_a_missing_pin_is_unpinned() {
    #[derive(serde::Serialize, serde::Deserialize)]
    struct Holder {
        #[serde(default, skip_serializing_if = "LaunchPin::is_unpinned")]
        pin: LaunchPin,
    }
    let unpinned: Holder = serde_json::from_str("{}").expect("absent pin parses");
    assert_eq!(unpinned.pin, LaunchPin::Unpinned);
    assert_eq!(serde_json::to_string(&unpinned).expect("serialize"), "{}");

    let pinned = Holder {
        pin: builtin_definition("hermes").launch_pin(),
    };
    let json = serde_json::to_string(&pinned).expect("serialize");
    let back: Holder = serde_json::from_str(&json).expect("round trip");
    assert_eq!(back.pin, pinned.pin);
    assert_eq!(
        back.pin
            .binding()
            .map(|binding| binding.runtime_id.as_str()),
        Some("hermes")
    );
}

#[test]
fn an_unpinned_snapshot_resumes_only_through_a_builtin_definition() {
    check_pin(&LaunchPin::Unpinned, &builtin_definition("hermes")).expect("built-in serves");
    let error = check_pin(&LaunchPin::Unpinned, &package_definition("acme"))
        .expect_err("a package definition cannot vouch for an unpinned snapshot");
    assert_eq!(error.code, "runtime_not_installed");
}

#[test]
fn a_pin_needs_the_same_runtime_from_the_same_origin() {
    let hermes = builtin_definition("hermes");
    let shell = builtin_definition("shell");
    let pin = hermes.launch_pin();
    check_pin(&pin, &hermes).expect("the frozen definition serves its pin");
    assert_eq!(
        check_pin(&pin, &shell).expect_err("another runtime").code,
        "runtime_not_installed"
    );
    let takeover =
        check_pin(&pin, &package_definition("hermes")).expect_err("a package replacing a built-in");
    assert_eq!(takeover.code, "runtime_served_by_package");
    assert!(takeover
        .recover
        .is_some_and(|hint| hint.contains("pohunek session new --agent hermes")));
    assert_eq!(
        check_pin(&LaunchPin::Unpinned, &package_definition("hermes"))
            .expect_err("a package serving the id of an unpinned snapshot")
            .code,
        "runtime_served_by_package"
    );

    let package = package_definition("acme");
    let package_pin = package.launch_pin();
    check_pin(&package_pin, &package).expect("same package serves");
    assert_eq!(
        check_pin(&package_pin, &builtin_definition("hermes"))
            .expect_err("a built-in replacing a package")
            .code,
        "runtime_not_installed"
    );
    let other_digest = RuntimeDefinition::new(DefinitionParts {
        runtime_id: id("acme"),
        origin: DefinitionOrigin::Package {
            package: package_pin
                .binding()
                .and_then(|binding| match &binding.provenance {
                    BindingProvenance::Package { package, .. } => Some(package.clone()),
                    BindingProvenance::Builtin { .. } => None,
                })
                .expect("package pin"),
            digest: PackageDigest::parse(
                "sha256:3333333333333333333333333333333333333333333333333333333333333333",
            )
            .expect("valid digest"),
        },
        display_name: "Acme".to_owned(),
        program: LaunchProgram::Fixed("acme".to_owned()),
        default_args: Vec::new(),
        input_rules: InputRules::unrestricted(false, Duration::ZERO),
        input_readiness: crate::agent::host::InputReadiness::BracketedPaste,
        submit_delay_configurable: false,
        manifest: shell_manifest(),
        native: None,
        prompt_arg: false,
        version_probe_parser: None,
        version_probe_policy: None,
        integration: None,
    })
    .expect("valid package definition");
    assert_eq!(
        check_pin(&package_pin, &other_digest)
            .expect_err("a different archive")
            .code,
        "runtime_not_installed"
    );
}

#[cfg(unix)]
mod launch_validation {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn executable(dir: &std::path::Path, body: &str) -> String {
        let path = dir.join("agent");
        std::fs::write(&path, body).expect("write executable");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("set executable mode");
        path.display().to_string()
    }

    #[test]
    fn a_parser_the_daemon_does_not_provide_is_refused() {
        let unknown = RuntimeDefinition::new(DefinitionParts {
            runtime_id: id("acme"),
            origin: DefinitionOrigin::Package {
                package: package("acme.runtime"),
                digest: PackageDigest::parse(DIGEST).expect("valid digest"),
            },
            display_name: "Acme".to_owned(),
            program: LaunchProgram::Fixed("acme".to_owned()),
            default_args: Vec::new(),
            input_rules: InputRules::unrestricted(false, Duration::ZERO),
            input_readiness: crate::agent::host::InputReadiness::BracketedPaste,
            submit_delay_configurable: false,
            manifest: shell_manifest(),
            native: None,
            prompt_arg: false,
            version_probe_parser: Some(
                super::super::HandlerId::parse("acme-v1", "test").expect("handler id"),
            ),
            version_probe_policy: None,
            integration: None,
        })
        .expect("valid package definition");
        let dir = crate::test_support::scoped_dir("pohunek-launch-validation-");
        let acme = executable(&dir, "#!/bin/sh\necho 'acme 1.0.0'\n");
        let base = crate::runtime::environment::base_environment(
            pohunek_worker_protocol::DEFAULT_ENVIRONMENT_ALLOWLIST,
            &crate::runtime::environment::EnvironmentSource::Process,
        )
        .expect("the default allowlist builds");
        let environment = ProbeEnvironment::for_launch(
            &base,
            &[],
            crate::agent::process_search_path().as_deref(),
        );
        let error = validate_launch_runtime(&unknown, Spawn::Program(&acme), &environment)
            .expect_err("unknown parser");
        assert_eq!(error.code, "agent_runtime_unsupported");
    }
}

const ID_RESUME: &str =
    "supported = true\nreference_kind = \"id\"\nargs = [\"--session\", \"{reference}\"]";
const ASSIGNED_NONE_CHECK: &str = "strategy = \"assigned\"\nlaunch_args = [\"--session-id\", \"{reference}\"]\n\n[native_reference.existence]\ncheck = \"none\"";

fn native_reference_error(
    resume: &str,
    fork: &str,
    native_reference: &str,
) -> NativeReferenceError {
    match parse(&document_with(resume, fork, native_reference)) {
        Err(DefinitionError::NativeReference(error)) => error,
        other => panic!("expected a native_reference error, got {other:?}"),
    }
}

#[test]
fn reserved_runtimes_declare_their_native_reference_strategy() {
    let registry = served_registry();
    for (runtime, strategy) in [
        ("shell", NativeReferenceStrategy::None),
        ("codex", NativeReferenceStrategy::Hook),
        ("claude", NativeReferenceStrategy::Hook),
        ("hermes", NativeReferenceStrategy::Hook),
    ] {
        let definition = registry.resolve(&id(runtime)).expect("served");
        assert_eq!(
            definition.native_reference_strategy(),
            strategy,
            "{runtime}"
        );
        assert!(
            definition
                .native()
                .is_none_or(|native| native.assigned().is_none()),
            "{runtime} does not assign a reference"
        );
    }
}

#[test]
fn the_three_strategies_resolve_to_their_launch_shape() {
    let none = parse(&document_with(
        "supported = false",
        "supported = false",
        "strategy = \"none\"",
    ))
    .expect("none");
    assert_eq!(
        none.native_reference_strategy(),
        NativeReferenceStrategy::None
    );
    assert!(none.native().is_none());

    let hook = parse(&document_with(
        ID_RESUME,
        "supported = false",
        "strategy = \"hook\"",
    ))
    .expect("hook");
    assert_eq!(
        hook.native_reference_strategy(),
        NativeReferenceStrategy::Hook
    );

    let assigned = parse(&document_with(
        ID_RESUME,
        "supported = false",
        ASSIGNED_NONE_CHECK,
    ))
    .expect("assigned");
    assert_eq!(
        assigned.native_reference_strategy(),
        NativeReferenceStrategy::Assigned
    );
    let reference = SessionRef::id("abc").expect("id");
    let native = assigned.native().expect("resumable");
    assert_eq!(
        native.assigned().expect("assigned").launch_argv(&reference),
        ["--session-id", "abc"]
    );
    assert_eq!(
        native.resume_argv(&reference).expect("renders"),
        ["--session", "abc"]
    );
}

#[test]
fn the_strategy_is_mandatory_and_strict() {
    let base = document(ID_RESUME, "supported = false");
    parse(&base).expect("baseline is valid");
    let without = base.replace("\n[native_reference]\nstrategy = \"hook\"\n", "\n");
    assert!(matches!(
        parse(&without),
        Err(DefinitionError::Malformed { .. })
    ));
    for bad in ["strategy = \"guess\"", "strategy = \"hook\"\nextra = 1", ""] {
        assert!(
            matches!(
                parse(&document_with(ID_RESUME, "supported = false", bad)),
                Err(DefinitionError::Malformed { .. })
            ),
            "{bad}"
        );
    }
}

#[test]
fn a_strategy_must_agree_with_the_resume_table() {
    assert_eq!(
        native_reference_error(ID_RESUME, "supported = false", "strategy = \"none\""),
        NativeReferenceError::NoneRequiresNoResume
    );
    assert_eq!(
        native_reference_error(
            "supported = false",
            "supported = false",
            "strategy = \"hook\""
        ),
        NativeReferenceError::HookRequiresResume
    );
    assert_eq!(
        native_reference_error(
            "supported = false",
            "supported = false",
            ASSIGNED_NONE_CHECK
        ),
        NativeReferenceError::AssignedRequiresResume
    );
}

#[test]
fn an_assigned_reference_must_be_an_id_with_a_template_and_an_explicit_check() {
    assert_eq!(
        native_reference_error(
            "supported = true\nreference_kind = \"path\"\nargs = [\"--session\", \"{reference}\"]",
            "supported = false",
            ASSIGNED_NONE_CHECK
        ),
        NativeReferenceError::AssignedRequiresIdReference
    );
    assert_eq!(
        native_reference_error(
            ID_RESUME,
            "supported = false",
            "strategy = \"assigned\"\n\n[native_reference.existence]\ncheck = \"none\""
        ),
        NativeReferenceError::AssignedRequiresLaunchArgs
    );
    assert_eq!(
        native_reference_error(
            ID_RESUME,
            "supported = false",
            "strategy = \"assigned\"\nlaunch_args = [\"--session-id\", \"{reference}\"]"
        ),
        NativeReferenceError::AssignedRequiresExistence
    );
    for (tokens, expected) in [
        ("[\"--session-id\"]", NativeLaunchError::MissingReference),
        (
            "[\"--session-id={reference}\"]",
            NativeLaunchError::BracesInLiteral { index: 0 },
        ),
        (
            "[\"{reference}\", \"{reference}\"]",
            NativeLaunchError::DuplicateReference,
        ),
        ("[]", NativeLaunchError::EmptyTemplate),
    ] {
        let body = format!(
            "strategy = \"assigned\"\nlaunch_args = {tokens}\n\n[native_reference.existence]\ncheck = \"none\""
        );
        assert_eq!(
            native_reference_error(ID_RESUME, "supported = false", &body),
            NativeReferenceError::LaunchArgs(expected),
            "{tokens}"
        );
    }
    let bad_check = "strategy = \"assigned\"\nlaunch_args = [\"--session-id\", \"{reference}\"]\n\n[native_reference.existence]\ncheck = \"file\"\nroot_home = \"..\"\nfile_name = \"{reference}\"\nname_match = \"exact\"\nmax_depth = 0";
    assert!(matches!(
        native_reference_error(ID_RESUME, "supported = false", bad_check),
        NativeReferenceError::Existence(error) if error.field() == "root_home"
    ));
}

#[test]
fn launch_templates_require_assigned_strategy_and_none_rejects_a_check() {
    for strategy in ["none", "hook"] {
        let resume = if strategy == "none" {
            "supported = false"
        } else {
            ID_RESUME
        };
        assert_eq!(
            native_reference_error(
                resume,
                "supported = false",
                &format!("strategy = \"{strategy}\"\nlaunch_args = [\"{{reference}}\"]")
            ),
            NativeReferenceError::UnexpectedField {
                field: "launch_args"
            }
        );
    }
    // A `none` runtime verifies nothing, so an existence check is stray data.
    assert_eq!(
        native_reference_error(
            "supported = false",
            "supported = false",
            "strategy = \"none\"\n\n[native_reference.existence]\ncheck = \"none\""
        ),
        NativeReferenceError::UnexpectedField { field: "existence" }
    );
}

#[test]
fn an_assigned_launch_template_is_bounded_like_the_other_templates() {
    let many = vec!["\"--x\""; super::MAX_LAUNCH_ARGS].join(", ");
    let body = format!(
        "strategy = \"assigned\"\nlaunch_args = [{many}, \"{{reference}}\"]\n\n[native_reference.existence]\ncheck = \"none\""
    );
    assert_eq!(
        parse(&document_with(ID_RESUME, "supported = false", &body)).expect_err("too many"),
        DefinitionError::Field {
            field: "native_reference.launch_args",
            reason: "has too many arguments"
        }
    );
    let long = "x".repeat(super::MAX_ARG_BYTES + 1);
    let body = format!(
        "strategy = \"assigned\"\nlaunch_args = [\"{long}\", \"{{reference}}\"]\n\n[native_reference.existence]\ncheck = \"none\""
    );
    assert_eq!(
        parse(&document_with(ID_RESUME, "supported = false", &body)).expect_err("oversized"),
        DefinitionError::Field {
            field: "native_reference.launch_args",
            reason: "has a token over 1024 bytes"
        }
    );
}

#[test]
fn the_descriptor_digest_covers_the_assignment_and_ignores_hook_runtimes() {
    let build = |resume: &str, native_reference: &str| {
        RuntimeDefinition::from_toml(
            &document_with(resume, "supported = false", native_reference),
            |package| DefinitionOrigin::Builtin {
                package: Some(package),
            },
            |_name| Ok(shell_manifest()),
        )
        .expect("valid")
        .binding()
        .clone()
    };
    let hook = build(ID_RESUME, "strategy = \"hook\"");
    let assigned = build(ID_RESUME, ASSIGNED_NONE_CHECK);
    let other_template = build(
        ID_RESUME,
        &ASSIGNED_NONE_CHECK.replace("--session-id", "--id"),
    );
    assert_ne!(hook, assigned);
    assert_ne!(assigned, other_template);
}

fn integration_document(integration: &str) -> String {
    format!(
        "{}\n[integration]\n{integration}\n",
        document_with(ID_RESUME, "supported = false", "strategy = \"hook\"")
    )
}

fn integration_field_error(integration: &str) -> &'static str {
    match parse(&integration_document(integration)) {
        Err(DefinitionError::Field { field, .. }) => field,
        other => panic!("expected a field error, got {other:?}"),
    }
}

#[test]
fn a_descriptor_names_its_handler_and_a_hook_schema_the_handler_supports() {
    let definition = parse(&integration_document(
        "handler = \"codex-hook-v1\"\nhook_schema = \"identity-subagent-v1\"",
    ))
    .expect("a supported pair");
    assert_eq!(
        definition.integration_handler().map(HandlerId::as_str),
        Some("codex-hook-v1")
    );
    assert_eq!(
        definition.hook_schema().map(|schema| schema.id),
        Some("identity-subagent-v1")
    );

    let hermes = parse(&integration_document(
        "handler = \"hermes-hook-v1\"\nhook_schema = \"identity-v1\"",
    ))
    .expect("the identity schema pairs with its handler");
    assert!(hermes
        .hook_schema()
        .is_some_and(|schema| !schema.allows(pohunek_worker_protocol::HookAction::SubagentStart)));
}

#[test]
fn an_unknown_hook_schema_or_handler_is_refused() {
    assert_eq!(
        integration_field_error("handler = \"codex-hook-v1\"\nhook_schema = \"identity-v9\""),
        "integration.hook_schema"
    );
    assert_eq!(
        integration_field_error("handler = \"acme-hook-v1\"\nhook_schema = \"identity-v1\""),
        "integration.handler"
    );
}

#[test]
fn a_handler_and_schema_pair_the_handler_does_not_support_is_refused() {
    assert_eq!(
        integration_field_error(
            "handler = \"hermes-hook-v1\"\nhook_schema = \"identity-subagent-v1\""
        ),
        "integration.hook_schema"
    );
    assert_eq!(
        integration_field_error("handler = \"codex-hook-v1\"\nhook_schema = \"identity-v1\""),
        "integration.hook_schema"
    );
}

#[test]
fn an_integration_without_its_hook_schema_or_handler_is_malformed() {
    for integration in [
        "handler = \"codex-hook-v1\"",
        "hook_schema = \"identity-v1\"",
        "handler = \"codex-hook-v1\"\nhook_schema = \"identity-v1\"\nasset = \"x\"",
    ] {
        assert!(
            matches!(
                parse(&integration_document(integration)),
                Err(DefinitionError::Malformed { .. })
            ),
            "{integration}"
        );
    }
}

#[test]
fn only_the_builtin_shell_may_name_a_schema_without_a_handler() {
    let handlerless = Integration::new(None, "identity-v1").expect("a registered schema");
    let result = RuntimeDefinition::new(DefinitionParts {
        runtime_id: id("acme"),
        origin: DefinitionOrigin::Package {
            package: package("acme.runtime"),
            digest: PackageDigest::parse(DIGEST).expect("valid digest"),
        },
        display_name: "Acme".to_owned(),
        program: LaunchProgram::Fixed("acme".to_owned()),
        default_args: Vec::new(),
        input_rules: InputRules::unrestricted(false, Duration::ZERO),
        input_readiness: crate::agent::host::InputReadiness::BracketedPaste,
        submit_delay_configurable: false,
        manifest: shell_manifest(),
        native: None,
        prompt_arg: false,
        version_probe_parser: None,
        version_probe_policy: None,
        integration: Some(handlerless),
    });
    assert!(matches!(
        result,
        Err(DefinitionError::Invariant(
            DefinitionInvariant::HookSchemaRequiresHandler
        ))
    ));
}

#[test]
fn reserved_runtimes_resolve_their_hook_schema() {
    let registry = served_registry();
    for (runtime, schema) in [
        ("shell", "identity-subagent-v1"),
        ("codex", "identity-subagent-v1"),
        ("claude", "identity-subagent-v1"),
        ("hermes", "identity-v1"),
    ] {
        let definition = registry.resolve(&id(runtime)).expect("served");
        assert_eq!(
            definition.hook_schema().map(|schema| schema.id),
            Some(schema),
            "{runtime}"
        );
    }
    assert!(package_definition("acme").hook_schema().is_none());
}

#[test]
fn the_reserved_runtimes_declare_their_config_homes() {
    let host = super::fixture::official_host();
    let declared = |id: &str| {
        host.resolve_ref(&protocol::RuntimeRef::from_wire(id))
            .expect("a served runtime")
            .config_home()
            .map(|home| (home.env().to_owned(), home.default_relative().to_owned()))
    };

    assert_eq!(
        declared("claude"),
        Some(("CLAUDE_CONFIG_DIR".to_owned(), ".claude".to_owned()))
    );
    assert_eq!(
        declared("codex"),
        Some(("CODEX_HOME".to_owned(), ".codex".to_owned()))
    );
    assert_eq!(declared("hermes"), None);
    assert_eq!(declared("shell"), None);
}

#[test]
fn the_pi_launch_handler_needs_its_runtime_feature() {
    let base = super::fixture::pi_shaped_document(
        std::path::Path::new("/usr/bin/pi"),
        super::fixture::PI_SHAPED_NO_CHECK,
    );
    let integration =
        "\n[integration]\nhandler = \"pi-launch-hook-v1\"\nhook_schema = \"identity-prompt-v1\"\n";
    let ungated = format!("{base}{integration}");
    assert_eq!(
        parse(&ungated).expect_err("the handler is gated"),
        DefinitionError::FeatureNotRequired {
            key: "integration.handler",
            feature: "integration-pi-launch-hook-v1",
        }
    );
    let gated = ungated.replace(
        "runtime_api = 1",
        "runtime_api = 1\nrequires = [\"integration-pi-launch-hook-v1\"]",
    );
    parse(&gated).expect("the feature admits the handler");
}

#[test]
fn only_a_handler_that_acts_on_the_home_needs_a_config_home() {
    let pi_host = super::fixture::pi_shaped_integration_host_with_homes(
        std::path::Path::new("/usr/bin/pi"),
        "pi-launch-hook-v1",
        "identity-prompt-v1",
        "\"integration-pi-launch-hook-v1\"",
        &[("pi", "")],
    );
    let pi_registry = pi_host.registry();
    let pi = pi_registry
        .definitions()
        .find(|definition| definition.runtime_id().as_str() == "pi")
        .expect("the Pi fixture definition");
    let claude_host = super::fixture::official_host();
    let claude_registry = claude_host.registry();
    let claude = claude_registry
        .definitions()
        .find(|definition| definition.runtime_id().as_str() == "claude")
        .expect("the Claude fixture definition");

    assert!(!crate::integration::handler_uses_config_home(pi));
    assert!(crate::integration::handler_uses_config_home(claude));
}

/// A package descriptor's `[input] startup_grace_ms` is a whole positive
/// number of milliseconds no longer than the host accepts for its own grace;
/// anything else refuses the descriptor.
#[test]
fn a_descriptor_startup_grace_is_bounded_like_the_host_grace() {
    let document = super::fixture::pi_shaped_document(
        std::path::Path::new("/usr/bin/pi"),
        super::fixture::PI_SHAPED_NO_CHECK,
    );
    let parse = |grace: &str| {
        RuntimeDefinition::from_toml(
            &document.replace(
                "text_policy = \"unrestricted\"",
                &format!("text_policy = \"unrestricted\"\nstartup_grace_ms = {grace}"),
            ),
            |package| DefinitionOrigin::Package {
                package,
                digest: PackageDigest::parse(super::fixture::PACKAGE_DIGEST).expect("valid digest"),
            },
            |_name| Ok(Arc::new(generic_shell_manifest().clone())),
        )
    };
    assert_eq!(
        parse("30000").expect("a bounded grace").startup_grace(),
        Some(Duration::from_secs(30))
    );
    let longest = pohunek_service_config::MAX_DEADLINE.as_millis();
    for invalid in ["0".to_owned(), (longest + 1).to_string()] {
        assert!(
            matches!(
                parse(&invalid),
                Err(DefinitionError::Field {
                    field: "input.startup_grace_ms",
                    ..
                })
            ),
            "{invalid}"
        );
    }
    let undeclared = super::fixture::pi_shaped_definition(
        std::path::Path::new("/usr/bin/pi"),
        super::fixture::PI_SHAPED_NO_CHECK,
    );
    assert_eq!(undeclared.startup_grace(), None);
}

const GATED_FEATURES: &[RuntimeFeature] = &[
    RuntimeFeature {
        id: "fixture-ready-v1",
        since: "0.38.0",
    },
    RuntimeFeature {
        id: "fixture-other-v1",
        since: "0.38.0",
    },
];
const GATES: &[FeatureGate] = &[
    FeatureGate {
        feature: "fixture-ready-v1",
        rule: GateRule::Value("input.ready", "screen_idle"),
    },
    FeatureGate {
        feature: "fixture-other-v1",
        rule: GateRule::Key("input.startup_grace_ms"),
    },
];
const GATED: FeatureTables<'static> = FeatureTables {
    features: GATED_FEATURES,
    gates: GATES,
};

/// The baseline document with `lines` added at the top level and the
/// `[input]` table extended by `input`.
fn gated_document(top: &str, input: &str) -> String {
    let base = document("supported = false", "supported = false");
    base.replace("runtime_api = 1", &format!("runtime_api = 1\n{top}"))
        .replace("[input]", &format!("[input]\n{input}"))
}

#[test]
fn gated_value_needs_its_required_feature() {
    let screen_idle = "ready = \"screen_idle\"";
    let refused = DefinitionError::FeatureNotRequired {
        key: "input.ready",
        feature: "fixture-ready-v1",
    };
    assert_eq!(
        parse_with(&gated_document("", screen_idle), &GATED).expect_err("refused"),
        refused
    );
    assert_eq!(
        parse_with(
            &gated_document("requires = [\"fixture-other-v1\"]", screen_idle),
            &GATED
        )
        .expect_err("another feature does not cover it"),
        refused
    );
    let covered = parse_with(
        &gated_document("requires = [\"fixture-ready-v1\"]", screen_idle),
        &GATED,
    );
    assert!(covered.is_ok(), "{covered:?}");
    let other_value = parse_with(&gated_document("", "ready = \"bracketed_paste\""), &GATED);
    assert!(other_value.is_ok(), "{other_value:?}");
}

#[test]
fn gated_key_needs_its_required_feature() {
    let key = "startup_grace_ms = 1";
    let refused = DefinitionError::FeatureNotRequired {
        key: "input.startup_grace_ms",
        feature: "fixture-other-v1",
    };
    assert_eq!(
        parse_with(&gated_document("", key), &GATED).expect_err("refused"),
        refused
    );
    assert_eq!(
        parse_with(
            &gated_document("requires = [\"fixture-ready-v1\"]", key),
            &GATED
        )
        .expect_err("another feature does not cover it"),
        refused
    );
    let covered = parse_with(
        &gated_document("requires = [\"fixture-other-v1\"]", key),
        &GATED,
    );
    assert!(covered.is_ok(), "{covered:?}");
    parse_with(&gated_document("", ""), &GATED).expect("no gated key");
}

#[test]
fn requires_is_accepted_without_a_gated_key_and_refused_when_unknown() {
    let listed = gated_document("requires = [\"fixture-ready-v1\"]", "");
    parse_with(&listed, &GATED).expect("a feature the descriptor does not use");
    assert_eq!(
        parse(&gated_document("requires = [\"input-readiness-v2\"]", ""))
            .expect_err("the production table is empty"),
        DefinitionError::FeatureUnsupported {
            feature: "input-readiness-v2".to_owned(),
            core: crate::DAEMON_VERSION,
        }
    );
    let message = parse(&gated_document("requires = [\"input-readiness-v2\"]", ""))
        .expect_err("refused")
        .to_string();
    assert!(message.contains("input-readiness-v2"), "{message}");
    assert!(message.contains(crate::DAEMON_VERSION), "{message}");
}

#[test]
fn unknown_feature_wins_over_a_key_this_core_cannot_parse() {
    let document = gated_document("requires = [\"later-v1\"]\nlater_key = 1", "");
    assert!(matches!(
        parse(&document),
        Err(DefinitionError::FeatureUnsupported { .. })
    ));
    let without = gated_document("later_key = 1", "");
    assert!(matches!(
        parse(&without),
        Err(DefinitionError::Malformed { .. })
    ));
}

#[test]
fn requires_of_the_wrong_type_is_malformed() {
    assert!(matches!(
        parse(&gated_document("requires = \"fixture-ready-v1\"", "")),
        Err(DefinitionError::Malformed { .. })
    ));
    assert!(matches!(
        parse(&gated_document("requires = [1]", "")),
        Err(DefinitionError::Malformed { .. })
    ));
}

#[test]
fn legacy_base_runtime_ids_are_reserved() {
    for id in pohunek_daemon_store::LEGACY_BASE_RUNTIME_IDS {
        assert!(
            RESERVED_RUNTIME_IDS.contains(&id),
            "{id} must name its own base only while it is a reserved runtime id"
        );
    }
}
