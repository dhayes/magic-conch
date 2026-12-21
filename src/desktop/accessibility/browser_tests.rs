use std::{
    fs,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use axum::{Router, response::Html, routing::get};
use serde_json::Value;
use tokio::{
    net::TcpListener,
    process::{Child, Command},
    time::timeout,
};
use x11rb_async::{
    connection::Connection as _,
    protocol::{
        xproto::{self, ConnectionExt as _},
        xtest::ConnectionExt as _,
    },
    rust_connection::RustConnection,
};

use super::{BUS_NAME, BUS_PATH, PROPERTIES, STATUS, Tree, call};
use crate::{
    desktop::{Controller, Lease, Request, Session, bridge},
    input::{AccessibleClick, Action, InputPace, Point, Scroll, ScrollAxis},
    observation::ControlQuery,
    verification::{Region, click::ExpectedResult},
    x11::{Geometry, Sharing},
};

mod native_copy;

const NEW_TAB_BUTTON: &str = "Open a new tab (Ctrl+T)";
const ADDRESS_BAR: &str = "Search with Google or enter address";

fn query(name: &str, role: Option<&str>) -> ControlQuery {
    ControlQuery {
        name: name.to_owned(),
        role: role.map(str::to_owned),
    }
}

async fn request(request: Request) -> Result<Value> {
    let reply = bridge::call(request).await?;
    reply.structured_content.context("Missing desktop response")
}

async fn describe(name: &str, role: Option<&str>) -> Result<Value> {
    request(Request::AccessibilityControl(query(name, role))).await
}

async fn screenshot_metadata() -> Result<Value> {
    let screenshot = timeout(Duration::from_secs(10), bridge::call(Request::Screenshot)).await??;
    let metadata = screenshot
        .content
        .iter()
        .find_map(|part| part.as_text())
        .context("Missing screenshot metadata")?;
    Ok(serde_json::from_str(&metadata.text)?)
}

async fn click(
    session_id: &str,
    name: &str,
    role: Option<&str>,
    expected: Option<&str>,
) -> Result<Value> {
    request(Request::Input(Action::ClickAccessible(AccessibleClick {
        target_ref: None,
        transition: None,
        session_id: session_id.to_owned(),
        control: Some(query(name, role)),
        window_frame_id: None,
        _image_result: (),
        expected_focus_ref: None,
        expected_result: expected.map(|name| ExpectedResult {
            control: query(name, Some("button")),
            timeout_ms: None,
        }),
    })))
    .await
}

async fn set_accessibility_enabled(session_bus: &zbus::Connection, enabled: bool) -> Result<()> {
    call::<_, ()>(
        session_bus,
        BUS_NAME,
        BUS_PATH,
        PROPERTIES,
        "Set",
        &(
            STATUS,
            super::IS_ENABLED,
            zbus::zvariant::Value::Bool(enabled),
        ),
    )
    .await?;
    Ok(())
}

async fn screen_reader_enabled(session: &zbus::Connection) -> Result<bool> {
    let value: zbus::zvariant::OwnedValue = call(
        session,
        BUS_NAME,
        BUS_PATH,
        PROPERTIES,
        "Get",
        &(STATUS, "ScreenReaderEnabled"),
    )
    .await?;
    Ok(bool::try_from(value)?)
}

async fn readiness() -> Result<Value> {
    let reply = bridge::status_with_accessibility().await;
    let status = reply.structured_content.context("Missing desktop status")?;
    assert_eq!(status["supports_accessibility_controls"], true);
    Ok(status["accessibility_readiness"]["status"].clone())
}

async fn focus(x11: &RustConnection, root: u32, active_window: u32, xid: u32) -> Result<()> {
    x11.change_property(
        xproto::PropMode::REPLACE,
        root,
        active_window,
        xproto::AtomEnum::WINDOW,
        32,
        1,
        &xid.to_ne_bytes(),
    )
    .await?
    .check()
    .await?;
    x11.set_input_focus(xproto::InputFocus::PARENT, xid, 0u32)
        .await?
        .check()
        .await?;
    Ok(())
}

async fn wait_for_browser(check: impl AsyncFn() -> Result<bool>) -> Result<()> {
    timeout(Duration::from_secs(3), async {
        while !check().await? {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Ok(())
    })
    .await?
}

async fn verify_firefox_right_click(
    x11: &RustConnection,
    root: &xproto::Screen,
    scope: &crate::x11::AccessibilityScope,
    session_id: &str,
) -> Result<()> {
    let link = describe("Application details", Some("link")).await?;
    let bounds: Region = serde_json::from_value(link["controls"][0]["bounds"].clone())?;
    let (x, y) = (bounds.x + bounds.width / 2, bounds.y + bounds.height / 2);
    let right_click = |frame_id: &str| {
        Action::RightClick(Point {
            session_id: session_id.to_owned(),
            frame_id: frame_id.to_owned(),
            x,
            y,
            verification_region: None,
        })
    };
    let stale = screenshot_metadata().await?;
    let overlay = x11.generate_id().await?;
    x11.create_window(
        0,
        overlay,
        root.root,
        i16::try_from(x)? - 32,
        i16::try_from(y)? - 16,
        64,
        32,
        0,
        xproto::WindowClass::INPUT_OUTPUT,
        0,
        &xproto::CreateWindowAux::new()
            .background_pixel(root.black_pixel)
            .event_mask(xproto::EventMask::BUTTON_PRESS | xproto::EventMask::BUTTON_RELEASE),
    )
    .await?
    .check()
    .await?;
    x11.map_window(overlay).await?.check().await?;
    let before = x11.query_pointer(root.root).await?.reply().await?;
    let rejected = bridge::call_input(
        right_click(
            stale["frame_id"]
                .as_str()
                .context("Missing stale frame ID")?,
        ),
        std::future::pending(),
    )
    .await
    .structured_content
    .context("Missing stale input result")?;
    assert_eq!(rejected["input_dispatch"], "not_dispatched", "{rejected}");
    assert_eq!(rejected["pointer_motion"], "not_dispatched", "{rejected}");
    assert!(
        rejected["recovery_frame"]["frame_id"].is_string(),
        "{rejected}"
    );
    let after = x11.query_pointer(root.root).await?.reply().await?;
    assert_eq!((before.root_x, before.root_y), (after.root_x, after.root_y));
    while let Some(event) = x11.poll_for_event()? {
        assert!(!matches!(
            event,
            x11rb_async::protocol::Event::ButtonPress(_)
                | x11rb_async::protocol::Event::ButtonRelease(_)
        ));
    }
    x11.destroy_window(overlay).await?.check().await?;
    // Let Firefox repaint the formerly occluded link before capturing it again.
    tokio::time::sleep(Duration::from_millis(250)).await;

    let tree = Tree::connect(scope).await.map_err(anyhow::Error::msg)?;
    let (window, _) = tree.find_window(scope).await.map_err(anyhow::Error::msg)?;
    let copy_link_shown = async || {
        let entries = tree
            .collection_matches(
                &window,
                super::CollectionRule::for_control(Some("menu_item")),
            )
            .await
            .map_err(anyhow::Error::msg)?
            .context("Firefox did not expose a menu item collection")?;
        for node in entries {
            let (role, states) = tree
                .role_and_state(node.as_str())
                .await
                .map_err(anyhow::Error::msg)?;
            let item = tree
                .match_control(
                    &node,
                    role,
                    states,
                    scope,
                    &query("Copy Link", Some("menu_item")),
                    "copy link",
                )
                .await
                .map_err(anyhow::Error::msg)?;
            if item.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    };
    assert!(!copy_link_shown().await?);
    let frame = screenshot_metadata().await?;
    let captures_before =
        crate::observation::CAPTURE_CALLS.load(std::sync::atomic::Ordering::Relaxed);
    let sent = bridge::call_input(
        right_click(frame["frame_id"].as_str().context("Missing frame ID")?),
        std::future::pending(),
    )
    .await
    .structured_content
    .context("Missing right-click result")?;
    assert_eq!(sent["input_dispatch"], "dispatched", "{sent}");
    assert_eq!(
        crate::observation::CAPTURE_CALLS.load(std::sync::atomic::Ordering::Relaxed)
            - captures_before,
        1,
        "An ordinary context click compares its frame once before travel"
    );
    wait_for_browser(copy_link_shown)
        .await
        .context("Firefox did not show Copy Link in the link context menu")?;
    let setup = x11.setup();
    let keymap = x11
        .get_keyboard_mapping(setup.min_keycode, setup.max_keycode - setup.min_keycode + 1)
        .await?
        .reply()
        .await?;
    let escape = keymap
        .keysyms
        .chunks(usize::from(keymap.keysyms_per_keycode))
        .position(|key| key.first() == Some(&0xff1b))
        .context("No Escape key on the Firefox fixture display")?;
    let escape = setup.min_keycode + u8::try_from(escape)?;
    for event in [xproto::KEY_PRESS_EVENT, xproto::KEY_RELEASE_EVENT] {
        x11.xtest_fake_input(event, escape, 0, root.root, 0, 0, 0)
            .await?
            .check()
            .await?;
    }
    Ok(())
}

fn private_browser_runtime() -> Result<PathBuf> {
    ensure!(
        std::env::var("DESKTOP_MCP_XVFB_DISPLAY")
            .ok()
            .is_some_and(|name| std::env::var("DISPLAY").as_deref() == Ok(&name)),
        "Run under dbus-run-session and Xvfb, and set DESKTOP_MCP_XVFB_DISPLAY to its DISPLAY"
    );
    let runtime =
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("Missing XDG_RUNTIME_DIR")?);
    let temporary = std::env::temp_dir();
    let metadata = fs::symlink_metadata(&runtime)?;
    ensure!(
        runtime != temporary
            && runtime.starts_with(&temporary)
            && metadata.is_dir()
            && metadata.mode() & 0o077 == 0,
        "Set XDG_RUNTIME_DIR to a private temporary directory before starting dbus-run-session"
    );
    Ok(runtime)
}

struct FirefoxFixture {
    browser: Child,
    x11: RustConnection,
    screen: usize,
    active_window: u32,
    xid: u32,
}

impl FirefoxFixture {
    async fn start(
        runtime: &Path,
        fixture: Router,
        title_prefix: &str,
        accessibility: bool,
    ) -> Result<Self> {
        let profile = runtime.join("firefox-profile");
        fs::create_dir(&profile)?;
        let mut preferences = String::from(
            r#"
user_pref("intl.locale.requested", "en-US");
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.startup.firstrunSkipsHomepage", true);
user_pref("browser.aboutwelcome.enabled", false);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("general.smoothScroll", false);
user_pref("network.captive-portal-service.enabled", false);
user_pref("network.connectivity-service.enabled", false);
user_pref("network.proxy.type", 1);
user_pref("network.proxy.http", "127.0.0.1");
user_pref("network.proxy.http_port", 9);
user_pref("network.proxy.ssl", "127.0.0.1");
user_pref("network.proxy.ssl_port", 9);
user_pref("network.proxy.no_proxies_on", "127.0.0.1");
"#,
        );
        if !accessibility {
            preferences.push_str(
                r#"
user_pref("browser.ctrlTab.sortByRecentlyUsed", false);
user_pref("browser.link.open_newwindow", 3);
user_pref("browser.tabs.loadDivertedInBackground", false);
"#,
            );
        }
        fs::write(profile.join("user.js"), preferences)?;
        let firefox_started = Instant::now();
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let url = format!("http://{}/", listener.local_addr()?);
        tokio::spawn(async move { axum::serve(listener, fixture).await });
        let (x11, screen, drive) = RustConnection::connect(None).await?;
        tokio::spawn(drive);
        let root = &x11.setup().roots[screen];
        let mut browser = Command::new(
            std::env::var_os("DESKTOP_MCP_FIREFOX").unwrap_or_else(|| "firefox".into()),
        )
        .arg("--no-remote")
        .arg("--profile")
        .arg(profile)
        .arg("--width")
        .arg(root.width_in_pixels.to_string())
        .arg("--height")
        .arg(root.height_in_pixels.to_string())
        .args(["--new-window", &url])
        .env_remove("GNOME_ACCESSIBILITY")
        .env("GDK_BACKEND", "x11")
        .env("MOZ_ENABLE_WAYLAND", "0")
        .env("NO_AT_BRIDGE", if accessibility { "0" } else { "1" })
        .kill_on_drop(true)
        .spawn()?;

        let utf8_title = x11
            .intern_atom(false, b"_NET_WM_NAME")
            .await?
            .reply()
            .await?
            .atom;
        let mut titles = Vec::new();
        let xid = timeout(Duration::from_secs(60), async {
            loop {
                ensure!(
                    browser.try_wait()?.is_none(),
                    "Firefox exited before loading the fixture"
                );
                let children = x11.query_tree(root.root).await?.reply().await?.children;
                titles.clear();
                for child in children {
                    let title = x11
                        .get_property(false, child, utf8_title, xproto::AtomEnum::ANY, 0, 64)
                        .await?
                        .reply()
                        .await;
                    let title = match title {
                        Ok(property) if !property.value.is_empty() => property.value,
                        _ => match x11
                            .get_property(
                                false,
                                child,
                                xproto::AtomEnum::WM_NAME,
                                xproto::AtomEnum::ANY,
                                0,
                                64,
                            )
                            .await?
                            .reply()
                            .await
                        {
                            Ok(property) => property.value,
                            Err(_) => continue,
                        },
                    };
                    if title.starts_with(title_prefix.as_bytes()) {
                        return Ok::<_, anyhow::Error>(child);
                    }
                    if !title.is_empty() && titles.len() < 12 {
                        titles.push(String::from_utf8_lossy(&title).into_owned());
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .with_context(|| {
            format!(
                "Timed out waiting for the Firefox fixture window. Last X11 window titles: {titles:?}"
            )
        })??;
        eprintln!(
            "Firefox fixture window ready in {:.2?}",
            firefox_started.elapsed()
        );
        // Xvfb has no window manager to advertise the focused client.
        let active_window = x11
            .intern_atom(false, b"_NET_ACTIVE_WINDOW")
            .await?
            .reply()
            .await?
            .atom;
        focus(&x11, root.root, active_window, xid).await?;
        Ok(Self {
            browser,
            x11,
            screen,
            active_window,
            xid,
        })
    }
}

fn share_browser_fixture(sharing: Arc<Sharing>) -> Result<(Arc<Controller>, Lease)> {
    share_fixture_at_pace(sharing, InputPace::Immediate)
}

fn share_fixture_at_pace(
    sharing: Arc<Sharing>,
    pace: InputPace,
) -> Result<(Arc<Controller>, Lease)> {
    let controller = Arc::new(Controller::new());
    let lease = controller
        .begin(pace)
        .context("Could not open the fixture sharing session")?;
    controller.publish_sharing(lease.generation, Session::X11(sharing), "Firefox fixture");
    let socket = bridge::Socket::bind()?;
    let server = controller.clone();
    tokio::spawn(async move { socket.serve(server).await });
    Ok((controller, lease))
}

#[tokio::test]
#[ignore = "requires Firefox, Xvfb, GTK 3, a private session bus and runtime directory"]
async fn atspi_describes_and_clicks_named_web_controls() -> Result<()> {
    let runtime = private_browser_runtime()?;
    let session_bus = zbus::Connection::session().await?;
    set_accessibility_enabled(&session_bus, false).await?;
    let screen_reader = screen_reader_enabled(&session_bus).await?;

    let fixture = Router::new().route(
        "/",
        get(|| async { Html(include_str!("../../../fixtures/named-web-controls.html")) }),
    );
    let FirefoxFixture {
        mut browser,
        x11,
        screen,
        active_window,
        xid,
    } = FirefoxFixture::start(&runtime, fixture, "Named web controls fixture", true).await?;
    let root = &x11.setup().roots[screen];
    assert_eq!(super::host_enabled().await, Some(false));
    assert_eq!(super::desktop_enabled(&session_bus).await, Ok(false));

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
    let scope = sharing.accessibility_scope().await?;
    assert_eq!(scope.xid, xid);
    let (controller, lease) = share_fixture_at_pace(Arc::new(sharing), InputPace::NaturalFast)?;
    controller.activity(lease.generation, "idle");
    let status = request(Request::StatusWithAccessibility).await?;
    let session_id = status["session_id"]
        .as_str()
        .context("Missing session ID")?;
    assert_eq!(status["control_state"], "agent_ready");
    assert!(
        !controller
            .state
            .lock()
            .unwrap()
            .can_enable_desktop_accessibility()
    );
    assert_eq!(status["supports_right_click"], true);
    assert_eq!(status["fresh_observation_required"], true);
    assert_eq!(
        status["named_control_guidance"],
        crate::desktop::MISSING_PROVIDER_GUIDANCE
    );
    let reply = describe(NEW_TAB_BUTTON, Some("button")).await?;
    assert_eq!(reply["status"], "unavailable", "{reply}");
    assert_eq!(reply["reason"], super::DISABLED_ERROR);
    let reply = click(session_id, NEW_TAB_BUTTON, Some("button"), None).await?;
    assert_eq!(reply["status"], "unavailable", "{reply}");
    assert_eq!(reply["screenshot_fallback"], true);
    assert_eq!(readiness().await?, "desktop_disabled");
    assert_eq!(super::desktop_enabled(&session_bus).await, Ok(false));

    super::enable_desktop().await.map_err(anyhow::Error::msg)?;
    assert_eq!(super::host_enabled().await, Some(true));
    assert_eq!(super::desktop_enabled(&session_bus).await, Ok(true));
    assert_eq!(screen_reader_enabled(&session_bus).await?, screen_reader);
    let ready_by = tokio::time::Instant::now() + Duration::from_secs(20);
    // The top-level page and its iframe register independently with AT-SPI.
    for name in ["Send application", "Attachment settings"] {
        loop {
            let reply = describe(name, Some("button")).await?;
            if reply["status"] == "matched" {
                break;
            }
            ensure!(
                tokio::time::Instant::now() < ready_by,
                "Firefox did not expose {name:?} in time: {reply}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    assert_eq!(readiness().await?, "provider_registered");

    for (name, role, provided_role) in [
        ("Send application", "button", Some("button")),
        ("Save application", "button", None),
        ("Application details", "link", Some("link")),
        ("Contact email", "text_field", Some("text_field")),
        ("Application notes", "text_field", None),
        ("Department", "combo_box", Some("combo_box")),
        ("Share updates", "check_box", None),
        ("First application", "radio_button", Some("radio_button")),
        ("Open help", "button", None),
        ("Attachment settings", "button", Some("button")),
    ] {
        let reply = describe(name, provided_role).await?;
        assert_eq!(reply["status"], "matched", "{name}: {reply}");
        assert_eq!(reply["controls"][0]["name"], name);
        assert_eq!(reply["controls"][0]["role"], role);
        assert_eq!(reply["controls"][0]["state"], "enabled");
        assert_eq!(reply["coverage"]["scope"], "focused_shared_window");
    }
    assert_eq!(
        describe("  sAvE aPPlication  ", Some("button")).await?["status"],
        "matched"
    );
    for (name, role) in [
        ("Send", None),
        ("Application details", Some("button")),
        ("Hidden action", None),
        ("Invisible action", Some("button")),
    ] {
        let reply = describe(name, role).await?;
        assert_eq!(reply["status"], "not_found", "{name}: {reply}");
    }
    let absent = click(session_id, "Absent menu item", None, None).await?;
    assert_eq!(absent["status"], "not_found", "{absent}");
    assert_eq!(absent["input_dispatch"], "not_dispatched");
    assert_eq!(absent["screenshot_fallback"], true);
    assert_eq!(absent["pointer_motion"], "not_dispatched");
    assert!(absent.get("recovery_frame").is_none());
    for name in ["Unavailable action", "Read-only action"] {
        let reply = describe(name, Some("button")).await?;
        assert_eq!(reply["status"], "matched", "{name}: {reply}");
        assert_eq!(reply["controls"][0]["state"], "disabled");
        let reply = click(session_id, name, None, None).await?;
        assert_eq!(reply["status"], "disabled", "{name}: {reply}");
        assert_eq!(reply["screenshot_fallback"], false);
        assert_eq!(reply["input_dispatch"], "not_dispatched");
    }
    let duplicates = describe("Duplicate action", None).await?;
    assert_eq!(duplicates["status"], "ambiguous", "{duplicates}");
    assert_eq!(duplicates["controls"].as_array().unwrap().len(), 2);
    let reply = click(session_id, "Duplicate action", Some("button"), None).await?;
    assert_eq!(reply["status"], "ambiguous", "{reply}");
    assert_eq!(reply["input_dispatch"], "not_dispatched");
    assert_eq!(reply["screenshot_fallback"], false);

    let reply = click(session_id, "Link with nested action", Some("link"), None).await?;
    assert_eq!(reply["status"], "unavailable", "{reply}");
    assert_eq!(reply["input_dispatch"], "not_dispatched");
    assert!(
        reply["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("A nested control may receive the click")),
        "{reply}"
    );

    verify_firefox_right_click(&x11, root, &scope, session_id).await?;

    for (name, role, expected) in [
        ("Contact email", Some("text_field"), "Email focused"),
        ("Share updates", Some("check_box"), "Updates selected"),
        ("Send application", Some("button"), "Application sent"),
        ("Save application", None, "Application saved"),
        (
            "Application details",
            Some("link"),
            "Application details opened",
        ),
    ] {
        let reply = click(session_id, name, role, Some(expected)).await?;
        assert_eq!(reply["status"], "sent", "{name}: {reply}");
        assert_eq!(reply["source"], "accessibility");
        assert_eq!(reply["input_dispatch"], "dispatched");
        assert_eq!(
            reply["verification"]["status"], "verified",
            "{name}: {reply}"
        );
        assert_eq!(reply["verification"]["control"]["name"], expected);
    }

    // Exercise the same screenshot and wheel sequence as browser form navigation.
    // Keep the pointer away from controls so hovering cannot change the target.
    tokio::time::sleep(Duration::from_millis(400)).await;
    for steps in [7, 14, -14, 7, -14, 14, 7, -14] {
        let frame = screenshot_metadata().await?;
        assert_eq!(
            frame["named_control_guidance"],
            crate::desktop::FALLBACK_GUIDANCE
        );
        let frame_id = frame["frame_id"].as_str().context("Missing frame ID")?;
        let result = timeout(
            Duration::from_secs(10),
            request(Request::Input(Action::Scroll(Scroll {
                session_id: session_id.to_owned(),
                frame_id: frame_id.to_owned(),
                x: 580,
                y: 360,
                verification_region: Some(Region {
                    x: 560,
                    y: 340,
                    width: 40,
                    height: 40,
                }),
                steps,
                axis: ScrollAxis::Vertical,
            }))),
        )
        .await??;
        assert_eq!(result["status"], "sent", "{result}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let tree = Tree::connect(&scope).await.map_err(anyhow::Error::msg)?;
    let (window, origin) = tree.find_window(&scope).await.map_err(anyhow::Error::msg)?;
    let address_controls = tree
        .find_controls(
            &window,
            origin,
            &scope,
            &query(ADDRESS_BAR, Some("combo_box")),
        )
        .await
        .map_err(anyhow::Error::msg)?;
    let [address] = address_controls.as_slice() else {
        anyhow::bail!("Expected one address bar");
    };
    let address_is_focused = async || {
        const FOCUSED: u32 = 12;
        let (_, states) = tree
            .role_and_state(address.identity.node.as_str())
            .await
            .map_err(anyhow::Error::msg)?;
        Ok::<_, anyhow::Error>(states.has(FOCUSED))
    };
    assert!(!address_is_focused().await?);
    let reply = click(session_id, ADDRESS_BAR, Some("combo_box"), None).await?;
    assert_eq!(reply["status"], "sent", "{reply}");
    wait_for_browser(address_is_focused)
        .await
        .context("Firefox did not focus the address bar")?;

    let tab_count = async || {
        let tabs = tree
            .collection_matches(&window, super::CollectionRule::for_control(Some("tab")))
            .await
            .map_err(anyhow::Error::msg)?
            .context("Firefox did not expose a tab collection")?;
        Ok::<_, anyhow::Error>(tabs.len())
    };
    let initial_tabs = tab_count().await?;
    assert!(initial_tabs > 0);
    let reply = describe("New Tab", Some("button")).await?;
    assert_eq!(reply["status"], "not_found", "{reply}");
    let reply = describe(NEW_TAB_BUTTON, Some("button")).await?;
    assert_eq!(reply["status"], "matched", "{reply}");
    let reply = click(session_id, NEW_TAB_BUTTON, Some("button"), None).await?;
    assert_eq!(reply["status"], "sent", "{reply}");
    wait_for_browser(async || Ok(tab_count().await? == initial_tabs + 1))
        .await
        .context("Firefox did not open a tab")?;
    // The accessible name can reappear while the tab animation still moves
    // the control. Wait for two consistent reads. Never retry the click.
    let previous = std::cell::Cell::new(None);
    wait_for_browser(async || {
        let reply = describe(ADDRESS_BAR, Some("combo_box")).await?;
        let current = if reply["status"] == "matched" {
            Some(serde_json::from_value::<Region>(
                reply["controls"][0]["bounds"].clone(),
            )?)
        } else {
            None
        };
        Ok(previous.replace(current) == current && current.is_some())
    })
    .await
    .context("Firefox did not expose a stable address bar after opening the tab")?;
    let reply = click(session_id, ADDRESS_BAR, Some("combo_box"), None).await?;
    assert_eq!(reply["status"], "sent", "{reply}");

    // A window from a different, unregistered process must have fresh readiness.
    let unregistered = x11.generate_id().await?;
    x11.create_window(
        0,
        unregistered,
        root.root,
        0,
        0,
        100,
        100,
        0,
        xproto::WindowClass::INPUT_OUTPUT,
        0,
        &xproto::CreateWindowAux::new(),
    )
    .await?
    .check()
    .await?;
    x11.map_window(unregistered).await?.check().await?;
    focus(&x11, root.root, active_window, unregistered).await?;
    assert_eq!(readiness().await?, "app_unregistered");
    let reply = describe("Save application", None).await?;
    assert_eq!(reply["status"], "unavailable", "{reply}");
    assert_eq!(reply["reason"], super::APP_ERROR);
    x11.destroy_window(unregistered).await?.check().await?;
    focus(&x11, root.root, active_window, xid).await?;
    assert_eq!(readiness().await?, "provider_registered");

    // The window manager's active-window hint alone does not grant access.
    x11.set_input_focus(xproto::InputFocus::PARENT, root.root, 0u32)
        .await?
        .check()
        .await?;
    assert_eq!(readiness().await?, "unknown");
    let reply = describe("Save application", None).await?;
    assert_eq!(reply["status"], "unavailable", "{reply}");
    let reply = click(session_id, "Save application", None, None).await?;
    assert_eq!(reply["status"], "unavailable", "{reply}");
    assert_eq!(reply["input_dispatch"], "not_dispatched");

    assert!(controller.state.lock().unwrap().last_screenshot.is_none());
    focus(&x11, root.root, active_window, xid).await?;
    let observed = controller.observe_accessibility(false).await;
    controller.activity(lease.generation, "active");
    let status = controller.status_with_readiness(observed);
    assert_eq!(
        status.structured_content.unwrap()["accessibility_readiness"]["status"],
        "unknown"
    );
    assert!(
        controller
            .state
            .lock()
            .unwrap()
            .can_enable_desktop_accessibility()
    );
    browser.kill().await?;
    Ok(())
}
