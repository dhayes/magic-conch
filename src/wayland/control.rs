use std::{future::Future, sync::Mutex, time::Duration};

use anyhow::{Context as _, Result, ensure};
use ashpd::desktop::{
    PersistMode, Session,
    remote_desktop::{Axis, DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions},
    screencast::{CursorMode, Screencast},
};
use ashpd::zbus::{
    Connection,
    fdo::{DBusProxy, Error as BusError},
    zvariant::{OwnedObjectPath, OwnedValue},
};
use tokio::time::timeout;

use super::frame::cursor::Observer;
use super::{
    CLOSE_TIMEOUT, Grant, PORTAL_TIMEOUT, PortalOwner, Sharing, ensure_wayland, request_monitor,
    selected_monitor,
};
use crate::input::{
    Chord, Event, EventDelivery, InputPlan, PointerButton, PointerPositionChanged, ScrollAxis, Sink,
};

pub(super) struct Control {
    portal: RemoteDesktop,
    pub(super) keyboard: bool,
    pub(super) cursor: Observer,
    coordinates: Coordinates,
    pub(super) session: Session<RemoteDesktop>,
}

impl Control {
    pub(super) fn can_plan_trajectory(
        &self,
        pixels: (u32, u32),
        logical: Option<(i32, i32)>,
    ) -> bool {
        logical.is_some_and(|size| self.coordinates.covers_monitor(pixels, size))
    }
}

impl Sharing {
    pub(crate) async fn start_control_until(
        stop: impl Future<Output = ()>,
        keyboard: bool,
    ) -> Result<Self> {
        ensure_wayland()?;
        tokio::pin!(stop);
        let (screen, owner, portal, session) = tokio::select! {
            biased;
            _ = &mut stop => anyhow::bail!("Desktop control stopped"),
            result = timeout(PORTAL_TIMEOUT, async {
                // Share a private bus name between the two portals so that
                // cancellation during creation also ends the pending grant.
                let (bus, owner) = PortalOwner::connect().await?;
                let portal = RemoteDesktop::with_connection(bus.clone()).await?;
                let screen = Screencast::with_connection(bus).await?;
                let session = owner.while_owned(async {
                    Ok(portal.create_session(Default::default()).await?)
                }).await?;
                Ok::<_, anyhow::Error>((
                    screen,
                    owner,
                    portal,
                    session,
                ))
            }) => result.context("Timed out creating a Remote Desktop session")?
                .context("Could not create a Remote Desktop session")?,
        };

        let selection = tokio::select! {
            biased;
            _ = stop => Err(anyhow::anyhow!("Desktop control stopped")),
            _ = owner.lost() => Err(anyhow::anyhow!("The desktop portal stopped or restarted")),
            _ = owner.session_closed() => Err(anyhow::anyhow!("Sharing ended at the desktop portal")),
            result = timeout(PORTAL_TIMEOUT, async {
                ensure!(screen.available_cursor_modes().await?.contains(CursorMode::Metadata),
                    "The portal cannot confirm pointer placement on this monitor. Choose view-only sharing.");
                let devices = if keyboard { DeviceType::Pointer | DeviceType::Keyboard } else { DeviceType::Pointer.into() };
                portal.select_devices(
                    &session,
                    SelectDevicesOptions::default().set_devices(devices).set_persist_mode(PersistMode::DoNot),
                ).await.context("Could not request the requested input devices")?
                    .response().context("The portal rejected the requested input devices")?;
                request_monitor(&screen, &session, false, CursorMode::Metadata).await?;
                let selected = portal.start(&session, None, Default::default()).await
                    .context("Could not start the remote control prompt")?
                    .response().context("Desktop control was cancelled or refused")?;
                ensure!(selected.devices().contains(devices), "The portal did not grant the requested input devices");
                let monitor = selected_monitor(selected.streams())?;
                let logical = control_size(monitor.logical_size)?;
                let remote = screen.open_pipe_wire_remote(&session, Default::default()).await?;
                let cursor = Observer::start(remote, monitor.node_id)?;
                // Subscribe before any input or one-shot screenshots can consume
                // the producer's first cursor bitmap. A hidden initial cursor is fine.
                let pixels = cursor.geometry(false).await?.pixels;
                let coordinates = if pixels == (logical.0 as u32, logical.1 as u32) {
                    Coordinates::Unverified
                } else {
                    // ashpd serializes a Session as its validated object path.
                    let path: OwnedObjectPath = serde_json::from_value(serde_json::to_value(&session)?)?;
                    Coordinates::for_session(portal.connection(), &path).await
                };
                Ok((monitor, cursor, coordinates))
            }) => result.context("Timed out waiting for control approval").and_then(|result| result),
        };
        let (monitor, cursor, coordinates) = match selection {
            Ok(monitor) => monitor,
            Err(error) => {
                let _ = timeout(CLOSE_TIMEOUT, session.close()).await;
                return Err(error);
            }
        };
        Ok(Self {
            portal: screen,
            owner,
            grant: Grant::Control(Control {
                portal,
                session,
                keyboard,
                cursor,
                coordinates,
            }),
            monitor,
        })
    }

