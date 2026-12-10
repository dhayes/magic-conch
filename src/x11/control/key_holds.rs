use std::{
    collections::BTreeSet,
    os::fd::{AsFd, OwnedFd},
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    process::{Child, Command},
    time::{sleep_until, timeout},
};
use uuid::Uuid;
use x11rb_async::{
    connection::Connection as _,
    protocol::{
        Event,
        randr::{self, ConnectionExt as _},
        xproto::{self, ConnectionExt as _},
    },
};

use crate::{
    handoff::Activity,
    input::{Modifier, base_keysym},
    x11::Monitor,
};

use super::{Control, Takeover, X11_TIMEOUT, accessibility::MAX_WINDOW_DEPTH};

pub(crate) const MAX_HOLD_MS: u32 = 5_000;

#[derive(Deserialize, Serialize)]
struct Target {
    monitor: Monitor,
    focus: u32,
}

#[derive(Deserialize, Serialize)]
pub(crate) enum Transition {
    Down {
        id: Uuid,
        key: HoldKey,
        max_hold_ms: u32,
    },
    Up {
        id: Uuid,
    },
}

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize)]
pub(crate) enum HoldKey {
    Base(i32),
    Modifier(Modifier),
}

impl HoldKey {
    pub(crate) fn parse(key: &str) -> Option<Self> {
        let modifier = match key {
            "ctrl" => Modifier::Ctrl,
            "alt" => Modifier::Alt,
            "shift" => Modifier::Shift,
            "super" => Modifier::Super,
            _ => return base_keysym(key).map(Self::Base),
        };
        Some(Self::Modifier(modifier))
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) enum Acknowledgement {
    Confirmed,
    Ended {
        message: String,
        cleanup_confirmed: bool,
        may_have_dispatched: bool,
    },
}

pub(crate) struct Worker {
    socket: UnixStream,
    child: Child,
}

impl Worker {
    pub(crate) async fn start(mut program: Command, monitor: Monitor, focus: u32) -> Result<Self> {
        let (socket, worker) = std::os::unix::net::UnixStream::pair()?;
        socket.set_nonblocking(true)?;
        let mut socket = UnixStream::from_std(socket)?;
        // The socket is the helper's only command channel and its lifetime follows
        // the panel, including forced termination. The worker must survive EOF.
        let child = program.stdin(Stdio::from(OwnedFd::from(worker))).spawn()?;
        write(&mut socket, &Target { monitor, focus }).await?;
        Ok(Self { socket, child })
    }

    pub(crate) async fn transition(&mut self, transition: Transition) -> Result<Acknowledgement> {
        write(&mut self.socket, &transition).await?;
        read(&mut self.socket).await
    }

    pub(crate) async fn finished(&mut self) {
        // The worker writes only in reply to commands and closes after cleanup
        // when it ends independently of the panel.
        let _ = self.socket.read_u8().await;
    }

    pub(crate) async fn stop(self) -> Result<()> {
        let Self { socket, mut child } = self;
        drop(socket);
        ensure!(
            child.wait().await?.success(),
            "X11 key cleanup could not be confirmed"
        );
        Ok(())
    }
}

pub(crate) async fn run_worker() -> Result<()> {
    let fd = std::io::stdin().as_fd().try_clone_to_owned()?;
    let socket = std::os::unix::net::UnixStream::from(fd);
    socket.set_nonblocking(true)?;
    let mut socket = UnixStream::from_std(socket)?;
    let target: Target = timeout(X11_TIMEOUT, read(&mut socket)).await??;
    let result = timeout(X11_TIMEOUT, Native::open(target)).await;
    let mut native = match result {
        Ok(Ok(native)) => native,
        other => {
            let message = match other {
                Ok(Err(error)) => error.to_string(),
                _ => "Timed out opening the X11 key hold connection".into(),
            };
            let _ = write(
                &mut socket,
                &Acknowledgement::Ended {
                    message,
                    cleanup_confirmed: true,
                    may_have_dispatched: false,
                },
            )
            .await;
            return Ok(());
        }
    };
    let result = native.run(&mut socket).await;
    let released = timeout(X11_TIMEOUT, native.release_all()).await;
    let cleanup_confirmed = matches!(released, Ok(Ok(())));
    if let Err((error, may_have_dispatched)) = result {
        let _ = write(
            &mut socket,
            &Acknowledgement::Ended {
                message: error.to_string(),
                cleanup_confirmed,
                may_have_dispatched,
            },
        )
        .await;
    }
    ensure!(cleanup_confirmed, "Could not confirm X11 key release");
    Ok(())
}

struct HeldKey {
    id: Uuid,
    code: u8,
    modifier: xproto::ModMask,
    deadline: tokio::time::Instant,
}

struct Native {
    control: Control,
    takeover: Takeover,
    focus: u32,
    keys: Vec<HeldKey>,
    hard_deadline: Option<tokio::time::Instant>,
    local: Activity,
    touches: BTreeSet<(u16, u32)>,
    started: Instant,
}

impl Native {
    async fn open(target: Target) -> Result<Self> {
        let control = Control::open(target.monitor.geometry, true).await?;
        control.bind_monitor(target.monitor)?;
        let takeover = Takeover::open(&control).await?;
        let start = Instant::now() - Duration::from_secs(1);
        let mut native = Self {
            control,
            takeover,
            focus: target.focus,
            keys: Vec::new(),
            hard_deadline: None,
            local: Activity::new(start),
            touches: BTreeSet::new(),
            started: start,
        };
        native.watch_target().await?;
        native.drain_events()?;
        Ok(native)
    }

