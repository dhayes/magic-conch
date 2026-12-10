use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::{AccessibleTarget, AccessibleTargetFailure, Controller, Session, accessibility, x11};
use crate::input::ReferenceUse;
use crate::observation::WindowInspection;
use rmcp::model::CallToolResult;
use serde_json::json;

const REFERENCE_LIFETIME: Duration = Duration::from_secs(120);
// Each inspection retains a provider connection for identity. Bound the number
// of connections as well as the number of handles even for one-result queries.
const MAX_INSPECTIONS: usize = 8;
pub(super) const MAX_REFERENCES: usize = 512;

struct Batch<T> {
    created: Instant,
    last_used: Instant,
    entries: Vec<(String, T)>,
}

pub(super) struct References<T = accessibility::ElementRef>(VecDeque<Batch<T>>);

impl<T> Default for References<T> {
    fn default() -> Self {
        Self(VecDeque::new())
    }
}

impl<T> References<T> {
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    pub(super) fn begin_batch(&mut self, size: usize, now: Instant) -> &mut Vec<(String, T)> {
        self.0
            .retain(|batch| now.duration_since(batch.created) < REFERENCE_LIFETIME);
        let mut count = self
            .0
            .iter()
            .map(|batch| batch.entries.len())
            .sum::<usize>();
        while self.0.len() >= MAX_INSPECTIONS || count + size > MAX_REFERENCES {
            let oldest = self
                .0
                .iter()
                .enumerate()
                .min_by_key(|(_, batch)| batch.last_used)
                .map(|(index, _)| index)
                .expect("a single inspection fits in the table");
            let removed = self.0.remove(oldest).unwrap();
            count -= removed.entries.len();
        }
        self.0.push_back(Batch {
            created: now,
            last_used: now,
            entries: Vec::with_capacity(size),
        });
        &mut self.0.back_mut().unwrap().entries
    }

    pub(super) fn get(&mut self, token: &str, now: Instant) -> Option<&T> {
        // Keep the form the client is actively operating. Reading unrelated
        // controls can evict idle batches, but never extends a handle's TTL.
        for batch in self
            .0
            .iter_mut()
            .rev()
            .take_while(|batch| now.duration_since(batch.created) < REFERENCE_LIFETIME)
        {
            if let Some((_, entry)) = batch.entries.iter().find(|(id, _)| id == token) {
                batch.last_used = now;
                return Some(entry);
            }
        }
        None
    }
}

impl References<accessibility::ElementRef> {
    pub(super) fn register_nodes(
        &mut self,
        inspected: Vec<accessibility::InspectedNode>,
        now: Instant,
    ) -> Vec<serde_json::Value> {
        let mut tokens = Vec::new();
        let mut nodes = Vec::new();
        let entries = self.begin_batch(inspected.len(), now);
        for node in inspected {
            let token = uuid::Uuid::new_v4().to_string();
            entries.push((token.clone(), node.identity));
            let mut fields = node.fields;
            fields["ref"] = json!(token);
            if let Some(parent) = node.parent.and_then(|index| tokens.get(index)) {
                fields["parent"] = json!(parent);
            }
            tokens.push(token);
            nodes.push(fields);
        }
        nodes
    }
}

