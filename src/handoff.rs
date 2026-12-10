// Only physical device events enter this state machine. Device indices keep
// identical keys on different keyboards independent.
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

pub(crate) const IDLE: Duration = Duration::from_secs(5);
const ESC: u16 = 1;
const LEFT_CTRL: u16 = 29;
const RIGHT_CTRL: u16 = 97;

pub(crate) struct Activity {
    held: BTreeMap<(usize, u16), bool>,
    last: Instant,
}

impl Activity {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            held: BTreeMap::new(),
            last: now,
        }
    }

    pub(crate) fn motion(&mut self, now: Instant) {
        self.last = now;
    }

    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(crate) fn last_event(&self) -> Instant {
        self.last
    }

    pub(crate) fn key(&mut self, device: usize, code: u16, value: i32, now: Instant) -> bool {
        self.key_with_role(
            device,
            code,
            value,
            matches!(code, LEFT_CTRL | RIGHT_CTRL),
            code == ESC,
            now,
        )
    }

    pub(crate) fn key_with_role(
        &mut self,
        device: usize,
        code: u16,
        value: i32,
        control: bool,
        escape: bool,
        now: Instant,
    ) -> bool {
        self.motion(now);
        if value == 0 {
            self.held.remove(&(device, code));
            return false;
        }
        let new_press = self.held.insert((device, code), control).is_none();
        new_press && escape && value == 1 && self.held.values().any(|&held| held)
    }

    pub(crate) fn signal(&self, now: Instant) -> &'static str {
        if !self.held.is_empty() {
            "held"
        } else if now.duration_since(self.last) < IDLE {
            "active"
        } else {
            "idle"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handback_waits_for_every_release_and_five_quiet_seconds() {
        let now = Instant::now();
        let mut input = Activity::new(now);
        input.key(0, 272, 1, now);
        input.key(1, 272, 1, now);
        input.key(0, 272, 0, now);
        assert_eq!(input.signal(now + IDLE), "held");
        input.key(1, 272, 0, now + IDLE);
        input.motion(now + IDLE * 2);
        assert_eq!(
            input.signal(now + IDLE * 3 - Duration::from_millis(1)),
            "active"
        );
        assert_eq!(input.signal(now + IDLE * 3), "idle");
    }

    #[test]
    fn only_ctrl_escape_requests_stop() {
        let now = Instant::now();
        let mut input = Activity::new(now);
        assert!(!input.key(0, ESC, 1, now));
        assert!(!input.key(0, ESC, 0, now));
        for ctrl in [LEFT_CTRL, RIGHT_CTRL] {
            assert!(!input.key(0, ctrl, 1, now));
            assert!(input.key(1, ESC, 1, now));
            assert!(!input.key(1, ESC, 0, now));
            assert!(!input.key(0, ctrl, 0, now));
        }
    }
}
