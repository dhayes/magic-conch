mod accessibility;
mod bridge;
pub(crate) mod diagnostics;
mod displays;
pub(crate) mod focus_context;
pub(crate) mod key_holds;
mod keyboard;
mod keyboard_requests;
mod login;
mod model;
#[cfg(test)]
mod observation_tests;
pub(crate) mod overview;
pub(crate) mod perception;
mod semantic;
mod stability;
mod ui;
pub(crate) mod window_tools;
pub(crate) mod workflow;

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context as _, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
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
pub(crate) use bridge::tests::check_x11_input_replies;
pub(crate) use bridge::{Request, call_input, is_request_too_large};
pub(crate) use keyboard::watch as watch_keyboard;
pub(crate) use ui::run;

const MISSING_PROVIDER_GUIDANCE: &str = "Accessibility is unavailable in this focused app. Use inspect_desktop for windows and panel controls when supported. For a target inside this app that needs pixels, use the current valid screenshot or capture one. Recheck accessibility after focus or provider readiness changes.";
pub(crate) const NAMED_CONTROL_GUIDANCE: &str = "Use click_accessible or a desktop_steps click for a known control. For unfamiliar or duplicate controls use inspect_window and its references. For windows and panel items use inspect_desktop. Screenshot fallback applies to targets you cannot resolve semantically. Reuse an existing valid frame for a visible pixel target, or capture one if you need current pixels.";
pub(crate) const FALLBACK_GUIDANCE: &str = "Use pixels while the target needs visual evidence. For the next accessible target, reuse a valid reference or exact label. Inspect an unfamiliar window with inspect_window. If its provider is unavailable, try inspection again when focus or readiness changes. Group the next known actions with desktop_steps when supported. Include a wait step and known follow-up actions when a gesture opens an identified window or dialog.";

// Executing the procfs reference keeps helpers on the running panel's build even
// when a package upgrade has unlinked the file named by std::env::current_exe.
fn helper_command() -> tokio::process::Command {
    tokio::process::Command::new("/proc/self/exe")
}

use accessibility::{MatchedControl, Readiness};
use keyboard_requests::{KeyboardRequests, Reservation};
use model::{Model, Preferences, VisionModel};

fn is_cinnamon() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| {
        desktop.split(':').any(|name| {
            name.eq_ignore_ascii_case("Cinnamon") || name.eq_ignore_ascii_case("X-Cinnamon")
        })
    })
}

pub(crate) async fn panel_status() -> CallToolResult {
    bridge::status().await
}

pub(crate) async fn panel_status_with_accessibility() -> CallToolResult {
    bridge::status_with_accessibility().await
}

pub(crate) async fn preview_without_model(
    session_id: &str,
    resolution: &crate::natural::Resolution,
) -> CallToolResult {
    let response = panel_status().await;
    if response.is_error == Some(true) {
        return response;
    }
    let Some(status) = response.structured_content else {
        return tool_error("Start sharing in the panel.");
    };
    if status["status"] != "sharing" {
        return tool_error("Start sharing in the panel.");
    }
    if status["session_id"].as_str() != Some(session_id) {
        return tool_error("The instruction belongs to a different sharing session");
    }
    let scope = status["keyboard_scope"]
        .as_str()
        .filter(|scope| matches!(*scope, "shared_display" | "focused_window_any_display"))
        .unwrap_or("unavailable");
    crate::natural::preview_result(resolution, None, Some(session_id), scope)
}

fn scrub_monitor_status(result: &mut CallToolResult) {
    // Older panels included implementation details in status.
    if let Some(fields) = &mut result.structured_content {
        let mut changed = fields.as_object_mut().is_some_and(|object| {
            object
                .remove("supports_accessibility_image_results")
                .is_some()
        });
        if let Some(protocol) = fields
            .as_object_mut()
            .and_then(|object| object.remove("window_protocol_v1"))
        {
            for (capability, method) in [
                ("supports_window_inspection", "inspect"),
                ("supports_reference_click", "reference_click"),
                ("supports_targeted_typing", "targeted_typing"),
            ] {
                fields[capability] = json!(protocol[method] == true);
            }
            if let Some(supported) = protocol["desktop"].as_bool() {
                fields["supports_desktop_inspection"] = json!(supported);
                if supported {
                    fields["desktop_inspection_guidance"] = json!(overview::DISCOVERY_GUIDANCE);
                }
            }
            if fields["supports_window_inspection"] == true
                && fields["accessibility_readiness"]["status"] == "provider_registered"
            {
                fields["window_inspection_guidance"] = json!(
                    "For an unfamiliar window, call inspect_window({}) first. Choose a control from its returned role, name and group. Use a query or within_ref to narrow the results."
                );
            }
            changed = true;
        }
        if fields["source"].is_string() && fields["source"] != "monitor" {
            fields["source"] = json!("monitor");
            changed = true;
        }
        if fields["description_available"] == true && fields["supports_verified_model"] != true {
            fields["description_available"] = json!(false);
            changed = true;
        }
        if changed {
            result.content = vec![ContentBlock::text(fields.to_string())];
        }
    }
}

pub(crate) async fn call(request: Request) -> Result<CallToolResult> {
    let status = matches!(request, Request::Status | Request::WaitForControl);
    let screenshot = matches!(request, Request::Screenshot);
    let mut result = if request.uses_model() {
        let request = Request::VerifiedModel(Box::new(request));
        bridge::request_size_check(&request)?;
        let status = panel_status().await;
        let fields = status.structured_content.as_ref();
        match fields.and_then(|fields| fields["status"].as_str()) {
            Some("unavailable") => return Ok(status),
            Some("sharing") => {}
            _ => return Ok(tool_error("Start sharing in the panel.")),
        }
        if !fields.is_some_and(|fields| fields["supports_verified_model"] == true) {
            return Ok(tool_error(
                "Restart the sharing panel before sending images to the local model.",
            ));
        }
        bridge::call(request).await?
    } else {
        bridge::call(request).await?
    };
    if status {
        scrub_monitor_status(&mut result);
    }
    if screenshot && result.is_error != Some(true) {
        result = screenshot_on_wire(result)?;
    }
    Ok(result)
}

fn screenshot_on_wire(mut result: CallToolResult) -> Result<CallToolResult> {
    for block in &mut result.content {
        if let Some(text) = block.as_text() {
            let mut metadata: serde_json::Value = serde_json::from_str(&text.text)?;
            let fields = metadata
                .as_object_mut()
                .context("Invalid screenshot metadata")?;
            fields.remove("portal_stream_id");
            fields.remove("pipewire_node_id");
            fields.insert("source".into(), json!("monitor"));
            *block = ContentBlock::text(metadata.to_string());
        }
    }

    // A legacy panel may return an unbounded PNG. Count the actual JSON
    // response without allocating another copy of its encoded image.
    let mut budget = ResponseBudget(16 * 1024 * 1024 - 32 * 1024);
    match serde_json::to_writer(&mut budget, &result) {
        Ok(()) => Ok(result),
        Err(error) if error.io_error_kind() == Some(std::io::ErrorKind::FileTooLarge) => {
            Ok(crate::oversized_screenshot())
        }
        Err(error) => Err(error.into()),
    }
}

struct ResponseBudget(usize);

impl std::io::Write for ResponseBudget {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(data.len())
            .ok_or(std::io::ErrorKind::FileTooLarge)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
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

struct ReadinessObservation {
    generation: u64,
    session_id: String,
    input_revision: u64,
}

impl ReadinessObservation {
    fn is_current(&self, state: &State) -> bool {
        state.generation == self.generation
            && state.session_id == self.session_id
            && state.input_revision == self.input_revision
    }
}

impl State {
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
        match &self.phase {
            Phase::Live(session) => match session.as_ref() {
                Session::Wayland(sharing) if sharing.keyboard_enabled() => {
                    "focused_window_any_display"
                }
                Session::X11(sharing) if sharing.control_enabled() => "shared_display",
                _ => "unavailable",
            },
            _ => "unavailable",
        }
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

impl Session {
    fn supports_named_control_input(&self) -> bool {
        matches!(self, Self::X11(sharing) if sharing.control_enabled())
    }

    fn control_enabled(&self) -> bool {
        match self {
            Self::Wayland(sharing) => sharing.control_enabled(),
            Self::X11(sharing) => sharing.control_enabled(),
            #[cfg(test)]
            Self::ViewOnlyFixture => false,
        }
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
                "not_found" => "Use inspect_window to discover the control when the layout is unfamiliar. If you already have a valid frame showing the missing target, use move_and_click. Take a screenshot only when current pixels can resolve it. Skip alternate spellings of the same item.",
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
        state.last_screenshot = None;
        state.last_delivered_screenshot_at = None;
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
        state.last_screenshot = None;
        state.notice = reason.into();
        state.references.clear();
        state.shell_references.clear();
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
            state.references.clear();
            state.shell_references.clear();
            state.last_screenshot = None;
            state.needs_observation = true;
            // All input tools already require this opaque token, including keyboard
            // tools. Rotate it so a delayed pre-takeover request cannot run later.
            state.session_id = uuid::Uuid::new_v4().to_string();
            self.control_revision.send_modify(|revision| *revision += 1);
        }
    }

    fn status(&self) -> CallToolResult {
        self.status_with_readiness(None)
    }

    fn add_control_status(&self, state: &State, data: &mut serde_json::Value) {
        data["control_state"] = json!(match &state.phase {
            Phase::Live(s) if !s.control_enabled() => "view_only",
            Phase::Live(_) if state.local_active => "user_active",
            Phase::Live(_) => "agent_ready",
            _ => "stopped",
        });
        data["control_revision"] = json!(*self.control_revision.borrow());
        data["fresh_observation_required"] = json!(state.needs_observation);
    }

    fn add_input_control_guidance(&self, session_id: &str, data: &mut serde_json::Value) {
        let state = self.state.lock().unwrap();
        self.add_control_status(&state, data);
        let next_action = match data["control_state"].as_str() {
            Some("user_active") if data["observe_before_retry"] == true => {
                "Call wait_for_control. After handoff, use the returned session ID and observe the result of the last action before sending more input."
            }
            Some("user_active") => {
                "Call wait_for_control. After handoff, use the returned session ID and get one fresh observation for the intended action."
            }
            Some("agent_ready")
                if state.session_id != session_id
                    && (data["status"] == "rejected_before_dispatch"
                        || data["input_dispatch"] == "not_dispatched") =>
            {
                "Call wait_for_control for the current session ID, then get one fresh observation for the intended action."
            }
            Some("stopped") => "Wait for a new locally approved sharing session.",
            _ => return,
        };
        data["next_action"] = json!(next_action);
        data["screenshot_fallback"] = json!(false);
    }

    fn status_with_readiness(
        &self,
        observed: Option<(ReadinessObservation, Readiness)>,
    ) -> CallToolResult {
        let (descriptions_enabled, model_available, emulate_human_navigation) = {
            let model = self.model.lock().unwrap();
            (
                !matches!(model.state, ModelState::Disabled),
                model.active.is_some(),
                model.preferences.emulate_human_navigation,
            )
        };
        let state = self.state.lock().unwrap();
        let live = matches!(state.phase, Phase::Live(_));
        let status = match &state.phase {
            Phase::Disconnected => "disconnected",
            Phase::Starting => "starting",
            Phase::Live(_) => "sharing",
        };
        let keyboard_frame_required = match &state.phase {
            Phase::Live(session) => Some(matches!(session.as_ref(), Session::X11(_))),
            _ => None,
        };
        let control_granted =
            matches!(&state.phase, Phase::Live(session) if session.control_enabled());
        let supports_accessibility_controls = matches!(&state.phase, Phase::Live(session) if matches!(session.as_ref(), Session::X11(_)));
        let readiness = if supports_accessibility_controls {
            observed
                .filter(|(observation, _)| observation.is_current(&state))
                .map_or(Readiness::Unknown, |(_, readiness)| readiness)
        } else {
            Readiness::Unsupported
        };
        let mut data = json!({
            "status": status,
            "capture_available": live,
            "source": live.then_some("monitor"),
            "session_id": live.then_some(&state.session_id),
            "keyboard_frame_required": keyboard_frame_required,
            "keyboard_scope": state.keyboard_scope(),
            "control_enabled": !state.local_active && control_granted,
            "local_descriptions_enabled": descriptions_enabled,
            "description_available": live && model_available,
            "supports_input_v2": true,
            "supports_pointer_recovery": true,
            "supports_right_click": control_granted,
            "supports_continuous_click": control_granted,
            "supports_drag": control_granted,
            "supports_keyboard_replay": true,
            "supports_expected_focus": supports_accessibility_controls && control_granted,
            "supports_keyboard_shortcuts": state.keyboard_scope() != "unavailable",
            "supports_workflow_v1": supports_accessibility_controls && control_granted,
            "supports_workflow_control_wait": supports_accessibility_controls && control_granted,
            "supports_workflow_switch_wait": supports_accessibility_controls && control_granted,
            "supports_document_inspection": supports_accessibility_controls,
            "supports_status_match": supports_accessibility_controls,
            "supports_screen_text_location": live && perception::screen_text_available(),
            "supports_control_suggestions": supports_accessibility_controls,
            "laya_configured": supports_accessibility_controls && perception::laya_available(),
            "supports_key_holds": matches!(&state.phase, Phase::Live(session)
                if matches!(session.as_ref(), Session::X11(sharing) if sharing.control_enabled())),
            "supports_verified_model": true,
            "supports_focused_description": true,
            "supports_visual_location": true,
            "window_protocol_v1": {
                "inspect": supports_accessibility_controls,
                "desktop": supports_accessibility_controls,
                "reference_click": supports_accessibility_controls && control_granted,
                "targeted_typing": supports_accessibility_controls && control_granted
            },
            "supports_accessibility_controls": supports_accessibility_controls,
            "supports_accessibility_readiness": supports_accessibility_controls,
            "accessibility_readiness": {"status": readiness, "message": readiness.message()},
            "supports_accessible_click": supports_accessibility_controls,
            "supports_click_verification": supports_accessibility_controls,
            "supports_paced_click_verification": supports_accessibility_controls,
        });
        self.add_control_status(&state, &mut data);
        if live {
            data["emulate_human_navigation"] = json!(emulate_human_navigation);
            let guidance = if emulate_human_navigation {
                "Use visible controls and ordinary interactions for this task: click, scroll, drag, use menus and keyboard shortcuts. For a browser copy task, select the text and use Copy. Avoid scripting around an ordinary UI task. Use editing or command tools when the user asks for that work. If the needed interaction is unavailable, explain the blocker."
            } else {
                "Choose an efficient route that follows the user's instructions and current permissions. Honor any method the user requested."
            };
            data["navigation_guidance"] = if supports_accessibility_controls && control_granted {
                json!(format!(
                    "{guidance} Use desktop_steps to keep known actions together, including across verified window changes. Observe again when the next decision needs new evidence."
                ))
            } else {
                json!(guidance)
            };
        }
        if control_granted {
            data["input_pace"] = json!(state.input_pace);
        }
        if matches!(&state.phase, Phase::Live(session) if session.supports_named_control_input()) {
            data["named_control_guidance"] = json!(match readiness {
                Readiness::DesktopDisabled
                | Readiness::AppUnregistered
                | Readiness::WindowUnresolved => MISSING_PROVIDER_GUIDANCE,
                _ => NAMED_CONTROL_GUIDANCE,
            });
        }
        CallToolResult::structured(data)
    }

