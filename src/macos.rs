#[cfg(target_os = "macos")]
mod peer;
#[cfg(target_os = "macos")]
pub(crate) use peer::verify_model_connection;

use std::{
    future::Future, io, num::NonZeroU16, path::PathBuf, process::Stdio, sync::Arc, time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{Mutex, mpsc, oneshot, watch},
    task::JoinHandle,
};

use crate::keyboard_input::{NamedKey, validate_text};
use crate::natural::{GroundingFrame, VisionBudget};
use crate::observation::VisualRequest;
use crate::ollama::Ollama;

const MAX_PNG_BYTES: usize = 32 * 1024 * 1024;
const MAX_REPLY_BYTES: u64 = (MAX_PNG_BYTES.div_ceil(3) * 4 + 4096) as u64;
const FRAME_LIMIT: &str = "The screenshot exceeds the capture limit. Use a screen description or select a lower resolution.";
const MAX_PIXELS: u64 = 32 * 1024 * 1024;
const PANEL_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub(crate) struct Desktop {
    requests: mpsc::Sender<Pending>,
    input: Arc<Mutex<()>>,
    vision_budget: VisionBudget,
    shutdown: watch::Sender<bool>,
    worker: Arc<Mutex<Option<JoinHandle<()>>>>,
}

enum Request {
    Status,
    Inspect {
        session_id: String,
        query: Option<String>,
        within_ref: Option<String>,
    },
    Screenshot,
    DescriptionFrame,
    CheckSession,
    MonitorModel,
    PressKey(KeyPress),
    TextStep(TextStep),
    PointerStep(PointerStep),
    VerifyPointer(PointerCommit),
    CommitPointer(PointerCommit),
}

impl Request {
    fn sends_input(&self) -> bool {
        matches!(
            self,
            Self::PressKey(_) | Self::TextStep(_) | Self::PointerStep(_) | Self::CommitPointer(_)
        )
    }
}

#[derive(Deserialize, serde::Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeyPress {
    /// Session ID from a fresh screenshot taken with the target app focused.
    session_id: String,
    /// Frame ID from that screenshot, usable for one key press.
    frame_id: String,
    key: NamedKey,
    #[schemars(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_focus_ref: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TypeText {
    /// Session ID from a fresh screenshot of the focused app.
    session_id: String,
    /// Frame ID from that screenshot.
    frame_id: String,
    /// Literal text, up to 256 Unicode characters. Line breaks use Return.
    text: String,
    #[schemars(skip)]
    expected_focus_ref: Option<String>,
}

#[derive(Clone, Deserialize, serde::Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PointerMove {
    /// Session ID from a fresh screenshot of the display.
    session_id: String,
    /// Frame ID from that screenshot.
    frame_id: String,
    /// Zero-based horizontal screenshot pixel.
    x: u32,
    /// Zero-based vertical screenshot pixel.
    y: u32,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Click {
    #[serde(flatten)]
    target: PointerMove,
    /// Optional pixel region covering the target and its identifying context.
    verification_region: Option<crate::verification::Region>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Scroll {
    #[serde(flatten)]
    target: PointerMove,
    /// Optional pixel region covering the target and its identifying context.
    verification_region: Option<crate::verification::Region>,
    /// Number of lines, from -24 to 24 excluding zero. Positive means down or right.
    steps: i32,
    axis: ScrollAxis,
}

#[derive(Clone, Copy, Deserialize, serde::Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ScrollAxis {
    Vertical,
    Horizontal,
}

#[derive(Clone, Copy, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PointerGesture {
    Click,
    Scroll { axis: ScrollAxis, steps: i32 },
}

#[derive(serde::Serialize)]
struct PointerStep {
    #[serde(flatten)]
    target: PointerMove,
    action_id: String,
    first: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    gesture: Option<PointerGesture>,
    #[serde(skip_serializing_if = "Option::is_none")]
    verification_region: Option<crate::verification::Region>,
}

#[derive(Clone, serde::Serialize)]
struct PointerCommit {
    session_id: String,
    action_id: String,
    return_hover_frame: bool,
}

enum PointerActivation {
    Move,
    Gesture(PointerGesture, Option<crate::verification::Region>),
}

#[derive(Default)]
struct PointerProgress {
    moved: bool,
    committing: bool,
    recovery: Option<Frame>,
}

impl PointerProgress {
    fn click_result(self, result: Result<(), PanelError>) -> CallToolResult {
        let Err(error) = result else {
            return CallToolResult::structured(json!({
                "status": "sent", "pointer_motion": "dispatched", "input_dispatch": "dispatched",
            }));
        };
        let motion = if self.moved {
            "dispatched"
        } else if error.outcome_unknown {
            "unknown"
        } else {
            "not_dispatched"
        };
        let status = if error.outcome_unknown {
            "outcome_unknown"
        } else if self.moved {
            "not_activated"
        } else {
            "rejected_before_dispatch"
        };
        let mut fields = json!({
            "status": status, "message": error.message, "pointer_motion": motion,
            "input_dispatch": if self.committing && error.outcome_unknown { "unknown" } else { "not_dispatched" },
            "observe_before_retry": self.moved || error.outcome_unknown,
        });
        if let Some(frame) = self.recovery {
            fields["recovery_frame"] = json!({
                "source": "monitor", "session_id": frame.session_id, "frame_id": frame.id,
                "pixel_size": frame.size, "input_eligible": true, "pointer_eligible": true, "keyboard_eligible": false,
            });
            let mut response = CallToolResult::structured_error(fields);
            response
                .content
                .push(ContentBlock::image(STANDARD.encode(frame.png), "image/png"));
            response
        } else {
            CallToolResult::structured_error(fields)
        }
    }
}

#[derive(serde::Serialize)]
struct TextStep {
    session_id: String,
    frame_id: String,
    action_id: String,
    first: bool,
    last: bool,
    character: char,
}

#[derive(Clone, Copy, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum InputPace {
    Immediate,
    Natural,
    NaturalFast,
    Slow,
}

impl InputPace {
    fn gap(self, previous: char, rng: &mut fastrand::Rng) -> Duration {
        let percent = match self {
            Self::Immediate => return Duration::ZERO,
            Self::Natural => 100,
            Self::NaturalFast => 65,
            Self::Slow => 200,
        };
        let pause = match previous {
            '.' | '!' | '?' | '\n' => rng.u64(35..=65),
            ch if ch.is_whitespace() => rng.u64(15..=30),
            _ => 0,
        };
        Duration::from_millis(((rng.u64(80..=110) + pause) * percent + 50) / 100)
    }
}

struct Pending {
    request: Request,
    input: Option<InputAction>,
    result: oneshot::Sender<Result<Observation, PanelError>>,
}

#[derive(Clone)]
pub(crate) struct InputAction {
    id: uuid::Uuid,
    state: watch::Sender<InputState>,
}

#[derive(Clone, Copy, Default)]
struct InputState {
    submitted: bool,
    cancelled: bool,
}

impl InputAction {
    fn new() -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            state: watch::channel(InputState::default()).0,
        }
    }

    fn submit(&self) -> bool {
        self.state.send_if_modified(|state| {
            if state.cancelled {
                return false;
            }
            state.submitted = true;
            true
        })
    }

    fn cancel(&self) -> bool {
        self.state.send_modify(|state| state.cancelled = true);
        self.state.borrow().submitted
    }

    async fn cancelled(&self) {
        let mut state = self.state.subscribe();
        let _ = state.wait_for(|state| state.cancelled).await;
    }

    async fn delay(&self, duration: Duration) {
        tokio::select! {
            _ = self.cancelled() => (),
            _ = tokio::time::sleep(duration) => (),
        }
    }
}

struct CancelOnDrop(InputAction);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub(crate) async fn cancellable_input<F: Future<Output = CallToolResult>>(
    cancelled: impl Future<Output = ()>,
    dispatch: impl FnOnce(InputAction) -> F,
) -> CallToolResult {
    let action = CancelOnDrop(InputAction::new());
    let work = dispatch(action.0.clone());
    tokio::pin!(work);
    tokio::select! {
        biased;
        _ = cancelled => {
            let submitted = action.0.cancel();
            if submitted {
                // Keep the input slot until the panel has drained any forwarded command.
                let drained = work.await;
                if let Some(mut progress) = drained.structured_content {
                    if let Some(count) = progress.get("characters_sent").and_then(|n| n.as_u64()) {
                        progress["characters_confirmed"] = json!(count);
                        progress["characters_requested"] = json!(count);
                        progress["current_character_uncertain"] = json!(false);
                    }
                    if let Some(fields) = progress.as_object_mut() && fields.contains_key("pointer_motion") {
                        if fields.remove("recovery_frame").is_some() {
                            progress["message"] = json!("The target changed. Input was cancelled before the recovery frame was delivered.");
                        }
                        progress["cancelled"] = json!(true);
                        progress["observe_before_retry"] = json!(true);
                        return CallToolResult::structured_error(progress);
                    }
                    if progress.get("characters_confirmed").is_some() || progress.get("scroll_steps_confirmed").is_some() {
                        progress["cancelled"] = json!(true);
                        if progress["status"] == "sent" { progress["observe_before_retry"] = json!(true); }
                        return CallToolResult::structured_error(progress);
                    }
                }
                PanelError {
                    message: "Input cancelled after submission.".into(),
                    outcome_unknown: true,
                    scroll_progress: None,
                }.into_tool_result()
            } else {
                CallToolResult::structured_error(json!({
                    "status": "rejected_before_dispatch",
                    "message": "Input cancelled before submission.",
                    "observe_before_retry": false,
                }))
            }
        }
        response = &mut work => response,
    }
}

