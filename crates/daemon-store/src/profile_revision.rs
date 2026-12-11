//! The revision of one resolved host profile.

use std::fmt;

use protocol::{ErrorClass, ProtocolError};

/// Bytes of a profile revision: a 256-bit keyed MAC, hex encoded as 64 digits.
pub const PROFILE_REVISION_BYTES: usize = 32;

/// The revision of one resolved host profile: a keyed MAC over its launch
/// inputs, bound to this host's revision key.
///
/// Any edit to the inputs yields a different revision. Without the host key a
/// revision reveals nothing about `[env]` values, so it may be stored and
/// serialized as its 64-digit lowercase hex form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileRevision([u8; PROFILE_REVISION_BYTES]);

impl ProfileRevision {
    /// Builds a revision from its raw bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; PROFILE_REVISION_BYTES]) -> Self {
        Self(bytes)
    }

    /// The raw bytes of the revision.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; PROFILE_REVISION_BYTES] {
        &self.0
    }

    /// Parses the textual form of a revision.
    ///
    /// # Errors
    ///
    /// Returns `agent_profile_revision_invalid` unless `value` is exactly 64
    /// lowercase hex digits.
    pub fn parse(value: &str) -> Result<Self, ProtocolError> {
        let invalid = || {
            ProtocolError::new(
                ErrorClass::Runtime,
                "agent_profile_revision_invalid",
                "a profile revision is 64 lowercase hex digits",
                None,
            )
        };
        let digits = value.as_bytes();
        if digits.len() != PROFILE_REVISION_BYTES * 2 {
            return Err(invalid());
        }
        let mut bytes = [0_u8; PROFILE_REVISION_BYTES];
        for (index, slot) in bytes.iter_mut().enumerate() {
            let high = hex_digit(digits[index * 2]).ok_or_else(invalid)?;
            let low = hex_digit(digits[index * 2 + 1]).ok_or_else(invalid)?;
            *slot = (high << 4) | low;
        }
        Ok(Self(bytes))
    }
}

impl serde::Serialize for ProfileRevision {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for ProfileRevision {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(|error| serde::de::Error::custom(error.msg))
    }
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

impl fmt::Display for ProfileRevision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

#[cfg(test)]
mod tests {
    use super::ProfileRevision;

    #[test]
    fn revision_text_roundtrips_and_rejects_malformed_text() {
        let revision = ProfileRevision::from_bytes([0xab; super::PROFILE_REVISION_BYTES]);
        let text = revision.to_string();
        assert_eq!(text.len(), super::PROFILE_REVISION_BYTES * 2);
        assert_eq!(ProfileRevision::parse(&text).expect("roundtrip"), revision);
        let upper = text.to_ascii_uppercase();
        for bad in [
            "",
            "abc",
            upper.as_str(),
            &text[1..],
            &format!("{text}0"),
            "zz",
        ] {
            let error = ProfileRevision::parse(bad).expect_err("malformed revision");
            assert_eq!(error.code, "agent_profile_revision_invalid", "{bad}");
        }
    }
}
