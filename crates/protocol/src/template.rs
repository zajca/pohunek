//! The `${variable}` engine shared by every template a daemon or a client
//! renders.
//!
//! Two families of templates use it: the provider prompts the CLI renders for
//! `session.new`, and the crash-recovery note the daemon renders from a loss
//! record (see [`crate::render_recovery_note`]). A template names its values as
//! `${name}`; substitution is single-pass, so a value that contains `${name}`
//! is copied literally and never expanded again.

// Rust guideline compliant 2026-12-11

use std::collections::{BTreeMap, BTreeSet};

/// A template that names a variable the caller does not provide.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("template references unknown variable(s): {}", unknown.join(", "))]
pub struct TemplateError {
    unknown: Vec<String>,
}

impl TemplateError {
    /// Creates the error for the unknown `names`, sorted and deduplicated.
    #[must_use]
    pub fn new(names: impl IntoIterator<Item = String>) -> Self {
        let mut unknown: Vec<String> = names.into_iter().collect();
        unknown.sort();
        unknown.dedup();
        Self { unknown }
    }

    /// The variable names the template used that the caller does not provide.
    #[must_use]
    pub fn unknown(&self) -> &[String] {
        &self.unknown
    }
}

/// Whether `name` is written like a variable: an ASCII letter or `_` followed
/// by letters, digits or `_`.
#[must_use]
pub fn is_variable_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first == '_' || first.is_ascii_alphabetic()) {
        return false;
    }
    chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

/// Every variable name `template` uses, sorted and deduplicated. A `${` that
/// never closes ends the scan, matching [`substitute`].
#[must_use]
pub fn placeholders(template: &str) -> Vec<String> {
    let mut names = BTreeSet::new();
    let mut rest = template;

    while let Some(start) = rest.find("${") {
        let after_start = &rest[start + 2..];
        let Some(end) = after_start.find('}') else {
            break;
        };
        let name = &after_start[..end];
        if is_variable_name(name) {
            names.insert(name.to_owned());
        }
        rest = &after_start[end + 1..];
    }

    names.into_iter().collect()
}

/// Renders `template` with `context`, leaving a variable the context does not
/// name as it was written.
#[must_use]
pub fn substitute(template: &str, context: &BTreeMap<&str, String>) -> String {
    let mut rendered = String::with_capacity(template.len());
    let mut rest = template;

    while let Some(start) = rest.find("${") {
        rendered.push_str(&rest[..start]);
        let after_start = &rest[start + 2..];
        let Some(end) = after_start.find('}') else {
            rendered.push_str(&rest[start..]);
            return rendered;
        };
        let name = &after_start[..end];
        if let Some(value) = context.get(name).filter(|_| is_variable_name(name)) {
            rendered.push_str(value);
        } else {
            rendered.push_str("${");
            rendered.push_str(name);
            rendered.push('}');
        }
        rest = &after_start[end + 1..];
    }

    rendered.push_str(rest);
    rendered
}

/// Renders `template` after refusing any variable `context` does not name.
///
/// # Errors
///
/// Returns [`TemplateError`] naming every unknown variable, so a caller can
/// report all of them at once instead of one per attempt.
pub fn render(template: &str, context: &BTreeMap<&str, String>) -> Result<String, TemplateError> {
    let unknown: Vec<String> = placeholders(template)
        .into_iter()
        .filter(|name| !context.contains_key(name.as_str()))
        .collect();
    if unknown.is_empty() {
        Ok(substitute(template, context))
    } else {
        Err(TemplateError::new(unknown))
    }
}
