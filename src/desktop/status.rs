//! Project the current grant and native capabilities into MCP status and action receipts.

use super::*;

struct ControlStatus {
    mode: &'static str,
    revision: u64,
    needs_observation: bool,
}

impl ControlStatus {
    fn apply(&self, data: &mut serde_json::Value) {
        data["control_state"] = json!(self.mode);
        data["control_revision"] = json!(self.revision);
        data["fresh_observation_required"] = json!(self.needs_observation);
    }
}

impl Controller {
    pub(super) fn status(&self) -> CallToolResult {
        self.status_with_readiness(None)
    }

    fn control_status(&self, state: &State) -> ControlStatus {
        let mode = match state.live() {
            None => "stopped",
            Some(session) if !session.control_enabled() => "view_only",
            Some(_) if state.local_active => "user_active",
            Some(_) => "agent_ready",
        };
        ControlStatus {
            mode,
            revision: *self.control_revision.borrow(),
            needs_observation: state.needs_observation,
        }
    }

    pub(super) fn add_control_status(&self, state: &State, data: &mut serde_json::Value) {
        self.control_status(state).apply(data);
    }

    pub(super) fn add_input_control_guidance(
        &self,
        session_id: &str,
        data: &mut serde_json::Value,
    ) {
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

    pub(super) fn status_with_readiness(
        &self,
        observed: Option<(ObservationStamp, Readiness)>,
    ) -> CallToolResult {
        let (descriptions_enabled, model_available, emulate_human_navigation) = {
            let model = self.model.lock().unwrap();
            (
                !matches!(model.state, ModelState::Disabled),
                model.active.is_some(),
                model.preferences.emulate_human_navigation,
            )
        };
        // Path and model probes may perform filesystem I/O. Never hold the
        // lock needed by Stop or physical takeover while probing or encoding.
        let (probe_text, probe_laya) = {
            let state = self.state.lock().unwrap();
            (
                state.live().is_some(),
                matches!(state.live(), Some(Session::X11(_))),
            )
        };
        let screen_text = probe_text && perception::screen_text_available();
        let laya = probe_laya && perception::laya_available();
        let state = self.state.lock().unwrap();
        let session = state.live();
        let live = session.is_some();
        let status = match &state.phase {
            Phase::Disconnected => "disconnected",
            Phase::Starting => "starting",
            Phase::Live(_) => "sharing",
        };
        let supports_accessibility_controls = matches!(session, Some(Session::X11(_)));
        let keyboard_frame_required = live.then_some(supports_accessibility_controls);
        let control_granted = session.is_some_and(Session::control_enabled);
        let semantic_input = supports_accessibility_controls && control_granted;
        let keyboard_scope = state.keyboard_scope();
        let readiness = if supports_accessibility_controls {
            observed
                .filter(|(observation, _)| observation.is_current(&state))
                .map_or(Readiness::Unknown, |(_, readiness)| readiness)
        } else {
            Readiness::Unsupported
        };
        let session_id = live.then(|| state.session_id.clone());
        let control = self.control_status(&state);
        let input_pace = state.input_pace;
        drop(state);

        let mut data = json!({
            "status": status,
            "capture_available": live,
            "source": live.then_some("monitor"),
            "session_id": session_id,
            "keyboard_frame_required": keyboard_frame_required,
            "keyboard_scope": keyboard_scope,
            "control_enabled": control.mode == "agent_ready",
            "local_descriptions_enabled": descriptions_enabled,
            "description_available": live && model_available,
            "supports_input_v2": true,
            "supports_pointer_recovery": true,
            "supports_right_click": control_granted,
            "supports_continuous_click": control_granted,
            "supports_drag": control_granted,
            "supports_keyboard_replay": true,
            "supports_expected_focus": semantic_input,
            "supports_keyboard_shortcuts": keyboard_scope != "unavailable",
            "supports_workflow_v1": semantic_input,
            "supports_workflow_control_wait": semantic_input,
            "supports_workflow_switch_wait": semantic_input,
            "supports_document_inspection": supports_accessibility_controls,
            "supports_status_match": supports_accessibility_controls,
            "supports_screen_text_location": live && screen_text,
            "supports_control_suggestions": supports_accessibility_controls,
            "laya_configured": supports_accessibility_controls && laya,
            "supports_key_holds": semantic_input,
            "supports_verified_model": true,
            "supports_focused_description": true,
            "supports_visual_location": true,
            "window_protocol_v1": {
                "inspect": supports_accessibility_controls,
                "desktop": supports_accessibility_controls,
                "reference_click": semantic_input,
                "targeted_typing": semantic_input
            },
            "supports_accessibility_controls": supports_accessibility_controls,
            "supports_accessibility_readiness": supports_accessibility_controls,
            "accessibility_readiness": {"status": readiness, "message": readiness.message()},
            "supports_accessible_click": semantic_input,
            "supports_click_verification": semantic_input,
            "supports_paced_click_verification": semantic_input,
        });
        control.apply(&mut data);
        if live {
            data["emulate_human_navigation"] = json!(emulate_human_navigation);
            data["navigation_guidance"] = json!(if emulate_human_navigation {
                "Use visible controls and ordinary desktop input unless the user requested another method."
            } else {
                "Choose an efficient route within the user's instructions and permissions."
            });
        }
        if control_granted {
            data["input_pace"] = json!(input_pace);
        }
        if semantic_input {
            data["named_control_guidance"] = json!(match readiness {
                Readiness::DesktopDisabled
                | Readiness::AppUnregistered
                | Readiness::WindowUnresolved => MISSING_PROVIDER_GUIDANCE,
                _ => NAMED_CONTROL_GUIDANCE,
            });
        }
        CallToolResult::structured(data)
    }

    pub(super) async fn observe_accessibility(
        &self,
        exclude_panel: bool,
    ) -> Option<(ObservationStamp, Readiness)> {
        let (sharing, observation) = {
            let state = self.state.lock().unwrap();
            let Phase::Live(session) = &state.phase else {
                return None;
            };
            let Session::X11(sharing) = session.as_ref() else {
                return None;
            };
            (sharing.clone(), state.observation())
        };
        let readiness = accessibility::focused_readiness(&sharing, exclude_panel).await;
        Some((observation, readiness))
    }
}
