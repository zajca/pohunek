//! What a hostile guest reaches through the relay: nothing but filtered output,
//! a fixed status and well-formed hook reports.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use pohunek_sandbox::control::{send, GuestMessage, MAX_GUEST_MESSAGE_BYTES};
use pohunek_sandbox::relay::{hand_over, Connections, Status, MAX_HOOK_BYTES};

/// A relay with the test on the guest's side of every connection.
struct Relay {
    child: Child,
    control: UnixStream,
    terminal: UnixStream,
    status: UnixStream,
}

impl Relay {
    fn start(hooks: Option<&UnixListener>, hook_socket: Option<&Path>) -> Self {
        let (handover, stdin) = UnixStream::pair().expect("socket pair");
        let (control, relay_control) = UnixStream::pair().expect("socket pair");
        let (terminal, relay_terminal) = UnixStream::pair().expect("socket pair");
        let (status, relay_status) = UnixStream::pair().expect("socket pair");
        let mut command = Command::new(pohunek_test_support::bin_exe("pohunek-sandbox"));
        command.arg("relay");
        if let Some(socket) = hook_socket {
            command.arg("--hook-socket").arg(socket);
        }
        let child = command
            .env_clear()
            .stdin(Stdio::from(std::os::fd::OwnedFd::from(stdin)))
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the relay");
        hand_over(
            &handover,
            &Connections {
                control: relay_control.as_fd(),
                terminal: relay_terminal.as_fd(),
                status: relay_status.as_fd(),
                hooks: hooks.map(|listener| listener.as_fd()),
            },
        )
        .expect("hand over");
        Self {
            child,
            control,
            terminal,
            status,
        }
    }

    /// Closes the guest's side and returns what reached the terminal.
    fn finish(mut self) -> String {
        drop((self.control, self.terminal));
        let mut shown = String::new();
        self.child
            .stdout
            .take()
            .expect("piped output")
            .read_to_string(&mut shown)
            .expect("UTF-8 output");
        assert!(self.child.wait().expect("relay").success());
        shown
    }
}

#[test]
fn output_is_filtered_and_complete_before_the_status() {
    let mut relay = Relay::start(None, None);
    let output = b"before \x1b]52;c;aGk=\x07after\r\n";
    send(
        &mut relay.control,
        &GuestMessage::Exited {
            status: 3,
            output_bytes: output.len() as u64,
        },
        MAX_GUEST_MESSAGE_BYTES,
    )
    .expect("report");
    // The output arrives after the message that announced it.
    relay.terminal.write_all(output).expect("output");
    assert_eq!(
        Status::read(&mut relay.status).expect("status"),
        Status::Exited(3)
    );
    assert_eq!(relay.finish(), "before after\r\n");
}

#[test]
fn a_broken_control_message_tells_the_supervisor_nothing_but_lost() {
    for hostile in [
        u32::MAX.to_le_bytes().to_vec(),
        [&7_u32.to_le_bytes()[..], b"garbage"].concat(),
        [&2_u32.to_le_bytes()[..], b"{}"].concat(),
    ] {
        let mut relay = Relay::start(None, None);
        relay.control.write_all(&hostile).expect("send");
        assert_eq!(
            Status::read(&mut relay.status).expect("status"),
            Status::Lost,
            "{hostile:?}"
        );
        relay.finish();
    }

    // Text of a failed guest reaches the terminal only as quoted text.
    let mut relay = Relay::start(None, None);
    send(
        &mut relay.control,
        &GuestMessage::Failed {
            reason: "\x1b]52;c;aGk=\x07".to_owned(),
        },
        MAX_GUEST_MESSAGE_BYTES,
    )
    .expect("report");
    assert_eq!(
        Status::read(&mut relay.status).expect("status"),
        Status::Failed
    );
    let shown = relay.finish();
    assert!(
        !shown.contains('\x1b') && shown.contains("the guest failed"),
        "{shown:?}"
    );
}

#[test]
fn only_a_bounded_json_object_reaches_the_hook_socket() {
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let worker = UnixListener::bind(directory.path().join("hook.sock")).expect("worker socket");
    let guest_port = directory.path().join("hooks");
    let hooks = UnixListener::bind(&guest_port).expect("guest port");
    let relay = Relay::start(Some(&hooks), Some(&directory.path().join("hook.sock")));

    let ask = |line: &[u8]| {
        let mut stream = UnixStream::connect(&guest_port).expect("connect");
        // The relay may refuse and close while the bytes are still written.
        let _ = stream.write_all(line);
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer);
        answer
    };
    let mut overlong = vec![b'{'; MAX_HOOK_BYTES + 1];
    overlong.push(b'\n');
    for hostile in [
        b"not json\n".to_vec(),
        b"[1]\n".to_vec(),
        b" {}\n".to_vec(),
        b"{\"unfinished\": true}".to_vec(),
        overlong,
    ] {
        assert_eq!(ask(&hostile), b"", "{} bytes", hostile.len());
    }

    assert!(
        ends_while_trickled(&guest_port, Duration::from_secs(25)),
        "a report sent byte by byte holds the hook slot past its deadline"
    );

    // The next connection of the worker's socket is the well-formed report, so
    // none of the refused ones reached it.
    let answering = std::thread::spawn(move || {
        let (stream, _) = worker.accept().expect("a report");
        let mut line = String::new();
        BufReader::new(&stream)
            .read_line(&mut line)
            .expect("read the report");
        (&stream).write_all(b"{\"ok\":true}\n").expect("answer");
        (line, worker)
    });
    assert_eq!(ask(b"{\"type\":\"identity_report\"}\n"), b"{\"ok\":true}\n");
    let (line, worker) = answering.join().expect("worker");
    assert_eq!(line, "{\"type\":\"identity_report\"}\n");

    // Reports beyond the burst and the rate end unanswered.
    std::thread::spawn(move || {
        for stream in worker.incoming() {
            let stream = stream.expect("a report");
            let mut line = String::new();
            if BufReader::new(&stream).read_line(&mut line).is_ok() {
                let _ = (&stream).write_all(b"{\"ok\":true}\n");
            }
        }
    });
    let started = Instant::now();
    let flood: u64 = 400;
    let answered = (0..flood)
        .filter(|_| !ask(b"{\"type\":\"identity_report\"}\n").is_empty())
        .count();
    let answered = u64::try_from(answered).expect("a count");
    // The burst, and the rate for every second that began.
    let most = 100 + 20 * (started.elapsed().as_secs() + 1);
    assert!(
        answered < flood && answered <= most,
        "{answered} of {flood} answered, at most {most}"
    );
    relay.finish();
}

/// Whether the relay closes a connection that gets one byte at a time, within
/// `patience`. The wait for an answer paces the bytes.
fn ends_while_trickled(port: &std::path::Path, patience: Duration) -> bool {
    let mut stream = UnixStream::connect(port).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .expect("pace");
    let deadline = Instant::now() + patience;
    while Instant::now() < deadline {
        if stream.write_all(b"{").is_err() {
            return true;
        }
        match stream.read(&mut [0; 1]) {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            _ => return true,
        }
    }
    false
}
