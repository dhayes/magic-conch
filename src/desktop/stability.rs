//! Compare native screenshot pixels between captures.
use std::{io::Cursor, sync::OnceLock};

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{DynamicImage, GenericImageView, ImageFormat, RgbImage, RgbaImage};
use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::json;

use crate::{
    input::{FrameTarget, PointerContext},
    verification::Region as Rect,
};

fn decode(png: &[u8], size: (u32, u32)) -> Result<DynamicImage> {
    let frame = image::load_from_memory_with_format(png, ImageFormat::Png)
        .context("Could not decode the verification screenshot")?;
    ensure!(frame.dimensions() == size, "Screenshot dimensions changed");
    Ok(frame)
}

fn crop(frame: &DynamicImage, rect: Rect) -> RgbaImage {
    frame
        .crop_imm(rect.x, rect.y, rect.width, rect.height)
        .into_rgba8()
}

pub(super) struct Changed {
    rect: Rect,
    png: Vec<u8>,
}

impl Changed {
    pub(super) fn result(self, session_id: &str, frame_id: &str) -> CallToolResult {
        let mut result = CallToolResult::structured(json!({
            "status": "target_area_changed",
            "session_id": session_id,
            "frame_id": frame_id,
            "executed": false,
            "crop": self.rect,
            "message": "The target area changed. Inspect this fresh crop or request a screenshot before choosing an action."
        }));
        result
            .content
            .push(ContentBlock::image(STANDARD.encode(self.png), "image/png"));
        result
    }
}

pub(super) enum ScreenChange {
    Stable,
    BroadContext,
    Target(Changed),
}

pub(super) fn compare_context(
    before: &[u8],
    after: &[u8],
    size: (u32, u32),
    point: (u32, u32),
    region: Option<Rect>,
) -> Result<ScreenChange> {
    let rect = preview_rect(size, point, region)?;
    let original = decode(before, size)?;
    if before == after {
        return Ok(ScreenChange::Stable);
    }
    let fresh = decode(after, size)?;
    if original.color() == fresh.color() && original.as_bytes() == fresh.as_bytes() {
        return Ok(ScreenChange::Stable);
    }
    let fresh_crop = crop(&fresh, rect);
    if crop(&original, rect) != fresh_crop {
        let mut png = Cursor::new(Vec::new());
        fresh_crop.write_to(&mut png, ImageFormat::Png)?;
        return Ok(ScreenChange::Target(Changed {
            rect,
            png: png.into_inner(),
        }));
    }
    if broad_context_changed(&original.into_rgb8(), &fresh.into_rgb8()) {
        Ok(ScreenChange::BroadContext)
    } else {
        Ok(ScreenChange::Stable)
    }
}

fn broad_context_changed(before: &RgbImage, after: &RgbImage) -> bool {
    const TILE_EDGE: usize = 64;
    const CHANNEL_DELTA: u8 = 24;

    let width = before.width() as usize;
    let height = before.height() as usize;
    let mid_x = width / 2;
    let mid_y = height / 2;
    let quadrants = [
        (0, 0, mid_x, mid_y),
        (mid_x, 0, width, mid_y),
        (0, mid_y, mid_x, height),
        (mid_x, mid_y, width, height),
    ];
    let mut changed_pixels = 0;
    let mut active_area = 0;
    let mut active_in_quadrant = [0; 4];

    // The verification rectangle already matched exactly. Any significant RGB
    // differences here are outside it, with coverage measured against the whole display.
    for top in (0..height).step_by(TILE_EDGE) {
        let bottom = (top + TILE_EDGE).min(height);
        for left in (0..width).step_by(TILE_EDGE) {
            let right = (left + TILE_EDGE).min(width);
            let mut changed = 0;
            for y in top..bottom {
                let range = (y * width + left) * 3..(y * width + right) * 3;
                let old = &before.as_raw()[range.clone()];
                let new = &after.as_raw()[range];
                if old == new {
                    continue;
                }
                changed += old
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .zip(new.as_chunks::<3>().0)
                    .filter(|(old, new)| {
                        old[0].abs_diff(new[0]) >= CHANNEL_DELTA
                            || old[1].abs_diff(new[1]) >= CHANNEL_DELTA
                            || old[2].abs_diff(new[2]) >= CHANNEL_DELTA
                    })
                    .count();
            }
            changed_pixels += changed;
            let tile_area = (right - left) * (bottom - top);
            if !covers_percent(changed, tile_area, 10) {
                continue;
            }
            active_area += tile_area;
            for (&(x0, y0, x1, y1), area) in quadrants.iter().zip(&mut active_in_quadrant) {
                let overlap_width = right.min(x1).saturating_sub(left.max(x0));
                let overlap_height = bottom.min(y1).saturating_sub(top.max(y0));
                *area += overlap_width * overlap_height;
            }
        }
    }

    let screen_area = width * height;
    covers_percent(active_area, screen_area, 25)
        && covers_percent(changed_pixels, screen_area, 3)
        && quadrants
            .into_iter()
            .zip(active_in_quadrant)
            .filter(|&((x0, y0, x1, y1), active)| covers_percent(active, (x1 - x0) * (y1 - y0), 8))
            .count()
            >= 3
}

