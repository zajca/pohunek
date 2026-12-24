//! `pohunek sandbox setup`: the downloads of a scripted daemon from a loopback
//! server, unpacked and handed back to it.

// Rust guideline compliant 2026-12-22

#![cfg(unix)]

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, Mutex};

use protocol::{method, Request};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use crate::newer_daemon::run_against_scripted_daemon;

fn digest(content: &[u8]) -> String {
    Sha256::digest(content)
        .iter()
        .fold(String::new(), |mut text, byte| {
            use std::fmt::Write as _;
            // Writing into a `String` cannot fail.
            let _ = write!(text, "{byte:02x}");
            text
        })
}

/// Serves each of `files` under its name, for as long as the test process runs.
fn serve(files: Vec<(&'static str, Vec<u8>)>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the loopback server");
    let address = listener.local_addr().expect("server address");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.expect("a connection");
            let mut reader = BufReader::new(stream.try_clone().expect("clone the stream"));
            let mut request = String::new();
            reader.read_line(&mut request).expect("the request line");
            let mut header = String::new();
            while reader.read_line(&mut header).is_ok_and(|read| read > 2) {
                header.clear();
            }
            let path = request.split_whitespace().nth(1).unwrap_or_default();
            let (status, body) = files
                .iter()
                .find(|(name, _)| path == format!("/{name}"))
                .map_or(("404 Not Found", &[][..]), |(_, body)| ("200 OK", body));
            // A client that gave up closes early.
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .and_then(|()| stream.write_all(body));
        }
    });
    address
}

/// What the files are, packed as the released ones are.
struct Release {
    server: SocketAddr,
    downloads: Value,
}

/// The names and contents the daemon must be handed.
const FILES: [(&str, &[u8]); 4] = [
    ("firecracker", b"the monitor"),
    ("cpu-template-helper", b"the helper"),
    ("kernel-x86_64", b"the kernel"),
    ("rootfs-x86_64.ext4", b"the root image"),
];

fn release(kernel_sha256: Option<&str>) -> Release {
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    for (member, content) in [("r/monitor", FILES[0].1), ("r/helper", FILES[1].1)] {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        tar.append_data(&mut header, member, content)
            .expect("pack a member");
    }
    let archive = tar
        .into_inner()
        .and_then(flate2::write::GzEncoder::finish)
        .expect("finish the archive");
    let image =
        ruzstd::encoding::compress_to_vec(FILES[3].1, ruzstd::encoding::CompressionLevel::Fastest);
    let kernel = FILES[2].1.to_vec();
    let file = |index: usize, member: Option<&str>| {
        let (name, content): (&str, &[u8]) = FILES[index];
        json!({"name": name, "member": member, "sha256": digest(content), "bytes": content.len()})
    };
    let server = serve(vec![
        ("fc.tgz", archive.clone()),
        ("kernel", kernel.clone()),
        ("rootfs.zst", image.clone()),
    ]);
    let download = |path: &str, content: &[u8], packing: &str, files: Value| {
        json!({
            "url": format!("http://{server}/{path}"),
            "sha256": digest(content),
            "bytes": content.len(),
            "packing": packing,
            "files": files,
        })
    };
    let mut kernel_download = download("kernel", &kernel, "plain", json!([file(2, None)]));
    if let Some(sha256) = kernel_sha256 {
        kernel_download["sha256"] = json!(sha256);
    }
    let downloads = json!([
        download(
            "fc.tgz",
            &archive,
            "tar_gzip",
            json!([file(0, Some("r/monitor")), file(1, Some("r/helper"))])
        ),
        kernel_download,
        download("rootfs.zst", &image, "zstd", json!([file(3, None)])),
    ]);
    Release { server, downloads }
}

/// What the daemon found in the directory it was given.
type Handed = Arc<Mutex<Option<(std::path::PathBuf, BTreeMap<String, Vec<u8>>)>>>;

fn daemon(downloads: Value, handed: Handed) -> impl Fn(&Request) -> Option<Result<Value, String>> {
    move |request| match request.method() {
        method::SANDBOX_STATUS => Some(Ok(json!({
            "state": "not_set_up",
            "what": "the sandbox is not set up",
            "downloads": downloads,
        }))),
        method::SANDBOX_SETUP => {
            let directory = std::path::PathBuf::from(
                request.params()["source_directory"]
                    .as_str()
                    .expect("a directory"),
            );
            let files = std::fs::read_dir(&directory)
                .expect("the source directory")
                .map(|entry| {
                    let path = entry.expect("an entry").path();
                    let name = path.file_name().expect("a name").to_string_lossy();
                    (
                        name.into_owned(),
                        std::fs::read(&path).expect("read a file"),
                    )
                })
                .collect();
            *handed.lock().expect("the record") = Some((directory, files));
            Some(Ok(json!({"state": "ready", "version": "v1.19.0"})))
        }
        _ => None,
    }
}

#[test]
fn a_setup_downloads_unpacks_and_hands_the_files_to_the_daemon() {
    let release = release(None);
    let handed = Handed::default();
    let output = run_against_scripted_daemon(
        &["sandbox", "setup"],
        daemon(release.downloads, Arc::clone(&handed)),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("Downloading"), "{stderr}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("The sandbox is ready"),
        "{output:?}"
    );
    let (directory, files) = handed.lock().expect("the record").take().expect("a setup");
    let expected: BTreeMap<String, Vec<u8>> = FILES
        .iter()
        .map(|(name, content)| ((*name).to_owned(), content.to_vec()))
        .collect();
    assert_eq!(files, expected, "served by {}", release.server);
    assert!(!directory.exists(), "the downloads are removed");
}

#[test]
fn a_download_that_is_not_the_released_one_is_never_handed_over() {
    let release = release(Some(&digest(b"another kernel")));
    let handed = Handed::default();
    let output = run_against_scripted_daemon(
        &["sandbox", "setup", "--json"],
        daemon(release.downloads, Arc::clone(&handed)),
    );
    assert!(!output.status.success());
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains("sandbox_unavailable"), "{output:?}");
    assert!(shown.contains("is not the released file"), "{shown}");
    assert!(handed.lock().expect("the record").is_none());
}

#[test]
fn a_setup_of_another_computer_names_the_command_to_run_there() {
    let output =
        run_against_scripted_daemon(&["--host", "elsewhere", "sandbox", "setup"], |_| None);
    assert!(!output.status.success());
    let shown = String::from_utf8_lossy(&output.stderr);
    assert!(
        shown.contains("`pohunek sandbox setup` on elsewhere"),
        "{shown}"
    );
}
