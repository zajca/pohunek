//! Whether a runtime's agent already trusts a folder, read from the agent's own
//! configuration.
//!
//! A runtime that asks about an unknown folder declares where it records the
//! answer:
//!
//! ```toml
//! [transfer.trust]
//! file = ".claude.json"
//! default_file = ".claude.json"
//! path = ["projects", "{folder}", "hasTrustDialogAccepted"]
//! trusted = true
//! ```
//!
//! `file` lies below the config home. `default_file`, when declared, lies below
//! the user's home and applies while the config home variable is unset or
//! empty. The daemon only reads: it takes the one value at `path`, keeps
//! nothing else of the file, and reports neither content nor parser messages,
//! because such a file also holds credentials.

// Rust guideline compliant 2026-12-22

use std::ffi::OsString;
use std::fmt;
use std::fs::OpenOptions;
use std::io::Read as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

use super::config_home::ConfigHome;
use super::definition::DefinitionError;
use crate::agent::is_plain_relative_path;

/// The path element that stands for the folder asked about.
pub const FOLDER_PLACEHOLDER: &str = "{folder}";

/// Longest declared path.
const MAX_PATH_ELEMENTS: usize = 8;

/// Longest declared file name, path element or trusted value, in bytes.
const MAX_DECLARED_BYTES: usize = 128;

/// Largest configuration file that is read.
const MAX_TRUST_FILE_BYTES: u64 = 32 * 1024 * 1024;

/// The value that records a trusted folder.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(untagged)]
pub(super) enum TrustedValue {
    /// A flag.
    Flag(bool),
    /// A named level.
    Level(String),
}

/// The raw `[transfer.trust]` table.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawFolderTrust {
    file: String,
    default_file: Option<String>,
    path: Vec<String>,
    trusted: TrustedValue,
}

/// How a configuration file is encoded, known from its suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Json,
    Toml,
}

impl Format {
    fn of(file: &str) -> Option<Self> {
        match Path::new(file).extension()?.to_str()? {
            "json" => Some(Self::Json),
            "toml" => Some(Self::Toml),
            _ => None,
        }
    }
}

/// What the agent's configuration says about one folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustState {
    /// The folder is recorded as trusted.
    Trusted,
    /// The configuration is readable and records no trust for the folder.
    NotTrusted,
    /// The configuration cannot be read or has another shape.
    Unknown,
}

/// A validated `[transfer.trust]` declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderTrust {
    file: String,
    default_file: Option<String>,
    format: Format,
    path: Vec<String>,
    trusted: TrustedValue,
}

fn field(field: &'static str, reason: &'static str) -> DefinitionError {
    DefinitionError::Field { field, reason }
}

fn plain_text(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_DECLARED_BYTES && !value.chars().any(char::is_control)
}

fn file_format(name: &'static str, file: &str) -> Result<Format, DefinitionError> {
    if file.len() > MAX_DECLARED_BYTES || !is_plain_relative_path(file) {
        return Err(field(name, "must be a bounded relative path"));
    }
    Format::of(file).ok_or_else(|| field(name, "must be a .json or .toml file"))
}

impl RawFolderTrust {
    pub(super) fn validated(&self) -> Result<FolderTrust, DefinitionError> {
        let format = file_format("transfer.trust.file", &self.file)?;
        if let Some(default_file) = &self.default_file {
            if file_format("transfer.trust.default_file", default_file)? != format {
                return Err(field(
                    "transfer.trust.default_file",
                    "must have the format of file",
                ));
            }
        }
        let folders = self
            .path
            .iter()
            .filter(|element| *element == FOLDER_PLACEHOLDER)
            .count();
        if self.path.len() > MAX_PATH_ELEMENTS
            || folders != 1
            || !self.path.iter().all(|element| plain_text(element))
        {
            return Err(field(
                "transfer.trust.path",
                "must be a short list of keys holding {folder} once",
            ));
        }
        if matches!(&self.trusted, TrustedValue::Level(level) if !plain_text(level)) {
            return Err(field("transfer.trust.trusted", "must be a short text"));
        }
        Ok(FolderTrust {
            file: self.file.clone(),
            default_file: self.default_file.clone(),
            format,
            path: self.path.clone(),
            trusted: self.trusted.clone(),
        })
    }
}

