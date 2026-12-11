//! Presentation-only profile labels: `display_name` and `audience`.
//!
//! A profile file may carry a human `display_name`, shown in pickers, tables
//! and session responses, and an `audience` naming the pickers the profile
//! appears in (`owner`, `agent` or `hidden`). Both keys are cosmetic: they are
//! stripped from the text before the revision digest runs, so adding, editing
//! or removing a label never changes a profile revision and never invalidates
//! a relay approval. A profile without either key resolves exactly as before,
//! with an absent `audience` meaning the owner audience.
//!
//! The module also builds the revision text ([`revision_text`]), which for a
//! profile that declares options digests the choices a launch selected.

use std::borrow::Cow;

use protocol::MAX_PROFILE_DISPLAY_NAME_BYTES;
use serde::Deserialize;
use toml_edit::{DocumentMut, ImDocument};

use super::options::SelectedChoices;

/// A parsed profile `display_name`: trimmed free text the daemon validated
/// on load. Custom [`Deserialize`] rejects a non-string, an empty or
/// all-whitespace value, an overlong value and a value holding a hidden or
/// separator character, with a fixed message that never echoes the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProfileDisplayName(String);

impl ProfileDisplayName {
    /// The validated label text.
    #[must_use]
    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for ProfileDisplayName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Label;

        impl<'de> serde::de::Visitor<'de> for Label {
            type Value = ProfileDisplayName;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a display_name string")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    return Err(E::custom("display_name must not be empty"));
                }
                if trimmed.len() > MAX_PROFILE_DISPLAY_NAME_BYTES {
                    return Err(E::custom(format!(
                        "display_name exceeds {MAX_PROFILE_DISPLAY_NAME_BYTES} bytes"
                    )));
                }
                if trimmed
                    .chars()
                    .any(pohunek_worker_protocol::is_hidden_or_separator)
                {
                    return Err(E::custom(
                        "display_name must not contain control, separator or format characters",
                    ));
                }
                Ok(ProfileDisplayName(trimmed.to_owned()))
            }

            // A non-string TOML value reports the fixed message, never
            // serde's default `invalid type` text that quotes the value.
            fn visit_bool<E: serde::de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Err(E::custom("display_name must be a string"))
            }

            fn visit_i64<E: serde::de::Error>(self, _value: i64) -> Result<Self::Value, E> {
                Err(E::custom("display_name must be a string"))
            }

            fn visit_u64<E: serde::de::Error>(self, _value: u64) -> Result<Self::Value, E> {
                Err(E::custom("display_name must be a string"))
            }

            fn visit_f64<E: serde::de::Error>(self, _value: f64) -> Result<Self::Value, E> {
                Err(E::custom("display_name must be a string"))
            }

            fn visit_seq<A>(self, _seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                Err(serde::de::Error::custom("display_name must be a string"))
            }

            fn visit_map<A>(self, _map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                Err(serde::de::Error::custom("display_name must be a string"))
            }
        }

        deserializer.deserialize_str(Label)
    }
}

/// A parsed profile `audience`: the picker the profile appears in. Custom
/// [`Deserialize`] rejects any value outside `owner` | `agent` | `hidden`
/// with a fixed message that never echoes the value. A local newtype (never
/// the protocol enum itself) so the private visitor stays in this module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ProfileAudience(protocol::ProfileAudience);

impl ProfileAudience {
    /// The validated audience value.
    #[must_use]
    pub(super) fn get(self) -> protocol::ProfileAudience {
        self.0
    }
}

impl<'de> Deserialize<'de> for ProfileAudience {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Audience;

        impl<'de> serde::de::Visitor<'de> for Audience {
            type Value = ProfileAudience;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("`owner`, `agent` or `hidden`")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                match v {
                    "owner" => Ok(ProfileAudience(protocol::ProfileAudience::Owner)),
                    "agent" => Ok(ProfileAudience(protocol::ProfileAudience::Agent)),
                    "hidden" => Ok(ProfileAudience(protocol::ProfileAudience::Hidden)),
                    _ => Err(E::custom("audience must be one of owner, agent, hidden")),
                }
            }

