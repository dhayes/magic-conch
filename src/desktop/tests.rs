use super::*;
use crate::input::{Drag, DragPoint, Event, Point, PointerButton};
use base64::{Engine as _, engine::general_purpose::STANDARD};

#[test]
fn old_panel_status_only_advertises_supported_selectors() {
    let mut status = CallToolResult::structured(json!({
        "supports_accessibility_image_results": true,
        "supports_reference_click": true,
    }));
    scrub_monitor_status(&mut status);
    let expected = json!({"supports_reference_click": true});
    assert_eq!(status.structured_content.as_ref(), Some(&expected));
    let text = &status.content[0].as_text().unwrap().text;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(text).unwrap(),
        expected
    );
}

#[tokio::test]
async fn helpers_keep_the_running_image_after_package_replacement() {
    use std::{env, fs, os::unix::fs::symlink};

    const CHILD: &str = "DESKTOP_MCP_TEST_OLD_IMAGE";
    const TEST: &str = "desktop::tests::helpers_keep_the_running_image_after_package_replacement";
    if let Some(dir) = env::var_os(CHILD) {
        let image = std::path::PathBuf::from(dir).join("old-panel");
        assert_eq!(env::current_exe().unwrap(), image);
        let replacement = image.with_file_name("replacement");
        symlink("/bin/false", &replacement).unwrap();
        fs::rename(replacement, &image).unwrap();
        let listed = super::helper_command()
            .arg("--list")
            .output()
            .await
            .unwrap();
        assert!(listed.status.success());
        assert!(String::from_utf8(listed.stdout).unwrap().contains(TEST));
        return;
    }

    let dir = env::temp_dir().join(format!("desktop-mcp-upgrade-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    let image = dir.join("old-panel");
    let current = env::current_exe().unwrap();
    if fs::hard_link(&current, &image).is_err() {
        fs::copy(current, &image).unwrap();
    }
    let result = tokio::process::Command::new(&image)
        .env(CHILD, &dir)
        .args(["--exact", TEST, "--nocapture"])
        .output()
        .await;
    fs::remove_dir_all(dir).unwrap();
    let result = result.unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[tokio::test]
async fn old_input_is_rejected_after_regrant_and_panel_restart() {
    let controller = Controller::new();
    let first = controller.begin(InputPace::Immediate).unwrap();
    let action = Action::TypeText(crate::input::Text {
        expected_focus_ref: None,
        target_ref: None,
        session_id: first.session_id.clone(),
        frame_id: None,
        text: "test".into(),
        idempotency_key: None,
    });
    assert!(action.check_session(&first.session_id).is_ok());
    controller.revoke(None, "Stopped");
    assert!(
        action
            .check_session(&controller.begin(InputPace::Immediate).unwrap().session_id)
            .is_err()
    );
    assert!(
        action
            .check_session(
                &Controller::new()
                    .begin(InputPace::Immediate)
                    .unwrap()
                    .session_id
            )
            .is_err()
    );
}

struct ReactiveApp {
    replace_on_move: bool,
    moved: std::sync::atomic::AtomicBool,
    scrolled: std::sync::atomic::AtomicI32,
    clicked: std::sync::atomic::AtomicUsize,
}

impl crate::input::Sink for &ReactiveApp {
    async fn send(&self, event: crate::input::Event) -> Result<()> {
        use crate::input::Event;
        use std::sync::atomic::Ordering::SeqCst;
        match event {
            Event::Move(_, _) => {
                self.moved.store(true, SeqCst);
            }
            Event::Scroll(_, steps) => {
                self.scrolled.fetch_add(steps, SeqCst);
            }
            Event::Button(_, true) => {
                self.clicked.fetch_add(1, SeqCst);
            }
            _ => {}
        }
        Ok(())
    }
}

impl ReactiveApp {
    fn capture(&self) -> Result<(CaptureInfo, Vec<u8>)> {
        use std::sync::atomic::Ordering::SeqCst;
        let (info, original) = test_capture()?;
        if self.scrolled.load(SeqCst) == 0 && !(self.replace_on_move && self.moved.load(SeqCst)) {
            return Ok((info, original));
        }
        let mut image = image::load_from_memory(&original)?.to_rgb8();
        // A hover menu opens over the target, or scrolling advances the content.
        for y in 40..60 {
            for x in 30..70 {
                image.put_pixel(x, y, image::Rgb([230, 230, 230]));
            }
        }
        let mut png = std::io::Cursor::new(Vec::new());
        image.write_to(&mut png, image::ImageFormat::Png)?;
        Ok((info, png.into_inner()))
    }
}

async fn reactive_action(
    replace_on_move: bool,
    action: impl FnOnce(Point) -> Action,
    pace: InputPace,
) -> (serde_json::Value, usize, i32) {
    use std::sync::atomic::Ordering::SeqCst;
    let (controller, session_id) = open_test_session();
    let lease = {
        let mut state = controller.state.lock().unwrap();
        state.input_pace = pace;
        Lease {
            session_id: session_id.clone(),
            generation: state.generation,
            current: controller.generation.subscribe(),
        }
    };
    let app = ReactiveApp {
        replace_on_move,
        moved: false.into(),
        scrolled: 0.into(),
        clicked: 0.into(),
    };
    let generation = lease.generation;
    let action = action(Point {
        session_id,
        frame_id: "before-dialog".into(),
        x: 50,
        y: 50,
        verification_region: None,
    });
    let (_peer, mut socket) = UnixStream::pair().unwrap();
    let response = controller
        .input_action(
            InputRequest {
                action,
                lease,
                socket: &mut socket,
                recovery: None,
            },
            Ok(&app),
            |_| {
                std::future::ready(Ok(FrameGeometry {
                    pixels: (100, 100),
                    cursor: Some((0, 0)),
                }))
            },
            || std::future::ready(app.capture()),
        )
        .await
        .structured_content
        .unwrap();
    assert_eq!(controller.state.lock().unwrap().generation, generation);
    assert!(controller.state.lock().unwrap().last_screenshot.is_none());
    (
        response,
        app.clicked.load(SeqCst),
        app.scrolled.load(SeqCst),
    )
}

#[tokio::test]
async fn ordinary_clicks_use_selected_pace_and_only_capture_before_movement() {
    use std::sync::atomic::Ordering::SeqCst;
    for click in [
        Action::MoveAndClick as fn(Point) -> Action,
        Action::RightClick,
    ] {
        let (controller, session_id) = open_test_session();
        let generation = {
            let mut state = controller.state.lock().unwrap();
            state.input_pace = InputPace::NaturalFast;
            state.generation
        };
        let lease = Lease {
            session_id: session_id.clone(),
            generation,
            current: controller.generation.subscribe(),
        };
        let app = ReactiveApp {
            replace_on_move: true,
            moved: false.into(),
            scrolled: 0.into(),
            clicked: 0.into(),
        };
        let captures = std::cell::Cell::new(0);
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let result = controller
            .input_action(
                InputRequest {
                    action: click(crate::input::Point {
                        session_id,
                        frame_id: "before-dialog".into(),
                        x: 50,
                        y: 50,
                        verification_region: None,
                    }),
                    lease,
                    socket: &mut socket,
                    recovery: None,
                },
                Ok(&app),
                |needs_cursor| {
                    assert!(needs_cursor);
                    std::future::ready(Ok(FrameGeometry {
                        pixels: (100, 100),
                        cursor: Some((0, 0)),
                    }))
                },
                || {
                    assert!(!app.moved.load(SeqCst), "capture must precede movement");
                    captures.set(captures.get() + 1);
                    std::future::ready(app.capture())
                },
            )
            .await
            .structured_content
            .unwrap();
        assert_eq!(result["status"], "sent");
        assert_eq!(captures.get(), 1);
        assert_eq!(app.clicked.load(SeqCst), 1);
        assert!(controller.state.lock().unwrap().last_screenshot.is_none());
    }
}

fn reactive_scroll(point: Point) -> Action {
    Action::Scroll(crate::input::Scroll {
        session_id: point.session_id,
        frame_id: point.frame_id,
        x: point.x,
        y: point.y,
        verification_region: point.verification_region,
        steps: 6,
        axis: crate::input::ScrollAxis::Vertical,
    })
}

#[tokio::test]
async fn target_replaced_during_pointer_movement_is_not_activated() {
    for click in [Action::Click as fn(Point) -> Action, Action::RightClick] {
        let baseline = reactive_action(false, click, InputPace::Immediate).await;
        assert_eq!(baseline.0["status"], "sent");
        assert_eq!(baseline.1, 1);
    }
    for pace in [InputPace::Immediate, InputPace::Natural, InputPace::Slow] {
        for action in [Action::Click as fn(Point) -> Action, reactive_scroll] {
            let (result, clicks, steps) = reactive_action(true, action, pace).await;
            assert_eq!(result["status"], "not_activated");
            assert_eq!(result["input_dispatch"], "not_dispatched");
            assert_eq!(result["pointer_motion"], "dispatched");
            assert_eq!(result["observe_before_retry"], true);
            assert!(
                result["message"]
                    .as_str()
                    .unwrap()
                    .contains("No button press or scroll was sent")
            );
            assert_eq!((clicks, steps), (0, 0));
        }
    }
}

#[tokio::test]
async fn rejected_click_returns_the_compared_frame_for_one_confirmed_retry() {
    use std::{cell::Cell, sync::atomic::Ordering::SeqCst};

    for already_moved in [false, true] {
        let (controller, session_id) = open_test_session();
        let lease = Lease {
            session_id: session_id.clone(),
            generation: controller.state.lock().unwrap().generation,
            current: controller.generation.subscribe(),
        };
        let app = ReactiveApp {
            replace_on_move: true,
            moved: already_moved.into(),
            scrolled: 0.into(),
            clicked: 0.into(),
        };
        let point = |frame_id: &str| {
            Action::Click(crate::input::Point {
                session_id: session_id.clone(),
                frame_id: frame_id.into(),
                x: 50,
                y: 50,
                verification_region: None,
            })
        };
        let geometry = |_| {
            std::future::ready(Ok(FrameGeometry {
                pixels: (100, 100),
                cursor: Some((0, 0)),
            }))
        };
        let captures = Cell::new(0);
        let capture = || {
            captures.set(captures.get() + 1);
            std::future::ready(app.capture().map(|(mut info, png)| {
                info.frame_id = "recovery".into();
                (info, png)
            }))
        };
        let (mut client, mut panel) = UnixStream::pair().unwrap();
        let mut recovery = None;
        let report = InputReport::for_action(&point("before-dialog"));
        let result = controller
            .input_action(
                InputRequest {
                    action: point("before-dialog"),
                    lease: lease.clone(),
                    socket: &mut panel,
                    recovery: Some(&mut recovery),
                },
                Ok(&app),
                geometry,
                capture,
            )
            .await;
        let data = result.structured_content.unwrap();
        let expected = if already_moved {
            "rejected_before_dispatch"
        } else {
            "not_activated"
        };
        assert_eq!(data["status"], expected);
        assert_eq!(data["input_dispatch"], "not_dispatched");
        assert_eq!(app.clicked.load(SeqCst), 0);
        assert_eq!(captures.get(), if already_moved { 1 } else { 2 });
        assert!(controller.state.lock().unwrap().last_screenshot.is_none());

        let (delivered, response) = tokio::join!(
            controller.deliver_pointer_recovery(lease.clone(), &mut panel, data, recovery.unwrap()),
            async {
                let size = client.read_u32().await.unwrap();
                let mut bytes = vec![0; size as usize];
                client.read_exact(&mut bytes).await.unwrap();
                serde_json::from_slice::<CallToolResult>(&bytes).unwrap()
            },
        );
        delivered.unwrap();
        let response = report.complete(response, true);
        let data = response.structured_content.unwrap();
        assert_eq!(data["recovery_frame"]["frame_id"], "recovery");
        assert_eq!(data["recovery_frame"]["keyboard_eligible"], false);
        let png = &response.content[1].as_image().unwrap().data;
        assert_eq!(STANDARD.decode(png).unwrap(), app.capture().unwrap().1);

        let reply = controller
            .input_action(
                InputRequest {
                    action: point("recovery"),
                    lease,
                    socket: &mut panel,
                    recovery: None,
                },
                Ok(&app),
                geometry,
                capture,
            )
            .await;
        assert_eq!(reply.structured_content.unwrap()["status"], "sent");
        assert_eq!(app.clicked.load(SeqCst), 1);
        assert!(controller.state.lock().unwrap().last_screenshot.is_none());
    }
}

#[tokio::test]
async fn handoff_discards_a_pointer_recovery_before_delivery() {
    let controller = Controller::new();
    let lease = controller.begin(InputPace::Immediate).unwrap();
    let (info, png) = test_capture().unwrap();
    let recovery = PointerRecovery {
        info,
        png,
        control_revision: *controller.control_revision.borrow(),
        input_revision: controller.state.lock().unwrap().input_revision,
    };
    controller
        .control_revision
        .send_modify(|revision| *revision += 1);
    let (mut client, mut panel) = UnixStream::pair().unwrap();
    let (delivered, response) = tokio::join!(
        controller.deliver_pointer_recovery(
            lease,
            &mut panel,
            json!({"status": "not_activated", "observe_before_retry": true}),
            recovery,
        ),
        async {
            let size = client.read_u32().await.unwrap();
            let mut bytes = vec![0; size as usize];
            client.read_exact(&mut bytes).await.unwrap();
            serde_json::from_slice::<CallToolResult>(&bytes).unwrap()
        },
    );
    delivered.unwrap();
    assert!(
        response
            .structured_content
            .unwrap()
            .get("recovery_frame")
            .is_none()
    );
    assert!(
        response
            .content
            .iter()
            .all(|block| block.as_image().is_none())
    );
    assert!(controller.state.lock().unwrap().last_screenshot.is_none());
}

#[tokio::test]
async fn paced_scroll_delivers_all_steps_despite_its_own_content_changes() {
    let immediate = reactive_action(false, reactive_scroll, InputPace::Immediate).await;
    assert_eq!(immediate.2, 6);
    let natural = reactive_action(false, reactive_scroll, InputPace::Natural).await;
    let slow = reactive_action(false, reactive_scroll, InputPace::Slow).await;

    assert_eq!(natural.2, 6, "all requested scroll steps should arrive");
    assert_eq!(slow.2, 6);
}

#[tokio::test]
async fn geometry_change_after_pixel_preflight_revokes_the_grant() {
    let (controller, session_id) = open_test_session();
    let generation = controller.state.lock().unwrap().generation;
    let lease = Lease {
        session_id: session_id.clone(),
        generation,
        current: controller.generation.subscribe(),
    };
    let app = SimulatedApp::default();
    let (_peer, mut socket) = UnixStream::pair().unwrap();
    let result = controller
        .input_action(
            InputRequest {
                action: Action::Click(crate::input::Point {
                    session_id,
                    frame_id: "before-dialog".into(),
                    x: 50,
                    y: 50,
                    verification_region: None,
                }),
                lease,
                socket: &mut socket,
                recovery: None,
            },
            Ok(&app),
            |_| {
                std::future::ready(Ok(FrameGeometry {
                    pixels: (200, 100),
                    cursor: None,
                }))
            },
            || std::future::ready(test_capture()),
        )
        .await
        .structured_content
        .unwrap();
    assert_eq!(result["status"], "rejected_before_dispatch");
    let state = controller.state.lock().unwrap();
    assert_ne!(state.generation, generation);
    assert!(state.last_screenshot.is_none());
    assert!(matches!(state.phase, Phase::Disconnected));
    assert_eq!(*app.counter.lock().unwrap(), 0);
}

#[tokio::test]
async fn final_activation_checks_expiry_and_dimensions_after_pointer_movement() {
    use crate::input::{Event, Sink};
    struct MovingApp {
        expire: bool,
        presses: std::sync::atomic::AtomicUsize,
    }
    impl Sink for &MovingApp {
        async fn send(&self, event: Event) -> Result<()> {
            if matches!(event, Event::Move(_, _)) && self.expire {
                tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
            }
            if matches!(event, Event::Button(PointerButton::Left, true)) {
                self.presses
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            Ok(())
        }
    }
    for expire in [false, true] {
        let (controller, session_id) = open_test_session();
        let generation = controller.state.lock().unwrap().generation;
        if expire {
            controller
                .state
                .lock()
                .unwrap()
                .last_screenshot
                .as_mut()
                .unwrap()
                .observed_at = std::time::Instant::now() - std::time::Duration::from_secs(29);
        }
        let lease = Lease {
            session_id: session_id.clone(),
            generation,
            current: controller.generation.subscribe(),
        };
        let app = MovingApp {
            expire,
            presses: 0.into(),
        };
        let captures = std::cell::Cell::new(0);
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let result = controller
            .input_action(
                InputRequest {
                    action: Action::Click(crate::input::Point {
                        session_id,
                        frame_id: "before-dialog".into(),
                        x: 50,
                        y: 50,
                        verification_region: None,
                    }),
                    lease,
                    socket: &mut socket,
                    recovery: None,
                },
                Ok(&app),
                |_| {
                    std::future::ready(Ok(FrameGeometry {
                        pixels: (100, 100),
                        cursor: None,
                    }))
                },
                || {
                    let n = captures.get();
                    captures.set(n + 1);
                    let frame = test_capture().map(|(mut info, png)| {
                        if n == 1 {
                            info.pixel_size = (200, 100);
                        }
                        (info, png)
                    });
                    std::future::ready(frame)
                },
            )
            .await
            .structured_content
            .unwrap();
        assert_eq!(result["status"], "not_activated");
        assert_eq!(result["input_dispatch"], "not_dispatched");
        assert_eq!(result["pointer_motion"], "dispatched");
        assert_eq!(app.presses.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(captures.get(), if expire { 1 } else { 2 });
        let state = controller.state.lock().unwrap();
        assert_eq!(matches!(state.phase, Phase::Disconnected), !expire);
        assert!(state.last_screenshot.is_none());
    }
}

#[tokio::test]
async fn revocation_during_final_capture_prevents_pointer_activation() {
    let (controller, session_id) = open_test_session();
    let generation = controller.state.lock().unwrap().generation;
    let lease = Lease {
        session_id: session_id.clone(),
        generation,
        current: controller.generation.subscribe(),
    };
    let app = SimulatedApp::default();
    let captures = std::cell::Cell::new(0);
    let (_peer, mut socket) = UnixStream::pair().unwrap();
    let result = controller
        .input_action(
            InputRequest {
                action: Action::Click(crate::input::Point {
                    session_id,
                    frame_id: "before-dialog".into(),
                    x: 50,
                    y: 50,
                    verification_region: None,
                }),
                lease,
                socket: &mut socket,
                recovery: None,
            },
            Ok(&app),
            |_| {
                std::future::ready(Ok(FrameGeometry {
                    pixels: (100, 100),
                    cursor: None,
                }))
            },
            || {
                let n = captures.get();
                captures.set(n + 1);
                if n == 1 {
                    controller.revoke(Some(generation), "Physical key");
                }
                std::future::ready(test_capture())
            },
        )
        .await
        .structured_content
        .unwrap();
    assert_eq!(result["status"], "not_activated");
    assert_eq!(result["input_dispatch"], "not_dispatched");
    assert_eq!(*app.counter.lock().unwrap(), 0);
    assert_eq!(captures.get(), 2);
}

#[derive(Default)]
struct SimulatedApp {
    counter: Mutex<usize>,
    dialog_open: std::sync::atomic::AtomicBool,
    text: Mutex<String>,
    fail_after: Option<crate::input::Event>,
    arrival: Option<bool>,
    events: Mutex<Vec<crate::input::Event>>,
}

impl crate::input::Sink for &SimulatedApp {
    async fn verify_pointer_position(&self, _: (u32, u32), _: (u32, u32)) -> Result<()> {
        match self.arrival {
            Some(false) => bail!(crate::input::PointerPositionChanged),
            Some(true) => tokio::time::sleep(std::time::Duration::from_millis(1100)).await,
            None => (),
        }
        Ok(())
    }

    async fn send(&self, event: crate::input::Event) -> Result<()> {
        use crate::input::Event;
        self.events.lock().unwrap().push(event);
        match event {
            Event::Button(PointerButton::Left, false) => {
                *self.counter.lock().unwrap() += 1;
                // Opening the dialog replaces the original button at these coordinates.
                self.dialog_open
                    .fetch_xor(true, std::sync::atomic::Ordering::Relaxed);
            }
            Event::Key(code, true) => {
                self.text
                    .lock()
                    .unwrap()
                    .push(char::from_u32(code as u32).unwrap());
            }
            _ => (),
        }
        // The compositor applied this event but its acknowledgement was lost.
        ensure!(self.fail_after != Some(event), "Lost acknowledgement");
        Ok(())
    }
}

async fn send_test_input(
    controller: &Controller,
    app: &SimulatedApp,
    action: Action,
    socket: &mut UnixStream,
) -> serde_json::Value {
    let lease = {
        let state = controller.state.lock().unwrap();
        Lease {
            session_id: state.session_id.clone(),
            generation: state.generation,
            current: controller.generation.subscribe(),
        }
    };
    controller
        .input_action(
            InputRequest {
                action,
                lease,
                socket,
                recovery: None,
            },
            Ok(app),
            |_| {
                std::future::ready(Ok(FrameGeometry {
                    pixels: (100, 100),
                    cursor: None,
                }))
            },
            || std::future::ready(test_capture()),
        )
        .await
        .structured_content
        .unwrap()
}

#[tokio::test]
async fn standalone_move_requires_observed_arrival_after_motion_acknowledgement() {
    let (controller, session_id) = open_test_session();
    let (_peer, mut socket) = UnixStream::pair().unwrap();
    let app = SimulatedApp {
        arrival: Some(false),
        ..Default::default()
    };
    let action = Action::MovePointer(crate::input::Point {
        session_id,
        frame_id: "before-dialog".into(),
        x: 50,
        y: 50,
        verification_region: None,
    });
    let result = send_test_input(&controller, &app, action, &mut socket).await;
    assert_eq!(result["status"], "outcome_unknown");
    assert_eq!(result["pointer_motion"], "dispatched");
    assert_eq!(
        app.events.lock().unwrap().as_slice(),
        [crate::input::Event::Move(50.5, 50.5)]
    );
}

fn drag(session_id: String) -> Action {
    Action::Drag(Drag {
        session_id,
        frame_id: "before-dialog".into(),
        start: DragPoint {
            x: 45,
            y: 50,
            verification_region: None,
        },
        end: DragPoint {
            x: 730,
            y: 300,
            verification_region: None,
        },
    })
}

#[tokio::test]
async fn drag_rechecks_both_regions_against_one_capture_before_motion_and_press() {
    for (changed_capture, changed_pixel) in [
        (0, (45, 50)),
        (0, (730, 300)),
        (1, (45, 50)),
        (1, (730, 300)),
        (2, (730, 300)),
    ] {
        let (controller, session_id) = open_test_session();
        let size = (800, 400);
        let encode = |image: &image::RgbImage| {
            let mut png = std::io::Cursor::new(Vec::new());
            image.write_to(&mut png, image::ImageFormat::Png).unwrap();
            png.into_inner()
        };
        let original = image::RgbImage::from_pixel(size.0, size.1, image::Rgb([255; 3]));
        let mut altered = original.clone();
        altered.put_pixel(changed_pixel.0, changed_pixel.1, image::Rgb([0; 3]));
        let before = encode(&original);
        let changed = encode(&altered);
        let lease = {
            let mut state = controller.state.lock().unwrap();
            let frame = state.last_screenshot.as_mut().unwrap();
            frame.pixels = size;
            frame.logical = Some((800, 400));
            frame.png = Arc::from(before.clone());
            Lease {
                session_id: session_id.clone(),
                generation: state.generation,
                current: controller.generation.subscribe(),
            }
        };
        let captures = std::cell::Cell::new(0);
        let app = SimulatedApp::default();
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let mut recovery = None;
        let response = controller
            .input_action(
                InputRequest {
                    action: drag(session_id),
                    lease,
                    socket: &mut socket,
                    recovery: Some(&mut recovery),
                },
                Ok(&app),
                |_| {
                    std::future::ready(Ok(FrameGeometry {
                        pixels: size,
                        cursor: None,
                    }))
                },
                || {
                    let index = captures.get();
                    captures.set(index + 1);
                    let png = if index == changed_capture {
                        &changed
                    } else {
                        &before
                    };
                    std::future::ready(Ok((CaptureInfo::test_frame("compared", size), png.clone())))
                },
            )
            .await
            .structured_content
            .unwrap();
        let events = app.events.lock().unwrap();
        let start = Event::Move(45.5, 50.5);
        match changed_capture {
            0 => {
                assert_eq!(response["status"], "rejected_before_dispatch");
                assert!(events.is_empty());
            }
            1 => {
                assert_eq!(response["status"], "not_activated");
                assert_eq!(events.as_slice(), [start]);
            }
            _ => {
                assert_eq!(response["status"], "sent");
                assert_eq!(response["drag_end_verified"], true);
                assert_eq!(response["drag_release"], "dispatched");
                assert_eq!(
                    events.as_slice(),
                    [
                        start,
                        Event::Button(PointerButton::Left, true),
                        Event::Move(730.5, 300.5),
                        Event::Button(PointerButton::Left, false),
                    ]
                );
            }
        }
        assert_eq!(captures.get(), (changed_capture + 1).min(2));
        assert_eq!(recovery.is_some(), changed_capture < 2);
        assert!(controller.state.lock().unwrap().last_screenshot.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn drag_waits_for_a_blinking_caret_to_restore_the_exact_frame() {
    for persistent in [false, true] {
        let (controller, session_id) = open_test_session();
        let lease = Lease {
            session_id: session_id.clone(),
            generation: controller.state.lock().unwrap().generation,
            current: controller.generation.subscribe(),
        };
        let Action::Drag(mut request) = drag(session_id) else {
            unreachable!()
        };
        request.end.x = 73;
        request.end.y = 50;
        let mut caret = image::RgbImage::from_pixel(100, 100, image::Rgb([255; 3]));
        for y in 25..42 {
            caret.put_pixel(4, y, image::Rgb([0; 3]));
        }
        let mut png = std::io::Cursor::new(Vec::new());
        caret.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let captures = std::cell::Cell::new(0);
        let app = SimulatedApp::default();
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let response = controller
            .input_action(
                InputRequest {
                    action: Action::Drag(request),
                    lease,
                    socket: &mut socket,
                    recovery: None,
                },
                Ok(&app),
                |_| {
                    std::future::ready(Ok(FrameGeometry {
                        pixels: (100, 100),
                        cursor: None,
                    }))
                },
                || {
                    let i = captures.get();
                    captures.set(i + 1);
                    let mut capture = test_capture().unwrap();
                    if persistent || i == 0 || i == 2 {
                        capture.1.clone_from(png.get_ref());
                    }
                    std::future::ready(Ok(capture))
                },
            )
            .await
            .structured_content
            .unwrap();
        assert_eq!(captures.get(), 4);
        assert_eq!(*app.counter.lock().unwrap(), usize::from(!persistent));
        assert_eq!(
            response["input_dispatch"],
            if persistent {
                "not_dispatched"
            } else {
                "dispatched"
            }
        );
    }
}

#[tokio::test]
async fn drag_reports_uncertain_press_motion_or_release() {
    let start = Event::Move(45.5, 50.5);
    let down = Event::Button(PointerButton::Left, true);
    let end = Event::Move(73.5, 30.5);
    let up = Event::Button(PointerButton::Left, false);
    for (failure, activation, motion, release) in [
        (down, "unknown", "not_dispatched", "dispatched"),
        (end, "dispatched", "unknown", "dispatched"),
        (up, "dispatched", "dispatched", "unknown"),
    ] {
        let (controller, session_id) = open_test_session();
        let Action::Drag(mut request) = drag(session_id) else {
            unreachable!()
        };
        request.end.x = 73;
        request.end.y = 30;
        let app = SimulatedApp {
            fail_after: Some(failure),
            ..Default::default()
        };
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let result = send_test_input(&controller, &app, Action::Drag(request), &mut socket).await;
        assert_eq!(result["status"], "outcome_unknown");
        assert_eq!(result["observe_before_retry"], true);
        assert_eq!(result["input_dispatch"], activation);
        assert_eq!(result["drag_motion"], motion);
        assert_eq!(result["drag_release"], release);
        assert_eq!(result["drag_end_verified"], failure == up);
        let events = app.events.lock().unwrap();
        if failure == down {
            assert_eq!(events.as_slice(), [start, down, up]);
        } else {
            assert_eq!(events.as_slice(), [start, down, end, up]);
        }
    }
}

#[tokio::test]
async fn local_activity_during_drag_releases_before_returning_the_desktop_slot() {
    struct LocalTakeover<'a> {
        controller: &'a Controller,
        generation: u64,
        app: SimulatedApp,
    }

    impl crate::input::Sink for LocalTakeover<'_> {
        async fn send(&self, event: Event) -> Result<()> {
            (&self.app).send(event).await?;
            if event == Event::Move(73.5, 30.5) {
                self.controller.activity(self.generation, "active");
            }
            if event == Event::Button(PointerButton::Left, false) {
                assert!(self.controller.desktop_slot.try_acquire().is_err());
            }
            Ok(())
        }
    }

    let (controller, session_id) = open_test_session();
    let generation = controller.state.lock().unwrap().generation;
    let app = LocalTakeover {
        controller: &controller,
        generation,
        app: SimulatedApp::default(),
    };
    let Action::Drag(mut request) = drag(session_id.clone()) else {
        unreachable!()
    };
    request.end.x = 73;
    request.end.y = 30;
    let lease = Lease {
        session_id,
        generation,
        current: controller.generation.subscribe(),
    };
    let (_peer, mut socket) = UnixStream::pair().unwrap();
    let response = controller
        .input_action(
            InputRequest {
                action: Action::Drag(request),
                lease,
                socket: &mut socket,
                recovery: None,
            },
            Ok(app),
            |_| {
                std::future::ready(Ok(FrameGeometry {
                    pixels: (100, 100),
                    cursor: None,
                }))
            },
            || std::future::ready(test_capture()),
        )
        .await
        .structured_content
        .unwrap();
    assert_eq!(response["status"], "drag_interrupted");
    assert_eq!(response["input_dispatch"], "dispatched");
    assert_eq!(response["drag_motion"], "dispatched");
    assert_eq!(response["drag_end_verified"], false);
    assert_eq!(response["drag_release"], "dispatched");
    assert!(controller.desktop_slot.try_acquire().is_ok());
}

fn test_capture() -> Result<(CaptureInfo, Vec<u8>)> {
    let image = image::RgbImage::from_pixel(100, 100, image::Rgb([255, 255, 255]));
    let mut png = std::io::Cursor::new(Vec::new());
    image.write_to(&mut png, image::ImageFormat::Png)?;
    Ok((
        CaptureInfo::test_frame("before-dialog", (100, 100)),
        png.into_inner(),
    ))
}

fn open_test_session() -> (Controller, String) {
    let controller = Controller::new();
    let lease = controller.begin(InputPace::Immediate).unwrap();
    controller.state.lock().unwrap().last_screenshot = Some(FrameTarget {
        id: "before-dialog".into(),
        pixels: (100, 100),
        logical: Some((100, 100)),
        observed_at: std::time::Instant::now(),
        png: Arc::from(test_capture().unwrap().1),
        focus: None,
    });
    (controller, lease.session_id)
}

#[test]
fn live_navigation_preference_changes_guidance_and_preserves_the_grant() {
    let controller = Controller::new();
    let lease = controller.begin(InputPace::Immediate).unwrap();
    controller.publish_sharing(lease.generation, Session::ViewOnlyFixture, "test display");
    let before = controller.status().structured_content.unwrap();
    assert_eq!(before["status"], "sharing");
    assert_eq!(before["control_state"], "view_only");
    assert_eq!(before["emulate_human_navigation"], true);
    assert!(before["navigation_guidance"].is_string());

    controller
        .model
        .lock()
        .unwrap()
        .set_emulate_human_navigation(false);
    let after = controller.status().structured_content.unwrap();
    assert_eq!(after["emulate_human_navigation"], false);
    assert_ne!(before["navigation_guidance"], after["navigation_guidance"]);
    for field in [
        "session_id",
        "control_enabled",
        "control_state",
        "control_revision",
        "supports_drag",
    ] {
        assert_eq!(before[field], after[field], "{field}");
    }
}

#[test]
fn verified_model_envelope_cannot_be_dispatched_by_legacy_panel() {
    #[allow(dead_code)]
    #[derive(serde::Deserialize)]
    enum Legacy {
        Description,
        Natural(serde_json::Value),
    }
    let wire = serde_json::to_vec(&Request::VerifiedModel(Box::new(Request::Description))).unwrap();
    assert!(serde_json::from_slice::<Legacy>(&wire).is_err());
    let result = serde_json::from_slice::<Request>(&wire).unwrap();
    assert!(matches!(result, Request::VerifiedModel(child) if child.uses_model()));
}

#[test]
fn legacy_oversized_panel_image_is_rejected_by_the_adapter() {
    let legacy = CallToolResult::success(vec![
        ContentBlock::image("A".repeat(16 * 1024 * 1024), "image/png"),
        ContentBlock::text(r#"{"source":"wayland","pipewire_node_id":42}"#),
    ]);
    let result = screenshot_on_wire(legacy).unwrap();
    assert_eq!(result.is_error, Some(true));
    assert!(
        result
            .content
            .iter()
            .all(|block| block.as_image().is_none())
    );
}

#[tokio::test]
async fn partial_keyboard_reply_distinguishes_confirmed_prefix_and_missing_acknowledgement() {
    let (controller, session_id) = open_test_session();
    let (_peer, mut socket) = UnixStream::pair().unwrap();
    let app = SimulatedApp {
        fail_after: Some(crate::input::Event::Key('b' as i32, true)),
        ..Default::default()
    };
    let response = send_test_input(
        &controller,
        &app,
        Action::TypeText(crate::input::Text {
            expected_focus_ref: None,
            target_ref: None,
            session_id,
            frame_id: None,
            text: "abc".into(),
            idempotency_key: None,
        }),
        &mut socket,
    )
    .await;
    assert_eq!(*app.text.lock().unwrap(), "ab");
    assert_eq!(response["key_events_confirmed"], 1);
    assert_eq!(response["input_event_outcome_unknown"], true);
    assert_eq!(response["observe_before_retry"], true);
}

#[tokio::test]
async fn cursor_displacement_or_expiry_during_arrival_check_prevents_activation() {
    for slow in [false, true] {
        let (controller, session_id) = open_test_session();
        let generation = controller.state.lock().unwrap().generation;
        if slow {
            controller
                .state
                .lock()
                .unwrap()
                .last_screenshot
                .as_mut()
                .unwrap()
                .observed_at -= std::time::Duration::from_secs(29);
        }
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let app = SimulatedApp {
            arrival: Some(slow),
            ..Default::default()
        };
        let result = send_test_input(
            &controller,
            &app,
            Action::MoveAndClick(crate::input::Point {
                session_id,
                frame_id: "before-dialog".to_owned(),
                x: 50,
                y: 50,
                verification_region: None,
            }),
            &mut socket,
        )
        .await;
        let events = app.events.lock().unwrap();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, crate::input::Event::Move(_, _)))
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, crate::input::Event::Button(..)))
        );
        assert_ne!(result["status"], "sent");
        if !slow {
            assert_eq!(controller.state.lock().unwrap().generation, generation);
        }
    }
}

#[tokio::test]
async fn click_consumes_the_frame_even_if_acknowledgement_is_lost() {
    for lose_reply in [false, true] {
        let (controller, session_id) = open_test_session();
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let app = SimulatedApp {
            fail_after: lose_reply
                .then_some(crate::input::Event::Button(PointerButton::Left, false)),
            ..Default::default()
        };
        let click = || {
            Action::Click(crate::input::Point {
                session_id: session_id.clone(),
                frame_id: "before-dialog".into(),
                x: 50,
                y: 50,
                verification_region: None,
            })
        };
        let first = send_test_input(&controller, &app, click(), &mut socket).await;
        if lose_reply {
            assert_eq!(first["status"], "outcome_unknown");
            assert_eq!(first["observe_before_retry"], true);
        } else {
            assert_eq!(first["status"], "sent");
        }
        assert!(controller.state.lock().unwrap().last_screenshot.is_none());
        let second = send_test_input(&controller, &app, click(), &mut socket).await;
        assert_eq!(second["status"], "rejected_before_dispatch");
        assert_eq!(*app.counter.lock().unwrap(), 1);
        assert!(app.dialog_open.load(std::sync::atomic::Ordering::Relaxed));
    }
}

fn verified_test_request(session_id: String) -> crate::input::VerifiedClick {
    crate::input::VerifiedClick {
        point: crate::input::Point {
            session_id,
            frame_id: "before-dialog".into(),
            x: 50,
            y: 50,
            verification_region: None,
        },
        expected_result: crate::verification::click::ExpectedResult {
            control: ControlQuery {
                name: "Preview".into(),
                role: Some("button".into()),
            },
            timeout_ms: Some(300),
        },
    }
}

async fn verify_test_click<H>(
    controller: &Controller,
    app: &SimulatedApp,
    socket: &mut UnixStream,
    lookup: impl Fn(ControlQuery) -> H,
) -> serde_json::Value
where
    H: Future<Output = Result<Vec<AccessibleControl>, String>>,
{
    verify_scoped_test_click(controller, app, socket, |query| {
        let reply = lookup(query);
        async move { reply.await.map(observation) }
    })
    .await
}

async fn verify_scoped_test_click<H>(
    controller: &Controller,
    app: &SimulatedApp,
    socket: &mut UnixStream,
    lookup: impl Fn(ControlQuery) -> H,
) -> serde_json::Value
where
    H: Future<Output = Result<ControlObservation, String>>,
{
    let lease = {
        let state = controller.state.lock().unwrap();
        Lease {
            session_id: state.session_id.clone(),
            generation: state.generation,
            current: controller.generation.subscribe(),
        }
    };
    controller
        .input_action_observing(
            InputRequest {
                action: Action::MoveAndClickVerified(verified_test_request(
                    lease.session_id.clone(),
                )),
                lease,
                socket,
                recovery: None,
            },
            Ok(app),
            |needs_cursor| {
                assert_eq!(
                    needs_cursor,
                    controller.state.lock().unwrap().input_pace != InputPace::Immediate
                );
                std::future::ready(Ok(FrameGeometry {
                    pixels: (100, 100),
                    cursor: None,
                }))
            },
            || std::future::ready(test_capture()),
            lookup,
            |_, _| {
                std::future::ready(Err(AccessibleTargetFailure::unavailable(
                    "This test uses a screenshot target.",
                )))
            },
        )
        .await
        .structured_content
        .unwrap()
}

fn observation(controls: Vec<AccessibleControl>) -> ControlObservation {
    ControlObservation {
        window: EvidenceWindow { pid: 20, xid: 10 },
        controls,
    }
}

#[tokio::test(start_paused = true)]
async fn an_existing_control_in_the_newly_focused_app_cannot_verify_a_click() {
    let (controller, _) = open_test_session();
    let (_peer, mut socket) = UnixStream::pair().unwrap();
    let app = SimulatedApp::default();
    let response = verify_scoped_test_click(&controller, &app, &mut socket, |_| {
        let before = *app.counter.lock().unwrap() == 0;
        let observed = if before {
            observation(Vec::new())
        } else {
            ControlObservation {
                window: EvidenceWindow { pid: 21, xid: 11 },
                controls: vec![preview_control()],
            }
        };
        std::future::ready(Ok(observed))
    })
    .await;
    assert_eq!(response["input_dispatch"], "dispatched");
    assert_eq!(response["verification"]["status"], "unavailable");
    assert_eq!(response["observe_before_retry"], true);
}

#[tokio::test(start_paused = true)]
async fn result_verification_requires_the_same_window_even_for_a_same_app_dialog() {
    let query = ControlQuery {
        name: "Preview".into(),
        role: Some("button".into()),
    };
    let baseline = check_click_result_absent(std::future::ready(Ok(observation(Vec::new()))), None)
        .await
        .unwrap();
    for after in [
        EvidenceWindow { pid: 21, xid: 11 },
        EvidenceWindow { pid: 20, xid: 11 },
        baseline,
    ] {
        let result =
            observe_click_result(query.clone(), Duration::from_millis(250), baseline, |_| {
                std::future::ready(Ok(ControlObservation {
                    window: after,
                    controls: vec![preview_control()],
                }))
            })
            .await;
        assert_eq!(
            matches!(result, Verification::Verified { .. }),
            after == baseline
        );
        if after != baseline {
            assert!(matches!(result, Verification::Unavailable { .. }));
        }
        let absent = ControlObservation {
            window: after,
            controls: Vec::new(),
        };
        assert_eq!(
            check_click_result_absent(std::future::ready(Ok(absent)), Some(baseline))
                .await
                .is_ok(),
            after == baseline
        );
    }
}

fn preview_control() -> AccessibleControl {
    AccessibleControl {
        name: "Preview".into(),
        role: "button".into(),
        state: crate::observation::ControlState::Enabled,
        bounds: crate::verification::Region {
            x: 10,
            y: 10,
            width: 50,
            height: 20,
        },
    }
}

fn test_accessible_target(object: &str) -> AccessibleTarget {
    let display = x11::Geometry {
        x: 0,
        y: 0,
        width: 100,
        height: 100,
    };
    AccessibleTarget {
        scope: x11::AccessibilityScope {
            focus: 10,
            xid: 10,
            pid: 20,
            monitor: display,
            window: display,
            content: None,
            frame: None,
            title: None,
            wm_frame: None,
        },
        checked: None,
        focused: None,
        matched: MatchedControl::for_test(preview_control(), object),
    }
}

#[tokio::test(start_paused = true)]
async fn reference_checkbox_checks_before_motion_before_press_and_after_release() {
    let token = uuid::Uuid::new_v4().to_string();
    for (scenario, presses, status, verified) in [
        ("already", 0, "already_satisfied", "verified"),
        ("hover", 0, "already_satisfied", "verified"),
        ("normal", 1, "sent", "verified"),
        ("unchanged", 1, "sent", "timed_out"),
        ("mixed", 0, "unverifiable", "not_attempted"),
        ("recycled", 0, "stale_ref", "not_attempted"),
    ] {
        let controller = Controller::new();
        let lease = controller.begin(InputPace::Slow).unwrap();
        let app = SimulatedApp::default();
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let click =
            serde_json::from_value(json!({"session_id":lease.session_id, "target_ref":token,
            "transition":{"from":{"checked":false},"to":{"checked":true}}}))
            .unwrap();
        let output = controller
            .input_action_observing(
                InputRequest {
                    action: Action::ClickAccessible(click),
                    lease,
                    socket: &mut socket,
                    recovery: None,
                },
                Ok(&app),
                |_| {
                    std::future::ready(Ok(FrameGeometry {
                        pixels: (100, 100),
                        cursor: Some((1, 1)),
                    }))
                },
                || -> std::future::Ready<Result<(CaptureInfo, Vec<u8>)>> {
                    panic!("semantic capture")
                },
                |_| std::future::ready(Err("unexpected named lookup".to_owned())),
                |selector, arrived| {
                    let AccessibleClickTarget::Reference(value, _) = selector else {
                        panic!("reference expected")
                    };
                    assert_eq!(value, token);
                    if scenario == "recycled" && arrived {
                        return std::future::ready(Err(AccessibleTargetFailure::new(
                            "stale_ref",
                            "Row changed.",
                        )));
                    }
                    let mut target = test_accessible_target("/checkbox");
                    target.matched.control.role = "check_box".into();
                    target.checked = (scenario != "mixed").then(|| {
                        scenario == "already"
                            || (scenario == "hover" && arrived)
                            || (scenario == "normal" && *app.counter.lock().unwrap() > 0)
                    });
                    std::future::ready(Ok(target))
                },
            )
            .await
            .structured_content
            .unwrap();
        assert_eq!(output["status"], status, "{scenario}: {output}");
        assert_eq!(
            output["verification"]["status"], verified,
            "{scenario}: {output}"
        );
        assert_eq!(*app.counter.lock().unwrap(), presses, "{scenario}");
        if presses == 0 {
            assert_eq!(output["input_dispatch"], "not_dispatched");
        }
        if scenario == "hover" {
            assert_eq!(output["pointer_motion"], "dispatched");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn targeted_typing_stops_at_the_first_unit_after_field_focus_loss() {
    let controller = Controller::new();
    let lease = controller.begin(InputPace::Slow).unwrap();
    controller.state.lock().unwrap().needs_observation = true;
    let app = SimulatedApp::default();
    let (_peer, mut socket) = UnixStream::pair().unwrap();
    let text = serde_json::from_value(
        json!({"session_id":lease.session_id, "target_ref":uuid::Uuid::new_v4().to_string(),
        "idempotency_key":"typing-1","text":"abc"}),
    )
    .unwrap();
    let result = controller
        .input_action_observing(
            InputRequest {
                action: Action::TypeText(text),
                lease,
                socket: &mut socket,
                recovery: None,
            },
            Ok(&app),
            |_| std::future::ready(Err(anyhow::anyhow!("unexpected geometry"))),
            || -> std::future::Ready<Result<(CaptureInfo, Vec<u8>)>> { panic!("semantic capture") },
            |_| std::future::ready(Err("unexpected named lookup".to_owned())),
            |selector, _| {
                assert!(matches!(
                    selector,
                    AccessibleClickTarget::Reference(_, ReferenceUse::Type)
                ));
                std::future::ready(if app.text.lock().unwrap().is_empty() {
                    Ok(test_accessible_target("/field"))
                } else {
                    Err(AccessibleTargetFailure::new(
                        "unfocused",
                        "Field focus changed",
                    ))
                })
            },
        )
        .await
        .structured_content
        .unwrap();
    assert_eq!(*app.text.lock().unwrap(), "a");
    assert_eq!(result["key_events_confirmed"], 1);
    assert_eq!(result["input_event_outcome_unknown"], false);
    assert_eq!(result["reason_code"], "unfocused");
    assert_eq!(
        app.events.lock().unwrap().as_slice(),
        [Event::Key(97, true), Event::Key(97, false)]
    );
}

#[tokio::test(start_paused = true)]
async fn targeted_typing_releases_input_on_interrupted_native_call_and_honors_existing_holds() {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct PendingKey {
        submitted: tokio::sync::Notify,
        modifier_down: AtomicBool,
    }
    impl crate::input::Sink for &PendingKey {
        async fn send(&self, event: Event) -> Result<()> {
            assert_eq!(event, Event::Key(65, true));
            self.modifier_down.store(true, Ordering::SeqCst);
            self.submitted.notify_one();
            std::future::pending().await
        }
        async fn release(&self, event: Event) -> Result<()> {
            assert_eq!(event, Event::Key(65, true));
            assert!(self.modifier_down.swap(false, Ordering::SeqCst));
            Ok(())
        }
    }
    for independent_hold in [false, true] {
        let controller = Controller::new();
        let lease = controller.begin(InputPace::Slow).unwrap();
        let generation = lease.generation;
        controller.key_hold_active.send_replace(independent_hold);
        let sink = PendingKey {
            submitted: tokio::sync::Notify::new(),
            modifier_down: AtomicBool::new(false),
        };
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let text = serde_json::from_value(json!({"session_id":lease.session_id, "target_ref":uuid::Uuid::new_v4().to_string(), "text":"ABC"})).unwrap();
        let request = controller.input_action_observing(
            InputRequest {
                action: Action::TypeText(text),
                lease,
                socket: &mut socket,
                recovery: None,
            },
            Ok(&sink),
            |_| std::future::ready(Err(anyhow::anyhow!("unexpected geometry"))),
            || -> std::future::Ready<Result<(CaptureInfo, Vec<u8>)>> { panic!("semantic capture") },
            |_| std::future::ready(Err("unexpected named lookup".to_owned())),
            |_, _| {
                assert!(!independent_hold);
                std::future::ready(Ok(test_accessible_target("/field")))
            },
        );
        tokio::pin!(request);
        if !independent_hold {
            tokio::select! {
                _ = &mut request => panic!("native event should be in flight"),
                _ = sink.submitted.notified() => controller.activity(generation,"active"),
            }
        }
        let response = request.await.structured_content.unwrap();
        assert_eq!(response["input_event_outcome_unknown"], !independent_hold);
        assert_eq!(response["key_events_confirmed"], 0);
        assert!(!sink.modifier_down.load(Ordering::SeqCst));
    }
}

#[tokio::test(start_paused = true)]
async fn accessible_click_observes_its_target_live_and_uses_the_selected_pace() {
    use crate::input::{AccessibleClick, Event};

    for pace in [
        InputPace::Immediate,
        InputPace::Natural,
        InputPace::NaturalFast,
        InputPace::Slow,
    ] {
        let controller = Controller::new();
        let lease = controller.begin(pace).unwrap();
        controller.state.lock().unwrap().needs_observation = true;
        let request = AccessibleClick {
            expected_focus_ref: None,
            target_ref: None,
            transition: None,
            window_frame_id: None,
            session_id: lease.session_id.clone(),
            _image_result: (),
            control: Some(ControlQuery {
                name: "Preview".into(),
                role: Some("button".into()),
            }),
            expected_result: (pace == InputPace::Slow).then(|| {
                crate::verification::click::ExpectedResult {
                    control: ControlQuery {
                        name: "Opened".into(),
                        role: None,
                    },
                    timeout_ms: Some(300),
                }
            }),
        };
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let app = SimulatedApp::default();
        let checks = std::cell::Cell::new(0);
        let result_checks = std::cell::Cell::new(0);
        let reply = controller
            .input_action_observing(
                InputRequest {
                    action: Action::ClickAccessible(request),
                    lease,
                    socket: &mut socket,
                    recovery: None,
                },
                Ok(&app),
                |needs_cursor| {
                    assert_eq!(needs_cursor, pace != InputPace::Immediate);
                    std::future::ready(Ok(FrameGeometry {
                        pixels: (100, 100),
                        cursor: Some((1, 1)),
                    }))
                },
                || -> std::future::Ready<Result<(CaptureInfo, Vec<u8>)>> {
                    panic!("An accessible click must not capture a screenshot")
                },
                |query| {
                    assert_eq!(query.name, "Opened");
                    assert_eq!(pace, InputPace::Slow);
                    let check = result_checks.get();
                    result_checks.set(check + 1);
                    let events = app.events.lock().unwrap();
                    std::future::ready(Ok(observation(match check {
                        0 => {
                            assert!(events.is_empty());
                            Vec::new()
                        }
                        1 => {
                            assert_eq!(events.last(), Some(&Event::Move(35.5, 20.5)));
                            Vec::new()
                        }
                        _ => {
                            assert_eq!(
                                events.last(),
                                Some(&Event::Button(PointerButton::Left, false))
                            );
                            vec![AccessibleControl {
                                name: "Opened".into(),
                                ..preview_control()
                            }]
                        }
                    })))
                },
                |selector, pointer_arrived| {
                    match selector {
                        AccessibleClickTarget::Reference(..) => panic!("unexpected reference"),
                        AccessibleClickTarget::Control(query) => {
                            assert_eq!(query.name, "Preview")
                        }
                    }
                    let events = app.events.lock().unwrap();
                    let check = checks.get();
                    checks.set(check + 1);
                    assert_eq!(pointer_arrived, check == 1);
                    if pointer_arrived {
                        assert_eq!(events.last(), Some(&Event::Move(35.5, 20.5)));
                        assert_eq!(events.len() == 1, pace == InputPace::Immediate);
                    } else {
                        assert!(events.is_empty());
                    }
                    std::future::ready(Ok(test_accessible_target("/preview")))
                },
            )
            .await;
        let reply = reply.structured_content.unwrap();
        assert_eq!(reply["status"], "sent");
        assert_eq!(reply["input_dispatch"], "dispatched");
        assert_eq!(reply["source"], "accessibility");
        assert_eq!(checks.get(), 2);
        if pace == InputPace::Slow {
            assert_eq!(result_checks.get(), 3);
            assert_eq!(reply["verification"]["status"], "verified");
        } else {
            assert_eq!(result_checks.get(), 0);
        }
        let events = app.events.lock().unwrap();
        assert_eq!(
            events[events.len() - 2..],
            [
                Event::Button(PointerButton::Left, true),
                Event::Button(PointerButton::Left, false)
            ]
        );
        let state = controller.state.lock().unwrap();
        assert!(state.last_screenshot.is_none());
        assert!(state.needs_observation);
    }
}

#[tokio::test(start_paused = true)]
async fn scoped_accessible_click_rejects_stale_or_different_native_focus_before_motion() {
    use crate::input::{AccessibleClick, KeyboardFocus};

    for (window, leaf, invalidated, send) in [
        (10, 10, true, false),
        (11, 10, false, false),
        (10, 11, false, false),
        (10, 10, false, true),
    ] {
        let controller = Controller::new();
        let lease = controller.begin(InputPace::Immediate).unwrap();
        let token = {
            let mut state = controller.state.lock().unwrap();
            let token = state.remember_keyboard_focus(
                KeyboardFocus {
                    leaf,
                    managed_window: Some(window),
                },
                std::time::Instant::now(),
                None,
            );
            if invalidated {
                state.input_revision += 1;
            }
            token
        };
        let action = Action::ClickAccessible(AccessibleClick {
            session_id: lease.session_id.clone(),
            control: Some(ControlQuery {
                name: "Preview".into(),
                role: Some("button".into()),
            }),
            window_frame_id: Some(token),
            _image_result: (),
            target_ref: None,
            transition: None,
            expected_result: None,
            expected_focus_ref: None,
        });
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let app = SimulatedApp::default();
        let lookups = std::cell::Cell::new(0);
        let response = controller
            .input_action_observing(
                InputRequest {
                    action,
                    lease,
                    socket: &mut socket,
                    recovery: None,
                },
                Ok(&app),
                |_| {
                    assert!(
                        send,
                        "a rejected click must stop before requesting geometry"
                    );
                    std::future::ready(Ok(FrameGeometry {
                        pixels: (100, 100),
                        cursor: None,
                    }))
                },
                || std::future::ready(test_capture()),
                |_| std::future::ready(Err("unexpected result lookup".into())),
                |selector, arrived| {
                    assert!(matches!(selector, AccessibleClickTarget::Control(_)));
                    assert_eq!(arrived, lookups.get() == 1);
                    lookups.set(lookups.get() + 1);
                    std::future::ready(Ok(test_accessible_target("/preview")))
                },
            )
            .await
            .structured_content
            .unwrap();
        if send {
            assert_eq!(lookups.get(), 2);
            assert_eq!(response["status"], "sent");
            assert_eq!(*app.counter.lock().unwrap(), 1);
        } else {
            assert_eq!(lookups.get(), usize::from(!invalidated));
            assert_eq!(response["status"], "rejected_before_dispatch");
            assert_eq!(response["pointer_motion"], "not_dispatched");
            assert!(app.events.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn accessible_click_does_not_activate_a_replacement_or_ambiguous_target() {
    use crate::input::{AccessibleClick, Event};

    for (initial_ambiguity, choices_verified) in [(true, false), (true, true), (false, false)] {
        let candidates = vec![
            json!({"ref":"work", "groups":["Work"]}),
            json!({"ref":"personal", "groups":["Personal"]}),
        ];
        let (controller, session_id) = open_test_session();
        let generation = controller.state.lock().unwrap().generation;
        let request = Action::ClickAccessible(AccessibleClick {
            expected_focus_ref: None,
            target_ref: None,
            transition: None,
            window_frame_id: None,
            session_id: session_id.clone(),
            control: Some(ControlQuery {
                name: "Preview".into(),
                role: Some("button".into()),
            }),
            _image_result: (),
            expected_result: None,
        });
        let lease = Lease {
            generation,
            session_id,
            current: controller.generation.subscribe(),
        };
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let app = SimulatedApp::default();
        let reply = controller
            .input_action_observing(
                InputRequest {
                    action: request,
                    lease,
                    socket: &mut socket,
                    recovery: None,
                },
                Ok(&app),
                |_| {
                    std::future::ready(Ok(FrameGeometry {
                        pixels: (100, 100),
                        cursor: None,
                    }))
                },
                || -> std::future::Ready<Result<(CaptureInfo, Vec<u8>)>> {
                    panic!("An accessible click must not capture a screenshot")
                },
                |_| -> std::future::Ready<Result<ControlObservation, String>> {
                    panic!("No click result was requested")
                },
                |_, pointer_arrived| {
                    std::future::ready(if initial_ambiguity {
                        assert!(!pointer_arrived);
                        let mut failure =
                            AccessibleTargetFailure::new("ambiguous", "Multiple matches");
                        if choices_verified {
                            failure.candidates = candidates.clone();
                        }
                        Err(failure)
                    } else if pointer_arrived {
                        Ok(test_accessible_target("/replacement"))
                    } else {
                        Ok(test_accessible_target("/original"))
                    })
                },
            )
            .await;
        assert_eq!(reply.is_error, Some(true));
        let reply = reply.structured_content.unwrap();
        if choices_verified {
            assert_eq!(reply["candidates"], json!(candidates));
            assert!(
                reply["next_action"]
                    .as_str()
                    .unwrap()
                    .contains("target_ref")
            );
        } else {
            assert!(reply.get("candidates").is_none());
        }
        assert_eq!(
            reply["status"],
            if initial_ambiguity {
                "ambiguous"
            } else {
                "unavailable"
            }
        );
        assert_eq!(reply["input_dispatch"], "not_dispatched");
        assert_eq!(reply["screenshot_fallback"], !initial_ambiguity);
        let events = app.events.lock().unwrap();
        if initial_ambiguity {
            assert!(events.is_empty());
        } else {
            assert_eq!(*events, [Event::Move(35.5, 20.5)]);
        }
        let state = controller.state.lock().unwrap();
        assert_eq!(state.generation, generation);
        assert_eq!(state.last_screenshot.is_some(), initial_ambiguity);
    }
}

#[tokio::test(start_paused = true)]
async fn verified_click_uses_a_new_unique_result_after_button_release() {
    let (controller, _) = open_test_session();
    controller.state.lock().unwrap().input_pace = InputPace::Slow;
    let (_peer, mut socket) = UnixStream::pair().unwrap();
    let app = SimulatedApp::default();
    let scans = std::cell::Cell::new(0);
    let result = verify_test_click(&controller, &app, &mut socket, |query| {
        assert_eq!(query.name, "Preview");
        let scan = scans.get();
        scans.set(scan + 1);
        assert_eq!(*app.counter.lock().unwrap(), usize::from(scan >= 2));
        std::future::ready(Ok(match scan {
            0 | 1 => Vec::new(),
            2 => vec![preview_control(), preview_control()],
            _ => vec![preview_control()],
        }))
    })
    .await;
    assert_eq!(result["status"], "sent");
    assert_eq!(result["input_dispatch"], "dispatched");
    assert_eq!(result["verification"]["status"], "verified");
    assert_eq!(result["verification"]["source"], "accessibility");
    assert_eq!(result["verification"]["control"]["name"], "Preview");
    assert_eq!(scans.get(), 4);
    assert_eq!(
        *app.events.lock().unwrap(),
        [
            crate::input::Event::Move(50.5, 50.5),
            crate::input::Event::Button(PointerButton::Left, true),
            crate::input::Event::Button(PointerButton::Left, false),
        ]
    );
    assert!(controller.state.lock().unwrap().last_screenshot.is_none());
}

#[tokio::test(start_paused = true)]
async fn verified_paced_click_rechecks_hover_and_observes_after_release() {
    use crate::input::Event;

    enum HoverEffect {
        None,
        TargetChanged,
        PreviewAppeared,
    }

    for hover in [
        HoverEffect::None,
        HoverEffect::TargetChanged,
        HoverEffect::PreviewAppeared,
    ] {
        let (controller, session_id) = open_test_session();
        let generation = {
            let mut state = controller.state.lock().unwrap();
            state.input_pace = InputPace::Natural;
            state.generation
        };
        let lease = Lease {
            session_id: session_id.clone(),
            generation,
            current: controller.generation.subscribe(),
        };
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let app = SimulatedApp::default();
        let captures = std::cell::RefCell::new(Vec::new());
        let scans = std::cell::RefCell::new(Vec::new());
        let result = controller
            .input_action_observing(
                InputRequest {
                    action: Action::ClickVerified(verified_test_request(session_id)),
                    lease,
                    socket: &mut socket,
                    recovery: None,
                },
                Ok(&app),
                |needs_cursor| {
                    assert!(needs_cursor);
                    std::future::ready(Ok(FrameGeometry {
                        pixels: (100, 100),
                        cursor: Some((1, 1)),
                    }))
                },
                || {
                    let mut capture = test_capture().unwrap();
                    let event_count = app.events.lock().unwrap().len();
                    captures.borrow_mut().push(event_count);
                    if event_count > 0 && matches!(hover, HoverEffect::TargetChanged) {
                        let image = image::RgbImage::new(100, 100);
                        let mut encoded = std::io::Cursor::new(Vec::new());
                        image
                            .write_to(&mut encoded, image::ImageFormat::Png)
                            .unwrap();
                        capture.1 = encoded.into_inner();
                    }
                    std::future::ready(Ok(capture))
                },
                |query| {
                    assert_eq!(query.name, "Preview");
                    let mut scans = scans.borrow_mut();
                    scans.push(app.events.lock().unwrap().len());
                    let visible = scans.len() == 3
                        || (scans.len() == 2 && matches!(hover, HoverEffect::PreviewAppeared));
                    std::future::ready(Ok(observation(if visible {
                        vec![preview_control()]
                    } else {
                        Vec::new()
                    })))
                },
                |_, _| {
                    std::future::ready(Err(AccessibleTargetFailure::unavailable(
                        "This test uses a screenshot target.",
                    )))
                },
            )
            .await
            .structured_content
            .unwrap();
        assert_eq!(controller.state.lock().unwrap().generation, generation);
        assert!(controller.state.lock().unwrap().last_screenshot.is_none());
        let events = app.events.lock().unwrap();
        let (moves, buttons) = events.split_at(
            events
                .iter()
                .take_while(|event| matches!(event, Event::Move(_, _)))
                .count(),
        );
        assert!(
            moves.len() > 1,
            "Natural pace should travel from the current pointer position"
        );
        assert_eq!(moves.last(), Some(&Event::Move(50.5, 50.5)));
        if matches!(hover, HoverEffect::None) {
            assert_eq!(result["input_dispatch"], "dispatched");
            assert_eq!(result["verification"]["status"], "verified");
            assert_eq!(result["verification"]["control"]["name"], "Preview");
            assert_eq!(
                buttons,
                [
                    Event::Button(PointerButton::Left, true),
                    Event::Button(PointerButton::Left, false)
                ]
            );
            assert_eq!(*scans.borrow(), [0, moves.len(), events.len()]);
        } else {
            assert_eq!(result["input_dispatch"], "not_dispatched");
            assert_eq!(result["verification"]["status"], "not_attempted");
            assert_eq!(result["observe_before_retry"], true);
            assert!(buttons.is_empty());
            assert_eq!(*scans.borrow(), [0, moves.len()]);
        }
        if matches!(hover, HoverEffect::PreviewAppeared) {
            assert_eq!(*captures.borrow(), [0]);
        } else {
            assert_eq!(*captures.borrow(), [0, moves.len()]);
        }
    }
}

#[tokio::test]
async fn verified_click_rejects_an_existing_control_or_unavailable_baseline() {
    for baseline_available in [true, false] {
        let (controller, _) = open_test_session();
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let app = SimulatedApp::default();
        let result = verify_test_click(&controller, &app, &mut socket, |_| {
            std::future::ready(if baseline_available {
                Ok(vec![preview_control()])
            } else {
                Err("Accessibility data unavailable".into())
            })
        })
        .await;
        assert_eq!(result["status"], "rejected_before_dispatch");
        assert_eq!(result["input_dispatch"], "not_dispatched");
        assert_eq!(result["verification"]["status"], "not_attempted");
        assert_eq!(*app.counter.lock().unwrap(), 0);
        assert!(controller.state.lock().unwrap().last_screenshot.is_some());
    }
}

#[tokio::test(start_paused = true)]
async fn verified_click_times_out_without_retrying_input() {
    let (controller, _) = open_test_session();
    let (_peer, mut socket) = UnixStream::pair().unwrap();
    let generation = controller.state.lock().unwrap().generation;
    let app = SimulatedApp::default();
    let result = verify_test_click(&controller, &app, &mut socket, |_| {
        std::future::ready(Ok(Vec::new()))
    })
    .await;
    assert_eq!(result["status"], "sent");
    assert_eq!(result["input_dispatch"], "dispatched");
    assert_eq!(result["verification"]["status"], "timed_out");
    assert_eq!(result["observe_before_retry"], true);
    assert_eq!(*app.counter.lock().unwrap(), 1);
    assert_eq!(controller.state.lock().unwrap().generation, generation);
}

#[tokio::test]
async fn verified_click_discards_evidence_after_local_activity_or_revocation() {
    for revoke in [false, true] {
        let (controller, _) = open_test_session();
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let generation = controller.state.lock().unwrap().generation;
        let app = SimulatedApp::default();
        let result = verify_test_click(&controller, &app, &mut socket, |_| async {
            if *app.counter.lock().unwrap() == 0 {
                return Ok(Vec::new());
            }
            if revoke {
                controller.revoke(Some(generation), "Test revocation");
            } else {
                controller.activity(generation, "active");
            }
            Ok(vec![preview_control()])
        })
        .await;
        assert_eq!(result["input_dispatch"], "dispatched");
        assert_eq!(result["verification"]["status"], "interrupted");
        assert!(result["verification"].get("control").is_none());
        assert_eq!(*app.counter.lock().unwrap(), 1);
    }
}

#[tokio::test]
async fn verified_click_stops_waiting_when_the_client_disconnects() {
    let (controller, _) = open_test_session();
    let (peer, mut socket) = UnixStream::pair().unwrap();
    let peer = std::cell::RefCell::new(Some(peer));
    let app = SimulatedApp::default();
    let result = verify_test_click(&controller, &app, &mut socket, |_| async {
        if *app.counter.lock().unwrap() == 0 {
            return Ok(Vec::new());
        }
        drop(
            peer.borrow_mut()
                .take()
                .expect("only one post-click lookup"),
        );
        std::future::pending().await
    })
    .await;
    assert_eq!(result["input_dispatch"], "dispatched");
    assert_eq!(result["verification"]["status"], "interrupted");
    assert_eq!(*app.counter.lock().unwrap(), 1);
}

#[tokio::test]
async fn verified_click_does_not_observe_after_an_uncertain_click() {
    let (controller, _) = open_test_session();
    let (_peer, mut socket) = UnixStream::pair().unwrap();
    let app = SimulatedApp {
        fail_after: Some(crate::input::Event::Button(PointerButton::Left, false)),
        ..Default::default()
    };
    let result = verify_test_click(&controller, &app, &mut socket, |_| {
        assert_eq!(*app.counter.lock().unwrap(), 0);
        std::future::ready(Ok(Vec::new()))
    })
    .await;
    assert_eq!(result["status"], "outcome_unknown");
    assert_eq!(result["input_dispatch"], "unknown");
    assert_eq!(result["verification"]["status"], "not_attempted");
    assert_eq!(*app.counter.lock().unwrap(), 1);
}

#[tokio::test(start_paused = true)]
async fn layout_change_during_pointer_travel_stops_before_button_down() {
    use crate::input::{Event, Sink};
    struct LayoutChange<'a> {
        controller: &'a Controller,
        generation: u64,
        delivered: &'a Mutex<Vec<Event>>,
    }
    impl Sink for LayoutChange<'_> {
        async fn send(&self, event: Event) -> Result<()> {
            self.delivered.lock().unwrap().push(event);
            self.controller
                .revoke(Some(self.generation), "Monitor layout changed");
            Ok(())
        }
    }
    let controller = Controller::new();
    let lease = controller.begin(InputPace::Natural).unwrap();
    let delivered = Mutex::new(Vec::new());
    let sink = LayoutChange {
        controller: &controller,
        generation: lease.generation,
        delivered: &delivered,
    };
    let (_peer, mut socket) = UnixStream::pair().unwrap();
    let id = "test-layout";
    let image = image::RgbImage::new(1000, 700);
    let mut encoded = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut encoded, image::ImageFormat::Png)
        .unwrap();
    let png = encoded.into_inner();
    let mut info = CaptureInfo::test_frame(id, (1000, 700));
    info.logical_size = Some((800, 560));
    controller.state.lock().unwrap().last_screenshot = Some(FrameTarget {
        id: id.into(),
        png: Arc::from(png.clone()),
        focus: None,
        pixels: (1000, 700),
        logical: Some((800, 560)),
        observed_at: std::time::Instant::now(),
    });
    let action = Action::Click(crate::input::Point {
        session_id: lease.session_id.clone(),
        frame_id: id.into(),
        verification_region: None,
        x: 955,
        y: 600,
    });
    let geometry = |_| {
        std::future::ready(Ok(FrameGeometry {
            pixels: (1000, 700),
            cursor: Some((0, 0)),
        }))
    };
    let response = controller
        .input_action(
            InputRequest {
                action,
                lease,
                socket: &mut socket,
                recovery: None,
            },
            Ok(sink),
            geometry,
            || std::future::ready(Ok((info.clone(), png.clone()))),
        )
        .await;
    let response = response.structured_content.unwrap();
    assert_eq!(response["status"], "not_activated");
    assert_eq!(response["input_dispatch"], "not_dispatched");
    assert_eq!(response["pointer_motion"], "dispatched");
    let events = delivered.lock().unwrap();
    assert!(matches!(events.as_slice(), [Event::Move(x, y)] if *x < 700.0 && *y < 450.0));
    assert!(controller.state.lock().unwrap().last_screenshot.is_none());
}

#[tokio::test]
async fn coordinate_click_checks_its_region_before_and_after_pointer_motion() {
    let control = crate::verification::Region {
        x: 20,
        y: 41,
        width: 60,
        height: 18,
    };
    for (region, change, first_changed_capture, expected) in [
        (None, None, 0, "sent"),
        (None, Some((10, 50)), 0, "rejected_before_dispatch"),
        (Some(control), Some((10, 50)), 0, "sent"),
        (Some(control), Some((10, 50)), 1, "sent"),
        // Inside the enclosing bounds but outside both guarded rectangles.
        (Some(control), Some((26, 39)), 0, "sent"),
        (Some(control), Some((26, 39)), 1, "sent"),
        (Some(control), Some((26, 47)), 0, "rejected_before_dispatch"),
        (Some(control), Some((26, 47)), 1, "not_activated"),
        (Some(control), Some((50, 39)), 1, "not_activated"),
    ] {
        let (controller, session_id) = open_test_session();
        let lease = Lease {
            session_id: session_id.clone(),
            generation: controller.state.lock().unwrap().generation,
            current: controller.generation.subscribe(),
        };
        let app = SimulatedApp::default();
        let (_peer, mut socket) = UnixStream::pair().unwrap();
        let (info, original_png) = test_capture().unwrap();
        let captures = std::cell::Cell::new(0);
        controller.state.lock().unwrap().input_pace = InputPace::Natural;
        let mut changed_png = original_png.clone();
        if let Some((x, y)) = change {
            let mut image = image::load_from_memory(&original_png).unwrap().to_rgb8();
            image.put_pixel(x, y, image::Rgb([0, 0, 0]));
            let mut encoded = std::io::Cursor::new(Vec::new());
            image
                .write_to(&mut encoded, image::ImageFormat::Png)
                .unwrap();
            changed_png = encoded.into_inner();
        }
        let click = Action::Click(crate::input::Point {
            session_id,
            frame_id: "before-dialog".into(),
            x: 50,
            y: 50,
            verification_region: region,
        });
        let result = controller
            .input_action(
                InputRequest {
                    action: click,
                    lease,
                    socket: &mut socket,
                    recovery: None,
                },
                Ok(&app),
                |_| {
                    std::future::ready(Ok(FrameGeometry {
                        pixels: (100, 100),
                        cursor: None,
                    }))
                },
                || {
                    let n = captures.get();
                    captures.set(n + 1);
                    let frame = if n >= first_changed_capture {
                        &changed_png
                    } else {
                        &original_png
                    };
                    std::future::ready(Ok((info.clone(), frame.clone())))
                },
            )
            .await
            .structured_content
            .unwrap();
        assert_eq!(result["status"], expected, "{result}");
        if expected == "rejected_before_dispatch" {
            assert!(
                result["message"]
                    .as_str()
                    .unwrap()
                    .contains("Target area changed")
            );
        } else if expected == "not_activated" {
            assert_eq!(result["input_dispatch"], "not_dispatched");
            assert_eq!(result["pointer_motion"], "dispatched");
        }
        let expected_clicks = usize::from(expected == "sent");
        assert_eq!(*app.counter.lock().unwrap(), expected_clicks);
        let events = app.events.lock().unwrap();
        let presses = events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    crate::input::Event::Button(PointerButton::Left, true)
                )
            })
            .count();
        assert_eq!(presses, expected_clicks);
        if expected == "rejected_before_dispatch" {
            assert!(events.is_empty());
        }
        assert_eq!(
            captures.get(),
            if expected == "rejected_before_dispatch" {
                1
            } else {
                2
            }
        );
        assert!(controller.state.lock().unwrap().last_screenshot.is_none());
    }
}

#[tokio::test]
async fn interrupted_typing_reports_partial_delivery_and_invalidates_the_pointer_frame() {
    let (controller, session_id) = open_test_session();
    let (_peer, mut socket) = UnixStream::pair().unwrap();
    let app = SimulatedApp {
        fail_after: Some(crate::input::Event::Key('b' as i32, true)),
        ..Default::default()
    };
    let action = Action::TypeText(crate::input::Text {
        expected_focus_ref: None,
        target_ref: None,
        session_id,
        frame_id: None,
        text: "abc".into(),
        idempotency_key: None,
    });
    let result = send_test_input(&controller, &app, action, &mut socket).await;
    assert_eq!(result["status"], "outcome_unknown");
    assert_eq!(result["observe_before_retry"], true);
    assert_eq!(*app.text.lock().unwrap(), "ab");
    assert!(controller.state.lock().unwrap().last_screenshot.is_none());
}

#[tokio::test(start_paused = true)]
async fn control_session_uses_the_selected_input_pace_and_stops_on_revocation() {
    let controller = Controller::new();
    let lease = controller.begin(InputPace::Slow).unwrap();
    let (_peer, mut socket) = UnixStream::pair().unwrap();
    let app = SimulatedApp::default();
    let action = Action::TypeText(crate::input::Text {
        expected_focus_ref: None,
        target_ref: None,
        session_id: lease.session_id,
        frame_id: None,
        text: "abc".into(),
        idempotency_key: None,
    });
    let input = send_test_input(&controller, &app, action, &mut socket);
    let stop = async {
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        controller.revoke(Some(lease.generation), "Physical key");
    };
    let (result, ()) = tokio::join!(input, stop);
    assert_eq!(result["status"], "outcome_unknown");
    assert_eq!(result["observe_before_retry"], true);
    assert_eq!(*app.text.lock().unwrap(), "a");
}

#[tokio::test(start_paused = true)]
async fn physical_handoff_interrupts_typing_and_requires_a_new_observation() {
    let controller = Controller::new();
    let mut lease = controller.begin(InputPace::Slow).unwrap();
    let old = lease.session_id.clone();
    let action = |session_id: &str| {
        Action::TypeText(crate::input::Text {
            expected_focus_ref: None,
            target_ref: None,
            session_id: session_id.into(),
            frame_id: None,
            text: "abc".into(),
            idempotency_key: None,
        })
    };
    let app = SimulatedApp::default();
    let (_peer, mut socket) = UnixStream::pair().unwrap();
    let takeover = async {
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        controller.activity(lease.generation, "held");
    };
    let (result, ()) = tokio::join!(
        send_test_input(&controller, &app, action(&old), &mut socket),
        takeover
    );
    assert_eq!(result["status"], "outcome_unknown");
    assert_eq!(*app.text.lock().unwrap(), "a");
    assert!(
        !lease.current.has_changed().unwrap(),
        "capture grant must survive takeover"
    );
    controller.activity(lease.generation, "idle");
    lease.session_id = controller.state.lock().unwrap().session_id.clone();
    let refused = send_test_input(&controller, &app, action(&lease.session_id), &mut socket).await;
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("fresh screenshot")
    );
    controller
        .deliver_screenshot(&mut lease, &mut socket, std::future::ready(test_capture()))
        .await
        .unwrap();
    let stale = send_test_input(&controller, &app, action(&old), &mut socket).await;
    assert_eq!(stale["status"], "rejected_before_dispatch");
    let new_action =
        send_test_input(&controller, &app, action(&lease.session_id), &mut socket).await;
    assert_eq!(new_action["status"], "sent");
    assert_eq!(*app.text.lock().unwrap(), "aabc");
}

#[tokio::test]
async fn cancellation_before_dispatch_preserves_the_frame_and_reports_rejection() {
    let (controller, session_id) = open_test_session();
    let (peer, mut socket) = UnixStream::pair().unwrap();
    drop(peer);
    socket.readable().await.unwrap();
    let app = SimulatedApp::default();
    let action = Action::TypeText(crate::input::Text {
        expected_focus_ref: None,
        target_ref: None,
        session_id,
        frame_id: None,
        text: "abc".into(),
        idempotency_key: None,
    });
    let result = send_test_input(&controller, &app, action, &mut socket).await;
    assert_eq!(result["status"], "rejected_before_dispatch");
    assert_eq!(result["observe_before_retry"], false);
    assert!(app.text.lock().unwrap().is_empty());
    assert!(controller.state.lock().unwrap().last_screenshot.is_some());
}

#[test]
fn late_screenshot_preserves_more_recent_keyboard_observation() {
    let controller = Controller::new();
    let lease = controller.begin(InputPace::Immediate).unwrap();
    let inspected = std::time::Instant::now();
    let (control_revision, input_revision) = {
        let mut state = controller.state.lock().unwrap();
        state.keyboard_observation = Some(KeyboardObservation {
            focused_ref: None,
            token: "inspection".into(),
            session_id: lease.session_id.clone(),
            input_revision: state.input_revision,
            observed_at: inspected,
            focus: crate::input::KeyboardFocus {
                leaf: 42,
                managed_window: Some(40),
            },
        });
        (*controller.control_revision.borrow(), state.input_revision)
    };
    for (captured, should_survive) in [
        (inspected - Duration::from_secs(1), true),
        (inspected + Duration::from_secs(1), false),
    ] {
        let target = FrameTarget {
            id: "capture".into(),
            pixels: (1, 1),
            logical: None,
            observed_at: captured,
            png: Arc::from([]),
            focus: Some(42),
        };
        controller.remember_screenshot(&lease, control_revision, input_revision, target);
        let state = controller.state.lock().unwrap();
        assert_eq!(state.keyboard_observation.is_some(), should_survive);
        assert!(state.last_screenshot.is_some());
    }
}

#[tokio::test]
async fn x11_keyboard_requires_and_consumes_the_focused_frame() {
    use crate::input::{Event, InputPlan, Sink};
    #[derive(Default)]
    struct FrameBoundKeyboard(Mutex<Vec<Event>>);
    impl Sink for &FrameBoundKeyboard {
        fn requires_keyboard_frame(&self) -> bool {
            true
        }
        async fn prepare(
            &self,
            _: &InputPlan,
            focus: Option<crate::input::KeyboardFocus>,
        ) -> Result<()> {
            ensure!(
                focus.is_some_and(|f| f.leaf == 42),
                "Missing focused window"
            );
            Ok(())
        }
        async fn send(&self, event: Event) -> Result<()> {
            self.0.lock().unwrap().push(event);
            Ok(())
        }
    }

    let (controller, session_id) = open_test_session();
    let frame_id = {
        let mut state = controller.state.lock().unwrap();
        let frame = state.last_screenshot.as_mut().unwrap();
        frame.focus = Some(42);
        frame.id.clone()
    };
    let (_peer, mut socket) = UnixStream::pair().unwrap();
    let keyboard = FrameBoundKeyboard::default();
    for (supplied, expected) in [
        (None, "rejected_before_dispatch"),
        (Some("old"), "rejected_before_dispatch"),
        (Some(frame_id.as_str()), "sent"),
        (Some(frame_id.as_str()), "rejected_before_dispatch"),
        (Some("expired"), "rejected_before_dispatch"),
        (Some("other-grant"), "rejected_before_dispatch"),
        (Some("other-window"), "rejected_before_dispatch"),
        (Some("semantic"), "sent"),
        (Some("semantic"), "rejected_before_dispatch"),
    ] {
        if let Some(token @ ("expired" | "other-grant" | "other-window" | "semantic")) = supplied {
            let mut state = controller.state.lock().unwrap();
            // The second use of the semantic token tests consumption.
            if state
                .keyboard_observation
                .as_ref()
                .is_none_or(|o| o.token != token)
            {
                state.needs_observation = true;
                state.keyboard_observation = Some(KeyboardObservation {
                    focused_ref: None,
                    token: token.to_owned(),
                    input_revision: state.input_revision,
                    session_id: if token == "other-grant" {
                        "old".into()
                    } else {
                        session_id.clone()
                    },
                    observed_at: if token == "expired" {
                        std::time::Instant::now() - crate::input::FRAME_AGE - Duration::from_secs(1)
                    } else {
                        std::time::Instant::now()
                    },
                    focus: crate::input::KeyboardFocus {
                        leaf: if token == "other-window" { 43 } else { 42 },
                        managed_window: Some(40),
                    },
                });
            }
        }
        let action = Action::PressKey(crate::input::Key {
            expected_focus_ref: None,
            session_id: session_id.clone(),
            frame_id: supplied.map(str::to_owned),
            key: crate::keyboard_input::NamedKey::Enter,
            idempotency_key: None,
        });
        let lease = Lease {
            session_id: session_id.clone(),
            generation: *controller.generation.borrow(),
            current: controller.generation.subscribe(),
        };
        let result = controller
            .input_action(
                InputRequest {
                    action,
                    lease,
                    socket: &mut socket,
                    recovery: None,
                },
                Ok(&keyboard),
                |_| async { unreachable!() },
                || async { unreachable!() },
            )
            .await;
        assert_eq!(result.structured_content.unwrap()["status"], expected);
    }
    assert_eq!(
        *keyboard.0.lock().unwrap(),
        [Event::Key(0xff0d, true), Event::Key(0xff0d, false)].repeat(2)
    );

    for focused in [false, true] {
        keyboard.0.lock().unwrap().clear();
        let reference = uuid::Uuid::new_v4().to_string();
        let frame_id = controller.state.lock().unwrap().remember_keyboard_focus(
            crate::input::KeyboardFocus {
                leaf: 42,
                managed_window: Some(40),
            },
            std::time::Instant::now(),
            Some(reference.clone()),
        );
        let action = Action::PressShortcut(crate::input::Shortcut {
            session_id: session_id.clone(),
            frame_id: Some(frame_id),
            key: "c".into(),
            modifiers: vec![crate::input::Modifier::Ctrl],
            idempotency_key: None,
            expected_focus_ref: None,
        });
        let lease = Lease {
            session_id: session_id.clone(),
            generation: *controller.generation.borrow(),
            current: controller.generation.subscribe(),
        };
        let result = controller
            .input_action_observing(
                InputRequest {
                    action,
                    lease,
                    socket: &mut socket,
                    recovery: None,
                },
                Ok(&keyboard),
                |_| async { unreachable!() },
                || async { unreachable!() },
                |_| async { unreachable!() },
                |target, _| {
                    assert!(matches!(target, AccessibleClickTarget::Reference(token, ReferenceUse::InspectState) if token == reference));
                    let mut target = test_accessible_target("/field");
                    target.scope.xid = 40;
                    target.scope.focus = 42;
                    target.focused = Some(focused);
                    std::future::ready(Ok(target))
                },
            )
            .await;
        let data = result.structured_content.unwrap();
        assert_eq!(data["key_events_confirmed"], u32::from(focused));
        assert_eq!(keyboard.0.lock().unwrap().len(), usize::from(focused));
    }
}

#[tokio::test]
async fn client_disconnect_during_press_releases_before_stopping() {
    use crate::input::{Event, Sink, dispatch};
    struct InputSink {
        peer: Mutex<Option<tokio::io::DuplexStream>>,
        events: Mutex<Vec<Event>>,
    }
    impl Sink for InputSink {
        async fn send(&self, event: Event) -> Result<()> {
            self.events.lock().unwrap().push(event);
            if event == Event::Key(65, true) {
                self.peer.lock().unwrap().take();
                std::future::pending::<()>().await;
            }
            Ok(())
        }
    }
    let controller = Controller::new();
    let mut lease = controller.begin(InputPace::Immediate).unwrap();
    let (peer, mut socket) = tokio::io::duplex(16);
    let sink = InputSink {
        peer: Mutex::new(Some(peer)),
        events: Mutex::new(Vec::new()),
    };
    let result = dispatch(
        &sink,
        vec![Event::Key(65, true).into(), Event::Key(66, true).into()],
        lease.input_stopped(&mut socket),
        || Ok(()),
    )
    .await;
    assert!(result.unwrap_err().to_string().contains("session ended"));
    assert_eq!(
        *sink.events.lock().unwrap(),
        [Event::Key(65, true), Event::Key(65, false)]
    );
}

#[tokio::test]
async fn runtime_exit_returns_model_to_retryable_state() {
    let controller = Controller::new();
    let child = Arc::new(
        model::OwnedRuntime::test_supervisor(&mut tokio::process::Command::new("false"))
            .await
            .unwrap(),
    );
    let mut stopped = child.stopped.clone();
    let owner = Arc::downgrade(&child);
    controller.model.lock().unwrap().runtime = Some(Model {
        child,
        port: 1,
        ollama: crate::ollama::Ollama::new(1, Duration::from_secs(1)).unwrap(),
    });
    let message = stopped
        .wait_for(Option::is_some)
        .await
        .unwrap()
        .clone()
        .unwrap();
    controller.model_runtime_stopped(&owner, message);
    assert!(matches!(&controller.model.lock().unwrap().state,
        ModelState::Unavailable(msg) if msg.contains("restart")));
    assert!(controller.local_model().is_err());
}

#[test]
fn failed_or_cancelled_model_setup_keeps_the_active_model_until_disabled() {
    let controller = Controller::new();
    {
        let mut setup = controller.model.lock().unwrap();
        setup.state = ModelState::Ready;
        setup.active = Some(crate::ollama::Ollama::new(1, Duration::from_secs(1)).unwrap());
    }
    let (_, mut revision) = controller.local_model().unwrap();
    let generation = controller.reset_model(ModelState::Preparing("Switching".into()));
    controller.update_model(
        generation,
        ModelState::Unavailable("Model is absent".into()),
    );
    assert!(controller.local_model().is_ok());
    assert!(!revision.has_changed().unwrap());
    controller.reset_model(ModelState::Unavailable("Setup cancelled".into()));
    assert!(controller.local_model().is_ok());
    controller.reset_model(ModelState::Disabled);
    assert!(controller.local_model().is_err());
    assert!(revision.has_changed().unwrap());
    revision.borrow_and_update();
}

#[tokio::test]
async fn stop_invalidates_pending_grant_and_old_session_cannot_revoke_new_one() {
    let controller = Controller::new();
    let mut first = controller.begin(InputPace::Immediate).unwrap();
    assert!(controller.begin(InputPace::Immediate).is_none());
    assert_eq!(
        controller.status().structured_content.unwrap()["status"],
        "starting"
    );

    controller.revoke(None, "Physical key");
    first.revoked().await;
    assert_eq!(
        controller.status().structured_content.unwrap()["status"],
        "disconnected"
    );
    let mut second = controller.begin(InputPace::Immediate).unwrap();
    controller.revoke(Some(first.generation), "Stale completion");
    assert!(!second.current.has_changed().unwrap());
    controller.revoke(Some(second.generation), "Detector failed");
    second.revoked().await;
    assert!(controller.observe().is_none());
}
