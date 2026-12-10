use std::{
    collections::{HashMap, hash_map::RandomState},
    hash::BuildHasher,
    sync::Mutex,
    time::Duration,
};

use rmcp::{
    model::{CallToolResult, ContentBlock},
    schemars::{self, JsonSchema},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{Request, focus_context::WindowMatch};
use crate::{
    input::{self, Action},
    observation::{ControlQuery, WindowInspection},
};

const MAX_REQUESTS: usize = 1024;
const MAX_STEPS: usize = 22;
const WAIT_LIMIT: Duration = Duration::from_secs(8);
const REDRAW_DELAY: Duration = Duration::from_millis(180);

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Workflow {
    /// Current sharing session or omit to bind to the current grant at the start.
    session_id: Option<String>,
    /// Short request label. Use a unique key per input sequence. On a lost reply repeat the identical request with this key.
    request_id: String,
    /// Expected focused window for named clicks and for keyboard steps without a frame or target reference.
    window: Option<WindowMatch>,
    /// Known next window to wait for after dispatch. The panel checks the active native window.
    wait_for: Option<WindowMatch>,
    /// Observation to return after the known steps. Use context with an empty list to start a task.
    observe: Option<Observation>,
    /// Label or role substring. Required with observe: actionable. Optional with window, document or context.
    observe_query: Option<String>,
    /// Explicit operations in order. An empty list only observes.
    #[schemars(length(max = MAX_STEPS))]
    steps: Vec<Step>,
}

#[derive(Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Observation {
    /// Current sharing state, desktop inventory and accessible controls in the focused window.
    Context,
    /// Accessible controls in the focused window.
    Window,
    /// Only verified controls inside the focused app's document, such as a browser page.
    Document,
    /// Windows and desktop panel controls.
    Desktop,
    /// A screenshot for new coordinates, visible text or appearance.
    Screenshot,
    /// One screenshot after allowing a short interval for the UI to redraw.
    DelayedScreenshot,
    /// Requires observe_query. Returns matching accessible controls and uses a screenshot if none are usable.
    Actionable,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Step {
    Wait {
        /// Wait for this window to gain focus and use it as the guard for subsequent steps.
        window: WindowMatch,
    },
    Click {
        /// Existing control or shell reference. Use exactly one selector.
        target_ref: Option<String>,
        /// Exact visible label and optional role in the declared window.
        control: Option<ControlQuery>,
        /// Known control that should gain focus in the same window.
        expected_focus_ref: Option<String>,
        /// A known control that should become visible in the same window.
        expected_result: Option<crate::verification::click::ExpectedResult>,
    },
    Check {
        /// Reference to the exact checkbox.
        target_ref: String,
        checked: bool,
    },
    Type {
        /// The exact editable field, currently focused. Without this, supply a frame or declare the window.
        target_ref: Option<String>,
        frame_id: Option<String>,
        text: String,
        expected_focus_ref: Option<String>,
    },
    Key {
        key: crate::keyboard_input::NamedKey,
        frame_id: Option<String>,
        expected_focus_ref: Option<String>,
    },
    Shortcut {
        key: String,
        #[schemars(length(min = 1, max = 4))]
        modifiers: Vec<input::Modifier>,
        frame_id: Option<String>,
        expected_focus_ref: Option<String>,
    },
    ClickAt {
        /// Previously viewed screenshot. Coordinates cannot refer to an image requested by this sequence.
        frame_id: String,
        x: u32,
        y: u32,
        /// Set true for the native context-menu button. Defaults to ordinary left-click.
        right_button: Option<bool>,
    },
    Drag {
        /// Previously viewed screenshot used to identify both endpoints.
        frame_id: String,
        start: input::DragPoint,
        end: input::DragPoint,
    },
}

impl Step {
    fn name(&self) -> &'static str {
        match self {
            Self::Wait { .. } => "wait",
            Self::Click { .. } => "click",
            Self::Check { .. } => "check",
            Self::Type { .. } => "type",
            Self::Key { .. } => "key",
            Self::Shortcut { .. } => "shortcut",
            Self::ClickAt { .. } => "click_at",
            Self::Drag { .. } => "drag",
        }
    }

    fn needs_window(&self) -> bool {
        matches!(
            self,
            Self::Click {
                control: Some(_),
                ..
            } | Self::Type {
                frame_id: None,
                target_ref: None,
                ..
            } | Self::Key { frame_id: None, .. }
                | Self::Shortcut { frame_id: None, .. }
        )
    }

    fn can_use_previous_focus(&self) -> bool {
        self.needs_window() && !matches!(self, Self::Click { .. })
    }

    fn requests_focus_evidence(&self) -> bool {
        match self {
            Self::Click {
                expected_focus_ref, ..
            }
            | Self::Type {
                expected_focus_ref, ..
            }
            | Self::Key {
                expected_focus_ref, ..
            }
            | Self::Shortcut {
                expected_focus_ref, ..
            } => expected_focus_ref.is_some(),
            _ => false,
        }
    }

    fn action(self, session_id: String, evidence: Option<String>) -> Action {
        match self {
            Self::Wait { .. } => unreachable!("wait steps do not dispatch input"),
            Self::Click {
                target_ref,
                control,
                expected_focus_ref,
                expected_result,
            } => Action::ClickAccessible(input::AccessibleClick {
                session_id,
                control,
                target_ref,
                image_result: None,
                expected_result,
                expected_focus_ref,
                window_frame_id: evidence,
                transition: None,
            }),
            Self::Check {
                target_ref,
                checked,
            } => Action::ClickAccessible(input::AccessibleClick {
                session_id,
                control: None,
                target_ref: Some(target_ref),
                image_result: None,
                expected_result: None,
                expected_focus_ref: None,
                window_frame_id: None,
                transition: Some(input::CheckboxTransition {
                    from: input::CheckboxState { checked: !checked },
                    to: input::CheckboxState { checked },
                }),
            }),
            Self::Type {
                target_ref,
                frame_id,
                text,
                expected_focus_ref,
            } => Action::TypeText(input::Text {
                session_id,
                frame_id: frame_id.or(evidence),
                target_ref,
                text,
                expected_focus_ref,
                idempotency_key: None,
            }),
            Self::Key {
                key,
                frame_id,
                expected_focus_ref,
            } => Action::PressKey(input::Key {
                session_id,
                frame_id: frame_id.or(evidence),
                key,
                expected_focus_ref,
                idempotency_key: None,
            }),
            Self::Shortcut {
                key,
                modifiers,
                frame_id,
                expected_focus_ref,
            } => Action::PressShortcut(input::Shortcut {
                session_id,
                frame_id: frame_id.or(evidence),
                key,
                modifiers,
                expected_focus_ref,
                idempotency_key: None,
            }),
            Self::ClickAt {
                frame_id,
                x,
                y,
                right_button,
            } => {
                let point = input::Point {
                    session_id,
                    frame_id,
                    x,
                    y,
                    verification_region: None,
                };
                if right_button == Some(true) {
                    Action::RightClick(point)
                } else {
                    Action::MoveAndClick(point)
                }
            }
            Self::Drag {
                frame_id,
                start,
                end,
            } => Action::Drag(input::Drag {
                session_id,
                frame_id,
                start,
                end,
            }),
        }
    }
}

