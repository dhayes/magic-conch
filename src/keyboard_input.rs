use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NamedKey {
    Enter,
    Escape,
    Tab,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Space,
    F2,
}

impl<'de> Deserialize<'de> for NamedKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        key_by_name(&name.to_ascii_lowercase()).ok_or_else(|| {
            serde::de::Error::custom("Choose one named key from the press_key schema.")
        })
    }
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
impl NamedKey {
    pub(crate) fn keysym(self) -> i32 {
        match self {
            Self::Enter => 0xff0d,
            Self::Escape => 0xff1b,
            Self::Tab => 0xff09,
            Self::Backspace => 0xff08,
            Self::Delete => 0xffff,
            Self::Left => 0xff51,
            Self::Up => 0xff52,
            Self::Right => 0xff53,
            Self::Down => 0xff54,
            Self::Home => 0xff50,
            Self::End => 0xff57,
            Self::PageUp => 0xff55,
            Self::PageDown => 0xff56,
            Self::Space => 0x20,
            Self::F2 => 0xffbf,
        }
    }
}

const MAX_TEXT_CHARS: usize = 256;

pub(crate) fn validate_text(text: &str) -> Result<(), String> {
    if text.is_empty() || text.chars().take(MAX_TEXT_CHARS + 1).count() > MAX_TEXT_CHARS {
        return Err(format!(
            "Text must contain 1 to {MAX_TEXT_CHARS} characters"
        ));
    }
    if text.chars().any(|ch| ch.is_control() && ch != '\n') {
        return Err("Text contains an unsupported control character".into());
    }
    Ok(())
}

/// Return the literal payload of a single type or enter request. Quoted text
/// preserves its contents verbatim. Unquoted text is limited to one word so
/// a trailing instruction cannot be folded into the payload.
pub(crate) fn literal_text(instruction: &str) -> Option<&str> {
    let instruction = without_courtesy(instruction);
    let rest = strip_word(instruction, "type").or_else(|| strip_word(instruction, "enter"))?;

    if let Some(delimiter) = rest.chars().next().filter(|ch| matches!(ch, '"' | '\'')) {
        let (text, trailing) = rest[delimiter.len_utf8()..].split_once(delimiter)?;
        let trailing = trailing.trim().trim_end_matches(['.', '?', '!']).trim();
        let trailing = trailing.strip_prefix(',').unwrap_or(trailing).trim();
        return (trailing.is_empty() || trailing.eq_ignore_ascii_case("please")).then_some(text);
    }
    (!rest.is_empty() && !rest.contains(char::is_whitespace)).then_some(rest)
}

/// Recognize a single supported key, allowing common aliases and phrasing.
pub(crate) fn named_key(instruction: &str) -> Option<NamedKey> {
    key_description(instruction)
        .as_deref()
        .and_then(key_by_name)
}

fn key_description(instruction: &str) -> Option<String> {
    let instruction = without_courtesy(instruction);
    let name = ["press", "hit", "tap"]
        .into_iter()
        .find_map(|verb| strip_word(instruction, verb))?;
    let name = name.trim_end_matches(['.', '?', '!']);
    let name = name
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let name = name
        .strip_suffix(", please")
        .or_else(|| name.strip_suffix(" please"))
        .unwrap_or(&name);
    Some(name.strip_prefix("the ").unwrap_or(name).to_owned())
}

pub(crate) fn key_by_name(name: &str) -> Option<NamedKey> {
    Some(match name.strip_suffix(" key").unwrap_or(name) {
        "enter" | "return" => NamedKey::Enter,
        "escape" | "esc" => NamedKey::Escape,
        "tab" => NamedKey::Tab,
        "backspace" => NamedKey::Backspace,
        "delete" | "del" => NamedKey::Delete,
        "left" | "left arrow" | "arrow left" => NamedKey::Left,
        "right" | "right arrow" | "arrow right" => NamedKey::Right,
        "up" | "up arrow" | "arrow up" => NamedKey::Up,
        "down" | "down arrow" | "arrow down" => NamedKey::Down,
        "home" => NamedKey::Home,
        "end" => NamedKey::End,
        "page up" | "page_up" | "pageup" => NamedKey::PageUp,
        "page down" | "page_down" | "pagedown" => NamedKey::PageDown,
        "space" | "spacebar" | "space bar" => NamedKey::Space,
        "f2" => NamedKey::F2,
        _ => return None,
    })
}

/// The text classifier may misunderstand a keystroke. Allow it to request
/// pixels only when the original instruction explicitly asks for pointer input.
pub(crate) fn permits_click_grounding(instruction: &str) -> bool {
    let instruction = without_courtesy(instruction);
    if ["click", "left-click"]
        .into_iter()
        .any(|verb| strip_word(instruction, verb).is_some_and(|target| !target.is_empty()))
        || strip_word(instruction, "left")
            .and_then(|rest| strip_word(rest, "click"))
            .is_some_and(|target| !target.is_empty())
    {
        return true;
    }
    // Press/hit/tap alone do not distinguish a control from a key, shortcut
    // or key sequence. Accept a named UI object or the familiar Submit action.
    let Some(name) = key_description(instruction) else {
        return false;
    };
    if name == "submit" {
        return true;
    }
    let Some((label, kind)) = name.rsplit_once(' ') else {
        return false;
    };
    matches!(
        kind,
        "button" | "link" | "checkbox" | "control" | "icon" | "menuitem"
    ) && !label.contains(['+', ','])
        && !label.split_whitespace().any(|word| {
            matches!(
                word,
                "key" | "then" | "on" | "in" | "times" | "twice" | "using"
            )
        })
}

