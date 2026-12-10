use std::{sync::Arc, time::Duration};

use anyhow::{Context as _, Result, ensure};
use tokio::{
    sync::{Mutex, OwnedMutexGuard, watch},
    task::JoinSet,
    time::timeout,
};
use x11rb_async::{
    VoidCookie,
    connection::Connection as _,
    protocol::{
        xkb::{self, ConnectionExt as _},
        xproto::{self, ConnectionExt as _},
        xtest::ConnectionExt as _,
    },
    rust_connection::RustConnection,
};

use crate::{
    input::{
        Chord, Event, EventDelivery, InputPlan, KeyboardFocus, KeyboardFocusChanged, Modifier,
        PointerButton, PointerPositionChanged, ScrollAxis, Sink,
    },
    wayland::FrameGeometry,
};

use super::Geometry;

mod accessibility;
pub(crate) mod key_holds;
#[cfg(test)]
mod keyboard_tests;
mod layout;
mod takeover;
pub(crate) use accessibility::{AccessibilityScope, DockSurface};
pub(super) use takeover::{InputWatcher, Takeover};

const CORE_KEYBOARD: u16 = 256;
const SHIFT_LEFT: u32 = 0xffe1;
const SHIFT_RIGHT: u32 = 0xffe2;
const ISO_LEVEL3_SHIFT: u32 = 0xfe03;
const NUM_LOCK: u32 = 0xff7f;
const X11_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct Control {
    connection: Arc<RustConnection>,
    known_atoms: accessibility::KnownAtoms,
    root: xproto::Window,
    geometry: Geometry,
    layout: layout::Layout,
    grab_slot: Arc<Mutex<()>>,
    closed: watch::Receiver<bool>,
    _driver: JoinSet<()>,
}

// Keep the final native check and the event in one server grab. Releasing is
// independent of the action future, including cancellation while acquiring the grab.
struct ServerGrab {
    connection: Arc<RustConnection>,
    slot: Option<OwnedMutexGuard<()>>,
}

impl ServerGrab {
    async fn release(&mut self) -> Result<()> {
        self.connection.ungrab_server().await?.check().await?;
        self.slot.take();
        Ok(())
    }
}

impl Drop for ServerGrab {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            let connection = self.connection.clone();
            tokio::spawn(async move {
                let _slot = slot;
                // The connection driver is torn down with the session. Bound this
                // last reference too, so a failed driver cannot keep its socket alive.
                let _ = timeout(X11_TIMEOUT, async {
                    connection.ungrab_server().await?.check().await?;
                    Ok::<_, anyhow::Error>(())
                })
                .await;
            });
        }
    }
}

impl Control {
    pub(super) async fn open(geometry: Geometry, input: bool) -> Result<Self> {
        timeout(X11_TIMEOUT, Self::connect(geometry, input))
            .await
            .context("Timed out opening X11 input")?
    }

    async fn connect(geometry: Geometry, input: bool) -> Result<Self> {
        let control = Self::connect_display(geometry).await?;
        if !input {
            return Ok(control);
        }
        let xtest = control
            .connection
            .xtest_get_version(2, 2)
            .await?
            .reply()
            .await?;
        ensure!(
            xtest.major_version >= 2,
            "X11 control requires the XTEST extension"
        );
        let xkb = control
            .connection
            .xkb_use_extension(1, 0)
            .await?
            .reply()
            .await?;
        ensure!(xkb.supported, "X11 control requires the XKB extension");
        control.check_screen().await?;
        Ok(control)
    }

    async fn connect_display(geometry: Geometry) -> Result<Self> {
        let (connection, screen, drive) = RustConnection::connect(None).await?;
        let root = connection.setup().roots[screen].root;
        let (closed_tx, closed) = watch::channel(false);
        let mut driver = JoinSet::new();
        driver.spawn(async move {
            let _ = drive.await;
            closed_tx.send_replace(true);
        });
        let layout = layout::Layout::read(&connection, root).await?;
        Ok(Self {
            layout,
            grab_slot: Default::default(),
            connection: Arc::new(connection),
            known_atoms: Default::default(),
            root,
            geometry,
            closed,
            _driver: driver,
        })
    }

    async fn while_grabbed<T>(&self, action: impl Future<Output = Result<T>>) -> Result<T> {
        let mut grab = self.grab().await?;
        let result = action.await;
        grab.release().await?;
        result
    }

    async fn grab(&self) -> Result<ServerGrab> {
        let grab = ServerGrab {
            connection: self.connection.clone(),
            slot: Some(self.grab_slot.clone().lock_owned().await),
        };
        self.connection.grab_server().await?.check().await?;
        Ok(grab)
    }

    pub(super) async fn closed(&self) {
        let _ = self.closed.clone().wait_for(|closed| *closed).await;
    }

