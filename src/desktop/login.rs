// Subscribe before admitting a sharing session so a lock during setup also wins.
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use futures_util::StreamExt;
use tokio::sync::{Notify, oneshot};
use tokio::time::timeout;
use zbus::{
    Connection, Proxy,
    zvariant::{OwnedObjectPath, OwnedValue},
};

pub(super) async fn monitor(ready: oneshot::Sender<()>) -> Result<()> {
    monitor_login(ready, None).await
}

async fn monitor_login(ready: oneshot::Sender<()>, x11_display: Option<u32>) -> Result<()> {
    let bus = Connection::system().await?;
    monitor_login_on(&bus, ready, x11_display).await
}

async fn monitor_login_on(
    bus: &Connection,
    ready: oneshot::Sender<()>,
    x11_display: Option<u32>,
) -> Result<()> {
    const SERVICE: &str = "org.freedesktop.login1";
    let daemon = zbus::fdo::DBusProxy::new(bus).await?;
    let mut owners = daemon
        .receive_name_owner_changed_with_args(&[(0, SERVICE)])
        .await?;
    let lost = async {
        while let Some(message) = owners.next().await {
            if message.args()?.old_owner().is_some() {
                anyhow::bail!("Login monitor service stopped or restarted");
            }
        }
        anyhow::bail!("Login monitor owner subscription disconnected");
    };
    tokio::select! {
        biased;
        result = lost => result,
        result = monitor_login_session(bus, SERVICE, ready, x11_display) => result,
    }
}

