//! A control grant owns one cursor stream, including its incremental shape state.
use std::{mem::size_of, os::fd::OwnedFd, time::Duration};

use anyhow::{Context as _, Result, bail, ensure};
use pipewire::{self as pw, spa};
use spa::{
    pod::{ChoiceValue, Value},
    sys,
    utils::{Choice, ChoiceEnum, ChoiceFlags},
};
use tokio::sync::{Semaphore, watch};

use super::{FRAME_TIMEOUT, Reader, StreamBuffer, meta_parameter, read_record, run_stream};
use crate::wayland::FrameGeometry;

const MAX_AGE_NS: i64 = 100_000_000;
const ARRIVAL_TIMEOUT: Duration = Duration::from_millis(750);
// A cancelled startup may still be unwinding on its PipeWire thread.
static CURSOR_WORKER: Semaphore = Semaphore::const_new(1);
type Point = (u32, u32);

#[derive(Clone, Copy)]
struct Sample {
    point: Point,
    pts_ns: i64,
}

impl Sample {
    fn position(self, since: Option<i64>, now: i64) -> Option<Point> {
        let age = now.checked_sub(self.pts_ns)?;
        (self.pts_ns > 0
            && (0..=MAX_AGE_NS).contains(&age)
            && since.is_none_or(|limit| self.pts_ns >= limit))
        .then_some(self.point)
    }
}

pub(in crate::wayland) fn monotonic_ns() -> Option<i64> {
    let mut now = std::mem::MaybeUninit::uninit();
    // SAFETY: clock_gettime initializes one timespec on success.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, now.as_mut_ptr()) } != 0 {
        return None;
    }
    let now = unsafe { now.assume_init() };
    i64::try_from(i128::from(now.tv_sec) * 1_000_000_000 + i128::from(now.tv_nsec)).ok()
}

fn parameters() -> Result<Vec<Vec<u8>>> {
    let prefix =
        i32::try_from(size_of::<sys::spa_meta_cursor>() + size_of::<sys::spa_meta_bitmap>())?;
    let cursor_size = Value::Choice(ChoiceValue::Int(Choice(
        ChoiceFlags::empty(),
        ChoiceEnum::Range {
            default: prefix + 64 * 64 * 4,
            min: i32::try_from(size_of::<sys::spa_meta_cursor>())?,
            // Mutter requests a fixed 384×384 allocation.
            max: prefix + 384 * 384 * 4,
        },
    )));
    Ok(vec![
        meta_parameter(sys::SPA_META_Cursor, cursor_size)?,
        meta_parameter(
            sys::SPA_META_Header,
            Value::Int(i32::try_from(size_of::<sys::spa_meta_header>())?),
        )?,
    ])
}

#[derive(Clone, Copy)]
struct Observation {
    size: Point,
    sample: Option<Sample>,
}

enum Status {
    Starting,
    Streaming(Observation),
    Failed(String),
}

pub(in crate::wayland) struct Observer {
    updates: watch::Receiver<Status>,
    stop: pw::channel::Sender<()>,
}

