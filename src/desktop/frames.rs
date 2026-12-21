//! Capture, deliver and publish screenshots. Inference can observe pixels but never grants input.

use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};

fn input_frame(info: CaptureInfo, png: Vec<u8>) -> FrameTarget {
    FrameTarget {
        id: info.frame_id,
        pixels: info.pixel_size,
        logical: info.logical_size,
        observed_at: info.captured_at,
        png: Arc::from(png),
        focus: info.focus,
    }
}

impl Controller {
    pub(super) async fn deliver_screenshot(
        &self,
        lease: &mut Lease,
        socket: &mut UnixStream,
        capture: impl Future<Output = Result<(CaptureInfo, Vec<u8>)>>,
    ) -> Result<()> {
        let Ok(_delivery) = self.screenshot_delivery_slots.try_acquire() else {
            return bridge::write(
                socket,
                &tool_error("Too many screenshots awaiting delivery"),
            )
            .await;
        };
        let Ok(permit) = self.desktop_slot.try_acquire() else {
            return bridge::write(
                socket,
                &tool_error("Another desktop operation is in progress"),
            )
            .await;
        };
        let session_id = lease.session_id.clone();
        let (revision, input_revision, supports_named_control_input) = {
            let state = self.state.lock().unwrap();
            (
                *self.control_revision.borrow(),
                state.input_revision,
                matches!(&state.phase, Phase::Live(session) if session.supports_named_control_input()),
            )
        };
        let mut target = None;
        let delivered = lease
            .deliver_observation(socket, async {
                let captured = capture.await;
                drop(permit);
                let (info, png) = captured?;
                let mut metadata = json!({
                    "source": "monitor",
                    "frame_id": info.frame_id,
                    "captured_at_unix_ms": info.captured_at_unix_ms,
                    "logical_size": info.logical_size,
                    "pixel_size": info.pixel_size,
                    "control_revision": revision,
                    "session_id": session_id,
                });
                if supports_named_control_input {
                    metadata["named_control_guidance"] = json!(FALLBACK_GUIDANCE);
                }
                let response = crate::screenshot_result(&png, metadata);
                if response.is_error == Some(true) {
                    return Ok(response);
                }
                target = Some(input_frame(info, png));
                Ok(response)
            })
            .await?;
        if delivered && let Some(target) = target {
            self.remember_screenshot(lease, revision, input_revision, target);
        }
        Ok(())
    }

    pub(super) fn remember_screenshot(
        &self,
        lease: &Lease,
        control_revision: u64,
        input_revision: u64,
        target: FrameTarget,
    ) {
        let mut state = self.state.lock().unwrap();
        if state.generation == lease.generation
            && *self.control_revision.borrow() == control_revision
            && state.input_revision == input_revision
            && !state.local_active
            && state.session_id == lease.session_id
            && state
                .last_delivered_screenshot_at
                .is_none_or(|delivered_at| delivered_at <= target.observed_at)
        {
            state.last_delivered_screenshot_at = Some(target.observed_at);
            state.needs_observation = false;
            // PNG delivery can finish after a later inspection has already
            // returned keyboard evidence to another client.
            if state
                .keyboard_observation
                .as_ref()
                .is_some_and(|observation| observation.observed_at <= target.observed_at)
            {
                state.keyboard_observation = None;
            }
            state.last_screenshot = Some(target);
        }
    }

