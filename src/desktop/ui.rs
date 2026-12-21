mod client_setup;
mod hardware;
mod popup;
mod preferences;
mod tray;

use std::{
    cell::{Cell, OnceCell, RefCell},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use anyhow::{Result, ensure};
use gtk4::{self as gtk, gio, glib, prelude::*};
use tokio::{runtime::Handle, sync::watch, task::JoinHandle};

use crate::input::InputPace;

use super::{
    Controller, ObservationStamp, Phase, State, bridge::Socket, displays::Picker,
    model::Preferences,
};

type Task = Rc<RefCell<Option<JoinHandle<()>>>>;
const APP_ID: &str = "io.github.dhayes.LinuxDesktopMcp";
const APP_NAME: &str = "Linux Desktop MCP";

pub(crate) fn run() -> Result<()> {
    // GTK adds the application's resource icon path during registration.
    gio::resources_register_include!("desktop.gresource")?;
    let app = gtk::Application::builder().application_id(APP_ID).build();
    app.register(None::<&gio::Cancellable>)?;
    if app.is_remote() {
        ensure!(
            app.run_with_args(&["linux-desktop-mcp"]) == glib::ExitCode::SUCCESS,
            "The running desktop panel did not open"
        );
        return Ok(());
    }
    gtk::Window::set_default_icon_name(APP_ID);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let controller = Arc::new(Controller::new());
    let preference_writer = controller.start_preference_writer(runtime.handle(), Preferences::save);
    let socket = runtime.block_on(async { Socket::bind() })?;
    let server_controller = controller.clone();
    let server = runtime.spawn(async move { socket.serve(server_controller).await });
    let handle = runtime.handle().clone();
    let panel_state = Rc::new(OnceCell::<Rc<popup::Panel>>::new());
    let tray = {
        let panel_state = panel_state.clone();
        let app = app.downgrade();
        tray::Service::start(&handle, controller.clone(), move |command| {
            let Some(app) = app.upgrade() else {
                return;
            };
            match command {
                tray::Command::ShowControls { anchor, startup_id } => {
                    if panel_state.get().is_none() {
                        app.activate();
                    }
                    if let Some(panel) = panel_state.get() {
                        panel.show_controls(anchor, startup_id);
                    }
                }
                tray::Command::Quit => app.quit(),
            }
        })
    };
    let tray_status = tray.status.clone();
    let panel_controller = controller.clone();
    let session_task = Task::default();
    let model_task = Task::default();
    let panel_session = session_task.clone();
    let panel_model = model_task.clone();
    app.connect_activate(move |app| {
        let panel = panel_state.get_or_init(|| {
            panel(
                app,
                &handle,
                &panel_controller,
                &panel_session,
                &panel_model,
                &tray_status,
            )
        });
        panel.show_window();
    });

    let exit = app.run_with_args(&["linux-desktop-mcp"]);
    controller.revoke(None, "Disconnected");
    runtime.block_on(tray.shutdown());
    if let Some(task) = model_task.borrow_mut().take() {
        task.abort();
        let _ = runtime.block_on(task);
    }
    controller.model.lock().unwrap().preference_updates.take();
    runtime.block_on(async {
        // Stalled filesystems or kernel workers must not prevent the panel from exiting.
        let _ = tokio::join!(
            controller.stop_owned_model(),
            tokio::time::timeout(Duration::from_secs(2), preference_writer),
        );
    });
    if let Some(task) = session_task.borrow_mut().take() {
        let _ =
            runtime.block_on(async { tokio::time::timeout(Duration::from_secs(6), task).await });
    }
    runtime.block_on(controller.wait_for_key_hold_cleanup());
    server.abort();
    let _ = runtime.block_on(server);
    runtime.shutdown_timeout(Duration::from_secs(2));
    ensure!(
        exit == glib::ExitCode::SUCCESS,
        "The GTK desktop panel did not start"
    );
    Ok(())
}

fn panel(
    app: &gtk::Application,
    runtime: &Handle,
    controller: &Arc<Controller>,
    session_task: &Task,
    model_task: &Task,
    tray_status: &watch::Sender<tray::Status>,
) -> Rc<popup::Panel> {
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title(APP_NAME)
        .default_width(460)
        .build();
    let column = gtk::Box::new(gtk::Orientation::Vertical, 12);
    column.add_css_class("mcp-panel");
    column.set_margin_top(16);
    column.set_margin_bottom(16);
    column.set_margin_start(16);
    column.set_margin_end(16);

    let status = label("Sharing is off");
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let status_icon = gtk::Image::from_icon_name(APP_ID);
    status_icon.set_pixel_size(22);
    header.append(&status_icon);
    let heading = gtk::Box::new(gtk::Orientation::Vertical, 2);
    heading.set_hexpand(true);
    let title = label("Desktop sharing");
    title.add_css_class("heading");
    heading.append(&title);
    heading.append(&status);
    header.append(&heading);
    let popup_buttons = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let open_window = icon_button("window-maximize-symbolic", "Open as window");
    let close_popup = icon_button(
        "window-close-symbolic",
        "Hide controls and keep any sharing session active",
    );
    popup_buttons.append(&open_window);
    popup_buttons.append(&close_popup);
    popup_buttons.set_visible(false);
    header.append(&popup_buttons);
    column.append(&header);
    let pages = gtk::Stack::new();
    pages.set_vexpand(true);
    let switcher = gtk::StackSwitcher::new();
    switcher.set_stack(Some(&pages));
    switcher.set_halign(gtk::Align::Start);
    column.append(&switcher);
    column.append(&pages);
    let preference_warning = label("");
    preference_warning.set_visible(false);
    column.append(&preference_warning);
    let sharing = gtk::Box::new(gtk::Orientation::Vertical, 8);
    let local = gtk::Box::new(gtk::Orientation::Vertical, 10);
    let about = gtk::Box::new(gtk::Orientation::Vertical, 8);
    pages.add_titled(&panel_page(&sharing), Some("sharing"), "Sharing");
    pages.add_titled(&panel_page(&local), Some("local"), "Local descriptions");
    pages.add_titled(&panel_page(&about), Some("about"), "About");
    about.append(&label(&format!(
        "{APP_NAME} {} · Developer preview",
        env!("CARGO_PKG_VERSION")
    )));
    let project = gtk::LinkButton::with_label(env!("CARGO_PKG_REPOSITORY"), "Project repository");
    project.set_halign(gtk::Align::Start);
    about.append(&project);
    window.set_child(Some(&column));

    let display = WidgetExt::display(&window);
    let css = gtk::CssProvider::new();
    css.load_from_data(
        "window.mcp-quick-panel { border: 1px solid alpha(@theme_fg_color, 0.18); \
         border-radius: 10px; } .mcp-panel .heading { font-weight: bold; }",
    );
    gtk::style_context_add_provider_for_display(
        &display,
        &css,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    let available_height = display
        .monitors()
        .item(0)
        .and_downcast::<gtk::gdk::Monitor>()
        .map(|monitor| monitor.geometry().height() - 48)
        .filter(|height| *height > 0)
        .unwrap_or(660);
    let full_height = available_height.min(660);
    window.set_default_height(full_height);
    let x11 = display.type_().name() == "GdkX11Display";
    let access = label(if x11 {
        "During X11 control, Ctrl+Escape stops sharing and local keyboard or pointer activity pauses assistant input."
    } else {
        "Using your mouse or keyboard pauses assistant input until you have been idle for five seconds."
    });
    let start = gtk::Button::with_label("Start sharing");
    start.add_css_class("suggested-action");
    start.set_halign(gtk::Align::Start);
    let stop = gtk::Button::with_label("Stop sharing");
    stop.add_css_class("destructive-action");
    stop.set_halign(gtk::Align::End);
    column.append(&stop);
    let input = check_button(if x11 {
        "Allow keyboard and pointer control for this session"
    } else {
        "Allow pointer control for this session"
    });
    let seat_keyboard = check_button("Also allow typing into the focused window on any display");
    seat_keyboard.set_sensitive(false);
    let test = gtk::Button::with_label("Open input test window");
    let input_pace =
        gtk::DropDown::from_strings(&["Immediate", "Natural", "Natural (Fast)", "Slow"]);
    let pace_options = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let pace_label = gtk::Label::new(Some("Input _pace"));
    pace_label.set_use_underline(true);
    pace_label.set_mnemonic_widget(Some(&input_pace));
    pace_options.append(&pace_label);
    pace_options.append(&input_pace);
    pace_options.set_sensitive(false);
    {
        let pace_options = pace_options.clone();
        let input_pace = input_pace.clone();
        let seat_keyboard = seat_keyboard.clone();
        input.connect_toggled(move |input| {
            seat_keyboard.set_sensitive(input.is_active());
            if !input.is_active() {
                seat_keyboard.set_active(false);
            }
            if input.is_active() {
                input_pace.set_selected(0);
            }
            pace_options.set_sensitive(input.is_active());
        });
    }
    start.set_sensitive(false);
    stop.set_sensitive(false);
    stop.set_visible(false);
    let picker = Picker::new(display, &sharing);
    {
        let picker = picker.clone();
        let controller = controller.clone();
        sharing.connect_map(move |_| {
            let state = controller.state.lock().unwrap();
            let disconnected = matches!(state.phase, Phase::Disconnected);
            let awaiting_portal = !x11 && matches!(state.phase, Phase::Starting);
            drop(state);
            picker.refresh(disconnected, awaiting_portal);
        });
    }
    sharing.append(&label(if x11 {
        "Connected local MCP clients can see the selected display and read supported controls. Allowing control lets them click and type on that display."
    } else {
        "Connected local MCP clients can see the selected display. Allowing pointer control lets them click and scroll there."
    }));
    if !x11 {
        sharing.append(&label("Ctrl+Escape stops sharing. Viewing needs access to a physical keyboard. Control also needs access to physical pointing devices."));
    }
    sharing.append(&input);
    if !x11 {
        sharing.append(&seat_keyboard);
    }
    let focus_help = label(if x11 {
        "X11 control requires physical input monitoring. Typing uses a verified focused field or a fresh screenshot of the focused shared window."
    } else {
        "Keyboard input goes to the focused window, including windows on other displays. Clicking elsewhere can change that focus."
    });
    sharing.append(&pace_options);
    let navigation = check_button("Emulate human navigation");
    navigation.set_active(true);
    navigation.set_sensitive(false);
    navigation.set_tooltip_text(Some(
        "Ask the assistant to use the app’s visible controls, menus and keyboard shortcuts.",
    ));
    sharing.append(&navigation);
    sharing.append(&start);
    sharing.append(&test);
    sharing.append(&client_setup::section());
    let desktop_accessibility =
        x11.then(|| desktop_accessibility_controls(&window, &sharing, runtime, controller));
    let help = gtk::Box::new(gtk::Orientation::Vertical, 6);
    help.set_margin_top(8);
    help.append(&access);
    help.append(&focus_help);
    let details = gtk::Expander::new(Some("Sharing and control details"));
    details.set_child(Some(&help));
    sharing.append(&details);

    let refresh_preferences = preferences::install(
        &local,
        navigation,
        preference_warning,
        runtime,
        controller,
        model_task,
    );

    {
        let controller = controller.clone();
        let runtime = runtime.clone();
        let task = session_task.clone();
        let input = input.clone();
        let seat_keyboard = seat_keyboard.clone();
        let input_pace = input_pace.clone();
        let layout_watch = RefCell::new(Vec::new());
        let picker = picker.clone();
        start.connect_clicked(move |button| {
            if task.borrow().is_some() {
                return;
            }
            let selection = match picker.selection() {
                Ok(selection) => selection,
                Err(error) => {
                    controller.revoke(None, error.to_string());
                    return;
                }
            };
            let control = input.is_active();
            let pace = match (control, input_pace.selected()) {
                (true, 1) => InputPace::Natural,
                (true, 2) => InputPace::NaturalFast,
                (true, 3) => InputPace::Slow,
                _ => InputPace::Immediate,
            };
            if let Some(lease) = controller.begin(pace) {
                layout_watch.borrow_mut().clear();
                match watch_layout(&button.display(), &controller, lease.generation) {
                    Ok(watch) => *layout_watch.borrow_mut() = watch,
                    Err(error) => {
                        controller.revoke(Some(lease.generation), error.to_string());
                        return;
                    }
                }
                *task.borrow_mut() = Some(runtime.spawn(controller.clone().share(
                    lease,
                    control,
                    selection,
                    x11,
                    control && seat_keyboard.is_active(),
                )));
            }
        });
    }
    let parent = window.downgrade();
    test.connect_clicked(move |_| {
        if let Some(parent) = parent.upgrade() {
            input_test_window(&parent);
        }
    });
    {
        let controller = controller.clone();
        stop.connect_clicked(move |_| {
            let (generation, notice) = {
                let state = controller.state.lock().unwrap();
                match state.phase {
                    Phase::Starting => (state.generation, "Sharing cancelled"),
                    Phase::Live(_) => (state.generation, "Sharing stopped"),
                    Phase::Disconnected => return,
                }
            };
            controller.revoke(Some(generation), notice);
        });
    }
    let weak = window.downgrade();
    let controller = controller.clone();
    let session_task = session_task.clone();
    let tray_status = tray_status.clone();
    glib::timeout_add_local(Duration::from_millis(100), move || {
        if weak.upgrade().is_none() {
            return glib::ControlFlow::Break;
        }
        let state = controller.state.lock().unwrap();
        let disconnected = matches!(state.phase, Phase::Disconnected);
        let starting = matches!(state.phase, Phase::Starting);
        if let Some(host) = &desktop_accessibility {
            host.update(&state);
        }
        let detail = match &state.phase {
            Phase::Live(session) if session.control_enabled() && state.local_active => {
                if state.held {
                    " · You have control".to_owned()
                } else {
                    let seconds = crate::handoff::IDLE
                        .saturating_sub(state.last_activity.elapsed())
                        .as_secs_f64()
                        .ceil() as u64;
                    format!(" · You have control ({seconds}s)")
                }
            }
            Phase::Live(session) if session.control_enabled() => " · Input available".into(),
            _ => String::new(),
        };
        let status_text = format!("{}{detail}", state.notice);
        let icon = if matches!(state.phase, Phase::Live(_)) {
            "screen-shared-symbolic"
        } else {
            APP_ID
        };
        if status_icon.icon_name().as_deref() != Some(icon) {
            status_icon.set_icon_name(Some(icon));
        }
        let current_tray_status = tray::Status::from(&*state);
        drop(state);
        if status.text() != status_text {
            status.set_text(&status_text);
        }
        tray_status.send_if_modified(|status| {
            if *status == current_tray_status {
                return false;
            }
            *status = current_tray_status;
            true
        });
        let selected = sharing.is_mapped() && picker.refresh(disconnected, starting && !x11);
        if disconnected {
            let finished = session_task.borrow_mut().take_if(|task| task.is_finished());
            if finished.is_some() {
                input.set_active(false);
            }
        }
        let can_start = disconnected && session_task.borrow().is_none();
        input.set_sensitive(can_start);
        seat_keyboard.set_sensitive(can_start && input.is_active());
        pace_options.set_sensitive(can_start && input.is_active());
        start.set_sensitive(selected && can_start);
        start.set_visible(disconnected);
        stop.set_sensitive(!disconnected);
        stop.set_visible(!disconnected);
        let stop_label = if starting {
            "Cancel sharing"
        } else {
            "Stop sharing"
        };
        if stop.label().as_deref() != Some(stop_label) {
            stop.set_label(stop_label);
        }

        refresh_preferences();
        glib::ControlFlow::Continue
    });
    popup::Panel::new(
        window,
        popup_buttons,
        close_popup,
        open_window,
        runtime.clone(),
        full_height,
    )
}

struct DesktopAccessibilityControls {
    button: gtk::Button,
    information: gtk::Label,
    enabled: Rc<Cell<HostAccessibility>>,
    enabling: Rc<Cell<bool>>,
    result: gtk::Label,
    observation: Rc<RefCell<Option<ObservationStamp>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HostAccessibility {
    Checking,
    Enabled,
    Disabled,
    Unavailable,
}

impl From<Option<bool>> for HostAccessibility {
    fn from(enabled: Option<bool>) -> Self {
        match enabled {
            Some(true) => Self::Enabled,
            Some(false) => Self::Disabled,
            None => Self::Unavailable,
        }
    }
}

impl DesktopAccessibilityControls {
    fn update(&self, state: &State) {
        self.update_enable(state.can_enable_desktop_accessibility());
        let stale_observation = self
            .observation
            .borrow()
            .as_ref()
            .is_some_and(|observation| {
                self.enabled.get() != HostAccessibility::Enabled || !observation.is_current(state)
            });
        if stale_observation {
            self.observation.borrow_mut().take();
            self.result.set_text("");
        }
        self.result.set_visible(!self.result.text().is_empty());
    }

    fn update_enable(&self, can_enable: bool) {
        use HostAccessibility::{Checking, Disabled, Enabled, Unavailable};
        let enabled = self.enabled.get();
        let enabling = self.enabling.get();
        let message = match (enabled, enabling, can_enable) {
            (_, true, _) => "Enabling desktop accessibility…",
            (Checking, _, _) => "Checking the desktop accessibility setting…",
            (Enabled, _, _) => {
                "Desktop accessibility is on. App support depends on the focused window."
            }
            (Disabled, _, true) => "Desktop accessibility is off.",
            (Disabled, _, false) => {
                "Desktop accessibility is off. Move your mouse or press a key to take control, then enable it here."
            }
            (Unavailable, _, true) => "Could not read the desktop accessibility setting.",
            (Unavailable, _, false) => {
                "Desktop accessibility status is unknown. Move your mouse or press a key to take control before enabling it."
            }
        };
        if self.information.text() != message {
            self.information.set_text(message);
        }
        let can_show = matches!(enabled, Disabled | Unavailable);
        self.button.set_visible(can_show);
        self.button
            .set_sensitive(can_show && !enabling && can_enable);
    }
}

// A mapped stack page is visible in the launcher or tray popup. Refresh
// immediately on return, and remove its polling source for the entire hidden period.
fn poll_while_mapped(page: &gtk::Box, interval: Duration, refresh: impl Fn() + Clone + 'static) {
    let timer = Rc::new(RefCell::new(None::<glib::SourceId>));
    let mapped_timer = timer.clone();
    page.connect_map(move |_| {
        refresh();
        let refresh = refresh.clone();
        mapped_timer.replace(Some(glib::timeout_add_local(interval, move || {
            refresh();
            glib::ControlFlow::Continue
        })));
    });
    page.connect_unmap(move |_| {
        if let Some(source) = timer.take() {
            source.remove();
        }
    });
}

fn host_accessibility_refresh(
    runtime: &Handle,
    enabled: Rc<Cell<HostAccessibility>>,
) -> impl Fn() + Clone + 'static {
    let runtime = runtime.clone();
    let pending = Rc::new(RefCell::new(None::<tokio::task::AbortHandle>));
    move || {
        let task = runtime.spawn(super::accessibility::host_enabled());
        let id = task.id();
        if let Some(previous) = pending.replace(Some(task.abort_handle())) {
            previous.abort();
        }
        let pending = pending.clone();
        let enabled = enabled.clone();
        glib::MainContext::default().spawn_local(async move {
            let state = task.await.ok().flatten();
            // The on-focus probe may already have been superseded by Enable.
            if pending.borrow().as_ref().is_none_or(|task| task.id() != id) {
                return;
            }
            pending.take();
            enabled.set(state.into());
        });
    }
}

fn desktop_accessibility_controls(
    window: &gtk::ApplicationWindow,
    sharing: &gtk::Box,
    runtime: &Handle,
    controller: &Arc<Controller>,
) -> DesktopAccessibilityControls {
    let button = gtk::Button::with_label("Enable desktop accessibility");
    button.set_halign(gtk::Align::Start);
    button.set_tooltip_text(Some("Changes the desktop accessibility setting. Use your keyboard or mouse to take control before enabling it during a control session."));
    let information = label("Checking the desktop accessibility setting…");
    let enabled = Rc::new(Cell::new(HostAccessibility::Checking));
    let refresh_host = host_accessibility_refresh(runtime, enabled.clone());
    let result = label("");
    result.set_visible(false);
    let observation = Rc::new(RefCell::new(None));
    let enabling = Rc::new(Cell::new(false));
    let check_on_focus_change = Rc::new(Cell::new(false));
    sharing.append(&information);
    sharing.append(&button);
    sharing.append(&result);

    let refresh_if_idle = {
        let refresh_host = refresh_host.clone();
        let enabling = enabling.clone();
        move || {
            if !enabling.get() {
                refresh_host();
            }
        }
    };
    poll_while_mapped(sharing, Duration::from_secs(2), refresh_if_idle.clone());
    let check_focused_app = {
        let controller = controller.clone();
        let runtime = runtime.clone();
        let result = result.clone();
        let enabling = enabling.clone();
        let check_on_focus_change = check_on_focus_change.clone();
        let last_observation = observation.clone();
        move || {
            if !check_on_focus_change.replace(false) {
                return;
            }
            let probe = controller.clone();
            let weak_result = result.downgrade();
            let task = runtime.spawn(async move { probe.observe_accessibility(true).await });
            let controller = controller.clone();
            let enabling = enabling.clone();
            let last_observation = last_observation.clone();
            glib::MainContext::default().spawn_local(async move {
                if let Ok(Some((observation, readiness))) = task.await
                    && !enabling.get()
                    && observation.is_current(&controller.state.lock().unwrap())
                    && let Some(result) = weak_result.upgrade()
                {
                    result.set_text(&format!(
                        "{} Check desktop_status after changing focus.",
                        readiness.message()
                    ));
                    last_observation.replace(Some(observation));
                }
            });
        }
    };
    window.connect_is_active_notify({
        let check_focused_app = check_focused_app.clone();
        let sharing = sharing.downgrade();
        move |window| {
            if window.is_active() {
                if sharing.upgrade().is_some_and(|page| page.is_mapped()) {
                    refresh_if_idle();
                }
            } else {
                check_focused_app();
            }
        }
    });
    button.connect_clicked({
        let controller = controller.clone();
        let runtime = runtime.clone();
        let window = window.downgrade();
        let enabled = enabled.clone();
        let enabling = enabling.clone();
        let last_observation = observation.clone();
        let result = result.clone();
        move |button| {
            if enabling.get() || !controller.state.lock().unwrap().can_enable_desktop_accessibility() {
                return;
            }
            enabling.set(true);
            button.set_sensitive(false);
            last_observation.take();
            result.set_text("");
            let task = runtime.spawn(super::accessibility::enable_desktop());
            let enabling = enabling.clone();
            let result = result.downgrade();
            let window = window.clone();
            let check_focused_app = check_focused_app.clone();
            let refresh_host = refresh_host.clone();
            let check_on_focus_change = check_on_focus_change.clone();
            let controller = controller.clone();
            let enabled = enabled.clone();
            glib::MainContext::default().spawn_local(async move {
                let outcome = task.await.unwrap_or(Err("Could not check the desktop accessibility setting. Open your desktop’s accessibility settings."));
                refresh_host();
                enabling.set(false);
                let Some(result) = result.upgrade() else {
                    return;
                };
                match outcome {
                    Ok(()) => {
                        enabled.set(HostAccessibility::Enabled);
                        let sharing = matches!(controller.state.lock().unwrap().phase, Phase::Live(_));
                        result.set_text(if sharing {
                            "Focus the app on the shared display to check its accessibility provider."
                        } else {
                            "Start sharing, then focus an app on the shared display to check its accessibility provider."
                        });
                        check_on_focus_change.set(true);
                        if window.upgrade().is_some_and(|window| !window.is_active()) {
                            check_focused_app();
                        }
                    }
                    Err(message) => result.set_text(message),
                }
            });
        }
    });
    DesktopAccessibilityControls {
        button,
        information,
        enabled,
        enabling,
        result,
        observation,
    }
}

// Keep each layout subscription scoped to the session that selected the monitor.
struct Subscription(glib::Object, Option<glib::SignalHandlerId>);

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(id) = self.1.take() {
            self.0.disconnect(id);
        }
    }
}

