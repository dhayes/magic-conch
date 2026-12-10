use std::cell::Cell;
use std::sync::Mutex;

use super::*;

struct DelayedSink {
    events: Mutex<Vec<(tokio::time::Instant, Event)>>,
    delay: Duration,
    failure: Option<Event>,
}

impl DelayedSink {
    fn new(delay_ms: u64) -> Self {
        Self {
            events: Mutex::default(),
            delay: Duration::from_millis(delay_ms),
            failure: None,
        }
    }

    fn sequence(&self) -> Vec<Event> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|(_, e)| *e)
            .collect()
    }
}

impl Sink for DelayedSink {
    async fn send(&self, event: Event) -> Result<()> {
        self.events
            .lock()
            .unwrap()
            .push((tokio::time::Instant::now(), event));
        ensure!(Some(event) != self.failure, "Lost acknowledgement");
        if !self.delay.is_zero() {
            sleep(self.delay).await;
        }
        Ok(())
    }

    async fn verify_pointer_position(&self, point: (u32, u32), pixels: (u32, u32)) -> Result<()> {
        let frame = frame();
        let (x, y) = frame.point(&frame.id, point.0, point.1)?;
        assert_eq!(pixels, frame.pixels);
        let events = self.sequence();
        assert_eq!(events.last(), Some(&Event::Move(x, y)));
        assert_eq!(
            events
                .iter()
                .rev()
                .find(|event| matches!(event, Event::Button(..))),
            Some(&Event::Button(PointerButton::Left, true)),
        );
        Ok(())
    }
}

fn frame() -> FrameTarget {
    FrameTarget {
        png: std::sync::Arc::from([]),
        focus: None,
        id: "test-frame".into(),
        pixels: (1500, 900),
        logical: Some((1000, 600)),
        observed_at: Instant::now(),
    }
}

fn click(origin: Option<(u32, u32)>, pace: InputPace) -> InputPlan {
    click_plan(Action::Click, origin, pace)
}

fn click_plan(
    action: impl FnOnce(Point) -> Action,
    origin: Option<(u32, u32)>,
    pace: InputPace,
) -> InputPlan {
    let frame = frame();
    let mut rng = timing::TimingRng::seeded(42);
    let plan = action(Point {
        verification_region: None,
        session_id: "test-session".into(),
        frame_id: frame.id.clone(),
        x: 1450,
        y: 850,
    })
    .plan(Some(&frame), pace, &mut rng)
    .unwrap();
    plan.with_pointer_origin(frame.pixels, frame.logical, origin, pace, &mut rng)
}

