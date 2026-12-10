use image::{ImageFormat, imageops::FilterType};
use std::{io::Cursor, sync::Arc};

pub(crate) const OVERVIEW_EDGE: u32 = 960;
pub(super) const DETAIL_EDGE: u32 = 1600;

/// Shared by requests handled for the same fixture or live panel. Admission
/// happens before capture so a backed-up model cannot queue full-size frames.
#[derive(Clone)]
pub(crate) struct VisionBudget(Arc<tokio::sync::Semaphore>);

impl Default for VisionBudget {
    fn default() -> Self {
        Self(Arc::new(tokio::sync::Semaphore::new(2)))
    }
}

impl VisionBudget {
    pub(crate) fn acquire(&self) -> Result<tokio::sync::OwnedSemaphorePermit, &'static str> {
        self.0
            .clone()
            .try_acquire_owned()
            .map_err(|_| "Local vision is busy. Retry after a pending request finishes.")
    }
}

#[derive(Clone)]
pub(crate) struct GroundingFrame {
    png: Arc<[u8]>,
    _slot: Arc<tokio::sync::OwnedSemaphorePermit>,
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    _click_slot: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
}

impl GroundingFrame {
    pub(crate) fn from_fixture(
        fixture: &crate::fixture::Fixture,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> Self {
        Self::with_permit(fixture.png.clone(), permit)
    }

    pub(crate) fn with_permit(
        png: impl Into<Arc<[u8]>>,
        slot: tokio::sync::OwnedSemaphorePermit,
    ) -> Self {
        Self {
            png: png.into(),
            _slot: Arc::new(slot),
            #[cfg(all(target_os = "linux", feature = "desktop"))]
            _click_slot: None,
        }
    }

    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(crate) fn with_click_slot(mut self, permit: tokio::sync::OwnedSemaphorePermit) -> Self {
        self._click_slot = Some(Arc::new(permit));
        self
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.png
    }
}

/// Rectangle in original screenshot pixels, and the dimensions sent to the model.
#[derive(Clone, Copy)]
pub(crate) struct View {
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
    pub output: (u32, u32),
}

impl View {
    pub fn full(width: u32, height: u32, edge: u32) -> Self {
        let longest = width.max(height);
        let scale = |length: u32| {
            if longest <= edge {
                length
            } else {
                ((u64::from(length) * u64::from(edge) + u64::from(longest / 2))
                    / u64::from(longest))
                .max(1) as u32
            }
        };
        Self {
            left: 0,
            top: 0,
            width,
            height,
            output: (scale(width), scale(height)),
        }
    }

    pub fn crop(self, x: u32, y: u32) -> Result<Self, String> {
        let width = self.width.min(720);
        let height = self.height.min(480);
        let left = pixel(x, self.width)?
            .saturating_sub(width / 2)
            .min(self.width - width);
        let top = pixel(y, self.height)?
            .saturating_sub(height / 2)
            .min(self.height - height);
        Ok(Self {
            left,
            top,
            width,
            height,
            output: (width, height),
        })
    }

    pub(crate) async fn render(
        self,
        native: GroundingFrame,
        size: (u32, u32),
    ) -> Result<Arc<[u8]>, String> {
        if self.output == size && (self.width, self.height) == size {
            return Ok(native.png);
        }
        tokio::task::spawn_blocking(move || {
            // Keep the frame's permit while this worker runs, even if the
            // caller who was awaiting it has disconnected.
            let original = image::load_from_memory_with_format(native.bytes(), ImageFormat::Png)
                .map_err(|e| format!("Could not decode the screenshot: {e}"))?;
            if (original.width(), original.height()) != size {
                return Err("Screenshot dimensions do not match the session.".into());
            }
            let image = if (self.width, self.height) != size {
                original.crop_imm(self.left, self.top, self.width, self.height)
            } else {
                original.resize_exact(self.output.0, self.output.1, FilterType::Lanczos3)
            };
            let mut bytes = Cursor::new(Vec::new());
            image
                .write_to(&mut bytes, ImageFormat::Png)
                .map_err(|e| format!("Could not encode the grounding view: {e}"))?;
            Ok(Arc::from(bytes.into_inner()))
        })
        .await
        .map_err(|_| "Grounding image preparation failed".to_string())?
    }
}

/// A single model image with the overview above a native crop.
#[derive(Clone, Copy)]
pub(super) struct CropPanel {
    pub canvas: (u32, u32),
    pub left: u32,
    pub top: u32,
    pub source: View,
}

impl CropPanel {
    pub fn new(overview: (u32, u32), source: View) -> Result<Self, String> {
        let width = overview.0.max(source.width);
        let top = overview
            .1
            .checked_add(4)
            .ok_or("Detail image is too tall.")?;
        let height = top
            .checked_add(source.height)
            .ok_or("Detail image is too tall.")?;
        if u64::from(width) * u64::from(height) > 4096 * 4096 {
            return Err("Detail image exceeds 16 megapixels.".into());
        }
        Ok(Self {
            canvas: (width, height),
            left: (width - source.width) / 2,
            top,
            source,
        })
    }

