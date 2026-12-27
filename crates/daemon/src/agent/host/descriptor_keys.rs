//! The descriptor key-set guard: every change to a key, a value shape or a
//! serde enum variant in a descriptor or detection manifest goes through a
//! feature gate, recorded in `fixtures/descriptor-keys.txt`.
//!
//! A recording [`serde::Deserializer`] derives the accepted key paths,
//! value shapes and enum variants of the `Raw*` structs. Requiredness is
//! decided inside the recorder: it re-drives the root once per path with
//! that field withheld, and only a `missing_field` error for the withheld
//! name means `required`. The guard runs only under `#[cfg(test)]`; no
//! loader path calls it, so it can never refuse a published descriptor
//! (#2835, ruling a-51efe7094a96).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::rc::Rc;

use serde::de::{
    self, Deserialize, DeserializeSeed, EnumAccess, MapAccess, SeqAccess, VariantAccess, Visitor,
};
use serde::Deserializer;

use super::commands::{RawCommand, RawCommandsDocument, RawContextDocument};
use super::definition::RawDefinition;
use persisted_shape::descriptor_rows::{ancestors, split_row, unparented_required, SnapshotRow};

use super::features::{
    GateRule, FEATURE_GATES, FEATURE_REQUIRED_KEYS, MANIFEST_COVERED_KEYS, RUNTIME_FEATURES,
};
use super::setup::RawSetup;
use super::transcripts::TranscriptParser;
use super::DATA_DRIVEN_PARSERS;
use crate::detect::manifest::RawManifest;

/// One document kind a descriptor or manifest can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Command,
    Commands,
    Context,
    Manifest,
    Runtime,
    Setup,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Command => "command",
            Self::Commands => "commands",
            Self::Context => "context",
            Self::Manifest => "manifest",
            Self::Runtime => "runtime",
            Self::Setup => "setup",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "command" => Self::Command,
            "commands" => Self::Commands,
            "context" => Self::Context,
            "manifest" => Self::Manifest,
            "runtime" => Self::Runtime,
            "setup" => Self::Setup,
            _ => return None,
        })
    }
}

/// One derived identity: a key path with one value shape, or one enum
/// variant row at a path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Derived {
    kind: Kind,
    path: String,
    shape: String,
}

/// The guard's refusal inside a drive: only a `missing_field` of the
/// withheld name is classified; any other error fails the guard loudly.
enum DriveError {
    MissingField(String),
    Other(String),
}

impl fmt::Debug for DriveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingField(field) => write!(f, "missing field `{field}`"),
            Self::Other(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for DriveError {}

impl fmt::Display for DriveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingField(field) => write!(f, "missing field `{field}`"),
            Self::Other(message) => write!(f, "{message}"),
        }
    }
}

impl de::Error for DriveError {
    fn missing_field(field: &'static str) -> Self {
        Self::MissingField(field.to_owned())
    }

    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self::Other(msg.to_string())
    }
}

/// Recorder state shared by every nested deserialization in one drive.
#[derive(Default)]
struct State {
    identities: BTreeSet<Derived>,
    kind: Option<Kind>,
    withheld: Option<String>,
    last_probe_open: bool,
    stack: Vec<&'static str>,
}

type Shared = Rc<RefCell<State>>;

/// The recording deserializer: permissive for every shape, and it records
/// each visited value shape, struct field and enum variant at its dotted
/// path (`[]` for array items, `*` for free map keys).
#[derive(Clone)]
struct Recorder {
    state: Shared,
    path: String,
}

impl Recorder {
    fn child(&self, segment: &str) -> Self {
        Self {
            state: Rc::clone(&self.state),
            path: if self.path.is_empty() {
                segment.to_owned()
            } else {
                format!("{}.{}", self.path, segment)
            },
        }
    }

    fn suffixed(&self, suffix: &str) -> Self {
        Self {
            state: Rc::clone(&self.state),
            path: format!("{}{}", self.path, suffix),
        }
    }

    fn record(&self, shape: &str) {
        let mut state = self.state.borrow_mut();
        if let Some(kind) = state.kind {
            state.identities.insert(Derived {
                kind,
                path: self.path.clone(),
                shape: shape.to_owned(),
            });
        }
    }

    fn record_variant(&self, variant: &str) {
        let mut state = self.state.borrow_mut();
        if let Some(kind) = state.kind {
            state.identities.insert(Derived {
                kind,
                path: self.path.clone(),
                shape: format!("variant:{variant}"),
            });
        }
    }

    fn at_root(&self) -> bool {
        self.path.is_empty()
    }

    fn drive_struct<'de, V>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        // A struct already on the stack is the recursive cut: record the
        // shape and drive an empty map. Every existing recursive field is
        // optional, so the empty map succeeds.
        if self.state.borrow().stack.contains(&name) {
            self.record("recursive");
            return visitor.visit_map(EmptyMap);
        }
        // serde_derive puts aliases into `FIELDS`, so a future
        // `#[serde(alias)]` makes one field name appear twice. Fail loudly
        // with the path and the alias hint instead of recording garbage.
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        for field in fields {
            if !seen.insert(*field) {
                return Err(DriveError::Other(format!(
                    "struct `{name}` lists field `{field}` twice at `{}`: serde_derive puts \
                     aliases into the field list, so a `#[serde(alias)]` on this field makes \
                     the recorder yield it twice; handle the alias in this change",
                    self.path
                )));
            }
        }
        let at_root = self.at_root();
        if !at_root {
            self.record("table");
        }
        self.state.borrow_mut().stack.push(name);
        self.state.borrow_mut().last_probe_open = false;
        let withheld = self.state.borrow().withheld.clone();
        let drive = StructDrive {
            recorder: self.clone(),
            fields: fields.iter().copied().collect(),
            withheld,
            pending: None,
            probe_offered: false,
        };
        let result = visitor.visit_map(drive);
        self.state.borrow_mut().stack.pop();
        match result {
            Ok(value) => {
                // The open-table probe ran as the last key of the drive:
                // acceptance records `open-table`, refusal keeps `table`.
                if !at_root && self.state.borrow().last_probe_open {
                    self.record("open-table");
                }
                Ok(value)
            }
            Err(error) => Err(error),
        }
    }
}

impl<'de> Deserializer<'de> for Recorder {
    type Error = DriveError;

    serde::forward_to_deserialize_any! {
        bytes byte_buf
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        visitor.visit_some(self)
    }

