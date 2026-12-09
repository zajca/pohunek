//! Scenarios of the generation-keyed detection cache: an unchanged context is
//! never scraped or evaluated twice, and every screen, OSC or size change is
//! seen by the next answer.

use std::sync::Arc;
use std::time::{Duration, Instant};

use protocol::{AgentActivity, StateSource};

use super::screen_context::{EVALUATIONS, SCRAPES};
use super::{DetectionConfig, Detector, DetectorConfig, Manifest};
use crate::agent::host::InputReadiness;

const READY_SCREEN: &[u8] = b"ready>";
const IDLE_TITLE: &[u8] = b"\x1b]0;idle\x07";
/// Control-only output: no print, no OSC, no bracketed-paste toggle.
const RESTATING_CHUNK: &[u8] = b"\x1b[0m";

fn detector(readiness: InputReadiness) -> (Detector, Instant) {
    let manifest = Manifest::parse_str(
        r#"
        [[rules]]
        id = "idle-screen"
        state = "idle"
        priority = 1
        region = "whole_recent"
        contains = "ready>"

        [[rules]]
        id = "idle-title"
        state = "idle"
        priority = 2
        region = "osc_title"
        contains = "idle"
        "#,
    )
    .expect("manifest should parse");
    let config = DetectorConfig {
        launch_name: None,
        runtime_version: None,
        gate_waived: false,
        input_readiness: readiness,
        detection: DetectionConfig {
            recheck_after: Duration::from_millis(100),
            confirmations: 1,
            cap: Duration::from_millis(700),
            stable_visible_refresh: Duration::from_millis(800),
            startup_grace: Duration::ZERO,
        },
        manifest: Some(Arc::new(manifest)),
    };
    let started_at = Instant::now();
    (Detector::new(3, 80, started_at, config), started_at)
}

fn scrapes() -> usize {
    SCRAPES.with(std::cell::Cell::get)
}

fn evaluations() -> usize {
    EVALUATIONS.with(std::cell::Cell::get)
}

#[test]
fn polling_an_unchanged_context_scrapes_and_evaluates_nothing() {
    let (mut detector, now) = detector(InputReadiness::ScreenIdle);
    detector.feed(now, b"booting");
    assert!(!detector.input_ready());
    detector.tick(now);

    let (scraped, evaluated) = (scrapes(), evaluations());
    for _ in 0..3 {
        assert!(!detector.input_ready());
        assert!(detector.tick(now).is_empty());
    }

    assert_eq!(scrapes(), scraped, "an unchanged context is not scraped");
    assert_eq!(
        evaluations(),
        evaluated,
        "an unchanged context is not evaluated"
    );
}

#[test]
fn a_chunk_that_restates_the_context_keeps_the_cached_answers() {
    let (mut detector, now) = detector(InputReadiness::ScreenIdle);
    detector.feed(now, b"booting");
    assert!(!detector.input_ready());
    detector.tick(now);

    // The chunk is process activity, so the next tick still reconfirms the
    // state machine once; the readiness answer is untouched.
    detector.feed(now, RESTATING_CHUNK);
    let evaluated = evaluations();
    assert!(!detector.input_ready());
    assert_eq!(evaluations(), evaluated);

    detector.tick(now);
    let evaluated = evaluations();
    assert!(detector.tick(now).is_empty());
    assert_eq!(evaluations(), evaluated);
}

#[test]
fn a_feed_scrapes_the_grid_once_and_readiness_reuses_that_scrape() {
    let (mut detector, now) = detector(InputReadiness::ScreenIdle);
    detector.feed(now, b"booting");
    let before = scrapes();

    detector.feed(now, b" more");
    assert_eq!(scrapes(), before + 1, "one scrape serves the whole chunk");

    assert!(!detector.input_ready());
    detector.tick(now);
    assert_eq!(scrapes(), before + 1, "readiness and tick reuse it");
}

#[test]
fn a_screen_change_invalidates_the_cached_readiness() {
    let (mut detector, now) = detector(InputReadiness::ScreenIdle);
    detector.feed(now, b"booting");
    assert!(!detector.input_ready());

    let evaluated = evaluations();
    detector.feed(now, READY_SCREEN);
    assert!(detector.input_ready(), "the new screen is evaluated");
    assert!(evaluations() > evaluated);

    let evaluated = evaluations();
    assert!(detector.input_ready());
    assert_eq!(evaluations(), evaluated, "and then held");
}

#[test]
fn an_osc_title_change_invalidates_the_cached_readiness() {
    let (mut detector, now) = detector(InputReadiness::ManifestIdle);
    detector.feed(now, b"booting");
    assert!(!detector.input_ready());
    assert!(!detector.input_ready());

    detector.feed(now, IDLE_TITLE);
    assert!(detector.input_ready(), "the idle title releases the input");
}

#[test]
fn a_resize_invalidates_the_cached_scrape_and_readiness() {
    let (mut detector, now) = detector(InputReadiness::ScreenIdle);
    detector.feed(now, READY_SCREEN);
    assert!(detector.input_ready());

    let scraped = scrapes();
    detector.resize(5, 40);
    assert!(detector.input_ready());
    assert!(scrapes() > scraped, "the resized grid is scraped again");
}

#[test]
fn a_tick_reconfirms_the_unchanged_screen_after_a_byte_driven_working_state() {
    let (mut detector, now) = detector(InputReadiness::ScreenIdle);
    detector.finish_initial_input();
    let idle = detector.feed(now, READY_SCREEN);
    assert_eq!(
        idle.iter().map(|t| t.activity).collect::<Vec<_>>(),
        [AgentActivity::Idle]
    );
    detector.tick(now);

    // Control-only output restates the screen but marks the process busy.
    let busy = detector.feed(now, RESTATING_CHUNK);
    assert_eq!(
        busy.iter()
            .map(|t| (t.activity, t.source))
            .collect::<Vec<_>>(),
        [(AgentActivity::Working, StateSource::Process)]
    );

    let reconfirmed = detector.tick(now);
    assert_eq!(
        reconfirmed
            .iter()
            .map(|t| (t.activity, t.source))
            .collect::<Vec<_>>(),
        [(AgentActivity::Idle, StateSource::Screen)]
    );
}

#[test]
fn resyncing_after_lag_drops_the_cached_readiness() {
    let (mut detector, now) = detector(InputReadiness::ScreenIdle);
    detector.feed(now, READY_SCREEN);
    assert!(detector.input_ready());

    detector.resync_after_lag();
    assert!(
        !detector.input_ready(),
        "the cleared grid no longer names the prompt"
    );
}
