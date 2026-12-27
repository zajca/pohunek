//! Login route matching, header filtering and the atomic 0600 login store.

use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use pohunek_sandbox::login::{
    filter_request_headers, is_dropped_request_header, list, read, remove, request_header_allowed,
    write, AuthHeader, Grant, LoginError, LoginFile, Protocol, RouteDecision, RouteMatcher,
    SandboxSecret, Source,
};

fn secret() -> SandboxSecret {
    SandboxSecret::new("sk-test-0123456789abcdef").expect("valid test secret")
}

fn login(name: &str) -> LoginFile {
    LoginFile {
        format: 1,
        id: format!("id-{name}"),
        name: name.to_owned(),
        source: Source::ApiKey,
        protocol: Protocol::Responses,
        origin: "https://api.example.test".to_owned(),
        base_path: "/v1".to_owned(),
        extra_paths: Vec::new(),
        addresses: vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))],
        auth: AuthHeader::Default,
        models: vec!["model-test".to_owned()],
        secret: Some(secret()),
        created_at: "2026-12-24T13:05:00Z".to_owned(),
        acknowledgement: None,
        #[cfg(feature = "stand-in-origins")]
        test_origin: None,
        #[cfg(feature = "stand-in-origins")]
        test_ca: None,
    }
}

fn build_matcher(source: Source, protocol: Protocol, auth: AuthHeader) -> RouteMatcher {
    RouteMatcher::compile(source, protocol, auth).expect("compiled matcher")
}

fn assert_allowed(matcher: &RouteMatcher, method: &str, target: &str, template: &str) {
    match matcher.classify(method, target) {
        RouteDecision::Allowed(route) => assert_eq!(route.template, template, "{method} {target}"),
        other => panic!("{method} {target} should be allowed, got {other:?}"),
    }
}

fn assert_forbidden(matcher: &RouteMatcher, method: &str, target: &str) {
    assert_eq!(
        matcher.classify(method, target),
        RouteDecision::Forbidden,
        "{method} {target} should be forbidden"
    );
}

fn write_raw(dir: &Path, name: &str, value: &serde_json::Value, mode: u32) -> PathBuf {
    let path = dir.join(format!("{name}.json"));
    fs::write(&path, serde_json::to_vec(value).expect("json")).expect("write raw");
    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("mode");
    path
}

#[test]
fn routes_match_methods_and_raw_targets_byte_for_byte() {
    let matcher = build_matcher(Source::ApiKey, Protocol::Responses, AuthHeader::Default);
    assert_allowed(&matcher, "POST", "/v1/responses", "/v1/responses");
    assert_allowed(&matcher, "GET", "/v1/models", "/v1/models");
    for (method, target) in [
        ("post", "/v1/responses"),
        ("GET", "/v1/responses"),
        ("POST", "/v1/models"),
        ("POST", "/v1/%72esponses"),
        ("POST", "/v1//responses"),
        ("POST", "/v1/./responses"),
        ("POST", "/v1/x/../responses"),
        ("POST", "/v1/responses/"),
        ("POST", "/v1/responses?beta=true"),
        ("GET", "/v1/models?limit=1"),
        ("POST", "/v1/responses#fragment"),
    ] {
        assert_forbidden(&matcher, method, target);
    }

    let chat = build_matcher(Source::ApiKey, Protocol::Chat, AuthHeader::Default);
    assert_allowed(
        &chat,
        "POST",
        "/v1/chat/completions",
        "/v1/chat/completions",
    );
    assert_allowed(&chat, "GET", "/v1/models", "/v1/models");
    assert_forbidden(&chat, "POST", "/v1/chat/completion");
    assert_forbidden(&chat, "GET", "/v1/chat/completions");
}