fn watch_layout(
    display: &gtk::gdk::Display,
    controller: &Arc<Controller>,
    generation: u64,
) -> Result<Vec<Subscription>> {
    ensure!(
        matches!(
            display.type_().name(),
            "GdkWaylandDisplay" | "GdkX11Display"
        ),
        "Display sharing requires the GTK Wayland or X11 backend"
    );
    let monitors = display.monitors();
    ensure!(
        monitors.n_items() > 0,
        "Cannot establish the monitor layout for sharing"
    );
    let changed = {
        let controller = controller.clone();
        move || {
            controller.revoke(
                Some(generation),
                "Monitor layout changed. Select a display and start sharing again.",
            )
        }
    };
    let topology_changed = changed.clone();
    let id = monitors.connect_items_changed(move |_, _, _, _| topology_changed());
    let mut subscriptions = vec![Subscription(monitors.clone().upcast(), Some(id))];
    for item in monitors.iter::<gtk::gdk::Monitor>() {
        let monitor = item?;
        let changed = changed.clone();
        let id = monitor.connect_notify_local(None, move |_, property| {
            if invalidates_coordinates(property.name()) {
                changed();
            }
        });
        subscriptions.push(Subscription(monitor.upcast(), Some(id)));
    }
    Ok(subscriptions)
}

