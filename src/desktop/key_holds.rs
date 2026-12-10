use std::{future::Future, time::Duration};

use anyhow::{Context as _, Result, ensure};
use rmcp::{
    model::CallToolResult,
    schemars::{self, JsonSchema},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{
    io::AsyncReadExt,
    net::UnixStream,
    sync::{Mutex, watch},
    time::timeout,
};
use uuid::Uuid;

use super::{Controller, Lease, Phase, Session, bridge, helper_command};
use crate::{
    x11,
    x11::key_holds::{Acknowledgement, HoldKey, MAX_HOLD_MS, Transition, Worker},
};

#[cfg(test)]
mod tests;

const MAX_REQUEST_IDS: usize = 1024;
const TRANSITION_TIMEOUT: Duration = Duration::from_secs(5);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeyDown {
    /// ID of the locally approved sharing session.
    pub session_id: String,
    /// ID of the latest screenshot taken with the target window focused.
    pub frame_id: String,
    /// One ASCII letter or digit, a press_key name, or ctrl, alt, shift, or super.
    pub key: String,
    /// Maximum time to keep this key down, in milliseconds.
    #[schemars(range(min = 1, max = MAX_HOLD_MS))]
    pub max_hold_ms: u32,
    /// A unique ID for this press. Reuse the same ID and payload when checking a retry.
    pub request_id: String,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeyUp {
    /// Original session ID from the key_down request.
    pub session_id: String,
    /// Opaque ID returned by key_down to this MCP connection.
    pub hold_id: String,
}

#[derive(Deserialize, Serialize)]
pub(crate) enum HoldRequest {
    Down(KeyDown),
    Up(KeyUp),
}

#[derive(Default)]
pub(crate) struct Client(Mutex<Option<UnixStream>>);

impl Client {
    pub(crate) async fn close(&self) {
        self.0.lock().await.take();
    }

    pub(crate) async fn call(
        &self,
        request: HoldRequest,
        cancelled: impl Future<Output = ()>,
    ) -> CallToolResult {
        let mut owned = self.0.lock().await;
        let mut socket = owned.take().filter(|socket| {
            // No unsolicited messages are sent. EOF means the sequence ended.
            socket
                .try_read(&mut [0u8])
                .is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)
        });
        let mut submitted = false;
        let response = tokio::select! {
            biased;
            _ = cancelled => return failure("Key hold cancelled; any keys in this sequence will be released.", submitted, false),
            response = timeout(TRANSITION_TIMEOUT, exchange(request, &mut socket, &mut submitted)) => response,
        };
        match response {
            Ok(Ok(response)) => {
                if response
                    .structured_content
                    .as_ref()
                    .is_some_and(|data| data["sequence_active"] == true)
                {
                    *owned = socket;
                }
                response
            }
            Ok(Err(error)) if !submitted => failure(error.to_string(), false, false),
            _ => failure(
                "Key hold acknowledgement unavailable. The owner connection closed; observe the desktop before retrying.",
                submitted,
                false,
            ),
        }
    }
}

async fn exchange(
    request: HoldRequest,
    socket: &mut Option<UnixStream>,
    submitted: &mut bool,
) -> Result<CallToolResult> {
    if let Some(stream) = socket {
        bridge::send_message(stream, &request).await?;
    } else {
        let HoldRequest::Down(press) = request else {
            anyhow::bail!("This MCP connection has no matching active key hold");
        };
        let status = bridge::status().await;
        let data = status
            .structured_content
            .context("Start sharing in the panel")?;
        ensure!(data["status"] == "sharing", "Start sharing in the panel");
        ensure!(
            data["supports_key_holds"] == true,
            "The sharing panel does not advertise key holds for this session"
        );
        let mut stream = bridge::connect().await?;
        bridge::send_message(&mut stream, &bridge::Request::KeyHoldsV1(press)).await?;
        *socket = Some(stream);
    }
    *submitted = true;
    bridge::receive_message(socket.as_mut().unwrap()).await
}

struct OwnedKey {
    id: Uuid,
    down: KeyDown,
    key: HoldKey,
}

struct Claim<'a>(&'a watch::Sender<bool>);

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.0.send_replace(false);
    }
}

struct Sequence<'a> {
    panel: &'a Controller,
    sharing: &'a x11::Sharing,
    lease: Lease,
    control: watch::Receiver<u64>,
    claim: Option<Claim<'a>>,
    worker: Option<Worker>,
    keys: Vec<OwnedKey>,
    focus: Option<u32>,
    released: bool,
}

