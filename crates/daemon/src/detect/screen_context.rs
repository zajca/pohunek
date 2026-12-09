//! The screen side of one detection evaluation: a lazily scraped visible
//! grid shared by every region read, and the manifest match context built
//! from it.

use std::cell::OnceCell;

use pohunek_terminal::{lines, ScreenTracker};

use super::{ContextFreshness, Manifest, ManifestRegion, MatchContext};

/// The visible grid of one detection evaluation, scraped on first use.
///
/// Every region read of the evaluation shares the one scrape, and an
/// evaluation that reads no screen region never scrapes. The holder does not
/// borrow the screen, so it can live across a `&mut` detector call between
/// reads; it must not live across a change to the grid.
#[derive(Default)]
pub(super) struct VisibleLines(OnceCell<Vec<String>>);

impl VisibleLines {
    /// The trimmed visible rows of `screen`, scraped on the first call.
    pub(super) fn get(&self, screen: &ScreenTracker) -> &[String] {
        self.0.get_or_init(|| screen.visible_lines())
    }

    /// Pairs the holder with the grid it scrapes.
    pub(super) fn of<'a>(&'a self, screen: &'a ScreenTracker) -> ScreenRows<'a> {
        ScreenRows {
            screen,
            visible: self,
        }
    }
}

/// A grid and the holder of its one scrape, passed together to the pure
/// evaluation functions.
#[derive(Clone, Copy)]
pub(super) struct ScreenRows<'a> {
    screen: &'a ScreenTracker,
    visible: &'a VisibleLines,
}

impl<'a> ScreenRows<'a> {
    /// The trimmed visible rows, scraped on the first call.
    pub(super) fn get(self) -> &'a [String] {
        self.visible.get(self.screen)
    }
}

/// Builds the manifest match context over explicit context pieces.
///
/// A pure function over explicit pieces: the observed feed's observer borrows
/// the detector field by field (the screen is being fed through the same
/// borrow set), so the whole-detector path and the observer build one context
/// the same way. Every screen region reads the one scrape of `rows`.
pub(super) fn match_context_for(
    manifest: &Manifest,
    rows: ScreenRows<'_>,
    latest_title: Option<&str>,
    latest_progress: Option<&str>,
    freshness: ContextFreshness,
) -> MatchContext {
    let mut context = MatchContext::default();
    if freshness.screen && manifest.uses_composer_fact() {
        context = context.with_prompt_box(lines::has_prompt_box(rows.get()));
    }

    for region in manifest.required_regions() {
        if !freshness.includes(&region) {
            continue;
        }

        context = match region {
            ManifestRegion::OscTitle => {
                if let Some(title) = latest_title {
                    context.with_region_text(ManifestRegion::OscTitle, title.to_owned())
                } else {
                    context
                }
            }
            ManifestRegion::OscProgress => {
                if let Some(progress) = latest_progress {
                    context.with_region_text(ManifestRegion::OscProgress, progress.to_owned())
                } else {
                    context
                }
            }
            ManifestRegion::WholeRecent => context
                .with_region_text(ManifestRegion::WholeRecent, lines::recent_text(rows.get())),
            ManifestRegion::BottomLines(count) => context.with_region_text(
                ManifestRegion::BottomLines(count),
                lines::bottom_lines(rows.get(), count).join("\n"),
            ),
            ManifestRegion::BottomNonEmptyLines(count) => context.with_region_text(
                ManifestRegion::BottomNonEmptyLines(count),
                lines::bottom_non_empty_lines(rows.get(), count).join("\n"),
            ),
            ManifestRegion::TopNonEmptyLines(count) => context.with_region_text(
                ManifestRegion::TopNonEmptyLines(count),
                lines::top_non_empty_lines(rows.get(), count).join("\n"),
            ),
            ManifestRegion::LastNonEmptyAbovePromptBox => context.with_region_text(
                ManifestRegion::LastNonEmptyAbovePromptBox,
                lines::last_non_empty_above_prompt_box(rows.get()),
            ),
            ManifestRegion::AfterLastPromptMarker => context.with_region_text(
                ManifestRegion::AfterLastPromptMarker,
                lines::after_last_prompt_marker(rows.get()),
            ),
            ManifestRegion::PromptBoxBody => context.with_region_text(
                ManifestRegion::PromptBoxBody,
                lines::prompt_box_body(rows.get()),
            ),
            ManifestRegion::AfterLastHorizontalRule => context.with_region_text(
                ManifestRegion::AfterLastHorizontalRule,
                lines::after_last_horizontal_rule(rows.get()),
            ),
        };
    }

    context
}
