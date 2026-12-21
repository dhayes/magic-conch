use std::{
    env, fs,
    future::Future,
    io,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result, ensure};
use rmcp::model::{CallToolResult, ContentBlock};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    task::JoinSet,
    time::{sleep, timeout},
};

use super::Controller;
use crate::input::Action;

const MAX_RESPONSE: usize = 192 * 1024 * 1024;
// JSON may use six bytes per escaped character, plus the request fields.
const MAX_REQUEST: usize = 8 * 1024;
const MAX_CONNECTIONS: usize = 32;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_BACKOFF: Duration = Duration::from_millis(250);

#[derive(Debug)]
struct RequestTooLarge;

impl std::fmt::Display for RequestTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The desktop request exceeds its size limit.")
    }
}

impl std::error::Error for RequestTooLarge {}

pub(super) fn request_size_check(request: &Request) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(request)?;
    if bytes.len() > MAX_REQUEST {
        return Err(RequestTooLarge.into());
    }
    Ok(bytes)
}

pub(crate) fn is_request_too_large(error: &anyhow::Error) -> bool {
    error.is::<RequestTooLarge>()
}
const TIMEOUT: Duration = Duration::from_secs(150);

#[derive(Deserialize, Serialize)]
pub(crate) enum Request {
    Status,
    StatusWithAccessibility,
    WaitForControl,
    Screenshot,
    LocateScreenText(super::perception::LocateText),
    SuggestWindowControl(super::perception::SuggestControl),
    Description,
    FocusedDescription(crate::observation::FocusedRequest),
    LocateVisual(crate::observation::LocateRequest),
    InspectDesktop {
        session_id: String,
    },
    FocusContext {
        session_id: String,
        window: super::focus_context::WindowMatch,
        #[serde(skip_serializing_if = "Option::is_none")]
        control: Option<crate::observation::ControlQuery>,
        #[serde(skip_serializing_if = "Option::is_none")]
        report_mismatch: Option<bool>,
        // Conjoin a field-bound observation with the window selector. Callers
        // must require the same token in the reply when this is present.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keyboard_frame_id: Option<String>,
    },
    InspectWindow {
        session_id: String,
        request: crate::observation::WindowInspection,
        exact: Option<crate::observation::ControlQuery>,
    },
    AccessibilityControl(crate::observation::ControlQuery),
    Input(Action),
    // Old panels have different consent and target guarantees.
    InputV2(Action),
    InputWithRecovery(Action),
    KeyHoldsV1(super::key_holds::KeyDown),
    VerifiedModel(Box<Request>),
    Natural(crate::natural::Instruction),
}

impl Request {
    pub(super) fn trace_label(&self) -> &'static str {
        match self {
            Self::Status | Self::StatusWithAccessibility => "desktop_status",
            Self::WaitForControl => "wait_for_control",
            Self::Screenshot => "screenshot request",
            Self::LocateScreenText(_) => "locate_screen_text",
            Self::SuggestWindowControl(_) => "suggest_window_control",
            Self::InspectDesktop { .. } => "inspect_desktop",
            Self::FocusContext { .. } => "X11 workflow focus",
            Self::InspectWindow { .. } => "inspect_window",
            Self::AccessibilityControl(_) => "accessibility lookup",
            Self::LocateVisual(_) | Self::FocusedDescription(_) | Self::Description => {
                "describe_screen"
            }
            Self::Natural(_) => "desktop_action",
            Self::KeyHoldsV1(_) => "key hold",
            Self::VerifiedModel(inner) => inner.trace_label(),
            Self::Input(action) | Self::InputV2(action) | Self::InputWithRecovery(action) => {
                match action {
                    Action::Click(_) | Action::ClickVerified(_) => "click",
                    Action::MoveAndClick(_) | Action::MoveAndClickVerified(_) => "move_and_click",
                    Action::ClickAccessible(_) => "click_accessible",
                    Action::Drag(_) => "drag",
                    Action::MovePointer(_) => "move_pointer",
                    Action::RightClick(_) => "right_click",
                    Action::Scroll(_) => "scroll request",
                    Action::TypeText(_) => "type_text",
                    Action::PressKey(_) => "press_key",
                    Action::PressShortcut(_) => "press_shortcut",
                }
            }
        }
    }

    pub(super) fn uses_model(&self) -> bool {
        matches!(
            self,
            Self::Natural(_)
                | Self::Description
                | Self::FocusedDescription(_)
                | Self::LocateVisual(_)
        )
    }
}

pub(super) struct Socket {
    listener: UnixListener,
    path: PathBuf,
    _lock: fs::File,
}

fn directory() -> Result<PathBuf> {
    let path =
        PathBuf::from(env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is required")?);
    validate_runtime_directory(&path)?;
    Ok(path.join("linux-desktop-mcp"))
}

pub(super) fn validate_runtime_directory(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute()
            && is_private_directory(path).context("Unable to inspect XDG_RUNTIME_DIR")?,
        "The current user needs a private XDG_RUNTIME_DIR"
    );
    Ok(())
}

