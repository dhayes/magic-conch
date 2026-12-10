use super::super::focus;
use super::*;
use tokio::io::AsyncWriteExt;
use x11rb_async::protocol::xproto::ConnectionExt as _;
use x11rb_async::rust_connection::RustConnection;

const GTK_FIXTURE: &str = r#"
import gi, os, sys
gi.require_version("Gtk", "3.0")
gi.require_version("GdkX11", "3.0")
from gi.repository import GdkX11, GLib, Gtk

original = Gtk.Window(title="Profile")
original.set_default_size(260, 100)
original.move(30, 30)
original_check = Gtk.CheckButton(label="Share updates")
original.add(original_check)
primary_count = 0
modal_count = 0
modal = None

def changed_in_modal(widget):
    global modal_count
    modal_count += 1

def show_modal():
    global modal
    if modal is not None:
        modal.destroy()
    modal = Gtk.Window(title="Profile")
    modal.set_modal(True)
    modal.set_transient_for(original)
    modal.set_default_size(260, 100)
    modal.move(30, 30)
    check = Gtk.CheckButton(label="Share updates")
    check.set_active(True)
    check.connect("toggled", changed_in_modal)
    modal.add(check)
    modal.show_all()
    modal.get_display().sync()
    print(modal.get_window().get_xid(), flush=True)

def changed_in_original(widget):
    global primary_count
    primary_count += 1
    original.hide()
    show_modal()

def command(fd, condition):
    line = sys.stdin.readline().strip()
    if line == "replace":
        show_modal()
    elif line == "chooser":
        global modal
        modal = Gtk.FileChooserDialog(title="Save As", parent=original, action=Gtk.FileChooserAction.SAVE)
        modal.add_buttons("Cancel", Gtk.ResponseType.CANCEL, "Save", Gtk.ResponseType.ACCEPT)
        cancel = modal.get_widget_for_response(Gtk.ResponseType.CANCEL)
        cancel.set_sensitive(False)
        GLib.timeout_add(300, lambda: cancel.set_sensitive(True) or False)
        modal.set_current_folder(os.environ["XDG_RUNTIME_DIR"])
        modal.set_current_name("")
        modal.set_default_size(700, 500)
        modal.move(0, 0)
        modal.show_all()
        modal.present()
        modal.resize(700, 500)
        modal.get_display().sync()
        print(modal.get_window().get_xid(), flush=True)
    elif line == "filename":
        print(modal.get_current_name(), flush=True)
    elif line == "counts":
        print(f"{primary_count}:{modal_count}", flush=True)
    return True

original_check.connect("toggled", changed_in_original)
GLib.io_add_watch(sys.stdin, GLib.IO_IN, command)
original.show_all()
original.get_display().sync()
print(original.get_window().get_xid(), flush=True)
Gtk.main()
"#;

struct GtkFixture {
    app: Child,
    replies: Lines<BufReader<ChildStdout>>,
}

impl GtkFixture {
    fn start(program: &str) -> Result<Self> {
        let mut app = Command::new("/usr/bin/python3")
            .args(["-I", "-c", program])
            .env("NO_AT_BRIDGE", "0")
            .env("GDK_BACKEND", "x11")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let replies = BufReader::new(app.stdout.take().context("missing GTK output")?).lines();
        Ok(Self { app, replies })
    }

    async fn command(&mut self, command: &[u8]) -> Result<()> {
        self.app
            .stdin
            .as_mut()
            .context("missing GTK fixture input")?
            .write_all(command)
            .await?;
        Ok(())
    }

    async fn reply(&mut self) -> Result<String> {
        timeout(WAIT, self.replies.next_line())
            .await??
            .context("GTK fixture exited")
    }
}

async fn focus_mapped(x11: &RustConnection, root: u32, active: u32, xid: u32) -> Result<()> {
    timeout(WAIT, async {
        while x11
            .get_window_attributes(xid)
            .await?
            .reply()
            .await?
            .map_state
            != x11rb_async::protocol::xproto::MapState::VIEWABLE
        {
            sleep(Duration::from_millis(10)).await;
        }
        focus(x11, root, active, xid).await
    })
    .await
    .context("GTK toplevel did not map")?
}

