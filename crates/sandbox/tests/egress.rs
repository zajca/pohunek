//! What a guest can and cannot reach: the class and route rules, the socket
//! filter and the guest's requests.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::net::{SocketAddr as UnixAddr, UnixListener, UnixStream};
use std::process::{Command, Stdio};

use pohunek_sandbox::egress::{
    check_route, decide, hand_over, restrict_sockets, Policy, Refusal, MAX_REQUEST_BYTES,
};

use crate::netns::{ip, run_inside, Peer};

fn refusal(policy: &Policy, host: &str, port: u16) -> Refusal {
    decide(policy, host, port).expect_err(host)
}

/// Port of the servers behind the home network and the VPN.
const SERVER_PORT: u16 = 8443;
/// Accepts connections on the address of its argument.
const SERVER: &str = "import socket, sys
server = socket.create_server((sys.argv[1], 8443), family=socket.AF_INET6 if ':' in sys.argv[1] else socket.AF_INET)
print('listening', flush=True)
while True:
    server.accept()[0].close()
";

#[test]
fn only_the_public_internet_through_a_default_route_is_reached() {
    run_inside(module_path!(), "routes_child", &[]);
}

/// A computer with a default route, a home network, public addresses of its
/// own and a VPN that takes a part; the home network and the VPN lead to the
/// returned namespace.
fn routed_computer() -> Peer {
    ip("link set lo up");
    ip("link add wan0 type veth peer name wan1");
    ip("link set wan0 up");
    ip("link set wan1 up");
    // The home network and the VPN lead to another namespace, where servers
    // really listen.
    let home = Peer::new();
    for link in ["lan", "vpn"] {
        ip(&format!(
            "link add {link}0 type veth peer name {link}1 netns {}",
            home.pid()
        ));
        ip(&format!("link set {link}0 up"));
    }
    for arguments in [
        "link set lo up",
        "link set lan1 up",
        "link set vpn1 up",
        "addr add 10.77.0.5/24 dev lan1",
        "-6 addr add 2a0e:aaaa:1::5/64 dev lan1 nodad",
        "addr add 100.90.0.7/16 dev vpn1",
        "addr add 45.77.1.1/32 dev lo",
    ] {
        let status = home
            .command("ip")
            .args(arguments.split_whitespace())
            .status()
            .expect("run ip in the other namespace");
        assert!(status.success(), "{arguments}");
    }
    ip("addr add 192.168.50.2/24 dev wan0");
    ip("route add default via 192.168.50.1 dev wan0");
    ip("-6 addr add 2a0e:1::2/64 dev wan0 nodad");
    ip("-6 route add default via 2a0e:1::1 dev wan0");
    // A home network with global IPv6 addresses, and this computer's own
    // public addresses.
    ip("addr add 10.77.0.1/24 dev lan0");
    ip("-6 addr add 2a0e:aaaa:1::1/64 dev lan0 nodad");
    ip("addr add 45.1.1.1/32 dev lo");
    // A VPN that takes only a part.
    ip("addr add 100.90.0.1/16 dev vpn0");
    ip("route add 45.77.0.0/16 via 100.90.0.7 dev vpn0");
    ip("-6 route add 2a0e:bbbb::/32 dev vpn0");
    home
}

