use std::{
    env, io,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
};

use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::sleep,
};
use x11rb_async::{
    connection::Connection as _,
    protocol::{
        Event,
        xproto::{self, ConnectionExt as _},
    },
    rust_connection::RustConnection,
};

use super::*;
use crate::input::InputPace;

const PANEL: &str = "DESKTOP_MCP_KEY_HOLD_TEST_PANEL";
const BINARY: &str = "DESKTOP_MCP_KEY_HOLD_TEST_BINARY";
const TEST: &str = "desktop::key_holds::tests::key_holds_on_virtual_display";

struct Adapter {
    child: Child,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    id: u64,
}

impl Adapter {
    async fn start(binary: &Path, runtime: &Path) -> Result<Self> {
        let mut child = Command::new(binary)
            .arg("--desktop-mcp")
            .env("XDG_RUNTIME_DIR", runtime)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut adapter = Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()).lines(),
            child,
            id: 0,
        };
        let init = adapter
            .request(
                "initialize",
                json!({
                    "protocolVersion":"2025-11-25", "capabilities":{},
                    "clientInfo":{"name":"key-hold-test","version":"1"}
                }),
            )
            .await?;
        assert_eq!(init["serverInfo"]["name"], "linux-desktop-mcp");
        adapter
            .send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await?;
        Ok(adapter)
    }

    async fn send(&mut self, message: Value) -> Result<()> {
        self.input
            .write_all(format!("{message}\n").as_bytes())
            .await?;
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.id += 1;
        let id = self.id;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        while let Some(line) = timeout(Duration::from_secs(8), self.output.next_line()).await?? {
            let response: Value = serde_json::from_str(&line)?;
            if response["id"] == id {
                ensure!(
                    response.get("error").is_none(),
                    "Unexpected MCP error: {response}"
                );
                return Ok(response["result"].clone());
            }
        }
        anyhow::bail!("Adapter closed before replying to {method}")
    }

    async fn tool(&mut self, name: &str, args: Value) -> Result<Value> {
        self.request("tools/call", json!({"name":name,"arguments":args}))
            .await
    }

    async fn screenshot(&mut self) -> Result<Value> {
        let reply = self.tool("screenshot", json!({})).await?;
        ensure!(
            reply["isError"] != true,
            "Could not get screenshot: {reply}"
        );
        Ok(serde_json::from_str(
            reply["content"][1]["text"]
                .as_str()
                .context("No screenshot metadata")?,
        )?)
    }

    async fn close(self) -> Result<()> {
        let Self {
            mut child,
            input,
            output,
            ..
        } = self;
        drop(input);
        drop(output);
        ensure!(
            timeout(Duration::from_secs(5), child.wait())
                .await??
                .success(),
            "Adapter exited uncleanly"
        );
        Ok(())
    }
}

async fn fixture() -> Result<()> {
    let controller = Arc::new(Controller::new());
    let socket = bridge::Socket::bind()?;
    let server = {
        let controller = controller.clone();
        tokio::spawn(async move { socket.serve(controller).await })
    };
    let mut generation = 0;
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        match line.as_str() {
            "grant" => {
                let sharing = x11::Sharing::open_virtual(
                    x11::Geometry {
                        x: 0,
                        y: 0,
                        width: 800,
                        height: 600,
                    },
                    true,
                )
                .await?;
                generation = controller
                    .begin(InputPace::Immediate)
                    .context("Could not begin sharing")?
                    .generation;
                controller.publish_sharing(
                    generation,
                    Session::X11(Arc::new(sharing)),
                    "isolated display",
                );
                controller.activity(generation, "idle");
            }
            "local" => controller.activity(generation, "held"),
            "idle" => controller.activity(generation, "idle"),
            "revoke" => controller.revoke(Some(generation), "Test revoked sharing"),
            "settled" => controller.wait_for_key_hold_cleanup().await,
            _ => anyhow::bail!("Unknown fixture command {line}"),
        }
        println!("Fixture acknowledged {line}");
    }
    controller.revoke(None, "Test shutdown");
    controller.wait_for_key_hold_cleanup().await;
    server.abort();
    Ok(())
}

async fn fixture_command(
    input: &mut ChildStdin,
    output: &mut Lines<BufReader<ChildStdout>>,
    command: &str,
) -> Result<()> {
    input.write_all(format!("{command}\n").as_bytes()).await?;
    let expected = format!("Fixture acknowledged {command}");
    timeout(Duration::from_secs(5), async {
        while let Some(line) = output.next_line().await? {
            if line.contains(&expected) {
                return Ok(());
            }
        }
        Err(io::Error::other(format!(
            "Panel did not acknowledge {command}"
        )))
    })
    .await
    .with_context(|| format!("Panel did not acknowledge {command}"))??;
    Ok(())
}

