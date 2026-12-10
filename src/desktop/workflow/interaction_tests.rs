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
            "supports_workflow_v1":true,"supports_input_v2":true,"keyboard_scope":"shared_display"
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
