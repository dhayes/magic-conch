use anyhow::{Context as _, Result, ensure};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

use crate::keyboard_input::key_by_name;

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Shortcut {
    /// Session ID from the current desktop status or observation.
    pub session_id: String,
    /// Fresh screenshot frame_id or the keyboard_frame_id returned by inspect_window with the target focused. Required when keyboard_frame_required is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_id: Option<String>,
    /// One to four distinct modifiers held together while pressing the key.
    #[schemars(length(min = 1, max = 4))]
    pub modifiers: Vec<Modifier>,
    /// One ASCII letter or digit, or a named key supported by press_key.
    pub key: String,
    /// Reference from inspect_window to a currently visible control in the same window that should hold focus after the shortcut. Requires supports_expected_focus.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_focus_ref: Option<String>,
    /// Optional idempotency key. Use the same key for retries of this action and a new key for new input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Modifier {
    Ctrl,
    Alt,
    Shift,
    Super,
}

impl Modifier {
    pub(crate) fn keysyms(self) -> (u32, u32) {
        match self {
            Self::Ctrl => (0xffe3, 0xffe4),
            Self::Alt => (0xffe9, 0xffea),
            Self::Shift => (0xffe1, 0xffe2),
            Self::Super => (0xffeb, 0xffec),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Chord {
    modifiers: [Option<Modifier>; 4],
    pub(crate) keysym: i32,
}

impl Chord {
    pub(crate) fn modifiers(self) -> impl Iterator<Item = Modifier> {
        self.modifiers.into_iter().flatten()
    }
}

impl Shortcut {
    pub(crate) fn chord(&self) -> Result<Chord> {
        ensure!(
            (1..=4).contains(&self.modifiers.len()),
            "Supply one to four distinct keyboard modifiers. For a single named key, such as Enter, use press_key."
        );
        let mut modifiers = [None; 4];
        for &modifier in &self.modifiers {
            let slot = &mut modifiers[modifier as usize];
            ensure!(slot.is_none(), "Keyboard modifiers must be distinct");
            *slot = Some(modifier);
        }
        let keysym = base_keysym(&self.key).context(
            "The shortcut key must be one ASCII letter or digit or a supported named key",
        )?;
        Ok(Chord { modifiers, keysym })
    }
}

pub(crate) fn base_keysym(key: &str) -> Option<i32> {
    let key = key.to_ascii_lowercase();
    match key.as_bytes() {
        [byte] if byte.is_ascii_alphanumeric() => Some(i32::from(*byte)),
        _ => key_by_name(&key).map(|key| key.keysym()),
    }
}
