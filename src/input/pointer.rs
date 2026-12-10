use super::{Event, InputPace, InputStep, PointerButton, ScrollAxis, timing::TimingRng};
use std::time::Duration;

type Position = (f64, f64);

/// A single sampled path. Evaluating it at a later time consumes no randomness.
pub(super) struct Trajectory {
    start: Position,
    end: Position,
    extent: Position,
    normal: Position,
    bend: [f64; 2],
    jitter: [f64; 3],
    duration: Duration,
}

impl Trajectory {
    pub(super) fn new(
        start: Position,
        end: Position,
        logical: (i32, i32),
        pace: InputPace,
        rng: &mut TimingRng,
    ) -> Option<Self> {
        let extent = (f64::from(logical.0), f64::from(logical.1));
        let inside =
            |(x, y): Position| (0.0..extent.0).contains(&x) && (0.0..extent.1).contains(&y);
        if pace == InputPace::Immediate || start == end || !inside(start) || !inside(end) {
            return None;
        }
        Some(Self::sample(start, end, extent, pace, rng, true))
    }

    pub(super) fn straight(
        start: Position,
        end: Position,
        logical: (i32, i32),
        pace: InputPace,
        rng: &mut TimingRng,
    ) -> Self {
        let extent = (f64::from(logical.0), f64::from(logical.1));
        Self::sample(start, end, extent, pace, rng, false)
    }

    fn sample(
        start: Position,
        end: Position,
        extent: Position,
        pace: InputPace,
        rng: &mut TimingRng,
        curved: bool,
    ) -> Self {
        let (dx, dy) = (end.0 - start.0, end.1 - start.1);
        let distance = dx.hypot(dy);
        let normal = (-dy / distance, dx / distance);
        // Coordinate-only MCP requests provide no trusted target width.
        let central_ms = 85.0 + 11.0 * distance.sqrt();
        let multiplier = rng.log_normal(1.0, 0.08, 0.85, 1.20);
        let duration = scaled_ms((central_ms * multiplier).clamp(100.0, 800.0), pace);
        let mut bend = [0.0; 2];
        let mut jitter = [0.0; 3];
        if curved && distance >= 32.0 {
            let bend_limit = (0.05 * distance).min(20.0);
            let amplitude = (0.003 * distance).min(1.5);
            // The two interior Bézier weights sum to 3q(1-q). Dividing the
            // jitter envelope by this sum gives at most 4/3. Keep both control
            // points that far inside the display for every possible sample.
            let clearance = normal_clearance(start, end, extent, normal);
            let scale = (clearance / (bend_limit + 4.0 * amplitude / 3.0)).min(1.0);
            let side = if rng.unit() < 0.5 { -1.0 } else { 1.0 };
            let second_side = if rng.unit() < 0.8 { side } else { -side };
            bend = [
                side * rng.unit() * bend_limit * scale,
                second_side * rng.unit() * bend_limit * scale,
            ];
            jitter = std::array::from_fn(|_| (2.0 * rng.unit() - 1.0) * amplitude * scale);
        }
        Self {
            start,
            end,
            extent,
            normal,
            bend,
            jitter,
            duration,
        }
    }

    pub(super) fn end(&self) -> Position {
        self.end
    }

    pub(super) fn duration(&self) -> Duration {
        self.duration
    }

    pub(super) fn point_at(&self, elapsed: Duration) -> Position {
        if elapsed >= self.duration {
            return self.end;
        }
        if elapsed.is_zero() {
            return self.start;
        }
        let u = elapsed.as_nanos() as f64 / self.duration.as_nanos() as f64;
        let q = (u.powi(3) * (10.0 + u * (-15.0 + 6.0 * u))).clamp(0.0, 1.0);
        let product = q * (1.0 - q);
        let lateral_bend = 3.0 * product * lerp(self.bend[0], self.bend[1], q);
        let (index, f) = if q < 0.5 {
            (0, 2.0 * q)
        } else {
            (1, 2.0 * q - 1.0)
        };
        let smooth = f * f * (3.0 - 2.0 * f);
        let lateral_jitter =
            16.0 * product.powi(2) * lerp(self.jitter[index], self.jitter[index + 1], smooth);
        let lateral = lateral_bend + lateral_jitter;
        // The control-point bounds handle the curve. Clamp the final floating
        // point operation too, since the portal's upper edge is exclusive.
        (
            (lerp(self.start.0, self.end.0, q) + self.normal.0 * lateral)
                .clamp(0.0, self.extent.0.next_down()),
            (lerp(self.start.1, self.end.1, q) + self.normal.1 * lateral)
                .clamp(0.0, self.extent.1.next_down()),
        )
    }
}

fn normal_clearance(start: Position, end: Position, extent: Position, normal: Position) -> f64 {
    let mut clearance = f64::INFINITY;
    for (start, end, limit, component) in [
        (start.0, end.0, extent.0, normal.0.abs()),
        (start.1, end.1, extent.1, normal.1.abs()),
    ] {
        if component > 0.0 {
            for fraction in [1.0 / 3.0, 2.0 / 3.0] {
                let value = lerp(start, end, fraction);
                clearance = clearance.min(value.min(limit - value) / component);
            }
        }
    }
    clearance.max(0.0)
}