impl FolderTrust {
    /// The file a launch in the environment `lookup` describes would read, when
    /// that environment names a usable home.
    pub fn locate(
        &self,
        home: &ConfigHome,
        lookup: &dyn Fn(&str) -> Option<OsString>,
    ) -> Option<PathBuf> {
        let relocated = lookup(home.env()).is_some_and(|value| !value.is_empty());
        match &self.default_file {
            Some(default_file) if !relocated => lookup("HOME")
                .map(PathBuf::from)
                .filter(|user_home| user_home.is_absolute())
                .map(|user_home| user_home.join(default_file)),
            _ => Some(home.resolve(lookup).ok()?.join(&self.file)),
        }
    }

    /// What `file` records about `folder`. Blocking.
    ///
    /// An absent file is an agent that has trusted nothing.
    #[must_use]
    pub fn read(&self, file: &Path, folder: &str) -> TrustState {
        let opened = OpenOptions::new()
            .read(true)
            // A pipe or device at this place must not stall the reader.
            .custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed())
            .open(file);
        let source = match opened {
            Ok(source) => source,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return TrustState::NotTrusted
            }
            Err(_) => return TrustState::Unknown,
        };
        let regular = source
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() <= MAX_TRUST_FILE_BYTES);
        let mut text = String::new();
        if !regular
            || source
                .take(MAX_TRUST_FILE_BYTES + 1)
                .read_to_string(&mut text)
                .is_err()
            || u64::try_from(text.len()).map_or(true, |len| len > MAX_TRUST_FILE_BYTES)
        {
            return TrustState::Unknown;
        }
        let path: Vec<&str> = self
            .path
            .iter()
            .map(|element| {
                if element == FOLDER_PLACEHOLDER {
                    folder
                } else {
                    element.as_str()
                }
            })
            .collect();
        let walk = Walk {
            path: &path,
            trusted: &self.trusted,
        };
        // A parser message can quote the file, so it is dropped here.
        let found = match self.format {
            Format::Json => {
                let mut json = serde_json::Deserializer::from_str(&text);
                walk.deserialize(&mut json)
                    .ok()
                    .filter(|_| json.end().is_ok())
            }
            Format::Toml => walk.deserialize(toml::Deserializer::new(&text)).ok(),
        };
        found.unwrap_or(TrustState::Unknown)
    }
}

/// Follows the declared path through one document and skips everything else.
#[derive(Clone, Copy)]
struct Walk<'a> {
    /// The keys still to follow; empty at the value itself.
    path: &'a [&'a str],
    trusted: &'a TrustedValue,
}

impl<'de> DeserializeSeed<'de> for Walk<'_> {
    type Value = TrustState;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<TrustState, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Walk<'_> {
    type Value = TrustState;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a configuration value")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<TrustState, A::Error> {
        let Some((wanted, rest)) = self.path.split_first() else {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            return Ok(TrustState::Unknown);
        };
        // The last entry of a name wins, as in the agent's own parser.
        let mut state = TrustState::NotTrusted;
        while let Some(key) = map.next_key::<String>()? {
            if key == *wanted {
                state = map.next_value_seed(Walk { path: rest, ..self })?;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(state)
    }

    fn visit_bool<E>(self, v: bool) -> Result<TrustState, E> {
        Ok(match self.trusted {
            TrustedValue::Flag(flag) if self.path.is_empty() => state_of(*flag == v),
            _ => TrustState::Unknown,
        })
    }

    fn visit_str<E>(self, v: &str) -> Result<TrustState, E> {
        Ok(match self.trusted {
            TrustedValue::Level(level) if self.path.is_empty() => state_of(level == v),
            _ => TrustState::Unknown,
        })
    }

    fn visit_i64<E>(self, _: i64) -> Result<TrustState, E> {
        Ok(TrustState::Unknown)
    }

    fn visit_u64<E>(self, _: u64) -> Result<TrustState, E> {
        Ok(TrustState::Unknown)
    }

    fn visit_f64<E>(self, _: f64) -> Result<TrustState, E> {
        Ok(TrustState::Unknown)
    }

    fn visit_unit<E>(self) -> Result<TrustState, E> {
        Ok(TrustState::Unknown)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<TrustState, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(TrustState::Unknown)
    }
}

fn state_of(trusted: bool) -> TrustState {
    if trusted {
        TrustState::Trusted
    } else {
        TrustState::NotTrusted
    }
}
