//! Region extractors over one scrape of the visible grid.
//!
//! Every function reads a slice of trimmed rows, as returned by
//! [`ScreenTracker::visible_lines`](crate::ScreenTracker::visible_lines), so a
//! caller that reads several regions of one screen scrapes the grid once and
//! shares the rows. Prompt-marker and horizontal-rule heuristics follow herdr.

// Rust guideline compliant 2026-06-26

/// Returns the last `count` rows, blank rows included.
#[must_use]
pub fn bottom_lines(lines: &[String], count: usize) -> &[String] {
    &lines[lines.len().saturating_sub(count)..]
}

/// Returns the last `count` non-empty rows, in screen order.
#[must_use]
pub fn bottom_non_empty_lines(lines: &[String], count: usize) -> Vec<&str> {
    let mut found = lines
        .iter()
        .rev()
        .filter(|line| !line.is_empty())
        .take(count)
        .map(String::as_str)
        .collect::<Vec<_>>();
    found.reverse();
    found
}

/// Returns the first `count` non-empty rows, counting from the top.
#[must_use]
pub fn top_non_empty_lines(lines: &[String], count: usize) -> Vec<&str> {
    lines
        .iter()
        .filter(|line| !line.is_empty())
        .take(count)
        .map(String::as_str)
        .collect()
}

/// Joins the rows without the trailing blank rows.
#[must_use]
pub fn recent_text(lines: &[String]) -> String {
    let end = lines
        .iter()
        .rposition(|line| !line.is_empty())
        .map_or(0, |last| last + 1);
    lines[..end].join("\n")
}

/// Text after the last prompt-marker row.
///
/// Mirrors herdr's `after_last_prompt_marker`: returns the rows following the
/// last Codex-style prompt marker, or all rows when no marker is present.
/// Trailing blank rows are kept.
#[must_use]
pub fn after_last_prompt_marker(lines: &[String]) -> String {
    match lines.iter().rposition(|line| is_prompt_marker_line(line)) {
        Some(index) => lines[index + 1..].join("\n"),
        None => lines.join("\n"),
    }
}

/// Whether the rows hold a prompt box: a top border, which is the second
/// horizontal rule counting from the bottom.
///
/// The structural fact behind an empty [`prompt_box_body`] that an empty
/// composer and an absent one share.
#[must_use]
pub fn has_prompt_box(lines: &[String]) -> bool {
    prompt_box_top_border_index(lines).is_some()
}

/// Text inside the prompt box body.
///
/// Mirrors herdr's `prompt_box_body`: the rows between the prompt-box top
/// border (the second horizontal rule counting from the bottom) and the next
/// horizontal rule below it. Returns an empty string when no box is present.
#[must_use]
pub fn prompt_box_body(lines: &[String]) -> String {
    let Some(top) = prompt_box_top_border_index(lines) else {
        return String::new();
    };

    let end = lines[top + 1..]
        .iter()
        .position(|line| is_horizontal_rule(line))
        .map_or(lines.len(), |relative| top + 1 + relative);

    lines[top + 1..end].join("\n")
}

/// Returns the last non-empty row above the prompt-box top border.
///
/// Returns an empty string when no Codex-style prompt box is present or no
/// content remains above its top border.
#[must_use]
pub fn last_non_empty_above_prompt_box(lines: &[String]) -> String {
    let Some(top_border) = prompt_box_top_border_index(lines) else {
        return String::new();
    };

    lines[..top_border]
        .iter()
        .rev()
        .find(|line| !line.is_empty())
        .cloned()
        .unwrap_or_default()
}

/// Text after the last horizontal-rule row.
///
/// Mirrors herdr's `after_last_horizontal_rule`: returns the rows after the
/// last horizontal rule, or all rows when no rule is present. Trailing blank
/// rows are kept.
#[must_use]
pub fn after_last_horizontal_rule(lines: &[String]) -> String {
    match lines.iter().rposition(|line| is_horizontal_rule(line)) {
        Some(index) => lines[index + 1..].join("\n"),
        None => lines.join("\n"),
    }
}

/// Codex-style prompt marker line: `›` alone or a `› ` prefix.
///
/// Ported verbatim from herdr's `codex_prompt_line`.
fn is_prompt_marker_line(line: &str) -> bool {
    line == "›" || line.starts_with("› ")
}

/// Horizontal-rule line of `─` (U+2500) runs.
///
/// Ported verbatim from herdr's `is_horizontal_rule`: a trimmed line is a
/// rule when its leading `─` run spans the whole line or has length >= 3.
fn is_horizontal_rule(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }

    let rule_chars = trimmed.chars().take_while(|&ch| ch == '─').count();
    if rule_chars == 0 {
        return false;
    }

    let rule_bytes = trimmed
        .char_indices()
        .nth(rule_chars)
        .map_or(trimmed.len(), |(index, _)| index);
    let suffix = trimmed[rule_bytes..].trim_start();

    suffix.is_empty() || rule_chars >= 3
}

/// Index of the prompt-box top border line, if present.
///
/// Ported from herdr's `prompt_box_top_border_index`: the second horizontal
/// rule counting from the bottom of the visible grid.
fn prompt_box_top_border_index(lines: &[String]) -> Option<usize> {
    let mut border_count = 0;
    for index in (0..lines.len()).rev() {
        if is_horizontal_rule(&lines[index]) {
            border_count += 1;
            if border_count == 2 {
                return Some(index);
            }
        }
    }
    None
}
