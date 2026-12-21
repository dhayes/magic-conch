mod ocr;

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context as _, Result, bail, ensure};
use rmcp::{
    model::CallToolResult,
    schemars::{self, JsonSchema},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    process::Command,
    sync::Semaphore,
};

use super::{Controller, Session, accessibility, tool_error, x11};
use crate::verification::Region;

const WORKER: &str = include_str!("../../scripts/perception_worker.py");
const MAX_CANDIDATES: usize = 6;
const MAX_WORKER_REPLY: u64 = 256 * 1024;
static PERCEPTION_SLOT: Semaphore = Semaphore::const_new(1);

#[derive(Clone, Copy, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum MatchMode {
    Line,
    #[default]
    Words,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LocateText {
    /// Current sharing session ID. Use "fixture" for a fixture connection.
    pub(crate) session_id: String,
    /// Literal case-sensitive text to locate. Whitespace between words is normalized.
    #[schemars(length(min = 1, max = 240))]
    label: String,
    /// Limit recognition to this rectangle in native pixels of the shared display.
    region: Option<Region>,
    /// Alternatively, check up to eight supplied text rectangles independently.
    #[schemars(length(min = 1, max = 8))]
    candidate_regions: Option<Vec<Region>>,
    /// Match consecutive words (default) or the entire recognized line.
    #[serde(default)]
    match_mode: MatchMode,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SuggestControl {
    /// Current sharing session ID.
    pub(crate) session_id: String,
    /// Reference of the intended group, row or dialog from inspect_window.
    within_ref: String,
    /// Exact accessible role to consider, such as button or text_field.
    #[schemars(length(min = 1, max = 40))]
    role: String,
    /// What the user wants to do inside that group.
    #[schemars(length(min = 1, max = 240))]
    task: String,
    /// Optional exact visible label. Check unnamed, non-editable controls with local OCR.
    #[schemars(length(min = 1, max = 240))]
    visible_label: Option<String>,
    /// Explicitly request the optional Laya verification preview.
    #[serde(default)]
    verify_with_laya: bool,
}

fn valid_text(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && text.chars().count() <= max && !text.chars().any(char::is_control)
}

fn program(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(name))
        .find(|path| path.is_file())
}

fn model_dir(variable: &str) -> Option<PathBuf> {
    std::env::var_os(variable)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_dir())
}

fn ppocr_dir() -> Option<PathBuf> {
    model_dir("MAGIC_CONCH_PP_OCR_MODEL_DIR")
}

fn laya_dir() -> Option<PathBuf> {
    model_dir("MAGIC_CONCH_LAYA_MODEL_DIR")
}

pub(super) fn screen_text_available() -> bool {
    ppocr_dir().is_some() && python().is_some() || program("tesseract").is_some()
}

pub(super) fn laya_available() -> bool {
    laya_dir().is_some() && python().is_some()
}

fn python() -> Option<PathBuf> {
    match std::env::var_os("MAGIC_CONCH_PERCEPTION_PYTHON") {
        Some(path) => {
            let path = PathBuf::from(path);
            (path.is_absolute() && path.is_file()).then_some(path)
        }
        None => program("python3"),
    }
}

async fn run_command(mut cmd: Command, header: &[u8], payload: &[&[u8]]) -> Result<Vec<u8>> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("Could not start the local perception process.")?;
    let mut stdin = child.stdin.take().context("No perception input pipe.")?;
    let stdout = child.stdout.take().context("No perception output pipe.")?;
    tokio::time::timeout(Duration::from_secs(20), async {
        let write = async move {
            stdin.write_all(header).await?;
            for crop in payload {
                stdin.write_all(crop).await?;
            }
            stdin.shutdown().await
        };
        let read = async move {
            let mut output = Vec::new();
            stdout
                .take(MAX_WORKER_REPLY + 1)
                .read_to_end(&mut output)
                .await?;
            if output.len() as u64 > MAX_WORKER_REPLY {
                return Err(std::io::Error::other(
                    "The perception reply exceeded its size limit.",
                ));
            }
            Ok(output)
        };
        let ((), output) = tokio::try_join!(write, read).context("Local perception I/O failed.")?;
        ensure!(
            child.wait().await?.success(),
            "The local perception process failed. Check its installed dependencies and model files."
        );
        Ok(output)
    })
    .await
    .context("Local perception timed out.")?
}

async fn worker(mode: &str, directory: &Path, input: Value, payload: &[&[u8]]) -> Result<Vec<u8>> {
    let mut header = serde_json::to_vec(&input)?;
    header.push(b'\n');
    let mut cmd = Command::new(python().context("A local Python runtime is required.")?);
    cmd.args(["-I", "-c", WORKER, mode]).arg(directory);
    run_command(cmd, &header, payload).await
}