struct PanelError {
    message: String,
    outcome_unknown: bool,
    scroll_progress: Option<(u32, u32)>,
}

impl PanelError {
    fn with_scroll_progress(mut self, sent: u32, total: u32) -> Self {
        self.scroll_progress = Some((sent, total));
        self.message = format!("Confirmed {sent} of {total} scroll steps. {}", self.message);
        self
    }

    fn into_tool_result(self) -> CallToolResult {
        if let Some((sent, total)) = self.scroll_progress {
            let status = if self.outcome_unknown {
                "outcome_unknown"
            } else if sent > 0 {
                "partially_sent"
            } else {
                "rejected_before_dispatch"
            };
            return CallToolResult::structured_error(
                json!({"status":status,"scroll_steps_confirmed":sent,
                "scroll_steps_requested":total,"current_dispatch_uncertain":self.outcome_unknown,
                "observe_before_retry":sent > 0 || self.outcome_unknown,"message":self.message}),
            );
        }
        if self.outcome_unknown {
            return CallToolResult::structured_error(json!({
                "status": "outcome_unknown",
                "message": format!("{} Inspect the display before retrying.", self.message),
                "observe_before_retry": true,
            }));
        }
        tool_error(self.message)
    }
}

impl From<String> for PanelError {
    fn from(message: String) -> Self {
        Self {
            message,
            outcome_unknown: false,
            scroll_progress: None,
        }
    }
}

impl From<&str> for PanelError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum Reply {
    Disconnected {
        local_descriptions_enabled: Option<bool>,
    },
    Inspected {
        session_id: String,
        nodes: Vec<InspectionNode>,
        coverage_reason: Option<String>,
    },
    Connected {
        inspection_trusted: Option<bool>,
        session_id: String,
        png: Option<String>,
        keyboard_idle: Option<bool>,
        input_idle: Option<bool>,
        control_enabled: Option<bool>,
        input_pace: Option<InputPace>,
        frame_id: Option<String>,
        keyboard_eligible: Option<bool>,
        local_descriptions_enabled: Option<bool>,
        model_revision: Option<String>,
        native_size: Option<(u32, u32)>,
        model_pid: Option<u32>,
        model_instance: Option<u64>,
        model_port: Option<NonZeroU16>,
        model_name: Option<String>,
    },
    InputSent {
        input_pace: Option<InputPace>,
    },
    InputMoving,
    HoverChanged {
        session_id: String,
        action_id: String,
        frame_id: String,
        png: String,
    },
    InputScrolling {
        input_pace: InputPace,
    },
    Error {
        message: String,
    },
}

#[derive(Deserialize, serde::Serialize)]
struct InspectionNode {
    #[serde(rename = "ref")]
    reference: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent: Option<String>,
    role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(flatten)]
    states: std::collections::BTreeMap<String, serde_json::Value>,
}

impl InspectionNode {
    fn valid(&self) -> bool {
        uuid::Uuid::parse_str(&self.reference).is_ok()
            && self
                .parent
                .as_ref()
                .is_none_or(|id| uuid::Uuid::parse_str(id).is_ok())
            && matches!(
                self.role.as_str(),
                "group"
                    | "row"
                    | "button"
                    | "text_field"
                    | "check_box"
                    | "tab"
                    | "link"
                    | "radio_button"
                    | "combo_box"
                    | "menu_item"
                    | "slider"
                    | "disclosure"
            )
            && self.name.as_ref().is_none_or(|name| name.len() <= 256)
            && self.states.iter().all(|(key, value)| {
                matches!(
                    key.as_str(),
                    "enabled" | "checked" | "selected" | "focused" | "expanded"
                ) && (value.is_boolean()
                    || value.is_null()
                    || (key == "checked" && value == "mixed"))
            })
    }
}

enum Observation {
    Disconnected(Option<bool>),
    Inspected(serde_json::Value),
    Sharing {
        inspection_trusted: Option<bool>,
        session_id: String,
        keyboard_idle: Option<bool>,
        input_idle: Option<bool>,
        control_enabled: bool,
        input_pace: Option<InputPace>,
        local_descriptions_enabled: Option<bool>,
        model_revision: Option<String>,
    },
    InputSent(Option<InputPace>),
    InputMoving,
    HoverChanged(Frame),
    InputScrolling(InputPace),
    Frame(Frame),
    Rejected(String),
}

struct Frame {
    session_id: String,
    id: String,
    input_eligible: bool,
    keyboard_eligible: Option<bool>,
    model_identity: Option<(u32, u64)>,
    native_size: (u32, u32),
    model_revision: Option<String>,
    png: Vec<u8>,
    size: (u32, u32),
    local_descriptions_enabled: Option<bool>,
    model_port: Option<NonZeroU16>,
    model_name: Option<String>,
}

struct Panel {
    child: Child,
    writer: ChildStdin,
    reader: BufReader<ChildStdout>,
}

