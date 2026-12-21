//! Wire-level operations, static validation and evidence required for dispatch.
//! Resolve live evidence only when the corresponding operation is about to run.
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{
    MAX_STEPS, MAX_WAIT_FOR_MS, Observation, WindowMatch, Workflow, focus_context, focus_token,
};
use crate::{
    input::{self, Action},
    observation::ControlQuery,
};

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum WaitMode {
    Ready,
    /// Switch to a window already open. Stop early if a different window stays focused.
    Switch,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Step {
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
        /// Literal text. Each newline sends Enter, which can submit a form.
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

// An explicit reference or frame is self-contained. For implicit keyboard
// targets, a previous focus assertion is binding even inside a named window.
#[derive(Debug, PartialEq)]
pub(super) enum Guard {
    Explicit,
    Window,
    PreviousField,
}

impl Step {
    pub(super) fn name(&self) -> &'static str {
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

    pub(super) fn guard(&self, previous_requested_focus: bool) -> Guard {
        match self {
            Self::Click {
                control: Some(_), ..
            } => Guard::Window,
            Self::Type {
                frame_id: None,
                target_ref: None,
                ..
            }
            | Self::Key { frame_id: None, .. }
            | Self::Shortcut { frame_id: None, .. } => {
                if previous_requested_focus {
                    Guard::PreviousField
                } else {
                    Guard::Window
                }
            }
            _ => Guard::Explicit,
        }
    }

    pub(super) fn expected_focus(&self) -> Option<&str> {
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
            } => expected_focus_ref.as_deref(),
            _ => None,
        }
    }

    fn frame(&self) -> Option<&str> {
        match self {
            Self::Type { frame_id, .. }
            | Self::Key { frame_id, .. }
            | Self::Shortcut { frame_id, .. } => frame_id.as_deref(),
            Self::ClickAt { frame_id, .. } | Self::Drag { frame_id, .. } => Some(frame_id),
            _ => None,
        }
    }

    fn validate(&self) -> Result<(), String> {
        validate_ref(self.expected_focus())?;
        match self {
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
            }
            Step::Click {
                target_ref,
                control,
                expected_result,
                ..
            } => {
                match (target_ref, control) {
                    (Some(token), None) if input::valid_reference(token) => (),
                    (None, Some(query)) => query.validate()?,
                    _ => return Err("Click needs one exact control or a valid target_ref.".into()),
                }
                if let Some(expected) = expected_result {
                    if self.expected_focus().is_some() {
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
                ..
            } => {
                if target_ref.is_some() && frame_id.is_some() {
                    return Err("Type accepts a target_ref or a frame_id.".into());
                }
                crate::keyboard_input::validate_text(text)?;
                validate_ref(target_ref.as_deref())?;
            }
            Step::Shortcut { key, modifiers, .. } => {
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
            Step::Key { .. } | Step::ClickAt { .. } | Step::Drag { .. } => (),
        }
        Ok(())
    }

    pub(super) fn action(self, session_id: String, evidence: Option<String>) -> Action {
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
    pub(super) fn unsupported_requirement(&self, status: &Value) -> Option<&'static str> {
        if matches!(self.observe, Some(Observation::Document))
            && status["supports_document_inspection"] != true
        {
            return Some("This panel does not support document-only inspection.");
        }
        if matches!(self.observe, Some(Observation::StatusMatch))
            && status["supports_status_match"] != true
        {
            return Some("This panel does not support native status matching.");
        }
        for step in &self.steps {
            if let Step::Wait { control, mode, .. } = step {
                if control.is_some() && status["supports_workflow_control_wait"] != true {
                    return Some("This panel does not support waiting for a named control.");
                }
                if *mode == Some(WaitMode::Switch)
                    && status["supports_workflow_switch_wait"] != true
                {
                    return Some("This panel does not support fast window switches.");
                }
            }
        }
        None
    }

    pub(super) fn validate(&self) -> Result<(), String> {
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
        if let Some(view) = self.observe {
            view.validate(self.observe_query.as_deref())?;
        } else if self.observe_query.is_some() {
            return Err("Supply observe when setting observe_query.".into());
        }
        let mut previous_requested_focus = false;
        let mut has_window = self.window.is_some();
        let mut consumed = false;
        for step in &self.steps {
            if step.guard(previous_requested_focus) == Guard::Window && !has_window {
                return Err("Declare the intended window for named clicks. Keyboard steps need current evidence, a declared window, or verified focus from the previous step.".into());
            }
            if let Some(frame) = step.frame() {
                if !input::valid_reference(frame) {
                    return Err("Use the exact frame_id or keyboard_frame_id you observed.".into());
                }
                if consumed {
                    return Err("Earlier input consumes existing frames. Use a reference, a window guard or a new observation.".into());
                }
            }
            // A readiness check dispatches nothing. A checkbox can already
            // satisfy its transition. Only reject a provably unusable suffix.
            consumed |= !matches!(step, Step::Wait { .. } | Step::Check { .. });
            previous_requested_focus = step.expected_focus().is_some();
            has_window |= matches!(step, Step::Wait { .. });
            step.validate()?;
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

impl Guard {
    pub(super) async fn resolve(
        self,
        session_id: &str,
        window: Option<&WindowMatch>,
        previous: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, Value> {
        let field = match self {
            Self::Explicit => return Ok(None),
            Self::Window => None,
            Self::PreviousField => Some(previous.ok_or_else(|| {
                json!({"status":"miss","reason":"The preceding step supplied no verified keyboard focus."})
            })?),
        };
        let Some(window) = window else {
            return field
                .map(Some)
                .ok_or_else(|| json!({"status":"miss","reason":"No window guard supplied."}));
        };
        let checked =
            focus_context(session_id, window, None, false, field.as_deref(), cancel).await;
        if checked["status"] != "ok" {
            return Err(checked);
        }
        let token = focus_token(&checked);
        // Older panels ignore the field precondition and return a fresh,
        // weaker token. A successful window lookup alone is insufficient.
        if token.is_none() || field.is_some() && token != field {
            return Err(json!({
                "status":"miss", "reason_code":"unconfirmed_focus",
                "reason":"The panel could not confirm the requested keyboard evidence."
            }));
        }
        Ok(token)
    }
}
