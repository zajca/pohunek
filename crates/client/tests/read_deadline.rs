//! A read-only call ends at the configured read deadline; a mutation keeps its
//! own.
//!
//! The peer accepts the connection and never answers, which is what a black
//! holed overlay peer looks like once `NetBird` has a stale route. Virtual time
//! makes the deadline the only thing that moves, so the assertion is about the
//! configured value, not about how long the test happened to run.

// Rust guideline compliant 2026-11-30

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;

use pohunek_client::protocol::{self, SessionListParams, SessionSetMetadataParams};
use pohunek_client::{Client, ClientError, ClientOptions, OriginSource};
use pohunek_test_support::time::{AutoAdvanceInhibitor, TIMER_TICK};
use tokio::net::TcpListener;

/// The host name a resolution error reports.
const HOST: &str = "black-holed-peer";

/// Read connect timeout the scenario configures.
// timing-allowed: #2626 the read deadline is the policy under test on the paused clock
const READ_CONNECT_TIMEOUT: Duration = Duration::from_millis(1_500);

/// Read deadline the scenario configures.
// timing-allowed: #2626 the read deadline is the policy under test on the paused clock
const READ_DEADLINE: Duration = Duration::from_millis(3_000);

fn read_options() -> ClientOptions {
    ClientOptions::read(READ_CONNECT_TIMEOUT, READ_DEADLINE)
        .with_origin_source(OriginSource::Omitted)
}

fn default_options() -> ClientOptions {
    ClientOptions::default().with_origin_source(OriginSource::Omitted)
}

/// A listener that accepts every connection and never answers it.
async fn black_hole() -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind the black-hole listener");
    let addr = listener.local_addr().expect("black-hole address");
    tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            match listener.accept().await {
                Ok((stream, _peer)) => held.push(stream),
                Err(_) => return,
            }
        }
    });
    addr
}

#[tokio::test(start_paused = true)]
async fn a_black_holed_peer_ends_at_the_read_deadline() {
    let _inhibitor = AutoAdvanceInhibitor::new();
    let addr = black_hole().await;
    let mut client = Client::connect_trusted_tcp_addr_with_options(HOST, addr, read_options())
        .await
        .expect("the black hole accepts the connection");

    let request =
        tokio::spawn(async move { client.session_list(SessionListParams::default()).await });
    tokio::task::yield_now().await;
    tokio::time::advance(READ_DEADLINE + TIMER_TICK).await;

    let error = request
        .await
        .expect("the request task ends")
        .expect_err("the peer never answers");
    assert!(
        matches!(error, ClientError::RequestTimeout { timeout, .. } if timeout == READ_DEADLINE),
        "a read ends at the read deadline: {error:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_mutating_call_keeps_the_default_deadline() {
    let _inhibitor = AutoAdvanceInhibitor::new();
    let addr = black_hole().await;
    let mut client = Client::connect_trusted_tcp_addr_with_options(HOST, addr, default_options())
        .await
        .expect("the black hole accepts the connection");

    let request = tokio::spawn(async move {
        client
            .session_set_metadata(SessionSetMetadataParams {
                session_id: protocol::SessionId("s-1".to_owned()),
                metadata: BTreeMap::new(),
            })
            .await
    });
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(5) + TIMER_TICK).await;

    let error = request
        .await
        .expect("the request task ends")
        .expect_err("the peer never answers");
    assert!(
        matches!(
            error,
            ClientError::RequestTimeout { timeout, .. }
                if timeout == pohunek_client::DEFAULT_REQUEST_TIMEOUT
        ),
        "a mutation keeps the default request deadline: {error:?}"
    );
}