impl Controller {
    pub(super) async fn inspect_window(
        &self,
        session: &Session,
        session_id: &str,
        request: WindowInspection,
        exact: Option<crate::observation::ControlQuery>,
    ) -> CallToolResult {
        if let Err(message) = request.validate() {
            return super::tool_error(message);
        }
        let Session::X11(sharing) = session else {
            return CallToolResult::structured_error(
                json!({"status":"unsupported","source":"accessibility","screenshot_fallback":true,
                "next_action":"Use a screenshot of the granted display."}),
            );
        };
        let within = match request
            .within_ref
            .as_deref()
            .map(|token| self.reference(session_id, token))
            .transpose()
        {
            Ok(within) => within,
            Err(error) => return error.click_result(),
        };
        let Ok(_slot) = self.desktop_slot.try_acquire() else {
            return CallToolResult::structured_error(
                json!({"status":"busy","next_action":"Inspect again when the current desktop operation finishes."}),
            );
        };
        let unique = if let Some(exact) = &exact {
            if exact.validate().is_err()
                || request.within_ref.is_some()
                || request.document_only
                || request.match_status
            {
                return super::tool_error("Invalid named preview.");
            }
            accessibility::unique_reference(sharing, exact)
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        let verified_exact = unique.is_some();
        let inspection = if let Some(node) = unique {
            accessibility::Inspection {
                status_match: None,
                focus: None,
                nodes: vec![node],
                partial_reason: None,
                traversal: None,
            }
        } else {
            match accessibility::inspect(
                sharing,
                request.query.as_deref(),
                within.as_ref(),
                request.document_only,
                request.match_status,
            )
            .await
            {
                Ok(inspection) => inspection,
                Err(reason) => {
                    if within.is_some() {
                        return AccessibleTargetFailure::new("stale_ref", reason).click_result();
                    }
                    return AccessibleTargetFailure::unavailable(reason).click_result();
                }
            }
        };
        let mut state = self.state.lock().unwrap();
        if state.session_id != session_id || !matches!(state.phase, super::Phase::Live(_)) {
            return AccessibleTargetFailure::new(
                "session_changed",
                "The sharing session changed during inspection.",
            )
            .click_result();
        }
        if request.match_status {
            let coverage = if inspection.status_match.is_some() {
                "first_match"
            } else if inspection.partial_reason.is_some() {
                "partial"
            } else {
                "complete"
            };
            let matches: Vec<_> = inspection
                .status_match
                .into_iter()
                .map(|name| json!({"scope":"status_bar", "name":name}))
                .collect();
            return CallToolResult::structured(json!({
                "status":"ok", "source":"accessibility", "session_id":session_id, "scope":"focused_shared_window",
                "status_matches":matches, "coverage":coverage,
                "partial_reason":inspection.partial_reason,
            }));
        }
        if inspection.nodes.len() > MAX_REFERENCES {
            return AccessibleTargetFailure::unavailable(
                "The inspection exceeded its reference limit.",
            )
            .click_result();
        }
        let mut nodes = Vec::new();
        let now = Instant::now();
        if let Some(token) = request.within_ref.as_deref()
            && state.references.get(token, now).is_none()
        {
            return AccessibleTargetFailure::new(
                "stale_ref",
                "The reference expired during inspection.",
            )
            .click_result();
        }
        // Refreshing one previously inspected control reuses its live handle.
        // Another client can evict a handle while the provider read is pending,
        // so verify that the original entry still exists before publishing it.
        if let (Some(token), [node]) = (request.within_ref.as_deref(), inspection.nodes.as_slice())
            && state
                .references
                .get(token, now)
                .is_some_and(|known| known.same_element(&node.identity))
        {
            let mut fields = node.fields.clone();
            fields["ref"] = json!(token);
            nodes.push(fields);
        } else if !inspection.nodes.is_empty() {
            nodes = state.references.register_nodes(inspection.nodes, now);
        }
        let mut data = json!({"status":"ok","session_id":session_id,"scope":"focused_shared_window","source":"accessibility",
            "coverage":if inspection.partial_reason.is_some() { "partial" } else { "complete" }, "nodes":nodes});
        if request.document_only {
            data["document_only"] = json!(true);
        }
        if let Some((visited_nodes, node_limit)) = inspection.traversal {
            data["traversal"] = json!({"visited_nodes":visited_nodes,"node_limit":node_limit});
        }
        // The native focus was checked against the observed provider window. A
        // keyboard token is usable once, and only while X11 still verifies it.
        if exact.is_none()
            && !nodes.is_empty()
            && session.control_enabled()
            && !state.local_active
            && let Some(focus) = inspection.focus
        {
            data["keyboard_frame_id"] = json!(state.remember_keyboard_focus(focus, now, None));
            data["keyboard_guidance"] = json!(
                "For one keyboard action in this focused window, pass keyboard_frame_id as frame_id. To group known keys and shortcuts, declare the intended window in desktop_steps and omit the per-step frame_id. The panel checks window focus before each key or shortcut. Take a screenshot only if you need pixels."
            );
        }
        if exact.is_some() {
            data["verified_exact"] = json!(verified_exact);
        }
        if let Some(reason) = inspection.partial_reason {
            data["coverage_reason"] = json!(reason);
            data["next_action"] = if reason == "icon_geometry_unavailable" {
                json!(accessibility::ICON_GEOMETRY_GUIDANCE)
            } else if nodes.is_empty() {
                json!("Try a broader query or inspect the current window with empty arguments.")
            } else {
                json!(
                    "Choose a returned ref when its role, name and group identify the target. For more candidates, narrow with within_ref or a query."
                )
            };
        }
        CallToolResult::structured(data)
    }

    pub(super) fn reference(
        &self,
        session_id: &str,
        token: &str,
    ) -> Result<accessibility::ElementRef, AccessibleTargetFailure> {
        let mut state = self.state.lock().unwrap();
        if state.session_id != session_id || !matches!(state.phase, super::Phase::Live(_)) {
            return Err(AccessibleTargetFailure::new(
                "session_changed",
                "The sharing session changed.",
            ));
        }
        state
            .references
            .get(token, Instant::now())
            .cloned()
            .ok_or_else(|| {
                AccessibleTargetFailure::new(
                    "stale_ref",
                    "The control reference expired or is no longer available.",
                )
            })
    }

    pub(super) async fn resolve_reference(
        &self,
        sharing: &x11::Sharing,
        session_id: &str,
        token: &str,
        usage: ReferenceUse,
        pointer_arrived: bool,
    ) -> Result<AccessibleTarget, AccessibleTargetFailure> {
        let shell = {
            let mut state = self.state.lock().unwrap();
            (state.session_id == session_id && matches!(state.phase, super::Phase::Live(_)))
                .then(|| state.shell_references.get(token, Instant::now()).cloned())
                .flatten()
        };
        if let Some(shell) = shell {
            if usage != ReferenceUse::Click {
                return Err(AccessibleTargetFailure::new(
                    "ineligible",
                    "Desktop panel references only support clicks.",
                ));
            }
            return super::overview::resolve_shell(sharing, &shell, pointer_arrived).await;
        }
        let element = self.reference(session_id, token)?;
        let current =
            accessibility::resolve_element(sharing, &element, usage == ReferenceUse::Click).await?;
        if usage != ReferenceUse::InspectState {
            match current.fields["enabled"].as_bool() {
                Some(true) => (),
                Some(false) => {
                    return Err(AccessibleTargetFailure::new(
                        "disabled",
                        "The target is disabled.",
                    ));
                }
                None => {
                    return Err(AccessibleTargetFailure::new(
                        "unverifiable",
                        "The target's enabled state could not be verified.",
                    ));
                }
            }
        }
        if usage == ReferenceUse::Type {
            if !current.editable || current.matched.control.role != "text_field" {
                return Err(AccessibleTargetFailure::new(
                    "ineligible",
                    "The reference does not identify a verified editable field.",
                ));
            }
            if current.fields["focused"] != true {
                return Err(AccessibleTargetFailure::new(
                    "unfocused",
                    "The intended field does not have verified focus.",
                ));
            }
        }
        if pointer_arrived {
            sharing
                .recheck_accessibility_pointer(&current.scope)
                .await
                .map_err(|_| {
                    AccessibleTargetFailure::new(
                        "stale_ref",
                        "The pointer no longer reaches the target window.",
                    )
                })?;
        }
        Ok(AccessibleTarget {
            scope: current.scope,
            matched: current.matched,
            checked: current.fields["checked"].as_bool(),
            focused: current.fields["focused"].as_bool(),
        })
    }
}

#[derive(Debug)]
pub(super) struct AlreadySatisfied;

impl std::fmt::Display for AlreadySatisfied {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("The checkbox already has the desired state.")
    }
}

