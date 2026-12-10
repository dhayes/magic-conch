#[cfg(feature = "desktop")]
pub(super) mod cursor;

use std::{cell::RefCell, io::Cursor, os::fd::OwnedFd, ptr::NonNull, rc::Rc, time::Duration};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use pipewire::{self as pw, properties::properties, spa};
use spa::{
    buffer::ChunkFlags,
    param::{
        ParamType,
        format::{FormatProperties, MediaSubtype, MediaType},
        video::{VideoFormat, VideoInfoRaw},
    },
    pod::{Object, Pod, Property, Value, object, property, serialize::PodSerializer},
    sys,
    utils::{Direction, Id, Rectangle, SpaTypes},
};

const FRAME_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_DIMENSION: u32 = 8192;
const MAX_PIXELS: usize = 8192 * 4320;

pub(super) struct Frame {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
}

impl Frame {
    fn from_packed(
        width: u32,
        height: u32,
        format: VideoFormat,
        stride: i32,
        bytes: &[u8],
    ) -> Result<Self> {
        let layout = packed_layout(width, height, format, stride, bytes.len())?;
        let PackedLayout {
            pixel_count,
            row_bytes,
            stride,
            required,
            swap_red_blue,
        } = layout;
        let mut rgb = Vec::with_capacity(pixel_count);
        for row in bytes[..required].chunks(stride) {
            let pixels = row[..row_bytes].as_chunks::<4>().0;
            if swap_red_blue {
                rgb.extend(pixels.iter().map(|&[b, g, r, _]| [r, g, b]));
            } else {
                rgb.extend(pixels.iter().map(|&[r, g, b, _]| [r, g, b]));
            }
        }
        Ok(Self {
            width,
            height,
            rgb: rgb.into_flattened(),
        })
    }

    pub(super) fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub(super) fn encode_png(self) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, self.width, self.height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        encoder.write_header()?.write_image_data(&self.rgb)?;
        Ok(bytes)
    }
}

struct PackedLayout {
    pixel_count: usize,
    row_bytes: usize,
    stride: usize,
    required: usize,
    swap_red_blue: bool,
}

fn packed_layout(
    width: u32,
    height: u32,
    format: VideoFormat,
    stride: i32,
    byte_count: usize,
) -> Result<PackedLayout> {
    let pixel_count = pixel_count(width, height)?;
    let swap_red_blue = swap_red_blue(format)?;

    let row_bytes = width as usize * 4;
    let stride = usize::try_from(stride).context("Negative PipeWire frame stride")?;
    ensure!(
        stride >= row_bytes,
        "PipeWire frame stride is smaller than a pixel row"
    );
    let required = stride
        .checked_mul(height as usize - 1)
        .and_then(|offset| offset.checked_add(row_bytes))
        .context("PipeWire frame layout overflowed")?;
    ensure!(byte_count >= required, "PipeWire frame data is truncated");

    Ok(PackedLayout {
        pixel_count,
        row_bytes,
        stride,
        required,
        swap_red_blue,
    })
}

fn pixel_count(width: u32, height: u32) -> Result<usize> {
    ensure!(
        (1..=MAX_DIMENSION).contains(&width) && (1..=MAX_DIMENSION).contains(&height),
        "Unsupported PipeWire frame dimensions: {width} × {height}"
    );
    let pixel_count = width as usize * height as usize;
    ensure!(
        pixel_count <= MAX_PIXELS,
        "PipeWire frame exceeded the pixel limit"
    );
    Ok(pixel_count)
}

fn swap_red_blue(format: VideoFormat) -> Result<bool> {
    Ok(match format {
        VideoFormat::RGBx | VideoFormat::RGBA => false,
        VideoFormat::BGRx | VideoFormat::BGRA => true,
        _ => bail!("Unsupported PipeWire pixel format: {format:?}"),
    })
}

pub(super) fn capture(remote: OwnedFd, node_id: u32) -> Result<Frame> {
    run_stream(remote, node_id, Vec::new(), Screenshot, None)?
        .context("No usable CPU-readable frame arrived from PipeWire before the timeout")
}

trait Reader {
    type Output: 'static;

    fn reset(&mut self) {}
    fn read(&mut self, buffer: StreamBuffer<'_>) -> Result<Option<Self::Output>>;
}

struct Screenshot;

impl Reader for Screenshot {
    type Output = Frame;