impl Workflow {
    fn validate(&self) -> Result<(), String> {
        if self.steps.len() > MAX_STEPS || self.steps.is_empty() && self.observe.is_none() {
            return Err(format!(
                "Supply up to {MAX_STEPS} steps or request an observation."
            ));
        }
        if !(1..=64).contains(&self.request_id.len())
            || !self.request_id.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err("Use a request_id of 1 to 64 printable characters without spaces.".into());
        }
        if self
            .session_id
            .as_ref()
            .is_some_and(|session| !input::valid_reference(session))
        {
            return Err("Use the session ID returned by the desktop tools.".into());
        }
        for selector in [&self.window, &self.wait_for].into_iter().flatten() {
            selector.validate()?;
        }
        if matches!(self.observe, Some(Observation::Actionable)) && self.observe_query.is_none() {
            return Err("Supply observe_query for an actionable observation.".into());
        }
        if self.observe_query.is_some() {
            if !matches!(
                self.observe,
                Some(
                    Observation::Window
                        | Observation::Document
                        | Observation::Context
                        | Observation::Actionable
                )
            ) {
                return Err(
                    "observe_query requires a window, document, context or actionable observation."
                        .into(),
                );
            }
            WindowInspection {
                session_id: None,
                query: self.observe_query.clone(),
                within_ref: None,
                document_only: matches!(self.observe, Some(Observation::Document)),
            }
            .validate()?;
        }
        let mut previous_requests_focus = false;
        let mut has_window = self.window.is_some();
        for step in &self.steps {
            if step.needs_window()
                && !has_window
                && !(previous_requests_focus && step.can_use_previous_focus())
            {
                return Err("Declare the intended window for named clicks. Keyboard steps need current evidence, a declared window, or verified focus from the previous step.".into());
            }
            previous_requests_focus = step.requests_focus_evidence();
            match step {
                Step::Wait { window } => {
                    window.validate()?;
                    has_window = true;
                }
                Step::Click {
                    target_ref,
                    control,
                    expected_focus_ref,
                    expected_result,
                } => {
                    match (target_ref, control) {
                        (Some(token), None) if input::valid_reference(token) => (),
                        (None, Some(query)) => query.validate()?,
                        _ => {
                            return Err(
                                "Click needs one exact control or a valid target_ref.".into()
                            );
                        }
                    }
                    validate_ref(expected_focus_ref.as_deref())?;
                    if let Some(expected) = expected_result {
                        if expected_focus_ref.is_some() {
                            return Err("Choose one expected click result.".into());
                        }
                        expected.validate()?;
                    }
                }
                Step::Check { target_ref, .. } => validate_ref(Some(target_ref))?,
                Step::Type {
                    target_ref,
                    frame_id,
                    text,
                    expected_focus_ref,
                } => {
                    if target_ref.is_some() && frame_id.is_some() {
                        return Err("Type accepts a target_ref or a frame_id.".into());
                    }
                    crate::keyboard_input::validate_text(text)?;
                    validate_ref(target_ref.as_deref())?;
                    validate_ref(expected_focus_ref.as_deref())?;
                }
                Step::Key {
                    expected_focus_ref, ..
                }
                | Step::Shortcut {
                    expected_focus_ref, ..
                } => {
                    validate_ref(expected_focus_ref.as_deref())?;
                    if let Step::Shortcut { key, modifiers, .. } = step {
                        input::Shortcut {
                            key: key.clone(),
                            modifiers: modifiers.clone(),
                            session_id: String::new(),
                            frame_id: None,
                            idempotency_key: None,
                            expected_focus_ref: None,
                        }
                        .chord()
                        .map_err(|error| error.to_string())?;
                    }
                }
                Step::ClickAt { frame_id, .. } | Step::Drag { frame_id, .. } => {
                    if !input::valid_reference(frame_id) {
                        return Err("Use the exact frame_id of the screenshot you viewed.".into());
                    }
                }
            }
        }
        Ok(())
    }
}

