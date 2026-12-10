use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use tokio::task::JoinSet;
use x11rb_async::{
    connection::Connection as _,
    protocol::{
        Event,
        xinput::{self, ConnectionExt as _},
        xkb::ConnectionExt as _,
        xproto::{self, ConnectionExt as _},
    },
    rust_connection::RustConnection,
};

use crate::handoff::Activity;

use super::{Control, X11_TIMEOUT};

const ALL_DEVICES: xinput::DeviceId = 0;
const ESCAPE: u32 = 0xff1b;
const CONTROL_LEFT: u32 = 0xffe3;
const CONTROL_RIGHT: u32 = 0xffe4;

pub(in crate::x11) struct InputWatcher {
    connection: RustConnection,
    _driver: JoinSet<()>,
    takeover: Takeover,
}

impl InputWatcher {
    pub(in crate::x11) async fn open(control: &Control) -> Result<Self> {
        tokio::time::timeout(X11_TIMEOUT, async {
            // Raw event parsing can block on the connection's extension cache.
            // Keep it off the connection holding XKB/XTEST requests and server grabs.
            let (connection, screen, drive) = RustConnection::connect(None).await?;
            ensure!(
                connection.setup().roots[screen].root == control.root,
                "The X11 input watcher connected to a different screen"
            );
            let mut driver = JoinSet::new();
            driver.spawn(async move {
                let _ = drive.await;
            });
            let xkb = connection.xkb_use_extension(1, 0).await?.reply().await?;
            ensure!(xkb.supported, "X11 control requires the XKB extension");
            let takeover = Takeover::setup(control, &connection).await?;
            Ok(Self {
                connection,
                _driver: driver,
                takeover,
            })
        })
        .await
        .context("Timed out preparing X11 local input monitoring")?
    }

    pub(in crate::x11) async fn watch(
        &self,
        activity: impl FnMut(&'static str),
    ) -> Result<&'static str> {
        self.takeover.watch(&self.connection, activity).await
    }

    #[cfg(test)]
    pub(super) async fn drain_events(&self) -> Result<(&Takeover, Vec<Event>)> {
        // Fence the watcher connection after sending input on another client.
        self.connection.get_input_focus().await?.reply().await?;
        let mut events = Vec::new();
        while let Some(event) = self.connection.poll_for_event()? {
            events.push(event);
        }
        Ok((&self.takeover, events))
    }
}

pub(crate) struct Takeover {
    physical: BTreeSet<xinput::DeviceId>,
    synthetic: BTreeSet<xinput::DeviceId>,
    escape: BTreeSet<u8>,
    modifiers: BTreeSet<u8>,
}

impl Takeover {
    pub(crate) async fn open(control: &Control) -> Result<Self> {
        tokio::time::timeout(X11_TIMEOUT, Self::setup(control, &control.connection))
            .await
            .context("Timed out preparing X11 local input monitoring")?
    }