            // A non-string TOML value reports the fixed message, never
            // serde's default `invalid type` text that quotes the value.
            fn visit_bool<E: serde::de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Err(E::custom("audience must be one of owner, agent, hidden"))
            }

            fn visit_i64<E: serde::de::Error>(self, _value: i64) -> Result<Self::Value, E> {
                Err(E::custom("audience must be one of owner, agent, hidden"))
            }

            fn visit_u64<E: serde::de::Error>(self, _value: u64) -> Result<Self::Value, E> {
                Err(E::custom("audience must be one of owner, agent, hidden"))
            }

            fn visit_f64<E: serde::de::Error>(self, _value: f64) -> Result<Self::Value, E> {
                Err(E::custom("audience must be one of owner, agent, hidden"))
            }

            fn visit_seq<A>(self, _seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                Err(serde::de::Error::custom(
                    "audience must be one of owner, agent, hidden",
                ))
            }

            fn visit_map<A>(self, _map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                Err(serde::de::Error::custom(
                    "audience must be one of owner, agent, hidden",
                ))
            }
        }

        deserializer.deserialize_str(Audience)
    }
}

/// The profile text as the revision digest sees it: `original` with the
/// `display_name` and `audience` label lines cut out.
///
/// Profiles without either key — the cheap pre-check that finds neither
/// substring — digest byte for byte, so every revision today's daemon froze
/// stays valid. Otherwise the cut removes exactly each label's own line:
/// the label key starts its line (it is a top-level key) and the line
/// ending (LF, CRLF or none) goes with the label, including a trailing
/// `#` comment that sits on the same line as the label. Standalone comment
/// and blank lines stay: they are real file content and keep their digest
/// weight, so only the label lines themselves are presentation-only. A
/// dotted key such as `foo.display_name` is not a label and never matches.
/// [`super::bind`] strips a pin through [`toml_edit`] (a lossy
/// `DocumentMut` round-trip that rewrites layout), while this cut is
/// byte-preserving by design: only the label lines themselves leave, so a
/// label-only edit never moves the digest but any other text change does.
/// This is the single place that builds the revision text.
///
/// The `editing_only_labels` scenarios pin which layout the cut claims:
/// editing a label value, or adding only a label line, keeps the revision,
/// while adding a comment or a blank line as its own line around the
/// labels is a real file change and the revision moves with it.
///
/// A profile whose root table holds `options` digests its effective launch
/// instead: the text re-rendered through [`toml_edit`] without the label keys
/// and the `options` table, followed by the `selected` choices (see
/// [`SelectedChoices`]). That rendering is lossy (it may rewrite layout), so
/// it applies only to profiles that declare options; a profile without an
/// `options` key, even one that mentions the word elsewhere, takes the
/// byte-preserving label cut and keeps every revision frozen before options
/// existed. `selected` is ignored for such a profile.
///
/// The crash-recovery note (`[recovery_note]`, issue #424 row N6) is
/// presentation-like in the same sense: it changes what a *future* recovery
/// writes, never how the running session was launched, so it must not move the
/// revision. Editing it after a launch therefore keeps the session running
/// instead of raising `agent_profile_changed`. The table is cut by its byte
/// span before the logic below runs, so adding the table to a profile that had
/// none — the obvious edit right after a crash, before recovering — leaves the
/// revision byte for byte unchanged exactly like adding a label line does: the
/// whitespace-only lines directly above the header (the separator an operator
/// puts between the root keys and the table, or above the table inserted over
/// the first existing one) leave with the table, while comment lines stay, and
/// CRLF endings and a missing final newline survive (a lossy re-render would
/// rewrite all three).
pub(crate) fn revision_text<'a>(
    original: &'a str,
    selected: &SelectedChoices,
) -> Result<Cow<'a, str>, String> {
    // The recovery-note cut runs first and alone: what remains is the
    // pre-note logic (the options re-render or the byte-preserving label
    // cut) applied unchanged to the text without the table, so a profile
    // that never held the table digests exactly as it did before the key
    // existed.
    let without_note = without_recovery_note(original)?;
    // When the cut owned its text the result stays owned; when nothing was
    // cut the slice still borrows `original` and the result may borrow it.
    match without_note {
        Cow::Borrowed(bare) => revision_text_without_note(bare, selected),
        Cow::Owned(cut) => {
            revision_text_without_note(&cut, selected).map(|text| Cow::Owned(text.into_owned()))
        }
    }
}

