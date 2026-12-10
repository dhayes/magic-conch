use std::{
    ffi::OsStr,
    io::{self, IsTerminal, Write},
    process::Output,
    time::Duration,
};

use serde_json::json;
use tokio::{process::Command, time::timeout};
use uuid::Uuid;

use crate::ollama::Ollama;

#[cfg(feature = "desktop")]
mod capture_worker;
#[cfg(feature = "desktop")]
mod control;
#[cfg(feature = "desktop")]
pub(crate) use control::key_holds;
#[cfg(feature = "desktop")]
pub(crate) use control::{AccessibilityScope, DockSurface};

const HELPER: &str = include_str!("../scripts/capture-x11.py");
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(15);

fn helper() -> Command {
    let mut command = Command::new("/usr/bin/python3");
    command.args(["-I", "-c", HELPER]).kill_on_drop(true);
    command
}

async fn run(command: &mut Command) -> io::Result<Output> {
    let output = timeout(CAPTURE_TIMEOUT, command.output())
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "X11 capture helper timed out"))??;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "X11 capture helper exited with {}: {}",
            output.status,
            stderr.trim()
        )));
    }
    Ok(output)
}

fn png_size(png: &[u8]) -> Result<(u32, u32), png::DecodingError> {
    let reader = png::Decoder::new(io::Cursor::new(png)).read_info()?;
    Ok(reader.info().size())
}

pub(crate) async fn list_monitors() -> Result<(), Box<dyn std::error::Error>> {
    let output = run(helper().arg("--list-monitors")).await?;
    io::stdout().lock().write_all(&output.stdout)?;
    Ok(())
}

pub(crate) async fn capture(
    monitor: &OsStr,
    describe: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let monitor = monitor
        .to_str()
        .and_then(|value| value.parse::<u32>().ok())
        .ok_or_else(|| io::Error::other("MONITOR must be a zero-based monitor index."))?;

    if !describe && io::stdout().is_terminal() {
        return Err("Redirect stdout to a PNG file to receive the captured frame.".into());
    }
    let ollama = describe.then(Ollama::from_env).transpose()?;
    let png = run(helper().arg("--monitor").arg(monitor.to_string()))
        .await?
        .stdout;
    let pixel_size = png_size(&png)?;
    let frame_id = Uuid::new_v4().to_string();
    let info = json!({
        "frame_id": frame_id,
        "source": "x11",
        "monitor_index": monitor,
        "pixel_size": pixel_size,
    });
    if let Some(ollama) = ollama {
        let description = ollama.describe(&frame_id, &png).await?;
        println!("{}", json!({"capture": info, "description": description}));
    } else {
        eprintln!("{info}");
        io::stdout().lock().write_all(&png)?;
    }
    Ok(())
}

#[cfg(feature = "desktop")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(crate) struct Geometry {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

#[cfg(feature = "desktop")]
#[derive(Clone, Copy, serde::Deserialize, serde::Serialize)]
pub(crate) struct Monitor {
    pub(crate) geometry: Geometry,
    pub(crate) output: u32,
}

#[cfg(feature = "desktop")]
pub(crate) struct Sharing {
    monitor: Monitor,
    capture: capture_worker::Capture,
    native: control::Control,
    takeover: Option<control::InputWatcher>,
}

#[cfg(feature = "desktop")]
impl Sharing {
    pub(crate) async fn open(monitor: Monitor, control: bool) -> anyhow::Result<Self> {
        let native = control::Control::open(monitor.geometry, control).await?;
        native.bind_monitor(monitor)?;
        Self::start(native, monitor, control).await
    }

    #[cfg(test)]
    pub(crate) async fn open_virtual(geometry: Geometry, control: bool) -> anyhow::Result<Self> {
        let native = control::Control::open(geometry, control).await?;
        let output = native.single_virtual_output()?;
        native.bind_monitor(Monitor { geometry, output })?;
        Self::start(native, Monitor { geometry, output }, control).await
    }

    async fn start(
        native: control::Control,
        monitor: Monitor,
        control: bool,
    ) -> anyhow::Result<Self> {
        let geometry = monitor.geometry;
        let capture = capture_worker::Capture::open(geometry).await?;
        capture.bind_monitor(monitor)?;
        let takeover = if control {
            Some(control::InputWatcher::open(&native).await?)
        } else {
            None
        };
        native.verify_capture_layout().await?;
        Ok(Self {
            monitor,
            capture,
            native,
            takeover,
        })
    }

    pub(crate) fn control_enabled(&self) -> bool {
        self.takeover.is_some()
    }

    pub(crate) fn monitor(&self) -> Monitor {
        self.monitor
    }

    pub(crate) async fn verify_layout(&self) -> anyhow::Result<()> {
        self.native.verify_capture_layout().await
    }

    pub(crate) fn input_sink(&self) -> anyhow::Result<impl crate::input::Sink + '_> {
        anyhow::ensure!(
            self.control_enabled(),
            "Sharing is view-only. Start a session with control enabled. Start a new session with control enabled in the panel"
        );
        Ok(self.native.sink())
    }

    pub(crate) async fn frame_geometry(
        &self,
        cursor: bool,
    ) -> anyhow::Result<crate::wayland::FrameGeometry> {
        anyhow::ensure!(
            self.control_enabled(),
            "Sharing is view-only. Start a session with control enabled"
        );
        self.native.frame_geometry(cursor).await
    }

    pub(crate) async fn watch_input(
        &self,
        activity: impl FnMut(&'static str),
    ) -> anyhow::Result<&'static str> {
        if let Some(takeover) = &self.takeover {
            tokio::select! {
                biased;
                _ = self.native.closed() => Ok("X11 input connection closed"),
                result = takeover.watch(activity) => result,
            }
        } else {
            self.native.closed().await;
            Ok("X11 display connection closed")
        }
    }

    pub(crate) async fn frame(
        &self,
        purpose: crate::desktop::FramePurpose,
    ) -> anyhow::Result<(crate::wayland::CaptureInfo, Vec<u8>)> {
        let _trace = crate::desktop::diagnostics::Span::begin("X11 frame");
        self.native.verify_capture_layout().await?;
        let focus_before = if matches!(purpose, crate::desktop::FramePurpose::InputScreenshot)
            && self.control_enabled()
        {
            self.native.focus().await
        } else {
            None
        };
        let captured_at = std::time::Instant::now();
        let captured_at_unix_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis();
        let png = self.capture.frame().await?;
        let size = png_size(&png)?;
        let geometry = self.monitor.geometry;
        anyhow::ensure!(
            size == (geometry.width as u32, geometry.height as u32),
            "X11 capture dimensions changed",
        );
        let focus = match focus_before {
            Some(focus) if self.native.focus().await == Some(focus) => Some(focus),
            _ => None,
        };
        self.native.verify_capture_layout().await?;
        let logical = self
            .control_enabled()
            .then_some((geometry.width, geometry.height));
        Ok((
            crate::wayland::CaptureInfo::x11_frame(
                size,
                captured_at,
                captured_at_unix_ms,
                logical,
                focus,
            ),
            png,
        ))
    }
}
