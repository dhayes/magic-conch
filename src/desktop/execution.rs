//! Check action evidence, dispatch native events and account for their observable effects.

use super::*;

impl Controller {
    pub(super) async fn input_action<F, G>(
        &self,
        action: Action,
        sink: Result<impl crate::input::Sink>,
        geometry: impl Fn(bool) -> G,
        capture: impl Fn() -> F,
        lease: Lease,
        socket: &mut UnixStream,
        recovery: Option<&mut Option<PointerRecovery>>,
    ) -> CallToolResult
    where
        F: Future<Output = Result<(CaptureInfo, Vec<u8>)>>,
        G: Future<Output = Result<FrameGeometry>>,
    {
        self.input_action_observing(
            action,
            sink,
            geometry,
            capture,
            lease,
            socket,
            |_| {
                std::future::ready(Err(
                    "Click result verification is unavailable. Omit expected_result and observe the outcome.".into()
                ))
            },
            |_, _| {
                std::future::ready(Err(AccessibleTargetFailure::unavailable(
                    "Accessible clicks are unavailable in this session. Use screenshot.",
                )))
            },
            recovery,
        )
        .await
    }

    pub(super) async fn input_action_observing<F, G, H, A>(
        &self,
        action: Action,
        sink: Result<impl crate::input::Sink>,
        geometry: impl Fn(bool) -> G,
        capture: impl Fn() -> F,
        mut lease: Lease,
        socket: &mut UnixStream,
        lookup: impl Fn(ControlQuery) -> H,
        lookup_target: impl Fn(AccessibleClickTarget, bool) -> A,
        recovery: Option<&mut Option<PointerRecovery>>,
    ) -> CallToolResult
    where
        F: Future<Output = Result<(CaptureInfo, Vec<u8>)>>,
        G: Future<Output = Result<FrameGeometry>>,
        H: Future<Output = Result<ControlObservation, String>>,
        A: Future<Output = Result<AccessibleTarget, AccessibleTargetFailure>>,
    {
        let mut started = false;
        let transition = action.accessible_click().and_then(|click| click.transition);
        let expected_focus = action.expected_focus_ref();
        let targeted_field = match &action {
            Action::TypeText(text) => text
                .target_ref
                .as_ref()
                .map(|token| AccessibleClickTarget::Reference(token.clone(), ReferenceUse::Type)),
            _ => None,
        };
        let mut already_satisfied = false;
        let report = InputReport::for_action(&action);
        let mut progress = crate::input::DispatchProgress::default();
        let mut verification = Verification::NotAttempted;
        let mut next_keyboard_frame = None;
        let result: Result<()> = async {
            action.validate_expected_focus().map_err(anyhow::Error::msg)?;
            let sink = sink?;
            action.check_session(&lease.session_id)?;
            let _permit = self
                .desktop_slot
                .try_acquire()
                .context("Another desktop operation is in progress")?;
            ensure!(!*self.key_hold_active.borrow(), "A key hold is active. Release the held keys before sending other input.");
            let mut control = self.control_revision.subscribe();
            let recheck_pixels_at_activation = matches!(action, Action::Click(_) | Action::ClickVerified(_) | Action::Scroll(_) | Action::Drag(_));
            let keyboard_frame_required = !action.uses_pointer() && targeted_field.is_none() && sink.requires_keyboard_frame();
            let pointer = action.pointer_context();
            let evidence = self.state.lock().unwrap().input_evidence(
                &action, &lease, &mut control, keyboard_frame_required, targeted_field.is_some(),
            )?;
            let mut focus = evidence.focus;
            let frame = evidence.frame.as_ref();
            let input_pace = evidence.input_pace;
            let revision = evidence.revision;
            let expected = action.expected_result().map(|expected| {
                let timeout = expected.validate().map_err(anyhow::Error::msg)?;
                Ok::<_, anyhow::Error>((expected.control.clone(), timeout))
            }).transpose()?;
            let selector = action.accessible_click()
                .map(|click| click.target())
                .transpose()
                .map_err(anyhow::Error::msg)?;
            // The adapter leaves its write half open until completion or MCP cancellation.
            let expected_generation = lease.generation;
            let expected_session = lease.session_id.clone();
            let stop = async {
                tokio::select! {
                    biased;
                    _ = lease.input_stopped(socket) => (),
                    _ = control.changed() => (),
                }
            };
            tokio::pin!(stop);
            let accessible_target = if let Some(selector) = &selector {
                Some(tokio::select! {
                    biased;
                    _ = &mut stop => bail!("Control session ended or client disconnected"),
                    result = lookup_target(selector.clone(), false) => result?,
                })
            } else {
                None
            };
            if let Some((window_focus, _)) = evidence.window {
                ensure!(
                    accessible_target.as_ref().is_some_and(|target| {
                        window_focus.managed_window == Some(target.scope.xid)
                            && window_focus.leaf == target.scope.focus
                    }),
                    "The focused window no longer matches the observation. Check the intended window again."
                );
            }
            if let (Some(transition), Some(target)) = (transition, &accessible_target)
                && target.satisfies_transition(transition)?
            {
                already_satisfied = true;
                return Ok(());
            }
            if let Some(field) = &targeted_field {
                let initial = tokio::select! {
                    biased;
                    _ = &mut stop => bail!("Control session ended or client disconnected"),
                    result = lookup_target(field.clone(), false) => result?,
                };
                focus = Some(initial.scope.focus.into());
            }
            let focus_target = if let Some(token) = expected_focus {
                let target = AccessibleClickTarget::Reference(token.to_owned(), ReferenceUse::InspectState);
                let expected = tokio::select! {
                    biased;
                    _ = &mut stop => bail!("Control session ended or client disconnected"),
                    result = lookup_target(target.clone(), false) => result?,
                };
                let window = EvidenceWindow::from(&expected.scope);
                if !accessible_target.as_ref().is_none_or(|target| {
                    EvidenceWindow::from(&target.scope) == window
                }) || !focus.is_none_or(|focus| {
                    focus.managed_window.is_none_or(|xid| xid == window.xid)
                        && focus.leaf == expected.scope.focus
                }) {
                    bail!(AccessibleTargetFailure::new(
                        "stale_ref",
                        "The expected focus is outside the window receiving input.",
                    ));
                }
                Some((target, window))
            } else {
                None
            };
            let mut rng = crate::input::timing::TimingRng::for_action();
            let mut plan = if let Some(target) = &accessible_target {
                let bounds = target.bounds();
                let point = (
                    bounds.x.checked_add(bounds.width / 2).context("Invalid target position")?,
                    bounds.y.checked_add(bounds.height / 2).context("Invalid target position")?,
                );
                InputPlan::click_at(point, target.dimensions(), input_pace, &mut rng)?
            } else {
                action.plan(frame, input_pace, &mut rng)?
            };
            let drag_endpoints = plan.drag_endpoints();
            tokio::select! {
                biased;
                _ = &mut stop => bail!("Control session ended or client disconnected"),
                result = sink.prepare(&plan, focus) => result?,
            }
            let baseline_window = if let Some((query, _)) = &expected {
                let expected_window = accessible_target.as_ref().map(|target| (&target.scope).into());
                Some(tokio::select! {
                    biased;
                    _ = &mut stop => bail!("Control session ended or client disconnected"),
                    result = check_click_result_absent(lookup(query.clone()), expected_window) => result?,
                })
            } else { None };
            let pointer_baseline = frame.zip(pointer).map(|(frame, targets)| {
                Arc::new(stability::PointerBaseline::new(frame.clone(), targets))
            });
            if let Some(baseline) = &pointer_baseline {
                let changed = tokio::select! {
                    biased;
                    _ = &mut stop => bail!("Control session ended or client disconnected"),
                    comparison = self.changed_pointer_frame(baseline, &capture, expected_generation, revision) => comparison?,
                };
                if let Some(recovery) = changed {
                    self.state.lock().unwrap().last_screenshot = None;
                    bail!(PointerTargetChanged { recovery, after_motion: false });
                }
                baseline.frame().ensure_recent()?;
            }
            let pointer_dimensions = match (frame, pointer, &accessible_target) {
                (_, _, Some(target)) => {
                    let (width, height) = target.dimensions();
                    Some(((u32::try_from(width)?, u32::try_from(height)?), Some((width, height))))
                }
                (Some(frame), Some(_), None) => Some((frame.pixels, frame.logical)),
                _ => None,
            };
            if let Some((pixels, logical)) = pointer_dimensions {
                let geometry = tokio::select! {
                    biased;
                    _ = &mut stop => bail!("Control session ended or client disconnected"),
                    result = geometry(input_pace != InputPace::Immediate) => result.context("Could not verify the display geometry. Check desktop_status before retrying.")?,
                };
                if geometry.pixels != pixels {
                    self.revoke(
                        Some(expected_generation),
                        "Monitor dimensions changed. Start a fresh control session.",
                    );
                    bail!("Monitor dimensions changed. Start a fresh control session.");
                }
                plan = plan.with_pointer_origin(pixels, logical, geometry.cursor, input_pace, &mut rng);
            }
            let mut activation_checked = false;
            if let Err(error) =
                crate::input::dispatch_checked(
                    &sink,
                    plan,
                    &mut stop,
                    || {
                        evidence.ensure_recent()?;
                        self.consume_pointer_frame(expected_generation, revision)?;
                        started = true;
                        Ok(())
                    },
                    |event| {
                        let activation = matches!(
                            event,
                            crate::input::Event::Button(_, true) | crate::input::Event::Scroll(_, _)
                        );
                        let first_activation = activation && !std::mem::replace(&mut activation_checked, true);
                        let sink = &sink;
                        let pointer_baseline = pointer_baseline.as_ref();
                        let capture = &capture;
                        let lookup = &lookup;
                        let expected = &expected;
                        let lookup_target = &lookup_target;
                        let accessible = selector.as_ref().zip(accessible_target.as_ref());
                        let field = targeted_field.as_ref();
                        let focused_ref = evidence.focused_ref.as_ref();
                        async move {
                            if let Some(field) = field && matches!(event, crate::input::Event::Key(_, true)) {
                                let current = lookup_target(field.clone(), false).await?;
                                ensure!(Some(current.scope.focus.into()) == focus, crate::input::KeyboardFocusChanged);
                            }
                            if let Some(focused_ref) = focused_ref
                                && matches!(event, crate::input::Event::Key(_, true) | crate::input::Event::Shortcut(_))
                            {
                                let current = lookup_target(focused_ref.clone(), false).await?;
                                ensure!(
                                    current.focused == Some(true)
                                        && current.matched.control.state == ControlState::Enabled
                                        && focus.is_some_and(|focus| focus.leaf == current.scope.focus
                                            && focus.managed_window == Some(current.scope.xid)),
                                    crate::input::KeyboardFocusChanged
                                );
                            }
                            if !activation { return Ok(()); }
                            if !first_activation {
                                if let Some((frame, point)) = frame.zip(pointer) {
                                    sink.verify_pointer_position(point.start.0, frame.pixels).await?;
                                }
                                return Ok(());
                            }
                            if let Some(baseline) = pointer_baseline {
                                baseline.frame().ensure_recent()?;
                            }
                            // A change that occurred on hover is not a click result.
                            if let Some((query, _)) = expected {
                                check_click_result_absent(lookup(query.clone()), baseline_window).await?;
                            }
                            if let Some((selector, target)) = accessible {
                                let updated = lookup_target(selector.clone(), true).await?;
                                if let Some(transition) = transition && updated.satisfies_transition(transition)? {
                                    bail!(semantic::AlreadySatisfied);
                                }
                                if !target.same_target(&updated) {
                                    if matches!(selector, AccessibleClickTarget::Reference(..)) {
                                        bail!(AccessibleTargetFailure::new("stale_ref", "The target changed during pointer movement."));
                                    }
                                    bail!(AccessibleTargetFailure::unavailable(
                                        "The target changed during pointer movement.",
                                    ));
                                }
                            } else {
                                let baseline = pointer_baseline.context("Missing pointer frame")?;
                                let frame = baseline.frame();
                                let target = baseline.targets();
                                if recheck_pixels_at_activation {
                                    // Hover can alter styling or replace the target. Pixels cannot
                                    // establish which occurred, so require a fresh observation.
                                    if let Some(recovery) = self.changed_pointer_frame(baseline, capture, expected_generation, revision).await? {
                                        self.state.lock().unwrap().last_screenshot = None;
                                        bail!(PointerTargetChanged { recovery, after_motion: true });
                                    }
                                }
                                if let Some((start, end)) = drag_endpoints {
                                    sink.validate_drag_endpoints(start, end)?;
                                }
                                sink.verify_pointer_position(target.start.0, frame.pixels).await?;
                                frame.ensure_recent()?;
                            }
                            Ok(())
                        }
                    },
                    &mut progress,
                )
                .await
            {
                if error.is::<semantic::AlreadySatisfied>() {
                    already_satisfied = true;
                    return Ok(());
                }
                if started
                    && !error.is::<PointerTargetChanged>()
                    && !error.is::<crate::input::StaleFrame>()
                    && !error.is::<AccessibleTargetFailure>()
                    && !error.is::<ClickResultCheckFailed>()
                    && !error.is::<crate::input::PointerPositionChanged>()
                    && !error.is::<crate::input::KeyboardFocusChanged>()
                    && (*self.control_revision.borrow() == revision
                        || !error.is::<crate::input::InputStopped>())
                {
                    self.revoke(
                        Some(expected_generation),
                        "Input delivery is uncertain. Start a fresh control session.",
                    );
                }
                if matches!(progress.activation, InputDispatch::Dispatched)
                    && error.is::<crate::input::InputStopped>()
                {
                    verification = Verification::Interrupted;
                }
                return Err(error);
            }
            if !report.activation && let Some((frame, target)) = frame.zip(pointer) {
                // A portal acknowledges the method before the compositor applies
                // the motion. A standalone move also needs arrival evidence.
                tokio::select! {
                    biased;
                    _ = &mut stop => bail!(crate::input::InputStopped),
                    result = sink.verify_pointer_position(target.start.0, frame.pixels) => result?,
                }
            }
            let checkbox = match (transition, &selector) {
                (Some(change), Some(AccessibleClickTarget::Reference(token, _))) => Some((change, token)),
                _ => None,
            };
            if checkbox.is_some() || expected.is_some() {
                let observe = async {
                    if let Some((change, token)) = checkbox {
                        let reference = AccessibleClickTarget::Reference(token.clone(), ReferenceUse::InspectState);
                        semantic::observe_checkbox(|| lookup_target(reference.clone(), false), change.to.checked).await
                    } else if let (Some((query, wait)), Some(window)) = (expected, baseline_window) {
                        observe_click_result(query, wait, window, lookup).await
                    } else {
                        Verification::NotAttempted
                    }
                };
                verification = tokio::select! {
                    biased;
                    _ = &mut stop => Verification::Interrupted,
                    evidence = observe => evidence,
                };
                if *self.control_revision.borrow() != revision
                    || *self.generation.borrow() != expected_generation
                {
                    verification = Verification::Interrupted;
                }
                return Ok(());
            }
            if let Some((target, window)) = focus_target {
                let sent_at = tokio::time::Instant::now();
                let observed = tokio::select! {
                    biased;
                    _ = &mut stop => None,
                    result = semantic::observe_focus(|| lookup_target(target.clone(), false), window) => Some(result),
                };
                let mut state = self.state.lock().unwrap();
                verification = match observed {
                    _ if state.generation != expected_generation
                        || state.session_id != expected_session
                        || state.local_active
                        || *self.control_revision.borrow() != revision => Verification::Interrupted,
                    Some(Ok(target)) => {
                        let focus = crate::input::KeyboardFocus {
                            leaf: target.scope.focus,
                            managed_window: Some(target.scope.xid),
                        };
                        next_keyboard_frame = Some(state.remember_keyboard_focus(
                            focus, std::time::Instant::now(), expected_focus.map(str::to_owned),
                        ));
                        Verification::Verified {
                            source: "accessibility",
                            control: target.matched.control,
                            after_click_ms: sent_at.elapsed().as_millis(),
                        }
                    }
                    Some(Err(result)) => result,
                    None => Verification::Interrupted,
                };
                return Ok(());
            }
            ensure!(
                *self.control_revision.borrow() == revision,
                "Local activity interrupted input"
            );
            ensure!(
                *self.generation.borrow() == expected_generation,
                "Control session ended"
            );
            Ok(())
        }
        .await;
        InputOutcome {
            started,
            already_satisfied,
            progress,
            verification,
            next_keyboard_frame,
        }
        .finish(&action, result, recovery)
    }

