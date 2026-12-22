//! The launch gate as the host answers it.

use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixStream;

use pohunek_sandbox::gate::{judge, report, Answer, CpuReport, REPORT_BYTES};

const VMX: u32 = 1 << 5;
const SVM: u32 = 1 << 2;

/// The host's verdict and the guest's answer for one report.
fn exchange(sent: CpuReport) -> (Result<(), String>, Answer) {
    let (mut host, mut guest) = UnixStream::pair().expect("socket pair");
    std::thread::scope(|scope| {
        let guest = scope.spawn(move || report(&mut guest, sent).expect("guest report"));
        let verdict = judge(&mut host, &mut None).expect("host judgement");
        (verdict, guest.join().expect("guest thread"))
    })
}

#[test]
fn only_a_guest_without_virtualization_is_let_on() {
    let hidden = CpuReport {
        leaf_1_ecx: !VMX,
        leaf_8000_0001_ecx: !SVM,
    };
    assert_eq!(exchange(hidden), (Ok(()), Answer::Go));

    for (extension, seen) in [
        (
            "SVM",
            CpuReport {
                leaf_8000_0001_ecx: SVM,
                ..hidden
            },
        ),
        (
            "VMX",
            CpuReport {
                leaf_1_ecx: VMX,
                ..hidden
            },
        ),
    ] {
        let (verdict, answer) = exchange(seen);
        assert_eq!(answer, Answer::Stop, "{extension}");
        let reason = verdict.expect_err(extension);
        assert!(reason.contains(extension), "{reason}");
    }
}

#[test]
fn anything_but_a_whole_report_stops_the_machine() {
    let valid = CpuReport {
        leaf_1_ecx: 0,
        leaf_8000_0001_ecx: 0,
    }
    .encode();
    let mut wrong_magic = valid;
    wrong_magic[0] ^= 1;
    let mut trailing = valid;
    trailing[REPORT_BYTES - 1] = 1;
    for frame in [wrong_magic, trailing, [0xff; REPORT_BYTES]] {
        let (mut host, mut guest) = UnixStream::pair().expect("socket pair");
        guest.write_all(&frame).expect("send");
        assert!(
            judge(&mut host, &mut None).expect("judged").is_err(),
            "{frame:?}"
        );
        let mut answer = [9];
        guest.read_exact(&mut answer).expect("answer");
        assert_eq!(answer, [0], "{frame:?}");
    }

    // A guest that closes early, or never writes, gets no go either.
    let (mut host, mut guest) = UnixStream::pair().expect("socket pair");
    guest.write_all(&valid[..REPORT_BYTES - 1]).expect("send");
    drop(guest);
    judge(&mut host, &mut None).expect_err("a short report is an error");
}
