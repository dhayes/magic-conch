//! One native input slot covers a whole action, including all paced steps.
//! Keep progress here, where the meaning of each panel acknowledgement is known.
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde_json::json;

use super::{
    Desktop, Frame, InputAction, InputPace, Observation, PanelError, PointerCommit, Request,
    tool_error,
};
use crate::keyboard_input::{NamedKey, validate_text};
use crate::verification::Region;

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
    verification_region: Option<Region>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Scroll {
    #[serde(flatten)]
    target: PointerMove,
    /// Optional pixel region covering the target and its identifying context.
    verification_region: Option<Region>,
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
pub(super) struct PointerStep {
    #[serde(flatten)]
    target: PointerMove,
    action_id: String,
    first: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    gesture: Option<PointerGesture>,
    #[serde(skip_serializing_if = "Option::is_none")]
    verification_region: Option<Region>,
}

#[derive(serde::Serialize)]
pub(super) struct TextStep {
    session_id: String,
    frame_id: String,
    action_id: String,
    first: bool,
    last: bool,
    character: char,
}

fn unsupported_expected_focus() -> CallToolResult {
    CallToolResult::structured_error(json!({
        "status": "rejected_before_dispatch",
        "message": "Post-input focus verification is unavailable on macOS.",
        "observe_before_retry": false,
    }))
}

fn interrupted_status(uncertain: bool, partial: bool) -> &'static str {
    if uncertain {
        "outcome_unknown"
    } else if partial {
        "partially_sent"
    } else {
        "rejected_before_dispatch"
    }
}

impl Desktop {
    fn begin_input(
        &self,
        session_id: &str,
        frame_id: &str,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, &'static str> {
        if uuid::Uuid::parse_str(session_id).is_err() || uuid::Uuid::parse_str(frame_id).is_err() {
            return Err("Use the session ID and frame ID from a fresh screenshot.");
        }
        self.input
            .try_lock()
            .map_err(|_| "Another input action is in progress.")
    }

