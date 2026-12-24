//! `handover.open` and the part streams, over real connections to a scripted
//! overlay host.

use std::net::SocketAddr;
use std::time::Duration;

use protocol::{method, HandoverOpenResult, HandoverStreamReply};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

use super::tests::{call, peer, Host, CALLER};
use crate::api::{serve_loopback, DaemonState};
use crate::checkpoint::{
    sha256_hex, BundlePart, CodeSection, ConversationPart, ConversationSection, HostRef,
    LeftBehind, Manifest, ManifestParts, PartRole, RuntimeSection,
};

const BUNDLE: &[u8] = b"a bundle of commits, long enough to be cut in the middle";
const CONVERSATION: &[u8] = b"{\"id\":\"reference-1\"}\n";
const SESSION: &str = "s-incoming";
const LISTED: &str = "[[receive]]\nhost_id = \"host-a\"\npeer = \"netbird:peer-a\"\n";

/// The manifest of a move of [`SESSION`] that brings [`BUNDLE`] and
/// [`CONVERSATION`].
fn manifest(bundle: &[u8]) -> Vec<u8> {
    manifest_of(SESSION, bundle)
}

fn manifest_of(session: &str, bundle: &[u8]) -> Vec<u8> {
    let commit = "1".repeat(40);
    Manifest::new(ManifestParts {
        checkpoint_id: "checkpoint-0001".to_owned(),
        session_id: session.to_owned(),
        epoch: 0,
        source: HostRef {
            host_id: "host-a".to_owned(),
            overlay: "netbird".to_owned(),
            peer_id: "peer-a".to_owned(),
            label: "laptop".to_owned(),
        },
        created_at: "2026-12-22T00:00:00Z".to_owned(),
        record: Map::new(),
        runtime: RuntimeSection {
            runtime_id: "codex".to_owned(),
            package_id: "pohunek.runtime.codex".to_owned(),
            package_version: "1.0.0".to_owned(),
            package_digest: sha256_hex(b"package"),
            program_version: None,
            args_digest: format!("sha256:{}", sha256_hex(b"args")),
        },
        conversation: ConversationSection {
            handler: "jsonl-file-v1".to_owned(),
            reference: "reference-1".to_owned(),
            records: 1,
            parts: vec![ConversationPart {
                role: PartRole::Conversation,
                path: None,
                size: CONVERSATION.len() as u64,
                sha256: sha256_hex(CONVERSATION),
            }],
        },
        repository: "github.com/acme/app".to_owned(),
        code: CodeSection {
            private: Vec::new(),
            branch: "topic".to_owned(),
            head: commit.clone(),
            index_commit: commit.clone(),
            worktree_commit: commit,
            linked: None,
            intent_to_add: Vec::new(),
            bundle: BundlePart {
                size: bundle.len() as u64,
                sha256: sha256_hex(bundle),
                prerequisites: Vec::new(),
            },
        },
        left_behind: LeftBehind::default(),
    })
    .expect("manifest")
    .encode()
    .expect("canonical bytes")
    .0
}

/// A target that listens, with `host-a` on its `receive` list.
struct Target {
    host: Host,
    address: SocketAddr,
    stop: CancellationToken,
}

impl Drop for Target {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Target {
    async fn start(host: Host) -> Self {
        host.write_list(LISTED);
        let stop = CancellationToken::new();
        let address = serve_loopback(host.remote.clone(), &stop).await;
        Self {
            host,
            address,
            stop,
        }
    }

    async fn new() -> Self {
        Self::start(Host::new()).await
    }

    async fn open_as(
        &self,
        state: &DaemonState,
        move_id: &str,
        part: &str,
        content: &[u8],
        restart: bool,
    ) -> Result<HandoverOpenResult, String> {
        // Each move of these scenarios has a session of its own.
        let session = if move_id == "01J0000000000000000000M001" {
            SESSION.to_owned()
        } else {
            format!("s-{move_id}")
        };
        let answer = call(
            state,
            method::HANDOVER_OPEN,
            json!({
                "move_id": move_id,
                "session_id": session,
                "source_host_id": "host-a",
                "requested_by": "owner",
                "epoch_to": 1,
                "part": part,
                "size": content.len(),
                "sha256": sha256_hex(content),
                "restart": restart,
            }),
        )
        .await
        .map_err(|error| error.split(':').next().unwrap_or_default().to_owned())?;
        Ok(serde_json::from_value(answer).expect("open result"))
    }