    pub(crate) fn control_enabled(&self) -> bool {
        matches!(self.grant, Grant::Control(_))
    }

    pub(crate) fn keyboard_enabled(&self) -> bool {
        matches!(&self.grant, Grant::Control(control) if control.keyboard)
    }

    pub(crate) fn input_sink(&self) -> Result<impl Sink + '_> {
        let Grant::Control(control) = &self.grant else {
            anyhow::bail!("Start a new session with control enabled in the panel");
        };
        Ok(PortalSink {
            control,
            sharing: self,
            last_move: Mutex::new(None),
            shortcut_keys: Mutex::new(Vec::new()),
        })
    }
}

struct PortalSink<'a> {
    control: &'a Control,
    sharing: &'a Sharing,
    last_move: Mutex<Option<i64>>,
    shortcut_keys: Mutex<Vec<i32>>,
}

impl Sink for PortalSink<'_> {
    async fn prepare(
        &self,
        plan: &InputPlan,
        _: Option<crate::input::KeyboardFocus>,
    ) -> Result<()> {
        let target = plan.pointer_destination();
        ensure!(
            target.is_some() || self.control.keyboard,
            "Keyboard control is disabled. The user must separately allow typing into focused windows on any display."
        );
        if let Some((start, end)) = plan.drag_endpoints() {
            self.validate_drag_endpoints(start, end)?;
        } else if let Some(target) = target {
            self.portal_point(target)?;
        }
        Ok(())
    }

    fn validate_drag_endpoints(&self, start: (f64, f64), end: (f64, f64)) -> Result<()> {
        let pixels = self.control.cursor.pixels()?;
        let logical = control_size(self.sharing.monitor.logical_size)?;
        let coordinates = self.control.coordinates;
        ensure!(
            coordinates.point(start, pixels, logical)?
                != coordinates.point(end, pixels, logical)?,
            "Drag endpoints resolve to the same portal pointer position"
        );
        Ok(())
    }

    async fn verify_pointer_position(&self, point: (u32, u32), pixels: (u32, u32)) -> Result<()> {
        let since = *self.last_move.lock().unwrap();
        self.control
            .cursor
            .verify(point, pixels, since)
            .await
            .map_err(|error| {
                anyhow::Error::new(PointerPositionChanged)
                    .context(format!("Could not confirm the pointer position: {error}"))
            })
    }

    async fn send(&self, event: Event) -> Result<()> {
        self.send_tracked(event, &mut EventDelivery::default())
            .await
    }

    async fn send_tracked(&self, event: Event, delivery: &mut EventDelivery) -> Result<()> {
        let Control {
            portal, session, ..
        } = self.control;
        let result = match event {
            Event::Move(x, y) => {
                let (x, y) = self.portal_point((x, y))?;
                *self.last_move.lock().unwrap() = Some(
                    super::frame::cursor::monotonic_ns()
                        .context("Cannot verify the cursor timestamp")?,
                );
                delivery.submit();
                portal
                    .notify_pointer_motion_absolute(
                        session,
                        self.sharing.monitor.node_id,
                        x,
                        y,
                        Default::default(),
                    )
                    .await
            }
            Event::Scroll(axis, steps) => {
                let axis = match axis {
                    ScrollAxis::Vertical => Axis::Vertical,
                    ScrollAxis::Horizontal => Axis::Horizontal,
                };
                delivery.submit();
                portal
                    .notify_pointer_axis_discrete(session, axis, steps, Default::default())
                    .await
            }
            Event::Button(button, pressed) => {
                let code = match button {
                    PointerButton::Left => evdev::KeyCode::BTN_LEFT,
                    PointerButton::Right => evdev::KeyCode::BTN_RIGHT,
                };
                delivery.submit();
                portal
                    .notify_pointer_button(
                        session,
                        i32::from(code.code()),
                        key_state(pressed),
                        Default::default(),
                    )
                    .await
            }
            Event::Key(key, pressed) => {
                ensure!(self.control.keyboard, "Keyboard control disabled");
                delivery.submit();
                portal
                    .notify_keyboard_keysym(session, key, key_state(pressed), Default::default())
                    .await
            }
            Event::Shortcut(chord) => return self.press_shortcut(chord, delivery).await,
        };
        result.context("Could not confirm delivery of a Remote Desktop input event")
    }

    async fn release(&self, event: Event) -> Result<()> {
        if matches!(event, Event::Shortcut(_)) {
            let keys = std::mem::take(&mut *self.shortcut_keys.lock().unwrap());
            return release_shortcut_keys(keys, |key| self.shortcut_key(key, KeyState::Released))
                .await;
        }
        if let Some(release) = event.release() {
            self.send(release).await?;
        }
        Ok(())
    }
}

