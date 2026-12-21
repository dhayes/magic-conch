use rmcp::model::CallToolResult;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{Workflow, WorkflowClient};
use crate::desktop::{bridge::with_scripted_panel, call_input};

const SESSION: &str = "d89b7986-cc6b-47d7-b8f1-ab029ff5309e";
const TOKEN: &str = "87788af2-865b-48c0-bec5-8431b120b676";

fn status() -> (Value, CallToolResult) {
    (
        json!("Status"),
        CallToolResult::structured(json!({
            "status":"sharing","session_id":SESSION,"control_state":"agent_ready",
            "supports_workflow_v1":true,"supports_input_v2":true,"keyboard_scope":"shared_display",
            "supports_expected_focus":true,"supports_keyboard_shortcuts":true
        })),
    )
}

fn wait() -> Workflow {
    serde_json::from_value(json!({
        "request_id":"wait-editor","session_id":SESSION,
        "steps":[{"op":"wait","window":{"app":"editor"}}]
    }))
    .unwrap()
}

fn focused() -> (Value, CallToolResult) {
    (
        json!({"FocusContext":{"session_id":SESSION,"window":{"app":"editor","title_contains":null}}}),
        CallToolResult::structured(json!({"status":"ok","keyboard_frame_id":TOKEN})),
    )
}

#[tokio::test]
async fn control_wait_rejects_an_older_panel_before_a_prefix_can_dispatch() {
    let workflow: Workflow = serde_json::from_value(json!({
        "request_id":"open-and-wait", "session_id":SESSION, "window":{"app":"editor"},
        "steps":[
            {"op":"key","key":"enter"},
            {"op":"wait","window":{"app":"editor"},"control":{"name":"Save","role":"button"}}
        ]
    }))
    .unwrap();
    with_scripted_panel(vec![status()], async {
        let reply = WorkflowClient::default()
            .execute(workflow, CancellationToken::new())
            .await
            .structured_content
            .unwrap();
        assert_eq!(reply["status"], "unsupported");
        assert_eq!(reply["input_dispatch"], "not_dispatched");
        assert_eq!(reply["steps"], json!([]));
    })
    .await;
}

#[tokio::test]
async fn fresh_wait_evidence_serves_an_independent_key_decision_once() {
    let client = WorkflowClient::default();
    let key = json!({"PressKey":{"session_id":SESSION,"key":"enter","frame_id":TOKEN}});
    let exchanges = vec![
        status(),
        focused(),
        status(),
        (
            json!({"InputV2":key}),
            CallToolResult::structured(json!({
                "status":"sent","input_dispatch":"dispatched","key_events_confirmed":1
            })),
        ),
    ];
    with_scripted_panel(exchanges, async {
        let reply = client
            .execute(wait(), CancellationToken::new())
            .await
            .structured_content
            .unwrap();
        assert_eq!(reply["status"], "done");
        assert_eq!(reply["keyboard_frame_id"], TOKEN);
        let key = serde_json::from_value(json!({"PressKey":{
            "session_id":reply["session_id"],"key":"enter","frame_id":reply["keyboard_frame_id"]
        }}))
        .unwrap();
        let sent = call_input(key, std::future::pending())
            .await
            .structured_content
            .unwrap();
        assert_eq!(sent["key_events_confirmed"], 1);

        let replay = client
            .execute(wait(), CancellationToken::new())
            .await
            .structured_content
            .unwrap();
        assert_eq!(replay["replayed"], true);
        assert!(replay.get("keyboard_frame_id").is_none());
        assert!(!replay.to_string().contains(TOKEN));
    })
    .await;
}

#[tokio::test]
async fn explicit_observation_supersedes_terminal_wait_evidence() {
    let mut observation = wait();
    observation.observe = Some(super::Observation::Screenshot);
    let frame = "1b96d719-129b-47e1-a86d-a4b5458855f0";
    let exchanges = vec![
        status(),
        focused(),
        (
            json!("Screenshot"),
            crate::screenshot_result(
                include_bytes!("../../../fixtures/test-editor.png"),
                json!({"session_id":SESSION,"frame_id":frame}),
            ),
        ),
    ];
    let response = with_scripted_panel(
        exchanges,
        WorkflowClient::default().execute(observation, CancellationToken::new()),
    )
    .await;
    let fields = response.structured_content.unwrap();
    assert_eq!(fields["status"], "done");
    assert_eq!(fields["observation_status"], "ok");
    assert_eq!(fields["observation"]["screenshot"]["frame_id"], frame);
    assert!(!fields.to_string().contains(TOKEN));
    assert_eq!(
        response
            .content
            .iter()
            .filter(|b| b.as_image().is_some())
            .count(),
        1
    );
}