async fn window(connection: &RustConnection, root: u32, x: i16) -> Result<u32> {
    let window = connection.generate_id().await?;
    connection
        .create_window(
            0,
            window,
            root,
            x,
            20,
            200,
            200,
            0,
            xproto::WindowClass::INPUT_OUTPUT,
            0,
            &xproto::CreateWindowAux::new()
                .event_mask(xproto::EventMask::KEY_PRESS | xproto::EventMask::KEY_RELEASE),
        )
        .await?
        .check()
        .await?;
    connection.map_window(window).await?.check().await?;
    Ok(window)
}

async fn focus(connection: &RustConnection, window: u32) -> Result<()> {
    connection
        .set_input_focus(xproto::InputFocus::PARENT, window, 0u32)
        .await?
        .check()
        .await?;
    Ok(())
}

async fn keys(connection: &RustConnection, count: u32) -> Result<()> {
    timeout(Duration::from_secs(2), async {
        loop {
            let actual: u32 = connection
                .query_keymap()
                .await?
                .reply()
                .await?
                .keys
                .iter()
                .map(|mask| mask.count_ones())
                .sum();
            if actual == count {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .with_context(|| format!("Expected {count} keys down on the X server"))??;
    Ok(())
}

async fn request_down(adapter: &mut Adapter, key: &str, ms: u32) -> Result<KeyDown> {
    let frame = adapter.screenshot().await?;
    Ok(serde_json::from_value(json!({
        "session_id": frame["session_id"], "frame_id": frame["frame_id"],
        "key": key, "max_hold_ms": ms, "request_id": Uuid::new_v4()
    }))?)
}

async fn down(adapter: &mut Adapter, request: &KeyDown) -> Result<Value> {
    Ok(adapter
        .tool("key_down", serde_json::to_value(request)?)
        .await?["structuredContent"]
        .clone())
}

async fn up(adapter: &mut Adapter, request: &KeyDown, held: &Value) -> Result<Value> {
    let reply = adapter
        .tool(
            "key_up",
            json!({"session_id":request.session_id,"hold_id":held["hold_id"]}),
        )
        .await?;
    Ok(reply["structuredContent"].clone())
}

#[tokio::test]
#[ignore = "uses two stdio adapters and an isolated Xvfb display"]
async fn key_holds_on_virtual_display() -> Result<()> {
    ensure!(
        env::var("DESKTOP_MCP_XVFB_DISPLAY")
            .is_ok_and(|name| env::var("DISPLAY").as_deref() == Ok(&name)),
        "Use a dedicated Xvfb server with DESKTOP_MCP_XVFB_DISPLAY set to DISPLAY"
    );
    if env::var_os(PANEL).is_some() {
        return fixture().await;
    }
    let binary = PathBuf::from(
        env::var_os(BINARY).context("Set the path to the freshly built desktop adapter")?,
    );
    let runtime = env::temp_dir().join(format!("desktop-mcp-holds-{}", Uuid::new_v4()));
    std::fs::DirBuilder::new().mode(0o700).create(&runtime)?;
    let (connection, screen, driver) = RustConnection::connect(None).await?;
    let driver = tokio::spawn(driver);
    let root = connection.setup().roots[screen].root;
    let first = window(&connection, root, 20).await?;
    let second = window(&connection, root, 240).await?;
    focus(&connection, first).await?;

    let mut panel = Command::new(env::current_exe()?)
        .args(["--exact", TEST, "--ignored", "--nocapture"])
        .env(PANEL, "1")
        .env("XDG_RUNTIME_DIR", &runtime)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut panel_input = panel.stdin.take().unwrap();
    let mut panel_output = BufReader::new(panel.stdout.take().unwrap()).lines();
    fixture_command(&mut panel_input, &mut panel_output, "grant").await?;
    let mut owner = Adapter::start(&binary, &runtime).await?;
    let mut stranger = Adapter::start(&binary, &runtime).await?;
    let status = owner.tool("desktop_status", json!({})).await?;
    assert_eq!(status["structuredContent"]["supports_key_holds"], true);

    let press = request_down(&mut owner, "left", 5_000).await?;
    let held = down(&mut owner, &press).await?;
    assert_eq!(held["status"], "held", "{held}");
    keys(&connection, 1).await?;
    assert_eq!(held, down(&mut owner, &press).await?);
    assert_eq!(
        up(&mut stranger, &press, &held).await?["status"],
        "rejected_before_dispatch"
    );
    let extra = request_down(&mut stranger, "right", 5_000).await?;
    let foreign = down(&mut stranger, &extra).await?;
    assert!(
        foreign["message"]
            .as_str()
            .unwrap()
            .contains("Another MCP connection")
    );
    let ordinary = stranger
        .tool(
            "press_key",
            json!({"session_id":extra.session_id,"frame_id":extra.frame_id,"key":"enter"}),
        )
        .await?;
    let ordinary = &ordinary["structuredContent"];
    assert_eq!(ordinary["status"], "rejected_before_dispatch");
    assert_eq!(ordinary["control_state"], "agent_ready");
    assert_eq!(
        ordinary["control_revision"],
        status["structuredContent"]["control_revision"]
            .as_u64()
            .unwrap()
    );
    assert_eq!(ordinary["fresh_observation_required"], false);
    let held_extra = down(&mut owner, &extra).await?;
    assert_eq!(held_extra["status"], "held", "{held_extra}");
    keys(&connection, 2).await?;
    assert_eq!(up(&mut owner, &press, &held).await?["status"], "released");
    keys(&connection, 1).await?;
    assert_eq!(
        up(&mut owner, &press, &held).await?["status"],
        "rejected_before_dispatch"
    );
    assert_eq!(
        up(&mut owner, &extra, &held_extra).await?["status"],
        "released"
    );
    keys(&connection, 0).await?;
    assert_eq!(
        down(&mut owner, &press).await?["status"],
        "rejected_before_dispatch"
    );

    let expiring = request_down(&mut owner, "left", 500).await?;
    let held = down(&mut owner, &expiring).await?;
    assert_eq!(held["status"], "held", "{held}");
    let later = request_down(&mut owner, "right", 5_000).await?;
    assert_eq!(down(&mut owner, &later).await?["status"], "held");
    keys(&connection, 2).await?;
    keys(&connection, 0).await?;
    fixture_command(&mut panel_input, &mut panel_output, "settled").await?;
    assert!(up(&mut owner, &expiring, &held).await?["status"] != "released");

    let transient = request_down(&mut owner, "left", 5_000).await?;
    assert_eq!(down(&mut owner, &transient).await?["status"], "held");
    connection.grab_server().await?.check().await?;
    focus(&connection, second).await?;
    focus(&connection, first).await?;
    connection.ungrab_server().await?.check().await?;
    keys(&connection, 0).await?;
    fixture_command(&mut panel_input, &mut panel_output, "settled").await?;

    let local = request_down(&mut owner, "left", 5_000).await?;
    assert_eq!(down(&mut owner, &local).await?["status"], "held");
    fixture_command(&mut panel_input, &mut panel_output, "local").await?;
    keys(&connection, 0).await?;
    fixture_command(&mut panel_input, &mut panel_output, "settled").await?;
    fixture_command(&mut panel_input, &mut panel_output, "idle").await?;
    assert_eq!(
        down(&mut owner, &local).await?["status"],
        "rejected_before_dispatch"
    );

    let active = request_down(&mut owner, "shift", 5_000).await?;
    assert_eq!(down(&mut owner, &active).await?["status"], "held");
    let pending = request_down(&mut owner, "7", 5_000).await?;
    connection.grab_server().await?.check().await?;
    owner.id += 1;
    let id = owner.id;
    owner
        .send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
        "params":{"name":"key_down","arguments":pending}}))
        .await?;
    sleep(Duration::from_millis(50)).await;
    owner
        .send(json!({"jsonrpc":"2.0","method":"notifications/cancelled",
        "params":{"requestId":id,"reason":"Verify that cancellation releases active keys"}}))
        .await?;
    sleep(Duration::from_millis(50)).await;
    connection.ungrab_server().await?.check().await?;
    keys(&connection, 0).await?;
    fixture_command(&mut panel_input, &mut panel_output, "settled").await?;

    while connection.poll_for_event()?.is_some() {}
    let a = request_down(&mut owner, "shift", 5_000).await?;
    assert_eq!(down(&mut owner, &a).await?["status"], "held");
    let b = request_down(&mut owner, "a", 5_000).await?;
    assert_eq!(down(&mut owner, &b).await?["status"], "held");
    let mut pressed = Vec::new();
    while let Some(event) = connection.poll_for_event()? {
        if let Event::KeyPress(event) = event {
            pressed.push((event.detail, event.state));
        }
    }
    assert_eq!(pressed.len(), 2);
    assert_eq!(u16::from(pressed[1].1 & xproto::KeyButMask::SHIFT), 1);
    owner.close().await?;
    keys(&connection, 0).await?;
    let mut released = Vec::new();
    while let Some(event) = connection.poll_for_event()? {
        if let Event::KeyRelease(event) = event {
            released.push(event.detail);
        }
    }
    assert_eq!(
        released,
        pressed
            .into_iter()
            .rev()
            .map(|(code, _)| code)
            .collect::<Vec<_>>()
    );
    fixture_command(&mut panel_input, &mut panel_output, "settled").await?;

    let revoked = request_down(&mut stranger, "left", 5_000).await?;
    assert_eq!(down(&mut stranger, &revoked).await?["status"], "held");
    fixture_command(&mut panel_input, &mut panel_output, "revoke").await?;
    keys(&connection, 0).await?;
    fixture_command(&mut panel_input, &mut panel_output, "settled").await?;
    fixture_command(&mut panel_input, &mut panel_output, "grant").await?;
    assert_eq!(
        down(&mut stranger, &revoked).await?["status"],
        "rejected_before_dispatch"
    );

    let crashed = request_down(&mut stranger, "left", 5_000).await?;
    assert_eq!(down(&mut stranger, &crashed).await?["status"], "held");
    panel.start_kill()?;
    panel.wait().await?;
    keys(&connection, 0).await?;
    stranger.close().await?;
    driver.abort();
    std::fs::remove_dir_all(runtime)?;
    Ok(())
}
