use crate::observation::desktop::{DesktopSnapshot, PanelItem};
use rmcp::model::CallToolResult;
use serde_json::json;

pub(crate) const DISCOVERY_GUIDANCE: &str = "Use inspect_desktop({}) to find windows, the system menu, and taskbar items on the shared display, including minimized apps. It works independently of the focused app's accessibility provider.";

pub(crate) async fn inspect_desktop() -> CallToolResult {
    let reply = super::panel_status().await;
    let Some(status) = reply
        .structured_content
        .as_ref()
        .filter(|s| s["status"] == "sharing")
    else {
        return failure(
            "unavailable",
            "A live display grant is required.",
            "Start sharing in the panel.",
            false,
        );
    };
    if status["supports_desktop_inspection"] != true {
        let visual = status["capture_available"] == true;
        return failure(
            "unsupported",
            "The sharing panel does not support desktop inspection for this grant.",
            if visual {
                "Use screenshot to inspect the shared display."
            } else {
                "Check desktop_status."
            },
            visual,
        );
    }
    let Some(session_id) = status["session_id"].as_str() else {
        return failure(
            "unavailable",
            "The panel supplied no current sharing session.",
            "Check desktop_status.",
            false,
        );
    };
    super::call(super::Request::InspectDesktop {
        session_id: session_id.to_owned(),
    })
    .await
    .unwrap_or_else(|_| {
        failure(
            "interrupted",
            "The desktop inspection was interrupted.",
            "Check desktop_status before inspecting again.",
            false,
        )
    })
}

pub(crate) fn failure(
    status: &str,
    reason: &str,
    next_action: &str,
    screenshot_fallback: bool,
) -> CallToolResult {
    CallToolResult::structured_error(json!({
        "source": "desktop",
        "status": status,
        "reason": reason,
        "next_action": next_action,
        "screenshot_fallback": screenshot_fallback,
    }))
}

impl super::Session {
    async fn desktop_snapshot(
        &self,
    ) -> Result<DesktopSnapshot<super::accessibility::ShellRef>, CallToolResult> {
        let super::Session::X11(sharing) = self else {
            return Err(failure(
                "unsupported",
                "This share has no desktop inventory provider.",
                "Use screenshot to inspect the shared display.",
                true,
            ));
        };
        let Ok(initial) = sharing.desktop_overview().await else {
            return Err(failure(
                "unavailable",
                "The shared display or window stack could not be verified.",
                "Check desktop_status before inspecting again.",
                false,
            ));
        };
        let mut shell = super::accessibility::inspect_shell(sharing, &initial.docks).await;
        // The shell and window manager reply independently. Refresh visibility
        // after shell discovery, which can wait for an accessibility provider.
        let Ok(native) = sharing.desktop_overview().await else {
            return Err(failure(
                "unavailable",
                "The shared display changed during inspection.",
                "Check desktop_status and inspect again.",
                false,
            ));
        };
        if initial.docks != native.docks {
            shell.items.clear();
            shell.partial_reason = Some("shell_changed");
        }
        let mut reasons = Vec::new();
        if native.coverage == "partial" {
            reasons.push("window_inventory_partial");
        }
        if let Some(reason) = shell.partial_reason {
            reasons.push(reason);
        }
        Ok(DesktopSnapshot {
            display_name: native.display_name,
            size_px: native.size_px,
            windows: native.windows,
            items: shell.items,
            coverage_reasons: reasons,
        })
    }
}

impl super::Controller {
    pub(super) async fn inspect_desktop(
        &self,
        session: &super::Session,
        session_id: &str,
    ) -> CallToolResult {
        let Ok(_slot) = self.desktop_slot.try_acquire() else {
            return failure(
                "busy",
                "Another desktop operation is in progress.",
                "Inspect again after the current operation finishes.",
                false,
            );
        };
        let snapshot = match session.desktop_snapshot().await {
            Ok(snapshot) => snapshot,
            Err(response) => return response,
        };
        let mut state = self.state.lock().unwrap();
        if state.session_id != session_id || !matches!(state.phase, super::Phase::Live(_)) {
            return failure(
                "session_changed",
                "The display grant changed during inspection.",
                "Check desktop_status before inspecting again.",
                false,
            );
        }
        let mut panel_items = Vec::new();
        let mut minimized = Vec::new();
        if !snapshot.items.is_empty() {
            if snapshot.items.len() > super::semantic::MAX_REFERENCES {
                return failure(
                    "unavailable",
                    "The shell provider exceeded the reference limit.",
                    "Inspect again.",
                    false,
                );
            }
            let batch = state
                .shell_references
                .begin_batch(snapshot.items.len(), std::time::Instant::now());
            for item in snapshot.items {
                let token = uuid::Uuid::new_v4().to_string();
                if let Some(app) = item.minimized_app {
                    minimized.push(json!({"app":app,"state":"minimized","visibility":"not_visible","size_px":null,"shared_bounds_px":null,"taskbar_ref":token}));
                }
                panel_items.push(PanelItem {
                    target_ref: token.clone(),
                    name: item.name,
                    shared_bounds_px: item.shared_bounds_px,
                    role: item.role,
                    window_count: item.window_count,
                });
                batch.push((token, item.identity));
            }
        }
        let mut overview = json!({
            "status":"ok","source":"desktop","scope":"shared_display","session_id":session_id,
            "display":{"name":snapshot.display_name, "size_px":snapshot.size_px},
            "coverage":if snapshot.coverage_reasons.is_empty() { "complete" } else { "partial" },
            "coverage_reasons":snapshot.coverage_reasons,"windows":snapshot.windows,"panel_items":panel_items,"minimized_windows":minimized
        });
        self.add_control_status(&state, &mut overview);
        overview["next_action"] = json!(match overview["control_state"].as_str() {
            Some("view_only") =>
                "Use this information to answer the request. This share is view-only.",
            Some("user_active") =>
                "For input, wait_for_control, then inspect_desktop again in the returned session.",
            _ if !panel_items.is_empty() =>
                "To activate an identified panel item, call click_accessible with this session_id and target_ref set to its ref. To restore a minimized window, use its taskbar_ref as target_ref. Inspect the desktop again for a newly opened menu or taskbar group, or use inspect_window for controls inside the focused app. Use a screenshot if the available context cannot distinguish the intended item.",
            _ =>
                "For controls inside the focused app, check accessibility_readiness and use inspect_window when available. Use a screenshot if you need to locate a desktop item missing from this overview.",
        });
        if snapshot
            .coverage_reasons
            .contains(&"cinnamon_provider_unavailable")
        {
            overview["shell_guidance"] = json!(
                "For shell controls, check that Linux Desktop MCP Overview is enabled in Cinnamon Extensions. Window inspection is available independently."
            );
        }
        CallToolResult::structured(overview)
    }
}

pub(super) async fn resolve_shell(
    sharing: &super::x11::Sharing,
    item: &super::accessibility::ShellRef,
    pointer_arrived: bool,
) -> Result<super::AccessibleTarget, super::AccessibleTargetFailure> {
    let target = super::accessibility::resolve_shell(sharing, item, pointer_arrived)
        .await
        .map_err(|reason| super::AccessibleTargetFailure::new("stale_ref", reason))?;
    if target.matched.control.state != crate::observation::ControlState::Enabled {
        return Err(super::AccessibleTargetFailure::new(
            "ineligible",
            "The shell control is not verifiably enabled.",
        ));
    }
    Ok(super::AccessibleTarget {
        scope: target.scope,
        matched: target.matched,
        checked: None,
        focused: None,
    })
}
