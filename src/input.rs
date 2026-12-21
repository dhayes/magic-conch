use std::{
    future::Future,
    pin::Pin,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use tokio::time::{Instant as Clock, sleep, sleep_until, timeout};

use crate::keyboard_input::{NamedKey, validate_text};
use crate::observation::ControlQuery;
use crate::verification::{
    Region,
    click::{ExpectedResult, InputDispatch},
};

pub(crate) mod timing;
use timing::TimingRng;

#[cfg(test)]
mod dispatch_tests;
mod pointer;
mod shortcut;
pub(crate) use shortcut::{Chord, Modifier, Shortcut, base_keysym};

pub(crate) const FRAME_AGE: Duration = Duration::from_secs(30);
const EVENT_TIMEOUT: Duration = Duration::from_secs(2);
const ACTION_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Point {
    /// Session ID from the current desktop status or observation.
    pub session_id: String,
    /// Frame ID returned by the latest screenshot.
    pub frame_id: String,
    /// Horizontal pixel in the screenshot (zero-based).
    pub x: u32,
    /// Vertical pixel in the screenshot (zero-based).
    pub y: u32,
    /// Optional native-pixel rectangle covering the target and identifying context.
    /// Defaults to a 321 × 241 patch. Include row labels or the enclosing window when needed.
    #[serde(default)]
    pub verification_region: Option<crate::verification::Region>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DragPoint {
    /// Horizontal pixel in the screenshot (zero-based).
    pub x: u32,
    /// Vertical pixel in the screenshot (zero-based).
    pub y: u32,
    /// Optional native-pixel rectangle covering the endpoint and identifying context.
    /// Defaults to a 321 × 241 patch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_region: Option<Region>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Drag {
    /// Session ID from the current desktop status or observation.
    pub session_id: String,
    /// Frame ID from the latest screenshot, used for both endpoints.
    pub frame_id: String,
    /// Where to press the native left button.
    pub start: DragPoint,
    /// Where to release the native left button. Must differ from start.
    pub end: DragPoint,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClickRequest {
    #[serde(flatten)]
    pub point: Point,
    /// Optional verification of a newly visible accessibility control when supported.
    pub expected_result: Option<ExpectedResult>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct VerifiedClick {
    pub point: Point,
    pub expected_result: ExpectedResult,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccessibleClick {
    /// Session ID from the current desktop status or observation.
    pub session_id: String,
    /// Exact visible name and optional role in the focused shared window.
    pub control: Option<ControlQuery>,
    /// Binds a workflow's exact named click to an observed X11 window.
    #[schemars(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_frame_id: Option<String>,
    // Older adapters serialize this unused field as null for ordinary clicks.
    #[serde(rename = "image_result", default, skip_serializing)]
    #[schemars(skip)]
    pub _image_result: (),
    /// Control reference from inspect_window or desktop panel reference from inspect_desktop in the current sharing session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_ref: Option<String>,
    /// Ensure a referenced checkbox has the requested state with at most one press.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition: Option<CheckboxTransition>,
    /// Optionally verify a newly visible accessibility control after button release.
    pub expected_result: Option<ExpectedResult>,
    /// Reference from inspect_window to a currently visible control in the same window that should hold focus after the click. Requires supports_expected_focus. Use with control or target_ref and omit transition and expected_result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_focus_ref: Option<String>,
}

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CheckboxState {
    pub checked: bool,
}

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CheckboxTransition {
    pub from: CheckboxState,
    pub to: CheckboxState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReferenceUse {
    Click,
    InspectState,
    Type,
}

#[derive(Clone)]
pub(crate) enum AccessibleClickTarget {
    Control(ControlQuery),
    Reference(String, ReferenceUse),
}

impl AccessibleClick {
    pub(crate) fn target(&self) -> Result<AccessibleClickTarget, &'static str> {
        if let Some(token) = self.window_frame_id.as_deref()
            && (self.control.is_none() || !valid_reference(token))
        {
            return Err("A scoped click requires an exact control and a valid window observation.");
        }
        if let Some(transition) = self.transition
            && (self.target_ref.is_none()
                || self.expected_result.is_some()
                || transition.from.checked == transition.to.checked)
        {
            return Err(
                "Supply a reference and distinct checkbox states for a transition. Omit expected_result.",
            );
        }
        match (&self.control, &self.target_ref) {
            (Some(control), None) => {
                control.validate()?;
                Ok(AccessibleClickTarget::Control(control.clone()))
            }
            (None, Some(token)) if valid_reference(token) => Ok(AccessibleClickTarget::Reference(
                token.clone(),
                ReferenceUse::Click,
            )),
            _ => Err("Supply exactly one of control or a valid target_ref."),
        }
    }
}

pub(crate) fn valid_reference(token: &str) -> bool {
    token.len() == 36 && uuid::Uuid::try_parse(token).is_ok()
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Scroll {
    /// Session ID from the current desktop status or observation.
    pub session_id: String,
    pub frame_id: String,
    pub x: u32,
    pub y: u32,
    /// Optional native-pixel rectangle covering the target and identifying context.
    /// Defaults to a 321 × 241 patch. Include row labels or the enclosing window when needed.
    #[serde(default)]
    pub verification_region: Option<crate::verification::Region>,
    /// Discrete scroll steps, with positive values for down or right.
    pub steps: i32,
    pub axis: ScrollAxis,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ScrollAxis {
    Vertical,
    Horizontal,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Text {
    /// Session ID from the current desktop status or observation.
    pub session_id: String,
    /// Fresh screenshot frame_id or the keyboard_frame_id returned by inspect_window with the target focused. Use when keyboard_frame_required is true and target_ref is omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_id: Option<String>,
    /// Reference to the currently focused editable field, as an alternative to frame_id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_ref: Option<String>,
    /// Text to type in the current focus, up to 256 characters.
    pub text: String,
    /// Reference from inspect_window to a currently visible control in the same window that should hold focus after typing. Requires supports_expected_focus.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_focus_ref: Option<String>,
    /// Optional idempotency key. Use the same key for retries of this action and a new key for new input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Key {
    /// Session ID from the current desktop status or observation.
    pub session_id: String,
    /// Fresh screenshot frame_id or the keyboard_frame_id returned by inspect_window with the target focused. Required when keyboard_frame_required is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_id: Option<String>,
    pub key: NamedKey,
    /// Reference from inspect_window to a currently visible control in the same window that should hold focus after the key press. Requires supports_expected_focus.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_focus_ref: Option<String>,
    /// Optional idempotency key. Use the same key for retries of this action and a new key for new input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub(crate) enum Action {
    Click(Point),
    RightClick(Point),
    Drag(Drag),
    ClickVerified(VerifiedClick),
    ClickAccessible(AccessibleClick),
    MoveAndClick(Point),
    MoveAndClickVerified(VerifiedClick),
    Scroll(Scroll),
    TypeText(Text),
    PressKey(Key),
    PressShortcut(Shortcut),
    MovePointer(Point),
}

pub(crate) type PointerTarget = ((u32, u32), Option<Region>);

#[derive(Clone, Copy)]
pub(crate) struct PointerContext {
    pub start: PointerTarget,
    pub end: Option<PointerTarget>,
}

#[derive(Clone)]
pub(crate) struct FrameTarget {
    pub id: String,
    pub pixels: (u32, u32),
    pub logical: Option<(i32, i32)>,
    pub observed_at: Instant,
    pub png: std::sync::Arc<[u8]>,
    pub focus: Option<u32>,
}

#[derive(Debug)]
pub(crate) struct StaleFrame;

impl std::fmt::Display for StaleFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Screenshot is stale. Request a fresh screenshot before sending pointer input.")
    }
}

impl std::error::Error for StaleFrame {}

impl FrameTarget {
    pub(crate) fn ensure_recent(&self) -> Result<()> {
        ensure!(self.observed_at.elapsed() <= FRAME_AGE, StaleFrame);
        Ok(())
    }

    fn point(&self, id: &str, x: u32, y: u32) -> Result<(f64, f64)> {
        self.ensure_recent()?;
        ensure!(
            self.id == id,
            "Screenshot is stale. Request a fresh screenshot before sending pointer input."
        );
        logical_point((x, y), self.pixels, self.logical)
    }
}

fn logical_point(
    (x, y): (u32, u32),
    (width, height): (u32, u32),
    logical: Option<(i32, i32)>,
) -> Result<(f64, f64)> {
    ensure!(
        x < width && y < height,
        "The point is outside the screenshot"
    );
    let (logical_width, logical_height) =
        logical.context("The shared display dimensions are unavailable")?;
    ensure!(
        logical_width > 0 && logical_height > 0,
        "Invalid logical screen dimensions"
    );
    Ok((
        (f64::from(x) + 0.5) * f64::from(logical_width) / f64::from(width),
        (f64::from(y) + 0.5) * f64::from(logical_height) / f64::from(height),
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PointerButton {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Event {
    Move(f64, f64),
    Scroll(ScrollAxis, i32),
    Button(PointerButton, bool),
    Key(i32, bool),
    Shortcut(Chord),
}

impl Event {
    pub(crate) fn release(self) -> Option<Self> {
        match self {
            Self::Button(button, true) => Some(Self::Button(button, false)),
            Self::Key(code, true) => Some(Self::Key(code, false)),
            _ => None,
        }
    }
}

/// Selected in the desktop panel when starting a control session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InputPace {
    #[default]
    Immediate,
    Natural,
    NaturalFast,
    Slow,
}

pub(crate) struct InputStep {
    event: Event,
    pause: Duration,
    hold: Duration,
}

impl From<Event> for InputStep {
    fn from(event: Event) -> Self {
        Self {
            event,
            pause: Duration::ZERO,
            hold: Duration::ZERO,
        }
    }
}

impl Action {
    pub(crate) fn has_idempotency_key(&self) -> bool {
        match self {
            Self::TypeText(text) => text.idempotency_key.is_some(),
            Self::PressKey(key) => key.idempotency_key.is_some(),
            Self::PressShortcut(shortcut) => shortcut.idempotency_key.is_some(),
            _ => false,
        }
    }

    pub(crate) fn required_capability(&self) -> Option<&'static str> {
        match self {
            Self::PressShortcut(_) => Some("supports_keyboard_shortcuts"),
            _ => None,
        }
    }

    pub(crate) fn expected_result(&self) -> Option<&ExpectedResult> {
        match self {
            Self::ClickVerified(click) | Self::MoveAndClickVerified(click) => {
                Some(&click.expected_result)
            }
            Self::ClickAccessible(click) => click.expected_result.as_ref(),
            _ => None,
        }
    }

    pub(crate) fn expected_focus_ref(&self) -> Option<&str> {
        match self {
            Self::ClickAccessible(click) => click.expected_focus_ref.as_deref(),
            Self::TypeText(text) => text.expected_focus_ref.as_deref(),
            Self::PressKey(press) => press.expected_focus_ref.as_deref(),
            Self::PressShortcut(shortcut) => shortcut.expected_focus_ref.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn validate_expected_focus(&self) -> Result<(), &'static str> {
        let Some(reference) = self.expected_focus_ref() else {
            return Ok(());
        };
        if !valid_reference(reference) {
            return Err("Supply a valid expected_focus_ref from inspect_window.");
        }
        if let Self::ClickAccessible(click) = self
            && (click.transition.is_some() || click.expected_result.is_some())
        {
            return Err("Omit transition and expected_result when supplying expected_focus_ref.");
        }
        Ok(())
    }

    pub(crate) fn accessible_click(&self) -> Option<&AccessibleClick> {
        match self {
            Self::ClickAccessible(click) => Some(click),
            _ => None,
        }
    }

    pub(crate) fn session_id(&self) -> &str {
        match self {
            Self::Click(p) | Self::RightClick(p) | Self::MoveAndClick(p) | Self::MovePointer(p) => {
                &p.session_id
            }
            Self::ClickVerified(click) | Self::MoveAndClickVerified(click) => {
                &click.point.session_id
            }
            Self::Drag(drag) => &drag.session_id,
            Self::ClickAccessible(click) => &click.session_id,
            Self::Scroll(p) => &p.session_id,
            Self::TypeText(p) => &p.session_id,
            Self::PressKey(p) => &p.session_id,
            Self::PressShortcut(p) => &p.session_id,
        }
    }

    pub(crate) fn check_session(&self, expected: &str) -> Result<()> {
        ensure!(
            self.session_id() == expected,
            "The input belongs to a different sharing session"
        );
        Ok(())
    }

    pub(crate) fn pointer_context(&self) -> Option<PointerContext> {
        let start = match self {
            Self::Click(p)
            | Self::RightClick(p)
            | Self::ClickVerified(VerifiedClick { point: p, .. })
            | Self::MoveAndClick(p)
            | Self::MoveAndClickVerified(VerifiedClick { point: p, .. })
            | Self::MovePointer(p) => ((p.x, p.y), p.verification_region),
            Self::Scroll(p) => ((p.x, p.y), p.verification_region),
            Self::Drag(drag) => {
                return Some(PointerContext {
                    start: ((drag.start.x, drag.start.y), drag.start.verification_region),
                    end: Some(((drag.end.x, drag.end.y), drag.end.verification_region)),
                });
            }
            _ => return None,
        };
        Some(PointerContext { start, end: None })
    }

    pub(crate) fn uses_pointer(&self) -> bool {
        self.pointer_context().is_some() || self.accessible_click().is_some()
    }

    pub(crate) fn keyboard_frame_id(&self) -> Option<&str> {
        match self {
            Self::TypeText(text) => text.frame_id.as_deref(),
            Self::PressKey(press) => press.frame_id.as_deref(),
            Self::PressShortcut(shortcut) => shortcut.frame_id.as_deref(),
            _ => None,
        }
    }

    #[cfg(test)]
    fn steps(self, frame: Option<&FrameTarget>, input_pace: InputPace) -> Result<Vec<InputStep>> {
        Ok(self
            .plan(frame, input_pace, &mut TimingRng::for_action())?
            .steps)
    }

    pub(crate) fn plan(
        &self,
        frame: Option<&FrameTarget>,
        input_pace: InputPace,
        rng: &mut TimingRng,
    ) -> Result<InputPlan> {
        let pointer = |id: &str, x, y| {
            frame
                .context("Request a screenshot before sending pointer input")?
                .point(id, x, y)
        };
        let mut click = |point: &Point, button| {
            let destination = pointer(&point.frame_id, point.x, point.y)?;
            Ok::<_, anyhow::Error>(pointer::click_steps(destination, button, input_pace, rng))
        };
        Ok(match self {
            Self::MovePointer(point) => {
                let (x, y) = pointer(&point.frame_id, point.x, point.y)?;
                vec![Event::Move(x, y).into()]
            }
            Self::Click(point)
            | Self::ClickVerified(VerifiedClick { point, .. })
            | Self::MoveAndClick(point)
            | Self::MoveAndClickVerified(VerifiedClick { point, .. }) => {
                click(point, PointerButton::Left)?
            }
            Self::RightClick(point) => click(point, PointerButton::Right)?,
            Self::Drag(drag) => {
                let frame = frame.context("Request a screenshot before dragging")?;
                let start = frame.point(&drag.frame_id, drag.start.x, drag.start.y)?;
                let end_pixel = (drag.end.x, drag.end.y);
                let destination = frame.point(&drag.frame_id, end_pixel.0, end_pixel.1)?;
                ensure!(start != destination, "Drag endpoints must be different");
                let bounds = frame
                    .logical
                    .context("The shared display dimensions are unavailable")?;
                let mut plan = InputPlan::from(pointer::click_steps(
                    start,
                    PointerButton::Left,
                    input_pace,
                    rng,
                ));
                plan.drag = Some(DragMotion {
                    path: pointer::Trajectory::straight(
                        start,
                        destination,
                        bounds,
                        input_pace,
                        rng,
                    ),
                    end_pixel,
                    pixels: frame.pixels,
                });
                return Ok(plan);
            }
            Self::ClickAccessible(_) => {
                anyhow::bail!("Resolve the accessible target before planning input")
            }
            Self::Scroll(scroll) => {
                ensure!(
                    (-24..=24).contains(&scroll.steps) && scroll.steps != 0,
                    "Scroll steps must be between -24 and 24 and cannot be zero"
                );
                let (x, y) = pointer(&scroll.frame_id, scroll.x, scroll.y)?;
                pointer::scroll_steps((x, y), scroll.axis, scroll.steps, input_pace, rng)
            }
            Self::TypeText(text) => {
                validate_text(&text.text).map_err(anyhow::Error::msg)?;
                timing::text_steps(&text.text, input_pace, rng)?
            }
            Self::PressKey(key) => vec![timing::named_key_step(key.key, input_pace, rng)],
            Self::PressShortcut(shortcut) => vec![Event::Shortcut(shortcut.chord()?).into()],
        }
        .into())
    }
}

/// Coordinate actions begin with one absolute move. Replace it with travel only
/// when the preflight capture supplies a current origin on the granted display.
pub(crate) struct InputPlan {
    steps: Vec<InputStep>,
    travel: Option<pointer::Trajectory>,
    drag: Option<DragMotion>,
}

struct DragMotion {
    path: pointer::Trajectory,
    end_pixel: (u32, u32),
    pixels: (u32, u32),
}

impl From<Vec<InputStep>> for InputPlan {
    fn from(steps: Vec<InputStep>) -> Self {
        Self {
            steps,
            travel: None,
            drag: None,
        }
    }
}

impl InputPlan {
    pub(crate) fn click_at(
        point: (u32, u32),
        dimensions: (i32, i32),
        pace: InputPace,
        rng: &mut TimingRng,
    ) -> Result<Self> {
        let pixels = (u32::try_from(dimensions.0)?, u32::try_from(dimensions.1)?);
        let destination = logical_point(point, pixels, Some(dimensions))?;
        Ok(pointer::click_steps(destination, PointerButton::Left, pace, rng).into())
    }

    pub(crate) fn keysyms(&self) -> impl Iterator<Item = i32> + '_ {
        self.steps.iter().filter_map(|step| match step.event {
            Event::Key(keysym, true) => Some(keysym),
            _ => None,
        })
    }

    pub(crate) fn chords(&self) -> impl Iterator<Item = Chord> + '_ {
        self.steps.iter().filter_map(|step| match step.event {
            Event::Shortcut(chord) => Some(chord),
            _ => None,
        })
    }

    pub(crate) fn pointer_destination(&self) -> Option<(f64, f64)> {
        match self.steps.first().map(|step| step.event) {
            Some(Event::Move(x, y)) => Some((x, y)),
            _ => None,
        }
    }

    pub(crate) fn drag_endpoints(&self) -> Option<((f64, f64), (f64, f64))> {
        self.pointer_destination()
            .zip(self.drag.as_ref().map(|drag| drag.path.end()))
    }

    pub(crate) fn with_pointer_origin(
        mut self,
        pixels: (u32, u32),
        logical: Option<(i32, i32)>,
        origin: Option<(u32, u32)>,
        pace: InputPace,
        rng: &mut timing::TimingRng,
    ) -> Self {
        let Some(Event::Move(x, y)) = self.steps.first().map(|step| step.event) else {
            return self;
        };
        if pace == InputPace::Immediate {
            return self;
        }
        if let (Some(origin), Some(bounds)) = (origin, logical)
            && let Ok(start) = logical_point(origin, pixels, logical)
        {
            self.travel = pointer::Trajectory::new(start, (x, y), bounds, pace, rng);
            if self.travel.is_some() || (start == (x, y) && self.steps.len() > 1) {
                self.steps.remove(0);
            }
        }
        self
    }
}

/// Native submission can happen after asynchronous focus/layout/position checks.
#[derive(Default)]
pub(crate) struct EventDelivery {
    submitted: bool,
    scroll_steps_confirmed: u32,
}

impl EventDelivery {
    fn outcome(&self, acknowledged: bool) -> InputDispatch {
        if acknowledged {
            InputDispatch::Dispatched
        } else if self.submitted {
            InputDispatch::Unknown
        } else {
            InputDispatch::NotDispatched
        }
    }

    pub(crate) fn submit(&mut self) {
        self.submitted = true;
    }

    pub(crate) fn confirm_scroll_step(&mut self) {
        self.submitted = false;
        self.scroll_steps_confirmed += 1;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeyboardFocus {
    pub(crate) leaf: u32,
    pub(crate) managed_window: Option<u32>,
}

impl From<u32> for KeyboardFocus {
    fn from(leaf: u32) -> Self {
        Self {
            leaf,
            managed_window: None,
        }
    }
}

pub(crate) trait Sink: Sync {
    fn send(&self, event: Event) -> impl Future<Output = Result<()>> + Send;

    fn send_tracked(
        &self,
        event: Event,
        delivery: &mut EventDelivery,
    ) -> impl Future<Output = Result<()>> + Send {
        async move {
            delivery.submit();
            self.send(event).await
        }
    }

    fn verify_pointer_position(
        &self,
        _point: (u32, u32),
        _pixels: (u32, u32),
    ) -> impl Future<Output = Result<()>> + Send {
        std::future::ready(Ok(()))
    }

    fn verify_drag_end(
        &self,
        point: (u32, u32),
        pixels: (u32, u32),
    ) -> impl Future<Output = Result<()>> + Send {
        self.verify_pointer_position(point, pixels)
    }

    fn validate_drag_endpoints(&self, _start: (f64, f64), _end: (f64, f64)) -> Result<()> {
        Ok(())
    }

    fn requires_keyboard_frame(&self) -> bool {
        false
    }

    fn prepare(
        &self,
        _plan: &InputPlan,
        _focus: Option<KeyboardFocus>,
    ) -> impl Future<Output = Result<()>> + Send {
        std::future::ready(Ok(()))
    }

    fn release(&self, event: Event) -> impl Future<Output = Result<()>> + Send {
        async move {
            if let Some(release) = event.release() {
                self.send(release).await?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
pub(crate) async fn dispatch(
    sink: &impl Sink,
    plan: impl Into<InputPlan>,
    stop: impl Future<Output = ()>,
    on_start: impl FnOnce() -> Result<()>,
) -> Result<()> {
    dispatch_checked(
        sink,
        plan,
        stop,
        on_start,
        |_, _| async { Ok(()) },
        &mut DispatchProgress::default(),
    )
    .await
}

#[derive(Debug)]
pub(crate) struct InputStopped;

impl std::fmt::Display for InputStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Control session ended or input was interrupted")
    }
}

impl std::error::Error for InputStopped {}

#[derive(Debug)]
pub(crate) struct PointerPositionChanged;

impl std::fmt::Display for PointerPositionChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "Cannot confirm the pointer at the requested position. Request a fresh screenshot.",
        )
    }
}

impl std::error::Error for PointerPositionChanged {}

#[derive(Debug)]
pub(crate) struct KeyboardFocusChanged;

impl std::fmt::Display for KeyboardFocusChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "Keyboard focus changed. Observe the intended window again before sending more input.",
        )
    }
}

impl std::error::Error for KeyboardFocusChanged {}

#[derive(Default)]
pub(crate) struct DispatchProgress {
    pub(crate) activation: InputDispatch,
    pub(crate) motion: InputDispatch,
    pub(crate) key_events_confirmed: usize,
    pub(crate) scroll_steps_confirmed: u32,
    pub(crate) current_event_unknown: bool,
    pub(crate) drag_motion: InputDispatch,
    pub(crate) drag_end_verified: bool,
    pub(crate) drag_release: InputDispatch,
}

impl DispatchProgress {
    fn record(&mut self, event: Event, delivery: EventDelivery, acknowledged: bool) {
        let unknown = delivery.submitted && !acknowledged;
        let outcome = delivery.outcome(acknowledged);
        match event {
            Event::Move(..) => {
                if !matches!(self.motion, InputDispatch::Dispatched) {
                    self.motion = outcome;
                }
            }
            Event::Button(_, true) => self.activation = outcome,
            Event::Key(_, true) | Event::Shortcut(_) => {
                self.current_event_unknown = unknown;
                self.key_events_confirmed += usize::from(acknowledged);
            }
            Event::Scroll(_, steps) => {
                self.scroll_steps_confirmed += if acknowledged {
                    steps.unsigned_abs()
                } else {
                    delivery.scroll_steps_confirmed
                };
                self.current_event_unknown = unknown;
                self.activation = if self.scroll_steps_confirmed > 0 {
                    InputDispatch::Dispatched
                } else {
                    outcome
                };
            }
            _ => {}
        }
    }
}

async fn dispatch_motion(
    sink: &impl Sink,
    path: &pointer::Trajectory,
    mut stop: Pin<&mut impl Future<Output = ()>>,
    deadline: Clock,
    mut before_move: impl FnMut() -> Result<()>,
    mut record: impl FnMut(EventDelivery, bool),
) -> Result<()> {
    // Slow replies skip elapsed waypoints. The exact endpoint is mandatory.
    const TICK: Duration = Duration::from_nanos(16_666_667);
    let start_time = Clock::now();
    let travel_time = path.duration();
    loop {
        let elapsed = start_time.elapsed();
        let tick = (elapsed.as_nanos() / TICK.as_nanos()) as u32 + 1;
        let due = start_time + (TICK * tick).min(travel_time);
        let mut delivery = EventDelivery::default();
        let finished = tokio::select! {
            biased;
            _ = &mut stop => Err(anyhow::Error::new(InputStopped)),
            _ = sleep_until(deadline) => Err(anyhow::anyhow!("Desktop input timed out")),
            result = async {
                if !travel_time.is_zero() {
                    sleep_until(due).await;
                }
                let elapsed = start_time.elapsed();
                let (x, y) = path.point_at(elapsed.min(travel_time));
                before_move()?;
                timeout(EVENT_TIMEOUT, sink.send_tracked(Event::Move(x, y), &mut delivery))
                    .await.context("Timed out moving the pointer")??;
                Ok::<_, anyhow::Error>(elapsed >= travel_time)
            } => result,
        };
        record(delivery, finished.is_ok());
        if finished? {
            return Ok(());
        }
    }
}

pub(crate) async fn dispatch_checked<F: Future<Output = Result<()>>>(
    sink: &impl Sink,
    plan: impl Into<InputPlan>,
    stop: impl Future<Output = ()>,
    on_start: impl FnOnce() -> Result<()>,
    before_event: impl Fn(Event, InputDispatch) -> F,
    progress: &mut DispatchProgress,
) -> Result<()> {
    let InputPlan {
        steps,
        travel,
        drag,
    } = plan.into();
    let mut on_start = Some(on_start);
    // The delivery budget is unchanged. Planned pauses and holds consume their own budget.
    let pacing_time: Duration = steps.iter().map(|step| step.pause + step.hold).sum();
    let travel_time = travel
        .as_ref()
        .map_or(Duration::ZERO, pointer::Trajectory::duration);
    let drag_time = drag
        .as_ref()
        .map_or(Duration::ZERO, |drag| drag.path.duration());
    let deadline = Clock::now() + ACTION_TIMEOUT + pacing_time + travel_time + drag_time;
    tokio::pin!(stop);
    if let Some(path) = travel {
        dispatch_motion(
            sink,
            &path,
            stop.as_mut(),
            deadline,
            || on_start.take().map_or(Ok(()), |start| start()),
            |delivery, acknowledged| progress.record(Event::Move(0.0, 0.0), delivery, acknowledged),
        )
        .await?;
    }
    for InputStep { event, pause, hold } in steps {
        // Preparation can await capture. Poll cancellation afresh afterward so
        // revocation during that capture cannot be followed by activation.
        tokio::select! {
            biased;
            _ = &mut stop => anyhow::bail!(InputStopped),
            _ = sleep_until(deadline) => anyhow::bail!("Desktop input timed out"),
            prepared = async {
                if !pause.is_zero() { sleep(pause).await; }
                before_event(event, progress.activation).await
            } => prepared?,
        }
        let mut attempted = false;
        let mut delivery = EventDelivery::default();
        let mut acknowledged = false;
        let mut result = tokio::select! {
            biased;
            _ = &mut stop => Err(anyhow::Error::new(InputStopped)),
            _ = sleep_until(deadline) => Err(anyhow::anyhow!("Desktop input timed out")),
            result = async {
                if let Some(start) = on_start.take() { start()?; }
                attempted = true;
                timeout(EVENT_TIMEOUT, sink.send_tracked(event, &mut delivery)).await.context("Timed out sending desktop input")??;
                acknowledged = true;
                if !hold.is_zero() { sleep(hold).await; }
                Ok(())
            } => result,
        };
        let held_drag = drag
            .as_ref()
            .filter(|_| event == Event::Button(PointerButton::Left, true));
        if let Some(drag) = held_drag
            && result.is_ok()
        {
            // Keep the press in this cleanup scope until travel and arrival finish.
            result = async {
                dispatch_motion(
                    sink, &drag.path, stop.as_mut(), deadline, || Ok(()),
                    |delivery, acknowledged| {
                        if acknowledged || delivery.submitted {
                            progress.drag_motion = delivery.outcome(acknowledged);
                        }
                    },
                ).await?;
                tokio::select! {
                    biased;
                    _ = &mut stop => anyhow::bail!(InputStopped),
                    _ = sleep_until(deadline) => anyhow::bail!("Desktop input timed out"),
                    result = timeout(EVENT_TIMEOUT, sink.verify_drag_end(drag.end_pixel, drag.pixels)) => {
                        result.context("Timed out verifying drag arrival")??;
                    }
                }
                progress.drag_end_verified = true;
                Ok(())
            }.await;
        }
        // A press may have reached the compositor even if its D-Bus reply failed.
        let release = if attempted && (held_drag.is_none() || delivery.submitted) {
            timeout(EVENT_TIMEOUT, sink.release(event))
                .await
                .context("Timed out releasing desktop input")
                .and_then(|result| result)
        } else {
            Ok(())
        };
        if held_drag.is_some() && delivery.submitted {
            progress.drag_release = delivery.outcome(release.is_ok());
        }
        progress.record(
            event,
            delivery,
            acknowledged && (held_drag.is_some() || release.is_ok()),
        );
        release?;
        result?;
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn pointer_and_keyboard_wire_parameters_reject_unknown_safety_fields() {
    use serde_json::json;
    let point = json!({"session_id":"s", "frame_id":"f", "x":10, "y":10});
    assert!(serde_json::from_value::<ClickRequest>(point.clone()).is_ok());
    let mut verified = point;
    verified["expected_result"] = json!({"control":{"name":"Preview"}});
    assert!(
        serde_json::from_value::<ClickRequest>(verified.clone())
            .unwrap()
            .expected_result
            .is_some()
    );
    verified["expectedResult"] = verified["expected_result"].take();
    assert!(serde_json::from_value::<ClickRequest>(verified).is_err());
    assert!(
        serde_json::from_value::<Text>(
            json!({"session_id":"s","text":"hello","idempotencyKey":"repeat"})
        )
        .is_err()
    );
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    fn example_frame() -> FrameTarget {
        FrameTarget {
            id: "frame-a".into(),
            pixels: (1920, 1080),
            logical: Some((1280, 720)),
            observed_at: Instant::now(),
            png: std::sync::Arc::from([]),
            focus: None,
        }
    }

    #[test]
    fn maps_pixel_centres_to_fractional_logical_coordinates() {
        let frame = example_frame();
        let (x, y) = frame.point("frame-a", 960, 540).unwrap();
        assert!((x - 640.333333).abs() < 0.00001);
        assert!((y - 360.333333).abs() < 0.00001);
        assert!(frame.point("frame-a", 1920, 0).is_err());
        assert!(frame.point("old-frame", 0, 0).is_err());
        assert!(
            FrameTarget {
                observed_at: Instant::now() - FRAME_AGE - Duration::from_secs(1),
                ..frame
            }
            .point("frame-a", 0, 0)
            .is_err()
        );
    }

    #[test]
    fn rejects_malformed_and_conflicting_reference_clicks() {
        use serde_json::json;
        let reference = uuid::Uuid::new_v4().to_string();
        let transition = json!({"from":{"checked":false},"to":{"checked":true}});
        for invalid in [
            json!({"target_ref":reference,"control":{"name":"Work"}}),
            json!({"target_ref":reference,"image_result":{"ordinal":1}}),
            json!({"target_ref":"malformed"}),
            json!({"control":{"name":"Work"},"transition":transition}),
            json!({"target_ref":reference,"transition":transition,"expected_result":{"control":{"name":"New"}}}),
            json!({"target_ref":reference,"transition":{"from":{"checked":true},"to":{"checked":true}}}),
            json!({"target_ref":reference,"transition":{"from":{"focused":true},"to":{"focused":false}}}),
        ] {
            let mut request = invalid;
            request["session_id"] = json!("active");
            let accepted = serde_json::from_value::<AccessibleClick>(request)
                .ok()
                .is_some_and(|click| click.target().is_ok());
            assert!(!accepted);
        }
    }

    #[test]
    fn old_adapters_can_send_a_null_image_selector_with_named_clicks() {
        let request =
            serde_json::json!({"session_id":"test","control":{"name":"OK"},"image_result":null});
        let click: AccessibleClick = serde_json::from_value(request).unwrap();
        assert!(click.target().is_ok());
        assert!(
            serde_json::to_value(click)
                .unwrap()
                .get("image_result")
                .is_none()
        );
    }

    #[test]
    fn scoped_named_clicks_carry_window_evidence_only_on_the_internal_wire() {
        use serde_json::json;

        let schema = serde_json::to_value(schemars::schema_for!(AccessibleClick)).unwrap();
        assert!(schema["properties"].get("window_frame_id").is_none());
        let args = json!({"session_id":"active","control":{"name":"Preview"}});
        let standalone: AccessibleClick = serde_json::from_value(args.clone()).unwrap();
        assert!(
            serde_json::to_value(standalone)
                .unwrap()
                .get("window_frame_id")
                .is_none()
        );
        let token = uuid::Uuid::new_v4().to_string();
        let mut scoped = args;
        scoped["window_frame_id"] = json!(token);
        let scoped: AccessibleClick = serde_json::from_value(scoped).unwrap();
        assert!(matches!(
            scoped.target(),
            Ok(AccessibleClickTarget::Control(_))
        ));
        assert_eq!(
            serde_json::to_value(scoped).unwrap()["window_frame_id"],
            token
        );

        let reference: AccessibleClick = serde_json::from_value(json!({
            "session_id":"active", "target_ref":uuid::Uuid::new_v4().to_string(),
            "window_frame_id":token,
        }))
        .unwrap();
        assert!(reference.target().is_err());
    }

    #[test]
    fn expected_focus_is_optional_wire_evidence_for_supported_actions() {
        use serde_json::json;

        let reference = uuid::Uuid::new_v4().to_string();
        for (kind, args) in [
            ("ClickAccessible", json!({"control":{"name":"Work"}})),
            ("ClickAccessible", json!({"target_ref":reference})),
            ("TypeText", json!({"text":"hello"})),
            ("PressKey", json!({"key":"tab"})),
            ("PressShortcut", json!({"modifiers":["shift"],"key":"tab"})),
        ] {
            let mut args = args;
            args["session_id"] = json!("active");
            let action: Action = serde_json::from_value(json!({(kind):args})).unwrap();
            assert!(action.expected_focus_ref().is_none());
            assert!(action.validate_expected_focus().is_ok());
            assert!(
                serde_json::to_value(action).unwrap()[kind]
                    .get("expected_focus_ref")
                    .is_none()
            );
            args["expected_focus_ref"] = json!(reference);
            let action: Action = serde_json::from_value(json!({(kind):args})).unwrap();
            assert_eq!(action.expected_focus_ref(), Some(reference.as_str()));
            assert!(action.validate_expected_focus().is_ok());
            if let Some(click) = action.accessible_click() {
                assert!(click.target().is_ok());
            }
            assert_eq!(
                serde_json::to_value(action).unwrap()[kind]["expected_focus_ref"],
                reference
            );
            args["expected_focus_ref"] = json!("malformed");
            let action: Action = serde_json::from_value(json!({(kind):args})).unwrap();
            assert!(action.validate_expected_focus().is_err());
        }
    }

    #[test]
    fn expected_focus_cannot_be_combined_with_other_accessible_click_checks() {
        use serde_json::json;

        let reference = uuid::Uuid::new_v4().to_string();
        for args in [
            json!({"target_ref":reference,"transition":{"from":{"checked":false},"to":{"checked":true}}}),
            json!({"control":{"name":"Work"},"expected_result":{"control":{"name":"Preview"}}}),
        ] {
            let mut args = args;
            args["session_id"] = json!("active");
            args["expected_focus_ref"] = json!(reference);
            let action: Action = serde_json::from_value(json!({"ClickAccessible":args})).unwrap();
            assert!(action.validate_expected_focus().is_err());
        }
    }

    #[test]
    fn validates_all_text_before_creating_input_events() {
        let typed = Action::TypeText(Text {
            target_ref: None,
            session_id: "test-session".into(),
            frame_id: None,
            text: "Aé✓\n".into(),
            expected_focus_ref: None,
            idempotency_key: None,
        })
        .steps(None, InputPace::Immediate)
        .unwrap();
        assert_eq!(
            typed.into_iter().map(|step| step.event).collect::<Vec<_>>(),
            [
                Event::Key(65, true),
                Event::Key(233, true),
                Event::Key(0x01002713, true),
                Event::Key(0xff0d, true)
            ]
        );
        assert!(
            Action::TypeText(Text {
                target_ref: None,
                session_id: "test-session".into(),
                frame_id: None,
                text: "A\tB".into(),
                expected_focus_ref: None,
                idempotency_key: None,
            })
            .steps(None, InputPace::Immediate)
            .is_err()
        );
        assert!(
            Action::TypeText(Text {
                target_ref: None,
                session_id: "test-session".into(),
                frame_id: None,
                text: "a".repeat(257),
                expected_focus_ref: None,
                idempotency_key: None,
            })
            .steps(None, InputPace::Immediate)
            .is_err()
        );
    }

    struct FakeSink {
        events: Mutex<Vec<Event>>,
        stop: std::sync::atomic::AtomicBool,
        pause_on_press: bool,
    }

    impl Sink for FakeSink {
        async fn send(&self, event: Event) -> Result<()> {
            self.events.lock().unwrap().push(event);
            if let Event::Key(_, true) = event {
                self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
                if self.pause_on_press {
                    std::future::pending::<()>().await;
                }
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn stop_releases_held_key_and_cancels_following_input() {
        let sink = FakeSink {
            events: Mutex::new(Vec::new()),
            stop: false.into(),
            pause_on_press: true,
        };
        let result = dispatch(
            &sink,
            vec![Event::Key(65, true).into(), Event::Key(66, true).into()],
            async {
                loop {
                    if sink.stop.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    tokio::task::yield_now().await;
                }
            },
            || Ok(()),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(
            *sink.events.lock().unwrap(),
            [Event::Key(65, true), Event::Key(65, false)]
        );
    }

    #[derive(Default)]
    struct RecordingSink(Mutex<Vec<(tokio::time::Instant, Event)>>);

    impl Sink for RecordingSink {
        async fn send(&self, event: Event) -> Result<()> {
            self.0
                .lock()
                .unwrap()
                .push((tokio::time::Instant::now(), event));
            Ok(())
        }
    }

    fn typing_steps(text: &str, pace: InputPace) -> Vec<InputStep> {
        Action::TypeText(Text {
            target_ref: None,
            session_id: "test-session".into(),
            frame_id: None,
            text: text.into(),
            expected_focus_ref: None,
            idempotency_key: None,
        })
        .plan(None, pace, &mut TimingRng::seeded(71))
        .unwrap()
        .steps
    }

    #[tokio::test(start_paused = true)]
    async fn input_pace_preserves_text_and_varies_gaps_and_holds() {
        for pace in [
            InputPace::Immediate,
            InputPace::Natural,
            InputPace::NaturalFast,
            InputPace::Slow,
        ] {
            let steps = typing_steps("ab é!\n✓", pace);
            let intervals: Vec<_> = steps.iter().map(|step| (step.pause, step.hold)).collect();
            let sink = RecordingSink::default();
            dispatch(&sink, steps, std::future::pending(), || Ok(()))
                .await
                .unwrap();
            let recorded = sink.0.lock().unwrap();
            let keys = [
                'a' as i32, 'b' as i32, ' ' as i32, 233, '!' as i32, 0xff0d, 0x01002713,
            ];
            assert_eq!(recorded.len(), 2 * keys.len());
            for (index, pair) in recorded.as_chunks::<2>().0.iter().enumerate() {
                assert_eq!(pair[0].1, Event::Key(keys[index], true));
                assert_eq!(pair[1].1, Event::Key(keys[index], false));
                assert_eq!(pair[1].0 - pair[0].0, intervals[index].1);
                if index > 0 {
                    assert_eq!(pair[0].0 - recorded[2 * index - 1].0, intervals[index].0);
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stop_during_hold_or_inter_character_pause_sends_no_next_key() {
        let first_hold = typing_steps("ab", InputPace::Natural)[0].hold;
        for stop_at in [
            Duration::from_millis(10),
            first_hold + Duration::from_millis(5),
        ] {
            let start = tokio::time::Instant::now();
            let sink = RecordingSink::default();
            let error = dispatch(
                &sink,
                typing_steps("ab", InputPace::Natural),
                sleep(stop_at),
                || Ok(()),
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains("Control session ended"));
            let recorded = sink.0.lock().unwrap();
            assert_eq!(
                *recorded,
                [
                    (start, Event::Key('a' as i32, true)),
                    (
                        start + stop_at.min(first_hold),
                        Event::Key('a' as i32, false)
                    ),
                ]
            );
            assert_eq!(start.elapsed(), stop_at);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn maximum_length_slow_typing_finishes_past_the_immediate_deadline() {
        let start = tokio::time::Instant::now();
        let sink = RecordingSink::default();
        dispatch(
            &sink,
            typing_steps(&"!".repeat(256), InputPace::Slow),
            std::future::pending(),
            || Ok(()),
        )
        .await
        .unwrap();
        assert!(start.elapsed() > ACTION_TIMEOUT);
        assert_eq!(sink.0.lock().unwrap().len(), 512);
    }

    #[tokio::test]
    async fn click_moves_then_presses_and_releases_once() {
        let sink = FakeSink {
            events: Mutex::new(Vec::new()),
            stop: false.into(),
            pause_on_press: false,
        };
        let frame = example_frame();
        let point = Point {
            verification_region: None,
            session_id: "test-session".into(),
            frame_id: frame.id.clone(),
            x: 10,
            y: 20,
        };
        let events = Action::Click(point)
            .steps(Some(&frame), InputPace::Slow)
            .unwrap();
        let (x, y) = frame.point(&frame.id, 10, 20).unwrap();
        dispatch(&sink, events, std::future::pending(), || Ok(()))
            .await
            .unwrap();
        assert_eq!(
            *sink.events.lock().unwrap(),
            [
                Event::Move(x, y),
                Event::Button(PointerButton::Left, true),
                Event::Button(PointerButton::Left, false)
            ]
        );
    }

    #[tokio::test]
    async fn standalone_move_consumes_the_frame_without_activating_the_target() {
        let sink = RecordingSink::default();
        let frame = example_frame();
        let mut rng = TimingRng::seeded(1);
        let plan = Action::MovePointer(Point {
            verification_region: None,
            session_id: "test-session".into(),
            frame_id: frame.id.clone(),
            x: 10,
            y: 20,
        })
        .plan(Some(&frame), InputPace::Slow, &mut rng)
        .unwrap();
        let plan = plan.with_pointer_origin(
            frame.pixels,
            frame.logical,
            Some((10, 20)),
            InputPace::Slow,
            &mut rng,
        );
        let (x, y) = frame.point(&frame.id, 10, 20).unwrap();
        let mut started = false;
        dispatch(&sink, plan, std::future::pending(), || {
            started = true;
            Ok(())
        })
        .await
        .unwrap();
        assert!(started);
        let events = sink.0.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].1, Event::Move(x, y));
    }
}
