use super::*;
use axum::{Json, Router, routing::post};
use serde_json::Value;
use std::{cell::Cell, time::Duration};
use tokio::{net::TcpListener, sync::Notify, time::timeout};

async fn start_model(controller: &Controller, router: Router) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut model = controller.model.lock().unwrap();
    model.active = Some(crate::ollama::Ollama::new(port, Duration::from_secs(5)).unwrap());
    model.state = ModelState::Ready;
    controller.bump_model_revision();
}

#[tokio::test]
async fn failed_model_preload_never_marks_descriptions_ready() {
    let controller = Controller::new();
    controller.reset_model(ModelState::Preparing("Loading vision model".into()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let router = Router::new().route(
        "/api/chat",
        post(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }),
    );
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let candidate = crate::ollama::Ollama::new(port, Duration::from_secs(2)).unwrap();
    let result = timeout(
        Duration::from_secs(3),
        Controller::preload_model(&candidate),
    )
    .await
    .unwrap();
    assert!(result.unwrap_err().to_string().contains("Could not load"));
    assert!(controller.local_model().is_err());
}

fn frame() -> Result<(CaptureInfo, Vec<u8>)> {
    Ok((
        CaptureInfo::test_frame("initial", (480, 300)),
        include_bytes!("../../fixtures/test-editor.png").to_vec(),
    ))
}

async fn screenshot(controller: &Controller, lease: &Lease) -> CallToolResult {
    let mut lease = Lease {
        session_id: lease.session_id.clone(),
        generation: lease.generation,
        current: lease.current.clone(),
    };
    let (mut panel, mut client) = UnixStream::pair().unwrap();
    let receive = async {
        let len = client.read_u32().await.unwrap();
        let mut data = vec![0; len as usize];
        client.read_exact(&mut data).await.unwrap();
        serde_json::from_slice::<CallToolResult>(&data).unwrap()
    };
    let (sent, result) = tokio::join!(
        controller.deliver_screenshot(&mut lease, &mut panel, std::future::ready(frame())),
        receive
    );
    sent.unwrap();
    result
}

#[tokio::test]
async fn oversized_capture_does_not_publish_an_input_frame() {
    let controller = Controller::new();
    let mut lease = controller.begin(InputPace::Immediate).unwrap();
    let (mut panel, mut client) = UnixStream::pair().unwrap();
    let oversized = vec![0; crate::MAX_SCREENSHOT_BYTES + 1];
    let result = controller
        .deliver_screenshot(
            &mut lease,
            &mut panel,
            std::future::ready(Ok((
                CaptureInfo::test_frame("large", (480, 300)),
                oversized,
            ))),
        )
        .await;
    result.unwrap();
    let len = client.read_u32().await.unwrap();
    let mut body = vec![0; len as usize];
    client.read_exact(&mut body).await.unwrap();
    let result: CallToolResult = serde_json::from_slice(&body).unwrap();
    assert_eq!(result.is_error, Some(true));
    assert!(controller.state.lock().unwrap().last_screenshot.is_none());
}

#[tokio::test]
async fn unsupported_captures_nothing_and_visual_refusal_captures_once() {
    for (instruction, action, expected) in [
        ("Click Save", "unsupported", 0),
        ("Click Save", "click", 1),
        ("Please, could you press the Home button?", "click", 1),
        ("Tap Submit", "click", 1),
        ("Please, could you press Tab in the editor?", "click", 0),
        ("Press F12", "click", 0),
    ] {
        let controller = Controller::new();
        let lease = controller.begin(InputPace::Immediate).unwrap();
        let router = Router::new().route("/api/chat", post(move |Json(body): Json<Value>| async move {
            let answer = if body["messages"][1]["images"].is_array() {
                json!({"status":"rejected","reason":"ambiguous_target","message":"Two Save buttons"})
            } else {
                json!({"action":action})
            };
            Json(json!({"message":{"content":answer.to_string()}}))
        }));
        start_model(&controller, router).await;
        let captures = Cell::new(0);
        let result = controller
            .natural_action(
                crate::natural::Instruction {
                    verification_region: None,
                    session_id: lease.session_id.clone(),
                    instruction: instruction.into(),
                },
                &lease.session_id,
                || {
                    captures.set(captures.get() + 1);
                    std::future::ready(frame())
                },
            )
            .await
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(captures.get(), expected);
        assert_eq!(
            result["resolution"]["reason"],
            if expected == 0 {
                "unsupported_instruction"
            } else {
                "ambiguous_target"
            }
        );
        assert_eq!(result["frame_id"].is_null(), expected == 0);
    }
}

#[tokio::test]
async fn keyboard_previews_need_no_model_desktop_slot_or_capture() {
    let controller = Controller::new();
    let lease = controller.begin(InputPace::Immediate).unwrap();
    let _permit = controller.desktop_slot.try_acquire().unwrap();
    let captures = Cell::new(0);
    for (instruction, resolution) in [
        (
            "Type \"sample text\"",
            json!({"status":"type_text","text":"sample text"}),
        ),
        ("Press Enter", json!({"status":"press_key","key":"enter"})),
    ] {
        let response = controller
            .natural_action(
                crate::natural::Instruction {
                    verification_region: None,
                    session_id: lease.session_id.clone(),
                    instruction: instruction.into(),
                },
                &lease.session_id,
                || {
                    captures.set(captures.get() + 1);
                    std::future::ready(frame())
                },
            )
            .await
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(response["executed"], false);
        assert_eq!(response.get("frame_id"), Some(&Value::Null));
        assert_eq!(response["focus_scope"], "unavailable");
        assert_eq!(response["resolution"], resolution);
    }
    assert_eq!(captures.get(), 0);
}

#[tokio::test]
async fn pending_description_allows_screenshots_and_disconnect_or_revocation_discards_it() {
    use crate::observation::VisualRequest;

    for (revoke, visual) in [
        (false, None),
        (true, None),
        (false, Some("question")),
        (true, Some("question")),
        (false, Some("locate")),
        (true, Some("locate")),
    ] {
        let controller = Controller::new();
        let mut lease = controller.begin(InputPace::Immediate).unwrap();
        let entered = Arc::new(Notify::new());
        let signal = entered.clone();
        let router = Router::new().route(
            "/api/chat",
            post(move || {
                let signal = signal.clone();
                async move {
                    signal.notify_one();
                    std::future::pending::<String>().await
                }
            }),
        );
        start_model(&controller, router).await;
        let (mut panel, client) = UnixStream::pair().unwrap();
        let generation = lease.generation;
        let id = lease.session_id.clone();
        let screenshot_lease = Lease {
            session_id: id.clone(),
            generation,
            current: lease.current.clone(),
        };
        let visual = visual.map(|mode| match mode {
            "question" => {
                VisualRequest::Question("Which control is visible?".to_owned().try_into().unwrap())
            }
            "locate" => VisualRequest::Locate("Save button".to_owned().try_into().unwrap()),
            _ => unreachable!(),
        });
        let work = controller.describe_live(std::future::ready(frame()), &id, visual);
        let mut delivery = Box::pin(lease.deliver_observation(&mut panel, work));
        tokio::select! {
            _ = &mut delivery => panic!("Description unexpectedly completed"),
            ready = timeout(Duration::from_secs(2), entered.notified()) => { ready.unwrap(); assert_eq!(controller.desktop_slot.available_permits(), 1); }
        }
        assert_eq!(
            screenshot(&controller, &screenshot_lease)
                .await
                .content
                .len(),
            2
        );
        let mut reader = if revoke {
            controller.revoke(Some(generation), "physical key");
            Some(client)
        } else {
            drop(client);
            None
        };
        timeout(Duration::from_secs(1), delivery)
            .await
            .unwrap()
            .unwrap();
        if let Some(client) = reader.as_mut() {
            drop(panel);
            let mut payload = Vec::new();
            client.read_to_end(&mut payload).await.unwrap();
            assert!(payload.is_empty());
        } else {
            let fallback = screenshot(&controller, &lease);
            assert_eq!(fallback.await.content.len(), 2);
        }
    }
}

#[tokio::test]
async fn visual_location_frame_does_not_replace_the_pointer_screenshot() {
    use crate::observation::VisualRequest;

    let controller = Controller::new();
    let lease = controller.begin(InputPace::Immediate).unwrap();
    let router = Router::new().route(
        "/api/chat",
        post(|| async {
            let answer = json!({"status":"located","target":"Save","x":240,"y":720});
            Json(json!({"message":{"content":answer.to_string()}}))
        }),
    );
    start_model(&controller, router).await;
    screenshot(&controller, &lease).await;
    let (mut info, png) = frame().unwrap();
    info.frame_id = "location".into();
    let response = controller
        .describe_live(
            std::future::ready(Ok((info, png))),
            &lease.session_id,
            Some(VisualRequest::Locate(
                "Save button".to_owned().try_into().unwrap(),
            )),
        )
        .await
        .unwrap()
        .structured_content
        .unwrap();
    assert_eq!(response["frame_id"], "location");
    assert_eq!(response["session_id"], lease.session_id);
    assert_eq!(response["point"], json!({"x":115,"y":215}));
    assert_eq!(response["requires_screenshot_before_input"], true);
    let state = controller.state.lock().unwrap();
    assert_eq!(state.last_screenshot.as_ref().unwrap().id, "initial");
}

#[tokio::test]
async fn input_during_classification_prevents_a_later_capture() {
    let controller = Arc::new(Controller::new());
    let lease = controller.begin(InputPace::Immediate).unwrap();
    let generation = lease.generation;
    let revision = *controller.control_revision.borrow();
    let weak = Arc::downgrade(&controller);
    let router = Router::new().route(
        "/api/chat",
        post(move || {
            let controller = weak.upgrade().unwrap();
            async move {
                controller
                    .consume_pointer_frame(generation, revision)
                    .unwrap();
                Json(json!({"message":{"content":r#"{"action":"click"}"#}}))
            }
        }),
    );
    start_model(&controller, router).await;
    let preview = controller
        .natural_action(
            crate::natural::Instruction {
                session_id: lease.session_id.clone(),
                instruction: "Click Save".into(),
                verification_region: None,
            },
            &lease.session_id,
            || async { panic!("A preview must not follow input into a different scene") },
        )
        .await;
    assert!(preview.unwrap_err().to_string().contains("Input occurred"));
}

#[tokio::test]
async fn click_preview_checks_the_target_exactly_and_tolerates_local_changes_elsewhere() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let controller = Controller::new();
    let lease = controller.begin(InputPace::Immediate).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let router = Router::new().route(
        "/api/chat",
        post(move |Json(body): Json<Value>| {
            counted.fetch_add(1, Ordering::SeqCst);
            async move {
                let answer = if body["messages"][1]["images"].is_array() {
                    json!({"status":"click","target":"Save","x":240,"y":720})
                } else {
                    json!({"action":"click"})
                };
                Json(json!({"message":{"content":answer.to_string()}}))
            }
        }),
    );
    start_model(&controller, router).await;
    for change in [
        "duplicate target",
        "broad context",
        "wording",
        "target",
        "logical geometry",
        "pixel geometry",
    ] {
        let captures = Cell::new(0);
        calls.store(0, Ordering::SeqCst);
        let result = controller
            .natural_action(
                crate::natural::Instruction {
                    verification_region: None,
                    session_id: lease.session_id.clone(),
                    instruction: if change == "wording" {
                        "Click Save for this form"
                    } else {
                        "Click Save"
                    }
                    .into(),
                },
                &lease.session_id,
                || {
                    captures.set(captures.get() + 1);
                    let (mut info, mut png) = frame().unwrap();
                    if captures.get() == 2 {
                        info.frame_id = "after".into();
                        match change {
                            "logical geometry" => info.logical_size = Some((300, 480)),
                            "pixel geometry" => info.pixel_size = (300, 480),
                            "target" | "duplicate target" | "broad context" => {
                                let mut image = image::load_from_memory(&png).unwrap().to_rgba8();
                                match change {
                                    "target" => image.get_pixel_mut(115, 215).0[0] ^= 1,
                                    "duplicate target" => {
                                        // The original Save control is unchanged.
                                        let save =
                                            image::imageops::crop_imm(&image, 68, 194, 94, 42)
                                                .to_image();
                                        image::imageops::replace(&mut image, &save, 350, 194);
                                    }
                                    _ => {
                                        // Change the top and right of the screen, clear of the target.
                                        for (x, y, pixel) in image.enumerate_pixels_mut() {
                                            if y < 64 || x >= 320 {
                                                pixel.0[0] ^= 128;
                                            }
                                        }
                                    }
                                }
                                let mut encoded = std::io::Cursor::new(Vec::new());
                                image
                                    .write_to(&mut encoded, image::ImageFormat::Png)
                                    .unwrap();
                                png = encoded.into_inner();
                            }
                            _ => {}
                        }
                    }
                    std::future::ready(Ok((info, png)))
                },
            )
            .await;
        assert_eq!(captures.get(), 2);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        if change.ends_with("geometry") {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("dimensions changed")
            );
        } else {
            let metadata = result.unwrap().structured_content.unwrap();
            assert_eq!(metadata["executed"], false);
            match change {
                "target" => {
                    assert_eq!(metadata["status"], "target_area_changed");
                    assert_eq!(metadata["frame_id"], "after");
                }
                "broad context" => {
                    assert_eq!(metadata["status"], "screen_context_changed");
                    assert!(metadata["frame_id"].is_null());
                    assert!(metadata.get("resolution").is_none());
                }
                _ => {
                    assert_eq!(metadata["status"], "preview");
                    assert_eq!(metadata["frame_id"], "initial");
                    assert_eq!(metadata["requires_target_confirmation"], true);
                }
            }
        }
    }
}

#[tokio::test]
async fn takeover_and_revocation_discard_observation_before_any_private_bytes_are_written() {
    for takeover in [true, false] {
        let controller = Controller::new();
        let mut lease = controller.begin(InputPace::Immediate).unwrap();
        let generation = lease.generation;
        let mut revision = controller.control_revision.subscribe();
        let (mut panel, mut client) = UnixStream::pair().unwrap();
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, provider) = tokio::sync::oneshot::channel();
        let delivery = tokio::spawn(async move {
            lease
                .deliver_observation_until(
                    &mut panel,
                    async {
                        entered.send(()).unwrap();
                        provider.await.unwrap();
                        Ok(CallToolResult::structured(
                            json!({"nodes":[{"name":"PRIVATE-FIELD-XYZ"}]}),
                        ))
                    },
                    async {
                        let _ = revision.changed().await;
                    },
                )
                .await
        });
        started.await.unwrap();
        if takeover {
            controller.activity(generation, "active");
        } else {
            controller.revoke(Some(generation), "sharing stopped");
        }
        let _ = release.send(());
        assert!(!delivery.await.unwrap().unwrap());
        let mut contents = Vec::new();
        client.read_to_end(&mut contents).await.unwrap();
        assert!(contents.is_empty());
    }
}

#[tokio::test]
async fn revoking_during_delivery_leaves_an_incomplete_ipc_reply() {
    let controller = Controller::new();
    let mut lease = controller.begin(InputPace::Immediate).unwrap();
    let generation = lease.generation;
    let (mut panel, mut client) = UnixStream::pair().unwrap();
    // Larger than the socket send buffer so revocation interrupts the body.
    let response = CallToolResult::success(vec![ContentBlock::text("x".repeat(8 * 1024 * 1024))]);
    let delivery = tokio::spawn(async move {
        lease
            .deliver_observation(&mut panel, std::future::ready(Ok(response)))
            .await
    });
    let advertised = client.read_u32().await.unwrap() as usize;
    controller.revoke(Some(generation), "physical key");
    timeout(Duration::from_secs(3), delivery)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let mut received = Vec::new();
    client.read_to_end(&mut received).await.unwrap();
    assert!(received.len() < advertised);
}

#[tokio::test]
async fn switching_model_during_delivery_discards_the_partial_response() {
    let controller = Controller::new();
    let mut lease = controller.begin(InputPace::Immediate).unwrap();
    let mut revision = controller.model_revision.subscribe();
    let (mut panel, mut client) = UnixStream::pair().unwrap();
    let response = CallToolResult::success(vec![ContentBlock::text("x".repeat(8 * 1024 * 1024))]);
    let delivery = tokio::spawn(async move {
        lease
            .deliver_observation_until(&mut panel, std::future::ready(Ok(response)), async {
                let _ = revision.changed().await;
            })
            .await
    });
    let advertised = client.read_u32().await.unwrap() as usize;
    controller.bump_model_revision();
    assert!(
        !timeout(Duration::from_secs(3), delivery)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    );
    let mut bytes = Vec::new();
    client.read_to_end(&mut bytes).await.unwrap();
    assert!(bytes.len() < advertised);
}

#[tokio::test]
async fn description_reports_capture_age_and_intervening_input() {
    for (input_during_capture, input_during_inference) in
        [(false, false), (true, false), (false, true)]
    {
        let controller = Controller::new();
        let lease = controller.begin(InputPace::Immediate).unwrap();
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (signal, gate) = (entered.clone(), release.clone());
        start_model(
            &controller,
            Router::new().route(
                "/api/chat",
                post(move || {
                    let (signal, gate) = (signal.clone(), gate.clone());
                    async move {
                        signal.notify_one();
                        gate.notified().await;
                        Json(json!({"message":{"content":json!({
                    "summary":"An editor", "visible_text":[], "controls":[], "uncertainties":[]
                }).to_string()}}))
                    }
                }),
            ),
        )
        .await;
        let (mut info, png) = frame().unwrap();
        let timestamp = info.captured_at_unix_ms;
        info.captured_at = std::time::Instant::now() - Duration::from_secs(2);
        let record_input = || {
            let revision = *controller.control_revision.borrow();
            controller
                .consume_pointer_frame(lease.generation, revision)
                .unwrap();
        };
        let capture = async {
            if input_during_capture {
                record_input();
            }
            Ok((info, png))
        };
        let mut description = Box::pin(controller.describe_live(capture, &lease.session_id, None));
        tokio::select! {
            _ = &mut description => panic!("Description completed before release"),
            ready = timeout(Duration::from_secs(2), entered.notified()) => ready.unwrap(),
        }
        if input_during_inference {
            record_input();
        }
        release.notify_one();
        let result = description.await.unwrap().structured_content.unwrap();
        assert_eq!(result["captured_at_unix_ms"], json!(timestamp));
        assert!(result["age_ms"].as_u64().unwrap() >= 2000);
        assert_eq!(
            result["superseded_by_input"],
            input_during_capture || input_during_inference
        );
        assert_eq!(result["coverage"]["scope"], "selective_overview");
    }
}

#[test]
fn cancelled_pointer_comparison_keeps_its_slot_and_blocks_repeat_capture() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_time()
        .build()
        .unwrap();
    runtime.block_on(async {
        let controller = Controller::new();
        let (info, png) = frame().unwrap();
        let target = FrameTarget {
            id: info.frame_id,
            pixels: info.pixel_size,
            logical: info.logical_size,
            observed_at: info.captured_at,
            png: Arc::from(png),
            focus: None,
        };
        let pointer = crate::input::PointerContext {
            start: ((20, 20), None),
            end: None,
        };
        let baseline = Arc::new(stability::PointerBaseline::new(target, pointer));
        let (started, entered) = tokio::sync::oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel();
        let blocker = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            gate.recv().unwrap();
        });
        entered.await.unwrap();
        let capture = || std::future::ready(frame());
        let mut first = Box::pin(controller.changed_pointer_frame(&baseline, &capture, 0, 0));
        tokio::select! {
            biased;
            _ = &mut first => panic!("comparison must queue behind the blocking job"),
            _ = std::future::ready(()) => {}
        }
        drop(first);
        let busy = controller
            .changed_pointer_frame(
                &baseline,
                &|| async {
                    panic!("repeat comparison must not capture while the first worker is alive")
                },
                0,
                0,
            )
            .await
            .err()
            .expect("a comparison is already in progress");
        assert!(busy.to_string().contains("comparison is in progress"));
        release.send(()).unwrap();
        blocker.await.unwrap();
        let available = timeout(
            Duration::from_secs(3),
            controller.pointer_comparison_slot.acquire(),
        )
        .await
        .unwrap()
        .unwrap();
        drop(available);
        assert!(
            controller
                .changed_pointer_frame(&baseline, &capture, 0, 0)
                .await
                .unwrap()
                .is_none()
        );
    });
}

