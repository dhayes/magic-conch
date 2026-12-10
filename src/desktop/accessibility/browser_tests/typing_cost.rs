use super::*;
use crate::{desktop::Session, input::InputPace};
use std::time::Instant;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "timing measurement requires Firefox, a dedicated Xvfb display and private D-Bus"]
async fn compare_field_and_frame_typing_over_stdio() -> Result<()> {
    let runtime = private_browser_runtime()?;
    crate::desktop::accessibility::enable_desktop()
        .await
        .map_err(anyhow::Error::msg)?;
    let (observed, mut updates) = mpsc::unbounded_channel();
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
    let mut firefox =
        FirefoxFixture::start(&runtime, fixture, "Semantic form fixture", true).await?;
    let screen = &firefox.x11.setup().roots[firefox.screen];
    let sharing = Arc::new(
        Sharing::open_virtual(
            Geometry {
                x: 0,
                y: 0,
                width: i32::from(screen.width_in_pixels),
                height: i32::from(screen.height_in_pixels),
            },
            true,
        )
        .await?,
    );
    let (controller, mut lease) = share_browser_fixture(sharing.clone())?;
    let mut adapter = Adapter::start().await?;
    // Warm up browser registration once outside the timed samples.
    timeout(WAIT, async {
        loop {
            let reply = adapter
                .tool_reply("inspect_window", json!({"query":"Kontaktadresse"}))
                .await?;
            if reply["structuredContent"]["nodes"]
                .as_array()
                .is_some_and(|nodes| !nodes.is_empty())
            {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
        Ok::<(), anyhow::Error>(())
    })
    .await??;
    let mut expected = String::new();
    for pace in [InputPace::Natural, InputPace::Slow] {
        controller.revoke(Some(lease.generation), "Switch fixture input pace");
        lease = controller
            .begin(pace)
            .context("could not start fixture grant")?;
        controller.publish_sharing(
            lease.generation,
            Session::X11(sharing.clone()),
            "Firefox fixture",
        );
        controller.activity(lease.generation, "idle");
        let status = adapter.tool("desktop_status", json!({})).await?;
        let session = &status["structuredContent"]["session_id"];
        let known = json!({"control":{"role":"text_field","name":"Kontaktadresse"}});
        if expected.is_empty() {
            adapter
                .tool(
                    "click_accessible",
                    json!({"session_id":session,"control":known["control"]}),
                )
                .await?;
        }
        for repetition in 0..10 {
            let lookup = Instant::now();
            let reply = adapter.tool("describe_screen", known.clone()).await?;
            assert_eq!(reply["structuredContent"]["status"], "matched");
            eprintln!(
                "TIMING {}",
                json!({"metric":"named_lookup","ms":lookup.elapsed().as_secs_f64()*1000.})
            );
            for use_ref in [repetition % 2 == 0, repetition % 2 != 0] {
                let start = Instant::now();
                let (evidence, mut args) = if use_ref {
                    let reply = adapter
                        .tool("inspect_window", json!({"query":"Kontaktadresse"}))
                        .await?;
                    let field = reply["structuredContent"]["nodes"]
                        .as_array()
                        .context("missing controls")?
                        .iter()
                        .find(|node| {
                            node["role"] == "text_field" && node["name"] == "Kontaktadresse"
                        })
                        .context("missing intended field")?;
                    let args = json!({"target_ref":field["ref"]});
                    (reply, args)
                } else {
                    let reply = adapter.tool("screenshot", json!({})).await?;
                    let metadata: Value = serde_json::from_str(
                        reply["content"]
                            .as_array()
                            .context("missing screenshot blocks")?
                            .iter()
                            .find(|part| part["type"] == "text")
                            .context("missing screenshot metadata")?["text"]
                            .as_str()
                            .context("invalid metadata")?,
                    )?;
                    let args = json!({"frame_id":metadata["frame_id"]});
                    (reply, args)
                };
                let acquired = Instant::now();
                args["session_id"] = json!(session);
                args["text"] = json!("a@b.");
                let result = adapter.tool("type_text", args).await?;
                let completed = Instant::now();
                assert_eq!(result["structuredContent"]["key_events_confirmed"], 4);
                expected.push_str("a@b.");
                timeout(WAIT, async {
                    while let Some(body) = updates.recv().await {
                        let state: Value = serde_json::from_str(&body)?;
                        assert_eq!(state["sibling"], "");
                        if state["contact"] == expected {
                            return Ok::<_, anyhow::Error>(());
                        }
                    }
                    anyhow::bail!("fixture closed")
                })
                .await
                .context("fixture did not observe the expected text in the intended field")??;
                eprintln!(
                    "TIMING {}",
                    json!({"metric":"typing","pace":format!("{pace:?}"),"ref":use_ref,"sample":repetition,
                    "evidence_ms":acquired.duration_since(start).as_secs_f64()*1000.,
                    "typing_ms":completed.duration_since(acquired).as_secs_f64()*1000.,
                    "total_ms":completed.duration_since(start).as_secs_f64()*1000.,
                    "reply_bytes":serde_json::to_vec(&evidence)?.len()+serde_json::to_vec(&result)?.len()})
                );
            }
        }
    }
    adapter.finish().await?;
    firefox.browser.kill().await?;
    Ok(())
}