async fn inspect_control(client: &mut Adapter, name: &str, role: &str) -> Result<Value> {
    timeout(WAIT, async {
        loop {
            let response = client
                .tool_reply("inspect_window", json!({"query":name}))
                .await?;
            if let Some(node) =
                response["structuredContent"]["nodes"]
                    .as_array()
                    .and_then(|nodes| {
                        nodes
                            .iter()
                            .find(|node| node["name"] == name && node["role"] == role)
                    })
            {
                return Ok(node.clone());
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await?
}

async fn reject_stale(client: &mut Adapter, session: &Value, old: &Value) -> Result<()> {
    let reply = client
        .tool_reply(
            "click_accessible",
            json!({"session_id":session,"target_ref":old["ref"]}),
        )
        .await?;
    let fields = &reply["structuredContent"];
    assert_eq!(fields["status"], "stale_ref", "{fields}");
    assert_eq!(fields["input_dispatch"], "not_dispatched");
    assert_eq!(fields["pointer_motion"], "not_dispatched");
    assert_eq!(fields["screenshot_fallback"], false);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires GTK 3, Xvfb, a private D-Bus session and a built desktop MCP executable"]
async fn replacing_a_modal_or_provider_invalidates_gtk_references_over_stdio() -> Result<()> {
    private_browser_runtime()?;
    crate::desktop::accessibility::enable_desktop()
        .await
        .map_err(anyhow::Error::msg)?;
    let (x11, screen, drive) = RustConnection::connect(None).await?;
    let _drive = tokio::spawn(drive);
    let root = &x11.setup().roots[screen];
    let active = x11
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .await?
        .reply()
        .await?
        .atom;
    let (root_id, width, height) = (root.root, root.width_in_pixels, root.height_in_pixels);
    let mut gtk = GtkFixture::start(GTK_FIXTURE)?;
    focus_mapped(&x11, root_id, active, gtk.reply().await?.parse()?).await?;
    let sharing = Sharing::open_virtual(
        Geometry {
            x: 0,
            y: 0,
            width: i32::from(width),
            height: i32::from(height),
        },
        true,
    )
    .await?;
    let (controller, lease) = share_browser_fixture(Arc::new(sharing))?;
    controller.activity(lease.generation, "idle");
    let mut client = Adapter::start().await?;
    let session =
        client.tool("desktop_status", json!({})).await?["structuredContent"]["session_id"].clone();
    let original = inspect_control(&mut client, "Share updates", "check_box").await?;
    assert_eq!(original["checked"], false);
    let change = json!({"session_id":session,"target_ref":original["ref"],
        "transition":{"from":{"checked":false},"to":{"checked":true}}});
    // Xvfb has no window manager. Publish focus when the GTK activation opens the modal.
    let open = async {
        let xid = gtk.reply().await?.parse()?;
        focus_mapped(&x11, root_id, active, xid).await
    };
    let (reply, ()) = tokio::try_join!(client.tool("click_accessible", change), open)?;
    let fields = &reply["structuredContent"];
    assert_eq!(fields["input_dispatch"], "dispatched", "{fields}");
    assert_eq!(fields["verification"]["status"], "unavailable", "{fields}");
    assert_eq!(fields["observe_before_retry"], true);
    let first_modal = inspect_control(&mut client, "Share updates", "check_box").await?;
    assert_eq!(first_modal["checked"], true);
    reject_stale(&mut client, &session, &original).await?;
    gtk.command(b"replace\n").await?;
    focus_mapped(&x11, root_id, active, gtk.reply().await?.parse()?).await?;
    let second_modal = inspect_control(&mut client, "Share updates", "check_box").await?;
    assert_eq!(second_modal["checked"], true);
    reject_stale(&mut client, &session, &first_modal).await?;
    gtk.command(b"counts\n").await?;
    assert_eq!(gtk.reply().await?, "1:0");
    gtk.app.kill().await?;
    let mut replacement = GtkFixture::start(GTK_FIXTURE)?;
    focus_mapped(&x11, root_id, active, replacement.reply().await?.parse()?).await?;
    assert_eq!(
        inspect_control(&mut client, "Share updates", "check_box").await?["checked"],
        false
    );
    reject_stale(&mut client, &session, &second_modal).await?;
    replacement.command(b"counts\n").await?;
    assert_eq!(replacement.reply().await?, "0:0");
    // GTK's native Save As dialog contains a second file-chooser accessibility
    // object. Its unnamed, focused filename field must remain discoverable.
    let open = async {
        replacement.command(b"chooser\n").await?;
        focus_mapped(&x11, root_id, active, replacement.reply().await?.parse()?).await
    };
    let (observed, ()) = tokio::try_join!(
        client.tool(
            "desktop_steps",
            json!({
                "request_id":"wait-for-save-dialog", "session_id":session,
                "steps":[{"op":"wait","window":{"title_contains":"Save As"},
                    "control":{"name":"Cancel","role":"button"},"timeout_ms":5000}],
                "observe":"window","observe_query":"text_field",
            })
        ),
        open,
    )?;
    assert_eq!(observed["structuredContent"]["steps"][0]["status"], "ok");
    assert!(observed["structuredContent"]["observation_elapsed_ms"].is_u64());
    let field = timeout(WAIT, async {
        loop {
            let reply = client
                .tool_reply("inspect_window", json!({"query":"text_field"}))
                .await?;
            if let Some(node) = reply["structuredContent"]["nodes"]
                .as_array()
                .and_then(|nodes| {
                    nodes
                        .iter()
                        .find(|node| node["role"] == "text_field" && node["focused"] == true)
                })
            {
                return Ok::<_, anyhow::Error>(node.clone());
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("GTK Save As did not expose its focused filename field")??;
    let reply = client
        .tool(
            "type_text",
            json!({"session_id": session, "target_ref": field["ref"], "text":"verified-name"}),
        )
        .await?;
    assert_eq!(reply["structuredContent"]["key_events_confirmed"], 13);
    replacement.command(b"filename\n").await?;
    assert_eq!(replacement.reply().await?, "verified-name");
    client.finish().await?;
    replacement.app.kill().await?;
    Ok(())
}

const GTK_FIELD_FIXTURE: &str = r#"
import gi, sys, json
gi.require_version("Gtk", "3.0")
gi.require_version("GdkX11", "3.0")
from gi.repository import GdkX11, GLib, Gtk

window = Gtk.Window(title="Profile")
window.set_default_size(360, 120)
window.move(30, 30)
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
window.add(box)
first, sibling = Gtk.Entry(), Gtk.Entry()
for field, label in ((first, "Contact address"), (sibling, "Second address")):
    field.get_accessible().set_name(label)
    box.add(field)
changes = 0

def first_changed(field):
    global changes
    changes += 1
    if changes == 1:
        sibling.grab_focus()

def command(fd, condition):
    if sys.stdin.readline().strip() == "state":
        print(json.dumps([first.get_text(), sibling.get_text(), sibling.is_focus(), changes]), flush=True)
    return True

first.connect("changed", first_changed)
GLib.io_add_watch(sys.stdin, GLib.IO_IN, command)
window.show_all()
first.grab_focus()
window.get_display().sync()
print(window.get_window().get_xid(), flush=True)
Gtk.main()
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires GTK 3, Xvfb, a private D-Bus session and a built desktop MCP executable"]
async fn targeted_typing_stops_at_gtk_sibling_focus_change_over_stdio() -> Result<()> {
    private_browser_runtime()?;
    crate::desktop::accessibility::enable_desktop()
        .await
        .map_err(anyhow::Error::msg)?;
    let (x11, screen, drive) = RustConnection::connect(None).await?;
    let _drive = tokio::spawn(drive);
    let root = &x11.setup().roots[screen];
    let active = x11
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .await?
        .reply()
        .await?
        .atom;
    let mut gtk = GtkFixture::start(GTK_FIELD_FIXTURE)?;
    focus_mapped(&x11, root.root, active, gtk.reply().await?.parse()?).await?;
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
    controller.state.lock().unwrap().input_pace = crate::input::InputPace::Slow;
    controller.activity(lease.generation, "idle");
    let mut client = Adapter::start().await?;
    let status = client.tool("desktop_status", json!({})).await?;
    let session = &status["structuredContent"]["session_id"];
    let first = inspect_control(&mut client, "Contact address", "text_field").await?;
    assert_eq!(first["focused"], true, "{first}");
    let payload = json!({"session_id":session,"target_ref":first["ref"],
        "idempotency_key":"focus-change-on-first-character","text":"AbCd"});
    // GTK switches field synchronously inside its first changed signal.
    let response = client.tool_reply("type_text", payload.clone()).await?;
    let progress = &response["structuredContent"];
    assert_eq!(progress["reason_code"], "unfocused", "{progress}");
    assert_eq!(progress["key_events_confirmed"], 1, "{progress}");
    assert_eq!(progress["input_event_outcome_unknown"], false);
    assert_eq!(progress["observe_before_retry"], true);
    let replay = client.tool_reply("type_text", payload).await?;
    assert_eq!(replay["structuredContent"]["key_events_confirmed"], 1);
    gtk.command(b"state\n").await?;
    let state: Value = serde_json::from_str(&gtk.reply().await?)?;
    assert_eq!(state, json!(["A", "", true, 1]));
    assert_eq!(
        x11.query_keymap().await?.reply().await?.keys,
        [0; 32],
        "Shift and the synthetic letter must both have been released"
    );
    client.finish().await?;
    gtk.app.kill().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires GTK 3, Xvfb, a private D-Bus session and a built desktop MCP executable"]
async fn identical_gtk_window_geometry_requires_corroborated_focus_over_stdio() -> Result<()> {
    use x11rb_async::protocol::xproto::{ConfigureWindowAux, StackMode};

    let _runtime = private_browser_runtime()?;
    crate::desktop::accessibility::enable_desktop()
        .await
        .map_err(anyhow::Error::msg)?;
    let (x11, screen, drive) = RustConnection::connect(None).await?;
    tokio::spawn(drive);
    let screen = &x11.setup().roots[screen];
    let (root, width, height) = (screen.root, screen.width_in_pixels, screen.height_in_pixels);
    let active = x11
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .await?
        .reply()
        .await?
        .atom;
    let mut gtk = GtkFixture::start(
        r#"
import gi, sys
gi.require_version("Gtk", "3.0")
gi.require_version("GdkX11", "3.0")
from gi.repository import GdkX11, GLib, Gtk
windows = []
for title, label in [("First native window", "First control"), ("Second native window", "Second control")]:
    window = Gtk.Window(title=title)
    window.set_default_size(360, 140)
    window.move(40, 40)
    window.add(Gtk.Button(label=label))
    window.show_all()
    window.get_display().sync()
    windows.append(window)
    print(window.get_window().get_xid(), flush=True)
def command(source, condition):
    if sys.stdin.readline().strip() == "same titles":
        windows[1].set_title(windows[0].get_title())
        windows[1].get_display().sync()
        print("renamed", flush=True)
    return True
GLib.io_add_watch(sys.stdin, GLib.IO_IN, command)
Gtk.main()
"#,
    )?;
    let first = gtk.reply().await?.parse()?;
    let second = gtk.reply().await?.parse()?;
    let sharing = Sharing::open_virtual(
        Geometry {
            x: 0,
            y: 0,
            width: width.into(),
            height: height.into(),
        },
        false,
    )
    .await?;
    let (_controller, _lease) = share_browser_fixture(Arc::new(sharing))?;
    let mut client = Adapter::start().await?;
    for (xid, wanted, hidden) in [
        (first, "First control", "Second control"),
        (second, "Second control", "First control"),
    ] {
        x11.configure_window(xid, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))
            .await?
            .check()
            .await?;
        focus_mapped(&x11, root, active, xid).await?;
        inspect_control(&mut client, wanted, "button").await?;
        let view = client.tool("inspect_window", json!({})).await?;
        let nodes = view["structuredContent"]["nodes"]
            .as_array()
            .context("missing overview")?;
        assert!(nodes.iter().any(|n| n["name"] == wanted));
        assert!(!view.to_string().contains(hidden));
        assert!(!view.to_string().contains("native window"));
    }
    gtk.command(b"same titles\n").await?;
    assert_eq!(gtk.reply().await?, "renamed");
    let reply = client.tool_reply("inspect_window", json!({})).await?;
    assert_eq!(reply["structuredContent"]["status"], "unavailable");
    assert!(
        !reply.to_string().contains("First control")
            && !reply.to_string().contains("Second control")
    );
    client.finish().await?;
    gtk.app.kill().await?;
    Ok(())
}
