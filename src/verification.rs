use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

/// Native screenshot pixels covering the target and the context identifying it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Region {
    pub(crate) fn validate(self, size: (u32, u32), point: (u32, u32)) -> Result<Self, String> {
        let right = self.x.checked_add(self.width);
        let bottom = self.y.checked_add(self.height);
        if self.width == 0
            || self.height == 0
            || right.is_none_or(|r| r > size.0 || point.0 < self.x || point.0 >= r)
            || bottom.is_none_or(|b| b > size.1 || point.1 < self.y || point.1 >= b)
        {
            return Err(
                "Verification region must be inside the screenshot and contain the target.".into(),
            );
        }
        Ok(self)
    }

    #[cfg(any(all(target_os = "linux", feature = "desktop"), test))]
    pub(crate) fn around(size: (u32, u32), point: (u32, u32), radius: (u32, u32)) -> Self {
        let x = point.0.saturating_sub(radius.0);
        let y = point.1.saturating_sub(radius.1);
        Self {
            x,
            y,
            width: point
                .0
                .saturating_add(radius.0)
                .saturating_add(1)
                .min(size.0)
                - x,
            height: point
                .1
                .saturating_add(radius.1)
                .saturating_add(1)
                .min(size.1)
                - y,
        }
    }
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
pub(crate) mod click {
    use std::time::Duration;

    use super::*;
    use crate::observation::ControlQuery;

    const MIN_TIMEOUT_MS: u32 = 100;
    const MAX_TIMEOUT_MS: u32 = 5000;
    const DEFAULT_TIMEOUT_MS: u32 = 2500;

    #[derive(Deserialize, Serialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub(crate) struct ExpectedResult {
        /// A named accessible control that should become uniquely visible after the click.
        pub control: ControlQuery,
        /// Time to look for the result after the click, in milliseconds. Defaults to 2500.
        #[schemars(range(min = MIN_TIMEOUT_MS, max = MAX_TIMEOUT_MS))]
        pub timeout_ms: Option<u32>,
    }

    impl ExpectedResult {
        pub(crate) fn validate(&self) -> Result<Duration, &'static str> {
            self.control.validate()?;
            let timeout_ms = self.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
            if !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&timeout_ms) {
                return Err("Result verification timeout must be between 100 and 5000 ms.");
            }
            Ok(Duration::from_millis(u64::from(timeout_ms)))
        }
    }

    #[derive(Clone, Copy, Default, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub(crate) enum InputDispatch {
        #[default]
        NotDispatched,
        Dispatched,
        Unknown,
    }

    #[derive(Serialize)]
    #[serde(tag = "status", rename_all = "snake_case")]
    pub(crate) enum Verification<Evidence> {
        NotAttempted,
        Verified {
            source: &'static str,
            control: Evidence,
            after_click_ms: u128,
        },
        TimedOut,
        Unavailable {
            reason: String,
        },
        Interrupted,
        Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_must_include_target_and_fit_the_capture_without_overflow() {
        let region = Region {
            x: 20,
            y: 30,
            width: 40,
            height: 50,
        };
        assert!(region.validate((100, 100), (20, 30)).is_ok());
        for point in [(19, 30), (60, 30), (20, 80)] {
            assert!(region.validate((100, 100), point).is_err());
        }
        assert!(
            Region { width: 0, ..region }
                .validate((100, 100), (20, 30))
                .is_err()
        );
        assert!(
            Region {
                width: u32::MAX,
                ..region
            }
            .validate((100, 100), (20, 30))
            .is_err()
        );
        assert!(region.validate((50, 50), (20, 30)).is_err());
        for point in [(0, 0), (99, 99)] {
            assert!(
                Region::around((100, 100), point, (160, 120))
                    .validate((100, 100), point)
                    .is_ok()
            );
        }
    }
}