impl Controller {
    pub(super) async fn serve_key_holds(
        &self,
        first: KeyDown,
        socket: &mut UnixStream,
    ) -> Result<()> {
        let control = self.control_revision.subscribe();
        let Some((session, lease)) = self.observe() else {
            return bridge::write(socket, &failure("Start sharing in the panel", false, false))
                .await;
        };
        let Session::X11(sharing) = session.as_ref() else {
            return bridge::write(
                socket,
                &failure(
                    "This sharing session does not support key holds",
                    false,
                    false,
                ),
            )
            .await;
        };
        if !sharing.control_enabled() {
            return bridge::write(
                socket,
                &failure(
                    "Start sharing with keyboard and pointer control",
                    false,
                    false,
                ),
            )
            .await;
        }
        let mut sequence = Sequence {
            panel: self,
            sharing,
            lease,
            control,
            claim: None,
            worker: None,
            keys: Vec::new(),
            focus: None,
            released: false,
        };
        let result = sequence.run(first, socket).await;
        sequence.finish().await;
        result
    }

    pub(super) async fn wait_for_key_hold_cleanup(&self) {
        let _ = timeout(
            CLEANUP_TIMEOUT,
            self.key_hold_active.subscribe().wait_for(|active| !*active),
        )
        .await;
    }
}