fn effective_uid() -> libc::uid_t {
    // SAFETY: geteuid reads the calling process's effective user ID.
    unsafe { libc::geteuid() }
}

fn is_private_directory(path: &Path) -> io::Result<bool> {
    let info = fs::symlink_metadata(path)?;
    Ok(info.is_dir() && info.uid() == effective_uid() && info.mode() & 0o077 == 0)
}

fn verify_peer(stream: &UnixStream) -> Result<()> {
    ensure!(
        stream.peer_cred()?.uid() == effective_uid(),
        "The desktop socket peer belongs to another user"
    );
    Ok(())
}

// The app directory is user-private. The caller holds desktop.lock until cleanup ends.
fn remove_socket(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(info) => {
            ensure!(
                info.file_type().is_socket(),
                "An unexpected file occupies desktop.sock. Inspect and move it before restarting the panel."
            );
            fs::remove_file(path)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

impl Socket {
    pub(super) fn bind() -> Result<Self> {
        let path = directory()?;
        if let Err(error) = fs::DirBuilder::new().mode(0o700).create(&path)
            && error.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(error.into());
        }
        ensure!(
            is_private_directory(&path)?,
            "The desktop socket directory must be private"
        );
        let lock = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(path.join("desktop.lock"))?;
        lock.try_lock()
            .context("A desktop panel is already running")?;
        let path = path.join("desktop.sock");
        remove_socket(&path)?;
        let listener = UnixListener::bind(&path)?;
        Ok(Self {
            listener,
            path,
            _lock: lock,
        })
    }

    pub(super) async fn serve(&self, controller: Arc<Controller>) {
        let mut connections = JoinSet::new();
        loop {
            let (mut stream, _) = tokio::select! {
                biased;
                _ = connections.join_next(), if !connections.is_empty() => continue,
                incoming = accept_with_backoff(|| self.listener.accept()),
                    if connections.len() < MAX_CONNECTIONS => incoming,
            };
            if verify_peer(&stream).is_err() {
                continue;
            }
            let controller = controller.clone();
            connections.spawn(async move {
                let _ = async {
                    let request =
                        timeout(HANDSHAKE_TIMEOUT, read(&mut stream, MAX_REQUEST)).await??;
                    let request = serde_json::from_slice::<Request>(&request)?;
                    controller.respond(request, &mut stream).await
                }
                .await;
            });
        }
    }
}

async fn accept_with_backoff<T, F>(mut accept: impl FnMut() -> F) -> T
where
    F: Future<Output = io::Result<T>>,
{
    let mut reported = false;
    loop {
        match accept().await {
            Ok(connection) => return connection,
            Err(error) => {
                if !reported {
                    eprintln!("Could not accept a desktop socket connection: {error}");
                    reported = true;
                }
                sleep(ACCEPT_BACKOFF).await;
            }
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = remove_socket(&self.path);
    }
}

pub(super) async fn write(
    stream: &mut (impl AsyncWrite + Unpin),
    result: &CallToolResult,
) -> Result<()> {
    let bytes = serde_json::to_vec(result)?;
    ensure!(
        bytes.len() <= MAX_RESPONSE,
        "The frame exceeds the desktop response limit"
    );
    tokio::task::yield_now().await;
    timeout(TIMEOUT, async {
        stream.write_u32(bytes.len() as u32).await?;
        stream.write_all(&bytes).await
    })
    .await??;
    Ok(())
}

pub(crate) async fn call(request: Request) -> Result<CallToolResult> {
    // Natural previews may need an intent call and two 120-second vision calls.
    let natural = matches!(&request, Request::Natural(_))
        || matches!(&request, Request::VerifiedModel(inner) if matches!(inner.as_ref(), Request::Natural(_)));
    let deadline = if natural {
        Duration::from_secs(390)
    } else {
        TIMEOUT
    };
    let mut submitted = false;
    timeout(deadline, exchange(request, connect(), &mut submitted))
        .await
        .context("The desktop panel did not respond in time")?
}

pub(crate) async fn call_input(
    action: Action,
    cancelled: impl Future<Output = ()>,
) -> CallToolResult {
    tokio::pin!(cancelled);
    let report = super::InputReport::for_action(&action);
    let accessible = report.accessible;
    let verify = action.expected_result().is_some();
    if let Err(reason) = action.validate_expected_focus() {
        return report.error(false, reason);
    }
    if let Some(click) = action.accessible_click()
        && let Err(reason) = click.target()
    {
        return report.error(false, reason);
    }
    if let Some(expected) = action.expected_result()
        && let Err(reason) = expected.validate()
    {
        return report.error(false, reason);
    }
    let replay = action.has_idempotency_key();
    let keyboard = !action.uses_pointer();
    let recover_pointer = {
        // A successor panel may change after this check. The versioned
        // input message also carries the requirement to the receiver.
        let capability = if accessible {
            "supports_accessible_click"
        } else if matches!(action, Action::ClickVerified(_)) {
            "supports_paced_click_verification"
        } else {
            "supports_click_verification"
        };
        let panel = tokio::select! {
            biased;
            _ = &mut cancelled => return report.error(false, "Desktop input cancelled"),
            result = status() => result.structured_content,
        };
        let Some(status) = panel.filter(|status| status["status"] == "sharing") else {
            return report.error(false, "Start sharing in the panel.");
        };
        if status["supports_input_v2"] != true {
            return report.error(
                false,
                "Restart the sharing panel to use the current input safeguards.",
            );
        }
        if action.expected_focus_ref().is_some() && status["supports_expected_focus"] != true {
            return report.error(false, "Focus verification is unavailable for this share. Check desktop_status for available actions.");
        }
        if action
            .accessible_click()
            .is_some_and(|click| click.window_frame_id.is_some())
            && status["supports_workflow_v1"] != true
        {
            return report.error(
                false,
                "Window-scoped clicks are unavailable for this share.",
            );
        }
        let semantic_capability = match &action {
            Action::ClickAccessible(click) if click.target_ref.is_some() => {
                Some("supports_reference_click")
            }
            Action::TypeText(text) if text.target_ref.is_some() => Some("supports_targeted_typing"),
            _ => None,
        };
        if let Some(capability) = semantic_capability
            && status[capability] != true
        {
            return report.error(false, "This panel does not support this reference action. Check desktop_status for available actions.");
        }
        if matches!(action, Action::RightClick(_)) && status["supports_right_click"] != true {
            let reason = if status["supports_right_click"] == false {
                "Right-click requires a locally approved pointer control session."
            } else {
                "Restart the sharing panel to enable right-click."
            };
            return report.error(false, reason);
        }
        if matches!(action, Action::Drag(_)) && status["supports_drag"] != true {
            let reason = if status["supports_drag"] == false {
                "Drag requires a locally approved pointer control session."
            } else {
                "Restart the sharing panel to enable drag."
            };
            return report.error(false, reason);
        }
        if keyboard {
            let scope = status["keyboard_scope"].as_str();
            if !matches!(scope, Some("shared_display" | "focused_window_any_display")) {
                return report.error(
                    false,
                    if scope == Some("unavailable") {
                        "Keyboard control is unavailable for this share."
                    } else {
                        "Restart the sharing panel to use scoped keyboard control."
                    },
                );
            }
            if let Some(capability) = action.required_capability()
                && status[capability] != true
            {
                return report.error(
                    false,
                    "Restart the sharing panel to use keyboard shortcuts.",
                );
            }
            if replay && status["supports_keyboard_replay"] != true {
                return report.error(
                    false,
                    "Restart the sharing panel to enable keyboard retry protection.",
                );
            }
        } else if (accessible || verify) && status[capability] != true {
            if accessible {
                return report.complete(
                    super::AccessibleTargetFailure::unavailable(
                        "Accessible clicks are unavailable in this session. Use screenshot.",
                    )
                    .click_result(),
                    false,
                );
            }
            return report.error(false,
                "Click result verification is unavailable. Omit expected_result and observe the outcome.",
            );
        }
        action.pointer_context().is_some() && status["supports_pointer_recovery"] == true
    };
    input_exchange(action, recover_pointer, connect(), cancelled).await
}

async fn input_exchange(
    action: Action,
    recover_pointer: bool,
    connection: impl Future<Output = Result<UnixStream>>,
    cancelled: impl Future<Output = ()>,
) -> CallToolResult {
    let report = super::InputReport::for_action(&action);
    let request = if recover_pointer {
        Request::InputWithRecovery(action)
    } else {
        Request::InputV2(action)
    };
    let mut submitted = false;
    let result = tokio::select! {
        biased;
        _ = cancelled => return report.error(submitted, "Desktop input cancelled."),
        result = timeout(TIMEOUT, exchange(request, connection, &mut submitted)) => {
            result.context("The desktop panel did not respond in time").and_then(|result| result)
        }
    };
    result
        .map(|response| report.complete(response, true))
        .unwrap_or_else(|error| {
            let message = if is_request_too_large(&error) {
                return report.error(false, error.to_string());
            } else if submitted {
                "Desktop input acknowledgement unavailable. Observe the display before retrying."
            } else {
                "Desktop input was not submitted. Check desktop_status before retrying."
            };
            report.error(submitted, message)
        })
}

#[cfg(test)]
static TEST_CONNECTION: std::sync::Mutex<Option<UnixStream>> = std::sync::Mutex::new(None);

#[cfg(test)]
tokio::task_local! {
    static SCRIPTED_CONNECTIONS: std::cell::RefCell<std::collections::VecDeque<UnixStream>>;
}

/// Run one workflow future against a panel that checks each length-prefixed request in order.
#[cfg(test)]
pub(super) async fn with_scripted_panel<T>(
    exchanges: Vec<(serde_json::Value, CallToolResult)>,
    client: impl Future<Output = T>,
) -> T {
    assert!(
        exchanges.len() <= 64,
        "panel script exceeds its socket budget"
    );
    let mut connections = std::collections::VecDeque::new();
    let mut replies = Vec::new();
    for (request, reply) in exchanges {
        let (client, panel) = UnixStream::pair().unwrap();
        connections.push_back(client);
        replies.push((panel, request, reply));
    }

    let serve = async {
        for (mut panel, expected, reply) in replies {
            let request: serde_json::Value = receive_message(&mut panel).await.unwrap();
            assert_eq!(request, expected, "unexpected panel request");
            write(&mut panel, &reply).await.unwrap();
        }
    };
    let check_client = async {
        let result = client.await;
        SCRIPTED_CONNECTIONS.with(|connections| {
            assert!(
                connections.borrow().is_empty(),
                "workflow skipped a panel request"
            );
        });
        result
    };
    let run = SCRIPTED_CONNECTIONS.scope(std::cell::RefCell::new(connections), async {
        let (result, ()) = tokio::join!(check_client, serve);
        result
    });
    timeout(HANDSHAKE_TIMEOUT, run)
        .await
        .expect("scripted panel timed out")
}

pub(crate) async fn status() -> CallToolResult {
    read_status(false).await
}

pub(super) async fn status_with_accessibility() -> CallToolResult {
    read_status(true).await
}

async fn read_status(include_accessibility: bool) -> CallToolResult {
    let result = timeout(Duration::from_secs(5), async {
        let socket = match connect().await {
            Ok(socket) => socket,
            Err(error) if error.is::<PanelAbsent>() => {
                return Ok(CallToolResult::structured(serde_json::json!({
                    "status": "disconnected", "capture_available": false,
                    "reason": "panel_not_found",
                    "next_action": "If you want to share, open Linux Desktop MCP in the same graphical login as the client."
                })));
            }
            Err(error) => return Err(error),
        };
        let result = exchange(Request::Status, std::future::ready(Ok(socket)), &mut false).await?;
        ensure!(
            matches!(
                result
                    .structured_content
                    .as_ref()
                    .and_then(|data| data["status"].as_str()),
                Some("sharing" | "starting" | "disconnected"),
            ),
            "The desktop panel returned an invalid status."
        );
        if include_accessibility
            && result
                .structured_content
                .as_ref()
                .is_some_and(|fields| fields["supports_accessibility_readiness"] == true)
        {
            // A panel may be replaced between negotiation and the detailed request.
            let detailed = timeout(
                Duration::from_secs(2),
                exchange(Request::StatusWithAccessibility, connect(), &mut false),
            )
            .await;
            if let Ok(Ok(detailed)) = detailed
                && detailed.structured_content.as_ref().is_some_and(|fields| {
                    matches!(
                        fields["status"].as_str(),
                        Some("sharing" | "starting" | "disconnected")
                    ) && fields["accessibility_readiness"]["status"].is_string()
                })
            {
                return Ok(detailed);
            }
        }
        Ok::<_, anyhow::Error>(result)
    })
    .await
    .context("The desktop panel did not respond to status in time")
    .and_then(|result| result);
    result
        .map(|mut reply| {
            if let Some(fields) = reply.structured_content.as_mut()
                && fields["status"] == "disconnected"
                && fields.get("reason").is_none()
            {
                fields["reason"] = serde_json::json!("sharing_inactive");
                if fields.get("next_action").is_none() {
                    fields["next_action"] = serde_json::json!("The panel is open. If you want to share a view, select a display, leave keyboard and pointer control unchecked, and choose Start sharing.");
                }
                reply.content = vec![ContentBlock::text(fields.to_string())];
            }
            super::scrub_monitor_status(&mut reply);
            reply
        })
        .unwrap_or_else(|error| {
            if error.downcast_ref::<io::Error>().is_some_and(|error| error.kind() == io::ErrorKind::ConnectionRefused) {
                return CallToolResult::structured_error(serde_json::json!({
                    "status": "unavailable", "reason": "panel_connection_refused",
                    "message": "The desktop panel connection was refused.",
                    "next_action": "Reopen Linux Desktop MCP in the same graphical login as the client, then check desktop_status."
                }));
            }
            CallToolResult::structured_error(serde_json::json!({
                "status": "unavailable",
                "message": error.to_string(),
            }))
        })
}

#[derive(Debug)]
struct PanelAbsent;

impl std::fmt::Display for PanelAbsent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Start sharing in the panel.")
    }
}

