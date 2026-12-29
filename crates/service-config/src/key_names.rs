//! Escaping and near-miss matching for configuration key names reported in
//! warnings and errors.

// Rust guideline compliant 2026-10-14

/// Largest edit distance at which an unknown key is offered a known key as a
/// "did you mean" hint.
const MAX_SUGGESTION_DISTANCE: usize = 2;

/// Longest unknown key path, in bytes, that a warning repeats; longer paths
/// are cut so one hostile key cannot flood a log line or an error envelope.
const MAX_REPORTED_PATH_BYTES: usize = 128;

/// Escapes control characters of a key name and bounds its length, so a
/// hostile key cannot inject terminal escapes or flood a log line.
pub(crate) fn display_key(name: &str) -> String {
    let escaped: String = name.escape_debug().collect();
    if escaped.len() <= MAX_REPORTED_PATH_BYTES {
        return escaped;
    }
    let mut end = MAX_REPORTED_PATH_BYTES;
    while !escaped.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &escaped[..end])
}

/// Returns the known sibling key closest to the unknown `name`, if any is
/// within [`MAX_SUGGESTION_DISTANCE`].
pub(crate) fn closest_known_key<'a>(shape: &'a toml::Table, name: &str) -> Option<&'a str> {
    let length = name.chars().count();
    shape
        .keys()
        .filter_map(|known| {
            let distance = edit_distance(known, name)?;
            (distance < length).then_some((distance, known.as_str()))
        })
        .min_by_key(|(distance, _known)| *distance)
        .map(|(_distance, known)| known)
}

/// Levenshtein distance between two names, or `None` above
/// [`MAX_SUGGESTION_DISTANCE`].
fn edit_distance(known: &str, name: &str) -> Option<usize> {
    let known: Vec<char> = known.chars().collect();
    let name: Vec<char> = name.chars().collect();
    if known.len().abs_diff(name.len()) > MAX_SUGGESTION_DISTANCE {
        return None;
    }
    let mut previous: Vec<usize> = (0..=name.len()).collect();
    for (row, known_char) in known.iter().enumerate() {
        let mut current = vec![row + 1];
        for (column, name_char) in name.iter().enumerate() {
            let substitution = previous[column] + usize::from(known_char != name_char);
            current.push(
                substitution
                    .min(previous[column + 1] + 1)
                    .min(current[column] + 1),
            );
        }
        previous = current;
    }
    let distance = previous[name.len()];
    (distance <= MAX_SUGGESTION_DISTANCE).then_some(distance)
}
