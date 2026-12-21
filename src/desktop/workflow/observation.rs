//! A trailing read has its own outcome. It never changes the dispatch receipt
//! or enters request history. Only an explicit actionable read may fall back
//! from native evidence to pixels.
use rmcp::{
    model::ContentBlock,
    schemars::{self, JsonSchema},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{REDRAW_DELAY, Request};
use crate::{desktop, observation::WindowInspection};

#[derive(Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum Observation {
    /// Current sharing state, desktop inventory and accessible controls in the focused window.
    Context,
    /// Accessible controls in the focused window.
    Window,
    /// Only verified controls inside the focused app's document, such as a browser page.
    Document,
    /// Windows and desktop panel controls.
    Desktop,
    /// Look for one exact, case-insensitive message in the focused window's native status bar. Requires observe_query and supports_status_match. Returns no image or input reference.
    StatusMatch,
    /// A screenshot for new coordinates, visible text or appearance.
    Screenshot,
    /// One screenshot after allowing a short interval for the UI to redraw.
    DelayedScreenshot,
    /// Requires observe_query. Returns matching accessible controls and uses a screenshot if none are usable.
    Actionable,
}

impl Observation {
    fn inspection(self, query: Option<String>) -> Option<WindowInspection> {
        match self {
            Self::Desktop | Self::Screenshot | Self::DelayedScreenshot => None,
            _ => Some(WindowInspection {
                session_id: None,
                query,
                within_ref: None,
                match_status: matches!(self, Self::StatusMatch),
                document_only: matches!(self, Self::Document),
            }),
        }
    }

    pub(super) fn validate(self, query: Option<&str>) -> Result<(), &'static str> {
        if query.is_none() && matches!(self, Self::Actionable | Self::StatusMatch) {
            return Err("Supply observe_query for an actionable or status_match observation.");
        }
        match self.inspection(query.map(str::to_owned)) {
            Some(request) => request.validate(),
            None if query.is_some() => Err("This observation does not accept observe_query."),
            None => Ok(()),
        }
    }

    pub(super) async fn read(
        self,
        session_id: &str,
        query: Option<String>,
        cancel: &CancellationToken,
    ) -> (Value, Vec<ContentBlock>) {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => (json!({"status":"cancelled"}), Vec::new()),
            read = self.collect(session_id, query) => read,
        }
    }

    async fn collect(self, session_id: &str, query: Option<String>) -> (Value, Vec<ContentBlock>) {
        let mut data = json!({});
        if matches!(self, Self::Desktop | Self::Context) {
            data["desktop"] = fields(
                Request::InspectDesktop {
                    session_id: session_id.to_owned(),
                },
                session_id,
            )
            .await;
        }
        if let Some(request) = self.inspection(query) {
            let mut window = fields(
                Request::InspectWindow {
                    session_id: session_id.to_owned(),
                    request,
                    exact: None,
                },
                session_id,
            )
            .await;
            if matches!(self, Self::StatusMatch)
                && window["status"] == "ok"
                && !window["status_matches"].is_array()
            {
                window = json!({"status":"unavailable","reason":"No status match evidence."});
            }
            data["window"] = window;
        }
        if matches!(self, Self::Context) {
            let mut sharing = fields(Request::Status, session_id).await;
            if sharing["status"] != "sharing" {
                let outcome = match sharing["status"].as_str() {
                    Some("disconnected" | "starting" | "session_changed") => "session_changed",
                    _ => "unavailable",
                };
                return (json!({"status":outcome}), Vec::new());
            }
            // Project the same scope, readiness, preferences and capabilities as
            // desktop_status, without repeating its tool-specific guidance.
            if let Some(fields) = sharing.as_object_mut() {
                fields.retain(|name, _| !name.ends_with("_guidance"));
            }
            data["sharing"] = sharing;
            data["next_action"] = json!("Check coverage and control_state before choosing input.");
        }
        let fallback = matches!(self, Self::Actionable)
            && data["window"]["status"] != "session_changed"
            && !has_usable_controls(&data["window"]);
        if !fallback && !matches!(self, Self::Screenshot | Self::DelayedScreenshot) {
            return (data, Vec::new());
        }
        if matches!(self, Self::DelayedScreenshot) {
            tokio::time::sleep(REDRAW_DELAY).await;
        }
        let Some((frame, image)) = screenshot().await else {
            data["screenshot"] = json!({"status":"unavailable"});
            return (data, Vec::new());
        };
        if frame["session_id"] != session_id {
            return (json!({"status":"session_changed"}), Vec::new());
        }
        data["screenshot"] = frame;
        if fallback {
            data["next_action"] = json!(desktop::FALLBACK_GUIDANCE);
        }
        (data, vec![image])
    }
}

async fn fields(request: Request, session_id: &str) -> Value {
    let Some(fields) = desktop::call(request)
        .await
        .ok()
        .and_then(|r| r.structured_content)
    else {
        return json!({"status":"unavailable"});
    };
    // Untagged failure diagnostics are allowed, untagged evidence is not.
    if (matches!(fields["status"].as_str(), Some("ok" | "sharing"))
        || fields.get("session_id").is_some())
        && fields["session_id"] != session_id
    {
        return json!({"status":"session_changed"});
    }
    fields
}

async fn screenshot() -> Option<(Value, ContentBlock)> {
    let reply = desktop::call(Request::Screenshot).await.ok()?;
    if reply.is_error == Some(true) {
        return None;
    }
    let frame: Value = reply
        .content
        .iter()
        .find_map(|block| serde_json::from_str(&block.as_text()?.text).ok())?;
    if !frame["frame_id"].is_string() || !frame["session_id"].is_string() {
        return None;
    }
    let image = reply
        .content
        .into_iter()
        .find(|block| block.as_image().is_some_and(|image| !image.data.is_empty()))?;
    Some((frame, image))
}

pub(super) fn status(data: &Value) -> &str {
    if let Some(status) = data["status"].as_str() {
        return status;
    }
    if let Some(frame) = data.get("screenshot") {
        return if frame["frame_id"].is_string() {
            "ok"
        } else {
            "unavailable"
        };
    }
    let mut outcome = "ok";
    for part in ["desktop", "window"]
        .into_iter()
        .filter_map(|key| data.get(key))
    {
        if part["status"] == "session_changed" {
            return "session_changed";
        }
        if part["status"] != "ok" {
            if data.get("sharing").is_none() {
                return "unavailable";
            }
            outcome = "partial";
        } else if part["coverage"] == "partial" {
            outcome = "partial";
        }
    }
    outcome
}

pub(super) fn has_usable_controls(window: &Value) -> bool {
    window["status"] == "ok"
        && window["nodes"].as_array().is_some_and(|nodes| {
            nodes
                .iter()
                .any(|node| node["ref"].is_string() && node["enabled"] == true)
        })
}
