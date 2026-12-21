//! Own the Linux sharing grant and the resources attached to it.
//! Adapter code translates client calls. Requests enforce lease boundaries.
//! Frame delivery and execution each own their evidence and completion rules.

mod accessibility;
mod adapter;
mod bridge;
pub(crate) mod diagnostics;
mod displays;
mod execution;
pub(crate) mod focus_context;
mod frames;
pub(crate) mod key_holds;
mod keyboard;
mod keyboard_requests;
mod login;
mod model;
#[cfg(test)]
mod observation_tests;
pub(crate) mod overview;
pub(crate) mod perception;
mod requests;
mod semantic;
mod stability;
mod status;
mod ui;
pub(crate) mod window_tools;
pub(crate) mod workflow;

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context as _, Result, bail, ensure};
use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::{
    net::UnixStream,
    sync::{Semaphore, watch},
};

use crate::{
    input::{AccessibleClickTarget, Action, FrameTarget, InputPace, InputPlan, ReferenceUse},
    observation::{AccessibleControl, ControlQuery, ControlState},
    verification::click::{InputDispatch, Verification},
    wayland::{CaptureInfo, FrameGeometry, Sharing},
    x11,
};
#[cfg(test)]
use adapter::screenshot_on_wire;
use adapter::scrub_monitor_status;
pub(crate) use adapter::{
    call, panel_status, panel_status_with_accessibility, preview_without_model,
};
#[cfg(test)]
pub(crate) use bridge::tests::check_x11_input_replies;
pub(crate) use bridge::{Request, call_input, is_request_too_large};
pub(crate) use keyboard::watch as watch_keyboard;
pub(crate) use ui::run;

const MISSING_PROVIDER_GUIDANCE: &str =
    "Accessibility is unavailable in this window. Use pixels or recheck after focus changes.";
const NAMED_CONTROL_GUIDANCE: &str = "Use an exact name or inspect_window reference for click_accessible. Resolve ambiguity before input.";
pub(crate) const FALLBACK_GUIDANCE: &str = "Use current pixels for visual targets and verified references for controls. Reobserve after a change.";

// Executing the procfs reference keeps helpers on the running panel's build even
// when a package upgrade has unlinked the file named by std::env::current_exe.
fn helper_command() -> tokio::process::Command {
    tokio::process::Command::new("/proc/self/exe")
}

use accessibility::{MatchedControl, Readiness};
use execution::InputRequest;
use keyboard_requests::{KeyboardRequests, Reservation};
use model::{Model, Preferences, VisionModel};

fn is_cinnamon() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| {
        desktop.split(':').any(|name| {
            name.eq_ignore_ascii_case("Cinnamon") || name.eq_ignore_ascii_case("X-Cinnamon")
        })
    })
}

struct Controller {
    state: Mutex<State>,
    generation: watch::Sender<u64>,
    model: Mutex<ModelSetup>,
    model_revision: watch::Sender<u64>,
    control_revision: watch::Sender<u64>,
    desktop_slot: Semaphore,
    key_hold_active: watch::Sender<bool>,
    screenshot_delivery_slots: Semaphore,
    click_preview_slot: Arc<Semaphore>,
    pointer_comparison_slot: Arc<Semaphore>,
    vision_budget: crate::natural::VisionBudget,
}

struct State {
    session_id: String,
    generation: u64,
    phase: Phase,
    notice: String,
    last_screenshot: Option<FrameTarget>,
    keyboard_observation: Option<KeyboardObservation>,
    last_delivered_screenshot_at: Option<std::time::Instant>,
    input_revision: u64,
    local_active: bool,
    held: bool,
    last_activity: std::time::Instant,
    needs_observation: bool,
    input_pace: InputPace,
    references: semantic::References,
    shell_references: semantic::References<accessibility::ShellRef>,
    keyboard_requests: KeyboardRequests,
    key_hold_requests: HashSet<String>,
}

struct KeyboardObservation {
    token: String,
    session_id: String,
    input_revision: u64,
    observed_at: std::time::Instant,
    focus: crate::input::KeyboardFocus,
    focused_ref: Option<String>,
}

struct ObservationStamp {
    generation: u64,
    session_id: String,
    input_revision: u64,
}

impl ObservationStamp {
    fn is_current(&self, state: &State) -> bool {
        state.generation == self.generation
            && state.session_id == self.session_id
            && state.input_revision == self.input_revision
    }
}

impl State {
    fn live(&self) -> Option<&Session> {
        match &self.phase {
            Phase::Live(session) => Some(session.as_ref()),
            Phase::Starting | Phase::Disconnected => None,
        }
    }

    fn observation(&self) -> ObservationStamp {
        ObservationStamp {
            generation: self.generation,
            session_id: self.session_id.clone(),
            input_revision: self.input_revision,
        }
    }

    fn invalidate_observations(&mut self) {
        self.last_screenshot = None;
        self.last_delivered_screenshot_at = None;
        self.keyboard_observation = None;
        self.references.clear();
        self.shell_references.clear();
    }

    fn current_keyboard_observation(&self, token: &str) -> Option<&KeyboardObservation> {
        self.keyboard_observation.as_ref().filter(|observation| {
            observation.token == token
                && observation.session_id == self.session_id
                && observation.input_revision == self.input_revision
                && observation.observed_at.elapsed() <= crate::input::FRAME_AGE
        })
    }