    pub(super) fn sink(&self) -> X11Sink<'_> {
        X11Sink {
            control: self,
            action: Mutex::new(ActionState::default()),
        }
    }

    pub(super) async fn frame_geometry(&self, cursor: bool) -> Result<FrameGeometry> {
        let _trace = crate::desktop::diagnostics::Span::begin("X11 display geometry");
        timeout(X11_TIMEOUT, async {
            self.check_screen().await?;
            let mut position = None;
            if cursor && let Some(point) = self.pointer().await? {
                let x = i32::from(point.0) - self.geometry.x;
                let y = i32::from(point.1) - self.geometry.y;
                if (0..self.geometry.width).contains(&x) && (0..self.geometry.height).contains(&y) {
                    position = Some((x as u32, y as u32));
                }
            }
            Ok(FrameGeometry {
                pixels: (self.geometry.width as u32, self.geometry.height as u32),
                cursor: position,
            })
        })
        .await
        .context("Timed out checking X11 display geometry")?
    }

    pub(super) async fn focus(&self) -> Option<u32> {
        timeout(X11_TIMEOUT, self.focused_window(None))
            .await
            .ok()?
            .ok()
    }

    async fn focused_window(&self, expected_window: Option<u32>) -> Result<xproto::Window> {
        let focus = if let Some(expected) = expected_window {
            let (active, leaf) = self.managed_client_and_focus().await?;
            ensure!(active == expected, KeyboardFocusChanged);
            leaf
        } else {
            self.connection
                .get_input_focus()
                .await?
                .reply()
                .await?
                .focus
        };
        ensure!(
            focus > 1 && focus != self.root,
            "Focus a window on the shared display first"
        );
        let mut path = Vec::new();
        let mut window = focus;
        for _ in 0..accessibility::MAX_WINDOW_DEPTH {
            let tree = self.connection.query_tree(window).await?.reply().await?;
            let bounds = self.connection.get_geometry(window).await?.reply().await?;
            ensure!(
                tree.root == self.root && bounds.root == self.root && tree.parent != 0,
                "The focused window hierarchy changed"
            );
            // GTK can place a 1x1 keyboard focus proxy just outside its client.
            // X11 clips the child to its parent, so it cannot appear on another
            // monitor. Check every ancestor and keep the proxy XID for dispatch.
            let focus_proxy = window == focus
                && tree.parent != self.root
                && bounds.width == 1
                && bounds.height == 1
                && bounds.border_width == 0;
            if !focus_proxy {
                path.push((window, bounds));
            }
            if tree.parent == self.root {
                window = self.root;
                break;
            }
            window = tree.parent;
        }
        ensure!(
            window == self.root,
            "The focused window hierarchy could not be verified"
        );

        if let Some(expected) = expected_window {
            ensure!(
                path.iter().any(|(xid, _)| *xid == expected),
                KeyboardFocusChanged
            );
        }
        let (mut x, mut y) = (0, 0);
        let client_below_frame = path.iter().rev().nth(1).map(|(window, _)| *window);
        for (depth, (_, bounds)) in path.into_iter().rev().enumerate() {
            x += i32::from(bounds.x);
            y += i32::from(bounds.y);
            let border = i32::from(bounds.border_width);
            let mut area = Geometry {
                x,
                y,
                width: i32::from(bounds.width) + 2 * border,
                height: i32::from(bounds.height) + 2 * border,
            };
            // At the edge of the desktop Cinnamon places the shadow of its
            // reparenting frame outside the X root. Only that outer ancestor
            // can be clipped here. The client and its focus path still have
            // to fit in the grant, even when a GTK focus proxy was omitted.
            if depth == 0 && !self.geometry.contains(area) {
                let (active, current_focus) = match expected_window {
                    Some(active) => (active, focus),
                    None => self.managed_client_and_focus().await?,
                };
                ensure!(
                    Some(active) == client_below_frame && current_focus == focus,
                    "Move the focused window fully onto the shared display first"
                );
                let root = self
                    .connection
                    .get_geometry(self.root)
                    .await?
                    .reply()
                    .await?;
                area = area
                    .intersection(Geometry {
                        x: 0,
                        y: 0,
                        width: i32::from(root.width),
                        height: i32::from(root.height),
                    })
                    .context("The focused window is outside the X11 desktop")?;
            }
            ensure!(
                self.geometry.contains(area),
                "Move the focused window fully onto the shared display first"
            );
            x += border;
            y += border;
        }
        Ok(focus)
    }

    async fn check_screen(&self) -> Result<()> {
        self.verify_layout().await?;
        let root = self
            .connection
            .get_geometry(self.root)
            .await?
            .reply()
            .await?;
        ensure!(
            self.geometry.x >= 0
                && self.geometry.y >= 0
                && self.geometry.width > 0
                && self.geometry.height > 0
                && self.geometry.x + self.geometry.width <= i32::from(root.width)
                && self.geometry.y + self.geometry.height <= i32::from(root.height)
                && self.geometry.x + self.geometry.width - 1 <= i32::from(i16::MAX)
                && self.geometry.y + self.geometry.height - 1 <= i32::from(i16::MAX),
            "The selected display does not fit the supported input coordinate range"
        );
        Ok(())
    }

    fn absolute_point(&self, x: f64, y: f64) -> Result<(i16, i16)> {
        ensure!(
            x.is_finite()
                && y.is_finite()
                && (0.0..f64::from(self.geometry.width)).contains(&x)
                && (0.0..f64::from(self.geometry.height)).contains(&y),
            "Pointer target is outside the shared display"
        );
        Ok((
            (self.geometry.x + x.floor() as i32).try_into()?,
            (self.geometry.y + y.floor() as i32).try_into()?,
        ))
    }

    async fn pointer(&self) -> Result<Option<(i16, i16)>> {
        let pointer = self
            .connection
            .query_pointer(self.root)
            .await
            .context("Could not verify the pointer position")?
            .reply()
            .await
            .context("Could not verify the pointer position")?;
        Ok(pointer
            .same_screen
            .then_some((pointer.root_x, pointer.root_y)))
    }

    async fn button(&self, logical: u8) -> Result<u8> {
        let reply = self
            .connection
            .get_pointer_mapping()
            .await
            .context("Could not verify the pointer buttons")?
            .reply()
            .await
            .context("Could not verify the pointer buttons")?;
        let physical = reply
            .map
            .iter()
            .position(|button| *button == logical)
            .context("The pointer does not map this button or scroll direction")?;
        Ok((physical + 1).try_into()?)
    }

    async fn keymap(&self) -> Result<Keymap> {
        self.keymap_with_modifiers(xproto::ModMask::default()).await
    }

    async fn keymap_with_modifiers(&self, owned: xproto::ModMask) -> Result<Keymap> {
        let map = self
            .connection
            .xkb_get_map(
                CORE_KEYBOARD,
                xkb::MapPart::KEY_TYPES | xkb::MapPart::KEY_SYMS | xkb::MapPart::MODIFIER_MAP,
                xkb::MapPart::default(),
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                xkb::VMod::default(),
                0,
                0,
                0,
                0,
                0,
                0,
            )
            .await
            .context("Could not verify the active keyboard layout")?
            .reply()
            .await
            .context("Could not verify the active keyboard layout")?;
        let state = self
            .connection
            .xkb_get_state(CORE_KEYBOARD)
            .await
            .context("Could not verify the active keyboard layout")?
            .reply()
            .await
            .context("Could not verify the active keyboard layout")?;
        Keymap::new(map, state, owned)
    }

    async fn input_keymap(&self) -> Result<Keymap> {
        self.input_keymap_with_held_modifiers(None).await
    }

    async fn input_keymap_with_held_modifiers(
        &self,
        owned: Option<xproto::ModMask>,
    ) -> Result<Keymap> {
        let (map, controls) = tokio::try_join!(
            self.keymap_with_modifiers(owned.unwrap_or_default()),
            async {
                Ok::<_, anyhow::Error>(
                    self.connection
                        .xkb_get_controls(CORE_KEYBOARD)
                        .await?
                        .reply()
                        .await?,
                )
            }
        )?;
        ensure!(
            u32::from(
                controls.enabled_controls & (xkb::BoolCtrl::SLOW_KEYS | xkb::BoolCtrl::BOUNCE_KEYS)
            ) == 0,
            "X11 keyboard automation cannot guarantee these taps with Slow Keys or Bounce Keys enabled"
        );
        ensure!(
            owned.is_none()
                || u32::from(controls.enabled_controls & xkb::BoolCtrl::STICKY_KEYS) == 0,
            "X11 key holds require Sticky Keys to be off"
        );
        Ok(map)
    }

    async fn fake(&self, event: u8, detail: u8, point: (i16, i16)) -> Result<()> {
        self.fake_request(event, detail, point)
            .await?
            .check()
            .await
            .context("Could not confirm delivery of a desktop input event")
    }

    async fn fake_request(
        &self,
        event: u8,
        detail: u8,
        point: (i16, i16),
    ) -> Result<VoidCookie<'_, RustConnection>> {
        let root = if event == xproto::MOTION_NOTIFY_EVENT {
            self.root
        } else {
            0
        };
        self.connection
            .xtest_fake_input(event, detail, 0, root, point.0, point.1, 0)
            .await
            .context("Could not confirm delivery of a desktop input event")
    }

    async fn fake_batch(&self, events: &[(u8, u8)]) -> Result<()> {
        // Queue the releases before waiting for acknowledgements. An X server
        // can accept a press and then delay its reply past the event deadline.
        let mut requests = Vec::new();
        for &(event, detail) in events {
            requests.push(self.fake_request(event, detail, (0, 0)).await);
        }
        for request in requests {
            request?
                .check()
                .await
                .context("Could not confirm delivery of a desktop input event")?;
        }
        Ok(())
    }
}

