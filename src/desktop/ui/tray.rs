use std::{sync::Arc, time::Duration};

use gtk4::glib;
use ksni::{Tray, TrayMethods, menu::StandardItem};
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};

use crate::desktop::{Access, Controller, Phase, State};

use super::{APP_ID, APP_NAME};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Status {
    Disconnected,
    Starting(u64),
    Sharing(u64, Access),
}

impl From<&State> for Status {
    fn from(state: &State) -> Self {
        match &state.phase {
            Phase::Disconnected => Self::Disconnected,
            Phase::Starting => Self::Starting(state.generation),
            Phase::Live(session) => Self::Sharing(state.generation, session.access()),
        }
    }
}

impl Status {
    fn label(self) -> String {
        match self {
            Self::Disconnected => "Disconnected".into(),
            Self::Starting(_) => "Starting sharing".into(),
            Self::Sharing(_, access) => format!("Sharing · {}", access.label()),
        }
    }

    fn generation(self) -> Option<u64> {
        match self {
            Self::Disconnected => None,
            Self::Starting(generation) | Self::Sharing(generation, _) => Some(generation),
        }
    }
}

#[test]
fn pointer_only_and_cross_display_grants_remain_distinct_while_sharing() {
    for (access, scope) in [
        (Access::ViewOnly, "unavailable"),
        (Access::Pointer, "unavailable"),
        (Access::SharedDisplay, "shared_display"),
        (Access::AnyFocusedWindow, "focused_window_any_display"),
    ] {
        let status = Status::Sharing(7, access);
        assert_eq!(status.generation(), Some(7));
        assert_eq!(access.keyboard_scope(), scope);
        let label = status.label().to_lowercase();
        assert_eq!(label.contains("keyboard"), scope != "unavailable");
        assert_eq!(label.contains("pointer"), access != Access::ViewOnly);
        assert_eq!(
            label.contains("any display"),
            access == Access::AnyFocusedWindow
        );
    }
}

pub(super) enum Command {
    ShowControls {
        anchor: Option<(i32, i32)>,
        startup_id: Option<String>,
    },
    Quit,
}

struct Indicator {
    commands: mpsc::Sender<Command>,
    controller: Arc<Controller>,
    status: Status,
}

impl Indicator {
    fn show_controls(&self, anchor: Option<(i32, i32)>) {
        let startup_id = ksni::current_xdg_activation_token();
        let _ = self
            .commands
            .try_send(Command::ShowControls { anchor, startup_id });
    }
}

impl Tray for Indicator {
    fn id(&self) -> String {
        APP_ID.into()
    }

    fn title(&self) -> String {
        APP_NAME.into()
    }

    fn icon_name(&self) -> String {
        match self.status {
            Status::Sharing(_, _) => "screen-shared-symbolic",
            Status::Disconnected | Status::Starting(_) => "video-display-symbolic",
        }
        .into()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: APP_NAME.into(),
            description: self.status.label(),
            ..Default::default()
        }
    }

    fn activate(&mut self, x: i32, y: i32) {
        self.show_controls(Some((x, y)));
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        let generation = self.status.generation();
        vec![
            StandardItem {
                label: self.status.label(),
                enabled: false,
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            StandardItem {
                label: "Open Sharing Controls".into(),
                activate: Box::new(|tray: &mut Self| tray.show_controls(None)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Stop Sharing".into(),
                enabled: generation.is_some(),
                activate: Box::new(move |tray: &mut Self| {
                    if let Some(generation) = generation {
                        tray.controller.revoke(Some(generation), "Sharing stopped");
                    }
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Quit".into(),
                activate: Box::new(|tray: &mut Self| {
                    let _ = tray.commands.try_send(Command::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

pub(super) struct Service {
    pub(super) status: watch::Sender<Status>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Service {
    pub(super) fn start(
        runtime: &Handle,
        controller: Arc<Controller>,
        on_command: impl Fn(Command) + 'static,
    ) -> Self {
        let (commands, mut incoming) = mpsc::channel(8);
        glib::MainContext::default().spawn_local(async move {
            while let Some(command) = incoming.recv().await {
                on_command(command);
            }
        });

        let (status, mut updates) = watch::channel(Status::Disconnected);
        let (stop, mut stopping) = oneshot::channel();
        let task = runtime.spawn(async move {
            let indicator = Indicator {
                commands,
                controller,
                status: *updates.borrow_and_update(),
            };
            // A desktop can start its watcher after the app or restart it later.
            let result = tokio::select! {
                _ = &mut stopping => return,
                result = indicator.assume_sni_available(true).spawn() => result,
            };
            let tray = match result {
                Ok(tray) => tray,
                Err(error) => {
                    eprintln!("Could not start the system tray icon: {error}");
                    return;
                }
            };
            tokio::select! {
                _ = stopping => (),
                _ = async {
                    while updates.changed().await.is_ok() {
                        let status = *updates.borrow_and_update();
                        if tray.update(|indicator| indicator.status = status).await.is_none() {
                            break;
                        }
                    }
                } => (),
            }
            tray.shutdown().await;
        });
        Self { status, stop, task }
    }

    pub(super) async fn shutdown(self) {
        let _ = self.stop.send(());
        let mut task = self.task;
        // A stalled desktop watcher must not delay the panel's shutdown.
        if tokio::time::timeout(Duration::from_millis(500), &mut task)
            .await
            .is_err()
        {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::InputPace;

    #[test]
    fn stop_action_revokes_only_the_grant_displayed_in_the_menu() {
        let controller = Arc::new(Controller::new());
        let (commands, _) = mpsc::channel(1);
        let mut indicator = Indicator {
            commands,
            controller: controller.clone(),
            status: Status::Disconnected,
        };
        let stop_item = |indicator: &Indicator| {
            indicator
                .menu()
                .into_iter()
                .find_map(|item| match item {
                    ksni::MenuItem::Standard(item) if item.label == "Stop Sharing" => Some(item),
                    _ => None,
                })
                .expect("tray stop action")
        };
        assert!(!stop_item(&indicator).enabled);

        let first = controller.begin(InputPace::Immediate).unwrap();
        indicator.status = Status::from(&*controller.state.lock().unwrap());
        let item = stop_item(&indicator);
        assert!(item.enabled);
        controller.revoke(Some(first.generation), "Sharing stopped");
        let second = controller.begin(InputPace::Immediate).unwrap();
        (item.activate)(&mut indicator);
        assert_eq!(
            controller.state.lock().unwrap().generation,
            second.generation
        );

        indicator.status = Status::from(&*controller.state.lock().unwrap());
        (stop_item(&indicator).activate)(&mut indicator);
        let state = controller.state.lock().unwrap();
        assert!(matches!(state.phase, Phase::Disconnected));
        assert_eq!(state.notice, "Sharing stopped");
    }
}