    pub(crate) async fn press_key(&self, press: KeyPress, action: InputAction) -> CallToolResult {
        if press.expected_focus_ref.is_some() {
            return unsupported_expected_focus();
        }
        let _input = match self.begin_input(&press.session_id, &press.frame_id) {
            Ok(guard) => guard,
            Err(message) => return tool_error(message),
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
        let _input = match self.begin_input(&text.session_id, &text.frame_id) {
            Ok(guard) => guard,
            Err(message) => return tool_error(message),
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
                    let status = interrupted_status(reason.outcome_unknown, sent > 0);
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
        self.pointer_action(target, None, None, action).await
    }

    pub(crate) async fn click(&self, request: Click, action: InputAction) -> CallToolResult {
        self.pointer_action(
            request.target,
            Some(PointerGesture::Click),
            request.verification_region,
            action,
        )
        .await
    }

    pub(crate) async fn scroll(&self, request: Scroll, action: InputAction) -> CallToolResult {
        if !(-24..=24).contains(&request.steps) || request.steps == 0 {
            return tool_error("Scroll steps must be between -24 and 24 and cannot be zero.");
        }
        self.pointer_action(
            request.target,
            Some(PointerGesture::Scroll {
                axis: request.axis,
                steps: request.steps,
            }),
            request.verification_region,
            action,
        )
        .await
    }

    async fn pointer_action(
        &self,
        target: PointerMove,
        gesture: Option<PointerGesture>,
        verification_region: Option<Region>,
        action: InputAction,
    ) -> CallToolResult {
        let mut phase = PointerPhase::Initial;
        let _input = match self.begin_input(&target.session_id, &target.frame_id) {
            Ok(guard) => guard,
            Err(message) => return phase.failure(gesture, message.into()),
        };
        let action_id = action.id.to_string();
        for step in 0..120 {
            let movement = Request::PointerStep(PointerStep {
                target: target.clone(),
                action_id: action_id.clone(),
                first: step == 0,
                gesture,
                verification_region,
            });
            match self.request_input(movement, &action).await {
                Ok(Observation::InputMoving) => {
                    phase = PointerPhase::Moved;
                    action.delay(Duration::from_millis(16)).await;
                }
                Ok(Observation::InputSent(None)) => {
                    let Some(gesture) = gesture else {
                        return CallToolResult::structured(json!({"status": "sent"}));
                    };
                    // Give Quartz a run-loop turn to deliver the final move and hover state.
                    action.delay(Duration::from_millis(25)).await;
                    let commit = PointerCommit {
                        session_id: target.session_id,
                        action_id,
                        return_hover_frame: matches!(gesture, PointerGesture::Click),
                    };
                    return self.activate(gesture, commit, &action).await;
                }
                other => return phase.failure(gesture, pointer_error(other)),
            }
        }
        phase.failure(
            gesture,
            "Pointer movement did not finish. Take a fresh screenshot before retrying.".into(),
        )
    }

    async fn activate(
        &self,
        gesture: PointerGesture,
        commit: PointerCommit,
        action: &InputAction,
    ) -> CallToolResult {
        match self
            .request_input(Request::VerifyPointer(commit.clone()), action)
            .await
        {
            Ok(Observation::InputSent(None)) => {}
            other => return PointerPhase::Moved.failure(Some(gesture), pointer_error(other)),
        }
        let limit = match gesture {
            PointerGesture::Click => 1,
            PointerGesture::Scroll { steps, .. } => steps.unsigned_abs(),
        };
        let mut confirmed = 0;
        loop {
            let request = Request::CommitPointer(commit.clone());
            match self.request_input(request, action).await {
                Ok(Observation::InputSent(None)) => {
                    // At Immediate pace one acknowledgement covers the whole scroll.
                    let mut fields = json!({
                        "status": "sent", "pointer_motion": "dispatched", "input_dispatch": "dispatched",
                    });
                    if matches!(gesture, PointerGesture::Scroll { .. }) {
                        scroll_counts(&mut fields, limit, limit, false);
                    }
                    return CallToolResult::structured(fields);
                }
                Ok(Observation::HoverChanged(frame)) => return changed_target(frame),
                Ok(Observation::InputScrolling(
                    pace @ (InputPace::Natural | InputPace::NaturalFast | InputPace::Slow),
                )) if confirmed + 1 < limit => {
                    confirmed += 1;
                    let gap = match pace {
                        InputPace::Slow => 110,
                        _ => 55,
                    };
                    action.delay(Duration::from_millis(gap)).await;
                }
                other => {
                    return PointerPhase::Activating(confirmed)
                        .failure(Some(gesture), pointer_error(other));
                }
            }
        }
    }
}

fn pointer_error(reply: Result<Observation, PanelError>) -> PanelError {
    match reply {
        Err(error) => error,
        Ok(Observation::Disconnected(_)) => "Pointer sharing disconnected.".into(),
        Ok(_) => PanelError {
            message: "The sharing panel returned an unexpected pointer reply.".into(),
            outcome_unknown: true,
        },
    }
}

fn scroll_counts(fields: &mut serde_json::Value, sent: u32, total: u32, uncertain: bool) {
    fields["scroll_steps_confirmed"] = json!(sent);
    fields["scroll_steps_requested"] = json!(total);
    fields["current_dispatch_uncertain"] = json!(uncertain);
}

// An acknowledgement of motion says nothing about a later button or wheel event.
// Keep the number of confirmed wheel events even if a subsequent reply is lost.
enum PointerPhase {
    Initial,
    Moved,
    Activating(u32),
}

impl PointerPhase {
    fn failure(self, gesture: Option<PointerGesture>, error: PanelError) -> CallToolResult {
        let moved = !matches!(self, Self::Initial);
        let uncertain = error.outcome_unknown;
        let activation_unknown = matches!(self, Self::Activating(_)) && uncertain;
        let confirmed = match self {
            Self::Activating(count) => count,
            _ => 0,
        };
        let status = if moved && gesture.is_some() && confirmed == 0 && !uncertain {
            "not_activated"
        } else {
            interrupted_status(uncertain, moved)
        };
        let motion = if moved {
            "dispatched"
        } else if uncertain {
            "unknown"
        } else {
            "not_dispatched"
        };
        let mut fields = json!({
            "status": status, "message": error.message, "pointer_motion": motion,
            "observe_before_retry": moved || uncertain,
        });
        if gesture.is_some() {
            fields["input_dispatch"] = json!(if confirmed > 0 {
                "dispatched"
            } else if activation_unknown {
                "unknown"
            } else {
                "not_dispatched"
            });
        }
        if let Some(PointerGesture::Scroll { steps, .. }) = gesture {
            let total = steps.unsigned_abs();
            scroll_counts(&mut fields, confirmed, total, activation_unknown);
            fields["message"] = json!(format!(
                "Confirmed {confirmed} of {total} scroll steps. {}",
                error.message
            ));
        }
        CallToolResult::structured_error(fields)
    }
}

fn changed_target(frame: Frame) -> CallToolResult {
    let mut response = CallToolResult::structured_error(json!({
        "status": "not_activated", "pointer_motion": "dispatched",
        "input_dispatch": "not_dispatched", "observe_before_retry": true,
        "message": "The target changed after moving. Inspect the returned frame before retrying.",
        "recovery_frame": {
            "source": "monitor", "session_id": frame.session_id, "frame_id": frame.id,
            "pixel_size": frame.size, "input_eligible": true, "pointer_eligible": true, "keyboard_eligible": false,
        },
    }));
    response
        .content
        .push(ContentBlock::image(STANDARD.encode(frame.png), "image/png"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macos::test_desktop;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn typed_progress_distinguishes_rejection_and_lost_acknowledgement() {
        for (count, unknown, status) in [
            (0, false, "rejected_before_dispatch"),
            (1, false, "partially_sent"),
            (1, true, "outcome_unknown"),
        ] {
            let (desktop, mut pending) = test_desktop();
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
        let (desktop, mut pending) = test_desktop();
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

    fn target() -> PointerMove {
        PointerMove {
            session_id: uuid::Uuid::new_v4().to_string(),
            frame_id: uuid::Uuid::new_v4().to_string(),
            x: 10,
            y: 12,
        }
    }

    #[test]
    fn a_lost_acknowledgement_is_uncertain_only_for_the_submitted_phase() {
        for (phase, motion, activation) in [
            (PointerPhase::Initial, "unknown", "not_dispatched"),
            (PointerPhase::Moved, "dispatched", "not_dispatched"),
            (PointerPhase::Activating(0), "dispatched", "unknown"),
        ] {
            let error = PanelError {
                message: "Panel closed".into(),
                outcome_unknown: true,
            };
            let fields = phase
                .failure(Some(PointerGesture::Click), error)
                .structured_content
                .unwrap();
            assert_eq!(fields["status"], "outcome_unknown");
            assert_eq!(fields["pointer_motion"], motion);
            assert_eq!(fields["input_dispatch"], activation);
            assert!(fields.get("recovery_frame").is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn interrupted_move_reports_the_motion_already_sent() {
        let (desktop, mut pending) = test_desktop();
        let panel = async {
            let first = pending.recv().await.unwrap();
            assert!(first.result.send(Ok(Observation::InputMoving)).is_ok());
            let second = pending.recv().await.unwrap();
            assert!(second.result.send(Err("Local input".into())).is_ok());
        };
        let work = desktop.move_pointer(target(), InputAction::new());
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(1), async { tokio::join!(work, panel) })
                .await
                .unwrap();
        let fields = result.structured_content.unwrap();
        assert_eq!(fields["status"], "partially_sent");
        assert_eq!(fields["pointer_motion"], "dispatched");
        assert_eq!(fields["observe_before_retry"], true);
        assert!(fields.get("input_dispatch").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn scroll_receipts_distinguish_motion_from_confirmed_wheel_steps() {
        // Vary both the direction and the point of interruption. Each successful
        // phase is acknowledged before the next request can be issued.
        for steps in [-3_i32, 3] {
            for phase in 0..=4 {
                for lost in [false, true] {
                    let (desktop, mut pending) = test_desktop();
                    let request = Scroll {
                        target: target(),
                        verification_region: None,
                        axis: ScrollAxis::Horizontal,
                        steps,
                    };
                    let panel = async {
                        for i in 0..=phase {
                            let p = pending.recv().await.unwrap();
                            assert!(matches!(
                                (i, &p.request),
                                (0, Request::PointerStep(_))
                                    | (1, Request::VerifyPointer(_))
                                    | (2.., Request::CommitPointer(_))
                            ));
                            if i == phase {
                                if !lost {
                                    assert!(p.result.send(Err("Local input".into())).is_ok());
                                }
                                // Dropping the reply exercises actual channel loss.
                                break;
                            }
                            let ack = if i < 2 {
                                Observation::InputSent(None)
                            } else {
                                Observation::InputScrolling(InputPace::Natural)
                            };
                            assert!(p.result.send(Ok(ack)).is_ok());
                        }
                    };
                    let work = desktop.scroll(request, InputAction::new());
                    let (result, ()) = tokio::time::timeout(Duration::from_secs(1), async {
                        tokio::join!(work, panel)
                    })
                    .await
                    .unwrap();
                    assert_eq!(result.is_error, Some(true));
                    let fields = result.structured_content.unwrap();
                    let confirmed = (phase - 2_i32).max(0);
                    assert_eq!(fields["scroll_steps_confirmed"], confirmed);
                    assert_eq!(fields["scroll_steps_requested"], 3);
                    assert_eq!(fields["observe_before_retry"], phase > 0 || lost);
                    assert_eq!(fields["current_dispatch_uncertain"], phase >= 2 && lost);
                    if phase > 0 {
                        assert_eq!(fields["pointer_motion"], "dispatched");
                    }
                    if confirmed > 0 {
                        assert_eq!(fields["input_dispatch"], "dispatched");
                    } else if phase == 2 && lost {
                        assert_eq!(fields["input_dispatch"], "unknown");
                    } else {
                        assert_eq!(fields["input_dispatch"], "not_dispatched");
                    }
                }
            }
        }
    }
}