impl std::error::Error for PanelAbsent {}

pub(super) async fn connect() -> Result<UnixStream> {
    #[cfg(test)]
    if let Ok(socket) = SCRIPTED_CONNECTIONS.try_with(|connections| {
        connections
            .borrow_mut()
            .pop_front()
            .expect("workflow opened an extra panel connection")
    }) {
        return Ok(socket);
    }
    #[cfg(test)]
    if let Some(socket) = TEST_CONNECTION.lock().unwrap().take() {
        return Ok(socket);
    }
    let path = directory()?;
    match is_private_directory(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(PanelAbsent.into()),
        result => ensure!(result?, "The desktop socket directory must be private"),
    }
    let stream = match UnixStream::connect(path.join("desktop.sock")).await {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(PanelAbsent.into()),
        result => result.map_err(anyhow::Error::from),
    }?;
    verify_peer(&stream)?;
    Ok(stream)
}

async fn exchange(
    request: Request,
    connection: impl Future<Output = Result<UnixStream>>,
    submitted: &mut bool,
) -> Result<CallToolResult> {
    let bytes = request_size_check(&request)?;
    let mut stream = connection.await?;
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await?;
    // The panel reads the entire length-prefixed payload before it can dispatch.
    *submitted = true;
    Ok(serde_json::from_slice(
        &read(&mut stream, MAX_RESPONSE).await?,
    )?)
}

