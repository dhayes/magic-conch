use std::{
    collections::{HashMap, hash_map::RandomState},
    hash::BuildHasher,
    sync::{Arc, Mutex},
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
use crate::{input, observation::ControlQuery};

mod observation;
mod steps;

use observation::Observation;
#[cfg(test)]
use observation::has_usable_controls;
use steps::{Step, WaitMode};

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
    /// Unique per input sequence. An identical retry retrieves progress only on this adapter
    /// connection. After reconnecting, inspect the outcome before deciding on further input.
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

#[derive(Default)]
pub(crate) struct WorkflowClient {
    active: tokio::sync::Mutex<()>,
    hash: RandomState,
    history: Mutex<HashMap<String, Arc<Entry>>>,
}

// The runner appends directly to a replay-safe receipt. Reads can snapshot
// progress even during dispatch. Neither lock is held across an await.
struct Entry {
    fingerprint: u64,
    outcome: Mutex<Value>,
}

impl Entry {
    fn append(&self, index: usize, op: &str, fields: &Value, started: Instant) {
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
        if fields.get("recovery_frame").is_some() {
            // The panel message refers to an ephemeral image. Replayed
            // receipts only describe the outcome, regardless of its wording.
            step["message"] = json!("The pointer target changed before activation.");
        }
        if let Some(status) = fields["verification"].get("status") {
            step["verification_status"] = status.clone();
        }
        let mut receipt = self.outcome.lock().unwrap();
        receipt.as_object_mut().unwrap().remove("pending_step");
        receipt["steps"]
            .as_array_mut()
            .expect("receipt steps")
            .push(step);
    }

    fn replay(&self, fingerprint: u64) -> CallToolResult {
        if self.fingerprint != fingerprint {
            return unsupported(
                "conflict",
                "This request_id belongs to a different sequence.",
            );
        }
        let mut saved = self.outcome.lock().unwrap().clone();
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
        // Take the writer slot before checking history. A concurrent replay
        // may still read the current receipt, but cannot reserve another run.
        let active = self.active.try_lock();
        let input = !workflow.steps.is_empty();
        let fingerprint = if input {
            let fingerprint = self
                .hash
                .hash_one(serde_json::to_vec(&workflow).expect("serializable workflow"));
            let history = self.history.lock().unwrap();
            if let Some(entry) = history.get(&workflow.request_id) {
                return entry.replay(fingerprint);
            }
            if history.len() >= MAX_REQUESTS {
                return unsupported(
                    "unavailable",
                    "The sequence history on this connection is full.",
                );
            }
            fingerprint
        } else {
            0
        };
        let Ok(_active) = active else {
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
        if input
            && let Some(rejection) = input_status_rejection(&status)
        {
            return rejection;
        }
        if workflow
            .session_id
            .as_deref()
            .is_some_and(|expected| expected != session_id)
        {
            return if input {
                input_rejection(
                    "session_changed",
                    "The sequence belongs to a different sharing session.",
                    "Call wait_for_control for the current session ID, then get one fresh observation for the intended actions.",
                )
            } else {
                unsupported("session_changed", "Check the current sharing session.")
            };
        }
        if let Some(reason) = workflow.unsupported_requirement(&status) {
            return input_rejection(
                "unsupported",
                reason,
                "Check desktop_status for supported operations before sending input.",
            );
        }
        let entry = Arc::new(Entry {
            fingerprint,
            outcome: Mutex::new(json!({"status":"in_progress","session_id":session_id,"steps":[]})),
        });
        if input {
            self.history
                .lock()
                .unwrap()
                .insert(workflow.request_id.clone(), entry.clone());
        }
        entry.run(workflow, session_id, &cancel).await
    }
}

impl Entry {
    async fn run(
        &self,
        workflow: Workflow,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> CallToolResult {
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
        let mut previous_focus = None;
        let mut previous_requested_focus = false;
        for (index, step) in steps.into_iter().enumerate() {
            let started = Instant::now();
            let guard = step.guard(previous_requested_focus);
            let expected_focus = step.expected_focus().map(str::to_owned);
            previous_requested_focus = expected_focus.is_some();
            if let Step::Wait {
                window: next,
                control,
                mode,
                timeout_ms,
            } = step
            {
                let switch = mode == Some(WaitMode::Switch);
                let default = if switch { SWITCH_WAIT_LIMIT } else { WAIT_LIMIT };
                let timeout = timeout_ms.map_or(default, Duration::from_millis);
                let ready = wait_for_window(
                    session_id,
                    &next,
                    control.as_ref(),
                    timeout,
                    switch,
                    cancel,
                )
                .await;
                self.append(index, "wait", &ready, started);
                if ready["status"] != "ok" {
                    stopped = true;
                    break;
                }
                window = Some(next);
                previous_focus = focus_token(&ready);
                continue;
            }
            let evidence = match guard
                .resolve(session_id, window.as_ref(), previous_focus.take(), cancel)
                .await
            {
                Ok(evidence) => evidence,
                Err(failure) => {
                    self.append(index, step.name(), &failure, started);
                    stopped = true;
                    break;
                }
            };
            let name = step.name();
            // The request may be dropped after panel dispatch and before the reply.
            self.outcome.lock().unwrap()["pending_step"] = json!(index);
            let result = super::call_input(
                step.action(session_id.to_owned(), evidence),
                cancel.cancelled(),
            )
            .await;
            let mut fields = result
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
            if let Some(target) = expected_focus
                && fields["status"] == "sent"
                && fields["observe_before_retry"] != true
                && (fields["verification"]["status"] != "verified"
                    || fields["focused_ref"] != target.as_str())
            {
                fields["observe_before_retry"] = json!(true);
                fields["reason_code"] = json!("unconfirmed_focus");
            }
            self.append(index, name, &fields, started);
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
            let mut pending = wait_for_window(session_id, &window, None, timeout, false, cancel).await;
            if pending["status"] == "ok" {
                previous_focus = focus_token(&pending);
                pending = json!({"status":"ok"});
            } else {
                stopped = true;
            }
            pending["elapsed_ms"] = json!(started.elapsed().as_millis());
            self.outcome.lock().unwrap()["wait_for"] = pending;
        }
        stopped |= cancel.is_cancelled();
        let mut receipt = {
            let mut saved = self.outcome.lock().unwrap();
            saved["status"] = json!(if stopped { "stopped" } else { "done" });
            if stopped {
                let advice = control_interruption.as_deref().unwrap_or(
                    "Check the step receipts and confirm any uncertain effect before continuing.",
                );
                saved["next_action"] = json!(format!(
                    "{advice} Use a new request_id only for remaining actions."
                ));
            }
            saved.clone()
        };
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
            let (data, images) = view.read(session_id, observe_query, cancel).await;
            receipt["observation_elapsed_ms"] = json!(started.elapsed().as_millis());
            (Some(data), images)
        } else {
            (None, Vec::new())
        };
        response(receipt, observation, images)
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
        receipt["observation_status"] = json!(observation::status(&observation));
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
    keyboard_frame_id: Option<&str>,
    cancel: &CancellationToken,
) -> Value {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => json!({"status":"cancelled","reason":"Sequence cancelled."}),
        result = super::call(Request::FocusContext {
            session_id: session_id.to_owned(),
            window: window.clone(),
            control: control.cloned(),
            report_mismatch: report_mismatch.then_some(true),
            keyboard_frame_id: keyboard_frame_id.map(str::to_owned),
        }) =>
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
        focus_context(session_id, window, control, switch, None, cancel)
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
