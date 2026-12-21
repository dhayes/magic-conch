use std::{io::Cursor, process::Stdio, time::Duration};

use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::TcpListener,
    process::{Child, ChildStdin, ChildStdout, Command},
    time::{sleep, timeout},
};

#[tokio::test]
async fn default_mode_exposes_only_desktop_status() {
    timeout(Duration::from_secs(10), async {
        let (mut server, mut input, mut output) = start(&[], &[]).await;

        let listed = request(&mut input, &mut output, 2, "tools/list", json!({})).await;
        let tools = listed["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "desktop_status");

        let result = call(&mut input, &mut output, 3, "desktop_status").await;
        let fields = &result["structuredContent"];
        assert_eq!(fields["status"], "disconnected");
        assert_eq!(fields["capture_available"], false);
        assert_eq!(fields["reason"], "status_only");
        let guidance = fields["next_action"].as_str().unwrap();
        if cfg!(all(target_os = "linux", feature = "desktop")) {
            assert!(guidance.contains("--desktop-mcp"));
        } else if cfg!(target_os = "linux") {
            assert!(guidance.contains("--features desktop"));
        } else if cfg!(target_os = "macos") {
            assert!(guidance.contains("--macos-mcp"));
        } else {
            assert!(guidance.contains("--fixture"));
        }
        assert_structured_text(&result, fields.clone());

        for (id, name) in [(4, "screenshot"), (5, "describe_screen")] {
            send(
                &mut input,
                json!({
                    "jsonrpc": "2.0", "id": id, "method": "tools/call",
                    "params": {"name": name, "arguments": {}}
                }),
            )
            .await;
            let rejected = response(&mut output, id).await;
            assert_eq!(rejected["error"]["code"], -32602);
            assert!(rejected.get("result").is_none());
        }

        drop(input);
        assert!(server.wait().await.unwrap().success());
    })
    .await
    .expect("the default MCP session timed out");
}

#[tokio::test]
async fn fixture_screenshot_survives_invalid_optional_model_settings() {
    timeout(Duration::from_secs(10), async {
        let (mut child, mut input, mut output) = start(
            &["--fixture"],
            &[("LINUX_DESKTOP_MCP_OLLAMA_PORT", "invalid")],
        ).await;
        let failure = call(&mut input, &mut output, 2, "describe_screen").await;
        assert_description_error(&failure, "LINUX_DESKTOP_MCP_OLLAMA_PORT must be a positive integer.");
        let result = call(&mut input, &mut output, 3, "screenshot").await;
        assert_ne!(result["isError"], true);
        let bytes = STANDARD.decode(result["content"][0]["data"].as_str().unwrap()).unwrap();
        assert_eq!(bytes, include_bytes!("../fixtures/test-editor.png").as_slice());
        let preview = request(&mut input, &mut output, 4, "tools/call",
            json!({"name":"desktop_action","arguments":{"session_id":"fixture","instruction":"press Enter"}})).await;
        assert_ne!(preview["isError"], true);
        assert_eq!(preview["structuredContent"]["executed"], false);
        drop(input);
        assert!(child.wait().await.unwrap().success());
    }).await.expect("fixture transport or shutdown timed out");
}

#[tokio::test]
async fn fixture_mode_returns_the_bundled_png_over_stdio() {
    timeout(Duration::from_secs(10), async {
        let (mut server, mut input, mut output) = start(&["--fixture"], &[]).await;

        let listed = request(&mut input, &mut output, 2, "tools/list", json!({})).await;
        let tools = listed["tools"].as_array().unwrap();
        let screen_text = cfg!(all(target_os = "linux", feature = "desktop"));
        assert_eq!(tools.len(), 4 + usize::from(screen_text));
        assert_eq!(
            tools
                .iter()
                .any(|tool| tool["name"] == "locate_screen_text"),
            screen_text
        );
        assert!(tools.iter().any(|tool| tool["name"] == "desktop_status"));
        assert!(tools.iter().any(|tool| tool["name"] == "screenshot"));
        assert!(tools.iter().any(|tool| tool["name"] == "describe_screen"));
        assert!(tools.iter().any(|tool| tool["name"] == "desktop_action"));

        // Inventory and dispatch must agree. Fixture pixels do not grant live input.
        send(
            &mut input,
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{
                "name":"click","arguments":{
                    "session_id":"fixture","frame_id":"fixture:test-editor","x":10,"y":10
                }
            }}),
        )
        .await;
        let refused = response(&mut output, 5).await;
        assert_eq!(refused["error"]["code"], -32602);
        assert!(refused.get("result").is_none());

        assert_structured_text(
            &call(&mut input, &mut output, 3, "desktop_status").await,
            json!({"status": "disconnected", "capture_available": false, "source": "fixture"}),
        );

        let result = call(&mut input, &mut output, 4, "screenshot").await;
        assert_ne!(result["isError"], true);
        let blocks = result["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert!(result.get("structuredContent").is_none());
        assert_eq!(blocks[1]["type"], "text");
        let metadata: Value = serde_json::from_str(blocks[1]["text"].as_str().unwrap()).unwrap();
        assert_eq!(metadata["frame_id"], "fixture:test-editor");
        assert_eq!(metadata["pixel_size"], json!([480, 300]));
        assert_eq!(blocks[0]["type"], "image");
        assert_eq!(blocks[0]["mimeType"], "image/png");
        let bytes = STANDARD
            .decode(blocks[0]["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(bytes, include_bytes!("../fixtures/test-editor.png"));

        let mut png = png::Decoder::new(Cursor::new(bytes)).read_info().unwrap();
        let mut pixels = vec![0; png.output_buffer_size().unwrap()];
        let frame = png.next_frame(&mut pixels).unwrap();
        assert_eq!((frame.width, frame.height), (480, 300));
        assert_eq!(frame.color_type, png::ColorType::Rgb);
        assert_eq!(frame.bit_depth, png::BitDepth::Eight);
        assert_eq!(&pixels[..3], &[0x24, 0x32, 0x47]);

        drop(input);
        assert!(server.wait().await.unwrap().success());
    })
    .await
    .expect("the fixture MCP session timed out");
}

#[cfg(all(target_os = "linux", not(feature = "desktop")))]
#[test]
fn desktop_options_explain_the_missing_build_feature() {
    for flag in ["--desktop-ui", "--desktop-mcp"] {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_linux-desktop-mcp"))
            .arg(flag)
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
        assert!(String::from_utf8_lossy(&result.stderr).contains("--features desktop"));
    }
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
#[tokio::test]
async fn desktop_status_distinguishes_panel_absence_refusal_and_an_inactive_grant() {
    use std::os::unix::fs::DirBuilderExt;
    use tokio::{io::AsyncReadExt, net::UnixListener};

    timeout(Duration::from_secs(10), async {
        let runtime = std::env::temp_dir().join(format!("desktop-mcp-{}", uuid::Uuid::new_v4()));
        let directory = runtime.join("linux-desktop-mcp");
        std::fs::DirBuilder::new().mode(0o700).create(&runtime).unwrap();
        let (mut server, mut input, mut output) = start(
            &["--desktop-mcp"], &[("XDG_RUNTIME_DIR", runtime.to_str().unwrap())],
        ).await;

        let absent = call(&mut input, &mut output, 3, "desktop_status").await;
        assert_ne!(absent["isError"], true);
        assert_eq!(absent["structuredContent"]["status"], "disconnected");
        assert_eq!(absent["structuredContent"]["capture_available"], false);
        assert_eq!(absent["structuredContent"]["reason"], "panel_not_found");
        assert!(absent["structuredContent"]["next_action"].as_str().unwrap().contains("same graphical login"));

        std::fs::DirBuilder::new().mode(0o700).create(&directory).unwrap();
        let path = directory.join("desktop.sock");
        drop(UnixListener::bind(&path).unwrap());
        let refused = call(&mut input, &mut output, 4, "desktop_status").await;
        assert_eq!(refused["isError"], true);
        assert_eq!(refused["structuredContent"]["status"], "unavailable");
        assert_eq!(refused["structuredContent"]["reason"], "panel_connection_refused");
        assert!(refused["structuredContent"]["next_action"].as_str().unwrap().contains("Reopen"));

        std::fs::remove_file(&path).unwrap();
        let listener = UnixListener::bind(path).unwrap();
        let panel = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0; socket.read_u32().await.unwrap() as usize];
            socket.read_exact(&mut request).await.unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&request).unwrap(), json!("Status"));
            let reply = json!({"content":[], "structuredContent":{"status":"disconnected","capture_available":false}}).to_string();
            socket.write_u32(reply.len() as u32).await.unwrap();
            socket.write_all(reply.as_bytes()).await.unwrap();
        });
        let idle = call(&mut input, &mut output, 5, "desktop_status").await;
        let fields = &idle["structuredContent"];
        assert_eq!(fields["status"], "disconnected");
        assert_eq!(fields["capture_available"], false);
        assert_eq!(fields["reason"], "sharing_inactive");
        assert!(fields["next_action"].as_str().unwrap().contains("Start sharing"));
        assert_structured_text(&idle, fields.clone());
        for reply in [absent, refused, idle] {
            assert!(!reply.to_string().contains(runtime.to_str().unwrap()));
        }
        panel.await.unwrap();
        drop(input);
        assert!(server.wait().await.unwrap().success());
        std::fs::remove_dir_all(runtime).unwrap();
    }).await.expect("desktop status diagnostics timed out");
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
#[tokio::test]
async fn scoped_text_location_in_fixture_returns_only_observation_bounds() {
    use std::{fs, os::unix::fs::PermissionsExt as _, path::PathBuf};

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let path = std::env::temp_dir().join(format!("magic-conch-ocr-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&path).unwrap();
    let scratch = Scratch(path);
    let engine = scratch.0.join("tesseract");
    fs::write(
        &engine,
        concat!(
            "#!/bin/sh\n/bin/cat >/dev/null\n",
            "printf '%s\\n' 'level' ",
            "'5\t1\t1\t1\t1\t1\t4\t2\t10\t9\t90\tSave' ",
            "'5\t1\t1\t1\t2\t1\t20\t16\t10\t9\t90\tSave'\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&engine, fs::Permissions::from_mode(0o700)).unwrap();
    let (mut child, mut input, mut output) = start(
        &["--fixture"],
        &[
            ("PATH", scratch.0.to_str().unwrap()),
            ("MAGIC_CONCH_PP_OCR_MODEL_DIR", ""),
        ],
    )
    .await;
    let reply = request(
        &mut input,
        &mut output,
        2,
        "tools/call",
        json!({
            "name":"locate_screen_text", "arguments": {"session_id":"fixture","label":"Save",
                "region":{"x":100,"y":70,"width":80,"height":35}}
        }),
    )
    .await;
    let result = &reply["structuredContent"];
    assert_eq!(result["status"], "ambiguous", "{reply}");
    assert_eq!(result["source"], "tesseract");
    assert_eq!(result["eligible_for_input"], false);
    assert_eq!(
        result["matches"],
        json!([
            {"bounds":{"x":104,"y":72,"width":10,"height":9},"occurrences":1},
            {"bounds":{"x":120,"y":86,"width":10,"height":9},"occurrences":1}
        ])
    );
    assert!(result.get("frame_id").is_none());
    assert_eq!(reply["content"].as_array().unwrap().len(), 1);
    let reply = request(
        &mut input,
        &mut output,
        3,
        "tools/call",
        json!({
            "name":"locate_screen_text", "arguments": {"session_id":"fixture","label":"Save",
                "candidate_regions":[{"x":100,"y":70,"width":80,"height":35},
                    {"x":200,"y":70,"width":15,"height":20}]}
        }),
    )
    .await;
    let result = &reply["structuredContent"];
    assert_eq!(result["status"], "ambiguous", "{reply}");
    assert_eq!(result["matches"].as_array().unwrap().len(), 3);
    assert_eq!(result["matches"][2]["region_index"], 1);
    assert_eq!(result["matches"][2]["bounds"]["x"], 204);
    drop(input);
    assert!(child.wait().await.unwrap().success());
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
#[tokio::test]
async fn replacing_the_adapter_requires_reconnect_to_clear_guidance() {
    use std::{fs, path::Path};

    async fn catalog_and_status(
        id: u32,
        input: &mut ChildStdin,
        output: &mut Lines<BufReader<ChildStdout>>,
    ) -> Value {
        let catalog = request(input, output, id, "tools/list", json!({})).await;
        let mut names: Vec<_> = catalog["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        names.sort_unstable();
        for route in ["drag", "press_shortcut", "right_click"] {
            assert!(names.contains(&route), "missing route {route}");
        }
        let status = call(input, output, id + 1, "desktop_status").await;
        let fields = &status["structuredContent"];
        assert_eq!(fields["adapter_tools"], json!(names));
        fields.clone()
    }

    struct InstallDir(std::path::PathBuf);
    impl Drop for InstallDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let binary = Path::new(env!("CARGO_BIN_EXE_linux-desktop-mcp"));
    // Stage both files on the executable's filesystem, as in a package upgrade.
    let directory = binary.with_file_name(format!("adapter-update-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&directory).unwrap();
    let install = InstallDir(directory);
    let executable = install.0.join("linux-desktop-mcp");
    let replacement = install.0.join("replacement");
    fs::copy(binary, &executable).unwrap();
    fs::hard_link(binary, &replacement).unwrap();

    timeout(Duration::from_secs(10), async {
        let args = ["--desktop-mcp"];
        let settings = [("XDG_RUNTIME_DIR", "")];
        let (mut original, mut input, mut output) =
            start_command(Command::new(&executable), &args, &settings).await;
        let initial = catalog_and_status(2, &mut input, &mut output).await;
        assert!(initial.get("adapter_guidance").is_none());

        fs::rename(replacement, &executable).unwrap();
        let stale = catalog_and_status(4, &mut input, &mut output).await;
        assert_eq!(initial["adapter_tools"], stale["adapter_tools"]);
        assert!(
            stale["adapter_guidance"]
                .as_str()
                .unwrap()
                .contains("Reconnect")
        );

        drop(input);
        assert!(original.wait().await.unwrap().success());
        let (mut fresh, mut input, mut output) =
            start_command(Command::new(&executable), &args, &settings).await;
        let refreshed = catalog_and_status(2, &mut input, &mut output).await;
        assert_eq!(initial["adapter_tools"], refreshed["adapter_tools"]);
        assert!(refreshed.get("adapter_guidance").is_none());
        drop(input);
        assert!(fresh.wait().await.unwrap().success());
    })
    .await
    .expect("timed out checking adapter replacement and reconnection");
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
#[tokio::test]
async fn desktop_adapter_reports_unavailable_with_an_invalid_runtime_directory() {
    timeout(Duration::from_secs(10), async {
        let (mut server, mut input, mut output) =
            start(&["--desktop-mcp"], &[("XDG_RUNTIME_DIR", "")]).await;
        let listed = request(&mut input, &mut output, 2, "tools/list", json!({})).await;
        let tools = listed["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 22);
        for name in [
            "locate_screen_text",
            "suggest_window_control",
            "desktop_action",
            "desktop_status",
            "desktop_steps",
            "inspect_desktop",
            "inspect_window",
            "screenshot",
            "describe_screen",
            "move_pointer",
            "move_and_click",
            "click",
            "right_click",
            "drag",
            "click_accessible",
            "scroll",
            "type_text",
            "press_key",
            "press_shortcut",
            "key_down",
            "key_up",
            "wait_for_control",
        ] {
            assert!(tools.iter().any(|tool| tool["name"] == name));
        }
        let sequence = tools.iter().find(|tool| tool["name"] == "desktop_steps").unwrap();
        let required = sequence["inputSchema"]["required"].as_array().unwrap();
        assert!(required.iter().any(|field| field == "request_id"));
        assert!(required.iter().any(|field| field == "steps"));
        assert_eq!(sequence["inputSchema"]["properties"]["steps"]["maxItems"], 22);
        let fields = &sequence["inputSchema"]["properties"];
        for field in ["session_id", "observe", "observe_query", "window", "wait_for"] {
            assert!(fields.get(field).is_some(), "missing {field}");
        }
        for name in ["click", "move_and_click"] {
            let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
            let schema = &tool["inputSchema"];
            assert!(schema["properties"].get("frame_id").is_some());
            assert!(schema["properties"].get("expected_result").is_some());
            assert!(schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .all(|name| name != "expected_result"));
            assert!(schema["properties"].get("verification_region").is_some());
        }
        // Reject contradictory guards before contacting the panel, even if a
        // valid prefix could otherwise have dispatched an event.
        let viewed = json!({"op":"click_at","frame_id":"d92306e4-2a43-4319-8261-f5200d958b58","x":1,"y":2});
        for (id, steps) in [
            (150, json!([viewed, viewed])),
            (151, json!([{"op":"type","text":"αβ"}, viewed])),
            (152, json!([{"op":"key","key":"tab"}, viewed])),
        ] {
            let rejected = request(
                &mut input, &mut output, id, "tools/call",
                json!({"name":"desktop_steps","arguments":{
                    "request_id":format!("guard-{id}"),"window":{"app":"sample"},"steps":steps
                }}),
            ).await;
            let fields = &rejected["structuredContent"];
            assert_eq!(fields["status"], "invalid_request", "{rejected}");
            assert_eq!(fields["input_dispatch"], "not_dispatched");
        }
        let missing_query = request(
            &mut input, &mut output, 170, "tools/call",
            json!({"name":"desktop_steps","arguments":{
                "request_id":"missing-query","steps":[],"observe":"actionable"
            }}),
        ).await;
        let data = &missing_query["structuredContent"];
        assert_eq!(data["status"], "invalid_request");
        assert_eq!(data["input_dispatch"], "not_dispatched");
        assert!(data["next_action"].is_string());
        assert!(data.get("observation").is_none());
        for (count, expected) in [(22, "unavailable"), (23, "invalid_request")] {
            let result = request(
                &mut input, &mut output, 170 + count, "tools/call",
                json!({"name":"desktop_steps","arguments":{
                    "request_id":format!("limit-{count}"),
                    "steps":vec![json!({"op":"wait","window":{"app":"editor"}}); count as usize],
                }}),
            ).await;
            let data = &result["structuredContent"];
            assert_eq!(data["status"], expected);
            if expected == "invalid_request" {
                assert_eq!(data["input_dispatch"], "not_dispatched");
            }
        }
        let right_click = tools.iter().find(|tool| tool["name"] == "right_click").unwrap();
        let schema = &right_click["inputSchema"];
        assert_eq!(schema["required"], json!(["session_id", "frame_id", "x", "y"]));
        assert!(schema["properties"].get("verification_region").is_some());
        assert!(schema["properties"].get("expected_result").is_none());
        assert_eq!(schema["additionalProperties"], false);
        let drag = tools.iter().find(|tool| tool["name"] == "drag").unwrap();
        let schema = &drag["inputSchema"];
        assert_eq!(schema["required"], json!(["session_id", "frame_id", "start", "end"]));
        assert_eq!(schema["additionalProperties"], false);
        let accessible = tools.iter().find(|tool| tool["name"] == "click_accessible").unwrap();
        let direct = &accessible["inputSchema"];
        assert_eq!(direct["required"], json!(["session_id"]));
        assert!(direct["properties"].get("image_result").is_none());
        for field in ["control", "target_ref", "transition", "expected_result", "expected_focus_ref"] {
            assert!(direct["properties"].get(field).is_some());
        }
        for name in ["type_text", "press_key", "press_shortcut"] {
            let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
            let schema = &tool["inputSchema"];
            assert!(schema["properties"].get("expected_focus_ref").is_some());
            assert!(!schema["required"].as_array().unwrap().iter().any(|field| field == "expected_focus_ref"));
            assert!(schema["properties"].get("frame_id").is_some());
            assert!(schema["properties"].get("idempotency_key").is_some());
        }
        assert!(direct["properties"].get("frame_id").is_none());
        let status = call(&mut input, &mut output, 3, "desktop_status").await;
        let mut names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        names.sort_unstable();
        assert_eq!(status["structuredContent"]["adapter_tools"], json!(names));
        assert_eq!(status["isError"], true);
        assert_eq!(status["structuredContent"]["status"], "unavailable");
        for (id, name) in [(4, "screenshot"), (5, "describe_screen")] {
            let result = call(&mut input, &mut output, id, name).await;
            if name == "describe_screen" {
                assert_eq!(result["isError"], true);
                assert_eq!(result["structuredContent"]["status"], "unavailable");
                assert!(result["structuredContent"]["message"].as_str().unwrap().contains("XDG_RUNTIME_DIR"));
            } else {
                assert_description_error(&result, "Start sharing in the panel");
            }
        }
        for (id, name, arguments) in [
            (6, "click", json!({"session_id":"unused","frame_id": "unused", "x": 10, "y": 10})),
            (
                7,
                "scroll",
                json!({"session_id":"unused","frame_id": "unused", "x": 10, "y": 10, "axis": "vertical", "steps": 1}),
            ),
            (8, "type_text", json!({"session_id":"unused","text": "test"})),
            (9, "press_key", json!({"session_id":"unused","key": "enter"})),
            (10, "desktop_action", json!({"session_id":"unused","instruction":"Click Save"})),
            (11, "move_pointer", json!({"session_id":"unused","frame_id": "unused", "x": 10, "y": 10})),
            (12, "move_and_click", json!({"session_id":"unused","frame_id": "unused", "x": 10, "y": 10})),
            (13, "click_accessible", json!({"session_id":"unused","control":{"name":"Save"}})),
            (14, "press_shortcut", json!({"session_id":"unused","modifiers":["ctrl"],"key":"c"})),
            (15, "right_click", json!({"session_id":"unused","frame_id": "unused", "x": 10, "y": 10})),
            (16, "drag", json!({"session_id":"unused","frame_id":"unused","start":{"x":10,"y":10},"end":{"x":20,"y":30}})),
        ] {
            let result = request(
                &mut input,
                &mut output,
                id,
                "tools/call",
                json!({"name":name,"arguments":arguments}),
            )
            .await;
            if name == "desktop_action" {
                assert_eq!(result["isError"], true);
                assert_eq!(result["structuredContent"]["status"], "unavailable");
            } else {
                assert_eq!(result["isError"], true);
                assert_eq!(result["structuredContent"]["status"], "rejected_before_dispatch");
                assert_eq!(result["structuredContent"]["observe_before_retry"], false);
                if name == "click_accessible" {
                    assert_eq!(result["structuredContent"]["input_dispatch"], "not_dispatched");
                    assert_eq!(result["structuredContent"]["source"], "accessibility");
                }
            }
        }
        for (id, name) in [(17, "click"), (18, "move_and_click")] {
            let verified = request(
                &mut input,
                &mut output,
                id,
                "tools/call",
                json!({"name":name,"arguments":{
                    "session_id":"unused","frame_id":"unused","x":10,"y":10,
                    "expected_result":{"control":{"name":"Preview","role":"button"}}
                }}),
            )
            .await;
            assert_eq!(verified["isError"], true);
            assert_eq!(
                verified["structuredContent"]["input_dispatch"],
                "not_dispatched"
            );
            assert_eq!(
                verified["structuredContent"]["verification"]["status"],
                "not_attempted"
            );
        }
        drop(input);
        assert!(server.wait().await.unwrap().success());
    })
    .await
    .expect("the desktop MCP session timed out");
}

#[tokio::test]
async fn describes_fixture_through_local_ollama_api() {
    let observation = json!({
        "summary": "A test editor with a Save button.",
        "visible_text": ["Test Editor", "Save"],
        "controls": [{"label": "Save", "role": "button", "state": "enabled"}],
        "uncertainties": []
    });
    let reply = observation.clone();
    let router = Router::new().route(
        "/api/chat",
        post(move |Json(body): Json<Value>| async move {
            assert_eq!(body["model"], "qwen3-vl:4b-instruct");
            assert_eq!(body["stream"], false);
            assert_eq!(body["messages"][0]["role"], "user");
            assert_eq!(
                body["messages"][0]["content"],
                include_str!("../src/prompts/screen-description.txt").trim_end()
            );
            let images = body["messages"][0]["images"].as_array().unwrap();
            assert_eq!(images.len(), 1);
            assert_eq!(
                STANDARD.decode(images[0].as_str().unwrap()).unwrap(),
                include_bytes!("../fixtures/test-editor.png")
            );
            assert_eq!(body["format"]["type"], "object");
            let fields = &body["format"]["properties"];
            assert_eq!(fields["controls"]["maxItems"], 6);
            assert_eq!(fields["visible_text"]["maxItems"], 6);
            assert_eq!(fields["visible_text"]["items"]["maxLength"], 60);
            for field in ["summary", "visible_text", "controls", "uncertainties"] {
                assert!(
                    body["format"]["required"]
                        .as_array()
                        .unwrap()
                        .contains(&json!(field))
                );
            }
            Json(json!({"message": {"content": reply.to_string()}}))
        }),
    );

    let result = describe_with_stub(router, "3000").await;
    let mut expected = observation;
    expected["frame_id"] = json!("fixture:test-editor");
    expected["source"] = json!("vision");
    let timing = &result["structuredContent"]["timing_ms"];
    assert!(timing["preprocess"].is_u64());
    assert!(timing["model_request"].is_u64());
    expected["timing_ms"] = timing.clone();
    expected["coverage"] = json!({
        "scope":"selective_overview", "text_is_excerpted":true,
        "control_limit_reached":false, "text_limit_reached":false
    });
    assert_structured_text(&result, expected);
    assert_eq!(result["content"].as_array().unwrap().len(), 1);
}

#[cfg(all(target_os = "macos", feature = "macos"))]
#[allow(dead_code)]
#[path = "../src/macos/peer.rs"]
mod macos_peer_fixture;

#[cfg(all(unix, feature = "macos"))]
#[tokio::test]
async fn macos_mode_routes_keyboard_input_and_drops_an_ended_description() {
    use std::{
        fs,
        os::unix::fs::{OpenOptionsExt as _, symlink},
        path::PathBuf,
    };

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    timeout(Duration::from_secs(10), async {
        let directory = std::env::temp_dir().join(format!("desktop-mcp-test-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let scratch = Scratch(directory);
        let bundle = scratch.0.join("Desktop MCP Test.app/Contents/MacOS");
        fs::create_dir_all(&bundle).unwrap();
        let server_path = bundle.join("linux-desktop-mcp");
        fs::copy(env!("CARGO_BIN_EXE_linux-desktop-mcp"), &server_path).unwrap();
        let server_link = scratch.0.join("linux-desktop-mcp");
        symlink(&server_path, &server_link).unwrap();
        let panel = bundle.join("DesktopMCPShare");
        let png = STANDARD.encode(include_bytes!("../fixtures/test-editor.png"));
        let disconnected = json!({"status":"disconnected","local_descriptions_enabled":false});
        let session_id = "d84c33c0-5e6d-4b57-bb54-ff92ed42023f";
        let frame_id = "1d063ec4-3308-4c23-ad9f-376ef192cf0f";
        let connected = json!({"status":"connected","session_id":session_id,"model_revision":"initial","keyboard_idle":true,"input_idle":true,"control_enabled":true,"input_pace":"natural"});
        let inspect_status = json!({"status":"connected","session_id":session_id,"inspection_trusted":true,"control_enabled":false,"local_descriptions_enabled":false});
        let inspect_query = json!({"session_id":session_id,"query":"mail","within_ref":null});
        let inspect_node = json!({"ref":frame_id,"role":"text_field","name":"Contact email","focused":true});
        let inspection = json!({"status":"inspected","session_id":session_id,"nodes":[inspect_node]});
        let mut screenshots_only = connected.clone();
        screenshots_only["local_descriptions_enabled"] = json!(false);
        let mut descriptions_enabled = connected.clone();
        descriptions_enabled["local_descriptions_enabled"] = json!(true);
        let frame = json!({"status":"connected","session_id":session_id,"png":png,"frame_id":frame_id});
        let mut screenshot_only_frame = frame.clone();
        screenshot_only_frame["local_descriptions_enabled"] = json!(false);
        screenshot_only_frame["keyboard_eligible"] = json!(true);
        let private_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let description_frame = json!({"status":"connected","session_id":session_id,"png":png,"model_revision":"initial"});
        let mut disabled_description_frame = description_frame.clone();
        disabled_description_frame["local_descriptions_enabled"] = json!(false);
        let mut private_frame = description_frame.clone();
        private_frame["model_port"] = json!(private_listener.local_addr().unwrap().port());
        private_frame["model_name"] = json!("qwen3-vl:2b-instruct");
        private_frame["model_pid"] = json!(std::process::id());
        #[cfg(target_os = "macos")]
        let instance = macos_peer_fixture::process_instance(std::process::id()).unwrap();
        #[cfg(not(target_os = "macos"))]
        let instance = 1;
        private_frame["model_instance"] = json!(instance);
        private_frame["local_descriptions_enabled"] = json!(true);
        let mut configured_frame = description_frame.clone();
        configured_frame["model_name"] = json!("qwen3-vl:8b-instruct");
        let large_image = image::load_from_memory(include_bytes!("../fixtures/test-editor.png"))
            .unwrap()
            .resize_exact(1440, 900, image::imageops::FilterType::Nearest);
        let mut large_png = Cursor::new(Vec::new());
        large_image.write_to(&mut large_png, image::ImageFormat::Png).unwrap();
        configured_frame["png"] = json!(STANDARD.encode(large_png.into_inner()));
        let key = json!({"session_id":session_id,"frame_id":frame_id,"key":"enter"});
        let sent = json!({"status":"input_sent"});
        let typed = json!({"status":"input_sent","input_pace":"natural"});
        let interrupted = json!({"status":"error","message":"Local input is active."});
        let moving = json!({"status":"input_moving"});
        let changed = json!({"status":"error","message":"The target area changed."});
        let recovery_id = "0bb4f20e-97eb-4458-ab44-13ea2b15cc79";
        let hovered = image::RgbImage::from_pixel(480, 300, image::Rgb([25, 50, 75]));
        let mut hover_png = std::io::Cursor::new(Vec::new());
        hovered.write_to(&mut hover_png, image::ImageFormat::Png).unwrap();
        let hover_png = STANDARD.encode(hover_png.into_inner());
        let hover = json!({"status":"hover_changed","action_id":"%s","session_id":session_id,"frame_id":recovery_id,"png":hover_png});
        let scrolling = json!({"status":"input_scrolling","input_pace":"slow"});
        let script = format!(
            "#!/bin/sh\nset -eu\n\
             next() {{ while IFS= read -r request; do if [ \"$request\" = model_guard ]; then printf '%s\\n' \"$modelstate\"; else return 0; fi; done; return 1; }}\n\
             reply() {{ next; [ \"$request\" = \"$1\" ]; if [ \"$1\" = status ]; then modelstate=$2; fi; printf '%s\\n' \"$2\"; }}\n\
             read_input() {{ next; case \"$request\" in \"input \"*\" \"*) ;; *) return 1 ;; esac; request=${{request#input }}; action=${{request%% *}}; request=${{request#* }}; }}\n\
             input_reply() {{ read_input; [ \"$request\" = \"$1\" ]; printf '%s\\n' \"$2\"; }}\n\
             step() {{ read_input; case \"$request\" in \"$1 \"*\"$2\"*) ;; *) return 1 ;; esac; printf '%s\\n' \"$3\"; }}\n\
             reply status '{disconnected}'\n\
             reply status '{screenshots_only}'\n\
             reply status '{screenshots_only}'\n\
             reply screenshot '{screenshot_only_frame}'\n\
             input_reply 'press_key {key}' '{sent}'\n\
             reply screenshot '{frame}'\n\
             step type_text_step '\"character\":\"é\",\"first\":true' '{typed}'\n\
             step type_text_step '\"character\":\"🙂\",\"first\":false' '{typed}'\n\
             reply screenshot '{frame}'\n\
             step type_text_step '\"character\":\"a\",\"first\":true' '{typed}'\n\
             step type_text_step '\"character\":\"b\",\"first\":false' '{interrupted}'\n\
             reply screenshot '{frame}'\n\
             step move_pointer_step '\"first\":true' '{moving}'\n\
             step move_pointer_step '\"first\":false' '{sent}'\n\
             reply screenshot '{frame}'\n\
             step move_pointer_step '\"gesture\":{{\"kind\":\"click\"}}' '{sent}'\n\
             step verify_pointer '\"session_id\":\"{session_id}\"' '{sent}'\n\
             step commit_pointer '\"session_id\":\"{session_id}\"' '{sent}'\n\
             reply screenshot '{frame}'\n\
             step move_pointer_step '\"gesture\":{{\"kind\":\"click\"}}' '{sent}'\n\
             step verify_pointer '\"session_id\":\"{session_id}\"' '{changed}'\n\
             reply screenshot '{frame}'\n\
             step move_pointer_step '\"gesture\":{{\"kind\":\"click\"}}' '{sent}'\n\
             step verify_pointer '\"session_id\":\"{session_id}\"' '{sent}'\n\
             read_input; case \"$request\" in commit_pointer*'\"return_hover_frame\":true'*) ;; *) exit 1 ;; esac; printf '{hover}\\n' \"$action\"\n\
             step move_pointer_step '\"frame_id\":\"{recovery_id}\"' '{sent}'\n\
             step verify_pointer '\"session_id\":\"{session_id}\"' '{sent}'\n\
             step commit_pointer '\"session_id\":\"{session_id}\"' '{sent}'\n\
             reply screenshot '{frame}'\n\
             step move_pointer_step '\"gesture\":{{\"axis\":\"vertical\",\"kind\":\"scroll\",\"steps\":2}}' '{sent}'\n\
             step verify_pointer '\"session_id\":\"{session_id}\"' '{sent}'\n\
             step commit_pointer '\"session_id\":\"{session_id}\"' '{scrolling}'\n\
             step commit_pointer '\"session_id\":\"{session_id}\"' '{sent}'\n\
             reply screenshot '{frame}'\n\
             step move_pointer_step '\"gesture\":{{\"axis\":\"horizontal\",\"kind\":\"scroll\",\"steps\":-3}}' '{sent}'\n\
             step verify_pointer '\"session_id\":\"{session_id}\"' '{sent}'\n\
             step commit_pointer '\"session_id\":\"{session_id}\"' '{scrolling}'\n\
             step commit_pointer '\"session_id\":\"{session_id}\"' '{interrupted}'\n\
             reply screenshot '{frame}'\n\
             reply status '{descriptions_enabled}'\n\
             reply description_frame '{private_frame}'\n\
             reply status '{descriptions_enabled}'\n\
             input_reply 'press_key {key}' '{sent}'\n\
             reply screenshot '{frame}'\n\
             reply status '{descriptions_enabled}'\n\
             reply description_frame '{private_frame}'\n\
             input_reply 'press_key {key}' '{sent}'\n\
             reply status '{descriptions_enabled}'\n\
             reply description_frame '{configured_frame}'\n\
             reply status '{descriptions_enabled}'\n\
             reply description_frame '{disabled_description_frame}'\n\
             reply status '{descriptions_enabled}'\n\
             reply description_frame '{private_frame}'\n\
             reply status '{screenshots_only}'\n\
             reply status '{connected}'\n\
             reply description_frame '{private_frame}'\n\
             reply status '{disconnected}'\n\
             reply status '{screenshots_only}'\n\
             reply status '{inspect_status}'\n\
             reply 'inspect {inspect_query}' '{inspection}'\n\
             reply status '{inspect_status}'\n\
             IFS= read -r request || true\n\
             dd if=/dev/zero bs=1048576 count=1 2>/dev/null\n\
             printf closed > \"$0.closed\"\n"
        );
        std::io::Write::write_all(
            &mut fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o700)
                .open(&panel)
                .unwrap(),
            script.as_bytes(),
        )
        .unwrap();

        let model_router = |summary: &'static str, expected_calls: Vec<(&'static str, bool)>| {
            let calls = std::sync::Arc::new(std::sync::Mutex::new(expected_calls.into_iter()));
            Router::new().route(
                "/api/chat",
                post(move |Json(body): Json<Value>| {
                    let calls = calls.clone();
                    async move {
                        let (expected_model, fail) = calls.lock().unwrap().next().unwrap();
                        assert_eq!(body["model"], expected_model);
                        if expected_model == "qwen3-vl:2b-instruct" {
                            assert_eq!(body["options"]["repeat_penalty"], 1.08);
                            assert_eq!(
                                body["messages"][0]["content"],
                                include_str!("../src/prompts/screen-description-small.txt").trim_end()
                            );
                        }
                        let screenshot = body["messages"][0]["images"][0].as_str().unwrap();
                        let png = STANDARD.decode(screenshot).unwrap();
                        if expected_model == "qwen3-vl:8b-instruct" {
                            let preview = image::load_from_memory(&png).unwrap();
                            assert_eq!((preview.width(), preview.height()), (960, 600));
                        } else {
                            assert_eq!(png, include_bytes!("../fixtures/test-editor.png"));
                        }
                        if fail {
                            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({})));
                        }
                        let description = json!({
                            "summary":summary,"visible_text":[],"controls":[],"uncertainties":[]
                        });
                        (StatusCode::OK, Json(json!({"message":{"content":description.to_string()}})))
                    }
                }),
            )
        };
        let private_router = model_router(
            "A test editor from the private service.",
            vec![
                ("qwen3-vl:2b-instruct", false),
                ("qwen3-vl:2b-instruct", true),
                ("qwen3-vl:2b-instruct", false),
                ("qwen3-vl:2b-instruct", false),
            ],
        );
        let private_stub = tokio::spawn(async move {
            axum::serve(private_listener, private_router).await.unwrap();
        });
        let router = model_router(
            "A test editor from the configured service.",
            vec![("qwen3-vl:8b-instruct", false), ("my-local-vision:latest", false)],
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let stub = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (mut legacy, mut legacy_input, mut legacy_output) = start(
            &["--macos-mcp", panel.to_str().unwrap()],
            &[("LINUX_DESKTOP_MCP_OLLAMA_PORT", "invalid")],
        ).await;
        let _ = call(&mut legacy_input, &mut legacy_output, 2, "desktop_status").await;
        let _ = call(&mut legacy_input, &mut legacy_output, 3, "desktop_status").await;
        let result = call(&mut legacy_input, &mut legacy_output, 4, "describe_screen").await;
        let disabled_message = "Local descriptions are off. Use the screenshot tool to observe the display.";
        assert_description_error(&result, disabled_message);
        let result = call(&mut legacy_input, &mut legacy_output, 5, "screenshot").await;
        assert_eq!(result["content"][0]["data"], png);
        drop(legacy_input);
        assert!(legacy.wait().await.unwrap().success());
        let (mut server, mut input, mut output) = start_command(
            Command::new(server_link),
            &["--macos-mcp"],
            &[
                ("LINUX_DESKTOP_MCP_OLLAMA_PORT", &port),
                ("DESKTOP_MCP_OLLAMA_MODEL", "../invalid-default"),
                ("LINUX_DESKTOP_MCP_OLLAMA_TIMEOUT_MS", "stale-value"),
            ],
        )
        .await;

        let listed = request(&mut input, &mut output, 2, "tools/list", json!({})).await;
        let tools = listed["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 9);
        for name in ["desktop_status", "inspect_window", "screenshot", "describe_screen", "press_key", "type_text", "move_pointer", "click", "scroll"] {
            assert!(tools.iter().any(|tool| tool["name"] == name));
        }
        for name in ["press_key", "type_text"] {
            let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
            assert!(tool["inputSchema"]["properties"].get("expected_focus_ref").is_none());
        }
        let status = call(&mut input, &mut output, 3, "desktop_status").await;
        assert_eq!(status["structuredContent"]["status"], "disconnected");
        assert_eq!(status["structuredContent"]["local_descriptions_enabled"], false);
        let status = call(&mut input, &mut output, 4, "desktop_status").await;
        assert_eq!(status["structuredContent"]["session_id"], session_id);
        assert_eq!(status["structuredContent"]["control_enabled"], true);
        assert_eq!(status["structuredContent"]["keyboard_frame_required"], true);
        assert_eq!(status["structuredContent"]["keyboard_idle"], true);
        assert_eq!(status["structuredContent"]["input_idle"], true);
        assert_eq!(status["structuredContent"]["input_pace"], "natural");
        assert_eq!(status["structuredContent"]["local_descriptions_enabled"], false);
        let result = call(&mut input, &mut output, 25, "describe_screen").await;
        assert_description_error(&result, disabled_message);

        let result = call(&mut input, &mut output, 5, "screenshot").await;
        assert_eq!(result["content"][0]["data"], png);
        let metadata: Value = serde_json::from_str(result["content"][1]["text"].as_str().unwrap()).unwrap();
        assert_eq!(metadata["source"], "monitor");
        assert_eq!(metadata["session_id"], session_id);
        assert_eq!(metadata["frame_id"], frame_id);
        assert_eq!(metadata["keyboard_eligible"], true);
        assert_eq!(metadata["pointer_eligible"], true);
        assert_eq!(metadata["pixel_size"], json!([480, 300]));

        let result = request(&mut input, &mut output, 6, "tools/call", json!({"name":"press_key","arguments":key})).await;
        assert_eq!(result["structuredContent"], json!({"status":"sent"}));

        let _ = call(&mut input, &mut output, 7, "screenshot").await;
        let result = request(&mut input, &mut output, 8, "tools/call", json!({"name":"type_text","arguments":{"session_id":session_id,"frame_id":frame_id,"text":"é🙂"}})).await;
        assert_eq!(result["structuredContent"], json!({"status":"sent","characters_sent":2}));

        let _ = call(&mut input, &mut output, 9, "screenshot").await;
        let result = request(&mut input, &mut output, 10, "tools/call", json!({"name":"type_text","arguments":{"session_id":session_id,"frame_id":frame_id,"text":"abc"}})).await;
        assert_eq!(result["structuredContent"]["message"], "Confirmed 1 of 3 characters. Local input is active.");
        assert_eq!(result["structuredContent"]["characters_confirmed"], 1);
        assert_eq!(result["structuredContent"]["current_character_uncertain"], false);
        assert_eq!(result["structuredContent"]["observe_before_retry"], true);

        let _ = call(&mut input, &mut output, 11, "screenshot").await;
        let result = request(&mut input, &mut output, 12, "tools/call", json!({"name":"move_pointer","arguments":{"session_id":session_id,"frame_id":frame_id,"x":156,"y":75}})).await;
        assert_eq!(result["structuredContent"], json!({"status":"sent"}));

        let target = json!({"session_id":session_id,"frame_id":frame_id,"x":156,"y":75,"verification_region":{"x":120,"y":50,"width":100,"height":80}});
        let _ = call(&mut input, &mut output, 13, "screenshot").await;
        let result = request(&mut input, &mut output, 14, "tools/call", json!({"name":"click","arguments":target})).await;
        assert_eq!(result["structuredContent"]["status"], "sent");
        assert_eq!(result["structuredContent"]["pointer_motion"], "dispatched");
        assert_eq!(result["structuredContent"]["input_dispatch"], "dispatched");
        let _ = call(&mut input, &mut output, 15, "screenshot").await;
        let result = request(&mut input, &mut output, 16, "tools/call", json!({"name":"click","arguments":target})).await;
        assert_eq!(result["isError"], true);
        assert_eq!(result["structuredContent"]["message"], "The target area changed.");
        assert_eq!(result["structuredContent"]["pointer_motion"], "dispatched");
        assert_eq!(result["structuredContent"]["input_dispatch"], "not_dispatched");
        assert!(result["structuredContent"].get("recovery_frame").is_none());

        let _ = call(&mut input, &mut output, 101, "screenshot").await;
        let result = request(&mut input, &mut output, 102, "tools/call", json!({"name":"click","arguments":target})).await;
        assert_eq!(result["isError"], true);
        let fields = &result["structuredContent"];
        assert_eq!(fields["status"], "not_activated");
        assert_eq!(fields["input_dispatch"], "not_dispatched");
        let recovery = &fields["recovery_frame"];
        assert_eq!(recovery["session_id"], session_id);
        assert_eq!(recovery["frame_id"], recovery_id);
        assert_eq!(recovery["pixel_size"], json!([480,300]));
        assert_eq!(recovery["keyboard_eligible"], false);
        assert_eq!(result["content"][1]["data"], hover_png);
        let mut retry = target.clone();
        retry["frame_id"] = recovery["frame_id"].clone();
        let result = request(&mut input, &mut output, 103, "tools/call", json!({"name":"click","arguments":retry})).await;
        assert_eq!(result["structuredContent"]["status"], "sent");

        let mut scroll = target;
        scroll["axis"] = json!("vertical");
        scroll["steps"] = json!(25);
        let result = request(&mut input, &mut output, 17, "tools/call", json!({"name":"scroll","arguments":scroll})).await;
        assert_description_error(&result, "Scroll steps must be between -24 and 24 and cannot be zero.");
        let _ = call(&mut input, &mut output, 18, "screenshot").await;
        scroll["steps"] = json!(2);
        let result = request(&mut input, &mut output, 19, "tools/call", json!({"name":"scroll","arguments":scroll})).await;
        assert_eq!(result["structuredContent"]["status"], "sent");
        assert_eq!(result["structuredContent"]["scroll_steps_confirmed"], 2);
        let _ = call(&mut input, &mut output, 20, "screenshot").await;
        scroll["axis"] = json!("horizontal");
        scroll["steps"] = json!(-3);
        let result = request(&mut input, &mut output, 21, "tools/call", json!({"name":"scroll","arguments":scroll})).await;
        assert_eq!(result["structuredContent"]["scroll_steps_confirmed"], 1);
        assert_eq!(result["structuredContent"]["current_dispatch_uncertain"], false);
        assert_eq!(result["structuredContent"]["observe_before_retry"], true);

        let _ = call(&mut input, &mut output, 28, "screenshot").await;
        let result = call(&mut input, &mut output, 22, "describe_screen").await;
        assert_eq!(
            result["structuredContent"]["summary"],
            "A test editor from the private service."
        );
        assert_eq!(result["structuredContent"]["session_id"], session_id);
        assert_ne!(result["structuredContent"]["frame_id"], frame_id);
        assert!(result["structuredContent"].get("model_port").is_none());
        assert!(result["structuredContent"].get("model_name").is_none());
        let result = request(&mut input, &mut output, 29, "tools/call", json!({"name":"press_key","arguments":key})).await;
        assert_eq!(result["structuredContent"], json!({"status":"sent"}));

        let _ = call(&mut input, &mut output, 30, "screenshot").await;
        let result = call(&mut input, &mut output, 31, "describe_screen").await;
        assert_description_error(&result, "The request could not be completed. Use screenshot.");
        let result = request(&mut input, &mut output, 32, "tools/call", json!({"name":"press_key","arguments":key})).await;
        assert_eq!(result["structuredContent"], json!({"status":"sent"}));

        let result = call(&mut input, &mut output, 23, "describe_screen").await;
        assert_description_error(&result, "Set up the private local model");

        let result = call(&mut input, &mut output, 24, "describe_screen").await;
        assert_description_error(&result, disabled_message);

        let result = call(&mut input, &mut output, 26, "describe_screen").await;
        assert_description_error(&result, disabled_message);

        let result = call(&mut input, &mut output, 27, "describe_screen").await;
        assert_description_error(&result, "Sharing ended before the description was ready.");
        let legacy = call(&mut input, &mut output, 33, "inspect_window").await;
        assert_eq!(legacy["isError"], true);
        assert_eq!(legacy["structuredContent"]["screenshot_fallback"], true);
        let view = request(&mut input, &mut output, 34, "tools/call", json!({"name":"inspect_window","arguments":{"query":"mail"}})).await;
        assert_eq!(view["structuredContent"]["nodes"], json!([inspect_node]));
        assert_eq!(view["structuredContent"]["coverage"], "complete");
        drop(input);
        assert!(server.wait().await.unwrap().success());
        assert_eq!(fs::read_to_string(panel.with_extension("closed")).unwrap(), "closed");
        private_stub.abort();
        stub.abort();
    })
    .await
    .expect("the macOS MCP session timed out");
}

#[cfg(all(unix, feature = "macos"))]
#[tokio::test]
async fn macos_lost_input_reply_requires_display_inspection() {
    use std::{fs, os::unix::fs::PermissionsExt as _, path::PathBuf};

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    timeout(Duration::from_secs(10), async {
        let directory =
            std::env::temp_dir().join(format!("desktop-mcp-lost-reply-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let scratch = Scratch(directory);
        let panel = scratch.0.join("test-panel");
        let session = "d84c33c0-5e6d-4b57-bb54-ff92ed42023f";
        let frame_id = "1d063ec4-3308-4c23-ad9f-376ef192cf0f";
        let connected = json!({"status":"connected","session_id":session});
        let png = STANDARD.encode(include_bytes!("../fixtures/test-editor.png"));
        let frame =
            json!({"status":"connected","session_id":session,"png":png,"frame_id":frame_id});
        let key = json!({"session_id":session,"frame_id":frame_id,"key":"enter"});
        let script = format!(
            "#!/bin/sh\nset -eu\n\
             IFS= read -r request\n\
             [ \"$request\" = status ]\n\
             printf '%s\\n' '{connected}'\n\
             IFS= read -r request\n\
             [ \"$request\" = screenshot ]\n\
             printf '%s\\n' '{frame}'\n\
             IFS= read -r request\n\
             case \"$request\" in 'input '*' press_key {key}') ;; *) exit 1 ;; esac\n\
             printf accepted > \"$0.accepted\"\n"
        );
        fs::write(&panel, script).unwrap();
        fs::set_permissions(&panel, fs::Permissions::from_mode(0o700)).unwrap();
        let (mut server, mut input, mut output) =
            start(&["--macos-mcp", panel.to_str().unwrap()], &[]).await;

        let result = call(&mut input, &mut output, 2, "desktop_status").await;
        assert_eq!(result["structuredContent"]["session_id"], session);
        let result = call(&mut input, &mut output, 3, "screenshot").await;
        assert_eq!(result["content"][0]["data"], png);

        let result = request(
            &mut input,
            &mut output,
            4,
            "tools/call",
            json!({"name":"press_key","arguments":key}),
        )
        .await;
        assert_eq!(
            fs::read_to_string(panel.with_extension("accepted")).unwrap(),
            "accepted"
        );
        assert_eq!(result["isError"], true);
        assert_eq!(
            result["structuredContent"],
            json!({
                "status": "outcome_unknown",
                "message": "The sharing panel closed. Inspect the display before retrying.",
                "observe_before_retry": true,
            })
        );
        let result = request(
            &mut input,
            &mut output,
            5,
            "tools/call",
            json!({"name":"press_key","arguments":key}),
        )
        .await;
        assert_description_error(
            &result,
            "Start a sharing session with keyboard input enabled.",
        );

        drop(input);
        assert!(server.wait().await.unwrap().success());
    })
    .await
    .expect("the macOS MCP session timed out");
}

#[cfg(all(unix, feature = "macos"))]
#[tokio::test]
async fn macos_cancellation_reaches_a_forwarded_pointer_commit_and_drains_its_reply() {
    macos_cancellation_reaches_forwarded_commit(false).await;
}

#[cfg(all(unix, feature = "macos"))]
#[tokio::test]
async fn macos_stdin_eof_cancels_forwarded_pointer_input_before_reply_drain() {
    macos_cancellation_reaches_forwarded_commit(true).await;
}

#[cfg(all(unix, feature = "macos"))]
async fn macos_cancellation_reaches_forwarded_commit(disconnect: bool) {
    use std::{fs, os::unix::fs::PermissionsExt as _, path::PathBuf};

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    timeout(Duration::from_secs(10), async {
        let directory =
            std::env::temp_dir().join(format!("desktop-mcp-cancel-{}-{disconnect}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let scratch = Scratch(directory);
        let panel = scratch.0.join("test-panel");
        let commit_received = panel.with_extension("commit");
        let cancel_received = panel.with_extension("cancel");
        let session = "d84c33c0-5e6d-4b57-bb54-ff92ed42023f";
        let frame_id = "1d063ec4-3308-4c23-ad9f-376ef192cf0f";
        let connected = json!({"status":"connected","session_id":session});
        let frame = json!({
            "status":"connected","session_id":session,"frame_id":frame_id,
            "png":STANDARD.encode(include_bytes!("../fixtures/test-editor.png")),
        });
        let sent = json!({"status":"input_sent"});
        let cancelled = json!({"status":"error","message":"macOS input cancelled."});
        let after_cancel = if disconnect {
            "IFS= read -r request || true".to_owned()
        } else {
            format!("reply status '{connected}'\nIFS= read -r request || true")
        };
        let script = format!(
            r#"#!/bin/sh
set -eu
reply() {{
    IFS= read -r request
    [ "$request" = "$1" ]
    printf '%s\n' "$2"
}}
read_step() {{
    IFS= read -r request
    payload="${{request#input }}"
    [ "$payload" != "$request" ]
    action="${{payload%% *}}"
    case "${{payload#* }}" in "$1 "*) ;; *) exit 1 ;; esac
}}
reply status '{connected}'
reply screenshot '{frame}'
read_step move_pointer_step
printf '%s\n' '{sent}'
read_step verify_pointer
printf '%s\n' '{sent}'
read_step commit_pointer
printf received > "$0.commit"
IFS= read -r request
[ "$request" = "cancel_input $action" ]
printf received > "$0.cancel"
printf '%s\n' '{cancelled}'
{after_cancel}
"#
        );
        fs::write(&panel, script).unwrap();
        fs::set_permissions(&panel, fs::Permissions::from_mode(0o700)).unwrap();
        let (mut server, mut input, mut output) =
            start(&["--macos-mcp", panel.to_str().unwrap()], &[]).await;
        let _ = call(&mut input, &mut output, 2, "desktop_status").await;
        let _ = call(&mut input, &mut output, 3, "screenshot").await;
        send(
            &mut input,
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
                "name":"click","arguments":{"session_id":session,"frame_id":frame_id,"x":10,"y":10}
            }}),
        )
        .await;
        while !commit_received.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        if disconnect {
            drop(input);
            // Keep stdout open so a broken implementation reaches the SDK's
            // five-second drain timeout instead of noticing a failed stdout write.
            timeout(Duration::from_secs(3), async {
                while !cancel_received.exists() {
                    sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("stdio EOF did not cancel the forwarded input promptly");
        } else {
            send(
                &mut input,
                json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":4}}),
            )
            .await;
            // The next status must receive its own reply after cancellation drains.
            let status = call(&mut input, &mut output, 5, "desktop_status").await;
            assert_eq!(status["structuredContent"]["session_id"], session);
            drop(input);
        }
        assert_eq!(fs::read_to_string(cancel_received).unwrap(), "received");
        assert!(server.wait().await.unwrap().success());
    })
    .await
    .expect("the macOS input cancellation test timed out");
}

#[tokio::test]
async fn focused_description_is_discoverable_and_preserves_omitted_arguments() {
    timeout(Duration::from_secs(10), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let stub = tokio::spawn(async {
            let router = Router::new().route(
                "/api/chat",
                post(|Json(body): Json<Value>| async move {
                    let messages = body["messages"].as_array().unwrap();
                    let content = if messages.len() == 2 {
                        assert_eq!(messages[1]["content"], "Which button is visible?");
                        json!({"status":"answered","answer":"Save"})
                    } else {
                        json!({
                            "summary":"An editor.", "visible_text":[],
                            "controls":[], "uncertainties":[]
                        })
                    };
                    Json(json!({"message":{"content":content.to_string()}}))
                }),
            );
            axum::serve(listener, router).await.unwrap();
        });
        let (mut server, mut input, mut output) =
            start(&["--fixture"], &[("LINUX_DESKTOP_MCP_OLLAMA_PORT", &port)]).await;
        let listed = request(&mut input, &mut output, 2, "tools/list", json!({})).await;
        let description = listed["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "describe_screen")
            .unwrap();
        assert!(description["inputSchema"]["properties"].get("question").is_some());
        assert!(description["inputSchema"]["properties"].get("locate").is_some());
        assert!(description["inputSchema"]["properties"].get("control").is_some());

        let overview = request(
            &mut input, &mut output, 3, "tools/call", json!({"name":"describe_screen"}),
        ).await;
        assert_eq!(overview["structuredContent"]["summary"], "An editor.");
        assert!(overview["structuredContent"].get("answer").is_none());
        let focused = request(
            &mut input, &mut output, 4, "tools/call",
            json!({"name":"describe_screen","arguments":{"question":"  Which button is visible?  "}}),
        ).await;
        let result = &focused["structuredContent"];
        assert_eq!(result["frame_id"], "fixture:test-editor");
        assert_eq!(result["source"], "vision");
        assert_eq!(result["status"], "answered");
        assert_eq!(result["answer"], "Save");
        assert!(result["timing_ms"]["model_request"].is_u64());

        send(&mut input, json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{
            "name":"describe_screen","arguments":{"question":"  "}
        }})).await;
        assert_description_error(
            &response(&mut output, 5).await["result"],
            "Question must contain between 1 and 1000 characters",
        );
        let both = request(
            &mut input, &mut output, 6, "tools/call",
            json!({"name":"describe_screen","arguments":{
                "question":"Which button is visible?",
                "control":{"name":"Save","role":"button"}
            }}),
        ).await;
        assert_description_error(&both, "Supply at most one of question, locate, or control");
        let unsupported = request(
            &mut input, &mut output, 7, "tools/call",
            json!({"name":"describe_screen","arguments":{"control":{"name":"Save","role":"button"}}}),
        ).await;
        assert_eq!(unsupported["structuredContent"]["status"], "unavailable");
        assert_eq!(unsupported["structuredContent"]["source"], "accessibility");
        drop(input);
        assert!(server.wait().await.unwrap().success());
        stub.abort();
    })
    .await
    .expect("the focused MCP description test timed out");
}

#[tokio::test]
async fn large_fixture_overview_uses_the_live_model_input_size() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let router = Router::new().route(
        "/api/chat",
        post(|Json(body): Json<Value>| async move {
            let image = STANDARD
                .decode(body["messages"][0]["images"][0].as_str().unwrap())
                .unwrap();
            assert_eq!(
                png::Decoder::new(Cursor::new(image))
                    .read_info()
                    .unwrap()
                    .info()
                    .size(),
                (960, 540)
            );
            Json(json!({"message":{"content":json!({
            "summary":"Editor", "visible_text":[], "controls":[], "uncertainties":[]
        }).to_string()}}))
        }),
    );
    let stub = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/screenshots/ubuntu-gnome.png"
    );
    let (mut server, mut input, mut output) = start(
        &["--fixture-image", path],
        &[("LINUX_DESKTOP_MCP_OLLAMA_PORT", &port)],
    )
    .await;
    let reply = request(
        &mut input,
        &mut output,
        2,
        "tools/call",
        json!({"name":"describe_screen","arguments":{}}),
    )
    .await;
    assert_eq!(reply["structuredContent"]["summary"], "Editor");
    drop(input);
    assert!(
        timeout(Duration::from_secs(5), server.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    stub.abort();
}

#[tokio::test]
async fn visual_location_uses_one_model_request_and_returns_original_frame_pixels() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let calls = Arc::new(AtomicUsize::new(0));
    let model_calls = calls.clone();
    let router = Router::new().route(
        "/api/chat",
        post(move |Json(body): Json<Value>| {
            model_calls.fetch_add(1, Ordering::Relaxed);
            async move {
                let messages = body["messages"].as_array().unwrap();
                assert_eq!(messages.len(), 2);
                assert_eq!(messages[0]["role"], "system");
                assert_eq!(messages[1]["content"], "Second thumbnail in the top row");
                let images = messages[1]["images"].as_array().unwrap();
                assert_eq!(images.len(), 1);
                let image = STANDARD.decode(images[0].as_str().unwrap()).unwrap();
                let input = png::Decoder::new(Cursor::new(image)).read_info().unwrap();
                assert_eq!(input.info().size(), (960, 540));
                assert_eq!(body["format"]["properties"]["x"]["maximum"], 1000);
                assert_eq!(body["format"]["properties"]["y"]["minimum"], 0);
                let answer = json!({
                    "status":"located","target":"Second thumbnail","x":500,"y":500,
                    "bounds":{"left":250,"top":250,"right":750,"bottom":750}
                });
                Json(json!({"message":{"content":answer.to_string()}}))
            }
        }),
    );
    let stub = tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/screenshots/ubuntu-gnome.png"
    );
    // A slow image conversion should be distinguishable from adapter startup
    // or an EOF drain that never completes. Retain the call's own deadline.
    let (mut server, mut input, mut output) = timeout(
        Duration::from_secs(10),
        start(
            &["--fixture-image", path],
            &[("LINUX_DESKTOP_MCP_OLLAMA_PORT", &port)],
        ),
    )
    .await
    .expect("visual fixture startup timed out");
    let location = timeout(
        Duration::from_secs(10),
        request(
            &mut input,
            &mut output,
            2,
            "tools/call",
            json!({"name":"describe_screen","arguments":{"locate":"  Second thumbnail in the top row  "}}),
        ),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "visual location timed out after {} model calls",
            calls.load(Ordering::Relaxed)
        )
    });
    let result = &location["structuredContent"];
    assert_eq!(result["status"], "located");
    assert_eq!(result["target"], "Second thumbnail");
    assert_eq!(result["frame_id"], "fixture:custom");
    assert_eq!(result["source"], "vision");
    assert_eq!(result["pixel_size"], json!([1920, 1080]));
    assert_eq!(result["point"], json!({"x":960,"y":540}));
    assert_eq!(
        result["bounds"],
        json!({"x":480,"y":270,"width":960,"height":540})
    );
    assert_eq!(result["requires_screenshot_before_input"], true);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    drop(input);
    let exit = timeout(Duration::from_secs(5), server.wait())
        .await
        .expect("visual fixture failed to stop on EOF")
        .unwrap();
    assert!(exit.success());
    stub.abort();
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
#[tokio::test]
async fn newer_adapter_checks_panel_capabilities_before_using_new_requests() {
    use std::os::unix::fs::DirBuilderExt;
    use tokio::{io::AsyncReadExt, net::UnixListener};

    timeout(Duration::from_secs(10), async {
        let runtime = std::env::temp_dir().join(format!("desktop-mcp-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&runtime)
            .unwrap();
        let directory = runtime.join("linux-desktop-mcp");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let listener = UnixListener::bind(directory.join("desktop.sock")).unwrap();
        let expected_result = json!({"control":{"name":"Preview","role":"button"},"timeout_ms":300});
        let input_request = |action: &str| json!({"InputV2":{(action):{
            "point":{"session_id":"test","frame_id":"old-frame","x":10,"y":10,"verification_region":null},
            "expected_result":expected_result
        }}});
        let old_click_status = json!({"status":"sharing","supports_click_verification":true});
        let verified = json!({"status":"sent","input_dispatch":"dispatched","verification":{"status":"verified"}});
        let direct_arguments = json!({"session_id":"test","control":{"name":"Save","role":"button"}});
        let direct_request = json!({"InputV2":{"ClickAccessible":{
            "session_id":"test","control":{"name":"Save","role":"button"},"expected_result":null
        }}});
        let right_arguments = json!({
            "session_id":"test","frame_id":"old-frame","x":10,"y":10
        });
        let mut right_request = right_arguments.clone();
        right_request["verification_region"] = Value::Null;
        let drag_arguments = json!({
            "session_id":"test","frame_id":"old-frame","start":{"x":10,"y":10},"end":{"x":20,"y":30}
        });
        let replies = [
            (json!("Status"), json!({"status":"sharing","source":"Selected X11 monitor (800 × 600 pixels)"})),
            (json!("Screenshot"), json!({
                "source":"x11","frame_id":"old-frame","session_id":"test","pixel_size":[800,600],
                "control_revision":3,"portal_stream_id":"private-stream","pipewire_node_id":41
            })),
            (
                json!("Status"),
                json!({"status":"sharing","description_available":true}),
            ),
            // The legacy focused question and overview probe capabilities independently.
            (
                json!("Status"),
                json!({"status":"sharing","description_available":true}),
            ),
            (
                json!("Status"),
                json!({"status":"sharing","description_available":true,"supports_verified_model":true}),
            ),
            (
                json!({"VerifiedModel":"Description"}),
                json!({"summary":"An editor.","frame_id":"old-frame"}),
            ),
            // Exactly one status check covers capture, the question and the verified transport.
            (
                json!("Status"),
                json!({"status":"sharing","capture_available":true,"supports_focused_description":true,"supports_verified_model":true}),
            ),
            (
                json!({"VerifiedModel":{"FocusedDescription":"Which button is visible?"}}),
                json!({"answer":"Save","frame_id":"old-frame"}),
            ),
            (
                json!("Status"),
                json!({"status":"sharing","capture_available":false,"supports_visual_location":true,"supports_verified_model":true}),
            ),
            (
                json!("Status"),
                json!({"status":"sharing","description_available":true}),
            ),
            (json!("Status"), json!({"status":"sharing","supports_focused_description":true})),
            (json!("Status"), old_click_status.clone()),
            (json!("Status"), json!({"status":"sharing","supports_input_v2":true,"supports_click_verification":true})),
            (input_request("MoveAndClickVerified"), verified.clone()),
            (
                json!("Status"),
                json!({"status":"sharing","supports_input_v2":true,"supports_click_verification":true,"supports_paced_click_verification":true}),
            ),
            (input_request("ClickVerified"), verified),
            (json!("Status"), json!({"status":"sharing","supports_input_v2":true})),
            (json!("Status"), json!({"status":"sharing","supports_input_v2":true,"supports_accessible_click":true})),
            (direct_request, json!({"status":"sent","input_dispatch":"dispatched","source":"accessibility"})),
            (json!("Status"), json!({"status":"sharing","supports_input_v2":true,"keyboard_scope":"shared_display","supports_keyboard_replay":true})),
            (json!("Status"), json!({"status":"sharing","supports_input_v2":true,"keyboard_scope":"shared_display","supports_keyboard_replay":true,"supports_keyboard_shortcuts":true})),
            (json!({"InputV2":{"PressShortcut":{"session_id":"test","frame_id":"old-frame","modifiers":["ctrl"],"key":"c","idempotency_key":"copy"}}}),
                json!({"status":"sent","key_events_confirmed":1,"input_event_outcome_unknown":false})),
            (json!("Status"), json!({"status":"sharing","supports_input_v2":true})),
            (json!("Status"), json!({"status":"sharing","supports_input_v2":true,"supports_right_click":false})),
            (json!("Status"), json!({"status":"sharing","supports_input_v2":true,"supports_right_click":true,"supports_pointer_recovery":true})),
            (json!({"InputWithRecovery":{"RightClick":right_request}}), json!({"status":"sent","input_dispatch":"dispatched"})),
            (json!("Status"), json!({"status":"sharing","supports_input_v2":true})),
            (json!("Status"), json!({"status":"sharing","supports_input_v2":true,"supports_drag":false})),
            (json!("Status"), json!({"status":"sharing","supports_input_v2":true,"supports_drag":true,"supports_pointer_recovery":true})),
            (json!({"InputWithRecovery":{"Drag":drag_arguments}}), json!({
                "status":"sent", "input_dispatch":"dispatched", "drag_motion":"dispatched",
                "drag_end_verified":true, "drag_release":"dispatched"
            })),
            (json!("Status"), json!({"status":"sharing"})),
            // Legacy panels and monitor-only grants still support independent visual observation.
            (json!("Status"), json!({"status":"sharing","capture_available":true})),
            (json!("Status"), json!({"status":"sharing","supports_input_v2":true,"supports_accessible_click":true})),
            (json!("Status"), json!({"status":"sharing","supports_input_v2":true,"keyboard_scope":"shared_display"})),
            (json!("Status"), json!({"status":"sharing","capture_available":true,"window_protocol_v1":{"inspect":false,"reference_click":false,"targeted_typing":false}})),
            (json!("Status"), json!({"status":"sharing","capture_available":true})),
            (json!("Screenshot"), json!({"frame_id":"visual-frame","source":"monitor","session_id":"test"})),
        ];
        let panel = tokio::spawn(async move {
            for (expected, fields) in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut data = vec![0; socket.read_u32().await.unwrap() as usize];
                socket.read_exact(&mut data).await.unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&data).unwrap(), expected);
                let reply = if expected == "Screenshot" {
                    json!({"content":[
                        {"type":"image","data":"YWJj","mimeType":"image/png"},
                        {"type":"text","text":fields.to_string()}
                    ]})
                } else {
                    json!({"content":[{"type":"text","text":fields.to_string()}],"structuredContent":fields})
                }.to_string();
                socket.write_u32(reply.len() as u32).await.unwrap();
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let (mut server, mut input, mut output) = start(
            &["--desktop-mcp"],
            &[("XDG_RUNTIME_DIR", runtime.to_str().unwrap())],
        )
        .await;
        let status = call(&mut input, &mut output, 20, "desktop_status").await;
        let listed = request(&mut input, &mut output, 120, "tools/list", json!({})).await;
        let mut routes: Vec<_> = listed["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        routes.sort_unstable();
        assert_structured_text(&status, json!({"status":"sharing","source":"monitor","adapter_tools":routes}));
        let screenshot = call(&mut input, &mut output, 21, "screenshot").await;
        assert_eq!(screenshot["content"][0]["data"], "YWJj");
        let metadata: Value = serde_json::from_str(screenshot["content"][1]["text"].as_str().unwrap()).unwrap();
        assert_eq!(metadata, json!({"source":"monitor","frame_id":"old-frame","session_id":"test","pixel_size":[800,600],"control_revision":3}));
        let focused = request(
            &mut input,
            &mut output,
            2,
            "tools/call",
            json!({"name":"describe_screen","arguments":{"question":"Which button is visible?"}}),
        )
        .await;
        assert_description_error(&focused, "Request an overview or use screenshot");
        let legacy = call(&mut input, &mut output, 3, "describe_screen").await;
        assert_description_error(&legacy, "Restart the sharing panel");
        let overview = call(&mut input, &mut output, 30, "describe_screen").await;
        assert_eq!(overview["structuredContent"]["summary"], "An editor.");
        let answer = request(
            &mut input,
            &mut output,
            33,
            "tools/call",
            json!({"name":"describe_screen","arguments":{"question":"Which button is visible?"}}),
        ).await;
        assert_eq!(answer["structuredContent"]["answer"], "Save");
        let disabled = request(
            &mut input,
            &mut output,
            34,
            "tools/call",
            json!({"name":"describe_screen","arguments":{"locate":"Save button"}}),
        ).await;
        assert_description_error(&disabled, "Start sharing");
        let unsupported = request(
            &mut input,
            &mut output,
            4,
            "tools/call",
            json!({"name":"describe_screen","arguments":{"control":{"name":"Save"}}}),
        )
        .await;
        assert_eq!(unsupported["structuredContent"]["status"], "unavailable");
        let locate = request(
            &mut input,
            &mut output,
            8,
            "tools/call",
            json!({"name":"describe_screen","arguments":{"locate":"Save button"}}),
        ).await;
        assert_description_error(&locate, "Use screenshot to locate the target");
        let click_arguments = json!({
            "session_id":"test","frame_id":"old-frame","x":10,"y":10,"expected_result":expected_result
        });
        for (id, name, dispatch, verification) in [
            (5, "click", "not_dispatched", "not_attempted"),
            (6, "move_and_click", "dispatched", "verified"),
            (7, "click", "dispatched", "verified"),
        ] {
            let result = request(
                &mut input,
                &mut output,
                id,
                "tools/call",
                json!({"name":name,"arguments":click_arguments}),
            ).await;
            let result = &result["structuredContent"];
            assert_eq!(result["input_dispatch"], dispatch);
            assert_eq!(result["verification"]["status"], verification);
        }
        for (id, status, dispatch) in [
            (10, "unavailable", "not_dispatched"),
            (11, "sent", "dispatched"),
        ] {
            let result = request(
                &mut input,
                &mut output,
                id,
                "tools/call",
                json!({"name":"click_accessible","arguments":direct_arguments}),
            ).await;
            assert_eq!(result["structuredContent"]["status"], status);
            assert_eq!(result["structuredContent"]["input_dispatch"], dispatch);
        }
        for (id, status, count) in [(31, "rejected_before_dispatch", 0), (32, "sent", 1)] {
            let result = request(
                &mut input,
                &mut output,
                id,
                "tools/call",
                json!({"name":"press_shortcut","arguments":{
                    "session_id":"test","frame_id":"old-frame",
                    "modifiers":["ctrl"],"key":"c","idempotency_key":"copy"
                }}),
            ).await;
            assert_eq!(result["structuredContent"]["status"], status);
            assert_eq!(result["structuredContent"]["key_events_confirmed"], count);
        }
        for (id, dispatch, message) in [
            (12, "not_dispatched", Some("Restart the sharing panel")),
            (13, "not_dispatched", Some("locally approved pointer control")),
            (14, "dispatched", None),
        ] {
            let result = request(
                &mut input,
                &mut output,
                id,
                "tools/call",
                json!({"name":"right_click","arguments":right_arguments}),
            ).await;
            assert_eq!(result["structuredContent"]["input_dispatch"], dispatch);
            if let Some(message) = message {
                assert_eq!(result["isError"], true);
                assert!(
                    result["structuredContent"]["message"]
                        .as_str()
                        .is_some_and(|reason| reason.contains(message)),
                    "{result}"
                );
            }
        }
        for (id, status, release, message) in [
            (15, "rejected_before_dispatch", "not_dispatched", "Restart the sharing panel"),
            (16, "rejected_before_dispatch", "not_dispatched", "locally approved pointer control"),
            (17, "sent", "dispatched", ""),
        ] {
            let result = request(
                &mut input,
                &mut output,
                id,
                "tools/call",
                json!({"name":"drag","arguments":drag_arguments}),
            ).await;
            let data = &result["structuredContent"];
            assert_eq!(data["status"], status);
            assert_eq!(data["drag_release"], release);
            assert_eq!(data["drag_end_verified"], status == "sent");
            if !message.is_empty() {
                assert!(data["message"].as_str().unwrap().contains(message));
            }
        }
        let hold = request(
            &mut input,
            &mut output,
            18,
            "tools/call",
            json!({"name":"key_down","arguments":{
                "session_id":"test","frame_id":"old-frame","key":"a",
                "max_hold_ms":200,"request_id":"hold-on-old-panel"
            }}),
        ).await;
        assert_eq!(hold["structuredContent"]["status"], "rejected_before_dispatch");
        assert!(hold["structuredContent"]["message"].as_str().unwrap().contains("does not advertise key holds"));
        let reference = "53416424-daa6-4e31-9841-5a028bcc12cd";
        for (index, (name, arguments)) in [
            ("inspect_window",json!({})),
            ("click_accessible",json!({"session_id":"test","target_ref":reference})),
            ("type_text",json!({"session_id":"test","target_ref":reference,"text":"fixture"})),
            ("inspect_window",json!({})),
            ("inspect_desktop",json!({})),
        ].into_iter().enumerate() {
            let response = request(&mut input, &mut output, 40 + index as u32, "tools/call",
                json!({"name":name,"arguments":arguments})).await;
            let fields=&response["structuredContent"];
            if matches!(name, "inspect_window" | "inspect_desktop") {
                assert_eq!(fields["status"],"unsupported");
                assert_eq!(fields["screenshot_fallback"],true);
            } else {
                assert_eq!(fields["status"],"rejected_before_dispatch");
            }
        }
        let visual = call(&mut input,&mut output,45,"screenshot").await;
        assert_eq!(visual["content"][0]["type"],"image");
        drop(input);
        assert!(server.wait().await.unwrap().success());
        panel.await.unwrap();
        std::fs::remove_dir_all(runtime).unwrap();
    })
    .await
    .expect("the older-panel compatibility test timed out");
}

#[tokio::test]
async fn distinguishes_ollama_failures_without_returning_an_image() {
    let cases = [
        (StatusCode::OK, "not json", "response could not be read"),
        (
            StatusCode::OK,
            r#"{"message":{"content":"{\"summary\":\"missing fields\"}"}}"#,
            "response could not be interpreted",
        ),
        (
            StatusCode::NOT_FOUND,
            "",
            "Local descriptions are unavailable",
        ),
    ];
    for (status, body, expected) in cases {
        let router = Router::new().route(
            "/api/chat",
            post(move || async move { (status, body).into_response() }),
        );
        assert_description_error(&describe_with_stub(router, "3000").await, expected);
    }
}

#[tokio::test]
async fn reports_ollama_timeout_without_returning_an_image() {
    let router = Router::new().route(
        "/api/chat",
        post(|| async {
            sleep(Duration::from_secs(2)).await;
            StatusCode::OK
        }),
    );
    assert_description_error(&describe_with_stub(router, "150").await, "timed out");
}

#[track_caller]
fn assert_description_error(result: &Value, expected: &str) {
    assert_eq!(result["isError"], true);
    let blocks = result["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0]["type"], "text");
    let message = blocks[0]["text"].as_str().unwrap();
    assert!(message.contains(expected), "unexpected error: {message}");
    assert!(result.get("structuredContent").is_none());
}

async fn describe_with_stub(router: Router, timeout_ms: &str) -> Value {
    tool_with_stub(router, timeout_ms, "describe_screen", json!({})).await
}

async fn tool_with_stub(router: Router, timeout_ms: &str, name: &str, arguments: Value) -> Value {
    timeout(Duration::from_secs(10), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let stub = tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
        let (mut server, mut input, mut output) = start(
            &["--fixture"],
            &[
                ("LINUX_DESKTOP_MCP_OLLAMA_PORT", port.as_str()),
                ("LINUX_DESKTOP_MCP_OLLAMA_TIMEOUT_MS", timeout_ms),
            ],
        )
        .await;
        let result = request(
            &mut input,
            &mut output,
            2,
            "tools/call",
            json!({"name":name,"arguments":arguments}),
        )
        .await;
        drop(input);
        assert!(server.wait().await.unwrap().success());
        stub.abort();
        result
    })
    .await
    .expect("the MCP description test timed out")
}

async fn start(
    args: &[&str],
    settings: &[(&str, &str)],
) -> (Child, ChildStdin, Lines<BufReader<ChildStdout>>) {
    start_command(
        Command::new(env!("CARGO_BIN_EXE_linux-desktop-mcp")),
        args,
        settings,
    )
    .await
}

// Live-only tool references common in navigation and recovery guidance.
const LINUX_LIVE_TOOLS: [&str; 7] = [
    "desktop_steps",
    "click_accessible",
    "move_and_click",
    "inspect_desktop",
    "press_shortcut",
    "suggest_window_control",
    "wait_for_control",
];

async fn start_command(
    mut command: Command,
    args: &[&str],
    settings: &[(&str, &str)],
) -> (Child, ChildStdin, Lines<BufReader<ChildStdout>>) {
    let mut server = command
        .args(args)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKTOP_MCP_OLLAMA_MODEL")
        .envs(settings.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap()).lines();

    let initialized = request(
        &mut input,
        &mut output,
        1,
        "initialize",
        json!({"protocolVersion": "2025-11-25", "capabilities": {},
               "clientInfo": {"name": "stdio-test", "version": "1.0"}}),
    )
    .await;
    assert_eq!(initialized["protocolVersion"], "2025-11-25");
    assert_eq!(initialized["serverInfo"]["name"], "linux-desktop-mcp");
    assert!(initialized["capabilities"]["tools"].is_object());
    let instructions = initialized["instructions"].as_str().unwrap();
    assert!(instructions.contains("desktop_status"));
    assert_platform_neutral(instructions);
    let live = matches!(args.first().copied(), Some("--desktop-mcp" | "--macos-mcp"));
    assert_eq!(instructions.contains("recovery_frame"), live);
    if args.first().copied() != Some("--desktop-mcp") {
        for route in LINUX_LIVE_TOOLS {
            assert!(!instructions.contains(route), "unsupported route {route}");
        }
    }
    send(
        &mut input,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await;
    (server, input, output)
}

fn assert_structured_text(result: &Value, expected: Value) {
    assert_ne!(result["isError"], true);
    assert_eq!(result["structuredContent"], expected);
    assert_eq!(result["content"][0]["type"], "text");
    let text: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text, expected);
}

async fn call(
    input: &mut ChildStdin,
    output: &mut Lines<BufReader<ChildStdout>>,
    id: u32,
    name: &str,
) -> Value {
    request(
        input,
        output,
        id,
        "tools/call",
        json!({"name": name, "arguments": {}}),
    )
    .await
}

async fn request(
    input: &mut ChildStdin,
    output: &mut Lines<BufReader<ChildStdout>>,
    id: u32,
    method: &str,
    params: Value,
) -> Value {
    send(
        input,
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
    )
    .await;
    let message = response(output, id).await;
    assert!(message.get("error").is_none(), "MCP error: {message}");
    if method == "tools/list" {
        let catalog = &message["result"]["tools"];
        assert_platform_neutral(&catalog.to_string());
        let mut names = std::collections::BTreeSet::new();
        let tools = catalog.as_array().unwrap();
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            assert!(names.insert(name), "duplicate tool {name}");
            assert_eq!(tool["inputSchema"]["type"], "object", "{name}");
        }
        // Validate the actual tool references, independently of explanatory wording.
        for tool in tools {
            let description = tool["description"].as_str().unwrap();
            assert!(!description.trim().is_empty());
            for route in LINUX_LIVE_TOOLS {
                if description.contains(route) {
                    assert!(
                        names.contains(route),
                        "unavailable tool {route} in {description}"
                    );
                }
            }
        }
    }
    message["result"].clone()
}

fn assert_platform_neutral(text: &str) {
    let lower = text.to_ascii_lowercase();
    for implementation in [
        "x11", "wayland", "linux", "macos", "pipewire", "ollama", "at-spi",
    ] {
        assert!(
            !lower.contains(implementation),
            "Unexpected {implementation} in {text}"
        );
    }
}

async fn send(input: &mut ChildStdin, message: Value) {
    input
        .write_all(format!("{message}\n").as_bytes())
        .await
        .unwrap();
}

async fn response(output: &mut Lines<BufReader<ChildStdout>>, id: u32) -> Value {
    let line = output
        .next_line()
        .await
        .unwrap()
        .expect("MCP stdout closed");
    let message: Value = serde_json::from_str(&line).expect("expected MCP JSON on stdout");
    assert_eq!(message["jsonrpc"], "2.0");
    assert_eq!(message["id"], id);
    message
}

#[tokio::test]
async fn natural_action_returns_validated_preview_and_preserves_refusals() {
    for resolution in [
        json!({"status":"click","target":"Save","x":115,"y":215}),
        json!({"status":"rejected","reason":"ambiguous_target","message":"Two Save buttons"}),
        json!({"status":"rejected","reason":"unusable_target","message":"Save is disabled"}),
        json!({"status":"rejected","reason":"unsupported_instruction","message":"Only a single click is supported"}),
    ] {
        let reply = resolution.clone();
        let router = Router::new().route(
            "/api/chat",
            post(move |Json(body): Json<Value>| {
                let mut reply = reply.clone();
                async move {
                    if body["messages"][1]["images"].is_null() {
                        return Json(json!({"message":{"content":r#"{"action":"click"}"#}}));
                    }
                    assert_eq!(body["format"]["properties"]["x"]["maximum"], 1000);
                    if reply["status"] == "click" {
                        reply["x"] = json!(240);
                        reply["y"] = json!(720);
                    }
                    assert_eq!(body["messages"][0]["role"], "system");
                    assert_eq!(body["messages"][1]["content"], "Click Save");
                    let image = body["messages"][1]["images"][0].as_str().unwrap();
                    assert_eq!(
                        STANDARD.decode(image).unwrap(),
                        include_bytes!("../fixtures/test-editor.png")
                    );
                    Json(json!({"message":{"content":reply.to_string()}}))
                }
            }),
        );
        let result = tool_with_stub(
            router,
            "3000",
            "desktop_action",
            json!({"session_id":"fixture","instruction":"Click Save"}),
        )
        .await;
        let mut expected = json!({
            "status":"preview","executed":false,"frame_id":"fixture:test-editor","resolution":resolution
        });
        if expected["resolution"]["status"] == "click" {
            expected["requires_target_confirmation"] = json!(true);
            expected["warning"] = json!(
                "Inspect a fresh screenshot to confirm the target is visible, enabled, and unique before using direct input tools."
            );
        }
        assert_structured_text(&result, expected);
        assert_eq!(result["content"].as_array().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn natural_action_refuses_invalid_points_and_input_before_model_call() {
    let router = Router::new().route("/api/chat", post(|Json(body): Json<Value>| async move {
        if body["messages"][1]["images"].is_null() {
            return Json(json!({"message":{"content":r#"{"action":"click"}"#}}));
        }
        Json(json!({"message":{"content":r#"{"status":"click","target":"Save","x":1001,"y":1}"#}}))
    }));
    let result = tool_with_stub(
        router,
        "3000",
        "desktop_action",
        json!({"session_id":"fixture","instruction":"Click Save"}),
    )
    .await;
    assert_description_error(&result, "out-of-bounds");
    for arguments in [
        json!({"session_id":"old","instruction":"Click Save"}),
        json!({"session_id":"fixture","instruction":""}),
    ] {
        let result = tool_with_stub(Router::new(), "3000", "desktop_action", arguments).await;
        assert_eq!(result["isError"], true);
        assert!(!result.to_string().contains("HTTP"));
    }
}

#[tokio::test]
async fn vision_cannot_supply_a_keyboard_preview() {
    for reply in [
        json!({"status":"type_text","text":"sample"}),
        json!({"status":"press_key","key":"enter"}),
    ] {
        let router = Router::new().route(
            "/api/chat",
            post(move |Json(body): Json<Value>| {
                let answer = if body["messages"][1].get("images").is_none() {
                    json!({"action":"click"})
                } else {
                    reply.clone()
                };
                async move { Json(json!({"message":{"content":answer.to_string()}})) }
            }),
        );
        let result = tool_with_stub(
            router,
            "3000",
            "desktop_action",
            json!({"session_id":"fixture","instruction":"Click Save"}),
        )
        .await;
        assert_eq!(result["isError"], true);
        assert!(result.get("structuredContent").is_none());
    }
}

#[tokio::test]
async fn cancelled_model_work_allows_an_immediate_screenshot() {
    for (tool, arguments, cancel_during_visual) in [
        (
            "desktop_action",
            json!({"session_id":"fixture","instruction":"Click Save"}),
            false,
        ),
        (
            "desktop_action",
            json!({"session_id":"fixture","instruction":"Click Save"}),
            true,
        ),
        ("describe_screen", json!({}), false),
    ] {
        timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port().to_string();
            let entered = std::sync::Arc::new(tokio::sync::Notify::new());
            let entered_model = entered.clone();
            let router = Router::new().route(
                "/api/chat",
                post(move |Json(body): Json<Value>| {
                    let entered = entered_model.clone();
                    async move {
                        if cancel_during_visual && body["messages"][1]["images"].is_null() {
                            return Json(json!({"message":{"content":r#"{"action":"click"}"#}}));
                        }
                        entered.notify_one();
                        std::future::pending::<()>().await;
                        Json(json!({}))
                    }
                }),
            );
            let stub = tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
            let (mut server, mut input, mut output) =
                start(&["--fixture"], &[("LINUX_DESKTOP_MCP_OLLAMA_PORT", &port)]).await;
            send(
                &mut input,
                json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                    "name":tool,"arguments":arguments
                }}),
            )
            .await;
            entered.notified().await;
            send(
                &mut input,
                json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{
                    "requestId":2,"reason":"User took control"
                }}),
            )
            .await;
            let screenshot = call(&mut input, &mut output, 3, "screenshot").await;
            assert_eq!(screenshot["content"][0]["type"], "image");
            drop(input);
            assert!(server.wait().await.unwrap().success());
            stub.abort();
        })
        .await
        .expect("Cancellation did not interrupt local inference");
    }
}

#[tokio::test]
async fn unsupported_intent_never_sends_a_screenshot() {
    let router = Router::new().route(
        "/api/chat",
        post(|Json(body): Json<Value>| async move {
            assert!(body["messages"][1]["images"].is_null());
            Json(json!({"message":{"content":r#"{"action":"unsupported"}"#}}))
        }),
    );
    let result = tool_with_stub(
        router,
        "3000",
        "desktop_action",
        json!({"session_id":"fixture","instruction":"Scroll down three lines"}),
    )
    .await;
    assert_eq!(
        result["structuredContent"]["resolution"]["reason"],
        "unsupported_instruction"
    );
    assert_eq!(result["structuredContent"]["executed"], false);
}

#[tokio::test]
async fn keyboard_previews_work_with_the_model_down_and_preserve_arguments() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let literal = "  café\nReady Ω  ";
    for (instruction, resolution) in [
        (
            format!("Please, could you please type \"{literal}\"?"),
            json!({"status":"type_text","text":literal}),
        ),
        (
            "Type hello".into(),
            json!({"status":"type_text","text":"hello"}),
        ),
        (
            "Press Enter".into(),
            json!({"status":"press_key","key":"enter"}),
        ),
        (
            "Please press the Page Down key".into(),
            json!({"status":"press_key","key":"page_down"}),
        ),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let router = Router::new().route(
            "/api/chat",
            post(move || async move {
                seen.fetch_add(1, Ordering::SeqCst);
                StatusCode::SERVICE_UNAVAILABLE
            }),
        );
        let result = tool_with_stub(
            router,
            "3000",
            "desktop_action",
            json!({"session_id":"fixture","instruction":instruction}),
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_ne!(result["isError"], true);
        let preview = &result["structuredContent"];
        assert_eq!(preview["status"], "preview");
        assert_eq!(preview["executed"], false);
        assert_eq!(preview.get("frame_id"), Some(&Value::Null));
        assert_eq!(preview["resolution"], resolution);
        assert_eq!(preview["focus_scope"], "unavailable");
        assert!(preview["warning"].as_str().unwrap().contains("unavailable"));
        assert_structured_text(&result, preview.clone());
        assert_eq!(result["content"].as_array().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn invalid_keyboard_requests_never_produce_a_partial_preview() {
    for instruction in [
        "Type hello and press Enter",
        "Type \"hello\" then press Enter",
        "Type \"hello\" into the editor",
        "Type \"hello\" then click Save",
        "Press Shift+Enter",
        "Press Tab then Enter",
        "Press F12",
        "Press Enter 2 times",
        "Press Command+S",
        "Press Tab in the editor",
        "Please, could you hit Escape three times?",
        "Tap ⌘S",
    ] {
        let reply = tool_with_stub(
            Router::new(),
            "3000",
            "desktop_action",
            json!({"session_id":"fixture","instruction":instruction}),
        )
        .await;
        assert_ne!(reply["isError"], true, "{instruction}");
        let preview = &reply["structuredContent"];
        assert_eq!(preview["resolution"]["status"], "rejected", "{instruction}");
        assert_eq!(preview["resolution"]["reason"], "unsupported_instruction");
        assert_eq!(preview["executed"], false);
        assert_eq!(preview["frame_id"], Value::Null);
    }
}

#[tokio::test]
async fn keyboard_preview_rejects_the_wrong_session_without_model_inference() {
    let result = tool_with_stub(
        Router::new(),
        "3000",
        "desktop_action",
        json!({"session_id":"expired","instruction":"Press Enter"}),
    )
    .await;
    assert_description_error(&result, "requires session_id fixture");
}

#[tokio::test]
async fn distinguishes_exhausted_budget_and_empty_model_answers() {
    for (reply, expected) in [
        (
            json!({"done_reason":"length","message":{"content":""}}),
            "response was incomplete",
        ),
        (
            json!({"done_reason":"stop","message":{"content":""}}),
            "response was empty",
        ),
    ] {
        let router = Router::new().route(
            "/api/chat",
            post(move || {
                let reply = reply.clone();
                async move { Json(reply) }
            }),
        );
        let result = tool_with_stub(
            router,
            "3000",
            "desktop_action",
            json!({"session_id":"fixture","instruction":"Click Save"}),
        )
        .await;
        assert_description_error(&result, expected);
    }
}

#[tokio::test]
async fn custom_fixture_uses_its_actual_dimensions_for_screenshot_and_action() {
    timeout(Duration::from_secs(10), async {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/fixtures/screenshots/macos-hello.png"
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let router = Router::new().route(
            "/api/chat",
            post(|Json(body): Json<Value>| async move {
                let message = &body["messages"][1];
                let reply = if let Some(image) = message["images"][0].as_str() {
                    assert_eq!(
                        STANDARD.decode(image).unwrap(),
                        include_bytes!("../fixtures/screenshots/macos-hello.png")
                    );
                    r#"{"status":"click","target":"button","x":1000,"y":500}"#
                } else {
                    r#"{"action":"click"}"#
                };
                Json(json!({"message":{"content":reply}}))
            }),
        );
        let stub = tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
        let (mut process, mut input, mut output) =
            start(&["--fixture-image", path], &[("LINUX_DESKTOP_MCP_OLLAMA_PORT", &port)]).await;
        let screenshot = call(&mut input, &mut output, 2, "screenshot").await;
        let metadata: Value =
            serde_json::from_str(screenshot["content"][1]["text"].as_str().unwrap()).unwrap();
        assert_eq!(metadata["pixel_size"], json!([262, 188]));
        let action = request(
            &mut input,
            &mut output,
            3,
            "tools/call",
            json!({"name":"desktop_action","arguments":{"session_id":"fixture","instruction":"Click the button"}}),
        )
        .await;
        assert_structured_text(
            &action,
            json!({
                "status":"preview", "executed":false, "frame_id":metadata["frame_id"],
                "resolution":{"status":"click","target":"button","x":261,"y":94},
                "requires_target_confirmation":true,
                "warning":"Inspect a fresh screenshot to confirm the target is visible, enabled, and unique before using direct input tools."
            }),
        );
        drop(input);
        assert!(process.wait().await.unwrap().success());
        stub.abort();
    })
    .await
    .expect("the custom fixture MCP session timed out");
}

#[tokio::test]
async fn detail_requests_use_the_original_frame_and_stop_after_one_retry() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let source = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/screenshots/ubuntu-gnome.png"
    );
    for (first, final_reply, expected_size, expected) in [
        (
            json!({"status":"crop","x":1000,"y":1000,"message":"Inspect the toolbar."}),
            json!({"status":"click","target":"button","x":125,"y":532}),
            (960, 1024),
            json!({"status":"click","target":"button","x":1200,"y":600}),
        ),
        (
            json!({"status":"crop","x":1000,"y":1000}),
            json!({"status":"click","target":"button","x":500,"y":200}),
            (960, 1024),
            json!({"status":"rejected","reason":"insufficient_detail","message":"The proposed point falls outside the detail crop."}),
        ),
        (
            json!({"status":"larger_view","message":"The label is too small."}),
            json!({"status":"click","target":"button","x":1000,"y":1000}),
            (1600, 900),
            json!({"status":"click","target":"button","x":1919,"y":1079}),
        ),
        (
            json!({"status":"crop","x":1000,"y":1000}),
            json!({"status":"rejected","reason":"insufficient_detail"}),
            (960, 1024),
            json!({"status":"rejected","reason":"insufficient_detail","message":"The model could not verify the target from the available detail."}),
        ),
        (
            json!({"status":"crop","x":1000,"y":1000}),
            json!({"status":"larger_view"}),
            (960, 1024),
            json!({"status":"rejected","reason":"insufficient_detail","message":"The target is still unclear after the detail view."}),
        ),
    ] {
        let count = Arc::new(AtomicUsize::new(0));
        let requests = count.clone();
        let router = Router::new().route(
            "/api/chat",
            post(move |Json(body): Json<Value>| {
                let first = first.clone();
                let final_reply = final_reply.clone();
                let requests = requests.clone();
                async move {
                    let answer = match requests.fetch_add(1, Ordering::SeqCst) {
                        0 => {
                            assert!(body["messages"][1]["images"].is_null());
                            json!({"action":"click"})
                        }
                        i @ (1 | 2) => {
                            let images = body["messages"][1]["images"].as_array().unwrap();
                            assert_eq!(images.len(), 1);
                            let png = STANDARD
                                .decode(images.last().unwrap().as_str().unwrap())
                                .unwrap();
                            let image = image::load_from_memory(&png).unwrap();
                            assert_eq!(
                                (image.width(), image.height()),
                                if i == 1 { (960, 540) } else { expected_size }
                            );
                            if i == 2 && first["status"] == "crop" {
                                let original = image::open(source).unwrap();
                                assert_eq!(
                                    image.crop_imm(120, 544, 720, 480).to_rgb8(),
                                    original.crop_imm(1200, 600, 720, 480).to_rgb8()
                                );
                            }
                            if i == 1 { first } else { final_reply }
                        }
                        _ => panic!("Unexpected model call"),
                    };
                    Json(json!({"message":{"content":answer.to_string()}}))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let stub = tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
        let (mut process, mut input, mut output) = start(
            &["--fixture-image", source],
            &[("LINUX_DESKTOP_MCP_OLLAMA_PORT", &port)],
        )
        .await;
        let result = request(&mut input,&mut output,2,"tools/call",json!({
            "name":"desktop_action","arguments":{"session_id":"fixture","instruction":"Click the button"}
        })).await;
        assert_eq!(result["structuredContent"]["resolution"], expected);
        assert_eq!(result["structuredContent"]["executed"], false);
        assert_eq!(count.load(Ordering::SeqCst), 3);
        drop(input);
        assert!(process.wait().await.unwrap().success());
        stub.abort();
    }
}

#[tokio::test]
async fn larger_view_at_native_size_returns_uncertainty() {
    let router = Router::new().route(
        "/api/chat",
        post(|Json(body): Json<Value>| async move {
            let reply = if body["messages"][1]["images"].is_null() {
                r#"{"action":"click"}"#
            } else {
                r#"{"status":"larger_view"}"#
            };
            Json(json!({"message":{"content":reply}}))
        }),
    );
    let result = tool_with_stub(
        router,
        "3000",
        "desktop_action",
        json!({"session_id":"fixture","instruction":"Click Save"}),
    )
    .await;
    assert_eq!(
        result["structuredContent"]["resolution"]["reason"],
        "insufficient_detail"
    );
}

#[tokio::test]
async fn detail_crop_of_one_save_keeps_both_windows_in_overview() {
    use image::{ImageBuffer, Rgb, imageops};
    use std::sync::Arc;

    let editor = image::load_from_memory(include_bytes!("../fixtures/test-editor.png"))
        .unwrap()
        .to_rgb8();
    let mut desktop = ImageBuffer::from_pixel(1920, 720, Rgb([35, 40, 48]));
    imageops::replace(&mut desktop, &editor, 50, 60);
    imageops::replace(&mut desktop, &editor, 1320, 60);
    let file = std::env::temp_dir().join(format!(
        "linux-desktop-mcp-two-editors-{}.png",
        std::process::id()
    ));
    desktop.save(&file).unwrap();
    let crop = Arc::new(imageops::crop_imm(&desktop, 0, 0, 720, 480).to_image());

    for edge in [1280u32, 1600] {
        let overview = Arc::new(imageops::resize(
            &desktop,
            edge,
            edge * 720 / 1920,
            imageops::FilterType::Lanczos3,
        ));
        let crop = crop.clone();
        let router = Router::new().route(
            "/api/chat",
            post(move |Json(body): Json<Value>| {
                let crop = crop.clone();
                let overview = overview.clone();
                async move {
                    let decode = |data: &Value| {
                        image::load_from_memory(&STANDARD.decode(data.as_str().unwrap()).unwrap()).unwrap().to_rgb8()
                    };
                    let answer = match body["messages"][1]["images"].as_array().map(Vec::as_slice) {
                        None => json!({"action":"click"}),
                        Some([png]) => {
                            let image = decode(png);
                            if image.dimensions() == overview.dimensions() {
                                assert_eq!(image, *overview);
                                json!({"status":"crop","x":0,"y":0})
                            } else {
                                let top = overview.height() + 4;
                                let left = (overview.width() - crop.width()) / 2;
                                assert_eq!(image.dimensions(), (overview.width(), top + crop.height()));
                                assert_eq!(imageops::crop_imm(&image,0,0,overview.width(),overview.height()).to_image(), *overview);
                                assert_eq!(imageops::crop_imm(&image,left,top,crop.width(),crop.height()).to_image(), *crop);
                                json!({"status":"rejected","reason":"ambiguous_target","message":"Both windows have Save."})
                            }
                        }
                        _ => panic!("Unexpected grounding images"),
                    };
                    Json(json!({"message":{"content":answer.to_string()}}))
                }
            })
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let stub = tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
        let (mut process, mut input, mut output) = start(
            &["--fixture-image", file.to_str().unwrap()],
            &[
                ("LINUX_DESKTOP_MCP_OLLAMA_PORT", &port),
                ("LINUX_DESKTOP_MCP_FIXTURE_OVERVIEW_EDGE", &edge.to_string()),
            ],
        )
        .await;
        let result = request(&mut input,&mut output,2,"tools/call",json!({
            "name":"desktop_action","arguments":{"session_id":"fixture","instruction":"Click Save"}
        })).await;
        assert_eq!(
            result["structuredContent"]["resolution"]["reason"],
            "ambiguous_target"
        );
        drop(input);
        assert!(process.wait().await.unwrap().success());
        stub.abort();
    }
    std::fs::remove_file(file).unwrap();
}

#[tokio::test]
async fn selective_description_reports_capacity_without_claiming_completeness() {
    for count in [1, 6] {
        let observation = json!({
            "summary": "A selection of controls from a window.",
            "visible_text": vec!["Visible excerpt"; count],
            "controls": vec![json!({"label":"Action","role":"button","state":"unknown"}); count],
            "uncertainties": []
        });
        let router = Router::new().route(
            "/api/chat",
            post(move || {
                let reply = observation.to_string();
                async move { Json(json!({"message":{"content":reply}})) }
            }),
        );
        let result = describe_with_stub(router, "3000").await;
        let coverage = &result["structuredContent"]["coverage"];
        assert_eq!(coverage["scope"], "selective_overview");
        assert_eq!(coverage["text_is_excerpted"], true);
        assert_eq!(coverage["control_limit_reached"], count == 6);
        assert_eq!(coverage["text_limit_reached"], count == 6);
    }
}

#[tokio::test]
async fn description_limits_are_enforced_independently_of_model_schema() {
    for (controls, excerpts, chars, uncertainties, valid) in [
        (6, 6, 60, 2, true),
        (7, 1, 1, 1, false),
        (1, 7, 1, 1, false),
        (1, 1, 61, 1, false),
        (1, 1, 1, 3, false),
    ] {
        let observation = json!({
            "summary":"A form",
            "visible_text":vec!["é".repeat(chars); excerpts],
            "controls":vec![json!({"label":"Field", "role":"textbox", "state":"enabled"}); controls],
            "uncertainties":vec!["unclear"; uncertainties]
        });
        let router = Router::new().route(
            "/api/chat",
            post(move || {
                let content = observation.to_string();
                async move { Json(json!({"message":{"content":content}})) }
            }),
        );
        let result = describe_with_stub(router, "3000").await;
        if valid {
            assert_eq!(result["isError"], false);
            assert_eq!(
                result["structuredContent"]["visible_text"][0]
                    .as_str()
                    .unwrap()
                    .chars()
                    .count(),
                60
            );
        } else {
            assert_description_error(&result, "exceeded the supported limits");
        }
    }
}

#[tokio::test]
async fn fixture_click_respects_explicit_verification_region() {
    for (region, valid) in [
        (json!({"x":110,"y":210,"width":10,"height":10}), true),
        (json!({"x":0,"y":0,"width":1,"height":1}), false),
        (json!({"x":110,"y":210,"width":500,"height":10}), false),
    ] {
        let router = Router::new().route(
            "/api/chat",
            post(|Json(request): Json<Value>| async move {
                let answer = if request["messages"][1]["images"].is_array() {
                    json!({"status":"click","target":"Save","x":240,"y":720})
                } else {
                    json!({"action":"click"})
                };
                Json(json!({"message":{"content":answer.to_string()}}))
            }),
        );
        let result = tool_with_stub(
            router,
            "3000",
            "desktop_action",
            json!({
                "session_id":"fixture","instruction":"Click Save","verification_region":region
            }),
        )
        .await;
        if valid {
            assert_eq!(result["structuredContent"]["resolution"]["x"], 115);
            assert_eq!(result["structuredContent"]["resolution"]["y"], 215);
        } else {
            assert_eq!(result["isError"], true);
            assert!(
                result["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("Verification region")
            );
        }
    }
}