#[test]
#[ignore = "runs inside namespaces made by the scenario above"]
fn routes_child() {
    let home = routed_computer();

    let policy = Policy::default();
    for address in ["45.0.0.9", "2a0e:9::9"] {
        let allowed = decide(&policy, address, 443).expect(address);
        assert_eq!(allowed[0].ip(), address.parse::<IpAddr>().expect("address"));
    }

    for (host, class) in [
        ("127.0.0.1", "loopback"),
        ("10.77.0.5", "private"),
        ("172.16.5.5", "private"),
        ("192.168.50.1", "private"),
        ("169.254.169.254", "link-local"),
        ("100.90.0.7", "carrier-grade NAT"),
        ("224.0.0.1", "multicast"),
        ("255.255.255.255", "reserved"),
        ("198.18.0.1", "benchmarking"),
        ("0.0.0.0", "unspecified"),
        ("::1", "non-global"),
        ("::", "non-global"),
        ("fd00::5", "non-global"),
        ("fe80::1", "non-global"),
        ("ff02::1", "non-global"),
        ("::ffff:127.0.0.1", "loopback"),
        ("::ffff:10.77.0.5", "private"),
        ("::127.0.0.1", "non-global"),
        ("64:ff9b::10.77.0.5", "private"),
        ("64:ff9b:1::10.77.0.5", "non-global"),
        ("2002:a4d:5::1", "6to4"),
        ("2001:0:4136:e378:8000:63bf:f5b2:fffa", "reserved"),
        ("2001:db8::1", "documentation"),
    ] {
        assert_eq!(refusal(&policy, host, 80), Refusal::Class(class), "{host}");
    }
    for host in [
        "127.1",
        "2130706433",
        "0x7f000001",
        "0177.0.0.1",
        "127.0.0.1.",
        "[::1]",
        "localhost",
        "fe80::1%lan0",
        "a b.example",
        "",
        ".",
    ] {
        assert_eq!(refusal(&policy, host, 80), Refusal::Malformed, "{host:?}");
    }
    assert_eq!(refusal(&policy, "45.0.0.9", 22), Refusal::Port(22));

    let listed = Policy {
        names: Some(vec!["allowed.example".to_owned()]),
        ..Policy::default()
    };
    assert_eq!(refusal(&listed, "45.0.0.9", 443), Refusal::NotListed);
    assert_eq!(refusal(&listed, "other.example", 443), Refusal::NotListed);

    // Routes: this computer, a home device and a partial VPN.
    let partial = |host: &str| match refusal(&policy, host, 443) {
        Refusal::Route(reason) => reason,
        other => panic!("{host}: {other}"),
    };
    assert!(partial("45.1.1.1").contains("this computer"));
    // An IPv4 address written as IPv6 is sent over IPv4, so IPv4's routes
    // decide, not the IPv6 default route.
    assert!(partial("::ffff:45.1.1.1").contains("this computer"));
    assert!(partial("::ffff:45.77.1.1").contains("VPN"));
    for host in ["2a0e:aaaa:1::5", "45.77.1.1", "2a0e:bbbb::5"] {
        assert!(partial(host).contains("VPN"), "{host}");
    }

    // With the checks off the same destinations are reachable, so the rules
    // are what keeps a guest from them: on this computer, at home and in the
    // VPN.
    // hermetic-allowed: #2929 the listener is kept; the address exists only in this namespace
    let listener = TcpListener::bind(("45.1.1.1", 0)).expect("listen");
    TcpStream::connect(listener.local_addr().expect("address")).expect("this computer");
    for address in ["2a0e:aaaa:1::5", "45.77.1.1"] {
        let mut server = home
            .command("python3")
            .args(["-I", "-c", SERVER, address])
            .stdout(Stdio::piped())
            .spawn()
            .expect("start a server");
        let mut line = String::new();
        BufReader::new(server.stdout.take().expect("piped output"))
            .read_line(&mut line)
            .expect("the server listens");
        let address: IpAddr = address.parse().expect("address");
        TcpStream::connect((address, SERVER_PORT)).expect("reachable without the rules");
        server.kill().expect("stop the server");
        server.wait().expect("reap the server");
    }

    // One half route is a split VPN.
    ip("route add 0.0.0.0/1 dev vpn0");
    assert!(partial("45.0.0.9").contains("VPN"));
    // Both halves through one device take everything: a default route.
    ip("route add 128.0.0.0/1 dev vpn0");
    check_route("45.0.0.9".parse().expect("address")).expect("two halves");
    check_route("200.0.0.9".parse().expect("address")).expect("two halves");
    assert!(partial("45.77.1.1").contains("VPN"));
    // Halves through different devices are two partial routes.
    ip("route del 128.0.0.0/1 dev vpn0");
    ip("route add 128.0.0.0/1 via 192.168.50.1 dev wan0");
    assert!(partial("45.0.0.9").contains("VPN"));
    assert!(partial("200.0.0.9").contains("VPN"));
    // IPv6 half routes are refused.
    ip("-6 route add 2000::/1 dev vpn0");
    assert!(partial("2a0e:9::9").contains("VPN"));

    // A VPN with a routing table of its own, chosen by a policy rule, has a
    // default route there.
    ip("route add default dev vpn0 table 100");
    ip("rule add to 45.200.0.0/16 lookup 100");
    check_route("45.200.0.1".parse().expect("address")).expect("its own default route");
}

#[test]
fn the_socket_filter_closes_the_way_to_the_hosts_abstract_sockets() {
    let name = format!("pohunek-sandbox-egress-{}", std::process::id());
    let _listener =
        UnixListener::bind_addr(&UnixAddr::from_abstract_name(&name).expect("abstract address"))
            .expect("listen on an abstract socket");
    // The filter cannot be removed again, so each side runs in its own process.
    for restricted in ["no", "yes"] {
        let status = Command::new(std::env::current_exe().expect("test executable"))
            .args(pohunek_test_support::exact_test_filter(
                module_path!(),
                "filter_child",
            ))
            .args(["--ignored", "--test-threads", "1"])
            .env("PROBE_RESTRICT", restricted)
            .env("PROBE_ABSTRACT", &name)
            .stdout(Stdio::null())
            .status()
            .expect("run the child");
        assert!(status.success(), "restricted: {restricted}");
    }
}

/// Asks the kernel, past every wrapper, for what a filter must refuse.
const RAW_CALLS: &str = "import ctypes
call = ctypes.CDLL(None, use_errno=True).syscall
def errno(*arguments):
    ctypes.set_errno(0)
    call(*arguments)
    return ctypes.get_errno()
buffer = ctypes.create_string_buffer(256)
# x32 socket, io_uring_setup and a netlink protocol other than the routes.
print(errno(0x40000000 | 41, 2, 1, 0), errno(425, 1, buffer), errno(41, 16, 3, 9))
";