    fn remember_keyboard_focus(
        &mut self,
        focus: crate::input::KeyboardFocus,
        observed_at: std::time::Instant,
        focused_ref: Option<String>,
    ) -> String {
        let token = uuid::Uuid::new_v4().to_string();
        self.keyboard_observation = Some(KeyboardObservation {
            token: token.clone(),
            session_id: self.session_id.clone(),
            input_revision: self.input_revision,
            observed_at,
            focus,
            focused_ref,
        });
        token
    }

    fn can_enable_desktop_accessibility(&self) -> bool {
        self.local_active
            || !matches!(&self.phase, Phase::Live(session) if session.control_enabled())
    }

    fn keyboard_scope(&self) -> &'static str {
        self.live()
            .map_or(Access::ViewOnly, Session::access)
            .keyboard_scope()
    }
}

enum Phase {
    Disconnected,
    Starting,
    Live(Arc<Session>),
}

enum Session {
    #[cfg(test)]
    ViewOnlyFixture,
    Wayland(Arc<Sharing>),
    X11(Arc<x11::Sharing>),
}

pub(crate) enum FramePurpose {
    VisualObservation,
    InputScreenshot,
}

// Only native grants determine the scope shown in the tray, panel and MCP.
// Pausing input changes availability but does not narrow the grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    ViewOnly,
    Pointer,
    SharedDisplay,
    AnyFocusedWindow,
}

impl Access {
    fn keyboard_scope(self) -> &'static str {
        match self {
            Self::ViewOnly | Self::Pointer => "unavailable",
            Self::SharedDisplay => "shared_display",
            Self::AnyFocusedWindow => "focused_window_any_display",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::ViewOnly => "View only",
            Self::Pointer => "Pointer control",
            Self::SharedDisplay => "Keyboard and pointer control",
            Self::AnyFocusedWindow => "Pointer control and keyboard on any display",
        }
    }
}

impl Session {
    fn access(&self) -> Access {
        match self {
            Self::Wayland(grant) if grant.control_enabled() => {
                if grant.keyboard_enabled() {
                    Access::AnyFocusedWindow
                } else {
                    Access::Pointer
                }
            }
            Self::X11(grant) if grant.control_enabled() => Access::SharedDisplay,
            _ => Access::ViewOnly,
        }
    }

    fn supports_named_control_input(&self) -> bool {
        matches!(self, Self::X11(_)) && self.control_enabled()
    }

    fn control_enabled(&self) -> bool {
        self.access() != Access::ViewOnly
    }

    async fn frame(&self, purpose: FramePurpose) -> Result<(CaptureInfo, Vec<u8>)> {
        match self {
            Self::Wayland(sharing) => sharing.frame().await,
            Self::X11(sharing) => sharing.frame(purpose).await,
            #[cfg(test)]
            Self::ViewOnlyFixture => bail!("Status fixture has no capture source"),
        }
        .context("Could not capture the shared display. Check desktop_status and request a fresh screenshot.")
    }
}

enum ModelState {
    Disabled,
    Unavailable(String),
    Preparing(String),
    Ready,
}

struct ModelSetup {
    generation: u64,
    state: ModelState,
    runtime: Option<Model>,
    active: Option<crate::ollama::Ollama>,
    preferences: Preferences,
    preference_updates: Option<watch::Sender<(u64, Preferences)>>,
    persistence_error: Option<String>,
}

#[derive(Clone)]
struct Lease {
    session_id: String,
    generation: u64,
    current: watch::Receiver<u64>,
}

struct PointerTargetChanged {
    recovery: PointerRecovery,
    after_motion: bool,
}

struct PointerRecovery {
    info: CaptureInfo,
    png: Vec<u8>,
    control_revision: u64,
    input_revision: u64,
}

impl std::fmt::Debug for PointerTargetChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::fmt::Display for PointerTargetChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.after_motion {
            f.write_str(
                "Target area changed before activation. No button press or scroll was sent.",
            )
        } else {
            f.write_str("Target area changed. No pointer input was sent.")
        }
    }
}

impl std::error::Error for PointerTargetChanged {}

#[derive(Debug)]
struct ClickResultCheckFailed(String);

impl std::fmt::Display for ClickResultCheckFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ClickResultCheckFailed {}

#[derive(Debug)]
struct AccessibleTargetFailure {
    status: &'static str,
    reason: String,
    candidates: Vec<serde_json::Value>,
}

impl AccessibleTargetFailure {
    fn new(status: &'static str, reason: impl Into<String>) -> Self {
        Self {
            status,
            reason: reason.into(),
            candidates: Vec::new(),
        }
    }

    fn unavailable(reason: impl Into<String>) -> Self {
        Self::new("unavailable", reason)
    }

    fn click_result(&self) -> CallToolResult {
        let mut data = json!({
            "status": self.status,
            "source": "accessibility",
            "reason": self.reason,
            "screenshot_fallback": matches!(self.status, "unavailable" | "not_found"),
            "next_action": match self.status {
                "disabled" => "Stop and report that the control is disabled.",
                "unfocused" => "Activate the intended field to give it focus before typing.",
                "unavailable" if self.reason == accessibility::ICON_GEOMETRY_GUIDANCE => accessibility::ICON_GEOMETRY_GUIDANCE,
                "not_found" => "Inspect the current window or use screenshot for visual evidence. Confirm target identity before input.",
                "unavailable" => "Use verified desktop or app references for other targets. Use pixels for this target if accessibility cannot resolve it and the image can help.",
                "session_changed" => "Check desktop_status and acquire evidence in the current share.",
                "ineligible" => "Choose a control that supports the requested action.",
                "stale_ref" => "Repeat the inspection that supplied the reference: inspect_desktop for a panel or taskbar item, inspect_window for an app control. Identify the intended target again.",
                _ => "Inspect the focused window again and identify the intended control.",
            },
            "observe_before_retry": false,
        });
        if !self.candidates.is_empty() {
            data["candidates"] = json!(self.candidates);
            data["next_action"] = json!(
                "Choose an enabled candidate only if its group and control identify the intended target. Pass its ref as target_ref to click_accessible. If still ambiguous, inspect the window or ask the user."
            );
        }
        CallToolResult::structured_error(data)
    }
}

