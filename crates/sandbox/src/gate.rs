//! The launch gate: what a guest reports about its processor before it mounts a
//! disk a guest has written, and the host's answer.
//!
//! The report is read while only the guest kernel and helper have run, so it
//! can be trusted. It has one fixed size and nothing else is read from the
//! guest before the answer.

use std::io::{self, Read, Write};

/// Bytes of one report.
pub const REPORT_BYTES: usize = 16;
/// First bytes of a report; the digit is the frame's version.
const MAGIC: [u8; 4] = *b"pkg1";
/// `CPUID` leaf 1, register ECX: the VMX feature bit of Intel.
const VMX_BIT: u32 = 1 << 5;
/// `CPUID` leaf `0x8000_0001`, register ECX: the SVM feature bit of AMD.
const SVM_BIT: u32 = 1 << 2;

/// The processor features a guest sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuReport {
    /// `CPUID` leaf 1, register ECX.
    pub leaf_1_ecx: u32,
    /// `CPUID` leaf `0x8000_0001`, register ECX.
    pub leaf_8000_0001_ecx: u32,
}

impl CpuReport {
    /// Reads the features of the processor this code runs on.
    #[cfg(target_arch = "x86_64")]
    #[must_use]
    pub fn of_this_processor() -> Self {
        use std::arch::x86_64::__cpuid;
        Self {
            leaf_1_ecx: __cpuid(1).ecx,
            leaf_8000_0001_ecx: __cpuid(0x8000_0001).ecx,
        }
    }

    /// The frame that carries this report.
    #[must_use]
    pub fn encode(self) -> [u8; REPORT_BYTES] {
        let mut frame = [0; REPORT_BYTES];
        frame[..4].copy_from_slice(&MAGIC);
        frame[4..8].copy_from_slice(&self.leaf_1_ecx.to_le_bytes());
        frame[8..12].copy_from_slice(&self.leaf_8000_0001_ecx.to_le_bytes());
        frame
    }

    /// Reads a report from its frame, or `None` for anything else.
    #[must_use]
    pub fn decode(frame: &[u8; REPORT_BYTES]) -> Option<Self> {
        let word = |at: usize| {
            u32::from_le_bytes([frame[at], frame[at + 1], frame[at + 2], frame[at + 3]])
        };
        (frame[..4] == MAGIC && word(12) == 0).then(|| Self {
            leaf_1_ecx: word(4),
            leaf_8000_0001_ecx: word(8),
        })
    }

    /// The virtualization extension the guest can see, if any.
    #[must_use]
    pub fn visible_virtualization(self) -> Option<&'static str> {
        if self.leaf_8000_0001_ecx & SVM_BIT != 0 {
            Some("SVM")
        } else if self.leaf_1_ecx & VMX_BIT != 0 {
            Some("VMX")
        } else {
            None
        }
    }
}

/// The host's answer to a report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Go on: mount the disks and run the program.
    Go,
    /// Power off.
    Stop,
}

impl Answer {
    const fn byte(self) -> u8 {
        match self {
            Self::Go => 1,
            Self::Stop => 0,
        }
    }
}

/// Sends the guest's report and returns whether the host lets it go on. Every
/// answer but an explicit [`Answer::Go`] is a stop.
///
/// # Errors
///
/// Returns the error of the stream.
pub fn report(host: &mut (impl Read + Write), report: CpuReport) -> io::Result<Answer> {
    host.write_all(&report.encode())?;
    let mut answer = [0];
    host.read_exact(&mut answer)?;
    Ok(if answer[0] == Answer::Go.byte() {
        Answer::Go
    } else {
        Answer::Stop
    })
}

/// Reads one report from the guest, judges it and answers.
///
/// Returns why the machine must be stopped, or `Ok(Ok(()))` when the guest was
/// told to go on. The caller bounds the time the guest has.
///
/// # Errors
///
/// Returns the error of the stream, such as the guest closing it early.
pub fn judge(
    guest: &mut (impl Read + Write),
    seen: &mut Option<CpuReport>,
) -> io::Result<Result<(), String>> {
    let mut frame = [0; REPORT_BYTES];
    guest.read_exact(&mut frame)?;
    *seen = CpuReport::decode(&frame);
    let verdict = match *seen {
        None => Err("the guest sent no processor report".to_owned()),
        Some(report) => match report.visible_virtualization() {
            Some(extension) => Err(format!(
                "the guest sees {extension}, so the processor template is not applied"
            )),
            None => Ok(()),
        },
    };
    let answer = if verdict.is_ok() {
        Answer::Go
    } else {
        Answer::Stop
    };
    guest.write_all(&[answer.byte()])?;
    Ok(verdict)
}
