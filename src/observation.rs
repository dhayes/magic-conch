#[cfg(all(target_os = "linux", feature = "desktop"))]
pub(crate) mod desktop;

use std::time::Instant;

use rmcp::{
    model::CallToolResult,
    schemars::{self, JsonSchema},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    natural::{GroundingFrame, OVERVIEW_EDGE, View, normalized_pixel},
    ollama::{LocateAnswer, NormalizedBounds, Ollama},
    verification::Region,
};

#[cfg(all(test, target_os = "linux", feature = "desktop"))]
pub(crate) static CAPTURE_CALLS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(all(test, target_os = "linux", feature = "desktop"))]
pub(crate) static MODEL_CALLS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

const MAX_QUESTION_CHARS: usize = 1000;
const MAX_IMAGE_RESULT_ORDINAL: usize = 32;

/// Discover controls in the currently focused window of the active display grant.
#[derive(Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct WindowInspection {
    /// Optional current sharing session. If the grant changed, inspection stops before reading controls.
    #[schemars(length(min = 1, max = 128))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) session_id: Option<String>,
    /// Optional case-insensitive substring of the accessible name. Some providers also match the role.
    #[schemars(length(min = 1, max = 240))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) query: Option<String>,
    /// A group or control reference returned in the current session.
    #[schemars(length(min = 1, max = 128))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) within_ref: Option<String>,
    /// Limit results to controls under a verified document ancestor, such as a Firefox page. Requires supports_document_inspection.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) document_only: bool,
}

impl WindowInspection {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.session_id.as_ref().is_some_and(|s| {
            s.is_empty() || s.len() > 128 || !s.bytes().all(|b| b.is_ascii_graphic())
        }) {
            return Err("Supply the current session_id or omit it.");
        }
        if self.query.as_ref().is_some_and(|q| {
            q.trim().is_empty() || q.chars().count() > 240 || q.chars().any(char::is_control)
        }) {
            return Err("Supply a discovery query of 1 to 240 printable characters.");
        }
        if self.within_ref.as_ref().is_some_and(|r| {
            r.is_empty() || r.len() > 128 || !r.bytes().all(|b| b.is_ascii_graphic())
        }) {
            return Err("Use a reference returned by inspect_window in this session.");
        }
        Ok(())
    }
}

pub(crate) fn inspection_failure(
    status: &str,
    reason: &str,
    next_action: &str,
    visual: bool,
) -> CallToolResult {
    CallToolResult::structured_error(json!({
        "source": "accessibility", "status": status, "reason": reason,
        "next_action": next_action, "screenshot_fallback": visual
    }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DescribeOptions {
    /// A specific question about the shared screen. Omit for the overview.
    #[schemars(length(min = 1, max = MAX_QUESTION_CHARS))]
    pub(crate) question: Option<FocusedRequest>,
    /// Description of one visible target to locate in screenshot pixels.
    #[schemars(length(min = 1, max = MAX_QUESTION_CHARS))]
    pub(crate) locate: Option<LocateRequest>,
    /// Find a visible control in the shared desktop using accessibility.
    pub(crate) control: Option<ControlQuery>,
    /// Locate the Nth visible thumbnail in a web image-results grid, starting at 1.
    pub(crate) image_result: Option<ImageResultQuery>,
}

#[derive(Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ImageResultQuery {
    /// One-based position in visual reading order among visible results.
    #[schemars(range(min = 1, max = MAX_IMAGE_RESULT_ORDINAL))]
    pub(crate) ordinal: usize,
    /// Exact, case-sensitive accessible name of the image grid, in any language.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 240))]
    pub(crate) collection_name: Option<String>,
}

impl ImageResultQuery {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if !(1..=MAX_IMAGE_RESULT_ORDINAL).contains(&self.ordinal) {
            return Err("Image result ordinal must be between 1 and 32.");
        }
        if self.collection_name.as_deref().is_some_and(|name| {
            name.trim().is_empty()
                || name.chars().count() > 240
                || name.chars().any(char::is_control)
        }) {
            return Err("Image collection name must contain 1 to 240 characters of text.");
        }
        Ok(())
    }
}

#[derive(Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ControlQuery {
    /// The visible accessible name, matched without regard to case.
    #[schemars(length(min = 1, max = 240))]
    pub(crate) name: String,
    /// Optional role such as button, link, text_field, or image.
    #[schemars(length(min = 1, max = 40))]
    pub(crate) role: Option<String>,
}