impl Observer {
    pub(in crate::wayland) fn start(remote: OwnedFd, node: u32) -> Result<Self> {
        let slot = CURSOR_WORKER
            .try_acquire()
            .context("Another cursor stream is shutting down")?;
        let params = parameters()?;
        let (stop, receiver) = pw::channel::channel();
        let (sender, updates) = watch::channel(Status::Starting);
        let reader = CursorReader {
            sender: sender.clone(),
            tracker: Tracker::default(),
        };
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            if let Err(error) = run_stream(remote, node, params, reader, Some(receiver)) {
                sender.send_replace(Status::Failed(error.to_string()));
            }
        });
        Ok(Self { updates, stop })
    }

    fn current(updates: &watch::Receiver<Status>) -> Result<Option<Observation>> {
        let state = updates.borrow();
        if let Status::Failed(message) = &*state {
            bail!("PipeWire cursor stream failed: {message}");
        }
        // A stopped or panicking worker cannot vouch for a cached position.
        updates
            .has_changed()
            .context("The PipeWire cursor stream ended")?;
        Ok(match *state {
            Status::Streaming(observation) => Some(observation),
            _ => None,
        })
    }

    async fn wait_for<T>(
        &self,
        limit: Duration,
        select: impl Fn(Observation) -> Result<Option<T>>,
    ) -> Result<T> {
        let mut updates = self.updates.clone();
        tokio::time::timeout(limit, async {
            loop {
                // Mark before inspecting the latest value so we cannot miss a wake-up.
                updates.borrow_and_update();
                if let Some(observation) = Self::current(&updates)?
                    && let Some(value) = select(observation)?
                {
                    return Ok(value);
                }
                updates
                    .changed()
                    .await
                    .context("The PipeWire cursor stream ended")?;
            }
        })
        .await
        .context("Timed out waiting for compatible PipeWire cursor metadata")?
    }

    pub(in crate::wayland) async fn geometry(&self, include_cursor: bool) -> Result<FrameGeometry> {
        self.wait_for(FRAME_TIMEOUT, |observation| {
            Ok(Some(FrameGeometry {
                pixels: observation.size,
                cursor: observation
                    .sample
                    .filter(|_| include_cursor)
                    .and_then(|sample| sample.position(None, monotonic_ns()?)),
            }))
        })
        .await
    }

    pub(in crate::wayland) fn stop(&self) {
        let _ = self.stop.send(());
    }

    pub(in crate::wayland) fn pixels(&self) -> Result<Point> {
        Ok(Self::current(&self.updates)?
            .context("The cursor stream has no current format")?
            .size)
    }

    pub(in crate::wayland) async fn verify(
        &self,
        point: Point,
        size: Point,
        since: Option<i64>,
    ) -> Result<()> {
        self.wait_for(ARRIVAL_TIMEOUT, |observed| {
            ensure!(observed.size == size, "The monitor dimensions changed");
            let position = observed
                .sample
                .and_then(|sample| sample.position(since, monotonic_ns()?));
            Ok((position == Some(point)).then_some(()))
        })
        .await
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        self.stop();
    }
}

struct CursorReader {
    sender: watch::Sender<Status>,
    tracker: Tracker,
}

impl Reader for CursorReader {
    type Output = ();

    fn reset(&mut self) {
        self.tracker = Tracker::default();
        self.sender.send_replace(Status::Starting);
    }

    fn read(&mut self, buffer: StreamBuffer<'_>) -> Result<Option<()>> {
        let size = (buffer.info.size().width, buffer.info.size().height);
        // The metadata and video plane have independent validity. In particular
        // Mutter marks the *chunk* corrupt for a cursor-only buffer.
        let sample = unsafe { self.tracker.update(buffer.metas, size) };
        self.sender
            .send_replace(Status::Streaming(Observation { size, sample }));
        Ok(None)
    }
}

#[derive(Default)]
struct Tracker {
    visible_id: Option<u32>,
    last_header: Option<(u64, i64)>,
}