struct Keymap {
    first_type: u8,
    first_key: u8,
    types: Vec<xkb::KeyType>,
    keys: Vec<xkb::KeySymMap>,
    modifiers: Vec<xkb::KeyModMap>,
    group: usize,
    mods: xproto::ModMask,
}

#[derive(Clone, Copy)]
struct KeyPress {
    code: u8,
    modifiers: [Option<u8>; 4],
    effective_mods: xproto::ModMask,
}

impl Keymap {
    fn new(
        map: xkb::GetMapReply,
        state: xkb::GetStateReply,
        owned: xproto::ModMask,
    ) -> Result<Self> {
        let result = Self {
            first_type: map.first_type,
            first_key: map.first_key_sym,
            types: map.map.types_rtrn.context("Keyboard layout unavailable")?,
            keys: map.map.syms_rtrn.context("Keyboard layout unavailable")?,
            modifiers: map
                .map
                .modmap_rtrn
                .context("Keyboard modifiers unavailable")?,
            group: usize::from(u8::from(state.group)),
            mods: state.mods,
        };
        let num_lock = result
            .modifiers
            .iter()
            .filter(|entry| result.has_keysym(entry.keycode, NUM_LOCK))
            .fold(xproto::ModMask::default(), |mods, entry| mods | entry.mods);
        let accepted_locks = xproto::ModMask::LOCK | num_lock;
        ensure!(
            state.base_mods == owned
                && u16::from(state.latched_mods) == 0
                && state.mods & owned == owned
                && u16::from(state.locked_mods & owned) == 0
                && u16::from(state.mods) & !u16::from(accepted_locks | owned) == 0,
            "Release keyboard modifiers before sending keyboard input"
        );
        // GetInputFocus/XTEST addresses an ordinary client. The lookup and
        // grab masks can omit locked modifiers which the client still receives.
        Ok(result)
    }

    fn has_keysym(&self, code: u8, keysym: u32) -> bool {
        code.checked_sub(self.first_key)
            .and_then(|index| self.keys.get(usize::from(index)))
            .is_some_and(|key| key.syms.contains(&keysym))
    }

    fn codes_for_keysym(&self, keysym: u32) -> impl Iterator<Item = u8> + '_ {
        self.keys
            .iter()
            .enumerate()
            .filter_map(move |(index, key)| {
                if !key.syms.contains(&keysym) {
                    return None;
                }
                self.first_key.checked_add(u8::try_from(index).ok()?)
            })
    }

    fn find(&self, keysym: i32) -> Result<KeyPress> {
        let shift = self.modifiers.iter().find(|entry| {
            entry.mods == xproto::ModMask::SHIFT
                && matches!(
                    self.effective_symbol(entry.keycode, self.mods),
                    Some(SHIFT_LEFT | SHIFT_RIGHT)
                )
        });
        let level3 = self.modifiers.iter().find(|entry| {
            matches!(entry.mods, xproto::ModMask::M3 | xproto::ModMask::M5)
                && self.effective_symbol(entry.keycode, self.mods) == Some(ISO_LEVEL3_SHIFT)
        });
        // Prefer a plain key, then one modifier. Only try a chord when every
        // required selector exists in the current group.
        for requested in [(false, false), (true, false), (false, true), (true, true)] {
            let (need_shift, need_level3) = requested;
            if (need_shift && shift.is_none()) || (need_level3 && level3.is_none()) {
                continue;
            }
            let mut mods = self.mods;
            let selectors = [
                shift.filter(|_| need_shift),
                level3.filter(|_| need_level3),
                None,
                None,
            ];
            for selector in selectors.into_iter().flatten() {
                mods |= selector.mods;
            }
            if let Some(code) = self.find_code(keysym as u32, mods) {
                return Ok(KeyPress {
                    code,
                    modifiers: selectors.map(|entry| entry.map(|m| m.keycode)),
                    effective_mods: mods,
                });
            }
        }
        anyhow::bail!(
            "The active keyboard layout cannot type one of the requested characters or keys"
        )
    }

    fn shortcut(&self, chord: Chord) -> Result<KeyPress> {
        // Resolve the key by its unmodified symbol in the active group.
        // Shift+Tab, for example, produces ISO_Left_Tab from the same key.
        let code = self.find_code(chord.keysym as u32, xproto::ModMask::default())
            .context("The active keyboard layout does not have the requested shortcut key without additional modifiers")?;
        let mut mods = self.mods;
        let mut modifiers = [None; 4];
        for (slot, modifier) in modifiers.iter_mut().zip(chord.modifiers()) {
            let entry = self.modifier(modifier, mods)?;
            *slot = Some(entry.keycode);
            mods |= entry.mods;
        }
        ensure!(
            self.effective_symbol(code, mods)
                .is_some_and(|symbol| symbol != 0),
            "The active keyboard layout cannot produce the requested shortcut"
        );
        Ok(KeyPress {
            code,
            modifiers,
            effective_mods: mods,
        })
    }

    fn modifier(&self, modifier: Modifier, mods: xproto::ModMask) -> Result<&xkb::KeyModMap> {
        let (left, right) = modifier.keysyms();
        self.modifiers
            .iter()
            .find(|entry| {
                let mask = entry.mods;
                let correct_mask = match modifier {
                    Modifier::Ctrl => mask == xproto::ModMask::CONTROL,
                    Modifier::Shift => mask == xproto::ModMask::SHIFT,
                    Modifier::Alt | Modifier::Super => matches!(
                        mask,
                        xproto::ModMask::M1
                            | xproto::ModMask::M2
                            | xproto::ModMask::M3
                            | xproto::ModMask::M4
                            | xproto::ModMask::M5
                    ),
                };
                correct_mask
                    && u16::from(mask & mods) == 0
                    && self
                        .effective_symbol(entry.keycode, mods)
                        .is_some_and(|symbol| symbol == left || symbol == right)
            })
            .with_context(|| {
                format!(
                    "The active keyboard layout does not expose a distinct {modifier:?} modifier"
                )
            })
    }

    fn find_code(&self, keysym: u32, mods: xproto::ModMask) -> Option<u8> {
        self.keys.iter().enumerate().find_map(|(index, _)| {
            let code = self.first_key.checked_add(u8::try_from(index).ok()?)?;
            if self.modifiers.iter().any(|entry| entry.keycode == code) {
                return None;
            }
            keysyms_match(self.effective_symbol(code, mods)?, keysym).then_some(code)
        })
    }

    fn effective_symbol(&self, code: u8, mods: xproto::ModMask) -> Option<u32> {
        let key = self
            .keys
            .get(usize::from(code.checked_sub(self.first_key)?))?;
        let groups = usize::from(key.group_info & 0x0f);
        if groups == 0 || groups > key.kt_index.len() {
            return None;
        }
        let group = if self.group < groups {
            self.group
        } else {
            // Out-of-range groups wrap, clamp, or redirect as defined by XKB.
            match key.group_info & 0xc0 {
                0x00 => self.group % groups,
                0x40 => groups - 1,
                0x80 if usize::from((key.group_info & 0x30) >> 4) < groups => {
                    usize::from((key.group_info & 0x30) >> 4)
                }
                _ => return None,
            }
        };
        let index = key.kt_index[group].checked_sub(self.first_type)?;
        let key_type = self.types.get(usize::from(index))?;
        let active_mods = mods & key_type.mods_mask;
        let entry = key_type
            .map
            .iter()
            .position(|entry| entry.active && entry.mods_mask == active_mods);
        let level = entry.map_or(0, |i| usize::from(key_type.map[i].level));
        if level >= usize::from(key.width) {
            return None;
        }
        let symbol = *key.syms.get(group * usize::from(key.width) + level)?;
        let preserve = entry
            .and_then(|i| key_type.preserve.get(i))
            .map_or(0, |p| u16::from(p.mask));
        let unconsumed = u16::from(mods) & (!u16::from(key_type.mods_mask) | preserve);
        if unconsumed & u16::from(xproto::ModMask::LOCK) != 0 {
            // GTK/XKB applies case conversion after choosing a level when
            // Lock was not consumed by that level's key type.
            // SAFETY: GDK accepts any keysym and returns its uppercase keysym.
            Some(unsafe { gtk4::gdk::ffi::gdk_keyval_to_upper(symbol) })
        } else {
            Some(symbol)
        }
    }
}

