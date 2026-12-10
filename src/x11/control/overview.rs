use std::collections::HashSet;
use std::time::Duration;

use tokio::time::{Instant, timeout_at};
use x11rb_async::protocol::randr::ConnectionExt as _;

use crate::{
    desktop::focus_context::{KeyboardFocusCheck, WindowMatch},
    input::KeyboardFocus,
    observation::desktop::{DesktopWindow, WindowState, WindowVisibility},
};

use super::*;

const MAX_CLIENTS: usize = 96;
const MAX_VISIBLE_WINDOWS: usize = 24;
const MAX_DOCKS: usize = 8;
const SNAPSHOT_TIMEOUT: Duration = Duration::from_millis(650);
const SCAN_BUDGET: Duration = Duration::from_millis(150);

pub(crate) struct DesktopOverview {
    pub(crate) display_name: Option<String>,
    pub(crate) size_px: [i32; 2],
    pub(crate) windows: Vec<DesktopWindow>,
    pub(crate) coverage: &'static str,
    pub(crate) docks: Vec<DockSurface>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DockSurface {
    pub(crate) xid: u32,
    pub(crate) pid: u32,
    pub(crate) window: Geometry,
    pub(crate) visible: Vec<Geometry>,
}

struct Atoms {
    clients: u32,
    active: u32,
    window_type: u32,
    dock: u32,
    desktop: u32,
    state: u32,
    opacity: u32,
    hidden: u32,
    fullscreen: u32,
    vert: u32,
    horz: u32,
}

impl Atoms {
    async fn read(control: &Control) -> Result<Self> {
        let (
            clients,
            active,
            window_type,
            dock,
            desktop,
            state,
            opacity,
            hidden,
            fullscreen,
            vert,
            horz,
        ) = try_join!(
            control.atom(b"_NET_CLIENT_LIST_STACKING"),
            control.atom(b"_NET_ACTIVE_WINDOW"),
            control.atom(b"_NET_WM_WINDOW_TYPE"),
            control.atom(b"_NET_WM_WINDOW_TYPE_DOCK"),
            control.atom(b"_NET_WM_WINDOW_TYPE_DESKTOP"),
            control.atom(b"_NET_WM_STATE"),
            control.atom(b"_NET_WM_WINDOW_OPACITY"),
            control.atom(b"_NET_WM_STATE_HIDDEN"),
            control.atom(b"_NET_WM_STATE_FULLSCREEN"),
            control.atom(b"_NET_WM_STATE_MAXIMIZED_VERT"),
            control.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ"),
        )?;
        Ok(Self {
            clients,
            active,
            window_type,
            dock,
            desktop,
            state,
            opacity,
            hidden,
            fullscreen,
            vert,
            horz,
        })
    }

    fn window_state(&self, states: &[u32]) -> WindowState {
        if states.contains(&self.fullscreen) {
            WindowState::Fullscreen
        } else {
            match (states.contains(&self.horz), states.contains(&self.vert)) {
                (true, true) => WindowState::Maximized,
                (false, false) => WindowState::Normal,
                _ => WindowState::Unknown,
            }
        }
    }
}

enum Surface {
    Window(DesktopWindow),
    Dock(DockSurface),
}

impl Sharing {
    pub(crate) async fn match_keyboard_focus(
        &self,
        window: &WindowMatch,
        report_mismatch: bool,
    ) -> Result<KeyboardFocusCheck> {
        ensure!(self.control_enabled(), "X11 sharing is view-only");
        let native = &self.native;
        timeout(
            SNAPSHOT_TIMEOUT,
            native.while_grabbed(native.match_keyboard_focus(window, report_mismatch)),
        )
        .await
        .context("Timed out checking X11 workflow focus")?
    }

    pub(crate) async fn desktop_overview(&self) -> Result<DesktopOverview> {
        let _trace = crate::desktop::diagnostics::Span::begin("X11 window inventory");
        self.capture.check_layout().await?;
        let native = &self.native;
        let overview = timeout(SNAPSHOT_TIMEOUT, async {
            let atoms = Atoms::read(native).await?;
            // Use one short read-only snapshot so a covering window cannot move
            // while native stacking and clipping evidence are being assembled.
            native
                .while_grabbed(native.read_desktop_overview(&atoms, self.monitor.output))
                .await
        })
        .await
        .context("Timed out checking the shared X11 display")??;
        self.capture.check_layout().await?;
        Ok(overview)
    }