/// [`revision_text`] applied to text that holds no `recovery_note` table:
/// the options re-render when the text declares `options`, else the
/// byte-preserving label cut.
fn revision_text_without_note<'a>(
    original: &'a str,
    selected: &SelectedChoices,
) -> Result<Cow<'a, str>, String> {
    if let Some(trigger) = LOSSY_KEYS
        .iter()
        .copied()
        .find(|key| original.contains(key))
    {
        let mut document: DocumentMut = original
            .parse()
            .map_err(|error: toml_edit::TomlError| unparsable(original, &error, trigger))?;
        let declared_options = document.as_table().contains_key(OPTIONS_KEY);
        if declared_options {
            for key in LOSSY_KEYS {
                document.remove(key);
            }
            for key in LABEL_KEYS {
                document.remove(key);
            }
            let mut text = document.to_string();
            text.push_str(&selected.revision_suffix()?);
            return Ok(Cow::Owned(text));
        }
    }
    without_labels(original)
}

/// Root key of the profile options table.
const OPTIONS_KEY: &str = "options";

/// Root key of the profile's crash-recovery note table.
const RECOVERY_NOTE_KEY: &str = "recovery_note";

/// Root keys `revision_text` removes through a [`toml_edit`] re-render: the
/// options table, whose selected choices replace it. The crash-recovery
/// note is not one of them: it leaves by byte span (see
/// [`without_recovery_note`]) so its presence never costs a profile its
/// byte-preserving revision.
const LOSSY_KEYS: [&str; 1] = [OPTIONS_KEY];

/// Root keys `revision_text` removes: every key that never reaches a launch.
const LABEL_KEYS: [&str; 2] = ["display_name", "audience"];

/// `original` with the `[recovery_note]` table cut out by its byte span,
/// byte for byte otherwise; see [`revision_text`].
///
/// The cheap pre-check (the key name appears nowhere) returns the text
/// borrowed. Otherwise the parse finds the table's span — the `[` of its
/// header through the end of its last value — and the cut removes exactly
/// that span, extended over the rest of the header line above it, the
/// line ending below it, and the whitespace-only lines directly above the
/// header (see [`recovery_note_span`]): a trailing `#` comment on the header
/// or on the last value's line leaves with the table, comment lines stay,
/// and CRLF endings and a missing final newline survive untouched. The
/// dotted and inline spellings (`recovery_note.mode = …`,
/// `recovery_note = { … }`) have no table span to cut, so each of their
/// lines leaves whole, the way a label line does.
fn without_recovery_note(original: &str) -> Result<Cow<'_, str>, String> {
    if !original.contains(RECOVERY_NOTE_KEY) {
        return Ok(Cow::Borrowed(original));
    }
    let document = ImDocument::parse(original)
        .map_err(|error| unparsable(original, &error, RECOVERY_NOTE_KEY))?;
    let Some(span) = recovery_note_span(&document, original) else {
        // The name appears only inside a value, a comment or a longer key:
        // there is no root table to cut.
        return Ok(Cow::Borrowed(original));
    };
    let mut cut = String::with_capacity(original.len() - span.len());
    cut.push_str(&original[..span.start]);
    cut.push_str(&original[span.end..]);
    Ok(Cow::Owned(cut))
}

