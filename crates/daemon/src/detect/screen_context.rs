//! The screen side of one detection evaluation: a lazily scraped visible
//! grid shared by every region read, and the manifest match context built
//! from it.

use std::cell::{Cell, OnceCell, RefCell};
use std::sync::Arc;

use pohunek_terminal::{lines, ScreenTracker};

use super::{ContextFreshness, Manifest, ManifestRegion, MatchContext};

#[cfg(test)]
thread_local! {
    /// Grid scrapes this thread performed, for the cache scenarios.
    pub(super) static SCRAPES: Cell<usize> = const { Cell::new(0) };
    /// Manifest match contexts this thread built, one per evaluation.
    pub(super) static EVALUATIONS: Cell<usize> = const { Cell::new(0) };
}

/// The visible grid of one detection evaluation, scraped on first use.
///
/// Every region read of the evaluation shares the one scrape, and an
/// evaluation that reads no screen region never scrapes. The holder does not
/// borrow the screen, so it can live across a `&mut` detector call between
/// reads; it must not live across a change to the grid.
#[derive(Default)]
pub(super) struct VisibleLines(OnceCell<Arc<[String]>>);

impl VisibleLines {
    /// The trimmed visible rows of `screen`, scraped on the first call.
    pub(super) fn get(&self, screen: &ScreenTracker) -> &[String] {
        self.0.get_or_init(|| {
            #[cfg(test)]
            SCRAPES.with(|scrapes| scrapes.set(scrapes.get() + 1));
            screen.visible_lines().into()
        })
    }

    /// A holder over rows already scraped from the current grid.
    pub(super) fn seeded(rows: Arc<[String]>) -> Self {
        Self(OnceCell::from(rows))
    }

    /// Scrapes the grid now and hands the rows over.
    pub(super) fn scrape_now(screen: &ScreenTracker) -> Arc<[String]> {
        let holder = Self::default();
        holder.get(screen);
        holder.0.into_inner().unwrap_or_default()
    }

    /// The rows when the grid was already scraped.
    pub(super) fn scraped(&self) -> Option<&Arc<[String]>> {
        self.0.get()
    }

    /// Pairs the holder with the grid it scrapes.
    pub(super) fn of<'a>(&'a self, screen: &'a ScreenTracker) -> ScreenRows<'a> {
        ScreenRows {
            screen,
            visible: self,
        }
    }
}

/// What the detector memoizes between evaluations of an unchanged context.
///
/// `generation` counts the changes that can alter a detection result: screen
/// text, OSC state, readiness sequence points, the manifest and the grid
/// size. The last scrape of the grid and the last `input_ready` answer are
/// valid for exactly one generation, so a poll over an unchanged context
/// neither scrapes nor re-evaluates the manifest.
#[derive(Debug, Default)]
pub(super) struct EvaluationCache {
    generation: u64,
    scrape: RefCell<Option<Arc<[String]>>>,
    input_ready: Cell<Option<(u64, bool)>>,
}

impl EvaluationCache {
    /// Records a change to the context a result is computed from. The grid
    /// may have changed with it, so the cached scrape is dropped.
    pub(super) fn bump(&mut self) {
        self.generation += 1;
        *self.scrape.get_mut() = None;
    }

    /// Records a change that leaves the grid as scraped.
    pub(super) fn bump_keeping_scrape(&mut self) {
        self.generation += 1;
    }

    /// A holder seeded with the cached scrape, when one is valid.
    pub(super) fn holder(&self) -> VisibleLines {
        self.scrape
            .borrow()
            .as_ref()
            .map_or_else(VisibleLines::default, |scrape| {
                VisibleLines::seeded(Arc::clone(scrape))
            })
    }

    /// Takes the rows of the current grid out of the cache, scraping when it
    /// holds none: the grid is about to change.
    pub(super) fn take_scrape(&mut self, screen: &ScreenTracker) -> Arc<[String]> {
        self.scrape
            .get_mut()
            .take()
            .unwrap_or_else(|| VisibleLines::scrape_now(screen))
    }

    /// Keeps the scrape `visible` made of the current grid for later reads.
    pub(super) fn remember(&self, visible: &VisibleLines) {
        if let Some(scrape) = visible.scraped() {
            *self.scrape.borrow_mut() = Some(Arc::clone(scrape));
        }
    }

    /// The `input_ready` answer of the current generation, computed on a miss.
    pub(super) fn input_ready(&self, compute: impl FnOnce() -> bool) -> bool {
        if let Some((generation, ready)) = self.input_ready.get() {
            if generation == self.generation {
                return ready;
            }
        }
        let ready = compute();
        self.input_ready.set(Some((self.generation, ready)));
        ready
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
    #[cfg(test)]
    EVALUATIONS.with(|evaluations| evaluations.set(evaluations.get() + 1));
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
