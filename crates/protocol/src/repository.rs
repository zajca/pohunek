//! The identity of a repository, the same on every host that has a clone of it.
//!
//! The identity is `host/path` of the remote: scheme, user information, port and
//! a `.git` suffix are not part of it. User information can hold a credential,
//! so nothing of it may leave the host or reach a message.

// Rust guideline compliant 2026-06-26

/// Schemes whose URL names a repository on a host.
const REMOTE_SCHEMES: &[&str] = &["https", "http", "ssh", "git", "git+ssh", "ssh+git"];

/// The identity of the repository `remote` names, or `None` when it names none
/// another host could resolve: a local path, a `file:` URL or a malformed value.
///
/// Accepts a URL, the `user@host:path` form of SSH and an identity itself.
#[must_use]
pub fn repository_identity(remote: &str) -> Option<String> {
    let remote = remote.trim();
    let (authority, path) = if let Some((scheme, rest)) = remote.split_once("://") {
        if !REMOTE_SCHEMES.contains(&scheme.to_ascii_lowercase().as_str()) {
            return None;
        }
        rest.split_once('/')?
    } else {
        match (remote.find(':'), remote.find('/')) {
            // `host:path`, the colon before any slash.
            (Some(colon), slash) if slash.is_none_or(|slash| colon < slash) => {
                (&remote[..colon], &remote[colon + 1..])
            }
            // An identity: its first part is a host name with a dot.
            (None, Some(slash)) if remote[..slash].contains('.') && !remote.starts_with('.') => {
                (&remote[..slash], &remote[slash + 1..])
            }
            _ => return None,
        }
    };
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_user, host)| host);
    let host = host
        .rsplit_once(':')
        .filter(|(_, port)| port.bytes().all(|byte| byte.is_ascii_digit()))
        .map_or(host, |(host, _)| host)
        .to_ascii_lowercase();
    let path = path.trim_matches('/');
    let path = path
        .strip_suffix(".git")
        .unwrap_or(path)
        .trim_end_matches('/');
    let plain = |text: &str| {
        !text.is_empty()
            && !text
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '@' | '?' | '#'))
    };
    if !plain(&host) || !plain(path) || path.split('/').any(|part| part == ".." || part == ".") {
        return None;
    }
    Some(format!("{host}/{path}"))
}
