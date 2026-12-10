use std::{collections::HashMap, sync::Mutex};

use anyhow::{Context as _, Result, ensure};
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use tokio::{time::timeout, try_join};
use x11rb_async::protocol::{
    res::{self, ConnectionExt as _},
    shape::{self, ConnectionExt as _},
    xproto::{self, ConnectionExt as _},
};

use crate::verification::Region;

use super::{Control, X11_TIMEOUT};
use crate::x11::{Geometry, Sharing};

#[path = "cinnamon.rs"]
mod cinnamon;
#[path = "overview.rs"]
mod overview;
pub(crate) use overview::DockSurface;

#[derive(Default)]
pub(super) struct KnownAtoms(Mutex<HashMap<&'static [u8], xproto::Atom>>);

impl KnownAtoms {
    async fn get(
        &self,
        name: &'static [u8],
        lookup: impl Future<Output = Result<xproto::Atom>>,
    ) -> Result<xproto::Atom> {
        if let Some(&atom) = self.0.lock().unwrap().get(name) {
            return Ok(atom);
        }
        let atom = lookup.await?;
        // An existing X11 atom lives for the server generation. A missing atom
        // can appear later (e.g. after the window manager starts).
        if atom != 0 {
            self.0.lock().unwrap().insert(name, atom);
        }
        Ok(atom)
    }
}

pub(super) const MAX_WINDOW_DEPTH: usize = 16;
const MAX_WINDOWS_ABOVE: usize = 128;
const MAX_CLIENT_CHILDREN: usize = 32;
const MAX_VISIBLE_RECTANGLES: usize = 256;

/// Native title evidence. Titles stay out of responses, errors and debug output.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct WindowTitle(Box<str>);

impl std::fmt::Debug for WindowTitle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<window title>")
    }
}

impl WindowTitle {
    pub(crate) fn matches(&self, name: &str) -> bool {
        self.0.as_ref() == name
    }

