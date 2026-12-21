use std::sync::atomic::Ordering;

use x11rb_async::{
    protocol::xproto::{self, ConnectionExt as _},
    rust_connection::RustConnection,
};

use super::*;
use crate::observation::{CAPTURE_CALLS, MODEL_CALLS};

async fn atom(x11: &RustConnection, name: &[u8]) -> Result<xproto::Atom> {
    Ok(x11.intern_atom(false, name).await?.reply().await?.atom)
}

async fn create_client(
    x11: &RustConnection,
    root: &xproto::Screen,
    name: &str,
    (x, y, width, height): (i16, i16, u16, u16),
) -> Result<xproto::Window> {
    let xid = x11.generate_id().await?;
    x11.create_window(
        0,
        xid,
        root.root,
        x,
        y,
        width,
        height,
        0,
        xproto::WindowClass::INPUT_OUTPUT,
        0,
        &xproto::CreateWindowAux::new().background_pixel(root.white_pixel),
    )
    .await?
    .check()
    .await?;
    let wm_class = format!("fixture\0{name}\0");
    x11.change_property(
        xproto::PropMode::REPLACE,
        xid,
        xproto::AtomEnum::WM_CLASS,
        xproto::AtomEnum::STRING,
        8,
        wm_class.len().try_into()?,
        wm_class.as_bytes(),
    )
    .await?
    .check()
    .await?;
    Ok(xid)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a private Xvfb server, session bus and runtime directory"]
async fn workflow_focus_context_binds_only_the_native_focused_client() -> Result<()> {
    use super::super::{focus, request};
    use crate::desktop::{Request, focus_context::WindowMatch};

    private_browser_runtime()?;
    let (x11, screen, drive) = RustConnection::connect(None).await?;
    tokio::spawn(drive);
    let root = &x11.setup().roots[screen];
    let active = atom(&x11, b"_NET_ACTIVE_WINDOW").await?;
    let title_atom = atom(&x11, b"_NET_WM_NAME").await?;
    let utf8 = atom(&x11, b"UTF8_STRING").await?;
    let first = create_client(&x11, root, "FixtureEditor", (60, 60, 120, 110)).await?;
    let other = create_client(&x11, root, "FixtureEditor", (200, 200, 120, 110)).await?;
    let clipped = create_client(&x11, root, "FixtureEditor", (-40, 30, 200, 150)).await?;
    for (xid, title) in [
        (first, "Résumé one"),
        (other, "Other page"),
        (clipped, "Résumé three"),
    ] {
        x11.change_property(
            xproto::PropMode::REPLACE,
            xid,
            title_atom,
            utf8,
            8,
            title.len().try_into()?,
            title.as_bytes(),
        )
        .await?
        .check()
        .await?;
        x11.map_window(xid).await?.check().await?;
    }
    let sharing = Sharing::open_virtual(
        Geometry {
            x: 0,
            y: 0,
            width: i32::from(root.width_in_pixels),
            height: i32::from(root.height_in_pixels),
        },
        true,
    )
    .await?;
    let (controller, lease) = share_browser_fixture(Arc::new(sharing))?;
    controller.activity(lease.generation, "idle");
    let status = request(Request::Status).await?;
    assert_eq!(status["control_state"], "agent_ready");
    let session_id = status["session_id"]
        .as_str()
        .context("missing sharing session")?;
    let observe = |app: &str| {
        request(Request::FocusContext {
            session_id: session_id.to_owned(),
            control: None,
            report_mismatch: None,
            keyboard_frame_id: None,
            window: WindowMatch {
                app: Some(app.to_owned()),
                title_contains: Some("RÉSUMÉ".to_owned()),
            },
        })
    };
    let before = (
        CAPTURE_CALLS.load(Ordering::Relaxed),
        MODEL_CALLS.load(Ordering::Relaxed),
    );

    focus(&x11, root.root, active, first).await?;
    let matched = observe("FixtureEditor").await?;
    assert_eq!(matched["status"], "ok", "{matched}");
    assert!(matched["keyboard_frame_id"].as_str().is_some());
    assert!(!matched.to_string().contains("FixtureEditor"));
    assert!(!matched.to_string().contains("Résumé"));
    assert_eq!(observe("fixtureeditor").await?["status"], "ok");
    assert_eq!(observe("FixtureViewer").await?, json!({"status":"miss"}));

    // A window manager hint alone cannot authorize keys for a different client.
    x11.set_input_focus(xproto::InputFocus::PARENT, other, 0u32)
        .await?
        .check()
        .await?;
    assert_eq!(observe("FixtureEditor").await?, json!({"status":"miss"}));
    focus(&x11, root.root, active, other).await?;
    assert_eq!(observe("FixtureEditor").await?, json!({"status":"miss"}));
    let mut client = Adapter::start().await?;
    let reply = client.tool_reply("desktop_steps", json!({
        "request_id":"switch-using-a-stale-title","session_id":session_id,
        "steps":[
            {"op":"wait","window":{"app":"FixtureEditor","title_contains":"Résumé"},"mode":"switch","timeout_ms":3500},
            {"op":"key","key":"enter"}
        ],
    })).await?;
    let result = &reply["structuredContent"];
    assert_eq!(result["status"], "stopped", "{result}");
    assert_eq!(result["steps"].as_array().unwrap().len(), 1);
    let first = &result["steps"][0];
    assert_eq!(first["status"], "window_mismatch", "{result}");
    assert_eq!(first["reason_code"], "title_mismatch");
    assert_eq!(first["observed_app"], "FixtureEditor");
    assert!(first["elapsed_ms"].as_u64().unwrap() < 3500);
    assert!(first.get("managed_window_id").is_none());
    assert!(!result.to_string().contains("Other page"));
    let ready = client
        .tool(
            "desktop_steps",
            json!({
                "request_id":"switch-by-app","session_id":session_id,
                "steps":[{"op":"wait","window":{"app":"FixtureEditor"},"mode":"switch"}],
            }),
        )
        .await?;
    assert_eq!(ready["structuredContent"]["steps"][0]["status"], "ok");
    assert!(ready["structuredContent"]["keyboard_frame_id"].is_string());
    client.finish().await?;
    focus(&x11, root.root, active, clipped).await?;
    assert_eq!(observe("FixtureEditor").await?, json!({"status":"miss"}));

    controller.revoke(Some(lease.generation), "Finished test sharing");
    assert_eq!(observe("FixtureEditor").await?["status"], "unavailable");
    assert_eq!(
        before,
        (
            CAPTURE_CALLS.load(Ordering::Relaxed),
            MODEL_CALLS.load(Ordering::Relaxed),
        )
    );
    Ok(())
}

// Opening menus and moving over thumbnails can change the live shell layout.
// Model a client following the stale-ref response once, after observing again.
async fn click_shell_item(
    adapter: &mut Adapter,
    session: &Value,
    initial: &Value,
) -> Result<Value> {
    let args = |item: &Value| json!({"session_id":session,"target_ref":item["ref"]});
    let first = adapter
        .tool_reply("click_accessible", args(initial))
        .await?;
    if first["isError"] != true {
        return Ok(first);
    }
    let failure = &first["structuredContent"];
    ensure!(
        failure["status"] == "stale_ref"
            && failure["input_dispatch"] == "not_dispatched"
            && failure["next_action"]
                .as_str()
                .is_some_and(|s| s.contains("inspect_desktop")),
        "Cannot retry shell click for {}: {failure}",
        initial["name"]
    );
    let observed = adapter.tool("inspect_desktop", json!({})).await?;
    let data = &observed["structuredContent"];
    ensure!(&data["session_id"] == session, "Sharing session changed");
    let matches: Vec<_> = data["panel_items"]
        .as_array()
        .context("missing panel items")?
        .iter()
        .filter(|item| {
            ["role", "name", "window_count"]
                .iter()
                .all(|key| item[key] == initial[key])
        })
        .collect();
    let [same] = matches.as_slice() else {
        anyhow::bail!(
            "Cannot identify {} uniquely after fresh inspection",
            initial["name"]
        );
    };
    adapter
        .tool("click_accessible", args(same))
        .await
        .with_context(|| format!("Fresh reference for {} failed", initial["name"]))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a private Xvfb server, session bus and runtime directory"]
async fn desktop_overview_lists_visible_windows_over_stdio() -> Result<()> {
    private_browser_runtime()?;
    let (x11, screen, drive) = RustConnection::connect(None).await?;
    tokio::spawn(drive);
    let root = &x11.setup().roots[screen];
    let size = (root.width_in_pixels, root.height_in_pixels);
    ensure!(
        size.0 >= 640 && size.1 >= 480,
        "Use a 640×480 or larger Xvfb"
    );
    let outside_x = i16::try_from(size.0)?.saturating_add(10);
    let outside = create_client(
        &x11,
        root,
        "PrivateOutsideOutput",
        (outside_x, 40, 100, 100),
    )
    .await?;
    let covered = create_client(&x11, root, "PrivateCovered", (30, 45, 80, 60)).await?;
    let partial = create_client(&x11, root, "PartialFixture", (-40, 30, 200, 150)).await?;
    let front = create_client(&x11, root, "FrontFixture", (80, 60, 120, 110)).await?;
    let minimized = create_client(&x11, root, "PrivateMinimized", (400, 40, 200, 200)).await?;
    let stack = [outside, covered, partial, front, minimized];
    for window in &stack[..4] {
        x11.map_window(*window).await?.check().await?;
    }

    let hidden = atom(&x11, b"_NET_WM_STATE_HIDDEN").await?;
    let max_vert = atom(&x11, b"_NET_WM_STATE_MAXIMIZED_VERT").await?;
    let max_horz = atom(&x11, b"_NET_WM_STATE_MAXIMIZED_HORZ").await?;
    let state_atom = atom(&x11, b"_NET_WM_STATE").await?;
    for (window, states) in [
        (minimized, &[hidden][..]),
        (front, &[max_vert, max_horz][..]),
    ] {
        let bytes: Vec<_> = states
            .iter()
            .flat_map(|state| state.to_ne_bytes())
            .collect();
        x11.change_property(
            xproto::PropMode::REPLACE,
            window,
            state_atom,
            xproto::AtomEnum::ATOM,
            32,
            states.len().try_into()?,
            &bytes,
        )
        .await?
        .check()
        .await?;
    }
    let bytes: Vec<_> = stack
        .iter()
        .flat_map(|window| window.to_ne_bytes())
        .collect();
    x11.change_property(
        xproto::PropMode::REPLACE,
        root.root,
        atom(&x11, b"_NET_CLIENT_LIST_STACKING").await?,
        xproto::AtomEnum::WINDOW,
        32,
        stack.len().try_into()?,
        &bytes,
    )
    .await?
    .check()
    .await?;
    let active = atom(&x11, b"_NET_ACTIVE_WINDOW").await?;
    super::super::focus(&x11, root.root, active, front).await?;

    let sharing = Sharing::open_virtual(
        Geometry {
            x: 0,
            y: 0,
            width: i32::from(size.0),
            height: i32::from(size.1),
        },
        false,
    )
    .await?;
    let (controller, lease) = share_browser_fixture(Arc::new(sharing))?;
    let mut adapter = Adapter::start().await?;
    let before = || {
        (
            CAPTURE_CALLS.load(Ordering::Relaxed),
            MODEL_CALLS.load(Ordering::Relaxed),
        )
    };
    let initial_calls = before();
    let status = adapter.tool("desktop_status", json!({})).await?;
    assert_eq!(
        status["structuredContent"]["supports_desktop_inspection"], true,
        "{status}"
    );
    let result = adapter.tool("inspect_desktop", json!({})).await?;
    let response = &result["structuredContent"];
    assert_eq!(response["status"], "ok", "{response}");
    assert_eq!(
        response["display"]["size_px"],
        json!([size.0, size.1]),
        "{response}"
    );
    assert_eq!(response["coverage"], "partial", "{response}");
    assert!(
        response["panel_items"]
            .as_array()
            .is_some_and(Vec::is_empty)
    );
    assert!(
        response["minimized_windows"]
            .as_array()
            .is_some_and(Vec::is_empty)
    );
    let windows = response["windows"]
        .as_array()
        .context("missing window list")?;
    assert_eq!(windows.len(), 2, "{response}");
    assert_eq!(windows[0]["app"], "FrontFixture", "{response}");
    assert_eq!(windows[0]["focused"], true, "{response}");
    assert_eq!(windows[0]["state"], "maximized", "{response}");
    assert_eq!(windows[0]["visibility"], "fully_visible", "{response}");
    assert_eq!(windows[0]["size_px"], json!([120, 110]), "{response}");
    assert_eq!(windows[1]["app"], "PartialFixture", "{response}");
    assert_eq!(windows[1]["focused"], false, "{response}");
    assert_eq!(windows[1]["state"], "normal", "{response}");
    assert_eq!(windows[1]["visibility"], "partially_visible", "{response}");
    assert_eq!(windows[1]["size_px"], json!([200, 150]), "{response}");
    assert_eq!(
        windows[1]["shared_bounds_px"],
        json!({"x":0,"y":30,"width":160,"height":150}),
        "{response}"
    );
    assert!(!result.to_string().contains("Private"));
    assert!(
        result["content"]
            .as_array()
            .unwrap()
            .iter()
            .all(|block| block["type"] == "text")
    );

    let overlay = create_client(&x11, root, "PrivateOverlay", (90, 75, 120, 90)).await?;
    x11.map_window(overlay).await?.check().await?;
    let result = adapter.tool("inspect_desktop", json!({})).await?;
    let response = &result["structuredContent"];
    assert_eq!(
        response["windows"][0]["visibility"], "partially_visible",
        "{response}"
    );
    assert!(!result.to_string().contains("Private"));

    controller.revoke(Some(lease.generation), "Finished test sharing");
    let result = adapter.tool_reply("inspect_desktop", json!({})).await?;
    assert_ne!(result["structuredContent"]["status"], "ok", "{result}");
    assert!(!result.to_string().contains("Fixture"));
    assert_eq!(
        before(),
        initial_calls,
        "overview invoked capture or a model"
    );
    adapter.finish().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Cinnamon, its desktop overview extension and a private Xvfb/DBus session"]
async fn cinnamon_overview_opens_menu_and_restores_minimized_window_over_stdio() -> Result<()> {
    private_browser_runtime()?;
    ensure!(
        std::env::var("DESKTOP_MCP_TEST_CINNAMON").as_deref() == Ok("1"),
        "Start a private Cinnamon session with scripts/test-cinnamon-overview.sh"
    );
    let (x11, screen, drive) = RustConnection::connect(None).await?;
    tokio::spawn(drive);
    let root = &x11.setup().roots[screen];
    let mut editor = Command::new("/usr/bin/python3")
        .args([
            "-I",
            "-c",
            r#"
import gi, sys
gi.require_version("Gtk", "3.0")
gi.require_version("GdkX11", "3.0")
from gi.repository import GdkX11, GLib, Gtk
def make_window(title, x, y):
    window = Gtk.Window(title=title)
    window.set_wmclass("desktop-mcp-qa-editor", "DesktopMcpQaEditor")
    window.set_default_size(360, 140)
    window.move(x, y)
    field = Gtk.Entry()
    field.get_accessible().set_name("Recipient")
    window.add(field)
    window.show_all()
    window.get_display().sync()
    return window
first = make_window("Restored Editor", 620, 80)
second = None
def command(source, condition):
    global second
    action = sys.stdin.readline().strip()
    if action == "minimize":
        first.iconify()
    elif action == "second":
        second = make_window("Other Editor", 600, 110)
        second.present()
        second.get_display().sync()
        print(second.get_window().get_xid(), flush=True)
    return True
GLib.io_add_watch(sys.stdin, GLib.IO_IN, command)
print(first.get_window().get_xid(), flush=True)
Gtk.main()
"#,
        ])
        .env("NO_AT_BRIDGE", "0")
        .env("GDK_BACKEND", "x11")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut replies = BufReader::new(editor.stdout.take().context("missing GTK output")?).lines();
    let xid = timeout(WAIT, replies.next_line())
        .await??
        .context("missing GTK window ID")?
        .parse::<xproto::Window>()?;
    let state_atom = atom(&x11, b"_NET_WM_STATE").await?;
    let hidden_atom = atom(&x11, b"_NET_WM_STATE_HIDDEN").await?;
    let active_atom = atom(&x11, b"_NET_ACTIVE_WINDOW").await?;
    let is_minimized = || async {
        let state = x11
            .get_property(false, xid, state_atom, xproto::AtomEnum::ATOM, 0, 24)
            .await?
            .reply()
            .await?;
        Ok::<_, anyhow::Error>(
            state
                .value32()
                .is_some_and(|mut states| states.any(|s| s == hidden_atom)),
        )
    };
    let focused_window = || async {
        let active = x11
            .get_property(
                false,
                root.root,
                active_atom,
                xproto::AtomEnum::WINDOW,
                0,
                1,
            )
            .await?
            .reply()
            .await?;
        Ok::<_, anyhow::Error>(active.value32().and_then(|mut ids| ids.next()))
    };
    let is_focused = || async { Ok::<_, anyhow::Error>(focused_window().await? == Some(xid)) };
    timeout(WAIT, async {
        while !is_focused().await? {
            sleep(Duration::from_millis(50)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    editor
        .stdin
        .as_mut()
        .context("missing GTK stdin")?
        .write_all(b"minimize\n")
        .await?;
    timeout(WAIT, async {
        while !is_minimized().await? {
            sleep(Duration::from_millis(50)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    let sharing = Sharing::open_virtual(
        Geometry {
            x: 0,
            y: 0,
            width: root.width_in_pixels.into(),
            height: root.height_in_pixels.into(),
        },
        true,
    )
    .await?;
    let (controller, lease) = share_browser_fixture(Arc::new(sharing))?;
    controller.activity(lease.generation, "idle");
    let mut adapter = Adapter::start().await?;
    let tool_start = adapter.next_id;
    let started = std::time::Instant::now();
    let calls = || {
        (
            CAPTURE_CALLS.load(Ordering::Relaxed),
            MODEL_CALLS.load(Ordering::Relaxed),
        )
    };
    let initial_calls = calls();
    let mut overview = adapter.tool("inspect_desktop", json!({})).await?;
    let minimized = timeout(WAIT, async {
        loop {
            let data = &overview["structuredContent"];
            if let Some(window) = data["minimized_windows"].as_array().and_then(|windows| {
                windows.iter().find(|window| {
                    window["app"].as_str().is_some_and(|name| {
                        name.eq_ignore_ascii_case("DesktopMcpQaEditor")
                            || name == "Desktop MCP QA Editor"
                    })
                })
            }) {
                return Ok::<_, anyhow::Error>((data["session_id"].clone(), window.clone()));
            }
            sleep(Duration::from_millis(100)).await;
            overview = adapter.tool("inspect_desktop", json!({})).await?;
        }
    })
    .await
    .with_context(|| format!("Cinnamon did not expose a restore reference: {overview}"))??;
    let (session_id, minimized) = minimized;
    assert_eq!(minimized["state"], "minimized");
    assert_eq!(minimized["visibility"], "not_visible");
    assert_eq!(minimized["shared_bounds_px"], Value::Null);
    assert!(minimized["taskbar_ref"].is_string(), "{minimized}");
    if let Some(client) = std::env::var_os("DESKTOP_MCP_TEST_RESTORE_CLIENT") {
        // A separate MCP client gets only the user goal. X11 independently
        // checks its result below, and the same capture counters cover both paths.
        let mut child = Command::new(client)
            .arg("Bring my minimized editor back to the foreground and leave it there.")
            .kill_on_drop(true)
            .spawn()?;
        ensure!(
            timeout(Duration::from_secs(150), child.wait())
                .await??
                .success(),
            "External MCP client failed the restore task"
        );
    } else {
        let restored = adapter
            .tool(
                "click_accessible",
                json!({"session_id":session_id,"target_ref":minimized["taskbar_ref"]}),
            )
            .await?;
        assert_eq!(
            restored["structuredContent"]["input_dispatch"], "dispatched",
            "{restored}"
        );
    }
    timeout(WAIT, async {
        while is_minimized().await? || !is_focused().await? {
            sleep(Duration::from_millis(50)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("X11 window state did not confirm the intended app was restored and focused")??;
    let stale = adapter
        .tool_reply(
            "click_accessible",
            json!({"session_id":session_id,"target_ref":minimized["taskbar_ref"]}),
        )
        .await?;
    assert_eq!(
        stale["structuredContent"]["input_dispatch"], "not_dispatched",
        "{stale}"
    );
    assert!(
        stale["structuredContent"]["next_action"]
            .as_str()
            .is_some_and(|step| step.contains("inspect_desktop")),
        "{stale}"
    );
    assert!(
        !is_minimized().await?,
        "stale ref minimized the restored app"
    );

    // Cinnamon wraps the GTK client in a frame with invisible resize borders.
    // The accessible window describes only its visible decorations.
    let inspection = adapter
        .tool("inspect_window", json!({"query":"Recipient"}))
        .await?;
    assert!(
        inspection["structuredContent"]["nodes"]
            .as_array()
            .is_some_and(|nodes| nodes
                .iter()
                .any(|node| node["name"] == "Recipient" && node["role"] == "text_field")),
        "{inspection}"
    );

    editor
        .stdin
        .as_mut()
        .context("missing GTK stdin")?
        .write_all(b"second\n")
        .await?;
    let second = timeout(WAIT, replies.next_line())
        .await??
        .context("missing second GTK window ID")?
        .parse::<xproto::Window>()?;
    timeout(WAIT, async {
        while focused_window().await? != Some(second) {
            sleep(Duration::from_millis(50)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("the second fixture window never gained focus")??;

    let mut groups = adapter.tool("inspect_desktop", json!({})).await?;
    let group = timeout(WAIT, async {
        loop {
            let data = &groups["structuredContent"];
            if let Some(item) = data["panel_items"].as_array().and_then(|items| {
                items.iter().find(|item| {
                    item["role"] == "taskbar_group"
                        && item["name"] == "Desktop MCP QA Editor"
                        && item["window_count"] == 2
                })
            }) {
                return Ok::<_, anyhow::Error>(item.clone());
            }
            sleep(Duration::from_millis(100)).await;
            groups = adapter.tool("inspect_desktop", json!({})).await?;
        }
    })
    .await
    .with_context(|| format!("no taskbar group for both fixture windows: {groups}"))??;
    assert!(!groups.to_string().contains("Restored Editor"));
    assert!(!groups.to_string().contains("Other Editor"));

    let expanded = click_shell_item(&mut adapter, &session_id, &group).await?;
    assert_eq!(
        expanded["structuredContent"]["input_dispatch"],
        "dispatched"
    );
    let mut thumbnails = adapter.tool("inspect_desktop", json!({})).await?;
    let first_thumb = timeout(WAIT, async {
        loop {
            if let Some(items) = thumbnails["structuredContent"]["panel_items"].as_array() {
                let thumbnail = |name| {
                    items.iter().find(|item| {
                        item["role"] == "taskbar_window"
                            && item["window_count"] == 1
                            && item["name"] == name
                    })
                };
                if let (Some(first), Some(other)) =
                    (thumbnail("Restored Editor"), thumbnail("Other Editor"))
                {
                    assert_ne!(first["ref"], other["ref"]);
                    return Ok::<_, anyhow::Error>(first.clone());
                }
            }
            sleep(Duration::from_millis(100)).await;
            thumbnails = adapter.tool("inspect_desktop", json!({})).await?;
        }
    })
    .await
    .with_context(|| format!("group did not expose both individual thumbnails: {thumbnails}"))??;
    let selected = click_shell_item(&mut adapter, &session_id, &first_thumb).await?;
    assert_eq!(
        selected["structuredContent"]["input_dispatch"],
        "dispatched"
    );
    timeout(WAIT, async {
        while !is_focused().await? {
            sleep(Duration::from_millis(50)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("clicking the first thumbnail did not focus that window")??;

    let overview = adapter.tool("inspect_desktop", json!({})).await?;
    let data = &overview["structuredContent"];
    let menu = data["panel_items"]
        .as_array()
        .context("missing Cinnamon panel items")?
        .iter()
        .find(|item| item["name"] == "Menu")
        .with_context(|| format!("missing Cinnamon Menu control in {data}"))?;

    // Check an independent region where the stock menu opens. The fixture
    // window is on the other side of the display.
    let below_menu = || async {
        Ok::<_, anyhow::Error>(
            x11.get_image(
                xproto::ImageFormat::Z_PIXMAP,
                root.root,
                12,
                300,
                240,
                280,
                u32::MAX,
            )
            .await?
            .reply()
            .await?
            .data,
        )
    };
    let before_menu = below_menu().await?;
    let clicked = click_shell_item(&mut adapter, &session_id, menu).await?;
    assert_eq!(
        clicked["structuredContent"]["input_dispatch"], "dispatched",
        "{clicked}"
    );
    timeout(WAIT, async {
        loop {
            let now = below_menu().await?;
            if now
                .iter()
                .zip(&before_menu)
                .filter(|(a, b)| a != b)
                .take(5000)
                .count()
                == 5000
            {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("X11 did not independently observe the Cinnamon menu opening")??;
    let mut opened = adapter.tool("inspect_desktop", json!({})).await?;
    timeout(WAIT, async {
        loop {
            let items = opened["structuredContent"]["panel_items"].as_array();
            if items.is_some_and(|items| {
                items
                    .iter()
                    .any(|item| item["role"] == "menu_item" && item["name"].is_string())
            }) {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(100)).await;
            opened = adapter.tool("inspect_desktop", json!({})).await?;
        }
    })
    .await
    .with_context(|| format!("No open menu entries returned: {opened}"))??;

    controller.revoke(
        Some(lease.generation),
        "Switching to view-only test sharing",
    );
    let lease = controller
        .begin(crate::input::InputPace::Immediate)
        .context("could not start a view-only grant")?;
    let read_only = Sharing::open_virtual(
        Geometry {
            x: 0,
            y: 0,
            width: root.width_in_pixels.into(),
            height: root.height_in_pixels.into(),
        },
        false,
    )
    .await?;
    controller.publish_sharing(
        lease.generation,
        crate::desktop::Session::X11(Arc::new(read_only)),
        "Read-only Cinnamon fixture",
    );
    let status = adapter.tool("desktop_status", json!({})).await?;
    assert_eq!(status["structuredContent"]["control_state"], "view_only");
    let view_only = adapter.tool("inspect_desktop", json!({})).await?;
    let data = &view_only["structuredContent"];
    let item = data["panel_items"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["role"] == "menu_item"))
        .with_context(|| format!("missing view-only menu item in {data}"))?;
    assert!(item["ref"].is_string(), "{item}");
    assert_eq!(data["control_state"], "view_only");
    assert!(data["next_action"].as_str().unwrap().contains("view-only"));
    let rejected = adapter
        .tool_reply(
            "click_accessible",
            json!({"session_id":data["session_id"],"target_ref":item["ref"]}),
        )
        .await?;
    assert_eq!(
        rejected["structuredContent"]["input_dispatch"], "not_dispatched",
        "{rejected}"
    );
    assert_eq!(
        calls(),
        initial_calls,
        "Cinnamon overview/click flow invoked MCP capture or a model"
    );
    eprintln!(
        "Cinnamon fixture driver used {} MCP tool calls over {:.2}s",
        adapter.next_id - tool_start,
        started.elapsed().as_secs_f64()
    );
    adapter.finish().await?;
    editor.kill().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Nemo in an isolated Cinnamon/Xvfb/DBus session"]
async fn nemo_file_items_via_stdio() -> Result<()> {
    let runtime = private_browser_runtime()?;
    ensure!(
        std::env::var("DESKTOP_MCP_TEST_CINNAMON").as_deref() == Ok("1"),
        "Run through scripts/test-cinnamon-overview.sh"
    );
    let folder = runtime.join("Project Files");
    std::fs::create_dir(&folder)?;
    std::fs::create_dir(folder.join("Meeting"))?;
    std::fs::write(folder.join("draft.txt"), "Private fixture body")?;
    let nemo = Command::new("nemo")
        .arg(&folder)
        .env("HOME", &runtime)
        .env("GTK_USE_PORTAL", "0")
        .env("NO_AT_BRIDGE", "0")
        .env("GDK_BACKEND", "x11")
        .kill_on_drop(true)
        .spawn()?;
    let pid = nemo.id().context("missing Nemo PID")?;
    let (x11, screen, drive) = RustConnection::connect(None).await?;
    tokio::spawn(drive);
    let output = &x11.setup().roots[screen];
    let sharing = Arc::new(
        Sharing::open_virtual(
            Geometry {
                x: 0,
                y: 0,
                width: output.width_in_pixels.into(),
                height: output.height_in_pixels.into(),
            },
            true,
        )
        .await?,
    );
    timeout(Duration::from_secs(40), async {
        while !sharing
            .accessibility_scope()
            .await
            .is_ok_and(|scope| scope.pid == pid)
        {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("Nemo never received focus")?;
    let (controller, lease) = share_browser_fixture(sharing)?;
    controller.activity(lease.generation, "idle");
    let mut adapter = Adapter::start().await?;
    let view = timeout(WAIT, async {
        loop {
            let inspection = adapter.tool("inspect_window", json!({})).await?;
            let view = inspection["structuredContent"].clone();
            if view["coverage_reason"] == "icon_geometry_unavailable" {
                break Ok::<_, anyhow::Error>(view);
            }
            sleep(Duration::from_millis(150)).await;
        }
    })
    .await
    .context("the icon view did not report its missing item geometry")??;
    assert!(!view.to_string().contains("draft.txt"), "{view}");
    let session_id = &view["session_id"];
    let absent = adapter
        .tool_reply(
            "click_accessible",
            json!({"session_id":session_id,"control":{"name":"draft.txt"}}),
        )
        .await?;
    let fields = &absent["structuredContent"];
    assert_eq!(fields["status"], "unavailable", "{fields}");
    assert_eq!(fields["input_dispatch"], "not_dispatched", "{fields}");

    adapter
        .tool(
            "press_shortcut",
            json!({"session_id":session_id, "frame_id":view["keyboard_frame_id"],
        "key":"2","modifiers":["ctrl"],"idempotency_key":"switch-to-list"}),
        )
        .await?;
    let (file, view) = timeout(WAIT, async {
        loop {
            let inspection = adapter.tool("inspect_window", json!({})).await?;
            let view = inspection["structuredContent"].clone();
            if let Some(node) = view["nodes"].as_array().and_then(|nodes| {
                nodes
                    .iter()
                    .find(|node| node["role"] == "table_cell" && node["name"] == "draft.txt")
            }) {
                break Ok::<_, anyhow::Error>((node["ref"].clone(), view));
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .context("list view did not expose a verified file item")??;
    assert!(!view.to_string().contains("Private fixture body"));
    adapter
        .tool(
            "click_accessible",
            json!({"session_id":session_id,"target_ref":file}),
        )
        .await?;
    let selected = Command::new("/usr/bin/python3")
        .args([
            "-I",
            "-c",
            r#"
import gi, sys
gi.require_version("Atspi", "2.0")
from gi.repository import Atspi
root = Atspi.get_desktop(0)
selected = set()
def check(node):
    if node.get_role() == Atspi.Role.TABLE_CELL and node.get_name() in ('draft.txt', 'Meeting'):
        if node.get_state_set().contains(Atspi.StateType.SELECTED):
            selected.add(node.get_name())
    for i in range(node.get_child_count()):
        child = node.get_child_at_index(i)
        if child:
            check(child)
for i in range(root.get_child_count()):
    app = root.get_child_at_index(i)
    if app.get_process_id() == int(sys.argv[1]):
        check(app)
sys.exit(0 if selected == {'draft.txt'} else 1)
"#,
            &pid.to_string(),
        ])
        .status()
        .await?;
    assert!(selected.success(), "Nemo did not select the intended file");
    assert_eq!(CAPTURE_CALLS.load(Ordering::Relaxed), 0);
    assert_eq!(MODEL_CALLS.load(Ordering::Relaxed), 0);
    controller.revoke(Some(lease.generation), "Finished Nemo fixture");
    Ok(())
}
