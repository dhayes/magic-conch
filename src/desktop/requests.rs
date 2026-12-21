//! Route the panel protocol and enforce the lifetime of each class of reply.

use super::*;

// Read-only evidence tied to the current control session. Input, frame
// publication, and model descriptions have different delivery guarantees.
enum Read {
    Desktop(String),
    Window(
        String,
        crate::observation::WindowInspection,
        Option<ControlQuery>,
    ),
    Control(ControlQuery),
    Text(perception::LocateText),
    Group(perception::SuggestControl),
    Preview(crate::natural::Instruction),
}

impl Controller {
    pub(super) async fn respond(&self, request: Request, socket: &mut UnixStream) -> Result<()> {
        diagnostics::request(request.trace_label(), self.respond_traced(request, socket)).await
    }

    async fn respond_traced(&self, request: Request, socket: &mut UnixStream) -> Result<()> {
        use crate::observation::VisualRequest;
        // Decode compatibility envelopes once. Do not implicitly turn an unknown
        // request into a model call or a capture.
        let request = match request {
            Request::VerifiedModel(inner) if inner.uses_model() => *inner,
            other => other,
        };
        match request {
            Request::Status => bridge::write(socket, &self.status()).await,
            Request::StatusWithAccessibility => {
                let observed = tokio::select! {
                    biased;
                    _ = socket.read_u8() => return Ok(()),
                    observed = self.observe_accessibility(false) => observed,
                };
                bridge::write(socket, &self.status_with_readiness(observed)).await
            }
            Request::WaitForControl => self.wait_for_control(socket).await,
            Request::KeyHoldsV1(first) => self.serve_key_holds(first, socket).await,
            Request::FocusContext {
                session_id,
                window,
                control,
                report_mismatch,
                keyboard_frame_id,
            } => {
                self.serve_focus_context(
                    socket,
                    &session_id,
                    &window,
                    control.as_ref(),
                    report_mismatch.unwrap_or(false),
                    keyboard_frame_id.as_deref(),
                )
                .await
            }
            Request::Input(action) | Request::InputV2(action) => {
                self.serve_input(action, socket, false).await
            }
            Request::InputWithRecovery(action) => self.serve_input(action, socket, true).await,
            Request::VerifiedModel(_) => {
                bridge::write(socket, &tool_error("Invalid local model request.")).await
            }
            Request::Screenshot => {
                let Some((session, mut lease)) = self.observe() else {
                    return bridge::write(socket, &tool_error("Start sharing in the panel.")).await;
                };
                self.deliver_screenshot(
                    &mut lease,
                    socket,
                    session.frame(FramePurpose::InputScreenshot),
                )
                .await
            }
            Request::Description => self.serve_description(socket, None).await,
            Request::FocusedDescription(q) => {
                self.serve_description(socket, Some(VisualRequest::Question(q)))
                    .await
            }
            Request::LocateVisual(target) => {
                self.serve_description(socket, Some(VisualRequest::Locate(target)))
                    .await
            }
            Request::InspectDesktop { session_id } => {
                self.serve_read(socket, Read::Desktop(session_id)).await
            }
            Request::InspectWindow {
                session_id,
                request,
                exact,
            } => {
                self.serve_read(socket, Read::Window(session_id, request, exact))
                    .await
            }
            Request::AccessibilityControl(query) => {
                self.serve_read(socket, Read::Control(query)).await
            }
            Request::LocateScreenText(text) => self.serve_read(socket, Read::Text(text)).await,
            Request::SuggestWindowControl(group) => {
                self.serve_read(socket, Read::Group(group)).await
            }
            Request::Natural(instruction) => {
                self.serve_read(socket, Read::Preview(instruction)).await
            }
        }
    }

    async fn wait_for_control(&self, socket: &mut UnixStream) -> Result<()> {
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

    // Descriptions can complete after input. They explicitly report age and
    // supersession and never install a frame usable for dispatch.
    async fn serve_description(
        &self,
        socket: &mut UnixStream,
        visual: Option<crate::observation::VisualRequest>,
    ) -> Result<()> {
        let Some((session, mut lease)) = self.observe() else {
            return bridge::write(socket, &tool_error("Start sharing in the panel.")).await;
        };
        let mut model = self.model_revision.subscribe();
        let id = lease.session_id.clone();
        let read = self.describe_live(session.frame(FramePurpose::VisualObservation), &id, visual);
        lease
            .deliver_observation_until(socket, read, async {
                let _ = model.changed().await;
            })
            .await?;
        Ok(())
    }

    async fn serve_read(&self, socket: &mut UnixStream, request: Read) -> Result<()> {
        // Subscribe before sampling the grant so no handoff can slip between them.
        let mut control = self.control_revision.subscribe();
        let Some((session, mut lease)) = self.observe() else {
            return bridge::write(socket, &tool_error("Start sharing in the panel.")).await;
        };
        let id = lease.session_id.clone();
        let model = match &request {
            Read::Preview(instruction)
                if matches!(crate::natural::deterministic_preview(instruction), Ok(None)) =>
            {
                Some(self.model_revision.subscribe())
            }
            _ => None,
        };
        let stop = async move {
            let Some(mut model) = model else {
                let _ = control.changed().await;
                return;
            };
            tokio::select! {
                _ = control.changed() => (),
                _ = model.changed() => (),
            }
        };
        lease
            .deliver_observation_until(socket, self.read(&session, &id, request), stop)
            .await?;
        Ok(())
    }

    async fn read(&self, session: &Session, id: &str, request: Read) -> Result<CallToolResult> {
        const CHANGED: &str = "The display grant changed before inspection.";
        const REFRESH: &str = "Check desktop_status and inspect again.";
        // Native references alone cannot establish that a label still belongs to
        // the pixels captured before a concurrent action.
        let stamp = matches!(&request, Read::Text(_) | Read::Group(_))
            .then(|| self.state.lock().unwrap().observation());
        let result = match request {
            Read::Desktop(expected) if expected != id => {
                overview::failure("session_changed", CHANGED, REFRESH, false)
            }
            Read::Window(expected, ..) if expected != id => {
                crate::observation::inspection_failure("session_changed", CHANGED, REFRESH, false)
            }
            Read::Desktop(_) => self.inspect_desktop(session, id).await,
            Read::Window(_, request, exact) => {
                self.inspect_window(session, id, request, exact).await
            }
            Read::Control(query) => self.find_control(session, id, query).await,
            Read::Preview(instruction) => {
                self.natural_action(instruction, id, || {
                    session.frame(FramePurpose::VisualObservation)
                })
                .await?
            }
            Read::Text(text) => {
                ensure!(
                    text.session_id == id,
                    "The text request belongs to a different sharing session."
                );
                self.locate_live_text(session, text).await?
            }
            Read::Group(group) => {
                ensure!(
                    group.session_id == id,
                    "The group belongs to a different sharing session."
                );
                self.suggest_control(session, group).await?
            }
        };
        if let Some(stamp) = stamp {
            ensure!(
                stamp.is_current(&self.state.lock().unwrap()),
                "Input changed during text recognition. Search a fresh observation."
            );
        }
        Ok(result)
    }

    async fn serve_input(
        &self,
        action: Action,
        socket: &mut UnixStream,
        recovery_enabled: bool,
    ) -> Result<()> {
        let Some((session, lease)) = self.observe() else {
            return bridge::write(
                socket,
                &InputReport::for_action(&action).error(false, "Start sharing in the panel."),
            )
            .await;
        };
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
        let evidence_lifetime = InputReport::for_action(&action)
            .verify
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
        bridge::write(socket, &response).await
    }
}
