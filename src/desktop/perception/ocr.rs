//! Read-only recognition shared by screenshot queries and scoped control labels.
//! Keep crop coordinates and engine provenance typed until the presentation layer.
use std::{io::Cursor, path::Path, time::Duration};

use anyhow::{Context as _, Result, bail, ensure};
use image::{GenericImageView as _, ImageFormat};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::process::Command;

use super::{MatchMode, PERCEPTION_SLOT, Region, ppocr_dir, program, python, run_command, worker};

const MAX_PIXELS: u64 = 10_000_000;
const MAX_MATCHES: usize = 64;

type RawHits = Vec<([u32; 4], usize)>;

#[derive(Serialize)]
pub(super) struct Scan {
    pub bounds: Region,
    pub source: &'static str,
    pub bounds_semantics: &'static str,
    pub fallback_reason: Option<&'static str>,
    #[serde(skip)]
    pub hits: Vec<(Region, usize)>,
}

fn validate_regions(regions: &[Region], size: (u32, u32), direct: bool) -> Result<()> {
    ensure!(
        (1..=8).contains(&regions.len()),
        "Supply 1–8 candidate regions."
    );
    let mut total = 0;
    for region in regions {
        region.validate(size, (region.x, region.y)).map_err(|_| {
            anyhow::anyhow!("Each text region must be nonempty and inside the captured display.")
        })?;
        let area = u64::from(region.width) * u64::from(region.height);
        ensure!(
            !direct || area <= 1_048_576,
            "Each candidate region accepts at most one megapixel."
        );
        total += area;
    }
    ensure!(
        total <= MAX_PIXELS,
        "Text search accepts at most 10 megapixels. Supply a smaller region."
    );
    Ok(())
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
    Ok { matches: RawHits },
    Limit,
}

fn tsv_word(row: &str, size: (u32, u32)) -> Option<([u32; 4], &str, Region)> {
    let mut fields = row.splitn(12, '\t');
    if fields.next()? != "5" {
        return None;
    }
    let mut number = || fields.next()?.parse::<u32>().ok();
    let line = [number()?, number()?, number()?, number()?];
    number()?; // word ordinal
    let bounds = Region {
        x: number()?,
        y: number()?,
        width: number()?,
        height: number()?,
    };
    let word = fields.nth(1)?.trim(); // skip confidence
    bounds.validate(size, (bounds.x, bounds.y)).ok()?;
    (!word.is_empty()).then_some((line, word, bounds))
}