impl std::fmt::Display for AccessibleTargetFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for AccessibleTargetFailure {}

/// Only the same process and top-level window have an observed before/after baseline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EvidenceWindow {
    pid: u32,
    xid: u32,
}

impl From<&x11::AccessibilityScope> for EvidenceWindow {
    fn from(scope: &x11::AccessibilityScope) -> Self {
        Self {
            pid: scope.pid,
            xid: scope.xid,
        }
    }
}

struct ControlObservation {
    window: EvidenceWindow,
    controls: Vec<AccessibleControl>,
}

struct AccessibleTarget {
    scope: x11::AccessibilityScope,
    matched: MatchedControl,
    checked: Option<bool>,
    focused: Option<bool>,
}

impl AccessibleTarget {
    fn same_target(&self, other: &Self) -> bool {
        self.scope == other.scope && self.matched.same_target(&other.matched)
    }

    fn bounds(&self) -> crate::verification::Region {
        self.matched.control.bounds
    }

    fn dimensions(&self) -> (i32, i32) {
        (self.scope.monitor.width, self.scope.monitor.height)
    }
}

impl Lease {
    async fn input_stopped(&mut self, client: &mut (impl AsyncRead + Unpin)) {
        tokio::select! {
            biased;
            _ = self.revoked() => (),
            _ = client.read_u8() => (),
        }
    }

    async fn deliver_observation(
        &mut self,
        socket: &mut UnixStream,
        work: impl Future<Output = Result<CallToolResult>>,
    ) -> Result<bool> {
        self.deliver_observation_until(socket, work, std::future::pending())
            .await
    }

    async fn deliver_observation_until(
        &mut self,
        socket: &mut UnixStream,
        work: impl Future<Output = Result<CallToolResult>>,
        stop_delivery: impl Future<Output = ()>,
    ) -> Result<bool> {
        tokio::pin!(stop_delivery);
        let response = tokio::select! {
            biased;
            _ = self.input_stopped(socket) => return Ok(false),
            _ = &mut stop_delivery => return Ok(false),
            result = work => result.unwrap_or_else(|error| tool_error(error.to_string())),
        };
        // Cancellation and revocation can also interrupt a partially written response.
        let (mut reader, mut writer) = socket.split();
        tokio::select! {
            biased;
            _ = self.input_stopped(&mut reader) => Ok(false),
            _ = stop_delivery => Ok(false),
            written = bridge::write(&mut writer, &response) => written.map(|()| true),
        }
    }

    async fn revoked(&mut self) {
        let _ = self
            .current
            .wait_for(|current| *current != self.generation)
            .await;
    }
}

impl Controller {
    fn new() -> Self {
        Self {
            state: Mutex::new(State {
                session_id: String::new(),
                generation: 0,
                phase: Phase::Disconnected,
                notice: "Sharing is off".into(),
                last_screenshot: None,
                keyboard_observation: None,
                last_delivered_screenshot_at: None,
                input_revision: 0,
                local_active: false,
                held: false,
                last_activity: std::time::Instant::now(),
                needs_observation: false,
                input_pace: InputPace::default(),
                references: semantic::References::default(),
                shell_references: semantic::References::default(),
                keyboard_requests: KeyboardRequests::default(),
                key_hold_requests: HashSet::new(),
            }),
            generation: watch::channel(0).0,
            model: Mutex::new(ModelSetup {
                generation: 0,
                state: ModelState::Disabled,
                runtime: None,
                active: None,
                preferences: Preferences::default(),
                preference_updates: None,
                persistence_error: None,
            }),
            model_revision: watch::channel(0).0,
            control_revision: watch::channel(0).0,
            desktop_slot: Semaphore::new(1),
            key_hold_active: watch::channel(false).0,
            // Bound buffered image responses while permitting a second client
            // to obtain a screenshot when the first client stalls.
            screenshot_delivery_slots: Semaphore::new(2),
            click_preview_slot: Arc::new(Semaphore::new(1)),
            pointer_comparison_slot: Arc::new(Semaphore::new(1)),
            vision_budget: crate::natural::VisionBudget::default(),
        }
    }

    fn begin(&self, input_pace: InputPace) -> Option<Lease> {
        let mut state = self.state.lock().unwrap();
        if !matches!(state.phase, Phase::Disconnected) {
            return None;
        }
        state.generation += 1;
        self.generation.send_replace(state.generation);
        state.session_id = uuid::Uuid::new_v4().to_string();
        state.phase = Phase::Starting;
        state.local_active = false;
        state.held = false;
        state.needs_observation = false;
        state.input_pace = input_pace;
        state.invalidate_observations();
        state.notice = "Preparing to share".into();
        Some(Lease {
            session_id: state.session_id.clone(),
            generation: state.generation,
            current: self.generation.subscribe(),
        })
    }

