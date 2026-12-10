#[cfg(feature = "desktop")]
mod control;
mod frame;
#[cfg(all(test, feature = "desktop"))]
mod startup_tests;

use std::{
    env,
    future::{Future, pending},
    os::fd::OwnedFd,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, bail};
use ashpd::desktop::{
    PersistMode, Session,
    screencast::{
        CursorMode, IsScreencastSession, Screencast, SelectSourcesOptions, SourceType, Stream,
    },
};
use ashpd::zbus::{
    Connection, MatchRule, MessageStream,
    fdo::{DBusProxy, NameOwnerChangedStream},
    message::Type as MessageType,
};
use futures_util::StreamExt;
use serde::Serialize;
use tokio::sync::{Mutex, Semaphore};
use tokio::time::timeout;
use uuid::Uuid;

// A cancelled caller can leave its blocking PipeWire worker finishing a frame.
// The permit stays with that worker, including across sharing sessions.
static PIPEWIRE_WORKER: Semaphore = Semaphore::const_new(1);

async fn capture_worker<T: Send + 'static>(
    remote: impl Future<Output = Result<OwnedFd>>,
    capture: impl FnOnce(OwnedFd) -> Result<T> + Send + 'static,
) -> Result<T> {
    let permit = PIPEWIRE_WORKER
        .try_acquire()
        .context("Another PipeWire capture is in progress")?;
    let remote = remote.await?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        capture(remote)
    })
    .await
    .context("The PipeWire capture worker stopped unexpectedly")?
}

struct PortalOwner {
    owners: Mutex<NameOwnerChangedStream>,
    sessions: Mutex<MessageStream>,
    invalidated: tokio::sync::Notify,
}

impl PortalOwner {
    async fn connect() -> Result<(Connection, Self)> {
        let bus = Connection::session().await?;
        let changes = DBusProxy::new(&bus)
            .await?
            .receive_name_owner_changed_with_args(&[(0, "org.freedesktop.portal.Desktop")])
            .await?;
        // This private connection creates exactly one portal session. Register
        // before CreateSession so even a closure before its reply is retained.
        let sender = bus
            .unique_name()
            .context("Missing private D-Bus name")?
            .trim_start_matches(':')
            .replace('.', "_");
        let rule = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender("org.freedesktop.portal.Desktop")?
            .interface("org.freedesktop.portal.Session")?
            .member("Closed")?
            .path_namespace(format!("/org/freedesktop/portal/desktop/session/{sender}"))?
            .build();
        let closed = MessageStream::for_match_rule(rule, &bus, None).await?;
        Ok((
            bus,
            Self {
                owners: Mutex::new(changes),
                sessions: Mutex::new(closed),
                invalidated: tokio::sync::Notify::new(),
            },
        ))
    }

    async fn lost(&self) {
        let mut changes = self.owners.lock().await;
        while let Some(change) = changes.next().await {
            // Initial D-Bus activation is expected. Loss or replacement of an
            // existing owner invalidates the session handles it issued.
            if !change.args().is_ok_and(|args| args.old_owner().is_none()) {
                return;
            }
        }
    }

    async fn session_closed(&self) {
        // A closed transport also makes the grant unusable.
        tokio::select! {
            _ = self.invalidated.notified() => (),
            _ = async { self.sessions.lock().await.next().await } => (),
        }
        self.invalidated.notify_one();
    }

    async fn while_owned<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            biased;
            _ = self.lost() => bail!("The desktop portal stopped or restarted"),
            _ = self.session_closed() => bail!("Sharing ended at the desktop portal"),
            result = work => result,
        }
    }
}

const PORTAL_TIMEOUT: Duration = Duration::from_secs(120);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Serialize)]
pub(crate) struct CaptureInfo {
    pub(crate) frame_id: String,
    pub(crate) captured_at_unix_ms: u128,
    #[serde(skip)]
    pub(crate) captured_at: Instant,
    source: &'static str,
    portal_stream_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pipewire_node_id: Option<u32>,
    pub(crate) logical_size: Option<(i32, i32)>,
    pub(crate) pixel_size: (u32, u32),
    #[cfg(feature = "desktop")]
    #[serde(skip)]
    pub(crate) focus: Option<u32>,
}

#[cfg(feature = "desktop")]
impl CaptureInfo {
    pub(crate) fn x11_frame(
        size: (u32, u32),
        captured_at: Instant,
        captured_at_unix_ms: u128,
        logical_size: Option<(i32, i32)>,
        focus: Option<u32>,
    ) -> Self {
        Self {
            frame_id: Uuid::new_v4().to_string(),
            captured_at,
            captured_at_unix_ms,
            source: "x11",
            portal_stream_id: None,
            pipewire_node_id: None,
            logical_size,
            pixel_size: size,
            focus,
        }
    }
}

