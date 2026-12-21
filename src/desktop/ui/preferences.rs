//! Bind saved preferences and model setup once. The panel timer only
//! refreshes their presentation, without invoking GTK under the model lock.

use super::{Task, check_button, hardware, label};
use crate::desktop::{
    Controller, ModelState,
    model::{Preferences, VisionModel},
};
use gtk4::{self as gtk, glib, prelude::*};
use std::sync::Arc;
use tokio::runtime::Handle;

const DESCRIPTIONS_OFF: &str =
    "Local descriptions are off. Enable them to use a local Ollama vision model.";

pub(super) fn install(
    local: &gtk::Box,
    navigation: gtk::CheckButton,
    preference_warning: gtk::Label,
    runtime: &Handle,
    controller: &Arc<Controller>,
    model_task: &Task,
) -> impl Fn() + use<> {
    let descriptions = check_button("Use local model for screen descriptions");
    descriptions.set_sensitive(false);
    let models = gtk::DropDown::from_strings(&VisionModel::ALL.map(VisionModel::label));
    let model_options = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let model_label = gtk::Label::new(Some("_Vision model"));
    model_label.set_use_underline(true);
    model_label.set_mnemonic_widget(Some(&models));
    model_options.append(&model_label);
    model_options.append(&models);
    let vision = label(DESCRIPTIONS_OFF);
    let setup = gtk::Button::with_label("Set up local descriptions");
    setup.set_visible(false);
    let system_specs = label("Reading system hardware…");
    system_specs.add_css_class("dim-label");
    local.append(&descriptions);
    local.append(&model_options);
    local.append(&vision);
    local.append(&setup);
    if crate::desktop::perception::screen_text_available() {
        local.append(&label(
            "Local text recognition is available for searches of the shared display.",
        ));
    }
    if crate::desktop::perception::laya_available() {
        local.append(&label(
            "The optional Laya verification preview is configured.",
        ));
    }
    let hardware = gtk::Expander::new(Some("System hardware"));
    hardware.set_expanded(true);
    system_specs.set_margin_top(8);
    hardware.set_child(Some(&system_specs));
    local.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    local.append(&hardware);
    let weak_specs = system_specs.downgrade();
    let system_probe = runtime.spawn_blocking(hardware::summary);
    glib::MainContext::default().spawn_local(async move {
        let summary = system_probe
            .await
            .unwrap_or_else(|_| "System hardware information unavailable".to_owned());
        if let Some(system_specs) = weak_specs.upgrade() {
            system_specs.set_text(&summary);
        }
    });

    {
        let controller = controller.clone();
        let runtime = runtime.clone();
        let task = model_task.clone();
        let models = models.clone();
        setup.connect_clicked(move |_| {
            let preparing = match controller.model.lock().unwrap().state {
                ModelState::Disabled | ModelState::Ready => return,
                ModelState::Preparing(_) => true,
                ModelState::Unavailable(_) => false,
            };
            if preparing {
                cancel_model(
                    &controller,
                    &task,
                    ModelState::Unavailable("Model setup cancelled".into()),
                );
            } else if let Some(&model) = VisionModel::ALL.get(models.selected() as usize) {
                launch_model(&runtime, &controller, &task, model, true);
            }
        });
    }
    {
        let controller = controller.clone();
        let runtime = runtime.clone();
        let task = model_task.clone();
        let load = runtime.spawn_blocking(Preferences::load);
        glib::MainContext::default().spawn_local(async move {
            let preferences = load
                .await
                .unwrap_or_else(|error| Err(error.into()))
                .unwrap_or_else(|error| {
                    controller.model.lock().unwrap().persistence_error =
                        Some(format!("Could not load panel preferences: {error}"));
                    Preferences::default()
                });
            controller.model.lock().unwrap().preferences = preferences;
            navigation.set_active(preferences.emulate_human_navigation);
            navigation.set_sensitive(true);
            let navigation_controller = controller.clone();
            navigation.connect_toggled(move |button| {
                navigation_controller
                    .model
                    .lock()
                    .unwrap()
                    .set_emulate_human_navigation(button.is_active());
            });
            models.set_selected(preferences.model as u32);
            descriptions.set_active(preferences.enabled);
            descriptions.set_sensitive(true);
            if preferences.enabled {
                launch_model(&runtime, &controller, &task, preferences.model, false);
            }

            let weak_descriptions = descriptions.downgrade();
            let weak_models = models.downgrade();
            let update_preferences = move || {
                let (Some(descriptions), Some(models)) =
                    (weak_descriptions.upgrade(), weak_models.upgrade())
                else {
                    return;
                };
                let Some(&model) = VisionModel::ALL.get(models.selected() as usize) else {
                    return;
                };
                if descriptions.is_active() {
                    launch_model(&runtime, &controller, &task, model, false);
                } else {
                    controller.disable_descriptions();
                    if let Some(previous) = task.borrow_mut().take() {
                        previous.abort();
                    }
                }
            };
            let on_toggle = update_preferences.clone();
            descriptions.connect_toggled(move |_| on_toggle());
            models.connect_selected_notify(move |_| update_preferences());
        });
    }

    let controller = controller.clone();
    move || {
        let model = controller.model.lock().unwrap();
        let enabled = !matches!(model.state, ModelState::Disabled);
        let needs_setup = enabled && !matches!(model.state, ModelState::Ready);
        let (model_message, setup_label) = match &model.state {
            ModelState::Disabled => (DESCRIPTIONS_OFF, None),
            ModelState::Unavailable(message) => {
                (message.as_str(), Some("Set up local descriptions"))
            }
            ModelState::Preparing(message) => (message.as_str(), Some("Cancel model setup")),
            ModelState::Ready => ("Local descriptions ready", None),
        };
        let mut vision_text = model_message.to_owned();
        if model.active.is_some() && !matches!(model.state, ModelState::Ready) {
            vision_text.push_str(" Previous model remains available.");
        }
        let warning = model.persistence_error.clone().unwrap_or_default();
        drop(model);
        model_options.set_sensitive(enabled);
        setup.set_visible(needs_setup);
        if let Some(setup_label) = setup_label
            && setup.label().as_deref() != Some(setup_label)
        {
            setup.set_label(setup_label);
        }
        if preference_warning.text() != warning.as_str() {
            preference_warning.set_text(&warning);
            preference_warning.set_visible(!warning.is_empty());
        }
        if vision.text() != vision_text {
            vision.set_text(&vision_text);
        }
    }
}

fn cancel_model(controller: &Controller, task: &Task, state: ModelState) {
    controller.reset_model(state);
    if let Some(previous) = task.borrow_mut().take() {
        previous.abort();
    }
}

fn launch_model(
    runtime: &Handle,
    controller: &Arc<Controller>,
    task: &Task,
    model: VisionModel,
    download: bool,
) {
    let generation = controller.reset_model(ModelState::Preparing("Starting local Ollama".into()));
    if let Some(previous) = task.borrow_mut().take() {
        previous.abort();
    }
    let controller = controller.clone();
    *task.borrow_mut() = Some(runtime.spawn(async move {
        if let Err(error) = controller.prepare_model(generation, model, download).await {
            controller.update_model(generation, ModelState::Unavailable(format!("{error:#}")));
        }
    }));
}
