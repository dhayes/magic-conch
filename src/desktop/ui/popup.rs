use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use anyhow::Result;
use gdk4_x11::X11Surface;
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use tokio::{runtime::Handle, task::AbortHandle};
use x11rb_async::{
    protocol::xproto::{ConfigureWindowAux, ConnectionExt},
    rust_connection::RustConnection,
};

const WIDTH: i32 = 410;
const HEIGHT: i32 = 540;
const GAP: i32 = 8;
const CINNAMON_ICON_SIZE: i32 = 16;
const CINNAMON_ICON_PADDING: i32 = 5;

pub(super) struct Panel {
    window: gtk::ApplicationWindow,
    popup_buttons: gtk::Box,
    popup: Cell<bool>,
    revision: Rc<Cell<u64>>,
    placement: RefCell<Option<AbortHandle>>,
    runtime: Handle,
    full_height: i32,
}

impl Panel {
    pub(super) fn new(
        window: gtk::ApplicationWindow,
        popup_buttons: gtk::Box,
        close: gtk::Button,
        open: gtk::Button,
        runtime: Handle,
        full_height: i32,
    ) -> Rc<Self> {
        let panel = Rc::new(Self {
            window,
            popup_buttons,
            popup: Cell::new(false),
            revision: Rc::new(Cell::new(0)),
            placement: RefCell::new(None),
            runtime,
            full_height,
        });
        let weak = Rc::downgrade(&panel);
        close.connect_clicked(move |_| {
            if let Some(panel) = weak.upgrade() {
                panel.dismiss();
            }
        });
        let weak = Rc::downgrade(&panel);
        open.connect_clicked(move |_| {
            if let Some(panel) = weak.upgrade() {
                panel.show_window();
            }
        });
        let keys = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(&panel);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            if key == gdk::Key::Escape
                && !modifiers.contains(gdk::ModifierType::CONTROL_MASK)
                && let Some(panel) = weak.upgrade()
                && panel.popup.get()
            {
                panel.dismiss();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        panel.window.add_controller(keys);
        let weak = Rc::downgrade(&panel);
        panel.window.connect_is_active_notify(move |window| {
            let Some(panel) = weak.upgrade() else {
                return;
            };
            if window.is_active() || !panel.popup.get() || !window.is_visible() {
                return;
            }
            let revision = panel.revision.get();
            let weak = Rc::downgrade(&panel);
            // The tray sends activation separately from the desktop's focus change.
            glib::timeout_add_local_once(Duration::from_millis(150), move || {
                if let Some(panel) = weak.upgrade()
                    && panel.revision.get() == revision
                    && !panel.window.is_active()
                {
                    panel.dismiss();
                }
            });
        });
        let weak = Rc::downgrade(&panel);
        panel.window.connect_close_request(move |window| {
            if let Some(panel) = weak.upgrade()
                && panel.popup.get()
            {
                panel.dismiss();
                return glib::Propagation::Stop;
            }
            if let Some(app) = window.application() {
                app.quit();
            }
            glib::Propagation::Proceed
        });
        panel
    }

    fn next_revision(&self) -> u64 {
        if let Some(placement) = self.placement.borrow_mut().take() {
            placement.abort();
        }
        let revision = self.revision.get().wrapping_add(1);
        self.revision.set(revision);
        revision
    }

    fn dismiss(&self) {
        self.next_revision();
        self.window.hide();
    }

    fn hide_for_transition(&self) {
        self.window.hide();
        if self.x11_surface().is_some() {
            // A configure request already sent on another connection can
            // still be processed after cancellation. Retire its target XID.
            WidgetExt::unrealize(&self.window);
        }
    }

    pub(super) fn show_window(&self) {
        self.next_revision();
        if self.popup.replace(false) {
            self.hide_for_transition();
            self.window.set_decorated(true);
            self.window.set_resizable(true);
            self.window.set_default_size(460, self.full_height);
            self.window.remove_css_class("mcp-quick-panel");
            self.popup_buttons.set_visible(false);
            WidgetExt::realize(&self.window);
            self.set_skip_taskbar(false);
        }
        self.window.present();
    }

    pub(super) fn show_controls(&self, anchor: Option<(i32, i32)>, startup_id: Option<String>) {
        if anchor.is_some() && self.popup.get() && self.window.is_visible() {
            self.dismiss();
            return;
        }
        let revision = self.next_revision();
        self.popup.set(true);
        self.hide_for_transition();
        self.window.set_decorated(false);
        self.window.set_resizable(false);
        self.window.add_css_class("mcp-quick-panel");
        self.popup_buttons.set_visible(true);

        let display = WidgetExt::display(&self.window);
        let monitors = display.monitors();
        let monitor = anchor
            .and_then(|(x, y)| {
                monitors
                    .iter::<gdk::Monitor>()
                    .filter_map(Result::ok)
                    .find(|monitor| monitor.geometry().contains_point(x, y))
            })
            .or_else(|| monitors.item(0)?.downcast::<gdk::Monitor>().ok());
        let (width, height) = monitor
            .as_ref()
            .map(|monitor| {
                let bounds = monitor.geometry();
                (
                    WIDTH.min(bounds.width().saturating_sub(2 * GAP)),
                    HEIGHT.min(bounds.height().saturating_sub(2 * GAP)),
                )
            })
            .unwrap_or((WIDTH, HEIGHT));
        self.window.set_default_size(width, height);
        if let Some(startup_id) = startup_id {
            self.window.set_startup_id(&startup_id);
        }
        WidgetExt::realize(&self.window);
        self.set_skip_taskbar(true);
        self.window.present();

        if let Some((x, y)) = anchor
            && let Some(monitor) = monitor
            && let Some(surface) = self.x11_surface()
        {
            let bounds = monitor.geometry();
            if !bounds.contains_point(x, y) || (x == 0 && y == 0) {
                return;
            }
            let (x, y) = position(bounds, (x, y), (width, height), icon_center_offset());
            let scale = monitor.scale_factor();
            let xid = surface.xid() as u32;
            display.flush();
            let pending = self.runtime.spawn(async move {
                tokio::time::timeout(
                    Duration::from_millis(500),
                    place_x11(xid, x * scale, y * scale),
                )
                .await
            });
            self.placement.replace(Some(pending.abort_handle()));
            let current = self.revision.clone();
            glib::MainContext::default().spawn_local(async move {
                if let Ok(Ok(Err(error))) = pending.await
                    && current.get() == revision
                {
                    eprintln!("Could not position the tray controls: {error:#}");
                }
            });
        }
    }

    fn x11_surface(&self) -> Option<X11Surface> {
        self.window.surface()?.downcast().ok()
    }

    fn set_skip_taskbar(&self, skip: bool) {
        if let Some(surface) = self.x11_surface() {
            surface.set_skip_taskbar_hint(skip);
            surface.set_skip_pager_hint(skip);
        }
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        if let Some(placement) = self.placement.get_mut().take() {
            placement.abort();
        }
    }
}

fn icon_center_offset() -> i32 {
    if crate::desktop::is_cinnamon() {
        // XApp passes the applet's leading edge without its extent or theme padding.
        cinnamon_icon_size().unwrap_or(CINNAMON_ICON_SIZE) / 2 + CINNAMON_ICON_PADDING
    } else {
        0
    }
}

fn cinnamon_icon_size() -> Option<i32> {
    let schema = gio::SettingsSchemaSource::default()?.lookup("org.cinnamon", true)?;
    if !schema.has_key("panel-zone-symbolic-icon-sizes") || !schema.has_key("enabled-applets") {
        return None;
    }
    let settings = gio::Settings::new_full(&schema, None::<&gio::SettingsBackend>, None);
    let applets = settings.strv("enabled-applets");
    configured_icon_size(
        applets.iter().map(|entry| entry.as_str()),
        &settings.string("panel-zone-symbolic-icon-sizes"),
    )
}

fn configured_icon_size<'a>(
    applets: impl IntoIterator<Item = &'a str>,
    sizes: &str,
) -> Option<i32> {
    let sizes = serde_json::from_str::<Vec<serde_json::Value>>(sizes).ok()?;
    let mut icon_sizes = applets.into_iter().filter_map(|applet| {
        let mut fields = applet.split(':');
        let panel: u64 = fields.next()?.strip_prefix("panel")?.parse().ok()?;
        let zone = fields.next()?;
        if fields.nth(1)? != "xapp-status@cinnamon.org" {
            return None;
        }
        let panel_sizes = sizes
            .iter()
            .find(|entry| entry["panelId"].as_u64() == Some(panel))?;
        Some(panel_sizes[zone].as_i64()?.clamp(10, 50) as i32)
    });
    let first = icon_sizes.next()?;
    icon_sizes.all(|size| size == first).then_some(first)
}