#[tokio::test]
async fn implicit_keyboard_actions_never_downgrade_verified_field_evidence() {
    const FIELD: &str = "ebb25398-4601-477b-a171-bff27bed6623";
    const FRAME: &str = "1b96d719-129b-47e1-a86d-a4b5458855f0";
    for (step, command) in [
        (json!({"op":"type","text":"ok"}), "TypeText"),
        (json!({"op":"key","key":"left"}), "PressKey"),
        (
            json!({"op":"shortcut","modifiers":["shift"],"key":"left"}),
            "PressShortcut",
        ),
    ] {
        for echoed in [TOKEN, FRAME] {
            let workflow: Workflow = serde_json::from_value(json!({
                "request_id":"verify-next-field","session_id":SESSION,"window":{"app":"editor"},
                "steps":[
                    {"op":"key","key":"tab","frame_id":FRAME,"expected_focus_ref":FIELD},
                    step
                ]
            }))
            .unwrap();
            let mut exchanges = vec![
                status(),
                status(),
                (
                    json!({"InputV2":{"PressKey":{
                        "session_id":SESSION,"key":"tab","frame_id":FRAME,"expected_focus_ref":FIELD
                    }}}),
                    CallToolResult::structured(json!({
                        "status":"sent","key_events_confirmed":1,"keyboard_frame_id":TOKEN,
                        "focused_ref":FIELD,"verification":{"status":"verified"}
                    })),
                ),
                (
                    json!({"FocusContext":{
                        "session_id":SESSION,"window":{"app":"editor","title_contains":null},
                        "keyboard_frame_id":TOKEN
                    }}),
                    CallToolResult::structured(json!({"status":"ok","keyboard_frame_id":echoed})),
                ),
            ];
            // Legacy panels that return a window-only token must see no second input.
            if echoed == TOKEN {
                let mut args = step.clone();
                args.as_object_mut().unwrap().remove("op");
                args["frame_id"] = json!(TOKEN);
                args["session_id"] = json!(SESSION);
                exchanges.push(status());
                exchanges.push((
                    json!({"InputV2":{(command):args}}),
                    CallToolResult::structured(json!({"status":"sent","key_events_confirmed":1})),
                ));
            }
            let result = with_scripted_panel(
                exchanges,
                WorkflowClient::default().execute(workflow, CancellationToken::new()),
            )
            .await;
            let receipt = result.structured_content.unwrap();
            if echoed == TOKEN {
                assert_eq!(receipt["status"], "done");
            } else {
                assert_eq!(receipt["status"], "stopped");
                assert_eq!(receipt["steps"][1]["reason_code"], "unconfirmed_focus");
            }
        }
    }
}

#[test]
fn preflight_rejects_stale_frames_for_every_frame_based_action() {
    for mut step in [
        json!({"op":"key","key":"tab"}),
        json!({"op":"shortcut","key":"c","modifiers":["ctrl"]}),
        json!({"op":"type","text":"ø"}),
        json!({"op":"click_at","x":1,"y":2}),
        json!({"op":"drag","start":{"x":1,"y":2},"end":{"x":5,"y":8}}),
    ] {
        for (prefix, consumes) in [
            (json!({"op":"wait","window":{"app":"editor"}}), false),
            (
                json!({"op":"check","target_ref":TOKEN,"checked":true}),
                false,
            ),
            (json!({"op":"key","key":"tab"}), true),
            (json!({"op":"click_at","frame_id":TOKEN,"x":3,"y":5}), true),
        ] {
            for frame in [TOKEN, "malformed"] {
                step["frame_id"] = json!(frame);
                let batch: Workflow = serde_json::from_value(json!({
                    "request_id":"check-frames","window":{"app":"editor"},"steps":[prefix,step]
                }))
                .unwrap();
                assert_eq!(batch.validate().is_ok(), !consumes && frame == TOKEN);
            }
        }
    }
}