fn lerp(start: f64, end: f64, fraction: f64) -> f64 {
    (end - start).mul_add(fraction, start)
}

fn scaled_ms(ms: f64, pace: InputPace) -> Duration {
    let factor = match pace {
        InputPace::Immediate => 0,
        InputPace::Natural | InputPace::NaturalFast => 1,
        InputPace::Slow => 2,
    };
    Duration::from_millis(ms.round() as u64 * factor)
}

pub(super) fn click_steps(
    (x, y): Position,
    button: PointerButton,
    pace: InputPace,
    rng: &mut TimingRng,
) -> Vec<InputStep> {
    let mut button: InputStep = Event::Button(button, true).into();
    if pace != InputPace::Immediate {
        button.pause = scaled_ms(rng.log_normal(45.0, 0.25, 20.0, 80.0), pace);
        button.hold = scaled_ms(rng.log_normal(70.0, 0.20, 40.0, 110.0), pace);
    }
    vec![Event::Move(x, y).into(), button]
}

pub(super) fn scroll_steps(
    (x, y): Position,
    axis: ScrollAxis,
    count: i32,
    pace: InputPace,
    rng: &mut TimingRng,
) -> Vec<InputStep> {
    debug_assert!(count != 0 && (-24..=24).contains(&count));
    let mut steps = vec![Event::Move(x, y).into()];
    let ticks = count.unsigned_abs();
    if pace == InputPace::Immediate || ticks == 1 {
        steps.push(Event::Scroll(axis, count).into());
        return steps;
    }
    let bursts = ticks.div_ceil(6);
    let multiplier = rng.log_normal(1.0, 0.10, 0.85, 1.20);
    for burst in 0..bursts {
        let length = ticks / bursts + u32::from(burst < ticks % bursts);
        for tick in 0..length {
            let gap = match (burst, tick) {
                (0, 0) => 0.0,
                (_, 0) => rng.log_normal(125.0, 0.22, 90.0, 180.0),
                _ => wheel_gap_ms(length, tick) * multiplier,
            };
            steps.push(InputStep {
                event: Event::Scroll(axis, count.signum()),
                pause: scaled_ms(gap, pace),
                hold: Duration::ZERO,
            });
        }
    }
    steps
}