    fn revoke(&self, expected: Option<u64>, reason: impl Into<String>) {
        let mut state = self.state.lock().unwrap();
        if expected.is_some_and(|value| value != state.generation) {
            return;
        }
        state.generation += 1;
        state.phase = Phase::Disconnected;
        state.needs_observation = false;
        state.local_active = false;
        state.held = false;
        state.invalidate_observations();
        state.notice = reason.into();
        state.keyboard_requests.clear();
        state.key_hold_requests.clear();
        self.generation.send_replace(state.generation);
    }

    fn activity(&self, generation: u64, signal: &str) {
        let mut state = self.state.lock().unwrap();
        if state.generation != generation
            || matches!(&state.phase, Phase::Live(s) if !s.control_enabled())
        {
            return;
        }
        let active = signal != "idle";
        state.held = signal == "held";
        state.last_activity = std::time::Instant::now();
        if active {
            state.input_revision += 1;
        }
        if active != state.local_active {
            state.local_active = active;
            state.invalidate_observations();
            state.needs_observation = true;
            // All input tools already require this opaque token, including keyboard
            // tools. Rotate it so a delayed pre-takeover request cannot run later.
            state.session_id = uuid::Uuid::new_v4().to_string();
            self.control_revision.send_modify(|revision| *revision += 1);
        }
    }

    async fn share(
        self: Arc<Self>,
        mut lease: Lease,
        control: bool,
        selection: displays::Selection,
        x11: bool,
        seat_keyboard: bool,
    ) {
        if x11 {
            self.share_x11(lease, selection, control).await;
            return;
        }
        let generation = lease.generation;
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let monitor = login::monitor(ready_tx);
        tokio::pin!(monitor);
        let helper = async {
            tokio::time::timeout(std::time::Duration::from_secs(5), ready_rx)
                .await
                .context("Timed out monitoring the active login session")?
                .context("Unable to monitor the active, unlocked login session")?;
            keyboard::start(control).await
        };
        let (mut child, mut signals) = tokio::select! {
            biased;
            _ = lease.revoked() => return,
            result = &mut monitor => {
                self.revoke(Some(generation), login_monitor_reason(result)); return;
            }
            helper = helper => match helper {
                Ok(helper) => helper,
                Err(error) => { self.revoke(Some(generation), format!("{error:#}")); return; }
            },
        };

        // Watch both lock and physical stop throughout the approval dialog.
        // Keep the activity state observed during approval for the live grant.
        if control {
            self.activity(generation, "active");
        }
        let physical = self.watch_physical(generation, &mut signals);
        tokio::pin!(physical);
        let start = async {
            if control {
                Sharing::start_control_until(std::future::pending(), seat_keyboard).await
            } else {
                Sharing::start_until(std::future::pending()).await
            }
        };
        let sharing = tokio::select! {
            biased;
            _ = lease.revoked() => return,
            result = &mut monitor => {
                self.revoke(Some(generation), login_monitor_reason(result)); return;
            }
            reason = &mut physical => { self.revoke(Some(generation), reason); return; }
            result = start => match result {
                Ok(sharing) => Arc::new(sharing),
                Err(error) => { self.revoke(Some(generation), format!("{error:#}")); return; }
            }
        };
        if let Err(error) = selection.verify(sharing.monitor_position(), sharing.monitor_size()) {
            self.revoke(Some(generation), error.to_string());
            let _ = sharing.close().await;
            return;
        }
        let portal_closed = sharing.closed();
        tokio::pin!(portal_closed);
        // A close received after Start but before publication is already queued.
        let ended = tokio::select! {
            biased;
            _ = lease.revoked() => Some("Sharing stopped".to_owned()),
            result = &mut monitor => Some(login_monitor_reason(result)),
            _ = &mut portal_closed => Some("Sharing ended at the desktop portal".to_owned()),
            reason = &mut physical => Some(reason.to_owned()),
            _ = std::future::ready(()) => None,
        };
        if let Some(reason) = ended {
            self.revoke(Some(generation), reason);
            let _ = sharing.close().await;
            return;
        }
        self.publish_sharing(
            generation,
            Session::Wayland(sharing.clone()),
            selection.name(),
        );
        let reason = tokio::select! {
            biased;
            _ = lease.revoked() => None,
            result = &mut monitor => Some(login_monitor_reason(result)),
            _ = &mut portal_closed => Some("Sharing ended at the desktop portal".into()),
            reason = &mut physical => Some(reason.into()),
        };
        if let Some(reason) = reason {
            self.revoke(Some(generation), reason);
        }
        let _ = child.kill().await;
        // Give revoked input a chance to release a held key before closing the grant.
        let _cleanup = self.desktop_slot.acquire().await;
        let _ = sharing.close().await;
    }

    fn publish_sharing(&self, generation: u64, session: Session, name: &str) {
        let mut state = self.state.lock().unwrap();
        if state.generation != generation {
            return;
        }
        let control = session.control_enabled();
        if matches!(&session, Session::X11(_)) {
            state.local_active = control;
            state.last_activity = std::time::Instant::now();
        }
        state.needs_observation = control;
        let access = session.access().label();
        state.phase = Phase::Live(Arc::new(session));
        state.notice = format!("Sharing {name} · {access}");
        drop(state);

        if let Ok((model, mut model_changed)) = self.local_model() {
            let mut sharing_changed = self.generation.subscribe();
            tokio::spawn(async move {
                tokio::select! {
                    biased;
                    _ = sharing_changed.wait_for(|current| *current != generation) => (),
                    _ = model_changed.changed() => (),
                    result = async {
                        let _trace = diagnostics::Span::begin("ollama sharing preload");
                        model.preload().await
                    } => {
                        if let Err(error) = result {
                            eprintln!("Could not preload the local vision model: {error}");
                        }
                    }
                }
            });
        }
    }