    async fn observe_accessibility(
        &self,
        exclude_panel: bool,
    ) -> Option<(ReadinessObservation, Readiness)> {
        let (sharing, observation) = {
            let state = self.state.lock().unwrap();
            let Phase::Live(session) = &state.phase else {
                return None;
            };
            let Session::X11(sharing) = session.as_ref() else {
                return None;
            };
            (
                sharing.clone(),
                ReadinessObservation {
                    generation: state.generation,
                    session_id: state.session_id.clone(),
                    input_revision: state.input_revision,
                },
            )
        };
        let readiness = accessibility::focused_readiness(&sharing, exclude_panel).await;
        Some((observation, readiness))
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
        let access = match &session {
            #[cfg(test)]
            Session::ViewOnlyFixture => "view only",
            _ if !control => "view only",
            Session::Wayland(sharing) if !sharing.keyboard_enabled() => "pointer control",
            Session::Wayland(_) => "pointer control and keyboard on any display",
            Session::X11(_) => "keyboard and pointer control",
        };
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

    async fn respond(&self, request: Request, socket: &mut UnixStream) -> Result<()> {
        diagnostics::request(request.trace_label(), self.respond_traced(request, socket)).await
    }

    async fn respond_traced(&self, request: Request, socket: &mut UnixStream) -> Result<()> {
        let recovery_enabled = matches!(&request, Request::InputWithRecovery(_));
        let request = match request {
            Request::KeyHoldsV1(first) => return self.serve_key_holds(first, socket).await,
            Request::InputV2(action) | Request::InputWithRecovery(action) => Request::Input(action),
            Request::VerifiedModel(inner) if inner.uses_model() => *inner,
            Request::VerifiedModel(_) => {
                return bridge::write(socket, &tool_error("Invalid local model request.")).await;
            }
            other => other,
        };

        if matches!(request, Request::WaitForControl) {
            let mut revision = self.control_revision.subscribe();
            let mut session = self.generation.subscribe();
            let deadline = tokio::time::sleep(std::time::Duration::from_secs(60));
            tokio::pin!(deadline);
            loop {
                let status = self.status();
                if status
                    .structured_content
                    .as_ref()
                    .map(|v| &v["control_state"])
                    != Some(&json!("user_active"))
                {
                    // Mark ready replies so the benchmark can distinguish a zero wait
                    // from an uninstrumented panel or an incomplete trace.
                    drop(diagnostics::Span::begin("control already available"));
                    return bridge::write(socket, &status).await;
                }
                let reply = {
                    let _wait = diagnostics::Span::begin("local control handoff wait");
                    tokio::select! {
                        biased;
                        _ = socket.read_u8() => return Ok(()),
                        _ = session.changed() => Some(tool_error("Sharing session ended")),
                        _ = &mut deadline => Some(self.status()),
                        _ = revision.changed() => None,
                    }
                };
                if let Some(reply) = reply {
                    return bridge::write(socket, &reply).await;
                }
            }
        }
        if matches!(request, Request::Status) {
            return bridge::write(socket, &self.status()).await;
        }
        if matches!(request, Request::StatusWithAccessibility) {
            let observed = tokio::select! {
                biased;
                _ = socket.read_u8() => return Ok(()),
                observed = self.observe_accessibility(false) => observed,
            };
            return bridge::write(socket, &self.status_with_readiness(observed)).await;
        }
        if let Request::FocusContext {
            session_id,
            window,
            control,
            report_mismatch,
        } = request
        {
            return self
                .serve_focus_context(
                    socket,
                    &session_id,
                    &window,
                    control.as_ref(),
                    report_mismatch.unwrap_or(false),
                )
                .await;
        }
        let Some((session, mut lease)) = self.observe() else {
            if let Request::Input(action) = &request {
                return bridge::write(
                    socket,
                    &InputReport::for_action(action).error(false, "Start sharing in the panel."),
                )
                .await;
            }
            return bridge::write(socket, &tool_error("Start sharing in the panel.")).await;
        };
        if let Request::Input(action) = request {
            let requested_session = action.session_id().to_owned();
            let visual_input =
                session.supports_named_control_input() && action.pointer_context().is_some();
            let named_click_retry = session.supports_named_control_input()
                && matches!(
                    action,
                    Action::Click(_)
                        | Action::ClickVerified(_)
                        | Action::MoveAndClick(_)
                        | Action::MoveAndClickVerified(_)
                );
            let offer_candidates = action
                .accessible_click()
                .is_some_and(|click| click.control.is_some() && click.window_frame_id.is_none());
            let candidate_lifetime = offer_candidates.then(|| self.control_revision.subscribe());
            let evidence_lifetime = (action.expected_result().is_some()
                || action.expected_focus_ref().is_some()
                || action
                    .accessible_click()
                    .is_some_and(|c| c.transition.is_some()))
            .then(|| (lease.current.clone(), self.control_revision.subscribe()));
            let input_socket = &mut *socket;
            let mut recovery_lease = lease.clone();
            let mut recovery = None;
            let recovery_slot = recovery_enabled.then_some(&mut recovery);
            let response = self
                .run_input_request(action, lease, move |action, lease| async move {
                    match session.as_ref() {
                        #[cfg(test)]
                        Session::ViewOnlyFixture => tool_error("Status fixture has no input grant"),
                        Session::Wayland(sharing) => {
                            self.input_action(
                                action,
                                sharing.input_sink(),
                                |cursor| sharing.frame_geometry(cursor),
                                || sharing.frame(),
                                lease,
                                input_socket,
                                recovery_slot,
                            )
                            .await
                        }
                        Session::X11(sharing) => {
                            let session_id = lease.session_id.clone();
                            self.input_action_observing(
                                action,
                                sharing.input_sink(),
                                |cursor| sharing.frame_geometry(cursor),
                                || sharing.frame(FramePurpose::VisualObservation),
                                lease,
                                input_socket,
                                |query| async move {
                                    Self::lookup_accessible_controls(sharing, &query).await
                                },
                                |target, pointer_arrived| {
                                    self.lookup_accessible_target(
                                        sharing,
                                        &session_id,
                                        target,
                                        pointer_arrived,
                                        offer_candidates && !pointer_arrived,
                                    )
                                },
                                recovery_slot,
                            )
                            .await
                        }
                    }
                })
                .await;
            let mut data = response.structured_content.unwrap_or_else(|| json!({}));
            self.add_input_control_guidance(&requested_session, &mut data);
            if visual_input
                && data["control_state"] == "agent_ready"
                && data["status"] == "sent"
                && data["observe_before_retry"] != true
                && data.get("next_action").is_none()
                && response.is_error != Some(true)
            {
                data["tool_guidance"] = json!(FALLBACK_GUIDANCE);
            }
            if let Some((mut sharing, mut control)) = evidence_lifetime
                && data["verification"]["status"] == "verified"
            {
                let focus_current = data["keyboard_frame_id"].as_str().is_none_or(|token| {
                    let state = self.state.lock().unwrap();
                    state
                        .keyboard_observation
                        .as_ref()
                        .is_some_and(|observation| {
                            observation.token == token
                                && observation.input_revision == state.input_revision
                        })
                });
                if focus_current
                    && !sharing.has_changed().unwrap_or(true)
                    && !control.has_changed().unwrap_or(true)
                {
                    let response = CallToolResult::structured(data);
                    return tokio::select! {
                        biased;
                        _ = sharing.changed() => Ok(()),
                        _ = control.changed() => Ok(()),
                        result = bridge::write(socket, &response) => result,
                    };
                }
                data["verification"] = json!(Verification::<AccessibleControl>::Interrupted);
                if let Some(fields) = data.as_object_mut() {
                    fields.remove("checked");
                    fields.remove("keyboard_frame_id");
                    fields.remove("focused_ref");
                }
                if data["status"] == "already_satisfied" {
                    data["status"] = json!("interrupted");
                }
                data["observe_before_retry"] = json!(true);
                if data.get("next_action").is_none() {
                    data["next_action"] = json!("Observe the current focus before continuing.");
                }
            }
            if let Some(mut control) = candidate_lifetime
                && data.get("candidates").is_some()
            {
                if !control.has_changed().unwrap_or(true)
                    && self.state.lock().unwrap().session_id == requested_session
                {
                    return recovery_lease
                        .deliver_observation_until(
                            socket,
                            std::future::ready(Ok(CallToolResult::structured_error(data))),
                            async {
                                let _ = control.changed().await;
                            },
                        )
                        .await
                        .map(|_| ());
                }
                data.as_object_mut().unwrap().remove("candidates");
                data["next_action"] = json!(
                    "Check desktop_status and inspect the current focused window before choosing a control."
                );
                self.add_input_control_guidance(&requested_session, &mut data);
            }
            if let Some(recovery) = recovery {
                if named_click_retry && data["input_dispatch"] == "not_dispatched" {
                    data["named_control_guidance"] = json!(FALLBACK_GUIDANCE);
                }
                return self
                    .deliver_pointer_recovery(recovery_lease, socket, data, recovery)
                    .await;
            }
            let response = if response.is_error == Some(true) {
                CallToolResult::structured_error(data)
            } else {
                CallToolResult::structured(data)
            };
            return bridge::write(socket, &response).await;
        }

        if let Request::InspectDesktop { session_id } = request {
            if lease.session_id != session_id {
                return bridge::write(
                    socket,
                    &overview::failure(
                        "session_changed",
                        "The display grant changed before inspection.",
                        "Check desktop_status and inspect again.",
                        false,
                    ),
                )
                .await;
            }
            let mut revision = self.control_revision.subscribe();
            return lease
                .deliver_observation_until(
                    socket,
                    async { Ok(self.inspect_desktop(&session, &session_id).await) },
                    async {
                        let _ = revision.changed().await;
                    },
                )
                .await
                .map(|_| ());
        }
        if let Request::InspectWindow {
            session_id,
            request,
            exact,
        } = request
        {
            if lease.session_id != session_id {
                return bridge::write(
                    socket,
                    &crate::observation::inspection_failure(
                        "session_changed",
                        "The display grant changed before inspection.",
                        "Check desktop_status and inspect again.",
                        false,
                    ),
                )
                .await;
            }
            let mut revision = self.control_revision.subscribe();
            return lease
                .deliver_observation_until(
                    socket,
                    async {
                        Ok(self
                            .inspect_window(&session, &session_id, request, exact)
                            .await)
                    },
                    async {
                        let _ = revision.changed().await;
                    },
                )
                .await
                .map(|_| ());
        }
        if let Request::LocateScreenText(request) = request {
            if request.session_id != lease.session_id {
                return bridge::write(
                    socket,
                    &tool_error("The text request belongs to a different sharing session."),
                )
                .await;
            }
            let revision = self.state.lock().unwrap().input_revision;
            let mut control = self.control_revision.subscribe();
            return lease
                .deliver_observation_until(
                    socket,
                    async {
                        let response = self.locate_live_text(&session, request).await?;
                        ensure!(
                            self.state.lock().unwrap().input_revision == revision,
                            "Input changed during text recognition. Search a fresh observation."
                        );
                        Ok(response)
                    },
                    async {
                        let _ = control.changed().await;
                    },
                )
                .await
                .map(|_| ());
        }
        if let Request::SuggestWindowControl(request) = request {
            if request.session_id != lease.session_id {
                return bridge::write(
                    socket,
                    &tool_error("The group belongs to a different sharing session."),
                )
                .await;
            }
            let mut control = self.control_revision.subscribe();
            return lease
                .deliver_observation_until(socket, self.suggest_control(&session, request), async {
                    let _ = control.changed().await;
                })
                .await
                .map(|_| ());
        }
        if matches!(request, Request::Screenshot) {
            return self
                .deliver_screenshot(
                    &mut lease,
                    socket,
                    session.frame(FramePurpose::InputScreenshot),
                )
                .await;
        }
        let session_id = lease.session_id.clone();
        let uses_model = match &request {
            Request::Natural(instruction) => {
                matches!(crate::natural::deterministic_preview(instruction), Ok(None))
            }
            _ => request.uses_model(),
        };
        let model_revision = uses_model.then(|| self.model_revision.subscribe());
        let stop_delivery = async {
            if let Some(mut model_revision) = model_revision {
                let _ = model_revision.changed().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        lease
            .deliver_observation_until(
                socket,
                async {
                    let capture = || session.frame(FramePurpose::VisualObservation);
                    match request {
                        Request::Natural(instruction) => {
                            self.natural_action(instruction, &session_id, capture).await
                        }
                        Request::FocusedDescription(question) => {
                            self.describe_live(
                                capture(),
                                &session_id,
                                Some(crate::observation::VisualRequest::Question(question)),
                            )
                            .await
                        }
                        Request::LocateVisual(target) => {
                            self.describe_live(
                                capture(),
                                &session_id,
                                Some(crate::observation::VisualRequest::Locate(target)),
                            )
                            .await
                        }
                        Request::AccessibilityControl(query) => {
                            Ok(self.find_control(&session, &session_id, query).await)
                        }
                        _ => self.describe_live(capture(), &session_id, None).await,
                    }
                },
                stop_delivery,
            )
            .await?;
        Ok(())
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

    async fn deliver_screenshot(
        &self,
        lease: &mut Lease,
        socket: &mut UnixStream,
        capture: impl Future<Output = Result<(CaptureInfo, Vec<u8>)>>,
    ) -> Result<()> {
        let Ok(_delivery) = self.screenshot_delivery_slots.try_acquire() else {
            return bridge::write(
                socket,
                &tool_error("Too many screenshots awaiting delivery"),
            )
            .await;
        };
        let Ok(permit) = self.desktop_slot.try_acquire() else {
            return bridge::write(
                socket,
                &tool_error("Another desktop operation is in progress"),
            )
            .await;
        };
        let session_id = lease.session_id.clone();
        let (revision, input_revision, supports_named_control_input) = {
            let state = self.state.lock().unwrap();
            (
                *self.control_revision.borrow(),
                state.input_revision,
                matches!(&state.phase, Phase::Live(session) if session.supports_named_control_input()),
            )
        };
        let mut target = None;
        let delivered = lease
            .deliver_observation(socket, async {
                let captured = capture.await;
                drop(permit);
                let (info, png) = captured?;
                let mut metadata = json!({
                    "source": "monitor",
                    "frame_id": info.frame_id,
                    "captured_at_unix_ms": info.captured_at_unix_ms,
                    "logical_size": info.logical_size,
                    "pixel_size": info.pixel_size,
                    "control_revision": revision,
                    "session_id": session_id,
                });
                if supports_named_control_input {
                    metadata["named_control_guidance"] = json!(FALLBACK_GUIDANCE);
                }
                let response = crate::screenshot_result(&png, metadata);
                if response.is_error == Some(true) {
                    return Ok(response);
                }
                target = Some(FrameTarget {
                    id: info.frame_id,
                    pixels: info.pixel_size,
                    logical: info.logical_size,
                    observed_at: info.captured_at,
                    png: Arc::from(png),
                    focus: info.focus,
                });
                Ok(response)
            })
            .await?;
        if delivered && let Some(target) = target {
            self.remember_screenshot(lease, revision, input_revision, target);
        }
        Ok(())
    }

    fn remember_screenshot(
        &self,
        lease: &Lease,
        control_revision: u64,
        input_revision: u64,
        target: FrameTarget,
    ) {
        let mut state = self.state.lock().unwrap();
        if state.generation == lease.generation
            && *self.control_revision.borrow() == control_revision
            && state.input_revision == input_revision
            && !state.local_active
            && state.session_id == lease.session_id
            && state
                .last_delivered_screenshot_at
                .is_none_or(|delivered_at| delivered_at <= target.observed_at)
        {
            state.last_delivered_screenshot_at = Some(target.observed_at);
            state.needs_observation = false;
            // PNG delivery can finish after a later inspection has already
            // returned keyboard evidence to another client.
            if state
                .keyboard_observation
                .as_ref()
                .is_some_and(|observation| observation.observed_at <= target.observed_at)
            {
                state.keyboard_observation = None;
            }
            state.last_screenshot = Some(target);
        }
    }

    async fn deliver_pointer_recovery(
        &self,
        mut lease: Lease,
        socket: &mut UnixStream,
        mut data: serde_json::Value,
        recovery: PointerRecovery,
    ) -> Result<()> {
        let PointerRecovery {
            info,
            png,
            control_revision,
            input_revision,
        } = recovery;
        let mut control = self.control_revision.subscribe();
        let current = {
            let state = self.state.lock().unwrap();
            state.generation == lease.generation
                && state.session_id == lease.session_id
                && !state.local_active
                && state.input_revision == input_revision
                && *control.borrow_and_update() == control_revision
                && state
                    .last_delivered_screenshot_at
                    .is_none_or(|delivered_at| delivered_at <= info.captured_at)
        };
        if current
            && png.len() <= crate::MAX_SCREENSHOT_BYTES
            && let Ok(_delivery) = self.screenshot_delivery_slots.try_acquire()
        {
            data["recovery_frame"] = json!({
                "source": "monitor",
                "session_id": lease.session_id,
                "frame_id": info.frame_id,
                "captured_at_unix_ms": info.captured_at_unix_ms,
                "pixel_size": info.pixel_size,
                "logical_size": info.logical_size,
                "control_revision": control_revision,
                "input_eligible": true,
                "pointer_eligible": true,
                "keyboard_eligible": false,
            });
            data["message"] = json!(format!(
                "{} Inspect the returned image and choose the intended target again before sending input.",
                data["message"].as_str().unwrap_or_default()
            ));
            let mut response = CallToolResult::structured_error(data);
            response
                .content
                .push(ContentBlock::image(STANDARD.encode(&png), "image/png"));
            let delivered = lease
                .deliver_observation_until(socket, std::future::ready(Ok(response)), async {
                    let _ = control.changed().await;
                })
                .await?;
            if delivered {
                self.remember_screenshot(
                    &lease,
                    control_revision,
                    input_revision,
                    FrameTarget {
                        id: info.frame_id,
                        pixels: info.pixel_size,
                        logical: info.logical_size,
                        observed_at: info.captured_at,
                        png: Arc::from(png),
                        focus: None,
                    },
                );
            }
            return Ok(());
        }
        self.add_input_control_guidance(&lease.session_id, &mut data);
        if data.get("next_action").is_none() {
            data["message"] = json!(format!(
                "{} Request a fresh screenshot before retrying.",
                data["message"].as_str().unwrap_or_default()
            ));
        }
        bridge::write(socket, &CallToolResult::structured_error(data)).await
    }

    async fn describe_live(
        &self,
        capture: impl Future<Output = Result<(CaptureInfo, Vec<u8>)>>,
        session_id: &str,
        visual: Option<crate::observation::VisualRequest>,
    ) -> Result<CallToolResult> {
        let (ollama, mut model_changed) = self.local_model()?;
        tokio::select! {
            biased;
            _ = model_changed.changed() => bail!("Local description settings changed. Request a fresh observation."),
            result = self.describe_with_model(capture, session_id, &ollama, visual) => result,
        }
    }

    async fn describe_with_model(
        &self,
        capture: impl Future<Output = Result<(CaptureInfo, Vec<u8>)>>,
        session_id: &str,
        ollama: &crate::ollama::Ollama,
        visual: Option<crate::observation::VisualRequest>,
    ) -> Result<CallToolResult> {
        let vision_permit = self.vision_budget.acquire().map_err(anyhow::Error::msg)?;
        let permit = self
            .desktop_slot
            .try_acquire()
            .context("Another desktop operation is in progress")?;
        // A capture can already contain older pixels while the backend is still encoding it.
        let input_revision = self.state.lock().unwrap().input_revision;
        let capture_started = std::time::Instant::now();
        let (info, png) = capture.await?;
        let capture_ms = capture_started.elapsed().as_millis();
        drop(permit);
        let _trace = diagnostics::Span::begin("model description");
        let native = crate::natural::GroundingFrame::with_permit(png, vision_permit);
        let mut metadata = crate::observation::describe_frame(
            visual,
            ollama,
            &info.frame_id,
            native,
            info.pixel_size,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        if let Some(timing) = metadata.get_mut("timing_ms") {
            timing["capture"] = json!(capture_ms);
        }
        metadata["session_id"] = json!(session_id);
        metadata["captured_at_unix_ms"] = json!(info.captured_at_unix_ms);
        metadata["age_ms"] = json!(info.captured_at.elapsed().as_millis());
        metadata["superseded_by_input"] =
            json!(self.state.lock().unwrap().input_revision != input_revision);
        Ok(CallToolResult::structured(metadata))
    }

    async fn natural_action<F>(
        &self,
        request: crate::natural::Instruction,
        session_id: &str,
        capture: impl Fn() -> F,
    ) -> Result<CallToolResult>
    where
        F: Future<Output = Result<(CaptureInfo, Vec<u8>)>>,
    {
        ensure!(
            request.session_id == session_id,
            "The instruction belongs to a different sharing session"
        );
        if let Some(resolution) =
            crate::natural::deterministic_preview(&request).map_err(anyhow::Error::msg)?
        {
            let state = self.state.lock().unwrap();
            ensure!(
                state.session_id == session_id,
                "The instruction belongs to a different sharing session"
            );
            return Ok(crate::natural::preview_result(
                &resolution,
                None,
                Some(session_id),
                state.keyboard_scope(),
            ));
        }
        let (model, mut model_changed) = self.local_model()?;
        tokio::select! {
            biased;
            _ = model_changed.changed() => bail!("Local description settings changed. Request a fresh observation."),
            result = self.resolve_natural_action(request, session_id, capture, &model) => result,
        }
    }

    async fn resolve_natural_action<F>(
        &self,
        request: crate::natural::Instruction,
        session_id: &str,
        capture: impl Fn() -> F,
        model: &crate::ollama::Ollama,
    ) -> Result<CallToolResult>
    where
        F: Future<Output = Result<(CaptureInfo, Vec<u8>)>>,
    {
        use crate::natural::{self, Resolution};

        let preview = |resolution: &Resolution, frame_id: Option<&str>| {
            natural::preview_result(
                resolution,
                frame_id,
                Some(session_id),
                self.state.lock().unwrap().keyboard_scope(),
            )
        };
        let vision_permit = self.vision_budget.acquire().map_err(anyhow::Error::msg)?;
        if let Some(resolution) = natural::classify_click(model, &request)
            .await
            .map_err(anyhow::Error::msg)?
        {
            return Ok(preview(&resolution, None));
        }
        let preview_permit = self
            .click_preview_slot
            .clone()
            .try_acquire_owned()
            .context("Another click preview is in progress")?;
        let permit = self
            .desktop_slot
            .try_acquire()
            .context("Another desktop operation is in progress")?;
        let input_revision = self.state.lock().unwrap().input_revision;
        let check_input = || {
            ensure!(
                self.state.lock().unwrap().input_revision == input_revision,
                "Input occurred during action resolution. Observe again before retrying."
            );
            Ok::<_, anyhow::Error>(())
        };
        let (info, original) = capture().await?;
        let original = natural::GroundingFrame::with_permit(original, vision_permit)
            .with_click_slot(preview_permit);
        check_input()?;
        drop(permit);
        let size = info.pixel_size;
        let resolution = natural::resolve_click(
            model,
            &request,
            original.clone(),
            size.0,
            size.1,
            natural::OVERVIEW_EDGE,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        check_input()?;
        let Resolution::Click { x, y, .. } = &resolution else {
            return Ok(preview(&resolution, Some(&info.frame_id)));
        };
        let point = (*x, *y);
        let _permit = self
            .desktop_slot
            .try_acquire()
            .context("Another desktop operation is in progress")?;
        check_input()?;
        let (fresh, current) = capture().await?;
        ensure!(
            fresh.pixel_size == size && fresh.logical_size == info.logical_size,
            "Monitor dimensions changed"
        );
        let changed = tokio::task::spawn_blocking(move || {
            stability::compare_context(
                original.bytes(),
                &current,
                size,
                point,
                request.verification_region,
            )
        })
        .await??;
        check_input()?;
        match changed {
            stability::ScreenChange::Target(change) => {
                Ok(change.result(session_id, &fresh.frame_id))
            }
            stability::ScreenChange::BroadContext => Ok(CallToolResult::structured(json!({
                "status": "screen_context_changed",
                "session_id": session_id,
                "frame_id": null,
                "executed": false,
                "message": "The shared screen changed substantially outside the target area during resolution. Request a fresh screenshot before choosing an action."
            }))),
            stability::ScreenChange::Stable => Ok(preview(&resolution, Some(&info.frame_id))),
        }
    }

    async fn input_action<F, G>(
        &self,
        action: Action,
        sink: Result<impl crate::input::Sink>,
        geometry: impl Fn(bool) -> G,
        capture: impl Fn() -> F,
        lease: Lease,
        socket: &mut UnixStream,
        recovery: Option<&mut Option<PointerRecovery>>,
    ) -> CallToolResult
    where
        F: Future<Output = Result<(CaptureInfo, Vec<u8>)>>,
        G: Future<Output = Result<FrameGeometry>>,
    {
        self.input_action_observing(
            action,
            sink,
            geometry,
            capture,
            lease,
            socket,
            |_| {
                std::future::ready(Err(
                    "Click result verification is unavailable. Omit expected_result and observe the outcome.".into()
                ))
            },
            |_, _| {
                std::future::ready(Err(AccessibleTargetFailure::unavailable(
                    "Accessible clicks are unavailable in this session. Use screenshot.",
                )))
            },
            recovery,
        )
        .await
    }

    async fn input_action_observing<F, G, H, A>(
        &self,
        action: Action,
        sink: Result<impl crate::input::Sink>,
        geometry: impl Fn(bool) -> G,
        capture: impl Fn() -> F,
        mut lease: Lease,
        socket: &mut UnixStream,
        lookup: impl Fn(ControlQuery) -> H,
        lookup_target: impl Fn(AccessibleClickTarget, bool) -> A,
        recovery: Option<&mut Option<PointerRecovery>>,
    ) -> CallToolResult
    where
        F: Future<Output = Result<(CaptureInfo, Vec<u8>)>>,
        G: Future<Output = Result<FrameGeometry>>,
        H: Future<Output = Result<ControlObservation, String>>,
        A: Future<Output = Result<AccessibleTarget, AccessibleTargetFailure>>,
    {
        let mut started = false;
        let transition = action.accessible_click().and_then(|click| click.transition);
        let window_frame_id = action
            .accessible_click()
            .and_then(|click| click.window_frame_id.clone());
        let expected_focus = action.expected_focus_ref().map(str::to_owned);
        let verify = action.expected_result().is_some() || expected_focus.is_some();
        let targeted_field = match &action {
            Action::TypeText(text) => text
                .target_ref
                .as_ref()
                .map(|token| AccessibleClickTarget::Reference(token.clone(), ReferenceUse::Type)),
            _ => None,
        };
        let mut already_satisfied = false;
        let accessible = action.accessible_click().is_some();
        let report = InputReport::for_action(&action);
        let keyboard = !report.pointer;
        let scrolling = matches!(&action, Action::Scroll(_));
        let mut progress = crate::input::DispatchProgress::default();
        let mut verification = Verification::NotAttempted;
        let mut next_keyboard_frame = None;
        let result: Result<()> = async {
            action.validate_expected_focus().map_err(anyhow::Error::msg)?;
            let sink = sink?;
            action.check_session(&lease.session_id)?;
            let _permit = self
                .desktop_slot
                .try_acquire()
                .context("Another desktop operation is in progress")?;
            ensure!(!*self.key_hold_active.borrow(), "A key hold is active. Release the held keys before sending other input.");
            let mut control = self.control_revision.subscribe();
            let recheck_pixels_at_activation = matches!(action, Action::Click(_) | Action::ClickVerified(_) | Action::Scroll(_) | Action::Drag(_));
            let keyboard_frame_required = !action.uses_pointer() && targeted_field.is_none() && sink.requires_keyboard_frame();
            let pointer = action.pointer_context();
            let (frame, keyboard_observation, window_observation, input_pace, revision) = {
                let state = self.state.lock().unwrap();
                ensure!(
                    state.generation == lease.generation,
                    "Control session ended"
                );
                ensure!(
                    !state.local_active,
                    "Local user is active. Call wait_for_control."
                );
                let observed_focus = action.keyboard_frame_id()
                    .filter(|_| keyboard_frame_required)
                    .and_then(|token| state.current_keyboard_observation(token))
                    .map(|observation| (
                        observation.focus,
                        observation.observed_at,
                        observation.focused_ref.clone(),
                    ));
                let window_observation = window_frame_id
                    .as_deref()
                    .map(|token| {
                        let observation = state.current_keyboard_observation(token)
                            .context("The window observation is stale. Check the intended focused window again.")?;
                        Ok::<_, anyhow::Error>((observation.focus, observation.observed_at))
                    })
                    .transpose()?;
                ensure!(
                    accessible || targeted_field.is_some() || observed_focus.is_some() || !state.needs_observation,
                    if keyboard_frame_required { "After handoff, inspect the focused window for keyboard evidence or take a fresh screenshot." } else { "Take a fresh screenshot after handoff." }
                );
                action.check_session(&state.session_id)?;
                let frame = if pointer.is_some() || keyboard_frame_required && observed_focus.is_none() {
                    state.last_screenshot.clone()
                } else {
                    None
                };
                (frame, observed_focus, window_observation, state.input_pace, *control.borrow_and_update())
            };
            let mut focus = if let Some((focus, _, _)) = &keyboard_observation {
                Some(*focus)
            } else if keyboard_frame_required {
                let frame = frame.as_ref().context("Inspect the focused window for a keyboard_frame_id or take a fresh screenshot before sending keyboard input")?;
                ensure!(action.keyboard_frame_id() == Some(&frame.id), "Inspect the intended window again for a keyboard_frame_id or use the latest screenshot frame_id");
                frame.ensure_recent()?;
                frame.focus.map(Into::into)
            } else {
                None
            };
            let focused_ref = keyboard_observation.as_ref().and_then(|(_, _, token)| token.as_ref())
                .map(|token| AccessibleClickTarget::Reference(token.clone(), ReferenceUse::InspectState));
            let expected = action.expected_result().map(|expected| {
                let timeout = expected.validate().map_err(anyhow::Error::msg)?;
                Ok::<_, anyhow::Error>((expected.control.clone(), timeout))
            }).transpose()?;
            let selector = action.accessible_click()
                .map(|click| click.target())
                .transpose()
                .map_err(anyhow::Error::msg)?;
            // The adapter leaves its write half open until completion or MCP cancellation.
            let expected_generation = lease.generation;
            let expected_session = lease.session_id.clone();
            let stop = async {
                tokio::select! {
                    biased;
                    _ = lease.input_stopped(socket) => (),
                    _ = control.changed() => (),
                }
            };
            tokio::pin!(stop);
            let accessible_target = if let Some(selector) = &selector {
                Some(tokio::select! {
                    biased;
                    _ = &mut stop => bail!("Control session ended or client disconnected"),
                    result = lookup_target(selector.clone(), false) => result?,
                })
            } else {
                None
            };
            if let Some((window_focus, _)) = window_observation {
                ensure!(
                    accessible_target.as_ref().is_some_and(|target| {
                        window_focus.managed_window == Some(target.scope.xid)
                            && window_focus.leaf == target.scope.focus
                    }),
                    "The focused window no longer matches the observation. Check the intended window again."
                );
            }
            if let (Some(transition), Some(target)) = (transition, &accessible_target)
                && target.satisfies_transition(transition)?
            {
                already_satisfied = true;
                return Ok(());
            }
            if let Some(field) = &targeted_field {
                let initial = tokio::select! {
                    biased;
                    _ = &mut stop => bail!("Control session ended or client disconnected"),
                    result = lookup_target(field.clone(), false) => result?,
                };
                focus = Some(initial.scope.focus.into());
            }
            let focus_target = if let Some(token) = &expected_focus {
                let target = AccessibleClickTarget::Reference(token.clone(), ReferenceUse::InspectState);
                let expected = tokio::select! {
                    biased;
                    _ = &mut stop => bail!("Control session ended or client disconnected"),
                    result = lookup_target(target.clone(), false) => result?,
                };
                let window = EvidenceWindow::from(&expected.scope);
                if !accessible_target.as_ref().is_none_or(|target| {
                    EvidenceWindow::from(&target.scope) == window
                }) || !focus.is_none_or(|focus| {
                    focus.managed_window.is_none_or(|xid| xid == window.xid)
                        && focus.leaf == expected.scope.focus
                }) {
                    bail!(AccessibleTargetFailure::new(
                        "stale_ref",
                        "The expected focus is outside the window receiving input.",
                    ));
                }
                Some((target, window))
            } else {
                None
            };
            let mut rng = crate::input::timing::TimingRng::for_action();
            let mut plan = if let Some(target) = &accessible_target {
                let bounds = target.bounds();
                let point = (
                    bounds.x.checked_add(bounds.width / 2).context("Invalid target position")?,
                    bounds.y.checked_add(bounds.height / 2).context("Invalid target position")?,
                );
                InputPlan::click_at(point, target.dimensions(), input_pace, &mut rng)?
            } else {
                action.plan(frame.as_ref(), input_pace, &mut rng)?
            };
            let drag_endpoints = plan.drag_endpoints();
            tokio::select! {
                biased;
                _ = &mut stop => bail!("Control session ended or client disconnected"),
                result = sink.prepare(&plan, focus) => result?,
            }
            let baseline_window = if let Some((query, _)) = &expected {
                let expected_window = accessible_target.as_ref().map(|target| (&target.scope).into());
                Some(tokio::select! {
                    biased;
                    _ = &mut stop => bail!("Control session ended or client disconnected"),
                    result = check_click_result_absent(lookup(query.clone()), expected_window) => result?,
                })
            } else { None };
            let pointer_baseline = frame.as_ref().zip(pointer).map(|(frame, targets)| {
                Arc::new(stability::PointerBaseline::new(frame.clone(), targets))
            });
            if let Some(baseline) = &pointer_baseline {
                let changed = tokio::select! {
                    biased;
                    _ = &mut stop => bail!("Control session ended or client disconnected"),
                    comparison = self.changed_pointer_frame(baseline, &capture, expected_generation, revision) => comparison?,
                };
                if let Some(recovery) = changed {
                    self.state.lock().unwrap().last_screenshot = None;
                    bail!(PointerTargetChanged { recovery, after_motion: false });
                }
                baseline.frame().ensure_recent()?;
            }
            let pointer_dimensions = match (&frame, pointer, &accessible_target) {
                (_, _, Some(target)) => {
                    let (width, height) = target.dimensions();
                    Some(((u32::try_from(width)?, u32::try_from(height)?), Some((width, height))))
                }
                (Some(frame), Some(_), None) => Some((frame.pixels, frame.logical)),
                _ => None,
            };
            if let Some((pixels, logical)) = pointer_dimensions {
                let geometry = tokio::select! {
                    biased;
                    _ = &mut stop => bail!("Control session ended or client disconnected"),
                    result = geometry(input_pace != InputPace::Immediate) => result.context("Could not verify the display geometry. Check desktop_status before retrying.")?,
                };
                if geometry.pixels != pixels {
                    self.revoke(
                        Some(expected_generation),
                        "Monitor dimensions changed. Start a fresh control session.",
                    );
                    bail!("Monitor dimensions changed. Start a fresh control session.");
                }
                plan = plan.with_pointer_origin(pixels, logical, geometry.cursor, input_pace, &mut rng);
            }
            let mut activation_checked = false;
            if let Err(error) =
                crate::input::dispatch_checked(
                    &sink,
                    plan,
                    &mut stop,
                    || {
                        if let Some(frame) = &frame {
                            frame.ensure_recent()?;
                        }
                        if let Some((_, observed_at, _)) = &keyboard_observation {
                            ensure!(observed_at.elapsed() <= crate::input::FRAME_AGE, "Keyboard observation expired. Inspect the focused window again.");
                        }
                        if let Some((_, observed_at)) = window_observation {
                            ensure!(observed_at.elapsed() <= crate::input::FRAME_AGE, "The window observation expired. Check the intended focused window again.");
                        }
                        self.consume_pointer_frame(expected_generation, revision)?;
                        started = true;
                        Ok(())
                    },
                    |event| {
                        let activation = matches!(
                            event,
                            crate::input::Event::Button(_, true) | crate::input::Event::Scroll(_, _)
                        );
                        let first_activation = activation && !std::mem::replace(&mut activation_checked, true);
                        let sink = &sink;
                        let frame = frame.as_ref();
                        let pointer_baseline = pointer_baseline.as_ref();
                        let capture = &capture;
                        let lookup = &lookup;
                        let expected = &expected;
                        let lookup_target = &lookup_target;
                        let accessible = selector.as_ref().zip(accessible_target.as_ref());
                        let field = targeted_field.as_ref();
                        let focused_ref = focused_ref.as_ref();
                        async move {
                            if let Some(field) = field && matches!(event, crate::input::Event::Key(_, true)) {
                                let current = lookup_target(field.clone(), false).await?;
                                ensure!(Some(current.scope.focus.into()) == focus, crate::input::KeyboardFocusChanged);
                            }
                            if let Some(focused_ref) = focused_ref
                                && matches!(event, crate::input::Event::Key(_, true) | crate::input::Event::Shortcut(_))
                            {
                                let current = lookup_target(focused_ref.clone(), false).await?;
                                ensure!(
                                    current.focused == Some(true)
                                        && current.matched.control.state == ControlState::Enabled
                                        && focus.is_some_and(|focus| focus.leaf == current.scope.focus
                                            && focus.managed_window == Some(current.scope.xid)),
                                    crate::input::KeyboardFocusChanged
                                );
                            }
                            if !activation { return Ok(()); }
                            if !first_activation {
                                if let Some((frame, point)) = frame.zip(pointer) {
                                    sink.verify_pointer_position(point.start.0, frame.pixels).await?;
                                }
                                return Ok(());
                            }
                            if let Some((selector, target)) = accessible {
                                if let Some((query, _)) = expected {
                                    check_click_result_absent(lookup(query.clone()), baseline_window).await?;
                                }
                                let updated = lookup_target(selector.clone(), true).await?;
                                if let Some(transition) = transition && updated.satisfies_transition(transition)? {
                                    bail!(semantic::AlreadySatisfied);
                                }
                                if !target.same_target(&updated) {
                                    if matches!(selector, AccessibleClickTarget::Reference(..)) {
                                        bail!(AccessibleTargetFailure::new("stale_ref", "The target changed during pointer movement."));
                                    }
                                    bail!(AccessibleTargetFailure::unavailable(
                                        "The target changed during pointer movement.",
                                    ));
                                }
                            } else {
                                let baseline = pointer_baseline.context("Missing pointer frame")?;
                                let frame = baseline.frame();
                                let target = baseline.targets();
                                frame.ensure_recent()?;
                                if let Some((query, _)) = expected {
                                    // When verification was requested, hover must not count as a click outcome.
                                    check_click_result_absent(lookup(query.clone()), baseline_window).await?;
                                }
                                if recheck_pixels_at_activation {
                                    // Hover can alter styling or replace the target. Pixels cannot
                                    // establish which occurred, so require a fresh observation.
                                    if let Some(recovery) = self.changed_pointer_frame(baseline, capture, expected_generation, revision).await? {
                                        self.state.lock().unwrap().last_screenshot = None;
                                        bail!(PointerTargetChanged { recovery, after_motion: true });
                                    }
                                }
                                if let Some((start, end)) = drag_endpoints {
                                    sink.validate_drag_endpoints(start, end)?;
                                }
                                sink.verify_pointer_position(target.start.0, frame.pixels).await?;
                                frame.ensure_recent()?;
                            }
                            Ok(())
                        }
                    },
                    &mut progress,
                )
                .await
            {
                if error.is::<semantic::AlreadySatisfied>() {
                    already_satisfied = true;
                    return Ok(());
                }
                if started
                    && !error.is::<PointerTargetChanged>()
                    && !error.is::<crate::input::StaleFrame>()
                    && !error.is::<AccessibleTargetFailure>()
                    && !error.is::<ClickResultCheckFailed>()
                    && !error.is::<crate::input::PointerPositionChanged>()
                    && !error.is::<crate::input::KeyboardFocusChanged>()
                    && (*self.control_revision.borrow() == revision
                        || !error.is::<crate::input::InputStopped>())
                {
                    self.revoke(
                        Some(expected_generation),
                        "Input delivery is uncertain. Start a fresh control session.",
                    );
                }
                if matches!(progress.activation, InputDispatch::Dispatched)
                    && error.is::<crate::input::InputStopped>()
                {
                    verification = Verification::Interrupted;
                }
                return Err(error);
            }
            if !report.activation && let Some((frame, target)) = frame.as_ref().zip(pointer) {
                // A portal acknowledges the method before the compositor applies
                // the motion. A standalone move also needs arrival evidence.
                tokio::select! {
                    biased;
                    _ = &mut stop => bail!(crate::input::InputStopped),
                    result = sink.verify_pointer_position(target.start.0, frame.pixels) => result?,
                }
            }
            if let (Some(transition), Some(AccessibleClickTarget::Reference(token, _))) = (transition, &selector) {
                let observe = semantic::observe_checkbox(
                    || lookup_target(AccessibleClickTarget::Reference(token.clone(), ReferenceUse::InspectState), false),
                    transition.to.checked,
                );
                verification = tokio::select! {
                    biased;
                    _ = &mut stop => Verification::Interrupted,
                    evidence = observe => evidence,
                };
                if *self.control_revision.borrow() != revision || *self.generation.borrow() != expected_generation {
                    verification = Verification::Interrupted;
                }
                return Ok(());
            }
            if let (Some((query, wait)), Some(window)) = (expected, baseline_window) {
                verification = tokio::select! {
                    biased;
                    _ = &mut stop => Verification::Interrupted,
                    evidence = observe_click_result(query, wait, window, lookup) => evidence,
                };
                if *self.control_revision.borrow() != revision
                    || *self.generation.borrow() != expected_generation
                {
                    verification = Verification::Interrupted;
                }
                return Ok(());
            }
            if let Some((target, window)) = focus_target {
                let sent_at = tokio::time::Instant::now();
                let observed = tokio::select! {
                    biased;
                    _ = &mut stop => None,
                    result = semantic::observe_focus(|| lookup_target(target.clone(), false), window) => Some(result),
                };
                let mut state = self.state.lock().unwrap();
                verification = match observed {
                    _ if state.generation != expected_generation
                        || state.session_id != expected_session
                        || state.local_active
                        || *self.control_revision.borrow() != revision => Verification::Interrupted,
                    Some(Ok(target)) => {
                        let focus = crate::input::KeyboardFocus {
                            leaf: target.scope.focus,
                            managed_window: Some(target.scope.xid),
                        };
                        next_keyboard_frame = Some(state.remember_keyboard_focus(
                            focus, std::time::Instant::now(), expected_focus.clone(),
                        ));
                        Verification::Verified {
                            source: "accessibility",
                            control: target.matched.control,
                            after_click_ms: sent_at.elapsed().as_millis(),
                        }
                    }
                    Some(Err(result)) => result,
                    None => Verification::Interrupted,
                };
                return Ok(());
            }
            ensure!(
                *self.control_revision.borrow() == revision,
                "Local activity interrupted input"
            );
            ensure!(
                *self.generation.borrow() == expected_generation,
                "Control session ended"
            );
            Ok(())
        }
        .await;
        let mut response = match &result {
            Ok(()) => CallToolResult::structured(json!({"status": "sent"})),
            Err(error) => match error.downcast_ref::<AccessibleTargetFailure>() {
                Some(failure) if keyboard => {
                    let mut response = input_error(
                        progress.key_events_confirmed > 0 || progress.current_event_unknown,
                        failure.reason.clone(),
                    );
                    let failure_info = failure.click_result().structured_content.unwrap();
                    if let Some(data) = response.structured_content.as_mut() {
                        data["reason_code"] = json!(failure.status);
                        data["next_action"] = if progress.key_events_confirmed > 0
                            || progress.current_event_unknown
                        {
                            json!(
                                "Inspect the result of the interrupted typing before any further input."
                            )
                        } else {
                            failure_info["next_action"].clone()
                        };
                    }
                    response
                }
                Some(failure) => failure.click_result(),
                None if started
                    && report.activation
                    && matches!(progress.activation, InputDispatch::NotDispatched) =>
                {
                    CallToolResult::structured_error(json!({
                        "status": "not_activated",
                        "message": error.to_string(),
                        "observe_before_retry": true,
                    }))
                }
                None if keyboard => input_error(
                    progress.key_events_confirmed > 0 || progress.current_event_unknown,
                    error.to_string(),
                ),
                None if report.drag
                    && matches!(progress.activation, InputDispatch::Dispatched)
                    && !matches!(progress.drag_motion, InputDispatch::Unknown)
                    && matches!(progress.drag_release, InputDispatch::Dispatched) =>
                {
                    CallToolResult::structured_error(json!({
                        "status": "drag_interrupted",
                        "message": error.to_string(),
                        "observe_before_retry": true,
                    }))
                }
                None if !report.activation => input_error(
                    !matches!(progress.motion, InputDispatch::NotDispatched),
                    error.to_string(),
                ),
                None => input_error(started, error.to_string()),
            },
        };
        if let Some(data) = &mut response.structured_content {
            if let Some(frame) = next_keyboard_frame {
                data["keyboard_frame_id"] = json!(frame);
                data["focused_ref"] = json!(expected_focus);
            }
            if keyboard && expected_focus.is_some() {
                data["verification"] = json!(verification);
                if result.is_ok() && !matches!(verification, Verification::Verified { .. }) {
                    data["observe_before_retry"] = json!(true);
                    data["next_action"] = json!(
                        "Observe the current focus before continuing. Do not repeat the key action automatically."
                    );
                }
            }
            if already_satisfied {
                data["status"] = json!("already_satisfied");
                data["verification"] = json!({"status":"verified","source":"accessibility","checked":transition.unwrap().to.checked});
            } else if let Some(transition) = transition
                && matches!(verification, Verification::Verified { .. })
            {
                data["checked"] = json!(transition.to.checked);
            }
            if let Err(error) = &result
                && error.is::<PointerTargetChanged>()
            {
                data["observe_before_retry"] = json!(true);
                if recovery.is_none() {
                    data["message"] = json!(format!(
                        "{error} Request a fresh screenshot before retrying."
                    ));
                }
            }
            if report.pointer {
                data["pointer_motion"] = json!(progress.motion);
                if started
                    && !already_satisfied
                    && data["status"] != "sent"
                    && matches!(progress.activation, InputDispatch::NotDispatched)
                {
                    data["observe_before_retry"] = json!(true);
                }
            }
            if keyboard {
                data["key_events_confirmed"] = json!(progress.key_events_confirmed);
            } else if scrolling {
                data["scroll_steps_confirmed"] = json!(progress.scroll_steps_confirmed);
            } else if report.drag {
                data["drag_motion"] = json!(progress.drag_motion);
                data["drag_end_verified"] = json!(progress.drag_end_verified);
                data["drag_release"] = json!(progress.drag_release);
            }
            if keyboard || scrolling {
                data["input_event_outcome_unknown"] = json!(progress.current_event_unknown);
            }
        }
        if let Some(slot) = recovery
            && let Err(error) = result
            && let Ok(change) = error.downcast::<PointerTargetChanged>()
        {
            *slot = Some(change.recovery);
        }
        if report.activation {
            click_result(
                response,
                progress.activation,
                (verify || (transition.is_some() && !already_satisfied)).then_some(verification),
                accessible,
            )
        } else if response.is_error == Some(true) {
            CallToolResult::structured_error(response.structured_content.unwrap())
        } else {
            CallToolResult::structured(response.structured_content.unwrap())
        }
    }

    async fn changed_pointer_frame<F: Future<Output = Result<(CaptureInfo, Vec<u8>)>>>(
        &self,
        baseline: &Arc<stability::PointerBaseline>,
        capture: &impl Fn() -> F,
        generation: u64,
        control_revision: u64,
    ) -> Result<Option<PointerRecovery>> {
        let _trace = diagnostics::Span::begin("compare target pixels");
        let frame = baseline.frame();
        let input_revision = self.state.lock().unwrap().input_revision;
        let mut retries = 0;
        loop {
            frame.ensure_recent()?;
            let comparison = self
                .pointer_comparison_slot
                .clone()
                .try_acquire_owned()
                .context("Another pointer comparison is in progress")?;
            let (info, png) = capture().await?;
            if info.pixel_size != frame.pixels || info.logical_size != frame.logical {
                self.revoke(
                    Some(generation),
                    "Monitor dimensions changed. Start a fresh control session.",
                );
                bail!("Monitor dimensions changed. Start a fresh control session.");
            }
            let baseline = baseline.clone();
            let (change, png) = tokio::task::spawn_blocking(move || {
                let _comparison = comparison;
                stability::compare_targets(&baseline, &png).map(|result| (result, png))
            })
            .await??;
            match change {
                stability::TargetComparison::Match => return Ok(None),
                stability::TargetComparison::PossibleBlinkingCaret if retries < 3 => {
                    // Require an exact match on a new capture; the shape alone
                    // never authorizes pressing. The outer dispatch races takeover.
                    retries += 1;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                _ => {
                    return Ok(Some(PointerRecovery {
                        info,
                        png,
                        control_revision,
                        input_revision,
                    }));
                }
            }
        }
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
mod tests {
    use super::*;
    use crate::input::{Drag, DragPoint, Event, Point, PointerButton};

    #[test]
    fn old_panel_status_only_advertises_supported_selectors() {
        let mut status = CallToolResult::structured(json!({
            "supports_accessibility_image_results": true,
            "supports_reference_click": true,
        }));
        scrub_monitor_status(&mut status);
        let expected = json!({"supports_reference_click": true});
        assert_eq!(status.structured_content.as_ref(), Some(&expected));
        let text = &status.content[0].as_text().unwrap().text;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(text).unwrap(),
            expected
        );
    }

    #[tokio::test]
    async fn helpers_keep_the_running_image_after_package_replacement() {
        use std::{env, fs, os::unix::fs::symlink};

        const CHILD: &str = "DESKTOP_MCP_TEST_OLD_IMAGE";
        const TEST: &str =
            "desktop::tests::helpers_keep_the_running_image_after_package_replacement";
        if let Some(dir) = env::var_os(CHILD) {
            let image = std::path::PathBuf::from(dir).join("old-panel");
            assert_eq!(env::current_exe().unwrap(), image);
            let replacement = image.with_file_name("replacement");
            symlink("/bin/false", &replacement).unwrap();
            fs::rename(replacement, &image).unwrap();
            let listed = super::helper_command()
                .arg("--list")
                .output()
                .await
                .unwrap();
            assert!(listed.status.success());
            assert!(String::from_utf8(listed.stdout).unwrap().contains(TEST));
            return;
        }

        let dir = env::temp_dir().join(format!("desktop-mcp-upgrade-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let image = dir.join("old-panel");
        let current = env::current_exe().unwrap();
        if fs::hard_link(&current, &image).is_err() {
            fs::copy(current, &image).unwrap();
        }
        let result = tokio::process::Command::new(&image)
            .env(CHILD, &dir)
            .args(["--exact", TEST, "--nocapture"])
            .output()
            .await;
        fs::remove_dir_all(dir).unwrap();
        let result = result.unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[tokio::test]
    async fn old_input_is_rejected_after_regrant_and_panel_restart() {
        let controller = Controller::new();
        let first = controller.begin(InputPace::Immediate).unwrap();
        let action = Action::TypeText(crate::input::Text {
            expected_focus_ref: None,
            target_ref: None,
            session_id: first.session_id.clone(),
            frame_id: None,
            text: "test".into(),
            idempotency_key: None,
        });
        assert!(action.check_session(&first.session_id).is_ok());
        controller.revoke(None, "Stopped");
        assert!(
            action
                .check_session(&controller.begin(InputPace::Immediate).unwrap().session_id)
                .is_err()
        );
        assert!(
            action
                .check_session(
                    &Controller::new()
                        .begin(InputPace::Immediate)
                        .unwrap()
                        .session_id
                )
                .is_err()
        );
    }

    struct ReactiveApp {
        replace_on_move: bool,
        moved: std::sync::atomic::AtomicBool,
        scrolled: std::sync::atomic::AtomicI32,
        clicked: std::sync::atomic::AtomicUsize,
    }

    impl crate::input::Sink for &ReactiveApp {
        async fn send(&self, event: crate::input::Event) -> Result<()> {
            use crate::input::Event;
            use std::sync::atomic::Ordering::SeqCst;
            match event {
                Event::Move(_, _) => {
                    self.moved.store(true, SeqCst);
                }
                Event::Scroll(_, steps) => {
                    self.scrolled.fetch_add(steps, SeqCst);
                }
                Event::Button(_, true) => {
                    self.clicked.fetch_add(1, SeqCst);
                }
                _ => {}
            }
            Ok(())
        }
    }

    impl ReactiveApp {
        fn capture(&self) -> Result<(CaptureInfo, Vec<u8>)> {
            use std::sync::atomic::Ordering::SeqCst;
            let (info, original) = test_capture()?;
            if self.scrolled.load(SeqCst) == 0 && !(self.replace_on_move && self.moved.load(SeqCst))
            {
                return Ok((info, original));
            }
            let mut image = image::load_from_memory(&original)?.to_rgb8();
            // A hover menu opens over the target, or scrolling advances the content.
            for y in 40..60 {
                for x in 30..70 {
                    image.put_pixel(x, y, image::Rgb([230, 230, 230]));
                }
            }
            let mut png = std::io::Cursor::new(Vec::new());
            image.write_to(&mut png, image::ImageFormat::Png)?;
            Ok((info, png.into_inner()))
        }
    }

    async fn reactive_action(
        replace_on_move: bool,
        action: impl FnOnce(Point) -> Action,
        pace: InputPace,
    ) -> (serde_json::Value, usize, i32) {
        use std::sync::atomic::Ordering::SeqCst;
        let (controller, session_id) = open_test_session();
        let lease = {
            let mut state = controller.state.lock().unwrap();
            state.input_pace = pace;
            Lease {
                session_id: session_id.clone(),
                generation: state.generation,
                current: controller.generation.subscribe(),
            }
        };
        let app = ReactiveApp {
            replace_on_move,
            moved: false.into(),
            scrolled: 0.into(),
            clicked: 0.into(),
        };
        let generation = lease.generation;
        let action = action(Point {
            session_id,
            frame_id: "before-dialog".into(),
            x: 50,
            y: 50,
            verification_region: None,
        });
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let response = controller
            .input_action(
                action,
                Ok(&app),
                |_| {
                    std::future::ready(Ok(FrameGeometry {
                        pixels: (100, 100),
                        cursor: Some((0, 0)),
                    }))
                },
                || std::future::ready(app.capture()),
                lease,
                &mut socket,
                None,
            )
            .await
            .structured_content
            .unwrap();
        assert_eq!(controller.state.lock().unwrap().generation, generation);
        assert!(controller.state.lock().unwrap().last_screenshot.is_none());
        (
            response,
            app.clicked.load(SeqCst),
            app.scrolled.load(SeqCst),
        )
    }

    #[tokio::test]
    async fn ordinary_clicks_use_selected_pace_and_only_capture_before_movement() {
        use std::sync::atomic::Ordering::SeqCst;
        for click in [
            Action::MoveAndClick as fn(Point) -> Action,
            Action::RightClick,
        ] {
            let (controller, session_id) = open_test_session();
            let generation = {
                let mut state = controller.state.lock().unwrap();
                state.input_pace = InputPace::NaturalFast;
                state.generation
            };
            let lease = Lease {
                session_id: session_id.clone(),
                generation,
                current: controller.generation.subscribe(),
            };
            let app = ReactiveApp {
                replace_on_move: true,
                moved: false.into(),
                scrolled: 0.into(),
                clicked: 0.into(),
            };
            let captures = std::cell::Cell::new(0);
            let (_peer, mut socket) = UnixStream::pair().unwrap();
            let result = controller
                .input_action(
                    click(crate::input::Point {
                        session_id,
                        frame_id: "before-dialog".into(),
                        x: 50,
                        y: 50,
                        verification_region: None,
                    }),
                    Ok(&app),
                    |needs_cursor| {
                        assert!(needs_cursor);
                        std::future::ready(Ok(FrameGeometry {
                            pixels: (100, 100),
                            cursor: Some((0, 0)),
                        }))
                    },
                    || {
                        assert!(!app.moved.load(SeqCst), "capture must precede movement");
                        captures.set(captures.get() + 1);
                        std::future::ready(app.capture())
                    },
                    lease,
                    &mut socket,
                    None,
                )
                .await
                .structured_content
                .unwrap();
            assert_eq!(result["status"], "sent");
            assert_eq!(captures.get(), 1);
            assert_eq!(app.clicked.load(SeqCst), 1);
            assert!(controller.state.lock().unwrap().last_screenshot.is_none());
        }
    }

    fn reactive_scroll(point: Point) -> Action {
        Action::Scroll(crate::input::Scroll {
            session_id: point.session_id,
            frame_id: point.frame_id,
            x: point.x,
            y: point.y,
            verification_region: point.verification_region,
            steps: 6,
            axis: crate::input::ScrollAxis::Vertical,
        })
    }

    #[tokio::test]
    async fn target_replaced_during_pointer_movement_is_not_activated() {
        for click in [Action::Click as fn(Point) -> Action, Action::RightClick] {
            let baseline = reactive_action(false, click, InputPace::Immediate).await;
            assert_eq!(baseline.0["status"], "sent");
            assert_eq!(baseline.1, 1);
        }
        for pace in [InputPace::Immediate, InputPace::Natural, InputPace::Slow] {
            for action in [Action::Click as fn(Point) -> Action, reactive_scroll] {
                let (result, clicks, steps) = reactive_action(true, action, pace).await;
                assert_eq!(result["status"], "not_activated");
                assert_eq!(result["input_dispatch"], "not_dispatched");
                assert_eq!(result["pointer_motion"], "dispatched");
                assert_eq!(result["observe_before_retry"], true);
                assert!(
                    result["message"]
                        .as_str()
                        .unwrap()
                        .contains("No button press or scroll was sent")
                );
                assert_eq!((clicks, steps), (0, 0));
            }
        }
    }

    #[tokio::test]
    async fn rejected_click_returns_the_compared_frame_for_one_confirmed_retry() {
        use std::{cell::Cell, sync::atomic::Ordering::SeqCst};

        for already_moved in [false, true] {
            let (controller, session_id) = open_test_session();
            let lease = Lease {
                session_id: session_id.clone(),
                generation: controller.state.lock().unwrap().generation,
                current: controller.generation.subscribe(),
            };
            let app = ReactiveApp {
                replace_on_move: true,
                moved: already_moved.into(),
                scrolled: 0.into(),
                clicked: 0.into(),
            };
            let point = |frame_id: &str| {
                Action::Click(crate::input::Point {
                    session_id: session_id.clone(),
                    frame_id: frame_id.into(),
                    x: 50,
                    y: 50,
                    verification_region: None,
                })
            };
            let geometry = |_| {
                std::future::ready(Ok(FrameGeometry {
                    pixels: (100, 100),
                    cursor: Some((0, 0)),
                }))
            };
            let captures = Cell::new(0);
            let capture = || {
                captures.set(captures.get() + 1);
                std::future::ready(app.capture().map(|(mut info, png)| {
                    info.frame_id = "recovery".into();
                    (info, png)
                }))
            };
            let (mut client, mut panel) = UnixStream::pair().unwrap();
            let mut recovery = None;
            let report = InputReport::for_action(&point("before-dialog"));
            let result = controller
                .input_action(
                    point("before-dialog"),
                    Ok(&app),
                    geometry,
                    capture,
                    lease.clone(),
                    &mut panel,
                    Some(&mut recovery),
                )
                .await;
            let data = result.structured_content.unwrap();
            let expected = if already_moved {
                "rejected_before_dispatch"
            } else {
                "not_activated"
            };
            assert_eq!(data["status"], expected);
            assert_eq!(data["input_dispatch"], "not_dispatched");
            assert_eq!(app.clicked.load(SeqCst), 0);
            assert_eq!(captures.get(), if already_moved { 1 } else { 2 });
            assert!(controller.state.lock().unwrap().last_screenshot.is_none());

            let (delivered, response) = tokio::join!(
                controller.deliver_pointer_recovery(
                    lease.clone(),
                    &mut panel,
                    data,
                    recovery.unwrap()
                ),
                async {
                    let size = client.read_u32().await.unwrap();
                    let mut bytes = vec![0; size as usize];
                    client.read_exact(&mut bytes).await.unwrap();
                    serde_json::from_slice::<CallToolResult>(&bytes).unwrap()
                },
            );
            delivered.unwrap();
            let response = report.complete(response, true);
            let data = response.structured_content.unwrap();
            assert_eq!(data["recovery_frame"]["frame_id"], "recovery");
            assert_eq!(data["recovery_frame"]["keyboard_eligible"], false);
            let png = &response.content[1].as_image().unwrap().data;
            assert_eq!(STANDARD.decode(png).unwrap(), app.capture().unwrap().1);

            let reply = controller
                .input_action(
                    point("recovery"),
                    Ok(&app),
                    geometry,
                    capture,
                    lease,
                    &mut panel,
                    None,
                )
                .await;
            assert_eq!(reply.structured_content.unwrap()["status"], "sent");
            assert_eq!(app.clicked.load(SeqCst), 1);
            assert!(controller.state.lock().unwrap().last_screenshot.is_none());
        }
    }

    #[tokio::test]
    async fn handoff_discards_a_pointer_recovery_before_delivery() {
        let controller = Controller::new();
        let lease = controller.begin(InputPace::Immediate).unwrap();
        let (info, png) = test_capture().unwrap();
        let recovery = PointerRecovery {
            info,
            png,
            control_revision: *controller.control_revision.borrow(),
            input_revision: controller.state.lock().unwrap().input_revision,
        };
        controller
            .control_revision
            .send_modify(|revision| *revision += 1);
        let (mut client, mut panel) = UnixStream::pair().unwrap();
        let (delivered, response) = tokio::join!(
            controller.deliver_pointer_recovery(
                lease,
                &mut panel,
                json!({"status": "not_activated", "observe_before_retry": true}),
                recovery,
            ),
            async {
                let size = client.read_u32().await.unwrap();
                let mut bytes = vec![0; size as usize];
                client.read_exact(&mut bytes).await.unwrap();
                serde_json::from_slice::<CallToolResult>(&bytes).unwrap()
            },
        );
        delivered.unwrap();
        assert!(
            response
                .structured_content
                .unwrap()
                .get("recovery_frame")
                .is_none()
        );
        assert!(
            response
                .content
                .iter()
                .all(|block| block.as_image().is_none())
        );
        assert!(controller.state.lock().unwrap().last_screenshot.is_none());
    }

    #[tokio::test]
    async fn paced_scroll_delivers_all_steps_despite_its_own_content_changes() {
        let immediate = reactive_action(false, reactive_scroll, InputPace::Immediate).await;
        assert_eq!(immediate.2, 6);
        let natural = reactive_action(false, reactive_scroll, InputPace::Natural).await;
        let slow = reactive_action(false, reactive_scroll, InputPace::Slow).await;

        assert_eq!(natural.2, 6, "all requested scroll steps should arrive");
        assert_eq!(slow.2, 6);
    }

    #[tokio::test]
    async fn geometry_change_after_pixel_preflight_revokes_the_grant() {
        let (controller, session_id) = open_test_session();
        let generation = controller.state.lock().unwrap().generation;
        let lease = Lease {
            session_id: session_id.clone(),
            generation,
            current: controller.generation.subscribe(),
        };
        let app = SimulatedApp::default();
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let result = controller
            .input_action(
                Action::Click(crate::input::Point {
                    session_id,
                    frame_id: "before-dialog".into(),
                    x: 50,
                    y: 50,
                    verification_region: None,
                }),
                Ok(&app),
                |_| {
                    std::future::ready(Ok(FrameGeometry {
                        pixels: (200, 100),
                        cursor: None,
                    }))
                },
                || std::future::ready(test_capture()),
                lease,
                &mut socket,
                None,
            )
            .await
            .structured_content
            .unwrap();
        assert_eq!(result["status"], "rejected_before_dispatch");
        let state = controller.state.lock().unwrap();
        assert_ne!(state.generation, generation);
        assert!(state.last_screenshot.is_none());
        assert!(matches!(state.phase, Phase::Disconnected));
        assert_eq!(*app.counter.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn final_activation_checks_expiry_and_dimensions_after_pointer_movement() {
        use crate::input::{Event, Sink};
        struct MovingApp {
            expire: bool,
            presses: std::sync::atomic::AtomicUsize,
        }
        impl Sink for &MovingApp {
            async fn send(&self, event: Event) -> Result<()> {
                if matches!(event, Event::Move(_, _)) && self.expire {
                    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
                }
                if matches!(event, Event::Button(PointerButton::Left, true)) {
                    self.presses
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                Ok(())
            }
        }
        for expire in [false, true] {
            let (controller, session_id) = open_test_session();
            let generation = controller.state.lock().unwrap().generation;
            if expire {
                controller
                    .state
                    .lock()
                    .unwrap()
                    .last_screenshot
                    .as_mut()
                    .unwrap()
                    .observed_at = std::time::Instant::now() - std::time::Duration::from_secs(29);
            }
            let lease = Lease {
                session_id: session_id.clone(),
                generation,
                current: controller.generation.subscribe(),
            };
            let app = MovingApp {
                expire,
                presses: 0.into(),
            };
            let captures = std::cell::Cell::new(0);
            let (_peer, mut socket) = UnixStream::pair().unwrap();
            let result = controller
                .input_action(
                    Action::Click(crate::input::Point {
                        session_id,
                        frame_id: "before-dialog".into(),
                        x: 50,
                        y: 50,
                        verification_region: None,
                    }),
                    Ok(&app),
                    |_| {
                        std::future::ready(Ok(FrameGeometry {
                            pixels: (100, 100),
                            cursor: None,
                        }))
                    },
                    || {
                        let n = captures.get();
                        captures.set(n + 1);
                        let frame = test_capture().map(|(mut info, png)| {
                            if n == 1 {
                                info.pixel_size = (200, 100);
                            }
                            (info, png)
                        });
                        std::future::ready(frame)
                    },
                    lease,
                    &mut socket,
                    None,
                )
                .await
                .structured_content
                .unwrap();
            assert_eq!(result["status"], "not_activated");
            assert_eq!(result["input_dispatch"], "not_dispatched");
            assert_eq!(result["pointer_motion"], "dispatched");
            assert_eq!(app.presses.load(std::sync::atomic::Ordering::Relaxed), 0);
            assert_eq!(captures.get(), if expire { 1 } else { 2 });
            let state = controller.state.lock().unwrap();
            assert_eq!(matches!(state.phase, Phase::Disconnected), !expire);
            assert!(state.last_screenshot.is_none());
        }
    }

    #[tokio::test]
    async fn revocation_during_final_capture_prevents_pointer_activation() {
        let (controller, session_id) = open_test_session();
        let generation = controller.state.lock().unwrap().generation;
        let lease = Lease {
            session_id: session_id.clone(),
            generation,
            current: controller.generation.subscribe(),
        };
        let app = SimulatedApp::default();
        let captures = std::cell::Cell::new(0);
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let result = controller
            .input_action(
                Action::Click(crate::input::Point {
                    session_id,
                    frame_id: "before-dialog".into(),
                    x: 50,
                    y: 50,
                    verification_region: None,
                }),
                Ok(&app),
                |_| {
                    std::future::ready(Ok(FrameGeometry {
                        pixels: (100, 100),
                        cursor: None,
                    }))
                },
                || {
                    let n = captures.get();
                    captures.set(n + 1);
                    if n == 1 {
                        controller.revoke(Some(generation), "Physical key");
                    }
                    std::future::ready(test_capture())
                },
                lease,
                &mut socket,
                None,
            )
            .await
            .structured_content
            .unwrap();
        assert_eq!(result["status"], "not_activated");
        assert_eq!(result["input_dispatch"], "not_dispatched");
        assert_eq!(*app.counter.lock().unwrap(), 0);
        assert_eq!(captures.get(), 2);
    }

    #[derive(Default)]
    struct SimulatedApp {
        counter: Mutex<usize>,
        dialog_open: std::sync::atomic::AtomicBool,
        text: Mutex<String>,
        fail_after: Option<crate::input::Event>,
        arrival: Option<bool>,
        events: Mutex<Vec<crate::input::Event>>,
    }

    impl crate::input::Sink for &SimulatedApp {
        async fn verify_pointer_position(&self, _: (u32, u32), _: (u32, u32)) -> Result<()> {
            match self.arrival {
                Some(false) => bail!(crate::input::PointerPositionChanged),
                Some(true) => tokio::time::sleep(std::time::Duration::from_millis(1100)).await,
                None => (),
            }
            Ok(())
        }

        async fn send(&self, event: crate::input::Event) -> Result<()> {
            use crate::input::Event;
            self.events.lock().unwrap().push(event);
            match event {
                Event::Button(PointerButton::Left, false) => {
                    *self.counter.lock().unwrap() += 1;
                    // Opening the dialog replaces the original button at these coordinates.
                    self.dialog_open
                        .fetch_xor(true, std::sync::atomic::Ordering::Relaxed);
                }
                Event::Key(code, true) => {
                    self.text
                        .lock()
                        .unwrap()
                        .push(char::from_u32(code as u32).unwrap());
                }
                _ => (),
            }
            // The compositor applied this event but its acknowledgement was lost.
            ensure!(self.fail_after != Some(event), "Lost acknowledgement");
            Ok(())
        }
    }

    async fn send_test_input(
        controller: &Controller,
        app: &SimulatedApp,
        action: Action,
        socket: &mut UnixStream,
    ) -> serde_json::Value {
        let lease = {
            let state = controller.state.lock().unwrap();
            Lease {
                session_id: state.session_id.clone(),
                generation: state.generation,
                current: controller.generation.subscribe(),
            }
        };
        controller
            .input_action(
                action,
                Ok(app),
                |_| {
                    std::future::ready(Ok(FrameGeometry {
                        pixels: (100, 100),
                        cursor: None,
                    }))
                },
                || std::future::ready(test_capture()),
                lease,
                socket,
                None,
            )
            .await
            .structured_content
            .unwrap()
    }

    #[tokio::test]
    async fn standalone_move_requires_observed_arrival_after_motion_acknowledgement() {
        let (controller, session_id) = open_test_session();
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let app = SimulatedApp {
            arrival: Some(false),
            ..Default::default()
        };
        let action = Action::MovePointer(crate::input::Point {
            session_id,
            frame_id: "before-dialog".into(),
            x: 50,
            y: 50,
            verification_region: None,
        });
        let result = send_test_input(&controller, &app, action, &mut socket).await;
        assert_eq!(result["status"], "outcome_unknown");
        assert_eq!(result["pointer_motion"], "dispatched");
        assert_eq!(
            app.events.lock().unwrap().as_slice(),
            [crate::input::Event::Move(50.5, 50.5)]
        );
    }

    fn drag(session_id: String) -> Action {
        Action::Drag(Drag {
            session_id,
            frame_id: "before-dialog".into(),
            start: DragPoint {
                x: 45,
                y: 50,
                verification_region: None,
            },
            end: DragPoint {
                x: 730,
                y: 300,
                verification_region: None,
            },
        })
    }

    #[tokio::test]
    async fn drag_rechecks_both_regions_against_one_capture_before_motion_and_press() {
        for (changed_capture, changed_pixel) in [
            (0, (45, 50)),
            (0, (730, 300)),
            (1, (45, 50)),
            (1, (730, 300)),
            (2, (730, 300)),
        ] {
            let (controller, session_id) = open_test_session();
            let size = (800, 400);
            let encode = |image: &image::RgbImage| {
                let mut png = std::io::Cursor::new(Vec::new());
                image.write_to(&mut png, image::ImageFormat::Png).unwrap();
                png.into_inner()
            };
            let original = image::RgbImage::from_pixel(size.0, size.1, image::Rgb([255; 3]));
            let mut altered = original.clone();
            altered.put_pixel(changed_pixel.0, changed_pixel.1, image::Rgb([0; 3]));
            let before = encode(&original);
            let changed = encode(&altered);
            let lease = {
                let mut state = controller.state.lock().unwrap();
                let frame = state.last_screenshot.as_mut().unwrap();
                frame.pixels = size;
                frame.logical = Some((800, 400));
                frame.png = Arc::from(before.clone());
                Lease {
                    session_id: session_id.clone(),
                    generation: state.generation,
                    current: controller.generation.subscribe(),
                }
            };
            let captures = std::cell::Cell::new(0);
            let app = SimulatedApp::default();
            let (_peer, mut socket) = UnixStream::pair().unwrap();
            let mut recovery = None;
            let response = controller
                .input_action(
                    drag(session_id),
                    Ok(&app),
                    |_| {
                        std::future::ready(Ok(FrameGeometry {
                            pixels: size,
                            cursor: None,
                        }))
                    },
                    || {
                        let index = captures.get();
                        captures.set(index + 1);
                        let png = if index == changed_capture {
                            &changed
                        } else {
                            &before
                        };
                        std::future::ready(Ok((
                            CaptureInfo::test_frame("compared", size),
                            png.clone(),
                        )))
                    },
                    lease,
                    &mut socket,
                    Some(&mut recovery),
                )
                .await
                .structured_content
                .unwrap();
            let events = app.events.lock().unwrap();
            let start = Event::Move(45.5, 50.5);
            match changed_capture {
                0 => {
                    assert_eq!(response["status"], "rejected_before_dispatch");
                    assert!(events.is_empty());
                }
                1 => {
                    assert_eq!(response["status"], "not_activated");
                    assert_eq!(events.as_slice(), [start]);
                }
                _ => {
                    assert_eq!(response["status"], "sent");
                    assert_eq!(response["drag_end_verified"], true);
                    assert_eq!(response["drag_release"], "dispatched");
                    assert_eq!(
                        events.as_slice(),
                        [
                            start,
                            Event::Button(PointerButton::Left, true),
                            Event::Move(730.5, 300.5),
                            Event::Button(PointerButton::Left, false),
                        ]
                    );
                }
            }
            assert_eq!(captures.get(), (changed_capture + 1).min(2));
            assert_eq!(recovery.is_some(), changed_capture < 2);
            assert!(controller.state.lock().unwrap().last_screenshot.is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn drag_waits_for_a_blinking_caret_to_restore_the_exact_frame() {
        for persistent in [false, true] {
            let (controller, session_id) = open_test_session();
            let lease = Lease {
                session_id: session_id.clone(),
                generation: controller.state.lock().unwrap().generation,
                current: controller.generation.subscribe(),
            };
            let Action::Drag(mut request) = drag(session_id) else {
                unreachable!()
            };
            request.end.x = 73;
            request.end.y = 50;
            let mut caret = image::RgbImage::from_pixel(100, 100, image::Rgb([255; 3]));
            for y in 25..42 {
                caret.put_pixel(4, y, image::Rgb([0; 3]));
            }
            let mut png = std::io::Cursor::new(Vec::new());
            caret.write_to(&mut png, image::ImageFormat::Png).unwrap();
            let captures = std::cell::Cell::new(0);
            let app = SimulatedApp::default();
            let (_peer, mut socket) = UnixStream::pair().unwrap();
            let response = controller
                .input_action(
                    Action::Drag(request),
                    Ok(&app),
                    |_| {
                        std::future::ready(Ok(FrameGeometry {
                            pixels: (100, 100),
                            cursor: None,
                        }))
                    },
                    || {
                        let i = captures.get();
                        captures.set(i + 1);
                        let mut capture = test_capture().unwrap();
                        if persistent || i == 0 || i == 2 {
                            capture.1.clone_from(png.get_ref());
                        }
                        std::future::ready(Ok(capture))
                    },
                    lease,
                    &mut socket,
                    None,
                )
                .await
                .structured_content
                .unwrap();
            assert_eq!(captures.get(), 4);
            assert_eq!(*app.counter.lock().unwrap(), usize::from(!persistent));
            assert_eq!(
                response["input_dispatch"],
                if persistent {
                    "not_dispatched"
                } else {
                    "dispatched"
                }
            );
        }
    }

    #[tokio::test]
    async fn drag_reports_uncertain_press_motion_or_release() {
        let start = Event::Move(45.5, 50.5);
        let down = Event::Button(PointerButton::Left, true);
        let end = Event::Move(73.5, 30.5);
        let up = Event::Button(PointerButton::Left, false);
        for (failure, activation, motion, release) in [
            (down, "unknown", "not_dispatched", "dispatched"),
            (end, "dispatched", "unknown", "dispatched"),
            (up, "dispatched", "dispatched", "unknown"),
        ] {
            let (controller, session_id) = open_test_session();
            let Action::Drag(mut request) = drag(session_id) else {
                unreachable!()
            };
            request.end.x = 73;
            request.end.y = 30;
            let app = SimulatedApp {
                fail_after: Some(failure),
                ..Default::default()
            };
            let (_peer, mut socket) = UnixStream::pair().unwrap();
            let result =
                send_test_input(&controller, &app, Action::Drag(request), &mut socket).await;
            assert_eq!(result["status"], "outcome_unknown");
            assert_eq!(result["observe_before_retry"], true);
            assert_eq!(result["input_dispatch"], activation);
            assert_eq!(result["drag_motion"], motion);
            assert_eq!(result["drag_release"], release);
            assert_eq!(result["drag_end_verified"], failure == up);
            let events = app.events.lock().unwrap();
            if failure == down {
                assert_eq!(events.as_slice(), [start, down, up]);
            } else {
                assert_eq!(events.as_slice(), [start, down, end, up]);
            }
        }
    }

    #[tokio::test]
    async fn local_activity_during_drag_releases_before_returning_the_desktop_slot() {
        struct LocalTakeover<'a> {
            controller: &'a Controller,
            generation: u64,
            app: SimulatedApp,
        }

        impl crate::input::Sink for LocalTakeover<'_> {
            async fn send(&self, event: Event) -> Result<()> {
                (&self.app).send(event).await?;
                if event == Event::Move(73.5, 30.5) {
                    self.controller.activity(self.generation, "active");
                }
                if event == Event::Button(PointerButton::Left, false) {
                    assert!(self.controller.desktop_slot.try_acquire().is_err());
                }
                Ok(())
            }
        }

        let (controller, session_id) = open_test_session();
        let generation = controller.state.lock().unwrap().generation;
        let app = LocalTakeover {
            controller: &controller,
            generation,
            app: SimulatedApp::default(),
        };
        let Action::Drag(mut request) = drag(session_id.clone()) else {
            unreachable!()
        };
        request.end.x = 73;
        request.end.y = 30;
        let lease = Lease {
            session_id,
            generation,
            current: controller.generation.subscribe(),
        };
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let response = controller
            .input_action(
                Action::Drag(request),
                Ok(app),
                |_| {
                    std::future::ready(Ok(FrameGeometry {
                        pixels: (100, 100),
                        cursor: None,
                    }))
                },
                || std::future::ready(test_capture()),
                lease,
                &mut socket,
                None,
            )
            .await
            .structured_content
            .unwrap();
        assert_eq!(response["status"], "drag_interrupted");
        assert_eq!(response["input_dispatch"], "dispatched");
        assert_eq!(response["drag_motion"], "dispatched");
        assert_eq!(response["drag_end_verified"], false);
        assert_eq!(response["drag_release"], "dispatched");
        assert!(controller.desktop_slot.try_acquire().is_ok());
    }

    fn test_capture() -> Result<(CaptureInfo, Vec<u8>)> {
        let image = image::RgbImage::from_pixel(100, 100, image::Rgb([255, 255, 255]));
        let mut png = std::io::Cursor::new(Vec::new());
        image.write_to(&mut png, image::ImageFormat::Png)?;
        Ok((
            CaptureInfo::test_frame("before-dialog", (100, 100)),
            png.into_inner(),
        ))
    }

    fn open_test_session() -> (Controller, String) {
        let controller = Controller::new();
        let lease = controller.begin(InputPace::Immediate).unwrap();
        controller.state.lock().unwrap().last_screenshot = Some(FrameTarget {
            id: "before-dialog".into(),
            pixels: (100, 100),
            logical: Some((100, 100)),
            observed_at: std::time::Instant::now(),
            png: Arc::from(test_capture().unwrap().1),
            focus: None,
        });
        (controller, lease.session_id)
    }

    #[test]
    fn live_navigation_preference_changes_guidance_and_preserves_the_grant() {
        let controller = Controller::new();
        let lease = controller.begin(InputPace::Immediate).unwrap();
        controller.publish_sharing(lease.generation, Session::ViewOnlyFixture, "test display");
        let before = controller.status().structured_content.unwrap();
        assert_eq!(before["status"], "sharing");
        assert_eq!(before["control_state"], "view_only");
        assert_eq!(before["emulate_human_navigation"], true);
        assert!(
            before["navigation_guidance"]
                .as_str()
                .unwrap()
                .contains("visible controls")
        );

        controller
            .model
            .lock()
            .unwrap()
            .set_emulate_human_navigation(false);
        let after = controller.status().structured_content.unwrap();
        assert_eq!(after["emulate_human_navigation"], false);
        assert!(
            after["navigation_guidance"]
                .as_str()
                .unwrap()
                .contains("efficient route")
        );
        for field in [
            "session_id",
            "control_enabled",
            "control_state",
            "control_revision",
            "supports_drag",
        ] {
            assert_eq!(before[field], after[field], "{field}");
        }
    }

    #[test]
    fn verified_model_envelope_cannot_be_dispatched_by_legacy_panel() {
        #[allow(dead_code)]
        #[derive(serde::Deserialize)]
        enum Legacy {
            Description,
            Natural(serde_json::Value),
        }
        let wire =
            serde_json::to_vec(&Request::VerifiedModel(Box::new(Request::Description))).unwrap();
        assert!(serde_json::from_slice::<Legacy>(&wire).is_err());
        let result = serde_json::from_slice::<Request>(&wire).unwrap();
        assert!(matches!(result, Request::VerifiedModel(child) if child.uses_model()));
    }

    #[test]
    fn legacy_oversized_panel_image_is_rejected_by_the_adapter() {
        let legacy = CallToolResult::success(vec![
            ContentBlock::image("A".repeat(16 * 1024 * 1024), "image/png"),
            ContentBlock::text(r#"{"source":"wayland","pipewire_node_id":42}"#),
        ]);
        let result = screenshot_on_wire(legacy).unwrap();
        assert_eq!(result.is_error, Some(true));
        assert!(
            result
                .content
                .iter()
                .all(|block| block.as_image().is_none())
        );
    }

    #[tokio::test]
    async fn partial_keyboard_reply_distinguishes_confirmed_prefix_and_missing_acknowledgement() {
        let (controller, session_id) = open_test_session();
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let app = SimulatedApp {
            fail_after: Some(crate::input::Event::Key('b' as i32, true)),
            ..Default::default()
        };
        let response = send_test_input(
            &controller,
            &app,
            Action::TypeText(crate::input::Text {
                expected_focus_ref: None,
                target_ref: None,
                session_id,
                frame_id: None,
                text: "abc".into(),
                idempotency_key: None,
            }),
            &mut socket,
        )
        .await;
        assert_eq!(*app.text.lock().unwrap(), "ab");
        assert_eq!(response["key_events_confirmed"], 1);
        assert_eq!(response["input_event_outcome_unknown"], true);
        assert_eq!(response["observe_before_retry"], true);
    }

    #[tokio::test]
    async fn cursor_displacement_or_expiry_during_arrival_check_prevents_activation() {
        for slow in [false, true] {
            let (controller, session_id) = open_test_session();
            let generation = controller.state.lock().unwrap().generation;
            if slow {
                controller
                    .state
                    .lock()
                    .unwrap()
                    .last_screenshot
                    .as_mut()
                    .unwrap()
                    .observed_at -= std::time::Duration::from_secs(29);
            }
            let (_peer, mut socket) = UnixStream::pair().unwrap();
            let app = SimulatedApp {
                arrival: Some(slow),
                ..Default::default()
            };
            let result = send_test_input(
                &controller,
                &app,
                Action::MoveAndClick(crate::input::Point {
                    session_id,
                    frame_id: "before-dialog".to_owned(),
                    x: 50,
                    y: 50,
                    verification_region: None,
                }),
                &mut socket,
            )
            .await;
            let events = app.events.lock().unwrap();
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, crate::input::Event::Move(_, _)))
            );
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, crate::input::Event::Button(..)))
            );
            assert_ne!(result["status"], "sent");
            if !slow {
                assert_eq!(controller.state.lock().unwrap().generation, generation);
            }
        }
    }

    #[tokio::test]
    async fn click_consumes_the_frame_even_if_acknowledgement_is_lost() {
        for lose_reply in [false, true] {
            let (controller, session_id) = open_test_session();
            let (_peer, mut socket) = UnixStream::pair().unwrap();
            let app = SimulatedApp {
                fail_after: lose_reply
                    .then_some(crate::input::Event::Button(PointerButton::Left, false)),
                ..Default::default()
            };
            let click = || {
                Action::Click(crate::input::Point {
                    session_id: session_id.clone(),
                    frame_id: "before-dialog".into(),
                    x: 50,
                    y: 50,
                    verification_region: None,
                })
            };
            let first = send_test_input(&controller, &app, click(), &mut socket).await;
            if lose_reply {
                assert_eq!(first["status"], "outcome_unknown");
                assert_eq!(first["observe_before_retry"], true);
            } else {
                assert_eq!(first["status"], "sent");
            }
            assert!(controller.state.lock().unwrap().last_screenshot.is_none());
            let second = send_test_input(&controller, &app, click(), &mut socket).await;
            assert_eq!(second["status"], "rejected_before_dispatch");
            assert_eq!(*app.counter.lock().unwrap(), 1);
            assert!(app.dialog_open.load(std::sync::atomic::Ordering::Relaxed));
        }
    }

    fn verified_test_request(session_id: String) -> crate::input::VerifiedClick {
        crate::input::VerifiedClick {
            point: crate::input::Point {
                session_id,
                frame_id: "before-dialog".into(),
                x: 50,
                y: 50,
                verification_region: None,
            },
            expected_result: crate::verification::click::ExpectedResult {
                control: ControlQuery {
                    name: "Preview".into(),
                    role: Some("button".into()),
                },
                timeout_ms: Some(300),
            },
        }
    }

    async fn verify_test_click<H>(
        controller: &Controller,
        app: &SimulatedApp,
        socket: &mut UnixStream,
        lookup: impl Fn(ControlQuery) -> H,
    ) -> serde_json::Value
    where
        H: Future<Output = Result<Vec<AccessibleControl>, String>>,
    {
        verify_scoped_test_click(controller, app, socket, |query| {
            let reply = lookup(query);
            async move { reply.await.map(observation) }
        })
        .await
    }

    async fn verify_scoped_test_click<H>(
        controller: &Controller,
        app: &SimulatedApp,
        socket: &mut UnixStream,
        lookup: impl Fn(ControlQuery) -> H,
    ) -> serde_json::Value
    where
        H: Future<Output = Result<ControlObservation, String>>,
    {
        let lease = {
            let state = controller.state.lock().unwrap();
            Lease {
                session_id: state.session_id.clone(),
                generation: state.generation,
                current: controller.generation.subscribe(),
            }
        };
        controller
            .input_action_observing(
                Action::MoveAndClickVerified(verified_test_request(lease.session_id.clone())),
                Ok(app),
                |needs_cursor| {
                    assert_eq!(
                        needs_cursor,
                        controller.state.lock().unwrap().input_pace != InputPace::Immediate
                    );
                    std::future::ready(Ok(FrameGeometry {
                        pixels: (100, 100),
                        cursor: None,
                    }))
                },
                || std::future::ready(test_capture()),
                lease,
                socket,
                lookup,
                |_, _| {
                    std::future::ready(Err(AccessibleTargetFailure::unavailable(
                        "This test uses a screenshot target.",
                    )))
                },
                None,
            )
            .await
            .structured_content
            .unwrap()
    }

    fn observation(controls: Vec<AccessibleControl>) -> ControlObservation {
        ControlObservation {
            window: EvidenceWindow { pid: 20, xid: 10 },
            controls,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_existing_control_in_the_newly_focused_app_cannot_verify_a_click() {
        let (controller, _) = open_test_session();
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let app = SimulatedApp::default();
        let response = verify_scoped_test_click(&controller, &app, &mut socket, |_| {
            let before = *app.counter.lock().unwrap() == 0;
            let observed = if before {
                observation(Vec::new())
            } else {
                ControlObservation {
                    window: EvidenceWindow { pid: 21, xid: 11 },
                    controls: vec![preview_control()],
                }
            };
            std::future::ready(Ok(observed))
        })
        .await;
        assert_eq!(response["input_dispatch"], "dispatched");
        assert_eq!(response["verification"]["status"], "unavailable");
        assert_eq!(response["observe_before_retry"], true);
    }

    #[tokio::test(start_paused = true)]
    async fn result_verification_requires_the_same_window_even_for_a_same_app_dialog() {
        let query = ControlQuery {
            name: "Preview".into(),
            role: Some("button".into()),
        };
        let baseline =
            check_click_result_absent(std::future::ready(Ok(observation(Vec::new()))), None)
                .await
                .unwrap();
        for after in [
            EvidenceWindow { pid: 21, xid: 11 },
            EvidenceWindow { pid: 20, xid: 11 },
            baseline,
        ] {
            let result =
                observe_click_result(query.clone(), Duration::from_millis(250), baseline, |_| {
                    std::future::ready(Ok(ControlObservation {
                        window: after,
                        controls: vec![preview_control()],
                    }))
                })
                .await;
            assert_eq!(
                matches!(result, Verification::Verified { .. }),
                after == baseline
            );
            if after != baseline {
                assert!(matches!(result, Verification::Unavailable { .. }));
            }
            let absent = ControlObservation {
                window: after,
                controls: Vec::new(),
            };
            assert_eq!(
                check_click_result_absent(std::future::ready(Ok(absent)), Some(baseline))
                    .await
                    .is_ok(),
                after == baseline
            );
        }
    }

    fn preview_control() -> AccessibleControl {
        AccessibleControl {
            name: "Preview".into(),
            role: "button".into(),
            state: crate::observation::ControlState::Enabled,
            bounds: crate::verification::Region {
                x: 10,
                y: 10,
                width: 50,
                height: 20,
            },
        }
    }

    fn test_accessible_target(object: &str) -> AccessibleTarget {
        let display = x11::Geometry {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        };
        AccessibleTarget {
            scope: x11::AccessibilityScope {
                focus: 10,
                xid: 10,
                pid: 20,
                monitor: display,
                window: display,
                content: None,
                frame: None,
                title: None,
                wm_frame: None,
            },
            checked: None,
            focused: None,
            matched: MatchedControl::for_test(preview_control(), object),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reference_checkbox_checks_before_motion_before_press_and_after_release() {
        let token = uuid::Uuid::new_v4().to_string();
        for (scenario, presses, status, verified) in [
            ("already", 0, "already_satisfied", "verified"),
            ("hover", 0, "already_satisfied", "verified"),
            ("normal", 1, "sent", "verified"),
            ("unchanged", 1, "sent", "timed_out"),
            ("mixed", 0, "unverifiable", "not_attempted"),
            ("recycled", 0, "stale_ref", "not_attempted"),
        ] {
            let controller = Controller::new();
            let lease = controller.begin(InputPace::Slow).unwrap();
            let app = SimulatedApp::default();
            let (_peer, mut socket) = UnixStream::pair().unwrap();
            let click =
                serde_json::from_value(json!({"session_id":lease.session_id, "target_ref":token,
                "transition":{"from":{"checked":false},"to":{"checked":true}}}))
                .unwrap();
            let output = controller
                .input_action_observing(
                    Action::ClickAccessible(click),
                    Ok(&app),
                    |_| {
                        std::future::ready(Ok(FrameGeometry {
                            pixels: (100, 100),
                            cursor: Some((1, 1)),
                        }))
                    },
                    || -> std::future::Ready<Result<(CaptureInfo, Vec<u8>)>> {
                        panic!("semantic capture")
                    },
                    lease,
                    &mut socket,
                    |_| std::future::ready(Err("unexpected named lookup".to_owned())),
                    |selector, arrived| {
                        let AccessibleClickTarget::Reference(value, _) = selector else {
                            panic!("reference expected")
                        };
                        assert_eq!(value, token);
                        if scenario == "recycled" && arrived {
                            return std::future::ready(Err(AccessibleTargetFailure::new(
                                "stale_ref",
                                "Row changed.",
                            )));
                        }
                        let mut target = test_accessible_target("/checkbox");
                        target.matched.control.role = "check_box".into();
                        target.checked = (scenario != "mixed").then(|| {
                            scenario == "already"
                                || (scenario == "hover" && arrived)
                                || (scenario == "normal" && *app.counter.lock().unwrap() > 0)
                        });
                        std::future::ready(Ok(target))
                    },
                    None,
                )
                .await
                .structured_content
                .unwrap();
            assert_eq!(output["status"], status, "{scenario}: {output}");
            assert_eq!(
                output["verification"]["status"], verified,
                "{scenario}: {output}"
            );
            assert_eq!(*app.counter.lock().unwrap(), presses, "{scenario}");
            if presses == 0 {
                assert_eq!(output["input_dispatch"], "not_dispatched");
            }
            if scenario == "hover" {
                assert_eq!(output["pointer_motion"], "dispatched");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn targeted_typing_stops_at_the_first_unit_after_field_focus_loss() {
        let controller = Controller::new();
        let lease = controller.begin(InputPace::Slow).unwrap();
        controller.state.lock().unwrap().needs_observation = true;
        let app = SimulatedApp::default();
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let text = serde_json::from_value(
            json!({"session_id":lease.session_id, "target_ref":uuid::Uuid::new_v4().to_string(),
            "idempotency_key":"typing-1","text":"abc"}),
        )
        .unwrap();
        let result = controller
            .input_action_observing(
                Action::TypeText(text),
                Ok(&app),
                |_| std::future::ready(Err(anyhow::anyhow!("unexpected geometry"))),
                || -> std::future::Ready<Result<(CaptureInfo, Vec<u8>)>> {
                    panic!("semantic capture")
                },
                lease,
                &mut socket,
                |_| std::future::ready(Err("unexpected named lookup".to_owned())),
                |selector, _| {
                    assert!(matches!(
                        selector,
                        AccessibleClickTarget::Reference(_, ReferenceUse::Type)
                    ));
                    std::future::ready(if app.text.lock().unwrap().is_empty() {
                        Ok(test_accessible_target("/field"))
                    } else {
                        Err(AccessibleTargetFailure::new(
                            "unfocused",
                            "Field focus changed",
                        ))
                    })
                },
                None,
            )
            .await
            .structured_content
            .unwrap();
        assert_eq!(*app.text.lock().unwrap(), "a");
        assert_eq!(result["key_events_confirmed"], 1);
        assert_eq!(result["input_event_outcome_unknown"], false);
        assert_eq!(result["reason_code"], "unfocused");
        assert_eq!(
            app.events.lock().unwrap().as_slice(),
            [Event::Key(97, true), Event::Key(97, false)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn targeted_typing_releases_input_on_interrupted_native_call_and_honors_existing_holds() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct PendingKey {
            submitted: tokio::sync::Notify,
            modifier_down: AtomicBool,
        }
        impl crate::input::Sink for &PendingKey {
            async fn send(&self, event: Event) -> Result<()> {
                assert_eq!(event, Event::Key(65, true));
                self.modifier_down.store(true, Ordering::SeqCst);
                self.submitted.notify_one();
                std::future::pending().await
            }
            async fn release(&self, event: Event) -> Result<()> {
                assert_eq!(event, Event::Key(65, true));
                assert!(self.modifier_down.swap(false, Ordering::SeqCst));
                Ok(())
            }
        }
        for independent_hold in [false, true] {
            let controller = Controller::new();
            let lease = controller.begin(InputPace::Slow).unwrap();
            let generation = lease.generation;
            controller.key_hold_active.send_replace(independent_hold);
            let sink = PendingKey {
                submitted: tokio::sync::Notify::new(),
                modifier_down: AtomicBool::new(false),
            };
            let (_peer, mut socket) = UnixStream::pair().unwrap();
            let text = serde_json::from_value(json!({"session_id":lease.session_id, "target_ref":uuid::Uuid::new_v4().to_string(), "text":"ABC"})).unwrap();
            let request = controller.input_action_observing(
                Action::TypeText(text),
                Ok(&sink),
                |_| std::future::ready(Err(anyhow::anyhow!("unexpected geometry"))),
                || -> std::future::Ready<Result<(CaptureInfo, Vec<u8>)>> {
                    panic!("semantic capture")
                },
                lease,
                &mut socket,
                |_| std::future::ready(Err("unexpected named lookup".to_owned())),
                |_, _| {
                    assert!(!independent_hold);
                    std::future::ready(Ok(test_accessible_target("/field")))
                },
                None,
            );
            tokio::pin!(request);
            if !independent_hold {
                tokio::select! {
                    _ = &mut request => panic!("native event should be in flight"),
                    _ = sink.submitted.notified() => controller.activity(generation,"active"),
                }
            }
            let response = request.await.structured_content.unwrap();
            assert_eq!(response["input_event_outcome_unknown"], !independent_hold);
            assert_eq!(response["key_events_confirmed"], 0);
            assert!(!sink.modifier_down.load(Ordering::SeqCst));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn accessible_click_observes_its_target_live_and_uses_the_selected_pace() {
        use crate::input::{AccessibleClick, Event};

        for pace in [
            InputPace::Immediate,
            InputPace::Natural,
            InputPace::NaturalFast,
            InputPace::Slow,
        ] {
            let controller = Controller::new();
            let lease = controller.begin(pace).unwrap();
            controller.state.lock().unwrap().needs_observation = true;
            let request = AccessibleClick {
                expected_focus_ref: None,
                target_ref: None,
                transition: None,
                window_frame_id: None,
                session_id: lease.session_id.clone(),
                _image_result: (),
                control: Some(ControlQuery {
                    name: "Preview".into(),
                    role: Some("button".into()),
                }),
                expected_result: (pace == InputPace::Slow).then(|| {
                    crate::verification::click::ExpectedResult {
                        control: ControlQuery {
                            name: "Opened".into(),
                            role: None,
                        },
                        timeout_ms: Some(300),
                    }
                }),
            };
            let (_peer, mut socket) = UnixStream::pair().unwrap();
            let app = SimulatedApp::default();
            let checks = std::cell::Cell::new(0);
            let result_checks = std::cell::Cell::new(0);
            let reply = controller
                .input_action_observing(
                    Action::ClickAccessible(request),
                    Ok(&app),
                    |needs_cursor| {
                        assert_eq!(needs_cursor, pace != InputPace::Immediate);
                        std::future::ready(Ok(FrameGeometry {
                            pixels: (100, 100),
                            cursor: Some((1, 1)),
                        }))
                    },
                    || -> std::future::Ready<Result<(CaptureInfo, Vec<u8>)>> {
                        panic!("An accessible click must not capture a screenshot")
                    },
                    lease,
                    &mut socket,
                    |query| {
                        assert_eq!(query.name, "Opened");
                        assert_eq!(pace, InputPace::Slow);
                        let check = result_checks.get();
                        result_checks.set(check + 1);
                        let events = app.events.lock().unwrap();
                        std::future::ready(Ok(observation(match check {
                            0 => {
                                assert!(events.is_empty());
                                Vec::new()
                            }
                            1 => {
                                assert_eq!(events.last(), Some(&Event::Move(35.5, 20.5)));
                                Vec::new()
                            }
                            _ => {
                                assert_eq!(
                                    events.last(),
                                    Some(&Event::Button(PointerButton::Left, false))
                                );
                                vec![AccessibleControl {
                                    name: "Opened".into(),
                                    ..preview_control()
                                }]
                            }
                        })))
                    },
                    |selector, pointer_arrived| {
                        match selector {
                            AccessibleClickTarget::Reference(..) => panic!("unexpected reference"),
                            AccessibleClickTarget::Control(query) => {
                                assert_eq!(query.name, "Preview")
                            }
                        }
                        let events = app.events.lock().unwrap();
                        let check = checks.get();
                        checks.set(check + 1);
                        assert_eq!(pointer_arrived, check == 1);
                        if pointer_arrived {
                            assert_eq!(events.last(), Some(&Event::Move(35.5, 20.5)));
                            assert_eq!(events.len() == 1, pace == InputPace::Immediate);
                        } else {
                            assert!(events.is_empty());
                        }
                        std::future::ready(Ok(test_accessible_target("/preview")))
                    },
                    None,
                )
                .await;
            let reply = reply.structured_content.unwrap();
            assert_eq!(reply["status"], "sent");
            assert_eq!(reply["input_dispatch"], "dispatched");
            assert_eq!(reply["source"], "accessibility");
            assert_eq!(checks.get(), 2);
            if pace == InputPace::Slow {
                assert_eq!(result_checks.get(), 3);
                assert_eq!(reply["verification"]["status"], "verified");
            } else {
                assert_eq!(result_checks.get(), 0);
            }
            let events = app.events.lock().unwrap();
            assert_eq!(
                events[events.len() - 2..],
                [
                    Event::Button(PointerButton::Left, true),
                    Event::Button(PointerButton::Left, false)
                ]
            );
            let state = controller.state.lock().unwrap();
            assert!(state.last_screenshot.is_none());
            assert!(state.needs_observation);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn scoped_accessible_click_rejects_stale_or_different_native_focus_before_motion() {
        use crate::input::{AccessibleClick, KeyboardFocus};

        for (window, leaf, invalidated, send) in [
            (10, 10, true, false),
            (11, 10, false, false),
            (10, 11, false, false),
            (10, 10, false, true),
        ] {
            let controller = Controller::new();
            let lease = controller.begin(InputPace::Immediate).unwrap();
            let token = {
                let mut state = controller.state.lock().unwrap();
                let token = state.remember_keyboard_focus(
                    KeyboardFocus {
                        leaf,
                        managed_window: Some(window),
                    },
                    std::time::Instant::now(),
                    None,
                );
                if invalidated {
                    state.input_revision += 1;
                }
                token
            };
            let action = Action::ClickAccessible(AccessibleClick {
                session_id: lease.session_id.clone(),
                control: Some(ControlQuery {
                    name: "Preview".into(),
                    role: Some("button".into()),
                }),
                window_frame_id: Some(token),
                _image_result: (),
                target_ref: None,
                transition: None,
                expected_result: None,
                expected_focus_ref: None,
            });
            let (_peer, mut socket) = UnixStream::pair().unwrap();
            let app = SimulatedApp::default();
            let lookups = std::cell::Cell::new(0);
            let response = controller
                .input_action_observing(
                    action,
                    Ok(&app),
                    |_| {
                        assert!(
                            send,
                            "a rejected click must stop before requesting geometry"
                        );
                        std::future::ready(Ok(FrameGeometry {
                            pixels: (100, 100),
                            cursor: None,
                        }))
                    },
                    || std::future::ready(test_capture()),
                    lease,
                    &mut socket,
                    |_| std::future::ready(Err("unexpected result lookup".into())),
                    |selector, arrived| {
                        assert!(matches!(selector, AccessibleClickTarget::Control(_)));
                        assert_eq!(arrived, lookups.get() == 1);
                        lookups.set(lookups.get() + 1);
                        std::future::ready(Ok(test_accessible_target("/preview")))
                    },
                    None,
                )
                .await
                .structured_content
                .unwrap();
            if send {
                assert_eq!(lookups.get(), 2);
                assert_eq!(response["status"], "sent");
                assert_eq!(*app.counter.lock().unwrap(), 1);
            } else {
                assert_eq!(lookups.get(), usize::from(!invalidated));
                assert_eq!(response["status"], "rejected_before_dispatch");
                assert_eq!(response["pointer_motion"], "not_dispatched");
                assert!(app.events.lock().unwrap().is_empty());
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn accessible_click_does_not_activate_a_replacement_or_ambiguous_target() {
        use crate::input::{AccessibleClick, Event};

        for (initial_ambiguity, choices_verified) in [(true, false), (true, true), (false, false)] {
            let candidates = vec![
                json!({"ref":"work", "groups":["Work"]}),
                json!({"ref":"personal", "groups":["Personal"]}),
            ];
            let (controller, session_id) = open_test_session();
            let generation = controller.state.lock().unwrap().generation;
            let request = Action::ClickAccessible(AccessibleClick {
                expected_focus_ref: None,
                target_ref: None,
                transition: None,
                window_frame_id: None,
                session_id: session_id.clone(),
                control: Some(ControlQuery {
                    name: "Preview".into(),
                    role: Some("button".into()),
                }),
                _image_result: (),
                expected_result: None,
            });
            let lease = Lease {
                generation,
                session_id,
                current: controller.generation.subscribe(),
            };
            let (_peer, mut socket) = UnixStream::pair().unwrap();
            let app = SimulatedApp::default();
            let reply = controller
                .input_action_observing(
                    request,
                    Ok(&app),
                    |_| {
                        std::future::ready(Ok(FrameGeometry {
                            pixels: (100, 100),
                            cursor: None,
                        }))
                    },
                    || -> std::future::Ready<Result<(CaptureInfo, Vec<u8>)>> {
                        panic!("An accessible click must not capture a screenshot")
                    },
                    lease,
                    &mut socket,
                    |_| -> std::future::Ready<Result<ControlObservation, String>> {
                        panic!("No click result was requested")
                    },
                    |_, pointer_arrived| {
                        std::future::ready(if initial_ambiguity {
                            assert!(!pointer_arrived);
                            let mut failure =
                                AccessibleTargetFailure::new("ambiguous", "Multiple matches");
                            if choices_verified {
                                failure.candidates = candidates.clone();
                            }
                            Err(failure)
                        } else if pointer_arrived {
                            Ok(test_accessible_target("/replacement"))
                        } else {
                            Ok(test_accessible_target("/original"))
                        })
                    },
                    None,
                )
                .await;
            assert_eq!(reply.is_error, Some(true));
            let reply = reply.structured_content.unwrap();
            if choices_verified {
                assert_eq!(reply["candidates"], json!(candidates));
                assert!(
                    reply["next_action"]
                        .as_str()
                        .unwrap()
                        .contains("target_ref")
                );
            } else {
                assert!(reply.get("candidates").is_none());
            }
            assert_eq!(
                reply["status"],
                if initial_ambiguity {
                    "ambiguous"
                } else {
                    "unavailable"
                }
            );
            assert_eq!(reply["input_dispatch"], "not_dispatched");
            assert_eq!(reply["screenshot_fallback"], !initial_ambiguity);
            let events = app.events.lock().unwrap();
            if initial_ambiguity {
                assert!(events.is_empty());
            } else {
                assert_eq!(*events, [Event::Move(35.5, 20.5)]);
            }
            let state = controller.state.lock().unwrap();
            assert_eq!(state.generation, generation);
            assert_eq!(state.last_screenshot.is_some(), initial_ambiguity);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn verified_click_uses_a_new_unique_result_after_button_release() {
        let (controller, _) = open_test_session();
        controller.state.lock().unwrap().input_pace = InputPace::Slow;
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let app = SimulatedApp::default();
        let scans = std::cell::Cell::new(0);
        let result = verify_test_click(&controller, &app, &mut socket, |query| {
            assert_eq!(query.name, "Preview");
            let scan = scans.get();
            scans.set(scan + 1);
            assert_eq!(*app.counter.lock().unwrap(), usize::from(scan >= 2));
            std::future::ready(Ok(match scan {
                0 | 1 => Vec::new(),
                2 => vec![preview_control(), preview_control()],
                _ => vec![preview_control()],
            }))
        })
        .await;
        assert_eq!(result["status"], "sent");
        assert_eq!(result["input_dispatch"], "dispatched");
        assert_eq!(result["verification"]["status"], "verified");
        assert_eq!(result["verification"]["source"], "accessibility");
        assert_eq!(result["verification"]["control"]["name"], "Preview");
        assert_eq!(scans.get(), 4);
        assert_eq!(
            *app.events.lock().unwrap(),
            [
                crate::input::Event::Move(50.5, 50.5),
                crate::input::Event::Button(PointerButton::Left, true),
                crate::input::Event::Button(PointerButton::Left, false),
            ]
        );
        assert!(controller.state.lock().unwrap().last_screenshot.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn verified_paced_click_rechecks_hover_and_observes_after_release() {
        use crate::input::Event;

        enum HoverEffect {
            None,
            TargetChanged,
            PreviewAppeared,
        }

        for hover in [
            HoverEffect::None,
            HoverEffect::TargetChanged,
            HoverEffect::PreviewAppeared,
        ] {
            let (controller, session_id) = open_test_session();
            let generation = {
                let mut state = controller.state.lock().unwrap();
                state.input_pace = InputPace::Natural;
                state.generation
            };
            let lease = Lease {
                session_id: session_id.clone(),
                generation,
                current: controller.generation.subscribe(),
            };
            let (_peer, mut socket) = UnixStream::pair().unwrap();
            let app = SimulatedApp::default();
            let captures = std::cell::RefCell::new(Vec::new());
            let scans = std::cell::RefCell::new(Vec::new());
            let result = controller
                .input_action_observing(
                    Action::ClickVerified(verified_test_request(session_id)),
                    Ok(&app),
                    |needs_cursor| {
                        assert!(needs_cursor);
                        std::future::ready(Ok(FrameGeometry {
                            pixels: (100, 100),
                            cursor: Some((1, 1)),
                        }))
                    },
                    || {
                        let mut capture = test_capture().unwrap();
                        let event_count = app.events.lock().unwrap().len();
                        captures.borrow_mut().push(event_count);
                        if event_count > 0 && matches!(hover, HoverEffect::TargetChanged) {
                            let image = image::RgbImage::new(100, 100);
                            let mut encoded = std::io::Cursor::new(Vec::new());
                            image
                                .write_to(&mut encoded, image::ImageFormat::Png)
                                .unwrap();
                            capture.1 = encoded.into_inner();
                        }
                        std::future::ready(Ok(capture))
                    },
                    lease,
                    &mut socket,
                    |query| {
                        assert_eq!(query.name, "Preview");
                        let mut scans = scans.borrow_mut();
                        scans.push(app.events.lock().unwrap().len());
                        let visible = scans.len() == 3
                            || (scans.len() == 2 && matches!(hover, HoverEffect::PreviewAppeared));
                        std::future::ready(Ok(observation(if visible {
                            vec![preview_control()]
                        } else {
                            Vec::new()
                        })))
                    },
                    |_, _| {
                        std::future::ready(Err(AccessibleTargetFailure::unavailable(
                            "This test uses a screenshot target.",
                        )))
                    },
                    None,
                )
                .await
                .structured_content
                .unwrap();
            assert_eq!(controller.state.lock().unwrap().generation, generation);
            assert!(controller.state.lock().unwrap().last_screenshot.is_none());
            let events = app.events.lock().unwrap();
            let (moves, buttons) = events.split_at(
                events
                    .iter()
                    .take_while(|event| matches!(event, Event::Move(_, _)))
                    .count(),
            );
            assert!(
                moves.len() > 1,
                "Natural pace should travel from the current pointer position"
            );
            assert_eq!(moves.last(), Some(&Event::Move(50.5, 50.5)));
            if matches!(hover, HoverEffect::None) {
                assert_eq!(result["input_dispatch"], "dispatched");
                assert_eq!(result["verification"]["status"], "verified");
                assert_eq!(result["verification"]["control"]["name"], "Preview");
                assert_eq!(
                    buttons,
                    [
                        Event::Button(PointerButton::Left, true),
                        Event::Button(PointerButton::Left, false)
                    ]
                );
                assert_eq!(*scans.borrow(), [0, moves.len(), events.len()]);
            } else {
                assert_eq!(result["input_dispatch"], "not_dispatched");
                assert_eq!(result["verification"]["status"], "not_attempted");
                assert_eq!(result["observe_before_retry"], true);
                assert!(buttons.is_empty());
                assert_eq!(*scans.borrow(), [0, moves.len()]);
            }
            if matches!(hover, HoverEffect::PreviewAppeared) {
                assert_eq!(*captures.borrow(), [0]);
            } else {
                assert_eq!(*captures.borrow(), [0, moves.len()]);
            }
        }
    }

    #[tokio::test]
    async fn verified_click_rejects_an_existing_control_or_unavailable_baseline() {
        for baseline_available in [true, false] {
            let (controller, _) = open_test_session();
            let (_peer, mut socket) = UnixStream::pair().unwrap();
            let app = SimulatedApp::default();
            let result = verify_test_click(&controller, &app, &mut socket, |_| {
                std::future::ready(if baseline_available {
                    Ok(vec![preview_control()])
                } else {
                    Err("Accessibility data unavailable".into())
                })
            })
            .await;
            assert_eq!(result["status"], "rejected_before_dispatch");
            assert_eq!(result["input_dispatch"], "not_dispatched");
            assert_eq!(result["verification"]["status"], "not_attempted");
            assert_eq!(*app.counter.lock().unwrap(), 0);
            assert!(controller.state.lock().unwrap().last_screenshot.is_some());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn verified_click_times_out_without_retrying_input() {
        let (controller, _) = open_test_session();
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let generation = controller.state.lock().unwrap().generation;
        let app = SimulatedApp::default();
        let result = verify_test_click(&controller, &app, &mut socket, |_| {
            std::future::ready(Ok(Vec::new()))
        })
        .await;
        assert_eq!(result["status"], "sent");
        assert_eq!(result["input_dispatch"], "dispatched");
        assert_eq!(result["verification"]["status"], "timed_out");
        assert_eq!(result["observe_before_retry"], true);
        assert_eq!(*app.counter.lock().unwrap(), 1);
        assert_eq!(controller.state.lock().unwrap().generation, generation);
    }

    #[tokio::test]
    async fn verified_click_discards_evidence_after_local_activity_or_revocation() {
        for revoke in [false, true] {
            let (controller, _) = open_test_session();
            let (_peer, mut socket) = UnixStream::pair().unwrap();
            let generation = controller.state.lock().unwrap().generation;
            let app = SimulatedApp::default();
            let result = verify_test_click(&controller, &app, &mut socket, |_| async {
                if *app.counter.lock().unwrap() == 0 {
                    return Ok(Vec::new());
                }
                if revoke {
                    controller.revoke(Some(generation), "Test revocation");
                } else {
                    controller.activity(generation, "active");
                }
                Ok(vec![preview_control()])
            })
            .await;
            assert_eq!(result["input_dispatch"], "dispatched");
            assert_eq!(result["verification"]["status"], "interrupted");
            assert!(result["verification"].get("control").is_none());
            assert_eq!(*app.counter.lock().unwrap(), 1);
        }
    }

    #[tokio::test]
    async fn verified_click_stops_waiting_when_the_client_disconnects() {
        let (controller, _) = open_test_session();
        let (peer, mut socket) = UnixStream::pair().unwrap();
        let peer = std::cell::RefCell::new(Some(peer));
        let app = SimulatedApp::default();
        let result = verify_test_click(&controller, &app, &mut socket, |_| async {
            if *app.counter.lock().unwrap() == 0 {
                return Ok(Vec::new());
            }
            drop(
                peer.borrow_mut()
                    .take()
                    .expect("only one post-click lookup"),
            );
            std::future::pending().await
        })
        .await;
        assert_eq!(result["input_dispatch"], "dispatched");
        assert_eq!(result["verification"]["status"], "interrupted");
        assert_eq!(*app.counter.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn verified_click_does_not_observe_after_an_uncertain_click() {
        let (controller, _) = open_test_session();
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let app = SimulatedApp {
            fail_after: Some(crate::input::Event::Button(PointerButton::Left, false)),
            ..Default::default()
        };
        let result = verify_test_click(&controller, &app, &mut socket, |_| {
            assert_eq!(*app.counter.lock().unwrap(), 0);
            std::future::ready(Ok(Vec::new()))
        })
        .await;
        assert_eq!(result["status"], "outcome_unknown");
        assert_eq!(result["input_dispatch"], "unknown");
        assert_eq!(result["verification"]["status"], "not_attempted");
        assert_eq!(*app.counter.lock().unwrap(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn layout_change_during_pointer_travel_stops_before_button_down() {
        use crate::input::{Event, Sink};
        struct LayoutChange<'a> {
            controller: &'a Controller,
            generation: u64,
            delivered: &'a Mutex<Vec<Event>>,
        }
        impl Sink for LayoutChange<'_> {
            async fn send(&self, event: Event) -> Result<()> {
                self.delivered.lock().unwrap().push(event);
                self.controller
                    .revoke(Some(self.generation), "Monitor layout changed");
                Ok(())
            }
        }
        let controller = Controller::new();
        let lease = controller.begin(InputPace::Natural).unwrap();
        let delivered = Mutex::new(Vec::new());
        let sink = LayoutChange {
            controller: &controller,
            generation: lease.generation,
            delivered: &delivered,
        };
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let id = "test-layout";
        let image = image::RgbImage::new(1000, 700);
        let mut encoded = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let png = encoded.into_inner();
        let mut info = CaptureInfo::test_frame(id, (1000, 700));
        info.logical_size = Some((800, 560));
        controller.state.lock().unwrap().last_screenshot = Some(FrameTarget {
            id: id.into(),
            png: Arc::from(png.clone()),
            focus: None,
            pixels: (1000, 700),
            logical: Some((800, 560)),
            observed_at: std::time::Instant::now(),
        });
        let action = Action::Click(crate::input::Point {
            session_id: lease.session_id.clone(),
            frame_id: id.into(),
            verification_region: None,
            x: 955,
            y: 600,
        });
        let geometry = |_| {
            std::future::ready(Ok(FrameGeometry {
                pixels: (1000, 700),
                cursor: Some((0, 0)),
            }))
        };
        let response = controller
            .input_action(
                action,
                Ok(sink),
                geometry,
                || std::future::ready(Ok((info.clone(), png.clone()))),
                lease,
                &mut socket,
                None,
            )
            .await;
        let response = response.structured_content.unwrap();
        assert_eq!(response["status"], "not_activated");
        assert_eq!(response["input_dispatch"], "not_dispatched");
        assert_eq!(response["pointer_motion"], "dispatched");
        let events = delivered.lock().unwrap();
        assert!(matches!(events.as_slice(), [Event::Move(x, y)] if *x < 700.0 && *y < 450.0));
        assert!(controller.state.lock().unwrap().last_screenshot.is_none());
    }

    #[tokio::test]
    async fn coordinate_click_checks_its_region_before_and_after_pointer_motion() {
        let control = crate::verification::Region {
            x: 20,
            y: 41,
            width: 60,
            height: 18,
        };
        for (region, change, first_changed_capture, expected) in [
            (None, None, 0, "sent"),
            (None, Some((10, 50)), 0, "rejected_before_dispatch"),
            (Some(control), Some((10, 50)), 0, "sent"),
            (Some(control), Some((10, 50)), 1, "sent"),
            // Inside the enclosing bounds but outside both guarded rectangles.
            (Some(control), Some((26, 39)), 0, "sent"),
            (Some(control), Some((26, 39)), 1, "sent"),
            (Some(control), Some((26, 47)), 0, "rejected_before_dispatch"),
            (Some(control), Some((26, 47)), 1, "not_activated"),
            (Some(control), Some((50, 39)), 1, "not_activated"),
        ] {
            let (controller, session_id) = open_test_session();
            let state = controller.state.lock().unwrap();
            let lease = Lease {
                session_id: session_id.clone(),
                generation: state.generation,
                current: controller.generation.subscribe(),
            };
            drop(state);
            let app = SimulatedApp::default();
            let (_peer, mut socket) = UnixStream::pair().unwrap();
            let (info, original_png) = test_capture().unwrap();
            let captures = std::cell::Cell::new(0);
            controller.state.lock().unwrap().input_pace = InputPace::Natural;
            let mut changed_png = original_png.clone();
            if let Some((x, y)) = change {
                let mut image = image::load_from_memory(&original_png).unwrap().to_rgb8();
                image.put_pixel(x, y, image::Rgb([0, 0, 0]));
                let mut encoded = std::io::Cursor::new(Vec::new());
                image
                    .write_to(&mut encoded, image::ImageFormat::Png)
                    .unwrap();
                changed_png = encoded.into_inner();
            }
            let click = Action::Click(crate::input::Point {
                session_id,
                frame_id: "before-dialog".into(),
                x: 50,
                y: 50,
                verification_region: region,
            });
            let result = controller
                .input_action(
                    click,
                    Ok(&app),
                    |_| {
                        std::future::ready(Ok(FrameGeometry {
                            pixels: (100, 100),
                            cursor: None,
                        }))
                    },
                    || {
                        let n = captures.get();
                        captures.set(n + 1);
                        let frame = if n >= first_changed_capture {
                            &changed_png
                        } else {
                            &original_png
                        };
                        std::future::ready(Ok((info.clone(), frame.clone())))
                    },
                    lease,
                    &mut socket,
                    None,
                )
                .await
                .structured_content
                .unwrap();
            assert_eq!(result["status"], expected, "{result}");
            if expected == "rejected_before_dispatch" {
                assert!(
                    result["message"]
                        .as_str()
                        .unwrap()
                        .contains("Target area changed")
                );
            } else if expected == "not_activated" {
                assert_eq!(result["input_dispatch"], "not_dispatched");
                assert_eq!(result["pointer_motion"], "dispatched");
            }
            let expected_clicks = usize::from(expected == "sent");
            assert_eq!(*app.counter.lock().unwrap(), expected_clicks);
            let events = app.events.lock().unwrap();
            let presses = events
                .iter()
                .filter(|event| {
                    matches!(
                        event,
                        crate::input::Event::Button(PointerButton::Left, true)
                    )
                })
                .count();
            assert_eq!(presses, expected_clicks);
            if expected == "rejected_before_dispatch" {
                assert!(events.is_empty());
            }
            assert_eq!(
                captures.get(),
                if expected == "rejected_before_dispatch" {
                    1
                } else {
                    2
                }
            );
            assert!(controller.state.lock().unwrap().last_screenshot.is_none());
        }
    }

    #[tokio::test]
    async fn interrupted_typing_reports_partial_delivery_and_invalidates_the_pointer_frame() {
        let (controller, session_id) = open_test_session();
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let app = SimulatedApp {
            fail_after: Some(crate::input::Event::Key('b' as i32, true)),
            ..Default::default()
        };
        let action = Action::TypeText(crate::input::Text {
            expected_focus_ref: None,
            target_ref: None,
            session_id,
            frame_id: None,
            text: "abc".into(),
            idempotency_key: None,
        });
        let result = send_test_input(&controller, &app, action, &mut socket).await;
        assert_eq!(result["status"], "outcome_unknown");
        assert_eq!(result["observe_before_retry"], true);
        assert_eq!(*app.text.lock().unwrap(), "ab");
        assert!(controller.state.lock().unwrap().last_screenshot.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn control_session_uses_the_selected_input_pace_and_stops_on_revocation() {
        let controller = Controller::new();
        let lease = controller.begin(InputPace::Slow).unwrap();
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let app = SimulatedApp::default();
        let action = Action::TypeText(crate::input::Text {
            expected_focus_ref: None,
            target_ref: None,
            session_id: lease.session_id,
            frame_id: None,
            text: "abc".into(),
            idempotency_key: None,
        });
        let input = send_test_input(&controller, &app, action, &mut socket);
        let stop = async {
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            controller.revoke(Some(lease.generation), "Physical key");
        };
        let (result, ()) = tokio::join!(input, stop);
        assert_eq!(result["status"], "outcome_unknown");
        assert_eq!(result["observe_before_retry"], true);
        assert_eq!(*app.text.lock().unwrap(), "a");
    }

    #[tokio::test(start_paused = true)]
    async fn physical_handoff_interrupts_typing_and_requires_a_new_observation() {
        let controller = Controller::new();
        let mut lease = controller.begin(InputPace::Slow).unwrap();
        let old = lease.session_id.clone();
        let action = |session_id: &str| {
            Action::TypeText(crate::input::Text {
                expected_focus_ref: None,
                target_ref: None,
                session_id: session_id.into(),
                frame_id: None,
                text: "abc".into(),
                idempotency_key: None,
            })
        };
        let app = SimulatedApp::default();
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let takeover = async {
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            controller.activity(lease.generation, "held");
        };
        let (result, ()) = tokio::join!(
            send_test_input(&controller, &app, action(&old), &mut socket),
            takeover
        );
        assert_eq!(result["status"], "outcome_unknown");
        assert_eq!(*app.text.lock().unwrap(), "a");
        assert!(
            !lease.current.has_changed().unwrap(),
            "capture grant must survive takeover"
        );
        controller.activity(lease.generation, "idle");
        lease.session_id = controller.state.lock().unwrap().session_id.clone();
        let refused =
            send_test_input(&controller, &app, action(&lease.session_id), &mut socket).await;
        assert!(
            refused["message"]
                .as_str()
                .unwrap()
                .contains("fresh screenshot")
        );
        controller
            .deliver_screenshot(&mut lease, &mut socket, std::future::ready(test_capture()))
            .await
            .unwrap();
        let stale = send_test_input(&controller, &app, action(&old), &mut socket).await;
        assert_eq!(stale["status"], "rejected_before_dispatch");
        let new_action =
            send_test_input(&controller, &app, action(&lease.session_id), &mut socket).await;
        assert_eq!(new_action["status"], "sent");
        assert_eq!(*app.text.lock().unwrap(), "aabc");
    }

    #[tokio::test]
    async fn cancellation_before_dispatch_preserves_the_frame_and_reports_rejection() {
        let (controller, session_id) = open_test_session();
        let (peer, mut socket) = UnixStream::pair().unwrap();
        drop(peer);
        socket.readable().await.unwrap();
        let app = SimulatedApp::default();
        let action = Action::TypeText(crate::input::Text {
            expected_focus_ref: None,
            target_ref: None,
            session_id,
            frame_id: None,
            text: "abc".into(),
            idempotency_key: None,
        });
        let result = send_test_input(&controller, &app, action, &mut socket).await;
        assert_eq!(result["status"], "rejected_before_dispatch");
        assert_eq!(result["observe_before_retry"], false);
        assert!(app.text.lock().unwrap().is_empty());
        assert!(controller.state.lock().unwrap().last_screenshot.is_some());
    }

    #[test]
    fn late_screenshot_preserves_more_recent_keyboard_observation() {
        let controller = Controller::new();
        let lease = controller.begin(InputPace::Immediate).unwrap();
        let inspected = std::time::Instant::now();
        let (control_revision, input_revision) = {
            let mut state = controller.state.lock().unwrap();
            state.keyboard_observation = Some(KeyboardObservation {
                focused_ref: None,
                token: "inspection".into(),
                session_id: lease.session_id.clone(),
                input_revision: state.input_revision,
                observed_at: inspected,
                focus: crate::input::KeyboardFocus {
                    leaf: 42,
                    managed_window: Some(40),
                },
            });
            (*controller.control_revision.borrow(), state.input_revision)
        };
        for (captured, should_survive) in [
            (inspected - Duration::from_secs(1), true),
            (inspected + Duration::from_secs(1), false),
        ] {
            let target = FrameTarget {
                id: "capture".into(),
                pixels: (1, 1),
                logical: None,
                observed_at: captured,
                png: Arc::from([]),
                focus: Some(42),
            };
            controller.remember_screenshot(&lease, control_revision, input_revision, target);
            let state = controller.state.lock().unwrap();
            assert_eq!(state.keyboard_observation.is_some(), should_survive);
            assert!(state.last_screenshot.is_some());
        }
    }

    #[tokio::test]
    async fn x11_keyboard_requires_and_consumes_the_focused_frame() {
        use crate::input::{Event, InputPlan, Sink};
        #[derive(Default)]
        struct FrameBoundKeyboard(Mutex<Vec<Event>>);
        impl Sink for &FrameBoundKeyboard {
            fn requires_keyboard_frame(&self) -> bool {
                true
            }
            async fn prepare(
                &self,
                _: &InputPlan,
                focus: Option<crate::input::KeyboardFocus>,
            ) -> Result<()> {
                ensure!(
                    focus.is_some_and(|f| f.leaf == 42),
                    "Missing focused window"
                );
                Ok(())
            }
            async fn send(&self, event: Event) -> Result<()> {
                self.0.lock().unwrap().push(event);
                Ok(())
            }
        }

        let (controller, session_id) = open_test_session();
        let frame_id = {
            let mut state = controller.state.lock().unwrap();
            let frame = state.last_screenshot.as_mut().unwrap();
            frame.focus = Some(42);
            frame.id.clone()
        };
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let keyboard = FrameBoundKeyboard::default();
        for (supplied, expected) in [
            (None, "rejected_before_dispatch"),
            (Some("old"), "rejected_before_dispatch"),
            (Some(frame_id.as_str()), "sent"),
            (Some(frame_id.as_str()), "rejected_before_dispatch"),
            (Some("expired"), "rejected_before_dispatch"),
            (Some("other-grant"), "rejected_before_dispatch"),
            (Some("other-window"), "rejected_before_dispatch"),
            (Some("semantic"), "sent"),
            (Some("semantic"), "rejected_before_dispatch"),
        ] {
            if let Some(token @ ("expired" | "other-grant" | "other-window" | "semantic")) =
                supplied
            {
                let mut state = controller.state.lock().unwrap();
                // The second use of the semantic token tests consumption.
                if state
                    .keyboard_observation
                    .as_ref()
                    .is_none_or(|o| o.token != token)
                {
                    state.needs_observation = true;
                    state.keyboard_observation = Some(KeyboardObservation {
                        focused_ref: None,
                        token: token.to_owned(),
                        input_revision: state.input_revision,
                        session_id: if token == "other-grant" {
                            "old".into()
                        } else {
                            session_id.clone()
                        },
                        observed_at: if token == "expired" {
                            std::time::Instant::now()
                                - crate::input::FRAME_AGE
                                - Duration::from_secs(1)
                        } else {
                            std::time::Instant::now()
                        },
                        focus: crate::input::KeyboardFocus {
                            leaf: if token == "other-window" { 43 } else { 42 },
                            managed_window: Some(40),
                        },
                    });
                }
            }
            let action = Action::PressKey(crate::input::Key {
                expected_focus_ref: None,
                session_id: session_id.clone(),
                frame_id: supplied.map(str::to_owned),
                key: crate::keyboard_input::NamedKey::Enter,
                idempotency_key: None,
            });
            let lease = Lease {
                session_id: session_id.clone(),
                generation: *controller.generation.borrow(),
                current: controller.generation.subscribe(),
            };
            let result = controller
                .input_action(
                    action,
                    Ok(&keyboard),
                    |_| async { unreachable!() },
                    || async { unreachable!() },
                    lease,
                    &mut socket,
                    None,
                )
                .await;
            assert_eq!(result.structured_content.unwrap()["status"], expected);
        }
        assert_eq!(
            *keyboard.0.lock().unwrap(),
            [Event::Key(0xff0d, true), Event::Key(0xff0d, false)].repeat(2)
        );

        for focused in [false, true] {
            keyboard.0.lock().unwrap().clear();
            let reference = uuid::Uuid::new_v4().to_string();
            let frame_id = controller.state.lock().unwrap().remember_keyboard_focus(
                crate::input::KeyboardFocus {
                    leaf: 42,
                    managed_window: Some(40),
                },
                std::time::Instant::now(),
                Some(reference.clone()),
            );
            let action = Action::PressShortcut(crate::input::Shortcut {
                session_id: session_id.clone(),
                frame_id: Some(frame_id),
                key: "c".into(),
                modifiers: vec![crate::input::Modifier::Ctrl],
                idempotency_key: None,
                expected_focus_ref: None,
            });
            let lease = Lease {
                session_id: session_id.clone(),
                generation: *controller.generation.borrow(),
                current: controller.generation.subscribe(),
            };
            let result = controller
                .input_action_observing(
                    action,
                    Ok(&keyboard),
                    |_| async { unreachable!() },
                    || async { unreachable!() },
                    lease,
                    &mut socket,
                    |_| async { unreachable!() },
                    |target, _| {
                        assert!(matches!(target, AccessibleClickTarget::Reference(token, ReferenceUse::InspectState) if token == reference));
                        let mut target = test_accessible_target("/field");
                        target.scope.xid = 40;
                        target.scope.focus = 42;
                        target.focused = Some(focused);
                        std::future::ready(Ok(target))
                    },
                    None,
                )
                .await;
            let data = result.structured_content.unwrap();
            assert_eq!(data["key_events_confirmed"], u32::from(focused));
            assert_eq!(keyboard.0.lock().unwrap().len(), usize::from(focused));
        }
    }

    #[tokio::test]
    async fn client_disconnect_during_press_releases_before_stopping() {
        use crate::input::{Event, Sink, dispatch};
        struct InputSink {
            peer: Mutex<Option<tokio::io::DuplexStream>>,
            events: Mutex<Vec<Event>>,
        }
        impl Sink for InputSink {
            async fn send(&self, event: Event) -> Result<()> {
                self.events.lock().unwrap().push(event);
                if event == Event::Key(65, true) {
                    self.peer.lock().unwrap().take();
                    std::future::pending::<()>().await;
                }
                Ok(())
            }
        }
        let controller = Controller::new();
        let mut lease = controller.begin(InputPace::Immediate).unwrap();
        let (peer, mut socket) = tokio::io::duplex(16);
        let sink = InputSink {
            peer: Mutex::new(Some(peer)),
            events: Mutex::new(Vec::new()),
        };
        let result = dispatch(
            &sink,
            vec![Event::Key(65, true).into(), Event::Key(66, true).into()],
            lease.input_stopped(&mut socket),
            || Ok(()),
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("session ended"));
        assert_eq!(
            *sink.events.lock().unwrap(),
            [Event::Key(65, true), Event::Key(65, false)]
        );
    }

    #[tokio::test]
    async fn runtime_exit_returns_model_to_retryable_state() {
        let controller = Controller::new();
        let child = Arc::new(
            model::OwnedRuntime::test_supervisor(&mut tokio::process::Command::new("false"))
                .await
                .unwrap(),
        );
        let mut stopped = child.stopped.clone();
        let owner = Arc::downgrade(&child);
        controller.model.lock().unwrap().runtime = Some(Model {
            child,
            port: 1,
            ollama: crate::ollama::Ollama::new(1, Duration::from_secs(1)).unwrap(),
        });
        let message = stopped
            .wait_for(Option::is_some)
            .await
            .unwrap()
            .clone()
            .unwrap();
        controller.model_runtime_stopped(&owner, message);
        assert!(matches!(&controller.model.lock().unwrap().state,
            ModelState::Unavailable(msg) if msg.contains("restart")));
        assert!(controller.local_model().is_err());
    }

    #[test]
    fn failed_or_cancelled_model_setup_keeps_the_active_model_until_disabled() {
        let controller = Controller::new();
        {
            let mut setup = controller.model.lock().unwrap();
            setup.state = ModelState::Ready;
            setup.active = Some(crate::ollama::Ollama::new(1, Duration::from_secs(1)).unwrap());
        }
        let (_, mut revision) = controller.local_model().unwrap();
        let generation = controller.reset_model(ModelState::Preparing("Switching".into()));
        controller.update_model(
            generation,
            ModelState::Unavailable("Model is absent".into()),
        );
        assert!(controller.local_model().is_ok());
        assert!(!revision.has_changed().unwrap());
        controller.reset_model(ModelState::Unavailable("Setup cancelled".into()));
        assert!(controller.local_model().is_ok());
        controller.reset_model(ModelState::Disabled);
        assert!(controller.local_model().is_err());
        assert!(revision.has_changed().unwrap());
        revision.borrow_and_update();
    }

    #[tokio::test]
    async fn stop_invalidates_pending_grant_and_old_session_cannot_revoke_new_one() {
        let controller = Controller::new();
        let mut first = controller.begin(InputPace::Immediate).unwrap();
        assert!(controller.begin(InputPace::Immediate).is_none());
        assert_eq!(
            controller.status().structured_content.unwrap()["status"],
            "starting"
        );

        controller.revoke(None, "Physical key");
        first.revoked().await;
        assert_eq!(
            controller.status().structured_content.unwrap()["status"],
            "disconnected"
        );
        let mut second = controller.begin(InputPace::Immediate).unwrap();
        controller.revoke(Some(first.generation), "Stale completion");
        assert!(!second.current.has_changed().unwrap());
        controller.revoke(Some(second.generation), "Detector failed");
        second.revoked().await;
        assert!(controller.observe().is_none());
    }
}