    fn deserialize_unit<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("unit");
        visitor.visit_unit()
    }

    fn deserialize_unit_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("unit");
        visitor.visit_unit()
    }

    fn deserialize_newtype_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("array");
        visitor.visit_seq(OneSeq {
            recorder: Some(self.suffixed("[]")),
        })
    }

    fn deserialize_tuple<V>(self, _len: usize, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.deserialize_seq(visitor)
    }

    fn deserialize_map<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("map");
        visitor.visit_map(GenericMap {
            recorder: self.suffixed(".*"),
            yielded: false,
        })
    }

    fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("any");
        visitor.visit_unit()
    }

    fn deserialize_bool<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("bool");
        visitor.visit_bool(false)
    }

    fn deserialize_i8<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("i8");
        visitor.visit_i8(0)
    }

    fn deserialize_i16<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("i16");
        visitor.visit_i16(0)
    }

    fn deserialize_i32<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("i32");
        visitor.visit_i32(0)
    }

    fn deserialize_i64<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("i64");
        visitor.visit_i64(0)
    }

    fn deserialize_i128<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("i128");
        visitor.visit_i128(0)
    }

    fn deserialize_u8<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("u8");
        visitor.visit_u8(0)
    }

    fn deserialize_u16<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("u16");
        visitor.visit_u16(0)
    }

    fn deserialize_u32<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("u32");
        visitor.visit_u32(0)
    }

    fn deserialize_u64<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("u64");
        visitor.visit_u64(0)
    }

    fn deserialize_u128<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("u128");
        visitor.visit_u128(0)
    }

    fn deserialize_f32<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("f32");
        visitor.visit_f32(0.0)
    }

    fn deserialize_f64<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("f64");
        visitor.visit_f64(0.0)
    }

    fn deserialize_char<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("char");
        visitor.visit_char('\0')
    }

    fn deserialize_string<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("string");
        visitor.visit_string(String::new())
    }

    fn deserialize_str<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("string");
        visitor.visit_borrowed_str("")
    }

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        // Content-buffered values (`toml::Value`, the untagged
        // `MatcherInput`) arrive here. A string value satisfies both: the
        // untagged enum matches its `One` variant, and `toml::Value`
        // accepts any value. No inner keys are recorded: the opaque value
        // is opaque, and its entries are rows of their own kind.
        self.record("any");
        visitor.visit_str("")
    }

    fn deserialize_struct<V>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.drive_struct(name, fields, visitor)
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.record("enum");
        visitor.visit_enum(EnumDrive {
            recorder: self,
            variants,
        })
    }

    fn deserialize_identifier<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        visitor.visit_str("")
    }

    fn is_human_readable(&self) -> bool {
        true
    }
}

/// A map that yields nothing; used for the recursive cut.
struct EmptyMap;

impl<'de> MapAccess<'de> for EmptyMap {
    type Error = DriveError;

    fn next_key_seed<K>(&mut self, _seed: K) -> Result<Option<K::Value>, DriveError>
    where
        K: DeserializeSeed<'de>,
    {
        Ok(None)
    }

    fn next_value_seed<V>(&mut self, _seed: V) -> Result<V::Value, DriveError>
    where
        V: DeserializeSeed<'de>,
    {
        Err(DriveError::Other("empty map yielded a value".to_owned()))
    }
}

/// A permissive map for `deserialize_any` and `deserialize_map`: yields one
/// entry so a map value visitor reaches its value type at the `.*` path.
struct GenericMap {
    recorder: Recorder,
    yielded: bool,
}

impl<'de> MapAccess<'de> for GenericMap {
    type Error = DriveError;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, DriveError>
    where
        K: DeserializeSeed<'de>,
    {
        if self.yielded {
            return Ok(None);
        }
        self.yielded = true;
        Ok(Some(seed.deserialize(FieldName("key".to_owned()))?))
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, DriveError>
    where
        V: DeserializeSeed<'de>,
    {
        seed.deserialize(self.recorder.clone())
    }
}

/// One-element sequence access: the element is driven at the `[]` path.
struct OneSeq {
    recorder: Option<Recorder>,
}

impl<'de> SeqAccess<'de> for OneSeq {
    type Error = DriveError;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, DriveError>
    where
        T: DeserializeSeed<'de>,
    {
        match self.recorder.take() {
            Some(recorder) => Ok(Some(seed.deserialize(recorder)?)),
            None => Ok(None),
        }
    }
}

/// Enum access: record every variant, drive the first one.
struct EnumDrive {
    recorder: Recorder,
    variants: &'static [&'static str],
}

impl<'de> EnumAccess<'de> for EnumDrive {
    type Error = DriveError;
    type Variant = VariantDrive;

    fn variant_seed<V>(self, seed: V) -> Result<(V::Value, Self::Variant), DriveError>
    where
        V: DeserializeSeed<'de>,
    {
        for variant in self.variants {
            self.recorder.record_variant(variant);
        }
        let chosen = self.variants.first().copied().unwrap_or("");
        let value = seed.deserialize(FieldName(chosen.to_owned()))?;
        Ok((
            value,
            VariantDrive {
                recorder: self.recorder,
            },
        ))
    }
}

struct VariantDrive {
    recorder: Recorder,
}

impl<'de> VariantAccess<'de> for VariantDrive {
    type Error = DriveError;

    fn unit_variant(self) -> Result<(), DriveError> {
        Ok(())
    }

    fn newtype_variant_seed<T>(self, seed: T) -> Result<T::Value, DriveError>
    where
        T: DeserializeSeed<'de>,
    {
        seed.deserialize(self.recorder)
    }

    fn tuple_variant<V>(self, _len: usize, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.recorder.deserialize_seq(visitor)
    }

    fn struct_variant<V>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        self.recorder.drive_struct("variant", fields, visitor)
    }
}

/// The deserializer for a field or variant name: the seed is the field
/// identifier enum, so `visit_str` with the name resolves it.
struct FieldName(String);

impl<'de> Deserializer<'de> for FieldName {
    type Error = DriveError;

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct identifier ignored_any
    }

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        visitor.visit_str(&self.0)
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        visitor.visit_str(&self.0)
    }
}

/// Unknown key offered once per struct drive. A struct without
/// `deny_unknown_fields` accepts it and records `open-table`; with it, the
/// derive refuses the key and the struct keeps `table`.
const PROBE_KEY: &str = "__pohunek_probe__";

/// Struct keys: each field once (minus the withheld one), then one probe
/// key. `pending` carries the dotted path of the last yielded field to its
/// value; `None` marks the probe value.
struct StructDrive {
    recorder: Recorder,
    fields: VecDeque<&'static str>,
    withheld: Option<String>,
    pending: Option<String>,
    probe_offered: bool,
}

impl<'de> MapAccess<'de> for StructDrive {
    type Error = DriveError;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, DriveError>
    where
        K: DeserializeSeed<'de>,
    {
        while let Some(field) = self.fields.pop_front() {
            let field_path = self.recorder.child(field).path;
            if self.withheld.as_deref() == Some(field_path.as_str()) {
                continue;
            }
            self.pending = Some(field_path);
            return Ok(Some(seed.deserialize(FieldName(field.to_owned()))?));
        }
        if !self.probe_offered {
            self.probe_offered = true;
            self.pending = None;
            // A `deny_unknown_fields` derive refuses the probe here, in
            // `next_key_seed`; that refusal is the closed-table signal,
            // not a drive failure. Accepting it records `open-table` in
            // `next_value_seed`.
            return match seed.deserialize(FieldName(PROBE_KEY.to_owned())) {
                Ok(value) => Ok(Some(value)),
                Err(_) => Ok(None),
            };
        }
        Ok(None)
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, DriveError>
    where
        V: DeserializeSeed<'de>,
    {
        if let Some(field_path) = self.pending.take() {
            seed.deserialize(Recorder {
                state: Rc::clone(&self.recorder.state),
                path: field_path,
            })
        } else {
            // The probe value. A `deny_unknown_fields` derive refuses
            // the unknown key before deserializing the value, so this
            // point is reached only for an accepted probe.
            self.recorder.state.borrow_mut().last_probe_open = true;
            seed.deserialize(ProbeValue)
        }
    }
}

/// A unit value for the accepted probe key.
struct ProbeValue;

impl<'de> Deserializer<'de> for ProbeValue {
    type Error = DriveError;

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, DriveError>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }
}

/// One snapshot row of `fixtures/descriptor-keys.txt`.
#[derive(Debug, PartialEq, Eq)]
struct Row {
    kind: Kind,
    path: String,
    shape: String,
    status: &'static str,
    origin: String,
    line: usize,
}

impl Row {
    fn identity(&self) -> Derived {
        Derived {
            kind: self.kind,
            path: self.path.clone(),
            shape: self.shape.clone(),
        }
    }