async fn read(stream: &mut UnixStream, limit: usize) -> Result<Vec<u8>> {
    let length = stream.read_u32().await? as usize;
    ensure!(length <= limit, "Desktop message exceeds its size limit");
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await?;
    Ok(bytes)
}

pub(super) async fn send_message(stream: &mut UnixStream, message: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(message)?;
    ensure!(
        bytes.len() <= MAX_REQUEST,
        "The desktop request exceeds its size limit."
    );
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await?;
    Ok(())
}

pub(super) async fn receive_message<T: DeserializeOwned>(stream: &mut UnixStream) -> Result<T> {
    Ok(serde_json::from_slice(&read(stream, MAX_REQUEST).await?)?)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::desktop::Lease;
    use crate::input::{Event, InputPace, Sink};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn socket_cleanup_preserves_unexpected_entries() -> Result<()> {
        let directory = env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::DirBuilder::new().mode(0o700).create(&directory)?;
        let path = directory.join("desktop.sock");
        let target = directory.join("sentinel");
        let check = (|| -> Result<()> {
            remove_socket(&path)?;
            fs::write(&path, b"preserve")?;
            assert!(remove_socket(&path).is_err());
            assert_eq!(fs::read(&path)?, b"preserve");
            fs::rename(&path, &target)?;
            std::os::unix::fs::symlink(&target, &path)?;
            assert!(remove_socket(&path).is_err());
            assert_eq!(fs::read_link(&path)?, target);
            assert_eq!(fs::read(&target)?, b"preserve");
            Ok(())
        })();
        fs::remove_dir_all(directory)?;
        check
    }

    #[test]
    fn socket_cleanup_reclaims_stale_socket() -> Result<()> {
        let directory = env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::DirBuilder::new().mode(0o700).create(&directory)?;
        let path = directory.join("desktop.sock");
        let check = (|| -> Result<()> {
            drop(std::os::unix::net::UnixListener::bind(&path)?);
            remove_socket(&path)?;
            assert!(!path.try_exists()?);
            Ok(())
        })();
        fs::remove_dir_all(directory)?;
        check
    }

    pub(crate) async fn check_x11_input_replies(
        sharing: crate::x11::Sharing,
        focused_window: u32,
    ) -> Result<()> {
        async fn round_trip(controller: &Controller, request: Request) -> Result<CallToolResult> {
            let (client, mut panel) = UnixStream::pair()?;
            let serve = async {
                let request = receive_message(&mut panel).await?;
                // Keep the full request router out of the round-trip future's stack frame.
                Box::pin(controller.respond(request, &mut panel)).await
            };
            let mut submitted = false;
            let call = exchange(request, std::future::ready(Ok(client)), &mut submitted);
            let ((), reply) = tokio::try_join!(serve, call)?;
            Ok(reply)
        }

        let controller = Controller::new();
        let grant = controller.begin(InputPace::Immediate).unwrap();
        controller.publish_sharing(
            grant.generation,
            crate::desktop::Session::X11(Arc::new(sharing)),
            "isolated display",
        );
        controller.activity(grant.generation, "idle");
        let status = round_trip(&controller, Request::Status)
            .await?
            .structured_content
            .unwrap();
        assert_eq!(status["emulate_human_navigation"], true);
        assert!(
            status["navigation_guidance"]
                .as_str()
                .is_some_and(|hint| !hint.is_empty())
        );
        controller
            .model
            .lock()
            .unwrap()
            .set_emulate_human_navigation(false);
        let updated = round_trip(&controller, Request::Status)
            .await?
            .structured_content
            .unwrap();
        assert_eq!(updated["emulate_human_navigation"], false);
        assert_ne!(
            updated["navigation_guidance"],
            status["navigation_guidance"]
        );
        assert_eq!(updated["control_revision"], status["control_revision"]);
        assert_eq!(updated["session_id"], status["session_id"]);
        let screenshot = round_trip(&controller, Request::Screenshot).await?;
        assert_ne!(screenshot.is_error, Some(true));
        let metadata: serde_json::Value =
            serde_json::from_str(&screenshot.content[1].as_text().unwrap().text)?;
        {
            let state = controller.state.lock().unwrap();
            let remembered = state.last_screenshot.as_ref().unwrap();
            assert_eq!(remembered.focus, Some(focused_window));
            assert_eq!(metadata["frame_id"], remembered.id);
        }
        let revision = metadata["control_revision"].as_u64().unwrap();
        for (signal, expected_state, expected_revision, needs_observation) in [
            (None, "agent_ready", revision, false),
            (Some("held"), "user_active", revision + 1, true),
            (Some("idle"), "agent_ready", revision + 2, true),
        ] {
            if let Some(signal) = signal {
                controller.activity(grant.generation, signal);
            }
            // Retry the same rejected request across handoffs. Each reply must
            // describe the control state at reply time, even with an old token.
            let key = Action::PressKey(crate::input::Key {
                session_id: metadata["session_id"].as_str().unwrap().to_owned(),
                frame_id: Some("stale frame".into()),
                key: crate::keyboard_input::NamedKey::Enter,
                expected_focus_ref: None,
                idempotency_key: None,
            });
            let reply = round_trip(&controller, Request::InputV2(key)).await?;
            let fields = reply.structured_content.unwrap();
            assert_eq!(fields["status"], "rejected_before_dispatch");
            assert_eq!(fields["control_state"], expected_state);
            assert_eq!(fields["control_revision"], expected_revision);
            assert_eq!(fields["fresh_observation_required"], needs_observation);
            if signal.is_some() {
                assert_eq!(fields["screenshot_fallback"], false);
                assert!(
                    fields["next_action"]
                        .as_str()
                        .is_some_and(|action| action.starts_with("Call wait_for_control"))
                );
            } else {
                assert!(fields.get("next_action").is_none());
            }
        }
        let handoff = round_trip(&controller, Request::WaitForControl)
            .await?
            .structured_content
            .unwrap();
        assert_eq!(handoff["control_state"], "agent_ready");
        assert_eq!(handoff["fresh_observation_required"], true);
        assert_ne!(handoff["session_id"], metadata["session_id"]);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn the_listener_recovers_after_a_transient_accept_failure() {
        let started = tokio::time::Instant::now();
        let mut attempts = 0;
        let result = accept_with_backoff(|| {
            attempts += 1;
            std::future::ready(if attempts == 1 {
                Err(io::Error::from_raw_os_error(libc::EMFILE))
            } else {
                Ok(42)
            })
        })
        .await;
        assert_eq!(result, 42);
        assert_eq!(attempts, 2);
        assert_eq!(started.elapsed(), ACCEPT_BACKOFF);
    }

    fn type_sample() -> Action {
        Action::TypeText(crate::input::Text {
            target_ref: None,
            session_id: "test".into(),
            frame_id: None,
            text: "sample".into(),
            expected_focus_ref: None,
            idempotency_key: None,
        })
    }

    #[tokio::test]
    async fn lost_panel_reply_after_request_delivery_is_unknown() {
        let (client, mut panel) = UnixStream::pair().unwrap();
        let server = tokio::spawn(async move {
            let bytes = read(&mut panel, MAX_REQUEST).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["InputV2"]["TypeText"]["text"], "sample");
            // Drop the connection after receiving the complete input request.
        });
        let result = input_exchange(
            type_sample(),
            false,
            std::future::ready(Ok(client)),
            std::future::pending(),
        )
        .await;
        server.await.unwrap();
        assert_eq!(result.is_error, Some(true));
        let outcome = result.structured_content.unwrap();
        assert_eq!(outcome["status"], "outcome_unknown");
        assert_eq!(outcome["observe_before_retry"], true);
        assert_eq!(
            outcome.get("key_events_confirmed"),
            Some(&serde_json::Value::Null)
        );
        assert_eq!(outcome["input_event_outcome_unknown"], true);
    }

    #[tokio::test]
    async fn replay_after_lost_keyboard_acknowledgement_does_not_press_enter_again() {
        struct CountPresses<'a>(&'a AtomicUsize);
        impl Sink for CountPresses<'_> {
            async fn send(&self, event: Event) -> Result<()> {
                if matches!(event, Event::Key(_, true)) {
                    self.0.fetch_add(1, Ordering::Relaxed);
                }
                Ok(())
            }
        }

        let controller = Controller::new();
        let grant = controller.begin(InputPace::Immediate).unwrap();
        let controller = &controller;
        let presses = AtomicUsize::new(0);
        for lose_reply in [true, false] {
            let (client, mut panel) = UnixStream::pair().unwrap();
            let action = Action::PressKey(crate::input::Key {
                session_id: grant.session_id.clone(),
                frame_id: None,
                key: crate::keyboard_input::NamedKey::Enter,
                expected_focus_ref: None,
                idempotency_key: Some("submit-form".into()),
            });
            let panel_work = async {
                let bytes = read(&mut panel, MAX_REQUEST).await.unwrap();
                #[derive(serde::Deserialize)]
                #[allow(dead_code)]
                enum LegacyRequest {
                    Input(serde_json::Value),
                }
                assert!(serde_json::from_slice::<LegacyRequest>(&bytes).is_err());
                let Request::InputV2(action) = serde_json::from_slice(&bytes).unwrap() else {
                    panic!("expected keyboard input");
                };
                let lease = Lease {
                    generation: grant.generation,
                    session_id: grant.session_id.clone(),
                    current: grant.current.clone(),
                };
                let input_socket = &mut panel;
                let presses = &presses;
                let result = controller
                    .run_input_request(action, lease, move |action, lease| {
                        controller.input_action(
                            crate::desktop::InputRequest {
                                action,
                                lease,
                                socket: input_socket,
                                recovery: None,
                            },
                            Ok(CountPresses(presses)),
                            |_| std::future::pending(),
                            std::future::pending,
                        )
                    })
                    .await;
                assert_eq!(
                    result.structured_content.as_ref().unwrap()["status"],
                    "sent"
                );
                if !lose_reply {
                    write(&mut panel, &result).await.unwrap();
                }
                drop(panel);
            };
            let adapter_work = input_exchange(
                action,
                false,
                std::future::ready(Ok(client)),
                std::future::pending(),
            );
            let (result, ()) = tokio::join!(adapter_work, panel_work);
            let expected = if lose_reply {
                "outcome_unknown"
            } else {
                "sent"
            };
            assert_eq!(result.structured_content.unwrap()["status"], expected);
        }
        assert_eq!(presses.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn cancellation_before_panel_connection_is_a_definite_rejection() {
        let result = input_exchange(
            type_sample(),
            false,
            std::future::pending(),
            std::future::ready(()),
        )
        .await;
        let outcome = result.structured_content.unwrap();
        assert_eq!(outcome["status"], "rejected_before_dispatch");
        assert_eq!(outcome["observe_before_retry"], false);
        assert_eq!(outcome["key_events_confirmed"], 0);
        assert_eq!(outcome["input_event_outcome_unknown"], false);
    }

    #[tokio::test]
    async fn old_panel_scroll_replies_preserve_confirmed_steps_and_unknown_delivery() {
        use serde_json::{Value, json};
        for (old, expected_activation, expected_count) in [
            (json!({"status":"outcome_unknown"}), "unknown", Value::Null),
            (
                json!({"status":"outcome_unknown","scroll_steps_confirmed":1}),
                "dispatched",
                json!(1),
            ),
            (
                json!({"status":"not_activated"}),
                "not_dispatched",
                json!(0),
            ),
            (
                json!({"status":"sent","scroll_steps_confirmed":2}),
                "dispatched",
                json!(2),
            ),
        ] {
            let (client, mut panel) = UnixStream::pair().unwrap();
            let panel_work = async {
                read(&mut panel, MAX_REQUEST).await.unwrap();
                let response = if old["status"] == "sent" {
                    CallToolResult::structured(old.clone())
                } else {
                    CallToolResult::structured_error(old.clone())
                };
                write(&mut panel, &response).await.unwrap();
            };
            let scroll = Action::Scroll(crate::input::Scroll {
                session_id: "s".into(),
                frame_id: "f".into(),
                x: 1,
                y: 1,
                verification_region: None,
                steps: 2,
                axis: crate::input::ScrollAxis::Vertical,
            });
            let ((), response) = tokio::join!(
                panel_work,
                input_exchange(
                    scroll,
                    false,
                    std::future::ready(Ok(client)),
                    std::future::pending()
                )
            );
            let data = response.structured_content.unwrap();
            assert_eq!(data["input_dispatch"], expected_activation);
            assert_eq!(data["pointer_motion"], "unknown");
            assert_eq!(data.get("scroll_steps_confirmed"), Some(&expected_count));
            assert_eq!(
                data["input_event_outcome_unknown"],
                old["status"] == "outcome_unknown"
            );
            assert_eq!(
                serde_json::from_str::<Value>(&response.content[0].as_text().unwrap().text)
                    .unwrap(),
                data
            );
        }
    }
}

