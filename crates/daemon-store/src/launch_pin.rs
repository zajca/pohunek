//! The runtime identity a persisted launch snapshot was frozen with.

use protocol::LaunchBinding;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The runtime identity a persisted launch snapshot was frozen with.
///
/// A snapshot written without a pin is [`LaunchPin::Unpinned`]: nothing proves
/// which definition it was launched from, so it may only resume while its
/// runtime still resolves to a built-in.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LaunchPin {
    /// No recorded launch binding.
    #[default]
    Unpinned,
    /// The binding of the definition the session was launched from. Boxed so
    /// the launch snapshot stays small in the futures that carry it.
    Pinned(Box<LaunchBinding>),
}

impl LaunchPin {
    /// Whether no binding was recorded.
    #[must_use]
    pub fn is_unpinned(&self) -> bool {
        matches!(self, Self::Unpinned)
    }

    /// The recorded binding, if any.
    #[must_use]
    pub fn binding(&self) -> Option<&LaunchBinding> {
        match self {
            Self::Unpinned => None,
            Self::Pinned(binding) => Some(binding.as_ref()),
        }
    }
}

impl Serialize for LaunchPin {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.binding().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for LaunchPin {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(Option::<LaunchBinding>::deserialize(deserializer)?
            .map_or(Self::Unpinned, |binding| Self::Pinned(Box::new(binding))))
    }
}
