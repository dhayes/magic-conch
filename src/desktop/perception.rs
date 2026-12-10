use std::{
    io::Cursor,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context as _, Result, bail, ensure};
use image::{GenericImageView as _, ImageFormat};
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
const MAX_PIXELS: u64 = 10_000_000;
const MAX_MATCHES: usize = 64;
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

async fn run_command(mut cmd: Command, header: &[u8], payload: &[u8]) -> Result<Vec<u8>> {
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
            stdin.write_all(payload).await?;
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

async fn worker(mode: &str, directory: &Path, input: Value, payload: &[u8]) -> Result<Vec<u8>> {
    let mut header = serde_json::to_vec(&input)?;
    header.push(b'\n');
    let mut cmd = Command::new(python().context("A local Python runtime is required.")?);
    cmd.args(["-I", "-c", WORKER, mode]).arg(directory);
    run_command(cmd, &header, payload).await
}

fn checked_regions(request: &LocateText, size: (u32, u32)) -> Result<Vec<Region>> {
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
    let regions = request
        .candidate_regions
        .clone()
        .unwrap_or_else(|| vec![region]);
    ensure!(
        (1..=8).contains(&regions.len()),
        "Supply 1–8 candidate regions."
    );
    let mut total = 0;
    for region in &regions {
        region.validate(size, (region.x, region.y)).map_err(|_| {
            anyhow::anyhow!("Each text region must be nonempty and inside the captured display.")
        })?;
        let area = u64::from(region.width) * u64::from(region.height);
        ensure!(
            request.candidate_regions.is_none() || area <= 1_048_576,
            "Each candidate region accepts at most one megapixel."
        );
        total += area;
    }
    ensure!(
        total <= MAX_PIXELS,
        "Text search accepts at most 10 megapixels. Supply a smaller region."
    );
    Ok(regions)
}

fn crop_scan_images(png: &[u8], size: (u32, u32), regions: &[Region]) -> Result<Vec<Vec<u8>>> {
    let image = image::load_from_memory_with_format(png, ImageFormat::Png)?;
    ensure!(
        image.dimensions() == size,
        "The captured display dimensions changed."
    );
    regions
        .iter()
        .map(|&region| crop_png(&image, region))
        .collect()
}

fn crop_png(image: &image::DynamicImage, region: Region) -> Result<Vec<u8>> {
    // Both recognizers receive only the requested crop, composited onto white.
    let rgba = image.view(region.x, region.y, region.width, region.height);
    let pixels = image::RgbImage::from_fn(region.width, region.height, |x, y| {
        let [r, g, b, a] = rgba.get_pixel(x, y).0;
        let blend =
            |v| ((u32::from(v) * u32::from(a) + 255 * u32::from(255 - a) + 127) / 255) as u8;
        image::Rgb([blend(r), blend(g), blend(b)])
    });
    let mut output = Cursor::new(Vec::new());
    pixels.write_to(&mut output, ImageFormat::Png)?;
    Ok(output.into_inner())
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum OcrReply {
    Ok { matches: Vec<([u32; 4], usize)> },
    Limit,
}

fn recognized_spans(
    tsv: &str,
    query: &str,
    mode: MatchMode,
    size: (u32, u32),
) -> Vec<([u32; 4], usize)> {
    let mut lines: std::collections::BTreeMap<[u32; 4], Vec<_>> = Default::default();
    for row in tsv.lines().skip(1) {
        let fields: Vec<_> = row.splitn(12, '\t').collect();
        let ["5", page, block, paragraph, line, _, x, y, w, h, _, word] = fields.as_slice() else {
            continue;
        };
        let parsed = [page, block, paragraph, line, x, y, w, h].map(|s| s.parse::<u32>());
        let [
            Ok(page),
            Ok(block),
            Ok(paragraph),
            Ok(line),
            Ok(x),
            Ok(y),
            Ok(width),
            Ok(height),
        ] = parsed
        else {
            continue;
        };
        let bounds = Region {
            x,
            y,
            width,
            height,
        };
        if !word.trim().is_empty() && bounds.validate(size, (x, y)).is_ok() {
            lines
                .entry([page, block, paragraph, line])
                .or_default()
                .push((word.trim(), bounds));
        }
    }
    let words: Vec<_> = query.split_whitespace().collect();
    let mut matches = Vec::new();
    for line in lines.into_values() {
        if matches!(mode, MatchMode::Line) && line.len() != words.len() {
            continue;
        }
        for span in line.windows(words.len()) {
            if span.iter().map(|(word, _)| *word).eq(words.iter().copied()) {
                let mut bounds = [u32::MAX, u32::MAX, 0, 0];
                for (_, word) in span {
                    bounds[0] = bounds[0].min(word.x);
                    bounds[1] = bounds[1].min(word.y);
                    bounds[2] = bounds[2].max(word.x + word.width);
                    bounds[3] = bounds[3].max(word.y + word.height);
                }
                matches.push((bounds, 1));
            }
        }
    }
    matches
}

async fn tesseract(
    png: &[u8],
    query: &str,
    mode: MatchMode,
    size: (u32, u32),
) -> Result<Vec<([u32; 4], usize)>> {
    let mut cmd = Command::new(
        program("tesseract")
            .context("Install Tesseract with English language data or configure PP-OCR.")?,
    );
    cmd.args(["stdin", "stdout", "-l", "eng", "--psm", "11", "tsv"])
        .env("OMP_THREAD_LIMIT", "1");
    let result = run_command(cmd, b"", png).await?;
    Ok(recognized_spans(
        std::str::from_utf8(&result)?,
        query,
        mode,
        size,
    ))
}

struct Scan {
    source: &'static str,
    bounds_semantics: &'static str,
    fallback_reason: Option<&'static str>,
    matches: Vec<([u32; 4], usize)>,
}

async fn scan_region(request: &LocateText, crop: &[u8], region: Region) -> Result<Scan> {
    let mut fallback_reason = None;
    let mut source = "tesseract";
    let mut bounds_semantics = "recognized_word_span";
    let model = ppocr_dir().filter(|_| python().is_some());
    let matches = if let Some(directory) = model {
        let response = worker(
            "ocr",
            &directory,
            json!({"label": request.label, "match_mode": request.match_mode, "direct": request.candidate_regions.is_some()}),
            crop,
        )
        .await
        .and_then(|response| Ok(serde_json::from_slice::<OcrReply>(&response)?));
        match response {
            Ok(OcrReply::Limit) => {
                bail!("The region exceeded the PP-OCR work budget. Supply a smaller region.")
            }
            Ok(OcrReply::Ok { matches })
                if !matches.is_empty() || program("tesseract").is_none() =>
            {
                source = "ppocr";
                bounds_semantics = "whole_text_region";
                matches
            }
            Err(error) if program("tesseract").is_none() => return Err(error),
            response => {
                fallback_reason = Some(if response.is_ok() {
                    "ppocr_no_match"
                } else {
                    "ppocr_unavailable"
                });
                tesseract(
                    crop,
                    &request.label,
                    request.match_mode,
                    (region.width, region.height),
                )
                .await?
            }
        }
    } else {
        tesseract(
            crop,
            &request.label,
            request.match_mode,
            (region.width, region.height),
        )
        .await?
    };
    Ok(Scan {
        source,
        bounds_semantics,
        fallback_reason,
        matches,
    })
}

async fn locate(request: LocateText, png: Vec<u8>, size: (u32, u32)) -> Result<CallToolResult> {
    ensure!(
        valid_text(&request.label, 240),
        "Supply 1–240 printable characters for the text label."
    );
    let regions = checked_regions(&request, size)?;
    let _slot = PERCEPTION_SLOT
        .try_acquire()
        .context("Another local perception request is in progress.")?;
    let (regions, crops) = tokio::task::spawn_blocking(move || {
        crop_scan_images(&png, size, &regions).map(|crops| (regions, crops))
    })
    .await??;
    let scans = tokio::time::timeout(Duration::from_secs(25), async {
        let mut scans = Vec::new();
        for (&region, crop) in regions.iter().zip(&crops) {
            scans.push(scan_region(&request, crop, region).await?);
        }
        Ok::<_, anyhow::Error>(scans)
    })
    .await
    .context("The text search timed out.")??;
    let mut count = 0usize;
    let mut hints = Vec::new();
    for (index, (region, scan)) in regions.iter().zip(&scans).enumerate() {
        ensure!(
            hints.len() + scan.matches.len() <= MAX_MATCHES,
            "Too many text matches. Supply a smaller region."
        );
        for &([l, t, r, b], occurrences) in &scan.matches {
            ensure!(
                l < r
                    && t < b
                    && r <= region.width
                    && b <= region.height
                    && (1..=MAX_MATCHES).contains(&occurrences),
                "Invalid text bounds in the recognizer reply."
            );
            count += occurrences;
            let mut hint = json!({"bounds": Region { x: region.x + l, y: region.y + t, width: r - l, height: b - t }, "occurrences": occurrences});
            if request.candidate_regions.is_some() {
                hint["region_index"] = json!(index);
            }
            hints.push(hint);
        }
    }
    let first = &scans[0];
    let source = if scans.iter().all(|scan| scan.source == first.source) {
        first.source
    } else {
        "mixed"
    };
    let semantics = if scans
        .iter()
        .all(|scan| scan.bounds_semantics == first.bounds_semantics)
    {
        first.bounds_semantics
    } else {
        "mixed"
    };
    let mut result = json!({
        "status": match count { 0 => "no_match_observed", 1 => "one_hint", _ => "ambiguous" },
        "source": source, "coverage": "observed_text_only", "fallback_used": scans.iter().any(|scan| scan.fallback_reason.is_some()),
        "bounds_semantics": semantics, "eligible_for_input": false,
        "pixel_size": size, "session_id": request.session_id, "matches": hints,
    });
    if request.candidate_regions.is_none() {
        result["region"] = json!(regions[0]);
        result["fallback_reason"] = json!(first.fallback_reason);
    } else {
        result["regions"] = json!(regions.iter().zip(&scans).map(|(region, scan)| json!({"bounds":region,
            "source":scan.source, "bounds_semantics": scan.bounds_semantics, "fallback_reason":scan.fallback_reason})).collect::<Vec<_>>());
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

impl LayaStatus {
    fn label(&self) -> &'static str {
        match self {
            Self::Abstained => "abstained",
            Self::Corroborated => "corroborated",
            Self::InsufficientLabelEvidence => "insufficient_label_evidence",
            Self::OrderDependent => "order_dependent",
        }
    }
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

    async fn match_control_labels(
        &self,
        session: &Session,
        scoped: (&x11::Sharing, &x11::AccessibilityScope),
        request: &SuggestControl,
        label: &str,
        evidence: &[Value],
    ) -> Result<(Value, bool)> {
        let mut matches = Vec::new();
        let mut indices = Vec::new();
        let mut regions = Vec::new();
        let mut incomplete = false;
        for candidate in evidence {
            let id = candidate["id"].clone();
            match name(candidate) {
                Some(name) if name.split_whitespace().eq(label.split_whitespace()) => {
                    matches
                        .push(json!({"candidate_id":id,"source":"accessibility","occurrences":1}));
                }
                Some(_) => (),
                // Do not feed editable values or arbitrary group contents to OCR.
                None if matches!(
                    request.role.as_str(),
                    "button" | "check_box" | "radio_button" | "tab" | "menu_item" | "link"
                ) =>
                {
                    match serde_json::from_value::<Region>(candidate["bounds"].clone()) {
                        Ok(bounds) => {
                            indices.push(id);
                            regions.push(bounds);
                        }
                        Err(_) => incomplete = true,
                    }
                }
                None => incomplete = true,
            }
        }
        let attempted = !regions.is_empty() && screen_text_available();
        if attempted {
            let scan = async {
                let (sharing, native_scope) = scoped;
                let (info, png) = {
                    let _slot = self
                        .desktop_slot
                        .try_acquire()
                        .context("Another desktop operation is in progress.")?;
                    sharing
                        .recheck_accessibility_scope(native_scope, &regions)
                        .await?;
                    let frame = session
                        .frame(super::FramePurpose::VisualObservation)
                        .await?;
                    sharing
                        .recheck_accessibility_scope(native_scope, &regions)
                        .await?;
                    frame
                };
                locate(
                    LocateText {
                        session_id: request.session_id.clone(),
                        label: label.to_owned(),
                        region: None,
                        candidate_regions: Some(regions),
                        match_mode: MatchMode::Line,
                    },
                    png,
                    info.pixel_size,
                )
                .await
            }
            .await;
            if let Some(data) = scan.ok().and_then(|reply| reply.structured_content) {
                let hints = data["matches"]
                    .as_array()
                    .context("Missing OCR label matches.")?;
                for hint in hints {
                    let index = hint["region_index"]
                        .as_u64()
                        .context("Missing OCR region index.")?
                        as usize;
                    let id = indices.get(index).context("Invalid OCR region index.")?;
                    matches.push(
                        json!({"candidate_id":id,"source":data["regions"][index]["source"],
                        "bounds":hint["bounds"], "occurrences":hint["occurrences"]}),
                    );
                }
            } else {
                incomplete = true;
            }
        } else if !indices.is_empty() {
            incomplete = true;
        }
        let occurrences = matches
            .iter()
            .filter_map(|item| item["occurrences"].as_u64())
            .sum::<u64>();
        let status = if occurrences > 1 {
            "ambiguous"
        } else if incomplete {
            "partial"
        } else if occurrences == 1 {
            "one_hint"
        } else {
            "no_match_observed"
        };
        Ok((
            json!({"label":label,"status":status,"matches":matches,"ocr_attempted":attempted}),
            attempted,
        ))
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
        let duplicate = evidence.iter().enumerate().any(|(i, node)| {
            evidence[i + 1..].iter().any(|other| {
                name(node)
                    .zip(name(other))
                    .is_some_and(|(a, b)| a.to_lowercase() == b.to_lowercase())
            })
        });
        let mut model_status = if !request.verify_with_laya {
            "preview_not_requested"
        } else if duplicate {
            "ambiguous_labels"
        } else if evidence.iter().any(|candidate| name(candidate).is_none()) {
            "unlabelled_candidates"
        } else {
            "no_candidates"
        };
        let (labels, mut recheck) = if let Some((label, native_scope)) =
            request.visible_label.as_deref().zip(native_scope.as_ref())
        {
            let (labels, attempted) = self
                .match_control_labels(session, (sharing, native_scope), &request, label, &evidence)
                .await?;
            (Some(labels), attempted)
        } else {
            (None, false)
        };
        let mut suggestion = None;
        if request.verify_with_laya
            && !evidence.is_empty()
            && !duplicate
            && evidence.iter().all(|candidate| name(candidate).is_some())
        {
            model_status = "not_configured";
            if let Some(directory) = laya_dir().filter(|_| python().is_some()) {
                model_status = "busy";
                if let Ok(_slot) = PERCEPTION_SLOT.try_acquire() {
                    model_status = "unavailable";
                    recheck = true;
                    let response = worker(
                        "laya",
                        &directory,
                        json!({"task": request.task, "scope": scope, "candidates": evidence}),
                        b"",
                    )
                    .await;
                    if let Ok(response) = response {
                        let reply: LayaReply = serde_json::from_slice(&response)?;
                        ensure!(
                            matches!(reply.status, LayaStatus::Corroborated)
                                == reply.suggestion.is_some(),
                            "Inconsistent Laya reply."
                        );
                        if let Some(id) = reply.suggestion {
                            ensure!(
                                (1..=evidence.len()).contains(&id),
                                "Laya returned an invalid candidate ID."
                            );
                            suggestion = Some(id);
                        }
                        model_status = reply.status.label();
                    }
                }
            }
        }
        if recheck {
            let after = self.inspect_suggestion_group(sharing, &group).await?;
            let (scope_after, latest) = scoped_candidates(&after, &request.role)?;
            ensure!(
                scope == scope_after
                    && evidence == candidate_evidence(&latest)
                    && candidates
                        .iter()
                        .zip(&latest)
                        .all(|(a, b)| a.identity.same_element(&b.identity)),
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