#[cfg(test)]
mod observation_transport_tests {
    use super::*;
    use serde_json::{Value, json};

    #[tokio::test]
    async fn bridge_transmits_long_unicode_instruction_and_distinguishes_oversize_requests() {
        let request = |instruction| {
            Request::Natural(crate::natural::Instruction {
                session_id: uuid::Uuid::new_v4().to_string(),
                instruction,
                verification_region: Some(crate::verification::Region {
                    x: 0,
                    y: 0,
                    width: 10,
                    height: 10,
                }),
            })
        };
        let text = "🔵".repeat(1000);
        let (client, mut panel) = UnixStream::pair().unwrap();
        let receive = async {
            let bytes = read(&mut panel, MAX_REQUEST).await.unwrap();
            let Request::Natural(instruction) = serde_json::from_slice(&bytes).unwrap() else {
                panic!("expected a natural action");
            };
            instruction.validate().unwrap();
            assert_eq!(instruction.instruction, text);
            write(
                &mut panel,
                &CallToolResult::structured(json!({"received":true})),
            )
            .await
            .unwrap();
        };
        let mut submitted = false;
        let (reply, ()) = tokio::join!(
            exchange(
                request(text.clone()),
                std::future::ready(Ok(client)),
                &mut submitted
            ),
            receive
        );
        assert_eq!(reply.unwrap().structured_content.unwrap()["received"], true);
        assert!(submitted);
        let result = crate::desktop_observation(request("x".repeat(MAX_REQUEST))).await;
        assert_eq!(result.is_error, Some(true));
        assert!(
            serde_json::to_string(&result)
                .unwrap()
                .contains("request exceeds its size limit")
        );
    }