impl Tracker {
    // All records belong to one dequeued buffer on this grant's open stream.
    unsafe fn update(&mut self, metas: &[sys::spa_meta], size: Point) -> Option<Sample> {
        let find = |kind| metas.iter().find(|meta| meta.type_ == kind);
        let header = find(sys::SPA_META_Header)
            .and_then(|m| unsafe { read_record::<sys::spa_meta_header>(m, 0) });
        let Some(header) = header.filter(|h| {
            h.pts > 0
                && h.flags & (sys::SPA_META_HEADER_FLAG_CORRUPTED | sys::SPA_META_HEADER_FLAG_GAP)
                    == 0
        }) else {
            *self = Self::default();
            return None;
        };
        if let Some((seq, pts)) = self.last_header {
            if header.pts < pts {
                self.visible_id = None;
                return None;
            }
            if header.seq != seq.wrapping_add(1) {
                self.visible_id = None;
            }
        }
        if header.flags & sys::SPA_META_HEADER_FLAG_DISCONT != 0 {
            self.visible_id = None;
        }
        self.last_header = Some((header.seq, header.pts));
        let Some((meta, cursor)) = find(sys::SPA_META_Cursor)
            .and_then(|m| unsafe { read_record::<sys::spa_meta_cursor>(m, 0) }.map(|c| (m, c)))
        else {
            self.visible_id = None;
            return None;
        };
        if cursor.id == 0 {
            // No new cursor data. Never retain the previous position for this buffer.
            return None;
        }
        if cursor.flags != 0 {
            self.visible_id = None;
            return None;
        }
        if self.visible_id != Some(cursor.id) {
            self.visible_id = None;
        }
        if cursor.bitmap_offset != 0 {
            self.visible_id =
                unsafe { visible_bitmap(meta, cursor.bitmap_offset as usize) }.then_some(cursor.id);
        }
        self.visible_id?;
        // SPA position is the on-screen point. Hotspot locates it within the bitmap.
        let point: Point = (
            cursor.position.x.try_into().ok()?,
            cursor.position.y.try_into().ok()?,
        );
        (point.0 < size.0 && point.1 < size.1).then_some(Sample {
            point,
            pts_ns: header.pts,
        })
    }
}