fn validate_ref(reference: Option<&str>) -> Result<(), &'static str> {
    if reference.is_some_and(|reference| !input::valid_reference(reference)) {
        return Err("Use a current accessibility reference from the shared desktop.");
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct WorkflowClient {
    active: tokio::sync::Mutex<()>,
    history: Mutex<History>,
}

#[derive(Default)]
struct History {
    hash: RandomState,
    entries: HashMap<String, Entry>,
}

struct Entry {
    fingerprint: u64,
    outcome: Value,
}

impl Entry {
    fn replay(&self, fingerprint: u64) -> CallToolResult {
        if self.fingerprint != fingerprint {
            return unsupported(
                "conflict",
                "This request_id belongs to a different sequence.",
            );
        }
        let mut saved = self.outcome.clone();
        saved["replayed"] = json!(true);
        saved["next_action"] =
            json!("Use the recorded step outcomes and get current evidence before further input.");
        response(saved, None, Vec::new())
    }
}

impl WorkflowClient {
    pub(crate) async fn execute(
        &self,
        workflow: Workflow,
        cancel: CancellationToken,
    ) -> CallToolResult {
        if let Err(reason) = workflow.validate() {
            return unsupported("invalid_request", &reason);
        }
        let key = (!workflow.steps.is_empty()).then_some(workflow.request_id.as_str());
        let fingerprint = {
            let history = self.history.lock().unwrap();
            let fingerprint = history
                .hash
                .hash_one(serde_json::to_vec(&workflow).expect("serializable workflow"));
            if let Some(entry) = key.and_then(|key| history.entries.get(key)) {
                return entry.replay(fingerprint);
            }
            fingerprint
        };
        let Ok(_active) = self.active.try_lock() else {
            return unsupported("busy", "Another sequence is running on this connection.");
        };
        let status = tokio::select! {
            biased;
            _ = cancel.cancelled() => return unsupported("cancelled", "Sequence cancelled before input."),
            status = super::panel_status() => status,
        };
        let Some(status) = status.structured_content else {
            return status;
        };
        let Some(session_id) = status["session_id"]
            .as_str()
            .filter(|_| status["status"] == "sharing")
        else {
            return unsupported("unavailable", "Start sharing in the panel.");
        };
        if key.is_some()
            && let Some(rejection) = input_status_rejection(&status)
        {
            return rejection;
        }
        if workflow
            .session_id
            .as_deref()
            .is_some_and(|expected| expected != session_id)
        {
            return if key.is_some() {
                input_rejection(
                    "session_changed",
                    "The sequence belongs to a different sharing session.",
                    "Call wait_for_control for the current session ID, then get one fresh observation for the intended actions.",
                )
            } else {
                unsupported("session_changed", "Check the current sharing session.")
            };
        }
        let key = key.map(str::to_owned);
        let mut receipt = json!({"status":"in_progress","session_id":session_id,"steps":[]});
        if let Some(key) = &key {
            let mut history = self.history.lock().unwrap();
            if let Some(entry) = history.entries.get(key) {
                return entry.replay(fingerprint);
            }
            if history.entries.len() >= MAX_REQUESTS {
                return unsupported(
                    "unavailable",
                    "The sequence history on this connection is full.",
                );
            }
            history.entries.insert(
                key.clone(),
                Entry {
                    fingerprint,
                    outcome: receipt.clone(),
                },
            );
        }
        let Workflow {
            mut window,
            wait_for,
            observe,
            observe_query,
            steps,
            ..
        } = workflow;
        let mut stopped = false;
        let mut control_interruption = None;
        let mut previous_focus: Option<String> = None;
        for (index, step) in steps.into_iter().enumerate() {
            if let Step::Wait { window: next } = step {
                let ready = wait_for_window(session_id, &next, &cancel).await;
                append(&mut receipt, index, "wait", &ready);
                self.record(key.as_deref(), &receipt);
                if ready["status"] != "ok" {
                    stopped = true;
                    break;
                }
                window = Some(next);
                previous_focus = None;
                continue;
            }
            let previous = previous_focus
                .take()
                .filter(|_| window.is_none() && step.can_use_previous_focus());
            let evidence = if previous.is_some() {
                previous
            } else if let Some(window) = window.as_ref().filter(|_| step.needs_window()) {
                let current = focus_context(session_id, window, &cancel).await;
                let Some(frame) = current["keyboard_frame_id"]
                    .as_str()
                    .filter(|_| current["status"] == "ok")
                else {
                    append(&mut receipt, index, step.name(), &current);
                    stopped = true;
                    break;
                };
                Some(frame.to_owned())
            } else if step.needs_window() {
                append(
                    &mut receipt,
                    index,
                    step.name(),
                    &json!({
                        "status":"miss","reason":"The preceding step supplied no verified keyboard focus."
                    }),
                );
                stopped = true;
                break;
            } else {
                None
            };
            let name = step.name();
            // The request may be dropped after panel dispatch and before the reply.
            receipt["pending_step"] = json!(index);
            self.record(key.as_deref(), &receipt);
            let result = super::call_input(
                step.action(session_id.to_owned(), evidence),
                cancel.cancelled(),
            )
            .await;
            let fields = result
                .structured_content
                .unwrap_or_else(|| json!({"status":"outcome_unknown","observe_before_retry":true}));
            if matches!(
                fields["control_state"].as_str(),
                Some("user_active" | "stopped")
            ) {
                control_interruption = fields["next_action"].as_str().map(str::to_owned);
            }
            previous_focus = fields["keyboard_frame_id"].as_str().map(str::to_owned);
            append(&mut receipt, index, name, &fields);
            receipt.as_object_mut().unwrap().remove("pending_step");
            self.record(key.as_deref(), &receipt);
            if control_interruption.is_some()
                || !matches!(
                    fields["status"].as_str(),
                    Some("sent" | "already_satisfied")
                )
                || fields["observe_before_retry"] == true
            {
                stopped = true;
                break;
            }
        }
        if !stopped && let Some(window) = wait_for {
            let pending = wait_for_window(session_id, &window, &cancel).await;
            if pending["status"] != "ok" {
                receipt["wait_for"] = pending;
                stopped = true;
            }
        }
        if cancel.is_cancelled() {
            stopped = true;
        }
        receipt["status"] = json!(if stopped { "stopped" } else { "done" });
        if stopped {
            receipt["next_action"] = if let Some(action) = &control_interruption {
                json!(format!(
                    "{action} Use a new request_id for the remaining intended actions."
                ))
            } else {
                json!(
                    "Read the step receipts and follow the failed step’s next_action when present. For a definite miss, refresh the evidence for that target. If input may have reached the app, check the effect first. Use a new request_id only for the remaining intended actions."
                )
            };
        }
        self.record(key.as_deref(), &receipt);
        let (observation, images) = if let Some(view) =
            observe.filter(|_| control_interruption.is_none() && !cancel.is_cancelled())
        {
            observe_at_end(session_id, view, observe_query, &cancel).await
        } else {
            (None, Vec::new())
        };
        response(receipt, observation, images)
    }

    fn record(&self, key: Option<&str>, receipt: &Value) {
        if let Some(key) = key
            && let Some(entry) = self.history.lock().unwrap().entries.get_mut(key)
        {
            entry.outcome = receipt.clone();
        }
    }
}

fn input_status_rejection(status: &Value) -> Option<CallToolResult> {
    let control = status["control_state"].as_str();
    if control == Some("view_only") {
        return Some(input_rejection(
            "view_only",
            "This sharing session is view-only.",
            "Stop sharing in the panel and start a new share with keyboard and pointer control.",
        ));
    }
    if status["supports_workflow_v1"] != true {
        return Some(unsupported(
            "unsupported",
            "The panel does not support desktop_steps. Use the individual tools.",
        ));
    }
    match control {
        Some("agent_ready") => None,
        Some("user_active") => Some(input_rejection(
            "user_active",
            "The local user has control.",
            "Call wait_for_control. After handoff, use the returned session ID and get one fresh observation for the intended actions.",
        )),
        _ => Some(unsupported(
            "unavailable",
            "Sequence input is unavailable. Check desktop_status.",
        )),
    }
}

fn input_rejection(status: &str, reason: &str, next_action: &str) -> CallToolResult {
    CallToolResult::structured_error(json!({
        "status": status,
        "reason": reason,
        "next_action": next_action,
        "steps": [],
        "input_dispatch": "not_dispatched",
    }))
}

fn append(receipt: &mut Value, index: usize, op: &str, fields: &Value) {
    let mut step = json!({"index":index,"op":op});
    for field in [
        "status",
        "reason",
        "message",
        "reason_code",
        "next_action",
        "input_dispatch",
        "pointer_motion",
        "key_events_confirmed",
        "input_event_outcome_unknown",
        "drag_motion",
        "drag_release",
        "drag_end_verified",
        "observe_before_retry",
        "checked",
    ] {
        if let Some(value) = fields.get(field) {
            step[field] = value.clone();
        }
    }
    if let Some(status) = fields["verification"].get("status") {
        step["verification_status"] = status.clone();
    }
    receipt["steps"]
        .as_array_mut()
        .expect("receipt steps")
        .push(step);
}

fn unsupported(status: &str, reason: &str) -> CallToolResult {
    let mut fields = json!({"status":status,"reason":reason,"steps":[]});
    if status == "invalid_request" {
        fields["input_dispatch"] = json!("not_dispatched");
        fields["next_action"] = json!(
            "Correct the arguments and retry with the same request_id. Reuse any references or frame that are still valid."
        );
    }
    CallToolResult::structured_error(fields)
}

fn response(
    mut receipt: Value,
    observation: Option<Value>,
    images: Vec<ContentBlock>,
) -> CallToolResult {
    if let Some(observation) = observation {
        receipt["observation"] = observation;
    }
    let mut result = if receipt["status"] == "done" {
        CallToolResult::structured(receipt)
    } else {
        CallToolResult::structured_error(receipt)
    };
    result.content.extend(images);
    result
}

async fn focus_context(
    session_id: &str,
    window: &WindowMatch,
    cancel: &CancellationToken,
) -> Value {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => json!({"status":"cancelled","reason":"Sequence cancelled."}),
        result = super::call(Request::FocusContext { session_id:session_id.to_owned(), window:window.clone() }) =>
            result.ok().and_then(|result| result.structured_content)
                  .unwrap_or_else(|| json!({"status":"unavailable","reason":"Could not check the focused window."})),
    }
}