#[tokio::test]
async fn full_vision_budget_rejects_before_capture_and_keeps_screenshot_available() {
    let controller = Controller::new();
    let lease = controller.begin(InputPace::Immediate).unwrap();
    let entered = Arc::new(Notify::new());
    let signal = entered.clone();
    start_model(
        &controller,
        Router::new().route(
            "/api/chat",
            post(move || {
                let signal = signal.clone();
                async move {
                    signal.notify_one();
                    std::future::pending::<String>().await
                }
            }),
        ),
    )
    .await;
    let mut first =
        Box::pin(controller.describe_live(std::future::ready(frame()), &lease.session_id, None));
    tokio::select! {
        _ = &mut first => panic!("model unexpectedly returned"),
        result = timeout(Duration::from_secs(2), entered.notified()) => result.unwrap(),
    }
    let mut second =
        Box::pin(controller.describe_live(std::future::ready(frame()), &lease.session_id, None));
    tokio::select! {
        _ = &mut second => panic!("second model request unexpectedly returned"),
        result = timeout(Duration::from_secs(2), entered.notified()) => result.unwrap(),
    }
    let busy = controller
        .describe_live(
            async { panic!("over-budget capture polled") },
            &lease.session_id,
            None,
        )
        .await
        .unwrap_err();
    assert!(busy.to_string().contains("vision is busy"));
    assert_eq!(screenshot(&controller, &lease).await.content.len(), 2);
    drop(first);
    assert!(controller.vision_budget.acquire().is_ok());
    controller.reset_model(ModelState::Disabled);
    assert!(
        second
            .await
            .unwrap_err()
            .to_string()
            .contains("settings changed")
    );
}

