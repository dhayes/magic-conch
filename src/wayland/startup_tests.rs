use std::{collections::HashMap, future::pending, time::Duration};

use anyhow::{Result, ensure};
use ashpd::zbus::{
    self,
    fdo::DBusProxy,
    message::Header,
    names::{BusName, OwnedBusName},
    zvariant::OwnedValue,
};
use tokio::{
    sync::{mpsc, oneshot},
    time::{sleep, timeout},
};

use super::{PIPEWIRE_WORKER, PortalOwner, Sharing, capture_worker};

#[derive(Clone)]
struct SlowScreenCast(mpsc::UnboundedSender<OwnedBusName>);

#[derive(Clone)]
struct SlowRemoteDesktop(mpsc::UnboundedSender<OwnedBusName>);

async fn hold_create(calls: &mpsc::UnboundedSender<OwnedBusName>, header: Header<'_>) {
    let caller = header
        .sender()
        .expect("portal caller has a unique bus name");
    calls
        .send(OwnedBusName::from(BusName::Unique(caller.to_owned())))
        .unwrap();
    pending::<()>().await;
}

#[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
impl SlowScreenCast {
    #[zbus(property)]
    fn version(&self) -> u32 {
        5
    }

    async fn create_session(
        &self,
        _options: HashMap<String, OwnedValue>,
        #[zbus(header)] header: Header<'_>,
    ) {
        hold_create(&self.0, header).await;
    }
}

#[zbus::interface(name = "org.freedesktop.portal.RemoteDesktop")]
impl SlowRemoteDesktop {
    #[zbus(property)]
    fn version(&self) -> u32 {
        2
    }

    async fn create_session(
        &self,
        _options: HashMap<String, OwnedValue>,
        #[zbus(header)] header: Header<'_>,
    ) {
        hold_create(&self.0, header).await;
    }
}

async fn private_portal_test() -> Result<tokio::sync::MutexGuard<'static, ()>> {
    static PORTAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    ensure!(
        std::env::var_os("DESKTOP_MCP_TEST_PORTAL_BUS").is_some()
            && std::env::var_os("DESKTOP_MCP_TEST_PORTAL_BUS")
                == std::env::var_os("DBUS_SESSION_BUS_ADDRESS"),
        "Run this test on a private D-Bus session"
    );
    Ok(PORTAL.lock().await)
}

struct BackendSession(bool);

#[zbus::interface(name = "org.freedesktop.impl.portal.Session")]
impl BackendSession {
    #[zbus(property, name = "version")]
    async fn version(&self) -> u32 {
        if self.0 { pending().await } else { 1 }
    }
}

