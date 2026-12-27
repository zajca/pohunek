//! The login a session runs with after a resume.
//!
//! A session is created with the login the owner stored then. The owner may
//! replace that login afterwards, and the session runs with the login of the
//! store now, as long as it reaches the same upstream in the same way.

use std::net::IpAddr;
use std::path::PathBuf;

use pohunek_sandbox::login::{Protocol, Source};
use pohunek_sandbox::{LoginUse, SandboxError};

/// A login that reaches the given addresses.
fn login(id: &str, addresses: &[&str]) -> LoginUse {
    LoginUse {
        path: PathBuf::from("/logins/work.json"),
        id: id.to_owned(),
        source: Source::ApiKey,
        protocol: Protocol::Responses,
        origin: "https://api.example.com:443".to_owned(),
        base_path: "/v1".to_owned(),
        addresses: addresses
            .iter()
            .map(|address| address.parse::<IpAddr>().expect("an address"))
            .collect(),
        handover: None,
    }
}

/// A gateway login that reaches the given addresses.
fn gateway_login(id: &str, addresses: &[&str]) -> LoginUse {
    LoginUse {
        source: Source::Gateway,
        ..login(id, addresses)
    }
}

#[test]
fn a_session_runs_with_the_login_the_store_holds_now() {
    let stored = login("login-a", &["93.184.216.34"]);
    let mut current = stored.clone();
    current.id = "login-b".to_owned();

    let resumed = LoginUse::resumed(&stored, &current).expect("the same upstream");
    assert_eq!(
        resumed.id, "login-b",
        "the session runs with the current id"
    );
}

#[test]
fn a_gateway_login_that_reaches_another_address_is_refused() {
    let stored = gateway_login("login-a", &["93.184.216.34"]);
    let current = gateway_login("login-b", &["93.184.216.35"]);

    let error = LoginUse::resumed(&stored, &current).expect_err("another address");
    let SandboxError::LoginRefused { message } = error else {
        panic!("expected a refused login, got {error:?}");
    };
    assert!(message.contains("93.184.216.34"), "{message}");
    assert!(message.contains("93.184.216.35"), "{message}");
}

#[test]
fn an_api_key_login_that_reaches_another_address_resumes() {
    // An API key login resolves its origin name on every connection, so the
    // addresses pinned when it was added are not part of the grant.
    let stored = login("login-a", &["93.184.216.34"]);
    let current = login("login-b", &["93.184.216.35"]);

    let resumed = LoginUse::resumed(&stored, &current).expect("the same upstream");
    assert_eq!(resumed.id, "login-b");
}

#[test]
fn a_login_that_reaches_another_upstream_is_refused() {
    let stored = login("login-a", &["93.184.216.34"]);
    for changed in [
        LoginUse {
            origin: "https://other.example.com:443".to_owned(),
            ..stored.clone()
        },
        LoginUse {
            base_path: "/v2".to_owned(),
            ..stored.clone()
        },
        LoginUse {
            source: Source::Gateway,
            ..stored.clone()
        },
        LoginUse {
            protocol: Protocol::Anthropic,
            ..stored.clone()
        },
    ] {
        let error = LoginUse::resumed(&stored, &changed).expect_err("another upstream");
        assert!(
            matches!(error, SandboxError::LoginRefused { .. }),
            "expected a refused login, got {error:?}"
        );
    }
}