#[tokio::test]
async fn disabling_descriptions_cancels_in_flight_inference() {
    let controller = Controller::new();
    let entered = Arc::new(Notify::new());
    let signal = entered.clone();
    start_model(
        &controller,
        Router::new().route(
            "/api/chat",
            post(move || {
                let signal = signal.clone();
                async move {
                    signal.notify_one();
                    std::future::pending::<String>().await
                }
            }),
        ),
    )
    .await;
    let mut description =
        Box::pin(controller.describe_live(std::future::ready(frame()), "session", None));
    tokio::select! {
        _ = &mut description => panic!("Description unexpectedly completed"),
        ready = timeout(Duration::from_secs(2), entered.notified()) => ready.unwrap(),
    }
    controller.reset_model(ModelState::Disabled);
    let error = timeout(Duration::from_secs(1), description)
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("settings changed"));
    assert_eq!(
        controller.status().structured_content.unwrap()["local_descriptions_enabled"],
        false
    );
    let disabled = controller
        .describe_live(std::future::ready(frame()), "session", None)
        .await
        .unwrap_err();
    assert!(disabled.to_string().contains("Local descriptions are off"));
}

#[tokio::test]
async fn pending_click_allows_screenshots_and_rejects_intervening_input() {
    for (input, rejected) in [(false, false), (true, false), (false, true), (true, true)] {
        let controller = Controller::new();
        let lease = controller.begin(InputPace::Immediate).unwrap();
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (signal, gate) = (entered.clone(), release.clone());
        start_model(
            &controller,
            Router::new().route(
                "/api/chat",
                post(move |Json(body): Json<Value>| {
                    let (signal, gate) = (signal.clone(), gate.clone());
                    async move {
                        let answer = if body["messages"][1]["images"].is_array() {
                            signal.notify_one();
                            gate.notified().await;
                            if rejected {
                                json!({"status":"rejected","reason":"unusable_target","message":"Save is disabled"})
                            } else {
                                json!({"status":"click","target":"Save","x":240,"y":720})
                            }
                        } else {
                            json!({"action":"click"})
                        };
                        Json(json!({"message":{"content":answer.to_string()}}))
                    }
                }),
            ),
        )
        .await;
        let captures = Cell::new(0);
        let mut preview = Box::pin(controller.natural_action(
            crate::natural::Instruction {
                session_id: lease.session_id.clone(),
                instruction: "Click Save".into(),
                verification_region: None,
            },
            &lease.session_id,
            || {
                captures.set(captures.get() + 1);
                std::future::ready(frame())
            },
        ));
        tokio::select! {
            _ = &mut preview => panic!("Click preview completed before release"),
            ready = timeout(Duration::from_secs(2), entered.notified()) => ready.unwrap(),
        }
        let overlap = timeout(
            Duration::from_secs(2),
            controller.natural_action(
                crate::natural::Instruction {
                    session_id: lease.session_id.clone(),
                    instruction: "Click Cancel".into(),
                    verification_region: None,
                },
                &lease.session_id,
                || async { panic!("A second click preview should not capture") },
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(
            overlap
                .to_string()
                .contains("Another click preview is in progress")
        );
        let image = screenshot(&controller, &lease).await;
        assert!(
            image
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Image(_)))
        );
        if input {
            let revision = *controller.control_revision.borrow();
            controller
                .consume_pointer_frame(lease.generation, revision)
                .unwrap();
        }
        release.notify_one();
        let result = preview.await;
        assert_eq!(controller.click_preview_slot.available_permits(), 1);
        if input {
            assert!(result.unwrap_err().to_string().contains("Input occurred"));
            assert_eq!(captures.get(), 1);
        } else {
            assert_eq!(
                result.unwrap().structured_content.unwrap()["status"],
                "preview"
            );
            assert_eq!(captures.get(), if rejected { 1 } else { 2 });
        }
    }
}

