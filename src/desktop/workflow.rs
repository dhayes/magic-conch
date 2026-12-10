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
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{Request, focus_context::WindowMatch};
use crate::{
    input::{self, Action},
    observation::{ControlQuery, WindowInspection},
};

const MAX_REQUESTS: usize = 1024;
const MAX_STEPS: usize = 22;
const WAIT_LIMIT: Duration = Duration::from_secs(8);
const SWITCH_WAIT_LIMIT: Duration = Duration::from_millis(900);
const SWITCH_MISMATCH_GRACE: Duration = Duration::from_millis(450);
const MAX_WAIT_FOR_MS: u64 = 20_000;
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
    /// Maximum time to wait for the final wait_for window after the steps. Default 8000 ms.
    /// Returns as soon as the window is verified. For slow launches, allow up to 20000 ms.
    #[schemars(range(min = 1, max = MAX_WAIT_FOR_MS))]
    #[serde(skip_serializing_if = "Option::is_none")]
    wait_for_timeout_ms: Option<u64>,
    /// Observation to return after the known steps. Use context with an empty list to start a task.
    observe: Option<Observation>,
    /// Required with observe: actionable (label or role substring) and status_match (exact native status message). Optional with window, document or context.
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
    /// Look for one exact, case-insensitive message in the focused window's native status bar. Requires observe_query and supports_status_match. Returns no image or input reference.
    StatusMatch,
    /// A screenshot for new coordinates, visible text or appearance.
    Screenshot,
    /// One screenshot after allowing a short interval for the UI to redraw.
    DelayedScreenshot,
    /// Requires observe_query. Returns matching accessible controls and uses a screenshot if none are usable.
    Actionable,
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum WaitMode {
    Ready,
    /// Switch to a window already open. Stop early if a different window stays focused.
    Switch,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Step {
    Wait {
        /// Wait for this window to gain focus and use it as the guard for subsequent steps.
        window: WindowMatch,
        /// Also wait for one enabled control with this exact name and optional role in that window. Requires supports_workflow_control_wait.
        #[serde(skip_serializing_if = "Option::is_none")]
        control: Option<ControlQuery>,
        /// Use switch for an already-open window when supports_workflow_switch_wait is true. Omit for launches, navigation or dialogs that are still opening.
        #[serde(skip_serializing_if = "Option::is_none")]
        mode: Option<WaitMode>,
        /// Wait limit in milliseconds. Defaults to 8000, or 900 in switch mode.
        #[schemars(range(min = 1, max = MAX_WAIT_FOR_MS))]
        #[serde(skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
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
                _image_result: (),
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
                _image_result: (),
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
        if let Some(ms) = self.wait_for_timeout_ms {
            if self.wait_for.is_none() {
                return Err("Supply wait_for when setting wait_for_timeout_ms.".into());
            }
            if !(1..=MAX_WAIT_FOR_MS).contains(&ms) {
                return Err(format!(
                    "wait_for_timeout_ms must be between 1 and {MAX_WAIT_FOR_MS}."
                ));
            }
        }
        for selector in [&self.window, &self.wait_for].into_iter().flatten() {
            selector.validate()?;
        }
        if matches!(
            self.observe,
            Some(Observation::Actionable | Observation::StatusMatch)
        ) && self.observe_query.is_none()
        {
            return Err(
                "Supply observe_query for an actionable or status_match observation.".into(),
            );
        }
        if self.observe_query.is_some() {
            if !matches!(
                self.observe,
                Some(
                    Observation::Window
                        | Observation::Document
                        | Observation::Context
                        | Observation::Actionable
                        | Observation::StatusMatch
                )
            ) {
                return Err(
                    "observe_query requires a window, document, context, actionable or status_match observation."
                        .into(),
                );
            }
            WindowInspection {
                session_id: None,
                query: self.observe_query.clone(),
                within_ref: None,
                match_status: matches!(self.observe, Some(Observation::StatusMatch)),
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
                Step::Wait {
                    window,
                    control,
                    timeout_ms,
                    ..
                } => {
                    window.validate()?;
                    if let Some(control) = control {
                        control.validate()?;
                    }
                    if timeout_ms.is_some_and(|ms| !(1..=MAX_WAIT_FOR_MS).contains(&ms)) {
                        return Err(format!(
                            "A wait step's timeout_ms must be between 1 and {MAX_WAIT_FOR_MS}."
                        ));
                    }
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
        if matches!(workflow.observe, Some(Observation::StatusMatch))
            && status["supports_status_match"] != true
        {
            return input_rejection(
                "unsupported",
                "This panel does not support native status matching.",
                "Use a supported observation or omit observe before sending the steps.",
            );
        }
        if status["supports_workflow_control_wait"] != true
            && workflow.steps.iter().any(|step| {
                matches!(
                    step,
                    Step::Wait {
                        control: Some(_),
                        ..
                    }
                )
            })
        {
            return input_rejection(
                "unsupported",
                "This panel does not support waiting for a named control.",
                "Wait for the window and observe its controls before sending later steps.",
            );
        }
        if status["supports_workflow_switch_wait"] != true
            && workflow.steps.iter().any(|step| {
                matches!(
                    step,
                    Step::Wait {
                        mode: Some(WaitMode::Switch),
                        ..
                    }
                )
            })
        {
            return input_rejection(
                "unsupported",
                "This panel does not support fast window switches.",
                "Omit the wait mode or update the panel before sending the steps.",
            );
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
            wait_for_timeout_ms,
            observe,
            observe_query,
            steps,
            ..
        } = workflow;
        let mut stopped = false;
        let mut control_interruption = None;
        let mut recovery = None;
        let mut previous_focus: Option<String> = None;
        for (index, step) in steps.into_iter().enumerate() {
            let started = Instant::now();
            if let Step::Wait {
                window: next,
                control,
                mode,
                timeout_ms,
            } = step
            {
                let switch = mode == Some(WaitMode::Switch);
                let default = if switch {
                    SWITCH_WAIT_LIMIT
                } else {
                    WAIT_LIMIT
                };
                let timeout = timeout_ms.map_or(default, Duration::from_millis);
                let ready = wait_for_window(
                    session_id,
                    &next,
                    control.as_ref(),
                    timeout,
                    switch,
                    &cancel,
                )
                .await;
                append(&mut receipt, index, "wait", &ready, started);
                self.record(key.as_deref(), &receipt);
                if ready["status"] != "ok" {
                    stopped = true;
                    break;
                }
                window = Some(next);
                previous_focus = focus_token(&ready);
                continue;
            }
            let previous = previous_focus
                .take()
                .filter(|_| window.is_none() && step.can_use_previous_focus());
            let evidence = if previous.is_some() {
                previous
            } else if let Some(window) = window.as_ref().filter(|_| step.needs_window()) {
                let current = focus_context(session_id, window, None, false, &cancel).await;
                let Some(frame) = current["keyboard_frame_id"]
                    .as_str()
                    .filter(|_| current["status"] == "ok")
                else {
                    append(&mut receipt, index, step.name(), &current, started);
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
                    started,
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
            control_interruption = match fields["control_state"].as_str() {
                Some("user_active") => {
                    Some("Call wait_for_control and get fresh evidence after handoff.")
                }
                Some("stopped") => Some("Wait for a new locally approved sharing session."),
                _ => None,
            }
            .map(|fallback| {
                fields["next_action"]
                    .as_str()
                    .filter(|action| !action.trim().is_empty())
                    .unwrap_or(fallback)
                    .to_owned()
            });
            previous_focus = focus_token(&fields);
            append(&mut receipt, index, name, &fields, started);
            receipt.as_object_mut().unwrap().remove("pending_step");
            self.record(key.as_deref(), &receipt);
            if control_interruption.is_some()
                || !matches!(
                    fields["status"].as_str(),
                    Some("sent" | "already_satisfied")
                )
                || fields["observe_before_retry"] == true
            {
                if matches!(name, "click_at" | "drag")
                    && matches!(observe, None | Some(Observation::Screenshot))
                {
                    recovery = stopped_pointer_frame(session_id, &fields, result.content);
                }
                stopped = true;
                break;
            }
        }
        if !stopped && let Some(window) = wait_for {
            let timeout = wait_for_timeout_ms.map_or(WAIT_LIMIT, Duration::from_millis);
            let started = Instant::now();
            let pending = wait_for_window(session_id, &window, None, timeout, false, &cancel).await;
            if pending["status"] == "ok" {
                previous_focus = focus_token(&pending);
                receipt["wait_for"] = json!({"status":"ok"});
            } else {
                receipt["wait_for"] = pending;
                stopped = true;
            }
            receipt["wait_for"]["elapsed_ms"] = json!(started.elapsed().as_millis());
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
        // Only a fresh reply can carry a one-use focus token. Any trailing
        // observation may replace it, and replay must only report outcomes.
        if !stopped
            && observe.is_none()
            && let Some(token) = previous_focus
        {
            receipt["keyboard_frame_id"] = json!(token);
        }
        // A recovery frame was already delivered under the panel's live grant.
        // Return it immediately, without another capture or keeping it for replay.
        if let Some((frame, image)) = recovery
            && !cancel.is_cancelled()
            && control_interruption.is_none()
        {
            receipt["next_action"] = json!(
                "Inspect the returned screenshot before choosing a pointer target. Use a new request_id for the remaining intended actions."
            );
            return response(receipt, Some(json!({"screenshot":frame})), vec![image]);
        }
        let (observation, images) = if let Some(view) =
            observe.filter(|_| control_interruption.is_none() && !cancel.is_cancelled())
        {
            let started = Instant::now();
            let result = observe_at_end(session_id, view, observe_query, &cancel).await;
            receipt["observation_elapsed_ms"] = json!(started.elapsed().as_millis());
            result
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

fn focus_token(fields: &Value) -> Option<String> {
    fields["keyboard_frame_id"]
        .as_str()
        .filter(|token| input::valid_reference(token))
        .map(str::to_owned)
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

fn stopped_pointer_frame(
    session_id: &str,
    fields: &Value,
    content: Vec<ContentBlock>,
) -> Option<(Value, ContentBlock)> {
    let frame = fields.get("recovery_frame")?;
    if !matches!(
        fields["status"].as_str(),
        Some("rejected_before_dispatch" | "not_activated")
    ) || fields["input_dispatch"] != "not_dispatched"
        || fields["control_state"]
            .as_str()
            .is_some_and(|state| state != "agent_ready")
        || fields["session_id"]
            .as_str()
            .is_some_and(|id| id != session_id)
        || frame["source"] != "monitor"
        || frame["input_eligible"] != true
        || frame["session_id"] != session_id
        || frame["pointer_eligible"] != true
        || frame["keyboard_eligible"] != false
        || !frame["frame_id"]
            .as_str()
            .is_some_and(input::valid_reference)
    {
        return None;
    }
    let mut images = content
        .into_iter()
        .filter(|block| block.as_image().is_some());
    let image = images.next()?;
    let png = image.as_image()?;
    if images.next().is_some()
        || png.mime_type != "image/png"
        || png.data.is_empty()
        || png.data.len() > crate::MAX_SCREENSHOT_BYTES.div_ceil(3) * 4
    {
        return None;
    }
    Some((frame.clone(), image))
}

fn append(receipt: &mut Value, index: usize, op: &str, fields: &Value, started: Instant) {
    let mut step = json!({"index":index,"op":op,"elapsed_ms":started.elapsed().as_millis()});
    for field in [
        "status",
        "reason",
        "message",
        "reason_code",
        "observed_app",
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
    if fields.get("recovery_frame").is_some()
        && let Some(message) = step["message"].as_str().and_then(|message| {
            message.strip_suffix(" Inspect the returned image and choose the intended target again before sending input.")
        })
    {
        // Keep the panel's failure detail in history; the image itself is never replayed.
        step["message"] = json!(message);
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
    control: Option<&ControlQuery>,
    report_mismatch: bool,
    cancel: &CancellationToken,
) -> Value {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => json!({"status":"cancelled","reason":"Sequence cancelled."}),
        result = super::call(Request::FocusContext { session_id:session_id.to_owned(), window:window.clone(), control:control.cloned(), report_mismatch:report_mismatch.then_some(true) }) =>
            result.ok().and_then(|result| result.structured_content)
                  .unwrap_or_else(|| json!({"status":"unavailable","reason":"Could not check the focused window."})),
    }
}

async fn wait_for_window(
    session_id: &str,
    window: &WindowMatch,
    control: Option<&ControlQuery>,
    timeout: Duration,
    switch: bool,
    cancel: &CancellationToken,
) -> Value {
    let mut result = poll_for_window(timeout, switch, cancel, || {
        focus_context(session_id, window, control, switch, cancel)
    })
    .await;
    if control.is_some() && result["status"] == "timed_out" {
        result["reason"] = json!(
            "The expected window and enabled control were not verified before the deadline. Observe the app before continuing."
        );
    }
    result
}

async fn poll_for_window<F: Future<Output = Value>>(
    timeout: Duration,
    switch: bool,
    cancel: &CancellationToken,
    mut check_focus: impl FnMut() -> F,
) -> Value {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => json!({"status":"cancelled","reason":"Sequence cancelled while waiting for the window."}),
        result = tokio::time::timeout(timeout, async {
            let mut mismatch = None;
            loop {
                let mut current = check_focus().await;
                if current["status"] != "miss" {
                    return current;
                }
                if switch && let Some(id) = current["managed_window_id"].as_u64() {
                    let (_, started) = mismatch.filter(|(previous, _)| *previous == id)
                        .unwrap_or((id, Instant::now()));
                    if started.elapsed() >= SWITCH_MISMATCH_GRACE {
                        current.as_object_mut().expect("focus reply").remove("managed_window_id");
                        current["status"] = json!("window_mismatch");
                        current["reason"] = json!("The focused window stayed different from the requested app or title. Check the observed app before continuing.");
                        return current;
                    }
                    mismatch = Some((id, started));
                } else {
                    mismatch = None;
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
            | Observation::StatusMatch
    ) {
        data["window"] = read(
            Request::InspectWindow {
                session_id: session_id.to_owned(),
                request: WindowInspection {
                    session_id: None,
                    query,
                    within_ref: None,
                    match_status: matches!(view, Observation::StatusMatch),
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
    if matches!(view, Observation::StatusMatch) {
        let window = &mut data["window"];
        let success = window["status"] == "ok";
        if (success || window.get("session_id").is_some()) && window["session_id"] != session_id {
            *window = json!({"status":"session_changed"});
        } else if success && !window["status_matches"].is_array() {
            *window = json!({"status":"unavailable", "reason":"The panel did not return a status match result."});
        }
        return (Some(data), Vec::new());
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
            "supports_workflow_control_wait":status["supports_workflow_control_wait"] == true,
            "supports_workflow_switch_wait":status["supports_workflow_switch_wait"] == true,
            "supports_window_inspection":status["supports_window_inspection"],
            "supports_document_inspection":status["supports_document_inspection"],
            "supports_status_match":status["supports_status_match"],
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
        "Use these controls for this app and the desktop entries for switching windows. Batch known actions up to the next unresolved target or outcome. Put a wait step before actions in a known next window."
    } else if window["status"] == "ok" && window["coverage"] == "partial" {
        "Use desktop entries to switch apps. If you know the label or role of a missing app control, narrow the inspection. Use pixels when they can resolve the missing target."
    } else {
        "Use the desktop inventory for windows and panel items. For a target inside the focused app without accessible evidence, use pixels if they can resolve it. Inspect again when focus or provider readiness changes."
    }
}

#[cfg(test)]
mod status_match_tests;

#[cfg(test)]
mod recovery_sequence_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_observation_requires_one_pointer_only_image_for_the_failed_grant() {
        let fields = json!({
            "status":"not_activated", "input_dispatch":"not_dispatched",
            "recovery_frame":{
                "source":"monitor", "session_id":"active", "frame_id":"6c772823-a1f0-4d6c-8d15-caba65e692f5",
                "input_eligible":true, "pointer_eligible":true, "keyboard_eligible":false
            }
        });
        let png = || ContentBlock::image("YWJj", "image/png");
        assert!(stopped_pointer_frame("active", &fields, vec![png()]).is_some());
        assert!(stopped_pointer_frame("other", &fields, vec![png()]).is_none());
        assert!(stopped_pointer_frame("active", &fields, vec![]).is_none());
        assert!(stopped_pointer_frame("active", &fields, vec![png(), png()]).is_none());
        let jpeg = ContentBlock::image("YWJj", "image/jpeg");
        assert!(stopped_pointer_frame("active", &fields, vec![jpeg]).is_none());
        for (path, value) in [
            ("/input_dispatch", json!("unknown")),
            ("/status", json!("sent")),
            ("/recovery_frame/frame_id", json!("")),
            ("/recovery_frame/session_id", json!("another")),
            ("/recovery_frame/keyboard_eligible", json!(true)),
            ("/recovery_frame/pointer_eligible", json!(false)),
        ] {
            let mut ineligible = fields.clone();
            *ineligible.pointer_mut(path).unwrap() = value;
            assert!(
                stopped_pointer_frame("active", &ineligible, vec![png()]).is_none(),
                "{path}"
            );
        }
        let mut interrupted = fields;
        interrupted["control_state"] = json!("user_active");
        assert!(stopped_pointer_frame("active", &interrupted, vec![png()]).is_none());
    }

    #[test]
    fn final_window_deadline_requires_a_selector_and_bounded_milliseconds() {
        let base = json!({"request_id":"open-files","steps":[],"observe":"window","wait_for":{"app":"Nemo"}});
        let validate = |v| serde_json::from_value::<Workflow>(v).unwrap().validate();
        assert!(validate(base.clone()).is_ok());
        for ms in [0, 1, 15000, MAX_WAIT_FOR_MS, MAX_WAIT_FOR_MS + 1] {
            let mut request = base.clone();
            request["wait_for_timeout_ms"] = json!(ms);
            assert_eq!(
                validate(request).is_ok(),
                (1..=MAX_WAIT_FOR_MS).contains(&ms)
            );
        }
        let mut no_selector = base;
        no_selector.as_object_mut().unwrap().remove("wait_for");
        no_selector["wait_for_timeout_ms"] = json!(1000);
        assert!(
            validate(no_selector)
                .unwrap_err()
                .contains("Supply wait_for")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn final_window_poll_returns_quickly_and_can_cover_a_slow_launch() {
        let cancel = CancellationToken::new();
        for (limit, appears, status, elapsed) in [
            (
                Duration::from_secs(20),
                Duration::ZERO,
                "ok",
                Duration::ZERO,
            ),
            (WAIT_LIMIT, Duration::from_secs(9), "timed_out", WAIT_LIMIT),
            (
                Duration::from_secs(15),
                Duration::from_secs(9),
                "ok",
                Duration::from_secs(9),
            ),
            (
                Duration::from_millis(55),
                Duration::from_secs(9),
                "timed_out",
                Duration::from_millis(55),
            ),
        ] {
            let start = tokio::time::Instant::now();
            let reply = poll_for_window(limit, false, &cancel, || {
                std::future::ready(if start.elapsed() >= appears {
                    json!({"status":"ok","keyboard_frame_id":"current-focus"})
                } else {
                    json!({"status":"miss"})
                })
            })
            .await;
            assert_eq!(reply["status"], status);
            assert_eq!(start.elapsed(), elapsed);
            if status == "ok" {
                assert_eq!(reply["keyboard_frame_id"], "current-focus");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn switch_reports_stable_title_mismatch_before_a_long_deadline() {
        let cancel = CancellationToken::new();
        let limit = Duration::from_millis(3500);
        for settles in [Some(Duration::from_millis(300)), None] {
            let start = Instant::now();
            let result = poll_for_window(limit, true, &cancel, || {
                std::future::ready(if settles.is_some_and(|delay| start.elapsed() >= delay) {
                    json!({"status":"ok","keyboard_frame_id":"matched"})
                } else {
                    json!({"status":"miss","managed_window_id":12,"observed_app":"Editor","reason_code":"title_mismatch"})
                })
            }).await;
            if settles.is_some() {
                assert_eq!(result["status"], "ok");
            } else {
                assert_eq!(result["status"], "window_mismatch");
                assert_eq!(result["reason_code"], "title_mismatch");
                assert_eq!(result["observed_app"], "Editor");
                assert!(result.get("keyboard_frame_id").is_none());
                assert!(result.get("managed_window_id").is_none());
                assert_eq!(start.elapsed(), Duration::from_millis(500));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn longer_window_wait_ends_on_cancellation_or_a_lost_grant() {
        let start = tokio::time::Instant::now();
        let limit = Duration::from_millis(MAX_WAIT_FOR_MS);
        let cancel = CancellationToken::new();
        let lost = poll_for_window(limit, false, &cancel, || {
            std::future::ready(json!({"status":"unavailable","reason":"session_changed"}))
        })
        .await;
        assert_eq!(lost["reason"], "session_changed");
        assert_eq!(start.elapsed(), Duration::ZERO);

        let (reply, ()) = tokio::join!(
            poll_for_window(limit, false, &cancel, std::future::pending),
            async {
                tokio::time::sleep(Duration::from_millis(25)).await;
                cancel.cancel();
            }
        );
        assert_eq!(reply["status"], "cancelled");
        assert_eq!(start.elapsed(), Duration::from_millis(25));
    }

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

#[cfg(test)]
mod interaction_tests;