    pub fn desktop_point(self, x: u32, y: u32) -> Option<(u32, u32)> {
        let cx = x.checked_sub(self.left)?;
        let cy = y.checked_sub(self.top)?;
        (cx < self.source.width && cy < self.source.height)
            .then(|| (self.source.left + cx, self.source.top + cy))
    }

    pub async fn png(
        self,
        native: GroundingFrame,
        native_size: (u32, u32),
        overview: Arc<[u8]>,
    ) -> Result<Arc<[u8]>, String> {
        tokio::task::spawn_blocking(move || {
            let decode = |bytes: &[u8]| {
                image::load_from_memory_with_format(bytes, ImageFormat::Png)
                    .map_err(|e| format!("Could not decode the grounding image: {e}"))
            };
            let full = decode(native.bytes())?;
            if (full.width(), full.height()) != native_size {
                return Err("Screenshot dimensions do not match the session.".into());
            }
            let small = decode(&overview)?.into_rgba8();
            let crop = full
                .crop_imm(
                    self.source.left,
                    self.source.top,
                    self.source.width,
                    self.source.height,
                )
                .into_rgba8();
            let mut canvas = image::RgbaImage::from_pixel(
                self.canvas.0,
                self.canvas.1,
                image::Rgba([48, 48, 48, 255]),
            );
            let small_left = (self.canvas.0 - small.width()) / 2;
            image::imageops::replace(&mut canvas, &small, i64::from(small_left), 0);
            image::imageops::replace(
                &mut canvas,
                &crop,
                i64::from(self.left),
                i64::from(self.top),
            );
            let mut bytes = Cursor::new(Vec::new());
            canvas
                .write_to(&mut bytes, ImageFormat::Png)
                .map_err(|e| format!("Could not encode the grounding view: {e}"))?;
            Ok(Arc::from(bytes.into_inner()))
        })
        .await
        .map_err(|_| "Grounding image preparation failed".to_string())?
    }
}

pub(crate) fn pixel(n: u32, size: u32) -> Result<u32, String> {
    if n > 1000 || size == 0 {
        return Err("Local model returned an out-of-bounds normalized point.".into());
    }
    Ok(((u64::from(n) * u64::from(size - 1) + 500) / 1000) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloned_fixtures_share_their_png_with_grounding_frames() {
        use crate::fixture::Fixture;
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/test-editor.png");
        for fixture in [Fixture::bundled(), Fixture::load(&path).unwrap()] {
            let budget = VisionBudget::default();
            let frame = GroundingFrame::from_fixture(&fixture.clone(), budget.acquire().unwrap());
            assert!(
                std::ptr::eq(fixture.png.as_ref(), frame.bytes()),
                "{}",
                fixture.id
            );
        }
    }

    #[test]
    fn cancelled_resize_keeps_capacity_until_its_blocking_job_exits() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (started, entered) = tokio::sync::oneshot::channel();
            let (release, gate) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                gate.recv().unwrap();
            });
            entered.await.unwrap();

            let budget = VisionBudget::default();
            let _other_request = budget.acquire().unwrap();
            let frame = GroundingFrame::with_permit(
                include_bytes!("../../fixtures/test-editor.png").as_slice(),
                budget.acquire().unwrap(),
            );
            let mut resize = Box::pin(View::full(480, 300, 80).render(frame, (480, 300)));
            tokio::select! {
                biased;
                _ = &mut resize => panic!("resize must queue behind the blocking job"),
                _ = std::future::ready(()) => {}
            }
            drop(resize);
            assert!(budget.acquire().is_err());
            release.send(()).unwrap();
            blocker.await.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while budget.acquire().is_err() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        });
    }

    #[test]
    fn crop_panel_maps_only_native_detail_pixels() {
        let source = View::full(1920, 1080, 960).crop(1000, 1000).unwrap();
        let panel = CropPanel::new((960, 540), source).unwrap();
        assert_eq!(panel.desktop_point(120, 544), Some((1200, 600)));
        assert_eq!(panel.desktop_point(839, 1023), Some((1919, 1079)));
        for point in [(120, 539), (120, 540), (120, 543), (119, 544), (840, 1023)] {
            assert_eq!(panel.desktop_point(point.0, point.1), None);
        }
        assert!(CropPanel::new((16_000_000, 1), source).is_err());
    }
}