fn recognized_spans(tsv: &str, query: &str, mode: MatchMode, size: (u32, u32)) -> RawHits {
    let mut lines = std::collections::BTreeMap::<_, Vec<_>>::new();
    for (line, word, bounds) in tsv.lines().skip(1).filter_map(|row| tsv_word(row, size)) {
        lines.entry(line).or_default().push((word, bounds));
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
    executable: &Path,
    png: &[u8],
    query: &str,
    mode: MatchMode,
    region: Region,
) -> Result<RawHits> {
    let mut cmd = Command::new(executable);
    cmd.args(["stdin", "stdout", "-l", "eng", "--psm", "11", "tsv"])
        .env("OMP_THREAD_LIMIT", "1");
    let result = run_command(cmd, b"", &[png]).await?;
    Ok(recognized_spans(
        std::str::from_utf8(&result)?,
        query,
        mode,
        (region.width, region.height),
    ))
}

async fn ppocr(
    directory: &Path,
    crops: &[Vec<u8>],
    label: &str,
    mode: MatchMode,
    direct: bool,
) -> Result<Vec<OcrReply>> {
    let request = json!({
        "label": label, "match_mode": mode, "direct": direct,
        "crop_sizes": crops.iter().map(Vec::len).collect::<Vec<_>>(),
    });
    let inputs: Vec<_> = crops.iter().map(Vec::as_slice).collect();
    let response = worker("ocr", directory, request, &inputs).await?;
    let replies: Vec<OcrReply> = serde_json::from_slice(&response)?;
    ensure!(replies.len() == crops.len(), "Incomplete OCR reply.");
    Ok(replies)
}

fn absolute_hit(
    region: Region,
    ([left, top, right, bottom], count): ([u32; 4], usize),
) -> Result<(Region, usize)> {
    ensure!(
        left < right
            && top < bottom
            && right <= region.width
            && bottom <= region.height
            && (1..=MAX_MATCHES).contains(&count),
        "Invalid text bounds in the recognizer reply."
    );
    Ok((
        Region {
            x: region.x + left,
            y: region.y + top,
            width: right - left,
            height: bottom - top,
        },
        count,
    ))
}

async fn recognize(
    crops: &[Vec<u8>],
    regions: &[Region],
    label: &str,
    mode: MatchMode,
    direct: bool,
) -> Result<Vec<Scan>> {
    let fallback = program("tesseract");
    let mut predictions = Vec::new();
    let mut failure = None;
    if let Some(directory) = ppocr_dir().filter(|_| python().is_some()) {
        match ppocr(&directory, crops, label, mode, direct).await {
            Ok(results) => predictions = results,
            Err(error) if fallback.is_none() => return Err(error),
            Err(_) => failure = Some("ppocr_unavailable"),
        }
    }

    let mut predictions = predictions.into_iter();
    let mut scans = Vec::with_capacity(regions.len());
    let mut remaining = MAX_MATCHES;
    for (&bounds, crop) in regions.iter().zip(crops) {
        let (source, bounds_semantics, fallback_reason, hits) = match predictions.next() {
            Some(OcrReply::Limit) => {
                bail!("The region exceeded the PP-OCR work budget. Supply a smaller region.")
            }
            Some(OcrReply::Ok { matches }) if !matches.is_empty() || fallback.is_none() => {
                ("ppocr", "whole_text_region", None, matches)
            }
            miss => {
                let executable = fallback
                    .as_deref()
                    .context("Install Tesseract with English language data or configure PP-OCR.")?;
                let reason = miss.map(|_| "ppocr_no_match").or(failure);
                let hits = tesseract(executable, crop, label, mode, bounds).await?;
                ("tesseract", "recognized_word_span", reason, hits)
            }
        };
        remaining = remaining
            .checked_sub(hits.len())
            .context("Too many text matches. Supply a smaller region.")?;
        scans.push(Scan {
            bounds,
            source,
            bounds_semantics,
            fallback_reason,
            hits: hits
                .into_iter()
                .map(|hit| absolute_hit(bounds, hit))
                .collect::<Result<_>>()?,
        });
    }
    Ok(scans)
}

pub(super) async fn scan(
    png: Vec<u8>,
    size: (u32, u32),
    regions: Vec<Region>,
    label: &str,
    mode: MatchMode,
    direct: bool,
) -> Result<Vec<Scan>> {
    validate_regions(&regions, size, direct)?;
    let slot = PERCEPTION_SLOT
        .try_acquire()
        .context("Another local perception request is in progress.")?;
    // A cancelled caller cannot stop a blocking image decoder. Retain admission
    // with the decoder until it exits, then pass ownership back to recognition.
    let (_slot, regions, crops) = tokio::task::spawn_blocking(move || {
        crop_scan_images(&png, size, &regions).map(|crops| (slot, regions, crops))
    })
    .await??;
    tokio::time::timeout(
        Duration::from_secs(25),
        recognize(&crops, &regions, label, mode, direct),
    )
    .await
    .context("The text search timed out.")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_nonempty_in_crop_bounds_are_translated() {
        let crop = Region {
            x: 81,
            y: 127,
            width: 7,
            height: 4,
        };
        for left in 0..=8 {
            for right in 0..=8 {
                for top in 0..=5 {
                    for bottom in 0..=5 {
                        let hit = absolute_hit(crop, ([left, top, right, bottom], 1));
                        if left < right && right <= 7 && top < bottom && bottom <= 4 {
                            let (region, _) = hit.unwrap();
                            assert_eq!((region.x, region.y), (81 + left, 127 + top));
                            assert_eq!((region.width, region.height), (right - left, bottom - top));
                        } else {
                            assert!(hit.is_err());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn word_queries_do_not_cross_lines_or_match_substrings() {
        let tsv = concat!(
            "header\n",
            "5\t1\t1\t1\t1\t1\t2\t2\t8\t7\t90\tCopy\n",
            "5\t1\t1\t1\t1\t2\t12\t1\t7\t8\t90\tURL\n",
            "5\t1\t1\t1\t2\t1\t2\t12\t14\t7\t90\tURL2\n",
        );
        let find = |text, mode| recognized_spans(tsv, text, mode, (30, 20));
        assert_eq!(
            find("Copy   URL", MatchMode::Line),
            vec![([2, 1, 19, 9], 1)]
        );
        assert_eq!(find("URL", MatchMode::Words), vec![([12, 1, 19, 9], 1)]);
        assert!(find("URL", MatchMode::Line).is_empty());
        assert!(find("URL URL2", MatchMode::Words).is_empty());
    }
}