fn keysyms_match(symbol: u32, requested: u32) -> bool {
    if symbol == requested {
        return true;
    }
    // Compare printable text across legacy X11 and Unicode keysyms. Preserve
    // exact matching for named keys such as Return and the arrow keys.
    let scalar = match requested {
        0x20..=0x7e | 0xa0..=0xff => requested,
        0x0100_0100..=0x0110_ffff => requested & 0x00ff_ffff,
        _ => return false,
    };
    // SAFETY: gdk_keyval_to_unicode accepts an arbitrary key identifier.
    unsafe { gtk4::gdk::ffi::gdk_keyval_to_unicode(symbol) == scalar }
}

#[derive(Default)]
struct ActionState {
    focus: Option<KeyboardFocus>,
    destination: Option<(i16, i16)>,
    pressed_keys: Vec<u8>,
    button: Option<u8>,
}

impl ActionState {
    fn key_releases(&self) -> impl Iterator<Item = (u8, u8)> + '_ {
        self.pressed_keys
            .iter()
            .rev()
            .map(|&code| (xproto::KEY_RELEASE_EVENT, code))
    }
}

pub(super) struct X11Sink<'a> {
    control: &'a Control,
    action: Mutex<ActionState>,
}

impl X11Sink<'_> {
    async fn verify_pointer(&self, state: &ActionState) -> Result<()> {
        self.control.verify_layout().await?;
        ensure!(
            self.control.pointer().await? == state.destination,
            "The pointer moved away from the target. Take a fresh screenshot"
        );
        Ok(())
    }

    async fn verify_focus(&self, focus: KeyboardFocus) -> Result<()> {
        self.control.verify_layout().await?;
        if self.control.focused_window(focus.managed_window).await.ok() != Some(focus.leaf) {
            anyhow::bail!(KeyboardFocusChanged);
        }
        Ok(())
    }

    async fn press_modifiers(
        &self,
        state: &mut ActionState,
        focus: KeyboardFocus,
        map: &Keymap,
        key: KeyPress,
        mut chord_delivery: Option<&mut EventDelivery>,
    ) -> Result<()> {
        let control = self.control;
        for modifier in key.modifiers.into_iter().flatten() {
            self.verify_focus(focus).await?;
            state.pressed_keys.push(modifier);
            if let Some(delivery) = chord_delivery.as_deref_mut() {
                delivery.submit();
            }
            control
                .fake(xproto::KEY_PRESS_EVENT, modifier, (0, 0))
                .await?;
        }
        if !state.pressed_keys.is_empty() {
            // A remapped selector may not have applied the expected
            // modifier. Never send the base key in that case.
            let active = control
                .connection
                .xkb_get_state(CORE_KEYBOARD)
                .await?
                .reply()
                .await?;
            ensure!(
                active.mods == key.effective_mods
                    && usize::from(u8::from(active.group)) == map.group,
                "X11 keyboard modifiers or group changed before the requested key"
            );
        }
        Ok(())
    }

    async fn release_button(&self, state: &mut ActionState) -> Result<()> {
        if let Some(button) = state.button {
            self.control
                .fake(xproto::BUTTON_RELEASE_EVENT, button, (0, 0))
                .await?;
            state.button = None;
        }
        Ok(())
    }
}