#[tokio::test]
#[ignore = "requires a private D-Bus session"]
async fn wayland_scaled_coordinates_identify_only_the_backend_owning_this_session() -> Result<()> {
    use super::control::Coordinates;
    let _exclusive = private_portal_test().await?;
    let client = zbus::Connection::session().await?;
    let session: zbus::zvariant::OwnedObjectPath = "/test/gnome/grant".try_into()?;
    let delayed: zbus::zvariant::OwnedObjectPath = "/test/gnome/delayed".try_into()?;
    let other: zbus::zvariant::OwnedObjectPath = "/test/kde/grant".try_into()?;
    let conflict: zbus::zvariant::OwnedObjectPath = "/test/conflict/grant".try_into()?;
    assert_eq!(
        Coordinates::for_session(&client, &session).await,
        Coordinates::Unverified
    );
    let _backend = zbus::connection::Builder::session()?
        .serve_at(session.as_str(), BackendSession(false))?
        .serve_at(delayed.as_str(), BackendSession(true))?
        .serve_at(conflict.as_str(), BackendSession(false))?
        .name("org.freedesktop.impl.portal.desktop.gnome")?
        .build()
        .await?;
    let _kde = zbus::connection::Builder::session()?
        .serve_at(other.as_str(), BackendSession(false))?
        .serve_at(conflict.as_str(), BackendSession(false))?
        .name("org.freedesktop.impl.portal.desktop.kde")?
        .build()
        .await?;
    assert_eq!(
        Coordinates::for_session(&client, &session).await,
        Coordinates::MutterStreamPixels
    );
    assert_eq!(
        Coordinates::for_session(&client, &other).await,
        Coordinates::Logical
    );
    assert_eq!(
        Coordinates::for_session(&client, &delayed).await,
        Coordinates::Unverified
    );
    assert_eq!(
        Coordinates::for_session(&client, &conflict).await,
        Coordinates::Unverified
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires a private D-Bus session"]
async fn wayland_portal_owner_loss_before_or_during_watch_ends_grant() -> Result<()> {
    let _exclusive = private_portal_test().await?;
    const NAME: &str = "org.freedesktop.portal.Desktop";
    for replace_before_watch in [false, true] {
        // Subscribe before activation, as on a desktop with an idle portal.
        let (_client, owner) = PortalOwner::connect().await?;
        let service = zbus::Connection::session().await?;
        service.request_name(NAME).await?;
        owner.while_owned(async { Ok(()) }).await?;
        let replacement = zbus::Connection::session().await?;
        let restart = async {
            service.release_name(NAME).await?;
            replacement.request_name(NAME).await?;
            Ok::<(), anyhow::Error>(())
        };
        let ended = owner.while_owned(pending::<Result<()>>());
        let result = if replace_before_watch {
            restart.await?;
            timeout(Duration::from_secs(2), ended).await?
        } else {
            let (ended, restarted) = timeout(Duration::from_secs(2), async {
                tokio::join!(biased; ended, restart)
            })
            .await?;
            restarted?;
            ended
        };
        assert!(result.unwrap_err().to_string().contains("portal stopped"));
        replacement.release_name(NAME).await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires a private D-Bus session"]
async fn buffered_session_close_invalidates_grant_with_unchanged_portal_owner() -> Result<()> {
    let _exclusive = private_portal_test().await?;
    let service = zbus::Connection::session().await?;
    service
        .request_name("org.freedesktop.portal.Desktop")
        .await?;
    let (client, owner) = PortalOwner::connect().await?;
    let sender = client
        .unique_name()
        .unwrap()
        .trim_start_matches(':')
        .replace('.', "_");
    let emit = |path: String| async {
        service
            .emit_signal(
                None::<&str>,
                path,
                "org.freedesktop.portal.Session",
                "Closed",
                &(HashMap::<String, OwnedValue>::new(),),
            )
            .await
    };
    emit("/org/freedesktop/portal/desktop/session/other/s".to_owned()).await?;
    owner.while_owned(async { Ok(()) }).await?;
    // Registering after Start would lose this one-shot signal.
    emit(format!(
        "/org/freedesktop/portal/desktop/session/{sender}/s"
    ))
    .await?;
    DBusProxy::new(&service).await?.get_id().await?;
    let error = timeout(
        Duration::from_secs(2),
        owner.while_owned(pending::<Result<()>>()),
    )
    .await?
    .unwrap_err();
    assert!(error.to_string().contains("ended at the desktop portal"));
    service
        .release_name("org.freedesktop.portal.Desktop")
        .await?;
    Ok(())
}

#[tokio::test]
async fn cancelled_wayland_capture_holds_worker_slot_until_it_exits() -> Result<()> {
    let remote = || std::future::ready(Ok(std::fs::File::open("/dev/null").unwrap().into()));
    let (started, running) = oneshot::channel();
    let (release, finish) = std::sync::mpsc::channel();
    let request = tokio::spawn(capture_worker(remote(), move |_| {
        started.send(()).unwrap();
        finish.recv_timeout(Duration::from_secs(3))?;
        Ok(())
    }));
    running.await?;
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    let blocked = capture_worker(remote(), |_| Ok(())).await.unwrap_err();
    assert!(blocked.to_string().contains("capture is in progress"));

    release.send(())?;
    drop(timeout(Duration::from_secs(2), PIPEWIRE_WORKER.acquire()).await??);
    capture_worker(remote(), |_| Ok(())).await
}

#[tokio::test]
#[ignore = "requires a private D-Bus session and XDG_SESSION_TYPE=wayland"]
async fn cancel_wayland_startup_with_unresponsive_portal() -> Result<()> {
    let _exclusive = private_portal_test().await?;
    let (calls, mut received) = mpsc::unbounded_channel();
    let bus = zbus::connection::Builder::session()?
        .name("org.freedesktop.portal.Desktop")?
        .serve_at(
            "/org/freedesktop/portal/desktop",
            SlowScreenCast(calls.clone()),
        )?
        .serve_at("/org/freedesktop/portal/desktop", SlowRemoteDesktop(calls))?
        .build()
        .await?;
    let daemon = DBusProxy::new(&bus).await?;

    for control in [false, true] {
        let (stop, stopped) = oneshot::channel();
        let cancelled = async {
            let _ = stopped.await;
        };
        let start = async {
            if control {
                Sharing::start_control_until(cancelled, true).await
            } else {
                Sharing::start_until(cancelled).await
            }
        };
        let interrupt = async {
            let caller = received
                .recv()
                .await
                .expect("CreateSession reached the portal");
            stop.send(()).unwrap();
            while daemon.name_has_owner(caller.as_ref()).await.unwrap() {
                sleep(Duration::from_millis(10)).await;
            }
        };
        let (result, ()) = timeout(Duration::from_secs(3), async {
            tokio::join!(start, interrupt)
        })
        .await?;
        assert!(matches!(result, Err(error) if error.to_string().ends_with("stopped")));
    }
    bus.release_name("org.freedesktop.portal.Desktop").await?;
    Ok(())
}
