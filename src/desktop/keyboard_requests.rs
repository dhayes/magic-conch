use std::{
    collections::{HashMap, hash_map::RandomState},
    hash::BuildHasher,
};

use rmcp::model::CallToolResult;
use serde_json::Value;

use super::input_error;
use crate::input::Action;

const MAX_KEY_BYTES: usize = 128;
const MAX_REQUESTS_PER_GRANT: usize = 1024;

#[derive(Default)]
pub(super) struct KeyboardRequests {
    entries: HashMap<String, Entry>,
    // Keep a keyed fingerprint so the replay history does not retain typed text.
    payload_hash: RandomState,
}

struct Entry {
    fingerprint: u64,
    session_id: String,
    outcome: Option<(Value, bool)>,
}

pub(super) enum Reservation {
    Untracked,
    New(String),
    Reply(CallToolResult),
}

impl KeyboardRequests {
    pub(super) fn reserve(&mut self, action: &Action, current_session: bool) -> Reservation {
        let expected_focus = action.expected_focus_ref();
        let (key, fingerprint) = match action {
            Action::TypeText(text) => {
                let bound_target = text
                    .target_ref
                    .as_ref()
                    .map(|token| (&text.session_id, token));
                (
                    &text.idempotency_key,
                    self.payload_hash.hash_one((
                        "type_text",
                        bound_target,
                        &text.text,
                        expected_focus,
                    )),
                )
            }
            Action::PressKey(press) => (
                &press.idempotency_key,
                self.payload_hash
                    .hash_one(("press_key", press.key.keysym(), expected_focus)),
            ),
            Action::PressShortcut(shortcut) => {
                let chord = match shortcut.chord() {
                    Ok(chord) => chord,
                    Err(error) => return Reservation::Reply(input_error(false, error.to_string())),
                };
                (
                    &shortcut.idempotency_key,
                    self.payload_hash
                        .hash_one(("press_shortcut", chord, expected_focus)),
                )
            }
            _ => return Reservation::Untracked,
        };
        let Some(key) = key else {
            return Reservation::Untracked;
        };
        if !current_session
            && !self.entries.get(key).is_some_and(|entry| {
                entry.session_id == action.session_id() && entry.fingerprint == fingerprint
            })
        {
            return Reservation::Untracked;
        }
        if key.is_empty() || key.len() > MAX_KEY_BYTES || !key.bytes().all(|b| b.is_ascii_graphic())
        {
            return Reservation::Reply(input_error(
                false,
                "The idempotency key must be 1 to 128 printable ASCII characters without spaces.",
            ));
        }
        if let Some(entry) = self.entries.get(key) {
            let result = if entry.fingerprint != fingerprint {
                input_error(
                    false,
                    "This idempotency key belongs to a different keyboard action.",
                )
            } else if let Some((outcome, is_error)) = &entry.outcome {
                if *is_error {
                    CallToolResult::structured_error(outcome.clone())
                } else {
                    CallToolResult::structured(outcome.clone())
                }
            } else {
                input_error(true, "The original keyboard request is still in progress.")
            };
            return Reservation::Reply(result);
        }
        if self.entries.len() >= MAX_REQUESTS_PER_GRANT {
            return Reservation::Reply(input_error(
                false,
                "The keyboard replay history is full. Start a fresh control session.",
            ));
        }
        self.entries.insert(
            key.clone(),
            Entry {
                fingerprint,
                session_id: action.session_id().to_owned(),
                outcome: None,
            },
        );
        Reservation::New(key.clone())
    }

