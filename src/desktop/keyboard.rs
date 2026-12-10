use std::{
    collections::BTreeSet,
    env, fs, io,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::handoff::Activity;
use anyhow::{Context as _, Result, ensure};
use evdev::{
    AbsoluteAxisCode as Axis, EventType, InputEvent, KeyCode, SynchronizationCode,
    raw_stream::RawDevice,
};

pub(super) type Signals = tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>;

pub(super) async fn start(control: bool) -> Result<(tokio::process::Child, Signals)> {
    use std::process::Stdio;
    use tokio::io::AsyncBufReadExt;

    let mut child = super::helper_command()
        .arg("--keyboard-watch")
        .env(
            "DESKTOP_MCP_PHYSICAL_WATCH",
            if control { "control" } else { "stop" },
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("Could not start the physical-key stop helper")?;
    let mut signals =
        tokio::io::BufReader::new(child.stdout.take().context("Missing stop helper pipe")?).lines();
    let ready = tokio::time::timeout(Duration::from_secs(3), signals.next_line()).await??;
    ensure!(
        ready.as_deref() == Some("ready"),
        "{}",
        if control {
            "Physical input monitoring is unavailable. Check access to the active seat's physical keyboards and pointers."
        } else {
            "View-only sharing needs a readable physical keyboard for Ctrl+Escape."
        }
    );
    Ok((child, signals))
}

// This process reports only aggregate activity and stop signals. It never grabs devices or emits key codes.
pub(crate) fn watch() -> Result<()> {
    let seat = env::var("XDG_SEAT").unwrap_or_else(|_| "seat0".into());
    let control =
        env::var_os("DESKTOP_MCP_PHYSICAL_WATCH").as_deref() != Some(std::ffi::OsStr::new("stop"));
    let paths = input_devices(&seat, control)?;
    ensure!(
        !paths.is_empty(),
        "No physical keyboard found for the active seat"
    );
    let mut devices = paths
        .iter()
        .map(|path| {
            let device = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
                .context("Cannot read a physical input device")?;
            let clock = libc::CLOCK_MONOTONIC;
            let request = libc::_IOW::<libc::c_int>(u32::from(b'E'), 0xa0);
            // SAFETY: EVIOCSCLOCKID reads one valid int from clock on an open evdev fd.
            if unsafe { libc::ioctl(device.as_raw_fd(), request, &raw const clock) } < 0 {
                return Err(io::Error::last_os_error())
                    .context("Could not select a physical input clock");
            }
            Ok(RawDevice::from_fd(device.into())?)
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        devices.iter().any(|d| d
            .supported_keys()
            .is_some_and(|k| k.contains(KeyCode::KEY_ESC)
                && (k.contains(KeyCode::KEY_LEFTCTRL) || k.contains(KeyCode::KEY_RIGHTCTRL)))),
        "A physical keyboard supporting Ctrl+Escape is required"
    );
    let mut input = Activity::new(Instant::now());
    for (index, device) in devices.iter().enumerate() {
        if device.supported_keys().is_none() {
            continue;
        }
        for key in device.get_key_state()?.iter() {
            input.key(index, key.0, 2, Instant::now());
        }
    }
    let mut contacts = devices
        .iter()
        .map(|device| {
            if control {
                Contacts::snapshot(device)
            } else {
                Ok(None)
            }
        })
        .collect::<Result<Vec<_>>>()?;
    println!("ready");
    let mut previous = "";
    let mut reported = Instant::now();
    let mut next_scan = Instant::now();
    let mut pending = Vec::new();
    loop {
        // Work through input that was already queued when this scan began.
        // Newer events stay pending so enumeration order cannot move them
        // ahead of older events from a device already visited in this scan.
        let cutoff = event_clock_now().context("Could not read the physical input clock")?;
        for (index, device) in devices.iter_mut().enumerate() {
            read_events(device, index, cutoff, &mut pending)?;
        }
        let changed = match apply_events(
            &mut input,
            &mut contacts,
            &mut pending,
            cutoff,
            Instant::now(),
        ) {
            BatchActivity::Stop => {
                println!("stop");
                return Ok(());
            }
            BatchActivity::Changed => true,
            BatchActivity::Quiet => false,
        };
        for (device, touch) in devices.iter().zip(&mut contacts) {
            if let Some(touch) = touch
                && touch.changed
            {
                touch.refresh(device)?;
            }
        }
        let now = Instant::now();
        let signal = if contacts.iter().flatten().any(|touch| touch.held) {
            "held"
        } else {
            input.signal(now)
        };
        if control
            && (signal != previous
                || (changed
                    && signal == "active"
                    && reported.elapsed() >= Duration::from_millis(100)))
        {
            println!("{signal}");
            previous = signal;
            reported = now;
        }
        if reported.elapsed() >= Duration::from_secs(1) {
            println!("alive");
            reported = now;
        }
        if Instant::now() >= next_scan {
            ensure!(
                input_devices(&seat, control)? == paths,
                "Physical input device coverage changed"
            );
            next_scan = Instant::now() + Duration::from_millis(250);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn event_clock_now() -> io::Result<SystemTime> {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: clock_gettime initializes one timespec on success.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, time.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // evdev represents the raw timestamp as an offset from UNIX_EPOCH.
    let time = unsafe { time.assume_init() };
    Ok(UNIX_EPOCH + Duration::new(time.tv_sec as u64, time.tv_nsec as u32))
}

fn read_events(
    device: &mut RawDevice,
    index: usize,
    cutoff: SystemTime,
    pending: &mut Vec<(usize, InputEvent)>,
) -> Result<()> {
    loop {
        let events = match device.fetch_events() {
            Ok(events) => events,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) => return Err(error).context("Physical input monitoring failed"),
        };
        let mut last = None;
        for event in events {
            ensure!(
                event.event_type() != EventType::SYNCHRONIZATION
                    || event.code() != SynchronizationCode::SYN_DROPPED.0,
                "Physical input events lost"
            );
            last = Some(event.timestamp());
            if matches!(
                event.event_type(),
                EventType::KEY | EventType::RELATIVE | EventType::ABSOLUTE
            ) {
                pending.push((index, event));
            }
        }
        if last.is_none_or(|timestamp| timestamp >= cutoff) {
            return Ok(());
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum BatchActivity {
    Quiet,
    Changed,
    Stop,
}

// Type-B touch devices retain one tracking ID per slot even when the contact
// is stationary and the driver emits no motion or BTN_TOUCH events.
struct Contacts {
    slot_count: usize,
    held: bool,
    changed: bool,
}

impl Contacts {
    const MAX_SLOTS: usize = 256;

    fn snapshot(device: &RawDevice) -> Result<Option<Self>> {
        let Some(axes) = device.supported_absolute_axes() else {
            return Ok(None);
        };
        if !axes.contains(Axis::ABS_MT_SLOT) {
            ensure!(
                !axes.contains(Axis::ABS_MT_POSITION_X)
                    || device
                        .supported_keys()
                        .is_some_and(|k| k.contains(KeyCode::BTN_TOUCH)),
                "Cannot establish held-contact state on this touch device"
            );
            return Ok(None);
        }
        ensure!(
            axes.contains(Axis::ABS_MT_TRACKING_ID),
            "Touch device has slots without tracking IDs"
        );
        let slot = device.get_abs_state()?[usize::from(Axis::ABS_MT_SLOT.0)];
        ensure!(
            slot.minimum == 0 && (0..Self::MAX_SLOTS as i32).contains(&slot.maximum),
            "Unsupported touch slot range"
        );
        let mut result = Self {
            slot_count: slot.maximum as usize + 1,
            held: false,
            changed: true,
        };
        result.refresh(device)?;
        Ok(Some(result))
    }

    fn refresh(&mut self, device: &RawDevice) -> Result<()> {
        let mut values = [-1_i32; Self::MAX_SLOTS + 1];
        values[0] = i32::from(Axis::ABS_MT_TRACKING_ID.0);
        let request = libc::_IOR::<[i32; Self::MAX_SLOTS + 1]>(u32::from(b'E'), 0x0a);
        // SAFETY: EVIOCGMTSLOTS reads the axis code and writes at most the
        // tracking IDs that fit in this fixed-size, aligned ioctl buffer.
        if unsafe { libc::ioctl(device.as_raw_fd(), request, values.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error()).context("Cannot read held touch slots");
        }
        self.update(&values[1..=self.slot_count]);
        Ok(())
    }

    fn update(&mut self, tracking: &[i32]) {
        self.held = tracking.iter().any(|&id| id >= 0);
        self.changed = false;
    }
}

fn apply_events(
    input: &mut Activity,
    contacts: &mut [Option<Contacts>],
    pending: &mut Vec<(usize, InputEvent)>,
    cutoff: SystemTime,
    now: Instant,
) -> BatchActivity {
    // A stable sort preserves the kernel's within-device order for equal timestamps.
    pending.sort_by_key(|(_, event)| event.timestamp());
    let ready = pending.partition_point(|(_, event)| event.timestamp() < cutoff);
    for (device, event) in pending.drain(..ready) {
        if event.event_type() == EventType::KEY {
            if input.key(device, event.code(), event.value(), now) {
                return BatchActivity::Stop;
            }
        } else {
            if event.event_type() == EventType::ABSOLUTE
                && event.code() == Axis::ABS_MT_TRACKING_ID.0
                && let Some(Some(contact)) = contacts.get_mut(device)
            {
                contact.changed = true;
            }
            input.motion(now);
        }
    }
    if ready == 0 {
        BatchActivity::Quiet
    } else {
        BatchActivity::Changed
    }
}

fn input_devices(seat: &str, control: bool) -> Result<BTreeSet<PathBuf>> {
    let mut devices = BTreeSet::new();
    for entry in fs::read_dir("/sys/class/input").context("Cannot enumerate Linux input devices")? {
        let entry = entry?;
        if !entry.file_name().as_encoded_bytes().starts_with(b"event") {
            continue;
        }
        let number = match fs::read_to_string(entry.path().join("dev")) {
            Err(e) if !control && e.kind() == io::ErrorKind::NotFound => continue,
            number => number?,
        };
        let data = match fs::read_to_string(format!("/run/udev/data/c{}", number.trim())) {
            Err(e) if !control && e.kind() == io::ErrorKind::NotFound => continue,
            data => data.context("Missing udev metadata for a physical input device")?,
        };
        if !included_in_watch(control, &data) {
            continue;
        }
        if physical_input_on_seat(seat, &data, &entry.path().canonicalize()?, || {
            fs::read_to_string(entry.path().join("device/id/bustype"))
        })? {
            let path = PathBuf::from("/dev/input").join(entry.file_name());
            let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
            // SAFETY: cpath is a valid NUL-terminated path throughout access().
            ensure!(
                unsafe { libc::access(cpath.as_ptr(), libc::R_OK) } == 0,
                "Input device read permission lost"
            );
            devices.insert(path);
        }
    }
    Ok(devices)
}

fn included_in_watch(control: bool, data: &str) -> bool {
    control || data.lines().any(|line| line == "E:ID_INPUT_KEYBOARD=1")
}

// BlueZ creates physical Bluetooth HID keyboards through the kernel UHID interface.
fn physical_input_on_seat(
    seat: &str,
    data: &str,
    path: &Path,
    bus: impl FnOnce() -> io::Result<String>,
) -> Result<bool> {
    let device_seat = data
        .lines()
        .find_map(|line| line.strip_prefix("E:ID_SEAT="))
        .unwrap_or("seat0");
    if seat != device_seat
        || !data.lines().any(|line| {
            matches!(
                line,
                "E:ID_INPUT_KEYBOARD=1"
                    | "E:ID_INPUT_KEY=1"
                    | "E:ID_INPUT_MOUSE=1"
                    | "E:ID_INPUT_TOUCHPAD=1"
                    | "E:ID_INPUT_TRACKBALL=1"
                    | "E:ID_INPUT_POINTINGSTICK=1"
                    | "E:ID_INPUT_TOUCHSCREEN=1"
                    | "E:ID_INPUT_TABLET=1"
            )
        })
    {
        return Ok(false);
    }
    if path.starts_with("/sys/devices/virtual") {
        ensure!(
            path.starts_with("/sys/devices/virtual/misc/uhid") && bus()?.trim() == "0005",
            "Cannot establish physical origin of an input device on the active seat"
        );
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_cross_device_shortcuts_in_kernel_timestamp_order() {
        fn press(code: KeyCode, microseconds: libc::suseconds_t) -> InputEvent {
            InputEvent::from(libc::input_event {
                time: libc::timeval {
                    tv_sec: 0,
                    tv_usec: microseconds,
                },
                type_: EventType::KEY.0,
                code: code.0,
                value: 1,
            })
        }

        let now = Instant::now();
        let cutoff = UNIX_EPOCH + Duration::from_micros(30);
        let mut pending = vec![
            (0, press(KeyCode::KEY_ESC, 20)),
            (1, press(KeyCode::KEY_LEFTCTRL, 10)),
        ];
        assert_eq!(
            apply_events(&mut Activity::new(now), &mut [], &mut pending, cutoff, now),
            BatchActivity::Stop
        );

        let mut pending = vec![
            (0, press(KeyCode::KEY_LEFTCTRL, 20)),
            (1, press(KeyCode::KEY_ESC, 10)),
        ];
        let mut input = Activity::new(now);
        let earlier_cutoff = UNIX_EPOCH + Duration::from_micros(20);
        assert_eq!(
            apply_events(&mut input, &mut [], &mut pending, earlier_cutoff, now),
            BatchActivity::Changed
        );
        assert_eq!(pending.len(), 1);
        assert_eq!(
            apply_events(&mut input, &mut [], &mut pending, cutoff, now),
            BatchActivity::Changed
        );
    }

    #[test]
    fn stationary_contacts_remain_held_until_every_slot_is_released() {
        let mut contacts = Contacts {
            slot_count: 2,
            held: false,
            changed: true,
        };
        contacts.update(&[52, 81]);
        assert!(contacts.held);
        contacts.update(&[-1, 81]);
        assert!(contacts.held);
        contacts.update(&[-1, -1]);
        assert!(!contacts.held);
    }

    #[test]
    fn stop_only_watch_does_not_require_pointing_devices() {
        assert!(included_in_watch(false, "E:ID_INPUT_KEYBOARD=1"));
        for kind in ["MOUSE", "TABLET", "TOUCHSCREEN", "TOUCHPAD"] {
            let data = format!("E:ID_INPUT_{kind}=1");
            assert!(!included_in_watch(false, &data));
            assert!(included_in_watch(true, &data));
        }
    }

    #[test]
    fn includes_pointer_devices_on_the_selected_seat() {
        let path = Path::new("/sys/devices/platform/input/event3");
        for kind in ["MOUSE", "TOUCHPAD", "POINTINGSTICK", "TRACKBALL"] {
            let metadata = format!("E:ID_INPUT_{kind}=1");
            assert!(physical_input_on_seat("seat0", &metadata, path, || unreachable!()).unwrap());
            assert!(!physical_input_on_seat("seat1", &metadata, path, || unreachable!()).unwrap());
        }
    }

    #[test]
    fn covers_built_in_and_bluetooth_keyboards_together() {
        let devices = [
            (
                "/sys/devices/platform/i8042/input/event3",
                "0011",
                "E:ID_INPUT_KEYBOARD=1",
            ),
            (
                "/sys/devices/virtual/misc/uhid/0005:abcd/input/event6",
                "0005",
                "E:ID_INPUT_KEYBOARD=1",
            ),
            (
                "/sys/devices/virtual/input/input7/event7",
                "0006",
                "E:ID_INPUT_KEYBOARD=1\nE:ID_SEAT=seat1",
            ),
        ];
        let selected: Vec<_> = devices
            .iter()
            .filter(|(path, bus, data)| {
                physical_input_on_seat("seat0", data, Path::new(path), || Ok(bus.to_string()))
                    .unwrap()
            })
            .collect();
        assert_eq!(selected, [&devices[0], &devices[1]]);
        assert!(
            physical_input_on_seat("seat0", "E:ID_INPUT_KEY=1", Path::new(devices[2].0), || Ok(
                "0006".into()
            ))
            .is_err()
        );
    }
}