    fn contains_case_insensitive(&self, needle: &str) -> bool {
        self.0.to_lowercase().contains(&needle.to_lowercase())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AccessibilityScope {
    pub(crate) xid: u32,
    pub(crate) focus: u32,
    pub(crate) pid: u32,
    pub(crate) monitor: Geometry,
    pub(crate) window: Geometry,
    pub(crate) content: Option<Geometry>,
    pub(crate) frame: Option<Geometry>,
    pub(crate) title: Option<WindowTitle>,
    pub(crate) wm_frame: Option<Geometry>,
}

impl Sharing {
    pub(crate) async fn accessibility_scope(&self) -> Result<AccessibilityScope> {
        Ok(self.accessibility_visible_regions().await?.0)
    }

    pub(crate) async fn recheck_accessibility_scope(
        &self,
        expected: &AccessibilityScope,
        targets: &[Region],
    ) -> Result<()> {
        let (current, visible) = self.accessibility_visible_regions().await?;
        ensure!(
            targets
                .iter()
                .all(|&target| current.contains_visible(&visible, target)),
            "The control is obscured or outside the focused X11 window"
        );
        ensure!(
            current == *expected,
            "The focused X11 window changed during lookup"
        );
        Ok(())
    }

    pub(crate) async fn recheck_accessibility_pointer(
        &self,
        scope: &AccessibilityScope,
    ) -> Result<()> {
        ensure!(self.control_enabled(), "X11 sharing is view-only");
        let control = &self.native;
        timeout(X11_TIMEOUT, control.check_pointer_in_window(scope.xid))
            .await
            .context("Timed out checking the X11 pointer window")?
    }

    pub(crate) async fn accessibility_visible_regions(
        &self,
    ) -> Result<(AccessibilityScope, Vec<Geometry>)> {
        let ((), scope) = try_join!(
            async { Ok::<_, anyhow::Error>(self.capture.check_layout().await?) },
            async {
                timeout(X11_TIMEOUT, async {
                    self.native.accessibility_snapshot().await
                })
                .await
                .context("Timed out checking X11 accessibility scope")?
            },
        )?;
        Ok(scope)
    }
}

impl AccessibilityScope {
    pub(crate) fn contains_visible(&self, visible: &[Geometry], region: Region) -> bool {
        self.monitor
            .display_region(region)
            .is_ok_and(|area| visible.iter().any(|rect| rect.contains(area)))
    }
}

impl Control {
    pub(super) async fn check_pointer_in_window(&self, expected: xproto::Window) -> Result<()> {
        // X11 InputOnly windows do not obscure pixels but can receive the click.
        let mut window = self.root;
        for _ in 0..MAX_WINDOW_DEPTH {
            let pointer = self.connection.query_pointer(window).await?.reply().await?;
            ensure!(
                pointer.same_screen && pointer.child != 0,
                "The pointer is outside the target window"
            );
            if pointer.child == expected {
                return Ok(());
            }
            window = pointer.child;
        }
        anyhow::bail!("The X11 pointer window could not be verified");
    }

    async fn accessibility_snapshot(&self) -> Result<(AccessibilityScope, Vec<Geometry>)> {
        self.check_screen().await?;
        let (active_atom, opacity_atom, frame_extents_atom, title_atom, utf8_atom) = try_join!(
            self.atom(b"_NET_ACTIVE_WINDOW"),
            self.atom(b"_NET_WM_WINDOW_OPACITY"),
            self.atom(b"_NET_FRAME_EXTENTS"),
            self.atom(b"_NET_WM_NAME"),
            self.atom(b"UTF8_STRING"),
        )?;
        let (xid, focus) = self.active_input_focus(active_atom).await?;
        let (pid, attributes, (), stack, decoration_widths, title) = try_join!(
            self.local_window_pid(xid),
            self.window_attributes(xid),
            self.check_focus_ancestry(focus, xid),
            self.window_stack(xid),
            self.decoration_widths(xid, frame_extents_atom),
            self.window_title(xid, title_atom, utf8_atom),
        )?;
        ensure!(
            attributes.class == xproto::WindowClass::INPUT_OUTPUT
                && attributes.map_state == xproto::MapState::VIEWABLE
                && !attributes.override_redirect,
            "The focused X11 window is unavailable"
        );

        let layout = self.window_layout(stack).await?;
        let client = layout.client;
        let frame = layout.frame;
        let content = self
            .content_drawable(xid, client, pid)
            .await
            .unwrap_or(None);
        let visible = self.visible_window(layout, content, opacity_atom).await?;
        ensure!(
            !visible.is_empty(),
            "The focused X11 window or control is obscured"
        );
        ensure!(
            self.active_input_focus(active_atom).await? == (xid, focus),
            "The focused X11 window changed during lookup"
        );
        Ok((
            AccessibilityScope {
                xid,
                focus,
                pid,
                monitor: self.geometry,
                window: client,
                content: content.map(|(_, bounds)| bounds),
                frame,
                title,
                wm_frame: decoration_widths.and_then(|[left, right, top, bottom]| {
                    Some(Geometry {
                        x: client.x.checked_sub(left)?,
                        y: client.y.checked_sub(top)?,
                        width: client.width.checked_add(left)?.checked_add(right)?,
                        height: client.height.checked_add(top)?.checked_add(bottom)?,
                    })
                }),
            },
            visible,
        ))
    }

    async fn window_layout(&self, stack: Vec<StackEntry>) -> Result<WindowLayout> {
        // Derive native coordinates from root down so a translated coordinate
        // cannot wrap at X11's signed 16-bit protocol boundary.
        let mut parent_origin = (0, 0);
        let mut path = Vec::with_capacity(stack.len());
        let mut above = Vec::new();
        for entry in stack.iter().rev() {
            let bounds = self.window_bounds(entry.window, parent_origin).await?;
            above.extend(entry.above.iter().map(|&window| (window, parent_origin)));
            parent_origin = (bounds.inner.x, bounds.inner.y);
            path.push((entry.window, bounds));
        }
        let client = path
            .last()
            .context("The X11 window hierarchy is unavailable")?
            .1
            .inner;
        let frame = path
            .first()
            .map(|(_, bounds)| bounds.outer)
            .filter(|&outer| path.len() <= 2 && outer != client && outer.contains(client));
        Ok(WindowLayout {
            client,
            frame,
            path,
            above,
        })
    }

    async fn visible_window(
        &self,
        layout: WindowLayout,
        content: Option<(xproto::Window, Geometry)>,
        opacity_atom: xproto::Atom,
    ) -> Result<Vec<Geometry>> {
        let control_bounds = content.map_or(layout.client, |(_, bounds)| bounds);
        let Some(on_display) = control_bounds.intersection(self.geometry) else {
            return Ok(Vec::new());
        };
        let mut visible = vec![on_display];
        for (window, bounds) in layout.path {
            // Intersect with each containing X11 drawable and its custom clipping, if any.
            self.check_window_opacity(window, opacity_atom).await?;
            self.clip_visible(window, bounds.inner, &mut visible)
                .await?;
            if visible.is_empty() {
                return Ok(visible);
            }
        }
        if let Some((drawable, bounds)) = content {
            self.check_window_opacity(drawable, opacity_atom).await?;
            self.clip_visible(drawable, bounds, &mut visible).await?;
        }

        // QueryTree is bottom-to-top and includes override-redirect popups. A mapped
        // sibling above the client or its frame can cover it, even without taking
        // focus. Treat its whole rectangle as an occluder when its pixels are unknown.
        let occluders = stream::iter(layout.above)
            .map(|(window, origin)| self.occluder_bounds(window, origin))
            .buffer_unordered(16)
            .try_collect::<Vec<_>>()
            .await?;
        for occluder in occluders.into_iter().flatten() {
            visible = visible
                .into_iter()
                .flat_map(|rect| rect.without(occluder))
                .collect();
            ensure!(
                visible.len() <= MAX_VISIBLE_RECTANGLES,
                "X11 visibility is too complex to verify"
            );
        }
        Ok(visible)
    }

    async fn content_drawable(
        &self,
        window: xproto::Window,
        client: Geometry,
        pid: u32,
    ) -> Result<Option<(xproto::Window, Geometry)>> {
        let children = self.window_tree(window).await?.children;
        if children.len() > MAX_CLIENT_CHILDREN {
            return Ok(None);
        }
        let drawables = stream::iter(children)
            .map(|child| async move {
                let attributes = self.window_attributes(child).await?;
                Ok::<_, anyhow::Error>(
                    (attributes.class == xproto::WindowClass::INPUT_OUTPUT
                        && attributes.map_state == xproto::MapState::VIEWABLE)
                        .then_some(child),
                )
            })
            .buffered(8)
            .try_filter_map(|drawable| std::future::ready(Ok(drawable)))
            .try_collect::<Vec<_>>()
            .await?;
        let [drawable] = drawables.as_slice() else {
            return Ok(None);
        };
        let bounds = self.window_bounds(*drawable, (client.x, client.y)).await?;
        let inset = bounds.inner.x - client.x;
        // Client-side decorations can leave a uniform margin around a single
        // drawable. Accept its exact rectangle only when the client owns it.
        if inset <= 0
            || bounds.inner != bounds.outer
            || bounds.inner.y - client.y != inset
            || bounds.inner.width + 2 * inset != client.width
            || bounds.inner.height + 2 * inset != client.height
            || self.local_window_pid(*drawable).await.ok() != Some(pid)
        {
            return Ok(None);
        }
        Ok(Some((*drawable, bounds.inner)))
    }

    async fn atom(&self, name: &'static [u8]) -> Result<xproto::Atom> {
        self.known_atoms
            .get(name, async {
                Ok(self
                    .connection
                    .intern_atom(true, name)
                    .await?
                    .reply()
                    .await?
                    .atom)
            })
            .await
    }

    pub(super) async fn managed_client_and_focus(&self) -> Result<(u32, u32)> {
        self.active_input_focus(self.atom(b"_NET_ACTIVE_WINDOW").await?)
            .await
    }

    async fn active_input_focus(&self, active_atom: xproto::Atom) -> Result<(u32, u32)> {
        self.read_active_input_focus(active_atom)
            .await?
            .context("A managed X11 window must be focused")
    }

    async fn read_active_input_focus(
        &self,
        active_atom: xproto::Atom,
    ) -> Result<Option<(u32, u32)>> {
        ensure!(active_atom != 0, "X11 window manager state is unavailable");
        let (active, focus) = try_join!(
            async {
                Ok::<_, anyhow::Error>(
                    self.connection
                        .get_property(
                            false,
                            self.root,
                            active_atom,
                            xproto::AtomEnum::WINDOW,
                            0,
                            1,
                        )
                        .await?
                        .reply()
                        .await?,
                )
            },
            async {
                Ok::<_, anyhow::Error>(
                    self.connection
                        .get_input_focus()
                        .await?
                        .reply()
                        .await?
                        .focus,
                )
            },
        )?;
        let xid = active
            .value32()
            .and_then(|mut values| values.next())
            .unwrap_or_default();
        Ok((active.type_ == u32::from(xproto::AtomEnum::WINDOW)
            && active.bytes_after == 0
            && xid > 1
            && xid != self.root
            && focus > 1
            && focus != self.root)
            .then_some((xid, focus)))
    }

    async fn check_window_opacity(
        &self,
        window: xproto::Window,
        opacity_atom: xproto::Atom,
    ) -> Result<()> {
        if opacity_atom == 0 {
            return Ok(());
        }
        let opacity = self
            .connection
            .get_property(
                false,
                window,
                opacity_atom,
                xproto::AtomEnum::CARDINAL,
                0,
                1,
            )
            .await?
            .reply()
            .await?;
        ensure!(
            opacity.type_ == 0
                || (opacity.type_ == u32::from(xproto::AtomEnum::CARDINAL)
                    && opacity.bytes_after == 0
                    && opacity.value32().and_then(|mut values| values.next()) == Some(u32::MAX)),
            "The focused X11 window has uncertain opacity"
        );
        Ok(())
    }

    async fn window_title(
        &self,
        xid: xproto::Window,
        property: xproto::Atom,
        utf8: xproto::Atom,
    ) -> Result<Option<WindowTitle>> {
        if property == 0 || utf8 == 0 {
            return Ok(None);
        }
        let reply = self
            .connection
            .get_property(false, xid, property, utf8, 0, 256)
            .await?
            .reply()
            .await?;
        if reply.type_ != utf8 || reply.format != 8 || reply.bytes_after != 0 {
            return Ok(None);
        }
        Ok(std::str::from_utf8(&reply.value)
            .ok()
            .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
            .map(|s| WindowTitle(s.into())))
    }

    async fn decoration_widths(
        &self,
        window: xproto::Window,
        frame_extents_atom: xproto::Atom,
    ) -> Result<Option<[i32; 4]>> {
        if frame_extents_atom == 0 {
            return Ok(None);
        }
        let extents = self
            .connection
            .get_property(
                false,
                window,
                frame_extents_atom,
                xproto::AtomEnum::CARDINAL,
                0,
                4,
            )
            .await?
            .reply()
            .await?;
        if extents.type_ != u32::from(xproto::AtomEnum::CARDINAL)
            || extents.bytes_after != 0
            || extents.value_len != 4
        {
            return Ok(None);
        }
        // The property lists the left, right, top and bottom decoration widths.
        Ok(extents.value32().and_then(|mut widths| {
            // X11 window dimensions are 16-bit. Reject implausible extents
            // before doing coordinate arithmetic with a client-authored property.
            let mut next = || u16::try_from(widths.next()?).ok().map(i32::from);
            Some([next()?, next()?, next()?, next()?])
        }))
    }

    async fn check_focus_ancestry(
        &self,
        mut focus: xproto::Window,
        xid: xproto::Window,
    ) -> Result<()> {
        for _ in 0..MAX_WINDOW_DEPTH {
            if focus == xid {
                return Ok(());
            }
            if focus == self.root {
                break;
            }
            focus = self.window_tree(focus).await?.parent;
        }
        anyhow::bail!("X11 input focus is outside the active window");
    }

    async fn local_window_pid(&self, xid: xproto::Window) -> Result<u32> {
        let version = self
            .connection
            .res_query_version(1, 2)
            .await?
            .reply()
            .await?;
        ensure!(
            (version.server_major, version.server_minor) >= (1, 2),
            "X11 process attribution is unavailable"
        );
        let specs = [res::ClientIdSpec {
            client: xid,
            mask: res::ClientIdMask::LOCAL_CLIENT_PID,
        }];
        let reply = self
            .connection
            .res_query_client_ids(&specs)
            .await?
            .reply()
            .await?;
        if let [id] = reply.ids.as_slice()
            && id.spec.mask == res::ClientIdMask::LOCAL_CLIENT_PID
            && let [pid] = id.value.as_slice()
            && (1..=i32::MAX as u32).contains(pid)
        {
            return Ok(*pid);
        }
        anyhow::bail!("X11 could not attribute the focused window to a local process");
    }

    async fn window_tree(&self, window: xproto::Window) -> Result<xproto::QueryTreeReply> {
        let tree = self.connection.query_tree(window).await?.reply().await?;
        ensure!(
            tree.root == self.root,
            "The X11 window is on another screen"
        );
        Ok(tree)
    }

    async fn window_stack(&self, mut window: xproto::Window) -> Result<Vec<StackEntry>> {
        let mut stack = Vec::new();
        let mut windows_above = 0;
        let mut tree = self.window_tree(window).await?;
        for _ in 0..MAX_WINDOW_DEPTH {
            let parent = tree.parent;
            tree = self.window_tree(parent).await?;
            let position = tree
                .children
                .iter()
                .position(|&child| child == window)
                .context("The X11 window hierarchy changed during lookup")?;
            let above = &tree.children[position + 1..];
            windows_above += above.len();
            ensure!(
                windows_above <= MAX_WINDOWS_ABOVE,
                "The X11 window stack is too large to verify"
            );
            stack.push(StackEntry {
                window,
                above: above.to_vec(),
            });
            if parent == self.root {
                return Ok(stack);
            }
            window = parent;
        }
        anyhow::bail!("The X11 window hierarchy is too deep to verify");
    }

    async fn window_bounds(
        &self,
        window: xproto::Window,
        parent_origin: (i32, i32),
    ) -> Result<WindowBounds> {
        let geometry = self.connection.get_geometry(window).await?.reply().await?;
        ensure!(
            geometry.root == self.root && geometry.width > 0 && geometry.height > 0,
            "The X11 window geometry is unavailable"
        );
        let border = i32::from(geometry.border_width);
        let inner = Geometry {
            x: parent_origin.0 + i32::from(geometry.x) + border,
            y: parent_origin.1 + i32::from(geometry.y) + border,
            width: i32::from(geometry.width),
            height: i32::from(geometry.height),
        };
        let outer = Geometry {
            x: inner.x - border,
            y: inner.y - border,
            width: inner.width + 2 * border,
            height: inner.height + 2 * border,
        };
        Ok(WindowBounds { inner, outer })
    }

    async fn window_attributes(
        &self,
        window: xproto::Window,
    ) -> Result<xproto::GetWindowAttributesReply> {
        Ok(self
            .connection
            .get_window_attributes(window)
            .await?
            .reply()
            .await?)
    }

    async fn occluder_bounds(
        &self,
        window: xproto::Window,
        parent_origin: (i32, i32),
    ) -> Result<Option<Geometry>> {
        let attributes = self.window_attributes(window).await?;
        if attributes.class != xproto::WindowClass::INPUT_OUTPUT
            || attributes.map_state != xproto::MapState::VIEWABLE
        {
            return Ok(None);
        }
        Ok(Some(self.window_bounds(window, parent_origin).await?.outer))
    }

    async fn clip_visible(
        &self,
        window: xproto::Window,
        bounds: Geometry,
        visible: &mut Vec<Geometry>,
    ) -> Result<()> {
        visible.retain_mut(|rect| {
            if let Some(intersection) = rect.intersection(bounds) {
                *rect = intersection;
                return true;
            }
            false
        });
        let extents = self
            .connection
            .shape_query_extents(window)
            .await?
            .reply()
            .await?;
        for (shaped, kind) in [
            (extents.bounding_shaped, shape::SK::BOUNDING),
            (extents.clip_shaped, shape::SK::CLIP),
        ] {
            if !shaped {
                continue;
            }
            let shape = self
                .connection
                .shape_get_rectangles(window, kind)
                .await?
                .reply()
                .await?;
            ensure!(
                shape.rectangles.len() <= MAX_VISIBLE_RECTANGLES,
                "The X11 window shape is too large to verify"
            );
            let mut clipped = Vec::new();
            for corner in shape.rectangles {
                let shape_rect = Geometry {
                    x: bounds.x + i32::from(corner.x),
                    y: bounds.y + i32::from(corner.y),
                    width: i32::from(corner.width),
                    height: i32::from(corner.height),
                };
                clipped.extend(
                    visible
                        .iter()
                        .filter_map(|rect| rect.intersection(shape_rect)),
                );
                ensure!(
                    clipped.len() <= MAX_VISIBLE_RECTANGLES,
                    "X11 visibility is too complex to verify"
                );
            }
            *visible = clipped;
        }
        Ok(())
    }
}

struct WindowLayout {
    client: Geometry,
    frame: Option<Geometry>,
    path: Vec<(xproto::Window, WindowBounds)>,
    above: Vec<(xproto::Window, (i32, i32))>,
}

struct WindowBounds {
    inner: Geometry,
    outer: Geometry,
}

struct StackEntry {
    window: xproto::Window,
    above: Vec<xproto::Window>,
}

impl Geometry {
    fn display_region(self, region: Region) -> Result<Self> {
        region
            .validate(
                (self.width as u32, self.height as u32),
                (region.x, region.y),
            )
            .map_err(anyhow::Error::msg)?;
        Ok(Self {
            x: self.x + i32::try_from(region.x)?,
            y: self.y + i32::try_from(region.y)?,
            width: i32::try_from(region.width)?,
            height: i32::try_from(region.height)?,
        })
    }

    pub(super) fn intersection(self, other: Self) -> Option<Self> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let width = (self.x + self.width).min(other.x + other.width) - x;
        let height = (self.y + self.height).min(other.y + other.height) - y;
        (width > 0 && height > 0).then_some(Self {
            x,
            y,
            width,
            height,
        })
    }

    pub(crate) fn contains(self, other: Self) -> bool {
        self.intersection(other) == Some(other)
    }

    fn without(self, other: Self) -> impl Iterator<Item = Self> {
        let overlap = self.intersection(other);
        let mut pieces = [self; 4];
        if let Some(hit) = overlap {
            let right = hit.x + hit.width;
            let bottom = hit.y + hit.height;
            pieces = [
                Self {
                    height: hit.y - self.y,
                    ..self
                },
                Self {
                    y: bottom,
                    height: self.y + self.height - bottom,
                    ..self
                },
                Self {
                    y: hit.y,
                    width: hit.x - self.x,
                    height: hit.height,
                    ..self
                },
                Self {
                    x: right,
                    y: hit.y,
                    width: self.x + self.width - right,
                    height: hit.height,
                },
            ];
        }
        pieces
            .into_iter()
            .take(if overlap.is_some() { 4 } else { 1 })
            .filter(|rect| rect.width > 0 && rect.height > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geometry(x: i32, y: i32, width: i32, height: i32) -> Geometry {
        Geometry {
            x,
            y,
            width,
            height,
        }
    }

    #[tokio::test]
    async fn only_successful_present_atoms_skip_later_requests() {
        let atoms = KnownAtoms::default();
        let name = b"_NET_ACTIVE_WINDOW";
        let requests = std::cell::Cell::new(0);
        let resolve = |reply| async {
            requests.set(requests.get() + 1);
            reply
        };
        {
            let lookup = atoms.get(name, std::future::pending());
            tokio::pin!(lookup);
            assert!(futures_util::poll!(lookup).is_pending());
        }
        assert_eq!(atoms.get(name, resolve(Ok(0))).await.unwrap(), 0);
        assert!(
            atoms
                .get(name, resolve(Err(anyhow::anyhow!("lookup failed"))))
                .await
                .is_err()
        );
        assert_eq!(atoms.get(name, resolve(Ok(42))).await.unwrap(), 42);
        for _ in 0..3 {
            assert_eq!(atoms.get(name, resolve(Ok(0))).await.unwrap(), 42);
        }
        assert_eq!(requests.get(), 3);
    }

    #[tokio::test]
    #[ignore = "creates one atom on an isolated Xvfb server"]
    async fn x11_atom_discovery_and_warm_request_counts() -> Result<()> {
        ensure!(
            std::env::var("DESKTOP_MCP_XVFB_DISPLAY")
                .ok()
                .is_some_and(|display| {
                    std::env::var("DISPLAY").as_deref() == Ok(display.as_str())
                }),
            "Run on an isolated Xvfb display"
        );
        async fn marker(control: &Control) -> Result<u64> {
            let cookie = control.connection.get_input_focus().await?;
            let sequence = cookie.sequence_number();
            cookie.reply().await?;
            Ok(sequence)
        }
        static TEST_ATOM: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let name = TEST_ATOM
            .get_or_init(|| format!("_MCP_TEST_{}", uuid::Uuid::new_v4()))
            .as_bytes();
        let control = Control::connect_display(geometry(0, 0, 320, 200)).await?;
        let start = marker(&control).await?;
        assert_eq!(control.atom(name).await?, 0);
        assert_eq!(control.atom(name).await?, 0);
        let create = control.connection.intern_atom(false, name).await?;
        assert_eq!(create.sequence_number(), start + 3);
        let id = create.reply().await?.atom;
        assert_ne!(id, 0);
        let start = marker(&control).await?;
        assert_eq!(control.atom(name).await?, id);
        assert_eq!(control.atom(name).await?, id);
        assert_eq!(control.atom(name).await?, id);
        assert_eq!(marker(&control).await?, start + 2); // One cold request, two warm hits.

        let other = Control::connect_display(geometry(0, 0, 320, 200)).await?;
        let start = marker(&other).await?;
        assert_eq!(other.atom(name).await?, id);
        assert_eq!(marker(&other).await?, start + 2); // The new connection starts cold.
        Ok(())
    }

    #[test]
    fn target_region_must_fit_the_selected_monitor() {
        let monitor = geometry(1280, 40, 640, 480);
        let target = Region {
            x: 620,
            y: 450,
            width: 20,
            height: 30,
        };
        assert_eq!(
            monitor.display_region(target).unwrap(),
            geometry(1900, 490, 20, 30)
        );
        assert!(
            monitor
                .display_region(Region {
                    width: 21,
                    ..target
                })
                .is_err()
        );
        assert!(
            monitor
                .display_region(Region {
                    y: u32::MAX,
                    ..target
                })
                .is_err()
        );
    }

    #[test]
    fn an_occluder_removes_only_the_overlapping_pixels() {
        let target = geometry(10, 10, 10, 10);
        assert_eq!(
            target.without(geometry(12, 12, 6, 6)).collect::<Vec<_>>(),
            [
                geometry(10, 10, 10, 2),
                geometry(10, 18, 10, 2),
                geometry(10, 12, 2, 6),
                geometry(18, 12, 2, 6),
            ]
        );
        assert_eq!(
            target.without(geometry(20, 10, 10, 10)).collect::<Vec<_>>(),
            [target]
        );
        assert!(target.without(geometry(9, 9, 12, 12)).next().is_none());
    }
}