impl Sequence<'_> {
    async fn run(&mut self, first: KeyDown, socket: &mut UnixStream) -> Result<()> {
        let mut next = HoldRequest::Down(first);
        loop {
            let response = match next {
                HoldRequest::Down(down) => self.down(down, socket).await,
                HoldRequest::Up(up) => self.up(up, socket).await,
            };
            let Some(response) = response else {
                return Ok(());
            };
            let active = response
                .structured_content
                .as_ref()
                .is_some_and(|data| data["sequence_active"] == true);
            if !active {
                self.finish().await;
                return timeout(TRANSITION_TIMEOUT, bridge::write(socket, &response)).await?;
            }
            timeout(TRANSITION_TIMEOUT, bridge::write(socket, &response)).await??;
            let Some(worker) = &mut self.worker else {
                return Ok(());
            };
            next = tokio::select! {
                biased;
                _ = self.lease.revoked() => return Ok(()),
                _ = self.control.changed() => return Ok(()),
                _ = worker.finished() => return Ok(()),
                request = bridge::receive_message(socket) => request?,
            };
        }
    }

    fn reject(&self, error: impl Into<String>) -> CallToolResult {
        failure(error, false, !self.keys.is_empty())
    }

    async fn down(&mut self, down: KeyDown, socket: &mut UnixStream) -> Option<CallToolResult> {
        if down.session_id != self.lease.session_id {
            return Some(self.reject("The key hold belongs to a different sharing session"));
        }
        if let Some(key) = self
            .keys
            .iter()
            .find(|key| key.down.request_id == down.request_id)
        {
            return Some(if key.down == down {
                held(key.id)
            } else {
                self.reject("That request_id belongs to a different key press")
            });
        }
        let _permit = match self.panel.desktop_slot.try_acquire() {
            Ok(permit) => permit,
            Err(_) => return Some(self.reject("Another desktop operation is in progress")),
        };
        let (focus, key) = match self.admit(&down) {
            Ok(admitted) => admitted,
            Err(error) => return Some(self.reject(error.to_string())),
        };
        let id = Uuid::new_v4();
        if self.claim.is_none() {
            self.panel.key_hold_active.send_replace(true);
            self.claim = Some(Claim(&self.panel.key_hold_active));
        }
        if self.worker.is_none() {
            let mut program = helper_command();
            #[cfg(test)]
            if let Some(binary) = std::env::var_os("DESKTOP_MCP_KEY_HOLD_TEST_BINARY") {
                program = tokio::process::Command::new(binary);
            }
            program.arg("--x11-key-hold-worker");
            let setup = async {
                self.sharing.verify_layout().await?;
                Worker::start(program, self.sharing.monitor(), focus).await
            };
            let result = tokio::select! {
                biased;
                _ = self.lease.revoked() => return None,
                _ = self.control.changed() => return None,
                _ = socket.read_u8() => return None,
                result = timeout(TRANSITION_TIMEOUT, setup) => result,
            };
            self.worker = match result {
                Ok(Ok(worker)) => Some(worker),
                Ok(Err(error)) => return Some(self.reject(error.to_string())),
                Err(_) => return Some(self.reject("Timed out starting the X11 key hold worker")),
            };
            self.focus = Some(focus);
        }
        let next = Transition::Down {
            id,
            key,
            max_hold_ms: down.max_hold_ms,
        };
        match self.transition(socket, next).await? {
            Acknowledgement::Confirmed => {
                self.keys.push(OwnedKey { id, down, key });
                Some(held(id))
            }
            ended => Some(self.ended(ended)),
        }
    }

    fn admit(&self, request: &KeyDown) -> Result<(u32, HoldKey)> {
        ensure!(
            (1..=MAX_HOLD_MS).contains(&request.max_hold_ms),
            "max_hold_ms must be between 1 and {MAX_HOLD_MS}"
        );
        ensure!(
            (1..=128).contains(&request.request_id.len())
                && request
                    .request_id
                    .bytes()
                    .all(|byte| byte.is_ascii_graphic()),
            "request_id must contain 1 to 128 printable ASCII characters without spaces"
        );
        let key = HoldKey::parse(&request.key).context(
            "Supply an ASCII letter or digit, a press_key name, or ctrl, alt, shift, or super",
        )?;
        ensure!(
            !self.keys.iter().any(|owned| owned.key == key),
            "This key is already held"
        );
        ensure!(
            self.claim.is_some() || !*self.panel.key_hold_active.borrow(),
            "Another MCP connection owns the active key hold"
        );
        let mut state = self.panel.state.lock().unwrap();
        ensure!(
            state.generation == self.lease.generation
                && state.session_id == self.lease.session_id
                && matches!(state.phase, Phase::Live(_)),
            "Control session ended"
        );
        ensure!(
            !state.local_active,
            "Local user is active. Call wait_for_control."
        );
        ensure!(
            !state.key_hold_requests.contains(&request.request_id),
            "This key-down request was already used. Observe the desktop before starting a new key hold."
        );
        ensure!(
            state.key_hold_requests.len() < MAX_REQUEST_IDS,
            "This sharing grant exhausted its key-down request IDs. Start a fresh control session."
        );
        let frame = state
            .last_screenshot
            .as_ref()
            .filter(|frame| frame.id == request.frame_id)
            .context("Use the latest screenshot of the focused shared window for key_down")?;
        frame.ensure_recent()?;
        let focus = frame
            .focus
            .context("Focus a window fully on the shared display first")?;
        ensure!(
            self.focus.is_none_or(|current| current == focus),
            "The focused window changed during the key hold"
        );
        state.key_hold_requests.insert(request.request_id.clone());
        state.last_screenshot = None;
        state.input_revision += 1;
        Ok((focus, key))
    }

    async fn up(&mut self, up: KeyUp, socket: &mut UnixStream) -> Option<CallToolResult> {
        let index = Uuid::parse_str(&up.hold_id)
            .ok()
            .filter(|_| up.session_id == self.lease.session_id)
            .and_then(|id| self.keys.iter().position(|key| key.id == id));
        let Some(index) = index else {
            return Some(self.reject("This MCP connection has no matching active key hold"));
        };
        let id = self.keys[index].id;
        self.invalidate_frame(false);
        match self.transition(socket, Transition::Up { id }).await? {
            Acknowledgement::Confirmed => {
                self.keys.remove(index);
                self.released = self.keys.is_empty();
                Some(CallToolResult::structured(
                    json!({"status": "released", "hold_id": id, "sequence_active": !self.keys.is_empty()}),
                ))
            }
            ended => Some(self.ended(ended)),
        }
    }

    async fn transition(
        &mut self,
        socket: &mut UnixStream,
        transition: Transition,
    ) -> Option<Acknowledgement> {
        let worker = self.worker.as_mut()?;
        tokio::select! {
            biased;
            _ = self.lease.revoked() => None,
            _ = self.control.changed() => None,
            _ = socket.read_u8() => None,
            result = timeout(TRANSITION_TIMEOUT, worker.transition(transition)) => {
                Some(result.ok().and_then(Result::ok).unwrap_or_else(|| Acknowledgement::Ended {
                    message: "The X11 key hold ended. Observe the desktop before retrying.".into(),
                    cleanup_confirmed: false,
                    may_have_dispatched: true,
                }))
            }
        }
    }

    fn ended(&self, ended: Acknowledgement) -> CallToolResult {
        let Acknowledgement::Ended {
            message,
            cleanup_confirmed,
            may_have_dispatched,
        } = ended
        else {
            unreachable!()
        };
        let message = if cleanup_confirmed || !may_have_dispatched {
            message
        } else {
            format!("{message} X11 key release acknowledgement is unavailable.")
        };
        failure(message, may_have_dispatched, false)
    }

    fn invalidate_frame(&self, interrupted: bool) {
        let mut state = self.panel.state.lock().unwrap();
        if state.generation == self.lease.generation && state.session_id == self.lease.session_id {
            state.last_screenshot = None;
            state.input_revision += 1;
            state.needs_observation |= interrupted;
        }
    }

    async fn finish(&mut self) {
        if self.claim.is_some() {
            // Keep the claim while awaiting native cleanup. One-shot input and a
            // second owner must not race releases from this sequence.
            if let Some(worker) = self.worker.take()
                && !matches!(timeout(CLEANUP_TIMEOUT, worker.stop()).await, Ok(Ok(())))
            {
                self.panel
                    .revoke(None, "X11 key hold cleanup could not be confirmed");
            }
            if !self.released {
                self.invalidate_frame(true);
            }
            self.claim.take();
        }
    }
}

fn held(id: Uuid) -> CallToolResult {
    CallToolResult::structured(json!({"status": "held", "hold_id": id, "sequence_active": true}))
}

fn failure(message: impl Into<String>, submitted: bool, active: bool) -> CallToolResult {
    CallToolResult::structured_error(json!({
        "status": if submitted { "outcome_unknown" } else { "rejected_before_dispatch" },
        "message": message.into(),
        "sequence_active": active,
    }))
}
