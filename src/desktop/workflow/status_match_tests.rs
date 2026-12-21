use super::*;
use crate::desktop::bridge::with_scripted_panel;

const SESSION: &str = "d89b7986-cc6b-47d7-b8f1-ab029ff5309e";
const FRAME: &str = "87788af2-865b-48c0-bec5-8431b120b676";

fn workflow(steps: Value) -> Workflow {
    serde_json::from_value(json!({"request_id":"verify-save", "session_id":SESSION,
        "observe":"status_match", "observe_query":"Saved", "steps":steps}))
    .unwrap()
}

fn status(capability: Option<bool>, view_only: bool) -> (Value, CallToolResult) {
    let mut fields = json!({"status":"sharing", "session_id":SESSION,"keyboard_scope":"shared_display",
        "control_state": if view_only {"view_only"} else {"agent_ready"},
        "supports_workflow_v1":!view_only, "supports_input_v2":!view_only});
    if let Some(value) = capability {
        fields["supports_status_match"] = json!(value);
    }
    (json!("Status"), CallToolResult::structured(fields))
}

fn inspection() -> Value {
    json!({"InspectWindow":{"session_id":SESSION, "request":{"query":"Saved","match_status":true}, "exact":null}})
}

#[tokio::test]
async fn old_panels_receive_no_status_match_request_or_input() {
    let steps = json!([{"op":"key", "key":"enter", "frame_id":FRAME}]);
    for capability in [None, Some(false)] {
        let reply = with_scripted_panel(
            vec![status(capability, false)],
            WorkflowClient::default().execute(workflow(steps.clone()), CancellationToken::new()),
        )
        .await;
        let fields = reply.structured_content.unwrap();
        assert_eq!(fields["status"], "unsupported");
        assert_eq!(fields["input_dispatch"], "not_dispatched");
    }
    for query in [None, Some("   ".to_string())] {
        let mut batch = workflow(steps.clone());
        batch.observe_query = query;
        let reply = with_scripted_panel(
            vec![],
            WorkflowClient::default().execute(batch, CancellationToken::new()),
        )
        .await;
        assert_eq!(
            reply.structured_content.unwrap()["status"],
            "invalid_request"
        );
    }
}

#[tokio::test]
async fn status_observation_preserves_partial_coverage_and_checks_grant() {
    for session in [SESSION, "different-grant"] {
        let fields = json!({"status":"ok", "source":"accessibility", "session_id":session,
            "scope":"focused_shared_window", "status_matches":[],"coverage":"partial", "partial_reason":"search_limit"});
        let reply = with_scripted_panel(
            vec![
                status(Some(true), true),
                (inspection(), CallToolResult::structured(fields.clone())),
            ],
            WorkflowClient::default().execute(workflow(json!([])), CancellationToken::new()),
        )
        .await;
        let result = reply.structured_content.unwrap();
        assert_eq!(result["status"], "done");
        if session == SESSION {
            assert_eq!(result["observation_status"], "partial");
            assert_eq!(result["observation"]["window"], fields);
        } else {
            assert_eq!(result["observation_status"], "session_changed");
            assert_eq!(
                result["observation"]["window"],
                json!({"status":"session_changed"})
            );
        }
        assert!(reply.content.iter().all(|block| block.as_image().is_none()));
    }
}

#[tokio::test]
async fn status_observation_drops_errors_from_another_grant_and_preserves_untagged_diagnostics() {
    let diagnostic = json!({"status":"unavailable", "reason":"No accessible status bar"});
    let other = json!({"status":"unavailable", "session_id":"different-grant",
        "reason":"different window detail", "status_matches":[{"name":"other grant message"}]});
    for (fields, expected) in [
        (other, json!({"status":"session_changed"})),
        (diagnostic.clone(), diagnostic),
    ] {
        let reply = with_scripted_panel(
            vec![
                status(Some(true), true),
                (inspection(), CallToolResult::structured_error(fields)),
            ],
            WorkflowClient::default().execute(workflow(json!([])), CancellationToken::new()),
        )
        .await;
        assert_eq!(
            reply.structured_content.unwrap()["observation"]["window"],
            expected
        );
        assert!(reply.content.iter().all(|block| block.as_image().is_none()));
    }
}

#[tokio::test]
async fn explicit_control_interruption_stops_further_steps_and_observation_without_guidance() {
    let step = json!({"op":"key", "key":"enter", "frame_id":FRAME});
    for state in ["user_active", "stopped"] {
        let batch = workflow(json!([step, {"op":"wait","window":{"app":"editor"}}]));
        let reply = with_scripted_panel(vec![status(Some(true), false), status(Some(true), false),
            (json!({"InputV2":{"PressKey":{"session_id":SESSION,"key":"enter","frame_id":FRAME}}}),
             CallToolResult::structured(json!({"status":"sent", "key_events_confirmed":1,"control_state":state})))],
            WorkflowClient::default().execute(batch, CancellationToken::new())
        ).await;
        let fields = reply.structured_content.unwrap();
        assert_eq!(fields["status"], "stopped");
        assert_eq!(fields["steps"].as_array().unwrap().len(), 1);
        assert_eq!(fields["steps"][0]["key_events_confirmed"], 1);
        assert!(fields.get("observation").is_none());
    }
}

#[tokio::test]
async fn status_match_after_input_is_not_replayed() {
    let steps = json!([{"op":"key", "key":"enter", "frame_id":FRAME}]);
    let observation = json!({"status":"ok", "source":"accessibility", "session_id":SESSION,
        "scope":"focused_shared_window","status_matches":[{"scope":"status_bar","name":"Saved"}], "coverage":"first_match"});
    let client = WorkflowClient::default();
    let exchanges = vec![
        status(Some(true), false),
        status(Some(true), false),
        (
            json!({"InputV2":{"PressKey":{"session_id":SESSION,"key":"enter","frame_id":FRAME}}}),
            CallToolResult::structured(json!({"status":"sent","key_events_confirmed":1})),
        ),
        (
            inspection(),
            CallToolResult::structured(observation.clone()),
        ),
    ];
    let reply = with_scripted_panel(
        exchanges,
        client.execute(workflow(steps.clone()), CancellationToken::new()),
    )
    .await;
    assert_eq!(
        reply.structured_content.unwrap()["observation"]["window"],
        observation
    );
    assert!(reply.content.iter().all(|block| block.as_image().is_none()));
    let replay = with_scripted_panel(
        vec![],
        client.execute(workflow(steps), CancellationToken::new()),
    )
    .await;
    let receipt = replay.structured_content.unwrap();
    assert_eq!(receipt["replayed"], true);
    assert!(receipt.get("observation").is_none());
    assert!(receipt.get("keyboard_frame_id").is_none());
}