impl Sink for X11Sink<'_> {
    fn requires_keyboard_frame(&self) -> bool {
        true
    }

    async fn prepare(&self, plan: &InputPlan, focus: Option<KeyboardFocus>) -> Result<()> {
        let mut state = self.action.lock().await;
        if let Some((x, y)) = plan.pointer_destination() {
            state.destination = Some(self.control.absolute_point(x, y)?);
            if let Some((start, end)) = plan.drag_endpoints() {
                self.validate_drag_endpoints(start, end)?;
            }
        } else {
            let focus = focus
                .context("Focus a window on the shared display and observe it again before sending keyboard input")?;
            timeout(X11_TIMEOUT, async {
                self.verify_focus(focus).await?;
                let keymap = self.control.input_keymap().await?;
                for keysym in plan.keysyms() {
                    keymap.find(keysym)?;
                }
                for chord in plan.chords() {
                    keymap.shortcut(chord)?;
                }
                Ok::<_, anyhow::Error>(())
            })
            .await
            .context("Timed out preparing X11 keyboard input")??;
            state.focus = Some(focus);
        }
        Ok(())
    }

    fn validate_drag_endpoints(&self, start: (f64, f64), end: (f64, f64)) -> Result<()> {
        ensure!(
            self.control.absolute_point(start.0, start.1)?
                != self.control.absolute_point(end.0, end.1)?,
            "Drag endpoints resolve to the same X11 pointer position"
        );
        Ok(())
    }

    async fn verify_drag_end(&self, point: (u32, u32), pixels: (u32, u32)) -> Result<()> {
        let control = self.control;
        timeout(X11_TIMEOUT, async {
            control.verify_layout().await?;
            ensure!(
                pixels
                    == (
                        control.geometry.width as u32,
                        control.geometry.height as u32
                    )
                    && control.pointer().await?
                        == Some(control.absolute_point(f64::from(point.0), f64::from(point.1))?),
                PointerPositionChanged
            );
            Ok(())
        })
        .await
        .context("Timed out verifying the X11 pointer position")?
    }

    async fn send(&self, event: Event) -> Result<()> {
        self.send_tracked(event, &mut EventDelivery::default())
            .await
    }

    async fn send_tracked(&self, event: Event, delivery: &mut EventDelivery) -> Result<()> {
        let mut state = self.action.lock().await;
        let control = self.control;
        match event {
            Event::Move(x, y) => {
                let point = control.absolute_point(x, y)?;
                control
                    .while_grabbed(async {
                        control.verify_layout().await?;
                        delivery.submit();
                        control.fake(xproto::MOTION_NOTIFY_EVENT, 0, point).await
                    })
                    .await
            }
            Event::Button(button, true) => {
                let logical = match button {
                    PointerButton::Left => 1,
                    PointerButton::Right => 3,
                };
                control
                    .while_grabbed(async {
                        let button = control.button(logical).await?;
                        self.verify_pointer(&state).await?;
                        state.button = Some(button);
                        delivery.submit();
                        control
                            .fake(xproto::BUTTON_PRESS_EVENT, button, (0, 0))
                            .await
                    })
                    .await
            }
            Event::Scroll(axis, steps) => {
                let _trace = crate::desktop::diagnostics::Span::begin("X11 scroll dispatch");
                let direction = match (axis, steps.is_positive()) {
                    (ScrollAxis::Vertical, false) => 4,
                    (ScrollAxis::Vertical, true) => 5,
                    (ScrollAxis::Horizontal, false) => 6,
                    (ScrollAxis::Horizontal, true) => 7,
                };
                for _ in 0..steps.unsigned_abs() {
                    control
                        .while_grabbed(async {
                            let button = control.button(direction).await?;
                            self.verify_pointer(&state).await?;
                            state.button = Some(button);
                            delivery.submit();
                            control
                                .fake_batch(&[
                                    (xproto::BUTTON_PRESS_EVENT, button),
                                    (xproto::BUTTON_RELEASE_EVENT, button),
                                ])
                                .await?;
                            state.button = None;
                            delivery.confirm_scroll_step();
                            Ok(())
                        })
                        .await?;
                }
                Ok(())
            }
            Event::Key(_, true) | Event::Shortcut(_) => {
                let focus = state.focus.context("Keyboard focus unavailable")?;
                control
                    .while_grabbed(async {
                        let map = control.input_keymap().await?;
                        let (key, chord_delivery) = match event {
                            Event::Key(keysym, true) => (map.find(keysym)?, None),
                            Event::Shortcut(chord) => (map.shortcut(chord)?, Some(&mut *delivery)),
                            _ => unreachable!(),
                        };
                        self.press_modifiers(&mut state, focus, &map, key, chord_delivery)
                            .await?;
                        self.verify_focus(focus).await?;
                        state.pressed_keys.push(key.code);
                        let mut tap = vec![(xproto::KEY_PRESS_EVENT, key.code)];
                        tap.extend(state.key_releases());
                        delivery.submit();
                        control.fake_batch(&tap).await?;
                        state.pressed_keys.clear();
                        Ok(())
                    })
                    .await
            }
            Event::Button(_, false) | Event::Key(_, false) => {
                unreachable!("release is handled by the X11 sink")
            }
        }
    }

    async fn release(&self, event: Event) -> Result<()> {
        if matches!(event, Event::Button(_, true) | Event::Scroll(_, _)) {
            let mut state = self.action.lock().await;
            return self.release_button(&mut state).await;
        }
        if matches!(event, Event::Key(_, true) | Event::Shortcut(_)) {
            let mut state = self.action.lock().await;
            if !state.pressed_keys.is_empty() {
                let releases: Vec<_> = state.key_releases().collect();
                self.control.fake_batch(&releases).await?;
                state.pressed_keys.clear();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{
        Action, Drag, DragPoint, FrameTarget, InputPace, InputStopped, Shortcut, Text, dispatch,
    };
    use x11rb_async::protocol::Event as XEvent;

    #[test]
    fn matches_legacy_greek_and_cyrillic_keysyms_to_requested_text() {
        assert!(keysyms_match(0x07e1, 0x0100_03b1)); // Greek α
        assert!(keysyms_match(0x06c6, 0x0100_0444)); // Cyrillic ф
        assert!(!keysyms_match(0x07c1, 0x0100_03b1)); // Greek Α
        assert!(!keysyms_match(0x0100_000d, 0xff0d)); // Return
        assert!(keysyms_match(0xff0d, 0xff0d));
    }

    pub(super) async fn window(control: &Control, x: i16) -> Result<xproto::Window> {
        let connection = &control.connection;
        let window = connection.generate_id().await?;
        let events = xproto::EventMask::KEY_PRESS
            | xproto::EventMask::KEY_RELEASE
            | xproto::EventMask::BUTTON_PRESS
            | xproto::EventMask::BUTTON_RELEASE;
        connection
            .create_window(
                0,
                window,
                control.root,
                x,
                100,
                150,
                150,
                0,
                xproto::WindowClass::INPUT_OUTPUT,
                0,
                &xproto::CreateWindowAux::new().event_mask(events),
            )
            .await?
            .check()
            .await?;
        connection.map_window(window).await?.check().await?;
        Ok(window)
    }

    pub(super) async fn focus(control: &Control, window: xproto::Window) -> Result<()> {
        control
            .connection
            .set_input_focus(xproto::InputFocus::PARENT, window, 0u32)
            .await?
            .check()
            .await?;
        Ok(())
    }

    pub(super) fn text(value: &str, pace: InputPace) -> InputPlan {
        let action = Action::TypeText(Text {
            target_ref: None,
            session_id: "test".into(),
            frame_id: None,
            text: value.into(),
            expected_focus_ref: None,
            idempotency_key: None,
        });
        action
            .plan(
                None,
                pace,
                &mut crate::input::timing::TimingRng::for_action(),
            )
            .unwrap()
    }

    fn shortcut(key: &str, modifier: Modifier) -> Result<(Chord, InputPlan)> {
        let shortcut = Shortcut {
            session_id: "test".into(),
            frame_id: None,
            modifiers: vec![modifier],
            key: key.into(),
            expected_focus_ref: None,
            idempotency_key: None,
        };
        let chord = shortcut.chord()?;
        Ok((chord, vec![Event::Shortcut(chord).into()].into()))
    }

    #[tokio::test]
    #[ignore = "sends input to windows on an isolated Xvfb server"]
    async fn x11_drag_moves_with_left_held_and_releases_when_interrupted() -> Result<()> {
        ensure!(
            std::env::var("DESKTOP_MCP_XVFB_DISPLAY")
                .ok()
                .as_deref()
                .is_some_and(|name| std::env::var("DISPLAY").as_deref() == Ok(name)),
            "Run this test under Xvfb and set DESKTOP_MCP_XVFB_DISPLAY to its DISPLAY"
        );
        let control = Control::open(
            Geometry {
                x: 100,
                y: 80,
                width: 500,
                height: 350,
            },
            true,
        )
        .await?;
        let target = window(&control, 120).await?;
        let connection = &control.connection;
        connection
            .change_window_attributes(
                target,
                &xproto::ChangeWindowAttributesAux::new().event_mask(
                    xproto::EventMask::BUTTON_PRESS
                        | xproto::EventMask::BUTTON_RELEASE
                        | xproto::EventMask::BUTTON_MOTION,
                ),
            )
            .await?
            .check()
            .await?;
        let start = (125, 115);
        let end = (230, 190);
        let make_plan = |pace| {
            let frame = FrameTarget {
                id: "drag-frame".into(),
                pixels: (500, 350),
                logical: Some((500, 350)),
                observed_at: std::time::Instant::now(),
                png: Arc::from([]),
                focus: None,
            };
            Action::Drag(Drag {
                session_id: "test".into(),
                frame_id: frame.id.clone(),
                start: DragPoint {
                    x: 25,
                    y: 35,
                    verification_region: None,
                },
                end: DragPoint {
                    x: 130,
                    y: 110,
                    verification_region: None,
                },
            })
            .plan(
                Some(&frame),
                pace,
                &mut crate::input::timing::TimingRng::for_action(),
            )
        };
        let sink = control.sink();
        let plan = make_plan(InputPace::Immediate)?;
        sink.prepare(&plan, None).await?;
        dispatch(&sink, plan, std::future::pending(), || Ok(())).await?;
        let mut sequence = Vec::new();
        while let Some(event) = connection.poll_for_event()? {
            match event {
                XEvent::ButtonPress(event) => {
                    assert_eq!((event.event, event.detail), (target, 1));
                    sequence.push((0, (event.root_x, event.root_y)));
                }
                XEvent::MotionNotify(event) => {
                    assert_eq!(event.event, target);
                    assert_ne!(
                        u16::from(event.state) & u16::from(xproto::KeyButMask::BUTTON1),
                        0
                    );
                    sequence.push((1, (event.root_x, event.root_y)));
                }
                XEvent::ButtonRelease(event) => {
                    assert_eq!((event.event, event.detail), (target, 1));
                    sequence.push((2, (event.root_x, event.root_y)));
                }
                _ => (),
            }
        }
        assert_eq!(sequence, [(0, start), (1, end), (2, end)]);

        let sink = control.sink();
        let plan = make_plan(InputPace::Slow)?;
        sink.prepare(&plan, None).await?;
        let stop = async {
            while let Ok(event) = connection.wait_for_event().await {
                if let XEvent::MotionNotify(event) = event
                    && (event.root_x, event.root_y) != start
                {
                    assert_ne!(
                        u16::from(event.state) & u16::from(xproto::KeyButMask::BUTTON1),
                        0
                    );
                    break;
                }
            }
        };
        let interrupted = timeout(
            Duration::from_secs(3),
            dispatch(&sink, plan, stop, || Ok(())),
        )
        .await?;
        assert!(interrupted.unwrap_err().is::<InputStopped>());
        let pointer = connection
            .query_pointer(control.root)
            .await?
            .reply()
            .await?;
        assert_eq!(
            u16::from(pointer.mask) & u16::from(xproto::KeyButMask::BUTTON1),
            0
        );
        assert_ne!((pointer.root_x, pointer.root_y), end);
        let releases = std::iter::from_fn(|| connection.poll_for_event().unwrap())
            .filter(|event| matches!(event, XEvent::ButtonRelease(button) if button.detail == 1))
            .count();
        assert_eq!(releases, 1);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "sends input to windows on an isolated Xvfb server"]
    async fn x11_control_on_virtual_display() -> Result<()> {
        ensure!(
            std::env::var("DESKTOP_MCP_XVFB_DISPLAY")
                .ok()
                .as_deref()
                .is_some_and(|name| std::env::var("DISPLAY").as_deref() == Ok(name)),
            "Run this test under Xvfb and set DESKTOP_MCP_XVFB_DISPLAY to its DISPLAY"
        );
        let control = Control::open(
            Geometry {
                x: 100,
                y: 80,
                width: 500,
                height: 350,
            },
            true,
        )
        .await?;
        super::keyboard_tests::save_dialog_at_desktop_edge().await?;
        // The input focus may be a small child inside a parent that
        // straddles the edge of the shared monitor.
        let connection = &control.connection;
        let client = window(&control, 90).await?;
        let child = connection.generate_id().await?;
        connection
            .create_window(
                0,
                child,
                client,
                30,
                20,
                1,
                1,
                0,
                xproto::WindowClass::INPUT_OUTPUT,
                0,
                &xproto::CreateWindowAux::new().event_mask(xproto::EventMask::KEY_PRESS),
            )
            .await?
            .check()
            .await?;
        connection.map_window(child).await?.check().await?;
        focus(&control, child).await?;
        assert!(
            control.focus().await.is_none(),
            "a contained child must not hide a straddling parent"
        );
        // Firefox focuses a 1x1 child at (-1, -1) relative to its client.
        // Put the client at the left edge of the shared monitor.
        connection
            .configure_window(client, &xproto::ConfigureWindowAux::new().x(100))
            .await?
            .check()
            .await?;
        connection
            .configure_window(child, &xproto::ConfigureWindowAux::new().x(-1).y(-1))
            .await?
            .check()
            .await?;
        let captured = control.focus().await;
        assert_eq!(captured, Some(child));
        let sink = control.sink();
        sink.prepare(&text("b", InputPace::Immediate), captured.map(Into::into))
            .await?;
        let key = Event::Key('b' as i32, true);
        sink.send(key).await?;
        assert!(
            matches!(connection.poll_for_event()?, Some(XEvent::KeyPress(event)) if event.event == child)
        );
        focus(&control, client).await?;
        assert!(
            sink.send(key)
                .await
                .unwrap_err()
                .is::<KeyboardFocusChanged>(),
            "focus changed within the same client"
        );
        focus(&control, child).await?;
        connection
            .configure_window(client, &xproto::ConfigureWindowAux::new().x(99))
            .await?
            .check()
            .await?;
        assert!(
            sink.send(key)
                .await
                .unwrap_err()
                .is::<KeyboardFocusChanged>(),
            "the client now straddles the shared monitor"
        );
        connection.destroy_window(client).await?.check().await?;
        let first = window(&control, 110).await?;
        let second = window(&control, 340).await?;
        focus(&control, first).await?;
        assert_eq!(control.focus().await, Some(first));
        {
            use crate::desktop::FramePurpose;
            let root = connection.get_geometry(control.root).await?.reply().await?;
            let sharing = crate::x11::Sharing::open_virtual(
                Geometry {
                    x: 0,
                    y: 0,
                    width: root.width.into(),
                    height: root.height.into(),
                },
                true,
            )
            .await?;
            let (visual, pixels) = sharing.frame(FramePurpose::VisualObservation).await?;
            let (screenshot, screenshot_pixels) =
                sharing.frame(FramePurpose::InputScreenshot).await?;
            assert_eq!(visual.focus, None);
            assert_eq!(screenshot.focus, Some(first));
            assert_eq!(pixels, screenshot_pixels);
            crate::desktop::check_x11_input_replies(sharing, first).await?;
        }
        let watcher = InputWatcher::open(&control).await?;

        let sink = control.sink();
        let plan = text("Ab\n", InputPace::Immediate);
        sink.prepare(&plan, Some(first.into())).await?;
        let keyboard = control.keymap().await?;
        let expected = ['A', 'b', '\n'].map(|key| {
            keyboard
                .find(if key == '\n' { 0xff0d } else { key as i32 })
                .unwrap()
                .code
        });
        dispatch(&sink, plan, std::future::pending(), || Ok(())).await?;
        let mut typed = Vec::new();
        let mut raw_keys = 0;
        let now = std::time::Instant::now();
        let mut local = crate::handoff::Activity::new(now - crate::handoff::IDLE);
        let mut touches = std::collections::BTreeSet::new();
        let (takeover, events) = watcher.drain_events().await?;
        for event in events {
            if matches!(
                event,
                XEvent::XinputRawKeyPress(_) | XEvent::XinputRawKeyRelease(_)
            ) {
                raw_keys += 1;
            }
            assert!(!takeover.apply(event, &mut local, &mut touches, now)?);
        }
        while let Some(event) = control.connection.poll_for_event()? {
            if let XEvent::KeyPress(key) = event
                && expected.contains(&key.detail)
            {
                assert_eq!(key.event, first);
                if key.detail == expected[0] {
                    assert_ne!(u16::from(key.state) & u16::from(xproto::ModMask::SHIFT), 0);
                }
                typed.push(key.detail);
            }
        }
        assert_eq!(typed, expected);
        assert!(raw_keys > 0);
        assert_eq!(local.signal(now), "idle");

        for (base, modifier, mask) in [
            ("c", Modifier::Ctrl, xproto::ModMask::CONTROL),
            ("v", Modifier::Ctrl, xproto::ModMask::CONTROL),
            ("l", Modifier::Ctrl, xproto::ModMask::CONTROL),
            ("tab", Modifier::Shift, xproto::ModMask::SHIFT),
        ] {
            let (chord, plan) = shortcut(base, modifier)?;
            let sink = control.sink();
            sink.prepare(&plan, Some(first.into())).await?;
            let map = control.keymap().await?;
            let key = map.shortcut(chord)?;
            if base == "tab" {
                assert_eq!(map.effective_symbol(key.code, mask), Some(0xfe20)); // ISO_Left_Tab
            }
            dispatch(&sink, plan, std::future::pending(), || Ok(())).await?;
            let mut events = Vec::new();
            while let Some(event) = connection.poll_for_event()? {
                let (pressed, event) = match event {
                    XEvent::KeyPress(event) => (true, event),
                    XEvent::KeyRelease(event) => (false, event),
                    _ => continue,
                };
                assert_eq!(event.event, first);
                let modifier_active = u16::from(event.state) & u16::from(mask) != 0;
                events.push((event.detail, pressed, modifier_active));
            }
            let modifier = key.modifiers[0].unwrap();
            assert_eq!(
                events,
                [
                    (modifier, true, false),
                    (key.code, true, true),
                    (key.code, false, true),
                    (modifier, false, true),
                ],
                "{base}"
            );
            assert_eq!(
                connection.query_keymap().await?.reply().await?.keys,
                [0; 32]
            );
        }

        let interrupted = control.sink();
        let (chord, plan) = shortcut("c", Modifier::Ctrl)?;
        interrupted.prepare(&plan, Some(first.into())).await?;
        let map = control.keymap().await?;
        let key = map.shortcut(chord)?;
        {
            let mut state = interrupted.action.lock().await;
            interrupted
                .press_modifiers(&mut state, first.into(), &map, key, None)
                .await?;
        }
        focus(&control, second).await?;
        interrupted.release(Event::Shortcut(chord)).await?;
        assert_eq!(
            connection.query_keymap().await?.reply().await?.keys,
            [0; 32]
        );
        while let Some(event) = connection.poll_for_event()? {
            assert!(!matches!(event, XEvent::KeyPress(event) if event.detail == key.code));
        }
        focus(&control, first).await?;

        let stale = control.sink();
        stale
            .prepare(&text("b", InputPace::Immediate), Some(first.into()))
            .await?;
        focus(&control, second).await?;
        assert!(
            stale
                .send(Event::Key('b' as i32, true))
                .await
                .unwrap_err()
                .to_string()
                .contains("focus changed")
        );
        assert!(
            control
                .sink()
                .prepare(&text("a🙂", InputPace::Immediate), Some(second.into()))
                .await
                .is_err()
        );
        assert!(control.connection.poll_for_event()?.is_none());

        let cancelled = control.sink();
        let plan = text("A", InputPace::Slow);
        cancelled.prepare(&plan, Some(second.into())).await?;
        let stop = async {
            loop {
                if let Ok(XEvent::KeyPress(key)) = control.connection.wait_for_event().await
                    && key.detail == expected[0]
                {
                    break;
                }
            }
        };
        let result = timeout(
            Duration::from_secs(2),
            dispatch(&cancelled, plan, stop, || Ok(())),
        )
        .await?;
        assert!(result.unwrap_err().is::<crate::input::InputStopped>());
        assert_eq!(
            control.connection.query_keymap().await?.reply().await?.keys,
            [0; 32]
        );

        let sink = control.sink();
        let pointer = vec![
            Event::Move(25.5, 35.5).into(),
            Event::Button(PointerButton::Left, true).into(),
            Event::Scroll(ScrollAxis::Vertical, 2).into(),
            Event::Scroll(ScrollAxis::Horizontal, -1).into(),
        ]
        .into();
        sink.prepare(&pointer, None).await?;
        dispatch(&sink, pointer, std::future::pending(), || Ok(())).await?;
        assert_eq!(control.pointer().await?, Some((125, 115)));
        assert_eq!(control.frame_geometry(true).await?.cursor, Some((25, 35)));
        let mut buttons = Vec::new();
        while let Some(event) = control.connection.poll_for_event()? {
            match event {
                XEvent::ButtonPress(button) => buttons.push((button.detail, true)),
                XEvent::ButtonRelease(button) => buttons.push((button.detail, false)),
                _ => (),
            }
        }
        assert_eq!(
            buttons,
            [
                (1, true),
                (1, false),
                (5, true),
                (5, false),
                (5, true),
                (5, false),
                (6, true),
                (6, false)
            ]
        );
        let mut mapping = control
            .connection
            .get_pointer_mapping()
            .await?
            .reply()
            .await?
            .map;
        let physical_left = control.button(1).await?;
        let physical_right = control.button(3).await?;
        let original_mapping = mapping.clone();
        mapping.swap(
            usize::from(physical_left - 1),
            usize::from(physical_right - 1),
        );
        assert_eq!(
            control
                .connection
                .set_pointer_mapping(&mapping)
                .await?
                .reply()
                .await?
                .status,
            xproto::MappingStatus::SUCCESS,
        );
        assert_eq!(control.button(3).await?, physical_left);
        let sink = control.sink();
        let right_click = InputPlan::from(vec![
            Event::Move(25.5, 35.5).into(),
            Event::Button(PointerButton::Right, true).into(),
        ]);
        sink.prepare(&right_click, None).await?;
        dispatch(&sink, right_click, std::future::pending(), || Ok(())).await?;
        let mut buttons = Vec::new();
        while let Some(event) = control.connection.poll_for_event()? {
            match event {
                XEvent::ButtonPress(button) => buttons.push((button.event, button.detail, true)),
                XEvent::ButtonRelease(button) => buttons.push((button.event, button.detail, false)),
                _ => (),
            }
        }
        assert_eq!(buttons, [(first, 3, true), (first, 3, false)]);
        assert_eq!(
            control
                .connection
                .set_pointer_mapping(&original_mapping)
                .await?
                .reply()
                .await?
                .status,
            xproto::MappingStatus::SUCCESS,
        );
        control.check_pointer_in_window(first).await?;
        assert!(control.check_pointer_in_window(second).await.is_err());
        let connection = &control.connection;
        let overlay = connection.generate_id().await?;
        connection
            .create_window(
                0,
                overlay,
                control.root,
                120,
                110,
                20,
                20,
                0,
                xproto::WindowClass::INPUT_ONLY,
                0,
                &xproto::CreateWindowAux::new(),
            )
            .await?
            .check()
            .await?;
        connection.map_window(overlay).await?.check().await?;
        assert!(control.check_pointer_in_window(first).await.is_err());

        // A different X11 client can prevent this connection from receiving
        // replies. Isolate the server grab to the test's virtual display.
        let blocker = Control::connect_display(control.geometry).await?;
        let shifted = control.sink();
        let key = Event::Key('A' as i32, true);
        shifted
            .prepare(&text("A", InputPace::Immediate), Some(second.into()))
            .await?;
        // Model interrupted modifier acquisition: cleanup must submit the
        // release even when the server is holding this connection's replies.
        let shift = control.keymap().await?.find('A' as i32)?.modifiers[0].unwrap();
        shifted.action.lock().await.pressed_keys.push(shift);
        control.fake(xproto::KEY_PRESS_EVENT, shift, (0, 0)).await?;
        blocker.connection.grab_server().await?.check().await?;
        let release = timeout(Duration::from_millis(50), shifted.release(key)).await;
        blocker.connection.ungrab_server().await?.check().await?;
        assert!(release.is_err());
        assert_eq!(
            control.connection.query_keymap().await?.reply().await?.keys,
            [0; 32],
            "a delayed X11 reply must not leave the synthetic Shift key held"
        );

        blocker.connection.grab_server().await?.check().await?;
        let stalled_sink = control.sink();
        let stalled_plan = text("a", InputPace::Immediate);
        let (geometry, keyboard) = timeout(X11_TIMEOUT + Duration::from_secs(2), async {
            tokio::join!(
                control.frame_geometry(true),
                stalled_sink.prepare(&stalled_plan, Some(second.into())),
            )
        })
        .await
        .context("X11 input kept waiting for an unresponsive server")?;
        blocker.connection.ungrab_server().await?.check().await?;
        assert_eq!(
            geometry
                .err()
                .expect("geometry should time out")
                .to_string(),
            "Timed out checking X11 display geometry",
        );
        assert_eq!(
            keyboard.unwrap_err().to_string(),
            "Timed out preparing X11 keyboard input",
        );
        assert_eq!(control.frame_geometry(true).await?.cursor, Some((25, 35)));
        stalled_sink
            .prepare(&stalled_plan, Some(second.into()))
            .await?;
        Ok(())
    }
}