    async fn setup(control: &Control, conn: &RustConnection) -> Result<Self> {
        let version = conn.xinput_xi_query_version(2, 2).await?.reply().await?;
        ensure!(
            (version.major_version, version.minor_version) >= (2, 2),
            "X11 control needs XInput 2.2 to monitor local input"
        );

        let marker = conn
            .intern_atom(true, b"XTEST Device")
            .await?
            .reply()
            .await?
            .atom;
        ensure!(
            marker != 0,
            "The X11 server did not identify its synthetic input devices"
        );
        use xinput::XIEventMask as Mask;
        let raw = Mask::RAW_KEY_PRESS
            | Mask::RAW_KEY_RELEASE
            | Mask::RAW_BUTTON_PRESS
            | Mask::RAW_BUTTON_RELEASE
            | Mask::RAW_MOTION
            | Mask::RAW_TOUCH_BEGIN
            | Mask::RAW_TOUCH_UPDATE
            | Mask::RAW_TOUCH_END;
        let selection = xinput::EventMask {
            deviceid: ALL_DEVICES,
            mask: vec![raw | Mask::HIERARCHY | Mask::DEVICE_CHANGED],
        };
        conn.xinput_xi_select_events(control.root, &[selection])
            .await?
            .check()
            .await?;

        // Subscribe first so that activity during the initial state check remains queued.
        let held_keys = conn.query_keymap().await?.reply().await?.keys;
        ensure!(
            held_keys == [0; 32],
            "Release all keys before starting X11 control"
        );
        let keymap = control.keymap().await?;
        let escape: BTreeSet<_> = keymap.codes_for_keysym(ESCAPE).collect();
        let modifiers: BTreeSet<_> = keymap
            .codes_for_keysym(CONTROL_LEFT)
            .chain(keymap.codes_for_keysym(CONTROL_RIGHT))
            .collect();

        let devices = conn
            .xinput_xi_query_device(ALL_DEVICES)
            .await?
            .reply()
            .await?
            .infos;
        let mut physical = BTreeSet::new();
        let mut synthetic = BTreeSet::new();
        let mut keyboard = false;
        let mut pointer = false;
        let mut master_keyboards = 0;
        let mut master_pointers = 0;
        for device in devices.iter().filter(|device| device.enabled) {
            if device.type_ == xinput::DeviceType::MASTER_KEYBOARD {
                master_keyboards += 1;
                continue;
            }
            if device.type_ == xinput::DeviceType::MASTER_POINTER {
                master_pointers += 1;
                continue;
            }
            let properties = conn
                .xinput_xi_list_properties(device.deviceid)
                .await?
                .reply()
                .await?;
            if properties.properties.contains(&marker) {
                synthetic.insert(device.deviceid);
                continue;
            }
            physical.insert(device.deviceid);
            for class in &device.classes {
                match &class.data {
                    xinput::DeviceClassData::Key(keys)
                        if device.type_ == xinput::DeviceType::SLAVE_KEYBOARD =>
                    {
                        let supports = |codes: &BTreeSet<u8>| {
                            codes
                                .iter()
                                .any(|&code| keys.keys.contains(&u32::from(code)))
                        };
                        keyboard |= supports(&escape) && supports(&modifiers);
                    }
                    xinput::DeviceClassData::Button(buttons) => {
                        ensure!(
                            buttons.state.iter().all(|&mask| mask == 0),
                            "Release all pointer buttons before starting X11 control"
                        );
                        pointer |= device.type_ == xinput::DeviceType::SLAVE_POINTER;
                    }
                    _ => (),
                }
            }
        }

        ensure!(
            master_keyboards == 1 && master_pointers == 1,
            "X11 control requires one core keyboard and pointer pair"
        );
        ensure!(
            synthetic.len() == 2,
            "The X11 server did not identify its XTEST keyboard and pointer"
        );
        ensure!(
            keyboard && pointer,
            "X11 control needs a local pointer and a keyboard supporting Ctrl+Escape"
        );
        Ok(Self {
            physical,
            synthetic,
            escape,
            modifiers,
        })
    }

    async fn watch(
        &self,
        connection: &RustConnection,
        mut activity: impl FnMut(&'static str),
    ) -> Result<&'static str> {
        let now = Instant::now();
        let mut local = Activity::new(now);
        let mut touches = BTreeSet::new();
        let mut timer = tokio::time::interval(Duration::from_millis(50));
        let mut reported = now;
        let mut reported_event = now;
        let mut previous = "active";
        loop {
            let now = tokio::select! {
                biased;
                result = connection.wait_for_event() => {
                    let now = Instant::now();
                    if self.apply(result?, &mut local, &mut touches, now)? {
                        return Ok("Sharing stopped by Ctrl+Escape");
                    }
                    now
                }
                _ = timer.tick() => Instant::now(),
            };
            let state = if touches.is_empty() {
                local.signal(now)
            } else {
                "held"
            };
            // Polling detects handback. Only new physical events extend the countdown.
            if should_report(
                state,
                previous,
                local.last_event(),
                reported_event,
                now - reported,
            ) {
                activity(state);
                previous = state;
                reported = now;
                reported_event = local.last_event();
            }
        }
    }