fn invalidates_coordinates(property: &str) -> bool {
    matches!(
        property,
        "scale" | "scale-factor" | "geometry" | "valid" | "connector"
    )
}

fn input_test_window(parent: &gtk::ApplicationWindow) {
    let builder = gtk::Window::builder()
        .title("Desktop input test")
        .default_width(360);
    let window = if parent.has_css_class("mcp-quick-panel") {
        let window = builder.build();
        window.set_application(parent.application().as_ref());
        window
    } else {
        builder
            .transient_for(parent)
            .destroy_with_parent(true)
            .build()
    };
    let column = gtk::Box::new(gtk::Orientation::Vertical, 12);
    column.set_margin_top(20);
    column.set_margin_bottom(20);
    column.set_margin_start(20);
    column.set_margin_end(20);
    let counter = gtk::Button::with_label("Clicks: 0");
    let clicks = std::cell::Cell::new(0_u64);
    counter.connect_clicked(move |button| {
        clicks.set(clicks.get() + 1);
        button.set_label(&format!("Clicks: {}", clicks.get()));
    });
    let field = gtk::Entry::new();
    let field_label = label("Test _keyboard input");
    field_label.set_use_underline(true);
    field_label.set_mnemonic_widget(Some(&field));
    column.append(&counter);
    column.append(&field_label);
    column.append(&field);
    window.set_child(Some(&column));
    window.present();
}