fn match_status(count: usize, partial: bool) -> &'static str {
    match count {
        2.. => "ambiguous",
        _ if partial => "partial",
        1 => "one_hint",
        _ => "no_match_observed",
    }
}

async fn locate(request: LocateText, png: Vec<u8>, size: (u32, u32)) -> Result<CallToolResult> {
    ensure!(
        valid_text(&request.label, 240),
        "Supply 1–240 printable characters for the text label."
    );
    ensure!(
        request.region.is_none() || request.candidate_regions.is_none(),
        "Supply either region or candidate_regions."
    );
    let region = request.region.unwrap_or(Region {
        x: 0,
        y: 0,
        width: size.0,
        height: size.1,
    });
    let direct = request.candidate_regions.is_some();
    let regions = request.candidate_regions.unwrap_or_else(|| vec![region]);
    let scans = ocr::scan(
        png,
        size,
        regions,
        &request.label,
        request.match_mode,
        direct,
    )
    .await?;
    let mut count = 0;
    let mut hints = Vec::new();
    for (index, scan) in scans.iter().enumerate() {
        for &(bounds, occurrences) in &scan.hits {
            count += occurrences;
            let mut hint = json!({"bounds":bounds, "occurrences":occurrences});
            if direct {
                hint["region_index"] = json!(index);
            }
            hints.push(hint);
        }
    }
    let first = &scans[0];
    let mixed = scans.iter().any(|scan| scan.source != first.source);
    let mut result = json!({
        "status": match_status(count, false), "coverage": "observed_text_only",
        "source": if mixed { "mixed" } else { first.source },
        "bounds_semantics": if mixed { "mixed" } else { first.bounds_semantics },
        "fallback_used": scans.iter().any(|scan| scan.fallback_reason.is_some()),
        "eligible_for_input": false, "pixel_size": size,
        "session_id": request.session_id, "matches": hints,
    });
    if direct {
        result["regions"] = json!(scans);
    } else {
        result["region"] = json!(region);
        result["fallback_reason"] = json!(first.fallback_reason);
    }
    Ok(CallToolResult::structured(result))
}

pub(crate) async fn fixture_text(
    request: LocateText,
    png: &[u8],
    size: (u32, u32),
) -> CallToolResult {
    if request.session_id != "fixture" {
        return tool_error("Fixture text lookup requires session_id fixture.");
    }
    locate(request, png.to_vec(), size)
        .await
        .unwrap_or_else(|error| tool_error(error.to_string()))
}

impl Controller {
    pub(super) async fn locate_live_text(
        &self,
        session: &Session,
        request: LocateText,
    ) -> Result<CallToolResult> {
        ensure!(
            screen_text_available(),
            "Install Tesseract with English language data or configure PP-OCR."
        );
        ensure!(
            valid_text(&request.label, 240),
            "Supply 1–240 printable characters for the text label."
        );
        let (info, png) = {
            let _slot = self
                .desktop_slot
                .try_acquire()
                .context("Another desktop operation is in progress.")?;
            session
                .frame(super::FramePurpose::VisualObservation)
                .await?
        };
        locate(request, png, info.pixel_size).await
    }
}