async fn wait_for_window(
    session_id: &str,
    window: &WindowMatch,
    cancel: &CancellationToken,
) -> Value {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => json!({"status":"cancelled","reason":"Sequence cancelled while waiting for the window."}),
        result = tokio::time::timeout(WAIT_LIMIT, async {
            loop {
                let current = focus_context(session_id, window, cancel).await;
                if current["status"] != "miss" {
                    return current;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }) => result.unwrap_or_else(|_| json!({"status":"timed_out","reason":"The expected window did not gain verified focus. Check what opened before repeating input."})),
    }
}

async fn observe_at_end(
    session_id: &str,
    view: Observation,
    query: Option<String>,
    cancel: &CancellationToken,
) -> (Option<Value>, Vec<ContentBlock>) {
    async fn read(request: Request, cancel: &CancellationToken) -> Option<CallToolResult> {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            result = super::call(request) => result.ok(),
        }
    }
    let mut data = json!({});
    if matches!(view, Observation::Desktop | Observation::Context) {
        data["desktop"] = read(
            Request::InspectDesktop {
                session_id: session_id.to_owned(),
            },
            cancel,
        )
        .await
        .and_then(|result| result.structured_content)
        .unwrap_or_else(|| json!({"status":"unavailable"}));
    }
    if matches!(
        view,
        Observation::Window
            | Observation::Document
            | Observation::Context
            | Observation::Actionable
    ) {
        data["window"] = read(
            Request::InspectWindow {
                session_id: session_id.to_owned(),
                request: WindowInspection {
                    session_id: None,
                    query,
                    within_ref: None,
                    document_only: matches!(view, Observation::Document),
                },
                exact: None,
            },
            cancel,
        )
        .await
        .and_then(|result| result.structured_content)
        .unwrap_or_else(|| json!({"status":"unavailable"}));
    }
    if data["window"]["coverage_reason"] == "icon_geometry_unavailable" {
        let desktop = if matches!(view, Observation::Context) {
            Some(data["desktop"].clone())
        } else {
            read(
                Request::InspectDesktop {
                    session_id: session_id.to_owned(),
                },
                cancel,
            )
            .await
            .and_then(|result| result.structured_content)
        };
        if let Some(recovery) = desktop.as_ref().and_then(list_view_recovery) {
            data["window"]["recovery"] = recovery;
        }
    }
    if matches!(view, Observation::Context) {
        let status = read(Request::Status, cancel)
            .await
            .and_then(|result| result.structured_content);
        let Some(status) = status.filter(|status| status["session_id"] == session_id) else {
            return (Some(json!({"status":"session_changed"})), Vec::new());
        };
        data["sharing"] = json!({
            "status":status["status"],
            "control_state":status["control_state"],
            "control_enabled":status["control_enabled"],
            "supports_workflow_v1":status["supports_workflow_v1"],
            "supports_window_inspection":status["supports_window_inspection"],
            "supports_document_inspection":status["supports_document_inspection"],
            "supports_reference_click":status["supports_reference_click"],
            "supports_targeted_typing":status["supports_targeted_typing"],
        });
        data["next_action"] = json!(context_guidance(&data["window"]));
    }
    let mut images = Vec::new();
    let actionable_fallback =
        matches!(view, Observation::Actionable) && !has_usable_controls(&data["window"]);
    if matches!(
        view,
        Observation::Screenshot | Observation::DelayedScreenshot
    ) || actionable_fallback
    {
        if matches!(view, Observation::DelayedScreenshot) {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return (None, Vec::new()),
                _ = tokio::time::sleep(REDRAW_DELAY) => (),
            }
        }
        let result = read(Request::Screenshot, cancel).await;
        data["screenshot"] = json!({"status":"unavailable"});
        if let Some(result) = result.filter(|result| result.is_error != Some(true)) {
            let metadata: Option<Value> = result
                .content
                .iter()
                .find_map(|block| serde_json::from_str(&block.as_text()?.text).ok());
            if let Some(metadata) = metadata.filter(|fields| fields["session_id"] == session_id) {
                data["screenshot"] = metadata;
                if actionable_fallback {
                    data["next_action"] = json!(super::FALLBACK_GUIDANCE);
                }
                images.extend(
                    result
                        .content
                        .into_iter()
                        .filter(|block| block.as_image().is_some()),
                );
            }
        }
    }
    (Some(data), images)
}