    pub(super) async fn deliver_pointer_recovery(
        &self,
        mut lease: Lease,
        socket: &mut UnixStream,
        mut data: serde_json::Value,
        recovery: PointerRecovery,
    ) -> Result<()> {
        let PointerRecovery {
            mut info,
            png,
            control_revision,
            input_revision,
        } = recovery;
        let mut control = self.control_revision.subscribe();
        let current = {
            let state = self.state.lock().unwrap();
            state.generation == lease.generation
                && state.session_id == lease.session_id
                && !state.local_active
                && state.input_revision == input_revision
                && *control.borrow_and_update() == control_revision
                && state
                    .last_delivered_screenshot_at
                    .is_none_or(|delivered_at| delivered_at <= info.captured_at)
        };
        if current
            && png.len() <= crate::MAX_SCREENSHOT_BYTES
            && let Ok(_delivery) = self.screenshot_delivery_slots.try_acquire()
        {
            data["recovery_frame"] = json!({
                "source": "monitor",
                "session_id": lease.session_id,
                "frame_id": info.frame_id,
                "captured_at_unix_ms": info.captured_at_unix_ms,
                "pixel_size": info.pixel_size,
                "logical_size": info.logical_size,
                "control_revision": control_revision,
                "input_eligible": true,
                "pointer_eligible": true,
                "keyboard_eligible": false,
            });
            data["message"] = json!(format!(
                "{} Inspect the returned image and choose the intended target again before sending input.",
                data["message"].as_str().unwrap_or_default()
            ));
            let mut response = CallToolResult::structured_error(data);
            response
                .content
                .push(ContentBlock::image(STANDARD.encode(&png), "image/png"));
            let delivered = lease
                .deliver_observation_until(socket, std::future::ready(Ok(response)), async {
                    let _ = control.changed().await;
                })
                .await?;
            if delivered {
                // A recovery image grants pointer evidence only.
                info.focus = None;
                self.remember_screenshot(
                    &lease,
                    control_revision,
                    input_revision,
                    input_frame(info, png),
                );
            }
            return Ok(());
        }
        self.add_input_control_guidance(&lease.session_id, &mut data);
        if data.get("next_action").is_none() {
            data["message"] = json!(format!(
                "{} Request a fresh screenshot before retrying.",
                data["message"].as_str().unwrap_or_default()
            ));
        }
        bridge::write(socket, &CallToolResult::structured_error(data)).await
    }

    pub(super) async fn describe_live(
        &self,
        capture: impl Future<Output = Result<(CaptureInfo, Vec<u8>)>>,
        session_id: &str,
        visual: Option<crate::observation::VisualRequest>,
    ) -> Result<CallToolResult> {
        let (ollama, mut model_changed) = self.local_model()?;
        tokio::select! {
            biased;
            _ = model_changed.changed() => bail!("Local description settings changed. Request a fresh observation."),
            result = self.describe_with_model(capture, session_id, &ollama, visual) => result,
        }
    }