impl std::error::Error for AlreadySatisfied {}

impl AccessibleTarget {
    pub(super) fn satisfies_transition(
        &self,
        transition: crate::input::CheckboxTransition,
    ) -> Result<bool, AccessibleTargetFailure> {
        if self.matched.control.role != "check_box" {
            return Err(AccessibleTargetFailure::new(
                "ineligible",
                "Checkbox transitions require a verified checkbox.",
            ));
        }
        self.checked
            .map(|state| state == transition.to.checked)
            .ok_or_else(|| {
                AccessibleTargetFailure::new(
                    "unverifiable",
                    "The current checkbox state is mixed or unknown.",
                )
            })
    }
}

pub(super) async fn observe_checkbox<
    F: Future<Output = Result<AccessibleTarget, AccessibleTargetFailure>>,
>(
    resolve: impl Fn() -> F,
    desired: bool,
) -> super::Verification<super::AccessibleControl> {
    use super::Verification;
    let sent = tokio::time::Instant::now();
    let observation = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let target = resolve().await?;
            if target.checked == Some(desired) {
                return Ok::<_, AccessibleTargetFailure>(target.matched.control);
            }
            tokio::time::sleep(Duration::from_millis(75)).await;
        }
    })
    .await;
    match observation {
        Ok(Ok(control)) => Verification::Verified {
            source: "accessibility",
            control,
            after_click_ms: sent.elapsed().as_millis(),
        },
        Ok(Err(failure)) => Verification::Unavailable {
            reason: failure.to_string(),
        },
        Err(_) => Verification::TimedOut,
    }
}