    fn read(&mut self, buffer: StreamBuffer<'_>) -> Result<Option<Frame>> {
        buffer.pixels()
    }
}

fn run_stream<R: Reader + 'static>(
    remote: OwnedFd,
    node_id: u32,
    mut parameters: Vec<Vec<u8>>,
    reader: R,
    stop: Option<pw::channel::Receiver<()>>,
) -> Result<Option<R::Output>> {
    parameters.push(meta_parameter(
        sys::SPA_META_VideoCrop,
        Value::Int(size_of::<sys::spa_meta_region>() as i32),
    )?);
    parameters.push(meta_parameter(
        sys::SPA_META_VideoTransform,
        Value::Int(size_of::<sys::spa_meta_videotransform>() as i32),
    )?);
    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main_loop, None)?;
    let core = context
        .connect_fd_rc(remote, None)
        .context("Could not connect to the PipeWire remote supplied by the portal")?;
    let stream = pw::stream::StreamBox::new(
        &core,
        "linux-desktop-mcp",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;

    let outcome = Rc::new(RefCell::new(None));
    let frame_outcome = outcome.clone();
    let frame_loop = main_loop.clone();
    let state_outcome = outcome.clone();
    let state_loop = main_loop.clone();
    let param_outcome = outcome.clone();
    let param_loop = main_loop.clone();
    let _listener = stream
        .add_local_listener_with_user_data((None, reader))
        .state_changed(move |_, (_, reader), old, new| {
            if new != pw::stream::StreamState::Streaming {
                reader.reset();
            }
            let error = match new {
                pw::stream::StreamState::Error(message) => {
                    anyhow!("PipeWire capture stream failed: {message}")
                }
                pw::stream::StreamState::Unconnected
                    if old != pw::stream::StreamState::Unconnected =>
                {
                    anyhow!("PipeWire capture stream disconnected before a frame arrived")
                }
                _ => return,
            };
            state_outcome.borrow_mut().get_or_insert(Err(error));
            state_loop.quit();
        })
        .param_changed(move |stream, (format, reader), id, param| {
            if id == ParamType::Format.as_raw() {
                reader.reset();
                *format = param.and_then(|pod| {
                    let mut raw = VideoInfoRaw::default();
                    raw.parse(pod).ok()?;
                    let negotiated = parameters
                        .iter()
                        .map(|p| Pod::from_bytes(p).context("Invalid PipeWire metadata parameter"))
                        .collect::<Result<Vec<_>>>()
                        .and_then(|mut params| {
                            stream
                                .update_params(&mut params)
                                .context("Could not request PipeWire presentation metadata")
                        });
                    if let Err(error) = negotiated {
                        param_outcome.borrow_mut().get_or_insert(Err(error));
                        param_loop.quit();
                        return None;
                    }
                    Some(raw)
                });
            }
        })
        .process(move |stream, (format, reader)| {
            if let Some(result) = format.as_ref().and_then(|info| {
                // SAFETY: every borrowed plane and metadata field belongs to this
                // dequeued buffer; return the buffer after copying owned results.
                let raw = NonNull::new(unsafe { stream.dequeue_raw_buffer() })?;
                let frame = unsafe { raw.as_ref().buffer.as_ref() }.and_then(|buffer| {
                    // SAFETY: all borrowed records remain valid until requeue below.
                    unsafe { StreamBuffer::new(buffer, info) }
                        .and_then(|buffer| reader.read(buffer))
                        .inspect_err(|_| reader.reset())
                        .transpose()
                });
                unsafe { stream.queue_raw_buffer(raw.as_ptr()) };
                frame
            }) {
                frame_outcome.borrow_mut().get_or_insert(result);
                frame_loop.quit();
            }
        })
        .register()?;

    let core_outcome = outcome.clone();
    let core_loop = main_loop.clone();
    let _core_listener = core
        .add_listener_local()
        .error(move |_, _, _, message| {
            core_outcome
                .borrow_mut()
                .get_or_insert_with(|| Err(anyhow!("PipeWire error: {message}")));
            core_loop.quit();
        })
        .register();

    let format = format_parameter()?;
    let param =
        Pod::from_bytes(&format).context("Could not build the PipeWire format parameter")?;
    stream
        .connect(
            Direction::Input,
            Some(node_id),
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut [param],
        )
        .context("Could not connect to the selected monitor's PipeWire stream")?;

    let timer_loop = main_loop.clone();
    let timer = main_loop.loop_().add_timer(move |_| timer_loop.quit());
    if stop.is_none() {
        timer
            .update_timer(Some(FRAME_TIMEOUT), None)
            .into_sync_result()?;
    }
    let stop_loop = main_loop.clone();
    let _stop = stop.map(|receiver| receiver.attach(main_loop.loop_(), move |()| stop_loop.quit()));
    if outcome.borrow().is_none() {
        main_loop.run();
    }
    outcome.borrow_mut().take().transpose()
}