#[derive(Deserialize)]
struct LayaReply {
    suggestion: Option<usize>,
    status: LayaStatus,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum LayaStatus {
    Abstained,
    Corroborated,
    InsufficientLabelEvidence,
    OrderDependent,
}

// The model is a separate, opt-in cross-check. It cannot nominate an
// unnamed candidate, resolve duplicates or contradict a supplied visible label.
async fn preview(
    request: &SuggestControl,
    scope: &Value,
    candidates: &[Value],
) -> Result<(&'static str, Option<usize>, bool)> {
    let skip = |reason: &'static str| Ok((reason, None, false));
    if !request.verify_with_laya {
        return skip("preview_not_requested");
    }
    if candidates.is_empty() {
        return skip("no_candidates");
    }
    let mut seen = std::collections::HashSet::new();
    for candidate in candidates {
        let Some(name) = name(candidate) else {
            return skip("unlabelled_candidates");
        };
        let label = name.split_whitespace().collect::<Vec<_>>().join(" ");
        if !seen.insert(label.to_lowercase()) {
            return skip("ambiguous_labels");
        }
    }
    let Some(directory) = laya_dir().filter(|_| python().is_some()) else {
        return skip("not_configured");
    };
    let Ok(_slot) = PERCEPTION_SLOT.try_acquire() else {
        return skip("busy");
    };
    let input = json!({
        "task": request.task, "scope": scope, "candidates": candidates,
        "visible_label": request.visible_label,
    });
    let Ok(response) = worker("laya", &directory, input, &[]).await else {
        return Ok(("unavailable", None, true));
    };
    let reply: LayaReply = serde_json::from_slice(&response)?;
    ensure!(
        matches!(reply.status, LayaStatus::Corroborated) == reply.suggestion.is_some()
            && reply
                .suggestion
                .is_none_or(|id| (1..=candidates.len()).contains(&id)),
        "Inconsistent Laya reply."
    );
    let status = match reply.status {
        LayaStatus::Abstained => "abstained",
        LayaStatus::Corroborated => "corroborated",
        LayaStatus::InsufficientLabelEvidence => "insufficient_label_evidence",
        LayaStatus::OrderDependent => "order_dependent",
    };
    Ok((status, reply.suggestion, true))
}

fn scoped_candidates<'a>(
    inspection: &'a accessibility::Inspection,
    role: &str,
) -> Result<(Value, Vec<&'a accessibility::InspectedNode>)> {
    ensure!(
        inspection.partial_reason.is_none(),
        "The group could not be inspected completely. Inspect the window for current evidence."
    );
    let root = inspection
        .nodes
        .first()
        .context("The requested group is no longer visible.")?;
    ensure!(
        root.parent.is_none()
            && matches!(
                root.fields["role"].as_str(),
                Some("group" | "row" | "dialog")
            ),
        "Supply a reference to a visible group, row or dialog."
    );
    let candidates: Vec<_> = inspection
        .nodes
        .iter()
        .skip(1)
        .filter(|node| {
            node.fields["enabled"] == true
                && node.fields["role"] == role
                && node.fields["name"]
                    .as_str()
                    .is_none_or(|s| s.is_empty() || valid_text(s, 256))
        })
        .collect();
    ensure!(
        candidates.len() <= MAX_CANDIDATES,
        "Too many visible candidates. Inspect a narrower group."
    );
    Ok((
        json!({"role": root.fields["role"], "name": root.fields["name"]}),
        candidates,
    ))
}

fn candidate_evidence(nodes: &[&accessibility::InspectedNode]) -> Vec<Value> {
    nodes.iter().enumerate().map(|(index, node)| json!({
        "id": index + 1, "name": node.fields["name"], "role": node.fields["role"],
        "bounds": node.bounds, "enabled": true, "checked": node.fields["checked"],
        "selected": node.fields["selected"], "focused": node.fields["focused"], "expanded": node.fields["expanded"],
    })).collect()
}

fn can_scan_label(role: Option<&str>, editable: bool) -> bool {
    // Never read an editable value, even when its provider reports a button role.
    !editable
        && matches!(
            role,
            Some("button" | "check_box" | "radio_button" | "tab" | "menu_item" | "link")
        )
}

fn name(candidate: &Value) -> Option<&str> {
    candidate["name"]
        .as_str()
        .filter(|name| !name.trim().is_empty())
}

impl Controller {
    async fn inspect_suggestion_group(
        &self,
        sharing: &x11::Sharing,
        group: &accessibility::ElementRef,
    ) -> Result<accessibility::Inspection> {
        let _slot = self
            .desktop_slot
            .try_acquire()
            .context("Another desktop operation is in progress.")?;
        accessibility::inspect(sharing, None, Some(group), false, false)
            .await
            .map_err(anyhow::Error::msg)
    }

    async fn scan_labels(
        &self,
        session: &Session,
        sharing: &x11::Sharing,
        scope: &x11::AccessibilityScope,
        regions: Vec<Region>,
        label: &str,
    ) -> Result<Vec<ocr::Scan>> {
        let (info, png) = {
            let _slot = self
                .desktop_slot
                .try_acquire()
                .context("Another desktop operation is in progress.")?;
            sharing.recheck_accessibility_scope(scope, &regions).await?;
            let frame = session
                .frame(super::FramePurpose::VisualObservation)
                .await?;
            sharing.recheck_accessibility_scope(scope, &regions).await?;
            frame
        };
        ocr::scan(png, info.pixel_size, regions, label, MatchMode::Line, true).await
    }