impl PortalSink<'_> {
    async fn press_shortcut(&self, chord: Chord, delivery: &mut EventDelivery) -> Result<()> {
        ensure!(self.control.keyboard, "Keyboard control disabled");
        let keys = chord
            .modifiers()
            .map(|modifier| modifier.keysyms().0 as i32)
            .chain(std::iter::once(chord.keysym));
        for key in keys {
            // A cancelled or failed reply may still have changed keyboard state.
            self.shortcut_keys.lock().unwrap().push(key);
            delivery.submit();
            self.shortcut_key(key, KeyState::Pressed).await?;
        }
        Ok(())
    }

    async fn shortcut_key(&self, key: i32, state: KeyState) -> Result<()> {
        self.control
            .portal
            .notify_keyboard_keysym(&self.control.session, key, state, Default::default())
            .await
            .context("Could not confirm delivery of a Remote Desktop shortcut key")
    }

    fn portal_point(&self, point: (f64, f64)) -> Result<(f64, f64)> {
        self.control.coordinates.point(
            point,
            self.control.cursor.pixels()?,
            control_size(self.sharing.monitor.logical_size)?,
        )
    }
}

async fn release_shortcut_keys<F: Future<Output = Result<()>>>(
    keys: Vec<i32>,
    release: impl Fn(i32) -> F,
) -> Result<()> {
    let mut result = Ok(());
    for key in keys.into_iter().rev() {
        // Keep enough of the dispatcher's cleanup budget for all five keys.
        let released = timeout(Duration::from_millis(300), release(key))
            .await
            .context("Timed out releasing a Remote Desktop shortcut key")
            .and_then(|result| result);
        result = result.and(released);
    }
    result
}