    async fn watch_physical(
        &self,
        generation: u64,
        signals: &mut keyboard::Signals,
    ) -> &'static str {
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(3), signals.next_line()).await
            {
                Ok(Ok(Some(signal))) if matches!(signal.as_str(), "active" | "held" | "idle") => {
                    self.activity(generation, &signal)
                }
                Ok(Ok(Some(signal))) if signal == "stop" => return "Sharing stopped by Ctrl+Escape",
                Ok(Ok(Some(signal))) if signal == "alive" => (),
                _ => return "Sharing ended because physical input monitoring stopped",
            }
        }
    }

    async fn share_x11(&self, mut lease: Lease, selection: displays::Selection, control: bool) {
        let generation = lease.generation;
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let monitor = login::monitor_x11(ready_tx);
        tokio::pin!(monitor);
        let start = async {
            tokio::time::timeout(std::time::Duration::from_secs(5), ready_rx)
                .await
                .context("Timed out monitoring the active login session")?
                .context("Unable to monitor the active, unlocked login session")?;
            let sharing = x11::Sharing::open(selection.x11_monitor()?, control).await?;
            Ok::<_, anyhow::Error>(Arc::new(sharing))
        };
        let sharing = tokio::select! {
            biased;
            _ = lease.revoked() => return,
            result = &mut monitor => {
                self.revoke(Some(generation), login_monitor_reason(result));
                return;
            }
            result = start => match result {
                Ok(sharing) => sharing,
                Err(error) => {
                    self.revoke(Some(generation), format!("{error:#}"));
                    return;
                }
            },
        };
        self.publish_sharing(generation, Session::X11(sharing.clone()), selection.name());
        let reason = tokio::select! {
            biased;
            _ = lease.revoked() => None,
            result = &mut monitor => Some(login_monitor_reason(result)),
            result = sharing.watch_input(|signal| self.activity(generation, signal)) => {
                Some(result.map_or_else(|error| format!("X11 input monitoring ended: {error:#}"), str::to_owned))
            },
        };
        if let Some(reason) = reason {
            self.revoke(Some(generation), reason);
        }
        if sharing.control_enabled() {
            // Holding the connection lets an interrupted action release its input.
            let _cleanup = self.desktop_slot.acquire().await;
        }
    }

    fn observe(&self) -> Option<(Arc<Session>, Lease)> {
        let state = self.state.lock().unwrap();
        let Phase::Live(session) = &state.phase else {
            return None;
        };
        Some((
            session.clone(),
            Lease {
                session_id: state.session_id.clone(),
                generation: state.generation,
                current: self.generation.subscribe(),
            },
        ))
    }

    async fn find_control(
        &self,
        session: &Session,
        session_id: &str,
        query: ControlQuery,
    ) -> CallToolResult {
        use crate::observation::accessibility_unavailable;
        if let Err(message) = query.validate() {
            return tool_error(message);
        }
        let Session::X11(sharing) = session else {
            return accessibility_unavailable(
                "Control lookup is unavailable in this session. Use screenshot.",
            );
        };
        let Ok(_permit) = self.desktop_slot.try_acquire() else {
            return accessibility_unavailable("Another desktop operation is in progress.");
        };
        let input_revision = self.state.lock().unwrap().input_revision;
        let started = std::time::Instant::now();
        let controls = match Self::lookup_accessible_controls(sharing, &query).await {
            Ok(observation) => observation.controls,
            Err(reason) => return accessibility_unavailable(&reason),
        };
        let state = self.state.lock().unwrap();
        if state.session_id != session_id || state.input_revision != input_revision {
            return accessibility_unavailable("The desktop changed during the lookup.");
        }
        drop(state);
        CallToolResult::structured(json!({
            "status": match controls.len() {
                0 => "not_found",
                1 => "matched",
                _ => "ambiguous",
            },
            "source": "accessibility",
            "session_id": session_id,
            "controls": controls,
            "coverage": {"scope":"focused_shared_window"},
            "timing_ms": {"lookup": started.elapsed().as_millis()},
        }))
    }

    async fn lookup_accessible_controls(
        sharing: &x11::Sharing,
        query: &ControlQuery,
    ) -> Result<ControlObservation, String> {
        Self::lookup_accessible_matches(sharing, query, false)
            .await
            .map(|(scope, controls)| ControlObservation {
                window: (&scope).into(),
                controls: controls
                    .into_iter()
                    .map(|matched| matched.control)
                    .collect(),
            })
            .map_err(|failure| failure.reason)
    }

    async fn lookup_accessible_matches(
        sharing: &x11::Sharing,
        query: &ControlQuery,
        for_click: bool,
    ) -> Result<(x11::AccessibilityScope, Vec<MatchedControl>), AccessibleTargetFailure> {
        let lookup = async {
            let scope = sharing.accessibility_scope().await.map_err(|_| {
                AccessibleTargetFailure::unavailable(
                    "Unable to verify the focused window on the shared display.",
                )
            })?;
            let controls = accessibility::lookup(&scope, query, for_click)
                .await
                .map_err(AccessibleTargetFailure::unavailable)?;
            let bounds: Vec<_> = controls
                .iter()
                .map(|matched| matched.control.bounds)
                .collect();
            sharing
                .recheck_accessibility_scope(&scope, &bounds)
                .await
                .map_err(|_| {
                    AccessibleTargetFailure::unavailable(
                        "The focused window or control position could not be verified.",
                    )
                })?;
            Ok((scope, controls))
        };
        tokio::time::timeout(Duration::from_millis(1500), lookup)
            .await
            .map_err(|_| AccessibleTargetFailure::unavailable("Accessibility lookup timed out."))?
    }

    async fn lookup_accessible_target(
        &self,
        sharing: &x11::Sharing,
        session_id: &str,
        target: AccessibleClickTarget,
        pointer_arrived: bool,
        offer_candidates: bool,
    ) -> Result<AccessibleTarget, AccessibleTargetFailure> {
        let query = match target {
            AccessibleClickTarget::Reference(token, usage) => {
                return self
                    .resolve_reference(sharing, session_id, &token, usage, pointer_arrived)
                    .await;
            }
            AccessibleClickTarget::Control(query) => query,
        };
        let (scope, mut controls) = Self::lookup_accessible_matches(sharing, &query, true).await?;
        let matched = match controls.len() {
            0 => {
                return Err(AccessibleTargetFailure::new(
                    "not_found",
                    "No verified visible control matched that exact name and role in the focused shared window.",
                ));
            }
            1 => controls.remove(0),
            _ => {
                let mut failure = AccessibleTargetFailure::new(
                    "ambiguous",
                    "More than one visible control matches the request.",
                );
                if offer_candidates
                    && let Some(nodes) =
                        accessibility::ambiguity_candidates(sharing, &scope, &controls).await
                {
                    let mut state = self.state.lock().unwrap();
                    if state.session_id == session_id
                        && !state.local_active
                        && matches!(&state.phase, Phase::Live(session) if session.control_enabled())
                    {
                        failure.candidates = state
                            .references
                            .register_nodes(nodes, std::time::Instant::now());
                    }
                }
                return Err(failure);
            }
        };
        if matched.control.state == ControlState::Disabled {
            return Err(AccessibleTargetFailure::new(
                "disabled",
                "The target is disabled.",
            ));
        }
        if matched.control.state != ControlState::Enabled {
            return Err(AccessibleTargetFailure::unavailable(
                "The target is disabled or its enabled state could not be verified.",
            ));
        }
        if pointer_arrived {
            sharing
                .recheck_accessibility_pointer(&scope)
                .await
                .map_err(|_| {
                    AccessibleTargetFailure::unavailable(
                        "The pointer does not reach the target window.",
                    )
                })?;
        }
        Ok(AccessibleTarget {
            scope,
            matched,
            checked: None,
            focused: None,
        })
    }

    async fn run_input_request<F>(
        &self,
        action: Action,
        lease: Lease,
        dispatch: impl FnOnce(Action, Lease) -> F,
    ) -> CallToolResult
    where
        F: Future<Output = CallToolResult>,
    {
        let generation = lease.generation;
        let report = InputReport::for_action(&action);
        if let Action::TypeText(text) = &action
            && let Some(token) = text.target_ref.as_deref()
            && (text.frame_id.is_some() || !crate::input::valid_reference(token))
        {
            return report.error(
                false,
                "Supply one valid target_ref or a screenshot frame for typing.",
            );
        }
        let reservation = {
            let mut state = self.state.lock().unwrap();
            if state.generation != generation {
                return report.error(false, "Control session ended");
            }
            let session = action.check_session(&state.session_id);
            let reservation = state.keyboard_requests.reserve(&action, session.is_ok());
            if let (Reservation::Untracked, Err(error)) = (&reservation, session) {
                return report.error(false, error.to_string());
            }
            reservation
        };
        let key = match reservation {
            Reservation::Untracked => return dispatch(action, lease).await,
            Reservation::Reply(response) => return report.complete(response, true),
            Reservation::New(key) => key,
        };
        let response = dispatch(action, lease).await;
        let mut state = self.state.lock().unwrap();
        if state.generation == generation {
            state.keyboard_requests.complete(&key, &response);
        }
        response
    }

    fn consume_pointer_frame(&self, expected_generation: u64, revision: u64) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        ensure!(
            state.generation == expected_generation
                && !state.local_active
                && *self.control_revision.borrow() == revision,
            "Control session ended or local activity interrupted input"
        );
        state.last_screenshot = None;
        state.input_revision += 1;
        Ok(())
    }

    fn reset_model(&self, state: ModelState) -> u64 {
        let mut model = self.model.lock().unwrap();
        self.reset_model_settings(&mut model, state);
        model.generation
    }

    fn reset_model_settings(&self, model: &mut ModelSetup, state: ModelState) {
        model.generation += 1;
        if matches!(state, ModelState::Disabled) {
            model.active = None;
            model.runtime = None;
            self.bump_model_revision();
        }
        model.state = state;
    }

    fn bump_model_revision(&self) {
        self.model_revision.send_modify(|revision| *revision += 1);
    }

    fn local_model(&self) -> Result<(crate::ollama::Ollama, watch::Receiver<u64>)> {
        let setup = self.model.lock().unwrap();
        if let Some(active) = &setup.active {
            return Ok((active.clone(), self.model_revision.subscribe()));
        }
        if matches!(setup.state, ModelState::Disabled) {
            bail!("Local descriptions are off. Enable them in the panel or request a screenshot.");
        }
        bail!("Set up local descriptions in the panel, or request a screenshot.");
    }

    fn update_model(&self, generation: u64, state: ModelState) {
        let mut model = self.model.lock().unwrap();
        if model.generation == generation {
            model.state = state;
        }
    }

    async fn prepare_model(
        self: &Arc<Self>,
        generation: u64,
        model: VisionModel,
        download: bool,
    ) -> Result<()> {
        let existing = self.model.lock().unwrap().runtime.clone();
        let running = match existing {
            Some(runtime) => runtime,
            None => {
                let _trace = diagnostics::Span::begin("ollama startup");
                let runtime = Model::start(model).await?;
                let mut setup = self.model.lock().unwrap();
                ensure!(setup.generation == generation, "Model settings changed");
                setup.runtime = Some(runtime.clone());
                let mut stopped = runtime.child.stopped.clone();
                let controller = Arc::downgrade(self);
                let owner = Arc::downgrade(&runtime.child);
                tokio::spawn(async move {
                    let message = stopped
                        .wait_for(Option::is_some)
                        .await
                        .ok()
                        .and_then(|message| message.clone())
                        .unwrap_or_else(|| {
                            "Local Ollama stopped. Select setup to restart it.".into()
                        });
                    if let Some(controller) = controller.upgrade() {
                        controller.model_runtime_stopped(&owner, message);
                    }
                });
                runtime
            }
        };
        let candidate = running.for_model(model);
        candidate.check_private_listener().await?;
        if !model::installed(running.port, model).await? {
            if !download {
                self.update_model(
                    generation,
                    ModelState::Unavailable(format!(
                        "Download {} to enable this model.",
                        model.label()
                    )),
                );
                return Ok(());
            }
            model::pull(running.port, model, |stage| {
                self.update_model(generation, ModelState::Preparing(stage));
            })
            .await?;
        }
        self.update_model(
            generation,
            ModelState::Preparing("Loading vision model".into()),
        );
        Self::preload_model(&candidate).await?;
        let mut setup = self.model.lock().unwrap();
        ensure!(setup.generation == generation, "Model settings changed");
        setup.preferences.model = model;
        setup.queue_preferences(true);
        setup.active = Some(candidate);
        setup.state = ModelState::Ready;
        self.bump_model_revision();
        Ok(())
    }

    async fn preload_model(candidate: &crate::ollama::Ollama) -> Result<()> {
        candidate.check_private_listener().await?;
        candidate
            .preload()
            .await
            .context("Could not load the local vision model")?;
        candidate.check_private_listener().await?;
        Ok(())
    }

    fn model_runtime_stopped(&self, owner: &std::sync::Weak<model::OwnedRuntime>, message: String) {
        let mut setup = self.model.lock().unwrap();
        if setup
            .runtime
            .as_ref()
            .is_some_and(|running| owner.ptr_eq(&Arc::downgrade(&running.child)))
        {
            setup.generation += 1;
            setup.active = None;
            setup.runtime = None;
            setup.state = ModelState::Unavailable(message);
            self.bump_model_revision();
        }
    }

    fn disable_descriptions(&self) {
        let mut setup = self.model.lock().unwrap();
        self.reset_model_settings(&mut setup, ModelState::Disabled);
        setup.queue_preferences(false);
    }
}