    pub(crate) async fn recheck_dock_pointer(&self, dock: &DockSurface) -> Result<()> {
        ensure!(self.control_enabled(), "X11 sharing is view-only");
        timeout(X11_TIMEOUT, self.native.check_pointer_in_window(dock.xid))
            .await
            .context("Timed out checking the X11 panel pointer destination")?
    }
}

impl Control {
    async fn match_keyboard_focus(
        &self,
        window: &WindowMatch,
        report_mismatch: bool,
    ) -> Result<KeyboardFocusCheck> {
        self.check_screen().await?;
        let active = self.atom(b"_NET_ACTIVE_WINDOW").await?;
        let Some((xid, leaf)) = self.read_active_input_focus(active).await? else {
            return Ok(KeyboardFocusCheck::Miss);
        };
        // Use the same ancestry and monitor checks as X11 keyboard dispatch.
        // The server grab keeps the scope and metadata tied to this focus.
        if self.focused_window(Some(xid)).await.ok() != Some(leaf) {
            return Ok(KeyboardFocusCheck::Miss);
        }
        let attrs = self.window_attributes(xid).await?;
        if attrs.class != xproto::WindowClass::INPUT_OUTPUT
            || attrs.map_state != xproto::MapState::VIEWABLE
            || attrs.override_redirect
        {
            return Ok(KeyboardFocusCheck::Miss);
        }
        let app = if report_mismatch || window.app.is_some() {
            self.window_class(xid).await?
        } else {
            None
        };
        let mismatch = |reason| {
            if report_mismatch {
                KeyboardFocusCheck::Mismatch {
                    window_id: xid,
                    app: app.clone(),
                    reason,
                }
            } else {
                KeyboardFocusCheck::Miss
            }
        };
        if let Some(expected) = &window.app
            && !app
                .as_deref()
                .is_some_and(|class| class.eq_ignore_ascii_case(expected))
        {
            return Ok(mismatch("app_mismatch"));
        }
        if let Some(needle) = &window.title_contains {
            let (property, utf8) =
                try_join!(self.atom(b"_NET_WM_NAME"), self.atom(b"UTF8_STRING"))?;
            if !self
                .window_title(xid, property, utf8)
                .await?
                .is_some_and(|title| title.contains_case_insensitive(needle))
            {
                return Ok(mismatch("title_mismatch"));
            }
        }
        Ok(KeyboardFocusCheck::Matched(KeyboardFocus {
            leaf,
            managed_window: Some(xid),
        }))
    }

    async fn read_desktop_overview(&self, atoms: &Atoms, output: u32) -> Result<DesktopOverview> {
        self.check_screen().await?;
        ensure!(atoms.clients != 0, "X11 window stacking is unavailable");
        let (clients, truncated) = self
            .overview_property(
                self.root,
                atoms.clients,
                xproto::AtomEnum::WINDOW,
                MAX_CLIENTS,
            )
            .await?
            .context("X11 window stacking is unavailable")?;
        // A truncated stacking list can omit the topmost managed windows. Native
        // QueryTree checks still consider all windows covering each candidate.
        let mut partial = truncated;
        let display_name = self.output_name(output).await.ok().flatten();
        let focused = match self.active_input_focus(atoms.active).await {
            Ok((xid, focus)) if self.check_focus_ancestry(focus, xid).await.is_ok() => Some(xid),
            _ => None,
        };
        let mut seen = HashSet::new();
        let outcomes = stream::iter(clients.into_iter().rev().filter(|xid| seen.insert(*xid)))
            .map(|xid| self.overview_surface(xid, atoms, focused))
            .buffered(8);
        let mut windows = Vec::new();
        let mut docks = Vec::new();
        tokio::pin!(outcomes);
        let deadline = Instant::now() + SCAN_BUDGET;
        loop {
            let outcome = match timeout_at(deadline, outcomes.next()).await {
                Ok(Some(outcome)) => outcome,
                Ok(None) => break,
                Err(_) => {
                    partial = true;
                    break;
                }
            };
            match outcome {
                Ok(Some(Surface::Window(window))) if windows.len() < MAX_VISIBLE_WINDOWS => {
                    windows.push(window);
                }
                Ok(Some(Surface::Dock(dock))) if docks.len() < MAX_DOCKS => docks.push(dock),
                Ok(Some(_)) | Err(_) => partial = true,
                Ok(None) => {}
            }
        }
        windows.sort_by_key(|window| window.focused != Some(true));
        Ok(DesktopOverview {
            display_name,
            size_px: [self.geometry.width, self.geometry.height],
            windows,
            coverage: if partial { "partial" } else { "complete" },
            docks,
        })
    }

    async fn output_name(&self, output: u32) -> Result<Option<String>> {
        let reply = self
            .connection
            .randr_get_output_info(output, self.layout.config_timestamp())
            .await?
            .reply()
            .await?;
        Ok(
            (reply.status == x11rb_async::protocol::randr::SetConfig::SUCCESS && reply.crtc != 0)
                .then(|| label(&reply.name))
                .flatten(),
        )
    }

