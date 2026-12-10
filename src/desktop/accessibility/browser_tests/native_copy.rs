#[path = "desktop_dock.rs"]
mod desktop_dock;
#[path = "desktop_overview.rs"]
mod desktop_overview;
#[path = "gtk_reference_lifecycle.rs"]
mod gtk_reference_lifecycle;
#[path = "large_article.rs"]
mod large_article;
#[path = "semantic_form.rs"]
mod semantic_form;
#[path = "typing_cost.rs"]
mod typing_cost;

use std::{process::Stdio, sync::Arc, time::Duration};

use anyhow::{Context as _, Result, ensure};
use axum::{
    Router,
    http::StatusCode,
    response::Html,
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{Rgb, RgbImage};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::mpsc,
    time::{sleep, timeout},
};
use x11rb_async::connection::Connection as _;

use super::{FirefoxFixture, private_browser_runtime, share_browser_fixture};
use crate::{
    verification::Region,
    x11::{Geometry, Sharing},
};

const SENTINEL: &str = "Private clipboard sentinel 8bc1";
const PASSAGE: &str = "The first train arrived before sunrise.\nThe platform clock was three minutes slow.\nA paper ticket lay beside the timetable.";
// Fixture CSS marks targets in screenshots independently of Firefox's chrome geometry.
const SEED: Rgb<u8> = Rgb([238, 190, 126]);
const PASTE: Rgb<u8> = Rgb([179, 235, 214]);
const OPEN_PASSAGE: Rgb<u8> = Rgb([224, 191, 241]);
const TITLE: Rgb<u8> = Rgb([219, 240, 172]);
const FIRST_LINE: Rgb<u8> = Rgb([246, 222, 145]);
const LAST_LINE: Rgb<u8> = Rgb([166, 216, 247]);
const AFTER_PASSAGE: Rgb<u8> = Rgb([180, 169, 236]);
const HIGHLIGHT: Rgb<u8> = Rgb([183, 45, 103]);
const WAIT: Duration = Duration::from_secs(8);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a private Cinnamon session and the workflow fixture runner"]
async fn desktop_workflow_benchmark() -> Result<()> {
    private_browser_runtime()?;
    ensure!(
        std::env::var("DESKTOP_MCP_TEST_CINNAMON").as_deref() == Ok("1"),
        "Use the isolated Cinnamon runner"
    );
    if std::env::var("DESKTOP_MCP_WORKFLOW_ENABLE_ACCESSIBILITY").as_deref() == Ok("1") {
        super::super::enable_desktop()
            .await
            .map_err(anyhow::Error::msg)?;
    }
    let (conn, screen, drive) = x11rb_async::rust_connection::RustConnection::connect(None).await?;
    tokio::spawn(drive);
    let output = &conn.setup().roots[screen];
    let sharing = Sharing::open_virtual(
        Geometry {
            x: 0,
            y: 0,
            width: output.width_in_pixels.into(),
            height: output.height_in_pixels.into(),
        },
        true,
    )
    .await?;
    let (controller, lease) =
        super::share_fixture_at_pace(Arc::new(sharing), crate::input::InputPace::NaturalFast)?;
    controller.activity(lease.generation, "idle");
    let status = Command::new("/usr/bin/python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/scripts/workflow-benchmark/run.py"
        ))
        .kill_on_drop(true)
        .status()
        .await?;
    use std::sync::atomic::Ordering::Relaxed;
    eprintln!(
        "workflow counters captures={} inference={}",
        crate::observation::CAPTURE_CALLS.load(Relaxed),
        crate::observation::MODEL_CALLS.load(Relaxed)
    );
    controller.revoke(Some(lease.generation), "Finished workflow fixture");
    ensure!(status.success(), "Workflow runner failed");
    Ok(())
}

struct Adapter {
    child: Child,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    next_id: u32,
}