impl Desktop {
    pub(crate) fn new(panel: PathBuf) -> io::Result<Self> {
        if !panel.is_absolute() || !panel.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "The macOS sharing panel needs an existing absolute path: {}",
                    panel.display()
                ),
            ));
        }
        let (requests, pending) = mpsc::channel(4);
        let (shutdown, stopping) = watch::channel(false);
        let worker = tokio::spawn(run_panel(panel, pending, stopping));
        Ok(Self {
            requests,
            input: Arc::new(Mutex::new(())),
            vision_budget: VisionBudget::default(),
            shutdown,
            worker: Arc::new(Mutex::new(Some(worker))),
        })
    }

    pub(crate) async fn stop(&self) {
        self.shutdown.send_replace(true);
        if let Some(worker) = self.worker.lock().await.take() {
            let _ = worker.await;
        }
    }

    pub(crate) async fn status(&self) -> CallToolResult {
        let mut result = match self.request(Request::Status).await {
            Ok(Observation::Sharing {
                session_id,
                keyboard_idle,
                input_idle,
                inspection_trusted,
                control_enabled,
                input_pace,
                local_descriptions_enabled,
                ..
            }) => {
                let mut status = json!({
                    "status": "sharing",
                    "capture_available": true,
                    "source": "monitor",
                    "keyboard_frame_required": true,
                    "keyboard_scope": "focused_control_on_shared_display",
                    "supports_expected_focus": false,
                    "session_id": session_id,
                    "control_enabled": control_enabled,
                });
                if let Some(trusted) = inspection_trusted {
                    status["supports_window_inspection"] = json!(true);
                    status["window_inspection_trusted"] = json!(trusted);
                    status["supports_reference_click"] = json!(false);
                    status["supports_targeted_typing"] = json!(false);
                }
                if let Some(idle) = keyboard_idle {
                    status["keyboard_idle"] = json!(idle);
                }
                if let Some(idle) = input_idle {
                    status["input_idle"] = json!(idle);
                }
                if let Some(pace) = input_pace {
                    status["input_pace"] = json!(pace);
                }
                if let Some(enabled) = local_descriptions_enabled {
                    status["local_descriptions_enabled"] = json!(enabled);
                }
                status
            }
            Ok(Observation::Disconnected(local_descriptions_enabled)) => {
                let mut status = json!({
                    "status": "disconnected",
                    "capture_available": false,
                    "control_enabled": false,
                });
                if let Some(enabled) = local_descriptions_enabled {
                    status["local_descriptions_enabled"] = json!(enabled);
                }
                status
            }
            Ok(_) => return tool_error("The sharing panel returned an unexpected response."),
            Err(error) => return error.into_tool_result(),
        };
        result["supports_focused_description"] = json!(true);
        result["supports_visual_location"] = json!(true);
        CallToolResult::structured(result)
    }

    pub(crate) async fn inspect_window(
        &self,
        query: crate::observation::WindowInspection,
    ) -> CallToolResult {
        let unavailable = |message: &str, action: &str, visual: bool| {
            crate::observation::inspection_failure("unavailable", message, action, visual)
        };
        if let Err(message) = query.validate() {
            return unavailable(message, "Correct the inspection request.", false);
        }
        if query.match_status {
            return crate::observation::inspection_failure(
                "unsupported",
                "Native status matching requires a supported Linux X11 panel.",
                "Use ordinary window inspection.",
                false,
            );
        }
        if query.document_only {
            return crate::observation::inspection_failure(
                "unsupported",
                "This panel does not support document-only inspection.",
                "Use ordinary window inspection.",
                false,
            );
        }
        if query
            .within_ref
            .as_ref()
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_err())
        {
            return crate::observation::inspection_failure(
                "stale_ref",
                "Invalid inspection reference.",
                "Inspect the current window again.",
                false,
            );
        }
        let session_id = match self.request(Request::Status).await {
            Ok(Observation::Sharing {
                session_id,
                inspection_trusted: Some(true),
                ..
            }) => session_id,
            Ok(Observation::Sharing {
                inspection_trusted: Some(false),
                ..
            }) => {
                return unavailable(
                    "The panel lacks macOS Accessibility permission.",
                    "Use a screenshot of the shared display.",
                    true,
                );
            }
            Ok(Observation::Sharing { .. }) => {
                return unavailable(
                    "This panel does not support window inspection.",
                    "Use a screenshot of the shared display.",
                    true,
                );
            }
            _ => {
                return unavailable(
                    "There is no verified display grant.",
                    "Check desktop_status.",
                    false,
                );
            }
        };
        if query
            .session_id
            .as_ref()
            .is_some_and(|expected| expected != &session_id)
        {
            return crate::observation::inspection_failure(
                "session_changed",
                "The requested sharing session changed.",
                "Check desktop_status and inspect the current window.",
                false,
            );
        }
        let result = self
            .request(Request::Inspect {
                session_id: session_id.clone(),
                query: query.query,
                within_ref: query.within_ref,
            })
            .await;
        if !matches!(self.request(Request::CheckSession).await, Ok(Observation::Sharing {session_id: id, inspection_trusted: Some(true), ..}) if id == session_id)
        {
            return unavailable(
                "The grant or Accessibility permission changed.",
                "Check desktop_status.",
                false,
            );
        }
        match result {
            Ok(Observation::Inspected(data)) => CallToolResult::structured(data),
            Err(error) if error.message == "Stale inspection reference." => {
                crate::observation::inspection_failure(
                    "stale_ref",
                    "The reference expired or its window changed.",
                    "Inspect the current window again.",
                    false,
                )
            }
            _ => unavailable(
                "The focused window could not be inspected within the shared display.",
                "Use a screenshot of the shared display.",
                true,
            ),
        }
    }

    pub(crate) async fn screenshot(&self) -> CallToolResult {
        match self.frame(Request::Screenshot).await {
            Ok(frame) => {
                let mut metadata = json!({
                    "source": "monitor",
                    "session_id": frame.session_id,
                    "frame_id": frame.id,
                    "input_eligible": frame.input_eligible,
                    "pixel_size": frame.size,
                });
                if let Some(eligible) = frame.keyboard_eligible {
                    metadata["keyboard_eligible"] = json!(eligible);
                    metadata["pointer_eligible"] = json!(frame.input_eligible);
                }
                crate::screenshot_result(&frame.png, metadata)
            }
            Err(error) => error.into_tool_result(),
        }
    }

    pub(crate) async fn describe_observation(
        &self,
        request: Option<VisualRequest>,
    ) -> CallToolResult {
        let permit = match self.vision_budget.acquire() {
            Ok(permit) => permit,
            Err(message) => return tool_error(message),
        };
        let (session_id, mode_revision) = match self.request(Request::Status).await {
            Ok(
                Observation::Sharing {
                    local_descriptions_enabled: Some(false),
                    ..
                }
                | Observation::Disconnected(Some(false)),
            ) => return local_descriptions_disabled(),
            Ok(Observation::Sharing {
                session_id,
                model_revision: Some(revision),
                ..
            }) => (session_id, revision),
            Ok(Observation::Sharing { .. }) => {
                return tool_error(
                    "Update the sharing panel to enable private local descriptions.",
                );
            }
            Ok(Observation::Disconnected(_)) => {
                return tool_error("Start sharing in the panel.");
            }
            Ok(_) => return tool_error("The sharing panel returned an unexpected response."),
            Err(error) => return error.into_tool_result(),
        };
        let frame = match self.frame(Request::DescriptionFrame).await {
            Ok(frame) => frame,
            Err(error) => return error.into_tool_result(),
        };
        if frame.session_id != session_id {
            return tool_error("Sharing changed before the description could start.");
        }
        if frame.local_descriptions_enabled == Some(false) {
            return local_descriptions_disabled();
        }
        if frame.model_revision.as_deref() != Some(&mode_revision) {
            return tool_error("Local description settings changed. Take a fresh observation.");
        }
        let (Some(port), Some(model_name), Some((pid, instance))) =
            (frame.model_port, frame.model_name, frame.model_identity)
        else {
            return tool_error("Set up the private local model in the sharing panel first.");
        };
        // The panel owns live model selection and endpoint allocation. CLI/fixture
        // environment settings must not override a ready, process-verified panel.
        let Ok(model) = Ollama::new(port.get(), Duration::from_secs(120)) else {
            return tool_error("Could not initialize the private local model client.");
        };
        let model = model
            .with_panel_settings(Some(port), Some(model_name))
            .with_macos_process(pid, instance);
        let preview = GroundingFrame::with_permit(frame.png, permit);
        let inference = crate::observation::describe_rendered_frame(
            request,
            &model,
            &frame.id,
            preview,
            frame.size,
            frame.native_size,
        );
        let session_id = session_id.as_str();
        let mode_revision = mode_revision.as_str();
        let check = |probe| async move {
            match self.request(probe).await {
                Ok(Observation::Sharing {
                    session_id: id,
                    local_descriptions_enabled: Some(false),
                    ..
                }) if id == session_id => Err(local_descriptions_disabled()),
                Ok(Observation::Sharing {
                    session_id: id,
                    model_revision: Some(revision),
                    ..
                }) if id == session_id && revision == mode_revision => Ok(()),
                Ok(Observation::Sharing { session_id: id, .. }) if id == session_id => Err(
                    tool_error("Local model settings changed before the description was ready."),
                ),
                _ => Err(tool_error(
                    "Sharing ended before the description was ready.",
                )),
            }
        };
        tokio::pin!(inference);
        let mut poll = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_millis(250),
            Duration::from_millis(250),
        );
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut result = loop {
            tokio::select! {
                biased;
                _ = poll.tick() => if let Err(error) = check(Request::MonitorModel).await { return error; },
                result = &mut inference => match result {
                    Ok(value) => break value,
                    Err(message) => return tool_error(message),
                }
            }
        };
        if let Err(error) = check(Request::CheckSession).await {
            return error;
        }
        result["session_id"] = json!(session_id);
        CallToolResult::structured(result)
    }

    pub(crate) async fn press_key(&self, press: KeyPress, action: InputAction) -> CallToolResult {
        if press.expected_focus_ref.is_some() {
            return unsupported_expected_focus();
        }
        if uuid::Uuid::parse_str(&press.session_id).is_err()
            || uuid::Uuid::parse_str(&press.frame_id).is_err()
        {
            return tool_error("Use the session ID and frame ID from a fresh screenshot.");
        }
        let Ok(_input) = self.input.try_lock() else {
            return tool_error("Another input action is in progress.");
        };
        match self.request_input(Request::PressKey(press), &action).await {
            Ok(Observation::InputSent(None)) => {
                CallToolResult::structured(json!({"status": "sent"}))
            }
            Ok(Observation::Disconnected(_)) => {
                tool_error("Start a sharing session with keyboard input enabled.")
            }
            Ok(_) => tool_error("The sharing panel returned an unexpected response."),
            Err(error) => error.into_tool_result(),
        }
    }

    pub(crate) async fn type_text(&self, text: TypeText, action: InputAction) -> CallToolResult {
        if text.expected_focus_ref.is_some() {
            return unsupported_expected_focus();
        }
        if let Err(message) = validate_text(&text.text) {
            return tool_error(message);
        }
        if uuid::Uuid::parse_str(&text.session_id).is_err()
            || uuid::Uuid::parse_str(&text.frame_id).is_err()
        {
            return tool_error("Use the session ID and frame ID from a fresh screenshot.");
        }
        let Ok(_input) = self.input.try_lock() else {
            return tool_error("Another input action is in progress.");
        };
        let characters = text.text.chars().count();
        let action_id = action.id.to_string();
        let mut rng = fastrand::Rng::new();
        for (sent, character) in text.text.chars().enumerate() {
            let last = sent + 1 == characters;
            let result = self
                .request_input(
                    Request::TextStep(TextStep {
                        session_id: text.session_id.clone(),
                        frame_id: text.frame_id.clone(),
                        action_id: action_id.clone(),
                        first: sent == 0,
                        last,
                        character,
                    }),
                    &action,
                )
                .await;
            let pace = match result {
                Ok(Observation::InputSent(Some(pace))) => pace,
                other => {
                    let reason = match other {
                        Ok(Observation::Disconnected(_)) => "Keyboard sharing disconnected.".into(),
                        Err(error) => error,
                        _ => "The sharing panel returned an unexpected reply.".into(),
                    };
                    let status = if reason.outcome_unknown {
                        "outcome_unknown"
                    } else if sent > 0 {
                        "partially_sent"
                    } else {
                        "rejected_before_dispatch"
                    };
                    return CallToolResult::structured_error(json!({
                        "status": status, "characters_confirmed": sent, "characters_requested": characters,
                        "current_character_uncertain": reason.outcome_unknown,
                        "observe_before_retry": sent > 0 || reason.outcome_unknown,
                        "message": format!("Confirmed {sent} of {characters} characters. {}", reason.message),
                    }));
                }
            };
            if !last {
                action.delay(pace.gap(character, &mut rng)).await;
            }
        }
        CallToolResult::structured(json!({"status": "sent", "characters_sent": characters}))
    }

    pub(crate) async fn move_pointer(
        &self,
        target: PointerMove,
        action: InputAction,
    ) -> CallToolResult {
        match self
            .pointer_action(
                target,
                PointerActivation::Move,
                &action,
                &mut PointerProgress::default(),
            )
            .await
        {
            Ok(()) => CallToolResult::structured(json!({"status": "sent"})),
            Err(error) => error.into_tool_result(),
        }
    }

    pub(crate) async fn click(&self, request: Click, action: InputAction) -> CallToolResult {
        let mut progress = PointerProgress::default();
        let result = self
            .pointer_action(
                request.target,
                PointerActivation::Gesture(PointerGesture::Click, request.verification_region),
                &action,
                &mut progress,
            )
            .await;
        progress.click_result(result)
    }

    pub(crate) async fn scroll(&self, request: Scroll, action: InputAction) -> CallToolResult {
        if !(-24..=24).contains(&request.steps) || request.steps == 0 {
            return tool_error("Scroll steps must be between -24 and 24 and cannot be zero.");
        }
        let gesture = PointerGesture::Scroll {
            axis: request.axis,
            steps: request.steps,
        };
        match self
            .pointer_action(
                request.target,
                PointerActivation::Gesture(gesture, request.verification_region),
                &action,
                &mut PointerProgress::default(),
            )
            .await
        {
            Ok(()) => CallToolResult::structured(
                json!({"status": "sent", "scroll_steps_confirmed":request.steps.unsigned_abs(), "scroll_steps_requested":request.steps.unsigned_abs(), "current_dispatch_uncertain":false}),
            ),
            Err(error) => error.into_tool_result(),
        }
    }

    async fn pointer_action(
        &self,
        target: PointerMove,
        activation: PointerActivation,
        action: &InputAction,
        progress: &mut PointerProgress,
    ) -> Result<(), PanelError> {
        if uuid::Uuid::parse_str(&target.session_id).is_err()
            || uuid::Uuid::parse_str(&target.frame_id).is_err()
        {
            return Err("Use the session ID and frame ID from a fresh screenshot.".into());
        }
        let Ok(_input) = self.input.try_lock() else {
            return Err("Another input action is in progress.".into());
        };
        let action_id = action.id.to_string();
        let (gesture, region) = match activation {
            PointerActivation::Gesture(gesture, region) => (Some(gesture), region),
            PointerActivation::Move => (None, None),
        };
        for step in 0..120 {
            match self
                .request_input(
                    Request::PointerStep(PointerStep {
                        target: target.clone(),
                        action_id: action_id.clone(),
                        first: step == 0,
                        gesture,
                        verification_region: region,
                    }),
                    action,
                )
                .await
            {
                Ok(Observation::InputMoving) => {
                    progress.moved = true;
                    action.delay(Duration::from_millis(16)).await;
                }
                Ok(Observation::InputSent(None)) => {
                    progress.moved = true;
                    if let Some(gesture) = gesture {
                        // Give Quartz a run-loop turn to deliver the final move and hover state.
                        action.delay(Duration::from_millis(25)).await;
                        let commit = PointerCommit {
                            session_id: target.session_id,
                            action_id,
                            return_hover_frame: matches!(gesture, PointerGesture::Click),
                        };
                        self.commit_pointer(commit, gesture, action, progress)
                            .await?;
                    }
                    return Ok(());
                }
                Ok(Observation::Disconnected(_)) => {
                    return Err("Pointer sharing disconnected.".into());
                }
                Ok(_) => return Err("The sharing panel returned an unexpected reply.".into()),
                Err(message) => return Err(message),
            }
        }
        Err("Pointer movement did not finish. Take a fresh screenshot before retrying.".into())
    }

    async fn commit_pointer(
        &self,
        commit: PointerCommit,
        gesture: PointerGesture,
        action: &InputAction,
        progress: &mut PointerProgress,
    ) -> Result<(), PanelError> {
        match self
            .request_input(Request::VerifyPointer(commit.clone()), action)
            .await?
        {
            Observation::InputSent(None) => {}
            Observation::Disconnected(_) => return Err("Pointer sharing disconnected.".into()),
            _ => return Err("The sharing panel returned an unexpected verification reply.".into()),
        }
        let limit = match gesture {
            PointerGesture::Click => 1,
            PointerGesture::Scroll { steps, .. } => steps.unsigned_abs(),
        };
        for sent in 0..limit {
            progress.committing = true;
            let reason = match self
                .request_input(Request::CommitPointer(commit.clone()), action)
                .await
            {
                Ok(Observation::InputSent(None)) => return Ok(()),
                Ok(Observation::HoverChanged(frame)) => {
                    progress.recovery = Some(frame);
                    return Err("The target changed after moving. Inspect the returned frame before retrying.".into());
                }
                Ok(Observation::InputScrolling(
                    pace @ (InputPace::Natural | InputPace::NaturalFast | InputPace::Slow),
                )) if sent + 1 < limit => {
                    let gap = match pace {
                        InputPace::Slow => 110,
                        _ => 55,
                    };
                    action.delay(Duration::from_millis(gap)).await;
                    continue;
                }
                Ok(Observation::Disconnected(_)) => "Pointer sharing disconnected.".into(),
                Ok(_) => PanelError {
                    message: "The sharing panel returned an unexpected pointer reply.".into(),
                    outcome_unknown: true,
                    scroll_progress: None,
                },
                Err(error) => error,
            };
            return Err(match gesture {
                PointerGesture::Click => reason,
                PointerGesture::Scroll { .. } => reason.with_scroll_progress(sent, limit),
            });
        }
        Err("The pointer action did not finish.".into())
    }

    async fn frame(&self, request: Request) -> Result<Frame, PanelError> {
        match self.request(request).await? {
            Observation::Frame(frame) => Ok(frame),
            Observation::Disconnected(_) => Err("Start sharing in the panel.".into()),
            _ => Err("The sharing panel returned an unexpected response.".into()),
        }
    }

    async fn request(&self, request: Request) -> Result<Observation, PanelError> {
        self.queue(request, None).await
    }

    async fn request_input(
        &self,
        request: Request,
        input: &InputAction,
    ) -> Result<Observation, PanelError> {
        if input.state.borrow().cancelled {
            return Err("Input cancelled.".into());
        }
        self.queue(request, Some(input.clone())).await
    }

    async fn queue(
        &self,
        request: Request,
        input: Option<InputAction>,
    ) -> Result<Observation, PanelError> {
        let sends_input = request.sends_input();
        let (result, receive) = oneshot::channel();
        self.requests
            .try_send(Pending {
                request,
                input,
                result,
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => "The sharing panel is busy. Try again.",
                mpsc::error::TrySendError::Closed(_) => "The sharing panel is unavailable.",
            })?;
        receive.await.map_err(|_| PanelError {
            outcome_unknown: sends_input,
            .."The sharing panel is unavailable.".into()
        })?
    }
}