    fn render(&self) -> String {
        format!(
            "{} {} {} {} {}",
            self.kind.name(),
            self.path,
            self.shape,
            self.status,
            self.origin
        )
    }
}

/// The comment that ends the landing block; the one place its literal
/// lives. `landing_block_end` finds it with `line.trim()`, so leading
/// and trailing whitespace on the marker line still counts.
const LANDING_MARKER: &str = "# landing block ends";

/// Descriptor paths whose accepted values are compiled id domains rather
/// than serde enums (#2840): a descriptor names an id the code validates
/// against a closed list, so no recorder drive can see the domain. The
/// `derive_all` extension below feeds one `variant:<id>` identity per
/// compiled id into the derived set, and C2/C5 then judge them like enum
/// variants. `integration.handler` takes the union of the handlers its
/// hook schemas drive — the same set `is_known_hook_handler` accepts —
/// because a descriptor naming a handler must be known and schema-matched.
const COMPILED_ID_PATHS: [&str; 3] = [
    "integration.handler",
    "runtime.version_probe.parser",
    "transcripts.parser",
];

/// Every compiled id at `path` in [`COMPILED_ID_PATHS`], in compiled
/// order. A handler driven by several schemas appears once per schema;
/// the derived set dedupes it.
fn compiled_ids(path: &str) -> Vec<&'static str> {
    match path {
        "integration.handler" => pohunek_worker_protocol::hook_schemas()
            .iter()
            .flat_map(|schema| schema.handlers.iter().copied())
            .collect(),
        "runtime.version_probe.parser" => DATA_DRIVEN_PARSERS.to_vec(),
        "transcripts.parser" => TranscriptParser::ALL
            .iter()
            .map(|parser| parser.id())
            .collect(),
        _ => Vec::new(),
    }
}

/// The compiled-domain ids that already existed when the variant rows
/// landed and that no `Value` gate owns (#2840): the frozen domain of the
/// post-marker `baseline` exception. A new ungated compiled id is never
/// admitted by it — it needs a `Value` gate and a feature row, or removing
/// it from the compiled list (C5).
const BASELINE_VARIANT_IDS: [(&str, &str); 6] = [
    ("integration.handler", "hermes-hook-v1"),
    ("integration.handler", "codex-hook-v1"),
    ("integration.handler", "claude-hook-v1"),
    ("transcripts.parser", "jsonl-head-v1"),
    ("runtime.version_probe.parser", "semver-v1"),
    ("runtime.version_probe.parser", "semver-line-v1"),
];

/// Whether `row` may carry the `baseline` origin after the landing
/// marker: only a variant row for one of the frozen ungated ids in
/// [`BASELINE_VARIANT_IDS`] (#2840). Every other post-marker row still
/// needs an attributable feature (C5).
fn baseline_variant_allowed(row: &Row) -> bool {
    row.kind == Kind::Runtime
        && BASELINE_VARIANT_IDS
            .iter()
            .any(|(path, id)| *path == row.path && row.shape == format!("variant:{id}"))
}

/// Parse the snapshot; a malformed row fails with its line number.
fn parse_snapshot(text: &str) -> Result<Vec<Row>, String> {
    let landing_end = landing_block_end(text);
    let mut rows = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line_no = index + 1;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let [kind, path, shape, status, origin] = split_row(trimmed)
            .map_err(|error| format!("descriptor-keys.txt line {line_no}: {error}"))?;
        let Some(kind) = Kind::from_name(kind) else {
            return Err(format!(
                "descriptor-keys.txt line {line_no}: unknown kind `{kind}`"
            ));
        };
        let status = match status {
            "required" => "required",
            "optional" => "optional",
            "-" => "-",
            other => {
                return Err(format!(
                    "descriptor-keys.txt line {line_no}: unknown status `{other}`; \
                     expected `required`, `optional` or `-`"
                ));
            }
        };
        if origin == "baseline"
            && landing_end > 0
            && line_no > landing_end
            && !baseline_variant_allowed(&Row {
                kind,
                path: path.to_owned(),
                shape: shape.to_owned(),
                status,
                origin: origin.to_owned(),
                line: line_no,
            })
        {
            return Err(format!(
                "descriptor-keys.txt line {line_no}: `baseline` after the landing marker; \
                 append rows with the feature that owns them"
            ));
        }
        rows.push(Row {
            kind,
            path: path.to_owned(),
            shape: shape.to_owned(),
            status,
            origin: origin.to_owned(),
            line: line_no,
        });
    }
    Ok(rows)
}

/// Status of a derived identity: `required`/`optional` for keys at every
/// level, including keys below `[]`/`.*` segments (`rules[].id`). Only
/// the item rows themselves (a path ending in `[]` or `.*`), variant rows
/// and the `recursive` cut row get `-`: they have no requiredness of
/// their own, so C3/C4/C6 never fire for them.
fn derived_status(identity: &Derived, required: &BTreeSet<(Kind, String)>) -> &'static str {
    if item_status(identity) {
        "-"
    } else if required.contains(&(identity.kind, identity.path.clone())) {
        "required"
    } else {
        "optional"
    }
}

/// Whether this identity carries no required/optional status: a variant
/// row, the `recursive` cut row, or an item row whose path ends in `[]`
/// or `.*`.
fn item_status(identity: &Derived) -> bool {
    identity.shape.starts_with("variant:")
        || identity.shape == "recursive"
        || identity.path.ends_with("[]")
        || identity.path.ends_with(".*")
}

/// Candidates of `path`: itself, then its ancestors, longest first.
fn candidates(path: &str) -> Vec<String> {
    let mut out = vec![path.to_owned()];
    out.extend(ancestors(path));
    out
}

/// Whether `path` sits below a `[]`/`*` segment.
fn below_item(path: &str) -> bool {
    path.contains("[]") || path.contains(".*")
}

/// The last segment of `path` after the final `.`, with any `[]` suffix
/// stripped: `rules[].id` yields `id`, `rules[]` yields `rules`. This is
/// the `missing_field` name serde reports for a withheld key at this
/// path.
fn leaf_name(path: &str) -> &str {
    path.rsplit('.')
        .next()
        .unwrap_or(path)
        .strip_suffix("[]")
        .unwrap_or_else(|| path.rsplit('.').next().unwrap_or(path))
}

/// The path up to the first `[]`/`*` segment: gates address tables only,
/// so coverage stops there.
fn table_path(path: &str) -> &str {
    let mut end = path.len();
    for marker in ["[]", ".*"] {
        if let Some(index) = path.find(marker) {
            end = end.min(index);
        }
    }
    &path[..end]
}

/// Whether `feature` may stand as the origin of this row: it is a listed
/// feature with a covering gate (C5). `baseline` always passes.
fn origin_covered(kind: Kind, path: &str, shape: &str, feature: &str) -> bool {
    if feature == "baseline" {
        return true;
    }
    if !RUNTIME_FEATURES.iter().any(|row| row.id == feature) {
        return false;
    }
    if kind == Kind::Manifest {
        return MANIFEST_COVERED_KEYS
            .iter()
            .any(|(covered_feature, covered_path)| {
                *covered_feature == feature && *covered_path == path
            });
    }
    if shape.starts_with("variant:") {
        // A compiled-domain row names the feature whose `Value` gate owns
        // this exact id (#2840); a serde-enum variant row is covered by
        // any `Value` gate at the path.
        if COMPILED_ID_PATHS.contains(&path) {
            return FEATURE_GATES.iter().any(|gate| {
                gate.feature == feature
                    && matches!(gate.rule, GateRule::Value(gated_path, value)
                        if gated_path == path && format!("variant:{value}") == shape)
            });
        }
        return FEATURE_GATES.iter().any(|gate| {
            gate.feature == feature
                && matches!(gate.rule, GateRule::Value(gated_path, _) if gated_path == path)
        });
    }
    match kind {
        Kind::Command => feature == "package-commands-v1",
        Kind::Setup => feature == "package-setup-v1",
        Kind::Runtime | Kind::Commands | Kind::Context => {
            let path_candidates = candidates(table_path(path));
            FEATURE_GATES.iter().any(|gate| {
                gate.feature == feature
                    && matches!(gate.rule, GateRule::Key(gated) if path_candidates.iter().any(|candidate| candidate == gated))
            })
        }
        Kind::Manifest => unreachable!("manifest rows handled above"),
    }
}