impl Adapter {
    async fn start() -> Result<Self> {
        let binary = std::env::var_os("DESKTOP_MCP_TEST_BIN")
            .context("Set DESKTOP_MCP_TEST_BIN to the desktop MCP executable")?;
        let mut child = Command::new(binary)
            .arg("--desktop-mcp")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut adapter = Self {
            input: child.stdin.take().context("Missing adapter stdin")?,
            output: BufReader::new(child.stdout.take().context("Missing adapter stdout")?).lines(),
            child,
            next_id: 1,
        };
        let reply = adapter
            .rpc(
                "initialize",
                json!({
                    "protocolVersion": "2025-11-25", "capabilities": {},
                    "clientInfo": {"name":"native-firefox-copy-test", "version":"1"}
                }),
            )
            .await?;
        assert_eq!(reply["serverInfo"]["name"], "linux-desktop-mcp");
        adapter
            .send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await?;
        Ok(adapter)
    }

    async fn send(&mut self, message: Value) -> Result<()> {
        timeout(
            WAIT,
            self.input.write_all(format!("{message}\n").as_bytes()),
        )
        .await??;
        Ok(())
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        let line = timeout(WAIT, self.output.next_line())
            .await??
            .context("Adapter closed stdout")?;
        let reply: Value = serde_json::from_str(&line)?;
        ensure!(reply["id"] == id, "Unexpected MCP response ID");
        ensure!(
            reply["error"].is_null(),
            "{method} failed: {}",
            reply["error"]
        );
        Ok(reply["result"].clone())
    }

    async fn tool(&mut self, name: &str, arguments: Value) -> Result<Value> {
        let result = self.tool_reply(name, arguments).await?;
        ensure!(
            result["isError"] != true,
            "{name} failed: {}",
            result["structuredContent"]
        );
        Ok(result)
    }

    async fn tool_reply(&mut self, name: &str, arguments: Value) -> Result<Value> {
        self.rpc("tools/call", json!({"name":name,"arguments":arguments}))
            .await
            .with_context(|| format!("MCP tool {name} did not return a result"))
    }

    async fn screenshot(&mut self) -> Result<Frame> {
        let reply = self.tool("screenshot", json!({})).await?;
        let blocks = reply["content"]
            .as_array()
            .context("Missing screenshot content")?;
        let block = |kind| blocks.iter().find(|block| block["type"] == kind);
        let metadata: Value = serde_json::from_str(
            block("text")
                .and_then(|block| block["text"].as_str())
                .context("Missing screenshot metadata")?,
        )?;
        let png = STANDARD.decode(
            block("image")
                .and_then(|block| block["data"].as_str())
                .context("Missing screenshot image")?,
        )?;
        let pixels =
            image::load_from_memory_with_format(&png, image::ImageFormat::Png)?.into_rgb8();
        Ok(Frame { metadata, pixels })
    }