// `tick` is the zero-based index of the tick after this gap.
fn wheel_gap_ms(length: u32, tick: u32) -> f64 {
    const SIX_TICK_GAPS: [f64; 5] = [65.0, 45.0, 40.0, 55.0, 85.0];
    if length == 2 {
        return 60.0;
    }
    let position = 4.0 * f64::from(tick - 1) / f64::from(length - 2);
    let low = position.floor() as usize;
    let high = position.ceil() as usize;
    lerp(SIX_TICK_GAPS[low], SIX_TICK_GAPS[high], position.fract())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_seeded_bounded_and_reach_the_exact_endpoint() {
        for (extent, start, end) in [
            ((480, 900), (0.0, 0.0), (479.75, 899.75)),
            ((900, 480), (899.5, 0.0), (0.25, 0.0)),
            ((900, 480), (0.0, 479.875), (899.5, 479.9375)),
            ((1920, 1080), (1500.5, 800.5), (100.25, 920.5)),
        ] {
            for seed in 0..32 {
                let path = |pace| {
                    Trajectory::new(start, end, extent, pace, &mut TimingRng::seeded(seed)).unwrap()
                };
                let natural = path(InputPace::Natural);
                let natural_fast = path(InputPace::NaturalFast);
                let slow = path(InputPace::Slow);
                assert_eq!(natural.point_at(Duration::ZERO), start);
                assert_eq!(natural.point_at(natural.duration()), end);
                assert_eq!(natural.point_at(Duration::MAX), end);
                assert_eq!(natural_fast.duration(), natural.duration());
                assert_eq!(slow.duration(), 2 * natural.duration());
                let dx = end.0 - start.0;
                let dy = end.1 - start.1;
                let distance = dx.hypot(dy);
                let mut last_progress = 0.0;
                for i in 0..=100 {
                    let elapsed = natural.duration() * i / 100;
                    let (x, y) = natural.point_at(elapsed);
                    assert_eq!((x, y), natural_fast.point_at(elapsed));
                    assert_eq!((x, y), slow.point_at(2 * elapsed));
                    assert!((0.0..f64::from(extent.0)).contains(&x));
                    assert!((0.0..f64::from(extent.1)).contains(&y));
                    let progress = (dx * (x - start.0) + dy * (y - start.1)) / distance;
                    assert!(progress >= last_progress);
                    last_progress = progress;
                }
            }
        }
    }

    #[test]
    fn travel_uses_distance_eases_at_both_ends_and_skips_unusable_origins() {
        let make = |start, end, pace| {
            Trajectory::new(start, end, (4096, 1024), pace, &mut TimingRng::seeded(91))
        };
        let start = (24.5, 128.0);
        let short = make(start, (48.5, 128.0), InputPace::Natural).unwrap();
        let long = make(start, (3024.5, 128.0), InputPace::Natural).unwrap();
        assert!(short.duration() < long.duration());
        assert!((100..=800).contains(&long.duration().as_millis()));
        let point = |quarter| short.point_at(short.duration() * quarter / 4);
        assert!(point(1).0 - point(0).0 < point(2).0 - point(1).0);
        assert!(point(4).0 - point(3).0 < point(3).0 - point(2).0);
        assert!((0..=4).all(|q| point(q).1 == 128.0));
        assert!(make(start, (25.0, 129.0), InputPace::Immediate).is_none());
        for invalid in [start, (-1.0, 0.0), (0.0, 1024.0), (f64::NAN, 1.0)] {
            assert!(make(invalid, start, InputPace::Natural).is_none());
        }
        let other = Trajectory::new(
            start,
            long.end,
            (4096, 1024),
            InputPace::Natural,
            &mut TimingRng::seeded(8),
        )
        .unwrap();
        assert_ne!(
            long.point_at(long.duration() / 2).1,
            other.point_at(other.duration() / 2).1
        );
    }

    #[test]
    fn click_has_one_press_with_settle_and_hold() {
        let clicks = |pace| {
            click_steps(
                (12.5, 2.5),
                PointerButton::Left,
                pace,
                &mut TimingRng::seeded(19),
            )
        };
        let natural = clicks(InputPace::Natural);
        let natural_fast = clicks(InputPace::NaturalFast);
        let slow = clicks(InputPace::Slow);
        for steps in [
            &natural,
            &natural_fast,
            &slow,
            &clicks(InputPace::Immediate),
        ] {
            assert_eq!(steps.len(), 2);
            assert_eq!(steps[0].event, Event::Move(12.5, 2.5));
            assert_eq!(steps[1].event, Event::Button(PointerButton::Left, true));
        }
        assert!((20..=80).contains(&natural[1].pause.as_millis()));
        assert!((40..=110).contains(&natural[1].hold.as_millis()));
        assert_eq!(natural_fast[1].pause, natural[1].pause);
        assert_eq!(natural_fast[1].hold, natural[1].hold);
        assert_eq!(slow[1].pause, 2 * natural[1].pause);
        assert_eq!(slow[1].hold, 2 * natural[1].hold);
        assert!(
            clicks(InputPace::Immediate)
                .iter()
                .all(|s| s.pause.is_zero() && s.hold.is_zero())
        );
    }

    #[test]
    fn scroll_plans_preserve_every_tick_and_keep_bursts_balanced() {
        for axis in [ScrollAxis::Horizontal, ScrollAxis::Vertical] {
            for count in (-24..=24).filter(|&count| count != 0) {
                let wheel = |pace| {
                    scroll_steps((20.0, 30.0), axis, count, pace, &mut TimingRng::seeded(82))
                };
                let fast = wheel(InputPace::Immediate);
                assert_eq!(fast.len(), 2);
                assert_eq!(fast[1].event, Event::Scroll(axis, count));
                assert!(fast.iter().all(|s| s.pause.is_zero() && s.hold.is_zero()));
                let normal = wheel(InputPace::Natural);
                let natural_fast = wheel(InputPace::NaturalFast);
                let slow = wheel(InputPace::Slow);
                let ticks = count.unsigned_abs() as usize;
                assert_eq!(normal.len(), 1 + ticks);
                assert_eq!(normal[0].event, Event::Move(20.0, 30.0));
                assert!(normal[1].pause.is_zero());
                assert!(
                    natural_fast
                        .iter()
                        .map(|s| (s.event, s.pause, s.hold))
                        .eq(normal.iter().map(|s| (s.event, s.pause, s.hold)))
                );
                assert_eq!(slow.len(), normal.len());
                let bursts = ticks.div_ceil(6);
                let mut first_tick = 1;
                for burst in 0..bursts {
                    let length = ticks / bursts + usize::from(burst < ticks % bursts);
                    for tick in 0..length {
                        let step = &normal[first_tick + tick];
                        assert_eq!(step.event, Event::Scroll(axis, count.signum()));
                        assert!(step.hold.is_zero());
                        assert_eq!(slow[first_tick + tick].pause, 2 * step.pause);
                        let pause_ms = step.pause.as_millis();
                        if burst > 0 && tick == 0 {
                            assert!((90..=180).contains(&pause_ms));
                        } else if tick > 0 {
                            let base = wheel_gap_ms(length as u32, tick as u32);
                            assert!(
                                ((0.85 * base).round() as u128..=(1.20 * base).round() as u128)
                                    .contains(&pause_ms)
                            );
                        }
                    }
                    first_tick += length;
                }
            }
        }
        assert_eq!(wheel_gap_ms(2, 1), 60.0);
        assert_eq!(wheel_gap_ms(3, 1), 65.0);
        assert_eq!(wheel_gap_ms(3, 2), 85.0);
        assert_eq!(
            (1..6).map(|tick| wheel_gap_ms(6, tick)).collect::<Vec<_>>(),
            [65.0, 45.0, 40.0, 55.0, 85.0]
        );
    }
}