fn label(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_wrap(true);
    label.set_xalign(0.0);
    label
}

fn panel_page(content: &gtk::Box) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .child(content)
        .build()
}

fn check_button(text: &str) -> gtk::CheckButton {
    let button = gtk::CheckButton::with_label(text);
    if let Some(label) = button.last_child().and_downcast::<gtk::Label>() {
        label.set_wrap(true);
    }
    button
}

fn icon_button(icon: &str, description: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(icon);
    button.add_css_class("flat");
    button.set_tooltip_text(Some(description));
    button.update_property(&[gtk::accessible::Property::Label(description)]);
    button
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_scale_or_logical_geometry_change_invalidates_mapping() {
        assert!(invalidates_coordinates("scale"));
        assert!(invalidates_coordinates("geometry"));
        assert!(!invalidates_coordinates("refresh-rate"));
    }

    #[test]
    #[ignore = "requires a virtual display for GTK"]
    fn accessibility_poll_sleeps_off_page_and_refreshes_when_shown() {
        gtk::init().unwrap();
        let window = gtk::Window::new();
        let pages = gtk::Stack::new();
        let sharing = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let about = gtk::Label::new(Some("About"));
        pages.add_child(&sharing);
        pages.add_child(&about);
        pages.set_visible_child(&about);
        window.set_child(Some(&pages));
        let calls = Rc::new(Cell::new(0));
        let count = calls.clone();
        let interval = Duration::from_millis(10);
        poll_while_mapped(&sharing, interval, move || count.set(count.get() + 1));
        window.present();

        let wait_for_ticks = || {
            glib::MainContext::default().block_on(glib::timeout_future(interval * 5));
        };
        wait_for_ticks();
        assert_eq!(calls.get(), 0);
        pages.set_visible_child(&sharing);
        assert_eq!(calls.get(), 1);
        wait_for_ticks();
        assert!(calls.get() > 1);
        pages.set_visible_child(&about);
        let hidden_count = calls.get();
        wait_for_ticks();
        assert_eq!(calls.get(), hidden_count);
        pages.set_visible_child(&sharing);
        assert_eq!(calls.get(), hidden_count + 1);
        window.close();
        wait_for_ticks();
        assert_eq!(calls.get(), hidden_count + 1);
    }

    #[test]
    #[ignore = "requires a virtual display for GTK"]
    fn desktop_accessibility_button_explains_handoff() {
        gtk::init().unwrap();
        let host = DesktopAccessibilityControls {
            button: gtk::Button::with_label("Enable desktop accessibility"),
            information: label(""),
            enabled: Rc::new(Cell::new(HostAccessibility::Checking)),
            enabling: Rc::new(Cell::new(false)),
            result: label(""),
            observation: Default::default(),
        };
        host.update_enable(true);
        assert!(!host.button.get_visible());
        assert!(host.information.text().contains("Checking"));

        host.enabled.set(HostAccessibility::Disabled);
        host.update_enable(false);
        assert!(host.button.get_visible());
        assert!(!host.button.get_sensitive());
        assert!(host.information.text().contains("take control"));

        host.update_enable(true);
        assert!(host.button.get_sensitive());
        assert!(host.information.text().contains("is off"));

        host.enabling.set(true);
        host.update_enable(true);
        assert!(!host.button.get_sensitive());
        assert_eq!(host.information.text(), "Enabling desktop accessibility…");

        host.enabled.set(HostAccessibility::Enabled);
        host.enabling.set(false);
        host.update_enable(false);
        assert!(!host.button.get_visible());
        assert!(host.information.text().contains("focused window"));
    }
}