#[test]
#[ignore = "the restricted and unrestricted halves of the scenario above"]
fn filter_child() {
    let restrict = std::env::var("PROBE_RESTRICT").expect("probe mode") == "yes";
    if restrict {
        restrict_sockets().expect("apply the filter");
    }
    let name = std::env::var("PROBE_ABSTRACT").expect("abstract name");
    let address = UnixAddr::from_abstract_name(name).expect("abstract address");
    let denied = |result: std::io::Result<()>| {
        result.err().map(|error| error.kind()) == Some(std::io::ErrorKind::PermissionDenied)
    };
    assert_eq!(
        denied(UnixStream::connect_addr(&address).map(drop)),
        restrict,
        "abstract socket"
    );
    assert_eq!(
        denied(UnixStream::pair().map(drop)),
        restrict,
        "socket pair"
    );
    // hermetic-allowed: #2929 binding shows the family is open; nothing uses the number
    TcpListener::bind("127.0.0.1:0").expect("IPv4 stays open");
    // hermetic-allowed: #2929 binding shows the family is open; nothing uses the number
    std::net::UdpSocket::bind("[::1]:0").expect("IPv6 stays open");
    // Whatever the routes of this host say, the question itself is answered.
    if let Err(refusal) = check_route("8.8.8.8".parse().expect("address")) {
        let refusal = refusal.to_string();
        assert!(!refusal.contains("Operation not permitted"), "{refusal}");
    }
    // Inherited by the interpreter.
    let output = Command::new("python3")
        .args(["-I", "-c", RAW_CALLS])
        .stdin(Stdio::null())
        .output()
        .expect("run python3");
    assert!(output.status.success(), "{output:?}");
    let errnos = String::from_utf8_lossy(&output.stdout);
    if restrict {
        assert_eq!(errnos.trim(), "1 1 1", "every call is refused with EPERM");
    } else {
        assert_ne!(errnos.trim(), "1 1 1", "the calls work without the filter");
    }
}

#[test]
fn a_malformed_request_gets_no_answer_and_a_refused_one_says_no() {
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let port = directory.path().join("net");
    let listener = UnixListener::bind(&port).expect("guest port");
    let (handover, stdin) = UnixStream::pair().expect("socket pair");
    let mut egress = Command::new(pohunek_test_support::bin_exe("pohunek-sandbox"))
        .args(["egress", "--policy", r#"{"ports":[443],"names":null}"#])
        .env_clear()
        .stdin(Stdio::from(std::os::fd::OwnedFd::from(stdin)))
        .stdout(Stdio::piped())
        .spawn()
        .expect("start egress");
    hand_over(&handover, &listener).expect("hand over");

    let ask = |request: &[u8]| {
        let mut stream = UnixStream::connect(&port).expect("connect");
        // Egress may close while the bytes are still written.
        let _ = stream.write_all(request);
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer);
        answer
    };
    let mut overlong = br#"{"type":"resolve","name":""#.to_vec();
    overlong.resize(MAX_REQUEST_BYTES * 2, b'a');
    for hostile in [
        b"not json\n".to_vec(),
        br#"{"type":"listen"}"#.to_vec(),
        br#"{"type":"connect","host":"45.0.0.9","port":443,"extra":1}"#.to_vec(),
        overlong,
        Vec::new(),
    ] {
        assert_eq!(ask(&hostile), b"", "{} bytes", hostile.len());
    }
    for refused in [
        br#"{"type":"connect","host":"127.0.0.1","port":443}
"#
        .to_vec(),
        br#"{"type":"connect","host":"45.0.0.9","port":22}
"#
        .to_vec(),
        br#"{"type":"resolve","name":"no-such-name.invalid"}
"#
        .to_vec(),
        br#"{"type":"connect","host":"a\u001b[31m","port":443}
"#
        .to_vec(),
    ] {
        assert_eq!(ask(&refused), b"-");
    }
    // What a policy refused is reported; a name without an address is not.
    let mut reports = BufReader::new(egress.stdout.take().expect("piped output")).lines();
    let mut report = || -> serde_json::Value {
        let line = reports.next().expect("a report").expect("read a report");
        serde_json::from_str(&line).expect("a report is JSON")
    };
    let loopback = report();
    assert_eq!(loopback["host"], "127.0.0.1");
    assert_eq!(loopback["port"], 443);
    assert_eq!(loopback["reason"], "loopback addresses are refused");
    let closed = report();
    assert_eq!(
        (&closed["host"], &closed["port"]),
        (&"45.0.0.9".into(), &22.into())
    );
    assert_eq!(closed["reason"], "port 22 is not open");
    let written = report();
    assert_eq!(written["host"], "a\u{1b}[31m");
    assert_eq!(written["reason"], "not a name or an address");
    // The process that answered runs under the filter: mode 2 is a filter.
    let status = std::fs::read_to_string(format!("/proc/{}/status", egress.id()))
        .expect("read the status of egress");
    assert!(status.contains("\nSeccomp:\t2\n"), "{status}");
    egress.kill().expect("stop egress");
    egress.wait().expect("reap egress");
}
