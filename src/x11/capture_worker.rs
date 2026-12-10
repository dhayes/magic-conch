use std::{io, process::Stdio};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
    time::timeout,
};

use super::{CAPTURE_TIMEOUT, Geometry, Monitor, helper, run};

const MAX_METADATA_SIZE: usize = 64 * 1024;
// The helper permits at most 32 Mi pixels, with up to four bytes per pixel before PNG encoding.
const MAX_PNG_SIZE: usize = 136 * 1024 * 1024;

pub(super) struct Capture {
    geometry: Geometry,
    layout: String,
    worker: Option<Mutex<Option<Worker>>>,
}

#[derive(Clone, Copy)]
enum Request {
    Frame = 1,
    CheckLayout = 2,
}

impl Capture {
    pub(super) async fn open(geometry: Geometry) -> io::Result<Self> {
        within_timeout(async {
            let (worker, layout) = match Worker::open(geometry, None).await {
                Ok((worker, reply)) => (Some(Mutex::new(Some(worker))), reply.into_result()?),
                Err(_) => (None, run(&mut command("--probe", geometry)).await?.stdout),
            };
            Ok(Self {
                geometry,
                layout: String::from_utf8(layout).map_err(io::Error::other)?,
                worker,
            })
        })
        .await
    }

    pub(super) fn bind_monitor(&self, monitor: Monitor) -> io::Result<()> {
        #[derive(serde::Deserialize)]
        struct NativeMonitor {
            geometry: [i32; 4],
            output: u32,
        }
        let layout: Vec<NativeMonitor> =
            serde_json::from_str(&self.layout).map_err(io::Error::other)?;
        let Geometry {
            x,
            y,
            width,
            height,
        } = monitor.geometry;
        let mut candidates = layout
            .iter()
            .filter(|entry| entry.geometry == [x, y, width, height]);
        if !candidates
            .next()
            .is_some_and(|entry| entry.output == monitor.output)
            || candidates.next().is_some()
        {
            return Err(io::Error::other(
                "The capture worker could not confirm the selected X11 output",
            ));
        }
        Ok(())
    }

    pub(super) async fn frame(&self) -> io::Result<Vec<u8>> {
        #[cfg(all(test, target_os = "linux", feature = "desktop"))]
        crate::observation::CAPTURE_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.request(Request::Frame).await
    }

    pub(super) async fn check_layout(&self) -> io::Result<()> {
        self.request(Request::CheckLayout).await?;
        Ok(())
    }

    async fn request(&self, request: Request) -> io::Result<Vec<u8>> {
        within_timeout(async {
            if let Some(slot) = &self.worker {
                let mut slot = slot.lock().await;
                if let Ok(reply) = self.warm_request(&mut slot, request).await {
                    return reply.into_result();
                }
                return self.one_shot(request).await;
            }
            self.one_shot(request).await
        })
        .await
    }

    async fn warm_request(&self, slot: &mut Option<Worker>, request: Request) -> io::Result<Reply> {
        // A canceled request drops the child. Its partial response must never become
        // the next caller's frame, and the next request opens a fresh connection.
        let mut worker = match slot.take() {
            Some(worker) => worker,
            None => {
                let (worker, reply) = Worker::open(self.geometry, Some(&self.layout)).await?;
                if let Reply::Error(_) = reply {
                    return Ok(reply);
                }
                worker
            }
        };
        let reply = worker.request(request).await?;
        *slot = Some(worker);
        Ok(reply)
    }

    async fn one_shot(&self, request: Request) -> io::Result<Vec<u8>> {
        match request {
            Request::Frame => Ok(run(command("--capture", self.geometry)
                .arg("--expected-layout")
                .arg(&self.layout))
            .await?
            .stdout),
            Request::CheckLayout => {
                let output = run(&mut command("--probe", self.geometry)).await?;
                if output.stdout.strip_suffix(b"\n") != Some(self.layout.trim_end().as_bytes()) {
                    return Err(io::Error::other("The shared X11 display layout changed"));
                }
                Ok(Vec::new())
            }
        }
    }
}

struct Worker {
    _child: Child,
    input: ChildStdin,
    output: ChildStdout,
}