/// The byte range `without_recovery_note` cuts for the root `recovery_note`
/// table of `text`, or `None` when the root table holds no such key with a
/// span (a dotted key has no own span; see the dotted arm). The range starts
/// at the line's first byte (only whitespace may precede the `[` or the key)
/// and ends after the line ending that closes the table's last line, so
/// removing it leaves no blank line behind; a table that ends the file
/// without a final newline takes the preceding line ending with it, mirrors
/// [`label_line_span`]. For a standard table the range also covers the
/// whitespace-only lines directly above the header — the separator an
/// operator adds when appending the table at the end of the file or inserting
/// it above the first existing table — so those lines leave with the table
/// instead of moving the revision; the walk stops at the first line that is
/// not whitespace-only (a comment or any other content), whose bytes stay in
/// the digest exactly as they were before the table existed.
fn recovery_note_span<S: AsRef<str>>(
    document: &ImDocument<S>,
    text: &str,
) -> Option<std::ops::Range<usize>> {
    let (found, item) = document.as_table().get_key_value(RECOVERY_NOTE_KEY)?;
    if found.get() != RECOVERY_NOTE_KEY {
        return None;
    }
    if let Some(span) = item.span() {
        if item.is_table() {
            // A standard table: the span runs from its `[` through the end
            // of its last value. The decor before the `[` is not part of the
            // span, but the whitespace-only lines directly above the header
            // are the separator an operator adds with the table, so the cut
            // covers them too (see `blank_lines_above`); a comment line or
            // any content line stops the walk and stays.
            let header_line = own_line_span(text, span.start, span.end)?;
            let start = blank_lines_above(text, header_line.start);
            return Some(start..header_line.end);
        }
        // An inline table (`recovery_note = { … }`): the span is the value
        // alone, so the cut covers its own line like a label line.
        let key_start = found.span()?.start;
        return own_line_span(text, key_start, span.end);
    }
    // A dotted table (`recovery_note.mode = …`) is implicit: it has no span
    // of its own, only its entries' lines, which may scatter through the
    // root table. Each entry line leaves whole, so the spans compose.
    // The entry key's span starts at the leaf key (`mode`), not at the
    // root key, so the line's start is found from the line itself: walk
    // back to the start of the leaf key's line and require the line, after
    // optional leading whitespace, to start with the root key — the line
    // is then the entry's own line from its first byte.
    let table = item.as_table()?;
    let mut spans: Vec<std::ops::Range<usize>> = Vec::with_capacity(table.len());
    for key in table.iter().map(|(key, _)| key.to_owned()) {
        let (entry_key, entry) = table.get_key_value(&key)?;
        let leaf_start = entry_key.span()?.start;
        let line_start = text[..leaf_start]
            .rfind('\n')
            .map_or(0, |newline| newline + 1);
        let line_head = text[line_start..leaf_start].trim_ascii_start();
        if !line_head.starts_with(RECOVERY_NOTE_KEY) {
            return None;
        }
        let entry_span = own_line_span(text, line_start, entry.span()?.end)?;
        spans.push(entry_span);
    }
    if spans.is_empty() {
        return None;
    }
    // Entries on consecutive lines form one contiguous block; entries
    // scattered among other keys cut one line at a time. Either way the
    // caller cuts a single range, so join adjacent spans and refuse the
    // rest: leaving a scattered dotted table in the revision text would
    // move the revision when it is edited, and joining across other keys
    // would cut launch content.
    spans.sort_by_key(|span| span.start);
    let joined = spans.first()?.start..spans.last()?.end;
    // Adjacent in the sorted order with no gap means one block whose lines
    // touch; a gap holds other content the cut must not take.
    if spans.windows(2).any(|pair| pair[0].end != pair[1].start) {
        return None;
    }
    Some(joined)
}

/// The start of the run of whitespace-only lines ending just before
/// `start` (the first byte of a line in `text`): walks upward line by line
/// while a line holds only spaces, tabs and its line ending (LF or CRLF),
/// and stops at the first line with any other content — a comment or any
/// key line — or at the start of the text. The whitespace-only lines are
/// the separator an operator adds with an appended or inserted
/// `[recovery_note]` header, so they leave with the table; everything above
/// them was already in the file before the table existed and stays.
fn blank_lines_above(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut line_end = start;
    loop {
        if line_end == 0 || bytes[line_end - 1] != b'\n' {
            return line_end;
        }
        let prev_end = line_end - 1;
        let content_end = if prev_end > 0 && bytes[prev_end - 1] == b'\r' {
            prev_end - 1
        } else {
            prev_end
        };
        let mut line_start = content_end;
        while line_start > 0 && bytes[line_start - 1] != b'\n' {
            if bytes[line_start - 1] != b' ' && bytes[line_start - 1] != b'\t' {
                return line_end;
            }
            line_start -= 1;
        }
        line_end = line_start;
    }
}