    async fn wait_for_color(&mut self, color: Rgb<u8>) -> Result<(Frame, Region)> {
        timeout(WAIT, async {
            loop {
                let frame = self.screenshot().await?;
                if let Some(bounds) = frame.bounds(color) {
                    return Ok((frame, bounds));
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .with_context(|| format!("Firefox did not display fixture color {:?}", color.0))?
    }

    async fn input_reply(
        &mut self,
        frame: &Frame,
        name: &str,
        mut arguments: Value,
    ) -> Result<Value> {
        let data = arguments
            .as_object_mut()
            .context("Expected an input argument object")?;
        for field in ["session_id", "frame_id"] {
            ensure!(
                frame.metadata[field].is_string(),
                "Missing screenshot {field}"
            );
            data.insert(field.to_owned(), frame.metadata[field].clone());
        }
        Ok(self.tool_reply(name, arguments).await?["structuredContent"].clone())
    }

    async fn input(&mut self, frame: &Frame, name: &str, arguments: Value) -> Result<Value> {
        let result = self.input_reply(frame, name, arguments).await?;
        ensure!(
            result["status"] == "sent",
            "{name} was not dispatched: {result}"
        );
        Ok(result)
    }

    async fn click_color(&mut self, color: Rgb<u8>) -> Result<()> {
        let mut retries = 2;
        loop {
            let (frame, bounds) = self.wait_for_color(color).await?;
            let (x, y) = center(bounds);
            let reply = self
                .input_reply(&frame, "click", json!({"x":x,"y":y}))
                .await?;
            if reply["status"] == "sent" {
                return Ok(());
            }
            ensure!(
                retries > 0
                    && reply["input_dispatch"] == "not_dispatched"
                    && reply["recovery_frame"].is_object(),
                "Could not click fixture color {:?}: {reply}",
                color.0
            );
            // Firefox can paint a nearby field after the frame was delivered. Only a
            // definite target-area refusal allows another observed coordinate click.
            retries -= 1;
        }
    }

    async fn shortcut(&mut self, modifiers: &[&str], key: &str) -> Result<()> {
        let frame = self.screenshot().await?;
        let idempotency_key = format!("firefox-shortcut-{}", self.next_id);
        let result = self
            .input(
                &frame,
                "press_shortcut",
                json!({"modifiers":modifiers,"key":key,"idempotency_key":idempotency_key}),
            )
            .await
            .with_context(|| format!("Could not send Firefox shortcut {modifiers:?} + {key}"))?;
        assert_eq!(result["key_events_confirmed"], 1, "{result}");
        Ok(())
    }

    async fn finish(self) -> Result<()> {
        let Self {
            mut child, input, ..
        } = self;
        drop(input);
        ensure!(
            timeout(WAIT, child.wait()).await??.success(),
            "Adapter exited unsuccessfully"
        );
        Ok(())
    }
}

struct Frame {
    metadata: Value,
    pixels: RgbImage,
}

impl Frame {
    fn bounds(&self, color: Rgb<u8>) -> Option<Region> {
        let (mut left, mut top) = self.pixels.dimensions();
        let (mut right, mut bottom) = (0, 0);
        for (x, y, _) in self
            .pixels
            .enumerate_pixels()
            .filter(|(_, _, px)| **px == color)
        {
            left = left.min(x);
            right = right.max(x);
            top = top.min(y);
            bottom = bottom.max(y);
        }
        (left <= right && top <= bottom).then(|| Region {
            x: left,
            y: top,
            width: right - left + 1,
            height: bottom - top + 1,
        })
    }
}

fn center(bounds: Region) -> (u32, u32) {
    (bounds.x + bounds.width / 2, bounds.y + bounds.height / 2)
}

async fn expect_paste(
    observed: &mut mpsc::UnboundedReceiver<String>,
    expected: &str,
) -> Result<()> {
    let pasted = timeout(WAIT, observed.recv())
        .await
        .context("The scratch textarea did not report a paste")?
        .context("The fixture stopped observing the scratch textarea")?;
    assert_eq!(pasted, expected);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Firefox, Xvfb, a private runtime directory and the built desktop MCP executable"]
async fn native_firefox_selection_survives_copy_and_paste_over_stdio() -> Result<()> {
    let runtime = private_browser_runtime()?;
    let (observed, mut pasted) = mpsc::unbounded_channel();
    let fixture = Router::new()
        .route(
            "/",
            get(|| async {
                Html(include_str!(
                    "../../../../fixtures/firefox-copy-scratch.html"
                ))
            }),
        )
        .route(
            "/passage",
            get(|| async {
                Html(include_str!(
                    "../../../../fixtures/firefox-copy-passage.html"
                ))
            }),
        )
        .route(
            "/pasted",
            post(move |text: String| async move {
                let _ = observed.send(text);
                StatusCode::NO_CONTENT
            }),
        );
    let mut firefox =
        FirefoxFixture::start(&runtime, fixture, "Native Firefox copy scratch", false).await?;
    let screen = &firefox.x11.setup().roots[firefox.screen];
    let sharing = Sharing::open_virtual(
        Geometry {
            x: 0,
            y: 0,
            width: i32::from(screen.width_in_pixels),
            height: i32::from(screen.height_in_pixels),
        },
        true,
    )
    .await?;
    let sharing = Arc::new(sharing);
    let (controller, mut lease) = share_browser_fixture(sharing.clone())?;
    let watcher = tokio::spawn(async move {
        let generation = lease.generation;
        let reason = tokio::select! {
            biased;
            _ = lease.revoked() => return,
            stopped = sharing.watch_input(|signal| controller.activity(generation, signal)) => {
                stopped.map_or_else(|error| format!("X11 input monitoring ended: {error:#}"), str::to_owned)
            }
        };
        eprintln!("Firefox fixture input watcher ended: {reason}");
        controller.revoke(Some(generation), reason);
    });
    let mut adapter = Adapter::start().await?;
    adapter.tool("wait_for_control", json!({})).await?;
    let status = adapter.tool("desktop_status", json!({})).await?;
    let status = &status["structuredContent"];
    assert_eq!(status["control_state"], "agent_ready");
    assert_eq!(status["supports_drag"], true);
    assert_eq!(status["supports_keyboard_shortcuts"], true);

    adapter.click_color(SEED).await?;
    adapter.shortcut(&["ctrl"], "a").await?;
    adapter.shortcut(&["ctrl"], "c").await?;
    adapter.click_color(PASTE).await?;
    adapter.shortcut(&["ctrl"], "v").await?;
    expect_paste(&mut pasted, SENTINEL).await?;

    adapter.click_color(OPEN_PASSAGE).await?;
    let (frame, title) = adapter.wait_for_color(TITLE).await?;
    assert!(
        frame.bounds(FIRST_LINE).is_none(),
        "The passage should begin below the fold"
    );
    // Scroll over the page body so tab-loading chrome is outside the verified area.
    let (x, _) = center(title);
    let y = frame.pixels.height() / 2;
    adapter
        .input(
            &frame,
            "scroll",
            json!({"x":x,"y":y,"axis":"vertical","steps":14}),
        )
        .await?;

    let mut retries = 2;
    let (result, selected_height) = loop {
        let (frame, _) = adapter.wait_for_color(AFTER_PASSAGE).await?;
        let first = frame
            .bounds(FIRST_LINE)
            .context("The first line is outside the viewport after scrolling")?;
        let last = frame
            .bounds(LAST_LINE)
            .context("The last line is outside the viewport after scrolling")?;
        assert!(
            frame.bounds(HIGHLIGHT).is_none(),
            "The passage should start unselected"
        );
        let start = (first.x, center(first).1);
        let end = (last.x + last.width - 1, center(last).1);
        let result = adapter
            .input_reply(
                &frame,
                "drag",
                json!({
                    "start":{"x":start.0,"y":start.1}, "end":{"x":end.0,"y":end.1}
                }),
            )
            .await?;
        if result["status"] == "sent" {
            break (result, end.1 - start.1);
        }
        // Seeing the passage does not guarantee Firefox has finished painting after the scroll.
        // Reobserve both endpoints only if verification rejected before any pointer input.
        ensure!(
            retries > 0
                && result["status"] == "rejected_before_dispatch"
                && result["input_dispatch"] == "not_dispatched"
                && result["pointer_motion"] == "not_dispatched"
                && result["drag_motion"] == "not_dispatched"
                && result["drag_release"] == "not_dispatched"
                && result["recovery_frame"].is_object(),
            "Could not select the passage: {result}"
        );
        retries -= 1;
    };
    assert_eq!(result["input_dispatch"], "dispatched", "{result}");
    assert_eq!(result["drag_end_verified"], true, "{result}");
    assert_eq!(result["drag_release"], "dispatched", "{result}");
    let (_, highlight) = adapter.wait_for_color(HIGHLIGHT).await?;
    assert!(
        highlight.height > selected_height,
        "The selection should span all three lines"
    );
    adapter.shortcut(&["ctrl"], "c").await?;

    // Keep the passage open in its own tab while observing an actual paste in the scratch page.
    adapter.shortcut(&["ctrl", "shift"], "tab").await?;
    adapter.click_color(PASTE).await?;
    adapter.shortcut(&["ctrl"], "a").await?;
    adapter.shortcut(&["ctrl"], "v").await?;
    expect_paste(&mut pasted, PASSAGE).await?;
    adapter.shortcut(&["ctrl"], "tab").await?;
    let (_, returned_highlight) = adapter.wait_for_color(HIGHLIGHT).await?;
    assert_eq!(
        returned_highlight, highlight,
        "The original Firefox selection changed"
    );

    adapter.finish().await?;
    firefox.browser.kill().await?;
    watcher.abort();
    Ok(())
}