impl ControlQuery {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.name.trim().is_empty()
            || self.name.chars().count() > 240
            || self.name.chars().any(char::is_control)
        {
            return Err("Control name must contain 1 to 240 characters of text.");
        }
        if self.role.as_ref().is_some_and(|role| {
            role.is_empty()
                || role.len() > 40
                || !role.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        }) {
            return Err("Control role must be a lowercase role such as button or text_field.");
        }
        Ok(())
    }
}

pub(crate) fn accessibility_unavailable(reason: &str) -> CallToolResult {
    CallToolResult::structured(json!({
        "status": "unavailable",
        "source": "accessibility",
        "reason": reason,
    }))
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct AccessibleControl {
    pub(crate) name: String,
    pub(crate) role: String,
    pub(crate) state: ControlState,
    pub(crate) bounds: crate::verification::Region,
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ControlState {
    Enabled,
    Disabled,
    Unknown,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(try_from = "String")]
pub(crate) struct FocusedRequest(String);

impl TryFrom<String> for FocusedRequest {
    type Error = &'static str;

    fn try_from(question: String) -> Result<Self, Self::Error> {
        let trimmed = question.trim();
        if trimmed.is_empty() || question.chars().count() > MAX_QUESTION_CHARS {
            return Err("Question must contain between 1 and 1000 characters.");
        }
        Ok(Self(trimmed.to_owned()))
    }
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(try_from = "String")]
pub(crate) struct LocateRequest(String);

impl TryFrom<String> for LocateRequest {
    type Error = &'static str;

    fn try_from(target: String) -> Result<Self, Self::Error> {
        let trimmed = target.trim();
        if trimmed.is_empty() || target.chars().count() > MAX_QUESTION_CHARS {
            return Err("Target description must contain between 1 and 1000 characters.");
        }
        Ok(Self(trimmed.to_owned()))
    }
}

pub(crate) enum VisualRequest {
    Question(FocusedRequest),
    Locate(LocateRequest),
}

pub(crate) async fn describe_frame(
    request: Option<VisualRequest>,
    model: &Ollama,
    frame_id: &str,
    frame: GroundingFrame,
    size: (u32, u32),
) -> Result<Value, String> {
    describe_rendered_frame(request, model, frame_id, frame, size, size).await
}

pub(crate) async fn describe_rendered_frame(
    request: Option<VisualRequest>,
    model: &Ollama,
    frame_id: &str,
    frame: GroundingFrame,
    image_size: (u32, u32),
    native_size: (u32, u32),
) -> Result<Value, String> {
    let start = Instant::now();
    let image = View::full(image_size.0, image_size.1, OVERVIEW_EDGE)
        .render(frame.clone(), image_size)
        .await?;
    let preprocess_ms = start.elapsed().as_millis();
    let inference = Instant::now();
    let (mut result, scope) = match request {
        None => return Ok(json!(model.describe(frame_id, &image).await?)),
        Some(VisualRequest::Question(question)) => (
            json!(model.answer(&question.0, &image).await?),
            "focused_question",
        ),
        Some(VisualRequest::Locate(target)) => (
            visual_location(model.locate(&target.0, &image).await?, native_size),
            "visual_location",
        ),
    };
    result["frame_id"] = json!(frame_id);
    result["source"] = json!("vision");
    result["coverage"] = json!({"scope":scope});
    result["timing_ms"] = json!({
        "preprocess": preprocess_ms,
        "model_request": inference.elapsed().as_millis(),
    });
    Ok(result)
}

fn visual_location(answer: LocateAnswer, size: (u32, u32)) -> Value {
    let mut result = json!({"status":"unknown", "pixel_size":size});
    match answer {
        LocateAnswer::Located {
            target,
            x,
            y,
            bounds,
        } => {
            if let (Some(x), Some(y)) = (visual_pixel(x, size.0), visual_pixel(y, size.1)) {
                result["status"] = json!("located");
                result["target"] = json!(target);
                result["point"] = json!({"x":x, "y":y});
                result["requires_screenshot_before_input"] = json!(true);
                if let Some(region) = bounds.and_then(|bounds| pixel_bounds(bounds, size, (x, y))) {
                    result["bounds"] = json!(region);
                }
            }
        }
        LocateAnswer::Ambiguous {} => result["status"] = json!("ambiguous"),
        LocateAnswer::Unknown {} => (),
    }
    result
}

fn visual_pixel(value: i64, size: u32) -> Option<u32> {
    normalized_pixel(value.try_into().ok()?, size).ok()
}

fn pixel_bounds(bounds: NormalizedBounds, size: (u32, u32), point: (u32, u32)) -> Option<Region> {
    let left = visual_pixel(bounds.left, size.0)?;
    let top = visual_pixel(bounds.top, size.1)?;
    let right = visual_pixel(bounds.right, size.0)?;
    let bottom = visual_pixel(bounds.bottom, size.1)?;
    if right <= left || bottom <= top {
        return None;
    }
    Region {
        x: left,
        y: top,
        width: right - left + 1,
        height: bottom - top + 1,
    }
    .validate(size, point)
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_inspection_filter_is_optional_on_the_wire() {
        for (request, enabled, serialized) in [
            (json!({}), false, json!({})),
            (json!({"document_only": false}), false, json!({})),
            (
                json!({"document_only": true}),
                true,
                json!({"document_only": true}),
            ),
        ] {
            let request: WindowInspection = serde_json::from_value(request).unwrap();
            assert_eq!(request.document_only, enabled);
            assert_eq!(serde_json::to_value(request).unwrap(), serialized);
        }
    }

    #[test]
    fn image_result_collection_name_is_optional_and_bounded() {
        let old: ImageResultQuery = serde_json::from_value(json!({"ordinal": 2})).unwrap();
        assert!(old.validate().is_ok());
        assert_eq!(serde_json::to_value(old).unwrap(), json!({"ordinal": 2}));
        for (name, valid) in [
            ("写真一覧".to_owned(), true),
            (" ".to_owned(), false),
            ("Images\n".to_owned(), false),
            ("a".repeat(241), false),
        ] {
            let query = ImageResultQuery {
                ordinal: 2,
                collection_name: Some(name),
            };
            assert_eq!(query.validate().is_ok(), valid);
        }
    }

    #[test]
    fn visual_locations_withhold_uncertain_points_and_invalid_bounds() {
        let locate =
            |answer: Value| visual_location(serde_json::from_value(answer).unwrap(), (1920, 1080));
        for reply in [
            json!({"status":"unknown"}),
            json!({"status":"located","target":"image","x":-1,"y":0}),
            json!({"status":"located","target":"image","x":1001,"y":0}),
        ] {
            assert_eq!(
                locate(reply),
                json!({"status":"unknown","pixel_size":[1920,1080]})
            );
        }
        assert_eq!(
            locate(json!({"status":"ambiguous"})),
            json!({"status":"ambiguous","pixel_size":[1920,1080]}),
        );
        assert!(
            serde_json::from_value::<LocateAnswer>(json!({
                "status":"unknown","x":300,"y":300
            }))
            .is_err()
        );

        for bounds in [
            json!({"left":1000,"top":0,"right":1001,"bottom":1000}),
            json!({"left":1000,"top":0,"right":0,"bottom":1000}),
            json!({"left":0,"top":0,"right":500,"bottom":500}),
        ] {
            let result = locate(json!({
                "status":"located","target":"image","x":1000,"y":1000,"bounds":bounds,
            }));
            assert_eq!(result["point"], json!({"x":1919,"y":1079}));
            assert!(result.get("bounds").is_none());
        }
    }
}