async fn run_panel(
    path: PathBuf,
    mut pending: mpsc::Receiver<Pending>,
    mut stopping: watch::Receiver<bool>,
) {
    let mut panel: Option<Panel> = None;
    loop {
        let Some(Pending {
            request,
            input,
            result,
        }) = (tokio::select! {
            biased;
            _ = stopping.changed() => break,
            request = pending.recv() => request,
        })
        else {
            break;
        };
        if result.is_closed() {
            continue;
        }
        if let Some(active) = panel.as_mut()
            && !matches!(active.child.try_wait(), Ok(None))
        {
            panel = None;
        }
        if panel.is_none() {
            if matches!(
                request,
                Request::CheckSession
                    | Request::MonitorModel
                    | Request::DescriptionFrame
                    | Request::PressKey(_)
                    | Request::TextStep(_)
                    | Request::PointerStep(_)
                    | Request::VerifyPointer(_)
                    | Request::CommitPointer(_)
            ) {
                let _ = result.send(Ok(Observation::Disconnected(None)));
                continue;
            }
            match Panel::spawn(&path) {
                Ok(active) => panel = Some(active),
                Err(_) => {
                    let _ = result.send(Err("Could not launch the sharing panel.".into()));
                    continue;
                }
            }
        }
        let active = panel.as_mut().expect("the panel was started above");
        // Keep the exchange alive after MCP cancellation to relay the stop
        // signal and drain the old reply before working on the next request.
        let outcome = tokio::select! {
            biased;
            _ = stopping.changed() => break,
            outcome = active.exchange(request, input.as_ref()) => outcome,
        };
        let response = match outcome {
            Ok(Observation::Rejected(message)) if message == "macOS input cancelled." => {
                Err("Input cancelled.".into())
            }
            Ok(Observation::Rejected(message)) => Err(message.into()),
            Ok(observation) => Ok(observation),
            Err(error) => {
                if let Some(active) = panel.take() {
                    active.close().await;
                }
                Err(error)
            }
        };
        let _ = result.send(response);
    }
    if let Some(active) = panel {
        active.close().await;
    }
}