#[test]
fn anthropic_routes_and_claude_subscription_restriction() {
    let anthropic = build_matcher(Source::ApiKey, Protocol::Anthropic, AuthHeader::Default);
    assert_eq!(anthropic.credential_header(), "x-api-key");
    assert_allowed(&anthropic, "POST", "/v1/messages", "/v1/messages");
    assert_allowed(
        &anthropic,
        "POST",
        "/v1/messages?beta=true",
        "/v1/messages?beta=true",
    );
    assert_allowed(
        &anthropic,
        "POST",
        "/v1/messages/count_tokens",
        "/v1/messages/count_tokens",
    );
    assert_allowed(
        &anthropic,
        "POST",
        "/v1/messages/count_tokens?beta=true",
        "/v1/messages/count_tokens?beta=true",
    );
    assert_allowed(&anthropic, "GET", "/v1/models", "/v1/models");
    assert_forbidden(&anthropic, "POST", "/v1/messages?beta=false");
    assert_forbidden(&anthropic, "POST", "/v1/messages?beta=true&x=1");
    assert_forbidden(&anthropic, "GET", "/v1/messages");
    assert_forbidden(&anthropic, "POST", "/v1/%6dessages?beta=true");

    let subscription = build_matcher(
        Source::ClaudeSubscription,
        Protocol::Anthropic,
        AuthHeader::Default,
    );
    assert_eq!(subscription.credential_header(), "authorization");
    assert_allowed(
        &subscription,
        "POST",
        "/v1/messages?beta=true",
        "/v1/messages?beta=true",
    );
    assert_allowed(
        &subscription,
        "POST",
        "/v1/messages/count_tokens?beta=true",
        "/v1/messages/count_tokens?beta=true",
    );
    for target in [
        "/v1/messages",
        "/v1/messages/count_tokens",
        "/v1/messages?beta=false",
        "/v1/models",
    ] {
        assert_forbidden(&subscription, "POST", target);
    }
    let error = RouteMatcher::compile(
        Source::ClaudeSubscription,
        Protocol::Responses,
        AuthHeader::Default,
    )
    .expect_err("subscription only serves Anthropic");
    assert!(
        matches!(error, LoginError::InvalidSourceProtocol),
        "{error:?}"
    );
    assert_eq!(
        build_matcher(Source::ApiKey, Protocol::Anthropic, AuthHeader::Bearer).credential_header(),
        "authorization"
    );
    assert_eq!(
        build_matcher(Source::ApiKey, Protocol::Gemini, AuthHeader::Default).credential_header(),
        "x-goog-api-key"
    );
}

#[test]
fn gemini_model_segment_is_bounded_and_rejects_dots() {
    let gemini = build_matcher(Source::ApiKey, Protocol::Gemini, AuthHeader::Default);
    assert_allowed(
        &gemini,
        "POST",
        "/v1beta/models/gemini-2.5-flash:generateContent",
        "/v1beta/models/{model}:generateContent",
    );
    assert_allowed(
        &gemini,
        "POST",
        "/v1beta/models/m_1.a-b:streamGenerateContent?alt=sse",
        "/v1beta/models/{model}:streamGenerateContent?alt=sse",
    );
    assert_allowed(&gemini, "GET", "/v1beta/models", "/v1beta/models");
    assert_forbidden(&gemini, "GET", "/v1/models");
    assert_forbidden(&gemini, "POST", "/v1/responses");

    let max_model = "a".repeat(128);
    assert_allowed(
        &gemini,
        "POST",
        &format!("/v1beta/models/{max_model}:generateContent"),
        "/v1beta/models/{model}:generateContent",
    );
    let too_long = "a".repeat(129);
    assert_forbidden(
        &gemini,
        "POST",
        &format!("/v1beta/models/{too_long}:generateContent"),
    );
    for target in [
        "/v1beta/models/.:generateContent",
        "/v1beta/models/..:generateContent",
        "/v1beta/models/:generateContent",
        "/v1beta/models/%2e%2e:generateContent",
        "/v1beta/models/gemini%2Dflash:generateContent",
        "/v1beta/models/a:b:generateContent",
        "/v1beta/models/../models/x:generateContent",
        "/v1beta/models/x/generateContent",
        "/v1beta/models/gemini-2.5-flash:generateContent?alt=sse",
        "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse&x=1",
        "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse#fragment",
    ] {
        assert_forbidden(&gemini, "POST", target);
    }
}

#[test]
fn hermes_probes_are_probe_not_found_and_nothing_else_is_forwarded() {
    let matcher = build_matcher(Source::ApiKey, Protocol::Responses, AuthHeader::Default);
    for probe in [
        "/api/v1/models",
        "/api/tags",
        "/v1/props",
        "/props",
        "/version",
    ] {
        assert_eq!(matcher.classify("GET", probe), RouteDecision::ProbeNotFound);
    }
    for target in [
        "/v1/models?x=1",
        "/api/v1/models/",
        "/props/x",
        "/unknown",
        "/",
    ] {
        assert_forbidden(&matcher, "GET", target);
    }
}

#[test]
fn request_headers_are_allowlisted_and_credentials_always_dropped() {
    for allowed in [
        "content-type",
        "Content-Type",
        "accept",
        "user-agent",
        "anthropic-version",
        "anthropic-beta",
        "openai-beta",
        "x-goog-api-client",
    ] {
        assert!(request_header_allowed(allowed), "{allowed}");
    }
    for dropped in [
        "authorization",
        "Authorization",
        "x-api-key",
        "X-API-Key",
        "x-goog-api-key",
        "api-key",
        "cookie",
        "Cookie",
        "proxy-authorization",
        "proxy-connection",
        "Forwarded",
        "x-forwarded-for",
        "X-Forwarded-Proto",
        "openai-organization",
        "openai-project",
    ] {
        assert!(is_dropped_request_header(dropped), "{dropped}");
        assert!(!request_header_allowed(dropped), "{dropped}");
    }
    for other in ["x-custom", "host", "connection", ""] {
        assert!(!request_header_allowed(other), "{other}");
    }

    let headers = [
        ("Content-Type", "application/json"),
        ("Authorization", "Bearer synthetic"),
        ("X-API-Key", "synthetic"),
        ("Cookie", "session=synthetic"),
        ("X-Forwarded-For", "192.0.2.1"),
        ("Proxy-Thing", "value"),
        ("X-Custom", "value"),
        ("Accept", "application/json"),
    ];
    assert_eq!(
        filter_request_headers(headers),
        vec![
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ]
    );
}