#[cfg(all(test, feature = "desktop"))]
impl CaptureInfo {
    pub(crate) fn test_frame(id: &str, size: (u32, u32)) -> Self {
        Self {
            frame_id: id.into(),
            captured_at_unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
            captured_at: Instant::now(),
            source: "monitor",
            portal_stream_id: None,
            pipewire_node_id: Some(1),
            logical_size: Some((size.0 as i32, size.1 as i32)),
            pixel_size: size,
            focus: None,
        }
    }
}

pub(crate) async fn capture() -> Result<(CaptureInfo, Vec<u8>)> {
    let sharing = Sharing::start().await?;
    let result = sharing.owner.while_owned(sharing.frame()).await;
    let closed = sharing.close().await;
    let frame = result?;
    closed?;
    Ok(frame)
}

#[cfg(feature = "desktop")]
pub(crate) struct FrameGeometry {
    pub(crate) pixels: (u32, u32),
    pub(crate) cursor: Option<(u32, u32)>,
}

pub(crate) struct Sharing {
    portal: Screencast,
    owner: PortalOwner,
    grant: Grant,
    monitor: Monitor,
}

enum Grant {
    View(Session<Screencast>),
    #[cfg(feature = "desktop")]
    Control(control::Control),
}

impl Sharing {
    pub(crate) async fn start() -> Result<Self> {
        Self::start_until(pending()).await
    }