#[tokio::test]
async fn context_keeps_capabilities_and_preferences_even_with_partial_native_evidence() {
    let request: Workflow = serde_json::from_value(json!({
        "request_id":"inspect","observe":"context","steps":[]
    }))
    .unwrap();
    let exchanges = vec![
        status(),
        (
            json!({"InspectDesktop":{"session_id":SESSION}}),
            CallToolResult::structured(json!({"status":"ok","session_id":SESSION})),
        ),
        (
            json!({"InspectWindow":{"session_id":SESSION,"request":{},"exact":null}}),
            CallToolResult::structured_error(
                json!({"status":"unavailable","reason":"no provider"}),
            ),
        ),
        (
            json!("Status"),
            CallToolResult::structured(json!({
                "status":"sharing","session_id":SESSION,"emulate_human_navigation":true,
                "keyboard_scope":"shared_display","fresh_observation_required":true,
                "supports_drag":false,"navigation_guidance":"Choose a route."
            })),
        ),
    ];
    let reply = with_scripted_panel(
        exchanges,
        WorkflowClient::default().execute(request, CancellationToken::new()),
    )
    .await;
    let fields = reply.structured_content.unwrap();
    assert_eq!(fields["status"], "done");
    assert_eq!(fields["observation_status"], "partial");
    let sharing = &fields["observation"]["sharing"];
    assert_eq!(sharing["keyboard_scope"], "shared_display");
    assert_eq!(sharing["emulate_human_navigation"], true);
    assert_eq!(sharing["fresh_observation_required"], true);
    assert_eq!(sharing["supports_drag"], false);
    assert!(sharing.get("navigation_guidance").is_none());
}

#[tokio::test]
async fn actionable_read_does_not_capture_a_different_grant() {
    let request: Workflow = serde_json::from_value(json!({
        "request_id":"find","observe":"actionable","observe_query":"送信","steps":[]
    }))
    .unwrap();
    let exchanges = vec![
        status(),
        (
            json!({"InspectWindow":{"session_id":SESSION,"request":{"query":"送信"},"exact":null}}),
            CallToolResult::structured(json!({
                "status":"ok","session_id":"another-grant","nodes":[{"name":"private"}]
            })),
        ),
    ];
    let reply = with_scripted_panel(
        exchanges,
        WorkflowClient::default().execute(request, CancellationToken::new()),
    )
    .await;
    let fields = reply.structured_content.unwrap();
    assert_eq!(fields["observation_status"], "session_changed");
    assert!(!fields.to_string().contains("private"));
    assert!(reply.content.iter().all(|block| block.as_image().is_none()));
}

#[tokio::test]
async fn unsupported_document_scope_rejects_the_entire_sequence() {
    let request: Workflow = serde_json::from_value(json!({
        "request_id":"read-after-key","observe":"document",
        "steps":[{"op":"key","key":"enter","frame_id":TOKEN}]
    }))
    .unwrap();
    let reply = with_scripted_panel(
        vec![status()],
        WorkflowClient::default().execute(request, CancellationToken::new()),
    )
    .await;
    let fields = reply.structured_content.unwrap();
    assert_eq!(fields["status"], "unsupported");
    assert_eq!(fields["input_dispatch"], "not_dispatched");
}

#[tokio::test]
async fn receipt_excludes_images_from_a_replacement_grant() {
    let request: Workflow = serde_json::from_value(json!({
        "request_id":"observe","observe":"screenshot","steps":[]
    }))
    .unwrap();
    let image = crate::screenshot_result(
        b"unrelated pixels",
        json!({"session_id":"other","frame_id":"private"}),
    );
    let reply = with_scripted_panel(
        vec![status(), (json!("Screenshot"), image)],
        WorkflowClient::default().execute(request, CancellationToken::new()),
    )
    .await;
    let fields = reply.structured_content.unwrap();
    assert_eq!(fields["observation_status"], "session_changed");
    assert!(!fields.to_string().contains("private"));
    assert!(reply.content.iter().all(|block| block.as_image().is_none()));
}