    async fn overview_surface(
        &self,
        xid: u32,
        atoms: &Atoms,
        focused: Option<u32>,
    ) -> Result<Option<Surface>> {
        ensure!(xid > 1 && xid != self.root, "Invalid managed X11 window");
        let attrs = self.window_attributes(xid).await?;
        if attrs.class != xproto::WindowClass::INPUT_OUTPUT
            || attrs.map_state != xproto::MapState::VIEWABLE
            || attrs.override_redirect
        {
            return Ok(None);
        }
        let (types, states, stack) = try_join!(
            self.overview_property(xid, atoms.window_type, xproto::AtomEnum::ATOM, 16),
            self.overview_property(xid, atoms.state, xproto::AtomEnum::ATOM, 24),
            self.window_stack(xid),
        )?;
        ensure!(
            !types.as_ref().is_some_and(|(_, truncated)| *truncated)
                && !states.as_ref().is_some_and(|(_, truncated)| *truncated),
            "X11 window metadata exceeds the overview limit"
        );
        let types = types.map_or_else(Vec::new, |(types, _)| types);
        let states = states.map_or_else(Vec::new, |(states, _)| states);
        if types.contains(&atoms.desktop) || states.contains(&atoms.hidden) {
            return Ok(None);
        }
        let layout = self.window_layout(stack).await?;
        let client = layout.client;
        let Some(intersection) = client.intersection(self.geometry) else {
            return Ok(None);
        };
        let visible = self.visible_window(layout, None, atoms.opacity).await?;
        if visible.is_empty() {
            return Ok(None);
        }
        if types.first() == Some(&atoms.dock) {
            return Ok(Some(Surface::Dock(DockSurface {
                xid,
                pid: self.local_window_pid(xid).await?,
                window: client,
                visible,
            })));
        }
        let visibility = if visible.as_slice() == [client] {
            WindowVisibility::FullyVisible
        } else {
            WindowVisibility::PartiallyVisible
        };
        Ok(Some(Surface::Window(DesktopWindow {
            app: self.window_class(xid).await?,
            focused: focused.map(|active| active == xid),
            state: atoms.window_state(&states),
            visibility,
            size_px: [client.width, client.height],
            shared_bounds_px: Region {
                x: u32::try_from(intersection.x - self.geometry.x)?,
                y: u32::try_from(intersection.y - self.geometry.y)?,
                width: u32::try_from(intersection.width)?,
                height: u32::try_from(intersection.height)?,
            },
        })))
    }

    async fn overview_property(
        &self,
        xid: u32,
        property: u32,
        kind: xproto::AtomEnum,
        limit: usize,
    ) -> Result<Option<(Vec<u32>, bool)>> {
        if property == 0 {
            return Ok(None);
        }
        let reply = self
            .connection
            .get_property(false, xid, property, kind, 0, limit as u32)
            .await?
            .reply()
            .await?;
        if reply.type_ == 0 {
            return Ok(None);
        }
        ensure!(
            reply.type_ == u32::from(kind) && reply.format == 32,
            "Unexpected X11 window metadata format"
        );
        Ok(reply
            .value32()
            .map(|words| (words.collect(), reply.bytes_after > 0)))
    }

    async fn window_class(&self, xid: u32) -> Result<Option<String>> {
        let reply = self
            .connection
            .get_property(
                false,
                xid,
                xproto::AtomEnum::WM_CLASS,
                xproto::AtomEnum::STRING,
                0,
                64,
            )
            .await?
            .reply()
            .await?;
        Ok((reply.type_ == u32::from(xproto::AtomEnum::STRING)
            && reply.format == 8
            && reply.bytes_after == 0)
            .then(|| app_class(&reply.value))
            .flatten())
    }
}

fn app_class(value: &[u8]) -> Option<String> {
    let value = value.strip_suffix(&[0])?;
    let mut parts = value.split(|&byte| byte == 0);
    let _instance = parts.next()?;
    let class = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    label(class)
}

fn label(bytes: &[u8]) -> Option<String> {
    (!bytes.is_empty()
        && bytes.len() <= 96
        && bytes
            .iter()
            .all(|&byte| byte.is_ascii_graphic() || byte == b' '))
    .then(|| String::from_utf8_lossy(bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overview_exposes_only_the_wm_class_and_rejects_malformed_values() {
        assert_eq!(
            app_class(b"private-instance\0Firefox\0").as_deref(),
            Some("Firefox")
        );
        assert_eq!(app_class(b"instance\0class"), None);
        assert_eq!(app_class(b"instance\0\0"), None);
        assert_eq!(app_class(b"instance\0class\0extra\0"), None);
        assert_eq!(app_class(b"instance\0class\n\0"), None);
    }
}