impl Panel {
    fn spawn(path: &std::path::Path) -> io::Result<Self> {
        let mut child = Command::new(path)
            .arg("--window-inspection-v1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let writer = child.stdin.take().expect("stdin was piped");
        let reader = BufReader::new(child.stdout.take().expect("stdout was piped"));
        Ok(Self {
            child,
            writer,
            reader,
        })
    }

    async fn close(self) {
        let Self {
            mut child,
            writer,
            mut reader,
        } = self;
        // The panel treats EOF as a normal quit, which lets it terminate an
        // Ollama process it started. A hung panel is killed on drop.
        // Keep draining replies so a pending write cannot block or raise SIGPIPE.
        drop(writer);
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            let mut sink = tokio::io::sink();
            tokio::select! {
                _ = child.wait() => {}
                _ = tokio::io::copy(&mut reader, &mut sink) => {
                    let _ = child.wait().await;
                }
            }
        })
        .await;
    }

    async fn exchange(
        &mut self,
        request: Request,
        input: Option<&InputAction>,
    ) -> Result<Observation, PanelError> {
        let command = match &request {
            Request::Status | Request::CheckSession => "status\n".into(),
            Request::MonitorModel => "model_guard\n".into(),
            Request::Inspect {
                session_id,
                query,
                within_ref,
            } => format!(
                "inspect {}\n",
                json!({"session_id":session_id,"query":query,"within_ref":within_ref})
            ),
            Request::Screenshot => "screenshot\n".into(),
            Request::DescriptionFrame => "description_frame\n".into(),
            Request::PressKey(press) => format!("press_key {}\n", json!(press)),
            Request::TextStep(step) => format!("type_text_step {}\n", json!(step)),
            Request::PointerStep(step) => format!("move_pointer_step {}\n", json!(step)),
            Request::VerifyPointer(commit) => format!("verify_pointer {}\n", json!(commit)),
            Request::CommitPointer(commit) => format!("commit_pointer {}\n", json!(commit)),
        };
        let command = if let Some(input) = input {
            if !input.submit() {
                return Ok(Observation::Rejected("Input cancelled.".into()));
            }
            format!("input {} {command}", input.id)
        } else {
            command
        };
        let unavailable = "The sharing panel closed. Try again to reopen it.";
        let timed_out = "The sharing panel did not respond in time.";
        let deadline = tokio::time::Instant::now() + PANEL_TIMEOUT;
        let sends_input = request.sends_input();
        let write =
            tokio::time::timeout_at(deadline, self.writer.write_all(command.as_bytes())).await;
        if !matches!(write, Ok(Ok(()))) {
            return Err(PanelError {
                outcome_unknown: sends_input,
                ..if write.is_err() {
                    timed_out
                } else {
                    unavailable
                }
                .into()
            });
        }
        let closed = if sends_input {
            "The sharing panel closed."
        } else {
            unavailable
        };
        let read = Self::read_reply(&mut self.reader, request, closed);
        let exchange = async {
            if let Some(input) = input {
                tokio::pin!(read);
                tokio::select! {
                    biased;
                    _ = input.cancelled() => {
                        let cancel = format!("cancel_input {}\n", input.id);
                        self.writer.write_all(cancel.as_bytes()).await.map_err(|_| closed)?;
                        // Poll the same read so bytes already received stay part of this reply.
                        read.await
                    },
                    reply = &mut read => reply,
                }
            } else {
                read.await
            }
        };
        let message = match tokio::time::timeout_at(deadline, exchange).await {
            Ok(Ok(observation)) => return Ok(observation),
            Ok(Err(message)) => message,
            Err(_) => timed_out.into(),
        };
        Err(PanelError {
            message,
            outcome_unknown: sends_input,
            scroll_progress: None,
        })
    }

    async fn read_reply(
        reader: &mut BufReader<ChildStdout>,
        request: Request,
        closed: &str,
    ) -> Result<Observation, String> {
        let mut line = Vec::new();
        reader
            .take(if matches!(request, Request::Inspect { .. }) {
                65536
            } else {
                MAX_REPLY_BYTES
            })
            .read_until(b'\n', &mut line)
            .await
            .map_err(|_| closed)?;
        if line.is_empty() {
            return Err(closed.into());
        }
        if line.last() != Some(&b'\n') {
            return Err("The sharing panel returned an incomplete or oversized reply.".into());
        }
        decode_reply(request, &line)
    }
}

fn decode_reply(request: Request, line: &[u8]) -> Result<Observation, String> {
    let invalid = "The sharing panel returned an invalid reply.";
    match serde_json::from_slice::<Reply>(line).map_err(|_| invalid)? {
        Reply::Disconnected {
            local_descriptions_enabled,
        } => Ok(Observation::Disconnected(local_descriptions_enabled)),
        Reply::InputMoving if matches!(request, Request::PointerStep(_)) => {
            Ok(Observation::InputMoving)
        }
        Reply::HoverChanged {
            session_id,
            action_id,
            frame_id,
            png,
        } => {
            let Request::CommitPointer(commit) = request else {
                return Err(invalid.into());
            };
            let uuid = |id: &str| uuid::Uuid::parse_str(id).map_err(|_| invalid.to_owned());
            if !commit.return_hover_frame
                || uuid(&session_id)? != uuid(&commit.session_id)?
                || uuid(&action_id)? != uuid(&commit.action_id)?
                || png.len() > crate::MAX_SCREENSHOT_BYTES.div_ceil(3) * 4
            {
                return Err(invalid.into());
            }
            let frame = decode_frame(session_id, Some(frame_id), &png, None, None, None)?;
            if frame.png.len() > crate::MAX_SCREENSHOT_BYTES {
                return Err(invalid.into());
            }
            Ok(Observation::HoverChanged(frame))
        }
        Reply::InputScrolling { input_pace } if matches!(request, Request::CommitPointer(_)) => {
            Ok(Observation::InputScrolling(input_pace))
        }
        Reply::InputSent { input_pace: None }
            if matches!(
                request,
                Request::PressKey(_)
                    | Request::PointerStep(_)
                    | Request::VerifyPointer(_)
                    | Request::CommitPointer(_)
            ) =>
        {
            Ok(Observation::InputSent(None))
        }
        Reply::InputSent {
            input_pace: Some(pace),
        } if matches!(request, Request::TextStep(_)) => Ok(Observation::InputSent(Some(pace))),
        Reply::Error { message } if !message.is_empty() && message.len() <= 1024 => {
            Ok(Observation::Rejected(message))
        }
        Reply::Inspected {
            session_id,
            nodes,
            coverage_reason,
        } => {
            if !matches!(request, Request::Inspect {session_id: expected, ..} if expected == session_id)
                || nodes.len() > 48
                || !nodes.iter().all(InspectionNode::valid)
                || coverage_reason
                    .as_deref()
                    .is_some_and(|s| !matches!(s, "inspection_limit" | "unverified_subtree"))
            {
                return Err(invalid.into());
            }
            let mut view = json!({"session_id":session_id, "status":"ok", "source":"accessibility", "scope":"focused_shared_window", "coverage": if coverage_reason.is_some() { "partial" } else { "complete" }, "nodes": nodes});
            if let Some(reason) = coverage_reason {
                view["coverage_reason"] = json!(reason);
                view["next_action"] = json!(
                    "Narrow the inspection with a group reference or a query for the intended control."
                );
            }
            Ok(Observation::Inspected(view))
        }
        Reply::Connected {
            inspection_trusted,
            session_id,
            png,
            keyboard_idle,
            input_idle,
            control_enabled,
            input_pace,
            frame_id,
            keyboard_eligible,
            local_descriptions_enabled,
            model_port,
            model_name,
            model_revision,
            native_size,
            model_pid,
            model_instance,
        } if !session_id.is_empty() && session_id.len() <= 128 => match (request, png) {
            (Request::Status | Request::CheckSession | Request::MonitorModel, None)
                if frame_id.is_none()
                    && keyboard_eligible.is_none()
                    && model_port.is_none()
                    && model_name.is_none()
                    && native_size.is_none() =>
            {
                Ok(Observation::Sharing {
                    inspection_trusted,
                    session_id,
                    keyboard_idle,
                    input_idle,
                    control_enabled: control_enabled.unwrap_or(false),
                    input_pace,
                    local_descriptions_enabled,
                    model_revision,
                })
            }
            (request @ (Request::Screenshot | Request::DescriptionFrame), Some(png))
                if keyboard_idle.is_none()
                    && input_idle.is_none()
                    && control_enabled.is_none()
                    && input_pace.is_none()
                    && (keyboard_eligible != Some(true) || frame_id.is_some())
                    && (!matches!(request, Request::DescriptionFrame)
                        || (frame_id.is_none() && keyboard_eligible.is_none())) =>
            {
                if model_name
                    .as_deref()
                    .is_some_and(|name| !crate::ollama::valid_model_name(name))
                {
                    return Err(invalid.into());
                }
                decode_frame(
                    session_id,
                    frame_id,
                    &png,
                    local_descriptions_enabled,
                    model_port,
                    model_name,
                )
                .map(|mut frame| {
                    if let Some((width, height)) = native_size.filter(|&(w, h)| w > 0 && h > 0) {
                        frame.native_size = (width, height);
                    }
                    frame.keyboard_eligible = keyboard_eligible;
                    frame.model_identity = model_pid.zip(model_instance);
                    frame.model_revision = model_revision;
                    Observation::Frame(frame)
                })
                .or_else(|message| {
                    if message == FRAME_LIMIT {
                        Ok(Observation::Rejected(message))
                    } else {
                        Err(message)
                    }
                })
            }
            _ => Err(invalid.into()),
        },
        _ => Err(invalid.into()),
    }
}