#[test]
fn secret_validation_and_debug_redaction() {
    let value = "sk-test-synthetic-secret";
    let secret = SandboxSecret::new(value).expect("valid secret");
    assert_eq!(secret.expose_secret(), value);
    let debug = format!("{secret:?}");
    assert!(debug.contains("redacted"), "{debug}");
    assert!(!debug.contains(value), "{debug}");
    assert_eq!(
        serde_json::from_str::<SandboxSecret>(&serde_json::to_string(&secret).expect("json"))
            .expect("round trip"),
        secret
    );

    for invalid in [
        "",
        "short",
        "has space",
        "has\nnewline",
        "has\tc",
        "caf\u{e9}",
    ] {
        SandboxSecret::new(invalid).expect_err("invalid secret refused");
    }
    SandboxSecret::new("a".repeat(8193)).expect_err("too long refused");
    SandboxSecret::new("a".repeat(6)).expect("minimum length accepted");
    SandboxSecret::new("a".repeat(8192)).expect("maximum length accepted");
}

#[test]
fn login_file_requires_secret_and_valid_combination_for_grant() {
    let entry = login("primary");
    let grant: Grant = entry.grant().expect("grant");
    assert_eq!(grant.origin, entry.origin);
    assert_eq!(grant.base_path, entry.base_path);
    assert_eq!(grant.addresses, entry.addresses);
    assert_eq!(grant.credential, Some(secret()));
    assert_allowed(&grant.routes, "POST", "/v1/responses", "/v1/responses");

    let mut without_secret = entry.clone();
    without_secret.secret = None;
    assert!(matches!(
        without_secret.grant(),
        Err(LoginError::MissingSecret)
    ));

    let mut gateway_without_key = entry.clone();
    gateway_without_key.source = Source::Gateway;
    gateway_without_key.secret = None;
    let grant = gateway_without_key.grant().expect("gateway grant");
    assert_eq!(grant.credential, None);

    let mut wrong_combination = entry;
    wrong_combination.source = Source::ClaudeSubscription;
    assert!(matches!(
        wrong_combination.validate(),
        Err(LoginError::InvalidSourceProtocol)
    ));
}

#[test]
fn store_writes_atomically_with_private_modes_and_round_trips() {
    let root = pohunek_test_support::tempdir().expect("fixture dir");
    let dir = root.path().join("logins");
    let entry = login("primary");

    write(&dir, &entry).expect("write");
    assert_eq!(
        fs::metadata(&dir).expect("dir metadata").mode() & 0o777,
        0o700
    );
    let path = dir.join("primary.json");
    assert_eq!(
        fs::metadata(&path).expect("file metadata").mode() & 0o777,
        0o600
    );
    let entries: Vec<_> = fs::read_dir(&dir)
        .expect("read dir")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(entries, vec![std::ffi::OsString::from("primary.json")]);
    assert_eq!(read(&dir, "primary").expect("read"), entry);
    assert_eq!(list(&dir).expect("list"), vec![entry.clone()]);
    assert!(list(&root.path().join("missing"))
        .expect("list missing")
        .is_empty());

    let mut updated = entry;
    updated.origin = "https://api2.example.test".to_owned();
    write(&dir, &updated).expect("overwrite");
    assert_eq!(read(&dir, "primary").expect("read updated"), updated);

    remove(&dir, "primary").expect("remove");
    assert!(!path.exists());
    assert!(list(&dir).expect("list empty").is_empty());
    assert!(matches!(read(&dir, "primary"), Err(LoginError::Io(_))));
}