#[tokio::test]
async fn paced_input_supersedes_pending_descriptions_and_blocks_mid_gesture_captures() {
    use crate::input::{Event, PointerButton, Sink};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct PausedApp {
        first: AtomicBool,
        entered: Notify,
        release: Notify,
        keys: AtomicUsize,
        clicks: AtomicUsize,
    }
    impl Sink for &PausedApp {
        async fn send(&self, event: Event) -> Result<()> {
            if self.first.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            match event {
                Event::Key(_, true) => {
                    self.keys.fetch_add(1, Ordering::SeqCst);
                }
                Event::Button(PointerButton::Left, true) => {
                    self.clicks.fetch_add(1, Ordering::SeqCst);
                }
                _ => {}
            }
            Ok(())
        }
    }

    for typing in [false, true] {
        for pace in [InputPace::Natural, InputPace::Slow] {
            let controller = Controller::new();
            let lease = controller.begin(pace).unwrap();
            let model_entered = Arc::new(Notify::new());
            let model_release = Arc::new(Notify::new());
            let (signal, gate) = (model_entered.clone(), model_release.clone());
            start_model(
                &controller,
                Router::new().route(
                    "/api/chat",
                    post(move || {
                        let (signal, gate) = (signal.clone(), gate.clone());
                        async move {
                            signal.notify_one();
                            gate.notified().await;
                            Json(json!({"message":{"content":json!({
                        "summary":"An editor", "visible_text":[], "controls":[], "uncertainties":[]
                    }).to_string()}}))
                        }
                    }),
                ),
            )
            .await;
            let mut description = Box::pin(controller.describe_live(
                std::future::ready(frame()),
                &lease.session_id,
                None,
            ));
            tokio::select! {
                _ = &mut description => panic!("Description completed early"),
                _ = model_entered.notified() => {}
            }
            let (info, png) = frame().unwrap();
            controller.state.lock().unwrap().last_screenshot = Some(FrameTarget {
                id: info.frame_id,
                pixels: info.pixel_size,
                logical: info.logical_size,
                observed_at: info.captured_at,
                png: Arc::from(png),
                focus: None,
            });
            let app = PausedApp {
                first: AtomicBool::new(true),
                entered: Notify::new(),
                release: Notify::new(),
                keys: AtomicUsize::new(0),
                clicks: AtomicUsize::new(0),
            };
            let action = if typing {
                Action::TypeText(crate::input::Text {
                    target_ref: None,
                    session_id: lease.session_id.clone(),
                    frame_id: None,
                    text: "a b".into(),
                    expected_focus_ref: None,
                    idempotency_key: None,
                })
            } else {
                Action::Click(crate::input::Point {
                    session_id: lease.session_id.clone(),
                    frame_id: "initial".into(),
                    x: 400,
                    y: 250,
                    verification_region: None,
                })
            };
            let (_peer, mut socket) = UnixStream::pair().unwrap();
            let input_lease = Lease {
                session_id: lease.session_id.clone(),
                generation: lease.generation,
                current: controller.generation.subscribe(),
            };
            let captures = Cell::new(0);
            let mut input = Box::pin(controller.input_action(
                InputRequest {
                    action,
                    lease: input_lease,
                    socket: &mut socket,
                    recovery: None,
                },
                Ok(&app),
                |_| {
                    std::future::ready(Ok(FrameGeometry {
                        pixels: (480, 300),
                        cursor: Some((0, 0)),
                    }))
                },
                || {
                    captures.set(captures.get() + 1);
                    std::future::ready(frame())
                },
            ));
            tokio::select! {
                _ = &mut input => panic!("Input completed before app release"),
                _ = app.entered.notified() => {}
            }
            // The description was captured before the paced gesture's first event.
            model_release.notify_one();
            let observed = description.await.unwrap().structured_content.unwrap();
            assert_eq!(observed["superseded_by_input"], true);
            let mid_gesture = screenshot(&controller, &lease).await;
            assert!(
                mid_gesture.is_error == Some(true),
                "capture must not describe a partially typed line or pointer journey"
            );
            app.release.notify_one();
            assert_eq!(input.await.structured_content.unwrap()["status"], "sent");
            assert_eq!(captures.get(), if typing { 0 } else { 2 });
            assert_eq!(app.keys.load(Ordering::SeqCst), if typing { 3 } else { 0 });
            assert_eq!(app.clicks.load(Ordering::SeqCst), usize::from(!typing));
            assert!(controller.state.lock().unwrap().last_screenshot.is_none());
            let fresh = screenshot(&controller, &lease).await;
            assert!(fresh.is_error != Some(true));
            assert!(controller.state.lock().unwrap().last_screenshot.is_some());
        }
    }
}