    async fn open(&self, part: &str, content: &[u8]) -> Result<HandoverOpenResult, String> {
        self.open_as(
            &self.host.remote,
            "01J0000000000000000000M001",
            part,
            content,
            false,
        )
        .await
    }

    async fn stream_id(&self, part: &str, content: &[u8]) -> String {
        self.open(part, content)
            .await
            .expect("open")
            .stream_id
            .expect("a stream")
    }

    /// Redeems `stream_id` and reads the first line.
    async fn redeem(&self, stream_id: &str, early: &[u8]) -> (Wire, Result<u64, String>) {
        let mut stream = TcpStream::connect(self.address).await.expect("connect");
        // The first bytes of the part travel with the prelude.
        let mut first = format!("{}\n", json!({ "attach": stream_id })).into_bytes();
        first.extend_from_slice(early);
        stream.write_all(&first).await.expect("prelude");
        let mut wire = Wire(BufReader::new(stream));
        let ready = wire.answer().await.map(|reply| reply.received);
        (wire, ready)
    }

    /// Sends `content` from where the target says, in one go.
    async fn send(&self, part: &str, content: &[u8]) -> Result<HandoverStreamReply, String> {
        let opened = self.open(part, content).await?;
        let Some(stream_id) = opened.stream_id else {
            return Ok(HandoverStreamReply {
                received: opened.received,
                complete: opened.complete,
            });
        };
        let rest = &content[usize::try_from(opened.received).expect("offset")..];
        let (mut wire, ready) = self.redeem(&stream_id, rest).await;
        ready?;
        wire.answer().await
    }

    fn staged(&self, move_id: &str) -> std::path::PathBuf {
        self.host.config.path().join("moves").join(move_id)
    }

    fn read(&self, name: &str) -> Vec<u8> {
        std::fs::read(self.staged("01J0000000000000000000M001").join(name)).expect("staged file")
    }