    async fn describe_with_model(
        &self,
        capture: impl Future<Output = Result<(CaptureInfo, Vec<u8>)>>,
        session_id: &str,
        ollama: &crate::ollama::Ollama,
        visual: Option<crate::observation::VisualRequest>,
    ) -> Result<CallToolResult> {
        let vision_permit = self.vision_budget.acquire().map_err(anyhow::Error::msg)?;
        let permit = self
            .desktop_slot
            .try_acquire()
            .context("Another desktop operation is in progress")?;
        // A capture can already contain older pixels while the backend is still encoding it.
        let input_revision = self.state.lock().unwrap().input_revision;
        let capture_started = std::time::Instant::now();
        let (info, png) = capture.await?;
        let capture_ms = capture_started.elapsed().as_millis();
        drop(permit);
        let _trace = diagnostics::Span::begin("model description");
        let native = crate::natural::GroundingFrame::with_permit(png, vision_permit);
        let mut metadata = crate::observation::describe_frame(
            visual,
            ollama,
            &info.frame_id,
            native,
            info.pixel_size,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        if let Some(timing) = metadata.get_mut("timing_ms") {
            timing["capture"] = json!(capture_ms);
        }
        metadata["session_id"] = json!(session_id);
        metadata["captured_at_unix_ms"] = json!(info.captured_at_unix_ms);
        metadata["age_ms"] = json!(info.captured_at.elapsed().as_millis());
        metadata["superseded_by_input"] =
            json!(self.state.lock().unwrap().input_revision != input_revision);
        Ok(CallToolResult::structured(metadata))
    }

    pub(super) async fn natural_action<F>(
        &self,
        request: crate::natural::Instruction,
        session_id: &str,
        capture: impl Fn() -> F,
    ) -> Result<CallToolResult>
    where
        F: Future<Output = Result<(CaptureInfo, Vec<u8>)>>,
    {
        ensure!(
            request.session_id == session_id,
            "The instruction belongs to a different sharing session"
        );
        if let Some(resolution) =
            crate::natural::deterministic_preview(&request).map_err(anyhow::Error::msg)?
        {
            let state = self.state.lock().unwrap();
            ensure!(
                state.session_id == session_id,
                "The instruction belongs to a different sharing session"
            );
            return Ok(crate::natural::preview_result(
                &resolution,
                None,
                Some(session_id),
                state.keyboard_scope(),
            ));
        }
        let (model, mut model_changed) = self.local_model()?;
        tokio::select! {
            biased;
            _ = model_changed.changed() => bail!("Local description settings changed. Request a fresh observation."),
            result = self.resolve_natural_action(request, session_id, capture, &model) => result,
        }
    }

    async fn resolve_natural_action<F>(
        &self,
        request: crate::natural::Instruction,
        session_id: &str,
        capture: impl Fn() -> F,
        model: &crate::ollama::Ollama,
    ) -> Result<CallToolResult>
    where
        F: Future<Output = Result<(CaptureInfo, Vec<u8>)>>,
    {
        use crate::natural::{self, Resolution};

        // Classification can take longer than a capture. Start the evidence interval
        // before it, so handback cannot silently move the preview into a new session.
        let observation = self.state.lock().unwrap().observation();
        let check_input = || {
            ensure!(
                observation.session_id == session_id
                    && observation.is_current(&self.state.lock().unwrap()),
                "Input occurred during action resolution. Observe again before retrying."
            );
            Ok::<_, anyhow::Error>(())
        };
        let preview = |resolution: &Resolution, frame_id: Option<&str>| {
            natural::preview_result(
                resolution,
                frame_id,
                Some(session_id),
                self.state.lock().unwrap().keyboard_scope(),
            )
        };
        check_input()?;
        let vision_permit = self.vision_budget.acquire().map_err(anyhow::Error::msg)?;
        let decision = natural::classify_click(model, &request)
            .await
            .map_err(anyhow::Error::msg)?;
        check_input()?;
        if let Some(resolution) = decision {
            return Ok(preview(&resolution, None));
        }
        let preview_permit = self
            .click_preview_slot
            .clone()
            .try_acquire_owned()
            .context("Another click preview is in progress")?;
        let permit = self
            .desktop_slot
            .try_acquire()
            .context("Another desktop operation is in progress")?;
        let (info, original) = capture().await?;
        let original = natural::GroundingFrame::with_permit(original, vision_permit)
            .with_click_slot(preview_permit);
        check_input()?;
        drop(permit);
        let size = info.pixel_size;
        let resolution = natural::resolve_click(
            model,
            &request,
            original.clone(),
            size.0,
            size.1,
            natural::OVERVIEW_EDGE,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        check_input()?;
        let Resolution::Click { x, y, .. } = &resolution else {
            return Ok(preview(&resolution, Some(&info.frame_id)));
        };
        let point = (*x, *y);
        let _permit = self
            .desktop_slot
            .try_acquire()
            .context("Another desktop operation is in progress")?;
        check_input()?;
        let (fresh, current) = capture().await?;
        ensure!(
            fresh.pixel_size == size && fresh.logical_size == info.logical_size,
            "Monitor dimensions changed"
        );
        let changed = tokio::task::spawn_blocking(move || {
            stability::compare_context(
                original.bytes(),
                &current,
                size,
                point,
                request.verification_region,
            )
        })
        .await??;
        check_input()?;
        match changed {
            stability::ScreenChange::Target(change) => {
                Ok(change.result(session_id, &fresh.frame_id))
            }
            stability::ScreenChange::BroadContext => Ok(CallToolResult::structured(json!({
                "status": "screen_context_changed",
                "session_id": session_id,
                "frame_id": null,
                "executed": false,
                "message": "The shared screen changed substantially outside the target area during resolution. Request a fresh screenshot before choosing an action."
            }))),
            stability::ScreenChange::Stable => Ok(preview(&resolution, Some(&info.frame_id))),
        }
    }
}