/// Whether `feature` owns a `Missing` gate whose absent key is `path`
/// (the C4 justification of a required-to-optional flip).
fn missing_gate(feature: &str, path: &str) -> bool {
    FEATURE_GATES.iter().any(|gate| {
        gate.feature == feature
            && matches!(gate.rule, GateRule::Missing { absent, .. } if absent == path)
    })
}

/// Drive one root type with nothing withheld; collect every derived
/// identity. The opaque `commands` and `setup` values of a runtime
/// document are `toml::Value`, so their entry keys are not recorded
/// here; the `command` and `setup` kinds drive their entry types
/// directly, once.
fn drive<T>(kind: Kind, withheld: Option<String>) -> Result<BTreeSet<Derived>, String>
where
    T: for<'de> Deserialize<'de>,
{
    let state: Shared = Rc::new(RefCell::new(State {
        kind: Some(kind),
        withheld,
        ..State::default()
    }));
    let recorder = Recorder {
        state: Rc::clone(&state),
        path: String::new(),
    };
    match T::deserialize(recorder) {
        Ok(_) => Ok(state.borrow().identities.clone()),
        Err(error) => Err(format!("{error}")),
    }
}

/// Drive one root type once per key path with that field withheld; only a
/// `missing_field` error for the withheld name means `required`. Success
/// means `optional`, for any of `default`, a struct-level default, or a
/// bare `Option`. Any other error fails the guard; it is never classified.
fn required_paths<T>(
    kind: Kind,
    key_paths: &BTreeSet<String>,
) -> Result<BTreeSet<(Kind, String)>, String>
where
    T: for<'de> Deserialize<'de>,
{
    let mut required = BTreeSet::new();
    for field in key_paths {
        let state: Shared = Rc::new(RefCell::new(State {
            kind: Some(kind),
            withheld: Some(field.clone()),
            ..State::default()
        }));
        let recorder = Recorder {
            state: Rc::clone(&state),
            path: String::new(),
        };
        match T::deserialize(recorder) {
            Ok(_) => {}
            Err(DriveError::MissingField(missing)) => {
                // Only a missing-field error naming the withheld field
                // means `required`; a different name is a recorder bug
                // and fails loudly.
                let leaf = leaf_name(field);
                if missing == leaf {
                    required.insert((kind, field.clone()));
                } else {
                    return Err(format!(
                        "withholder drive for `{field}` of kind `{}` reported missing field \
                         `{missing}` instead of `{leaf}`",
                        kind.name()
                    ));
                }
            }
            Err(DriveError::Other(message)) => {
                return Err(format!(
                    "withholder drive for `{field}` of kind `{}` failed: {message}",
                    kind.name()
                ));
            }
        }
    }
    Ok(required)
}

/// The derived set and its required key paths, per kind. Key paths at
/// every level are withheld, including item keys below `[]`/`.*`: only
/// variant rows and the `[]`/`.*` item rows themselves are never withheld
/// (they carry no requiredness).
type DerivedSet = (BTreeSet<Derived>, BTreeSet<(Kind, String)>);

fn derive_all() -> Result<DerivedSet, String> {
    let mut derived: BTreeSet<Derived> = BTreeSet::new();
    let mut required: BTreeSet<(Kind, String)> = BTreeSet::new();
    macro_rules! collect {
        ($kind:expr, $ty:ty) => {{
            let identities = drive::<$ty>($kind, None)?;
            let key_paths: BTreeSet<String> = identities
                .iter()
                .filter(|identity| identity.kind == $kind && !item_status(identity))
                .map(|identity| identity.path.clone())
                .collect();
            required.extend(required_paths::<$ty>($kind, &key_paths)?);
            derived.extend(identities);
        }};
    }
    for path in COMPILED_ID_PATHS {
        for id in compiled_ids(path) {
            derived.insert(Derived {
                kind: Kind::Runtime,
                path: path.to_owned(),
                shape: format!("variant:{id}"),
            });
        }
    }
    collect!(Kind::Runtime, RawDefinition);
    collect!(Kind::Commands, RawCommandsDocument);
    collect!(Kind::Context, RawContextDocument);
    collect!(Kind::Command, RawCommand);
    collect!(Kind::Setup, RawSetup);
    collect!(Kind::Manifest, RawManifest);
    Ok((derived, required))
}

/// Why the derived set and the snapshot disagree, or `None` (C1 to C7).
fn guard_violation(
    derived: &BTreeSet<Derived>,
    required: &BTreeSet<(Kind, String)>,
    rows: &[Row],
    landing_end: usize,
) -> Option<String> {
    // Latest row per identity wins (C3, C4).
    let mut latest: BTreeMap<Derived, &Row> = BTreeMap::new();
    for row in rows {
        latest.insert(row.identity(), row);
    }

    // C2: a row's identity is not derived. Checked before C1: a shape or
    // key change surfaces as a removed identity plus a new one, and the
    // removed identity (a published descriptor now refused) is the
    // primary signal; C1 alone would ask for a row for the narrowing.
    for row in rows {
        if !derived.contains(&row.identity()) {
            return Some(format!(
                "C2: line {} `{}` is not derived from the structs; a key, variant or shape was \
                 removed or changed: this refuses published descriptors (#2835)",
                row.line,
                row.render()
            ));
        }
    }
    // C1: a derived identity has no row.
    for identity in derived {
        if !latest.contains_key(identity) {
            return Some(format!(
                "C1: `{} {} {}` is derived from the structs but has no snapshot row; \
                 add its row to fixtures/descriptor-keys.txt with the feature that owns it",
                identity.kind.name(),
                identity.path,
                identity.shape
            ));
        }
    }
    guard_tail(required, &latest, rows, landing_end)
}