#[tokio::test]
async fn disconnected_screenshot_delivery_preserves_previous_frame() {
    let controller = Controller::new();
    let mut lease = controller.begin(InputPace::Immediate).unwrap();
    assert_eq!(screenshot(&controller, &lease).await.content.len(), 2);

    for disconnect_during_write in [false, true] {
        let (mut panel, mut client) = UnixStream::pair().unwrap();
        let (mut info, png) = frame().unwrap();
        info.frame_id = "undelivered".into();
        if disconnect_during_write {
            // A payload larger than the Unix socket send buffer forces a partial write.
            let capture = std::future::ready(Ok((info, png.repeat(256))));
            let work = controller.deliver_screenshot(&mut lease, &mut panel, capture);
            let controller = &controller;
            let reader = async move {
                assert!(client.read_u32().await.unwrap() > 1_000_000);
                assert!(controller.desktop_slot.try_acquire().is_ok());
                assert_eq!(
                    controller
                        .state
                        .lock()
                        .unwrap()
                        .last_screenshot
                        .as_ref()
                        .unwrap()
                        .id,
                    "initial"
                );
                drop(client);
            };
            let (result, ()) = tokio::join!(work, reader);
            result
                .unwrap_or_else(|error| assert!(error.downcast_ref::<std::io::Error>().is_some()));
        } else {
            let capture = async move {
                drop(client);
                Ok((info, png))
            };
            controller
                .deliver_screenshot(&mut lease, &mut panel, capture)
                .await
                .unwrap();
        }
        let state = controller.state.lock().unwrap();
        assert_eq!(state.last_screenshot.as_ref().unwrap().id, "initial");
    }
    assert!(controller.desktop_slot.try_acquire().is_ok());
}