    async fn watch_target(&self) -> Result<()> {
        let conn = &self.control.connection;
        let root = self.control.root;
        let masks = randr::NotifyMask::SCREEN_CHANGE
            | randr::NotifyMask::CRTC_CHANGE
            | randr::NotifyMask::OUTPUT_CHANGE
            | randr::NotifyMask::RESOURCE_CHANGE;
        conn.randr_select_input(root, masks).await?.check().await?;
        let mut window = self.focus;
        for _ in 0..MAX_WINDOW_DEPTH {
            let mut mask = xproto::EventMask::STRUCTURE_NOTIFY;
            if window == self.focus {
                mask |= xproto::EventMask::FOCUS_CHANGE;
            }
            conn.change_window_attributes(
                window,
                &xproto::ChangeWindowAttributesAux::new().event_mask(mask),
            )
            .await?
            .check()
            .await?;
            window = conn.query_tree(window).await?.reply().await?.parent;
            if window == root {
                return Ok(());
            }
        }
        anyhow::bail!("Could not monitor the focused X11 window")
    }

    fn event(&mut self, event: Event) -> Result<()> {
        ensure!(
            !matches!(
                event,
                Event::FocusOut(_)
                    | Event::DestroyNotify(_)
                    | Event::UnmapNotify(_)
                    | Event::ReparentNotify(_)
                    | Event::ConfigureNotify(_)
                    | Event::RandrNotify(_)
                    | Event::RandrScreenChangeNotify(_)
            ),
            "The focused X11 window or monitor configuration changed"
        );
        let now = Instant::now();
        let stop = self
            .takeover
            .apply(event, &mut self.local, &mut self.touches, now)?;
        ensure!(
            !stop && self.local.last_event() == self.started && self.touches.is_empty(),
            "Local input interrupted the key hold"
        );
        Ok(())
    }

    fn drain_events(&mut self) -> Result<()> {
        while let Some(event) = self.control.connection.poll_for_event()? {
            self.event(event)?;
        }
        Ok(())
    }

    async fn run(&mut self, socket: &mut UnixStream) -> Result<(), (anyhow::Error, bool)> {
        loop {
            let limit = self
                .keys
                .iter()
                .map(|key| key.deadline)
                .chain(self.hard_deadline)
                .min()
                .unwrap_or_else(|| tokio::time::Instant::now() + X11_TIMEOUT);
            let Some(transition) = self.next(socket, limit).await else {
                return Ok(());
            };
            let mut dispatched = false;
            let result = {
                let transition = async {
                    match transition {
                        Transition::Down {
                            id,
                            key,
                            max_hold_ms,
                        } => self.down(id, key, max_hold_ms, &mut dispatched).await,
                        Transition::Up { id } => self.up(id, &mut dispatched).await,
                    }
                };
                tokio::select! {
                    biased;
                    _ = socket.read_u8() => return Ok(()),
                    _ = sleep_until(limit) => return Ok(()),
                    result = timeout(X11_TIMEOUT, transition) => result,
                }
            };
            match result {
                Ok(Ok(())) => (),
                Ok(Err(error)) => return Err((error, dispatched)),
                Err(error) => return Err((error.into(), dispatched)),
            }
            // Keep the worker until the last release has been acknowledged. EOF
            // also makes a lost acknowledgement clean up any remaining keys.
            if write(socket, &Acknowledgement::Confirmed).await.is_err() || self.keys.is_empty() {
                return Ok(());
            }
        }
    }