fn guard_tail(
    required: &BTreeSet<(Kind, String)>,
    latest: &BTreeMap<Derived, &Row>,
    rows: &[Row],
    landing_end: usize,
) -> Option<String> {
    // C3: the latest row's status differs from the derived status.
    for (identity, row) in latest {
        let expected = derived_status(identity, required);
        if row.status != expected {
            return Some(format!(
                "C3: line {} `{}` says `{}`, the structs derive `{}`; append a flip row or \
                 revert the status change",
                row.line,
                row.render(),
                row.status,
                expected
            ));
        }
    }
    // C4: a later row flips the status.
    let mut status_history: BTreeMap<Derived, Vec<&Row>> = BTreeMap::new();
    for row in rows {
        status_history.entry(row.identity()).or_default().push(row);
    }
    for (identity, history) in &status_history {
        let mut previous: Option<&Row> = None;
        for row in history {
            let Some(prior) = previous.replace(row) else {
                continue;
            };
            let previous = prior;
            // Only flips after the landing block are appends; landing rows
            // are unique identities by construction.
            if row.line <= landing_end {
                continue;
            }
            if previous.status == row.status {
                continue;
            }
            if row.status == "required" {
                return Some(format!(
                    "C4: line {} flips `{} {} {}` from `{}` to `required`; an optional key made \
                     required refuses published descriptors (#2835)",
                    row.line,
                    identity.kind.name(),
                    identity.path,
                    identity.shape,
                    previous.status
                ));
            }
            if !missing_gate(&row.origin, &identity.path) {
                return Some(format!(
                    "C4: line {} relaxes `{} {} {}` to `optional` without a Missing gate of `{}`; \
                     add `GateRule::Missing` owning the omission first",
                    row.line,
                    identity.kind.name(),
                    identity.path,
                    identity.shape,
                    row.origin
                ));
            }
        }
    }
    if let Some(violation) = guard_origin_rules(rows, landing_end) {
        return Some(violation);
    }
    // C7: every FEATURE_REQUIRED_KEYS path is an optional runtime row.
    for (feature, path) in FEATURE_REQUIRED_KEYS {
        let ok = rows
            .iter()
            .any(|row| row.kind == Kind::Runtime && row.path == *path && row.status == "optional");
        if !ok {
            return Some(format!(
                "C7: feature `{feature}` makes `{path}` mandatory but it is not an `optional` \
                 runtime row; a serde-level requirement disguised as a feature requirement \
                 refuses published descriptors (#2835)"
            ));
        }
    }
    None
}

/// The feature of the nearest `Key` gate at or above `path` for the
/// runtime/commands/context kinds, or `None` when no gate covers it.
/// Gates address tables only, so the search stops at the first `[]`/`*`
/// segment (the same stop as C5 coverage).
fn nearest_key_gate_feature(kind: Kind, path: &str) -> Option<&'static str> {
    if !matches!(kind, Kind::Runtime | Kind::Commands | Kind::Context) {
        return None;
    }
    for candidate in candidates(table_path(path)) {
        if let Some(gate) = FEATURE_GATES
            .iter()
            .find(|gate| matches!(gate.rule, GateRule::Key(gated) if gated == candidate))
        {
            return Some(gate.feature);
        }
    }
    None
}

fn guard_origin_rules(rows: &[Row], landing_end: usize) -> Option<String> {
    // C5: a row names a feature that is not listed or has no covering gate.
    // `baseline` rows are checked too: `origin_covered` accepts `baseline`
    // unconditionally, but a `baseline` row after the landing block is an
    // origin the guard cannot attribute, so it is refused here as well
    // (parse_snapshot refuses it first; this keeps the check total).
    for row in rows {
        if row.origin == "baseline" {
            if row.line > landing_end && landing_end > 0 && !baseline_variant_allowed(row) {
                return Some(format!(
                    "C5: line {} `{}` is `baseline` after the landing block; append the row \
                     with the feature that owns it",
                    row.line,
                    row.render()
                ));
            }
            continue;
        }
        if !origin_covered(row.kind, &row.path, &row.shape, &row.origin) {
            if below_item(&row.path) {
                return Some(format!(
                    "C5: line {} `{}` names `{}` below a `[]`/`*` segment with no covering \
                 ancestor gate; extend `GateRule`/`lookup` to address entries or array \
                 items in this change",
                    row.line,
                    row.render(),
                    row.origin
                ));
            }
            return Some(format!(
                "C5: line {} `{}` names feature `{}` with no covering gate; add the `Key`, \
             `Value` or manifest-mirror gate that owns the row",
                row.line,
                row.render(),
                row.origin
            ));
        }
    }
    // C5 landing discipline: a landing row names the feature of the
    // nearest covering `Key` gate (or `baseline` when none covers it).
    // `origin_covered` alone accepts any covering ancestor, so a landing
    // row naming a farther gate would let deleting the nearest gate stay
    // green (the `placement.owned_helpers` case).
    for row in rows.iter().filter(|row| row.line <= landing_end) {
        // Variant rows are exempt: their origin is the `Value` gate's
        // feature, or `baseline` when no `Value` gate targets the enum
        // (the ruling's landing rule for variants).
        if !row.shape.starts_with("variant:")
            && matches!(row.kind, Kind::Runtime | Kind::Commands | Kind::Context)
        {
            let expected = nearest_key_gate_feature(row.kind, &row.path).unwrap_or("baseline");
            if row.origin != expected {
                return Some(format!(
                    "C5: line {} `{}` names `{}`; the nearest covering Key gate is `{expected}`; \
                     a landing row names the nearest gate's feature",
                    row.line,
                    row.render(),
                    row.origin
                ));
            }
        }
    }
    // C6 (necessary condition only): a required row after the landing
    // block needs an optional ancestor row after the block, before it,
    // with the same kind and feature, at a path no landing (or earlier
    // post-landing) row of that kind already occupies — a newly gated
    // table. The shared predicate judges the landing rows as `before`
    // and the post-landing rows as `appended`; it reads no version, so
    // appends never turn it red for rows already in the tree. It is not
    // sufficient on its own: a parent an earlier change appended after
    // the landing block satisfies it inside one tree. The merge-base
    // check `cargo xtask snapshot-append-only` decides whether the
    // parent is new in this change.
    let landing: Vec<SnapshotRow<'_>> = rows
        .iter()
        .filter(|row| row.line <= landing_end)
        .map(snapshot_row)
        .collect();
    let post_landing: Vec<SnapshotRow<'_>> = rows
        .iter()
        .filter(|row| row.line > landing_end)
        .map(snapshot_row)
        .collect();
    if let Some(row) = unparented_required(&landing, &post_landing) {
        return Some(format!(
            "C6: line {} `{}` is required in an existing table; a new required key \
             needs a newly gated optional parent table with the same feature: this \
             refuses published descriptors (#2835). The merge-base check `cargo xtask \
             snapshot-append-only` decides whether the parent is new in this change",
            row.line,
            render_row(row)
        ));
    }
    None
}

/// The shared-predicate view of one snapshot row.
fn snapshot_row(row: &Row) -> SnapshotRow<'_> {
    SnapshotRow {
        line: row.line,
        kind: row.kind.name(),
        path: &row.path,
        shape: &row.shape,
        status: row.status,
        origin: &row.origin,
    }
}

/// The five snapshot columns of one row, as the file stores them.
fn render_row(row: &SnapshotRow<'_>) -> String {
    format!(
        "{} {} {} {} {}",
        row.kind, row.path, row.shape, row.status, row.origin
    )
}

