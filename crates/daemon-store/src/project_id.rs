//! Derive a project's stable id from its canonical `git_common_dir`.

use std::path::Path;

/// FNV-1a 64-bit offset basis.
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
/// FNV-1a 64-bit prime.
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Derive a project's stable id from its canonical `git_common_dir`.
///
/// `"p-"` + the first 8 hex digits of the FNV-1a 64-bit hash of the key's bytes.
/// FNV-1a is dependency-free and deterministic across restarts and processes, so
/// the id is reproducible without persisting a counter: the path is the key, the
/// id is a short, collision-resistant handle surfaced only when two projects on
/// one host share a label (design Decision 2). The caller passes the *canonical*
/// common dir so two spellings of one repo (symlinks) yield one id.
#[must_use]
pub fn project_id(git_common_dir: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;

    let mut hash = FNV_OFFSET_BASIS;
    for &byte in git_common_dir.as_os_str().as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    let hex = format!("{hash:016x}");
    format!("p-{}", &hex[..8])
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::project_id;

    #[test]
    fn project_id_is_stable_prefixed_and_path_specific() {
        let id = project_id(Path::new("/home/u/Code/ui/.git"));
        assert!(id.starts_with("p-"), "id must be prefixed: {id}");
        assert_eq!(id.len(), "p-".len() + 8, "id is p- plus 8 hex digits: {id}");
        assert!(
            id["p-".len()..].chars().all(|c| c.is_ascii_hexdigit()),
            "id body must be hex: {id}"
        );
        // Deterministic for one path, distinct across paths.
        assert_eq!(id, project_id(Path::new("/home/u/Code/ui/.git")));
        assert_ne!(id, project_id(Path::new("/home/u/Code/api/.git")));
    }
}
