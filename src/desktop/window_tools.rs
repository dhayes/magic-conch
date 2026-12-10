use crate::observation;
use rmcp::model::CallToolResult;
use serde_json::json;

pub(crate) async fn named_preview(
    session_id: &str,
    control: &observation::ControlQuery,
) -> Option<CallToolResult> {
    let status = super::panel_status().await;
    if status.is_error == Some(true) {
        return Some(status);
    }
    let status = status.structured_content?;
    if status["supports_window_inspection"] != true {
        return None;
    }
    let changed = || {
        observation::inspection_failure(
            "session_changed",
            "The preview belongs to a different sharing session.",
            "Inspect the current window.",
            false,
        )
    };
    if status["session_id"].as_str() != Some(session_id) {
        return Some(changed());
    }
    let reply = read_linux_window(
        session_id,
        observation::WindowInspection {
            session_id: None,
            query: Some(control.name.clone()),
            within_ref: None,
            match_status: false,
            document_only: false,
        },
        Some(control.clone()),
    )
    .await;
    let Some(data) = reply
        .structured_content
        .as_ref()
        .filter(|v| v["status"] == "ok")
    else {
        return Some(reply);
    };
    if data["session_id"].as_str() != Some(session_id) {
        return Some(changed());
    }
    let nodes = data["nodes"].as_array()?;
    let name = control.name.trim().to_lowercase();
    let matches: Vec<_> = nodes
        .iter()
        .filter(|n| {
            n["name"].as_str().is_some_and(|s| s.to_lowercase() == name)
                && control
                    .role
                    .as_ref()
                    .is_none_or(|r| n["role"].as_str() == Some(r))
                && !matches!(n["role"].as_str(), Some("group" | "row" | "dialog"))
        })
        .collect();
    let mut result = json!({"source":"accessibility","executed":false,"session_id":session_id,"coverage":data["coverage"]});
    match matches.as_slice() {
        [one] if data["verified_exact"] == true && one["enabled"] == true => {
            result["resolution"] = json!({"status":"click","target_ref":one["ref"],"control":one});
            result["next_action"] = json!(
                "With current input permission, use click_accessible with the proposed target_ref."
            );
        }
        [one] if data["coverage"] == "complete" && one["enabled"] == false => {
            result["resolution"] = json!({"status":"rejected","reason":"disabled"});
            result["next_action"] = json!("Report that the control is disabled.");
        }
        [] if data["coverage"] == "complete" => {
            result["resolution"] = json!({"status":"rejected","reason":"not_found"});
            result["next_action"] = json!("Inspect the focused window for the intended control.");
        }
        _ => {
            result["resolution"] = json!({"status":"rejected","reason":if matches.len()>1 {"ambiguous_target"} else {"insufficient_evidence"}, "candidates":matches,"context":nodes});
            result["next_action"] = json!("Narrow the inspection to the intended group.");
        }
    }
    Some(CallToolResult::structured(result))
}

pub(crate) async fn inspect_window(mut request: observation::WindowInspection) -> CallToolResult {
    let reply = super::panel_status().await;
    let Some(status) = reply
        .structured_content
        .as_ref()
        .filter(|s| s["status"] == "sharing")
    else {
        return observation::inspection_failure(
            "unavailable",
            "A live display grant is required.",
            "Start sharing in the panel.",
            false,
        );
    };
    if status["supports_window_inspection"] != true {
        let visual = status["capture_available"] == true;
        return observation::inspection_failure(
            "unsupported",
            "This share cannot verify the focused accessibility window.",
            if visual {
                "Use screenshot to inspect the shared display."
            } else {
                "Check desktop_status."
            },
            visual,
        );
    }
    if request.match_status && status["supports_status_match"] != true {
        return observation::inspection_failure(
            "unsupported",
            "This panel does not support native status matching.",
            "Use ordinary window inspection or a screenshot of the shared display.",
            false,
        );
    }
    if request.document_only && status["supports_document_inspection"] != true {
        return observation::inspection_failure(
            "unsupported",
            "This panel does not support document-only inspection.",
            "Use ordinary window inspection or update the sharing panel.",
            false,
        );
    }
    let Some(session_id) = status["session_id"].as_str() else {
        return observation::inspection_failure(
            "unavailable",
            "The panel supplied no current sharing session.",
            "Check desktop_status.",
            false,
        );
    };
    // The panel already receives session_id outside the inspection options.
    // Strip the optional MCP precondition for compatibility with older panels.
    if request
        .session_id
        .take()
        .is_some_and(|expected| expected != session_id)
    {
        return observation::inspection_failure(
            "session_changed",
            "The requested sharing session changed.",
            "Check desktop_status and inspect the current window.",
            false,
        );
    }
    read_linux_window(session_id, request, None).await
}

async fn read_linux_window(
    session_id: &str,
    request: observation::WindowInspection,
    exact: Option<observation::ControlQuery>,
) -> CallToolResult {
    if let Ok(result) = super::call(super::Request::InspectWindow {
        session_id: session_id.to_owned(),
        request,
        exact,
    })
    .await
    {
        return result;
    }
    let status = super::panel_status().await;
    let live = status
        .structured_content
        .as_ref()
        .filter(|s| s["status"] == "sharing");
    match live {
        Some(s) if s["control_state"] == "user_active" => observation::inspection_failure(
            "interrupted",
            "Local input interrupted the inspection.",
            "Call wait_for_control.",
            false,
        ),
        Some(_) => observation::inspection_failure(
            "interrupted",
            "The window inspection was interrupted.",
            "Inspect the current window again.",
            false,
        ),
        None => observation::inspection_failure(
            "unavailable",
            "The sharing session ended or the panel is unavailable.",
            "Check desktop_status.",
            false,
        ),
    }
}