    #[tokio::test]
    async fn mcp_screenshot_cancellation_and_eof_close_the_waiting_panel_connection() {
        use crate::{DesktopServer, Mode, stdio_lifetime::CancelOnEof};
        use rmcp::ServiceExt;
        use tokio::io::AsyncBufReadExt;
        use tokio_util::sync::CancellationToken;

        for disconnect in [false, true] {
            timeout(Duration::from_secs(3), async {
                let (transport, client) = tokio::io::duplex(65536);
                let (read_half, write_half) = tokio::io::split(transport);
                let ended = CancellationToken::new();
                let server = tokio::spawn(async move {
                    DesktopServer::new(Mode::Desktop)
                        .serve_with_ct((CancelOnEof::new(read_half, ended.clone()), write_half), ended)
                        .await
                        .unwrap()
                        .waiting()
                        .await
                        .unwrap();
                });
                let (reader, mut writer) = tokio::io::split(client);
                let mut lines = tokio::io::BufReader::new(reader).lines();
                macro_rules! send {
                    ($message:expr) => {
                        writer.write_all(format!("{}\n", $message).as_bytes()).await.unwrap()
                    };
                }
                send!(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                    "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}
                }}));
                lines.next_line().await.unwrap().unwrap();
                send!(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
                let (socket, mut panel) = UnixStream::pair().unwrap();
                *TEST_CONNECTION.lock().unwrap() = Some(socket);
                send!(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                    "name":"screenshot","arguments":{}
                }}));
                assert!(matches!(
                    serde_json::from_slice::<Request>(&read(&mut panel, MAX_REQUEST).await.unwrap()).unwrap(),
                    Request::Screenshot
                ));
                if disconnect {
                    writer.shutdown().await.unwrap();
                } else {
                    send!(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}));
                }
                assert_eq!(
                    panel.read_u8().await.unwrap_err().kind(),
                    io::ErrorKind::UnexpectedEof,
                    "the panel connection survived MCP cancellation or EOF",
                );
                if !disconnect {
                    send!(json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}));
                    let reply: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    assert_eq!(reply["id"], 3);

                    // This panel predates the preview changes. The adapter needs
                    // only session/scope metadata, so it never forwards the text.
                    let (socket, mut panel) = UnixStream::pair().unwrap();
                    *TEST_CONNECTION.lock().unwrap() = Some(socket);
                    send!(json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
                        "name":"desktop_action","arguments":{
                            "session_id":"fixture-share","instruction":"Type \"example text\""
                        }
                    }}));
                    assert!(matches!(
                        serde_json::from_slice::<Request>(&read(&mut panel, MAX_REQUEST).await.unwrap()).unwrap(),
                        Request::Status
                    ));
                    write(&mut panel, &CallToolResult::structured(json!({
                        "status":"sharing","session_id":"fixture-share",
                        "keyboard_scope":"shared_display","description_available":false
                    }))).await.unwrap();
                    let reply: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    let preview = &reply["result"]["structuredContent"];
                    assert_eq!(preview["resolution"]["text"], "example text");
                    assert_eq!(preview["focus_scope"], "shared_display");
                    assert_eq!(preview["executed"], false);

                    let (socket, mut panel) = UnixStream::pair().unwrap();
                    *TEST_CONNECTION.lock().unwrap() = Some(socket);
                    send!(json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{
                        "name":"press_key","arguments":{
                            "session_id":"fixture-share","key":"tab",
                            "expected_focus_ref":uuid::Uuid::new_v4().to_string()
                        }
                    }}));
                    assert!(matches!(
                        serde_json::from_slice::<Request>(&read(&mut panel, MAX_REQUEST).await.unwrap()).unwrap(),
                        Request::Status
                    ));
                    write(&mut panel, &CallToolResult::structured(json!({
                        "status":"sharing","session_id":"fixture-share",
                        "keyboard_scope":"shared_display","supports_input_v2":true
                    }))).await.unwrap();
                    let reply: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    let rejected = &reply["result"]["structuredContent"];
                    assert_eq!(reply["result"]["isError"], true);
                    assert_eq!(rejected["status"], "rejected_before_dispatch");
                    assert_eq!(rejected["observe_before_retry"], false);
                    assert!(rejected["message"].as_str().unwrap().contains("Focus verification is unavailable"));
                    writer.shutdown().await.unwrap();
                }
                server.await.unwrap();
            })
            .await
            .unwrap();
        }
    }
}
