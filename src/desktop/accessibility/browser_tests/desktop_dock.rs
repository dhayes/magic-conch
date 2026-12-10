use std::sync::atomic::Ordering;

use x11rb_async::{
    protocol::xproto::{self, ConfigureWindowAux, ConnectionExt as _, StackMode},
    rust_connection::RustConnection,
};

use super::super::super::enable_desktop;
use super::*;
use crate::observation::{CAPTURE_CALLS, MODEL_CALLS};

const DOCK_FIXTURE: &str = r#"
import sys
import gi
gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
gi.require_version("GdkX11", "3.0")
from gi.repository import Gdk, GdkX11, GLib, Gtk

count = 0

def clicked(_button):
    global count
    count += 1

dock = Gtk.Window()
dock.set_decorated(False)
dock.set_type_hint(Gdk.WindowTypeHint.DOCK)
dock.get_accessible().set_name("")
dock.set_default_size(360, 140)
button = Gtk.Button.new()
button.set_size_request(100, 48)
button.get_accessible().set_name("")
button.connect("clicked", clicked)
fixed = Gtk.Fixed()
fixed.put(button, 30, 25)
dock.add(fixed)
dock.show_all()
print(dock.get_window().get_xid(), flush=True)

cover = Gtk.Window()
cover.set_decorated(False)
cover.set_default_size(140, 80)
cover.add(Gtk.Button(label="Private covering window control"))

def command(_stream, _condition):
    command = sys.stdin.readline().strip()
    if command == "cover":
        cover.show_all()
        print(cover.get_window().get_xid(), flush=True)
    elif command == "count":
        GLib.idle_add(lambda: print(count, flush=True))
    elif command == "quit":
        Gtk.main_quit()
        return False
    return True

GLib.io_add_watch(sys.stdin, GLib.PRIORITY_DEFAULT, GLib.IO_IN, command)
Gtk.main()
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a private Xvfb server, D-Bus, GTK 3 and a built desktop adapter"]
async fn desktop_overview_clicks_unnamed_dock_button_over_stdio() -> Result<()> {
    private_browser_runtime()?;
    enable_desktop().await.map_err(anyhow::Error::msg)?;
    let (x11, screen, drive) = RustConnection::connect(None).await?;
    tokio::spawn(drive);
    let root = &x11.setup().roots[screen];
    let mut fixture = Command::new("/usr/bin/python3")
        .args(["-I", "-c", DOCK_FIXTURE])
        .env("NO_AT_BRIDGE", "0")
        .env("GDK_BACKEND", "x11")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = fixture.stdin.take().context("Missing fixture input")?;
    let mut output =
        BufReader::new(fixture.stdout.take().context("Missing fixture output")?).lines();
    let xid: u32 = timeout(WAIT, output.next_line())
        .await??
        .context("Missing the dock X11 window")?
        .parse()?;
    x11.configure_window(xid, &ConfigureWindowAux::new().x(40).y(70))
        .await?
        .check()
        .await?;
    let managed = x11
        .intern_atom(false, b"_NET_CLIENT_LIST_STACKING")
        .await?
        .reply()
        .await?
        .atom;
    x11.change_property(
        xproto::PropMode::REPLACE,
        root.root,
        managed,
        xproto::AtomEnum::WINDOW,
        32,
        1,
        &xid.to_ne_bytes(),
    )
    .await?
    .check()
    .await?;
    let active = x11
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .await?
        .reply()
        .await?
        .atom;
    super::super::focus(&x11, root.root, active, xid).await?;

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
    let mut adapter = Adapter::start().await?;
    let counters = || {
        (
            CAPTURE_CALLS.load(Ordering::Relaxed),
            MODEL_CALLS.load(Ordering::Relaxed),
        )
    };
    let before = counters();
    let result = timeout(WAIT, async {
        loop {
            let result = adapter.tool("inspect_desktop", json!({})).await?;
            let data = &result["structuredContent"];
            if data["panel_items"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
            {
                return Ok::<_, anyhow::Error>(result);
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .context("GTK did not register the unnamed dock button")??;
    let data = &result["structuredContent"];
    let items = data["panel_items"]
        .as_array()
        .context("Missing panel items")?;
    assert_eq!(items.len(), 1, "{data}");
    assert_eq!(items[0]["role"], "button", "{data}");
    assert!(items[0].get("name").is_some_and(Value::is_null), "{data}");
    assert_eq!(
        items[0]["shared_bounds_px"],
        json!({"x":70,"y":95,"width":100,"height":48}),
        "{data}"
    );
    let target_ref = items[0]["ref"]
        .as_str()
        .context("Missing the button reference")?;
    let session_id = data["session_id"]
        .as_str()
        .context("Missing the display grant")?;
    let click = adapter
        .tool(
            "click_accessible",
            json!({"session_id":session_id,"target_ref":target_ref}),
        )
        .await?;
    assert_eq!(
        click["structuredContent"]["input_dispatch"], "dispatched",
        "{click}"
    );
    input.write_all(b"count\n").await?;
    assert_eq!(
        timeout(WAIT, output.next_line()).await??.as_deref(),
        Some("1")
    );

    input.write_all(b"cover\n").await?;
    let cover = timeout(WAIT, output.next_line())
        .await??
        .context("Missing the covering X11 window")?
        .parse()?;
    x11.configure_window(
        cover,
        &ConfigureWindowAux::new()
            .x(65)
            .y(90)
            .stack_mode(StackMode::ABOVE),
    )
    .await?
    .check()
    .await?;
    let covered = adapter.tool("inspect_desktop", json!({})).await?;
    assert!(
        covered["structuredContent"]["panel_items"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "{covered}"
    );
    assert!(
        !covered
            .to_string()
            .contains("Private covering window control")
    );
    let stale = adapter
        .tool_reply(
            "click_accessible",
            json!({"session_id":session_id,"target_ref":target_ref}),
        )
        .await?;
    assert_eq!(
        stale["structuredContent"]["input_dispatch"], "not_dispatched",
        "{stale}"
    );
    input.write_all(b"count\n").await?;
    assert_eq!(
        timeout(WAIT, output.next_line()).await??.as_deref(),
        Some("1")
    );
    assert_eq!(
        counters(),
        before,
        "dock inspection or click invoked capture or a model"
    );
    adapter.finish().await?;
    input.write_all(b"quit\n").await?;
    ensure!(
        timeout(WAIT, fixture.wait()).await??.success(),
        "GTK fixture failed"
    );
    Ok(())
}