struct StreamBuffer<'a> {
    raw: &'a sys::spa_buffer,
    info: &'a VideoInfoRaw,
    #[cfg(feature = "desktop")]
    metas: &'a [sys::spa_meta],
}

impl<'a> StreamBuffer<'a> {
    // SAFETY: raw points to PipeWire-owned planes, chunks and metadata whose
    // declared lengths remain valid for the duration of this dequeue callback.
    unsafe fn new(raw: &'a sys::spa_buffer, info: &'a VideoInfoRaw) -> Result<Self> {
        let size = info.size();
        pixel_count(size.width, size.height)?;
        swap_red_blue(info.format())?;
        let metas = if raw.n_metas == 0 {
            &[][..]
        } else {
            ensure!(
                !raw.metas.is_null()
                    && raw.n_metas as usize <= isize::MAX as usize / size_of::<sys::spa_meta>(),
                "Invalid PipeWire metadata table"
            );
            unsafe { std::slice::from_raw_parts(raw.metas, raw.n_metas as usize) }
        };
        unsafe { require_identity_presentation(metas, (size.width, size.height)) }?;
        Ok(Self {
            raw,
            info,
            #[cfg(feature = "desktop")]
            metas,
        })
    }

    fn pixels(&self) -> Result<Option<Frame>> {
        if self.raw.n_datas == 0 {
            return Ok(None);
        }
        let Some(data) = (unsafe { self.raw.datas.as_ref() }) else {
            return Ok(None);
        };
        let Some(chunk) = (unsafe { data.chunk.as_ref() }) else {
            return Ok(None);
        };
        if data.data.is_null() || chunk.size == 0 || chunk.flags & ChunkFlags::CORRUPTED.bits() != 0
        {
            return Ok(None);
        }
        ensure!(
            chunk
                .offset
                .checked_add(chunk.size)
                .is_some_and(|end| end <= data.maxsize && end as usize <= isize::MAX as usize),
            "PipeWire frame extends beyond its mapped buffer"
        );
        let bytes = unsafe {
            std::slice::from_raw_parts(
                data.data.cast::<u8>().add(chunk.offset as usize),
                chunk.size as usize,
            )
        };
        let size = self.info.size();
        Frame::from_packed(
            size.width,
            size.height,
            self.info.format(),
            chunk.stride,
            bytes,
        )
        .map(Some)
    }
}

unsafe fn require_identity_presentation(metas: &[sys::spa_meta], size: (u32, u32)) -> Result<()> {
    for meta in metas {
        match meta.type_ {
            sys::SPA_META_VideoTransform => {
                let transform = unsafe { read_record::<sys::spa_meta_videotransform>(meta, 0) }
                    .context("Invalid PipeWire transform metadata")?;
                ensure!(
                    transform.transform == 0,
                    "This monitor stream reports a rotation or reflection. Its display coordinates are unsupported."
                );
            }
            sys::SPA_META_VideoCrop => {
                let crop = unsafe { read_record::<sys::spa_meta_region>(meta, 0) }
                    .context("Invalid PipeWire crop metadata")?
                    .region;
                ensure!(
                    (crop.size.width, crop.size.height) == (0, 0)
                        || (crop.position.x == 0
                            && crop.position.y == 0
                            && (crop.size.width, crop.size.height) == size),
                    "This monitor stream reports a cropped frame. Its display coordinates are unsupported."
                );
            }
            _ => {}
        }
    }
    Ok(())
}

fn meta_parameter(kind: u32, size: Value) -> Result<Vec<u8>> {
    let object = Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: ParamType::Meta.as_raw(),
        properties: vec![
            Property::new(sys::SPA_PARAM_META_type, Value::Id(Id(kind))),
            Property::new(sys::SPA_PARAM_META_size, size),
        ],
    };
    let (bytes, _) = PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object))
        .map_err(|error| anyhow!("Could not serialize PipeWire metadata request: {error:?}"))?;
    Ok(bytes.into_inner())
}

// SAFETY: meta.data points to meta.size bytes of the corresponding SPA payload.
// Only read complete fixed-size ABI records; metadata offsets need not be aligned.
unsafe fn read_record<T: Copy>(meta: &sys::spa_meta, offset: usize) -> Option<T> {
    if meta.data.is_null() || offset.checked_add(size_of::<T>())? > meta.size as usize {
        return None;
    }
    Some(unsafe {
        meta.data
            .cast::<u8>()
            .add(offset)
            .cast::<T>()
            .read_unaligned()
    })
}