fn control_size(size: Option<(i32, i32)>) -> Result<(i32, i32)> {
    size.filter(|&(w, h)| w > 0 && h > 0)
        .context("The portal did not supply usable monitor coordinates. Choose view-only sharing.")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Coordinates {
    Logical,
    MutterStreamPixels,
    Unverified,
}

impl Coordinates {
    fn covers_monitor(self, pixels: (u32, u32), logical: (i32, i32)) -> bool {
        let logical = (logical.0 as u32, logical.1 as u32);
        match self {
            Self::Logical => true,
            Self::MutterStreamPixels => pixels.0 <= logical.0 && pixels.1 <= logical.1,
            Self::Unverified => pixels == logical,
        }
    }

    pub(super) async fn for_session(bus: &Connection, path: &OwnedObjectPath) -> Self {
        // A running backend alone says nothing about who owns this grant.
        // GetNameOwner never activates a service. Read the backend session at
        // the exact path that the frontend passed to CreateSession.
        async fn owns_session(
            bus: &Connection,
            daemon: &DBusProxy<'_>,
            name: &str,
            path: &OwnedObjectPath,
        ) -> Result<bool> {
            let owner = match daemon.get_name_owner(name.try_into()?).await {
                Ok(owner) => owner,
                Err(BusError::NameHasNoOwner(_)) => return Ok(false),
                Err(error) => return Err(error.into()),
            };
            let reply = bus
                .call_method(
                    Some(owner.as_str()),
                    path.as_str(),
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &("org.freedesktop.impl.portal.Session", "version"),
                )
                .await;
            match reply {
                Ok(reply) => {
                    u32::try_from(reply.body().deserialize::<OwnedValue>()?)?;
                    Ok(true)
                }
                Err(error) => match BusError::from(error) {
                    // GDBus uses UnknownMethod for an unexported object path.
                    BusError::UnknownObject(_)
                    | BusError::UnknownMethod(_)
                    | BusError::UnknownInterface(_) => Ok(false),
                    error => Err(error.into()),
                },
            }
        }
        let owners = timeout(Duration::from_millis(500), async {
            let daemon = DBusProxy::new(bus).await?;
            tokio::try_join!(
                owns_session(
                    bus,
                    &daemon,
                    "org.freedesktop.impl.portal.desktop.gnome",
                    path
                ),
                owns_session(
                    bus,
                    &daemon,
                    "org.freedesktop.impl.portal.desktop.kde",
                    path
                ),
            )
        })
        .await;
        match owners {
            Ok(Ok((true, false))) => Self::MutterStreamPixels,
            Ok(Ok((false, true))) => Self::Logical,
            _ => Self::Unverified,
        }
    }

    fn point(
        self,
        (x, y): (f64, f64),
        pixels: (u32, u32),
        logical: (i32, i32),
    ) -> Result<(f64, f64)> {
        let width = f64::from(logical.0);
        let height = f64::from(logical.1);
        let scale_x = f64::from(pixels.0) / width;
        let scale_y = f64::from(pixels.1) / height;
        // An interior quarter-pixel survives truncation and nearest-integer
        // rounding. GNOME passes stream pixels to Mutter, which divides by its
        // view scale. The portal frontend still checks *logical* bounds.
        let point = match self {
            Self::MutterStreamPixels => {
                ((x * scale_x - 0.25).max(0.0), (y * scale_y - 0.25).max(0.0))
            }
            Self::Unverified if pixels != (logical.0 as u32, logical.1 as u32) => anyhow::bail!(
                "Could not verify the pointer coordinate mapping for this scaled monitor. Use 100% display scale for pointer control."
            ),
            Self::Logical | Self::Unverified => {
                ((x - 0.25 / scale_x).max(0.0), (y - 0.25 / scale_y).max(0.0))
            }
        };
        ensure!(
            point.0 < width && point.1 < height,
            "The desktop portal cannot address this part of the scaled monitor. Use 100% display scale for pointer control."
        );
        Ok(point)
    }
}

fn key_state(pressed: bool) -> KeyState {
    if pressed {
        KeyState::Pressed
    } else {
        KeyState::Released
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn shortcut_releases_every_key_in_reverse_after_failed_and_stalled_replies() {
        let attempted = Mutex::new(Vec::new());
        let error = release_shortcut_keys(vec![1, 2, 3, 4, 5], |key| {
            let attempted = &attempted;
            async move {
                attempted.lock().unwrap().push(key);
                match key {
                    5 => anyhow::bail!("Lost base-key release acknowledgement"),
                    4 => std::future::pending().await,
                    _ => Ok(()),
                }
            }
        })
        .await
        .unwrap_err();
        assert_eq!(*attempted.lock().unwrap(), [5, 4, 3, 2, 1]);
        assert_eq!(error.to_string(), "Lost base-key release acknowledgement");
    }

    #[test]
    fn pointer_grant_requires_positive_logical_dimensions() {
        for size in [None, Some((0, 80)), Some((80, -1))] {
            assert!(control_size(size).is_err());
        }
        assert_eq!(control_size(Some((80, 40))).unwrap(), (80, 40));
    }
    #[test]
    fn portal_motion_handles_the_frontend_clamp_and_each_producers_scale() {
        for (pixels, logical) in [
            ((1920, 1080), (1920, 1080)),
            ((3840, 2160), (1920, 1080)),
            ((1920, 1080), (1536, 864)),
            ((1080, 1920), (720, 1280)),
        ] {
            assert!(Coordinates::Logical.covers_monitor(pixels, logical));
            assert_eq!(
                Coordinates::MutterStreamPixels.covers_monitor(pixels, logical),
                pixels.0 <= logical.0 as u32 && pixels.1 <= logical.1 as u32
            );
            for (x, y) in [
                (0, 0),
                (47, 83),
                (800, 500),
                (logical.0 as u32 - 1, logical.1 as u32 - 1),
                (pixels.0 - 1, pixels.1 - 1),
            ] {
                let scale = (
                    f64::from(pixels.0) / f64::from(logical.0),
                    f64::from(pixels.1) / f64::from(logical.1),
                );
                let centre = (
                    (f64::from(x) + 0.5) / scale.0,
                    (f64::from(y) + 0.5) / scale.1,
                );
                let kde = Coordinates::Logical.point(centre, pixels, logical).unwrap();
                assert_eq!(((kde.0 * scale.0) as u32, (kde.1 * scale.1) as u32), (x, y));
                let gnome = Coordinates::MutterStreamPixels.point(centre, pixels, logical);
                if x < logical.0 as u32 && y < logical.1 as u32 {
                    let sent = gnome.unwrap();
                    assert!(sent.0 < f64::from(logical.0) && sent.1 < f64::from(logical.1));
                    // GNOME's backend forwards portal coordinates unchanged. Mutter
                    // divides by the view scale before the cursor producer rounds.
                    let stage = (sent.0 / scale.0, sent.1 / scale.1);
                    assert_eq!(
                        (
                            (stage.0 * scale.0).round() as u32,
                            (stage.1 * scale.1).round() as u32
                        ),
                        (x, y)
                    );
                } else {
                    assert!(gnome.unwrap_err().to_string().contains("cannot address"));
                }
                assert_eq!(
                    Coordinates::Unverified
                        .point(centre, pixels, logical)
                        .is_ok(),
                    scale == (1.0, 1.0)
                );
            }
        }
    }
}
