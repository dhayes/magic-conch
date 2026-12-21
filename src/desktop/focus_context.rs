use std::time::Instant;

use anyhow::Result;
use rmcp::{
    model::CallToolResult,
    schemars::{self, JsonSchema},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::net::UnixStream;

use super::{Controller, ObservationStamp, Session, State, bridge};
use crate::input::KeyboardFocus;
use crate::observation::{ControlQuery, ControlState};

pub(crate) enum KeyboardFocusCheck {
    Matched(KeyboardFocus),
    Miss,
    Mismatch {
        window_id: u32,
        app: Option<String>,
        reason: &'static str,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct WindowMatch {
    pub(crate) app: Option<String>,
    pub(crate) title_contains: Option<String>,
}

impl WindowMatch {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.app.is_none() && self.title_contains.is_none() {
            return Err("Supply app, title_contains, or both to identify the intended window.");
        }
        let invalid = |value: &str, limit| {
            value.trim().is_empty() || value.len() > limit || value.chars().any(char::is_control)
        };
        if self.app.as_deref().is_some_and(|app| invalid(app, 96)) {
            return Err(
                "app must be nonblank, at most 96 UTF-8 bytes, and free of control characters.",
            );
        }
        if self
            .title_contains
            .as_deref()
            .is_some_and(|title| invalid(title, 256))
        {
            return Err(
                "title_contains must be nonblank, at most 256 UTF-8 bytes, and free of control characters.",
            );
        }
        Ok(())
    }
}

fn unavailable(reason_code: &str) -> CallToolResult {
    CallToolResult::structured(json!({"status":"unavailable", "reason_code":reason_code}))
}

impl State {
    // A window check can mint a new token, or confirm an existing field-bound
    // token without replacing it or extending its lifetime.
    fn checked_focus_token(
        &mut self,
        focus: KeyboardFocus,
        observed_at: Instant,
        prior: Option<&str>,
    ) -> Option<String> {
        let Some(token) = prior else {
            return Some(self.remember_keyboard_focus(focus, observed_at, None));
        };
        let observation = self.current_keyboard_observation(token)?;
        (observation.focus == focus && observation.focused_ref.is_some()).then(|| token.to_owned())
    }
}

impl Controller {
    pub(super) async fn serve_focus_context(
        &self,
        socket: &mut UnixStream,
        session_id: &str,
        window: &WindowMatch,
        control: Option<&ControlQuery>,
        report_mismatch: bool,
        keyboard_frame_id: Option<&str>,
    ) -> Result<()> {
        // Takeover rotates the session ID without replacing the native grant.
        let mut revision = self.control_revision.subscribe();
        let Some((session, mut lease)) = self.observe() else {
            return bridge::write(socket, &unavailable("not_sharing")).await;
        };
        let observation = self.state.lock().unwrap().observation();
        if lease.session_id != session_id
            || observation.session_id != session_id
            || observation.generation != lease.generation
        {
            return bridge::write(socket, &unavailable("session_changed")).await;
        }
        lease
            .deliver_observation_until(
                socket,
                async {
                    Ok(self
                        .focus_context(
                            &session,
                            &observation,
                            window,
                            control,
                            report_mismatch,
                            keyboard_frame_id,
                        )
                        .await)
                },
                async {
                    let _ = revision.changed().await;
                },
            )
            .await
            .map(|_| ())
    }

    async fn focus_context(
        &self,
        session: &Session,
        observation: &ObservationStamp,
        window: &WindowMatch,
        control: Option<&ControlQuery>,
        report_mismatch: bool,
        keyboard_frame_id: Option<&str>,
    ) -> CallToolResult {
        if window.validate().is_err() {
            return unavailable("invalid_window_match");
        }
        if control.is_some_and(|control| control.validate().is_err()) {
            return unavailable("invalid_control_match");
        }
        let Session::X11(sharing) = session else {
            return unavailable("unsupported");
        };
        if !sharing.control_enabled() {
            return unavailable("view_only");
        }
        let Ok(_slot) = self.desktop_slot.try_acquire() else {
            return unavailable("busy");
        };
        if *self.key_hold_active.borrow() {
            return unavailable("key_hold_active");
        }
        {
            let state = self.state.lock().unwrap();
            if !observation.is_current(&state) || state.local_active {
                return unavailable("session_changed");
            }
        }

        let observed_at = Instant::now();
        let focus = sharing.match_keyboard_focus(window, report_mismatch).await;
        let focus = match (focus, control) {
            (Ok(KeyboardFocusCheck::Matched(focus)), Some(control)) => {
                let Ok((scope, matches)) =
                    Self::lookup_accessible_matches(sharing, control, false).await
                else {
                    return unavailable("control_lookup_unavailable");
                };
                if focus.managed_window != Some(scope.xid) || focus.leaf != scope.focus {
                    return CallToolResult::structured(json!({"status":"miss"}));
                }
                match matches.as_slice() {
                    [target] if target.control.state == ControlState::Enabled => (),
                    [] | [_] => return CallToolResult::structured(json!({"status":"miss"})),
                    _ => {
                        return CallToolResult::structured(json!({
                            "status":"ambiguous", "reason":"More than one visible control matches the readiness check."
                        }));
                    }
                }
                sharing
                    .match_keyboard_focus(window, false)
                    .await
                    .map(|latest| match latest {
                        KeyboardFocusCheck::Matched(latest) if latest == focus => {
                            KeyboardFocusCheck::Matched(latest)
                        }
                        _ => KeyboardFocusCheck::Miss,
                    })
            }
            (focus, _) => focus,
        };
        let mut state = self.state.lock().unwrap();
        if !observation.is_current(&state) || state.local_active {
            return unavailable("session_changed");
        }
        match focus {
            Ok(KeyboardFocusCheck::Matched(focus)) => {
                let Some(token) = state.checked_focus_token(focus, observed_at, keyboard_frame_id)
                else {
                    return unavailable("stale_focus");
                };
                CallToolResult::structured(json!({"status":"ok","keyboard_frame_id":token}))
            }
            Ok(KeyboardFocusCheck::Miss) => CallToolResult::structured(json!({"status":"miss"})),
            Ok(KeyboardFocusCheck::Mismatch {
                window_id,
                app,
                reason,
            }) => CallToolResult::structured(json!({
                "status":"miss", "managed_window_id":window_id, "observed_app":app, "reason_code":reason,
            })),
            Err(_) => unavailable("native_focus_unavailable"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirming_a_field_requires_current_evidence_and_never_refreshes_it() {
        let controller = Controller::new();
        let mut state = controller.state.lock().unwrap();
        let start = Instant::now();
        let focus = KeyboardFocus {
            leaf: 1,
            managed_window: Some(42),
        };
        let window = state.checked_focus_token(focus, start, None).unwrap();
        assert!(
            state
                .checked_focus_token(focus, start, Some(&window))
                .is_none()
        );

        let field = state.remember_keyboard_focus(focus, start, Some("field".into()));
        let changed = KeyboardFocus { leaf: 2, ..focus };
        let now = Instant::now();
        assert!(
            state
                .checked_focus_token(changed, now, Some(&field))
                .is_none()
        );
        assert_eq!(
            state
                .checked_focus_token(focus, now, Some(&field))
                .as_deref(),
            Some(field.as_str())
        );
        assert_eq!(
            state
                .current_keyboard_observation(&field)
                .unwrap()
                .observed_at,
            start
        );
        state.input_revision += 1;
        assert!(
            state
                .checked_focus_token(focus, now, Some(&field))
                .is_none()
        );

        let old = now - crate::input::FRAME_AGE - std::time::Duration::from_secs(1);
        let expired = state.remember_keyboard_focus(focus, old, Some("field".into()));
        assert!(
            state
                .checked_focus_token(focus, now, Some(&expired))
                .is_none()
        );
    }

    #[test]
    fn workflow_window_match_bounds_and_validates_fields() {
        let validate = |app, title_contains| {
            WindowMatch {
                app,
                title_contains,
            }
            .validate()
        };
        assert!(validate(None, None).is_err());
        assert!(validate(Some("Editor".into()), None).is_ok());
        assert!(validate(None, Some("Résumé".into())).is_ok());
        assert!(validate(Some(" ".into()), Some("notes".into())).is_err());
        assert!(validate(Some("app\0class".into()), None).is_err());
        assert!(validate(None, Some("notes\nsecond".into())).is_err());
        assert!(validate(Some("a".repeat(96)), Some("é".repeat(128))).is_ok());
        assert!(validate(Some("a".repeat(97)), None).is_err());
        assert!(validate(None, Some("é".repeat(129))).is_err());
        assert!(serde_json::from_value::<WindowMatch>(json!({"application":"Editor"})).is_err());
    }
}