fn position(
    bounds: gdk::Rectangle,
    (anchor_x, anchor_y): (i32, i32),
    (width, height): (i32, i32),
    icon_center_offset: i32,
) -> (i32, i32) {
    let (left, top) = (bounds.x(), bounds.y());
    let (right, bottom) = (left + bounds.width(), top + bounds.height());
    let near_top_or_bottom = (anchor_y - top).min(bottom - anchor_y) <= 48;
    let near_left_or_right = (anchor_x - left).min(right - anchor_x) <= 48;
    let below = anchor_y - top <= bottom - anchor_y;
    let beside = anchor_x - left <= right - anchor_x;
    let (x, y) = if near_left_or_right && !near_top_or_bottom {
        (
            if beside {
                anchor_x + GAP
            } else {
                anchor_x - width - GAP
            },
            anchor_y + icon_center_offset - height / 2,
        )
    } else {
        (
            anchor_x + icon_center_offset - width / 2,
            if below {
                anchor_y + GAP
            } else {
                anchor_y - height - GAP
            },
        )
    };
    (
        x.clamp(left, (right - width).max(left)),
        y.clamp(top, (bottom - height).max(top)),
    )
}

async fn place_x11(window: u32, x: i32, y: i32) -> Result<()> {
    let (connection, _, drive) = RustConnection::connect(None).await?;
    let configure = async {
        connection
            .configure_window(window, &ConfigureWindowAux::new().x(x).y(y))
            .await?
            .check()
            .await?;
        Ok(())
    };
    tokio::select! {
        result = configure => result,
        result = drive => Err(result.unwrap_err().into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centers_along_panel_edges_and_clamps_to_the_clicked_monitor() {
        let bounds = gdk::Rectangle::new(-1920, 0, 1920, 1080);
        let size = (WIDTH, HEIGHT);
        assert_eq!(position(bounds, (-700, 1040), size, 0), (-905, 492));
        assert_eq!(position(bounds, (-700, 16), size, 0), (-905, 24));
        assert_eq!(position(bounds, (-26, 1040), size, 0), (-410, 492));
        assert_eq!(position(bounds, (-1900, 16), size, 0), (-1920, 24));
        assert_eq!(position(bounds, (-1900, 520), size, 0), (-1892, 250));
        assert_eq!(position(bounds, (-20, 520), size, 0), (-438, 250));
    }

    #[test]
    fn centers_on_cinnamon_icon_slot_from_the_applets_leading_edge() {
        let bounds = gdk::Rectangle::new(0, 0, 1920, 1200);
        let size = (WIDTH, HEIGHT);
        let offset = CINNAMON_ICON_SIZE / 2 + CINNAMON_ICON_PADDING;
        assert_eq!(position(bounds, (1701, 1160), size, offset), (1509, 612));
        assert_eq!(position(bounds, (20, 520), size, offset), (28, 263));
    }

    #[test]
    fn reads_the_symbolic_icon_size_for_the_tray_applets_zone() {
        let sizes = r#"[{"panelId":1,"left":16,"right":24},{"panelId":2,"left":32}]"#;
        let first = "panel1:right:1:xapp-status@cinnamon.org:4";
        let second = "panel2:left:0:xapp-status@cinnamon.org:6";
        assert_eq!(configured_icon_size([first], sizes), Some(24));
        assert_eq!(configured_icon_size([second], sizes), Some(32));
        assert_eq!(configured_icon_size([first, second], sizes), None);
    }
}
