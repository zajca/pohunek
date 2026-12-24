//! The work a guest starts from: a repository cloned on its session disk, with
//! the read-only seed disk as its alternate.

// Rust guideline compliant 2026-12-22

use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

/// Longest path, name, branch or address of a checkout, in bytes.
const MAX_CHECKOUT_TEXT_BYTES: usize = 1024;
/// Room the checkout of a start message takes at most: its seven texts with
/// their escapes, and the field names.
pub(crate) const MAX_CHECKOUT_MESSAGE_BYTES: usize = 6 * 7 * MAX_CHECKOUT_TEXT_BYTES;

/// What the guest checks out. The host writes it; nothing of it is secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkout {
    /// Where the repository is in the guest.
    pub path: String,
    /// The commit the work starts from, as the seed holds it.
    pub commit: String,
    /// The branch checked out at that commit.
    pub branch: String,
    /// Name of the commits made inside.
    pub author_name: String,
    /// E-mail address of the commits made inside.
    pub author_email: String,
    /// When the session first started, in seconds since 1970: a commit dated
    /// later is the session's own.
    pub started: u64,
    /// A ref the guest gets beside the branch, at a commit the seed holds too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_ref: Option<ExtraRef>,
}

/// One ref of the guest's clone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtraRef {
    /// Its full name, below `refs/`.
    pub name: String,
    /// The commit it names.
    pub commit: String,
}

/// Whether `text` is a full object id.
fn is_object_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl Checkout {
    /// Whether every field can be used as it is: a direct absolute path, a
    /// full object id, a branch that is no option, and texts of one line.
    #[must_use]
    pub fn is_well_formed(&self) -> bool {
        let line = |text: &str| {
            text.len() <= MAX_CHECKOUT_TEXT_BYTES && !text.chars().any(char::is_control)
        };
        let path = Path::new(&self.path);
        let direct = path.is_absolute()
            && path
                .components()
                .all(|part| matches!(part, Component::RootDir | Component::Normal(_)));
        let id = is_object_id(&self.commit)
            && self.extra_ref.as_ref().is_none_or(|extra| {
                extra.name.starts_with("refs/") && line(&extra.name) && is_object_id(&extra.commit)
            });
        let branch = !self.branch.is_empty() && !self.branch.starts_with('-');
        direct
            && id
            && branch
            && [
                &self.path,
                &self.branch,
                &self.author_name,
                &self.author_email,
            ]
            .into_iter()
            .all(|text| line(text))
    }
}