#[test]
fn store_refuses_symlinks_modes_links_unknown_keys_and_bad_format() {
    let root = pohunek_test_support::tempdir().expect("fixture dir");
    let dir = root.path().join("logins");
    fs::create_dir(&dir).expect("create dir");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("dir mode");
    let value = serde_json::to_value(login("entry")).expect("value");

    let target = root.path().join("target.json");
    fs::write(&target, serde_json::to_vec(&value).expect("json")).expect("target");
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).expect("target mode");
    std::os::unix::fs::symlink(&target, dir.join("linked.json")).expect("symlink");
    let error = read(&dir, "linked").expect_err("symlink refused");
    assert!(matches!(error, LoginError::Symlink), "{error:?}");

    write_raw(&dir, "readable", &value, 0o644);
    let error = read(&dir, "readable").expect_err("0644 refused");
    assert!(matches!(error, LoginError::UnsafeMode(0o644)), "{error:?}");

    write_raw(&dir, "linked-hard", &value, 0o600);
    fs::hard_link(
        dir.join("linked-hard.json"),
        root.path().join("other-link.json"),
    )
    .expect("hard link");
    let error = read(&dir, "linked-hard").expect_err("multiple links refused");
    assert!(matches!(error, LoginError::HardLinks), "{error:?}");

    let mut unknown = value.clone();
    unknown
        .as_object_mut()
        .expect("object")
        .insert("unknown_key".to_owned(), serde_json::Value::Bool(true));
    write_raw(&dir, "unknown", &unknown, 0o600);
    let error = read(&dir, "unknown").expect_err("unknown key refused");
    assert!(matches!(error, LoginError::Json(_)), "{error:?}");

    let mut format_two = value;
    format_two
        .as_object_mut()
        .expect("object")
        .insert("format".to_owned(), serde_json::Value::from(2));
    write_raw(&dir, "format-two", &format_two, 0o600);
    let error = read(&dir, "format-two").expect_err("format 2 refused");
    assert!(
        matches!(error, LoginError::UnsupportedFormat(2)),
        "{error:?}"
    );
}

#[test]
fn store_refuses_oversized_files_and_unsafe_names() {
    let root = pohunek_test_support::tempdir().expect("fixture dir");
    let dir = root.path().join("logins");
    fs::create_dir(&dir).expect("create dir");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("dir mode");
    let huge = dir.join("huge.json");
    fs::write(&huge, vec![b' '; 64 * 1024 + 1]).expect("huge file");
    fs::set_permissions(&huge, fs::Permissions::from_mode(0o600)).expect("mode");
    let error = read(&dir, "huge").expect_err("oversized refused");
    assert!(matches!(error, LoginError::TooLarge), "{error:?}");

    for name in ["", "../escape", "with space", "slash/name", ".hidden"] {
        let mut entry = login("primary");
        entry.name = name.to_owned();
        assert!(matches!(write(&dir, &entry), Err(LoginError::InvalidName)));
        assert!(matches!(read(&dir, name), Err(LoginError::InvalidName)));
        assert!(matches!(remove(&dir, name), Err(LoginError::InvalidName)));
    }

    let mut format_two = login("primary");
    format_two.format = 2;
    assert!(matches!(
        write(&dir, &format_two),
        Err(LoginError::UnsupportedFormat(2))
    ));
}

#[cfg(not(feature = "stand-in-origins"))]
#[test]
fn stand_in_origin_fields_are_refused_without_the_feature() {
    let root = pohunek_test_support::tempdir().expect("fixture dir");
    let dir = root.path().join("logins");
    fs::create_dir(&dir).expect("create dir");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("dir mode");
    let value = serde_json::to_value(login("entry")).expect("value");

    for key in ["test_origin", "test_ca"] {
        let mut raw = value.clone();
        raw.as_object_mut().expect("object").insert(
            key.to_owned(),
            serde_json::Value::from("https://standin.test"),
        );
        let name = key.replace('_', "-");
        write_raw(&dir, &name, &raw, 0o600);
        let error = read(&dir, &name).expect_err("stand-in key refused");
        assert!(matches!(error, LoginError::Json(_)), "{key}: {error:?}");
    }
}

#[cfg(feature = "stand-in-origins")]
#[test]
fn stand_in_origin_fields_round_trip_with_the_feature() {
    let root = pohunek_test_support::tempdir().expect("fixture dir");
    let dir = root.path().join("logins");
    let mut entry = login("entry");
    entry.test_origin = Some("https://standin.test".to_owned());
    entry.test_ca = Some("-----BEGIN CERTIFICATE-----\n-----END CERTIFICATE-----\n".to_owned());
    write(&dir, &entry).expect("write with stand-in");
    let read_back = read(&dir, "entry").expect("read with stand-in");
    assert_eq!(read_back, entry);
    assert_eq!(
        read_back.test_origin.as_deref(),
        Some("https://standin.test")
    );

    let value = serde_json::to_value(login("plain")).expect("value");
    let mut raw = value;
    raw.as_object_mut().expect("object").insert(
        "test_origin".to_owned(),
        serde_json::Value::from("https://standin.test"),
    );
    write_raw(&dir, "raw-standin", &raw, 0o600);
    let parsed = read(&dir, "raw-standin").expect("raw stand-in key accepted");
    assert_eq!(parsed.test_origin.as_deref(), Some("https://standin.test"));
}