fn without_courtesy(mut instruction: &str) -> &str {
    instruction = instruction.trim();
    loop {
        let rest = strip_word(instruction, "please")
            .or_else(|| strip_word(instruction, "please,"))
            .or_else(|| {
                ["can", "could", "would"].into_iter().find_map(|word| {
                    strip_word(instruction, word).and_then(|rest| strip_word(rest, "you"))
                })
            });
        match rest {
            Some(rest) => instruction = rest,
            None => return instruction,
        }
    }
}

fn strip_word<'a>(instruction: &'a str, expected: &str) -> Option<&'a str> {
    let (word, rest) = instruction.split_once(char::is_whitespace)?;
    word.eq_ignore_ascii_case(expected)
        .then(|| rest.trim_start())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn return_key_uses_the_canonical_enter_representation() {
        for name in ["Enter", "Return", "return", "enter"] {
            let key: NamedKey = serde_json::from_value(serde_json::json!(name)).unwrap();
            assert_eq!(key, NamedKey::Enter);
            assert_eq!(serde_json::to_value(key).unwrap(), "enter");
        }
        let down = serde_json::from_str::<NamedKey>(r#""Down""#).unwrap();
        assert_eq!(down, NamedKey::Down);
        assert!(serde_json::from_str::<NamedKey>(r#""Ctrl+S""#).is_err());
    }

    #[test]
    fn preserves_literal_keyboard_payload() {
        for (instruction, expected) in [
            ("Type hello", "hello"),
            ("please ENTER Ready.", "Ready."),
            (
                "Could you type \"  Café ✓\nAll good  \"?",
                "  Café ✓\nAll good  ",
            ),
            ("type 'A \"quote\"' .", "A \"quote\""),
            (
                "Please, could you type \"  🙂  пожалуйста  \", please?",
                "  🙂  пожалуйста  ",
            ),
            (
                "type \"click Save and press Enter\"",
                "click Save and press Enter",
            ),
            ("type \"\"", ""),
        ] {
            assert_eq!(literal_text(instruction), Some(expected));
        }
    }

    #[test]
    fn named_key_must_be_a_single_supported_key() {
        for (instruction, key) in [
            ("Press Enter", NamedKey::Enter),
            ("Could you please hit the Return key?", NamedKey::Enter),
            ("Tap esc", NamedKey::Escape),
            ("Please, press the Page   Down key", NamedKey::PageDown),
            ("Press left arrow", NamedKey::Left),
            (
                "Please, could you please hit the Escape key?",
                NamedKey::Escape,
            ),
            ("Could you hit Page Down, please?", NamedKey::PageDown),
        ] {
            assert_eq!(named_key(instruction), Some(key));
        }
        for instruction in [
            "Enter",
            "Type Enter",
            "Press Ctrl+Tab",
            "Press Ctrl Tab",
            "Press Enter twice",
            "Press Enter and Esc",
            "Press Enter, then type hello",
            "Which key do I press?",
        ] {
            assert_eq!(named_key(instruction), None, "{instruction}");
        }
    }

    #[test]
    fn refuses_trailing_actions_and_unterminated_quotes() {
        for instruction in [
            "Type hello and press Enter",
            "Type \"hello\" then press Enter",
            "Type \"hello\" and click \"Submit\"",
            "Type \"unterminated",
            "How do I type \"hello\"?",
            "typewriter hello",
        ] {
            assert_eq!(literal_text(instruction), None, "{instruction}");
        }
    }

    #[test]
    fn identifies_malformed_keyboard_requests_without_claiming_pointer_verbs() {
        assert!(!permits_click_grounding(
            "Could you type hello and press Enter?"
        ));
        assert!(!permits_click_grounding("Press Ctrl+Tab"));
        assert!(!permits_click_grounding("Press Enter then click Submit"));
        assert!(!permits_click_grounding("Press Page Down twice"));
        assert!(permits_click_grounding("Press the Submit button"));
        assert!(permits_click_grounding("Press the Home button"));
        assert!(!permits_click_grounding("Type"));
        assert!(!permits_click_grounding("Tap the Return key"));
        assert!(permits_click_grounding("Tap Submit"));
        assert!(permits_click_grounding("Click Type"));
    }

    #[test]
    fn uses_input_limits_including_unicode_and_newline() {
        assert!(validate_text("é\n").is_ok());
        assert!(validate_text(&"✓".repeat(MAX_TEXT_CHARS)).is_ok());
        assert!(validate_text(&"✓".repeat(MAX_TEXT_CHARS + 1)).is_err());
        assert!(validate_text("").is_err());
        assert!(validate_text("first\tsecond").is_err());
        assert!(validate_text("first\rsecond").is_err());
    }
}