fn decode_frame(
    session_id: String,
    frame_id: Option<String>,
    encoded: &str,
    local_descriptions_enabled: Option<bool>,
    model_port: Option<NonZeroU16>,
    model_name: Option<String>,
) -> Result<Frame, String> {
    let invalid = "The sharing panel returned an invalid PNG.";
    if encoded.len() > MAX_PNG_BYTES.div_ceil(3) * 4 {
        return Err(invalid.into());
    }
    let png = STANDARD.decode(encoded).map_err(|_| invalid)?;
    if png.len() > MAX_PNG_BYTES {
        return Err(invalid.into());
    }
    let reader = png::Decoder::new(io::Cursor::new(png.as_slice()))
        .read_info()
        .map_err(|_| invalid)?;
    let size = reader.info().size();
    if reader.info().animation_control.is_some() {
        return Err(invalid.into());
    }
    if u64::from(size.0) * u64::from(size.1) > MAX_PIXELS {
        return Err(FRAME_LIMIT.into());
    }
    let input_eligible = frame_id.is_some();
    let id = match frame_id {
        Some(id) if uuid::Uuid::parse_str(&id).is_ok() => id,
        Some(_) => return Err("The sharing panel returned an invalid frame ID.".into()),
        None => uuid::Uuid::new_v4().to_string(),
    };
    Ok(Frame {
        session_id,
        id,
        input_eligible,
        keyboard_eligible: None,
        model_identity: None,
        native_size: size,
        model_revision: None,
        png,
        size,
        local_descriptions_enabled,
        model_port,
        model_name,
    })
}

fn local_descriptions_disabled() -> CallToolResult {
    tool_error("Local descriptions are off. Use the screenshot tool to observe the display.")
}

fn tool_error(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message.into())])
}