    pub(crate) async fn start_until(stop: impl Future<Output = ()>) -> Result<Self> {
        ensure_wayland()?;

        tokio::pin!(stop);
        let (portal, owner, session) = tokio::select! {
            biased;
            _ = &mut stop => bail!("Screen sharing stopped"),
            result = async {
                let (portal, owner) = timeout(PORTAL_TIMEOUT, async {
                    // A private bus name lets the portal clean up a creation
                    // that finishes after the local request is cancelled.
                    let (bus, owner) = PortalOwner::connect().await?;
                    Ok::<_, anyhow::Error>((Screencast::with_connection(bus).await?, owner))
                })
                .await
                .context("Timed out contacting the ScreenCast portal")?
                .context("Could not connect to the ScreenCast portal")?;
                let session = owner.while_owned(async {
                    timeout(PORTAL_TIMEOUT, portal.create_session(Default::default()))
                        .await
                        .context("Timed out creating a ScreenCast session")?
                        .context("Could not create a ScreenCast session")
                }).await?;
                Ok::<_, anyhow::Error>((portal, owner, session))
            } => result?,
        };
        let selection = tokio::select! {
            biased;
            _ = stop => Err(anyhow::anyhow!("Screen sharing stopped")),
            _ = owner.lost() => Err(anyhow::anyhow!("The desktop portal stopped or restarted")),
            _ = owner.session_closed() => Err(anyhow::anyhow!("Sharing ended at the desktop portal")),
            result = timeout(PORTAL_TIMEOUT, select_monitor(&portal, &session)) => {
                result.context("Timed out waiting for monitor selection").and_then(|result| result)
            }
        };
        let monitor = match selection {
            Ok(monitor) => monitor,
            Err(error) => {
                let _ = timeout(CLOSE_TIMEOUT, session.close()).await;
                return Err(error);
            }
        };
        Ok(Self {
            portal,
            owner,
            grant: Grant::View(session),
            monitor,
        })
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn monitor_position(&self) -> Option<(i32, i32)> {
        self.monitor.position
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn monitor_size(&self) -> Option<(i32, i32)> {
        self.monitor.logical_size
    }

    pub(crate) async fn close(&self) -> Result<()> {
        timeout(CLOSE_TIMEOUT, async {
            match &self.grant {
                Grant::View(session) => session.close().await,
                #[cfg(feature = "desktop")]
                Grant::Control(control) => {
                    control.cursor.stop();
                    control.session.close().await
                }
            }
        })
        .await
        .context("Timed out closing the ScreenCast session")?
        .context("Could not close the ScreenCast session")
    }

    #[cfg(feature = "desktop")]
    pub(crate) async fn closed(&self) -> Result<()> {
        self.owner.while_owned(pending()).await
    }

    pub(crate) async fn frame(&self) -> Result<(CaptureInfo, Vec<u8>)> {
        let node_id = self.monitor.node_id;
        let (pixel_size, png, captured_at, captured_at_unix_ms) =
            capture_worker(self.remote(), move |remote| {
                let pixels = frame::capture(remote, node_id)?;
                let captured_at = Instant::now();
                let captured_at_unix_ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
                Ok::<_, anyhow::Error>((
                    pixels.size(),
                    pixels.encode_png()?,
                    captured_at,
                    captured_at_unix_ms,
                ))
            })
            .await?;
        let info = CaptureInfo {
            frame_id: Uuid::new_v4().to_string(),
            captured_at,
            captured_at_unix_ms,
            source: "monitor",
            portal_stream_id: self.monitor.portal_stream_id.clone(),
            pipewire_node_id: Some(node_id),
            logical_size: self.monitor.logical_size,
            pixel_size,
            #[cfg(feature = "desktop")]
            focus: None,
        };
        Ok((info, png))
    }

    #[cfg(feature = "desktop")]
    pub(crate) async fn frame_geometry(&self, include_cursor: bool) -> Result<FrameGeometry> {
        let Grant::Control(control) = &self.grant else {
            bail!("A control grant is required to observe pointer geometry");
        };
        let mut geometry = control.cursor.geometry(include_cursor).await?;
        if !control.can_plan_trajectory(geometry.pixels, self.monitor.logical_size) {
            geometry.cursor = None;
        }
        Ok(geometry)
    }

    async fn remote(&self) -> Result<std::os::fd::OwnedFd> {
        timeout(CLOSE_TIMEOUT, async {
            match &self.grant {
                Grant::View(session) => {
                    self.portal
                        .open_pipe_wire_remote(session, Default::default())
                        .await
                }
                #[cfg(feature = "desktop")]
                Grant::Control(control) => {
                    self.portal
                        .open_pipe_wire_remote(&control.session, Default::default())
                        .await
                }
            }
        })
        .await
        .context("Timed out opening the portal's PipeWire connection")?
        .inspect_err(|error| {
            if session_unavailable(error) {
                self.owner.invalidated.notify_one();
            }
        })
        .context("Could not open the portal's PipeWire connection")
    }
}

// OpenPipeWireRemote has only the session handle and empty options. A missing
// handle or withdrawn permission is definitive; timeouts and frame errors are not.
fn session_unavailable(error: &ashpd::Error) -> bool {
    match error {
        ashpd::Error::Portal(
            ashpd::PortalError::NotAllowed(_) | ashpd::PortalError::NotFound(_),
        ) => true,
        ashpd::Error::Zbus(ashpd::zbus::Error::MethodError(name, _, _)) => matches!(
            name.as_str(),
            "org.freedesktop.portal.Error.NotFound"
                | "org.freedesktop.portal.Error.NotAllowed"
                | "org.freedesktop.DBus.Error.UnknownObject"
                | "org.freedesktop.DBus.Error.AccessDenied"
        ),
        ashpd::Error::Zbus(ashpd::zbus::Error::FDO(error)) => matches!(
            error.as_ref(),
            ashpd::zbus::fdo::Error::UnknownObject(_) | ashpd::zbus::fdo::Error::AccessDenied(_)
        ),
        _ => false,
    }
}

fn ensure_wayland() -> Result<()> {
    if env::var_os("WAYLAND_DISPLAY").is_none()
        && env::var("XDG_SESSION_TYPE").as_deref() != Ok("wayland")
    {
        bail!("Launch the application from a graphical Wayland session.");
    }
    Ok(())
}

struct Monitor {
    node_id: u32,
    portal_stream_id: Option<String>,
    logical_size: Option<(i32, i32)>,
    #[cfg(feature = "desktop")]
    position: Option<(i32, i32)>,
}

async fn select_monitor(portal: &Screencast, session: &Session<Screencast>) -> Result<Monitor> {
    request_monitor(portal, session, true, CursorMode::Hidden).await?;
    let streams = portal
        .start(session, None, Default::default())
        .await
        .context("Could not start monitor selection")?
        .response()
        .context("Screen sharing was cancelled or refused")?;
    selected_monitor(streams.streams())
}

async fn request_monitor(
    portal: &Screencast,
    session: &Session<impl IsScreencastSession>,
    persist_option: bool,
    cursor_mode: CursorMode,
) -> Result<()> {
    let mut options = SelectSourcesOptions::default()
        .set_sources(Some(SourceType::Monitor.into()))
        .set_multiple(false)
        .set_cursor_mode(cursor_mode);
    if persist_option {
        options = options.set_persist_mode(PersistMode::DoNot);
    }
    portal
        .select_sources(session, options)
        .await
        .context("Could not request monitor capture")?
        .response()
        .context("The portal rejected the monitor capture request")
}

fn selected_monitor(streams: &[Stream]) -> Result<Monitor> {
    let [stream] = streams else {
        bail!("The ScreenCast portal did not grant exactly one monitor stream.");
    };
    if stream
        .source_type()
        .is_some_and(|kind| kind != SourceType::Monitor)
    {
        bail!("The ScreenCast portal returned a source other than a monitor.");
    }
    Ok(Monitor {
        node_id: stream.pipe_wire_node_id(),
        portal_stream_id: stream.id().map(str::to_owned),
        logical_size: stream.size(),
        #[cfg(feature = "desktop")]
        position: stream.position(),
    })
}
