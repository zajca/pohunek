//! The work a guest starts from: a repository cloned on its session disk, with
//! the read-only seed disk as its alternate.

// Rust guideline compliant 2026-12-22

use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

/// Longest path, name, branch or address of a checkout, in bytes.
const MAX_CHECKOUT_TEXT_BYTES: usize = 1024;
/// Room the checkout of a start message takes at most: its five texts with
/// their escapes, and the field names.
pub(crate) const MAX_CHECKOUT_MESSAGE_BYTES: usize = 6 * 5 * MAX_CHECKOUT_TEXT_BYTES;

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
        let id = matches!(self.commit.len(), 40 | 64)
            && self.commit.bytes().all(|byte| byte.is_ascii_hexdigit());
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
