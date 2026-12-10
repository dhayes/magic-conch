use std::{
    fs::File,
    io::{self, Cursor, Read as _},
    path::Path,
    sync::Arc,
};

const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PIXELS: u64 = 4096 * 4096;

#[derive(Clone)]
pub(crate) struct Fixture {
    pub(crate) png: Arc<[u8]>,
    pub(crate) size: (u32, u32),
    pub(crate) id: &'static str,
}

impl Fixture {
    pub(crate) fn bundled() -> Self {
        Self {
            png: Arc::from(&include_bytes!("../fixtures/test-editor.png")[..]),
            size: (480, 300),
            id: "fixture:test-editor",
        }
    }

    pub(crate) fn load(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err("Fixture PNG exceeds 16 MiB".into());
        }

        let mut reader = png::Decoder::new(Cursor::new(bytes.as_slice())).read_info()?;
        let size = reader.info().size();
        if u64::from(size.0) * u64::from(size.1) > MAX_PIXELS {
            return Err("Fixture PNG exceeds 16 megapixels".into());
        }
        if reader.info().animation_control.is_some() {
            return Err("Fixture PNG must be a still image".into());
        }
        let output_size = reader
            .output_buffer_size()
            .filter(|size| *size <= 64 * 1024 * 1024)
            .ok_or_else(|| io::Error::other("Decoded fixture PNG exceeds 64 MiB"))?;
        reader.next_frame(&mut vec![0; output_size])?;
        reader.finish()?;
        Ok(Self {
            png: bytes.into(),
            size,
            id: "fixture:custom",
        })
    }
}
