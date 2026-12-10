use super::super::{NEW_TAB_BUTTON, Session};
use super::*;
use crate::desktop::accessibility::enable_desktop;

impl Adapter {
    async fn wait_semantic_state(
        &mut self,
        node: &Value,
        state: &str,
        expected: bool,
    ) -> Result<()> {
        timeout(WAIT, async {
            loop {
                let view = self
                    .tool("inspect_window", json!({"within_ref":node["ref"]}))
                    .await?;
                if view["structuredContent"]["nodes"][0][state].as_bool() == Some(expected) {
                    return Ok::<_, anyhow::Error>(());
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .with_context(|| format!("Firefox did not expose {state}={expected}"))?
    }
}

async fn open_semantic_form() -> Result<(
    FirefoxFixture,
    mpsc::UnboundedReceiver<String>,
    Arc<Sharing>,
)> {
    let runtime = private_browser_runtime()?;
    enable_desktop().await.map_err(anyhow::Error::msg)?;
    let (observed, updates) = mpsc::unbounded_channel();
    let fixture = Router::new()
        .route(
            "/",
            get(|| async { Html(include_str!("../../../../fixtures/semantic-form.html")) }),
        )
        .route(
            "/observed",
            post(move |body: String| async move {
                let _ = observed.send(body);
                StatusCode::NO_CONTENT
            }),
        );
    let firefox = FirefoxFixture::start(&runtime, fixture, "Semantic form fixture", true).await?;
    let screen = &firefox.x11.setup().roots[firefox.screen];
    let sharing = Sharing::open_virtual(
        Geometry {
            x: 0,
            y: 0,
            width: i32::from(screen.width_in_pixels),
            height: i32::from(screen.height_in_pixels),
        },
        true,
    )
    .await?;
    Ok((firefox, updates, Arc::new(sharing)))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Firefox, Xvfb, a private runtime directory and the built desktop MCP executable"]
async fn desktop_steps_firefox_form_over_stdio() -> Result<()> {
    use std::sync::atomic::Ordering;

    fn node<'a>(nodes: &'a [Value], name: &str) -> Result<&'a Value> {
        nodes
            .iter()
            .find(|node| node["name"] == name)
            .with_context(|| format!("Missing fixture control {name}"))
    }

    let (mut firefox, mut updates, sharing) = open_semantic_form().await?;
    let (controller, lease) = share_browser_fixture(sharing)?;
    controller.activity(lease.generation, "idle");
    let mut adapter = Adapter::start().await?;
    let counts = || {
        (
            crate::observation::CAPTURE_CALLS.load(Ordering::Relaxed),
            crate::observation::MODEL_CALLS.load(Ordering::Relaxed),
        )
    };
    let before = counts();

    let context = timeout(Duration::from_secs(12), async {
        loop {
            let reply = adapter
                .tool(
                    "desktop_steps",
                    json!({"request_id":"initial-context","steps":[],"observe":"context"}),
                )
                .await?;
            let data = &reply["structuredContent"];
            assert_eq!(data["status"], "done", "{data}");
            if data["observation"]["window"]["nodes"]
                .as_array()
                .is_some_and(|nodes| {
                    node(nodes, "Kontaktadresse").is_ok()
                        && node(nodes, "Nachrichten erhalten").is_ok()
                })
            {
                return Ok::<_, anyhow::Error>(data.clone());
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("Firefox did not expose the fixture through desktop_steps context")??;
    assert_eq!(
        context["observation"]["sharing"]["supports_workflow_v1"],
        true
    );
    assert_eq!(
        context["observation"]["sharing"]["supports_workflow_control_wait"],
        true
    );
    assert_eq!(
        context["observation"]["sharing"]["control_state"],
        "agent_ready"
    );
    assert_eq!(
        context["observation"]["sharing"]["supports_reference_click"],
        true
    );
    assert_eq!(
        context["observation"]["sharing"]["supports_targeted_typing"],
        true
    );
    assert!(
        context["observation"]["next_action"]
            .as_str()
            .unwrap()
            .starts_with("Use these controls for this app")
    );
    let inspected_window = &context["observation"]["window"];
    assert!(inspected_window["keyboard_frame_id"].is_string());
    assert!(
        inspected_window["keyboard_guidance"]
            .as_str()
            .unwrap()
            .contains("declare the intended window in desktop_steps")
    );
    let session = &context["session_id"];
    let controls = context["observation"]["window"]["nodes"]
        .as_array()
        .context("missing controls")?;
    let contact = &node(controls, "Kontaktadresse")?["ref"];
    let checkbox = &node(controls, "Nachrichten erhalten")?["ref"];
    let window = json!({"title_contains":"SEMANTIC FORM fixture"});
    let args = json!({
        "session_id": session,
        "request_id": "fill-form-once",
        "wait_for": window,
        "observe": "window",
        "steps": [
            {"op":"click", "target_ref":contact, "expected_focus_ref":contact},
            {"op":"type", "target_ref":contact, "text":"a@b.de"},
            {"op":"check", "target_ref":checkbox, "checked":true}
        ]
    });
    let sent = adapter.tool("desktop_steps", args.clone()).await?;
    let sent = &sent["structuredContent"];
    assert_eq!(sent["status"], "done", "{sent}");
    assert_eq!(sent["steps"].as_array().map(Vec::len), Some(3), "{sent}");
    assert_eq!(
        sent["steps"][0]["verification_status"], "verified",
        "{sent}"
    );
    assert_eq!(sent["steps"][1]["key_events_confirmed"], 6, "{sent}");
    assert_eq!(sent["steps"][2]["checked"], true, "{sent}");
    let replayed = adapter.tool("desktop_steps", args).await?;
    let replayed = &replayed["structuredContent"];
    assert_eq!(replayed["replayed"], true, "{replayed}");
    assert_eq!(replayed["steps"], sent["steps"], "{replayed}");
    assert!(replayed.get("observation").is_none(), "{replayed}");

    let controls = sent["observation"]["window"]["nodes"]
        .as_array()
        .context("missing follow-up controls")?;
    let remove = |group| -> Result<&Value> {
        let parent = &node(controls, group)?["ref"];
        controls
            .iter()
            .find(|item| item["name"] == "Entfernen" && item.get("parent") == Some(parent))
            .with_context(|| format!("Missing fixture Remove in {group}"))
    };
    let args = json!({
        "session_id": session,
        "request_id": "stop-at-stale-reference",
        "steps": [
            {"op":"click", "target_ref":remove("Arbeit")?["ref"]},
            {"op":"click", "target_ref":"00000000-0000-0000-0000-000000000000"},
            {"op":"click", "target_ref":remove("Privat")?["ref"]}
        ]
    });
    let stopped = adapter.tool_reply("desktop_steps", args.clone()).await?;
    assert_eq!(stopped["isError"], true, "{stopped}");
    let stopped = &stopped["structuredContent"];
    assert_eq!(stopped["status"], "stopped", "{stopped}");
    assert_eq!(
        stopped["steps"].as_array().map(Vec::len),
        Some(2),
        "{stopped}"
    );
    assert_eq!(
        stopped["steps"][0]["input_dispatch"], "dispatched",
        "{stopped}"
    );
    assert_eq!(stopped["steps"][1]["status"], "stale_ref", "{stopped}");
    assert_eq!(
        stopped["steps"][1]["input_dispatch"], "not_dispatched",
        "{stopped}"
    );
    let replayed = adapter.tool_reply("desktop_steps", args).await?;
    let replayed = &replayed["structuredContent"];
    assert_eq!(replayed["status"], "stopped", "{replayed}");
    assert_eq!(replayed["replayed"], true, "{replayed}");
    assert_eq!(replayed["steps"], stopped["steps"], "{replayed}");

    for (name, expected) in [("Offline", "timed_out"), ("Entfernen", "ambiguous")] {
        let reply = adapter.tool_reply("desktop_steps", json!({
            "session_id":session,"request_id":format!("wait-for-{name}"),
            "steps":[
                {"op":"wait","window":window,"control":{"name":name,"role":"button"},"timeout_ms":1000},
                {"op":"key","key":"enter"}
            ]
        })).await?;
        let receipt = &reply["structuredContent"];
        assert_eq!(receipt["status"], "stopped", "{receipt}");
        assert_eq!(receipt["steps"].as_array().unwrap().len(), 1);
        assert_eq!(receipt["steps"][0]["status"], expected, "{receipt}");
        assert!(receipt["steps"][0]["elapsed_ms"].is_u64());
    }

    // The final focus event reports field values and click counts after both replays.
    let ready = adapter
        .tool(
            "desktop_steps",
            json!({
                "session_id": session,
                "request_id": "focus-sibling-after-replay",
                "steps": [
                    {"op":"wait", "window":window, "control":{"name":"Zweitadresse", "role":"text_field"}},
                    {"op":"click", "control":{"name":"Zweitadresse", "role":"text_field"}}
                ]
            }),
        )
        .await?;
    assert_eq!(ready["structuredContent"]["steps"][0]["status"], "ok");
    assert_eq!(ready["structuredContent"]["steps"][1]["status"], "sent");
    let final_state = timeout(WAIT, async {
        while let Some(body) = updates.recv().await {
            let state: Value = serde_json::from_str(&body)?;
            if state["focused"] == "sibling" {
                return Ok::<_, anyhow::Error>(state);
            }
        }
        anyhow::bail!("Fixture stopped reporting")
    })
    .await
    .context("Fixture did not report final field state")??;
    assert_eq!(final_state["contact"], "a@b.de", "{final_state}");
    assert_eq!(final_state["sibling"], "", "{final_state}");
    assert_eq!(final_state["checked"], true, "{final_state}");
    assert_eq!(final_state["checks"], 1, "{final_state}");
    assert_eq!(final_state["Arbeit"], 1, "{final_state}");
    assert_eq!(final_state["Privat"], 0, "{final_state}");
    assert_eq!(counts(), before);

    let actionable = |request_id, query| {
        json!({
            "request_id":request_id, "session_id":session, "steps":[],
            "observe":"actionable", "observe_query":query,
        })
    };
    let match_reply = adapter
        .tool("desktop_steps", actionable("known-field", "Kontaktadresse"))
        .await?;
    assert!(
        match_reply["structuredContent"]["observation"]["window"]["nodes"]
            .as_array()
            .is_some_and(|nodes| node(nodes, "Kontaktadresse").is_ok())
    );
    assert_eq!(counts(), before);
    let fallback = adapter
        .tool(
            "desktop_steps",
            actionable("missing-field", "missing-fixture-control"),
        )
        .await?;
    let observation = &fallback["structuredContent"]["observation"];
    assert!(observation["screenshot"]["frame_id"].is_string());
    assert_eq!(
        observation["screenshot"]["named_control_guidance"],
        observation["next_action"]
    );
    assert!(observation["next_action"].as_str().is_some_and(|guidance| {
        guidance.contains("Group the next known actions with desktop_steps")
    }));
    assert!(fallback["content"].as_array().is_some_and(|blocks| {
        blocks
            .iter()
            .filter(|block| block["type"] == "image")
            .count()
            == 1
    }));
    assert_eq!(counts(), (before.0 + 1, before.1));
    let resumed = adapter
        .tool(
            "desktop_steps",
            json!({
                "request_id":"resume-after-pixels","session_id":session,
                "steps":[{"op":"check","target_ref":checkbox,"checked":true}],"observe":"window",
            }),
        )
        .await?;
    assert_eq!(
        resumed["structuredContent"]["steps"][0]["status"],
        "already_satisfied"
    );
    assert_eq!(
        resumed["structuredContent"]["observation"]["window"]["status"],
        "ok"
    );
    assert_eq!(counts(), (before.0 + 1, before.1));
    let started = tokio::time::Instant::now();
    let settled = adapter.tool("desktop_steps", json!({
        "request_id":"settled-image","session_id":session,"steps":[],"observe":"delayed_screenshot",
    })).await?;
    assert!(started.elapsed() >= Duration::from_millis(180));
    assert!(settled["structuredContent"]["observation"]["screenshot"]["frame_id"].is_string());
    assert_eq!(counts(), (before.0 + 2, before.1));

    let moved = adapter
        .tool(
            "move_pointer",
            json!({
                "session_id":session,
                "frame_id":settled["structuredContent"]["observation"]["screenshot"]["frame_id"],
                "x":300,"y":240,
            }),
        )
        .await?;
    assert_eq!(moved["structuredContent"]["status"], "sent");
    assert_eq!(
        moved["structuredContent"]["tool_guidance"],
        observation["next_action"]
    );

    controller.revoke(Some(lease.generation), "Finished desktop workflow fixture");
    adapter.finish().await?;
    firefox.browser.kill().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Firefox, Xvfb, a private runtime directory and the built desktop MCP executable"]
async fn semantic_firefox_form_over_stdio() -> Result<()> {
    let (mut firefox, mut updates, sharing) = open_semantic_form().await?;
    let (controller, lease) = share_browser_fixture(sharing.clone())?;
    controller.activity(lease.generation, "idle");
    let mut adapter = Adapter::start().await?;
    let capture_count =
        || crate::observation::CAPTURE_CALLS.load(std::sync::atomic::Ordering::Relaxed);
    let model_count = || crate::observation::MODEL_CALLS.load(std::sync::atomic::Ordering::Relaxed);
    let initial_calls = (capture_count(), model_count());
    let started = tokio::time::Instant::now();
    let view = timeout(Duration::from_secs(12), async {
        loop {
            let reply = adapter.tool_reply("inspect_window", json!({})).await?;
            let data = &reply["structuredContent"];
            if data["nodes"].as_array().is_some_and(|nodes| {
                [
                    "Arbeit",
                    "Privat",
                    "Kontaktadresse",
                    "Zweitadresse",
                    "Nachrichten erhalten",
                    "Details",
                    "Liste",
                    "Karte",
                ]
                .iter()
                .all(|expected| nodes.iter().any(|n| n["name"].as_str() == Some(expected)))
                    && nodes
                        .iter()
                        .filter(|n| n["name"] == "Entfernen" && n["parent"].is_string())
                        .count()
                        == 2
            }) {
                break Ok::<_, anyhow::Error>(data.clone());
            }
            ensure!(
                data["status"] == "unavailable" || data["status"] == "ok",
                "Unexpected inspection: {data}"
            );
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("Firefox did not expose both rows and their buttons through its overview")??;
    ensure!(!view.to_string().contains("protected-field-sentinel"));
    let session = &view["session_id"];
    let rows = view["nodes"].as_array().context("missing controls")?;
    let find = |name| -> Result<&Value> {
        rows.iter()
            .find(|row| row["name"] == name)
            .with_context(|| format!("Missing synthetic form control {name} in overview: {view}"))
    };
    let toolbar = adapter
        .tool("inspect_window", json!({"query":"new tab"}))
        .await?;
    ensure!(
        toolbar["structuredContent"]["nodes"]
            .as_array()
            .is_some_and(|nodes| nodes
                .iter()
                .any(|n| n["role"] == "button" && n["name"] == NEW_TAB_BUTTON)),
        "Firefox new-tab toolbar control missing from discovery: {}",
        toolbar["structuredContent"]
    );
    for (name, role, expected) in [
        ("Details", "button", "click"),
        ("Entfernen", "button", "ambiguous_target"),
        ("Offline", "button", "disabled"),
    ] {
        let response = adapter
            .tool(
                "desktop_action",
                json!({"session_id":session,"control":{"name":name,"role":role}}),
            )
            .await?;
        let data = &response["structuredContent"];
        assert_eq!(data["executed"], false);
        let resolution = &data["resolution"];
        if expected == "click" {
            assert!(resolution["target_ref"].is_string(), "{resolution}");
        } else {
            assert_eq!(resolution["reason"], expected, "{resolution}");
        }
    }
    let work = &find("Arbeit")?["ref"];
    let advice = adapter.tool_reply("suggest_window_control", json!({
        "session_id": session, "within_ref": work, "role": "button", "task": "Use Entfernen in the Work row.",
        "visible_label": "Entfernen"
    })).await?;
    ensure!(advice["isError"] != true, "{advice}");
    let advice = &advice["structuredContent"];
    assert_eq!(advice["scope"]["name"], "Arbeit", "{advice}");
    assert_eq!(advice["eligible_for_input"], false);
    let candidates = advice["candidates"]
        .as_array()
        .context("missing scoped candidates")?;
    assert_eq!(candidates.len(), 1, "{advice}");
    assert_eq!(candidates[0]["name"], "Entfernen");
    assert_eq!(
        advice["label_evidence"]["matches"][0]["source"],
        "accessibility"
    );
    assert_eq!(advice["label_evidence"]["ocr_attempted"], false);
    assert!(candidates[0].get("ref").is_none());
    assert!(advice.get("keyboard_frame_id").is_none());
    assert_eq!(advice["model_status"], "preview_not_requested");
    let remove = rows
        .iter()
        .find(|n| n["name"] == "Entfernen" && n.get("parent") == Some(work))
        .context("missing Remove in Work")?;
    let mut second_client = Adapter::start().await?;
    let personal = second_client
        .tool(
            "inspect_window",
            json!({"within_ref":find("Privat")?["ref"]}),
        )
        .await?;
    ensure!(
        personal["structuredContent"]["nodes"]
            .as_array()
            .is_some_and(|nodes| nodes
                .iter()
                .any(|n| n["name"] == "Entfernen" && n["ref"] != remove["ref"]))
    );
    second_client.finish().await?;
    let observed = adapter
        .tool(
            "inspect_window",
            json!({"query":"Kontaktadresse","session_id":session}),
        )
        .await?;
    let token = observed["structuredContent"]["keyboard_frame_id"]
        .as_str()
        .context("missing keyboard evidence")?;
    let key = json!({"session_id":session,"frame_id":token,"key":"escape"});
    let sent = adapter.tool("press_key", key.clone()).await?;
    assert_eq!(sent["structuredContent"]["status"], "sent");
    let consumed = adapter.tool_reply("press_key", key).await?;
    assert_eq!(
        consumed["structuredContent"]["status"],
        "rejected_before_dispatch"
    );
    let click = |node: &Value| json!({"session_id":session,"target_ref":node["ref"]});
    // Resolve a duplicate name in two public MCP calls. No extra inspection
    // or screenshot separates the rejected request from the chosen click.
    let ambiguous = adapter
        .tool_reply(
            "click_accessible",
            json!({
                "session_id": session, "control": {"name": "Entfernen", "role": "button"}
            }),
        )
        .await?;
    let fields = &ambiguous["structuredContent"];
    assert_eq!(ambiguous["isError"], true, "{ambiguous}");
    assert_eq!(fields["status"], "ambiguous");
    assert_eq!(fields["input_dispatch"], "not_dispatched");
    assert_eq!(fields["pointer_motion"], "not_dispatched");
    let candidates = fields["candidates"]
        .as_array()
        .context("missing verified choices")?;
    assert_eq!(candidates.len(), 2);
    let mut work_choice = None;
    for group in ["Arbeit", "Privat"] {
        let candidate = candidates
            .iter()
            .find(|candidate| {
                candidate["groups"]
                    .as_array()
                    .is_some_and(|groups| groups.iter().any(|name| name == group))
            })
            .with_context(|| format!("missing {group} choice: {fields}"))?;
        assert_eq!(candidate["name"], "Entfernen");
        assert_eq!(candidate["role"], "button");
        assert_eq!(candidate["enabled"], true);
        assert!(
            candidate["ref"]
                .as_str()
                .is_some_and(crate::input::valid_reference)
        );
        if group == "Arbeit" {
            work_choice = Some(candidate);
        }
    }
    let reply = adapter
        .tool("click_accessible", click(work_choice.unwrap()))
        .await?;
    assert_eq!(reply["structuredContent"]["input_dispatch"], "dispatched");
    let checkbox = find("Nachrichten erhalten")?;
    assert_eq!(checkbox["checked"], false);
    let mut transition = click(checkbox);
    transition["transition"] = json!({"from":{"checked":false},"to":{"checked":true}});
    let checked = adapter.tool("click_accessible", transition.clone()).await?;
    assert_eq!(checked["structuredContent"]["input_dispatch"], "dispatched");
    let checked = adapter.tool("click_accessible", transition).await?;
    assert_eq!(checked["structuredContent"]["status"], "already_satisfied");
    let field = find("Kontaktadresse")?;
    let mut focus_field = click(field);
    focus_field["expected_focus_ref"] = field["ref"].clone();
    let focused = adapter.tool("click_accessible", focus_field).await?;
    assert_eq!(focused["structuredContent"]["focused_ref"], field["ref"]);
    assert_eq!(
        focused["structuredContent"]["verification"]["status"],
        "verified"
    );
    let args = json!({"session_id":session,"target_ref":field["ref"],"text":"a@b.de","idempotency_key":"contact-once","expected_focus_ref":field["ref"]});
    let first = adapter.tool("type_text", args.clone()).await?;
    let replay = adapter.tool("type_text", args).await?;
    assert_eq!(first["structuredContent"]["key_events_confirmed"], 6);
    assert_eq!(replay["structuredContent"]["key_events_confirmed"], 6);
    let first = &first["structuredContent"];
    assert_eq!(first["verification"]["status"], "verified");
    assert!(first["keyboard_frame_id"].is_string());
    assert!(
        replay["structuredContent"]
            .get("keyboard_frame_id")
            .is_none()
    );
    assert!(replay["structuredContent"].get("focused_ref").is_none());
    let no_focus_change = adapter
        .tool(
            "press_key",
            json!({
                "session_id":session, "frame_id": first["keyboard_frame_id"], "key":"left",
                "expected_focus_ref":find("Zweitadresse")?["ref"],
            }),
        )
        .await?;
    let no_focus_change = &no_focus_change["structuredContent"];
    assert_eq!(no_focus_change["status"], "sent");
    assert_eq!(no_focus_change["verification"]["status"], "timed_out");
    assert_eq!(no_focus_change["key_events_confirmed"], 1);
    assert_eq!(no_focus_change["observe_before_retry"], true);
    assert!(no_focus_change.get("keyboard_frame_id").is_none());
    // Inspect the fixture after all actions including replay. A blur-triggered
    // click on the second field reports the first field's final value.
    adapter
        .tool("click_accessible", click(find("Zweitadresse")?))
        .await?;
    timeout(WAIT, async {
        while let Some(body) = updates.recv().await {
            let state: Value = serde_json::from_str(&body)?;
            if state["focused"] == "sibling" {
                assert_eq!(state["Arbeit"], 1);
                assert_eq!(state["Privat"], 0);
                assert_eq!(state["checked"], true);
                assert_eq!(state["checks"], 1);
                assert_eq!(state["contact"], "a@b.de");
                assert_eq!(state["sibling"], "");
                return Ok::<_, anyhow::Error>(());
            }
        }
        anyhow::bail!("Fixture stopped reporting")
    })
    .await
    .context("Fixture did not observe final field focus")??;
    adapter.wait_semantic_state(field, "focused", false).await?;
    adapter
        .wait_semantic_state(find("Zweitadresse")?, "focused", true)
        .await?;
    for expected in [true, false] {
        adapter
            .tool("click_accessible", click(find("Details")?))
            .await?;
        adapter
            .wait_semantic_state(find("Details")?, "expanded", expected)
            .await?;
    }
    let list = find("Liste")?;
    let map = find("Karte")?;
    assert_eq!(list["selected"], true);
    assert_eq!(map["selected"], false);
    let mut map_click = click(map);
    map_click["expected_focus_ref"] = map["ref"].clone();
    let mut focused =
        adapter.tool("click_accessible", map_click).await?["structuredContent"].clone();
    assert_eq!(focused["focused_ref"], map["ref"], "{focused}");
    for next in [find("Details")?, find("Session")?] {
        focused = adapter
            .tool(
                "press_key",
                json!({"session_id":session,"frame_id":focused["keyboard_frame_id"],"key":"tab",
                       "expected_focus_ref":next["ref"]}),
            )
            .await
            .context("tab toward the Session select")?["structuredContent"]
            .clone();
        assert_eq!(focused["focused_ref"], next["ref"], "{focused}");
        assert_eq!(focused["verification"]["status"], "verified");
    }
    adapter
        .tool(
            "type_text",
            json!({"session_id":session,"frame_id":focused["keyboard_frame_id"],"text":"Afternoon"}),
        )
        .await
        .context("send type-ahead to the focused Session select")?;
    timeout(WAIT, async {
        while let Some(body) = updates.recv().await {
            let state: Value = serde_json::from_str(&body)?;
            if state["session"] == "Afternoon" && state["focused"] == "session" {
                assert_eq!(state["contact"], "a@b.de");
                assert_eq!(state["sibling"], "");
                return Ok::<_, anyhow::Error>(());
            }
        }
        anyhow::bail!("Fixture stopped reporting")
    })
    .await
    .context("Firefox did not select the requested option")??;
    adapter.wait_semantic_state(list, "selected", false).await?;
    adapter.wait_semantic_state(map, "selected", true).await?;
    controller.revoke(Some(lease.generation), "Fixture stopped sharing");
    let new_grant = controller
        .begin(crate::input::InputPace::Immediate)
        .context("could not restart sharing")?;
    controller.publish_sharing(
        new_grant.generation,
        Session::X11(sharing),
        "Restarted fixture",
    );
    controller.activity(new_grant.generation, "idle");
    let status = adapter.tool("desktop_status", json!({})).await?;
    let new_session = &status["structuredContent"]["session_id"];
    ensure!(new_session != session);
    let expired = adapter
        .tool_reply("inspect_window", json!({"session_id":session}))
        .await?;
    assert_eq!(expired["structuredContent"]["status"], "session_changed");
    assert!(expired["structuredContent"].get("nodes").is_none());
    let stale = adapter
        .tool_reply(
            "click_accessible",
            json!({"session_id":new_session,"target_ref":remove["ref"]}),
        )
        .await?;
    assert_eq!(
        stale["structuredContent"]["input_dispatch"],
        "not_dispatched"
    );
    assert!(controller.state.lock().unwrap().last_screenshot.is_none());
    assert_eq!((capture_count(), model_count()), initial_calls);
    eprintln!(
        "Semantic form completed in {:?} over {} public calls, {} overview bytes",
        started.elapsed(),
        adapter.next_id - 2,
        serde_json::to_vec(&view)?.len()
    );
    for (tool, args) in [
        (
            "describe_screen",
            json!({"control":{"name":"Kontaktadresse","role":"text_field"}}),
        ),
        ("inspect_window", json!({"query":"adresse"})),
    ] {
        let mut elapsed = Vec::new();
        let mut sizes = Vec::new();
        for _ in 0..20 {
            let at = tokio::time::Instant::now();
            let reply = adapter.tool(tool, args.clone()).await?;
            elapsed.push(at.elapsed());
            let data = &reply["structuredContent"];
            if tool == "inspect_window" {
                assert!(data["nodes"].as_array().is_some_and(|nodes| {
                    nodes.iter().any(|node| node["name"] == "Kontaktadresse")
                }));
            } else {
                assert_eq!(data["status"], "matched");
            }
            sizes.push(serde_json::to_vec(&reply)?.len());
        }
        elapsed.sort_unstable();
        sizes.sort_unstable();
        eprintln!(
            "{tool} warm (20 samples): median {:?}, p95 {:?}, median MCP result {} bytes",
            (elapsed[9] + elapsed[10]) / 2,
            elapsed[18],
            (sizes[9] + sizes[10]) / 2
        );
    }
    let combo = adapter
        .tool("inspect_window", json!({"query":"Session"}))
        .await?;
    let node = &combo["structuredContent"]["nodes"][0];
    assert_eq!(node["expanded"], false);
    let activated = adapter
        .tool(
            "click_accessible",
            json!({"session_id":new_session,"target_ref":node["ref"]}),
        )
        .await
        .context("open the native select through its freshly inspected reference")?;
    assert_eq!(
        activated["structuredContent"]["input_dispatch"],
        "dispatched"
    );
    assert_eq!((capture_count(), model_count()), initial_calls);
    adapter.finish().await?;
    firefox.browser.kill().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires GTK, Xvfb, a private runtime directory and the built desktop MCP executable"]
async fn semantic_gtk_previews_over_stdio() -> Result<()> {
    use x11rb_async::protocol::xproto::ConnectionExt as _;
    use x11rb_async::rust_connection::RustConnection;
    private_browser_runtime()?;
    enable_desktop().await.map_err(anyhow::Error::msg)?;
    let mut fixture = Command::new("/usr/bin/python3")
        .args([
            "-I",
            "-c",
            r#"
import sys, gi
gi.require_version("Gtk", "3.0")
gi.require_version("GdkX11", "3.0")
from gi.repository import GLib, Gtk, GdkX11

window = Gtk.Window()
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
window.add(box)
presses = []
for title in ("Export", "Remove", "Remove", "Offline"):
    button = Gtk.Button(label=title)
    button.connect("clicked", lambda b: presses.append(b.get_label()))
    button.set_sensitive(title != "Offline")
    if title == "Export":
        export = button
    box.pack_start(button, True, True, 0)
def command(fd, cond):
    line = sys.stdin.readline().strip()
    if line == "replace":
        export.set_label("Different action")
    print("counts " + str(len(presses)), flush=True)
    return True
GLib.io_add_watch(sys.stdin, GLib.IO_IN, command)
window.show_all()
print(window.get_window().get_xid(), flush=True)
Gtk.main()
"#,
        ])
        .env("NO_AT_BRIDGE", "0")
        .env("GDK_BACKEND", "x11")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut read = BufReader::new(fixture.stdout.take().context("missing GTK output")?).lines();
    let mut write = fixture.stdin.take().context("missing GTK commands")?;
    let xid = timeout(WAIT, read.next_line())
        .await??
        .context("no GTK window")?
        .parse()?;
    let (x11, screen, drive) = RustConnection::connect(None).await?;
    tokio::spawn(drive);
    let screen = &x11.setup().roots[screen];
    let active = x11
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .await?
        .reply()
        .await?
        .atom;
    super::super::focus(&x11, screen.root, active, xid).await?;
    let sharing = Sharing::open_virtual(
        Geometry {
            x: 0,
            y: 0,
            width: i32::from(screen.width_in_pixels),
            height: i32::from(screen.height_in_pixels),
        },
        true,
    )
    .await?;
    let (controller, lease) = share_browser_fixture(Arc::new(sharing))?;
    controller.activity(lease.generation, "idle");
    let mut adapter = Adapter::start().await?;
    let status = adapter.tool("desktop_status", json!({})).await?;
    let session = &status["structuredContent"]["session_id"];
    let args = |name| json!({"session_id":session,"control":{"name":name,"role":"button"}});
    let hits = || {
        (
            crate::observation::CAPTURE_CALLS.load(std::sync::atomic::Ordering::Relaxed),
            crate::observation::MODEL_CALLS.load(std::sync::atomic::Ordering::Relaxed),
        )
    };
    let initial = hits();
    let proposal = adapter.tool("desktop_action", args("Export")).await?;
    let proposal = &proposal["structuredContent"];
    assert_eq!(proposal["executed"], false);
    assert_eq!(proposal["resolution"]["status"], "click", "{proposal}");
    let target = &proposal["resolution"]["target_ref"];
    let ambiguous = adapter.tool("desktop_action", args("Remove")).await?;
    let ambiguous = &ambiguous["structuredContent"];
    assert_eq!(ambiguous["executed"], false);
    assert_eq!(ambiguous["resolution"]["reason"], "ambiguous_target");
    assert_eq!(
        ambiguous["resolution"]["candidates"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
    let disabled = adapter.tool("desktop_action", args("Offline")).await?;
    assert_eq!(
        disabled["structuredContent"]["resolution"]["reason"],
        "disabled"
    );
    let disabled = adapter
        .tool_reply(
            "click_accessible",
            json!({"session_id":session,"control":{"name":"Offline","role":"button"}}),
        )
        .await?;
    assert_eq!(
        disabled["structuredContent"]["input_dispatch"],
        "not_dispatched"
    );
    assert_ne!(disabled["structuredContent"]["screenshot_fallback"], true);
    write.write_all(b"replace\n").await?;
    assert_eq!(
        timeout(WAIT, read.next_line()).await??.as_deref(),
        Some("counts 0")
    );
    let stale = adapter
        .tool_reply(
            "click_accessible",
            json!({"session_id":session,"target_ref":target}),
        )
        .await?;
    assert_eq!(
        stale["structuredContent"]["input_dispatch"],
        "not_dispatched"
    );
    assert_eq!(stale["structuredContent"]["status"], "stale_ref");
    write.write_all(b"report\n").await?;
    assert_eq!(
        timeout(WAIT, read.next_line()).await??.as_deref(),
        Some("counts 0")
    );
    assert_eq!(hits(), initial);
    adapter.finish().await?;
    fixture.kill().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires two side-by-side RandR outputs on an isolated X server"]
async fn semantic_inspection_respects_selected_output_over_stdio() -> Result<()> {
    use x11rb_async::protocol::{
        randr::ConnectionExt as _,
        xproto::{self, ConfigureWindowAux, ConnectionExt as _, StackMode},
    };
    use x11rb_async::rust_connection::RustConnection;
    private_browser_runtime()?;
    ensure!(
        std::env::var("DESKTOP_MCP_TEST_MULTI_OUTPUT").as_deref() == Ok("1"),
        "Use a private two-output X server and set DESKTOP_MCP_TEST_MULTI_OUTPUT=1"
    );
    enable_desktop().await.map_err(anyhow::Error::msg)?;
    let (x11, screen, drive) = RustConnection::connect(None).await?;
    tokio::spawn(drive);
    let root = x11.setup().roots[screen].root;
    let resources = x11
        .randr_get_screen_resources_current(root)
        .await?
        .reply()
        .await?;
    let mut monitors = Vec::new();
    for crtc in resources.crtcs {
        let c = x11
            .randr_get_crtc_info(crtc, resources.config_timestamp)
            .await?
            .reply()
            .await?;
        if let [output] = c.outputs.as_slice()
            && c.mode != 0
        {
            monitors.push(crate::x11::Monitor {
                output: *output,
                geometry: Geometry {
                    x: c.x.into(),
                    y: c.y.into(),
                    width: c.width.into(),
                    height: c.height.into(),
                },
            });
        }
    }
    monitors.sort_by_key(|m| m.geometry.x);
    ensure!(
        monitors.len() == 2
            && monitors[0].geometry.x == 0
            && monitors[0].geometry.y == 0
            && monitors[1].geometry.y == 0
            && monitors[0].geometry.width == monitors[1].geometry.x
            && monitors
                .iter()
                .all(|m| m.geometry.width >= 600 && m.geometry.height >= 320),
        "Requires two side-by-side active outputs, each at least 600x320"
    );
    let boundary = monitors[0].geometry.width;
    let mut fixture = Command::new("/usr/bin/python3")
        .args([
            "-I",
            "-c",
            r#"
import gi
gi.require_version("Gtk","3.0")
gi.require_version("GdkX11","3.0")
from gi.repository import Gtk,GdkX11
window=Gtk.Window(title="Virtual output privacy")
fixed=Gtk.Fixed()
window.add(fixed)
for x,name in ((20,"Local marker"),(295,"Other output sentinel")):
    button=Gtk.Button(label=name)
    button.set_size_request(160,34)
    fixed.put(button,x,30)
window.set_default_size(480,130)
window.show_all()
print(window.get_window().get_xid(),flush=True)
Gtk.main()
"#,
        ])
        .env("NO_AT_BRIDGE", "0")
        .env("GDK_BACKEND", "x11")
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut lines = BufReader::new(fixture.stdout.take().unwrap()).lines();
    let xid: u32 = timeout(WAIT, lines.next_line())
        .await??
        .context("Missing fixture window")?
        .parse()?;
    let active = x11
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .await?
        .reply()
        .await?
        .atom;
    let managed = x11
        .intern_atom(false, b"_NET_CLIENT_LIST_STACKING")
        .await?
        .reply()
        .await?
        .atom;
    x11.change_property(
        xproto::PropMode::REPLACE,
        root,
        managed,
        xproto::AtomEnum::WINDOW,
        32,
        1,
        &xid.to_ne_bytes(),
    )
    .await?
    .check()
    .await?;
    let sharing = Sharing::open(monitors[0], false).await?;
    let (controller, lease) = share_browser_fixture(Arc::new(sharing))?;
    let mut adapter = Adapter::start().await?;
    let status = adapter.tool("desktop_status", json!({})).await?;
    assert_eq!(status["structuredContent"]["control_state"], "view_only");
    for (x, expected) in [(50, 2), (boundary - 190, 1), (boundary + 40, 0), (50, 2)] {
        x11.configure_window(
            xid,
            &ConfigureWindowAux::new()
                .x(x)
                .y(130)
                .stack_mode(StackMode::ABOVE),
        )
        .await?
        .check()
        .await?;
        super::super::focus(&x11, root, active, xid).await?;
        let overview = adapter.tool("inspect_desktop", json!({})).await?;
        let data = &overview["structuredContent"];
        assert_eq!(data["status"], "ok", "{data}");
        assert_eq!(
            data["display"]["size_px"],
            json!([boundary, monitors[0].geometry.height]),
            "{data}"
        );
        let windows = data["windows"]
            .as_array()
            .context("missing overview windows")?;
        assert_eq!(windows.len(), if expected > 0 { 1 } else { 0 }, "{data}");
        if let Some(window) = windows.first() {
            assert_eq!(window["focused"], true, "{window}");
            assert_eq!(window["size_px"], json!([480, 130]), "{window}");
            assert_eq!(
                window["visibility"],
                if expected == 2 {
                    "fully_visible"
                } else {
                    "partially_visible"
                },
                "{window}"
            );
            assert_eq!(
                window["shared_bounds_px"],
                json!({"x": x, "y":130, "width":if expected == 2 {480} else {190}, "height":130}),
                "{window}"
            );
        }
        let reply = timeout(WAIT, async {
            loop {
                let reply = adapter.tool_reply("inspect_window", json!({})).await?;
                let serialized = serde_json::to_string(&reply)?;
                if expected < 2 {
                    assert!(!serialized.contains("Other output sentinel"));
                }
                if expected == 0 {
                    assert!(!serialized.contains("Local marker"));
                }
                let data = &reply["structuredContent"];
                if expected == 0 && data["status"] == "unavailable" {
                    return Ok::<_, anyhow::Error>(reply);
                }
                if data["status"] == "ok" {
                    let nodes = data["nodes"].as_array().context("missing controls")?;
                    let local = nodes.iter().any(|n| n["name"] == "Local marker");
                    let remote = nodes.iter().any(|n| n["name"] == "Other output sentinel");
                    if local && remote == (expected == 2) {
                        return Ok(reply);
                    }
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .with_context(|| format!("Output-boundary check failed at x={x}"))??;
        if expected == 1 {
            let data = &reply["structuredContent"];
            let denied = adapter
                .tool_reply(
                    "click_accessible",
                    json!({"session_id":data["session_id"],"target_ref":data["nodes"][0]["ref"]}),
                )
                .await?;
            assert_eq!(
                denied["structuredContent"]["input_dispatch"],
                "not_dispatched"
            );
        }
    }
    controller.revoke(Some(lease.generation), "Finished sharing the first output");
    let second = Sharing::open(monitors[1], false).await?;
    let lease = controller
        .begin(crate::input::InputPace::Immediate)
        .context("Could not share the second output")?;
    controller.publish_sharing(
        lease.generation,
        Session::X11(Arc::new(second)),
        "Second output fixture",
    );
    x11.configure_window(
        xid,
        &ConfigureWindowAux::new()
            .x(boundary - 190)
            .y(130)
            .stack_mode(StackMode::ABOVE),
    )
    .await?
    .check()
    .await?;
    let overview = adapter.tool("inspect_desktop", json!({})).await?;
    let window = &overview["structuredContent"]["windows"][0];
    assert_eq!(window["visibility"], "partially_visible", "{overview}");
    assert_eq!(
        window["shared_bounds_px"],
        json!({"x":0,"y":130,"width":290,"height":130}),
        "{window}"
    );
    adapter.finish().await?;
    fixture.kill().await?;
    Ok(())
}