/// The own-line range of a span `[start, end)` in `text`: from the first
/// byte of the span's line (only spaces or tabs may precede it, or the span
/// does not start a line of its own) through the rest of its last line and
/// its line ending (LF, CRLF or, at end of text, none — which takes the
/// preceding line ending with it, so no blank line stays). A trailing `#`
/// comment on the span's last line leaves with the span; any other
/// non-whitespace after the span on that line means the span shares its
/// line with content the cut must not take, and the range is refused.
fn own_line_span(text: &str, start: usize, end: usize) -> Option<std::ops::Range<usize>> {
    let bytes = text.as_bytes();
    let mut line_start = start;
    while line_start > 0 && bytes[line_start - 1] != b'\n' {
        if bytes[line_start - 1] != b' ' && bytes[line_start - 1] != b'\t' {
            return None;
        }
        line_start -= 1;
    }
    let mut line_end = end;
    let comment_marker = text[line_end..].find('#').map(|offset| line_end + offset);
    let newline = text[line_end..]
        .find('\n')
        .map_or(text.len(), |offset| line_end + offset);
    // A `#` comment may sit between the span end and its CRLF ending, so
    // the line's content ends at the newline either way; the `\r` of a CRLF
    // ending is part of that ending, never content.
    let content_end = if newline > line_end && bytes[newline - 1] == b'\r' {
        newline - 1
    } else {
        newline
    };
    if comment_marker.is_some_and(|marker| marker < content_end) {
        line_end = content_end;
    } else {
        while line_end < content_end && (bytes[line_end] == b' ' || bytes[line_end] == b'\t') {
            line_end += 1;
        }
        if line_end != content_end {
            return None;
        }
    }
    if bytes.get(newline) == Some(&b'\n') {
        line_end = newline + 1;
    } else if line_end == bytes.len() && newline == bytes.len() {
        // No final newline: take the preceding one, so no blank line stays.
        if line_start > 0 && bytes[line_start - 1] == b'\n' {
            line_start -= 1;
            if line_start > 0 && bytes[line_start - 1] == b'\r' {
                line_start -= 1;
            }
        }
    } else {
        return None;
    }
    Some(line_start..line_end)
}

/// `original` with the `display_name` and `audience` label lines cut out,
/// byte for byte otherwise; see [`revision_text`].
fn without_labels(original: &str) -> Result<Cow<'_, str>, String> {
    if !LABEL_KEYS.iter().any(|key| original.contains(key)) {
        return Ok(Cow::Borrowed(original));
    }
    // Each pass parses the current text once and cuts from that same
    // parse: the parse finds the label's byte span (`ImDocument` keeps
    // spans; a `DocumentMut` round-trip would drop decor and normalise
    // newlines) and the cut removes only the label's own line. The two
    // passes cut different keys off the same text, so the second pass
    // re-parses its own cut result. An unparsable text fails with the key
    // name only, never a value.
    let mut text = Cow::Borrowed(original);
    for key in LABEL_KEYS {
        let parsed = text.clone().into_owned();
        let document =
            ImDocument::parse(parsed.as_str()).map_err(|error| unparsable(&parsed, &error, key))?;
        if let Some(span) = label_line_span(&document, &parsed, key) {
            let mut cut = String::with_capacity(parsed.len() - span.len());
            cut.push_str(&parsed[..span.start]);
            cut.push_str(&parsed[span.end..]);
            text = Cow::Owned(cut);
        }
    }
    Ok(text)
}

/// The revision-text error for `text` that does not parse while `key` is cut
/// from it: the line and the key name, never a value.
fn unparsable(text: &str, error: &toml_edit::TomlError, key: &str) -> String {
    let line = text
        .get(..error.span().map_or(0, |span| span.start))
        .map_or(1, |head| head.matches('\n').count() + 1);
    format!("line {line}: `{key}` keeps the revision text unparsable")
}