    /// The bytes of a part that is cut off after `length`, once the target has
    /// noticed the cut.
    async fn cut(&self, part: &str, content: &[u8], length: usize) {
        let stream_id = self.stream_id(part, content).await;
        let (mut wire, ready) = self.redeem(&stream_id, &[]).await;
        ready.expect("ready");
        wire.0.write_all(&content[..length]).await.expect("part");
        wire.0.get_mut().shutdown().await.expect("cut");
        assert_eq!(wire.answer().await.expect_err("cut"), "move_stream_cut");
    }
}

/// The source's end of a part stream.
struct Wire(BufReader<TcpStream>);

impl Wire {
    async fn answer(&mut self) -> Result<HandoverStreamReply, String> {
        let mut line = String::new();
        self.0.read_line(&mut line).await.expect("answer line");
        let response: protocol::Response = serde_json::from_str(&line).expect("response");
        response
            .into_result()
            .map(|value| serde_json::from_value(value).expect("reply"))
            .map_err(|error| error.code)
    }
}

#[tokio::test]
async fn the_manifest_comes_first_and_only_the_parts_it_names_arrive() {
    let target = Target::new().await;
    let manifest = manifest(BUNDLE);

    assert_eq!(
        target.open("bundle", BUNDLE).await.expect_err("too early"),
        "part_not_in_manifest"
    );
    for (part, content) in [
        ("manifest", manifest.as_slice()),
        ("bundle", BUNDLE),
        ("conversation-0", CONVERSATION),
    ] {
        let reply = target.send(part, content).await.expect(part);
        assert!(reply.complete, "{part}");
        assert_eq!(target.read(part), content);
    }

    let again = target.open("bundle", BUNDLE).await.expect("open again");
    assert_eq!((again.stream_id, again.complete), (None, true));
    assert_eq!(
        target.open("bundle", b"other").await.expect_err("other"),
        "part_not_in_manifest"
    );
    assert_eq!(
        target
            .open("conversation-1", b"x")
            .await
            .expect_err("unnamed"),
        "part_not_in_manifest"
    );
    assert_eq!(
        target
            .open("manifest", b"{}")
            .await
            .expect_err("a second manifest"),
        "digest_mismatch"
    );
    let record = crate::store::Store::new(target.host.config.path().join("metadata.jsonl"))
        .load_move("01J0000000000000000000M001")
        .expect("store")
        .expect("the move's record");
    assert_eq!(record.manifest_digest, Some(sha256_hex(&manifest)));
}

#[tokio::test]
async fn a_cut_part_resumes_after_its_prefix_and_restarts_when_asked() {
    let target = Target::new().await;
    target
        .send("manifest", &manifest(BUNDLE))
        .await
        .expect("manifest");

    target.cut("bundle", BUNDLE, 10).await;
    let resumed = target.open("bundle", BUNDLE).await.expect("open again");
    assert_eq!(resumed.received, 10);
    assert_eq!(resumed.sha256, Some(sha256_hex(&BUNDLE[..10])));
    let restarted = target
        .open_as(
            &target.host.remote,
            "01J0000000000000000000M001",
            "bundle",
            BUNDLE,
            true,
        )
        .await
        .expect("restart");
    assert_eq!((restarted.received, restarted.sha256), (0, None));

    // A daemon that starts again keeps what it had received.
    let config = target.host.config.path().to_path_buf();
    let reopened = Target::start(Host::at(&config, |_| {})).await;
    let kept = reopened
        .open("bundle", BUNDLE)
        .await
        .expect("after restart");
    assert_eq!(kept.received, 10);
    assert!(
        reopened
            .send("bundle", BUNDLE)
            .await
            .expect("rest")
            .complete
    );
    assert_eq!(target.read("bundle"), BUNDLE);
}

#[tokio::test]
async fn a_part_with_other_bytes_is_dropped() {
    let target = Target::new().await;
    target
        .send("manifest", &manifest(BUNDLE))
        .await
        .expect("manifest");
    let stream_id = target.stream_id("bundle", BUNDLE).await;
    let (mut wire, ready) = target
        .redeem(&stream_id, &BUNDLE.to_ascii_uppercase())
        .await;
    ready.expect("ready");
    assert_eq!(wire.answer().await.expect_err("altered"), "digest_mismatch");
    assert_eq!(
        target.open("bundle", BUNDLE).await.expect("again").received,
        0
    );
}

#[tokio::test]
async fn a_stream_id_serves_once_and_only_the_listed_peer_it_was_made_for() {
    let target = Target::new().await;
    let manifest = manifest(BUNDLE);

    let used = target.stream_id("manifest", &manifest).await;
    let (_wire, first) = target.redeem(&used, &[]).await;
    first.expect("first use");
    let (_, second) = target.redeem(&used, &[]).await;
    assert_eq!(second.expect_err("second use"), "move_stream_not_found");
    let (_, unknown) = target.redeem("move-00", &[]).await;
    assert_eq!(unknown.expect_err("unknown"), "move_stream_not_found");

    // The address now belongs to another peer of the overlay.
    let stale = target.stream_id("manifest", &manifest).await;
    *target.host.overlay.peers.lock().expect("peers") = vec![peer(Some("peer-b"), CALLER)];
    target.host.write_list(&LISTED.replace("peer-a", "peer-b"));
    let (_, other) = target.redeem(&stale, &[]).await;
    assert_eq!(other.expect_err("another peer"), "move_peer_not_allowed");

    *target.host.overlay.peers.lock().expect("peers") = vec![peer(Some("peer-a"), CALLER)];
    target.host.write_list(LISTED);
    let unlisted = target.stream_id("manifest", &manifest).await;
    target.host.write_list("");
    let (_, removed) = target.redeem(&unlisted, &[]).await;
    assert_eq!(removed.expect_err("removed"), "move_peer_not_allowed");
    assert_eq!(
        target
            .open("manifest", &manifest)
            .await
            .expect_err("not listed"),
        "move_peer_not_allowed"
    );

    let config = pohunek_test_support::tempdir().expect("config dir");
    std::fs::set_permissions(
        config.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .expect("private config dir");
    let expiring = Target::start(Host::at(config.path(), |registry| {
        registry.attach_token_ttl = Duration::ZERO;
    }))
    .await;
    let expired = expiring.stream_id("manifest", &manifest).await;
    let (_, late) = expiring.redeem(&expired, &[]).await;
    assert_eq!(late.expect_err("expired"), "move_stream_expired");
}

#[tokio::test]
async fn a_newer_stream_takes_the_part_over_and_a_silent_one_ends() {
    let config = pohunek_test_support::tempdir().expect("config dir");
    std::fs::set_permissions(
        config.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .expect("private config dir");
    let target = Target::start(Host::at(config.path(), |registry| {
        registry.move_limits.stream_idle_timeout = Duration::from_secs(2);
    }))
    .await;
    target
        .send("manifest", &manifest(BUNDLE))
        .await
        .expect("manifest");

    let stalled = target.stream_id("bundle", BUNDLE).await;
    let newer = target.stream_id("bundle", BUNDLE).await;
    let (mut old, ready) = target.redeem(&stalled, &[]).await;
    ready.expect("ready");
    let (mut new, ready) = target.redeem(&newer, BUNDLE).await;
    ready.expect("ready");
    assert_eq!(
        old.answer().await.expect_err("replaced"),
        "move_stream_replaced"
    );
    assert!(new.answer().await.expect("the newer stream").complete);
    assert_eq!(target.read("bundle"), BUNDLE);

    let silent = target.stream_id("conversation-0", CONVERSATION).await;
    let (mut wire, ready) = target.redeem(&silent, &CONVERSATION[..3]).await;
    ready.expect("ready");
    assert_eq!(
        wire.answer().await.expect_err("silence"),
        "move_stream_idle"
    );
    let kept = target
        .open("conversation-0", CONVERSATION)
        .await
        .expect("open again");
    assert_eq!(kept.received, 3);
}

#[tokio::test]
async fn resolve_ends_a_running_stream_and_leaves_nothing_staged() {
    let target = Target::new().await;
    target
        .send("manifest", &manifest(BUNDLE))
        .await
        .expect("manifest");
    let stream_id = target.stream_id("bundle", BUNDLE).await;
    let (mut wire, ready) = target.redeem(&stream_id, &BUNDLE[..5]).await;
    ready.expect("ready");

    let answer = call(
        &target.host.remote,
        method::HANDOVER_RESOLVE,
        json!({
            "move_id": "01J0000000000000000000M001",
            "session_id": SESSION,
            "source_host_id": "host-a",
            "epoch_to": 1,
        }),
    )
    .await
    .expect("resolve");

    assert_eq!(answer["outcome"], Value::from("revoked"));
    assert_eq!(
        wire.answer().await.expect_err("stopped"),
        "move_stream_replaced"
    );
    assert!(!target.staged("01J0000000000000000000M001").exists());
    assert_eq!(
        target.open("bundle", BUNDLE).await.expect_err("revoked"),
        "move_revoked"
    );
}

#[tokio::test]
async fn moves_that_together_pass_the_staging_limit_are_refused_before_the_upload() {
    let first = manifest(BUNDLE);
    let second = manifest_of("s-01J0000000000000000000M002", BUNDLE);
    let parts = (BUNDLE.len() + CONVERSATION.len()) as u64;
    let config = pohunek_test_support::tempdir().expect("config dir");
    std::fs::set_permissions(
        config.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .expect("private config dir");
    // Room for everything the first move announces, one byte short of the
    // second.
    let limit = 2 * parts + first.len() as u64 + second.len() as u64 - 1;
    let target = Target::start(Host::at(config.path(), |registry| {
        registry.move_limits.max_staging_bytes = limit;
    }))
    .await;
    target.send("manifest", &first).await.expect("first move");

    let opened = target
        .open_as(
            &target.host.remote,
            "01J0000000000000000000M002",
            "manifest",
            &second,
            false,
        )
        .await
        .expect("open the second");
    let (mut wire, ready) = target
        .redeem(&opened.stream_id.expect("a stream"), &second)
        .await;
    ready.expect("ready");

    assert_eq!(wire.answer().await.expect_err("too much"), "limit_exceeded");
    assert!(!target
        .staged("01J0000000000000000000M002")
        .join("manifest")
        .exists());
    assert!(target.send("bundle", BUNDLE).await.expect("first").complete);
}

#[tokio::test]
async fn the_client_sender_delivers_a_part_and_resumes_a_cut_one() {
    let target = Target::new().await;
    let manifest = manifest(BUNDLE);
    let send = |stream_id: String, content: &'static [u8]| {
        let address = target.address;
        async move {
            let mut content = content;
            pohunek_client::attach_raw_tcp_addr("target", address, &stream_id)
                .await
                .expect("connect")
                .send_move_part(&mut content, std::time::Duration::from_secs(30))
                .await
                .expect("sent")
        }
    };
    target.send("manifest", &manifest).await.expect("manifest");

    let whole = target.stream_id("conversation-0", CONVERSATION).await;
    assert!(send(whole, CONVERSATION).await.complete);

    target.cut("bundle", BUNDLE, 7).await;
    let resumed = target.open("bundle", BUNDLE).await.expect("open again");
    let reply = send(resumed.stream_id.expect("a stream"), &BUNDLE[7..]).await;
    assert_eq!(
        (reply.complete, reply.received),
        (true, BUNDLE.len() as u64)
    );
    assert_eq!(target.read("bundle"), BUNDLE);
}

#[tokio::test]
async fn a_manifest_this_host_has_not_admitted_opens_no_other_part() {
    let target = Target::new().await;
    let manifest = manifest(BUNDLE);
    // Complete on disk, but the record has not learned of it.
    target.open("manifest", &manifest).await.expect("open");
    let moves = target.host.config.path().join("moves");
    for dir in [moves.clone(), moves.join("01J0000000000000000000M001")] {
        std::fs::create_dir_all(&dir).expect("move directory");
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .expect("private");
    }
    std::fs::write(moves.join("01J0000000000000000000M001/manifest"), &manifest)
        .expect("manifest file");

    assert_eq!(
        target
            .open("bundle", BUNDLE)
            .await
            .expect_err("not admitted"),
        "part_not_in_manifest"
    );
    let kept = target.open("manifest", &manifest).await.expect("reopen");
    assert!(kept.complete);
    assert!(
        target
            .send("bundle", BUNDLE)
            .await
            .expect("bundle")
            .complete
    );
}

#[tokio::test]
async fn resolve_answers_even_when_the_staged_data_cannot_be_removed() {
    let target = Target::new().await;
    target
        .send("manifest", &manifest(BUNDLE))
        .await
        .expect("manifest");
    // A directory that is not private is not touched.
    std::fs::set_permissions(
        target.staged("01J0000000000000000000M001"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .expect("widen");

    let answer = call(
        &target.host.remote,
        method::HANDOVER_RESOLVE,
        json!({
            "move_id": "01J0000000000000000000M001",
            "session_id": SESSION,
            "source_host_id": "host-a",
            "epoch_to": 1,
        }),
    )
    .await
    .expect("resolve");

    assert_eq!(answer["outcome"], Value::from("revoked"));
    assert!(target.staged("01J0000000000000000000M001").exists());
}

/// A move id names a directory of the move data, where names like `archive-`
/// are this daemon's own.
#[tokio::test]
async fn a_move_id_that_is_no_ulid_opens_nothing() {
    let target = Target::new().await;
    let manifest = manifest(BUNDLE);
    let name = "archive-01J0000000000000000000M001";

    let refused = target
        .open_as(&target.host.remote, name, "manifest", &manifest, false)
        .await;

    assert_eq!(refused.map(|_opened| ()), Err("bad_request".to_owned()));
    assert!(!target.staged(name).exists());
}
