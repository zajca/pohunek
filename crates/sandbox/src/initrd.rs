//! The initial ramdisk of the guest: a `cpio` archive in the `newc` format
//! with the helper as `/init` and the directories it mounts on.

/// File type and mode of a directory.
const DIRECTORY: u32 = 0o040_755;
/// File type and mode of the helper.
const EXECUTABLE: u32 = 0o100_755;
/// File type and mode of the console device the kernel opens for `/init`.
const CHARACTER_DEVICE: u32 = 0o020_600;
/// Device numbers of the console.
const CONSOLE: (u32, u32) = (5, 1);
/// Name that ends an archive.
const TRAILER: &str = "TRAILER!!!";
/// Directories the helper mounts on.
const DIRECTORIES: [&str; 7] = ["dev", "proc", "sys", "root", "lower", "session", "tmp"];
/// Alignment of names and contents.
const ALIGNMENT: usize = 4;

/// Builds the ramdisk around the statically linked `helper`.
///
/// The bytes depend on the helper alone, so one helper always gives one
/// digest.
#[must_use]
pub fn archive(helper: &[u8]) -> Vec<u8> {
    let mut archive = Vec::new();
    let mut inode = 0;
    let mut add = |name: &str, mode: u32, device: (u32, u32), content: &[u8]| {
        inode += 1;
        let fields = [
            inode,
            mode,
            0,
            0,
            1,
            0,
            u32::try_from(content.len()).unwrap_or(u32::MAX),
            0,
            0,
            device.0,
            device.1,
            u32::try_from(name.len() + 1).unwrap_or(u32::MAX),
            0,
        ];
        archive.extend_from_slice(b"070701");
        for field in fields {
            archive.extend_from_slice(format!("{field:08x}").as_bytes());
        }
        archive.extend_from_slice(name.as_bytes());
        archive.push(0);
        pad(&mut archive);
        archive.extend_from_slice(content);
        pad(&mut archive);
    };
    for directory in DIRECTORIES {
        add(directory, DIRECTORY, (0, 0), &[]);
    }
    add("dev/console", CHARACTER_DEVICE, CONSOLE, &[]);
    add("init", EXECUTABLE, (0, 0), helper);
    add(TRAILER, 0, (0, 0), &[]);
    archive
}

fn pad(archive: &mut Vec<u8>) {
    archive.resize(archive.len().next_multiple_of(ALIGNMENT), 0);
}