#[test]
fn drag_rejects_an_invalid_endpoint_or_frame_before_planning_motion() {
    let frame = frame();
    for (frame_id, start, end, reason) in [
        ("test-frame", (1500, 0), (50, 80), "outside the screenshot"),
        ("test-frame", (50, 80), (0, 900), "outside the screenshot"),
        ("test-frame", (50, 80), (50, 80), "must be different"),
        ("old-frame", (50, 80), (70, 90), "Screenshot is stale"),
    ] {
        let [start, end] = [start, end].map(|(x, y)| DragPoint {
            x,
            y,
            verification_region: None,
        });
        let action = Action::Drag(Drag {
            session_id: "test-session".into(),
            frame_id: frame_id.into(),
            start,
            end,
        });
        let result = action.plan(
            Some(&frame),
            InputPace::Immediate,
            &mut TimingRng::seeded(42),
        );
        assert!(
            result
                .err()
                .is_some_and(|error| error.to_string().contains(reason))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn drag_uses_the_selected_pace_for_approach_and_held_travel() {
    let frame = frame();
    let positions = [(50, 80), (1450, 850)];
    let run = |pace| {
        let mut rng = timing::TimingRng::seeded(42);
        let [start, end] = positions.map(|(x, y)| DragPoint {
            x,
            y,
            verification_region: None,
        });
        let plan = Action::Drag(Drag {
            session_id: "test-session".into(),
            frame_id: frame.id.clone(),
            start,
            end,
        })
        .plan(Some(&frame), pace, &mut rng)
        .unwrap()
        .with_pointer_origin(frame.pixels, frame.logical, Some((10, 10)), pace, &mut rng);
        async move {
            let sink = DelayedSink::new(0);
            let start = tokio::time::Instant::now();
            dispatch(&sink, plan, std::future::pending(), || Ok(()))
                .await
                .unwrap();
            (sink.sequence(), start.elapsed())
        }
    };
    let [start, end] = positions.map(|(x, y)| {
        let (x, y) = frame.point(&frame.id, x, y).unwrap();
        Event::Move(x, y)
    });
    let (immediate, _) = run(InputPace::Immediate).await;
    let press = Event::Button(PointerButton::Left, true);
    let release = Event::Button(PointerButton::Left, false);
    assert_eq!(immediate, [start, press, end, release]);
    let (natural, natural_time) = run(InputPace::Natural).await;
    let (slow, slow_time) = run(InputPace::Slow).await;
    for events in [natural, slow] {
        let press_index = events.iter().position(|event| *event == press).unwrap();
        assert!(press_index > 1, "{events:?}");
        assert_eq!(events[press_index - 1], start);
        let (release_event, held) = events[press_index + 1..].split_last().unwrap();
        assert_eq!(*release_event, release);
        assert!(held.len() > 1);
        assert!(held.iter().all(|event| matches!(event, Event::Move(..))));
        assert_eq!(held.last(), Some(&end));
    }
    assert!(slow_time > natural_time);
}

#[tokio::test(start_paused = true)]
async fn delayed_replies_skip_waypoints_and_click_once_at_the_exact_destination() {
    let expected = frame().point("test-frame", 1450, 850).unwrap();
    let mut counts = Vec::new();
    for delay in [10, 40, 200] {
        let sink = DelayedSink::new(delay);
        let started = Cell::new(0);
        dispatch(
            &sink,
            click(Some((40, 50)), InputPace::Natural),
            std::future::pending(),
            || {
                started.set(started.get() + 1);
                Ok(())
            },
        )
        .await
        .unwrap();
        let events = sink.sequence();
        assert_eq!(started.get(), 1);
        assert!(matches!(events[..events.len() - 2], [Event::Move(..), ..]));
        assert!(
            events[..events.len() - 2]
                .iter()
                .all(|e| matches!(e, Event::Move(..)))
        );
        assert_eq!(
            &events[events.len() - 3..],
            &[
                Event::Move(expected.0, expected.1),
                Event::Button(PointerButton::Left, true),
                Event::Button(PointerButton::Left, false)
            ]
        );
        counts.push(events.len() - 2);
    }
    assert!(counts[0] > counts[1] && counts[1] > counts[2], "{counts:?}");
}

#[tokio::test(start_paused = true)]
async fn loss_of_grant_during_travel_or_settle_never_presses() {
    for (origin, wait_ms, expected_start) in [
        (Some((40, 50)), 75, true),
        (None, 10, true),
        (Some((1450, 850)), 10, false),
    ] {
        let sink = DelayedSink::new(0);
        let started = Cell::new(false);
        let result = dispatch(
            &sink,
            click(origin, InputPace::Natural),
            sleep(Duration::from_millis(wait_ms)),
            || {
                started.set(true);
                Ok(())
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(started.get(), expected_start);
        assert_eq!(!sink.sequence().is_empty(), expected_start);
        assert!(sink.sequence().iter().all(|e| matches!(e, Event::Move(..))));
    }
}

#[tokio::test(start_paused = true)]
async fn immediate_and_unknown_origins_place_the_pointer_directly() {
    for (pace, origin) in [
        (InputPace::Immediate, Some((1, 1))),
        (InputPace::Natural, None),
        (InputPace::Slow, Some((1500, 0))),
    ] {
        let sink = DelayedSink::new(0);
        let start = tokio::time::Instant::now();
        dispatch(
            &sink,
            click(origin, pace),
            std::future::pending(),
            || Ok(()),
        )
        .await
        .unwrap();
        let (x, y) = frame().point("test-frame", 1450, 850).unwrap();
        assert_eq!(
            sink.sequence(),
            [
                Event::Move(x, y),
                Event::Button(PointerButton::Left, true),
                Event::Button(PointerButton::Left, false)
            ]
        );
        assert_eq!(start.elapsed().is_zero(), pace == InputPace::Immediate);
    }
}

#[tokio::test(start_paused = true)]
async fn interrupted_click_releases_once_even_if_press_acknowledgement_was_lost() {
    for (button, action) in [
        (PointerButton::Left, Action::Click as fn(Point) -> Action),
        (PointerButton::Right, Action::RightClick),
    ] {
        for fail_press in [false, true] {
            let sink = DelayedSink {
                failure: fail_press.then_some(Event::Button(button, true)),
                ..DelayedSink::new(0)
            };
            let plan = click_plan(action, Some((1450, 850)), InputPace::Natural);
            let stop = sleep(plan.steps[0].pause + Duration::from_millis(5));
            assert!(dispatch(&sink, plan, stop, || Ok(())).await.is_err());
            assert_eq!(
                sink.sequence(),
                [Event::Button(button, true), Event::Button(button, false)]
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn cancellation_between_scroll_ticks_preserves_only_the_delivered_prefix() {
    let frame = frame();
    let mut rng = timing::TimingRng::seeded(17);
    let plan = Action::Scroll(Scroll {
        verification_region: None,
        session_id: "test-session".into(),
        frame_id: frame.id.clone(),
        x: 1,
        y: 1,
        axis: ScrollAxis::Horizontal,
        steps: -12,
    })
    .plan(Some(&frame), InputPace::Natural, &mut rng)
    .unwrap();
    let plan = plan.with_pointer_origin(
        frame.pixels,
        frame.logical,
        Some((1, 1)),
        InputPace::Natural,
        &mut rng,
    );
    let first_gap = plan.steps[1].pause;
    assert!(!first_gap.is_zero());
    let sink = DelayedSink::new(0);
    assert!(
        dispatch(&sink, plan, sleep(first_gap / 2), || Ok(()))
            .await
            .is_err()
    );
    assert_eq!(sink.sequence(), [Event::Scroll(ScrollAxis::Horizontal, -1)]);
}