    pub(super) fn apply(
        &self,
        event: Event,
        local: &mut Activity,
        touches: &mut BTreeSet<(u16, u32)>,
        now: Instant,
    ) -> Result<bool> {
        if matches!(
            &event,
            Event::XinputHierarchy(_)
                | Event::MappingNotify(xproto::MappingNotifyEvent {
                    request: xproto::Mapping::KEYBOARD | xproto::Mapping::MODIFIER,
                    ..
                })
        ) || matches!(&event, Event::XinputDeviceChanged(change) if change.reason == xinput::ChangeReason::DEVICE_CHANGE)
        {
            anyhow::bail!(
                "The X11 input devices or key bindings changed. Start a fresh control session"
            );
        }
        let source = match &event {
            Event::XinputRawKeyPress(e) | Event::XinputRawKeyRelease(e) => e.sourceid,
            Event::XinputRawButtonPress(e)
            | Event::XinputRawButtonRelease(e)
            | Event::XinputRawMotion(e) => e.sourceid,
            Event::XinputRawTouchBegin(e)
            | Event::XinputRawTouchUpdate(e)
            | Event::XinputRawTouchEnd(e) => e.sourceid,
            _ => return Ok(false),
        };
        if self.synthetic.contains(&source) {
            return Ok(false);
        }
        ensure!(
            self.physical.contains(&source),
            "The X11 server reported input from an unknown device"
        );
        let device = usize::from(source);
        match event {
            Event::XinputRawKeyPress(e) | Event::XinputRawKeyRelease(e) => {
                let code = u8::try_from(e.detail).context("Invalid X11 key code")?;
                let value = if e.event_type == u16::from(xinput::RAW_KEY_RELEASE_EVENT) {
                    0
                } else if u32::from(e.flags) & u32::from(xinput::KeyEventFlags::KEY_REPEAT) != 0 {
                    2
                } else {
                    1
                };
                return Ok(local.key_with_role(
                    device,
                    u16::from(code),
                    value,
                    self.modifiers.contains(&code),
                    self.escape.contains(&code),
                    now,
                ));
            }
            Event::XinputRawButtonPress(e) | Event::XinputRawButtonRelease(e) => {
                let code =
                    u16::from(u8::try_from(e.detail).context("Invalid X11 button code")?) + 256;
                let value = if e.event_type == u16::from(xinput::RAW_BUTTON_RELEASE_EVENT) {
                    0
                } else {
                    1
                };
                local.key_with_role(device, code, value, false, false, now);
            }
            Event::XinputRawTouchBegin(e) => {
                touches.insert((source, e.detail));
            }
            Event::XinputRawTouchEnd(e) => {
                touches.remove(&(source, e.detail));
            }
            _ => (),
        }
        local.motion(now);
        Ok(false)
    }
}

fn should_report(
    state: &str,
    previous: &str,
    last_event: Instant,
    reported_event: Instant,
    since_report: Duration,
) -> bool {
    state != previous
        || (state != "idle"
            && last_event > reported_event
            && since_report >= Duration::from_millis(100))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handoff::IDLE;

    #[test]
    fn timer_ticks_do_not_restart_the_handback_countdown() {
        let event = Instant::now();
        let input = Activity::new(event);
        for second in 1..5 {
            let elapsed = Duration::from_secs(second);
            assert!(!should_report(
                input.signal(event + elapsed),
                "active",
                event,
                event,
                elapsed,
            ));
        }
        assert!(should_report(
            input.signal(event + IDLE),
            "active",
            event,
            event,
            IDLE
        ));
        assert!(should_report(
            "active",
            "active",
            event + Duration::from_secs(1),
            event,
            Duration::from_secs(1)
        ));
        assert!(should_report(
            "held",
            "active",
            event,
            event,
            Duration::ZERO
        ));
    }

    fn key(source: u16, detail: u32, pressed: bool) -> Event {
        let event = xinput::RawKeyPressEvent {
            sourceid: source,
            detail,
            event_type: if pressed {
                xinput::RAW_KEY_PRESS_EVENT
            } else {
                xinput::RAW_KEY_RELEASE_EVENT
            },
            ..Default::default()
        };
        if pressed {
            Event::XinputRawKeyPress(event)
        } else {
            Event::XinputRawKeyRelease(event)
        }
    }

    #[test]
    fn only_local_key_activity_holds_or_stops_sharing() -> Result<()> {
        let monitor = Takeover {
            physical: [8, 9].into(),
            synthetic: [4, 5].into(),
            escape: [9].into(),
            modifiers: [37, 105].into(),
        };
        let now = Instant::now();
        let mut activity = Activity::new(now - IDLE);
        let mut touches = BTreeSet::new();
        assert!(!monitor.apply(key(5, 37, true), &mut activity, &mut touches, now)?);
        assert_eq!(activity.signal(now), "idle");
        assert!(!monitor.apply(key(8, 105, true), &mut activity, &mut touches, now)?);
        assert_eq!(activity.signal(now + IDLE), "held");
        assert!(!monitor.apply(key(5, 9, true), &mut activity, &mut touches, now)?);
        assert!(monitor.apply(key(9, 9, true), &mut activity, &mut touches, now)?);
        assert!(!monitor.apply(key(9, 9, false), &mut activity, &mut touches, now)?);
        assert!(!monitor.apply(key(8, 105, false), &mut activity, &mut touches, now)?);
        assert_eq!(activity.signal(now + IDLE), "idle");
        assert!(
            monitor
                .apply(key(12, 9, true), &mut activity, &mut touches, now)
                .is_err()
        );
        Ok(())
    }
}