    async fn next(
        &mut self,
        socket: &mut UnixStream,
        limit: tokio::time::Instant,
    ) -> Option<Transition> {
        // Partial reads must survive unrelated X11 input (including autorepeat).
        let command = read::<Transition>(socket);
        tokio::pin!(command);
        loop {
            tokio::select! {
                biased;
                _ = sleep_until(limit) => return None,
                event = self.control.connection.wait_for_event() => {
                    self.event(event.ok()?).ok()?;
                }
                command = &mut command => return command.ok(),
            }
        }
    }

    async fn down(
        &mut self,
        id: Uuid,
        key: HoldKey,
        max_hold_ms: u32,
        dispatched: &mut bool,
    ) -> Result<()> {
        let mut grab = self.control.grab().await?;
        self.control.check_screen().await?;
        ensure!(
            self.control.focused_window(None).await? == self.focus,
            "X11 keyboard focus changed"
        );
        let owned_modifiers = self
            .keys
            .iter()
            .fold(xproto::ModMask::default(), |mask, held| {
                mask | held.modifier
            });
        let map = self
            .control
            .input_keymap_with_held_modifiers(Some(owned_modifiers))
            .await?;
        let (code, modifier) = match key {
            HoldKey::Base(symbol) => {
                let code = map
                    .find_code(symbol as u32, xproto::ModMask::default())
                    .context("The active X11 layout needs a modifier for this base key")?;
                ensure!(
                    map.effective_symbol(code, map.mods)
                        .is_some_and(|symbol| symbol != 0),
                    "This key is unavailable with the current X11 modifiers"
                );
                (code, xproto::ModMask::default())
            }
            HoldKey::Modifier(modifier) => {
                let entry = map.modifier(modifier, map.mods)?;
                (entry.keycode, entry.mods)
            }
        };
        ensure!(
            !self.keys.iter().any(|held| held.code == code),
            "This native key is already held"
        );
        let pressed = self
            .control
            .connection
            .query_keymap()
            .await?
            .reply()
            .await?
            .keys;
        let mut expected = [0; 32];
        for held in &self.keys {
            expected[usize::from(held.code / 8)] |= 1 << (held.code % 8);
        }
        ensure!(
            pressed == expected,
            "Release all physical keys before beginning a key hold"
        );
        self.drain_events()?;
        let now = tokio::time::Instant::now();
        ensure!(
            (1..=MAX_HOLD_MS).contains(&max_hold_ms),
            "Invalid key hold duration"
        );
        ensure!(
            self.hard_deadline.is_none_or(|deadline| now < deadline)
                && self.keys.iter().all(|held| now < held.deadline),
            "The key hold expired"
        );
        self.hard_deadline
            .get_or_insert(now + Duration::from_millis(MAX_HOLD_MS.into()));
        let deadline = now + Duration::from_millis(max_hold_ms.into());
        self.keys.push(HeldKey {
            id,
            code,
            modifier,
            deadline,
        });
        *dispatched = true;
        tokio::time::timeout_at(deadline, async {
            self.control
                .fake(xproto::KEY_PRESS_EVENT, code, (0, 0))
                .await?;
            if u16::from(modifier) != 0 {
                self.control
                    .keymap_with_modifiers(owned_modifiers | modifier)
                    .await?;
            }
            grab.release().await
        })
        .await?
    }

    async fn up(&mut self, id: Uuid, dispatched: &mut bool) -> Result<()> {
        let index = self
            .keys
            .iter()
            .position(|key| key.id == id)
            .context("The key hold ended")?;
        *dispatched = true;
        self.control
            .fake(xproto::KEY_RELEASE_EVENT, self.keys[index].code, (0, 0))
            .await?;
        self.keys.remove(index);
        Ok(())
    }

    async fn release_all(&self) -> Result<()> {
        let events: Vec<_> = self
            .keys
            .iter()
            .rev()
            .map(|held| (xproto::KEY_RELEASE_EVENT, held.code))
            .collect();
        self.control.fake_batch(&events).await
    }
}

async fn read<T: DeserializeOwned>(socket: &mut UnixStream) -> Result<T> {
    let length = usize::from(socket.read_u16().await?);
    ensure!(length <= 4096, "X11 key hold message too large");
    let mut bytes = vec![0; length];
    socket.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn write(socket: &mut UnixStream, message: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(message)?;
    socket.write_u16(bytes.len().try_into()?).await?;
    socket.write_all(&bytes).await?;
    Ok(())
}