    async fn match_control_labels(
        &self,
        session: &Session,
        sharing: &x11::Sharing,
        scope: &x11::AccessibilityScope,
        label: &str,
        nodes: &[&accessibility::InspectedNode],
    ) -> (Value, bool) {
        let mut matches = Vec::new();
        let mut unnamed = Vec::new();
        let mut partial = false;
        for (index, node) in nodes.iter().enumerate() {
            let id = index + 1;
            match name(&node.fields) {
                Some(name) if name.split_whitespace().eq(label.split_whitespace()) => {
                    matches
                        .push(json!({"candidate_id":id,"source":"accessibility","occurrences":1}));
                }
                Some(_) => (),
                None if can_scan_label(node.fields["role"].as_str(), node.editable) => {
                    unnamed.push((id, node.bounds));
                }
                None => partial = true,
            }
        }
        let mut count = matches.len();
        let attempted = !unnamed.is_empty() && screen_text_available();
        if attempted {
            let (ids, regions): (Vec<_>, Vec<_>) = unnamed.into_iter().unzip();
            match self
                .scan_labels(session, sharing, scope, regions, label)
                .await
            {
                Ok(scans) => {
                    for (id, scan) in ids.into_iter().zip(scans) {
                        for (bounds, occurrences) in scan.hits {
                            count += occurrences;
                            matches.push(json!({
                                "candidate_id":id, "source":scan.source,
                                "bounds":bounds, "occurrences":occurrences,
                            }));
                        }
                    }
                }
                Err(_) => partial = true,
            }
        } else if !unnamed.is_empty() {
            partial = true;
        }
        let status = match_status(count, partial);
        (
            json!({"label":label, "status":status, "matches":matches, "ocr_attempted":attempted}),
            attempted,
        )
    }

    pub(super) async fn suggest_control(
        &self,
        session: &Session,
        request: SuggestControl,
    ) -> Result<CallToolResult> {
        ensure!(
            valid_text(&request.task, 240),
            "Supply 1–240 printable characters describing the task."
        );
        ensure!(
            request
                .visible_label
                .as_ref()
                .is_none_or(|label| valid_text(label, 240)),
            "Supply 1–240 printable characters for the visible label."
        );
        ensure!(
            !request.role.is_empty()
                && request.role.len() <= 40
                && request
                    .role
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c == b'_'),
            "Supply an exact accessible role."
        );
        ensure!(
            crate::input::valid_reference(&request.within_ref),
            "Supply a valid within_ref from inspect_window."
        );
        let Session::X11(sharing) = session else {
            bail!("Control suggestions require verified focused-window accessibility.");
        };
        let group = self
            .reference(&request.session_id, &request.within_ref)
            .map_err(|_| {
                anyhow::anyhow!("The group reference expired. Inspect the focused window again.")
            })?;
        let native_scope = if request.visible_label.is_some() {
            Some(sharing.accessibility_scope().await?)
        } else {
            None
        };
        let before = self.inspect_suggestion_group(sharing, &group).await?;
        let (scope, candidates) = scoped_candidates(&before, &request.role)?;
        let evidence = candidate_evidence(&candidates);
        let (labels, used_ocr) = match (request.visible_label.as_deref(), native_scope) {
            (Some(label), Some(native)) => {
                self.match_control_labels(session, sharing, &native, label, &candidates)
                    .await
            }
            _ => (Value::Null, false),
        };
        let (model_status, suggestion, used_model) = preview(&request, &scope, &evidence).await?;
        if used_ocr || used_model {
            let after = self.inspect_suggestion_group(sharing, &group).await?;
            let (scope_after, latest) = scoped_candidates(&after, &request.role)?;
            ensure!(
                scope == scope_after
                    && evidence == candidate_evidence(&latest)
                    && candidates.iter().zip(&latest).all(|(a, b)| {
                        a.editable == b.editable && a.identity.same_element(&b.identity)
                    }),
                "Visible controls changed during observation. Inspect the focused window again."
            );
        }
        Ok(CallToolResult::structured(json!({
            "status": "ok", "source": "accessibility", "session_id": request.session_id,
            "scope": scope, "candidates": evidence, "suggested_candidate_id": suggestion,
            "model_status": model_status, "label_evidence": labels, "eligible_for_input": false,
            "next_action": "Confirm the intended control and use fresh evidence from inspect_window for any input.",
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_role_cannot_make_editable_or_unknown_content_eligible_for_ocr() {
        for role in ["button", "link", "tab", "menu_item", "radio_button"] {
            assert!(can_scan_label(Some(role), false));
            assert!(!can_scan_label(Some(role), true));
        }
        for role in [None, Some("text_field"), Some("group"), Some("custom")] {
            assert!(!can_scan_label(role, false));
        }
    }

    #[test]
    fn incomplete_search_can_disprove_but_never_establish_uniqueness() {
        assert_eq!(match_status(1, false), "one_hint");
        assert_eq!(match_status(1, true), "partial");
        assert_eq!(match_status(0, true), "partial");
        assert_eq!(match_status(2, true), "ambiguous");
    }
}