#[tokio::test]
async fn slow_screenshot_delivery_does_not_restore_stale_input_state() {
    for intervening_input in [false, true] {
        let controller = Controller::new();
        let lease = controller.begin(InputPace::Immediate).unwrap();
        let mut slow_lease = Lease {
            session_id: lease.session_id.clone(),
            generation: lease.generation,
            current: controller.generation.subscribe(),
        };
        let (mut panel, mut client) = UnixStream::pair().unwrap();
        let (mut info, png) = frame().unwrap();
        info.frame_id = "older".into();
        let capture = std::future::ready(Ok((info, png.repeat(256))));
        let work = controller.deliver_screenshot(&mut slow_lease, &mut panel, capture);
        let reader = async {
            let len = client.read_u32().await.unwrap();
            assert!(len > 1_000_000);
            let fresh = screenshot(&controller, &lease).await;
            assert_eq!(fresh.content.len(), 2);
            if intervening_input {
                let revision = *controller.control_revision.borrow();
                controller
                    .consume_pointer_frame(lease.generation, revision)
                    .unwrap();
            }
            let mut payload = vec![0; len as usize];
            client.read_exact(&mut payload).await.unwrap();
        };
        let (result, ()) = timeout(Duration::from_secs(5), async { tokio::join!(work, reader) })
            .await
            .unwrap();
        result.unwrap();
        let state = controller.state.lock().unwrap();
        assert_eq!(
            state
                .last_screenshot
                .as_ref()
                .map(|target| target.id.as_str()),
            if intervening_input {
                None
            } else {
                Some("initial")
            },
        );
    }
}