unsafe fn visible_bitmap(meta: &sys::spa_meta, start: usize) -> bool {
    if start < size_of::<sys::spa_meta_cursor>() {
        return false;
    }
    let Some(bitmap) = (unsafe { read_record::<sys::spa_meta_bitmap>(meta, start) }) else {
        return false;
    };
    let packed = matches!(
        bitmap.format,
        sys::SPA_VIDEO_FORMAT_RGBA
            | sys::SPA_VIDEO_FORMAT_BGRA
            | sys::SPA_VIDEO_FORMAT_ARGB
            | sys::SPA_VIDEO_FORMAT_ABGR
            | sys::SPA_VIDEO_FORMAT_RGBx
            | sys::SPA_VIDEO_FORMAT_BGRx
            | sys::SPA_VIDEO_FORMAT_xRGB
            | sys::SPA_VIDEO_FORMAT_xBGR
    );
    let offset = bitmap.offset as usize;
    if !packed
        || offset < size_of::<sys::spa_meta_bitmap>()
        || bitmap.size.width == 0
        || bitmap.size.height == 0
    {
        return false;
    }
    let row_bytes = u64::from(bitmap.size.width) * 4;
    let Ok(stride) = u64::try_from(bitmap.stride) else {
        return false;
    };
    stride >= row_bytes
        && (start as u64 + offset as u64)
            .checked_add(stride * u64::from(bitmap.size.height - 1))
            .and_then(|end| end.checked_add(row_bytes))
            .is_some_and(|end| end <= u64::from(meta.size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(C)]
    struct CursorBlock {
        cursor: sys::spa_meta_cursor,
        bitmap: sys::spa_meta_bitmap,
        pixels: [u8; 4],
    }

    impl CursorBlock {
        fn visible() -> Self {
            Self {
                cursor: sys::spa_meta_cursor {
                    id: 1,
                    flags: 0,
                    position: sys::spa_point { x: 1079, y: 1919 },
                    hotspot: sys::spa_point { x: 4, y: 8 },
                    bitmap_offset: size_of::<sys::spa_meta_cursor>() as u32,
                },
                bitmap: sys::spa_meta_bitmap {
                    format: sys::SPA_VIDEO_FORMAT_RGBA,
                    size: sys::spa_rectangle {
                        width: 1,
                        height: 1,
                    },
                    stride: 4,
                    offset: size_of::<sys::spa_meta_bitmap>() as u32,
                },
                pixels: [255; 4],
            }
        }
    }

    fn header() -> sys::spa_meta_header {
        sys::spa_meta_header {
            pts: 500_000_000,
            flags: 0,
            offset: 0,
            dts_offset: 0,
            seq: 1,
        }
    }

    fn descriptor<T>(kind: u32, value: &T) -> sys::spa_meta {
        sys::spa_meta {
            type_: kind,
            size: size_of::<T>() as u32,
            data: std::ptr::from_ref(value).cast_mut().cast(),
        }
    }

    const PORTRAIT: Point = (1080, 1920);

    fn sample(
        tracker: &mut Tracker,
        header: &sys::spa_meta_header,
        cursor: &CursorBlock,
    ) -> Option<Sample> {
        let metas = [
            descriptor(sys::SPA_META_Header, header),
            descriptor(sys::SPA_META_Cursor, cursor),
        ];
        // All descriptors refer to live local records.
        unsafe { tracker.update(&metas, PORTRAIT) }
    }

    #[test]
    fn cursor_only_buffers_update_the_position_without_authorizing_pixel_capture() {
        use spa::{
            buffer::ChunkFlags,
            param::video::{VideoFormat, VideoInfoRaw},
            utils::Rectangle,
        };
        let (sender, latest) = watch::channel(Status::Starting);
        let mut reader = CursorReader {
            sender,
            tracker: Tracker::default(),
        };
        let mut info = VideoInfoRaw::default();
        info.set_format(VideoFormat::BGRA);
        info.set_size(Rectangle {
            width: PORTRAIT.0,
            height: PORTRAIT.1,
        });
        let mut cursor = CursorBlock::visible();
        let mut header = header();
        for (size, flags, bitmap, expected) in [
            (0, 0, false, None),
            (0, ChunkFlags::CORRUPTED.bits(), true, Some((1079, 1919))),
            (4, ChunkFlags::CORRUPTED.bits(), false, Some((41, 79))),
        ] {
            cursor.cursor.bitmap_offset = if bitmap {
                size_of::<sys::spa_meta_cursor>() as u32
            } else {
                0
            };
            if let Some((x, y)) = expected {
                cursor.cursor.position = sys::spa_point { x, y };
            }
            header.seq += 1;
            header.pts += 1;
            let mut metas = [
                descriptor(sys::SPA_META_Header, &header),
                descriptor(sys::SPA_META_Cursor, &cursor),
            ];
            let mut chunk = sys::spa_chunk {
                offset: 0,
                stride: 4,
                size,
                flags,
            };
            let mut bytes = [0u8; 4];
            let mut plane: sys::spa_data = unsafe { std::mem::zeroed() };
            plane.chunk = &mut chunk;
            plane.data = bytes.as_mut_ptr().cast();
            plane.maxsize = 4;
            let raw = sys::spa_buffer {
                n_datas: 1,
                datas: &mut plane,
                n_metas: 2,
                metas: metas.as_mut_ptr(),
            };
            let buffer = unsafe { StreamBuffer::new(&raw, &info) }.unwrap();
            assert!(buffer.pixels().unwrap().is_none());
            assert!(reader.read(buffer).unwrap().is_none());
            let observed = Observer::current(&latest).unwrap().unwrap();
            assert_eq!(
                observed.sample.map(|s| s.point),
                expected.map(|(x, y)| (x as u32, y as u32))
            );
        }
        let current = Observer::current(&latest).unwrap().unwrap().sample.unwrap();
        assert_eq!(
            current.position(None, header.pts + MAX_AGE_NS),
            Some((41, 79))
        );
        assert_eq!(current.position(None, header.pts + MAX_AGE_NS + 1), None);
        assert_eq!(current.position(None, header.pts - 1), None);
        assert_eq!(current.position(Some(header.pts + 1), header.pts), None);
        reader.reset();
        assert!(Observer::current(&latest).unwrap().is_none());
    }

    #[test]
    fn hidden_or_invalid_shapes_cannot_seed_later_position_only_updates() {
        for change in [
            (|c: &mut CursorBlock| c.bitmap.offset = 0) as fn(&mut CursorBlock),
            |c| c.bitmap.format = 0,
            |c| c.bitmap.size.height = 0,
            |c| c.bitmap.size.width = 12,
            |c| c.bitmap.stride = -1,
            |c| c.cursor.flags = 1,
            |c| c.cursor.bitmap_offset = u32::MAX,
            |c| c.bitmap.offset = u32::MAX,
            |c| {
                c.cursor.id = 2;
                c.cursor.bitmap_offset = 0;
            },
        ] {
            let mut cursor = CursorBlock::visible();
            let mut tracker = Tracker::default();
            let mut h = header();
            assert!(sample(&mut tracker, &h, &cursor).is_some());
            change(&mut cursor);
            h.seq += 1;
            assert!(sample(&mut tracker, &h, &cursor).is_none());
            cursor.cursor.flags = 0;
            cursor.cursor.bitmap_offset = 0;
            h.seq += 1;
            assert!(sample(&mut tracker, &h, &cursor).is_none());
        }
    }

    #[test]
    fn absent_offscreen_and_discontinuous_positions_do_not_prove_arrival() {
        let mut cursor = CursorBlock::visible();
        let mut tracker = Tracker::default();
        let mut h = header();
        assert!(sample(&mut tracker, &h, &cursor).is_some());
        cursor.cursor.bitmap_offset = 0;
        for (id, x, y) in [(0, 0, 0), (1, -1, 23), (1, 60, 1920)] {
            h.seq += 1;
            cursor.cursor.id = id;
            cursor.cursor.position = sys::spa_point { x, y };
            assert!(sample(&mut tracker, &h, &cursor).is_none());
        }
        cursor.cursor.position = sys::spa_point { x: 2, y: 1 };
        h.seq += 2; // The missing update could have hidden or replaced the cursor.
        assert!(sample(&mut tracker, &h, &cursor).is_none());
        for flags in [
            sys::SPA_META_HEADER_FLAG_CORRUPTED,
            sys::SPA_META_HEADER_FLAG_GAP,
        ] {
            h.flags = flags;
            h.seq += 1;
            assert!(sample(&mut tracker, &h, &CursorBlock::visible()).is_none());
        }
        let metas = [descriptor(sys::SPA_META_Header, &h)];
        assert!(unsafe { tracker.update(&metas, PORTRAIT) }.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn arrival_waits_for_a_fresh_post_move_exact_match_and_is_bounded() {
        let (sender, updates) = watch::channel(Status::Starting);
        let (stop, _receiver) = pw::channel::channel();
        let observer = Observer { updates, stop };
        let since = monotonic_ns().unwrap();
        let target = (18, 30);
        let publish = |point, pts_ns| {
            sender.send_replace(Status::Streaming(Observation {
                size: PORTRAIT,
                sample: Some(Sample { point, pts_ns }),
            }));
        };
        let arrival = observer.verify(target, PORTRAIT, Some(since));
        tokio::pin!(arrival);
        publish(target, since - 1);
        assert!(futures_util::poll!(&mut arrival).is_pending());
        publish((19, 30), since);
        assert!(futures_util::poll!(&mut arrival).is_pending());
        publish(target, monotonic_ns().unwrap());
        arrival.await.unwrap();
        assert!(observer.verify(target, (1920, 1080), None).await.is_err());
        let start = tokio::time::Instant::now();
        assert!(observer.verify((19, 30), PORTRAIT, None).await.is_err());
        assert_eq!(start.elapsed(), ARRIVAL_TIMEOUT);
        drop(sender);
        assert!(observer.verify(target, PORTRAIT, None).await.is_err());
    }

    #[test]
    fn skips_transformed_and_cropped_frames_with_uncertain_coordinates() {
        let rotation = sys::spa_meta_videotransform { transform: 1 };
        let crop = sys::spa_meta_region {
            region: sys::spa_region {
                position: sys::spa_point { x: 5, y: 0 },
                size: sys::spa_rectangle {
                    width: 100,
                    height: 120,
                },
            },
        };
        for extra in [
            descriptor(sys::SPA_META_VideoTransform, &rotation),
            descriptor(sys::SPA_META_VideoCrop, &crop),
        ] {
            assert!(
                unsafe { super::super::require_identity_presentation(&[extra], PORTRAIT) }.is_err()
            );
        }
    }
}