fn has_usable_controls(window: &Value) -> bool {
    window["status"] == "ok"
        && window["nodes"].as_array().is_some_and(|nodes| {
            nodes
                .iter()
                .any(|node| node["ref"].is_string() && node["enabled"] == true)
        })
}

fn context_guidance(window: &Value) -> &'static str {
    if has_usable_controls(window) {
        "Use these controls for this app and the desktop entries for switching windows. Get more evidence only for the target or outcome you still need."
    } else if window["status"] == "ok" && window["coverage"] == "partial" {
        "Use desktop entries to switch apps. If you know the label or role of a missing app control, narrow the inspection. Use pixels when they can resolve the missing target."
    } else {
        "Use the desktop inventory for windows and panel items. For a target inside the focused app without accessible evidence, use pixels if they can resolve it. Inspect again when focus or provider readiness changes."
    }
}

fn list_view_recovery(desktop: &Value) -> Option<Value> {
    let app = desktop["windows"].as_array()?.iter().find(|window| {
        window["focused"] == true
            && window["visibility"] == "fully_visible"
            && window["app"]
                .as_str()
                .is_some_and(|app| app.eq_ignore_ascii_case("nemo"))
    })?["app"]
        .as_str()?;
    Some(json!({
        "reason":"The focused file manager exposes verifiable file items in List View.",
        "window":{"app":app},
        "steps":[{"op":"shortcut","key":"2","modifiers":["ctrl"]}],
        "observe":"window"
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_input_distinguishes_view_only_from_local_takeover() {
        let view_only = input_status_rejection(
            &json!({"control_state":"view_only","supports_workflow_v1":false}),
        )
        .unwrap();
        let fields = view_only.structured_content.unwrap();
        assert_eq!(fields["status"], "view_only");
        assert_eq!(fields["input_dispatch"], "not_dispatched");
        assert!(
            fields["next_action"]
                .as_str()
                .unwrap()
                .starts_with("Stop sharing")
        );

        let takeover = input_status_rejection(
            &json!({"control_state":"user_active","supports_workflow_v1":true}),
        )
        .unwrap();
        let fields = takeover.structured_content.unwrap();
        assert_eq!(fields["status"], "user_active");
        assert_eq!(fields["input_dispatch"], "not_dispatched");
        assert!(
            fields["next_action"]
                .as_str()
                .unwrap()
                .starts_with("Call wait_for_control")
        );

        assert!(
            input_status_rejection(
                &json!({"control_state":"agent_ready","supports_workflow_v1":true})
            )
            .is_none()
        );
    }

    #[test]
    fn list_view_proposal_requires_the_verified_focused_file_manager() {
        let mut desktop =
            json!({"windows":[{"app":"Nemo","focused":true,"visibility":"fully_visible"}]});
        assert_eq!(
            list_view_recovery(&desktop).unwrap()["steps"][0]["key"],
            "2"
        );
        desktop["windows"][0]["focused"] = json!(false);
        assert!(list_view_recovery(&desktop).is_none());
        desktop["windows"][0]["focused"] = json!(true);
        desktop["windows"][0]["app"] = json!("Another application");
        assert!(list_view_recovery(&desktop).is_none());
    }

    #[test]
    fn wait_declares_the_window_for_the_next_key() {
        let flow: Workflow = serde_json::from_value(json!({
            "request_id":"open-and-confirm",
            "steps":[
                {"op":"wait","window":{"app":"editor"}},
                {"op":"key","key":"f2"}
            ],
        }))
        .unwrap();
        assert!(flow.validate().is_ok());
    }

    #[test]
    fn actionable_observation_checks_for_live_control_evidence() {
        let group = json!({"ref":"group","role":"group"});
        let disabled = json!({"ref":"disabled","role":"button","enabled":false});
        let active = json!({"ref":"active","role":"button","enabled":true});
        let mut window = json!({"status":"ok","nodes":[group,disabled]});
        assert!(!has_usable_controls(&window));
        window["nodes"].as_array_mut().unwrap().push(active);
        assert!(has_usable_controls(&window));
        window["status"] = json!("interrupted");
        assert!(!has_usable_controls(&window));
    }
}