impl Worker {
    async fn open(geometry: Geometry, layout: Option<&str>) -> io::Result<(Self, Reply)> {
        let mut command = command("--serve", geometry);
        if let Some(layout) = layout {
            command.arg("--expected-layout").arg(layout);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = child.stdin.take().expect("configured piped stdin");
        let output = child.stdout.take().expect("configured piped stdout");
        let mut worker = Self {
            _child: child,
            input,
            output,
        };
        let layout = worker.read_reply(MAX_METADATA_SIZE).await?;
        Ok((worker, layout))
    }

    async fn request(&mut self, request: Request) -> io::Result<Reply> {
        self.input.write_all(&[request as u8]).await?;
        self.read_reply(match request {
            Request::Frame => MAX_PNG_SIZE,
            Request::CheckLayout => 0,
        })
        .await
    }

    async fn read_reply(&mut self, max_data_size: usize) -> io::Result<Reply> {
        let status = self.output.read_u8().await?;
        let size = self.output.read_u32().await? as usize;
        let max_size = match status {
            0 => max_data_size,
            1 => MAX_METADATA_SIZE,
            _ => return Err(io::Error::other("Invalid X11 capture response")),
        };
        if size > max_size {
            return Err(io::Error::other(
                "X11 capture response exceeded its size limit",
            ));
        }
        let mut payload = vec![0; size];
        self.output.read_exact(&mut payload).await?;
        Ok(match status {
            0 => Reply::Data(payload),
            _ => Reply::Error(String::from_utf8_lossy(&payload).into_owned()),
        })
    }
}

enum Reply {
    Data(Vec<u8>),
    Error(String),
}

impl Reply {
    fn into_result(self) -> io::Result<Vec<u8>> {
        match self {
            Self::Data(data) => Ok(data),
            Self::Error(message) => Err(io::Error::other(format!("X11 capture helper: {message}"))),
        }
    }
}

fn command(mode: &str, geometry: Geometry) -> Command {
    let mut command = helper();
    command.arg(mode).args([
        geometry.x.to_string(),
        geometry.y.to_string(),
        geometry.width.to_string(),
        geometry.height.to_string(),
    ]);
    command
}

async fn within_timeout<T>(future: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    timeout(CAPTURE_TIMEOUT, future)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "X11 capture helper timed out"))?
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use anyhow::ensure;
    use x11rb_async::{
        connection::Connection as _,
        protocol::xproto::{ChangeWindowAttributesAux, ConnectionExt as _},
        rust_connection::RustConnection,
    };

    use super::*;

    #[tokio::test]
    #[ignore = "changes root pixels and grabs an isolated Xvfb server"]
    async fn x11_capture_on_virtual_display() -> anyhow::Result<()> {
        ensure!(
            std::env::var("DESKTOP_MCP_XVFB_DISPLAY")
                .ok()
                .as_deref()
                .is_some_and(|name| std::env::var("DISPLAY").as_deref() == Ok(name)),
            "Run this test under Xvfb and set DESKTOP_MCP_XVFB_DISPLAY to its DISPLAY"
        );
        let (connection, screen_index, drive) = RustConnection::connect(None).await?;
        let _driver = tokio::spawn(drive);
        let screen = &connection.setup().roots[screen_index];
        let capture = Capture::open(Geometry {
            x: 0,
            y: 0,
            width: i32::from(screen.width_in_pixels),
            height: i32::from(screen.height_in_pixels),
        })
        .await?;
        let slot = capture.worker.as_ref().expect("warm capture supported");
        let worker_id = slot.lock().await.as_ref().unwrap()._child.id();

        let mut frames = Vec::new();
        for pixel in [screen.black_pixel, screen.white_pixel] {
            connection
                .change_window_attributes(
                    screen.root,
                    &ChangeWindowAttributesAux::new().background_pixel(pixel),
                )
                .await?
                .check()
                .await?;
            connection
                .clear_area(false, screen.root, 0, 0, 0, 0)
                .await?
                .check()
                .await?;
            frames.push(capture.frame().await?);
        }
        assert_ne!(frames[0], frames[1]);
        assert_eq!(slot.lock().await.as_ref().unwrap()._child.id(), worker_id);
        capture.check_layout().await?;

        connection.grab_server().await?.check().await?;
        let result = timeout(Duration::from_millis(50), capture.frame()).await;
        connection.ungrab_server().await?.check().await?;
        assert!(result.is_err());
        assert!(slot.lock().await.is_none());
        assert_eq!(capture.frame().await?, frames[1]);
        assert_ne!(slot.lock().await.as_ref().unwrap()._child.id(), worker_id);

        slot.lock().await.as_mut().unwrap()._child.kill().await?;
        assert_eq!(capture.frame().await?, frames[1]);
        assert!(slot.lock().await.is_none());
        assert_eq!(capture.frame().await?, frames[1]);
        assert!(slot.lock().await.is_some());
        Ok(())
    }
}