async fn monitor_login_session(
    bus: &Connection,
    service: &str,
    ready: oneshot::Sender<()>,
    x11_display: Option<u32>,
) -> Result<()> {
    let manager = Proxy::new(
        bus,
        service,
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await?;
    let mut sleep = manager.receive_signal("PrepareForSleep").await?;
    let path: OwnedObjectPath = if let Some(display) = x11_display {
        active_x11_session(bus, &manager, display).await?
    } else {
        match std::env::var("XDG_SESSION_ID") {
            Ok(id) if !id.is_empty() => manager.call("GetSession", &(id,)).await?,
            _ => {
                manager
                    .call("GetSessionByPID", &(std::process::id(),))
                    .await?
            }
        }
    };
    let session = Proxy::new(
        bus,
        service,
        path.as_str(),
        "org.freedesktop.login1.Session",
    )
    .await?;
    let props = Proxy::new(
        bus,
        service,
        path.as_str(),
        "org.freedesktop.DBus.Properties",
    )
    .await?;
    let mut lock = session.receive_signal("Lock").await?;
    let mut changes = props.receive_signal("PropertiesChanged").await?;
    let mut removed = manager.receive_signal("SessionRemoved").await?;
    let recheck = Notify::new();
    let signals = async {
        loop {
            // Let the health deadline run even if a busy bus always has another signal ready.
            tokio::task::consume_budget().await;
            tokio::select! {
                _ = lock.next() => anyhow::bail!("Login session locked or monitor disconnected"),
                _ = sleep.next() => anyhow::bail!("System sleep state changed"),
                message = removed.next() => {
                    let message = message.context("Login monitor disconnected")?;
                    let (_, ended): (String, OwnedObjectPath) = message.body().deserialize()?;
                    ensure!(ended != path, "Login session ended");
                }
                message = changes.next() => {
                    let message = message.context("Login monitor disconnected")?;
                    let (interface, changed, invalidated): (String, std::collections::HashMap<String, OwnedValue>, Vec<String>) = message.body().deserialize()?;
                    if interface != "org.freedesktop.login1.Session" { continue; }
                    ensure!(!invalidated.iter().any(|name| name == "Active" || name == "LockedHint"), "Login session eligibility changed without a verified value");
                    if let Some(v) = changed.get("LockedHint") { ensure!(!bool::try_from(v)?, "Login session locked"); }
                    if let Some(v) = changed.get("Active") { ensure!(bool::try_from(v)?, "Login session became inactive"); }
                    if changed.contains_key("Active") || changed.contains_key("LockedHint") {
                        recheck.notify_one();
                    }
                }
            }
        }
    };
    let health = async {
        let mut ready = Some(ready);
        loop {
            timeout(Duration::from_secs(2), async {
                ensure!(
                    property(&props, "Active").await? && !property(&props, "LockedHint").await?,
                    "Login session is inactive or locked"
                );
                ensure!(
                    !manager.get_property::<bool>("PreparingForSleep").await?,
                    "System is preparing for sleep"
                );
                Ok::<(), anyhow::Error>(())
            })
            .await
            .context("Timed out verifying login session eligibility")??;
            if let Some(ready) = ready.take() {
                let _ = ready.send(());
            }
            recheck.notified().await;
        }
    };
    // A slow property reply must never hold up a lock, removal or sleep signal.
    tokio::select! {
        biased;
        result = signals => result,
        result = health => result,
    }
}

fn local_x11_display(name: &str) -> Option<u32> {
    let display = name
        .strip_prefix(':')
        .or_else(|| name.strip_prefix("unix/:"))
        .or_else(|| name.strip_prefix("unix:"))?;
    let (number, screen) = display.split_once('.').unwrap_or((display, "0"));
    screen.parse::<u32>().ok()?;
    number.parse().ok()
}

async fn active_x11_session(
    bus: &Connection,
    manager: &Proxy<'_>,
    display: u32,
) -> Result<OwnedObjectPath> {
    type SessionEntry = (String, u32, String, String, OwnedObjectPath);
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let sessions: Vec<SessionEntry> = manager.call("ListSessions", &()).await?;
    let mut matching = None;
    for (_, user, _, _, path) in sessions {
        if user != uid {
            continue;
        }
        let session = Proxy::new(
            bus,
            "org.freedesktop.login1",
            path.as_str(),
            "org.freedesktop.login1.Session",
        )
        .await?;
        if session.get_property::<bool>("Active").await?
            && session.get_property::<String>("Type").await? == "x11"
            && !session.get_property::<bool>("Remote").await?
            && local_x11_display(&session.get_property::<String>("Display").await?) == Some(display)
        {
            ensure!(
                matching.is_none(),
                "More than one active login matches the X11 display"
            );
            matching = Some(path);
        }
    }
    matching.context("No active local login matches the X11 display")
}

async fn property(proxy: &Proxy<'_>, name: &str) -> Result<bool> {
    let value: OwnedValue = proxy
        .call("Get", &("org.freedesktop.login1.Session", name))
        .await?;
    Ok(bool::try_from(value)?)
}

pub(super) async fn monitor_x11(ready: oneshot::Sender<()>) -> Result<()> {
    let display = std::env::var("DISPLAY")
        .ok()
        .as_deref()
        .and_then(local_x11_display)
        .context("X11 sharing requires a local graphical display")?;
    if !super::is_cinnamon() {
        return monitor_login(ready, Some(display)).await;
    }

    let (login_tx, login_rx) = oneshot::channel();
    let (screensaver_tx, screensaver_rx) = oneshot::channel();
    let login = monitor_login(login_tx, Some(display));
    let screensaver = monitor_cinnamon(screensaver_tx);
    tokio::pin!(login, screensaver);
    let ready_both = async {
        login_rx
            .await
            .context("Login monitor stopped during startup")?;
        screensaver_rx
            .await
            .context("Cinnamon screen lock monitor stopped during startup")?;
        Ok::<(), anyhow::Error>(())
    };
    tokio::select! {
        biased;
        result = &mut login => return result,
        result = &mut screensaver => return result,
        result = ready_both => result?,
    }
    let _ = ready.send(());
    tokio::select! {
        result = &mut login => result,
        result = &mut screensaver => result,
    }
}

async fn monitor_cinnamon(ready: oneshot::Sender<()>) -> Result<()> {
    const SERVICE: &str = "org.cinnamon.ScreenSaver";
    let bus = Connection::session().await?;
    let screensaver = Proxy::new(&bus, SERVICE, "/org/cinnamon/ScreenSaver", SERVICE).await?;
    let bus_daemon = Proxy::new(
        &bus,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .await?;
    let mut active = screensaver.receive_signal("ActiveChanged").await?;
    let mut owners = bus_daemon.receive_signal("NameOwnerChanged").await?;
    let check = || async {
        let active: bool =
            tokio::time::timeout(Duration::from_secs(4), screensaver.call("GetActive", &()))
                .await
                .context("Cinnamon screen lock monitor timed out")??;
        ensure!(!active, "Cinnamon activated its screen lock");
        Ok::<(), anyhow::Error>(())
    };
    let health = async {
        check().await?;
        let _ = ready.send(());
        loop {
            // GetActive keeps Cinnamon's idle-exiting screensaver service running.
            tokio::time::sleep(Duration::from_secs(10)).await;
            check().await?;
        }
    };
    tokio::pin!(health);
    loop {
        tokio::select! {
            message = active.next() => {
                let message = message.context("Cinnamon screen lock monitor disconnected")?;
                ensure!(
                    !message.body().deserialize::<bool>()?,
                    "Cinnamon activated its screen lock"
                );
            }
            message = owners.next() => {
                let message = message.context("Cinnamon screen lock owner monitor disconnected")?;
                let (name, old, _): (String, String, String) = message.body().deserialize()?;
                ensure!(
                    name != SERVICE || old.is_empty(),
                    "Cinnamon screen lock service stopped or restarted"
                );
            }
            result = &mut health => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::HashMap,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };
    use tokio::sync::{Semaphore, mpsc};

    const SESSION: &str = "/org/freedesktop/login1/session/test";
    const IFACE: &str = "org.freedesktop.login1.Session";

    struct Manager;

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl Manager {
        fn get_session(&self, _id: &str) -> OwnedObjectPath {
            SESSION.try_into().unwrap()
        }

        #[zbus(name = "GetSessionByPID")]
        fn get_session_by_pid(&self, _pid: u32) -> OwnedObjectPath {
            SESSION.try_into().unwrap()
        }

        #[zbus(property)]
        fn preparing_for_sleep(&self) -> bool {
            false
        }
    }

    struct HeldSession {
        hold: Arc<AtomicBool>,
        entered: mpsc::UnboundedSender<()>,
        release: Arc<Semaphore>,
    }

    #[zbus::interface(name = "org.freedesktop.login1.Session")]
    impl HeldSession {
        #[zbus(property)]
        async fn active(&self) -> bool {
            if self.hold.load(Ordering::SeqCst) {
                let _ = self.entered.send(());
                self.release.acquire().await.unwrap().forget();
            }
            true
        }

        #[zbus(property)]
        fn locked_hint(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    #[ignore = "requires a private D-Bus session"]
    async fn stalled_login_property_cannot_mask_revocation() -> Result<()> {
        ensure!(
            std::env::var_os("DESKTOP_MCP_TEST_PORTAL_BUS").is_some()
                && std::env::var_os("DESKTOP_MCP_TEST_PORTAL_BUS")
                    == std::env::var_os("DBUS_SESSION_BUS_ADDRESS"),
            "Run on a private D-Bus session"
        );
        let manager = "/org/freedesktop/login1";
        let manager_iface = "org.freedesktop.login1.Manager";
        let hold = Arc::new(AtomicBool::new(false));
        let release = Arc::new(Semaphore::new(0));
        let (entered, mut probes) = mpsc::unbounded_channel();
        let service = zbus::connection::Builder::session()?
            .name("org.freedesktop.login1")?
            .serve_at(manager, Manager)?
            .serve_at(
                SESSION,
                HeldSession {
                    hold: hold.clone(),
                    entered,
                    release: release.clone(),
                },
            )?
            .build()
            .await?;
        let emit_changed = |name: &'static str, value: bool| {
            let service = &service;
            async move {
                service
                    .emit_signal(
                        None::<&str>,
                        SESSION,
                        "org.freedesktop.DBus.Properties",
                        "PropertiesChanged",
                        &(
                            IFACE,
                            HashMap::from([(name, OwnedValue::from(value))]),
                            Vec::<String>::new(),
                        ),
                    )
                    .await
            }
        };
        for (signal, reason) in [
            ("Lock", "locked"),
            ("PrepareForSleep", "sleep state changed"),
            ("SessionRemoved", "session ended"),
            ("LockedHint", "session locked"),
            ("", "Timed out verifying"),
        ] {
            let client = Connection::session().await?;
            let (ready, admitted) = oneshot::channel();
            let monitor = tokio::spawn(async move { monitor_login_on(&client, ready, None).await });
            timeout(Duration::from_secs(5), admitted).await??;
            hold.store(true, Ordering::SeqCst);
            emit_changed("IdleHint", true).await?;
            assert!(
                timeout(Duration::from_millis(100), probes.recv())
                    .await
                    .is_err()
            );
            emit_changed("Active", true).await?;
            timeout(Duration::from_secs(2), probes.recv())
                .await?
                .context("missing property probe")?;
            match signal {
                "Lock" => {
                    service
                        .emit_signal(None::<&str>, SESSION, IFACE, "Lock", &())
                        .await?
                }
                "PrepareForSleep" => {
                    service
                        .emit_signal(None::<&str>, manager, manager_iface, signal, &(true,))
                        .await?
                }
                "SessionRemoved" => {
                    service
                        .emit_signal(
                            None::<&str>,
                            manager,
                            manager_iface,
                            signal,
                            &("test", OwnedObjectPath::try_from(SESSION)?),
                        )
                        .await?
                }
                "LockedHint" => emit_changed("LockedHint", true).await?,
                _ => (),
            }
            let error = timeout(Duration::from_secs(4), monitor)
                .await??
                .unwrap_err();
            assert!(error.to_string().contains(reason), "{error}");
            hold.store(false, Ordering::SeqCst);
            release.add_permits(1);
        }
        Ok(())
    }

    #[test]
    fn matches_local_display_numbers_independently_of_screen_suffix() {
        assert_eq!(local_x11_display(":0"), Some(0));
        assert_eq!(local_x11_display("unix/:0.1"), Some(0));
        assert_eq!(local_x11_display(":10"), Some(10));
        assert_eq!(local_x11_display("localhost:10.0"), None);
        assert_eq!(local_x11_display(":0.invalid"), None);
        assert_eq!(local_x11_display(""), None);
    }
}