async fn check_click_result_absent(
    lookup: impl Future<Output = Result<ControlObservation, String>>,
    expected_window: Option<EvidenceWindow>,
) -> Result<EvidenceWindow> {
    let observation = lookup.await.map_err(|reason| {
        ClickResultCheckFailed(format!(
            "Could not check the expected result before clicking: {reason}"
        ))
    })?;
    ensure!(
        expected_window.is_none_or(|id| id == observation.window),
        ClickResultCheckFailed("The focused window changed before the click.".into())
    );
    ensure!(
        observation.controls.is_empty(),
        ClickResultCheckFailed("The expected control is already visible before clicking.".into())
    );
    Ok(observation.window)
}

async fn observe_click_result<H>(
    query: ControlQuery,
    wait: Duration,
    window: EvidenceWindow,
    lookup: impl Fn(ControlQuery) -> H,
) -> Verification<AccessibleControl>
where
    H: Future<Output = Result<ControlObservation, String>>,
{
    let sent_at = tokio::time::Instant::now();
    let mut unavailable = None;
    let observed =
        tokio::time::timeout(wait, async {
            loop {
                match lookup(query.clone()).await {
                    Ok(observation) if observation.window != window => return Err(
                        "The focused window changed. The result has no baseline in this window."
                            .to_owned(),
                    ),
                    Ok(mut observation) if observation.controls.len() == 1 => {
                        return Ok(observation.controls.remove(0));
                    }
                    Ok(_) => unavailable = None,
                    Err(reason) => unavailable = Some(reason),
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
    match observed {
        Ok(Err(reason)) => Verification::Unavailable { reason },
        Ok(Ok(control)) => Verification::Verified {
            source: "accessibility",
            control,
            after_click_ms: sent_at.elapsed().as_millis(),
        },
        Err(_) => match unavailable {
            Some(reason) => Verification::Unavailable { reason },
            None => Verification::TimedOut,
        },
    }
}

fn click_result(
    response: CallToolResult,
    input_dispatch: InputDispatch,
    verification: Option<Verification<AccessibleControl>>,
    accessible: bool,
) -> CallToolResult {
    let mut data = response.structured_content.unwrap_or_else(|| json!({}));
    if matches!(input_dispatch, InputDispatch::Unknown)
        || (matches!(input_dispatch, InputDispatch::Dispatched)
            && verification
                .as_ref()
                .is_some_and(|result| !matches!(result, Verification::Verified { .. })))
    {
        data["observe_before_retry"] = json!(true);
        data["next_action"] = json!("Observe the outcome before considering further input.");
    }
    data["input_dispatch"] = json!(input_dispatch);
    if let Some(verification) = verification {
        data["verification"] = json!(verification);
    }
    if accessible {
        data["source"] = json!("accessibility");
    }
    if response.is_error == Some(true) {
        CallToolResult::structured_error(data)
    } else {
        CallToolResult::structured(data)
    }
}

#[derive(Clone, Copy)]
struct InputReport {
    pointer: bool,
    activation: bool,
    drag: bool,
    verify: bool,
    accessible: bool,
    count_field: Option<&'static str>,
}

impl InputReport {
    fn for_action(action: &Action) -> Self {
        Self {
            pointer: action.uses_pointer(),
            activation: action.uses_pointer() && !matches!(action, Action::MovePointer(_)),
            drag: matches!(action, Action::Drag(_)),
            verify: action.expected_result().is_some()
                || action.expected_focus_ref().is_some()
                || action
                    .accessible_click()
                    .is_some_and(|c| c.transition.is_some()),
            accessible: action.accessible_click().is_some(),
            count_field: match action {
                Action::Scroll(_) => Some("scroll_steps_confirmed"),
                Action::PressKey(_) | Action::PressShortcut(_) | Action::TypeText(_) => {
                    Some("key_events_confirmed")
                }
                _ => None,
            },
        }
    }

    fn error(self, submitted: bool, message: impl Into<String>) -> CallToolResult {
        let response = input_error(submitted, message);
        self.complete(response, submitted)
    }

    // Older panels and transport errors may supply only an overall outcome.
    // Preserve native evidence and distinguish an unreported count from zero.
    fn complete(self, mut response: CallToolResult, submitted: bool) -> CallToolResult {
        if !response
            .structured_content
            .as_ref()
            .is_some_and(|v| v.is_object())
        {
            let reason = response
                .content
                .iter()
                .find_map(|block| block.as_text())
                .map_or("The panel did not report an input outcome.", |text| {
                    text.text.as_str()
                });
            response = input_error(submitted, reason);
        }
        let data = response
            .structured_content
            .as_mut()
            .unwrap()
            .as_object_mut()
            .unwrap();
        let status = data.get("status").and_then(|v| v.as_str());
        let rejected = !submitted || status == Some("rejected_before_dispatch");
        let sent = status == Some("sent");
        let not_activated = status == Some("not_activated");
        if self.pointer {
            let motion = if rejected {
                "not_dispatched"
            } else if sent && !self.activation {
                "dispatched"
            } else {
                "unknown"
            };
            // A successful click can skip motion when its target is already under the pointer.
            data.entry("pointer_motion")
                .or_insert_with(|| json!(motion));
        }
        if self.activation {
            let scrolled = data
                .get("scroll_steps_confirmed")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                > 0;
            let activation = if sent || scrolled {
                "dispatched"
            } else if rejected || not_activated {
                "not_dispatched"
            } else {
                "unknown"
            };
            data.entry("input_dispatch")
                .or_insert_with(|| json!(activation));
        }
        if let Some(field) = self.count_field {
            data.entry(field).or_insert_with(|| {
                if rejected || not_activated {
                    json!(0)
                } else {
                    serde_json::Value::Null
                }
            });
            data.entry("input_event_outcome_unknown")
                .or_insert_with(|| json!(!sent && !rejected && !not_activated));
        }
        if self.drag {
            let before_press = rejected || not_activated;
            let dispatch = if before_press {
                InputDispatch::NotDispatched
            } else {
                InputDispatch::Unknown
            };
            data.entry("drag_motion").or_insert_with(|| json!(dispatch));
            data.entry("drag_release")
                .or_insert_with(|| json!(dispatch));
            data.entry("drag_end_verified")
                .or_insert_with(|| json!(before_press.then_some(false)));
        }
        if self.verify {
            let verification = if rejected || not_activated {
                Verification::<AccessibleControl>::NotAttempted
            } else {
                Verification::Unknown
            };
            data.entry("verification")
                .or_insert_with(|| json!(verification));
        }
        if self.accessible {
            data.entry("source")
                .or_insert_with(|| json!("accessibility"));
        }
        if (!sent && data.get("pointer_motion").is_some_and(|v| v == "unknown"))
            || data.get("input_dispatch").is_some_and(|v| v == "unknown")
            || (self.drag
                && (data["drag_motion"] == "unknown" || data["drag_release"] == "unknown"))
            || (self.verify && data["verification"]["status"] == "unknown")
        {
            data.insert("observe_before_retry".into(), json!(true));
        }
        // The MCP text and structured blocks describe the same input result.
        response
            .content
            .retain(|block| data.contains_key("recovery_frame") && block.as_image().is_some());
        response.content.insert(
            0,
            ContentBlock::text(response.structured_content.as_ref().unwrap().to_string()),
        );
        response
    }
}

pub(crate) fn input_error(started: bool, error: impl Into<String>) -> CallToolResult {
    let mut message = error.into();
    if started {
        message.push_str(" Observe the application before retrying.");
    }
    CallToolResult::structured_error(json!({
        "status": if started { "outcome_unknown" } else { "rejected_before_dispatch" },
        "message": message,
        "observe_before_retry": started,
    }))
}

fn tool_error(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message)])
}

fn login_monitor_reason(result: Result<()>) -> String {
    result
        .err()
        .map_or_else(|| "Login monitor ended".into(), |error| error.to_string())
}

#[cfg(test)]
mod tests;