fn unsupported_expected_focus() -> CallToolResult {
    CallToolResult::structured_error(json!({
        "status": "rejected_before_dispatch",
        "message": "Post-input focus verification is unavailable on macOS.",
        "observe_before_retry": false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspection_wire_validates_session_refs_state_and_private_fields() {
        let request = || Request::Inspect {
            session_id: "grant".into(),
            query: None,
            within_ref: None,
        };
        let node = json!({"ref":uuid::Uuid::new_v4().to_string(),"role":"check_box","name":"Share updates","checked":"mixed","enabled":null});
        let reply = |session: &str, nodes: serde_json::Value| {
            json!({"status":"inspected","session_id":session,"nodes":nodes,"coverage_reason":"unverified_subtree"}).to_string()
        };
        let data = reply("grant", json!([node]));
        let Ok(Observation::Inspected(view)) = decode_reply(request(), data.as_bytes()) else {
            panic!("expected scoped AX nodes")
        };
        assert_eq!(view["nodes"][0], node);
        assert_eq!(view["coverage"], "partial");
        assert!(decode_reply(Request::Screenshot, data.as_bytes()).is_err());
        assert!(decode_reply(request(), reply("expired", json!([node])).as_bytes()).is_err());
        for (field, value) in [
            ("value", json!("fixture-private-text")),
            ("selected", json!("false")),
            ("ref", json!("reused")),
        ] {
            let mut bad = node.clone();
            bad[field] = value;
            assert!(decode_reply(request(), reply("grant", json!([bad])).as_bytes()).is_err());
        }
    }

    #[tokio::test]
    async fn revoked_inspection_discards_labels_before_delivery() {
        let (requests, mut pending) = mpsc::channel::<Pending>(4);
        let desktop = Desktop {
            requests,
            input: Arc::new(Mutex::new(())),
            vision_budget: VisionBudget::default(),
            shutdown: watch::channel(false).0,
            worker: Arc::new(Mutex::new(None)),
        };
        let panel = tokio::spawn(async move {
            for (step, wire) in [
                json!({"status":"connected","session_id":"view-only","inspection_trusted":true}),
                json!({"status":"inspected","session_id":"view-only","nodes":[{"ref":uuid::Uuid::new_v4().to_string(),"role":"button","name":"fixture-private-label"}]}),
                json!({"status":"disconnected"}),
            ].into_iter().enumerate() {
                let pending = pending.recv().await.unwrap();
                assert!(matches!((step, &pending.request), (0, Request::Status) | (1, Request::Inspect{..}) | (2, Request::CheckSession)));
                assert!(pending.result.send(decode_reply(pending.request, wire.to_string().as_bytes()).map_err(Into::into)).is_ok());
            }
        });
        let result = desktop
            .inspect_window(crate::observation::WindowInspection {
                session_id: None,
                query: None,
                within_ref: None,
                match_status: false,
                document_only: false,
            })
            .await;
        assert_eq!(result.is_error, Some(true));
        assert!(
            !serde_json::to_string(&result)
                .unwrap()
                .contains("fixture-private-label")
        );
        panel.await.unwrap();
    }

    #[test]
    fn natural_fast_scales_the_same_keyboard_gaps() {
        let mut natural = fastrand::Rng::with_seed(83);
        let mut natural_fast = natural.clone();
        for ch in "Sample text!\nNext.".chars() {
            let gap = InputPace::Natural.gap(ch, &mut natural).as_millis();
            let faster_gap = InputPace::NaturalFast
                .gap(ch, &mut natural_fast)
                .as_millis();
            assert_eq!(faster_gap, (gap as f64 * 0.65).round() as u128);
        }
    }

    #[test]
    fn recognizes_panel_input_pace_values() {
        for pace in ["immediate", "natural", "natural_fast", "slow"] {
            let reply = json!({"status": "connected", "session_id": "session", "input_pace": pace});
            let Ok(Observation::Sharing {
                input_pace: Some(decoded),
                ..
            }) = decode_reply(Request::Status, reply.to_string().as_bytes())
            else {
                panic!("Panel status did not decode for {pace}");
            };
            assert_eq!(json!(decoded), pace);
        }
    }

    #[tokio::test]
    async fn cancellation_distinguishes_unsubmitted_and_forwarded_input() {
        let rejected = cancellable_input(std::future::ready(()), |_| async {
            panic!("cancelled input must never start");
        })
        .await;
        assert_eq!(
            rejected.structured_content.unwrap()["status"],
            "rejected_before_dispatch"
        );

        let (forwarded, interrupt) = oneshot::channel();
        let partial = cancellable_input(async { interrupt.await.unwrap() }, |action| async move {
            assert!(action.submit()); forwarded.send(()).unwrap(); action.cancelled().await;
            CallToolResult::structured_error(json!({"status":"partially_sent","characters_confirmed":1,"characters_requested":4,"current_character_uncertain":false,"observe_before_retry":true}))
        }).await;
        let progress = partial.structured_content.unwrap();
        assert_eq!(progress["characters_confirmed"], 1);
        assert_eq!(progress["cancelled"], true);
        assert_eq!(progress["current_character_uncertain"], false);

        let (submitted, cancel) = oneshot::channel();
        let unknown = cancellable_input(async { cancel.await.unwrap() }, |action| async move {
            assert!(action.submit());
            submitted.send(()).unwrap();
            action.cancelled().await;
            assert!(!action.submit());
            tool_error("Input cancelled.")
        })
        .await;
        let outcome = unknown.structured_content.unwrap();
        assert_eq!(outcome["status"], "outcome_unknown");
        assert_eq!(outcome["observe_before_retry"], true);
    }

    #[test]
    fn rejects_a_reply_for_the_wrong_request() {
        let status = br#"{"status":"connected","session_id":"session"}"#;
        assert!(matches!(
            decode_reply(Request::Status, status),
            Ok(Observation::Sharing {
                keyboard_idle: None,
                input_idle: None,
                ..
            })
        ));
        assert!(decode_reply(Request::Screenshot, status).is_err());
    }

    #[test]
    fn only_the_requested_click_can_return_a_hover_frame() {
        let session_id = uuid::Uuid::new_v4().to_string();
        let action_id = uuid::Uuid::new_v4().to_string();
        let commit = PointerCommit {
            session_id: session_id.clone(),
            action_id: action_id.clone(),
            return_hover_frame: true,
        };
        let reply = json!({
            "status":"hover_changed", "session_id":session_id, "action_id":action_id,
            "frame_id":uuid::Uuid::new_v4().to_string(),
            "png":STANDARD.encode(include_bytes!("../fixtures/test-editor.png")),
        });
        let decode = |request, value: &serde_json::Value| {
            decode_reply(request, value.to_string().as_bytes())
        };
        assert!(decode(Request::VerifyPointer(commit.clone()), &reply).is_err());
        let mut legacy = commit.clone();
        legacy.return_hover_frame = false;
        assert!(decode(Request::CommitPointer(legacy), &reply).is_err());
        for field in ["session_id", "action_id", "frame_id", "png"] {
            let mut invalid = reply.clone();
            invalid[field] = match field {
                "session_id" | "action_id" => json!(uuid::Uuid::new_v4().to_string()),
                _ => json!("invalid"),
            };
            assert!(
                decode(Request::CommitPointer(commit.clone()), &invalid).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn a_lost_acknowledgement_is_uncertain_only_for_the_submitted_phase() {
        for (moved, committing, motion, activation) in [
            (false, false, "unknown", "not_dispatched"),
            (true, false, "dispatched", "not_dispatched"),
            (true, true, "dispatched", "unknown"),
        ] {
            let progress = PointerProgress {
                moved,
                committing,
                recovery: None,
            };
            let error = PanelError {
                outcome_unknown: true,
                .."Panel closed".into()
            };
            let fields = progress
                .click_result(Err(error))
                .structured_content
                .unwrap();
            assert_eq!(fields["status"], "outcome_unknown");
            assert_eq!(fields["pointer_motion"], motion);
            assert_eq!(fields["input_dispatch"], activation);
            assert!(fields.get("recovery_frame").is_none());
        }
    }

    #[test]
    fn rejects_non_png_data() {
        let screenshot = br#"{"status":"connected","session_id":"session","png":"YWJj"}"#;
        assert!(decode_reply(Request::Screenshot, screenshot).is_err());
    }

    #[tokio::test]
    async fn typed_progress_distinguishes_rejection_and_lost_acknowledgement() {
        for (count, unknown, status) in [
            (0, false, "rejected_before_dispatch"),
            (1, false, "partially_sent"),
            (1, true, "outcome_unknown"),
        ] {
            let (requests, mut pending) = mpsc::channel::<Pending>(4);
            let desktop = Desktop {
                requests,
                input: Arc::new(Mutex::new(())),
                vision_budget: VisionBudget::default(),
                shutdown: watch::channel(false).0,
                worker: Arc::new(Mutex::new(None)),
            };
            let worker = tokio::spawn(async move {
                for _ in 0..count {
                    let event = pending.recv().await.unwrap();
                    assert!(matches!(event.request, Request::TextStep(_)));
                    assert!(
                        event
                            .result
                            .send(Ok(Observation::InputSent(Some(InputPace::Immediate))))
                            .is_ok()
                    );
                }
                let event = pending.recv().await.unwrap();
                assert!(
                    event
                        .result
                        .send(Err(PanelError {
                            message: "fixture interruption".into(),
                            outcome_unknown: unknown,
                            scroll_progress: None
                        }))
                        .is_ok()
                );
            });
            let input = TypeText {
                session_id: uuid::Uuid::new_v4().to_string(),
                frame_id: uuid::Uuid::new_v4().to_string(),
                text: "ab".into(),
                expected_focus_ref: None,
            };
            let result = desktop.type_text(input, InputAction::new()).await;
            let fields = result.structured_content.unwrap();
            assert_eq!(fields["characters_confirmed"], count);
            assert_eq!(fields["current_character_uncertain"], unknown);
            assert_eq!(fields["observe_before_retry"], unknown || count > 0);
            assert_eq!(fields["status"], status);
            worker.await.unwrap();
        }
    }

    #[tokio::test]
    async fn changed_model_revision_interrupts_an_inflight_description() {
        use axum::{Router, routing::post};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (started, mut received) = mpsc::channel(1);
        let service = tokio::spawn(async move {
            let route = Router::new().route(
                "/api/chat",
                post(move || {
                    let started = started.clone();
                    async move {
                        let _ = started.send(()).await;
                        std::future::pending::<String>().await
                    }
                }),
            );
            axum::serve(listener, route).await.unwrap();
        });
        let (requests, mut pending) = mpsc::channel::<Pending>(4);
        let desktop = Desktop {
            requests,
            input: Arc::new(Mutex::new(())),
            vision_budget: VisionBudget::default(),
            shutdown: watch::channel(false).0,
            worker: Arc::new(Mutex::new(None)),
        };
        let panel = tokio::spawn(async move {
            let opaque = |revision| json!({"status":"connected","session_id":"grant","local_descriptions_enabled":true,"model_revision":revision});
            let initial = opaque("a");
            let mut data = initial.clone();
            data["png"] = json!(STANDARD.encode(include_bytes!("../fixtures/test-editor.png")));
            data["model_port"] = json!(port);
            data["model_pid"] = json!(std::process::id());
            data["model_instance"] = json!(test_model_instance());
            data["model_name"] = json!("test-vision:latest");
            for value in [initial.clone(), data] {
                let next = pending.recv().await.unwrap();
                let _ = next.result.send(
                    decode_reply(next.request, value.to_string().as_bytes()).map_err(Into::into),
                );
            }
            loop {
                let guard = pending.recv().await.unwrap();
                assert!(matches!(guard.request, Request::MonitorModel));
                let change = received.try_recv().is_ok();
                let value = if change {
                    opaque("off-then-on")
                } else {
                    initial.clone()
                };
                let _ = guard.result.send(
                    decode_reply(guard.request, value.to_string().as_bytes()).map_err(Into::into),
                );
                if change {
                    break;
                }
            }
        });
        let result =
            tokio::time::timeout(Duration::from_secs(5), desktop.describe_observation(None))
                .await
                .unwrap();
        assert_eq!(result.is_error, Some(true));
        assert!(
            result.content[0]
                .as_text()
                .unwrap()
                .text
                .contains("settings changed")
        );
        panel.await.unwrap();
        service.abort();
    }

    fn test_model_instance() -> u64 {
        #[cfg(target_os = "macos")]
        return super::peer::process_instance(std::process::id()).unwrap();
        #[cfg(not(target_os = "macos"))]
        return 1;
    }

    #[test]
    fn unsupported_safety_fields_are_rejected_for_mac_input() {
        let mut key = json!({"session_id":"s","frame_id":"f","key":"enter"});
        key["idempotency_key"] = json!("request-1");
        assert!(serde_json::from_value::<KeyPress>(key).is_err());
        let click = json!({"session_id":"s","frame_id":"f","x":1,"y":2});
        assert!(serde_json::from_value::<Click>(click.clone()).is_ok());
        let mut unsupported = click;
        unsupported["expected_result"] = json!({});
        assert!(serde_json::from_value::<Click>(unsupported).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn expected_focus_is_rejected_before_mac_keyboard_input_is_queued() {
        let (requests, mut pending) = mpsc::channel::<Pending>(4);
        let desktop = Desktop {
            requests,
            input: Arc::new(Mutex::new(())),
            vision_budget: VisionBudget::default(),
            shutdown: watch::channel(false).0,
            worker: Arc::new(Mutex::new(None)),
        };
        let mut args = json!({
            "session_id": uuid::Uuid::new_v4().to_string(),
            "frame_id": uuid::Uuid::new_v4().to_string(),
            "key": "enter",
        });
        let original: KeyPress = serde_json::from_value(args.clone()).unwrap();
        assert_eq!(json!(original), args);

        args["expected_focus_ref"] = json!(uuid::Uuid::new_v4().to_string());
        let key = serde_json::from_value(args.clone()).unwrap();
        args.as_object_mut().unwrap().remove("key");
        args["text"] = json!("one");
        let text = serde_json::from_value(args).unwrap();
        let replies = tokio::time::timeout(Duration::from_secs(1), async {
            [
                desktop.press_key(key, InputAction::new()).await,
                desktop.type_text(text, InputAction::new()).await,
            ]
        })
        .await
        .expect("focus verification requests must not wait for the panel");
        for reply in replies {
            assert_eq!(reply.is_error, Some(true));
            let fields = reply.structured_content.unwrap();
            assert_eq!(fields["status"], "rejected_before_dispatch");
            assert_eq!(fields["observe_before_retry"], false);
        }
        assert!(matches!(
            pending.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn unsupported_resolution_is_a_recoverable_panel_rejection() {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 8192, 4320);
            encoder.set_depth(png::BitDepth::One);
            encoder.set_color(png::ColorType::Grayscale);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&vec![0; 1024 * 4320])
                .unwrap();
        }
        let reply =
            json!({"status":"connected","session_id":"session","png":STANDARD.encode(bytes)});
        assert!(
            matches!(decode_reply(Request::Screenshot,reply.to_string().as_bytes()),Ok(Observation::Rejected(message)) if message == FRAME_LIMIT)
        );
    }

    #[test]
    fn missing_keyboard_focus_preserves_pointer_eligibility() {
        let reply = json!({
            "status": "connected", "session_id": "session",
            "frame_id": uuid::Uuid::new_v4().to_string(), "keyboard_eligible": false,
            "png": STANDARD.encode(include_bytes!("../fixtures/test-editor.png")),
        });
        let result = decode_reply(Request::Screenshot, reply.to_string().as_bytes());
        assert!(matches!(
            result,
            Ok(Observation::Frame(Frame {
                input_eligible: true,
                keyboard_eligible: Some(false),
                ..
            }))
        ));
        let mut invalid = reply;
        invalid["frame_id"] = serde_json::Value::Null;
        invalid["keyboard_eligible"] = json!(true);
        assert!(decode_reply(Request::Screenshot, invalid.to_string().as_bytes()).is_err());
    }

    #[test]
    fn description_frame_cannot_supply_an_input_id() {
        let input_id = uuid::Uuid::new_v4().to_string();
        let reply = json!({
            "status": "connected",
            "session_id": "session",
            "frame_id": input_id,
            "png": STANDARD.encode(include_bytes!("../fixtures/test-editor.png")),
        })
        .to_string();
        assert!(decode_reply(Request::Screenshot, reply.as_bytes()).is_ok());
        assert!(decode_reply(Request::DescriptionFrame, reply.as_bytes()).is_err());
    }

    #[tokio::test]
    async fn focused_description_requires_the_capture_session_at_delivery() {
        use axum::{Json, Router, routing::post};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let model_server = tokio::spawn(async move {
            let router = Router::new().route(
                "/api/chat",
                post(|Json(request): Json<serde_json::Value>| async move {
                    assert_eq!(request["model"], "test-vision:latest");
                    Json(json!({
                        "message": {"content": r#"{"status":"answered","answer":"Save"}"#}
                    }))
                }),
            );
            axum::serve(listener, router).await.unwrap();
        });
        let (requests, mut pending) = mpsc::channel::<Pending>(4);
        let desktop = Desktop {
            requests,
            input: Arc::new(Mutex::new(())),
            vision_budget: VisionBudget::default(),
            shutdown: watch::channel(false).0,
            worker: Arc::new(Mutex::new(None)),
        };
        let panel = tokio::spawn(async move {
            for (delivery_session, delivery_revision) in [
                ("session", "initial"),
                ("new-session", "initial"),
                ("session", "reenabled"),
            ] {
                let status = pending.recv().await.unwrap();
                assert!(matches!(status.request, Request::Status));
                let reply = br#"{"status":"connected","session_id":"session","local_descriptions_enabled":true,"model_revision":"initial"}"#;
                assert!(
                    status
                        .result
                        .send(decode_reply(Request::Status, reply).map_err(Into::into))
                        .is_ok()
                );

                let capture = pending.recv().await.unwrap();
                assert!(matches!(capture.request, Request::DescriptionFrame));
                let reply = json!({
                    "status": "connected",
                    "session_id": "session",
                    "png": STANDARD.encode(include_bytes!("../fixtures/test-editor.png")),
                    "local_descriptions_enabled": true,
                    "model_revision":"initial",
                    "model_port": port,
                    "model_pid": std::process::id(),
                    "model_instance": test_model_instance(),
                    "model_name": "test-vision:latest",
                });
                let frame = decode_reply(Request::DescriptionFrame, reply.to_string().as_bytes());
                assert!(capture.result.send(frame.map_err(Into::into)).is_ok());

                let check = loop {
                    let next = pending.recv().await.unwrap();
                    if matches!(next.request, Request::CheckSession) {
                        break next;
                    }
                    assert!(matches!(next.request, Request::MonitorModel));
                    let current = br#"{"status":"connected","session_id":"session","local_descriptions_enabled":true,"model_revision":"initial"}"#;
                    let _ = next
                        .result
                        .send(decode_reply(Request::MonitorModel, current).map_err(Into::into));
                };
                let reply = json!({
                    "status": "connected",
                    "session_id": delivery_session,
                    "local_descriptions_enabled": true,
                    "model_revision":delivery_revision,
                });
                let session = decode_reply(Request::CheckSession, reply.to_string().as_bytes());
                assert!(check.result.send(session.map_err(Into::into)).is_ok());
            }
        });

        let question = || {
            Some(VisualRequest::Question(
                String::from("Which action is visible?").try_into().unwrap(),
            ))
        };
        let answer = desktop.describe_observation(question()).await;
        let content = answer.structured_content.unwrap();
        assert_eq!(content["answer"], "Save");
        assert_eq!(content["session_id"], "session");

        let revoked = desktop.describe_observation(question()).await;
        assert_eq!(revoked.is_error, Some(true));
        assert!(revoked.structured_content.is_none());
        assert_eq!(
            revoked.content[0].as_text().unwrap().text,
            "Sharing ended before the description was ready."
        );
        let stale = desktop.describe_observation(question()).await;
        assert_eq!(stale.is_error, Some(true));
        assert!(
            stale.content[0]
                .as_text()
                .unwrap()
                .text
                .contains("settings changed")
        );
        panel.await.unwrap();
        model_server.abort();
    }

    #[tokio::test]
    async fn preview_locations_use_native_edges_and_preserve_narrow_boxes() {
        use axum::{Json, Router, routing::post};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let service = tokio::spawn(async move {
            let router = Router::new().route(
                "/api/chat",
                post(|| async {
                    let location = json!({
                        "status":"located","target":"edge","x":1000,"y":1000,
                        "bounds":{"left":999,"top":999,"right":1000,"bottom":1000},
                    });
                    Json(json!({"message":{"content":location.to_string()}}))
                }),
            );
            axum::serve(listener, router).await.unwrap();
        });
        let (requests, mut pending) = mpsc::channel::<Pending>(4);
        let desktop = Desktop {
            requests,
            input: Arc::new(Mutex::new(())),
            vision_budget: VisionBudget::default(),
            shutdown: watch::channel(false).0,
            worker: Arc::new(Mutex::new(None)),
        };
        // Fixture PNG is 480 × 300. A 999..1000 box collapses in that preview.
        let sizes = [(960u32, 600u32), (1920, 1200), (3840, 2400), (1621, 1013)];
        let panel = tokio::spawn(async move {
            for size in sizes {
                let status =
                    json!({"status":"connected","session_id":"grant","model_revision":"a"});
                loop {
                    let event = pending.recv().await.unwrap();
                    let final_check = matches!(event.request, Request::CheckSession);
                    let mut reply = status.clone();
                    if matches!(event.request, Request::DescriptionFrame) {
                        reply["native_size"] = json!(size);
                        reply["png"] =
                            json!(STANDARD.encode(include_bytes!("../fixtures/test-editor.png")));
                        reply["model_port"] = json!(port);
                        reply["model_pid"] = json!(std::process::id());
                        reply["model_instance"] = json!(test_model_instance());
                        reply["model_name"] = json!("vision");
                    }
                    let decoded = decode_reply(event.request, reply.to_string().as_bytes());
                    let _ = event.result.send(decoded.map_err(Into::into));
                    if final_check {
                        break;
                    }
                }
            }
        });
        for (width, height) in sizes {
            let request = VisualRequest::Locate("edge".to_owned().try_into().unwrap());
            let response = desktop.describe_observation(Some(request)).await;
            let fields = response.structured_content.unwrap();
            assert_eq!(fields["pixel_size"], json!([width, height]));
            assert_eq!(fields["point"], json!({"x":width-1,"y":height-1}));
            let left = crate::natural::normalized_pixel(999, width).unwrap();
            let top = crate::natural::normalized_pixel(999, height).unwrap();
            assert_eq!(
                fields["bounds"],
                json!({
                    "x":left,"y":top,"width":width-left,"height":height-top,
                })
            );
        }
        panel.await.unwrap();
        service.abort();
    }

    #[test]
    fn rejects_invalid_model_endpoints() {
        for port in ["0", "65536", r#""127.0.0.1:11434""#] {
            let reply =
                format!(r#"{{"status":"connected","session_id":"session","model_port":{port}}}"#);
            assert!(serde_json::from_str::<Reply>(&reply).is_err());
        }
    }
}
