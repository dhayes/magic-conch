use std::{f64::consts::TAU, time::Duration};

use anyhow::{Result, ensure};

use super::{Event, InputPace, InputStep, NamedKey};

const KEY_FLOOR_MS: u64 = 30;
const MAX_PACING_MS: u64 = 100_000;

pub(crate) struct TimingRng(fastrand::Rng);

impl TimingRng {
    pub(crate) fn for_action() -> Self {
        Self(fastrand::Rng::new())
    }

    #[cfg(test)]
    pub(super) fn seeded(seed: u64) -> Self {
        Self(fastrand::Rng::with_seed(seed))
    }

    pub(super) fn unit(&mut self) -> f64 {
        self.0.f64()
    }

    pub(super) fn log_normal(&mut self, median: f64, sigma: f64, min: f64, max: f64) -> f64 {
        // Box-Muller followed by rejection samples the truncated distribution
        // without concentrating out-of-range draws at either boundary.
        loop {
            let radius = (-2.0 * (-self.unit()).ln_1p()).sqrt();
            let normal = radius * (TAU * self.unit()).cos();
            let sample = median * (sigma * normal).exp();
            if (min..=max).contains(&sample) {
                return sample;
            }
        }
    }

    fn exponential(&mut self, mean: f64, max: f64) -> f64 {
        let cdf_at_max = -(-max / mean).exp_m1();
        -mean * (-self.unit() * cdf_at_max).ln_1p()
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Boundary {
    #[default]
    None,
    Word,
    Sentence,
}

impl Boundary {
    fn at(ch: char) -> Self {
        match ch {
            '.' | '!' | '?' | '\n' => Self::Sentence,
            ',' | ':' | ';' => Self::Word,
            ch if ch.is_whitespace() => Self::Word,
            _ => Self::None,
        }
    }

    fn pause_ms(self, rng: &mut TimingRng) -> f64 {
        match self {
            Self::Word if rng.unit() < 0.20 => rng.exponential(60.0, 150.0),
            Self::Sentence if rng.unit() < 0.60 => rng.exponential(110.0, 240.0),
            _ => 0.0,
        }
    }
}

fn paced_key_ms(ms: u64, pace: InputPace) -> u64 {
    match pace {
        InputPace::Immediate => 0,
        InputPace::Natural => ms,
        // Shorten the sampled delay above the minimum, rounding to whole milliseconds.
        InputPace::NaturalFast => KEY_FLOOR_MS + ((ms - KEY_FLOOR_MS) * 45 + 50) / 100,
        InputPace::Slow => ms * 2,
    }
}

fn keysym(ch: char) -> i32 {
    match ch {
        '\n' => NamedKey::Enter.keysym(),
        ch if ch <= '\u{ff}' => ch as i32,
        ch => 0x0100_0000 | ch as i32,
    }
}

fn hold_ms(tempo: f64, rng: &mut TimingRng) -> u64 {
    rng.log_normal(60.0 * tempo, 0.22, KEY_FLOOR_MS as f64, 100.0)
        .round() as u64
}

pub(super) fn named_key_step(key: NamedKey, pace: InputPace, rng: &mut TimingRng) -> InputStep {
    let mut step = InputStep::from(Event::Key(key.keysym(), true));
    if pace != InputPace::Immediate {
        step.hold = Duration::from_millis(paced_key_ms(hold_ms(1.0, rng), pace));
    }
    step
}

pub(super) fn text_steps(
    text: &str,
    pace: InputPace,
    rng: &mut TimingRng,
) -> Result<Vec<InputStep>> {
    if pace == InputPace::Immediate {
        return Ok(text
            .chars()
            .map(|ch| Event::Key(keysym(ch), true).into())
            .collect());
    }

    let tempo = rng.log_normal(1.0, 0.10, 0.85, 1.20);
    let mut boundary = Boundary::None;
    let mut steps = Vec::new();
    for ch in text.chars() {
        let mut step = InputStep::from(Event::Key(keysym(ch), true));
        let separator = Boundary::at(ch);
        let extra_ms = if separator == Boundary::None {
            std::mem::take(&mut boundary).pause_ms(rng)
        } else {
            boundary = boundary.max(separator);
            0.0
        };
        if !steps.is_empty() {
            let gap_ms = rng.log_normal(100.0 * tempo, 0.35, KEY_FLOOR_MS as f64, 200.0);
            step.pause =
                Duration::from_millis(paced_key_ms((gap_ms + extra_ms).round() as u64, pace));
        }
        step.hold = Duration::from_millis(paced_key_ms(hold_ms(tempo, rng), pace));
        steps.push(step);
    }
    fit_keyboard_budget(&mut steps, paced_key_ms(KEY_FLOOR_MS, pace), MAX_PACING_MS)?;
    Ok(steps)
}

fn fit_keyboard_budget(steps: &mut [InputStep], floor_ms: u64, budget_ms: u64) -> Result<()> {
    let total: Duration = steps.iter().map(|step| step.pause + step.hold).sum();
    let total_ms = total.as_millis() as u64;
    if total_ms <= budget_ms {
        return Ok(());
    }

    let floors = (steps.len() as u64 * 2).saturating_sub(1) * floor_ms;
    ensure!(
        floors <= budget_ms,
        "Minimum typing time exceeds the action budget"
    );
    let allowed_slack = budget_ms - floors;
    let sampled_slack = total_ms - floors;
    // Spread rounding across the schedule so it adds up to exactly the budget.
    let mut remainder = 0;
    let mut compress = |duration: Duration| {
        let numerator = (duration.as_millis() as u64 - floor_ms) * allowed_slack + remainder;
        remainder = numerator % sampled_slack;
        Duration::from_millis(floor_ms + numerator / sampled_slack)
    };
    for (index, step) in steps.iter_mut().enumerate() {
        if index > 0 {
            step.pause = compress(step.pause);
        }
        step.hold = compress(step.hold);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn intervals(text: &str, pace: InputPace, seed: u64) -> Vec<(Duration, Duration)> {
        text_steps(text, pace, &mut TimingRng::seeded(seed))
            .unwrap()
            .into_iter()
            .map(|step| (step.pause, step.hold))
            .collect()
    }

    #[test]
    fn schedules_repeat_for_the_same_seed_and_scale_with_pace() {
        let text = "Sample words!\n  Next.";
        let natural = intervals(text, InputPace::Natural, 73);
        assert_eq!(natural, intervals(text, InputPace::Natural, 73));
        assert_ne!(natural, intervals(text, InputPace::Natural, 74));
        let natural_fast = intervals(text, InputPace::NaturalFast, 73);
        let slow = intervals(text, InputPace::Slow, 73);
        let immediate = intervals(text, InputPace::Immediate, 73);
        let speed_up = |delay: Duration| {
            let ms = delay.as_millis() as f64;
            Duration::from_millis((30.0 + 0.45 * (ms - 30.0)).round() as u64)
        };
        for (i, &(pause, hold)) in natural.iter().enumerate() {
            assert_eq!(slow[i], (pause * 2, hold * 2));
            assert_eq!(immediate[i], (Duration::ZERO, Duration::ZERO));
            assert!((30..=100).contains(&hold.as_millis()));
            if i == 0 {
                assert!(pause.is_zero());
                assert_eq!(natural_fast[i].0, Duration::ZERO);
            } else {
                assert!((30..=440).contains(&pause.as_millis()));
                assert_eq!(natural_fast[i].0, speed_up(pause));
            }
            assert_eq!(natural_fast[i].1, speed_up(hold));
        }
    }

    #[test]
    fn punctuation_runs_get_one_boundary_before_the_following_word() {
        for seed in 0..32 {
            let schedule = |text| intervals(text, InputPace::Natural, seed);
            // Swapping separators in a run preserves the strongest boundary.
            assert_eq!(schedule("a.  b"), schedule("a;:!b"));
            assert_eq!(schedule("a, ;b"), schedule("a: ,b"));
            // Separators at the end do not consume a boundary draw or add a wait.
            assert_eq!(schedule("abcd"), schedule("a.! "));
        }
        let mut extended_transitions = 0;
        for seed in 0..256 {
            let schedule = intervals("a.  b", InputPace::Natural, seed);
            assert!(
                schedule[1..4]
                    .iter()
                    .all(|(pause, _)| pause.as_millis() <= 200)
            );
            extended_transitions += usize::from(schedule[4].0.as_millis() > 200);
        }
        assert!(extended_transitions > 0);

        let mut rng = TimingRng::seeded(73);
        for (boundary, expected_rate, max) in [
            (Boundary::Word, 0.20, 150.0),
            (Boundary::Sentence, 0.60, 240.0),
        ] {
            let mut positive = 0;
            for _ in 0..10_000 {
                let pause = boundary.pause_ms(&mut rng);
                assert!((0.0..=max).contains(&pause));
                positive += usize::from(pause > 0.0);
            }
            assert!((positive as f64 / 10_000.0 - expected_rate).abs() < 0.03);
        }
    }

    #[test]
    fn compressed_plan_keeps_minimums_and_consumes_only_the_available_slack() {
        let mut steps: Vec<_> = (0..256)
            .map(|i| {
                let mut step = InputStep::from(Event::Key(65, true));
                step.hold = Duration::from_millis(if i == 0 { 60 } else { 200 });
                if i > 0 {
                    step.pause = Duration::from_millis(880);
                }
                step
            })
            .collect();
        fit_keyboard_budget(&mut steps, 60, MAX_PACING_MS).unwrap();
        let total: Duration = steps.iter().map(|step| step.hold + step.pause).sum();
        assert_eq!(total, Duration::from_millis(MAX_PACING_MS));
        assert!(steps[0].pause.is_zero());
        assert_eq!(steps[0].hold, Duration::from_millis(60));
        for step in &steps[1..] {
            assert!((60..200).contains(&step.hold.as_millis()));
            assert!((60..880).contains(&step.pause.as_millis()));
        }
        assert!(fit_keyboard_budget(&mut steps, 60, 30_000).is_err());
    }

    #[test]
    fn each_named_key_is_a_single_press_with_a_hold_but_no_gap() {
        use NamedKey::*;
        for key in [
            Enter, Escape, Tab, Backspace, Delete, Left, Right, Up, Down, Home, End, PageUp,
            PageDown, Space,
        ] {
            for (pace, range) in [
                (InputPace::Immediate, 0..=0),
                (InputPace::Natural, 30..=100),
                (InputPace::NaturalFast, 30..=62),
                (InputPace::Slow, 60..=200),
            ] {
                let step = named_key_step(key, pace, &mut TimingRng::seeded(99));
                assert_eq!(step.event, Event::Key(key.keysym(), true));
                assert!(step.pause.is_zero());
                assert!(range.contains(&step.hold.as_millis()));
            }
        }
    }
}