    pub(super) fn complete(&mut self, key: &str, response: &CallToolResult) {
        let Some(outcome) = &response.structured_content else {
            return;
        };
        if outcome["status"] == "rejected_before_dispatch" {
            self.entries.remove(key);
        } else if let Some(entry) = self.entries.get_mut(key) {
            let mut outcome = outcome.clone();
            if let Some(fields) = outcome.as_object_mut() {
                let had_frame = fields.remove("keyboard_frame_id").is_some();
                let had_ref = fields.remove("focused_ref").is_some();
                if had_frame || had_ref {
                    // A replay carries the original delivery result without live focus evidence.
                    fields.insert(
                        "verification".into(),
                        serde_json::json!({"status":"not_attempted"}),
                    );
                    fields.insert(
                        "next_action".into(),
                        "Inspect the focused window if you need current keyboard evidence.".into(),
                    );
                }
            }
            entry.outcome = Some((outcome, response.is_error == Some(true)));
        }
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{Modifier, Shortcut, Text};
    use serde_json::json;

    fn typed(text: &str, key: &str) -> Action {
        Action::TypeText(Text {
            target_ref: None,
            session_id: "grant".into(),
            frame_id: None,
            text: text.into(),
            expected_focus_ref: None,
            idempotency_key: Some(key.into()),
        })
    }

    fn replay_status(requests: &mut KeyboardRequests, action: &Action) -> Value {
        let Reservation::Reply(response) = requests.reserve(action, true) else {
            panic!("a duplicate must never dispatch");
        };
        response.structured_content.unwrap()["status"].clone()
    }

    #[test]
    fn focus_verification_changes_keyboard_replay_identity_and_cannot_replay_live_evidence() {
        let expected = uuid::Uuid::new_v4().to_string();
        let other = uuid::Uuid::new_v4().to_string();
        for (kind, args) in [
            ("TypeText", json!({"text":"one"})),
            ("PressKey", json!({"key":"tab"})),
            ("PressShortcut", json!({"key":"tab","modifiers":["shift"]})),
        ] {
            let request = |expected_focus: Option<&str>, frame: &str| {
                let mut args = args.clone();
                args["session_id"] = json!("grant");
                args["idempotency_key"] = json!("advance");
                args["frame_id"] = json!(frame);
                if let Some(reference) = expected_focus {
                    args["expected_focus_ref"] = json!(reference);
                }
                serde_json::from_value::<Action>(json!({(kind): args})).unwrap()
            };
            let mut requests = KeyboardRequests::default();
            let original = request(Some(&expected), "original-frame");
            assert!(matches!(
                requests.reserve(&original, true),
                Reservation::New(_)
            ));
            let sent = CallToolResult::structured(json!({
                "status": "sent",
                "keyboard_frame_id": "original-evidence",
                "focused_ref": expected,
                "verification": {"status":"verified","control":{"name":"original-label"}},
            }));
            requests.complete("advance", &sent);
            assert!(
                sent.structured_content
                    .unwrap()
                    .get("keyboard_frame_id")
                    .is_some()
            );
            for changed in [None, Some(other.as_str())] {
                assert_eq!(
                    replay_status(&mut requests, &request(changed, "new-frame")),
                    "rejected_before_dispatch"
                );
            }
            let Reservation::Reply(replay) =
                requests.reserve(&request(Some(&expected), "new-frame"), false)
            else {
                panic!("an identical retry must keep its original delivery outcome");
            };
            assert_ne!(replay.is_error, Some(true));
            let fields = replay.structured_content.unwrap();
            assert_eq!(fields["status"], "sent");
            assert!(fields.get("keyboard_frame_id").is_none());
            assert!(fields.get("focused_ref").is_none());
            assert_eq!(fields["verification"], json!({"status":"not_attempted"}));
            assert_eq!(
                fields["next_action"],
                "Inspect the focused window if you need current keyboard evidence."
            );
        }
    }

    #[test]
    fn a_shortcut_retry_uses_the_canonical_chord() {
        use Modifier::{Ctrl, Shift};

        let shortcut = |key: &str, modifiers: Vec<Modifier>| {
            Action::PressShortcut(Shortcut {
                session_id: "grant".into(),
                frame_id: Some("observed".into()),
                key: key.into(),
                modifiers,
                expected_focus_ref: None,
                idempotency_key: Some("chord".into()),
            })
        };
        let mut requests = KeyboardRequests::default();
        assert_eq!(
            replay_status(&mut requests, &shortcut("c", vec![Ctrl, Ctrl])),
            "rejected_before_dispatch"
        );
        assert!(matches!(
            requests.reserve(&shortcut("C", vec![Ctrl, Shift]), true),
            Reservation::New(_)
        ));
        requests.complete(
            "chord",
            &CallToolResult::structured(serde_json::json!({"status":"sent"})),
        );
        assert_eq!(
            replay_status(&mut requests, &shortcut("c", vec![Shift, Ctrl])),
            "sent"
        );
        assert_eq!(
            replay_status(&mut requests, &shortcut("c", vec![Ctrl])),
            "rejected_before_dispatch"
        );
        assert_eq!(
            replay_status(&mut requests, &shortcut("v", vec![Shift, Ctrl])),
            "rejected_before_dispatch"
        );
    }

    #[tokio::test]
    async fn combining_field_reference_and_frame_never_reserves_or_dispatches_input() {
        use crate::desktop::Controller;
        use crate::input::InputPace;
        let controller = Controller::new();
        let lease = controller.begin(InputPace::Immediate).unwrap();
        let Action::TypeText(mut text) = typed("fixture", "request") else {
            unreachable!()
        };
        text.session_id = lease.session_id.clone();
        text.frame_id = Some("frame".into());
        text.target_ref = Some(uuid::Uuid::new_v4().to_string());
        let reply = controller
            .run_input_request(Action::TypeText(text), lease, |_, _| async {
                panic!("invalid evidence dispatched")
            })
            .await;
        assert_eq!(
            reply.structured_content.unwrap()["status"],
            "rejected_before_dispatch"
        );
        assert!(
            controller
                .state
                .lock()
                .unwrap()
                .keyboard_requests
                .entries
                .is_empty()
        );
    }

    #[test]
    fn targeted_replay_is_bound_to_the_original_field_and_grant() {
        fn type_in(field: &str, value: &str) -> Action {
            let Action::TypeText(mut text) = typed(value, "form-entry") else {
                unreachable!()
            };
            text.target_ref = Some(field.into());
            Action::TypeText(text)
        }
        let mut requests = KeyboardRequests::default();
        let original = type_in("field-a", "one");
        assert!(matches!(
            requests.reserve(&original, true),
            Reservation::New(_)
        ));
        assert_eq!(replay_status(&mut requests, &original), "outcome_unknown");
        assert_eq!(
            replay_status(&mut requests, &type_in("field-b", "one")),
            "rejected_before_dispatch"
        );
        requests.complete(
            "form-entry",
            &CallToolResult::structured(
                serde_json::json!({"status":"sent","key_events_confirmed":3}),
            ),
        );
        assert!(matches!(
            requests.reserve(&original, false),
            Reservation::Reply(_)
        ));
        assert_eq!(
            replay_status(&mut requests, &type_in("field-a", "two")),
            "rejected_before_dispatch"
        );
        let Action::TypeText(mut new_token) = type_in("field-a", "one") else {
            unreachable!()
        };
        new_token.session_id = "after-handback".into();
        assert_eq!(
            replay_status(&mut requests, &Action::TypeText(new_token)),
            "rejected_before_dispatch"
        );
        requests.clear();
        assert!(matches!(
            requests.reserve(&original, false),
            Reservation::Untracked
        ));
    }

    #[test]
    fn pending_and_uncertain_requests_are_retained_and_bound_to_the_payload() {
        let mut requests = KeyboardRequests::default();
        let key = "type-message";
        let action = typed("submit", key);
        assert!(matches!(
            requests.reserve(&action, true),
            Reservation::New(_)
        ));
        assert_eq!(replay_status(&mut requests, &action), "outcome_unknown");
        assert_eq!(
            replay_status(&mut requests, &typed("cancel", key)),
            "rejected_before_dispatch"
        );
        requests.complete(key, &input_error(true, "Delivery was uncertain."));
        assert_eq!(replay_status(&mut requests, &action), "outcome_unknown");
        requests.clear();
        assert!(matches!(
            requests.reserve(&action, true),
            Reservation::New(_)
        ));
    }

    #[test]
    fn retired_session_token_can_only_replay_its_recorded_payload() {
        let mut requests = KeyboardRequests::default();
        let action = typed("submit", "saved");
        assert!(matches!(
            requests.reserve(&action, true),
            Reservation::New(_)
        ));
        requests.complete(
            "saved",
            &CallToolResult::structured(serde_json::json!({"status":"sent"})),
        );
        let Reservation::Reply(replayed) = requests.reserve(&action, false) else {
            panic!("the original token and payload should retrieve the saved reply");
        };
        assert_eq!(replayed.structured_content.unwrap()["status"], "sent");
        assert!(matches!(
            requests.reserve(&typed("altered", "saved"), false),
            Reservation::Untracked
        ));
        assert!(matches!(
            requests.reserve(&typed("submit", "new"), false),
            Reservation::Untracked
        ));
        let mut unrelated = action;
        if let Action::TypeText(text) = &mut unrelated {
            text.session_id = "unrelated".into();
        }
        assert!(matches!(
            requests.reserve(&unrelated, false),
            Reservation::Untracked
        ));
    }

    #[test]
    fn a_definite_rejection_allows_the_same_request_to_be_retried() {
        let mut requests = KeyboardRequests::default();
        let key = "type-message";
        let action = typed("submit", key);
        assert!(matches!(
            requests.reserve(&action, true),
            Reservation::New(_)
        ));
        requests.complete(
            key,
            &input_error(false, "Another operation is in progress."),
        );
        assert!(matches!(
            requests.reserve(&action, true),
            Reservation::New(_)
        ));
    }
}