fn covers_percent(part: usize, total: usize, percent: u8) -> bool {
    total != 0 && part as u128 * 100 >= total as u128 * u128::from(percent)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TargetComparison {
    Match,
    Changed,
    PossibleBlinkingCaret,
}

// A single pointer action may compare its original frame before movement,
// again before activation, or on a blinking-caret retry. Keep the decoded
// original only for the lifetime of that action.
pub(super) struct PointerBaseline {
    frame: FrameTarget,
    targets: PointerContext,
    decoded: OnceLock<DynamicImage>,
}

impl PointerBaseline {
    pub(super) fn new(frame: FrameTarget, targets: PointerContext) -> Self {
        Self {
            frame,
            targets,
            decoded: OnceLock::new(),
        }
    }

    pub(super) fn frame(&self) -> &FrameTarget {
        &self.frame
    }

    pub(super) fn targets(&self) -> PointerContext {
        self.targets
    }
}

pub(super) fn compare_targets(
    baseline: &PointerBaseline,
    after: &[u8],
) -> Result<TargetComparison> {
    let size = baseline.frame.pixels;
    let targets = baseline.targets;
    let start = verification_rects(size, targets.start.0, targets.start.1, POINTER_MIN_RADIUS)?;
    let end = targets
        .end
        .map(|(point, region)| verification_rects(size, point, region, POINTER_MIN_RADIUS))
        .transpose()?;
    let before = baseline.frame.png.as_ref();
    let original = match baseline.decoded.get() {
        Some(original) => original,
        None => {
            let decoded = decode(before, size)?;
            baseline.decoded.get_or_init(|| decoded)
        }
    };
    if before == after {
        return Ok(TargetComparison::Match);
    }
    let fresh = decode(after, size)?;
    let mut differences = None;
    for rect in std::iter::once(start)
        .chain(end)
        .flat_map(|(baseline, extra)| std::iter::once(baseline).chain(extra))
    {
        let old = crop(original, rect);
        let new = crop(&fresh, rect);
        if old == new {
            continue;
        }
        let Some((end, _)) = targets.end else {
            return Ok(TargetComparison::Changed);
        };
        // A text editor may blink a caret elsewhere in the context around a
        // drag. Only retry a comparison for one narrow vertical difference.
        for (x, y, _) in old
            .enumerate_pixels()
            .filter(|(x, y, p)| new.get_pixel(*x, *y) != *p)
        {
            let (x, y) = (rect.x + x, rect.y + y);
            let (left, top, right, bottom) = differences.get_or_insert((x, y, x, y));
            *left = (*left).min(x);
            *right = (*right).max(x);
            *top = (*top).min(y);
            *bottom = (*bottom).max(y);
            if *right - *left >= 2
                || *bottom - *top >= 48
                || [targets.start.0, end]
                    .iter()
                    .any(|&(px, py)| x.abs_diff(px) <= 8 && y.abs_diff(py) <= 8)
            {
                return Ok(TargetComparison::Changed);
            }
        }
    }
    Ok(match differences {
        None => TargetComparison::Match,
        Some((_, top, _, bottom)) if bottom - top >= 7 => TargetComparison::PossibleBlinkingCaret,
        Some(_) => TargetComparison::Changed,
    })
}

const DEFAULT_RADIUS: (u32, u32) = (160, 120);
// Keep the pixels immediately surrounding the destination even if a caller
// supplies a single pixel or places the click on the edge of its rectangle.
const POINTER_MIN_RADIUS: (u32, u32) = (12, 12);

fn verification_rects(
    size: (u32, u32),
    point: (u32, u32),
    region: Option<Rect>,
    explicit_radius: (u32, u32),
) -> Result<(Rect, Option<Rect>)> {
    ensure!(
        point.0 < size.0 && point.1 < size.1,
        "Preview point outside the screenshot"
    );
    let Some(extra) = region else {
        return Ok((Rect::around(size, point, DEFAULT_RADIUS), None));
    };
    let extra = extra.validate(size, point).map_err(anyhow::Error::msg)?;
    Ok((Rect::around(size, point, explicit_radius), Some(extra)))
}

fn preview_rect(size: (u32, u32), point: (u32, u32), region: Option<Rect>) -> Result<Rect> {
    let (baseline, extra) = verification_rects(size, point, region, DEFAULT_RADIUS)?;
    let Some(extra) = extra else {
        return Ok(baseline);
    };
    let x = baseline.x.min(extra.x);
    let y = baseline.y.min(extra.y);
    Ok(Rect {
        x,
        y,
        width: (baseline.x + baseline.width).max(extra.x + extra.width) - x,
        height: (baseline.y + baseline.height).max(extra.y + extra.height) - y,
    })
}

#[cfg(test)]
#[test]
fn tiny_custom_region_keeps_a_clipped_pointer_neighborhood_and_full_preview_context() {
    let region = Rect {
        x: 10,
        y: 10,
        width: 1,
        height: 1,
    };
    assert_eq!(
        preview_rect((400, 300), (10, 10), Some(region)).unwrap(),
        Rect::around((400, 300), (10, 10), DEFAULT_RADIUS),
    );
    assert_eq!(
        verification_rects((400, 300), (10, 10), Some(region), POINTER_MIN_RADIUS).unwrap(),
        (
            Rect {
                x: 0,
                y: 0,
                width: 23,
                height: 23
            },
            Some(region)
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, imageops};

    fn compare(
        before: &[u8],
        after: &[u8],
        size: (u32, u32),
        point: (u32, u32),
        region: Option<Rect>,
    ) -> Result<Option<Changed>> {
        match compare_context(before, after, size, point, region)? {
            ScreenChange::Target(change) => Ok(Some(change)),
            ScreenChange::Stable => Ok(None),
            ScreenChange::BroadContext => panic!("Expected a stable context"),
        }
    }

    fn encode(image: &RgbImage) -> Vec<u8> {
        let mut png = Cursor::new(Vec::new());
        image.write_to(&mut png, ImageFormat::Png).unwrap();
        png.into_inner()
    }

    #[test]
    fn writer_print_tolerates_changes_in_another_pane_but_checks_the_toolbar() {
        // Keep the native Writer toolbar and its annotated printer from the Ubuntu
        // fixture. The pane on the left changes between the simulated captures.
        let desktop = image::open(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/fixtures/screenshots/ubuntu-gnome.png"
        ))
        .unwrap();
        let before = desktop.crop_imm(700, 64, 1024, 168).into_rgb8();
        let point = (1259 - 700, 116 - 64);
        let source = encode(&before);
        let verify = |after: &RgbImage| {
            compare(&source, &encode(after), before.dimensions(), point, None).unwrap()
        };
        let mut animated = before.clone();
        imageops::replace(
            &mut animated,
            &RgbImage::from_pixel(220, 160, Rgb([100, 10, 210])),
            0,
            0,
        );
        assert!(verify(&animated).is_none());

        let mut moved = animated.clone();
        let toolbar = imageops::crop_imm(&before, 340, 23, 600, 57).to_image();
        imageops::replace(&mut moved, &toolbar, 348, 23);
        assert!(verify(&moved).is_some());

        let mut covered = animated.clone();
        imageops::replace(
            &mut covered,
            &RgbImage::from_pixel(150, 70, Rgb([251, 251, 251])),
            512,
            42,
        );
        let changed = verify(&covered).unwrap();
        let rect = changed.rect;
        let result = serde_json::to_value(changed.result("session", "fresh")).unwrap();
        let metadata = &result["structuredContent"];
        assert_eq!(metadata["status"], "target_area_changed");
        assert_eq!(metadata["frame_id"], "fresh");
        assert_eq!(metadata["executed"], false);
        assert!(metadata.get("resolution").is_none());
        let fresh_png = STANDARD
            .decode(result["content"][1]["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(
            image::load_from_memory(&fresh_png).unwrap().to_rgb8(),
            imageops::crop_imm(&covered, rect.x, rect.y, rect.width, rect.height).to_image()
        );

        let mut disabled = animated;
        for y in 102 - 64..=130 - 64 {
            for x in 1247 - 700..=1271 - 700 {
                let pixel = disabled.get_pixel_mut(x, y);
                pixel.0 = pixel.0.map(|channel| channel / 2 + 120);
            }
        }
        assert!(verify(&disabled).is_some());
    }

    #[test]
    fn swapping_row_labels_invalidates_an_identical_distant_icon() {
        let mut before = RgbImage::from_pixel(1000, 160, Rgb([255, 255, 255]));
        for (y, color) in [(40, [0, 0, 130]), (100, [100, 0, 0])] {
            imageops::replace(
                &mut before,
                &RgbImage::from_pixel(125, 18, Rgb(color)),
                16,
                y,
            );
            imageops::replace(
                &mut before,
                &RgbImage::from_pixel(14, 14, Rgb([20; 3])),
                942,
                y,
            );
        }
        let mut after = before.clone();
        let second = imageops::crop_imm(&before, 16, 100, 125, 18).to_image();
        let first = imageops::crop_imm(&before, 16, 40, 125, 18).to_image();
        imageops::replace(&mut after, &second, 16, 40);
        imageops::replace(&mut after, &first, 16, 100);
        assert_eq!(before.get_pixel(949, 47), after.get_pixel(949, 47));
        let changed = compare(
            &encode(&before),
            &encode(&after),
            before.dimensions(),
            (949, 47),
            Some(Rect {
                x: 0,
                y: 0,
                width: 1000,
                height: 160,
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(changed.rect.width, 1000);
    }

    #[test]
    fn verification_includes_labels_above_the_control_and_accepts_explicit_item_context() {
        let before = RgbImage::from_pixel(800, 400, Rgb([255, 255, 255]));
        let source = encode(&before);
        let point = (600, 250);
        let mut above = before.clone();
        above.put_pixel(600, 150, Rgb([0, 0, 0]));
        assert!(
            compare(&source, &encode(&above), before.dimensions(), point, None)
                .unwrap()
                .is_some()
        );
        let mut distant = before.clone();
        distant.put_pixel(50, 150, Rgb([0, 0, 0]));
        let context = Rect {
            x: 0,
            y: 100,
            width: 800,
            height: 200,
        };
        assert!(
            compare(
                &source,
                &encode(&distant),
                before.dimensions(),
                point,
                Some(context)
            )
            .unwrap()
            .is_some()
        );
        assert!(
            compare(
                &source,
                &source,
                before.dimensions(),
                point,
                Some(Rect {
                    x: 0,
                    y: 0,
                    width: 10,
                    height: 10
                })
            )
            .is_err()
        );
    }

    #[test]
    fn broad_change_requires_enough_significant_pixels_in_active_tiles() {
        let before = RgbImage::from_pixel(256, 256, Rgb([32; 3]));
        let change_tiles = |tiles: &[(u32, u32)], pixels, delta: u8| {
            let mut after = before.clone();
            for &(left, top) in tiles {
                for i in 0..pixels {
                    after.put_pixel(left + i % 64, top + i / 64, Rgb([32, 32 + delta, 32]));
                }
            }
            after
        };
        let four_tiles = [(0, 0), (128, 0), (0, 128), (128, 128)];
        let all_tiles: Vec<_> = (0..256)
            .step_by(64)
            .flat_map(|y| (0..256).step_by(64).map(move |x| (x, y)))
            .collect();
        for after in [
            change_tiles(&four_tiles, 492, 23), // Below the per-channel delta.
            change_tiles(&all_tiles, 409, 24),  // Below 10% in each tile.
            change_tiles(&four_tiles, 491, 24), // Below 3% of all pixels.
        ] {
            assert!(!broad_context_changed(&before, &after));
        }
        assert!(broad_context_changed(
            &before,
            &change_tiles(&four_tiles, 492, 24)
        ));
    }

    #[test]
    fn active_tiles_count_by_overlap_at_quadrant_boundaries() {
        let before = RgbImage::new(193, 193);
        let change_tiles = |tiles: &[(i64, i64)]| {
            let mut after = before.clone();
            let tile = RgbImage::from_pixel(64, 64, Rgb([255; 3]));
            for &(x, y) in tiles {
                imageops::replace(&mut after, &tile, x, y);
            }
            after
        };
        assert!(broad_context_changed(
            &before,
            &change_tiles(&[(0, 0), (0, 64), (64, 64)])
        ));
        assert!(!broad_context_changed(
            &before,
            &change_tiles(&[(0, 0), (0, 64), (0, 128)])
        ));
    }

    #[test]
    fn clipped_edge_tiles_use_their_actual_area() {
        let before = RgbImage::new(196, 196);
        let mut after = RgbImage::from_fn(196, 196, |x, y| {
            if (x < 64 && y < 64)
                || ((64..128).contains(&x) && (64..128).contains(&y))
                || x >= 192
                || y >= 192
            {
                Rgb([255; 3])
            } else {
                Rgb([0; 3])
            }
        });
        // Removing one 4 × 64 edge tile takes coverage below 25%.
        assert!(broad_context_changed(&before, &after));
        imageops::replace(&mut after, &RgbImage::new(4, 64), 192, 0);
        assert!(!broad_context_changed(&before, &after));
    }

    #[test]
    fn pointer_baseline_validates_identical_data_and_every_new_capture() {
        let size = (8, 4);
        let source = RgbImage::from_pixel(size.0, size.1, Rgb([10, 20, 30]));
        let png = encode(&source);
        let baseline = |source: &[u8], pixels| {
            PointerBaseline::new(
                FrameTarget {
                    id: "observed".into(),
                    pixels,
                    logical: None,
                    observed_at: std::time::Instant::now(),
                    png: source.into(),
                    focus: None,
                },
                PointerContext {
                    start: ((2, 1), None),
                    end: None,
                },
            )
        };
        let truncated = &png[..png.len() / 2];
        assert!(compare_targets(&baseline(truncated, size), truncated).is_err());
        assert!(compare_targets(&baseline(&png, (9, 4)), &png).is_err());
        let target = baseline(&png, size);
        assert_eq!(
            compare_targets(&target, &png).unwrap(),
            TargetComparison::Match
        );
        assert!(compare_targets(&target, truncated).is_err());
        assert!(compare_targets(&target, &encode(&RgbImage::new(9, 4))).is_err());
        let mut rgba = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(source.clone())
            .to_rgba8()
            .write_to(&mut rgba, ImageFormat::Png)
            .unwrap();
        assert_eq!(
            compare_targets(&target, rgba.get_ref()).unwrap(),
            TargetComparison::Match
        );
        let mut changed = source;
        changed.put_pixel(2, 1, Rgb([50, 20, 30]));
        assert_eq!(
            compare_targets(&target, &encode(&changed)).unwrap(),
            TargetComparison::Changed
        );
    }

    #[test]
    fn compares_decoded_pixels_and_checks_reported_geometry_at_edges() {
        let original = RgbImage::from_pixel(8, 4, Rgb([10, 20, 30]));
        let rgb = encode(&original);
        let mut rgba = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(original)
            .to_rgba8()
            .write_to(&mut rgba, ImageFormat::Png)
            .unwrap();
        assert_ne!(rgb, rgba.get_ref().as_slice());
        for point in [(0, 0), (7, 3)] {
            assert!(
                compare(&rgb, rgba.get_ref(), (8, 4), point, None)
                    .unwrap()
                    .is_none()
            );
        }
        assert!(compare(&rgb, &rgb, (9, 4), (0, 0), None).is_err());
        assert!(compare(&rgb, &rgb, (8, 4), (8, 0), None).is_err());
    }
}