fn format_parameter() -> Result<Vec<u8>> {
    let format = object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        property!(FormatProperties::MediaType, Id, MediaType::Video),
        property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA,
        ),
        property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle {
                width: 1920,
                height: 1080
            },
            Rectangle {
                width: 1,
                height: 1
            },
            Rectangle {
                width: MAX_DIMENSION,
                height: MAX_DIMENSION
            }
        ),
    );
    let (cursor, _) = PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(format))
        .map_err(|error| anyhow!("Could not serialize the PipeWire video format: {error:?}"))?;
    Ok(cursor.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_rejects_nonidentity_presentation_before_exposing_the_pixel_plane() {
        fn check<T>(kind: u32, record: &mut T) -> Result<usize> {
            let mut pixels = [0u8; 24];
            let mut chunk = sys::spa_chunk {
                offset: 0,
                stride: 8,
                size: 24,
                flags: 0,
            };
            // The unused C scalar and pointer fields permit zero.
            let mut plane: sys::spa_data = unsafe { std::mem::zeroed() };
            plane.maxsize = 24;
            plane.chunk = &mut chunk;
            plane.data = pixels.as_mut_ptr().cast();
            let mut meta = sys::spa_meta {
                type_: kind,
                size: size_of::<T>() as u32,
                data: std::ptr::from_mut(record).cast(),
            };
            let buffer = sys::spa_buffer {
                n_metas: 1,
                metas: &mut meta,
                n_datas: 1,
                datas: &mut plane,
            };
            let mut format = VideoInfoRaw::default();
            format.set_format(VideoFormat::RGBA);
            format.set_size(Rectangle {
                width: 2,
                height: 3,
            });
            // Pointers refer to initialized local records alive throughout the callback.
            unsafe { StreamBuffer::new(&buffer, &format) }?
                .pixels()
                .map(|pixels| pixels.unwrap().rgb.len())
        }
        for transform in 0..=7 {
            let observed = check(
                sys::SPA_META_VideoTransform,
                &mut sys::spa_meta_videotransform { transform },
            );
            if transform == 0 {
                assert_eq!(observed.unwrap(), 18);
            } else {
                assert!(observed.is_err());
            }
        }
        let mut crop = sys::spa_meta_region {
            region: sys::spa_region {
                position: sys::spa_point { x: 0, y: 0 },
                size: sys::spa_rectangle {
                    width: 2,
                    height: 3,
                },
            },
        };
        assert_eq!(check(sys::SPA_META_VideoCrop, &mut crop).unwrap(), 18);
        crop.region.position.y = 1;
        crop.region.size.height = 2;
        assert!(check(sys::SPA_META_VideoCrop, &mut crop).is_err());
    }

    #[test]
    fn encodes_padded_bgrx_rows_as_rgb_png_in_order() {
        let frame = Frame::from_packed(
            2,
            2,
            VideoFormat::BGRx,
            12,
            &[
                0, 0, 255, 0, 0, 255, 0, 0, 99, 99, 99, 99, 255, 0, 0, 0, 255, 255, 255, 0,
            ],
        )
        .unwrap();
        let bytes = frame.encode_png().unwrap();
        let mut reader = png::Decoder::new(Cursor::new(bytes)).read_info().unwrap();
        let mut output = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut output).unwrap();
        assert_eq!(
            (info.width, info.height, info.color_type),
            (2, 2, png::ColorType::Rgb)
        );
        assert_eq!(output, [255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]);
    }

    #[test]
    fn keeps_rgb_channel_order_and_drops_alpha() {
        let frame = Frame::from_packed(1, 1, VideoFormat::RGBA, 4, &[8, 16, 32, 128]).unwrap();
        assert_eq!(frame.rgb, [8, 16, 32]);
    }

    #[test]
    fn rejects_truncated_oversized_or_unsupported_frames() {
        assert!(Frame::from_packed(2, 2, VideoFormat::BGRx, 8, &[0; 15]).is_err());
        assert!(Frame::from_packed(2, 1, VideoFormat::BGRx, 4, &[0; 8]).is_err());
        assert!(Frame::from_packed(1, 1, VideoFormat::BGRx, -4, &[0; 4]).is_err());
        assert!(Frame::from_packed(8192, 8192, VideoFormat::BGRx, 32768, &[]).is_err());
        assert!(Frame::from_packed(1, 1, VideoFormat::I420, 4, &[0; 4]).is_err());
    }
}
