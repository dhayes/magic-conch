use super::*;
use crate::desktop::bridge::with_scripted_panel;
use base64::{Engine as _, engine::general_purpose::STANDARD};

const SESSION: &str = "0c336443-ad8d-4c0c-ac90-b3e6e2d84489";
const OLD: &str = "86c1bf48-5f03-4a80-b6a1-f9f6ec1666da";
const RECOVERY: &str = "2e7fb1b3-eb1c-4c0f-b588-5fd5fe5efe66";

fn workflow(observe: Option<&str>) -> Workflow {
    serde_json::from_value(json!({
        "session_id":SESSION, "request_id":"coordinate-miss", "observe":observe,
        "window":{"app":"editor"},
        "steps":[{"op":"click_at","x":10,"y":10,"frame_id":OLD}, {"op":"key","key":"enter"}]
    }))
    .unwrap()
}

fn panel_status(recovery: bool) -> CallToolResult {
    CallToolResult::structured(json!({
        "status":"sharing", "session_id":SESSION, "control_state":"agent_ready",
        "supports_input_v2":true, "supports_workflow_v1":true,"supports_pointer_recovery":recovery
    }))
}

fn click_request() -> Value {
    json!({"MoveAndClick":{"session_id":SESSION,"frame_id":OLD,"x":10,"y":10,"verification_region":null}})
}

#[tokio::test]
async fn coordinate_miss_returns_one_existing_frame_and_replays_only_receipts() {
    let encoded = STANDARD.encode(include_bytes!("../../../fixtures/test-editor.png"));
    for observe in [None, Some("screenshot")] {
        let client = WorkflowClient::default();
        let mut failure = CallToolResult::structured_error(json!({
            "status":"rejected_before_dispatch", "input_dispatch":"not_dispatched", "observe_before_retry":true,
            "message":"Target area changed. No pointer input was sent. Inspect the returned image and choose the intended target again before sending input.",
            "recovery_frame":{"session_id":SESSION,"source":"monitor","frame_id":RECOVERY,
                "pointer_eligible":true,"keyboard_eligible":false,"input_eligible":true}
        }));
        failure
            .content
            .push(ContentBlock::image(encoded.clone(), "image/png"));
        let result = with_scripted_panel(
            vec![
                (json!("Status"), panel_status(true)),
                (json!("Status"), panel_status(true)),
                (json!({"InputWithRecovery":click_request()}), failure),
            ],
            client.execute(workflow(observe), CancellationToken::new()),
        )
        .await;
        let fields = result.structured_content.unwrap();
        assert_eq!(fields["status"], "stopped");
        assert_eq!(fields["steps"].as_array().unwrap().len(), 1);
        assert_eq!(fields["observation"]["screenshot"]["frame_id"], RECOVERY);
        let images: Vec<_> = result
            .content
            .iter()
            .filter_map(|block| block.as_image())
            .collect();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].data, encoded);

        let replay = with_scripted_panel(
            vec![],
            client.execute(workflow(observe), CancellationToken::new()),
        )
        .await;
        let saved = replay.structured_content.unwrap();
        assert_eq!(saved["replayed"], true);
        assert_eq!(saved["steps"], fields["steps"]);
        assert!(saved.get("observation").is_none());
        assert!(!saved.to_string().contains(RECOVERY));
        assert!(!saved.to_string().contains("Inspect the returned image"));
        assert!(
            replay
                .content
                .iter()
                .all(|block| block.as_image().is_none())
        );
    }
}

#[tokio::test]
async fn legacy_coordinate_miss_uses_the_requested_observation_and_preserves_guidance() {
    let client = WorkflowClient::default();
    let failure = CallToolResult::structured_error(json!({
        "status":"rejected_before_dispatch", "message":"The target changed. Request a screenshot.",
        "next_action":"Inspect the display."
    }));
    let screenshot = CallToolResult::success(vec![
        ContentBlock::image(
            STANDARD.encode(include_bytes!("../../../fixtures/test-editor.png")),
            "image/png",
        ),
        ContentBlock::text(
            json!({"session_id":SESSION,"frame_id":RECOVERY,"source":"monitor"}).to_string(),
        ),
    ]);
    let result = with_scripted_panel(
        vec![
            (json!("Status"), panel_status(false)),
            (json!("Status"), panel_status(false)),
            (json!({"InputV2":click_request()}), failure),
            (json!("Screenshot"), screenshot),
        ],
        client.execute(workflow(Some("screenshot")), CancellationToken::new()),
    )
    .await;
    let fields = result.structured_content.unwrap();
    assert_eq!(
        fields["steps"][0]["message"],
        "The target changed. Request a screenshot."
    );
    assert_eq!(fields["steps"][0]["next_action"], "Inspect the display.");
    assert_eq!(fields["observation"]["screenshot"]["frame_id"], RECOVERY);
    assert_eq!(
        result
            .content
            .iter()
            .filter(|block| block.as_image().is_some())
            .count(),
        1
    );
}

#[tokio::test]
async fn cancelled_coordinate_sequence_returns_no_frame() {
    let client = WorkflowClient::default();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let result =
        with_scripted_panel(vec![], client.execute(workflow(Some("screenshot")), cancel)).await;
    assert_eq!(result.structured_content.unwrap()["status"], "cancelled");
    assert!(
        result
            .content
            .iter()
            .all(|block| block.as_image().is_none())
    );
}
