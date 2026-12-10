use std::time::Instant;

use anyhow::Result;
use rmcp::{
    model::CallToolResult,
    schemars::{self, JsonSchema},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::net::UnixStream;

use super::{Controller, Session, bridge};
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

impl Controller {
    pub(super) async fn serve_focus_context(
        &self,
        socket: &mut UnixStream,
        session_id: &str,
        window: &WindowMatch,
        control: Option<&ControlQuery>,
        report_mismatch: bool,
    ) -> Result<()> {
        let Some((session, mut lease)) = self.observe() else {
            return bridge::write(socket, &unavailable("not_sharing")).await;
        };
        if lease.session_id != session_id {
            return bridge::write(socket, &unavailable("session_changed")).await;
        }
        let mut revision = self.control_revision.subscribe();
        let generation = lease.generation;
        lease
            .deliver_observation_until(
                socket,
                async {
                    Ok(self
                        .focus_context(
                            &session,
                            session_id,
                            generation,
                            window,
                            control,
                            report_mismatch,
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
        session_id: &str,
        generation: u64,
        window: &WindowMatch,
        control: Option<&ControlQuery>,
        report_mismatch: bool,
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
        let input_revision = {
            let state = self.state.lock().unwrap();
            if state.generation != generation
                || state.session_id != session_id
                || state.local_active
            {
                return unavailable("session_changed");
            }
            state.input_revision
        };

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
        if state.generation != generation
            || state.session_id != session_id
            || state.local_active
            || state.input_revision != input_revision
        {
            return unavailable("session_changed");
        }
        match focus {
            Ok(KeyboardFocusCheck::Matched(focus)) => CallToolResult::structured(json!({
                "status":"ok",
                "keyboard_frame_id":state.remember_keyboard_focus(focus, observed_at, None),
            })),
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