/// The byte range of the `key` label's own line in `text`, or `None` when
/// the text does not parse or the root table holds no such key. The range
/// starts at the line's first byte (the key itself starts the line, after
/// optional whitespace) and covers one line ending — including a trailing
/// `#` comment that sits on the same line — so removing it leaves
/// no blank line and no dangling comment behind.
fn label_line_span<S: AsRef<str>>(
    document: &ImDocument<S>,
    text: &str,
    key: &str,
) -> Option<std::ops::Range<usize>> {
    let (found, item) = document.as_table().get_key_value(key)?;
    if found.get() != key {
        return None;
    }
    let key_start = found.span()?.start;
    let value_end = item.span()?.end;
    let bytes = text.as_bytes();
    let mut start = key_start;
    while start > 0 && bytes[start - 1] != b'\n' {
        if bytes[start - 1] != b' ' && bytes[start - 1] != b'\t' {
            // A dotted key (`foo.display_name`) has no own line: it is not
            // a label.
            return None;
        }
        start -= 1;
    }
    let mut end = value_end;
    // A trailing `#` comment shares the label's line: it documents the
    // label, so it leaves with the label (the docs' own example writes the
    // labels with trailing comments).
    let comment_marker = text[end..].find('#').map(|offset| end + offset);
    let line_end = text[end..]
        .find('\n')
        .map_or(text.len(), |offset| end + offset);
    if comment_marker.is_some_and(|marker| marker < line_end) {
        end = line_end;
    } else {
        while end < line_end && (bytes[end] == b' ' || bytes[end] == b'\t') {
            end += 1;
        }
    }
    if bytes.get(end) == Some(&b'\r') && bytes.get(end + 1) == Some(&b'\n') {
        end += 2;
    } else if bytes.get(end) == Some(&b'\n') {
        end += 1;
    } else if end == bytes.len() {
        // No final newline: take the preceding one, so no blank line stays.
        if start > 0 && bytes[start - 1] == b'\n' {
            start -= 1;
            if start > 0 && bytes[start - 1] == b'\r' {
                start -= 1;
            }
        }
    }
    Some(start..end)
}

/// How readable the profile file `name`'s `display_name` key is.
///
/// `Gone` means no readable file and the name is not a served runtime.
/// Only `Gone` logs, at `warn` with the name only, never the file content;
/// every other read logs nothing.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LabelRead {
    /// The file sets a label.
    Label(String),
    /// The file reads but sets no label.
    NoLabel,
    /// The file no longer parses, including an invalid label value; the
    /// session keeps showing by agent name.
    Broken,
    /// No readable file and not a served runtime.
    Gone,
}

/// The read of the profile file `name`'s `display_name` key.
///
/// The label-only read of `session list`/`inspect` enrichment. It follows
/// the existing `read_profile_text` file rules (owner-secure, bounded
/// UTF-8) and parses the file as a profile or a preset, whose own label it
/// returns: no parent read, no base resolution, no package lookup.
pub(crate) fn display_name_of(registry: &super::ProfileRegistry, name: &str) -> LabelRead {
    let Some(dir) = registry.dir.as_deref() else {
        return LabelRead::NoLabel;
    };
    let path = dir.join(format!("{name}.toml"));
    let Ok(content) = super::read_profile_text(dir, name, &path) else {
        // `RuntimeId` spellings are exactly what the registry resolves; a
        // served name is a runtime with no profile file, never a deleted
        // profile. Anything else missing is `Gone`.
        let is_runtime = name
            .parse::<protocol::RuntimeId>()
            .is_ok_and(|id| registry.runtimes().resolve_id(&id).is_ok());
        return if is_runtime {
            LabelRead::NoLabel
        } else {
            LabelRead::Gone
        };
    };
    let label = match super::preset::parse(name, &content) {
        Ok(super::preset::RawFile::Profile(raw)) => {
            raw.display_name.map(|label| label.as_str().to_owned())
        }
        Ok(super::preset::RawFile::Preset(preset)) => {
            super::preset::display_name(&preset).map(str::to_owned)
        }
        Err(_error) => return LabelRead::Broken,
    };
    label.map_or(LabelRead::NoLabel, LabelRead::Label)
}
