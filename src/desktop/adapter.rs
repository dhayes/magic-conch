//! Translate MCP reads to panel calls. Keep legacy version checks off the native paths.

use super::{Request, bridge, overview, tool_error};
use anyhow::{Context as _, Result};
use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::json;

pub(crate) use bridge::status as panel_status;

pub(crate) async fn panel_status_with_accessibility() -> CallToolResult {
    bridge::status_with_accessibility().await
}

pub(crate) async fn preview_without_model(
    session_id: &str,
    resolution: &crate::natural::Resolution,
) -> CallToolResult {
    let response = panel_status().await;
    if response.is_error == Some(true) {
        return response;
    }
    let Some(status) = response.structured_content else {
        return tool_error("Start sharing in the panel.");
    };
    if status["status"] != "sharing" {
        return tool_error("Start sharing in the panel.");
    }
    if status["session_id"].as_str() != Some(session_id) {
        return tool_error("The instruction belongs to a different sharing session");
    }
    let scope = status["keyboard_scope"]
        .as_str()
        .filter(|scope| matches!(*scope, "shared_display" | "focused_window_any_display"))
        .unwrap_or("unavailable");
    crate::natural::preview_result(resolution, None, Some(session_id), scope)
}

pub(super) fn scrub_monitor_status(result: &mut CallToolResult) {
    // Older panels included implementation details in status.
    if let Some(fields) = &mut result.structured_content {
        let mut changed = fields.as_object_mut().is_some_and(|object| {
            object
                .remove("supports_accessibility_image_results")
                .is_some()
        });
        if let Some(protocol) = fields
            .as_object_mut()
            .and_then(|object| object.remove("window_protocol_v1"))
        {
            for (capability, method) in [
                ("supports_window_inspection", "inspect"),
                ("supports_reference_click", "reference_click"),
                ("supports_targeted_typing", "targeted_typing"),
            ] {
                fields[capability] = json!(protocol[method] == true);
            }
            if let Some(supported) = protocol["desktop"].as_bool() {
                fields["supports_desktop_inspection"] = json!(supported);
                if supported {
                    fields["desktop_inspection_guidance"] = json!(overview::DISCOVERY_GUIDANCE);
                }
            }
            if fields["supports_window_inspection"] == true
                && fields["accessibility_readiness"]["status"] == "provider_registered"
            {
                fields["window_inspection_guidance"] = json!(
                    "For an unfamiliar window, call inspect_window({}) first. Choose a control from its returned role, name and group. Use a query or within_ref to narrow the results."
                );
            }
            changed = true;
        }
        if fields["source"].is_string() && fields["source"] != "monitor" {
            fields["source"] = json!("monitor");
            changed = true;
        }
        if fields["description_available"] == true && fields["supports_verified_model"] != true {
            fields["description_available"] = json!(false);
            changed = true;
        }
        if changed {
            result.content = vec![ContentBlock::text(fields.to_string())];
        }
    }
}

pub(crate) async fn call(request: Request) -> Result<CallToolResult> {
    let status = matches!(request, Request::Status | Request::WaitForControl);
    let screenshot = matches!(request, Request::Screenshot);
    let mut result = if request.uses_model() {
        // One preflight checks both the operation and the verified model transport.
        let capability = match &request {
            Request::FocusedDescription(_) => Some((
                "supports_focused_description",
                "Focused questions are unavailable. Request an overview or use screenshot.",
            )),
            Request::LocateVisual(_) => Some((
                "supports_visual_location",
                "Visual location is unavailable. Use screenshot to locate the target.",
            )),
            _ => None,
        };
        let request = Request::VerifiedModel(Box::new(request));
        bridge::request_size_check(&request)?;
        let status = panel_status().await;
        let Some(fields) = status.structured_content.as_ref() else {
            return Ok(status);
        };
        if fields["status"] == "unavailable" {
            return Ok(status);
        }
        if fields["status"] != "sharing" || fields["capture_available"] == false {
            return Ok(tool_error("Start sharing in the panel."));
        }
        if let Some((field, message)) = capability
            && fields[field] != true
        {
            return Ok(tool_error(message));
        }
        if fields["supports_verified_model"] != true {
            return Ok(tool_error(
                "Restart the sharing panel before sending images to the local model.",
            ));
        }
        bridge::call(request).await?
    } else {
        bridge::call(request).await?
    };
    if status {
        scrub_monitor_status(&mut result);
    }
    if screenshot && result.is_error != Some(true) {
        result = screenshot_on_wire(result)?;
    }
    Ok(result)
}

pub(super) fn screenshot_on_wire(mut result: CallToolResult) -> Result<CallToolResult> {
    for block in &mut result.content {
        if let Some(text) = block.as_text() {
            let mut metadata: serde_json::Value = serde_json::from_str(&text.text)?;
            let fields = metadata
                .as_object_mut()
                .context("Invalid screenshot metadata")?;
            fields.remove("portal_stream_id");
            fields.remove("pipewire_node_id");
            fields.insert("source".into(), json!("monitor"));
            *block = ContentBlock::text(metadata.to_string());
        }
    }

    // A legacy panel may return an unbounded PNG. Count the actual JSON
    // response without allocating another copy of its encoded image.
    let mut budget = ResponseBudget(16 * 1024 * 1024 - 32 * 1024);
    match serde_json::to_writer(&mut budget, &result) {
        Ok(()) => Ok(result),
        Err(error) if error.io_error_kind() == Some(std::io::ErrorKind::FileTooLarge) => {
            Ok(crate::oversized_screenshot())
        }
        Err(error) => Err(error.into()),
    }
}

struct ResponseBudget(usize);

impl std::io::Write for ResponseBudget {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(data.len())
            .ok_or(std::io::ErrorKind::FileTooLarge)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