/// Where the landing block ends: the marker line, or 0 when absent.
fn landing_block_end(text: &str) -> usize {
    text.lines()
        .position(|line| line.trim() == LANDING_MARKER)
        .map_or(0, |index| index + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn derived_status_of(
        derived: &BTreeSet<Derived>,
        required: &BTreeSet<(Kind, String)>,
        kind: Kind,
        path: &str,
    ) -> Option<&'static str> {
        derived
            .iter()
            .find(|identity| identity.kind == kind && identity.path == path)
            .map(|identity| derived_status(identity, required))
    }

    #[test]
    fn descriptor_key_set_matches_snapshot() {
        let (derived, required) = derive_all().expect("derive the descriptor key set");
        // Withhold-drive sanity, read from the source: `bracketed_paste` is
        // required, `prompt_arg` is optional through `default`, and the
        // manifest `process` key is optional as a bare `Option`.
        assert_eq!(
            derived_status_of(&derived, &required, Kind::Runtime, "input.bracketed_paste"),
            Some("required")
        );
        assert_eq!(
            derived_status_of(&derived, &required, Kind::Runtime, "runtime.prompt_arg"),
            Some("optional")
        );
        assert_eq!(
            derived_status_of(&derived, &required, Kind::Manifest, "process"),
            Some("optional")
        );

        shipped_descriptors_covered(&derived);

        let text = include_str!("fixtures/descriptor-keys.txt");
        let rows = parse_snapshot(text).expect("parse descriptor-keys.txt");
        let landing_end = landing_block_end(text);
        assert!(
            landing_end > 0,
            "descriptor-keys.txt lacks the `# landing block ends` marker"
        );
        assert_eq!(
            guard_violation(&derived, &required, &rows, landing_end),
            None
        );

        // Non-vacuity: dropping one landing row fires C1; flipping one
        // landing status fires C3.
        let mut short: Vec<Row> = rows
            .iter()
            .map(|row| Row {
                kind: row.kind,
                path: row.path.clone(),
                shape: row.shape.clone(),
                status: row.status,
                origin: row.origin.clone(),
                line: row.line,
            })
            .collect();
        short.remove(0);
        let violation = guard_violation(&derived, &required, &short, landing_end).expect("C1");
        assert!(violation.starts_with("C1:"), "{violation}");

        let mut flipped_rows: Vec<Row> = rows
            .iter()
            .map(|row| Row {
                kind: row.kind,
                path: row.path.clone(),
                shape: row.shape.clone(),
                status: row.status,
                origin: row.origin.clone(),
                line: row.line,
            })
            .collect();
        let target = flipped_rows
            .iter_mut()
            .find(|row| row.status == "required")
            .expect("a required landing row");
        target.status = "optional";
        let violation =
            guard_violation(&derived, &required, &flipped_rows, landing_end).expect("C3");
        assert!(violation.starts_with("C3:"), "{violation}");
    }

    /// A synthetic snapshot for the C6 parent rules below: the landing
    /// block of the fixture plus scenario rows appended after it, so
    /// C1/C2/C3 stay quiet and only C5/C6 decide. `extra` pairs a derived
    /// identity with its intended status; the required set is rebuilt
    /// from the landing rows and the required extras. Every scenario row
    /// names `placement-v1`, whose `Key("placement")` gate covers any
    /// path at or below `placement`.
    type C6Scenario = (BTreeSet<Derived>, BTreeSet<(Kind, String)>, Vec<Row>, usize);

    fn c6_rows(extra: &[(Derived, &'static str)]) -> C6Scenario {
        c6_rows_origin(extra, "placement-v1")
    }

    fn c6_rows_origin(extra: &[(Derived, &'static str)], origin: &str) -> C6Scenario {
        let text = include_str!("fixtures/descriptor-keys.txt");
        let landing_end = landing_block_end(text);
        let all_rows = parse_snapshot(text).expect("parse descriptor-keys.txt");
        let mut rows: Vec<Row> = all_rows
            .into_iter()
            .filter(|row| row.line <= landing_end)
            .collect();
        let mut derived: BTreeSet<Derived> = rows.iter().map(Row::identity).collect();
        let mut required: BTreeSet<(Kind, String)> = rows
            .iter()
            .filter(|row| row.status == "required")
            .map(|row| (row.kind, row.path.clone()))
            .collect();
        for (identity, status) in extra {
            derived.insert(identity.clone());
            if *status == "required" {
                required.insert((identity.kind, identity.path.clone()));
            }
        }
        for (line, (identity, _)) in (landing_end + 1..).zip(extra.iter()) {
            rows.push(Row {
                kind: identity.kind,
                path: identity.path.clone(),
                shape: identity.shape.clone(),
                status: derived_status(identity, &required),
                origin: origin.to_owned(),
                line,
            });
        }
        (derived, required, rows, landing_end)
    }

    fn derived_row(kind: Kind, path: &str, shape: &str) -> Derived {
        Derived {
            kind,
            path: path.to_owned(),
            shape: shape.to_owned(),
        }
    }

    #[test]
    fn c6_new_array_parent_accepts_required_item_key() {
        // A newly gated array of tables with a required item key (the
        // `owned_helpers` pattern): `placement.pohunek_new` is the parent of
        // `placement.pohunek_new[].x`, so C6 accepts the item key.
        let extra = [
            (
                derived_row(Kind::Runtime, "placement.pohunek_new", "array"),
                "optional",
            ),
            (
                derived_row(Kind::Runtime, "placement.pohunek_new[]", "table"),
                "optional",
            ),
            (
                derived_row(Kind::Runtime, "placement.pohunek_new[].x", "string"),
                "required",
            ),
        ];
        let (derived, required, rows, landing_end) = c6_rows(&extra);
        let find = |path: &str| {
            rows.iter()
                .find(|row| row.path == path)
                .unwrap_or_else(|| panic!("row {path}"))
        };
        assert_eq!(find("placement.pohunek_new").status, "optional");
        assert_eq!(find("placement.pohunek_new[].x").status, "required");
        assert!(
            ancestors("placement.pohunek_new[].x").contains(&"placement.pohunek_new".to_owned()),
            "the array row is an ancestor of its item keys"
        );
        assert_eq!(
            guard_violation(&derived, &required, &rows, landing_end),
            None
        );
    }

    #[test]
    fn c6_released_parent_feature_passes_the_in_tree_side() {
        // R1u, in-tree side: a required key under a parent an earlier
        // change appended after the landing block (here named by the
        // released `placement-v1`) passes the in-tree guard, because the
        // in-tree rule reads no version. That shape is the bypass
        // `cargo xtask snapshot-append-only` must refuse against the
        // merge base (scenario `c6_parent_from_an_earlier_change_fails`
        // in the xtask snapshot_append_only tests); this test pins that
        // the daemon side stays green and reads no `since`.
        let extra = [
            (
                derived_row(Kind::Runtime, "placement.pohunek_new", "array"),
                "optional",
            ),
            (
                derived_row(Kind::Runtime, "placement.pohunek_new[]", "table"),
                "optional",
            ),
            (
                derived_row(Kind::Runtime, "placement.pohunek_new[].x", "string"),
                "required",
            ),
        ];
        let (derived, required, rows, landing_end) = c6_rows(&extra);
        assert_eq!(
            guard_violation(&derived, &required, &rows, landing_end),
            None
        );
    }

    #[test]
    fn c6_required_item_key_under_ungated_array_stays_red() {
        // The same required item key without a newly gated array parent:
        // C6 must stay red.
        let extra = [
            (
                derived_row(Kind::Runtime, "placement.pohunek_new[]", "table"),
                "optional",
            ),
            (
                derived_row(Kind::Runtime, "placement.pohunek_new[].x", "string"),
                "required",
            ),
        ];
        let (derived, required, rows, landing_end) = c6_rows(&extra);
        let req = rows
            .iter()
            .find(|row| row.path == "placement.pohunek_new[].x")
            .expect("required row");
        assert_eq!(req.status, "required");
        let violation = guard_violation(&derived, &required, &rows, landing_end)
            .expect("C6 must refuse a required item key with no new array parent");
        assert!(violation.starts_with("C6:"), "{violation}");
    }

    #[test]
    fn c6_restated_landing_parent_does_not_satisfy() {
        // A post-landing row that only re-states a landing identity with
        // an unchanged status (`placement`, optional in the landing
        // block) must not satisfy C6 for a new required key under it:
        // the parent table already exists in published descriptors.
        let extra = [(
            derived_row(Kind::Runtime, "placement.pohunek_req", "string"),
            "required",
        )];
        let (derived, required, mut rows, landing_end) = c6_rows(&extra);
        let (placement_line, placement_shape) = {
            let landing_placement = rows
                .iter()
                .find(|row| row.path == "placement")
                .expect("landing placement row");
            assert!(landing_placement.line <= landing_end);
            assert_eq!(landing_placement.status, "optional");
            (landing_placement.line, landing_placement.shape.clone())
        };
        assert!(placement_line <= landing_end);
        let next_line = rows.iter().map(|row| row.line).max().unwrap_or(0) + 1;
        rows.push(Row {
            kind: Kind::Runtime,
            path: "placement".to_owned(),
            shape: placement_shape,
            status: "optional",
            origin: "placement-v1".to_owned(),
            line: next_line,
        });
        let req = rows
            .iter()
            .find(|row| row.path == "placement.pohunek_req")
            .expect("required row");
        assert_eq!(req.status, "required");
        let violation = guard_violation(&derived, &required, &rows, landing_end)
            .expect("C6 must refuse a re-stated landing parent");
        assert!(violation.starts_with("C6:"), "{violation}");
    }

    #[test]
    fn c6_new_shape_on_landing_path_does_not_satisfy() {
        // A new shape identity on a landing path (`open-table` next to
        // `table` on `placement`, after dropping `deny_unknown_fields`)
        // is not a newly gated table: `placement` already has a landing
        // row, so the new required key under it must stay red.
        let extra = [
            (
                derived_row(Kind::Runtime, "placement", "open-table"),
                "optional",
            ),
            (
                derived_row(Kind::Runtime, "placement.pohunek_req", "string"),
                "required",
            ),
        ];
        let (derived, required, rows, landing_end) = c6_rows(&extra);
        let candidate = rows
            .iter()
            .find(|row| row.path == "placement" && row.shape == "open-table")
            .expect("open-table row");
        assert_eq!(candidate.status, "optional");
        assert!(candidate.line > landing_end);
        let req = rows
            .iter()
            .find(|row| row.path == "placement.pohunek_req")
            .expect("required row");
        assert_eq!(req.status, "required");
        let violation = guard_violation(&derived, &required, &rows, landing_end)
            .expect("C6 must refuse a new shape identity on a landing path");
        assert!(violation.starts_with("C6:"), "{violation}");
    }

    #[test]
    fn c6_candidate_routes_stay_red() {
        // Every other way a post-landing row could pose as the newly
        // gated parent of a new required key must stay red: only an
        // earlier, first-at-path, optional, same-kind, same-feature
        // ancestor row satisfies C6. Each scenario breaks exactly one
        // condition and asserts C6 (not an earlier check) fires.
        c6_runtime_routes_stay_red();
        c6_kind_route_stays_red();
        c6_origin_route_stays_red();
    }

    fn c6_runtime_routes_stay_red() {
        // variant / dash-status / sibling / after: the candidate is a
        // post-landing runtime row; the variant candidate sits on
        // `transcripts.parser` naming the feature whose `Value` gate
        // owns that exact id (the only non-baseline origin a compiled-
        // domain variant row may carry), the others name `placement-v1`
        // under its gate.
        let runtime_scenarios: [(&str, &str, &str, &'static str, &str, bool); 4] = [
            (
                "variant",
                "transcripts.parser",
                "variant:cline-session-v1",
                "-",
                "transcripts-cline-session-v1",
                false,
            ),
            (
                "dash-status",
                "placement.pohunek_parent[]",
                "table",
                "-",
                "placement-v1",
                false,
            ),
            (
                "sibling",
                "placement.sibling",
                "table",
                "optional",
                "placement-v1",
                false,
            ),
            (
                "after",
                "placement.pohunek_parent",
                "table",
                "optional",
                "placement-v1",
                true,
            ),
        ];
        for (name, path, shape, status, origin, after) in runtime_scenarios {
            let extra = [(
                derived_row(Kind::Runtime, "placement.pohunek_req", "string"),
                "required",
            )];
            let (mut derived, required, mut rows, landing_end) = c6_rows(&extra);
            let next_line = rows.iter().map(|row| row.line).max().unwrap_or(0) + 1;
            let candidate = Row {
                kind: Kind::Runtime,
                path: path.to_owned(),
                shape: shape.to_owned(),
                status: match status {
                    "optional" => "optional",
                    "-" => "-",
                    _ => unreachable!("scenario status"),
                },
                origin: origin.to_owned(),
                line: if after { next_line + 1 } else { next_line },
            };
            derived.insert(candidate.identity());
            rows.push(candidate);
            let req = rows
                .iter()
                .find(|row| row.path == "placement.pohunek_req")
                .expect("required row");
            assert_eq!(req.status, "required", "{name}");
            let violation = guard_violation(&derived, &required, &rows, landing_end)
                .unwrap_or_else(|| panic!("{name}: C6 must stay red"));
            assert!(violation.starts_with("C6:"), "{name}: {violation}");
        }
    }

    fn c6_kind_route_stays_red() {
        // kind: a manifest candidate cannot parent a runtime key. The
        // candidate is the mirror-covered `rules[].skip_state_update`
        // row, so C5 passes and only C6 can refuse it.
        {
            let name = "kind";
            let extra = [(
                derived_row(Kind::Runtime, "placement.pohunek_req", "string"),
                "required",
            )];
            let (mut derived, required, mut rows, landing_end) = c6_rows(&extra);
            let next_line = rows.iter().map(|row| row.line).max().unwrap_or(0) + 1;
            let candidate = Row {
                kind: Kind::Manifest,
                path: "rules[].skip_state_update".to_owned(),
                shape: "bool".to_owned(),
                status: "optional",
                origin: "detect-skip-state-v1".to_owned(),
                line: next_line,
            };
            derived.insert(candidate.identity());
            rows.push(candidate);
            // The required runtime row keeps its `placement-v1` origin;
            // the manifest candidate names its own covering feature, so
            // C5 does not fire for either row and C6 decides.
            let req = rows
                .iter()
                .find(|row| row.path == "placement.pohunek_req" && row.kind == Kind::Runtime)
                .expect("required row");
            assert_eq!(req.status, "required", "{name}");
            let violation = guard_violation(&derived, &required, &rows, landing_end)
                .unwrap_or_else(|| panic!("{name}: C6 must stay red"));
            assert!(violation.starts_with("C6:"), "{name}: {violation}");
        }
    }

    fn c6_origin_route_stays_red() {
        // origin: a covering gate of another feature cannot parent. The
        // candidate sits below the same `placement` gate but names
        // `placement-owned-helper-v1`; the required row names
        // `placement-v1`, so C6 refuses on the origin mismatch.
        {
            let name = "origin";
            let extra = [
                (
                    derived_row(Kind::Runtime, "placement.owned_helpers", "array"),
                    "optional",
                ),
                (
                    derived_row(Kind::Runtime, "placement.pohunek_req", "string"),
                    "required",
                ),
            ];
            let (derived, required, mut rows, landing_end) =
                c6_rows_origin(&extra, "placement-owned-helper-v1");
            // The required row names `placement-v1`; only its parent
            // names the other feature, so C6 decides on the origin.
            for row in &mut rows {
                if row.path == "placement.pohunek_req" {
                    row.origin = "placement-v1".to_owned();
                }
            }
            let violation = guard_violation(&derived, &required, &rows, landing_end)
                .unwrap_or_else(|| panic!("{name}: C6 must stay red"));
            assert!(violation.starts_with("C6:"), "{name}: {violation}");
        }
    }

    /// Every key path of the shipped descriptors is a derived row: an
    /// independent fixture that catches a recorder missing a path. A
    /// shipped key the derivation does not know fails here; only paths
    /// below a `recursive` row (the struct-name cut) are skipped.
    fn shipped_descriptors_covered(derived: &BTreeSet<Derived>) {
        let root = pohunek_test_support::workspace_root();
        let has = |kind: Kind, path: &str| {
            derived
                .iter()
                .any(|identity| identity.kind == kind && identity.path == path)
        };
        for name in ["claude", "codex", "hermes", "pi"] {
            let text = std::fs::read_to_string(
                root.join("runtime-packages")
                    .join(name)
                    .join("runtime.toml"),
            )
            .expect("read shipped runtime descriptor");
            let document: toml::Table =
                toml::from_str(&text).expect("parse shipped runtime descriptor");
            walk(
                &document,
                "",
                Kind::Runtime,
                derived,
                &has,
                name,
                "runtime.toml",
            );
            let text = std::fs::read_to_string(
                root.join("runtime-packages").join(name).join("detect.toml"),
            )
            .expect("read shipped detect manifest");
            let document: toml::Table =
                toml::from_str(&text).expect("parse shipped detect manifest");
            walk(
                &document,
                "",
                Kind::Manifest,
                derived,
                &has,
                name,
                "detect.toml",
            );
        }
    }

    fn walk(
        table: &toml::Table,
        prefix: &str,
        kind: Kind,
        derived: &BTreeSet<Derived>,
        has: &dyn Fn(Kind, &str) -> bool,
        pkg: &str,
        file: &str,
    ) {
        // True when `path` sits below (or is) a `recursive` row: the
        // recorder cuts struct recursion by name, so nothing below that
        // row is derived and the shipped walk does not assert there.
        let below_recursive = |path: &str| {
            derived.iter().any(|identity| {
                identity.kind == kind
                    && identity.shape == "recursive"
                    && (path == identity.path
                        || path
                            .strip_prefix(&identity.path)
                            .is_some_and(|rest| rest.starts_with('.') || rest.starts_with('[')))
            })
        };
        for (key, value) in table {
            let path = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            // The opaque exports are rows of their own kinds: the parent
            // path is a runtime row, each entry's keys are rows of the
            // command/setup kind.
            if kind == Kind::Runtime && (path == "commands" || path == "setup") {
                assert!(
                    has(Kind::Runtime, &path),
                    "{pkg}/{file}: `{path}` is not a derived row"
                );
                if let Some(entries) = value.as_table() {
                    let entry_kind = if path == "commands" {
                        Kind::Command
                    } else {
                        Kind::Setup
                    };
                    for (_entry, entry_value) in entries {
                        if let Some(entry_table) = entry_value.as_table() {
                            for sub in entry_table.keys() {
                                assert!(has(entry_kind, sub), "{pkg}/{file}: `{path}.*.{sub}` is not a derived {entry_kind:?} row");
                            }
                        }
                    }
                }
                continue;
            }
            assert!(
                has(kind, &path)
                    || has(kind, &format!("{path}[]"))
                    || (!prefix.is_empty() && has(kind, &format!("{prefix}.*")))
                    || below_recursive(&path),
                "{pkg}/{file}: `{path}` is not a derived {kind:?} row"
            );
            match value {
                toml::Value::Table(inner) => walk(inner, &path, kind, derived, has, pkg, file),
                toml::Value::Array(items) => {
                    for item in items {
                        if let Some(inner) = item.as_table() {
                            walk(inner, &format!("{path}[]"), kind, derived, has, pkg, file);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    #[test]
    fn compiled_domain_variant_rows_are_guarded() {
        // #2840: the handler and parser id domains are validated strings,
        // so the derived set carries one `variant:<id>` identity per
        // compiled id. Removing a row fires C1, a row for a non-compiled
        // id fires C2, and a gated id's row naming a feature without a
        // covering `Value` gate fires C5.
        let (derived, required) = derive_all().expect("derive the descriptor key set");
        let text = include_str!("fixtures/descriptor-keys.txt");
        let rows = parse_snapshot(text).expect("parse descriptor-keys.txt");
        let landing_end = landing_block_end(text);

        // The compiled domains are in the derived set, one identity per id.
        for path in COMPILED_ID_PATHS {
            for id in compiled_ids(path) {
                let identity = Derived {
                    kind: Kind::Runtime,
                    path: path.to_owned(),
                    shape: format!("variant:{id}"),
                };
                assert!(derived.contains(&identity), "{identity:?} must be derived");
            }
        }

        let clone_rows = |rows: &[Row]| -> Vec<Row> {
            rows.iter()
                .map(|row| Row {
                    kind: row.kind,
                    path: row.path.clone(),
                    shape: row.shape.clone(),
                    status: row.status,
                    origin: row.origin.clone(),
                    line: row.line,
                })
                .collect()
        };

        // M-V1/C1: dropping a compiled-domain row leaves its identity
        // without a row.
        let mut short = clone_rows(&rows);
        let hermes = short
            .iter()
            .position(|row| row.shape == "variant:hermes-hook-v1")
            .expect("the hermes-hook-v1 row");
        short.remove(hermes);
        let violation = guard_violation(&derived, &required, &short, landing_end).expect("C1");
        assert!(violation.starts_with("C1:"), "{violation}");

        // M-V2/C2: a row for an id no compiled list holds is not derived.
        let mut unknown = clone_rows(&rows);
        unknown.push(Row {
            kind: Kind::Runtime,
            path: "integration.handler".to_owned(),
            shape: "variant:no-such-hook-v1".to_owned(),
            status: "-",
            origin: "baseline".to_owned(),
            line: landing_end + 100,
        });
        let violation = guard_violation(&derived, &required, &unknown, landing_end).expect("C2");
        assert!(violation.starts_with("C2:"), "{violation}");

        // M-V3/C5: a gated id's row must name a feature whose `Value`
        // gate covers the path; `baseline` is refused for gated ids.
        let mut gated = clone_rows(&rows);
        let muse = gated
            .iter_mut()
            .find(|row| row.shape == "variant:muse-hook-v1")
            .expect("the muse-hook-v1 row");
        muse.origin = "baseline".to_owned();
        let violation = guard_violation(&derived, &required, &gated, landing_end).expect("C5");
        assert!(violation.starts_with("C5:"), "{violation}");

        // M-V3/C5 (value ownership): a gated id's row naming a different
        // feature that also gates this path is refused — the origin must
        // be the feature whose `Value` gate owns this exact id.
        let mut wrong_owner = clone_rows(&rows);
        let muse = wrong_owner
            .iter_mut()
            .find(|row| row.shape == "variant:muse-hook-v1")
            .expect("the muse-hook-v1 row");
        muse.origin = "integration-cline-hook-v1".to_owned();
        let violation =
            guard_violation(&derived, &required, &wrong_owner, landing_end).expect("C5");
        assert!(violation.starts_with("C5:"), "{violation}");

        // Round 2 / C5 (frozen baseline domain): a new ungated compiled id
        // plus an appended `baseline` row is refused — the exception
        // covers only the ids frozen in `BASELINE_VARIANT_IDS`. The row's
        // identity is derived here so C2 stays silent and C5 decides.
        let mut new_id_rows = clone_rows(&rows);
        let mut new_id_derived = derived;
        new_id_derived.insert(Derived {
            kind: Kind::Runtime,
            path: "integration.handler".to_owned(),
            shape: "variant:new-hook-v1".to_owned(),
        });
        new_id_rows.push(Row {
            kind: Kind::Runtime,
            path: "integration.handler".to_owned(),
            shape: "variant:new-hook-v1".to_owned(),
            status: "-",
            origin: "baseline".to_owned(),
            line: landing_end + 101,
        });
        let violation =
            guard_violation(&new_id_derived, &required, &new_id_rows, landing_end).expect("C5");
        assert!(violation.starts_with("C5:"), "{violation}");
    }
}