    pub(super) async fn changed_pointer_frame<
        F: Future<Output = Result<(CaptureInfo, Vec<u8>)>>,
    >(
        &self,
        baseline: &Arc<stability::PointerBaseline>,
        capture: &impl Fn() -> F,
        generation: u64,
        control_revision: u64,
    ) -> Result<Option<PointerRecovery>> {
        let _trace = diagnostics::Span::begin("compare target pixels");
        let frame = baseline.frame();
        let input_revision = self.state.lock().unwrap().input_revision;
        let mut retries = 0;
        loop {
            frame.ensure_recent()?;
            let comparison = self
                .pointer_comparison_slot
                .clone()
                .try_acquire_owned()
                .context("Another pointer comparison is in progress")?;
            let (info, png) = capture().await?;
            if info.pixel_size != frame.pixels || info.logical_size != frame.logical {
                self.revoke(
                    Some(generation),
                    "Monitor dimensions changed. Start a fresh control session.",
                );
                bail!("Monitor dimensions changed. Start a fresh control session.");
            }
            let baseline = baseline.clone();
            let (change, png) = tokio::task::spawn_blocking(move || {
                let _comparison = comparison;
                stability::compare_targets(&baseline, &png).map(|result| (result, png))
            })
            .await??;
            match change {
                stability::TargetComparison::Match => return Ok(None),
                stability::TargetComparison::PossibleBlinkingCaret if retries < 3 => {
                    // Require an exact match on a new capture; the shape alone
                    // never authorizes pressing. The outer dispatch races takeover.
                    retries += 1;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                _ => {
                    return Ok(Some(PointerRecovery {
                        info,
                        png,
                        control_revision,
                        input_revision,
                    }));
                }
            }
        }
    }
}

// Everything needed after releasing the state lock. A semantic keyboard
// observation and a pixel frame are alternate evidence, never merged by age.
struct InputEvidence {
    frame: Option<FrameTarget>,
    focus: Option<crate::input::KeyboardFocus>,
    focused_ref: Option<AccessibleClickTarget>,
    keyboard_time: Option<std::time::Instant>,
    window: Option<(crate::input::KeyboardFocus, std::time::Instant)>,
    input_pace: InputPace,
    revision: u64,
}

impl State {
    fn input_evidence(
        &self,
        action: &Action,
        lease: &Lease,
        control: &mut watch::Receiver<u64>,
        keyboard_frame_required: bool,
        targeted: bool,
    ) -> Result<InputEvidence> {
        ensure!(self.generation == lease.generation, "Control session ended");
        ensure!(
            !self.local_active,
            "Local user is active. Call wait_for_control."
        );
        action.check_session(&self.session_id)?;
        let keyboard = action
            .keyboard_frame_id()
            .filter(|_| keyboard_frame_required)
            .and_then(|token| self.current_keyboard_observation(token));
        let window = match action
            .accessible_click()
            .and_then(|click| click.window_frame_id.as_deref())
        {
            Some(token) => {
                let observed = self.current_keyboard_observation(token).context(
                    "The window observation is stale. Check the intended focused window again.",
                )?;
                Some((observed.focus, observed.observed_at))
            }
            None => None,
        };
        if self.needs_observation
            && action.accessible_click().is_none()
            && !targeted
            && keyboard.is_none()
        {
            if keyboard_frame_required {
                bail!(
                    "After handoff, inspect the focused window for keyboard evidence or take a fresh screenshot."
                );
            }
            bail!("Take a fresh screenshot after handoff.");
        }
        let mut focus = keyboard.map(|e| e.focus);
        let frame = if keyboard_frame_required && keyboard.is_none() {
            let frame = self.last_screenshot.as_ref()
                .context("Inspect the focused window for a keyboard_frame_id or take a fresh screenshot before sending keyboard input")?;
            ensure!(
                action.keyboard_frame_id() == Some(&frame.id),
                "Inspect the intended window again for a keyboard_frame_id or use the latest screenshot frame_id"
            );
            frame.ensure_recent()?;
            focus = frame.focus.map(Into::into);
            Some(frame.clone())
        } else if action.pointer_context().is_some() {
            self.last_screenshot.clone()
        } else {
            None
        };
        Ok(InputEvidence {
            frame,
            focus,
            focused_ref: keyboard.and_then(|e| e.focused_ref.as_ref()).map(|token| {
                AccessibleClickTarget::Reference(token.clone(), ReferenceUse::InspectState)
            }),
            keyboard_time: keyboard.map(|e| e.observed_at),
            window,
            input_pace: self.input_pace,
            revision: *control.borrow_and_update(),
        })
    }
}

impl InputEvidence {
    fn ensure_recent(&self) -> Result<()> {
        if let Some(frame) = &self.frame {
            frame.ensure_recent()?;
        }
        if let Some(time) = self.keyboard_time {
            ensure!(
                time.elapsed() <= crate::input::FRAME_AGE,
                "Keyboard observation expired. Inspect the focused window again."
            );
        }
        if let Some((_, time)) = self.window {
            ensure!(
                time.elapsed() <= crate::input::FRAME_AGE,
                "The window observation expired. Check the intended focused window again."
            );
        }
        Ok(())
    }
}

// Rendering the receipt is independent of native I/O and the sharing lock.
struct InputOutcome {
    started: bool,
    already_satisfied: bool,
    progress: crate::input::DispatchProgress,
    verification: Verification<AccessibleControl>,
    next_keyboard_frame: Option<String>,
}

impl InputOutcome {
    fn finish(
        self,
        action: &Action,
        result: Result<()>,
        recovery: Option<&mut Option<PointerRecovery>>,
    ) -> CallToolResult {
        let Self {
            started,
            already_satisfied,
            progress,
            verification,
            next_keyboard_frame,
        } = self;
        let report = InputReport::for_action(action);
        let expected_focus = action.expected_focus_ref();
        let transition = action.accessible_click().and_then(|click| click.transition);
        let keyboard = !report.pointer;
        let scrolling = matches!(action, Action::Scroll(_));
        let mut response = match &result {
            Ok(()) => CallToolResult::structured(json!({"status": "sent"})),
            Err(error) => match error.downcast_ref::<AccessibleTargetFailure>() {
                Some(failure) if keyboard => {
                    let mut response = input_error(
                        progress.key_events_confirmed > 0 || progress.current_event_unknown,
                        failure.reason.clone(),
                    );
                    let failure_info = failure.click_result().structured_content.unwrap();
                    if let Some(data) = response.structured_content.as_mut() {
                        data["reason_code"] = json!(failure.status);
                        data["next_action"] = if progress.key_events_confirmed > 0
                            || progress.current_event_unknown
                        {
                            json!(
                                "Inspect the result of the interrupted typing before any further input."
                            )
                        } else {
                            failure_info["next_action"].clone()
                        };
                    }
                    response
                }
                Some(failure) => failure.click_result(),
                None if started
                    && report.activation
                    && matches!(progress.activation, InputDispatch::NotDispatched) =>
                {
                    CallToolResult::structured_error(json!({
                        "status": "not_activated",
                        "message": error.to_string(),
                        "observe_before_retry": true,
                    }))
                }
                None if keyboard => input_error(
                    progress.key_events_confirmed > 0 || progress.current_event_unknown,
                    error.to_string(),
                ),
                None if report.drag
                    && matches!(progress.activation, InputDispatch::Dispatched)
                    && !matches!(progress.drag_motion, InputDispatch::Unknown)
                    && matches!(progress.drag_release, InputDispatch::Dispatched) =>
                {
                    CallToolResult::structured_error(json!({
                        "status": "drag_interrupted",
                        "message": error.to_string(),
                        "observe_before_retry": true,
                    }))
                }
                None if !report.activation => input_error(
                    !matches!(progress.motion, InputDispatch::NotDispatched),
                    error.to_string(),
                ),
                None => input_error(started, error.to_string()),
            },
        };
        if let Some(data) = &mut response.structured_content {
            if let Some(frame) = next_keyboard_frame {
                data["keyboard_frame_id"] = json!(frame);
                data["focused_ref"] = json!(expected_focus);
            }
            if keyboard && expected_focus.is_some() {
                data["verification"] = json!(verification);
                if result.is_ok() && !matches!(verification, Verification::Verified { .. }) {
                    data["observe_before_retry"] = json!(true);
                    data["next_action"] = json!(
                        "Observe the current focus before continuing. Do not repeat the key action automatically."
                    );
                }
            }
            if already_satisfied {
                data["status"] = json!("already_satisfied");
                data["verification"] = json!({"status":"verified","source":"accessibility","checked":transition.unwrap().to.checked});
            } else if let Some(transition) = transition
                && matches!(verification, Verification::Verified { .. })
            {
                data["checked"] = json!(transition.to.checked);
            }
            if let Err(error) = &result
                && error.is::<PointerTargetChanged>()
            {
                data["observe_before_retry"] = json!(true);
                if recovery.is_none() {
                    data["message"] = json!(format!(
                        "{error} Request a fresh screenshot before retrying."
                    ));
                }
            }
            if report.pointer {
                data["pointer_motion"] = json!(progress.motion);
                if started
                    && !already_satisfied
                    && data["status"] != "sent"
                    && matches!(progress.activation, InputDispatch::NotDispatched)
                {
                    data["observe_before_retry"] = json!(true);
                }
            }
            if keyboard {
                data["key_events_confirmed"] = json!(progress.key_events_confirmed);
            } else if scrolling {
                data["scroll_steps_confirmed"] = json!(progress.scroll_steps_confirmed);
            } else if report.drag {
                data["drag_motion"] = json!(progress.drag_motion);
                data["drag_end_verified"] = json!(progress.drag_end_verified);
                data["drag_release"] = json!(progress.drag_release);
            }
            if keyboard || scrolling {
                data["input_event_outcome_unknown"] = json!(progress.current_event_unknown);
            }
        }
        if let Some(slot) = recovery
            && let Err(error) = result
            && let Ok(change) = error.downcast::<PointerTargetChanged>()
        {
            *slot = Some(change.recovery);
        }
        if report.activation {
            click_result(
                response,
                progress.activation,
                (report.verify && !already_satisfied).then_some(verification),
                report.accessible,
            )
        } else if response.is_error == Some(true) {
            CallToolResult::structured_error(response.structured_content.unwrap())
        } else {
            CallToolResult::structured(response.structured_content.unwrap())
        }
    }
}