pub(super) async fn observe_focus<
    F: Future<Output = Result<AccessibleTarget, AccessibleTargetFailure>>,
>(
    resolve: impl Fn() -> F,
    window: super::EvidenceWindow,
) -> Result<AccessibleTarget, super::Verification<super::AccessibleControl>> {
    use super::Verification;
    let observed = tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            let target = resolve()
                .await
                .map_err(|failure| Verification::Unavailable {
                    reason: failure.to_string(),
                })?;
            if super::EvidenceWindow::from(&target.scope) != window {
                return Err(Verification::Unavailable {
                    reason: "The focused window changed.".into(),
                });
            }
            if target.focused == Some(true)
                && target.matched.control.state == super::ControlState::Enabled
            {
                return Ok(target);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    observed.unwrap_or(Err(Verification::TimedOut))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn using_one_control_keeps_its_form_until_expiry() {
        let start = Instant::now();
        let mut refs = References::default();
        refs.begin_batch(2, start)
            .extend([("field".into(), 1), ("submit".into(), 2)]);
        for i in 1..=MAX_INSPECTIONS {
            let time = start + Duration::from_secs(i as u64);
            assert_eq!(refs.get("field", time), Some(&1));
            refs.begin_batch(1, time).push((format!("extra-{i}"), 3));
        }
        assert_eq!(
            refs.get("submit", start + Duration::from_secs(10)),
            Some(&2)
        );
        assert_eq!(refs.get("field", start + REFERENCE_LIFETIME), None);
    }

    #[test]
    fn two_inspections_preserve_both_clients_references_through_capacity_and_expiry() {
        let start = Instant::now();
        let mut refs = References::default();
        for (reference, target) in [("first", "work"), ("second", "personal")] {
            refs.begin_batch(1, start).push((reference.into(), target));
        }
        assert_eq!(refs.get("first", start), Some(&"work"));
        assert_eq!(refs.get("second", start), Some(&"personal"));
        for _ in 2..MAX_INSPECTIONS {
            refs.begin_batch(1, start)
                .push((uuid::Uuid::new_v4().to_string(), "later"));
        }
        refs.begin_batch(1, start)
            .push(("another".into(), "newest"));
        assert_eq!(refs.get("first", start), None);
        assert_eq!(refs.get("second", start), Some(&"personal"));
        assert_eq!(refs.get("second", start + REFERENCE_LIFETIME), None);
        refs.clear();
        assert_eq!(refs.get("another", start), None);
    }
}
